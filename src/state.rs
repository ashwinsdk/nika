use crate::config::{load_keys, Config, ProviderConfig};
use serde::Serialize;
use std::path::Path;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStatus {
    Active,
    Paused { reset_at_unix: u64, reason: String },
    Disabled { reason: String },
}

#[derive(Debug, Clone, Default)]
pub struct KeyUsage {
    pub requests: u64,
    pub successes: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct KeySlot {
    pub id: String,
    pub secret: String,
    pub status: KeyStatus,
    pub usage: KeyUsage,
}

#[derive(Debug, Clone)]
pub struct ProviderState {
    pub config: ProviderConfig,
    pub keys: Vec<KeySlot>,
}

pub struct AppState {
    pub config: Config,
    pub providers: RwLock<Vec<ProviderState>>,
    pub client: reqwest::Client,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub providers: Vec<ProviderStatusView>,
}

#[derive(Debug, Serialize)]
pub struct ProviderStatusView {
    pub name: String,
    pub allow_multi_key: bool,
    pub keys: Vec<KeyStatusView>,
}

#[derive(Debug, Serialize)]
pub struct KeyStatusView {
    pub id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub requests: u64,
    pub successes: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl AppState {
    pub fn new(config: Config) -> Result<Self, String> {
        let mut providers = Vec::with_capacity(config.providers.len());
        for p in &config.providers {
            let secrets = load_keys(Path::new(&p.key_file))?;
            let keys = secrets
                .into_iter()
                .enumerate()
                .map(|(idx, secret)| KeySlot {
                    id: format!("key-{}", idx + 1),
                    secret,
                    status: KeyStatus::Active,
                    usage: KeyUsage::default(),
                })
                .collect();
            providers.push(ProviderState {
                config: p.clone(),
                keys,
            });
        }

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| format!("failed to build http client: {}", e))?;

        Ok(Self {
            config,
            providers: RwLock::new(providers),
            client,
        })
    }

    pub fn provider_index(&self, name: &str) -> Option<usize> {
        let guard = self.providers.read().ok()?;
        guard.iter().position(|p| p.config.name == name)
    }

    pub fn active_keys_for_provider(&self, provider_idx: usize) -> Vec<(usize, String)> {
        let now = now_unix();
        let mut guard = self.providers.write().expect("state lock poisoned");
        let Some(provider) = guard.get_mut(provider_idx) else {
            return Vec::new();
        };

        let limit = if provider.config.allow_multi_key {
            provider.keys.len()
        } else {
            provider.keys.len().min(1)
        };

        let mut out = Vec::new();
        for (idx, slot) in provider.keys.iter_mut().take(limit).enumerate() {
            if let KeyStatus::Paused { reset_at_unix, .. } = slot.status {
                if now >= reset_at_unix {
                    slot.status = KeyStatus::Active;
                }
            }
            if slot.status == KeyStatus::Active {
                out.push((idx, slot.secret.clone()));
            }
        }
        out
    }

    pub fn record_attempt(&self, provider_idx: usize, key_idx: usize) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.requests += 1;
        }
    }

    pub fn record_success(
        &self,
        provider_idx: usize,
        key_idx: usize,
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
    ) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.successes += 1;
            slot.usage.prompt_tokens += prompt_tokens;
            slot.usage.completion_tokens += completion_tokens;
            slot.usage.total_tokens += total_tokens;
        }
    }

    pub fn record_error(&self, provider_idx: usize, key_idx: usize) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.errors += 1;
        }
    }

    pub fn reload_keys(&self) -> Result<(), String> {
        let mut guard = self.providers.write().expect("state lock poisoned");
        for provider in guard.iter_mut() {
            let secrets = load_keys(Path::new(&provider.config.key_file))?;
            let existing = std::mem::take(&mut provider.keys);
            provider.keys = secrets
                .into_iter()
                .enumerate()
                .map(|(idx, secret)| {
                    if let Some(prev) = existing.iter().find(|k| k.secret == secret) {
                        KeySlot {
                            id: format!("key-{}", idx + 1),
                            secret,
                            status: prev.status.clone(),
                            usage: prev.usage.clone(),
                        }
                    } else {
                        KeySlot {
                            id: format!("key-{}", idx + 1),
                            secret,
                            status: KeyStatus::Active,
                            usage: KeyUsage::default(),
                        }
                    }
                })
                .collect();
        }
        Ok(())
    }

    pub fn mark_paused(
        &self,
        provider_idx: usize,
        key_idx: usize,
        reset_at_unix: u64,
        reason: &str,
    ) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.status = KeyStatus::Paused {
                reset_at_unix,
                reason: reason.to_string(),
            };
        }
    }

    pub fn mark_disabled(&self, provider_idx: usize, key_idx: usize, reason: &str) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.status = KeyStatus::Disabled {
                reason: reason.to_string(),
            };
        }
    }

    pub fn next_reset_unix(&self) -> Option<u64> {
        let now = now_unix();
        let guard = self.providers.read().expect("state lock poisoned");
        guard
            .iter()
            .flat_map(|p| p.keys.iter())
            .filter_map(|k| match k.status {
                KeyStatus::Paused { reset_at_unix, .. } if reset_at_unix > now => {
                    Some(reset_at_unix)
                }
                _ => None,
            })
            .min()
    }

    pub fn status_snapshot(&self) -> StatusResponse {
        let now = now_unix();
        let mut guard = self.providers.write().expect("state lock poisoned");
        let providers = guard
            .iter_mut()
            .map(|p| {
                let keys = p
                    .keys
                    .iter_mut()
                    .map(|k| {
                        if let KeyStatus::Paused { reset_at_unix, .. } = k.status {
                            if now >= reset_at_unix {
                                k.status = KeyStatus::Active;
                            }
                        }
                        match &k.status {
                            KeyStatus::Active => KeyStatusView {
                                id: k.id.clone(),
                                status: "active".to_string(),
                                reset_at_unix: None,
                                reason: None,
                                requests: k.usage.requests,
                                successes: k.usage.successes,
                                errors: k.usage.errors,
                                prompt_tokens: k.usage.prompt_tokens,
                                completion_tokens: k.usage.completion_tokens,
                                total_tokens: k.usage.total_tokens,
                            },
                            KeyStatus::Paused {
                                reset_at_unix,
                                reason,
                            } => KeyStatusView {
                                id: k.id.clone(),
                                status: "paused".to_string(),
                                reset_at_unix: Some(*reset_at_unix),
                                reason: Some(reason.clone()),
                                requests: k.usage.requests,
                                successes: k.usage.successes,
                                errors: k.usage.errors,
                                prompt_tokens: k.usage.prompt_tokens,
                                completion_tokens: k.usage.completion_tokens,
                                total_tokens: k.usage.total_tokens,
                            },
                            KeyStatus::Disabled { reason } => KeyStatusView {
                                id: k.id.clone(),
                                status: "disabled".to_string(),
                                reset_at_unix: None,
                                reason: Some(reason.clone()),
                                requests: k.usage.requests,
                                successes: k.usage.successes,
                                errors: k.usage.errors,
                                prompt_tokens: k.usage.prompt_tokens,
                                completion_tokens: k.usage.completion_tokens,
                                total_tokens: k.usage.total_tokens,
                            },
                        }
                    })
                    .collect();
                ProviderStatusView {
                    name: p.config.name.clone(),
                    allow_multi_key: p.config.allow_multi_key,
                    keys,
                }
            })
            .collect();
        StatusResponse { providers }
    }
}
