//! MCP tool surface — the CORE subset that drives a run from `start ->
//! pickup -> station loop`.
//!
//! The orchestrator + state tool handlers, expressed in the factory
//! vocabulary and reduced to:
//! `darkrun_run_new`, `darkrun_advance`, `darkrun_run_inspect`,
//! `darkrun_unit_list`, `darkrun_factory_list`, `darkrun_checkpoint_decide`.
//!
//! Each tool validates its input (via schemars-typed structs) and returns a
//! structured JSON result. The manager never runs LLM agents — the tools
//! return the next-action instruction, the caller performs it, then re-ticks.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::schemars::JsonSchema;
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::{Deserialize, Serialize};

use darkrun_core::domain::{FeedbackStatus, Mode, Status};
use darkrun_core::StateStore;
use darkrun_git::GitBackend;

use darkrun_http::{AwaitOutcome, SessionRegistry};

use crate::factory::{list_factories, resolve_factory};
use crate::position::{checkpoint_decide, run_create_pending, run_start, run_tick};
use crate::sessions::{self, ArchetypeSpec, PickerOptionSpec, QuestionOptionSpec};
use crate::{brief, feedback, human_write, knowledge, proof, reflection, runs, units};

/// The darkrun MCP server: a manager bound to a repo root, holding the shared
/// in-memory [`SessionRegistry`] that the in-process HTTP/WS server also serves
/// from.
///
/// Durable run state (run.md, state.json, units/, feedback/, proof.json) lives
/// on disk via [`StateStore`]; the EPHEMERAL interactive sessions
/// (question/direction/picker payloads) live only in `sessions` — never on disk.
/// Because the registry is a clonable shared handle, a session a tool handler
/// upserts is immediately visible to the HTTP handlers connected to the bound
/// port.
#[derive(Clone)]
pub struct DarkrunServer {
    repo_root: Arc<PathBuf>,
    sessions: SessionRegistry,
    /// The HTTP/WS port announced to the agent in `instructions`, when the
    /// server co-hosts the in-process HTTP server. `None` for bare unit tests.
    announced_addr: Option<std::net::SocketAddr>,
    /// The active agent harness's capability set — drives tool filtering,
    /// instruction adaptation, and which MCP prompts are bridged. Defaults to
    /// Claude Code (the maximal reference) until [`DarkrunServer::with_harness`].
    caps: Arc<darkrun_harness::Capabilities>,
    /// Set once the desktop has been surfaced this engine process (boot with an
    /// active run, first tick, or a raised gate) — so routine ticks don't keep
    /// re-opening an app the operator deliberately closed.
    desktop_surfaced: Arc<std::sync::atomic::AtomicBool>,
}

impl DarkrunServer {
    /// Build a server rooted at `repo_root` with a fresh in-memory session
    /// registry (state lives under `<repo_root>/.darkrun`).
    ///
    /// Used by callers that do not co-host the HTTP server (e.g. unit tests).
    /// The in-process `darkrun mcp` host instead builds one shared registry and
    /// passes it via [`DarkrunServer::with_sessions`] so the HTTP/WS server and
    /// the MCP tools observe the same sessions.
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        Self::with_sessions(repo_root, SessionRegistry::new())
    }

    /// Build a server rooted at `repo_root` sharing the given in-memory session
    /// registry with the in-process HTTP/WS server.
    pub fn with_sessions(repo_root: impl Into<PathBuf>, sessions: SessionRegistry) -> Self {
        // Every credential path goes non-interactive ONCE per process, so a git
        // push/fetch with a missing credential fails fast (bounded by the
        // network deadline) instead of hanging a tick on a prompt.
        darkrun_git::ensure_noninteractive();
        Self {
            repo_root: Arc::new(repo_root.into()),
            sessions,
            announced_addr: None,
            caps: Arc::new(darkrun_harness::Harness::ClaudeCode.capabilities()),
            desktop_surfaced: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Record the in-process HTTP/WS bind address so it is announced to the
    /// agent in the MCP server `instructions`.
    pub fn with_announced_addr(mut self, addr: std::net::SocketAddr) -> Self {
        self.announced_addr = Some(addr);
        self
    }

    /// Adapt the server to a specific agent harness — sets the capability set
    /// that drives tool filtering, instruction adaptation, and prompt bridging.
    pub fn with_harness(mut self, harness: darkrun_harness::Harness) -> Self {
        self.caps = Arc::new(harness.capabilities());
        self
    }

    /// The active harness capability set.
    pub fn capabilities(&self) -> &darkrun_harness::Capabilities {
        &self.caps
    }

    /// The shared in-memory session registry this server upserts into — the same
    /// handle the in-process HTTP/WS server serves from. Lets an embedder (or a
    /// test simulating the HTTP answer handler) observe/mutate live sessions.
    pub fn sessions(&self) -> &SessionRegistry {
        &self.sessions
    }

    fn store(&self) -> StateStore {
        StateStore::new(self.repo_root.as_ref())
    }

    /// Refuse a blocking operator prompt (question / direction / picker) when
    /// the run is AUTONOMOUS (dark mode): a lights-out run has no operator in
    /// the loop to answer, so raising one would stall it indefinitely. Returns
    /// `Some(error)` to return to the agent — instructing it to decide and
    /// record the assumption instead — or `None` when the run is interactive
    /// (team/solo) and the prompt is allowed. A run whose mode can't be read
    /// (no state yet) is treated as interactive (allowed).
    fn refuse_if_autonomous(&self, slug: &str, kind: &str) -> Option<CallToolResult> {
        let store = self.store();
        let mode = store
            .read_state(slug)
            .ok()
            .flatten()
            .map(|s| s.mode)
            .or_else(|| store.read_run(slug).ok().map(|r| r.frontmatter.mode))?;
        if mode.is_autonomous() {
            Some(err_text(format!(
                "run '{slug}' is in dark (autonomous) mode — a blocking {kind} \
                 would stall a lights-out run. Decide it yourself, record the \
                 assumption with darkrun_knowledge_record (the operator can \
                 override it later via feedback), and continue."
            )))
        } else {
            None
        }
    }

    /// Whether the run executes AUTONOMOUSLY (dark mode) — no operator in the
    /// loop. A run whose mode can't be read (no state yet) is treated as
    /// interactive (NOT autonomous), so an unclassified run still gets the
    /// operator-in-the-loop behavior. This is the signal `darkrun_advance` reads
    /// to decide whether it may BLOCK at a gate: a dark/headless run must never
    /// block — it returns the gate action immediately.
    fn run_is_autonomous(&self, slug: &str) -> bool {
        let store = self.store();
        store
            .read_state(slug)
            .ok()
            .flatten()
            .map(|s| s.mode)
            .or_else(|| store.read_run(slug).ok().map(|r| r.frontmatter.mode))
            .map(|m| m.is_autonomous())
            .unwrap_or(false)
    }

    /// Resolve which run a slug-optional command (e.g. `darkrun_run_inspect`) targets.
    ///
    /// Priority, so a user standing in a run's worktree never has to name it:
    /// 1. an explicit, non-empty `given` slug wins;
    /// 2. otherwise the **current git branch** — a `darkrun/<slug>/<…>` branch
    ///    names its run, so being on it *is* selecting it;
    /// 3. otherwise the recorded **active run** pointer;
    /// 4. otherwise, if exactly one non-archived run exists, that one.
    ///
    /// `None` only when there is genuinely nothing to disambiguate to.
    fn resolve_run_slug(&self, store: &StateStore, given: Option<&str>) -> Option<String> {
        if let Some(s) = given {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        // 2. The branch we're on. `darkrun/<slug>/main` or `darkrun/<slug>/<station>`.
        if let Ok(git) = darkrun_git::Git::open(self.repo_root.as_ref()) {
            if let Ok(Some(branch)) = git.current_branch() {
                if let Some(slug) = slug_from_branch(&branch) {
                    if store.read_run(&slug).is_ok() {
                        return Some(slug);
                    }
                }
            }
        }
        // 3. The active-run pointer.
        if let Ok(Some(active)) = store.active_run() {
            return Some(active);
        }
        // 4. A sole non-archived run is unambiguous.
        if let Ok(slugs) = store.list_runs() {
            let live: Vec<String> = slugs
                .into_iter()
                .filter(|s| {
                    store
                        .read_run(s)
                        .map(|r| !r.frontmatter.archived.unwrap_or(false))
                        .unwrap_or(false)
                })
                .collect();
            if let [only] = live.as_slice() {
                return Some(only.clone());
            }
        }
        None
    }

    /// Adapt a tick's engine-rendered prompt to the active harness (appends the
    /// "Harness note" with the execution-model differences) before it goes back
    /// to the agent. A no-op under Claude Code.
    fn adapt_tick(&self, mut tick: crate::position::TickResult) -> crate::position::TickResult {
        if let Some(p) = tick.prompt.as_mut() {
            *p = darkrun_harness::adapt_instructions(p, &self.caps);
        }
        // LIVE MIRROR: every tick refreshes the run's session payload, and the
        // registry upsert broadcasts it to every subscribed WebSocket — so a
        // connected desktop re-renders as the engine progresses (stations,
        // phases, units, feedback), not just when a gate opens. The operator
        // can therefore annotate / file feedback at ANY time against current
        // state; Track B picks the open item up on the very next tick.
        {
            let store = self.store();
            let run = crate::position::run_of(&tick.action);
            let _ = crate::sessions::create_show(&self.sessions, &store, run);
        }
        // A tick that lands on an operator gate MUST raise the desktop review
        // surface — that's where the gate is decided. We do it here in the engine
        // rather than trusting the agent to call `darkrun_run_inspect`: left to
        // the prompt alone, the agent falls back to an inline question and the
        // desktop never opens (the gate is "popped" only in the desktop). [G-fix]
        self.raise_desktop_for_gate(&tick.action);
        tick
    }

    /// When `action` is an operator gate (the pre-execution `UserGate` or a
    /// non-auto post-execution `Checkpoint`), surface the run's review payload
    /// and bring up the desktop app pointed at it — the same path
    /// `darkrun_run_inspect` runs, fired automatically so a gate always opens the
    /// decision surface. A no-op for every other action and when no engine port
    /// is announced (headless / tests) or a desktop is already connected.
    fn raise_desktop_for_gate(&self, action: &crate::position::RunAction) {
        use crate::position::RunAction;
        let run = match action {
            RunAction::UserGate { run, .. } => run,
            RunAction::Checkpoint { run, kind, .. }
                if !matches!(kind, darkrun_core::domain::CheckpointKind::Auto) =>
            {
                run
            }
            _ => return,
        };
        let store = self.store();
        // NEVER raise the desktop for a run this checkout is not on. The branch
        // is the signal: a tree on the default branch is not working a run, and
        // launching a window (plus a notification) for one is the most intrusive
        // way to assert a run the operator is not on.
        if crate::lifecycle::run_on_branch(&store).as_deref() != Some(run.as_str()) {
            return;
        }
        // Build/refresh the run's review session (carries the open gate) so a
        // connected desktop navigates to it and a freshly-launched one finds it.
        let _ = crate::sessions::create_show(&self.sessions, &store, run);
        // Local notification: tell the operator a gate is waiting even if the
        // desktop window isn't focused (opt-in via DARKRUN_NOTIFY; the remote FCM
        // push is sent separately when Firebase is configured).
        let station = store
            .read_state(run)
            .ok()
            .flatten()
            .map(|s| s.active_station)
            .unwrap_or_default();
        crate::notify::on_gate(run, &station);
        // Gate-surfacing decision (notify-and-await): only open a window when we
        // have no confident live human surface FOR THIS RUN. A client connected
        // to the run's session (or one within its presence grace window), or a
        // device that ACKed the gate push, means hold via the await loop (the
        // live mirror / push carries the raised session there, so a second
        // window would be redundant). Presence is per-run (F12): a desktop
        // watching run A must not make run B's gate wait on a viewer it lacks.
        match crate::desktop::surface_mode(
            self.sessions.presence_for(run),
            self.sessions.has_ack(run),
        ) {
            crate::desktop::SurfaceMode::Await => {
                eprintln!(
                    "darkrun: gate '{run}': human surface live (present or push-acked) — holding via await, not relaunching"
                );
            }
            crate::desktop::SurfaceMode::Launch => {
                eprintln!("darkrun: gate '{run}': no live human surface — launching desktop app");
                if let Some(addr) = self.announced_addr {
                    let _ = self.launch_desktop(addr.port(), run);
                }
            }
        }
    }

    /// Whether `darkrun_advance` should BLOCK on this action instead of returning
    /// it: it is a live OPERATOR gate (the pre-execution `UserGate` or a non-auto
    /// post-execution `Checkpoint`), the run is NOT autonomous, and a DURABLE
    /// decision path exists (the engine installed the HTTP gate-decider —
    /// [`SessionRegistry::durable_decisions_enabled`]).
    ///
    /// The surface decision ([`surface_mode`](crate::desktop::surface_mode) —
    /// hold via the live mirror / push vs LAUNCH the app) picks HOW the gate
    /// reaches the operator; it must never decide WHETHER the agent waits.
    /// Holding only on `Await` meant that with no desktop connected the advance
    /// RETURNED the gate to the agent while the app was still launching — so the
    /// agent asked the operator to progress in chat, which is exactly the
    /// babysitting the gates exist to remove. The freshly-launched app finds the
    /// session (it is registered before the launch), the operator decides there,
    /// and the held advance resolves; if nobody ever answers, the hold degrades
    /// to the bounded `pending_gate` keepalive, never a wedge.
    ///
    /// The durable-decider requirement keeps two contexts on the immediate-return
    /// contract: a dark / autonomous / headless run (an operator who will never
    /// answer must not wedge a lights-out run), and an embedding with no landing
    /// path for a decision (a bare registry in tests, an engine-less host) where
    /// blocking would wait on an answer that cannot arrive.
    fn gate_should_hold(&self, action: &crate::position::RunAction, slug: &str) -> bool {
        use crate::position::RunAction;
        let is_operator_gate = match action {
            RunAction::UserGate { .. } => true,
            RunAction::Checkpoint { kind, .. } => {
                !matches!(kind, darkrun_core::domain::CheckpointKind::Auto)
            }
            _ => false,
        };
        is_operator_gate
            && !self.run_is_autonomous(slug)
            && self.sessions.durable_decisions_enabled()
    }

    /// The blocking half of `darkrun_advance`: when `action` sits on a live
    /// operator gate, HOLD (over the review session's broadcast channel) until
    /// the operator decides, then re-tick PAST the gate and return the next
    /// action. The decision lands on disk via the HTTP layer's installed
    /// gate-decider hook, so the re-tick reads the cleared gate.
    ///
    /// Returns:
    /// - `Some(result)` — the gate applied and was awaited: either the re-ticked
    ///   next action (Resolved) or a `pending_gate` keepalive (TimedOut) the
    ///   agent re-calls;
    /// - `None` — no hold applies (not a live operator gate, autonomous run, or
    ///   the session vanished mid-await): the caller returns the gate action as
    ///   today. `timeout` is a parameter so the hold window is testable.
    async fn advance_gate_hold(
        &self,
        store: &StateStore,
        slug: &str,
        action: &crate::position::RunAction,
        timeout: std::time::Duration,
    ) -> Option<std::result::Result<CallToolResult, ErrorData>> {
        if !self.gate_should_hold(action, slug) {
            return None;
        }
        match self.sessions.await_decision(slug, timeout).await {
            // The operator decided — the land is on disk (hook), so re-tick past
            // the gate and hand back the next action.
            AwaitOutcome::Resolved(_) => Some(match run_tick(store, slug) {
                Ok(next) => {
                    let adapted = self.adapt_tick(next);
                    // SELF-HEAL against a STALE resolution. If the re-tick STILL
                    // lands on an operator gate we'd hold on, the on-disk gate
                    // never cleared — the resolution was in-memory only (e.g. the
                    // SPA wake `POST /api/advance/:id` flipped the session
                    // `Decided` without landing the decision durably). Returning
                    // that raw gate action now would let the agent re-call advance
                    // and `await_decision` return `Resolved` INSTANTLY again off
                    // the same stale flip — an unbounded zero-delay spin. Instead:
                    // consume the stale resolution (reset the session to Pending
                    // so the NEXT await genuinely blocks), and degrade to the same
                    // bounded `pending_gate` keepalive the TimedOut arm returns so
                    // the agent re-calls at the normal cadence, not in a hot loop.
                    // A genuine on-disk decision advances the run (the re-ticked
                    // action is no longer a hold-gate) and returns as today.
                    if self.gate_should_hold(&adapted.action, slug) {
                        self.sessions.mark_pending(slug);
                        ok_json(&pending_gate_keepalive(slug))
                    } else {
                        ok_json(&adapted)
                    }
                }
                Err(e) => Ok(err_text(e)),
            }),
            // The window elapsed with no decision — a bounded keepalive so the
            // MCP client doesn't time the call out; the agent re-calls advance.
            AwaitOutcome::TimedOut => Some(ok_json(&pending_gate_keepalive(slug))),
            // The session was never registered or was removed mid-await — fall
            // through so the caller still returns the live gate action.
            AwaitOutcome::Unknown | AwaitOutcome::Gone => None,
        }
    }
}

/// The bounded `pending_gate` keepalive returned both when the hold window
/// elapses with no decision AND when a `Resolved` outcome turns out to be STALE
/// (its re-tick still sits on the same operator gate). A stable-shaped record
/// the agent re-calls `darkrun_advance` on at the NORMAL cadence — never a
/// zero-delay hot loop.
fn pending_gate_keepalive(slug: &str) -> serde_json::Value {
    serde_json::json!({
        "status": "pending_gate",
        "slug": slug,
        "web_url": run_web_url(slug),
        "note": "Waiting on the operator to decide the gate in the desktop / \
                 web app. Re-run darkrun_advance to keep waiting.",
    })
}

fn ok_json<T: Serialize>(value: &T) -> std::result::Result<CallToolResult, ErrorData> {
    match serde_json::to_value(value) {
        Ok(v) => Ok(CallToolResult::structured(ensure_object(v))),
        Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
            "serialization error: {e}"
        ))])),
    }
}

/// MCP requires `structuredContent` to be a JSON object. A handler that
/// serializes a list (e.g. `darkrun_unit_list`, `darkrun_factory_list`) would
/// otherwise emit a top-level array, which strict clients reject with
/// "expected record, received array". Wrap any non-object value so every tool
/// returns a record: arrays under `items`, scalars under `value`. Objects pass
/// through unchanged.
fn ensure_object(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(_) => v,
        serde_json::Value::Array(_) => serde_json::json!({ "items": v }),
        other => serde_json::json!({ "value": other }),
    }
}

fn err_text(message: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.to_string())])
}

/// Map an artifact write error into an agent-actionable tool result. A guarded
/// write CONFLICT (the file changed since the agent read it) returns the current
/// sha + content inline, so the agent re-reads, reconciles its change into the
/// current content, and retries with the fresh `expected_sha` — never a blind
/// retry that would re-clobber. Any other error stringifies as usual.
fn artifact_write_error(e: crate::error::McpError) -> CallToolResult {
    if let crate::error::McpError::Core(darkrun_core::CoreError::Conflict(c)) = &e {
        return CallToolResult::error(vec![ContentBlock::text(format!(
            "WRITE CONFLICT — {} changed since you read it. Do NOT retry blindly: \
             re-read, reconcile your change into the current content below, then \
             retry with expected_sha={}.\n\n--- current content ---\n{}",
            c.path.display(),
            c.current_sha,
            c.current_content
        ))]);
    }
    err_text(e)
}

/// Serialize an artifact value with its concurrency `sha` merged into the JSON
/// object — the token the agent reads, then presents as `expected_sha` on the
/// next write. Used by the artifact read/write tools so a read always hands back
/// what a guarded overwrite will require.
fn json_with_sha<T: Serialize>(value: &T, sha: &str) -> std::result::Result<CallToolResult, ErrorData> {
    let mut v = serde_json::to_value(value).unwrap_or(serde_json::Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("sha".to_string(), sha.into());
    }
    ok_json(&v)
}

/// A unit tool's response: the unit plus the sha of its document on disk.
fn unit_response(
    store: &StateStore,
    run: &str,
    unit: &darkrun_core::domain::Unit,
) -> std::result::Result<CallToolResult, ErrorData> {
    let sha = store.artifact_sha(&store.unit_path(run, &unit.slug)).unwrap_or_default();
    json_with_sha(unit, &sha)
}

/// The darkrun web/app host — where the Dioxus app is served and the target of
/// the `app.darkrun.ai` universal link (see `desktop/Dioxus.toml`).
const APP_BASE_URL: &str = "https://app.darkrun.ai";

/// The device-agnostic deep link to a run: an `app.darkrun.ai` universal link
/// that opens the installed native app when present, else the web build. The
/// fallback the engine hands an operator when no local desktop can show the run.
fn run_web_url(slug: &str) -> String {
    format!("{APP_BASE_URL}/runs/{slug}")
}

// ── Tool input schemas ──────────────────────────────────────────────────

/// Input for `darkrun_run_new`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunStartInput {
    /// URL-safe run slug (the `.darkrun/<slug>/` directory).
    pub slug: String,
    /// The factory (methodology) to drive the run. Defaults to `software`.
    #[serde(default = "default_factory")]
    pub factory: String,
    /// Optional human-readable title.
    #[serde(default)]
    pub title: Option<String>,
    /// The run's global review mode — the single gate axis. Defaults to `solo`.
    /// `team` (each station opens a PR the team reviews and merges), `solo` (each
    /// station asks for local review before advancing), or `dark` (pre-elaborate
    /// up front, then run without stopping for review). All modes pre-elaborate.
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Right-sizing — orthogonal to `mode`. Pick from the problem during
    /// pre-elaboration. `full`/unknown (every station), `quick` (build+prove),
    /// `bugfix` (specify+build+prove), or `refactor` (shape+build+prove).
    #[serde(default = "default_size")]
    pub size: String,
}

// The setup selections default to EMPTY, not a concrete value: an omitted
// factory/mode/size means "not chosen — elicit it from the operator via a
// visual picker" (the engine-driven setup flow), rather than silently
// defaulting. A caller that DOES pass a value (a script, a mode-specific
// command like darkrun-dark, the test suite) skips elicitation for that axis.
fn default_factory() -> String {
    String::new()
}
fn default_mode() -> String {
    String::new()
}
fn default_size() -> String {
    String::new()
}

/// Input for tools that operate on an existing run.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunRef {
    /// The run slug.
    pub slug: String,
}

/// Input for `darkrun_run_inspect`, where the slug is **optional**: omit it and the
/// run is inferred from the current `darkrun/<slug>/…` branch, the active-run
/// pointer, or the sole run — so a user in a run's worktree need not name it.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunShowRef {
    /// The run slug. Omit to infer it from the current branch / active run.
    #[serde(default)]
    pub slug: Option<String>,
}

/// Extract a run slug from a `darkrun/<slug>/<segment>` branch name. Returns
/// `None` for any branch that is not a darkrun run branch (so an ordinary feature
/// branch never masquerades as a run).
fn slug_from_branch(branch: &str) -> Option<String> {
    let rest = branch.strip_prefix("darkrun/")?;
    let (slug, _segment) = rest.split_once('/')?;
    if slug.is_empty() {
        None
    } else {
        Some(slug.to_string())
    }
}

/// Input for `darkrun_checkpoint_decide`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CheckpointDecideInput {
    /// The run slug.
    pub slug: String,
    /// `true` advances the station; `false` holds it and routes rework back.
    pub approved: bool,
    /// Optional feedback recorded when not approved.
    #[serde(default)]
    pub feedback: Option<String>,
}

/// Input for `darkrun_unit_get`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitRef {
    /// The run slug.
    pub slug: String,
    /// The unit slug.
    pub unit: String,
}

/// Input for `darkrun_unit_create`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitCreateInput {
    /// The run slug.
    pub slug: String,
    /// The new unit's slug (unique within the run, lowercase url-safe).
    pub unit: String,
    /// The station this unit belongs to.
    pub station: String,
    /// Optional display title.
    #[serde(default)]
    pub title: Option<String>,
    /// The unit's full markdown SPEC body — the definition the executing
    /// subagent works from (it has no other context). Write the real anatomy:
    /// goal, completion criteria EACH PAIRED with a literal verify command,
    /// files touched, and what's out of scope. A one-line body is a slug,
    /// not a definition.
    #[serde(default)]
    pub body: Option<String>,
    /// Slugs of units this one depends on — the ONLY thing the wave scheduler
    /// sequences on. A dependency mentioned in prose but not declared here is
    /// invisible.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Run-relative input PATHS consumed (file paths — never unit slugs; a
    /// sibling-produced path also requires that sibling in depends_on).
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Run-relative output paths this unit produces.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Executable quality gates proving the completion criteria: {name,
    /// command} objects, or bare command strings (the name is derived).
    /// REQUIRED when outputs are declared; pass an explicit empty list to
    /// defer deliberately. Circular gates (zero-match `! grep`, prose
    /// substrings against the unit's own output) are rejected.
    #[serde(default)]
    pub quality_gates: Option<Vec<QualityGateInput>>,
    /// Optional model tier for the unit's subagents: `opus` (architectural /
    /// cascading-failure risk), `sonnet` (default — known patterns + judgment),
    /// `haiku` (purely mechanical).
    #[serde(default)]
    pub model: Option<String>,
    /// Free-form unit kind chip (feature / test / doc / knowledge …).
    #[serde(default)]
    pub unit_type: Option<String>,
}

/// One declared quality gate on the create/update input. Accepts BOTH shapes
/// (untagged): the full `{name, command}` object, or a bare command string
/// (`"cargo test"`), the shorthand agents reach for first. Rejecting the
/// string with a -32602 forced a retry loop for a payload whose intent was
/// unambiguous; instead it derives its gate name from the command.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(untagged)]
pub enum QualityGateInput {
    /// The explicit form: a named gate plus its literal command.
    Named {
        /// Short gate name (e.g. `tests`, `lint`, `types`).
        name: String,
        /// The literal command that runs the check (the project's real stack,
        /// not a placeholder).
        command: String,
    },
    /// The shorthand form: just the literal command; the name is derived from
    /// it (`"cargo test"` names `cargo-test`).
    Command(String),
}

impl QualityGateInput {
    /// Normalize either input shape into the domain gate: the explicit form
    /// passes through; the string shorthand pairs the command with a name
    /// derived from it.
    fn to_domain(&self) -> darkrun_core::domain::QualityGate {
        match self {
            Self::Named { name, command } => darkrun_core::domain::QualityGate {
                name: name.clone(),
                command: command.clone(),
            },
            Self::Command(command) => darkrun_core::domain::QualityGate {
                name: derived_gate_name(command),
                command: command.clone(),
            },
        }
    }
}

/// A short gate name derived from a bare command string: the leading program
/// name (basename, so `./scripts/check.sh` names `check.sh`) plus its first
/// non-flag subcommand, kebab-joined (`"cargo test -p x"` names `cargo-test`).
/// Falls back to the whole string when it has no tokens.
fn derived_gate_name(command: &str) -> String {
    let mut tokens = command.split_whitespace();
    let Some(program) = tokens.next() else {
        return command.to_string();
    };
    let program = std::path::Path::new(program)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string());
    match tokens.next().filter(|t| !t.starts_with('-')) {
        Some(sub) => format!("{program}-{sub}"),
        None => program,
    }
}

/// Input for `darkrun_unit_update` — corrective, field-scoped edits.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitUpdateInput {
    /// The run slug.
    pub slug: String,
    /// The unit slug.
    pub unit: String,
    /// New status: `pending`/`active`/`in_progress`/`completed`/`blocked`.
    #[serde(default)]
    pub status: Option<String>,
    /// New dependency set (pending units only).
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    /// New worker assignment.
    #[serde(default)]
    pub worker: Option<String>,
    /// New declared input paths (pending units only).
    #[serde(default)]
    pub inputs: Option<Vec<String>>,
    /// New declared output paths (corrective-exempt: editable after start).
    #[serde(default)]
    pub outputs: Option<Vec<String>>,
    /// New spec body (pending units only).
    #[serde(default)]
    pub body: Option<String>,
    /// New quality gates (corrective-exempt: a broken gate command stays
    /// fixable without reopening the unit).
    #[serde(default)]
    pub quality_gates: Option<Vec<QualityGateInput>>,
    /// New model tier (pending units only).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional concurrency token: the `sha` from `darkrun_unit_get`/`_list`
    /// when you read this unit. When PROVIDED it's enforced — a stale sha is
    /// refused (the response returns the current sha + content to reconcile),
    /// so a content edit can't clobber a change made since the read. Omit it for
    /// a routine status transition; pass it when editing the spec body/fields.
    #[serde(default)]
    pub expected_sha: Option<String>,
}

/// Input for `darkrun_unit_beat` — record one Pass beat (Make/Challenge/Resolve).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitIterateInput {
    /// The run slug.
    pub slug: String,
    /// The unit slug.
    pub unit: String,
    /// The worker that ran this beat (e.g. `make`, `challenge`, `resolve`).
    pub worker: String,
    /// The outcome: `advance` (move forward) or `reject` (bounce back).
    pub result: String,
    /// The handoff note — REQUIRED on reject, expected on advance. On advance:
    /// what you did and what the next worker should know. On reject: why you
    /// bounced. This is threaded into the next worker's dispatch.
    #[serde(default)]
    pub note: Option<String>,
    /// The worker to dispatch next: the following worker on advance, or the
    /// bounce target (nearest build worker) on reject. Optional — defaults to
    /// leaving the assignment unchanged.
    #[serde(default)]
    pub next_worker: Option<String>,
}

/// Input for `darkrun_elaborate_seal` — record that the operator was involved
/// in shaping a station's spec, clearing the collaboration hold.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ElaborateSealInput {
    /// The run slug.
    pub slug: String,
    /// The station whose spec was elaborated with the operator.
    pub station: String,
}

/// Input for `darkrun_review_stamp` — a single reviewer's per-role sign-off.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ReviewStampInput {
    /// The run slug.
    pub slug: String,
    /// The station whose units this reviewer signs.
    pub station: String,
    /// The reviewer role being stamped (e.g. `correctness`, `spec`).
    pub role: String,
    /// `review` (pre-execute spec sign-off) or `approval` (post-execute output).
    pub kind: String,
}

/// Input for `darkrun_run_review_stamp` — one whole-Run reviewer's sign-off.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunReviewStampInput {
    /// The run slug.
    pub slug: String,
    /// The run-reviewer role signing off (e.g. `integration-auditor`).
    pub role: String,
}

/// Input for `darkrun_quality_gate_record` — record one gate's result on a unit.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GateRecordInput {
    /// The run slug.
    pub slug: String,
    /// The unit slug.
    pub unit: String,
    /// The gate name (matches a declared `quality_gates` entry, e.g. `tests`).
    pub gate: String,
    /// The outcome: `pass` / `fail` / `env_blocked`. A repeatedly `env_blocked`
    /// gate is auto-deferred to CI so it can't wedge the run.
    pub status: String,
    /// Optional detail — failure output tail, or the blocked dependency.
    #[serde(default)]
    pub detail: Option<String>,
    /// The station's verifier nonce, handed to you in the Manufacture dispatch
    /// (B5). Required when the station carries one; the engine refuses a result
    /// without it, so a gate can't be certified outside a real dispatch.
    #[serde(default)]
    pub nonce: Option<String>,
}

/// Input for `darkrun_feedback_create`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackCreateInput {
    /// The run slug.
    pub slug: String,
    /// The station the finding targets. Pass `_run` for a RUN-SCOPE finding — a
    /// closeout or cross-station item that belongs to the run as a whole (the
    /// run-level reviewers file here); its fix lands on run-main, not a station
    /// branch. Omit for the active station.
    #[serde(default)]
    pub station: String,
    /// The finding text.
    pub body: String,
    /// Optional severity: `blocker`/`high`/`medium`/`low`.
    #[serde(default)]
    pub severity: Option<String>,
    /// Where the finding came from: `adversarial_review`/`run_review`/
    /// `reflection`/`discovery`/`drift`/`operator`/`annotation`/`external`.
    #[serde(default)]
    pub origin: Option<String>,
    /// Review/approval role slugs this finding invalidates when it closes (the
    /// stamps it undercut, re-opened on close so the gate re-fires).
    #[serde(default)]
    pub invalidates: Option<Vec<String>>,
}

/// The work-item selector shared by the annotation tools: which unit / output /
/// station an annotation hangs on. A `station`-kind selector (with an empty
/// `id`) scopes the whole station — used to read the station-level records
/// (including the global station note).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct WorkItemInput {
    /// `unit` / `output` / `station`.
    pub kind: String,
    /// The unit slug / output id. Empty for a bare station selector.
    #[serde(default)]
    pub id: String,
    /// The station this work item belongs to.
    pub station: String,
}

/// Input for `darkrun_annotation_submit` — record one annotation (a per-artifact
/// mark OR the global station note) into the run's annotation store.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct AnnotationSubmitInput {
    /// The run slug.
    pub slug: String,
    /// Who is marking: `human` (default) or `agent`.
    #[serde(default)]
    pub author: Option<String>,
    /// The work item the annotation hangs on.
    pub work_item: WorkItemInput,
    /// The version-pinned artifact: `{ id, path, type, version_sha }`. Omit for
    /// the global station note.
    #[serde(default)]
    pub artifact: Option<serde_json::Value>,
    /// The typed anchor (tagged on `anchor_type`: text/image/html/pdf/svg/video).
    /// Omit for the global station note.
    #[serde(default)]
    pub anchor: Option<serde_json::Value>,
    /// How the human marked it: `{ tool, color? }`.
    #[serde(default)]
    pub expression: Option<serde_json::Value>,
    /// The free-form comment (required).
    pub comment: String,
    /// The structured ask: `{ kind: change|question|nit|praise, severity:
    /// must|should|nit }`.
    pub ask: serde_json::Value,
    /// An optional inline-replacement suggestion: `{ diff }`.
    #[serde(default)]
    pub suggestion: Option<serde_json::Value>,
}

/// Input for `darkrun_annotation_list` and `darkrun_annotation_payload` — scope
/// to a work item (or a station).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct AnnotationListInput {
    /// The run slug.
    pub slug: String,
    /// The work item (or station) to read annotations for.
    pub work_item: WorkItemInput,
    /// When true, return only OPEN annotations (the severity counts always
    /// reflect open asks regardless). Defaults to false (full history).
    #[serde(default)]
    pub open_only: bool,
}

/// Input for `darkrun_annotation_resolve` — close ONE annotation by id so it
/// stops blocking the checkpoint.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct AnnotationResolveInput {
    /// The run slug.
    pub slug: String,
    /// The annotation id (the `anno_…` handle from a submit / payload).
    pub annotation_id: String,
    /// The terminal status to set: `addressed` (a fix landed) or `dismissed` (no
    /// code change). Defaults to `addressed`.
    #[serde(default)]
    pub status: Option<String>,
}

/// Input for `darkrun_reflection_record` — capture a Reflect-phase retrospective.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ReflectionRecordInput {
    /// The run slug.
    pub slug: String,
    /// The reflection prose — specific, honest learnings.
    pub body: String,
    /// The station this reflection came out of. Omit for a run-level note.
    #[serde(default)]
    pub station: Option<String>,
}

/// Input for `darkrun_reflection_list` — read a run's collected reflections.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ReflectionListInput {
    /// The run slug.
    pub slug: String,
}

/// Input for `darkrun_knowledge_record` — persist a durable project knowledge
/// topic (cross-run shared memory the explorer maintains).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct KnowledgeRecordInput {
    /// The topic slug (the knowledge entry's stable key). Re-recording the same
    /// topic updates it in place.
    pub topic: String,
    /// The knowledge prose — a durable project fact, constraint, prior art, or
    /// trap worth carrying into future runs.
    pub body: String,
    /// The concurrency token for an OVERWRITE: the `sha` returned by
    /// `darkrun_knowledge_list`/record when you read the existing topic.
    /// REQUIRED to overwrite an existing topic — a missing or stale sha is
    /// refused (so a re-record can't clobber a newer edit). Omit only when
    /// recording a brand-new topic.
    #[serde(default)]
    pub expected_sha: Option<String>,
}

/// Input for `darkrun_knowledge_list` — read the project's knowledge store.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct KnowledgeListInput {}

/// Input for `darkrun_brief_record` — persist a station's pre-execution brief
/// or closing outcome (the durable narrative surfaced at the operator gates).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct BriefRecordInput {
    /// The run slug.
    pub slug: String,
    /// The station this brief/outcome belongs to.
    pub station: String,
    /// `pre` (the brief: "what I'm going to do", before the review gate) or
    /// `post` (the outcome: "what the station produced", before the checkpoint).
    pub phase: String,
    /// The narrative prose.
    pub body: String,
    /// The concurrency token to OVERWRITE an existing brief for this
    /// (station, phase): the `sha` from `darkrun_brief_record`/list. Required to
    /// overwrite; omit for the first write of a (station, phase).
    #[serde(default)]
    pub expected_sha: Option<String>,
}

/// Input for `darkrun_drift_witness` — accept an intentional change to a locked
/// artifact (re-witness it so the sweep stops flagging it).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct DriftAcceptInput {
    /// The run slug.
    pub slug: String,
    /// The drifted artifact path (repo-root-relative), as reported by the
    /// `resolve_drift` action.
    pub path: String,
}

/// Input for `darkrun_changelog` — optionally scope to one release.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ChangelogInput {
    /// A specific version (e.g. `0.1.0`); omit for the whole changelog.
    #[serde(default)]
    pub version: Option<String>,
}

/// Input for `darkrun_zap` — stateless single-task execution.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ZapInput {
    /// The task to run straight through a station's Worker loop.
    pub task: String,
    /// The factory (defaults to `software`).
    #[serde(default)]
    pub factory: Option<String>,
    /// The station (defaults to the factory's build-class station).
    #[serde(default)]
    pub station: Option<String>,
}

/// Input for `darkrun_report` — submit feedback about darkrun itself.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ReportInput {
    /// The synthesized report (what happened, expected, repro).
    pub message: String,
    /// Optional contact email.
    #[serde(default)]
    pub contact_email: Option<String>,
    /// Optional reporter name.
    #[serde(default)]
    pub name: Option<String>,
}

/// Input for `darkrun_gate_review` — review the working tree before a gate.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GateReviewInput {
    /// The run slug (for context; the diff is the repo working tree).
    #[serde(default)]
    pub slug: Option<String>,
}

/// Empty input for tools that take no arguments.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct NoInput {}

/// Input for `darkrun_backlog` — manage the project backlog.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct BacklogInput {
    /// `list` (default) / `add` / `review` / `promote`.
    #[serde(default)]
    pub action: Option<String>,
    /// The idea text, for `add`.
    #[serde(default)]
    pub description: Option<String>,
    /// The item id, for `promote`.
    #[serde(default)]
    pub id: Option<String>,
}

/// Input for `darkrun_scaffold` — generate an editable custom artifact.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ScaffoldInput {
    /// `factory` / `station` / `worker` / `reviewer`.
    pub kind: String,
    /// The artifact name.
    pub name: String,
    /// The parent factory (required for station/worker/reviewer).
    #[serde(default)]
    pub factory: Option<String>,
    /// The parent station (required for worker/reviewer).
    #[serde(default)]
    pub station: Option<String>,
}

/// Input for `darkrun_setup` — detect (and optionally write) project settings.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SetupInput {
    /// When true, write `.darkrun/settings.yml`; otherwise detect only.
    #[serde(default)]
    pub apply: bool,
}

/// Input for `darkrun_run_reset` — wipe a station or whole run.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunResetInput {
    /// The run slug.
    pub slug: String,
    /// The station to wipe; omit to reset the whole run.
    #[serde(default)]
    pub station: Option<String>,
    /// Must be true to actually delete; otherwise a dry run.
    #[serde(default)]
    pub confirm: bool,
}

/// Input for `darkrun_unit_reset` — return a wedged unit to a fresh pending state.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct UnitResetInput {
    /// The run slug.
    pub slug: String,
    /// The unit slug to reset.
    pub unit: String,
    /// Must be true to actually reset; otherwise a dry run reporting what it would clear.
    #[serde(default)]
    pub confirm: bool,
}

/// Input for `darkrun_station_drop` — drop an optional station at arrival.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct StationDropInput {
    /// The run slug.
    pub slug: String,
    /// The station to drop (must be the ACTIVE, optional, not-yet-started one).
    pub station: String,
}

/// Input for `darkrun_run_composite` — create a multi-factory composite run.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunCompositeInput {
    /// URL-safe run slug.
    pub slug: String,
    /// Optional human-readable title.
    #[serde(default)]
    pub title: Option<String>,
    /// The parts (TWO or more): each a factory plus the station subset it
    /// walks (empty = that factory's full line).
    pub parts: Vec<CompositePartInput>,
    /// Sync points: `then` handles hold until every `wait` handle completes.
    /// Handles are `factory:station`.
    #[serde(default)]
    pub sync: Vec<SyncPointInput>,
}

/// One composite part on the create input.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CompositePartInput {
    /// The factory this part runs.
    pub factory: String,
    /// The station subset (empty = full line).
    #[serde(default)]
    pub stations: Vec<String>,
}

/// One sync point on the create input.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SyncPointInput {
    /// `factory:station` handles that must complete first.
    pub wait: Vec<String>,
    /// `factory:station` handles released once `wait` completes.
    pub then: Vec<String>,
}

/// Input for `darkrun_composite_stamp` — stamp the coordination ledger.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CompositeStampInput {
    /// The composite run slug.
    pub slug: String,
    /// The `factory:station` handle being stamped.
    pub handle: String,
    /// The progress note (`started`, `completed`, or free-form).
    pub note: String,
}

/// Input for `darkrun_debug` — admin recovery ops on a wedged run.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct DebugInput {
    /// The run slug.
    pub slug: String,
    /// The op: `preview_cursor` | `force_station_complete` | `set_run_field` |
    /// `reset_drift` | `mutate_feedback`.
    pub op: String,
    /// The station, for `force_station_complete`.
    #[serde(default)]
    pub station: Option<String>,
    /// The field name, for `set_run_field` (`mode` | `active_station`).
    #[serde(default)]
    pub field: Option<String>,
    /// The new value, for `set_run_field`; or the new status, for `mutate_feedback`.
    #[serde(default)]
    pub value: Option<String>,
    /// The feedback id, for `mutate_feedback`.
    #[serde(default)]
    pub feedback_id: Option<String>,
    /// Why the bypass is needed (required on every mutating op).
    #[serde(default)]
    pub reason: Option<String>,
    /// Must be true to apply a mutating op.
    #[serde(default)]
    pub confirm: bool,
}

/// Input for `darkrun_feedback_list`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackListInput {
    /// The run slug.
    pub slug: String,
    /// When true, include settled (terminal) items. Defaults to including all.
    #[serde(default = "default_true")]
    pub include_settled: bool,
}

fn default_true() -> bool {
    true
}

/// Input for feedback id-scoped tools (`resolve`/`reject`/`move`/`severity`).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackResolveInput {
    /// The run slug.
    pub slug: String,
    /// The feedback id (e.g. `fb-01`).
    pub feedback_id: String,
    /// The terminal status to apply: `addressed`/`answered`/`non_actionable`/`closed`.
    #[serde(default = "default_addressed")]
    pub status: String,
    /// Optional closure reply — what was done to resolve the finding. Recorded
    /// on the item and surfaced to the requester. When set with a `closed`
    /// status, the finding's `invalidates` roles are re-opened on its station's
    /// units so the gate re-fires.
    #[serde(default)]
    pub reply: Option<String>,
}

fn default_addressed() -> String {
    "addressed".to_string()
}

/// Input for `darkrun_feedback_reject`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackRejectInput {
    /// The run slug.
    pub slug: String,
    /// The feedback id.
    pub feedback_id: String,
    /// Why the finding is invalid/stale.
    pub reason: String,
}

/// Input for `darkrun_feedback_move`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackMoveInput {
    /// The run slug.
    pub slug: String,
    /// The feedback id.
    pub feedback_id: String,
    /// The station to relocate the finding to.
    pub to_station: String,
}

/// Input for `darkrun_feedback_set_targets`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FeedbackSetTargetsInput {
    /// The run slug.
    pub slug: String,
    /// The feedback id.
    pub feedback_id: String,
    /// The review/approval role slugs this finding invalidates on close — the
    /// signed slots the change actually undercut. Empty marks it cosmetic.
    pub invalidates: Vec<String>,
}

/// Input for `darkrun_run_list`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunListInput {
    /// When true, include archived runs. Defaults to false.
    #[serde(default)]
    pub include_archived: bool,
}

/// Input for `darkrun_run_archive`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunArchiveInput {
    /// The run slug.
    pub slug: String,
    /// Set the archived flag (true to archive, false to restore). Defaults to true.
    #[serde(default = "default_true")]
    pub archived: bool,
}

/// Input for `darkrun_factory_detail`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct FactoryRef {
    /// The factory name (e.g. `software`).
    pub factory: String,
}

// ── Visual-session tool input schemas ───────────────────────────────────

/// One selectable option in a `darkrun_question` — an optionally-image-backed
/// design choice the operator can pick.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct QuestionOptionInput {
    /// Canonical option id echoed back in the answer's `selected[]`.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Optional generated-image URL (a mockup / design option to pick among).
    /// When `image_url_light` is also given, this is the **dark-theme** variant.
    #[serde(default)]
    pub image_url: Option<String>,
    /// Optional **light-theme** variant of `image_url`. Set this when the option
    /// has distinct light/dark mockups so the operator sees the one matching
    /// their theme; leave unset for a single theme-neutral image.
    #[serde(default)]
    pub image_url_light: Option<String>,
    /// Optional longer description rendered under the label.
    #[serde(default)]
    pub description: Option<String>,
}

/// Input for `darkrun_question` — emit a VISUAL QUESTION the operator answers.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct QuestionInput {
    /// The run slug the session belongs to.
    pub slug: String,
    /// Optional title rendered above the prompt.
    #[serde(default)]
    pub title: Option<String>,
    /// The question prompt (required).
    pub prompt: String,
    /// Optional markdown context preamble.
    #[serde(default)]
    pub context: Option<String>,
    /// The selectable options (at least one required).
    pub options: Vec<QuestionOptionInput>,
    /// Whether more than one option may be selected. Defaults to false.
    #[serde(default)]
    pub multi_select: bool,
    /// Reference image URLs the question annotates (distinct from per-option
    /// images).
    #[serde(default)]
    pub image_urls: Vec<String>,
}

/// One design archetype card in a `darkrun_direction` — an image-backed design
/// direction the operator chooses + annotates.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ArchetypeInput {
    /// Canonical archetype id echoed back as `chosen_archetype`.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Generated preview-image URL (required). When `image_url_light` is also
    /// given, this is the **dark-theme** variant.
    pub image_url: String,
    /// Optional **light-theme** variant of `image_url`. Set this when the
    /// archetype has distinct light/dark mockups so the operator sees the one
    /// matching their theme; leave unset for a single theme-neutral preview.
    #[serde(default)]
    pub image_url_light: Option<String>,
    /// Description of the design direction this archetype represents.
    pub description: String,
}

/// Input for `darkrun_direction` — emit a DESIGN DIRECTION session.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct DirectionInput {
    /// The run slug the session belongs to.
    pub slug: String,
    /// Optional title rendered above the prompt.
    #[serde(default)]
    pub title: Option<String>,
    /// The prompt rendered above the archetype cards (required).
    pub prompt: String,
    /// Optional markdown preamble.
    #[serde(default)]
    pub context: Option<String>,
    /// The design archetypes to choose between (at least one required).
    pub archetypes: Vec<ArchetypeInput>,
}

/// One selectable option in a `darkrun_picker`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct PickerOptionInput {
    /// Canonical id echoed back on selection.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether the option hides behind a "show all" expansion.
    #[serde(default)]
    pub secondary: Option<bool>,
}

/// Input for `darkrun_picker` — emit a blocking selection among options.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct PickerInput {
    /// The run slug the session belongs to.
    pub slug: String,
    /// The selection kind: `factory`/`mode`/`station`/`confirm`/`url_input`.
    pub kind: String,
    /// Title (required).
    pub title: String,
    /// Prompt text (required).
    pub prompt: String,
    /// Selectable options (at least one required).
    pub options: Vec<PickerOptionInput>,
}

/// Input for the `darkrun_*_result` readers — read back a visual session's
/// submitted answer/selection.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SessionResultInput {
    /// The run slug the session belongs to.
    pub slug: String,
    /// The session id minted when the session was created.
    pub session_id: String,
}

/// Input for `darkrun_await` — block until an operator decides a gate/session.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct AwaitInput {
    /// The session id to await — a run slug's review session, or an interactive
    /// session id (`q-NN`/`d-NN`/`p-NN`) minted by a visual prompt.
    pub session_id: String,
    /// How long to block before returning `pending` (bounded long-poll, so the
    /// MCP client doesn't time out the call). Defaults to ~30s; re-call to keep
    /// waiting.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Default await block window (ms) — a bounded long-poll: short enough that the
/// MCP client won't time the request out, long enough to catch most decisions
/// in one call. The agent re-calls on `pending` to keep waiting.
const DEFAULT_AWAIT_TIMEOUT_MS: u64 = 30_000;

/// Input for `darkrun_run_surface` — classify or read a run's verification
/// surface. With `surface` set, the run is classified (and persisted onto the
/// frontmatter); omitted, the tool just reads the current classification.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RunSurfaceInput {
    /// The run slug.
    pub slug: String,
    /// The surface token to classify the run as. One of `library`, `api`,
    /// `web_ui` (or `web-ui`/`webui`), `tui`, `cli`, `desktop`, `mobile`,
    /// `data`. Omit to read the current surface without changing it.
    #[serde(default)]
    pub surface: Option<String>,
}

/// Input for `darkrun_human_write` — an operator-delegated project-file write.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct HumanWriteInput {
    /// The project-relative path to write (no absolute paths, no `..`, not under
    /// `.darkrun/`).
    pub path: String,
    /// The file content to write.
    pub content: String,
}

/// Input for `darkrun_external_ref` — set or read a run's cross-system handles.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ExternalRefInput {
    /// The run slug.
    pub slug: String,
    /// The handle name: `ticket`, `pr_url` (or `pr`), `design`, or any custom
    /// label (stored under `other`). Omit `key` to read all handles.
    #[serde(default)]
    pub key: Option<String>,
    /// The handle value to set. An empty string clears the handle. Ignored when
    /// `key` is omitted (read).
    #[serde(default)]
    pub value: Option<String>,
}

/// Input for `darkrun_proof_attach` — attach surface-routed objective evidence
/// (the Prove station's NUMBERS) to a run.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ProofAttachInput {
    /// The run slug.
    pub slug: String,
    /// The objective proof object. Its `surface` must match the run's
    /// classified surface. Shape: `{ "surface": "web_ui", "web": { "vitals":
    /// {"lcp": 1200.0, ...}, "audits": [{"name": "contrast", "value": "4.8:1",
    /// "pass": true}], "screenshot_url": "..." } }` for visual surfaces, or
    /// `{ "surface": "api", "bench": { "p50": .., "p95": .., "p99": ..,
    /// "throughput": .., "samples": .. } }` for bench surfaces. A terminal
    /// (cli/tui) surface carries a screenshot-only `web` block.
    pub proof: serde_json::Value,
    /// The station the proof was measured at (e.g. `prove`). Omit for a
    /// run-level proof.
    #[serde(default)]
    pub station: Option<String>,
}

/// Input for `darkrun_proof_get` — read a run's attached objective proof.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct ProofGetInput {
    /// The run slug.
    pub slug: String,
    /// The station whose proof to read. Falls back to the run-level proof when
    /// the station has none; omit to read the run-level proof directly.
    #[serde(default)]
    pub station: Option<String>,
}

fn parse_status_arg(raw: &str) -> Option<Status> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pending" => Some(Status::Pending),
        "active" => Some(Status::Active),
        "in_progress" | "inprogress" => Some(Status::InProgress),
        "completed" => Some(Status::Completed),
        "blocked" => Some(Status::Blocked),
        _ => None,
    }
}

fn parse_feedback_status_arg(raw: &str) -> Option<FeedbackStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pending" => Some(FeedbackStatus::Pending),
        "fixing" => Some(FeedbackStatus::Fixing),
        "addressed" => Some(FeedbackStatus::Addressed),
        "answered" => Some(FeedbackStatus::Answered),
        "non_actionable" | "nonactionable" => Some(FeedbackStatus::NonActionable),
        "escalated" => Some(FeedbackStatus::Escalated),
        "closed" => Some(FeedbackStatus::Closed),
        "rejected" => Some(FeedbackStatus::Rejected),
        _ => None,
    }
}

/// Parse a `WorkItemInput` into the typed `WorkItem`.
fn parse_work_item(
    input: &WorkItemInput,
) -> std::result::Result<darkrun_api::annotation::WorkItem, String> {
    use darkrun_api::annotation::WorkItemKind;
    let kind = match input.kind.trim().to_ascii_lowercase().as_str() {
        "unit" => WorkItemKind::Unit,
        "output" => WorkItemKind::Output,
        "station" => WorkItemKind::Station,
        other => return Err(format!("invalid work_item kind: {other}")),
    };
    Ok(darkrun_api::annotation::WorkItem {
        kind,
        id: input.id.clone(),
        station: input.station.clone(),
    })
}

/// Deserialize an optional JSON value into a typed `T`, tagging the error with
/// the field `label`. `None` passes through as `Ok(None)`.
fn opt_from_value<T: serde::de::DeserializeOwned>(
    label: &str,
    v: Option<serde_json::Value>,
) -> std::result::Result<Option<T>, String> {
    match v {
        Some(val) => serde_json::from_value(val)
            .map(Some)
            .map_err(|e| format!("invalid {label}: {e}")),
        None => Ok(None),
    }
}

/// Parse the optional `author` string into an `AuthorType` (default: human).
fn parse_author(raw: Option<&str>) -> std::result::Result<darkrun_api::common::AuthorType, String> {
    use darkrun_api::common::AuthorType;
    match raw.map(|s| s.trim().to_ascii_lowercase()) {
        None => Ok(AuthorType::Human),
        Some(s) => match s.as_str() {
            "human" => Ok(AuthorType::Human),
            "agent" => Ok(AuthorType::Agent),
            "system" => Ok(AuthorType::System),
            other => Err(format!("invalid author: {other}")),
        },
    }
}

// ── Tool handlers ───────────────────────────────────────────────────────

#[tool_router]
impl DarkrunServer {
    /// Start a new run: seed `.darkrun/<slug>/` state at the factory's first
    /// station and return the run.
    #[tool(
        name = "darkrun_run_new",
        description = "Start a new darkrun Run on a factory, seeding .darkrun state at the first station."
    )]
    pub fn darkrun_run_new(
        &self,
        Parameters(input): Parameters<RunStartInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        // NAME FIRST: a call with no slug returns the pre-elaboration
        // instruction, not an error. The agent prelaborates the request into a
        // concise title + url-safe slug, then calls back with them — the only
        // input run creation needs (the branch + run dir key off the slug).
        if input.slug.trim().is_empty() {
            return ok_json(&serde_json::json!({
                "status": "needs_name",
                "note": "Prelaborate the request into a concise human title and a url-safe \
                         kebab-case slug (derive it from the title), then call \
                         darkrun_run_new { slug, title }. Don't pass factory / mode / size — \
                         the engine elicits those next as visual pickers.",
            }));
        }
        let store = self.store();
        // The fast path for a fully-specified call (a script, darkrun-dark,
        // tests): all three axes given -> start the run directly, no pickers.
        if !input.factory.trim().is_empty()
            && !input.mode.trim().is_empty()
            && !input.size.trim().is_empty()
        {
            // Reject a typo'd `--mode` rather than silently coercing it to `solo`
            // (the wrong review posture). Size is validated inside `run_start`.
            let Some(mode) = Mode::parse_strict(&input.mode) else {
                return Ok(err_text(format!(
                    "unknown run mode '{}': expected one of team, solo, or dark",
                    input.mode
                )));
            };
            return match run_start(
                &store,
                &input.slug,
                &input.factory,
                input.title.clone(),
                mode,
                &input.size,
            ) {
                Ok(run) => ok_json(&run),
                Err(e) => Ok(err_text(e)),
            };
        }
        // The normal (name-only) path: create the run NOW so it exists and lists
        // immediately, then elicit factory -> mode -> size via pickers.
        self.begin_run_setup(&store, &input)
    }

    /// Create the run in SETUP and raise the first selection's picker. The run
    /// is written immediately (so it lists), seeded with any axes that WERE
    /// provided; the operator's picks write onto its frontmatter `setup` block,
    /// and the next `darkrun_advance` raises the following picker or starts it.
    fn begin_run_setup(
        &self,
        store: &StateStore,
        input: &RunStartInput,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let seed = |v: &str| (!v.trim().is_empty()).then(|| v.trim().to_string());
        // Create the run NOW if it doesn't exist (seeded with any provided
        // axes); else seed any newly-provided axes onto its existing block.
        if store.read_run(&input.slug).is_err() {
            let setup = darkrun_core::domain::RunSetup {
                factory: seed(&input.factory),
                mode: seed(&input.mode),
                size: seed(&input.size),
            };
            if let Err(e) = run_create_pending(store, &input.slug, input.title.clone(), setup) {
                return Ok(err_text(e));
            }
        } else {
            for (k, v) in [
                ("factory", &input.factory),
                ("mode", &input.mode),
                ("size", &input.size),
            ] {
                if !v.trim().is_empty() {
                    let _ = store.set_run_setup_selection(&input.slug, k, v.trim());
                }
            }
        }
        let setup = store.read_run_setup(&input.slug).unwrap_or_default();
        match setup.first_unset() {
            Some(kind) => {
                sessions::raise_setup_picker(
                    &self.sessions,
                    &input.slug,
                    input.title.as_deref(),
                    kind,
                );
                let desktop = self.surface_desktop(&input.slug);
                ok_json(&serde_json::json!({
                    "status": "awaiting_setup",
                    "selecting": kind,
                    "slug": input.slug,
                    "note": format!(
                        "Run created. The operator is choosing the {kind} in the desktop. \
                         Drive darkrun_advance once they've picked — the engine elicits \
                         factory \u{2192} mode \u{2192} size, then starts the run."
                    ),
                    "desktop": desktop,
                }))
            }
            // All three were supplied — start the run now.
            None => match self.finalize_run_setup(store, &input.slug) {
                Ok(run) => ok_json(&run),
                Err(e) => Ok(err_text(e)),
            },
        }
    }

    /// Start the real run from a completed frontmatter `setup` block: run the
    /// normal `run_start` (which overwrites the doc with the full config and so
    /// drops the setup block). Returns the started run.
    fn finalize_run_setup(
        &self,
        store: &StateStore,
        slug: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let setup = store
            .read_run_setup(slug)
            .ok_or_else(|| format!("no setup in progress for run '{slug}'"))?;
        let title = store.read_run(slug).ok().and_then(|r| r.frontmatter.title);
        let factory = setup.factory.clone().unwrap_or_default();
        let mode = Mode::from_label(&setup.mode.clone().unwrap_or_default());
        let size = setup.size.clone().unwrap_or_default();
        let run = run_start(store, slug, &factory, title, mode, &size).map_err(|e| e.to_string())?;
        serde_json::to_value(&run).map_err(|e| e.to_string())
    }

    /// Deprecated alias of `darkrun_run_new` — kept for one release.
    #[tool(name = "darkrun_run_start", description = "Deprecated alias of darkrun_run_new.")]
    pub fn darkrun_run_start_alias(
        &self,
        params: Parameters<RunStartInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.darkrun_run_new(params)
    }

    /// Drive one workflow tick and return the next action the agent should
    /// perform. Three-track priority: drift -> feedback -> run.
    #[tool(
        name = "darkrun_advance",
        description = "Advance the run one tick; returns the next structured action (drift -> feedback -> run)."
    )]
    pub async fn darkrun_advance(
        &self,
        Parameters(input): Parameters<RunRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        // Run still in SETUP: drive the factory -> mode -> size picker chain.
        // Each tick raises the next unset selection's picker (idempotent), and
        // once all three are chosen, materializes the run and falls through to
        // the normal walk.
        if let Some(setup) = store.read_run_setup(&input.slug) {
            match setup.first_unset() {
                Some(kind) => {
                    let title = store.read_run(&input.slug).ok().and_then(|r| r.frontmatter.title);
                    sessions::raise_setup_picker(
                        &self.sessions,
                        &input.slug,
                        title.as_deref(),
                        kind,
                    );
                    self.surface_desktop_once(&input.slug);
                    return ok_json(&serde_json::json!({
                        "status": "awaiting_setup",
                        "selecting": kind,
                        "slug": input.slug,
                        "note": format!(
                            "Waiting on the operator to choose the run's {kind} in the \
                             desktop. Re-run darkrun_advance once they have."
                        ),
                    }));
                }
                None => {
                    if let Err(e) = self.finalize_run_setup(&store, &input.slug) {
                        return Ok(err_text(e));
                    }
                    // Fall through to the first real tick of the started run.
                }
            }
        }
        match run_tick(&store, &input.slug) {
            Ok(tick) => {
                // The desktop comes up with the work, not at the first gate:
                // the first tick of this engine process surfaces it (live
                // mirror from here on), and later ticks leave it alone.
                self.surface_desktop_once(&input.slug);
                // adapt_tick surfaces the run and raises the desktop for a gate,
                // so the decision surface exists (and the review session is
                // registered under the slug) BEFORE we hold on it below.
                let adapted = self.adapt_tick(tick);
                // HOLD at a live operator gate: block until the operator decides,
                // then re-tick past it. A dark / autonomous / headless run is not
                // held — `advance_gate_hold` returns None and we fall through to
                // return the gate action immediately (today's behavior).
                if let Some(result) = self
                    .advance_gate_hold(
                        &store,
                        &input.slug,
                        &adapted.action,
                        std::time::Duration::from_millis(DEFAULT_AWAIT_TIMEOUT_MS),
                    )
                    .await
                {
                    return result;
                }
                ok_json(&adapted)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Deprecated alias of `darkrun_advance` — kept for one release.
    #[tool(name = "darkrun_tick", description = "Deprecated alias of darkrun_advance.")]
    pub async fn darkrun_tick_alias(
        &self,
        params: Parameters<RunRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.darkrun_advance(params).await
    }

    /// Show a run's frontmatter, derived state, and current position.
    #[tool(
        name = "darkrun_run_inspect",
        description = "Show a run: frontmatter, derived station state, and the current cursor position. Omit `slug` to infer the run from the current darkrun/<slug>/… branch, the active run, or the sole run."
    )]
    pub fn darkrun_run_inspect(
        &self,
        Parameters(input): Parameters<RunShowRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let Some(slug) = self.resolve_run_slug(&store, input.slug.as_deref()) else {
            return Ok(err_text(
                "No run given and none could be inferred — pass a slug, or run this \
                 from a darkrun/<slug>/… worktree (no active run is set).",
            ));
        };
        let run = match store.read_run(&slug) {
            Ok(r) => r,
            Err(e) => return Ok(err_text(e)),
        };
        let state = store.read_state(&slug).ok().flatten();
        let position = crate::position::derive_position(&store, &slug).ok();
        // Bring up the desktop interface: raise the run's review surface, then
        // LAUNCH the desktop app pointed at it when none is already connected.
        // The desktop is the only interactive surface darkrun drives. The
        // structured state is returned too, for the agent.
        let _ = crate::sessions::create_show(&self.sessions, &store, &slug);
        let desktop = self.surface_desktop(&slug);
        ok_json(&serde_json::json!({
            "run": run,
            "state": state,
            "position": position,
            // G4b: where the run's stable branch stands vs the default branch
            // (not_forked / up_to_date / ahead / merged / diverged).
            "run_main_status": crate::lifecycle::run_main_status(&store, &slug),
            "showing": {
                "surface": "desktop",
                "session_id": slug,
                "port": self.announced_addr.map(|a| a.port()),
                "desktop": desktop,
            },
        }))
    }

    /// Deprecated alias of `darkrun_run_inspect` — kept for one release.
    #[tool(name = "darkrun_run_show", description = "Deprecated alias of darkrun_run_inspect.")]
    pub fn darkrun_run_show_alias(
        &self,
        params: Parameters<RunShowRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.darkrun_run_inspect(params)
    }

    /// Surface the desktop for `slug`: reuse a connected app, else launch one
    /// pointed at the run. F5: presence carries a grace window, so a
    /// backgrounded window or a network blip doesn't respawn the desktop.
    ///
    /// When NO desktop is connected, the result also carries a `web_url` — the
    /// `app.darkrun.ai` universal link, deep-linked to this run. That's the
    /// fallback for an operator driving the engine from a context that can't pop
    /// a native window (mobile Claude Code, web Claude Code, a launch that timed
    /// out / wasn't found): the agent shows the URL and the operator opens the
    /// run in the installed app, or the web build, from any device.
    fn surface_desktop(&self, slug: &str) -> serde_json::Value {
        // Any surfacing counts toward the once-per-process tick launch.
        self.desktop_surfaced
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Gate-surfacing decision (notify-and-await): hold when a human surface
        // is already live FOR THIS RUN. A desktop subscribed to the run's
        // session (or one within its grace window) gets the raised session from
        // the live mirror, and a push-acked device proved it received the gate
        // notification. Only launch when neither holds. Presence is per-run
        // (F12): a viewer on another run does not count.
        if let crate::desktop::SurfaceMode::Await =
            crate::desktop::surface_mode(self.sessions.presence_for(slug), self.sessions.has_ack(slug))
        {
            eprintln!(
                "darkrun: surface_desktop '{slug}': human surface live (present or push-acked) — holding, not relaunching"
            );
            return serde_json::json!({ "status": "connected" });
        }
        eprintln!("darkrun: surface_desktop '{slug}': no live human surface — launching desktop app");
        let mut result = if let Some(addr) = self.announced_addr {
            self.launch_desktop(addr.port(), slug)
        } else {
            serde_json::json!({ "status": "no_engine_port" })
        };
        // No local app showed the run — hand the operator the device-agnostic
        // deep link so they can open it on web/mobile.
        if let Some(o) = result.as_object_mut() {
            o.insert("web_url".to_string(), run_web_url(slug).into());
        }
        result
    }

    /// Surface the desktop at most ONCE per engine process outside an explicit
    /// gate: the engine brings the app up as soon as work is live (boot with an
    /// active run, or the first tick), but routine ticks never re-open an app
    /// the operator closed. Gates keep their unconditional surfacing.
    pub fn surface_desktop_once(&self, slug: &str) {
        if !self
            .desktop_surfaced
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = self.surface_desktop(slug);
        }
    }

    /// Whether the desktop has been surfaced this engine process (boot, first
    /// tick, or a gate). Observability for embedders + tests.
    pub fn desktop_surfaced(&self) -> bool {
        self.desktop_surfaced
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Return an awaiting-session handle with the desktop surface status
    /// merged in. Every gate that waits on the operator goes through this: a
    /// raised session nobody can see is a hang, so raising one launches the
    /// desktop when it isn't already connected.
    fn ok_awaiting_surfaced<T: serde::Serialize>(
        &self,
        slug: &str,
        awaiting: &T,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let desktop = self.surface_desktop(slug);
        let mut v = serde_json::to_value(awaiting).unwrap_or(serde_json::Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.insert("desktop".to_string(), desktop);
        }
        ok_json(&v)
    }

    /// Launch the desktop app pointed at `slug` over the engine's announced
    /// `port`, returning a status JSON. Excluded from coverage: every arm either
    /// spawns a GUI process, kicks off a `cargo build`, or probes the filesystem
    /// for the bundled binary — none of which is exercisable in-process.
    #[cfg(not(tarpaulin_include))]
    fn launch_desktop(&self, port: u16, slug: &str) -> serde_json::Value {
        match crate::desktop::spawn(self.repo_root.as_ref(), port, Some(slug)) {
            crate::desktop::Launch::Launched(bin) => serde_json::json!({
                "status": "launched",
                "bin": bin.to_string_lossy(),
            }),
            crate::desktop::Launch::Building => serde_json::json!({
                "status": "building",
                "note": "Compiling darkrun-desktop for your arch; the app opens when the build finishes.",
            }),
            crate::desktop::Launch::NotFound => serde_json::json!({
                "status": "not_found",
                "hint": "darkrun-desktop binary not found — set DARKRUN_DESKTOP or build it (cargo build -p darkrun-desktop)",
            }),
        }
    }

    /// List a run's units with their status and station.
    #[tool(
        name = "darkrun_unit_list",
        description = "List a run's units with status, station, and dependencies."
    )]
    pub fn darkrun_unit_list(
        &self,
        Parameters(input): Parameters<RunRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match store.read_units(&input.slug) {
            // Each unit carries its concurrency `sha`, so the agent can read here
            // then guard an overwrite via darkrun_unit_update.
            Ok(units) => {
                let with_sha: Vec<serde_json::Value> = units
                    .iter()
                    .map(|u| {
                        let sha = store
                            .artifact_sha(&store.unit_path(&input.slug, &u.slug))
                            .unwrap_or_default();
                        let mut v = serde_json::to_value(u).unwrap_or(serde_json::Value::Null);
                        if let Some(o) = v.as_object_mut() {
                            o.insert("sha".to_string(), sha.into());
                        }
                        v
                    })
                    .collect();
                ok_json(&with_sha)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    /// List every factory available in this build, with their station plans.
    #[tool(
        name = "darkrun_factory_list",
        description = "List available factories and their ordered station plans."
    )]
    pub fn darkrun_factory_list(&self) -> std::result::Result<CallToolResult, ErrorData> {
        let factories: Vec<_> = list_factories()
            .into_iter()
            .map(|f| {
                serde_json::json!({
                    "name": f.name,
                    "stations": f.stations.iter().map(|s| serde_json::json!({
                        "name": s.name,
                        "kills": s.kills,
                        "artifact": s.artifact,
                        "workers": s.workers,
                        "reviewers": s.reviewers,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        ok_json(&factories)
    }

    /// Apply an operator decision to the active station's Checkpoint and
    /// re-tick. `approved` advances; otherwise the station holds and rework
    /// routes back as feedback.
    #[tool(
        name = "darkrun_checkpoint_decide",
        description = "Decide the active station's checkpoint: approve to advance, or reject to hold and route rework."
    )]
    pub fn darkrun_checkpoint_decide(
        &self,
        Parameters(input): Parameters<CheckpointDecideInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match checkpoint_decide(&store, &input.slug, input.approved, input.feedback.clone()) {
            Ok(tick) => ok_json(&self.adapt_tick(tick)),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Units ────────────────────────────────────────────────────────────

    /// Read a single unit's frontmatter and body.
    #[tool(
        name = "darkrun_unit_get",
        description = "Read one unit: its frontmatter (status, station, deps, worker) and body."
    )]
    pub fn darkrun_unit_get(
        &self,
        Parameters(input): Parameters<UnitRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match units::get(&store, &input.slug, &input.unit) {
            Ok(unit) => unit_response(&store, &input.slug, &unit),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Decompose a station into a new pending unit.
    #[tool(
        name = "darkrun_unit_create",
        description = "Create a new pending unit on a station. Write the FULL definition: a markdown spec body (goal, completion criteria each paired with a literal verify command, files touched, out-of-scope), declared inputs/outputs (paths), depends_on (the only thing the scheduler sequences on), and executable quality_gates when outputs are declared."
    )]
    pub fn darkrun_unit_create(
        &self,
        Parameters(input): Parameters<UnitCreateInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let spec = units::UnitSpec {
            title: input.title.clone(),
            body: input.body.clone(),
            depends_on: input.depends_on.clone(),
            inputs: input.inputs.clone(),
            outputs: input.outputs.clone(),
            quality_gates: input
                .quality_gates
                .as_ref()
                .map(|gs| gs.iter().map(QualityGateInput::to_domain).collect()),
            model: input.model.clone(),
            unit_type: input.unit_type.clone(),
        };
        match units::create(&store, &input.slug, &input.unit, &input.station, spec) {
            Ok(unit) => unit_response(&store, &input.slug, &unit),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Apply a corrective, field-scoped update to a unit.
    #[tool(
        name = "darkrun_unit_update",
        description = "Update a unit's fields. Structural edits (deps/inputs) require the unit be pending."
    )]
    pub fn darkrun_unit_update(
        &self,
        Parameters(input): Parameters<UnitUpdateInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let status = match &input.status {
            Some(s) => match parse_status_arg(s) {
                Some(st) => Some(st),
                None => return Ok(err_text(format!("invalid status: {s}"))),
            },
            None => None,
        };
        let upd = units::UnitUpdate {
            status,
            depends_on: input.depends_on.clone(),
            worker: input.worker.clone(),
            inputs: input.inputs.clone(),
            outputs: input.outputs.clone(),
            body: input.body.clone(),
            quality_gates: input
                .quality_gates
                .as_ref()
                .map(|gs| gs.iter().map(QualityGateInput::to_domain).collect()),
            model: input.model.clone(),
            expected_sha: input.expected_sha.clone(),
        };
        match units::update(&store, &input.slug, &input.unit, upd) {
            Ok(unit) => unit_response(&store, &input.slug, &unit),
            Err(e) => Ok(artifact_write_error(e)),
        }
    }

    /// Record one Pass beat on a unit: the worker, its advance/reject result,
    /// and the **handoff note** that carries the story to the next worker.
    #[tool(
        name = "darkrun_unit_beat",
        description = "Record one Pass beat (Make/Challenge/Resolve): worker + result (advance|reject|skip) + a handoff note (required on reject and skip). Every declared worker must advance or be explicitly skipped before the Pass loop completes — a beat you do not run must be recorded as a skip with a reason, never left absent. The note is threaded into the next worker's dispatch and surfaced to the operator and reflection. Pass count is derived from the iteration history."
    )]
    pub fn darkrun_unit_beat(
        &self,
        Parameters(input): Parameters<UnitIterateInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let result = match input.result.trim().to_ascii_lowercase().as_str() {
            "advance" => darkrun_core::domain::IterationResult::Advance,
            "reject" => darkrun_core::domain::IterationResult::Reject,
            "skip" => darkrun_core::domain::IterationResult::Skip,
            other => {
                return Ok(err_text(format!(
                    "invalid result `{other}` (want advance|reject|skip)"
                )))
            }
        };
        // A reject without a reason is exactly the story-loss this records
        // against — and so is a skip. Waiving a beat is a legitimate call; doing
        // it silently is how a unit ends up "complete" with its pipeline jumped.
        if matches!(
            result,
            darkrun_core::domain::IterationResult::Reject
                | darkrun_core::domain::IterationResult::Skip
        ) && input.note.as_deref().map(str::trim).unwrap_or("").is_empty()
        {
            let what = match result {
                darkrun_core::domain::IterationResult::Reject => {
                    "a reject must carry a note explaining why it bounced"
                }
                _ => "a skip must carry a note explaining why this beat was waived",
            };
            return Ok(err_text(what));
        }
        let store = self.store();
        match units::record_iteration(
            &store,
            &input.slug,
            &input.unit,
            &input.worker,
            result,
            input.note.clone(),
            input.next_worker.clone(),
        ) {
            Ok(unit) => ok_json(&unit),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Deprecated alias of `darkrun_unit_beat` — kept for one release.
    #[tool(name = "darkrun_unit_iterate", description = "Deprecated alias of darkrun_unit_beat.")]
    pub fn darkrun_unit_iterate_alias(
        &self,
        params: Parameters<UnitIterateInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.darkrun_unit_beat(params)
    }

    /// Record a quality-gate result on a unit — the objective check the unit's
    /// work must pass before it can leave Manufacture.
    #[tool(
        name = "darkrun_quality_gate_record",
        description = "Record a unit's quality-gate result: gate name + status (pass|fail|env_blocked). You run the command (you have a shell); this records and enforces it. A unit can't pass Audit until every declared gate is pass (or deferred-to-CI). A repeatedly env_blocked gate auto-defers to CI so it can't wedge the run."
    )]
    pub fn darkrun_quality_gate_record(
        &self,
        Parameters(input): Parameters<GateRecordInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        use darkrun_core::domain::GateStatus;
        let status = match input.status.trim().to_ascii_lowercase().as_str() {
            "pass" | "passed" => GateStatus::Pass,
            "fail" | "failed" => GateStatus::Fail,
            "env_blocked" | "env-blocked" | "blocked" => GateStatus::EnvBlocked,
            other => {
                return Ok(err_text(format!(
                    "invalid gate status `{other}` (want pass|fail|env_blocked)"
                )))
            }
        };
        let store = self.store();
        match units::record_gate_result(
            &store,
            &input.slug,
            &input.unit,
            &input.gate,
            status,
            input.detail.clone(),
            input.nonce.as_deref(),
        ) {
            Ok(unit) => ok_json(&unit),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Stamp one whole-Run reviewer's sign-off in the run-level review (the
    /// cross-station audit after the final station) — without walking the cursor.
    #[tool(
        name = "darkrun_run_review_stamp",
        description = "Record ONE whole-Run reviewer's sign-off on the integrated run (the cross-station audit after the final station) without advancing — the parallel-safe close for a fanned-out run reviewer. The run holds in run-review until every declared run reviewer is stamped, then seals. File feedback instead of stamping if the run reviewer finds a cross-station problem."
    )]
    pub fn darkrun_run_review_stamp(
        &self,
        Parameters(input): Parameters<RunReviewStampInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::position::run_review_stamp(&store, &input.slug, &input.role) {
            Ok(()) => ok_json(&serde_json::json!({ "ok": true, "role": input.role })),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Record that the operator was involved in shaping this station's spec —
    /// clears the per-station Spec hold so the run advances to Review.
    #[tool(
        name = "darkrun_elaborate_seal",
        description = "Mark a station's spec as elaborated WITH the operator. In team/solo modes the Spec phase holds at every station until you call this — so you involve the operator (darkrun_question / darkrun_direction) in shaping the spec instead of authoring it solo and only surfacing it at the gate. Dark mode pre-elaborates once up front and doesn't need it per station."
    )]
    pub fn darkrun_elaborate_seal(
        &self,
        Parameters(input): Parameters<ElaborateSealInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::position::elaborate_seal(&store, &input.slug, &input.station) {
            Ok(()) => ok_json(&serde_json::json!({ "ok": true, "station": input.station })),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Stamp one reviewer's per-role sign-off across a station's units, WITHOUT
    /// walking the cursor — so parallel reviewers each close their own role
    /// concurrently and the parent ticks once.
    #[tool(
        name = "darkrun_review_stamp",
        description = "Record ONE reviewer role's sign-off (review|approval) across a station's units without advancing the run — the parallel-safe close for a fanned-out reviewer subagent. A station with an open finding is skipped (file the finding instead of stamping). The parent calls darkrun_advance once after all reviewers return."
    )]
    pub fn darkrun_review_stamp(
        &self,
        Parameters(input): Parameters<ReviewStampInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let kind = match input.kind.trim().to_ascii_lowercase().as_str() {
            "review" => units::StampKind::Review,
            "approval" => units::StampKind::Approval,
            other => return Ok(err_text(format!("invalid kind `{other}` (want review|approval)"))),
        };
        let store = self.store();
        // Stations carrying an open (non-terminal) finding are not signed off.
        let open_stations: Vec<String> = match feedback::list(&store, &input.slug) {
            Ok(items) => items
                .into_iter()
                .filter(|f| !feedback::is_terminal(f.status))
                .map(|f| f.station)
                .collect(),
            Err(_) => Vec::new(),
        };
        match units::stamp_role(
            &store, &input.slug, &input.station, &input.role, kind, &open_stations,
        ) {
            Ok(outcome) => ok_json(&serde_json::json!({
                "role": input.role,
                "kind": input.kind,
                "stamped": outcome.stamped,
                "skipped": outcome.skipped,
            })),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Feedback ─────────────────────────────────────────────────────────

    /// File a feedback finding against a station.
    #[tool(
        name = "darkrun_feedback_create",
        description = "Create a pending feedback finding on a station, with an optional severity."
    )]
    pub fn darkrun_feedback_create(
        &self,
        Parameters(input): Parameters<FeedbackCreateInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let severity = match &input.severity {
            Some(s) => match feedback::parse_severity(s) {
                Some(sev) => Some(sev),
                None => return Ok(err_text(format!("invalid severity: {s}"))),
            },
            None => None,
        };
        let origin = input
            .origin
            .as_deref()
            .map(feedback::parse_origin)
            .unwrap_or(darkrun_core::domain::FeedbackOrigin::Unspecified);
        let invalidates = input.invalidates.clone().unwrap_or_default();
        match feedback::create_with_origin(
            &store, &input.slug, &input.station, &input.body, severity, origin, invalidates,
        ) {
            Ok(fb) => ok_json(&fb),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Annotations ──────────────────────────────────────────────────────

    /// Record one annotation — a per-artifact mark (text/image/html/pdf/svg/
    /// video) or the global station note — into the run's annotation store.
    /// Validates the anchor's typed shape against the artifact type, mints the
    /// id + timestamp, and (for an image/html rect mark) crops the marked region
    /// out of the version-pinned artifact to a PNG beside the JSON.
    #[tool(
        name = "darkrun_annotation_submit",
        description = "Record one annotation (a per-artifact text/image/html mark, or the global station note) pinned to the artifact's version; image/html rect marks are cropped to disk for the agent re-reference payload."
    )]
    pub fn darkrun_annotation_submit(
        &self,
        Parameters(input): Parameters<AnnotationSubmitInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let work_item = match parse_work_item(&input.work_item) {
            Ok(w) => w,
            Err(e) => return Ok(err_text(e)),
        };
        let author = match parse_author(input.author.as_deref()) {
            Ok(a) => a,
            Err(e) => return Ok(err_text(e)),
        };
        let artifact = match opt_from_value("artifact", input.artifact) {
            Ok(a) => a,
            Err(e) => return Ok(err_text(e)),
        };
        let anchor = match opt_from_value("anchor", input.anchor) {
            Ok(a) => a,
            Err(e) => return Ok(err_text(e)),
        };
        let expression = match opt_from_value("expression", input.expression) {
            Ok(e) => e,
            Err(e) => return Ok(err_text(e)),
        };
        let suggestion = match opt_from_value("suggestion", input.suggestion) {
            Ok(s) => s,
            Err(e) => return Ok(err_text(e)),
        };
        let ask: darkrun_api::annotation::Ask = match serde_json::from_value(input.ask) {
            Ok(a) => a,
            Err(e) => return Ok(err_text(format!("invalid ask: {e}"))),
        };
        let args = crate::annotation::SubmitArgs {
            author,
            work_item,
            artifact,
            anchor,
            expression,
            comment: input.comment,
            ask,
            suggestion,
        };
        let store = self.store();
        match crate::annotation::submit(&store, self.repo_root.as_ref(), &input.slug, args) {
            Ok(res) => ok_json(&res),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// List the annotations on a work item (or a station), with the open-
    /// severity tally and the checkpoint button steering — the feedback-inbox
    /// data. `should`/`must` flip the primary button to `request_changes`; a
    /// `nit` never blocks.
    #[tool(
        name = "darkrun_annotation_list",
        description = "List annotations on a work item (or station), decorated with the open-severity counts (blocker/high/nit) and the checkpoint button steering (approve vs request_changes)."
    )]
    pub fn darkrun_annotation_list(
        &self,
        Parameters(input): Parameters<AnnotationListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let work_item = match parse_work_item(&input.work_item) {
            Ok(w) => w,
            Err(e) => return Ok(err_text(e)),
        };
        let store = self.store();
        match crate::annotation::list(&store, &input.slug, &work_item, input.open_only) {
            Ok(listing) => ok_json(&listing),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Resolve every OPEN annotation on a work item into an actionable agent
    /// bundle: text → file:line + quote + comment (+ suggestion diff); image →
    /// a cropped region PNG + coords + comment; html → dom.src (file:line) +
    /// outer_html + comment (or a flagged fallback when no source map exists).
    /// This is the payload the agent receives when it revisits the work item.
    #[tool(
        name = "darkrun_annotation_payload",
        description = "Resolve a work item's OPEN annotations into the agent re-reference payload: source location (file:line for text/html, cropped region for image) + quote/crop + comment + optional suggestion diff."
    )]
    pub fn darkrun_annotation_payload(
        &self,
        Parameters(input): Parameters<AnnotationListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let work_item = match parse_work_item(&input.work_item) {
            Ok(w) => w,
            Err(e) => return Ok(err_text(e)),
        };
        let store = self.store();
        match crate::annotation::agent_re_reference(
            &store,
            self.repo_root.as_ref(),
            &input.slug,
            &work_item,
        ) {
            Ok(payload) => ok_json(&payload),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Close ONE annotation so it stops blocking the checkpoint.
    ///
    /// An OPEN `must`/`should` annotation blocks a clean Approve on every decide
    /// path (`checkpoint_decide` here and `POST /review/:id/decide` on the desktop).
    /// Without a way to transition an annotation OUT of `open`, a run could be
    /// wedged: the operator marked a blocker, the agent addressed it, but nothing
    /// could flip the annotation, so Approve stayed refused forever. This is that
    /// missing verb: the fix loop (or the operator via the desktop's HTTP route)
    /// resolves an addressed annotation, re-opening the path to Approve.
    #[tool(
        name = "darkrun_annotation_resolve",
        description = "Close one annotation by id (status: addressed = a fix landed, or dismissed = no code change) so it no longer blocks the checkpoint's clean Approve."
    )]
    pub fn darkrun_annotation_resolve(
        &self,
        Parameters(input): Parameters<AnnotationResolveInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        use darkrun_api::annotation::AnnotationStatus;
        // Only the two TERMINAL, human-meaningful outcomes are settable here:
        // `addressed` (a fix landed) or `dismissed` (valid but no code change).
        // `open`/`shifted` are lifecycle states the engine owns, not resolutions.
        let status = match input.status.as_deref().unwrap_or("addressed").trim().to_ascii_lowercase().as_str() {
            "addressed" | "resolve" | "resolved" => AnnotationStatus::Addressed,
            "dismissed" | "dismiss" => AnnotationStatus::Dismissed,
            other => {
                return Ok(err_text(format!(
                    "invalid annotation resolution '{other}': use 'addressed' or 'dismissed'"
                )))
            }
        };
        let store = self.store();
        match store.update_annotation_status(&input.slug, &input.annotation_id, status) {
            Ok(annotation) => {
                let _ = crate::commit::commit_state(&store, "darkrun: annotation resolve");
                ok_json(&annotation)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Reflections ──────────────────────────────────────────────────────

    /// Record a Reflect-phase retrospective so it survives the run.
    #[tool(
        name = "darkrun_reflection_record",
        description = "Capture a Reflect-phase retrospective into the run's durable reflections."
    )]
    pub fn darkrun_reflection_record(
        &self,
        Parameters(input): Parameters<ReflectionRecordInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match reflection::record(&store, &input.slug, input.station.clone(), &input.body) {
            Ok(r) => ok_json(&r),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// List a run's collected reflections.
    #[tool(
        name = "darkrun_reflection_list",
        description = "List the run's collected Reflect-phase reflections (oldest first)."
    )]
    pub fn darkrun_reflection_list(
        &self,
        Parameters(input): Parameters<ReflectionListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match reflection::list(&store, &input.slug) {
            Ok(rs) => ok_json(&rs),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Persist a station's pre-execution brief (`phase: pre`) or closing outcome
    /// (`phase: post`) — the durable narrative the operator gates surface.
    #[tool(
        name = "darkrun_brief_record",
        description = "Persist a station's pre-execution brief (phase: pre — what I'm going to do) or closing outcome (phase: post — what the station produced). Surfaced to the operator at the review and checkpoint gates."
    )]
    pub fn darkrun_brief_record(
        &self,
        Parameters(input): Parameters<BriefRecordInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let Some(phase) = brief::BriefPhase::parse(&input.phase) else {
            return Ok(err_text(format!(
                "invalid phase '{}': expected 'pre' (brief) or 'post' (outcome)",
                input.phase
            )));
        };
        let store = self.store();
        match brief::record(
            &store,
            &input.slug,
            &input.station,
            phase,
            &input.body,
            input.expected_sha.as_deref(),
        ) {
            Ok(b) => ok_json(&b),
            Err(e) => Ok(artifact_write_error(e)),
        }
    }

    /// Persist a durable PROJECT knowledge topic — cross-run shared memory the
    /// discovery explorer maintains; a later run's Spec reads it as a prior.
    #[tool(
        name = "darkrun_knowledge_record",
        description = "Persist a durable PROJECT knowledge topic (a constraint, prior art, convention, or trap) into the cross-run shared-memory store. Re-recording a topic updates it in place. The discovery explorer records what's worth carrying into future runs; Spec reads it as priors."
    )]
    pub fn darkrun_knowledge_record(
        &self,
        Parameters(input): Parameters<KnowledgeRecordInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if input.topic.trim().is_empty() {
            return Ok(err_text("knowledge topic must not be empty"));
        }
        let store = self.store();
        match knowledge::record(&store, &input.topic, &input.body, input.expected_sha.as_deref()) {
            Ok(k) => ok_json(&k),
            Err(e) => Ok(artifact_write_error(e)),
        }
    }

    /// List the project's knowledge store (cross-run priors).
    #[tool(
        name = "darkrun_knowledge_list",
        description = "List the project's durable knowledge store — the cross-run priors the explorer has accumulated."
    )]
    pub fn darkrun_knowledge_list(
        &self,
        Parameters(_input): Parameters<KnowledgeListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match knowledge::list(&store) {
            Ok(ks) => ok_json(&ks),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Accept an intentional change to a locked artifact, clearing its drift.
    #[tool(
        name = "darkrun_drift_witness",
        description = "Accept an intentional change to a drifted locked artifact: re-witness it to its current content so the sweep stops flagging it."
    )]
    pub fn darkrun_drift_witness(
        &self,
        Parameters(input): Parameters<DriftAcceptInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::drift::accept(&store, &input.slug, &input.path) {
            Ok(true) => ok_json(&serde_json::json!({ "accepted": input.path })),
            Ok(false) => Ok(err_text(format!(
                "no witness for '{}' (or the file is unreadable)",
                input.path
            ))),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Deprecated alias of `darkrun_drift_witness` — kept for one release.
    #[tool(name = "darkrun_drift_accept", description = "Deprecated alias of darkrun_drift_witness.")]
    pub fn darkrun_drift_accept_alias(
        &self,
        params: Parameters<DriftAcceptInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        self.darkrun_drift_witness(params)
    }

    // ── Meta / utility ───────────────────────────────────────────────────

    /// Report the running engine/plugin version, build, target, and entry.
    #[tool(
        name = "darkrun_version_info",
        description = "Report the running darkrun engine version, plugin version, build kind, target, and entry point."
    )]
    pub fn darkrun_version_info(
        &self,
        Parameters(_): Parameters<NoInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        ok_json(&crate::meta::version_info())
    }

    /// Surface the changelog, optionally for one release.
    #[tool(
        name = "darkrun_changelog",
        description = "Show the darkrun changelog; pass a version to scope to one release."
    )]
    pub fn darkrun_changelog(
        &self,
        Parameters(input): Parameters<ChangelogInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let text = crate::meta::changelog(input.version.as_deref());
        ok_json(&serde_json::json!({ "changelog": text }))
    }

    /// Capture a feedback/bug report about darkrun.
    #[tool(
        name = "darkrun_report",
        description = "Capture a feedback or bug report about darkrun (saved locally; no hosted intake yet)."
    )]
    pub fn darkrun_report(
        &self,
        Parameters(input): Parameters<ReportInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match crate::meta::report(
            self.repo_root.as_ref(),
            &input.message,
            input.contact_email.as_deref(),
            input.name.as_deref(),
        ) {
            Ok(r) => ok_json(&r),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Resolve a stateless single-task zap (factory/station + Worker loop).
    #[tool(
        name = "darkrun_zap",
        description = "Resolve a stateless single-task run: the factory/station and its Worker loop, with the run/verify/commit procedure."
    )]
    pub fn darkrun_zap(
        &self,
        Parameters(input): Parameters<ZapInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match crate::zap::zap(&input.task, input.factory.as_deref(), input.station.as_deref()) {
            Ok(z) => ok_json(&z),
            Err(e) => ok_json(&e),
        }
    }

    /// Compute the working-tree diff and review instructions for a gate.
    #[tool(
        name = "darkrun_gate_review",
        description = "Compute the working-tree diff and return review instructions for a pre-checkpoint code review."
    )]
    pub fn darkrun_gate_review(
        &self,
        Parameters(_): Parameters<GateReviewInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        ok_json(&crate::gate::gate_review(self.repo_root.as_ref()))
    }

    // ── Backlog / scaffold / setup / reset ───────────────────────────────

    /// Manage the project backlog (list / add / review / promote).
    #[tool(
        name = "darkrun_backlog",
        description = "Manage the project backlog: list (default), add a description, review, or promote an item out to become a Run."
    )]
    pub fn darkrun_backlog(
        &self,
        Parameters(input): Parameters<BacklogInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let root = self.repo_root.as_ref();
        let action = input.action.as_deref().unwrap_or("list");
        let result = match action {
            "add" => match &input.description {
                Some(d) => crate::backlog::add(root, d).map(|i| serde_json::json!({ "added": i })),
                None => return Ok(err_text("`description` is required for action `add`")),
            },
            "promote" => match &input.id {
                Some(id) => crate::backlog::promote(root, id).map(|opt| match opt {
                    Some(i) => serde_json::json!({ "promoted": i, "next": "hand off to /darkrun:darkrun-start" }),
                    None => serde_json::json!({ "error": format!("no backlog item `{id}`") }),
                }),
                None => return Ok(err_text("`id` is required for action `promote`")),
            },
            // list and review both return the items.
            _ => crate::backlog::list(root).map(|items| serde_json::json!({ "items": items })),
        };
        match result {
            Ok(v) => ok_json(&v),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Scaffold an editable custom artifact under `.darkrun/factories/`.
    #[tool(
        name = "darkrun_scaffold",
        description = "Scaffold an editable Factory, Station, Worker, or Reviewer template under .darkrun/factories/."
    )]
    pub fn darkrun_scaffold(
        &self,
        Parameters(input): Parameters<ScaffoldInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match crate::scaffold::scaffold(
            self.repo_root.as_ref(),
            &input.kind,
            &input.name,
            input.factory.as_deref(),
            input.station.as_deref(),
        ) {
            Ok(s) => ok_json(&s),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Detect (and optionally write) the project's darkrun settings.
    #[tool(
        name = "darkrun_setup",
        description = "Auto-detect VCS, hosting, CI/CD, and the default branch; with apply:true, write .darkrun/settings.yml."
    )]
    pub fn darkrun_setup(
        &self,
        Parameters(input): Parameters<SetupInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match crate::setup::setup(self.repo_root.as_ref(), input.apply) {
            Ok(s) => ok_json(&s),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Wipe a station (re-enter it) or the whole run. Dry run unless confirmed.
    #[tool(
        name = "darkrun_run_reset",
        description = "Wipe a station so the manager re-enters it (or the whole run). Dry run unless confirm:true."
    )]
    pub fn darkrun_run_reset(
        &self,
        Parameters(input): Parameters<RunResetInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::reset::reset(&store, &input.slug, input.station.as_deref(), input.confirm) {
            Ok(plan) => {
                // INT-3: a confirmed WHOLE-RUN reset deletes the run's on-disk state,
                // but its in-memory sessions would linger — a subscribed desktop would
                // sit on a pending gate for a run that no longer exists (an
                // unresolvable zombie). Retire them so subscribers' streams close and a
                // re-fetch 404s. Only on a confirmed run-scope reset: a station reset
                // keeps the run (and its review session) alive.
                if input.confirm && input.station.is_none() {
                    self.sessions.retire_run(&input.slug);
                }
                ok_json(&plan)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Reset a single wedged/bolt-capped unit back to a fresh pending state so its
    /// (otherwise locked) body becomes editable and it re-runs from Pass 1. Clears
    /// the unit's pass history, stamps, and gate results; preserves its spec. Dry
    /// run unless confirmed.
    #[tool(
        name = "darkrun_unit_reset",
        description = "Reset one wedged/bolt-capped unit to pending so its body is editable again and it re-runs from Pass 1 (clears passes/stamps/gates, keeps the spec). Dry run unless confirm:true."
    )]
    pub fn darkrun_unit_reset(
        &self,
        Parameters(input): Parameters<UnitResetInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::units::reset(&store, &input.slug, &input.unit, input.confirm) {
            Ok(plan) => ok_json(&plan),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Drop an OPTIONAL station from the run's plan at arrival — the
    /// keep-or-drop decision the Spec prompt offers when the active station's
    /// risk class plainly doesn't apply to this run.
    #[tool(
        name = "darkrun_station_drop",
        description = "Drop an OPTIONAL station from the run's plan. Use when the Spec phase's keep-or-drop offer fires (the active station is marked optional) and its risk class doesn't apply to this run. Refuses a non-active station (drop_station_not_active), a core station (drop_station_not_optional), or a started one (drop_station_already_started — reset instead). The next darkrun_tick advances to the following station."
    )]
    pub fn darkrun_station_drop(
        &self,
        Parameters(input): Parameters<StationDropInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::position::station_drop(&store, &input.slug, &input.station) {
            Ok(out) => ok_json(&out),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Create a COMPOSITE run spanning two or more factories with sync points.
    /// Composite runs are not single-walkable — each part is coordinated as its
    /// own work and progress is stamped on the run's `composite_state` ledger.
    #[tool(
        name = "darkrun_run_composite",
        description = "Create a composite run spanning TWO or more factories with sync points (wait/then on factory:station handles). The cursor surfaces the topology instead of walking; coordinate each part as its own run and stamp progress with darkrun_composite_stamp."
    )]
    pub fn darkrun_run_composite(
        &self,
        Parameters(input): Parameters<RunCompositeInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let parts = input
            .parts
            .iter()
            .map(|p| darkrun_core::domain::CompositePart {
                factory: p.factory.clone(),
                stations: p.stations.clone(),
            })
            .collect();
        let sync = input
            .sync
            .iter()
            .map(|sp| darkrun_core::domain::SyncPoint {
                wait: sp.wait.clone(),
                then: sp.then.clone(),
            })
            .collect();
        match crate::runs::composite_start(&store, &input.slug, input.title.clone(), parts, sync) {
            Ok(run) => ok_json(&run),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Stamp a `factory:station` handle on a composite run's coordination
    /// ledger. Re-stamping a handle updates its note.
    #[tool(
        name = "darkrun_composite_stamp",
        description = "Stamp a composite run's coordination ledger: record a progress note (started / completed / free-form) against a factory:station handle. Re-stamping updates."
    )]
    pub fn darkrun_composite_stamp(
        &self,
        Parameters(input): Parameters<CompositeStampInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match crate::runs::composite_stamp(&store, &input.slug, &input.handle, &input.note) {
            Ok(run) => ok_json(&run),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Admin recovery ops on a wedged run (preview / force-complete / set-field /
    /// reset-drift / mutate-feedback). Mutating ops need confirm + reason.
    #[tool(
        name = "darkrun_debug",
        description = "Admin recovery for a wedged run: preview_cursor (read-only), force_station_complete, set_run_field, reset_drift, mutate_feedback. Mutating ops require confirm:true and a reason."
    )]
    pub fn darkrun_debug(
        &self,
        Parameters(input): Parameters<DebugInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let slug = &input.slug;
        let reason = input.reason.as_deref();
        let missing = |what: &str| err_text(format!("`{what}` is required for op `{}`", input.op));
        let result = match input.op.as_str() {
            "preview_cursor" => crate::debug::preview_cursor(&store, slug),
            "force_station_complete" => match input.station.as_deref() {
                Some(st) => crate::debug::force_station_complete(&store, slug, st, input.confirm, reason),
                None => return Ok(missing("station")),
            },
            "set_run_field" => match (input.field.as_deref(), input.value.as_deref()) {
                (Some(f), Some(v)) => {
                    crate::debug::set_run_field(&store, slug, f, v, input.confirm, reason)
                }
                _ => return Ok(missing("field+value")),
            },
            "reset_drift" => crate::debug::reset_drift(&store, slug, input.confirm, reason),
            "mutate_feedback" => match (input.feedback_id.as_deref(), input.value.as_deref()) {
                (Some(id), Some(status)) => {
                    crate::debug::mutate_feedback(&store, slug, id, status, input.confirm, reason)
                }
                _ => return Ok(missing("feedback_id+value")),
            },
            other => return Ok(err_text(format!("unknown debug op `{other}`"))),
        };
        match result {
            Ok(r) => ok_json(&r),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// List a run's feedback findings.
    #[tool(
        name = "darkrun_feedback_list",
        description = "List feedback findings for a run; set include_settled=false to hide terminal items."
    )]
    pub fn darkrun_feedback_list(
        &self,
        Parameters(input): Parameters<FeedbackListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match feedback::list(&store, &input.slug) {
            Ok(all) => {
                let items: Vec<_> = all
                    .into_iter()
                    .filter(|f| input.include_settled || !feedback::is_terminal(f.status))
                    .collect();
                ok_json(&items)
            }
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Resolve a feedback finding by stamping a terminal status.
    #[tool(
        name = "darkrun_feedback_resolve",
        description = "Resolve a feedback finding with a terminal status (addressed/answered/non_actionable/closed)."
    )]
    pub fn darkrun_feedback_resolve(
        &self,
        Parameters(input): Parameters<FeedbackResolveInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let status = match parse_feedback_status_arg(&input.status) {
            Some(s) if feedback::is_terminal(s) => s,
            Some(_) => {
                return Ok(err_text(
                    "resolve requires a terminal status: addressed/answered/non_actionable/closed",
                ))
            }
            None => return Ok(err_text(format!("invalid status: {}", input.status))),
        };
        // A `closed` resolution carrying a reply records the resolution AND
        // re-opens the stamps the finding invalidated, so the gate re-fires.
        let result = match (status, input.reply.as_deref()) {
            (darkrun_core::domain::FeedbackStatus::Closed, Some(reply)) if !reply.trim().is_empty() => {
                feedback::close_with_reply(&store, &input.slug, &input.feedback_id, reply)
            }
            _ => feedback::set_status(&store, &input.slug, &input.feedback_id, status),
        };
        match result {
            Ok(fb) => ok_json(&fb),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Reject a feedback finding as invalid/stale (a terminal transition).
    #[tool(
        name = "darkrun_feedback_reject",
        description = "Reject a feedback finding with a reason; terminal, so the manager stops re-dispatching it."
    )]
    pub fn darkrun_feedback_reject(
        &self,
        Parameters(input): Parameters<FeedbackRejectInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match feedback::reject(&store, &input.slug, &input.feedback_id, &input.reason) {
            Ok(fb) => ok_json(&fb),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Relocate a feedback finding to a different station (triage).
    #[tool(
        name = "darkrun_feedback_move",
        description = "Relocate a feedback finding to a different station for triage."
    )]
    pub fn darkrun_feedback_move(
        &self,
        Parameters(input): Parameters<FeedbackMoveInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match feedback::move_station(&store, &input.slug, &input.feedback_id, &input.to_station) {
            Ok(fb) => ok_json(&fb),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Set the roles a feedback invalidates on close — the materiality call.
    #[tool(
        name = "darkrun_feedback_set_targets",
        description = "Set the review/approval roles a feedback invalidates on close. For a drift finding: name the signed slots the premise change actually undercut (material → those re-open and re-sign against the new premise on close), or set none (cosmetic → close is a no-op)."
    )]
    pub fn darkrun_feedback_set_targets(
        &self,
        Parameters(input): Parameters<FeedbackSetTargetsInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match feedback::set_targets(&store, &input.slug, &input.feedback_id, input.invalidates) {
            Ok(fb) => ok_json(&fb),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Runs ─────────────────────────────────────────────────────────────

    /// List every run with a compact summary.
    #[tool(
        name = "darkrun_run_list",
        description = "List runs (slug, title, factory, status, active station); set include_archived to show archived runs."
    )]
    pub fn darkrun_run_list(
        &self,
        Parameters(input): Parameters<RunListInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match runs::list(&store, self.repo_root.as_ref(), input.include_archived) {
            Ok(list) => ok_json(&list),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Archive (or restore) a run.
    #[tool(
        name = "darkrun_run_archive",
        description = "Archive a run (or restore it with archived=false); archiving clears it from the active pointer."
    )]
    pub fn darkrun_run_archive(
        &self,
        Parameters(input): Parameters<RunArchiveInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match runs::set_archived(&store, &input.slug, input.archived) {
            Ok(()) => ok_json(&serde_json::json!({
                "slug": input.slug,
                "archived": input.archived,
            })),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Surface + proof ──────────────────────────────────────────────────

    /// Classify or read a run's verification SURFACE — the linchpin that routes
    /// which objective measurement Prove/Audit apply. Set `surface` to classify
    /// (Shape calls this once the deliverable is known); omit it to read the
    /// current classification back. Returns the surface plus its route flags
    /// (`is_visual`/`is_bench`/`is_terminal`) and the selected route
    /// (`web`/`bench`/`terminal`).
    #[tool(
        name = "darkrun_run_surface",
        description = "Classify or read a run's verification surface (library|api|web_ui|tui|cli|desktop|mobile|data); set `surface` to classify, omit to read. Routes which objective proof Prove/Audit apply."
    )]
    pub fn darkrun_run_surface(
        &self,
        Parameters(input): Parameters<RunSurfaceInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let result = match input.surface.as_deref() {
            Some(raw) => proof::set_surface(&store, &input.slug, raw),
            None => proof::get_surface(&store, &input.slug),
        };
        match result {
            Ok(res) => ok_json(&res),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Write a project file on the operator's behalf ("save this for me").
    #[tool(
        name = "darkrun_human_write",
        description = "Write a project file on the operator's behalf (a guarded 'save this for me'). Path must be project-relative, not under .darkrun/, no symlink escape. If the file is a premise some unit was built on, the next tick's drift sweep catches it automatically — no separate step."
    )]
    pub fn darkrun_human_write(
        &self,
        Parameters(input): Parameters<HumanWriteInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match human_write::human_write(self.repo_root.as_ref(), &input.path, &input.content) {
            Ok(path) => ok_json(&serde_json::json!({
                "ok": true,
                "path": path.to_string_lossy(),
            })),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Set or read a run's cross-system handles (ticket, PR url, design link).
    #[tool(
        name = "darkrun_external_ref",
        description = "Set or read a run's cross-system handles (durable pointers to a ticket, PR/MR url, design link, or any custom-named external resource). Provide `key`+`value` to set (empty value clears); omit `key` to read all."
    )]
    pub fn darkrun_external_ref(
        &self,
        Parameters(input): Parameters<ExternalRefInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        let result = match input.key.as_deref() {
            Some(key) => runs::set_external_ref(&store, &input.slug, key, input.value.as_deref().unwrap_or("")),
            None => runs::external_refs(&store, &input.slug),
        };
        match result {
            Ok(refs) => ok_json(&refs),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Attach surface-routed objective EVIDENCE — the Prove station's NUMBERS —
    /// to a run. The proof's `surface` must match the run's classified surface;
    /// the response reports `block_matches_surface` (a visual surface must carry
    /// a `web` vitals/audits block, a bench surface a `bench` percentile block)
    /// so the agent cannot pass Prove on an eyeballed claim.
    #[tool(
        name = "darkrun_proof_attach",
        description = "Attach surface-routed objective proof (web vitals+audits, or bench percentiles+throughput) to a run; the proof surface must match the run's classified surface."
    )]
    pub fn darkrun_proof_attach(
        &self,
        Parameters(input): Parameters<ProofAttachInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let parsed: darkrun_api::proof::Proof = match serde_json::from_value(input.proof) {
            Ok(p) => p,
            Err(e) => return Ok(err_text(format!("invalid proof payload: {e}"))),
        };
        let store = self.store();
        match proof::attach_proof(&store, &input.slug, parsed, input.station) {
            Ok(resp) => ok_json(&resp),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Read a run's attached objective proof back — for the view/review, or for
    /// a downstream station to confirm Prove measured what the surface demands.
    /// Pass a `station` to read that station's scoped proof (falling back to the
    /// run-level proof), or omit it for the run-level proof.
    #[tool(
        name = "darkrun_proof_get",
        description = "Read a run's attached objective proof (surface + web/bench block); pass a station to read its scoped proof, omit for the run-level proof."
    )]
    pub fn darkrun_proof_get(
        &self,
        Parameters(input): Parameters<ProofGetInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let store = self.store();
        match proof::get_proof(&store, &input.slug, input.station) {
            Ok(resp) => ok_json(&resp),
            Err(e) => Ok(err_text(e)),
        }
    }

    // ── Factories ────────────────────────────────────────────────────────

    /// Show one factory's full station plan in detail.
    #[tool(
        name = "darkrun_factory_detail",
        description = "Show a single factory's ordered station plan (kills, artifact, checkpoint, workers, reviewers)."
    )]
    pub fn darkrun_factory_detail(
        &self,
        Parameters(input): Parameters<FactoryRef>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let factory = match resolve_factory(&input.factory) {
            Some(f) => f,
            None => return Ok(err_text(format!("unknown factory: {}", input.factory))),
        };
        ok_json(&serde_json::json!({
            "name": factory.name,
            "stations": factory.stations.iter().map(|s| serde_json::json!({
                "name": s.name,
                "kills": s.kills,
                "artifact": s.artifact,
                "workers": s.workers,
                "reviewers": s.reviewers,
            })).collect::<Vec<_>>(),
        }))
    }

    // ── Visual sessions ──────────────────────────────────────────────────

    /// Emit a VISUAL QUESTION: pose the operator a prompt with a list of
    /// (optionally image-backed) options to pick among. Registers a pending
    /// question session the desktop app serves, and returns the session id +
    /// an "awaiting answer" handle. Read the answer back with
    /// `darkrun_question_result`.
    #[tool(
        name = "darkrun_question",
        description = "Ask the operator a visual multi/single-select question with image options; returns the awaiting session id."
    )]
    pub fn darkrun_question(
        &self,
        Parameters(input): Parameters<QuestionInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if let Some(refusal) = self.refuse_if_autonomous(&input.slug, "question") {
            return Ok(refusal);
        }
        let options = input
            .options
            .into_iter()
            .map(|o| QuestionOptionSpec {
                id: o.id,
                label: o.label,
                image_url: o.image_url,
                image_url_light: o.image_url_light,
                description: o.description,
            })
            .collect();
        match sessions::create_question(
            &self.sessions,
            &input.slug,
            input.title,
            &input.prompt,
            input.context,
            options,
            input.multi_select,
            input.image_urls,
        ) {
            Ok(awaiting) => self.ok_awaiting_surfaced(&input.slug, &awaiting),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Read back the operator's answer to a question session: the selected
    /// option ids, any free text, and the current session status.
    #[tool(
        name = "darkrun_question_result",
        description = "Read back a question session's submitted answer (selected ids + text) and status."
    )]
    pub fn darkrun_question_result(
        &self,
        Parameters(input): Parameters<SessionResultInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match sessions::question_result(&self.sessions, &input.slug, &input.session_id) {
            Ok(q) => ok_json(&q),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Emit a DESIGN DIRECTION: present design archetypes (each an image-backed
    /// direction) for the operator to choose + annotate. Registers a pending
    /// direction session and returns the awaiting handle. Read the choice back
    /// with `darkrun_direction_result`.
    #[tool(
        name = "darkrun_direction",
        description = "Ask the operator for a design direction: pick + annotate one of several image-backed archetypes."
    )]
    pub fn darkrun_direction(
        &self,
        Parameters(input): Parameters<DirectionInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if let Some(refusal) = self.refuse_if_autonomous(&input.slug, "direction") {
            return Ok(refusal);
        }
        let archetypes = input
            .archetypes
            .into_iter()
            .map(|a| ArchetypeSpec {
                id: a.id,
                label: a.label,
                image_url: a.image_url,
                image_url_light: a.image_url_light,
                description: a.description,
            })
            .collect();
        match sessions::create_direction(
            &self.sessions,
            &input.slug,
            input.title,
            &input.prompt,
            input.context,
            archetypes,
        ) {
            Ok(awaiting) => self.ok_awaiting_surfaced(&input.slug, &awaiting),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Read back the operator's design direction: the chosen archetype id,
    /// annotations (pins / screenshot / comments), and the session status.
    #[tool(
        name = "darkrun_direction_result",
        description = "Read back a direction session's chosen archetype + annotations and status."
    )]
    pub fn darkrun_direction_result(
        &self,
        Parameters(input): Parameters<SessionResultInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match sessions::direction_result(&self.sessions, &input.slug, &input.session_id) {
            Ok(d) => ok_json(&d),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Emit a blocking PICKER: have the operator choose among labelled options.
    /// Registers a pending picker session and returns the awaiting handle. Read
    /// the selection back with `darkrun_picker_result`.
    #[tool(
        name = "darkrun_picker",
        description = "Ask the operator to choose among options (factory/mode/station/confirm/url_input); returns the awaiting session id."
    )]
    pub fn darkrun_picker(
        &self,
        Parameters(input): Parameters<PickerInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        if let Some(refusal) = self.refuse_if_autonomous(&input.slug, "picker") {
            return Ok(refusal);
        }
        let kind = match sessions::parse_picker_kind(&input.kind) {
            Some(k) => k,
            None => return Ok(err_text(format!("invalid picker kind: {}", input.kind))),
        };
        let options = input
            .options
            .into_iter()
            .map(|o| PickerOptionSpec {
                id: o.id,
                label: o.label,
                description: o.description,
                secondary: o.secondary,
            })
            .collect();
        match sessions::create_picker(
            &self.sessions,
            &input.slug,
            kind,
            &input.title,
            &input.prompt,
            options,
        ) {
            Ok(awaiting) => self.ok_awaiting_surfaced(&input.slug, &awaiting),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// Read back the operator's picker selection and the session status.
    #[tool(
        name = "darkrun_picker_result",
        description = "Read back a picker session's selected option id and status."
    )]
    pub fn darkrun_picker_result(
        &self,
        Parameters(input): Parameters<SessionResultInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        match sessions::picker_result(&self.sessions, &input.slug, &input.session_id) {
            Ok(p) => ok_json(&p),
            Err(e) => Ok(err_text(e)),
        }
    }

    /// BLOCK until the operator decides a gate/session, then return the decision.
    /// The agent-facing half of the notify-and-await gate model: the gate is
    /// surfaced elsewhere (push / presence / URL), and this call holds — over the
    /// `state.rs` broadcast channel — until the authoritative `/review/:id/decide`
    /// (or question/direction/picker answer) lands, whether the operator acts
    /// locally or remotely via the relay. A bounded long-poll: on `timeout_ms`
    /// elapsing it returns `{ "status": "pending" }` so the MCP client can't time
    /// the request out — the agent simply re-calls to keep waiting. Resolved
    /// returns the decided session payload; an unknown/removed session returns an
    /// error.
    #[tool(
        name = "darkrun_await",
        description = "Block until the operator decides a gate/session, then return the decision; returns {status:pending} on timeout (re-call to keep waiting)."
    )]
    pub async fn darkrun_await(
        &self,
        Parameters(input): Parameters<AwaitInput>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let timeout = std::time::Duration::from_millis(
            input.timeout_ms.unwrap_or(DEFAULT_AWAIT_TIMEOUT_MS),
        );
        match self.sessions.await_decision(&input.session_id, timeout).await {
            // The operator acted — hand back the resolved payload (the decision).
            AwaitOutcome::Resolved(payload) => ok_json(&payload),
            // The window elapsed with no decision — a bounded long-poll keepalive;
            // the agent re-calls to keep blocking.
            AwaitOutcome::TimedOut => ok_json(&serde_json::json!({ "status": "pending" })),
            // No session under that id — the gate was never surfaced (or names a
            // typo); the agent must raise it before awaiting.
            AwaitOutcome::Unknown => Ok(err_text(format!(
                "no session '{}' to await — surface the gate (darkrun_run_inspect / a visual prompt) before awaiting it",
                input.session_id
            ))),
            // The session was removed mid-await (run reset/archived) — there is
            // nothing left to decide.
            AwaitOutcome::Gone => Ok(err_text(format!(
                "session '{}' was removed while awaiting — nothing left to decide",
                input.session_id
            ))),
        }
    }
}

/// Tools that require the browser/desktop review UI. Dropped on harnesses
/// without it (`browser_ui == false`): the design-direction surface is
/// inherently visual (mockup selection), so on those harnesses the agent falls
/// back to a text decision (elicitation or inline) per the adapted instructions.
const VISUAL_TOOL_NAMES: &[&str] = &["darkrun_direction", "darkrun_direction_result"];

/// The tools that DRIVE a run — the cursor loop, gate decisions, unit + feedback
/// work, proof/quality recording. When a harness's tool budget forces a cut,
/// these survive: dropping any of them would break the agent's ability to run a
/// Run at all. Everything else (admin, meta, scaffolding, lifecycle extras) is
/// shed first. Kept conservatively under every harness budget.
const ESSENTIAL_TOOL_NAMES: &[&str] = &[
    "darkrun_run_new",
    "darkrun_advance",
    "darkrun_run_inspect",
    "darkrun_run_list",
    "darkrun_checkpoint_decide",
    "darkrun_unit_create",
    "darkrun_unit_update",
    "darkrun_unit_get",
    "darkrun_unit_list",
    "darkrun_unit_beat",
    "darkrun_feedback_create",
    "darkrun_feedback_list",
    "darkrun_feedback_resolve",
    "darkrun_feedback_set_targets",
    "darkrun_quality_gate_record",
    "darkrun_review_stamp",
    "darkrun_run_review_stamp",
    "darkrun_drift_witness",
    "darkrun_run_surface",
    "darkrun_proof_attach",
    "darkrun_proof_get",
    "darkrun_elaborate_seal",
    "darkrun_gate_review",
    "darkrun_question",
    "darkrun_question_result",
];

/// Adapt the full tool list to a harness: drop browser/visual tools when the
/// harness has no desktop UI, then enforce its tool budget. Pure over the
/// inputs so it's unit-testable without an MCP request context.
///
/// The budget cut is **priority-aware**: essential run-driving tools
/// ([`ESSENTIAL_TOOL_NAMES`]) are kept and the budget is filled with the
/// remaining tools in registration order, so a growing tool surface can never
/// silently shed `darkrun_advance` (or any loop driver) on a constrained harness.
fn adapt_tool_list(
    caps: &darkrun_harness::Capabilities,
    mut tools: Vec<rmcp::model::Tool>,
) -> Vec<rmcp::model::Tool> {
    if !caps.browser_ui {
        tools.retain(|t| !VISUAL_TOOL_NAMES.contains(&t.name.as_ref()));
    }
    if let Some(max) = caps.max_tools {
        if tools.len() > max {
            let is_essential =
                |t: &rmcp::model::Tool| ESSENTIAL_TOOL_NAMES.contains(&t.name.as_ref());
            // Essential tools first (in registration order), then fill with the
            // rest, then clamp. If even the essential set exceeds an
            // (artificially tiny) budget, the clamp still wins — but the loop
            // drivers lead the list, so the first kept are the ones that matter.
            let (mut kept, rest): (Vec<_>, Vec<_>) = tools.into_iter().partition(is_essential);
            kept.extend(rest);
            kept.truncate(max);
            tools = kept;
        }
    }
    tools
}

/// Tools that should NOT trigger the post-call live refresh (see
/// [`DarkrunServer::call_tool`]). Everything *not* listed here is treated as a
/// state mutation and re-broadcasts the run's session payload off disk — so a
/// new unit, feedback item, knowledge note, brief, proof, etc. appears in the
/// desktop the instant the tool records it, not only at the next tick.
///
/// The denylist (rather than an allowlist) is deliberate: a tool added later
/// defaults to refreshing, which is the safe direction — at worst a redundant
/// idempotent rebuild. Listed here are (1) pure reads, whose rebuilt payload is
/// identical; (2) the lifecycle tools that already surface (focused) within
/// their own dispatch or via the tick mirror; (3) the interactive raisers, which
/// manage their own surfaced session + focus; and (4) meta tools with no run.
const REFRESH_SKIP: &[&str] = &[
    // (1) reads — identical payload, nothing to broadcast
    "darkrun_run_list",
    "darkrun_run_inspect",
    "darkrun_run_show",
    "darkrun_run_composite",
    "darkrun_unit_list",
    "darkrun_unit_get",
    "darkrun_factory_list",
    "darkrun_factory_detail",
    "darkrun_feedback_list",
    "darkrun_knowledge_list",
    "darkrun_reflection_list",
    "darkrun_annotation_list",
    "darkrun_annotation_payload",
    "darkrun_proof_get",
    "darkrun_backlog",
    "darkrun_changelog",
    "darkrun_report",
    "darkrun_debug",
    "darkrun_version_info",
    "darkrun_question_result",
    "darkrun_direction_result",
    "darkrun_picker_result",
    // (2) self-surfacing lifecycle — adapt_tick / run_start already mirror live
    "darkrun_advance",
    "darkrun_tick",
    "darkrun_run_new",
    "darkrun_run_start",
    // (3) interactive raisers — own their surfaced session + focus
    "darkrun_question",
    "darkrun_direction",
    "darkrun_picker",
    // (4) meta / no run target
    "darkrun_setup",
    "darkrun_scaffold",
    "darkrun_zap",
];

/// Whether a successful call to `tool` should re-broadcast the run's live
/// payload (see [`REFRESH_SKIP`]).
fn tool_refreshes_run(tool: &str) -> bool {
    !REFRESH_SKIP.contains(&tool)
}

#[tool_handler]
impl ServerHandler for DarkrunServer {
    /// Dispatch a tool call, then — for any state-mutating tool — re-broadcast the
    /// run's live session payload so the desktop reflects the change immediately.
    ///
    /// `#[tool_handler]` only generates `call_tool` when none is defined, so this
    /// override wraps the macro's dispatch: it routes through the same
    /// `Self::tool_router()`, then, on a successful mutating call, rebuilds the
    /// run's payload off disk and upserts it (UNFOCUSED — a background data write
    /// must not repoint the `current` focus channel other windows watch; only
    /// ticks and gates navigate). This extends the every-tick live mirror in
    /// [`DarkrunServer::adapt_tick`] to every mutating tool: units, feedback,
    /// knowledge, briefs, proofs, drift, reflections — visible as they're written.
    #[cfg(not(tarpaulin_include))] // MCP protocol dispatch (needs a live RequestContext); tool_refreshes_run is tested
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> std::result::Result<rmcp::model::CallToolResponse, ErrorData> {
        // Capture the dispatch inputs before `request` is consumed by the router.
        let refresh = tool_refreshes_run(&request.name);
        let slug = request
            .arguments
            .as_ref()
            .and_then(|a| a.get("slug"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let result = Self::tool_router().call(tcc).await;

        if refresh {
            if let Ok(rmcp::model::CallToolResponse::Complete(call)) = &result {
                if !call.is_error.unwrap_or(false) {
                    let store = self.store();
                    if let Some(run) = self.resolve_run_slug(&store, slug.as_deref()) {
                        let _ = crate::sessions::create_show_with_focus(
                            &self.sessions,
                            &store,
                            &run,
                            false,
                        );
                    }
                }
            }
        }
        result
    }

    /// List the tools, adapted to the active harness: drop the browser/visual
    /// tools on harnesses without a desktop UI, then enforce the harness tool
    /// budget (e.g. Cursor caps at ~40). `get_info`/`call_tool` are generated by
    /// `#[tool_handler]`; defining `list_tools` here makes the macro skip its
    /// default so our filtered view wins.
    #[cfg(not(tarpaulin_include))] // MCP protocol dispatch (needs a live RequestContext); adapt_tool_list is tested
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> std::result::Result<rmcp::model::ListToolsResult, ErrorData> {
        // With ~26 tools we sit under every harness's budget today, so the
        // truncation in `adapt_tool_list` is a safety rail rather than a live
        // constraint; visual-tool removal is the active filter.
        let tools = adapt_tool_list(&self.caps, Self::tool_router().list_all());
        Ok(rmcp::model::ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    /// Bridge the shipped skills as MCP prompts, for harnesses that consume the
    /// prompts capability but don't load `SKILL.md` natively (everyone but
    /// Claude Code). Claude Code uses its native skills, so it gets none here.
    // ListPromptsResult is #[non_exhaustive], so we can't use struct-init
    // syntax — default + field assignment is the canonical construction.
    #[allow(clippy::field_reassign_with_default)]
    #[cfg(not(tarpaulin_include))] // MCP protocol dispatch (needs a live RequestContext); skill_prompts is tested
    async fn list_prompts(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> std::result::Result<rmcp::model::ListPromptsResult, ErrorData> {
        if self.caps.harness.is_claude_code() || !self.caps.mcp_prompts {
            return Ok(rmcp::model::ListPromptsResult::default());
        }
        let prompts = crate::skill_bridge::skill_prompts()
            .into_iter()
            .map(|p| rmcp::model::Prompt::new(p.name, Some(p.description), None))
            .collect();
        let mut result = rmcp::model::ListPromptsResult::default();
        result.prompts = prompts;
        Ok(result)
    }

    /// Return a bridged skill prompt's body as a user message.
    #[cfg(not(tarpaulin_include))] // MCP protocol dispatch (needs a live RequestContext); skill_prompt is tested
    async fn get_prompt(
        &self,
        request: rmcp::model::GetPromptRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> std::result::Result<rmcp::model::GetPromptResponse, ErrorData> {
        match crate::skill_bridge::skill_prompt(&request.name) {
            Some(p) => {
                let mut result = rmcp::model::GetPromptResult::new(vec![
                    rmcp::model::PromptMessage::new_text(
                        rmcp::model::Role::User,
                        p.body,
                    ),
                ]);
                result.description = Some(p.description);
                Ok(result.into())
            }
            None => Err(ErrorData::invalid_params(
                format!("unknown prompt: {}", request.name),
                None,
            )),
        }
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        let mut instructions = String::from(
            "darkrun manager. Call darkrun_run_new to begin a Run, then \
             darkrun_advance repeatedly to walk its factory stations. Each tick returns \
             a structured next-action instruction — perform it (write artifacts, \
             decompose units, complete passes), then re-tick. Use \
             darkrun_checkpoint_decide to resolve a station's gate.",
        );
        if let Some(addr) = self.announced_addr {
            instructions.push_str(&format!(
                " The interactive review server (HTTP/WS) is hosted in-process on \
                 http://{addr} — the desktop app reads DARKRUN_PORT={} to connect. \
                 Visual sessions raised via darkrun_question/direction/picker are \
                 served live from there.",
                addr.port()
            ));
        }
        info.instructions = Some(instructions);
        // Advertise prompts to harnesses that surface the bridged skills (every
        // harness but Claude Code, which loads SKILL.md natively). The builder is
        // a typestate, so each branch builds its own concrete capability set.
        info.capabilities = if self.caps.mcp_prompts && !self.caps.harness.is_claude_code() {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build()
        } else {
            ServerCapabilities::builder().enable_tools().build()
        };
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn run_web_url_is_the_app_deep_link() {
        assert_eq!(
            run_web_url("quiet-tumbling-canyon"),
            "https://app.darkrun.ai/runs/quiet-tumbling-canyon"
        );
    }

    #[test]
    fn surface_desktop_without_engine_offers_the_web_url() {
        let dir = tempdir().unwrap();
        // No announced addr (bare server) and no connected desktop → the
        // operator gets the device-agnostic deep link as the fallback.
        let server = DarkrunServer::new(dir.path());
        let surface = server.surface_desktop("my-run");
        assert_eq!(surface["status"], "no_engine_port");
        assert_eq!(surface["web_url"], "https://app.darkrun.ai/runs/my-run");
    }

    #[test]
    fn surface_desktop_holds_per_run_not_engine_wide() {
        // F12: a desktop watching run A used to make EVERY run's gate read
        // "connected" and choose Await, so run B's gate never launched a
        // surface anyone could see. Presence is per-run now.
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        // A viewer subscribed to run A's session only.
        let _slot = sessions.try_acquire_ws_slot_for("run-a", 8).expect("slot");
        // Run A is attended → hold (Await), no relaunch.
        assert_eq!(server.surface_desktop("run-a")["status"], "connected");
        // Run B has no viewer → the LAUNCH path runs even while A is watched
        // (no announced addr here, so it reports the port gap + web fallback).
        let b = server.surface_desktop("run-b");
        assert_eq!(b["status"], "no_engine_port");
        assert_eq!(b["web_url"], "https://app.darkrun.ai/runs/run-b");
    }

    #[test]
    fn mutating_tools_refresh_reads_and_lifecycle_do_not() {
        // Data-mutating tools re-broadcast the live payload…
        for t in [
            "darkrun_unit_create",
            "darkrun_unit_update",
            "darkrun_unit_beat",
            "darkrun_feedback_create",
            "darkrun_knowledge_record",
            "darkrun_brief_record",
            "darkrun_reflection_record",
            "darkrun_proof_attach",
            "darkrun_drift_witness",
            "darkrun_checkpoint_decide",
        ] {
            assert!(tool_refreshes_run(t), "{t} should refresh");
        }
        // …reads, self-surfacing lifecycle, and interactive raisers do not.
        for t in [
            "darkrun_run_list",
            "darkrun_unit_list",
            "darkrun_knowledge_list",
            "darkrun_advance",
            "darkrun_tick",
            "darkrun_run_new",
            "darkrun_question",
            "darkrun_picker",
        ] {
            assert!(!tool_refreshes_run(t), "{t} should NOT refresh");
        }
    }

    #[test]
    fn claude_code_lists_every_tool_including_visual() {
        let all = DarkrunServer::tool_router().list_all();
        let caps = darkrun_harness::Harness::ClaudeCode.capabilities();
        let adapted = adapt_tool_list(&caps, all.clone());
        assert_eq!(adapted.len(), all.len());
        assert!(adapted.iter().any(|t| t.name == "darkrun_direction"));
    }

    #[test]
    fn non_browser_harness_drops_visual_tools() {
        let all = DarkrunServer::tool_router().list_all();
        let caps = darkrun_harness::Harness::Cursor.capabilities();
        let adapted = adapt_tool_list(&caps, all.clone());
        assert!(!adapted.iter().any(|t| t.name == "darkrun_direction"));
        assert!(!adapted.iter().any(|t| t.name == "darkrun_direction_result"));
        // EVERY essential run-driving tool survives the budget cut — the loop
        // can never be silently broken by a growing tool surface.
        for name in ESSENTIAL_TOOL_NAMES {
            // Visual tools aren't on a non-browser harness; skip those.
            if VISUAL_TOOL_NAMES.contains(name) {
                continue;
            }
            assert!(
                adapted.iter().any(|t| &t.name == name),
                "essential tool {name} was dropped by the budget cut"
            );
        }
        // Visual tools are dropped; the remainder is then clamped to Cursor's
        // tool budget (the truncation path is covered by its own test).
        let after_visual = all.len() - VISUAL_TOOL_NAMES.len();
        let want = caps.max_tools.map_or(after_visual, |cap| after_visual.min(cap));
        assert_eq!(adapted.len(), want);
    }

    #[test]
    fn tool_budget_truncates_when_exceeded() {
        let mut caps = darkrun_harness::Harness::Cursor.capabilities();
        caps.max_tools = Some(5);
        let adapted = adapt_tool_list(&caps, DarkrunServer::tool_router().list_all());
        assert_eq!(adapted.len(), 5);
    }

    #[test]
    fn run_start_tool_creates_state() {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        let res = server
            .darkrun_run_new(Parameters(RunStartInput {
                slug: "r".into(),
                factory: "software".into(),
                title: Some("t".into()),
                mode: "solo".into(),
                size: "full".into(),            }))
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        assert!(dir.path().join(".darkrun/r/run.md").exists());
    }

    #[tokio::test]
    async fn run_next_tool_advances() {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        server
            .darkrun_run_new(Parameters(RunStartInput {
                slug: "r".into(),
                factory: "software".into(),
                title: None,
                mode: "solo".into(),
                size: "full".into(),            }))
            .unwrap();
        let res = server
            .darkrun_advance(Parameters(RunRef { slug: "r".into() }))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        let v = res.structured_content.unwrap();
        assert_eq!(v["action"]["action"], "spec");
        assert_eq!(v["action"]["station"], "frame");
    }

    /// Drive a fresh SOLO run to its pre-execution operator gate: seal the spec,
    /// tick through Review into the UserGate phase, then decompose a pending
    /// unit — so the NEXT `run_tick` (the one `darkrun_advance` performs) yields
    /// a `UserGate` action. Mirrors the position-level phase walk.
    fn drive_to_user_gate(store: &StateStore, slug: &str) {
        run_start(store, slug, "software", None, Mode::Solo, "full").expect("start");
        run_tick(store, slug).expect("spec tick"); // Spec (solo holds)
        crate::position::elaborate_seal(store, slug, "frame").expect("seal");
        run_tick(store, slug).expect("post-seal → Review phase");
        run_tick(store, slug).expect("review → UserGate phase");
        let unit = darkrun_core::domain::Unit {
            slug: "u1".into(),
            frontmatter: darkrun_core::domain::UnitFrontmatter {
                status: Status::Pending,
                station: Some("frame".into()),
                ..Default::default()
            },
            title: "u1".into(),
            body: String::new(),
        };
        store.write_unit(slug, &unit).expect("write unit");
    }

    #[tokio::test]
    async fn gate_should_hold_on_operator_gates_regardless_of_surface() {
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        run_start(&server.store(), "s", "software", None, Mode::Solo, "full").expect("solo");
        let gate = crate::position::RunAction::UserGate {
            run: "s".into(),
            station: "frame".into(),
        };
        // With NO durable decision path (no gate-decider installed), advance
        // must not hold: nothing could ever resolve it.
        assert!(!server.gate_should_hold(&gate, "s"));
        // The engine installs the decider and flips the registry flag.
        sessions.enable_durable_decisions();
        // No client attached (SurfaceMode::Launch): the advance still HOLDS —
        // the launch fires the app open, and returning the gate to the agent
        // instead would make it ask the operator to progress in chat (the
        // reported bug). The surface decision picks HOW the gate reaches the
        // operator, never WHETHER the agent waits.
        assert!(server.gate_should_hold(&gate, "s"));
        // A live desktop (SurfaceMode::Await) holds too.
        let _slot = sessions.try_acquire_ws_slot(8).expect("slot");
        assert!(server.gate_should_hold(&gate, "s"));
        // A non-gate action never holds, even with a live surface.
        let spec = crate::position::RunAction::Spec {
            run: "s".into(),
            station: "frame".into(),
            kills: String::new(),
        };
        assert!(!server.gate_should_hold(&spec, "s"));
    }

    #[tokio::test]
    async fn advance_holds_at_a_live_gate_then_reticks_past_it_on_decision() {
        use darkrun_api::{ReviewSessionPayload, SessionPayload, SessionStatus};
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        // A durable decision path exists (the engine's hook) → gates HOLD.
        sessions.enable_durable_decisions();
        // A live desktop → presence Live, so the gate HOLDS (Await mode).
        let _slot = sessions.try_acquire_ws_slot(8).expect("slot");
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        drive_to_user_gate(&server.store(), "r");

        // The operator decides shortly after advance begins holding: land the
        // decision on disk (what the HTTP gate-decider hook does) AND flip the
        // in-memory review session so the await unblocks.
        let task_store = server.store();
        let task_sessions = sessions.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            checkpoint_decide(&task_store, "r", true, None).expect("land the gate on disk");
            task_sessions.upsert(SessionPayload::Review(ReviewSessionPayload {
                session_id: "r".into(),
                status: SessionStatus::Approved,
                ..Default::default()
            }));
        });

        let res = server
            .darkrun_advance(Parameters(RunRef { slug: "r".into() }))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        let v = res.structured_content.unwrap();
        // Held, then re-ticked PAST the gate: the returned action is the release
        // (Manufacture), not the user_gate that was being held.
        assert_eq!(v["action"]["action"], "manufacture");
    }

    #[tokio::test]
    async fn advance_gate_hold_returns_pending_gate_on_timeout() {
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        sessions.enable_durable_decisions(); // a decision path exists → holds apply
        let _slot = sessions.try_acquire_ws_slot(8).expect("slot"); // presence Live
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        drive_to_user_gate(&server.store(), "r");

        let store = server.store();
        let tick = run_tick(&store, "r").expect("gate tick");
        assert!(matches!(
            tick.action,
            crate::position::RunAction::UserGate { .. }
        ));
        // Register the run's review session (what adapt_tick does) so the await
        // has a target; nobody decides, so the bounded hold times out.
        crate::sessions::create_show(&sessions, &store, "r").expect("show");
        let held = server
            .advance_gate_hold(&store, "r", &tick.action, std::time::Duration::from_millis(30))
            .await
            .expect("the gate applies → Some")
            .unwrap();
        let v = held.structured_content.unwrap();
        assert_eq!(v["status"], "pending_gate");
        assert_eq!(v["slug"], "r");
        assert_eq!(v["web_url"], "https://app.darkrun.ai/runs/r");
    }

    /// A `Resolved` outcome whose re-tick STILL yields the same operator gate is
    /// a STALE resolution (the SPA wake flipped the in-memory session `Decided`
    /// without landing the decision on disk, so the disk gate is uncleared). The
    /// hold must NOT hand back the raw gate for an immediate re-call — that would
    /// spin, because the next `await_decision` would return `Resolved` instantly
    /// off the same stale flip. Instead it degrades to the bounded `pending_gate`
    /// keepalive AND resets the session to `Pending` so a subsequent await blocks.
    #[tokio::test]
    async fn advance_self_heals_a_stale_resolution_instead_of_spinning() {
        use darkrun_api::{ReviewSessionPayload, SessionPayload, SessionStatus};
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        sessions.enable_durable_decisions(); // a decision path exists → holds apply
        // A live desktop → presence Live, so the gate WOULD hold (Await mode).
        let _slot = sessions.try_acquire_ws_slot(8).expect("slot");
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        drive_to_user_gate(&server.store(), "r");

        let store = server.store();
        // The gate the run is parked on. `run_tick` re-emits it on every tick
        // because the on-disk gate is NEVER cleared (nobody calls checkpoint_decide).
        let tick = run_tick(&store, "r").expect("gate tick");
        assert!(matches!(
            tick.action,
            crate::position::RunAction::UserGate { .. }
        ));

        // Register the run's review session (what adapt_tick does), then
        // STALE-RESOLVE it exactly the way the SPA wake endpoint
        // (POST /api/advance/:id) does: flip the in-memory review session to
        // `Decided` WITHOUT landing the decision durably. `await_decision` now
        // reads it as resolved immediately, but the disk gate is uncleared.
        crate::sessions::create_show(&sessions, &store, "r").expect("show");
        sessions.upsert(SessionPayload::Review(ReviewSessionPayload {
            session_id: "r".into(),
            status: SessionStatus::Decided,
            ..Default::default()
        }));

        let held = server
            .advance_gate_hold(&store, "r", &tick.action, std::time::Duration::from_millis(30))
            .await
            .expect("the gate applies → Some")
            .unwrap();
        let v = held.structured_content.unwrap();
        // NOT the raw user_gate for immediate re-call — the bounded keepalive.
        assert_eq!(v["status"], "pending_gate");
        assert_eq!(v["slug"], "r");
        assert!(v.get("action").is_none(), "must not hand back the raw gate action");

        // The stale in-memory resolution was CONSUMED: the session is back to
        // Pending, so a subsequent await genuinely BLOCKS (times out) instead of
        // returning Resolved instantly again — no zero-delay spin.
        let sess = sessions.get("r").expect("session still registered");
        assert_eq!(sess.status(), Some(SessionStatus::Pending));
        assert!(matches!(
            sessions
                .await_decision("r", std::time::Duration::from_millis(20))
                .await,
            AwaitOutcome::TimedOut
        ));
    }

    #[tokio::test]
    async fn advance_never_holds_a_dark_autonomous_run() {
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        // A live surface is present — the ONLY thing keeping this from holding is
        // that the run is autonomous.
        let _slot = sessions.try_acquire_ws_slot(8).expect("slot");
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());
        run_start(&server.store(), "r", "software", None, Mode::Dark, "full").expect("dark run");

        // Even at a (fabricated) operator gate with a live surface, a dark run is
        // never held: it must keep today's behavior (return the gate action).
        let gate = crate::position::RunAction::UserGate {
            run: "r".into(),
            station: "frame".into(),
        };
        assert!(!server.gate_should_hold(&gate, "r"), "autonomous run must not hold");
        let held = server
            .advance_gate_hold(&server.store(), "r", &gate, std::time::Duration::from_millis(30))
            .await;
        assert!(
            held.is_none(),
            "no hold for a dark run → the caller returns the gate action immediately"
        );
    }

    #[tokio::test]
    async fn await_tool_returns_pending_on_timeout_then_the_decision() {
        use darkrun_api::{ReviewSessionPayload, SessionPayload, SessionStatus};
        let dir = tempdir().unwrap();
        let sessions = SessionRegistry::new();
        let server = DarkrunServer::with_sessions(dir.path(), sessions.clone());

        // A pending review session — nothing decided yet.
        sessions.upsert(SessionPayload::Review(ReviewSessionPayload {
            session_id: "r".into(),
            status: SessionStatus::Pending,
            ..Default::default()
        }));

        // A short await times out → {status: pending} (the long-poll keepalive).
        let res = server
            .darkrun_await(Parameters(AwaitInput {
                session_id: "r".into(),
                timeout_ms: Some(20),
            }))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        assert_eq!(res.structured_content.unwrap()["status"], "pending");

        // Decide it, then await returns the resolved payload immediately.
        sessions.upsert(SessionPayload::Review(ReviewSessionPayload {
            session_id: "r".into(),
            status: SessionStatus::Approved,
            ..Default::default()
        }));
        let res = server
            .darkrun_await(Parameters(AwaitInput {
                session_id: "r".into(),
                timeout_ms: Some(5_000),
            }))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        let v = res.structured_content.unwrap();
        assert_eq!(v["session_id"], "r");
        assert_eq!(v["status"], "approved");
    }

    #[tokio::test]
    async fn await_tool_errors_on_unknown_session() {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        let res = server
            .darkrun_await(Parameters(AwaitInput {
                session_id: "never".into(),
                timeout_ms: Some(10),
            }))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn factory_list_tool_lists_software() {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        let res = server.darkrun_factory_list().unwrap();
        let v = res.structured_content.unwrap();
        let items = v["items"].as_array().expect("items array");
        let software = items
            .iter()
            .find(|i| i["name"] == "software")
            .expect("software factory listed");
        // Every factory — software included — opens on the fixed FSSBPH spine.
        assert_eq!(software["stations"][0]["name"], "frame");
        // The legal factory appears as a distinct catalog entry.
        assert!(
            items.iter().any(|i| i["name"] == "legal"),
            "legal factory listed"
        );
    }

    #[test]
    fn empty_slug_returns_the_pre_elab_instruction() {
        // Name first: an empty slug isn't an error — run_new returns the
        // pre-elaboration cue so the agent produces a title + slug, then calls
        // back. (The factory/mode/size passed here are ignored without a slug.)
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        let res = server
            .darkrun_run_new(Parameters(RunStartInput {
                slug: "  ".into(),
                factory: "software".into(),
                title: None,
                mode: "solo".into(),
                size: "full".into(),
            }))
            .unwrap();
        assert_eq!(res.is_error, Some(false));
        let v = res.structured_content.expect("structured");
        assert_eq!(v["status"], "needs_name");
    }

    fn started_server() -> (tempfile::TempDir, DarkrunServer) {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        server
            .darkrun_run_new(Parameters(RunStartInput {
                slug: "r".into(),
                factory: "software".into(),
                title: Some("Run".into()),
                mode: "solo".into(),
                size: "full".into(),            }))
            .unwrap();
        (dir, server)
    }

    #[test]
    fn unit_create_get_update_roundtrip() {
        let (_d, server) = started_server();
        let created = server
            .darkrun_unit_create(Parameters(UnitCreateInput {
                slug: "r".into(),
                unit: "u1".into(),
                station: "frame".into(),
                title: Some("First".into()),
                depends_on: vec![],
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(created.is_error, Some(false));

        let got = server
            .darkrun_unit_get(Parameters(UnitRef {
                slug: "r".into(),
                unit: "u1".into(),
            }))
            .unwrap();
        let v = got.structured_content.unwrap();
        assert_eq!(v["slug"], "u1");
        assert_eq!(v["frontmatter"]["station"], "frame");

        let updated = server
            .darkrun_unit_update(Parameters(UnitUpdateInput {
                slug: "r".into(),
                unit: "u1".into(),
                status: Some("completed".into()),
                depends_on: None,
                worker: None,
                inputs: None,
                outputs: None,
                ..Default::default()
            }))
            .unwrap();
        let v = updated.structured_content.unwrap();
        assert_eq!(v["frontmatter"]["status"], "completed");
    }

    #[test]
    fn quality_gate_input_accepts_object_and_string_shapes() {
        // The wire shapes: a full {name, command} object AND a bare command
        // string must BOTH deserialize (untagged); the string form used to
        // bounce with -32602 and force a retry for an unambiguous payload.
        let gates: Vec<QualityGateInput> = serde_json::from_value(serde_json::json!([
            { "name": "lint", "command": "cargo clippy" },
            "cargo test -p darkrun-core",
        ]))
        .expect("both shapes decode");
        let domain: Vec<darkrun_core::domain::QualityGate> =
            gates.iter().map(QualityGateInput::to_domain).collect();
        assert_eq!(domain[0].name, "lint");
        assert_eq!(domain[0].command, "cargo clippy");
        // The shorthand derives its name from the command.
        assert_eq!(domain[1].name, "cargo-test");
        assert_eq!(domain[1].command, "cargo test -p darkrun-core");
    }

    #[test]
    fn derived_gate_name_covers_paths_flags_and_bare_programs() {
        assert_eq!(derived_gate_name("cargo test -p x"), "cargo-test");
        // A pathy program names by basename; a flag is not a subcommand.
        assert_eq!(derived_gate_name("./scripts/check.sh --fast"), "check.sh");
        assert_eq!(derived_gate_name("eslint --max-warnings 0"), "eslint");
        assert_eq!(derived_gate_name("make"), "make");
        // Degenerate input falls back to the string itself.
        assert_eq!(derived_gate_name(""), "");
    }

    #[test]
    fn unit_create_accepts_string_quality_gates() {
        let (_d, server) = started_server();
        let created = server
            .darkrun_unit_create(Parameters(UnitCreateInput {
                slug: "r".into(),
                unit: "u1".into(),
                station: "frame".into(),
                title: None,
                depends_on: vec![],
                quality_gates: Some(vec![
                    QualityGateInput::Command("cargo test".into()),
                    QualityGateInput::Named {
                        name: "lint".into(),
                        command: "cargo clippy".into(),
                    },
                ]),
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(created.is_error, Some(false));
        let v = created.structured_content.unwrap();
        let gates = &v["frontmatter"]["quality_gates"];
        assert_eq!(gates[0]["name"], "cargo-test");
        assert_eq!(gates[0]["command"], "cargo test");
        assert_eq!(gates[1]["name"], "lint");
        assert_eq!(gates[1]["command"], "cargo clippy");
    }

    #[test]
    fn unit_update_rejects_bad_status() {
        let (_d, server) = started_server();
        server
            .darkrun_unit_create(Parameters(UnitCreateInput {
                slug: "r".into(),
                unit: "u1".into(),
                station: "frame".into(),
                title: None,
                depends_on: vec![],
                ..Default::default()
            }))
            .unwrap();
        let res = server
            .darkrun_unit_update(Parameters(UnitUpdateInput {
                slug: "r".into(),
                unit: "u1".into(),
                status: Some("nonsense".into()),
                depends_on: None,
                worker: None,
                inputs: None,
                outputs: None,
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn feedback_create_list_resolve_flow() {
        let (_d, server) = started_server();
        let created = server
            .darkrun_feedback_create(Parameters(FeedbackCreateInput {
                slug: "r".into(),
                station: "frame".into(),
                body: "widget overflows".into(),
                severity: Some("high".into()),
                origin: None,
                invalidates: None,
            }))
            .unwrap();
        let v = created.structured_content.unwrap();
        let id = v["id"].as_str().unwrap().to_string();
        assert_eq!(v["severity"], "high");

        // Listing shows the open item.
        let listed = server
            .darkrun_feedback_list(Parameters(FeedbackListInput {
                slug: "r".into(),
                include_settled: true,
            }))
            .unwrap();
        let v = listed.structured_content.unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 1);

        // Resolve it terminally.
        let resolved = server
            .darkrun_feedback_resolve(Parameters(FeedbackResolveInput {
                slug: "r".into(),
                feedback_id: id,
                status: "addressed".into(),
                reply: None,
            }))
            .unwrap();
        let v = resolved.structured_content.unwrap();
        assert_eq!(v["status"], "addressed");

        // Hiding settled now yields an empty list.
        let listed = server
            .darkrun_feedback_list(Parameters(FeedbackListInput {
                slug: "r".into(),
                include_settled: false,
            }))
            .unwrap();
        let v = listed.structured_content.unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn feedback_resolve_rejects_non_terminal_status() {
        let (_d, server) = started_server();
        let created = server
            .darkrun_feedback_create(Parameters(FeedbackCreateInput {
                slug: "r".into(),
                station: "frame".into(),
                body: "x".into(),
                severity: None,
                origin: None,
                invalidates: None,
            }))
            .unwrap();
        let id = created.structured_content.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let res = server
            .darkrun_feedback_resolve(Parameters(FeedbackResolveInput {
                slug: "r".into(),
                feedback_id: id,
                status: "fixing".into(),
                reply: None,
            }))
            .unwrap();
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn feedback_reject_and_move() {
        let (_d, server) = started_server();
        let a = server
            .darkrun_feedback_create(Parameters(FeedbackCreateInput {
                slug: "r".into(),
                station: "frame".into(),
                body: "a".into(),
                severity: None,
                origin: None,
                invalidates: None,
            }))
            .unwrap();
        let id_a = a.structured_content.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let moved = server
            .darkrun_feedback_move(Parameters(FeedbackMoveInput {
                slug: "r".into(),
                feedback_id: id_a.clone(),
                to_station: "shape".into(),
            }))
            .unwrap();
        assert_eq!(moved.structured_content.unwrap()["station"], "shape");

        let rejected = server
            .darkrun_feedback_reject(Parameters(FeedbackRejectInput {
                slug: "r".into(),
                feedback_id: id_a,
                reason: "duplicate".into(),
            }))
            .unwrap();
        assert_eq!(rejected.structured_content.unwrap()["status"], "rejected");
    }

    #[test]
    fn run_list_and_archive_tools() {
        let (_d, server) = started_server();
        let listed = server
            .darkrun_run_list(Parameters(RunListInput {
                include_archived: false,
            }))
            .unwrap();
        assert_eq!(
            listed.structured_content.unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        server
            .darkrun_run_archive(Parameters(RunArchiveInput {
                slug: "r".into(),
                archived: true,
            }))
            .unwrap();

        let listed = server
            .darkrun_run_list(Parameters(RunListInput {
                include_archived: false,
            }))
            .unwrap();
        assert_eq!(
            listed.structured_content.unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let listed = server
            .darkrun_run_list(Parameters(RunListInput {
                include_archived: true,
            }))
            .unwrap();
        assert_eq!(
            listed.structured_content.unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn annotation_submit_list_payload_wire_flow() {
        let (_d, server) = started_server();
        // Submit a text annotation via the wire-typed tool.
        let submitted = server
            .darkrun_annotation_submit(Parameters(AnnotationSubmitInput {
                slug: "r".into(),
                author: Some("human".into()),
                work_item: WorkItemInput {
                    kind: "output".into(),
                    id: "payment".into(),
                    station: "build".into(),
                },
                artifact: Some(serde_json::json!({
                    "id": "payment.rs",
                    "path": "src/payment.rs",
                    "type": "text",
                    "version_sha": "9f3c"
                })),
                anchor: Some(serde_json::json!({
                    "anchor_type": "text",
                    "range": { "start_line": 42, "start_col": 0, "end_line": 42, "end_col": 9 },
                    "quote": "fn charge"
                })),
                expression: Some(serde_json::json!({ "tool": "select" })),
                comment: "handle the declined-card path".into(),
                ask: serde_json::json!({ "kind": "change", "severity": "should" }),
                suggestion: None,
            }))
            .unwrap();
        assert_eq!(submitted.is_error, Some(false));
        let v = submitted.structured_content.unwrap();
        assert!(v["annotation"]["id"].as_str().unwrap().starts_with("anno_"));

        // List it back with the severity steering.
        let listed = server
            .darkrun_annotation_list(Parameters(AnnotationListInput {
                slug: "r".into(),
                work_item: WorkItemInput {
                    kind: "output".into(),
                    id: "payment".into(),
                    station: "build".into(),
                },
                open_only: false,
            }))
            .unwrap();
        let v = listed.structured_content.unwrap();
        assert_eq!(v["annotations"].as_array().unwrap().len(), 1);
        assert_eq!(v["should"], 1);
        assert_eq!(v["checkpoint_button_primary"], "request_changes");

        // The agent re-reference payload resolves it to file:line.
        let payload = server
            .darkrun_annotation_payload(Parameters(AnnotationListInput {
                slug: "r".into(),
                work_item: WorkItemInput {
                    kind: "output".into(),
                    id: "payment".into(),
                    station: "build".into(),
                },
                open_only: true,
            }))
            .unwrap();
        let v = payload.structured_content.unwrap();
        assert_eq!(v["items"][0]["source"]["kind"], "text");
        assert_eq!(v["items"][0]["source"]["path"], "src/payment.rs");
        assert_eq!(v["items"][0]["source"]["start_line"], 42);
    }

    /// IP-1/INT-2 regression: an OPEN `must` annotation blocks a clean Approve, and
    /// before this fix there was NO wired path to close it — the run could wedge.
    /// `darkrun_annotation_resolve` is that path: resolving the annotation clears
    /// the block.
    #[test]
    fn annotation_resolve_unblocks_the_checkpoint() {
        let (_d, server) = started_server();
        let station_query = || WorkItemInput {
            kind: "station".into(),
            id: String::new(),
            station: "build".into(),
        };
        let blocks = |server: &DarkrunServer| -> bool {
            server
                .darkrun_annotation_list(Parameters(AnnotationListInput {
                    slug: "r".into(),
                    work_item: station_query(),
                    open_only: false,
                }))
                .unwrap()
                .structured_content
                .unwrap()["blocks_clean_approve"]
                .as_bool()
                .unwrap()
        };

        // Submit an OPEN `must` station note — it blocks a clean Approve.
        let submitted = server
            .darkrun_annotation_submit(Parameters(AnnotationSubmitInput {
                slug: "r".into(),
                author: Some("human".into()),
                work_item: station_query(),
                artifact: None,
                anchor: None,
                expression: None,
                comment: "overall: tighten the error handling".into(),
                ask: serde_json::json!({ "kind": "change", "severity": "must" }),
                suggestion: None,
            }))
            .unwrap();
        let id = submitted.structured_content.unwrap()["annotation"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(blocks(&server), "an open must annotation blocks Approve");

        // Resolve it (a fix landed) — the previously-missing verb.
        let resolved = server
            .darkrun_annotation_resolve(Parameters(AnnotationResolveInput {
                slug: "r".into(),
                annotation_id: id.clone(),
                status: Some("addressed".into()),
            }))
            .unwrap();
        assert_eq!(resolved.is_error, Some(false));
        assert_eq!(resolved.structured_content.unwrap()["status"], "addressed");

        // With it resolved, nothing blocks a clean Approve any more.
        assert!(!blocks(&server), "a resolved annotation no longer blocks Approve");

        // An unknown id is a clean error, not a panic.
        let missing = server
            .darkrun_annotation_resolve(Parameters(AnnotationResolveInput {
                slug: "r".into(),
                annotation_id: "anno_nope".into(),
                status: None,
            }))
            .unwrap();
        assert_eq!(missing.is_error, Some(true));

        // An invalid resolution token is refused.
        let bad = server
            .darkrun_annotation_resolve(Parameters(AnnotationResolveInput {
                slug: "r".into(),
                annotation_id: id,
                status: Some("banana".into()),
            }))
            .unwrap();
        assert_eq!(bad.is_error, Some(true));
    }

    /// INT-3 regression: a confirmed WHOLE-RUN reset must RETIRE that run's live
    /// sessions from the registry (else a subscribed desktop sits on a zombie gate
    /// for a deleted run) while leaving a sibling run's session intact.
    #[test]
    fn run_reset_retires_the_runs_sessions_but_not_a_siblings() {
        use darkrun_api::SessionPayload;
        let (_d, server) = started_server();
        // A live review session for run "r" (the reset target) and a sibling "s".
        let review = |slug: &str| -> SessionPayload {
            serde_json::from_value(serde_json::json!({
                "session_type": "review", "session_id": slug, "status": "pending", "run_slug": slug
            }))
            .unwrap()
        };
        server.sessions().upsert_under("r", review("r"));
        server.sessions().upsert_under("s", review("s"));
        assert!(server.sessions().get("r").is_some());

        // Confirmed whole-run reset retires r's sessions.
        let out = server
            .darkrun_run_reset(Parameters(RunResetInput {
                slug: "r".into(),
                station: None,
                confirm: true,
            }))
            .unwrap();
        assert_eq!(out.is_error, Some(false));
        assert!(server.sessions().get("r").is_none(), "the reset run's session is retired");
        assert!(server.sessions().get("s").is_some(), "a sibling run's session survives");
    }

    #[test]
    fn annotation_submit_rejects_bad_work_item_kind() {
        let (_d, server) = started_server();
        let res = server
            .darkrun_annotation_submit(Parameters(AnnotationSubmitInput {
                slug: "r".into(),
                author: None,
                work_item: WorkItemInput {
                    kind: "nonsense".into(),
                    id: "x".into(),
                    station: "build".into(),
                },
                artifact: None,
                anchor: None,
                comment: "x".into(),
                expression: None,
                ask: serde_json::json!({ "kind": "change", "severity": "must" }),
                suggestion: None,
            }))
            .unwrap();
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn factory_detail_tool() {
        let dir = tempdir().unwrap();
        let server = DarkrunServer::new(dir.path());
        let res = server
            .darkrun_factory_detail(Parameters(FactoryRef {
                factory: "software".into(),
            }))
            .unwrap();
        let v = res.structured_content.unwrap();
        assert_eq!(v["name"], "software");
        assert_eq!(v["stations"].as_array().unwrap().len(), 6);
        assert_eq!(v["stations"][5]["name"], "harden");

        let bad = server
            .darkrun_factory_detail(Parameters(FactoryRef {
                factory: "nope".into(),
            }))
            .unwrap();
        assert_eq!(bad.is_error, Some(true));
    }
}

/// Handler-coverage smoke: construct the tool server and CALL every MCP handler
/// at least once (most on both the Ok and an Err path), so the thin
/// `Parameters -> service-call -> ok_json/err_text` wrappers are all exercised.
/// This guards the tool surface against an advertised-but-unexercised handler and
/// pins the request/response plumbing of each tool.
#[cfg(test)]
mod handler_smoke {
    use super::*;
    use tempfile::tempdir;

    /// Pull a freshly-minted visual-session id out of a create result.
    fn session_id(res: &CallToolResult) -> String {
        res.structured_content
            .as_ref()
            .and_then(|v| v.get("session_id"))
            .and_then(|s| s.as_str())
            .expect("create result carries a session_id")
            .to_string()
    }

    #[tokio::test]
    async fn every_handler_executes_both_paths() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());

        // ── argument-free / stateless readers ──────────────────────────────
        s.darkrun_factory_list().unwrap();
        s.darkrun_version_info(Parameters(NoInput {})).unwrap();
        s.darkrun_changelog(Parameters(ChangelogInput { version: None })).unwrap();
        s.darkrun_changelog(Parameters(ChangelogInput { version: Some("0.1.0".into()) })).unwrap();
        s.darkrun_factory_detail(Parameters(FactoryRef { factory: "software".into() })).unwrap();
        s.darkrun_factory_detail(Parameters(FactoryRef { factory: "nope".into() })).unwrap();
        s.darkrun_backlog(Parameters(BacklogInput::default())).unwrap();
        s.darkrun_setup(Parameters(SetupInput { apply: false })).unwrap();
        s.darkrun_gate_review(Parameters(GateReviewInput { slug: None })).unwrap();
        s.darkrun_report(Parameters(ReportInput {
            message: "smoke report".into(),
            contact_email: None,
            name: None,
        }))
        .unwrap();
        s.darkrun_run_list(Parameters(RunListInput { include_archived: true })).unwrap();

        // ── error arms on an absent run ────────────────────────────────────
        let rr = |slug: &str| RunRef { slug: slug.into() };
        assert_eq!(
            s.darkrun_advance(Parameters(rr("ghost"))).await.unwrap().is_error,
            Some(true)
        );
        s.darkrun_run_inspect(Parameters(RunShowRef { slug: Some("ghost".into()) })).unwrap();
        s.darkrun_unit_list(Parameters(rr("ghost"))).unwrap();

        // ── start a real run + drive a little state ────────────────────────
        s.darkrun_run_new(Parameters(RunStartInput {
            slug: "r".into(),
            factory: "software".into(),
            title: Some("Smoke".into()),
            mode: "solo".into(),
            size: "full".into(),        }))
        .unwrap();
        s.darkrun_advance(Parameters(rr("r"))).await.unwrap();
        s.darkrun_run_inspect(Parameters(RunShowRef { slug: Some("r".into()) })).unwrap();
        s.darkrun_run_surface(Parameters(RunSurfaceInput {
            slug: "r".into(),
            surface: Some("data".into()),
        }))
        .unwrap();
        s.darkrun_run_surface(Parameters(RunSurfaceInput { slug: "r".into(), surface: None })).unwrap();
        s.darkrun_external_ref(Parameters(ExternalRefInput {
            slug: "r".into(),
            key: Some("ticket".into()),
            value: Some("JIRA-1".into()),
        }))
        .unwrap();
        s.darkrun_external_ref(Parameters(ExternalRefInput { slug: "r".into(), key: None, value: None })).unwrap();
        s.darkrun_proof_attach(Parameters(ProofAttachInput {
            slug: "r".into(),
            proof: serde_json::json!({ "surface": "data", "bench": { "p50": 1.5 } }),
            station: Some("frame".into()),
        }))
        .unwrap();
        s.darkrun_proof_get(Parameters(ProofGetInput { slug: "r".into(), station: None })).unwrap();

        // ── units ──────────────────────────────────────────────────────────
        s.darkrun_unit_create(Parameters(UnitCreateInput {
            slug: "r".into(),
            unit: "u1".into(),
            station: "frame".into(),
            title: Some("Unit one".into()),
            depends_on: vec![],
            ..Default::default()
        }))
        .unwrap();
        s.darkrun_unit_get(Parameters(UnitRef { slug: "r".into(), unit: "u1".into() })).unwrap();
        s.darkrun_unit_list(Parameters(rr("r"))).unwrap();
        s.darkrun_unit_update(Parameters(UnitUpdateInput {
            slug: "r".into(),
            unit: "u1".into(),
            status: Some("in_progress".into()),
            depends_on: None,
            worker: Some("make".into()),
            inputs: None,
            outputs: Some(vec!["src/x.rs".into()]),
            ..Default::default()
        }))
        .unwrap();
        s.darkrun_unit_beat(Parameters(UnitIterateInput {
            slug: "r".into(),
            unit: "u1".into(),
            worker: "make".into(),
            result: "advance".into(),
            note: Some("did the thing".into()),
            next_worker: Some("challenge".into()),
        }))
        .unwrap();
        s.darkrun_quality_gate_record(Parameters(GateRecordInput {
            slug: "r".into(),
            unit: "u1".into(),
            gate: "tests".into(),
            status: "pass".into(),
            detail: None,
            nonce: None,
        }))
        .unwrap();
        s.darkrun_unit_reset(Parameters(UnitResetInput { slug: "r".into(), unit: "u1".into(), confirm: true })).unwrap();

        // ── stamps + elaboration + gate choice ─────────────────────────────
        s.darkrun_review_stamp(Parameters(ReviewStampInput {
            slug: "r".into(),
            station: "frame".into(),
            role: "spec".into(),
            kind: "review".into(),
        }))
        .unwrap();
        s.darkrun_run_review_stamp(Parameters(RunReviewStampInput {
            slug: "r".into(),
            role: "integration-auditor".into(),
        }))
        .unwrap();
        s.darkrun_elaborate_seal(Parameters(ElaborateSealInput { slug: "r".into(), station: "frame".into() })).unwrap();

        // ── feedback lifecycle ─────────────────────────────────────────────
        let fb = s
            .darkrun_feedback_create(Parameters(FeedbackCreateInput {
                slug: "r".into(),
                station: "frame".into(),
                body: "a finding".into(),
                severity: Some("high".into()),
                origin: Some("operator".into()),
                invalidates: Some(vec!["spec".into()]),
            }))
            .unwrap();
        let fb_id = fb.structured_content.unwrap()["id"].as_str().unwrap().to_string();
        s.darkrun_feedback_list(Parameters(FeedbackListInput { slug: "r".into(), include_settled: true })).unwrap();
        s.darkrun_feedback_set_targets(Parameters(FeedbackSetTargetsInput {
            slug: "r".into(),
            feedback_id: fb_id.clone(),
            invalidates: vec!["spec".into()],
        }))
        .unwrap();
        s.darkrun_feedback_move(Parameters(FeedbackMoveInput {
            slug: "r".into(),
            feedback_id: fb_id.clone(),
            to_station: "specify".into(),
        }))
        .unwrap();
        s.darkrun_feedback_resolve(Parameters(FeedbackResolveInput {
            slug: "r".into(),
            feedback_id: fb_id.clone(),
            status: "addressed".into(),
            reply: Some("fixed it".into()),
        }))
        .unwrap();
        // A second finding we reject.
        let fb2 = s
            .darkrun_feedback_create(Parameters(FeedbackCreateInput {
                slug: "r".into(),
                station: "frame".into(),
                body: "stale finding".into(),
                severity: None,
                origin: None,
                invalidates: None,
            }))
            .unwrap();
        let fb2_id = fb2.structured_content.unwrap()["id"].as_str().unwrap().to_string();
        s.darkrun_feedback_reject(Parameters(FeedbackRejectInput {
            slug: "r".into(),
            feedback_id: fb2_id,
            reason: "no longer applies".into(),
        }))
        .unwrap();

        // ── reflections + drift + checkpoint decide ────────────────────────
        s.darkrun_reflection_record(Parameters(ReflectionRecordInput {
            slug: "r".into(),
            body: "learned something".into(),
            station: Some("frame".into()),
        }))
        .unwrap();
        s.darkrun_reflection_list(Parameters(ReflectionListInput { slug: "r".into() })).unwrap();
        s.darkrun_drift_witness(Parameters(DriftAcceptInput { slug: "r".into(), path: "frame/frame.md".into() })).unwrap();
        s.darkrun_checkpoint_decide(Parameters(CheckpointDecideInput {
            slug: "r".into(),
            approved: false,
            feedback: Some("hold".into()),
        }))
        .unwrap();

        // ── annotations ────────────────────────────────────────────────────
        let work_item = WorkItemInput { kind: "station".into(), id: String::new(), station: "frame".into() };
        s.darkrun_annotation_submit(Parameters(AnnotationSubmitInput {
            slug: "r".into(),
            author: Some("human".into()),
            work_item: work_item.clone(),
            artifact: None,
            anchor: None,
            expression: None,
            comment: "station note".into(),
            ask: serde_json::json!({ "kind": "question", "severity": "should" }),
            suggestion: None,
        }))
        .unwrap();
        s.darkrun_annotation_list(Parameters(AnnotationListInput {
            slug: "r".into(),
            work_item: work_item.clone(),
            open_only: false,
        }))
        .unwrap();
        s.darkrun_annotation_payload(Parameters(AnnotationListInput {
            slug: "r".into(),
            work_item,
            open_only: true,
        }))
        .unwrap();

        // ── visual sessions: create then read back ─────────────────────────
        let q = s
            .darkrun_question(Parameters(QuestionInput {
                slug: "r".into(),
                title: None,
                prompt: "Pick one".into(),
                context: None,
                options: vec![QuestionOptionInput {
                    id: "a".into(),
                    label: "A".into(),
                    image_url: None,
                    image_url_light: None,
                    description: None,
                }],
                multi_select: false,
                image_urls: vec![],
            }))
            .unwrap();
        s.darkrun_question_result(Parameters(SessionResultInput { slug: "r".into(), session_id: session_id(&q) })).unwrap();
        let d = s
            .darkrun_direction(Parameters(DirectionInput {
                slug: "r".into(),
                title: None,
                prompt: "Choose a direction".into(),
                context: None,
                archetypes: vec![ArchetypeInput {
                    id: "x".into(),
                    label: "X".into(),
                    image_url: "http://img/x.png".into(),
                    image_url_light: None,
                    description: "the x".into(),
                }],
            }))
            .unwrap();
        s.darkrun_direction_result(Parameters(SessionResultInput { slug: "r".into(), session_id: session_id(&d) })).unwrap();
        let p = s
            .darkrun_picker(Parameters(PickerInput {
                slug: "r".into(),
                kind: "confirm".into(),
                title: "Confirm".into(),
                prompt: "Yes?".into(),
                options: vec![PickerOptionInput {
                    id: "yes".into(),
                    label: "Yes".into(),
                    description: None,
                    secondary: None,
                }],
            }))
            .unwrap();
        s.darkrun_picker_result(Parameters(SessionResultInput { slug: "r".into(), session_id: session_id(&p) })).unwrap();

        // ── admin / recovery / scaffolding ─────────────────────────────────
        s.darkrun_debug(Parameters(DebugInput {
            slug: "r".into(),
            op: "preview_cursor".into(),
            station: None,
            field: None,
            value: None,
            feedback_id: None,
            reason: None,
            confirm: false,
        }))
        .unwrap();
        s.darkrun_human_write(Parameters(HumanWriteInput {
            path: "notes/smoke.txt".into(),
            content: "hello".into(),
        }))
        .unwrap();
        s.darkrun_scaffold(Parameters(ScaffoldInput {
            kind: "factory".into(),
            name: "smoke-factory".into(),
            factory: None,
            station: None,
        }))
        .unwrap();
        s.darkrun_run_archive(Parameters(RunArchiveInput { slug: "r".into(), archived: true })).unwrap();
        s.darkrun_run_reset(Parameters(RunResetInput {
            slug: "r".into(),
            station: None,
            confirm: false,
        }))
        .unwrap();
        s.darkrun_zap(Parameters(ZapInput {
            task: "print hello".into(),
            factory: None,
            station: None,
        }))
        .unwrap();
    }

    /// The error arms: every slug-scoped handler called against a ghost run
    /// returns an error result (the `Err(e) => Ok(err_text(e))` tail) — covers the
    /// failure half of each wrapper that `every_handler_executes` hit on success.
    #[tokio::test]
    async fn slug_scoped_handlers_error_on_a_ghost_run() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let g = || "ghost".to_string();

        // Reads against a missing run hit the `Err(e) => err_text` tail.
        let is_err = |r: CallToolResult| r.is_error == Some(true);
        assert!(is_err(s.darkrun_advance(Parameters(RunRef { slug: g() })).await.unwrap()));
        assert!(is_err(s.darkrun_unit_get(Parameters(UnitRef { slug: g(), unit: "u".into() })).unwrap()));
        assert!(is_err(s.darkrun_feedback_resolve(Parameters(FeedbackResolveInput { slug: g(), feedback_id: "fb-1".into(), status: "addressed".into(), reply: None })).unwrap()));
        assert!(is_err(s.darkrun_proof_get(Parameters(ProofGetInput { slug: g(), station: None })).unwrap()));
        // Bad-input arms that error regardless of run state.
        assert!(is_err(s.darkrun_scaffold(Parameters(ScaffoldInput { kind: "gizmo".into(), name: "x".into(), factory: None, station: None })).unwrap()));
        assert!(is_err(s.darkrun_human_write(Parameters(HumanWriteInput { path: "/etc/passwd".into(), content: "x".into() })).unwrap()));

        // Every other slug-scoped wrapper is *called* against the ghost run so its
        // body executes (the failing ones cover their err tail; the write-style
        // ones cover the success tail) — the point is to drive the wrapper.
        let _ = s.darkrun_checkpoint_decide(Parameters(CheckpointDecideInput { slug: g(), approved: true, feedback: None }));
        let _ = s.darkrun_unit_create(Parameters(UnitCreateInput { slug: g(), unit: "u".into(), station: "frame".into(), title: None, depends_on: vec![],  ..Default::default() }));
        let _ = s.darkrun_unit_update(Parameters(UnitUpdateInput { slug: g(), unit: "u".into(), status: Some("bogus".into()), depends_on: None, worker: None, inputs: None, outputs: None,  ..Default::default() }));
        let _ = s.darkrun_unit_beat(Parameters(UnitIterateInput { slug: g(), unit: "u".into(), worker: "w".into(), result: "advance".into(), note: None, next_worker: None }));
        let _ = s.darkrun_unit_reset(Parameters(UnitResetInput { slug: g(), unit: "u".into(), confirm: true }));
        let _ = s.darkrun_quality_gate_record(Parameters(GateRecordInput { slug: g(), unit: "u".into(), gate: "t".into(), status: "pass".into(), detail: None, nonce: None }));
        let _ = s.darkrun_review_stamp(Parameters(ReviewStampInput { slug: g(), station: "frame".into(), role: "r".into(), kind: "review".into() }));
        let _ = s.darkrun_run_review_stamp(Parameters(RunReviewStampInput { slug: g(), role: "r".into() }));
        let _ = s.darkrun_elaborate_seal(Parameters(ElaborateSealInput { slug: g(), station: "frame".into() }));
        let _ = s.darkrun_feedback_create(Parameters(FeedbackCreateInput { slug: g(), station: "frame".into(), body: "x".into(), severity: None, origin: None, invalidates: None }));
        let _ = s.darkrun_feedback_reject(Parameters(FeedbackRejectInput { slug: g(), feedback_id: "fb-1".into(), reason: "x".into() }));
        let _ = s.darkrun_feedback_move(Parameters(FeedbackMoveInput { slug: g(), feedback_id: "fb-1".into(), to_station: "specify".into() }));
        let _ = s.darkrun_feedback_set_targets(Parameters(FeedbackSetTargetsInput { slug: g(), feedback_id: "fb-1".into(), invalidates: vec![] }));
        let _ = s.darkrun_drift_witness(Parameters(DriftAcceptInput { slug: g(), path: "x".into() }));
        let _ = s.darkrun_reflection_record(Parameters(ReflectionRecordInput { slug: g(), body: "x".into(), station: None }));
        let _ = s.darkrun_run_surface(Parameters(RunSurfaceInput { slug: g(), surface: Some("data".into()) }));
        let _ = s.darkrun_proof_attach(Parameters(ProofAttachInput { slug: g(), proof: serde_json::json!({}), station: None }));
        let _ = s.darkrun_external_ref(Parameters(ExternalRefInput { slug: g(), key: Some("ticket".into()), value: Some("x".into()) }));
        let _ = s.darkrun_run_archive(Parameters(RunArchiveInput { slug: g(), archived: true }));
        let _ = s.darkrun_debug(Parameters(DebugInput { slug: g(), op: "preview_cursor".into(), station: None, field: None, value: None, feedback_id: None, reason: None, confirm: false }));
    }

    /// The slug-optional resolver + builder seams + small parse/format helpers.
    #[test]
    fn server_builders_resolver_and_parse_helpers() {
        let dir = tempdir().unwrap();
        // Builder chain + accessors.
        let s = DarkrunServer::new(dir.path())
            .with_announced_addr("127.0.0.1:4400".parse().unwrap())
            .with_harness(darkrun_harness::Harness::Cursor);
        let _ = s.capabilities();
        let _ = s.sessions();

        // resolve_run_slug: explicit wins; sole-run inference; none on empty.
        let store = s.store();
        assert_eq!(s.resolve_run_slug(&store, Some(" pinned ")).as_deref(), Some("pinned"));
        assert_eq!(s.resolve_run_slug(&store, None), None);
        run_start(&store, "only", "software", None, Mode::Solo, "full").unwrap();
        assert_eq!(s.resolve_run_slug(&store, None).as_deref(), Some("only"));
        // darkrun_run_inspect with no slug now infers the sole run.
        assert!(s.darkrun_run_inspect(Parameters(RunShowRef { slug: None })).unwrap().is_error != Some(true));

        // slug_from_branch.
        assert_eq!(slug_from_branch("darkrun/abc/main").as_deref(), Some("abc"));
        assert_eq!(slug_from_branch("darkrun//main"), None);
        assert_eq!(slug_from_branch("feature/x"), None);

        // ensure_object wraps non-objects; passes objects through.
        assert!(ensure_object(serde_json::json!([1, 2])).get("items").is_some());
        assert!(ensure_object(serde_json::json!(5)).get("value").is_some());
        assert!(ensure_object(serde_json::json!({"a": 1})).get("a").is_some());

        // parse helpers cover every token + the unknown fallthrough.
        for t in ["pending", "active", "in_progress", "completed", "blocked"] {
            assert!(parse_status_arg(t).is_some());
        }
        assert!(parse_status_arg("nope").is_none());
        for t in ["pending", "fixing", "addressed", "answered", "non_actionable", "escalated", "closed", "rejected"] {
            assert!(parse_feedback_status_arg(t).is_some());
        }
        assert!(parse_feedback_status_arg("nope").is_none());
    }

    #[test]
    fn invalid_enum_tokens_hit_the_error_arms() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        s.darkrun_run_new(Parameters(RunStartInput { slug: "r".into(), factory: "software".into(), title: None, mode: "solo".into(), size: "full".into() })).unwrap();
        s.darkrun_unit_create(Parameters(UnitCreateInput { slug: "r".into(), unit: "u1".into(), station: "frame".into(), title: None, depends_on: vec![],  ..Default::default() })).unwrap();
        let is_err = |r: CallToolResult| r.is_error == Some(true);
        assert!(is_err(s.darkrun_unit_beat(Parameters(UnitIterateInput { slug: "r".into(), unit: "u1".into(), worker: "w".into(), result: "bogus".into(), note: None, next_worker: None })).unwrap()));
        assert!(is_err(s.darkrun_quality_gate_record(Parameters(GateRecordInput { slug: "r".into(), unit: "u1".into(), gate: "t".into(), status: "bogus".into(), detail: None, nonce: None })).unwrap()));
        assert!(is_err(s.darkrun_review_stamp(Parameters(ReviewStampInput { slug: "r".into(), station: "frame".into(), role: "x".into(), kind: "bogus".into() })).unwrap()));
    }

    #[test]
    fn resolve_run_slug_uses_the_active_run_pointer() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "first", "software", None, Mode::Solo, "full").unwrap();
        run_start(&store, "second", "software", None, Mode::Solo, "full").unwrap();
        // Two runs -> the sole-run shortcut cannot fire; the active pointer wins.
        store.set_active_run("second").unwrap();
        assert_eq!(s.resolve_run_slug(&store, None).as_deref(), Some("second"));
    }

    #[test]
    fn resolve_run_slug_infers_the_sole_non_archived_run() {
        use darkrun_core::domain::Status;
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        // Two runs, neither inferable as "active": the live one is Completed (so
        // the active-run inference yields None) and the other is archived. With no
        // active pointer and no git branch, resolution falls to step 4 — the sole
        // *non-archived* run wins.
        run_start(&store, "live", "software", None, Mode::Solo, "full").unwrap();
        run_start(&store, "old", "software", None, Mode::Solo, "full").unwrap();

        let mut live = store.read_run("live").unwrap();
        live.frontmatter.status = Status::Completed;
        store.write_run(&live).unwrap();
        let mut old = store.read_run("old").unwrap();
        old.frontmatter.status = Status::Completed;
        old.frontmatter.archived = Some(true);
        store.write_run(&old).unwrap();

        store.clear_active_run().unwrap();
        assert!(store.active_run().unwrap().is_none(), "neither run is active");
        assert_eq!(s.resolve_run_slug(&store, None).as_deref(), Some("live"));
    }

    #[test]
    fn list_handlers_surface_an_unreadable_collection_dir() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "r", "software", None, Mode::Solo, "full").unwrap();

        // Plant a regular FILE where each collection directory belongs — reading
        // it as a directory fails, so the list handlers must surface a tool error
        // rather than panic.
        std::fs::write(store.feedback_dir("r"), "not a dir").unwrap();
        std::fs::write(store.reflections_dir("r"), "not a dir").unwrap();
        std::fs::write(store.annotations_dir("r"), "not a dir").unwrap();

        assert_eq!(
            s.darkrun_feedback_list(Parameters(FeedbackListInput { slug: "r".into(), include_settled: true }))
                .unwrap().is_error,
            Some(true)
        );
        assert_eq!(
            s.darkrun_reflection_list(Parameters(ReflectionListInput { slug: "r".into() }))
                .unwrap().is_error,
            Some(true)
        );
        assert_eq!(
            s.darkrun_annotation_list(Parameters(AnnotationListInput {
                slug: "r".into(),
                work_item: WorkItemInput { kind: "station".into(), id: String::new(), station: "frame".into() },
                open_only: false,
            })).unwrap().is_error,
            Some(true)
        );

        // annotation_payload reads the same unreadable annotations dir → error.
        assert_eq!(
            s.darkrun_annotation_payload(Parameters(AnnotationListInput {
                slug: "r".into(),
                work_item: WorkItemInput { kind: "station".into(), id: String::new(), station: "frame".into() },
                open_only: true,
            })).unwrap().is_error,
            Some(true)
        );

        // reflection_record writes into the unreadable reflections dir → error.
        assert_eq!(
            s.darkrun_reflection_record(Parameters(ReflectionRecordInput {
                slug: "r".into(), body: "retro".into(), station: Some("frame".into()),
            })).unwrap().is_error,
            Some(true)
        );

        // review_stamp tolerates an unreadable feedback dir (its open-finding scan
        // falls back to empty) and still stamps without erroring.
        let stamped = s.darkrun_review_stamp(Parameters(ReviewStampInput {
            slug: "r".into(), station: "frame".into(), role: "value".into(), kind: "review".into(),
        })).unwrap();
        assert!(stamped.is_error != Some(true), "feedback-scan fault degrades to a clean stamp");
    }

    #[test]
    fn meta_handlers_surface_filesystem_write_faults() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let darkrun = dir.path().join(".darkrun");
        std::fs::create_dir_all(&darkrun).unwrap();
        let s = DarkrunServer::new(dir.path());

        // report: a FILE where `.darkrun/reports` belongs fails the create_dir_all.
        std::fs::write(darkrun.join("reports"), b"x").unwrap();
        assert_eq!(
            s.darkrun_report(Parameters(ReportInput {
                message: "broken".into(), contact_email: None, name: None,
            })).unwrap().is_error,
            Some(true)
        );

        // backlog: a FILE where `.darkrun/backlog` belongs fails the read_dir.
        std::fs::write(darkrun.join("backlog"), b"x").unwrap();
        assert_eq!(
            s.darkrun_backlog(Parameters(BacklogInput { action: None, description: None, id: None }))
                .unwrap().is_error,
            Some(true)
        );

        // setup --apply: a read-only `.darkrun` fails the settings.yml write.
        std::fs::set_permissions(&darkrun, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(
            s.darkrun_setup(Parameters(SetupInput { apply: true })).unwrap().is_error,
            Some(true)
        );
        std::fs::set_permissions(&darkrun, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn run_list_surfaces_an_unreadable_state_root() {
        // A FILE where the `.darkrun` state root belongs makes list_runs fail.
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(".darkrun"), b"not a dir").unwrap();
        let s = DarkrunServer::new(dir.path());
        assert_eq!(
            s.darkrun_run_list(Parameters(RunListInput { include_archived: true })).unwrap().is_error,
            Some(true)
        );
    }

    #[test]
    fn drift_accept_re_witnesses_a_known_input() {
        use darkrun_core::domain::{Unit, UnitFrontmatter};
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "r", "software", None, Mode::Solo, "full").unwrap();
        // A unit that witnessed `frame/in.md` as one of its inputs.
        let mut fm = UnitFrontmatter { station: Some("frame".into()), ..Default::default() };
        fm.input_witnesses.insert("frame/in.md".into(), "oldhash".into());
        store.write_unit("r", &Unit { slug: "u".into(), frontmatter: fm, title: "u".into(), body: String::new() }).unwrap();
        // The artifact exists on disk so it re-witnesses to its current content.
        std::fs::create_dir_all(dir.path().join("frame")).unwrap();
        std::fs::write(dir.path().join("frame/in.md"), b"new content").unwrap();

        let out = s.darkrun_drift_witness(Parameters(DriftAcceptInput {
            slug: "r".into(), path: "frame/in.md".into(),
        })).unwrap();
        assert!(out.is_error != Some(true), "accepting a witnessed input succeeds");
        assert_eq!(out.structured_content.unwrap()["accepted"], "frame/in.md");
    }

    #[test]
    fn handler_edge_arms_success_and_error_paths() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "r", "software", None, Mode::Solo, "full").unwrap();

        // annotation_payload: a malformed work_item kind is rejected.
        assert_eq!(
            s.darkrun_annotation_payload(Parameters(AnnotationListInput {
                slug: "r".into(),
                work_item: WorkItemInput { kind: "bogus".into(), id: "x".into(), station: "frame".into() },
                open_only: true,
            })).unwrap().is_error,
            Some(true)
        );

        // drift_accept: a path with no recorded witness → a tool error.
        assert_eq!(
            s.darkrun_drift_witness(Parameters(DriftAcceptInput { slug: "r".into(), path: "nope.md".into() }))
                .unwrap().is_error,
            Some(true)
        );

        // zap with an unknown factory returns a structured error payload.
        let z = s.darkrun_zap(Parameters(ZapInput {
            task: "fix it".into(), factory: Some("ghost-factory".into()), station: None,
        })).unwrap();
        let zbody = z.structured_content.expect("zap structured");
        assert!(zbody.get("error").is_some() || zbody.get("factory").is_some());

        // backlog promote of an unknown id → "no backlog item".
        let b = s.darkrun_backlog(Parameters(BacklogInput {
            action: Some("promote".into()), description: None, id: Some("nope".into()),
        })).unwrap();
        assert!(b.structured_content.unwrap()["error"].as_str().unwrap_or("").contains("no backlog item"));

        // unit_reset on a ghost unit → a tool error.
        assert_eq!(
            s.darkrun_unit_reset(Parameters(UnitResetInput {
                slug: "r".into(), unit: "ghost-unit".into(), confirm: true,
            })).unwrap().is_error,
            Some(true)
        );

        // feedback_resolve closed+reply takes the close_with_reply branch.
        let fb = s.darkrun_feedback_create(Parameters(FeedbackCreateInput {
            slug: "r".into(), station: "frame".into(), body: "needs work".into(),
            severity: None, origin: None, invalidates: None,
        })).unwrap();
        let fb_id = fb.structured_content.unwrap()["id"].as_str().unwrap().to_string();
        let resolved = s.darkrun_feedback_resolve(Parameters(FeedbackResolveInput {
            slug: "r".into(), feedback_id: fb_id, status: "closed".into(), reply: Some("fixed".into()),
        })).unwrap();
        assert!(resolved.is_error != Some(true), "a closed+reply resolution succeeds");
    }

    #[test]
    fn read_handlers_surface_a_corrupt_state_dir_as_a_tool_error() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "r", "software", None, Mode::Solo, "full").unwrap();

        // A unit file with unparseable YAML frontmatter → read_units errors, so
        // the unit-list and unit-get handlers return a tool error rather than
        // panicking on the malformed state.
        let units = store.units_dir("r");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(units.join("broken.md"), "---\nstatus: \"unterminated\n---\nbody\n").unwrap();
        assert_eq!(
            s.darkrun_unit_list(Parameters(RunRef { slug: "r".into() })).unwrap().is_error,
            Some(true)
        );
        assert_eq!(
            s.darkrun_unit_get(Parameters(UnitRef { slug: "r".into(), unit: "broken".into() }))
                .unwrap()
                .is_error,
            Some(true)
        );

        // review_stamp reads units to stamp a role → the corrupt unit makes it
        // error rather than stamp over malformed state.
        assert_eq!(
            s.darkrun_review_stamp(Parameters(ReviewStampInput {
                slug: "r".into(), station: "frame".into(), role: "value".into(), kind: "review".into(),
            })).unwrap().is_error,
            Some(true)
        );

        // run_reset reads units to plan the wipe → the corrupt unit surfaces an error.
        assert_eq!(
            s.darkrun_run_reset(Parameters(RunResetInput {
                slug: "r".into(), station: Some("frame".into()), confirm: false,
            })).unwrap().is_error,
            Some(true)
        );

        // drift_accept reads units to find the witness → the corrupt unit errors.
        assert_eq!(
            s.darkrun_drift_witness(Parameters(DriftAcceptInput { slug: "r".into(), path: "x.md".into() }))
                .unwrap().is_error,
            Some(true)
        );

        // A run.md with unparseable frontmatter → read_run errors; run_show with
        // an explicit slug surfaces it.
        std::fs::write(store.run_dir("r").join("run.md"), "---\nfactory: \"oops\n---\n").unwrap();
        assert_eq!(
            s.darkrun_run_inspect(Parameters(RunShowRef { slug: Some("r".into()) })).unwrap().is_error,
            Some(true)
        );
    }

    #[test]
    fn run_show_reports_a_connected_desktop_when_a_session_is_live() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let store = s.store();
        run_start(&store, "r", "software", None, Mode::Solo, "full").unwrap();
        // Hold a live WS slot ON THIS RUN's session → its presence reads as
        // Live, so run_show reports the desktop as already connected rather
        // than trying to launch one. (Presence is per-run, F12: a slot on some
        // other session would not count for "r".)
        let _slot = s.sessions().try_acquire_ws_slot_for("r", 8).expect("ws slot");
        assert!(s.sessions().presence_for("r").is_present());
        let out = s.darkrun_run_inspect(Parameters(RunShowRef { slug: Some("r".into()) })).unwrap();
        assert!(out.is_error != Some(true));
        let body = out.structured_content.expect("structured");
        assert_eq!(body["showing"]["desktop"]["status"], "connected");
    }

    #[test]
    fn parse_author_defaults_to_human_and_maps_every_token() {
        use darkrun_api::common::AuthorType;
        assert!(matches!(parse_author(None).unwrap(), AuthorType::Human));
        assert!(matches!(parse_author(Some(" Human ")).unwrap(), AuthorType::Human));
        assert!(matches!(parse_author(Some("agent")).unwrap(), AuthorType::Agent));
        assert!(matches!(parse_author(Some("system")).unwrap(), AuthorType::System));
        assert!(parse_author(Some("robot")).is_err());
    }

    #[test]
    fn get_info_announces_addr_and_branches_capabilities() {
        let dir = tempdir().unwrap();
        // A prompt-bridging harness (non-Claude) with an announced HTTP address →
        // instructions carry the DARKRUN_PORT note and prompts are advertised.
        let bridged = DarkrunServer::new(dir.path())
            .with_announced_addr("127.0.0.1:58616".parse().unwrap())
            .with_harness(darkrun_harness::Harness::Cursor);
        let info = bridged.get_info();
        let instr = info.instructions.unwrap();
        assert!(instr.contains("DARKRUN_PORT=58616"));
        assert!(info.capabilities.prompts.is_some(), "prompts advertised for a bridged harness");

        // Claude Code with no announced address → no port note, no prompts cap.
        let claude = DarkrunServer::new(dir.path());
        let info2 = claude.get_info();
        assert!(!info2.instructions.unwrap().contains("DARKRUN_PORT"));
        assert!(info2.capabilities.prompts.is_none());
    }

    #[test]
    fn annotation_submit_rejects_each_malformed_field() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let base = || AnnotationSubmitInput {
            slug: "r".into(),
            author: Some("human".into()),
            work_item: WorkItemInput { kind: "output".into(), id: "x".into(), station: "build".into() },
            artifact: None,
            anchor: None,
            expression: None,
            comment: "c".into(),
            ask: serde_json::json!({"kind": "change", "severity": "should"}),
            suggestion: None,
        };
        let is_err = |r: CallToolResult| r.is_error == Some(true);

        // Each malformed field trips its own parse-error arm in turn.
        let mut bad_kind = base();
        bad_kind.work_item.kind = "nonsense".into();
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_kind)).unwrap()));

        let mut bad_author = base();
        bad_author.author = Some("wizard".into());
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_author)).unwrap()));

        let mut bad_artifact = base();
        bad_artifact.artifact = Some(serde_json::json!(5));
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_artifact)).unwrap()));

        let mut bad_anchor = base();
        bad_anchor.anchor = Some(serde_json::json!("not-an-anchor"));
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_anchor)).unwrap()));

        let mut bad_expr = base();
        bad_expr.expression = Some(serde_json::json!(true));
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_expr)).unwrap()));

        let mut bad_suggestion = base();
        bad_suggestion.suggestion = Some(serde_json::json!(1));
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_suggestion)).unwrap()));

        let mut bad_ask = base();
        bad_ask.ask = serde_json::json!("nope");
        assert!(is_err(s.darkrun_annotation_submit(Parameters(bad_ask)).unwrap()));

        // annotation_list rejects a malformed work_item too.
        assert!(is_err(s.darkrun_annotation_list(Parameters(AnnotationListInput {
            slug: "r".into(),
            work_item: WorkItemInput { kind: "bogus".into(), id: "x".into(), station: "build".into() },
            open_only: false,
        })).unwrap()));
    }

    #[test]
    fn unit_iterate_requires_a_note_on_reject() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        s.darkrun_run_new(Parameters(RunStartInput {
            slug: "r".into(), factory: "software".into(), title: None, mode: "solo".into(), size: "full".into(),
        })).unwrap();
        s.darkrun_unit_create(Parameters(UnitCreateInput {
            slug: "r".into(), unit: "u1".into(), station: "build".into(), title: None, depends_on: vec![],
            ..Default::default()
        })).unwrap();
        // A reject with no note is exactly the story-loss this guards against.
        let res = s.darkrun_unit_beat(Parameters(UnitIterateInput {
            slug: "r".into(), unit: "u1".into(), worker: "w".into(),
            result: "reject".into(), note: None, next_worker: None,
        })).unwrap();
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn resolve_run_slug_reads_the_current_darkrun_branch() {
        use std::process::Command;
        let dir = tempdir().unwrap();
        let g = |args: &[&str]| {
            assert!(Command::new("git").current_dir(dir.path()).args(args).status().unwrap().success(), "git {args:?}");
        };
        g(&["init", "-q"]);
        g(&["config", "user.email", "t@t.t"]);
        g(&["config", "user.name", "t"]);
        std::fs::write(dir.path().join("f.txt"), "x").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "c"]);
        // Stand on the run's `darkrun/<slug>/main` branch — being on it selects it.
        g(&["checkout", "-q", "-b", "darkrun/myrun/main"]);

        let s = DarkrunServer::new(dir.path());
        s.darkrun_run_new(Parameters(RunStartInput {
            slug: "myrun".into(), factory: "software".into(), title: None, mode: "solo".into(), size: "full".into(),
        })).unwrap();
        // No explicit slug, no active pointer → the current branch names the run.
        let store = s.store();
        assert_eq!(s.resolve_run_slug(&store, None).as_deref(), Some("myrun"));
    }

    #[test]
    fn slug_scoped_handlers_error_on_a_ghost_run_extended() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let wi = || WorkItemInput { kind: "output".into(), id: "x".into(), station: "build".into() };

        // Each of these resolves a run that doesn't exist → its Err arm.
        let _ = s.darkrun_unit_list(Parameters(RunRef { slug: "ghost".into() })).unwrap();
        let _ = s.darkrun_unit_beat(Parameters(UnitIterateInput {
            slug: "ghost".into(), unit: "u1".into(), worker: "make".into(),
            result: "advance".into(), note: None, next_worker: None,
        })).unwrap();
        let _ = s.darkrun_quality_gate_record(Parameters(GateRecordInput {
            slug: "ghost".into(), unit: "u1".into(), gate: "t".into(), status: "pass".into(), detail: None, nonce: None,
        })).unwrap();
        let _ = s.darkrun_review_stamp(Parameters(ReviewStampInput {
            slug: "ghost".into(), station: "frame".into(), role: "spec".into(), kind: "review".into(),
        })).unwrap();
        let _ = s.darkrun_annotation_submit(Parameters(AnnotationSubmitInput {
            slug: "ghost".into(), author: Some("human".into()), work_item: wi(),
            artifact: None, anchor: None, expression: None, comment: "c".into(),
            ask: serde_json::json!({"kind": "change", "severity": "should"}), suggestion: None,
        })).unwrap();
        let _ = s.darkrun_annotation_list(Parameters(AnnotationListInput {
            slug: "ghost".into(), work_item: wi(), open_only: false,
        })).unwrap();
        let _ = s.darkrun_annotation_payload(Parameters(AnnotationListInput {
            slug: "ghost".into(), work_item: wi(), open_only: false,
        })).unwrap();
        let _ = s.darkrun_reflection_record(Parameters(ReflectionRecordInput {
            slug: "ghost".into(), body: "x".into(), station: None,
        })).unwrap();
        let _ = s.darkrun_reflection_list(Parameters(ReflectionListInput { slug: "ghost".into() })).unwrap();
        let _ = s.darkrun_drift_witness(Parameters(DriftAcceptInput {
            slug: "ghost".into(), path: "frame/frame.md".into(),
        })).unwrap();
        let _ = s.darkrun_feedback_list(Parameters(FeedbackListInput {
            slug: "ghost".into(), include_settled: true,
        })).unwrap();
        let _ = s.darkrun_direction_result(Parameters(SessionResultInput {
            slug: "ghost".into(), session_id: "d-01".into(),
        })).unwrap();
    }

    #[test]
    fn debug_dispatcher_covers_every_op_and_missing_args() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        s.darkrun_run_new(Parameters(RunStartInput {
            slug: "r".into(), factory: "software".into(), title: None, mode: "solo".into(), size: "full".into(),
        })).unwrap();
        let dbg = |op: &str, station: Option<&str>, field: Option<&str>, value: Option<&str>, fid: Option<&str>| {
            s.darkrun_debug(Parameters(DebugInput {
                slug: "r".into(), op: op.into(),
                station: station.map(Into::into), field: field.map(Into::into),
                value: value.map(Into::into), feedback_id: fid.map(Into::into),
                reason: Some("recovery".into()), confirm: true,
            })).unwrap()
        };
        // preview_cursor reads the cursor (ok path).
        assert_ne!(dbg("preview_cursor", None, None, None, None).is_error, Some(true));
        // Each mutating op with its required arg MISSING → a clear error.
        assert_eq!(dbg("force_station_complete", None, None, None, None).is_error, Some(true));
        assert_eq!(dbg("set_run_field", None, None, None, None).is_error, Some(true));
        assert_eq!(dbg("mutate_feedback", None, None, None, None).is_error, Some(true));
        // reset_drift runs; an unknown op errors.
        let _ = dbg("reset_drift", None, None, None, None);
        assert_eq!(dbg("nonsense_op", None, None, None, None).is_error, Some(true));
        // set_run_field with field+value mutates (or errors cleanly on a bad field).
        let _ = dbg("set_run_field", None, Some("title"), Some("New"), None);
        // The mutating ops with their required args PRESENT actually run the
        // recovery call (not just the missing-arg guard).
        let _ = dbg("force_station_complete", Some("frame"), None, None, None);
        let _ = dbg("mutate_feedback", None, None, Some("closed"), Some("fb-1"));
    }

    #[test]
    fn backlog_dispatcher_covers_add_promote_and_list() {
        let dir = tempdir().unwrap();
        let s = DarkrunServer::new(dir.path());
        let bl = |action: Option<&str>, desc: Option<&str>, id: Option<&str>| {
            s.darkrun_backlog(Parameters(BacklogInput {
                action: action.map(Into::into), description: desc.map(Into::into), id: id.map(Into::into),
            })).unwrap()
        };
        // add with a description, then list shows it.
        assert_ne!(bl(Some("add"), Some("wire the importer"), None).is_error, Some(true));
        assert_ne!(bl(None, None, None).is_error, Some(true)); // default list
        // add without a description, and promote without/with an unknown id → errors / no-op.
        assert_eq!(bl(Some("add"), None, None).is_error, Some(true));
        assert_eq!(bl(Some("promote"), None, None).is_error, Some(true));
        let _ = bl(Some("promote"), None, Some("bl-999")); // unknown id → error json (ok status)

        // Promote a REAL backlog item → the success arm.
        let added = bl(Some("add"), Some("ship the thing"), None);
        let id = added.structured_content.unwrap()["added"]["id"].as_str().unwrap().to_string();
        let promoted = bl(Some("promote"), None, Some(&id));
        assert!(
            promoted.structured_content.unwrap().get("promoted").is_some(),
            "promoting a real item takes the success arm"
        );
    }

    #[test]
    fn ok_json_surfaces_a_serialization_failure() {
        use std::collections::HashMap;
        // A map with non-string keys cannot serialize to a JSON object — the
        // error arm returns a tool error rather than panicking.
        let mut m: HashMap<(i32, i32), i32> = HashMap::new();
        m.insert((1, 2), 3);
        let res = ok_json(&m).unwrap();
        assert_eq!(res.is_error, Some(true));
    }
}
