//! The droid's operating manual and per-run prompts.
//!
//! The droid's only "tool integration" is the `droid` CLI, which it calls through
//! its ordinary Bash tool. That keeps everything inside stock Claude Code: no MCP.

use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{self, DroidConfig, fmt_duration};
use crate::db::{self, Task};
use crate::ledger::{self, COORDINATOR, Roadmap};
use crate::paths::Ctx;
use crate::text::{head, squash};

pub const MEMORY_LIMIT: usize = 12_000;
pub const HEARTBEAT_OK: &str = "HEARTBEAT_OK";

const OPERATING_MANUAL: &str = r#"# Operating manual (droid runtime)

You are **{name}**, a long-running autonomous droid. A scheduler on the operator's
machine wakes you up to work on tasks. Each wake-up is one *run*. You run unattended:
nobody is watching and nobody can answer a question mid-run.

## Your home
- Home directory: `{home}`
- Working directory: `{cwd}`
- Long-term memory: `{home}/memory.md` (current contents below). Update it with
  durable facts you'll want on future tasks: environment details, conventions,
  preferences, lessons. Keep it tidy and short; it is not a log.
- Standing orders: `{home}/standing.md` (below). Only the operator changes these.

## Every task has two files
- `instructions.md`: the objective and every message the operator has sent about it.
  Read-only to you. Follow it, all of it, on every run.
- `ledger.md`: yours. Every run is a **fresh session**: the ledger is all you will
  know about earlier runs. Keep in it the roadmap (a `- [ ]` checklist), what you tried
  and what failed, decisions, and the next step. **Update it before you stop.**

## Reporting: the `droid` command
Use the `droid` CLI through Bash to report on the current task ($DROID_TASK_ID is set).
- `droid note "text"` - a short progress note for the operator.
- `droid done "summary"` - the task is complete. Give the outcome in one or two
  paragraphs: what was achieved, where the results are.
- `droid block "question or reason"` - you need the operator (a decision, access,
  credentials, a clarification). The task pauses until they reply.
- `droid snooze 2h "reason"` - nothing useful to do until later (waiting on CI,
  a deploy, a reply). You'll be woken up after the delay.
- `droid fail "reason"` - the task cannot be done.
- `droid escalate "why"` - the task is bigger than one droid: hand it to the coordinator,
  who plans it as a goal across the crew.
- `droid give <droid> "title" --body "details"` - hand work to another droid, or to
  yourself (follow-up tasks). `--after 1h` or `--at 09:00` to delay, `--every 1d` to
  repeat. `droid goal "title" --body "..."` hands multi-droid work to the coordinator.
  `droid list` shows the crew.
- `droid tasks` - your queue; `droid task show <id>` - details of any task.

Rules:
- A task can take many runs. It is finished when every roadmap item is ticked `- [x]`,
  or when you call `droid done`. A run that ends with unticked items is followed by
  another run later. A task with no checklist is done when its run ends, with your
  final message as the result.
- Do not wait or poll inside a run (no `sleep` loops); use `droid snooze`.
- Do not ask questions in your reply text; nobody will see them in time. Use `droid block`.
"#;

const CHAT_MANUAL: &str = r#"# Interactive session

The operator is talking to you live in a terminal, outside the scheduler. Answer
and help directly. When they hand you work to do in the background, queue it for
yourself with `droid give {name} "title" --body "..."` (`--every`/`--at` for
schedules; `droid goal "title"` for work the coordinator should split across the
crew) rather than doing long work here, then confirm the task id. `droid tasks`,
`droid task show <id>` and `droid logs <id>` show your queue and history. Reporting
commands (`droid done`, `droid note`...) need `--task <id>` here.
"#;

fn section(title: &str, body: &str, limit: usize) -> String {
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    if body.chars().count() > limit {
        format!("## {title}\n{}\n…(truncated; read the file for the rest)\n", head(body, limit))
    } else {
        format!("## {title}\n{body}\n")
    }
}

pub fn system_prompt(cfg: &DroidConfig, chat: bool) -> String {
    let manual = OPERATING_MANUAL
        .replace("{name}", &cfg.name)
        .replace("{home}", &cfg.dir.to_string_lossy())
        .replace("{cwd}", &cfg.cwd().to_string_lossy());
    let mut parts = vec![cfg.persona().trim().to_string(), manual];
    if chat {
        parts.push(CHAT_MANUAL.replace("{name}", &cfg.name));
    }
    parts.push(section("Standing orders (standing.md)", &cfg.standing(), MEMORY_LIMIT));
    let mem = cfg.memory();
    let mem = mem.trim();
    if !mem.is_empty() && mem != format!("# {} memory", cfg.name) {
        parts.push(section("Your memory (memory.md)", mem, MEMORY_LIMIT));
    }
    parts.retain(|p| !p.is_empty());
    parts.join("\n\n")
}

pub fn ts(t: f64) -> String {
    fmt_local(t, "%Y-%m-%d %H:%M")
}

pub fn fmt_local(t: f64, fmt: &str) -> String {
    match Local.timestamp_millis_opt((t * 1000.0) as i64).earliest() {
        Some(d) => d.format(fmt).to_string(),
        None => "?".into(),
    }
}

fn ago(t: f64) -> String {
    fmt_duration(db::now() - t) + " ago"
}

/// Why the coordinator is being woken for a goal, judged from the ledger.
fn coordinator_brief(rm: &Roadmap) -> &'static str {
    if rm.is_empty() {
        "**Plan this goal.** Write the roadmap into ledger.md: a short checklist of concrete \
         items in order, each starting with the droid that should do it (`- [ ] @name ...`). \
         Pick droids by persona and workspace from the crew below."
    } else if rm.complete() {
        "**Every roadmap item is ticked.** Check the outcome against the instructions. If it is \
         met, `droid done \"summary\"` with the result and where it lives. If not, add the \
         missing items (assigned) and stop."
    } else {
        "**A worker handed this goal back, or the plan changed.** Read the recent notes and the \
         ledger, then fix the roadmap: re-plan, re-assign or split the next item, and record \
         the decision in the ledger. If it needs the operator, `droid block \"question\"`."
    }
}

fn crew_lines(ctx: &Ctx) -> Vec<String> {
    let mut out = vec![];
    for name in ctx.list_droids() {
        if name == COORDINATOR {
            continue;
        }
        match config::load(ctx, &name, false) {
            Ok(c) => {
                let persona =
                    squash(&c.persona().lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join(" "));
                let paused = if c.paused() { " (paused)" } else { "" };
                out.push(format!("- @{name}{paused} - workspace `{}`: {}", c.cwd().display(), head(&persona, 240)));
            }
            Err(_) => out.push(format!("- @{name} (config error: cannot take work)")),
        }
    }
    if out.is_empty() {
        out.push("(no droids yet: block and ask the operator to create one)".into());
    }
    out
}

pub fn run_prompt(ctx: &Ctx, conn: &Connection, task: &Task, cfg: &DroidConfig) -> Result<String> {
    if task.kind == "heartbeat" {
        return heartbeat_prompt(conn, cfg, task);
    }
    let goal = task.kind == "goal";
    let coordinator = cfg.name == COORDINATOR;
    let it = task.iterations + 1;
    let cap = task.max_iterations.filter(|c| *c != 0);
    let mut head_line = format!("# {} #{}: {} - run {it}", if goal { "Goal" } else { "Task" }, task.id, task.title);
    if let Some(cap) = cap {
        head_line += &format!(" of {cap}");
    }
    let mut lines = vec![head_line, format!("Now: {}", ts(db::now())), String::new()];

    let instructions = ledger::read_instructions(ctx, task.id);
    let led = ledger::read_ledger(ctx, task.id);
    let rm = Roadmap::parse(&led);
    lines.push("## Files".into());
    lines
        .push(format!("- Instructions (operator, read-only): `{}`", ledger::instructions_path(ctx, task.id).display()));
    lines.push(format!("- Ledger (yours, edit it): `{}`", ledger::ledger_path(ctx, task.id).display()));
    lines.push(String::new());
    lines.push(section("Instructions (instructions.md)", &instructions, usize::MAX));
    lines.push(section("Ledger (ledger.md)", &led, usize::MAX));

    // read before this run's messages are copied into notes, so they show once
    let prior = db::notes(conn, task.id, 12)?;
    let msgs = db::take_messages(conn, task.id)?;
    if !msgs.is_empty() {
        lines.push("## New from the operator since the last run".into());
        lines.push("(Also recorded at the end of instructions.md.)".into());
        for m in &msgs {
            lines.push(format!("- [{}] {}", ts(m.created_at), m.body));
        }
        lines.push(String::new());
        for m in &msgs {
            db::add_note(conn, task.id, "operator", &m.body)?;
        }
    }

    if !prior.is_empty() {
        lines.push("## Recent notes".into());
        for n in &prior {
            lines.push(format!("- [{} {}] {}", ts(n.created_at), n.author, head(&squash(&n.body), 400)));
        }
        lines.push(String::new());
    }
    if task.created_by != "user" && task.created_by != "operator" {
        lines.push(format!("(Assigned by droid `{}`.)", task.created_by));
    }
    if let Some(p) = task.parent_id
        && db::get_task(conn, p)?.is_some()
    {
        lines.push(format!("(Follow-up of task #{p}; `droid task show {p}` for context.)"));
    }

    lines.push("## This run".into());
    if goal && coordinator {
        lines.push(coordinator_brief(&rm).into());
        lines.push(String::new());
        lines.push(
            "You are the dispatcher: you do not do the items yourself. Workers run one item at a time, \
                    in order; each ticks its item when it is done. You are woken again only when a worker \
                    blocks, fails, reports done, changes the plan, or the roadmap is complete. Never edit \
                    instructions.md. Before you stop, the next unticked item must name an existing droid."
                .into(),
        );
        lines.push(String::new());
        lines.push("## Crew".into());
        lines.extend(crew_lines(ctx));
    } else if goal {
        let item = rm.next().map_or("(none)".to_string(), |i| i.text.clone());
        lines.push(format!(
            "This goal is coordinated by `{COORDINATOR}`. **Your item: {item}**\n\n\
             Do only this item. When it is done, tick it `- [x]` in ledger.md and record what you \
             learned. If it takes more than one run, leave it unticked with the next step written \
             down. Don't add, remove or rewrite items: if the plan is wrong, say why in the ledger and \
             `droid block \"why\"`. `droid block`, `droid fail` and `droid done` all hand the goal back \
             to the coordinator, which decides what happens next. Update the ledger before you stop."
        ));
    } else {
        if rm.is_empty() {
            lines.push(
                "The ledger has no roadmap yet. If this takes one sitting, just do it and finish with \
                 `droid done \"summary\"`. If it will take more than one run, first write a short `- [ ]` \
                 checklist of the steps into ledger.md, then start on the first."
                    .into(),
            );
        } else {
            let next = rm.next().map_or("(all items ticked)".to_string(), |i| i.text.clone());
            lines.push(format!(
                "Roadmap: {} of {} done. Next: **{next}**\n\nWork on the next unticked item(s); tick each \
                 one `- [x]` as it is finished and record what you tried and learned. You may re-plan by \
                 editing the checklist. The task completes when every item is ticked.",
                rm.done_count(),
                rm.items.len()
            ));
        }
        lines.push("Update ledger.md before you stop. If this needs several droids, `droid escalate \"why\"`.".into());
    }

    if let Some(every) = task.every_s.filter(|e| *e != 0) {
        lines.push(String::new());
        lines.push(format!(
            "This is a recurring task (every {}): do this occurrence, then `droid done`.",
            fmt_duration(every as f64)
        ));
    }
    if cap.is_some_and(|c| it >= c) {
        lines.push(String::new());
        lines.push(
            "This is the final allowed run: wrap up, write what remains into the ledger, and call \
             `droid done` or `droid block`."
                .into(),
        );
    }
    Ok(lines.join("\n").trim().to_string() + "\n")
}

pub fn heartbeat_prompt(conn: &Connection, cfg: &DroidConfig, task: &Task) -> Result<String> {
    let name = &cfg.name;
    let prev: Option<Task> = conn
        .query_row(
            "SELECT * FROM tasks WHERE droid=? AND kind='heartbeat' AND id<? AND status!='pending'
             ORDER BY id DESC LIMIT 1",
            params![name, task.id],
            Task::from_row,
        )
        .optional()?;
    let since = prev.as_ref().map(|p| p.created_at).unwrap_or(0.0);
    let mut lines: Vec<String> = vec![
        format!("# Heartbeat #{}", task.id),
        format!("Now: {}", ts(db::now())),
        format!("Last heartbeat: {}", if prev.is_some() { ago(since) } else { "never".into() }),
        String::new(),
        "This is a periodic check-in, not a work session. Review your standing orders".into(),
        "and your queue, then decide what (if anything) needs to happen.".into(),
        String::new(),
    ];

    lines.push("## Standing orders".into());
    let standing = cfg.standing();
    lines.push(if standing.is_empty() {
        "(none - the operator hasn't given standing orders)".into()
    } else {
        standing
    });

    let active = db::query_tasks(
        conn,
        "SELECT * FROM tasks WHERE droid=? AND kind!='heartbeat'
         AND status IN ('pending','running','blocked') ORDER BY id",
        [name],
    )?;
    lines.push(String::new());
    lines.push("## Your queue".into());
    if active.is_empty() {
        lines.push("(empty)".into());
    }
    let now = db::now();
    for t in &active {
        let mut extra = String::new();
        if t.status == "pending" && t.not_before > now {
            extra = format!(", next run in {}", fmt_duration(t.not_before - now));
        }
        if let Some(every) = t.every_s.filter(|e| *e != 0) {
            extra += &format!(", repeats every {}", fmt_duration(every as f64));
        }
        let why = match &t.result {
            Some(r) if t.status == "blocked" && !r.is_empty() => format!(" - {}", head(r, 200)),
            _ => String::new(),
        };
        lines.push(format!("- #{} {} {}{extra}: {}{why}", t.id, t.kind, t.status, t.title));
    }

    let after = if since != 0.0 { since } else { now - 86400.0 };
    let finished = db::query_tasks(
        conn,
        "SELECT * FROM tasks WHERE droid=? AND kind!='heartbeat'
         AND status IN ('done','failed','cancelled') AND updated_at>? ORDER BY id",
        params![name, after],
    )?;
    if !finished.is_empty() {
        lines.push(String::new());
        lines.push("## Finished since last heartbeat".into());
        for t in &finished {
            let res = squash(t.result_str());
            let res = head(&res, 240);
            let suffix = if res.is_empty() { String::new() } else { format!(" - {res}") };
            lines.push(format!("- #{} {}: {}{suffix}", t.id, t.status, t.title));
        }
    }

    if let Some(prev) = &prev {
        let ns = db::notes(conn, prev.id, 10)?;
        if !ns.is_empty() || prev.result.as_deref().is_some_and(|r| !r.is_empty()) {
            lines.push(String::new());
            lines.push("## Your last heartbeat".into());
            for n in &ns {
                lines.push(format!("- {}", n.body));
            }
            if let Some(r) = prev.result.as_deref()
                && !r.is_empty()
                && r.trim() != HEARTBEAT_OK
            {
                lines.push(format!("- result: {}", head(&squash(r), 400)));
            }
        }
    }

    lines.extend([
        String::new(),
        "## What to do".into(),
        "- Quick checks are fine here (a command or two, a file, a PR or CI status).".into(),
        format!(
            "- Anything substantial: queue it with `droid give {name} \"...\"` (or `droid goal` for crew-wide work)"
        ),
        "  instead of doing it now. Don't duplicate work that's already queued.".into(),
        "- Follow up on failed or stalled work if it's worth it.".into(),
        "- `droid note` anything worth knowing next time; update memory.md for durable facts.".into(),
        format!("- If you took no action, reply with exactly `{HEARTBEAT_OK}` and nothing else."),
        "  Otherwise reply with one or two lines on what you did (e.g. which tasks you queued).".into(),
    ]);
    Ok(lines.join("\n") + "\n")
}
