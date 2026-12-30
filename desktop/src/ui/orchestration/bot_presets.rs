//! Shared Named Bot avatar preset catalog (`BOT_AVATAR_PRESETS`) and verified
//! remote 20-avatar library (`GET https://muqun.dev/api/bot-avatars/index.json`).
//!
//! The 10 bundled companion IDs, order, asset bytes, and deterministic
//! `default_preset_for_bot_id` fallback (`sum of Unicode code points % 10`)
//! match the Mobile App's `src/lib/bot-avatar-presets.ts` 1:1 and NEVER remap
//! when additional remote catalog avatars (`11..=N`) are loaded.
//!
//! Remote catalog index and assets match `src/lib/bot-avatar-catalog.ts`:
//! - Index bounded to 256 KiB and at most 128 square entries (`1..=2048` px).
//! - Asset paths strictly confined to `<id>/<version>.(webp|png)` under the
//!   public HTTPS catalog origin (`https://muqun.dev/api/bot-avatars/`).
//! - Byte length and SHA-256 verified BEFORE passing bytes to any image decoder;
//!   container format and square dimensions verified BEFORE caching or rendering;
//!   selected presets normalized to `<= 512×512` PNG before authenticated
//!   `PUT /api/orchestrations/bots/{id}/avatar` upload.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{ETAG, IF_NONE_MATCH};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::theme::gallery::{public_theme_url, write_atomic, REDIRECTS};

pub const BOT_AVATAR_CATALOG_BASE: &str = "https://muqun.dev/api/bot-avatars/";
pub const MAX_CATALOG_BYTES: usize = 256 * 1024;
pub const MAX_CATALOG_AVATARS: usize = 128;
pub const MAX_AVATAR_IMAGE_BYTES: usize = 1024 * 1024;
pub const MAX_AVATAR_DIM: u32 = 2048;
pub const MAX_AVATAR_PIXELS: u64 = 4_194_304;
const CATALOG_TTL: Duration = Duration::from_secs(300);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const AVATAR_TIMEOUT: Duration = Duration::from_secs(15);
const NORMALIZED_UPLOAD_MAX_SIDE: u32 = 512;

pub struct BotAvatarPresetSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub webp: &'static [u8],
}

pub struct BotAvatarPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub webp: Arc<[u8]>,
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub normalized_png: Arc<[u8]>,
    pub normalized_width: u32,
    pub normalized_height: u32,
    pub normalized_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogBotAvatar {
    pub id: String,
    pub name: String,
    pub version: String,
    pub path: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct LoadedCatalogAvatar {
    pub entry: CatalogBotAvatar,
    pub bytes: Arc<[u8]>,
    pub normalized_png: Arc<[u8]>,
    pub normalized_width: u32,
    pub normalized_height: u32,
    pub normalized_sha256: String,
}

pub const BOT_AVATAR_PRESET_SPECS: [BotAvatarPresetSpec; 10] = [
    BotAvatarPresetSpec {
        id: "home",
        label: "Night Cat",
        webp: include_bytes!("../../../assets/bot-avatars/home.webp"),
    },
    BotAvatarPresetSpec {
        id: "work",
        label: "Courier",
        webp: include_bytes!("../../../assets/bot-avatars/work.webp"),
    },
    BotAvatarPresetSpec {
        id: "docs",
        label: "Paper Crane",
        webp: include_bytes!("../../../assets/bot-avatars/docs.webp"),
    },
    BotAvatarPresetSpec {
        id: "reviewer",
        label: "Mirror",
        webp: include_bytes!("../../../assets/bot-avatars/reviewer.webp"),
    },
    BotAvatarPresetSpec {
        id: "tester",
        label: "Capsule",
        webp: include_bytes!("../../../assets/bot-avatars/tester.webp"),
    },
    BotAvatarPresetSpec {
        id: "tape-fox",
        label: "Tape Fox",
        webp: include_bytes!("../../../assets/bot-avatars/tape-fox.webp"),
    },
    BotAvatarPresetSpec {
        id: "jelly",
        label: "Jelly",
        webp: include_bytes!("../../../assets/bot-avatars/jelly.webp"),
    },
    BotAvatarPresetSpec {
        id: "raven",
        label: "Raven",
        webp: include_bytes!("../../../assets/bot-avatars/raven.webp"),
    },
    BotAvatarPresetSpec {
        id: "ghost",
        label: "Ghost",
        webp: include_bytes!("../../../assets/bot-avatars/ghost.webp"),
    },
    BotAvatarPresetSpec {
        id: "satellite-rabbit",
        label: "Satellite Rabbit",
        webp: include_bytes!("../../../assets/bot-avatars/satellite-rabbit.webp"),
    },
];

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Normalize a decoded image into a static `<= 512×512` PNG buffer before
/// authenticated upload to Gateway (`PUT /api/orchestrations/bots/{id}/avatar`).
pub fn normalize_decoded_to_png_512(
    img: &image::DynamicImage,
) -> anyhow::Result<(Arc<[u8]>, u32, u32, String)> {
    let (w, h) = (img.width(), img.height());
    anyhow::ensure!(w > 0 && h > 0, "Invalid avatar dimensions");
    let resized = if w > NORMALIZED_UPLOAD_MAX_SIDE || h > NORMALIZED_UPLOAD_MAX_SIDE {
        img.resize(
            NORMALIZED_UPLOAD_MAX_SIDE,
            NORMALIZED_UPLOAD_MAX_SIDE,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img.clone()
    };
    let (nw, nh) = (resized.width(), resized.height());
    let mut out = Vec::new();
    resized.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
    let sha = sha256_hex(&out);
    Ok((Arc::<[u8]>::from(out), nw, nh, sha))
}

pub fn presets() -> &'static [BotAvatarPreset; 10] {
    static LOADED: OnceLock<[BotAvatarPreset; 10]> = OnceLock::new();
    LOADED.get_or_init(|| {
        std::array::from_fn(|idx| {
            let spec = &BOT_AVATAR_PRESET_SPECS[idx];
            let sha256 = sha256_hex(spec.webp);
            let decoded = image::load_from_memory(spec.webp).ok();
            let (width, height) = decoded
                .as_ref()
                .map(|i| (i.width(), i.height()))
                .unwrap_or((512, 512));
            let webp = Arc::<[u8]>::from(spec.webp);
            let (normalized_png, normalized_width, normalized_height, normalized_sha256) = decoded
                .as_ref()
                .and_then(|img| normalize_decoded_to_png_512(img).ok())
                .unwrap_or_else(|| (webp.clone(), width, height, sha256.clone()));
            BotAvatarPreset {
                id: spec.id,
                label: spec.label,
                webp,
                sha256,
                width,
                height,
                normalized_png,
                normalized_width,
                normalized_height,
                normalized_sha256,
            }
        })
    })
}

pub fn preset_by_id(id: &str) -> Option<&'static BotAvatarPreset> {
    presets().iter().find(|p| p.id == id)
}

pub fn preset_by_original_sha256(sha256: &str) -> Option<&'static BotAvatarPreset> {
    if sha256.is_empty() {
        return None;
    }
    presets()
        .iter()
        .find(|p| p.sha256 == sha256 || p.normalized_sha256 == sha256)
}

/// Deterministic default Bot avatar matching Mobile App's `defaultBotAvatar(id)`:
/// `Array.from(id).reduce((total, ch) => total + ch.codePointAt(0)!, 0) % 10`.
/// Always indexes ONLY the 10 bundled presets so expanding the remote catalog
/// never remaps existing Bots.
pub fn default_preset_for_bot_id(bot_id: &str) -> &'static BotAvatarPreset {
    let all = presets();
    let sum: usize = bot_id.chars().map(|c| c as usize).sum();
    &all[sum % all.len()]
}

fn valid_avatar_id(id: &str) -> bool {
    let mut b = id.bytes();
    id.len() <= 64
        && b.next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn valid_avatar_version(ver: &str) -> bool {
    let parts: Vec<&str> = ver.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|c| c.is_ascii_digit()))
}

fn valid_hex_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub fn validate_catalog_entry(entry: &CatalogBotAvatar) -> anyhow::Result<()> {
    let ext = match entry.mime.as_str() {
        "image/png" => "png",
        "image/webp" => "webp",
        _ => anyhow::bail!("Invalid avatar entry"),
    };
    let expected_path = format!("{}/{}.{ext}", entry.id, entry.version);
    let name_trimmed = entry.name.trim();
    let valid_name = !name_trimmed.is_empty()
        && entry.name.chars().count() <= 80
        && !entry.name.chars().any(char::is_control);
    let pixels = (entry.width as u64).saturating_mul(entry.height as u64);
    anyhow::ensure!(
        valid_avatar_id(&entry.id)
            && valid_name
            && valid_avatar_version(&entry.version)
            && entry.path == expected_path
            && entry.bytes >= 1
            && entry.bytes <= MAX_AVATAR_IMAGE_BYTES as u64
            && valid_hex_sha256(&entry.sha256)
            && entry.width >= 1
            && entry.width <= MAX_AVATAR_DIM
            && entry.height == entry.width
            && pixels <= MAX_AVATAR_PIXELS,
        "Invalid avatar entry"
    );
    Ok(())
}

/// Exact port of `parseBotAvatarCatalog(bytes)` in `src/lib/bot-avatar-catalog.ts`.
pub fn parse_bot_avatar_catalog(bytes: &[u8]) -> anyhow::Result<Vec<CatalogBotAvatar>> {
    anyhow::ensure!(
        bytes.len() <= MAX_CATALOG_BYTES,
        "Avatar catalog exceeds its limit"
    );
    let text = std::str::from_utf8(bytes).map_err(|_| anyhow::anyhow!("Invalid avatar catalog"))?;
    let doc: serde_json::Value =
        serde_json::from_str(text).map_err(|_| anyhow::anyhow!("Invalid avatar catalog"))?;
    anyhow::ensure!(
        doc.get("format").and_then(|v| v.as_str()) == Some("muqun-bot-avatar-index")
            && doc.get("schemaVersion").and_then(|v| v.as_u64()) == Some(1),
        "Invalid avatar catalog"
    );
    let rows = doc
        .get("avatars")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("Invalid avatar catalog"))?;
    anyhow::ensure!(rows.len() <= MAX_CATALOG_AVATARS, "Invalid avatar catalog");

    let mut seen = HashSet::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Invalid avatar entry"))?;
        let str_field = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("Invalid avatar entry"))
        };
        let u64_int = |k: &str| {
            let n = obj
                .get(k)
                .and_then(|v| v.as_f64())
                .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0)
                .ok_or_else(|| anyhow::anyhow!("Invalid avatar entry"))?;
            Ok::<u64, anyhow::Error>(n as u64)
        };
        let entry = CatalogBotAvatar {
            id: str_field("id")?,
            name: str_field("name")?,
            version: str_field("version")?,
            path: str_field("path")?,
            mime: str_field("mime")?,
            bytes: u64_int("bytes")?,
            sha256: str_field("sha256")?,
            width: u32::try_from(u64_int("width")?)
                .map_err(|_| anyhow::anyhow!("Invalid avatar entry"))?,
            height: u32::try_from(u64_int("height")?)
                .map_err(|_| anyhow::anyhow!("Invalid avatar entry"))?,
        };
        validate_catalog_entry(&entry)?;
        anyhow::ensure!(seen.insert(entry.id.clone()), "Invalid avatar entry");
        out.push(entry);
    }
    Ok(out)
}

/// Verify byte length and SHA-256 BEFORE decoding, then verify container format
/// and exact square dimensions BEFORE caching, rendering, or normalizing to PNG.
pub fn verify_and_normalize_catalog_avatar(
    entry: &CatalogBotAvatar,
    bytes: &[u8],
) -> anyhow::Result<LoadedCatalogAvatar> {
    validate_catalog_entry(entry)?;
    anyhow::ensure!(
        bytes.len() as u64 == entry.bytes && sha256_hex(bytes) == entry.sha256,
        "Avatar integrity mismatch"
    );
    let expected_fmt = match entry.mime.as_str() {
        "image/png" => image::ImageFormat::Png,
        "image/webp" => image::ImageFormat::WebP,
        _ => anyhow::bail!("Avatar image metadata mismatch"),
    };
    let actual_fmt = image::guess_format(bytes)
        .map_err(|_| anyhow::anyhow!("Avatar image metadata mismatch"))?;
    anyhow::ensure!(actual_fmt == expected_fmt, "Avatar image metadata mismatch");
    let decoded = image::load_from_memory_with_format(bytes, expected_fmt)
        .map_err(|_| anyhow::anyhow!("Avatar image metadata mismatch"))?;
    anyhow::ensure!(
        decoded.width() == entry.width && decoded.height() == entry.height,
        "Avatar image metadata mismatch"
    );
    let (normalized_png, normalized_width, normalized_height, normalized_sha256) =
        normalize_decoded_to_png_512(&decoded)?;
    Ok(LoadedCatalogAvatar {
        entry: entry.clone(),
        bytes: Arc::<[u8]>::from(bytes),
        normalized_png,
        normalized_width,
        normalized_height,
        normalized_sha256,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CatalogCacheMeta {
    etag: Option<String>,
    fetched_at: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn catalog_base() -> anyhow::Result<String> {
    let raw = std::env::var("MUQUN_BOT_AVATAR_CATALOG")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| BOT_AVATAR_CATALOG_BASE.to_string());
    let url = public_theme_url(&raw, None)?.to_string();
    anyhow::ensure!(url.ends_with('/'), "Avatar catalog base must end with /");
    Ok(url)
}

async fn read_bounded_body(mut resp: reqwest::Response, max: usize) -> anyhow::Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n > max as u64) {
        anyhow::bail!("Avatar download exceeds its limit");
    }
    let mut out = Vec::with_capacity(resp.content_length().unwrap_or(0).min(max as u64) as usize);
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(
            out.len() + chunk.len() <= max,
            "Avatar download exceeds its limit"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn fetch_catalog_entries(
    client: &reqwest::Client,
    base: &str,
    cache_dir: &Path,
) -> anyhow::Result<Vec<CatalogBotAvatar>> {
    let index_file = cache_dir.join("index.json");
    let meta_file = cache_dir.join("index.meta.json");
    let cached: Option<(Vec<CatalogBotAvatar>, CatalogCacheMeta)> =
        std::fs::read(&index_file).ok().and_then(|bytes| {
            let parsed = parse_bot_avatar_catalog(&bytes).ok()?;
            let meta = std::fs::read(&meta_file)
                .ok()
                .and_then(|m| serde_json::from_slice(&m).ok())
                .unwrap_or_default();
            Some((parsed, meta))
        });
    if let Some((entries, meta)) = &cached {
        if now_secs().saturating_sub(meta.fetched_at) < CATALOG_TTL.as_secs() {
            return Ok(entries.clone());
        }
    }
    let url = public_theme_url("index.json", Some(base))?;
    anyhow::ensure!(url.as_str().starts_with(base), "Invalid avatar catalog");
    let etag = cached.as_ref().and_then(|(_, m)| m.etag.clone());
    let mut req = client.get(url).timeout(CATALOG_TIMEOUT);
    if let Some(ref tag) = etag {
        req = req.header(IF_NONE_MATCH, tag);
    }
    match req.send().await {
        Ok(resp) if resp.status() == StatusCode::NOT_MODIFIED && etag.is_some() => {
            let (entries, mut meta) =
                cached.ok_or_else(|| anyhow::anyhow!("Avatar catalog unavailable"))?;
            meta.fetched_at = now_secs();
            if let Ok(json) = serde_json::to_vec(&meta) {
                let _ = write_atomic(&meta_file, &json);
            }
            Ok(entries)
        }
        Ok(resp) if resp.status() == StatusCode::OK => {
            let new_etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let bytes = read_bounded_body(resp, MAX_CATALOG_BYTES).await?;
            let entries = parse_bot_avatar_catalog(&bytes)?;
            let _ = write_atomic(&index_file, &bytes);
            if let Ok(json) = serde_json::to_vec(&CatalogCacheMeta {
                etag: new_etag,
                fetched_at: now_secs(),
            }) {
                let _ = write_atomic(&meta_file, &json);
            }
            Ok(entries)
        }
        Ok(_) | Err(_) => match cached {
            Some((entries, _)) => Ok(entries),
            None => anyhow::bail!("Avatar catalog unavailable"),
        },
    }
}

async fn resolve_one_catalog_avatar(
    client: &reqwest::Client,
    base: &str,
    cache_dir: &Path,
    entry: CatalogBotAvatar,
) -> anyhow::Result<LoadedCatalogAvatar> {
    validate_catalog_entry(&entry)?;
    // Fast path 1: bundled companion preset with identical SHA-256.
    if let Some(bundled) = presets().iter().find(|p| p.sha256 == entry.sha256) {
        if bundled.width == entry.width && bundled.height == entry.height {
            return Ok(LoadedCatalogAvatar {
                entry,
                bytes: bundled.webp.clone(),
                normalized_png: bundled.normalized_png.clone(),
                normalized_width: bundled.normalized_width,
                normalized_height: bundled.normalized_height,
                normalized_sha256: bundled.normalized_sha256.clone(),
            });
        }
    }
    let ext = if entry.mime == "image/png" {
        "png"
    } else {
        "webp"
    };
    let cache_file = cache_dir.join(format!(
        "avatar-{}-{}-{}.{ext}",
        entry.id,
        entry.version,
        &entry.sha256[..16]
    ));
    // Fast path 2: disk cache, re-verified (SHA-256 + container + dimensions) before use.
    if let Ok(disk_bytes) = std::fs::read(&cache_file) {
        if let Ok(loaded) = tokio::task::spawn_blocking({
            let entry = entry.clone();
            move || verify_and_normalize_catalog_avatar(&entry, &disk_bytes)
        })
        .await?
        {
            return Ok(loaded);
        }
    }
    let url = public_theme_url(&entry.path, Some(base))?;
    anyhow::ensure!(url.as_str().starts_with(base), "Invalid avatar entry");
    let resp = client.get(url).timeout(AVATAR_TIMEOUT).send().await?;
    anyhow::ensure!(resp.status() == StatusCode::OK, "Avatar download failed");
    let downloaded = read_bounded_body(resp, MAX_AVATAR_IMAGE_BYTES).await?;
    let cache_out = cache_file.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<LoadedCatalogAvatar> {
        let verified = verify_and_normalize_catalog_avatar(&entry, &downloaded)?;
        let _ = write_atomic(&cache_out, &downloaded);
        Ok(verified)
    })
    .await?
}

/// Fetch, verify, cache, and normalize the shared remote Bot avatar library.
/// Admits at most 2 concurrent asset downloads and preserves catalog ordering.
pub async fn load_remote_catalog() -> Result<Vec<LoadedCatalogAvatar>, String> {
    let inner = async {
        let (_, state_dir) = crate::platform::directories()?;
        let cache_dir = state_dir.join("bot-avatars");
        let base = catalog_base()?;
        let allowed = base.clone();
        let client = reqwest::Client::builder()
            .connect_timeout(CATALOG_TIMEOUT)
            .user_agent(concat!("muqun-desktop/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= REDIRECTS {
                    attempt.error("too many redirects")
                } else if attempt.url().as_str().starts_with(&allowed) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()?;
        let entries = fetch_catalog_entries(&client, &base, &cache_dir).await?;
        let indexed: Vec<(usize, CatalogBotAvatar)> = entries.into_iter().enumerate().collect();
        let queue = Arc::new(std::sync::Mutex::new({
            let mut rev = indexed;
            rev.reverse();
            rev
        }));
        let out = Arc::new(std::sync::Mutex::new(
            Vec::<(usize, LoadedCatalogAvatar)>::new(),
        ));
        let any_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (client, base, cache_dir, queue, out, any_failed) = (
                client.clone(),
                base.clone(),
                cache_dir.clone(),
                queue.clone(),
                out.clone(),
                any_failed.clone(),
            );
            workers.push(tokio::spawn(async move {
                loop {
                    let Some((idx, entry)) = queue.lock().unwrap().pop() else {
                        return;
                    };
                    match resolve_one_catalog_avatar(&client, &base, &cache_dir, entry).await {
                        Ok(loaded) => out.lock().unwrap().push((idx, loaded)),
                        Err(err) => {
                            tracing::debug!("remote bot avatar skipped: {err:#}");
                            any_failed.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            }));
        }
        for w in workers {
            let _ = w.await;
        }
        let mut collected = std::mem::take(&mut *out.lock().unwrap());
        if collected.is_empty() && any_failed.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("Could not load remote companion avatars");
        }
        collected.sort_by_key(|(idx, _)| *idx);
        Ok::<Vec<LoadedCatalogAvatar>, anyhow::Error>(
            collected.into_iter().map(|(_, item)| item).collect(),
        )
    };
    inner.await.map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_10_presets_keep_exact_ids_and_legacy_modulo_10_fallback() {
        let all = presets();
        let ids: Vec<&str> = all.iter().map(|p| p.id).collect();
        assert_eq!(
            ids,
            [
                "home",
                "work",
                "docs",
                "reviewer",
                "tester",
                "tape-fox",
                "jelly",
                "raven",
                "ghost",
                "satellite-rabbit"
            ]
        );
        for sample in [
            "bot_alpha",
            "b_01797b9bba7349d9ac4f11342ab3b265",
            "my-pi",
            "work-assistant-9",
        ] {
            let expected_idx = sample.chars().map(|c| c as usize).sum::<usize>() % 10;
            assert_eq!(default_preset_for_bot_id(sample).id, all[expected_idx].id);
        }
    }

    #[test]
    fn catalog_parser_enforces_20_entry_contract_and_rejects_escape_or_invalid_rows() {
        let mut rows = Vec::new();
        for i in 0..20 {
            let id = format!("companion-{i}");
            rows.push(serde_json::json!({
                "id": id,
                "name": format!("Companion {i}"),
                "version": "1.0.0",
                "path": format!("companion-{i}/1.0.0.webp"),
                "mime": "image/webp",
                "bytes": 12000,
                "sha256": "a".repeat(64),
                "width": 512,
                "height": 512
            }));
        }
        let doc = serde_json::json!({
            "format": "muqun-bot-avatar-index",
            "schemaVersion": 1,
            "avatars": rows,
        });
        let parsed = parse_bot_avatar_catalog(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert_eq!(parsed.len(), 20);
        assert_eq!(parsed[19].id, "companion-19");

        for bad in [
            // Path escape / mismatch
            serde_json::json!({
                "format": "muqun-bot-avatar-index",
                "schemaVersion": 1,
                "avatars": [{
                    "id": "home", "name": "Night Cat", "version": "1.0.0",
                    "path": "../home/1.0.0.webp", "mime": "image/webp",
                    "bytes": 100, "sha256": "a".repeat(64), "width": 512, "height": 512
                }]
            }),
            // Non-square dimensions
            serde_json::json!({
                "format": "muqun-bot-avatar-index",
                "schemaVersion": 1,
                "avatars": [{
                    "id": "home", "name": "Night Cat", "version": "1.0.0",
                    "path": "home/1.0.0.webp", "mime": "image/webp",
                    "bytes": 100, "sha256": "a".repeat(64), "width": 512, "height": 256
                }]
            }),
            // Exceeds 2048px
            serde_json::json!({
                "format": "muqun-bot-avatar-index",
                "schemaVersion": 1,
                "avatars": [{
                    "id": "home", "name": "Night Cat", "version": "1.0.0",
                    "path": "home/1.0.0.webp", "mime": "image/webp",
                    "bytes": 100, "sha256": "a".repeat(64), "width": 2049, "height": 2049
                }]
            }),
            // Exceeds 1 MiB
            serde_json::json!({
                "format": "muqun-bot-avatar-index",
                "schemaVersion": 1,
                "avatars": [{
                    "id": "home", "name": "Night Cat", "version": "1.0.0",
                    "path": "home/1.0.0.webp", "mime": "image/webp",
                    "bytes": 1_048_577, "sha256": "a".repeat(64), "width": 512, "height": 512
                }]
            }),
        ] {
            assert!(
                parse_bot_avatar_catalog(&serde_json::to_vec(&bad).unwrap()).is_err(),
                "expected invalid catalog to fail: {bad}"
            );
        }
    }

    #[test]
    fn verify_and_normalize_checks_sha_container_and_dimensions_before_producing_png512() {
        let tape = preset_by_id("tape-fox").unwrap();
        let valid_entry = CatalogBotAvatar {
            id: "tape-fox".into(),
            name: "Tape Fox".into(),
            version: "1.0.0".into(),
            path: "tape-fox/1.0.0.webp".into(),
            mime: "image/webp".into(),
            bytes: tape.webp.len() as u64,
            sha256: tape.sha256.clone(),
            width: tape.width,
            height: tape.height,
        };
        let verified = verify_and_normalize_catalog_avatar(&valid_entry, &tape.webp).unwrap();
        assert_eq!(verified.normalized_width, 512);
        assert_eq!(verified.normalized_height, 512);
        assert_eq!(
            image::guess_format(&verified.normalized_png).unwrap(),
            image::ImageFormat::Png
        );
        assert_eq!(
            preset_by_original_sha256(&verified.normalized_sha256)
                .unwrap()
                .id,
            "tape-fox"
        );

        let mut wrong_sha = valid_entry.clone();
        wrong_sha.sha256 = "0".repeat(64);
        assert!(verify_and_normalize_catalog_avatar(&wrong_sha, &tape.webp).is_err());

        let mut wrong_dim = valid_entry.clone();
        wrong_dim.width = 512;
        wrong_dim.height = 512;
        assert!(verify_and_normalize_catalog_avatar(&wrong_dim, &tape.webp).is_err());

        let mut wrong_mime = valid_entry;
        wrong_mime.mime = "image/png".into();
        wrong_mime.path = "tape-fox/1.0.0.png".into();
        assert!(verify_and_normalize_catalog_avatar(&wrong_mime, &tape.webp).is_err());
    }
}
