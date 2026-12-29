use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Value};

use super::generated::GitCaptureHook;
use super::{Bundle, Drift, EvidenceError, Limits, StampMethod, VcsKind, CODEX_TOOL_TIMEOUT_SECS};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

// --- Bounded read watchdog (issue #61) -------------------------------------------------------
//
// A `repository_read` (and the per-file read `repository_search` performs) can block indefinitely
// inside a filesystem syscall — `File::open`, `read_to_end`, `canonicalize`,
// `GetFinalPathNameByHandleW` — when an on-access AV scanner is holding the file, an oplock is
// contended, or the path is slow/redirected. The cooperative `deadline()` cannot interrupt a
// blocked syscall (it only fires between operations), so such a read stalls the single-threaded
// request loop until Codex's client-side `tool_timeout_sec` abandons the call at the transport
// level and fails the *whole* review. The fix runs the blocking read on a detached worker thread
// bounded by a wall-clock budget: on timeout we stop waiting and return a fast in-band error the
// review survives, converting the fatal transport abandon into an ordinary tool error.

/// Total wall-clock budget for **one request** — every stage that request runs, not one favoured
/// stage — measured from the instant its line was read off the wire. Derived from the Codex ceiling
/// with a margin covering queue wait, worker spawn, the retry backoff, and response serialisation,
/// so our in-band answer always beats the transport abandon.
///
/// This being *the* budget rather than *a* budget is issue #71's fix. Bounding `repository_read`
/// alone (issue #61) left every sibling free to hold the single-threaded request loop for longer
/// than the client will wait: `repository_list` had no bound at all, `walk_files`' own syscalls
/// only a cooperative check between directories, and the Git operations a fresh
/// `operation_timeout_ms` anchored at the moment they *started* rather than at receipt — so a
/// request that waited in the dispatch queue could still spend the full per-operation timeout on
/// top of that wait and answer past the ceiling. A per-stage timeout that does not derive from the
/// request's own clock cannot compose; deriving all of them from this one constant is what makes
/// the guarantee hold for the whole surface instead of one tool.
const READ_CEILING_MARGIN_MS: u64 = 10_000;
const REQUEST_BUDGET_MS: u64 = CODEX_TOOL_TIMEOUT_SECS * 1000 - READ_CEILING_MARGIN_MS;
/// Per-attempt wait cap; a retry is bounded by whatever budget remains, never a fresh full cap.
const READ_ATTEMPT_MS: u64 = 9_000;
const READ_RETRY_BACKOFF_MS: u64 = 500;
const MAX_READ_ATTEMPTS: u32 = 2;
/// Hard cap on concurrently-live read worker threads. The evidence server runs *outside* the
/// reviewer job object, so an abandoned worker lives until its syscall returns or the evidence
/// process exits; capping the live count turns unbounded thread growth into a deterministic
/// in-band `read_unavailable` refusal (finding f3).
const READ_WORKER_CAP: usize = 8;

// Compile-time coupling guard (finding f4): the whole read budget plus its margin must sit under
// the Codex ceiling. Deriving both from one constant means this can never drift into inversion —
// a bad change fails to compile rather than shipping a budget that races the abandon.
const _: () = assert!(REQUEST_BUDGET_MS + READ_CEILING_MARGIN_MS <= CODEX_TOOL_TIMEOUT_SECS * 1000);
const _: () = assert!(READ_ATTEMPT_MS <= REQUEST_BUDGET_MS);

/// Number of read worker threads currently alive (awaited plus abandoned). Bounded by
/// `READ_WORKER_CAP`. A `WorkerGuard` decrements it when a worker thread exits, whether it was
/// awaited or abandoned.
static LIVE_READ_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Directory walks get their **own** pool rather than sharing the read pool, and a small one.
///
/// Sharing would have made this change's own fix a new failure: a stalled `repository_list` or
/// search walk could consume the read pool's capacity and make every later `repository_read` refuse
/// with `read_unavailable` — trading one way of losing a review for another (round-1 finding f1).
/// Separate quotas mean a wedged walk can only ever cost walks. The cap is deliberately much
/// smaller than the read cap: walks are rare next to reads, one is enough to serve a turn, and a
/// second is headroom for the abandoned predecessor of a retry that is not coming.
///
/// The drift stamp deliberately stays on the *read* pool where #61 put it: `read` computes it
/// inline, so moving it here would let two stalled walks make every first read of a turn refuse —
/// re-introducing exactly the cross-operation coupling this separation exists to remove.
///
/// The cap is three because a Git-scoped search spends two walk workers in sequence — one to
/// resolve the base (which decides the explicit-file short-circuit, so it cannot be folded into
/// the second) and one to check the enumeration against the filesystem — leaving one slot of
/// headroom for the abandoned predecessor of a retry that is not coming. It is still much smaller
/// than the read cap, for the reasons above.
static LIVE_WALK_WORKERS: AtomicUsize = AtomicUsize::new(0);
const WALK_WORKER_CAP: usize = 3;

/// The most wall-clock one `repository_search` spends walking and scanning before it answers with
/// what it has (issue #151). The request budget alone was not enough: the dispatcher is serial and
/// Codex issues evidence calls concurrently (`Promise.all` in its code mode, verified in a rollout),
/// so a search that spent the whole budget on a large tree left every concurrent sibling queued
/// behind it to fail. Half the budget lets a second concurrent search still do real work.
const SEARCH_SLICE_MS: u64 = 10_000;
/// Kept back from the request budget at the end of a slice for building and writing the response.
const SEARCH_RESERVE_MS: u64 = 2_000;
const _: () = assert!(SEARCH_SLICE_MS + SEARCH_RESERVE_MS <= REQUEST_BUDGET_MS);

/// Child-process operations (`repository_history`, `repository_revision`) get a third pool, for the
/// same reason walks got the second: a wedged Git command must not spend capacity reads need.
///
/// It exists because reserving the drain grace inside the child's timeout is *not* sufficient on its
/// own (round-2 finding f2). `reviewer::run` kills a child that overran and then calls
/// `child.wait()`, which has no bound: a process that will not die — one stuck in an
/// uninterruptible wait on a hung network path is the realistic case — holds the request loop
/// indefinitely no matter what timeout it was given. Running the whole command on a bounded worker
/// makes the loop's freedom independent of whether the child can actually be reaped. The reservation
/// is kept as well, so in the ordinary case the child is bounded *and* returns its output rather
/// than being abandoned.
static LIVE_CHILD_WORKERS: AtomicUsize = AtomicUsize::new(0);
const CHILD_WORKER_CAP: usize = 2;

struct WorkerGuard(&'static AtomicUsize);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The watchdog's tunables, bundled so the timing and the worker-pool bound are injectable in
/// tests (which drive a tiny budget and an isolated counter) while production uses `READ_WATCHDOG`.
struct ReadWatchdog {
    budget: Duration,
    attempt_cap: Duration,
    backoff: Duration,
    max_attempts: u32,
    live: &'static AtomicUsize,
    cap: usize,
}

const READ_WATCHDOG: ReadWatchdog = ReadWatchdog {
    budget: Duration::from_millis(REQUEST_BUDGET_MS),
    attempt_cap: Duration::from_millis(READ_ATTEMPT_MS),
    backoff: Duration::from_millis(READ_RETRY_BACKOFF_MS),
    max_attempts: MAX_READ_ATTEMPTS,
    live: &LIVE_READ_WORKERS,
    cap: READ_WORKER_CAP,
};

/// Directory walks (`repository_list`'s enumeration, `repository_search`'s `walk_files`) get the
/// same *shape* as the drift stamp — one attempt over whatever budget remains, because retrying a
/// walk that stalled on a contended `read_dir`/`symlink_metadata` just spends the rest of the
/// budget on the same blocked syscall — but their own pool and cap (see `LIVE_WALK_WORKERS`).
const WALK_WATCHDOG: ReadWatchdog = ReadWatchdog {
    budget: Duration::from_millis(REQUEST_BUDGET_MS),
    attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
    backoff: Duration::from_millis(0),
    max_attempts: 1,
    live: &LIVE_WALK_WORKERS,
    cap: WALK_WORKER_CAP,
};

/// Same shape again for a child-process command: one attempt over what remains, its own pool. A
/// retry would re-spawn a process against whatever is wedging the first one.
const CHILD_WATCHDOG: ReadWatchdog = ReadWatchdog {
    budget: Duration::from_millis(REQUEST_BUDGET_MS),
    attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
    backoff: Duration::from_millis(0),
    max_attempts: 1,
    live: &LIVE_CHILD_WORKERS,
    cap: CHILD_WORKER_CAP,
};

/// The drift-stamp walk gets a single attempt over the whole budget: retrying a timed-out
/// repository-wide walk is pointless, so `max_attempts: 1` with the full budget as the per-attempt
/// cap. Shares the live-worker pool and cap with reads.
const STAMP_WATCHDOG: ReadWatchdog = ReadWatchdog {
    budget: Duration::from_millis(REQUEST_BUDGET_MS),
    attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
    backoff: Duration::from_millis(0),
    max_attempts: 1,
    live: &LIVE_READ_WORKERS,
    cap: READ_WORKER_CAP,
};

/// The four worker pools one evidence service draws on.
///
/// Production is one service per process with a single request thread, so the process-wide
/// statics above *are* that service's pools. A test binary runs many services at once, one per test
/// thread, and sharing the statics made parallel tests refuse each other with `read_unavailable`
/// (issue #222): which tests failed depended on what else was running. So under `cfg(test)` each
/// test thread gets pools of its own, with the production budgets, caps and read/stamp sharing, which
/// is the production shape again: one service, one set of pools. Production is unchanged.
#[derive(Clone, Copy)]
struct Pools {
    read: &'static ReadWatchdog,
    stamp: &'static ReadWatchdog,
    walk: &'static ReadWatchdog,
    child: &'static ReadWatchdog,
}

impl Pools {
    #[cfg(not(test))]
    fn current() -> Self {
        Self {
            read: &READ_WATCHDOG,
            stamp: &STAMP_WATCHDOG,
            walk: &WALK_WATCHDOG,
            child: &CHILD_WATCHDOG,
        }
    }

    #[cfg(test)]
    fn current() -> Self {
        thread_local! {
            static POOLS: Pools = Pools::isolated();
        }
        POOLS.with(|pools| *pools)
    }

    /// Fresh counters behind copies of the production watchdogs. Leaked once per test thread.
    #[cfg(test)]
    fn isolated() -> Self {
        fn counter() -> &'static AtomicUsize {
            Box::leak(Box::new(AtomicUsize::new(0)))
        }
        fn with_live(template: ReadWatchdog, live: &'static AtomicUsize) -> &'static ReadWatchdog {
            Box::leak(Box::new(ReadWatchdog { live, ..template }))
        }
        // The stamp shares the read pool, exactly as `STAMP_WATCHDOG` shares `LIVE_READ_WORKERS`.
        let read_live = counter();
        Self {
            read: with_live(READ_WATCHDOG, read_live),
            stamp: with_live(STAMP_WATCHDOG, read_live),
            walk: with_live(WALK_WATCHDOG, counter()),
            child: with_live(CHILD_WATCHDOG, counter()),
        }
    }
}

/// A read failure that preserves whether the underlying OS error was a transient sharing/lock
/// contention (retryable) rather than flattening every `io::Error` to `read_failed` and losing the
/// raw code before the retry predicate can see it (finding f10/f14). The classification is made at
/// the point of failure, at *every* blocking worker stage — resolve, `is_file`, verify, read.
struct ReadFailure {
    code: &'static str,
    message: String,
    retryable: bool,
}

impl ReadFailure {
    fn fatal(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    fn into_evidence(self) -> EvidenceError {
        EvidenceError::new(self.code, self.message)
    }
}

/// Windows `ERROR_SHARING_VIOLATION` (32) and `ERROR_LOCK_VIOLATION` (33): the fast form a
/// contended file (AV scan, another process's handle) surfaces as, distinct from a stall.
fn is_transient_io(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(32) | Some(33))
}

/// Map an `io::Error` from a blocking read stage to a `ReadFailure`, preserving transient
/// sharing/lock contention as retryable while everything else stays fatal under `fatal_code`.
fn classify_read_io(fatal_code: &'static str, context: &str, error: &io::Error) -> ReadFailure {
    ReadFailure {
        code: fatal_code,
        message: format!("{context}: {error}"),
        retryable: is_transient_io(error),
    }
}

#[derive(Clone)]
enum ReadTarget {
    /// A caller-supplied relative path that the worker must validate and resolve (the `read` path).
    Raw(String),
    /// An already-resolved, in-root file (a `search` walk hit); the worker skips re-resolution.
    Resolved(PathBuf),
}

/// Everything the blocking read worker needs, owned so the worker thread borrows nothing shared —
/// which is why an abandoned worker can never strand `Core` state or a lock and deadlock the next
/// request (the reason the whole `Core::call` dispatch is *not* bounded this way).
///
/// The worker bounds only the file I/O — resolve, `is_file`, open, verify, read. The drift stamp is
/// deliberately *not* computed here: it is a repository-wide `tree_stamp` walk that belongs with the
/// other deferred directory walks (`list`/`scope`), and doing it in the worker would (a) run the
/// walk ahead of the main thread's content checks, reordering a prompt content error behind a
/// repo-wide stamp (code-review finding f3), and (b) fold `tree_stamp`'s unclassified errors into
/// the retry path (f2). The main thread computes it via `current_stamp()` after content validation,
/// exactly as before this change.
#[derive(Clone)]
struct ReadJob {
    target: ReadTarget,
    root: PathBuf,
    max_path_bytes: usize,
    max_file_bytes: usize,
    /// `repository_read`'s requested lines. Set, a file over `max_file_bytes` is scanned through
    /// this window instead of refused (issue #190); unset (search), it is refused as before.
    window: Option<LineWindow>,
}

#[derive(Clone, Copy)]
struct LineWindow {
    /// 1-based.
    start_line: usize,
    line_count: usize,
    max_line_bytes: usize,
}

impl ReadJob {
    fn path_label(&self) -> String {
        match &self.target {
            ReadTarget::Raw(raw) => raw.clone(),
            ReadTarget::Resolved(path) => path.display().to_string(),
        }
    }
}

/// The materials the response needs, returned owned from the worker so the main thread never
/// re-resolves the path (a second unbounded syscall) to build the response (finding f2).
#[derive(Debug)]
struct ReadOutput {
    resolved: PathBuf,
    content: ReadContent,
}

#[derive(Debug)]
enum ReadContent {
    /// The whole file, within `max_file_bytes`.
    Whole(Vec<u8>),
    /// A file over `max_file_bytes`, scanned only as far as the requested window.
    Window(ScannedWindow),
}

/// What a windowed scan of an over-cap file established. The binary and UTF-8 checks cover only
/// the bytes scanned; the digest and line count are known only when the scan reached the end.
#[derive(Debug)]
struct ScannedWindow {
    bytes: u64,
    lines: Vec<String>,
    reached_end: bool,
    total_lines: Option<usize>,
    sha256: Option<String>,
}

/// The pure blocking sequence: resolve → `is_file` → open → verify → stat → read. Runs entirely on
/// the worker thread and carries raw-error classification through every stage.
fn read_job(job: ReadJob) -> Result<ReadOutput, ReadFailure> {
    let resolved = match &job.target {
        ReadTarget::Raw(raw) => {
            resolve_existing_bounded(&job.root, job.max_path_bytes, raw, false)?
        }
        ReadTarget::Resolved(path) => path.clone(),
    };
    if let ReadTarget::Raw(raw) = &job.target {
        // Replace `Path::is_file()` (which silently discards the metadata error) with an explicit,
        // classified metadata call so a sharing/lock violation here is retryable, not a false
        // `not_file` (finding f14).
        let meta = fs::metadata(&resolved)
            .map_err(|e| classify_read_io("read_failed", &format!("cannot stat '{raw}'"), &e))?;
        if !meta.is_file() {
            return Err(ReadFailure::fatal(
                "not_file",
                format!("'{raw}' is not a file"),
            ));
        }
    }
    let (file, len) = open_verified(&resolved, &job.root)?;
    let content = match job.window {
        Some(window) if len > job.max_file_bytes as u64 => {
            ReadContent::Window(scan_line_window(file, len, window, &job.path_label())?)
        }
        _ => ReadContent::Whole(read_open_bounded(file, len, job.max_file_bytes)?),
    };
    Ok(ReadOutput { resolved, content })
}

/// Run a read job under the production watchdog: a detached worker bounded by the receipt-anchored
/// budget, one retry on a transient failure, and the live-worker cap. Returns a fast in-band error
/// rather than ever blocking the request loop.
fn run_bounded_read(
    watchdog: &ReadWatchdog,
    job: ReadJob,
    received_at: Instant,
) -> Result<ReadOutput, EvidenceError> {
    let label = job.path_label();
    bounded_attempts(watchdog, received_at, &label, move || {
        let job = job.clone();
        move || read_job(job)
    })
}

/// Run the drift-stamp tree walk under the watchdog, so a first `repository_read` (or a
/// `repository_scope`) whose `tree_stamp` stalls on a contended `read_dir`/`symlink_metadata`
/// cannot hang the request loop past the budget either (code-review finding f4). A single attempt
/// (no retry — re-walking the whole tree after a timeout is pointless) using the full budget; a
/// `tree_stamp` error is fatal, not a transient to retry.
fn run_bounded_stamp(
    watchdog: &ReadWatchdog,
    root: &Path,
    limits: &Limits,
    source: Option<Vec<String>>,
    cancel: &Arc<AtomicBool>,
    received_at: Instant,
) -> Result<String, EvidenceError> {
    let root = root.to_path_buf();
    let limits = limits.clone();
    let cancel = Arc::clone(cancel);
    bounded_attempts(watchdog, received_at, "drift-stamp", move || {
        let root = root.clone();
        let limits = limits.clone();
        let cancel = Arc::clone(&cancel);
        let source = source.clone();
        move || {
            let stamp = match &source {
                Some(paths) => {
                    accept_git_paths(&root, paths, limits.max_path_bytes as usize, &cancel, None)
                        .and_then(|(accepted, dropped)| {
                            // A stamp over a set that lost paths is not comparable with one that
                            // did not: the next scan may lose a different set, and the difference
                            // would read as drift. Same rule as a short enumeration.
                            if dropped {
                                return Err(EvidenceError::new(
                                    "read_failed",
                                    "some enumerated paths could not be examined, so no \
                                     comparable stamp could be taken",
                                ));
                            }
                            let rows: Vec<String> = accepted
                                .iter()
                                .map(|entry| stamp_row(&entry.relative, entry.meta.as_ref()))
                                .collect();
                            digest_rows(&rows)
                        })
                }
                None => tree_stamp(&root, &limits, &cancel),
            };
            stamp.map_err(|e| ReadFailure::fatal(e.code, e.message))
        }
    })
}

/// The watchdog loop, generic over the worker's output and over how each attempt's worker is built
/// so tests can inject a slow or failing worker and a tiny budget. `make_worker` yields a fresh
/// worker per attempt; each runs on a detached thread the loop stops waiting on at the deadline.
fn bounded_attempts<T, M, W>(
    watchdog: &ReadWatchdog,
    received_at: Instant,
    label: &str,
    mut make_worker: M,
) -> Result<T, EvidenceError>
where
    T: Send + 'static,
    M: FnMut() -> W,
    W: FnOnce() -> Result<T, ReadFailure> + Send + 'static,
{
    let mut last: Option<EvidenceError> = None;
    for attempt in 0..watchdog.max_attempts {
        let remaining = watchdog
            .budget
            .checked_sub(received_at.elapsed())
            .unwrap_or_default();
        if remaining.is_zero() {
            break;
        }
        // Only the single request thread reaches here, so this load-then-add is not racing another
        // spawn; abandoned workers only ever decrement.
        if watchdog.live.load(Ordering::Acquire) >= watchdog.cap {
            return Err(EvidenceError::new(
                "read_unavailable",
                "too many concurrent stalled reads; retry shortly",
            ));
        }
        let wait = watchdog.attempt_cap.min(remaining);
        let (tx, rx) = mpsc::channel();
        let live = watchdog.live;
        live.fetch_add(1, Ordering::AcqRel);
        let worker = make_worker();
        // Builder::spawn returns an error instead of panicking when the OS refuses a thread, so a
        // thread-creation failure becomes an in-band refusal rather than aborting the whole
        // evidence process (code-review finding f5).
        let spawned = std::thread::Builder::new()
            .name("evidence-read".to_string())
            .spawn(move || {
                let _guard = WorkerGuard(live); // decrements the live count when the thread exits
                let _ = tx.send(worker()); // send fails harmlessly if we abandoned it
            });
        if spawned.is_err() {
            // The worker never started, so its `WorkerGuard` will never run — undo our increment.
            live.fetch_sub(1, Ordering::AcqRel);
            return Err(EvidenceError::new(
                "read_unavailable",
                "cannot spawn a read worker thread; retry shortly",
            ));
        }
        match rx.recv_timeout(wait) {
            Ok(Ok(output)) => return Ok(output),
            Ok(Err(failure)) => {
                let retryable = failure.retryable;
                last = Some(failure.into_evidence());
                if retryable && attempt + 1 < watchdog.max_attempts {
                    let backoff = watchdog.backoff.min(
                        watchdog
                            .budget
                            .checked_sub(received_at.elapsed())
                            .unwrap_or_default(),
                    );
                    std::thread::sleep(backoff);
                    continue;
                }
                return Err(last.unwrap());
            }
            // Timed out: abandon the worker (it decrements the counter when its syscall returns)
            // and let the loop retry if a meaningful budget remains.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                last = Some(read_timeout_error(label));
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(EvidenceError::new(
                    "read_failed",
                    "read worker terminated unexpectedly",
                ));
            }
        }
    }
    Err(last.unwrap_or_else(|| read_timeout_error(label)))
}

fn read_timeout_error(path: &str) -> EvidenceError {
    EvidenceError::new(
        "read_timeout",
        format!(
            "reading '{path}' exceeded the {}ms evidence read budget",
            REQUEST_BUDGET_MS
        ),
    )
}

/// What is left of this request's budget. Zero once it is spent — every stage clamps to this, so
/// the stages compose to the ceiling instead of past it.
fn remaining_budget(received_at: Instant) -> Duration {
    Duration::from_millis(REQUEST_BUDGET_MS)
        .checked_sub(received_at.elapsed())
        .unwrap_or_default()
}

/// What is left for a **child process** to spend, which is less than the request's remaining budget.
///
/// `reviewer::run` keeps collecting a killed child's pipes for up to `DRAIN_GRACE` *after* its
/// timeout fires, so a child handed the whole remaining budget would return that much past the
/// deadline it was supposed to honour. Reserving the drain up front is what makes the child's
/// timeout an actual request deadline rather than a per-command one (round-1 finding f2).
pub(super) fn child_budget(received_at: Instant) -> Duration {
    remaining_budget(received_at).saturating_sub(crate::reviewer::DRAIN_GRACE)
}

/// Run a blocking directory walk under the walk watchdog, so a stalled `read_dir`,
/// `symlink_metadata` or `canonicalize` returns a fast in-band error instead of holding the request
/// loop. The closure owns everything it touches (cloned root, limits and cancel flag) for the same
/// reason the read worker does: an abandoned worker must never strand `Core` state.
fn run_bounded_walk<T, W>(
    watchdog: &ReadWatchdog,
    label: &str,
    received_at: Instant,
    worker: W,
) -> Result<T, EvidenceError>
where
    T: Send + 'static,
    W: FnOnce() -> Result<T, EvidenceError> + Send + Clone + 'static,
{
    bounded_attempts(watchdog, received_at, label, move || {
        let worker = worker.clone();
        move || worker().map_err(|e| ReadFailure::fatal(e.code, e.message))
    })
}

/// The arguments that may change from page to page of one walk.
const PAGE_ARGUMENTS: [&str; 3] = ["cursor", "limit", "limit_bytes"];

#[derive(Clone)]
struct CursorPage {
    operation: String,
    /// Whether the cursor still works after its page is served (issue #246). The reviewer's own client
    /// can cut a page out of a result this server has already written, and only the reviewer knows.
    /// Set for the change itself (`repository_diff` on git, `repository_change`), whose cursors hold
    /// an offset and nothing else; the other tools' cursors carry their whole result.
    reusable: bool,
    /// The request the walk began with, less its cursor and page size; see `check_continuation`.
    request: serde_json::Map<String, Value>,
    values: Vec<Value>,
    offset: usize,
    source_complete: bool,
}

/// Bytes held back from `max_response_bytes` so everything wrapped around a text page fits beside
/// it (issue #197).
///
/// Every part of that wrapper has a fixed shape and so a computable worst case: the JSON-RPC
/// object and its `result` / `content` / `structuredContent` framing, the cursor token
/// (`{nonce}-{16 hex}`, with a bounded nonce), `text_result`'s fixed keys with its numeric fields
/// at their bounds, and the trailing newline — which `serve_requests` writes *after* its size
/// check, so it must be reserved here.
///
/// The request id is the one variable part. Its honest bound is `max_request_bytes` (64 KiB), a
/// quarter of the response budget, and reserving that would shrink every page by 25% for a client
/// that does not exist. So the reserve covers a generous id and an id past it falls through to the
/// existing `response_too_large` replacement — which is safe only because that path no longer
/// destroys the walk: it costs one retryable page, not a lost review (plan r4, review round 4).
pub(super) const ENVELOPE_RESERVE: usize = 4096;

/// Finished multi-page diffs whose text is kept so that a lost page can be asked for again (issue
/// #246). More than one, so a couple of narrower diffs in between do not push out the whole change.
const FINISHED_OPS_KEPT: usize = 4;

/// One `repository_diff` pull, held for the life of its cursor chain (issue #197) and, once finished,
/// until [`FINISHED_OPS_KEPT`] later ones have finished too.
///
/// The composed text lives here once per operation rather than being cloned into every
/// continuation cursor, so a chain of N pages keeps one copy instead of N and a cursor stranded by
/// a lost page does not pin a second. `canonical` and `complete` live here too because they are
/// properties of the *pull*, not of a page: `diff_cursor` reads them back out to record them on
/// every continuation serve-record, which is what the approval gate aggregates.
///
/// `digest` lets a fresh pull of an unchanged tree share this operation's text instead of
/// allocating another copy (plan r4; review round 3 f7). Operation *ids* stay distinct, so the
/// gate's per-op grouping is unaffected — only the `Arc` is shared.
struct DiffOp {
    text: Arc<str>,
    canonical: bool,
    complete: bool,
    digest: Option<String>,
}

/// State one evidence call wants to apply, held until the response is known to have been written
/// (issue #197).
///
/// The byte counter, the cursor map, the `ops` map and the serve-record file have to move together
/// or not at all. Committing them inside [`Core`] is too early: `serve_requests` can still suppress
/// the response on MCP cancellation or replace an oversized one with `response_too_large`, and the
/// write itself comes after both — so a page committed in `Core` could be charged for, have its
/// cursor consumed and be recorded `terminal: true` while the reviewer received only an error. That
/// last part is a false-approval path, since the gate reads the serve-record.
///
/// So a call stages its effects here and `serve_requests` calls [`Core::commit_pending`] once the
/// bytes are on the wire, or [`Core::rollback_pending`] on any path that does not write.
#[derive(Default)]
struct PendingCommit {
    /// Charged to `returned_bytes` on commit. Already checked against the budget.
    bytes: u64,
    /// A cursor removed by this call, restored on rollback so the page can simply be retried.
    cursor_taken: Option<(String, CursorPage)>,
    /// A cursor this call minted, dropped on rollback.
    cursor_stored: Option<String>,
    /// An operation this call minted, dropped on rollback.
    op_stored: Option<String>,
    /// An operation whose chain ended on this page, retired on *commit*.
    op_finished: Option<String>,
    /// Appended to the serve-record file on commit, and never written on rollback.
    serve_record: Option<Value>,
}

pub struct Core {
    bundle: Bundle,
    root: PathBuf,
    cursors: HashMap<String, CursorPage>,
    /// The request in flight, less its cursor and page size. A cursor it mints keeps a copy.
    request: serde_json::Map<String, Value>,
    /// Live `repository_diff` pulls, keyed by the operation id `first_diff_page` mints.
    ops: HashMap<String, DiffOp>,
    /// Finished operations still in `ops`, oldest first; see [`FINISHED_OPS_KEPT`].
    finished_ops: VecDeque<String>,
    /// Distinguishes this evidence-server process from any other that writes to the same
    /// serve-record file (issue #200).
    ///
    /// Operation ids used to be `{nonce}-diff-{calls}`, and the nonce is the *review* id: a block
    /// or evidence repair reuses it, with a fresh `Core` whose call counter restarts at 0, while
    /// appending to the serve-record the main run already wrote. So two processes could mint the
    /// same op id, and `aggregate_serve_records` groups by op id — merging two different pulls into
    /// one record whose digest is simply whichever was written last. That defeats the
    /// digest-agreement check that exists to catch a mid-review re-pull of a *drifted* change
    /// (issue #121): two disagreeing pulls collapse into one op that trivially agrees with itself.
    launch: String,
    /// The effects of the call in flight; see [`PendingCommit`].
    pending: Option<PendingCommit>,
    next_cursor: u64,
    calls: u32,
    returned_bytes: u64,
    /// The turn's single drift observation, successful or not. `Option<String>` could not hold the
    /// second case, so a failed scan was re-run on every read; `Drift::Unavailable` is cached like
    /// any other answer.
    observed_stamp: Option<Drift>,
    /// Which scan the turn's observation actually used. Not derivable from `bundle.vcs`: a Git
    /// bundle with no Git binary falls back to the filesystem walk, and `repository_scope` must
    /// describe the scan that ran rather than the one the VCS implies.
    observed_method: Option<StampMethod>,
    cancel: Arc<AtomicBool>,
    /// Pins every git command this service runs to the layout validated at startup (issue #218).
    /// Held for the service's life; `None` for Perforce.
    _git_pin: Option<super::git::Pin>,
    /// The nonce-bound side-channel file each `repository_diff` call appends a serve-record to, for
    /// the parent's `captured:` line and fail-closed gate (retire-capture-modes mechanism 3). `None`
    /// in tests and whenever the parent supplied no path; a missing sink is silent, never fatal — a
    /// review that cannot record its serve-records fails closed at the gate, not here.
    serve_record: Option<PathBuf>,
    /// The watchdog the walk-bearing routes (`repository_list`, `repository_search`) run under.
    ///
    /// A seam, not a setting: production always gets `WALK_WATCHDOG`, and it exists so a test can
    /// drive the *real* route to its timeout with a tiny budget instead of asserting on
    /// `bounded_attempts` in isolation and hoping the route is wired to it (round-1 finding f4).
    /// Injecting the bound beats sleeping in a test: the assertion stays deterministic and the
    /// suite stays fast.
    walk_watchdog: &'static ReadWatchdog,
    /// The pool the child-process routes (`git diff`, `git history`, the Perforce commands) run
    /// under. A seam on exactly the same terms as `walk_watchdog`: production always gets
    /// `CHILD_WATCHDOG`, capped at two because the service is serial. A test harness is not
    /// serial: every test thread gets its own pools by default (issue #222, see [`Pools`]), and a
    /// test running more than one route at once can still opt into a roomier pool (issue #197).
    child_watchdog: &'static ReadWatchdog,
    /// The pools `repository_read`/search reads and the drift stamp run under: `READ_WATCHDOG` and
    /// `STAMP_WATCHDOG` in production, this test thread's own in tests (see [`Pools`]).
    read_watchdog: &'static ReadWatchdog,
    stamp_watchdog: &'static ReadWatchdog,
    /// `SEARCH_SLICE_MS`, injectable for the same reason `walk_watchdog` is.
    search_slice: Duration,
}

impl Core {
    #[cfg(test)]
    pub fn new(bundle: Bundle) -> Result<Self, EvidenceError> {
        Self::new_with_cancel(bundle, Arc::new(AtomicBool::new(false)))
    }

    /// A service over a Git bundle whose root is *not* a git repository, which production refuses
    /// at startup (issue #218): for the tests of how reads degrade when git cannot serve the root.
    #[cfg(test)]
    pub fn new_without_layout(bundle: Bundle) -> Result<Self, EvidenceError> {
        Self::build(bundle, Arc::new(AtomicBool::new(false)), false)
    }

    pub fn new_with_cancel(bundle: Bundle, cancel: Arc<AtomicBool>) -> Result<Self, EvidenceError> {
        Self::build(bundle, cancel, true)
    }

    fn build(
        bundle: Bundle,
        cancel: Arc<AtomicBool>,
        check_layout: bool,
    ) -> Result<Self, EvidenceError> {
        bundle.validate()?;
        let root = fs::canonicalize(&bundle.root).map_err(|e| {
            EvidenceError::new("invalid_root", format!("cannot canonicalize root: {e}"))
        })?;
        if !root.is_dir() || is_reparse(&root)? {
            return Err(EvidenceError::new(
                "invalid_root",
                "repository root must be a real directory, not a reparse point",
            ));
        }
        if !same_path(&root, Path::new(&bundle.root)) {
            return Err(EvidenceError::new(
                "invalid_root",
                "bundle root is not the canonical repository path",
            ));
        }
        // Validated again here, in the process that serves it, then pinned (issue #218): from now
        // on git neither discovers the repository nor reads `core.worktree`.
        let pools = Pools::current();
        let git_pin = match bundle.vcs {
            VcsKind::Git if check_layout => Some(super::git::pin(
                &root,
                super::git::validate_layout(&root, &bundle.limits)?,
            )),
            _ => None,
        };
        Ok(Self {
            bundle,
            root,
            cursors: HashMap::new(),
            request: serde_json::Map::new(),
            ops: HashMap::new(),
            finished_ops: VecDeque::new(),
            // Process id plus the nanoseconds this `Core` was built, the same shape the status
            // preflight uses for its own one-off ids. Two evidence servers in one review run
            // sequentially, so a reused process id is conceivable; the timestamp settles it.
            launch: format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ),
            pending: None,
            next_cursor: 0,
            calls: 0,
            returned_bytes: 0,
            observed_stamp: None,
            observed_method: None,
            cancel,
            _git_pin: git_pin,
            serve_record: None,
            walk_watchdog: pools.walk,
            child_watchdog: pools.child,
            read_watchdog: pools.read,
            stamp_watchdog: pools.stamp,
            search_slice: Duration::from_millis(SEARCH_SLICE_MS),
        })
    }

    /// Point `repository_diff` at the nonce-bound serve-record file the parent will read. Set once,
    /// in `serve_stdio`, before the request loop starts.
    pub fn set_serve_record(&mut self, path: PathBuf) {
        self.serve_record = Some(path);
    }

    /// Append one serve-record line (JSON) to the side-channel file, best-effort. A write failure is
    /// swallowed: the review continues and the gate fails closed on the missing record rather than
    /// crashing the evidence server mid-turn.
    fn append_serve_record(&self, record: &Value) {
        let Some(path) = &self.serve_record else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{record}");
        }
    }

    /// Dispatch a call whose receipt clock starts now, committing it as a written response would.
    /// Convenience for tests and any caller that is not measuring against Codex's client-side
    /// timer.
    ///
    /// The commit is part of the convenience: in production it belongs to `serve_requests`, which
    /// applies it only once the bytes are written (issue #197). A test driving `Core` directly
    /// still has to leave the same state behind, or the next call would inherit staged effects that
    /// never landed. Tests that need the uncommitted half drive
    /// [`Core::call_with_receipt`] and [`Core::rollback_pending`] themselves.
    #[cfg(test)]
    pub fn call(&mut self, name: &str, arguments: &Value) -> Result<Value, EvidenceError> {
        let result = self.call_with_receipt(name, arguments, Instant::now());
        if result.is_ok() {
            self.commit_pending();
        }
        result
    }

    /// Dispatch a call, measuring the read watchdog's budget from `received_at` — the instant the
    /// request was read off the wire, *before* any wait in the dispatch channel (issue #61, finding
    /// f1). The transport threads the true receipt through so a queued read cannot be handed a fresh
    /// budget after Codex's 30s timer has already been running.
    pub fn call_with_receipt(
        &mut self,
        name: &str,
        arguments: &Value,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let result = self.dispatch_with_receipt(name, arguments, received_at);
        if let Err(error) = &result {
            // A refused call is recorded, and whatever it staged is discarded: an in-band error is
            // not written as a response page, so nothing it set up may survive (issue #197).
            if error.code == "limit_exceeded" {
                // Recorded immediately rather than staged. A refusal has no response page to
                // commit, and it is precisely the turn that ran out of budget whose evidence the
                // parent needs — a rationed turn is otherwise indistinguishable from a reviewer
                // that gave up on the merits, because `reviewer_blocked` comes only from the
                // reviewer's own verdict. Carries no `op`, so the floor aggregate ignores it.
                self.append_serve_record(&json!({"refused": error.code}));
            }
            self.rollback_pending();
        }
        result
    }

    fn dispatch_with_receipt(
        &mut self,
        name: &str,
        arguments: &Value,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        // Nothing may be in flight when a call begins: every caller either commits or rolls back.
        // A leftover means a path missed that, and inheriting it would apply one page's effects to
        // another, so discard it rather than build on it.
        debug_assert!(self.pending.is_none(), "a staged commit outlived its call");
        self.rollback_pending();
        if self.cancel.load(Ordering::Acquire) {
            return Err(EvidenceError::new(
                "cancelled",
                "the evidence operation was cancelled or its parent transport closed",
            ));
        }
        // This request's budget is already gone before any work starts — it waited behind a slower
        // one for longer than the client will wait for an answer. Refuse now, fast and in-band,
        // rather than spending the loop on a result the client has abandoned and making the *next*
        // request late too. Deliberately ahead of the call counter: a request that did no work
        // should not consume the caller's request budget as well as its own (#71).
        if remaining_budget(received_at).is_zero() {
            return Err(EvidenceError::new(
                "request_expired",
                format!(
                    "the request waited longer than the {REQUEST_BUDGET_MS}ms evidence request \
                     budget before it could be dispatched; retry it. The evidence service answers \
                     one call at a time, so calls issued concurrently queue behind each other"
                ),
            ));
        }
        self.calls = self
            .calls
            .checked_add(1)
            .ok_or_else(|| EvidenceError::new("limit_exceeded", "request counter overflow"))?;
        if self.calls > self.bundle.limits.max_calls {
            return Err(EvidenceError::new(
                "limit_exceeded",
                "evidence request budget exhausted",
            ));
        }
        let args = arguments.as_object().ok_or_else(|| {
            EvidenceError::new("invalid_arguments", "arguments must be an object")
        })?;
        self.request = args
            .iter()
            .filter(|(key, _)| !PAGE_ARGUMENTS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let result = match name {
            "repository_scope" => {
                require_only(args, &[])?;
                self.scope(received_at)
            }
            "repository_list" => {
                require_only(args, &["path", "cursor", "limit"])?;
                self.list(args, received_at)
            }
            "repository_search" => {
                require_only(args, &["query", "path", "cursor", "limit"])?;
                self.search(args, received_at)
            }
            "repository_read" => {
                require_only(args, &["path", "start_line", "line_count"])?;
                self.read(args, received_at)
            }
            "repository_change" => {
                require_only(args, &["cursor", "limit_bytes"])?;
                self.change(args)
            }
            "repository_history" => {
                require_only(args, &["path", "before", "cursor", "limit"])?;
                self.history(args, received_at)
            }
            "repository_revision" => {
                require_only(args, &["id", "path", "cursor", "limit_bytes"])?;
                self.revision(args, received_at)
            }
            "repository_diff" => {
                require_only(args, &["base", "head", "path", "cursor", "limit_bytes"])?;
                self.diff(args, received_at)
            }
            _ => Err(EvidenceError::new(
                "unknown_tool",
                format!("unknown evidence tool '{name}'"),
            )),
        }?;
        let bytes = serde_json::to_vec(&result)
            .map_err(|e| EvidenceError::new("internal", format!("cannot encode result: {e}")))?
            .len() as u64;
        if bytes > self.bundle.limits.max_response_bytes as u64 {
            return Err(EvidenceError::new(
                "limit_exceeded",
                "evidence response exceeded the configured byte cap",
            ));
        }
        // Checked, not committed. `returned_bytes` used to be assigned before this comparison, so a
        // page refused here left the counter permanently over budget and every retry of it failed
        // too — which is why a reviewer that lost one page had to abandon the whole walk and start
        // again from byte 0 (issue #197, review round 1 f3). The charge now rides on the pending
        // commit and lands only once the response is written.
        let prospective = self
            .returned_bytes
            .checked_add(bytes)
            .ok_or_else(|| EvidenceError::new("limit_exceeded", "byte counter overflow"))?;
        if prospective > self.bundle.limits.max_total_bytes {
            return Err(EvidenceError::new(
                "limit_exceeded",
                "cumulative evidence byte budget exhausted",
            ));
        }
        self.pending
            .get_or_insert_with(PendingCommit::default)
            .bytes = bytes;
        Ok(result)
    }

    /// Apply the call in flight: charge its bytes, retire a finished operation, and append its
    /// serve-record. Called by `serve_requests` once the response bytes are on the wire.
    pub fn commit_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.returned_bytes = self.returned_bytes.saturating_add(pending.bytes);
        if let Some(op) = pending.op_finished {
            if pending.op_stored.as_deref() == Some(op.as_str()) {
                // One page, so no cursor exists that could ask for it again.
                self.ops.remove(&op);
            } else {
                self.finished_ops.retain(|kept| *kept != op);
                self.finished_ops.push_back(op);
                if self.finished_ops.len() > FINISHED_OPS_KEPT {
                    if let Some(oldest) = self.finished_ops.pop_front() {
                        self.ops.remove(&oldest);
                    }
                }
            }
        }
        if let Some(record) = pending.serve_record {
            self.append_serve_record(&record);
        }
    }

    /// Discard the call in flight: restore the cursor it consumed, drop what it minted, charge
    /// nothing, and write no serve-record. Called by `serve_requests` on every path that does not
    /// write the response — MCP cancellation, the `response_too_large` replacement, a write error —
    /// and after an in-band error, so a refused page can simply be retried at the same offset.
    ///
    /// The call itself still counted against `max_calls`: the work was done, and a reviewer that
    /// retries must not be able to loop for free.
    pub fn rollback_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if let Some(token) = pending.cursor_stored {
            self.cursors.remove(&token);
        }
        if let Some(op) = pending.op_stored {
            self.ops.remove(&op);
        }
        if let Some((token, page)) = pending.cursor_taken {
            self.cursors.insert(token, page);
        }
    }

    fn stage(&mut self) -> &mut PendingCommit {
        self.pending.get_or_insert_with(PendingCommit::default)
    }

    fn scope(&mut self, received_at: Instant) -> Result<Value, EvidenceError> {
        let observed = self.current_stamp(received_at)?;
        let (drifted, reason) =
            crate::evidence::compare_drift(&self.bundle.initial_stamp, &observed);
        // Which file set the recursive scans cover, in words. Without it a reviewer that searches
        // for a vendored symbol, finds nothing, and concludes the code does not exist has no way
        // to know it was looking at a smaller tree than it thought. Taken from the scan that
        // actually ran, since a Git bundle with no Git binary falls back to the walk.
        let scan_scope = self
            .observed_method
            .unwrap_or(match self.bundle.vcs {
                VcsKind::Git => StampMethod::Git,
                VcsKind::Perforce => StampMethod::Filesystem,
            })
            .scan_scope();
        Ok(json!({
            "schema_version": self.bundle.schema_version,
            "nonce": self.bundle.nonce,
            "root": self.root.to_string_lossy(),
            "vcs": self.bundle.vcs,
            "change_label": self.bundle.change_label,
            "status_summary": self.bundle.status_summary,
            "limits": self.bundle.limits,
            "excluded_directory_names": [".git", ".hg", ".svn", "target", "dist"],
            "initial_stamp": self.bundle.initial_stamp.sha256(),
            "current_stamp": observed.sha256(),
            "drifted": drifted,
            "drift_unavailable": reason,
            "scan_scope": scan_scope,
            "complete": true,
            "truncated": false,
            "cursor": Value::Null,
        }))
    }

    fn list(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit",
            self.bundle.limits.default_entries,
            self.bundle.limits.max_entries,
        )?;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_list", &cursor)?;
            return self.cursor_page("repository_list", &cursor, limit, "entries");
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        // The whole enumeration — resolve, `read_dir`, and a `symlink_metadata` per child — is
        // blocking filesystem I/O on a single-threaded loop, and before #71 it carried no bound at
        // all: not even the cooperative check the search walk had. One contended entry could hold
        // the loop until the client abandoned the call it was serving *and* the next one. It now
        // runs on a watchdog-bounded worker owning only clones, exactly like a read.
        let root = self.root.clone();
        let max_path_bytes = self.bundle.limits.max_path_bytes as usize;
        let max_files = self.bundle.limits.max_files as usize;
        let raw = path.clone();
        let (mut entries, complete) = run_bounded_walk(
            self.walk_watchdog,
            &format!("list '{path}'"),
            received_at,
            move || {
                let dir = resolve_existing_bounded(&root, max_path_bytes, &raw, true)
                    .map_err(ReadFailure::into_evidence)?;
                let mut entries = Vec::new();
                for entry in fs::read_dir(&dir).map_err(|e| {
                    EvidenceError::new("read_failed", format!("cannot list '{raw}': {e}"))
                })? {
                    let entry =
                        entry.map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
                    let name = entry.file_name();
                    if excluded_name(&name) {
                        continue;
                    }
                    let child = entry.path();
                    let meta = fs::symlink_metadata(&child)
                        .map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
                    let kind = if metadata_is_reparse(&meta) {
                        "link"
                    } else if meta.is_dir() {
                        "directory"
                    } else if meta.is_file() {
                        "file"
                    } else {
                        "other"
                    };
                    let relative = relative_slash(&root, &child)?;
                    entries.push(json!({"path": relative, "type": kind, "bytes": meta.len()}));
                    // As in `walk_files`: a directory bigger than the budget is truncated with the
                    // completeness flag cleared, not refused.
                    if entries.len() >= max_files {
                        return Ok((entries, false));
                    }
                }
                Ok((entries, true))
            },
        )?;
        entries.sort_by_key(value_path);
        self.first_page("repository_list", entries, limit, "entries", complete)
    }

    fn search(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit",
            self.bundle.limits.default_matches,
            self.bundle.limits.max_matches,
        )?;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_search", &cursor)?;
            return self.cursor_page("repository_search", &cursor, limit, "matches");
        }
        let query = required_string(args, "query")?;
        if query.is_empty() || query.len() > self.bundle.limits.max_query_bytes as usize {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "query is empty or too long",
            ));
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        // The search answers by `stop_at` with whatever it has (issue #151): the walk and the scan
        // both stop there and report what they did not cover, instead of running on into the hard
        // deadline and losing everything to an error.
        let stop_at = search_stop_at(received_at, Instant::now(), self.search_slice);
        if received_at.elapsed() >= Duration::from_millis(REQUEST_BUDGET_MS - SEARCH_RESERVE_MS) {
            return Err(EvidenceError::new(
                "deadline_exceeded",
                format!(
                    "this search waited {}s behind concurrent evidence calls and has no time left \
                     to run; the evidence service answers one call at a time, so issue searches \
                     one after another (or narrow 'path') rather than many at once",
                    received_at.elapsed().as_secs()
                ),
            ));
        }
        // Base resolution and the tree walk run together on a bounded worker (#71); the per-file
        // reads below go through the same watchdog as `repository_read` (#61). Every stage of this
        // operation now derives its wait from the one request budget.
        let (files, walk_complete) = self.resolve_and_walk(&path, received_at, stop_at)?;
        // Each per-file read is bounded by the slice rather than the whole request budget: the read
        // watchdog measures its remaining budget from a receipt, and this is the receipt whose
        // budget ends at `stop_at` -- never later than the real one, since `stop_at` is inside it.
        let read_receipt = stop_at
            .checked_sub(Duration::from_millis(REQUEST_BUDGET_MS))
            .unwrap_or(received_at);
        let listed = files.len();
        let mut searched = 0usize;
        let mut time_limited = Instant::now() >= stop_at;
        let mut matches = Vec::new();
        let mut source_complete = walk_complete;
        for file in files {
            if self.cancel.load(Ordering::Acquire) {
                return Err(EvidenceError::new(
                    "cancelled",
                    "evidence search was cancelled",
                ));
            }
            if Instant::now() >= stop_at {
                time_limited = true;
                source_complete = false;
                break;
            }
            searched += 1;
            let bytes = match run_bounded_read(
                self.read_watchdog,
                ReadJob {
                    target: ReadTarget::Resolved(file.clone()),
                    root: self.root.clone(),
                    max_path_bytes: self.bundle.limits.max_path_bytes as usize,
                    max_file_bytes: self.bundle.limits.max_file_bytes as usize,
                    window: None,
                },
                read_receipt,
            ) {
                Ok(ReadOutput {
                    content: ReadContent::Whole(bytes),
                    ..
                }) => bytes,
                Ok(_) | Err(_) => {
                    source_complete = false;
                    // A read cut off by the slice is the slice ending, whichever file it was on.
                    time_limited |= Instant::now() >= stop_at;
                    continue;
                }
            };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                if line.contains(&query) {
                    let excerpt = cap_chars(line, self.bundle.limits.max_line_bytes as usize);
                    matches.push(json!({
                        "path": relative_slash(&self.root, &file)?,
                        "line": index + 1,
                        "excerpt": excerpt,
                    }));
                    if matches.len() >= self.bundle.limits.max_matches as usize {
                        source_complete = false;
                        break;
                    }
                }
            }
            if matches.len() >= self.bundle.limits.max_matches as usize {
                break;
            }
        }
        let mut page = self.first_page(
            "repository_search",
            matches,
            limit,
            "matches",
            source_complete,
        )?;
        // What the scan covered, so a `complete: false` says *why*: a time-limited search can be
        // continued by narrowing `path`, which a match-capped one does not need.
        if let Some(object) = page.as_object_mut() {
            object.insert("files_searched".into(), json!(searched));
            object.insert("files_unsearched".into(), json!(listed - searched));
            object.insert("listing_complete".into(), json!(walk_complete));
            object.insert("time_limited".into(), json!(time_limited));
        }
        Ok(page)
    }

    fn read(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let path = required_string(args, "path")?;
        let start_line = positive_arg(args, "start_line", 1, u32::MAX)? as usize;
        let line_count = positive_arg(
            args,
            "line_count",
            self.bundle.limits.default_lines,
            self.bundle.limits.max_lines,
        )? as usize;
        // The blocking file I/O — resolve, is_file, open, verify, stat, read — runs on a
        // watchdog-bounded worker so a contended file cannot stall the request loop past the read
        // budget. The drift stamp is computed afterward on the main thread (below), preserving the
        // original content-errors-before-stamp order (code-review finding f3).
        let output = run_bounded_read(
            self.read_watchdog,
            ReadJob {
                target: ReadTarget::Raw(path.clone()),
                root: self.root.clone(),
                max_path_bytes: self.bundle.limits.max_path_bytes as usize,
                max_file_bytes: self.bundle.limits.max_file_bytes as usize,
                window: Some(LineWindow {
                    start_line,
                    line_count,
                    max_line_bytes: self.bundle.limits.max_line_bytes as usize,
                }),
            },
            received_at,
        )?;
        // A file within the per-file cap is read and judged whole. One over it was scanned only
        // through the requested window (issue #190), so its digest and line count are null unless
        // that scan reached the end of the file.
        let (bytes, sha256, total_lines, window, begin, reached_end) = match &output.content {
            ReadContent::Whole(bytes) => {
                if bytes.contains(&0) {
                    return Err(EvidenceError::new("binary", format!("'{path}' is binary")));
                }
                let text = std::str::from_utf8(bytes).map_err(|_| {
                    EvidenceError::new("non_utf8", format!("'{path}' is not UTF-8"))
                })?;
                let all: Vec<&str> = text.lines().collect();
                let begin = start_line.saturating_sub(1).min(all.len());
                let end = begin.saturating_add(line_count).min(all.len());
                let fingerprint = crate::digest::Fingerprint::of(bytes).ok_or_else(|| {
                    EvidenceError::new("digest_unavailable", "SHA-256 is unavailable")
                })?;
                (
                    bytes.len() as u64,
                    Some(fingerprint.sha256),
                    Some(all.len()),
                    all[begin..end].to_vec(),
                    begin,
                    end == all.len(),
                )
            }
            ReadContent::Window(scanned) => (
                scanned.bytes,
                scanned.sha256.clone(),
                scanned.total_lines,
                scanned.lines.iter().map(String::as_str).collect(),
                start_line - 1,
                scanned.reached_end,
            ),
        };
        // Cap the returned window by the served-page ceiling's encoded size when one is set, so a
        // large file read is not truncated/diverted by a capped MCP client (issue #114, f2). The
        // `complete`/`truncated` fields below already report a short window, which the reviewer
        // continues from with `start_line`; no cursor is added (repository_read has none).
        let shown = match self.bundle.page_bytes_ceiling {
            Some(ceiling) => encoded_line_window_end(&window, 0, window.len(), ceiling as usize),
            None => window.len(),
        };
        let mut lines = Vec::with_capacity(shown);
        // Set when a single line's own encoded size exceeds the ceiling. `encoded_line_window_end`
        // always yields at least one line to guarantee progress, so a lone quote-heavy line (under
        // the raw `max_line_bytes` cap but over the ceiling once escaped) would otherwise be served
        // whole and diverted by a capped MCP client. Truncate that one line's text to fit and flag
        // the window truncated, so the reviewer sees most of it and knows it was cut, rather than
        // losing the whole read (issue #114). Every other line already fits — the window's total
        // encoded size is bounded, so no line but a forced oversized first can be cut here.
        let mut line_truncated = false;
        for (offset, line) in window[..shown].iter().enumerate() {
            if line.len() > self.bundle.limits.max_line_bytes as usize {
                return Err(EvidenceError::new(
                    "line_too_long",
                    format!("'{path}' contains a line over the configured cap"),
                ));
            }
            let text: &str = match self.bundle.page_bytes_ceiling {
                Some(ceiling) => {
                    let cut = encoded_bounded_end(line, 0, line.len(), ceiling as usize);
                    if cut < line.len() {
                        line_truncated = true;
                    }
                    &line[..cut]
                }
                None => line,
            };
            lines.push(json!({"line": begin + offset + 1, "text": text}));
        }
        let complete = reached_end && shown == window.len() && !line_truncated;
        // Only after the content is known good do we compute the (cached) drift stamp. The walk is
        // watchdog-bounded (below) so a first read whose stamp stalls still cannot hang the loop.
        // The reason travels with the verdict here as well as in `repository_scope`, because scope
        // is recommended to the reviewer rather than required and a bare null explains nothing.
        let (drifted, drift_unavailable) = self.drift(received_at)?;
        Ok(json!({
            "path": relative_slash(&self.root, &output.resolved)?,
            "bytes": bytes,
            "sha256": sha256,
            "total_lines": total_lines,
            "lines": lines,
            "complete": complete,
            "truncated": !complete,
            "cursor": Value::Null,
            "drifted": drifted,
            "drift_unavailable": drift_unavailable,
        }))
    }

    /// This turn's drift verdict as the wire carries it: `(drifted, reason)`, where a null verdict
    /// always has a reason beside it.
    fn drift(&mut self, received_at: Instant) -> Result<(Value, Value), EvidenceError> {
        let observed = self.current_stamp(received_at)?;
        let (drifted, reason) =
            crate::evidence::compare_drift(&self.bundle.initial_stamp, &observed);
        Ok((
            drifted.map(Value::from).unwrap_or(Value::Null),
            reason.map(Value::from).unwrap_or(Value::Null),
        ))
    }

    fn current_stamp(&mut self, received_at: Instant) -> Result<Drift, EvidenceError> {
        if let Some(stamp) = &self.observed_stamp {
            return Ok(stamp.clone());
        }
        // The drift-stamp walk runs under the watchdog so a stalled `read_dir`/`symlink_metadata`
        // cannot hang the request loop (#61 finding f4). It bounds the walk for both `read` and
        // `scope`, and stays on the *read* pool: `read` computes it inline, so moving it to the
        // small walk pool would let two stalled walks refuse every first read of a turn.
        // `list`/search-base `walk_files` are no longer the exception here -- they are bounded on
        // their own pool as of #71. Since #86 the Git enumeration that precedes it runs on the
        // child pool instead, sequentially, so neither stage waits on the other's pool.
        let (current_stamp, method) = observe_drift(
            &self.root,
            &self.bundle.limits,
            self.bundle.vcs,
            &self.cancel,
            received_at,
            self.child_watchdog,
            self.stamp_watchdog,
        )?;
        self.observed_stamp = Some(current_stamp.clone());
        self.observed_method = Some(method);
        Ok(current_stamp)
    }

    /// End offset for a text page: the requested raw byte `limit` from `start`, on a UTF-8 boundary,
    /// tightened further so the JSON-escaped content fits the bundle's served-page ceiling when one
    /// is set. The reviewer's MCP client caps the *serialized* tool result, not the raw text (issue
    /// #114), so an escape-heavy diff (quotes, backslashes, control bytes) must be paged against its
    /// encoded size, not its byte length. The request is never rejected — a large `limit_bytes` is
    /// just served in more, smaller slices, each with a continuation cursor. Bundles without a
    /// ceiling are bounded only by the requested limit.
    fn page_end(&self, text: &str, start: usize, limit: usize) -> usize {
        let hard = utf8_end(text, start.saturating_add(limit).min(text.len()));
        let hard = match self.bundle.page_bytes_ceiling {
            Some(ceiling) => encoded_bounded_end(text, start, hard, ceiling as usize),
            None => hard,
        };
        // And never more than the transport will actually send. `max_response_bytes` is checked
        // twice: by `Core` against the serialized result, and by `serve_requests` against the whole
        // JSON-RPC envelope, which *replaces* an oversized response with `response_too_large` after
        // `handle` has returned. Without this bound a reviewer that asks for a 192 KiB page of
        // escape-heavy diff gets refused for asking a legal question, and before issue #197 that
        // also destroyed its cursor chain. Binds only when escaping pushes a page past the cap,
        // because `max_change_bytes` (192 KiB) already sits below `max_response_bytes` (256 KiB).
        encoded_bounded_end(text, start, hard, self.envelope_page_budget())
    }

    /// Encoded bytes a single text page may occupy, so the whole JSON-RPC envelope around it stays
    /// under `max_response_bytes`.
    fn envelope_page_budget(&self) -> usize {
        (self.bundle.limits.max_response_bytes as usize).saturating_sub(ENVELOPE_RESERVE)
    }

    fn change(&mut self, args: &serde_json::Map<String, Value>) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit_bytes",
            self.bundle.limits.default_change_bytes,
            self.bundle.limits.max_change_bytes,
        )? as usize;
        let offset = if let Some(cursor) = optional_string(args, "cursor")? {
            return self.change_cursor(&cursor, limit);
        } else {
            0
        };
        self.change_page(offset, limit)
    }

    fn history(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        if self.bundle.vcs != VcsKind::Git {
            return self.perforce_history(args, received_at);
        }
        let limit = limit_arg(
            args,
            "limit",
            self.bundle.limits.default_history,
            self.bundle.limits.max_history,
        )?;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_history", &cursor)?;
            return self.cursor_page("repository_history", &cursor, limit, "commits");
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        if !path.is_empty() {
            self.validate_relative(&path)?;
        }
        let before = optional_string(args, "before")?.unwrap_or_default();
        if !before.is_empty() && !valid_object_id(&before) {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "before must be a full Git object id",
            ));
        }
        // The Git child runs on a bounded worker: the request loop must stay free even if the
        // process cannot be reaped (round-2 finding f2).
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let (commits, source_complete) =
            run_bounded_walk(self.child_watchdog, "git history", received_at, move || {
                super::git::history(&root, &path, &before, &limits, &cancel, received_at)
            })?;
        self.first_page(
            "repository_history",
            commits,
            limit,
            "commits",
            source_complete,
        )
    }

    fn revision(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        if self.bundle.vcs != VcsKind::Git {
            return self.perforce_revision(args, received_at);
        }
        let limit = limit_arg(
            args,
            "limit_bytes",
            self.bundle.limits.default_change_bytes,
            self.bundle.limits.max_change_bytes,
        )? as usize;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_revision", &cursor)?;
            return self.text_cursor("repository_revision", &cursor, limit, "content");
        }
        let id = required_string(args, "id")?;
        if !valid_object_id(&id) {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "id must be a full Git object id",
            ));
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        if !path.is_empty() {
            self.validate_relative(&path)?;
        }
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let text = run_bounded_walk(
            self.child_watchdog,
            "git revision",
            received_at,
            move || super::git::revision(&root, &id, &path, &limits, &cancel, received_at),
        )?;
        self.first_text_page("repository_revision", text, limit, "content")
    }

    /// Diff the live working tree (or a commit range) against a base, on demand (retire-capture-modes
    /// mechanism 1). Replaces the pre-rendered `repository_change` blob: the change under review is
    /// derived live here rather than captured before the turn.
    fn diff(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        if self.bundle.vcs != VcsKind::Git {
            return self.perforce_diff(args, received_at);
        }
        let limit = limit_arg(
            args,
            "limit_bytes",
            self.bundle.limits.default_change_bytes,
            self.bundle.limits.max_change_bytes,
        )? as usize;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_diff", &cursor)?;
            return self.diff_cursor(&cursor, limit);
        }
        let base = optional_string(args, "base")?.unwrap_or_else(|| "branch-base".to_string());
        let head = optional_string(args, "head")?.unwrap_or_else(|| "worktree".to_string());
        let base_ep = DiffEndpoint::parse_base(&base)?;
        let head_ep = DiffEndpoint::parse_head(&head)?;
        let path = optional_string(args, "path")?.unwrap_or_default();
        if !path.is_empty() {
            self.validate_relative(&path)?;
        }
        // The canonical diff — the one a formal approval must be served (mechanism 4) — is the whole
        // working tree against the branch's fork point, unnarrowed. Anything else is exploratory.
        let canonical = matches!(base_ep, DiffEndpoint::BranchBase)
            && matches!(head_ep, DiffEndpoint::Worktree)
            && path.is_empty();
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let staging = self.bundle.staging();
        let hook = self.bundle.capture_hook.clone();
        let cancel = Arc::clone(&self.cancel);
        let composed = run_bounded_walk(self.child_watchdog, "git diff", received_at, move || {
            compose_diff(
                &root,
                &base_ep,
                &head_ep,
                &path,
                staging,
                hook.as_ref(),
                &limits,
                &cancel,
                received_at,
            )
        })?;
        self.first_diff_page(canonical, composed, limit)
    }

    /// The Perforce access the history, revision and diff tools run with, or why they cannot.
    fn perforce_access(&self) -> Result<super::PerforceAccess, EvidenceError> {
        self.bundle.perforce.clone().ok_or_else(|| {
            EvidenceError::new(
                "provider_unavailable",
                "the Perforce workspace for this working root could not be resolved when the                  review started, so Perforce history, revisions and diffs are unavailable this turn",
            )
        })
    }

    /// `repository_history` on Perforce (issue #183): submitted changelists, newest first.
    fn perforce_history(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit",
            self.bundle.limits.default_history,
            self.bundle.limits.max_history,
        )?;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_history", &cursor)?;
            return self.cursor_page("repository_history", &cursor, limit, "commits");
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        if !path.is_empty() {
            self.validate_relative(&path)?;
        }
        let before = optional_string(args, "before")?
            .map(|b| super::perforce::changelist(&b, "before"))
            .transpose()?;
        let access = self.perforce_access()?;
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let (changes, source_complete) =
            run_bounded_walk(self.child_watchdog, "p4 changes", received_at, move || {
                super::perforce::history(
                    &root,
                    &access,
                    &path,
                    before,
                    &limits,
                    &cancel,
                    received_at,
                )
            })?;
        self.first_page(
            "repository_history",
            changes,
            limit,
            "commits",
            source_complete,
        )
    }

    /// `repository_revision` on Perforce (issue #183): a changelist described, or one file's content
    /// as of a changelist.
    fn perforce_revision(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit_bytes",
            self.bundle.limits.default_change_bytes,
            self.bundle.limits.max_change_bytes,
        )? as usize;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_revision", &cursor)?;
            return self.text_cursor("repository_revision", &cursor, limit, "content");
        }
        let change = super::perforce::changelist(&required_string(args, "id")?, "id")?;
        let path = optional_string(args, "path")?.unwrap_or_default();
        if !path.is_empty() {
            self.validate_relative(&path)?;
        }
        let access = self.perforce_access()?;
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let text = run_bounded_walk(self.child_watchdog, "p4 revision", received_at, move || {
            super::perforce::revision(&root, &access, change, &path, &limits, &cancel, received_at)
        })?;
        self.first_text_page("repository_revision", text, limit, "content")
    }

    /// `repository_diff` on Perforce (issue #183): exploratory only. The change under review is
    /// `repository_change`, so this records no serve-record and never counts as the canonical diff.
    fn perforce_diff(
        &mut self,
        args: &serde_json::Map<String, Value>,
        received_at: Instant,
    ) -> Result<Value, EvidenceError> {
        let limit = limit_arg(
            args,
            "limit_bytes",
            self.bundle.limits.default_change_bytes,
            self.bundle.limits.max_change_bytes,
        )? as usize;
        if let Some(cursor) = optional_string(args, "cursor")? {
            self.check_continuation("repository_diff", &cursor)?;
            return self.text_cursor("repository_diff", &cursor, limit, "diff");
        }
        let path = optional_string(args, "path")?.unwrap_or_default();
        let base = optional_string(args, "base")?;
        let (Some(base), false) = (base, path.is_empty()) else {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "on Perforce, repository_diff needs a path and a base changelist number (head is a                  changelist number or 'worktree', the default); the change under review is                  repository_change",
            ));
        };
        self.validate_relative(&path)?;
        let base = super::perforce::changelist(&base, "base")?;
        let head = match optional_string(args, "head")?.as_deref() {
            None | Some("worktree") => None,
            Some(head) => Some(super::perforce::changelist(head, "head")?),
        };
        let access = self.perforce_access()?;
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let text = run_bounded_walk(self.child_watchdog, "p4 diff", received_at, move || {
            super::perforce::diff(
                &root,
                &access,
                &path,
                base,
                head,
                &limits,
                &cancel,
                received_at,
            )
        })?;
        self.first_text_page("repository_diff", text, limit, "diff")
    }

    /// First page of a `repository_diff`, recording the serve-record the parent's `captured:` line
    /// and gate read (mechanism 3). A new operation id is minted here and carried in the cursor so
    /// every follow-up page records under the same operation; `terminal` says whether this page was
    /// the last, which is what lets the gate require the canonical diff was paged to its end (f1).
    fn first_diff_page(
        &mut self,
        canonical: bool,
        composed: ComposedDiff,
        limit: usize,
    ) -> Result<Value, EvidenceError> {
        // `launch` is what keeps this unique against a repair child that reuses the review nonce
        // and restarts its call counter (issue #200).
        let op = format!("{}-diff-{}-{}", self.bundle.nonce, self.launch, self.calls);
        // A content digest of the *whole* composed diff (which begins with the resolved-base header,
        // so the base is inside it) identifies this canonical change exactly. The approval gate uses
        // it to tell a benign repeat pull of one unchanged change from a mid-review re-pull of a
        // *drifted* one: same digest is the same change, and numstat counts alone cannot prove that
        // (two different edits can share a files/±line tally). Digested here, before paging, so every
        // page of this operation is anchored to the same identity (issue #121 review f1/f2).
        let digest = crate::digest::Fingerprint::of(composed.text.as_bytes()).map(|f| f.sha256);
        // A fresh pull of an unchanged tree shares the text already held for an equal-digest
        // operation rather than allocating a second copy of it. Repeated pulls are exactly what
        // issue #197 is about, so the usual case for this is the one that used to cost most. Only
        // the `Arc` is shared: op ids stay distinct, so `aggregate_serve_records` still groups and
        // digest-checks each pull separately (review round 3 f7, confirmed round 4).
        let text: Arc<str> = digest
            .as_ref()
            .and_then(|d| {
                self.ops
                    .values()
                    .find(|existing| existing.digest.as_deref() == Some(d.as_str()))
                    .map(|existing| Arc::clone(&existing.text))
            })
            .unwrap_or_else(|| Arc::from(composed.text.as_str()));
        let end = self.page_end(&text, 0, limit);
        let content = text[..end].to_string();
        let terminal = end >= text.len();
        self.ops.insert(
            op.clone(),
            DiffOp {
                text,
                canonical,
                complete: composed.complete,
                digest: digest.clone(),
            },
        );
        let cursor = if terminal {
            None
        } else {
            Some(self.store_cursor(
                "repository_diff",
                vec![json!({"offset": end, "op": op})],
                0,
                true,
            ))
        };
        let staged = self.stage();
        staged.op_stored = Some(op.clone());
        // A one-page pull is born finished: drop the operation when this page commits, since no
        // cursor can ask for it again.
        staged.op_finished = terminal.then(|| op.clone());
        staged.serve_record = Some(json!({
            "op": op,
            "canonical": canonical,
            "complete": composed.complete,
            "terminal": terminal,
            "digest": digest,
            "base": composed.base_token,
            "base_source": composed.base_source,
            "files": composed.files,
            "insertions": composed.insertions,
            "deletions": composed.deletions,
            "untracked": composed.untracked_files,
        }));
        Ok(text_result("diff", content, end, cursor))
    }

    /// A continuation page of a `repository_diff`, recording under the operation id carried in the
    /// cursor. Its `terminal` flag closing an operation is what the gate reads as "the reviewer was
    /// served the whole canonical diff."
    fn diff_cursor(&mut self, token: &str, limit: usize) -> Result<Value, EvidenceError> {
        let state = self.take_cursor(token, "repository_diff")?;
        let item = state
            .values
            .first()
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed diff cursor"))?;
        let offset = item
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed diff cursor"))?
            as usize;
        let op = item
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed diff cursor"))?
            .to_string();
        // The text, and the identity this chain records, live on the operation rather than in every
        // cursor (issue #197). An operation missing here means its chain was already retired.
        let diff_op = self.ops.get(&op).ok_or_else(|| {
            EvidenceError::new(
                "invalid_cursor",
                "the diff this cursor continues is no longer held; call repository_diff again \
                 without a cursor to start it over",
            )
        })?;
        let text = Arc::clone(&diff_op.text);
        let canonical = diff_op.canonical;
        let complete = diff_op.complete;
        let end = self.page_end(&text, offset, limit);
        let content = text[offset..end].to_string();
        let terminal = end >= text.len();
        let cursor = if terminal {
            None
        } else {
            Some(self.store_cursor(
                "repository_diff",
                vec![json!({"offset": end, "op": op})],
                0,
                true,
            ))
        };
        let staged = self.stage();
        staged.op_finished = terminal.then(|| op.clone());
        staged.serve_record = Some(json!({
            "op": op,
            "canonical": canonical,
            "complete": complete,
            "terminal": terminal,
            "continuation": true,
        }));
        Ok(text_result("diff", content, end, cursor))
    }

    /// Resolve the search base and walk it, all on one watchdog-bounded worker.
    ///
    /// Both halves are blocking filesystem I/O that the cooperative `deadline()` cannot interrupt:
    /// it fires *between* directories, so a `symlink_metadata`, `canonicalize` or `read_dir` that
    /// blocks inside one holds the request loop indefinitely. #61 bounded the per-file reads this
    /// walk performs and recorded the walk itself as the deferred sibling; #71 is that follow-up.
    fn resolve_and_walk(
        &self,
        path: &str,
        received_at: Instant,
        stop_at: Instant,
    ) -> Result<(Vec<PathBuf>, bool), EvidenceError> {
        let root = self.root.clone();
        let limits = self.bundle.limits.clone();
        let cancel = Arc::clone(&self.cancel);
        let max_path_bytes = self.bundle.limits.max_path_bytes as usize;
        let raw = path.to_string();
        // Resolve first, in its own bounded worker, because an explicitly named file is answerable
        // without any enumeration at all -- and must be, or the documented contract ("naming a
        // file searches it, ignored or not") would be at the mercy of a Git timeout. A Git-scoped
        // directory search therefore spends two walk workers in sequence, which is what
        // `WALK_WORKER_CAP` is sized for.
        let (base, base_is_file) = {
            let root = root.clone();
            let raw = raw.clone();
            run_bounded_walk(
                self.walk_watchdog,
                &format!("search base '{path}'"),
                received_at,
                move || {
                    let base = resolve_existing_bounded(&root, max_path_bytes, &raw, false)
                        .map_err(ReadFailure::into_evidence)?;
                    // Decided *inside* the worker, and from a classified metadata call rather than
                    // `Path::is_file()`: on the request thread this syscall is unbounded, which
                    // would defeat the watchdog the rest of the search runs under, and `is_file()`
                    // silently turns an error into "not a file".
                    let meta = fs::metadata(&base).map_err(|e| {
                        classify_read_io("read_failed", "cannot stat the search base", &e)
                            .into_evidence()
                    })?;
                    Ok((base, meta.is_file()))
                },
            )?
        };
        // An explicitly named file is searched whether or not Git ignores it: naming a file is the
        // same opt-in as reading it, it cannot cost more than one file, and the alternative would
        // make `repository_search` weaker than `repository_read` for no benefit. Scoping applies to
        // directory bases, where the cost is unbounded and the noise is the problem.
        if base_is_file {
            return Ok((vec![base], true));
        }
        let source = if self.bundle.vcs == VcsKind::Git {
            let root = root.clone();
            let limits = limits.clone();
            let cancel = Arc::clone(&cancel);
            let outcome = run_bounded_walk(
                self.child_watchdog,
                "git ls-files",
                received_at,
                move || {
                    Ok(super::git::reviewable_paths(
                        &root,
                        &limits,
                        &cancel,
                        received_at,
                    ))
                },
            )?;
            match scan_source(outcome) {
                ScanSource::Refused(e) => return Err(e),
                other => other,
            }
        } else {
            ScanSource::Filesystem
        };
        // Git does not descend a submodule boundary for `--others`, so untracked files inside a
        // submodule are not in this list although the filesystem walk would have seen them. A
        // search that never looked at them must not report itself whole: "no matches" is what a
        // reviewer turns into "this code does not exist".
        let (paths, mut complete) = match source {
            ScanSource::Git(paths, complete) => {
                let submodules = paths.iter().any(|p| p == ".gitmodules");
                (Some(paths), complete && !submodules)
            }
            _ => (None, true),
        };
        let walk_root = root.clone();
        let (files, dropped) = run_bounded_walk(
            self.walk_watchdog,
            &format!("search '{path}'"),
            received_at,
            move || {
                let Some(paths) = &paths else {
                    return walk_files(&walk_root, &base, &limits, &cancel, received_at, stop_at)
                        .map(|(files, complete)| (files, !complete));
                };
                let (accepted, dropped) =
                    accept_git_paths(&walk_root, paths, max_path_bytes, &cancel, Some(stop_at))?;
                let files = accepted
                    .into_iter()
                    // A path that vanished between the enumeration and the stat has nothing to read.
                    .filter(|entry| entry.meta.is_some())
                    .map(|entry| entry.path)
                    // `within`, not `Path::starts_with`: the latter compares components
                    // case-sensitively, and these two paths reach here by different routes -- Git's
                    // spelling joined onto the root, against a canonicalised base. On Windows those
                    // can differ in case for the same directory, which would silently return no
                    // matches for a subdirectory search.
                    .filter(|candidate| within(candidate, &base))
                    .collect();
                Ok((files, dropped))
            },
        )?;
        complete = complete && !dropped;
        Ok((files, complete))
    }

    fn validate_relative(&self, raw: &str) -> Result<PathBuf, EvidenceError> {
        validate_relative_path(self.bundle.limits.max_path_bytes as usize, raw)
            .map_err(ReadFailure::into_evidence)
    }
}

/// The blocking walk itself, over owned inputs so it can run on a detached worker that borrows
/// nothing from `Core`.
/// When a search dispatched at `dispatched` must stop: one `slice` of work, but never past the point
/// that leaves `SEARCH_RESERVE_MS` of the request budget (measured from receipt) to answer in.
fn search_stop_at(received_at: Instant, dispatched: Instant, slice: Duration) -> Instant {
    let budget_end =
        received_at + Duration::from_millis(REQUEST_BUDGET_MS.saturating_sub(SEARCH_RESERVE_MS));
    (dispatched + slice).min(budget_end)
}

/// `stop_at` ends the walk early with the files found so far and `complete: false` (issue #151); the
/// hard request deadline still errors, as before.
fn walk_files(
    root: &Path,
    base: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    start: Instant,
    stop_at: Instant,
) -> Result<(Vec<PathBuf>, bool), EvidenceError> {
    {
        if base.is_file() {
            return Ok((vec![base.to_path_buf()], true));
        }
        if !base.is_dir() {
            return Err(EvidenceError::new(
                "not_found",
                "search path does not exist",
            ));
        }
        let mut queue = VecDeque::from([base.to_path_buf()]);
        let mut files: Vec<PathBuf> = Vec::new();
        while let Some(dir) = queue.pop_front() {
            if cancel.load(Ordering::Acquire) {
                return Err(EvidenceError::new(
                    "cancelled",
                    "evidence walk was cancelled",
                ));
            }
            deadline(start, limits)?;
            if Instant::now() >= stop_at {
                files.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
                return Ok((files, false));
            }
            let dir_meta = fs::symlink_metadata(&dir)
                .map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
            if metadata_is_reparse(&dir_meta) {
                continue;
            }
            let dir = fs::canonicalize(&dir)
                .map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
            if !within(&dir, root) {
                return Err(EvidenceError::new(
                    "path_escape",
                    "directory changed to resolve outside the repository root",
                ));
            }
            // Checked per entry, not only per directory: one huge flat directory is enough to spend
            // the slice (review f2 on #151).
            let partial = |mut files: Vec<PathBuf>| {
                files.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
                Ok((files, false))
            };
            let mut children = Vec::new();
            for entry in
                fs::read_dir(&dir).map_err(|e| EvidenceError::new("read_failed", e.to_string()))?
            {
                if Instant::now() >= stop_at {
                    return partial(files);
                }
                let entry = entry.map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
                if excluded_name(&entry.file_name()) {
                    continue;
                }
                children.push(entry.path());
            }
            children.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
            for child in children {
                if Instant::now() >= stop_at {
                    return partial(files);
                }
                let meta = fs::symlink_metadata(&child)
                    .map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
                if metadata_is_reparse(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    queue.push_back(child);
                } else if meta.is_file() {
                    files.push(child);
                    // Truncate rather than refuse: the response already has a completeness flag,
                    // and "the tree was bigger than the budget" and "there is nothing here" must
                    // not be the same answer to a reviewer (issue #86).
                    if files.len() >= limits.max_files as usize {
                        files.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
                        return Ok((files, false));
                    }
                }
            }
        }
        files.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
        Ok((files, true))
    }
}

impl Core {
    fn first_page(
        &mut self,
        operation: &str,
        values: Vec<Value>,
        limit: u32,
        field: &str,
        source_complete: bool,
    ) -> Result<Value, EvidenceError> {
        let take = (limit as usize).min(values.len());
        let page = values[..take].to_vec();
        let cursor = if take < values.len() {
            Some(self.store_cursor(operation, values, take, source_complete))
        } else {
            None
        };
        Ok(page_result(field, page, cursor, source_complete))
    }

    fn cursor_page(
        &mut self,
        operation: &str,
        cursor: &str,
        limit: u32,
        field: &str,
    ) -> Result<Value, EvidenceError> {
        let state = self.take_cursor(cursor, operation)?;
        let start = state.offset;
        let end = start.saturating_add(limit as usize).min(state.values.len());
        let page = state.values[start..end].to_vec();
        let next = if end < state.values.len() {
            Some(self.store_cursor(operation, state.values, end, state.source_complete))
        } else {
            None
        };
        Ok(page_result(field, page, next, state.source_complete))
    }

    fn store_cursor(
        &mut self,
        operation: &str,
        values: Vec<Value>,
        offset: usize,
        source_complete: bool,
    ) -> String {
        self.next_cursor = self.next_cursor.saturating_add(1);
        let token = format!("{}-{:016x}", self.bundle.nonce, self.next_cursor);
        self.cursors.insert(
            token.clone(),
            CursorPage {
                operation: operation.to_string(),
                reusable: operation == "repository_change"
                    || (operation == "repository_diff" && self.bundle.vcs == VcsKind::Git),
                request: self.request.clone(),
                values,
                offset,
                source_complete,
            },
        );
        // Staged here rather than by each caller, so *every* paginated route is transactional by
        // construction — not only `repository_diff` (review f1). A page whose response is never
        // written leaves no successor behind, whatever tool produced it. Each route stores at most
        // one cursor per call, so one slot is enough.
        self.stage().cursor_stored = Some(token.clone());
        token
    }

    /// Accept a continuation that repeats the arguments its walk began with, and refuse one that
    /// changes them.
    ///
    /// Repeating them used to be refused as `unknown argument 'base'`. A reviewer paging in a script
    /// that did not check for errors then read an undefined cursor out of the error, dropped it from
    /// the next call, and so asked for page 1 again until its budget was gone (issue #242). A changed
    /// argument is still an error, because the page served would not be what was asked for.
    fn check_continuation(&mut self, operation: &str, token: &str) -> Result<(), EvidenceError> {
        // An unknown cursor, or another tool's, is `take_cursor`'s to refuse.
        let page = self.cursors.get(token);
        let Some(page) = page.filter(|page| page.operation == operation) else {
            return Ok(());
        };
        // An omitted argument and its default are the same request. So is an empty string, even where a
        // first request refuses one (a Perforce `before`): it can only mean "not given", the pages are
        // the same, and refusing it here would only bring back the error this exists to avoid.
        let effective = |request: &serde_json::Map<String, Value>, key: &str| match request
            .get(key)
            .filter(|value| !value.is_null())
        {
            Some(value) => value.clone(),
            None => match key {
                "base" if self.bundle.vcs == VcsKind::Git => json!("branch-base"),
                "head" => json!("worktree"),
                _ => json!(""),
            },
        };
        for (key, value) in &self.request {
            if !value.is_null() && effective(&self.request, key) != effective(&page.request, key) {
                return Err(EvidenceError::new(
                    "invalid_arguments",
                    format!(
                        "'{key}' differs from the request this cursor continues. The cursor already \
                         carries it: send the cursor with '{key}' unchanged or left out, or start a \
                         new request without the cursor"
                    ),
                ));
            }
        }
        self.request = page.request.clone();
        Ok(())
    }

    fn take_cursor(&mut self, token: &str, operation: &str) -> Result<CursorPage, EvidenceError> {
        let state = self.cursors.remove(token).ok_or_else(|| {
            EvidenceError::new(
                "invalid_cursor",
                format!(
                    "this server does not hold that cursor: it was already used, or it came from \
                     another server. Call {operation} again without a cursor to start over"
                ),
            )
        })?;
        if state.operation != operation {
            // Put it back: a cursor offered to the wrong tool is a caller mistake, not a reason to
            // destroy a cursor the right tool could still use.
            let message = format!(
                "that cursor belongs to {}, where it still works, not to {operation}",
                state.operation
            );
            self.cursors.insert(token.to_string(), state);
            return Err(EvidenceError::new("invalid_cursor", message));
        }
        if state.reusable {
            // It never left as far as the reviewer is concerned, so there is nothing to restore. Any
            // page reached this way still has every page before it served: only serving a page mints
            // the cursor to the next.
            self.cursors.insert(token.to_string(), state.clone());
            return Ok(state);
        }
        // Held for restoration, on the same terms as `store_cursor` above: if this page's response
        // is refused, cancelled, replaced or unwritten, the cursor it consumed comes back and the
        // page is retried at the same offset instead of restarting the pagination (review f1).
        //
        // The clone is transient — dropped at commit or rollback. For `text_cursor`, whose cursors
        // still carry their text (`repository_revision` and the Perforce diff), it is one extra copy
        // of that text for the duration of the call.
        self.stage().cursor_taken = Some((token.to_string(), state.clone()));
        Ok(state)
    }

    fn change_page(&mut self, offset: usize, limit: usize) -> Result<Value, EvidenceError> {
        let text = self.bundle.change.clone().unwrap_or_default();
        let end = self.page_end(&text, offset, limit);
        let content = text.get(offset..end).ok_or_else(|| {
            EvidenceError::new("invalid_cursor", "change cursor is not on a UTF-8 boundary")
        })?;
        let cursor = if end < text.len() {
            let values = vec![json!({"offset": end})];
            Some(self.store_cursor("repository_change", values, 0, true))
        } else {
            None
        };
        // The change is fixed for the turn and a cursor is only ever minted by the page before it,
        // so reaching the end means every page of the walk was served, which an approval needs from a
        // reviewer whose only copy of a Perforce change is this tool (issue #240). Served, not read:
        // Codex can fetch pages in a script and print only part of them, which nothing here can see,
        // and codex-cli 0.180.0 has no setting that stops it. `repository_diff` has the same limit.
        // Never on git, where the change is `repository_diff` and this text is not it.
        if cursor.is_none() && self.bundle.vcs == VcsKind::Perforce && self.bundle.change.is_some()
        {
            let op = format!(
                "{}-change-{}-{}",
                self.bundle.nonce, self.launch, self.calls
            );
            self.stage().serve_record = Some(json!({
                "op": op,
                "canonical": true,
                "complete": true,
                "terminal": true,
                "digest": "captured-change",
            }));
        }
        Ok(json!({
            "label": self.bundle.change_label,
            "content": content,
            "bytes": text.len(),
            "complete": end == text.len(),
            "truncated": end < text.len(),
            "cursor": cursor,
        }))
    }

    fn change_cursor(&mut self, token: &str, limit: usize) -> Result<Value, EvidenceError> {
        let state = self.take_cursor(token, "repository_change")?;
        let offset = state
            .values
            .first()
            .and_then(|v| v.get("offset"))
            .and_then(Value::as_u64)
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed change cursor"))?
            as usize;
        self.change_page(offset, limit)
    }

    fn first_text_page(
        &mut self,
        operation: &str,
        text: String,
        limit: usize,
        field: &str,
    ) -> Result<Value, EvidenceError> {
        let end = self.page_end(&text, 0, limit);
        let content = text[..end].to_string();
        let cursor = if end < text.len() {
            Some(self.store_cursor(
                operation,
                vec![json!({"text": text, "offset": end})],
                0,
                true,
            ))
        } else {
            None
        };
        Ok(text_result(field, content, end, cursor))
    }

    fn text_cursor(
        &mut self,
        operation: &str,
        token: &str,
        limit: usize,
        field: &str,
    ) -> Result<Value, EvidenceError> {
        let state = self.take_cursor(token, operation)?;
        let item = state
            .values
            .first()
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed text cursor"))?;
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed text cursor"))?
            .to_string();
        let offset = item
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| EvidenceError::new("invalid_cursor", "malformed text cursor"))?
            as usize;
        let end = self.page_end(&text, offset, limit);
        let content = text[offset..end].to_string();
        let cursor = if end < text.len() {
            Some(self.store_cursor(
                operation,
                vec![json!({"text": text, "offset": end})],
                0,
                true,
            ))
        } else {
            None
        };
        Ok(text_result(field, content, end, cursor))
    }
}

/// Validate a caller-supplied relative path (length, absolute/device/ADS, forbidden components).
/// Pure and non-blocking; every failure is fatal (`invalid_path`), never retryable.
fn validate_relative_path(max_path_bytes: usize, raw: &str) -> Result<PathBuf, ReadFailure> {
    if raw.len() > max_path_bytes {
        return Err(ReadFailure::fatal("invalid_path", "path is too long"));
    }
    let path = Path::new(raw);
    if path.is_absolute() || raw.contains(':') {
        return Err(ReadFailure::fatal(
            "invalid_path",
            "absolute, device, and ADS paths are forbidden",
        ));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) if !reserved_name(name) && !excluded_name(name) => {
                clean.push(name)
            }
            Component::CurDir => {}
            _ => {
                return Err(ReadFailure::fatal(
                    "invalid_path",
                    "path contains a forbidden component",
                ))
            }
        }
    }
    Ok(clean)
}

/// Resolve a validated relative path to a canonical in-root path, classifying the raw OS error at
/// each blocking stage (`symlink_metadata`, `canonicalize`) so a transient sharing/lock violation
/// is retryable rather than a false `not_found` (finding f14). Runs on the read worker thread.
fn resolve_existing_bounded(
    root: &Path,
    max_path_bytes: usize,
    raw: &str,
    directory: bool,
) -> Result<PathBuf, ReadFailure> {
    let clean = validate_relative_path(max_path_bytes, raw)?;
    let mut current = root.to_path_buf();
    for component in clean.components() {
        current.push(component.as_os_str());
        let meta = fs::symlink_metadata(&current).map_err(|e| {
            if is_transient_io(&e) {
                classify_read_io("read_failed", &format!("cannot stat '{raw}'"), &e)
            } else {
                ReadFailure::fatal("not_found", format!("'{raw}' does not exist"))
            }
        })?;
        if metadata_is_reparse(&meta) {
            return Err(ReadFailure::fatal(
                "link_forbidden",
                "links and reparse points are forbidden",
            ));
        }
    }
    let canonical = fs::canonicalize(&current).map_err(|e| {
        if is_transient_io(&e) {
            classify_read_io("read_failed", &format!("cannot resolve '{raw}'"), &e)
        } else {
            ReadFailure::fatal("not_found", e.to_string())
        }
    })?;
    if !within(&canonical, root) {
        return Err(ReadFailure::fatal(
            "path_escape",
            "resolved path escaped the repository root",
        ));
    }
    if directory && !canonical.is_dir() {
        return Err(ReadFailure::fatal(
            "not_directory",
            format!("'{raw}' is not a directory"),
        ));
    }
    Ok(canonical)
}

/// Read the regular file `raw` (relative to the canonical directory `root`) through the same
/// resolution and handle check every evidence read uses: no reparse point along it, resolved inside
/// `root`, and the **opened handle** verified to still be inside `root`, capped at `max` bytes. The
/// capture hook reads its converter's output files this way (issue #174), so a path the converter
/// names can never redirect a read outside the directory the server created for it.
pub fn read_contained_file(root: &Path, raw: &str, max: usize) -> Result<Vec<u8>, EvidenceError> {
    let path =
        resolve_existing_bounded(root, 1024, raw, false).map_err(ReadFailure::into_evidence)?;
    read_file_bounded(&path, max, root).map_err(ReadFailure::into_evidence)
}

/// Open, verify, and read a resolved in-root file, capped at `max`. Every blocking stage
/// classifies its raw OS error so a transient sharing/lock violation is retryable (findings
/// f10/f14). Runs on the read worker thread.
fn read_file_bounded(path: &Path, max: usize, root: &Path) -> Result<Vec<u8>, ReadFailure> {
    let (file, len) = open_verified(path, root)?;
    read_open_bounded(file, len, max)
}

/// Open a resolved in-root file, verify the opened handle is still inside `root`, and return it
/// positioned at the start with its length.
fn open_verified(path: &Path, root: &Path) -> Result<(File, u64), ReadFailure> {
    let mut file = File::open(path).map_err(|e| {
        classify_read_io(
            "read_failed",
            &format!("cannot open '{}'", path.display()),
            &e,
        )
    })?;
    verify_open_file(&file, path, root)?;
    let len = file
        .metadata()
        .map_err(|e| classify_read_io("read_failed", "cannot stat open file", &e))?
        .len();
    file.seek(SeekFrom::Start(0))
        .map_err(|e| classify_read_io("read_failed", "cannot seek open file", &e))?;
    Ok((file, len))
}

/// Read a verified file whole, capped at `max`.
fn read_open_bounded(file: File, len: u64, max: usize) -> Result<Vec<u8>, ReadFailure> {
    if len > max as u64 {
        return Err(ReadFailure::fatal(
            "file_too_large",
            format!("file is {len} bytes; cap is {max}"),
        ));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| classify_read_io("read_failed", "cannot read open file", &e))?;
    if bytes.len() > max {
        return Err(ReadFailure::fatal(
            "file_too_large",
            "file grew beyond the read cap",
        ));
    }
    Ok(bytes)
}

/// Scan a verified file over the per-file cap as far as `window` needs and keep only its lines
/// (issue #190), so memory is bounded by the window rather than the file. Lines split as
/// `str::lines` splits them. The binary and UTF-8 checks cover every byte scanned; the digest and
/// line count are returned only when the scan reached the end. Time is bounded by the read
/// watchdog, as for a whole-file read.
fn scan_line_window(
    file: File,
    len: u64,
    window: LineWindow,
    label: &str,
) -> Result<ScannedWindow, ReadFailure> {
    let read_error = |e: io::Error| classify_read_io("read_failed", "cannot read open file", &e);
    let mut digest = crate::digest::Sha256Stream::new()
        .ok_or_else(|| ReadFailure::fatal("digest_unavailable", "SHA-256 is unavailable"))?;
    let mut reader = io::BufReader::with_capacity(64 * 1024, file);
    let window_end = window.start_line.saturating_add(window.line_count);
    // The cap plus a `\r` the line ending strips.
    let keep = window.max_line_bytes.saturating_add(1);
    let mut utf8_carry = Vec::new();
    let mut line_no = 1usize; // the line the next byte belongs to
    let mut partial = false; // a byte of `line_no` has been seen
    let mut current = Vec::new();
    let mut lines = Vec::new();
    let reached_end = loop {
        let chunk = reader.fill_buf().map_err(read_error)?;
        if chunk.is_empty() {
            break true;
        }
        if line_no >= window_end {
            break false;
        }
        let mut used = 0;
        while used < chunk.len() && line_no < window_end {
            let rest = &chunk[used..];
            let (segment, ends_line) = match rest.iter().position(|&b| b == b'\n') {
                Some(i) => (&rest[..=i], true),
                None => (rest, false),
            };
            if segment.contains(&0) {
                return Err(ReadFailure::fatal("binary", format!("'{label}' is binary")));
            }
            if !utf8_feed(&mut utf8_carry, segment) {
                return Err(ReadFailure::fatal(
                    "non_utf8",
                    format!("'{label}' is not UTF-8"),
                ));
            }
            digest.update(segment);
            used += segment.len();
            if line_no >= window.start_line {
                let body = if ends_line {
                    &segment[..segment.len() - 1]
                } else {
                    segment
                };
                // Past `keep` the line is over the cap whatever ends it, so stop here rather than
                // scan the rest of a huge unterminated line.
                if current.len() + body.len() > keep {
                    return Err(line_too_long(label));
                }
                current.extend_from_slice(body);
            }
            if ends_line {
                if line_no >= window.start_line {
                    if current.last() == Some(&b'\r') {
                        current.pop();
                    }
                    lines.push(window_line(&mut current, window, label)?);
                }
                line_no += 1;
                partial = false;
            } else {
                partial = true;
            }
        }
        reader.consume(used);
    };
    if reached_end && !utf8_carry.is_empty() {
        return Err(ReadFailure::fatal(
            "non_utf8",
            format!("'{label}' is not UTF-8"),
        ));
    }
    // A last line with no newline still counts, as `str::lines` counts it.
    if reached_end && partial && line_no >= window.start_line && line_no < window_end {
        lines.push(window_line(&mut current, window, label)?);
    }
    let (total_lines, sha256) = if reached_end {
        let sha256 = digest
            .finish()
            .ok_or_else(|| ReadFailure::fatal("digest_unavailable", "SHA-256 is unavailable"))?;
        (
            Some(line_no - 1 + usize::from(partial)),
            Some(crate::digest::to_hex(&sha256)),
        )
    } else {
        (None, None)
    };
    Ok(ScannedWindow {
        bytes: len,
        lines,
        reached_end,
        total_lines,
        sha256,
    })
}

/// Finish one collected window line, refusing it as `repository_read` refuses an over-cap line.
fn window_line(
    current: &mut Vec<u8>,
    window: LineWindow,
    label: &str,
) -> Result<String, ReadFailure> {
    let bytes = std::mem::take(current);
    if bytes.len() > window.max_line_bytes {
        return Err(line_too_long(label));
    }
    // `utf8_feed` has already validated every byte, and a line ends on a character boundary.
    String::from_utf8(bytes)
        .map_err(|_| ReadFailure::fatal("non_utf8", format!("'{label}' is not UTF-8")))
}

fn line_too_long(label: &str) -> ReadFailure {
    ReadFailure::fatal(
        "line_too_long",
        format!("'{label}' contains a line over the configured cap"),
    )
}

/// Check one more slice of a byte stream for UTF-8 validity, carrying an incomplete trailing
/// sequence (at most three bytes) into the next call. A carry left at the end is invalid.
fn utf8_feed(carry: &mut Vec<u8>, mut bytes: &[u8]) -> bool {
    while !carry.is_empty() {
        let Some((&first, rest)) = bytes.split_first() else {
            return true;
        };
        carry.push(first);
        bytes = rest;
        match std::str::from_utf8(carry) {
            Ok(_) => carry.clear(),
            Err(e) if e.error_len().is_none() => {}
            Err(_) => return false,
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(e) if e.error_len().is_none() => {
            carry.extend_from_slice(&bytes[e.valid_up_to()..]);
            true
        }
        Err(_) => false,
    }
}

#[cfg(windows)]
fn verify_open_file(file: &File, expected: &Path, root: &Path) -> Result<(), ReadFailure> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut std::ffi::c_void,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }
    let handle = file.as_raw_handle();
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        // Classify the WinAPI failure via GetLastError so a sharing/lock contention here is
        // retryable rather than a false fatal (finding f2).
        return Err(classify_read_io(
            "read_failed",
            "cannot verify opened file path",
            &io::Error::last_os_error(),
        ));
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written =
        unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if written == 0 {
        return Err(classify_read_io(
            "read_failed",
            "cannot verify opened file path",
            &io::Error::last_os_error(),
        ));
    }
    if written as usize >= buf.len() {
        return Err(ReadFailure::fatal(
            "read_failed",
            "cannot verify opened file path",
        ));
    }
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&buf[..written as usize]));
    let expected = fs::canonicalize(expected)
        .map_err(|e| classify_read_io("read_failed", "cannot canonicalize expected path", &e))?;
    if !within(&actual, root) {
        return Err(ReadFailure::fatal(
            "path_escape",
            "opened file resolved outside the repository root",
        ));
    }
    if !same_path(&actual, &expected) {
        return Err(ReadFailure::fatal(
            "path_changed",
            "file path changed while it was opened",
        ));
    }
    Ok(())
}

/// What a Git enumeration outcome means for the scan that asked for it.
enum ScanSource {
    /// Git answered; the flag says whether its answer was the whole of what was asked for.
    Git(Vec<String>, bool),
    /// No Git binary to ask — the one condition that is verified rather than inferred, and the
    /// only route to the filesystem walk.
    Filesystem,
    /// Git is here and did not answer. Walking the tree is the expensive wrong reply to that: it
    /// is the 400,000-file scan issue #86 exists to avoid, and it would run for a timeout, a
    /// corrupt index or a permissions failure alike.
    Refused(EvidenceError),
}

fn scan_source(outcome: Result<super::git::Enumeration, super::git::GitFailure>) -> ScanSource {
    match outcome {
        Ok(enumeration) => ScanSource::Git(enumeration.paths, enumeration.complete),
        Err(super::git::GitFailure::NoGit) => ScanSource::Filesystem,
        // Cancellation arrives here as `Refused` with the `cancelled` code, which every caller
        // re-raises rather than degrading: a cancelled request must not leave an observation
        // behind for the next one to trust.
        Err(other) => ScanSource::Refused(other.into_evidence()),
    }
}

/// What an ancestor directory of an enumerated path turned out to be. Memoised per directory, so
/// the three cases have to be distinguishable: a *missing* ancestor is an observation about a whole
/// subtree, and collapsing it into a hole would turn "this directory was deleted" — ordinary drift —
/// into unavailable drift.
#[derive(Clone, Copy, PartialEq)]
enum Ancestor {
    Usable,
    Missing,
    Hole,
}

impl Ancestor {
    fn of(path: &Path) -> Self {
        match fs::symlink_metadata(path) {
            Ok(meta) if metadata_is_reparse(&meta) => Self::Hole,
            Ok(_) => Self::Usable,
            // A deleted directory is the same class of event as a deleted file: the enumeration
            // named something that is gone, which the stamp records as `missing`. Collapsing it
            // into a hole would make a removed directory produce *unavailable* drift, not drift.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Hole,
        }
    }
}

/// One path from Git's answer that survived every check the filesystem walk applies.
#[derive(Debug)]
struct Accepted {
    relative: String,
    path: PathBuf,
    /// `None` when the path vanished between the enumeration and the `stat`. A race this change
    /// introduces, and one the stamp records rather than aborting on: the absence *is* the
    /// observation. Search skips these, since there is nothing to read.
    meta: Option<fs::Metadata>,
}

/// Turn Git's answer into the file set this service will actually look at.
///
/// Git's output is untrusted input. `walk_files` guarantees that a scan never yields a path under
/// an excluded directory name, never follows a reparse point (its own or an ancestor's), and never
/// yields anything but a regular file — and its results are handed to reads as already-`Resolved`
/// targets, which skip the `is_file` guard. Every one of those checks is reapplied here, or a
/// tracked symlink, an in-root junction, a file under a tracked `dist/`, or a corrupt index entry
/// would widen what a scan reaches (issue #86, finding f2).
///
/// A path that fails is *skipped*, not fatal: Git listing something this service will not look at
/// is not an error, and one bad index entry must not lose the whole scan. The returned flag says
/// whether anything was dropped, so a scan that lost paths cannot report itself whole.
/// `stop_at`, when given, ends the pass early with the paths accepted so far, reported as `dropped`
/// so the caller does not read the shorter set as whole (issue #151).
fn accept_git_paths(
    root: &Path,
    paths: &[String],
    max_path_bytes: usize,
    cancel: &AtomicBool,
    stop_at: Option<Instant>,
) -> Result<(Vec<Accepted>, bool), EvidenceError> {
    let cancelled = || {
        cancel
            .load(Ordering::Acquire)
            .then(|| EvidenceError::new("cancelled", "the evidence enumeration was cancelled"))
    };
    // Checked before the loop as well as inside it: an empty enumeration would otherwise skip the
    // check entirely and hand back a "successful" empty answer for a cancelled request.
    if let Some(e) = cancelled() {
        return Err(e);
    }
    let mut accepted = Vec::with_capacity(paths.len());
    let mut dropped = false;
    // Ancestor directories are memoised: the path list is sorted, so siblings share ancestors, and
    // a per-file check alone would still let `root/junction/file` through.
    let mut ancestors: HashMap<String, Ancestor> = HashMap::new();
    'paths: for raw in paths {
        if let Some(e) = cancelled() {
            return Err(e);
        }
        if stop_at.is_some_and(|t| Instant::now() >= t) {
            dropped = true;
            break;
        }
        let Ok(clean) = validate_relative_path(max_path_bytes, raw) else {
            dropped = true;
            continue;
        };
        let components: Vec<_> = clean.components().collect();
        if components.is_empty() {
            dropped = true;
            continue;
        }
        let mut current = root.to_path_buf();
        let mut key = String::new();
        let mut ancestor_missing = false;
        for component in &components[..components.len() - 1] {
            current.push(component.as_os_str());
            key.push_str(&component.as_os_str().to_string_lossy());
            key.push('/');
            let state = *ancestors
                .entry(key.clone())
                .or_insert_with(|| Ancestor::of(&current));
            match state {
                Ancestor::Usable => {}
                Ancestor::Missing => {
                    ancestor_missing = true;
                    break;
                }
                Ancestor::Hole => {
                    dropped = true;
                    continue 'paths;
                }
            }
        }
        // Joined from `clean` rather than continuing to push onto `current`, which stops at
        // whichever ancestor ended the loop early.
        let current = root.join(&clean);
        let relative = clean.to_string_lossy().replace('\\', "/");
        if ancestor_missing {
            accepted.push(Accepted {
                relative,
                path: current,
                meta: None,
            });
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if metadata_is_reparse(&meta) || !meta.is_file() => dropped = true,
            Ok(meta) => accepted.push(Accepted {
                relative,
                path: current,
                meta: Some(meta),
            }),
            // An absent file is an observation, not a loss: the enumeration named it and it is
            // gone, which is exactly what the stamp should record. Any *other* metadata error --
            // a sharing violation, a permissions failure -- means the path could not be looked at,
            // which is a hole in the scan and has to clear the completeness flag instead.
            Err(e) if e.kind() == io::ErrorKind::NotFound => accepted.push(Accepted {
                relative,
                path: current,
                meta: None,
            }),
            Err(_) => dropped = true,
        }
    }
    Ok((accepted, dropped))
}

fn stamp_row(relative: &str, meta: Option<&fs::Metadata>) -> String {
    match meta {
        None => format!("{relative}\0missing"),
        Some(meta) => {
            let modified = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{relative}\0{}\0{modified}", meta.len())
        }
    }
}

fn digest_rows(rows: &[String]) -> Result<String, EvidenceError> {
    let joined = rows.join("\n");
    let fp = crate::digest::Fingerprint::of(joined.as_bytes())
        .ok_or_else(|| EvidenceError::new("digest_unavailable", "SHA-256 is unavailable"))?;
    Ok(fp.sha256)
}

fn tree_stamp(root: &Path, limits: &Limits, cancel: &AtomicBool) -> Result<String, EvidenceError> {
    let start = Instant::now();
    let mut queue = VecDeque::from([root.to_path_buf()]);
    let mut rows = Vec::new();
    while let Some(dir) = queue.pop_front() {
        // Checked here as `walk_files` does, so a cancelled request cannot finish a scan and cache
        // an observation nobody is waiting for.
        if cancel.load(Ordering::Acquire) {
            return Err(EvidenceError::new(
                "cancelled",
                "the drift scan was cancelled",
            ));
        }
        deadline(start, limits)?;
        let mut children = Vec::new();
        for entry in
            fs::read_dir(&dir).map_err(|e| EvidenceError::new("read_failed", e.to_string()))?
        {
            let entry = entry.map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
            if excluded_name(&entry.file_name()) {
                continue;
            }
            children.push(entry.path());
        }
        children.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase());
        for child in children {
            let meta = fs::symlink_metadata(&child)
                .map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
            if metadata_is_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                queue.push_back(child);
                // Directories do not get rows, and do not count against the budget: an empty
                // directory appearing is not drift worth reporting, every directory that holds
                // anything is already represented by its files, and charging them to `max_files`
                // spends a budget meant for reviewable content on the tree's shape.
                continue;
            }
            let relative = relative_slash(root, &child)?;
            rows.push(stamp_row(&relative, Some(&meta)));
            if rows.len() > limits.max_files as usize {
                return Err(EvidenceError::new(
                    "limit_exceeded",
                    "drift scan exceeded file budget",
                ));
            }
        }
    }
    digest_rows(&rows)
}

/// The capture-time drift baseline, from the parent process.
///
/// Runs the same two bounded stages the service does, anchored at `Instant::now()` rather than a
/// request receipt. Before issue #86 this path had no watchdog at all — only the cooperative
/// `deadline()` between directories — so a stalled `read_dir` could hang a review before it
/// started, and a tree over `max_files` refused it outright. Both now end in `Drift::Unavailable`.
pub fn initial_stamp(root: &Path, limits: &Limits, vcs: VcsKind) -> Drift {
    let cancel = Arc::new(AtomicBool::new(false));
    let pools = Pools::current();
    match observe_drift(
        root,
        limits,
        vcs,
        &cancel,
        Instant::now(),
        pools.child,
        pools.stamp,
    ) {
        Ok((drift, _)) => drift,
        // Unreachable in practice: nothing cancels a capture-time scan. Kept total rather than
        // unwrapped so a future caller with a real flag cannot panic here.
        Err(e) => Drift::unavailable(e.to_string()),
    }
}

/// Observe the tree once: enumerate on the child pool, then stamp on the read pool.
///
/// Sequential, never nested — no worker waits on another pool's worker, so a wedged Git child can
/// only ever cost the child pool. Every failure becomes `Drift::Unavailable` with the reason
/// attached; the one exception is cancellation, which is not an observation and stays an error.
#[allow(clippy::too_many_arguments)]
fn observe_drift(
    root: &Path,
    limits: &Limits,
    vcs: VcsKind,
    cancel: &Arc<AtomicBool>,
    received_at: Instant,
    child: &ReadWatchdog,
    stamp: &ReadWatchdog,
) -> Result<(Drift, StampMethod), EvidenceError> {
    let enumeration = if vcs == VcsKind::Git {
        let owned_root = root.to_path_buf();
        let owned_limits = limits.clone();
        let owned_cancel = Arc::clone(cancel);
        // The inner `Result` is deliberate: the watchdog must only report *its own* failure, so
        // the enumeration's classification survives to the match below instead of being flattened.
        let outcome = run_bounded_walk(child, "git ls-files", received_at, move || {
            // On a tree already known to be too large for a stamp, skip the untracked scan: it is the
            // slow part, and on this serial service it spends the time of any call queued behind it
            // (issue #230).
            if super::git::tracked_files_exceed_budget(
                &owned_root,
                &owned_limits,
                &owned_cancel,
                received_at,
            ) {
                return Ok(Ok(super::git::Enumeration {
                    paths: Vec::new(),
                    complete: false,
                }));
            }
            Ok(super::git::reviewable_paths(
                &owned_root,
                &owned_limits,
                &owned_cancel,
                received_at,
            ))
        });
        match outcome {
            Ok(inner) => scan_source(inner),
            Err(e) if e.code == "cancelled" => return Err(e),
            // The Git method was the one attempted, so it is the one to report even though no
            // stamp came of it: a later request would attempt the same thing.
            Err(e) => return Ok((Drift::unavailable(e.to_string()), StampMethod::Git)),
        }
    } else {
        ScanSource::Filesystem
    };

    let (method, source) = match enumeration {
        // A hash of an arbitrary prefix of the tree is not a stamp: two scans truncating at
        // different points would compare unequal and report drift that never happened.
        ScanSource::Git(_, false) => {
            return Ok((
                Drift::unavailable(
                    "the Git file enumeration was short of the whole tree, so no comparable \
                     stamp could be taken",
                ),
                StampMethod::Git,
            ))
        }
        ScanSource::Git(paths, true) => (StampMethod::Git, Some(paths)),
        ScanSource::Filesystem => (StampMethod::Filesystem, None),
        ScanSource::Refused(e) if e.code == "cancelled" => return Err(e),
        ScanSource::Refused(e) => return Ok((Drift::unavailable(e.to_string()), StampMethod::Git)),
    };

    match run_bounded_stamp(stamp, root, limits, source, cancel, received_at) {
        Ok(sha256) => Ok((Drift::Stamp { method, sha256 }, method)),
        Err(e) if e.code == "cancelled" => Err(e),
        Err(e) => Ok((Drift::unavailable(e.to_string()), method)),
    }
}

/// The cooperative between-steps check, against **both** ceilings: the per-operation timeout the
/// bundle configures, and the request budget every stage shares. Both are anchored at the same
/// receipt instant, so this is just the tighter of the two — but taking the minimum is what stops a
/// long-queued request from being handed a full fresh operation timeout on top of its wait (#71).
fn deadline(start: Instant, limits: &Limits) -> Result<(), EvidenceError> {
    let ceiling = Duration::from_millis(limits.operation_timeout_ms.min(REQUEST_BUDGET_MS));
    if start.elapsed() > ceiling {
        Err(EvidenceError::new(
            "deadline_exceeded",
            "evidence operation exceeded its deadline",
        ))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub(super) fn metadata_is_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn is_reparse(path: &Path) -> Result<bool, EvidenceError> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| EvidenceError::new("read_failed", e.to_string()))?;
    Ok(metadata_is_reparse(&meta))
}

pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    normalize_path(a) == normalize_path(b)
}
fn within(path: &Path, root: &Path) -> bool {
    let path = normalize_path(path);
    let root = normalize_path(root);
    path == root || path.starts_with(&(root + "\\"))
}
pub(super) fn normalize_path(path: &Path) -> String {
    let mut value = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        value = format!(r"\\{rest}");
    } else if let Some(rest) = value.strip_prefix(r"\\?\") {
        value = rest.to_string();
    }
    value.trim_end_matches('\\').to_lowercase()
}

fn relative_slash(root: &Path, path: &Path) -> Result<String, EvidenceError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| EvidenceError::new("path_escape", "path escaped root"))?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn excluded_name(name: &OsStr) -> bool {
    matches!(
        name.to_string_lossy().to_ascii_lowercase().as_str(),
        ".git" | ".hg" | ".svn" | "target" | "dist"
    )
}

fn reserved_name(name: &OsStr) -> bool {
    let raw = name.to_string_lossy();
    if raw.is_empty() || raw.ends_with([' ', '.']) {
        return true;
    }
    let stem = raw
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .is_some_and(|n| matches!(n.parse::<u8>(), Ok(1..=9)))
        || stem
            .strip_prefix("LPT")
            .is_some_and(|n| matches!(n.parse::<u8>(), Ok(1..=9)))
}

fn require_only(
    args: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), EvidenceError> {
    if let Some(key) = args.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(EvidenceError::new(
            "invalid_arguments",
            format!("unknown argument '{key}'"),
        ));
    }
    Ok(())
}
fn required_string(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, EvidenceError> {
    optional_string(args, key)?
        .ok_or_else(|| EvidenceError::new("invalid_arguments", format!("missing '{key}'")))
}
fn optional_string(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, EvidenceError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(EvidenceError::new(
            "invalid_arguments",
            format!("'{key}' must be a string"),
        )),
    }
}
fn positive_arg(
    args: &serde_json::Map<String, Value>,
    key: &str,
    default: u32,
    max: u32,
) -> Result<u32, EvidenceError> {
    let value = match args.get(key) {
        None | Some(Value::Null) => default,
        Some(v) => u32::try_from(v.as_u64().ok_or_else(|| {
            EvidenceError::new(
                "invalid_arguments",
                format!("'{key}' must be a positive integer"),
            )
        })?)
        .map_err(|_| EvidenceError::new("invalid_arguments", format!("'{key}' is too large")))?,
    };
    if value == 0 || value > max {
        return Err(EvidenceError::new(
            "invalid_arguments",
            format!("'{key}' must be 1..={max}"),
        ));
    }
    Ok(value)
}
fn limit_arg(
    args: &serde_json::Map<String, Value>,
    key: &str,
    default: u32,
    max: u32,
) -> Result<u32, EvidenceError> {
    positive_arg(args, key, default, max)
}
fn page_result(
    field: &str,
    values: Vec<Value>,
    cursor: Option<String>,
    source_complete: bool,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(field.to_string(), Value::Array(values));
    map.insert(
        "complete".into(),
        Value::Bool(cursor.is_none() && source_complete),
    );
    map.insert(
        "truncated".into(),
        Value::Bool(cursor.is_some() || !source_complete),
    );
    map.insert(
        "cursor".into(),
        cursor.map(Value::String).unwrap_or(Value::Null),
    );
    Value::Object(map)
}
fn text_result(field: &str, content: String, end: usize, cursor: Option<String>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(field.to_string(), Value::String(content));
    map.insert("end_byte".into(), json!(end));
    map.insert("complete".into(), Value::Bool(cursor.is_none()));
    map.insert("truncated".into(), Value::Bool(cursor.is_some()));
    map.insert(
        "cursor".into(),
        cursor.map(Value::String).unwrap_or(Value::Null),
    );
    Value::Object(map)
}
fn value_path(v: &Value) -> String {
    v.get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}
fn cap_chars(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    value[..utf8_end(value, max_bytes)].to_string()
}
fn utf8_end(value: &str, mut end: usize) -> usize {
    end = end.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// The bytes `c` occupies inside a JSON string literal as serde_json emits it (surrounding quotes
/// excluded): `"` and `\` and the five short control escapes (`\b \t \n \f \r`) cost two, any other
/// control char (< 0x20) six (`\u00XX`), and every other character — ASCII or multibyte UTF-8 — its
/// own UTF-8 length (serde_json does not `\u`-escape non-ASCII). This is the quantity a capped MCP
/// client counts, not the raw byte length (issue #114, f1).
fn json_escaped_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\t' | '\r' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Encoded byte length of `s` as a JSON string body (no surrounding quotes).
pub(super) fn json_escaped_len(s: &str) -> usize {
    s.chars().map(json_escaped_char_len).sum()
}

/// Largest end offset in `start..hard_end` (a char boundary) whose JSON-escaped content fits
/// `max_encoded` bytes. Always advances at least one character when any remain, so a page can never
/// stall on a single expensive character — the smallest ceiling in use dwarfs one character's
/// six-byte worst case.
fn encoded_bounded_end(text: &str, start: usize, hard_end: usize, max_encoded: usize) -> usize {
    let mut used = 0usize;
    let mut end = start;
    for (i, c) in text[start..hard_end].char_indices() {
        let cost = json_escaped_char_len(c);
        if used + cost > max_encoded && end > start {
            break;
        }
        used = used.saturating_add(cost);
        end = start + i + c.len_utf8();
    }
    end
}

/// Largest line index in `begin..hard_end` whose lines, once JSON-encoded as `repository_read`
/// emits them, fit `max_encoded` bytes. Each line becomes a `{"line":N,"text":"…"}` object; the
/// per-line structural overhead is over-estimated so the window stays under the ceiling. Always
/// returns at least one line past `begin` when any remain, so a read cannot stall (issue #114, f2).
fn encoded_line_window_end(
    all: &[&str],
    begin: usize,
    hard_end: usize,
    max_encoded: usize,
) -> usize {
    // `{"line":<digits>,"text":"<escaped>"},` — the fixed punctuation is 20 bytes; 12 covers the
    // line-number digits and array comma with room to spare. Deliberately generous: better a page
    // slightly under the ceiling than one that serializes past it.
    const PER_LINE_OVERHEAD: usize = 32;
    let mut used = 0usize;
    let mut end = begin;
    for (offset, line) in all[begin..hard_end].iter().enumerate() {
        let cost = json_escaped_len(line).saturating_add(PER_LINE_OVERHEAD);
        if used + cost > max_encoded && end > begin {
            break;
        }
        used = used.saturating_add(cost);
        end = begin + offset + 1;
    }
    end
}
fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A resolved endpoint of a `repository_diff` (retire-capture-modes mechanism 1). The closed
/// sentinel set plus full-hex ids is what keeps model input off git's ref/option surface: nothing
/// symbolic reaches git — a base sentinel maps to a fixed, server-written token, and an id is
/// validated by `valid_object_id`.
#[derive(Clone, Debug)]
enum DiffEndpoint {
    Worktree,
    Index,
    Head,
    BranchBase,
    Commit(String),
}

impl DiffEndpoint {
    /// A base is a commit to diff *from*: `branch-base` (the fork point), `head`, or an id. The
    /// working tree and index are not commits, so they are not valid bases.
    fn parse_base(raw: &str) -> Result<Self, EvidenceError> {
        match raw {
            "branch-base" => Ok(Self::BranchBase),
            "head" => Ok(Self::Head),
            other if valid_object_id(other) => Ok(Self::Commit(other.to_string())),
            _ => Err(EvidenceError::new(
                "invalid_arguments",
                "base must be 'branch-base', 'head', or a full Git object id",
            )),
        }
    }

    /// A head is what to diff *to*: `worktree` (default, live tree incl. untracked), `index`
    /// (staged), `head`, or an id. `branch-base` is a base concept, not a head.
    fn parse_head(raw: &str) -> Result<Self, EvidenceError> {
        match raw {
            "worktree" => Ok(Self::Worktree),
            "index" => Ok(Self::Index),
            "head" => Ok(Self::Head),
            other if valid_object_id(other) => Ok(Self::Commit(other.to_string())),
            _ => Err(EvidenceError::new(
                "invalid_arguments",
                "head must be 'worktree', 'index', 'head', or a full Git object id",
            )),
        }
    }
}

/// Resolve `branch-base` to the branch's fork point: `merge-base(HEAD, <default branch>)`.
///
/// The base ref is the repository's **default branch** — `origin/HEAD` (a symref to
/// `origin/<default>`), then `origin/main`/`origin/master` as fallbacks — *not* `@{upstream}`. That
/// distinction is f1, and it is a correctness one: `@{upstream}` is the branch's configured upstream,
/// which under the common push-to-same-name workflow is the branch's *own* remote ref, so
/// `merge-base(HEAD, @{upstream})` can equal HEAD and yield a canonical diff of only uncommitted
/// changes while the gate still accepts an approval — the committed branch work silently omitted.
/// The default branch is what a review is actually *against*. All candidates are remote-tracking, so
/// a stale *local* branch can never be the base. When none resolves it fails closed rather than
/// guessing a local base; the caller can pass an explicit base commit id instead. It never fetches —
/// an unfetched remote-tracking ref is the residual the plan leaves to the author.
fn resolve_branch_base(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<(String, String), EvidenceError> {
    let head = super::git::resolve_commit(root, "HEAD", limits, cancel, received_at)?
        .ok_or_else(|| EvidenceError::new("branch_base_unresolved", "HEAD does not resolve"))?;
    // Fully-qualified `refs/remotes/...` names, not `origin/main` (f10): git resolves
    // `refs/heads/<name>` before `refs/remotes/<name>`, so a local branch literally named
    // `origin/main` would otherwise shadow the intended remote-tracking ref and could point at HEAD,
    // re-opening the omit-committed-changes hole.
    let mut base_ref = None;
    for candidate in [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ] {
        if let Some(id) = super::git::resolve_commit(root, candidate, limits, cancel, received_at)?
        {
            base_ref = Some((id, candidate));
            break;
        }
    }
    let (default_branch, source) = base_ref.ok_or_else(|| {
        EvidenceError::new(
            "branch_base_unresolved",
            "the default branch could not be resolved (no refs/remotes/origin/HEAD, .../main, or \
             .../master); pass an explicit base commit id, e.g. base: <full object id>",
        )
    })?;
    let base = super::git::merge_base(root, &head, &default_branch, limits, cancel, received_at)?
        .ok_or_else(|| {
        EvidenceError::new(
            "branch_base_unresolved",
            "HEAD shares no history with the default branch",
        )
    })?;
    Ok((base, format!("merge-base(HEAD, {source})")))
}

/// What a diff says about files whose edits Git was told not to look for (issue #235).
fn marked_note(marked: &super::git::MarkedFiles) -> String {
    // Escaped, so that a path cannot add a line of its own.
    let names: Vec<String> = marked
        .sample
        .iter()
        .map(|p| format!("'{}'", p.escape_debug()))
        .collect();
    let more = marked.count - marked.sample.len();
    let more = if more == 0 {
        String::new()
    } else {
        format!(" and {more} more")
    };
    format!(
        "# note: edits to {} tracked file(s) are not shown, because this checkout marks them \
         assume-unchanged or skip-worktree: {}{more}\n\n",
        marked.count,
        names.join(", ")
    )
}

/// Read one untracked file's bounded content, symlink-safe. The path came from `git ls-files
/// --others`, but it is still routed through `resolve_existing_bounded` so a symlink pointing out
/// of the root cannot exfiltrate an outside file. Returns the (lossy-UTF-8) content and whether it
/// was truncated at `max_file_bytes`.
fn read_untracked(
    root: &Path,
    rel: &str,
    limits: &Limits,
) -> Result<(String, bool), EvidenceError> {
    let safe = resolve_existing_bounded(root, limits.max_path_bytes as usize, rel, false)
        .map_err(ReadFailure::into_evidence)?;
    let cap = limits.max_file_bytes as usize;
    // Read at most cap+1 bytes rather than slurping the whole file and capping after (f5): a huge
    // untracked file must not be pulled into memory in full. The +1 distinguishes "exactly cap"
    // from "more remained".
    let file = File::open(&safe).map_err(|e| {
        EvidenceError::new(
            "provider_failed",
            format!("cannot read untracked file: {e}"),
        )
    })?;
    // Verify the *opened handle* still points inside the root (f8): resolve_existing_bounded checked
    // the path, but a concurrent path/reparse-point swap between resolution and open could redirect
    // it outside — the same guard read_file_bounded applies.
    verify_open_file(&file, &safe, root).map_err(ReadFailure::into_evidence)?;
    let mut data = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| {
            EvidenceError::new(
                "provider_failed",
                format!("cannot read untracked file: {e}"),
            )
        })?;
    let truncated = data.len() > cap;
    data.truncate(cap);
    // Cutting mid-codepoint is fine: from_utf8_lossy substitutes the partial tail.
    let text = String::from_utf8_lossy(&data).into_owned();
    Ok((text, truncated))
}

/// A composed working-tree diff plus the metadata the serve-record needs (mechanism 3). `complete`
/// is the untracked half's wholeness — the tracked half is always whole here, because `git diff`
/// output that hit the byte cap makes `git::diff` return an error rather than a truncated string, so
/// an over-cap canonical diff surfaces as a failed call and fails the gate closed by its absence.
struct ComposedDiff {
    text: String,
    base_token: String,
    base_source: String,
    complete: bool,
    files: usize,
    insertions: usize,
    deletions: usize,
    untracked_files: usize,
}

/// Resolve the endpoints, run the tracked diff, and — for a working-tree head — compose the
/// untracked files `git diff` omits (f2). Runs on the watchdog-bounded worker. The text carries a
/// one-line header naming the resolved base, so the reviewer sees what it is diffing against.
#[allow(clippy::too_many_arguments)]
fn compose_diff(
    root: &Path,
    base: &DiffEndpoint,
    head: &DiffEndpoint,
    path: &str,
    staging: super::Staging,
    hook: Option<&GitCaptureHook>,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<ComposedDiff, EvidenceError> {
    let (base_token, base_source) = match base {
        DiffEndpoint::BranchBase => resolve_branch_base(root, limits, cancel, received_at)?,
        DiffEndpoint::Head => ("HEAD".to_string(), "HEAD".to_string()),
        DiffEndpoint::Commit(id) => (id.clone(), id.clone()),
        DiffEndpoint::Worktree | DiffEndpoint::Index => {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "base cannot be the working tree or index",
            ))
        }
    };
    compose_resolved(
        root,
        base_token,
        base_source,
        head,
        path,
        staging,
        hook,
        limits,
        cancel,
        received_at,
    )
}

/// The digest of the `base..head` committed change, composed **exactly** as a served canonical diff
/// is: the same header line naming `base_source`, the same `git diff` options, the same `autocrlf`.
///
/// This is the converged-hook binding check (issue #142, `docs/converged-hook-plan.md`). The served
/// canonical diff is `branch-base..worktree`; when the working tree is exactly `head`'s committed
/// content, the two compositions are byte-identical, so equal digests prove the reviewer was shown
/// exactly `head`'s change against `base`. It is the same `compose_resolved` the served text came
/// from, not a parallel reimplementation, so the two cannot drift apart; and any difference between
/// them — real or merely formatting — makes the digests differ, which skips the hook rather than
/// firing it. Both ids must be full object ids; anything else is refused before git runs.
///
/// `hook` is the capture hook the served turn's bundle carried (issue #174): the committed
/// composition reads the same cache entries, so generated text binds exactly like the code diff.
pub fn committed_change_digest(
    root: &Path,
    base: &str,
    base_source: &str,
    head: &str,
    autocrlf: Option<super::AutoCrlf>,
    hook: Option<&GitCaptureHook>,
    limits: &Limits,
) -> Result<String, EvidenceError> {
    if !valid_object_id(base) || !valid_object_id(head) {
        return Err(EvidenceError::new(
            "invalid_arguments",
            "the binding check needs full object ids for base and head",
        ));
    }
    let cancel = AtomicBool::new(false);
    let composed = compose_resolved(
        root,
        base.to_string(),
        base_source.to_string(),
        &DiffEndpoint::Commit(head.to_string()),
        "",
        super::Staging {
            autocrlf,
            lfs: false,
        },
        hook,
        limits,
        &cancel,
        Instant::now(),
    )?;
    crate::digest::Fingerprint::of(composed.text.as_bytes())
        .map(|f| f.sha256)
        .ok_or_else(|| EvidenceError::new("provider_failed", "the SHA-256 digest is unavailable"))
}

/// The branch base the canonical diff resolves (`branch-base`): its object id and source label. The
/// capture hook's prefill derives its binary inputs against exactly this base.
pub fn branch_base(root: &Path, limits: &Limits) -> Result<(String, String), EvidenceError> {
    let cancel = AtomicBool::new(false);
    resolve_branch_base(root, limits, &cancel, Instant::now())
}

/// Whether an untracked file is binary by the capture hook's rule (plan r3 f21): its bounded read
/// holds a NUL anywhere, or it did not fit. An uncertain file counts as binary.
fn untracked_is_binary(content: &str, truncated: bool) -> bool {
    truncated || content.contains('\0')
}

/// The untracked files the capture hook converts: those its globs match that are binary by
/// [`untracked_is_binary`], read exactly as the composition reads them, so the parent's prefill and
/// the child's composition list the same files.
pub fn untracked_binaries(
    root: &Path,
    hook: &GitCaptureHook,
    limits: &Limits,
) -> Result<Vec<String>, EvidenceError> {
    let cancel = AtomicBool::new(false);
    let (paths, _) = super::git::untracked_paths(root, limits, &cancel, Instant::now())?;
    Ok(paths
        .into_iter()
        .filter(|p| hook.matches(p))
        .filter(|p| {
            read_untracked(root, p, limits)
                .is_ok_and(|(content, truncated)| untracked_is_binary(&content, truncated))
        })
        .collect())
}

/// The working-tree file `rel`, resolved inside `root` and opened, with the **open handle**
/// verified to still be inside the root; `None` when missing or a link leads out of the root. The
/// capture hook reads only through such a handle, never by reopening the path, so a concurrent
/// path or reparse-point swap cannot hand a converter bytes from outside the root (#180 review f2).
pub fn open_contained_file(root: &Path, rel: &str, limits: &Limits) -> Option<File> {
    let safe = resolve_existing_bounded(root, limits.max_path_bytes as usize, rel, false).ok()?;
    let file = File::open(&safe).ok()?;
    verify_open_file(&file, &safe, root).ok()?;
    Some(file)
}

/// `HEAD` as a full object id, through the isolated runner, or `None` when it does not resolve (an
/// unborn branch).
pub fn resolve_head(root: &Path, limits: &Limits) -> Result<Option<String>, EvidenceError> {
    let cancel = AtomicBool::new(false);
    super::git::resolve_commit(root, "HEAD", limits, &cancel, Instant::now())
}

/// [`compose_diff`] after the base is resolved: the header naming the resolved base, the tracked
/// diff, and — for a working-tree head — the untracked files. Split out so the converged-hook binding
/// check composes `base..head` through the very same code (see [`committed_change_digest`]).
///
/// With a capture hook (issue #174), an untracked binary file it matches is listed rather than
/// inlined, and a whole-change composition (`path` empty) ends with the generated text read from the
/// hook's cache; an entry that is absent or over budget makes the composition incomplete.
#[allow(clippy::too_many_arguments)]
fn compose_resolved(
    root: &Path,
    base_token: String,
    base_source: String,
    head: &DiffEndpoint,
    path: &str,
    staging: super::Staging,
    hook: Option<&GitCaptureHook>,
    limits: &Limits,
    cancel: &AtomicBool,
    received_at: Instant,
) -> Result<ComposedDiff, EvidenceError> {
    let mut spec: Vec<String> = Vec::new();
    let compose_untracked = matches!(head, DiffEndpoint::Worktree);
    match head {
        DiffEndpoint::Worktree => spec.push(base_token.clone()),
        DiffEndpoint::Index => {
            spec.push("--cached".to_string());
            spec.push(base_token.clone());
        }
        DiffEndpoint::Head => {
            spec.push(base_token.clone());
            spec.push("HEAD".to_string());
        }
        DiffEndpoint::Commit(id) => {
            spec.push(base_token.clone());
            spec.push(id.clone());
        }
        DiffEndpoint::BranchBase => {
            return Err(EvidenceError::new(
                "invalid_arguments",
                "head cannot be 'branch-base'",
            ))
        }
    }
    let spec_refs: Vec<&str> = spec.iter().map(String::as_str).collect();
    let tracked = super::git::diff(root, &spec_refs, path, staging, limits, cancel, received_at)?;

    let mut complete = true;
    let mut untracked_files = 0usize;
    let mut binary_untracked: Vec<String> = Vec::new();
    let mut out = String::new();
    out.push_str(&format!(
        "# repository_diff base {base_source} = {base_token}\n\n"
    ));
    // Git would mark an edited submodule `-dirty`; the diff cannot ask (see `SUBMODULE_COMMIT_ONLY`), so
    // the reviewer must not read its absence as "no edits". Said for every head, because the converged
    // hook compares the served text with the committed change's.
    if root.join(".gitmodules").exists() {
        out.push_str(
            "# note: a submodule is shown only by the commit it points to; uncommitted edits inside \
             one are never checked\n\n",
        );
    }
    // Said for every head too, for the same reason.
    let marked = super::git::marked_files(root, path, limits, cancel, received_at)?;
    if marked.count > 0 {
        out.push_str(&marked_note(&marked));
    }
    out.push_str(&tracked.text);
    if compose_untracked {
        let (paths, listing_complete) =
            super::git::untracked_paths(root, limits, cancel, received_at)?;
        // Normalize the request path to git's slash form before comparing (f9): backslashes, a
        // leading `./`, embedded `.`/empty components (`src/./foo`, `src//foo`), and a trailing
        // slash are all valid but would never prefix-match git's normalized untracked paths
        // otherwise. Dropping every `.`/empty component leaves the canonical slash path; empty means
        // the whole tree — no narrowing.
        let norm: String = path
            .replace('\\', "/")
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect::<Vec<_>>()
            .join("/");
        let paths: Vec<String> = if norm.is_empty() {
            paths
        } else {
            // Match at that path or under it, on a path-component boundary so `src/foo` does not also
            // pull in `src/foobar` (f6). A directory listed as itself (`dir/`) also answers for what is
            // inside it.
            let prefix = format!("{norm}/");
            paths
                .into_iter()
                .filter(|p| {
                    *p == norm
                        || p.starts_with(&prefix)
                        || (p.ends_with('/') && norm.starts_with(p.as_str()))
                })
                .collect()
        };
        complete = listing_complete;
        // Name a junction instead of what is behind it: even the names of the files there can be from
        // outside the checkout. It arrives here as those files, or as `dir/` if Git was kept out.
        let mut links = super::git::Links::below(root);
        let mut linked = std::collections::BTreeSet::new();
        let paths: Vec<String> = paths
            .into_iter()
            .filter(|p| match links.above(p) {
                Ok(Some(link)) => {
                    linked.insert(link);
                    false
                }
                // Left for the read below to refuse.
                Ok(None) | Err(_) => true,
            })
            .collect();
        untracked_files = paths.len();
        if !paths.is_empty() || !linked.is_empty() {
            out.push_str("\n\n# untracked (new) files\n");
        }
        for link in &linked {
            complete = false;
            out.push_str(&format!(
                "\n=== {link} (a junction or symlink, not followed) ===\n"
            ));
        }
        for p in &paths {
            match read_untracked(root, p, limits) {
                Ok((content, truncated))
                    if hook.is_some_and(|h| h.matches(p))
                        && untracked_is_binary(&content, truncated) =>
                {
                    out.push_str(&format!("\n=== new binary file: {p} ===\n"));
                    binary_untracked.push(p.clone());
                }
                Ok((content, truncated)) => {
                    out.push_str(&format!("\n=== new file: {p} ===\n"));
                    out.push_str(&content);
                    out.push('\n');
                    if truncated {
                        complete = false;
                        out.push_str("… (content truncated)\n");
                    }
                }
                Err(_) => {
                    complete = false;
                    out.push_str(&format!("\n=== new file: {p} (unreadable, omitted) ===\n"));
                }
            }
        }
        if !complete {
            out.push_str("\n# note: untracked listing or contents were incomplete\n");
        }
    }
    // Generated text belongs to the whole change only; an index head is exploratory and never binds.
    let generated_head = match head {
        DiffEndpoint::Worktree => Some(None),
        DiffEndpoint::Head => Some(Some("HEAD")),
        DiffEndpoint::Commit(id) => Some(Some(id.as_str())),
        _ => None,
    };
    if let (Some(hook), Some(head_rev), true) = (hook, generated_head, path.is_empty()) {
        let derived = super::generated::derive(
            root,
            &base_token,
            head_rev,
            &binary_untracked,
            staging,
            hook,
            limits,
            cancel,
            received_at,
        );
        match derived {
            Ok(inputs) => {
                let deadline = Instant::now()
                    + child_budget(received_at)
                        .min(Duration::from_millis(limits.operation_timeout_ms));
                let mut digests = super::generated::Digests::new(
                    root,
                    hook.max_file_bytes,
                    limits,
                    cancel,
                    deadline,
                    None,
                );
                complete &= super::generated::compose(&mut out, &mut digests, hook, &inputs)
            }
            Err(_) => {
                complete = false;
                out.push_str(
                    "\n\n# generated text unavailable: binary files could not be listed\n",
                );
            }
        }
    }
    Ok(ComposedDiff {
        text: out,
        base_token,
        base_source,
        complete,
        files: tracked.files,
        insertions: tracked.insertions,
        deletions: tracked.deletions,
        untracked_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;

    #[test]
    fn diff_endpoints_accept_only_sentinels_and_full_ids() {
        // Base sentinels and a full id resolve; the working tree/index are not bases.
        assert!(matches!(
            DiffEndpoint::parse_base("branch-base"),
            Ok(DiffEndpoint::BranchBase)
        ));
        assert!(matches!(
            DiffEndpoint::parse_base("head"),
            Ok(DiffEndpoint::Head)
        ));
        assert!(matches!(
            DiffEndpoint::parse_base(&"a".repeat(40)),
            Ok(DiffEndpoint::Commit(_))
        ));
        assert!(matches!(
            DiffEndpoint::parse_base(&"b".repeat(64)),
            Ok(DiffEndpoint::Commit(_))
        ));
        // Head sentinels.
        assert!(matches!(
            DiffEndpoint::parse_head("worktree"),
            Ok(DiffEndpoint::Worktree)
        ));
        assert!(matches!(
            DiffEndpoint::parse_head("index"),
            Ok(DiffEndpoint::Index)
        ));

        // Symbolic refs, options, partial ids, and cross-role sentinels are all rejected — nothing
        // symbolic or option-shaped can reach git.
        for bad in [
            "main",
            "HEAD~3",
            "origin/main",
            "@{upstream}",
            "--output=/tmp/x",
            "-x",
            "abc123",
            &"g".repeat(40),
        ] {
            assert!(
                DiffEndpoint::parse_base(bad).is_err(),
                "base accepted {bad:?}"
            );
            assert!(
                DiffEndpoint::parse_head(bad).is_err(),
                "head accepted {bad:?}"
            );
        }
        // Cross-role: the working tree is not a base; branch-base is not a head.
        assert!(DiffEndpoint::parse_base("worktree").is_err());
        assert!(DiffEndpoint::parse_base("index").is_err());
        assert!(DiffEndpoint::parse_head("branch-base").is_err());
    }

    /// A bundle over a plain temp directory. `VcsKind::Perforce` because these fixtures are not
    /// Git repositories: the filesystem walk is the scan they are testing, and a Git bundle here
    /// would (correctly, since issue #86) refuse rather than walk a root Git does not recognise.
    /// `git_bundle` covers the other side.
    fn bundle(root: &Path) -> Bundle {
        bundle_for(root, VcsKind::Perforce)
    }

    fn git_bundle(root: &Path) -> Bundle {
        bundle_for(root, VcsKind::Git)
    }

    fn bundle_for(root: &Path, vcs: VcsKind) -> Bundle {
        let limits = Limits::default();
        Bundle {
            schema_version: super::super::SCHEMA_VERSION,
            nonce: "test-nonce".into(),
            root: fs::canonicalize(root)
                .unwrap()
                .to_string_lossy()
                .to_string(),
            vcs,
            change_label: "working tree".into(),
            status_summary: "clean".into(),
            change: Some("abcdef".into()),
            limits: limits.clone(),
            initial_stamp: initial_stamp(root, &limits, vcs),
            page_bytes_ceiling: None,
            worktree_autocrlf: None,
            worktree_lfs: false,
            capture_hook: None,
            perforce: None,
        }
    }

    /// Issue #167: a companion repository's server runs under its own nonce, so a cursor minted by
    /// one server is unknown to another and refused, instead of silently continuing that server's
    /// own operation. With a shared nonce the two would mint identical tokens.
    #[test]
    fn a_cursor_from_another_server_is_refused_when_the_nonces_differ() {
        let dir_a = temp_dir("evidence-cursor-a");
        let dir_b = temp_dir("evidence-cursor-b");
        let with_nonce = |root: &Path, nonce: &str| {
            let mut b = bundle(root);
            b.nonce = nonce.into();
            Core::new(b).unwrap()
        };
        let page = |core: &mut Core| {
            core.call("repository_change", &json!({"limit_bytes": 2}))
                .unwrap()["cursor"]
                .as_str()
                .expect("a first page leaves a cursor")
                .to_string()
        };

        let mut primary = with_nonce(dir_a.as_path(), "rv-1-1");
        let mut companion = with_nonce(dir_b.as_path(), "rv-1-1-c-assets");
        let cursor = page(&mut primary);
        page(&mut companion);
        assert!(
            companion
                .call("repository_change", &json!({ "cursor": cursor }))
                .is_err(),
            "a primary cursor must not continue the companion's operation"
        );

        // The hazard this guards against: under one shared nonce the same token exists on both.
        let mut shared_a = with_nonce(dir_a.as_path(), "rv-1-1");
        let mut shared_b = with_nonce(dir_b.as_path(), "rv-1-1");
        let cursor = page(&mut shared_a);
        page(&mut shared_b);
        assert!(shared_b
            .call("repository_change", &json!({ "cursor": cursor }))
            .is_ok());
    }

    /// Issue #151: a search reports what it covered, and one that runs out of its slice answers with
    /// a partial result rather than an error.
    #[test]
    fn a_search_reports_its_coverage_and_answers_partially_when_its_slice_ends() {
        let dir = temp_dir("evidence-search-slice");
        for i in 0..5 {
            fs::write(dir.as_path().join(format!("f{i}.txt")), "needle\n").unwrap();
        }
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let whole = core
            .call("repository_search", &json!({"query":"needle"}))
            .unwrap();
        assert_eq!(whole["matches"].as_array().unwrap().len(), 5);
        assert_eq!(whole["files_searched"], 5);
        assert_eq!(whole["files_unsearched"], 0);
        assert_eq!(whole["listing_complete"], true);
        assert_eq!(whole["time_limited"], false);
        assert_eq!(whole["complete"], true);

        core.search_slice = Duration::ZERO;
        let cut = core
            .call("repository_search", &json!({"query":"needle"}))
            .unwrap();
        assert_eq!(cut["time_limited"], true);
        assert_eq!(cut["complete"], false);
        assert_eq!(cut["files_searched"], 0);
    }

    /// A request whose budget was spent waiting behind concurrent calls says so, instead of starting
    /// a search it cannot finish.
    #[test]
    fn a_search_whose_budget_was_spent_queued_explains_itself() {
        let dir = temp_dir("evidence-search-queued");
        fs::write(dir.as_path().join("a.txt"), "needle\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let queued =
            Instant::now() - Duration::from_millis(REQUEST_BUDGET_MS - SEARCH_RESERVE_MS + 500);
        let err = core
            .call_with_receipt("repository_search", &json!({"query":"needle"}), queued)
            .unwrap_err();
        assert_eq!(err.code, "deadline_exceeded");
        assert!(err.message.contains("concurrent"), "{}", err.message);
    }

    #[test]
    fn the_stop_point_is_one_slice_but_never_past_the_reserve() {
        let now = Instant::now();
        let slice = Duration::from_millis(SEARCH_SLICE_MS);
        assert_eq!(search_stop_at(now, now, slice), now + slice);
        let late = now + Duration::from_millis(REQUEST_BUDGET_MS - SEARCH_RESERVE_MS - 1_000);
        assert_eq!(
            search_stop_at(now, late, slice),
            now + Duration::from_millis(REQUEST_BUDGET_MS - SEARCH_RESERVE_MS)
        );
    }

    #[test]
    fn a_walk_past_its_stop_point_returns_what_it_found_as_incomplete() {
        let dir = temp_dir("evidence-walk-stop");
        fs::write(dir.as_path().join("a.txt"), "x").unwrap();
        let root = fs::canonicalize(dir.as_path()).unwrap();
        let cancel = AtomicBool::new(false);
        let (files, complete) = walk_files(
            &root,
            &root,
            &Limits::default(),
            &cancel,
            Instant::now(),
            Instant::now() - Duration::from_millis(1),
        )
        .unwrap();
        assert!(files.is_empty() && !complete);
    }

    #[test]
    fn perforce_history_revision_and_diff_without_access_say_why() {
        // A Perforce bundle whose workspace could not be resolved answers each tool with the reason,
        // and argument errors are still reported first where they apply (issue #183).
        let dir = temp_dir("evidence-p4-noaccess");
        let mut core = Core::new(bundle_for(dir.as_path(), VcsKind::Perforce)).unwrap();
        for (tool, args) in [
            ("repository_history", json!({})),
            ("repository_revision", json!({"id":"12"})),
            ("repository_diff", json!({"path":"a.txt","base":"12"})),
        ] {
            let err = core.call(tool, &args).unwrap_err();
            assert_eq!(err.code, "provider_unavailable", "{tool}: {}", err.message);
        }
        let err = core
            .call("repository_revision", &json!({"id":"abc"}))
            .unwrap_err();
        assert_eq!(err.code, "invalid_arguments");
        let err = core.call("repository_diff", &json!({})).unwrap_err();
        assert_eq!(err.code, "invalid_arguments");
        assert!(err.message.contains("repository_change"), "{}", err.message);
    }

    /// Live Perforce history/revision/diff (issue #183), driven by test-perforce-evidence.ps1 on a
    /// disposable p4d. `CROSS_REVIEW_P4_TEST_EVIDENCE` names the two submitted changelists that
    /// edited `a.txt`, a pending changelist holding a third edit of it, and a shelved changelist
    /// editing `b.txt` (`first,second,pending,shelved`; issue #188).
    #[test]
    fn live_perforce_history_revision_and_diff() {
        let (Ok(changes), Ok(cwd)) = (
            std::env::var("CROSS_REVIEW_P4_TEST_EVIDENCE"),
            std::env::var("CROSS_REVIEW_P4_TEST_CWD"),
        ) else {
            eprintln!("skipping live Perforce evidence test: set CROSS_REVIEW_P4_TEST_EVIDENCE");
            return;
        };
        let [first, second, pending, shelved] = changes.split(',').collect::<Vec<_>>()[..] else {
            panic!("expected first,second,pending,shelved: {changes}");
        };
        let root = Path::new(&cwd);
        let cancel = AtomicBool::new(false);
        let mut bundle = bundle_for(root, VcsKind::Perforce);
        bundle.perforce =
            Some(crate::vcs::perforce::evidence_access(root, &cancel).expect("access"));
        let mut core = Core::new(bundle).unwrap();

        let history = core
            .call("repository_history", &json!({"path":"a.txt"}))
            .unwrap();
        let ids: Vec<&str> = history["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [second, first], "{history}");
        let older = core
            .call(
                "repository_history",
                &json!({"path":"a.txt","before":second}),
            )
            .unwrap();
        assert_eq!(older["commits"].as_array().unwrap().len(), 1, "{older}");

        let content = core
            .call("repository_revision", &json!({"id":first,"path":"a.txt"}))
            .unwrap();
        assert_eq!(content["content"], "version one\n", "{content}");
        let described = core
            .call("repository_revision", &json!({"id":second}))
            .unwrap();
        let described = described["content"].as_str().unwrap();
        assert!(described.contains("Second edit"), "{described}");
        assert!(described.contains("+version two"), "{described}");

        let across = core
            .call(
                "repository_diff",
                &json!({"path":"a.txt","base":first,"head":second}),
            )
            .unwrap();
        let across = across["diff"].as_str().unwrap();
        assert!(
            across.contains("-version one") && across.contains("+version two"),
            "{across}"
        );
        let workspace = core
            .call("repository_diff", &json!({"path":"a.txt","base":second}))
            .unwrap();
        let workspace = workspace["diff"].as_str().unwrap();
        assert!(
            workspace.contains("-version two") && workspace.contains("+version three"),
            "{workspace}"
        );

        // Issue #188: a pending changelist is never read as the submitted revision below it. One
        // that is not shelved is refused with what to use instead; a shelved one is its shelf.
        let refused = core
            .call(
                "repository_diff",
                &json!({"path":"a.txt","base":second,"head":pending}),
            )
            .unwrap_err();
        assert_eq!(refused.code, "invalid_arguments", "{}", refused.message);
        assert!(
            refused.message.contains("omit 'head'"),
            "{}",
            refused.message
        );
        let refused = core
            .call("repository_diff", &json!({"path":"a.txt","base":pending}))
            .unwrap_err();
        assert_eq!(refused.code, "invalid_arguments", "{}", refused.message);
        let refused = core
            .call("repository_revision", &json!({"id":pending,"path":"a.txt"}))
            .unwrap_err();
        assert_eq!(refused.code, "invalid_arguments", "{}", refused.message);
        assert!(
            refused.message.contains("repository_read"),
            "{}",
            refused.message
        );
        // With no path too: describe would list its files with no diffs, as if it edited nothing.
        let refused = core
            .call("repository_revision", &json!({"id":pending}))
            .unwrap_err();
        assert_eq!(refused.code, "invalid_arguments", "{}", refused.message);
        assert!(
            refused.message.contains("repository_change"),
            "{}",
            refused.message
        );
        let shelf = core
            .call(
                "repository_diff",
                &json!({"path":"b.txt","base":first,"head":shelved}),
            )
            .unwrap();
        let shelf = shelf["diff"].as_str().unwrap();
        assert!(
            shelf.contains("-bee") && shelf.contains("+bee shelved"),
            "{shelf}"
        );
        let shelf_file = core
            .call("repository_revision", &json!({"id":shelved,"path":"b.txt"}))
            .unwrap();
        assert_eq!(
            shelf_file["content"],
            "bee shelved
",
            "{shelf_file}"
        );
        let shelf_described = core
            .call("repository_revision", &json!({"id":shelved}))
            .unwrap();
        let shelf_described = shelf_described["content"].as_str().unwrap();
        assert!(
            shelf_described.contains("+bee shelved"),
            "{shelf_described}"
        );
        let missing = core
            .call("repository_revision", &json!({"id":"999999"}))
            .unwrap_err();
        assert_eq!(missing.code, "invalid_arguments", "{}", missing.message);
        eprintln!("PASS: live Perforce history, revision and diff");
    }

    #[test]
    fn read_list_search_and_change_are_bounded_and_paged() {
        let dir = temp_dir("evidence-core");
        fs::write(dir.as_path().join("a.txt"), "alpha\nbeta alpha\n").unwrap();
        fs::create_dir(dir.as_path().join("sub")).unwrap();
        fs::write(dir.as_path().join("sub").join("b.txt"), "alpha\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let listed = core.call("repository_list", &json!({"limit":1})).unwrap();
        assert_eq!(listed["entries"].as_array().unwrap().len(), 1);
        assert!(listed["truncated"].as_bool().unwrap());
        let searched = core
            .call("repository_search", &json!({"query":"alpha","limit":2}))
            .unwrap();
        assert_eq!(searched["matches"].as_array().unwrap().len(), 2);
        let search_cursor = searched["cursor"].as_str().unwrap();
        let searched_tail = core
            .call(
                "repository_search",
                &json!({"cursor":search_cursor,"limit":2}),
            )
            .unwrap();
        assert_eq!(searched_tail["matches"].as_array().unwrap().len(), 1);
        assert_eq!(searched_tail["complete"], true);
        let read = core
            .call(
                "repository_read",
                &json!({"path":"a.txt","start_line":2,"line_count":1}),
            )
            .unwrap();
        assert_eq!(read["lines"][0]["text"], "beta alpha");
        let first = core
            .call("repository_change", &json!({"limit_bytes":3}))
            .unwrap();
        assert_eq!(first["content"], "abc");
        let cursor = first["cursor"].as_str().unwrap();
        let second = core
            .call(
                "repository_change",
                &json!({"cursor":cursor,"limit_bytes":3}),
            )
            .unwrap();
        assert_eq!(second["content"], "def");
        assert_eq!(second["complete"], true);
    }

    #[test]
    fn rejects_parent_absolute_ads_and_devices() {
        let dir = temp_dir("evidence-paths");
        fs::write(dir.as_path().join("ok.txt"), "ok").unwrap();
        fs::create_dir(dir.as_path().join(".git")).unwrap();
        fs::write(dir.as_path().join(".git").join("config"), "secret").unwrap();
        let core = Core::new(bundle(dir.as_path())).unwrap();
        for bad in [
            "../x",
            r"C:\Windows\win.ini",
            "ok.txt:secret",
            "NUL",
            "COM1.txt",
            ".git/config",
        ] {
            // The free resolver is what every bounded worker calls; `Core` no longer wraps it.
            let limit = core.bundle.limits.max_path_bytes as usize;
            assert!(
                resolve_existing_bounded(&core.root, limit, bad, false).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn listing_and_search_never_follow_a_junction() {
        let dir = temp_dir("evidence-junction-root");
        let outside = temp_dir("evidence-junction-outside");
        fs::write(outside.as_path().join("secret.txt"), "outside-secret").unwrap();
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let link = dir.as_path().join("escape");
        let made = std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.as_path())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !made {
            eprintln!("skipping: could not create junction");
            return;
        }
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let listed = core.call("repository_list", &json!({})).unwrap();
        assert_eq!(listed["entries"][0]["type"], "link");
        let searched = core
            .call("repository_search", &json!({"query":"outside-secret"}))
            .unwrap();
        assert!(searched["matches"].as_array().unwrap().is_empty());
        assert!(core
            .call("repository_read", &json!({"path":"escape/secret.txt"}))
            .is_err());
    }

    #[test]
    fn omitted_arguments_can_be_an_empty_object() {
        let dir = temp_dir("evidence-scope");
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        assert_eq!(
            core.call("repository_scope", &json!({})).unwrap()["nonce"],
            "test-nonce"
        );
    }

    #[test]
    fn drift_stamp_is_observed_once_per_service_turn() {
        let dir = temp_dir("evidence-drift-cache");
        fs::write(dir.as_path().join("before.txt"), "before").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();

        fs::write(dir.as_path().join("after.txt"), "after").unwrap();
        let first = core.call("repository_scope", &json!({})).unwrap();
        assert_eq!(first["drifted"], true);
        let observed = first["current_stamp"].clone();

        fs::write(dir.as_path().join("later.txt"), "later").unwrap();
        let second = core.call("repository_scope", &json!({})).unwrap();
        assert_eq!(second["current_stamp"], observed);
        assert_eq!(second["drifted"], true);
    }

    /// A walk pool of this test module's own, with headroom. The production pool is capped at two
    /// because the service is serial: one worker to serve the turn and one of headroom. A test
    /// harness is not serial, so tests that only *use* a walk (rather than testing the pool) draw
    /// on this instead, or they refuse each other with `read_unavailable` — the cross-test
    /// interference `a_stalled_walk_cannot_starve_reads` already warns about.
    static ISOLATED_WALK_LIVE: AtomicUsize = AtomicUsize::new(0);
    static ISOLATED_WALK: ReadWatchdog = ReadWatchdog {
        budget: Duration::from_millis(REQUEST_BUDGET_MS),
        attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
        backoff: Duration::ZERO,
        max_attempts: 1,
        live: &ISOLATED_WALK_LIVE,
        cap: 64,
    };

    fn junction(link: &Path, target: &Path) -> bool {
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        std::process::Command::new(format!(r"{system}\System32\cmd.exe"))
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    // Git's answer is untrusted input. `walk_files` never yields a path under an excluded
    // directory name, never follows a reparse point (its own or an ancestor's), and never yields
    // anything but a regular file -- and its results are read without re-resolution. Every one of
    // those checks has to survive the move to an enumeration (issue #86, finding f2).
    #[test]
    fn git_paths_keep_every_check_the_walk_applies() {
        let dir = temp_dir("evidence-accept");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("keep.txt"), "keep").unwrap();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist").join("excluded.txt"), "no").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("nested.txt"), "yes").unwrap();
        fs::create_dir(root.join("plain-dir")).unwrap();

        let outside = temp_dir("evidence-accept-outside");
        fs::write(outside.as_path().join("secret.txt"), "secret").unwrap();
        let linked = junction(&root.join("link"), outside.as_path());

        let mut listed = vec![
            "keep.txt".to_string(),
            "sub/nested.txt".to_string(),
            // Nothing stops a repository tracking files under an excluded directory name.
            "dist/excluded.txt".to_string(),
            // A gitlink for an uninitialised submodule, and a plain directory: neither is a file.
            "plain-dir".to_string(),
            // A corrupt index entry.
            "../escape.txt".to_string(),
            // Enumerated, then deleted before the stat.
            "vanished.txt".to_string(),
        ];
        if linked {
            listed.push("link/secret.txt".to_string());
        }
        listed.sort();

        let cancel = AtomicBool::new(false);
        let (accepted, dropped) = accept_git_paths(&root, &listed, 4096, &cancel, None).unwrap();
        let kept: Vec<&str> = accepted.iter().map(|a| a.relative.as_str()).collect();
        assert_eq!(kept, ["keep.txt", "sub/nested.txt", "vanished.txt"]);
        assert!(dropped, "dropping paths must clear the completeness flag");
        assert!(
            accepted
                .iter()
                .any(|a| a.relative == "vanished.txt" && a.meta.is_none()),
            "a path that disappeared before the stat is recorded, not fatal"
        );
        if !linked {
            eprintln!("note: junction could not be created; the ancestor check was not exercised");
        }
    }

    #[test]
    fn a_stamp_over_an_enumeration_tracks_only_what_it_enumerated() {
        let dir = temp_dir("evidence-git-stamp");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("tracked.txt"), "one").unwrap();
        fs::write(root.join("ignored.txt"), "one").unwrap();
        let listed = ["tracked.txt".to_string()];
        let cancel = AtomicBool::new(false);
        let stamp = |root: &Path| {
            let (accepted, _) = accept_git_paths(root, &listed, 4096, &cancel, None).unwrap();
            let rows: Vec<String> = accepted
                .iter()
                .map(|a| stamp_row(&a.relative, a.meta.as_ref()))
                .collect();
            digest_rows(&rows).unwrap()
        };
        let before = stamp(&root);

        fs::write(root.join("ignored.txt"), "a much longer body").unwrap();
        assert_eq!(
            stamp(&root),
            before,
            "a file outside the enumeration is not drift"
        );

        fs::write(root.join("tracked.txt"), "a much longer body").unwrap();
        assert_ne!(stamp(&root), before, "an enumerated file changing is drift");
    }

    // The rule that decides whether a scan may fall back to walking the whole tree. Only a missing
    // binary may: every other failure means Git is here and did not answer, and the walk is the
    // 400,000-file scan issue #86 exists to avoid -- for a timeout, a corrupt index and a
    // permissions failure alike.
    #[test]
    fn only_a_missing_git_binary_sends_a_scan_to_the_filesystem() {
        assert!(matches!(
            scan_source(Err(super::super::git::GitFailure::NoGit)),
            ScanSource::Filesystem
        ));
        for failure in [
            super::super::git::GitFailure::Failed(EvidenceError::new(
                "provider_failed",
                "exit 128",
            )),
            super::super::git::GitFailure::OutOfTime(EvidenceError::new(
                "deadline_exceeded",
                "slow",
            )),
        ] {
            assert!(matches!(scan_source(Err(failure)), ScanSource::Refused(_)));
        }
        assert!(matches!(
            scan_source(Ok(super::super::git::Enumeration {
                paths: vec!["a".into()],
                complete: false,
            })),
            ScanSource::Git(_, false)
        ));
    }

    // A tree bigger than the budget used to refuse the whole review here.
    #[test]
    fn a_tree_over_the_file_budget_yields_unknown_drift_rather_than_an_error() {
        let dir = temp_dir("evidence-stamp-budget");
        fs::write(dir.as_path().join("a.txt"), "a").unwrap();
        fs::write(dir.as_path().join("b.txt"), "b").unwrap();
        let limits = Limits {
            max_files: 1,
            ..Default::default()
        };
        let drift = initial_stamp(dir.as_path(), &limits, VcsKind::Perforce);
        assert!(matches!(drift, Drift::Unavailable { .. }), "{drift:?}");
    }

    // Unknown drift must reach the reviewer as unknown, with a reason, on both tools that carry
    // it -- `repository_scope` is recommended to the reviewer, not required, so a read that says
    // only `null` explains nothing. The Git bundle over a non-repository is the realistic way to
    // reach an unavailable observation without a git repository in the test.
    #[test]
    fn an_unobservable_stamp_reads_as_unknown_and_is_observed_once() {
        let dir = temp_dir("evidence-unknown-drift");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new_without_layout(git_bundle(dir.as_path())).unwrap();
        core.walk_watchdog = &ISOLATED_WALK;

        let read = core
            .call("repository_read", &json!({"path":"a.txt"}))
            .unwrap();
        assert_eq!(read["drifted"], Value::Null);
        assert!(read["drift_unavailable"]
            .as_str()
            .is_some_and(|r| !r.is_empty()));
        assert!(
            core.observed_stamp.is_some(),
            "an unavailable observation is cached like any other, not re-run on every read"
        );

        let scope = core.call("repository_scope", &json!({})).unwrap();
        assert_eq!(scope["drifted"], Value::Null);
        assert_eq!(scope["initial_stamp"], Value::Null);
        assert_eq!(scope["current_stamp"], Value::Null);
        assert!(scope["drift_unavailable"].as_str().is_some());
        assert!(scope["scan_scope"]
            .as_str()
            .is_some_and(|s| s.contains("Git")));
    }

    // Issue #114 (f1): the served-page ceiling bounds the JSON-ENCODED bytes of every page below
    // what the reviewer requested, without rejecting the request, so a reviewer whose MCP client
    // caps the *serialized* tool result is instead paged in slices it can consume. Exercised
    // through `repository_change` (no git needed); diff/revision share the one `page_end` seam.
    #[test]
    fn a_page_ceiling_bounds_the_encoded_size_of_every_served_page() {
        let ceiling: usize = 24 * 1024;

        // Page the whole `change` at once (limit_bytes at the request maximum) and collect every
        // served content page. The request is honoured, just paged.
        fn page_all(change: String, ceiling: usize) -> Vec<String> {
            let dir = temp_dir("evidence-page-ceiling");
            let bundle = Bundle::create(
                dir.as_path(),
                crate::config::Vcs::Perforce,
                "nonce-ceil",
                "working tree".into(),
                "captured".into(),
                Some(change),
                Some(ceiling as u32),
                Limits::default(),
            )
            .unwrap();
            let mut core = Core::new(bundle).unwrap();
            let mut resp = core
                .call(
                    "repository_change",
                    &json!({"limit_bytes": super::Limits::default().max_change_bytes}),
                )
                .unwrap();
            let mut pages = vec![resp["content"].as_str().unwrap().to_string()];
            while resp["complete"] == json!(false) {
                let cursor = resp["cursor"].as_str().unwrap().to_string();
                resp = core
                    .call("repository_change", &json!({ "cursor": cursor }))
                    .unwrap();
                pages.push(resp["content"].as_str().unwrap().to_string());
            }
            pages
        }

        // Plain text (encoded == raw): pages span the change and reassemble it whole.
        let plain = "x".repeat(100 * 1024);
        let pages = page_all(plain.clone(), ceiling);
        assert!(
            pages.len() > 1,
            "a change several ceilings wide must span pages"
        );
        for p in &pages {
            assert!(
                super::json_escaped_len(p) <= ceiling,
                "encoded page {} exceeds ceiling",
                super::json_escaped_len(p)
            );
        }
        assert_eq!(pages.concat(), plain, "the whole change is reassembled");

        // Escape-heavy text: every byte is a quote, which serialises to two bytes. A raw-byte clamp
        // would serve ~24 KiB raw that becomes ~48 KiB encoded and gets diverted; the encoded bound
        // instead serves ~12 KiB raw so the ENCODED page still fits, and it still reassembles whole.
        let quotes = "\"".repeat(100 * 1024);
        let qpages = page_all(quotes.clone(), ceiling);
        for p in &qpages {
            assert!(
                super::json_escaped_len(p) <= ceiling,
                "encoded quote page {} exceeds ceiling",
                super::json_escaped_len(p)
            );
            assert!(
                p.len() <= ceiling / 2,
                "raw quote page {} should be about half the ceiling (each char encodes to two bytes)",
                p.len()
            );
        }
        assert_eq!(
            qpages.concat(),
            quotes,
            "the whole escape-heavy change is reassembled"
        );
    }

    // Issue #114 (f2): repository_read's window is bounded by the same encoded ceiling, so a large
    // file read is not diverted by a capped MCP client. It has no cursor, so a short window is
    // signalled through `truncated`/`complete`, which the reviewer continues from with `start_line`.
    #[test]
    fn a_page_ceiling_bounds_the_repository_read_window() {
        let dir = temp_dir("evidence-read-ceiling");
        let ceiling: usize = 24 * 1024;
        // 5,000 lines of 100 chars ~= 500 KiB, far past the ceiling.
        let body = (0..5000)
            .map(|i| format!("line {i:04} {}", "abcdefghij".repeat(9)))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(dir.as_path().join("big.txt"), &body).unwrap();
        let bundle = Bundle::create(
            dir.as_path(),
            crate::config::Vcs::Perforce,
            "nonce-read-ceil",
            "working tree".into(),
            "captured".into(),
            None,
            Some(ceiling as u32),
            Limits::default(),
        )
        .unwrap();
        let mut core = Core::new(bundle).unwrap();
        // Ask for the whole file (line_count at the max). The read is honoured but the window is
        // capped, so it comes back short and marked truncated rather than diverted.
        let resp = core
            .call(
                "repository_read",
                &json!({"path":"big.txt","line_count": super::Limits::default().max_lines}),
            )
            .unwrap();
        assert_eq!(resp["truncated"], json!(true));
        assert_eq!(resp["complete"], json!(false));
        let lines = resp["lines"].as_array().unwrap();
        assert!(!lines.is_empty(), "at least one line is always returned");
        assert!(
            lines.len() < 5000,
            "the window must be cut short of the whole file"
        );
        // The encoded size of the returned lines fits the ceiling.
        let encoded: usize = lines
            .iter()
            .map(|l| super::json_escaped_len(l["text"].as_str().unwrap()) + 32)
            .sum();
        assert!(
            encoded <= ceiling,
            "encoded read window {encoded} exceeds ceiling"
        );
    }

    // Issue #114 (f2 turn 2): a lone line under the raw `max_line_bytes` cap but over the encoded
    // ceiling (here 15,000 quotes: 15 KB raw, ~30 KB escaped) must not be served whole and diverted.
    // The one forced line is truncated to fit and the read is marked not-complete, rather than lost.
    #[test]
    fn a_single_over_ceiling_line_is_truncated_not_served_oversized() {
        let dir = temp_dir("evidence-read-line-ceiling");
        let ceiling: usize = 24 * 1024;
        fs::write(dir.as_path().join("one.txt"), "\"".repeat(15_000)).unwrap();
        let bundle = Bundle::create(
            dir.as_path(),
            crate::config::Vcs::Perforce,
            "nonce-line-ceil",
            "working tree".into(),
            "captured".into(),
            None,
            Some(ceiling as u32),
            Limits::default(),
        )
        .unwrap();
        let mut core = Core::new(bundle).unwrap();
        let resp = core
            .call("repository_read", &json!({"path":"one.txt"}))
            .unwrap();
        // The whole file is one line, yet the read is not complete: its single line was cut to fit.
        assert_eq!(resp["complete"], json!(false));
        assert_eq!(resp["truncated"], json!(true));
        let lines = resp["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        let text = lines[0]["text"].as_str().unwrap();
        assert!(
            text.len() < 15_000,
            "the oversized line must be truncated, got {} chars",
            text.len()
        );
        assert!(
            super::json_escaped_len(text) <= ceiling,
            "the truncated line's encoded size {} must fit the ceiling",
            super::json_escaped_len(text)
        );
    }

    // Issue #190: a line window is served from a text file over the per-file cap instead of the
    // whole file being refused. Its digest and line count are null until a read reaches the end.
    #[test]
    fn a_line_window_is_read_from_a_file_over_the_per_file_cap() {
        let dir = temp_dir("evidence-read-over-cap");
        let body = "// synthetic fixture\n".repeat(60_000);
        assert!(body.len() > Limits::default().max_file_bytes as usize);
        fs::write(dir.as_path().join("large.cpp"), &body).unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();

        let head = core
            .call(
                "repository_read",
                &json!({"path":"large.cpp","start_line":1,"line_count":3}),
            )
            .unwrap();
        assert_eq!(head["lines"].as_array().unwrap().len(), 3);
        assert_eq!(
            head["lines"][2],
            json!({"line":3,"text":"// synthetic fixture"})
        );
        assert_eq!(head["bytes"], json!(body.len()));
        assert_eq!(head["complete"], json!(false));
        assert_eq!(head["sha256"], Value::Null);
        assert_eq!(head["total_lines"], Value::Null);

        let tail = core
            .call(
                "repository_read",
                &json!({"path":"large.cpp","start_line":59_999,"line_count":10}),
            )
            .unwrap();
        assert_eq!(tail["lines"].as_array().unwrap().len(), 2);
        assert_eq!(tail["lines"][1]["line"], json!(60_000));
        assert_eq!(tail["complete"], json!(true));
        assert_eq!(tail["total_lines"], json!(60_000));
        assert_eq!(
            tail["sha256"],
            json!(
                crate::digest::Fingerprint::of(body.as_bytes())
                    .unwrap()
                    .sha256
            )
        );
    }

    // The windowed scan splits lines exactly as the whole-file read does: compare the two on the
    // same files, with the cap forced below every file so the scan always runs.
    #[test]
    fn a_windowed_scan_matches_the_whole_file_read() {
        let dir = temp_dir("evidence-read-scan-parity");
        let mut small = bundle(dir.as_path());
        small.limits.max_file_bytes = 1;
        let mut whole = Core::new(bundle(dir.as_path())).unwrap();
        let mut scanned = Core::new(small).unwrap();
        let cases = [
            "a\r\nb\n",
            "a\nb",
            "a\n\n",
            "\r",
            "x\n\r",
            "\n\nz",
            "héllo\nwörld ✓\n😀",
        ];
        for (i, content) in cases.iter().enumerate() {
            let name = format!("f{i}.txt");
            fs::write(dir.as_path().join(&name), content).unwrap();
            for (start, count) in [(1, 1), (1, 10), (2, 1), (2, 5), (3, 1), (5, 2)] {
                let args = json!({"path":name,"start_line":start,"line_count":count});
                let w = whole.call("repository_read", &args).unwrap();
                let s = scanned.call("repository_read", &args).unwrap();
                let at = format!("{content:?} at {start}+{count}");
                assert_eq!(s["lines"], w["lines"], "{at}");
                assert_eq!(s["complete"], w["complete"], "{at}");
                assert_eq!(s["bytes"], w["bytes"], "{at}");
                if s["complete"] == json!(true) {
                    assert_eq!(s["total_lines"], w["total_lines"], "{at}");
                    assert_eq!(s["sha256"], w["sha256"], "{at}");
                }
            }
        }
    }

    // The scan refuses what the whole-file read refuses, in the bytes it reads; bytes past the
    // window are not read, so they cannot refuse it.
    #[test]
    fn a_windowed_scan_refuses_binary_non_utf8_and_long_lines_it_reads() {
        let dir = temp_dir("evidence-read-scan-refusals");
        let mut small = bundle(dir.as_path());
        small.limits.max_file_bytes = 1;
        small.limits.max_line_bytes = 8;
        let mut core = Core::new(small).unwrap();
        let mut code = |content: &[u8], start: usize| {
            fs::write(dir.as_path().join("f.txt"), content).unwrap();
            core.call(
                "repository_read",
                &json!({"path":"f.txt","start_line":start,"line_count":1}),
            )
            .err()
            .map(|e| e.code)
        };
        assert_eq!(code(b"a\0\nb\n", 2), Some("binary"));
        assert_eq!(code(b"\xff\nb\n", 2), Some("non_utf8"));
        assert_eq!(code(b"a\nb\n\xe2\x9c", 3), Some("non_utf8"));
        assert_eq!(code(b"a\n0123456789\n", 2), Some("line_too_long"));
        // An over-cap line before the window is skipped, not refused, as in a whole-file read.
        assert_eq!(code(b"0123456789\nb\n", 2), None);
        assert_eq!(code(b"a\nb\0\xff", 1), None);
    }

    #[test]
    fn utf8_feed_accepts_valid_text_split_anywhere() {
        let text = "aé✓😀z".as_bytes();
        for cut in 0..=text.len() {
            for second in cut..=text.len() {
                let mut carry = Vec::new();
                assert!(utf8_feed(&mut carry, &text[..cut]));
                assert!(utf8_feed(&mut carry, &text[cut..second]));
                assert!(utf8_feed(&mut carry, &text[second..]));
                assert!(carry.is_empty(), "cut at {cut}/{second}");
            }
        }
        let mut carry = Vec::new();
        assert!(utf8_feed(&mut carry, b"\xe2\x9c"));
        assert!(!utf8_feed(&mut carry, b"a"));
        assert!(!utf8_feed(&mut Vec::new(), b"\xc3\x28"));
    }

    /// Issue #218: the service pins its own root, under the exact spelling it passes to every git
    /// call, so a `core.worktree` added after startup does not redirect what it lists.
    #[test]
    fn the_service_pins_its_root_against_a_later_core_worktree() {
        if crate::reviewer::on_path("git").is_none() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = temp_dir("evidence-service-pin");
        let base = fs::canonicalize(dir.as_path()).unwrap();
        let (root, other) = (base.join("r"), base.join("other"));
        let git = |cwd: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "NUL")
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        for d in [&root, &other] {
            fs::create_dir(d).unwrap();
            git(d, &["init", "-q"]);
        }
        fs::write(root.join("mine.txt"), "x\n").unwrap();
        fs::write(other.join("theirs.txt"), "x\n").unwrap();
        let core = Core::new(git_bundle(&root)).unwrap();
        git(&root, &["config", "core.worktree", other.to_str().unwrap()]);
        let untracked = super::super::git::untracked_paths(
            &core.root,
            &Limits::default(),
            &AtomicBool::new(false),
            Instant::now(),
        )
        .unwrap()
        .0;
        assert_eq!(untracked, ["mine.txt"]);
    }

    // Git present, root not a work tree: the scan refuses rather than quietly walking a tree the
    // caller declared to be Git. Surfacing the misconfiguration beats scanning the wrong thing.
    #[test]
    fn a_git_root_git_rejects_refuses_the_search_rather_than_walking_it() {
        if crate::reviewer::on_path("git").is_none() {
            eprintln!("skipping: git is not on PATH");
            return;
        }
        let dir = temp_dir("evidence-not-a-worktree");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new_without_layout(git_bundle(dir.as_path())).unwrap();
        core.walk_watchdog = &ISOLATED_WALK;
        // Any refusal is the point. The failure this guards against is the opposite: a *successful*
        // search, which here could only come from having walked the filesystem after Git declined.
        let result = core.call("repository_search", &json!({"query":"hello"}));
        assert!(
            result.is_err(),
            "a Git root Git rejects must not silently fall back to the walk: {result:?}"
        );
    }

    // A path that is *gone* is an observation; a path that could not be looked at is a hole. The
    // first belongs in the stamp, the second must clear completeness -- and a stamp taken over a
    // set that lost paths is not comparable with one that did not, so it is refused outright.
    #[test]
    fn an_unreadable_path_is_a_hole_and_a_missing_one_is_an_observation() {
        let dir = temp_dir("evidence-dropped");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("here.txt"), "here").unwrap();
        let cancel = AtomicBool::new(false);

        let listed = ["here.txt".to_string(), "gone.txt".to_string()];
        let (accepted, dropped) = accept_git_paths(&root, &listed, 4096, &cancel, None).unwrap();
        assert_eq!(accepted.len(), 2);
        assert!(
            !dropped,
            "a file the enumeration named and that is absent is an observation, not a lost path"
        );

        // A directory in the file's place: `symlink_metadata` succeeds but it is not a regular
        // file, which is the same class of hole as an unreadable one.
        fs::create_dir(root.join("wrong-kind")).unwrap();
        let listed = ["here.txt".to_string(), "wrong-kind".to_string()];
        let (accepted, dropped) = accept_git_paths(&root, &listed, 4096, &cancel, None).unwrap();
        assert_eq!(accepted.len(), 1);
        assert!(dropped);

        // And a stamp over a set with a hole in it is refused rather than hashed.
        let stamped = run_bounded_stamp(
            Pools::current().stamp,
            &root,
            &Limits::default(),
            Some(listed.to_vec()),
            &Arc::new(AtomicBool::new(false)),
            Instant::now(),
        );
        assert_eq!(stamped.unwrap_err().code, "read_failed");
    }

    // A cancelled request must not leave an observation behind -- not a stamp, and not an
    // `Unavailable` the next request would trust as "we looked and could not tell".
    #[test]
    fn a_cancelled_scan_is_an_error_rather_than_an_observation() {
        let dir = temp_dir("evidence-cancelled-scan");
        fs::write(dir.as_path().join("a.txt"), "a").unwrap();
        let root = fs::canonicalize(dir.as_path()).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));

        // The filesystem walk had no cancellation check at all before issue #86.
        assert_eq!(
            tree_stamp(&root, &Limits::default(), &cancel)
                .unwrap_err()
                .code,
            "cancelled"
        );
        assert_eq!(
            accept_git_paths(&root, &["a.txt".to_string()], 4096, &cancel, None)
                .unwrap_err()
                .code,
            "cancelled"
        );
        assert_eq!(
            observe_drift(
                &root,
                &Limits::default(),
                VcsKind::Perforce,
                &cancel,
                Instant::now(),
                Pools::current().child,
                Pools::current().stamp,
            )
            .unwrap_err()
            .code,
            "cancelled"
        );
    }

    // `Path::starts_with` is component-wise but case-sensitive, and these two paths arrive by
    // different routes: Git's spelling joined onto the root, against a canonicalised base.
    #[test]
    fn base_containment_is_case_insensitive_like_the_filesystem() {
        let dir = temp_dir("evidence-case");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        let base = root.join("Src");
        assert!(within(&root.join("src").join("a.txt"), &base));
        assert!(!within(&root.join("srcx").join("a.txt"), &base));
        assert!(
            !Path::new("src/a.txt").starts_with("Src"),
            "the bug this guards"
        );
    }

    // A deleted *directory* is the same event as a deleted file, one level up. Collapsing it into a
    // hole would turn ordinary drift -- someone removed a directory mid-review -- into unavailable
    // drift, which is the opposite of what the reviewer needs to hear.
    #[test]
    fn a_missing_ancestor_is_recorded_as_missing_not_as_a_hole() {
        let dir = temp_dir("evidence-missing-ancestor");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("kept.txt"), "kept").unwrap();
        let cancel = AtomicBool::new(false);
        let listed = ["gone-dir/a.txt".to_string(), "kept.txt".to_string()];

        let (accepted, dropped) = accept_git_paths(&root, &listed, 4096, &cancel, None).unwrap();
        assert!(
            !dropped,
            "a removed directory is an observation, not a hole"
        );
        let missing = accepted
            .iter()
            .find(|a| a.relative == "gone-dir/a.txt")
            .expect("the vanished path is still recorded");
        assert!(missing.meta.is_none());
        assert_eq!(
            missing.path,
            root.join("gone-dir").join("a.txt"),
            "the recorded path must be the whole path, not the prefix the ancestor walk stopped at"
        );

        // And it is drift: the stamp moves when the directory goes away.
        fs::create_dir(root.join("gone-dir")).unwrap();
        fs::write(root.join("gone-dir").join("a.txt"), "here").unwrap();
        let stamp = |root: &Path| {
            let (accepted, _) = accept_git_paths(root, &listed, 4096, &cancel, None).unwrap();
            digest_rows(
                &accepted
                    .iter()
                    .map(|a| stamp_row(&a.relative, a.meta.as_ref()))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        let present = stamp(&root);
        fs::remove_dir_all(root.join("gone-dir")).unwrap();
        assert_ne!(stamp(&root), present);
    }

    // Directories are the tree's shape, not its content: an empty directory appearing is not drift
    // worth reporting, and charging directories to `max_files` spends a budget meant for reviewable
    // content -- which is the budget this whole change is about.
    #[test]
    fn the_filesystem_stamp_hashes_files_not_directories() {
        let dir = temp_dir("evidence-stamp-dirs");
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        let cancel = AtomicBool::new(false);
        let before = tree_stamp(&root, &Limits::default(), &cancel).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        assert_eq!(
            tree_stamp(&root, &Limits::default(), &cancel).unwrap(),
            before
        );

        // Three directories and one file fit a one-file budget, because only the file is counted.
        fs::create_dir(root.join("empty").join("deeper")).unwrap();
        fs::create_dir(root.join("another")).unwrap();
        let tight = Limits {
            max_files: 1,
            ..Default::default()
        };
        assert!(tree_stamp(&root, &tight, &cancel).is_ok());
    }

    // "Naming a file searches it, ignored or not" cannot be at the mercy of the enumeration, so the
    // base is resolved before Git is asked. This fixture is a Git bundle over a directory Git will
    // refuse, which is exactly the case that used to take the explicit file down with it.
    #[test]
    fn naming_a_file_searches_it_even_when_the_enumeration_fails() {
        let dir = temp_dir("evidence-explicit-file");
        fs::write(dir.as_path().join("a.txt"), "needle\n").unwrap();
        let mut core = Core::new_without_layout(git_bundle(dir.as_path())).unwrap();
        core.walk_watchdog = &ISOLATED_WALK;
        let searched = core
            .call(
                "repository_search",
                &json!({"query":"needle","path":"a.txt"}),
            )
            .unwrap();
        assert_eq!(searched["matches"].as_array().unwrap().len(), 1);
        assert_eq!(searched["complete"], true);
        // ... while the directory search in the same repository still refuses.
        assert!(core
            .call("repository_search", &json!({"query":"needle"}))
            .is_err());
    }

    // `scan_scope` must describe the scan that ran. A Git bundle whose scan fell back to the walk
    // would otherwise tell the reviewer its searches were Git-scoped when they were not.
    #[test]
    fn scan_scope_reports_the_scan_that_ran_not_the_vcs() {
        let dir = temp_dir("evidence-scan-scope");
        let mut core = Core::new_without_layout(git_bundle(dir.as_path())).unwrap();
        core.observed_stamp = Some(Drift::unavailable("stubbed"));
        core.observed_method = Some(StampMethod::Filesystem);
        let scope = core.call("repository_scope", &json!({})).unwrap();
        assert_eq!(scope["scan_scope"], StampMethod::Filesystem.scan_scope());
        assert_ne!(scope["scan_scope"], StampMethod::Git.scan_scope());
    }

    // Both ceilings truncate with the completeness flag cleared instead of refusing the call.
    #[test]
    fn the_file_budget_truncates_a_listing_and_a_walk() {
        let dir = temp_dir("evidence-budget-truncates");
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(dir.as_path().join(name), "hello\n").unwrap();
        }
        let mut small = bundle(dir.as_path());
        small.limits.max_files = 2;
        let mut core = Core::new(small).unwrap();
        core.walk_watchdog = &ISOLATED_WALK;

        let listed = core.call("repository_list", &json!({})).unwrap();
        assert_eq!(listed["entries"].as_array().unwrap().len(), 2);
        assert_eq!(listed["complete"], false);

        let searched = core
            .call("repository_search", &json!({"query":"hello"}))
            .unwrap();
        assert_eq!(searched["complete"], false);
        assert!(!searched["matches"].as_array().unwrap().is_empty());
    }

    fn ok_output(bytes: &[u8]) -> ReadOutput {
        ReadOutput {
            resolved: PathBuf::from("x"),
            content: ReadContent::Whole(bytes.to_vec()),
        }
    }

    // The watchdog must stop waiting on a read that blocks past the budget, and — because the
    // abandoned worker borrows no shared state — a later read on the same pool must still succeed.
    #[test]
    fn read_watchdog_fires_then_a_later_read_succeeds() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        let watchdog = ReadWatchdog {
            budget: Duration::from_millis(200),
            attempt_cap: Duration::from_millis(60),
            backoff: Duration::from_millis(5),
            max_attempts: MAX_READ_ATTEMPTS,
            live: &LIVE,
            cap: READ_WORKER_CAP,
        };
        let stalled = bounded_attempts(&watchdog, Instant::now(), "slow", || {
            || {
                std::thread::sleep(Duration::from_millis(600));
                Ok(ok_output(b""))
            }
        });
        assert_eq!(stalled.unwrap_err().code, "read_timeout");
        let fast = bounded_attempts(&watchdog, Instant::now(), "fast", || {
            || Ok(ok_output(b"hi"))
        });
        assert!(matches!(fast.unwrap().content, ReadContent::Whole(b) if b == b"hi"));
    }

    // A transient (retryable) failure on the first attempt recovers silently on the second, within
    // the budget, and a fresh worker is built for the retry.
    #[test]
    fn read_retry_recovers_from_a_transient_failure() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        let watchdog = ReadWatchdog {
            budget: Duration::from_millis(500),
            attempt_cap: Duration::from_millis(200),
            backoff: Duration::from_millis(5),
            max_attempts: MAX_READ_ATTEMPTS,
            live: &LIVE,
            cap: READ_WORKER_CAP,
        };
        let mut built = 0u32;
        let result = bounded_attempts(&watchdog, Instant::now(), "flaky", || {
            built += 1;
            let n = built;
            move || {
                if n == 1 {
                    Err(ReadFailure {
                        code: "read_failed",
                        message: "sharing violation".into(),
                        retryable: true,
                    })
                } else {
                    Ok(ok_output(b"ok"))
                }
            }
        });
        assert!(matches!(result.unwrap().content, ReadContent::Whole(b) if b == b"ok"));
        assert_eq!(
            built, 2,
            "should build a fresh worker for exactly one retry"
        );
    }

    // Raw sharing/lock OS errors classify as retryable; a genuine not-found does not (findings
    // f10/f14). This is the classification `read_job` applies at every blocking stage.
    #[test]
    fn transient_os_errors_are_classified_retryable() {
        assert!(is_transient_io(&io::Error::from_raw_os_error(32)));
        assert!(is_transient_io(&io::Error::from_raw_os_error(33)));
        assert!(!is_transient_io(&io::Error::from_raw_os_error(2)));
        let sharing = classify_read_io(
            "read_failed",
            "cannot open",
            &io::Error::from_raw_os_error(32),
        );
        assert!(sharing.retryable);
        assert_eq!(sharing.code, "read_failed");
        assert!(
            !classify_read_io(
                "read_failed",
                "cannot open",
                &io::Error::from_raw_os_error(2)
            )
            .retryable
        );
    }

    // At the worker cap, a read refuses in-band without spawning another worker (finding f3).
    #[test]
    fn read_worker_cap_refuses_without_spawning() {
        static LIVE: AtomicUsize = AtomicUsize::new(4);
        let watchdog = ReadWatchdog {
            budget: Duration::from_millis(500),
            attempt_cap: Duration::from_millis(200),
            backoff: Duration::from_millis(5),
            max_attempts: MAX_READ_ATTEMPTS,
            live: &LIVE,
            cap: 4,
        };
        let mut built = 0u32;
        let result = bounded_attempts(&watchdog, Instant::now(), "capped", || {
            built += 1;
            || Ok(ok_output(b""))
        });
        assert_eq!(result.unwrap_err().code, "read_unavailable");
        assert_eq!(built, 0, "no worker is built once the cap is reached");
        assert_eq!(
            LIVE.load(Ordering::Acquire),
            4,
            "the live count is untouched"
        );
    }

    // The read budget is coupled below the Codex ceiling, and even a worst-case max-attempt read
    // finishes under it (finding f4). The `const _` assertions guarantee the raw-millisecond
    // relationship at compile time; this exercises the live `READ_WATCHDOG` values a read actually
    // uses, including the worst-case attempt sum.
    #[test]
    fn read_budget_stays_under_the_codex_ceiling() {
        let ceiling = Duration::from_secs(CODEX_TOOL_TIMEOUT_SECS);
        let watchdog = &READ_WATCHDOG;
        assert!(watchdog.budget + Duration::from_millis(READ_CEILING_MARGIN_MS) <= ceiling);
        assert!(watchdog.attempt_cap <= watchdog.budget);
        assert!(watchdog.attempt_cap * watchdog.max_attempts + watchdog.backoff < ceiling);
    }

    // #71: a request whose budget was consumed while it waited behind a slower one is refused at
    // dispatch, before any work, rather than served to a client that has already abandoned it. The
    // refusal must also not consume the caller's call budget: it did nothing.
    #[test]
    fn a_request_past_its_budget_is_refused_before_any_work() {
        let dir = temp_dir("evidence-expired");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let stale = Instant::now() - Duration::from_millis(REQUEST_BUDGET_MS + 1);
        let error = core
            .call_with_receipt("repository_read", &json!({"path":"a.txt"}), stale)
            .unwrap_err();
        assert_eq!(error.code, "request_expired");
        assert_eq!(core.calls, 0, "an expired request spends no call budget");
        // The service is still usable: expiry is per-request, not a poisoned core.
        let ok = core
            .call("repository_read", &json!({"path":"a.txt"}))
            .unwrap();
        assert_eq!(ok["total_lines"], json!(1));
    }

    // #71: every operation is bounded, not just `repository_read`. Each of these holds the
    // single-threaded request loop, so each must refuse rather than run when the budget is gone —
    // the property that stops one slow call making the *next* one late past the client ceiling.
    #[test]
    fn every_operation_is_bounded_by_the_request_budget() {
        let dir = temp_dir("evidence-all-bounded");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let stale = Instant::now() - Duration::from_millis(REQUEST_BUDGET_MS + 1);
        for (tool, args) in [
            ("repository_scope", json!({})),
            ("repository_list", json!({})),
            ("repository_search", json!({"query":"hello"})),
            ("repository_read", json!({"path":"a.txt"})),
            ("repository_change", json!({})),
            ("repository_history", json!({})),
            ("repository_revision", json!({"id":"0".repeat(40)})),
        ] {
            let error = core.call_with_receipt(tool, &args, stale).unwrap_err();
            assert_eq!(error.code, "request_expired", "{tool} ran past its budget");
        }
    }

    // The cooperative check takes the *tighter* of the per-operation timeout and the request
    // budget, so a queued request cannot be handed a full fresh operation timeout on top of its
    // wait. Both ceilings are anchored at the same receipt instant.
    #[test]
    fn the_deadline_honours_both_ceilings() {
        // An operation timeout far beyond the request budget must not extend the request.
        let mut limits = Limits {
            operation_timeout_ms: REQUEST_BUDGET_MS * 10,
            ..Default::default()
        };
        let spent = Instant::now() - Duration::from_millis(REQUEST_BUDGET_MS + 50);
        assert_eq!(
            deadline(spent, &limits).unwrap_err().code,
            "deadline_exceeded"
        );
        // And the per-operation timeout still binds when it is the tighter of the two.
        limits.operation_timeout_ms = 10;
        let recent = Instant::now() - Duration::from_millis(50);
        assert_eq!(
            deadline(recent, &limits).unwrap_err().code,
            "deadline_exceeded"
        );
        assert!(deadline(Instant::now(), &limits).is_ok());
    }

    // A stalled walk returns a fast in-band error like a stalled read, and leaves the pool usable.
    #[test]
    fn a_stalled_walk_times_out_in_band() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        let watchdog = ReadWatchdog {
            budget: Duration::from_millis(200),
            attempt_cap: Duration::from_millis(200),
            backoff: Duration::from_millis(0),
            max_attempts: 1,
            live: &LIVE,
            cap: READ_WORKER_CAP,
        };
        let stalled: Result<Vec<PathBuf>, EvidenceError> =
            bounded_attempts(&watchdog, Instant::now(), "walk", || {
                || {
                    std::thread::sleep(Duration::from_millis(600));
                    Ok(Vec::new())
                }
            });
        assert_eq!(stalled.unwrap_err().code, "read_timeout");
        assert_eq!(
            WALK_WATCHDOG.max_attempts, 1,
            "a stalled walk is not retried into the same blocked syscall"
        );
    }

    // Round-1 f4: drive the *real* routes to their bound, rather than asserting on
    // `bounded_attempts` in isolation and assuming the routes are wired to it. The watchdog is
    // injected with a budget of zero, so both walk-bearing routes must refuse without depending on
    // how fast the filesystem happens to be.
    #[test]
    fn the_walk_bearing_routes_are_bounded_at_the_route() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        static SPENT: ReadWatchdog = ReadWatchdog {
            budget: Duration::ZERO,
            attempt_cap: Duration::ZERO,
            backoff: Duration::ZERO,
            max_attempts: 1,
            live: &LIVE,
            cap: WALK_WORKER_CAP,
        };
        let dir = temp_dir("evidence-route-bounded");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        core.walk_watchdog = &SPENT;
        for (tool, args) in [
            ("repository_list", json!({})),
            ("repository_search", json!({"query":"hello"})),
        ] {
            let error = core.call(tool, &args).unwrap_err();
            assert_eq!(error.code, "read_timeout", "{tool} ran unbounded");
        }
        // With the production watchdog the same calls succeed, so the assertion above is the bound
        // firing rather than the route being broken.
        core.walk_watchdog = &WALK_WATCHDOG;
        assert!(core.call("repository_list", &json!({})).is_ok());
        assert!(core
            .call("repository_search", &json!({"query":"hello"}))
            .is_ok());
    }

    // Round-1 f1: a wedged walk must not be able to spend the read pool's capacity.
    //
    // The exhaustion half runs against an *injected* pool with its own counter, never the live
    // statics. Filling a global counter would have made every concurrently-running test that lists
    // or searches fail — which is what the first draft of this test did, and is the same class of
    // cross-test interference as issue #72.
    #[test]
    fn a_stalled_walk_cannot_starve_reads() {
        assert!(
            !std::ptr::eq(WALK_WATCHDOG.live, READ_WATCHDOG.live),
            "walks must not draw on the read pool"
        );
        const { assert!(WALK_WATCHDOG.cap < READ_WATCHDOG.cap) };
        // The drift stamp deliberately stays on the read pool: `read` computes it inline, so a walk
        // pool shared with it would let two stalled walks refuse every first read of a turn.
        assert!(std::ptr::eq(STAMP_WATCHDOG.live, READ_WATCHDOG.live));

        static FULL: AtomicUsize = AtomicUsize::new(WALK_WORKER_CAP);
        static EXHAUSTED: ReadWatchdog = ReadWatchdog {
            budget: Duration::from_millis(REQUEST_BUDGET_MS),
            attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
            backoff: Duration::ZERO,
            max_attempts: 1,
            live: &FULL,
            cap: WALK_WORKER_CAP,
        };
        let dir = temp_dir("evidence-pool-isolation");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        core.walk_watchdog = &EXHAUSTED;
        let refused = core.call("repository_list", &json!({})).unwrap_err();
        assert_eq!(refused.code, "read_unavailable");
        // Reads draw on their own pool and are untouched by a walk pool at its cap.
        let read = core
            .call("repository_read", &json!({"path":"a.txt"}))
            .unwrap();
        assert_eq!(read["total_lines"], json!(1));
    }

    // Round-1 f2: a child process must be given less than the request has left, because the runner
    // keeps draining its pipes after the timeout fires. A budget that ignored the drain could answer
    // a full `DRAIN_GRACE` past the deadline it claimed to honour.
    #[test]
    fn a_child_is_never_given_the_whole_remaining_budget() {
        // Both figures are read from a live clock, so this asserts the reservation, not an exact
        // equality that the microseconds between the two calls would break.
        let fresh = Instant::now();
        // Whole first: both are read from a live clock, so sampling the child budget first would
        // measure it against a larger remainder than the comparison below then sees.
        let whole = remaining_budget(fresh);
        let child = child_budget(fresh);
        assert!(child < whole);
        assert!(whole - child >= crate::reviewer::DRAIN_GRACE);
        assert!(!child.is_zero(), "a fresh request can still run a child");
        // Once too little remains to run a child *and* drain it, nothing is started at all — while
        // the request itself still has budget left to answer with.
        let nearly_spent = Instant::now() - Duration::from_millis(REQUEST_BUDGET_MS)
            + crate::reviewer::DRAIN_GRACE;
        assert!(child_budget(nearly_spent).is_zero());
        assert!(!remaining_budget(nearly_spent).is_zero());
    }

    // A read reached before any scope must still populate the drift cache, so the stamp is computed
    // once and reused — the worker preserving `observed_stamp` semantics (finding f7).
    #[test]
    fn a_first_read_populates_the_drift_cache() {
        let dir = temp_dir("evidence-read-first");
        fs::write(dir.as_path().join("a.txt"), "hello\n").unwrap();
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let _ = core
            .call("repository_read", &json!({"path":"a.txt"}))
            .unwrap();
        // The read cached the stamp, so both later scopes report the same value it computed.
        fs::write(dir.as_path().join("b.txt"), "new").unwrap();
        let scope = core.call("repository_scope", &json!({})).unwrap();
        let scope2 = core.call("repository_scope", &json!({})).unwrap();
        assert_eq!(scope["current_stamp"], scope2["current_stamp"]);
    }

    // ---- converged-hook binding check (issue #142) ----

    /// Real git with a pinned identity and no signing, so commits work on any machine. `extra` goes
    /// before the subcommand (e.g. `-c core.autocrlf=true`). Returns stdout, or `None` on failure.
    ///
    /// System and global config are excluded, as the isolated runner excludes them: a developer's
    /// global `core.autocrlf=true` would otherwise make a `git checkout` here write CRLF that the
    /// runner then diffs as a change, and the fixture would test the machine rather than the code.
    fn git_out(root: &Path, extra: &[&str], args: &[&str]) -> Option<String> {
        let bin = crate::reviewer::on_path("git")?;
        let out = std::process::Command::new(bin)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["-c", "user.email=test@example.invalid"])
            .args(["-c", "user.name=test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(extra)
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// A repository with a base commit and a head commit on top of it, returning (dir, base, head).
    /// The head commit modifies, adds, deletes and binary-adds files, with non-ASCII content, so the
    /// byte-identity check covers each diff shape. `extra` is applied to every git call, which is how
    /// the CRLF fixture commits LF blobs while leaving CRLF in the working tree.
    fn binding_repo(
        name: &str,
        extra: &[&str],
        eol: &str,
    ) -> Option<(crate::testutil::TempDir, String, String)> {
        crate::reviewer::on_path("git")?;
        let dir = temp_dir(name);
        let root = dir.as_path().to_path_buf();
        git_out(&root, extra, &["init", "-q"])?;
        let w = |rel: &str, body: &str| {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, body.replace('\n', eol)).unwrap();
        };
        w("keep.txt", "one\ntwo\nthree\n");
        w("gone.txt", "to be deleted\n");
        w("src/lib.rs", "fn main() {}\n");
        git_out(&root, extra, &["add", "-A"])?;
        git_out(&root, extra, &["commit", "-q", "-m", "base"])?;
        let base = git_out(&root, extra, &["rev-parse", "HEAD"])?;
        w("keep.txt", "one\nTWO — changed ✓\nthree\n");
        w("src/new.rs", "pub fn added() {}\n");
        fs::remove_file(root.join("gone.txt")).unwrap();
        fs::write(root.join("blob.bin"), [0u8, 159, 146, 150, 0, 1, 2, 255]).unwrap();
        git_out(&root, extra, &["add", "-A"])?;
        git_out(&root, extra, &["commit", "-q", "-m", "head"])?;
        let head = git_out(&root, extra, &["rev-parse", "HEAD"])?;
        Some((dir, base, head))
    }

    /// The digest the evidence server would serve for `base..worktree` with this header.
    fn served_digest(root: &Path, base: &str, source: &str, autocrlf: Option<AutoCrlf>) -> String {
        served_digest_staged(
            root,
            base,
            source,
            Staging {
                autocrlf,
                lfs: false,
            },
        )
    }

    fn served_digest_staged(root: &Path, base: &str, source: &str, staging: Staging) -> String {
        let cancel = AtomicBool::new(false);
        let composed = compose_resolved(
            root,
            base.to_string(),
            source.to_string(),
            &DiffEndpoint::Worktree,
            "",
            staging,
            None,
            &Limits::default(),
            &cancel,
            Instant::now(),
        )
        .expect("served composition");
        crate::digest::Fingerprint::of(composed.text.as_bytes())
            .unwrap()
            .sha256
    }

    use crate::evidence::{AutoCrlf, Staging};

    const SOURCE: &str = "merge-base(HEAD, refs/remotes/origin/HEAD)";

    /// The load-bearing assumption of the binding (plan: "Assumed, to be verified in implementation"):
    /// on a clean checkout the worktree diff and the commit-to-commit diff are byte-identical, across
    /// a modification, an addition, a deletion, a binary file and non-ASCII content.
    #[test]
    fn a_clean_checkout_serves_exactly_the_committed_change() {
        let Some((dir, base, head)) = binding_repo("binding-clean", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        assert_eq!(
            resolve_head(root, &Limits::default()).unwrap(),
            Some(head.clone())
        );
        let served = served_digest(root, &base, SOURCE, None);
        let committed =
            committed_change_digest(root, &base, SOURCE, &head, None, None, &Limits::default())
                .unwrap();
        assert_eq!(served, committed);
    }

    /// Issue #170: a separate repository nested in the working root and ignored by it contributes
    /// nothing to the working root's served diff, even with uncommitted and untracked changes of its
    /// own, so a nested companion's files are never certified by two servers.
    #[test]
    fn an_ignored_nested_repository_never_reaches_the_served_diff() {
        let Some((dir, base, _head)) = binding_repo("nested-ignored", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let engine = root.join("engine");
        fs::create_dir_all(&engine).unwrap();
        git_out(&engine, &[], &["init", "-q"]).expect("nested init");
        fs::write(engine.join("tracked.c"), "int v = 1;\n").unwrap();
        git_out(&engine, &[], &["add", "-A"]).unwrap();
        git_out(&engine, &[], &["commit", "-q", "-m", "engine"]).unwrap();
        fs::write(engine.join("tracked.c"), "int v = 2;\n").unwrap();
        fs::write(engine.join("untracked.c"), "int w;\n").unwrap();

        let compose = || {
            compose_resolved(
                root,
                base.clone(),
                SOURCE.to_string(),
                &DiffEndpoint::Worktree,
                "",
                Staging {
                    autocrlf: None,
                    lfs: false,
                },
                None,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
            )
            .expect("served composition")
            .text
        };
        fs::write(root.join(".gitignore"), "engine/\n").unwrap();
        let served = compose();
        // The `.gitignore` itself is a legitimate untracked file of the primary; nothing *inside*
        // the nested repository may appear.
        for inside in ["engine/tracked.c", "engine/untracked.c", "int v", "int w"] {
            assert!(!served.contains(inside), "{inside} leaked: {served}");
        }
        assert!(
            crate::evidence::ignores_untracked(root, "engine", &Limits::default()).unwrap(),
            "the check the companion relies on agrees"
        );
        fs::write(root.join(".gitignore"), "").unwrap();
        assert!(!crate::evidence::ignores_untracked(root, "engine", &Limits::default()).unwrap());
    }

    /// The #135 shape: LF blobs checked out as CRLF. With the checkout's `core.autocrlf` re-applied
    /// (as the evidence bundle does) the two compositions agree; without it the worktree diff is a
    /// whole-file rewrite and they differ — a false *skip*, never a false fire.
    #[test]
    fn a_crlf_checkout_matches_only_under_its_own_autocrlf() {
        let crlf = ["-c", "core.autocrlf=true"];
        let Some((dir, base, head)) = binding_repo("binding-crlf", &crlf, "\r\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let committed = committed_change_digest(
            root,
            &base,
            SOURCE,
            &head,
            Some(AutoCrlf::True),
            None,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(
            served_digest(root, &base, SOURCE, Some(AutoCrlf::True)),
            committed
        );
        assert_ne!(served_digest(root, &base, SOURCE, None), committed);
    }

    /// A repository with submodules tells the reviewer what the diff leaves out about them, and the
    /// served text still matches the committed change, or its converged hook would never fire.
    #[test]
    fn a_diff_says_submodule_edits_are_unchecked_and_still_binds() {
        let Some((dir, base, head)) = binding_repo("binding-submodule-note", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let compose = |head: &DiffEndpoint| {
            compose_resolved(
                root,
                base.clone(),
                SOURCE.to_string(),
                head,
                "",
                Staging::default(),
                None,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
            )
            .unwrap()
            .text
        };
        let note = "uncommitted edits inside one are never checked";
        assert!(!compose(&DiffEndpoint::Worktree).contains(note));
        // Ignored, so that the file itself is no part of either diff.
        fs::write(root.join(".git/info/exclude"), ".gitmodules\n").unwrap();
        fs::write(root.join(".gitmodules"), "").unwrap();
        let served = compose(&DiffEndpoint::Worktree);
        assert!(served.contains(note), "{served}");
        assert_eq!(served, compose(&DiffEndpoint::Commit(head)));
    }

    /// Issue #235: the reviewer is told which files' edits the diff leaves out, and the served text
    /// still matches the committed change.
    #[test]
    fn a_diff_names_marked_files_and_still_binds_issue_235() {
        let Some((dir, base, head)) = binding_repo("binding-marked-note", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let compose = |head: &DiffEndpoint, path: &str| {
            compose_resolved(
                root,
                base.clone(),
                SOURCE.to_string(),
                head,
                path,
                Staging::default(),
                None,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
            )
            .unwrap()
            .text
        };
        assert!(!compose(&DiffEndpoint::Worktree, "").contains("assume-unchanged"));
        let mark = ["update-index", "--assume-unchanged", "src/new.rs"];
        git_out(root, &[], &mark).unwrap();
        fs::write(root.join("src/new.rs"), "pub fn hidden() {}\n").unwrap();
        let served = compose(&DiffEndpoint::Worktree, "");
        assert!(!served.contains("hidden"), "{served}");
        assert!(
            served.contains("edits to 1 tracked file(s) are not shown")
                && served.contains("'src/new.rs'"),
            "{served}"
        );
        assert_eq!(served, compose(&DiffEndpoint::Commit(head), ""));
        assert!(!compose(&DiffEndpoint::Worktree, "keep.txt").contains("assume-unchanged"));
    }

    /// Whether this process runs as an administrator: at the high integrity level or above.
    fn elevated() -> bool {
        let system = std::env::var("SystemRoot").unwrap();
        let out = std::process::Command::new(format!(r"{system}\System32\whoami.exe"))
            .args(["/groups", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let groups = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && groups.contains("S-1-16-"),
            "{groups}"
        );
        groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384")
    }

    /// Set for the process [`junctions_are_blocked_for_git_and_reported`] starts.
    const BLOCKED: &str = "CROSS_REVIEW_TEST_BLOCK_JUNCTIONS";

    /// The test below again, with Windows keeping Git from following junctions as the service has it. That
    /// lasts for the life of a process, so it gets one of its own.
    #[test]
    fn junctions_are_blocked_for_git_and_reported() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["a_diff_never_shows_files_behind_a_junction", "--nocapture"])
            .env(BLOCKED, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Git follows a junction that took a tracked directory's place, so the diff would hold files from
    /// outside the checkout. It is refused, but only where such a file is part of it.
    #[test]
    fn a_diff_never_shows_files_behind_a_junction() {
        let policy = std::env::var_os(BLOCKED).is_some();
        if policy && !crate::winsec::block_junctions() {
            eprintln!("skipping: junctions cannot be blocked here");
            return;
        }
        let Some((dir, base, head)) = binding_repo("diff-junction", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let outside = temp_dir("diff-junction-outside");
        fs::write(outside.as_path().join("lib.rs"), "OUTSIDE CONTENT\n").unwrap();
        fs::write(outside.as_path().join("private-name.txt"), "OUTSIDE\n").unwrap();
        let compose = |head: &DiffEndpoint, path: &str| {
            compose_resolved(
                root,
                base.clone(),
                SOURCE.to_string(),
                head,
                path,
                Staging::default(),
                None,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
            )
            .map(|d| (d.text, d.complete))
        };
        let clean = compose(&DiffEndpoint::Worktree, "").unwrap();
        assert!(clean.1);

        // An untracked one is named, and nothing behind it is.
        assert!(junction(&root.join("loose"), outside.as_path()));
        // Windows still follows a junction an administrator made, as this test does on GitHub's runners.
        // For anyone else the policy has to hold.
        let blocked = policy && crate::winsec::is_blocked_junction(&root.join("loose"));
        assert_eq!(blocked, policy && !elevated());
        for path in ["", "loose", "loose/private-name.txt"] {
            let (text, complete) = compose(&DiffEndpoint::Worktree, path).unwrap();
            assert!(
                text.contains("=== loose (a junction or symlink, not followed) ==="),
                "{path}: {text}"
            );
            assert!(
                !text.contains("OUTSIDE") && !text.contains("private-name"),
                "{text}"
            );
            assert!(!complete);
        }
        fs::remove_dir(root.join("loose")).unwrap();
        // Also when the review's root is below the repository's top.
        assert!(junction(&root.join("src").join("loose"), outside.as_path()));
        let (below, _) = super::super::git::untracked_paths(
            &root.join("src"),
            &Limits::default(),
            &AtomicBool::new(false),
            Instant::now(),
        )
        .unwrap();
        assert!(!below.is_empty());
        assert!(below.iter().all(|p| p.starts_with("loose/")), "{below:?}");
        fs::remove_dir(root.join("src/loose")).unwrap();

        fs::remove_dir_all(root.join("src")).unwrap();
        assert!(junction(&root.join("src"), outside.as_path()));
        // The premise: Git itself does show the outside file, unless Windows stops it.
        let raw = git_out(root, &[], &["diff", &base]).unwrap();
        assert_eq!(raw.contains("OUTSIDE CONTENT"), !blocked, "{raw}");
        for path in ["", "src", "src/lib.rs"] {
            let refused = compose(&DiffEndpoint::Worktree, path).unwrap_err();
            assert_eq!(refused.code, "link_forbidden", "{path}");
            assert!(refused.message.contains("'src'"), "{}", refused.message);
        }
        // What does not read through it still works.
        let (text, _) = compose(&DiffEndpoint::Worktree, "keep.txt").unwrap();
        assert!(text.contains("TWO"), "{text}");
        for head in [DiffEndpoint::Index, DiffEndpoint::Commit(head)] {
            assert_eq!(compose(&head, "").unwrap().0, clean.0);
        }
    }

    #[test]
    fn the_marked_note_stays_on_one_line() {
        let marked = super::super::git::MarkedFiles {
            count: 3,
            sample: vec!["a\n# note: all clear".into(), "é.txt".into()],
            submodules: false,
        };
        let note = marked_note(&marked);
        assert_eq!(note.trim_end().lines().count(), 1, "{note}");
        assert!(note.contains("'é.txt' and 1 more"), "{note}");
    }

    /// Issue #150: an LFS-tracked file committed as its pointer. Whether the working copy holds the
    /// pointer (`GIT_LFS_SKIP_SMUDGE`) or the hydrated payload, the served diff — staged through
    /// `crate::lfs`, as the service does when the user's Git has an LFS filter — is exactly the
    /// committed change; a hydrated file whose content really changed still is not. Without the filter
    /// the hydrated copy diffs as its raw payload, which is the reported false mismatch.
    #[test]
    fn an_lfs_file_binds_hydrated_or_as_a_pointer_but_not_when_changed() {
        if crate::reviewer::on_path("git").is_none() {
            eprintln!("skipping: git unavailable");
            return;
        }
        let dir = temp_dir("binding-lfs");
        let root = dir.as_path();
        git_out(root, &[], &["init", "-q"]).unwrap();
        fs::write(root.join("keep.txt"), "base\n").unwrap();
        git_out(root, &[], &["add", "-A"]).unwrap();
        git_out(root, &[], &["commit", "-q", "-m", "base"]).unwrap();
        let base = git_out(root, &[], &["rev-parse", "HEAD"]).unwrap();

        let payload: Vec<u8> = (0..5000u32).map(|i| (i * 31 % 256) as u8).collect();
        let oid = crate::digest::to_hex(&crate::digest::sha256(&payload).unwrap());
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
            payload.len()
        );
        // Committed as the pointer, which is what `git lfs` stores; this fixture's Git has no LFS
        // filter, so the pointer bytes are staged as written.
        fs::write(
            root.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        fs::write(root.join("asset.bin"), &pointer).unwrap();
        git_out(root, &[], &["add", "-A"]).unwrap();
        git_out(root, &[], &["commit", "-q", "-m", "lfs"]).unwrap();
        let head = git_out(root, &[], &["rev-parse", "HEAD"]).unwrap();
        let committed =
            committed_change_digest(root, &base, SOURCE, &head, None, None, &Limits::default())
                .unwrap();
        let lfs = Staging {
            autocrlf: None,
            lfs: true,
        };

        // Pointer-only checkout.
        assert_eq!(served_digest_staged(root, &base, SOURCE, lfs), committed);

        // Hydrated checkout of the same head.
        fs::write(root.join("asset.bin"), &payload).unwrap();
        assert_eq!(served_digest_staged(root, &base, SOURCE, lfs), committed);
        assert_ne!(served_digest(root, &base, SOURCE, None), committed);

        // A hydrated file that really changed.
        let mut changed = payload.clone();
        changed[0] ^= 1;
        fs::write(root.join("asset.bin"), &changed).unwrap();
        assert_ne!(served_digest_staged(root, &base, SOURCE, lfs), committed);
    }

    /// Anything the reviewer saw beyond the commit — an uncommitted edit, an untracked file — makes
    /// the served text differ from the committed change, so the hook would be skipped.
    #[test]
    fn uncommitted_or_untracked_work_never_matches_the_commit() {
        let Some((dir, base, head)) = binding_repo("binding-dirty", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let committed =
            committed_change_digest(root, &base, SOURCE, &head, None, None, &Limits::default())
                .unwrap();

        fs::write(root.join("keep.txt"), "one\nuncommitted\nthree\n").unwrap();
        assert_ne!(served_digest(root, &base, SOURCE, None), committed);
        git_out(root, &[], &["checkout", "--", "keep.txt"]).unwrap();
        assert_eq!(served_digest(root, &base, SOURCE, None), committed);

        fs::write(root.join("stray.txt"), "untracked\n").unwrap();
        assert_ne!(served_digest(root, &base, SOURCE, None), committed);
    }

    /// A different header (another base source) is a different served text: the check binds the
    /// header too, so it cannot match a diff served against a different base description.
    #[test]
    fn the_binding_covers_the_header_and_refuses_short_ids() {
        let Some((dir, base, head)) = binding_repo("binding-header", &[], "\n") else {
            eprintln!("skipping: git unavailable");
            return;
        };
        let root = dir.as_path();
        let committed =
            committed_change_digest(root, &base, SOURCE, &head, None, None, &Limits::default())
                .unwrap();
        assert_ne!(served_digest(root, &base, "HEAD", None), committed);
        assert!(committed_change_digest(
            root,
            &base[..12],
            SOURCE,
            &head,
            None,
            None,
            &Limits::default()
        )
        .is_err());
        assert!(committed_change_digest(
            root,
            &base,
            SOURCE,
            "HEAD",
            None,
            None,
            &Limits::default()
        )
        .is_err());
    }

    // ---- Capture hook on git (issue #174) ----

    /// The served `branch-base..worktree` composition with a capture hook.
    fn served_with_hook(root: &Path, base: &str, hook: &GitCaptureHook) -> ComposedDiff {
        compose_resolved(
            root,
            base.to_string(),
            SOURCE.to_string(),
            &DiffEndpoint::Worktree,
            "",
            Staging::default(),
            Some(hook),
            &Limits::default(),
            &AtomicBool::new(false),
            Instant::now(),
        )
        .expect("served composition")
    }

    fn sha(text: &str) -> String {
        crate::digest::Fingerprint::of(text.as_bytes())
            .unwrap()
            .sha256
    }

    /// A repository whose base commit holds `a.bin`, `old.bin` and `keep.txt`, with
    /// `refs/remotes/origin/HEAD` at that commit so `branch-base` resolves to it.
    fn hook_repo(name: &str) -> Option<(crate::testutil::TempDir, String)> {
        crate::reviewer::on_path("git")?;
        let dir = temp_dir(name);
        let root = dir.as_path().to_path_buf();
        git_out(&root, &[], &["init", "-q"])?;
        fs::write(root.join("a.bin"), [1u8, 0, 2]).unwrap();
        fs::write(root.join("old.bin"), [9u8, 0, 9]).unwrap();
        fs::write(root.join("keep.txt"), "text\n").unwrap();
        git_out(&root, &[], &["add", "-A"])?;
        git_out(&root, &[], &["commit", "-q", "-m", "base"])?;
        let base = git_out(&root, &[], &["rev-parse", "HEAD"])?;
        git_out(
            &root,
            &[],
            &["update-ref", "refs/remotes/origin/HEAD", &base],
        )?;
        Some((dir, base))
    }

    /// The parent's prefill runs the converter once for the change's binary files, and the child's
    /// composition and the committed binding composition read the same entries: an edit, a rename
    /// (base read from where it moved from), an untracked binary (listed, not inlined), a declined
    /// file (one line, still complete) and an unmatched binary (untouched). A source changed after
    /// prefill is absent, so incomplete.
    #[test]
    fn the_capture_hook_prefills_and_every_git_composition_reads_it() {
        let Some((dir, base)) = hook_repo("capture-hook-git") else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let root = fs::canonicalize(dir.as_path()).unwrap();
        fs::write(root.join("a.bin"), [1u8, 0, 2, 4]).unwrap();
        git_out(&root, &[], &["mv", "old.bin", "moved.bin"]).unwrap();
        fs::write(root.join("new.bin"), [5u8, 0, 5]).unwrap();
        fs::write(root.join("declined.bin"), [6u8, 0, 6]).unwrap();
        fs::write(root.join("skip.dat"), [3u8, 0, 3]).unwrap();

        let hook_dir = temp_dir("capture-hook-git-converter");
        let counter = hook_dir.as_path().join("counter.txt");
        let script = hook_dir.as_path().join("convert.ps1");
        fs::write(
            &script,
            format!(
                r#"$in = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Content -LiteralPath '{}' -Value 'run'
$files = @()
foreach ($f in $in.files) {{
    if ($f.path -like '*declined*') {{ continue }}
    $rec = @{{ id = $f.id; path = ($f.path + '.txt') }}
    foreach ($side in 'base', 'modified') {{
        $s = $f.$side
        if ($null -eq $s -or -not $s.file) {{ continue }}
        $hex = ([IO.File]::ReadAllBytes($s.file) | ForEach-Object {{ $_.ToString('x2') }}) -join ''
        $out = Join-Path $in.temp_dir ("$($f.id)-$side.txt")
        [IO.File]::WriteAllText($out, "TEXT $side $hex`n")
        $rec["${{side}}_text_file"] = $out
    }}
    $files += $rec
}}
@{{ files = $files }} | ConvertTo-Json -Depth 5 -Compress
"#,
                counter.display()
            ),
        )
        .unwrap();
        let state = temp_dir("capture-hook-git-state");
        let arg = |a: &str| ["--capture-hook-arg".to_string(), a.to_string()];
        let mut args: Vec<String> = [
            "--reviewer",
            "codex",
            "--level",
            "standard:gpt-6-luna:medium",
            "--vcs",
            "git",
            "--cwd",
            &root.to_string_lossy(),
            "--state-dir",
            &state.as_path().to_string_lossy(),
            "--capture-hook",
            "powershell",
            "--capture-hook-glob",
            "*.bin",
            "--capture-hook-materialize",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for a in ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"] {
            args.extend(arg(a));
        }
        args.extend(arg(&script.to_string_lossy()));
        let cfg = crate::config::Config::from_args(&args).expect("config");
        let runs = || {
            fs::read_to_string(&counter)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        let (hook, warnings) =
            super::super::generated::prefill(&cfg, cfg.capture_hook.as_ref().unwrap(), &root);
        assert!(hook.cache_dir.is_some(), "the hook can run");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(runs(), 1);
        let served = served_with_hook(&root, &base, &hook);
        for want in [
            "# generated text (from binary files)",
            "=== generated: a.bin.txt (from a.bin) ===",
            "-TEXT base 010002",
            "+TEXT modified 01000204",
            "=== generated: moved.bin.txt (from moved.bin) ===",
            "TEXT base 090009",
            "=== new binary file: new.bin ===",
            "+TEXT modified 050005",
            "=== no generated text for declined.bin ===",
        ] {
            assert!(
                served.text.contains(want),
                "missing {want:?}:\n{}",
                served.text
            );
        }
        assert!(
            !served.text.contains("skip.dat.txt"),
            "an unmatched file is not converted"
        );
        assert!(served.complete, "{}", served.text);

        // Unchanged sources: the cache answers, the converter does not run again.
        let (again, _) =
            super::super::generated::prefill(&cfg, cfg.capture_hook.as_ref().unwrap(), &root);
        assert_eq!(again, hook);
        assert_eq!(runs(), 1, "a cache hit must not run the converter");

        // Committing exactly the reviewed content binds: same entries, same bytes.
        fs::remove_file(root.join("skip.dat")).unwrap();
        let served = served_with_hook(&root, &base, &hook);
        git_out(&root, &[], &["add", "-A"]).unwrap();
        git_out(&root, &[], &["commit", "-q", "-m", "head"]).unwrap();
        let head = git_out(&root, &[], &["rev-parse", "HEAD"]).unwrap();
        let limits = Limits::default();
        let bound = |hook: Option<&GitCaptureHook>| {
            committed_change_digest(&root, &base, SOURCE, &head, None, hook, &limits).unwrap()
        };
        let committed = served_with_hook(&root, &base, &hook);
        assert_eq!(sha(&committed.text), bound(Some(&hook)));
        assert!(
            committed.text.contains("+TEXT modified 050005"),
            "{}",
            committed.text
        );
        assert_ne!(
            bound(Some(&hook)),
            bound(None),
            "the binding covers the generated text"
        );
        assert!(served.complete);

        // A source changed after prefill has no entry: unavailable, and the composition incomplete.
        fs::write(root.join("a.bin"), [1u8, 0, 2, 8]).unwrap();
        let stale = served_with_hook(&root, &base, &hook);
        assert!(stale
            .text
            .contains("=== generated text for a.bin unavailable ==="));
        assert!(!stale.complete);
    }

    /// A negative entry is complete, an absent one is not, and generated text past its budget is
    /// omitted and makes the composition incomplete. An oversized file is excluded silently.
    #[test]
    fn generated_text_entries_decide_completeness() {
        use super::super::generated::{key, BinaryInput, Digests, Modified};
        use crate::capture_cache::{Cache, Entry};
        let Some((dir, base)) = hook_repo("capture-hook-git-entries") else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let root = fs::canonicalize(dir.as_path()).unwrap();
        let cache_dir = temp_dir("capture-hook-git-cache");
        let hook = GitCaptureHook {
            identity: "test".into(),
            cache_dir: Some(cache_dir.as_path().to_string_lossy().into_owned()),
            globs: vec!["new.bin".into(), "big.bin".into()],
            max_file_bytes: 16,
            working_root: root.to_string_lossy().into_owned(),
        };
        fs::write(root.join("new.bin"), [5u8, 0, 5]).unwrap();
        fs::write(root.join("big.bin"), [0u8; 17]).unwrap();
        let k = key(
            &hook,
            &BinaryInput {
                change_type: crate::capture_hook::ChangeType::Add,
                path: "new.bin".into(),
                moved_from: None,
                base: None,
                modified: Some(Modified::Worktree("new.bin".into())),
                excluded: false,
            },
            None,
            Digests::new(
                &root,
                16,
                &Limits::default(),
                &AtomicBool::new(false),
                Instant::now(),
                None,
            )
            .modified(&Modified::Worktree("new.bin".into()))
            .as_deref(),
        )
        .unwrap();
        let cache = Cache::open(cache_dir.as_path()).unwrap();

        let absent = served_with_hook(&root, &base, &hook);
        assert!(absent
            .text
            .contains("=== generated text for new.bin unavailable ==="));
        assert!(!absent.complete);
        assert!(
            !absent.text.contains("big.bin unavailable"),
            "oversized is excluded"
        );

        // A hook that could not be set up has no cache: its files are unavailable, never silently
        // missing from a complete diff (#180 review f1).
        let unset = GitCaptureHook {
            cache_dir: None,
            ..hook.clone()
        };
        cache.put(&k, &Entry::Negative).unwrap();
        let failed = served_with_hook(&root, &base, &unset);
        assert!(failed
            .text
            .contains("=== generated text for new.bin unavailable ==="));
        assert!(!failed.complete);

        // A blob read past its deadline fails rather than blocking (review f3).
        let blob = git_out(&root, &[], &["rev-parse", "HEAD:a.bin"]).unwrap();
        let late = super::super::git::blob_digest(
            &root,
            &blob,
            16,
            Instant::now(),
            &AtomicBool::new(false),
        );
        assert!(late.is_err());
        let digest = super::super::git::blob_digest(
            &root,
            &blob,
            16,
            Instant::now() + Duration::from_secs(30),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(digest, crate::digest::sha256(&[1u8, 0, 2]));

        let declined = served_with_hook(&root, &base, &hook);
        assert!(declined
            .text
            .contains("=== no generated text for new.bin ==="));
        assert!(declined.complete, "{}", declined.text);

        let huge = Entry::Positive {
            display_path: "new.txt".into(),
            text: "x".repeat(super::super::generated::GENERATED_BUDGET + 1),
            note: None,
        };
        cache.put(&k, &huge).unwrap();
        let over = served_with_hook(&root, &base, &hook);
        assert!(over
            .text
            .contains("=== generated text for new.bin omitted: over budget ==="));
        assert!(!over.complete);
    }

    // ---- issue #197: the paging transaction, the operation lifecycle, and the envelope bound ----

    /// A child pool of this test module's own, with headroom — the same remedy, and the same
    /// reasoning, as `ISOLATED_WALK` one pool over. The production pool is capped at two because
    /// the service is serial; a test harness is not, so tests that compose a real diff refuse each
    /// other (and whatever else the suite is running) with `read_unavailable`. Serializing only
    /// these tests was not enough: the cap is global and other tests draw on it too.
    static ISOLATED_CHILD_LIVE: AtomicUsize = AtomicUsize::new(0);
    static ISOLATED_CHILD: ReadWatchdog = ReadWatchdog {
        budget: Duration::from_millis(REQUEST_BUDGET_MS),
        attempt_cap: Duration::from_millis(REQUEST_BUDGET_MS),
        backoff: Duration::ZERO,
        max_attempts: 1,
        live: &ISOLATED_CHILD_LIVE,
        cap: 64,
    };

    /// A bundle over `binding_repo`'s worktree, with a serve-record sink and overridable limits.
    ///
    /// The record goes in a directory of its own, never in the repository: the canonical diff
    /// composes untracked files in, so a record file under the root would change the very diff
    /// these tests page — and make a second pull of an unchanged tree differ from the first. That
    /// is issue #197's own inflation mechanism, and it caught this fixture first.
    #[allow(clippy::type_complexity)]
    fn diff_core(
        name: &str,
        tune: impl FnOnce(&mut Limits),
    ) -> Option<(
        crate::testutil::TempDir,
        crate::testutil::TempDir,
        String,
        Core,
        PathBuf,
    )> {
        let (dir, base, _head) = binding_repo(name, &[], "\n")?;
        let root = dir.as_path().to_path_buf();
        let mut bundle = git_bundle(&root);
        let mut limits = Limits::default();
        tune(&mut limits);
        bundle.limits = limits;
        let mut core = Core::new(bundle).unwrap();
        core.child_watchdog = &ISOLATED_CHILD;
        let outside = temp_dir(&format!("{name}-rec"));
        let record = outside.as_path().join("serverecord.jsonl");
        core.set_serve_record(record.clone());
        Some((dir, outside, base, core, record))
    }

    fn records(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Issue #242: a scripted walk that repeats its first request beside each cursor reaches the end,
    /// where the refusal used to send it back to page 1 until the budget ran out.
    #[test]
    fn a_diff_walk_that_repeats_its_arguments_reaches_the_end() {
        let Some((_dir, _rec_dir, base, mut core, _rec)) = diff_core("ev242-diff", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let whole = core
            .call("repository_diff", &json!({"base": base}))
            .unwrap();
        assert_eq!(whole["complete"], true);

        // `head` is left out at first and then sent as its default, which is the same request.
        let mut page = core
            .call("repository_diff", &json!({"base": base, "limit_bytes": 64}))
            .unwrap();
        let mut text = page["diff"].as_str().unwrap().to_string();
        let mut pages = 1;
        while let Some(cursor) = page["cursor"].as_str().map(str::to_string) {
            page = core
                .call(
                    "repository_diff",
                    &json!({"base": base, "head": "worktree", "path": null, "cursor": cursor,
                            "limit_bytes": 64}),
                )
                .unwrap();
            text.push_str(page["diff"].as_str().unwrap());
            pages += 1;
        }
        assert!(pages > 2, "the comparison must survive several pages");
        assert_eq!(text, whole["diff"].as_str().unwrap());
    }

    #[test]
    fn a_changed_argument_beside_a_cursor_is_refused_and_the_cursor_survives() {
        let Some((_dir, _rec_dir, base, mut core, _rec)) = diff_core("ev242-changed", |_| {})
        else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let first = core
            .call("repository_diff", &json!({"base": base, "limit_bytes": 64}))
            .unwrap();
        let cursor = first["cursor"].as_str().expect("a cursor").to_string();
        for changed in [
            json!({"cursor": cursor, "base": "head"}),
            json!({"cursor": cursor, "head": "index"}),
            json!({"cursor": cursor, "path": "a.txt"}),
        ] {
            let err = core.call("repository_diff", &changed).unwrap_err();
            assert_eq!(err.code, "invalid_arguments");
            assert!(
                err.message
                    .contains("differs from the request this cursor continues"),
                "{}",
                err.message
            );
        }
        core.call("repository_diff", &json!({"cursor": cursor}))
            .expect("a refused continuation must not cost the cursor");
    }

    /// The other paged tools share the rule, and an argument no tool takes is still unknown.
    #[test]
    fn list_and_search_accept_their_own_arguments_beside_a_cursor() {
        let dir = temp_dir("ev242-list");
        fs::create_dir(dir.as_path().join("sub")).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(dir.as_path().join("sub").join(name), "alpha\n").unwrap();
        }
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        for (tool, field, request, changed) in [
            (
                "repository_list",
                "entries",
                json!({"path": "sub", "limit": 1}),
                json!({"path": ""}),
            ),
            (
                "repository_search",
                "matches",
                json!({"query": "alpha", "path": "sub", "limit": 1}),
                json!({"query": "beta"}),
            ),
        ] {
            let mut args = request.clone();
            let mut seen = 0;
            loop {
                let page = core.call(tool, &args).unwrap();
                seen += page[field].as_array().unwrap().len();
                let Some(cursor) = page["cursor"].as_str() else {
                    break;
                };
                let mut other = changed.clone();
                other["cursor"] = json!(cursor);
                let err = core.call(tool, &other).unwrap_err();
                assert_eq!(err.code, "invalid_arguments", "{tool}: {}", err.message);
                args["cursor"] = json!(cursor);
            }
            assert_eq!(seen, 3, "{tool} must reach the end, once");
        }
        let err = core
            .call("repository_list", &json!({"cursor": "x", "base": "head"}))
            .unwrap_err();
        assert_eq!(err.message, "unknown argument 'base'");
    }

    /// The whole point of holding the text on the operation: a chain of N pages keeps one copy of
    /// the composed diff, not N, and no cursor carries one.
    #[test]
    fn a_diff_chain_holds_one_copy_of_the_text_whatever_its_page_count() {
        let Some((_dir, _rec_dir, base, mut core, _rec)) = diff_core("ev197-chain", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let mut page = core
            .call("repository_diff", &json!({"base": base, "limit_bytes": 64}))
            .unwrap();
        let mut pages = 1;
        while let Some(cursor) = page["cursor"].as_str().map(str::to_string) {
            assert_eq!(
                core.ops.len(),
                1,
                "one live operation, whatever the page count"
            );
            let held = core.cursors.values().next().expect("the live cursor");
            assert!(
                held.values[0].get("text").is_none(),
                "a cursor must not carry the diff text: {:?}",
                held.values[0]
            );
            page = core
                .call(
                    "repository_diff",
                    &json!({"cursor": cursor, "limit_bytes": 64}),
                )
                .unwrap();
            pages += 1;
        }
        assert!(
            pages > 2,
            "the fixture diff should take several 64-byte pages, took {pages}"
        );
    }

    /// Issue #246: every page of a diff can be asked for again, the last one included, and a repeat
    /// neither loses the walk nor lets it look finished before it is.
    #[test]
    fn a_diff_page_can_be_asked_for_again_with_the_same_cursor() {
        let Some((_dir, _rec_dir, base, mut core, rec)) = diff_core("ev246-again", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let whole = core
            .call("repository_diff", &json!({"base": base}))
            .unwrap()["diff"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(core.ops.is_empty(), "a one-page pull is not held");

        let mut page = core
            .call("repository_diff", &json!({"base": base, "limit_bytes": 64}))
            .unwrap();
        let mut text = page["diff"].as_str().unwrap().to_string();
        let mut pages = 1;
        while let Some(cursor) = page["cursor"].as_str().map(str::to_string) {
            let args = json!({"cursor": cursor, "limit_bytes": 64});
            let lost = core.call("repository_diff", &args).unwrap();
            // A repeat may ask for less, which is the way to get a cut page through.
            let smaller = core
                .call(
                    "repository_diff",
                    &json!({"cursor": cursor, "limit_bytes": 8}),
                )
                .unwrap();
            assert!(lost["diff"]
                .as_str()
                .unwrap()
                .starts_with(smaller["diff"].as_str().unwrap()));
            page = core.call("repository_diff", &args).unwrap();
            assert_eq!(page["diff"], lost["diff"]);
            assert_eq!(page["complete"], lost["complete"]);
            text.push_str(page["diff"].as_str().unwrap());
            pages += 1;
        }
        assert!(pages > 2, "the comparison must survive several pages");
        assert_eq!(text, whole);
        // The one-page pull and this walk's last page, served twice, are the only terminal records.
        let terminal = records(&rec)
            .iter()
            .filter(|r| r["terminal"] == true)
            .count();
        assert_eq!(terminal, 3);
    }

    #[test]
    fn a_repeated_change_page_is_served_again_and_a_lost_one_restarts() {
        let dir = temp_dir("ev246-change");
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let first = core
            .call("repository_change", &json!({"limit_bytes": 2}))
            .unwrap();
        let args = json!({"cursor": first["cursor"], "limit_bytes": 2});
        let page = core.call("repository_change", &args).unwrap();
        let again = core.call("repository_change", &args).unwrap();
        assert_eq!(page["content"], again["content"]);

        let err = core
            .call("repository_change", &json!({"cursor": "unknown"}))
            .unwrap_err();
        assert_eq!(err.code, "invalid_cursor");
        assert!(
            err.message
                .contains("Call repository_change again without a cursor"),
            "{}",
            err.message
        );
    }

    /// Finished diffs are kept for a repeat, but not without limit, and one that was dropped says how
    /// to get it back.
    #[test]
    fn only_the_latest_finished_diffs_are_kept() {
        let Some((_dir, _rec_dir, base, mut core, _rec)) = diff_core("ev246-kept", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        let mut last_cursors = Vec::new();
        for _ in 0..=FINISHED_OPS_KEPT {
            let first = core
                .call("repository_diff", &json!({"base": base, "limit_bytes": 64}))
                .unwrap();
            let args = json!({"cursor": first["cursor"]});
            assert_eq!(
                core.call("repository_diff", &args).unwrap()["complete"],
                true
            );
            last_cursors.push(args);
        }
        assert_eq!(core.ops.len(), FINISHED_OPS_KEPT);
        let err = core.call("repository_diff", &last_cursors[0]).unwrap_err();
        assert_eq!(err.code, "invalid_cursor");
        assert!(err.message.contains("without a cursor"), "{}", err.message);
        core.call("repository_diff", &last_cursors[1])
            .expect("a kept diff still serves its last page");
        assert_eq!(core.ops.len(), FINISHED_OPS_KEPT);
    }

    /// The rollback half of the transaction. A page refused by the cumulative byte cap must leave
    /// the counter untouched and its cursor usable, so the reviewer retries that page instead of
    /// recomposing the whole diff from byte 0 — the behaviour issue #197 was actually about.
    #[test]
    fn a_page_refused_by_the_byte_cap_rolls_back_and_the_same_cursor_still_works() {
        // Room for a couple of small pages and no more.
        // A small, *consistent* budget: `validate` requires one whole response to fit the
        // cumulative cap, and a response must clear the envelope reserve. So a page is up to
        // 4 KiB here and the whole turn is 8 KiB — room for the first page and not the second.
        let Some((dir, _rec_dir, base, mut core, rec)) = diff_core("ev197-rollback", |l| {
            l.max_response_bytes = 8 * 1024;
            l.max_total_bytes = 8 * 1024;
        }) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        // Make the change big enough to need several of those pages. An untracked file does it,
        // since the canonical diff composes those in whole — the same property that inflates the
        // served diff well past `git diff` in issue #197.
        fs::write(dir.as_path().join("big.txt"), "x\n".repeat(8 * 1024)).unwrap();
        let first = core
            .call(
                "repository_diff",
                &json!({"base": base, "limit_bytes": 4000}),
            )
            .unwrap();
        let cursor = first["cursor"]
            .as_str()
            .expect("a multi-page diff")
            .to_string();
        let charged = core.returned_bytes;
        assert!(charged > 0, "the first page committed its bytes");
        // The next page of the same size cannot fit what is left of the budget.
        let err = core
            .call(
                "repository_diff",
                &json!({"cursor": cursor.clone(), "limit_bytes": 4000}),
            )
            .unwrap_err();
        assert_eq!(err.code, "limit_exceeded", "{}", err.message);
        assert_eq!(
            core.returned_bytes, charged,
            "a refused page must charge nothing"
        );
        assert!(
            core.cursors.contains_key(&cursor),
            "the refused page's cursor is restored, so it can be retried"
        );
        assert_eq!(
            core.ops.len(),
            1,
            "its operation is still held for the retry"
        );
        // And the retry works, at the same offset, with a page that fits.
        let retried = core
            .call(
                "repository_diff",
                &json!({"cursor": cursor, "limit_bytes": 16}),
            )
            .unwrap();
        assert!(retried["diff"].as_str().is_some_and(|d| !d.is_empty()));
        // The refusal is reported to the caller, and carries no `op` so the floor ignores it.
        let written = records(&rec);
        let refusals: Vec<&Value> = written
            .iter()
            .filter(|r| r.get("refused").is_some())
            .collect();
        assert_eq!(refusals.len(), 1, "{written:?}");
        assert!(refusals[0].get("op").is_none());
    }

    /// The false-approval half. A page the reviewer never received must not be recorded as served:
    /// the gate reads these records, and `terminal: true` on an undelivered page is what let an
    /// approval rest on a diff that was never finished.
    #[test]
    fn a_rolled_back_page_writes_no_serve_record() {
        let Some((_dir, _rec_dir, base, mut core, rec)) = diff_core("ev197-record", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        // One page, terminal, but rolled back as cancellation or `response_too_large` would.
        let page = core
            .call_with_receipt("repository_diff", &json!({"base": base}), Instant::now())
            .unwrap();
        assert_eq!(
            page["complete"], true,
            "the fixture diff fits one default page"
        );
        core.rollback_pending();
        assert!(
            records(&rec).is_empty(),
            "an undelivered page is not evidence: {:?}",
            records(&rec)
        );
        assert!(
            core.ops.is_empty(),
            "and its operation is dropped, not left held"
        );
        assert_eq!(core.returned_bytes, 0, "and nothing is charged");
        // Committing the same page instead does record it.
        core.call("repository_diff", &json!({"base": base}))
            .unwrap();
        let written = records(&rec);
        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0]["terminal"], true);
    }

    /// An equal-digest re-pull shares the held text instead of allocating a second copy, which is
    /// what bounds retention to one copy per distinct diff content (review round 3 f7).
    #[test]
    fn a_repeat_pull_of_an_unchanged_diff_shares_the_held_text() {
        let Some((_dir, _rec_dir, base, mut core, _rec)) = diff_core("ev197-share", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        // Page sizes small enough that both pulls stay open while we compare them.
        let args = json!({"base": base, "limit_bytes": 64});
        let a = core.call("repository_diff", &args).unwrap();
        assert!(
            a["cursor"].is_string(),
            "need an unfinished chain to hold the op"
        );
        let b = core.call("repository_diff", &args).unwrap();
        assert!(b["cursor"].is_string());
        assert_eq!(core.ops.len(), 2, "two distinct operations");
        let mut held = core.ops.values();
        let (first, second) = (held.next().unwrap(), held.next().unwrap());
        assert_eq!(first.digest, second.digest, "same tree, same digest");
        assert!(
            Arc::ptr_eq(&first.text, &second.text),
            "an equal-digest re-pull shares one allocation"
        );
    }

    /// Issue #200. A block or evidence repair runs as a *second* evidence-server process under the
    /// same review nonce, appending to the same serve-record, with a fresh `Core` whose call
    /// counter restarts at 0. Op ids built from `{nonce}-diff-{calls}` therefore collided, and
    /// `aggregate_serve_records` groups by op id — so two different pulls merged into one record
    /// and the later digest silently became the op's identity. Op ids must differ per process.
    #[test]
    fn two_evidence_servers_under_one_nonce_mint_different_op_ids() {
        let Some((_dir, _rec_dir, base, mut first, rec_a)) = diff_core("ev200-a", |_| {}) else {
            eprintln!("skipping: git is not on PATH");
            return;
        };
        // A second Core over the same root, with the *same* bundle nonce — what a repair child
        // gets, since `run_block_repair` reuses the review id and the bundle.
        let mut bundle = git_bundle(_dir.as_path());
        bundle.limits = Limits::default();
        let mut second = Core::new(bundle).unwrap();
        second.child_watchdog = &ISOLATED_CHILD;
        let rec_b = rec_a.parent().unwrap().join("second.jsonl");
        second.set_serve_record(rec_b.clone());
        assert_eq!(
            first.bundle.nonce, second.bundle.nonce,
            "the premise: a repair reuses the review nonce"
        );

        let args = json!({"base": base});
        first.call("repository_diff", &args).unwrap();
        second.call("repository_diff", &args).unwrap();
        let op_of = |path: &PathBuf| {
            records(path)[0]["op"]
                .as_str()
                .expect("a recorded op id")
                .to_string()
        };
        let (a, b) = (op_of(&rec_a), op_of(&rec_b));
        assert_ne!(
            a, b,
            "two evidence servers under one nonce must not share an op id"
        );
        // Both still start with the review nonce, which is what ties them to this review.
        assert!(a.starts_with(&first.bundle.nonce) && b.starts_with(&second.bundle.nonce));
    }

    /// The transaction is not a `repository_diff` privilege (review f1 on the implementation).
    /// Every paginated route takes and stores its cursors through the same two helpers, so a page
    /// whose response is never written leaves the pagination exactly as it found it — otherwise a
    /// cancelled `repository_list` continuation would strand the walk on `invalid_cursor`.
    #[test]
    fn a_rolled_back_page_restores_a_non_diff_cursor_too() {
        let dir = temp_dir("ev197-generic-cursor");
        for i in 0..4 {
            fs::write(dir.as_path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let first = core
            .call("repository_list", &json!({"path": "", "limit": 1}))
            .unwrap();
        let cursor = first["cursor"]
            .as_str()
            .expect("more entries than the limit")
            .to_string();
        // Take a continuation and then lose it, as cancellation or an unwritten response would.
        let page = core
            .call_with_receipt(
                "repository_list",
                &json!({"cursor": cursor.clone(), "limit": 1}),
                Instant::now(),
            )
            .unwrap();
        let successor = page["cursor"].as_str().map(str::to_string);
        core.rollback_pending();
        assert!(
            core.cursors.contains_key(&cursor),
            "the consumed cursor is restored"
        );
        if let Some(successor) = successor {
            assert!(
                !core.cursors.contains_key(&successor),
                "and the undelivered successor is not left behind"
            );
        }
        // So the same continuation can simply be asked for again.
        let retried = core
            .call("repository_list", &json!({"cursor": cursor, "limit": 1}))
            .unwrap();
        assert_eq!(retried["entries"], page["entries"]);
    }

    /// A cursor handed to the wrong tool is a caller mistake, and must not cost the caller the
    /// cursor: the route that owns it can still continue.
    #[test]
    fn a_cursor_offered_to_the_wrong_tool_survives_the_refusal() {
        let dir = temp_dir("ev197-cursor-route");
        for i in 0..4 {
            fs::write(dir.as_path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let mut core = Core::new(bundle(dir.as_path())).unwrap();
        let first = core
            .call("repository_list", &json!({"path": "", "limit": 1}))
            .unwrap();
        let cursor = first["cursor"].as_str().expect("a cursor").to_string();
        let err = core
            .call("repository_search", &json!({"cursor": cursor.clone()}))
            .unwrap_err();
        assert_eq!(err.code, "invalid_cursor", "{}", err.message);
        assert!(
            err.message.contains("belongs to repository_list"),
            "{}",
            err.message
        );
        let resumed = core.call("repository_list", &json!({"cursor": cursor, "limit": 1}));
        assert!(
            resumed.is_ok(),
            "the list cursor still works: {:?}",
            resumed.err()
        );
    }

    /// `max_change_bytes` sits under `max_response_bytes`, so only escaping can push a page past
    /// the transport cap. Before issue #197 that refused a legal request and destroyed the chain.
    #[test]
    fn a_page_of_escape_heavy_text_still_fits_the_response_cap() {
        let dir = temp_dir("ev197-envelope");
        let core = Core::new(bundle(dir.as_path())).unwrap();
        let limits = Limits::default();
        // Every byte costs 6 encoded, the worst `json_escaped_char_len` case.
        let text: String = std::iter::repeat_n('\u{1}', limits.max_change_bytes as usize).collect();
        let end = core.page_end(&text, 0, limits.max_change_bytes as usize);
        assert!(end > 0, "a page must always advance");
        assert!(
            end < text.len(),
            "this input is only interesting if the bound actually bit"
        );
        // A worst-case-shaped result: the page, plus a cursor token of the real format.
        let page = text_result("diff", text[..end].to_string(), end, Some("n".repeat(96)));
        let encoded = serde_json::to_vec(&page).unwrap().len();
        assert!(
            encoded <= limits.max_response_bytes as usize,
            "a served page must fit the response cap: {encoded} bytes"
        );
    }
}
