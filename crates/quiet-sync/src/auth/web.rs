use axum::{
    Json, Router,
    extract::{
        FromRequest, FromRequestParts, Path, Query, Request, State, rejection::QueryRejection,
    },
    http::{HeaderMap, HeaderValue, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use qrcode::{QrCode, render::svg};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use toasty::sql;

use super::{
    AuthService, Error, Identity, Principal, Result, external::Action, now, require_session,
};
use crate::db::models::{LocalAccount, PairKey, User};

pub(super) fn routes() -> Router<AuthService> {
    Router::new()
        .route("/api/auth/methods", get(methods))
        .route("/api/auth/register", post(register))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/reauth", post(reauth))
        .route("/api/auth/start/{provider}", post(start))
        .route("/auth/callback/{provider}", get(callback))
        .route("/auth/complete", get(async || "Authentication complete."))
        .route("/auth/failed", get(async || "Authentication failed."))
        .route("/api/account", get(account).patch(edit))
        .route("/api/account/password", post(change_password))
        .route("/api/account/identities", delete(unbind))
        .route("/api/pair", post(pair))
        .route("/api/pair/key", post(rotate))
        .route("/api/devices", get(devices).delete(revoke_all))
        .route("/api/devices/{id}", delete(revoke_device))
        .route("/api/sessions/{id}", delete(revoke_session))
        .route(
            "/pair",
            get(async || "Open the complete pairing link in Quiet."),
        )
}

// Never echo JSON decoding diagnostics containing submitted credentials.
struct Input<T>(T);

impl<T: DeserializeOwned + Send> FromRequest<AuthService> for Input<T> {
    type Rejection = Error;

    async fn from_request(req: Request, state: &AuthService) -> Result<Self> {
        let Json(value) = Json::<T>::from_request(req, state)
            .await
            .map_err(|_| Error::Invalid)?;
        Ok(Self(value))
    }
}

struct Web(Principal);

impl FromRequestParts<AuthService> for Web {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, auth: &AuthService) -> Result<Self> {
        auth.web_session(&parts.headers).await.map(Self)
    }
}

const SESSION: &str = "quiet_session";
const FLOW: &str = "quiet_flow";

impl AuthService {
    fn cookie_name(&self, key: &str) -> String {
        if self.config.server.public_url.scheme() == "https" {
            format!("__Host-{key}")
        } else {
            key.to_owned()
        }
    }

    pub(crate) fn cookie<'a>(&self, headers: &'a HeaderMap, key: &str) -> Result<&'a str> {
        let name = self.cookie_name(key);
        let mut values = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|v| v.trim().split_once('='))
            .filter_map(|(k, v)| (k == name).then_some(v));
        let first = values.next().ok_or(Error::Unauthorized)?;
        if values.next().is_some() {
            return Err(Error::Unauthorized);
        }
        Ok(first)
    }

    pub(crate) fn set_cookie(&self, response: &mut Response, key: &str, value: &str) -> Result<()> {
        let name = self.cookie_name(key);
        let seconds = if value.is_empty() {
            0
        } else if key == "quiet_export" {
            600
        } else if key == FLOW {
            300
        } else {
            self.config.auth.web_session_hours * 3600
        };
        let secure = if self.config.server.public_url.scheme() == "https" {
            "; Secure"
        } else {
            ""
        };
        let cookie =
            format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{secure}");
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).map_err(|_| Error::Internal)?,
        );
        Ok(())
    }

    pub(crate) async fn web_session(&self, headers: &HeaderMap) -> Result<Principal> {
        self.authenticate(self.cookie(headers, SESSION)?, "web")
            .await
    }

    fn session_response(&self, value: &str) -> Result<Response> {
        let mut response = Json(json!({})).into_response();
        self.set_cookie(&mut response, SESSION, value)?;
        Ok(response)
    }
}

async fn methods(State(auth): State<AuthService>) -> Json<Value> {
    let config = &auth.config.auth;
    let providers: Vec<_> = config
        .providers
        .iter()
        .map(|provider| {
            json!({
                "id": provider.id, "name": provider.name,
            })
        })
        .collect();
    Json(
        json!({"password": config.password.enabled, "registration": config.registration_enabled(), "providers": providers}),
    )
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
    email: Option<String>,
}

async fn register(
    State(auth): State<AuthService>,
    Input(input): Input<Credentials>,
) -> Result<Response> {
    auth.policy.limit("register", &input.username, 10)?;
    let raw = auth
        .register(&input.username, &input.password, input.email.as_deref())
        .await?;
    auth.session_response(&raw)
}

async fn login(
    State(auth): State<AuthService>,
    Input(input): Input<Credentials>,
) -> Result<Response> {
    auth.policy.limit("login", &input.username, 10)?;
    let raw = auth.login(&input.username, &input.password).await?;
    auth.session_response(&raw)
}

async fn logout(State(auth): State<AuthService>, Web(p): Web) -> Result<Response> {
    auth.db.write_checked(Some(&p.user_id), async |tx| {
        require_session(tx, &p).await?;
        sql::statement("UPDATE sessions SET revoked_at = $1 WHERE user_id = $2 AND session_id = $3 AND scope = 'web'")
            .bind(now()).bind(&p.user_id).bind(&p.session_id).exec(tx).await?;
        Ok::<_, Error>(())
    }).await?;
    auth.session_response("")
}

#[derive(Deserialize)]
struct PasswordChange {
    old_password: String,
    new_password: String,
}

async fn change_password(
    State(auth): State<AuthService>,
    Web(p): Web,
    Input(input): Input<PasswordChange>,
) -> Result<Response> {
    auth.policy.limit("verification", &p.user_id, 10)?;
    auth.change_password(&p, &input.old_password, &input.new_password)
        .await?;
    auth.session_response("")
}

#[derive(Deserialize)]
struct Verification {
    password: String,
    operation: String,
}

fn operation(name: String) -> Result<String> {
    match name.as_str() {
        "pair" | "rotate_key" | "bind" | "unbind" | "delete_account" => Ok(name),
        _ => Err(Error::Invalid),
    }
}

async fn reauth(
    State(auth): State<AuthService>,
    Web(p): Web,
    Input(input): Input<Verification>,
) -> Result<Json<Value>> {
    auth.policy.limit("verification", &p.user_id, 10)?;
    let op = operation(input.operation)?;
    auth.verify_password(&p, &input.password).await?;
    auth.policy.approve(&p, op)?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Start {
    Login,
    Reauth { operation: String },
    Bind,
}

async fn start(
    State(auth): State<AuthService>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Input(input): Input<Start>,
) -> Result<Response> {
    let action = match input {
        Start::Login => Action::Login,
        Start::Bind => {
            let p = auth.web_session(&headers).await?;
            auth.policy.consume(&p, "bind")?;
            Action::Bind(p)
        }
        Start::Reauth { operation: op } => {
            let p = auth.web_session(&headers).await?;
            auth.policy.limit("verification", &p.user_id, 10)?;
            Action::Reauth(p, operation(op)?)
        }
    };
    let (url, browser) = auth.flows.start(&auth.config, &provider, action).await?;
    let mut response = Json(json!({"url": url})).into_response();
    auth.set_cookie(&mut response, FLOW, &browser)?;
    Ok(response)
}

#[derive(Deserialize)]
struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(auth): State<AuthService>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    params: std::result::Result<Query<Callback>, QueryRejection>,
) -> Response {
    let result: Result<Response> = async {
        let Query(params) = params.map_err(|_| Error::Invalid)?;
        let browser = auth.cookie(&headers, FLOW)?;
        let code = params
            .code
            .filter(|_| params.error.is_none())
            .unwrap_or_default();
        let (action, identity) = auth
            .flows
            .finish(&auth.config, &provider, browser, &params.state, &code)
            .await?;
        let mut response = Redirect::to("/auth/complete").into_response();
        match action {
            Action::Login => {
                let raw = auth.external_login(&identity).await?;
                auth.set_cookie(&mut response, SESSION, &raw)?;
            }
            Action::Bind(original) => {
                let current = auth.web_session(&headers).await?;
                if current != original {
                    return Err(Error::Forbidden);
                }
                auth.bind(&current, &identity).await?;
            }
            Action::Reauth(original, op) => {
                let current = auth.web_session(&headers).await?;
                if current != original {
                    return Err(Error::Forbidden);
                }
                auth.verify_identity(&current, &identity).await?;
                auth.policy.approve(&current, op)?;
            }
        }
        auth.set_cookie(&mut response, FLOW, "")?;
        Ok(response)
    }
    .await;
    result.unwrap_or_else(|_| Redirect::to("/auth/failed").into_response())
}

async fn account(State(auth): State<AuthService>, Web(p): Web) -> Result<Json<Value>> {
    let id = p.user_id.as_str();
    let (user, username, rotated_at) = auth
        .db
        .read(async |conn| {
            let user = User::filter_by_user_id(id).get(conn).await?;
            let local = LocalAccount::filter_by_user_id(id)
                .first()
                .exec(conn)
                .await?;
            let key = PairKey::filter_by_user_id(id).first().exec(conn).await?;
            Ok((user, local.map(|a| a.username), key.map(|k| k.rotated_at)))
        })
        .await?;
    let identities = auth.identities(&p).await?;
    Ok(Json(json!({
        "id": user.user_id, "name": user.name, "email": user.email, "picture": user.picture,
        "username": username, "identities": identities, "key_rotated_at": rotated_at,
        "allow_account_deletion": auth.config.data.allow_account_deletion
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: Option<String>,
    email: Option<String>,
    picture: Option<String>,
}

async fn edit(
    State(auth): State<AuthService>,
    Web(p): Web,
    Input(input): Input<Profile>,
) -> Result<Json<Value>> {
    if [&input.name, &input.email, &input.picture]
        .into_iter()
        .flatten()
        .any(|value| value.contains(char::is_control))
        || input.picture.as_deref().is_some_and(|s| {
            !s.is_empty()
                && !url::Url::parse(s).is_ok_and(|url| {
                    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
                })
        })
    {
        return Err(Error::Invalid);
    }
    auth.db
        .write_checked(Some(&p.user_id), async |tx| {
            require_session(tx, &p).await?;
            for (column, value) in [
                ("name", input.name),
                ("email", input.email),
                ("picture", input.picture),
            ] {
                if let Some(value) = value {
                    let expr = if column == "name" {
                        "$1"
                    } else {
                        "NULLIF($1, '')"
                    };
                    sql::statement(format!(
                        "UPDATE users SET {column} = {expr} WHERE user_id = $2"
                    ))
                    .bind(value)
                    .bind(&p.user_id)
                    .exec(tx)
                    .await?;
                }
            }
            Ok(Json(json!({})))
        })
        .await
}

async fn unbind(
    State(auth): State<AuthService>,
    Web(p): Web,
    Input(identity): Input<Identity>,
) -> Result<Json<Value>> {
    auth.policy.consume(&p, "unbind")?;
    auth.unbind(&p, &identity).await?;
    Ok(Json(json!({})))
}

fn with_qr(mut value: Value) -> Result<Json<Value>> {
    let link = value["link"].as_str().ok_or(Error::Internal)?;
    let mut deep_link = url::Url::parse("quietmd://open").map_err(|_| Error::Internal)?;
    deep_link
        .query_pairs_mut()
        .append_pair("view", "sync")
        .append_pair("connect", link);
    let code = QrCode::new(deep_link.as_str()).map_err(|_| Error::Invalid)?;
    value["qr_svg"] = code.render::<svg::Color>().build().into();
    Ok(Json(value))
}

async fn pair(State(auth): State<AuthService>, Web(p): Web) -> Result<Json<Value>> {
    auth.policy.consume(&p, "pair")?;
    with_qr(auth.pair_code(&p).await?)
}

async fn rotate(State(auth): State<AuthService>, Web(p): Web) -> Result<Json<Value>> {
    auth.policy.consume(&p, "rotate_key")?;
    with_qr(auth.rotate_key(&p).await?)
}

async fn devices(State(auth): State<AuthService>, Web(p): Web) -> Result<Json<Value>> {
    auth.devices(&p).await.map(Json)
}

async fn revoke_device(
    State(auth): State<AuthService>,
    Web(p): Web,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    auth.revoke_devices(&p, None, Some(&id)).await.map(Json)
}

async fn revoke_session(
    State(auth): State<AuthService>,
    Web(p): Web,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    auth.revoke_devices(&p, Some(&id), None).await.map(Json)
}

async fn revoke_all(State(auth): State<AuthService>, Web(p): Web) -> Result<Json<Value>> {
    auth.revoke_devices(&p, None, None).await.map(Json)
}
