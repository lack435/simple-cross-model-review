//! Cross-process serialization and crash-recovery for reviewer-profile setup.
//!
//! Setting up a profile (authorizing it, provisioning its home, or re-logging it in) mutates
//! per-machine state that concurrent setups — in one server or across separate server processes —
//! must not race on. So each setup runs inside a [`SetupSession`] holding an **OS-level, cross-process
//! exclusive setup lock keyed by the effective home** ([`crate::session::ExclusiveLock`], released even
//! if the process dies). Steps that rename or repair the home additionally take the **home lock**
//! exclusively — the file every review of that home holds shared — and record a small **provisional
//! marker** (the journal) that such a step is (or was) in progress. If a prior setup died mid-flight,
//! the next one to take the locks finds and recovers that marker. Only those steps contend with
//! reviews; authorize-only does not (#228).
//!
//! **Operations.** Authorize-only touches no credential state (setup lock plus the shared side of
//! the home lock, which reviews also hold). First-provision and
//! re-login drive a vendor login into a nonce-named **staging** dir (created `FILE_CREATE`-exclusive —
//! the ownership proof), verify + confirm identity while holding its handle, then **no-replace** rename
//! it into place; re-login moves the existing home aside to `.old-<nonce>` first. Every filesystem step
//! is preceded by a **write-ahead [`Journal`]** flushed to stable storage, so [`recover`] — run inside
//! [`SetupSession::begin`], before the operation is even classified — can replay a crashed run to a
//! consistent state from the actual presence of the journalled paths. Recovery never deletes a final
//! home (only marker-verified quarantine), never restores/deletes `.old` without proving its object
//! identity, and certifies a commit against the store. The in-process `OwnedStaging` guard rolls back a
//! pre-swap failure; once the swap begins the session is *armed*, so an uncommitted drop leaves the
//! journal for the next `begin` to recover.
//!
//! **Cross-user residual:** the vendor login lock is per-user (`{base}/auth/login.lock`), so it
//! serializes one user's concurrent logins across profiles but not two different users on one machine;
//! that rarer collision surfaces as the vendor's own fixed-port bind failure rather than a clean
//! "another login in progress". See `docs/reviewer-account-profiles-3b-plan.md` (f19).

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::approval::{ApprovalDetails, ApprovalOutcome, ApprovalRow, ApprovalServer};
use crate::cancel::RequestCancel;
use crate::config::{Config, ReviewerKind, ReviewerSpec};
use crate::errors::{self, Failure};
use crate::profile::ProfileSelector;
use crate::reviewer::AuthMethod;
use crate::session::{now_unix, ExclusiveLock};

/// How long the approval page waits for the human before giving up. The MCP call blocks for this
/// long, well within the client tool timeout.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long to wait for another process's setup of the same profile before giving up.
const SETUP_LOCK_WAIT: Duration = Duration::from_secs(10);

/// How long a provisional marker is considered live. The exclusive lock is the primary liveness
/// signal (it releases when its holder dies), so this is a secondary bound: a marker older than this
/// is treated as abandoned and reclaimed even if the lock discipline were somehow bypassed.
const MARKER_TTL_SECS: u64 = 30 * 60;

/// How long the review path waits for the shared per-home lock before concluding a setup is in
/// progress ([f5]).
const SHARED_LOCK_WAIT: Duration = Duration::from_secs(10);

/// Acquire the **shared** side of the per-home setup lock for the review path ([f5]).
///
/// Held across the whole review attempt so a setup swap (which takes the *exclusive* side of the very
/// same lock file) cannot rename the home out from under a live review. Contends on
/// `{base}/auth/setup-{home_key}.lock` — the home lock [`SetupSession::lock_home`] takes before
/// recovery or provisioning — so a review and a home swap of one profile mutually exclude, while
/// concurrent reviews (all shared) coexist. Authorize-only setup takes only the shared side
/// ([`SetupSession::share_home`]), so it coexists with reviews too (#228).
///
/// `Ok(None)` **only** when no profile base is resolvable (nothing to contend with — proceed unlocked,
/// exactly as before this feature). Every other error propagates (f7): a lock we cannot set up must
/// make the review **fail closed** rather than silently skip the lock and race a setup swap. The auth
/// directory is created *secured* (the same protected dir setup uses), so the review and setup contend
/// on one file another user cannot tamper with.
pub fn acquire_review_home_lock(
    effective_home: &Path,
) -> io::Result<Option<crate::session::SharedLock>> {
    let Some(base) = crate::profile::profile_base() else {
        return Ok(None);
    };
    let auth = base.join("auth");
    std::fs::create_dir_all(&auth)?;
    crate::winsec::create_secured_dir(&auth)?;
    let key = home_key(effective_home);
    let lock_path = auth.join(format!("setup-{key}.lock"));
    crate::session::SharedLock::acquire(&lock_path, SHARED_LOCK_WAIT).map(Some)
}

/// The operation a setup journal records. `AuthorizeOnly` creates nothing, so it needs no recovery
/// beyond clearing the marker; the two provisioning operations are recovered by the presence-driven
/// state machine in [`recover`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Operation {
    #[default]
    AuthorizeOnly,
    FirstProvision,
    Relogin,
}

/// The ownership-nonce marker file written inside a nonce-named staging dir at creation and carried
/// into `home` by the rename. Recovery only ever deletes/quarantines a directory whose marker matches
/// the journal nonce, so it can never touch a home this run did not create (f13/f-a2).
const OWNED_MARKER: &str = ".cross-review-owned";

/// The write-ahead journal beside the setup lock: the in-progress marker extended with everything
/// recovery needs to reach a consistent state after a crash at any point (f2/f8/f-a3/f-b1..b5). Written
/// **before** each filesystem mutation. Older/authorize-only markers deserialize via the field
/// defaults (operation `AuthorizeOnly`, empty paths), so they are simply cleared.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Journal {
    holder_pid: u32,
    /// A per-run random nonce: the ownership proof for staging/rejected dirs, and a guard against a
    /// recycled pid being mistaken for the same run.
    holder_nonce: String,
    /// Unix seconds after which this marker is considered abandoned (secondary to the lock).
    expiry_unix: u64,
    #[serde(default)]
    operation: Operation,
    /// The final home path this setup targets.
    #[serde(default)]
    home: String,
    /// The nonce-named staging dir this run exclusively created (once created).
    #[serde(default)]
    staging_path: Option<String>,
    /// The nonce-named `.old` the existing home was moved aside to (re-login).
    #[serde(default)]
    old_path: Option<String>,
    /// The nonce-named quarantine path an uncommitted home was moved to.
    #[serde(default)]
    rejected_path: Option<String>,
    /// The `(volume, file-index)` identity of the home captured before `home → .old`, so recovery can
    /// prove `.old` is the object it moved aside, not a replacement (f-a3).
    #[serde(default)]
    old_file_id: Option<(u32, u64)>,
    /// The exact allowlist entry this run commits, so recovery can certify whether the commit landed
    /// (f-b4).
    #[serde(default)]
    expected_entry: Option<crate::allowlist::AllowEntry>,
    /// Advisory phase hint; recovery is driven by path presence, not this.
    #[serde(default)]
    phase: String,
}

/// What recovery decided about the found journal: clear it (a consistent state was reached), or retain
/// it because the state is ambiguous / unprovable and needs a human — in which case [`begin`] refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    Clear,
    Retain,
}

/// Why a setup could not start or proceed. Each case gets its own caller-facing message (#228): a real
/// concurrent setup is named, and reviews holding the profile home are not misreported as a setup.
#[derive(Debug)]
pub enum BeginError {
    /// Another setup of this profile holds the lock, with its holder record when that is readable. A
    /// setup from a cross-review that predates the separate setup lock has no record.
    SetupInProgress(Option<SetupHolder>),
    /// Reviews hold the shared side of the profile-home lock, and this step needs it exclusively
    /// because it replaces or repairs the profile home.
    ReviewsRunning,
    Io(io::Error),
}

impl From<io::Error> for BeginError {
    fn from(e: io::Error) -> Self {
        BeginError::Io(e)
    }
}

/// Who holds a setup, recorded beside the setup lock so a refused caller can be told (#228). Purely
/// diagnostic: the lock, not this file, is what excludes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetupHolder {
    pub pid: u32,
    pub started_unix: u64,
    #[serde(default)]
    pub launch_root: String,
}

/// A live setup of one profile home.
///
/// It holds two OS-level locks keyed by the effective home (#228):
///
/// - the **setup lock** (`setup-{key}.serial.lock`), always, from [`begin`](Self::begin) to drop. Only
///   setups take it, so two setups of one home exclude each other while reviews never contend on it;
/// - the **home lock** (`setup-{key}.lock`, the file whose shared side every review of this home holds
///   across its attempt, [f5]), exclusively, only once a step will rename or repair the home: crash
///   recovery of a provisioning journal, and provisioning itself ([`lock_home`](Self::lock_home)).
///   Authorize-only takes only its *shared* side ([`share_home`](Self::share_home)), like a review,
///   so it neither waits for running reviews nor blocks new ones.
///
/// The home lock keeps its old file name on purpose: a cross-review that predates the split takes
/// that same file for both its reviews and its setups, so the two versions still exclude each other
/// wherever the profile home itself is at stake.
///
/// The journal/marker is written only by steps that hold the home lock, and only a session that wrote
/// it clears it, so an authorize-only setup never touches a journal another process owns.
pub struct SetupSession {
    _setup_lock: ExclusiveLock,
    home_lock: Option<ExclusiveLock>,
    home_shared: Option<crate::session::SharedLock>,
    home_lock_path: PathBuf,
    holder_path: PathBuf,
    marker_path: PathBuf,
    holder_nonce: String,
    wait: Duration,
    committed: bool,
    /// Once a provisioning run has WAL'd created state, an uncommitted drop must **leave** the journal
    /// so the next `begin` recovers it, rather than clearing it and stranding a staging/swapped dir.
    armed: bool,
    /// Whether this session wrote the marker, and so owns clearing it.
    marker_written: bool,
}

impl SetupSession {
    /// [`begin_for`](Self::begin_for) with no launch root recorded (tests).
    #[cfg(test)]
    pub fn begin(base: &Path, effective_home: &Path) -> Result<Self, BeginError> {
        Self::begin_with_wait(base, effective_home, None, SETUP_LOCK_WAIT)
    }

    /// Acquire the setup lock for `effective_home` under `base`, record this process as its holder,
    /// and **run recovery** on any journal a crashed prior run left behind.
    ///
    /// Recovery runs here, **before** the caller classifies the operation, so an interrupted swap
    /// (which can leave `home` absent) is repaired before first-provision/re-login is chosen (f-r2.4).
    /// It takes the home lock first, since recovery may rename or quarantine the home. Fails with
    /// [`BeginError::SetupInProgress`] if another live setup holds a lock, [`BeginError::ReviewsRunning`]
    /// if recovery is needed while reviews hold the home, or a plain error if a prior run left the
    /// profile in a state needing manual review (recovery retained it).
    pub fn begin_for(
        base: &Path,
        effective_home: &Path,
        launch_root: &Path,
    ) -> Result<Self, BeginError> {
        Self::begin_with_wait(base, effective_home, Some(launch_root), SETUP_LOCK_WAIT)
    }

    fn begin_with_wait(
        base: &Path,
        effective_home: &Path,
        launch_root: Option<&Path>,
        wait: Duration,
    ) -> Result<Self, BeginError> {
        // The locks and journal live in the store's secured `auth` directory, so another user cannot
        // create or tamper with them. Ensure it exists and is locked down first.
        std::fs::create_dir_all(base)?;
        let auth = base.join("auth");
        let _dir = crate::winsec::create_secured_dir(&auth)?;

        let key = home_key(effective_home);
        let holder_path = auth.join(format!("setup-{key}.holder.json"));

        // Holding the setup lock means no other *live* setup of this home (from a cross-review that
        // has the split) is running.
        let setup_lock =
            match ExclusiveLock::acquire(&auth.join(format!("setup-{key}.serial.lock")), wait) {
                Ok(lock) => lock,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Err(BeginError::SetupInProgress(read_holder(&holder_path)));
                }
                Err(e) => return Err(e.into()),
            };

        let holder_nonce = crate::digest::random_hex_token(16)
            .ok_or_else(|| io::Error::other("could not generate a setup nonce"))?;
        let mut session = Self {
            _setup_lock: setup_lock,
            home_lock: None,
            home_shared: None,
            home_lock_path: auth.join(format!("setup-{key}.lock")),
            holder_path,
            marker_path: auth.join(format!("setup-{key}.marker")),
            holder_nonce,
            wait,
            committed: false,
            armed: false,
            marker_written: false,
        };
        session.write_holder(launch_root);

        // Any journal present is from a prior run that died or exited without clearing it, or from a
        // live setup in a cross-review that predates the split — which holds the home lock, so
        // `lock_home` refuses rather than recovering over it. A **corrupt** journal is not treated as
        // absent (f2): `read_journal` errors, and we refuse rather than skip recovery and overwrite
        // real state.
        let read = |session: &Self| {
            read_journal(&session.marker_path).map_err(|e| {
                io::Error::other(format!(
                    "a previous setup of {} left a journal that could not be read ({e}); inspect \
                     the profile directory and remove {} once resolved",
                    effective_home.display(),
                    session.marker_path.display(),
                ))
            })
        };
        if read(&session)?.is_some() {
            session.acquire_home_exclusive()?;
            // Re-read under the home lock: an older setup may have advanced (or cleared) the journal
            // while we waited for it, and recovery must act on the current record, not a stale one.
            let Some(journal) = read(&session)? else {
                session.home_lock = None;
                return Ok(session);
            };
            match recover(base, &session.marker_path, &journal)? {
                Recovery::Clear => {
                    let _ = remove_if_present(&session.marker_path);
                    // Release the home again: authorize-only must not hold off reviews for its whole
                    // approval wait. Provisioning re-takes it; the setup lock stays held throughout.
                    session.home_lock = None;
                }
                Recovery::Retain => {
                    return Err(io::Error::other(format!(
                        "a previous setup of {} left it in a state needing manual review; inspect \
                         the profile directory and any '.rejected-*' sibling, then remove {} to \
                         retry",
                        effective_home.display(),
                        session.marker_path.display(),
                    ))
                    .into());
                }
            }
        }
        Ok(session)
    }

    /// Take the **shared** side of the home lock for authorize-only, which reads the home's identity
    /// and authorizes it but changes nothing. Shared coexists with running reviews, so they do not
    /// block it (#228), while it still excludes an exclusive home swap by a cross-review that predates
    /// the split, which would otherwise replace the home between the identity probe and the allowlist
    /// write. Held until the session drops.
    pub fn share_home(&mut self) -> Result<(), BeginError> {
        if self.home_lock.is_some() || self.home_shared.is_some() {
            return Ok(());
        }
        match crate::session::SharedLock::acquire(&self.home_lock_path, self.wait) {
            Ok(lock) => {
                self.home_shared = Some(lock);
                self.refuse_foreign_journal()
            }
            // Only an exclusive holder blocks a shared acquire: a setup from an older cross-review.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                Err(BeginError::SetupInProgress(None))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Take the home lock exclusively, if this session does not hold it yet: required before anything
    /// renames, creates or repairs the profile home, so it cannot happen under a live review ([f5]).
    /// Waits as long as the setup lock did, then reports who is in the way.
    pub fn lock_home(&mut self) -> Result<(), BeginError> {
        if self.home_lock.is_some() {
            return Ok(());
        }
        self.acquire_home_exclusive()?;
        self.refuse_foreign_journal()
    }

    /// Fail closed if, now that this session holds a home lock, there is a journal it did not write.
    ///
    /// `begin` recovered (or found nothing) before this, so such a journal belongs to a setup in a
    /// cross-review that predates the split, which started after `begin` and then exited mid-flight.
    /// The home may be half-swapped and the operation was classified before that. Rather than
    /// recover here and re-classify, refuse: the next run's `begin` recovers it first.
    fn refuse_foreign_journal(&self) -> Result<(), BeginError> {
        if self.marker_written {
            return Ok(());
        }
        match read_journal(&self.marker_path) {
            Ok(None) => Ok(()),
            Ok(Some(_)) | Err(_) => Err(io::Error::other(
                "a setup of this profile by another cross-review process was interrupted after this \
                 setup started, and has to be recovered first. Run setup again: it recovers the \
                 interrupted setup before doing anything else",
            )
            .into()),
        }
    }

    fn acquire_home_exclusive(&mut self) -> Result<(), BeginError> {
        match ExclusiveLock::acquire(&self.home_lock_path, self.wait) {
            Ok(lock) => {
                self.home_lock = Some(lock);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                Err(home_lock_contention(&self.home_lock_path))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Record this process as the setup's holder (best-effort; diagnostics only).
    fn write_holder(&self, launch_root: Option<&Path>) {
        let holder = SetupHolder {
            pid: std::process::id(),
            started_unix: now_unix(),
            launch_root: launch_root
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        if let Ok(json) = serde_json::to_vec(&holder) {
            let _ = std::fs::write(&self.holder_path, json);
        }
    }

    /// The per-run nonce (the ownership proof written into staging dirs).
    fn nonce(&self) -> &str {
        &self.holder_nonce
    }

    fn blank_journal(&self, home: &Path, operation: Operation) -> Journal {
        Journal {
            holder_pid: std::process::id(),
            holder_nonce: self.holder_nonce.clone(),
            expiry_unix: now_unix().saturating_add(MARKER_TTL_SECS),
            operation,
            home: home.to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    /// Write the journal (write-ahead): atomically replace the marker file and flush it plus its
    /// directory to stable storage, so the recorded intent is durable before the mutation it guards
    /// (f-b3). Called before each filesystem step of the provisioning flow, always under the home lock.
    fn write_journal(&mut self, journal: &Journal) -> io::Result<()> {
        if self.home_lock.is_none() {
            return Err(io::Error::other(
                "internal error: the setup journal is written only under the profile-home lock",
            ));
        }
        write_journal_at(&self.marker_path, journal)?;
        self.marker_written = true;
        Ok(())
    }

    /// Mark that created state now exists, so an uncommitted drop leaves the journal for recovery.
    fn arm(&mut self) {
        self.armed = true;
    }

    /// Commit the setup: the run succeeded, so its marker (if it wrote one) is removed. After this,
    /// dropping the session only releases the locks.
    pub fn commit(mut self) -> io::Result<()> {
        if self.marker_written {
            remove_if_present(&self.marker_path)?;
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for SetupSession {
    fn drop(&mut self) {
        // The holder record goes first, while the setup lock is still held (fields drop after this
        // body), so it never describes a setup that has ended.
        let _ = remove_if_present(&self.holder_path);
        if self.committed || self.armed || !self.marker_written {
            // Committed (done), armed (created state exists: the next `begin` recovers it — removing
            // our staging / rolling back an uncommitted swap — so nothing is stranded even though
            // this run failed), or a marker this session never wrote and so does not own.
            return;
        }
        // Uncommitted and nothing created: clear our in-progress marker (best-effort).
        let _ = remove_if_present(&self.marker_path);
    }
}

/// Read the setup holder record; `None` when it is absent or unreadable (it is diagnostic only).
fn read_holder(path: &Path) -> Option<SetupHolder> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Say who holds the home lock we could not take. A shared probe succeeds only when every holder is
/// shared — reviews; it fails while an exclusive holder is present — a setup, which (having got past
/// our setup lock) is one from a cross-review that predates the split. Racy by nature, and only used
/// to word the refusal.
fn home_lock_contention(path: &Path) -> BeginError {
    match crate::session::SharedLock::acquire(path, Duration::ZERO) {
        Ok(_) => BeginError::ReviewsRunning,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => BeginError::SetupInProgress(None),
        Err(e) => BeginError::Io(e),
    }
}

/// Read the journal, **distinguishing absent from corrupt** (f2): `Ok(None)` only when the marker file
/// genuinely does not exist; a present-but-unreadable/unparseable marker is an error, so `begin`
/// refuses rather than silently skipping recovery and overwriting a real crashed run's state.
fn read_journal(marker_path: &Path) -> io::Result<Option<Journal>> {
    let bytes = match std::fs::read(marker_path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the setup journal {} is corrupt: {e}",
                marker_path.display()
            ),
        )
    })
}

/// Write the write-ahead journal durably (f1/f-b3): `atomic_write` now uses a write-through replacing
/// rename and flushes the contents, so the recorded intent reaches stable storage before the mutation
/// it guards — a lost journal can no longer defeat recovery. A directory-entry flush is a best-effort
/// belt on top of the write-through rename.
fn write_journal_at(marker_path: &Path, journal: &Journal) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(journal)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write(marker_path, &json)?;
    if let Some(dir) = marker_path.parent() {
        let _ = crate::winsec::flush_dir(dir);
    }
    Ok(())
}

fn write_owned_marker(dir: &Path, nonce: &str) -> io::Result<()> {
    std::fs::write(dir.join(OWNED_MARKER), nonce.as_bytes())
}

fn owned_marker_matches(dir: &Path, nonce: &str) -> bool {
    std::fs::read(dir.join(OWNED_MARKER))
        .map(|b| b == nonce.as_bytes())
        .unwrap_or(false)
}

/// Remove a directory tree and flush its parent so the unlink is durable (f-b5). Best-effort flush.
fn remove_dir_all_durable(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        let _ = crate::winsec::flush_dir(parent);
    }
    Ok(())
}

/// Restore `.old` back onto `home`, but only after proving `.old` is the object we moved aside (its
/// recorded `(volume, file-index)` identity, opened no-follow — f-a3). Returns `false` (fail closed,
/// leaving everything untouched) on a missing/mismatched id or a reparse point.
fn restore_old(old: &Path, home: &Path, journal: &Journal) -> io::Result<bool> {
    match journal.old_file_id {
        Some(expected) => match crate::winsec::dir_identity_no_follow(old) {
            Ok(id) if id == expected => {}
            _ => return Ok(false),
        },
        None => return Ok(false),
    }
    // No-replace: if `home` somehow already exists, do not clobber it — fail closed.
    match crate::winsec::rename_no_replace(old, home) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    }
    if let Some(parent) = home.parent() {
        let _ = crate::winsec::flush_dir(parent);
    }
    Ok(true)
}

/// Delete `.old` only after proving it is the object this run moved aside — its recorded `(volume,
/// file-index)` identity, opened no-follow (f-a3/f5). `false` (fail closed, `.old` untouched) on a
/// missing/mismatched id or a reparse point, so a post-crash replacement is never deleted by path.
fn verify_and_remove_old(old: &Path, journal: &Journal) -> io::Result<bool> {
    match journal.old_file_id {
        Some(expected) => match crate::winsec::dir_identity_no_follow(old) {
            Ok(id) if id == expected => {}
            _ => return Ok(false),
        },
        None => return Ok(false),
    }
    remove_dir_all_durable(old)?;
    Ok(true)
}

/// Remove a staging dir only if it carries this run's ownership marker (f13). `false` = not provably
/// ours, left untouched.
fn remove_owned_staging(staging: &Path, journal: &Journal) -> io::Result<bool> {
    if !owned_marker_matches(staging, &journal.holder_nonce) {
        return Ok(false);
    }
    remove_dir_all_durable(staging)?;
    Ok(true)
}

/// Quarantine an uncommitted `home` this run created: WAL the rejected path, then rename it aside
/// (no-replace) so it is never deleted, only set aside for the human (f17). Only touches a
/// marker-verified home. `false` = not provably ours.
fn quarantine_home(marker_path: &Path, home: &Path, journal: &mut Journal) -> io::Result<bool> {
    if !owned_marker_matches(home, &journal.holder_nonce) {
        return Ok(false);
    }
    let rejected = sibling_with_suffix(home, &format!("rejected-{}", journal.holder_nonce));
    // Write-ahead: record the rejected path before the rename, so a mid-quarantine crash is
    // recoverable rather than stranding an untracked dir (f17).
    journal.rejected_path = Some(rejected.to_string_lossy().into_owned());
    write_journal_at(marker_path, journal)?;
    match crate::winsec::rename_no_replace(home, &rejected) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    }
    if let Some(parent) = home.parent() {
        let _ = crate::winsec::flush_dir(parent);
    }
    // Quarantine happens inside recovery of a *prior* crashed run, so the run that created this home
    // is long gone and never got to report anything. Surface the set-aside directory now (a path, not
    // a credential — safe to print) so it is not a silent orphan the human never learns to clean up.
    // The journal then clears: the on-disk state is consistent (this dir is renamed aside, never the
    // live home), so retaining it would only strand future setup (f3).
    eprintln!(
        "cross-review: a previous interrupted setup left a profile directory set aside at {}. It may \
         still contain OAuth credential files from that sign-in, so delete it once you no longer need \
         it (and revoke the tokens with the vendor if you want them invalidated).",
        rejected.display()
    );
    Ok(true)
}

/// Whether this run's exact authorization is durably present in the store (f-b4): the certification
/// that a re-login/first-provision commit actually landed before a crash.
fn commit_certified(base: &Path, journal: &Journal) -> io::Result<bool> {
    match &journal.expected_entry {
        Some(entry) => crate::allowlist::AllowlistStore::at(base).is_authorized(entry),
        None => Ok(false),
    }
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match path.parent() {
        Some(parent) => parent.join(format!("{name}.{suffix}")),
        None => PathBuf::from(format!("{name}.{suffix}")),
    }
}

/// Replay a crashed run's journal to a consistent state, driven by the **actual presence** of the
/// journalled nonce-named paths (the `phase` field is only advisory). Runs under the per-home exclusive
/// lock. See `docs/reviewer-account-profiles-3b-plan.md` "Crash-safety & recovery" for the full table.
fn recover(base: &Path, marker_path: &Path, journal: &Journal) -> io::Result<Recovery> {
    if journal.operation == Operation::AuthorizeOnly {
        return Ok(Recovery::Clear); // created nothing
    }
    let mut journal = journal.clone();
    let home = PathBuf::from(&journal.home);
    let staging = journal.staging_path.clone().map(PathBuf::from);
    let old = journal.old_path.clone().map(PathBuf::from);
    let rejected = journal.rejected_path.clone().map(PathBuf::from);

    // Presence is read with `try_exists`, and **any non-NotFound error fails closed** (f12): a
    // credential-bearing dir we cannot observe (an access or transient I/O error) must never be
    // classified as absent, which would clear the journal and strand it.
    let present = |p: &Path| -> io::Result<bool> { p.try_exists() };
    let present_opt = |p: &Option<PathBuf>| -> io::Result<bool> {
        match p {
            Some(p) => p.try_exists(),
            None => Ok(false),
        }
    };

    // Phase 0: a journal-owned rejected dir is handled first (f20). Complete any pending `.old → home`
    // restore, then keep the rejected dir (marker-tagged) and retain the journal for the human.
    if let Some(rej) = &rejected {
        if present(rej)? {
            if !owned_marker_matches(rej, &journal.holder_nonce) {
                return Ok(Recovery::Retain); // not provably ours -> fail closed
            }
            if let Some(old) = &old {
                if present(old)? && !present(&home)? && !restore_old(old, &home, &journal)? {
                    return Ok(Recovery::Retain);
                }
            }
            return Ok(Recovery::Retain);
        }
        // named but absent: already resolved; fall through.
    }

    let h = present(&home)?;
    let o = present_opt(&old)?;
    let s = present_opt(&staging)?;
    let relogin = journal.operation == Operation::Relogin;

    let outcome = match (h, o, s) {
        // Staging created, not swapped in: remove our staging, home untouched.
        (_, false, true) => {
            let staging = staging.as_ref().expect("s implies staging path");
            if !remove_owned_staging(staging, &journal)? {
                return Ok(Recovery::Retain);
            }
            if !h && relogin {
                return Ok(Recovery::Retain); // re-login home lost with nothing to restore
            }
            Recovery::Clear
        }
        // Crashed between home->.old and staging->home: restore .old, remove staging.
        (false, true, true) => {
            let old = old.as_ref().unwrap();
            let staging = staging.as_ref().unwrap();
            if !restore_old(old, &home, &journal)? {
                return Ok(Recovery::Retain);
            }
            // Fail closed if the staging is not provably ours (f4): do not clear over an object we
            // cannot prove we created.
            if !remove_owned_staging(staging, &journal)? {
                return Ok(Recovery::Retain);
            }
            Recovery::Clear
        }
        // Home moved to .old, staging gone (failed cleanup): restore .old.
        (false, true, false) => {
            let old = old.as_ref().unwrap();
            if !restore_old(old, &home, &journal)? {
                return Ok(Recovery::Retain);
            }
            Recovery::Clear
        }
        // Re-login crashed after staging->home, before/at authorize: consult the store.
        (true, true, false) => {
            let old = old.as_ref().unwrap();
            if commit_certified(base, &journal)? {
                // Committed: drop the old home — but only after proving it is the object we moved
                // aside, never a replacement (f5). If we cannot prove it, retain rather than delete.
                if !verify_and_remove_old(old, &journal)? {
                    return Ok(Recovery::Retain);
                }
                Recovery::Clear
            } else {
                // Not committed: roll back. Quarantine the uncommitted new home, restore .old. This
                // reaches a consistent, usable state (the store-authorized old home is back), so the
                // journal clears; the quarantined dir is a marker-tagged orphan for the human (f13/f17).
                if !quarantine_home(marker_path, &home, &mut journal)? {
                    return Ok(Recovery::Retain);
                }
                if !restore_old(old, &home, &journal)? {
                    return Ok(Recovery::Retain);
                }
                Recovery::Clear
            }
        }
        // Complete, or an uncommitted first-provision/re-login home, or nothing of ours.
        (true, false, false) => {
            if commit_certified(base, &journal)? {
                Recovery::Clear // committed: keep the authorized home
            } else if owned_marker_matches(&home, &journal.holder_nonce) {
                // Our uncommitted home (first-provision, or re-login after .old was already dropped):
                // quarantine it aside. No .old to restore; the home ends absent (provision incomplete).
                if !quarantine_home(marker_path, &home, &mut journal)? {
                    return Ok(Recovery::Retain);
                }
                Recovery::Clear
            } else if relogin {
                // Re-login that never reached the swap: the present home is the *original* one we were
                // re-logging (it carries its own, earlier marker, not ours) because a pre-swap step —
                // most often the vendor login itself, which fails routinely — errored and our staging
                // was already removed in-process. There is nothing of ours to recover: the original
                // home still stands and its store authorization is unchanged, so clear our stale journal
                // rather than stranding future setup behind a manual marker deletion (f2). A same-user
                // replacement of the home is outside the ACL trust boundary (see the module note) — the
                // same assumption every marker check here already relies on.
                Recovery::Clear
            } else {
                // A first-provision home we can neither prove we own nor find authorized: fail closed
                // rather than clear over an unexplained object (f4).
                Recovery::Retain
            }
        }
        // All absent.
        (false, false, false) => {
            if relogin {
                Recovery::Retain // home lost, nothing to restore
            } else {
                Recovery::Clear // first-provision never got anywhere
            }
        }
        // Our .old + our staging + a present home: an external re-creation / impossible interleave.
        (true, true, true) => Recovery::Retain,
    };
    Ok(outcome)
}

/// The vendor-login timeout: the human completes OAuth in a browser, so this is minutes — separate
/// from the approval timeout. A setup call can therefore block for up to approval + login.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(3 * 60);

/// The injected login step (the unit-test seam): given the staging home (its
/// `CODEX_HOME`/`CLAUDE_CONFIG_DIR`), the owned scratch cwd, and the cancel flag, drive the vendor
/// login and report the outcome. Production builds the adapter's `login_command` and runs it through
/// [`crate::reviewer::run_login`]; tests substitute a stub that writes credential files without OAuth.
type LoginFn<'a> =
    dyn Fn(&Path, &Path, &std::sync::atomic::AtomicBool) -> crate::reviewer::LoginOutcome + 'a;

/// Run the profile-setup tool. Classifies the operation **after** recovery (f-r2.4) and dispatches:
///
/// - **authorize-only** (home exists, no `login`): authorize this repo for an already-signed-in
///   profile — a read-only identity probe + human approval, then commit; touches no credential state.
/// - **first-provision** (home absent, `login: true`) / **re-login** (home exists, `login: true`):
///   drive the vendor login into a nonce staging dir, verify + confirm identity, rename into place, and
///   authorize — the crash-safe staged-provisioning flow ([`provision`]).
/// - home absent without `login` is refused with guidance.
///
/// Before any of that, [`configured_setup_spec`] refuses a reviewer/profile this server was not
/// configured with, so an unconfigured target never reaches the lock or creates state.
///
/// All of it runs under the per-home [`SetupSession`] lock, whose `begin` also replays any crashed
/// prior run's journal first.
pub fn run_setup(cfg: &Config, args: &Value, request: &RequestCancel) -> Result<String, Failure> {
    let reviewer = parse_reviewer(args)?;
    let selector = parse_selector(args, reviewer)?;
    let login = parse_login(args)?;

    let base = crate::profile::profile_base().ok_or_else(|| {
        errors::bad_request(
            "No profile base is configured: set CROSS_REVIEW_HOME (or ensure USERPROFILE is set) so \
             there is a fixed, protected location to record the authorization.",
        )
    })?;
    let spec = configured_setup_spec(cfg, reviewer, &selector, &base)?;
    let selector = spec.profile.clone();
    let home = crate::profile::resolve_home(&selector, reviewer, Some(&base))
        .map_err(errors::bad_request)?
        .expect("a non-ambient selector resolves to a home");

    // Serialize with any other setup of this same profile, and **recover** any crashed prior run
    // before we classify on home existence.
    let mut session = SetupSession::begin_for(&base, &home, &cfg.launch_root).map_err(|e| {
        begin_failure(
            e,
            &base,
            "Setup first has to recover an earlier interrupted setup of this profile",
        )
    })?;

    let bin = crate::reviewer::resolve_bin(spec)?;
    let adapter = crate::reviewer::for_kind(reviewer);

    let exists = home.is_dir();
    match (exists, login) {
        (true, false) => {
            session
                .share_home()
                .map_err(|e| begin_failure(e, &base, "Authorizing this profile"))?;
            authorize_only(cfg, &base, &home, reviewer, &selector, adapter.as_ref(), &bin, session, request)
        }
        (false, false) => Err(setup_failure(format!(
            "The profile home {} does not exist yet. Pass \"login\": true to provision it (this runs \
             the vendor login in your browser), or sign the profile in manually first and run setup \
             again.",
            home.display(),
        ))),
        (_, true) => {
            // Provisioning renames the profile home into place, so take the home lock now — before
            // the approval page and the vendor login — and refuse at once while reviews hold it,
            // rather than after the human has signed in.
            session
                .lock_home()
                .map_err(|e| begin_failure(e, &base, "Signing this profile in"))?;
            let op = if exists {
                Operation::Relogin
            } else {
                Operation::FirstProvision
            };
            let login_fn = |h: &Path, scratch: &Path, cancel: &std::sync::atomic::AtomicBool| {
                match adapter.login_command(&bin, h) {
                    // Pick the executor by the reviewer's login shape: a browser-callback login runs
                    // with stdin closed and output discarded; a code-paste login needs the interactive
                    // code-entry page.
                    Ok(cmd) => match adapter.login_mode() {
                        crate::reviewer::LoginMode::BrowserCallback => {
                            crate::reviewer::run_login(cmd, scratch, LOGIN_TIMEOUT, cancel)
                        }
                        crate::reviewer::LoginMode::CodePaste => {
                            crate::reviewer::run_login_code_paste(cmd, scratch, LOGIN_TIMEOUT, cancel)
                        }
                    },
                    Err(_) => crate::reviewer::LoginOutcome {
                        success: false,
                        timed_out: false,
                        cancelled: false,
                        exit: None,
                        uncontained: false,
                    },
                }
            };
            provision(
                cfg,
                &base,
                &home,
                reviewer,
                &selector,
                adapter.as_ref(),
                &bin,
                op,
                session,
                request,
                &login_fn,
            )
        }
    }
}

/// Authorize-only (home exists, already signed in): probe → human approval → re-confirm → commit. No
/// credential home or login is touched. [f18]/[f21].
#[allow(clippy::too_many_arguments)]
fn authorize_only(
    cfg: &Config,
    base: &Path,
    home: &Path,
    reviewer: ReviewerKind,
    selector: &ProfileSelector,
    adapter: &dyn crate::reviewer::Reviewer,
    bin: &Path,
    session: SetupSession,
    request: &RequestCancel,
) -> Result<String, Failure> {
    // Probe read-only under the controlled environment before involving the human.
    let identity = adapter.resolve_home_identity(bin, cfg, home, request.cancel_flag())?;
    if identity.method != AuthMethod::Subscription {
        return Err(setup_failure(
            "The profile home is not signed in with a subscription account (it looks like an API key \
             or an unrecognised method). Only a subscription sign-in can back a reviewer profile.",
        ));
    }

    let details = ApprovalDetails {
        title: "Authorize a reviewer profile for this repository".to_string(),
        rows: vec![
            row(
                "Operation",
                "Authorize this repository to use an existing profile",
            ),
            row("Reviewer", reviewer.as_str()),
            row("Profile", &selector.label()),
            row("Profile home", &home.to_string_lossy()),
            row("Launch root", &cfg.launch_root.to_string_lossy()),
            row("Account", &identity.account),
        ],
        caution: Some(
            "Approving lets any review launched from this repository run under this profile's \
             account. Only approve if you started this setup."
                .to_string(),
        ),
    };
    await_approval(&details, request)?;

    // Re-confirm the account did not change while the human was deciding.
    let confirmed = adapter.resolve_home_identity(bin, cfg, home, request.cancel_flag())?;
    if confirmed != identity {
        return Err(setup_failure(
            "The profile home's account or sign-in method changed during approval, so nothing was \
             authorized. Run setup again.",
        ));
    }
    if request.is_cancelled() {
        return Err(errors::cancelled());
    }

    let entry = crate::allowlist::AllowEntry {
        launch_root: cfg.launch_root.to_string_lossy().into_owned(),
        effective_home: home.to_string_lossy().into_owned(),
        reviewer_family: reviewer.as_str().to_string(),
        account_fingerprint: confirmed.account.clone(),
    };
    let newly = commit_authorization(base, entry, request)?;
    session.commit().map_err(|e| {
        setup_failure(format!(
            "Authorized, but the setup marker could not be cleared: {e}"
        ))
    })?;

    Ok(format!(
        "{} to use the {} profile {} (account {}) for reviews launched from {}.",
        if newly {
            "Authorized this repository"
        } else {
            "This repository was already authorized"
        },
        reviewer.as_str(),
        selector.label(),
        confirmed.account,
        cfg.launch_root.display(),
    ))
}

/// A directory removed when this guard drops (best-effort). Used for the login scratch cwd.
struct DirGuard {
    path: PathBuf,
    armed: bool,
}
impl DirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    /// Stop removing the dir on drop. Used when a login could not be proven contained: a surviving
    /// member may still hold the scratch cwd, and racing it with `remove_dir_all` can leave partial,
    /// untracked state (f4). The scratch dir holds no credentials — those go to the staging home, not
    /// the cwd — so leaking an ACL-locked scratch dir under `auth/` on the rare uncontained path is
    /// harmless, and far better than deleting a directory a dying process is still writing.
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for DirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The staging dir this run exclusively created, removed on an uncommitted drop (pre-swap rollback).
/// The held [`SecuredProfileDir`] handle omits delete-sharing, so it is dropped **before** the removal.
struct OwnedStaging {
    secured: Option<crate::profile::SecuredProfileDir>,
    path: PathBuf,
    committed: bool,
}
impl OwnedStaging {
    fn new(secured: crate::profile::SecuredProfileDir) -> Self {
        let path = secured.path.clone();
        Self {
            secured: Some(secured),
            path,
            committed: false,
        }
    }
    fn secured(&self) -> &crate::profile::SecuredProfileDir {
        self.secured.as_ref().expect("staging handle present")
    }
    /// Release the held handle (so the dir can be renamed) and return its path; disarms rollback.
    fn take_path(&mut self) -> PathBuf {
        self.committed = true;
        self.secured = None;
        self.path.clone()
    }
    /// Leave the staging dir on disk (drop the handle but do **not** remove it): used when a login
    /// could not be proven contained, so a possibly-still-writing member is never raced by a delete.
    /// The armed journal owns cleanup via recovery on the next `begin`.
    fn leak(&mut self) {
        self.committed = true;
        self.secured = None;
    }
}
impl Drop for OwnedStaging {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.secured = None; // drop the no-delete-share handle before removal
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Start the loopback approval page, open a browser, and block for the human's decision (honouring a
/// cancelled tool call). Shared by authorize-only and provisioning.
fn await_approval(details: &ApprovalDetails, request: &RequestCancel) -> Result<(), Failure> {
    let server = ApprovalServer::start(details, APPROVAL_TIMEOUT)
        .map_err(|e| setup_failure(format!("Could not start the local approval page: {e}")))?;
    let _ = crate::approval::open_in_browser(server.url());
    eprintln!(
        "cross-review: open this URL in a browser and click Approve to continue setup:\n  {}",
        server.url()
    );
    let outcome = loop {
        if let Some(outcome) = server.poll() {
            break outcome;
        }
        if request.is_cancelled() {
            server.cancel();
            break ApprovalOutcome::Cancelled;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    match outcome {
        ApprovalOutcome::Approved => Ok(()),
        ApprovalOutcome::Cancelled => Err(errors::cancelled()),
        ApprovalOutcome::TimedOut => Err(setup_failure(
            "The approval page timed out with no response, so nothing was changed. Run setup again \
             and click Approve.",
        )),
    }
}

/// Commit the allowlist entry (durably; the store flush is inside `authorize`), mapping a cancelled
/// write to `CANCELLED`. Returns whether a new entry was written.
fn commit_authorization(
    base: &Path,
    entry: crate::allowlist::AllowEntry,
    request: &RequestCancel,
) -> Result<bool, Failure> {
    crate::allowlist::AllowlistStore::at(base)
        .authorize(entry, Some(request.cancel_flag()))
        .map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                errors::cancelled()
            } else {
                setup_failure(format!("Could not record the authorization: {e}"))
            }
        })
}

/// Poll for **every** declared credential file to arrive as a direct child, then re-secure each
/// handle-relative ([f20], apply-then-verify).
///
/// All declared files are required (f6): a Claude profile missing `.credentials.json` would authorize
/// a home that cannot actually run a review, so a missing file fails the whole provision rather than
/// being accepted. `credential_files` therefore lists only files the vendor writes as direct children
/// of the config home.
fn secure_credentials(
    staging: &crate::profile::SecuredProfileDir,
    adapter: &dyn crate::reviewer::Reviewer,
    request: &RequestCancel,
) -> Result<(), Failure> {
    for file in adapter.credential_files() {
        let target = staging.path.join(file);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !target.exists() {
            if request.is_cancelled() {
                return Err(errors::cancelled());
            }
            if Instant::now() >= deadline {
                return Err(setup_failure(format!(
                    "The vendor login did not write the expected credential file '{file}'. Nothing \
                     was changed."
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        staging
            .secure_and_verify_credential(std::ffi::OsStr::new(file))
            .map_err(|e| {
                setup_failure(format!(
                    "Could not secure the credential file '{file}': {e}"
                ))
            })?;
    }
    Ok(())
}

/// Provisioning (first-provision / re-login): human approval, then the crash-safe staged flow.
#[allow(clippy::too_many_arguments)]
fn provision(
    cfg: &Config,
    base: &Path,
    home: &Path,
    reviewer: ReviewerKind,
    selector: &ProfileSelector,
    adapter: &dyn crate::reviewer::Reviewer,
    bin: &Path,
    op: Operation,
    session: SetupSession,
    request: &RequestCancel,
    login_fn: &LoginFn,
) -> Result<String, Failure> {
    let details = provision_approval_details(cfg, home, reviewer, selector, adapter, op);
    await_approval(&details, request)?;

    provision_after_approval(
        cfg, base, home, reviewer, selector, adapter, bin, op, session, request, login_fn,
    )
}

/// The approval page's rows for a provisioning run.
///
/// For a re-login this shows the account currently stored in the home, read straight from the local
/// account file via [`crate::reviewer::Reviewer::fingerprint_at`] — no CLI call, no auth. It is
/// labelled as unauthenticated on purpose: a signed-out or expired home is precisely the one a
/// re-login exists to repair, so requiring the *old* credentials to work before the human may
/// approve replacing them made the broken case unrepairable. `Unavailable` when the file is missing
/// or unreadable. Nothing downstream consumes this value; the replacement account is the one
/// verified after login, in [`provision_after_approval`].
fn provision_approval_details(
    cfg: &Config,
    home: &Path,
    reviewer: ReviewerKind,
    selector: &ProfileSelector,
    adapter: &dyn crate::reviewer::Reviewer,
    op: Operation,
) -> ApprovalDetails {
    // The old account is display-only; expired credentials must not prevent re-login.
    let existing = if op == Operation::Relogin {
        adapter.fingerprint_at(home)
    } else {
        None
    };

    let (op_label, caution) = match op {
        Operation::FirstProvision => (
            "Provision a new profile home and sign it in",
            "Approving runs the vendor login in your browser and, once you sign in, authorizes this \
             repository to use the new profile. Only approve if you started this setup.",
        ),
        Operation::Relogin => (
            "Re-sign-in this profile (replaces the current login)",
            "Approving runs the vendor login in your browser and REPLACES this profile's current \
             sign-in, then authorizes this repository for the new account. The previous home is set \
             aside until the new one is confirmed. Only approve if you started this setup.",
        ),
        Operation::AuthorizeOnly => unreachable!("authorize-only does not reach provision"),
    };
    let mut rows = vec![
        row("Operation", op_label),
        row("Reviewer", reviewer.as_str()),
        row("Profile", &selector.label()),
        row("Profile home", &home.to_string_lossy()),
        row("Launch root", &cfg.launch_root.to_string_lossy()),
    ];
    if op == Operation::Relogin {
        rows.push(row(
            "Stored account (not authenticated; to be replaced)",
            existing.as_deref().unwrap_or("Unavailable"),
        ));
    }
    ApprovalDetails {
        title: "Set up a reviewer profile for this repository".to_string(),
        rows,
        caution: Some(caution.to_string()),
    }
}

/// The staged-provisioning core, factored from the human approval so unit tests drive it with a stub
/// login. Ordering (durability + object-identity binding): create nonce staging (exclusive, marked) →
/// login into it → [f20] re-verify + confirm identity while holding the staging handle → **arm** →
/// (re-login) capture home id + move home aside → release staging handle → **no-replace** rename
/// staging→home → re-open+hold home → re-confirm identity == the verified one → durable authorize →
/// drop `.old` → commit. Any failure after arming leaves the journal for recovery.
#[allow(clippy::too_many_arguments)]
fn provision_after_approval(
    cfg: &Config,
    base: &Path,
    home: &Path,
    reviewer: ReviewerKind,
    selector: &ProfileSelector,
    adapter: &dyn crate::reviewer::Reviewer,
    bin: &Path,
    op: Operation,
    mut session: SetupSession,
    request: &RequestCancel,
    login_fn: &LoginFn,
) -> Result<String, Failure> {
    // Normally already held (`run_setup` takes it before approval); idempotent.
    session
        .lock_home()
        .map_err(|e| begin_failure(e, base, "Signing this profile in"))?;
    let nonce = session.nonce().to_string();

    // Serialize vendor logins so two never collide on the fixed callback port. Per-user (see the
    // module note on the cross-user residual).
    let _login_lock =
        ExclusiveLock::acquire(&base.join("auth").join("login.lock"), SETUP_LOCK_WAIT).map_err(
            |e| {
                if e.kind() == io::ErrorKind::WouldBlock {
                    setup_failure(
                    "Another vendor login is already in progress on this machine. Wait for it to \
                     finish, then try again.",
                )
                } else {
                    setup_failure(format!("Could not take the login lock: {e}"))
                }
            },
        )?;

    // An owned, empty scratch cwd for the login + confirmation probe — never a repo-settable dir
    // (f-r2.6). Removed when the guard drops.
    let scratch = base.join("auth").join(format!("scratch-{nonce}"));
    crate::winsec::create_secured_dir(&scratch)
        .map_err(|e| setup_failure(format!("Could not create the login scratch directory: {e}")))?;
    let mut scratch_guard = DirGuard::new(scratch.clone());

    // WAL **before** creating the staging dir (f13): the staging path is deterministic
    // (`{home}.staging-{nonce}`), so record it — and **arm** (f3) — first. A crash between this record
    // and the create leaves a journal that names the (possibly-created) staging path, so recovery can
    // find and remove it; a crash after leaves the same. Once armed, an uncommitted drop keeps the
    // journal so recovery owns cleanup even if the in-process `OwnedStaging` removal fails.
    let planned_staging = sibling_with_suffix(home, &format!("staging-{nonce}"));
    let mut journal = session.blank_journal(home, op);
    journal.staging_path = Some(planned_staging.to_string_lossy().into_owned());
    session
        .write_journal(&journal)
        .map_err(|e| setup_failure(format!("Could not write the setup journal: {e}")))?;
    session.arm();

    // Exclusively create the nonce staging dir (the ownership proof) and mark it ours.
    let staging = crate::profile::secure_staging_dir(selector, reviewer, Some(base), &nonce)
        .map_err(|e| setup_failure(format!("Could not create the staging directory: {e}")))?;
    debug_assert_eq!(
        staging.path, planned_staging,
        "the created staging path must match the journalled one"
    );
    write_owned_marker(&staging.path, &nonce)
        .map_err(|e| setup_failure(format!("Could not mark the staging directory: {e}")))?;

    let mut owned = OwnedStaging::new(staging);
    let staging_home = owned.secured().path.clone();

    // Drive the vendor login into the staging home.
    let outcome = login_fn(&staging_home, &scratch, request.cancel_flag());
    if !outcome.success {
        // If the login could not be proven contained, a member may still be writing the staging dir —
        // and the scratch cwd — so do NOT delete either now; leave staging for recovery (the armed
        // journal owns it) and leak the scratch dir rather than racing a dying writer (f1, impl round 3;
        // f4).
        if outcome.uncontained {
            owned.leak();
            scratch_guard.disarm();
        }
        if outcome.cancelled {
            return Err(errors::cancelled());
        }
        if outcome.timed_out {
            return Err(setup_failure(
                "The vendor login did not complete in time, so nothing was changed. Run setup again.",
            ));
        }
        return Err(setup_failure(
            "The vendor login did not complete (no credentials were written), so nothing was \
             changed. Run setup again.",
        ));
    }

    // [f20] re-verify + secure the written credential file(s), then confirm the account handle-relative.
    secure_credentials(owned.secured(), adapter, request)?;
    let identity = adapter.confirm_setup_identity(
        bin,
        cfg,
        owned.secured(),
        &scratch,
        request.cancel_flag(),
    )?;
    if identity.method != AuthMethod::Subscription {
        return Err(setup_failure(
            "The account that just signed in is not a subscription account (it looks like an API key \
             or an unrecognised method). Nothing was changed.",
        ));
    }

    // Flush the just-verified credential contents to stable storage before the swap (f-b2/f1). A
    // credential file we cannot flush is a durability failure — fail closed rather than swap in a home
    // whose credentials might be lost to a power loss. (Every declared file is present here, since
    // `secure_credentials` requires them.)
    for file in adapter.credential_files() {
        let cred = staging_home.join(file);
        if cred.exists() {
            crate::winsec::flush_file(&cred).map_err(|e| {
                setup_failure(format!("Could not flush the credential file '{file}': {e}"))
            })?;
        }
    }
    let _ = crate::winsec::flush_dir(&staging_home);

    let entry = crate::allowlist::AllowEntry {
        launch_root: cfg.launch_root.to_string_lossy().into_owned(),
        effective_home: home.to_string_lossy().into_owned(),
        reviewer_family: reviewer.as_str().to_string(),
        account_fingerprint: identity.account.clone(),
    };

    // The final home is mutated from here; the session was already armed at staging creation (f3), so
    // any failure below leaves the journal for recovery.
    journal.expected_entry = Some(entry.clone());

    // Re-login: capture the existing home's object identity (f-a3), then move it aside.
    if op == Operation::Relogin {
        let old_path = sibling_with_suffix(home, &format!("old-{nonce}"));
        let old_id = crate::winsec::dir_identity_no_follow(home).map_err(|e| {
            setup_failure(format!("Could not read the existing home's identity: {e}"))
        })?;
        journal.old_path = Some(old_path.to_string_lossy().into_owned());
        journal.old_file_id = Some(old_id);
        session
            .write_journal(&journal)
            .map_err(|e| setup_failure(format!("Could not write the setup journal: {e}")))?;
        crate::winsec::rename_no_replace(home, &old_path)
            .map_err(|e| setup_failure(format!("Could not move the existing home aside: {e}")))?;
        if let Some(p) = home.parent() {
            let _ = crate::winsec::flush_dir(p);
        }
    }

    // Release the staging handle, then rename it into place (no-replace, f-c1).
    let staging_path = owned.take_path();
    crate::winsec::rename_no_replace(&staging_path, home).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            setup_failure(format!(
                "The profile home {} appeared while setup was running; refusing to overwrite it.",
                home.display()
            ))
        } else {
            setup_failure(format!("Could not move the new home into place: {e}"))
        }
    })?;
    if let Some(p) = home.parent() {
        let _ = crate::winsec::flush_dir(p);
    }

    // Re-open and hold the final home; re-confirm the account is exactly the one we verified (f3).
    let final_home = crate::profile::SecuredProfileDir::open_existing(home)
        .map_err(|e| setup_failure(format!("Could not re-open the provisioned home: {e}")))?;
    let reconfirmed =
        adapter.confirm_setup_identity(bin, cfg, &final_home, &scratch, request.cancel_flag())?;
    if reconfirmed != identity {
        return Err(setup_failure(
            "The provisioned account changed during setup, so nothing was authorized. Run setup again.",
        ));
    }
    if request.is_cancelled() {
        return Err(errors::cancelled());
    }

    // Commit the authorization durably (the store flush is inside `authorize`), then record a durable
    // `committed` phase before the irreversible `.old` delete, so a crash in between is unambiguous to
    // recovery (f5).
    journal.phase = "authorizing".to_string();
    session
        .write_journal(&journal)
        .map_err(|e| setup_failure(format!("Could not write the setup journal: {e}")))?;
    commit_authorization(base, entry, request)?;
    journal.phase = "committed".to_string();
    let _ = session.write_journal(&journal);

    drop(final_home); // release the held handle so the .old cleanup / marker removal can proceed

    // Delete `.old` only after proving it is the object we moved aside (f5); if it cannot be proven or
    // removed, **leave the journal** (do not commit-clear) so recovery — now certified by the durable
    // `committed` phase and the store entry — finishes the cleanup on the next `begin`. The
    // authorization is already durable, so the profile is usable regardless.
    let old_cleaned = match (op, &journal.old_path) {
        (Operation::Relogin, Some(old)) => {
            verify_and_remove_old(Path::new(old), &journal).unwrap_or(false)
        }
        _ => true,
    };
    let _ = std::fs::remove_file(home.join(OWNED_MARKER));
    if old_cleaned {
        session.commit().map_err(|e| {
            setup_failure(format!(
                "Provisioned, but the setup marker could not be cleared: {e}"
            ))
        })?;
    } else {
        eprintln!(
            "cross-review: provisioned and authorized, but the previous home could not be cleaned up \
             yet; it will be removed automatically on the next setup of this profile."
        );
        // Leave the (armed) journal: recovery removes the verified `.old` next time.
    }

    Ok(format!(
        "Provisioned and authorized the {} profile {} (account {}) for reviews launched from {}.",
        reviewer.as_str(),
        selector.label(),
        identity.account,
        cfg.launch_root.display(),
    ))
}

/// Resolve the request against the **running server's reviewer chain**, before any state exists.
///
/// Setup writes credential state and authorizes an account, so it may only target a profile this
/// server was actually configured with: the matching chain entry is the one whose CLI binary,
/// reviewer family and home a review would later use, and synthesizing a spec for an arbitrary
/// target authorized a home nothing here could ever route to. Returns the first non-ambient entry
/// for `reviewer` whose effective home is the requested one; the caller then adopts that entry's
/// selector and `bin`.
///
/// Matching is by effective home rather than by label, so an explicit home and the configured named
/// profile it resolves to are the same target in either direction. Alternate spellings of one home
/// go through [`crate::pathcmp::identity_path_matches`], which confirms on disk — so a differently
/// spelled home that does not exist yet fails closed and the caller is told the configured label to
/// use instead.
///
/// Called first in [`run_setup`] — before the setup lock, journal recovery, CLI resolution or any
/// directory creation — so a rejected target leaves nothing behind and opens no browser.
fn configured_setup_spec<'a>(
    cfg: &'a Config,
    reviewer: ReviewerKind,
    selector: &ProfileSelector,
    base: &Path,
) -> Result<&'a ReviewerSpec, Failure> {
    let requested_home = crate::profile::resolve_home(selector, reviewer, Some(base))
        .map_err(errors::bad_request)?
        .ok_or_else(|| errors::bad_request("Setup requires a configured non-ambient profile."))?;
    let mut choices = Vec::new();
    for spec in &cfg.reviewers {
        if spec.reviewer != reviewer || spec.profile.is_ambient() {
            continue;
        }
        choices.push(spec.profile.label());
        let configured_home = crate::profile::resolve_home(&spec.profile, reviewer, Some(base))
            .map_err(errors::bad_request)?
            .expect("a non-ambient selector resolves to a home");
        if crate::pathcmp::identity_path_matches(
            &requested_home,
            &configured_home.to_string_lossy(),
        ) {
            return Ok(spec);
        }
    }
    let configured = if choices.is_empty() {
        "none; configure a profile for this reviewer and restart the server".to_string()
    } else {
        choices.join(", ")
    };
    Err(errors::bad_request(format!(
        "Setup target {} is not configured for {} in this server's reviewer chain. \
         Configured profiles: {configured}.",
        selector.label(),
        reviewer.as_str(),
    )))
}

fn parse_login(args: &Value) -> Result<bool, Failure> {
    match args.get("login") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(errors::bad_request(
            "The \"login\" argument must be a boolean.",
        )),
    }
}

fn row(label: &str, value: &str) -> ApprovalRow {
    ApprovalRow {
        label: label.to_string(),
        value: value.to_string(),
    }
}

/// A setup failure carries the stop-and-tell-the-user contract, like the review failures.
fn setup_failure(message: impl Into<String>) -> Failure {
    let message = message.into();
    Failure::new("PROFILE_SETUP_FAILED", message.clone(), message)
}

/// Map a refused setup start to what the caller is told (#228). `step` names what needed the profile
/// home exclusively, for the reviews-running case.
fn begin_failure(e: BeginError, base: &Path, step: &str) -> Failure {
    match e {
        BeginError::SetupInProgress(Some(holder)) => {
            let age = now_unix().saturating_sub(holder.started_unix);
            let root = if holder.launch_root.is_empty() {
                String::new()
            } else {
                format!(", launched from {}", holder.launch_root)
            };
            setup_failure(format!(
                "Another setup for this profile is already in progress (cross-review process {}{root}, \
                 started {} ago). Finish or cancel it, then try again; its approval or sign-in page \
                 may be open in a browser.",
                holder.pid,
                human_duration(age),
            ))
        }
        BeginError::SetupInProgress(None) => setup_failure(
            "Another setup for this profile is already in progress in another cross-review process. \
             Finish or cancel it, then try again.",
        ),
        BeginError::ReviewsRunning => setup_failure(format!(
            "A review is running under this profile in another cross-review process. {step} replaces \
             or repairs the profile home, so it waits until no review is using it. Try again once the \
             running reviews finish."
        )),
        BeginError::Io(e) => {
            let mut message = format!("Could not start setup: {e}");
            if let Some(note) = crate::profile::redirected_store_note(base) {
                message.push_str("\n\n");
                message.push_str(&note);
            }
            setup_failure(message)
        }
    }
}

fn human_duration(secs: u64) -> String {
    match secs {
        0..=89 => format!("{secs} seconds"),
        90..=5399 => format!("{} minutes", (secs + 30) / 60),
        _ => format!("{} hours", (secs + 1800) / 3600),
    }
}

/// A string-typed optional argument, distinguishing **absent** (`Ok(None)`) from **present but
/// wrong-typed** (`Err`). A wrong-typed field must be a hard error, not silently treated as absent —
/// otherwise e.g. a numeric `profile` beside a valid `home` would be accepted as a home-only request,
/// contrary to the schema ([f6]).
fn string_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Failure> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(errors::bad_request(format!(
            "The \"{key}\" argument must be a string."
        ))),
    }
}

fn parse_reviewer(args: &Value) -> Result<ReviewerKind, Failure> {
    match string_arg(args, "reviewer")? {
        Some("codex") => Ok(ReviewerKind::Codex),
        Some("claude") => Ok(ReviewerKind::Claude),
        _ => Err(errors::bad_request(
            "Setup requires \"reviewer\" to be \"codex\" or \"claude\".",
        )),
    }
}

fn parse_selector(args: &Value, _reviewer: ReviewerKind) -> Result<ProfileSelector, Failure> {
    let name = string_arg(args, "profile")?;
    let home = string_arg(args, "home")?;
    match (name, home) {
        (Some(_), Some(_)) => Err(errors::bad_request(
            "Pass either \"profile\" (a named profile) or \"home\" (an explicit config-home path), not \
             both.",
        )),
        (Some(name), None) => {
            crate::profile::validate_profile_name(name).map_err(errors::bad_request)?;
            Ok(ProfileSelector::Named(name.to_string()))
        }
        (None, Some(home)) => {
            let path = PathBuf::from(home);
            if !path.is_absolute() {
                return Err(errors::bad_request("\"home\" must be an absolute path."));
            }
            Ok(ProfileSelector::ExplicitHome(path))
        }
        (None, None) => Err(errors::bad_request(
            "Setup requires \"profile\" (a named profile) or \"home\" (an explicit config-home path).",
        )),
    }
}

/// A stable key for a home path, so the lock/marker/journal file names are the same for the *same
/// physical directory* regardless of spelling **and regardless of whether the leaf exists yet**.
///
/// Canonicalizing the full path only works once it exists; during the `home → .old` swap window, and
/// on a fresh first-provision where even `profiles/{reviewer}` is not created yet, it does not. So the
/// key is built from the **longest existing ancestor** (canonicalized, resolving `.`/`..`, symlinks,
/// and 8.3/short-name and case aliases) plus the remaining components **lower-cased** — Windows
/// directories are case-insensitive, so `…\Work` and `…\work` are one directory and must map to one
/// key (f-a1/f-c2). Two equivalent spellings therefore collapse to one lock/journal, so they cannot run
/// concurrent setups of one home or bypass each other's recovery ([f5]). Collision-resistant
/// (SHA-256), truncated for a tidy file name.
fn home_key(effective_home: &Path) -> String {
    // Walk up to the longest existing ancestor, collecting the non-existent tail (leaf-first).
    let mut existing: &Path = effective_home;
    let mut remainder: Vec<String> = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                remainder.push(name.to_string_lossy().to_lowercase());
                existing = parent;
            }
            // No parent (a root/prefix) or no file name: stop here and use what we have.
            _ => break,
        }
    }
    let base = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    let mut normalized = base.to_string_lossy().to_lowercase().replace('/', "\\");
    while normalized.ends_with('\\') {
        normalized.pop();
    }
    for comp in remainder.iter().rev() {
        normalized.push('\\');
        normalized.push_str(comp);
    }
    match crate::digest::Fingerprint::of(normalized.as_bytes()) {
        Some(fp) => fp.sha256[..24].to_string(),
        // The digest is only unavailable if the OS CNG call fails, which is essentially never; fall
        // back to a length-tagged sanitised form so two different homes still differ.
        None => format!(
            "x{}-{}",
            normalized.len(),
            normalized
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect::<String>()
        ),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    // Make the contents durable, then publish with a write-through replacing rename so the atomic
    // replace itself survives a power loss (f1) — not the fail-open `std::fs::rename` of before.
    crate::winsec::flush_file(&tmp)?;
    match crate::winsec::rename_replace_write_through(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn temp_dir() -> TempDir {
        crate::testutil::temp_dir("cross-review-setup-tests")
    }

    fn claude_profile_config() -> Config {
        Config::from_args(&[
            "--reviewer".into(),
            "claude".into(),
            "--level".into(),
            "standard:claude-opus-5-5:medium".into(),
            "--claude-profile".into(),
            "work".into(),
        ])
        .expect("config")
    }

    #[test]
    fn setup_rejects_an_unconfigured_profile_before_creating_state() {
        let _guard = crate::profile::isolate_profile_base();
        let base = crate::profile::profile_base().unwrap();
        let cfg = claude_profile_config();
        for login in [false, true] {
            let failure = run_setup(
                &cfg,
                &serde_json::json!({"reviewer": "claude", "profile": "default", "login": login}),
                &RequestCancel::new(),
            )
            .unwrap_err();
            assert_eq!(failure.code, "BAD_REQUEST");
            assert!(failure.summary.contains("profile:default"));
            assert!(failure.summary.contains("profile:work"));
            assert!(
                !base.exists(),
                "a rejected target must not create setup state"
            );
        }
    }

    #[test]
    fn setup_selects_a_configured_fallback_and_preserves_its_binary() {
        let base = temp_dir();
        let mut cfg = codex_config();
        let mut fallback = claude_profile_config().reviewers.remove(0);
        fallback.bin = Some(base.join("custom-claude.exe"));
        cfg.reviewers.push(fallback.clone());
        let selected = configured_setup_spec(
            &cfg,
            ReviewerKind::Claude,
            &ProfileSelector::Named("work".into()),
            &base,
        )
        .unwrap();
        assert_eq!(selected, &fallback);
    }

    #[test]
    fn setup_matches_explicit_homes_but_rejects_other_homes_and_families() {
        let base = temp_dir();
        let mut cfg = claude_profile_config();
        let named = ProfileSelector::Named("work".into());
        let home = crate::profile::resolve_home(&named, ReviewerKind::Claude, Some(&base))
            .unwrap()
            .unwrap();
        let explicit = ProfileSelector::ExplicitHome(home.clone());
        assert!(configured_setup_spec(&cfg, ReviewerKind::Claude, &explicit, &base).is_ok());
        cfg.reviewers[0].profile = explicit.clone();
        assert!(configured_setup_spec(&cfg, ReviewerKind::Claude, &named, &base).is_ok());
        assert!(configured_setup_spec(&cfg, ReviewerKind::Codex, &explicit, &base).is_err());
        let other = ProfileSelector::ExplicitHome(base.join("other"));
        assert!(configured_setup_spec(&cfg, ReviewerKind::Claude, &other, &base).is_err());

        std::fs::create_dir_all(&home).unwrap();
        let alternate = ProfileSelector::ExplicitHome(PathBuf::from(
            home.to_string_lossy().to_uppercase().replace('\\', "/"),
        ));
        assert!(configured_setup_spec(&cfg, ReviewerKind::Claude, &alternate, &base).is_ok());
    }

    #[test]
    fn setup_rejects_profiles_for_an_ambient_only_reviewer() {
        let base = temp_dir();
        let failure = configured_setup_spec(
            &codex_config(),
            ReviewerKind::Codex,
            &ProfileSelector::Named("default".into()),
            &base,
        )
        .unwrap_err();
        assert_eq!(failure.code, "BAD_REQUEST");
        assert!(failure.summary.contains("configure a profile"));
    }

    #[test]
    fn relogin_approval_does_not_require_working_old_credentials() {
        let home = temp_dir();
        let cfg = claude_profile_config();
        let adapter = crate::reviewer::for_kind(ReviewerKind::Claude);
        let selector = ProfileSelector::Named("work".into());
        for (account_file, expected) in [
            (None, "Unavailable"),
            (Some("invalid json"), "Unavailable"),
            (
                Some(
                    r#"{"oauthAccount":{"accountUuid":"old-account","organizationUuid":"old-org"}}"#,
                ),
                "old-org/old-account",
            ),
        ] {
            if let Some(contents) = account_file {
                std::fs::write(home.join(".claude.json"), contents).unwrap();
            }
            let details = provision_approval_details(
                &cfg,
                &home,
                ReviewerKind::Claude,
                &selector,
                adapter.as_ref(),
                Operation::Relogin,
            );
            let account = details
                .rows
                .iter()
                .find(|row| row.label == "Stored account (not authenticated; to be replaced)")
                .expect("old account is shown without claiming authentication");
            assert_eq!(account.value, expected);
            assert!(!home.join(".credentials.json").exists());
        }
    }

    #[test]
    fn home_key_is_stable_across_case_and_a_missing_leaf() {
        let base = temp_dir();
        // The reviewer/profiles ancestor exists; the leaf does not (a fresh first-provision).
        let ancestor = base.join("profiles").join("codex");
        std::fs::create_dir_all(&ancestor).expect("mkdir ancestor");
        // Two case spellings of the same not-yet-created leaf map to one key (f-c2)...
        let upper = ancestor.join("Work");
        let lower = ancestor.join("work");
        assert_eq!(
            home_key(&upper),
            home_key(&lower),
            "case-only spellings of one home must share a key"
        );
        // ...and even with NO existing parent at all, a stable key is produced (f-a1) and distinct
        // homes still differ.
        let missing_a = base.join("nope").join("a");
        let missing_b = base.join("nope").join("b");
        assert_ne!(home_key(&missing_a), home_key(&missing_b));
        // A different profile name is a different key.
        assert_ne!(home_key(&lower), home_key(&ancestor.join("personal")));
    }

    // --- recovery state machine -------------------------------------------------------------------

    /// Build a provisioning journal with the given nonce and paths, capturing `old`'s object identity
    /// when present (as the real flow does before moving a home aside).
    fn journal(
        op: Operation,
        home: &Path,
        staging: Option<&Path>,
        old: Option<&Path>,
        nonce: &str,
    ) -> Journal {
        Journal {
            holder_pid: 1,
            holder_nonce: nonce.to_string(),
            expiry_unix: 0,
            operation: op,
            home: home.to_string_lossy().into_owned(),
            staging_path: staging.map(|p| p.to_string_lossy().into_owned()),
            old_path: old.map(|p| p.to_string_lossy().into_owned()),
            rejected_path: None,
            old_file_id: old.and_then(|p| crate::winsec::dir_identity_no_follow(p).ok()),
            expected_entry: None,
            phase: String::new(),
        }
    }

    fn owned_dir(path: &Path, nonce: &str) {
        std::fs::create_dir_all(path).unwrap();
        write_owned_marker(path, nonce).unwrap();
    }

    #[test]
    fn recovery_authorize_only_clears() {
        let base = temp_dir();
        let mp = base.join("m.marker");
        let j = journal(
            Operation::AuthorizeOnly,
            &base.join("home"),
            None,
            None,
            "n1",
        );
        assert_eq!(recover(&base, &mp, &j).unwrap(), Recovery::Clear);
    }

    #[test]
    fn recovery_first_provision_removes_orphan_staging() {
        // H=0,O=0,S=1: staging created, never swapped in -> removed; nothing else touched.
        let base = temp_dir();
        let home = base.join("home");
        let staging = base.join("home.staging-n1");
        owned_dir(&staging, "n1");
        let j = journal(Operation::FirstProvision, &home, Some(&staging), None, "n1");
        assert_eq!(
            recover(&base, &base.join("m.marker"), &j).unwrap(),
            Recovery::Clear
        );
        assert!(!staging.exists(), "orphan staging removed");
        assert!(!home.exists(), "home was never created");
    }

    #[test]
    fn recovery_relogin_restores_old_when_swap_interrupted() {
        // H=0,O=1,S=1: crashed between home->.old and staging->home -> restore .old, drop staging.
        let base = temp_dir();
        let home = base.join("home");
        let old = base.join("home.old-n2");
        let staging = base.join("home.staging-n2");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("auth.json"), b"OLD").unwrap();
        owned_dir(&staging, "n2");
        let j = journal(Operation::Relogin, &home, Some(&staging), Some(&old), "n2");
        assert_eq!(
            recover(&base, &base.join("m.marker"), &j).unwrap(),
            Recovery::Clear
        );
        assert!(
            home.exists() && !old.exists(),
            "the valid old home was restored"
        );
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), b"OLD");
        assert!(!staging.exists(), "staging dropped");
    }

    #[test]
    fn recovery_relogin_rolls_back_an_uncommitted_swap() {
        // H=1,O=1,S=0, not in the store: the new home is uncommitted -> quarantine it and restore .old,
        // so the store-authorized credentials in .old are never destroyed (f9/f13).
        let base = temp_dir();
        let home = base.join("home");
        let old = base.join("home.old-n3");
        // The "new" home in place is this run's (marker-owned); .old is the original valid home.
        owned_dir(&home, "n3");
        std::fs::write(home.join("auth.json"), b"NEW").unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("auth.json"), b"OLD").unwrap();
        let mp = base.join("m.marker");
        let j = journal(Operation::Relogin, &home, None, Some(&old), "n3");
        // A consistent, usable state is reached (old home restored), so the journal clears; the
        // uncommitted new home is quarantined (a marker-tagged orphan), never deleted.
        assert_eq!(recover(&base, &mp, &j).unwrap(), Recovery::Clear);
        // The valid old home is back in place; the uncommitted new home is quarantined, not deleted.
        assert!(home.exists());
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), b"OLD");
        let rejected = base.join("home.rejected-n3");
        assert!(rejected.exists(), "the uncommitted home was quarantined");
        assert_eq!(std::fs::read(rejected.join("auth.json")).unwrap(), b"NEW");
    }

    #[test]
    fn recovery_relogin_pre_swap_failure_clears_and_leaves_original_home() {
        // H=1,O=0,S=0 for re-login where the present home carries a DIFFERENT (earlier) marker than the
        // journal's nonce: a pre-swap step (most often the vendor login) failed and our staging was
        // already removed in-process, so the original home was never touched. Recovery must Clear our
        // stale journal rather than Retain and strand future setup behind a manual marker deletion
        // (f2). The original home is left exactly as it was — not quarantined, not deleted.
        let base = temp_dir();
        let home = base.join("home");
        owned_dir(&home, "orig"); // the original home carries its own, older marker
        std::fs::write(home.join("auth.json"), b"ORIG").unwrap();
        let mp = base.join("m.marker");
        let j = journal(Operation::Relogin, &home, None, None, "n5");
        assert_eq!(recover(&base, &mp, &j).unwrap(), Recovery::Clear);
        assert!(home.exists());
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), b"ORIG");
        assert!(
            !base.join("home.rejected-n5").exists(),
            "the intact original home must not be quarantined"
        );
    }

    #[test]
    fn recovery_refuses_when_a_relogin_home_is_lost() {
        // H=0,O=0,S=0 for re-login: the home is gone with nothing to restore -> fail closed (Retain).
        let base = temp_dir();
        let home = base.join("home");
        let j = journal(Operation::Relogin, &home, None, None, "n4");
        assert_eq!(
            recover(&base, &base.join("m.marker"), &j).unwrap(),
            Recovery::Retain
        );
    }

    #[test]
    fn recovery_refuses_to_touch_a_home_it_does_not_own() {
        // H=1,O=1,S=0 uncommitted, but `home` lacks our ownership marker (a replacement): refuse.
        let base = temp_dir();
        let home = base.join("home");
        let old = base.join("home.old-n5");
        std::fs::create_dir_all(&home).unwrap(); // NOT owned-marked
        std::fs::create_dir_all(&old).unwrap();
        let j = journal(Operation::Relogin, &home, None, Some(&old), "n5");
        assert_eq!(
            recover(&base, &base.join("m.marker"), &j).unwrap(),
            Recovery::Retain
        );
        assert!(home.exists() && old.exists(), "nothing was moved");
    }

    #[test]
    fn parse_reviewer_accepts_the_two_families_and_rejects_others() {
        use serde_json::json;
        assert_eq!(
            parse_reviewer(&json!({"reviewer": "codex"})).unwrap(),
            ReviewerKind::Codex
        );
        assert_eq!(
            parse_reviewer(&json!({"reviewer": "claude"})).unwrap(),
            ReviewerKind::Claude
        );
        assert_eq!(
            parse_reviewer(&json!({"reviewer": "gemini"}))
                .unwrap_err()
                .code,
            "BAD_REQUEST"
        );
        assert_eq!(parse_reviewer(&json!({})).unwrap_err().code, "BAD_REQUEST");
    }

    #[test]
    fn parse_selector_validates_name_home_and_their_exclusivity() {
        use serde_json::json;
        fn sel(v: Value) -> Result<ProfileSelector, Failure> {
            parse_selector(&v, ReviewerKind::Codex)
        }
        // A valid named profile and a valid absolute explicit home.
        assert_eq!(
            sel(json!({"profile": "work"})).unwrap(),
            ProfileSelector::Named("work".to_string())
        );
        assert_eq!(
            sel(json!({"home": r"C:\homes\work"})).unwrap(),
            ProfileSelector::ExplicitHome(PathBuf::from(r"C:\homes\work"))
        );
        // Both, neither, an unsafe name, and a relative home are all rejected.
        assert_eq!(
            sel(json!({"profile": "work", "home": r"C:\x"}))
                .unwrap_err()
                .code,
            "BAD_REQUEST"
        );
        assert_eq!(sel(json!({})).unwrap_err().code, "BAD_REQUEST");
        assert_eq!(
            sel(json!({"profile": "a/b"})).unwrap_err().code,
            "BAD_REQUEST"
        );
        assert_eq!(
            sel(json!({"home": r"relative\path"})).unwrap_err().code,
            "BAD_REQUEST"
        );
    }

    #[test]
    fn a_second_setup_of_the_same_home_is_refused_and_names_the_holder() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let short = Duration::from_millis(150);
        let root = Path::new(r"C:\repos\first-clone");
        let first =
            SetupSession::begin_with_wait(&base, &home, Some(root), short).expect("first setup");
        // A concurrent setup of the *same* home cannot take the lock, and is told who holds it
        // (#228). (`SetupSession` is not `Debug`, so match rather than `expect_err`.)
        match SetupSession::begin_with_wait(&base, &home, None, short) {
            Err(BeginError::SetupInProgress(Some(holder))) => {
                assert_eq!(holder.pid, std::process::id());
                assert_eq!(holder.launch_root, root.to_string_lossy());
                let msg = begin_failure(BeginError::SetupInProgress(Some(holder)), &base, "x");
                assert_eq!(msg.code, "PROFILE_SETUP_FAILED");
                assert!(msg.summary.contains(&std::process::id().to_string()));
                assert!(msg.summary.contains(r"C:\repos\first-clone"));
            }
            Err(e) => panic!("expected SetupInProgress with a holder, got {e:?}"),
            Ok(_) => panic!("a second setup of the same home must be refused"),
        }
        // A different home is independent.
        let other = base.join("profiles").join("codex").join("personal");
        let _second = SetupSession::begin(&base, &other).expect("different home ok");
        drop(first);
        // Once the first releases, the same home can be set up again, and the holder record is gone.
        assert!(read_holder(&holder_path(&base, &home)).is_none());
        let _reacquired = SetupSession::begin(&base, &home).expect("reacquire after release");
    }

    fn marker_path(base: &Path, home: &Path) -> PathBuf {
        base.join("auth")
            .join(format!("setup-{}.marker", home_key(home)))
    }

    fn holder_path(base: &Path, home: &Path) -> PathBuf {
        base.join("auth")
            .join(format!("setup-{}.holder.json", home_key(home)))
    }

    fn home_lock_path(base: &Path, home: &Path) -> PathBuf {
        base.join("auth")
            .join(format!("setup-{}.lock", home_key(home)))
    }

    #[test]
    fn a_home_locked_setup_writes_a_marker_and_commit_or_drop_clears_it() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        {
            let mut session = SetupSession::begin(&base, &home).expect("begin");
            assert!(!marker.exists(), "begin alone records no marker");
            session.lock_home().expect("home lock");
            let journal = session.blank_journal(&home, Operation::FirstProvision);
            session.write_journal(&journal).expect("journal");
            assert!(marker.exists(), "a home-locked step records its marker");
            session.commit().expect("commit");
        }
        assert!(!marker.exists(), "commit clears the marker");
        // A dropped (uncommitted, unarmed) session also clears its marker.
        {
            let mut session = SetupSession::begin(&base, &home).expect("begin");
            session.lock_home().expect("home lock");
            let journal = session.blank_journal(&home, Operation::FirstProvision);
            session.write_journal(&journal).expect("journal");
            assert!(marker.exists());
        }
        assert!(!marker.exists(), "drop clears the marker");
    }

    #[test]
    fn the_journal_is_never_written_without_the_home_lock() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let mut session = SetupSession::begin(&base, &home).expect("begin");
        let journal = session.blank_journal(&home, Operation::FirstProvision);
        assert!(session.write_journal(&journal).is_err());
        assert!(!marker_path(&base, &home).exists());
    }

    #[test]
    fn a_stale_marker_from_a_crashed_run_is_cleared_on_the_next_begin() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        // Create the auth dir (via a throwaway committed session), then plant a stale marker as a
        // crashed run would leave (no live lock holder).
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();
        std::fs::write(
            &marker,
            br#"{"holder_pid":999999,"holder_nonce":"x","expiry_unix":0}"#,
        )
        .unwrap();
        // A fresh setup takes the locks and recovers (clears) the stale marker.
        let session = SetupSession::begin(&base, &home).expect("begin over stale marker");
        assert!(!marker.exists(), "recovery cleared the stale marker");
        // ...and releases the home lock again, so reviews are not held off by an authorize-only run.
        crate::session::SharedLock::acquire(&home_lock_path(&base, &home), Duration::ZERO)
            .expect("the home lock is released after recovery");
        session.commit().unwrap();
    }

    #[test]
    fn a_home_locked_setup_blocks_the_review_shared_lock() {
        // [f5]: once setup takes the home lock, a review's shared acquire on the same path is blocked
        // until setup releases it, so a swap cannot race a live review.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let lock_path = home_lock_path(&base, &home);
        let mut session = SetupSession::begin(&base, &home).expect("begin");
        // Begin alone (authorize-only) does not hold the home lock (#228).
        drop(
            crate::session::SharedLock::acquire(&lock_path, Duration::ZERO)
                .expect("an authorize-only setup must not block reviews"),
        );
        session.lock_home().expect("home lock");
        assert!(
            crate::session::SharedLock::acquire(&lock_path, Duration::from_millis(100)).is_err(),
            "a review shared-lock must be blocked while a setup holds the home exclusively"
        );
        drop(session);
        // Once setup releases, the review acquires the shared lock immediately.
        crate::session::SharedLock::acquire(&lock_path, Duration::from_millis(500))
            .expect("shared lock after setup releases");
    }

    #[test]
    fn running_reviews_do_not_block_authorize_only_but_do_block_a_home_swap() {
        // #228: a review elsewhere holds the shared side of the home lock for its whole attempt.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let short = Duration::from_millis(150);
        SetupSession::begin(&base, &home).unwrap().commit().unwrap(); // create the auth dir
        let review = crate::session::SharedLock::acquire(&home_lock_path(&base, &home), short)
            .expect("review lock");

        // Authorize-only proceeds.
        let mut session =
            SetupSession::begin_with_wait(&base, &home, None, short).expect("authorize-only begin");
        // A step that swaps the home waits for the review, and says reviews are the reason.
        match session.lock_home() {
            Err(BeginError::ReviewsRunning) => {}
            other => panic!("expected ReviewsRunning, got {other:?}"),
        }
        let msg = begin_failure(BeginError::ReviewsRunning, &base, "Signing this profile in");
        assert!(msg
            .summary
            .contains("A review is running under this profile"));
        assert!(!msg.summary.contains("Another setup"));

        drop(review);
        session.lock_home().expect("home lock once the review ends");
    }

    #[test]
    fn recovery_waits_for_running_reviews_and_keeps_the_journal() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        let short = Duration::from_millis(150);
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();
        std::fs::write(
            &marker,
            br#"{"holder_pid":999999,"holder_nonce":"x","expiry_unix":0,"operation":"FirstProvision"}"#,
        )
        .unwrap();
        let _review = crate::session::SharedLock::acquire(&home_lock_path(&base, &home), short)
            .expect("review lock");
        match SetupSession::begin_with_wait(&base, &home, None, short) {
            Err(BeginError::ReviewsRunning) => {}
            Err(e) => panic!("expected ReviewsRunning, got {e:?}"),
            Ok(_) => panic!("recovery must not run under a live review"),
        }
        assert!(marker.exists(), "the journal is left for a later recovery");
    }

    #[test]
    fn a_setup_from_an_older_cross_review_is_still_excluded() {
        // A cross-review that predates the split takes only the home lock, exclusively, for its whole
        // setup, and writes its journal there. A new setup must neither touch that journal nor swap
        // the home under it.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        let short = Duration::from_millis(150);
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();
        let legacy = ExclusiveLock::acquire(&home_lock_path(&base, &home), short).unwrap();

        // No journal yet: authorize-only proceeds, a home swap is refused as a setup in progress.
        let mut session = SetupSession::begin_with_wait(&base, &home, None, short).expect("begin");
        match session.lock_home() {
            Err(BeginError::SetupInProgress(None)) => {}
            other => panic!("expected SetupInProgress(None), got {other:?}"),
        }
        // Its journal written meanwhile is not cleared by our commit, which wrote none.
        std::fs::write(
            &marker,
            br#"{"holder_pid":1,"holder_nonce":"legacy","expiry_unix":0,"operation":"Relogin"}"#,
        )
        .unwrap();
        session.commit().unwrap();
        assert!(
            marker.exists(),
            "a journal this session did not write is left alone"
        );

        // With its journal present, a new begin refuses rather than recovering over a live run.
        match SetupSession::begin_with_wait(&base, &home, None, short) {
            Err(BeginError::SetupInProgress(None)) => {}
            Err(e) => panic!("expected SetupInProgress(None), got {e:?}"),
            Ok(_) => panic!("must not recover over a live older setup"),
        }
        assert!(marker.exists());
        drop(legacy);
    }

    #[test]
    fn authorize_only_shares_the_home_with_reviews_but_excludes_an_older_setup() {
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let lock = home_lock_path(&base, &home);
        let short = Duration::from_millis(150);
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();

        // Coexists with a running review, and holds an older setup's exclusive swap off.
        let review = crate::session::SharedLock::acquire(&lock, short).unwrap();
        let mut session = SetupSession::begin_with_wait(&base, &home, None, short).unwrap();
        session.share_home().expect("shared with a running review");
        assert!(
            ExclusiveLock::acquire(&lock, short).is_err(),
            "an older setup cannot swap the home while authorize-only runs"
        );
        drop(session);
        drop(review);

        // And while an older setup holds the home, authorize-only waits for it.
        let legacy = ExclusiveLock::acquire(&lock, short).unwrap();
        let mut session = SetupSession::begin_with_wait(&base, &home, None, short).unwrap();
        match session.share_home() {
            Err(BeginError::SetupInProgress(None)) => {}
            other => panic!("expected SetupInProgress(None), got {other:?}"),
        }
        drop(legacy);
    }

    #[test]
    fn recovery_acts_on_the_journal_as_it_is_once_the_home_lock_is_held() {
        // An older setup holds the home and advances its journal while a new begin waits for the
        // lock. Recovery must act on the advanced record, not the stale one read before waiting.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();
        std::fs::write(
            &marker,
            br#"{"holder_pid":1,"holder_nonce":"legacy","expiry_unix":0}"#,
        )
        .unwrap();
        let legacy = ExclusiveLock::acquire(&home_lock_path(&base, &home), Duration::ZERO).unwrap();
        let advanced = format!(
            r#"{{"holder_pid":1,"holder_nonce":"legacy","expiry_unix":0,"operation":"Relogin","home":{}}}"#,
            serde_json::to_string(&home.to_string_lossy()).unwrap()
        );
        let writer_marker = marker.clone();
        let older = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            // A re-login whose home is now missing with nothing to restore: recovery must retain it.
            std::fs::write(&writer_marker, advanced).unwrap();
            drop(legacy);
        });
        let outcome = SetupSession::begin_with_wait(&base, &home, None, Duration::from_secs(5));
        older.join().unwrap();
        match outcome {
            Err(BeginError::Io(_)) => {}
            Err(e) => panic!("expected the retained-journal refusal, got {e:?}"),
            Ok(_) => panic!("a stale AuthorizeOnly read must not clear the advanced journal"),
        }
        assert!(
            marker.exists(),
            "the advanced journal is kept for manual review"
        );
    }

    #[test]
    fn a_journal_that_appears_after_begin_is_refused_not_ignored_or_overwritten() {
        // An older setup starts after our begin found no journal, writes one, and dies. Whichever
        // home lock the operation then takes, it must refuse rather than run over unrecovered state.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        let marker = marker_path(&base, &home);
        let foreign =
            br#"{"holder_pid":1,"holder_nonce":"legacy","expiry_unix":0,"operation":"Relogin"}"#;

        let mut provisioning = SetupSession::begin(&base, &home).expect("begin");
        std::fs::write(&marker, foreign).unwrap();
        assert!(provisioning.lock_home().is_err(), "provisioning refuses");
        drop(provisioning);
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            foreign,
            "journal untouched"
        );

        std::fs::remove_file(&marker).unwrap();
        let mut authorizing = SetupSession::begin(&base, &home).expect("begin");
        std::fs::write(&marker, foreign).unwrap();
        assert!(authorizing.share_home().is_err(), "authorize-only refuses");
        drop(authorizing);
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            foreign,
            "journal untouched"
        );
    }

    #[test]
    fn human_duration_reads_naturally() {
        assert_eq!(human_duration(5), "5 seconds");
        assert_eq!(human_duration(600), "10 minutes");
        assert_eq!(human_duration(7200), "2 hours");
    }

    #[test]
    fn a_corrupt_journal_is_refused_not_silently_overwritten() {
        // f2: a present-but-unparseable journal must not be treated as absent (which would skip
        // recovery and overwrite a real crashed run's state); begin refuses and leaves it.
        let base = temp_dir();
        let home = base.join("profiles").join("codex").join("work");
        SetupSession::begin(&base, &home).unwrap().commit().unwrap();
        let marker = marker_path(&base, &home);
        std::fs::write(&marker, b"{ not valid json").unwrap();
        match SetupSession::begin(&base, &home) {
            Err(_) => {}
            Ok(_) => panic!("a corrupt journal must be refused, not ignored"),
        }
        assert!(
            marker.exists(),
            "the corrupt journal is left for inspection"
        );
    }

    #[test]
    fn a_wrong_typed_optional_argument_is_rejected_not_ignored() {
        use serde_json::json;
        // [f6]: a numeric `profile` beside a valid `home` must be a hard error, not silently treated
        // as a home-only request.
        assert_eq!(
            parse_selector(&json!({"profile": 5, "home": r"C:\x"}), ReviewerKind::Codex)
                .unwrap_err()
                .code,
            "BAD_REQUEST"
        );
        // A non-string reviewer is likewise rejected rather than read as absent.
        assert_eq!(
            parse_reviewer(&json!({"reviewer": true})).unwrap_err().code,
            "BAD_REQUEST"
        );
    }

    #[test]
    fn parse_login_defaults_false_and_rejects_a_non_bool() {
        use serde_json::json;
        assert!(!parse_login(&json!({})).unwrap());
        assert!(parse_login(&json!({"login": true})).unwrap());
        assert!(!parse_login(&json!({"login": false})).unwrap());
        assert_eq!(
            parse_login(&json!({"login": "yes"})).unwrap_err().code,
            "BAD_REQUEST"
        );
    }

    // --- provisioning flow (Codex, with a stubbed login) ------------------------------------------

    fn codex_config() -> Config {
        Config::from_args(&[
            "--reviewer".into(),
            "codex".into(),
            "--level".into(),
            "standard:gpt-6-luna:max".into(),
        ])
        .expect("config")
    }

    /// A stub login that writes a valid Codex `auth.json` (subscription) into the staging home, as a
    /// real `codex login` would — no OAuth, no tokens spent.
    fn stub_login_writing(
        account: &'static str,
    ) -> impl Fn(&Path, &Path, &std::sync::atomic::AtomicBool) -> crate::reviewer::LoginOutcome
    {
        move |home: &Path, _scratch: &Path, _cancel: &std::sync::atomic::AtomicBool| {
            std::fs::write(
                home.join("auth.json"),
                format!(r#"{{"auth_mode":"chatgpt","tokens":{{"account_id":"{account}"}}}}"#),
            )
            .unwrap();
            crate::reviewer::LoginOutcome {
                success: true,
                timed_out: false,
                cancelled: false,
                exit: Some(0),
                uncontained: false,
            }
        }
    }

    #[test]
    fn first_provision_creates_authorizes_and_cleans_up() {
        let base = temp_dir();
        let cfg = codex_config();
        let selector = ProfileSelector::Named("work".to_string());
        let home = base.join("profiles").join("codex").join("work");
        let adapter = crate::reviewer::for_kind(ReviewerKind::Codex);
        let request = RequestCancel::new();
        let login = stub_login_writing("acct-first");

        let session = SetupSession::begin(&base, &home).expect("begin");
        let msg = provision_after_approval(
            &cfg,
            &base,
            &home,
            ReviewerKind::Codex,
            &selector,
            adapter.as_ref(),
            Path::new("codex.exe"),
            Operation::FirstProvision,
            session,
            &request,
            &login,
        )
        .expect("provision");
        assert!(msg.contains("acct-first"));

        // The home exists, holds the credential, and is authorized; no staging or marker is left.
        assert!(
            home.join("auth.json").is_file(),
            "credential landed in the dedicated home"
        );
        let entry = crate::allowlist::AllowEntry {
            launch_root: cfg.launch_root.to_string_lossy().into_owned(),
            effective_home: home.to_string_lossy().into_owned(),
            reviewer_family: "codex".to_string(),
            account_fingerprint: "acct-first".to_string(),
        };
        assert!(
            crate::allowlist::AllowlistStore::at(&base)
                .is_authorized(&entry)
                .unwrap(),
            "the repository is authorized for the new profile"
        );
        assert!(
            !marker_path(&base, &home).exists(),
            "the marker is cleared on success"
        );
        let staging_left = std::fs::read_dir(base.join("profiles").join("codex"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".staging-"));
        assert!(!staging_left, "no staging directory is left behind");
    }

    #[test]
    fn a_failed_login_leaves_no_home_and_no_authorization() {
        let base = temp_dir();
        let cfg = codex_config();
        let selector = ProfileSelector::Named("work".to_string());
        let home = base.join("profiles").join("codex").join("work");
        let adapter = crate::reviewer::for_kind(ReviewerKind::Codex);
        let request = RequestCancel::new();
        // A login that fails (writes nothing, reports failure).
        let login = |_home: &Path, _scratch: &Path, _cancel: &std::sync::atomic::AtomicBool| {
            crate::reviewer::LoginOutcome {
                success: false,
                timed_out: false,
                cancelled: false,
                exit: Some(1),
                uncontained: false,
            }
        };

        let session = SetupSession::begin(&base, &home).expect("begin");
        let err = provision_after_approval(
            &cfg,
            &base,
            &home,
            ReviewerKind::Codex,
            &selector,
            adapter.as_ref(),
            Path::new("codex.exe"),
            Operation::FirstProvision,
            session,
            &request,
            &login,
        )
        .expect_err("a failed login must not provision");
        assert_eq!(err.code, "PROFILE_SETUP_FAILED");
        assert!(!home.exists(), "no home is created from a failed login");
        // The staging dir was rolled back by the OwnedStaging guard.
        let staging_left = std::fs::read_dir(base.join("profiles").join("codex"))
            .map(|it| {
                it.filter_map(Result::ok)
                    .any(|e| e.file_name().to_string_lossy().contains(".staging-"))
            })
            .unwrap_or(false);
        assert!(!staging_left, "the staging directory is rolled back");
    }

    #[test]
    fn relogin_still_rejects_invalid_new_credentials_without_replacing_the_old_home() {
        let base = temp_dir();
        let cfg = codex_config();
        let selector = ProfileSelector::Named("work".into());
        let home = crate::profile::secure_profile_dir(&selector, ReviewerKind::Codex, Some(&base))
            .unwrap()
            .into_path();
        std::fs::write(home.join("auth.json"), "old signed-out state").unwrap();
        let adapter = crate::reviewer::for_kind(ReviewerKind::Codex);
        let session = SetupSession::begin(&base, &home).unwrap();
        let login = |staging: &Path, _scratch: &Path, _cancel: &std::sync::atomic::AtomicBool| {
            std::fs::write(staging.join("auth.json"), "{}").unwrap();
            crate::reviewer::LoginOutcome {
                success: true,
                timed_out: false,
                cancelled: false,
                exit: Some(0),
                uncontained: false,
            }
        };
        let failure = provision_after_approval(
            &cfg,
            &base,
            &home,
            ReviewerKind::Codex,
            &selector,
            adapter.as_ref(),
            Path::new("codex.exe"),
            Operation::Relogin,
            session,
            &RequestCancel::new(),
            &login,
        )
        .unwrap_err();
        assert_eq!(failure.code, "PROFILE_IDENTITY_MISMATCH");
        assert_eq!(
            std::fs::read_to_string(home.join("auth.json")).unwrap(),
            "old signed-out state"
        );
    }

    #[test]
    fn re_login_swaps_the_account_and_sets_the_old_home_aside() {
        let base = temp_dir();
        let cfg = codex_config();
        let selector = ProfileSelector::Named("work".to_string());
        let home = base.join("profiles").join("codex").join("work");
        let adapter = crate::reviewer::for_kind(ReviewerKind::Codex);
        let request = RequestCancel::new();

        // Start from a real, provisioned home under the first account (as a prior first-provision left).
        let s0 = SetupSession::begin(&base, &home).expect("begin provision");
        provision_after_approval(
            &cfg,
            &base,
            &home,
            ReviewerKind::Codex,
            &selector,
            adapter.as_ref(),
            Path::new("codex.exe"),
            Operation::FirstProvision,
            s0,
            &request,
            &stub_login_writing("acct-old"),
        )
        .expect("first provision");

        // Now re-login to a different account.
        let login = stub_login_writing("acct-new");
        let session = SetupSession::begin(&base, &home).expect("begin");
        provision_after_approval(
            &cfg,
            &base,
            &home,
            ReviewerKind::Codex,
            &selector,
            adapter.as_ref(),
            Path::new("codex.exe"),
            Operation::Relogin,
            session,
            &request,
            &login,
        )
        .expect("re-login");

        // The home now holds the new account, and it is what is authorized.
        let bytes = std::fs::read(home.join("auth.json")).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("acct-new"));
        let entry = crate::allowlist::AllowEntry {
            launch_root: cfg.launch_root.to_string_lossy().into_owned(),
            effective_home: home.to_string_lossy().into_owned(),
            reviewer_family: "codex".to_string(),
            account_fingerprint: "acct-new".to_string(),
        };
        assert!(crate::allowlist::AllowlistStore::at(&base)
            .is_authorized(&entry)
            .unwrap());
        // The `.old` home was cleaned up on success.
        let old_left = std::fs::read_dir(base.join("profiles").join("codex"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".old-"));
        assert!(!old_left, "the old home is removed after a successful swap");
    }
}
