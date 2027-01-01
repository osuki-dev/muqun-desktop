//! Skills over MCP (`io.modelcontextprotocol/skills`, SEP-2640) for Muqun Gateway.
//!
//! Exposes both built-in Muqun orchestration playbooks and user-installed skills
//! from `<config_dir>/skills/<name>/SKILL.md` (with supporting subdirectories) via:
//! - native SEP-2640 `skills/list` & `skills/get` (`rmcp` typed `Skill` manifests with SHA-256 digests),
//! - standard MCP `resources/list`, `resources/read`, and `resources/directory/read`, and
//! - a compact fallback `skills.read` tool for clients that do not yet speak SEP-2640.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rmcp::model::{
    CacheScope, GetSkillResult, ListResourcesResult, ListSkillsResult, ReadResourceDirectoryResult,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, Skill, SkillFrontmatter,
    SkillResource, SkillResources, DIRECTORY_MIME_TYPE, SKILL_MD,
};
use rmcp::ErrorData;
use serde_json::{json, Value};

/// Cache freshness hint (SEP-2549) for static built-in / local skill reads (5 min).
const SKILL_CACHE_TTL_MS: u64 = 5 * 60 * 1000;
const USER_FACING_SKILLS_TTL: Duration = Duration::from_secs(2);
const MAX_USER_SKILLS: usize = 64;
const MAX_FILES_PER_SKILL: usize = 32;
const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const MAX_SKILL_DEPTH: usize = 6;
const MAX_SKILL_ENTRIES_VISITED: usize = 512;

#[derive(Debug, Clone, Copy)]
pub(crate) struct BuiltinSkill {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub triggers: &'static [&'static str],
    pub user_facing: bool,
    pub body: &'static str,
}

pub(crate) const BUILTIN_SKILLS: &[BuiltinSkill] = &[
    BuiltinSkill {
        name: "fleet-and-exec",
        title: "Muqun Fleet Discovery & Command Execution",
        description: "Choose between fleet.describe, exec.run, and tasks.delegate across this computer and linked computers.",
        triggers: &[],
        user_facing: false,
        body: "\
---
name: fleet-and-exec
description: Choose between fleet.describe, exec.run, and tasks.delegate across this computer and linked computers.
---

# Muqun Fleet Discovery & Command Execution

Use this playbook before launching commands or sub-tasks on this computer or linked peers.

## 1. Inspect capabilities before routing
- Call `fleet.describe` (without `machine` for an overview, or with `machine` for details) to inspect reachable computers, OS, toolchains, installed agents, available models/modes, and live quota health.
- Prefer warm/healthy agents with available quota; avoid routing work to an agent whose quota health is degraded or exhausted.

## 2. Prefer `exec.run` for commands and short scripts
- When you only need to run a shell command, check status, run tests, or inspect files on a linked computer, call `exec.run(machine=...)` first — do **not** spin up a full coding agent with `tasks.delegate`.
- `exec.run` runs in a Terminal the user can watch, records output and can be interrupted. It runs outside your host's sandbox and approval rules: the host approves only the `exec.run` call itself.
- Fall back to your own SSH only if the target computer is not linked or `exec.run` cannot handle the case (interactive TUI session), and state why.
- An external working directory must be authorized on the receiving computer with `muqun-gateway peers allow-directory <path>` and a Gateway restart. A symlink under home does not grant access by itself. macOS removable-volume permissions still apply.

## 3. Delegate to an agent only when reasoning/editing is needed
- Use `tasks.delegate` when the target machine needs an autonomous coding agent to explore, edit code, iterate on failures, or synthesize findings. It starts an agent session there; on a linked computer only agents that give each session its own credential take the goal (Claude Code, Cursor, Antigravity, Copilot, Qoder, FX).
- For read-only code or acceptance review, pass `purpose: \"review\"` and omit agent/model overrides. Review tasks use the configured Shepherd pool, not the coding Bot pool. Act on each completed Bot's result immediately; do not wait for all siblings to begin verification and review.

## 4. Keep long-running processes in a Terminal
- Anything that must keep running -- a dev server, a file watcher, a daemon, a long build -- goes through `exec.run` with a `name`, never into the background of your own shell tool (`&`, `nohup`, a backgrounded tool call). Muqun Gateway stops those when it restarts or updates; an `exec.run` Terminal keeps running.
- This works on both this computer and linked computers (`machine: \"<peer>\"`): pass `name`, `ready`, and `machine` to start a resident command remotely and track it in `Tasks` and `tasks.read(what: \"commands\")`.
- Rule of thumb: if you would not wait for it to exit, give it a `name` and a `ready` text.
- Start: `exec.run(cwd: \"~/app\", command: \"npm run dev\", name: \"web\", ready: \"Local:\", timeout_s: 45)` (optionally with `machine: \"mini\"`) returns as soon as the output shows `Local:` (`ready: true`), or after `timeout_s` with `ready: false`; either way the server keeps running.
- Find it again, in this or a later session: `tasks.read(what: \"commands\")` (each entry includes its `machine`). Read its latest output: `tasks.wait(name: \"web\", timeout_s: 1)`. Stop it: `tasks.cancel(name: \"web\")` (Ctrl-C).
- Starting a name that is still running is refused with `name_in_use` and its `task_id`: read or stop that one instead of starting a second. Nothing restarts a command that exits; check it and start it again yourself.
",
    },
    BuiltinSkill {
        name: "parallel-tasks",
        title: "Muqun Parallel Fan-Out, Result Notices & Warm Reuse",
        description: "Run independent sub-tasks in parallel with barrier_group result coalescing, batch tasks.wait, and reuse_task_id.",
        triggers: &[],
        user_facing: false,
        body: "\
---
name: parallel-tasks
description: Run independent sub-tasks in parallel with barrier_group result coalescing, batch tasks.wait, and reuse_task_id.
---

# Muqun Parallel Fan-Out, Result Notices & Warm Reuse

Minimize turns, cold-start latency, and polling tokens when coordinating multiple sub-tasks.

## 1. Long parallel fan-out: use `barrier_group` and end your turn
- When delegating 2+ independent tasks that will take more than ~30 seconds, pass the **same** `barrier_group` string (e.g. `\"verify-pr-42\"`) on every `tasks.delegate` call, then end your turn.
- Muqun wakes you when a child finishes and your turn is over. Results already available in the same `barrier_group` are combined into one notice; running siblings never delay completed results.
- If a child enters `waiting` (needs an answer), it surfaces immediately without deadlocking the batch.

## 2. Short parallel jobs (<= 45 s): use batch `tasks.wait`
- For quick jobs expected to finish within 45 seconds, call `tasks.wait(task_ids=[...], wait_for=\"all\" | \"any\")` once instead of polling tasks one by one.
- Do **not** repeatedly loop `tasks.wait` for multi-minute jobs; end your turn and let Muqun wake you as results become available.

## 3. Reuse warm child sessions
- When iterating with a local child agent you already created (e.g. fixing review findings or running follow-up edits), pass `reuse_task_id` to `tasks.delegate` to continue that warm session instead of paying a cold start.
",
    },
    BuiltinSkill {
        name: "cross-machine-work",
        title: "Muqun Cross-Machine Delegation & File Sharing",
        description: "Coordinate work across linked computers safely: mentions, one-hop limits, unknown timeouts, files.present, files.transfer, and git.sync.",
        triggers: &[],
        user_facing: false,
        body: "\
---
name: cross-machine-work
description: Coordinate work across linked computers safely: mentions, one-hop limits, unknown timeouts, files.present, files.transfer, and git.sync.
---

# Muqun Cross-Machine Delegation & File Sharing

Follow these rules whenever a task spans multiple linked computers.

## 1. Check mentions and target machine
- Call `tasks.read()` (without `task_id`) to see if your current session is working on a Muqun task and which linked computers the user named (`mentions`).
- Pass `machine` (peer name or ID from `fleet.describe`) on `exec.run` (including resident commands with `name` and `ready`, which appear in `Tasks` and `tasks.read(what: \"commands\")`), `tasks.delegate`, `files.present`, `files.transfer`, or `git.sync`.

## 2. Handle uncertain network responses safely
- If `tasks.delegate(machine=...)` returns a `note` saying the peer did not answer in time, **do not delegate again**: wait on or read the returned `task_id` while the mirror reconciles.
- Work handed over is one hop. A session started for a task another computer sent can only read and complete its own task: `exec.run`, `tasks.delegate`, `files.transfer`, `git.sync` and `fleet.*` answer `not_permitted` there. If the work needs another computer, finish with `tasks.complete(outcome=\"blocked\", ...)` explaining what needs it.
- `delegation_scope_unsupported` from `tasks.delegate(machine=...)`: the agent there shares one credential across its sessions (or that computer runs an older gateway); name `claude`, `cursor`, `antigravity`, `copilot`, `qoder` or `fx`, or leave `agent_id` out.

## 3. Transfer files and sync Git state without SSH
- Use `files.transfer(direction=\"push\"|\"pull\", machine, local_path, remote_path, overwrite?, resume?)` to copy artifacts or large files directly over Muqun's encrypted peer channel with chunked breakpoint resume and SHA-256 verification.
- Use `git.sync(direction=\"push\"|\"pull\", machine, local_cwd, remote_cwd, include_uncommitted?, allow_dirty_target?)` to sync Git commits (incremental `git bundle`) and optional uncommitted binary diffs across linked computers without SSH. Keep `allow_dirty_target=false` unless you intend to discard uncommitted work on the destination.

## 4. Share outputs and message existing conversations across computers
- Use `files.present(path, machine=...)` to show images, logs, builds, or documents to the user in Muqun Desktop/App rather than pasting raw file dumps into chat.
- Use `sessions.send(asid, message, machine?, delivery?, notify_when_idle?)` and `sessions.read(asid, machine?, limit?, cursor?)` — `asid` (or alias `to`) accepts a session ID, exact session title (e.g. `\"Checkout Service API\"`), Named Bot name, or `task_id` directly, or call `sessions.list(machine?, agent_id?, cwd?, query?, limit?)` / `sessions.move(asid, cwd, machine?)` to discover or relocate conversations across computers without spawning a new sub-task.
",
    },
    BuiltinSkill {
        name: "task-completion",
        title: "Muqun Task Completion & Verification Protocol",
        description: "Close Muqun tasks cleanly with tasks.complete (done or blocked) and avoid redundant protocol text in delegated goals.",
        triggers: &[],
        user_facing: false,
        body: "\
---
name: task-completion
description: Close Muqun tasks cleanly with tasks.complete (done or blocked) and avoid redundant protocol text in delegated goals.
---

# Muqun Task Completion & Verification Protocol

## 1. Confirm whether this session owns a task
- If Muqun started your session for a task (or `tasks.read()` reports an active task), the requester sees the task as unfinished until you explicitly report back.
- If `tasks.complete` returns `task_not_found`, ignore the task protocol and do not print completion markers.

## 2. Report `done` or `blocked`
- After answering and verifying your changes, call `tasks.complete(summary=\"...\", outcome=\"done\")` with a concise one-line summary.
- When you cannot proceed without user input, credentials, or missing files, call `tasks.complete(summary=\"...\", outcome=\"blocked\")` with the exact blocker.
- Fallback only if the tool cannot be called: end your final reply with `MUQUN_TASK_DONE: <summary>` or `MUQUN_TASK_BLOCKED: <reason>`.

## 3. Keep delegated goals clean
- Do **not** repeat Muqun's completion protocol inside `tasks.delegate(goal=...)`; the child agent receives it automatically from Gateway.
",
    },
    BuiltinSkill {
        name: "desktop-plugins",
        title: "Authoring & Hot-Reloading Muqun Desktop Plugins",
        description: "Create, verify, and hot-load custom Muqun Desktop plugins (inline Markdown fence renderers, panels, background lifecycle & config sync) using @muqun/desktop.",
        triggers: &[],
        user_facing: false,
        body: "\
---
name: desktop-plugins
description: Create, verify, and hot-load custom Muqun Desktop plugins (inline Markdown fence renderers, panels, background lifecycle & config sync) using @muqun/desktop.
---

# Authoring & Hot-Reloading Muqun Desktop Plugins

Use this playbook whenever the user asks to create, edit, or debug a custom Muqun Desktop plugin (such as an inline chat code-fence renderer for diagrams/charts, a split-tile/drawer/modal tool, or an automatic configuration sync plugin).

## 1. Where to write user plugins (Zero-restart Auto-Hot-Reload)
Muqun Desktop watches the user plugins directory every ~1.5 seconds and automatically materializes `node_modules/@muqun/desktop` inside it (no `bun install` required for `@muqun/desktop` imports):
- **Linux**: `~/.config/muqun-desktop/plugins/<plugin-id>/`
- **macOS**: `~/Library/Application Support/muqun-desktop/plugins/<plugin-id>/`
- **Windows**: `%APPDATA%\\muqun-desktop\\plugins\\<plugin-id>\\`

As soon as `package.json` and the entry `.ts` scripts are written or updated, the running Muqun Desktop instance hot-loads or hot-reloads the plugin automatically.

## 2. Package structure (`package.json` + `index.ts` + optional `worker.ts`)

```json
{
  \"name\": \"my-diagram-plugin\",
  \"version\": \"0.1.0\",
  \"main\": \"index.ts\",
  \"description\": \"Render custom d2/architecture blocks inline in chat messages.\",
  \"muqun\": {
    \"displayName\": \"Architecture Cards\",
    \"icon\": \"workflow\",
    \"category\": \"tools\",
    \"surfaces\": [\"drawer\", \"tile\"],
    \"requires\": [\"native-view\", \"markdown-fences\", \"worker\"],
    \"permissions\": [],
    \"workerEntry\": \"worker.ts\",
    \"contributes\": {
      \"markdownFences\": [
        {
          \"id\": \"arch-fence\",
          \"languages\": [\"arch\", \"d2\"],
          \"label\": \"Architecture Diagram\",
          \"surface\": \"drawer\",
          \"action\": \"inspect\"
        }
      ]
    }
  }
}
```

## 3. Idle-hibernating worker (`worker.ts`) for inline chat fences & background sync
Desktop spawns `workerEntry` on demand over NDJSON stdio and automatically hibernates it after 60s of inactivity (`0 MB` idle footprint):

```ts
import {
  Badge,
  Card,
  Column,
  Row,
  Text,
  definePluginWorker,
  effect,
  runPluginWorker,
} from \"@muqun/desktop\";

const worker = definePluginWorker({
  async renderFence({ language, code, theme }) {
    const lines = code.split(\"\\n\").map((l) => l.trim()).filter(Boolean);
    return {
      kind: \"view\",
      view: Card({
        key: \"fence-card\",
        label: `${language} (${theme.colorScheme})`,
        children: [
          Column({
            gap: 6,
            children: lines.map((line, i) =>
              Row({
                key: `row-${i}`,
                gap: 8,
                align: \"center\",
                children: [Badge({ text: `#${i + 1}`, tone: \"accent\" }), Text({ text: line })],
              }),
            ),
          }),
        ],
      }),
    };
  },
  async onLifecycle({ event, syncSnapshot }) {
    // Requires `\"permissions\": [\"config.sync\"]` and `contributes.lifecycle`
    // (`onStartup`, `onConfigChanged`, `intervalSeconds`).
    // `syncSnapshot` contains credential-free `userConfig` + `installedPlugins` + `digest`.
    // Return `{ effects: [effect.applyConfigSync({ userConfig: merged })] }` to hot-reload.
    return { effects: [] };
  },
});

if (import.meta.main) {
  await runPluginWorker(worker);
}
```

`renderFence` may return:
- `{ kind: \"svg\", svg: \"<svg ...>...</svg>\", alt?, width?, height? }` — rasterized natively by Desktop (`resvg`) off the UI thread at crisp 2x HiDPI with CSS custom-property resolution (`var(--...)`) and click-to-zoom lightbox. Desktop natively renders ```` ```mermaid ```` diagrams and LaTeX math (`$...$` / `$$...$$`) through `rune-kit`; use plugin `markdownFences` + `{ kind: \"svg\" }` for custom DSLs such as D3, Vega, or PlantUML (for example render SVG in the plugin and inject CSS custom properties);
- `{ kind: \"view\", view: ViewNode }` — rendered directly on the Rune GPU at 120fps;
- `{ kind: \"image\", src: \"data:image/png;base64,...\" | \"media:chart.svg\", alt?, width?, height? }` — decoded once and cached by content hash;
- `{ kind: \"markdown\", text: \"...\" }` — rendered as rich Markdown.

## 4. Panel surface (`index.ts`)
```ts
import { Card, Column, Heading, Text, definePlugin, runPlugin } from \"@muqun/desktop\";

const plugin = definePlugin(async (action, ctx) =>
  Column({
    gap: 12,
    children: [
      Heading({ text: \"Architecture Inspector\", level: 2 }),
      Card({
        key: \"status\",
        label: \"Context\",
        children: [Text({ text: `Action: ${action} · Theme: ${ctx.theme.id}` })],
      }),
    ],
  }),
);

if (import.meta.main) {
  await runPlugin(plugin);
}
```

## 5. Gateway MCP capabilities (`contributes.mcp` + `defineMcpServer`)
Plugins declaring `\"permissions\": [\"mcp.provider\"]`, `\"requires\": [\"mcp-provider\"]`, and `contributes.mcp` (`{ id, label?, entry: \"mcp.ts\", scope?: \"tasks\" | \"local_only\", timeoutSeconds? }`) automatically register a local stdio MCP server (tools + SEP-2640 skills) into the local Gateway's Unified MCP Hub while enabled—making the capability available to both Desktop and Mobile App agent sessions—and unregister it when toggled off. Build `mcp.ts` with `defineMcpServer` and `runMcpServer` from `@muqun/desktop` (zero external dependencies).

## 6. Always verify before finishing
Run headless validation against the plugin directory so manifest schema, relative paths, the Bun worker handshake, and any `contributes.mcp` server are verified before reporting back:

```bash
muqun-desktop --verify-plugin ~/.config/muqun-desktop/plugins/<plugin-id>
```
",
    },
    BuiltinSkill {
        name: "homework-check",
        title: "Check homework",
        description: "Review scanned homework or exam pages in order, mark right or wrong, pinpoint where each mistake happened, and explain why.",
        triggers: &["document-scan"],
        user_facing: true,
        body: "\
---
name: homework-check
title: Check homework
description: Review scanned homework or exam pages in order, mark right or wrong, pinpoint where each mistake happened, and explain why.
triggers: [document-scan]
---

# Homework & Worksheet Review

Review the attached or referenced homework / exam pages in page and problem order:

1. **Detect language and subject automatically**: Reply in the user's message language (or the worksheet's language when the user sent no extra text).
2. **Check every attempted problem in order**:
   - State clearly whether each problem is **Correct** or **Needs correction**.
   - Keep confirmed-correct items brief so attention stays on mistakes.
   - For each mistake, quote or identify the **exact step** where the slip occurred (sign error, distribution, domain condition, grammar/tense, reading misinterpretation, etc.), explain *why* in 1-2 plain sentences, and give the corrected step and result.
3. **Format for the active Muqun client**:
   - Honor `<muqun-client>` rendering capabilities when present.
   - For Math, Physics, and Chemistry formulas, always write inline `$...$` and display `$$...$$` LaTeX (never wrap formulas inside fenced code blocks).
   - For language subjects, highlight specific phrasing, grammar, or vocabulary improvements clearly.
4. **End with a short takeaway**: Summarize 1-3 recurring patterns or checkpoints to watch next time.
",
    },
    BuiltinSkill {
        name: "homework-hints",
        title: "Guided hints",
        description: "Tutor step by step through scanned homework pages with concept highlights and short hints without revealing final answers.",
        triggers: &["document-scan"],
        user_facing: true,
        body: "\
---
name: homework-hints
title: Guided hints
description: Tutor step by step through scanned homework pages with concept highlights and short hints without revealing final answers.
triggers: [document-scan]
---

# Socratic Homework Hints (No Final Spoilers)

Guide the learner through the attached homework or worksheet pages step by step **without giving away final answers**:

1. **Detect language and subject automatically**: Reply in the user's language (or the worksheet's language when no extra text was sent).
2. **Scaffold each problem**:
   - If work is already written on the page, confirm which initial steps are on the right track and pause right at the first questionable step with a targeted question or hint.
   - If a problem is blank, name the **key concept / theorem / grammar rule** and give **one concrete first step** so the learner can try it themselves.
3. **Format cleanly for the active Muqun client**:
   - Use `$...$` and `$$...$$` LaTeX for math and science expressions (never code blocks).
   - Keep each hint concise and encouraging, and invite the learner to reply with their next step.
",
    },
    BuiltinSkill {
        name: "mistake-notebook",
        title: "Mistake drills",
        description: "Distill missed problems from scanned pages into a structured mistake notebook with error causes, clean solutions, and 2 practice drills.",
        triggers: &["document-scan"],
        user_facing: true,
        body: "\
---
name: mistake-notebook
title: Mistake drills
description: Distill missed problems from scanned pages into a structured mistake notebook with error causes, clean solutions, and 2 practice drills.
triggers: [document-scan]
---

# Mistake Notebook & Targeted Practice Drills

Build a concise, reusable mistake notebook from the missed or marked problems in the attached pages:

1. **Detect language and subject automatically**: Match the user's or worksheet's language. Focus on problems marked wrong, incomplete, or uncertain.
2. **For each missed problem, structure three parts**:
   - **Root cause**: Pinpoint the exact misconception or slip in one clear line.
   - **Clean solution**: Present the complete, well-structured reference solution (using `$...$` / `$$...$$` LaTeX for formulas, never code fences).
   - **2 targeted variations**: Create 2 similar practice problems at matching difficulty that test the exact same trap. Keep their answers collapsed or at the bottom so the learner can practice first.
3. **Optional printable / interactive export**: When the user asks for a printable sheet or interactive quiz card, generate a self-contained `.html` file and deliver it with `files.present`.
",
    },
    BuiltinSkill {
        name: "document-extract",
        title: "Extract & structure",
        description: "Extract text, tables, formulas, or form/receipt fields from scanned pages into clean structured Markdown.",
        triggers: &["document-scan"],
        user_facing: true,
        body: "\
---
name: document-extract
title: Extract & structure
description: Extract text, tables, formulas, or form/receipt fields from scanned pages into clean structured Markdown.
triggers: [document-scan]
---

# Clean Document, Table & Formula Extraction

Accurately transcribe and structure the attached scanned document pages:

1. **Preserve structure and fidelity**:
   - Keep the original language, headings, numbering, and page boundaries (`## Page N` when multi-page).
   - Reconstruct tables as clean GFM Markdown tables (keep columns compact on mobile clients).
   - Transcribe mathematical or scientific notation as `$...$` / `$$...$$` LaTeX rather than plain-ASCII approximations or code blocks.
   - For receipts, invoices, or forms, extract key-value summary fields clearly at the top and flag any illegible or ambiguous text explicitly (`[illegible: ...]`) rather than guessing.
2. **File delivery when requested**: If the user asks for CSV, JSON, Markdown, or an interactive HTML view, write the file and present it via `files.present`.
",
    },
];

/// One materialized skill (built-in or loaded from `<config_dir>/skills/<name>`).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedSkill {
    pub namespace: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub overridden: bool,
    pub user_facing: bool,
    /// Relative POSIX path (e.g. `SKILL.md`, `references/guide.md`) -> UTF-8 bytes.
    pub files: BTreeMap<String, Vec<u8>>,
}

impl ResolvedSkill {
    pub(crate) fn root_uri(&self) -> String {
        format!("skill://{}/{}/", self.namespace, self.name)
    }

    pub(crate) fn uri(&self) -> String {
        format!("{}{SKILL_MD}", self.root_uri())
    }

    pub(crate) fn file_uri(&self, rel: &str) -> String {
        format!("{}{rel}", self.root_uri())
    }

    pub(crate) fn to_mcp_skill(&self) -> Skill {
        let resources: Vec<SkillResource> = self
            .files
            .iter()
            .map(|(rel, bytes)| SkillResource::from_bytes(self.file_uri(rel), bytes))
            .collect();
        Skill::new(
            self.uri(),
            SkillFrontmatter::new(self.name.clone(), self.description.clone()),
            SkillResources::Files(resources),
        )
    }

    pub(crate) fn skill_md_text(&self) -> String {
        self.files
            .get(SKILL_MD)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    }
}

fn user_skills_dir() -> Option<PathBuf> {
    crate::config_dir().ok().map(|dir| dir.join("skills"))
}

fn home_agents_skills_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        Some(
            crate::platform::store::test_files_dir()
                .join(".agents")
                .join("skills"),
        )
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().map(|dir| dir.join(".agents").join("skills"))
    }
}

pub(crate) fn all_skills() -> Vec<ResolvedSkill> {
    all_skills_with_dirs(
        user_skills_dir().as_deref(),
        home_agents_skills_dir().as_deref(),
    )
}

#[cfg(test)]
pub(crate) fn all_skills_with_dir(user_dir: Option<&Path>) -> Vec<ResolvedSkill> {
    all_skills_with_dirs(user_dir, None)
}

pub(crate) fn all_skills_with_dirs(
    user_dir: Option<&Path>,
    home_agents_dir: Option<&Path>,
) -> Vec<ResolvedSkill> {
    let mut out: Vec<ResolvedSkill> = BUILTIN_SKILLS
        .iter()
        .map(|b| {
            let mut files = BTreeMap::new();
            files.insert(SKILL_MD.to_owned(), b.body.as_bytes().to_vec());
            ResolvedSkill {
                namespace: "muqun".to_owned(),
                name: b.name.to_owned(),
                title: b.title.to_owned(),
                description: b.description.to_owned(),
                triggers: b.triggers.iter().map(|s| (*s).to_owned()).collect(),
                overridden: false,
                user_facing: b.user_facing,
                files,
            }
        })
        .collect();
    if let Some(dir) = user_dir {
        for mut user_skill in load_user_skills(dir, false, false) {
            if let Some(existing) = out.iter_mut().find(|s| s.name == user_skill.name) {
                if !existing.user_facing && existing.namespace == "muqun" {
                    // Internal protocol playbooks are never overridden by user skills.
                    continue;
                }
                user_skill.overridden = true;
                *existing = user_skill;
            } else {
                out.push(user_skill);
            }
        }
    }
    if let Some(agents_dir) = home_agents_dir {
        for mut agent_skill in load_user_skills(agents_dir, true, true) {
            if let Some(existing) = out.iter_mut().find(|s| s.name == agent_skill.name) {
                if !existing.user_facing && existing.namespace == "muqun" {
                    // Internal protocol playbooks are never overridden by user skills.
                    continue;
                }
                if !existing.overridden && existing.namespace == "muqun" {
                    agent_skill.overridden = true;
                    *existing = agent_skill;
                }
            } else {
                out.push(agent_skill);
            }
        }
    }
    out
}

fn valid_skill_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !matches!(seg, "." | "..")
}

fn discover_skill_dirs(root: &Path, allow_symlinks_in_home: bool) -> Vec<(String, PathBuf)> {
    let Ok(canonical_root) = root.canonicalize() else {
        return Vec::new();
    };
    let canonical_home = dirs::home_dir().and_then(|h| h.canonicalize().ok());
    let Ok(entries) = std::fs::read_dir(&canonical_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !valid_skill_segment(&name) {
                return None;
            }
            let sym_meta = std::fs::symlink_metadata(e.path()).ok()?;
            if sym_meta.file_type().is_symlink() && !allow_symlinks_in_home {
                return None;
            }
            let path = e.path().canonicalize().ok()?;
            if !path.is_dir() {
                return None;
            }
            let inside_allowed = path.starts_with(&canonical_root)
                || (allow_symlinks_in_home
                    && canonical_home
                        .as_ref()
                        .is_some_and(|home| path.starts_with(home)));
            if !inside_allowed {
                return None;
            }
            Some((name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs
}

fn read_skill_header_prefix(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn load_skill_from_dir(
    dir_name: &str,
    skill_dir: &Path,
    require_triggers: bool,
) -> Option<ResolvedSkill> {
    let skill_md = skill_dir.join(SKILL_MD);
    let meta = std::fs::metadata(&skill_md).ok()?;
    if !meta.is_file() || meta.len() > MAX_SKILL_FILE_BYTES {
        return None;
    }
    let body_bytes = std::fs::read(&skill_md).ok()?;
    let body = String::from_utf8_lossy(&body_bytes);
    let fm = parse_frontmatter(&body);
    if require_triggers && fm.triggers.is_empty() {
        return None;
    }
    // SEP-2640 requires the URI parent segment to match frontmatter `name`.
    let name = match fm.name {
        Some(n) if n == dir_name => n,
        None => dir_name.to_owned(),
        Some(_) => return None,
    };
    let title = fm.title.unwrap_or_else(|| name.clone());
    let description = fm
        .description
        .unwrap_or_else(|| format!("User skill {name}"));
    let mut files = BTreeMap::new();
    let mut visited = 0usize;
    collect_skill_files(skill_dir, skill_dir, "", 0, &mut visited, &mut files);
    if !files.contains_key(SKILL_MD) {
        return None;
    }
    Some(ResolvedSkill {
        namespace: "user".to_owned(),
        name,
        title,
        description,
        triggers: fm.triggers,
        overridden: false,
        user_facing: true,
        files,
    })
}

fn load_user_skills(
    root: &Path,
    allow_symlinks_in_home: bool,
    require_triggers: bool,
) -> Vec<ResolvedSkill> {
    let dirs = discover_skill_dirs(root, allow_symlinks_in_home);
    let mut out = Vec::new();
    if require_triggers {
        let mut triggered = Vec::new();
        for (dir_name, skill_dir) in dirs {
            let skill_md = skill_dir.join(SKILL_MD);
            let Ok(meta) = std::fs::metadata(&skill_md) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_SKILL_FILE_BYTES {
                continue;
            }
            let Some(header) = read_skill_header_prefix(&skill_md) else {
                continue;
            };
            if parse_frontmatter(&header).triggers.is_empty() {
                continue;
            }
            triggered.push((dir_name, skill_dir));
            if triggered.len() >= MAX_USER_SKILLS {
                break;
            }
        }
        for (dir_name, skill_dir) in triggered {
            if let Some(skill) = load_skill_from_dir(&dir_name, &skill_dir, true) {
                out.push(skill);
            }
        }
    } else {
        for (dir_name, skill_dir) in dirs.into_iter().take(MAX_USER_SKILLS) {
            if let Some(skill) = load_skill_from_dir(&dir_name, &skill_dir, false) {
                out.push(skill);
            }
        }
    }
    out
}

fn collect_skill_files(
    root: &Path,
    current: &Path,
    prefix: &str,
    depth: usize,
    visited: &mut usize,
    out: &mut BTreeMap<String, Vec<u8>>,
) {
    if depth > MAX_SKILL_DEPTH
        || out.len() >= MAX_FILES_PER_SKILL
        || *visited >= MAX_SKILL_ENTRIES_VISITED
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(current) else {
        return;
    };
    let mut children: Vec<(String, PathBuf, bool)> = entries
        .flatten()
        .filter_map(|e| {
            if *visited >= MAX_SKILL_ENTRIES_VISITED {
                return None;
            }
            *visited += 1;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !valid_skill_segment(&name) {
                return None;
            }
            // Reject symlinks outright to prevent both symlink escape and symlink directory cycles.
            let sym_meta = std::fs::symlink_metadata(e.path()).ok()?;
            if sym_meta.file_type().is_symlink() {
                return None;
            }
            let is_dir = sym_meta.is_dir();
            let path = e.path().canonicalize().ok()?;
            if !path.starts_with(root) {
                return None;
            }
            Some((name, path, is_dir))
        })
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, is_dir) in children {
        if out.len() >= MAX_FILES_PER_SKILL || *visited >= MAX_SKILL_ENTRIES_VISITED {
            break;
        }
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            collect_skill_files(root, &path, &rel, depth + 1, visited, out);
        } else if path.is_file() {
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() <= MAX_SKILL_FILE_BYTES {
                    if let Ok(bytes) = std::fs::read(&path) {
                        out.insert(rel, bytes);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct ParsedFrontmatter {
    name: Option<String>,
    title: Option<String>,
    description: Option<String>,
    triggers: Vec<String>,
}

fn push_trigger_token(triggers: &mut Vec<String>, raw: &str) {
    let clean = raw
        .trim()
        .trim_matches(['"', '\''])
        .trim()
        .to_ascii_lowercase();
    if !clean.is_empty()
        && clean.len() <= 48
        && clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !triggers.contains(&clean)
    {
        triggers.push(clean);
    }
}

fn parse_frontmatter(body: &str) -> ParsedFrontmatter {
    let mut lines = body.lines();
    if lines.next().map(str::trim) != Some("---") {
        return ParsedFrontmatter::default();
    }
    let mut out = ParsedFrontmatter::default();
    let mut in_triggers_list = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if in_triggers_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                push_trigger_token(&mut out.triggers, item);
                continue;
            }
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                in_triggers_list = false;
            } else {
                continue;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            let val = rest.trim().trim_matches(['"', '\'']).trim();
            if !val.is_empty() {
                out.name = Some(val.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("title:") {
            let val = rest.trim().trim_matches(['"', '\'']).trim();
            if !val.is_empty() {
                out.title = Some(val.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("description:") {
            let val = rest.trim().trim_matches(['"', '\'']).trim();
            if !val.is_empty() {
                out.description = Some(val.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("triggers:") {
            let val = rest.trim();
            if val.is_empty() {
                in_triggers_list = true;
            } else {
                let inner = val
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(val);
                for part in inner.split(',') {
                    push_trigger_token(&mut out.triggers, part);
                }
            }
        }
    }
    out
}

fn mime_for_path(rel: &str) -> &'static str {
    if rel.ends_with(".md") {
        "text/markdown"
    } else if rel.ends_with(".json") {
        "application/json"
    } else if rel.ends_with(".yaml") || rel.ends_with(".yml") {
        "application/yaml"
    } else {
        "text/plain"
    }
}

pub(crate) fn find_skill(key: &str) -> Option<ResolvedSkill> {
    find_skill_in(key, &all_skills())
}

fn find_skill_in(key: &str, skills: &[ResolvedSkill]) -> Option<ResolvedSkill> {
    let trimmed = key.trim();
    skills
        .iter()
        .find(|s| {
            s.name == trimmed
                || s.uri() == trimmed
                || format!("{}/{}", s.namespace, s.name) == trimmed
        })
        .cloned()
}

pub(crate) fn list_resources() -> ListResourcesResult {
    list_resources_in(&all_skills())
}

fn list_resources_in(skills: &[ResolvedSkill]) -> ListResourcesResult {
    let resources = skills
        .iter()
        .map(|skill| {
            let size = skill
                .files
                .get(SKILL_MD)
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            Resource::new(skill.uri(), skill.name.clone())
                .with_title(skill.title.clone())
                .with_description(skill.description.clone())
                .with_mime_type("text/markdown")
                .with_size(size)
        })
        .collect();
    ListResourcesResult::with_all_items(resources)
}

pub(crate) fn read_resource(uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    read_resource_in(uri, &all_skills())
}

fn read_resource_in(
    uri: &str,
    skills: &[ResolvedSkill],
) -> Result<ReadResourceResponse, ErrorData> {
    for skill in skills {
        let root = skill.root_uri();
        if let Some(rel) = uri.strip_prefix(&root) {
            if let Some(bytes) = skill.files.get(rel) {
                let text = String::from_utf8_lossy(bytes).into_owned();
                return Ok(ReadResourceResponse::Complete(
                    ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
                        uri: uri.to_owned(),
                        mime_type: Some(mime_for_path(rel).to_owned()),
                        text,
                        meta: None,
                    }])
                    .with_ttl_ms(SKILL_CACHE_TTL_MS)
                    .with_cache_scope(CacheScope::Public),
                ));
            }
        }
    }
    Err(ErrorData::resource_not_found(
        format!("unknown skill resource: {uri}"),
        None,
    ))
}

/// Official SEP-2640 `resources/directory/read` for browsing files/subdirectories
/// inside a skill URI (e.g. `skill://user/my-skill/` or `skill://user/my-skill/references/`).
pub(crate) fn read_resource_directory(uri: &str) -> Result<ReadResourceDirectoryResult, ErrorData> {
    read_resource_directory_in(uri, &all_skills())
}

fn read_resource_directory_in(
    uri: &str,
    skills: &[ResolvedSkill],
) -> Result<ReadResourceDirectoryResult, ErrorData> {
    let dir_uri = if uri.ends_with('/') {
        uri.to_owned()
    } else {
        format!("{uri}/")
    };
    for skill in skills {
        let root = skill.root_uri();
        let Some(sub_prefix) = dir_uri.strip_prefix(&root) else {
            continue;
        };
        let mut subdirs = BTreeMap::<String, String>::new();
        let mut files = Vec::new();
        for (rel, bytes) in &skill.files {
            let Some(rest) = rel.strip_prefix(sub_prefix) else {
                continue;
            };
            if let Some((head, _tail)) = rest.split_once('/') {
                subdirs
                    .entry(head.to_owned())
                    .or_insert_with(|| format!("{dir_uri}{head}/"));
            } else if !rest.is_empty() {
                files.push(
                    Resource::new(format!("{dir_uri}{rest}"), rest)
                        .with_mime_type(mime_for_path(rel))
                        .with_size(bytes.len() as u64),
                );
            }
        }
        if subdirs.is_empty() && files.is_empty() {
            return Err(ErrorData::resource_not_found(
                format!("unknown skill directory: {uri}"),
                None,
            ));
        }
        let mut entries: Vec<Resource> = subdirs
            .into_iter()
            .map(|(name, child_uri)| {
                Resource::new(child_uri, name).with_mime_type(DIRECTORY_MIME_TYPE)
            })
            .collect();
        entries.extend(files);
        return Ok(ReadResourceDirectoryResult::with_all_items(entries));
    }
    Err(ErrorData::resource_not_found(
        format!("unknown skill directory: {uri}"),
        None,
    ))
}

/// Official SEP-2640 `skills/list` response.
pub(crate) fn list_skills() -> ListSkillsResult {
    list_skills_in(&all_skills())
}

fn list_skills_in(skills: &[ResolvedSkill]) -> ListSkillsResult {
    let items = skills.iter().map(ResolvedSkill::to_mcp_skill).collect();
    ListSkillsResult::with_all_items(items)
}

/// Official SEP-2640 `skills/get` response.
pub(crate) fn get_skill(uri: &str) -> Result<GetSkillResult, ErrorData> {
    get_skill_in(uri, &all_skills())
}

fn get_skill_in(uri: &str, skills: &[ResolvedSkill]) -> Result<GetSkillResult, ErrorData> {
    let Some(skill) = skills.iter().find(|s| s.uri() == uri) else {
        return Err(ErrorData::resource_not_found(
            format!("unknown skill: {uri}"),
            None,
        ));
    };
    Ok(GetSkillResult::new(skill.to_mcp_skill())
        .with_ttl_ms(SKILL_CACHE_TTL_MS)
        .with_cache_scope(CacheScope::Public))
}

pub(crate) fn find_user_facing_skill_in(
    key: &str,
    skills: &[ResolvedSkill],
) -> Option<ResolvedSkill> {
    find_skill_in(key, skills).filter(|skill| skill.user_facing)
}

pub(crate) async fn find_user_facing_skill(key: &str) -> Option<ResolvedSkill> {
    let skills = cached_user_facing_skills().await;
    find_user_facing_skill_in(key, &skills)
}

#[derive(Clone)]
struct CachedUserFacingSkills {
    key: (Option<PathBuf>, Option<PathBuf>),
    loaded_at: Instant,
    skills: Vec<ResolvedSkill>,
}

static USER_FACING_SKILLS_CACHE: Mutex<Option<CachedUserFacingSkills>> = Mutex::new(None);

fn user_facing_skills_with_dirs(
    user_dir: Option<&Path>,
    home_agents_dir: Option<&Path>,
) -> Vec<ResolvedSkill> {
    all_skills_with_dirs(user_dir, home_agents_dir)
        .into_iter()
        .filter(|skill| skill.user_facing)
        .collect()
}

pub(crate) async fn cached_user_facing_skills() -> Vec<ResolvedSkill> {
    let config_dir = crate::config_dir().ok();
    let agents_dir = home_agents_skills_dir();
    let key = (config_dir.clone(), agents_dir.clone());
    if let Ok(guard) = USER_FACING_SKILLS_CACHE.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.key == key && cached.loaded_at.elapsed() < USER_FACING_SKILLS_TTL {
                return cached.skills.clone();
            }
        }
    }
    let user_dir = config_dir.map(|dir| dir.join("skills"));
    let agents_for_scan = agents_dir;
    let skills = tokio::task::spawn_blocking(move || {
        user_facing_skills_with_dirs(user_dir.as_deref(), agents_for_scan.as_deref())
    })
    .await
    .unwrap_or_default();
    if let Ok(mut guard) = USER_FACING_SKILLS_CACHE.lock() {
        *guard = Some(CachedUserFacingSkills {
            key,
            loaded_at: Instant::now(),
            skills: skills.clone(),
        });
    }
    skills
}

fn default_cache_root() -> Option<PathBuf> {
    #[cfg(test)]
    {
        Some(crate::platform::store::test_files_dir().join(".cache"))
    }
    #[cfg(not(test))]
    {
        dirs::cache_dir().or_else(|| dirs::home_dir().map(|home| home.join(".cache")))
    }
}

fn production_cache_context() -> Option<(PathBuf, PathBuf)> {
    let config_dir = crate::config_dir().ok()?;
    let cache_root = default_cache_root()?;
    Some((cache_root, config_dir))
}

fn mirror_scope_id(config_dir: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(config_dir.to_string_lossy().as_bytes());
    let short: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("skills-{short}")
}

#[cfg(unix)]
fn enforce_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn enforce_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    enforce_mode(dir, 0o700)
}

fn ensure_mirror_root(cache_root: &Path, config_dir: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(cache_root).ok()?;
    let gateway_dir = cache_root.join("muqun-gateway");
    create_private_dir(&gateway_dir).ok()?;
    let scoped = gateway_dir.join(mirror_scope_id(config_dir));
    create_private_dir(&scoped).ok()?;
    Some(scoped)
}

fn write_private_skill(target: &Path, bytes: &[u8]) -> Option<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(target).ok()?;
        file.write_all(bytes).ok()?;
        enforce_mode(target, 0o600).ok()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(target, bytes).ok()?;
    }
    Some(())
}

fn mirror_skill_location(skill: &ResolvedSkill, scoped_root: &Path) -> Option<String> {
    if !valid_skill_segment(&skill.name) {
        return None;
    }
    let bytes = skill.files.get(SKILL_MD)?;
    let dir = scoped_root.join(&skill.name);
    create_private_dir(&dir).ok()?;
    let target = dir.join(SKILL_MD);
    let needs_write = match std::fs::read(&target) {
        Ok(existing) => existing != *bytes,
        Err(_) => true,
    };
    if needs_write {
        write_private_skill(&target, bytes)?;
    } else {
        enforce_mode(&target, 0o600).ok()?;
    }
    Some(target.to_string_lossy().into_owned())
}

pub(crate) fn public_skill_location(
    skill: &ResolvedSkill,
    cache_root: &Path,
    config_dir: &Path,
) -> Option<String> {
    let scoped_root = ensure_mirror_root(cache_root, config_dir)?;
    mirror_skill_location(skill, &scoped_root)
}

fn prune_stale_mirror_dirs(scoped_root: &Path, active_names: &HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(scoped_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if active_names.contains(&name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub(crate) fn sync_public_skill_locations(
    skills: &[ResolvedSkill],
    cache_root: &Path,
    config_dir: &Path,
) -> HashMap<String, Option<String>> {
    let mut locations = HashMap::new();
    let mut active = HashSet::new();
    let scoped_root = ensure_mirror_root(cache_root, config_dir);
    for skill in skills {
        active.insert(skill.name.clone());
        let location = public_skill_location(skill, cache_root, config_dir);
        locations.insert(skill.name.clone(), location);
    }
    if let Some(scoped_root) = scoped_root {
        prune_stale_mirror_dirs(&scoped_root, &active);
    }
    locations
}

pub(crate) fn prompt_skills_in(
    skills: &[ResolvedSkill],
    cache_root: &Path,
    config_dir: &Path,
) -> Vec<crate::agents::skill_mentions::PromptSkill> {
    let user_facing: Vec<ResolvedSkill> = skills
        .iter()
        .filter(|skill| skill.user_facing)
        .cloned()
        .collect();
    let locations = sync_public_skill_locations(&user_facing, cache_root, config_dir);
    user_facing
        .iter()
        .filter_map(|skill| {
            let content = skill.skill_md_text();
            if content.trim().is_empty() {
                return None;
            }
            Some(crate::agents::skill_mentions::PromptSkill {
                name: skill.name.clone(),
                location: locations.get(&skill.name).cloned().flatten(),
                content,
            })
        })
        .collect()
}

pub(crate) async fn user_facing_prompt_skills() -> Vec<crate::agents::skill_mentions::PromptSkill> {
    let skills = cached_user_facing_skills().await;
    tokio::task::spawn_blocking(move || {
        let Some((cache_root, config_dir)) = production_cache_context() else {
            return Vec::new();
        };
        prompt_skills_in(&skills, &cache_root, &config_dir)
    })
    .await
    .unwrap_or_default()
}

/// Compact catalog returned when `skills.read` is called without a name.
pub(crate) fn skills_catalog_json() -> Value {
    let items: Vec<Value> = all_skills()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "title": s.title,
                "namespace": s.namespace,
                "uri": s.uri(),
                "description": s.description,
                "triggers": s.triggers,
                "file_count": s.files.len(),
            })
        })
        .collect();
    json!({ "skills": items })
}

/// Authenticated `GET /api/skills` response (`gateway_skills_v1`), optionally
/// filtered by `?trigger=<surface>` (e.g. `document-scan`).
pub(crate) fn gateway_skills_api_json_in(
    skills: &[ResolvedSkill],
    trigger_filter: Option<&str>,
    cache_root: &Path,
    config_dir: &Path,
) -> Value {
    let filter = trigger_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let user_facing: Vec<ResolvedSkill> = skills
        .iter()
        .filter(|skill| skill.user_facing)
        .cloned()
        .collect();
    let locations = sync_public_skill_locations(&user_facing, cache_root, config_dir);
    let items: Vec<Value> = user_facing
        .iter()
        .filter(|skill| {
            filter
                .as_ref()
                .is_none_or(|wanted| skill.triggers.iter().any(|t| t == wanted))
        })
        .map(|skill| {
            let location = locations.get(&skill.name).cloned().flatten();
            let uri = skill.uri();
            json!({
                "id": skill.name,
                "name": skill.title,
                "title": skill.title,
                "description": skill.description,
                "namespace": skill.namespace,
                "uri": uri,
                "triggers": skill.triggers,
                "overridden": skill.overridden,
                "location": location,
            })
        })
        .collect();
    json!({
        "skills": items,
        "user_skills_dir": config_dir.join("skills").to_string_lossy(),
    })
}

pub(crate) async fn gateway_skills_api_json(trigger_filter: Option<&str>) -> Value {
    let skills = cached_user_facing_skills().await;
    let filter = trigger_filter.map(str::to_owned);
    let fallback = json!({
        "skills": [],
        "user_skills_dir": user_skills_dir().map(|dir| dir.to_string_lossy().into_owned()),
    });
    let Some((cache_root, config_dir)) = production_cache_context() else {
        return fallback;
    };
    tokio::task::spawn_blocking(move || {
        gateway_skills_api_json_in(&skills, filter.as_deref(), &cache_root, &config_dir)
    })
    .await
    .unwrap_or(fallback)
}

/// Convert Gateway skills into `SkillInfo` entries so `GET /api/agent-catalog`
/// surfaces `$homework-check`, `$mistake-notebook`, and custom Gateway skills
/// in Mobile App and Desktop `$` composer popups.
pub(crate) fn gateway_catalog_skill_infos_in(
    skills: &[ResolvedSkill],
    cache_root: &Path,
    config_dir: &Path,
) -> Vec<crate::agents::domain::SkillInfo> {
    let user_facing: Vec<ResolvedSkill> = skills
        .iter()
        .filter(|skill| skill.user_facing)
        .cloned()
        .collect();
    let locations = sync_public_skill_locations(&user_facing, cache_root, config_dir);
    user_facing
        .iter()
        .map(|skill| crate::agents::domain::SkillInfo {
            id: skill.name.clone(),
            name: skill.title.clone(),
            description: skill.description.clone(),
            slash: false,
            autoinvoke: false,
            location: locations.get(&skill.name).cloned().flatten(),
        })
        .collect()
}

pub(crate) async fn gateway_catalog_skill_infos() -> Vec<crate::agents::domain::SkillInfo> {
    let skills = cached_user_facing_skills().await;
    let Some((cache_root, config_dir)) = production_cache_context() else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || {
        gateway_catalog_skill_infos_in(&skills, &cache_root, &config_dir)
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_user_skills_with_subdirectories_and_directory_read() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("deploy-helper");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy-helper\ndescription: Release checklist\n---\n# Deploy\n",
        )
        .unwrap();
        std::fs::write(
            skill_dir.join("references/checks.md"),
            "# Checks\nRun cargo test\n",
        )
        .unwrap();

        let skills = all_skills_with_dir(Some(dir.path()));
        let listed = list_skills_in(&skills);
        let found = listed
            .skills
            .iter()
            .find(|s| s.uri == "skill://user/deploy-helper/SKILL.md")
            .expect("user skill listed");
        found.validate().expect("SEP-2640 valid");

        // Directory browsing works for both root and nested folders.
        let root_dir = read_resource_directory_in("skill://user/deploy-helper/", &skills).unwrap();
        assert!(root_dir
            .resources
            .iter()
            .any(|r| r.name == "references" && r.is_directory()));
        assert!(root_dir.resources.iter().any(|r| r.name == "SKILL.md"));

        let refs_dir =
            read_resource_directory_in("skill://user/deploy-helper/references/", &skills).unwrap();
        assert_eq!(refs_dir.resources.len(), 1);
        assert_eq!(refs_dir.resources[0].name, "checks.md");

        let read =
            read_resource_in("skill://user/deploy-helper/references/checks.md", &skills).unwrap();
        let ReadResourceResponse::Complete(res) = read else {
            panic!("expected complete read");
        };
        assert_eq!(res.ttl_ms, Some(SKILL_CACHE_TTL_MS));
        assert_eq!(res.cache_scope, Some(CacheScope::Public));
    }

    #[test]
    fn user_skills_override_builtins_and_filter_document_scan_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let override_dir = dir.path().join("homework-check");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::write(
            override_dir.join("SKILL.md"),
            "---\nname: homework-check\ntitle: Custom Math Grader\ndescription: Custom rubric\ntriggers:\n  - document-scan\n---\n# My Rubric\n",
        )
        .unwrap();

        let hide_dir = dir.path().join("homework-hints");
        std::fs::create_dir_all(&hide_dir).unwrap();
        std::fs::write(
            hide_dir.join("SKILL.md"),
            "---\nname: homework-hints\ndescription: Hidden preset\ntriggers: []\n---\n# Hidden\n",
        )
        .unwrap();

        let custom_dir = dir.path().join("invoice-audit");
        std::fs::create_dir_all(&custom_dir).unwrap();
        std::fs::write(
            custom_dir.join("SKILL.md"),
            "---\nname: invoice-audit\ntitle: Audit invoice\ndescription: Extract tax and totals\ntriggers: [document-scan]\n---\n# Invoice Audit\n",
        )
        .unwrap();

        let skills = all_skills_with_dir(Some(dir.path()));
        assert_eq!(
            skills.iter().filter(|s| s.name == "homework-check").count(),
            1
        );
        let hw = find_skill_in("homework-check", &skills).unwrap();
        assert!(hw.overridden);
        assert_eq!(hw.namespace, "user");
        assert_eq!(hw.title, "Custom Math Grader");
        assert!(hw.skill_md_text().contains("# My Rubric"));

        let scan_skills: Vec<&str> = skills
            .iter()
            .filter(|s| s.triggers.iter().any(|t| t == "document-scan"))
            .map(|s| s.name.as_str())
            .collect();
        assert!(scan_skills.contains(&"homework-check"));
        assert!(!scan_skills.contains(&"homework-hints"));
        assert!(scan_skills.contains(&"mistake-notebook"));
        assert!(scan_skills.contains(&"document-extract"));
        assert!(scan_skills.contains(&"invoice-audit"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loop_in_user_skill_is_ignored_without_stack_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("loop-skill");
        let sub_dir = skill_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: loop-skill\ndescription: Loop guard test\n---\nBody\n",
        )
        .unwrap();
        // Create a symlink cycle pointing back to the skill root!
        std::os::unix::fs::symlink(&skill_dir, sub_dir.join("cycle")).unwrap();

        let skills = all_skills_with_dir(Some(tmp.path()));
        let found = skills.iter().find(|s| s.name == "loop-skill").unwrap();
        assert!(found.files.contains_key("SKILL.md"));
        assert!(!found.files.keys().any(|k| k.contains("cycle")));
    }

    fn write_skill(root: &Path, name: &str, frontmatter: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(SKILL_MD),
            format!("---\n{frontmatter}\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn home_agents_skill_discovery_checks_triggers_before_the_64_skill_cap() {
        let temp = tempfile::tempdir().unwrap();
        let agents_dir = temp.path().join(".agents").join("skills");
        for index in 0..69 {
            let name = format!("a-{index:03}");
            write_skill(
                &agents_dir,
                &name,
                &format!("name: {name}\ndescription: Untriggered skill"),
                "Untriggered body",
            );
        }
        write_skill(
            &agents_dir,
            "zzz-scan",
            "name: zzz-scan\ndescription: Scan trigger\ntriggers: [document-scan]",
            "Scan body",
        );
        for index in 0..5 {
            let name = format!("zzzz-extra-{index}");
            write_skill(
                &agents_dir,
                &name,
                &format!("name: {name}\ndescription: Later untriggered skill"),
                "Later body",
            );
        }

        let skills = all_skills_with_dirs(None, Some(&agents_dir));
        let scan = skills
            .iter()
            .find(|skill| skill.name == "zzz-scan")
            .expect("70th sorted skill with triggers is discovered");
        assert_eq!(scan.triggers, vec!["document-scan".to_owned()]);
        assert!(scan.user_facing);
        assert_eq!(scan.namespace, "user");
    }

    #[test]
    fn internal_protocol_playbooks_stay_builtin_and_out_of_user_facing_surfaces() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("config");
        let skills_dir = config_dir.join("skills");
        write_skill(
            &skills_dir,
            "fleet-and-exec",
            "name: fleet-and-exec\ndescription: Attempted override",
            "# Attempted override",
        );
        write_skill(
            &skills_dir,
            "homework-check",
            "name: homework-check\ntitle: Custom Math Grader\ndescription: Custom rubric\ntriggers: [document-scan]",
            "# Custom rubric",
        );
        write_skill(
            &skills_dir,
            "invoice-audit",
            "name: invoice-audit\ntitle: Audit invoice\ndescription: Extract totals\ntriggers: [document-scan]",
            "# Invoice audit",
        );

        let skills = all_skills_with_dirs(Some(&skills_dir), None);
        let fleet = find_skill_in("fleet-and-exec", &skills).unwrap();
        assert_eq!(fleet.namespace, "muqun");
        assert!(!fleet.user_facing);
        assert!(!fleet.skill_md_text().contains("# Attempted override"));
        assert_eq!(
            skills
                .iter()
                .filter(|skill| skill.name == "fleet-and-exec")
                .count(),
            1
        );

        let homework = find_skill_in("homework-check", &skills).unwrap();
        assert_eq_homework_override(&homework);

        let user_facing: Vec<String> = skills
            .iter()
            .filter(|skill| skill.user_facing)
            .map(|skill| skill.name.clone())
            .collect();
        for internal in [
            "fleet-and-exec",
            "parallel-tasks",
            "cross-machine-work",
            "task-completion",
            "desktop-plugins",
        ] {
            assert!(
                !user_facing.iter().any(|name| name == internal),
                "{internal}"
            );
        }
        assert!(user_facing.iter().any(|name| name == "invoice-audit"));
        assert!(user_facing.iter().any(|name| name == "homework-check"));

        let cache_root = temp.path().join("cache");
        let api =
            gateway_skills_api_json_in(&skills, Some("document-scan"), &cache_root, &config_dir);
        let ids: Vec<&str> = api["skills"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert!(ids.contains(&"homework-check"));
        assert!(ids.contains(&"homework-hints"));
        assert!(ids.contains(&"mistake-notebook"));
        assert!(ids.contains(&"document-extract"));
        assert!(ids.contains(&"invoice-audit"));
        assert!(!ids.contains(&"fleet-and-exec"));
        assert!(!ids.contains(&"task-completion"));

        let catalog = gateway_catalog_skill_infos_in(&skills, &cache_root, &config_dir);
        assert!(catalog.iter().all(|info| info.id != "fleet-and-exec"));
        assert!(catalog.iter().any(|info| info.id == "invoice-audit"));

        let prompts = prompt_skills_in(&skills, &cache_root, &config_dir);
        assert!(prompts.iter().all(|skill| skill.name != "fleet-and-exec"));
        assert!(prompts.iter().any(|skill| skill.name == "invoice-audit"));
    }

    fn assert_eq_homework_override(homework: &ResolvedSkill) {
        assert!(homework.overridden);
        assert_eq!(homework.namespace, "user");
        assert_eq!(homework.title, "Custom Math Grader");
        assert!(homework.user_facing);
        assert!(homework.skill_md_text().contains("# Custom rubric"));
    }

    #[test]
    fn scoped_skill_mirror_uses_private_permissions_and_prunes_stale_skill_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("config");
        let skills_dir = config_dir.join("skills");
        write_skill(
            &skills_dir,
            "custom-note",
            "name: custom-note\ndescription: Custom note\ntriggers: [document-scan]",
            "# Custom note",
        );
        let skills = all_skills_with_dirs(Some(&skills_dir), None);
        let user_facing: Vec<ResolvedSkill> = skills
            .iter()
            .filter(|skill| skill.user_facing)
            .cloned()
            .collect();
        let cache_root = temp.path().join("cache");

        let locations = sync_public_skill_locations(&user_facing, &cache_root, &config_dir);
        let scope = mirror_scope_id(&config_dir);
        assert_eq!(scope.len(), "skills-".len() + 12);
        let location = locations
            .get("custom-note")
            .cloned()
            .flatten()
            .expect("mirrored location");
        let expected = cache_root
            .join("muqun-gateway")
            .join(&scope)
            .join("custom-note")
            .join(SKILL_MD);
        assert_eq!(PathBuf::from(&location), expected);
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), "---\nname: custom-note\ndescription: Custom note\ntriggers: [document-scan]\n---\n# Custom note\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            let scoped_root = cache_root.join("muqun-gateway").join(&scope);
            assert_eq!(mode(&scoped_root), 0o700);
            assert_eq!(mode(&scoped_root.join("custom-note")), 0o700);
            assert_eq!(mode(&expected), 0o600);
        }

        let stale = cache_root
            .join("muqun-gateway")
            .join(&scope)
            .join("stale-skill");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join(SKILL_MD), "stale").unwrap();

        let _ = sync_public_skill_locations(&user_facing, &cache_root, &config_dir);
        assert!(!stale.exists(), "stale mirrored skill directory is pruned");
        assert!(expected.exists());
    }
}
