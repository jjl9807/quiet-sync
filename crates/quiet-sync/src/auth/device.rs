//! Quiet 0.2.16 device endpoints (s1dashu/quiet-md at 1809f7a, protocol 4).

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{
        FromRequestParts, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, request::Parts},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::{create, sql};
use uuid::Uuid;

use super::{AuthService, Error, Principal, Result, bearer, digest, now, require_session, token};
use crate::db::models::{PairCode, PairKey, Session, User};

#[cfg(test)]
mod tests;

pub(super) fn routes() -> Router<AuthService> {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/auth/pair", post(pair))
        .route("/v1/auth/logout", post(logout))
        .route("/v1/me", get(me).delete(async |_: Device| Error::Forbidden))
        .route("/v1/pair", post(pair_code))
        .route("/v1/selfhost/key", post(rotate_key))
        .route("/v1/sessions", get(sessions).delete(revoke_devices))
        .route("/v1/sessions/{id}", delete(revoke_session))
}

struct Device(Principal);

impl FromRequestParts<AuthService> for Device {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, service: &AuthService) -> Result<Self> {
        let raw = bearer(&parts.headers)?;
        Ok(Device(service.authenticate(raw, "device").await?))
    }
}

async fn status() -> Json<Value> {
    Json(json!({"ok":true, "mode":"selfhost", "protocol":4, "min_protocol":4, "e2ee":"off"}))
}

fn profile(user: &User) -> Value {
    json!({
        "id": user.user_id, "email": user.email.as_deref().unwrap_or_default(),
        "name": user.name, "picture": user.picture, "plan": "self",
    })
}

// Protocol 4 requires integer limits. Keep this JSON-safe sentinel out of quota enforcement.
const UNLIMITED: i64 = (1 << 53) - 1;

impl AuthService {
    pub(crate) fn usage(&self, user: &User, viewer: &Principal) -> Result<Value> {
        let quota = self
            .effective_quota(user)?
            .or((viewer.scope == "device").then_some(UNLIMITED));
        Ok(json!({
            "current": user.current_bytes, "history": user.used_bytes - user.current_bytes,
            "quota": quota, "pending": user.pending_bytes,
        }))
    }
}

async fn me(State(service): State<AuthService>, Device(p): Device) -> Result<Json<Value>> {
    let user = service
        .db
        .read(async |conn| {
            User::filter(
                User::fields()
                    .user_id()
                    .eq(&p.user_id)
                    .and(User::fields().state().eq("active")),
            )
            .first()
            .exec(conn)
            .await
        })
        .await?
        .ok_or(Error::Unauthorized)?;
    let limits = &service.config.limits;
    Ok(Json(json!({
        "user": profile(&user), "sign_ins": [],
        "usage": service.usage(&user, &p)?,
        "limits": {
            "max_file_bytes": limits.max_file_size,
            "max_files_per_library": limits.max_files_per_library.unwrap_or(UNLIMITED),
            "upload_bytes_per_hour": limits.max_upload_per_hour.unwrap_or(UNLIMITED),
        }
    })))
}

#[derive(Deserialize)]
struct PairRequest {
    secret: String,
    device_id: String,
    device_name: String,
    platform: String,
}

async fn pair(
    State(service): State<AuthService>,
    headers: HeaderMap,
    body: std::result::Result<Json<PairRequest>, JsonRejection>,
) -> Result<Json<Value>> {
    let Json(request) = body.map_err(|_| Error::Invalid)?;
    service.policy.limit("pair", request.secret.trim(), 30)?;
    let app = headers
        .get("quiet-app")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    service.pair_device(request, app).await.map(Json)
}

async fn pair_code(State(service): State<AuthService>, Device(p): Device) -> Result<Json<Value>> {
    service.pair_code(&p).await.map(Json)
}

async fn rotate_key(State(service): State<AuthService>, Device(p): Device) -> Result<Json<Value>> {
    service.rotate_key(&p).await.map(Json)
}

async fn sessions(State(service): State<AuthService>, Device(p): Device) -> Result<Json<Value>> {
    service.devices(&p).await.map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selector {
    device: Option<String>,
}

async fn revoke_devices(
    State(service): State<AuthService>,
    Device(p): Device,
    selector: std::result::Result<Query<Selector>, QueryRejection>,
) -> Result<Json<Value>> {
    // Only an omitted selector can mean all devices.
    let Query(selector) = selector.map_err(|_| Error::Invalid)?;
    service
        .revoke_devices(&p, None, selector.device.as_deref())
        .await
        .map(Json)
}

async fn revoke_session(
    State(service): State<AuthService>,
    Device(p): Device,
    id: std::result::Result<Path<String>, PathRejection>,
) -> Result<Json<Value>> {
    let Path(id) = id.map_err(|_| Error::Invalid)?;
    service.revoke_devices(&p, Some(&id), None).await.map(Json)
}

async fn logout(State(service): State<AuthService>, Device(p): Device) -> Result<Json<Value>> {
    service
        .revoke_devices(&p, Some(&p.session_id), None)
        .await?;
    Ok(Json(json!({})))
}

impl AuthService {
    async fn pair_device(&self, request: PairRequest, app: &str) -> Result<Value> {
        let secret = request.secret.trim();
        if !(16..=200).contains(&secret.len()) {
            return Err(Error::Unauthorized);
        }
        if request.device_id.trim().is_empty()
            || request.device_id.len() > 200
            || request.platform.len() > 100
            || [&request.device_id, &request.device_name, &request.platform]
                .iter()
                .any(|s| s.contains('\0'))
        {
            return Err(Error::Invalid);
        }

        let code = match secret {
            s if s.starts_with("qp_") => true,
            s if s.starts_with("qk_") => false,
            _ => return Err(Error::Unauthorized),
        };
        let hash = digest(if code { "pair_code" } else { "pair_key" }, secret);
        // This lookup only selects the owner to lock. Rotation or another redemption can win before the write.
        let owner = self
            .db
            .read(async |conn| {
                if code {
                    Ok(PairCode::filter(PairCode::fields().code_digest().eq(&hash))
                        .first()
                        .exec(conn)
                        .await?
                        .map(|c| c.user_id))
                } else {
                    Ok(PairKey::filter(PairKey::fields().key_digest().eq(&hash))
                        .first()
                        .exec(conn)
                        .await?
                        .map(|k| k.user_id))
                }
            })
            .await?
            .ok_or(Error::Unauthorized)?;

        self.db.write_checked(Some(&owner), async |tx| {
            let user = User::filter(User::fields().user_id().eq(&owner).and(User::fields().state().eq("active")))
                .first().exec(tx).await?.ok_or(Error::Unauthorized)?;
            let t = now();
            if code {
                let used = sql::statement(
                    "UPDATE pair_codes SET used_at = $1
                     WHERE user_id = $2 AND code_digest = $3 AND used_at IS NULL AND expires_at > $1",
                ).bind(t).bind(&owner).bind(&hash).exec(tx).await?;
                if used != 1 {
                    return Err(Error::Unauthorized);
                }
            } else if PairKey::filter(PairKey::fields().user_id().eq(&owner).and(PairKey::fields().key_digest().eq(&hash)))
                .first().exec(tx).await?.is_none() {
                return Err(Error::Unauthorized);
            }

            let raw = token("qs_");
            let kind = match request.platform.as_str() {
                "cli" => "cli",
                "web" => "web",
                _ => "app",
            };
            let expires_at = t.checked_add(self.config.auth.device_idle_days * 86_400_000).ok_or(Error::Internal)?;
            create!(Session {
                session_id: Uuid::new_v4().simple().to_string(),
                user_id: &owner,
                scope: "device",
                token_digest: digest("device", &raw),
                device_id: request.device_id,
                kind: kind,
                platform: request.platform,
                device_name: request.device_name.chars().take(200).collect::<String>(),
                app_version: app.chars().take(100).collect::<String>(),
                created_at: t,
                last_seen_at: t,
                expires_at: expires_at,
            }).exec(tx).await?;
            Ok(json!({"token": raw, "user": profile(&user)}))
        }).await
    }

    pub(super) async fn pair_code(&self, p: &Principal) -> Result<Value> {
        self.db
            .write_checked(Some(&p.user_id), async |tx| {
                require_session(tx, p).await?;
                let t = now();
                sql::statement("DELETE FROM pair_codes WHERE user_id = $1 AND expires_at <= $2")
                    .bind(&p.user_id)
                    .bind(t)
                    .exec(tx)
                    .await?;
                let code = token("qp_");
                let expires = t
                    .checked_add(self.config.auth.pair_code_minutes * 60_000)
                    .ok_or(Error::Internal)?;
                create!(PairCode {
                    code_digest: digest("pair_code", &code),
                    user_id: &p.user_id,
                    expires_at: expires,
                })
                .exec(tx)
                .await?;
                let link = format!("{}pair#{code}", self.config.server.public_url);
                Ok(json!({"code": code, "link": link, "expires": expires}))
            })
            .await
    }

    pub(super) async fn rotate_key(&self, p: &Principal) -> Result<Value> {
        self.db.write_checked(Some(&p.user_id), async |tx| {
            require_session(tx, p).await?;
            let key = token("qk_");
            sql::statement(
                "INSERT INTO pair_keys (user_id, key_digest, rotated_at) VALUES ($1, $2, $3)
                 ON CONFLICT (user_id) DO UPDATE SET key_digest = excluded.key_digest, rotated_at = excluded.rotated_at",
            ).bind(&p.user_id).bind(digest("pair_key", &key)).bind(now()).exec(tx).await?;
            sql::statement("DELETE FROM pair_codes WHERE user_id = $1 AND used_at IS NULL")
                .bind(&p.user_id).exec(tx).await?;
            let link = format!("{}pair#{key}", self.config.server.public_url);
            Ok(json!({"key": key, "link": link}))
        }).await
    }

    pub(super) async fn devices(&self, p: &Principal) -> Result<Value> {
        let rows = self
            .db
            .read(async |conn| {
                let fields = Session::fields();
                let mut query = Session::filter(
                    fields
                        .user_id()
                        .eq(&p.user_id)
                        .and(fields.scope().eq("device"))
                        .and(fields.revoked_at().is_none())
                        .and(fields.expires_at().gt(now())),
                )
                .order_by(fields.last_seen_at().desc());
                if p.scope == "device" {
                    query = query.limit(200);
                }
                query.exec(conn).await
            })
            .await?;
        let mut devices = HashMap::new();
        let mut sessions = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut session = json!({
                "id": row.session_id, "kind": row.kind, "current": row.session_id == p.session_id,
                "device_name": row.device_name.as_deref().unwrap_or_default(),
                "platform": row.platform.as_deref().unwrap_or_default(),
                "app_version": row.app_version.as_deref().unwrap_or_default(),
                "created": row.created_at, "last_seen": row.last_seen_at,
            });
            if p.scope == "web" {
                session["device_id"] = json!(row.device_id);
                let (_, count) = devices.entry(&row.device_id).or_insert((row, 0_usize));
                *count += 1;
            }
            sessions.push(session);
        }
        let mut result = json!({"sessions": sessions});
        if p.scope == "web" {
            let mut devices: Vec<_> = devices.into_values().collect();
            devices.sort_by_key(|(row, _)| std::cmp::Reverse(row.last_seen_at));
            result["devices"] = Value::Array(devices.into_iter().map(|(row, count)| json!({
                "device_id": row.device_id, "device_name": row.device_name, "platform": row.platform,
                "last_seen": row.last_seen_at, "sessions": count,
            })).collect());
        }
        Ok(result)
    }

    pub(super) async fn revoke_devices(
        &self,
        p: &Principal,
        session_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<Value> {
        let (filter, target) = match (session_id, device_id) {
            (Some(id), None) if !id.is_empty() => (" AND session_id = $3", Some(id)),
            (None, Some(id)) if !id.trim().is_empty() => (" AND device_id = $3", Some(id)),
            (None, None) => ("", None),
            _ => return Err(Error::Invalid),
        };
        let result = self.db.write_checked(Some(&p.user_id), async |tx| {
            require_session(tx, p).await?;
            let mut query = sql::query(format!(
                "UPDATE sessions SET revoked_at = $1
                 WHERE user_id = $2 AND scope = 'device' AND revoked_at IS NULL AND expires_at > $1{filter}
                 RETURNING session_id",
            )).bind(now()).bind(&p.user_id);
            if let Some(id) = target {
                query = query.bind(id);
            }
            let rows = query.exec(tx).await?;
            if rows.is_empty() && session_id.is_some() {
                return Err(Error::NotFound);
            }
            let current = rows.iter().any(|row| *row == (p.session_id.as_str(),));
            Ok::<_, Error>(json!({"revoked":rows.len(), "current":current}))
        }).await?;
        let _ = self.revoked.send(p.user_id.as_str().into());
        Ok(result)
    }
}
