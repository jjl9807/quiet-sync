mod routes;

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use openidconnect::{
    AccessToken, Audience, EmptyAdditionalClaims, PrivateSigningKey, StandardClaims,
    SubjectIdentifier,
    core::{
        CoreIdToken, CoreIdTokenClaims, CoreJsonWebKeySet, CoreJwsSigningAlgorithm,
        CoreRsaPrivateSigningKey,
    },
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use serde_json::json;
use url::{Url, form_urlencoded};

use super::*;

type Params = HashMap<String, String>;

#[derive(Default)]
struct Grant {
    params: Params,
    id_token: Option<String>,
    userinfo: Value,
}

async fn exchange(
    State(grant): State<Arc<Mutex<Grant>>>,
    headers: HeaderMap,
    body: String,
) -> Json<Value> {
    let grant = grant.lock().unwrap();
    let form: Params = form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], "test-code");
    assert_eq!(form["redirect_uri"], grant.params["redirect_uri"]);
    assert_eq!(headers["authorization"], "Basic Y2xpZW50OnNlY3JldA==");
    let verifier = PkceCodeVerifier::new(form["code_verifier"].clone());
    assert_eq!(
        PkceCodeChallenge::from_code_verifier_sha256(&verifier).as_str(),
        grant.params["code_challenge"]
    );
    let mut response = json!({"access_token":"test-access","token_type":"Bearer"});
    if let Some(id) = &grant.id_token {
        response["id_token"] = json!(id);
    }
    Json(response)
}

struct Idp {
    _tmp: tempfile::TempDir,
    flows: Flows,
    config: Config,
    issuer: String,
    grant: Arc<Mutex<Grant>>,
}

impl Idp {
    async fn start(keys: CoreJsonWebKeySet) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let metadata = json!({
            "issuer": issuer,
            "authorization_endpoint": "https://id.example/auth",
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/keys"),
            "response_types_supported":["code"],
            "subject_types_supported":["public"],
            "id_token_signing_alg_values_supported":["RS256"]
        });
        let grant = Arc::new(Mutex::new(Grant::default()));
        let info = grant.clone();
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || async move { Json(metadata) }),
            )
            .route("/keys", get(move || async move { Json(keys) }))
            .route("/token", post(exchange))
            .route(
                "/user",
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer test-access");
                    Json(info.lock().unwrap().userinfo.clone())
                }),
            )
            .with_state(grant.clone());
        tokio::spawn(axum::serve(listener, app).into_future());
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("config.toml");
        std::fs::write(
            &file,
            r#"
            [server]
            public_url = "https://sync.example"
            [[auth.providers]]
            type = "oidc"
            name = "oidc"
            client_id = "client"
            client_secret = "secret"
            issuer = "https://id.example"
            [[auth.providers]]
            type = "oauth2"
            name = "oauth"
            client_id = "client"
            client_secret = "secret"
            authorization_url = "https://id.example/auth"
            token_url = "https://id.example/token"
            userinfo_url = "https://id.example/user"
            user_id_pointer = "/accounts/0/id"
        "#,
        )
        .unwrap();
        // Only the test client can reach the local HTTP fixture. Production config and transport require HTTPS.
        let mut config = Config::load(file).unwrap();
        config.auth.providers[0].kind = ProviderKind::Oidc {
            issuer: issuer.clone(),
        };
        if let ProviderKind::OAuth2 {
            token_url,
            userinfo_url,
            ..
        } = &mut config.auth.providers[1].kind
        {
            *token_url = format!("{issuer}/token");
            *userinfo_url = format!("{issuer}/user");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let flows = Flows {
            http: OnceLock::from(Some(client)),
            ..Flows::default()
        };
        Self {
            _tmp: tmp,
            flows,
            config,
            issuer,
            grant,
        }
    }

    async fn begin(&self, provider: &str, action: Action) -> (String, String) {
        let (url, browser) = self
            .flows
            .start(&self.config, provider, action)
            .await
            .unwrap();
        let params: Params = Url::parse(&url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(
            params["redirect_uri"],
            format!("https://sync.example/auth/callback/{provider}")
        );
        let state = params["state"].clone();
        self.grant.lock().unwrap().params = params;
        (browser, state)
    }

    async fn finish(
        &self,
        provider: &str,
        browser: &str,
        state: &str,
    ) -> Result<(Action, Identity)> {
        self.flows
            .finish(&self.config, provider, browser, state, "test-code")
            .await
    }
}

#[tokio::test]
async fn oauth_binds_the_browser_provider_action_and_stable_id_once() {
    let idp = Idp::start(CoreJsonWebKeySet::new(vec![])).await;
    let principal = Principal {
        user_id: "alice".into(),
        session_id: "session-1".into(),
        device_id: None,
        scope: "web",
    };
    let (browser, state) = idp.begin("oauth", Action::Bind(principal.clone())).await;
    idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":123}]});
    assert!(idp.finish("oauth", "other", &state).await.is_err());
    assert!(idp.finish("oidc", &browser, &state).await.is_err());
    let (action, identity) = idp.finish("oauth", &browser, &state).await.unwrap();
    assert!(matches!(action, Action::Bind(p) if p == principal));
    assert_eq!(
        identity,
        Identity {
            provider: "oauth".into(),
            subject: "123".into()
        }
    );
    assert!(idp.finish("oauth", &browser, &state).await.is_err());

    for invalid in [json!(false), json!(1.5), json!(" "), Value::Null] {
        let (browser, state) = idp.begin("oauth", Action::Login).await;
        idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":invalid}]});
        assert!(idp.finish("oauth", &browser, &state).await.is_err());
        assert!(idp.flows.pending.lock().unwrap().is_empty());
    }
    let (browser, state) = idp.begin("oauth", Action::Login).await;
    idp.flows
        .pending
        .lock()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()
        .expires = now();
    assert!(idp.finish("oauth", &browser, &state).await.is_err());
}

#[tokio::test]
async fn oidc_verifies_signed_claims_against_the_original_request() {
    let key = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
    let pem = key.to_pkcs1_pem(LineEnding::LF).unwrap();
    let signer = CoreRsaPrivateSigningKey::from_pem(&pem, None).unwrap();
    let idp = Idp::start(CoreJsonWebKeySet::new(vec![signer.as_verification_key()])).await;
    for case in [
        "ok", "nonce", "azp", "issuer", "audience", "expired", "access",
    ] {
        let (browser, state) = idp.begin("oidc", Action::Login).await;
        let nonce = idp.grant.lock().unwrap().params["nonce"].clone();
        let now = Utc::now();
        let expiry = if case == "expired" {
            now - TimeDelta::minutes(1)
        } else {
            now + TimeDelta::minutes(5)
        };
        let claims = CoreIdTokenClaims::new(
            IssuerUrl::new(if case == "issuer" {
                format!("{}/", idp.issuer)
            } else {
                idp.issuer.clone()
            })
            .unwrap(),
            vec![Audience::new(
                if case == "audience" {
                    "other"
                } else {
                    "client"
                }
                .into(),
            )],
            expiry,
            now,
            StandardClaims::new(SubjectIdentifier::new("stable-id".into())),
            EmptyAdditionalClaims {},
        )
        .set_nonce(Some(Nonce::new(if case == "nonce" {
            "other".into()
        } else {
            nonce
        })))
        .set_authorized_party(Some(ClientId::new(
            if case == "azp" { "other" } else { "client" }.into(),
        )));
        let token = AccessToken::new(
            if case == "access" {
                "other"
            } else {
                "test-access"
            }
            .into(),
        );
        let signed = CoreIdToken::new(
            claims,
            &signer,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            Some(&token),
            None,
        )
        .unwrap();
        idp.grant.lock().unwrap().id_token = Some(signed.to_string());
        let result = idp.finish("oidc", &browser, &state).await;
        if case == "ok" {
            assert_eq!(result.unwrap().1.subject, "stable-id");
        } else {
            assert!(matches!(result, Err(Error::Unauthorized)), "{case}");
        }
    }
}
