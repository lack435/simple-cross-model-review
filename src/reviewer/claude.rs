//! Claude Code adapter (`claude -p`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;

use super::{Headroom, HeadroomLevel, Invocation, Parsed, Reviewer, RunOutcome};
use crate::config::{Config, ReviewerSpec};
use crate::errors::{self, Failure};
use crate::metrics::Usage;

/// Tools removed outright rather than merely denied, so the model has no write
/// affordance to attempt in the first place.
const DENIED_TOOLS: &str = "Edit,Write,NotebookEdit";

pub struct ClaudeReviewer;

impl Reviewer for ClaudeReviewer {
    fn auth_check(
        &self,
        bin: &Path,
        cfg: &Config,
        spec: &ReviewerSpec,
        cancel: &AtomicBool,
    ) -> Result<String, Failure> {
        // Profile: refuse an unauthorized non-ambient profile (the `?`), and for an authorized one run
        // the check in a controlled environment against that home. This is only a *liveness* gate
        // (signed-in), which is cacheable; the identity + auth-method assertion is NOT done here — it
        // must re-run on every spawn (a cached subscription check could miss a later method downgrade),
        // so it lives in the per-spawn preflight in the worker. Ambient leaves the environment
        // untouched -- byte-for-byte today's behaviour.
        let home = cfg.resolve_authorized_home(spec)?;
        let out = run_auth_status(bin, cfg, home.as_deref(), cancel)?;

        // A cancelled probe reports CANCELLED, not a misclassified auth failure: `run` kills the
        // child on cancellation, leaving `success` false and the output partial, which the checks
        // below would otherwise read as "not signed in".
        if out.cancelled {
            return Err(errors::cancelled());
        }

        // `claude auth status` prints JSON on success.
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(out.stdout.trim()) {
            let logged_in = map
                .get("loggedIn")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !logged_in {
                return Err(errors::not_authenticated("claude", out.diagnostics()));
            }
            let method = map
                .get("authMethod")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let account = map
                .get("email")
                .and_then(Value::as_str)
                .or_else(|| map.get("orgName").and_then(Value::as_str))
                .unwrap_or("unknown account");
            return Ok(format!("signed in via {method} as {account}"));
        }

        if out.success {
            // Unrecognised but successful output: trust the exit code rather than
            // blocking a review over a format change.
            return Ok("signed in (auth status output was not recognised)".to_string());
        }
        Err(errors::not_authenticated("claude", out.diagnostics()))
    }

    fn invocation(
        &self,
        cfg: &Config,
        spec: &ReviewerSpec,
        bin: &Path,
        resume: Option<&str>,
        _tmp_id: &str,
        evidence: Option<&super::EvidenceInvocation<'_>>,
        pinned_home: Option<&crate::config::AuthorizedHome>,
    ) -> std::io::Result<Invocation> {
        let mut cmd = Command::new(bin);
        // Run from a neutral, non-git directory when it is safe and beneficial to (see
        // `claude_neutral_target` and `docs/resume-cache-cwd-invalidation.md`): Claude Code
        // derives a per-invocation git context from its cwd, which the parent agent's
        // between-turn commits change, invalidating the reviewer's cached conversation. Running
        // outside the repo removes that context so a resume stays cache-read-cheap. When it
        // switches, the read scope moves from the relative `./**` (which would now point at the
        // neutral dir) to absolute rules pinned to `cfg.cwd`.
        // An in-scope Claude (evidence present -- the parent sets it only when
        // `claude_evidence_enabled` holds) runs from the verified-empty sterile directory the
        // parent built, reading the repo through absolute rules pinned to `cfg.cwd`, on either
        // backend. Without evidence, the git-only neutral-cwd optimisation or the project cwd
        // applies. Fail closed rather than run a granular-flag Claude in the project cwd, which
        // would re-open the f2 configuration-contamination risk.
        let evidence_rules;
        let neutral;
        let (cwd, allowed_tools): (&Path, &[String]) = if let Some(ev) = evidence {
            evidence_rules =
                super::claude_absolute_read_rules(cfg, spec.reviewer).map_err(|why| {
                    std::io::Error::other(format!(
                        "in-scope Claude evidence present without absolute read rules \
                         (inconsistent state): {why}"
                    ))
                })?;
            let dir = ev.sterile_dir.ok_or_else(|| {
                std::io::Error::other(
                    "in-scope Claude evidence is missing its sterile working directory",
                )
            })?;
            (dir, evidence_rules.as_slice())
        } else {
            neutral = super::claude_neutral_target(cfg, spec.reviewer);
            match &neutral {
                Some((dir, rules)) => (dir.as_path(), rules.as_slice()),
                None => (cfg.cwd.as_path(), &cfg.allowed_tools),
            }
        };
        cmd.current_dir(cwd);
        // Profile: for an authorized non-ambient profile, run in a controlled environment against
        // that home (so the review bills the profile account, and no inherited provider-auth
        // variable can override it). Ambient leaves the environment untouched. An unauthorized
        // profile cannot reach here -- the review path is refused upstream by
        // `resolve_authorized_home` -- but map its `Failure` defensively rather than panic.
        // The account pinned for this attempt, never a fresh resolve: see the trait doc.
        if let Some(home) = pinned_home {
            super::apply_controlled_env(&mut cmd, "CLAUDE_CONFIG_DIR", &home.home);
        }
        cmd.arg("-p");
        // stream-json is used when the usage gate is armed (to read the rate_limit_event) OR for an
        // in-scope evidence review (so the section-7 gate can observe evidence tool-call success from
        // the CLI's own structured events). Its terminal `result` event carries the same review the
        // buffered document does. `--verbose` is required with `-p` + `stream-json`.
        if cfg.chain_gates_on_usage() || evidence.is_some() {
            cmd.args(["--output-format", "stream-json", "--verbose"]);
        } else {
            cmd.args(["--output-format", "json"]);
        }
        cmd.args(["--model", &spec.model]);
        cmd.args(["--effort", &spec.effort]);
        // dontAsk denies anything outside the allow-list instead of prompting, so a
        // non-interactive run can neither hang nor escalate.
        cmd.args(["--permission-mode", "dontAsk"]);
        cmd.args(["--tools", &cfg.tools]);
        // One argument per rule: a project path containing a space or comma would
        // otherwise be split into fragments by the CLI's list parsing.
        cmd.arg("--allowed-tools");
        for rule in allowed_tools {
            cmd.arg(rule);
        }
        // In scope, allow-list the evidence server in the SAME --allowed-tools list. Under
        // --permission-mode dontAsk the MCP tools are otherwise denied even though they connect
        // (verified in Phase 0); a server-level entry allows all seven repository_* tools.
        // One entry per evidence server, so a declared companion repository's server (issue #167)
        // is allowed exactly as the working root's is, and an undeclared one is never listed.
        if let Some(ev) = evidence {
            for (server, _, _) in ev.servers() {
                cmd.arg(format!("mcp__{server}"));
            }
        }
        cmd.args(["--disallowed-tools", DENIED_TOOLS]);
        // Isolation posture. The whole thing keys on `evidence` (the plan's `evidence_enabled`
        // predicate, set by the parent only for the in-scope shell-less path), NOT on a bare
        // `cfg.isolate_reviewer` -- gating the flag swap on the broader condition would strip
        // --safe-mode from a shell-enabled Claude still sitting in the project cwd (plan f7).
        if let Some(ev) = evidence {
            // In scope: replace --safe-mode with granular flags (--safe-mode would disable MCP;
            // --bare would break OAuth) and attach the evidence server. The sterile cwd removes the
            // reviewed repo's config surface, so disabling hooks, slash-commands/skills and auto-
            // memory, plus strict MCP, is the equivalent isolation for the properties that matter.
            cmd.args([
                "--settings",
                "{\"disableAllHooks\":true,\"autoMemoryEnabled\":false}",
            ]);
            cmd.arg("--disable-slash-commands");
            cmd.arg("--strict-mcp-config");
            let mcp = ev.mcp_config_file.ok_or_else(|| {
                std::io::Error::other("in-scope Claude evidence is missing its --mcp-config file")
            })?;
            cmd.arg("--mcp-config");
            cmd.arg(mcp);
        } else if cfg.isolate_reviewer {
            // Out of scope (shell-enabled / non-qualifying isolated Claude): keep today's behaviour.
            // The tool allow-list is not the only way a repository can get code to run: a committed
            // `.claude/settings.json` hook runs automatically with no tool call. --safe-mode disables
            // hooks, settings, plugins, skills, commands and MCP servers while leaving auth, model
            // selection and the shell working, so this reviewer self-serves via git from the project
            // cwd as before. (--bare would also do it but redefines auth to API-key-only, breaking
            // subscription sign-in, which is why the in-scope path uses granular flags instead.)
            cmd.arg("--safe-mode");
            // Redundant under --safe-mode, kept so MCP isolation does not silently depend on one
            // flag's exact scope.
            cmd.arg("--strict-mcp-config");
        }
        if let Some(session_id) = resume {
            cmd.args(["--resume", session_id]);
        }
        Ok(Invocation {
            command: cmd,
            last_message_file: None,
        })
    }

    fn parse(
        &self,
        cfg: &Config,
        spec: &ReviewerSpec,
        out: &RunOutcome,
        _last_message_file: Option<&Path>,
    ) -> Result<Parsed, Failure> {
        // Armed (usage-observing) runs and in-scope evidence runs use `--output-format stream-json`,
        // a JSONL event stream rather than one buffered document, so they take the JSONL path below.
        // A disarmed, non-evidence run is byte-for-byte the buffered `json` path this reviewer has
        // always used.
        if cfg.chain_gates_on_usage() || claude_evidence_enabled(cfg, spec) {
            return parse_stream_json(spec, out);
        }
        // The review is stdout-only for this reviewer, so a stdout that hit the cap is
        // not a parse failure to diagnose -- it is a document with its end missing, and
        // saying so is the only accurate report available.
        let parsed: Value = serde_json::from_str(out.stdout.trim()).map_err(|_| {
            if let Some(truncated) = super::truncation_failure(spec, out) {
                truncated
            } else if out.success {
                errors::empty_review("claude", out.diagnostics())
            } else if lock_diagnostic_present(out, None) {
                // Intercepted ahead of the generic classifier, whose "oauth token" match would
                // answer the refresh-lock collision with a re-login (issue #166) -- but only to
                // keep that wrong remediation away. The retryable REVIEWER_BUSY is not available
                // on this path at all.
                //
                // Busy is justified by one thing, "no model call ran", because `tools` clears the
                // call's findings marker on the strength of it. `oauth_refresh_locked`
                // establishes that from an `assistant` event or a result's `num_turns`, and this
                // branch has neither: buffered mode emits a single document at the end, and we
                // are here because that document did not parse. Empty stdout is then absence of
                // evidence rather than proof -- the CLI can advance the conversation and die
                // before emitting anything -- so claiming busy would clear the marker for a turn
                // that may have advanced. That is the one mistake here worth failing closed
                // against, so the whole branch reports the crash it is, carrying the CLI's own
                // diagnostic, which says the collision is usually transient.
                //
                // This reverses the buffered half of #166 (its review f2), which read empty
                // stdout as that proof. The stream path keeps busy: there the evidence is real.
                // The terminal conditions are not re-checked here -- `collect_run` routes a
                // cancelled, timed-out or policy-stalled turn to `failure_for` before any parser.
                errors::reviewer_crashed("claude", out.exit, out.diagnostics())
            } else {
                super::failure_for(cfg, spec, out)
            }
        })?;
        from_result_document(spec, out, &parsed)
    }

    /// Armed runs raise the stdout byte cap (`stream-json` carries the review text more than
    /// once), add a line cap, and terminate the child at either bound. Disarmed keeps the
    /// historic retain-and-drain default.
    fn output_limits(&self, cfg: &Config, spec: &ReviewerSpec) -> super::StdoutLimits {
        // The evidence path also streams (it must, for the section-7 gate), so it takes the raised
        // caps too. Keyed on the same `claude_evidence_enabled(cfg, spec)` predicate as invocation
        // and parse, so streaming caps and the stream parser never disagree (review f3).
        let streams = cfg.chain_gates_on_usage() || claude_evidence_enabled(cfg, spec);
        if streams {
            super::StdoutLimits {
                max_bytes: super::MAX_ARMED_STREAM_BYTES,
                max_lines: super::MAX_ARMED_STREAM_LINES,
                terminate_at_cap: true,
            }
        } else {
            super::StdoutLimits::default_retain()
        }
    }

    /// Claude reports headroom as a `rate_limit_event` in its `stream-json` output. When the
    /// chain is armed the invocation uses `stream-json` (so the event is present); otherwise the
    /// buffered `json` document carries none and this yields `Unknown`. Reads only the CLI-owned
    /// event fields, never model prose. See `docs/usage-remaining-gate.md`.
    fn observe_headroom(&self, _cfg: &Config, _spec: &ReviewerSpec, out: &RunOutcome) -> Headroom {
        last_rate_limit_event(&out.stdout)
            .map(headroom_from_rate_limit_event)
            .unwrap_or(Headroom::Unknown)
    }

    /// The effective read home is the config-home *directory* selected for `spec` — an authorized
    /// profile's home, else the ambient home, `None` for an unauthorized/unresolvable profile. It is
    /// the directory (not the `.claude.json` file): `fingerprint_at` appends `.claude.json` itself, so
    /// the default `account_fingerprint` and the gate's reread both land on `<home>/.claude.json` once,
    /// never a doubled `.claude.json/.claude.json` (issue #81). Threaded through
    /// [`super::home_for_reads`] so the read cannot cross an account-authorization boundary.
    fn effective_read_home(&self, cfg: &Config, spec: &ReviewerSpec) -> Option<PathBuf> {
        super::home_for_reads(cfg, spec, ambient_claude_home)
    }

    /// Read the account uuid straight from `home/.claude.json`, without the authorization seam — the
    /// `oauthAccount.accountUuid` (with the org uuid to disambiguate), never the credentials in
    /// `~/.claude/.credentials.json`.
    fn fingerprint_at(&self, home: &Path) -> Option<String> {
        claude_account_id(&home.join(".claude.json"))
    }

    /// The per-spawn identity+method probe: run `claude auth status` under the controlled environment
    /// against `home` (for the method), and read the account from `home/.claude.json`. Runs on every
    /// profile spawn, never cached. A cancelled probe reports CANCELLED; unrecognised output fails
    /// closed.
    fn resolve_home_identity(
        &self,
        bin: &Path,
        cfg: &Config,
        home: &Path,
        cancel: &AtomicBool,
    ) -> Result<super::ResolvedIdentity, Failure> {
        let out = run_auth_status(bin, cfg, Some(home), cancel)?;
        claude_identity_from_status(&out, &home.join(".claude.json"))
    }

    /// `claude auth login --claudeai` (subscription/browser OAuth), under the controlled environment
    /// with `CLAUDE_CONFIG_DIR` pointed at the staging dir. Never `--console` (API billing).
    fn login_command(&self, bin: &Path, home: &Path) -> Result<Command, Failure> {
        let mut cmd = Command::new(bin);
        super::apply_controlled_env(&mut cmd, "CLAUDE_CONFIG_DIR", home);
        cmd.arg("auth").arg("login").arg("--claudeai");
        Ok(cmd)
    }

    /// Claude's `auth login` shows an authorization **code** the human pastes back into stdin (verified
    /// by the no-token probe: the browser redirects to a hosted page, not a localhost callback), so it
    /// needs the interactive code-paste flow.
    fn login_mode(&self) -> super::LoginMode {
        super::LoginMode::CodePaste
    }

    /// Claude writes the account file `.claude.json` (read handle-relative for the fingerprint) and the
    /// OAuth secret `.credentials.json`. The account file is first (f-a5). Both are **required** by
    /// setup (f6) as direct children of `CLAUDE_CONFIG_DIR`. NOTE: that `.credentials.json` lands as a
    /// direct child (rather than under a `.claude/` subdir) is a **version-pinned assumption validated
    /// by `smoke.ps1`** — if a supported Claude version places it elsewhere, provisioning fails closed
    /// ("did not write .credentials.json") rather than authorizing an incomplete home, and this list is
    /// the single place to correct it.
    fn credential_files(&self) -> &'static [&'static str] {
        &[".claude.json", ".credentials.json"]
    }

    /// Confirm identity for setup: the **method** from an isolated `claude auth status` run from the
    /// owned scratch cwd (f-r2.6), the **account** from a **handle-relative** read of `.claude.json`
    /// through the held home (f-a5).
    fn confirm_setup_identity(
        &self,
        bin: &Path,
        _cfg: &Config,
        home: &crate::profile::SecuredProfileDir,
        scratch_cwd: &Path,
        cancel: &AtomicBool,
    ) -> Result<super::ResolvedIdentity, Failure> {
        let mut cmd = Command::new(bin);
        cmd.current_dir(scratch_cwd);
        super::apply_controlled_env(&mut cmd, "CLAUDE_CONFIG_DIR", &home.path);
        // Mandatory isolation for the setup probe (not conditional on cfg.isolate_reviewer).
        cmd.arg("--safe-mode");
        cmd.arg("--strict-mcp-config");
        cmd.arg("auth").arg("status");
        let out = super::run(cmd, "", Duration::from_secs(30), cancel).map_err(|e| {
            errors::spawn_failed("claude", &bin.display().to_string(), e.to_string())
        })?;
        let status = claude_trustworthy_status(&out)?;
        let bytes = home
            .read_credential(std::ffi::OsStr::new(".claude.json"))
            .map_err(|e| {
                errors::profile_identity_mismatch(
                    "claude",
                    &format!("could not read the provisioned account file: {e}"),
                )
            })?;
        let account = claude_account_from_bytes(&bytes).ok_or_else(|| {
            errors::profile_identity_mismatch(
                "claude",
                "the provisioned config file has no oauth account uuid",
            )
        })?;
        claude_resolve_identity_acct(&status, account)
    }
}

/// Validate a `claude auth status` outcome and resolve the profile's identity, or fail closed.
///
/// Split from [`resolve_home_identity`](ClaudeReviewer::resolve_home_identity) so its trustworthiness
/// guards are unit-testable without spawning the CLI. Identity is resolved **only** from output that
/// is complete and successful: a cancelled, failed, timed-out, truncated, incomplete, or lossily
/// decoded run — even one whose partial stdout happens to parse with plausible method/account fields —
/// is refused (f2), as is a home that is not explicitly signed in (`loggedIn == true`, mirroring the
/// liveness gate). Only then is the method/account read via [`claude_resolve_identity`].
fn claude_identity_from_status(
    out: &RunOutcome,
    account_path: &Path,
) -> Result<super::ResolvedIdentity, Failure> {
    let status = claude_trustworthy_status(out)?;
    claude_resolve_identity(&status, account_path)
}

/// The trustworthy-output guards on a `claude auth status` run, returning the parsed, signed-in status
/// document. Shared by the review-path probe and the setup confirmation so both refuse a cancelled,
/// failed, timed-out, truncated, or not-signed-in run identically (f2).
fn claude_trustworthy_status(out: &RunOutcome) -> Result<Value, Failure> {
    if out.cancelled {
        return Err(errors::cancelled());
    }
    if !out.success
        || out.timed_out
        || out.stdout_truncated
        || out.stdout_incomplete
        || out.stdout_lossy
    {
        return Err(errors::profile_identity_mismatch(
            "claude",
            "the profile `auth status` did not complete with trustworthy output (it failed, timed \
             out, was truncated, or decoded lossily); refusing to resolve identity from it",
        ));
    }
    let status: Value = serde_json::from_str(out.stdout.trim()).map_err(|_| {
        errors::profile_identity_mismatch(
            "claude",
            "the profile `auth status` output was not valid JSON",
        )
    })?;
    if status.get("loggedIn").and_then(Value::as_bool) != Some(true) {
        return Err(errors::profile_identity_mismatch(
            "claude",
            "the profile home is not signed in",
        ));
    }
    Ok(status)
}

/// Run `claude auth status` for `home` (an authorized profile home, or `None` for ambient) under the
/// same isolation and controlled environment a review uses, returning the raw outcome. Shared by the
/// liveness gate in [`auth_check`](ClaudeReviewer::auth_check) and the per-spawn identity probe in
/// [`resolve_home_identity`](ClaudeReviewer::resolve_home_identity) so both run the CLI identically.
fn run_auth_status(
    bin: &Path,
    cfg: &Config,
    home: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<RunOutcome, Failure> {
    let mut cmd = Command::new(bin);
    // Isolated and run outside the project, like `invocation`: the reviewer CLI must never load the
    // reviewed repository's configuration, and this runs before every review and on every status call.
    cmd.current_dir(super::neutral_dir(cfg));
    if let Some(home) = home {
        super::apply_controlled_env(&mut cmd, "CLAUDE_CONFIG_DIR", home);
    }
    if cfg.isolate_reviewer {
        cmd.arg("--safe-mode");
        cmd.arg("--strict-mcp-config");
    }
    cmd.arg("auth").arg("status");
    super::run(cmd, "", Duration::from_secs(30), cancel)
        .map_err(|e| errors::spawn_failed("claude", &bin.display().to_string(), e.to_string()))
}

/// Turn a Claude result document — from the buffered `json` path or the terminal `result`
/// event of the armed `stream-json` path — into a `Parsed`. Classification reads only the CLI's
/// own structured fields; `result` is the review *content*, never evidence.
fn from_result_document(
    spec: &ReviewerSpec,
    out: &RunOutcome,
    parsed: &Value,
) -> Result<Parsed, Failure> {
    {
        let session_id = super::normalize_session_id(
            parsed
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
        );
        let text = parsed
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let is_error = parsed
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_error || !out.success {
            if oauth_refresh_locked(out, Some(parsed)) {
                return Err(errors::reviewer_busy("claude", out.diagnostics()));
            }
            // The collision, but without proof that no model turn ran: a document whose
            // `num_turns` is absent or not a number, or a stream that showed a turn. Neither
            // verdict is true, so report the crash rather than let `classify` answer a transient
            // lock with a re-login (round-3 review f4).
            if lock_diagnostic_present(out, Some(parsed)) {
                return Err(errors::reviewer_crashed(
                    "claude",
                    out.exit,
                    out.diagnostics(),
                ));
            }
            let subtype = parsed.get("subtype").and_then(Value::as_str).unwrap_or("");

            // Evidence must contain nothing the model wrote: a partial review mentioning
            // line 429, or the phrase "does not support", would otherwise be reported as
            // RATE_LIMITED or MODEL_UNAVAILABLE, sending the user off to edit --model over
            // a coincidence in prose.
            //
            // Note what does NOT qualify: `out.diagnostics()`, because it appends raw
            // stdout and stdout here *is* the result JSON. An earlier version of this
            // split used it and so still classified the review text -- dropping the
            // explicit re-append of `text` achieved nothing on its own. Only stderr and
            // fields the CLI itself owns are evidence.
            let mut evidence = out.stderr.trim().to_string();
            if !subtype.is_empty() {
                evidence = format!("subtype: {subtype}\n{evidence}");
            }
            if let Some(status) = parsed.get("api_error_status").filter(|v| !v.is_null()) {
                evidence = format!("api_error_status: {status}\n{evidence}");
            }
            // Other CLI-owned structured fields that can carry an actionable failure reason (a
            // rate limit surfaced only here, say). Structured metadata, not model prose, so they
            // are evidence; the review text never is (round-1-impl finding f3).
            for field in ["stop_reason", "terminal_reason"] {
                if let Some(v) = parsed
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    evidence = format!("{field}: {v}\n{evidence}");
                }
            }

            // The review text is still shown, just never matched against.
            let mut detail = evidence.clone();
            if !text.is_empty() {
                detail = format!("{detail}\n\n{text}");
            }
            // An expired resume target is detected inside `classify`, which every failure
            // path reaches -- including the one where stdout never parses.
            return Err(errors::classify(
                "claude",
                &spec.model,
                &spec.effort,
                out.exit,
                &evidence,
                &detail,
            ));
        }

        if text.is_empty() {
            return Err(errors::empty_review("claude", out.diagnostics()));
        }

        // Gated on either stream. An earlier revision gated on stderr alone, reasoning that
        // a truncated stdout could not have parsed -- but it can: a complete result
        // document followed by enough trailing whitespace to reach the cap trims back to
        // valid JSON, with bytes discarded after it. The review is intact in that case, so
        // this is a warning and not a failure, but the cap was hit and the README promises
        // that is never silent.
        let mut warnings = Vec::new();
        if out.truncated() {
            warnings.push(
                "The reviewer produced more output than the collection cap allows, so its \
                 output was truncated. The review itself parsed as a complete document, so it \
                 is intact, but anything the reviewer wrote beyond the cap is lost and output \
                 at that volume is abnormal."
                    .to_string(),
            );
        }

        let denials = collect_denials(parsed);
        let denial_count = parsed
            .get("permission_denials")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);

        Ok(Parsed {
            text,
            session_id,
            denials,
            denial_count,
            // Claude's denials come from the final result document. If stdout hit the cap the
            // document does not parse and this returns OUTPUT_TRUNCATED above, so a count that
            // reaches here counted the whole document -- it is never a floor.
            denial_count_is_floor: false,
            warnings,
            usage: collect_usage(parsed),
            // Claude's result document describes the turn that just ran, not the
            // conversation. Verified by the fields themselves: `num_turns` is this
            // invocation's model-call count, and a resumed turn does not inherit the
            // previous one's totals.
            usage_is_cumulative: false,
            // Where this run left the conversation, for a later rewind (issue #209). Only a
            // stream-json run has `assistant` events; the buffered document has none, so it
            // yields `None`, which means no rewind.
            rewind_point: last_assistant_uuid(&out.stdout),
        })
    }
}

/// The top-level `uuid` of the last stream-json `assistant` event in `stdout`: the point
/// `--resume-session-at` rewinds a conversation to, keeping that message and everything before it
/// (verified for issue #209; the API `message.id` does not work there). `None` when there is no such
/// event, as in buffered `--output-format json` output.
pub(crate) fn last_assistant_uuid(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("assistant"))
        .filter_map(|v| v.get("uuid").and_then(Value::as_str).map(str::to_string))
        .find(|u| !u.trim().is_empty())
}

/// Make a resumed Claude invocation a **rewound** one (issue #209): continue the conversation only
/// up to the assistant message `uuid`, as a fork under a new session id, so the original
/// conversation is left untouched. `--resume-session-at` is not in `claude --help`; its behaviour
/// with `--fork-session` was verified with real calls (see `docs/cancel-rewind-plan.md`).
pub(crate) fn add_rewind_args(cmd: &mut Command, uuid: &str) {
    cmd.args(["--resume-session-at", uuid, "--fork-session"]);
}

/// Parse the armed `--output-format stream-json` JSONL stream into a `Parsed`, enforcing the
/// armed truncation contract at read time. `result` (model prose) is used only as content; a
/// `rejected` rate-limit event is mapped to `RATE_LIMITED` so the reactive chain still advances;
/// classification never runs raw stdout through the generic classifier. See
/// `docs/usage-remaining-gate.md`.
/// Whether this Claude turn is the in-scope evidence path (plan section 0): a **profile-pinned**,
/// shell-less, default-rules, isolated Claude, on git (with cwd at the git top-level) or Perforce. This is
/// THE eligibility decision -- the parent gates evidence setup on it, and `parse`, `output_limits`,
/// the capability preamble, and the argv tests all key on it too, so every one of them agrees for a
/// given `(cfg, spec)` (review f3, the profile-dimension analogue of f7's single-predicate rule). The
/// profile requirement is review f2: an ambient Claude has no controlled config home, so it keeps
/// `--safe-mode` and gets no evidence. A named profile that reached here is authorized (an
/// unauthorized one is refused upstream), so `!Ambient` is equivalent to the parent's
/// `authorized_start.is_some()`.
///
/// It does not depend on the git-only neutral-cwd optimisation (`claude_neutral_target`): the
/// evidence path runs from the sterile directory on either backend (issue #136).
pub(crate) fn claude_evidence_enabled(cfg: &Config, spec: &ReviewerSpec) -> bool {
    claude_evidence_ineligibility(cfg, spec).is_none()
}

/// Why `spec` is not on the in-scope evidence path, worded for an operator; `None` when it is.
/// The single source of [`claude_evidence_enabled`], so a diagnostic can never name a different
/// reason than the one that actually decided.
pub(crate) fn claude_evidence_ineligibility(
    cfg: &Config,
    spec: &ReviewerSpec,
) -> Option<&'static str> {
    if spec.reviewer != crate::config::ReviewerKind::Claude {
        return Some("it is not a Claude reviewer");
    }
    if matches!(spec.profile, crate::profile::ProfileSelector::Ambient) {
        return Some("no Claude profile is pinned (--claude-profile), so it runs ambient");
    }
    super::claude_absolute_read_rules(cfg, spec.reviewer).err()
}

/// Evidence-service health read from the reviewer's `stream-json`, for the section-7 (f4) gate.
///
/// `content_call_succeeded` is set once a non-`repository_scope` `repository_*` call returns a
/// non-error `tool_result` -- proof the reviewer actually pulled change/tree evidence.
/// `transport_error` is set only for an error result that was not an in-band application response
/// from the evidence server. The server tags its own errors because Claude Code flattens away their
/// structured error code; without that provenance, ordinary model mistakes such as `not_found` or
/// `invalid_arguments` are indistinguishable from a disconnect and used to poison an otherwise
/// complete review. Unknown/unmarked error shapes still fail closed. The whole stream is read so a
/// success followed by a later transport failure cannot slip through.
///
/// The other fields exist only to say *why* a thin-capture review fell short (issue #203); they
/// never change the verdict `is_ok` gives.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct EvidenceHealth {
    pub content_call_succeeded: bool,
    pub transport_error: bool,
    application_error_codes: Vec<String>,
    /// `tool: bounded error text`, one per transport/unknown error, in stream order.
    transport_errors: Vec<String>,
    /// Content calls whose `tool_result` never appeared in the stream.
    unanswered_content_calls: Vec<String>,
    /// A `repository_scope` call answered. It returns no content, so it never clears the gate.
    scope_call_succeeded: bool,
    /// Built-in Read/Grep/Glob calls. They read real files, but outside the evidence service, so
    /// the gate does not count them.
    builtin_read_calls: usize,
}

/// Why a thin-capture review fell short of the section-7 gate, from the turn's own tool events.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EvidenceShortfall {
    /// One clause naming what happened, to follow "the captured change was ... and".
    pub what: String,
    /// An explicit transport failure was seen. Anything less is not called a service fault, because
    /// the stream cannot tell a lost call from a CLI that simply stopped.
    pub service_fault: bool,
}

/// At most this many named tools or codes in a shortfall clause.
const MAX_SHORTFALL_ITEMS: usize = 5;
/// Bound on the error text kept from one transport failure.
const MAX_TRANSPORT_ERROR_CHARS: usize = 160;

fn bounded_list(items: &[String]) -> String {
    let mut out = items
        .iter()
        .take(MAX_SHORTFALL_ITEMS)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > MAX_SHORTFALL_ITEMS {
        out.push_str(&format!("; +{} more", items.len() - MAX_SHORTFALL_ITEMS));
    }
    out
}

impl EvidenceHealth {
    /// What kept a thin-capture turn from clearing the gate. Meaningful only when `is_ok` is false.
    /// A failed transport is named first because it condemns the turn even beside a success.
    pub(crate) fn shortfall(&self) -> EvidenceShortfall {
        let (what, service_fault) = if self.transport_error {
            (
                format!(
                    "an evidence call failed outside the evidence service's own responses, which \
                     is treated as a transport failure ({})",
                    bounded_list(&self.transport_errors)
                ),
                true,
            )
        } else if !self.unanswered_content_calls.is_empty() {
            (
                format!(
                    "a content evidence call has no result in the reviewer's output ({}), which \
                     does not show whether the service or the CLI lost it",
                    bounded_list(&self.unanswered_content_calls)
                ),
                false,
            )
        } else if !self.application_error_codes.is_empty() {
            (
                format!(
                    "the evidence service answered, but only with in-band tool errors, so no call \
                     returned content ({})",
                    bounded_list(&self.application_error_codes)
                ),
                false,
            )
        } else if self.scope_call_succeeded {
            (
                "the reviewer called only `repository_scope`, which returns no content".to_string(),
                false,
            )
        } else if self.builtin_read_calls > 0 {
            (
                format!(
                    "the reviewer made no `repository_*` content call: it used only built-in \
                     Read/Grep/Glob ({} call(s)), which this check does not count",
                    self.builtin_read_calls
                ),
                false,
            )
        } else {
            (
                "the reviewer made no tool calls this turn".to_string(),
                false,
            )
        };
        EvidenceShortfall {
            what,
            service_fault,
        }
    }

    /// Whether a thin-capture review may be trusted: real content evidence was obtained and the
    /// evidence transport stayed usable. In-band application errors are visible to the reviewer and
    /// do not make the service unavailable.
    pub(crate) fn is_ok(&self) -> bool {
        self.content_call_succeeded && !self.transport_error
    }

    /// Tell the caller about evidence calls that answered in-band without returning the requested
    /// content. Codes are server-controlled and bounded by the evidence call limit; aggregate them
    /// so the warning stays compact even when the reviewer retries.
    pub(crate) fn warnings(&self) -> Vec<String> {
        if self.application_error_codes.is_empty() {
            return Vec::new();
        }
        let mut counts = BTreeMap::<&str, usize>::new();
        for code in &self.application_error_codes {
            *counts.entry(code).or_default() += 1;
        }
        let summary = counts
            .into_iter()
            .map(|(code, count)| {
                if count == 1 {
                    code.to_string()
                } else {
                    format!("{code} x{count}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        vec![format!(
            "The repository evidence service answered {} tool call(s) with in-band tool errors \
             ({summary}). These were application responses, not transport failures; the reviewer \
             received each error, but the requested content from those calls was not returned.",
            self.application_error_codes.len()
        )]
    }
}

/// Recover the server-controlled error code from the text Claude Code preserves in `stream-json`.
/// Anything without the exact origin marker is not guessed at: it remains a transport/infrastructure
/// error and fails closed. Accept both today's flattened string and a future client that preserves
/// the MCP content-block array.
fn evidence_application_error_code(item: &Value) -> Option<String> {
    fn from_text(text: &str) -> Option<String> {
        let tagged = text.strip_prefix(crate::evidence::TOOL_ERROR_MARKER)?;
        let tagged = tagged.strip_prefix(':')?;
        let (code, _) = tagged.split_once(": ")?;
        (!code.is_empty()
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
        .then(|| code.to_string())
    }

    match item.get("content")? {
        Value::String(text) => from_text(text),
        Value::Array(blocks) => blocks.iter().find_map(|block| {
            (block.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| block.get("text").and_then(Value::as_str))
                .flatten()
                .and_then(from_text)
        }),
        _ => None,
    }
}

/// Read evidence-call health from the CLI's structured `tool_use`/`tool_result` events (never
/// reviewer prose): `tool_use` carries the tool `name` and an `id`; the matching `tool_result`
/// carries that `id` as `tool_use_id` and `is_error` (absent on success).
pub(crate) fn claude_evidence_health(stdout: &str) -> EvidenceHealth {
    use std::collections::HashSet;
    // `mcp__<server>__<tool>`, where `<server>` is any of this turn's evidence servers: the
    // working root's or a companion repository's (issue #167).
    let evidence_tool = |name: &str| -> Option<String> {
        let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
        crate::evidence::is_evidence_server(server).then(|| tool.to_string())
    };
    // tool_use ids: all evidence calls by tool, and the content (non-scope) subset, in first-seen
    // order so a report of them is stable. Built-ins by id, since a CLI may repeat an event.
    let mut evidence_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut content_ids: Vec<String> = Vec::new();
    let mut builtin_ids: HashSet<String> = HashSet::new();
    let mut answered: HashSet<String> = HashSet::new();
    let mut health = EvidenceHealth::default();
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let content = value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array);
        let Some(content) = content else { continue };
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    let id = item.get("id").and_then(Value::as_str);
                    let Some(tool) = evidence_tool(name) else {
                        if let (true, Some(id)) = (matches!(name, "Read" | "Grep" | "Glob"), id) {
                            builtin_ids.insert(id.to_string());
                        }
                        continue;
                    };
                    if let Some(id) = id {
                        if tool.starts_with("repository_")
                            && tool != "repository_scope"
                            && !evidence_ids.contains_key(id)
                        {
                            content_ids.push(id.to_string());
                        }
                        evidence_ids.insert(id.to_string(), tool);
                    }
                }
            }
            Some("user") => {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let Some(id) = item.get("tool_use_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(tool) = evidence_ids.get(id) else {
                        continue;
                    };
                    answered.insert(id.to_string());
                    let is_error = item
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_error {
                        if let Some(code) = evidence_application_error_code(item) {
                            health.application_error_codes.push(code);
                        } else {
                            health.transport_error = true;
                            health
                                .transport_errors
                                .push(format!("{tool}: {}", transport_error_text(item)));
                        }
                    } else if tool == "repository_scope" {
                        health.scope_call_succeeded = true;
                    } else if content_ids.iter().any(|c| c == id) {
                        health.content_call_succeeded = true;
                    }
                }
            }
            _ => {}
        }
    }
    health.unanswered_content_calls = content_ids
        .iter()
        .filter(|id| !answered.contains(*id))
        .filter_map(|id| evidence_ids.get(id).cloned())
        .collect();
    health.builtin_read_calls = builtin_ids.len();
    health
}

/// The CLI's text for a failed evidence call, flattened to one bounded line for the caller. It is
/// the CLI's or the transport's message, not repository content: the evidence server's own errors
/// are marked and never reach here.
fn transport_error_text(item: &Value) -> String {
    let text = match item.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return "no error text".to_string();
    }
    let mut out: String = flat.chars().take(MAX_TRANSPORT_ERROR_CHARS).collect();
    if flat.chars().count() > MAX_TRANSPORT_ERROR_CHARS {
        out.push('…');
    }
    out
}

/// What the Claude CLI says when another Claude Code process holds its OAuth refresh lock (issue
/// #166), lowercased. Matched together with [`OAUTH_REFRESH_FAILED`].
const OAUTH_REFRESH_LOCK: &str = "another claude code process is refreshing it";
/// The sentence that diagnostic opens with, lowercased.
const OAUTH_REFRESH_FAILED: &str = "failed to refresh oauth token";

/// Whether the CLI's OAuth refresh-lock diagnostic (issue #166) is present at all, with no claim
/// about whether a model turn ran. Read from stderr, which the CLI owns, or from a failed result
/// text that *opens* with it -- never from prose that merely mentions it.
///
/// Split from [`oauth_refresh_locked`] because the callers need both answers. The collision *with*
/// proof that nothing ran is the retryable REVIEWER_BUSY. The collision *without* that proof is
/// neither busy nor an expired sign-in, so it is reported as the crash it is rather than handed to
/// `classify`, whose "oauth token" match would prescribe a re-login for a transient lock
/// (round-3 review f4).
fn lock_diagnostic_present(out: &RunOutcome, result: Option<&Value>) -> bool {
    let is_lock = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.contains(OAUTH_REFRESH_FAILED) && s.contains(OAUTH_REFRESH_LOCK)
    };
    let result_text = result
        .and_then(|r| r.get("result"))
        .and_then(Value::as_str)
        .unwrap_or("");
    is_lock(&out.stderr)
        || (result_text
            .trim_start()
            .to_ascii_lowercase()
            .starts_with(OAUTH_REFRESH_FAILED)
            && is_lock(result_text))
}

/// Whether a failed run is the CLI's OAuth refresh-lock collision **before any model turn**, which
/// is what makes it safe to retry: `REVIEWER_BUSY` clears the call's findings marker on the
/// strength of it. So a run that shows any sign of a turn is never it, whatever it says, and so is
/// a run whose turn count cannot be established.
///
/// The evidence is an `assistant` event in the stream, or the result document's own `num_turns`.
/// For a document that exists, only an explicit numeric zero is evidence of no turn: absent, null
/// or unparseable leaves the count unknown, and unknown is not proof (round-3 review f4 -- a
/// malformed or future-schema document would otherwise clear the marker on nothing). With no
/// document at all, `num_turns` says nothing either way and the `assistant` scan is the evidence,
/// which is why the buffered parse-error path -- where neither signal exists -- never reaches a
/// busy verdict at all.
fn oauth_refresh_locked(out: &RunOutcome, result: Option<&Value>) -> bool {
    let assistant_event = out.stdout.lines().any(|line| {
        serde_json::from_str::<Value>(line.trim())
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            == Some("assistant")
    });
    let no_turns = match result {
        None => true,
        Some(r) => r.get("num_turns").and_then(Value::as_u64) == Some(0),
    };
    if assistant_event || !no_turns {
        return false;
    }
    lock_diagnostic_present(out, result)
}

fn parse_stream_json(spec: &ReviewerSpec, out: &RunOutcome) -> Result<Parsed, Failure> {
    // The armed reader terminated the child the moment a raw byte/line bound was overrun and
    // recorded which; that is authoritative, so report OUTPUT_TRUNCATED naming the bound before
    // trusting a possibly-partial stream (round-2-impl finding f10). A byte overrun may still have
    // let a terminal `result` line through, but the stream is truncated either way.
    if let Some(kind) = out.stdout_cap_hit {
        let bound = match kind {
            super::StreamCapKind::Bytes => {
                format!("{} MiB", super::MAX_ARMED_STREAM_BYTES / (1024 * 1024))
            }
            super::StreamCapKind::Lines => format!("{} event lines", super::MAX_ARMED_STREAM_LINES),
        };
        return Err(errors::output_truncated_at(
            "claude",
            &bound,
            out.diagnostics(),
        ));
    }
    // The stream ended before it was fully drained -- a pipe read error or the collect deadline --
    // so it may be a partial prefix; do not parse it as whole (round-2-impl finding f11).
    if out.stdout_incomplete {
        return Err(errors::output_incomplete("claude", out.diagnostics()));
    }

    let mut result_event: Option<Value> = None;
    // The last CLI-owned failure event (a top-level `error`, or a `result` with `is_error`), kept
    // so a failure represented only by such an event is classified from its structured fields
    // rather than becoming a generic REVIEWER_FAILED (round-2-impl finding f3).
    let mut error_event: Option<Value> = None;
    let mut rate_rejected = false;
    for line in out.stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ty = value.get("type").and_then(Value::as_str);
        let is_error = value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match ty {
            // Keep the last result event: it is the terminal document.
            Some("result") => {
                if is_error {
                    error_event = Some(value.clone());
                }
                result_event = Some(value);
            }
            // A top-level structured error event.
            Some("error") => error_event = Some(value),
            Some("rate_limit_event")
                if value
                    .get("rate_limit_info")
                    .and_then(|i| i.get("status"))
                    .and_then(Value::as_str)
                    == Some("rejected") =>
            {
                rate_rejected = true;
            }
            _ => {}
        }
    }

    // A `rejected` rate-limit event maps to RATE_LIMITED **whether or not** a terminal result
    // event also appears (round-1-impl finding f1): the plan's contract is that the CLI's own
    // structured "no capacity" signal drives fall-through, and checking it only on the no-result
    // path would let a result event mask it and strand the chain. Checked before the result so
    // the rejection wins; `result` content is still never used as evidence.
    if rate_rejected {
        return Err(errors::rate_limited(
            "claude",
            "the reviewer reported a usage limit (rate_limit_event status=rejected)",
        ));
    }

    // A successful terminal result is the review. `from_result_document` also classifies a result
    // that carries `is_error`, from its CLI-owned fields.
    if let Some(parsed) = result_event {
        return from_result_document(spec, out, &parsed);
    }
    // No result, but a structured error event: classify it through the same CLI-owned-fields path.
    if let Some(err) = error_event {
        return from_result_document(spec, out, &err);
    }
    // No result and no structured error event. Classify from stderr and the exit code (CLI-owned),
    // never the JSONL body, which can carry model prose.
    if out.success {
        return Err(errors::empty_review("claude", out.diagnostics()));
    }
    // Before `classify`, whose "oauth token" match would read the refresh-lock collision as an
    // expired sign-in (issue #166). With no result event there is no result text, so only stderr.
    if oauth_refresh_locked(out, None) {
        return Err(errors::reviewer_busy("claude", out.diagnostics()));
    }
    // Present but with a turn shown: the crash, not an expired sign-in (round-3 review f4).
    if lock_diagnostic_present(out, None) {
        return Err(errors::reviewer_crashed(
            "claude",
            out.exit,
            out.diagnostics(),
        ));
    }
    Err(errors::classify(
        "claude",
        &spec.model,
        &spec.effort,
        out.exit,
        out.stderr.trim(),
        &format!(
            "the reviewer produced no terminal result event.\n{}",
            out.stderr.trim()
        ),
    ))
}

/// The *ambient* Claude config home: `$CLAUDE_CONFIG_DIR` when set, else `~` — the same resolution
/// the CLI uses when no profile redirects it.
fn ambient_claude_home() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        let p = std::path::PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    super::home_dir()
}

/// Read a stable account identifier from `~/.claude.json`: the OAuth account uuid, combined with
/// the organization uuid so two accounts in different orgs never collide. `None` on any miss so
/// the gate fails open.
fn claude_account_id(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    claude_account_from_bytes(&bytes)
}

/// Parse the `{org}/{account}` fingerprint from `.claude.json` **bytes**, so the same parse serves a
/// by-path read (the review probe) and a handle-relative read (the setup confirmation, f-a5).
fn claude_account_from_bytes(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let acct = v.get("oauthAccount")?;
    let uuid = acct.get("accountUuid").and_then(Value::as_str)?;
    let org = acct
        .get("organizationUuid")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(format!("{org}/{uuid}"))
}

/// Resolve a Claude profile home's account + auth method: the **method** from the `auth status` JSON
/// already obtained (`authMethod == "claude.ai"` + `apiProvider == "firstParty"` is the subscription),
/// the **account** (authoritative) from `.claude.json` via [`claude_account_id`]. As a CLI-side
/// cross-check, the org the CLI reports (`orgId`) must match the org uuid in the file (the prefix of
/// the fingerprint); a mismatch means the CLI resolved a different account than the file, so it
/// **fails closed**. Verified against Claude Code `auth status` (keys `authMethod`, `subscriptionType`,
/// `apiProvider`, `orgId`, `email`); version-pinned so an unrecognised shape refuses. See
/// `docs/reviewer-account-profiles-impl.md`.
fn claude_resolve_identity(
    auth_status: &Value,
    config_path: &Path,
) -> Result<super::ResolvedIdentity, Failure> {
    let account = claude_account_id(config_path).ok_or_else(|| {
        errors::profile_identity_mismatch(
            "claude",
            "the profile config file has no oauth account uuid",
        )
    })?;
    claude_resolve_identity_acct(auth_status, account)
}

/// The method-from-status + org-cross-check + build, given an already-resolved `account`. Factored so
/// the setup confirmation can supply an account read **handle-relative** (f-a5) rather than by path,
/// while the review path supplies one read from the config file.
fn claude_resolve_identity_acct(
    auth_status: &Value,
    account: String,
) -> Result<super::ResolvedIdentity, Failure> {
    let method = match (
        auth_status.get("authMethod").and_then(Value::as_str),
        auth_status.get("apiProvider").and_then(Value::as_str),
    ) {
        (Some("claude.ai"), Some("firstParty")) => super::AuthMethod::Subscription,
        _ => super::AuthMethod::Other,
    };
    // CLI-side org cross-check: the fingerprint is "{orgUuid}/{accountUuid}", so `orgId` from the
    // CLI must be that prefix. Only enforced when both are present -- an absent orgId is not treated
    // as a mismatch (the account equality remains the primary check upstream).
    if let Some(cli_org) = auth_status.get("orgId").and_then(Value::as_str) {
        if !account.starts_with(&format!("{cli_org}/")) {
            return Err(errors::profile_identity_mismatch(
                "claude",
                "the organization the CLI reports does not match the profile config file",
            ));
        }
    }
    Ok(super::ResolvedIdentity { account, method })
}

/// The last `rate_limit_event.rate_limit_info` object in a `stream-json` stream, if any. Scans
/// JSONL lines and keeps the last match (the freshest reading). Non-JSON and other event types
/// are skipped.
fn last_rate_limit_event(stdout: &str) -> Option<Value> {
    let mut last = None;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') || !line.contains("rate_limit_event") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("rate_limit_event") {
            if let Some(info) = value.get("rate_limit_info") {
                last = Some(info.clone());
            }
        }
    }
    last
}

/// Map a `rate_limit_info` object to `Headroom`. An unrecognised `status` yields `Unknown` so an
/// unlisted future value cannot mis-gate.
fn headroom_from_rate_limit_event(info: Value) -> Headroom {
    let status = info.get("status").and_then(Value::as_str).unwrap_or("");
    match HeadroomLevel::from_status(status) {
        Some(level) => Headroom::Level {
            level,
            resets_at: info.get("resetsAt").and_then(Value::as_u64),
        },
        None => Headroom::Unknown,
    }
}

/// Pull the turn's token accounting out of the result document.
///
/// `num_turns` is the field that explains the bill: it is the number of model calls the
/// reviewer made inside this one review turn, and every one of them re-sent the whole
/// conversation so far. A turn that reads as "one review" is routinely ten calls over a
/// context that grows with each of them.
fn collect_usage(parsed: &Value) -> Usage {
    let u = parsed.get("usage");
    // Absent stays absent. A field this CLI stopped reporting must read as unknown in the
    // log, not as a measured zero -- the log is read by someone asking where their tokens
    // went, and a confident zero is the worst available answer.
    let field = |name: &str| -> Option<u64> { u.and_then(|u| u.get(name)).and_then(Value::as_u64) };
    Usage {
        input_tokens: field("input_tokens"),
        output_tokens: field("output_tokens"),
        cache_creation_tokens: field("cache_creation_input_tokens"),
        cache_read_tokens: field("cache_read_input_tokens"),
        cost_usd: parsed.get("total_cost_usd").and_then(Value::as_f64),
        api_calls: parsed.get("num_turns").and_then(Value::as_u64),
        api_duration_ms: parsed.get("duration_api_ms").and_then(Value::as_u64),
    }
}

/// `permission_denials` tells us which read-only commands the reviewer wanted but
/// could not run. A review that hit several may be thinner than it looks.
fn collect_denials(parsed: &Value) -> Vec<String> {
    let Some(list) = parsed.get("permission_denials").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .take(100)
        .map(|entry| {
            let tool = entry
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let detail = entry
                .get("tool_input")
                .and_then(|i| i.get("command"))
                .and_then(Value::as_str)
                .or_else(|| {
                    entry
                        .get("tool_input")
                        .and_then(|i| i.get("file_path"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            if detail.is_empty() {
                tool.to_string()
            } else {
                format!("{tool}: {detail}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        // An ambient Claude at a non-git working root is off the evidence path (no pinned profile,
        // and the git backend requires a git top-level), so these tests exercise the buffered `json`
        // parse used off the evidence path. The in-scope stream path is covered by the `stream_json`/usage-gate tests.
        let dir = crate::testutil::temp_dir("cross-review-claude-parse");
        Config::from_args(&[
            "--reviewer".into(),
            "claude".into(),
            "--level".into(),
            "standard:claude-opus-5-5:medium".into(),
            "--cwd".into(),
            dir.to_string_lossy().into_owned(),
        ])
        .expect("config")
    }

    fn outcome(stdout: &str, success: bool) -> RunOutcome {
        RunOutcome {
            stdout: stdout.to_string(),
            stderr: String::new(),
            exit: if success { Some(0) } else { Some(1) },
            success,
            timed_out: false,
            cancelled: false,
            policy_stalled: false,
            policy_denials: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        }
    }

    #[test]
    fn rate_limit_event_maps_status_to_level() {
        let stream = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","resetsAt":1786393200}}"#,
            "\n",
            r#"{"type":"result","is_error":false,"result":"ok"}"#,
        );
        match ClaudeReviewer.observe_headroom(&cfg(), cfg().primary(), &outcome(stream, true)) {
            Headroom::Level { level, resets_at } => {
                assert_eq!(level, HeadroomLevel::Warning);
                assert_eq!(resets_at, Some(1786393200));
            }
            other => panic!("expected Level, got {other:?}"),
        }
    }

    #[test]
    fn effective_read_home_is_the_directory_and_preserves_the_home_for_reads_contract() {
        // Isolate the allowlist store so the denied-profile assertions hold regardless of what the
        // developer machine has genuinely authorized (issue #99).
        let _base = crate::profile::isolate_profile_base();
        // Ambient: the ambient config *directory* (the ambient fallback is preserved).
        let ambient = cfg();
        let home = ClaudeReviewer.effective_read_home(&ambient, ambient.primary());
        assert!(home.is_some());
        // It is the directory, not the `.claude.json` file: `fingerprint_at` appends `.claude.json`
        // itself, so the seam must hand it the containing dir, never the file (issue #81, f6).
        assert!(
            !home.unwrap().ends_with(".claude.json"),
            "effective_read_home must be the config directory, not the config file"
        );

        // A named profile is deny-all in Phase 1: unauthorized resolves to None through the seam, and
        // the composed account_fingerprint (fingerprint_at over it) is None too -- never keyed, never
        // gated, so the unauthorized-profile contract is preserved (issue #81, f10).
        let profiled = Config::from_args(&[
            "--reviewer".into(),
            "claude".into(),
            "--level".into(),
            "standard:claude-opus-5-5:medium".into(),
            "--claude-profile".into(),
            "work".into(),
        ])
        .expect("config");
        assert!(ClaudeReviewer
            .effective_read_home(&profiled, profiled.primary())
            .is_none());
        assert!(ClaudeReviewer
            .account_fingerprint(&profiled, profiled.primary())
            .is_none());
    }

    #[test]
    fn buffered_json_has_no_rate_limit_event_so_headroom_is_unknown() {
        // The disarmed default: a single buffered result document carries no rate_limit_event.
        let json = r#"{"type":"result","is_error":false,"result":"ok","session_id":"s"}"#;
        assert_eq!(
            ClaudeReviewer.observe_headroom(&cfg(), cfg().primary(), &outcome(json, true)),
            Headroom::Unknown
        );
    }

    #[test]
    fn unrecognised_status_is_unknown_not_mis_gated() {
        let info: Value = serde_json::from_str(r#"{"status":"some_future_state"}"#).unwrap();
        assert_eq!(headroom_from_rate_limit_event(info), Headroom::Unknown);
    }

    #[test]
    fn claude_account_id_combines_org_and_account_uuid() {
        let dir = std::env::temp_dir().join(format!("cr-claude-acctid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".claude.json");
        std::fs::write(
            &path,
            r#"{"userID":"u","oauthAccount":{"accountUuid":"acc-9","emailAddress":"x@y.z","organizationUuid":"org-1"}}"#,
        )
        .unwrap();
        assert_eq!(claude_account_id(&path), Some("org-1/acc-9".to_string()));
        assert_eq!(claude_account_id(&dir.join("missing.json")), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn claude_resolve_identity_checks_method_and_org() {
        use crate::reviewer::AuthMethod;
        let dir = std::env::temp_dir().join(format!("cr-claude-resolveid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join(".claude.json");
        std::fs::write(
            &cfg_path,
            r#"{"oauthAccount":{"accountUuid":"acc-9","organizationUuid":"org-1"}}"#,
        )
        .unwrap();
        let status = |json: &str| serde_json::from_str::<Value>(json).unwrap();
        // Subscription (claude.ai / firstParty), org matches the file.
        let id = claude_resolve_identity(
            &status(r#"{"authMethod":"claude.ai","apiProvider":"firstParty","orgId":"org-1"}"#),
            &cfg_path,
        )
        .unwrap();
        assert_eq!(id.account, "org-1/acc-9");
        assert_eq!(id.method, AuthMethod::Subscription);
        // An API-key method resolves to Other.
        assert_eq!(
            claude_resolve_identity(
                &status(r#"{"authMethod":"apiKey","apiProvider":"firstParty","orgId":"org-1"}"#),
                &cfg_path,
            )
            .unwrap()
            .method,
            AuthMethod::Other
        );
        // The CLI reporting a different org than the file fails closed.
        assert_eq!(
            claude_resolve_identity(
                &status(r#"{"authMethod":"claude.ai","apiProvider":"firstParty","orgId":"org-2"}"#),
                &cfg_path,
            )
            .unwrap_err()
            .code,
            "PROFILE_IDENTITY_MISMATCH"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn claude_identity_probe_refuses_untrustworthy_or_signed_out_status() {
        use crate::reviewer::AuthMethod;
        let dir = std::env::temp_dir().join(format!("cr-claude-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join(".claude.json");
        std::fs::write(
            &cfg_path,
            r#"{"oauthAccount":{"accountUuid":"acc-9","organizationUuid":"org-1"}}"#,
        )
        .unwrap();
        let good_stdout = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","orgId":"org-1"}"#;
        // A RunOutcome builder defaulting to a clean, successful run; each test flips one field.
        let outcome = |stdout: &str, mut f: Box<dyn FnMut(&mut RunOutcome)>| {
            let mut out = RunOutcome {
                stdout: stdout.to_string(),
                stderr: String::new(),
                exit: Some(0),
                success: true,
                timed_out: false,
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
            f(&mut out);
            out
        };
        let noop = || Box::new(|_: &mut RunOutcome| {}) as Box<dyn FnMut(&mut RunOutcome)>;

        // A clean, successful, signed-in run resolves the subscription identity.
        let id = claude_identity_from_status(&outcome(good_stdout, noop()), &cfg_path).unwrap();
        assert_eq!(id.account, "org-1/acc-9");
        assert_eq!(id.method, AuthMethod::Subscription);

        // Each untrustworthy signal fails closed even with the same good stdout...
        for flip in [
            Box::new(|o: &mut RunOutcome| o.success = false) as Box<dyn FnMut(&mut RunOutcome)>,
            Box::new(|o: &mut RunOutcome| o.timed_out = true),
            Box::new(|o: &mut RunOutcome| o.stdout_truncated = true),
            Box::new(|o: &mut RunOutcome| o.stdout_incomplete = true),
            Box::new(|o: &mut RunOutcome| o.stdout_lossy = true),
            Box::new(|o: &mut RunOutcome| o.cancelled = true),
        ] {
            assert!(
                claude_identity_from_status(&outcome(good_stdout, flip), &cfg_path).is_err(),
                "an untrustworthy run must fail closed"
            );
        }

        // ...and a successful run that is not signed in is refused too.
        let signed_out = r#"{"loggedIn":false,"authMethod":"claude.ai"}"#;
        assert!(claude_identity_from_status(&outcome(signed_out, noop()), &cfg_path).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn armed_invocation_switches_to_stream_json() {
        let armed = Config::from_args(&[
            "--reviewer".into(),
            "claude".into(),
            "--level".into(),
            "standard:claude-opus-5-5:medium".into(),
            "--min-usage-status".into(),
            "warning".into(),
        ])
        .expect("config");
        let inv = ClaudeReviewer
            .invocation(
                &armed,
                armed.primary(),
                Path::new("claude"),
                None,
                "id",
                None,
                // Ambient: no pinned account home for this invocation.
                None,
            )
            .expect("invocation");
        let argv: Vec<String> = inv
            .command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--output-format" && w[1] == "stream-json"),
            "{argv:?}"
        );
        assert!(argv.iter().any(|a| a == "--verbose"), "{argv:?}");
        assert!(
            !argv.iter().any(|a| a == "--include-partial-messages"),
            "{argv:?}"
        );
        // Disarmed keeps buffered json.
        let dis: Vec<String> = ClaudeReviewer
            .invocation(
                &cfg(),
                cfg().primary(),
                Path::new("claude"),
                None,
                "id",
                None,
                // Ambient: no pinned account home for this invocation.
                None,
            )
            .expect("invocation")
            .command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            dis.windows(2)
                .any(|w| w[0] == "--output-format" && w[1] == "json"),
            "{dis:?}"
        );
    }

    #[test]
    fn armed_parse_extracts_the_terminal_result_event() {
        // A stream-json stream: system + assistant + rate_limit_event + terminal result. The
        // result's fields are parsed exactly as the buffered document's would be.
        let stream = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r###"{"type":"assistant","message":{"content":[{"type":"text","text":"## Verdict APPROVE"}]}}"###,
            "\n",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            "\n",
            r###"{"type":"result","is_error":false,"result":"## Verdict APPROVE","session_id":"s-1","usage":{"input_tokens":5}}"###,
        );
        let parsed = parse_stream_json(cfg().primary(), &outcome(stream, true)).expect("parsed");
        assert_eq!(parsed.text, "## Verdict APPROVE");
        assert_eq!(parsed.session_id.as_deref(), Some("s-1"));
        assert_eq!(parsed.usage.input_tokens, Some(5));
    }

    #[test]
    fn armed_rejected_rate_limit_without_result_is_rate_limited() {
        // The CLI emitted a rejected rate_limit_event and no terminal result: must map to
        // RATE_LIMITED so the reactive fall-through fires, not a generic failure.
        let stream = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1}}"#,
        );
        let err = parse_stream_json(cfg().primary(), &outcome(stream, false)).unwrap_err();
        assert_eq!(err.code, "RATE_LIMITED", "{err:?}");
    }

    /// How the CLI words an expired sign-in on a headless run: the access token is past
    /// `expiresAt` and the refresh did not go through. It names neither a token nor
    /// credentials, so before the classifier learned the phrase this fell through to
    /// REVIEWER_FAILED -- "the CLI exited unsuccessfully", with no remediation, for what is
    /// only an expired sign-in.
    #[test]
    fn a_headless_oauth_session_expiry_is_auth_expired_not_a_crash() {
        let diag = "Failed to authenticate: OAuth session expired and could not be refreshed";

        let mut on_stderr = outcome("", false);
        on_stderr.stderr = diag.to_string();
        let err = parse_stream_json(cfg().primary(), &on_stderr).unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED_MIDRUN", "{err:?}");

        // The buffered `json` path (off the evidence path) reaches the same classifier.
        let mut buffered = outcome("", false);
        buffered.stderr = diag.to_string();
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &buffered, None)
            .unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED_MIDRUN", "{err:?}");

        // The remediation names the profile login, not only the terminal one: a reviewer pinned
        // to an account profile is not repaired by signing in the ambient config home.
        assert!(
            err.remediation.contains("cross_model_setup_profile"),
            "{}",
            err.remediation
        );
    }
    /// Round-2 review f1: the buffered path can never earn REVIEWER_BUSY, and must never answer
    /// a refresh-lock collision with an *auth* verdict either.
    ///
    /// Busy is justified only by "no model call ran", and buffered mode offers no evidence of
    /// that here -- no per-line `assistant` events, and no `num_turns` once the document has
    /// failed to parse. Empty stdout is absence of evidence, not proof: the CLI can advance the
    /// conversation and die before emitting anything, and busy would clear the findings marker
    /// for it. So both buffered shapes report the crash, while the stream path -- where an
    /// `assistant` event really does rule a turn out -- keeps busy. The one outcome that must
    /// never appear is the expired sign-in `classify` reaches on "oauth token", which would
    /// prescribe a re-login for a transient lock.
    #[test]
    fn a_buffered_lock_collision_is_never_busy_and_never_an_expired_signin() {
        let diag = concat!(
            "Failed to refresh OAuth token: another Claude Code process is refreshing it ",
            "or exited mid-refresh. This is usually transient; retry in a minute"
        );
        let buffered = |stdout: &str| {
            let mut out = outcome(stdout, false);
            out.stderr = diag.to_string();
            out
        };

        for stdout in ["", "not a result document"] {
            let err = ClaudeReviewer
                .parse(&cfg(), cfg().primary(), &buffered(stdout), None)
                .unwrap_err();
            assert_eq!(err.code, "REVIEWER_FAILED", "stdout {stdout:?}: {err:?}");
        }

        // The stream path has the evidence, so it keeps the retryable verdict.
        let err = parse_stream_json(cfg().primary(), &buffered("")).unwrap_err();
        assert_eq!(err.code, "REVIEWER_BUSY", "{err:?}");
    }
    /// Round-3 review f4: for a result document that exists, an absent or non-numeric `num_turns`
    /// leaves the turn count unknown, and unknown is not proof that nothing ran. A malformed or
    /// future-schema document carrying the lock diagnostic must not clear the findings marker on
    /// the strength of a missing field -- nor become an expired sign-in instead.
    #[test]
    fn a_result_document_without_num_turns_is_not_proof_of_no_turn() {
        let diag = concat!(
            "Failed to refresh OAuth token: another Claude Code process is refreshing it ",
            "or exited mid-refresh. This is usually transient; retry in a minute"
        );
        let doc = |turns: &str| {
            format!(
                r#"{{"type":"result","subtype":"success","is_error":true,{turns}"result":{}}}"#,
                serde_json::to_string(diag).unwrap()
            )
        };

        // An explicit zero is the evidence, so the retryable verdict stands.
        let doc_zero = doc(r#""num_turns":0,"#);
        let err = parse_stream_json(cfg().primary(), &outcome(&doc_zero, false)).unwrap_err();
        assert_eq!(err.code, "REVIEWER_BUSY", "{err:?}");

        // Absent, null, or not a number: unknown, so neither busy nor an expired sign-in.
        for turns in ["", r#""num_turns":null,"#, r#""num_turns":"0","#] {
            let doc = doc(turns);
            let err = parse_stream_json(cfg().primary(), &outcome(&doc, false)).unwrap_err();
            assert_eq!(err.code, "REVIEWER_FAILED", "turns {turns:?}: {err:?}");
        }
    }
    /// Issue #166: the CLI's OAuth refresh-lock collision is REVIEWER_BUSY (retryable), whether it
    /// arrives as the failed result's text or on stderr, but only as the CLI's own diagnostic.
    #[test]
    fn the_oauth_refresh_lock_collision_is_busy_not_failed_or_expired() {
        let diag =
            "Failed to refresh OAuth token: another Claude Code process is refreshing it or \
                    exited mid-refresh. This is usually transient; retry in a minute";
        // `num_turns: 0` is what makes these the busy case: for a document that exists, only an
        // explicit numeric zero establishes that no turn ran (round-3 review f4).
        let result = |text: &str| {
            format!(
                r#"{{"type":"result","subtype":"success","is_error":true,"num_turns":0,"result":{}}}"#,
                serde_json::to_string(text).unwrap()
            )
        };

        // As the failed result's text, with no model turn: busy.
        let err = parse_stream_json(cfg().primary(), &outcome(&result(diag), false)).unwrap_err();
        assert_eq!(err.code, "REVIEWER_BUSY", "{err:?}");
        assert!(
            err.detail
                .as_deref()
                .unwrap_or("")
                .contains("refreshing it"),
            "{err:?}"
        );

        // On stderr, with no result event: busy, not AUTH_EXPIRED_MIDRUN ("oauth token").
        let mut on_stderr = outcome("", false);
        on_stderr.stderr = diag.to_string();
        let err = parse_stream_json(cfg().primary(), &on_stderr).unwrap_err();
        assert_eq!(err.code, "REVIEWER_BUSY", "{err:?}");

        // A turn that reached the model is never busy, wherever the diagnostic appears: busy clears
        // the findings marker, and a refresh can also fail mid-run, after the conversation advanced
        // (review f5). Text after an assistant event, stderr after one, or a result reporting turns.
        let assistant =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"x"}]}}"#;
        let after_model = format!("{assistant}\n{}", result(diag));
        let err = parse_stream_json(cfg().primary(), &outcome(&after_model, false)).unwrap_err();
        assert_ne!(err.code, "REVIEWER_BUSY", "{err:?}");
        let mut stderr_after_model = outcome(assistant, false);
        stderr_after_model.stderr = diag.to_string();
        let err = parse_stream_json(cfg().primary(), &stderr_after_model).unwrap_err();
        assert_ne!(err.code, "REVIEWER_BUSY", "{err:?}");
        let with_turns = format!(
            r#"{{"type":"result","is_error":true,"num_turns":2,"result":{}}}"#,
            serde_json::to_string(diag).unwrap()
        );
        let err = parse_stream_json(cfg().primary(), &outcome(&with_turns, false)).unwrap_err();
        assert_ne!(err.code, "REVIEWER_BUSY", "{err:?}");
        // A malformed or null num_turns is not proof of zero turns either; an explicit 0 is.
        for turns in [r#""2""#, "null", "-1", "0"] {
            let doc = format!(
                r#"{{"type":"result","is_error":true,"num_turns":{turns},"result":{}}}"#,
                serde_json::to_string(diag).unwrap()
            );
            let err = parse_stream_json(cfg().primary(), &outcome(&doc, false)).unwrap_err();
            assert_eq!(
                err.code == "REVIEWER_BUSY",
                turns == "0",
                "{turns}: {err:?}"
            );
        }

        // Text that only mentions the diagnostic, rather than opening with it, is not it.
        let quoted = format!("The log said: {diag}");
        let err =
            parse_stream_json(cfg().primary(), &outcome(&result(&quoted), false)).unwrap_err();
        assert_ne!(err.code, "REVIEWER_BUSY", "{err:?}");

        // A genuinely expired sign-in keeps its own classification.
        let mut expired = outcome("", false);
        expired.stderr = "Failed to refresh OAuth token: invalid_grant".to_string();
        let err = parse_stream_json(cfg().primary(), &expired).unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED_MIDRUN", "{err:?}");

        // The buffered `json` path (off the evidence path) is the exception, and no longer busy:
        // it has no turn evidence to read, so it reports the crash instead. See the branch in
        // `parse`, and `a_buffered_lock_collision_is_never_busy_and_never_an_expired_signin`.
        let mut buffered = outcome("", false);
        buffered.stderr = diag.to_string();
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &buffered, None)
            .unwrap_err();
        assert_eq!(err.code, "REVIEWER_FAILED", "{err:?}");
        // And a buffered result document carrying it as its text, likewise.
        let err = ClaudeReviewer
            .parse(
                &cfg(),
                cfg().primary(),
                &outcome(&result(diag), false),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, "REVIEWER_BUSY", "{err:?}");

        // Rendered as a plain correction that asks for a retry, not a stop-and-escalate.
        let shown = err.render_for_agent();
        assert!(shown.starts_with("REQUEST REJECTED"), "{shown}");
        assert!(!shown.contains("ACTION REQUIRED"), "{shown}");
        assert!(shown.contains("same call once more"), "{shown}");
    }

    #[test]
    fn armed_rejected_rate_limit_wins_even_with_a_result_event() {
        // f1: a rejected rate_limit_event maps to RATE_LIMITED even when a (possibly successful)
        // result event also appears, so the reactive chain still advances.
        let stream = concat!(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#,
            "\n",
            r#"{"type":"result","is_error":false,"result":"ok","session_id":"s"}"#,
        );
        let err = parse_stream_json(cfg().primary(), &outcome(stream, true)).unwrap_err();
        assert_eq!(err.code, "RATE_LIMITED", "{err:?}");
    }

    #[test]
    fn armed_cap_hit_is_a_defined_truncation_naming_the_bound() {
        // The reader (not the parser) detects the overrun and records which bound; the parser
        // reports OUTPUT_TRUNCATED naming it, before trusting the possibly-partial stream.
        let mut lines = outcome("{\"type\":\"system\"}\n", true);
        lines.stdout_cap_hit = Some(crate::reviewer::StreamCapKind::Lines);
        let err = parse_stream_json(cfg().primary(), &lines).unwrap_err();
        assert_eq!(err.code, "OUTPUT_TRUNCATED", "{err:?}");
        assert!(err.summary.contains("event lines"), "{err:?}");

        let mut bytes = outcome("{\"type\":\"system\"}\n", true);
        bytes.stdout_cap_hit = Some(crate::reviewer::StreamCapKind::Bytes);
        let err = parse_stream_json(cfg().primary(), &bytes).unwrap_err();
        assert_eq!(err.code, "OUTPUT_TRUNCATED", "{err:?}");
        assert!(err.summary.contains("MiB"), "{err:?}");
    }

    #[test]
    fn armed_incomplete_stream_is_not_parsed_as_whole() {
        // A pipe error / collect-deadline cut (stdout_incomplete) must not be read as a complete
        // (possibly empty) review (round-2-impl finding f11).
        let mut inc = outcome(r#"{"type":"result","is_error":false,"result":"ok"}"#, true);
        inc.stdout_incomplete = true;
        let err = parse_stream_json(cfg().primary(), &inc).unwrap_err();
        assert_eq!(err.code, "OUTPUT_INCOMPLETE", "{err:?}");
    }

    #[test]
    fn armed_error_event_without_result_is_classified_not_generic() {
        // A structured error event (no result) is classified from its CLI-owned fields rather
        // than falling through to a generic failure (round-2-impl finding f3).
        let stream = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"result","is_error":true,"subtype":"error_max_turns"}"#,
        );
        // A result-with-is_error is a failure; from_result_document classifies it (not EMPTY_REVIEW).
        let err = parse_stream_json(cfg().primary(), &outcome(stream, false)).unwrap_err();
        assert_ne!(err.code, "EMPTY_REVIEW", "{err:?}");
    }

    #[test]
    fn a_truncated_stdout_is_reported_as_truncation_not_as_an_empty_review() {
        // This reviewer's review is stdout-only, so a stdout that hit the cap is a
        // document with its end missing -- not a CLI that wrote nothing. EMPTY_REVIEW
        // would send the caller to retry something that will do the same thing again.
        // Escaped rather than raw: the value contains `"##`, which closes an `r#"` and an
        // `r##"` literal alike.
        let cut_short = "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"## Verdi";
        let truncated = RunOutcome {
            stdout_truncated: true,
            ..outcome(cut_short, true)
        };
        let failure = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &truncated, None)
            .expect_err("truncated JSON cannot parse");
        assert_eq!(failure.code, "OUTPUT_TRUNCATED");

        // The same unparseable stdout without the cap having been hit is still an empty
        // review, so the new code cannot swallow the old diagnosis.
        let failure = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(cut_short, true), None)
            .expect_err("still a failure");
        assert_eq!(failure.code, "EMPTY_REVIEW");
    }

    #[test]
    fn a_capped_stdout_that_still_parses_is_reported_as_a_warning() {
        // The case that makes gating on stderr alone wrong: a complete result document
        // followed by trailing whitespace up to the cap trims back to valid JSON, so the
        // review parses and is intact -- but stdout *was* truncated, and the README
        // promises that hitting the cap is never silent.
        let padded = format!(
            "{}{}",
            r#"{"type":"result","subtype":"success","result":"APPROVE","session_id":"s-1"}"#,
            " ".repeat(64)
        );
        let truncated = RunOutcome {
            stdout_truncated: true,
            ..outcome(&padded, true)
        };
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &truncated, None)
            .expect("a complete document still parses");
        assert_eq!(parsed.text, "APPROVE");
        assert_eq!(parsed.warnings.len(), 1, "{:?}", parsed.warnings);
        assert!(
            parsed.warnings[0].contains("truncated"),
            "{:?}",
            parsed.warnings
        );

        // And an untruncated run of the same shape carries no warning.
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(&padded, true), None)
            .expect("parse");
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    /// Issue #209: the rewind point is the last `assistant` event's top-level `uuid`, never the API
    /// `message.id`, and buffered output has none.
    #[test]
    fn the_rewind_point_is_the_last_assistant_events_uuid() {
        let stream = [
            r#"{"type":"system","subtype":"init","session_id":"s1","uuid":"sys-1"}"#,
            r#"{"type":"assistant","uuid":"a-1","message":{"id":"msg_1"}}"#,
            r#"{"type":"user","uuid":"t-1"}"#,
            r#"{"type":"assistant","uuid":"a-2","message":{"id":"msg_2"}}"#,
            r#"{"type":"result","subtype":"success","uuid":"r-1","result":"ok"}"#,
        ]
        .join("\n");
        assert_eq!(last_assistant_uuid(&stream).as_deref(), Some("a-2"));
        let buffered = r#"{"type":"result","subtype":"success","session_id":"s1","result":"ok"}"#;
        assert_eq!(last_assistant_uuid(buffered), None);
        assert_eq!(
            last_assistant_uuid(r#"{"type":"assistant","message":{"id":"msg_1"}}"#),
            None
        );
    }

    #[test]
    fn a_rewound_invocation_forks_at_the_rewind_point() {
        let mut cmd = Command::new("claude");
        cmd.args(["--resume", "orig"]);
        add_rewind_args(&mut cmd, "a-2");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--resume",
                "orig",
                "--resume-session-at",
                "a-2",
                "--fork-session"
            ]
        );
    }

    #[test]
    fn parses_a_successful_review() {
        let json = r###"{"type":"result","subtype":"success","is_error":false,
            "result":"## Verdict\nAPPROVE","session_id":"3d759777-4801-4e26-b6c5-4fbdb70adbbf",
            "permission_denials":[]}"###;
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(json, true), None)
            .expect("parse");
        assert_eq!(parsed.text, "## Verdict\nAPPROVE");
        assert_eq!(
            parsed.session_id.as_deref(),
            Some("3d759777-4801-4e26-b6c5-4fbdb70adbbf")
        );
        assert!(parsed.denials.is_empty());
    }

    #[test]
    fn evidence_shortfall_names_which_case_the_turn_was() {
        // Issue #203. The first three are the shapes of real turns the gate refused: fresh reviews
        // that read only through built-ins, and a resumed turn that called no tools at all.
        fn tool_use(name: &str, id: &str) -> String {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}"}}]}}}}"#
            )
        }
        fn evidence(tool: &str, id: &str) -> String {
            tool_use(&format!("mcp__cross_review_evidence__{tool}"), id)
        }
        fn answered(id: &str) -> String {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}"}}]}}}}"#
            )
        }
        fn failed(id: &str, content: &str) -> String {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":true,"content":{}}}]}}}}"#,
                serde_json::to_string(content).unwrap()
            )
        }
        let shortfall = |lines: &[String]| {
            let health = claude_evidence_health(&lines.join("\n"));
            assert!(!health.is_ok(), "every case here must stay refused");
            health.shortfall()
        };

        // Built-ins only, counted once though the CLI repeated the event. Not the service's fault.
        let s = shortfall(&[
            tool_use("Grep", "b1"),
            tool_use("Grep", "b1"),
            answered("b1"),
            tool_use("Read", "b2"),
            answered("b2"),
            tool_use("Glob", "b3"),
            answered("b3"),
        ]);
        assert!(
            s.what.contains("built-in Read/Grep/Glob (3 call(s))"),
            "{}",
            s.what
        );
        assert!(!s.service_fault);

        // Nothing called at all: a follow-up answered from memory.
        let s = shortfall(&[]);
        assert_eq!(s.what, "the reviewer made no tool calls this turn");
        assert!(!s.service_fault);

        // Scope alone answered, so the service is up but returned no content.
        let s = shortfall(&[evidence("repository_scope", "s1"), answered("s1")]);
        assert!(s.what.contains("only `repository_scope`"), "{}", s.what);
        assert!(!s.service_fault);

        // In-band errors only: the service answered, and the codes say with what.
        let marked = format!("{}:not_found: gone", crate::evidence::TOOL_ERROR_MARKER);
        let s = shortfall(&[evidence("repository_read", "a1"), failed("a1", &marked)]);
        assert!(s.what.contains("in-band tool errors"), "{}", s.what);
        assert!(s.what.contains("not_found"), "{}", s.what);
        assert!(!s.service_fault);

        // A call with no result names its operation, but the stream cannot say who lost it, so it
        // is not called a service fault.
        let s = shortfall(&[evidence("repository_read", "n1")]);
        assert!(
            s.what
                .contains("no result in the reviewer's output (repository_read)"),
            "{}",
            s.what
        );
        assert!(!s.service_fault);

        // A transport failure names the operation and its bounded text, and outranks a success
        // beside it, which is the case where the gate refuses despite content having arrived.
        let long = format!("MCP error:\nconnection closed {}", "x".repeat(400));
        let s = shortfall(&[
            evidence("repository_read", "t1"),
            answered("t1"),
            evidence("repository_search", "t2"),
            failed("t2", &long),
        ]);
        assert!(
            s.what
                .contains("repository_search: MCP error: connection closed"),
            "{}",
            s.what
        );
        assert!(s.what.chars().count() < 400, "{}", s.what);
        assert!(s.service_fault);
    }

    #[test]
    fn evidence_health_reads_the_whole_stream() {
        fn call(name: &str, id: &str) -> String {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"mcp__cross_review_evidence__{name}"}}]}}}}"#
            )
        }
        fn result(id: &str) -> String {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}"}}]}}}}"#
            )
        }
        fn error(id: &str, content: &str) -> String {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":true,"content":{}}}]}}}}"#,
                serde_json::to_string(content).unwrap()
            )
        }
        fn application_error(id: &str, code: &str) -> String {
            error(
                id,
                &format!(
                    "{}:{code}: representative tool error",
                    crate::evidence::TOOL_ERROR_MARKER
                ),
            )
        }
        fn application_error_blocks(id: &str, code: &str) -> String {
            let text = format!(
                "{}:{code}: preserved content block",
                crate::evidence::TOOL_ERROR_MARKER
            );
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":true,"content":[{{"type":"text","text":{}}}]}}]}}}}"#,
                serde_json::to_string(&text).unwrap()
            )
        }

        // A successful content call (repository_change), nothing errored -> ok.
        let ok = [call("repository_change", "t1"), result("t1")].join("\n");
        let h = claude_evidence_health(&ok);
        assert!(h.content_call_succeeded && !h.transport_error && h.is_ok());
        assert!(h.warnings().is_empty());

        // A companion repository's server (issue #167) is an evidence server too: its content
        // call counts, its scope call does not, and an unrelated server is ignored.
        let companion = |tool: &str, id: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"mcp__cross_review_evidence_assets__{tool}"}}]}}}}"#
            )
        };
        let h =
            claude_evidence_health(&[companion("repository_diff", "c1"), result("c1")].join("\n"));
        assert!(h.content_call_succeeded, "a companion diff is content");
        let h =
            claude_evidence_health(&[companion("repository_scope", "c2"), result("c2")].join("\n"));
        assert!(
            !h.content_call_succeeded,
            "a companion scope call is not content"
        );
        let other = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"o1","name":"mcp__cross_review_evidence_Bad__repository_diff"}]}}"#;
        let h = claude_evidence_health(&[other.to_string(), result("o1")].join("\n"));
        assert!(!h.content_call_succeeded, "not one of our server names");

        // The exact regression from the live Claude turns: successful content plus ordinary in-band
        // tool errors remains healthy. The caller gets a compact warning instead of losing the
        // completed review, and repeated codes are aggregated.
        let application_errors = [
            call("repository_read", "t1"),
            result("t1"),
            call("repository_list", "t2"),
            application_error("t2", "invalid_arguments"),
            call("repository_search", "t3"),
            application_error("t3", "deadline_exceeded"),
            call("repository_search", "t4"),
            application_error_blocks("t4", "deadline_exceeded"),
        ]
        .join("\n");
        let h = claude_evidence_health(&application_errors);
        assert!(h.content_call_succeeded && !h.transport_error && h.is_ok());
        let warnings = h.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("invalid_arguments"), "{warnings:?}");
        assert!(warnings[0].contains("deadline_exceeded x2"), "{warnings:?}");

        // A content success FOLLOWED BY an unmarked error is NOT ok. Unknown shapes stay fatal: the
        // whole stream is read, so success cannot mask a later disconnect (review f1).
        let then_transport_err = [
            call("repository_read", "t1"),
            result("t1"),
            call("repository_list", "t2"),
            error("t2", "MCP error: connection closed"),
        ]
        .join("\n");
        let h = claude_evidence_health(&then_transport_err);
        assert!(h.content_call_succeeded && h.transport_error && !h.is_ok());

        // An application error proves that the service answered, but it did not return content. It
        // cannot satisfy the liveness/content half of the gate on its own.
        let app_error_only = [
            call("repository_read", "a1"),
            application_error("a1", "not_found"),
        ]
        .join("\n");
        assert!(!claude_evidence_health(&app_error_only).is_ok());

        // Only repository_scope succeeded -> no content evidence, not ok.
        let scope_only = [call("repository_scope", "s1"), result("s1")].join("\n");
        assert!(!claude_evidence_health(&scope_only).is_ok());

        // A content call whose result is never seen (server died after the call) -> not ok.
        assert!(!claude_evidence_health(&call("repository_read", "n1")).is_ok());

        // No evidence calls at all -> not ok.
        assert!(!claude_evidence_health(r#"{"type":"result","result":"APPROVE"}"#).is_ok());
    }

    #[test]
    fn usage_is_taken_from_the_result_document() {
        // These fields were parsed and thrown away, which is why a review's cost was
        // invisible to the tool that caused it.
        let json = r#"{"is_error":false,"result":"ok","session_id":"s","num_turns":11,
            "duration_api_ms":412000,"total_cost_usd":3.87,
            "usage":{"input_tokens":142,"output_tokens":9021,
                     "cache_creation_input_tokens":648000,"cache_read_input_tokens":5170000}}"#;
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(json, true), None)
            .expect("parse");

        assert_eq!(parsed.usage.input_tokens, Some(142));
        assert_eq!(parsed.usage.output_tokens, Some(9_021));
        assert_eq!(parsed.usage.cache_creation_tokens, Some(648_000));
        assert_eq!(parsed.usage.cache_read_tokens, Some(5_170_000));
        assert_eq!(parsed.usage.cost_usd, Some(3.87));
        assert_eq!(parsed.usage.api_calls, Some(11));
        assert_eq!(parsed.usage.api_duration_ms, Some(412_000));

        // The figure that actually explains the bill: `input_tokens` on its own is the
        // uncached remainder, and reporting only that reads as a nearly free turn.
        assert_eq!(parsed.usage.billable_input(), 142 + 648_000 + 5_170_000);
    }

    #[test]
    fn a_result_with_no_usage_block_is_still_a_valid_review() {
        // A CLI that changes its reporting must cost us the accounting, not the review.
        // Escaped rather than raw: the value contains `"##`, which closes an `r#"`.
        let json = "{\"is_error\":false,\"result\":\"## Verdict\\nAPPROVE\",\"session_id\":\"s\"}";
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(json, true), None)
            .expect("parse");
        assert_eq!(parsed.text, "## Verdict\nAPPROVE");
        assert!(parsed.usage.is_empty());
    }

    #[test]
    fn surfaces_permission_denials() {
        let json = r#"{"is_error":false,"result":"ok","session_id":"s",
            "permission_denials":[{"tool_name":"Bash","tool_input":{"command":"echo pwned > EVIL.txt"}}]}"#;
        let parsed = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(json, true), None)
            .expect("parse");
        assert_eq!(parsed.denials, vec!["Bash: echo pwned > EVIL.txt"]);
        assert_eq!(parsed.denial_count, 1);
    }

    #[test]
    fn empty_result_is_not_a_review() {
        let json = r#"{"is_error":false,"result":"   ","session_id":"s"}"#;
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &outcome(json, true), None)
            .unwrap_err();
        assert_eq!(err.code, "EMPTY_REVIEW");
    }

    /// A failed run whose review text contains a phrase the classifier looks for.
    ///
    /// These are the regressions that catch classifying on model prose. The first attempt
    /// at the evidence/detail split passed `out.diagnostics()` as evidence, which appends
    /// raw stdout -- and stdout here *is* the result JSON, so the review text was still
    /// being matched. Only stderr and CLI-owned fields are evidence now.
    fn failure_with_review_text(text: &str) -> RunOutcome {
        let json = serde_json::json!({
            "is_error": true,
            "subtype": "error_during_execution",
            "result": text,
            "session_id": "s",
            "api_error_status": null,
        });
        RunOutcome {
            stdout: json.to_string(),
            // Empty: nothing the CLI itself said went wrong.
            stderr: String::new(),
            exit: Some(1),
            success: false,
            timed_out: false,
            cancelled: false,
            policy_stalled: false,
            policy_denials: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_lossy: false,
            stdout_incomplete: false,
            stderr_incomplete: false,
            stdout_cap_hit: None,
        }
    }

    #[test]
    fn a_review_mentioning_429_is_not_reported_as_rate_limited() {
        let out = failure_with_review_text(
            "## Findings\n- `src/lib.rs:429` returns 429 on quota exhaustion; too many requests \
             are not retried.",
        );
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "REVIEWER_FAILED", "misclassified as {}", err.code);
        // The text is still shown to the user, just never matched against.
        assert!(err.detail.unwrap_or_default().contains("429"));
    }

    #[test]
    fn a_review_saying_does_not_support_is_not_reported_as_model_unavailable() {
        let out = failure_with_review_text(
            "The parser does not support nested groups; this is an invalid model of the grammar.",
        );
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "REVIEWER_FAILED", "misclassified as {}", err.code);
    }

    #[test]
    fn a_review_mentioning_a_missing_session_is_not_reported_as_session_not_found() {
        let out = failure_with_review_text(
            "`tools.rs:200` returns 'no conversation found' when the session not found branch is \
             hit, which is confusing.",
        );
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "REVIEWER_FAILED", "misclassified as {}", err.code);
    }

    #[test]
    fn a_real_cli_error_on_stderr_is_still_classified() {
        // The other half of the property: excluding model text must not blind us to the
        // CLI's own diagnosis.
        let mut out = failure_with_review_text("a perfectly ordinary review");
        out.stderr = "Error: 429 Too Many Requests".into();
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "RATE_LIMITED");
    }

    #[test]
    fn a_cli_reported_api_error_status_is_classified() {
        let json = serde_json::json!({
            "is_error": true,
            "subtype": "error",
            "result": "harmless prose",
            "session_id": "s",
            "api_error_status": 401,
        });
        let out = RunOutcome {
            stdout: json.to_string(),
            stderr: String::new(),
            exit: Some(1),
            success: false,
            timed_out: false,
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
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED_MIDRUN");
    }

    #[test]
    fn non_json_stdout_on_failure_is_classified_not_swallowed() {
        let mut out = outcome("Invalid API key · Please run /login", false);
        out.stderr = "401 unauthorized".into();
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED_MIDRUN");
    }

    #[test]
    fn expired_resume_target_maps_to_session_not_found() {
        // Fixture taken from the real thing: `claude -p --resume <bogus-uuid>` exits 1 with
        // the message on stderr and stdout completely empty. The previous fixture put it in
        // a `result` field of valid JSON, which the CLI never does -- so it exercised a
        // branch that could not be reached in practice. Getting this classification right is
        // what lets an expired resume surface as SESSION_NOT_FOUND at all.
        let out = RunOutcome {
            stdout: String::new(),
            stderr: "No conversation found with session ID: \
                     00000000-1111-2222-3333-444444444444"
                .to_string(),
            exit: Some(1),
            success: false,
            timed_out: false,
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
        let err = ClaudeReviewer
            .parse(&cfg(), cfg().primary(), &out, None)
            .unwrap_err();
        assert_eq!(err.code, "SESSION_NOT_FOUND");
    }
}
