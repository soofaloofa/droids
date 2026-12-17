# droids: from good foundation to dependable long-horizon assistant

Status: draft for review. Not yet implemented. Written 2026-12-17 from a design
interview; the decisions below are settled unless marked open.

## 1. Problem

`droids` already runs Claude Code personas unattended: a daemon schedules
headless `claude -p` runs, state lives in SQLite, and a CLI and web UI drive it.
It works well for tasks measured in hours. The intended use is longer:

- **Recurring chores**, such as daily CI triage or dependency bumps.
- **Proactive monitoring**, such as a droid that watches a codebase and
  continuously improves code quality or performance metrics.
- **Big goals worked unattended over weeks or a month or more** of sessions.

For those uses the foundation has gaps. The agent's memory of the goal lives only
in a resumed Claude conversation. Completion is whatever the droid declares. A run
that exits cleanly without progress is indistinguishable from a good one.
Scheduling is a fixed interval or "N after completion", and a laptop that sleeps
is not modeled. All of a droid's work shares one working tree. Operator
corrections last only if the droid chooses to remember them. The operator's only
signal is a banner.

## 2. Goals and non-goals

**Goal:** a small core that is correct and measurable, so a droid can be handed a
long-horizon goal or a recurring chore and be trusted to make real progress, stop
when it should, and ask for help only when it needs a decision.

**Principles**

1. **The runtime verifies; the droid doesn't grade itself.** Progress and
   completion are judged by things the runtime can observe.
2. **The conversation is a cache, not the memory.** Durable state lives in
   structured, inspectable, operator-editable records.
3. **Prefer fewer features that work.** Every feature below is justified by a
   concrete failure at month scale.
4. **Deterministic behavior is tested deterministically.** Time and runs are
   scriptable.
5. **Interrupt only for decisions.**

**Non-goals (v1)**

- A droid-specific permission model. Droids use Claude Code's own permissions
  and may merge (see decision 9).
- Non-git workspaces.
- A model-quality eval harness.
- Chat or email integrations beyond `notify_command`.
- The macOS desktop shell.
- Multi-user, remote, or cloud-hosted operation.
- Enforcement checks attached to rules.
- Per-droid credentials.

## 3. Current system (what we build on)

Facts read from the code, for reference:

- `~/.droids/droids.db` (SQLite, WAL) holds `tasks`, `runs`, `notes`, `messages`.
  Droid files live in `~/.droids/droids/<name>/` (`persona.md`, `standing.md`,
  `memory.md`, `droid.toml`, `workspace/`, `runs/*.jsonl`).
- A goal is a task of kind `goal`. When a run ends without `done`, `block`,
  `snooze` or `fail`, the task goes back to `pending` with `not_before = now +
  goal_interval` (default 5m) and resumes the same Claude session
  (`runner.rs`). If a resume yields no session id, the session is cleared and the
  next run starts fresh.
- Goals stop on `droid done`, `block`, `fail`, the iteration cap (default 50), the
  task budget (default $25), `max_errors`, or cancel.
- `claim_next` atomically moves the next due task to `running`. A droid runs one
  task at a time, in one shared `workspace/`. The daemon runs up to
  `max_concurrent` droids.
- Recovery on daemon start resets `running` tasks to `pending` and kills orphaned
  `claude` processes.
- Operator input: `droid msg` (per task, injected on the next run), `standing.md`,
  and the droid-maintained `memory.md`.

## 4. Decisions

### D1. Primary use: long-horizon goals, recurring chores, monitoring
Not "one task, one PR". The core measure is the **intervention rate**: how often
a goal reaches `blocked`, `failed`, or is reopened after `done`, per unit of work.
Everything below is judged against running unattended for weeks.

### D2. Durable goal state lives outside the conversation (hybrid)
Each goal has structured, versioned state that every run loads and every run must
update:

- objective and success criteria (operator-owned; the droid can't edit these),
- milestones or plan,
- decision log and a record of what was tried and failed,
- current metric values and check results,
- next step, and an explicit `waiting-on` state.

The Claude session is a **cache**: resume within a window (a bounded number of
runs or a context threshold), then reset to a fresh session built from the
structured state. Any run can be killed or reset without losing the plot. The
operator can read and correct the state; the UI shows it.

### D3. The runtime verifies completion with a shell `check`
A goal may declare a `check` command, run by the runtime in the goal's worktree
between runs and whenever the droid tries `droid done`. It exits 0 or non-zero and
may print a number.

- **Finite goals:** `droid done` is **rejected** while the check fails; the droid
  is told why and continues. With no check, `done` is accepted but marked
  **unverified** in the UI and notifications.
- **Metric goals:** each value is recorded as a time series. The goal stops when
  the target is met, and pauses on a stall (see D7).
- **Perpetual goals:** no `done`. Cost is bounded by a **per-period budget** (per
  day or week), not a total.

The check is a shell command written by the operator, or proposed by the droid and
approved by the operator at goal creation.

### D4. Scheduling: three triggers; laptop semantics
1. **Adaptive interval (goals).** The droid can still `snooze`. Otherwise pacing
   grows after runs where the check shows no progress, up to a cap, and resets
   when progress resumes. This replaces hand-tuning `goal_interval`.
2. **Calendar schedule (chores).** Cron-style, local timezone, for example
   `weekdays 09:00`. Fires on schedule, not after completion. Replaces
   `--at` plus `--every`.
3. **Heartbeat (monitoring).** Unchanged, with active hours.

Policies: the daemon runs on a laptop that sleeps. **Missed runs execute once on
wake and are marked late; the backlog is never replayed.** If a run is still going
when the next is due, the next is **skipped**, never stacked. Active hours apply
to all three.

### D5. Isolation: a worktree per task, clean-start recovery
A droid is a persona and a policy; the **working copy belongs to the task**. The
runtime creates a git worktree on branch `droid/<name>/<task-id>`, runs there, and
removes it on completion or cancel. Tasks of one droid may run concurrently within
`max_concurrent`. Before every run the runtime inspects the tree, recovers or
stashes leftovers from a killed run, and records what it found in the run summary,
so a droid never starts on a surprise dirty tree. Chores that need a clean tree use
a read-only fresh checkout. **Git repositories only.**

### D6. Rules: operator corrections as a first-class layer
A **rule** is operator-authored text stored in the DB, always injected into the
system prompt, with a scope: all droids, one droid, or one goal. The droid can read
rules but can't edit or delete them.

- `droid rule add "..." [--droid X | --goal N]`
- `droid msg N "..." --remember` promotes an in-flight correction to a rule.
- Rules are distinct from droid-written `memory.md`, which keeps a size budget and
  periodic consolidation so it doesn't silently truncate.
- Each rule has a created date and source and can be retired. Count is capped. The
  UI lists active rules per goal.
- Enforcement checks on rules are **deferred**.

### D7. Progress: a checkpoint per run and an escalation ladder
Every run must end with a checkpoint (an update to the goal state from D2). A run
that ends without one is a **no-progress** run even if Claude exited cleanly.

Progress signals the runtime observes itself: the check value changed or improved,
new commits on the goal branch, the diff from the branch point grew, or the
checkpoint's next step differs from the last one. An explicit `waiting-on` state
(for example CI) doesn't count against the ladder.

After **3** consecutive no-progress runs (configurable):
1. Inject a nudge naming the repeated pattern.
2. Reset to a fresh session built from structured state.
3. Pause the goal and block it with a diagnosis: the last attempts, the repeated
   step, and cost since last progress.

Cost since last progress is displayed and capped separately from the total budget.

### D8. Operator attention: three tiers
1. **Interrupts**, only for decisions: `block`, a goal paused by the ladder, a
   budget cap, or a failed check on a droid you asked to hear about. Each is
   self-contained (goal, what was tried, why it stopped) and carries **suggested
   replies**: `droid block --options "A|B|C"`, answerable in one click or command.
2. **Digest**, passive and scheduled (daily or weekly per droid): progress per
   goal, check and metric trends, spend, queue, and what changed since the last
   digest. Built from structured state, with at most one cheap summarization call.
3. **Pull**: the UI and `droid status` for detail on demand.

### D9. Permissions: no droid-specific model
Droids use Claude Code's own permissions and may merge. The runtime adds no policy
layer and passes the user's settings through, including the existing
`permission_mode` field (default `auto`). A permission denial during a run is
surfaced as a block naming the denied action, not as a silent failure.

### D10. Verification strategy: clock injection and scripted scenarios
- **Inject a clock** into the daemon, runner and DB helpers so tests can advance
  days in milliseconds. This is a prerequisite for the scheduling and ladder work.
- **Scenario tests:** the fake `claude` takes a script saying what each run does
  (commit or not, call `done`, crash, hang, write a checkpoint). Tests assert task
  and goal state across many simulated runs. Required scenarios: no-progress
  ladder, rejected `done`, sleep and wake, overlap skipped, killed run with a dirty
  worktree, failed resume.
- **Property tests (proptest):** schedule calculator (next run is after now and
  inside active hours) and state-machine invariants (a task is never `running`
  without a live run row).
- **Health metrics** in the DB and the digest: intervention rate, no-progress runs
  per goal, cost per unit of progress, share of `done` claims the check confirmed.
- No model-quality eval harness in v1.

## 5. Build order

Each step is shippable and tested on its own.

| # | Step | Depends on | Delivers |
|---|---|---|---|
| 0 | Clock injection and scenario harness | none | Testability for everything after |
| 1 | Goal state and checkpoint (D2) | 0 | Sessions become a cache; inspectable state |
| 2 | `check` and verified `done` (D3), then the ladder (D7) | 1 | Objective completion and stall handling |
| 3 | Worktree per task and clean-start recovery (D5) | 0 | Isolation; concurrency within a droid |
| 4 | Scheduling (D4): calendar, adaptive pacing, wake and overlap rules, per-period budgets | 0, 3 | Month-scale pacing on a sleeping laptop |
| 5 | Rules layer (D6) | none (small; can move earlier) | Durable corrections |
| 6 | Attention model (D8): structured blocks, digest, health metrics; UI for goal state, rules, metrics | 1-5 | Manager-of-exceptions operation |

The web UI follows each backend step and doesn't lead it.

## 6. Open questions

- **Goal-state schema.** Exact fields and size bounds, the migration for existing
  goals, and how a checkpoint is validated (what counts as a well-formed one).
- **Check security and scope.** The check runs shell commands with the droid's
  environment and credentials. Timeouts, output limits, and whether a droid may
  propose a check that the operator approves.
- **Adaptive pacing parameters.** Backoff curve, floor and cap, and how
  "progress" resets it.
- **Per-period budgets.** Window definition (rolling or calendar), and what
  happens at the boundary when a run is in flight.
- **Droid-created work.** How `droid give <self>` spawns interact with goal state,
  budgets and worktrees, and how to stop runaway self-queuing.
- **Monitoring noise.** How a heartbeat or chore avoids re-reporting the same
  finding every cycle (dedupe against prior findings).
- **Session reset thresholds (D2).** The run count or context size at which a
  resumed session is dropped, and whether a reset is visible to the droid.
- **Permission assumption (D9).** Confirm that headless runs with the user's
  settings do not stall on prompts for the actions droids need.
- **Worktree lifecycle.** Disk limits, cleanup of abandoned worktrees and
  branches, and behavior when the repo has submodules or large files.
- **Clock injection scope.** How many call sites use the wall clock directly, and
  the cost of the refactor in step 0.

## 7. Risks

- **Poor or inconsistent droid-written state** (D2, D7). Mitigation: the runtime
  requires a checkpoint, validates its shape, and shows it to the operator.
- **A bad `check` traps a goal** (D3). Mitigation: stall detection, the iteration
  and budget caps, and the ladder.
- **False no-progress signals** while waiting on external systems (D7). Mitigation:
  the explicit `waiting-on` state and `snooze`.
- **Rule sprawl and contradiction** (D6). Mitigation: a cap, visibility, and
  retirement.
- **Worktree and branch accumulation** (D5). Mitigation: cleanup on completion,
  cancel and prune.
- **An unreadable digest** (D8). It must report change since the last digest, not
  restate logs.
