use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use ipnet::IpNet;
use serde::Deserialize;
use url::{Host, Url};

use super::{ConfigError, required, resolve_path};

#[derive(Debug)]
pub struct Server {
    pub public_url: Url,
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub allowed_origins: Vec<Url>,
    pub trusted_proxies: Vec<IpNet>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawServer {
    public_url: Option<String>,
    listen: Option<SocketAddr>,
    data_dir: Option<String>,
    allowed_origins: Option<Vec<String>>,
    #[serde(default)]
    trusted_proxies: Vec<String>,
}

impl RawServer {
    pub(super) fn validate(self, base: &Path, logs: &Observability) -> Result<Server, ConfigError> {
        let field = "server.public_url";
        let public_url = origin(&required(self.public_url, field)?, field)?;
        let loopback = match public_url.host() {
            Some(Host::Domain("localhost")) => true,
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if public_url.scheme() == "http" && !loopback {
            return Err(ConfigError::field(
                field,
                "HTTP is only allowed on loopback hosts",
            ));
        }

        let listen = self
            .listen
            .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 8080)));
        if let Some(metrics) = logs.metrics_listen
            && listeners_overlap(listen, metrics)
        {
            return Err(ConfigError::field(
                "observability.metrics_listen",
                "conflicts with server.listen",
            ));
        }

        let data_dir = resolve_path(
            base,
            self.data_dir.as_deref().unwrap_or("data"),
            "server.data_dir",
        )?;
        if data_dir.exists() && !data_dir.is_dir() {
            return Err(ConfigError::field(
                "server.data_dir",
                "expected a directory",
            ));
        }
        let allowed_origins = self
            .allowed_origins
            .unwrap_or_else(|| vec!["https://app.quiet.md".into()])
            .iter()
            .enumerate()
            .map(|(i, raw)| origin(raw, &format!("server.allowed_origins[{i}]")))
            .collect::<Result<_, _>>()?;
        let trusted_proxies = self
            .trusted_proxies
            .iter()
            .enumerate()
            .map(|(i, raw)| {
                raw.parse::<IpNet>()
                    .or_else(|_| raw.parse::<IpAddr>().map(IpNet::from))
                    .map_err(|_| {
                        ConfigError::field(
                            format!("server.trusted_proxies[{i}]"),
                            "expected an IP address or CIDR",
                        )
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Server {
            public_url,
            listen,
            data_dir,
            allowed_origins,
            trusted_proxies,
        })
    }
}

fn listeners_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    let (left, right) = (a.ip().to_canonical(), b.ip().to_canonical());
    a.port() != 0
        && a.port() == b.port()
        && left.is_ipv4() == right.is_ipv4()
        && (left == right || left.is_unspecified() || right.is_unspecified())
}

fn origin(raw: &str, field: &str) -> Result<Url, ConfigError> {
    let invalid = || {
        ConfigError::field(
            field,
            "expected an HTTP(S) origin without credentials, wildcard, subpath, query or fragment",
        )
    };
    // Check the original path before URL normalization can remove dot segments.
    let (_, authority) = raw.split_once("://").ok_or_else(invalid)?;
    if authority
        .strip_suffix('/')
        .unwrap_or(authority)
        .contains(['/', '\\', '@', '?', '#', '*'])
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    Url::parse(raw)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && !url.host_str().unwrap_or_default().contains('*')
        })
        .ok_or_else(invalid)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Observability {
    pub log_level: LogLevel,
    pub log_format: LogFormat,
    pub metrics_listen: Option<SocketAddr>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}
