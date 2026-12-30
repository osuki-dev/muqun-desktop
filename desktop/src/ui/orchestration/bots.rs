//! Named Bots: profiles (a name, a role, a model, fallback models) stored in
//! a computer's gateway. The Desktop lists them per computer and edits this
//! computer's own; the gateway decides everything else.

use super::*;
use crate::hub::{CallMethod, OrchestrationError, OrchestrationRequest};

/// A Bot's model, as the gateway's `ReviewerSpec` carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaoBotSpec {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MaoAvatarCrop {
    pub x: f32,
    pub y: f32,
    pub size: f32,
}

impl Eq for MaoAvatarCrop {}

impl MaoAvatarCrop {
    pub fn centered(width: u32, height: u32) -> Self {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        let short = width.min(height).max(1) as f32;
        Self {
            x: ((w - short) * 0.5 / w).clamp(0.0, 1.0),
            y: ((h - short) * 0.5 / h).clamp(0.0, 1.0),
            size: 1.0,
        }
    }

    pub fn clamped(self, width: u32, height: u32) -> Self {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        let short = width.min(height).max(1) as f32;
        let size = if self.size.is_finite() && self.size > 0.0 {
            self.size.clamp(0.1, 1.0)
        } else {
            1.0
        };
        let side = (size * short).clamp(1.0, short);
        let max_x = ((w - side) / w).max(0.0);
        let max_y = ((h - side) / h).max(0.0);
        Self {
            x: if self.x.is_finite() {
                self.x.clamp(0.0, max_x)
            } else {
                0.0
            },
            y: if self.y.is_finite() {
                self.y.clamp(0.0, max_y)
            } else {
                0.0
            },
            size,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct MaoBotAvatar {
    pub sha256: String,
    pub original_sha256: String,
    pub mime: String,
    pub original_mime: String,
    pub original_width: u32,
    pub original_height: u32,
    pub crop: MaoAvatarCrop,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct PendingAvatar {
    pub preset_id: Option<String>,
    pub original_bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub crop: MaoAvatarCrop,
    pub preview_png: Arc<[u8]>,
    pub data_base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropAnchor {
    Top,
    Center,
    Bottom,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct MaoBot {
    pub id: String,
    pub name: String,
    pub role: String,
    pub spec: MaoBotSpec,
    pub fallback: Vec<MaoBotSpec>,
    #[serde(default)]
    pub default_shepherd: bool,
    pub rev: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub active_asid: Option<String>,
    #[serde(default)]
    pub active_agent: Option<String>,
    #[serde(default)]
    pub backing_asids: Vec<String>,
    #[serde(default)]
    pub persona_asids: Vec<String>,
    #[serde(default)]
    pub avatar: Option<MaoBotAvatar>,
}

/// What a run or a piece of work records about the Bot doing it.
#[allow(dead_code)] // read by the run views (wiring track)
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct MaoBotRef {
    pub id: String,
    pub name: String,
}

/// What is known of one computer's Bots.
#[derive(Debug, Default)]
pub enum Listing {
    #[default]
    Unknown,
    Reading,
    /// The read failed, or the gateway has no Bots: nothing is drawn until
    /// the next feed (re)connect reads again.
    Unavailable,
    Listed(Vec<MaoBot>),
}

#[derive(Debug)]
pub enum BotTicket {
    Read,
    Create,
    Update {
        id: String,
    },
    Delete {
        id: String,
    },
    Open {
        id: String,
        in_tile: bool,
    },
    AvatarRead {
        sha256: String,
    },
    AvatarOriginalRead {
        id: String,
        original_sha256: String,
    },
    AvatarWrite {
        id: String,
    },
    AvatarDelete {
        id: String,
    },
    StartSolo {
        pending_asid: String,
        token: u64,
        goal: String,
    },
    Dispatch {
        id: String,
        name: String,
        source_asid: Option<String>,
        open_when_ready: bool,
        batch_id: Option<u64>,
    },
}

/// Snapshot of a composer draft & attachments held until all `@Bot` dispatches
/// in one send turn succeed, so nothing is lost if a dispatch fails.
#[derive(Debug)]
pub struct PendingBotDispatchBatch {
    pub slot: crate::ui::Slot,
    pub computer: String,
    pub source_asid: Option<String>,
    pub clean_text: String,
    pub original_draft: TextEdit,
    pub staged: Vec<crate::ui::StagedFile>,
    pub pending_image_previews: HashMap<u64, std::path::PathBuf>,
    pub mention_file_tokens: Vec<String>,
    pub total: usize,
    pub remaining: usize,
    pub failed_bots: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    NameTaken,
    Stale,
    /// The Bot being edited was deleted on another device: saving creates
    /// it anew.
    Gone,
    Refused(String),
}

/// A Bot being created (`id: None`) or edited in Settings.
#[derive(Debug)]
pub struct Draft {
    pub id: Option<String>,
    pub base_rev: Option<u64>,
    pub name: TextEdit,
    pub role: TextEdit,
    pub spec: Option<MaoBotSpec>,
    pub fallback: Vec<MaoBotSpec>,
    pub default_shepherd: bool,
    pub existing_avatar: Option<MaoBotAvatar>,
    pub existing_crop_preview: Option<Arc<[u8]>>,
    pub pending_avatar: Option<PendingAvatar>,
    pub crop_dirty: bool,
    pub remove_avatar: bool,
    pub error: Option<DraftError>,
    pub saving: bool,
    /// The save request in flight: only its answer settles this draft.
    pub ticket: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Bots {
    /// Keyed by the normalized computer id.
    pub by_computer: HashMap<String, Listing>,
    /// Requests in flight, with the computer each went to.
    pub tickets: HashMap<u64, (String, BotTicket)>,
    /// Settings edits the shown computer's Bots.
    pub draft: Option<Draft>,
    /// Where a keystroke lands when the draft closed before it arrived.
    pub spare: TextEdit,
    /// When a saved Bot was taken from a write answer, by (computer, id), on
    /// the ticket clock: a read sent before that knows less than the list.
    pub applied: HashMap<(String, String), u64>,
    /// Bots deleted from here, by (computer, id): ids are never reused, so an
    /// older read never brings one back.
    pub deleted: HashSet<(String, String)>,
    /// Whether the sidebar `Bots` section is collapsed (`false` = expanded by default).
    pub sidebar_closed: bool,
    /// Monotonic id for `@Bot` composer send batches.
    pub next_batch_id: u64,
    /// In-flight `@Bot` composer send batches awaiting gateway acceptance.
    pub pending_batches: HashMap<u64, PendingBotDispatchBatch>,
    /// Decoded square avatar PNG bytes keyed by `avatar.sha256`.
    pub avatar_cache: HashMap<String, Arc<[u8]>>,
    /// Decoded original avatar bytes `(w, h, bytes)` keyed by `original_sha256`.
    pub avatar_originals: HashMap<String, (u32, u32, Arc<[u8]>)>,
    /// Avatar `sha256` keys that failed to load (fall back to name initial).
    pub avatar_failed: HashSet<String>,
    /// Verified entries from the shared remote 20-avatar companion catalog.
    pub catalog_avatars: Vec<super::bot_presets::LoadedCatalogAvatar>,
    pub catalog_loading: bool,
    pub catalog_failed: bool,
    pub catalog_loaded: bool,
}

pub(super) const MAX_NAME_CHARS: usize = 40;
pub(super) const MAX_ROLE_CHARS: usize = 2000;
pub(super) const MAX_FALLBACK: usize = 4;
const MAX_REFUSAL_CHARS: usize = 160;

/// Text from a gateway or a refusal, safe to draw on one line: control and
/// invisible formatting characters dropped, whitespace runs folded to one
/// space, at most `max` characters.
pub(super) fn clean_line(text: &str, max: usize) -> String {
    let words: Vec<String> = text
        .split(char::is_whitespace)
        .map(|w| {
            w.chars()
                .filter(|&c| !c.is_control() && !is_invisible(c))
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let line = words.join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Zero-width, direction and other formatting characters.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}')
}

/// The name as sent: no control characters, trimmed.
fn sent_name(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// The role as sent: line breaks as `\n`, no other control characters but
/// tabs, trimmed.
fn sent_role(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn send_call(
    s: &mut UiState,
    computer: &str,
    kind: BotTicket,
    method: CallMethod,
    path: String,
    body: Option<serde_json::Value>,
) -> u64 {
    let ticket = s.next_token;
    s.next_token += 1;
    s.orchestration
        .bots
        .tickets
        .insert(ticket, (computer.to_string(), kind));
    s.send(Command::Orchestration {
        computer: computer.to_string(),
        ticket,
        request: OrchestrationRequest::Call { method, path, body },
    });
    ticket
}

/// `computer`'s feed (re)connected or resynced: read its Bots, unless a read
/// is already on its way. A list already held stays shown meanwhile.
pub(super) fn on_feed(s: &mut UiState, computer: &str) {
    let key = crate::config::normalize_active_computer(computer);
    let reading = s
        .orchestration
        .bots
        .tickets
        .values()
        .any(|(c, kind)| *c == key && matches!(kind, BotTicket::Read));
    if reading {
        return;
    }
    let listing = s
        .orchestration
        .bots
        .by_computer
        .entry(key.clone())
        .or_default();
    if !matches!(listing, Listing::Listed(_)) {
        *listing = Listing::Reading;
    }
    send_call(
        s,
        &key,
        BotTicket::Read,
        CallMethod::Get,
        "bots".into(),
        None,
    );
}

/// The shown computer's Bots, read once when nothing is known of them yet
/// (at app start and on a switch). Fire-and-forget.
pub(crate) fn ensure_shown_read(s: &mut UiState) {
    let shown = shown_computer(s);
    if matches!(
        s.orchestration.bots.by_computer.get(&shown),
        None | Some(Listing::Unknown)
    ) {
        on_feed(s, &shown);
    }
}

/// Another computer is shown: an edit open on the one left is dropped, and
/// the shown one's Bots are read when nothing is known of them.
pub(super) fn on_computer_shown(s: &mut UiState) {
    close_draft(s);
    ensure_shown_read(s);
}

/// This computer's Bots, or none while they are not known.
pub(crate) fn listed<'a>(s: &'a UiState, computer: &str) -> &'a [MaoBot] {
    match s
        .orchestration
        .bots
        .by_computer
        .get(&crate::config::normalize_active_computer(computer))
    {
        Some(Listing::Listed(bots)) => bots,
        _ => &[],
    }
}

/// Whether `asid` on `computer` is an active or retired backing session of a
/// named Bot (and therefore belongs in the `Bots` list, not the ordinary tree).
pub(crate) fn is_bot_backing_session(s: &UiState, computer: &str, asid: &str) -> bool {
    if asid.is_empty() {
        return false;
    }
    listed(s, computer).iter().any(|bot| {
        bot.active_asid.as_deref() == Some(asid) || bot.backing_asids.iter().any(|b| b == asid)
    })
}

/// Look up the named Bot whose active, backing, or independent persona session
/// is `asid` on `computer`.
pub(crate) fn bot_for_asid<'a>(s: &'a UiState, computer: &str, asid: &str) -> Option<&'a MaoBot> {
    if asid.is_empty() {
        return None;
    }
    listed(s, computer)
        .iter()
        .find(|bot| bot.active_asid.as_deref() == Some(asid))
        .or_else(|| {
            listed(s, computer)
                .iter()
                .find(|bot| bot.backing_asids.iter().any(|b| b == asid))
        })
        .or_else(|| {
            listed(s, computer)
                .iter()
                .find(|bot| bot.persona_asids.iter().any(|p| p == asid))
        })
}

/// All named Bots visible for the current sidebar scope (`(computer, &MaoBot)`).
pub(crate) fn sidebar_bots(s: &UiState) -> Vec<(String, &MaoBot)> {
    let scope = s.sidebar_computer();
    let mut out: Vec<(String, &MaoBot)> = Vec::new();
    if scope == "all" {
        let mut computers: Vec<&String> = s
            .orchestration
            .bots
            .by_computer
            .keys()
            .filter(|cid| *cid != "all" && !s.forgotten_computers.contains(*cid))
            .collect();
        computers.sort_by(|a, b| {
            let a_local = *a == "local";
            let b_local = *b == "local";
            b_local.cmp(&a_local).then_with(|| a.cmp(b))
        });
        for cid in computers {
            if let Some(Listing::Listed(bots)) = s.orchestration.bots.by_computer.get(cid) {
                for bot in bots {
                    out.push((cid.clone(), bot));
                }
            }
        }
    } else {
        let norm = crate::config::normalize_active_computer(scope);
        for bot in listed(s, &norm) {
            out.push((norm.clone(), bot));
        }
    }
    out
}

/// Apply a live `orchestration.bots` WebSocket frame for `computer`.
pub(crate) fn on_frame(s: &mut UiState, computer: &str, change: &serde_json::Value) {
    let key = crate::config::normalize_active_computer(computer);
    match change.get("change").and_then(|v| v.as_str()) {
        Some("upsert") => {
            let Some(bot) = change.get("bot").and_then(parse_bot) else {
                return;
            };
            let bots = &mut s.orchestration.bots;
            if bots.deleted.contains(&(key.clone(), bot.id.clone())) {
                return;
            }
            let av_fetch = bot
                .avatar
                .as_ref()
                .map(|av| (bot.id.clone(), av.sha256.clone()));
            match bots.by_computer.entry(key.clone()).or_default() {
                Listing::Listed(list) => match list.iter_mut().find(|b| b.id == bot.id) {
                    Some(held) if held.rev <= bot.rev => *held = bot,
                    Some(_) => {}
                    None => list.push(bot),
                },
                slot => *slot = Listing::Listed(vec![bot]),
            }
            if let Some((bot_id, sha)) = av_fetch {
                ensure_avatar_loaded(s, &key, &bot_id, &sha);
            }
        }
        Some("deleted") => {
            let Some(id) = change.get("id").and_then(|v| v.as_str()) else {
                return;
            };
            let rev = change.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
            let bots = &mut s.orchestration.bots;
            if let Some(Listing::Listed(list)) = bots.by_computer.get_mut(&key) {
                let stale = list.iter().any(|b| b.id == id && b.rev >= rev && rev > 0);
                if !stale {
                    list.retain(|b| b.id != id);
                }
            }
            if key == shown_computer(s) {
                orphan_draft(s);
            }
        }
        _ => {}
    }
}

/// Open a named Bot's single resident session (creating or migrating it on the
/// gateway first when needed).
pub(crate) fn open_bot(
    s: &mut UiState,
    computer: &str,
    bot_id: &str,
    cwd: Option<&str>,
    in_tile: bool,
) {
    let key = crate::config::normalize_active_computer(computer);
    if let Some(bot) = listed(s, &key).iter().find(|b| b.id == bot_id).cloned() {
        let same_agent = bot
            .active_agent
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(&bot.spec.agent));
        if same_agent {
            if let Some(asid) = bot.active_asid.as_deref().filter(|id| !id.is_empty()) {
                if s.session_on_computer(&key, asid).is_some() {
                    if bot.default_shepherd && !s.cfg.ui.mao.session_overrides.contains_key(asid) {
                        s.orchestration.enabled_sessions.insert(asid.to_string());
                    }
                    let asid = asid.to_string();
                    if in_tile {
                        s.open_in_tile_on(&key, &asid);
                    } else {
                        s.open_session_on(&key, &asid);
                    }
                    return;
                }
            }
        }
    }
    if super::gateway_lacks_bot_sessions(s, &key) {
        let lang = s.cfg.general.language;
        s.notify(
            ToastLevel::Error,
            tr(lang, "Gateway update required"),
            Some(tr(
                lang,
                "Update this computer's Gateway to use @Bot resident sessions.",
            )),
        );
        return;
    }
    let mut body = serde_json::json!({ "auto_approve": false });
    if let Some(dir) = cwd.map(str::trim).filter(|d| !d.is_empty()) {
        body["cwd"] = serde_json::json!(dir);
    }
    send_call(
        s,
        &key,
        BotTicket::Open {
            id: bot_id.to_string(),
            in_tile,
        },
        CallMethod::Post,
        format!("bots/{bot_id}/open"),
        Some(body),
    );
}

pub(crate) fn begin_dispatch_batch(s: &mut UiState, batch: PendingBotDispatchBatch) -> u64 {
    let bots = &mut s.orchestration.bots;
    bots.next_batch_id = bots.next_batch_id.wrapping_add(1).max(1);
    let id = bots.next_batch_id;
    bots.pending_batches.insert(id, batch);
    id
}

fn finish_dispatch_batch_item(
    s: &mut UiState,
    batch_id: u64,
    bot_id: &str,
    bot_name: &str,
    succeeded: bool,
) {
    let finished = {
        let Some(entry) = s.orchestration.bots.pending_batches.get_mut(&batch_id) else {
            return;
        };
        if !succeeded {
            entry
                .failed_bots
                .push((bot_id.to_string(), bot_name.to_string()));
        }
        entry.remaining = entry.remaining.saturating_sub(1);
        entry.remaining == 0
    };
    if !finished {
        return;
    }
    let Some(batch) = s.orchestration.bots.pending_batches.remove(&batch_id) else {
        return;
    };
    if batch.failed_bots.is_empty() {
        match batch.slot {
            crate::ui::Slot::Start => {
                if s.start_draft.text.is_empty() && s.start_staged.is_empty() {
                    s.persist_draft(crate::ui::Slot::Start);
                }
            }
            crate::ui::Slot::Session => {
                if s.selected.as_deref() == batch.source_asid.as_deref()
                    && s.draft.text.is_empty()
                    && s.staged.is_empty()
                {
                    s.persist_draft(crate::ui::Slot::Session);
                } else if let Some(ref asid) = batch.source_asid {
                    let key = s.session_draft_key_on(&batch.computer, asid);
                    if s.cfg.general.drafts.get(&key) == Some(&batch.original_draft.text) {
                        s.edit(crate::config::ConfigEdit::Draft {
                            key,
                            text: String::new(),
                        });
                    }
                }
            }
        }
        return;
    }

    let restored = if batch.failed_bots.len() == batch.total {
        batch.original_draft
    } else {
        let mut draft = crate::ui::composer::fresh("");
        for (id, name) in &batch.failed_bots {
            draft.insert_pill(format!("bot:{id}"), &format!("@{name}"));
            draft.insert(" ");
        }
        let trimmed = batch.clean_text.trim();
        if !trimmed.is_empty() {
            draft.insert(trimmed);
        }
        draft
    };

    let merge_staged = |target: &mut Vec<crate::ui::StagedFile>,
                        incoming: Vec<crate::ui::StagedFile>| {
        for file in incoming {
            if !target.iter().any(|existing| existing.path == file.path) {
                target.push(file);
            }
        }
    };

    match batch.slot {
        crate::ui::Slot::Start => {
            if s.start_draft.text.trim().is_empty() {
                s.start_draft = restored;
            } else if !restored.text.trim().is_empty() {
                s.start_draft.insert("\n");
                s.start_draft.insert(&restored.text);
            }
            merge_staged(&mut s.start_staged, batch.staged);
            for (k, v) in batch.pending_image_previews {
                s.pending_image_previews.entry(k).or_insert(v);
            }
            for token in batch.mention_file_tokens {
                if !s.mention_file_tokens.contains(&token) {
                    s.mention_file_tokens.push(token);
                }
            }
            s.persist_draft(crate::ui::Slot::Start);
        }
        crate::ui::Slot::Session => {
            if s.selected.as_deref() == batch.source_asid.as_deref() {
                if s.draft.text.trim().is_empty() {
                    s.draft = restored;
                } else if !restored.text.trim().is_empty() {
                    s.draft.insert("\n");
                    s.draft.insert(&restored.text);
                }
                merge_staged(&mut s.staged, batch.staged);
                for (k, v) in batch.pending_image_previews {
                    s.pending_image_previews.entry(k).or_insert(v);
                }
                for token in batch.mention_file_tokens {
                    if !s.mention_file_tokens.contains(&token) {
                        s.mention_file_tokens.push(token);
                    }
                }
                s.persist_draft(crate::ui::Slot::Session);
            } else if let Some(ref asid) = batch.source_asid {
                if let Some(tile) = s
                    .tiles
                    .iter_mut()
                    .find(|tile| tile.asid.as_deref() == Some(asid.as_str()))
                {
                    if tile.slot.draft.text.trim().is_empty() {
                        tile.slot.draft = restored.clone();
                    } else if !restored.text.trim().is_empty() {
                        tile.slot.draft.insert("\n");
                        tile.slot.draft.insert(&restored.text);
                    }
                    merge_staged(&mut tile.slot.staged, batch.staged);
                }
                let key = s.session_draft_key_on(&batch.computer, asid);
                s.edit(crate::config::ConfigEdit::Draft {
                    key,
                    text: restored.text.clone(),
                });
            }
        }
    }
}

/// Dispatch a message/task to a named Bot's persistent home session on `computer`.
/// When `source_asid` is provided, UI focus stays in `source_asid` and the
/// gateway reports completion back into `source_asid`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_to_bot(
    s: &mut UiState,
    computer: &str,
    bot: &MaoBot,
    goal: String,
    source_asid: Option<String>,
    cwd: Option<String>,
    attachments: Vec<String>,
    computer_ids: Vec<String>,
    open_when_ready: bool,
    batch_id: Option<u64>,
) {
    let key = crate::config::normalize_active_computer(computer);
    let client_ref = format!("bot_{}_{}", s.next_token, uuid::Uuid::new_v4().simple());
    let mut body = serde_json::json!({
        "goal": goal,
        "attachments": attachments,
        "computer_ids": computer_ids,
        "client_ref": client_ref,
    });
    if let Some(ref src) = source_asid {
        body["source_asid"] = serde_json::json!(src);
    }
    if let Some(ref dir) = cwd.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        body["cwd"] = serde_json::json!(dir);
    }
    send_call(
        s,
        &key,
        BotTicket::Dispatch {
            id: bot.id.clone(),
            name: bot.name.clone(),
            source_asid,
            open_when_ready,
            batch_id,
        },
        CallMethod::Post,
        format!("bots/{}/dispatch", bot.id),
        Some(body),
    );
}

/// A Bot off the wire, kept only when its id can sit in a request path.
fn parse_bot(value: &serde_json::Value) -> Option<MaoBot> {
    let bot: MaoBot = serde_json::from_value(value.clone()).ok()?;
    let plain = !bot.id.is_empty()
        && bot.id != "."
        && bot.id != ".."
        && !bot.id.contains(['/', '?', '#', '\\'])
        && !bot.id.chars().any(char::is_control);
    plain.then_some(bot)
}

/// Take `bot`, from a write answer, into `computer`'s list unless a newer
/// one is held, and remember when.
fn upsert(s: &mut UiState, computer: &str, bot: MaoBot) {
    let stamp = s.next_token;
    let bots = &mut s.orchestration.bots;
    let Some(Listing::Listed(list)) = bots.by_computer.get_mut(computer) else {
        return;
    };
    let id = bot.id.clone();
    let av_sha = bot.avatar.as_ref().map(|av| av.sha256.clone());
    match list.iter_mut().find(|b| b.id == bot.id) {
        Some(held) if held.rev <= bot.rev => *held = bot,
        Some(_) => {}
        None => list.push(bot),
    }
    bots.applied
        .insert((computer.to_string(), id.clone()), stamp);
    if let Some(sha) = av_sha {
        ensure_avatar_loaded(s, computer, &id, &sha);
    }
}

/// A read answer merged into what is held: a Bot held at a newer `rev`
/// stays, one written here since the read went out stays, one deleted here
/// never comes back.
fn take_read(s: &mut UiState, computer: &str, ticket: u64, fresh: Vec<MaoBot>) {
    let bots = &mut s.orchestration.bots;
    let held = match bots.by_computer.remove(computer) {
        Some(Listing::Listed(held)) => held,
        _ => Vec::new(),
    };
    let key = |id: &str| (computer.to_string(), id.to_string());
    let mut list: Vec<MaoBot> = fresh
        .into_iter()
        .filter(|b| !bots.deleted.contains(&key(&b.id)))
        .map(|b| match held.iter().find(|h| h.id == b.id) {
            Some(h) if h.rev > b.rev => h.clone(),
            _ => b,
        })
        .collect();
    for h in held {
        let newer = bots.applied.get(&key(&h.id)).is_some_and(|&at| at > ticket);
        if newer && !list.iter().any(|b| b.id == h.id) {
            list.push(h);
        }
    }
    let to_fetch: Vec<(String, String)> = list
        .iter()
        .filter_map(|b| {
            b.avatar
                .as_ref()
                .map(|av| (b.id.clone(), av.sha256.clone()))
        })
        .collect();
    bots.by_computer
        .insert(computer.to_string(), Listing::Listed(list));
    for (bot_id, sha) in to_fetch {
        ensure_avatar_loaded(s, computer, &bot_id, &sha);
    }
    if computer == shown_computer(s) {
        orphan_draft(s);
    }
}

/// An edit of a Bot no longer listed (deleted on another device) stays open
/// as a new Bot, with the person's text.
fn orphan_draft(s: &mut UiState) {
    let gone = match s.orchestration.bots.draft.as_ref() {
        Some(Draft { id: Some(id), .. }) => !is_listed(s, &shown_computer(s), id),
        _ => false,
    };
    if let Some(draft) = s.orchestration.bots.draft.as_mut().filter(|_| gone) {
        draft.id = None;
        draft.base_rev = None;
        draft.saving = false;
        draft.ticket = None;
        draft.error = Some(DraftError::Gone);
    }
}

fn is_listed(s: &UiState, computer: &str, id: &str) -> bool {
    listed(s, computer).iter().any(|b| b.id == id)
}

/// A refusal as the person reads it: the reason cleaned and capped, never
/// an echo of the role; "Could not save" when the outcome is unknown.
fn refusal(s: &UiState, message: Option<&str>, uncertain: bool) -> DraftError {
    let generic = || tr(s.cfg.general.language, "Could not save");
    let role = s
        .orchestration
        .bots
        .draft
        .as_ref()
        .map(|d| clean_line(&d.role.text, usize::MAX))
        .unwrap_or_default();
    let reason = match message.map(|m| clean_line(m, MAX_REFUSAL_CHARS)) {
        _ if uncertain => generic(),
        Some(m) if !m.is_empty() && (role.chars().count() < 8 || !m.contains(&role)) => m,
        _ => generic(),
    };
    DraftError::Refused(reason)
}

/// What a `409` body means for a draft: the name is taken, the stored Bot
/// (a stale `base_rev`), or another refusal.
fn conflict(s: &UiState, body: &serde_json::Value) -> (DraftError, Option<MaoBot>) {
    let code = body.pointer("/error/code").and_then(|v| v.as_str());
    match code {
        Some("name_taken") => (DraftError::NameTaken, None),
        Some(code) => {
            let message = body
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or(code);
            (refusal(s, Some(message), false), None)
        }
        None => match parse_bot(body) {
            Some(stored) => (DraftError::Stale, Some(stored)),
            None => (refusal(s, None, false), None),
        },
    }
}

fn close_draft(s: &mut UiState) {
    s.orchestration.bots.draft = None;
    s.orchestration.bots.spare = TextEdit::default();
}

/// A create or update answer: the saved Bot closes the draft; a refusal
/// keeps it with the reason; a stale edit shows the stored Bot and keeps the
/// person's text on its revision. Only the draft that sent `ticket` is
/// touched.
fn on_saved(
    s: &mut UiState,
    computer: &str,
    ticket: u64,
    id: Option<&str>,
    allow_avatar_chain: bool,
    result: &Result<serde_json::Value, OrchestrationError>,
) {
    let (error, stored) = match result {
        Ok(answer) => match answer.get("conflict") {
            Some(body) => conflict(s, body),
            None => {
                let parsed = parse_bot(answer);
                let saved_id_and_rev = parsed.as_ref().map(|b| (b.id.clone(), b.rev));
                if let Some(bot) = parsed {
                    if id.is_none_or(|id| is_listed(s, computer, id)) {
                        upsert(s, computer, bot);
                    }
                }
                let mine = s.orchestration.bots.draft.as_ref().and_then(|d| d.ticket);
                if mine == Some(ticket) {
                    if allow_avatar_chain {
                        if let Some((saved_id, saved_rev)) = saved_id_and_rev {
                            if dispatch_draft_avatar_mutation(
                                s,
                                computer,
                                &saved_id,
                                Some(saved_rev),
                            ) {
                                return;
                            }
                        }
                    }
                    close_draft(s);
                }
                return;
            }
        },
        Err(err) => (refusal(s, Some(&err.message), err.uncertain), None),
    };
    let stored_rev = stored.as_ref().map(|b| b.rev);
    if let Some(stored) = stored {
        if id.is_some_and(|id| is_listed(s, computer, id)) {
            upsert(s, computer, stored);
        }
    }
    let draft = s.orchestration.bots.draft.as_mut();
    if let Some(draft) = draft.filter(|d| d.ticket == Some(ticket)) {
        draft.saving = false;
        draft.ticket = None;
        draft.error = Some(error);
        if stored_rev.is_some() {
            draft.base_rev = stored_rev;
        }
    }
}

fn on_deleted(
    s: &mut UiState,
    computer: &str,
    id: &str,
    result: &Result<serde_json::Value, OrchestrationError>,
) {
    if !is_listed(s, computer, id) {
        return;
    }
    let language = s.cfg.general.language;
    match result {
        Ok(answer) => match answer.get("conflict") {
            Some(body) => {
                if let (DraftError::Stale, Some(stored)) = conflict(s, body) {
                    upsert(s, computer, stored);
                }
                s.notify(
                    ToastLevel::Warning,
                    tr(language, "Changed on another device; showing the latest"),
                    None,
                );
            }
            None => {
                let bots = &mut s.orchestration.bots;
                if let Some(Listing::Listed(list)) = bots.by_computer.get_mut(computer) {
                    list.retain(|b| b.id != id);
                }
                bots.deleted.insert((computer.to_string(), id.to_string()));
                let editing = bots
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.id.as_deref() == Some(id));
                if editing {
                    close_draft(s);
                }
            }
        },
        Err(err) => {
            let reason = if err.uncertain {
                None
            } else {
                Some(clean_line(&err.message, MAX_REFUSAL_CHARS))
            };
            s.notify(ToastLevel::Error, tr(language, "Could not delete"), reason);
        }
    }
}

/// The answer to a request sent with `ticket`; false when it was not a Bot
/// request.
pub(super) fn on_answer(
    s: &mut UiState,
    ticket: u64,
    result: &Result<serde_json::Value, OrchestrationError>,
) -> bool {
    let Some((computer, kind)) = s.orchestration.bots.tickets.remove(&ticket) else {
        return false;
    };
    match kind {
        BotTicket::Read => {
            let bots = result.as_ref().ok().and_then(|answer| {
                answer
                    .get("bots")?
                    .as_array()
                    .map(|bots| bots.iter().filter_map(parse_bot).collect())
            });
            match bots {
                Some(bots) => take_read(s, &computer, ticket, bots),
                // A list already held outlives a failed re-read.
                None => {
                    let listing = s
                        .orchestration
                        .bots
                        .by_computer
                        .entry(computer)
                        .or_default();
                    if !matches!(listing, Listing::Listed(_)) {
                        *listing = Listing::Unavailable;
                    }
                }
            }
        }
        BotTicket::Create => on_saved(s, &computer, ticket, None, true, result),
        BotTicket::Update { id } => on_saved(s, &computer, ticket, Some(&id), true, result),
        BotTicket::Delete { id } => on_deleted(s, &computer, &id, result),
        BotTicket::AvatarWrite { id } | BotTicket::AvatarDelete { id } => {
            on_saved(s, &computer, ticket, Some(&id), false, result);
        }
        BotTicket::AvatarRead { sha256 } => {
            use base64::Engine as _;
            let decoded = result
                .as_ref()
                .ok()
                .and_then(|v| v.get("data_base64")?.as_str())
                .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                .filter(|bytes| image::guess_format(bytes).is_ok());
            match decoded {
                Some(bytes) => {
                    if s.orchestration.bots.avatar_cache.len() >= 128 {
                        s.orchestration.bots.avatar_cache.clear();
                    }
                    s.orchestration
                        .bots
                        .avatar_cache
                        .insert(sha256, Arc::from(bytes));
                }
                None => {
                    s.orchestration.bots.avatar_failed.insert(sha256);
                }
            }
        }
        BotTicket::AvatarOriginalRead {
            id,
            original_sha256,
        } => {
            use base64::Engine as _;
            let decoded = result
                .as_ref()
                .ok()
                .and_then(|v| v.get("data_base64")?.as_str())
                .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                .and_then(|bytes| {
                    let img = image::load_from_memory(&bytes).ok()?;
                    Some((img.width(), img.height(), Arc::<[u8]>::from(bytes)))
                });
            if let Some((w, h, bytes)) = decoded {
                if s.orchestration.bots.avatar_originals.len() >= 32 {
                    s.orchestration.bots.avatar_originals.clear();
                }
                s.orchestration
                    .bots
                    .avatar_originals
                    .insert(original_sha256.clone(), (w, h, bytes.clone()));
                if let Some(draft) = s.orchestration.bots.draft.as_mut() {
                    if draft.id.as_deref() == Some(id.as_str()) && draft.pending_avatar.is_none() {
                        if let Some(av) = draft.existing_avatar.as_ref() {
                            if av.original_sha256 == original_sha256 {
                                draft.existing_crop_preview =
                                    render_square_preview(&bytes, av.crop);
                            }
                        }
                    }
                }
            }
        }
        BotTicket::Open { id: _, in_tile } => match result {
            Ok(answer) => {
                let default_shepherd = answer
                    .get("bot")
                    .and_then(parse_bot)
                    .map(|bot| {
                        let ds = bot.default_shepherd;
                        upsert(s, &computer, bot);
                        ds
                    })
                    .unwrap_or(false);
                if let Some(session) = answer.get("session").and_then(|v| {
                    serde_json::from_value::<muqun_gateway::agents::AgentSessionInfo>(v.clone())
                        .ok()
                }) {
                    s.merge_sessions_on(&computer, vec![session]);
                }
                if let Some(asid) = answer
                    .get("asid")
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                {
                    if default_shepherd && !s.cfg.ui.mao.session_overrides.contains_key(asid) {
                        s.orchestration.enabled_sessions.insert(asid.to_string());
                    }
                    if in_tile {
                        s.open_in_tile_on(&computer, asid);
                    } else {
                        s.open_session_on(&computer, asid);
                    }
                }
            }
            Err(err) => {
                let reason = (!err.uncertain).then(|| clean_line(&err.message, MAX_REFUSAL_CHARS));
                s.notify(
                    ToastLevel::Error,
                    tr(s.cfg.general.language, "Could not open Bot"),
                    reason,
                );
            }
        },
        BotTicket::StartSolo {
            pending_asid,
            token,
            goal,
        } => match result {
            Ok(answer) => {
                if let Some(bot) = answer.get("bot").and_then(parse_bot) {
                    upsert(s, &computer, bot);
                }
                let dir = answer
                    .pointer("/session/directory")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                if let Some(session) = answer.get("session").and_then(|v| {
                    serde_json::from_value::<muqun_gateway::agents::AgentSessionInfo>(v.clone())
                        .ok()
                }) {
                    s.merge_sessions_on(&computer, vec![session]);
                }
                if let Some(real_asid) = answer
                    .get("asid")
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                {
                    let agent_id = answer
                        .get("agent_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&s.start_agent)
                        .to_string();
                    super::gateway::adopt_gateway_solo_session(
                        s,
                        &computer,
                        &pending_asid,
                        token,
                        real_asid,
                        &agent_id,
                        dir,
                        Some(&goal),
                    );
                }
            }
            Err(err) => {
                s.echo_submitted(token, false);
                if s.pending_start.as_ref().is_some_and(|(_, t)| *t == token) {
                    s.cleanup_pending_start();
                }
                let reason = (!err.uncertain).then(|| clean_line(&err.message, MAX_REFUSAL_CHARS));
                s.notify(
                    ToastLevel::Error,
                    tr(s.cfg.general.language, "Could not open Bot"),
                    reason,
                );
            }
        },
        BotTicket::Dispatch {
            id,
            name,
            source_asid,
            open_when_ready,
            batch_id,
        } => match result {
            Ok(answer) => {
                if let Some(bot) = answer.get("bot").and_then(parse_bot) {
                    upsert(s, &computer, bot);
                }
                if let Some(session) = answer.get("session").and_then(|v| {
                    serde_json::from_value::<muqun_gateway::agents::AgentSessionInfo>(v.clone())
                        .ok()
                }) {
                    s.merge_sessions_on(&computer, vec![session]);
                }
                let lang = s.cfg.general.language;
                let status = answer
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("started");
                if status == "queued" {
                    let pos = answer
                        .get("queued_position")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1);
                    s.status = tr(lang, "Queued for @{bot} (#{pos})")
                        .replace("{bot}", &name)
                        .replace("{pos}", &pos.to_string());
                } else {
                    s.status = tr(lang, "Assigned to @{bot}").replace("{bot}", &name);
                }
                if open_when_ready && source_asid.is_none() {
                    if let Some(asid) = answer
                        .get("asid")
                        .and_then(|v| v.as_str())
                        .filter(|id| !id.is_empty())
                    {
                        s.open_session_on(&computer, asid);
                    }
                }
                if let Some(batch_id) = batch_id {
                    finish_dispatch_batch_item(s, batch_id, &id, &name, true);
                }
            }
            Err(err) => {
                let reason = (!err.uncertain).then(|| clean_line(&err.message, MAX_REFUSAL_CHARS));
                s.notify(ToastLevel::Error, format!("@{name}"), reason);
                if let Some(batch_id) = batch_id {
                    finish_dispatch_batch_item(s, batch_id, &id, &name, false);
                }
            }
        },
    }
    true
}

fn open_draft(s: &mut UiState, draft: Draft) {
    s.orchestration.bots.draft = Some(draft);
    s.orchestration.bots.spare = TextEdit::default();
    ensure_avatar_catalog_loaded(s, false);
}

pub(super) fn ensure_avatar_catalog_loaded(s: &mut UiState, force: bool) {
    if s.orchestration.bots.catalog_loading {
        return;
    }
    if s.orchestration.bots.catalog_loaded && !force {
        return;
    }
    s.orchestration.bots.catalog_loading = true;
    s.orchestration.bots.catalog_failed = false;
    s.send(Command::LoadBotAvatarCatalog);
}

pub(crate) fn on_avatar_catalog_loaded(
    s: &mut UiState,
    result: Result<Vec<super::bot_presets::LoadedCatalogAvatar>, String>,
) {
    s.orchestration.bots.catalog_loading = false;
    match result {
        Ok(entries) => {
            s.orchestration.bots.catalog_avatars = entries;
            s.orchestration.bots.catalog_failed = false;
            s.orchestration.bots.catalog_loaded = true;
        }
        Err(err) => {
            tracing::debug!("bot avatar catalog load failed: {err}");
            s.orchestration.bots.catalog_failed = true;
        }
    }
}

/// Open the editor for a new Bot.
pub(super) fn begin_new(s: &mut UiState) {
    open_draft(
        s,
        Draft {
            id: None,
            base_rev: None,
            name: TextEdit::new(""),
            role: TextEdit::new(""),
            spec: None,
            fallback: Vec::new(),
            default_shepherd: false,
            existing_avatar: None,
            existing_crop_preview: None,
            pending_avatar: None,
            crop_dirty: false,
            remove_avatar: false,
            error: None,
            saving: false,
            ticket: None,
        },
    );
}

/// Open the editor on the shown computer's Bot `id`.
pub(super) fn begin_edit(s: &mut UiState, id: &str) {
    let shown = shown_computer(s);
    let Some(bot) = listed(s, &shown).iter().find(|b| b.id == id).cloned() else {
        return;
    };
    let existing_crop_preview = bot.avatar.as_ref().and_then(|av| {
        s.orchestration
            .bots
            .avatar_originals
            .get(&av.original_sha256)
            .and_then(|(_, _, bytes)| render_square_preview(bytes, av.crop))
    });
    let orig_fetch = bot
        .avatar
        .as_ref()
        .filter(|av| {
            !s.orchestration
                .bots
                .avatar_originals
                .contains_key(&av.original_sha256)
        })
        .map(|av| av.original_sha256.clone());
    let draft = Draft {
        id: Some(bot.id.clone()),
        base_rev: Some(bot.rev),
        name: TextEdit::new(&bot.name),
        role: TextEdit::new(&bot.role),
        spec: Some(bot.spec.clone()),
        fallback: bot.fallback.clone(),
        default_shepherd: bot.default_shepherd,
        existing_avatar: bot.avatar,
        existing_crop_preview,
        pending_avatar: None,
        crop_dirty: false,
        remove_avatar: false,
        error: None,
        saving: false,
        ticket: None,
    };
    open_draft(s, draft);
    if let Some(original_sha256) = orig_fetch {
        send_call(
            s,
            &shown,
            BotTicket::AvatarOriginalRead {
                id: id.to_string(),
                original_sha256,
            },
            CallMethod::Get,
            format!("bots/{id}/avatar/original"),
            None,
        );
    }
}

/// Whether the draft can be sent: a name and a model within the limits, and
/// nothing in flight.
pub(super) fn can_save(draft: &Draft) -> bool {
    let name = sent_name(&draft.name.text);
    !draft.saving
        && !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && sent_role(&draft.role.text).chars().count() <= MAX_ROLE_CHARS
        && draft.spec.is_some()
}

/// Send the draft: a new Bot, or the edit on the revision it was based on.
pub(super) fn save(s: &mut UiState) {
    let Some(draft) = s.orchestration.bots.draft.as_ref() else {
        return;
    };
    if !can_save(draft) {
        return;
    }
    let shown = shown_computer(s);
    // When editing an existing Bot and ONLY the avatar changed, send the avatar
    // mutation directly so `rev` advances cleanly in one round-trip.
    if let Some(id) = draft.id.clone() {
        let profile_unchanged =
            listed(s, &shown)
                .iter()
                .find(|b| b.id == id)
                .is_some_and(|stored| {
                    sent_name(&draft.name.text) == stored.name
                        && sent_role(&draft.role.text) == stored.role
                        && draft.spec.as_ref() == Some(&stored.spec)
                        && draft.fallback == stored.fallback
                        && draft.default_shepherd == stored.default_shepherd
                });
        let has_avatar_change = draft.pending_avatar.is_some()
            || (draft.remove_avatar && draft.existing_avatar.is_some())
            || (draft.crop_dirty && draft.existing_avatar.is_some());
        if profile_unchanged && has_avatar_change {
            let base_rev = draft.base_rev;
            let _ = dispatch_draft_avatar_mutation(s, &shown, &id, base_rev);
            return;
        }
    }
    let mut body = serde_json::json!({
        "name": sent_name(&draft.name.text),
        "role": sent_role(&draft.role.text),
        "spec": draft.spec,
        "fallback": draft.fallback,
    });
    if super::gateway::gateway_has_bot_modes(s, &shown) || draft.default_shepherd {
        body["default_shepherd"] = serde_json::json!(draft.default_shepherd);
    }
    let (kind, method, path) = match (draft.id.clone(), draft.base_rev) {
        (Some(id), base_rev) => {
            body["base_rev"] = serde_json::json!(base_rev);
            let path = format!("bots/{id}");
            (BotTicket::Update { id }, CallMethod::Put, path)
        }
        (None, _) => (BotTicket::Create, CallMethod::Post, "bots".to_string()),
    };
    let ticket = send_call(s, &shown, kind, method, path, Some(body));
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.saving = true;
        draft.ticket = Some(ticket);
        draft.error = None;
    }
}

fn dispatch_draft_avatar_mutation(
    s: &mut UiState,
    computer: &str,
    bot_id: &str,
    base_rev: Option<u64>,
) -> bool {
    let (action, ticket_kind, method, path, body) = {
        let Some(draft) = s.orchestration.bots.draft.as_ref() else {
            return false;
        };
        if let Some(pending) = draft.pending_avatar.as_ref() {
            let mut body = serde_json::json!({
                "data_base64": pending.data_base64,
                "crop": pending.crop,
            });
            if let Some(rev) = base_rev {
                body["base_rev"] = serde_json::json!(rev);
            }
            (
                true,
                BotTicket::AvatarWrite {
                    id: bot_id.to_string(),
                },
                CallMethod::Put,
                format!("bots/{bot_id}/avatar"),
                Some(body),
            )
        } else if draft.remove_avatar && draft.existing_avatar.is_some() {
            let mut body = serde_json::json!({});
            if let Some(rev) = base_rev {
                body["base_rev"] = serde_json::json!(rev);
            }
            (
                true,
                BotTicket::AvatarDelete {
                    id: bot_id.to_string(),
                },
                CallMethod::Post,
                format!("bots/{bot_id}/avatar/delete"),
                Some(body),
            )
        } else if draft.crop_dirty {
            let Some(av) = draft.existing_avatar.as_ref() else {
                return false;
            };
            let mut body = serde_json::json!({
                "crop": av.crop,
            });
            if let Some(rev) = base_rev {
                body["base_rev"] = serde_json::json!(rev);
            }
            (
                true,
                BotTicket::AvatarWrite {
                    id: bot_id.to_string(),
                },
                CallMethod::Put,
                format!("bots/{bot_id}/avatar/crop"),
                Some(body),
            )
        } else {
            return false;
        }
    };
    if !action {
        return false;
    }
    let ticket = send_call(s, computer, ticket_kind, method, path, body);
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.id = Some(bot_id.to_string());
        draft.base_rev = base_rev;
        draft.saving = true;
        draft.ticket = Some(ticket);
        draft.error = None;
    }
    true
}

fn ensure_avatar_loaded(s: &mut UiState, computer: &str, bot_id: &str, sha256: &str) {
    if sha256.is_empty()
        || s.orchestration.bots.avatar_cache.contains_key(sha256)
        || s.orchestration.bots.avatar_failed.contains(sha256)
    {
        return;
    }
    let in_flight = s.orchestration.bots.tickets.values().any(|(c, kind)| {
        *c == computer && matches!(kind, BotTicket::AvatarRead { sha256: s_sha } if s_sha == sha256)
    });
    if in_flight {
        return;
    }
    send_call(
        s,
        computer,
        BotTicket::AvatarRead {
            sha256: sha256.to_string(),
        },
        CallMethod::Get,
        format!("bots/{bot_id}/avatar/data"),
        None,
    );
}

fn render_square_preview(bytes: &[u8], crop: MaoAvatarCrop) -> Option<Arc<[u8]>> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }
    let short = w.min(h);
    let c = crop.clamped(w, h);
    let side = ((c.size * short as f32).round() as u32).clamp(1, short);
    let px_x = ((c.x * w as f32).round() as u32).min(w.saturating_sub(side));
    let px_y = ((c.y * h as f32).round() as u32).min(h.saturating_sub(side));
    let sub = img.crop_imm(px_x, px_y, side, side);
    let scaled = if side > 256 {
        sub.resize_exact(256, 256, image::imageops::FilterType::Lanczos3)
    } else {
        sub
    };
    let mut out = Vec::new();
    scaled
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(Arc::from(out))
}

/// Handle a local image file selected via `dialogs::choose_bot_avatar`.
pub(crate) fn on_avatar_file_picked(s: &mut UiState, path: std::path::PathBuf) {
    use base64::Engine as _;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;

    if s.orchestration.bots.draft.is_none() {
        return;
    }
    let lang = s.cfg.general.language;
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(err) => {
            s.notify(
                ToastLevel::Error,
                tr(lang, "Could not read image"),
                Some(clean_line(&err.to_string(), MAX_REFUSAL_CHARS)),
            );
            return;
        }
    };
    if meta.len() > MAX_BYTES {
        s.notify(
            ToastLevel::Warning,
            tr(lang, "Avatar image must be 4 MB or smaller"),
            None,
        );
        return;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        s.notify(ToastLevel::Error, tr(lang, "Could not read image"), None);
        return;
    };
    let valid_fmt = matches!(
        image::guess_format(&bytes),
        Ok(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)
    );
    let decoded = if valid_fmt {
        image::load_from_memory(&bytes).ok()
    } else {
        None
    };
    let Some(img) = decoded else {
        s.notify(
            ToastLevel::Warning,
            tr(lang, "Choose a static PNG, JPEG, or WebP image"),
            None,
        );
        return;
    };
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        s.notify(
            ToastLevel::Warning,
            tr(lang, "Image dimensions exceed 4096×4096"),
            None,
        );
        return;
    }
    let crop = MaoAvatarCrop::centered(w, h);
    let arc_orig: Arc<[u8]> = Arc::from(bytes.as_slice());
    let Some(preview_png) = render_square_preview(&arc_orig, crop) else {
        s.notify(ToastLevel::Error, tr(lang, "Could not read image"), None);
        return;
    };
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.pending_avatar = Some(PendingAvatar {
            preset_id: None,
            original_bytes: arc_orig,
            width: w,
            height: h,
            crop,
            preview_png,
            data_base64,
        });
        draft.remove_avatar = false;
        draft.error = None;
    }
}

/// Select one of the shared companion presets (bundled 10 or verified remote 20)
/// for the current Bot draft. Uploads normalized `<= 512×512` PNG bytes on Save
/// so Bot identity syncs across Desktop and Mobile App independently of theme.
pub(super) fn pick_preset_avatar(s: &mut UiState, preset_id: &str) {
    use base64::Engine as _;
    let normalized = if let Some(remote) = s
        .orchestration
        .bots
        .catalog_avatars
        .iter()
        .find(|item| item.entry.id == preset_id)
    {
        Some((
            remote.normalized_png.clone(),
            remote.normalized_width,
            remote.normalized_height,
        ))
    } else {
        super::bot_presets::preset_by_id(preset_id).map(|p| {
            (
                p.normalized_png.clone(),
                p.normalized_width,
                p.normalized_height,
            )
        })
    };
    let Some((png_bytes, width, height)) = normalized else {
        return;
    };
    let crop = MaoAvatarCrop::centered(width, height);
    let preview_png = render_square_preview(&png_bytes, crop).unwrap_or_else(|| png_bytes.clone());
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes[..]);
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.pending_avatar = Some(PendingAvatar {
            preset_id: Some(preset_id.to_string()),
            original_bytes: png_bytes,
            width,
            height,
            crop,
            preview_png,
            data_base64,
        });
        draft.remove_avatar = false;
        draft.error = None;
    }
}

pub(super) fn active_draft_preset_id<'a>(s: &'a UiState, draft: &'a Draft) -> Option<&'a str> {
    if let Some(pending) = draft.pending_avatar.as_ref() {
        return pending.preset_id.as_deref();
    }
    if !draft.remove_avatar {
        if let Some(existing) = draft.existing_avatar.as_ref() {
            let sha = existing.original_sha256.as_str();
            if !sha.is_empty() {
                if let Some(remote) = s
                    .orchestration
                    .bots
                    .catalog_avatars
                    .iter()
                    .find(|item| item.entry.sha256 == sha || item.normalized_sha256 == sha)
                {
                    return Some(remote.entry.id.as_str());
                }
                if let Some(bundled) = super::bot_presets::preset_by_original_sha256(sha) {
                    return Some(bundled.id);
                }
            }
            return None;
        }
    }
    draft
        .id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(|id| super::bot_presets::default_preset_for_bot_id(id).id)
}

pub(super) fn avatar_choice_circle(
    s: &UiState,
    k: &Kit,
    bytes: &Arc<[u8]>,
    fallback_label: &str,
    size: f32,
    selected: bool,
) -> El {
    let border_w = if selected { 2.0 } else { 1.0 };
    let border_c = if selected {
        k.c.bg_accent
    } else {
        k.c.border_weak
    };
    if let Some(images) = s.images.as_ref() {
        let img = crate::ui::art::image(images, bytes);
        if img.size().is_some() {
            return el()
                .size(size, size)
                .radius(size * 0.5)
                .clip_rounded(size * 0.5)
                .border(border_w, border_c)
                .pixels_fit(img.pixels(), rune::SurfaceFit::Fill);
        }
    }
    circular_image_or_initial(s, k, None, fallback_label, size)
}

pub(super) fn set_draft_crop_anchor(s: &mut UiState, anchor: CropAnchor) {
    let orig_lookup = s
        .orchestration
        .bots
        .draft
        .as_ref()
        .and_then(|d| d.existing_avatar.as_ref())
        .and_then(|av| {
            s.orchestration
                .bots
                .avatar_originals
                .get(&av.original_sha256)
                .cloned()
        });
    let Some(draft) = s.orchestration.bots.draft.as_mut() else {
        return;
    };
    let apply_anchor = |crop: MaoAvatarCrop, w: u32, h: u32| -> MaoAvatarCrop {
        let wf = w.max(1) as f32;
        let hf = h.max(1) as f32;
        let short = w.min(h).max(1) as f32;
        let side = (crop.size.clamp(0.1, 1.0) * short).clamp(1.0, short);
        let max_x = ((wf - side) / wf).max(0.0);
        let max_y = ((hf - side) / hf).max(0.0);
        let factor = match anchor {
            CropAnchor::Top => 0.0,
            CropAnchor::Center => 0.5,
            CropAnchor::Bottom => 1.0,
        };
        MaoAvatarCrop {
            x: max_x * factor,
            y: max_y * factor,
            size: crop.size.clamp(0.1, 1.0),
        }
        .clamped(w, h)
    };
    if let Some(pending) = draft.pending_avatar.as_mut() {
        let next = apply_anchor(pending.crop, pending.width, pending.height);
        if let Some(preview) = render_square_preview(&pending.original_bytes, next) {
            pending.crop = next;
            pending.preview_png = preview;
        }
    } else if !draft.remove_avatar {
        if let Some(av) = draft.existing_avatar.as_mut() {
            let next = apply_anchor(av.crop, av.original_width, av.original_height);
            av.crop = next;
            draft.crop_dirty = true;
            if let Some((_, _, bytes)) = orig_lookup {
                draft.existing_crop_preview = render_square_preview(&bytes, next);
            }
        }
    }
}

pub(super) fn zoom_draft_crop(s: &mut UiState, delta_size: f32) {
    let orig_lookup = s
        .orchestration
        .bots
        .draft
        .as_ref()
        .and_then(|d| d.existing_avatar.as_ref())
        .and_then(|av| {
            s.orchestration
                .bots
                .avatar_originals
                .get(&av.original_sha256)
                .cloned()
        });
    let Some(draft) = s.orchestration.bots.draft.as_mut() else {
        return;
    };
    let apply_zoom = |crop: MaoAvatarCrop, w: u32, h: u32| -> MaoAvatarCrop {
        let wf = w.max(1) as f32;
        let hf = h.max(1) as f32;
        let short = w.min(h).max(1) as f32;
        let old_side = (crop.size.clamp(0.15, 1.0) * short).clamp(1.0, short);
        let cx = crop.x * wf + old_side * 0.5;
        let cy = crop.y * hf + old_side * 0.5;
        let new_size = (crop.size + delta_size).clamp(0.25, 1.0);
        let new_side = (new_size * short).clamp(1.0, short);
        MaoAvatarCrop {
            x: (cx - new_side * 0.5) / wf,
            y: (cy - new_side * 0.5) / hf,
            size: new_size,
        }
        .clamped(w, h)
    };
    if let Some(pending) = draft.pending_avatar.as_mut() {
        let next = apply_zoom(pending.crop, pending.width, pending.height);
        if let Some(preview) = render_square_preview(&pending.original_bytes, next) {
            pending.crop = next;
            pending.preview_png = preview;
        }
    } else if !draft.remove_avatar {
        if let Some(av) = draft.existing_avatar.as_mut() {
            let next = apply_zoom(av.crop, av.original_width, av.original_height);
            av.crop = next;
            draft.crop_dirty = true;
            if let Some((_, _, bytes)) = orig_lookup {
                draft.existing_crop_preview = render_square_preview(&bytes, next);
            }
        }
    }
}

pub(super) fn remove_draft_avatar(s: &mut UiState) {
    if let Some(draft) = s.orchestration.bots.draft.as_mut() {
        draft.pending_avatar = None;
        draft.existing_crop_preview = None;
        draft.crop_dirty = false;
        draft.remove_avatar = draft.existing_avatar.is_some();
    }
}

/// Deterministic Bot name initial fallback (uppercase ASCII or first grapheme).
pub(crate) fn bot_name_initial(name: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let trimmed = name.trim();
    let Some(first) = trimmed.graphemes(true).find(|g| !g.trim().is_empty()) else {
        return "?".to_string();
    };
    if first.chars().all(|c| c.is_ascii_alphabetic()) {
        first.to_ascii_uppercase()
    } else {
        first.to_string()
    }
}

fn circular_image_or_initial(
    s: &UiState,
    k: &Kit,
    bytes: Option<&Arc<[u8]>>,
    name: &str,
    size: f32,
) -> El {
    if let (Some(images), Some(bytes)) = (s.images.as_ref(), bytes) {
        let img = crate::ui::art::image(images, bytes);
        if img.size().is_some() {
            return el()
                .size(size, size)
                .radius(size * 0.5)
                .clip_rounded(size * 0.5)
                .border(1.0, k.c.border_weak)
                .pixels_fit(img.pixels(), rune::SurfaceFit::Fill);
        }
    }
    let font = if size >= 36.0 {
        k.ty.ui_medium
    } else if size >= 22.0 {
        k.ty.small_medium
    } else {
        k.ty.caption()
    };
    el().size(size, size)
        .radius(size * 0.5)
        .fill(k.c.bg_accent.alpha(0.16))
        .border(1.0, k.c.bg_accent.alpha(0.32))
        .center()
        .child(
            text(bot_name_initial(name))
                .font(font)
                .color(k.c.text_accent)
                .single_line(),
        )
}

/// Render a Named Bot's circular avatar (`size × size`): custom uploaded
/// avatar when cached, else the shared deterministic companion preset
/// (`defaultBotAvatar(bot.id)`), falling back to the Bot's name initial when
/// headless or empty.
pub(crate) fn bot_avatar_circle(s: &UiState, k: &Kit, bot: &MaoBot, size: f32) -> El {
    let cached = bot
        .avatar
        .as_ref()
        .and_then(|av| s.orchestration.bots.avatar_cache.get(&av.sha256))
        .or_else(|| {
            (!bot.id.is_empty())
                .then(|| &super::bot_presets::default_preset_for_bot_id(&bot.id).webp)
        });
    circular_image_or_initial(s, k, cached, &bot.name, size)
}

/// Render the live circular avatar preview inside the Bot editor.
pub(super) fn draft_avatar_preview(s: &UiState, k: &Kit, draft: &Draft, size: f32) -> El {
    let bytes = if let Some(pending) = draft.pending_avatar.as_ref() {
        Some(&pending.preview_png)
    } else if !draft.remove_avatar {
        draft
            .existing_crop_preview
            .as_ref()
            .or_else(|| {
                draft
                    .existing_avatar
                    .as_ref()
                    .and_then(|av| s.orchestration.bots.avatar_cache.get(&av.sha256))
            })
            .or_else(|| {
                draft
                    .id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .map(|id| &super::bot_presets::default_preset_for_bot_id(id).webp)
            })
    } else {
        draft
            .id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| &super::bot_presets::default_preset_for_bot_id(id).webp)
    };
    let label = if draft.name.text.trim().is_empty() {
        "B"
    } else {
        draft.name.text.as_str()
    };
    circular_image_or_initial(s, k, bytes, label, size)
}

/// Start a new independent project Solo session led by Named Bot `bot_id` via
/// `POST /api/orchestrations/bots/{id}/start` (`resident: false, orchestrate: false`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_solo_project_bot_session(
    s: &mut UiState,
    computer: &str,
    bot_id: &str,
    pending_asid: &str,
    token: u64,
    goal: &str,
    cwd: &str,
    model: Option<&ModelRef>,
    mode: Option<&str>,
    attachments: &[String],
    computer_ids: &[String],
) -> bool {
    let key = crate::config::normalize_active_computer(computer);
    if !super::gateway::gateway_has_bot_modes(s, &key)
        || (goal.trim().is_empty() && attachments.is_empty())
    {
        return false;
    }
    let mut body = serde_json::json!({
        "goal": goal,
        "cwd": cwd,
        "resident": false,
        "orchestrate": false,
        "attachments": attachments,
        "computer_ids": computer_ids,
    });
    if let Some(m) = model {
        body["model"] = serde_json::json!(super::gateway::format_gateway_model_id(m));
        if let Some(v) = m.variant.as_deref().filter(|v| !v.is_empty()) {
            body["variant"] = serde_json::json!(v);
        }
    }
    if let Some(mode) = mode.filter(|m| !m.is_empty()) {
        body["mode"] = serde_json::json!(mode);
    }
    send_call(
        s,
        &key,
        BotTicket::StartSolo {
            pending_asid: pending_asid.to_string(),
            token,
            goal: goal.to_string(),
        },
        CallMethod::Post,
        format!("bots/{bot_id}/start"),
        Some(body),
    );
    true
}

/// Delete the shown computer's Bot `id`, on the revision shown.
pub(super) fn delete(s: &mut UiState, id: &str) {
    let shown = shown_computer(s);
    let Some(rev) = listed(s, &shown).iter().find(|b| b.id == id).map(|b| b.rev) else {
        return;
    };
    let deleting = s
        .orchestration
        .bots
        .tickets
        .values()
        .any(|(_, kind)| matches!(kind, BotTicket::Delete { id: d } if d == id));
    if deleting {
        return;
    }
    send_call(
        s,
        &shown,
        BotTicket::Delete { id: id.to_string() },
        CallMethod::Post,
        format!("bots/{id}/delete"),
        Some(serde_json::json!({ "base_rev": rev })),
    );
}

/// Close the editor without saving.
pub(super) fn cancel(s: &mut UiState) {
    close_draft(s);
    if matches!(&s.menu, Some(OpenMenu::Setting(key)) if key.starts_with("bot-")) {
        s.menu = None;
    }
}

/// A Bot's model as a pool entry, for the model picker and its labels.
pub(crate) fn spec_role(spec: &MaoBotSpec) -> Option<MaoRoleConfig> {
    let value = serde_json::to_value(spec).ok()?;
    parse_role_slice_json(std::slice::from_ref(&value)).pop()
}

/// A pool entry (what the model picker gives) as a Bot's model.
pub(super) fn role_spec(role: &MaoRoleConfig) -> Option<MaoBotSpec> {
    let value = build_role_slice_json(std::slice::from_ref(role)).pop()?;
    serde_json::from_value(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands::CommandReceiver;
    use serde_json::json;

    type Sent = (String, u64, OrchestrationRequest);

    fn state() -> (UiState, CommandReceiver) {
        let (tx, rx) = crate::model::commands::channel();
        (UiState::new(tx), rx)
    }

    fn show_computer(s: &mut UiState, computer: &str) {
        s.cfg.current_computer = computer.into();
    }

    fn sent(rx: &mut CommandReceiver) -> Vec<Sent> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                computer,
                ticket,
                request,
            } = cmd
            {
                out.push((computer, ticket, request));
            }
        }
        out
    }

    fn answer(s: &mut UiState, ticket: u64, result: Result<serde_json::Value, OrchestrationError>) {
        assert!(on_answer(s, ticket, &result));
    }

    fn spec(agent: &str, model: &str) -> MaoBotSpec {
        MaoBotSpec {
            agent: agent.into(),
            model: Some(model.into()),
            ..Default::default()
        }
    }

    fn type_into(s: &mut UiState, name: &str, role: &str) {
        let draft = s.orchestration.bots.draft.as_mut().unwrap();
        draft.name = TextEdit::new(name);
        draft.role = TextEdit::new(role);
    }

    /// Read this computer's list and answer it with `bots`.
    fn list_local(s: &mut UiState, rx: &mut CommandReceiver, bots: serde_json::Value) {
        on_feed(s, "local");
        let [(_, ticket, _)]: [Sent; 1] = sent(rx).try_into().unwrap();
        answer(s, ticket, Ok(json!({ "bots": bots })));
    }

    fn ada(rev: u64, role: &str) -> serde_json::Value {
        json!({"id":"b_1","name":"Ada","role":role,"spec":{"agent":"claude","model":"opus"},
               "fallback":[],"rev":rev,"updated_ms":rev})
    }

    #[test]
    fn saving_a_new_bot_goes_to_the_shown_computers_gateway_and_lists_the_answer() {
        let (mut s, mut rx) = state();
        show_computer(&mut s, "studio");
        on_feed(&mut s, "studio");
        let [(_, ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(&mut s, ticket, Ok(json!({ "bots": [] })));
        begin_new(&mut s);
        type_into(&mut s, "Ada", "Reviews Rust.");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        let [(
            computer,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Post,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one create")
        };
        assert_eq!((computer.as_str(), path.as_str()), ("studio", "bots"));
        assert_eq!(
            body.unwrap(),
            json!({"name":"Ada","role":"Reviews Rust.","spec":{"agent":"claude","model":"opus"},"fallback":[]})
        );
        answer(&mut s, ticket, Ok(ada(1, "Reviews Rust.")));
        assert_eq!(
            listed(&s, "studio")
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            ["Ada"]
        );
        assert!(listed(&s, "local").is_empty());
        assert!(s.orchestration.bots.draft.is_none());
    }

    #[test]
    fn a_name_taken_answer_keeps_the_draft_with_the_error() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_new(&mut s);
        type_into(&mut s, "ADA", "Writes docs.");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("codex", "gpt"));
        save(&mut s);
        let [(_, ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(
            &mut s,
            ticket,
            Ok(
                json!({"conflict":{"error":{"code":"name_taken","message":"taken"},"bot":ada(1, "")}}),
            ),
        );
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.name.text.as_str(), d.error.clone(), d.saving),
            ("ADA", Some(DraftError::NameTaken), false)
        );
        assert_eq!(listed(&s, "local").len(), 1);
    }

    #[test]
    fn a_stale_edit_shows_the_stored_bot_and_keeps_the_draft() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "Reviews Rust.")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Reviews Go.");
        save(&mut s);
        let [(
            _,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one update")
        };
        assert_eq!(path, "bots/b_1");
        assert_eq!(body.unwrap()["base_rev"], json!(1));
        answer(
            &mut s,
            ticket,
            Ok(json!({ "conflict": ada(2, "Reviews C.") })),
        );
        assert_eq!(listed(&s, "local")[0].role, "Reviews C.");
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.role.text.as_str(), d.base_rev, d.error.clone()),
            ("Reviews Go.", Some(2), Some(DraftError::Stale))
        );
        save(&mut s);
        let [(
            _,
            _,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one more update")
        };
        assert_eq!(path, "bots/b_1");
        assert_eq!(body.unwrap()["base_rev"], json!(2));
    }

    #[test]
    fn a_gateway_without_bots_shows_none_and_a_reconnect_reads_again() {
        let (mut s, mut rx) = state();
        on_feed(&mut s, "local");
        on_feed(&mut s, "local");
        let [(
            _,
            ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Get,
                path,
                ..
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected one read")
        };
        assert_eq!(path, "bots");
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: "Orchestration not found".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert!(matches!(
            s.orchestration.bots.by_computer["local"],
            Listing::Unavailable
        ));
        assert!(listed(&s, "local").is_empty());
        on_feed(&mut s, "local");
        assert!(matches!(
            sent(&mut rx).as_slice(),
            [(
                _,
                _,
                OrchestrationRequest::Call {
                    method: CallMethod::Get,
                    ..
                }
            )]
        ));
    }

    fn ids(s: &UiState, computer: &str) -> Vec<String> {
        listed(s, computer).iter().map(|b| b.id.clone()).collect()
    }

    fn bot(id: &str, name: &str, rev: u64) -> serde_json::Value {
        json!({"id":id,"name":name,"role":"","spec":{"agent":"claude"},"fallback":[],"rev":rev})
    }

    fn one_call(rx: &mut CommandReceiver) -> (u64, CallMethod, String, Option<serde_json::Value>) {
        let [(_, ticket, OrchestrationRequest::Call { method, path, body })]: [Sent; 1] =
            sent(rx).try_into().unwrap()
        else {
            panic!("expected one call")
        };
        (ticket, method, path, body)
    }

    #[test]
    fn deleting_sends_the_shown_rev_once_and_removes_the_bot() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(3, "")]));
        delete(&mut s, "b_1");
        delete(&mut s, "b_1");
        let (ticket, method, path, body) = one_call(&mut rx);
        assert_eq!(
            (method, path.as_str()),
            (CallMethod::Post, "bots/b_1/delete")
        );
        assert_eq!(body.unwrap(), json!({"base_rev": 3}));
        answer(&mut s, ticket, Ok(json!({"deleted": "b_1", "rev": 4})));
        assert!(listed(&s, "local").is_empty());
    }

    #[test]
    fn an_answer_after_switching_computers_lands_where_it_was_sent() {
        let (mut s, mut rx) = state();
        show_computer(&mut s, "studio");
        on_feed(&mut s, "studio");
        let (ticket, ..) = one_call(&mut rx);
        show_computer(&mut s, "local");
        answer(&mut s, ticket, Ok(json!({ "bots": [ada(1, "")] })));
        assert_eq!(ids(&s, "studio"), ["b_1"]);
        assert!(listed(&s, "local").is_empty());
    }

    #[test]
    fn a_listed_bot_with_a_path_like_id_offers_nothing_to_act_on() {
        let (mut s, mut rx) = state();
        list_local(
            &mut s,
            &mut rx,
            json!([bot("../x", "Evil", 1), bot("a/b", "Odd", 1), ada(1, "")]),
        );
        assert_eq!(ids(&s, "local"), ["b_1"]);
        delete(&mut s, "../x");
        begin_edit(&mut s, "a/b");
        assert!(sent(&mut rx).is_empty());
        assert!(s.orchestration.bots.draft.is_none());
    }

    #[test]
    fn a_failed_re_read_keeps_the_list_and_the_open_draft() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Mine");
        on_feed(&mut s, "local");
        let (ticket, ..) = one_call(&mut rx);
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: "Computer is still switching; wait for it to connect".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert_eq!(ids(&s, "local"), ["b_1"]);
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.id.as_deref(), d.role.text.as_str()),
            (Some("b_1"), "Mine")
        );
    }

    #[test]
    fn an_older_read_neither_undoes_a_save_nor_restores_a_delete() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, ""), bot("b_2", "Bob", 1)]));
        on_feed(&mut s, "local");
        let (read, ..) = one_call(&mut rx);
        delete(&mut s, "b_2");
        let (deleting, ..) = one_call(&mut rx);
        answer(&mut s, deleting, Ok(json!({"deleted": "b_2", "rev": 2})));
        begin_new(&mut s);
        type_into(&mut s, "Cy", "");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        let (creating, ..) = one_call(&mut rx);
        answer(&mut s, creating, Ok(bot("b_3", "Cy", 3)));
        answer(
            &mut s,
            read,
            Ok(json!({ "bots": [ada(1, ""), bot("b_2", "Bob", 1)] })),
        );
        assert_eq!(ids(&s, "local"), ["b_1", "b_3"]);
    }

    #[test]
    fn an_edit_of_a_bot_deleted_elsewhere_stays_open_as_a_new_bot() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "")]));
        begin_edit(&mut s, "b_1");
        s.orchestration.bots.draft.as_mut().unwrap().role = TextEdit::new("Mine");
        on_feed(&mut s, "local");
        let (read, ..) = one_call(&mut rx);
        answer(&mut s, read, Ok(json!({ "bots": [] })));
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert_eq!(
            (d.id.as_deref(), d.role.text.as_str(), d.error.clone()),
            (None, "Mine", Some(DraftError::Gone))
        );
        save(&mut s);
        let (_, method, path, _) = one_call(&mut rx);
        assert_eq!((method, path.as_str()), (CallMethod::Post, "bots"));
    }

    #[test]
    fn a_draft_goes_out_cleaned_and_an_overlong_name_stays_home() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([]));
        begin_new(&mut s);
        type_into(&mut s, &"A".repeat(41), "x");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        save(&mut s);
        assert!(sent(&mut rx).is_empty());
        type_into(&mut s, " Ada\u{7} ", "One.\r\nTwo.\u{1b}\tEnd");
        save(&mut s);
        let (ticket, _, _, body) = one_call(&mut rx);
        let body = body.unwrap();
        assert_eq!(
            (body["name"].as_str(), body["role"].as_str()),
            (Some("Ada"), Some("One.\nTwo.\tEnd"))
        );
        let role = "One.\nTwo.\tEnd";
        answer(
            &mut s,
            ticket,
            Err(OrchestrationError {
                message: format!("invalid_role: {role}"),
                uncertain: false,
                unsupported: false,
            }),
        );
        let d = s.orchestration.bots.draft.as_ref().unwrap();
        assert!(matches!(&d.error, Some(DraftError::Refused(reason)) if !reason.contains("Two.")));
        assert!(!d.saving);
    }

    #[test]
    fn dispatching_to_multiple_bots_in_a_session_keeps_focus_and_tracks_backing_asids() {
        let (mut s, mut rx) = state();
        list_local(
            &mut s,
            &mut rx,
            json!([
                {"id":"b_ada","name":"Ada","role":"Reviews Rust.","spec":{"agent":"pi"},"fallback":[],"rev":1,"updated_ms":1},
                {"id":"b_rex","name":"Rex","role":"Checks docs.","spec":{"agent":"codex"},"fallback":[],"rev":1,"updated_ms":1}
            ]),
        );
        s.selected = Some("caller-session".into());
        let bots: Vec<MaoBot> = listed(&s, "local").to_vec();
        assert_eq!(bots.len(), 2);

        for bot in &bots {
            dispatch_to_bot(
                &mut s,
                "local",
                bot,
                "check changes".into(),
                Some("caller-session".into()),
                Some("/work/repo".into()),
                Vec::new(),
                Vec::new(),
                false,
                None,
            );
        }
        let calls = sent(&mut rx);
        assert_eq!(calls.len(), 2);
        let (_, t1, OrchestrationRequest::Call { path: p1, .. }) = &calls[0] else {
            panic!()
        };
        let (_, t2, OrchestrationRequest::Call { path: p2, .. }) = &calls[1] else {
            panic!()
        };
        assert_eq!(p1, "bots/b_ada/dispatch");
        assert_eq!(p2, "bots/b_rex/dispatch");

        answer(
            &mut s,
            *t1,
            Ok(json!({
                "status": "started",
                "task_id": "t_1",
                "asid": "ses_ada_v2",
                "agent_id": "codex",
                "bot": {
                    "id": "b_ada",
                    "name": "Ada",
                    "role": "Reviews Rust.",
                    "spec": {"agent": "codex"},
                    "fallback": [],
                    "rev": 2,
                    "updated_ms": 2,
                    "active_asid": "ses_ada_v2",
                    "active_agent": "codex",
                    "backing_asids": ["ses_ada_v2", "ses_ada_v1"]
                }
            })),
        );
        answer(
            &mut s,
            *t2,
            Ok(json!({
                "status": "started",
                "task_id": "t_2",
                "asid": "ses_rex_v1",
                "agent_id": "codex",
                "bot": {
                    "id": "b_rex",
                    "name": "Rex",
                    "role": "Checks docs.",
                    "spec": {"agent": "codex"},
                    "fallback": [],
                    "rev": 1,
                    "updated_ms": 2,
                    "active_asid": "ses_rex_v1",
                    "active_agent": "codex",
                    "backing_asids": ["ses_rex_v1"]
                }
            })),
        );

        // UI focus never jumped away from `caller-session`!
        assert_eq!(s.selected.as_deref(), Some("caller-session"));
        // Both active and retired backing sessions are hidden from ordinary trees.
        assert!(is_bot_backing_session(&s, "local", "ses_ada_v1"));
        assert!(is_bot_backing_session(&s, "local", "ses_ada_v2"));
        assert!(is_bot_backing_session(&s, "local", "ses_rex_v1"));
        assert!(!is_bot_backing_session(&s, "local", "caller-session"));
        assert_eq!(bot_for_asid(&s, "local", "ses_ada_v2").unwrap().name, "Ada");
        assert_eq!(bot_for_asid(&s, "local", "ses_rex_v1").unwrap().name, "Rex");
        assert_eq!(sidebar_bots(&s).len(), 2);
    }

    #[test]
    fn failed_bot_dispatch_restores_draft_and_attachments_and_gates_on_capability() {
        let (mut s, mut rx) = state();
        list_local(
            &mut s,
            &mut rx,
            json!([
                {"id":"b_ada","name":"Ada","role":"Reviews Rust.","spec":{"agent":"pi"},"fallback":[],"rev":1,"updated_ms":1}
            ]),
        );
        s.selected = Some("caller-session".into());
        s.draft = crate::ui::composer::fresh("");
        s.draft.insert_pill("bot:b_ada", "@Ada");
        s.draft.insert(" inspect this failure");
        s.staged.push(crate::ui::StagedFile {
            draft_token: None,
            path: "/uploads/report.txt".into(),
            name: "report.txt".into(),
            size: 128,
            image: false,
        });

        // 1) Older Gateway reported capabilities without `agent_orchestration_bot_sessions_v1`:
        // composer refuses immediately without clearing draft or staged attachments.
        super::super::note_gateway_capabilities(
            &mut s,
            "local",
            1,
            &["agent_orchestration_preview_v1".into()],
        );
        let (bots, cleaned) =
            crate::ui::composer::extract_bot_messages(&s, crate::ui::Slot::Session).unwrap();
        crate::ui::composer::send_bot_messages(&mut s, crate::ui::Slot::Session, &bots, cleaned);
        assert!(sent(&mut rx).is_empty());
        assert_eq!(s.draft.text, "@Ada inspect this failure");
        assert_eq!(s.staged.len(), 1);

        // 2) Upgraded Gateway reports `agent_orchestration_bot_sessions_v1`:
        // send goes out, and on HTTP failure the draft & staged file are restored!
        super::super::note_gateway_capabilities(
            &mut s,
            "local",
            2,
            &[
                "agent_orchestration_preview_v1".into(),
                crate::hub::BOT_SESSIONS_CAPABILITY.into(),
            ],
        );
        while rx.try_recv().is_ok() {}
        let (bots, cleaned) =
            crate::ui::composer::extract_bot_messages(&s, crate::ui::Slot::Session).unwrap();
        crate::ui::composer::send_bot_messages(&mut s, crate::ui::Slot::Session, &bots, cleaned);
        let calls = sent(&mut rx);
        assert_eq!(calls.len(), 1);
        assert!(s.draft.text.is_empty());
        assert!(s.staged.is_empty());

        let (_, ticket, _) = &calls[0];
        answer(
            &mut s,
            *ticket,
            Err(OrchestrationError {
                message: "agent_unavailable".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert_eq!(s.draft.text, "@Ada inspect this failure");
        assert_eq!(s.staged.len(), 1);
        assert_eq!(s.staged[0].path, "/uploads/report.txt");
    }

    #[test]
    fn start_slot_resolves_default_directory_per_bot_agent() {
        let (mut s, mut rx) = state();
        list_local(
            &mut s,
            &mut rx,
            json!([
                {"id":"b_ada","name":"Ada","role":"Reviews Rust.","spec":{"agent":"pi"},"fallback":[],"rev":1,"updated_ms":1},
                {"id":"b_rex","name":"Rex","role":"Checks docs.","spec":{"agent":"codex"},"fallback":[],"rev":1,"updated_ms":1}
            ]),
        );
        s.cfg
            .general
            .last_cwd
            .insert("pi".into(), std::path::PathBuf::from("/work/pi-project"));
        s.cfg.general.last_cwd.insert(
            "codex".into(),
            std::path::PathBuf::from("/work/codex-project"),
        );
        s.start_cwd.text.clear();
        s.start_draft = crate::ui::composer::fresh("@Ada @Rex run checks");

        let (bots, cleaned) =
            crate::ui::composer::extract_bot_messages(&s, crate::ui::Slot::Start).unwrap();
        crate::ui::composer::send_bot_messages(&mut s, crate::ui::Slot::Start, &bots, cleaned);

        let calls = sent(&mut rx);
        assert_eq!(calls.len(), 2);
        let (_, _, OrchestrationRequest::Call { body: b1, .. }) = &calls[0] else {
            panic!()
        };
        let (_, _, OrchestrationRequest::Call { body: b2, .. }) = &calls[1] else {
            panic!()
        };
        assert_eq!(
            b1.as_ref().unwrap()["cwd"],
            serde_json::json!("/work/pi-project")
        );
        assert_eq!(
            b2.as_ref().unwrap()["cwd"],
            serde_json::json!("/work/codex-project")
        );
    }

    fn tiny_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x * 31) as u8, (y * 17) as u8, 200, 255])
        });
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn bot_name_initial_handles_ascii_cjk_and_blank() {
        assert_eq!(bot_name_initial("  ada "), "A");
        assert_eq!(bot_name_initial("夜猫管家"), "夜");
        assert_eq!(bot_name_initial("   "), "?");
    }

    #[test]
    fn listed_bot_with_avatar_fetches_data_once_and_marks_failed_on_error() {
        use base64::Engine as _;

        let (mut s, mut rx) = state();
        let avatar_json = json!({
            "sha256": "sha_derived_1",
            "original_sha256": "sha_orig_1",
            "mime": "image/png",
            "original_mime": "image/png",
            "original_width": 64,
            "original_height": 96,
            "crop": {"x": 0.0, "y": 0.16, "size": 1.0},
            "url": "/api/orchestrations/bots/b_1/avatar"
        });
        let mut bot = ada(1, "Reviews Rust.");
        bot["avatar"] = avatar_json;

        on_feed(&mut s, "local");
        let [(_, read_ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(&mut s, read_ticket, Ok(json!({ "bots": [bot.clone()] })));

        let [(
            comp,
            av_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Get,
                path,
                ..
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected automatic avatar/data read");
        };
        assert_eq!(
            (comp.as_str(), path.as_str()),
            ("local", "bots/b_1/avatar/data")
        );

        let png = tiny_png(32, 32);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        answer(&mut s, av_ticket, Ok(json!({ "data_base64": b64 })));
        assert!(s
            .orchestration
            .bots
            .avatar_cache
            .contains_key("sha_derived_1"));

        // A failing avatar SHA is recorded in `avatar_failed` so subsequent frames do not loop.
        let mut bad = ada(2, "Reviews Rust.");
        bad["id"] = json!("b_2");
        bad["name"] = json!("Rex");
        bad["avatar"] = json!({
            "sha256": "sha_broken",
            "original_sha256": "sha_orig_broken",
            "mime": "image/png",
            "original_mime": "image/png",
            "original_width": 32,
            "original_height": 32,
            "crop": {"x": 0.0, "y": 0.0, "size": 1.0},
            "url": "/api/orchestrations/bots/b_2/avatar"
        });
        on_frame(
            &mut s,
            "local",
            &serde_json::from_value(json!({"change": "upsert", "bot": bad})).unwrap(),
        );
        let [(_, fail_ticket, _)]: [Sent; 1] = sent(&mut rx).try_into().unwrap();
        answer(
            &mut s,
            fail_ticket,
            Err(OrchestrationError {
                message: "not_found".into(),
                uncertain: false,
                unsupported: false,
            }),
        );
        assert!(s.orchestration.bots.avatar_failed.contains("sha_broken"));
    }

    #[test]
    fn creating_and_editing_bot_chains_avatar_upload_recrop_and_remove() {
        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([]));

        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("owl.png");
        std::fs::write(&img_path, tiny_png(80, 120)).unwrap();

        begin_new(&mut s);
        type_into(&mut s, "Owl", "Night butler.");
        s.orchestration.bots.draft.as_mut().unwrap().spec = Some(spec("claude", "opus"));
        on_avatar_file_picked(&mut s, img_path);
        set_draft_crop_anchor(&mut s, CropAnchor::Top);
        save(&mut s);

        let [(
            _,
            create_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Post,
                path,
                ..
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected POST bots");
        };
        assert_eq!(path, "bots");
        answer(&mut s, create_ticket, Ok(ada(1, "Night butler.")));

        // Chained PUT bots/b_1/avatar fires automatically before closing draft.
        let [(
            _,
            put_av_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected chained PUT bots/b_1/avatar");
        };
        assert_eq!(path, "bots/b_1/avatar");
        let put_body = body.unwrap();
        assert_eq!(put_body["base_rev"], json!(1));
        assert!(put_body["data_base64"]
            .as_str()
            .is_some_and(|v| !v.is_empty()));

        let mut with_av = ada(2, "Night butler.");
        with_av["avatar"] = json!({
            "sha256": "sha_top",
            "original_sha256": "sha_orig",
            "mime": "image/png",
            "original_mime": "image/png",
            "original_width": 80,
            "original_height": 120,
            "crop": {"x": 0.0, "y": 0.0, "size": 1.0},
            "url": "/api/orchestrations/bots/b_1/avatar"
        });
        answer(&mut s, put_av_ticket, Ok(with_av.clone()));
        assert!(s.orchestration.bots.draft.is_none());
        let _ = sent(&mut rx); // drain auto avatar/data read

        // Re-crop existing avatar without changing profile fields -> direct PUT avatar/crop.
        begin_edit(&mut s, "b_1");
        let _ = sent(&mut rx); // drain original fetch
        zoom_draft_crop(&mut s, -0.2);
        save(&mut s);
        let [(
            _,
            crop_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected PUT bots/b_1/avatar/crop");
        };
        assert_eq!(path, "bots/b_1/avatar/crop");
        assert_eq!(body.unwrap()["base_rev"], json!(2));
        with_av["rev"] = json!(3);
        answer(&mut s, crop_ticket, Ok(with_av));
        assert!(s.orchestration.bots.draft.is_none());
        let _ = sent(&mut rx);

        // Remove existing avatar -> direct POST avatar/delete.
        begin_edit(&mut s, "b_1");
        let _ = sent(&mut rx);
        remove_draft_avatar(&mut s);
        save(&mut s);
        let [(
            _,
            del_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Post,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected POST bots/b_1/avatar/delete");
        };
        assert_eq!(path, "bots/b_1/avatar/delete");
        assert_eq!(body.unwrap()["base_rev"], json!(3));
        answer(&mut s, del_ticket, Ok(ada(4, "Night butler.")));
        assert!(s.orchestration.bots.draft.is_none());
        assert!(listed(&s, "local")[0].avatar.is_none());
    }

    #[test]
    fn persona_asids_resolve_bot_identity_without_hiding_project_sessions() {
        let (mut s, mut rx) = state();
        let mut bot = ada(1, "Flexible Lead & Solo partner.");
        bot["default_shepherd"] = json!(true);
        bot["active_asid"] = json!("ses_resident_1");
        bot["backing_asids"] = json!(["ses_resident_1"]);
        bot["persona_asids"] = json!(["ses_proj_lead_1", "ses_proj_solo_1"]);
        list_local(&mut s, &mut rx, json!([bot]));

        assert!(is_bot_backing_session(&s, "local", "ses_resident_1"));
        assert!(!is_bot_backing_session(&s, "local", "ses_proj_lead_1"));
        assert!(!is_bot_backing_session(&s, "local", "ses_proj_solo_1"));
        assert_eq!(
            bot_for_asid(&s, "local", "ses_proj_lead_1").map(|b| b.id.as_str()),
            Some("b_1")
        );
        assert_eq!(
            bot_for_asid(&s, "local", "ses_proj_solo_1").map(|b| b.id.as_str()),
            Some("b_1")
        );
    }

    #[test]
    fn preset_avatars_match_app_order_fallback_and_upload_bytes() {
        let ids: Vec<&str> = crate::ui::orchestration::bot_presets::presets()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(
            ids,
            vec![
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
        // Verify all 10 embedded WebP presets decode cleanly and match JS codePoint sum % 10.
        for p in crate::ui::orchestration::bot_presets::presets() {
            assert!(
                p.width > 0 && p.height > 0,
                "failed dimensions for {}",
                p.id
            );
            assert!(!p.sha256.is_empty());
        }
        // "b_1" -> 'b'(98) + '_'(95) + '1'(49) = 242 -> 242 % 10 = 2 ("docs").
        assert_eq!(
            crate::ui::orchestration::bot_presets::default_preset_for_bot_id("b_1").id,
            "docs"
        );

        let (mut s, mut rx) = state();
        list_local(&mut s, &mut rx, json!([ada(1, "Partner.")]));
        begin_edit(&mut s, "b_1");
        assert!(s.orchestration.bots.catalog_loading);
        assert_eq!(
            active_draft_preset_id(&s, s.orchestration.bots.draft.as_ref().unwrap()),
            Some("docs")
        );
        // Simulate remote 20-avatar catalog landing with a new selectable companion ("ceramic-dragon").
        let tape = crate::ui::orchestration::bot_presets::preset_by_id("tape-fox").unwrap();
        let dragon_entry = crate::ui::orchestration::bot_presets::CatalogBotAvatar {
            id: "ceramic-dragon".into(),
            name: "Ceramic Dragon".into(),
            version: "1.0.0".into(),
            path: "ceramic-dragon/1.0.0.webp".into(),
            mime: "image/webp".into(),
            bytes: tape.webp.len() as u64,
            sha256: tape.sha256.clone(),
            width: tape.width,
            height: tape.height,
        };
        let loaded_dragon =
            crate::ui::orchestration::bot_presets::verify_and_normalize_catalog_avatar(
                &dragon_entry,
                &tape.webp,
            )
            .unwrap();
        on_avatar_catalog_loaded(&mut s, Ok(vec![loaded_dragon]));
        assert!(!s.orchestration.bots.catalog_loading);
        assert!(s.orchestration.bots.catalog_loaded);
        // Default fallback stays "docs" (% 10), never remapped by remote catalog!
        assert_eq!(
            active_draft_preset_id(&s, s.orchestration.bots.draft.as_ref().unwrap()),
            Some("docs")
        );
        pick_preset_avatar(&mut s, "ceramic-dragon");
        assert_eq!(
            active_draft_preset_id(&s, s.orchestration.bots.draft.as_ref().unwrap()),
            Some("ceramic-dragon")
        );
        save(&mut s);
        let [(
            _,
            _put_ticket,
            OrchestrationRequest::Call {
                method: CallMethod::Put,
                path,
                body,
            },
        )]: [Sent; 1] = sent(&mut rx).try_into().unwrap()
        else {
            panic!("expected direct PUT bots/b_1/avatar for selected preset");
        };
        assert_eq!(path, "bots/b_1/avatar");
        assert!(body.unwrap()["data_base64"]
            .as_str()
            .is_some_and(|v| v.len() > 1000));
    }
}
