//! Driving a reviewer CLI as a child process.
//!
//! Shared here: locating the executable, running it with a timeout without
//! deadlocking on pipes, and the trait the two adapters implement.

pub mod claude;
pub mod codex;

#[cfg(test)]
mod argv_tests;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to keep draining the output pipes after the child is gone. A descendant that
/// inherited a pipe handle can hold it open past its parent's exit, so output collection
/// is bounded rather than an unbounded join.
pub const DRAIN_GRACE: Duration = Duration::from_secs(10);

/// Ceiling on what we keep from one output pipe.
///
/// Collection was bounded in time but not in size: a reviewer emitting output
/// continuously was held in memory until it stopped or the deadline passed. Deliberately
/// far above anything observed -- real transcripts are kilobytes, and Codex's event stream
/// is the largest of them by a wide margin -- so reaching this means something has gone
/// wrong, and the point is that it fails legibly rather than eating the machine.
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// Total raw stdout bytes the *armed* Claude reader will read before declaring the stream
/// truncated. Larger than `MAX_OUTPUT_BYTES` because `--output-format stream-json` carries the
/// review text more than once (assistant events plus the terminal `result`), so a review whose
/// content fits the buffered path produces a stream several times its size. Practical sizing,
/// not a proven ceiling -- its job is to stop a runaway stream, not to decide ordinary
/// truncation. See `docs/usage-remaining-gate.md`.
pub const MAX_ARMED_STREAM_BYTES: usize = 4 * MAX_OUTPUT_BYTES;

/// Companion line/event cap for the armed reader: a stream may stay under the byte cap while
/// emitting a pathological number of tiny events. Bounds work independently of byte size.
pub const MAX_ARMED_STREAM_LINES: usize = 500_000;

/// The stdout bounds [`run_observed`] enforces for one reviewer. The default keeps the historic
/// behaviour — retain up to `max_bytes`, but keep draining past it so the child never blocks on a
/// full pipe (`terminate_at_cap: false`). The **armed** Claude path sets `terminate_at_cap: true`
/// so a runaway stream is *killed* at the byte or line bound rather than held until the timeout
/// (round-1-impl finding f2). See `docs/usage-remaining-gate.md`.
#[derive(Clone, Copy, Debug)]
pub struct StdoutLimits {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub terminate_at_cap: bool,
}

/// Which armed stdout bound a stream overran, so the failure can name it accurately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamCapKind {
    Bytes,
    Lines,
}

impl StdoutLimits {
    /// The historic default: cap retention at `MAX_OUTPUT_BYTES`, no line cap, keep draining past
    /// the cap (do not kill the child). This preserves e.g. Codex finishing its final-message file
    /// even when its stdout event stream exceeds the cap.
    pub fn default_retain() -> Self {
        Self {
            max_bytes: MAX_OUTPUT_BYTES,
            max_lines: usize::MAX,
            terminate_at_cap: false,
        }
    }
}

/// Arming for the policy fail-fast in [`run_observed`] (issue #68). `Some` only for a Codex run
/// with the feature enabled; `None` (every other run — Claude, status/liveness probes) means the
/// loop never terminates a child on this path, exactly as before. When armed, a turn is killed once
/// it has accumulated `max_denials` `blocked by policy` refusals on stderr AND its raw stdout has
/// then stayed silent for `idle` — with cancellation, timeout, and the output cap all outranking it
/// (rechecked at the instant of the decision), so a genuinely stuck turn fails fast while a working
/// one that is merely reasoning silently is never cut.
#[derive(Clone, Copy, Debug)]
pub struct PolicyStall {
    pub max_denials: usize,
    pub idle: Duration,
}

impl PolicyStall {
    /// Arm the policy fail-fast for a run, or `None` to leave it off. Codex-only: the Claude
    /// reviewer has no non-interactive command router, so `blocked by policy` never appears and the
    /// guard would be dead weight. `--max-policy-denials 0` disables it for Codex too.
    pub fn for_run(cfg: &Config, spec: &ReviewerSpec) -> Option<Self> {
        if spec.reviewer != ReviewerKind::Codex || cfg.max_policy_denials == 0 {
            return None;
        }
        Some(Self {
            max_denials: cfg.max_policy_denials,
            idle: cfg.max_policy_idle,
        })
    }
}

use crate::config::{Config, ReviewerKind, ReviewerSpec, UsageMinimum};
use crate::errors::{self, Failure};

/// A reviewer's usage-remaining headroom, observed from the CLI's own machine output (Codex's
/// rollout `token_count.rate_limits`, Claude's `rate_limit_event`) -- never the model's prose.
///
/// Three-state with an explicit `Unknown`: an absent, unparseable, unrecognised, stale, or
/// identity-mismatched signal is `Unknown`, and `Unknown` never gates (fail-open). See
/// `docs/usage-remaining-gate.md`.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Headroom {
    /// No usable signal -- fail-open, always clears any minimum.
    Unknown,
    /// Codex: remaining percentage of the *limiting* (lowest-remaining) window, with that
    /// window's own reset time.
    Fraction {
        remaining_pct: f64,
        resets_at: Option<u64>,
    },
    /// Claude: a categorical level, with the window's reset time.
    Level {
        level: HeadroomLevel,
        resets_at: Option<u64>,
    },
}

/// Claude's categorical usage status, normalized. Rank is explicit (`Exhausted < Warning <
/// Ample`) rather than derived from declaration order, so a comparison cannot silently invert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HeadroomLevel {
    Exhausted,
    Warning,
    Ample,
}

impl HeadroomLevel {
    /// Higher rank = more headroom. Load-bearing for `clears`; do not replace with a derived
    /// `Ord`, whose declaration-order default would rank `Ample` lowest and invert the decision.
    pub fn rank(self) -> u8 {
        match self {
            HeadroomLevel::Exhausted => 0,
            HeadroomLevel::Warning => 1,
            HeadroomLevel::Ample => 2,
        }
    }

    /// Map Claude's `status` string to a level; an unrecognised value yields `None` (the caller
    /// treats it as `Headroom::Unknown`, so an unlisted future value cannot mis-gate).
    pub fn from_status(status: &str) -> Option<Self> {
        match status {
            "allowed" => Some(HeadroomLevel::Ample),
            "allowed_warning" => Some(HeadroomLevel::Warning),
            "rejected" => Some(HeadroomLevel::Exhausted),
            _ => None,
        }
    }
}

impl Headroom {
    /// The reset time this observation is tied to, if any (the limiting window for a Codex
    /// `Fraction`). `None` for `Unknown` and for a signal that carried no reset.
    pub fn resets_at(&self) -> Option<u64> {
        match self {
            Headroom::Unknown => None,
            Headroom::Fraction { resets_at, .. } | Headroom::Level { resets_at, .. } => *resets_at,
        }
    }

    /// Does this observation clear the configured minimum? `Unknown` always clears (fail-open).
    /// Each shape is only ever compared against its own-shaped minimum -- the config grammar
    /// guarantees a Codex entry carries `Remaining(_)` and a Claude entry `Status(_)`; a
    /// mismatched pairing (which the grammar forbids) also clears, never gating on a signal it
    /// cannot interpret. See `docs/usage-remaining-gate.md`.
    pub fn clears(&self, min: &UsageMinimum) -> bool {
        match (self, min) {
            (Headroom::Unknown, _) | (_, UsageMinimum::None) => true,
            (Headroom::Fraction { remaining_pct, .. }, UsageMinimum::Remaining(pct)) => {
                *remaining_pct >= f64::from(*pct)
            }
            (Headroom::Level { level, .. }, UsageMinimum::Status(min_level)) => {
                level.rank() >= min_level.rank()
            }
            // Shape/minimum mismatch (forbidden by the grammar): fail-open.
            _ => true,
        }
    }
}

/// What the reviewer produced.
#[derive(Debug)]
pub struct Parsed {
    pub text: String,
    /// The CLI's own session id, needed to resume this review later.
    pub session_id: Option<String>,
    /// Tool calls the reviewer was not permitted to make.
    pub denials: Vec<String>,
    /// Total number of tool calls the CLI reported as denied. `denials` is a bounded list
    /// of examples for the caller, so this count must not be inferred from its length.
    pub denial_count: usize,
    /// Whether `denial_count` is a lower bound rather than the exact total. Set when the
    /// count was recovered from output that hit the collection cap, so later refusals were
    /// discarded: presenting the retained count as exact would understate it silently. The
    /// flag travels with `denial_count` so the render can say "at least N".
    pub denial_count_is_floor: bool,
    /// Problems that did not invalidate the review but that the caller must know about.
    pub warnings: Vec<String>,
    /// What the CLI reported about the tokens this turn consumed. Both CLIs report it and
    /// we used to discard it, which left the cost of a review invisible to the tool that
    /// caused it. Defaulted rather than optional: a CLI that stops reporting usage should
    /// degrade to unreported usage in the log -- every `Usage` field stays `None` and
    /// serialises as absent, never as an asserted zero -- not to a failed review.
    pub usage: crate::metrics::Usage,
    /// Whether `usage` counts the whole reviewer conversation rather than this turn.
    ///
    /// The two CLIs differ and the difference is invisible in the numbers, which is how
    /// a thread total came to be recorded as a turn's cost: Claude reports per turn,
    /// Codex reports the thread's running total on every `turn.completed`. Stated by the
    /// adapter rather than inferred by the caller, because inferring it is exactly what
    /// went wrong -- a cumulative figure looks like a plausible per-turn one right up
    /// until you compare two turns.
    pub usage_is_cumulative: bool,
    /// Claude only: the `uuid` of this run's last stream-json `assistant` event, the point a later
    /// rewind resumes at (issue #209). `None` for Codex and for buffered Claude output.
    pub rewind_point: Option<String>,
}

/// Normalize a CLI-reported session id at the adapter boundary: trim surrounding whitespace and
/// treat an empty (or all-whitespace) value as *absent*, never as a usable id.
///
/// A session id is the key a later turn resumes by. An empty or whitespace id is not a real handle,
/// but the record path would otherwise persist it and advertise the turn resumable, so the next
/// resume would try to continue an id no reviewer holds. Collapsing it to `None` here makes such a
/// turn fall through to the not-durable path (the caller rebaselines fresh) instead. Both adapters
/// funnel their reported id through this, so neither can leak a blank id into a `Parsed`.
pub fn normalize_session_id(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub struct Invocation {
    pub command: Command,
    /// A file the CLI writes its final message to, when it supports that.
    pub last_message_file: Option<PathBuf>,
}

/// Per-turn capability owned by the parent and injected into an isolated reviewer.
///
/// Codex receives the evidence server through `-c mcp_servers.*` overrides and reaches the
/// repository through it alone (its captured change is delivered via `repository_change`, not the
/// prompt). An in-scope shell-less Claude (see `claude_neutral_target`) receives the same server
/// through a generated `--mcp-config` file (`mcp_config_file`) *in addition to* its in-prompt
/// capture, and runs from `sterile_dir` as its verified-empty working directory. A shell-enabled or
/// otherwise non-qualifying Claude is not given evidence at all.
pub struct EvidenceInvocation<'a> {
    pub executable: &'a Path,
    pub bundle_file: &'a Path,
    pub nonce: &'a str,
    /// The verified-empty working directory the reviewer runs from. Set for isolated Codex and for
    /// an in-scope Claude (where it becomes Claude's `current_dir`, replacing the neutral dir).
    pub sterile_dir: Option<&'a Path>,
    /// The generated Claude `--mcp-config` JSON file. `Some` only for an in-scope Claude; Codex
    /// injects the server through its own config overrides and leaves this `None`. For Claude it
    /// lists every server in [`Self::servers`].
    pub mcp_config_file: Option<&'a Path>,
    /// One more evidence server per companion repository the review declared (issue #167), each an
    /// unchanged single-root server with its own bundle and nonce. Empty unless declared.
    pub companions: Vec<CompanionServer<'a>>,
}

/// A companion repository's evidence server: the MCP server name the reviewer sees its tools under,
/// and the bundle and nonce it is spawned with.
pub struct CompanionServer<'a> {
    pub server_name: String,
    pub bundle_file: &'a Path,
    pub nonce: String,
}

impl EvidenceInvocation<'_> {
    /// Every evidence server this turn attaches, as `(server name, bundle file, nonce)`: the
    /// working root's first, then each declared companion's.
    pub fn servers(&self) -> Vec<(&str, &Path, &str)> {
        let mut out = vec![(crate::evidence::SERVER_NAME, self.bundle_file, self.nonce)];
        out.extend(
            self.companions
                .iter()
                .map(|c| (c.server_name.as_str(), c.bundle_file, c.nonce.as_str())),
        );
        out
    }
}

/// Guard for a verified empty Codex working directory outside the reviewed repository.
/// The directory is removed after the turn and recreated at the same stable path on resume.
pub struct SterileDir {
    path: PathBuf,
}

impl SterileDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SterileDir {
    fn drop(&mut self) {
        // `remove_dir` can be refused with a transient sharing violation when an external process --
        // an antivirus real-time scan or the search indexer, most likely under heavy filesystem load
        // -- momentarily holds a handle to the just-emptied directory without `FILE_SHARE_DELETE`.
        // The delete is *refused*, not scheduled, so a single attempt leaves the directory fully
        // present until that handle closes and someone retries. This is the confirmed mechanism
        // behind issue #72's flaky test: the directory lingered and the next assertion still saw it.
        //
        // Retry on a short bounded budget so a passing external scan does not leak a sterile
        // directory. A directory that is *genuinely* stuck -- a permanent handle, an ACL that denies
        // deletion -- still surfaces the warning once the budget is spent, so a real cleanup failure
        // is not hidden; only a transient refusal is absorbed. The common, uncontended case succeeds
        // on the first attempt and never sleeps.
        const RETRY_BUDGET: Duration = Duration::from_secs(1);
        const RETRY_INTERVAL: Duration = Duration::from_millis(20);
        let deadline = Instant::now() + RETRY_BUDGET;
        loop {
            match std::fs::remove_dir(&self.path) {
                Ok(()) => return,
                // Already gone -- a concurrent reaper, or a delete that has completed. Nothing to do.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => {
                    if Instant::now() >= deadline {
                        eprintln!(
                            "cross-review: warning: could not remove sterile Codex directory {} \
                             after retrying for {}s: {e}",
                            self.path.display(),
                            RETRY_BUDGET.as_secs()
                        );
                        return;
                    }
                    std::thread::sleep(RETRY_INTERVAL);
                }
            }
        }
    }
}

/// A directory to run non-review CLI invocations from, so they cannot pick up the
/// reviewed project's configuration.
///
/// The state directory is normally ours and well outside the project, but not always: it
/// is user-settable via `--state-dir`, and its own fallback puts it under the project when
/// no profile base resolves. A state directory inside the project would make this "neutral"
/// directory anything but, so that case is rejected in favour of the temp directory.
///
/// Judged on the state directory's physical location (issue #148): `--state-dir` is kept as
/// spelled, so a path written outside the project but junctioned into it would pass a lexical
/// check while sitting physically inside. One that cannot be resolved reads as inside.
pub fn neutral_dir(cfg: &Config) -> PathBuf {
    if cfg.state_dir.is_dir() && crate::worktree::state_dir_is_outside(&cfg.state_dir, &cfg.cwd) {
        cfg.state_dir.clone()
    } else {
        std::env::temp_dir()
    }
}

/// The user's home directory, for locating a CLI's local account/session files. Honours the
/// platform's usual variables (`USERPROFILE` on Windows, then `HOME`). `None` if neither is set.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Environment variables carried through to a *controlled* reviewer child, by name.
///
/// A non-ambient child starts from a cleared environment ([`apply_controlled_env`]) and receives
/// only these, each from the parent's current value, plus its config-home variable. Everything else —
/// every provider-auth variable (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`,
/// `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, …) included — is simply absent, so an
/// unknown inherited variable cannot override the profile's OAuth credentials. This list is the
/// contract; the pre-spawn identity assertion (a later phase) is the backstop that catches anything it
/// still misses. See `docs/reviewer-account-profiles-impl.md`.
pub const CONTROLLED_ENV_ALLOWLIST: &[&str] = &[
    "SystemRoot",
    "windir",
    "SystemDrive",
    "ComSpec",
    "PATH",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

/// Give `cmd` a controlled environment: clear the inherited environment, carry only
/// [`CONTROLLED_ENV_ALLOWLIST`] (each from the parent's current value), then set `home_var` to
/// `home`. Used for a non-ambient reviewer child. Ambient children are never passed here — they
/// inherit the environment unchanged, exactly as before this feature existed.
pub fn apply_controlled_env(cmd: &mut Command, home_var: &str, home: &Path) {
    cmd.env_clear();
    for key in CONTROLLED_ENV_ALLOWLIST {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env(home_var, home.as_os_str());
}

/// Which interactive shape a reviewer's vendor login takes (#15 part 3b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // consumed by the setup provisioning flow (#15 part 3b).
pub enum LoginMode {
    /// The login opens a browser that redirects to a localhost callback the CLI hosts; it completes on
    /// its own with stdin closed and output discarded (Codex).
    BrowserCallback,
    /// The login shows a code the human must paste back into the CLI's stdin (Claude); needs the
    /// interactive code-entry page + [`run_login_code_paste`].
    CodePaste,
}

/// The outcome of a vendor login run — deliberately **carries no captured text** (redaction, f-r2.7):
/// the child's stdout/stderr may echo OAuth tokens or the authorize URL, so they are discarded, never
/// returned or logged. Only these control-flow signals are exposed, so a caller cannot accidentally
/// surface a secret in a `Failure` or diagnostic.
#[derive(Debug, Clone, Copy, Default)]
#[allow(dead_code)] // production caller lands with the setup provisioning flow (#15 part 3b).
pub struct LoginOutcome {
    pub success: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub exit: Option<i32>,
    /// The login job could not be proven quiesced (terminate failed or a member outlived the bounded
    /// wait). A member may still be writing the staging dir, so the caller must **not** delete it now —
    /// leave it for recovery, whose armed journal owns it (f8/f1-impl-round-3).
    pub uncontained: bool,
}

/// How long to wait for in-job login helpers to exit after the login process itself does, before the
/// caller verifies credentials / renames staging (f14). Generous: normal logins quiesce at once.
const LOGIN_QUIESCE_BOUND: Duration = Duration::from_secs(10);

/// After a code-paste login succeeds, how long to keep the code page's server alive so a browser that
/// is polling `/status` can pick up the `done` signal and swap to "sign-in complete" (#97). Returns
/// early the moment the page has been told; this is only the ceiling for when no page is polling.
const CODE_PAGE_DISMISS_GRACE: Duration = Duration::from_secs(3);

/// Run a vendor login `command` to completion under strict containment and redaction (#15 part 3b).
///
/// - **Redaction:** stdin/stdout/stderr are all `null`, so nothing the child prints is captured; the
///   result type has no text field.
/// - **Isolation:** the child runs from `scratch_cwd`, an owned empty directory (never a repo-settable
///   state dir), with the controlled environment already applied by the adapter's `login_command`.
/// - **Containment (f10/f14/f-b1):** the child is created suspended and assigned to a
///   `KILL_ON_JOB_CLOSE`, no-breakaway job *before* it runs (creation-time association), then resumed.
///   On timeout or cancel the job is terminated and drained; on natural exit the runner waits for the
///   job to quiesce (no in-job helper still writing the staging dir) before returning. If the job
///   cannot be created/assigned, or does not quiesce, login **fails closed** (`success == false`). The
///   browser the vendor opens is out-of-job and so never gated on or killed. Dropping the job at the
///   end reaps any straggler — including if *this* process later crashes (f-b1).
#[allow(dead_code)] // production caller lands with the setup provisioning flow (#15 part 3b).
pub fn run_login(
    mut command: Command,
    scratch_cwd: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> LoginOutcome {
    command
        .current_dir(scratch_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let fail = LoginOutcome {
        success: false,
        timed_out: false,
        cancelled: false,
        exit: None,
        uncontained: false,
    };

    // Fail closed if we cannot obtain a containment job at all.
    let Some(job) = crate::winjob::JobObject::new() else {
        return fail;
    };
    let mut child = match job.spawn_in_job(&mut command) {
        Ok(c) => c,
        Err(_) => return fail,
    };

    let deadline = Instant::now() + timeout;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {}
            Err(_) => {
                let contained = terminate_and_settle(&job, &mut child);
                return LoginOutcome {
                    uncontained: !contained,
                    ..fail
                };
            }
        }
        if cancel.load(Ordering::SeqCst) {
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                cancelled: true,
                uncontained: !contained,
                ..fail
            };
        }
        if Instant::now() >= deadline {
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                timed_out: true,
                uncontained: !contained,
                ..fail
            };
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    // Natural exit: wait for in-job helpers to quiesce before the caller verifies/renames staging. A
    // lingering in-job writer that does not clear in time is reaped **and we then wait for the reaping
    // to settle** before returning; if it still cannot be proven quiesced the outcome is marked
    // **uncontained**, so the caller leaves staging for recovery rather than deleting it under a
    // possibly-still-writing member (f8/f1-impl-round-3).
    if !wait_quiescent(&job) {
        let contained = terminate_and_settle(&job, &mut child);
        return LoginOutcome {
            exit: exit_code,
            uncontained: !contained,
            ..fail
        };
    }
    LoginOutcome {
        success: exit_code == Some(0),
        timed_out: false,
        cancelled: false,
        exit: exit_code,
        uncontained: false,
    }
}

/// Abort a login job: terminate it, wait (bounded) for the direct child, then wait for the whole job
/// to go quiet, so the caller never cleans up staging while a member is still writing (f8). The child
/// wait is bounded rather than an unbounded `child.wait()` so a wedged process cannot hang the runner.
///
/// Returns **contained** only if `TerminateJobObject` was accepted **and** the job reached zero active
/// processes — a failed terminate (even if quiescence then coincidentally reads zero) is *not*
/// containment. The caller leaves staging for recovery whenever this is false.
#[allow(dead_code)] // reached via run_login, whose caller lands with the setup provisioning flow.
fn terminate_and_settle(job: &crate::winjob::JobObject, child: &mut Child) -> bool {
    let terminated = job.terminate();
    let deadline = Instant::now() + LOGIN_QUIESCE_BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    terminated && wait_quiescent(job)
}

/// Wait (bounded) for the job's live process count to reach zero. `true` if it quiesced; `false` on
/// timeout or an unqueryable job (treated as uncontained by the caller).
#[allow(dead_code)] // reached via run_login, whose caller lands with the setup provisioning flow.
fn wait_quiescent(job: &crate::winjob::JobObject) -> bool {
    let deadline = Instant::now() + LOGIN_QUIESCE_BOUND;
    loop {
        match job.active_processes() {
            Ok(0) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run a vendor login that uses a **code-paste** flow (Claude's `auth login`): the browser shows an
/// authorization code the human must paste back into the login's **stdin**, rather than redirecting to
/// a localhost callback (#15 part 3b). Same containment/redaction posture as [`run_login`], plus the
/// interactive plumbing:
///
/// - The child runs in the login job (creation-time association) with stdin/stdout/stderr **piped**.
/// - Background scanners drain stdout+stderr (so the child never blocks on a full pipe) and extract the
///   vendor's **authorization URL** — the *only* thing taken from that output; the raw stream is never
///   logged or returned (it carries the URL's `state`/PKCE, redaction f-r2.7).
/// - A loopback [`crate::codeentry::CodeEntryServer`] shows the human that URL and a field to paste the
///   code; the submitted code is written to the child's stdin and never logged.
/// - Cancellation, an overall timeout, quiescence, and `uncontained` are handled exactly as in
///   [`run_login`]; on any abort the job is terminated-and-settled and staging is left for recovery.
#[allow(dead_code)] // production caller lands with the setup provisioning flow (#15 part 3b).
pub fn run_login_code_paste(
    mut command: Command,
    scratch_cwd: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> LoginOutcome {
    command
        .current_dir(scratch_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let fail = LoginOutcome::default();

    let Some(job) = crate::winjob::JobObject::new() else {
        return fail;
    };
    let mut child = match job.spawn_in_job(&mut command) {
        Ok(c) => c,
        Err(_) => return fail,
    };
    let url: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut scanners = Vec::new();
    if let Some(o) = child.stdout.take() {
        scanners.push(spawn_url_scanner(o, Arc::clone(&url)));
    }
    if let Some(e) = child.stderr.take() {
        scanners.push(spawn_url_scanner(e, Arc::clone(&url)));
    }
    let mut stdin = child.stdin.take();
    let deadline = Instant::now() + timeout;

    // Phase 1: wait for the authorization URL to appear — or for the child to finish on its own. The
    // Claude login is **hybrid**: a browser-callback account completes without ever needing a pasted
    // code, so the child can exit here before (or instead of) any code page. Treat that exactly like a
    // phase-2 completion — exit 0 after proven quiescence is a SUCCESS, not a failure (the
    // callback-success contract; this same bug once lived in phase 2, f1). Only enter the code-entry
    // phase when a URL actually arrives.
    let auth_url = loop {
        // The child finished on its own: a browser-callback login (success on exit 0), or a failure.
        // Either way no code page is needed, and a URL still buffered in a scanner does not matter —
        // the login is already over. Prove containment the same bounded way phase 2 does.
        match child.try_wait() {
            Ok(Some(status)) => {
                let exit_code = status.code();
                let contained = wait_quiescent(&job) || terminate_and_settle(&job, &mut child);
                drop(scanners);
                return LoginOutcome {
                    success: contained && exit_code == Some(0),
                    exit: exit_code,
                    uncontained: !contained,
                    ..fail
                };
            }
            Err(_) => {
                let contained = terminate_and_settle(&job, &mut child);
                return LoginOutcome {
                    uncontained: !contained,
                    ..fail
                };
            }
            Ok(None) => {}
        }
        if let Some(u) = url.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            break u;
        }
        if cancel.load(Ordering::SeqCst) {
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                cancelled: true,
                uncontained: !contained,
                ..fail
            };
        }
        if Instant::now() >= deadline {
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                timed_out: true,
                uncontained: !contained,
                ..fail
            };
        }
        std::thread::sleep(Duration::from_millis(150));
    };

    // Phase 2: show the URL + a code field on a loopback page and wait for the human's code.
    let remaining = deadline.saturating_duration_since(Instant::now());
    let server = match crate::codeentry::CodeEntryServer::start(
        "Finish signing in your reviewer profile",
        &auth_url,
        remaining,
    ) {
        Ok(s) => s,
        Err(_) => {
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                uncontained: !contained,
                ..fail
            };
        }
    };
    let _ = crate::approval::open_in_browser(server.url());
    eprintln!(
        "cross-review: if the sign-in shows a code to paste, paste it on this local page; if it \
         completed in the browser you can ignore this page:\n  {}",
        server.url()
    );

    // Wait for the login to finish. The Claude login is **hybrid**: some accounts complete on their
    // own via a browser callback (no code, like Codex), others show a code the human must paste. So we
    // watch the child **and** the code page at once — whichever finishes first:
    //   - the child exits  -> the login is done (a callback login, or after a pasted code); check the
    //     exit code (a code-less callback exiting 0 is a SUCCESS, not a failure — the earlier bug);
    //   - a code is submitted -> feed it to stdin once (detached, so a non-reading child cannot block
    //     us; the deadline reaps a wedged child, which closes the pipe).
    // The code page timing out or being cancelled does NOT abort — a callback login may still be
    // completing — only the overall deadline or a tool-call cancellation does (f2 preserved: the write
    // is detached and never logs the code).
    let mut code_fed = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {}
            Err(_) => {
                server.cancel();
                let contained = terminate_and_settle(&job, &mut child);
                return LoginOutcome {
                    uncontained: !contained,
                    ..fail
                };
            }
        }
        if !code_fed {
            if let Some(crate::codeentry::CodeOutcome::Submitted(c)) = server.poll() {
                if let Some(mut si) = stdin.take() {
                    let code_line = format!("{c}\n");
                    std::thread::spawn(move || {
                        let _ = si.write_all(code_line.as_bytes());
                        let _ = si.flush();
                    });
                }
                code_fed = true;
            }
        }
        if cancel.load(Ordering::SeqCst) {
            server.cancel();
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                cancelled: true,
                uncontained: !contained,
                ..fail
            };
        }
        if Instant::now() >= deadline {
            server.cancel();
            let contained = terminate_and_settle(&job, &mut child);
            return LoginOutcome {
                timed_out: true,
                uncontained: !contained,
                ..fail
            };
        }
        std::thread::sleep(Duration::from_millis(150));
    };
    // The child exited. If it succeeded on a browser callback (no code was pasted), tell the code page
    // so its lingering "paste a code" form auto-dismisses to "sign-in complete" (#97), and give the
    // polling page a brief, bounded window to observe that before the server stops. If no page is
    // polling (headless, or the tab was closed) this simply waits out the short grace.
    //
    // Only the code-less callback path needs this, and `complete()` decides that atomically: it returns
    // false when an outcome is already recorded, which is exactly when a code was pasted (or the wait
    // was cancelled/timed out) — that submission already stopped the accept loop, so no `/status`
    // listener survives to deliver `done` and waiting would burn the whole grace for nothing (f1/f3).
    // Gating on its return rather than on `code_fed` also covers the race where the child exits right
    // after a submit, before the loop polled it.
    if exit_code == Some(0) && server.complete() {
        server.wait_page_dismissed(CODE_PAGE_DISMISS_GRACE);
    }
    drop(server);

    // The child has exited. Prove containment with the **bounded** quiescence/terminate path, then
    // return. The scanner threads are **not** joined unboundedly (f1): a descendant that inherited a
    // pipe could hold it open forever, so joining could wedge the runner (and setup). They exit on
    // their own once the pipes close — which job termination guarantees — so we detach them.
    let contained = wait_quiescent(&job) || terminate_and_settle(&job, &mut child);
    drop(scanners);
    LoginOutcome {
        success: contained && exit_code == Some(0),
        exit: exit_code,
        uncontained: !contained,
        ..fail
    }
}

/// Drain `reader` (a child stdout/stderr pipe) so the child never blocks on a full pipe, scanning for
/// the first `https://…` authorization URL and storing it in `url`. The buffered output is bounded and
/// **never logged or returned** — only the extracted URL is surfaced.
#[allow(dead_code)] // reached via run_login_code_paste, whose caller lands with the setup flow.
fn spawn_url_scanner<R: Read + Send + 'static>(
    mut reader: R,
    url: Arc<Mutex<Option<String>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // A **byte** accumulator, so bounding it trims at a byte offset (a `String::split_off` at an
        // arbitrary byte would panic on non-ASCII output and stop the drain, f3).
        let mut acc: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    acc.extend_from_slice(&chunk[..n]);
                    {
                        let mut slot = url.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            if let Some(found) = extract_https_url(&String::from_utf8_lossy(&acc)) {
                                *slot = Some(found);
                            }
                        }
                    }
                    // Keep the buffer bounded: retain a tail large enough to hold a split URL.
                    if acc.len() > 64 * 1024 {
                        acc.drain(..acc.len() - 8192);
                    }
                }
            }
        }
    })
}

/// Extract the first `https://…` URL from `text`, ending at whitespace/control. `None` until a
/// plausibly-complete one is present.
fn extract_https_url(text: &str) -> Option<String> {
    let start = text.find("https://")?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c.is_control() || c == '"' || c == '<')
        .unwrap_or(rest.len());
    // Only accept a URL that has clearly ended (a delimiter followed), so we do not grab a prefix that
    // is still being written; and require a minimum length.
    if end < rest.len() && end > "https://a.b/".len() {
        Some(rest[..end].to_string())
    } else {
        None
    }
}

/// The config home an adapter should *read* an account from for `spec`, or `None` when it must read
/// none. The single account-read seam, threaded through [`Config::resolve_authorized_home`]:
///
/// - `Ok(Some(home))` — an authorized profile: read that home.
/// - `Ok(None)` — ambient: read the adapter's own ambient home via `ambient()`, today's behaviour.
/// - `Err(_)` — a non-ambient profile that is unauthorized or unresolvable: `None`. Accounting reads
///   (`account_fingerprint`, headroom observation) then fail open (`Unknown`); the *review* path
///   never reaches an accounting read for such a spec, because `resolve_authorized_home` already
///   refused the entry upstream.
pub fn home_for_reads(
    cfg: &Config,
    spec: &ReviewerSpec,
    ambient: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match cfg.resolve_authorized_home(spec) {
        Ok(Some(home)) => Some(home),
        Ok(None) => ambient(),
        Err(_) => None,
    }
}

/// Whether a profile home's authentication is the subscription OAuth — the only method a profile may
/// use — or something else (an API key, an unrecognised method) that must be refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    /// Codex ChatGPT (`auth_mode == "chatgpt"`) / Claude claude.ai first-party subscription.
    Subscription,
    /// An API key or an unrecognised method: never valid for a profile.
    Other,
}

/// The account and auth method a profile home resolves to, established **pre-spawn** from local
/// surfaces (the auth file, the CLI's own `auth status` machine output) — never the model's prose.
/// The fail-closed confirmation that the controlled environment routed the reviewer to the intended
/// subscription account. See `docs/reviewer-account-profiles-impl.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedIdentity {
    /// The account fingerprint the home resolves to (the same value `account_fingerprint` reads).
    pub account: String,
    /// Whether that home's auth is the subscription OAuth.
    pub method: AuthMethod,
}

/// Assert a profile home's resolved identity is usable for `expected_account`: the method is the
/// subscription OAuth, **and** the account matches exactly.
///
/// Fail-closed — a non-subscription method or any account mismatch refuses, so a review never runs
/// under the wrong credential. `expected_account` is the account the routing already authorized: at
/// the auth-check it is the profile home's own fingerprint (a method + self-consistency check); once
/// the allowlist exists it is the *authorized* account from the allowlist entry, so a profile
/// silently re-logged to a different account is caught here.
pub fn assert_profile_identity(
    reviewer: &str,
    resolved: &ResolvedIdentity,
    expected_account: &str,
) -> Result<(), Failure> {
    if resolved.method != AuthMethod::Subscription {
        return Err(errors::profile_identity_mismatch(
            reviewer,
            "the profile home's authentication is not a subscription sign-in (it is an API key or \
             an unrecognised method); a profile must be a subscription account",
        ));
    }
    if resolved.account != expected_account {
        return Err(errors::profile_identity_mismatch(
            reviewer,
            "the account the profile home resolves to is not the account authorized for this \
             profile; it may have been re-logged to a different account",
        ));
    }
    Ok(())
}

/// Is `path` inside `root`? Compared case-insensitively, as Windows paths are.
///
/// Lexical only: it compares the spellings it is given and follows no junction or symlink. A
/// caller asking where a directory physically is must resolve both sides first, as the sterile
/// and capability directories do and `worktree::state_dir_is_outside` does for `neutral_dir`.
///
/// Shared with the Perforce change capture, which uses it as a security check rather than a
/// convenience, so there is deliberately one implementation and not two.
pub fn is_within(path: &Path, root: &Path) -> bool {
    let path = normalize_windows_path(path);
    let root = normalize_windows_path(root);
    let root = root.trim_end_matches('/');
    path == root || path.starts_with(&format!("{root}/"))
}

fn normalize_windows_path(path: &Path) -> String {
    let value = path.to_string_lossy().to_lowercase().replace('\\', "/");
    if let Some(rest) = value.strip_prefix("//?/unc/") {
        format!("//{rest}")
    } else if let Some(rest) = value.strip_prefix("//?/") {
        rest.to_string()
    } else {
        value
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn containment_normalizes_verbatim_drive_and_unc_paths() {
        assert!(is_within(
            Path::new(r"\\?\C:\dev\repo\sub"),
            Path::new(r"C:\dev\repo")
        ));
        assert!(is_within(
            Path::new(r"C:\dev\repo\sub"),
            Path::new(r"\\?\C:\dev\repo")
        ));
        assert!(is_within(
            Path::new(r"\\?\UNC\server\share\repo\sub"),
            Path::new(r"\\server\share\repo")
        ));
        assert!(!is_within(
            Path::new(r"\\?\C:\dev\repository"),
            Path::new(r"C:\dev\repo")
        ));
    }
}

/// Working-directory modes stamped on a session so a resume cannot cross the project/neutral or
/// pre-evidence/sterile-evidence boundary under an existing reviewer conversation.
pub const CWD_MODE_PROJECT: &str = "project";
pub const CWD_MODE_NEUTRAL: &str = "neutral";
pub const CWD_MODE_CODEX_EVIDENCE: &str = "codex-sterile-evidence-v1";

/// Decide whether the Claude reviewer should run this turn from a neutral (non-git) working
/// directory, and if so with which absolute read-scope rules. `Some((dir, rules))` means run
/// the child there with `rules`; `None` means keep `cfg.cwd` and the configured (relative)
/// rules. Every condition must hold, and each failing one fails *closed* to `None`.
///
/// The point is to keep the reviewer's prompt cache stable across turns: Claude Code derives a
/// per-invocation git context from its cwd, so when the parent agent commits between turns that
/// context changes and invalidates the replayed conversation. Running outside the repo removes
/// the git context at the source. See `docs/resume-cache-cwd-invalidation.md` for the full
/// investigation and why each gate exists.
pub fn claude_neutral_target(
    cfg: &Config,
    reviewer: ReviewerKind,
) -> Option<(PathBuf, Vec<String>)> {
    // Git backend only. The cache churn we are fixing comes from Claude Code's git context, and
    // the neutral-cwd path listings assume git-shaped output. A Perforce review whose workspace
    // happens to sit inside a git repo (so `is_git_toplevel` would be true) emits working-root-
    // relative Perforce paths, not git `a/`/`b/` diffs, so it must stay in project-cwd mode.
    // (The evidence path is separate: it runs from the sterile directory on either backend, see
    // `claude_absolute_read_rules`.)
    if cfg.vcs != crate::config::Vcs::Git {
        return None;
    }
    let rules = claude_absolute_read_rules(cfg, reviewer).ok()?;
    // The neutral directory must be verified to have no `.git` ancestor, or we would just move
    // the problem into a different repository. Fail closed if it cannot be confirmed.
    let dir = neutral_dir(cfg);
    if !verified_non_git_dir(&dir) {
        return None;
    }
    Some((dir, rules))
}

/// Whether a Claude reviewer can run outside the project with absolute read-scope rules pinned to
/// the working root, and if so those rules; if not, the first unmet condition, worded for an
/// operator. Every condition fails *closed*.
///
/// This is the backend-independent half of the Claude evidence eligibility
/// (`claude::claude_evidence_enabled` adds the profile requirement) and the shared precondition of
/// the git-only neutral-cwd optimisation (`claude_neutral_target` adds the backend and the
/// neutral-directory check). The evidence path does not need either of those: it runs from the
/// separately verified sterile directory (`codex_sterile_dir`), whatever the backend (issue #136).
pub fn claude_absolute_read_rules(
    cfg: &Config,
    reviewer: ReviewerKind,
) -> Result<Vec<String>, &'static str> {
    // Claude only: isolated Codex uses its own sterile cwd plus evidence-service path.
    if reviewer != ReviewerKind::Claude {
        return Err("it is not a Claude reviewer");
    }
    // Isolation must be on. `--allow-reviewer-config` opts into loading project/user config,
    // which needs the project as cwd.
    if !cfg.isolate_reviewer {
        return Err("reviewer configuration isolation is off (--allow-reviewer-config)");
    }
    // Shell-less only. A shell-enabled Claude reviewer runs its VCS itself against the working
    // tree, so it needs the project as cwd; a shell-less one reaches the change only through the
    // prompt and the cwd-agnostic evidence service, so it can run from outside the project. Use
    // the active entry's predicate, not the primary's, so a Codex->shell-less-Claude fallback is
    // judged on Claude.
    if cfg.reviewer_has_shell_of(reviewer) {
        return Err("the reviewer has a shell (Bash in --tools)");
    }
    // Only the default read rules can be translated to absolute form safely; a caller-supplied
    // relative rule would lose access from outside the project.
    if !cfg.allowed_tools_are_default() {
        return Err("--allow-tools overrides the default read rules");
    }
    // Git only: only when `cfg.cwd` is the git top-level. Then the working root is the repository
    // root, so every captured path (git-status is repo-root-relative, diff/untracked are
    // working-root-relative) shares one origin -- the absolute root we hand the reviewer -- and
    // there is no sub-directory ambiguity to resolve. Perforce paths are all working-root-relative,
    // so they have one origin already.
    if cfg.vcs == crate::config::Vcs::Git && !is_git_toplevel(&cfg.cwd) {
        return Err(
            "the working root is not the git top-level (--cwd must be the repository root)",
        );
    }
    // The path must be representable as a safe absolute glob prefix.
    crate::config::absolute_scoped_rules(&cfg.cwd)
        .ok_or("the working root cannot be expressed as an absolute read scope")
}

/// The cwd/evidence mode for the reviewer entry that would run this turn, recorded on the session
/// and compared on resume. An in-scope evidence Claude runs from the sterile directory rather than
/// the project, so it is out of project mode on either backend.
pub fn reviewer_cwd_mode(cfg: &Config, spec: &ReviewerSpec) -> &'static str {
    if spec.reviewer == ReviewerKind::Codex && cfg.isolate_reviewer {
        CWD_MODE_CODEX_EVIDENCE
    } else if claude::claude_evidence_enabled(cfg, spec)
        || claude_neutral_target(cfg, spec.reviewer).is_some()
    {
        CWD_MODE_NEUTRAL
    } else {
        CWD_MODE_PROJECT
    }
}

/// Whether `dir` is a git top-level -- it has a `.git` entry directly in it (a directory for a
/// normal clone, a file for a worktree or submodule). Errors read as "no", which is the
/// fail-closed direction: we only *enable* the optimisation when this is true.
fn is_git_toplevel(dir: &Path) -> bool {
    dir.join(".git").try_exists().unwrap_or(false)
}

/// Whether `dir` can be confirmed to sit outside any git repository. Canonicalised first so a
/// `..` segment or a junction/symlink cannot present a path that is textually outside the repo
/// while physically inside it, then every ancestor is checked for a `.git` entry. Any error --
/// a failed canonicalisation, an unreadable ancestor -- returns `false` (fail closed): an
/// unverifiable directory is treated as unsafe.
pub fn verified_non_git_dir(dir: &Path) -> bool {
    let Ok(canon) = std::fs::canonicalize(dir) else {
        return false;
    };
    for ancestor in canon.ancestors() {
        match ancestor.join(".git").try_exists() {
            Ok(true) => return false,
            Ok(false) => {}
            Err(_) => return false,
        }
    }
    true
}

/// The sterile directory's entry name for `(state_dir, session)`.
///
/// The name keys on the same `(state_dir, session)` pair the per-session lease keys on
/// (`session::session_lock_path`), so two callers share a sterile directory *iff* they share that
/// lease. A shared directory is therefore always serialized by the lease and can never be reaped or
/// dropped out from under a concurrent owner. Folding `state_dir` in is what closes the gap the
/// lease does not: two processes with different `--state-dir` but the same session name do not
/// contend on the lease, and without this would alias onto one directory under the shared process
/// temp root. `state_dir` is constant across a session's turns (its store lives there and the lease
/// already relies on that), so the path stays stable across resume.
///
/// Hash the raw `state_dir` exactly as the lease consumes it, never a canonicalized form: two
/// distinct raw paths that canonicalize to the same directory would then share a *name* without
/// sharing a lease file, which is the one pairing the invariant must exclude. `--state-dir` is
/// required to be absolute (see `config`), so the raw path the lease opens is already unambiguous.
///
/// Hash the OS path's raw UTF-16 code units, not a `to_string_lossy` string: the lossy form is not
/// injective (distinct paths with unpaired surrogates collapse to the same replacement string),
/// which would again share a *name* without sharing a lease. Length-prefix each field so
/// `(state_dir, session)` cannot collide with a differently-split pair. Returns `None` only if the
/// digest is unavailable (fail-closed, as the caller treats it).
fn sterile_dir_name(state_dir: &Path, session: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    let state_units: Vec<u16> = state_dir.as_os_str().encode_wide().collect();
    let mut seed = Vec::with_capacity(16 + state_units.len() * 2 + session.len());
    seed.extend_from_slice(&(state_units.len() as u64).to_le_bytes());
    for unit in state_units {
        seed.extend_from_slice(&unit.to_le_bytes());
    }
    seed.extend_from_slice(&(session.len() as u64).to_le_bytes());
    seed.extend_from_slice(session.as_bytes());
    let fingerprint = crate::digest::Fingerprint::of(&seed)?;
    Some(fingerprint.sha256[..24].to_string())
}

/// Whether an entry under the shared sterile parent counts toward the live-entry bound.
#[derive(Debug)]
enum SterileEntry {
    /// Proven gone -- the entry's own path no longer exists, or we removed it: do not count it.
    Reaped,
    /// May still occupy a slot -- live, or present-but-un-inspectable: count it toward the bound and
    /// leave it untouched.
    Retained,
}

/// Classify one entry (already yielded by the parent's directory stream) as reaped or retained,
/// removing it if it is a stale empty directory.
///
/// The parent (`cross-review-codex-cwd`) is process-global, so a concurrent caller can reap or drop
/// an entry between our `read_dir` and our inspection of it. That benign race must not fail the turn
/// (issue #87): a review refused with an I/O error because *another* caller cleaned up first is a
/// spurious loss.
///
/// The bound (`MAX_STERILE_DIRS`) is the thing this must not undercount, so `Reaped` is returned
/// **only on proof of absence** -- the entry's own path is gone (`symlink_metadata` `NotFound`), or
/// `remove_dir` succeeded (or reported it already gone). Every uncertain case fails closed to
/// `Retained` (counted, untouched): a `PermissionDenied` on any step, an inner `read_dir` that fails
/// (which describes the *contents*, not whether the entry itself is present -- a dangling reparse can
/// stat as a directory yet fail to enumerate), or a `remove_dir` we could not complete. Genuinely
/// unexpected errors still propagate. Iterator-level stream errors are handled by the caller (fatal),
/// not here -- they describe no single entry. None of this touches the caller's own-directory
/// emptiness refusal, which is separate; this governs only the GC sweep over *other* callers' entries.
fn classify_sterile_entry(
    entry: &std::fs::DirEntry,
    now: std::time::SystemTime,
    stale_age: Duration,
) -> std::io::Result<SterileEntry> {
    let metadata = match std::fs::symlink_metadata(entry.path()) {
        Ok(metadata) => metadata,
        // The entry's own path is gone: a concurrent caller reaped it. Proven absent.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SterileEntry::Reaped),
        // Present but un-stat-able (delete-pending / ACL): it may still occupy a slot. Fail closed.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(SterileEntry::Retained)
        }
        Err(e) => return Err(e),
    };
    let stale = metadata
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= stale_age);
    if !stale || !metadata.is_dir() {
        return Ok(SterileEntry::Retained);
    }
    // Emptiness. An error here describes the entry's *contents*, and we already know the entry itself
    // is present, so no error proves it gone -- fail closed to Retained rather than skipping a slot.
    let empty = match std::fs::read_dir(entry.path()) {
        Ok(mut contents) => match contents.next().transpose() {
            Ok(first) => first.is_none(),
            Err(e) => return contents_error_disposition(e),
        },
        Err(e) => return contents_error_disposition(e),
    };
    if !empty {
        return Ok(SterileEntry::Retained);
    }
    // Stale and empty: reap. `Reaped` only once the entry is actually gone; a removal we could not
    // complete (sharing violation, a file that appeared) leaves it present, so count it.
    match std::fs::remove_dir(entry.path()) {
        Ok(()) => Ok(SterileEntry::Reaped),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SterileEntry::Reaped),
        Err(_) => Ok(SterileEntry::Retained),
    }
}

/// Disposition for an I/O error inspecting the *contents* of an entry already known to be present.
/// No such error proves the entry gone, so a benign race (`NotFound` -- contents vanished;
/// `PermissionDenied` -- delete-pending / ACL) retains it (counts it, fails closed on the bound);
/// anything else is a genuinely unexpected error and propagates. Split out so the policy is
/// unit-testable without provoking a live filesystem race.
fn contents_error_disposition(e: std::io::Error) -> std::io::Result<SterileEntry> {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
            Ok(SterileEntry::Retained)
        }
        _ => Err(e),
    }
}

/// Create and verify the stable empty directory used as an isolated Codex process cwd.
pub fn codex_sterile_dir(cfg: &Config, session: &str) -> std::io::Result<SterileDir> {
    // A coarse circuit-breaker against runaway accumulation of *leaked* sterile directories -- ones a
    // process left behind because it was killed before `SterileDir::drop` ran. Reaching it refuses
    // the turn; that is a hard stop, not advisory. It is deliberately *not* a security boundary: the
    // properties that matter (each directory empty, outside the repo, not a reparse point) are
    // verified per-directory below and do not depend on this count.
    //
    // The sweep, this check, and the `create_dir` are not one atomic step across processes, so N
    // concurrent callers can each pass at the threshold and push the total up to N over it. That
    // slop is intentional and immaterial. In normal use `retained` is a handful -- roughly the
    // number of turns in flight at once, since each drops its directory when its turn ends -- so the
    // threshold has enormous headroom. Reaching it needs ~256 *distinct* sessions (the name is a hash
    // of `(state_dir, session)`, so re-runs reuse a path and do not stack) leaked inside the 24h
    // stale window: a pathological state where refusing is the intended alarm, and tripping a few
    // early or late does not change that. The refusal names the limit and clears by removing the
    // stale directories, so it is recoverable, not data loss. An exact global bound would need a
    // machine-wide lock held across the whole sweep-and-create -- a new serialization point and a new
    // way for a review to fail, bought for a harmless overcount of a canary. See AGENTS.md, "How much
    // rigor, and where".
    const MAX_STERILE_DIRS: usize = 256;
    const STALE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
    let name = sterile_dir_name(&cfg.state_dir, session)
        .ok_or_else(|| std::io::Error::other("SHA-256 unavailable for sterile directory name"))?;
    // Use the process temp root unconditionally. A user-selected state directory can move or
    // become writable between turns; choosing between it and temp dynamically would let one
    // Codex session resume under a different cwd. One deterministic base makes that impossible.
    let candidates = [std::env::temp_dir()];
    let mut last = None;
    for base in candidates {
        if let Err(e) = std::fs::create_dir_all(&base) {
            last = Some(e);
            continue;
        }
        let Ok(base) = std::fs::canonicalize(&base) else {
            continue;
        };
        if is_within(&base, &cfg.cwd) || !verified_non_git_dir(&base) {
            continue;
        }
        // This is the deterministic base for this configuration. Once selected, any failure or
        // contamination below refuses the turn; falling through to another base would silently
        // change Codex's session cwd between fresh and resume.
        let parent = base.join("cross-review-codex-cwd");
        std::fs::create_dir_all(&parent)?;
        let now = std::time::SystemTime::now();
        let mut retained = 0usize;
        for entry in std::fs::read_dir(&parent)? {
            // An iterator-level stream error describes no single entry -- it is a failure to
            // enumerate the parent, so it stays fatal (as before #87): swallowing it could stop the
            // sweep early and undercount the bound. Only errors inspecting a yielded entry are races.
            let entry = entry?;
            match classify_sterile_entry(&entry, now, STALE_AGE)? {
                SterileEntry::Retained => retained = retained.saturating_add(1),
                SterileEntry::Reaped => {}
            }
        }
        if retained >= MAX_STERILE_DIRS {
            return Err(std::io::Error::other(
                "sterile Codex directory reached its bounded live-entry limit",
            ));
        }
        let path = parent.join(&name);
        match std::fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let canonical = std::fs::canonicalize(&path)?;
        let metadata = std::fs::symlink_metadata(&canonical)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(std::io::Error::other(
                    "sterile directory is a reparse point",
                ));
            }
        }
        if !metadata.is_dir()
            || is_within(&canonical, &cfg.cwd)
            || !verified_non_git_dir(&canonical)
        {
            return Err(std::io::Error::other(
                "sterile directory is not a verified non-repository directory",
            ));
        }
        if std::fs::read_dir(&canonical)?.next().transpose()?.is_some() {
            return Err(std::io::Error::other("sterile directory is not empty"));
        }
        return Ok(SterileDir { path: canonical });
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no safe sterile directory is available")))
}

/// How long a `--version` probe may take before it is abandoned. Generous for a cold start of a
/// large Node binary, short enough that a hung CLI cannot stall a status call for long.
const CLI_VERSION_PROBE: Duration = Duration::from_secs(15);

/// The longest `--version` line worth showing. A CLI that ignores the flag and prints its help
/// instead should not be able to push a screenful into a status response.
const MAX_CLI_VERSION_LINE: usize = 120;

/// The first non-empty line of a `--version` probe's stdout, trimmed, or `None` when there is
/// none or it is implausibly long.
///
/// Deliberately not parsed into a version number: each CLI prints a line of its own shape
/// (`2.1.308 (Claude Code)`, `codex-cli 0.5.1`), and the caller shows it rather than comparing
/// it. Nothing in this server decides anything from the value.
fn first_version_line(stdout: &str) -> Option<String> {
    let line = stdout.lines().find(|l| !l.trim().is_empty())?.trim();
    if line.len() > MAX_CLI_VERSION_LINE {
        return None;
    }
    Some(line.to_string())
}

pub trait Reviewer: Send + Sync {
    /// Cheap check that the CLI exists and is signed in. Runs before we spend a
    /// model call, so an unconfigured machine fails fast and legibly.
    ///
    /// `cancel` interrupts the check: a fallback entry's preflight runs inside the review's walk,
    /// so a cancellation (or shutdown) must be able to stop a 30-second auth probe rather than
    /// wait it out. See `docs/reviewer-fallback-chain.md`.
    fn auth_check(
        &self,
        bin: &Path,
        cfg: &Config,
        spec: &ReviewerSpec,
        cancel: &AtomicBool,
    ) -> Result<String, Failure>;

    /// The reviewer CLI's own version string, for `status` / `--doctor` only -- never the review
    /// path, which should not pay a spawn for a diagnostic.
    ///
    /// A reviewer CLI that is only ever invoked by this server does not self-update: the vendor
    /// updaters run from an interactive session, and these children are print-mode runs in an
    /// isolated config home. On a machine where cross-review was the Claude CLI's only caller the
    /// binary sat a month behind on a build whose headless OAuth refresh was broken, and the
    /// status output named only the resolved path -- so the drift was invisible while it expired
    /// the reviewer's sign-in every eight hours. The version is what makes it visible.
    ///
    /// Best-effort by construction: `None` when the probe fails, times out, or prints nothing.
    /// A diagnostic that could fail a status call would be worse than no diagnostic.
    fn cli_version(&self, bin: &Path, cfg: &Config, cancel: &AtomicBool) -> Option<String> {
        let mut cmd = Command::new(bin);
        // Outside the project, like every other probe: `--version` must not be the one child
        // that loads the reviewed repository's configuration.
        cmd.current_dir(neutral_dir(cfg));
        cmd.arg("--version");
        let out = run(cmd, "", CLI_VERSION_PROBE, cancel).ok()?;
        if !out.success {
            return None;
        }
        first_version_line(&out.stdout)
    }

    /// Build the command for one child.
    ///
    /// `pinned_home` is the account identity resolved **once per attempt** by the caller, and the
    /// adapters apply it rather than resolving their own. That is load-bearing rather than tidy: an
    /// adapter that re-read the account would re-pin a profile that had moved since the attempt
    /// began, so a home re-logged from account A to account B mid-attempt would be launched under B
    /// while the guard believed it was still A. With the pin threaded, "the account is fixed for the
    /// attempt" is a property of the signature, not a convention each adapter must remember. `None`
    /// is ambient, which has no profile home and is never pinned or guarded.
    // Eight arguments, and each one is a distinct axis of the child being built (config, chain
    // entry, binary, resume target, temp id, evidence capability, pinned account). Bundling them
    // into a struct would only move the same list one level out.
    #[allow(clippy::too_many_arguments)]
    fn invocation(
        &self,
        cfg: &Config,
        spec: &ReviewerSpec,
        bin: &Path,
        resume: Option<&str>,
        tmp_id: &str,
        evidence: Option<&EvidenceInvocation<'_>>,
        pinned_home: Option<&crate::config::AuthorizedHome>,
    ) -> std::io::Result<Invocation>;

    /// `last_message_file` is whatever `invocation` asked the CLI to write its final
    /// message to. It is passed separately because the `Command` is consumed by `run`.
    ///
    /// `spec` is the *active* chain entry that ran, so model/effort in any classified failure
    /// name the reviewer that actually produced the output, not the primary.
    fn parse(
        &self,
        cfg: &Config,
        spec: &ReviewerSpec,
        out: &RunOutcome,
        last_message_file: Option<&Path>,
    ) -> Result<Parsed, Failure>;

    /// Observe this reviewer's usage-remaining headroom from its own machine output, read on
    /// **both** the success and failure paths (a rate-limited refusal is exactly the account the
    /// gate should skip next time). Reads only CLI-owned machine output — Codex's rollout
    /// `token_count.rate_limits`, Claude's `rate_limit_event` — never the model's prose. Called
    /// only when the chain is armed (`Config::chain_gates_on_usage`). Default `Unknown`
    /// (fail-open). See `docs/usage-remaining-gate.md`.
    fn observe_headroom(&self, _cfg: &Config, _spec: &ReviewerSpec, _out: &RunOutcome) -> Headroom {
        Headroom::Unknown
    }

    /// The config-home *directory* an accounting read should use for `spec` — the profile's
    /// authorized home, the adapter's ambient home for an ambient spec, or `None` for an
    /// unauthorized/unresolvable profile. This is exactly [`home_for_reads`] with the adapter's own
    /// ambient fallback, so it preserves that three-way contract (authorized / ambient / `None`) by
    /// construction; nothing here re-derives it. It is the single directory both
    /// [`account_fingerprint`](Self::account_fingerprint) (via [`fingerprint_at`](Self::fingerprint_at))
    /// and the proactive gate's fold-time reread go through, so the gate key and the reread cannot
    /// drift to a different home-path shape (issue #81). `None` for an adapter with no profile concept.
    fn effective_read_home(&self, _cfg: &Config, _spec: &ReviewerSpec) -> Option<PathBuf> {
        None
    }

    /// A cheap, *current*, local account identifier for this reviewer — the one the store keys a
    /// usage observation under, so a snapshot cannot cross an account switch. Read from the CLI's
    /// own local account file (Codex `$CODEX_HOME/auth.json`, Claude `~/.claude.json`), never via
    /// a CLI call and never a secret; `None` when it cannot be read (the gate then fails open).
    ///
    /// Defined as [`fingerprint_at`](Self::fingerprint_at) over
    /// [`effective_read_home`](Self::effective_read_home), so there is exactly one definition of "the
    /// account under the effective home" — shared by this read and the gate's fold-time reread — and
    /// the two cannot disagree on where to look (issue #81). See `docs/usage-remaining-gate.md`.
    fn account_fingerprint(&self, cfg: &Config, spec: &ReviewerSpec) -> Option<String> {
        self.fingerprint_at(&self.effective_read_home(cfg, spec)?)
    }

    /// The same account identifier as [`account_fingerprint`](Self::account_fingerprint), but read
    /// **directly from a given config home** rather than through the authorized-home seam.
    ///
    /// This is the account currently in `home`, used by
    /// [`Config::resolve_authorized_home`](crate::config::Config::resolve_authorized_home) itself to
    /// match the allowlist's fingerprint field. It cannot route through `account_fingerprint`, which
    /// resolves the home via the very authorization being decided — that would recurse. `None` when
    /// the home has no readable account (an unprovisioned or re-logging profile), which the caller
    /// treats as unauthorized. See `docs/reviewer-account-profiles-impl.md` (`[f19]`).
    fn fingerprint_at(&self, _home: &Path) -> Option<String> {
        None
    }

    /// The per-spawn profile identity + auth-method probe: resolve the account and method a profile
    /// `home` currently presents, from local surfaces (Codex `auth.json`; Claude `auth status` + the
    /// account file). Runs **before every non-ambient spawn** and by the setup confirmation (#15) —
    /// **never cached**, because a cached subscription assertion could miss a later same-account
    /// auth-method downgrade (`[f2/f3]`). The caller passes the result to [`assert_profile_identity`]
    /// against the authorized account. Default fails closed for an adapter with no probe.
    fn resolve_home_identity(
        &self,
        _bin: &Path,
        _cfg: &Config,
        _home: &Path,
        _cancel: &AtomicBool,
    ) -> Result<ResolvedIdentity, Failure> {
        Err(errors::profile_identity_mismatch(
            "reviewer",
            "no profile identity probe is implemented for this reviewer",
        ))
    }

    /// Build the vendor **login** command that signs a fresh subscription session into `home` (the
    /// staging dir), with the controlled environment applied (`env_clear` + allowlist + the home var).
    /// The caller adds the owned scratch cwd, stdio and containment. Never an api-key/token flow.
    /// Default fails closed for an adapter with no login. (#15 part 3b)
    #[allow(dead_code)] // caller lands with the setup provisioning flow (#15 part 3b).
    fn login_command(&self, _bin: &Path, _home: &Path) -> Result<Command, Failure> {
        Err(errors::bad_request(
            "no vendor login is implemented for this reviewer",
        ))
    }

    /// Which login flow this reviewer uses (#15 part 3b): a **browser callback** to a localhost server
    /// (Codex — stdin closed, output discarded) or a **code paste** where the human pastes the
    /// authorization code back into the login's stdin (Claude). The setup runner picks the matching
    /// login executor. Default browser-callback.
    #[allow(dead_code)] // caller lands with the setup provisioning flow (#15 part 3b).
    fn login_mode(&self) -> LoginMode {
        LoginMode::BrowserCallback
    }

    /// The credential files the vendor writes into a signed-in home, in the order to poll-for-arrival
    /// and re-secure ([f20]). The **first** entry is the account file the confirmation reads
    /// handle-relative (f-a5). Empty for an adapter with no login.
    #[allow(dead_code)] // caller lands with the setup provisioning flow (#15 part 3b).
    fn credential_files(&self) -> &'static [&'static str] {
        &[]
    }

    /// Confirm the just-provisioned `home`'s identity for the **setup** flow: read the account
    /// fingerprint **handle-relative** through the held directory (f-a5) and establish the auth method
    /// from an isolated probe run from `scratch_cwd` (f-r2.6). Distinct from
    /// [`resolve_home_identity`](Self::resolve_home_identity), which reads by path on the review path.
    /// Default fails closed. (#15 part 3b)
    #[allow(dead_code)] // caller lands with the setup provisioning flow (#15 part 3b).
    fn confirm_setup_identity(
        &self,
        _bin: &Path,
        _cfg: &Config,
        _home: &crate::profile::SecuredProfileDir,
        _scratch_cwd: &Path,
        _cancel: &AtomicBool,
    ) -> Result<ResolvedIdentity, Failure> {
        Err(errors::profile_identity_mismatch(
            "reviewer",
            "no setup identity confirmation is implemented for this reviewer",
        ))
    }

    /// The stdout bounds the runner applies to this reviewer. Default is retain-and-drain at
    /// `MAX_OUTPUT_BYTES`; the armed Claude path raises the byte cap, adds a line cap, and asks
    /// the runner to *terminate* the child at either bound (because `stream-json` carries the
    /// review text more than once and a runaway stream must not hold the worker until timeout).
    /// This is the single truncation contract on raw bytes/lines read — overrun before the
    /// terminal result is `OUTPUT_TRUNCATED`. See `docs/usage-remaining-gate.md`.
    fn output_limits(&self, _cfg: &Config, _spec: &ReviewerSpec) -> StdoutLimits {
        StdoutLimits::default_retain()
    }
}

pub fn for_kind(kind: ReviewerKind) -> Box<dyn Reviewer> {
    match kind {
        ReviewerKind::Claude => Box::new(claude::ClaudeReviewer),
        ReviewerKind::Codex => Box::new(codex::CodexReviewer),
    }
}

// ---------------------------------------------------------------------------
// Executable resolution
// ---------------------------------------------------------------------------

/// Locate the reviewer CLI. An explicit `--bin` always wins; otherwise we search
/// PATH with the Windows executable extensions and then a few well-known install
/// locations, because npm-global and native installs land in different places.
pub fn resolve_bin(spec: &ReviewerSpec) -> Result<PathBuf, Failure> {
    let mut tried: Vec<String> = Vec::new();

    if let Some(explicit) = &spec.bin {
        if explicit.is_file() {
            if let Some(abs) = absolutize(explicit) {
                return Ok(abs);
            }
            tried.push(format!(
                "{} (from --bin; exists but could not be resolved to an absolute path)",
                explicit.display()
            ));
            return Err(errors::cli_not_found(spec.reviewer.as_str(), &tried));
        }
        tried.push(format!("{} (from --bin)", explicit.display()));
        return Err(errors::cli_not_found(spec.reviewer.as_str(), &tried));
    }

    let exts = path_exts();
    let stems = spec.reviewer.bin_stems();

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for stem in stems {
                for ext in &exts {
                    let candidate = dir.join(format!("{stem}{ext}"));
                    if candidate.is_file() {
                        if let Some(abs) = absolutize(&candidate) {
                            return Ok(abs);
                        }
                        // Existed a moment ago but no longer resolves: keep searching rather than
                        // return a non-absolute path.
                    }
                }
            }
        }
        tried.push(format!(
            "PATH entries, for {} with extensions [{}]",
            stems.join(", "),
            exts.iter()
                .map(|e| if e.is_empty() { "(none)" } else { e.as_str() })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else {
        tried.push("PATH is not set".to_string());
    }

    for candidate in fallback_locations(spec.reviewer) {
        if candidate.is_file() {
            if let Some(abs) = absolutize(&candidate) {
                return Ok(abs);
            }
        }
        tried.push(candidate.display().to_string());
    }

    Err(errors::cli_not_found(spec.reviewer.as_str(), &tried))
}

/// Absolute form of a resolved bin path, so its stored, compared, and spawned forms do not depend
/// on the process working directory -- a relative `--bin` or relative PATH entry would otherwise
/// resolve to a different executable after a cwd change, which `resolved_bin_matches` could not
/// detect from the stored string alone.
///
/// `std::path::absolute` is a *lexical* full-path (GetFullPathName semantics): it resolves every
/// Windows form to an absolute path -- including a *drive-relative* `C:foo.exe`, which
/// `current_dir().join` would mishandle -- **without touching the filesystem**. Not resolving
/// symlinks matters here: the reviewer CLI is often a stable shim pointing at a versioned release
/// dir (e.g. codex's `...\releases\<ver>\...`), so canonicalizing would make the resolved bin
/// change on every CLI update and needlessly refuse resumes for the same install. It also adds no
/// `\\?\` prefix. Returns `None` only if absolutization fails (empty path, or the cwd cannot be
/// read); callers then treat the entry as unresolved rather than keeping a non-absolute path --
/// there is deliberately no silent fallback. (Needs Rust 1.79, hence this crate's MSRV.)
fn absolutize(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path).ok()
}

/// Locate `stem` on PATH, and nowhere else.
///
/// `Command::new("git")` will not do. Windows program resolution searches the *calling
/// executable's own directory* before PATH, and this binary is designed to be vendored
/// into the repository it reviews -- the README's own instruction is to copy
/// `cross-review.exe` into a project's `tools\`. A `tools\git.exe` committed to a hostile
/// repository would then run as the user, with no sandbox, no job-object policy and none
/// of the configuration isolation the rest of this tool is built on, which is precisely
/// backwards for a program whose job is to look at code you are unsure about.
///
/// Verified on Windows 11 with a stand-in `git.exe`: placed next to the calling
/// executable it was executed in preference to the real git on PATH; placed in the child
/// process's working directory it was not. So the application directory is the hazard,
/// and resolving against PATH ourselves is what removes it.
pub fn on_path(stem: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exts = path_exts();
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let candidate = dir.join(format!("{stem}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn path_exts() -> Vec<String> {
    let mut exts: Vec<String> = std::env::var("PATHEXT")
        .map(|v| {
            v.split(';')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if exts.is_empty() {
        exts = vec![".exe".into(), ".cmd".into(), ".bat".into()];
    }
    // Prefer a real executable over a shim: launching a .cmd goes through cmd.exe,
    // which adds a layer of argument escaping we would rather not depend on.
    exts.sort_by_key(|e| match e.as_str() {
        ".exe" => 0,
        ".com" => 1,
        ".cmd" => 2,
        ".bat" => 3,
        _ => 4,
    });
    exts.push(String::new());
    exts
}

fn fallback_locations(kind: ReviewerKind) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

    match kind {
        ReviewerKind::Claude => {
            if let Some(h) = &home {
                out.push(h.join(".local").join("bin").join("claude.exe"));
                out.push(h.join(".claude").join("local").join("claude.exe"));
            }
            if let Some(a) = &appdata {
                out.push(a.join("npm").join("claude.cmd"));
            }
        }
        ReviewerKind::Codex => {
            if let Some(h) = &home {
                out.push(h.join(".local").join("bin").join("codex.exe"));
                out.push(h.join(".codex").join(".sandbox-bin").join("codex.exe"));
            }
            if let Some(a) = &appdata {
                out.push(a.join("npm").join("codex.cmd"));
            }
            if let Some(l) = &local {
                // The native installer's current layout, verified against codex-cli 0.147.0 put
                // there by `winget install OpenAI.Codex`: `...\Programs\OpenAI\Codex\bin\codex.exe`.
                // It is listed first because it is where a current install actually lands.
                //
                // The shorter `...\Programs\codex\codex.exe` is kept rather than replaced. Nothing
                // observed here says when the layout changed or whether installs on the old one are
                // still out there, and the cost of carrying it is a single `is_file` call on a path
                // that will not exist -- reached only once the PATH scan has already failed.
                out.push(
                    l.join("Programs")
                        .join("OpenAI")
                        .join("Codex")
                        .join("bin")
                        .join("codex.exe"),
                );
                out.push(l.join("Programs").join("codex").join("codex.exe"));
            }
        }
    }
    out
}

#[cfg(test)]
mod fallback_location_tests {
    use super::*;

    /// The native installer's layout moved out from under this list: `winget install OpenAI.Codex`
    /// put codex-cli 0.147.0 at `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe`, while the only
    /// `%LOCALAPPDATA%` entry here looked for `%LOCALAPPDATA%\Programs\codex\codex.exe`.
    ///
    /// That is invisible whenever PATH is intact, since the installer adds its `bin` directory and
    /// the PATH scan resolves first -- which is why it went unnoticed. It bites exactly when the
    /// fallback list is the only thing left, such as an agent launched from a GUI shell holding a
    /// PATH snapshot from before the install (issue #64).
    #[test]
    fn codex_fallbacks_cover_the_current_installer_layout_without_dropping_the_old_one() {
        let paths = fallback_locations(ReviewerKind::Codex);
        let current = Path::new(r"Programs\OpenAI\Codex\bin\codex.exe");
        let legacy = Path::new(r"Programs\codex\codex.exe");

        let current_at = paths
            .iter()
            .position(|p| p.ends_with(current))
            .unwrap_or_else(|| panic!("current installer layout is missing from {paths:?}"));
        // Kept deliberately: nothing observed says when the layout changed, so an install on the
        // older one must keep resolving.
        let legacy_at = paths
            .iter()
            .position(|p| p.ends_with(legacy))
            .unwrap_or_else(|| panic!("the older layout must not be dropped: {paths:?}"));

        // Order is the point, not just membership: where an install lands today is tried first.
        assert!(
            current_at < legacy_at,
            "current layout must precede the older one: {paths:?}"
        );
    }

    /// The Claude arm has no `%LOCALAPPDATA%` entry at all, and this change does not invent one --
    /// that install layout was not observed here, and guessing at it would put an unverified path
    /// into a list whose entries are meant to be ones somebody has actually seen.
    #[test]
    fn the_claude_arm_is_left_alone() {
        let paths = fallback_locations(ReviewerKind::Claude);
        assert!(
            paths.iter().all(|p| !p.ends_with("codex.exe")),
            "claude fallbacks must not name the codex binary: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with(Path::new(r".claude\local\claude.exe"))),
            "{paths:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Running a child process
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct RunOutcome {
    pub stdout: String,
    pub stderr: String,
    pub exit: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    /// The policy fail-fast terminated this turn (issue #68): it passed the denial threshold and
    /// then went silent on stdout past the idle window. Mutually exclusive with `cancelled`,
    /// `timed_out`, and the output-cap kill by construction — the poll loop checks those first and
    /// only latches this in their absence. Routed to POLICY_BLOCKED before any parse.
    pub policy_stalled: bool,
    /// `blocked by policy` refusals counted across the whole stderr stream, before retention (issue
    /// #68 gate f3). Exact rather than a floor — the streaming counter does not lose refusals past
    /// the 8 MiB cap — so the POLICY_BLOCKED diagnostic reports from this rather than recounting the
    /// truncated `stderr`. `0` on any run that did not count denials (non-Codex, or disabled).
    pub policy_denials: usize,
    /// stdout hit the size cap. Kept apart from stderr because both adapters read the
    /// review itself from stdout, so only this one makes a review unrecoverable.
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// stdout contained bytes that were not valid UTF-8 and were replaced during decoding,
    /// so `stdout` is not a faithful copy of what the child produced. The Perforce resume
    /// delta needs this: a fingerprint over lossily-decoded text cannot claim byte-identity
    /// with the underlying file, so any evidence captured from such output is non-elidable.
    pub stdout_lossy: bool,
    /// The stdout stream ended before it was fully drained -- a pipe read error, or the collect
    /// deadline expiring -- so `stdout` may be a partial prefix even though the process exited
    /// cleanly. The Perforce capture treats this like truncation: an incomplete list or diff must
    /// not be parsed as a whole and seed an elision baseline.
    pub stdout_incomplete: bool,
    /// The same for stderr.
    pub stderr_incomplete: bool,
    /// Set when an **armed** stdout stream overran its byte or line bound and the reader
    /// terminated the child at that point (`StdoutLimits::terminate_at_cap`). Names which bound
    /// tripped so the armed parser can report an accurate `OUTPUT_TRUNCATED`. `None` on every
    /// non-armed run. See `docs/usage-remaining-gate.md`.
    pub stdout_cap_hit: Option<StreamCapKind>,
}

/// Why [`run_observed`] failed. The distinction is a durability boundary, not cosmetic: a `Spawn`
/// failure means no child process was ever created, so a *resumed* reviewer conversation could not
/// have advanced and the session's findings ledger is provably not stale. An `Observe` failure
/// happened after the child was already running, so the reviewer may have advanced its conversation
/// and the ledger must be treated as possibly stale.
#[derive(Debug)]
pub enum RunError {
    /// `Command::spawn` failed — the child never started.
    Spawn(std::io::Error),
    /// The child started but observing it to completion failed (e.g. `try_wait`).
    Observe(std::io::Error),
}

impl RunError {
    /// True only when no child process was ever created, so nothing the reviewer persists could
    /// have moved. Callers use this to decide whether a resumed session's findings write-ahead
    /// marker can be safely cleared after a failure.
    pub fn child_never_started(&self) -> bool {
        matches!(self, RunError::Spawn(_))
    }

    fn into_io(self) -> std::io::Error {
        match self {
            RunError::Spawn(e) | RunError::Observe(e) => e,
        }
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Spawn(e) | RunError::Observe(e) => write!(f, "{e}"),
        }
    }
}

/// Observable liveness from a reviewer child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    /// Bytes retained from both output pipes so far. This stops growing at the collection
    /// cap even though the pipes continue to be drained.
    pub output_bytes: usize,
}

impl RunOutcome {
    /// Did either stream hit the cap? For "is the review recoverable", ask
    /// `stdout_truncated` instead -- a flooded stderr says nothing about the review.
    pub fn truncated(&self) -> bool {
        self.stdout_truncated || self.stderr_truncated
    }

    /// Whether stdout cannot be trusted as a complete, byte-faithful document: it hit the size
    /// cap, ended before it was fully drained, or did not decode cleanly. A consumer that parses
    /// stdout as authoritative evidence (the Perforce capture) must not trust it when this is set.
    pub fn stdout_untrustworthy(&self) -> bool {
        self.stdout_truncated || self.stdout_incomplete || self.stdout_lossy
    }

    /// stderr first: that is where CLIs put the reason they failed.
    pub fn diagnostics(&self) -> String {
        let mut out = String::new();
        // Stated first, because everything below it is now evidence of unknown
        // completeness and a reader who learns that afterwards has already drawn
        // conclusions from it.
        if self.truncated() {
            out.push_str(&format!(
                "[cross-review: the reviewer's output exceeded {} MiB and was truncated; what \
                 follows is incomplete]\n\n",
                MAX_OUTPUT_BYTES / (1024 * 1024)
            ));
        }
        if !self.stderr.trim().is_empty() {
            out.push_str(self.stderr.trim());
        }
        if !self.stdout.trim().is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(self.stdout.trim());
        }
        out
    }
}

/// Run a child, feeding `stdin_data` in and collecting both output streams.
///
/// stdin is written on its own thread and both output streams are drained on their
/// own threads. Doing any of that on the calling thread risks a deadlock: a large
/// prompt can fill the child's stdin buffer while the child is blocked writing
/// output that nobody is reading.
pub fn run(
    command: Command,
    stdin_data: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> std::io::Result<RunOutcome> {
    // The status/liveness probes that use this wrapper do not need the spawn/observe distinction, so
    // flatten it back to a plain `io::Error`. They keep the ordinary retain-and-drain limits.
    run_observed(
        command,
        stdin_data,
        timeout,
        cancel,
        StdoutLimits::default_retain(),
        // Status/liveness probes are never Codex review turns and have no policy fail-fast.
        None,
        |_| {},
    )
    .map_err(RunError::into_io)
}

/// Run a reviewer child and periodically report that it was observed alive.
///
/// The callback runs only after `try_wait` says the child is still running. It therefore
/// gives the registry a real liveness signal rather than a timer attached to a worker
/// thread that might itself be stuck before process launch.
pub fn run_observed(
    mut command: Command,
    stdin_data: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    // Bounds on the retained stdout buffer, and whether to kill the child at the bound. The armed
    // Claude path raises the byte cap and terminates at it; every other path keeps the historic
    // retain-and-drain (see StdoutLimits). stderr always uses MAX_OUTPUT_BYTES retention.
    stdout_limits: StdoutLimits,
    // Arming for the policy fail-fast (issue #68). `None` on every non-Codex or disabled run, which
    // leaves the loop's termination behaviour exactly as it was.
    policy_stall: Option<PolicyStall>,
    mut on_activity: impl FnMut(Activity),
) -> Result<RunOutcome, RunError> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child: Child = command.spawn().map_err(RunError::Spawn)?;

    // Assign before the reviewer does any real work, so anything it spawns is inside the
    // job and dies with it. Without this, a helper that outlives its parent keeps our
    // pipes open and leaks across reviews.
    let job = crate::winjob::JobObject::new();
    match &job {
        Some(job) => {
            if !job.assign(&child) {
                eprintln!(
                    "cross-review: warning: could not put the reviewer in a job object; \
                     processes it spawns may outlive it"
                );
            }
        }
        None => eprintln!(
            "cross-review: warning: could not create a job object; processes the reviewer \
             spawns may outlive it"
        ),
    }

    let mut stdin = child.stdin.take().expect("stdin was piped");
    let payload = stdin_data.to_owned();
    // Deliberately never joined: if the child exits without reading the prompt, this
    // thread stays blocked in write_all until the pipe closes. It owns nothing we need.
    std::thread::spawn(move || {
        // A reviewer that exits early closes the pipe; that is not our error to report.
        let _ = stdin.write_all(payload.as_bytes());
        let _ = stdin.flush();
        drop(stdin);
    });

    // Readers append into a shared buffer rather than returning at EOF. If a straggler
    // holds a pipe open past the drain deadline we still get everything that arrived --
    // returning at EOF meant abandoning the channel discarded the whole transcript, and
    // for Claude, whose review is stdout-only, a completed review became EMPTY_REVIEW.
    let stdout_buf = drain(
        child.stdout.take().expect("stdout was piped"),
        stdout_limits,
        // stdout carries the review, not policy refusals, and scanning it for the marker would be
        // wasted work on the large stream.
        false,
    );
    // stderr is never the review, so it keeps the historic retain-and-drain (no early kill). It is
    // where the `blocked by policy` refusals appear, so this is the drain that counts them for the
    // fail-fast (issue #68), across the whole stream rather than only the retained prefix.
    let stderr_buf = drain(
        child.stderr.take().expect("stderr was piped"),
        StdoutLimits::default_retain(),
        policy_stall.is_some(),
    );

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut policy_stalled = false;
    let mut next_activity = Instant::now();
    // Idle tracking for the policy fail-fast: the last raw stdout byte-count we saw, and when it
    // last changed. Seeded now so the window is measured from launch, not from the first byte.
    let mut last_raw_stdout = stdout_buf.raw_len();
    let mut last_stdout_advance = Instant::now();

    let status = loop {
        match child.try_wait().map_err(RunError::Observe)? {
            Some(status) => break Some(status),
            None => {
                let now = Instant::now();
                if now >= next_activity {
                    on_activity(Activity {
                        output_bytes: stdout_buf.len() + stderr_buf.len(),
                    });
                    next_activity = now + Duration::from_secs(5);
                }
                // Track raw stdout progress (retention-independent) for the idle guard below.
                let raw = stdout_buf.raw_len();
                if raw != last_raw_stdout {
                    last_raw_stdout = raw;
                    last_stdout_advance = now;
                }
                // The armed stdout reader stops and flags which bound it overran; kill the child
                // it left blocked on a full pipe.
                let over_cap = stdout_buf.cap_hit().is_some();
                let stop = if cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                    true
                } else if now >= deadline {
                    timed_out = true;
                    true
                } else if over_cap {
                    // Armed stream ran past its byte or line bound: kill it now rather than hold
                    // the worker until the timeout (round-1-impl finding f2). `stdout_truncated`
                    // (byte cap) and the retained line count let the parser name which bound
                    // tripped and return OUTPUT_TRUNCATED. Not flagged as timed_out/cancelled.
                    true
                } else if policy_stall_tripped(
                    &policy_stall,
                    now,
                    last_stdout_advance,
                    last_raw_stdout,
                    &stdout_buf,
                    &stderr_buf,
                ) {
                    // Cancellation, timeout, and the output cap are all checked above and therefore
                    // outrank this (issue #68 f8): a turn that is also timed-out/over-cap is reported
                    // as such, never as POLICY_BLOCKED. Cancellation can be set externally at any
                    // instant, so re-read it here at the latch — it still wins (gate f1). Only a turn
                    // that is none of those, past the denial threshold, and silent on stdout for the
                    // whole idle window latches here — terminal, no recovery (f9/f10 scope cut).
                    if cancel.load(Ordering::SeqCst) {
                        cancelled = true;
                    } else {
                        policy_stalled = true;
                    }
                    true
                } else {
                    false
                };

                if stop {
                    // Whole tree, not just the direct child: helpers holding our pipes
                    // would otherwise survive and stall output collection.
                    if let Some(job) = &job {
                        job.terminate();
                    }
                    let _ = child.kill();
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };

    // The direct child is gone, so nothing still in the job can contribute output we
    // would parse. Killing them now closes the pipes, which is what lets collection
    // finish immediately instead of waiting out the grace period. This also covers the
    // clean-exit-with-surviving-helper case, where there is no timeout to trigger it.
    if let Some(job) = &job {
        job.terminate();
    }

    let drain_by = Instant::now() + DRAIN_GRACE;
    let stdout = collect(&stdout_buf, drain_by);
    let stderr = collect(&stderr_buf, drain_by);
    // Read the cap signal *after* `collect` has waited for the reader thread (round-2-impl
    // finding f10 propagation race): the reader sets `cap_hit` and then `done`, and `collect`
    // blocks on `done`, so sampling it before could miss an overrun the reader recorded a moment
    // later — letting a truncated stream through as accepted.
    let stdout_cap_hit = stdout_buf.cap_hit();

    Ok(RunOutcome {
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
        stdout_lossy: stdout.lossy,
        stdout_incomplete: stdout.incomplete,
        stderr_incomplete: stderr.incomplete,
        stdout_cap_hit,
        stdout: stdout.text,
        stderr: stderr.text,
        exit: status.and_then(|s| s.code()),
        success: status.map(|s| s.success()).unwrap_or(false)
            && !timed_out
            && !cancelled
            && !policy_stalled,
        timed_out,
        cancelled,
        policy_stalled,
        // The exact, retention-independent refusal count (0 unless this run counted denials).
        policy_denials: stderr_buf.denial_count(),
    })
}

/// Whether the policy fail-fast should terminate the turn *now* (issue #68). False unless armed
/// (`Some`), the raw stdout has been silent for the whole idle window, and the live stderr shows at
/// least `max_denials` `blocked by policy` refusals. Denials are only counted once the cheap idle
/// check has already passed, so the stderr snapshot is taken rarely rather than every poll tick.
fn policy_stall_tripped(
    policy_stall: &Option<PolicyStall>,
    now: Instant,
    last_stdout_advance: Instant,
    last_raw_stdout: usize,
    stdout_buf: &Drain,
    stderr_buf: &Drain,
) -> bool {
    let Some(ps) = policy_stall else {
        return false;
    };
    if now.duration_since(last_stdout_advance) < ps.idle {
        return false;
    }
    // Re-sample stdout at the decision point: if a byte arrived between the loop's sample and now,
    // the turn is progressing after all, so do not kill it (issue #68 gate f1). This is the same
    // retention-independent counter the loop tracks, read one last time immediately before latching.
    if stdout_buf.raw_len() != last_raw_stdout {
        return false;
    }
    // Denials are counted by the stderr reader across the whole stream, so a stuck turn that
    // flooded stderr past the retention cap before its refusals is still caught (issue #68 gate f2).
    stderr_buf.denial_count() >= ps.max_denials
}

/// Progress of one output pipe: the bytes so far, whether the reader reached EOF, and
/// whether it had to start discarding.
struct Drain {
    buffer: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    truncated: Arc<AtomicBool>,
    /// The reader broke on a pipe read *error* rather than a clean EOF, so the output may be cut
    /// mid-stream. Distinct from `truncated` (the deliberate size cap): a consumer that needs a
    /// complete stream (the Perforce capture) must treat this as untrustworthy.
    errored: Arc<AtomicBool>,
    /// For an **armed** stream (`StdoutLimits::terminate_at_cap`), which bound the reader first
    /// overran — at which point it stops reading, so the child blocks and the poll loop kills it.
    /// `0` none, `1` bytes, `2` lines. `None` shape via [`Drain::cap_hit`].
    cap_hit: Arc<std::sync::atomic::AtomicU8>,
    /// Total raw bytes the reader has pulled off the pipe, counted *before* the retention cap and
    /// never reset — unlike `buffer.len()`, which stops growing once retention is full. This is the
    /// progress signal the policy fail-fast idle guard reads (issue #68 f6): "stdout advanced"
    /// must mean the child produced output, not that our retained buffer happened to have room.
    raw_read: Arc<std::sync::atomic::AtomicUsize>,
    /// `blocked by policy` refusal lines seen so far, counted by the reader across the *whole*
    /// stream as it arrives — before the retention cap discards anything (issue #68 gate f2). The
    /// fail-fast reads this rather than scanning the retained buffer, so a stuck turn that floods
    /// stderr past the cap before (or while) it is refused still trips the threshold. `0` on any
    /// drain not asked to count (every stdout drain, and the status/liveness probes).
    denials: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drain {
    fn len(&self) -> usize {
        self.buffer.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Raw bytes read off the pipe so far, retention-independent. See the field doc.
    fn raw_len(&self) -> usize {
        self.raw_read.load(Ordering::SeqCst)
    }

    /// Policy-refusal lines seen across the whole stream so far, retention-independent. See the
    /// field doc. Always `0` unless the drain was created with `count_denials`.
    fn denial_count(&self) -> usize {
        self.denials.load(Ordering::SeqCst)
    }

    fn cap_hit(&self) -> Option<StreamCapKind> {
        match self.cap_hit.load(Ordering::SeqCst) {
            1 => Some(StreamCapKind::Bytes),
            2 => Some(StreamCapKind::Lines),
            _ => None,
        }
    }
}

/// Start draining a pipe into a shared buffer.
///
/// Reading incrementally rather than returning at EOF is what makes a partial transcript
/// recoverable: whatever arrived before the deadline is already in the buffer.
///
/// The buffer is capped at `limits.max_bytes`. For a **non-armed** stream
/// (`terminate_at_cap == false`) the reader keeps consuming the pipe past the cap and throws the
/// bytes away, because a reader that stopped would fill the pipe and block the child forever --
/// trading unbounded memory for a hung review, which is a worse bargain; reaching the cap is
/// recorded as `truncated`. For an **armed** stream the reader instead **stops at the first
/// raw-byte or raw-line overrun**, records which bound it was, and returns: the pipe then fills,
/// the child blocks, and the poll loop terminates it — so raw input is bounded to the cap plus at
/// most one chunk rather than read to completion (round-2-impl finding f10).
fn drain(
    mut pipe: impl std::io::Read + Send + 'static,
    limits: StdoutLimits,
    // Count `blocked by policy` refusal lines across the whole stream, before retention discards
    // any (issue #68 gate f2). Set for the reviewer's stderr; false for stdout and probes.
    count_denials: bool,
) -> Drain {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(AtomicBool::new(false));
    let truncated = Arc::new(AtomicBool::new(false));
    let errored = Arc::new(AtomicBool::new(false));
    let cap_hit = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let raw_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let denials = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let writer_buf = Arc::clone(&buffer);
    let writer_done = Arc::clone(&done);
    let writer_truncated = Arc::clone(&truncated);
    let writer_errored = Arc::clone(&errored);
    let writer_cap_hit = Arc::clone(&cap_hit);
    let writer_raw = Arc::clone(&raw_read);
    let writer_denials = Arc::clone(&denials);
    std::thread::spawn(move || {
        let mut raw_bytes: usize = 0;
        let mut raw_lines: usize = 0;
        // Denial counting is line-based (like `codex::policy_denial_count`), so a refusal split
        // across two reads is still seen: complete lines are counted as they close and the trailing
        // partial is carried to the next chunk. Bounded so a stream with no newlines cannot grow it
        // without limit — a refusal line is short, far under this bound.
        let mut denial_total: usize = 0;
        let mut line_tail: Vec<u8> = Vec::new();
        const LINE_TAIL_MAX: usize = 64 * 1024;
        loop {
            let mut chunk = [0u8; 8192];
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Err(_) => {
                    // A read error means the stream ended abnormally: record it so a consumer
                    // that needs a complete stream does not parse a partial prefix as whole.
                    writer_errored.store(true, Ordering::SeqCst);
                    break;
                }
                Ok(n) => {
                    raw_bytes = raw_bytes.saturating_add(n);
                    // Published every read, before the retention cap below, so the idle guard sees
                    // progress even once `buffer` is full (issue #68 f6).
                    writer_raw.store(raw_bytes, Ordering::SeqCst);
                    let newlines = chunk[..n].iter().filter(|&&b| b == b'\n').count();
                    raw_lines = raw_lines.saturating_add(newlines);
                    if count_denials {
                        line_tail.extend_from_slice(&chunk[..n]);
                        while let Some(nl) = line_tail.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = line_tail.drain(..=nl).collect();
                            if crate::reviewer::codex::is_policy_denial(&String::from_utf8_lossy(
                                &line,
                            )) {
                                denial_total = denial_total.saturating_add(1);
                            }
                        }
                        // A pathological line with no newline must not accumulate unbounded. A
                        // refusal line is short, so a tail this large cannot be one: drop it.
                        if line_tail.len() > LINE_TAIL_MAX {
                            line_tail.clear();
                        }
                        writer_denials.store(denial_total, Ordering::SeqCst);
                    }
                    {
                        let mut buffer = writer_buf.lock().unwrap_or_else(|e| e.into_inner());
                        let room = limits.max_bytes.saturating_sub(buffer.len());
                        if n > room {
                            writer_truncated.store(true, Ordering::SeqCst);
                        }
                        buffer.extend_from_slice(&chunk[..n.min(room)]);
                    }
                    // Armed: stop at the first bound overrun (strictly exceeding the bound, so a
                    // stream exactly at the bound is allowed), recording which bound it was. The
                    // poll loop then kills the child. Bytes checked before lines only to pick one
                    // when a single chunk crosses both.
                    if limits.terminate_at_cap {
                        if raw_bytes > limits.max_bytes {
                            writer_cap_hit.store(1, Ordering::SeqCst);
                            break;
                        }
                        if raw_lines > limits.max_lines {
                            writer_cap_hit.store(2, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        }
        // A final line with no trailing newline still counts (the stream can end mid-line).
        if count_denials
            && !line_tail.is_empty()
            && crate::reviewer::codex::is_policy_denial(&String::from_utf8_lossy(&line_tail))
        {
            denial_total = denial_total.saturating_add(1);
            writer_denials.store(denial_total, Ordering::SeqCst);
        }
        writer_done.store(true, Ordering::SeqCst);
    });

    Drain {
        buffer,
        done,
        truncated,
        errored,
        cap_hit,
        raw_read,
        denials,
    }
}

/// One pipe's output, whether the cap threw any of it away, whether decoding was lossy, and
/// whether the stream ended before it was fully drained (a read error or the collect deadline).
struct Collected {
    text: String,
    truncated: bool,
    lossy: bool,
    incomplete: bool,
}

/// Take what a pipe has produced, waiting until EOF or `deadline`, whichever comes first.
///
/// CLI output is normally UTF-8, but a stray non-UTF-8 byte in a diagnostic must not lose
/// us the whole message, so decoding is lossy.
fn collect(drain: &Drain, deadline: Instant) -> Collected {
    while !drain.done.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    // The stream is incomplete if the reader hit a pipe error, or if we gave up waiting before it
    // reached EOF -- either way the buffer may be a partial prefix, which a byte-fidelity consumer
    // (the Perforce capture) must not parse as a whole document.
    let incomplete = drain.errored.load(Ordering::SeqCst) || !drain.done.load(Ordering::SeqCst);
    let buffer = drain.buffer.lock().unwrap_or_else(|e| e.into_inner());
    // Whether decoding replaced any byte: valid UTF-8 decodes losslessly, anything else does
    // not. Recorded so a caller that needs byte-fidelity (the Perforce fingerprint) can tell.
    let lossy = std::str::from_utf8(&buffer).is_err();
    Collected {
        text: String::from_utf8_lossy(&buffer).into_owned(),
        truncated: drain.truncated.load(Ordering::SeqCst),
        lossy,
        incomplete,
    }
}

/// The failure to report when output was capped, if it was.
///
/// Checked ahead of `EMPTY_REVIEW` by both adapters. Truncation makes every downstream
/// diagnosis unreliable -- a JSON document cut in half parses as nothing at all -- so the
/// cap has to be named rather than left to surface as "the CLI wrote nothing", which is
/// the opposite of what happened and points the caller at a useless retry.
pub fn truncation_failure(spec: &ReviewerSpec, out: &RunOutcome) -> Option<Failure> {
    // Gated on stdout alone. A run whose stderr flooded but whose stdout is simply empty
    // failed for some other reason, and reporting it as truncation would tell the caller
    // not to retry when retrying is exactly right. `stdout_incomplete` (a partial prefix from a
    // pipe error or a drain-deadline expiry) is treated the same way: a review parsed from a
    // truncated transcript is as unreliable as one from a capped one, and the Codex JSONL
    // fallback would otherwise return an earlier agent message as the review.
    if out.stdout_truncated {
        Some(errors::output_truncated(
            spec.reviewer.as_str(),
            MAX_OUTPUT_BYTES / (1024 * 1024),
            out.diagnostics(),
        ))
    } else if out.stdout_incomplete {
        // A partial prefix that did not hit the size cap: a distinct diagnostic, since the
        // truncation message would wrongly claim the CLI exceeded the cap.
        Some(errors::output_incomplete(
            spec.reviewer.as_str(),
            out.diagnostics(),
        ))
    } else {
        None
    }
}

/// Turn a non-success run into the right `Failure`. `spec` is the *active* entry that ran,
/// not the primary, so a fallback's failure names the reviewer that actually produced it.
pub fn failure_for(cfg: &Config, spec: &ReviewerSpec, out: &RunOutcome) -> Failure {
    let reviewer = spec.reviewer.as_str();
    if out.cancelled {
        return errors::cancelled();
    }
    // The policy fail-fast (issue #68). Distinct terminal code from TIMEOUT: nothing timed out, the
    // reviewer was blocked and made no progress, and the remedy differs. Mutually exclusive with the
    // other flags by construction (the poll loop checks cancel/timeout/cap first), so its position
    // here is not load-bearing, but it is placed above the timeout for clarity.
    if out.policy_stalled {
        return errors::policy_blocked(
            reviewer,
            // The stream-wide count carried on the outcome, not a recount of the retained stderr:
            // it is exact even when refusals landed past the retention cap (issue #68 gate f3), so
            // it is never reported as a floor.
            out.policy_denials,
            false,
            cfg.max_policy_idle.as_secs(),
            out.diagnostics(),
        );
    }
    if out.timed_out {
        if spec.reviewer == ReviewerKind::Codex {
            let policy_denials = codex::policy_denial_count(&out.stderr);
            if policy_denials > 0 {
                return errors::timed_out_after_policy_denials(
                    reviewer,
                    cfg.timeout.as_secs(),
                    policy_denials,
                    // A capped stderr dropped later refusals, so the count is a floor.
                    out.stderr_truncated,
                    out.diagnostics(),
                );
            }
        }
        return errors::timed_out(reviewer, cfg.timeout.as_secs(), out.diagnostics());
    }
    errors::classify(
        reviewer,
        &spec.model,
        &spec.effort,
        out.exit,
        &out.diagnostics(),
        &out.diagnostics(),
    )
}

/// Path for a CLI's final-message file. Cleaned up by the caller.
///
/// The directory is `<state_dir>/tmp`, and the reviewer CLI writes this file. A reparse point at
/// that directory would redirect the write anywhere, the reviewed repository included, and no other
/// check looks at it (issue #168), so it is refused. Checked on the directory itself, never on a
/// canonicalized path, which would resolve straight through the junction. `create_dir_all` follows
/// an existing junction, so the check runs after it.
pub fn tmp_file(cfg: &Config, tmp_id: &str, name: &str) -> std::io::Result<PathBuf> {
    let dir = cfg.tmp_dir();
    // A junction *above* it (a state directory junctioned into the repository) leaves `tmp` an
    // ordinary directory that is physically inside the reviewed tree. What matters is where the
    // write lands, so judge the physical location, junctions followed, against the reviewed root and
    // every declared companion. A junctioned state directory elsewhere stays legitimate. Judged
    // before anything is created: `state_dir_is_outside` resolves a path that does not exist yet
    // through its nearest existing ancestor, so a refused location gets no `tmp` directory either.
    let outside = crate::worktree::state_dir_is_outside(&dir, &cfg.cwd)
        && cfg
            .declared_companions
            .iter()
            .all(|c| crate::worktree::state_dir_is_outside(&dir, &c.root));
    if !outside {
        return Err(std::io::Error::other(format!(
            "the reviewer temp directory {} is physically inside a reviewed repository; refusing \
             to write there. Point --state-dir at a directory outside every reviewed repository.",
            dir.display()
        )));
    }
    std::fs::create_dir_all(&dir)?;
    let metadata = std::fs::symlink_metadata(&dir)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::other(format!(
                "the reviewer temp directory {} is a reparse point (junction or symlink); \
                 refusing to write through it. Remove it so it can be recreated as a plain \
                 directory.",
                dir.display()
            )));
        }
    }
    if !metadata.is_dir() {
        return Err(std::io::Error::other(format!(
            "the reviewer temp directory {} is not a directory",
            dir.display()
        )));
    }
    Ok(dir.join(format!("{tmp_id}-{name}")))
}

#[cfg(test)]
mod session_id_tests {
    use super::normalize_session_id;

    #[test]
    fn empty_or_whitespace_session_ids_normalize_to_absent() {
        // A real id is trimmed and kept.
        assert_eq!(
            normalize_session_id(Some("  abc-123  ".to_string())),
            Some("abc-123".to_string())
        );
        // Empty and all-whitespace ids are not usable handles: collapse to absent so the record
        // path never persists a blank id and advertises a doomed resume.
        assert_eq!(normalize_session_id(Some(String::new())), None);
        assert_eq!(normalize_session_id(Some("   ".to_string())), None);
        assert_eq!(normalize_session_id(Some("\t\n".to_string())), None);
        // Absent stays absent.
        assert_eq!(normalize_session_id(None), None);
    }
}

#[cfg(test)]
mod headroom_tests {
    use super::*;

    #[test]
    fn unknown_always_clears() {
        assert!(Headroom::Unknown.clears(&UsageMinimum::Remaining(90)));
        assert!(Headroom::Unknown.clears(&UsageMinimum::Status(HeadroomLevel::Ample)));
    }

    #[test]
    fn fraction_clears_at_or_above_the_minimum() {
        let h = Headroom::Fraction {
            remaining_pct: 17.0,
            resets_at: None,
        };
        assert!(h.clears(&UsageMinimum::Remaining(10)));
        assert!(h.clears(&UsageMinimum::Remaining(17)));
        assert!(!h.clears(&UsageMinimum::Remaining(18)));
        assert!(h.clears(&UsageMinimum::None));
    }

    #[test]
    fn level_ranks_ample_highest_not_by_declaration_order() {
        // The load-bearing check: an accidental derived Ord would rank Ample lowest.
        assert!(HeadroomLevel::Ample.rank() > HeadroomLevel::Warning.rank());
        assert!(HeadroomLevel::Warning.rank() > HeadroomLevel::Exhausted.rank());

        let ample = Headroom::Level {
            level: HeadroomLevel::Ample,
            resets_at: None,
        };
        let warning = Headroom::Level {
            level: HeadroomLevel::Warning,
            resets_at: None,
        };
        let rejected = Headroom::Level {
            level: HeadroomLevel::Exhausted,
            resets_at: None,
        };
        // min=ample: only ample clears.
        assert!(ample.clears(&UsageMinimum::Status(HeadroomLevel::Ample)));
        assert!(!warning.clears(&UsageMinimum::Status(HeadroomLevel::Ample)));
        assert!(!rejected.clears(&UsageMinimum::Status(HeadroomLevel::Ample)));
        // min=warning: ample and warning clear, rejected does not.
        assert!(ample.clears(&UsageMinimum::Status(HeadroomLevel::Warning)));
        assert!(warning.clears(&UsageMinimum::Status(HeadroomLevel::Warning)));
        assert!(!rejected.clears(&UsageMinimum::Status(HeadroomLevel::Warning)));
    }

    #[test]
    fn status_strings_map_and_unknown_is_none() {
        assert_eq!(
            HeadroomLevel::from_status("allowed"),
            Some(HeadroomLevel::Ample)
        );
        assert_eq!(
            HeadroomLevel::from_status("allowed_warning"),
            Some(HeadroomLevel::Warning)
        );
        assert_eq!(
            HeadroomLevel::from_status("rejected"),
            Some(HeadroomLevel::Exhausted)
        );
        assert_eq!(HeadroomLevel::from_status("some_new_state"), None);
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    fn drained(bytes: Vec<u8>) -> Collected {
        let drain = drain(
            std::io::Cursor::new(bytes),
            StdoutLimits::default_retain(),
            false,
        );
        collect(&drain, Instant::now() + Duration::from_secs(5))
    }

    #[test]
    fn output_under_the_cap_is_kept_whole_and_not_flagged() {
        let collected = drained(b"a normal transcript".to_vec());
        assert_eq!(collected.text, "a normal transcript");
        assert!(!collected.truncated);
    }

    #[test]
    fn armed_cap_hit_is_visible_after_collect_even_on_natural_eof() {
        // Regression for the f10 propagation race: a finite stream (EOF, like a child that exits
        // right after overrunning) that exceeds the byte bound must have `cap_hit` observable
        // once `collect` has waited for the reader. `collect` blocks on the reader's `done`, and
        // the reader sets `cap_hit` before `done`, so reading it after `collect` is race-free.
        let limits = StdoutLimits {
            max_bytes: 16,
            max_lines: usize::MAX,
            terminate_at_cap: true,
        };
        let bytes_drain = drain(std::io::Cursor::new(vec![b'x'; 64]), limits, false);
        let _ = collect(&bytes_drain, Instant::now() + Duration::from_secs(5));
        assert_eq!(bytes_drain.cap_hit(), Some(StreamCapKind::Bytes));

        // The line bound likewise, and a stream exactly at neither bound is not flagged.
        let line_limits = StdoutLimits {
            max_bytes: usize::MAX,
            max_lines: 3,
            terminate_at_cap: true,
        };
        let d = drain(
            std::io::Cursor::new(b"a\nb\nc\nd\ne\n".to_vec()),
            line_limits,
            false,
        );
        let _ = collect(&d, Instant::now() + Duration::from_secs(5));
        assert_eq!(d.cap_hit(), Some(StreamCapKind::Lines));

        let ok = drain(
            std::io::Cursor::new(b"a\nb\n".to_vec()),
            StdoutLimits {
                max_bytes: 1024,
                max_lines: 10,
                terminate_at_cap: true,
            },
            false,
        );
        let _ = collect(&ok, Instant::now() + Duration::from_secs(5));
        assert_eq!(ok.cap_hit(), None);
    }

    #[test]
    fn a_failed_spawn_reports_child_never_started() {
        // A command that cannot launch never creates a child, so `run_observed` returns
        // `RunError::Spawn` and `child_never_started()` is true. That is the signal the worker uses
        // to safely clear a resumed session's findings marker after a pre-launch failure: with no
        // child, the reviewer conversation could not have advanced, so the ledger is not stale.
        let cmd = std::process::Command::new("cross-review-no-such-binary-9c3f1a2b");
        let result = run_observed(
            cmd,
            "",
            Duration::from_secs(5),
            &std::sync::atomic::AtomicBool::new(false),
            StdoutLimits::default_retain(),
            None,
            |_| {},
        );
        match result {
            Ok(_) => panic!("spawn of a missing binary must fail"),
            Err(e) => {
                assert!(e.child_never_started());
                assert!(matches!(e, RunError::Spawn(_)));
            }
        }
    }

    #[test]
    fn code_paste_login_accepts_a_callback_exit_before_any_url() {
        // f1: a browser-callback (code-less) Claude login completes on its own and exits without ever
        // printing a URL — phase 1 must treat exit 0 as SUCCESS, not reject it for lack of a URL (the
        // callback-success contract). Modeled with a child that exits 0 immediately and prints nothing,
        // so phase 1 never reaches the code page.
        let scratch = std::env::temp_dir().join(format!("cr-cp-ok-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let mut cmd = Command::new("cmd");
        cmd.args(["/c", "exit", "0"]);
        let outcome = run_login_code_paste(
            cmd,
            &scratch,
            Duration::from_secs(20),
            &std::sync::atomic::AtomicBool::new(false),
        );
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(outcome.success, "callback exit 0 must succeed: {outcome:?}");
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.uncontained && !outcome.timed_out && !outcome.cancelled);
    }

    #[test]
    fn code_paste_login_rejects_a_nonzero_exit_before_any_url() {
        // The complement: a login that exits non-zero without a URL is a failure, never a false success.
        let scratch = std::env::temp_dir().join(format!("cr-cp-fail-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let mut cmd = Command::new("cmd");
        cmd.args(["/c", "exit", "3"]);
        let outcome = run_login_code_paste(
            cmd,
            &scratch,
            Duration::from_secs(20),
            &std::sync::atomic::AtomicBool::new(false),
        );
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(
            !outcome.success,
            "a non-zero exit must not succeed: {outcome:?}"
        );
        assert_eq!(outcome.exit, Some(3));
    }

    #[test]
    fn output_over_the_cap_is_bounded_and_flagged() {
        // Collection was bounded in time but not in size, so a reviewer emitting output
        // continuously was held in memory until it stopped.
        let collected = drained(vec![b'x'; MAX_OUTPUT_BYTES + 4096]);
        assert_eq!(collected.text.len(), MAX_OUTPUT_BYTES);
        assert!(collected.truncated);
    }

    #[test]
    fn valid_utf8_is_not_flagged_lossy_but_invalid_bytes_are() {
        // The Perforce fingerprint keys off this: text that decoded cleanly can be trusted as
        // byte-faithful, text that needed replacement cannot.
        assert!(!drained("clean utf-8 café".as_bytes().to_vec()).lossy);
        // A lone 0xFF is not valid UTF-8, so decoding replaces it.
        let lossy = drained(vec![b'o', b'k', 0xFF, b'!']);
        assert!(lossy.lossy);
        assert!(lossy.text.contains('\u{FFFD}'));
    }

    /// A reader that records how many bytes were actually taken from it.
    struct Counting {
        remaining: usize,
        taken: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl std::io::Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.remaining);
            self.remaining -= n;
            self.taken.fetch_add(n, Ordering::SeqCst);
            buf[..n].fill(b'x');
            Ok(n)
        }
    }

    #[test]
    fn the_whole_pipe_is_still_consumed_after_the_cap() {
        // The reader must keep reading and discard, not stop: a reader that stopped would
        // fill the pipe and block the child for ever, trading unbounded memory for a hung
        // review.
        //
        // Asserted by counting bytes taken from the source, not by checking `done`. `done`
        // is set whenever the read loop exits, so it is also set by a `break` at the cap --
        // which is precisely the regression this test exists to catch, and which it would
        // therefore have passed.
        let source = MAX_OUTPUT_BYTES * 2;
        let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let drain = drain(
            Counting {
                remaining: source,
                taken: Arc::clone(&taken),
            },
            StdoutLimits::default_retain(),
            false,
        );
        let collected = collect(&drain, Instant::now() + Duration::from_secs(10));

        assert!(collected.truncated);
        assert_eq!(
            collected.text.len(),
            MAX_OUTPUT_BYTES,
            "buffer exceeded the cap"
        );
        assert_eq!(
            taken.load(Ordering::SeqCst),
            source,
            "the reader stopped at the cap instead of draining the pipe"
        );
    }

    #[test]
    fn a_cap_hit_on_either_stream_is_stated_before_the_evidence() {
        // Everything after it is evidence of unknown completeness, and a reader who
        // learns that afterwards has already drawn conclusions from it.
        let out = RunOutcome {
            stdout: "partial".into(),
            stderr: "boom".into(),
            exit: Some(1),
            success: false,
            timed_out: false,
            cancelled: false,
            policy_stalled: false,
            policy_denials: 0,
            stdout_truncated: true,
            stderr_truncated: false,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        };
        let diagnostics = out.diagnostics();
        assert!(diagnostics.starts_with("[cross-review:"), "{diagnostics}");
        assert!(diagnostics.contains("truncated"), "{diagnostics}");

        let intact = RunOutcome {
            stdout_truncated: false,
            stderr_truncated: false,
            ..out
        };
        assert!(!intact.diagnostics().contains("truncated"));
    }

    #[test]
    fn truncation_is_reported_under_its_own_code_not_as_an_empty_review() {
        // An empty review means the CLI wrote nothing and retrying is reasonable. A
        // truncated one means it wrote far too much, and retrying does the same again.
        let cfg = Config::from_args(&[
            "--reviewer".to_string(),
            "claude".to_string(),
            "--level".to_string(),
            "standard:claude-opus-5-5:medium".to_string(),
        ])
        .expect("config");
        let out = RunOutcome {
            stdout: "{\"result\": \"half a doc".into(),
            stderr: String::new(),
            exit: Some(0),
            success: true,
            timed_out: false,
            cancelled: false,
            policy_stalled: false,
            policy_denials: 0,
            stdout_truncated: true,
            stderr_truncated: false,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        };
        let failure = truncation_failure(cfg.primary(), &out).expect("a truncation failure");
        assert_eq!(failure.code, "OUTPUT_TRUNCATED");

        let intact = RunOutcome {
            stdout_truncated: false,
            stderr_truncated: false,
            ..out
        };
        assert!(truncation_failure(cfg.primary(), &intact).is_none());
    }

    #[test]
    fn a_codex_timeout_with_policy_denials_explains_the_likely_stall() {
        let cfg = Config::from_args(&[
            "--reviewer".to_string(),
            "codex".to_string(),
            "--level".to_string(),
            "standard:gpt-6-luna:max".to_string(),
        ])
        .expect("config");
        let out = RunOutcome {
            stdout: String::new(),
            stderr: concat!(
                "ERROR codex_core::tools::router: error=`git grep foo` rejected: blocked by policy\n",
                "ERROR codex_core::tools::router: error=`git ls-files` rejected: blocked by policy\n",
            )
            .to_string(),
            exit: None,
            success: false,
            timed_out: true,
            cancelled: false,
            policy_stalled: false,
            policy_denials: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        };

        let failure = failure_for(&cfg, cfg.primary(), &out);
        assert_eq!(failure.code, "TIMEOUT");
        assert!(failure.summary.contains("refused 2 shell command(s)"));
        assert!(failure
            .remediation
            .contains("non-interactive command-policy refusals"));
        assert!(failure.detail.unwrap_or_default().contains("git grep foo"));

        // With a capped stderr the two counted refusals are only the ones that survived, so
        // the summary must report the count as a floor rather than as the exact total.
        let capped = RunOutcome {
            stderr_truncated: true,
            ..out
        };
        let failure = failure_for(&cfg, cfg.primary(), &capped);
        assert_eq!(failure.code, "TIMEOUT");
        assert!(
            failure
                .summary
                .contains("refused at least 2 shell command(s)"),
            "{}",
            failure.summary
        );
    }

    // ---- issue #68: policy fail-fast ----

    #[test]
    fn denials_are_counted_across_the_whole_stream_past_the_retention_cap() {
        // Retention caps at 64 bytes, but the refusals appear only after far more filler than that.
        // The streaming counter must still see all four (issue #68 gate f2), and a split across
        // read chunks must not lose one.
        let mut data = Vec::new();
        for _ in 0..50 {
            data.extend_from_slice(b"filler line well past the retention cap\n");
        }
        for _ in 0..4 {
            data.extend_from_slice(b"router: error=`x` rejected: blocked by policy\n");
        }
        let limits = StdoutLimits {
            max_bytes: 64,
            max_lines: usize::MAX,
            terminate_at_cap: false,
        };
        let d = drain(std::io::Cursor::new(data), limits, true);
        let collected = collect(&d, Instant::now() + Duration::from_secs(5));
        assert!(
            collected.truncated,
            "retention should have capped the buffer"
        );
        assert_eq!(d.denial_count(), 4, "all refusals counted despite the cap");

        // A drain not asked to count reports zero even when refusals are present.
        let mut plain = Vec::new();
        for _ in 0..4 {
            plain.extend_from_slice(b"rejected: blocked by policy\n");
        }
        let d2 = drain(
            std::io::Cursor::new(plain),
            StdoutLimits::default_retain(),
            false,
        );
        let _ = collect(&d2, Instant::now() + Duration::from_secs(5));
        assert_eq!(d2.denial_count(), 0);
    }

    #[test]
    fn a_policy_stalled_outcome_routes_to_policy_blocked_not_timeout() {
        let cfg = Config::from_args(&[
            "--reviewer".into(),
            "codex".into(),
            "--level".into(),
            "standard:gpt-6-luna:max".into(),
        ])
        .expect("cfg");
        // The exact count is carried on the outcome (policy_denials), not recomputed from stderr.
        // Here the retained stderr shows only one refusal and is even flagged truncated, but the
        // stream-wide count was 5 -- the diagnostic must report 5, exactly, not "at least 1" or
        // "at least 5" (issue #68 gate f3).
        let out = RunOutcome {
            stdout: String::new(),
            stderr: "router: error=`a` rejected: blocked by policy\n".to_string(),
            exit: None,
            success: false,
            timed_out: false,
            cancelled: false,
            policy_stalled: true,
            policy_denials: 5,
            stdout_truncated: false,
            stderr_truncated: true,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        };
        let failure = failure_for(&cfg, cfg.primary(), &out);
        assert_eq!(failure.code, "POLICY_BLOCKED");
        assert!(
            failure.summary.contains("refused 5 shell command(s)"),
            "{}",
            failure.summary
        );
        assert!(
            !failure.summary.contains("at least"),
            "the stream-wide count is exact, never a floor: {}",
            failure.summary
        );
        // Steers at the evidence tools, and never at an allow-rule (plan f3 / gate f2 remediation).
        assert!(failure.remediation.contains("repository evidence tools"));
        assert!(!failure
            .remediation
            .to_ascii_lowercase()
            .contains("allow rule"));

        // Cancellation outranks a policy stall at the routing layer too.
        let cancelled = RunOutcome {
            cancelled: true,
            ..out
        };
        assert_eq!(
            failure_for(&cfg, cfg.primary(), &cancelled).code,
            "CANCELLED"
        );
    }

    #[test]
    fn policy_stall_is_armed_only_for_codex_and_only_when_enabled() {
        // Codex with the default threshold: armed.
        let codex = Config::from_args(&[
            "--reviewer".into(),
            "codex".into(),
            "--level".into(),
            "standard:gpt-6-luna:max".into(),
        ])
        .expect("cfg");
        assert!(PolicyStall::for_run(&codex, codex.primary()).is_some());
        // Codex with the fail-fast disabled: off.
        let disabled = Config::from_args(&[
            "--reviewer".into(),
            "codex".into(),
            "--level".into(),
            "standard:gpt-6-luna:max".into(),
            "--max-policy-denials".into(),
            "0".into(),
        ])
        .expect("cfg");
        assert!(PolicyStall::for_run(&disabled, disabled.primary()).is_none());
        // Claude has no command router, so it is never armed even at the default threshold.
        let claude = Config::from_args(&[
            "--reviewer".into(),
            "claude".into(),
            "--level".into(),
            "standard:claude-opus-5-5:medium".into(),
        ])
        .expect("cfg");
        assert!(PolicyStall::for_run(&claude, claude.primary()).is_none());
    }

    // Short windows so the fail-fast fires within the test rather than the 300s default.
    fn stall(max_denials: usize, idle_ms: u64) -> PolicyStall {
        PolicyStall {
            max_denials,
            idle: Duration::from_millis(idle_ms),
        }
    }

    fn powershell(script: &str) -> Command {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-Command", script]);
        cmd
    }

    #[test]
    fn a_silent_codex_turn_past_the_denial_threshold_fails_fast() {
        // Four refusals on stderr, no stdout, then a long sleep: the loop must terminate it as
        // policy_stalled long before the sleep ends, rather than waiting out the timeout.
        let cmd = powershell(
            "1..4 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             Start-Sleep -Seconds 30",
        );
        let start = Instant::now();
        let out = run_observed(
            cmd,
            "",
            Duration::from_secs(120),
            &AtomicBool::new(false),
            StdoutLimits::default_retain(),
            Some(stall(4, 500)),
            |_| {},
        )
        .expect("observe");
        assert!(out.policy_stalled, "should fail fast: {out:?}");
        assert!(!out.timed_out && !out.cancelled && !out.success);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "must not wait out the child"
        );
    }

    #[test]
    fn below_the_denial_threshold_is_not_policy_killed() {
        // Silent, but only three refusals -- under the threshold, so the loop leaves it to exit.
        let cmd = powershell(
            "1..3 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             Start-Sleep -Seconds 2",
        );
        let out = run_observed(
            cmd,
            "",
            Duration::from_secs(120),
            &AtomicBool::new(false),
            StdoutLimits::default_retain(),
            Some(stall(4, 300)),
            |_| {},
        )
        .expect("observe");
        assert!(!out.policy_stalled, "3 < 4 denials must not trip: {out:?}");
        assert!(out.success);
    }

    #[test]
    fn stdout_progress_prevents_the_policy_kill() {
        // Four refusals, but stdout keeps advancing with gaps well under the idle window, so the
        // turn is making progress and must never be killed on this path. Emit the first stdout byte
        // immediately (before the refusals) and use a window generously larger than process startup
        // — this test spawns a real PowerShell, and under parallel test load its cold start plus
        // first write can be seconds, so a launch-relative window that is too tight is flaky (it
        // was 500ms and failed in CI). The window (4s) comfortably exceeds startup, while the run
        // (30 ticks × 200ms ≈ 6s) exceeds the window, so survival genuinely proves that advancing
        // stdout keeps resetting the idle timer rather than the run merely being short.
        let cmd = powershell(
            "Write-Output start; \
             1..4 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             1..30 | % { Write-Output ('tick' + $_); Start-Sleep -Milliseconds 200 }",
        );
        let out = run_observed(
            cmd,
            "",
            Duration::from_secs(120),
            &AtomicBool::new(false),
            StdoutLimits::default_retain(),
            Some(stall(4, 4000)),
            |_| {},
        )
        .expect("observe");
        assert!(
            !out.policy_stalled,
            "advancing stdout must not be killed: {out:?}"
        );
        assert!(out.success);
    }

    #[test]
    fn cancellation_outranks_the_policy_kill_in_the_loop() {
        let cmd = powershell(
            "1..4 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             Start-Sleep -Seconds 30",
        );
        let out = run_observed(
            cmd,
            "",
            Duration::from_secs(120),
            &AtomicBool::new(true),
            StdoutLimits::default_retain(),
            Some(stall(4, 500)),
            |_| {},
        )
        .expect("observe");
        assert!(
            out.cancelled && !out.policy_stalled,
            "cancel must win: {out:?}"
        );
    }

    #[test]
    fn timeout_outranks_the_policy_kill_when_the_deadline_is_shorter() {
        // A denial-laden turn that reaches the hard deadline before the idle window is a TIMEOUT,
        // not POLICY_BLOCKED: the deadline is checked ahead of the policy stall at the same instant.
        let cmd = powershell(
            "1..4 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             Start-Sleep -Seconds 30",
        );
        let out = run_observed(
            cmd,
            "",
            Duration::from_millis(400),
            &AtomicBool::new(false),
            StdoutLimits::default_retain(),
            Some(stall(4, 10_000)),
            |_| {},
        )
        .expect("observe");
        assert!(
            out.timed_out && !out.policy_stalled,
            "timeout must win: {out:?}"
        );
    }

    #[test]
    fn an_unarmed_run_never_policy_stalls() {
        // `None` (every non-Codex or disabled run) leaves the loop's behaviour exactly as before:
        // four refusals and silence do not terminate it.
        let cmd = powershell(
            "1..4 | % { [Console]::Error.WriteLine('rejected: blocked by policy') }; \
             Start-Sleep -Seconds 2",
        );
        let out = run_observed(
            cmd,
            "",
            Duration::from_secs(120),
            &AtomicBool::new(false),
            StdoutLimits::default_retain(),
            None,
            |_| {},
        )
        .expect("observe");
        assert!(!out.policy_stalled && out.success);
    }
}

#[cfg(test)]
mod controlled_env_tests {
    use super::*;

    fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn controlled_env_sets_the_home_and_drops_provider_variables() {
        let mut cmd = Command::new("x");
        // Provider-auth variables explicitly present before the controlled env must be gone after —
        // `env_clear` wipes the whole map, including prior explicit sets, so nothing inherited can
        // override the profile OAuth.
        cmd.env("ANTHROPIC_API_KEY", "secret");
        cmd.env("OPENAI_API_KEY", "secret");
        cmd.env("CODEX_ACCESS_TOKEN", "secret");
        apply_controlled_env(&mut cmd, "CODEX_HOME", Path::new(r"C:\profiles\codex\work"));

        let envs = envs(&cmd);
        assert!(
            envs.iter()
                .any(|(k, v)| k == "CODEX_HOME" && v.as_deref() == Some(r"C:\profiles\codex\work")),
            "home var must be set to the profile home: {envs:?}"
        );
        // No provider-auth variable survives, by exact name or by shape.
        for (k, _) in &envs {
            assert!(
                !k.contains("API_KEY") && !k.contains("ACCESS_TOKEN") && !k.contains("OAUTH_TOKEN"),
                "provider-auth variable leaked into the controlled env: {k}"
            );
        }
        // Every remaining key is on the allowlist or is the home var itself — nothing else leaks.
        for (k, _) in &envs {
            assert!(
                k == "CODEX_HOME" || CONTROLLED_ENV_ALLOWLIST.contains(&k.as_str()),
                "unexpected key in controlled env: {k}"
            );
        }
    }

    #[test]
    fn assert_profile_identity_requires_subscription_and_matching_account() {
        let sub = ResolvedIdentity {
            account: "acct-1".to_string(),
            method: AuthMethod::Subscription,
        };
        assert!(assert_profile_identity("codex", &sub, "acct-1").is_ok());
        // A different account refuses.
        let e = assert_profile_identity("codex", &sub, "acct-2").unwrap_err();
        assert_eq!(e.code, "PROFILE_IDENTITY_MISMATCH");
        // A non-subscription method refuses even with a matching account.
        let apikey = ResolvedIdentity {
            account: "acct-1".to_string(),
            method: AuthMethod::Other,
        };
        let e = assert_profile_identity("codex", &apikey, "acct-1").unwrap_err();
        assert_eq!(e.code, "PROFILE_IDENTITY_MISMATCH");
    }

    #[test]
    fn the_allowlist_carries_no_provider_auth_variable() {
        for key in CONTROLLED_ENV_ALLOWLIST {
            assert!(
                !key.contains("API_KEY")
                    && !key.contains("ACCESS_TOKEN")
                    && !key.contains("OAUTH")
                    && !key.starts_with("ANTHROPIC")
                    && !key.starts_with("OPENAI")
                    && !key.starts_with("CODEX")
                    && !key.starts_with("CLAUDE"),
                "the controlled-env allowlist must not carry a provider/auth variable: {key}"
            );
        }
    }

    #[test]
    fn run_login_reports_success_and_failure_exit_codes() {
        let scratch = std::env::temp_dir();
        // A "login" that exits 0 succeeds and reports its code.
        let mut ok = Command::new("cmd.exe");
        ok.args(["/C", "exit 0"]);
        let out = run_login(
            ok,
            &scratch,
            Duration::from_secs(20),
            &AtomicBool::new(false),
        );
        assert!(out.success && out.exit == Some(0) && !out.timed_out && !out.cancelled);

        // A non-zero exit is a failed login, not a success.
        let mut bad = Command::new("cmd.exe");
        bad.args(["/C", "exit 3"]);
        let out = run_login(
            bad,
            &scratch,
            Duration::from_secs(20),
            &AtomicBool::new(false),
        );
        assert!(!out.success && out.exit == Some(3));
    }

    #[test]
    fn extract_https_url_finds_a_complete_url_only() {
        // A complete URL followed by a delimiter is extracted; a still-being-written prefix is not.
        let claude = "Opening browser to sign in…\nIf the browser didn't open, visit: \
                      https://claude.com/cai/oauth/authorize?code=true&state=abc\nPaste code here > ";
        assert_eq!(
            extract_https_url(claude).as_deref(),
            Some("https://claude.com/cai/oauth/authorize?code=true&state=abc")
        );
        // No delimiter yet (URL may still be streaming) -> None.
        assert_eq!(
            extract_https_url("visit: https://claude.com/cai/oauth"),
            None
        );
        // No URL at all.
        assert_eq!(extract_https_url("Opening browser to sign in…\n"), None);
    }

    #[test]
    fn run_login_honours_cancellation() {
        // A pre-cancelled run terminates the child promptly and reports cancelled, never success.
        let scratch = std::env::temp_dir();
        let mut slow = Command::new("cmd.exe");
        // ping is a portable ~29s sleep; the runner must not wait it out once cancel is set. A generous
        // bound (well under the child's own runtime) proves the short-circuit without flaking under
        // heavy parallel test load, where terminate+quiesce can add a couple of seconds.
        slow.args(["/C", "ping -n 30 127.0.0.1"]);
        let cancel = AtomicBool::new(true);
        let start = Instant::now();
        let out = run_login(slow, &scratch, Duration::from_secs(120), &cancel);
        assert!(out.cancelled && !out.success);
        // A normally-terminable child is proven contained (terminate accepted + job quiesced), so the
        // caller may clean up staging rather than leaking it. (The `uncontained == true` path requires
        // an OS terminate failure / non-quiescence, which is impractical to force in a unit test.)
        assert!(
            !out.uncontained,
            "a killable login child must be reported contained"
        );
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "a cancelled login must not wait out the child"
        );
    }
}
