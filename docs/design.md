# droids: durable long-running work

Status: sections 3.1-3.5 implemented (2026-12-18); see section 9 for how the open
questions were settled in code. Written 2026-12-18 from a design interview; everything
under "Deferred" is not done. This replaces an earlier draft, which was discarded.

## 1. Problem

`droids` runs Claude Code personas unattended. It works well for work measured in
hours. The intended use is longer: dozens of runs a day, over days or weeks.

The failures that matter, in the author's order:

1. **Drift.** Over many runs a droid (a) repeats or undoes earlier work and retries
   approaches that already failed, and (b) stops following corrections the operator
   gave through `droid msg`.
2. **Scheduling.** Deferred (section 7).
3. **False done.** A droid declares work finished when it isn't. Deferred (section 7).

Root cause of drift: a goal's only memory is a resumed Claude conversation plus
free-form `droid note`s. A long conversation is a lossy store, and compaction drops
operator corrections.

## 2. Principles

- **Fewer features that work.** Each feature must answer a concrete, observed failure.
- **Minimal harness.** In the spirit of Freehand ("a shell, its own memory, a
  meter"): the droid owns its working state as plain files it edits itself. The
  runtime imposes no schema, validators or required commands.
- **The conversation is a cache, not the memory.** State lives in files the
  operator can read and edit.
- **The operator's words are never the droid's to edit.**

## 3. Decided design

### 3.1 Two files per task

Both are injected in full, at the top of every run, and are visible and editable
in the UI and `$EDITOR`.

| File | Owner | Contents |
|---|---|---|
| `instructions.md` | Operator. Read-only to the droid. | The original objective at the top. Every `droid msg` is appended, timestamped. Never summarized or dropped. |
| `ledger.md` | Droid. Free-form markdown. | The roadmap (checklist), what was tried and failed, decisions, next step. |

The runtime seeds `ledger.md` with a short suggested skeleton and enforces nothing
about its shape. Enforcement of "read-only to the droid" is by file permissions or a
tool-level deny, to be settled in implementation.

The ledger belongs to the **task**, not the droid. Per-droid `memory.md` stays as it
is: durable facts across all of a droid's work.

### 3.2 Fresh session every run

Resumed conversations are removed. Each run gets the system prompt,
`instructions.md`, `ledger.md`, the droid's persona, standing orders and memory, and
the task text. Consequences:

- A run can crash, time out or be killed with no loss. The next run recovers from the
  ledger. A mid-run crash is acceptable.
- Session-resume recovery (clearing the session id on a failed resume) is deleted.
- The prompt's one firm rule: update the ledger before stopping. A run that ends
  without touching it is a likely wasted run.
- Trade-off accepted: lost in-conversation detail and prompt-cache reuse.

### 3.3 One task type; the roadmap lives in the ledger

`--goal` as a separate execution mode goes away. A task runs until done and may take
one run or many. On its first run the droid writes a checklist into `ledger.md`; each
later run is fresh, picks the next unchecked item, does it, ticks it off and records
what it learned. The task is done when every item is checked. A small task gets a
one-item list.

### 3.4 Task vs goal: who plans

The user-facing distinction is who plans, not how long the work takes.

| | Given to | Planning | Execution |
|---|---|---|---|
| **Task** (`droid give scout "..."`) | One named droid | That droid writes its own roadmap | That droid, as many runs as needed |
| **Goal** (`droid goal "..."`) | The coordinator (no droid named) | The coordinator writes the roadmap and assigns each item to a droid | The assigned droids, one item at a time |

Rule of thumb: if you know which droid should do it and it is one droid's job, give
it a task. If it spans droids or needs breaking down first, give it a goal.

Both share the same machinery (instructions, ledger, fresh runs). A goal is a task
with a coordinator in front.

**Escalation.** A droid on a task can run `droid escalate "needs X and Y"`. The task
and its ledger are handed to the coordinator, which re-plans it as a goal. This
means the operator does not have to classify perfectly up front.

### 3.5 The coordinator

A built-in droid, always present, seeded on first run, not removable. Its persona and
config are editable like any droid.

- **Dispatcher only.** It reads the ledger and `instructions.md` and edits the ledger.
  It does not do the work and gets no user tools or skills beyond ledger access,
  `droid give` and read access. Rationale borrowed from KiroCrew: a simple
  dispatcher is cheap and predictable; abilities belong to workers.
- **Existing droids only.** It assigns items to droids that exist. When none fits it
  blocks and asks the operator. It does not create droids.
- **Strictly serial.** One item at a time per goal. This avoids concurrent writers to
  one workspace and one ledger.
- **Runs on exceptions, not on every item.** It plans at goal creation. After that it
  wakes when a worker reports an item blocked or failed, a worker edits the roadmap
  structure, or the checklist is complete. Routine progress wakes nobody. This keeps
  its cost at roughly one run per goal plus one per problem.
- **No authority the operator lacks.** It cannot edit `instructions.md`.

### 3.6 Scheduling relationship

Scheduling is separate from the above. A schedule is a template that
spawns a new task on a calendar, each with its own `instructions.md` and
ledger and its own review. Example: "9am: find one performance
improvement and open one PR" is a task for one droid. Detailed design is
deferred (section 7).

## 4. Prior art notes

- **Freehand** (Microsoft): minimal harness, the model edits its own memory through a
  shell, no runtime-imposed workflow or reminders. Informs the free-form ledger.
- **KiroCrew**: a conductor dispatches work items to worker sessions and records them
  in a work ledger with acceptance conditions. Workers *claim* done; only the
  conductor records a verdict. Only some report types wake the conductor. We adopt the
  dispatcher-only conductor, the claim/verdict split (for later) and selective
  wake-ups. We do not adopt its append-only event fold, per-item bound sessions or
  acceptance evaluators.

## 5. Changes to the current system

Facts read from the code: a goal is a task of kind `goal`; when a run ends without
`done`, `block`, `snooze` or `fail` it returns to `pending` after `goal_interval`
(default 5m) and resumes the same Claude session; goals stop on `done`, iteration or
budget caps, or `max_errors`. Recurring tasks reschedule after completion. A droid
runs one task at a time in one shared `workspace/`.

| Area | Change |
|---|---|
| `runner.rs` | Fresh session each run; remove resume and its recovery path. |
| `prompts.rs` | Inject `instructions.md` and `ledger.md`; add the update-ledger rule; first-run planning prompt; coordinator prompt. |
| `db.rs` / paths | Per-task directory holding both files. Migration for existing goals (open question). |
| `cli.rs` | `droid msg` appends to `instructions.md`. `droid goal` targets the coordinator. Add `droid escalate`. |
| Daemon | Seed the coordinator droid. Wake the coordinator on exceptions. |
| UI | Show and edit `instructions.md` and the ledger roadmap per task. |

## 6. Build order

Each step is shippable and tested on its own.

1. Per-task `instructions.md` and `ledger.md`, injected into every run; `droid msg`
   appends to the former. Fresh session each run. (Fixes drift for single-droid tasks.)
2. Merge task and goal execution into one type with the checklist convention; remove
   resume.
3. Built-in coordinator, `droid goal`, serial assignment, exception wake-ups.
4. `droid escalate`.
5. UI for both files and the roadmap.

Testing: extend the fake `claude` in `tests/fakebin` to script what each run does
(edit the ledger, tick an item, crash, hang). Assert state across many simulated runs.

## 7. Deferred (explicitly out of this iteration)

- **False done.** Droid-declared completion is still trusted. Candidates, for the next
  design pass: required evidence, an optional shell `check`, and an independent
  verifier run against `instructions.md`. The checklist is the natural attachment
  point.
- **Scheduling.** Known gaps to review: the daily recurrence reschedules after
  completion so it drifts; no cron-style expressions; missed-run behavior after laptop
  sleep is unverified; fixed `goal_interval` pacing; droids can only schedule through
  `snooze` or `give --after`. Direction already chosen: a schedule spawns a fresh task
  or goal.
- Usability and UI beyond what section 5 lists.

## 8. Open questions

- **Migration.** How existing `kind=goal` tasks and their resumed sessions become
  tasks with a seeded ledger.
- **Read-only enforcement.** Filesystem permission, a Claude Code deny rule, or a
  prompt convention, and how reliable each is.
- **Ledger size.** The ledger grows over weeks. Who prunes it (the droid, by prompt),
  and the point at which injecting it in full stops being viable.
- **Cost.** Fresh runs re-read the ledger every time; estimate per-run overhead.
- **Checkpoint-less runs.** What the runtime does when a run ends without touching the
  ledger (flag only, nudge, count toward a cap).
- **Coordinator failure modes.** What happens if the coordinator assigns to a paused or
  missing droid, or a worker keeps reporting blocked on the same item.
- **Review-before-complete.** Whether results wait for operator review. Tied to false
  done.

## 9. As implemented

- **Files** live in `~/.droids/tasks/<id>/` (`src/ledger.rs`), created when a task is
  given, or on the first run of a task from before this change.
- **Read-only enforcement:** `instructions.md` is mode 0444, and every run gets
  `--disallowedTools Edit(//…/instructions.md)` plus `--allowedTools Edit(//…/ledger.md)`
  and `--add-dir` for the task directory. Operator writes go through
  `ledger::write_instructions` (atomic, keeps 0444); `droid edit <id> instructions` edits a
  copy and writes it back.
- **Roadmap:** the ledger's `- [ ]` / `- [x]` lines outside comments and code fences. A
  goal item starts with `@droid`. A task with no checklist is done when its run ends; with
  one, when every item is ticked (or `droid done`).
- **Goals** are one task row (`kind='goal'`) whose `droid` column moves: to `coordinator`
  to plan, then to the droid of the first unticked item. Routing is in
  `runner::route_goal`. The coordinator is blocked (operator notified) if it ends without
  a roadmap or with a next item that names no droid, an unknown droid, or itself.
- **Wake-ups:** a worker's `droid block/fail/done` on a goal sets `tasks.handoff`; the goal
  goes to the coordinator when that run ends (or on daemon recovery). A worker that ticks
  its item passes the goal on with no coordinator run; editing the item list, or ticking
  the last item, wakes the coordinator.
- **Escalate:** `droid escalate` (also the UI's "Make it a goal") turns a task into a goal
  with its ledger, effective when the current run ends.
- **The coordinator** is seeded by `ensure_home` (`config::seed_coordinator`) with
  `permission_mode = "dontAsk"` and `allowed_tools = ["Read", "Glob", "Grep"]`; it can't be
  removed, recreated or given plain tasks.
- **Checkpoint-less runs:** flag only. A run that leaves an unfinished task's ledger
  unchanged gets a runtime note.
- **Migration:** `PRAGMA user_version` 1 turns every old `goal` into a `task` (old goals
  were one droid iterating); their next run starts fresh and their files are seeded from
  the title, body and earlier operator notes. Old session ids are kept only for
  `claude --resume` inspection.
- **Recurring tasks** start each occurrence with a fresh ledger (the last one is kept as
  `ledger.prev.md`).
- **Caps:** every task now gets the droid's `max_iterations` by default, and a goal gets
  the coordinator's `task_budget_usd` up front, since its runs span droids.
