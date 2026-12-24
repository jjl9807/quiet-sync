//! Short-lived authorization code flows. Identity binding and session issuance happen after verification.

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet,
    EndpointNotSet, EndpointSet, HttpRequest, HttpResponse, PkceCodeChallenge, PkceCodeVerifier,
    RedirectUrl, Scope, TokenResponse as _, TokenUrl, basic::BasicClient, http,
};
use openidconnect::{
    AccessTokenHash, IssuerUrl, JwsSigningAlgorithm, Nonce, TokenResponse as _,
    core::{CoreAuthenticationFlow, CoreClient, CoreClientAuthMethod, CoreProviderMetadata},
};
use serde_json::Value;

use super::{Error, Identity, Principal, Result, digest, now, token};
use crate::config::{Config, Provider, ProviderKind};

const FLOW_TTL_MS: i64 = 5 * 60_000;
const MAX_FLOWS: usize = 512;
const MAX_RESPONSE: usize = 512 * 1024;

type OidcClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;
type OAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub(super) enum Action {
    Login,
    Bind(Principal),
    Reauth(Principal, String),
}

enum Exchange {
    Oidc(Box<OidcClient>, Nonce),
    OAuth2(Box<OAuthClient>),
}

struct Pending {
    action: Action,
    provider: String,
    browser: String,
    expires: i64,
    verifier: PkceCodeVerifier,
    exchange: Exchange,
}

#[derive(Default)]
pub(super) struct Flows {
    http: OnceLock<Option<reqwest::Client>>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl Flows {
    pub(super) async fn start(
        &self,
        config: &Config,
        provider_id: &str,
        action: Action,
    ) -> Result<(String, String)> {
        let provider = provider(config, provider_id)?;
        let callback = config
            .server
            .public_url
            .join(&format!("/auth/callback/{provider_id}"))
            .map_err(|_| Error::Internal)?;
        let redirect = RedirectUrl::from_url(callback);
        let client_id = ClientId::new(provider.client_id.clone());
        let secret = ClientSecret::new(provider.client_secret.expose().to_owned());
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let scopes = provider.scopes.iter().cloned().map(Scope::new);
        let (url, state, exchange) = match &provider.kind {
            ProviderKind::Oidc { issuer } => {
                let metadata = CoreProviderMetadata::discover_async(
                    IssuerUrl::new(issuer.clone()).map_err(|_| Error::Invalid)?,
                    self,
                )
                .await
                .map_err(|_| Error::Unavailable)?;
                let auth = match metadata.token_endpoint_auth_methods_supported() {
                    None => AuthType::BasicAuth,
                    Some(methods) if methods.contains(&CoreClientAuthMethod::ClientSecretBasic) => {
                        AuthType::BasicAuth
                    }
                    Some(methods) if methods.contains(&CoreClientAuthMethod::ClientSecretPost) => {
                        AuthType::RequestBody
                    }
                    _ => return Err(Error::Unavailable),
                };
                let client = CoreClient::from_provider_metadata(metadata, client_id, Some(secret))
                    .set_auth_type(auth)
                    .set_redirect_uri(redirect)
                    .disable_openid_scope();
                let (url, state, nonce) = client
                    .authorize_url(
                        CoreAuthenticationFlow::AuthorizationCode,
                        CsrfToken::new_random,
                        Nonce::new_random,
                    )
                    .add_scopes(scopes)
                    .set_pkce_challenge(challenge)
                    .url();
                (url, state, Exchange::Oidc(Box::new(client), nonce))
            }
            ProviderKind::OAuth2 {
                authorization_url,
                token_url,
                ..
            } => {
                let client = BasicClient::new(client_id)
                    .set_client_secret(secret)
                    .set_auth_uri(
                        AuthUrl::new(authorization_url.clone()).map_err(|_| Error::Invalid)?,
                    )
                    .set_token_uri(TokenUrl::new(token_url.clone()).map_err(|_| Error::Invalid)?)
                    .set_redirect_uri(redirect);
                let (url, state) = client
                    .authorize_url(CsrfToken::new_random)
                    .add_scopes(scopes)
                    .set_pkce_challenge(challenge)
                    .url();
                (url, state, Exchange::OAuth2(Box::new(client)))
            }
        };
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::Unavailable);
        }
        let browser = token("");
        let current = now();
        let mut pending = self.pending.lock().map_err(|_| Error::Internal)?;
        pending.retain(|_, flow| flow.expires > current);
        if pending.len() >= MAX_FLOWS {
            return Err(Error::RateLimited);
        }
        pending.insert(
            digest("auth-state", state.secret()),
            Pending {
                action,
                provider: provider_id.to_owned(),
                browser: digest("auth-browser", &browser),
                expires: current + FLOW_TTL_MS,
                verifier,
                exchange,
            },
        );
        Ok((url.into(), browser))
    }

    pub(super) async fn finish(
        &self,
        config: &Config,
        provider_id: &str,
        browser: &str,
        state: &str,
        code: &str,
    ) -> Result<(Action, Identity)> {
        let provider = provider(config, provider_id)?;
        // Consume the flow before the first await. A failed exchange must not leave a reusable state.
        let flow = {
            let mut pending = self.pending.lock().map_err(|_| Error::Internal)?;
            let key = digest("auth-state", state);
            let flow = pending.get(&key).ok_or(Error::Unauthorized)?;
            if flow.provider != provider_id || flow.browser != digest("auth-browser", browser) {
                return Err(Error::Unauthorized);
            }
            pending.remove(&key).ok_or(Error::Unauthorized)?
        };
        if flow.expires <= now() || code.trim().is_empty() {
            return Err(Error::Unauthorized);
        }
        let code = AuthorizationCode::new(code.to_owned());
        let subject = match (flow.exchange, &provider.kind) {
            (Exchange::Oidc(client, nonce), ProviderKind::Oidc { issuer }) => {
                let response = client
                    .exchange_code(code)
                    .map_err(|_| Error::Unavailable)?
                    .set_pkce_verifier(flow.verifier)
                    .request_async(self)
                    .await
                    .map_err(|_| Error::Unauthorized)?;
                let id = response.id_token().ok_or(Error::Unauthorized)?;
                let algorithm = id.signing_alg().map_err(|_| Error::Unauthorized)?;
                if algorithm.key_type().is_none() || algorithm.uses_shared_secret() {
                    return Err(Error::Unauthorized);
                }
                let verifier = client.id_token_verifier();
                let claims = id
                    .claims(&verifier, &nonce)
                    .map_err(|_| Error::Unauthorized)?;
                // The verifier checks signature, issuer, audience, expiry and nonce, leaving azp policy to the client.
                let party = claims.authorized_party();
                if claims.issuer().as_str() != issuer
                    || party.is_some_and(|id| id.as_str() != provider.client_id)
                    || (claims.audiences().len() > 1 && party.is_none())
                {
                    return Err(Error::Unauthorized);
                }
                if let Some(expected) = claims.access_token_hash() {
                    let key = id.signing_key(&verifier).map_err(|_| Error::Unauthorized)?;
                    let hash = AccessTokenHash::from_token(response.access_token(), algorithm, key)
                        .map_err(|_| Error::Unauthorized)?;
                    if hash != *expected {
                        return Err(Error::Unauthorized);
                    }
                }
                claims.subject().as_str().to_owned()
            }
            (
                Exchange::OAuth2(client),
                ProviderKind::OAuth2 {
                    userinfo_url,
                    user_id_pointer,
                    ..
                },
            ) => {
                let response = client
                    .exchange_code(code)
                    .set_pkce_verifier(flow.verifier)
                    .request_async(self)
                    .await
                    .map_err(|_| Error::Unauthorized)?;
                let token = response.access_token().secret();
                if token.trim().is_empty()
                    || !response
                        .token_type()
                        .as_ref()
                        .eq_ignore_ascii_case("bearer")
                {
                    return Err(Error::Unauthorized);
                }
                let request = http::Request::get(userinfo_url)
                    .header(http::header::ACCEPT, "application/json")
                    .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Vec::new())
                    .map_err(|_| Error::Unauthorized)?;
                let info = self.send(request).await?;
                if !info.status().is_success() {
                    return Err(Error::Unauthorized);
                }
                let body: Value =
                    serde_json::from_slice(info.body()).map_err(|_| Error::Unauthorized)?;
                match body.pointer(user_id_pointer) {
                    Some(Value::String(id)) => id.clone(),
                    Some(Value::Number(id)) if id.is_i64() || id.is_u64() => id.to_string(),
                    _ => return Err(Error::Unauthorized),
                }
            }
            _ => return Err(Error::Unauthorized),
        };
        if subject.trim().is_empty() {
            return Err(Error::Unauthorized);
        }
        Ok((
            flow.action,
            Identity {
                provider: flow.provider,
                subject,
            },
        ))
    }

    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        let client = self
            .http
            .get_or_init(|| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .https_only(true)
                    .user_agent(concat!("quiet-sync/", env!("CARGO_PKG_VERSION")))
                    .timeout(Duration::from_secs(10))
                    .build()
                    .ok()
            })
            .as_ref()
            .ok_or(Error::Internal)?;
        let request = reqwest::Request::try_from(request).map_err(|_| Error::Invalid)?;
        let mut response = client
            .execute(request)
            .await
            .map_err(|_| Error::Unavailable)?;
        let mut result = http::Response::builder().status(response.status());
        *result.headers_mut().ok_or(Error::Internal)? = std::mem::take(response.headers_mut());
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if body.len() + chunk.len() > MAX_RESPONSE {
                return Err(Error::Unavailable);
            }
            body.extend_from_slice(&chunk);
        }
        result.body(body).map_err(|_| Error::Internal)
    }
}

impl<'c> oauth2::AsyncHttpClient<'c> for Flows {
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse>> + Send + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(self.send(request))
    }
}

fn provider<'a>(config: &'a Config, id: &str) -> Result<&'a Provider> {
    config
        .auth
        .providers
        .iter()
        .find(|p| p.id == id)
        .ok_or(Error::NotFound)
}
