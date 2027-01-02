//! The clients signed in to this computer, including phones and other Gateways.
use super::{button, group_action, label as settings_label, row_with};
use crate::model::commands::Command;
use crate::platform::paired_devices::List;
use crate::platform::pairing_invite::Invite;
use crate::ui::copy::{tr as tr_owned, tr_ref};
use crate::ui::icons::catalog;
use crate::ui::{ago, fx, now_ms, UiState};
use rune::{col, el, icon, row as hrow, spacer, text, Color, Cursor, El, Shadow, TextStyle, Tx};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Loader};
use std::time::{Duration, Instant};

/// Standard Gateway one-time pairing code lifetime (5 minutes), used to scale
/// the live depletion bar smoothly.
const PAIRING_CODE_TTL_MS: f32 = 300_000.0;

pub(crate) struct InvitePanel {
    pub(crate) id: u64,
    pub(crate) loading: bool,
    pub(crate) next_read: Instant,
    pub(crate) snapshot: Option<Invite>,
}

pub(crate) struct CodeStageSpec<'a> {
    pub key_prefix: &'a str,
    pub title: &'a str,
    pub subtitle: &'a str,
    pub code: &'a str,
    /// Live remaining milliseconds when counting down in real time (`Some((rem_ms, live_mm_ss))`).
    pub remaining: Option<(u64, bool)>,
    pub address: Option<&'a str>,
    pub copy_code_key: String,
    pub copy_address_key: Option<String>,
}

impl UiState {
    pub fn refresh_local_pairings(&mut self) {
        if self.local_pairings != List::Loading && !self.local_revoke.pending() {
            self.local_pairings = List::Loading;
            self.send(Command::RefreshLocalPairings);
        }
    }

    pub(crate) fn toggle_local_invite(&mut self) {
        if self.local_invite.take().is_some() {
            self.refresh_local_pairings();
            return;
        }
        fx::trigger_kinetic_wake();
        let id = self.next_token;
        self.next_token += 1;
        self.local_invite = Some(InvitePanel {
            id,
            loading: true,
            next_read: Instant::now(),
            snapshot: None,
        });
        self.send(Command::ReadLocalInvite(id));
    }

    pub(crate) fn receive_local_invite(&mut self, id: u64, result: Option<Invite>) {
        let Some(panel) = self.local_invite.as_mut().filter(|p| p.id == id) else {
            return;
        };
        let prev_code = panel
            .snapshot
            .as_ref()
            .and_then(|v| v.pending.as_ref())
            .map(|c| c.code.as_str());
        let next_code = result
            .as_ref()
            .and_then(|v| v.pending.as_ref())
            .map(|c| c.code.as_str());
        let new_code_arrived = next_code.is_some() && next_code != prev_code;
        let finished = panel.snapshot.as_ref().is_some_and(|v| v.pending.is_some())
            && result.as_ref().is_some_and(|v| v.pending.is_none());
        let has_live_pending = result
            .as_ref()
            .and_then(|v| v.pending.as_ref())
            .is_some_and(|c| c.expires_ms > now_ms());
        panel.loading = false;
        panel.next_read = Instant::now()
            + if has_live_pending {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(2)
            };
        panel.snapshot = result;
        if new_code_arrived {
            fx::trigger_kinetic_wake();
        }
        if finished {
            self.refresh_local_pairings();
        }
    }

    pub(crate) fn poll_local_invite(&mut self, tx: &mut Tx) -> bool {
        let welcome_connect =
            self.show_welcome() && self.welcome_step == crate::ui::welcome::WelcomeStep::Connect;
        let settings_visible = match self.active_plugin_page.as_deref() {
            Some(plugin) => plugin == "settings",
            None if self.mode == crate::ui::Mode::Session => self.tiles.iter().any(|tile| {
                matches!(&tile.content, crate::ui::TileContent::Custom { kind, .. } if kind == "settings")
            }),
            None => self.mode == crate::ui::Mode::Settings,
        };
        let settings_tab = self.settings_tab;
        let Some(panel) = self.local_invite.as_mut() else {
            return false;
        };
        if !welcome_connect
            && (!settings_visible || settings_tab != crate::ui::SettingsTab::Computers)
        {
            self.local_invite = None;
            return true;
        }
        if panel.loading {
            return false;
        }
        let wait = panel.next_read.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            panel.loading = true;
            let id = panel.id;
            self.send(Command::ReadLocalInvite(id));
            return true;
        }
        tx.wake_after(wait);
        false
    }
}

/// Elevated luminous stage wrapper shared by active pairing-code handshakes and
/// optical QR invitations across Light, Dark, and Glass themes.
fn pairing_stage_shell(s: &UiState, k: &Kit, prefix: &str, active_pulse: bool, body: El) -> El {
    let look = s.look();
    let [accent, accent_secondary, _] = look.highlight_colors(k);
    let radius = k.radius.lg;
    let base_surface = k.c.surface_raised_base.alpha(1.0).mix(
        accent,
        if look.dark {
            if active_pulse {
                0.11
            } else {
                0.07
            }
        } else if active_pulse {
            0.055
        } else {
            0.035
        },
    );
    let fill = look.tint(base_surface, if look.dark { 0.86 } else { 0.94 });

    let mut backdrop = el()
        .key(format!("{prefix}-backdrop"))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .radius(radius)
        .clip_rounded(radius)
        .fill(fill)
        .child(look.light(
            &format!("{prefix}-glow-a"),
            [0.14, 0.0],
            [0.78, 1.15],
            accent,
        ))
        .child(look.light(
            &format!("{prefix}-glow-b"),
            [0.88, 1.0],
            [0.72, 1.05],
            accent_secondary,
        ));
    if active_pulse {
        backdrop = backdrop.child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), None)
                .child(look.energy_line(k, &format!("{prefix}-energy"), true)),
        );
    }

    let mut shell = el()
        .key(prefix.to_owned())
        .w_full()
        .my(6.0)
        .radius(radius)
        .border(
            1.0,
            accent.alpha(if look.dark {
                if active_pulse {
                    0.44
                } else {
                    0.30
                }
            } else if active_pulse {
                0.32
            } else {
                0.22
            }),
        )
        .box_shadow(Shadow {
            x: 0.0,
            y: 8.0,
            blur: 24.0,
            spread: -6.0,
            color: accent.alpha(if look.dark { 0.24 } else { 0.12 }),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 2.0,
            blur: 8.0,
            spread: 0.0,
            color: k.c.black.alpha(if look.dark { 0.28 } else { 0.06 }),
            inset: false,
        })
        .child(backdrop);

    if s.fx_on() {
        shell = shell.child(
            el().key(format!("{prefix}-aura"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(radius)
                .effect(fx::TILE_AURA)
                .effect_bleed(16.0)
                .effect_data(fx::data(accent, if active_pulse { 0.94 } else { 0.72 }))
                .inert()
                .a11y_hidden(),
        );
    }

    shell.child(body)
}

fn render_code_keycap(
    index: usize,
    total: usize,
    ch: char,
    accent: Color,
    accent_secondary: Color,
    dark: bool,
    k: &Kit,
) -> El {
    let denom = total.saturating_sub(1).max(1) as f32;
    let slot_t = index as f32 / denom;
    let slot_accent = accent.mix(accent_secondary, slot_t * 0.55);
    let fill = if dark {
        k.c.bg_deep.alpha(0.92).mix(slot_accent, 0.16)
    } else {
        k.c.white.alpha(0.96).mix(slot_accent, 0.065)
    };
    let border = slot_accent.alpha(if dark { 0.52 } else { 0.38 });

    col()
        .key(format!("pair-stage-cap-{index}"))
        .w(44.0)
        .h(56.0)
        .radius(k.radius.md)
        .fill(fill)
        .border(1.5, border)
        .box_shadow(Shadow {
            x: 0.0,
            y: 3.0,
            blur: 8.0,
            spread: -1.0,
            color: k.c.black.alpha(if dark { 0.38 } else { 0.10 }),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 12.0,
            spread: 0.0,
            color: slot_accent.alpha(if dark { 0.22 } else { 0.11 }),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 0.0,
            spread: 0.0,
            color: k.c.white.alpha(if dark { 0.14 } else { 0.88 }),
            inset: true,
        })
        .items_center()
        .justify_center()
        .child(
            text(ch.to_string())
                .font(TextStyle::new(23.0, 740.0).mono().lh(28.0))
                .color(k.c.text_strong),
        )
}

pub(crate) fn render_code_stage(s: &UiState, k: &Kit, spec: CodeStageSpec<'_>) -> El {
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);
    let look = s.look();
    let [accent, accent_secondary, _] = look.highlight_colors(k);
    let prefix = spec.key_prefix;

    // Header left: lit device badge + requesting device name + live badge + subtitle.
    let device_badge = col()
        .key(format!("{prefix}-badge"))
        .w(38.0)
        .h(38.0)
        .radius(k.radius.md)
        .fill(
            k.c.layer_01
                .alpha(1.0)
                .mix(accent, if look.dark { 0.18 } else { 0.10 }),
        )
        .border(1.0, accent.alpha(if look.dark { 0.38 } else { 0.26 }))
        .box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 14.0,
            spread: 0.0,
            color: accent.alpha(if look.dark { 0.26 } else { 0.12 }),
            inset: false,
        })
        .items_center()
        .justify_center()
        .child(icon(&catalog::DEVICES, 18.0).color(accent).a11y_hidden());

    let live_dot = look.spark(
        el().size(6.0, 6.0).radius(3.0).fill(accent).a11y_hidden(),
        accent,
    );
    let status_chip = hrow()
        .key(format!("{prefix}-chip"))
        .px(8.0)
        .py(2.0)
        .gap(5.5)
        .center_y()
        .radius(999.0)
        .fill(accent.alpha(if look.dark { 0.18 } else { 0.11 }))
        .border(1.0, accent.alpha(if look.dark { 0.34 } else { 0.24 }))
        .child(live_dot)
        .child(
            text(tr("Pairing code"))
                .font(k.ty.caption())
                .color(k.c.text_accent),
        );

    let title_block = col()
        .gap(3.0)
        .grow(1.0)
        .min_w(180.0)
        .child(
            hrow()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(
                    text(spec.title.to_owned())
                        .font(TextStyle::new(15.5, 670.0).lh(20.0))
                        .color(k.c.text_base),
                )
                .child(status_chip),
        )
        .child(
            text(spec.subtitle.to_owned())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap(),
        );

    // Header right: live countdown badge + Copy code (+ optional Copy address).
    let mut trailing = hrow().gap(8.0).center_y().flex_wrap();
    if let Some((rem_ms, live_clock)) = spec.remaining {
        let rem_secs = (rem_ms / 1000).max(1);
        let urgent = rem_secs < 60;
        let timer_tone = if urgent {
            k.c.warning.fg
        } else {
            k.c.text_accent
        };
        let timer_label = if live_clock {
            format!("{:02}:{:02}", rem_secs / 60, rem_secs % 60)
        } else if rem_ms <= 90_000 {
            tr_owned(lang, "Expires in ~1 minute.")
        } else {
            let mins = ((rem_ms / 1000) + 30) / 60;
            tr("Expires in ~{min} minutes.").replace("{min}", &mins.to_string())
        };
        trailing = trailing.child(
            hrow()
                .key(format!("{prefix}-timer"))
                .px(9.0)
                .py(4.0)
                .gap(5.0)
                .center_y()
                .radius(k.radius.sm)
                .fill(timer_tone.alpha(if look.dark { 0.16 } else { 0.10 }))
                .border(1.0, timer_tone.alpha(if look.dark { 0.34 } else { 0.24 }))
                .child(icon(&catalog::TIME, 12.5).color(timer_tone).a11y_hidden())
                .child(
                    text(timer_label)
                        .font(if live_clock {
                            k.ty.mono
                        } else {
                            k.ty.caption()
                        })
                        .color(timer_tone),
                ),
        );
    }

    let code_for_btn = spec.code.to_owned();
    trailing = trailing.child(
        Button::new(tr("Copy code"))
            .icon(&catalog::COPY)
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut UiState, tx: &mut Tx| {
                fx::trigger_kinetic_wake();
                tx.copy(code_for_btn.clone());
                s.toast(
                    tr_owned(s.cfg.general.language, "Copied code to clipboard"),
                    Some(code_for_btn.clone()),
                );
            })
            .build(k)
            .key(spec.copy_code_key),
    );

    if let (Some(addr), Some(addr_key)) = (spec.address, spec.copy_address_key) {
        let addr_copy = addr.to_owned();
        trailing = trailing.child(
            Button::new(tr("Copy address"))
                .icon(&catalog::COPY)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut UiState, tx: &mut Tx| {
                    tx.copy(addr_copy.clone());
                    s.toast(
                        tr_owned(s.cfg.general.language, "Copied to clipboard"),
                        Some(addr_copy.clone()),
                    );
                })
                .build(k)
                .key(addr_key),
        );
    }

    let header = hrow()
        .key(format!("{prefix}-header"))
        .w_full()
        .gap(12.0)
        .center_y()
        .flex_wrap()
        .child(
            hrow()
                .gap(12.0)
                .center_y()
                .grow(1.0)
                .min_w(200.0)
                .child(device_badge)
                .child(title_block),
        )
        .child(trailing);

    // Sculpted 4 + 4 keycap strip (clicking the keycaps directly copies the code too).
    let chars: Vec<char> = spec
        .code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let code_for_deck = spec.code.to_owned();
    let mut deck = hrow()
        .key(format!("{prefix}-keycaps"))
        .w_full()
        .py(4.0)
        .gap(7.0)
        .center_y()
        .justify_center()
        .flex_wrap()
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{}: {}", tr("Pairing code"), spec.code))
        .on_press(move |s: &mut UiState, tx: &mut Tx| {
            fx::trigger_kinetic_wake();
            tx.copy(code_for_deck.clone());
            s.toast(
                tr_owned(s.cfg.general.language, "Copied code to clipboard"),
                Some(code_for_deck.clone()),
            );
        });

    if chars.len() == 8 {
        for (i, ch) in chars[..4].iter().copied().enumerate() {
            deck = deck.child(render_code_keycap(
                i,
                8,
                ch,
                accent,
                accent_secondary,
                look.dark,
                k,
            ));
        }
        deck = deck.child(
            col()
                .key(format!("{prefix}-dash"))
                .w(18.0)
                .h(56.0)
                .items_center()
                .justify_center()
                .a11y_hidden()
                .child(look.spark(
                    el().w(10.0).h(2.5).radius(1.25).fill(accent.alpha(0.82)),
                    accent,
                )),
        );
        for (offset, ch) in chars[4..].iter().copied().enumerate() {
            deck = deck.child(render_code_keycap(
                4 + offset,
                8,
                ch,
                accent,
                accent_secondary,
                look.dark,
                k,
            ));
        }
    } else {
        deck = deck.child(
            text(spec.code.to_owned())
                .font(TextStyle::new(26.0, 740.0).mono().lh(34.0))
                .color(k.c.text_strong),
        );
    }

    let mut content = col()
        .w_full()
        .px(20.0)
        .pt(18.0)
        .pb(16.0)
        .gap(14.0)
        .child(header)
        .child(deck);

    if let Some(addr) = spec.address.filter(|a| !a.is_empty()) {
        content = content.child(
            hrow()
                .key(format!("{prefix}-address-pill"))
                .w_full()
                .px(12.0)
                .py(7.0)
                .gap(8.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_02.alpha(if look.dark { 0.65 } else { 0.82 }))
                .border(1.0, k.c.border_weak)
                .child(
                    icon(&catalog::NETWORK, 13.5)
                        .color(k.c.icon_muted)
                        .a11y_hidden(),
                )
                .child(
                    text(format!("{}: {addr}", tr("Gateway address")))
                        .font(k.ty.mono)
                        .color(k.c.text_muted)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }

    if let Some((rem_ms, true)) = spec.remaining {
        let pct = (rem_ms as f32 / PAIRING_CODE_TTL_MS).clamp(0.03, 1.0);
        let urgent = rem_ms < 60_000;
        let bar_a = if urgent { k.c.warning.fg } else { accent };
        let bar_b = if urgent {
            k.c.warning.fg.alpha(0.75)
        } else {
            accent_secondary
        };
        let mut bar_row = hrow()
            .key(format!("{prefix}-progress"))
            .w_full()
            .h(3.5)
            .radius(1.75)
            .clip_rounded(1.75)
            .fill(k.c.border_weak.alpha(if look.dark { 0.34 } else { 0.48 }))
            .a11y_hidden()
            .child(
                el().h_full()
                    .grow(pct)
                    .radius(1.75)
                    .linear_gradient(std::f32::consts::FRAC_PI_2, [(0.0, bar_a), (1.0, bar_b)]),
            );
        if pct < 0.999 {
            bar_row = bar_row.child(el().h_full().grow(1.0 - pct));
        }
        content = content.child(bar_row);
    }

    pairing_stage_shell(s, k, prefix, true, content)
}

fn qr_corner_reticles(accent: Color) -> [El; 4] {
    let arm = 12.0;
    let thick = 2.0;
    [
        // Top-left
        el().pin(Some(4.0), None, Some(4.0), None)
            .size(arm, arm)
            .a11y_hidden()
            .child(
                el().pin(Some(0.0), None, Some(0.0), None)
                    .size(arm, thick)
                    .radius(1.0)
                    .fill(accent),
            )
            .child(
                el().pin(Some(0.0), None, Some(0.0), None)
                    .size(thick, arm)
                    .radius(1.0)
                    .fill(accent),
            ),
        // Top-right
        el().pin(Some(4.0), Some(4.0), None, None)
            .size(arm, arm)
            .a11y_hidden()
            .child(
                el().pin(Some(0.0), Some(0.0), None, None)
                    .size(arm, thick)
                    .radius(1.0)
                    .fill(accent),
            )
            .child(
                el().pin(Some(0.0), Some(0.0), None, None)
                    .size(thick, arm)
                    .radius(1.0)
                    .fill(accent),
            ),
        // Bottom-left
        el().pin(None, None, Some(4.0), Some(4.0))
            .size(arm, arm)
            .a11y_hidden()
            .child(
                el().pin(None, None, Some(0.0), Some(0.0))
                    .size(arm, thick)
                    .radius(1.0)
                    .fill(accent),
            )
            .child(
                el().pin(None, None, Some(0.0), Some(0.0))
                    .size(thick, arm)
                    .radius(1.0)
                    .fill(accent),
            ),
        // Bottom-right
        el().pin(None, Some(4.0), None, Some(4.0))
            .size(arm, arm)
            .a11y_hidden()
            .child(
                el().pin(None, Some(0.0), None, Some(0.0))
                    .size(arm, thick)
                    .radius(1.0)
                    .fill(accent),
            )
            .child(
                el().pin(None, Some(0.0), None, Some(0.0))
                    .size(thick, arm)
                    .radius(1.0)
                    .fill(accent),
            ),
    ]
}

fn render_qr_stage(s: &UiState, k: &Kit, invite: &Invite, prefix: &str) -> El {
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);
    let look = s.look();
    let [accent, _, _] = look.highlight_colors(k);

    let mut qr_pedestal = el()
        .key(format!("{prefix}-qr-pedestal"))
        .px(12.0)
        .py(12.0)
        .radius(k.radius.lg)
        .fill(Color::WHITE)
        .border(1.5, accent.alpha(if look.dark { 0.44 } else { 0.28 }))
        .box_shadow(Shadow {
            x: 0.0,
            y: 6.0,
            blur: 18.0,
            spread: -4.0,
            color: k.c.black.alpha(if look.dark { 0.40 } else { 0.10 }),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 16.0,
            spread: 0.0,
            color: accent.alpha(if look.dark { 0.22 } else { 0.10 }),
            inset: false,
        })
        .child(invite.qr_view());
    for reticle in qr_corner_reticles(accent.alpha(0.85)) {
        qr_pedestal = qr_pedestal.child(reticle);
    }

    let ready_dot = look.spark(
        el().size(6.5, 6.5)
            .radius(3.25)
            .fill(k.c.success.fg)
            .a11y_hidden(),
        k.c.success.fg,
    );
    let ready_badge = hrow()
        .key(format!("{prefix}-ready-chip"))
        .px(9.0)
        .py(3.5)
        .gap(6.0)
        .center_y()
        .radius(999.0)
        .fill(accent.alpha(if look.dark { 0.16 } else { 0.10 }))
        .border(1.0, accent.alpha(if look.dark { 0.30 } else { 0.22 }))
        .child(ready_dot)
        .child(
            icon(&catalog::PAIR_SCAN, 13.5)
                .color(k.c.text_accent)
                .a11y_hidden(),
        )
        .child(
            text(tr("This computer is ready to pair."))
                .font(k.ty.small_medium)
                .color(k.c.text_accent),
        );

    let addr_for_copy = invite.address.clone();
    let address_console = hrow()
        .key(format!("{prefix}-address-console"))
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .fill(k.c.layer_02.alpha(if look.dark { 0.72 } else { 0.88 }))
        .border(1.0, k.c.border_weak)
        .child(
            icon(&catalog::NETWORK, 14.5)
                .color(k.c.icon_muted)
                .a11y_hidden(),
        )
        .child(
            text(invite.address.clone())
                .font(k.ty.mono)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .min_w(140.0),
        )
        .child(
            Button::new(tr("Copy address"))
                .icon(&catalog::COPY)
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState, tx: &mut Tx| {
                    tx.copy(addr_for_copy.clone());
                    s.toast(
                        tr_owned(s.cfg.general.language, "Copied to clipboard"),
                        Some(addr_for_copy.clone()),
                    );
                })
                .build(k)
                .key(format!("{prefix}-copy-address")),
        );

    let details = col()
        .grow(1.0)
        .min_w(220.0)
        .gap(11.0)
        .items_start()
        .child(ready_badge)
        .child(
            text(tr(
                "Scan with Muqun, or enter this address on the other computer.",
            ))
            .font(k.ty.ui)
            .color(k.c.text_base)
            .wrap()
            .w_full(),
        )
        .child(address_console);

    let body = hrow()
        .w_full()
        .px(20.0)
        .py(18.0)
        .gap(22.0)
        .center_y()
        .flex_wrap()
        .child(qr_pedestal)
        .child(details);

    pairing_stage_shell(s, k, prefix, false, body)
}

pub(crate) fn render_invite_panel(s: &UiState, k: &Kit, panel: &InvitePanel, prefix: &str) -> El {
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);
    let now = now_ms();
    match &panel.snapshot {
        Some(invite) => {
            if let Some(code) = invite.pending.as_ref().filter(|c| c.expires_ms > now) {
                let rem_ms = code.expires_ms.saturating_sub(now);
                render_code_stage(
                    s,
                    k,
                    CodeStageSpec {
                        key_prefix: prefix,
                        title: &code.name,
                        subtitle: tr("Enter this code on the requesting device."),
                        code: &code.code,
                        remaining: Some((rem_ms, true)),
                        address: None,
                        copy_code_key: format!("{prefix}-copy-code"),
                        copy_address_key: None,
                    },
                )
            } else {
                render_qr_stage(s, k, invite, prefix)
            }
        }
        None => {
            let look = s.look();
            let [accent, _, _] = look.highlight_colors(k);
            let inner = if panel.loading {
                hrow()
                    .w_full()
                    .px(20.0)
                    .py(22.0)
                    .gap(10.0)
                    .center_y()
                    .justify_center()
                    .child(Loader::new().size(15.0).color(accent).build(k))
                    .child(text(tr("Loading…")).font(k.ty.ui).color(k.c.text_muted))
            } else {
                hrow()
                    .w_full()
                    .px(20.0)
                    .py(20.0)
                    .gap(10.0)
                    .center_y()
                    .child(
                        icon(&catalog::WARNING, 15.0)
                            .color(k.c.danger.fg)
                            .a11y_hidden(),
                    )
                    .child(
                        text(tr("Could not load pairing information"))
                            .font(k.ty.ui)
                            .color(k.c.danger.fg)
                            .wrap(),
                    )
            };
            pairing_stage_shell(s, k, prefix, false, inner)
        }
    }
}

pub(super) fn group(s: &UiState, k: &Kit) -> El {
    let lang = s.cfg.general.language;
    let tr = |key| tr_ref(lang, key);
    let look = s.look();
    let [accent, _, _] = look.highlight_colors(k);
    let actions = hrow()
        .gap(8.0)
        .flex_wrap()
        .child(
            button(tr("Refresh"))
                .disabled(s.local_pairings == List::Loading || s.local_revoke.pending())
                .on_press(UiState::refresh_local_pairings)
                .build(k),
        )
        .child(
            button(tr(if s.local_invite.is_some() {
                "Close"
            } else {
                "Pair a device"
            }))
            .on_press(UiState::toggle_local_invite)
            .build(k)
            .key("local-invite-toggle"),
        );
    let status = match &s.local_pairings {
        List::Unavailable => "Local Gateway unavailable",
        List::Failed => "Could not load paired devices",
        List::Idle | List::Loading => "Loading…",
        List::Ready(devices) if devices.is_empty() => "No devices paired to this computer",
        List::Ready(_) => "",
    };
    let now = now_ms();
    let rows = if let List::Ready(devices) = &s.local_pairings {
        devices
            .iter()
            .map(|d| {
                let is_gateway = d.kind.as_deref() == Some("gateway");
                let kind = tr(if is_gateway { "Gateway" } else { "App" });
                let active_now = d
                    .last_seen_unix_ms
                    .is_some_and(|t| t > 0 && now.saturating_sub(t) <= 120_000);
                let seen = d
                    .last_seen_unix_ms
                    .filter(|t| *t > 0)
                    .map(|t| format!("{} · {}", tr("Last seen"), ago(t, now, lang)))
                    .unwrap_or_default();
                let detail = if seen.is_empty() {
                    kind.to_owned()
                } else {
                    format!("{kind} · {seen}")
                };
                let glyph = if is_gateway {
                    &catalog::COMPUTER
                } else {
                    &catalog::PHONE
                };
                let badge_tint = if active_now { accent } else { k.c.icon_muted };
                let mut icon_badge = el()
                    .size(34.0, 34.0)
                    .radius(k.radius.md)
                    .fill(
                        k.c.layer_02
                            .alpha(if look.dark { 0.72 } else { 0.88 })
                            .mix(badge_tint, if active_now { 0.12 } else { 0.0 }),
                    )
                    .border(
                        1.0,
                        if active_now {
                            accent.alpha(if look.dark { 0.30 } else { 0.20 })
                        } else {
                            k.c.border_weak
                        },
                    )
                    .center()
                    .child(
                        icon(glyph, 15.5)
                            .color(if active_now { accent } else { k.c.icon_muted })
                            .a11y_hidden(),
                    );
                if active_now {
                    icon_badge = icon_badge.child(
                        el().pin(None, Some(-2.0), None, Some(-2.0))
                            .size(8.0, 8.0)
                            .radius(4.0)
                            .fill(k.c.success.fg)
                            .border(1.5, k.c.layer_01.alpha(1.0))
                            .a11y_hidden(),
                    );
                }
                let lhs = hrow()
                    .gap(12.0)
                    .center_y()
                    .grow(1.0)
                    .shrink()
                    .min_w(180.0)
                    .child(icon_badge)
                    .child(settings_label(k, &d.name, &detail));
                row_with(
                    k,
                    &format!("local-client-{}", d.id),
                    lhs,
                    super::revoke_device::control(s, k, &d.id),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut rows = if status.is_empty() {
        rows
    } else {
        vec![el()
            .py(10.0)
            .child(text(tr(status)).font(k.ty.ui).color(k.c.text_muted))]
    };
    if let Some(panel) = &s.local_invite {
        rows.insert(0, render_invite_panel(s, k, panel, "local-invite-stage"));
    }
    let _ = spacer;
    group_action(
        k,
        "local-paired-devices",
        tr("Devices paired to this computer"),
        actions,
        rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_pairing_stays_in_settings_and_an_old_response_cannot_reopen_it() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let mut layer = Vec::new();
            let page = super::super::view(s, &Kit::neutral(true), &mut layer);
            rune_kit::root(page, layer)
        }
        let (send, mut recv) = crate::model::commands::channel();
        let mut s = UiState::new(send);
        s.mode = crate::ui::Mode::Settings;
        s.settings_tab = crate::ui::SettingsTab::Computers;
        let mut rt = rune::Runtime::new(s, view, (1080.0, 800.0), rune::Env::new(true, 1.0));
        for step in 0..2 {
            for frame in 0..15 {
                rt.frame((step * 15 + frame) as f64 / 60.0);
            }
            let (x, y) = rt.find("local-invite-toggle").unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
        }
        rt.frame(0.6);
        let id = std::iter::from_fn(|| recv.try_recv().ok())
            .find_map(|cmd| match cmd {
                Command::ReadLocalInvite(id) => Some(id),
                _ => None,
            })
            .expect("the settings button queried this Gateway");
        assert!(rt.state.local_invite.is_none());
        rt.state.receive_local_invite(id, None);
        assert!(rt.state.local_invite.is_none());
        assert_eq!(rt.state.mode, crate::ui::Mode::Settings);
        assert!(rt.state.term.tabs.is_empty());
    }

    #[test]
    fn pending_code_stage_renders_high_contrast_keycaps_in_light_mode_and_copies_to_clipboard() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let k = Kit::neutral(false);
            group(s, &k)
        }
        let (send, _recv) = crate::model::commands::channel();
        let mut s = UiState::new(send);
        s.cfg.appearance.scheme = crate::config::Scheme::Light;
        s.dark = false;
        s.local_pairings = List::Ready(vec![]);
        s.local_invite = Some(InvitePanel {
            id: 7,
            loading: false,
            next_read: Instant::now() + Duration::from_secs(1),
            snapshot: Some(Invite::for_test(
                "http://192.168.1.20:9800",
                Some(crate::platform::pairing_invite::Code {
                    name: "E".into(),
                    code: "DK25-F9QH".into(),
                    expires_ms: now_ms() + 240_000,
                }),
            )),
        });

        let clipboard = rune::clipboard::memory();
        let mut rt = rune::Runtime::new(s, view, (920.0, 520.0), rune::Env::new(false, 1.0));
        rt.use_clipboard(&clipboard);
        for frame in 0..8 {
            rt.frame(frame as f64 / 60.0);
        }

        // Verify all 8 keycaps render and no text node defaults to pure white on a light theme.
        for idx in 0..8 {
            assert!(
                rt.find(&format!("pair-stage-cap-{idx}")).is_some(),
                "expected keycap {idx} in pairing stage"
            );
        }
        for node in rt.elements() {
            if let Some(txt) = node.text.as_deref() {
                if !txt.trim().is_empty() {
                    let ink = node
                        .text_color
                        .expect("every text node must carry text_color");
                    assert!(
                        ink.luminance() < 0.72,
                        "light-mode text '{txt}' must remain dark/legible, got {:?}",
                        ink
                    );
                }
            }
        }

        // Clicking the Copy code button copies the exact formatted code to the clipboard.
        let (cx, cy) = rt
            .find("local-invite-stage-copy-code")
            .expect("copy code button");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.2);
        assert_eq!(
            clipboard.text().as_deref().map(String::as_str),
            Some("DK25-F9QH")
        );
    }

    #[test]
    fn qr_stage_renders_legible_light_mode_copy_and_copies_gateway_address() {
        fn view(s: &UiState, _: &mut rune::Cx<UiState>) -> El {
            let k = Kit::neutral(false);
            group(s, &k)
        }
        let (send, _recv) = crate::model::commands::channel();
        let mut s = UiState::new(send);
        s.cfg.appearance.scheme = crate::config::Scheme::Light;
        s.dark = false;
        s.local_pairings = List::Ready(vec![]);
        s.local_invite = Some(InvitePanel {
            id: 8,
            loading: false,
            next_read: Instant::now() + Duration::from_secs(2),
            snapshot: Some(Invite::for_test("http://100.64.0.10:9800", None)),
        });

        let clipboard = rune::clipboard::memory();
        let mut rt = rune::Runtime::new(s, view, (920.0, 520.0), rune::Env::new(false, 1.0));
        rt.use_clipboard(&clipboard);
        for frame in 0..8 {
            rt.frame(frame as f64 / 60.0);
        }

        assert!(rt.find("local-pairing-qr").is_some());
        for node in rt.elements() {
            if let Some(txt) = node.text.as_deref() {
                if !txt.trim().is_empty() {
                    let ink = node
                        .text_color
                        .expect("every text node must carry text_color");
                    assert!(
                        ink.luminance() < 0.72,
                        "light-mode QR stage text '{txt}' must remain dark/legible, got {:?}",
                        ink
                    );
                }
            }
        }

        let (ax, ay) = rt
            .find("local-invite-stage-copy-address")
            .expect("copy address button");
        rt.pointer_down(ax, ay);
        rt.pointer_up(ax, ay);
        rt.frame(0.2);
        assert_eq!(
            clipboard.text().as_deref().map(String::as_str),
            Some("http://100.64.0.10:9800")
        );
    }
}
