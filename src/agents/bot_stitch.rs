//! Cross-agent timeline stitching for Named Bot resident sessions.
//!
//! A Named Bot (`bot.id`) represents one continuous assistant conversation
//! across renames and `bot.spec.agent` switches. When a client reads a Bot's
//! active resident session (`bot_homes.asid`), this module seamlessly stitches
//! any prior primary resident sessions (`bot_agent_homes`) chronologically
//! before the active session's timeline items, inserting an `"Agent switched"`
//! system divider between segments and supporting full snapshots, bounded
//! history windows, older history pagination, and collapsed `ToolGroup`
//! expansion across agent boundaries.

use std::sync::Arc;

use axum::{http::StatusCode, Json};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};

use super::adapters::memory_mirror::history_window::{HistoryPage, HistoryWindow, PAGE_ROWS};
use super::domain::{
    group_timeline_items, raw_anchor_id, strip_tool_group_prefix, tool_group_id, AgentPart,
    AgentSessionId, TimelineItem, TimelineRole,
};
use super::manager::AgentManager;
use super::message_images;
use super::ports::agent::AgentError;
use super::ports::mirror::AgentSessionSnapshot;
use super::routes::{agent_error, dedupe_redundant_tool_content};
use crate::orchestration::bots::store::{self, BotHome};
use crate::tasks::transcript::{for_session, hide_in_inbox_with_plumbing, hide_in_items};
use crate::{api_error, content_envelope, ApiResult, AppState};

const BOT_PREV_ID_PREFIX: &str = "botprev~";
const BOT_PREV_CURSOR_PREFIX: &str = "botprev:";
const BOT_PREV_DONE_CURSOR: &str = "done";
const BOT_PREV_SNAP_CURSOR_PREFIX: &str = "snap:";

struct BotStitchContext {
    bot_name: String,
    active_agent_id: String,
    active_asid: String,
    /// Chronologically oldest -> newest prior primary resident sessions
    /// (excluding `active_asid`).
    prior_homes: Vec<BotHome>,
}

struct PriorTail {
    items: Vec<TimelineItem>,
    /// Inner cursor within `prior_asid` when older items remain in that
    /// session beyond `items`, else `None`.
    older_cursor: Option<String>,
    last_updated_ms: u64,
}

pub(crate) fn is_bot_prev_cursor(cursor: &str) -> bool {
    cursor.starts_with(BOT_PREV_CURSOR_PREFIX)
}

fn bot_prev_prefix(prior_asid: &str) -> String {
    format!(
        "{BOT_PREV_ID_PREFIX}{}~",
        URL_SAFE_NO_PAD.encode(prior_asid.as_bytes())
    )
}

fn encode_bot_prev_cursor(prior_asid: &str, inner: &str) -> String {
    format!(
        "{BOT_PREV_CURSOR_PREFIX}{}:{inner}",
        URL_SAFE_NO_PAD.encode(prior_asid.as_bytes())
    )
}

fn decode_bot_prev_cursor(cursor: &str) -> Option<(String, &str)> {
    let rest = cursor.strip_prefix(BOT_PREV_CURSOR_PREFIX)?;
    let (enc_asid, inner) = rest.split_once(':')?;
    if enc_asid.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(enc_asid).ok()?;
    let prior_asid = String::from_utf8(bytes).ok()?;
    Some((prior_asid, inner))
}

fn decode_bot_prev_group_id(group_id: &str) -> Option<(String, String)> {
    let stripped = strip_tool_group_prefix(group_id);
    let rest = stripped.strip_prefix(BOT_PREV_ID_PREFIX)?;
    let (enc_asid, inner_id) = rest.split_once('~')?;
    if enc_asid.is_empty() || inner_id.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(enc_asid).ok()?;
    let prior_asid = String::from_utf8(bytes).ok()?;
    Some((prior_asid, inner_id.to_owned()))
}

fn bot_prev_sort_prefix(seg_idx: usize) -> String {
    // `'!'` (0x21) followed by a digit ('0'..='9') sorts lexicographically
    // before every native adapter `message_id` ("0000...", "01a2...", "msg_...")
    // AND before optimistic first-turn prompts ("!presented:..."), preserving
    // chronological order in clients that sort timeline rows by `message_id`.
    format!("!{:04}!0!", seg_idx.min(9999))
}

fn namespace_stitched_item(item: &mut TimelineItem, prior_asid: &str, seg_idx: usize) {
    let prefix = bot_prev_prefix(prior_asid);
    let sort_prefix = bot_prev_sort_prefix(seg_idx);
    if !item.message_id.starts_with(&sort_prefix) {
        item.message_id = format!("{sort_prefix}{}", item.message_id);
    }
    // Historical stitched items must never exceed the active session's `seq`
    // so `if_seq` polling and `timeline?after=<active_seq>` stay sound.
    item.seq = 0;
    if let AgentPart::ToolGroup(ref mut group) = item.part {
        if !group.first_item_id.starts_with(&prefix) {
            group.first_item_id = format!("{prefix}{}", group.first_item_id);
        }
        if !group.last_item_id.starts_with(&prefix) {
            group.last_item_id = format!("{prefix}{}", group.last_item_id);
        }
        group.group_id = tool_group_id(&group.first_item_id);
        item.id = group.group_id.clone();
        if let Some(ref mut fid) = group.first_failed_id {
            if !fid.starts_with(&prefix) {
                *fid = format!("{prefix}{fid}");
            }
        }
        if let Some(ref mut latest) = group.latest {
            namespace_stitched_item(latest, prior_asid, seg_idx);
        }
        if let Some(ref mut single) = group.single_item {
            namespace_stitched_item(single, prior_asid, seg_idx);
        }
        for surfaced in &mut group.surfaced {
            namespace_stitched_item(surfaced, prior_asid, seg_idx);
        }
    } else if !item.id.starts_with(&prefix) {
        item.id = format!("{prefix}{}", item.id);
    }
}

fn agent_switched_divider(
    bot_name: &str,
    from_agent: &str,
    from_asid: &str,
    to_agent: &str,
    to_asid: &str,
    seg_idx: usize,
    updated_ms: u64,
) -> TimelineItem {
    let from_enc = URL_SAFE_NO_PAD.encode(from_asid.as_bytes());
    let to_enc = URL_SAFE_NO_PAD.encode(to_asid.as_bytes());
    let id = format!("botswitch~{from_enc}~{to_enc}");
    let message_id = format!("!{:04}!1!switch", seg_idx.min(9999));
    TimelineItem {
        id,
        message_id,
        role: TimelineRole::System,
        part: AgentPart::System {
            description: Some("Agent switched".to_owned()),
            text: format!("Switched **{bot_name}** from **{from_agent}** to **{to_agent}**"),
        },
        seq: 0,
        created_ms: (updated_ms > 0).then_some(updated_ms),
        updated_ms,
        ordinal: 0,
        attachments: None,
        image_assets: None,
        generation: None,
        origin: None,
    }
}

async fn bot_stitch_context(state: &AppState, asid: &str) -> Option<BotStitchContext> {
    let (bot, active_home) = store::bot_for_home_asid(&state.db, asid).await.ok()??;
    let prior_homes = store::prior_bot_agent_homes(&state.db, &bot.id, asid)
        .await
        .ok()?;
    if prior_homes.is_empty() {
        return None;
    }
    Some(BotStitchContext {
        bot_name: bot.name,
        active_agent_id: active_home.agent_id,
        active_asid: active_home.asid,
        prior_homes,
    })
}

async fn manager_for_prior_home(state: &AppState, home: &BotHome) -> Option<Arc<AgentManager>> {
    if let Some(mgr) = state.agent_runtime.manager_for_session(&home.asid).await {
        return Some(mgr);
    }
    let mgr = state
        .agent_runtime
        .manager_for_agent(&home.agent_id)
        .await?;
    state
        .agent_runtime
        .record_session_route(&home.asid, mgr.agent().kind())
        .await;
    Some(mgr)
}

async fn load_preview_cache_items(
    state: &AppState,
    asid: &str,
    grouped: bool,
    plumbing: crate::tasks::transcript::Plumbing,
) -> Option<(Vec<TimelineItem>, Option<String>)> {
    let mut snap = state.preview_cache.load(&state.db, asid).await?;
    hide_in_items(&mut snap.timeline, plumbing);
    if grouped {
        snap.timeline = group_timeline_items(&snap.timeline, &snap.permissions);
    }
    Some((snap.timeline, snap.info.directory))
}

/// Load the complete, projected, namespaced timeline of one prior Bot home.
async fn load_prior_home_full(
    state: &AppState,
    home: &BotHome,
    seg_idx: usize,
    grouped: bool,
    retained: bool,
) -> Option<(Vec<TimelineItem>, u64)> {
    let plumbing = for_session(state, &home.asid).await;
    let sid = AgentSessionId(home.asid.clone());
    let (mut items, directory) = if retained {
        if let Some(mgr) = state.agent_runtime.retained_manager(&home.asid).await {
            if let Ok(Some(mut win)) = mgr
                .sessions()
                .retained_window_with_options(&sid, None, usize::MAX, None, grouped, plumbing)
                .await
            {
                if !grouped {
                    hide_in_items(&mut win.snapshot.timeline, plumbing);
                }
                (win.snapshot.timeline, win.snapshot.info.directory)
            } else {
                load_preview_cache_items(state, &home.asid, grouped, plumbing).await?
            }
        } else {
            load_preview_cache_items(state, &home.asid, grouped, plumbing).await?
        }
    } else {
        let mgr = manager_for_prior_home(state, home).await?;
        let mut snap = mgr.sessions().get_snapshot(&sid).await.ok()?;
        hide_in_items(&mut snap.timeline, plumbing);
        if grouped {
            snap.timeline = group_timeline_items(&snap.timeline, &snap.permissions);
        }
        (snap.timeline, snap.info.directory)
    };
    if items.is_empty() {
        return None;
    }
    message_images::attach_to_items(state, &home.asid, directory.as_deref(), &mut items).await;
    dedupe_redundant_tool_content(&mut items);
    let last_updated_ms = items
        .last()
        .map(|i| i.updated_ms)
        .unwrap_or(home.updated_ms);
    for item in &mut items {
        namespace_stitched_item(item, &home.asid, seg_idx);
    }
    Some((items, last_updated_ms))
}

/// Load up to `budget` newest visible items from one prior Bot home, along with
/// an inner cursor if older items remain in that prior session.
async fn load_prior_home_tail(
    state: &AppState,
    home: &BotHome,
    seg_idx: usize,
    budget: usize,
    grouped: bool,
    retained: bool,
) -> Option<PriorTail> {
    let budget = budget.max(1);
    let plumbing = for_session(state, &home.asid).await;
    let sid = AgentSessionId(home.asid.clone());

    if retained {
        let (mut items, directory, mut older_cursor) =
            if let Some(mgr) = state.agent_runtime.retained_manager(&home.asid).await {
                let pageable = mgr.agent().supports_earlier_timeline();
                if let Ok(Some(mut win)) = mgr
                    .sessions()
                    .retained_window_with_options(
                        &sid,
                        None,
                        if pageable { budget } else { usize::MAX },
                        None,
                        grouped,
                        plumbing,
                    )
                    .await
                {
                    if !grouped {
                        hide_in_items(&mut win.snapshot.timeline, plumbing);
                    }
                    let cursor = if pageable && win.snapshot.timeline.len() >= budget {
                        win.history_cursor
                    } else {
                        None
                    };
                    (win.snapshot.timeline, win.snapshot.info.directory, cursor)
                } else {
                    let (items, dir) =
                        load_preview_cache_items(state, &home.asid, grouped, plumbing).await?;
                    (items, dir, None)
                }
            } else {
                let (items, dir) =
                    load_preview_cache_items(state, &home.asid, grouped, plumbing).await?;
                (items, dir, None)
            };
        if items.is_empty() {
            return None;
        }
        if older_cursor.is_none() && items.len() > budget {
            let keep_from = items.len() - budget;
            items = items.split_off(keep_from);
            let anchor = raw_anchor_id(&items[0]).to_owned();
            older_cursor = Some(format!("{BOT_PREV_SNAP_CURSOR_PREFIX}{anchor}"));
        }
        message_images::attach_to_items(state, &home.asid, directory.as_deref(), &mut items).await;
        dedupe_redundant_tool_content(&mut items);
        let last_updated_ms = items
            .last()
            .map(|i| i.updated_ms)
            .unwrap_or(home.updated_ms);
        for item in &mut items {
            namespace_stitched_item(item, &home.asid, seg_idx);
        }
        return Some(PriorTail {
            items,
            older_cursor,
            last_updated_ms,
        });
    }

    let mgr = manager_for_prior_home(state, home).await?;
    if mgr.agent().supports_earlier_timeline() {
        let mut win = mgr
            .sessions()
            .history_window_with_options(&sid, None, false, budget, None, grouped, plumbing)
            .await
            .ok()?;
        if !grouped {
            hide_in_items(&mut win.snapshot.timeline, plumbing);
        }
        if win.snapshot.timeline.is_empty() {
            return None;
        }
        let older_cursor = match win.history_cursor {
            Some(c) => {
                if win.snapshot.timeline.len() >= budget {
                    Some(c)
                } else {
                    match mgr
                        .sessions()
                        .history_page_with_options(&sid, &c, grouped, plumbing)
                        .await
                    {
                        Ok(probe) if probe.items.is_empty() && probe.exhausted => None,
                        _ => Some(c),
                    }
                }
            }
            None => None,
        };
        let directory = win.snapshot.info.directory.clone();
        message_images::attach_to_items(
            state,
            &home.asid,
            directory.as_deref(),
            &mut win.snapshot.timeline,
        )
        .await;
        dedupe_redundant_tool_content(&mut win.snapshot.timeline);
        let last_updated_ms = win
            .snapshot
            .timeline
            .last()
            .map(|i| i.updated_ms)
            .unwrap_or(home.updated_ms);
        for item in &mut win.snapshot.timeline {
            namespace_stitched_item(item, &home.asid, seg_idx);
        }
        return Some(PriorTail {
            items: win.snapshot.timeline,
            older_cursor,
            last_updated_ms,
        });
    }

    let mut snap = mgr.sessions().get_snapshot(&sid).await.ok()?;
    hide_in_items(&mut snap.timeline, plumbing);
    if grouped {
        snap.timeline = group_timeline_items(&snap.timeline, &snap.permissions);
    }
    if snap.timeline.is_empty() {
        return None;
    }
    let directory = snap.info.directory.clone();
    message_images::attach_to_items(state, &home.asid, directory.as_deref(), &mut snap.timeline)
        .await;
    dedupe_redundant_tool_content(&mut snap.timeline);
    let (mut items, older_cursor) = if snap.timeline.len() > budget {
        let keep_from = snap.timeline.len() - budget;
        let kept = snap.timeline.split_off(keep_from);
        let anchor = raw_anchor_id(&kept[0]).to_owned();
        (kept, Some(format!("{BOT_PREV_SNAP_CURSOR_PREFIX}{anchor}")))
    } else {
        (snap.timeline, None)
    };
    let last_updated_ms = items
        .last()
        .map(|i| i.updated_ms)
        .unwrap_or(home.updated_ms);
    for item in &mut items {
        namespace_stitched_item(item, &home.asid, seg_idx);
    }
    Some(PriorTail {
        items,
        older_cursor,
        last_updated_ms,
    })
}

/// Stitch all non-empty prior primary resident sessions chronologically before
/// `snapshot.timeline` when `asid` is a Named Bot's active resident session.
pub(crate) async fn stitch_snapshot(
    state: &AppState,
    asid: &str,
    snapshot: &mut AgentSessionSnapshot,
) {
    let Some(ctx) = bot_stitch_context(state, asid).await else {
        return;
    };
    let mut segments: Vec<(usize, String, String, Vec<TimelineItem>, u64)> = Vec::new();
    for (seg_idx, prior) in ctx.prior_homes.iter().enumerate() {
        if let Some((items, last_updated_ms)) =
            load_prior_home_full(state, prior, seg_idx, false, false).await
        {
            segments.push((
                seg_idx,
                prior.agent_id.clone(),
                prior.asid.clone(),
                items,
                last_updated_ms.max(prior.updated_ms),
            ));
        }
    }
    if segments.is_empty() {
        return;
    }
    let mut stitched = Vec::new();
    for idx in 0..segments.len() {
        let (next_agent, next_asid) = if idx + 1 < segments.len() {
            (segments[idx + 1].1.clone(), segments[idx + 1].2.clone())
        } else {
            (ctx.active_agent_id.clone(), ctx.active_asid.clone())
        };
        let (seg_idx, from_agent, from_asid, items, updated_ms) = &segments[idx];
        stitched.extend(items.iter().cloned());
        stitched.push(agent_switched_divider(
            &ctx.bot_name,
            from_agent,
            from_asid,
            &next_agent,
            &next_asid,
            *seg_idx,
            *updated_ms,
        ));
    }
    stitched.append(&mut snapshot.timeline);
    snapshot.timeline = stitched;
}

/// Stitch prior primary resident sessions into an initial (`cursor.is_none()`)
/// `HistoryWindow` after the active session's own items have been projected.
pub(crate) async fn stitch_history_window(
    state: &AppState,
    asid: &str,
    active_manager: Option<&Arc<AgentManager>>,
    window: &mut HistoryWindow,
    limit: usize,
    grouped: bool,
    retained: bool,
) {
    if window.unchanged {
        return;
    }
    let Some(ctx) = bot_stitch_context(state, asid).await else {
        return;
    };

    // If the active session is still a partial cold preview tail, do not claim
    // prior history yet.
    if retained && window.omit_cursor {
        return;
    }

    // If the active session already filled `limit` and has its own older cursor,
    // keep paging within the active session first; `bridge_exhausted_active_page`
    // transitions cleanly into prior homes once the active session is exhausted.
    if window.snapshot.timeline.len() >= limit && window.history_cursor.is_some() {
        return;
    }

    // If the active session has fewer than `limit` items AND returned a cursor
    // (pageable adapter), check whether active actually has older items before
    // pulling prior agent homes into the initial window.
    if let (false, Some(mgr), Some(active_cursor)) =
        (retained, active_manager, window.history_cursor.as_deref())
    {
        if mgr.agent().supports_earlier_timeline() {
            let plumbing = for_session(state, asid).await;
            let sid = AgentSessionId(asid.to_owned());
            let exhausted = matches!(
                mgr.sessions()
                    .history_page_with_options(&sid, active_cursor, grouped, plumbing)
                    .await,
                Ok(probe) if probe.items.is_empty() && probe.exhausted
            );
            if !exhausted {
                return;
            }
        }
    }

    let mut remaining = limit.saturating_sub(window.snapshot.timeline.len());
    let mut next_agent = ctx.active_agent_id.clone();
    let mut next_asid = ctx.active_asid.clone();
    let mut next_cursor: Option<String> = None;
    let mut segments_rev: Vec<(Vec<TimelineItem>, TimelineItem)> = Vec::new();

    for idx in (0..ctx.prior_homes.len()).rev() {
        let prior = &ctx.prior_homes[idx];
        if remaining == 0 {
            // Check whether any remaining prior home actually has content so we
            // only advertise a cursor when older history truly exists.
            for (earlier_idx, earlier) in ctx.prior_homes[..=idx].iter().enumerate().rev() {
                if load_prior_home_tail(state, earlier, earlier_idx, 1, grouped, retained)
                    .await
                    .is_some()
                {
                    next_cursor = Some(encode_bot_prev_cursor(&earlier.asid, ""));
                    break;
                }
            }
            break;
        }
        let budget = remaining.saturating_sub(1).max(1);
        let Some(tail) = load_prior_home_tail(state, prior, idx, budget, grouped, retained).await
        else {
            continue;
        };
        let divider = agent_switched_divider(
            &ctx.bot_name,
            &prior.agent_id,
            &prior.asid,
            &next_agent,
            &next_asid,
            idx,
            tail.last_updated_ms.max(prior.updated_ms),
        );
        let added = tail.items.len().saturating_add(1);
        remaining = remaining.saturating_sub(added);
        next_agent = prior.agent_id.clone();
        next_asid = prior.asid.clone();
        let older_cursor = tail.older_cursor;
        segments_rev.push((tail.items, divider));
        if let Some(inner) = older_cursor {
            next_cursor = Some(encode_bot_prev_cursor(&prior.asid, &inner));
            break;
        }
    }

    if !segments_rev.is_empty() {
        let mut combined = Vec::new();
        for (items, divider) in segments_rev.into_iter().rev() {
            combined.extend(items);
            combined.push(divider);
        }
        combined.append(&mut window.snapshot.timeline);
        window.snapshot.timeline = combined;
        window.history_cursor = next_cursor;
        window.omit_cursor = false;
    } else if next_cursor.is_some() {
        window.history_cursor = next_cursor;
        window.omit_cursor = false;
    } else {
        // Active session was exhausted and all prior homes were empty.
        window.history_cursor = None;
        window.omit_cursor = false;
    }
}

/// Handle `GET .../timeline/window` when the client supplies a `botprev:` cursor
/// (for instance on reconnect or `if_seq` polling).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn history_window_for_bot_prev_cursor(
    state: &AppState,
    asid: &str,
    cursor: &str,
    refresh: bool,
    limit: usize,
    if_seq: Option<u64>,
    grouped: bool,
    retained: bool,
) -> ApiResult<HistoryWindow> {
    let (prior_asid, inner) =
        decode_bot_prev_cursor(cursor).ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
    let ctx = bot_stitch_context(state, asid)
        .await
        .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
    let target_idx = ctx
        .prior_homes
        .iter()
        .position(|h| h.asid == prior_asid)
        .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;

    let active_plumbing = for_session(state, asid).await;
    let active_sid = AgentSessionId(asid.to_owned());
    let mut active_window = if retained {
        let not_retained = || {
            api_error(
                StatusCode::NOT_FOUND,
                "not_retained",
                "The Gateway holds no history for this session",
            )
        };
        if let Some(mgr) = state.agent_runtime.retained_manager(asid).await {
            match mgr
                .sessions()
                .retained_window_with_options(
                    &active_sid,
                    None,
                    usize::MAX,
                    None,
                    grouped,
                    active_plumbing,
                )
                .await
                .map_err(agent_error)?
            {
                Some(mut win) => {
                    if !grouped {
                        hide_in_items(&mut win.snapshot.timeline, active_plumbing);
                    }
                    win
                }
                None => return Err(not_retained()),
            }
        } else {
            return Err(not_retained());
        }
    } else {
        let mgr = super::routes::session_manager_or_err(state, asid).await?;
        let mut snap = if refresh {
            mgr.sessions()
                .refresh_snapshot(&active_sid)
                .await
                .map_err(agent_error)?
        } else {
            mgr.sessions()
                .get_snapshot(&active_sid)
                .await
                .map_err(agent_error)?
        };
        hide_in_items(&mut snap.timeline, active_plumbing);
        if grouped {
            snap.timeline = group_timeline_items(&snap.timeline, &snap.permissions);
        }
        HistoryWindow {
            snapshot: snap,
            history_cursor: None,
            unchanged: false,
            omit_cursor: false,
        }
    };

    if !refresh && if_seq == Some(active_window.snapshot.seq) {
        active_window.snapshot.timeline.clear();
        active_window.unchanged = true;
        active_window.history_cursor = Some(cursor.to_owned());
        active_window.omit_cursor = false;
        return Ok(active_window);
    }

    hide_in_inbox_with_plumbing(&mut active_window.snapshot.inbox, active_plumbing);
    message_images::attach_window(state, asid, &mut active_window.snapshot).await;
    dedupe_redundant_tool_content(&mut active_window.snapshot.timeline);

    // Load `target_idx` starting from `inner`, plus every later prior home up
    // to the active session.
    let target_home = &ctx.prior_homes[target_idx];
    let first_segment = load_prior_home_from_cursor(
        state,
        target_home,
        target_idx,
        inner,
        limit,
        grouped,
        retained,
    )
    .await?;

    let mut segments: Vec<(usize, String, String, Vec<TimelineItem>, u64)> = Vec::new();
    if let Some((items, last_updated_ms)) = first_segment {
        segments.push((
            target_idx,
            target_home.agent_id.clone(),
            target_home.asid.clone(),
            items,
            last_updated_ms.max(target_home.updated_ms),
        ));
    }
    for (offset, later) in ctx.prior_homes[(target_idx + 1)..].iter().enumerate() {
        let later_idx = target_idx + 1 + offset;
        if let Some((items, last_updated_ms)) =
            load_prior_home_full(state, later, later_idx, grouped, retained).await
        {
            segments.push((
                later_idx,
                later.agent_id.clone(),
                later.asid.clone(),
                items,
                last_updated_ms.max(later.updated_ms),
            ));
        }
    }

    if !segments.is_empty() {
        let mut combined = Vec::new();
        for idx in 0..segments.len() {
            let (next_agent, next_asid) = if idx + 1 < segments.len() {
                (segments[idx + 1].1.clone(), segments[idx + 1].2.clone())
            } else {
                (ctx.active_agent_id.clone(), ctx.active_asid.clone())
            };
            let (seg_idx, from_agent, from_asid, items, updated_ms) = &segments[idx];
            combined.extend(items.iter().cloned());
            combined.push(agent_switched_divider(
                &ctx.bot_name,
                from_agent,
                from_asid,
                &next_agent,
                &next_asid,
                *seg_idx,
                *updated_ms,
            ));
        }
        combined.append(&mut active_window.snapshot.timeline);
        active_window.snapshot.timeline = combined;
    }

    active_window.history_cursor = if inner == BOT_PREV_DONE_CURSOR {
        None
    } else {
        Some(cursor.to_owned())
    };
    active_window.omit_cursor = false;
    Ok(active_window)
}

async fn load_prior_home_from_cursor(
    state: &AppState,
    home: &BotHome,
    seg_idx: usize,
    inner: &str,
    limit: usize,
    grouped: bool,
    retained: bool,
) -> ApiResult<Option<(Vec<TimelineItem>, u64)>> {
    if inner.is_empty() || inner == BOT_PREV_DONE_CURSOR {
        return Ok(load_prior_home_full(state, home, seg_idx, grouped, retained).await);
    }
    let plumbing = for_session(state, &home.asid).await;
    let sid = AgentSessionId(home.asid.clone());

    if let Some(anchor_id) = inner.strip_prefix(BOT_PREV_SNAP_CURSOR_PREFIX) {
        let Some((mut items, last_updated_ms)) =
            load_prior_home_full(state, home, seg_idx, grouped, retained).await
        else {
            return Err(agent_error(AgentError::HistoryCursorLost));
        };
        let prefix = bot_prev_prefix(&home.asid);
        let namespaced_anchor = format!("{prefix}{anchor_id}");
        let namespaced_group = tool_group_id(&namespaced_anchor);
        let pos = items
            .iter()
            .position(|item| {
                item.id == namespaced_anchor
                    || item.id == namespaced_group
                    || raw_anchor_id(item) == namespaced_anchor
            })
            .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
        let sliced = items.split_off(pos);
        return Ok(Some((sliced, last_updated_ms)));
    }

    if retained {
        let Some(mgr) = state.agent_runtime.retained_manager(&home.asid).await else {
            return Err(agent_error(AgentError::HistoryCursorLost));
        };
        let Some(mut win) = mgr
            .sessions()
            .retained_window_with_options(&sid, Some(inner), limit, None, grouped, plumbing)
            .await
            .map_err(agent_error)?
        else {
            return Err(agent_error(AgentError::HistoryCursorLost));
        };
        if !grouped {
            hide_in_items(&mut win.snapshot.timeline, plumbing);
        }
        if win.snapshot.timeline.is_empty() {
            return Ok(None);
        }
        let dir = win.snapshot.info.directory.clone();
        message_images::attach_to_items(
            state,
            &home.asid,
            dir.as_deref(),
            &mut win.snapshot.timeline,
        )
        .await;
        dedupe_redundant_tool_content(&mut win.snapshot.timeline);
        let last_ms = win
            .snapshot
            .timeline
            .last()
            .map(|i| i.updated_ms)
            .unwrap_or(home.updated_ms);
        for item in &mut win.snapshot.timeline {
            namespace_stitched_item(item, &home.asid, seg_idx);
        }
        return Ok(Some((win.snapshot.timeline, last_ms)));
    }

    let mgr = manager_for_prior_home(state, home)
        .await
        .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
    let mut win = mgr
        .sessions()
        .history_window_with_options(&sid, Some(inner), false, limit, None, grouped, plumbing)
        .await
        .map_err(agent_error)?;
    if !grouped {
        hide_in_items(&mut win.snapshot.timeline, plumbing);
    }
    if win.snapshot.timeline.is_empty() {
        return Ok(None);
    }
    let dir = win.snapshot.info.directory.clone();
    message_images::attach_to_items(
        state,
        &home.asid,
        dir.as_deref(),
        &mut win.snapshot.timeline,
    )
    .await;
    dedupe_redundant_tool_content(&mut win.snapshot.timeline);
    let last_ms = win
        .snapshot
        .timeline
        .last()
        .map(|i| i.updated_ms)
        .unwrap_or(home.updated_ms);
    for item in &mut win.snapshot.timeline {
        namespace_stitched_item(item, &home.asid, seg_idx);
    }
    Ok(Some((win.snapshot.timeline, last_ms)))
}

async fn load_next_prior_segment_page(
    state: &AppState,
    ctx: &BotStitchContext,
    start_idx: usize,
    next_agent: &str,
    next_asid: &str,
    grouped: bool,
) -> HistoryPage {
    for idx in (0..=start_idx).rev() {
        let prior = &ctx.prior_homes[idx];
        let Some(mut tail) =
            load_prior_home_tail(state, prior, idx, PAGE_ROWS, grouped, false).await
        else {
            continue;
        };
        let divider = agent_switched_divider(
            &ctx.bot_name,
            &prior.agent_id,
            &prior.asid,
            next_agent,
            next_asid,
            idx,
            tail.last_updated_ms.max(prior.updated_ms),
        );
        tail.items.push(divider);
        let history_cursor = if let Some(older) = tail.older_cursor {
            Some(encode_bot_prev_cursor(&prior.asid, &older))
        } else if idx > 0 {
            Some(encode_bot_prev_cursor(&ctx.prior_homes[idx - 1].asid, ""))
        } else {
            Some(encode_bot_prev_cursor(&prior.asid, BOT_PREV_DONE_CURSOR))
        };
        return HistoryPage {
            items: tail.items,
            history_cursor,
            exhausted: false,
        };
    }
    HistoryPage {
        items: Vec::new(),
        history_cursor: None,
        exhausted: true,
    }
}

/// Bridge an exhausted active-session page into the Bot's prior primary
/// resident session(s) when `asid` is a Named Bot's active resident session.
pub(crate) async fn bridge_exhausted_active_page(
    state: &AppState,
    asid: &str,
    grouped: bool,
) -> Option<HistoryPage> {
    let ctx = bot_stitch_context(state, asid).await?;
    Some(
        load_next_prior_segment_page(
            state,
            &ctx,
            ctx.prior_homes.len() - 1,
            &ctx.active_agent_id,
            &ctx.active_asid,
            grouped,
        )
        .await,
    )
}

/// Page older items from a `botprev:<enc_prior_asid>:<inner_cursor>` cursor.
pub(crate) async fn history_page_for_bot_prev_cursor(
    state: &AppState,
    asid: &str,
    cursor: &str,
    grouped: bool,
) -> ApiResult<HistoryPage> {
    let (prior_asid, inner) =
        decode_bot_prev_cursor(cursor).ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
    let ctx = bot_stitch_context(state, asid)
        .await
        .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
    let prior_idx = ctx
        .prior_homes
        .iter()
        .position(|h| h.asid == prior_asid)
        .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;

    if inner == BOT_PREV_DONE_CURSOR {
        return Ok(HistoryPage {
            items: Vec::new(),
            history_cursor: None,
            exhausted: true,
        });
    }

    if inner.is_empty() {
        let (next_agent, next_asid) = match ctx.prior_homes.get(prior_idx + 1) {
            Some(next) => (next.agent_id.clone(), next.asid.clone()),
            None => (ctx.active_agent_id.clone(), ctx.active_asid.clone()),
        };
        return Ok(load_next_prior_segment_page(
            state,
            &ctx,
            prior_idx,
            &next_agent,
            &next_asid,
            grouped,
        )
        .await);
    }

    let prior = &ctx.prior_homes[prior_idx];
    let plumbing = for_session(state, &prior.asid).await;
    let prior_sid = AgentSessionId(prior.asid.clone());

    if let Some(anchor_id) = inner.strip_prefix(BOT_PREV_SNAP_CURSOR_PREFIX) {
        let Some(mgr) = manager_for_prior_home(state, prior).await else {
            return if prior_idx > 0 {
                Ok(load_next_prior_segment_page(
                    state,
                    &ctx,
                    prior_idx - 1,
                    &prior.agent_id,
                    &prior.asid,
                    grouped,
                )
                .await)
            } else {
                Ok(HistoryPage {
                    items: Vec::new(),
                    history_cursor: None,
                    exhausted: true,
                })
            };
        };
        let mut snap = mgr
            .sessions()
            .get_snapshot(&prior_sid)
            .await
            .map_err(agent_error)?;
        hide_in_items(&mut snap.timeline, plumbing);
        if grouped {
            snap.timeline = group_timeline_items(&snap.timeline, &snap.permissions);
        }
        let pos = snap
            .timeline
            .iter()
            .position(|item| raw_anchor_id(item) == anchor_id || item.id == anchor_id)
            .ok_or_else(|| agent_error(AgentError::HistoryCursorLost))?;
        if pos == 0 {
            return if prior_idx > 0 {
                Ok(load_next_prior_segment_page(
                    state,
                    &ctx,
                    prior_idx - 1,
                    &prior.agent_id,
                    &prior.asid,
                    grouped,
                )
                .await)
            } else {
                Ok(HistoryPage {
                    items: Vec::new(),
                    history_cursor: None,
                    exhausted: true,
                })
            };
        }
        let start = pos.saturating_sub(PAGE_ROWS);
        let mut slice = snap.timeline[start..pos].to_vec();
        let next_cursor = if start > 0 {
            let next_anchor = raw_anchor_id(&slice[0]).to_owned();
            Some(encode_bot_prev_cursor(
                &prior.asid,
                &format!("{BOT_PREV_SNAP_CURSOR_PREFIX}{next_anchor}"),
            ))
        } else if prior_idx > 0 {
            Some(encode_bot_prev_cursor(
                &ctx.prior_homes[prior_idx - 1].asid,
                "",
            ))
        } else {
            Some(encode_bot_prev_cursor(&prior.asid, BOT_PREV_DONE_CURSOR))
        };
        let dir = snap.info.directory.clone();
        message_images::attach_to_items(state, &prior.asid, dir.as_deref(), &mut slice).await;
        dedupe_redundant_tool_content(&mut slice);
        for item in &mut slice {
            namespace_stitched_item(item, &prior.asid, prior_idx);
        }
        return Ok(HistoryPage {
            items: slice,
            history_cursor: next_cursor,
            exhausted: false,
        });
    }

    let Some(mgr) = manager_for_prior_home(state, prior).await else {
        return if prior_idx > 0 {
            Ok(load_next_prior_segment_page(
                state,
                &ctx,
                prior_idx - 1,
                &prior.agent_id,
                &prior.asid,
                grouped,
            )
            .await)
        } else {
            Ok(HistoryPage {
                items: Vec::new(),
                history_cursor: None,
                exhausted: true,
            })
        };
    };

    let mut page = mgr
        .sessions()
        .history_page_with_options(&prior_sid, inner, grouped, plumbing)
        .await
        .map_err(agent_error)?;
    if !grouped {
        hide_in_items(&mut page.items, plumbing);
    }
    if page.items.is_empty() && page.exhausted {
        return if prior_idx > 0 {
            Ok(load_next_prior_segment_page(
                state,
                &ctx,
                prior_idx - 1,
                &prior.agent_id,
                &prior.asid,
                grouped,
            )
            .await)
        } else {
            Ok(HistoryPage {
                items: Vec::new(),
                history_cursor: None,
                exhausted: true,
            })
        };
    }

    message_images::attach_to_items(state, &prior.asid, None, &mut page.items).await;
    dedupe_redundant_tool_content(&mut page.items);
    for item in &mut page.items {
        namespace_stitched_item(item, &prior.asid, prior_idx);
    }
    let next_cursor = page
        .history_cursor
        .map(|c| encode_bot_prev_cursor(&prior.asid, &c));
    Ok(HistoryPage {
        items: page.items,
        history_cursor: next_cursor,
        exhausted: false,
    })
}

/// Expand a collapsed `ToolGroup` originating from a stitched prior Bot home.
/// Returns `None` if `group_id` is a normal (non-stitched) group id.
pub(crate) async fn maybe_timeline_group(
    state: &AppState,
    asid: &str,
    group_id: &str,
) -> Option<ApiResult<Json<Value>>> {
    let (prior_asid, inner_first_id) = decode_bot_prev_group_id(group_id)?;
    let ctx = match bot_stitch_context(state, asid).await {
        Some(ctx) => ctx,
        None => {
            return Some(Err(api_error(
                StatusCode::NOT_FOUND,
                "not_found",
                "Timeline group not found",
            )));
        }
    };
    let Some((prior_idx, prior_home)) = ctx
        .prior_homes
        .iter()
        .enumerate()
        .find(|(_, h)| h.asid == prior_asid)
    else {
        return Some(Err(api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Timeline group not found",
        )));
    };
    let Some(mgr) = manager_for_prior_home(state, prior_home).await else {
        return Some(Err(api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Timeline group not found",
        )));
    };
    let plumbing = for_session(state, &prior_asid).await;
    let inner_group_id = tool_group_id(&inner_first_id);
    let found = match mgr
        .sessions()
        .timeline_group(
            &AgentSessionId(prior_asid.clone()),
            &inner_group_id,
            plumbing,
        )
        .await
    {
        Ok(found) => found,
        Err(err) => return Some(Err(agent_error(err))),
    };
    let Some((first_item_id, mut items)) = found else {
        return Some(Err(api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Timeline group not found",
        )));
    };
    message_images::attach_to_items(state, &prior_asid, None, &mut items).await;
    dedupe_redundant_tool_content(&mut items);
    for item in &mut items {
        namespace_stitched_item(item, &prior_asid, prior_idx);
    }
    let namespaced_group_id =
        tool_group_id(&format!("{}{first_item_id}", bot_prev_prefix(&prior_asid)));
    let mut body = content_envelope(json!({
        "group_id": namespaced_group_id,
        "items": items,
    }));
    body["ok"] = json!(true);
    Some(Ok(Json(body)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(id: &str, message_id: &str) -> TimelineItem {
        TimelineItem {
            id: id.to_owned(),
            message_id: message_id.to_owned(),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: id.to_owned(),
            },
            seq: 5,
            created_ms: None,
            updated_ms: 1000,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    #[test]
    fn stitched_message_ids_sort_chronologically_before_numeric_and_presented_active_rows() {
        // Segment 0: OpenCode ("msg_...")
        let mut seg0_m1 = sample_item("p1", "msg_0001");
        let mut seg0_m2 = sample_item("p2", "msg_0002");
        namespace_stitched_item(&mut seg0_m1, "ses_open_1", 0);
        namespace_stitched_item(&mut seg0_m2, "ses_open_1", 0);
        let div0 = agent_switched_divider("woolen", "opencode", "ses_open_1", "codex", "c_1", 0, 1);

        // Segment 1: Codex ("turn-1")
        let mut seg1_m1 = sample_item("c1", "turn-0001");
        namespace_stitched_item(&mut seg1_m1, "c_1", 1);
        let div1 = agent_switched_divider("woolen", "codex", "c_1", "pi", "01a2", 1, 2);

        // Active session: Pi ("00000017983600000000:a74ea61c") plus an un-anchored
        // optimistic prompt ("!presented:00000000000000000001").
        let active_optimistic = sample_item("opt", "!presented:00000000000000000001");
        let active_pi = sample_item("pi1", "00000017983600000000:a74ea61c");

        let expected_ids = vec![
            seg0_m1.id.clone(),
            seg0_m2.id.clone(),
            div0.id.clone(),
            seg1_m1.id.clone(),
            div1.id.clone(),
            active_optimistic.id.clone(),
            active_pi.id.clone(),
        ];

        let mut shuffled = vec![
            active_pi,
            div1,
            seg0_m2,
            active_optimistic,
            seg1_m1,
            div0,
            seg0_m1,
        ];
        // Mirror Mobile App `sortTimeline` (`timelineOrderKey(item) = item.message_id`).
        shuffled.sort_by(|a, b| {
            a.message_id
                .cmp(&b.message_id)
                .then_with(|| a.ordinal.cmp(&b.ordinal))
        });
        let actual_ids: Vec<String> = shuffled.into_iter().map(|i| i.id).collect();
        assert_eq!(actual_ids, expected_ids);
    }
}
