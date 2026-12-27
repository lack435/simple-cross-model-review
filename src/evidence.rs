//! Read-only repository evidence service for isolated Codex reviewers.
//!
//! The hidden server mode constructs no [`crate::tools::App`] and exposes no review or
//! process-execution tool. Repository-derived model input is data to this module, never an
//! argv fragment or shell command.

mod core;
pub mod generated;
mod git;
mod perforce;

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const SERVER_FLAG: &str = "--evidence-server";
pub const SERVER_NAME: &str = "cross_review_evidence";
/// Prefix on an in-band tool error produced by this evidence server. Claude Code's `stream-json`
/// flattens an MCP tool result to text plus `is_error`, dropping the structured error code. The
/// parent needs to distinguish a service answer such as `not_found` from an MCP transport failure,
/// so the text carries this unambiguous origin marker as well as the existing structured content.
pub const TOOL_ERROR_MARKER: &str = "cross-review-evidence-error";
/// Bumped to 2 by issue #86: `drifted` and the two stamps became nullable, and `repository_scope`
/// gained `drift_unavailable` and `scan_scope`. There is no migration to write — one binary writes
/// and reads the bundle within one process tree, and the file is deleted when the review ends — so
/// this is the reviewer-visible declaration that the contract changed, not a compatibility switch.
///
/// Bumped to 3 by the retire-capture-modes work: a live `repository_diff` tool was added, and
/// (once wired) the bundle stops carrying a pre-rendered `change`, so the reviewer-visible tool set
/// and delivery contract both changed.
pub const SCHEMA_VERSION: u32 = 3;
/// Ceiling on the *JSON-escaped* bytes served per page for a reviewer whose MCP client caps
/// tool-result size. Claude Code truncates or diverts an MCP tool result past ~25k tokens
/// (`MAX_MCP_OUTPUT_TOKENS`) — a single `repository_diff` page above that is saved to a file the
/// shell-less reviewer cannot read, so the change never reaches the model and the review fails
/// `EVIDENCE_UNAVAILABLE` (issue #114). The bound is on the *encoded* content the client actually
/// receives, not the raw text, so an escape-heavy diff cannot slip past it. It governs the text
/// pages (`repository_diff`/`repository_change`/`repository_revision`) and the `repository_read`
/// window. Codex has its own, larger ceiling. Set well under the observed
/// boundary (~45 KiB encoded) to leave margin for the surrounding response envelope.
pub const CLAUDE_PAGE_BYTES_CEILING: u32 = 24 * 1024;
/// The same ceiling for Codex, which cuts the middle out of a tool result before its model sees it.
/// Observed on codex-cli 0.180.0: a 192 KiB page reached the model as about 41,000 characters around
/// `...N tokens truncated...`, while the serve record said the page was served, so an approval could
/// rest on a change the model mostly never saw (issue #240). Under that size with room for the
/// envelope the model prints with the page.
pub const CODEX_PAGE_BYTES_CEILING: u32 = 32 * 1024;
/// The MCP client-side per-`tools/call` ceiling we hand Codex (`tool_timeout_sec`). This is the
/// single source of truth for that ceiling: the reviewer config (`src/reviewer/codex.rs`) emits
/// it, and the evidence read watchdog (`src/evidence/core.rs`) derives its budget from it with a
/// compile-time margin, so the two can never drift into inversion (issue #61, finding f4).
pub const CODEX_TOOL_TIMEOUT_SECS: u64 = 30;
const PROTOCOL: &str = "2025-06-18";
/// Largest captured change a bundle carries. A Perforce capture's own caps allow about 2.1 MB of
/// diff, added-file and generated text; the rest is for its file listings, which are not capped (20
/// changelists of 1,000 files are roughly 4-8 MB).
const MAX_CHANGE_BYTES: usize = 16 * 1024 * 1024;
/// The bundle file is JSON, so this leaves room for escaping the change.
const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BUNDLE_FILES: usize = 256;
const STALE_BUNDLE_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub const TOOLS: [&str; 8] = [
    "repository_scope",
    "repository_list",
    "repository_search",
    "repository_read",
    "repository_change",
    "repository_history",
    "repository_revision",
    "repository_diff",
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VcsKind {
    Git,
    Perforce,
}

impl From<crate::config::Vcs> for VcsKind {
    fn from(value: crate::config::Vcs) -> Self {
        match value {
            crate::config::Vcs::Git => Self::Git,
            crate::config::Vcs::Perforce => Self::Perforce,
        }
    }
}

/// The reviewed checkout's effective `core.autocrlf` (issue #135). The service's Git runner
/// disables system and global config for isolation, which also hid this one setting -- and Git for
/// Windows sets it in the *system* config. Without it a CRLF working copy of an LF-normalized blob
/// diffs as a whole-file rewrite that native Git, and the commit, would not contain. Resolved once
/// by the parent (which has the user's full environment) and carried as a closed enum, so only a
/// validated value is re-injected with `-c`; nothing else from that config reaches the service.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoCrlf {
    True,
    False,
    Input,
}

impl AutoCrlf {
    /// Parse a `git config --type=bool-or-str` value of `core.autocrlf`: `input`, or a boolean (the
    /// canonical `true`/`false`, plus Git's other spellings for robustness). Anything else --
    /// including an empty string, whose meaning depends on whether the key had a value at all -- is
    /// `None`, which leaves Git's own default in force.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "input" => Some(Self::Input),
            "true" | "yes" | "on" | "1" => Some(Self::True),
            "false" | "no" | "off" | "0" => Some(Self::False),
            _ => None,
        }
    }

    /// The `-c` override that reproduces this setting for the isolated runner.
    pub fn config_override(self) -> &'static str {
        match self {
            Self::True => "core.autocrlf=true",
            Self::False => "core.autocrlf=false",
            Self::Input => "core.autocrlf=input",
        }
    }
}

/// How the isolated runner turns working-tree files into what Git would stage, so a worktree diff
/// matches the one the user's own Git (and the commit) would produce: the checkout's `core.autocrlf`
/// (issue #135) and, when the user's Git applies an LFS filter, this binary's pointer-computing clean
/// filter (issue #150, see `crate::lfs`). A commit-to-commit diff reads no working-tree file, so
/// neither changes it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Staging {
    pub autocrlf: Option<AutoCrlf>,
    pub lfs: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_request_bytes: u32,
    pub max_response_bytes: u32,
    pub max_total_bytes: u64,
    pub max_calls: u32,
    pub max_path_bytes: u32,
    pub max_query_bytes: u32,
    pub max_file_bytes: u32,
    pub max_line_bytes: u32,
    pub max_files: u32,
    pub max_entries: u32,
    pub default_entries: u32,
    pub max_matches: u32,
    pub default_matches: u32,
    pub max_lines: u32,
    pub default_lines: u32,
    pub max_change_bytes: u32,
    pub default_change_bytes: u32,
    pub max_history: u32,
    pub default_history: u32,
    pub operation_timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_request_bytes: 64 * 1024,
            max_response_bytes: 256 * 1024,
            max_total_bytes: 2 * 1024 * 1024,
            max_calls: 96,
            max_path_bytes: 4096,
            max_query_bytes: 4096,
            max_file_bytes: 1024 * 1024,
            max_line_bytes: 16 * 1024,
            max_files: 20_000,
            max_entries: 1000,
            default_entries: 200,
            max_matches: 1000,
            default_matches: 100,
            max_lines: 2000,
            default_lines: 300,
            max_change_bytes: 192 * 1024,
            // At the request maximum, so a reviewer that passes no `limit_bytes` pages the change
            // in as few calls as the transport allows. This used to be 48 KiB, which cost a 416 KB
            // diff nine pages instead of three — and every re-walk of it nine more (issue #197).
            // Safe because `Core::page_end` now bounds a page by the serialized envelope, so the
            // raised default cannot push a page past `max_response_bytes`. Both reviewers' page
            // ceilings (`CLAUDE_PAGE_BYTES_CEILING`, `CODEX_PAGE_BYTES_CEILING`) bind first.
            default_change_bytes: 192 * 1024,
            max_history: 200,
            default_history: 40,
            operation_timeout_ms: 15_000,
        }
    }
}

impl Limits {
    /// Add one full `repository_change` walk of `change` to the turn's budget (issue #240), so
    /// reading the change under review never uses up what the reviewer has for reading around it.
    /// One walk at the default page size: a reviewer that asks for smaller pages, or walks twice,
    /// spends its own budget on the difference.
    fn make_room_for(&mut self, change: &str, page_bytes_ceiling: Option<u32>) {
        let encoded = core::json_escaped_len(change) as u64;
        let envelope = core::ENVELOPE_RESERVE as u64;
        let page = u64::from(self.max_response_bytes)
            .saturating_sub(envelope)
            .min(page_bytes_ceiling.map_or(u64::MAX, u64::from))
            .max(1);
        // A page ends at whichever comes first, its raw or its encoded bound, so the sum of the two
        // counts is never too few.
        let pages = encoded / page + change.len() as u64 / u64::from(self.default_change_bytes) + 1;
        self.max_calls = self
            .max_calls
            .saturating_add(u32::try_from(pages).unwrap_or(u32::MAX));
        self.max_total_bytes = self
            .max_total_bytes
            .saturating_add(encoded + pages * envelope);
    }

    /// Crate-visible so the flag parsing can be tested against the invariant it has to respect:
    /// no accepted `--evidence-max-*` pair may produce limits the evidence server would reject
    /// when it reads its bundle (issue #197).
    pub(crate) fn validate(&self) -> Result<(), EvidenceError> {
        let positive = [
            self.max_request_bytes as u64,
            self.max_response_bytes as u64,
            self.max_total_bytes,
            self.max_calls as u64,
            self.max_path_bytes as u64,
            self.max_query_bytes as u64,
            self.max_file_bytes as u64,
            self.max_line_bytes as u64,
            self.max_files as u64,
            self.max_entries as u64,
            self.max_matches as u64,
            self.max_lines as u64,
            self.max_change_bytes as u64,
            self.max_history as u64,
            self.operation_timeout_ms,
        ];
        if positive.contains(&0)
            || self.default_entries > self.max_entries
            || self.default_matches > self.max_matches
            || self.default_lines > self.max_lines
            || self.default_change_bytes > self.max_change_bytes
            || self.default_history > self.max_history
            || self.max_response_bytes as u64 > self.max_total_bytes
            || self.max_request_bytes > 1024 * 1024
            || self.max_response_bytes > 1024 * 1024
            // A response has to have room for a page *and* the envelope around it, or `page_end`
            // would hand back a one-character page and no walk could finish (issue #197).
            || self.max_response_bytes as usize <= core::ENVELOPE_RESERVE
        {
            return Err(EvidenceError::new(
                "invalid_bundle",
                "evidence limits are inconsistent",
            ));
        }
        Ok(())
    }
}

/// Cap on a stored unavailability reason, in characters. Comfortably under the 1,024-*byte* limit
/// `Drift::validate` enforces even for multi-byte text, so truncation at construction cannot be
/// undone by encoding.
const MAX_DRIFT_REASON_CHARS: usize = 240;

/// Which scan produced a drift stamp. Two stamps are comparable only when this matches: the Git
/// enumeration and the filesystem walk cover different file sets, so comparing one against the
/// other would report drift that never happened (issue #86).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StampMethod {
    Git,
    Filesystem,
}

impl StampMethod {
    /// What the reviewer is told the scan covered, in words, since "no matches" and "not scanned"
    /// are answers a model will otherwise conflate.
    pub fn scan_scope(self) -> &'static str {
        match self {
            Self::Git => {
                "files Git reports as tracked (including submodule contents) or untracked \
                          and not ignored"
            }
            Self::Filesystem => {
                "every file under the repository root except the excluded \
                                 directory names"
            }
        }
    }
}

/// A drift observation, or the reason there is not one.
///
/// `Option<String>` cannot express this: it conflates "not observed yet" with "observed and
/// unavailable", and carries no method to compare against. Both distinctions are load-bearing —
/// without the first the service re-runs an enumeration that already failed on every read, and
/// without the second a method change between capture and read time reads as drift.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Drift {
    Stamp { method: StampMethod, sha256: String },
    Unavailable { reason: String },
}

impl Drift {
    /// The reason is bounded here rather than at the call sites, because every one of them is a
    /// formatted error and one of them carries a child process's diagnostics. Unbounded, a
    /// sufficiently chatty Git failure would fail `validate` and take down the very
    /// `Bundle::create` that was degrading gracefully.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let mut reason = reason.into();
        if reason.chars().count() > MAX_DRIFT_REASON_CHARS {
            reason = reason
                .chars()
                .take(MAX_DRIFT_REASON_CHARS)
                .collect::<String>()
                + "…";
        }
        Self::Unavailable { reason }
    }

    pub fn sha256(&self) -> Option<&str> {
        match self {
            Self::Stamp { sha256, .. } => Some(sha256),
            Self::Unavailable { .. } => None,
        }
    }

    fn validate(&self) -> Result<(), EvidenceError> {
        match self {
            Self::Stamp { sha256, .. } => {
                if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(EvidenceError::new(
                        "invalid_bundle",
                        "initial drift stamp is invalid",
                    ));
                }
                Ok(())
            }
            Self::Unavailable { reason } => {
                if reason.is_empty() || reason.len() > 1024 {
                    return Err(EvidenceError::new(
                        "invalid_bundle",
                        "drift unavailability reason is missing or too long",
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Compare a capture-time baseline against a live observation: `(drifted, reason)`, where a `None`
/// verdict always carries a reason. Total by construction — every way of not knowing produces
/// `None` rather than a default `false`, which is the failure mode that would matter.
pub fn compare_drift(baseline: &Drift, observed: &Drift) -> (Option<bool>, Option<String>) {
    match (baseline, observed) {
        (
            Drift::Stamp {
                method: a,
                sha256: before,
            },
            Drift::Stamp {
                method: b,
                sha256: now,
            },
        ) if a == b => (Some(before != now), None),
        (Drift::Stamp { .. }, Drift::Stamp { .. }) => (
            None,
            Some(
                "the drift baseline and this observation were produced by different scan methods, \
                 so they are not comparable"
                    .to_string(),
            ),
        ),
        (Drift::Unavailable { reason }, _) => (
            None,
            Some(format!("no drift baseline was captured: {reason}")),
        ),
        (_, Drift::Unavailable { reason }) => (
            None,
            Some(format!("the live tree could not be scanned: {reason}")),
        ),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub schema_version: u32,
    pub nonce: String,
    pub root: String,
    pub vcs: VcsKind,
    pub change_label: String,
    pub status_summary: String,
    pub change: Option<String>,
    pub limits: Limits,
    pub initial_stamp: Drift,
    /// Ceiling on the JSON-escaped bytes served per page, independent of `limits.max_change_bytes`
    /// (which still bounds what the reviewer may *request*). `Some` for a reviewer whose MCP client
    /// caps tool-result size (both of them): pages are sliced so no single *serialized* response is
    /// truncated or diverted client-side (issues #114, #240). `None` serves the full request.
    /// Defaulted so a bundle written without it still decodes; the writer and reader are one binary
    /// version within one process tree, so there is no cross-version bundle to migrate.
    #[serde(default)]
    pub page_bytes_ceiling: Option<u32>,
    /// The checkout's effective `core.autocrlf`, for a Git bundle; `None` when unset, unresolvable,
    /// or not Git (see [`AutoCrlf`]). Defaulted for the same reason as `page_bytes_ceiling`.
    #[serde(default)]
    pub worktree_autocrlf: Option<AutoCrlf>,
    /// Whether the user's Git applies an LFS filter to this checkout, so the service stages LFS
    /// paths through `crate::lfs` (issue #150). Defaulted for the same reason as `page_bytes_ceiling`.
    #[serde(default)]
    pub worktree_lfs: bool,
    /// The capture hook's cache for this turn (issue #174), git only: every composition of the whole
    /// change appends the generated text it holds. The child only reads the cache; the parent filled
    /// it before the turn. Defaulted for the same reason as `page_bytes_ceiling`.
    #[serde(default)]
    pub capture_hook: Option<generated::GitCaptureHook>,
    /// How to reach the Perforce server, for a Perforce bundle (issue #183): the history, revision
    /// and diff tools run read-only `p4` commands with it. `None` when not Perforce, or when the
    /// parent could not resolve the workspace; those tools then say so. Defaulted for the same
    /// reason as `page_bytes_ceiling`.
    #[serde(default)]
    pub perforce: Option<PerforceAccess>,
}

/// What the evidence service needs to run `p4` exactly as the parent's capture did (issue #183).
///
/// The service runs with a controlled environment and a sterile working directory, so a bare `p4`
/// there could resolve a different server, user or client than the capture -- and serve evidence
/// from the wrong place without any error. So the parent hands over the client it resolved for the
/// working root and its own `P4*` settings. The service runs `p4` from the working root with those
/// settings and `-c <client>`, so `P4CONFIG` files, the registry and the environment resolve as they
/// did for the capture. `P4PASSWD` is deliberately not carried: the bundle is a file on disk.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PerforceAccess {
    pub client: String,
    /// The user the parent resolved, passed as `-u`: the service's environment has no `USERNAME`,
    /// which is p4's default user on Windows when `P4USER` is unset.
    pub user: String,
    pub env: Vec<(String, String)>,
}

/// The parent environment variables [`PerforceAccess`] carries to the service's `p4` children.
/// `USERPROFILE` is included because p4's default ticket and trust files live under it.
pub const PERFORCE_ENV: &[&str] = &[
    "P4PORT",
    "P4USER",
    "P4CLIENT",
    "P4HOST",
    "P4CHARSET",
    "P4CONFIG",
    "P4ENVIRO",
    "P4TICKETS",
    "P4TRUST",
    "USERPROFILE",
];

impl Bundle {
    pub fn staging(&self) -> Staging {
        Staging {
            autocrlf: self.worktree_autocrlf,
            lfs: self.worktree_lfs,
        }
    }
}

impl Bundle {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        root: &Path,
        vcs: crate::config::Vcs,
        nonce: &str,
        change_label: String,
        status_summary: String,
        change: Option<String>,
        page_bytes_ceiling: Option<u32>,
        mut limits: Limits,
    ) -> Result<Self, EvidenceError> {
        validate_nonce(nonce)?;
        if let Some(change) = &change {
            limits.make_room_for(change, page_bytes_ceiling);
        }
        let canonical = fs::canonicalize(root).map_err(|e| {
            EvidenceError::new("invalid_root", format!("cannot canonicalize root: {e}"))
        })?;
        // Every caller passes a root it has just resolved and checked, so one that no longer
        // canonicalizes to itself *through a junction or symlink* was moved in between -- one swapped
        // onto it or an ancestor -- and is refused rather than followed (issue #218). A spelling
        // that merely differs (an 8.3 short name, as CI's temp directory has) is not a move.
        if !core::same_path(&canonical, root)
            && crate::winsec::reject_reparse_on_ancestors(root).is_err()
        {
            return Err(EvidenceError::new(
                "invalid_root",
                format!(
                    "the root {} now resolves to {}; refusing to serve a moved directory",
                    root.display(),
                    canonical.display()
                ),
            ));
        }
        let is_git = vcs == crate::config::Vcs::Git;
        // Before anything else runs git in the root (issue #218).
        if is_git {
            git::validate_layout(&canonical, &limits)?;
        }
        // Deliberately not `?`: a stamp that cannot be computed is an advisory signal lost, not a
        // review to refuse. Before issue #86 a working root with more than `max_files` entries --
        // a vendored engine tree is enough -- failed here and took the whole review with it.
        let initial_stamp = core::initial_stamp(&canonical, &limits, vcs.into());
        let Staging {
            autocrlf: worktree_autocrlf,
            lfs: worktree_lfs,
        } = if is_git {
            git_staging(&canonical)
        } else {
            Staging::default()
        };
        let bundle = Self {
            schema_version: SCHEMA_VERSION,
            nonce: nonce.to_string(),
            root: canonical.to_string_lossy().to_string(),
            vcs: vcs.into(),
            change_label,
            status_summary,
            change,
            limits,
            initial_stamp,
            page_bytes_ceiling,
            worktree_autocrlf,
            worktree_lfs,
            capture_hook: None,
            perforce: None,
        };
        bundle.validate()?;
        Ok(bundle)
    }

    pub fn validate(&self) -> Result<(), EvidenceError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(EvidenceError::new(
                "schema_mismatch",
                format!("bundle schema {} is unsupported", self.schema_version),
            ));
        }
        validate_nonce(&self.nonce)?;
        if self.root.is_empty()
            || self.change_label.len() > 4096
            || self.status_summary.len() > 16 * 1024
        {
            return Err(EvidenceError::new(
                "invalid_bundle",
                "bundle strings are missing or too long",
            ));
        }
        if self
            .change
            .as_ref()
            .is_some_and(|c| c.len() > MAX_CHANGE_BYTES)
        {
            return Err(EvidenceError::new(
                "invalid_bundle",
                "captured change exceeds bundle cap",
            ));
        }
        // A zero ceiling would clamp every text page to nothing, stranding the reviewer with an
        // unpageable change; a ceiling above `max_change_bytes` is inert but harmless. Reject only
        // the broken case.
        if self.page_bytes_ceiling == Some(0) {
            return Err(EvidenceError::new(
                "invalid_bundle",
                "page byte ceiling must be positive",
            ));
        }
        self.initial_stamp.validate()?;
        self.limits.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceError {
    pub code: &'static str,
    pub message: String,
}

impl EvidenceError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for EvidenceError {}

pub struct BundleFile {
    pub path: PathBuf,
}

impl Drop for BundleFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn write_bundle(
    cfg: &crate::config::Config,
    bundle: &Bundle,
) -> Result<BundleFile, EvidenceError> {
    let dir = capability_dir(cfg)?;
    let path = dir.join(format!("{}-evidence.json", bundle.nonce));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| {
            EvidenceError::new(
                "bundle_write_failed",
                format!("cannot create capability bundle: {e}"),
            )
        })?;
    serde_json::to_writer(&mut file, bundle).map_err(|e| {
        EvidenceError::new(
            "bundle_write_failed",
            format!("cannot encode capability bundle: {e}"),
        )
    })?;
    file.flush()
        .map_err(|e| EvidenceError::new("bundle_write_failed", e.to_string()))?;
    Ok(BundleFile { path })
}

/// UTF-8 view of a path for JSON, failing closed rather than lossily mangling a non-UTF-8 path
/// into a command line the reviewer would then mis-spawn.
fn json_path(p: &Path) -> Result<&str, EvidenceError> {
    p.to_str().ok_or_else(|| {
        EvidenceError::new(
            "mcp_config_write_failed",
            format!(
                "path is not valid UTF-8 and cannot be encoded as JSON: {}",
                p.display()
            ),
        )
    })
}

/// Write the Claude `--mcp-config` JSON registering the evidence server (and, under
/// `--strict-mcp-config`, only it) for an in-scope Claude review. Returns a self-deleting handle,
/// stored alongside the bundle and removed with it. The file carries no secret: the command, the
/// bundle path, and the per-turn nonce (which is the review id, already in the bundle filename).
/// `env` is deliberately omitted so the evidence child inherits the reviewer's environment and can
/// still resolve `git` on `PATH`; it reads only the immutable bundle and the working tree.
///
/// `servers` is `(server name, bundle file, nonce)` for every evidence server the turn attaches: the
/// working root's first, then one per declared companion repository (issue #167), each with its own
/// bundle and nonce. One file lists them all, named from `nonce` (the review id).
pub fn write_claude_mcp_config(
    cfg: &crate::config::Config,
    executable: &Path,
    servers: &[(&str, &Path, &str)],
    nonce: &str,
) -> Result<BundleFile, EvidenceError> {
    let mut entries = serde_json::Map::new();
    for (name, bundle_file, server_nonce) in servers {
        entries.insert(
            (*name).to_string(),
            json!({
                "command": json_path(executable)?,
                "args": [SERVER_FLAG, json_path(bundle_file)?, server_nonce],
            }),
        );
    }
    let config = json!({ "mcpServers": Value::Object(entries) });

    let dir = capability_dir(cfg)?;
    let path = dir.join(format!("{nonce}-claude-mcp.json"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| {
            EvidenceError::new(
                "mcp_config_write_failed",
                format!("cannot create Claude MCP config: {e}"),
            )
        })?;
    serde_json::to_writer(&mut file, &config).map_err(|e| {
        EvidenceError::new(
            "mcp_config_write_failed",
            format!("cannot encode Claude MCP config: {e}"),
        )
    })?;
    file.flush()
        .map_err(|e| EvidenceError::new("mcp_config_write_failed", e.to_string()))?;
    Ok(BundleFile { path })
}

pub use core::read_contained_file;
/// The converged-hook binding check's two git reads (issue #142), exposed from the private `core`
/// module so the parent composes `base..HEAD` through the same code the evidence server served from.
pub use core::{
    branch_base, committed_change_digest, open_contained_file, resolve_head, untracked_binaries,
};
pub use git::{
    ignores_untracked, junction_probe, list_worktrees, show_toplevel, status_entry_count,
    tracks_under, untracked_directories, upstream_fork_point, JUNCTION_PROBE_FLAG,
};

/// What a clean status of the repository at `root` does not cover: files Git was told not to look for
/// edits to (issue #235), and submodules.
pub fn unchecked_by_status(
    root: &std::path::Path,
    limits: &Limits,
) -> Result<git::MarkedFiles, EvidenceError> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    git::marked_files(root, "", limits, &cancel, std::time::Instant::now())
}

/// Whether an MCP server name is one of this server's evidence servers: the working root's
/// ([`SERVER_NAME`]) or a companion repository's (`<SERVER_NAME>_<name>`, issue #167). Only servers
/// this process configured can appear (Claude runs under `--strict-mcp-config`, Codex with
/// `--ignore-user-config`), so the shape alone identifies them.
pub fn is_evidence_server(name: &str) -> bool {
    name == SERVER_NAME
        || name
            .strip_prefix(SERVER_NAME)
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|companion| crate::companion::validate_name(companion).is_ok())
}

/// The nonce-bound serve-record file for one review (retire-capture-modes mechanism 3). Deterministic
/// from the capability dir and nonce, so the child (`serve_stdio`, deriving it from the bundle's own
/// directory) and the parent (which computes it here to read and to own its RAII cleanup) name the
/// same file without threading a path between processes.
pub fn serve_record_path(
    cfg: &crate::config::Config,
    nonce: &str,
) -> Result<PathBuf, EvidenceError> {
    Ok(capability_dir(cfg)?.join(format!("{nonce}-serverecord.jsonl")))
}

fn capability_dir(cfg: &crate::config::Config) -> Result<PathBuf, EvidenceError> {
    let dir = safe_subdir(cfg, "cross-review-evidence-bundles")?;
    cleanup_capability_dir(&dir)?;
    Ok(dir)
}

/// A server-owned directory named `name` in the capability-dir location (issue #174, plan item 3):
/// under the state directory when that is outside the working root and inside no git repository,
/// else under the system temp directory. The capture hook's cache and temp directories live here, so
/// neither can land where git would list it as part of a reviewed change.
/// The staging overrides a git checkout's served diff is composed with: its effective
/// `core.autocrlf` and whether an LFS filter applies. The bundle and the capture hook's prefill both
/// take them from here, so they list the same binary files.
pub fn git_staging(root: &Path) -> Staging {
    Staging {
        autocrlf: git::effective_autocrlf(root),
        lfs: git::native_lfs_filter(root),
    }
}

pub fn server_owned_dir(cfg: &crate::config::Config, name: &str) -> Result<PathBuf, EvidenceError> {
    safe_subdir(cfg, name).map(crate::config::normalize_dir)
}

fn safe_subdir(cfg: &crate::config::Config, name: &str) -> Result<PathBuf, EvidenceError> {
    let candidates = [cfg.state_dir.clone(), std::env::temp_dir()];
    let mut last = None;
    for base in candidates {
        if let Err(e) = fs::create_dir_all(&base) {
            last = Some(e);
            continue;
        }
        let Ok(base) = fs::canonicalize(&base) else {
            continue;
        };
        if crate::reviewer::is_within(&base, &cfg.cwd)
            || !crate::reviewer::verified_non_git_dir(&base)
        {
            continue;
        }
        let dir = base.join(name);
        if let Err(e) = fs::create_dir_all(&dir) {
            last = Some(e);
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&dir) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&canonical) else {
            continue;
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                last = Some(io::Error::other("capability directory is a reparse point"));
                continue;
            }
        }
        if meta.is_dir()
            && !crate::reviewer::is_within(&canonical, &cfg.cwd)
            && crate::reviewer::verified_non_git_dir(&canonical)
        {
            return Ok(canonical);
        }
    }
    Err(EvidenceError::new(
        "bundle_write_failed",
        last.map(|e| e.to_string())
            .unwrap_or_else(|| "no safe capability directory is available".to_string()),
    ))
}

fn cleanup_capability_dir(dir: &Path) -> Result<(), EvidenceError> {
    let now = std::time::SystemTime::now();
    let mut retained = 0usize;
    for entry in
        fs::read_dir(dir).map_err(|e| EvidenceError::new("bundle_write_failed", e.to_string()))?
    {
        let entry = entry.map_err(|e| EvidenceError::new("bundle_write_failed", e.to_string()))?;
        let name = entry.file_name().to_string_lossy().to_string();
        // Reap both the bundle and the serve-record side-channel (f4): a serve-record file orphaned
        // by a crash must not linger to be misread by a later run that reused its id.
        if !name.ends_with("-evidence.json") && !name.ends_with("-serverecord.jsonl") {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| EvidenceError::new("bundle_write_failed", e.to_string()))?;
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_BUNDLE_AGE);
        if stale && metadata.is_file() {
            let _ = fs::remove_file(entry.path());
        } else {
            retained = retained.saturating_add(1);
        }
    }
    if retained >= MAX_BUNDLE_FILES {
        return Err(EvidenceError::new(
            "bundle_write_failed",
            "capability directory reached its bounded live-file limit",
        ));
    }
    Ok(())
}

fn read_bundle(path: &Path, expected_nonce: &str) -> Result<Bundle, EvidenceError> {
    validate_nonce(expected_nonce)?;
    let meta = fs::symlink_metadata(path).map_err(|e| {
        EvidenceError::new("bundle_unavailable", format!("cannot inspect bundle: {e}"))
    })?;
    if !meta.is_file() || meta.len() > MAX_BUNDLE_BYTES {
        return Err(EvidenceError::new(
            "invalid_bundle",
            "bundle is not a bounded regular file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(EvidenceError::new(
                "invalid_bundle",
                "bundle cannot be a reparse point",
            ));
        }
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| EvidenceError::new("bundle_unavailable", e.to_string()))?
        .take(MAX_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| EvidenceError::new("bundle_unavailable", e.to_string()))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(EvidenceError::new(
            "invalid_bundle",
            "bundle grew beyond its cap",
        ));
    }
    let bundle: Bundle = serde_json::from_slice(&bytes)
        .map_err(|e| EvidenceError::new("invalid_bundle", format!("cannot decode bundle: {e}")))?;
    bundle.validate()?;
    if bundle.nonce != expected_nonce {
        return Err(EvidenceError::new(
            "nonce_mismatch",
            "bundle nonce does not match invocation",
        ));
    }
    Ok(bundle)
}

/// Intake queue capacity: a turn's whole call limit, so no call of a turn can wait unread in the pipe
/// while its client-side clock runs (issue #151). A call past the limit is refused on dispatch anyway.
/// Clamped so a bundle's limit cannot size the buffer arbitrarily; at the default (96 calls) the
/// worst case is 97 x `max_request_bytes`, about 6 MiB, and real requests are a few hundred bytes.
fn intake_slots(limits: &Limits) -> usize {
    (limits.max_calls as usize).clamp(8, 1024) + 1
}

pub fn serve_stdio(path: &Path, expected_nonce: &str) -> Result<(), EvidenceError> {
    let bundle = read_bundle(path, expected_nonce)?;
    let max_request = bundle.limits.max_request_bytes as usize;
    let max_response = bundle.limits.max_response_bytes as usize;
    let queue_slots = intake_slots(&bundle.limits);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancellations = Arc::new(RequestCancellations::default());
    let vcs = bundle.vcs;
    let mut core = core::Core::new_with_cancel(bundle, Arc::clone(&cancel))?;
    if vcs == VcsKind::Git && !git::confine_to_checkout() {
        eprintln!(
            "cross-review: Windows was not asked to block junctions; a diff is still checked for them \
             after it is made"
        );
    }
    // The serve-record side-channel sits beside the bundle, under the same per-turn nonce, so the
    // parent (which created the bundle and knows both) can find and read it after the reviewer exits.
    if let Some(dir) = path.parent() {
        core.set_serve_record(dir.join(format!("{expected_nonce}-serverecord.jsonl")));
    }
    // A *bounded* dispatch channel: admission control that caps buffered requests, so a client that
    // pipelines faster than the serial dispatcher drains cannot grow the queue until the evidence
    // process runs out of memory (issue #61, code-review finding f8). When it is full the reader
    // blocks on `send`, which stops it draining stdin and backpressures the client through the OS
    // pipe — the explicit ingress contract.
    //
    // Receipt/budget contract (finding f6): each request's watchdog budget is measured from the
    // `Instant` stamped the moment its line is read off the wire (`read_requests`), and any wait in
    // this channel before dispatch is subtracted from the remaining budget (elapsed keeps growing).
    // The one residual is a request that sat in the OS pipe *un-read* while the reader was blocked
    // on a full queue: its pre-read wait is not in its budget. That requires the client to pipeline
    // enough concurrent requests to saturate this queue *and* stall the dispatcher — the real MCP
    // client issues evidence calls serially (request → response), so it never does. The residual is
    // the same unobservable class as raw transport latency (we cannot stamp a request before we
    // read it) and is covered by the budget margin, not a silent gap.
    //
    // Issue #151: that premise was wrong. Codex's code mode issues evidence calls concurrently
    // (`Promise.all`, verified in a reviewer rollout), and with an 8-slot queue the ninth and later
    // calls of a burst sat unread, started their budget late, and answered after the client had
    // already abandoned them. The queue now holds a whole turn's calls (see `intake_slots`), so
    // every call of any burst is stamped on arrival and answers inside the client's ceiling -- with a
    // result, or an in-band refusal.
    let (sender, receiver) =
        mpsc::sync_channel::<(Instant, Result<Vec<u8>, EvidenceError>)>(queue_slots);
    let reader_cancel = Arc::clone(&cancel);
    let reader_cancellations = Arc::clone(&cancellations);
    let reader = std::thread::Builder::new()
        .name("evidence-stdin".to_string())
        .spawn(move || read_requests(max_request, sender, reader_cancel, reader_cancellations))
        .map_err(|e| EvidenceError::new("protocol_read_failed", e.to_string()))?;
    let stdout = io::stdout();
    let result = serve_requests(
        receiver,
        BufWriter::new(stdout.lock()),
        core,
        max_response,
        cancel,
        cancellations,
    );
    if result.is_ok() {
        // A successful loop ends only after stdin EOF closed the channel, so the reader is done.
        let _ = reader.join();
    }
    result
}

#[derive(Default)]
struct RequestCancellations {
    active: Mutex<Option<String>>,
    pending: Mutex<HashSet<String>>,
    transport_closed: AtomicBool,
}

impl RequestCancellations {
    fn notify(&self, id: String, cancel: &AtomicBool) {
        if id.len() > 256 {
            return;
        }
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_deref() == Some(id.as_str()) {
            cancel.store(true, Ordering::Release);
        } else {
            drop(active);
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.len() < 256 {
                pending.insert(id);
            }
        }
    }

    fn begin(&self, id: String, cancel: &AtomicBool) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        cancel.store(
            pending || self.transport_closed.load(Ordering::Acquire),
            Ordering::Release,
        );
    }

    fn finish(&self, cancel: &AtomicBool) -> bool {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let transport_closed = self.transport_closed.load(Ordering::Acquire);
        let request_cancelled = cancel.load(Ordering::Acquire) && !transport_closed;
        cancel.store(transport_closed, Ordering::Release);
        request_cancelled
    }

    fn close_transport(&self, cancel: &AtomicBool) {
        self.transport_closed.store(true, Ordering::Release);
        cancel.store(true, Ordering::Release);
    }
}

fn read_requests(
    max_request: usize,
    sender: mpsc::SyncSender<(Instant, Result<Vec<u8>, EvidenceError>)>,
    cancel: Arc<AtomicBool>,
    cancellations: Arc<RequestCancellations>,
) {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    loop {
        let mut bytes = Vec::new();
        let result = reader
            .by_ref()
            .take(max_request as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|e| EvidenceError::new("protocol_read_failed", e.to_string()));
        // Stamp the receipt the moment the request is fully read off the wire, before it can wait
        // in the dispatch channel behind an in-flight request. The read watchdog measures its
        // budget from here so a queued read cannot receive a fresh budget after Codex's client-side
        // timer has been running (issue #61, code-review finding f1).
        let received = Instant::now();
        match result {
            Ok(0) => break,
            Ok(_) if bytes.len() > max_request || !bytes.ends_with(b"\n") => {
                let _ = sender.send((
                    received,
                    Err(EvidenceError::new(
                        "request_too_large",
                        "MCP request exceeded its byte cap",
                    )),
                ));
                break;
            }
            Ok(_) => {
                let parsed = serde_json::from_slice::<Value>(&bytes).ok();
                if parsed
                    .as_ref()
                    .and_then(|v| v.get("method"))
                    .and_then(Value::as_str)
                    == Some("notifications/cancelled")
                {
                    if let Some(id) = parsed.as_ref().and_then(|v| v.pointer("/params/requestId")) {
                        cancellations.notify(id.to_string(), &cancel);
                    }
                    continue;
                }
                if sender.send((received, Ok(bytes))).is_err() {
                    break;
                }
            }
            Err(e) => {
                let _ = sender.send((received, Err(e)));
                break;
            }
        }
    }
    // EOF is the authoritative signal that Codex (or its MCP transport) no longer owns this
    // capability. This runs concurrently with provider work, so reviewer::run observes it and
    // closes the provider's kill-on-close job without waiting for the operation deadline.
    cancellations.close_transport(&cancel);
}

fn serve_requests<W: Write>(
    receiver: mpsc::Receiver<(Instant, Result<Vec<u8>, EvidenceError>)>,
    mut writer: W,
    mut core: core::Core,
    max_response: usize,
    cancel: Arc<AtomicBool>,
    cancellations: Arc<RequestCancellations>,
) -> Result<(), EvidenceError> {
    while let Ok((received_at, message)) = receiver.recv() {
        let bytes = message?;
        let request: Value = serde_json::from_slice(&bytes)
            .map_err(|e| EvidenceError::new("invalid_jsonrpc", format!("invalid JSON-RPC: {e}")))?;
        let request_id = request.get("id").map(Value::to_string);
        if let Some(id) = &request_id {
            cancellations.begin(id.clone(), &cancel);
        }
        let Some(response) = handle(&request, &mut core, received_at) else {
            if request_id.is_some() {
                cancellations.finish(&cancel);
            }
            core.rollback_pending();
            continue;
        };
        if request_id.is_some() && cancellations.finish(&cancel) {
            // MCP cancellation abandons this request only. Suppress its response, then clear the
            // request-scoped flag so later calls remain usable on the same transport.
            //
            // The reviewer never receives this page, so nothing it staged may land: no bytes
            // charged, no cursor consumed and above all no serve-record, which the approval gate
            // would otherwise read as a page that was served (issue #197).
            core.rollback_pending();
            continue;
        }
        let mut encoded = serde_json::to_vec(&response)
            .map_err(|e| EvidenceError::new("protocol_write_failed", e.to_string()))?;
        if encoded.len() > max_response {
            let replacement = if request.get("method").and_then(Value::as_str) == Some("tools/call")
            {
                tool_error_response(
                    request.get("id").cloned().unwrap_or(Value::Null),
                    "response_too_large",
                    "evidence response exceeded its byte cap; retry with a smaller page limit",
                )
            } else {
                json!({
                    "jsonrpc":"2.0",
                    "id":request.get("id").cloned().unwrap_or(Value::Null),
                    "error":{"code":-32603,"message":"MCP response exceeded its byte cap"}
                })
            };
            encoded = serde_json::to_vec(&replacement)
                .map_err(|e| EvidenceError::new("protocol_write_failed", e.to_string()))?;
            // The page itself is not going out, so discard what it staged. `Core::page_end` makes
            // this unreachable for a text page unless the request id alone overran the reserve;
            // either way the reviewer gets a retryable error and its cursor back (issue #197).
            core.rollback_pending();
        }
        let written = writer
            .write_all(&encoded)
            .and_then(|_| writer.write_all(b"\n"))
            .and_then(|_| writer.flush());
        // The one honest commit point: the response is on the wire. Not that the reviewer *read*
        // it — a client-side timer can still discard it with no error here, and proving receipt is
        // the coverage attestation `docs/retire-capture-modes.md` deliberately does not attempt.
        // What this does guarantee is that nothing is charged for, consumed or recorded as served
        // unless the bytes were actually written (issue #197, review rounds 2-4).
        if written.is_ok() {
            core.commit_pending();
        } else {
            core.rollback_pending();
        }
        written.map_err(|e| EvidenceError::new("protocol_write_failed", e.to_string()))?;
    }
    Ok(())
}

fn handle(request: &Value, core: &mut core::Core, received_at: Instant) -> Option<Value> {
    let id = request.get("id").cloned()?;
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {"tools": {}},
            "serverInfo": {"name":"cross-review-evidence","version":env!("CARGO_PKG_VERSION")},
            "instructions":"Read-only, path-confined repository evidence. Start with repository_scope when repository context is needed."
        }),
        "tools/list" => json!({"tools": tool_definitions()}),
        "tools/call" => {
            let params = request.get("params").and_then(Value::as_object);
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let empty = json!({});
            let arguments = params.and_then(|p| p.get("arguments")).unwrap_or(&empty);
            match core.call_with_receipt(name, arguments, received_at) {
                Ok(structured) => json!({
                    "content":[{"type":"text","text":"Repository evidence returned in structuredContent."}],
                    "structuredContent":structured,
                    "isError":false
                }),
                Err(error) => tool_error_result(error.code, &error.message),
            }
        }
        "ping" => json!({}),
        other => {
            return Some(json!({
                "jsonrpc":"2.0","id":id,
                "error":{"code":-32601,"message":format!("method not found: {other}")}
            }))
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn tool_error_result(code: &str, message: &str) -> Value {
    json!({
        "content":[{"type":"text","text":format!("{TOOL_ERROR_MARKER}:{code}: {message}")}],
        "structuredContent":{"error":{"code":code,"message":message}},
        "isError":true
    })
}

fn tool_error_response(id: Value, code: &str, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":tool_error_result(code, message)})
}

pub fn handshake(exe: &Path, bundle_file: &Path, nonce: &str) -> Result<(), EvidenceError> {
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":PROTOCOL,"capabilities":{},"clientInfo":{"name":"cross-review-parent","version":env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    ];
    let mut input = String::new();
    for request in requests {
        input.push_str(&request.to_string());
        input.push('\n');
    }
    let mut command = Command::new(exe);
    command.arg(SERVER_FLAG).arg(bundle_file).arg(nonce);
    let cancel = AtomicBool::new(false);
    let output =
        crate::reviewer::run(command, &input, Duration::from_secs(10), &cancel).map_err(|e| {
            EvidenceError::new(
                "handshake_failed",
                format!("cannot start evidence server: {e}"),
            )
        })?;
    if !output.success {
        return Err(EvidenceError::new("handshake_failed", output.diagnostics()));
    }
    let responses: Vec<Value> = output
        .stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line).map_err(|e| {
                EvidenceError::new("handshake_failed", format!("invalid handshake JSON: {e}"))
            })
        })
        .collect::<Result<_, _>>()?;
    let init = responses
        .iter()
        .find(|v| v.get("id") == Some(&json!(1)))
        .ok_or_else(|| EvidenceError::new("handshake_failed", "initialize response missing"))?;
    if init["result"]["serverInfo"]["name"] != "cross-review-evidence" {
        return Err(EvidenceError::new(
            "handshake_failed",
            "unexpected evidence server identity",
        ));
    }
    let listed = responses
        .iter()
        .find(|v| v.get("id") == Some(&json!(2)))
        .and_then(|v| v["result"]["tools"].as_array())
        .ok_or_else(|| EvidenceError::new("handshake_failed", "tools/list response missing"))?;
    let names: Vec<&str> = listed.iter().filter_map(|v| v["name"].as_str()).collect();
    if names != TOOLS
        || listed.iter().any(|v| {
            v["inputSchema"]["additionalProperties"] != false
                || v["outputSchema"]["additionalProperties"] != false
        })
    {
        return Err(EvidenceError::new(
            "handshake_failed",
            "evidence tool surface does not match the allow-list",
        ));
    }
    Ok(())
}

/// The internal session name for the status preflight's lease and sterile directory.
///
/// The leading NUL puts it in the control-character space that user session names are forbidden
/// from (`start_review` rejects any control character), so a real review can never pick a name that
/// collides with the status lease or its sterile directory. It is only ever hashed (into the sterile
/// dir name and the lock filename), never used as a path component, so the NUL reaches no filesystem
/// call.
const STATUS_SESSION: &str = "\u{0}cross-review-status";

/// Full no-model readiness check used by `cross_model_review_status`. Reports how drift tracking
/// came out as well as whether the service works: since issue #86 a tree too large to scan no
/// longer fails a review, so "ready, but drift is unknown here" is a state a caller can be in
/// without ever seeing it in a review, and a large repository must be distinguishable from a
/// broken service without paying for a model call to find out.
pub fn readiness(cfg: &crate::config::Config) -> Result<String, EvidenceError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = format!("status-{}-{nanos}", std::process::id());
    // The status preflight's sterile root uses a fixed name, so two concurrent status calls would
    // otherwise alias onto one directory and reap or drop it from under each other. Take the same
    // per-session lease the review path holds, keyed on the same `(state_dir, name)` pair the
    // sterile directory is named for (`STATUS_SESSION`), so a shared directory is always a
    // serialized one. Held for the whole preflight: declared before `sterile` so it outlives it.
    // Unlike a review this never resumes, but the lease costs nothing (a local file lock, no model
    // call) and keeps one rule.
    const STATUS_LEASE_WAIT: Duration = Duration::from_secs(3);
    let _status_lease = if cfg.isolate_reviewer {
        Some(
            crate::session::ExclusiveLock::acquire(
                &crate::session::session_lock_path(&cfg.state_dir, STATUS_SESSION),
                STATUS_LEASE_WAIT,
            )
            .map_err(|e| EvidenceError::new("sterile_root_unavailable", e.to_string()))?,
        )
    } else {
        None
    };
    let sterile = if cfg.isolate_reviewer {
        Some(
            crate::reviewer::codex_sterile_dir(cfg, STATUS_SESSION)
                .map_err(|e| EvidenceError::new("sterile_root_unavailable", e.to_string()))?,
        )
    } else {
        None
    };
    let bundle = Bundle::create(
        &cfg.cwd,
        cfg.vcs,
        &nonce,
        "status preflight (no selected change)".to_string(),
        "no-model evidence readiness check".to_string(),
        None,
        // The readiness handshake only lists tools; it never pages a text tool, so the served-page
        // ceiling is immaterial here. The configured budget still goes in, so the handshake
        // exercises exactly the bundle a review would get (issue #197).
        None,
        cfg.evidence_limits(),
    )?;
    let file = write_bundle(cfg, &bundle)?;
    let exe = std::env::current_exe()
        .map_err(|e| EvidenceError::new("handshake_failed", e.to_string()))?;
    let result = handshake(&exe, &file.path, &nonce);
    drop(file);
    drop(sterile);
    result?;
    Ok(match &bundle.initial_stamp {
        Drift::Stamp { method, .. } => format!("on ({})", method.scan_scope()),
        Drift::Unavailable { reason } => format!("unavailable - {reason}"),
    })
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool(
            "repository_scope",
            "Return repository identity, selected change, limits, which files the scans cover, \
             and drift state. A null 'drifted' means drift could not be determined, not that \
             nothing changed; 'drift_unavailable' says why.",
            &[],
            &[],
        ),
        tool(
            "repository_list",
            "List one repository-relative directory without following links.",
            &[
                ("path", "string"),
                ("cursor", "string"),
                ("limit", "integer"),
            ],
            &[],
        ),
        tool(
            "repository_search",
            "Search UTF-8 files for a literal string. Searching a directory covers only the files \
             'scan_scope' describes, so files Git ignores are not searched; naming an ignored file \
             as 'path' searches it anyway. Check 'complete' before reading no matches as absence. \
             A search answers within a few seconds with what it covered: 'time_limited' true means \
             it stopped early ('files_unsearched' were listed but not searched, and \
             'listing_complete' false means the listing itself was cut short), so narrow 'path' and \
             search again. The service answers one call at a time; concurrent searches queue.",
            &[
                ("query", "string"),
                ("path", "string"),
                ("cursor", "string"),
                ("limit", "integer"),
            ],
            &[],
        ),
        tool(
            "repository_read",
            "Read numbered UTF-8 lines from one repository-relative file. A file over the \
             per-file read cap is read only as far as the requested lines: its binary and UTF-8 \
             checks cover only what was read, and 'sha256' and 'total_lines' are null unless the \
             read reached the end of the file.",
            &[
                ("path", "string"),
                ("start_line", "integer"),
                ("line_count", "integer"),
            ],
            &["path"],
        ),
        tool(
            "repository_change",
            "Read the immutable selected change captured before this turn.",
            &[("cursor", "string"), ("limit_bytes", "integer")],
            &[],
        ),
        tool(
            "repository_history",
            "Read bounded commit history, newest first: Git commits, or Perforce submitted \
             changelists. Narrow with 'path'; 'before' pages to entries older than a Git commit id \
             or a Perforce changelist number.",
            &[
                ("path", "string"),
                ("before", "string"),
                ("cursor", "string"),
                ("limit", "integer"),
            ],
            &[],
        ),
        tool(
            "repository_revision",
            "Read one revision. Git: 'id' is a full commit id, shown with its patch (narrowed to \
             'path' if given). Perforce: 'id' is a changelist number; without 'path' the changelist \
             is described with its diffs, with 'path' it is that file's content as of the \
             changelist. A shelved changelist is read as its shelved files; a pending changelist \
             that is not shelved has no content on the server and is refused (read the change \
             under review with repository_change, or a workspace file with repository_read).",
            &[
                ("id", "string"),
                ("path", "string"),
                ("cursor", "string"),
                ("limit_bytes", "integer"),
            ],
            &[],
        ),
        tool(
            "repository_diff",
            "Diff on demand. Git: the live working tree against a base. 'base' is the left side \
             (default 'branch-base', the branch's fork point) and 'head' the right (default \
             'worktree', the live working tree including untracked files). Each is a full Git \
             object id or one of the sentinels 'worktree', 'index', 'head', 'branch-base'. To \
             review the whole change, diff 'branch-base'..'worktree'; narrow with 'path' for focus. \
             A submodule is shown only by the commit it points to, never its uncommitted edits. Edits to files marked assume-unchanged or skip-worktree are not shown; a note names those files. \
             Perforce: exploratory only, since the change under review is repository_change; \
             'path' and a 'base' changelist number are required, and 'head' is a changelist number \
             or 'worktree' (the default, this workspace's files). A submitted changelist is that \
             point in history and a shelved one its shelved files; a pending changelist that is \
             not shelved is refused, since its edits exist only in its workspace: to see this \
             workspace's pending edits, omit 'head'.",
            &[
                ("base", "string"),
                ("head", "string"),
                ("path", "string"),
                ("cursor", "string"),
                ("limit_bytes", "integer"),
            ],
            &[],
        ),
    ]
}

fn tool(name: &str, description: &str, properties: &[(&str, &str)], required: &[&str]) -> Value {
    let mut props = serde_json::Map::new();
    for (key, kind) in properties {
        let mut schema = json!({"type":kind});
        if *kind == "integer" {
            schema["minimum"] = json!(1);
        }
        props.insert((*key).to_string(), schema);
    }
    let mut input_schema = json!({
        "type":"object","properties":props,"required":required,"additionalProperties":false
    });
    // `anyOf`, not `oneOf`: a continuation may repeat the first request beside its cursor.
    if name == "repository_search" {
        input_schema["anyOf"] = json!([{"required":["query"]},{"required":["cursor"]}]);
    } else if name == "repository_revision" {
        input_schema["anyOf"] = json!([{"required":["id"]},{"required":["cursor"]}]);
    }
    let mut description = description.to_string();
    if properties.iter().any(|(key, _)| *key == "cursor") {
        description.push_str(
            " To continue a truncated result, call again with the 'cursor' it returned; the other \
             arguments may be repeated unchanged or left out. A call without a cursor starts again \
             at the first page, so if a call returns an error, read it instead of continuing a loop.",
        );
    }
    json!({
        "name":name,
        "description":description,
        "inputSchema":input_schema,
        "outputSchema":output_schema(name),
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
    })
}

fn output_schema(name: &str) -> Value {
    let page = |field: &str, item: Value| {
        json!({
            "type":"object",
            "properties":{
                field:{"type":"array","items":item},
                "complete":{"type":"boolean"},
                "truncated":{"type":"boolean"},
                "cursor":{"type":["string","null"]}
            },
            "required":[field,"complete","truncated","cursor"],
            "additionalProperties":false
        })
    };
    let text_page = |field: &str| {
        json!({
            "type":"object",
            "properties":{
                field:{"type":"string"},
                "end_byte":{"type":"integer"},
                "complete":{"type":"boolean"},
                "truncated":{"type":"boolean"},
                "cursor":{"type":["string","null"]}
            },
            "required":[field,"end_byte","complete","truncated","cursor"],
            "additionalProperties":false
        })
    };
    match name {
        "repository_scope" => json!({
            "type":"object",
            "properties":{
                "schema_version":{"type":"integer"},"nonce":{"type":"string"},
                "root":{"type":"string"},"vcs":{"type":"string"},
                "change_label":{"type":"string"},"status_summary":{"type":"string"},
                "limits":limits_schema(),"initial_stamp":{"type":["string","null"]},
                "excluded_directory_names":{"type":"array","items":{"type":"string"}},
                "current_stamp":{"type":["string","null"]},"drifted":{"type":["boolean","null"]},
                "drift_unavailable":{"type":["string","null"]},"scan_scope":{"type":"string"},
                "complete":{"type":"boolean"},"truncated":{"type":"boolean"},
                "cursor":{"type":"null"}
            },
            "required":["schema_version","nonce","root","vcs","change_label","status_summary","limits","excluded_directory_names","initial_stamp","current_stamp","drifted","drift_unavailable","scan_scope","complete","truncated","cursor"],
            "additionalProperties":false
        }),
        "repository_list" => page(
            "entries",
            json!({
                "type":"object","properties":{"path":{"type":"string"},"type":{"type":"string"},"bytes":{"type":"integer"}},
                "required":["path","type","bytes"],"additionalProperties":false
            }),
        ),
        "repository_search" => page(
            "matches",
            json!({
                "type":"object","properties":{"path":{"type":"string"},"line":{"type":"integer"},"excerpt":{"type":"string"}},
                "required":["path","line","excerpt"],"additionalProperties":false
            }),
        ),
        "repository_read" => json!({
            "type":"object","properties":{
                "path":{"type":"string"},"bytes":{"type":"integer"},"sha256":{"type":["string","null"]},
                "total_lines":{"type":["integer","null"]},
                "lines":{"type":"array","items":{"type":"object","properties":{"line":{"type":"integer"},"text":{"type":"string"}},"required":["line","text"],"additionalProperties":false}},
                "complete":{"type":"boolean"},"truncated":{"type":"boolean"},"cursor":{"type":"null"},
                "drifted":{"type":["boolean","null"]},"drift_unavailable":{"type":["string","null"]}
            },
            "required":["path","bytes","sha256","total_lines","lines","complete","truncated","cursor","drifted","drift_unavailable"],
            "additionalProperties":false
        }),
        "repository_change" => json!({
            "type":"object","properties":{"label":{"type":"string"},"content":{"type":"string"},"bytes":{"type":"integer"},"complete":{"type":"boolean"},"truncated":{"type":"boolean"},"cursor":{"type":["string","null"]}},
            "required":["label","content","bytes","complete","truncated","cursor"],"additionalProperties":false
        }),
        "repository_history" => page(
            "commits",
            json!({
                "type":"object","properties":{"id":{"type":"string"},"authored":{"type":"string"},"author":{"type":"string"},"subject":{"type":"string"}},
                "required":["id","authored","author","subject"],"additionalProperties":false
            }),
        ),
        "repository_revision" => text_page("content"),
        "repository_diff" => text_page("diff"),
        _ => json!({"type":"object","properties":{},"additionalProperties":false}),
    }
}

fn limits_schema() -> Value {
    let names = [
        "max_request_bytes",
        "max_response_bytes",
        "max_total_bytes",
        "max_calls",
        "max_path_bytes",
        "max_query_bytes",
        "max_file_bytes",
        "max_line_bytes",
        "max_files",
        "max_entries",
        "default_entries",
        "max_matches",
        "default_matches",
        "max_lines",
        "default_lines",
        "max_change_bytes",
        "default_change_bytes",
        "max_history",
        "default_history",
        "operation_timeout_ms",
    ];
    let properties: serde_json::Map<String, Value> = names
        .iter()
        .map(|name| ((*name).to_string(), json!({"type":"integer","minimum":1})))
        .collect();
    json!({
        "type":"object","properties":properties,"required":names,
        "additionalProperties":false
    })
}

fn validate_nonce(nonce: &str) -> Result<(), EvidenceError> {
    if nonce.is_empty()
        || nonce.len() > 128
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(EvidenceError::new(
            "invalid_nonce",
            "nonce must be 1..=128 ASCII letters, digits, '-' or '_'",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_server_names_are_the_root_and_well_formed_companions_only() {
        assert!(is_evidence_server("cross_review_evidence"));
        assert!(is_evidence_server("cross_review_evidence_assets"));
        assert!(is_evidence_server("cross_review_evidence_art-2"));
        for other in [
            "cross_review_evidenceassets",
            "cross_review_evidence_",
            "cross_review_evidence_Assets",
            "cross_review_evidence_a_b",
            "cross-review",
            "",
        ] {
            assert!(!is_evidence_server(other), "{other:?}");
        }
    }

    /// Issue #167: one Claude MCP config lists every server, each with its own bundle and nonce.
    #[test]
    fn the_claude_mcp_config_lists_every_server_with_its_own_bundle_and_nonce() {
        let state = crate::testutil::temp_dir("evidence-mcp-config-state");
        let repo = crate::testutil::temp_dir("evidence-mcp-config-repo");
        let cfg = crate::config::Config::from_args(&[
            "--reviewer".into(),
            "codex".into(),
            "--level".into(),
            "standard:gpt-6-luna:max".into(),
            "--cwd".into(),
            repo.as_path().to_string_lossy().into_owned(),
            "--state-dir".into(),
            state.as_path().to_string_lossy().into_owned(),
        ])
        .expect("config");
        let file = write_claude_mcp_config(
            &cfg,
            Path::new(r"C:\fake\cross-review.exe"),
            &[
                (
                    SERVER_NAME,
                    Path::new(r"C:\fake\rv-9-1-evidence.json"),
                    "rv-9-1",
                ),
                (
                    "cross_review_evidence_assets",
                    Path::new(r"C:\fake\rv-9-1-c-assets-evidence.json"),
                    "rv-9-1-c-assets",
                ),
            ],
            "rv-9-1",
        )
        .expect("written");
        assert!(file.path.ends_with("rv-9-1-claude-mcp.json"));
        let v: Value = serde_json::from_slice(&fs::read(&file.path).unwrap()).unwrap();
        let servers = v["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[SERVER_NAME]["args"][2], "rv-9-1");
        let assets = &servers["cross_review_evidence_assets"]["args"];
        assert_eq!(assets[0], SERVER_FLAG);
        assert!(assets[1]
            .as_str()
            .unwrap()
            .ends_with("rv-9-1-c-assets-evidence.json"));
        assert_eq!(assets[2], "rv-9-1-c-assets");
    }
    use crate::testutil::temp_dir;

    /// `repository_scope` returns `limits` serialized straight from the struct, against an output
    /// schema whose field list is written out by hand — and Codex validates `structuredContent`
    /// against that schema. So a new `Limits` field that nobody adds to `limits_schema` makes the
    /// scope response violate its own contract, silently, for one reviewer and not the other.
    /// Nothing checked the two agreed until issue #197 went looking.
    #[test]
    fn limits_schema_declares_exactly_the_fields_limits_has() {
        let serialized = serde_json::to_value(Limits::default()).unwrap();
        let actual: std::collections::BTreeSet<&str> = serialized
            .as_object()
            .expect("limits serialize to an object")
            .keys()
            .map(String::as_str)
            .collect();
        let schema = limits_schema();
        let declared: std::collections::BTreeSet<&str> = schema["properties"]
            .as_object()
            .expect("declared properties")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            declared, actual,
            "limits_schema() and the Limits struct have drifted"
        );
        let required: std::collections::BTreeSet<&str> = schema["required"]
            .as_array()
            .expect("a required list")
            .iter()
            .map(|v| v.as_str().expect("field names are strings"))
            .collect();
        assert_eq!(
            required, actual,
            "every field is always present, so every field is required"
        );
    }

    /// Issue #197: a response must have room for a page *and* its envelope, or `page_end` would
    /// serve one character at a time and no walk could finish.
    #[test]
    fn limits_must_leave_room_for_the_response_envelope() {
        let at_the_reserve = Limits {
            max_response_bytes: core::ENVELOPE_RESERVE as u32,
            ..Limits::default()
        };
        assert_eq!(
            at_the_reserve.validate().unwrap_err().code,
            "invalid_bundle"
        );
        let just_over = Limits {
            max_response_bytes: core::ENVELOPE_RESERVE as u32 + 1,
            ..Limits::default()
        };
        assert!(just_over.validate().is_ok());
    }

    /// Issue #151: the intake queue holds every call a turn may make, so none waits unread.
    #[test]
    fn the_intake_queue_holds_a_whole_turn_of_calls() {
        let limits = Limits::default();
        assert!(intake_slots(&limits) > limits.max_calls as usize);
        let huge = Limits {
            max_calls: u32::MAX,
            ..Limits::default()
        };
        assert_eq!(intake_slots(&huge), 1025);
    }

    #[test]
    fn status_session_name_is_unreachable_by_user_sessions() {
        // The status preflight's lease and sterile directory key on STATUS_SESSION. `start_review`
        // rejects any control character in a user-chosen session name, so a control character here
        // guarantees no user session can ever equal it -- and thus none can contend for the status
        // lease or alias onto its sterile directory. If this ever became control-free, a review
        // named "cross-review-status" would collide.
        assert!(
            STATUS_SESSION.chars().any(char::is_control),
            "STATUS_SESSION must live in the control-character namespace users are forbidden from"
        );
    }

    /// A Git bundle over `root`, made a git repository first if it is not one: `Bundle::create`
    /// refuses a Git root git cannot serve (issue #218). Canonical, as every production caller's is.
    fn bundle(root: &Path) -> Bundle {
        let root = crate::config::normalize_dir(root.to_path_buf());
        if !root.join(".git").exists() {
            let status = Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "NUL")
                .status()
                .expect("git runs");
            assert!(status.success(), "git init");
        }
        Bundle::create(
            &root,
            crate::config::Vcs::Git,
            "nonce-1",
            "working tree".into(),
            "captured".into(),
            Some("diff".into()),
            None,
            Limits::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_git_bundle_carries_the_checkouts_autocrlf_and_a_perforce_one_does_not_issue_135() {
        // The parent resolves core.autocrlf with the user's full config and hands the service only
        // the validated enum; the service's own runner still sees no system or global config.
        let Some(git) = crate::reviewer::on_path("git") else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let dir = temp_dir("evidence-bundle-autocrlf");
        let ok = |args: &[&str]| {
            Command::new(&git)
                .args(args)
                .current_dir(dir.as_path())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        assert!(ok(&["init", "-q"]) && ok(&["config", "core.autocrlf", "input"]));
        assert_eq!(
            bundle(dir.as_path()).worktree_autocrlf,
            Some(AutoCrlf::Input)
        );
        let p4 = Bundle::create(
            dir.as_path(),
            crate::config::Vcs::Perforce,
            "nonce-1",
            "working tree".into(),
            "captured".into(),
            Some("diff".into()),
            None,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(p4.worktree_autocrlf, None);
    }

    fn try_bundle(root: &Path) -> Result<Bundle, EvidenceError> {
        Bundle::create(
            root,
            crate::config::Vcs::Git,
            "nonce-1",
            "working tree".into(),
            "captured".into(),
            None,
            None,
            Limits::default(),
        )
    }

    /// Issue #218, follow-up comment: a root that now resolves elsewhere through a junction was
    /// moved after its caller checked it, and is refused rather than served.
    #[test]
    fn a_bundle_refuses_a_root_reached_through_a_junction() {
        let dir = temp_dir("evidence-moved-root");
        let base = crate::config::normalize_dir(dir.as_path().to_path_buf());
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        bundle(&real);
        let link = base.join("link");
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(made, "mklink /J");
        let err = try_bundle(&link).unwrap_err();
        assert_eq!(err.code, "invalid_root", "{err:?}");
        assert!(try_bundle(&real).is_ok());
    }

    /// Issue #218: every root kind -- primary, per-call worktree, companion -- is built through
    /// `Bundle::create`, so its layout check is the one that refuses for all of them.
    #[test]
    fn a_bundle_refuses_a_repository_whose_core_worktree_points_elsewhere() {
        let dir = temp_dir("evidence-bundle-core-worktree");
        let base = crate::config::normalize_dir(dir.as_path().to_path_buf());
        let (root, other) = (base.join("r"), base.join("other"));
        for d in [&root, &other] {
            fs::create_dir(d).unwrap();
            bundle(d);
        }
        let set = Command::new("git")
            .args(["config", "core.worktree"])
            .arg(&other)
            .current_dir(&root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .status()
            .is_ok_and(|s| s.success());
        assert!(set, "git config core.worktree");
        let err = try_bundle(&root).unwrap_err();
        assert_eq!(err.code, "unsafe_git_layout", "{err:?}");
    }

    #[test]
    fn dispatcher_exposes_only_closed_read_only_evidence_tools() {
        let dir = temp_dir("evidence-mcp");
        let mut core = core::Core::new(bundle(dir.as_path())).unwrap();
        let listed = handle(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            &mut core,
            Instant::now(),
        )
        .unwrap();
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        assert!(tools
            .iter()
            .all(|t| t["inputSchema"]["additionalProperties"] == false));
        assert!(tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true));
        assert!(tools.iter().all(|t| !t["name"]
            .as_str()
            .unwrap()
            .starts_with("cross_model_review")));
    }

    #[test]
    fn scope_accepts_omitted_arguments_and_unknown_tools_fail_in_band() {
        let dir = temp_dir("evidence-call");
        let mut core = core::Core::new(bundle(dir.as_path())).unwrap();
        let scope = handle(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"repository_scope"}}), &mut core, Instant::now()).unwrap();
        assert_eq!(scope["result"]["isError"], false);
        // `handle` sits below the commit point: in production `serve_requests` applies a call's
        // staged effects once the response is written (issue #197), so a test driving `handle`
        // directly has to do the same between calls.
        core.commit_pending();
        let unknown = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"cross_model_review","arguments":{}}}), &mut core, Instant::now()).unwrap();
        assert_eq!(unknown["result"]["isError"], true);
        assert_eq!(
            unknown["result"]["structuredContent"]["error"]["code"],
            "unknown_tool"
        );
        assert!(unknown["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{TOOL_ERROR_MARKER}:unknown_tool: ")));
    }

    fn stamp(method: StampMethod, byte: char) -> Drift {
        Drift::Stamp {
            method,
            sha256: std::iter::repeat_n(byte, 64).collect(),
        }
    }

    // Every way of not knowing has to produce `None` with a reason. A default `false` here is the
    // one outcome that would matter: it tells a reviewer the tree held still when nobody looked.
    #[test]
    fn drift_is_only_reported_when_two_comparable_stamps_exist() {
        let git_a = stamp(StampMethod::Git, 'a');
        let git_b = stamp(StampMethod::Git, 'b');
        let walk_a = stamp(StampMethod::Filesystem, 'a');
        let missing = Drift::unavailable("the tree was too large to scan");

        assert_eq!(compare_drift(&git_a, &git_a), (Some(false), None));
        assert_eq!(compare_drift(&git_a, &git_b).0, Some(true));
        // Same digest, different scan: the file sets are not the same file set.
        let (verdict, reason) = compare_drift(&git_a, &walk_a);
        assert_eq!(verdict, None);
        assert!(reason.unwrap().contains("different scan methods"));
        for pair in [(&missing, &git_a), (&git_a, &missing)] {
            let (verdict, reason) = compare_drift(pair.0, pair.1);
            assert_eq!(verdict, None);
            assert!(reason.is_some_and(|r| r.contains("too large")));
        }
    }

    // The reasons are formatted errors, and one of them carries a child process's diagnostics.
    // Unbounded, a chatty Git failure would fail validation and take down the `Bundle::create` that
    // was degrading gracefully -- turning the fix for issue #86 back into the bug.
    #[test]
    fn an_unavailability_reason_cannot_grow_past_what_a_bundle_accepts() {
        let shouty = Drift::unavailable("é".repeat(10_000));
        let Drift::Unavailable { reason } = &shouty else {
            panic!("expected an unavailable drift");
        };
        assert!(reason.len() <= 1024, "{} bytes", reason.len());
        shouty.validate().unwrap();
        let short = Drift::unavailable("no git");
        assert_eq!(
            match &short {
                Drift::Unavailable { reason } => reason.as_str(),
                _ => unreachable!(),
            },
            "no git",
            "a reason under the cap is stored verbatim"
        );
    }

    #[test]
    fn a_bundle_carries_an_unavailable_stamp_and_still_validates() {
        let dir = temp_dir("evidence-unavailable-bundle");
        let mut bundle = bundle(dir.as_path());
        bundle.initial_stamp = Drift::unavailable("no reviewable file list");
        bundle.validate().unwrap();
        // Round-trips through the capability file the reviewer's service reads.
        let encoded = serde_json::to_value(&bundle).unwrap();
        let decoded: Bundle = serde_json::from_value(encoded).unwrap();
        assert!(matches!(decoded.initial_stamp, Drift::Unavailable { .. }));

        bundle.initial_stamp = Drift::Stamp {
            method: StampMethod::Git,
            sha256: "not-a-digest".into(),
        };
        assert!(bundle.validate().is_err());
        bundle.initial_stamp = Drift::unavailable("");
        assert!(bundle.validate().is_err());
    }

    // Codex validates `structuredContent` against the declared output schema, so a null drift
    // verdict has to be declared as well as produced.
    #[test]
    fn the_declared_schemas_admit_an_unknown_drift_verdict() {
        for (tool, fields) in [
            (
                "repository_scope",
                vec![
                    "drifted",
                    "initial_stamp",
                    "current_stamp",
                    "drift_unavailable",
                ],
            ),
            ("repository_read", vec!["drifted", "drift_unavailable"]),
        ] {
            let schema = output_schema(tool);
            let required = schema["required"].as_array().unwrap();
            for field in fields {
                let declared = &schema["properties"][field]["type"];
                assert!(
                    declared
                        .as_array()
                        .is_some_and(|t| t.contains(&json!("null"))),
                    "{tool}.{field} must admit null, got {declared}"
                );
                assert!(
                    required.iter().any(|r| r == field),
                    "{tool}.{field} missing"
                );
            }
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    #[test]
    fn bundle_nonce_is_checked_and_unknown_fields_are_rejected() {
        let dir = temp_dir("evidence-bundle");
        let mut value = serde_json::to_value(bundle(dir.as_path())).unwrap();
        value["surprise"] = json!(true);
        assert!(serde_json::from_value::<Bundle>(value).is_err());
        assert!(validate_nonce("../bad").is_err());
    }

    #[test]
    fn cancellation_is_request_scoped_and_transport_close_is_sticky() {
        let state = RequestCancellations::default();
        let cancel = AtomicBool::new(false);

        state.begin("1".into(), &cancel);
        state.notify("2".into(), &cancel);
        assert!(!cancel.load(Ordering::Acquire));
        assert!(!state.finish(&cancel));

        state.begin("2".into(), &cancel);
        assert!(cancel.load(Ordering::Acquire));
        assert!(state.finish(&cancel));
        assert!(!cancel.load(Ordering::Acquire));

        state.begin("3".into(), &cancel);
        state.notify("3".into(), &cancel);
        assert!(cancel.load(Ordering::Acquire));
        assert!(state.finish(&cancel));
        assert!(!cancel.load(Ordering::Acquire));

        state.close_transport(&cancel);
        assert!(!state.finish(&cancel));
        assert!(cancel.load(Ordering::Acquire));
    }

    /// Issue #240: a capture at its caps fits the bundle file, and paging all of it leaves the whole
    /// configured budget for everything else, at both page sizes.
    #[test]
    fn the_largest_capture_can_be_paged_whole_without_spending_the_configured_budget() {
        let dir = temp_dir("evidence-large-change");
        // The diff cap plus the added-file and generated text, with the escapes a real diff has.
        let line = "+\tlet s = \"some \\\\ path\";\n";
        let size = crate::vcs::MAX_DIFF_BYTES + 700_000;
        let change = line.repeat(size / line.len());
        for ceiling in [CODEX_PAGE_BYTES_CEILING, CLAUDE_PAGE_BYTES_CEILING].map(Some) {
            let bundle = Bundle::create(
                dir.as_path(),
                crate::config::Vcs::Perforce,
                "nonce-1",
                "43650".into(),
                "captured".into(),
                Some(change.clone()),
                ceiling,
                Limits::default(),
            )
            .unwrap();
            let file = dir.as_path().join("nonce-1-evidence.json");
            fs::write(&file, serde_json::to_vec(&bundle).unwrap()).unwrap();
            let bundle = read_bundle(&file, "nonce-1").unwrap();
            let limits = bundle.limits.clone();

            let record = dir
                .as_path()
                .join(format!("{}-rec.jsonl", ceiling.unwrap_or(0)));
            let mut core = core::Core::new(bundle).unwrap();
            core.set_serve_record(record.clone());
            let (mut text, mut calls, mut bytes) = (String::new(), 0, 0);
            let mut args = json!({});
            loop {
                assert!(!record.exists(), "nothing is recorded before the last page");
                let page = core.call("repository_change", &args).unwrap();
                core.commit_pending();
                calls += 1;
                bytes += serde_json::to_vec(&page).unwrap().len() as u64;
                text.push_str(page["content"].as_str().unwrap());
                match page["cursor"].as_str() {
                    Some(cursor) => args = json!({ "cursor": cursor }),
                    None => break,
                }
            }
            assert!(text == change, "every byte arrives");
            assert!(limits.max_calls - calls >= Limits::default().max_calls);
            assert!(limits.max_total_bytes - bytes >= Limits::default().max_total_bytes);
            let recorded = fs::read_to_string(&record).unwrap();
            assert_eq!(recorded.lines().count(), 1, "{recorded}");
            assert!(recorded.contains("\"terminal\":true"), "{recorded}");
        }
    }

    /// On git the change is `repository_diff`, so this tool must never leave a record that could
    /// clear the approval floor.
    #[test]
    fn repository_change_on_a_git_bundle_records_nothing() {
        let dir = temp_dir("evidence-git-change");
        let mut core = core::Core::new(bundle(dir.as_path())).unwrap();
        let record = dir.as_path().join("rec.jsonl");
        core.set_serve_record(record.clone());
        let page = core.call("repository_change", &json!({})).unwrap();
        core.commit_pending();
        assert_eq!(page["complete"], true);
        assert!(!record.exists());
    }

    #[test]
    fn maximum_change_page_fits_the_mcp_envelope_without_payload_duplication() {
        let dir = temp_dir("evidence-max-change");
        let mut bundle = bundle(dir.as_path());
        bundle.change = Some("x".repeat(bundle.limits.max_change_bytes as usize));
        let max_response = bundle.limits.max_response_bytes as usize;
        let max_change = bundle.limits.max_change_bytes;
        let mut core = core::Core::new(bundle).unwrap();
        let response = handle(
            &json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"repository_change","arguments":{"limit_bytes":max_change}}
            }),
            &mut core,
            Instant::now(),
        )
        .unwrap();
        let encoded = serde_json::to_vec(&response).unwrap();
        assert!(
            encoded.len() <= max_response,
            "{} > {max_response}",
            encoded.len()
        );
        assert_eq!(
            response["result"]["content"][0]["text"],
            "Repository evidence returned in structuredContent."
        );
        assert_eq!(
            response["result"]["structuredContent"]["content"]
                .as_str()
                .unwrap()
                .len(),
            max_change as usize
        );
    }
}
