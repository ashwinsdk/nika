use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen_addr: String,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_cooldown")]
    pub default_cooldown_secs: u64,
    #[serde(default)]
    pub state_file: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, Vec<ModelTarget>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    pub base_url: String,
    pub key_file: String,
    #[serde(default)]
    pub allow_multi_key: bool,
    #[serde(default)]
    pub daily_token_limit: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelTarget {
    pub provider: String,
    pub model_id: String,
}

fn default_listen() -> String {
    "127.0.0.1:8787".to_string()
}

fn default_timeout() -> u64 {
    90
}

fn default_cooldown() -> u64 {
    60
}

impl Config {
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {}", path.display(), e))?;
        let mut cfg: Config = toml::from_str(&raw)
            .map_err(|e| format!("invalid config {}: {}", path.display(), e))?;
        cfg.validate()?;
        if cfg.state_file.is_none() {
            let state_path = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("state.json"))
                .unwrap_or_else(|| Path::new("state.json").to_path_buf());
            cfg.state_file = Some(state_path.to_string_lossy().to_string());
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.listen_addr.starts_with("127.0.0.1:") {
            return Err("listen_addr must bind to 127.0.0.1".to_string());
        }
        Ok(())
    }
}

pub fn load_keys(path: &Path) -> Result<Vec<String>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read key file {}: {}", path.display(), e))?;
    let keys: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect();
    Ok(keys)
}
