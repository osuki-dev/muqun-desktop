//! Read-only Fireworks Nexus account usage reader shared by every harness.
//!
//! Resolves the caller's Nexus seat from the local minted-key record when it
//! matches the configured Fireworks key, otherwise from the Fireworks API's
//! identity endpoints. Reads plan usage, plan tier and account standing with a
//! process-wide single-flight cache so all harness adapters share one fetch.
//!
//! Never logs or exposes API keys, developer emails, or account identifiers,
//! never follows redirects, and never writes to any harness or Nexus file.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::Aead as _;
use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use crate::agents::adapters::antigravity::account_limits::parse_rfc3339_ms;
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.fireworks.ai";
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_MINTED_KEY_BYTES: usize = 64 * 1024;
const MAX_KEY_BYTES: usize = 4096;
const MAX_CONFIG_BYTES: usize = 512 * 1024;
const MAX_CREDENTIAL_ROWS: usize = 8;
const CACHE_TTL: Duration = Duration::from_secs(30);
const NODE_EXPORT_TIMEOUT: Duration = Duration::from_millis(1500);
const FIREWORKS_OVERAGE_ACTIVE: &str = "OVERAGE_STATUS_ACTIVE";
const URL_FIELDS: [&str; 5] = ["baseURL", "baseUrl", "base_url", "api", "endpoint"];
const DEFAULT_FIREWORKS_PROVIDER_IDS: [&str; 4] = [
    "nexus-fireworks",
    "fireworks",
    "fireworks-ai",
    "fireworks-azure",
];

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub base_url: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub isolate_env: bool,
    /// Literal bearer token override for offline tests (not required to start
    /// with `fw_`, but still rejected when it carries shell/control characters).
    pub api_key: Option<String>,
    pub now_ms: Option<u64>,
    pub opencode_db_path: Option<PathBuf>,
    pub opencode_auth_path: Option<PathBuf>,
    pub opencode_config_paths: Vec<PathBuf>,
    pub pi_agent_dir: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub dsh_home: Option<PathBuf>,
    pub copilot_home: Option<PathBuf>,
    pub keyring_secrets_path: Option<PathBuf>,
    pub keyring_key_file: Option<PathBuf>,
    pub minted_key_path: Option<PathBuf>,
    pub nexus_config_path: Option<PathBuf>,
    pub nexus_api_key_file: Option<PathBuf>,
    pub node_binary: Option<PathBuf>,
    /// Use the process home/config/data directories even though overrides are
    /// supplied (production adapters pass child env without changing paths).
    pub allow_host_files: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Harness {
    OpenCode,
    Pi,
    Claude,
    Codex,
    DeepSeek,
    Copilot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexMode {
    Primary,
    Secondary,
    Inactive,
}

fn host_home() -> Option<PathBuf> {
    dirs::home_dir()
}

fn host_xdg_config() -> Option<PathBuf> {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| host_home().map(|h| h.join(".config")))
}

fn host_xdg_data() -> Option<PathBuf> {
    std::env::var("XDG_DATA_HOME")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| host_home().map(|h| h.join(".local").join("share")))
}

fn home_dir(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    match ov {
        Some(o) if o.home_dir.is_some() => o.home_dir.clone(),
        Some(o) if o.allow_host_files => host_home(),
        Some(_) => None,
        None => host_home(),
    }
}

fn xdg_config_home(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    match ov {
        Some(o) if o.xdg_config_home.is_some() => o.xdg_config_home.clone(),
        Some(o) if o.home_dir.is_some() => o.home_dir.as_ref().map(|h| h.join(".config")),
        Some(o) if o.allow_host_files => host_xdg_config(),
        Some(_) => None,
        None => host_xdg_config(),
    }
}

fn xdg_data_home(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    match ov {
        Some(o) if o.xdg_data_home.is_some() => o.xdg_data_home.clone(),
        Some(o) if o.home_dir.is_some() => {
            o.home_dir.as_ref().map(|h| h.join(".local").join("share"))
        }
        Some(o) if o.allow_host_files => host_xdg_data(),
        Some(_) => None,
        None => host_xdg_data(),
    }
}

fn env_lookup(name: &str, ov: Option<&TestOverrides>) -> Option<String> {
    if let Some(o) = ov {
        if let Some((_, v)) = o.env.iter().rev().find(|(k, _)| k == name) {
            if !v.trim().is_empty() {
                return Some(v.clone());
            }
        }
        if o.isolate_env {
            return None;
        }
    }
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn read_regular_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn read_regular_json(path: &Path, max_bytes: usize) -> Option<Value> {
    let bytes = read_regular_file(path, max_bytes)?;
    serde_json::from_slice(&bytes).ok()
}

fn read_regular_text(path: &Path, max_bytes: usize) -> Option<String> {
    let bytes = read_regular_file(path, max_bytes)?;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

fn valid_bearer_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_KEY_BYTES
        || trimmed.starts_with('!')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn valid_fw_key(raw: &str) -> Option<String> {
    let trimmed = valid_bearer_token(raw)?;
    (trimmed.starts_with("fw_") && trimmed.len() > 3).then_some(trimmed)
}

fn strip_bearer_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn parse_user_name(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("accounts/")?;
    let (account, user) = rest.split_once("/users/")?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    (valid(account) && valid(user) && !user.contains('/'))
        .then(|| (account.to_owned(), user.to_owned()))
}

fn expand_tilde(raw: &str, ov: Option<&TestOverrides>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return home_dir(ov);
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir(ov).map(|h| h.join(rest));
    }
    Some(PathBuf::from(trimmed))
}

fn nexus_home(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    env_lookup("NEXUS_HOME", ov)
        .and_then(|v| expand_tilde(&v, ov))
        .or_else(|| home_dir(ov).map(|h| h.join(".nexus")))
}

fn nexus_config_path(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.nexus_config_path.clone())
        .or_else(|| nexus_home(ov).map(|d| d.join("config.json")))
}

fn valid_fireworks_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if !fireworks_url_host(host) || parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn resolve_base_url(ov: Option<&TestOverrides>) -> String {
    if let Some(url) = ov.and_then(|o| o.base_url.clone()) {
        return url;
    }
    for var in ["NEXUS_API_URL", "FIREWORKS_API_BASE_URL"] {
        if let Some(url) = env_lookup(var, ov).and_then(|v| valid_fireworks_base_url(&v)) {
            return url;
        }
    }
    if let Some(config) = nexus_config(ov) {
        for key in ["apiBaseUrl", "baseUrl"] {
            if let Some(url) = config
                .get(key)
                .and_then(Value::as_str)
                .and_then(valid_fireworks_base_url)
            {
                return url;
            }
        }
    }
    DEFAULT_BASE_URL.to_owned()
}

fn nexus_config(ov: Option<&TestOverrides>) -> Option<Value> {
    let path = nexus_config_path(ov)?;
    read_regular_json(&path, MAX_CONFIG_BYTES)
}

fn nexus_harness_enabled(config: &Value, id: &str) -> bool {
    let Some(entry) = config.get("harnesses").and_then(|v| v.get(id)) else {
        return false;
    };
    if entry.get("enabled").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    !entry
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("azure"))
}

fn is_nexus_provider_id(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "nexus-fireworks" | "fireworks-ai" | "fireworks"
    )
}

fn push_unique_provider_id(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_owned());
    }
}

fn json_entry_has_fireworks_url(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    for field in URL_FIELDS {
        if obj
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(fireworks_url_host)
        {
            return true;
        }
    }
    for nested_key in ["options", "settings"] {
        if let Some(nested) = obj.get(nested_key).and_then(Value::as_object) {
            for field in URL_FIELDS {
                if nested
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(fireworks_url_host)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn toml_table_has_fireworks_url(table: &toml::Table) -> bool {
    URL_FIELDS.iter().any(|field| {
        table
            .get(*field)
            .and_then(toml::Value::as_str)
            .is_some_and(fireworks_url_host)
    })
}

fn opencode_discovered_provider_ids(ov: Option<&TestOverrides>) -> Vec<String> {
    let mut ids = Vec::new();
    for path in opencode_config_paths(ov) {
        let Some(Value::Object(map)) = read_regular_json(&path, MAX_CONFIG_BYTES) else {
            continue;
        };
        for map_key in ["provider", "providers"] {
            let Some(Value::Object(providers)) = map.get(map_key) else {
                continue;
            };
            for (id, entry) in providers {
                if is_nexus_provider_id(id) || json_entry_has_fireworks_url(entry) {
                    push_unique_provider_id(&mut ids, id);
                }
            }
        }
    }
    if let Some(path) = opencode_auth_path(ov) {
        if let Some(Value::Object(map)) = read_regular_json(&path, MAX_CONFIG_BYTES) {
            for id in map.keys() {
                if is_nexus_provider_id(id) {
                    push_unique_provider_id(&mut ids, id);
                }
            }
        }
    }
    ids
}

fn pi_models_json(ov: Option<&TestOverrides>) -> Option<Value> {
    let dir = pi_agent_dir(ov)?;
    read_regular_json(&dir.join("models.json"), MAX_CONFIG_BYTES)
}

fn pi_discovered_provider_ids(ov: Option<&TestOverrides>) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(Value::Object(map)) = pi_models_json(ov) {
        for map_key in ["providers", "provider"] {
            let Some(Value::Object(providers)) = map.get(map_key) else {
                continue;
            };
            for (id, entry) in providers {
                if is_nexus_provider_id(id) || json_entry_has_fireworks_url(entry) {
                    push_unique_provider_id(&mut ids, id);
                }
            }
        }
    }
    if let Some(dir) = pi_agent_dir(ov) {
        if let Some(Value::Object(map)) =
            read_regular_json(&dir.join("auth.json"), MAX_CONFIG_BYTES)
        {
            for id in map.keys() {
                if is_nexus_provider_id(id) {
                    push_unique_provider_id(&mut ids, id);
                }
            }
        }
    }
    ids
}

fn codex_matching_provider_tables(config: &toml::Table) -> Vec<(&str, &toml::Table)> {
    let Some(providers) = config
        .get("model_providers")
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, val) in providers {
        let Some(table) = val.as_table() else {
            continue;
        };
        if is_nexus_provider_id(id) || toml_table_has_fireworks_url(table) {
            out.push((id.as_str(), table));
        }
    }
    out
}

fn codex_discovered_provider_ids(ov: Option<&TestOverrides>) -> Vec<String> {
    let Some(config) = codex_config_table(ov) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for (id, _) in codex_matching_provider_tables(&config) {
        push_unique_provider_id(&mut ids, id);
    }
    ids
}

fn copilot_matching_entries(config: &Value) -> Vec<(Vec<String>, &Value)> {
    let mut out = Vec::new();
    match config.get("providers") {
        Some(Value::Array(providers)) => {
            for entry in providers {
                let mut names = Vec::new();
                for field in ["id", "name"] {
                    if let Some(raw) = entry.get(field).and_then(Value::as_str) {
                        push_unique_provider_id(&mut names, raw);
                    }
                }
                let id_match = names.iter().any(|n| is_nexus_provider_id(n));
                if id_match || json_entry_has_fireworks_url(entry) {
                    out.push((names, entry));
                }
            }
        }
        Some(Value::Object(providers)) => {
            for (id, entry) in providers {
                let mut names = Vec::new();
                push_unique_provider_id(&mut names, id);
                if let Some(name) = entry.get("name").and_then(Value::as_str) {
                    push_unique_provider_id(&mut names, name);
                }
                let id_match = names.iter().any(|n| is_nexus_provider_id(n));
                if id_match || json_entry_has_fireworks_url(entry) {
                    out.push((names, entry));
                }
            }
        }
        _ => {}
    }
    if let Some(obj) = config.as_object() {
        for (id, entry) in obj {
            if id == "providers" || !entry.is_object() {
                continue;
            }
            if is_nexus_provider_id(id) || json_entry_has_fireworks_url(entry) {
                let mut names = Vec::new();
                push_unique_provider_id(&mut names, id);
                if let Some(name) = entry.get("name").and_then(Value::as_str) {
                    push_unique_provider_id(&mut names, name);
                }
                out.push((names, entry));
            }
        }
    }
    out
}

fn copilot_discovered_provider_ids(ov: Option<&TestOverrides>) -> Vec<String> {
    let Some(config) = copilot_providers_config(ov) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for (names, _) in copilot_matching_entries(&config) {
        for name in names {
            push_unique_provider_id(&mut ids, &name);
        }
    }
    ids
}

/// Discover Fireworks provider IDs configured on `harness` (either standard
/// aliases or custom provider IDs whose base URL points to `*.fireworks.ai`).
pub(crate) fn discovered_provider_ids(harness: Harness, ov: Option<&TestOverrides>) -> Vec<String> {
    match harness {
        Harness::OpenCode => opencode_discovered_provider_ids(ov),
        Harness::Pi => pi_discovered_provider_ids(ov),
        Harness::Codex => codex_discovered_provider_ids(ov),
        Harness::Copilot => copilot_discovered_provider_ids(ov),
        Harness::Claude | Harness::DeepSeek => Vec::new(),
    }
}

pub(crate) fn fireworks_provider_ids(harness: Harness, ov: Option<&TestOverrides>) -> Vec<String> {
    let mut ids = Vec::new();
    for id in DEFAULT_FIREWORKS_PROVIDER_IDS {
        push_unique_provider_id(&mut ids, id);
    }
    for id in discovered_provider_ids(harness, ov) {
        push_unique_provider_id(&mut ids, &id);
    }
    ids
}

fn opencode_config_dirs(ov: Option<&TestOverrides>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = xdg_config_home(ov) {
        dirs.push(xdg.join("opencode"));
    }
    if let Some(home) = home_dir(ov) {
        let dir = home.join(".config").join("opencode");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn opencode_config_paths(ov: Option<&TestOverrides>) -> Vec<PathBuf> {
    if let Some(o) = ov {
        if !o.opencode_config_paths.is_empty() {
            return o.opencode_config_paths.clone();
        }
    }
    let mut paths = Vec::new();
    for dir in opencode_config_dirs(ov) {
        for name in ["opencode.json", "config.json"] {
            let path = dir.join(name);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

fn opencode_db_path(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.opencode_db_path.clone())
        .or_else(|| xdg_data_home(ov).map(|d| d.join("opencode").join("opencode.db")))
}

fn opencode_auth_path(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.opencode_auth_path.clone())
        .or_else(|| xdg_data_home(ov).map(|d| d.join("opencode").join("auth.json")))
}

fn pi_agent_dir(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.pi_agent_dir.clone())
        .or_else(|| env_lookup("PI_CODING_AGENT_DIR", ov).and_then(|v| expand_tilde(&v, ov)))
        .or_else(|| home_dir(ov).map(|h| h.join(".pi").join("agent")))
}

fn claude_config_dir(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.claude_config_dir.clone())
        .or_else(|| env_lookup("CLAUDE_CONFIG_DIR", ov).map(PathBuf::from))
        .or_else(|| home_dir(ov).map(|h| h.join(".claude")))
}

fn codex_home(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.codex_home.clone())
        .or_else(|| env_lookup("CODEX_HOME", ov).map(PathBuf::from))
        .or_else(|| home_dir(ov).map(|h| h.join(".codex")))
}

fn dsh_home(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.dsh_home.clone())
        .or_else(|| env_lookup("DSH_HOME", ov).map(PathBuf::from))
        .or_else(|| home_dir(ov).map(|h| h.join(".dsh")))
}

fn copilot_providers_path(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    if let Some(path) =
        env_lookup("COPILOT_PROVIDERS_CONFIG", ov).and_then(|v| expand_tilde(&v, ov))
    {
        return Some(path);
    }
    ov.and_then(|o| o.copilot_home.clone())
        .or_else(|| env_lookup("COPILOT_HOME", ov).map(PathBuf::from))
        .or_else(|| home_dir(ov).map(|h| h.join(".copilot")))
        .map(|d| d.join("providers.json"))
}

fn opencode_db_candidate_ids(discovered: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for id in ["nexus-fireworks", "fireworks-ai", "fireworks"] {
        push_unique_provider_id(&mut ids, id);
    }
    for id in discovered {
        push_unique_provider_id(&mut ids, id);
    }
    ids.into_iter().map(|s| s.to_ascii_lowercase()).collect()
}

fn opencode_db_has_nexus_credential(path: &Path, discovered: &[String]) -> bool {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    let ids = opencode_db_candidate_ids(discovered);
    let placeholders = (1..=ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT 1 FROM credential
         WHERE LOWER(TRIM(integration_id)) IN ({placeholders})
         LIMIT 1"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    stmt.exists(rusqlite::params_from_iter(ids.iter()))
        .unwrap_or(false)
}

fn opencode_db_nexus_key(path: &Path, discovered: &[String]) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let ids = opencode_db_candidate_ids(discovered);
    let placeholders = (1..=ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let limit_param = ids.len() + 1;
    let sql = format!(
        "SELECT value FROM credential
         WHERE LOWER(TRIM(integration_id)) IN ({placeholders})
           AND (active = 1 OR active IS NULL)
         ORDER BY COALESCE(active, 0) DESC, time_updated DESC
         LIMIT ?{limit_param}"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    let mut params: Vec<rusqlite::types::Value> =
        ids.into_iter().map(rusqlite::types::Value::Text).collect();
    params.push(rusqlite::types::Value::Integer(MAX_CREDENTIAL_ROWS as i64));
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params), |row| {
            row.get::<_, String>(0)
        })
        .ok()?;
    for raw in rows.flatten() {
        if let Ok(value) = serde_json::from_str::<Value>(&raw) {
            if let Some(key) = json_secret_key(&value) {
                return Some(key);
            }
        } else if let Some(key) = valid_fw_key(&raw) {
            return Some(key);
        }
    }
    None
}

fn json_secret_key(value: &Value) -> Option<String> {
    if let Some(raw) = value.as_str() {
        return valid_fw_key(raw);
    }
    let obj = value.as_object()?;
    for field in ["key", "apiKey", "access"] {
        if let Some(raw) = obj.get(field).and_then(Value::as_str) {
            if let Some(key) = valid_fw_key(raw) {
                return Some(key);
            }
        }
    }
    None
}

fn opencode_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let discovered = opencode_discovered_provider_ids(ov);
    for path in opencode_config_paths(ov) {
        let Some(Value::Object(map)) = read_regular_json(&path, MAX_CONFIG_BYTES) else {
            continue;
        };
        for map_key in ["provider", "providers"] {
            let Some(Value::Object(providers)) = map.get(map_key) else {
                continue;
            };
            for (id, entry) in providers {
                if !is_nexus_provider_id(id) && !json_entry_has_fireworks_url(entry) {
                    continue;
                }
                if let Some(key) = json_secret_key(entry) {
                    return Some(key);
                }
                if let Some(options) = entry.get("options").and_then(Value::as_object) {
                    if let Some(key) = options
                        .get("apiKey")
                        .and_then(Value::as_str)
                        .and_then(valid_fw_key)
                    {
                        return Some(key);
                    }
                }
                if let Some(settings) = entry.get("settings").and_then(Value::as_object) {
                    if let Some(key) = settings
                        .get("apiKey")
                        .and_then(Value::as_str)
                        .and_then(valid_fw_key)
                    {
                        return Some(key);
                    }
                }
            }
        }
    }
    if let Some(path) = opencode_auth_path(ov) {
        if let Some(Value::Object(map)) = read_regular_json(&path, MAX_CONFIG_BYTES) {
            for (id, entry) in map {
                if is_nexus_provider_id(&id)
                    || discovered.iter().any(|d| d.eq_ignore_ascii_case(&id))
                {
                    if let Some(key) = json_secret_key(&entry) {
                        return Some(key);
                    }
                }
            }
        }
    }
    if let Some(path) = opencode_db_path(ov) {
        if let Some(key) = opencode_db_nexus_key(&path, &discovered) {
            return Some(key);
        }
    }
    None
}

fn pi_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let discovered = pi_discovered_provider_ids(ov);
    if let Some(dir) = pi_agent_dir(ov) {
        if let Some(Value::Object(map)) =
            read_regular_json(&dir.join("auth.json"), MAX_CONFIG_BYTES)
        {
            for (id, entry) in &map {
                if is_nexus_provider_id(id) || discovered.iter().any(|d| d.eq_ignore_ascii_case(id))
                {
                    if let Some(key) = json_secret_key(entry) {
                        return Some(key);
                    }
                }
            }
        }
    }
    if let Some(Value::Object(map)) = pi_models_json(ov) {
        for map_key in ["providers", "provider"] {
            let Some(Value::Object(providers)) = map.get(map_key) else {
                continue;
            };
            for (id, entry) in providers {
                if !is_nexus_provider_id(id) && !json_entry_has_fireworks_url(entry) {
                    continue;
                }
                if let Some(key) = entry
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .and_then(valid_fw_key)
                {
                    return Some(key);
                }
            }
        }
    }
    None
}

fn claude_settings(ov: Option<&TestOverrides>) -> Option<Value> {
    let dir = claude_config_dir(ov)?;
    read_regular_json(&dir.join("settings.json"), MAX_CONFIG_BYTES)
}

fn claude_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let settings = claude_settings(ov)?;
    let env = settings.get("env")?.as_object()?;
    if let Some(headers) = env.get("ANTHROPIC_CUSTOM_HEADERS").and_then(Value::as_str) {
        for line in headers.split('\n') {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("x-fireworks-api-key") {
                if let Some(key) = valid_fw_key(strip_bearer_prefix(value)) {
                    return Some(key);
                }
            }
        }
    }
    env.get("ANTHROPIC_API_KEY")
        .and_then(Value::as_str)
        .and_then(valid_fw_key)
}

fn codex_config_table(ov: Option<&TestOverrides>) -> Option<toml::Table> {
    let path = codex_home(ov)?.join("config.toml");
    let text = read_regular_text(&path, MAX_CONFIG_BYTES)?;
    toml::from_str::<toml::Table>(&text).ok()
}

fn codex_table_key(provider: &toml::Table) -> Option<String> {
    for field in ["experimental_bearer_token", "api_key"] {
        if let Some(key) = provider
            .get(field)
            .and_then(toml::Value::as_str)
            .and_then(|raw| valid_fw_key(strip_bearer_prefix(raw)))
        {
            return Some(key);
        }
    }
    let headers = provider.get("http_headers")?.as_table()?;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("x-fireworks-api-key") {
            if let Some(key) = value
                .as_str()
                .and_then(|raw| valid_fw_key(strip_bearer_prefix(raw)))
            {
                return Some(key);
            }
        }
    }
    None
}

fn codex_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let config = codex_config_table(ov)?;
    let matching = codex_matching_provider_tables(&config);
    if let Some(primary) = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        if let Some((_, table)) = matching
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(primary))
        {
            if let Some(key) = codex_table_key(table) {
                return Some(key);
            }
        }
    }
    for preferred in ["fireworks-ai", "fireworks", "nexus-fireworks"] {
        if let Some((_, table)) = matching
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(preferred))
        {
            if let Some(key) = codex_table_key(table) {
                return Some(key);
            }
        }
    }
    for (_, table) in matching {
        if let Some(key) = codex_table_key(table) {
            return Some(key);
        }
    }
    None
}

fn copilot_providers_config(ov: Option<&TestOverrides>) -> Option<Value> {
    let path = copilot_providers_path(ov)?;
    read_regular_json(&path, MAX_CONFIG_BYTES)
}

fn copilot_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let config = copilot_providers_config(ov)?;
    for (_, entry) in copilot_matching_entries(&config) {
        if let Some(key) = json_secret_key(entry) {
            return Some(key);
        }
    }
    None
}

fn harness_literal_key(harness: Harness, ov: Option<&TestOverrides>) -> Option<String> {
    match harness {
        Harness::OpenCode => opencode_literal_key(ov),
        Harness::Pi => pi_literal_key(ov),
        Harness::Claude => claude_literal_key(ov),
        Harness::Codex => codex_literal_key(ov),
        Harness::DeepSeek => None,
        Harness::Copilot => copilot_literal_key(ov),
    }
}

fn nexus_config_literal_key(ov: Option<&TestOverrides>) -> Option<String> {
    let config = nexus_config(ov)?;
    config
        .get("apiKey")
        .and_then(Value::as_str)
        .and_then(valid_fw_key)
}

fn nexus_api_key_file(ov: Option<&TestOverrides>) -> Option<String> {
    let path = ov
        .and_then(|o| o.nexus_api_key_file.clone())
        .or_else(|| nexus_home(ov).map(|d| d.join(".api-key")))?;
    let text = read_regular_text(&path, MAX_FILE_BYTES)?;
    valid_fw_key(&text)
}

fn decode_master_key(raw: &[u8]) -> Option<[u8; 32]> {
    if raw.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(raw);
        return Some(key);
    }
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = hex::decode(text).ok()?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Some(key)
}

fn keyring_master_key(ov: Option<&TestOverrides>) -> Option<[u8; 32]> {
    if let Some(raw) = env_lookup("KEYRING_FILE_MASTER_KEY", ov) {
        let trimmed = raw.trim();
        if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let bytes = hex::decode(trimmed).ok()?;
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Some(key);
        }
    }
    let key_path = ov
        .and_then(|o| o.keyring_key_file.clone())
        .or_else(|| xdg_config_home(ov).map(|d| d.join("keyring").join("file.key")))?;
    let raw = read_regular_file(&key_path, 1024)?;
    decode_master_key(&raw)
}

fn keyring_secrets_path(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    ov.and_then(|o| o.keyring_secrets_path.clone())
        .or_else(|| xdg_data_home(ov).map(|d| d.join("keyring").join("secrets.json")))
}

fn keyring_key(ov: Option<&TestOverrides>) -> Option<String> {
    let path = keyring_secrets_path(ov)?;
    let bytes = read_regular_file(&path, MAX_FILE_BYTES)?;
    if bytes.len() < 29 || bytes[0] != 1 {
        return None;
    }
    let key = keyring_master_key(ov)?;
    let nonce = &bytes[1..13];
    let tag = &bytes[13..29];
    let ciphertext = &bytes[29..];
    let mut payload = Vec::with_capacity(ciphertext.len() + tag.len());
    payload.extend_from_slice(ciphertext);
    payload.extend_from_slice(tag);
    let cipher = Aes256Gcm::new_from_slice(&key).ok()?;
    let nonce = Nonce::try_from(nonce).ok()?;
    let plaintext = cipher.decrypt(&nonce, payload.as_slice()).ok()?;
    let value: Value = serde_json::from_slice(&plaintext).ok()?;
    value
        .get("FireworksAI")?
        .get("fireworks-api-key")?
        .as_str()
        .and_then(valid_fw_key)
}

fn node_export_script(ov: Option<&TestOverrides>) -> Option<PathBuf> {
    nexus_home(ov).map(|dir| {
        dir.join("cli")
            .join("packages")
            .join("setup-cli")
            .join("bin")
            .join("nexus-key-export.mjs")
    })
}

async fn node_export_key(ov: Option<&TestOverrides>) -> Option<String> {
    let script = node_export_script(ov)?;
    let meta = std::fs::symlink_metadata(&script).ok()?;
    if !meta.is_file() {
        return None;
    }
    let program = ov
        .and_then(|o| o.node_binary.clone())
        .unwrap_or_else(|| PathBuf::from("node"));
    let mut cmd = Command::new(program);
    cmd.arg(&script);
    if let Some(home) = home_dir(ov) {
        cmd.arg("--home").arg(&home);
    }
    if let Some(nexus_dir) = env_lookup("NEXUS_HOME", ov).and_then(|v| expand_tilde(&v, ov)) {
        cmd.env("NEXUS_HOME", nexus_dir);
    }
    cmd.args(["key", "export", "--stored-only"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(NODE_EXPORT_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() || output.stdout.len() > MAX_KEY_BYTES {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    valid_fw_key(&text)
}

async fn resolve_api_key(harness: Harness, ov: Option<&TestOverrides>) -> Option<String> {
    if let Some(raw) = ov.and_then(|o| o.api_key.as_deref()) {
        if let Some(key) = valid_bearer_token(raw) {
            return Some(key);
        }
    }
    if let Some(key) = harness_literal_key(harness, ov) {
        return Some(key);
    }
    if let Some(key) = env_lookup("FIREWORKS_API_KEY", ov).and_then(|v| valid_fw_key(&v)) {
        return Some(key);
    }
    if let Some(key) = nexus_config_literal_key(ov) {
        return Some(key);
    }
    if let Some(key) = nexus_api_key_file(ov) {
        return Some(key);
    }
    if let Some(key) = keyring_key(ov) {
        return Some(key);
    }
    node_export_key(ov).await
}

fn fireworks_url_host(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let parsed = reqwest::Url::parse(trimmed)
        .or_else(|_| reqwest::Url::parse(&format!("https://{trimmed}")))
        .ok();
    parsed
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "fireworks.ai" || h.ends_with(".fireworks.ai"))
}

fn dsh_profile_routes_fireworks(text: &str) -> bool {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("fireworks.ai") && lower.contains("url") {
            return true;
        }
    }
    false
}

fn dsh_active_profile_routes_fireworks(ov: Option<&TestOverrides>) -> bool {
    let Some(home) = dsh_home(ov) else {
        return false;
    };
    let mut files = vec![home.join("cordis.patch.yml"), home.join("settings.yaml")];
    let profiles = home.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&profiles) {
        for entry in entries.flatten().take(64) {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            files.push(dir.join("cordis.patch.yml"));
            files.push(dir.join("settings.yaml"));
        }
    }
    files.into_iter().any(|path| {
        read_regular_text(&path, MAX_CONFIG_BYTES)
            .is_some_and(|text| dsh_profile_routes_fireworks(&text))
    })
}

pub(crate) fn codex_mode(ov: Option<&TestOverrides>) -> CodexMode {
    let Some(config) = codex_config_table(ov) else {
        let enabled = nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "codex"));
        return if enabled {
            CodexMode::Secondary
        } else {
            CodexMode::Inactive
        };
    };
    let matching = codex_matching_provider_tables(&config);
    let primary = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .is_some_and(|v| {
            is_nexus_provider_id(v) || matching.iter().any(|(id, _)| id.eq_ignore_ascii_case(v))
        });
    if primary {
        return CodexMode::Primary;
    }
    let has_provider_table = !matching.is_empty();
    let enabled = nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "codex"));
    if has_provider_table || enabled {
        CodexMode::Secondary
    } else {
        CodexMode::Inactive
    }
}

pub(crate) fn is_harness_active(harness: Harness, ov: Option<&TestOverrides>) -> bool {
    match harness {
        Harness::OpenCode => {
            if nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "opencode")) {
                return true;
            }
            let discovered = opencode_discovered_provider_ids(ov);
            if !discovered.is_empty() {
                return true;
            }
            opencode_db_path(ov)
                .is_some_and(|path| opencode_db_has_nexus_credential(&path, &discovered))
        }
        Harness::Pi => {
            if nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "pi")) {
                return true;
            }
            let discovered = pi_discovered_provider_ids(ov);
            if !discovered.is_empty() {
                return true;
            }
            let Some(dir) = pi_agent_dir(ov) else {
                return env_lookup("FIREWORKS_API_KEY", ov).is_some();
            };
            if let Some(Value::Object(settings)) =
                read_regular_json(&dir.join("settings.json"), MAX_CONFIG_BYTES)
            {
                let default_provider = settings
                    .get("defaultProvider")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.to_ascii_lowercase().contains("fireworks"));
                let enabled_models = settings
                    .get("enabledModels")
                    .and_then(Value::as_array)
                    .is_some_and(|models| {
                        models.iter().any(|m| {
                            m.as_str()
                                .is_some_and(|s| s.to_ascii_lowercase().contains("fireworks"))
                        })
                    });
                if default_provider || enabled_models {
                    return true;
                }
            }
            env_lookup("FIREWORKS_API_KEY", ov).is_some()
        }
        Harness::Claude => {
            let Some(settings) = claude_settings(ov) else {
                return false;
            };
            settings
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
                .and_then(Value::as_str)
                .is_some_and(fireworks_url_host)
        }
        Harness::Codex => codex_mode(ov) != CodexMode::Inactive,
        Harness::DeepSeek => {
            if nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "dsh")) {
                return true;
            }
            dsh_active_profile_routes_fireworks(ov)
        }
        Harness::Copilot => {
            if nexus_config(ov).is_some_and(|cfg| nexus_harness_enabled(&cfg, "copilot")) {
                return true;
            }
            copilot_providers_config(ov)
                .as_ref()
                .is_some_and(|cfg| !copilot_matching_entries(cfg).is_empty())
        }
    }
}

// ---- Process-wide single-flight cache -------------------------------------

static CACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn invalidate_cache() {
    CACHE_EPOCH.fetch_add(1, Ordering::AcqRel);
}

struct CachedEntry {
    at: Instant,
    epoch: u64,
    limits: AccountLimits,
}

type CacheGate = Arc<AsyncMutex<Option<CachedEntry>>>;
static CACHE_GATES: OnceLock<Mutex<HashMap<[u8; 32], CacheGate>>> = OnceLock::new();

fn cache_key(base_url: &str, api_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(base_url.as_bytes());
    hasher.update(b"\0");
    hasher.update(api_key.as_bytes());
    hasher.finalize().into()
}

async fn fetch_cached(base_url: &str, api_key: &str, ov: Option<&TestOverrides>) -> AccountLimits {
    let key = cache_key(base_url, api_key);
    let gate = {
        let mut gates = CACHE_GATES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        gates
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    };
    let mut guard = gate.lock().await;
    let epoch = CACHE_EPOCH.load(Ordering::Acquire);
    if let Some(entry) = guard.as_ref() {
        if entry.epoch == epoch && entry.at.elapsed() < CACHE_TTL {
            return entry.limits.clone();
        }
    }
    let limits = fetch_uncached(base_url, api_key, ov).await;
    if CACHE_EPOCH.load(Ordering::Acquire) == epoch {
        *guard = Some(CachedEntry {
            at: Instant::now(),
            epoch,
            limits: limits.clone(),
        });
    }
    limits
}

// ---- Identity resolution ---------------------------------------------------

static IDENTITY_CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();

fn minted_key_identity(api_key: &str, ov: Option<&TestOverrides>) -> Option<(String, String)> {
    let path = ov
        .and_then(|o| o.minted_key_path.clone())
        .or_else(|| nexus_home(ov).map(|d| d.join("minted-key.json")))?;
    let value = read_regular_json(&path, MAX_MINTED_KEY_BYTES)?;
    let fingerprint = value.get("keyFingerprint").and_then(Value::as_str)?.trim();
    let expected = sha256_hex(api_key.trim());
    if !fingerprint.eq_ignore_ascii_case(&expected) {
        return None;
    }
    let user_name = value.get("userName").and_then(Value::as_str)?;
    parse_user_name(user_name)
}

fn identity_cache_get(fingerprint: &str) -> Option<(String, String)> {
    let cache = IDENTITY_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    cache.get(fingerprint).cloned()
}

fn identity_cache_put(fingerprint: String, identity: (String, String)) {
    let mut cache = IDENTITY_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if cache.len() >= 256 {
        cache.clear();
    }
    cache.insert(fingerprint, identity);
}

fn valid_account_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("accounts/").unwrap_or(trimmed);
    (!trimmed.is_empty()
        && trimmed.len() <= 256
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then(|| trimmed.to_owned())
}

fn valid_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 512
        && !trimmed.contains('"')
        && !trimmed.chars().any(|c| c.is_control()))
    .then(|| trimmed.to_owned())
}

async fn resolve_identity(
    http: &Client,
    base_url: &str,
    api_key: &str,
    ov: Option<&TestOverrides>,
) -> Result<(String, String), &'static str> {
    if let Some(identity) = minted_key_identity(api_key, ov) {
        return Ok(identity);
    }
    let fingerprint = sha256_hex(api_key.trim());
    if let Some(identity) = identity_cache_get(&fingerprint) {
        return Ok(identity);
    }

    let verify_url = format!("{base_url}/verifyApiKey");
    let resp = http
        .get(&verify_url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway/1.0")
        .send()
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let status = resp.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err("not_authenticated");
    }
    if !status.is_success() {
        return Err("temporarily_unavailable");
    }
    let headers = resp.headers();
    let account_raw = headers
        .get("x-fireworks-account-id")
        .and_then(|v| v.to_str().ok())
        .ok_or("temporarily_unavailable")?;
    let email_raw = headers
        .get("x-fireworks-developer-email")
        .and_then(|v| v.to_str().ok())
        .ok_or("temporarily_unavailable")?;
    let account_id = valid_account_id(account_raw).ok_or("temporarily_unavailable")?;
    let email = valid_email(email_raw).ok_or("temporarily_unavailable")?;

    let users_url = format!("{base_url}/v1/accounts/{account_id}/users");
    let resp = http
        .get(&users_url)
        .query(&[
            ("filter", format!("email=\"{email}\"")),
            ("pageSize", "2".to_owned()),
        ])
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway/1.0")
        .send()
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let status = resp.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err("not_authenticated");
    }
    if !status.is_success() {
        return Err("temporarily_unavailable");
    }
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "temporarily_unavailable")?;
    let name = value
        .get("users")
        .and_then(Value::as_array)
        .and_then(|users| users.first())
        .and_then(|user| user.get("name"))
        .and_then(Value::as_str)
        .ok_or("temporarily_unavailable")?;
    let (found_account, user_id) = parse_user_name(name).ok_or("temporarily_unavailable")?;
    if found_account != account_id {
        return Err("temporarily_unavailable");
    }
    let identity = (account_id, user_id);
    identity_cache_put(fingerprint, identity.clone());
    Ok(identity)
}

// ---- Wire projection -------------------------------------------------------

fn parse_used_percent(value: &Value) -> Option<f64> {
    value
        .get("usedPercent")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn window_start_at(value: &Value) -> Option<u64> {
    value
        .get("startTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms)
}

fn window_resets_at(value: &Value) -> Option<u64> {
    value
        .get("endTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms)
}

fn window_duration_minutes(value: &Value, fallback: Option<u64>) -> Option<u64> {
    if let (Some(start_ms), Some(end_ms)) = (window_start_at(value), window_resets_at(value)) {
        if end_ms > start_ms {
            let mins = ((end_ms - start_ms).saturating_add(30_000) / 60_000).max(1);
            return Some(mins);
        }
    }
    fallback
}

struct UsageProjection {
    windows: Vec<AccountLimitWindow>,
    overage_status: Option<String>,
    any_exhausted: bool,
}

fn project_usage(value: &Value) -> Option<UsageProjection> {
    let mut windows = Vec::new();
    let rolling = value.get("rollingWindow");
    let (used, resets_at_ms, rolling_duration_minutes) = match rolling {
        Some(obj) if obj.is_object() => {
            let used = parse_used_percent(obj).unwrap_or(0.0);
            (
                used,
                window_resets_at(obj),
                window_duration_minutes(obj, Some(300)),
            )
        }
        Some(Value::Null) | None => (0.0, None, Some(300)),
        _ => (0.0, None, Some(300)),
    };
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    let mut any_exhausted = used >= 100.0 || remaining <= 0.0;
    windows.push(AccountLimitWindow {
        id: "five_hour".into(),
        label: None,
        unit: "percent".into(),
        used: Some(used),
        limit: Some(100.0),
        remaining: Some(remaining),
        window_duration_minutes: rolling_duration_minutes,
        resets_at_ms,
    });

    for (key, fallback_duration, label) in [
        ("daily", Some(1440), None),
        ("weekly", Some(10_080), None),
        ("monthly", None, Some("Monthly")),
    ] {
        if let Some(entry) = value.get(key).filter(|v| v.is_object()) {
            if let Some(used) = parse_used_percent(entry) {
                let remaining = (100.0 - used).clamp(0.0, 100.0);
                any_exhausted |= used >= 100.0 || remaining <= 0.0;
                let duration = if key == "monthly" {
                    None
                } else {
                    window_duration_minutes(entry, fallback_duration)
                };
                windows.push(AccountLimitWindow {
                    id: key.into(),
                    label: label.map(str::to_owned),
                    unit: "percent".into(),
                    used: Some(used),
                    limit: Some(100.0),
                    remaining: Some(remaining),
                    window_duration_minutes: duration,
                    resets_at_ms: window_resets_at(entry),
                });
            }
        }
    }

    let overage_status = value
        .get("overageStatus")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(UsageProjection {
        windows,
        overage_status,
        any_exhausted,
    })
}

fn format_nexus_plan_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
    {
        return None;
    }
    let words: Vec<String> = trimmed
        .split(|c: char| c == '_' || c == '-' || c.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_ascii_uppercase().to_string();
                    out.push_str(&chars.as_str().to_ascii_lowercase());
                    out
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        return None;
    }
    let joined = words.join(" ");
    if joined.eq_ignore_ascii_case("nexus")
        || joined
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("nexus "))
    {
        Some(joined)
    } else {
        Some(format!("Nexus {joined}"))
    }
}

fn valid_display_name(plan: &Value) -> Option<String> {
    let raw = plan.get("displayName").and_then(Value::as_str)?.trim();
    if raw.is_empty() || raw.len() > 64 || raw.chars().any(char::is_control) {
        return None;
    }
    Some(raw.to_owned())
}

pub(crate) fn project_plan_type(value: &Value) -> Option<String> {
    let plans = value.get("nexusPlans")?.as_array()?;
    let chosen = plans
        .iter()
        .find(|plan| {
            plan.get("state")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| matches!(s, "ACTIVE" | "CANCELING"))
        })
        .or_else(|| {
            plans.iter().find(|plan| {
                plan.get("state").and_then(Value::as_str).map(str::trim) != Some("ENDED")
            })
        })?;
    let tier = chosen
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let level = chosen
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    // `level` is checked before `tier` for individual plans: Nexus Max reports
    // `tier: PRO, level: MAX`.
    if tier == "ENTERPRISE" {
        return Some("Nexus Enterprise".to_owned());
    }
    if tier == "TEAMS" {
        return Some("Nexus Team".to_owned());
    }
    if !level.is_empty() {
        return match level.as_str() {
            "ULTRA" => Some("Nexus Ultra".to_owned()),
            "MAX" => Some("Nexus Max".to_owned()),
            "PRO" => Some("Nexus Pro".to_owned()),
            _ => valid_display_name(chosen).or_else(|| format_nexus_plan_token(&level)),
        };
    }
    match tier.as_str() {
        "ULTRA" => Some("Nexus Ultra".to_owned()),
        "MAX" => Some("Nexus Max".to_owned()),
        "PRO" => Some("Nexus Pro".to_owned()),
        "" => valid_display_name(chosen),
        _ => valid_display_name(chosen).or_else(|| format_nexus_plan_token(&tier)),
    }
}

fn is_personal_account(account: &Value) -> bool {
    match account.get("organization") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Object(map)) => map.is_empty(),
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    }
}

fn project_standing(
    usage: &UsageProjection,
    account: Option<&Value>,
) -> (Option<bool>, Option<bool>, Option<String>) {
    let overage_active = usage.overage_status.as_deref() == Some(FIREWORKS_OVERAGE_ACTIVE);
    let suspend_state = account
        .and_then(|a| a.get("suspendState"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let personal = account.is_some_and(is_personal_account);
    // `CREDIT_DEPLETED` only reflects a $0 pay-as-you-go overage wallet and
    // never blocks an active Nexus subscription while plan windows remain
    // under 100% (matching Nexus CLI `credit-standing.mjs`).
    let hard_suspended = suspend_state.is_some_and(|state| {
        !matches!(
            state,
            "UNSUSPENDED" | "CREDIT_DEPLETED" | "SUSPEND_STATE_UNSPECIFIED" | "UNSPECIFIED"
        )
    });
    if hard_suspended {
        return (
            Some(false),
            Some(true),
            Some("account_suspended".to_owned()),
        );
    }
    if !usage.any_exhausted {
        return (Some(true), Some(false), None);
    }
    let covered_by_overage = overage_active && personal && suspend_state == Some("UNSUSPENDED");
    if covered_by_overage {
        (Some(true), Some(false), None)
    } else if overage_active && personal && suspend_state == Some("CREDIT_DEPLETED") {
        (
            Some(false),
            Some(true),
            Some("credits_exhausted".to_owned()),
        )
    } else {
        (Some(false), Some(true), Some("quota_exhausted".to_owned()))
    }
}

async fn fetch_json(http: &Client, url: &str, api_key: &str) -> Result<Value, &'static str> {
    let resp = http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway/1.0")
        .send()
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let status = resp.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err("not_authenticated");
    }
    if !status.is_success() {
        return Err("temporarily_unavailable");
    }
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|_| "temporarily_unavailable")?;
    serde_json::from_slice(&bytes).map_err(|_| "temporarily_unavailable")
}

async fn fetch_uncached(
    base_url: &str,
    api_key: &str,
    ov: Option<&TestOverrides>,
) -> AccountLimits {
    let observed_at_ms = ov
        .and_then(|o| o.now_ms)
        .unwrap_or_else(crate::tasks::domain::now_ms);
    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };

    let (account_id, user_id) = match resolve_identity(&http, base_url, api_key, ov).await {
        Ok(identity) => identity,
        Err(reason) => return AccountLimits::unavailable(reason),
    };

    let usage_url = format!("{base_url}/v1/accounts/{account_id}/users/{user_id}/nexusPlanUsage");
    let plans_url = format!("{base_url}/v1/accounts/{account_id}/nexusPlans");
    let account_url = format!("{base_url}/v1/accounts/{account_id}");
    let (usage_res, plans_res, account_res) = tokio::join!(
        fetch_json(&http, &usage_url, api_key),
        fetch_json(&http, &plans_url, api_key),
        fetch_json(&http, &account_url, api_key),
    );
    let usage_value = match usage_res {
        Ok(value) => value,
        Err(reason) => return AccountLimits::unavailable(reason),
    };
    let Some(usage) = project_usage(&usage_value) else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };
    let plan_type = plans_res.ok().as_ref().and_then(project_plan_type);
    let account_value = account_res.ok();
    let (ordinary_usage_allowed, spend_control_reached, limit_reached_reason) =
        project_standing(&usage, account_value.as_ref());

    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms,
        ordinary_usage_allowed,
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "nexus-fireworks".into(),
            name: Some("Fireworks Nexus".into()),
            provider_ids: Vec::new(),
            plan_type,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached,
            limit_reached_reason,
            windows: usage.windows,
        }],
    }
}

/// Read Fireworks Nexus account limits for `harness`, or `None` when the
/// harness is not routed through Nexus.
pub(crate) async fn read_account_limits(
    harness: Harness,
    ov: Option<&TestOverrides>,
) -> Option<AccountLimits> {
    let explicit_key = ov
        .and_then(|o| o.api_key.as_deref())
        .and_then(valid_bearer_token)
        .is_some();
    if !is_harness_active(harness, ov) && !explicit_key {
        return None;
    }
    let Some(api_key) = resolve_api_key(harness, ov).await else {
        return Some(AccountLimits::unavailable("not_authenticated"));
    };
    let base_url = resolve_base_url(ov).trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        return Some(AccountLimits::unavailable("temporarily_unavailable"));
    }
    let mut limits = fetch_cached(&base_url, &api_key, ov).await;
    if limits.status == "available" {
        let provider_ids = fireworks_provider_ids(harness, ov);
        for bucket in &mut limits.limits {
            bucket.provider_ids = provider_ids.clone();
        }
    }
    Some(limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    fn temp_home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn isolated(base_url: String, home: &Path) -> TestOverrides {
        TestOverrides {
            base_url: Some(base_url),
            home_dir: Some(home.to_path_buf()),
            isolate_env: true,
            now_ms: Some(1_800_000_000_000),
            ..Default::default()
        }
    }

    fn mock_nexus(identity: &'static str) -> Router {
        Router::new()
            .route(
                "/verifyApiKey",
                get(|headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "Bearer fw_test_key" {
                        return (StatusCode::UNAUTHORIZED, HeaderMap::new());
                    }
                    let mut out = HeaderMap::new();
                    out.insert("x-fireworks-account-id", "acct_1".parse().unwrap());
                    out.insert(
                        "x-fireworks-developer-email",
                        "dev@example.com".parse().unwrap(),
                    );
                    (StatusCode::OK, out)
                }),
            )
            .route(
                "/v1/accounts/acct_1/users",
                get(
                    move |Query(params): Query<HashMap<String, String>>| async move {
                        assert_eq!(
                            params.get("filter").map(String::as_str),
                            Some("email=\"dev@example.com\"")
                        );
                        assert_eq!(params.get("pageSize").map(String::as_str), Some("2"));
                        Json(json!({
                            "users": [{
                                "name": identity
                            }]
                        }))
                    },
                ),
            )
            .route(
                "/v1/accounts/acct_1/users/user_1/nexusPlanUsage",
                get(|| async {
                    Json(json!({
                        "rollingWindow": {
                            "startTime": "2026-12-27T00:00:00Z",
                            "endTime": "2026-12-27T05:00:00Z",
                            "usedPercent": 12.5
                        },
                        "monthly": {
                            "startTime": "2026-12-01T00:00:00Z",
                            "endTime": "2027-01-01T00:00:00Z",
                            "usedPercent": 30.0
                        },
                        "overageStatus": "OVERAGE_STATUS_ACTIVE"
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_1/nexusPlans",
                get(|| async {
                    Json(json!({
                        "nexusPlans": [{
                            "state": "ACTIVE",
                            "tier": "PRO",
                            "level": "MAX"
                        }]
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_1",
                get(|| async {
                    Json(json!({
                        "suspendState": "UNSUSPENDED",
                        "organization": ""
                    }))
                }),
            )
    }

    use axum::extract::Query;

    #[tokio::test]
    async fn reads_usage_plan_and_standing_with_minted_key_fast_path() {
        let home = temp_home();
        std::fs::create_dir_all(home.path().join(".nexus")).unwrap();
        let key = "fw_test_key";
        std::fs::write(
            home.path().join(".nexus/minted-key.json"),
            serde_json::to_vec(&json!({
                "keyFingerprint": sha256_hex(key),
                "userName": "accounts/acct_1/users/user_1"
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v1/accounts/acct_1/users/user_1/nexusPlanUsage",
                get(|| async {
                    Json(json!({
                        "rollingWindow": null,
                        "monthly": {
                            "endTime": "2027-01-01T00:00:00Z",
                            "usedPercent": 40.0
                        },
                        "overageStatus": "OVERAGE_STATUS_DISABLED"
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_1/nexusPlans",
                get(|| async {
                    Json(json!({
                        "nexusPlans": [{
                            "state": "ACTIVE",
                            "tier": "PRO",
                            "level": "MAX"
                        }]
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_1",
                get(|| async {
                    Json(json!({
                        "suspendState": "UNSUSPENDED",
                        "organization": ""
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let ov = TestOverrides {
            api_key: Some(key.into()),
            ..isolated(base.clone(), home.path())
        };
        let limits = read_account_limits(Harness::Pi, Some(&ov)).await.unwrap();
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        let bucket = &limits.limits[0];
        assert_eq!(bucket.id, "nexus-fireworks");
        assert_eq!(bucket.name.as_deref(), Some("Fireworks Nexus"));
        assert_eq!(bucket.plan_type.as_deref(), Some("Nexus Max"));
        assert_eq!(bucket.windows[0].id, "five_hour");
        assert_eq!(bucket.windows[0].used, Some(0.0));
        assert_eq!(bucket.windows[0].remaining, Some(100.0));
        assert_eq!(bucket.windows[0].resets_at_ms, None);
        assert_eq!(bucket.windows[0].window_duration_minutes, Some(300));
        assert_eq!(bucket.windows[1].id, "monthly");
        assert_eq!(bucket.windows[1].label.as_deref(), Some("Monthly"));
        assert_eq!(bucket.windows[1].remaining, Some(60.0));
        assert_eq!(bucket.windows[1].resets_at_ms, Some(1_798_761_600_000));
        server.abort();
    }

    #[tokio::test]
    async fn network_identity_lookup_and_exhaustion_standing_rule() {
        let home = temp_home();
        let app = mock_nexus("accounts/acct_1/users/user_1");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Exhausted monthly window with active personal wallet still allows ordinary usage.
        let app2 = Router::new()
            .route("/verifyApiKey", get(|| async {
                let mut out = HeaderMap::new();
                out.insert("x-fireworks-account-id", "acct_1".parse().unwrap());
                out.insert("x-fireworks-developer-email", "dev@example.com".parse().unwrap());
                (StatusCode::OK, out)
            }))
            .route("/v1/accounts/acct_1/users", get(|| async {
                Json(json!({"users": [{"name": "accounts/acct_1/users/user_1"}]}))
            }))
            .route("/v1/accounts/acct_1/users/user_1/nexusPlanUsage", get(|| async {
                Json(json!({
                    "rollingWindow": {"usedPercent": 100.0, "endTime": "2026-12-27T05:00:00Z"},
                    "monthly": {"usedPercent": 10.0},
                    "overageStatus": "OVERAGE_STATUS_ACTIVE"
                }))
            }))
            .route("/v1/accounts/acct_1/nexusPlans", get(|| async {
                Json(json!({"nexusPlans": [{"state": "CANCELING", "tier": "PRO", "level": "MAX"}]}))
            }))
            .route("/v1/accounts/acct_1", get(|| async {
                Json(json!({"suspendState": "UNSUSPENDED", "organization": ""}))
            }));
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base2 = format!("http://{}", listener2.local_addr().unwrap());
        let server2 = tokio::spawn(async move { axum::serve(listener2, app2).await.unwrap() });

        let ov = TestOverrides {
            api_key: Some("fw_test_key".into()),
            ..isolated(base.clone(), home.path())
        };
        let limits = read_account_limits(Harness::Pi, Some(&ov)).await.unwrap();
        assert_eq!(limits.status, "available");
        assert_eq!(limits.limits[0].plan_type.as_deref(), Some("Nexus Max"));
        assert_eq!(limits.limits[0].windows[0].remaining, Some(87.5));
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(limits.limits[0].spend_control_reached, Some(false));
        assert_eq!(limits.limits[0].limit_reached_reason, None);

        // Same exhausted window with overage disabled blocks ordinary usage.
        let app3 = Router::new()
            .route(
                "/verifyApiKey",
                get(|| async {
                    let mut out = HeaderMap::new();
                    out.insert("x-fireworks-account-id", "acct_1".parse().unwrap());
                    out.insert(
                        "x-fireworks-developer-email",
                        "dev@example.com".parse().unwrap(),
                    );
                    (StatusCode::OK, out)
                }),
            )
            .route(
                "/v1/accounts/acct_1/users",
                get(|| async {
                    Json(json!({"users": [{"name": "accounts/acct_1/users/user_1"}]}))
                }),
            )
            .route(
                "/v1/accounts/acct_1/users/user_1/nexusPlanUsage",
                get(|| async {
                    Json(json!({
                        "rollingWindow": {"usedPercent": 100.0},
                        "monthly": {"usedPercent": 10.0},
                        "overageStatus": "OVERAGE_STATUS_DISABLED"
                    }))
                }),
            )
            .route(
                "/v1/accounts/acct_1/nexusPlans",
                get(|| async {
                    Json(
                        json!({"nexusPlans": [{"state": "ACTIVE", "tier": "PRO", "level": "MAX"}]}),
                    )
                }),
            )
            .route(
                "/v1/accounts/acct_1",
                get(|| async { Json(json!({"suspendState": "UNSUSPENDED", "organization": ""})) }),
            );
        let listener3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base3 = format!("http://{}", listener3.local_addr().unwrap());
        let server3 = tokio::spawn(async move { axum::serve(listener3, app3).await.unwrap() });

        let ov3 = TestOverrides {
            api_key: Some("fw_test_key_3".into()),
            ..isolated(base3, home.path())
        };
        let blocked = read_account_limits(Harness::Pi, Some(&ov3)).await.unwrap();
        assert_eq!(blocked.ordinary_usage_allowed, Some(false));
        assert_eq!(blocked.limits[0].spend_control_reached, Some(true));
        assert_eq!(
            blocked.limits[0].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );

        let ov2 = TestOverrides {
            api_key: Some("fw_test_key".into()),
            ..isolated(base2, home.path())
        };
        let active = read_account_limits(Harness::Pi, Some(&ov2)).await.unwrap();
        assert_eq!(active.ordinary_usage_allowed, Some(true));

        // Under-cap Nexus plan with `suspendState: "CREDIT_DEPLETED"` ($0 overage wallet)
        // MUST remain healthy (`ordinary_usage_allowed == Some(true)`, `spend_control_reached == Some(false)`),
        // and only report `credits_exhausted` after a plan window actually reaches 100%.
        let under_cap = project_usage(&json!({
            "rollingWindow": {"usedPercent": 8.3},
            "monthly": {"usedPercent": 39.7},
            "overageStatus": "OVERAGE_STATUS_DISABLED"
        }))
        .unwrap();
        let (allowed, spend_reached, reason) = project_standing(
            &under_cap,
            Some(&json!({"suspendState": "CREDIT_DEPLETED", "organization": ""})),
        );
        assert_eq!(allowed, Some(true));
        assert_eq!(spend_reached, Some(false));
        assert_eq!(reason, None);

        let at_cap_overage_depleted = project_usage(&json!({
            "rollingWindow": {"usedPercent": 100.0},
            "monthly": {"usedPercent": 39.7},
            "overageStatus": "OVERAGE_STATUS_ACTIVE"
        }))
        .unwrap();
        let (allowed2, spend_reached2, reason2) = project_standing(
            &at_cap_overage_depleted,
            Some(&json!({"suspendState": "CREDIT_DEPLETED", "organization": ""})),
        );
        assert_eq!(allowed2, Some(false));
        assert_eq!(spend_reached2, Some(true));
        assert_eq!(reason2.as_deref(), Some("credits_exhausted"));

        server.abort();
        server2.abort();
        server3.abort();
    }

    #[test]
    fn plan_tier_prefers_level_for_individual_plans() {
        let plan = |tier: &str, level: &str| json!({"nexusPlans": [{"state": "ACTIVE", "tier": tier, "level": level}]});
        assert_eq!(
            project_plan_type(&plan("PRO", "MAX")).as_deref(),
            Some("Nexus Max")
        );
        assert_eq!(
            project_plan_type(&plan("PRO", "ULTRA")).as_deref(),
            Some("Nexus Ultra")
        );
        assert_eq!(
            project_plan_type(&plan("ENTERPRISE", "MAX")).as_deref(),
            Some("Nexus Enterprise")
        );
        assert_eq!(
            project_plan_type(&plan("TEAMS", "PRO")).as_deref(),
            Some("Nexus Team")
        );
        assert_eq!(
            project_plan_type(&plan("PRO", "")).as_deref(),
            Some("Nexus Pro")
        );
        assert_eq!(
            project_plan_type(&json!({"nexusPlans": [
                {"state": "ENDED", "tier": "PRO"},
                {"state": "ACTIVE", "tier": "PRO", "level": "MAX"}
            ]}))
            .as_deref(),
            Some("Nexus Max")
        );
    }

    #[test]
    fn keyring_decrypts_fireworks_api_key_and_rejects_unsafe_keys() {
        let home = temp_home();
        let data = home.path().join(".local/share/keyring");
        let config = home.path().join(".config/keyring");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let master = [7u8; 32];
        std::fs::write(config.join("file.key"), master).unwrap();
        let nonce = [9u8; 12];
        let plaintext = br#"{"FireworksAI":{"fireworks-api-key":"fw_keyring_key"}}"#;
        let cipher = Aes256Gcm::new_from_slice(&master).unwrap();
        let nonce = Nonce::try_from(nonce.as_slice()).unwrap();
        let mut sealed = cipher.encrypt(&nonce, plaintext.as_slice()).unwrap();
        let tag = sealed.split_off(sealed.len() - 16);
        let ciphertext = sealed;
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&nonce);
        bytes.extend_from_slice(&tag);
        bytes.extend_from_slice(&ciphertext);
        std::fs::write(data.join("secrets.json"), bytes).unwrap();

        let ov = isolated("http://127.0.0.1:1".into(), home.path());
        let key = keyring_key(Some(&ov)).unwrap();
        assert_eq!(key, "fw_keyring_key");

        // `!`-prefixed shell commands and whitespace are rejected.
        assert!(valid_fw_key("!touch /tmp/x").is_none());
        assert!(valid_fw_key("fw_bad key").is_none());
        assert!(valid_fw_key("fw_ok_key").is_some());
    }

    #[tokio::test]
    async fn harness_activation_and_key_sources_are_provider_aware() {
        let home = temp_home();
        std::fs::create_dir_all(home.path().join(".nexus")).unwrap();
        std::fs::write(
            home.path().join(".nexus/config.json"),
            serde_json::to_vec(&json!({
                "harnesses": {
                    "dsh": {"enabled": true, "provider": "fireworks"},
                    "copilot": {"enabled": true, "provider": "fireworks"}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let ov = isolated("http://127.0.0.1:1".into(), home.path());
        assert!(is_harness_active(Harness::DeepSeek, Some(&ov)));
        assert!(is_harness_active(Harness::Copilot, Some(&ov)));
        assert!(!is_harness_active(Harness::Pi, Some(&ov)));

        // OpenCode provider config activates and supplies the literal key.
        let oc_dir = home.path().join(".config/opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(
            oc_dir.join("opencode.json"),
            serde_json::to_vec(&json!({
                "model": "nexus-fireworks/auto",
                "provider": {
                    "nexus-fireworks": {
                        "options": {"apiKey": "fw_opencode_key"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(is_harness_active(Harness::OpenCode, Some(&ov)));
        assert_eq!(
            resolve_api_key(Harness::OpenCode, Some(&ov))
                .await
                .as_deref(),
            Some("fw_opencode_key")
        );

        // Pi settings mention fireworks and auth.json supplies its key.
        let pi_dir = home.path().join(".pi/agent");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::write(
            pi_dir.join("settings.json"),
            serde_json::to_vec(&json!({"defaultProvider": "fireworks"})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            pi_dir.join("auth.json"),
            serde_json::to_vec(&json!({"fireworks": {"type": "api_key", "key": "fw_pi_key"}}))
                .unwrap(),
        )
        .unwrap();
        assert!(is_harness_active(Harness::Pi, Some(&ov)));
        assert_eq!(
            resolve_api_key(Harness::Pi, Some(&ov)).await.as_deref(),
            Some("fw_pi_key")
        );

        // Claude base URL activates and custom header supplies the key.
        let claude_dir = home.path().join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            serde_json::to_vec(&json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.fireworks.ai/inference",
                    "ANTHROPIC_CUSTOM_HEADERS": "X-Fireworks-Api-Key: fw_claude_key"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(is_harness_active(Harness::Claude, Some(&ov)));
        assert_eq!(
            resolve_api_key(Harness::Claude, Some(&ov)).await.as_deref(),
            Some("fw_claude_key")
        );

        // Codex primary vs secondary detection.
        let codex_dir = home.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"fireworks-ai\"\n[model_providers.fireworks-ai]\nexperimental_bearer_token = \"fw_codex_key\"\n",
        )
        .unwrap();
        assert_eq!(codex_mode(Some(&ov)), CodexMode::Primary);
        assert_eq!(
            resolve_api_key(Harness::Codex, Some(&ov)).await.as_deref(),
            Some("fw_codex_key")
        );
        std::fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"openai\"\n[model_providers.fireworks-ai]\n",
        )
        .unwrap();
        assert_eq!(codex_mode(Some(&ov)), CodexMode::Secondary);

        // Copilot providers.json activates and supplies the key.
        let copilot_dir = home.path().join(".copilot");
        std::fs::create_dir_all(&copilot_dir).unwrap();
        std::fs::write(
            copilot_dir.join("providers.json"),
            serde_json::to_vec(&json!({
                "providers": [{"name": "fireworks", "apiKey": "fw_copilot_key"}]
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(is_harness_active(Harness::Copilot, Some(&ov)));
        assert_eq!(
            resolve_api_key(Harness::Copilot, Some(&ov))
                .await
                .as_deref(),
            Some("fw_copilot_key")
        );
    }

    #[tokio::test]
    async fn invalidate_cache_forces_a_fresh_fetch() {
        let home = temp_home();
        let usage_calls = Arc::new(AtomicU64::new(0));
        let usage_calls_clone = usage_calls.clone();
        let app = Router::new()
            .route(
                "/verifyApiKey",
                get(|| async {
                    let mut out = HeaderMap::new();
                    out.insert("x-fireworks-account-id", "acct_1".parse().unwrap());
                    out.insert(
                        "x-fireworks-developer-email",
                        "dev@example.com".parse().unwrap(),
                    );
                    (StatusCode::OK, out)
                }),
            )
            .route(
                "/v1/accounts/acct_1/users",
                get(|| async {
                    Json(json!({"users": [{"name": "accounts/acct_1/users/user_1"}]}))
                }),
            )
            .route(
                "/v1/accounts/acct_1/users/user_1/nexusPlanUsage",
                get(move || {
                    let usage_calls = usage_calls_clone.clone();
                    async move {
                        usage_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "rollingWindow": {"usedPercent": 5.0},
                            "monthly": {"usedPercent": 10.0},
                            "overageStatus": "OVERAGE_STATUS_DISABLED"
                        }))
                    }
                }),
            )
            .route(
                "/v1/accounts/acct_1/nexusPlans",
                get(|| async { Json(json!({"nexusPlans": [{"state": "ACTIVE", "tier": "PRO"}]})) }),
            )
            .route(
                "/v1/accounts/acct_1",
                get(|| async { Json(json!({"suspendState": "UNSUSPENDED"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ov = TestOverrides {
            api_key: Some("fw_cache_key".into()),
            ..isolated(base, home.path())
        };
        let first = read_account_limits(Harness::Pi, Some(&ov)).await.unwrap();
        let second = read_account_limits(Harness::Pi, Some(&ov)).await.unwrap();
        assert_eq!(first.status, "available");
        assert_eq!(second.status, "available");
        assert_eq!(usage_calls.load(Ordering::SeqCst), 1);
        invalidate_cache();
        let _ = read_account_limits(Harness::Pi, Some(&ov)).await.unwrap();
        assert_eq!(usage_calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn custom_provider_aliases_detected_by_fireworks_url_across_harnesses() {
        let home = temp_home();
        let oc_dir = home.path().join(".config/opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(
            oc_dir.join("opencode.json"),
            serde_json::to_vec(&json!({
                "model": "my-fw-nexus/auto",
                "provider": {
                    "my-fw-nexus": {
                        "baseURL": "https://api.fireworks.ai/inference/v1",
                        "options": {"apiKey": "fw_custom_opencode_key"}
                    },
                    "unrelated": {
                        "baseURL": "https://api.example.com/v1",
                        "options": {"apiKey": "fw_must_not_match"}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let pi_dir = home.path().join(".pi/agent");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::write(
            pi_dir.join("models.json"),
            serde_json::to_vec(&json!({
                "providers": {
                    "custom-pi-fw": {
                        "baseUrl": "https://inference.fireworks.ai/v1",
                        "apiKey": "fw_custom_pi_models_key"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let codex_dir = home.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"my-codex-fw\"\n\
             [model_providers.my-codex-fw]\n\
             base_url = \"https://api.fireworks.ai/inference/v1\"\n\
             api_key = \"fw_custom_codex_key\"\n",
        )
        .unwrap();

        let copilot_dir = home.path().join(".copilot");
        std::fs::create_dir_all(&copilot_dir).unwrap();
        std::fs::write(
            copilot_dir.join("providers.json"),
            serde_json::to_vec(&json!({
                "providers": [{
                    "name": "my-copilot-fw",
                    "endpoint": "https://api.fireworks.ai/inference/v1",
                    "apiKey": "fw_custom_copilot_key"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let ov = isolated("http://127.0.0.1:1".into(), home.path());
        assert!(is_harness_active(Harness::OpenCode, Some(&ov)));
        assert_eq!(
            discovered_provider_ids(Harness::OpenCode, Some(&ov)),
            vec!["my-fw-nexus"]
        );
        assert!(fireworks_provider_ids(Harness::OpenCode, Some(&ov))
            .iter()
            .any(|id| id == "my-fw-nexus"));
        assert_eq!(
            resolve_api_key(Harness::OpenCode, Some(&ov))
                .await
                .as_deref(),
            Some("fw_custom_opencode_key")
        );

        assert!(is_harness_active(Harness::Pi, Some(&ov)));
        assert_eq!(
            discovered_provider_ids(Harness::Pi, Some(&ov)),
            vec!["custom-pi-fw"]
        );
        assert_eq!(
            resolve_api_key(Harness::Pi, Some(&ov)).await.as_deref(),
            Some("fw_custom_pi_models_key")
        );
        // Pi auth.json under the custom provider key takes precedence over models.json literal apiKey.
        std::fs::write(
            pi_dir.join("auth.json"),
            serde_json::to_vec(&json!({
                "custom-pi-fw": {"type": "api_key", "key": "fw_custom_pi_auth_key"}
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            resolve_api_key(Harness::Pi, Some(&ov)).await.as_deref(),
            Some("fw_custom_pi_auth_key")
        );

        assert_eq!(codex_mode(Some(&ov)), CodexMode::Primary);
        assert_eq!(
            discovered_provider_ids(Harness::Codex, Some(&ov)),
            vec!["my-codex-fw"]
        );
        assert_eq!(
            resolve_api_key(Harness::Codex, Some(&ov)).await.as_deref(),
            Some("fw_custom_codex_key")
        );

        assert!(is_harness_active(Harness::Copilot, Some(&ov)));
        assert_eq!(
            discovered_provider_ids(Harness::Copilot, Some(&ov)),
            vec!["my-copilot-fw"]
        );
        assert_eq!(
            resolve_api_key(Harness::Copilot, Some(&ov))
                .await
                .as_deref(),
            Some("fw_custom_copilot_key")
        );
    }

    #[test]
    fn dynamic_rolling_window_duration_future_windows_and_plan_tiers() {
        let projected = project_usage(&json!({
            "rollingWindow": {
                "startTime": "2026-12-27T00:00:00Z",
                "endTime": "2026-12-27T04:00:00Z",
                "usedPercent": 20.0
            },
            "daily": {
                "startTime": "2026-12-27T00:00:00Z",
                "endTime": "2026-12-28T00:00:00Z",
                "usedPercent": 35.0
            },
            "weekly": {
                "endTime": "2027-01-03T00:00:00Z",
                "usedPercent": 50.0
            },
            "monthly": {
                "endTime": "2027-01-01T00:00:00Z",
                "usedPercent": 60.0
            },
            "overageStatus": "OVERAGE_STATUS_DISABLED"
        }))
        .unwrap();

        assert_eq!(projected.windows.len(), 4);
        assert_eq!(projected.windows[0].id, "five_hour");
        assert_eq!(projected.windows[0].window_duration_minutes, Some(240));
        assert_eq!(projected.windows[1].id, "daily");
        assert_eq!(projected.windows[1].window_duration_minutes, Some(1440));
        assert_eq!(projected.windows[1].remaining, Some(65.0));
        assert_eq!(projected.windows[2].id, "weekly");
        assert_eq!(projected.windows[2].window_duration_minutes, Some(10_080));
        assert_eq!(projected.windows[2].remaining, Some(50.0));
        assert_eq!(projected.windows[3].id, "monthly");
        assert_eq!(projected.windows[3].label.as_deref(), Some("Monthly"));
        assert_eq!(projected.windows[3].window_duration_minutes, None);

        // Future-proof plan type formatting.
        assert_eq!(
            project_plan_type(&json!({
                "nexusPlans": [{"state": "ACTIVE", "tier": "PLUS"}]
            }))
            .as_deref(),
            Some("Nexus Plus")
        );
        assert_eq!(
            project_plan_type(&json!({
                "nexusPlans": [{"state": "ACTIVE", "tier": "PRO", "level": "STARTER"}]
            }))
            .as_deref(),
            Some("Nexus Starter")
        );
        assert_eq!(
            project_plan_type(&json!({
                "nexusPlans": [{"state": "ACTIVE", "tier": "CUSTOM", "displayName": "Nexus Studio"}]
            }))
            .as_deref(),
            Some("Nexus Studio")
        );
    }

    #[tokio::test]
    async fn supports_nexus_home_and_fireworks_base_url_overrides() {
        let home = temp_home();
        let custom_nexus = home.path().join("custom-nexus-dir");
        std::fs::create_dir_all(&custom_nexus).unwrap();
        let key = "fw_nexus_home_key";
        std::fs::write(custom_nexus.join(".api-key"), key).unwrap();
        std::fs::write(
            custom_nexus.join("config.json"),
            serde_json::to_vec(&json!({
                "apiBaseUrl": "https://staging.fireworks.ai/",
                "harnesses": {"pi": {"enabled": true, "provider": "fireworks"}}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            custom_nexus.join("minted-key.json"),
            serde_json::to_vec(&json!({
                "keyFingerprint": sha256_hex(key),
                "userName": "accounts/acct_home/users/user_home"
            }))
            .unwrap(),
        )
        .unwrap();

        let ov = TestOverrides {
            home_dir: Some(home.path().to_path_buf()),
            env: vec![("NEXUS_HOME".into(), "~/custom-nexus-dir".into())],
            isolate_env: true,
            ..Default::default()
        };
        assert!(is_harness_active(Harness::Pi, Some(&ov)));
        assert_eq!(
            resolve_api_key(Harness::Pi, Some(&ov)).await.as_deref(),
            Some(key)
        );
        assert_eq!(
            minted_key_identity(key, Some(&ov)),
            Some(("acct_home".into(), "user_home".into()))
        );
        assert_eq!(resolve_base_url(Some(&ov)), "https://staging.fireworks.ai");

        // Env override takes precedence when valid https fireworks host; invalid hosts fall back.
        let ov_env = TestOverrides {
            env: vec![
                ("NEXUS_HOME".into(), "~/custom-nexus-dir".into()),
                (
                    "NEXUS_API_URL".into(),
                    "https://custom.fireworks.ai/".into(),
                ),
            ],
            ..ov.clone()
        };
        assert_eq!(
            resolve_base_url(Some(&ov_env)),
            "https://custom.fireworks.ai"
        );

        let ov_bad = TestOverrides {
            env: vec![
                ("NEXUS_API_URL".into(), "http://api.fireworks.ai".into()),
                (
                    "FIREWORKS_API_BASE_URL".into(),
                    "https://evil.example.com".into(),
                ),
            ],
            ..isolated("".into(), home.path())
        };
        let ov_bad = TestOverrides {
            base_url: None,
            ..ov_bad
        };
        assert_eq!(resolve_base_url(Some(&ov_bad)), DEFAULT_BASE_URL);
    }
}
