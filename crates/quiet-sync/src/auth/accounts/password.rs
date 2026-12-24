use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use rand_core::OsRng;
use toasty::{Executor, sql};
use tokio::sync::Semaphore;

use super::{insert_account, require_web};
use crate::{
    auth::{AuthService, Error, Principal, Result, issue_web, now},
    db::models::LocalAccount,
};

static HASH_SLOTS: Semaphore = Semaphore::const_new(2);

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = HASH_SLOTS.acquire().await.map_err(|_| Error::Internal)?;
    tokio::task::spawn_blocking(move || {
        // A cancelled request must not release a slot while Argon2 is still running.
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| Error::Internal)?
}

async fn hash_password(password: &str) -> Result<String> {
    if password.is_empty() {
        return Err(Error::Invalid);
    }
    let password = password.to_owned();
    blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| hash.to_string())
            .map_err(|_| Error::Internal)
    })
    .await
}

async fn check_password(account: Option<LocalAccount>, password: &str) -> Result<LocalAccount> {
    let Some(account) = account else {
        // Keep the cost of a failed sign-in comparable for unknown usernames.
        hash_password(password).await?;
        return Err(Error::Unauthorized);
    };
    let password = password.to_owned();
    blocking(move || {
        let hash = PasswordHash::new(&account.password_hash).map_err(|_| Error::Unauthorized)?;
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .map_err(|_| Error::Unauthorized)?;
        Ok(account)
    })
    .await
}

fn valid_username(username: &str) -> bool {
    !username.is_empty() && username.trim() == username && !username.contains('\0')
}

pub(super) async fn require_unchanged(tx: &mut dyn Executor, account: &LocalAccount) -> Result<()> {
    // A reset or suspension may have committed during password verification.
    let rows = sql::query(
        "SELECT 1 FROM local_accounts JOIN users USING (user_id)
         WHERE user_id = $1 AND login_key = $2 AND password_hash = $3 AND state = 'active'",
    )
    .bind(account.user_id.as_str())
    .bind(account.login_key.as_str())
    .bind(account.password_hash.as_str())
    .exec(tx)
    .await?;
    if rows.is_empty() {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

async fn replace_password(tx: &mut dyn Executor, id: &str, hash: &str) -> Result<()> {
    let updated = sql::statement(
        "UPDATE local_accounts SET password_hash = $1 WHERE user_id = $2
         AND EXISTS (SELECT 1 FROM users WHERE user_id = $2 AND state <> 'deleting')",
    )
    .bind(hash)
    .bind(id)
    .exec(tx)
    .await?;
    if updated == 0 {
        return Err(Error::NotFound);
    }
    sql::statement(
        "UPDATE sessions SET revoked_at = $1
         WHERE user_id = $2 AND scope = 'web' AND revoked_at IS NULL",
    )
    .bind(now())
    .bind(id)
    .exec(tx)
    .await?;
    Ok(())
}

impl AuthService {
    pub async fn create_account(
        &self,
        username: Option<&str>,
        password: Option<&str>,
        email: Option<&str>,
    ) -> Result<String> {
        let local = match (username, password) {
            (Some(name), Some(password)) if valid_username(name) => {
                Some((name, hash_password(password).await?))
            }
            (None, None) => None,
            _ => return Err(Error::Invalid),
        };
        self.db
            .write_checked(None, async |tx| {
                let credentials = local.as_ref().map(|(name, hash)| (*name, hash.as_str()));
                insert_account(tx, credentials, email).await
            })
            .await
    }

    pub async fn register(
        &self,
        username: &str,
        password: &str,
        email: Option<&str>,
    ) -> Result<String> {
        if !self.config.auth.registration_enabled() {
            return Err(Error::Forbidden);
        }
        if !valid_username(username) {
            return Err(Error::Invalid);
        }
        let hash = hash_password(password).await?;
        self.db
            .write_checked(None, async |tx| {
                let id = insert_account(tx, Some((username, &hash)), email).await?;
                issue_web(tx, &self.config, &id).await
            })
            .await
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<String> {
        if !self.config.auth.password.enabled {
            return Err(Error::Forbidden);
        }
        if !valid_username(username) || password.is_empty() {
            return Err(Error::Unauthorized);
        }
        let account = self
            .db
            .read(async |conn| {
                LocalAccount::filter_by_login_key(username)
                    .first()
                    .exec(conn)
                    .await
            })
            .await?;
        let account = check_password(account, password).await?;
        self.db
            .write_checked(Some(&account.user_id), async |tx| {
                require_unchanged(tx, &account).await?;
                issue_web(tx, &self.config, &account.user_id).await
            })
            .await
    }

    async fn verify_local(&self, principal: &Principal, password: &str) -> Result<LocalAccount> {
        if principal.scope != "web" || !self.config.auth.password.enabled {
            return Err(Error::Forbidden);
        }
        if password.is_empty() {
            return Err(Error::Unauthorized);
        }
        let account = self
            .db
            .read(async |conn| {
                LocalAccount::filter_by_user_id(principal.user_id.as_str())
                    .first()
                    .exec(conn)
                    .await
            })
            .await?;
        check_password(account, password).await
    }

    pub async fn verify_password(&self, principal: &Principal, password: &str) -> Result<()> {
        let account = self.verify_local(principal, password).await?;
        self.db
            .write_checked(Some(&principal.user_id), async |tx| {
                require_web(tx, principal).await?;
                require_unchanged(tx, &account).await
            })
            .await
    }

    pub async fn change_password(&self, principal: &Principal, old: &str, new: &str) -> Result<()> {
        let account = self.verify_local(principal, old).await?;
        let hash = hash_password(new).await?;
        self.db
            .write_checked(Some(&principal.user_id), async |tx| {
                require_web(tx, principal).await?;
                require_unchanged(tx, &account).await?;
                replace_password(tx, &principal.user_id, &hash).await
            })
            .await
    }

    pub async fn reset_password(&self, id: &str, new: &str) -> Result<()> {
        let hash = hash_password(new).await?;
        self.db
            .write_checked(Some(id), async |tx| replace_password(tx, id, &hash).await)
            .await
    }
}
