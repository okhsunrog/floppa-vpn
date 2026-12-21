//! floppa-vless server configuration.
//!
//! Separate from floppa-core's Config: floppa-vless runs on the Moscow VPS next to
//! the daemon and server (behind HAProxy, sharing their database), but needs none of
//! their config — no WireGuard, no bot, no auth — only REALITY and its own intervals.

use serde::Deserialize;
use std::path::Path;
use veil::Redact;

#[derive(Debug, Clone, Deserialize)]
pub struct VlessServerConfig {
    pub server: ServerSection,
    pub reality: RealitySection,
    #[serde(default)]
    pub traffic: TrafficSection,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerSection {
    /// Listen address (e.g., "0.0.0.0:443")
    pub listen_addr: String,
    /// Unset on deployments without the private egress firewall rules.
    pub private_mark: Option<std::num::NonZeroU32>,
    #[serde(default)]
    pub private_routes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RealitySection {
    /// SNI hostname for REALITY camouflage (e.g., "www.microsoft.com")
    pub sni: String,
    /// REALITY short IDs (hex strings)
    pub short_ids: Vec<String>,
    /// Camouflage destination (e.g., "www.microsoft.com:443")
    pub dest: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrafficSection {
    /// How often to flush per-user traffic counters into the Prometheus metrics (in seconds)
    #[serde(default = "default_flush_interval")]
    pub flush_interval_secs: u64,
    /// How often to do a full registry sync from DB (in seconds)
    #[serde(default = "default_sync_interval")]
    pub sync_interval_secs: u64,
}

impl Default for TrafficSection {
    fn default() -> Self {
        Self {
            flush_interval_secs: default_flush_interval(),
            sync_interval_secs: default_sync_interval(),
        }
    }
}

fn default_flush_interval() -> u64 {
    30
}

fn default_sync_interval() -> u64 {
    300
}

#[derive(Redact, Clone, Deserialize)]
pub struct VlessServerSecrets {
    /// PostgreSQL connection URL (carries the DB password)
    #[redact]
    pub database_url: String,
    /// REALITY x25519 private key (base64)
    #[redact]
    pub reality_private_key: String,
}

impl VlessServerConfig {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let path = std::env::var("FLOPPA_VLESS_CONFIG")
            .unwrap_or_else(|_| "/etc/floppa-vless/config.toml".into());
        Self::load(path)
    }
}

impl VlessServerSecrets {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let path = std::env::var("FLOPPA_VLESS_SECRETS")
            .unwrap_or_else(|_| "/etc/floppa-vless/secrets.toml".into());
        Self::load(path)
    }
}
