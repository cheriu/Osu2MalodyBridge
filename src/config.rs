use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::warn;

#[derive(Deserialize, Clone, Debug)]
pub struct Config {
    pub server: ServerConfig,
    pub malody: MalodyConfig,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ServerConfig {
    /// IP address to bind the listener to. Defaults to `::` (all interfaces).
    /// Examples: `127.0.0.1`, `0.0.0.0`, `::`
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Full public origin (scheme + host + optional port) used to build client
    /// download URLs, e.g. `https://o2m.example.com` behind a reverse proxy or
    /// `http://192.168.1.100:8081` on a LAN. Must be reachable from clients.
    pub public_base_url: String,
    /// Path to TLS certificate (PEM). Enables HTTPS when both cert and key are set.
    #[serde(default)]
    pub tls_cert: Option<String>,
    /// Path to TLS private key (PEM).
    #[serde(default)]
    pub tls_key: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct MalodyConfig {
    pub server: MalodyServerConfig,
    pub osu: OsuConfig,
}

#[derive(Deserialize, Clone, Debug)]
pub struct MalodyServerConfig {
    #[serde(default = "default_api_version")]
    pub api: i32,
    #[serde(default = "default_api_version")]
    pub min: i32,
    #[serde(default)]
    pub welcome: String,
    #[serde(default = "default_tmp_dir")]
    pub tmp: String,
    /// Max total size of cached .osz files in tmp dir (bytes). 0 = unlimited.
    #[serde(default)]
    pub max_osz_size: MaxOszSize,
    /// When true, reject requests missing valid uid/key/api parameters.
    #[serde(default)]
    pub verify_client_auth: bool,
    /// Beatmap download mirror.
    #[serde(default)]
    pub mirror: DownloadMirror,
    /// How to locate the .osu chart file inside a cached .osz.
    #[serde(default)]
    pub chart_match: ChartMatch,
}

#[derive(Deserialize, Clone, Debug)]
pub struct OsuConfig {
    #[serde(rename = "clientID", default)]
    pub client_id: Option<u64>,
    #[serde(rename = "clientSecret", default)]
    pub client_secret: Option<String>,
}

/// Beatmap download mirror.
#[derive(Deserialize, Clone, Debug, Default)]
pub enum DownloadMirror {
    #[serde(rename = "hinamizawa")]
    #[default]
    Hinamizawa,
    #[serde(rename = "catboy")]
    Catboy,
    #[serde(rename = "osudirect")]
    OsuDirect,
}

impl DownloadMirror {
    pub fn url_for(&self, mapset_id: u32) -> String {
        match self {
            Self::Hinamizawa => {
                format!("https://mirror.hinamizawa.ai/api/v1/hinai/d/{mapset_id}")
            }
            Self::Catboy => format!("https://catboy.best/d/{mapset_id}"),
            Self::OsuDirect => format!("https://osu.direct/api/d/{mapset_id}"),
        }
    }
}

/// How to locate the .osu chart file inside a cached .osz.
#[derive(Deserialize, Clone, Debug, Default)]
pub enum ChartMatch {
    /// md5 of the .osu content equals the osu! API checksum (official default).
    #[serde(rename = "md5")]
    #[default]
    Md5,
    /// Parse the `BeatmapID` from the .osu `[Metadata]` section and match the
    /// beatmap id (cid). Useful when mirror-served .osu content differs from
    /// the checksum the osu! API reports.
    #[serde(rename = "beatmap_id")]
    BeatmapId,
}

fn default_listen_addr() -> String {
    "::".to_string()
}

fn default_port() -> u16 {
    8081
}

fn default_api_version() -> i32 {
    202310
}

fn default_tmp_dir() -> String {
    "./Osu2Malody".to_string()
}

/// Best-effort check used only to emit a warning; the operator owns the
/// configured public origin and the server still starts with unusual values.
fn looks_like_http_origin(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty() && !authority.chars().any(|c| c.is_whitespace())
}

/// Parse a human-readable size into bytes: `1073741824`, `512M`, `1G`, `2TiB`.
/// Suffixes K/M/G/T (optionally with B or iB) are 1024-based and case-insensitive.
/// `0` and empty string mean unlimited.
fn parse_capacity_size(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() || t == "0" {
        return Some(0);
    }
    let (num_part, unit) = match t.find(|c: char| !(c.is_ascii_digit())) {
        Some(i) => (&t[..i], &t[i..]),
        None => (t, ""),
    };
    let bytes: u64 = num_part.trim().parse().ok()?;
    let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return None,
    };
    bytes.checked_mul(multiplier)
}

/// Raw `max_osz_size` value from YAML: a plain byte count or a human-readable size string.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum MaxOszSize {
    Bytes(u64),
    Unit(String),
}

/// Default `max_osz_size`: 10 GiB.
const DEFAULT_MAX_OSZ_SIZE: u64 = 10 * 1024 * 1024 * 1024;

impl Default for MaxOszSize {
    /// Default cache cap: 10 GiB of .osz files.
    fn default() -> Self {
        MaxOszSize::Bytes(DEFAULT_MAX_OSZ_SIZE)
    }
}

impl MaxOszSize {
    /// Resolve to bytes. Returns `None` if the Unit string is invalid.
    pub fn to_bytes(&self) -> Option<u64> {
        match self {
            MaxOszSize::Bytes(b) => Some(*b),
            MaxOszSize::Unit(s) => parse_capacity_size(s),
        }
    }
}

impl ServerConfig {
    /// Parse the bind address + port into a socket address.
    pub fn listen_socket_addr(&self) -> Result<SocketAddr> {
        let raw = self.listen_addr.trim();
        let addr = raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw);
        let ip: IpAddr = addr.parse().with_context(|| {
            format!(
                "invalid server.listen_addr {:?}: expected an IP address such as 127.0.0.1, 0.0.0.0 or ::",
                self.listen_addr
            )
        })?;
        Ok(SocketAddr::new(ip, self.port))
    }
}

impl Config {
    /// Load configuration from a YAML file, with env var overrides.
    ///
    /// File path: `CONFIG_PATH` env var, or `application.yml` in working directory.
    ///
    /// Env vars override YAML values:
    /// - `OSU_CLIENT_ID` → `malody.osu.clientID`
    /// - `OSU_CLIENT_SECRET` → `malody.osu.clientSecret`
    /// - `SERVER_LISTEN_ADDR` → `server.listen_addr`
    /// - `SERVER_PORT` → `server.port`
    /// - `SERVER_PUBLIC_BASE_URL` → `server.public_base_url`
    pub fn load() -> Result<Self> {
        let config_path =
            std::env::var("CONFIG_PATH").unwrap_or_else(|_| "application.yml".to_string());

        let contents = std::fs::read_to_string(&config_path)
            .with_context(|| format!("Cannot read config file '{}'", config_path))?;

        let mut config: Config = serde_yaml::from_str(&contents)
            .with_context(|| format!("Failed to parse config file '{}'", config_path))?;

        // Environment variable overrides
        if let Ok(listen_addr) = std::env::var("SERVER_LISTEN_ADDR") {
            config.server.listen_addr = listen_addr;
        }
        if let Ok(port) = std::env::var("SERVER_PORT") {
            config.server.port = port.parse().context("SERVER_PORT must be a valid u16")?;
        }
        if let Ok(public_base_url) = std::env::var("SERVER_PUBLIC_BASE_URL") {
            config.server.public_base_url = public_base_url;
        }
        if let Ok(client_id) = std::env::var("OSU_CLIENT_ID") {
            config.malody.osu.client_id = Some(
                client_id
                    .parse()
                    .context("OSU_CLIENT_ID must be a valid u64")?,
            );
        }
        if let Ok(client_secret) = std::env::var("OSU_CLIENT_SECRET") {
            config.malody.osu.client_secret = Some(client_secret);
        }

        let osz_size = config
            .malody
            .server
            .max_osz_size
            .to_bytes()
            .with_context(|| {
                format!(
                    "invalid max_osz_size {:?}: expected e.g. 1073741824, 512M, 1G",
                    config.malody.server.max_osz_size
                )
            })?;
        config.malody.server.max_osz_size = MaxOszSize::Bytes(osz_size);

        config.validate()?;
        Ok(config)
    }

    /// Validate the loaded configuration.
    fn validate(&self) -> Result<()> {
        if self.malody.osu.client_id.unwrap_or(0) == 0 {
            anyhow::bail!(
                "osu! client ID is not set. Set malody.osu.clientID in {} or OSU_CLIENT_ID env var.",
                std::env::var("CONFIG_PATH").unwrap_or_else(|_| "application.yml".to_string())
            );
        }
        if self
            .malody
            .osu
            .client_secret
            .as_deref()
            .unwrap_or("")
            .is_empty()
        {
            anyhow::bail!(
                "osu! client secret is not set. Set malody.osu.clientSecret in {} or OSU_CLIENT_SECRET env var.",
                std::env::var("CONFIG_PATH").unwrap_or_else(|_| "application.yml".to_string())
            );
        }
        if self.server.port == 0 {
            anyhow::bail!("Server port must not be 0");
        }
        self.server.listen_socket_addr()?;
        let base = self.server.public_base_url.trim();
        if base.is_empty() {
            warn!(
                "server.public_base_url is empty; generated download URLs will be invalid — set it to a URL reachable by clients, e.g. http://192.168.1.100:8081 or https://malody.example.com"
            );
        } else if !looks_like_http_origin(base) {
            warn!(
                "server.public_base_url {:?} looks invalid; generated download URLs may not be reachable by clients",
                base
            );
        }
        match (&self.server.tls_cert, &self.server.tls_key) {
            (Some(_), None) => anyhow::bail!("tls_key is required when tls_cert is set"),
            (None, Some(_)) => anyhow::bail!("tls_cert is required when tls_key is set"),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_server(public_base_url: &str) -> Config {
        let yaml = format!(
            r#"
server:
  port: 8081
  public_base_url: "{public_base_url}"
malody:
  server:
    api: 202310
    min: 202310
    welcome: ""
    tmp: "./Osu2Malody"
  osu:
    clientID: 12345
    clientSecret: "secret"
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[test]
    fn public_base_url_problems_only_warn() {
        for value in ["", "ftp://example.com", "http:///foo"] {
            let config = config_with_server(value);
            config
                .validate()
                .expect("server still starts with unusual URL");
        }

        let config = config_with_server("https://malody.example.com");
        config.validate().unwrap();
    }

    #[test]
    fn missing_public_base_url_fails_deserialization() {
        let yaml = r#"
server:
  port: 8081
  host: localhost
malody:
  server: {}
  osu: {}
"#;
        assert!(serde_yaml::from_str::<Config>(yaml).is_err());
    }
}
