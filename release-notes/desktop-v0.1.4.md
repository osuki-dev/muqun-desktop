# Muqun Desktop v0.1.4

Muqun Desktop v0.1.4 introduces plugin MCP provider capabilities with bundled `@muqun/plugin-freefall` (computer-use) and `@muqun/plugin-simfarm` (60fps E2EE mobile simulator/emulator streaming), native Markdown LaTeX math and Mermaid diagram rendering with CJK font fallback, unified `0%`–`100%` window transparency, clickable `$skill` pills, and Shepherd orchestration polish.

## Highlights

### Plugin MCP capabilities, Freefall & Simfarm

- **Scoped plugin MCP providers (`contributes.mcp`).** Enabled Desktop plugins with `"mcp.provider"` permission can now register local stdio MCP servers (`local_only` or `tasks` scope) into the local Muqun Gateway's Unified MCP Hub and unregister automatically when disabled or removed. `@muqun/desktop` ships zero-dependency `defineMcpServer` and `runMcpServer` helpers with `ImageContent` and SEP-2640 skill playbook support.
- **Bundled `@muqun/plugin-freefall` & `@muqun/plugin-simfarm`.** Includes first-party `@muqun/plugin-freefall` for native desktop window observation and guarded input automation, and `@muqun/plugin-simfarm` for 60fps E2EE iOS Simulator & Android Emulator streaming with one-click remote startup, portrait float sizing, dock-to-tile tab dragging, and MCP automation tools.

### Native Markdown math & Mermaid, `0%` transparency & `$skill` pills

- **Native LaTeX math & Mermaid diagrams.** Upgrades Rune to render inline (`$...$`) and display (`$$...$$`) LaTeX math formulas and `mermaid` fenced diagrams natively without external WebView plugins, complete with theme-tinted math ink/surfaces and automatic system CJK fallback font discovery across macOS, Windows, and Linux.
- **Unified `0%`–`100%` window transparency & contrast.** Lowers the configurable window opacity floor to `0%` with automatic theme-adaptive text scrims, translucent transient menus (`@`, `/`, command palette), borderless zoomed image headers at `100%` initial scale, and remote peer image previews.
- **Clickable `$skill` pills & clean empty-session timelines.** Skill invocations (`$skill`) and skill tool cards collapse raw `SKILL.md` dumps into accent-highlighted pills that open `SKILL.md` directly in the built-in file viewer. Brand-new and exhausted sessions render the clean empty state without a spurious `Load earlier messages` button.

### Named Bots, provider-scoped usage & Shepherd orchestration

- **Live Named Bot workspace tracking & per-session history.** Named Bots automatically reflect live workspace and non-Git folder changes in the composer bar (`📁`), preserve Bot history across agent switches, support interactive `cwd` moves and busy-turn model switch deferral, keep per-session prompt history with attached images, and protect active composer typing against remote draft write-backs.
- **Provider-aware Fireworks Nexus usage & compact notifications.** Filters context-sheet account limit buckets to the selected model's provider family (including unified Fireworks Nexus quotas) while keeping all enabled agents selectable in `@` mentions, and trims Desktop notification tracking to compact `<= 2 KiB` per-session turn summaries.
- **Accurate Shepherd failure banner & 1-click `Skip all`.** Orchestration banners report authoritative active item failure counts (excluding historical non-zero commands and superseded sub-tasks), support pinning and folded header actions, and offer a one-click **Skip all** action when multiple Bot items fail simultaneously.

## Compatibility and upgrade

- **Compatibility:** Pairs best with Muqun Gateway `v0.14.4` (bundled `herdr-core` `0.1.23` on macOS and Linux; native Win32 ConPTY on Windows) and remains compatible with earlier `v0.14.x` Gateways and the official Muqun mobile App on Google Play and iOS.
- **Upgrade:**
  - **macOS & Linux:** Run `curl -fsSL https://muqun.dev/desktop.sh | sh`, or update from the in-app update card, then relaunch Muqun Desktop.
  - **Windows (PowerShell):** Run `irm https://muqun.dev/desktop.ps1 | iex` and launch **Muqun** from your Desktop or Start Menu.
  - Existing paired computers, custom themes, plugins, and unsent drafts are preserved automatically with no manual migration required.
