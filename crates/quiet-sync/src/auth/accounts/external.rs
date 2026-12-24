use toasty::{Executor, sql};

use super::{insert_account, require_web};
use crate::{
    auth::{AuthService, Error, Identity, Principal, Result, issue_web},
    config::{Provider, ProviderKind, Provisioning},
    db::models::{ExternalIdentity, LocalAccount},
};

fn namespace(provider: &Provider) -> (&'static str, &str) {
    match &provider.kind {
        ProviderKind::Oidc { issuer } => ("oidc", issuer),
        ProviderKind::OAuth2 { .. } => ("oauth2", &provider.id),
    }
}

struct Binding<'a> {
    kind: &'static str,
    namespace: &'a str,
    subject: &'a str,
    bind_only: bool,
}

impl Binding<'_> {
    async fn owner(&self, conn: &mut dyn Executor) -> toasty::Result<Option<String>> {
        let identity = ExternalIdentity::filter_by_kind_and_namespace_and_subject(
            self.kind,
            self.namespace,
            self.subject,
        )
        .first()
        .exec(conn)
        .await?;
        Ok(identity.map(|row| row.user_id))
    }

    async fn attach(&self, tx: &mut dyn Executor, id: &str) -> Result<()> {
        let inserted = sql::statement(
            "INSERT INTO external_identities (kind, namespace, subject, user_id)
             VALUES ($1, $2, $3, $4) ON CONFLICT (kind, namespace, subject) DO NOTHING",
        )
        .bind(self.kind)
        .bind(self.namespace)
        .bind(self.subject)
        .bind(id)
        .exec(tx)
        .await?;
        if inserted == 0 && self.owner(tx).await?.as_deref() != Some(id) {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

impl AuthService {
    fn binding<'a>(&'a self, identity: &'a Identity) -> Result<Binding<'a>> {
        if identity.subject.trim().is_empty() || identity.subject.contains('\0') {
            return Err(Error::Invalid);
        }
        let provider = self
            .config
            .auth
            .providers
            .iter()
            .find(|p| p.id == identity.provider)
            .ok_or(Error::Forbidden)?;
        let (kind, namespace) = namespace(provider);
        Ok(Binding {
            kind,
            namespace,
            subject: &identity.subject,
            bind_only: provider.provisioning == Provisioning::BindOnly,
        })
    }

    pub async fn external_login(&self, identity: &Identity) -> Result<String> {
        let binding = self.binding(identity)?;
        let owner = self.db.read(async |conn| binding.owner(conn).await).await?;
        let id = match owner {
            Some(id) => id,
            None if binding.bind_only => {
                return Err(Error::Forbidden);
            }
            None => {
                let created = self
                    .db
                    .write_checked(None, async |tx| {
                        let id = insert_account(tx, None, None).await?;
                        binding.attach(tx, &id).await?;
                        issue_web(tx, &self.config, &id).await
                    })
                    .await;
                // A concurrent first sign-in won the unique identity. The losing transaction has rolled back its user.
                match created {
                    Err(Error::Conflict) => self
                        .db
                        .read(async |conn| binding.owner(conn).await)
                        .await?
                        .ok_or(Error::Unauthorized)?,
                    other => return other,
                }
            }
        };
        self.db
            .write_checked(Some(&id), async |tx| {
                if binding.owner(tx).await?.as_deref() != Some(&id)
                    || sql::query("SELECT 1 FROM users WHERE user_id = $1 AND state = 'active'")
                        .bind(id.as_str())
                        .exec(tx)
                        .await?
                        .is_empty()
                {
                    return Err(Error::Unauthorized);
                }
                issue_web(tx, &self.config, &id).await
            })
            .await
    }

    pub async fn prebind(&self, id: &str, identity: &Identity) -> Result<()> {
        let binding = self.binding(identity)?;
        self.db
            .write_checked(Some(id), async |tx| {
                if sql::query("SELECT 1 FROM users WHERE user_id = $1 AND state = 'deleting'")
                    .bind(id)
                    .exec(tx)
                    .await?
                    .is_empty()
                {
                    binding.attach(tx, id).await
                } else {
                    Err(Error::Conflict)
                }
            })
            .await
    }

    pub async fn bind(&self, principal: &Principal, identity: &Identity) -> Result<()> {
        let binding = self.binding(identity)?;
        self.db
            .write_checked(Some(&principal.user_id), async |tx| {
                require_web(tx, principal).await?;
                binding.attach(tx, &principal.user_id).await
            })
            .await
    }

    pub async fn verify_identity(&self, principal: &Principal, identity: &Identity) -> Result<()> {
        let binding = self.binding(identity)?;
        self.db
            .write_checked(Some(&principal.user_id), async |tx| {
                require_web(tx, principal).await?;
                if binding.owner(tx).await?.as_deref() != Some(&principal.user_id) {
                    return Err(Error::Unauthorized);
                }
                Ok(())
            })
            .await
    }

    async fn enabled_identities(
        &self,
        tx: &mut dyn Executor,
        user_id: &str,
    ) -> Result<Vec<Identity>> {
        let rows = ExternalIdentity::filter_by_user_id(user_id)
            .exec(tx)
            .await?;
        let mut identities = Vec::new();
        for row in rows {
            if row.subject.trim().is_empty() || row.subject.contains('\0') {
                continue;
            }
            if let Some(provider) = self
                .config
                .auth
                .providers
                .iter()
                .find(|p| namespace(p) == (row.kind.as_str(), row.namespace.as_str()))
            {
                identities.push(Identity {
                    provider: provider.id.clone(),
                    subject: row.subject,
                });
            }
        }
        Ok(identities)
    }

    pub async fn identities(&self, principal: &Principal) -> Result<Vec<Identity>> {
        self.db
            .write_checked(Some(&principal.user_id), async |tx| {
                require_web(tx, principal).await?;
                self.enabled_identities(tx, &principal.user_id).await
            })
            .await
    }

    pub async fn unbind(&self, principal: &Principal, identity: &Identity) -> Result<()> {
        let binding = self.binding(identity)?;
        let id = principal.user_id.as_str();
        self.db
            .write_checked(Some(id), async |tx| {
                require_web(tx, principal).await?;
                let removed = sql::statement(
                    "DELETE FROM external_identities
                     WHERE user_id = $1 AND kind = $2 AND namespace = $3 AND subject = $4",
                )
                .bind(id)
                .bind(binding.kind)
                .bind(binding.namespace)
                .bind(binding.subject)
                .exec(tx)
                .await?;
                if removed == 0 {
                    return Err(Error::NotFound);
                }
                // Check under the user lock. Rejecting the operation rolls back the removal.
                let local = self.config.auth.password.enabled
                    && LocalAccount::filter_by_user_id(id)
                        .first()
                        .exec(tx)
                        .await?
                        .is_some();
                if !local && self.enabled_identities(tx, id).await?.is_empty() {
                    return Err(Error::Conflict);
                }
                Ok(())
            })
            .await
    }
}
