//! Local operator commands. A running instance always performs its own mutations.

use quiet_sync::{
    auth::{self, AuthService, Identity},
    config::{Config, DatabaseBackend},
    db::Database,
    storage::ObjectStore,
    sync::SyncService,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal},
    path::Path,
};
use tokio::sync::watch;

use crate::server::{lock_instance, open_database};

#[derive(clap::Subcommand, Serialize, Deserialize)]
pub enum Operation {
    /// Manage accounts on this instance.
    #[command(subcommand)]
    Account(Command),
    /// Collect unreachable objects after their protection period.
    Gc {
        /// Restrict collection to one account.
        #[arg(long)]
        user: Option<String>,
        /// Report eligible objects and bytes without marking or deleting them.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Subcommand, Serialize, Deserialize)]
pub enum Command {
    /// List accounts and their stable user IDs.
    List,
    /// Create a local account or a passwordless account for external login.
    Create {
        #[arg(
            required_unless_present = "external_only",
            conflicts_with = "external_only"
        )]
        username: Option<String>,
        #[arg(long)]
        external_only: bool,
        #[arg(long)]
        email: Option<String>,
        #[arg(skip)]
        password: Option<String>,
    },
    /// Set a new local password and revoke all web sessions for this user.
    ResetPassword {
        user_id: String,
        #[arg(skip)]
        password: String,
    },
    /// Disable login and revoke all sessions and pairing credentials.
    Disable { user_id: String },
    /// Re-enable login without restoring revoked credentials.
    Enable { user_id: String },
    /// Show or change an account's quota. Use inherit, unlimited or a size such as 10GiB.
    Quota {
        user_id: String,
        value: Option<String>,
    },
    /// Revoke access and permanently remove account data after upload protections expire.
    Delete {
        user_id: String,
        /// Confirm permanent account deletion.
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Bind a stable identity using the configured provider ID and external subject.
    Bind {
        user_id: String,
        provider: String,
        subject: String,
    },
}

fn password() -> io::Result<String> {
    let mut input = String::new();
    if io::stdin().is_terminal() {
        input = rpassword::prompt_password("New password: ")?;
        if input != rpassword::prompt_password("Confirm password: ")? {
            return Err(io::Error::other("passwords do not match"));
        }
    } else {
        io::stdin().read_line(&mut input)?;
        if input.ends_with('\n') {
            input.pop();
            if input.ends_with('\r') {
                input.pop();
            }
        }
    }
    if input.is_empty() {
        return Err(io::Error::other("missing password"));
    }
    Ok(input)
}

impl Operation {
    async fn execute(
        self,
        service: &AuthService,
        sync: Option<&SyncService>,
    ) -> auth::Result<Value> {
        match self {
            Self::Gc { user, dry_run } => {
                sync.ok_or(auth::Error::Unavailable)?
                    .collect(user.as_deref(), dry_run)
                    .await
            }
            Self::Account(command) => command.execute(service, sync).await,
        }
    }
}

impl Command {
    async fn execute(
        self,
        service: &AuthService,
        sync: Option<&SyncService>,
    ) -> auth::Result<Value> {
        match self {
            Self::Quota { user_id, value } => {
                return service.quota(&user_id, value.as_deref()).await;
            }
            Self::Delete {
                user_id,
                confirm: true,
            } => {
                return sync
                    .ok_or(auth::Error::Unavailable)?
                    .delete_user(&user_id)
                    .await;
            }
            Self::Delete { confirm: false, .. } => return Err(auth::Error::Invalid),
            Self::List => return service.list_accounts().await,
            Self::Create {
                username,
                email,
                password,
                ..
            } => {
                let id = service
                    .create_account(username.as_deref(), password.as_deref(), email.as_deref())
                    .await?;
                return Ok(json!({"user_id": id}));
            }
            Self::ResetPassword { user_id, password } => {
                service.reset_password(&user_id, &password).await?
            }
            Self::Disable { user_id } => service.set_enabled(&user_id, false).await?,
            Self::Enable { user_id } => service.set_enabled(&user_id, true).await?,
            Self::Bind {
                user_id,
                provider,
                subject,
            } => {
                service
                    .prebind(&user_id, &Identity { provider, subject })
                    .await?
            }
        }
        Ok(json!({}))
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(config: Config, mut command: Operation) -> io::Result<()> {
    match &mut command {
        Operation::Account(Command::Create {
            password: value,
            external_only: false,
            ..
        }) => *value = Some(password()?),
        Operation::Account(Command::ResetPassword {
            password: value, ..
        }) => *value = password()?,
        _ => {}
    }
    if matches!(command, Operation::Gc { dry_run: true, .. })
        && let DatabaseBackend::Sqlite { path } = &config.database.backend
        && !path.is_file()
    {
        return Err(io::Error::other("no database to inspect"));
    }
    let result = match lock_instance(&config.server.data_dir) {
        Ok(_lock) => {
            if let Operation::Gc {
                dry_run: true,
                user,
            } = &command
            {
                let db = Database::open(&config.database)
                    .await
                    .map_err(io::Error::other)?;
                quiet_sync::sync::preview_gc(&db, user.as_deref()).await
            } else {
                let db = open_database(&config).await?.0;
                let store = if matches!(
                    command,
                    Operation::Gc { .. } | Operation::Account(Command::Delete { .. })
                ) {
                    let store = ObjectStore::open(&config.storage)
                        .await
                        .map_err(io::Error::other)?;
                    crate::server::verify_store(&db, &store).await?;
                    Some(store)
                } else {
                    None
                };
                let service = AuthService::new(db, config.into());
                let (_stop, rx) = watch::channel(());
                let sync = store.map(|store| SyncService::new(service.clone(), store, rx));
                command.execute(&service, sync.as_ref()).await
            }
        }
        #[cfg(unix)]
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            local::request(&config.server.data_dir, command).await?
        }
        Err(error) => return Err(error),
    };
    println!("{}", result.map_err(io::Error::other)?);
    Ok(())
}

#[cfg(unix)]
pub use local::Channel;

#[cfg(unix)]
mod local {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
        path::PathBuf,
        time::Duration,
    };

    use quiet_sync::config::ADMIN_SOCKET;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{UnixListener, UnixStream},
        time::timeout,
    };

    const MAX_REQUEST: u64 = 128 * 1024;

    pub struct Channel {
        listener: UnixListener,
        path: PathBuf,
        identity: (u64, u64),
    }

    fn check_peer(stream: &UnixStream) -> io::Result<()> {
        if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the server and CLI must run as the same user",
            ));
        }
        Ok(())
    }

    impl Channel {
        pub fn bind(dir: &Path) -> io::Result<Self> {
            let path = dir.join(ADMIN_SOCKET);
            if let Ok(meta) = path.symlink_metadata() {
                // Only the lock holder may remove a socket left behind by an interrupted instance.
                if !meta.file_type().is_socket()
                    || meta.uid() != rustix::process::geteuid().as_raw()
                    || !matches!(std::os::unix::net::UnixStream::connect(&path), Err(e) if e.kind() == io::ErrorKind::ConnectionRefused)
                {
                    return Err(io::Error::other("local command socket path is occupied"));
                }
                fs::remove_file(&path)?;
            }
            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            let meta = path.symlink_metadata()?;
            Ok(Self {
                listener,
                path,
                identity: (meta.dev(), meta.ino()),
            })
        }

        pub async fn serve(
            self,
            service: AuthService,
            sync: SyncService,
            mut stop: watch::Receiver<()>,
        ) -> io::Result<()> {
            loop {
                let socket = tokio::select! {
                    _ = stop.changed() => return Ok(()),
                    socket = self.listener.accept() => socket?.0,
                };
                // Serialize local operations and finish an accepted mutation before releasing the lock.
                if Self::handle(socket, &service, &sync).await.is_err() {
                    tracing::warn!("Local command channel closed before completing the request");
                }
            }
        }

        async fn handle(
            mut socket: UnixStream,
            service: &AuthService,
            sync: &SyncService,
        ) -> io::Result<()> {
            check_peer(&socket)?;
            let mut data = Vec::new();
            timeout(
                Duration::from_secs(5),
                (&mut socket).take(MAX_REQUEST + 1).read_to_end(&mut data),
            )
            .await??;
            if data.len() as u64 > MAX_REQUEST {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let command: Operation =
                serde_json::from_slice(&data).map_err(|_| io::ErrorKind::InvalidData)?;
            let response = serde_json::to_vec(&command.execute(service, Some(sync)).await)?;
            timeout(Duration::from_secs(5), socket.write_all(&response)).await??;
            Ok(())
        }
    }

    impl Drop for Channel {
        fn drop(&mut self) {
            if self.path.symlink_metadata().is_ok_and(|meta| {
                meta.file_type().is_socket() && (meta.dev(), meta.ino()) == self.identity
            }) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    pub async fn request(dir: &Path, command: Operation) -> io::Result<auth::Result<Value>> {
        let mut stream = UnixStream::connect(dir.join(ADMIN_SOCKET))
            .await
            .map_err(|_| {
                io::Error::other("instance is locked and its local command socket is unavailable")
            })?;
        check_peer(&stream)?;
        let request = serde_json::to_vec(&command)?;
        if request.len() as u64 > MAX_REQUEST {
            return Err(io::Error::other("local command is too large"));
        }
        stream.write_all(&request).await?;
        stream.shutdown().await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        serde_json::from_slice(&response)
            .map_err(|_| io::Error::other("local command result unknown"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::server::open_database;

        #[tokio::test]
        async fn local_commands_use_the_running_instance_and_remove_only_their_own_socket() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("config.toml");
            fs::write(&file, "server.public_url = 'http://localhost'").unwrap();
            let config = Config::load(file).unwrap();
            let data = config.server.data_dir.clone();
            let _lock = lock_instance(&data).unwrap();
            let (db, _) = open_database(&config).await.unwrap();
            let store = ObjectStore::open(&config.storage).await.unwrap();
            let service = AuthService::new(db, config.into());
            let channel = Channel::bind(&data).unwrap();
            let path = data.join(ADMIN_SOCKET);
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
            assert!(Channel::bind(&data).is_err());
            let (stop, rx) = watch::channel(());
            let invoke = async {
                let create = Command::Create {
                    username: None,
                    external_only: true,
                    email: None,
                    password: None,
                };
                let result = request(&data, Operation::Account(create))
                    .await
                    .unwrap()
                    .unwrap();
                let id = result["user_id"].as_str().unwrap().to_owned();
                let override_quota = Command::Quota {
                    user_id: id.clone(),
                    value: Some("1MiB".into()),
                };
                let result = request(&data, Operation::Account(override_quota))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(result["quota_bytes"], 1 << 20);
                let gc = Operation::Gc {
                    user: Some(id.clone()),
                    dry_run: true,
                };
                assert_eq!(request(&data, gc).await.unwrap().unwrap()["objects"], 0);
                request(&data, Operation::Account(Command::Disable { user_id: id }))
                    .await
                    .unwrap()
                    .unwrap();
                let listed = request(&data, Operation::Account(Command::List))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(listed[0]["state"], "disabled");
                drop(stop);
            };
            let sync = SyncService::new(service.clone(), store, rx.clone());
            let (served, ()) = tokio::join!(channel.serve(service, sync, rx), invoke);
            served.unwrap();
            assert!(!path.exists());
            fs::write(&path, "existing file").unwrap();
            assert!(Channel::bind(&data).is_err());
            assert_eq!(fs::read_to_string(path).unwrap(), "existing file");
        }
    }
}

#[cfg(not(unix))]
pub struct Channel;

#[cfg(not(unix))]
impl Channel {
    pub fn bind(_: &Path) -> io::Result<Self> {
        Ok(Self)
    }
    pub async fn serve(
        self,
        _: AuthService,
        _: SyncService,
        _: watch::Receiver<()>,
    ) -> io::Result<()> {
        Ok(())
    }
}
