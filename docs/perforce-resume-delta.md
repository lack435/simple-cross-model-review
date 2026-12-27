# Perforce resume delta — design

Status: **implemented and merge-gate approved** (see [Implementation status](#implementation-status)).
This document was the plan; it went through five rounds of cross-model review (see
[Review history](#review-history)) before implementation, and the implementation itself went
through eight rounds of this repository's own `cross-review` gate (Codex, gpt-5.6-luna, effort=max)
ending in APPROVE — "no remaining fail-open elision path."

## Implementation status

The engine is built and lives in `src/digest.rs`, `src/vcs/baseline.rs`, `src/vcs/perforce.rs`,
`src/session.rs`, `src/vcs/mod.rs`, `src/reviewer/mod.rs`, `src/config.rs`, `src/errors.rs` and
`src/tools.rs`. It is fail-closed on every uncertain signal — any truncation, lossy or incomplete
output, dropped record, unknown file type, unconfirmed capture identity, digest failure, or
un-persistable turn records `Disabled` and re-captures in full rather than risk an incorrect
collapse. Two deliberate **conservatisms** remain (both only ever *disable* elision, never elide
wrongly) as candidate follow-ups:

- **`Full` is gated on whole-segment completeness, binary files aside.** A changelist records a
  `Full` baseline only when every segment has no per-file omission at all, except files left out
  only because they have no text to show — binary, of a known non-text type, or content-free, or
  a submitted/shelved add whose content is not captured (issue #184). Such a file hides nothing a re-capture would show (its note is the same every turn and
  its bytes never reach the reviewer either way), so it keeps the segment's own `complete` flag
  false but leaves its file list whole. A changelist with an out-of-root, unreadable, cut, or
  otherwise omitted file still records `Disabled` and will not elide next turn, even though its
  *other* files are perfectly elidable. The design's finer "complete inventory vs complete unit"
  split (invariant 4) would let those files collapse; the implementation takes the stricter line.
- **The authoritative shelf ledger (`describe -s -S`, invariant 4) is not yet added,** and
  removed/restored transition notes are emitted **only for the pending workspace basis** —
  suppressed for submitted (immutable, so a "removed" file could only be a capture artifact) and
  shelved (no authoritative ledger). Collapse stays safe for all three bases. Adding the ledger
  would re-enable shelved transitions.

Not yet done: the live `smoke.ps1` round trip against a real Perforce server (needs a server;
the gated `live_capture_against_a_real_changelist` unit test covers the capture path when
`CROSS_REVIEW_P4_TEST_*` are set), and the cross-review merge gate on the implementation diff.

## Problem

PR #36 gave the **git** backend an incremental resume delta: on a re-review under the same
session, the reviewer is sent only `<prior_head>..HEAD` — the commits added since its last
turn — instead of the whole configured range again. The reviewer still holds the earlier
full diff in its resumed conversation, so it re-checks its findings against the delta rather
than re-reading the entire change every turn.

The **Perforce** backend has no equivalent. Every resumed turn re-captures and re-sends the
full changelist diff (up to the `MAX_DIFF_BYTES` cap). For a large changelist re-reviewed
several times in the act-on-feedback loop, that re-spends the reviewer's context — and the
caller's token budget — on content the reviewer has already seen. This is the exact waste
the git delta refuses to pay, and it is not acceptable for Perforce either.

## Why git's mechanism cannot be ported

Git deltas along an **immutable, ancestry-checkable commit range**. A Perforce changelist
gives none of that: a **pending** changelist mutates in place, a **shelved** one can be
replaced (`p4 shelve -f`), and a **submitted** one is immutable. The git delta's precondition
is absent for the mutable cases and moot for the immutable one. The *purpose* — don't
re-spend the reviewer's context on bytes it already saw — is still achievable, through a
different mechanism.

## Mechanism: per-file elision keyed on the reviewer's own view

On a genuine resume, for each **elidable evidence unit**, compare a **fingerprint of the exact
evidence the reviewer was shown last turn** against this turn's. Units whose fingerprint
matches, and whose surrounding inventory proves they are still present and complete, collapse
to a single line; everything else is shown in full and explicitly labelled.

The claim to the reviewer is **byte-identity with what it was shown** — directly verifiable,
no ancestry proof needed. Deliberately **coarse**: a unit that changed at all is re-sent
whole.

### What is elidable, and what is not

Only **token-heavy textual content** participates in elision:

- **Elidable:** a file's textual `p4 diff` section, a **pending** added file's body (read
  from the workspace and rendered separately at `src/vcs/perforce.rs:565`, `:628`, `:951`), and,
  since issue #159, a **pending** deleted text file's removed content. That content is printed from
  its have-revision (`p4 print -q depot#rev`) as an all-removed hunk, and it is a text-diff unit
  against that revision like any edit.
- **Never elidable — rendered in full every turn:** binary files, deletes whose content could not
  be shown (binary or untyped, unknown have-revision, a failed or cut `p4 print`), files opened but
  restored to depot content (including line-ending-only differences; no diff section),
  unreadable/omitted content, content that required **lossy UTF-8 decoding** (see invariant 1),
  and every metadata note. These are
  already one-liners, so eliding them saves nothing and only widens the attack surface.
  `p4 diff -du -dl` runs **without** `-t`, so a same-type binary edit
  yields identical *empty* textual evidence on both turns; making binary non-elidable removes
  that hazard outright.
- **Server-side added content (submitted/shelved):** `describe` and the shelved command omit
  `-a` (`src/vcs/perforce.rs:308`, `:715`), which Perforce requires to emit added bodies, so
  that content is not captured today and is classified **omitted / non-elidable** in v1.

Pending workspace text diffs ignore line endings (`-dl`) before the shared capture budget
is applied. An EOL-only open is named in the listing as having no textual changes ignoring
line endings; content, space and tab changes still produce hunks. Submitted/shelved diffs
and added-file contents retain their existing behavior. `-dl` is documented as far back as
the [Perforce 2003.2 command reference](https://legacy-docs.perforce.com/doc.032/manuals/cmdref/diff.html).
The combined `-du -dl` invocation and capture behavior were tested with P4/P4D
2025.2/2907753 on Windows. Run `test-perforce-line-endings.ps1` (requires `p4`, `p4d` and
`cargo`) for the synthetic local-server regression; it makes no model calls.

Each edit or delete costs its own `p4` command, because one `p4 diff` over many files prints no
per-file banner and cannot be split safely (issue #119). Eight run at once, within the capture's
60-second limit (issue #244). `test-perforce-slow-server.ps1` covers both a slow server that finishes
and one that runs out of time.

## Complete case coverage

| CL type | Between-turn behaviour | Result |
|---|---|---|
| **Pending** | mutates in place (edit reworked, reverted, restored-in-place, newly opened) | per-file elision of text diffs and pending add bodies — the primary win |
| **Shelved** (`include_shelved`) | shelf can be replaced | fingerprinted in its own basis namespace, against an authoritative shelf ledger |
| **Submitted** | immutable | **all elidable units** collapse. Non-elidable notes still render |

Note the framing: a re-review collapses *all elidable units*, not "the whole changelist" —
binary or omitted evidence, including a delete whose content could not be shown, is still shown
every turn. The reviewer-facing note says
exactly that, so the reviewer never reads a collapsed prompt as "nothing here changed."

## Identity and inventory

### Evidence-unit key and entry

Key: `(changelist number, basis, evidence kind, depot path)` —

- **changelist number** (R1-F1): a depot path can appear in several requested changelists,
  each its own `Segment` (`src/vcs/perforce.rs:217`, `:869`).
- **basis**: pending/workspace, shelved, or submitted.
- **evidence kind**: `text-diff` / `pending-add-body` / `non-elidable-note`; a path that
  changes kind registers as a mismatch, not a coincidental key hit.
- **depot path**: the stable Perforce identity, canonicalised as the backend already does.

Each entry carries: state (`present/elidable` with fingerprint, `present/no-diff`, or
`present/non-elidable`), action, type, and — for elidable entries — the **comparator ID** (the
revision the diff was taken against; see invariant 2). The comparator ID is also folded into
the hashed canonical input, so a base-revision change alone busts the fingerprint even when
the rendered body is identical (R3-F1). A missing or ambiguous comparator ID makes the unit
non-elidable — **except** a `pending-add-body`, which has no depot base by definition and
carries the explicit sentinel comparator `NoDepotBase` (also folded into the hash). Without
that sentinel the "missing comparator → non-elidable" rule would make every pending add body
non-elidable and forfeit one of the primary wins (R4-F1); with it, an unchanged pending add
body elides and a changed one does not.

### The persisted state is an inventory, not just fingerprints

The map holds **every** evidence-unit key present last turn (R2-F1), so this turn can classify
each transition:

- key gone this turn → **removed** — asserted **only when both inventories are known
  complete** (see completeness); a truncated listing could otherwise fake a removal.
- key present but now `no-diff` where it was a diff (an edit restored to depot content, still
  open) → rendered as *"has no diff this turn: restored to its depot revision, or listed under
  Not shown (for example, now binary); the diff you saw no longer applies"* —
  never silently dropped, never elided.
- kind/action/type change → shown in full.
- **matched (elided) unit** → the collapsed line is *not* hashed; instead the prior full
  fingerprint is **carried forward** into the new inventory after the current *unelided*
  candidate is hashed and confirmed equal, and the entry stays in the inventory (R3-F5). An
  elided unit is therefore still fully represented for the next turn's classification.

## Correctness invariants

### 1. Fingerprint the canonical rendered unit; commit only when fully shown or carried forward

The fingerprint is over the **canonical bytes of the evidence unit as the reviewer receives
it** — not raw `p4` output, since submitted/shelved reconstruct their sections
(`src/vcs/perforce.rs:1334`, `:1524`, `:1551`) (R2-F2). It is computed **provisionally** during
capture and enters the baseline **only** when the unit was either rendered completely this
turn, or matched-and-carried-forward per the rule above (R3-F5). A unit cut by the
`MAX_DIFF_BYTES` budget, or never reached, is discarded from the baseline — hash early, commit
late.

Because the reviewer only ever sees text decoded with `String::from_utf8_lossy`
(`src/vcs/perforce.rs:668`, `src/reviewer/mod.rs:548`), distinct raw bytes can map to the same
displayed text. Hashing displayed bytes correctly protects *what was shown*, but not the
underlying file identity. So any unit whose content **required lossy decoding is classified
non-elidable** (R3-F6); storing an additional raw-byte digest is the alternative if that
proves too conservative in practice.

This is only enforceable with a plumbing change: `RunOutcome` retains a decoded `String` and
the runner calls `from_utf8_lossy` without recording whether any replacement occurred
(`src/reviewer/mod.rs:282`, `:548`), so the backend cannot currently tell valid UTF-8 from
lossy output (R4-F2). The runner must either preserve raw stdout or expose a `stdout_lossy`
flag, propagated to each affected evidence unit. Until it does, the fail-closed fallback is
to disable elision for any command output that could have been lossy-decoded.

### 2. Comparator identity is defined per basis and persisted

Each basis has its own comparator identity; where it cannot be established from the captured
evidence the unit is non-elidable (R2-F2, R3-F1):

- **Submitted** — immutable. `describe` diffs against the previous revision; the `#N` in the
  affected-file header is the *changed* revision, and `(CL, path, #N)` identifies the unit
  permanently, so a fingerprint over its diff bytes is stable by construction.
- **Shelved** — `describe -S`'s previous-revision basis. A shelf can be replaced, so content
  is fingerprinted and the basis revision is the comparator ID.
- **Pending** — the live case. `p4 diff` compares the workspace file against the revision open
  for edit, and `p4 have` can move after a sync even for an open file, so a byte-identical
  workspace can yield a different diff. The comparator revision is taken from the **same** diff
  evidence, never a separate `p4 have`; if not recoverable there, the unit is non-elidable.
- **Pending add body** — has no depot base, so its comparator is the sentinel `NoDepotBase`
  (R4-F1). It is a real comparator, not a "missing" one, so the add body remains elidable; the
  sentinel is in the hashed input so a `pending-add-body` can never key-collide with a
  `text-diff` for the same path.

The comparator ID lives in each elidable entry **and** in the hashed input (invariant 1), so
neither a dropped `#N` on reconstruction nor a silent base move can elide a changed diff.

### 3. A persisted fingerprint needs a collision-resistant, versioned digest

The diff is **attacker-influenced content from an untrusted repository**. FNV can be
*deliberately* collided by an author who controls both revisions, slipping a changed file past
the merge gate as "unchanged" (R1-F4). The digest is **Windows CNG `BCryptHashData` /
SHA-256** via FFI — dependency-free on this Windows-only tool, OS-vetted. **Every CNG failure
discards the candidate baseline** (elision disabled). `DefaultHasher` is separately unusable
(not stable across Rust releases; persisted). Store `(length, digest, algorithm + schema
version)`; the **schema version** invalidates the map when the algorithm, the canonicalisation,
or the `p4` invocation (including diff flags) changes.

### 4. Completeness is per unit *and* per inventory, from trustworthy ledgers

Elision requires the unit was shown completely **and** its inventory is complete. Sources that
mark a unit or a whole changelist non-elidable / inventory-incomplete (R1-F3, R2-F4, R3-F3,
R3-F7):

- `MAX_DIFF_BYTES` (400 KB when this was written, 1.5 MB since issue #240) rendering budget;
- the **8 MiB process-output cap** (`src/reviewer/mod.rs:31`, `:289`), which retains only a
  *prefix* — render the prefix without elision and preserve the incompleteness, do **not**
  claim a full capture that cannot recover the suffix;
- truncated `describe` / `opened` / `where` output (`src/vcs/perforce.rs:309`, `:1120`,
  `:1147`, `:1166`);
- a **`where` failure**, which `where_of` turns into an *empty map* indistinguishable from "no
  mappings" — treated as unknown path resolution → non-elidable, inventory incomplete;
- failed/timed-out `p4` commands, and malformed/ambiguous diff sections;
- the per-file and total add-body caps (`MAX_UNTRACKED_*`);
- the **description cap** (`cap_desc` / `MAX_DESC_BYTES`, `src/vcs/perforce.rs:998`) and the
  **omission-note cap** (`MAX_OMISSION_NOTES`, `src/vcs/shared.rs:194`): when metadata or notes
  are suppressed, the turn cannot record `Full`;
- a skipped changelist or a cancelled capture.

For the **shelved inventory specifically**, deriving keys from parsed `-du` diff sections alone
is not a trustworthy ledger — omitted-add, binary, no-diff, and delete files may emit no
section (R3-F3). Take an authoritative shelf listing (`p4 describe -s -S`, tagged), cross-check
it against the diff sections, and mark the inventory incomplete on any disagreement.

"Complete inventory" (the file *list* is whole → "removed" can be asserted) and "complete unit"
(this file's *content* was fully shown → it can be elided) are tracked separately.

### 5. The resume binding covers backend, capture mode, and workspace — checked where each is knowable

The session binds only `changes` today (`src/session.rs:46`), checked pre-capture by
`resume_block`. That is insufficient (R2-F3, R3-F2):

- **Backend identity.** `SessionRecord` has no VCS field, so a Git record (`changes == None`)
  can satisfy the Perforce-only binding logic (`src/tools.rs:1221`). Add a backend/VCS field
  and **reject cross-Git/Perforce resumes** at `resume_block` (pre-capture — it is knowable
  from config there).
- **`include_shelved`.** Persist it; a session that showed a shelf on turn 1 and omits it on
  turn 2 must not leave that shelf silently in scope.
- **Resolved Perforce client / capture identity.** The client is resolved *inside* capture
  (`src/vcs/perforce.rs:78`), so `resume_block` cannot see it (R3-F2). Two acceptable shapes:
  a lightweight Perforce **identity preflight** (resolve client) before `resume_block`, so a
  mismatch refuses consistently with the `changes` check; or — v1's minimum — the backend
  **validates the capture identity + `include_shelved` before it consults the prior
  inventory** and, on mismatch, takes a full capture with elision disabled. Either way the
  inventory is never consulted until identity is confirmed.

  **Capture identity** is not the client *name* alone: a changed `P4CONFIG`/`P4PORT` server,
  client view, root/`AltRoots`, or charset can remap paths and content while the name stays
  the same (R4-F4). Define it as a canonical effective identity over at least
  `(server P4PORT, client spec/view, client root and AltRoots, charset)`, resolved from the
  same `p4 info`/`p4 client` the capture already runs (`src/vcs/perforce.rs:1013`, `:1043`,
  `:1173`), and store that canonical form in the binding.

### 6. The baseline is the last *persisted* successfully-parsed turn

Elision consults the map only on a genuine resume: `fresh: true` clears `prior`
(`src/tools.rs:179`); a stale/mismatched session is refused at `resume_block`;
`SESSION_NOT_FOUND` is post-capture (`src/tools.rs:790`, `:831`) and forgets the session.

A failed turn — including a failed `fresh` — does not `record_turn` (`src/tools.rs:824`,
`:1110`), so the prior record persists untouched, which is safe because it came from a real
parsed turn against the same binding.

But a parsed turn whose **state-write itself fails** is *not* safe (R3-F4): the review is
delivered even when `record_turn` fails (`src/tools.rs:1110`, `:1136`), so the reviewer has
advanced while the persisted inventory has not — a later turn could elide against a superseded
baseline and hide a transition. So a `record_turn` failure for a Perforce session carrying a
baseline **poisons the session** so the next call cannot resume the stale inventory and must
go `fresh`. The baseline is thus the last *persisted* parsed turn, not merely the last parsed
one.

Poisoning must be **fail-closed**, which the existing `forget` is not: the `SESSION_NOT_FOUND`
path `.ok()`s its `forget` error (`src/tools.rs:831`), so if the state file is unavailable the
stale mapping survives and a later call can still resume against the superseded inventory
(R4-F3). Two properties make it durable:

- **Read-side enforcement.** A resume that cannot load and parse the session record, or finds
  it flagged poisoned, disables elision (goes `fresh`) rather than trusting a partial read. A
  failed write therefore cannot *produce* a trusted baseline on the next read.
- **No torn state.** `record_turn` writes via atomic rename, so a failed write leaves the
  wholly-consistent prior record — never a half-updated inventory.

The residual case is a record that is intact but *stale* because a prior write was lost while
the reviewer's conversation advanced (turn 2 delivered, its write failed, turn 3 resumes a
turn-1 record). Because the lost write also failed to advance `turns`, the baseline carries the
turn number it was captured at; a resume whose reviewer session is detectably ahead of that
number disables elision. How reliably each reviewer CLI exposes its own turn/conversation
position is an implementation-time verification item, and where it cannot be established the
conservative default is again to disable elision.

## State model

An explicit three-state value on the session, written explicitly every turn (never via
`SessionStore`'s "retain old `Option` if new is `None`" behaviour, `src/session.rs:169`,
`:173`):

- `Full(inventory)` — the previous persisted turn captured every changelist completely, apart
  from binary files (issue #184), and suppressed no metadata/notes; only this state permits
  elision.
- `Disabled` — the previous persisted turn was incomplete in any way invariant 4 lists, or
  exceeded the entry/byte caps; the next turn full-captures.
- absent — first turn, a git session, a cross-backend/poisoned record, or a record predating
  the field.

Bounds: concrete **entry** and **total-byte** caps; past either the turn records `Disabled`
with a stated warning. Perforce-only, `#[serde(default)]`, stored beside the git
`head_sha`/`base_sha`, carrying its **schema version** and **backend identity**; a version or
backend mismatch on read invalidates it to absent.

## Reviewer-facing rendering

A framing note up front, mirroring git's follow-up preamble (`render` in `src/vcs/git.rs`):
the reviewer saw the **complete captured evidence** for the changelist(s) earlier in this
session (not the full changelist — server-side added bodies are omitted, and binary files and
deletes whose content could not be shown are represented by notes), **all elidable files** are collapsed to one line, only what
moved is shown in full, non-elidable evidence is still shown, and it should re-check its
earlier findings. Then the per-file transition lines, including the
explicit *removed*, *restored-to-depot*, and *shelf-no-longer-in-scope* notes. This replaces
the current `resumed_capture_note` in `tools.rs`.

## Change surface

- **`src/vcs/perforce.rs`** — the bulk: addressable evidence units (diff section, pending add
  body, non-elidable notes); per-basis comparator capture; authoritative shelf ledger
  (`describe -s -S`) cross-checked against diff sections; provisional fingerprints over
  canonical unit bytes committed only when fully shown or carried forward; in-capture
  client/`include_shelved` validation before consulting the inventory; the resume-delta
  decision as its own function.
- **CNG digest helper** — a small `unsafe` FFI wrapper over `BCryptHashData` (SHA-256) with a
  runtime "digest unavailable → disable elision" path; VCS-neutral, beside the shared
  primitives.
- **`src/reviewer/mod.rs`** — expose whether a command's stdout was lossy-decoded (a
  `stdout_lossy` flag on `RunOutcome`, or preserved raw bytes), propagated to each evidence
  unit so invariant 1 can classify lossy content non-elidable.
- **`src/session.rs`** — the `Full(inventory)`/`Disabled` value, schema version, **backend
  identity**, and the extended binding (`include_shelved`, client identity) on
  `SessionRecord`/`TurnFacts`, `#[serde(default)]`; `resume_block` extended to reject
  cross-backend resumes and check the mode where knowable.
- **`src/tools.rs`** — poison the session on `record_turn` failure for a baseline-carrying
  Perforce session; thread the prior baseline into `capture` like `GitResumeBaseline`.
- **`src/vcs/mod.rs`** — prefer a unified `resume` enum over two backend-specific `Option`s.
- **config** — **decision:** widen `resume_incremental_diff` (`src/config.rs:324`) to a
  backend-agnostic contract (one switch governs incremental resume for whichever backend is
  active) and update its documentation, rather than adding a second Perforce-only switch.

## Test plan

- **Unit:** fingerprint stability across a simulated restart; shared depot path across two
  changelists keyed distinctly (F1); every transition including *restored-to-depot/no-diff*,
  kind-change, and an **elided unit carried forward then returning changed** (R3-F5); per-basis
  comparator identity and a base-rev change with identical body → not elided (R3-F1/F2); binary
  same-type edit → not elided (F2); an unchanged **pending add body elides** under the
  `NoDepotBase` sentinel while a changed one does not (R4-F1); lossy-decoded content →
  non-elidable, with the `RunOutcome` lossy flag actually propagating (R3-F6/R4-F2); a changed
  **capture identity** (server/view/root/charset behind an unchanged client name) → not elided
  (R4-F4); every completeness source including `where`-failure, 8 MiB prefix truncation, and
  the description/omission caps → non-elidable, "removed" suppressed on incomplete inventory
  (F3/F4/R3-F3/R3-F7); shelved authoritative-ledger disagreement → incomplete (R3-F3);
  provisional hash discarded for a budget-truncated unit (R2-F4); `include_shelved`/client
  change → not elided (R2-F3/R3-F2); cross-backend record rejected (R3-F2); **`record_turn`
  failure poisons the session** so the next turn goes fresh, **including when `forget` itself
  fails** (read-side enforcement) (R3-F4/R4-F3); digest-unavailable → disabled (F4);
  schema/backend-version mismatch invalidates the map.
- **Golden render snapshots** for the resumed Perforce prompt: a mixed turn with collapsed,
  modified, added, removed, and restored-to-depot units.
- **Live smoke** (`smoke.ps1 -Reviewer codex`) against a real pending changelist edited between
  turns — verifies the round trip, that turn 2 is billed materially less, and the `p4 diff -du`
  / `describe -s -S` output for binary, move/delete, and shelved cases that cannot be validated
  without a real server.

## Optional later layer (not v1)

Skip the `p4 diff` on unchanged files via `p4 fstat` (have-rev plus a workspace content hash)
or shelf digests, comparing metadata *including base rev* before diffing. Cuts capture
wall-clock too. Kept out of the first cut: the token win is fully delivered without it.

## Open decisions / risks

- **Server-side added bodies** — pass `-a` to `describe`/shelved and fingerprint those bodies,
  or keep them omitted/non-elidable as v1 does.
- **8 MiB prefix recovery** — reissue per-file commands to recover a truncated suffix vs v1's
  "render the prefix, disable elision."
- **Client-identity check placement** — preflight before `resume_block` vs in-capture
  full-capture fallback (both specified in invariant 5).
- **CNG FFI vs a vendored SHA-256** — leaning CNG for the OS-vetted property.
- **Rename detection** — `move/add` + `move/delete` pairing is later polish.
- **Dogfooding** — touches `session.rs` serialization, the resume binding, and the capture
  seam; point the gate reviewer at the completeness/inventory invariants, the digest boundary,
  per-basis comparator identity, the extended/backend-aware binding, and the write-failure
  poisoning.

## Review history

- **Round 1 (Codex, gpt-5.6-luna, max):** REQUEST CHANGES, six findings — all accepted (key
  changelist number; whole-evidence-unit fingerprint with binary non-elidable; completeness
  beyond `MAX_DIFF_BYTES`; collision-resistant CNG SHA-256 + schema version; per-basis base-rev
  with unknown→non-elidable; explicit `Full`/`Disabled` state).
- **Round 2:** F1 and F4 resolved, F2 substantially. REQUEST CHANGES, all accepted (full prior
  inventory with evidence kind; per-basis comparator identity and hash-rendered-not-raw with
  provisional-commit; bind `include_shelved` + client; 8 MiB prefix handling and more
  completeness sources; server-side added bodies need `-a` → omitted in v1; baseline = last
  successfully parsed turn; config contract git-only).
- **Round 3:** R2-F5 resolved, R2-F4 mostly. REQUEST CHANGES, all accepted (persist the
  comparator ID in the entry and hashed input; add a backend-identity field and validate
  client where knowable, since it resolves in-capture; authoritative shelf ledger via
  `describe -s -S`; poison the session on `record_turn` write failure; carry forward an elided
  unit's fingerprint; lossy-decoded content non-elidable; qualify framing to "all elidable
  units", add description/omission caps to completeness, and decide to widen
  `resume_incremental_diff` to backend-agnostic).
- **Round 4:** R3-F1/F3/F5/F7 resolved, R3-F2 resolved, R3-F4/F6 partially open; no structural
  objection to per-file coarse elision. REQUEST CHANGES, all accepted: `NoDepotBase` sentinel
  comparator for pending add bodies so they stay elidable (R4-F1); a `RunOutcome` lossy flag,
  since the runner currently hides whether `from_utf8_lossy` replaced anything (R4-F2);
  fail-closed poisoning with read-side enforcement, since the existing `forget` `.ok()`s its
  error (R4-F3); a concrete capture-identity definition (server/view/root/charset, not just the
  client name) (R4-F4).
