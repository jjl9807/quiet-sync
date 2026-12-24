mod external;
mod password;

#[cfg(test)]
mod tests;

use serde_json::{Value, json};
use toasty::{Executor, sql};
use uuid::Uuid;

use super::{AuthService, Error, Principal, Result, now, require_session};

async fn insert_account(
    tx: &mut dyn Executor,
    local: Option<(&str, &str)>,
    email: Option<&str>,
) -> Result<String> {
    if email.is_some_and(|value| value.contains('\0')) {
        return Err(Error::Invalid);
    }
    let id = Uuid::new_v4().simple().to_string();
    let name = local.map_or("", |(username, _)| username);
    sql::statement("INSERT INTO users (user_id, name, email) VALUES ($1, $2, NULLIF($3, ''))")
        .bind(id.as_str())
        .bind(name)
        .bind(email.unwrap_or_default())
        .exec(tx)
        .await?;
    if let Some((username, hash)) = local {
        let inserted = sql::statement(
            "INSERT INTO local_accounts (user_id, username, login_key, password_hash)
             VALUES ($1, $2, $2, $3) ON CONFLICT (login_key) DO NOTHING",
        )
        .bind(id.as_str())
        .bind(username)
        .bind(hash)
        .exec(tx)
        .await?;
        if inserted == 0 {
            return Err(Error::Conflict);
        }
    }
    Ok(id)
}

async fn require_web(tx: &mut dyn Executor, principal: &Principal) -> Result<()> {
    if principal.scope != "web" {
        return Err(Error::Forbidden);
    }
    require_session(tx, principal).await
}

impl AuthService {
    pub async fn list_accounts(&self) -> Result<Value> {
        let rows = self
            .db
            .read(async |conn| {
                sql::query(
                    "SELECT u.user_id, u.name, u.email, u.state, a.username
                     FROM users u LEFT JOIN local_accounts a ON u.user_id = a.user_id
                     ORDER BY u.user_id",
                )
                .exec(conn)
                .await
            })
            .await?;
        Ok(Value::Array(
            rows.iter()
                .map(|row| {
                    let fields = row.as_record_unwrap();
                    json!({
                        "user_id": fields[0].as_str(),
                        "name": fields[1].as_str(),
                        "email": fields[2].as_str(),
                        "state": fields[3].as_str(),
                        "username": fields[4].as_str(),
                    })
                })
                .collect(),
        ))
    }

    pub async fn set_enabled(&self, user_id: &str, enabled: bool) -> Result<()> {
        self.db.write_checked(Some(user_id), async |tx| {
            let changed = sql::statement(
                "UPDATE users SET state = $1 WHERE user_id = $2 AND state <> 'deleting'",
            )
            .bind(if enabled { "active" } else { "disabled" })
            .bind(user_id)
            .exec(tx)
            .await?;
            if changed == 0 {
                return Err(Error::Conflict);
            }
            if !enabled {
                sql::statement("UPDATE sessions SET revoked_at = $1 WHERE user_id = $2 AND revoked_at IS NULL")
                    .bind(now())
                    .bind(user_id)
                    .exec(tx)
                    .await?;
                for stmt in [
                    "DELETE FROM pair_keys WHERE user_id = $1",
                    "DELETE FROM pair_codes WHERE user_id = $1 AND used_at IS NULL",
                    "UPDATE exports SET download_digest = NULL WHERE user_id = $1 AND download_digest IS NOT NULL",
                ] {
                    sql::statement(stmt).bind(user_id).exec(tx).await?;
                }
            }
            Ok::<_, Error>(())
        }).await?;
        if !enabled {
            let _ = self.revoked.send(user_id.into());
        }
        Ok(())
    }
}
