use crate::config::{load_keys, Config, ProviderConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyStatus {
    Active,
    Paused { reset_at_unix: u64, reason: String },
    Disabled { reason: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeyUsage {
    pub requests: u64,
    pub successes: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub rate_limit: Option<u64>,
    pub rate_remaining: Option<u64>,
    #[serde(default)]
    pub rate_reset_unix: Option<u64>,
    #[serde(default)]
    pub daily_quota_limit: Option<u64>,
    #[serde(default)]
    pub daily_quota_used: Option<u64>,
    #[serde(default)]
    pub quota_checked_at: Option<u64>,
    #[serde(default)]
    pub quota_check_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedKey {
    status: KeyStatus,
    usage: KeyUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedState {
    providers: BTreeMap<String, BTreeMap<String, PersistedKey>>,
}

fn key_fingerprint(secret: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in secret.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("fnv1a:{:016x}", hash)
}

#[derive(Debug, Clone)]
pub struct KeySlot {
    pub id: String,
    pub secret: String,
    pub status: KeyStatus,
    pub usage: KeyUsage,
    pub in_flight: u64,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_remaining: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_reset_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_quota_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_quota_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_checked_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_check_error: Option<String>,
    pub requests: u64,
    pub successes: u64,
    pub errors: u64,
    pub in_flight: u64,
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
        let persisted = config
            .state_file
            .as_deref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<PersistedState>(&raw).ok())
            .unwrap_or_default();

        let now = now_unix();
        let mut providers = Vec::with_capacity(config.providers.len());
        for p in &config.providers {
            let secrets = load_keys(Path::new(&p.key_file))?;
            let saved_map = persisted.providers.get(&p.name);
            let keys = secrets
                .into_iter()
                .enumerate()
                .map(|(idx, secret)| {
                    let fp = key_fingerprint(&secret);
                    let (status, usage) = saved_map
                        .and_then(|m| m.get(&fp))
                        .map(|pk| (pk.status.clone(), pk.usage.clone()))
                        .unwrap_or_else(|| (KeyStatus::Active, KeyUsage::default()));
                    let mut slot = KeySlot {
                        id: format!("key-{}", idx + 1),
                        secret,
                        status,
                        usage,
                        in_flight: 0,
                    };
                    expire_windows(&mut slot, now);
                    slot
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
        let mut changed = false;
        for (idx, slot) in provider.keys.iter_mut().take(limit).enumerate() {
            if expire_windows(slot, now) {
                changed = true;
            }
            if slot.status == KeyStatus::Active {
                out.push((idx, slot.secret.clone()));
            }
        }
        if changed {
            self.save_locked(&guard);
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
            slot.in_flight += 1;
        }
    }

    fn save_locked(&self, providers: &[ProviderState]) {
        let Some(path_str) = self.config.state_file.as_deref() else {
            return;
        };
        let mut persisted = PersistedState::default();
        for p in providers {
            let mut keys_map = BTreeMap::new();
            for k in &p.keys {
                keys_map.insert(
                    key_fingerprint(&k.secret),
                    PersistedKey {
                        status: k.status.clone(),
                        usage: k.usage.clone(),
                    },
                );
            }
            persisted.providers.insert(p.config.name.clone(), keys_map);
        }
        let Ok(json) = serde_json::to_string_pretty(&persisted) else {
            return;
        };
        let path = Path::new(path_str);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let tmp_path = path.with_extension("json.tmp");
        if fs::write(&tmp_path, json).is_ok() {
            let _ = fs::rename(&tmp_path, path);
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
            slot.in_flight = slot.in_flight.saturating_sub(1);
            slot.usage.successes += 1;
            slot.usage.prompt_tokens += prompt_tokens;
            slot.usage.completion_tokens += completion_tokens;
            slot.usage.total_tokens += total_tokens;
            self.save_locked(&guard);
        }
    }

    pub fn record_tokens(
        &self,
        provider_idx: usize,
        key_idx: usize,
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
    ) {
        if prompt_tokens == 0 && completion_tokens == 0 && total_tokens == 0 {
            return;
        }
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.prompt_tokens += prompt_tokens;
            slot.usage.completion_tokens += completion_tokens;
            slot.usage.total_tokens += total_tokens;
            self.save_locked(&guard);
        }
    }

    pub fn record_error(&self, provider_idx: usize, key_idx: usize) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.in_flight = slot.in_flight.saturating_sub(1);
            slot.usage.errors += 1;
            self.save_locked(&guard);
        }
    }

    pub fn record_cancelled(&self, provider_idx: usize, key_idx: usize) {
        self.record_error(provider_idx, key_idx);
    }

    pub fn record_upstream_quota(
        &self,
        provider_idx: usize,
        key_idx: usize,
        used: u64,
        limit: u64,
    ) {
        let now = now_unix();
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.daily_quota_used = Some(used);
            slot.usage.daily_quota_limit = Some(limit);
            slot.usage.quota_checked_at = Some(now);
            slot.usage.quota_check_error = None;
            self.save_locked(&guard);
        }
    }

    pub fn record_upstream_quota_error(&self, provider_idx: usize, key_idx: usize, err: &str) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            slot.usage.quota_check_error = Some(err.to_string());
            self.save_locked(&guard);
        }
    }

    pub fn clear_upstream_quota_error(&self, provider_idx: usize, key_idx: usize) {
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            if slot.usage.quota_check_error.is_some() {
                slot.usage.quota_check_error = None;
                self.save_locked(&guard);
            }
        }
    }

    pub fn record_rate_limit(
        &self,
        provider_idx: usize,
        key_idx: usize,
        limit: Option<u64>,
        remaining: Option<u64>,
        reset_unix: Option<u64>,
    ) {
        if limit.is_none() && remaining.is_none() && reset_unix.is_none() {
            return;
        }
        let mut guard = self.providers.write().expect("state lock poisoned");
        if let Some(slot) = guard
            .get_mut(provider_idx)
            .and_then(|p| p.keys.get_mut(key_idx))
        {
            if limit.is_some() {
                slot.usage.rate_limit = limit;
            }
            if remaining.is_some() {
                slot.usage.rate_remaining = remaining;
            }
            if reset_unix.is_some() {
                slot.usage.rate_reset_unix = reset_unix;
            }
            self.save_locked(&guard);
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
                            in_flight: prev.in_flight,
                        }
                    } else {
                        KeySlot {
                            id: format!("key-{}", idx + 1),
                            secret,
                            status: KeyStatus::Active,
                            usage: KeyUsage::default(),
                            in_flight: 0,
                        }
                    }
                })
                .collect();
        }
        self.save_locked(&guard);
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
            self.save_locked(&guard);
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
            self.save_locked(&guard);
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
        let mut seen_current_active = false;
        let mut changed = false;
        let providers = guard
            .iter_mut()
            .map(|p| {
                let daily_limit = p.config.daily_token_limit;
                let keys = p
                    .keys
                    .iter_mut()
                    .map(|k| {
                        if expire_windows(k, now) {
                            changed = true;
                        }
                        let used_percent = compute_used_percent(&k.status, &k.usage, daily_limit);
                        let (status, reset_at_unix, reason) = match &k.status {
                            KeyStatus::Active => {
                                let label = if !seen_current_active {
                                    seen_current_active = true;
                                    "current-active"
                                } else {
                                    "active"
                                };
                                (label.to_string(), None, None)
                            }
                            KeyStatus::Paused {
                                reset_at_unix,
                                reason,
                            } => (
                                "paused".to_string(),
                                Some(*reset_at_unix),
                                Some(reason.clone()),
                            ),
                            KeyStatus::Disabled { reason } => {
                                ("disabled".to_string(), None, Some(reason.clone()))
                            }
                        };
                        KeyStatusView {
                            id: k.id.clone(),
                            status,
                            reset_at_unix,
                            reason,
                            used_percent,
                            rate_limit: k.usage.rate_limit,
                            rate_remaining: k.usage.rate_remaining,
                            rate_reset_unix: k.usage.rate_reset_unix,
                            daily_quota_limit: k.usage.daily_quota_limit,
                            daily_quota_used: k.usage.daily_quota_used,
                            quota_checked_at: k.usage.quota_checked_at,
                            quota_check_error: k.usage.quota_check_error.clone(),
                            requests: k.usage.requests,
                            successes: k.usage.successes,
                            errors: k.usage.errors,
                            in_flight: k.in_flight,
                            prompt_tokens: k.usage.prompt_tokens,
                            completion_tokens: k.usage.completion_tokens,
                            total_tokens: k.usage.total_tokens,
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
        if changed {
            self.save_locked(&guard);
        }
        StatusResponse { providers }
    }
}

fn expire_windows(slot: &mut KeySlot, now: u64) -> bool {
    let mut changed = false;
    if let KeyStatus::Paused { reset_at_unix, .. } = slot.status {
        if now >= reset_at_unix {
            slot.status = KeyStatus::Active;
            slot.usage.rate_limit = None;
            slot.usage.rate_remaining = None;
            slot.usage.rate_reset_unix = None;
            changed = true;
        }
    }
    if let Some(rate_reset) = slot.usage.rate_reset_unix {
        if now >= rate_reset {
            slot.usage.rate_limit = None;
            slot.usage.rate_remaining = None;
            slot.usage.rate_reset_unix = None;
            changed = true;
        }
    }
    changed
}

fn compute_used_percent(
    status: &KeyStatus,
    usage: &KeyUsage,
    daily_token_limit: Option<u64>,
) -> Option<f64> {
    if matches!(status, KeyStatus::Paused { .. }) {
        return Some(100.0);
    }
    if let (Some(used), Some(limit)) = (usage.daily_quota_used, usage.daily_quota_limit) {
        if limit > 0 {
            return Some(((used as f64) * 100.0 / (limit as f64)).min(100.0));
        }
    }
    if let Some(limit) = daily_token_limit {
        if limit > 0 && usage.requests > 0 {
            return Some(((usage.total_tokens as f64) * 100.0 / (limit as f64)).min(100.0));
        }
    }
    None
}
