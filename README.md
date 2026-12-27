# cross-review

An MCP server that hands your work to a **different model** for review, and gives you back
what it said.

Claude Code asks Codex. Codex asks Claude. One request, one response — the calling agent
decides what to do with the feedback. No orchestration, no multi-agent choreography.

Windows only. A single self-contained executable — no Node, no Python, no DLLs. Vendor the
`.exe` into a repository and a fresh clone works.

## Why

An agent reviewing its own work shares its own blind spots. A different model, with a
different training run and different failure modes, finds things the author could not. This
makes that a single tool call.

## Requirements

On the machine running the calling agent:

- The **reviewer's** CLI, installed and signed in — Codex (`codex login`) if Claude Code is
  the caller, or Claude Code (`claude auth login`) if Codex is the caller.

If the reviewer CLI is missing, signed out, rate-limited, or rejects the pinned model, the
tool call fails loudly with an explicit message telling the agent to stop and telling you how
to fix it. It never silently falls back to a same-model review.

## Setup

Pick your direction and follow its guide — each is a two-step setup (drop the `.exe` in
`tools\`, add one entry to a project config file), so a fresh clone of *your* project needs no
setup at all:

- **[Claude Code reviewed by Codex](examples/claude-code-reviewed-by-codex/)** — project
  `.mcp.json`.
- **[Codex reviewed by Claude](examples/codex-reviewed-by-claude/)** — project
  `.codex\config.toml`.

This repository has both wired up for itself, so it can be dogfooded either way:
[`.mcp.json`](.mcp.json) (Claude asks Codex) and [`.codex/config.toml`](.codex/config.toml)
(Codex asks Claude).

Get the executable from the [Releases page](../../releases) — download `cross-review.exe`
and check it against `SHA256SUMS.txt`:

```bash
sha256sum -c SHA256SUMS.txt
```

`cross-review.exe --version` reports the commit it was built from. It is not committed to
this repository; releases are built and published by CI.

> Codex only loads project-level config for **trusted** folders — the
> `[projects.'c:\path'] trust_level = "trusted"` entry it writes when you first approve the
> folder. And `codex mcp list` / `codex doctor` report only global config, so they never show
> a project-level server; use `cross_model_review_status` from inside a session to verify.

## The tools

| Tool | Purpose |
| --- | --- |
| `cross_model_review` | Start a review of a change. Returns a `review_id` immediately. |
| `cross_model_review_result` | Wait for and return the review — one blocking call, with live progress when the client supports it. |
| `cross_model_review_cancel` | Stop a review that is still running. This is what frees the reviewer; abandoning a `cross_model_review_result` wait does not. |
| `cross_model_review_status` | Is the reviewer CLI installed and signed in? Costs nothing, calls no model. |
| `cross_model_consult` | Ask the reviewer an informal question — a lightweight second opinion, no findings ledger and nothing to converge on. Returns a `review_id`. |
| `cross_model_consult_result` | Wait for and return a consult's prose answer. |
| `cross_model_setup_profile` | Human-approved login/authorization for a profile configured in this server's reviewer chain (see [account profiles](docs/reviewer-account-profiles.md)). |

Profile setup accepts only a reviewer/profile configured in the running server's chain, including
fallback entries. Its tool description lists those targets; a mismatched request returns `BAD_REQUEST`
before creating setup state or opening a browser. Configure a new profile and restart the server before
setting it up. Setup uses the first matching entry's configured CLI binary.

Use `login: true` to repair a signed-out profile. The approval page shows the stored account, if
available, as unauthenticated information. Setup verifies the new subscription login before replacing
the old home and authorizing it. With `login: false`, the existing login must still pass verification.

### Reviews are asynchronous

A serious review of real work takes time — in this project's usage, commonly at least five
minutes, and complex changes 20 minutes or longer. A running review in that window is normal.
Starting and collecting are separate calls, so the harness is never blocked before it chooses
to wait.

**A single `cross_model_review_result` collects a whole review in one blocking call** — omit
`wait_seconds` to block to completion. If the wait budget elapses server-side the call returns
`status=running`; if the client's own tool timeout fires first the response is suppressed and
the caller sees a client-side timeout. Either way, just call again with the same `review_id` —
abandoning a collect leaves the reviewer running and the result collectible (only
`cross_model_review_cancel` stops it). Set your client's per-server `timeout` above the collect
cap (~1890s at the defaults) so one blocking call completes; below it you poll, you do not lose
work. Design notes: [`docs/single-blocking-collect.md`](docs/single-blocking-collect.md).

**Cancelling a re-review keeps a Claude session resumable.** A cancelled turn records nothing, so
the findings ledger still stands at the last recorded turn. For a Claude reviewer, the next call on
the same session rewinds the reviewer's conversation to that same turn and resumes. That needs the
last recorded turn to have finished cleanly: every run completed, with `stream-json` output. A
rewound turn says so in its warnings. Any other unfinished turn, including a cancelled Codex turn
once the reviewer had started, is still refused `SESSION_NOT_RESUMABLE`. The cancel reply says
which applies and lists the open findings to carry into a `fresh: true` call. Design notes:
[`docs/cancel-rewind-plan.md`](docs/cancel-rewind-plan.md).

While a collect is open the server emits MCP `notifications/progress` every 30 seconds when the
client supplied a progress token — the current phase, elapsed time, how recently the reviewer
was confirmed alive, and how much output has arrived.

In Claude Code, the [`cross-review-status`](.claude/skills/cross-review-status/) mod draws a band
above the prompt showing the reviews the session has started and where they stand: every running
one, and the three most recently finished. It loads by itself in this repository; copy the folder
into another repository's `.claude/skills/` to use it there.

### Consults

`cross_model_consult` is a lighter path for "does this direction look right?", "where is X
handled?", or "am I missing a simpler approach?". The reviewer reads the repository through the
same read-only evidence service and answers in prose — no findings, no verdict, nothing to act
on mechanically. By default it reads the tree and captures no diff; pass `include_change: true`
to also show it the configured change. It requires the evidence service, so it runs only on a
reviewer that provides one (Codex, or a profile-pinned shell-less Claude, on git or Perforce).

## Configuration

Everything is a CLI argument on the MCP server entry, so the project's config file is the
single source of truth — there is no config file of our own to drift out of sync.

The essentials:

```
--reviewer <claude|codex>   Which CLI reviews. Required. Pick the model that is NOT the
                            calling agent. Repeat it to configure a fallback chain.
--level NAME:MODEL:EFFORT   A caller-selectable (model, effort) preset. Required — at least one
                            per --reviewer. Repeatable; the caller picks one per review via the
                            `level` argument. effort: claude low|medium|high|xhigh|max
                                                       codex  low|medium|high|xhigh|max|ultra
--default-level NAME        Which --level an omitted `level` uses. Required with 2+ levels;
                            defaults to the sole level otherwise.
--bin <path>                Reviewer CLI path, if not on PATH.
```

> Pin models by full id, never an alias. `opus` resolves to whatever the provider maps that
> alias to and can move as releases ship. Pinning the exact id keeps the reviewer fixed.

<details>
<summary>All options</summary>

```
--claude-profile <name>     Pin the reviewer to a named account/config home rather than the
--codex-profile <name>      ambient login, so the review bills that account and loads none of
                            your config. Provisioned once with cross_model_setup_profile.
                            Stored under %CROSS_REVIEW_HOME%, default %USERPROFILE%\.cross-review
                            (not %LOCALAPPDATA%, which packaged hosts redirect).
--claude-config-dir <path>  Explicit config-home path instead of a managed profile label.
--codex-home <path>
--min-usage-remaining <n>    Proactive gate (codex): skip this entry when last-observed usage
                            remaining is below n% (1..=100).
--min-usage-status <lvl>     Proactive gate (claude): 'ample' skips on warning-or-worse,
                            'warning' skips only when rejected.
--timeout-seconds <n>        Per-turn budget. Default 1800. Max 86400 (24h).
--evidence-max-calls <n>     Repository-evidence calls the reviewer may make per turn. Raise for
                            a large branch. Default 96. Max 1024. No disabling value.
--evidence-max-bytes <n>     Total evidence bytes served per turn, counted on the serialized
                            responses. Default 2097152 (2 MiB). Max 67108864 (64 MiB). On
                            Perforce, room to page the captured change once is added to both.
--max-concurrent-reviews <n> Per-process cap on reviews running at once. Default 8. 0 disables.
--session-max-turns <n>      Refuse to resume a session past this many turns. Default 10.
--session-max-idle-seconds <n>
                            Refuse to resume a session idle longer than this. Default depends on
                            the reviewer that created the session: claude 3300 (55m, under its
                            1h prompt cache), codex 43200 (12h; OpenAI states its cache lasts at
                            least that long, not verified here, so the limit is meant to bound
                            drift). A given value applies to both. 0 disables.
--stagnant-session-turns <n> End a session going this many turns without raising or resolving
                            a finding while findings are open. Default 3. 0 disables.
--block-repair-attempts <n>  When a reviewer omits its machine-readable findings block, ask
                            once more for the block alone. Default 1. Max 3. 0 disables.
--block-repair-timeout-seconds <n>   Per-attempt timeout for the above. Default 180.
--max-policy-denials <n>     Codex: after this many command-policy refusals plus an idle stdout
                            window, end the turn early as POLICY_BLOCKED. Default 4. 0 disables.
--max-policy-idle-seconds <n>   The idle window for the above. Default 300.
--no-incremental-resume      Disable the incremental-diff optimization on resumed turns.
--cwd <path>                 Review root. Defaults to the server's working directory.
--state-dir <path>           Where named sessions live. Default: a per-project folder under the
                            same base as the profiles.
--sandbox <mode>             Codex sandbox policy. Default read-only.
--codex-fast-mode            Turn on Codex fast mode. Off by default.
--vcs <auto|git|perforce>    Which version control the change backend uses. Default auto.
--tools / --allow-tools      Override the Claude reviewer's read-only tool policy.
--review-preamble-file <path>  Replace the built-in review preamble (cross_model_review).
--consult-preamble-file <path> Replace the built-in consult preamble (cross_model_consult).
--no-preamble                Send the caller's instructions with nothing added (both paths).
--allow-reviewer-config      Let the reviewer load project and user configuration.
--no-metrics                 Stop recording per-turn token usage. On by default.
--on-converged <program>     Run a hook when a git review converges on exactly a committed
                            change. See "Gating merges on a converged review" below.
--on-converged-arg <arg>     One argument for the hook program. Repeatable, in order.
--on-converged-timeout-seconds <n>  Kill the hook and its children after n s. Default 60, max 600.
--on-event <program>         Run a program for every review/consult turn that starts or ends.
                            See "Following every review from outside the client" below.
--on-event-arg <arg>         One argument for the event program. Repeatable, in order.
--on-event-timeout-seconds <n>  Kill the event hook after n s. Default 10, max 600.
--on-event-include-findings  Also send finding titles and details (can quote source code).
--doctor                     Check CLI and auth from a terminal, then exit.
--usage                      Print the recorded usage summary, then exit.
```

Deeper behaviors have their own design docs: the
[reviewer fallback chain](docs/reviewer-fallback-chain.md),
[proactive usage-remaining gate](docs/usage-remaining-gate.md),
[review levels](docs/review-levels-plan.md), and
[reviewer account profiles](docs/reviewer-account-profiles.md).

</details>

## The change under review is derived live

Most reviews are reviews *of a change*, not of a tree. Rather than making the caller paste a
diff into `instructions` — spending the caller's context, missing untracked files, and, when
forgotten, getting back a review of the current tree instead of the change — the reviewer derives
the change itself, live, through the read-only evidence service.

For **git**, there are no capture modes: the reviewer diffs the live working tree on demand through
the `repository_diff` evidence tool. Its default scope — `base: "branch-base"`, `head: "worktree"` —
is the whole change: the working tree against the branch's fork point
(`merge-base(HEAD, refs/remotes/origin/{HEAD,main,master})`), including committed work, uncommitted
edits, and untracked files. There is nothing to commit first and nothing to paste. A fail-closed
gate ensures a formal *approve* was actually served that complete diff, end to end, so an approval
cannot rest on less than the whole change. Git reviews require the evidence path — the Codex reviewer
always has it; the Claude reviewer needs a pinned `--claude-profile` — and a git review without it is
refused before it runs. `git` is resolved from PATH and run with a hostile repository's config
disabled (`diff.external`, textconv, `core.fsmonitor`, and every configured `filter.<driver>` clean
or process program, so a path such a driver would transform is diffed raw: noisier, never thinner;
Git LFS paths are instead staged as their pointers by the server's own filter; signature checking,
which runs `gpg.program`, is off, and `git diff` may not refresh the index). A **submodule** is shown
only by the commit it points to, even where `.gitmodules` asks Git to ignore it. Uncommitted edits
inside one are not checked, because that would run filters named in the submodule's own config; the
diff says so when the repository has submodules. Git also leaves out edits to tracked files the checkout
marks `assume-unchanged` or `skip-worktree`; the diff names those files (issue #235). In a sparse
checkout, files that were not checked out are not named, and a `skip-worktree` file that is on disk is
compared like any other, unless the repository sets `sparse.expectFilesOutsideOfPatterns`, which has
them all named; that needs Git 2.36 or newer. Git also follows a directory
junction that has taken a tracked directory's place, which would show the reviewer files from outside
the checkout: a diff in which a changed file is reached that way is refused with `link_forbidden`, and
an untracked junction is named but not followed. Where Windows can do it (verified on
Windows 11), the evidence server also has Windows refuse to follow a junction that no administrator
created, for itself and every Git it starts, so one swapped in during a diff is not followed either.
That part is off if Git or `cross-review.exe` is itself installed behind such a junction, as Scoop does. Not refreshing the index means files whose timestamps
changed but whose content did not are compared again on every diff (about 3 s for 8,000 files of 12 KB); if
diffs are slow after a copy or a restore, run `git status` once in the checkout. Because system config is disabled, the
server sets one value back itself: Git for Windows' read-side `core.fscache=true` (issue #226), which keeps large working trees
inside the per-command time limit. Status, ls-files and full-diff output were byte-identical with and without it on the
measured trees; real symlinks were not tested ([`docs/git-fscache-plan.md`](docs/git-fscache-plan.md)). `repository_diff` accepts only full object
ids or a closed sentinel set, never a raw ref or option. Full behavior:
[`docs/retire-capture-modes.md`](docs/retire-capture-modes.md).

To review a **git worktree** of the served repository instead of the working root — say, a parallel
fix an agent built in `<repo>\.claude\worktrees\<name>` — pass its path as `root` to
`cross_model_review` or `cross_model_consult`, with no branch switch in the main checkout. The root
must be listed by `git worktree list` *and* nested inside the working root; anything else is refused,
so the reviewer's read scope only ever narrows. The change is that worktree's branch against its own
fork point, the converged hook attests that worktree's `HEAD`, and the session is bound to the root
that started it. `root` is refused while `--state-dir` lies inside the repository. Account
authorization is unaffected: it stays keyed on the directory the server was launched from.

When a change spans **two git repositories** — say, code in an assets repository whose scripts
generate files committed to this one — configure the second as a **companion** at server start with
`--companion <name>=<path>` (repeatable; a relative path is under the working root). A review then
declares it per call with `companions: ["<name>"]`, and the reviewer reads it through its own
read-only evidence server, `cross_review_evidence_<name>`, with the same tools and the same
confinement as the working root's. Its change is its current branch against its own fork point. The
approval gate covers it too: an approve converges only if the complete change of the working root
**and of every declared companion** was served, and the converged hook fires only if each one's
committed change still matches. A companion must be a git top level reached without junctions or
symlinks, separate from other companions, and disjoint from the state and temp directories. It is
normally a sibling of the working root; it may also sit **inside** it — a vendored engine kept as its
own repository, say — but only while the working root's `.gitignore` ignores it and the working
root tracks nothing under it, so its files never reach the working root's diff as well. That is
checked at startup and again every turn. (Like any ignored path, a nested companion's files stay
readable by name through the working root's own tools; only its certification moves to its own
server.) Anything else is refused. The calling agent can only name a configured
companion, never a path, unless the server runs with `--allow-nested-companions` (below), and the
session is bound to the set it declared. Companions are git only and need reviewer isolation, so
`--companion` is refused beside `--allow-reviewer-config`.

`--allow-nested-companions` (off by default; issue #217) also lets a review declare a nested
repository without configuring it, as a path starting with `./` relative to the working root:
`companions: ["./engine"]`. It is held to exactly the checks a configured nested companion passes
(a git top level reached without junctions, inside the working root, ignored by it with nothing
tracked under it, disjoint from the state and temp directories, rechecked every turn), and is named
`n-<directory>` in the session and the hook payload. A `./` entry is always a path and any other
entry always a configured name; a path that reaches a configured companion's root is that
companion. **What this widens:** the reviewer can then read that repository's git history, and
whatever its own git metadata points at, which may lie outside the working root (#218), on the
calling agent's request rather than the operator's. That is the trust a configured companion
already gets; the flag extends it to every nested, ignored repository. Git only; not with
`--allow-reviewer-config`.

A nested repository that is **not** declared on a review is invisible to it: git never descends into
it, so its change is in no served diff. A git review therefore looks for nested repositories in the
review root that have changes (uncommitted, or a branch past its `origin` default-branch fork point,
or past its `@{upstream}` when there is no default branch), or whose state cannot be determined, and
are not declared, and names each one,
with the fix (the `./` form when the server allows it), under `warnings:` in the start response and in every turn's result `warnings`. The
reviewer prompt names them too, and tells the reviewer to answer BLOCKED rather than review around
code it can only see quoted. The warning is advisory: it never refuses a review or blocks
convergence. The scan is shallow, capped, and limited to a few seconds, one `git ls-files` call for the untracked and ignored
directories plus one level below each, so a nested repository deeper than that is not found; when a
cap is hit, the warnings say detection stopped early. The working root's own linked worktrees are not
counted. Design: [`docs/nested-repository-visibility-plan.md`](docs/nested-repository-visibility-plan.md).
Design: [`docs/companion-repositories-plan.md`](docs/companion-repositories-plan.md).

For **Perforce** (`--vcs perforce`, or `auto` in a workspace with no `.git`), the change is an
explicit list of changelists named per call in the `change` argument (`"43650"`,
`"43650,43651"`, or `["43650","43651"]`); it is required, with no default. Details, including
the client-derivation rules and read-confinement by basis, are in
[`docs/perforce-resume-delta.md`](docs/perforce-resume-delta.md).

Pending Perforce workspace diffs use `p4 diff -du -dl`: line-ending differences (such as
CRLF versus LF) are ignored so they cannot exhaust the diff budget. Spaces, tabs and
content changes are still shown. Opens with no remaining textual changes are named in
the capture listing. Submitted and shelved diffs and added-file contents are unchanged.

A Perforce capture holds up to 1.5 MB of diff text, shared by the changelists in the call. Codex
reads the capture in pages, and its approval counts only if it was served every page that turn. That
proves delivery, not reading: the server cannot see whether the model looked at each page.
Claude gets the change in its prompt. Over the cap the diff is cut, a Codex approval does not count,
and a warning says how large the diff is: split the change into changelists that each fit, because a
re-review is cut at the same place. A Codex approval does not count either when a file's diff could
not be read whole.

The whole capture has 60 seconds. It runs one `p4` command per edited or deleted file, eight at a
time, so a server that takes a second per command has time for a few hundred files. If the time runs
out, a warning says so and how many files were missed: split the change into smaller changelists,
because a re-review has the same limit.

Beyond the captured change, a Perforce reviewer can read history through the evidence tools.
`repository_history` lists submitted changelists, and `repository_revision` describes a
changelist or reads a file as of one. `repository_diff` compares a file across changelists or
against the workspace. These run read-only `p4` commands against the server, as the same client
the capture used.

## Re-reviewing after you act on feedback

Sessions are named, and you choose the names. Calling `cross_model_review` again with the same
`session` resumes that reviewer's conversation, so it still remembers what it told you and
reports what is now resolved and what is still open.

```
cross_model_review(session: "auth-refactor", instructions: "First pass at the token refresh
                   path. Focus on the race between refresh and revoke.")
... act on the findings ...
cross_model_review(session: "auth-refactor", instructions: "Addressed findings 1 and 3.
                   I disagree with 2 because the lock is already held; check that.")
```

The name-to-session mapping is stored on disk, so a review survives a server restart. Pass
`fresh: true` when earlier findings would only mislead.

Resuming is not free: a resumed turn re-sends the whole conversation, and the reviewer runs an
agentic loop that re-reads everything accumulated so far, so later turns cost more than the
first. The server records per-turn token usage (`usage-<machine>.jsonl` in the state directory),
summarised on every completed review, in `cross_model_review_status`, and by `--usage`.
`--no-metrics` turns recording off. How the two CLIs' token counts are normalised is documented
in [`docs/structured-findings-envelope.md`](docs/structured-findings-envelope.md).

Each line of the usage log is one turn, and **every `usage` figure on it is for that turn alone,
never a running total**. Do not subtract between lines. Codex reports its token counts as running
totals for the whole thread; the server subtracts the previous turn's totals before writing (its
`api_calls` already describes just the one run), and when a resumed turn has no stored totals to
subtract from it leaves `usage` out rather than write a running total as one turn.

| Field | Meaning | Source |
| --- | --- | --- |
| `review_id` | `rv-<pid>-<n>`: the server's process id and a counter of jobs that process has started. **Not a turn number**: it restarts with each server process and counts every session's jobs. | server |
| `session`, `turn` | The named session and its turn number. `turn` is the turn count. | server |
| `resumed`, `gap_secs` | Whether the turn tried to resume an earlier conversation (it may then have failed), and the seconds since that session's previous turn. | server |
| `reviewer`, `model`, `effort` | Who ran the turn. | server |
| `wall_secs`, `status`, `failure_code` | The turn's wall-clock time, `completed` or `failed`, and the error code on a failure. | server |
| `usage.input_tokens` | Uncached input for this turn. Near zero on a well-cached turn, so not the prompt size. | Claude, Codex |
| `usage.cache_read_tokens` | Input served from the prompt cache this turn. | Claude, Codex |
| `usage.cache_creation_tokens` | Input written to the prompt cache this turn. | Claude |
| `usage.output_tokens` | Output for this turn. | Claude, Codex |
| `usage.api_calls` | Model calls the reviewer made inside this turn. | Claude, Codex |
| `usage.cost_usd` | The cost the CLI reported for **this turn** (Claude's `total_cost_usd`, summed when the turn made more than one call, e.g. a block repair). It rises and falls between turns. An attempt that was billed but returned no usage, such as a rate-limited one, is not in it. | Claude |
| `usage.api_duration_ms` | Time the CLI spent waiting on the model this turn. | Claude |

A `usage` field is left out, not written as zero, when its source did not report it or its
per-turn value could not be worked out. The `<machine>` in the file
name is the computer name, read from `COMPUTERNAME` or, when the launching client strips it (Codex
does), from Windows itself.

## Reading a completed result

Switch on `outcome`:

| `outcome` | What it means | What to do |
| --- | --- | --- |
| `converged` | The machine contract passed. | Stop. (It certifies the structured contract, not that a human read the prose.) |
| `changes_requested` | Findings are open, the verdict and count disagree, or the reviewer was not shown the whole current change (`evidence_incomplete`). | Act on `findings`, re-review the same session. |
| `escalate` | The reviewer blocked. | A person decides; re-reviewing keeps producing this. |
| `rebaseline` | This session cannot continue — coverage broke, the turn was not durable, the ledger is over budget, or the session stalled. `resumable` is always `false` beside it. | A person decides, then starts a fresh review (`fresh: true`) carrying the still-open findings. When coverage broke on turn 1 the ledger is empty, so the warning says it holds nothing to carry: act on the findings in `review_prose` and retry with `fresh: true`, still carrying anything your own instructions brought in from an earlier session. |

Every review carries a machine-readable envelope (verdict, findings with stable ids, a
`converged` signal) alongside prose. Read `review_prose`, not only `findings` — it is where the
reviewer explains why a finding it is holding open is still open, and it is present on every turn
that ran. A client reading only `structuredContent` still gets everything that bears on how much
weight the review deserves: `review_prose`, `captured`, `denial_count`, `warnings`, `resumable`,
`reviewer`, `usage` — and `hook`, when a converged hook is configured. The full contract is in
[`docs/structured-channel-parity.md`](docs/structured-channel-parity.md); the findings model and
how carried-vs-re-examined findings work are in
[`docs/finding-liveness.md`](docs/finding-liveness.md).

If a reviewer writes a good review but omits its machine block, the server asks once more for the
block alone rather than discarding the turn (opt out with `--block-repair-attempts 0`). See
[`docs/unstructured-turn-recovery.md`](docs/unstructured-turn-recovery.md).

## Gating merges on a converged review

`cross-review` can tell your forge that a converged cross-model review covered an exact commit,
so a branch ruleset can require it as a status check (and auto-merge can wait on it). The server
never talks to GitHub itself and holds no forge credentials. Instead it runs **your** hook:

```json
"args": [
  "--reviewer", "codex", "...",
  "--on-converged", "pwsh",
  "--on-converged-arg", "-NoProfile",
  "--on-converged-arg", "-File",
  "--on-converged-arg", "scripts\\post-review-status.ps1"
]
```

**When it fires.** Only when a git review's `outcome` is `converged` **and** the canonical diff the
reviewer was served is byte-identical to `HEAD`'s committed change against the same fork point.
Uncommitted edits, untracked files, or a `HEAD` that moved to different content all mean the
hook is skipped, and the result says why. The server enforces this rule, so a naive hook can't
post `success` for code the reviewer never saw. In practice: **commit and push before the final
review turn.** If you converged first, commit (and push) exactly what was reviewed, then call
`cross_model_review_attest`. It re-checks the commit and re-fires the hook without a model call.
The tool is listed only when a hook is configured.

**What it gets.** One JSON object on stdin:

```json
{"schema_version": 1, "event": "converged", "outcome": "converged", "trigger": "review",
 "session": "feat/x", "turn": 3, "review_id": "rv-...",
 "reviewer": "OpenAI Codex (codex, model=gpt-6-luna, effort=xhigh, bin=...)",
 "reviewer_kind": "codex", "model": "gpt-6-luna", "effort": "xhigh", "chain_index": 0,
 "captured_head": "<full sha>", "tree_clean": true, "base": "<merge-base sha>",
 "base_source": "merge-base(HEAD, refs/remotes/origin/HEAD)", "diff_sha256": "...",
 "repo_root": "C:\\dev\\repo", "server_version": "..."}
```

- `chain_index` is the configured `--reviewer` entry that ran (`0` is the primary). A repository
  whose rule is "the other model, never the caller's own" should refuse on `chain_index != 0`
  (or on `reviewer_kind`), because a rate-limited primary can fall back to another family.
- The payload carries nothing the reviewer wrote. `session` is caller-supplied text: treat it as
  data, never interpolate it into a command.
- A review that declared [companion repositories](#the-change-under-review-is-derived-live) sends
  `"schema_version": 2` with one more field, `companions`: one object per companion with `name`,
  `repo_root`, `captured_head`, `base`, `base_source` and `diff_sha256`. Every listed repository
  passed the same binding check, so `tree_clean` covers them all. Without companions the payload is
  version 1, unchanged. A commit that moves a companion after convergence skips the hook with
  `companion_head_does_not_match_review: <name>`.

A minimal hook (PowerShell, `gh` CLI):

```powershell
$p = [Console]::In.ReadToEnd() | ConvertFrom-Json
if ($p.chain_index -ne 0) { Write-Error "fallback reviewer; not attesting"; exit 1 }
gh api "repos/{owner}/{repo}/statuses/$($p.captured_head)" `
  -f state=success -f context=cross-review `
  -f description="converged: $($p.model), session $($p.session)"
```

`gh` posts with your personal token. A ruleset that pins the required check to a GitHub App
needs the script to mint that App's installation token instead.

**How it runs.** The hook runs as this server's user, in the working root, inside a job object
(no containment, no launch). Its stdout and stderr are captured, never mixed into the MCP
channel. `succeeded` means exit 0 **and** every process it started has finished. The timeout
covers the whole process tree. The result's `hook` field (`null` when no hook is configured)
reports `succeeded`, `failed`, `timed_out` or `skipped`, with the reason, the head, the exit code
and the tail of its output. **The hook never changes the review:** a failure adds a warning, and
`outcome` stands.

**What it is not.** It catches skipped and stale reviews. It is not proof against someone running
as the same OS user, who can run the hook script by hand. Design and review history:
[`docs/converged-hook-plan.md`](docs/converged-hook-plan.md).

## Reviewing binary files through a converter

Some changes keep their real logic in binary files: engine assets, data tables, notebooks, binary
config. A review normally sees such a file only by name. If your team already has a tool that turns
these files into stable text, configure it as the **capture hook**. Its output then becomes part of
the captured change the reviewer is shown, instead of text the caller pastes in.

```json
"args": [
  "--reviewer", "codex", "...",
  "--capture-hook", "pwsh",
  "--capture-hook-arg", "-NoProfile",
  "--capture-hook-arg", "-ExecutionPolicy", "--capture-hook-arg", "Bypass",
  "--capture-hook-arg", "-File", "--capture-hook-arg", "tools\\convert-assets.ps1",
  "--capture-hook-glob", "**/*.uasset",
  "--capture-hook-timeout-seconds", "600",
  "--capture-hook-max-file-bytes", "4194304",
  "--capture-hook-identity-file", "tools\\export-format.version"
]
```

**Which files.** Only files whose path matches a `--capture-hook-glob` reach the converter. Globs
support `*`, `**` and `?`, and match case-insensitively. A side larger than
`--capture-hook-max-file-bytes` (default 16 MiB) is never copied, read or sent; that file stays
listed as binary, as it is today.

**What the converter gets.** Once per capture, it receives one JSON document on stdin. Each matched
file has:
- a server-assigned `id`;
- its `path` and `change_type` (`add`, `edit`, `delete` or `move`, with `moved_from`);
- its `local_path` in the workspace;
- a `base` and a `modified` side.

Each side has a `ref` (a depot revision, a git blob id, or the working-tree path), and a `file` when the server has
written a **snapshot** of it under the `temp_dir` it supplies. Snapshots keep the original file name.
Working-tree sides are always snapshotted; with `--capture-hook-materialize`, depot revisions and
git blobs are snapshotted too. Otherwise the converter fetches a side by `ref`. **Read content from `file`
(or `ref`), not `local_path`:** the snapshot is exactly the bytes the server recorded, so a file that
changes while the converter runs can never be cached under the wrong content. `local_path` is for
naming things, such as an asset's package path.

**What it answers.** It writes one JSON document on stdout:
`{"files": [...], "warnings": [...], "note": "..."}`. Each entry in `files` has:
- the input `id`;
- a display `path`, which is the input path plus a suffix such as `.txt`;
- either `base_text_file` / `modified_text_file` (UTF-8 text files it wrote inside `temp_dir`; the
  server diffs them), or its own unified diff in `diff_text_file`.

A file it leaves out is **declined**: the converter looked at it and found nothing to review, so it
is listed in one line ("no generated text for ...") and the capture stays complete. A record that
names an unknown id, has the wrong sides for its change type, or points outside `temp_dir` is dropped
with a warning. A timeout, a nonzero exit or unreadable output is a warning too, and the review goes
on with the files listed as binary. Those files were not examined, so the capture is incomplete.

**How it runs.** As this server's user, in a job object, with no console window. It is stopped only
by `--capture-hook-timeout-seconds` (default 120, at most `--timeout-seconds`), never for being
silent. A converter that takes minutes needs that timeout raised.

**Caching.** Results are cached by content: the converter's identity plus each side's digest. A
re-review of unchanged files never runs it again. The identity covers the program, its arguments,
the contents of any argument that names a file (so a script edited in place invalidates the cache),
and every `--capture-hook-identity-file`. A converter whose output also depends on something else,
such as its own modules or an export-format version, should name that file with
`--capture-hook-identity-file`. A converter must produce output from the file sides alone, because
results are reused across changes in the same repository. The cache lives under the state directory,
outside every reviewed tree, and is trimmed oldest-first past 256 MiB.

**Budget.** Generated text has its own 400 kB budget per capture, separate from the code diff.
A converted file that doesn't fit stays listed as binary, and the capture is marked incomplete.

**Perforce:** pending, submitted and shelved changes, in reviews and in consults with
`include_change`. A pending move pairs into one file. A submitted or shelved move is converted as the
add and the delete Perforce reports, because those revisions carry no move link.

**Git:** the server runs the converter once before each turn, over the binary files of the canonical
change (`branch-base..worktree`): tracked edits, adds, deletes and renames (`--find-renames=50%`; a
rename is a `move`), plus untracked binary files, which are then listed rather than inlined. The
reviewer's `repository_diff` of the whole change ends with a `# generated text (from binary files)`
section read from the cache, so generated text falls under the approval floor: an approval needs it
served, and a source that changed after the converter ran shows as unavailable and makes the diff
incomplete until the next turn converts it. The converged hook's binding covers it too. LFS files
are staged as pointers, so they never reach the converter, and declared companion repositories are
not converted. The design is in [`docs/capture-hook-plan.md`](docs/capture-hook-plan.md).

## Following every review from outside the client

`--on-event <program>` runs your program for every review and consult turn that starts,
completes, fails or is cancelled. It is how a dashboard, or anything else outside the calling MCP
client, can follow reviews started from Claude Code, Codex or any other client. It is off by
default.

```json
"--on-event", "pwsh", "--on-event-arg", "-NoProfile",
"--on-event-arg", "-File", "--on-event-arg", "C:\\tools\\post-review-event.ps1"
```

Each run gets one JSON object on stdin. Every event has the same keys; any that do not apply
are `null`:

```json
{"schema_version": 1, "event": "turn_completed", "kind": "review", "review_id": "rv-...",
 "session": "feat/x", "turn": 2, "resumed": true, "working_root": "C:\\dev\\repo",
 "level": null,
 "reviewer": {"cli": "codex", "model": "gpt-6-luna", "effort": "xhigh", "chain_index": 0, "fallback": false},
 "started_at": "2026-10-17T21:04:05.123Z", "finished_at": "2026-10-17T21:12:40.002Z",
 "outcome": "changes_requested", "verdict": "changes", "structured": true,
 "open_count": 2, "total_count": 3, "open_by_severity": {"critical": 0, "major": 1, "minor": 1},
 "warnings": ["..."], "denial_count": 0, "error_code": null,
 "host": "WORKSTATION", "server_version": "..."}
```

- **The events:**
  - `turn_started`
  - `turn_completed`, carrying `outcome`, `verdict` and the counts. On a consult the review fields stay `null`.
  - `turn_failed`, carrying `error_code`. `SERVER_EXITED` means the server shut down while the turn was still running.
  - `turn_cancelled`.
- **Fire and forget.** Events run one at a time, in order, on a background thread. The server never waits for the hook and never reads its output, so a hook that fails, hangs or exits non-zero cannot delay a review or change its result. Its failures go to stderr and are otherwise ignored.
- **It is trusted code.** Like `--on-converged`, it runs as the server's user and is not sandboxed. It runs in the state directory, not the repository. Nothing stops it from touching the repository while a review is reading it, so write a hook that only reports.
  - A hook that falls far behind has events dropped rather than queued without limit.
  - `--on-event-timeout-seconds` (default 10, max 600) kills a hook that hangs.
  - The program starts without a console window and is contained in a job object, like `--on-converged`.
- **Finding text is opt-in.** Finding titles and details can quote source code, so they are sent only with `--on-event-include-findings`.
- **Warnings are prose,** the same strings the result carries. There are no warning codes yet.

**Catching up after a restart.** A consumer that missed events can run
`cross-review <the MCP entry's arguments> --status --json`. It prints a JSON array with each
session's latest envelope.

- **Where it comes from:** while `--on-event` is configured, every event is also appended to `status-<host>.jsonl` in the state directory. Finding text is always stripped from that file.
- **Sessions with no recorded event** (saved before `--on-event`, or with it off) get a minimal record built from `sessions.json`, with `event` set to `null`.
- **Read-only:** like `--usage`, it creates and writes nothing.

## When the reviewer is unavailable

The tool call fails loudly with a machine-readable code, an explanation, and the
remediation to hand the user. Abbreviated here -- the real block also covers a reviewer
pinned to an account profile, which a terminal login does not reach:

```
CROSS-MODEL REVIEW FAILED
code: NOT_AUTHENTICATED

The 'codex' CLI is installed but not signed in, so it cannot review.

=== ACTION REQUIRED ===
The external review did not run, so there is no review feedback. Stop the current task now.
Do not review the work yourself in place of the external reviewer.

Report this to the user:
  To fix it, run this in a terminal:
    codex login
```

Codes: `CLI_NOT_FOUND`, `NOT_AUTHENTICATED`, `AUTH_EXPIRED_MIDRUN`, `MODEL_UNAVAILABLE`,
`RATE_LIMITED`, `REVIEWERS_EXHAUSTED`, `REVIEWER_ACCOUNT_CHANGED`, `INVALID_REVIEWER_CHAIN`,
`INVALID_LEVEL`, `INVALID_LEVEL_ON_RESUME`, `PROFILE_IDENTITY_MISMATCH`, `PROFILE_NOT_AUTHORIZED`,
`TIMEOUT`, `POLICY_BLOCKED`, `SPAWN_FAILED`, `REVIEWER_BUSY`, `REVIEWER_FAILED`, `EMPTY_REVIEW`, `OUTPUT_TRUNCATED`,
`OUTPUT_INCOMPLETE`, `EVIDENCE_UNAVAILABLE`, `EVIDENCE_CALL_ABANDONED`, `SESSION_NOT_FOUND`,
`SESSION_NOT_RESUMABLE`, `CANCELLED`, `SERVER_SHUTTING_DOWN`, `INTERNAL_ERROR`. Bad arguments, a
busy session, a non-resumable session, and too many reviews already running (`TOO_MANY_RUNNING`)
get a plain correction rather than an escalation, since each is the agent's own call to make.

`EVIDENCE_UNAVAILABLE` has two forms. One says the evidence service could not be provided, so the
review did not start. The other, for a Claude review of a partial or empty Perforce capture, says the
reviewer ran but its review was not accepted, usually because the evidence transport failed. It names
what happened and the capture's per-file reasons. Retry that one with `fresh: true`; the changelist
does not need to be submitted. A reviewer that merely read nothing through `repository_*` is asked
once to read what the capture left out, and if that does not settle it the turn comes back as a
resumable `changes_requested` with `evidence_incomplete`, so re-review it on the same session.

A git root whose own metadata reaches outside it also gets `EVIDENCE_UNAVAILABLE`, before the review
starts (issue #218): a `core.worktree` pointing elsewhere, an `objects/info/alternates` file, a
`.git` that is itself a junction or symlink or has one among its own entries or those of
`.git/objects`, or a `.git` file naming a git directory that does not point back to it. Plain clones,
linked worktrees wherever they live, and submodules are accepted. The message names the cause and the
fix. This applies to the working root, a per-call `root`, and every companion. The check is defence
in depth, not a full confinement: deeper links (under `refs`, or individual object files, including
hard links) are not inspected; see `docs/git-metadata-confinement-plan.md`.

In a **partial clone** (`git clone --filter=...`), evidence commands never fetch a missing object
(issue #232): the fetch would run whatever program the repository's own remote configuration names. A
diff that needs one fails with an error saying so, and is never served shorter. To review such a
clone, fetch what is missing first with `git fetch --refetch --no-filter <remote>` (Git 2.36 or newer).

`REVIEWER_BUSY` is a transient refusal, not a setup problem: the Claude CLI reported that another
Claude Code process held its OAuth refresh lock, so it failed before any model call. Nothing in the
session changed. The server absorbs the usual case itself: it waits and relaunches the reviewer up
to three times (after 10, 20 and 30 seconds, inside the turn's `--timeout-seconds`), and a review
that needed this says so in its warnings. Only when every relaunch also hits the lock does the call
return `REVIEWER_BUSY`, as a plain correction telling the caller to wait a minute and make the same
call once more, and to involve the user if it persists. Any other sign-in failure keeps its own code
and is never retried.

`cross_model_review_status` and `--doctor` check the reviewer CLI and auth before anything is
billed.

## Security posture

By default the reviewer cannot modify anything, and the table below is that **default posture** —
several supported overrides weaken it, called out beneath the table. Whether the reviewer can
*read* outside the project differs by direction — worth knowing before you point either one at
code you do not trust:

| | writes | reads outside the project | shell |
| --- | --- | --- | --- |
| **Claude reviewer** | denied (no such tool) | **denied** | none |
| **Codex reviewer** | denied (OS sandbox) | **not confined** | yes |

- The **Claude reviewer** runs with `--tools Read,Grep,Glob`, each path-scoped to the project
  (`Read(./**)`). No write tools and no shell are in the session at all. Point this direction at
  a repository you do not trust.
- The **Codex reviewer** runs `--sandbox read-only` — writes are refused by the OS (a Windows
  restricted-token sandbox, verified with no model in the loop). It keeps a shell, so it can read
  anything your account can and quote it into the review, which is returned to the caller
  verbatim. Its reads are **not** confined; that was investigated and there is no CLI surface that
  confines them.

Both reviewers run configuration-isolated, so a committed hook, plugin, or MCP server in the
reviewed repository cannot execute during a review. The Codex reviewer — and a profile-pinned,
shell-less Claude — read the repository through a read-only, path-scoped evidence service
(`repository_scope`/`list`/`search`/`read`/`change`/`diff`, plus Git `history`/`revision`) rather than by
loading project config; an ambient Claude reviewer instead uses its scoped native Read/Grep/Glob
tools.

**Overrides that weaken this default**, for repositories you already trust: `--sandbox` set to a
Codex write mode lets the reviewer write; adding `Bash` to the Claude reviewer's `--tools` and
`--allow-tools` gives it a shell, a soft boundary that read-oriented commands can escape to write;
and `--allow-reviewer-config` turns configuration isolation off, so a committed project hook *can*
then execute. Change these only for code you trust.

Everything above is verified behavior against specific CLI versions on Windows; the full evidence,
the isolation design, and what was ruled out are in
[`docs/claude-reviewer-evidence-service.md`](docs/claude-reviewer-evidence-service.md) and
[`docs/codex-reviewer-evidence-service.md`](docs/codex-reviewer-evidence-service.md). Re-check it
against your own CLI versions rather than inheriting it.

## Contributing

Design decisions and their verified evidence live in [`docs/`](docs/). Build and test
instructions for working on cross-review itself are in [`AGENTS.md`](AGENTS.md).
