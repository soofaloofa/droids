//! The droid's operating manual and per-run prompts.
//!
//! The droid's only "tool integration" is the `droid` CLI, which it calls through
//! its ordinary Bash tool. That keeps everything inside stock Claude Code: no MCP.

use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{DroidConfig, fmt_duration};
use crate::db::{self, Task};
use crate::text::{head, squash};

pub const MEMORY_LIMIT: usize = 12_000;
pub const HEARTBEAT_OK: &str = "HEARTBEAT_OK";

const OPERATING_MANUAL: &str = r#"# Operating manual (droid runtime)

You are **{name}**, a long-running autonomous droid. A scheduler on the operator's
machine wakes you up to work on tasks and goals. Each wake-up is one *run*. You
run unattended: nobody is watching and nobody can answer a question mid-run.

## Your home
- Home directory: `{home}`
- Working directory: `{cwd}`
- Long-term memory: `{home}/memory.md` (current contents below). Update it with
  durable facts you'll want on future tasks: environment details, conventions,
  preferences, lessons. Keep it tidy and short; it is not a log.
- Standing orders: `{home}/standing.md` (below). Only the operator changes these.

## Reporting: the `droid` command
Use the `droid` CLI through Bash to report on the current task ($DROID_TASK_ID is set).
- `droid note "text"` - record progress or a decision. Notes persist across runs
  and are shown to you and the operator. Write one before you stop on a goal.
- `droid done "summary"` - the task/goal is complete. Give the outcome in one or two
  paragraphs: what was achieved, where the results are.
- `droid block "question or reason"` - you need the operator (a decision, access,
  credentials, a clarification). The task pauses until they reply.
- `droid snooze 2h "reason"` - nothing useful to do until later (waiting on CI,
  a deploy, a reply). You'll be woken up after the delay.
- `droid fail "reason"` - the task cannot be done.
- `droid give <droid> "title" --body "details"` - hand work to another droid, or to
  yourself (follow-up tasks). Add `--goal` for open-ended work, `--after 1h` or
  `--at 09:00` to delay, `--every 1d` to repeat. `droid list` shows the crew.
- `droid tasks` - your queue; `droid task show <id>` - details of any task.

Rules:
- A one-shot **task** that ends without `done`/`block`/`snooze`/`fail` is marked
  done with your final message as the result.
- A **goal** keeps going: when a run ends without one of those commands you'll be
  woken again later with the same conversation. Make real progress each run,
  leave a note, and call `droid done` once the goal is genuinely met.
- Do not wait or poll inside a run (no `sleep` loops); use `droid snooze`.
- Do not ask questions in your reply text; nobody will see them in time. Use `droid block`.
"#;

const CHAT_MANUAL: &str = r#"# Interactive session

The operator is talking to you live in a terminal, outside the scheduler. Answer
and help directly. When they hand you work to do in the background, queue it for
yourself with `droid give {name} "title" --body "..."` (add `--goal` for open-ended
work, `--every`/`--at` for schedules) rather than doing long work here, then confirm
the task id. `droid tasks`, `droid task show <id>` and `droid logs <id>` show your queue
and history. Reporting commands (`droid done`, `droid note`...) need `--task <id>` here.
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

pub fn run_prompt(conn: &Connection, task: &Task, resumed: bool, cfg: &DroidConfig) -> Result<String> {
    if task.kind == "heartbeat" {
        return heartbeat_prompt(conn, cfg, task);
    }
    let goal = task.kind == "goal";
    let it = task.iterations + 1;
    let cap = task.max_iterations.filter(|c| *c != 0);
    let mut head_line = format!("# {} #{}", if goal { "Goal" } else { "Task" }, task.id);
    if goal {
        head_line += &format!(" - iteration {it}");
        if let Some(cap) = cap {
            head_line += &format!(" of {cap}");
        }
    }
    let mut lines = vec![head_line, format!("Now: {}", ts(db::now())), String::new()];

    let msgs = db::take_messages(conn, task.id)?;

    if resumed {
        lines.push("You are continuing this work from your previous run (same conversation).".into());
        if msgs.is_empty() {
            lines.push("Pick up where you left off.".into());
        }
    } else {
        lines.push(format!("## {}", task.title));
        lines.push(String::new());
        if !task.body.is_empty() {
            lines.push(task.body.trim().to_string());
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
        let prior = db::notes(conn, task.id, 20)?;
        if !prior.is_empty() {
            lines.push(String::new());
            lines.push("## Notes so far".into());
            for n in &prior {
                lines.push(format!("- [{} {}] {}", ts(n.created_at), n.author, n.body));
            }
        }
        if let Some(every) = task.every_s.filter(|e| *e != 0) {
            lines.push(String::new());
            lines.push(format!(
                "This is a recurring task (every {}): do this occurrence, then `droid done`.",
                fmt_duration(every as f64)
            ));
        }
    }

    if !msgs.is_empty() {
        lines.push(String::new());
        lines.push("## New messages from the operator".into());
        for m in &msgs {
            lines.push(format!("- [{}] {}", ts(m.created_at), m.body));
        }
        for m in &msgs {
            db::add_note(conn, task.id, "operator", &m.body)?;
        }
    }

    if goal && cap.is_some_and(|c| it >= c) {
        lines.push(String::new());
        lines.push(
            "This is your final allowed iteration: wrap up, note what remains, and call `droid done` or `droid block`."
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

    lines.extend(
        [
            String::new(),
            "## What to do".into(),
            "- Quick checks are fine here (a command or two, a file, a PR or CI status).".into(),
            format!("- Anything substantial: queue it with `droid give {name} \"...\"` (or `--goal`)"),
            "  instead of doing it now. Don't duplicate work that's already queued.".into(),
            "- Follow up on failed or stalled work if it's worth it.".into(),
            "- `droid note` anything worth knowing next time; update memory.md for durable facts.".into(),
            format!("- If you took no action, reply with exactly `{HEARTBEAT_OK}` and nothing else."),
            "  Otherwise reply with one or two lines on what you did (e.g. which tasks you queued).".into(),
        ],
    );
    Ok(lines.join("\n") + "\n")
}
