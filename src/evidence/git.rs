use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{AutoCrlf, EvidenceError, Limits, Staging};

/// Why a Git command produced no output, classified finely enough for the enumeration's fallback
/// rule (issue #86).
///
/// `run`'s flattened `provider_failed` cannot carry this: it is the answer for a timeout, a
/// non-zero exit, a spawn failure and a corrupt index alike, and the enumeration must treat those
/// differently. Reading "git did not answer" as "there is no git here" sends a repository with a
/// large ignored tree into the very filesystem walk this change exists to avoid.
#[derive(Debug)]
pub enum GitFailure {
    /// No `git` binary on PATH. Decided before any spawn, so it is the one condition that is
    /// *verified* rather than inferred from an exit code — and the only one for which the
    /// filesystem walk is the better answer.
    NoGit,
    /// Timed out, or refused before spawning because the request budget was already gone. Never
    /// retried: the budget a retry would spend is the budget that just ran out.
    OutOfTime(EvidenceError),
    /// The request was cancelled. Kept apart from `OutOfTime` because it is not a degraded
    /// observation to be salvaged into a partial answer — nobody is waiting for one.
    Cancelled(EvidenceError),
    /// Everything else — a non-zero exit, a spawn or observe failure, or output `run` refused as
    /// truncated, incomplete or undecodable.
    Failed(EvidenceError),
}

impl GitFailure {
    pub fn into_evidence(self) -> EvidenceError {
        match self {
            Self::NoGit => EvidenceError::new("provider_unavailable", "git is not on PATH"),
            Self::OutOfTime(e) | Self::Failed(e) | Self::Cancelled(e) => e,
        }
    }
}

/// The file set a scan will consider, and whether it is the whole of what was asked for.
///
/// `complete` rather than a bare `Vec` because several outcomes produce a short-but-useful list
/// that an `Err` would throw away: the `max_files` ceiling and a second command that failed while
/// the first succeeded. It is *not* how truncated output is reported — see `run_classified`.
#[derive(Debug)]
pub struct Enumeration {
    pub paths: Vec<String>,
    pub complete: bool,
}

/// Ask Git which files are reviewable, instead of walking a working root that may hold hundreds of
/// thousands of ignored files (issue #86).
///
/// Two fixed commands, in this order, unioned:
///
/// ```text
/// git … ls-files -z --others --exclude-standard      # 1: also the probe
/// git … ls-files -z --cached --recurse-submodules    # 2: retried once as plain --cached
/// ```
///
/// Two rather than one because `--cached --others` lists a submodule as the bare gitlink path and
/// never its contents, while the filesystem walk this replaces descends into it — and Git refuses
/// `--recurse-submodules` together with `--others`. Command 1 uses only flags as old as `ls-files`
/// itself, which is what makes it the probe: its `NoGit` is the sole route to the filesystem
/// fallback, and every other failure is an error rather than a licence to walk the tree.
///
/// What this does **not** honour, deliberately: a `core.excludesFile` set in the user's global Git
/// config, because this runner disables user and system config. Per-directory `.gitignore`,
/// `$GIT_DIR/info/exclude` and the default `~/.config/git/ignore` all still apply. Relaxing that
/// for one of the two call sites (capture time and service time) would give two different file
/// sets one `Git` stamp method and produce false drift, so both keep the isolated environment.
pub fn reviewable_paths(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Enumeration, GitFailure> {
    enumerate(limits, |args| {
        run_classified(root, args, limits, cancel, received_at)
    })
}

/// `reviewable_paths` with the command runner injected: a seam, not a setting. Production always
/// passes `run_classified`; it exists so the aggregate rule and the parsing can be driven through
/// every outcome without a Git repository, including the spawn and budget failures that have no
/// exit code to fake.
fn enumerate(
    limits: &Limits,
    mut run: impl FnMut(&[&str]) -> Result<String, GitFailure>,
) -> Result<Enumeration, GitFailure> {
    let untracked = run(&["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut complete = true;
    let tracked = match run(&["ls-files", "-z", "--cached", "--recurse-submodules"]) {
        Ok(text) => Some(text),
        // A cancelled request is not a partial answer to salvage: nobody is waiting for one.
        Err(cancelled @ GitFailure::Cancelled(_)) => return Err(cancelled),
        // Out of time, or the binary vanished between the two calls: keep what command 1 gave us
        // rather than spending a retry on the budget that just ran out.
        Err(GitFailure::OutOfTime(_)) | Err(GitFailure::NoGit) => {
            complete = false;
            None
        }
        // A non-zero exit is where an unsupported `--recurse-submodules` lands (Git before 2.11).
        // One retry with a flag that predates it, so an old Git costs the submodule contents
        // rather than the entire tracked file set.
        Err(GitFailure::Failed(_)) => {
            complete = false;
            match run(&["ls-files", "-z", "--cached"]) {
                Ok(text) => Some(text),
                // `.ok()` here would have swallowed a cancellation and handed back a partial
                // enumeration as though it were an answer.
                Err(cancelled @ GitFailure::Cancelled(_)) => return Err(cancelled),
                Err(_) => None,
            }
        }
    };

    let mut paths = BTreeSet::new();
    for text in [Some(untracked), tracked].into_iter().flatten() {
        for entry in text.split('\0') {
            if !entry.is_empty() {
                paths.insert(entry.to_string());
            }
        }
    }
    let max = limits.max_files as usize;
    if paths.len() > max {
        complete = false;
    }
    Ok(Enumeration {
        paths: paths.into_iter().take(max).collect(),
        complete,
    })
}

pub fn history(
    root: &Path,
    path: &str,
    before: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<(Vec<Value>, bool), EvidenceError> {
    let mut owned = vec![
        "log".to_string(),
        "--no-decorate".to_string(),
        "--date=iso-strict".to_string(),
        "--pretty=format:%H%x1f%aI%x1f%an%x1f%s".to_string(),
        format!("-n{}", limits.max_history),
    ];
    if !before.is_empty() {
        owned.push("--skip=1".to_string());
        owned.push(before.to_string());
    }
    if !path.is_empty() {
        owned.push("--".into());
        owned.push(path.to_string());
    }
    let output = run(root, &owned, limits, cancel, received_at)?;
    let mut commits = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split('\x1f').collect();
        if fields.len() != 4 {
            continue;
        }
        commits.push(
            json!({"id":fields[0],"authored":fields[1],"author":fields[2],"subject":fields[3]}),
        );
    }
    let complete = commits.len() < limits.max_history as usize;
    Ok((commits, complete))
}

pub fn revision(
    root: &Path,
    id: &str,
    path: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<String, EvidenceError> {
    let mut args = vec![
        "show".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        SUBMODULE_COMMIT_ONLY.to_string(),
        "--format=fuller".to_string(),
        "--stat".to_string(),
        "--patch".to_string(),
        id.to_string(),
    ];
    if !path.is_empty() {
        args.push("--".into());
        args.push(path.to_string());
    }
    run(root, &args, limits, cancel, received_at)
}

/// A tracked diff and what is in it. A binary file counts toward `files` but has no line counts. The counts
/// feed the serve-record, so the caller-facing `captured:` line reports what was served (mechanism 5).
#[derive(Debug)]
pub struct Diff {
    pub text: String,
    pub files: usize,
    pub insertions: usize,
    pub deletions: usize,
}

/// Diff the working tree (or a commit range) against a resolved base, live.
///
/// `spec` is the already-resolved endpoint list the handler built — `["<base_id>"]` for the
/// working tree against a commit, `["--cached", "<base_id>"]` for the index, `["<a>", "<b>"]` for a
/// commit-to-commit range. Every token is either a fixed flag this module wrote or a full object id
/// the handler validated with `valid_object_id`; no symbolic ref or raw model input reaches here, so
/// the closed `--diff`-style hardening is preserved. Untracked files are *not* part of this output —
/// `git diff` never lists them — and are composed in by the caller from `reviewable_paths`; this
/// function is the tracked half only.
///
/// `staging` re-applies how native Git would stage the working tree: the checkout's resolved
/// `core.autocrlf` ([`effective_autocrlf`], issue #135) and the LFS clean filter (issue #150).
///
/// Everything comes from one Git run (issue #238). Git reads every file whose timestamp is newer than the
/// index says, even if its content did not change, and does so again for a second run and also for a
/// second format such as `--numstat`. `--raw` costs nothing extra, so the changed paths come from there and
/// the line counts from the patch.
///
/// **An error if a file in the diff was read through a link.** Git does not follow a symlink that took a
/// tracked directory's place, but it does follow a junction, so the diff would hold the contents of files
/// outside the checkout. Under [`confine_to_checkout`] Git cannot read them and reports them as deleted,
/// which is refused too, because it is not true. Any other deleted file may be behind a link: only its
/// committed content is shown, and a directory replaced by a symlink is a change like any other.
///
/// Without [`confine_to_checkout`], a junction removed again before the check is missed, and a submodule
/// directory that is a junction shows the commit checked out at its target.
pub fn diff(
    root: &Path,
    spec: &[&str],
    path: &str,
    staging: Staging,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Diff, EvidenceError> {
    let mut args = staging_overrides(root, spec, staging, limits, cancel, received_at)?;
    args.extend(
        [
            // Paths come relative to the top of the working tree whatever the repository configures.
            "-c",
            "diff.relative=false",
            "diff",
            "--raw",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            SUBMODULE_COMMIT_ONLY,
        ]
        .map(String::from),
    );
    args.extend(spec.iter().map(|s| s.to_string()));
    if !path.is_empty() {
        args.push("--".into());
        args.push(path.to_string());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_classified(root, &args, limits, cancel, received_at)
        .map_err(|failure| explain_diff_failure(failure, spec))?;
    let (changed, patch) = split_raw(&out).ok_or_else(|| {
        EvidenceError::new(
            "provider_failed",
            "git diff did not list the changed files in a form this server can read",
        )
    })?;
    if reads_worktree(spec) && !changed.is_empty() {
        refuse_links(root, &changed, limits)?;
    }
    let (files, insertions, deletions) = count_changes(patch);
    Ok(Diff {
        text: patch.to_string(),
        files,
        insertions,
        deletions,
    })
}

/// Say what may help when a working-tree diff ran out of time. Git compares a file with a new timestamp on
/// every diff, because the evidence service does not let it write the index (`diff.autoRefreshIndex` in
/// [`ISOLATED_PREFIX`]).
fn explain_diff_failure(failure: GitFailure, spec: &[&str]) -> EvidenceError {
    let late = matches!(failure, GitFailure::OutOfTime(_));
    let mut error = failure.into_evidence();
    if late && reads_worktree(spec) {
        error.message.push_str(
            ". If many files in the checkout have new timestamps but the same content, as after a copy or \
             a restore, the user can run `git status` there once to make its diffs fast again",
        );
    }
    error
}

/// A path a diff lists. Bytes, because it need not be UTF-8.
#[derive(Debug, PartialEq)]
struct Changed {
    path: Vec<u8>,
    deleted: bool,
}

/// Split `git diff --raw --patch` output into the paths it lists and the patch. `None` if it does not have
/// that form. A file that only has a new timestamp is listed too.
fn split_raw(out: &str) -> Option<(Vec<Changed>, &str)> {
    let mut changed = Vec::new();
    let mut rest = out;
    while !rest.is_empty() {
        let (line, tail) = rest.split_once('\n')?;
        rest = tail;
        if line.is_empty() {
            break;
        }
        // `:<modes and ids> <status>\t<path>`, or for a rename or copy `... R100\t<old>\t<new>`.
        let mut fields = line.strip_prefix(':')?.split('\t');
        let deleted = fields.next()?.ends_with(" D");
        let path = unquote(fields.next_back()?)?;
        changed.push(Changed { path, deleted });
    }
    Some((changed, rest))
}

/// A path as Git prints it: as it is, or in double quotes with C escapes if it has unusual characters.
fn unquote(shown: &str) -> Option<Vec<u8>> {
    let Some(quoted) = shown.strip_prefix('"') else {
        return Some(shown.as_bytes().to_vec());
    };
    let mut bytes = quoted.strip_suffix('"')?.bytes();
    let mut path = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            path.push(byte);
            continue;
        }
        path.push(match bytes.next()? {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            same @ (b'"' | b'\\') => same,
            first @ b'0'..=b'3' => {
                let mut digit = || bytes.next().filter(|d| (b'0'..=b'7').contains(d));
                let (second, third) = (digit()?, digit()?);
                (first - b'0') << 6 | (second - b'0') << 3 | (third - b'0')
            }
            _ => return None,
        });
    }
    Some(path)
}

/// Files, added lines and deleted lines in a patch. The length each hunk states decides what is a line of
/// it, so a changed line that looks like a header counts as a line.
fn count_changes(patch: &str) -> (usize, usize, usize) {
    // `<start>[,<count>]`, the count being 1 when left out.
    let length = |range: &str| -> Option<usize> {
        match range.split_once(',') {
            Some((_, count)) => count.parse().ok(),
            None => Some(1),
        }
    };
    let hunk = |line: &str| -> Option<(usize, usize)> {
        let mut ranges = line.strip_prefix("@@ -")?.split(' ');
        let old = length(ranges.next()?)?;
        let new = length(ranges.next()?.strip_prefix('+')?)?;
        Some((old, new))
    };
    let (mut files, mut insertions, mut deletions) = (0usize, 0usize, 0usize);
    let mut lines = patch.split('\n');
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") {
            files += 1;
        }
        let Some((mut old, mut new)) = hunk(line) else {
            continue;
        };
        while old > 0 || new > 0 {
            let Some(line) = lines.next() else { break };
            match line.bytes().next() {
                Some(b'+') => {
                    insertions += 1;
                    new = new.saturating_sub(1);
                }
                Some(b'-') => {
                    deletions += 1;
                    old = old.saturating_sub(1);
                }
                // "\ No newline at end of file"
                Some(b'\\') => {}
                _ => {
                    old = old.saturating_sub(1);
                    new = new.saturating_sub(1);
                }
            }
        }
    }
    (files, insertions, deletions)
}

/// Whether the tracked files alone already rule out a complete [`reviewable_paths`]: there are more
/// than `max_files` of them, or their listing does not fit the runner's output cap (issue #230).
///
/// The drift stamp needs a complete enumeration, so on such a tree it can skip the untracked scan,
/// which is the slow half. Any other outcome, errors included, is `false`: the caller then runs the
/// full enumeration, which classifies failures itself.
pub fn tracked_files_exceed_budget(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> bool {
    let args = ["ls-files", "-z", "--cached"];
    match run_classified(root, &args, limits, cancel, received_at) {
        // A set, because an unmerged path is listed once per stage.
        Ok(text) => {
            let paths: BTreeSet<&str> = text.split('\0').filter(|p| !p.is_empty()).collect();
            paths.len() > limits.max_files as usize
        }
        Err(GitFailure::Failed(e)) => e.code == "limit_exceeded",
        Err(_) => false,
    }
}

/// The untracked, non-ignored files in the working tree, NUL-separated so a newline in a path cannot
/// split an entry. `complete` is false when the list hit `max_files`. These are what `git diff` never
/// shows and the handler composes into the working-tree diff (f2).
///
/// Read from `git status` where that is equivalent ([`untracked_by_status`]), else from `git ls-files
/// --others --exclude-standard`, which gains nothing from `core.fscache` and took most of a full
/// diff's budget on a 224k-file tree (issue #230).
pub fn untracked_paths(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<(Vec<String>, bool), EvidenceError> {
    let mut paths = match untracked_by_status(root, limits, cancel, received_at) {
        Ok(Some(paths)) => paths,
        Err(stopped @ (GitFailure::OutOfTime(_) | GitFailure::Cancelled(_))) => {
            return Err(stopped.into_evidence())
        }
        Ok(None) | Err(_) => untracked_by_ls_files(root, limits, cancel, received_at)?,
    };
    let max = limits.max_files as usize;
    let complete = paths.len() <= max;
    paths.truncate(max);
    Ok((paths, complete))
}

fn untracked_by_ls_files(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Vec<String>, EvidenceError> {
    let args = ["ls-files", "-z", "--others", "--exclude-standard"].map(String::from);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out =
        run_output(root, &args, limits, cancel, received_at).map_err(GitFailure::into_evidence)?;
    let mut paths: Vec<String> = out
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    paths.extend(blocked_directories(root, &out, limits)?);
    Ok(paths)
}

/// The untracked junctions Git was kept from following ([`confine_to_checkout`]), each as `dir/`. Git
/// leaves such a directory out of its listing and says so only in a warning on stderr.
fn blocked_directories(
    root: &Path,
    output: &crate::reviewer::RunOutcome,
    limits: &Limits,
) -> Result<Vec<String>, EvidenceError> {
    if output.stderr_truncated || output.stderr_incomplete {
        return Err(EvidenceError::new(
            "limit_exceeded",
            "git's warnings were cut short, so which directories it left out is unknown",
        ));
    }
    let named: Vec<&str> = output
        .stderr
        .lines()
        .filter_map(|line| line.strip_prefix("warning: could not open directory '"))
        .filter_map(|rest| rest.rsplit_once("': "))
        .map(|(dir, _)| dir.trim_end_matches('/'))
        .collect();
    if named.is_empty() {
        return Ok(Vec::new());
    }
    // Named from the top of the working tree, while the listing is relative to `root`.
    let top = work_tree(root, limits)?;
    let prefix = canon(root)
        .zip(canon(&top))
        .and_then(|(root, top)| Some(root.strip_prefix(top).ok()?.to_path_buf()))
        .unwrap_or_default();
    Ok(named
        .into_iter()
        .filter(|dir| crate::winsec::is_blocked_junction(&top.join(dir)))
        .filter_map(|dir| Path::new(dir).strip_prefix(&prefix).ok())
        .map(|dir| format!("{}/", dir.to_string_lossy().replace('\\', "/")))
        .collect())
}

/// The top of `root`'s working tree.
fn work_tree(root: &Path, limits: &Limits) -> Result<PathBuf, EvidenceError> {
    match pinned(root) {
        Some(layout) => Ok(layout.work_tree),
        None => show_toplevel(root, limits),
    }
}

/// The same list from `git status`, whose directory walk does use `core.fscache`. `None` when it
/// would not be equivalent, and the caller falls back:
///
/// - `root` is not the top of its working tree. `status` reports the whole repository, with paths
///   relative to the top.
/// - A filter driver cannot be disabled. Unlike `ls-files`, `status` compares changed files' content
///   and so runs `clean` filters; they are disabled exactly as for a diff ([`staging_overrides`]).
///
/// `status` also reads objects, which `ls-files` does not. In a partial clone a missing one is an error,
/// never a fetch ([`isolate_env`]), and the caller then uses `ls-files`.
///
/// The untracked cache is turned off so that nothing remembered from an earlier scan can hide a new
/// file. Submodules are ignored because only their own state, never an entry here, depends on them.
fn untracked_by_status(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Option<Vec<String>>, GitFailure> {
    let prefix_args = ["rev-parse", "--show-prefix"];
    let prefix = run_classified(root, &prefix_args, limits, cancel, received_at)?;
    if !prefix.trim_end_matches(['\r', '\n']).is_empty() {
        return Ok(None);
    }
    // Any single endpoint other than `--cached` means "reads the working tree" there.
    let worktree = ["HEAD"];
    let staging = Staging::default();
    let Ok(mut args) = staging_overrides(root, &worktree, staging, limits, cancel, received_at)
    else {
        return Ok(None);
    };
    args.extend(
        [
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--ignore-submodules=all",
        ]
        .map(String::from),
    );
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_output(root, &borrowed, limits, cancel, received_at)?;
    let Ok(blocked) = blocked_directories(root, &out, limits) else {
        return Ok(None);
    };
    // `XY path\0` per entry. `--no-renames` keeps it to one path each, so no field without a status
    // can be mistaken for an entry.
    Ok(Some(
        out.stdout
            .split('\0')
            .filter_map(|entry| entry.strip_prefix("?? "))
            .map(str::to_string)
            .chain(blocked)
            .collect(),
    ))
}

/// One binary file in a diff (issue #174): its status letter (`A`, `M`, `D`, `R`, ...), the old path
/// of a rename, and its (new) path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryChange {
    pub status: char,
    pub old_path: Option<String>,
    pub path: String,
}

/// The binary files `spec` changes, with the capture hook's fixed rename options (`--find-renames=
/// 50%`), so the parent prefill and every composition derive exactly the same list (plan r3 f16).
/// A binary file is a `-\t-` row of `--numstat -z`; its status comes from `--name-status -z`, joined
/// on the (new) path. Both run under the same staging overrides as the served diff, so an LFS path
/// (staged as its pointer, which is text) is never binary here.
pub fn binary_changes(
    root: &Path,
    spec: &[&str],
    staging: Staging,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Vec<BinaryChange>, EvidenceError> {
    let run_diff = |extra: &str| -> Result<String, EvidenceError> {
        let mut args = staging_overrides(root, spec, staging, limits, cancel, received_at)?;
        args.extend([
            "diff".to_string(),
            extra.to_string(),
            "-z".to_string(),
            "--find-renames=50%".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            SUBMODULE_COMMIT_ONLY.to_string(),
        ]);
        args.extend(spec.iter().map(|s| s.to_string()));
        run(root, &args, limits, cancel, received_at)
    };
    // `--numstat -z`: `a\tb\tpath\0`, or for a rename `a\tb\t\0old\0new\0`.
    let numstat = run_diff("--numstat")?;
    let mut binary: BTreeSet<String> = BTreeSet::new();
    let mut tokens = numstat.split('\0');
    while let Some(tok) = tokens.next() {
        if tok.is_empty() {
            continue;
        }
        let mut cols = tok.splitn(3, '\t');
        let (Some(a), Some(b), Some(rest)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let path = if rest.is_empty() {
            let _old = tokens.next();
            tokens.next().unwrap_or("").to_string()
        } else {
            rest.to_string()
        };
        if a == "-" && b == "-" && !path.is_empty() {
            binary.insert(path);
        }
    }
    if binary.is_empty() {
        return Ok(Vec::new());
    }
    // `--name-status -z`: `S\0path\0`, or for a rename/copy `R100\0old\0new\0`.
    let names = run_diff("--name-status")?;
    let mut out = Vec::new();
    let mut tokens = names.split('\0').filter(|t| !t.is_empty());
    while let Some(status) = tokens.next() {
        let letter = status.chars().next().unwrap_or('?');
        let (old_path, path) = if matches!(letter, 'R' | 'C') {
            let old = tokens.next().unwrap_or("").to_string();
            (Some(old), tokens.next().unwrap_or("").to_string())
        } else {
            (None, tokens.next().unwrap_or("").to_string())
        };
        if binary.contains(&path) {
            out.push(BinaryChange {
                status: letter,
                // A copy keeps its source; only a rename is a move.
                old_path: (letter == 'R').then_some(old_path).flatten(),
                path,
            });
        }
    }
    Ok(out)
}

/// The object id of `rev:path`, or `None` when that path does not exist at `rev`.
pub fn object_id(
    root: &Path,
    rev: &str,
    path: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Option<String>, EvidenceError> {
    let spec = format!("{rev}:{path}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        spec.as_str(),
    ];
    match run_classified(root, &args, limits, cancel, received_at) {
        Ok(out) => Ok(Some(out.trim().to_string()).filter(|s| !s.is_empty())),
        Err(GitFailure::Failed(_)) => Ok(None),
        Err(e) => Err(e.into_evidence()),
    }
}

/// The size in bytes of an object.
pub fn object_size(
    root: &Path,
    id: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<u64, EvidenceError> {
    let args = ["cat-file", "-s", id].map(String::from);
    let out = run(root, &args, limits, cancel, received_at)?;
    out.trim()
        .parse()
        .map_err(|_| EvidenceError::new("provider_failed", "cat-file -s gave no size"))
}

/// Put a started `child` in `job`. One that has already exited cannot be assigned and needs no
/// containing; its output is still in the pipe.
fn contained(job: &crate::winjob::JobObject, child: &mut std::process::Child) -> bool {
    job.assign(child) || matches!(child.try_wait(), Ok(Some(_)))
}

/// The most of a streamed command's stderr that goes in an error message.
const MAX_STREAM_STDERR: u64 = 4096;

/// Stream a Git command's raw output into `sink` (binary-safe and of any length; the text runner is
/// neither), with the same isolated configuration as every other command. Bounded like the runner
/// (#180 review f3): git runs in a kill-on-close job object, and passing `deadline`, a cancel, more
/// than `max` bytes or a sink error drops the job, which kills it. `Ok(false)` means over `max`.
fn stream(
    root: &Path,
    args: &[&str],
    max: u64,
    deadline: Instant,
    cancel: &AtomicBool,
    mut sink: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<bool, EvidenceError> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::{sync_channel, RecvTimeoutError};
    let what = describe(args);
    let fail = |m: String| EvidenceError::new("provider_failed", m);
    let bin = crate::reviewer::on_path("git").ok_or_else(|| fail("git is not on PATH".into()))?;
    let job = crate::winjob::JobObject::new()
        .ok_or_else(|| fail("no job object to contain git".into()))?;
    let mut command = Command::new(bin);
    command.args(ISOLATED_PREFIX).args(args).current_dir(root);
    isolate_env(&mut command, root);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Assigned right after it starts, like every other evidence command, not created suspended inside
    // the job: finding the thread to resume means listing every thread on the machine, which took up to
    // 3 s on a busy one, and each diff streams once.
    let mut child = command
        .creation_flags(crate::hook::CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| fail(e.to_string()))?;
    if !contained(&job, &mut child) {
        let _ = child.kill();
        return Err(fail("could not contain git in a job object".into()));
    }
    let mut out = child
        .stdout
        .take()
        .ok_or_else(|| fail("no stdout".into()))?;
    // The pipe is read on its own thread so a stalled git cannot hold this one past the deadline;
    // when this function returns early the job is dropped, git dies, and the reader sees EOF.
    // A read error is sent, not swallowed: an EOF the reader merely assumed would pass a partial
    // blob off as whole (#180 review f5).
    let (tx, rx) = sync_channel::<std::io::Result<Vec<u8>>>(4);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let chunk = out.read(&mut buf).map(|n| buf[..n].to_vec());
            let end = !matches!(&chunk, Ok(c) if !c.is_empty());
            if tx.send(chunk).is_err() || end {
                break;
            }
        }
    });
    // The start of what git says on stderr, for the message if it fails. The rest is read and dropped, so
    // that git cannot block on a full pipe.
    let (say, said) = sync_channel::<Vec<u8>>(1);
    if let Some(mut err) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = (&mut err).take(MAX_STREAM_STDERR).read_to_end(&mut text);
            let _ = say.send(text);
            let _ = std::io::copy(&mut err, &mut std::io::sink());
        });
    }
    let out_of_time =
        || EvidenceError::new("deadline_exceeded", format!("`{what}` ran out of time"));
    let mut total: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(EvidenceError::new(
                "cancelled",
                format!("`{what}` was cancelled"),
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(out_of_time());
        }
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(Ok(chunk)) if chunk.is_empty() => break,
            Ok(Err(e)) => return Err(fail(format!("reading `{what}`: {e}"))),
            Ok(Ok(chunk)) => {
                total += chunk.len() as u64;
                if total > max {
                    return Ok(false);
                }
                sink(&chunk).map_err(|e| fail(e.to_string()))?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(fail(format!("`{what}` ended without EOF")))
            }
        }
    }
    loop {
        match child.try_wait().map_err(|e| fail(e.to_string()))? {
            Some(status) if status.success() => return Ok(true),
            Some(status) => {
                let left = deadline.saturating_duration_since(Instant::now());
                let said = said
                    .recv_timeout(left.min(Duration::from_secs(1)))
                    .unwrap_or_default();
                return Err(fail(format!(
                    "`{what}` failed ({status}): {}",
                    String::from_utf8_lossy(&said).trim()
                )));
            }
            None if Instant::now() >= deadline => return Err(out_of_time()),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Stream blob `id`'s raw bytes into `sink`. `Ok(false)` means over `max`.
fn cat_blob(
    root: &Path,
    id: &str,
    max: u64,
    deadline: Instant,
    cancel: &AtomicBool,
    sink: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<bool, EvidenceError> {
    stream(root, &["cat-file", "blob", id], max, deadline, cancel, sink)
}

/// The most marked paths [`marked_files`] names.
const MARKED_SAMPLE: usize = 10;

/// Tracked files whose edits Git does not look for (issue #235).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MarkedFiles {
    pub count: usize,
    /// Up to [`MARKED_SAMPLE`] of them, as examples.
    pub sample: Vec<String>,
    /// Whether any path listed is a submodule, whose uncommitted edits are not looked for either
    /// ([`SUBMODULE_COMMIT_ONLY`]). The same listing says so.
    pub submodules: bool,
}

/// The tracked files at or under `path` (empty for all) that the index marks `assume-unchanged` or
/// `skip-worktree`. Git leaves an edit to one out of a diff and a status without saying so.
///
/// In a sparse checkout `skip-worktree` marks what was not checked out, so those are left out: Git
/// (2.36 or newer) drops that mark from any file that is on disk, whatever set it, and then compares the
/// file. A repository can turn that off, and then every mark counts. It is not turned back on, because
/// that would make Git look at paths it was told to leave alone.
pub fn marked_files(
    root: &Path,
    path: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<MarkedFiles, EvidenceError> {
    let budget = super::core::child_budget(received_at)
        .min(Duration::from_millis(limits.operation_timeout_ms));
    let mut args = vec!["ls-files", "-v", "-s", "-z"];
    if !path.is_empty() {
        args.extend(["--", path]);
    }
    let mut found = MarkedFiles::default();
    let mut skipped = MarkedFiles::default();
    let mut entry: Vec<u8> = Vec::new();
    let mut submodules = false;
    // `<tag> <mode> <id> <stage>\t<path>\0`: `S` is skip-worktree, and any tag in lowercase is also
    // assume-unchanged.
    let mut finish = |entry: &[u8]| {
        let mut halves = entry.splitn(2, |b| *b == b'\t');
        let (Some([tag, b' ', mode @ ..]), Some(path)) = (halves.next(), halves.next()) else {
            return;
        };
        submodules |= mode.starts_with(b"160000 ");
        let into = match tag {
            b'S' | b's' => &mut skipped,
            tag if tag.is_ascii_lowercase() => &mut found,
            _ => return,
        };
        into.count += 1;
        if into.sample.len() < MARKED_SAMPLE {
            into.sample.push(String::from_utf8_lossy(path).into_owned());
        }
    };
    let deadline = Instant::now() + budget;
    stream(root, &args, u64::MAX, deadline, cancel, |chunk| {
        for piece in chunk.split_inclusive(|b| *b == 0) {
            match piece.split_last() {
                Some((0, rest)) if entry.is_empty() => finish(rest),
                Some((0, rest)) => {
                    entry.extend_from_slice(rest);
                    finish(&entry);
                    entry.clear();
                }
                _ => entry.extend_from_slice(piece),
            }
        }
        Ok(())
    })?;
    let is_set = |key: &str| {
        let args = ["config", "--type=bool", "--default=false", "--get", key].map(String::from);
        run(root, &args, limits, cancel, received_at).map(|value| value.trim() == "true")
    };
    // Asked only when there is such a mark, to spare every other call the extra commands.
    if skipped.count > 0
        && !(is_set("core.sparseCheckout")? && !is_set("sparse.expectFilesOutsideOfPatterns")?)
    {
        found.count += skipped.count;
        found.sample.append(&mut skipped.sample);
        found.sample.sort();
        found.sample.truncate(MARKED_SAMPLE);
    }
    found.submodules = submodules;
    Ok(found)
}

/// SHA-256 of blob `id`'s raw bytes, or `None` past `max` bytes. Blobs are immutable, so the same
/// id always gives the same digest.
pub fn blob_digest(
    root: &Path,
    id: &str,
    max: u64,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Option<[u8; 32]>, EvidenceError> {
    let mut h = crate::digest::Sha256Stream::new()
        .ok_or_else(|| EvidenceError::new("provider_failed", "sha256 unavailable"))?;
    let whole = cat_blob(root, id, max, deadline, cancel, |b| {
        h.update(b);
        Ok(())
    })?;
    Ok(if whole { h.finish() } else { None })
}

/// Write blob `id` to `dest`, at most `max` bytes; a failed or oversized write removes the file.
pub fn write_blob(
    root: &Path,
    id: &str,
    dest: &Path,
    max: u64,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), EvidenceError> {
    use std::io::Write;
    let mut file = std::fs::File::create(dest)
        .map_err(|e| EvidenceError::new("provider_failed", e.to_string()))?;
    let result =
        cat_blob(root, id, max, deadline, cancel, |b| file.write_all(b)).and_then(|whole| {
            whole.then_some(()).ok_or_else(|| {
                EvidenceError::new(
                    "limit_exceeded",
                    format!("blob {id} is over the size limit"),
                )
            })
        });
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

/// Runs [`junction_probe`] in this binary.
pub const JUNCTION_PROBE_FLAG: &str = "--junction-probe";

/// Keep every Git command this process starts from following a junction out of the checkout. Git treats a
/// junction as a plain directory, and only Windows can stop it at the moment it opens a file: a check
/// before or after leaves time for one to be swapped in. `false` if that is not in force.
///
/// It cannot be undone, and it would keep a Git or a copy of this program that is itself installed behind a
/// junction from starting (Scoop's `current` is one). So it is tried in a process of its own first, and
/// left off if that fails. [`diff`] refuses to show such files either way.
pub fn confine_to_checkout() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    starts(&exe, JUNCTION_PROBE_FLAG) && crate::winsec::block_junctions()
}

/// Whether Git and this program, which Git runs as its LFS filter, both start with junctions blocked.
pub fn junction_probe() -> bool {
    crate::winsec::block_junctions()
        && crate::reviewer::on_path("git").is_some_and(|git| starts(&git, "--version"))
        && std::env::current_exe().is_ok_and(|exe| starts(&exe, "--version"))
}

/// Whether `exe arg` runs and succeeds.
fn starts(exe: &Path, arg: &str) -> bool {
    let mut command = Command::new(exe);
    command.arg(arg);
    let never = AtomicBool::new(false);
    crate::reviewer::run(command, "", Duration::from_secs(10), &never).is_ok_and(|o| o.success)
}

/// Finds the junction or symlink that a path passes through, looking at each directory once.
pub struct Links<'a> {
    top: &'a Path,
    seen: std::collections::HashMap<String, bool>,
}

impl<'a> Links<'a> {
    /// For paths relative to `top`, `/`-separated.
    pub fn below(top: &'a Path) -> Self {
        Self {
            top,
            seen: Default::default(),
        }
    }

    /// The first directory above `rel` that is a link. The last component is not looked at, and a
    /// directory that does not exist is no link.
    pub fn above(&mut self, rel: &str) -> std::io::Result<Option<String>> {
        for (end, _) in rel.match_indices('/') {
            let dir = &rel[..end];
            let link = match self.seen.get(dir) {
                Some(link) => *link,
                None => {
                    // True for a junction too, but not for a reparse point that names no other place,
                    // such as a cloud placeholder.
                    let link = match std::fs::symlink_metadata(self.top.join(dir)) {
                        Ok(meta) => meta.file_type().is_symlink(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => return Err(e),
                    };
                    self.seen.insert(dir.to_string(), link);
                    link
                }
            };
            if link {
                return Ok(Some(dir.to_string()));
            }
        }
        Ok(None)
    }
}

/// Whether a diff of `spec` reads files from the working tree: a single endpoint, no `--cached`. An
/// index or commit-to-commit diff compares stored objects.
fn reads_worktree(spec: &[&str]) -> bool {
    spec.len() == 1 && spec[0] != "--cached"
}

/// An error if any of `changed`, relative to the top of `root`'s working tree, passes through a link. One
/// that Git reports deleted counts only where the link is a junction Git was kept from following.
fn refuse_links(root: &Path, changed: &[Changed], limits: &Limits) -> Result<(), EvidenceError> {
    let top = work_tree(root, limits)?;
    let mut links = Links::below(&top);
    for Changed { path, deleted } in changed {
        let shown = String::from_utf8_lossy(path);
        let unchecked = |why: String| {
            EvidenceError::new(
                "link_forbidden",
                format!(
                    "the diff was withheld: could not check whether '{}' is reached through a \
                     junction or symlink: {why}",
                    shown.escape_debug()
                ),
            )
        };
        let path = match std::str::from_utf8(path) {
            Ok(path) => path,
            Err(_) if *deleted => continue,
            Err(e) => return Err(unchecked(e.to_string())),
        };
        if let Some(link) = links.above(path).map_err(|e| unchecked(e.to_string()))? {
            if *deleted && !crate::winsec::is_blocked_junction(&top.join(&link)) {
                continue;
            }
            return Err(EvidenceError::new(
                "link_forbidden",
                format!(
                    "the diff was withheld: '{}' is a junction or symlink, so the changed file '{}' is \
                     not the checkout's own and may be outside it. The user can replace the link with a \
                     real directory; until then, a diff limited by `path` to files elsewhere still works",
                    link.escape_debug(),
                    shown.escape_debug()
                ),
            ));
        }
    }
    Ok(())
}

/// The `-c` pairs re-applying [`Staging`]: a resolved `core.autocrlf`, and this binary as the LFS
/// filter. `process` rather than `clean` because only a `process` overrides a repository-level one
/// (see `crate::lfs`); `required=false` so a filter that cannot start leaves the diff as it was
/// before issue #150 -- noisier, and a binding that fails closed -- rather than failing the request.
///
/// If the command cannot be built, the override is an *empty* `process`, never nothing: Git then
/// runs neither a configured `process` nor a `clean` for `filter=lfs` paths (verified, Git 2.55) and
/// with `required=false` stages them raw. A configured LFS program is never left in force.
///
/// Every *other* filter driver the isolated runner can see is disabled the same way. A diff of the
/// working tree runs the `clean` (or `process`) program of each path's `filter` attribute, and the
/// isolated config still includes the repository's own -- so a reviewer choosing which paths to diff
/// could make the service run any program `.git/config` names as a filter, with whatever side
/// effects it has (`git-lfs clean` writes `.git/lfs/objects`). That is the same class of route
/// `--no-textconv` and `--no-ext-diff` close. The cost is fidelity, in the safe direction: a path
/// whose driver would have transformed it is staged raw, so its diff is noisier than native Git's and
/// a converged-hook binding over it fails closed. If the drivers cannot be enumerated the diff is
/// refused rather than run with an unknown program in force.
fn staging_overrides(
    root: &Path,
    spec: &[&str],
    staging: Staging,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Vec<String>, EvidenceError> {
    let mut args = Vec::new();
    // Only a working-tree diff (a single endpoint, no `--cached`) reads files through a filter; an
    // index or commit-to-commit diff compares stored objects. Those need no driver enumeration and
    // are never refused for one (review f2 on #156) -- the converged-hook binding is one.
    if let Some(value) = staging.autocrlf {
        args.extend(["-c".to_string(), value.config_override().to_string()]);
    }
    let disable = |args: &mut Vec<String>, driver: &str| {
        args.extend([
            "-c".to_string(),
            format!("filter.{driver}.process="),
            "-c".to_string(),
            format!("filter.{driver}.required=false"),
        ]);
    };
    let drivers = if reads_worktree(spec) {
        isolated_filter_drivers(root, limits, cancel, received_at)?
    } else {
        Vec::new()
    };
    for driver in drivers {
        // `-c` splits at the first `=`, so a driver whose (quoted-subsection) name contains one
        // cannot be overridden this way -- the override would set a different key and leave the
        // program in force. No real driver is named so; refuse rather than run it (review f1, #156).
        if driver.contains('=') {
            return Err(EvidenceError::new(
                "provider_failed",
                format!(
                    "the repository configures a Git filter driver named '{driver}', which the \
                     evidence service cannot disable because its name contains '='; working-tree \
                     diffs are refused while it is configured"
                ),
            ));
        }
        if !(staging.lfs && driver == "lfs") {
            disable(&mut args, &driver);
        }
    }
    if staging.lfs {
        let command = crate::lfs::filter_command().unwrap_or_default();
        args.extend([
            "-c".to_string(),
            format!("filter.lfs.process={command}"),
            "-c".to_string(),
            "filter.lfs.required=false".to_string(),
        ]);
    }
    Ok(args)
}

/// The filter driver names (`filter.<name>.*`) in the configuration the isolated runner itself reads
/// -- repository and worktree config and whatever they include, since system and global are off --
/// deduplicated. Read through the same runner so the set is exactly the one a diff would see.
fn isolated_filter_drivers(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Vec<String>, EvidenceError> {
    let out = run_classified(
        root,
        &["config", "--list", "-z"],
        limits,
        cancel,
        received_at,
    )
    .map_err(GitFailure::into_evidence)?;
    Ok(filter_drivers_in(&out))
}

/// Parse `git config --list -z` output (`key\nvalue\0` per entry) for filter driver names. The
/// section and variable are lowercased by Git; the driver (subsection) keeps its case and may itself
/// contain dots, so the name is everything between `filter.` and the last `.`.
fn filter_drivers_in(listing: &str) -> Vec<String> {
    // A set, not a scanned Vec: the listing is repository-controlled, so deduplication must not be
    // quadratic in it (review f3 on #156).
    let mut drivers: BTreeSet<&str> = BTreeSet::new();
    for entry in listing.split('\0') {
        let key = entry.split('\n').next().unwrap_or("");
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        let Some((driver, _variable)) = rest.rsplit_once('.') else {
            continue;
        };
        // An empty name counts: `filter=` in an attributes file selects `[filter ""]`, and Git runs it.
        drivers.insert(driver);
    }
    drivers.into_iter().map(str::to_string).collect()
}

/// Whether the user's own Git applies an LFS filter here: `filter.lfs.process` or `filter.lfs.clean`
/// set at any level. Read the way [`effective_autocrlf`] reads its key, and only ever reduced to a
/// bool: the configured program is never run, only the fact that one is configured is forwarded.
/// Unanswerable is `false`, which leaves the runner as it was before issue #150.
pub fn native_lfs_filter(root: &Path) -> bool {
    ["filter.lfs.process", "filter.lfs.clean"]
        .iter()
        .any(|key| {
            matches!(
                git_config_status(root, &["--get", key]),
                Some(ConfigLookup::Set(v)) if !v.trim().is_empty()
            )
        })
}

/// The checkout's effective `core.autocrlf` as the user's own Git sees it -- system, global, and
/// repository config, in Git's precedence -- or `None` when it is unset, cannot be read, or cannot
/// be applied faithfully.
///
/// These are the only Git calls made *without* the runner's config isolation, and they are
/// deliberately narrow: they run in the parent (which has the user's environment; the evidence child
/// may not), they only read keys with `git config --get`, which touches neither the index nor hooks,
/// and the answer is reduced to the closed [`AutoCrlf`] enum before anything uses it. `None` leaves
/// the diff exactly as it was before issue #135: noisier, never thinner.
///
/// It is also `None` whenever a user-level attributes file could apply. Such a file can mark paths
/// `-text`, which native Git honours but the isolated child may not see (a configured
/// `core.attributesFile` is dropped with the global config, and the default one depends on an
/// environment the child may not have). Forwarding `autocrlf` then could normalize away an
/// end-of-line change native Git would show -- a review thinner than it looks -- so the setting is
/// withheld rather than applied partially.
pub fn effective_autocrlf(root: &Path) -> Option<AutoCrlf> {
    if user_attributes_may_apply(root) {
        return None;
    }
    // `--type=bool-or-str` canonicalizes the way Git itself reads the key: a valueless `autocrlf`
    // is `true`, an empty one `false`, `input` stays `input`. Unset exits 1: Git's default applies.
    let value = git_config_get(root, &["--type=bool-or-str", "--get", "core.autocrlf"])?;
    AutoCrlf::parse(&value)
}

/// Whether a user-level attributes file could affect this checkout: a `core.attributesFile` set at
/// any level, or the default `$XDG_CONFIG_HOME/git/attributes` (else `~/.config/git/attributes`).
/// Unanswerable counts as yes, which withholds the override (the noisier, safe direction).
fn user_attributes_may_apply(root: &Path) -> bool {
    match git_config_status(root, &["--get", "core.attributesFile"]) {
        Some(ConfigLookup::Unset) => {}
        Some(ConfigLookup::Set(_)) | None => return true,
    }
    let mut defaults = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        defaults.push(std::path::PathBuf::from(xdg).join("git").join("attributes"));
    }
    for home in ["HOME", "USERPROFILE"] {
        if let Some(h) = std::env::var_os(home).filter(|v| !v.is_empty()) {
            defaults.push(
                std::path::PathBuf::from(h)
                    .join(".config")
                    .join("git")
                    .join("attributes"),
            );
        }
    }
    defaults.iter().any(|p| p.try_exists().unwrap_or(true))
}

enum ConfigLookup {
    Set(String),
    Unset,
}

/// `git config <args>` in `root` under the user's own configuration. `Some(Unset)` for the documented
/// "key not found" exit 1; `None` for any other failure.
fn git_config_status(root: &Path, args: &[&str]) -> Option<ConfigLookup> {
    let bin = crate::reviewer::on_path("git")?;
    let mut command = Command::new(bin);
    command
        .arg("--no-pager")
        .args(["-c", "core.fsmonitor="])
        .arg("config")
        .args(args)
        .current_dir(root)
        .env("GIT_PAGER", "")
        .env("PAGER", "");
    isolate_env(&mut command, root);
    let output = crate::reviewer::run(
        command,
        "",
        Duration::from_secs(10),
        &AtomicBool::new(false),
    )
    .ok()?;
    if output.timed_out || output.cancelled || output.stdout_truncated {
        return None;
    }
    if output.success {
        return Some(ConfigLookup::Set(
            output.stdout.lines().next().unwrap_or("").to_string(),
        ));
    }
    (output.exit == Some(1)).then_some(ConfigLookup::Unset)
}

/// The value of a set key, or `None` when it is unset or unreadable.
fn git_config_get(root: &Path, args: &[&str]) -> Option<String> {
    match git_config_status(root, args)? {
        ConfigLookup::Set(value) => Some(value),
        ConfigLookup::Unset => None,
    }
}

/// Resolve a revision to a full commit object id, or `None` if it does not name one.
///
/// Used to pin the endpoints of the canonical diff — the branch's upstream and the merge-base — to
/// fixed ids that cannot move mid-review, and to peel a ref to a commit. `rev` is trusted server
/// input (a configured/detected branch name or `@{upstream}`), never a model-supplied token, and it
/// is passed after `--end-of-options` so it can never be read as a flag.
pub fn resolve_commit(
    root: &Path,
    rev: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Option<String>, EvidenceError> {
    let args = vec![
        "rev-parse".to_string(),
        "--verify".to_string(),
        "--quiet".to_string(),
        "--end-of-options".to_string(),
        format!("{rev}^{{commit}}"),
    ];
    // `--verify --quiet` exits non-zero with empty stdout when the rev does not resolve; `run`
    // surfaces that as a `provider_failed`, so a resolvable-but-absent ref and a genuine git error
    // are told apart by the empty-vs-populated result rather than by the exit code alone.
    match run(root, &args, limits, cancel, received_at) {
        Ok(out) => {
            let id = out.trim().to_string();
            Ok(if id.is_empty() { None } else { Some(id) })
        }
        Err(_) => Ok(None),
    }
}

/// `git worktree list --porcelain` for the repository at `root`, through the same isolated runner
/// as every other evidence command. The per-call review root (issue #146) is accepted only when it
/// is one of the entries this lists.
pub fn list_worktrees(root: &Path, limits: &Limits) -> Result<String, EvidenceError> {
    let args = ["worktree", "list", "--porcelain"].map(String::from);
    run(root, &args, limits, &AtomicBool::new(false), Instant::now())
}

/// Whether the repository at `root` ignores the untracked path `rel` (root-relative, `/`-separated),
/// either directly or because an ancestor directory is ignored (issue #170). Asked through the same
/// isolated runner that composes the repository's diff, so it sees exactly the ignore rules that
/// diff honours: the repository's own `.gitignore` files and `info/exclude`, and no global or
/// system excludes. `ls-files --others --ignored --directory` rather than `check-ignore`, because it
/// exits 0 either way: "not ignored" is an empty answer, never confused with a failed command.
pub fn ignores_untracked(root: &Path, rel: &str, limits: &Limits) -> Result<bool, EvidenceError> {
    let args = [
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "--",
        rel,
    ]
    .map(String::from);
    let out = run(root, &args, limits, &AtomicBool::new(false), Instant::now())?;
    let target = format!("{}/", rel.trim_end_matches('/'));
    Ok(out
        .split('\0')
        .filter(|entry| entry.ends_with('/'))
        .any(|dir| target.starts_with(dir)))
}

/// Whether the repository at `root` has any index entry at or under `rel` (root-relative,
/// `/`-separated): a tracked file, including one force-added under an ignored path, or a gitlink.
/// Such an entry is part of `root`'s own diff whatever the ignore rules say (issue #170, review f2).
pub fn tracks_under(root: &Path, rel: &str, limits: &Limits) -> Result<bool, EvidenceError> {
    let args = ["ls-files", "-z", "--", rel].map(String::from);
    let out = run(root, &args, limits, &AtomicBool::new(false), Instant::now())?;
    Ok(out.split('\0').any(|entry| !entry.is_empty()))
}

/// The untracked directories at `root`, ignored or not, each collapsed to one `dir/` entry (issue
/// #217). No exclude options, so ignored directories are listed too; `--directory` keeps a wholly
/// untracked tree to one line however large it is, and git never descends into a nested repository,
/// so `engine/` is reported as itself. Individual untracked files are dropped.
pub fn untracked_directories(root: &Path, limits: &Limits) -> Result<Vec<String>, EvidenceError> {
    let args = [
        "ls-files",
        "-z",
        "--others",
        "--directory",
        "--no-empty-directory",
    ]
    .map(String::from);
    let out = run(root, &args, limits, &AtomicBool::new(false), Instant::now())?;
    Ok(out
        .split('\0')
        .filter(|entry| entry.ends_with('/'))
        .map(str::to_string)
        .collect())
}

/// The top level of the repository git discovers from `dir` (`rev-parse --show-toplevel`). A `.git`
/// git cannot use makes discovery continue upward, so a caller that means `dir` itself compares
/// this against it (issue #217).
pub fn show_toplevel(dir: &Path, limits: &Limits) -> Result<PathBuf, EvidenceError> {
    let args = ["rev-parse", "--show-toplevel"].map(String::from);
    let out = run(dir, &args, limits, &AtomicBool::new(false), Instant::now())?;
    Ok(PathBuf::from(out.trim()))
}

/// How many entries `git status --porcelain` reports for the repository at `root`: modified, staged
/// and untracked-not-ignored paths (issue #217). `status` runs `clean` filters on changed files, so they
/// are disabled as for a diff ([`staging_overrides`]); a driver that cannot be is an error. Uncommitted
/// edits inside a submodule are not counted ([`SUBMODULE_COMMIT_ONLY`]), nor are edits to
/// [`marked_files`], so 0 is no proof of a clean tree when there are any of either.
pub fn status_entry_count(root: &Path, limits: &Limits) -> Result<usize, EvidenceError> {
    let cancel = AtomicBool::new(false);
    let now = Instant::now();
    let mut args = staging_overrides(root, &["HEAD"], Staging::default(), limits, &cancel, now)?;
    args.extend(
        [
            "status",
            "--porcelain",
            "--untracked-files=normal",
            SUBMODULE_COMMIT_ONLY,
        ]
        .map(String::from),
    );
    let out = run(root, &args, limits, &cancel, now)?;
    Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
}

/// `merge-base(HEAD, @{upstream})` for the repository at `root`, or `None` when HEAD or its upstream
/// does not resolve or they share no history (issue #217: the fallback fork point for a nested
/// repository with no `origin` default branch).
pub fn upstream_fork_point(root: &Path, limits: &Limits) -> Result<Option<String>, EvidenceError> {
    let cancel = AtomicBool::new(false);
    let now = Instant::now();
    let Some(head) = resolve_commit(root, "HEAD", limits, &cancel, now)? else {
        return Ok(None);
    };
    let Some(upstream) = resolve_commit(root, "@{upstream}", limits, &cancel, now)? else {
        return Ok(None);
    };
    merge_base(root, &head, &upstream, limits, &cancel, now)
}

/// The merge-base of two commits — the branch's fork point when called as `merge_base(HEAD,
/// upstream)`. `None` when the two share no history. Both arguments are full object ids the handler
/// already resolved and validated.
pub fn merge_base(
    root: &Path,
    a: &str,
    b: &str,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<Option<String>, EvidenceError> {
    // No `--end-of-options`: `git merge-base` does not accept it, and would fail the whole
    // operation as "no merge base" (f2). It is unnecessary here anyway — both operands are full
    // hex object ids the caller validated, so neither can be read as an option or a ref.
    let args = vec!["merge-base".to_string(), a.to_string(), b.to_string()];
    match run(root, &args, limits, cancel, received_at) {
        Ok(out) => {
            let id = out.trim().to_string();
            Ok(if id.is_empty() { None } else { Some(id) })
        }
        // `merge-base` exits 1 with no output when there is no common ancestor; that is a `None`,
        // not an error, but any other failure (a bad object, a broken repo) still propagates.
        Err(_) => Ok(None),
    }
}

/// Run one bounded Git command, against the **request's** deadline rather than a fresh per-command
/// one.
///
/// `received_at` is the request's own receipt instant, not a duration snapshot, and the child's
/// timeout is computed from it at the last possible moment — after the PATH lookup and the command
/// setup, which are themselves filesystem work that a snapshot taken at the call site would have
/// silently spent (round-1 finding f2).
///
/// Two subtractions, both load-bearing:
///
/// - **The drain grace.** `reviewer::run` does not return when its timeout fires; it then collects
///   the child's pipes for up to `DRAIN_GRACE`. A budget that ignored that could answer a full ten
///   seconds after the deadline it claimed to honour — past the client ceiling, which is the whole
///   failure this change exists to prevent.
/// - **The configured per-operation timeout**, which still binds when it is the tighter of the two.
///
/// What is left is what the child may actually spend. If that is nothing, refuse rather than start
/// a process whose output nobody is waiting for.
fn run(
    root: &Path,
    args: &[String],
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<String, EvidenceError> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    run_classified(root, &borrowed, limits, cancel, received_at).map_err(GitFailure::into_evidence)
}

/// `run`'s body, with the failure kept classified rather than flattened to one code. `run` is the
/// thin wrapper that discards the classification for callers which do not act on it.
fn run_classified(
    root: &Path,
    args: &[&str],
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<String, GitFailure> {
    run_output(root, args, limits, cancel, received_at).map(|output| output.stdout)
}

/// [`run_classified`] with the command's warnings kept beside its output.
fn run_output(
    root: &Path,
    args: &[&str],
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<crate::reviewer::RunOutcome, GitFailure> {
    let bin = crate::reviewer::on_path("git").ok_or(GitFailure::NoGit)?;
    let mut command = Command::new(bin);
    command
        .args(ISOLATED_PREFIX)
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "")
        .env("PAGER", "")
        // Messages in English: `blocked_directories` reads one.
        .env("LC_ALL", "C");
    isolate_env(&mut command, root);
    // Computed here, immediately before the spawn, so the lookup and setup above are charged to the
    // request rather than to the child.
    let budget = super::core::child_budget(received_at)
        .min(Duration::from_millis(limits.operation_timeout_ms));
    if budget.is_zero() {
        return Err(GitFailure::OutOfTime(EvidenceError::new(
            "deadline_exceeded",
            format!(
                "`{}` was not started: the evidence request had already used {:.1}s, counting time \
                 queued behind earlier calls, and had none left for Git",
                describe(args),
                received_at.elapsed().as_secs_f32()
            ),
        )));
    }
    // A spawn or observe failure arrives as an `io::Error` with no exit code, no `timed_out` and
    // no `cancelled` to read, so it is classified here rather than inferred downstream.
    let started = Instant::now();
    let output = crate::reviewer::run(command, "", budget, cancel).map_err(|e| {
        GitFailure::Failed(EvidenceError::new(
            "provider_failed",
            format!("could not run git: {e}"),
        ))
    })?;
    if output.cancelled {
        return Err(GitFailure::Cancelled(EvidenceError::new(
            "cancelled",
            "Git evidence operation was cancelled",
        )));
    }
    if output.timed_out {
        return Err(GitFailure::OutOfTime(EvidenceError::new(
            "deadline_exceeded",
            format!(
                "`{}` was stopped after {:.1}s; its limit was {:.1}s, the smaller of the \
                 per-command timeout and what the evidence request had left for Git after {:.1}s on \
                 earlier steps and queueing",
                describe(args),
                started.elapsed().as_secs_f32(),
                budget.as_secs_f32(),
                started.duration_since(received_at).as_secs_f32()
            ),
        )));
    }
    if !output.success {
        let mut message = output.diagnostics();
        // A quiet probe explains nothing, so there is nothing to add to; `config` is the check itself.
        if args.first() != Some(&"config")
            && !output.stderr.trim().is_empty()
            && is_partial_clone(root, limits, cancel, received_at)
        {
            message.push_str(PARTIAL_CLONE_HINT);
        }
        return Err(GitFailure::Failed(EvidenceError::new(
            "provider_failed",
            message,
        )));
    }
    if output.stdout_truncated || output.stdout_incomplete || output.stdout_lossy {
        return Err(GitFailure::Failed(EvidenceError::new(
            "limit_exceeded",
            "git output was truncated, incomplete, or not valid UTF-8",
        )));
    }
    Ok(output)
}

/// Added to a failed command's message in a partial clone, where Git's own words for a missing object
/// ("bad tree object") do not say why it is missing or what to do about it.
const PARTIAL_CLONE_HINT: &str = "\n\nThis repository is a partial clone, and the evidence service never \
     fetches a missing object. If one is missing, the user can fetch them all before the review with \
     `git fetch --refetch --no-filter <remote>` (Git 2.36 or newer).";

/// Whether the repository's configuration makes it a partial clone. Unanswerable is `false`.
fn is_partial_clone(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> bool {
    let keys = r"^(extensions\.partialclone|remote\..*\.promisor)$";
    let args = ["config", "--get-regexp", keys];
    run_classified(root, &args, limits, cancel, received_at).is_ok()
}

/// A Git command for an error message: the subcommand and its long flags. `-c` overrides, flag
/// values, object ids and paths are left out.
fn describe(args: &[&str]) -> String {
    let mut words = vec!["git"];
    let mut rest = args.iter().copied();
    while let Some(arg) = rest.next() {
        match arg {
            "-c" => {
                rest.next();
            }
            "--" => break,
            _ if words.len() == 1 => words.push(arg),
            _ if arg.starts_with("--") => words.push(arg.split('=').next().unwrap_or(arg)),
            _ => {}
        }
    }
    words.join(" ")
}

/// The fixed arguments every isolated git child starts with.
///
/// - `core.fsmonitor=` and `core.hooksPath=NUL` keep a repository's own config from running a
///   program.
/// - `core.fscache=true` restores the file-system cache Git for Windows enables in the *system*
///   config, which the runner's `GIT_CONFIG_NOSYSTEM` drops (issue #226). Without it, `git status`
///   on a 100k-file tree measured ~800 ms against ~55 ms with it. Output was byte-identical in the
///   measured cases (status, ls-files, full diff, a junction); real symlinks were not tested. It runs
///   no program, and on a cache miss it lists the parent directory's metadata, which only answers
///   git's own `lstat`. See `docs/git-fscache-plan.md`. A git without fscache ignores the key.
/// - `log.showSignature=false`: with it on, showing a signed commit runs the configured `gpg.program`.
/// - `diff.autoRefreshIndex=false`: `git diff` otherwise rewrites the index of the repository it reads,
///   `GIT_OPTIONAL_LOCKS` or not, which also starts a hook defined in config (`hook.<name>.command`,
///   seen on Git 2.54), where `core.hooksPath` has no say.
/// - `diff.submodule=short`: `diff` would run `git diff` inside each submodule, under that submodule's
///   own config, `diff.external` included.
const ISOLATED_PREFIX: &[&str] = &[
    "--no-pager",
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.hooksPath=NUL",
    "-c",
    "core.fscache=true",
    "-c",
    "log.showSignature=false",
    "-c",
    "diff.autoRefreshIndex=false",
    "-c",
    "diff.submodule=short",
];

/// Passed to every command that compares submodules: only the commit one points to counts.
///
/// Looking for uncommitted edits inside a submodule means running `git status` in it, which runs filter
/// programs named in that submodule's own config; the overrides here cover only the drivers the outer
/// repository configures. Being a flag, it also outranks `submodule.<name>.ignore`, which even a
/// committed `.gitmodules` can set to `all` to hide a submodule's change of commit from the diff.
const SUBMODULE_COMMIT_ONLY: &str = "--ignore-submodules=dirty";

/// Inherited variables that point git at another repository, object store, index or history file,
/// or inject configuration (issue #218). Every git child the evidence code spawns has them removed,
/// so neither the server's environment nor an ambient reviewer's can redirect what it serves.
/// Removing `GIT_CONFIG_COUNT` also disables every `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`.
pub(crate) const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

/// A served repository's git layout, validated by [`validate_layout`] (issue #218). Paths are
/// canonical, without the verbatim prefix, so they can be handed to git as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The working tree's top level: the served root, or the repository top level containing it.
    pub work_tree: PathBuf,
    /// The repository's git directory: `<work_tree>/.git`, a linked worktree's
    /// `<common>/worktrees/<id>`, or a submodule's `.git/modules/<name>`.
    pub git_dir: PathBuf,
    /// Where the object store and shared refs live: `git_dir` itself except for a linked worktree.
    pub common_dir: PathBuf,
}

/// Roots whose git commands run pinned to a validated [`Layout`]. Registered by the evidence
/// service for the root it serves ([`pin`]), and consulted at every git spawn in this module.
///
/// Keyed on the root's *spelling* (verbatim prefix, separators and case normalized), never on what
/// it resolves to now: a root redirected through a junction after validation must still find its
/// pin, so git runs against the validated directories rather than discovering the new target
/// (review f1). The service passes the same root to every call, so the spelling is stable.
static PINS: std::sync::Mutex<Vec<(String, Layout)>> = std::sync::Mutex::new(Vec::new());

/// Keeps a root pinned while it lives; dropping it unpins the root.
#[derive(Debug)]
pub struct Pin {
    key: String,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut pins = PINS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = pins.iter().position(|(key, _)| *key == self.key) {
            pins.remove(i);
        }
    }
}

/// Pin `root`'s git commands to `layout` (issue #218): each runs with `GIT_DIR` and `GIT_WORK_TREE`
/// set, so neither discovery nor `core.worktree` plays any part after validation.
pub fn pin(root: &Path, layout: Layout) -> Pin {
    let key = super::core::normalize_path(root);
    PINS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((key.clone(), layout));
    Pin { key }
}

fn pinned(root: &Path) -> Option<Layout> {
    let pins = PINS.lock().unwrap_or_else(|e| e.into_inner());
    if pins.is_empty() {
        return None;
    }
    let key = super::core::normalize_path(root);
    pins.iter()
        .find(|(k, _)| *k == key)
        .map(|(_, layout)| layout.clone())
}

/// Remove [`SCRUBBED_ENV`] from `command`, forbid it to fetch, then pin it to `root`'s layout if one is
/// registered.
///
/// In a partial clone, Git fetches a missing object on demand, through a remote whose configuration can
/// name a program to run (issue #232). `GIT_NO_LAZY_FETCH` makes a missing object an error instead. A
/// Git too old to know it (it came with 2.45) still starts the fetch, but `GIT_ALLOW_PROTOCOL`, set to
/// allow none, stops that before it connects, and no repository configuration overrides it. Both reach
/// the Git processes Git itself starts, as for a submodule.
pub(crate) fn isolate_env(command: &mut Command, root: &Path) {
    for key in SCRUBBED_ENV {
        command.env_remove(key);
    }
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    if let Some(layout) = pinned(root) {
        command
            .env("GIT_DIR", &layout.git_dir)
            .env("GIT_WORK_TREE", &layout.work_tree);
    }
}

/// Canonicalize, without the verbatim prefix. `None` when the path cannot be resolved.
fn canon(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .map(crate::config::normalize_dir)
}

/// The largest metadata file [`read_small`] accepts.
const MAX_METADATA_BYTES: u64 = 64 * 1024;

/// A small metadata file git wrote (`.git`, `commondir`, `gitdir`, alternates), read whole. A file
/// over [`MAX_METADATA_BYTES`] is an error, never a prefix: git reads all of it, so a check that saw
/// only the start could pass a file whose later lines matter (review f2).
fn read_small(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_METADATA_BYTES {
        return Err(std::io::Error::other(format!(
            "larger than {MAX_METADATA_BYTES} bytes, which no git metadata file needs to be"
        )));
    }
    Ok(text)
}

/// Resolve a path git wrote into a metadata file, relative to the directory holding that file.
fn resolve_written(base: &Path, written: &str) -> Option<PathBuf> {
    let written = written.trim();
    if written.is_empty() {
        return None;
    }
    canon(&base.join(written))
}

/// Check that the repository served at `root` keeps every directory git reads inside itself
/// (issue #218, `docs/git-metadata-confinement-plan.md`). `root`'s `.git` -- or, when `root` is a
/// subdirectory, its top level's -- must have one of the three shapes git creates, each tied back to
/// this working tree; git's own discovery must agree with it (which catches `core.worktree`); the
/// object store must have no alternates; and no reparse point may sit where git reads objects or
/// metadata. Anything else is refused with `unsafe_git_layout`.
pub fn validate_layout(root: &Path, limits: &Limits) -> Result<Layout, EvidenceError> {
    let refuse = |m: String| EvidenceError::new("unsafe_git_layout", m);
    let root =
        canon(root).ok_or_else(|| refuse(format!("{} cannot be resolved", root.display())))?;
    let args = [
        "rev-parse",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
    ]
    .map(String::from);
    let out = run(
        &root,
        &args,
        limits,
        &AtomicBool::new(false),
        Instant::now(),
    )?;
    let mut lines = out.lines();
    let mut next = |what: &str| {
        lines
            .next()
            .and_then(|line| resolve_written(&root, line))
            .ok_or_else(|| {
                refuse(format!(
                    "git did not report a resolvable {what} for {}",
                    root.display()
                ))
            })
    };
    let work_tree = next("top level")?;
    let reported_git_dir = next("git directory")?;
    let reported_common_dir = next("common directory")?;
    if !root.starts_with(&work_tree) {
        return Err(refuse(format!(
            "git resolves the working tree of {} to {}, which does not contain it. Is \
             `core.worktree` set in this repository's config? Unset it to review this directory.",
            root.display(),
            work_tree.display()
        )));
    }
    let (git_dir, common_dir) = structural_layout(&work_tree, &refuse)?;
    if reported_git_dir != git_dir || reported_common_dir != common_dir {
        return Err(refuse(format!(
            "git reports {} (common {}) as the git directory of {}, but its `.git` names {} \
             (common {}); refusing a repository whose metadata disagrees with itself",
            reported_git_dir.display(),
            reported_common_dir.display(),
            work_tree.display(),
            git_dir.display(),
            common_dir.display()
        )));
    }
    reject_alternates(&common_dir, &refuse)?;
    reject_metadata_reparse(&git_dir, &common_dir, &refuse)?;
    Ok(Layout {
        work_tree,
        git_dir,
        common_dir,
    })
}

/// The git and common directories `<work_tree>/.git` names, accepted only in one of the three shapes
/// git itself creates (plan item 1).
fn structural_layout(
    work_tree: &Path,
    refuse: &dyn Fn(String) -> EvidenceError,
) -> Result<(PathBuf, PathBuf), EvidenceError> {
    let dotgit = work_tree.join(".git");
    let meta = std::fs::symlink_metadata(&dotgit)
        .map_err(|e| refuse(format!("{}: {e}", dotgit.display())))?;
    if super::core::metadata_is_reparse(&meta) {
        return Err(refuse(format!(
            "{} is a junction or symlink; git metadata must live in a real directory",
            dotgit.display()
        )));
    }
    if meta.is_dir() {
        let git_dir = canon(&dotgit)
            .ok_or_else(|| refuse(format!("{} cannot be resolved", dotgit.display())))?;
        return Ok((git_dir.clone(), git_dir));
    }
    if !meta.is_file() {
        return Err(refuse(format!(
            "{} is neither a directory nor a file",
            dotgit.display()
        )));
    }
    let text = read_small(&dotgit).map_err(|e| refuse(format!("{}: {e}", dotgit.display())))?;
    let git_dir = text
        .trim()
        .strip_prefix("gitdir:")
        .and_then(|target| resolve_written(work_tree, target))
        .ok_or_else(|| {
            refuse(format!(
                "{} does not name a git directory that resolves",
                dotgit.display()
            ))
        })?;
    let commondir = git_dir.join("commondir");
    if commondir.try_exists().unwrap_or(true) {
        // A linked worktree: `<common>/worktrees/<id>`, pointing back at this `.git` file.
        let common_dir = git_dir
            .parent()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("worktrees"))
            })
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let points_to = read_small(&commondir)
            .ok()
            .and_then(|written| resolve_written(&git_dir, &written));
        let back = read_small(&git_dir.join("gitdir"))
            .ok()
            .and_then(|written| resolve_written(&git_dir, &written));
        return match common_dir {
            Some(common) if points_to.as_ref() == Some(&common) && back == canon(&dotgit) => {
                Ok((git_dir, common))
            }
            _ => Err(refuse(format!(
                "{} names {}, which is not a linked worktree of a repository that points back to \
                 it (expected `<repository>/worktrees/<id>` with matching `commondir` and `gitdir`)",
                dotgit.display(),
                git_dir.display()
            ))),
        };
    }
    // A submodule: under `.git/modules/`, with `core.worktree` pointing back at this working tree.
    let mut parts = git_dir.components().map(|c| c.as_os_str());
    let under_modules = parts.by_ref().any(|c| c.eq_ignore_ascii_case(".git"))
        && parts
            .next()
            .is_some_and(|c| c.eq_ignore_ascii_case("modules"));
    let worktree_set =
        read_core_worktree(&git_dir).and_then(|written| resolve_written(&git_dir, &written));
    if under_modules && worktree_set.as_deref() == Some(work_tree) {
        return Ok((git_dir.clone(), git_dir));
    }
    Err(refuse(format!(
        "{} names {}, which is neither a linked worktree nor a submodule of this working tree; \
         a `.git` file must name a git directory that points back to it",
        dotgit.display(),
        git_dir.display()
    )))
}

/// `core.worktree` as written in `<git_dir>/config`, read by git itself. `--file` consults that one
/// file and, by default, none of its includes. `None` when unset or unreadable.
fn read_core_worktree(git_dir: &Path) -> Option<String> {
    let config = git_dir.join("config");
    let config = config.to_str()?;
    let args = ["config", "--file", config, "--get", "core.worktree"].map(String::from);
    run(
        git_dir,
        &args,
        &Limits::default(),
        &AtomicBool::new(false),
        Instant::now(),
    )
    .ok()
    .map(|out| out.trim().to_string())
    .filter(|v| !v.is_empty())
}

/// Plan item 3: an object store with alternates reads objects from elsewhere.
fn reject_alternates(
    common_dir: &Path,
    refuse: &dyn Fn(String) -> EvidenceError,
) -> Result<(), EvidenceError> {
    let path = common_dir.join("objects").join("info").join("alternates");
    let text = match read_small(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(refuse(format!("{}: {e}", path.display()))),
    };
    if text
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with('#'))
    {
        return Err(refuse(format!(
            "this repository borrows objects from another through {}. Run `git repack -a -d`, then \
             delete that file, to make it self-contained.",
            path.display()
        )));
    }
    Ok(())
}

/// Plan item 4: no reparse point at the git and common directories, their direct children, or the
/// direct children of `objects` (fan-out, `pack`, `info`). Deeper levels are not walked; see the
/// plan for why file-level redirects are an accepted residual.
fn reject_metadata_reparse(
    git_dir: &Path,
    common_dir: &Path,
    refuse: &dyn Fn(String) -> EvidenceError,
) -> Result<(), EvidenceError> {
    let check = |path: &Path| -> Result<(), EvidenceError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if super::core::metadata_is_reparse(&meta) => Err(refuse(format!(
                "{} is a junction or symlink; git metadata must not redirect outside the repository",
                path.display()
            ))),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(refuse(format!("{}: {e}", path.display()))),
        }
    };
    let children = |dir: &Path| -> Result<(), EvidenceError> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(refuse(format!("{}: {e}", dir.display()))),
        };
        for entry in entries {
            let entry = entry.map_err(|e| refuse(format!("{}: {e}", dir.display())))?;
            check(&entry.path())?;
        }
        Ok(())
    };
    for dir in [git_dir, common_dir] {
        check(dir)?;
        children(dir)?;
    }
    children(&common_dir.join("objects"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A fake runner: hands out one scripted outcome per call, in order.
    fn scripted(
        outcomes: Vec<Result<String, GitFailure>>,
    ) -> impl FnMut(&[&str]) -> Result<String, GitFailure> {
        let calls = RefCell::new(outcomes.into_iter());
        move |_args| {
            calls
                .borrow_mut()
                .next()
                .unwrap_or_else(|| panic!("the enumeration ran more commands than were scripted"))
        }
    }

    fn failed() -> GitFailure {
        GitFailure::Failed(EvidenceError::new("provider_failed", "exit 128"))
    }

    fn out_of_time() -> GitFailure {
        GitFailure::OutOfTime(EvidenceError::new("deadline_exceeded", "took too long"))
    }

    #[test]
    fn the_enumeration_unions_both_commands_and_drops_the_empty_tail() {
        let enumeration = enumerate(
            &Limits::default(),
            scripted(vec![
                Ok("untracked.txt\0".into()),
                Ok("a.txt\0sub/b.txt\0a.txt\0".into()),
            ]),
        )
        .unwrap();
        assert_eq!(enumeration.paths, ["a.txt", "sub/b.txt", "untracked.txt"]);
        assert!(enumeration.complete);
    }

    #[test]
    fn the_file_budget_truncates_the_enumeration_rather_than_failing_it() {
        let limits = Limits {
            max_files: 2,
            ..Default::default()
        };
        let enumeration = enumerate(
            &limits,
            scripted(vec![Ok(String::new()), Ok("a\0b\0c\0d\0".into())]),
        )
        .unwrap();
        assert_eq!(enumeration.paths, ["a", "b"]);
        assert!(
            !enumeration.complete,
            "a truncated list is not the whole tree"
        );
    }

    // The probe is the only command whose failure decides anything for the caller, so its three
    // outcomes must stay distinguishable all the way out of the enumeration (issue #86, f9).
    #[test]
    fn a_probe_failure_keeps_its_classification() {
        for (failure, expect_no_git) in [
            (GitFailure::NoGit, true),
            (failed(), false),
            (out_of_time(), false),
        ] {
            let error = enumerate(&Limits::default(), scripted(vec![Err(failure)])).unwrap_err();
            assert_eq!(matches!(error, GitFailure::NoGit), expect_no_git);
        }
    }

    // Git before 2.11 rejects `--recurse-submodules`. Without the retry that costs the whole
    // tracked file set; with it, only the submodule contents.
    #[test]
    fn a_rejected_recurse_flag_is_retried_as_plain_cached() {
        let enumeration = enumerate(
            &Limits::default(),
            scripted(vec![
                Ok("untracked.txt\0".into()),
                Err(failed()),
                Ok("a.txt\0".into()),
            ]),
        )
        .unwrap();
        assert_eq!(enumeration.paths, ["a.txt", "untracked.txt"]);
        assert!(
            !enumeration.complete,
            "the retry cannot see submodule contents, so the answer is not whole"
        );
    }

    #[test]
    fn a_second_command_that_ran_out_of_time_is_not_retried() {
        // Only two outcomes are scripted: a third call would panic, which is the assertion.
        let enumeration = enumerate(
            &Limits::default(),
            scripted(vec![Ok("untracked.txt\0".into()), Err(out_of_time())]),
        )
        .unwrap();
        assert_eq!(enumeration.paths, ["untracked.txt"]);
        assert!(!enumeration.complete);
    }

    // Cancellation is not a degraded answer to salvage. It has to survive both the second command
    // and its retry -- the retry used `.ok()`, which swallowed it.
    #[test]
    fn a_cancelled_command_is_never_salvaged_into_a_partial_enumeration() {
        let cancelled = || GitFailure::Cancelled(EvidenceError::new("cancelled", "stopped"));
        for script in [
            vec![Err(cancelled())],
            vec![Ok("untracked.txt\0".into()), Err(cancelled())],
            // The retry itself cancelled, after a `Failed` second command.
            vec![
                Ok("untracked.txt\0".into()),
                Err(failed()),
                Err(cancelled()),
            ],
        ] {
            let error = enumerate(&Limits::default(), scripted(script)).unwrap_err();
            assert!(
                matches!(error, GitFailure::Cancelled(_)),
                "cancellation was converted into an answer"
            );
        }
    }

    #[test]
    fn both_tracked_attempts_failing_keeps_the_untracked_half() {
        let enumeration = enumerate(
            &Limits::default(),
            scripted(vec![
                Ok("untracked.txt\0".into()),
                Err(failed()),
                Err(failed()),
            ]),
        )
        .unwrap();
        assert_eq!(enumeration.paths, ["untracked.txt"]);
        assert!(!enumeration.complete);
    }

    fn git(root: &Path, args: &[&str]) -> bool {
        let Some(bin) = crate::reviewer::on_path("git") else {
            return false;
        };
        Command::new(bin)
            .args(["-c", "user.email=test@example.invalid"])
            .args(["-c", "user.name=test"])
            .args(["-c", "protocol.file.allow=always"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(root)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn enumerated(root: &Path) -> Vec<String> {
        let cancel = AtomicBool::new(false);
        reviewable_paths(root, &Limits::default(), &cancel, Instant::now())
            .expect("enumeration failed")
            .paths
    }

    /// Set up a repository, or say why the test is being skipped. Real Git, no model, no network.
    fn repo(name: &str) -> Option<crate::testutil::TempDir> {
        if crate::reviewer::on_path("git").is_none() {
            eprintln!("skipping {name}: git is not on PATH");
            return None;
        }
        let dir = crate::testutil::temp_dir(name);
        if !git(dir.as_path(), &["init", "-q"]) {
            eprintln!("skipping {name}: git init failed");
            return None;
        }
        Some(dir)
    }

    #[test]
    fn autocrlf_parses_every_git_spelling_and_rejects_the_rest() {
        assert_eq!(AutoCrlf::parse("input"), Some(AutoCrlf::Input));
        for t in ["true", "TRUE", "yes", "on", "1", " true\n"] {
            assert_eq!(AutoCrlf::parse(t), Some(AutoCrlf::True), "{t:?}");
        }
        for f in ["false", "no", "off", "0"] {
            assert_eq!(AutoCrlf::parse(f), Some(AutoCrlf::False), "{f:?}");
        }
        // Ambiguous raw emptiness is not guessed at; `--type=bool-or-str` never produces it.
        assert_eq!(AutoCrlf::parse(""), None);
        assert_eq!(AutoCrlf::parse("core.fsmonitor=evil"), None);
        assert_eq!(AutoCrlf::parse("crlf"), None);
    }

    #[test]
    fn filter_driver_names_are_parsed_from_the_config_listing() {
        let listing = "core.bare\nfalse\0filter.lfs.clean\ngit-lfs clean -- %f\0\
                       filter.lfs.process\ngit-lfs filter-process\0\
                       filter.Crypt.v2.clean\ngit-crypt clean\0filter.x\n\0\0";
        assert_eq!(filter_drivers_in(listing), ["Crypt.v2", "lfs"]);
        assert!(filter_drivers_in("").is_empty());
    }

    /// No repository-configured filter program runs in the isolated runner, LFS or not, with or
    /// without LFS staging (follow-up to issue #150). Staged raw instead, the change still shows.
    #[test]
    fn no_configured_filter_program_runs_in_the_isolated_runner() {
        let Some(dir) = repo("evidence-filter-drivers") else {
            return;
        };
        let root = dir.as_path();
        let no_filter = [
            "-c",
            "filter.secret.process=",
            "-c",
            "filter.secret.required=false",
        ];
        std::fs::write(root.join(".gitattributes"), "*.sec filter=secret\n").unwrap();
        std::fs::write(root.join("a.sec"), "base\n").unwrap();
        assert!(git(root, &[&no_filter[..], &["add", "."]].concat()));
        assert!(git(root, &["commit", "-qm", "base"]));
        assert!(git(
            root,
            &["config", "filter.secret.clean", "touch clean.marker"]
        ));
        assert!(git(root, &["config", "filter.secret.required", "true"]));
        std::fs::write(root.join("a.sec"), "changed\n").unwrap();
        let ran = || root.join("clean.marker").exists();

        let limits = Limits::default();
        let cancel = AtomicBool::new(false);
        for lfs in [false, true] {
            let staging = Staging {
                autocrlf: None,
                lfs,
            };
            let patch = diff(
                root,
                &["HEAD"],
                "",
                staging,
                &limits,
                &cancel,
                Instant::now(),
            )
            .unwrap();
            assert!(patch.contains("+changed"), "{patch}");
            let (files, _, _) = numstat(
                root,
                &["HEAD"],
                "",
                staging,
                &limits,
                &cancel,
                Instant::now(),
            )
            .unwrap();
            assert_eq!(files, 1);
            assert!(!ran());
        }
        // The fixture can see a run: the same diff through plain Git runs the program.
        assert!(git(root, &["diff", "HEAD"]));
        assert!(
            ran(),
            "the fixture must be able to observe a configured filter running"
        );
    }

    /// Review f1 on #156: a driver whose name contains `=` cannot be overridden with `-c`, so the
    /// working-tree diff is refused and its program never runs.
    #[test]
    fn a_driver_named_with_an_equals_sign_refuses_the_diff() {
        let Some(dir) = repo("evidence-filter-equals") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join("a.sec"), "base\n").unwrap();
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        std::fs::write(root.join(".gitattributes"), "*.sec filter=evil=driver\n").unwrap();
        assert!(git(
            root,
            &["config", "filter.evil=driver.clean", "touch clean.marker"]
        ));
        std::fs::write(root.join("a.sec"), "changed\n").unwrap();
        let cancel = AtomicBool::new(false);
        let limits = Limits::default();
        let err = diff(
            root,
            &["HEAD"],
            "",
            Staging::default(),
            &limits,
            &cancel,
            Instant::now(),
        )
        .unwrap_err();
        assert!(err.message.contains("evil=driver"), "{}", err.message);
        assert!(!root.join("clean.marker").exists());
        // Object-to-object comparisons read no working-tree file and are not refused.
        assert!(diff(
            root,
            &["--cached", "HEAD"],
            "",
            Staging::default(),
            &limits,
            &cancel,
            Instant::now()
        )
        .is_ok());
        assert!(diff(
            root,
            &["HEAD", "HEAD"],
            "",
            Staging::default(),
            &limits,
            &cancel,
            Instant::now()
        )
        .is_ok());
        // The fixture is live: plain Git does run that driver.
        let _ = git(root, &["diff", "HEAD"]);
        assert!(root.join("clean.marker").exists());
    }

    /// Issue #150 (review f1): a repository's own `filter.lfs.*` never runs in the isolated runner,
    /// whether the override names this binary or is the empty fallback used when it cannot. The
    /// last step proves the fixture can see a run: with no LFS staging the configured program does.
    #[test]
    fn a_configured_lfs_program_never_runs_under_lfs_staging_issue_150() {
        let Some(dir) = repo("evidence-lfs-config") else {
            return;
        };
        let root = dir.as_path();
        let no_filter = [
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.required=false",
        ];
        std::fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
        std::fs::write(root.join("a.bin"), "base\n").unwrap();
        assert!(git(root, &[&no_filter[..], &["add", "."]].concat()));
        assert!(git(root, &["commit", "-qm", "base"]));
        assert!(git(
            root,
            &["config", "filter.lfs.process", "touch process.marker"]
        ));
        assert!(git(
            root,
            &["config", "filter.lfs.clean", "touch clean.marker"]
        ));
        std::fs::write(root.join("a.bin"), [9u8, 9]).unwrap();
        let ran = || root.join("process.marker").exists() || root.join("clean.marker").exists();

        let limits = Limits::default();
        let cancel = AtomicBool::new(false);
        let lfs = Staging {
            autocrlf: None,
            lfs: true,
        };
        let patch = diff(root, &["HEAD"], "", lfs, &limits, &cancel, Instant::now()).unwrap();
        assert!(patch.contains("+oid sha256:"), "{patch}");
        assert!(!ran());

        let fallback: Vec<String> = [&no_filter[..], &["diff", "HEAD"]]
            .concat()
            .iter()
            .map(|s| s.to_string())
            .collect();
        run(root, &fallback, &limits, &cancel, Instant::now()).unwrap();
        assert!(!ran());

        // Without LFS staging the configured program does not run either (it is disabled like any
        // other driver); plain Git shows the fixture can observe a run.
        let _ = diff(
            root,
            &["HEAD"],
            "",
            Staging::default(),
            &limits,
            &cancel,
            Instant::now(),
        );
        assert!(!ran());
        let _ = git(root, &["diff", "HEAD"]);
        assert!(
            ran(),
            "the fixture must be able to observe a configured filter running"
        );
    }

    /// Issue #135's own verification fixture: an LF-normalized blob checked out with CRLF, one line
    /// edited. Under the runner's isolated config (no system/global `core.autocrlf`) the working
    /// tree diffs as a whole-file rewrite; with the checkout's `core.autocrlf` re-applied it is the
    /// one semantic hunk native Git shows. A `-text` file keeps its real line-ending change.
    #[test]
    fn a_crlf_checkout_of_an_lf_blob_diffs_as_its_semantic_hunk_issue_135() {
        let Some(dir) = repo("evidence-autocrlf") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join(".gitattributes"), "raw.txt -text\n").unwrap();
        std::fs::write(root.join("f.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(root.join("raw.txt"), "x\ny\n").unwrap();
        assert!(git(root, &["-c", "core.autocrlf=false", "add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        std::fs::write(root.join("f.txt"), "a\r\nB\r\nc\r\n").unwrap();
        std::fs::write(root.join("raw.txt"), "x\r\ny\r\n").unwrap();

        let limits = Limits::default();
        let cancel = AtomicBool::new(false);
        let stat = |autocrlf, path: &str| {
            numstat(
                root,
                &["HEAD"],
                path,
                Staging {
                    autocrlf,
                    lfs: false,
                },
                &limits,
                &cancel,
                Instant::now(),
            )
            .unwrap()
        };
        // The bug: isolated config, no override -- every line of f.txt reads as changed.
        assert_eq!(stat(None, "f.txt"), (1, 3, 3));
        // The fix: the checkout's autocrlf re-applied -- only the edited line.
        assert_eq!(stat(Some(AutoCrlf::True), "f.txt"), (1, 1, 1));
        let patch = diff(
            root,
            &["HEAD"],
            "f.txt",
            Staging {
                autocrlf: Some(AutoCrlf::True),
                lfs: false,
            },
            &limits,
            &cancel,
            Instant::now(),
        )
        .unwrap();
        assert!(patch.contains("-b\n") && patch.contains("+B\n"), "{patch}");
        assert!(
            !patch.contains("-a\n") && !patch.contains("-c\n"),
            "{patch}"
        );
        // `-text` opts out of conversion, so its line-ending change is real and still shown.
        assert_eq!(stat(Some(AutoCrlf::True), "raw.txt"), (1, 2, 2));
        // An explicit `false` is honoured too: the CRLF bytes would be committed, so they show.
        assert_eq!(stat(Some(AutoCrlf::False), "f.txt"), (1, 3, 3));
    }

    #[test]
    fn effective_autocrlf_honours_repository_config_over_system_and_global() {
        let Some(dir) = repo("evidence-autocrlf-resolve") else {
            return;
        };
        let root = dir.as_path();
        // A user-level attributes file on the test machine withholds the override by design (see
        // `a_user_attributes_file_withholds_the_override`); this test needs that path clear.
        if user_attributes_may_apply(root) {
            eprintln!("skipping: a user-level git attributes file applies on this machine");
            return;
        }
        assert!(git(root, &["config", "core.autocrlf", "input"]));
        assert_eq!(effective_autocrlf(root), Some(AutoCrlf::Input));
        assert!(git(root, &["config", "core.autocrlf", "off"]));
        assert_eq!(effective_autocrlf(root), Some(AutoCrlf::False));
        // A valueless boolean is `true` to Git, and so here (review f2).
        assert!(git(root, &["config", "--unset", "core.autocrlf"]));
        let config = root.join(".git").join("config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[core]\n\tautocrlf\n");
        std::fs::write(&config, text).unwrap();
        assert_eq!(effective_autocrlf(root), Some(AutoCrlf::True));
    }

    #[test]
    fn a_user_attributes_file_withholds_the_override() {
        // Review f1: a `core.attributesFile` the isolated child cannot see may mark paths `-text`;
        // forwarding autocrlf would then normalize away an end-of-line change native Git shows.
        let Some(dir) = repo("evidence-autocrlf-attrs") else {
            return;
        };
        let root = dir.as_path();
        assert!(git(root, &["config", "core.autocrlf", "true"]));
        assert!(git(
            root,
            &["config", "core.attributesFile", "C:/nowhere/attributes"]
        ));
        assert!(user_attributes_may_apply(root));
        assert_eq!(effective_autocrlf(root), None);
    }

    // `--cached` alone would pass half of this. The untracked half is what proves the second
    // command is doing its job, and the ignored half is the point of the change.
    #[test]
    fn the_enumeration_covers_untracked_files_and_skips_ignored_ones() {
        let Some(dir) = repo("evidence-enumerate") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join(".gitignore"), "ignored.txt\nvendored/\n").unwrap();
        std::fs::write(root.join("tracked.txt"), "tracked").unwrap();
        std::fs::write(root.join("untracked.txt"), "untracked").unwrap();
        std::fs::write(root.join("ignored.txt"), "ignored").unwrap();
        std::fs::create_dir(root.join("vendored")).unwrap();
        std::fs::write(root.join("vendored").join("huge.bin"), "huge").unwrap();
        assert!(git(root, &["add", "tracked.txt", ".gitignore"]));
        assert!(git(root, &["commit", "-qm", "init"]));

        let paths = enumerated(root);
        assert!(paths.contains(&"tracked.txt".to_string()));
        assert!(
            paths.contains(&"untracked.txt".to_string()),
            "an untracked, unignored file is reviewable content: {paths:?}"
        );
        assert!(!paths.contains(&"ignored.txt".to_string()));
        assert!(
            !paths.iter().any(|p| p.starts_with("vendored/")),
            "the ignored tree is what issue #86 is about: {paths:?}"
        );
    }

    /// Issue #230: the `git status` scan must list exactly what `ls-files --others` does, in the same
    /// order. A missed untracked file would be a change the reviewer never sees.
    #[test]
    fn the_status_scan_lists_exactly_what_ls_files_does_issue_230() {
        let Some(dir) = repo("evidence-status-scan") else {
            return;
        };
        let write = |path: &str, text: &str| {
            let file = dir.as_path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        let sub = dir.as_path().join("sub-origin");
        let root = dir.as_path().join("super");
        for (path, text) in [
            ("sub-origin/s.txt", "s"),
            ("super/.gitignore", "*.log\nign/\n/bin/*\n!/bin/keep/\n"),
            ("super/a/.gitignore", "*.tmp\n!yes.tmp\n"),
            ("super/changed.txt", "one\n"),
            ("super/renamed.txt", "a file long enough to be a rename\n"),
            ("super/unstaged.txt", "u"),
            ("super/a/tracked.txt", "t"),
        ] {
            write(path, text);
        }
        for repository in [&sub, &root] {
            assert!(git(repository, &["init", "-q"]));
            assert!(git(repository, &["add", "."]));
            assert!(git(repository, &["commit", "-qm", "base"]));
        }
        assert!(git(
            &root,
            &["submodule", "add", "-q", "../sub-origin", "mod"]
        ));
        for path in [
            "new.txt",
            "sp ace/ f .txt",
            "-dash",
            "--others",
            "R  a.txt",
            "M  changed.txt",
            "u\u{e9}\u{65e5}/\u{1f600}.txt",
            "q'uote;&%$#@!~.txt",
            "x.log",
            "ign/i.txt",
            "bin/no.txt",
            "bin/keep/yes.txt",
            "a/no.tmp",
            "a/yes.tmp",
            "a/deep/er/n.txt",
            "mod/inside.txt",
            "nested/n.txt",
            "d1/d2/nested/n.txt",
            "d1/side.txt",
        ] {
            write(&format!("super/{path}"), "x");
        }
        write("super/changed.txt", "two\n");
        assert!(git(&root, &["mv", "renamed.txt", "moved.txt"]));
        assert!(git(&root, &["rm", "-q", "--cached", "unstaged.txt"]));
        for nested in ["nested", "d1/d2/nested"] {
            assert!(git(&root.join(nested), &["init", "-q"]));
        }

        let limits = Limits::default();
        let cancel = AtomicBool::new(false);
        let by_status = untracked_by_status(&root, &limits, &cancel, Instant::now())
            .unwrap()
            .expect("the top of a working tree is scanned with status");
        let by_ls_files = untracked_by_ls_files(&root, &limits, &cancel, Instant::now()).unwrap();
        assert_eq!(by_status, by_ls_files);
        for path in ["unstaged.txt", "R  a.txt", "--others", "nested/"] {
            assert!(by_status.iter().any(|p| p == path), "{path}: {by_status:?}");
        }
    }

    /// `git status` reports a whole repository from its top, so a root below that keeps `ls-files`.
    #[test]
    fn a_root_below_the_repository_top_lists_its_own_untracked_files() {
        let Some(dir) = repo("evidence-untracked-subdir") else {
            return;
        };
        let root = dir.as_path().join("below");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("mine.txt"), "x").unwrap();
        std::fs::write(dir.as_path().join("outside.txt"), "x").unwrap();
        let cancel = AtomicBool::new(false);
        let (paths, complete) =
            untracked_paths(&root, &Limits::default(), &cancel, Instant::now()).unwrap();
        assert_eq!(paths, ["mine.txt"]);
        assert!(complete);
    }

    /// `git status` reads changed files through their filters, which `ls-files` never did. Neither a
    /// driver that can be disabled, an empty name included, nor one that cannot (its name holds a `=`)
    /// may run.
    #[test]
    fn the_untracked_scan_runs_no_configured_filter_program() {
        for driver in ["secret", "", "evil=driver"] {
            let Some(dir) = repo("evidence-untracked-filter") else {
                return;
            };
            let root = dir.as_path();
            std::fs::write(root.join("a.sec"), "base\n").unwrap();
            assert!(git(root, &["add", "."]));
            assert!(git(root, &["commit", "-qm", "base"]));
            let attributes = format!("*.sec filter={driver}\n");
            std::fs::write(root.join(".gitattributes"), attributes).unwrap();
            let key = format!("filter.{driver}.clean");
            assert!(git(root, &["config", &key, "touch clean.marker"]));
            // The same length as the committed text, so only its content can tell them apart.
            std::fs::write(root.join("a.sec"), "diff\n").unwrap();
            let cancel = AtomicBool::new(false);
            let (paths, _) =
                untracked_paths(root, &Limits::default(), &cancel, Instant::now()).unwrap();
            assert_eq!(paths, [".gitattributes"], "{driver}");
            assert!(!root.join("clean.marker").exists(), "{driver}");
            // The fixture is live: plain Git does run that driver.
            let _ = git(root, &["status"]);
            assert!(root.join("clean.marker").exists(), "{driver}");
        }
    }

    /// A partial clone that has lost HEAD's tree, as a treeless clone would not have it yet, with a file
    /// `new.txt` untracked. Fetching the tree would run a program that leaves the returned marker.
    fn partial_clone_missing_a_tree(
        tag: &str,
    ) -> Option<(crate::testutil::TempDir, std::path::PathBuf)> {
        let dir = repo(tag)?;
        let root = dir.as_path();
        std::fs::create_dir(root.join("remote")).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        let marker = root.join(".git/fetch.marker");
        let program = format!(
            "touch '{}'; false",
            marker.to_string_lossy().replace('\\', "/")
        );
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", "./remote"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", program.as_str()),
            ("protocol.allow", "always"),
        ] {
            assert!(git(root, &["config", key, value]), "{key}");
        }
        let args = ["rev-parse", "HEAD^{tree}"];
        let cancel = AtomicBool::new(false);
        let tree =
            run_classified(root, &args, &Limits::default(), &cancel, Instant::now()).unwrap();
        let (fan, rest) = tree.trim().split_at(2);
        let object = root.join(".git/objects").join(fan).join(rest);
        std::fs::rename(&object, root.join(".git/lost-tree")).unwrap();
        std::fs::write(root.join("new.txt"), "x").unwrap();
        Some((dir, marker))
    }

    /// `git status` reads objects, which `ls-files` never did. With one missing from a partial clone,
    /// the scan must start no fetch and must still list the untracked files.
    #[test]
    fn the_untracked_scan_starts_no_fetch_in_a_partial_clone() {
        let Some((dir, marker)) = partial_clone_missing_a_tree("evidence-untracked-lazy-fetch")
        else {
            return;
        };
        let root = dir.as_path();
        let cancel = AtomicBool::new(false);
        let (paths, complete) =
            untracked_paths(root, &Limits::default(), &cancel, Instant::now()).unwrap();
        assert_eq!(paths, ["new.txt"]);
        assert!(complete);
        assert!(!marker.exists());
        // The fixture is live: plain Git does run that program.
        let _ = git(root, &["status"]);
        assert!(marker.exists());
    }

    /// Issue #232: a command that needs an object a partial clone lacks fails, saying why, and fetches
    /// nothing, since the fetch runs programs the repository's configuration names.
    #[test]
    fn a_missing_object_in_a_partial_clone_is_an_error_and_never_a_fetch_issue_232() {
        let Some((dir, marker)) = partial_clone_missing_a_tree("evidence-lazy-fetch") else {
            return;
        };
        let root = dir.as_path();
        let limits = Limits::default();
        let cancel = AtomicBool::new(false);
        let now = Instant::now();
        let head = resolve_commit(root, "HEAD", &limits, &cancel, now)
            .unwrap()
            .unwrap();
        let staging = Staging::default();
        for (what, result) in [
            (
                "diff",
                diff(root, &[&head], "", staging, &limits, &cancel, now),
            ),
            ("revision", revision(root, &head, "", &limits, &cancel, now)),
        ] {
            let error = result.expect_err(what);
            assert_eq!(error.code, "provider_failed", "{what}");
            assert!(
                error.message.contains("is a partial clone"),
                "{what}: {}",
                error.message
            );
            assert!(!marker.exists(), "{what} started a fetch");
        }

        // Each of the two settings is enough alone, so a Git that ignores `GIT_NO_LAZY_FETCH` is covered.
        let bin = crate::reviewer::on_path("git").unwrap();
        for dropped in ["GIT_NO_LAZY_FETCH", "GIT_ALLOW_PROTOCOL"] {
            let mut command = Command::new(&bin);
            command.args(["diff", "HEAD"]).current_dir(root);
            isolate_env(&mut command, root);
            command.env_remove(dropped);
            assert!(!command.output().unwrap().status.success());
            assert!(!marker.exists(), "without {dropped}");
        }
        // The fixture is live: with neither, the program runs.
        let _ = git(root, &["diff", "HEAD"]);
        assert!(marker.exists());
    }

    /// The explanation is for partial clones only: an ordinary failure keeps Git's own words.
    #[test]
    fn an_ordinary_failure_does_not_mention_partial_clones() {
        let Some(dir) = repo("evidence-not-partial") else {
            return;
        };
        let cancel = AtomicBool::new(false);
        let absent = "0123456789012345678901234567890123456789";
        let limits = Limits::default();
        let error =
            revision(dir.as_path(), absent, "", &limits, &cancel, Instant::now()).unwrap_err();
        assert_eq!(error.code, "provider_failed");
        assert!(
            !error.message.contains("partial clone"),
            "{}",
            error.message
        );
    }

    /// A shell command that leaves `marker` behind, as a repository would configure it.
    fn leaves(marker: &Path) -> String {
        format!("touch '{}'", marker.to_string_lossy().replace('\\', "/"))
    }

    /// A submodule's own config names a filter and an external diff, the outer repository asks for
    /// submodule diffs, and a committed `.gitmodules` asks to hide the submodule. No program may run,
    /// and the submodule's change of commit must still show.
    #[test]
    fn a_submodule_runs_no_program_and_cannot_hide_its_change_of_commit() {
        let Some(dir) = repo("evidence-submodule-programs") else {
            return;
        };
        let (sub, root) = (
            dir.as_path().join("sub-origin"),
            dir.as_path().join("super"),
        );
        for (repository, file) in [(&sub, "a.sec"), (&root, "t.txt")] {
            std::fs::create_dir(repository).unwrap();
            std::fs::write(repository.join(file), "base\n").unwrap();
            assert!(git(repository, &["init", "-q"]));
            assert!(git(repository, &["add", "."]));
            assert!(git(repository, &["commit", "-qm", "base"]));
        }
        let add = ["submodule", "add", "-q", "../sub-origin", "mod"];
        assert!(git(&root, &add));
        let hide = ["config", "-f", ".gitmodules", "submodule.mod.ignore", "all"];
        assert!(git(&root, &hide));
        assert!(git(&root, &["commit", "-qam", "add mod"]));
        let module = root.join("mod");
        std::fs::write(module.join("b.txt"), "more\n").unwrap();
        assert!(git(&module, &["add", "."]));
        assert!(git(&module, &["commit", "-qm", "second"]));
        assert!(git(&root, &["add", "-f", "mod"]));
        assert!(git(&root, &["commit", "-qm", "bump mod"]));

        let marker = dir.as_path().join("ran.marker");
        assert!(git(&root, &["config", "diff.submodule", "diff"]));
        assert!(git(
            &module,
            &["config", "filter.evil.clean", &leaves(&marker)]
        ));
        assert!(git(&module, &["config", "diff.external", &leaves(&marker)]));
        std::fs::write(module.join(".gitattributes"), "*.sec filter=evil\n").unwrap();
        // The same length as the committed text, so only its content can tell them apart.
        std::fs::write(module.join("a.sec"), "diff\n").unwrap();

        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let now = Instant::now();
        let staging = Staging::default();
        let commit = |rev: &str| {
            resolve_commit(&root, rev, &limits, &cancel, now)
                .unwrap()
                .unwrap()
        };
        let (before, head) = (commit("HEAD~1"), commit("HEAD"));
        for spec in [&[before.as_str()][..], &[before.as_str(), head.as_str()]] {
            let text = diff(&root, spec, "", staging, &limits, &cancel, now).unwrap();
            assert!(text.contains("+Subproject commit "), "{spec:?}: {text}");
            assert!(!text.contains("-dirty"), "{spec:?}: {text}");
            let (files, ..) = numstat(&root, spec, "", staging, &limits, &cancel, now).unwrap();
            assert_eq!(files, 1, "{spec:?}");
            binary_changes(&root, spec, staging, &limits, &cancel, now).unwrap();
        }
        let shown = revision(&root, &head, "", &limits, &cancel, now).unwrap();
        assert!(shown.contains("+Subproject commit "), "{shown}");
        // Its uncommitted edits are not counted, and nothing else changed.
        assert_eq!(status_entry_count(&root, &limits).unwrap(), 0);
        assert!(!marker.exists());

        // The fixture is live: plain Git runs a program for both kinds of diff.
        for args in [
            &["diff", "--ignore-submodules=none", "HEAD"][..],
            &["diff", "--ignore-submodules=none", "HEAD~1", "HEAD"],
        ] {
            let _ = git(&root, args);
            assert!(marker.exists(), "{args:?}");
            std::fs::remove_file(&marker).unwrap();
        }
    }

    /// The nested-repository check runs `git status` in a repository nobody declared (issue #217), so
    /// that repository's filters must not run. One that cannot be disabled is an error, not a count.
    #[test]
    fn counting_status_entries_runs_no_configured_filter_program() {
        for (driver, disabled) in [("evil", true), ("evil=driver", false)] {
            let Some(dir) = repo("evidence-status-count-filter") else {
                return;
            };
            let root = dir.as_path();
            std::fs::write(root.join("a.sec"), "base\n").unwrap();
            assert!(git(root, &["add", "."]));
            assert!(git(root, &["commit", "-qm", "base"]));
            let attributes = format!("*.sec filter={driver}\n");
            std::fs::write(root.join(".gitattributes"), attributes).unwrap();
            let marker = root.join(".git/ran.marker");
            let key = format!("filter.{driver}.clean");
            assert!(git(root, &["config", &key, &leaves(&marker)]));
            std::fs::write(root.join("a.sec"), "diff\n").unwrap();
            let count = status_entry_count(root, &Limits::default());
            assert_eq!(count.ok(), disabled.then_some(2), "{driver}");
            assert!(!marker.exists(), "{driver}");
            let _ = git(root, &["status"]);
            assert!(marker.exists(), "{driver}");
        }
    }

    /// Showing a signed commit can run the configured `gpg.program`, and any author can push a commit
    /// that carries a signature.
    #[test]
    fn showing_a_signed_commit_runs_no_configured_signature_program() {
        let Some(dir) = repo("evidence-show-signature") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let now = Instant::now();
        let args = ["rev-parse", "HEAD^{tree}"];
        let tree = run_classified(root, &args, &limits, &cancel, now).unwrap();
        let commit = format!(
            "tree {}\nauthor t <t@example.com> 1700000000 +0000\n\
             committer t <t@example.com> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\nsigned\n",
            tree.trim()
        );
        std::fs::write(root.join(".git/signed"), commit).unwrap();
        let args = ["hash-object", "-t", "commit", "-w", ".git/signed"];
        let signed = run_classified(root, &args, &limits, &cancel, now).unwrap();
        let signed = signed.trim();
        let marker = root.join(".git/ran.marker");
        let program = root.join(".git/verify.sh");
        std::fs::write(&program, format!("#!/bin/sh\n{}\n", leaves(&marker))).unwrap();
        let program = program.to_string_lossy().replace('\\', "/");
        assert!(git(root, &["config", "gpg.program", &program]));
        assert!(git(root, &["config", "log.showSignature", "true"]));

        let shown = revision(root, signed, "", &limits, &cancel, now).unwrap();
        assert!(shown.contains("signed"), "{shown}");
        history(root, "", signed, &limits, &cancel, now).unwrap();
        assert!(!marker.exists());
        let _ = git(root, &["show", signed]);
        assert!(marker.exists());
    }

    /// `git diff` refreshes the index of a file whose timestamp alone changed, which would write to the
    /// reviewed repository and, on a Git with hooks in config, run one.
    #[test]
    fn a_diff_never_writes_the_index() {
        let Some(dir) = repo("evidence-diff-index") else {
            return;
        };
        let root = dir.as_path();
        let file = root.join("a.txt");
        std::fs::write(&file, "a\n").unwrap();
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        let marker = root.join(".git/ran.marker");
        assert!(git(
            root,
            &["config", "hook.evil.command", &leaves(&marker)]
        ));
        assert!(git(
            root,
            &["config", "hook.evil.event", "post-index-change"]
        ));
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let handle = std::fs::File::options().write(true).open(&file).unwrap();
        handle.set_modified(old).unwrap();
        drop(handle);

        let index = || std::fs::read(root.join(".git/index")).unwrap();
        let before = index();
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let staging = Staging::default();
        let text = diff(
            root,
            &["HEAD"],
            "",
            staging,
            &limits,
            &cancel,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(text, "");
        assert!(index() == before, "the diff rewrote the index");
        assert!(!marker.exists());
        // The fixture is live: plain Git does rewrite it.
        assert!(git(root, &["diff", "HEAD"]));
        assert!(index() != before);
    }

    /// Git can finish before it is assigned to the job, which then fails; its result still counts.
    #[test]
    fn a_child_that_already_exited_counts_as_contained() {
        let Some(bin) = crate::reviewer::on_path("git") else {
            return;
        };
        let job = crate::winjob::JobObject::new().unwrap();
        let mut child = Command::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(!job.assign(&child), "the premise: Windows refuses this");
        assert!(contained(&job, &mut child));
    }

    /// Issue #235: edits to a marked file are missing from a diff, so the marks themselves are reported.
    #[test]
    fn marked_files_are_found() {
        let Some(dir) = repo("evidence-marked") else {
            return;
        };
        let root = dir.as_path();
        for file in ["assume", "both", "gone", "plain", "skip"] {
            std::fs::write(root.join(file), "base\n").unwrap();
        }
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let marked = |path: &str| {
            let found = marked_files(root, path, &limits, &cancel, Instant::now()).unwrap();
            assert_eq!(found.count, found.sample.len());
            found.sample
        };
        assert!(marked("").is_empty());

        let assume = ["update-index", "--assume-unchanged", "assume", "both"];
        assert!(git(root, &assume));
        assert!(git(
            root,
            &["update-index", "--skip-worktree", "both", "gone", "skip"]
        ));
        for file in ["assume", "both", "skip"] {
            std::fs::write(root.join(file), "edit\n").unwrap();
        }
        // Outside a sparse checkout, a deletion is hidden just like an edit.
        std::fs::remove_file(root.join("gone")).unwrap();
        assert_eq!(marked(""), ["assume", "both", "gone", "skip"]);
        assert_eq!(marked("skip"), ["skip"]);
        assert!(marked("plain").is_empty());

        // The premise: Git shows none of this.
        let staging = Staging::default();
        let text = diff(
            root,
            &["HEAD"],
            "",
            staging,
            &limits,
            &cancel,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(text, "");
        assert_eq!(status_entry_count(root, &limits).unwrap(), 0);
    }

    /// In a sparse checkout, a file left out is not reported and one that is on disk is compared, unless
    /// the repository's config asks Git to go on ignoring it: then every mark is reported. An
    /// assume-unchanged file is hidden there as anywhere.
    #[test]
    fn a_sparse_checkout_reports_no_absent_file_and_hides_no_present_one() {
        let Some(dir) = repo("evidence-marked-sparse") else {
            return;
        };
        let root = dir.as_path();
        std::fs::create_dir_all(root.join("in")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        for file in ["in/a", "in/skip", "out/absent", "out/assume", "out/back"] {
            std::fs::write(root.join(file), "base\n").unwrap();
        }
        assert!(git(root, &["add", "."]));
        assert!(git(root, &["commit", "-qm", "base"]));
        if !git(root, &["sparse-checkout", "set", "in"]) {
            eprintln!("skipping: this Git has no sparse-checkout");
            return;
        }
        let assume = [
            "update-index",
            "--assume-unchanged",
            "out/absent",
            "out/assume",
        ];
        assert!(git(root, &assume));
        assert!(git(root, &["update-index", "--skip-worktree", "in/skip"]));
        std::fs::create_dir_all(root.join("out")).unwrap();
        for file in ["in/skip", "out/assume", "out/back"] {
            std::fs::write(root.join(file), "edit\n").unwrap();
        }
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let marked = || {
            marked_files(root, "", &limits, &cancel, Instant::now())
                .unwrap()
                .sample
        };
        let staging = Staging::default();
        let shown = || {
            diff(
                root,
                &["HEAD"],
                "",
                staging,
                &limits,
                &cancel,
                Instant::now(),
            )
            .unwrap()
        };
        assert_eq!(marked(), ["out/assume"]);
        let text = shown();
        assert!(
            text.contains("b/in/skip") && text.contains("b/out/back"),
            "{text}"
        );
        assert!(
            !text.contains("out/assume") && !text.contains("out/absent"),
            "{text}"
        );

        let expect = "sparse.expectFilesOutsideOfPatterns";
        assert!(git(root, &["config", expect, "true"]));
        assert_eq!(shown(), "");
        assert_eq!(
            marked(),
            ["in/skip", "out/absent", "out/assume", "out/back"]
        );
    }

    /// The listing is read as a stream: past the text runner's output cap, with entries split between
    /// reads, every mark is counted and only the first few are named.
    #[test]
    fn marked_files_are_counted_on_an_index_larger_than_the_output_cap() {
        let Some(dir) = repo("evidence-marked-large") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join("x"), "x\n").unwrap();
        assert!(git(root, &["add", "x"]));
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let id = object_id(root, "", "x", &limits, &cancel, Instant::now())
            .unwrap()
            .unwrap();
        let long = "n".repeat(180);
        let entries: String = (0..50_000)
            .map(|i| format!("100644 {id} 0\t{long}{i:05}\n"))
            .collect();
        std::fs::write(root.join(".git/entries"), entries).unwrap();
        let bin = crate::reviewer::on_path("git").unwrap();
        let fed = Command::new(bin)
            .args(["update-index", "--index-info"])
            .current_dir(root)
            .stdin(std::fs::File::open(root.join(".git/entries")).unwrap())
            .status()
            .unwrap();
        assert!(fed.success());
        let marks: Vec<String> = (0..50_000)
            .step_by(4_000)
            .map(|i| format!("{long}{i:05}"))
            .collect();
        let mut args = vec!["update-index", "--assume-unchanged"];
        args.extend(marks.iter().map(String::as_str));
        assert!(git(root, &args));
        let found = marked_files(root, "", &limits, &cancel, Instant::now()).unwrap();
        assert_eq!(found.count, marks.len());
        assert_eq!(found.sample, marks[..MARKED_SAMPLE]);
    }

    #[test]
    fn an_error_names_a_git_command_without_its_overrides_values_or_paths() {
        let args = [
            "-c",
            "core.autocrlf=true",
            "diff",
            "--numstat",
            "-z",
            "--find-renames=50%",
            "0123456789012345678901234567890123456789",
            "--",
            "--a-path",
        ];
        assert_eq!(describe(&args), "git diff --numstat --find-renames");
    }

    #[test]
    fn a_git_command_out_of_time_is_named_with_the_time_it_took() {
        let Some(dir) = repo("evidence-timeout-message") else {
            return;
        };
        let cancel = AtomicBool::new(false);
        // A command certain to be running still when its time is up.
        let args = ["-c", "alias.linger=!sleep 30", "linger"];
        let message = |limits: &Limits, received_at| {
            let failure = run_classified(dir.as_path(), &args, limits, &cancel, received_at);
            let error = failure.unwrap_err().into_evidence();
            assert_eq!(error.code, "deadline_exceeded");
            error.message
        };
        let hurried = Limits {
            operation_timeout_ms: 300,
            ..Limits::default()
        };
        let stopped = message(&hurried, Instant::now());
        assert!(
            stopped.starts_with("`git linger` was stopped after "),
            "{stopped}"
        );
        assert!(stopped.contains("its limit was 0.3s"), "{stopped}");
        let long_ago = Instant::now() - Duration::from_secs(60);
        let refused = message(&Limits::default(), long_ago);
        assert!(
            refused.starts_with("`git linger` was not started: "),
            "{refused}"
        );
        assert!(refused.contains("used 60."), "{refused}");
    }

    /// Only the tracked files count, once each, and the answer never claims a tree that would fit.
    #[test]
    fn tracked_files_over_the_budget_are_found_without_the_untracked_scan() {
        let Some(dir) = repo("evidence-tracked-budget") else {
            return;
        };
        for name in ["a.txt", "b.txt"] {
            std::fs::write(dir.as_path().join(name), name).unwrap();
        }
        assert!(git(dir.as_path(), &["add", "."]));
        std::fs::write(dir.as_path().join("untracked.txt"), "x").unwrap();
        let cancel = AtomicBool::new(false);
        for (max_files, over) in [(1, true), (2, false)] {
            let limits = Limits {
                max_files,
                ..Limits::default()
            };
            assert_eq!(
                tracked_files_exceed_budget(dir.as_path(), &limits, &cancel, Instant::now()),
                over
            );
        }
    }

    // `$GIT_DIR/info/exclude` is one of the standard sources `--exclude-standard` reads, and it
    // still works under this runner's isolated config -- unlike a custom global `core.excludesFile`,
    // which does not, deliberately (see `reviewable_paths`).
    #[test]
    fn repository_local_excludes_are_honoured() {
        let Some(dir) = repo("evidence-exclude") else {
            return;
        };
        let root = dir.as_path();
        std::fs::write(root.join("hidden.txt"), "hidden").unwrap();
        assert!(enumerated(root).contains(&"hidden.txt".to_string()));
        std::fs::write(
            root.join(".git").join("info").join("exclude"),
            "hidden.txt\n",
        )
        .unwrap();
        assert!(!enumerated(root).contains(&"hidden.txt".to_string()));
    }

    // `ls-files --cached --others` reports a submodule as the bare gitlink and never its contents,
    // which would silently drop every submodule file from search and drift.
    #[test]
    fn submodule_contents_are_enumerated_and_the_gitlink_is_not() {
        let Some(outer) = repo("evidence-submodule") else {
            return;
        };
        let sub = outer.as_path().join("sub-origin");
        std::fs::create_dir(&sub).unwrap();
        if !git(&sub, &["init", "-q"]) {
            eprintln!("skipping: could not init the submodule origin");
            return;
        }
        std::fs::write(sub.join("inside.txt"), "inside").unwrap();
        assert!(git(&sub, &["add", "-A"]));
        assert!(git(&sub, &["commit", "-qm", "init"]));

        let super_root = outer.as_path().join("super");
        std::fs::create_dir(&super_root).unwrap();
        if !git(&super_root, &["init", "-q"])
            || !git(
                &super_root,
                &["submodule", "add", "-q", "../sub-origin", "sub"],
            )
        {
            eprintln!("skipping: could not add the submodule");
            return;
        }
        std::fs::write(super_root.join("top.txt"), "top").unwrap();
        assert!(git(&super_root, &["add", "-A"]));
        assert!(git(&super_root, &["commit", "-qm", "init"]));

        let paths = enumerated(&super_root);
        assert!(
            paths.contains(&"sub/inside.txt".to_string()),
            "submodule contents must be covered: {paths:?}"
        );
        assert!(
            !paths.contains(&"sub".to_string()),
            "the bare gitlink is not a file: {paths:?}"
        );
        assert!(paths.contains(&".gitmodules".to_string()));
    }

    #[test]
    fn provider_rejects_missing_git_root_without_a_shell() {
        let root = std::env::temp_dir();
        let cancel = AtomicBool::new(false);
        let result = history(&root, "", "", &Limits::default(), &cancel, Instant::now());
        assert!(result.is_err());
    }

    /// The text of [`super::diff`].
    fn diff(
        root: &Path,
        spec: &[&str],
        path: &str,
        staging: Staging,
        limits: &Limits,
        cancel: &AtomicBool,
        received_at: Instant,
    ) -> Result<String, EvidenceError> {
        super::diff(root, spec, path, staging, limits, cancel, received_at).map(|d| d.text)
    }

    /// The counts of [`super::diff`].
    fn numstat(
        root: &Path,
        spec: &[&str],
        path: &str,
        staging: Staging,
        limits: &Limits,
        cancel: &AtomicBool,
        received_at: Instant,
    ) -> Result<(usize, usize, usize), EvidenceError> {
        super::diff(root, spec, path, staging, limits, cancel, received_at)
            .map(|d| (d.files, d.insertions, d.deletions))
    }

    /// The patch is what `git diff` alone prints, and the counts are what `--numstat` gives, including for
    /// names Git quotes, changed lines that look like headers, and output settings of the repository's own.
    #[test]
    fn one_run_gives_the_same_patch_and_counts_issue_238() {
        let Some((_dir, r, _other)) = layout_fixture("diff-one-run") else {
            return;
        };
        let w = |name: &str, text: &str| std::fs::write(r.join(name), text).unwrap();
        w("dashes.sql", "-- one\n++ two\n@@ -1,9 +1,9 @@\n\nkeep\n");
        w("näme ✓.txt", "a\nb\n");
        w("no-newline", "a\nb");
        w("moved.txt", "1\n2\n3\n4\n5\n6\n7\n8\n");
        w("gone.txt", "x\n");
        w("empty", "");
        std::fs::write(r.join("bin"), [0u8, 1]).unwrap();
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-qm", "base"]);
        w(
            "dashes.sql",
            "-- 1\n++ two\n\n@@ -1 +1 @@\ndiff --git a/x b/x\nkeep\n",
        );
        w("näme ✓.txt", "a\nc\nd\n");
        w("no-newline", "a\nc");
        std::fs::rename(r.join("moved.txt"), r.join("to ü.txt")).unwrap();
        w("to ü.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        std::fs::remove_file(r.join("gone.txt")).unwrap();
        w("empty", "now\n");
        std::fs::write(r.join("bin"), [0u8, 2]).unwrap();
        w("added.txt", "one\n");
        sh(&r, &["add", "-A"]);

        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let plain = |format: &[&str]| {
            let mut args = vec!["diff", "--no-color"];
            args.extend(format);
            args.push("HEAD");
            run_classified(&r, &args, &limits, &cancel, Instant::now()).unwrap()
        };
        for setting in [
            ["user.name", "x"],
            ["core.quotePath", "false"],
            ["diff.suppressBlankEmpty", "true"],
            ["color.ui", "always"],
            ["diff.context", "0"],
            ["diff.noprefix", "true"],
            ["diff.renames", "false"],
        ] {
            sh(&r, &["config", setting[0], setting[1]]);
            let numbers = plain(&["--numstat"]);
            let sum = |column: usize| -> usize {
                let cell = |l: &str| l.split('\t').nth(column).unwrap().parse().unwrap_or(0);
                numbers.lines().map(cell).sum()
            };
            let now = Instant::now();
            let got =
                super::diff(&r, &["HEAD"], "", Staging::default(), &limits, &cancel, now).unwrap();
            assert_eq!(got.text, plain(&[]), "{setting:?}");
            assert!(got.text.contains("diff --git"), "{setting:?}");
            assert_eq!(
                (got.files, got.insertions, got.deletions),
                (numbers.lines().count(), sum(0), sum(1)),
                "{setting:?}"
            );
        }
    }

    #[test]
    fn quoted_paths_are_read_back_and_other_output_is_refused() {
        assert_eq!(unquote("a b/c").unwrap(), b"a b/c");
        assert_eq!(unquote(r#""a\tb\"c\\d""#).unwrap(), b"a\tb\"c\\d");
        assert_eq!(unquote(r#""n\303\244\377""#).unwrap(), b"n\xc3\xa4\xff");
        for bad in [r#""a"#, r#""a\q""#, r#""a\30""#, r#""a\""#] {
            assert_eq!(unquote(bad), None, "{bad}");
        }
        let raw = ":1 1 a b R100\told\tnew\n:1 0 a 0 D\tgone\n\npatch\n";
        let (changed, patch) = split_raw(raw).unwrap();
        let entry = |path: &[u8], deleted| Changed {
            path: path.to_vec(),
            deleted,
        };
        assert_eq!(changed, [entry(b"new", false), entry(b"gone", true)]);
        assert_eq!(patch, "patch\n");
        assert_eq!(split_raw("").unwrap().1, "");
        assert!(split_raw("diff --git a/x b/x\n").is_none());
    }

    /// Issue #238: a file with a new timestamp and the same content is no change, and one with the same
    /// size and other content is.
    #[test]
    fn a_new_timestamp_alone_is_no_change() {
        let Some((_dir, r, _other)) = layout_fixture("diff-stale") else {
            return;
        };
        for name in ["a.txt", "b.txt"] {
            std::fs::write(r.join(name), "same\n").unwrap();
        }
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-qm", "base"]);
        let later = std::time::SystemTime::now() + Duration::from_secs(100);
        for (name, text) in [("a.txt", "same\n"), ("b.txt", "edit\n")] {
            std::fs::write(r.join(name), text).unwrap();
            let file = std::fs::File::options().write(true).open(r.join(name));
            file.unwrap().set_modified(later).unwrap();
        }
        assert_eq!(worktree_counts(&r).unwrap(), (1, 1, 1));
    }

    #[test]
    fn a_working_tree_diff_out_of_time_says_what_may_help() {
        let hinted = |failure, spec: &[&str]| {
            explain_diff_failure(failure, spec)
                .message
                .contains("`git status`")
        };
        assert!(hinted(out_of_time(), &["HEAD"]));
        assert!(!hinted(out_of_time(), &["--cached", "HEAD"]));
        assert!(!hinted(out_of_time(), &["a", "b"]));
        assert!(!hinted(failed(), &["HEAD"]));
    }

    #[test]
    fn a_failed_stream_says_why() {
        let Some((_dir, r, _other)) = layout_fixture("stream-error") else {
            return;
        };
        let never = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(20);
        let e = cat_blob(&r, &"1".repeat(40), 100, deadline, &never, |_| Ok(())).unwrap_err();
        assert_eq!(e.code, "provider_failed");
        assert!(
            e.message.contains("exit code: 128") && e.message.contains("fatal: "),
            "{}",
            e.message
        );
    }

    /// [`numstat`] for a working-tree diff of `root` against HEAD.
    fn worktree_counts(root: &Path) -> Result<(usize, usize, usize), EvidenceError> {
        let (limits, cancel) = (Limits::default(), AtomicBool::new(false));
        let staging = Staging::default();
        numstat(
            root,
            &["HEAD"],
            "",
            staging,
            &limits,
            &cancel,
            Instant::now(),
        )
    }

    /// The counts come from one listing of changes and line counts, in which a rename has a different
    /// shape. Only its new name is a file in the working tree.
    #[test]
    fn changes_are_counted_and_checked_for_links() {
        let Some((_dir, r, other)) = layout_fixture("numstat-links") else {
            return;
        };
        for sub in ["a/deep", "gone", "moved"] {
            std::fs::create_dir_all(r.join(sub)).unwrap();
        }
        let long = "one\ntwo\nthree\nfour\nfive\nsix\n";
        std::fs::write(r.join("a/deep/f.txt"), "f\n").unwrap();
        std::fs::write(r.join("gone/g.txt"), "g\n").unwrap();
        std::fs::write(r.join("moved/m.txt"), long).unwrap();
        std::fs::write(r.join("bin"), [0u8, 1, 2]).unwrap();
        sh(&r, &["add", "-A"]);
        sh(&r, &["commit", "-qm", "more"]);
        assert_eq!(worktree_counts(&r).unwrap(), (0, 0, 0));

        std::fs::write(r.join("bin"), [0u8, 3]).unwrap();
        std::fs::write(r.join("a/deep/f.txt"), "f\nmore\n").unwrap();
        std::fs::remove_dir_all(r.join("gone")).unwrap();
        std::fs::remove_dir_all(r.join("moved")).unwrap();
        std::fs::create_dir(r.join("new")).unwrap();
        std::fs::write(r.join("new/m.txt"), format!("{long}seven\n")).unwrap();
        sh(&r, &["add", "-N", "new/m.txt"]);
        // `bin`, `f.txt` +1, `g.txt` -1, and the rename +1.
        assert_eq!(worktree_counts(&r).unwrap(), (4, 2, 1));

        // A link where only deleted files were hides nothing and shows nothing.
        junction(&r.join("gone"), &other);
        assert_eq!(worktree_counts(&r).unwrap(), (4, 2, 1));

        // The new name of a rename, and a link higher up than the file's own directory. The
        // repository's configuration cannot change what the paths are relative to.
        let elsewhere = other.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::rename(r.join("new"), elsewhere.join("new")).unwrap();
        junction(&r.join("new"), &elsewhere.join("new"));
        assert!(worktree_counts(&r).unwrap_err().message.contains("'new'"));
        std::fs::remove_dir(r.join("new")).unwrap();
        std::fs::rename(r.join("a"), elsewhere.join("a")).unwrap();
        junction(&r.join("a"), &elsewhere.join("a"));
        sh(&r, &["config", "diff.relative", "true"]);
        std::fs::create_dir(r.join("below")).unwrap();
        for root in [r.clone(), r.join("below")] {
            let refused = worktree_counts(&root).unwrap_err();
            assert_eq!(refused.code, "link_forbidden");
            assert!(refused.message.contains("'a'"), "{}", refused.message);
        }
    }

    // ---- issue #218: git metadata must not resolve outside the served root ----

    /// `git` with isolated config, run in `dir`. Panics on failure: these fixtures must build.
    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "user.name=test",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn junction(link: &Path, target: &Path) {
        let ok = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "mklink /J {}", link.display());
    }

    /// A temp directory holding `r` (the repository under review, one commit) and `other` (an
    /// unrelated repository with a committed `secret.txt` and an untracked `loose.txt`). Canonical
    /// paths. `None`, with a note, when git is not on PATH.
    fn layout_fixture(tag: &str) -> Option<(crate::testutil::TempDir, PathBuf, PathBuf)> {
        if crate::reviewer::on_path("git").is_none() {
            eprintln!("skipping {tag}: git is not on PATH");
            return None;
        }
        let dir = crate::testutil::temp_dir(tag);
        let base = canon(dir.as_path()).unwrap();
        let (r, other) = (base.join("r"), base.join("other"));
        for (repo, file) in [(&r, "a.txt"), (&other, "secret.txt")] {
            std::fs::create_dir(repo).unwrap();
            sh(repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join(file), "x\n").unwrap();
            sh(repo, &["add", "."]);
            sh(repo, &["commit", "-qm", "one"]);
        }
        std::fs::write(other.join("loose.txt"), "x\n").unwrap();
        Some((dir, r, other))
    }

    fn refused(root: &Path) -> String {
        let err = validate_layout(root, &Limits::default()).expect_err("layout should be refused");
        assert_eq!(err.code, "unsafe_git_layout", "{err:?}");
        err.message
    }

    fn accepted(root: &Path) -> Layout {
        validate_layout(root, &Limits::default()).expect("layout should be accepted")
    }

    #[test]
    fn a_plain_repository_and_a_subdirectory_of_one_are_accepted() {
        let Some((_dir, r, _)) = layout_fixture("layout-plain") else {
            return;
        };
        let layout = accepted(&r);
        assert_eq!(layout.work_tree, r);
        assert_eq!(layout.git_dir, r.join(".git"));
        assert_eq!(layout.common_dir, r.join(".git"));
        std::fs::create_dir(r.join("sub")).unwrap();
        assert_eq!(accepted(&r.join("sub")), layout);
    }

    #[test]
    fn core_worktree_pointing_elsewhere_is_refused() {
        let Some((_dir, r, other)) = layout_fixture("layout-core-worktree") else {
            return;
        };
        sh(&r, &["config", "core.worktree", other.to_str().unwrap()]);
        assert!(refused(&r).contains("core.worktree"));
        // At an ancestor, the top level contains the root, but it is not where `.git` lives.
        sh(
            &r,
            &[
                "config",
                "core.worktree",
                r.parent().unwrap().to_str().unwrap(),
            ],
        );
        refused(&r);
    }

    #[test]
    fn alternates_are_refused() {
        let Some((_dir, r, other)) = layout_fixture("layout-alternates") else {
            return;
        };
        let info = r.join(".git").join("objects").join("info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("alternates"), "# only a comment\n\n").unwrap();
        accepted(&r);
        let foreign = other.join(".git").join("objects");
        std::fs::write(info.join("alternates"), format!("{}\n", foreign.display())).unwrap();
        assert!(refused(&r).contains("git repack -a -d"));
    }

    /// Review f2: git reads the whole alternates file, so a check that saw only a padded prefix
    /// would pass an entry hidden past it. An oversized file is refused outright.
    #[test]
    fn an_alternates_entry_hidden_past_the_read_limit_is_refused() {
        let Some((_dir, r, other)) = layout_fixture("layout-alternates-padded") else {
            return;
        };
        let info = r.join(".git").join("objects").join("info");
        std::fs::create_dir_all(&info).unwrap();
        let padding = "
"
        .repeat(MAX_METADATA_BYTES as usize);
        let foreign = other.join(".git").join("objects");
        std::fs::write(
            info.join("alternates"),
            format!(
                "{padding}{}
",
                foreign.display()
            ),
        )
        .unwrap();
        assert!(refused(&r).contains("larger than"));
    }

    /// Review f1: the pin is found by the root's spelling, not by what it resolves to now, so a root
    /// redirected (here: removed) after validation still runs pinned, never by discovery.
    #[test]
    fn a_pin_is_found_by_the_roots_spelling_even_after_it_stops_resolving() {
        let Some((_dir, r, _)) = layout_fixture("layout-pin-spelling") else {
            return;
        };
        let link = r.parent().unwrap().join("link");
        junction(&link, &r);
        let verbatim = PathBuf::from(format!(r"\\?\{}", link.display()));
        let held = pin(&verbatim, accepted(&r));
        std::fs::remove_dir(&link).unwrap();
        let layout = pinned(&link).expect("the moved root is still pinned");
        assert_eq!(layout.work_tree, r);
        drop(held);
        assert_eq!(pinned(&link), None);
    }

    #[test]
    fn junctions_in_git_metadata_are_refused() {
        let Some((_dir, r, other)) = layout_fixture("layout-junctions") else {
            return;
        };
        let objects = r.join(".git").join("objects");
        let fanout = objects.join("zz");
        junction(&fanout, &other.join(".git").join("objects").join("info"));
        assert!(refused(&r).contains("junction"));
        std::fs::remove_dir(&fanout).unwrap();
        accepted(&r);

        let moved = r.join(".git").join("objects-real");
        std::fs::rename(&objects, &moved).unwrap();
        junction(&objects, &moved);
        refused(&r);
        std::fs::remove_dir(&objects).unwrap();
        std::fs::rename(&moved, &objects).unwrap();
        accepted(&r);

        let dotgit = r.join(".git");
        let real = r.parent().unwrap().join("r-git");
        std::fs::rename(&dotgit, &real).unwrap();
        junction(&dotgit, &real);
        refused(&r);
    }

    #[test]
    fn a_git_file_naming_an_unrelated_repository_is_refused() {
        let Some((_dir, r, other)) = layout_fixture("layout-borrowed") else {
            return;
        };
        std::fs::remove_dir_all(r.join(".git")).unwrap();
        let foreign = other.join(".git");
        std::fs::write(r.join(".git"), format!("gitdir: {}\n", foreign.display())).unwrap();
        // Git itself takes this at face value, with `r` as the working tree; only the missing
        // back-pointer tells it apart from a real worktree or submodule.
        assert!(refused(&r).contains("points back"));
    }

    #[test]
    fn linked_worktrees_are_accepted_wherever_they_live() {
        let Some((_dir, r, _)) = layout_fixture("layout-worktrees") else {
            return;
        };
        let nested = r.join(".claude").join("worktrees").join("w");
        sh(&r, &["worktree", "add", "-q", nested.to_str().unwrap()]);
        let sibling = r.parent().unwrap().join("sib");
        sh(&r, &["worktree", "add", "-q", sibling.to_str().unwrap()]);
        for wt in [&nested, &sibling] {
            let wt = canon(wt).unwrap();
            let layout = accepted(&wt);
            assert_eq!(layout.work_tree, wt);
            assert_eq!(layout.common_dir, r.join(".git"));
            assert!(layout.git_dir.starts_with(r.join(".git").join("worktrees")));
        }
        // `--relative-paths` (git 2.48+) writes both pointers relative; older git lacks the flag.
        let relative = r.parent().unwrap().join("rel");
        let made = Command::new("git")
            .args(["worktree", "add", "-q", "--relative-paths"])
            .arg(&relative)
            .current_dir(&r)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .status()
            .is_ok_and(|s| s.success());
        if made {
            assert!(std::fs::read_to_string(relative.join(".git"))
                .unwrap()
                .contains("gitdir: .."));
            accepted(&canon(&relative).unwrap());
        } else {
            eprintln!("skipping --relative-paths: this git does not support it");
        }
    }

    #[test]
    fn a_worktree_whose_git_dir_points_back_elsewhere_is_refused() {
        let Some((_dir, r, _)) = layout_fixture("layout-worktree-mismatch") else {
            return;
        };
        let parent = r.parent().unwrap();
        let (a, b) = (parent.join("a"), parent.join("b"));
        sh(&r, &["worktree", "add", "-q", a.to_str().unwrap()]);
        sh(&r, &["worktree", "add", "-q", b.to_str().unwrap()]);
        let b_git = std::fs::read_to_string(b.join(".git")).unwrap();
        std::fs::write(a.join(".git"), b_git).unwrap();
        refused(&canon(&a).unwrap());
    }

    #[test]
    fn a_submodule_is_accepted_only_with_its_back_pointer() {
        let Some((_dir, r, other)) = layout_fixture("layout-submodule") else {
            return;
        };
        sh(
            &r,
            &["submodule", "add", "-q", other.to_str().unwrap(), "sub"],
        );
        let sub = canon(&r.join("sub")).unwrap();
        let layout = accepted(&sub);
        assert_eq!(layout.work_tree, sub);
        assert_eq!(layout.git_dir, r.join(".git").join("modules").join("sub"));
        assert_eq!(layout.common_dir, layout.git_dir);
        sh(
            &r,
            &[
                "config",
                "--file",
                ".git/modules/sub/config",
                "--unset",
                "core.worktree",
            ],
        );
        refused(&sub);
    }

    /// Issue #226: the runner turns Git for Windows' fscache back on, which its config isolation
    /// would otherwise drop. Command-line `-c` values are visible to `git config --get`, so this
    /// shows the setting reaching git through the real runner, with no local config setting it.
    #[test]
    fn the_runner_enables_fscache() {
        let Some(dir) = repo("git-fscache") else {
            return;
        };
        let args = ["config".to_string(), "--get".into(), "core.fscache".into()];
        let out = run(
            dir.as_path(),
            &args,
            &Limits::default(),
            &AtomicBool::new(false),
            Instant::now(),
        )
        .expect("git config --get core.fscache");
        assert_eq!(out.trim(), "true");
    }

    #[test]
    fn the_runner_scrubs_inherited_git_variables_and_applies_a_pin() {
        let envs = |command: &Command| -> Vec<(String, Option<String>)> {
            command
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };
        let dir = crate::testutil::temp_dir("layout-isolate-env");
        let root = canon(dir.as_path()).unwrap();
        let mut unpinned = Command::new("git");
        isolate_env(&mut unpinned, &root);
        let removed = envs(&unpinned);
        for key in SCRUBBED_ENV {
            assert!(
                removed.contains(&(key.to_string(), None)),
                "{key} is not removed"
            );
        }
        let layout = Layout {
            work_tree: root.clone(),
            git_dir: root.join("g"),
            common_dir: root.join("c"),
        };
        let held = pin(&root, layout);
        let mut pinned = Command::new("git");
        isolate_env(&mut pinned, &root);
        let set = envs(&pinned);
        let value = |key: &str| {
            set.iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(
            value("GIT_DIR"),
            Some(root.join("g").to_string_lossy().into_owned())
        );
        assert_eq!(
            value("GIT_WORK_TREE"),
            Some(root.to_string_lossy().into_owned())
        );
        drop(held);
        let mut after = Command::new("git");
        isolate_env(&mut after, &root);
        assert_eq!(
            envs(&after).iter().find(|(k, _)| k == "GIT_DIR"),
            Some(&("GIT_DIR".to_string(), None)),
            "dropping the pin unpins the root"
        );
    }

    /// The pin is what keeps a mid-turn `core.worktree` from redirecting a validated root: with it,
    /// the evidence runner still lists `r`'s own untracked files; without it, `other`'s appear.
    #[test]
    fn a_pinned_root_ignores_core_worktree_added_after_validation() {
        let Some((_dir, r, other)) = layout_fixture("layout-pinned") else {
            return;
        };
        std::fs::write(r.join("mine.txt"), "x\n").unwrap();
        let untracked = || {
            untracked_paths(
                &r,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
            )
            .map(|(paths, _)| paths)
            .unwrap_or_default()
        };
        let held = pin(&r, accepted(&r));
        sh(&r, &["config", "core.worktree", other.to_str().unwrap()]);
        assert_eq!(untracked(), ["mine.txt"]);
        drop(held);
        assert!(
            untracked().iter().any(|p| p == "loose.txt"),
            "control: unpinned, git follows core.worktree into the other repository"
        );
    }
}
