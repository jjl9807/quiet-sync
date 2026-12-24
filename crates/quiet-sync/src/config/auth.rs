use std::{collections::HashSet, fmt};

use serde::Deserialize;
use url::Url;

use super::{ConfigError, DAY_MS, HOUR_MS, MINUTE_MS, Secret, duration, required};

#[derive(Debug)]
pub struct Auth {
    pub password: Password,
    pub web_session_hours: i64,
    pub device_idle_days: i64,
    pub pair_code_minutes: i64,
    pub providers: Vec<Provider>,
}

impl Auth {
    pub fn registration_enabled(&self) -> bool {
        self.password.enabled && self.password.allow_registration
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Password {
    pub enabled: bool,
    pub allow_registration: bool,
}

impl Default for Password {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_registration: false,
        }
    }
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provisioning {
    #[default]
    AutoCreate,
    BindOnly,
}

#[derive(Debug)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub client_id: String,
    pub client_secret: Secret,
    pub provisioning: Provisioning,
    pub scopes: Vec<String>,
    pub kind: ProviderKind,
}

pub enum ProviderKind {
    Oidc {
        issuer: String,
    },
    OAuth2 {
        authorization_url: String,
        token_url: String,
        userinfo_url: String,
        user_id_pointer: String,
    },
}

// Endpoint queries can contain credentials.
impl fmt::Debug for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Oidc { .. } => "Oidc",
            Self::OAuth2 { .. } => "OAuth2",
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawAuth {
    password: Password,
    web_session_hours: Option<i64>,
    device_idle_days: Option<i64>,
    pair_code_minutes: Option<i64>,
    providers: Vec<RawProvider>,
}

impl RawAuth {
    pub(super) fn validate(self) -> Result<Auth, ConfigError> {
        let mut ids = HashSet::new();
        let mut providers = Vec::new();
        for (i, raw) in self.providers.into_iter().enumerate() {
            if let Some(provider) = raw.validate(i, &mut ids)? {
                providers.push(provider);
            }
        }
        if !self.password.enabled && providers.is_empty() {
            return Err(ConfigError::field(
                "auth",
                "enable at least one login method",
            ));
        }
        Ok(Auth {
            password: self.password,
            providers,
            web_session_hours: duration(
                self.web_session_hours.unwrap_or(168),
                HOUR_MS,
                "auth.web_session_hours",
            )?,
            device_idle_days: duration(
                self.device_idle_days.unwrap_or(90),
                DAY_MS,
                "auth.device_idle_days",
            )?,
            pair_code_minutes: duration(
                self.pair_code_minutes.unwrap_or(10),
                MINUTE_MS,
                "auth.pair_code_minutes",
            )?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ProviderType {
    Oidc,
    OAuth2,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvider {
    #[serde(rename = "type")]
    kind: Option<ProviderType>,
    enabled: Option<bool>,
    id: Option<String>,
    name: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    #[serde(default)]
    provisioning: Provisioning,
    scopes: Option<Vec<String>>,
    issuer: Option<String>,
    authorization_url: Option<String>,
    token_url: Option<String>,
    userinfo_url: Option<String>,
    user_id_pointer: Option<String>,
}

impl RawProvider {
    fn validate(
        self,
        index: usize,
        ids: &mut HashSet<String>,
    ) -> Result<Option<Provider>, ConfigError> {
        let field = |key: &str| format!("auth.providers[{index}].{key}");
        let kind = self
            .kind
            .ok_or_else(|| ConfigError::field(field("type"), "expected oidc or oauth2"))?;
        let name = required(self.name, &field("name"))?;
        let id = self.id.unwrap_or_else(|| name.clone());
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(ConfigError::field(
                field("id"),
                "expected ASCII letters, digits, '-' or '_'",
            ));
        }
        if !ids.insert(id.clone()) {
            return Err(ConfigError::field(field("id"), "duplicate provider ID"));
        }
        if self.enabled == Some(false) {
            return Ok(None);
        }

        let client_id = required(self.client_id, &field("client_id"))?;
        let client_secret = Secret::new(required(self.client_secret, &field("client_secret"))?);
        let (kind, scopes) = match kind {
            ProviderType::Oidc => {
                for (key, value) in [
                    ("authorization_url", self.authorization_url),
                    ("token_url", self.token_url),
                    ("userinfo_url", self.userinfo_url),
                    ("user_id_pointer", self.user_id_pointer),
                ] {
                    if value.is_some() {
                        return Err(ConfigError::field(field(key), "only valid for OAuth 2.0"));
                    }
                }
                let scopes = self.scopes.unwrap_or_else(|| vec!["openid".into()]);
                if !scopes.iter().any(|s| s == "openid") {
                    return Err(ConfigError::field(field("scopes"), "must include openid"));
                }
                let issuer = endpoint(self.issuer, &field("issuer"))?;
                if issuer.contains('?') {
                    return Err(ConfigError::field(
                        field("issuer"),
                        "query strings are not allowed",
                    ));
                }
                (ProviderKind::Oidc { issuer }, scopes)
            }
            ProviderType::OAuth2 => {
                if self.issuer.is_some() {
                    return Err(ConfigError::field(field("issuer"), "only valid for OIDC"));
                }
                let pointer = required(self.user_id_pointer, &field("user_id_pointer"))?;
                if !pointer.starts_with('/')
                    || !pointer
                        .split('~')
                        .skip(1)
                        .all(|s| s.starts_with(['0', '1']))
                {
                    return Err(ConfigError::field(
                        field("user_id_pointer"),
                        "expected a JSON Pointer",
                    ));
                }
                let kind = ProviderKind::OAuth2 {
                    authorization_url: endpoint(
                        self.authorization_url,
                        &field("authorization_url"),
                    )?,
                    token_url: endpoint(self.token_url, &field("token_url"))?,
                    userinfo_url: endpoint(self.userinfo_url, &field("userinfo_url"))?,
                    user_id_pointer: pointer,
                };
                (kind, self.scopes.unwrap_or_default())
            }
        };
        Ok(Some(Provider {
            id,
            name,
            client_id,
            client_secret,
            provisioning: self.provisioning,
            scopes,
            kind,
        }))
    }
}

fn endpoint(value: Option<String>, path: &str) -> Result<String, ConfigError> {
    let raw = required(value, path)?;
    let https = raw.split_once("://").is_some_and(|(scheme, rest)| {
        scheme.eq_ignore_ascii_case("https") && !rest.starts_with('/')
    });
    let valid = Url::parse(&raw).is_ok_and(|url| {
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    });
    if !https
        || !valid
        || raw.contains('\\')
        || raw.contains(|c: char| c.is_control() || c.is_whitespace())
    {
        return Err(ConfigError::field(
            path,
            "expected an HTTPS URL without credentials or fragment",
        ));
    }
    // OIDC compares the original issuer exactly, including the presence of a trailing slash.
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OIDC: &str = r#"
        [[providers]]
        type = "oidc"
        name = "Team_A"
        issuer = "https://Id.example.org"
        client_id = "quiet"
        client_secret = "example-secret"
    "#;

    const OAUTH: &str = r#"
        [[providers]]
        type = "oauth2"
        name = "Team Login"
        id = "team_a"
        client_id = "quiet"
        client_secret = "example-secret"
        authorization_url = "https://id.example.org/auth"
        token_url = "https://id.example.org/token"
        userinfo_url = "https://id.example.org/user"
        user_id_pointer = "/account/a~0b~1c"
        provisioning = "bind_only"
    "#;

    fn parse(input: &str) -> Result<Auth, ConfigError> {
        toml::from_str::<RawAuth>(input).unwrap().validate()
    }

    #[test]
    fn password_defaults_and_duration_bounds() {
        let auth = parse("").unwrap();
        assert!(auth.password.enabled && !auth.registration_enabled());
        assert!(
            parse("password.allow_registration = true")
                .unwrap()
                .registration_enabled()
        );
        assert_eq!(auth.web_session_hours, 168);
        assert_eq!(auth.device_idle_days, 90);
        assert_eq!(auth.pair_code_minutes, 10);
        for input in [
            "web_session_hours = 0",
            "device_idle_days = 106751991168",
            "pair_code_minutes = -1",
        ] {
            assert!(parse(input).is_err());
        }
    }

    #[test]
    fn external_login_preserves_order_and_issuer_spelling() {
        let auth = parse(&format!(
            "[password]\nenabled = false\nallow_registration = true\n{OIDC}{OAUTH}"
        ))
        .unwrap();
        assert!(auth.password.allow_registration && !auth.registration_enabled());
        let [oidc, oauth] = auth.providers.as_slice() else {
            panic!("expected two providers")
        };
        assert_eq!(oidc.id, "Team_A");
        assert_eq!(oidc.scopes, ["openid"]);
        assert_eq!(oidc.provisioning, Provisioning::AutoCreate);
        assert!(
            matches!(&oidc.kind, ProviderKind::Oidc { issuer } if issuer == "https://Id.example.org")
        );
        assert_eq!(oauth.id, "team_a");
        assert!(oauth.scopes.is_empty());
        assert_eq!(oauth.provisioning, Provisioning::BindOnly);
        assert_eq!(oauth.client_secret.expose(), "example-secret");
        assert!(!format!("{auth:?}").contains("example-secret"));
    }

    #[test]
    fn disabled_providers_reserve_ids_but_cannot_enable_login() {
        let disabled =
            "[[providers]]\ntype = 'oidc'\nname = 'Team_A'\nenabled = false\nissuer = 'unused'\n";
        assert!(parse(disabled).unwrap().providers.is_empty());
        assert!(parse(&disabled.replace("type = 'oidc'", "")).is_err());
        assert!(parse(&format!("password.enabled = false\n{disabled}")).is_err());
        assert!(parse(&format!("{disabled}{OIDC}")).is_err());
        assert!(parse(&format!("{disabled}id = 'bad id'")).is_err());
        for bad in [
            "typo = true",
            "client_secret = 123",
            "provisioning = 'unknown'",
        ] {
            assert!(toml::from_str::<RawAuth>(&format!("{disabled}{bad}")).is_err());
        }
    }

    #[test]
    fn enabled_providers_require_valid_credentials_and_protocol_fields() {
        for input in [
            OIDC.replace("example-secret", ""),
            OIDC.replace(".org", ".org?key=value"),
            format!("{OIDC}scopes = ['email']"),
            format!("{OIDC}token_url = 'https://id.example.org/token'"),
            OAUTH.replace("https://", "http://"),
            OAUTH.replace("/account/a~0b~1c", "/id~2"),
            OAUTH.replace("/account/a~0b~1c", "id"),
            format!("{OAUTH}issuer = 'https://id.example.org'"),
        ] {
            let err = parse(&input).unwrap_err().to_string();
            assert!(err.contains("auth.providers[0].") && !err.contains("example-secret"));
        }
    }
}
