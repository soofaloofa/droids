# droids

Long-running Claude Code droid personas you hand tasks and goals to. A small local
scheduler (like the kirocrew gateway, without the UI) wakes each droid up, runs a
headless `claude -p` session for it, and keeps going over hours or days until the
work is done. Each droid has a persona (who it is and what it's for) and standing
orders: permanent rules it follows on every run, however many sessions the work spans.

A droid's only integration is the `droid` CLI, which it calls through its
normal Bash tool to report progress, finish, ask for help, snooze, or
queue work. Everything else is stock Claude Code: your settings, skills,
CLAUDE.md and plugins.

## Install

```sh
cargo install --path .          # puts `droid` on your PATH (Rust 1.88+, SQLite is bundled)
droid doctor                    # checks claude, login, database, daemon
droid daemon install            # launchd agent: starts at login, restarts on crash
                                # (or `droid daemon start` for a plain background process)
```

## Quick start

```sh
droid new scout --workspace ~/Projects/infra \
    --persona "You are Scout, an SRE who keeps our services healthy." \
    --standing "Never push to main; open a PR and link it in your result."

droid give scout "Find why the nightly build failed and open a fix PR"   # a task for one droid
droid goal "Get the flaky-test count in repo X to zero" -b @plan.md       # the coordinator plans it across the crew
droid give scout "Summarize new Datadog monitors" --at 09:00 --every 1d   # recurring
droid ask  scout "Which k8s version is staging on?"                      # prints the answer
droid chat scout                  # interactive Claude session as Scout; it can queue work

droid status                      # daemon, droids, what needs you, recent results
droid ps                          # active tasks   (droid ps -a: all)
droid logs 7 -f                   # live transcript of task 7  (droid logs scout -f: everything Scout does)
droid show 7                      # notes, runs, cost, result, session id
droid msg 7 "use the staging cluster"   # answer a block, steer it, or reopen it; kept in its instructions for good
droid edit 7 ledger               # read or fix the droid's working memory for task 7 (or: instructions)
droid cancel 7
```

## Concepts

| | |
|---|---|
| **droid** | `~/.droids/droids/<name>/`: `persona.md` (who it is), `standing.md` (standing orders), `memory.md` (durable notes the droid maintains), `droid.toml` (model, permissions, budgets), `workspace/`, `runs/` (transcripts). Persona, standing orders and memory go into the system prompt on every run. |
| **task** | Work for one named droid, which plans and does it, over as many runs as it takes. Done when every item on its roadmap is ticked or it calls `droid done`; a task with no roadmap is done when its run ends. Between runs it waits `goal_interval`. Pauses at the iteration or budget cap (`droid msg` extends both). A droid can `droid escalate` a task that turns out to need the crew. |
| **goal** | Work for the crew. The built-in **coordinator** writes the roadmap, assigning each item to a droid (`- [ ] @scout ...`). Items run strictly one at a time, each by its droid. The coordinator only runs again when a worker blocks, fails or reports done, the plan changes, or the roadmap is complete; then it checks the result and closes the goal. |
| **task files** | `~/.droids/tasks/<id>/instructions.md` holds the objective and every `droid msg`, never summarized; droids can't edit it. `ledger.md` is the droid's working memory: roadmap checklist, what was tried, next step. Every run is a fresh Claude session handed both files in full, so long work doesn't drift as a conversation grows. |
| **recurring** | `--every 1d`: after each completion it's rescheduled with a fresh conversation. Combine with `--at 09:00` for "daily at 9". |
| **standing orders** | Permanent instructions in `standing.md`, distinct from the persona: the persona is the droid's personality and objective, standing orders are rules it must always follow ("never push to main", "run the tests before calling anything done"). They go into the system prompt of every run, task, goal item and chat, so they hold across every fresh session. They are rules, not work: they never start a run. For scheduled work use `droid give ... --every 1d`. |
| **run** | One `claude -p` invocation, always a fresh session. Each droid runs one at a time, since its workspace is shared state. Up to `max_concurrent` droids run in parallel. |

Inside a run the droid has `DROID_NAME` and `DROID_TASK_ID` set and uses `droid note`,
`droid done`, `droid block`, `droid snooze 2h`, `droid fail`, `droid escalate`, `droid give <droid> ...`
(delegate or queue follow-ups; the parent is recorded), `droid goal ...`, `droid tasks` and `droid task show`.

## Managing droids

```sh
droid ls                         # state and queue
droid edit scout [persona|config|standing|memory]   # opens $EDITOR, validates config
droid standing scout "Run the test suite before calling any task done"
droid pause scout / droid resume scout
droid rm scout                   # cancels its tasks, moves files to ~/.droids/trash
droid prune --older 14d          # old run logs (the daemon also does this every 6h)
droid daemon log                 # tail the scheduler log
```

## UI

`droid ui [--port N]` serves a local web UI from the same binary (default
`http://127.0.0.1:7878`), laid out like a native Mac app:

- **Crew sidebar** (left): every droid with live state (working, needs your
  reply, paused, idle) and a badge for blocked tasks.
- **Conversation** (centre): pick a droid to follow its work as a chat: the
  tasks it was given, what it says, its tool calls (collapsed into groups), its
  notes and your replies, live while a run is active. When it is blocked the
  composer becomes a reply box; otherwise it steers the running task or gives a
  new one.
- **Inspector** (right): current goal with iteration and budget bars, queue,
  24h spend and activity, recent tasks, and its persona, memory,
  standing orders and config.
- **Fleet** dashboard: who is working, what needs you (with inline reply),
  per-droid cards with a 24h activity sparkline, and recent finishes.
- **Tasks**: a filterable list and task detail: roadmap, instructions and ledger
  (both editable), cancel, message, make it a goal.

`droid ui --open` also opens it in your browser. For a Dock app, use your
browser's "Add to Dock" / app mode on that URL. Light and dark mode follow the system. Editing persona or config is not in the UI.
Screenshots: `docs/ui/`.

- Reads use a read-only SQLite connection; every action calls the same code as
  the CLI (`give`, `goal`, `msg`, `cancel`, `pause`/`resume`).
- It listens on loopback only. A non-loopback `--bind` is refused unless you
  pass `--allow-remote` (the UI can cancel tasks and message droids, so treat
  it as privileged).
- Requests need a loopback `Host` (blocks DNS rebinding); `POST`s also need a
  matching `Origin` and the per-process token embedded in the page (blocks
  CSRF). Task titles, notes, results and transcripts are only ever inserted as
  text, never HTML.
- No Node or build step: the page is plain HTML and a little JS embedded in the
  binary.

## Safety rails

- **Permissions.** The default is `permission_mode = "auto"`: Claude Code's classifier approves safe actions, so nobody needs to be at the keyboard. For a tighter droid, use `dontAsk` plus an explicit `allowed_tools`. Use `bypassPermissions` only in a sandbox.
- **Money.** `max_budget_usd` per run, `task_budget_usd` per task, `max_iterations` per goal. A single run is never allowed more than the task has left. A recurring task's budget applies to each occurrence. `droid status` shows spend over the last 24h.
- **Failures.** `run_timeout` kills a stuck run. Failed runs back off (1m, 4m, 9m…) and the task fails after `max_errors` in a row. Rate limits and network errors don't count as failures, up to 8 retries in a row. After a rate limit, the task waits for the limit to reset and the whole crew holds off. After a network error, only that task retries, 2 minutes later. A daemon crash or restart kills any orphaned `claude` processes before re-queuing their tasks.
- **Restarts.** `droid daemon stop`, a crash, or a reboot puts in-flight tasks back in the queue without counting the run. The next run starts fresh from the task's instructions and ledger.
- **Visibility.** You get macOS notifications when a task is blocked, failed or done. Configure them in `~/.droids/config.toml`, including `notify_command` for Slack or ntfy hooks:

```toml
max_concurrent = 4
notify = ["blocked", "failed", "done"]
banner = true
notify_command = "curl -s -d \"$DROID_NAME #$DROID_TASK_ID $DROID_EVENT: $DROID_MESSAGE\" ntfy.sh/my-droids"
retention = "30d"
```

- **Inspect or take over.** `droid show <id>` prints `claude --resume <session>` for the task's last run, so you can open that conversation interactively.

## Layout

```
src/
  main.rs     entry point
  cli.rs      operator + droid-side commands (clap)
  daemon.rs   scheduler loop, pruning, pidfile lock, launchd install
  runner.rs   one run: build the claude command, parse stream-json, state transitions
  prompts.rs  operating manual, task / goal prompts
  config.rs   droid.toml + config.toml parsing and validation
  notify.rs   macOS banners + notify_command
  db.rs       SQLite schema (tasks, runs, notes, messages) + migrations
  render.rs   transcript rendering, terminal colors
  paths.rs    ~/.droids layout and the process context (env vars)
tests/        state machine and daemon tests against a fake `claude`
              (tests/fakebin/claude, a shell script)
```

`cargo test` runs everything. All state is in `~/.droids/droids.db` (SQLite, WAL), so
a future UI can read it directly or sit behind a thin HTTP layer. `DROIDS_HOME`
overrides `~/.droids`.
