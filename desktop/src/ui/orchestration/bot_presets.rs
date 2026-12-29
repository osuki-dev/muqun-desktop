//! Shared 10-character Named Bot avatar preset catalog (`BOT_AVATAR_PRESETS`).
//!
//! Preset IDs, order, asset bytes, and the deterministic `default_preset_for_bot_id`
//! fallback (`sum of Unicode code points % 10`) match the Mobile App's
//! `src/lib/bot-avatar-presets.ts` 1:1. Selecting a preset uploads its exact
//! WebP bytes to Gateway via `PUT /api/orchestrations/bots/{id}/avatar` so Bot
//! identity syncs across devices and remains independent of the active theme.

use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};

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

pub fn presets() -> &'static [BotAvatarPreset; 10] {
    static LOADED: OnceLock<[BotAvatarPreset; 10]> = OnceLock::new();
    LOADED.get_or_init(|| {
        std::array::from_fn(|idx| {
            let spec = &BOT_AVATAR_PRESET_SPECS[idx];
            let mut hasher = Sha256::new();
            hasher.update(spec.webp);
            let sha256: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let (width, height) = image::ImageReader::new(std::io::Cursor::new(spec.webp))
                .with_guessed_format()
                .ok()
                .and_then(|r| r.into_dimensions().ok())
                .unwrap_or((512, 512));
            BotAvatarPreset {
                id: spec.id,
                label: spec.label,
                webp: Arc::<[u8]>::from(spec.webp),
                sha256,
                width,
                height,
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
    presets().iter().find(|p| p.sha256 == sha256)
}

/// Deterministic default Bot avatar matching Mobile App's `defaultBotAvatar(id)`:
/// `Array.from(id).reduce((total, ch) => total + ch.codePointAt(0)!, 0) % 10`.
pub fn default_preset_for_bot_id(bot_id: &str) -> &'static BotAvatarPreset {
    let all = presets();
    let sum: usize = bot_id.chars().map(|c| c as usize).sum();
    &all[sum % all.len()]
}
