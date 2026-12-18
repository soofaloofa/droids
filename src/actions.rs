//! State-changing operations shared by the CLI and the web UI.
//!
//! Each function validates, mutates through `db`, and returns a typed outcome;
//! callers decide how to print it. Nothing here reads stdin or prints.

use std::fs;

use anyhow::Result;
use chrono::Local;
use rusqlite::Connection;

use crate::cli::CliError;
use crate::config;
use crate::db::{self, NewTask, Task, Upd};
use crate::ledger::{self, COORDINATOR};
use crate::paths::Ctx;
use crate::runner;

pub const FINISHED: [&str; 3] = ["done", "failed", "cancelled"];

fn die<T>(msg: impl Into<String>) -> Result<T> {
    Err(CliError(msg.into()).into())
}

pub fn task_or_die(conn: &Connection, id: i64) -> Result<Task> {
    match db::get_task(conn, id)? {
        Some(t) => Ok(t),
        None => die(format!("no task #{id}")),
    }
}

/// Who an action is attributed to: the actor, the calling droid, or the operator.
pub fn actor(ctx: &Ctx) -> String {
    ctx.actor.clone().or_else(|| ctx.droid_name.clone()).unwrap_or_else(|| "operator".into())
}

// ---- give ------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct GiveOpts {
    pub droid: String,
    pub title: String,
    pub body: String,
    pub after: Option<String>,
    pub at: Option<String>,
    pub every: Option<String>,
    pub priority: i64,
    pub max_iterations: Option<i64>,
    pub budget: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Given {
    pub id: i64,
    pub start: f64,
    pub every: Option<i64>,
    pub droid_paused: bool,
}

/// Give work. A task goes to the named droid, which plans and does it itself. A goal
/// (`goal`) goes to the coordinator whatever droid is named: it writes the roadmap and
/// assigns each item to a droid.
pub fn give(ctx: &Ctx, o: &GiveOpts, goal: bool) -> Result<Given> {
    if goal {
        ctx.ensure_home()?;
    }
    let droid = if goal { COORDINATOR } else { o.droid.as_str() };
    if !goal && droid == COORDINATOR {
        return die(format!("{COORDINATOR} only plans goals: use `droid goal \"...\"`"));
    }
    let cfg = config::load(ctx, droid, false)?;
    let conn = db::connect(ctx)?;
    let kind = if goal { "goal" } else { "task" };
    if o.after.is_some() && o.at.is_some() {
        return die("use --after or --at, not both");
    }
    let mut start = db::now();
    if let Some(after) = &o.after {
        start += config::parse_duration(after)? as f64;
    } else if let Some(at) = &o.at {
        start = config::parse_at(at, Local::now())?;
    }
    let every = match &o.every {
        Some(e) => Some(config::parse_duration(e)?).filter(|e| *e != 0),
        None => None,
    };
    let max_it = o.max_iterations.filter(|m| *m != 0).or(Some(cfg.max_iterations).filter(|m| *m != 0));
    let me = actor(ctx);
    let parent = match &ctx.task_id {
        Some(t) if me != "operator" => t.parse::<i64>().ok(),
        _ => None,
    };
    let id = db::add_task(
        &conn,
        &NewTask {
            body: o.body.clone(),
            kind: kind.into(),
            priority: o.priority,
            not_before: start,
            every_s: every,
            max_iterations: max_it,
            parent_id: parent,
            created_by: me,
            ..NewTask::new(droid, &o.title)
        },
    )?;
    // a goal's runs span droids: fix its budget at the coordinator's default up front
    let budget = o.budget.or(goal.then_some(cfg.task_budget_usd));
    if let Some(b) = budget {
        db::update_task(&conn, id, &Upd { budget_usd: Some(Some(b)), ..Default::default() })?;
    }
    ledger::ensure_files(ctx, &task_or_die(&conn, id)?, &[])?;
    Ok(Given { id, start, every, droid_paused: cfg.paused() })
}

// ---- msg -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum MsgState {
    /// the task is running: it sees the message on its next run
    Running,
    /// queued without reopening (`--no-wake`)
    Queued,
    /// reopened from a finished or blocked status
    Reopened(String),
    /// was already pending; nudged
    Woken,
}

#[derive(Debug, Clone)]
pub struct Messaged {
    pub id: i64,
    pub droid: String,
    pub state: MsgState,
}

pub fn msg(ctx: &Ctx, id: i64, text: &str, no_wake: bool) -> Result<Messaged> {
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    if text.trim().is_empty() {
        return die("empty message");
    }
    db::add_message(&conn, t.id, text)?;
    if t.kind != "heartbeat" {
        // the operator's words outlive the conversation: they stay in instructions.md
        ledger::append_message(ctx, &t, db::now(), text)?;
    }
    if t.status != "running" && !no_wake {
        let cfg = config::load(ctx, &t.droid, false)?;
        let mut upd = Upd { not_before: Some(0.0), errors: Some(0), ..Upd::status("pending") };
        if t.kind == "goal" && t.status != "pending" {
            upd.droid = Some(COORDINATOR.into()); // replies to a stopped goal go to its planner
        }
        if let Some(m) = t.max_iterations.filter(|m| *m != 0)
            && t.iterations >= m
        {
            upd.max_iterations = Some(Some(t.iterations + cfg.max_iterations));
        }
        if t.cost_usd >= runner::task_budget(&cfg, &t) {
            upd.budget_usd = Some(Some(t.cost_usd + cfg.task_budget_usd));
        }
        db::update_task(&conn, t.id, &upd)?;
    }
    let state = if t.status == "running" {
        MsgState::Running
    } else if no_wake {
        MsgState::Queued
    } else if t.status != "pending" {
        MsgState::Reopened(t.status.clone())
    } else {
        MsgState::Woken
    };
    Ok(Messaged { id: t.id, droid: t.droid, state })
}

// ---- escalate -------------------------------------------------------------------------

/// Hand a task to the coordinator, ledger and all, to re-plan as a goal. From inside the
/// task's own run it takes effect when the run ends.
pub fn escalate(ctx: &Ctx, id: i64, why: &str) -> Result<()> {
    ctx.ensure_home()?;
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    match (t.kind.as_str(), t.status.as_str()) {
        ("heartbeat", _) => return die("a heartbeat can't be escalated: `droid goal \"...\"` instead"),
        ("goal", _) => return die(format!("#{id} is already a goal")),
        (_, s) if FINISHED.contains(&s) => return die(format!("#{id} is {s}")),
        _ => {}
    }
    let mut upd = Upd { kind: Some("goal".into()), ..Default::default() };
    if t.status == "running" {
        upd.handoff = Some(Some(COORDINATOR.into()));
    } else {
        upd = Upd { droid: Some(COORDINATOR.into()), not_before: Some(0.0), status: Some("pending".into()), ..upd };
    }
    if db::update_task_where(&conn, id, &upd, "AND status!='cancelled'")? == 0 {
        return die(format!("task #{id} was cancelled"));
    }
    let why = if why.trim().is_empty() { String::new() } else { format!(": {}", why.trim()) };
    db::add_note(&conn, id, &actor(ctx), &format!("escalated to the {COORDINATOR}{why}"))?;
    Ok(())
}

// ---- task files ------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFile {
    Instructions,
    Ledger,
}

impl TaskFile {
    pub fn parse(s: &str) -> Option<TaskFile> {
        match s {
            "instructions" => Some(TaskFile::Instructions),
            "ledger" => Some(TaskFile::Ledger),
            _ => None,
        }
    }
}

/// The operator replaces a task's instructions or ledger. Like `save_droid_file`, `base`
/// must still match what is on disk (the droid edits its ledger while it runs).
pub fn save_task_file(ctx: &Ctx, id: i64, which: TaskFile, content: &str, base: &str) -> Result<()> {
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    if t.kind == "heartbeat" {
        return die("heartbeats have no task files");
    }
    ledger::ensure_files(ctx, &t, &[])?;
    let (current, name) = match which {
        TaskFile::Instructions => (ledger::read_instructions(ctx, id), "instructions.md"),
        TaskFile::Ledger => (ledger::read_ledger(ctx, id), "ledger.md"),
    };
    if current != base {
        return die(format!("{name} changed: it was edited since you opened it; reload and retry"));
    }
    match which {
        TaskFile::Instructions => ledger::write_instructions(ctx, id, content)?,
        TaskFile::Ledger => ledger::write_ledger(ctx, id, content)?,
    }
    Ok(())
}

// ---- cancel ----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Cancelled {
    /// already finished; nothing changed
    Already(String),
    Cancelled {
        was_running: bool,
    },
}

/// Cancel a task. With `expect`, only if it is still in that status (the UI passes what the
/// operator saw); otherwise fails with a clear error and changes nothing.
pub fn cancel(ctx: &Ctx, id: i64, expect: Option<&str>) -> Result<Cancelled> {
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    if FINISHED.contains(&t.status.as_str()) {
        return Ok(Cancelled::Already(t.status));
    }
    let n = match expect {
        // `expect` is interpolated, so it must be a known status word
        Some(e) if !matches!(e, "pending" | "running" | "blocked") => {
            return die(format!("bad expected status {e:?}"));
        }
        Some(e) => db::update_task_where(&conn, id, &Upd::status("cancelled"), &format!("AND status='{e}'"))?,
        None => db::update_task(&conn, id, &Upd::status("cancelled"))?,
    };
    if n == 0 {
        let now = db::get_task(&conn, id)?.map_or("gone".to_string(), |t| t.status);
        return die(format!("task #{id} changed: it is now {now}; reload and retry"));
    }
    db::add_note(&conn, id, &actor(ctx), "cancelled")?;
    Ok(Cancelled::Cancelled { was_running: t.status == "running" })
}

// ---- pause / resume --------------------------------------------------------------------

pub fn set_paused(ctx: &Ctx, name: &str, pause: bool) -> Result<()> {
    let cfg = config::load(ctx, name, false)?;
    let flag = cfg.dir.join("paused");
    if pause {
        fs::write(&flag, "")?;
    } else if flag.exists() {
        fs::remove_file(&flag)?;
    }
    Ok(())
}

// ---- edit droid files ------------------------------------------------------------------

/// The files that define a droid. A closed set: callers never supply a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DroidFile {
    Persona,
    Memory,
    Standing,
    Config,
}

impl DroidFile {
    pub fn parse(s: &str) -> Option<DroidFile> {
        Some(match s {
            "persona" => DroidFile::Persona,
            "memory" => DroidFile::Memory,
            "standing" => DroidFile::Standing,
            "config" => DroidFile::Config,
            _ => return None,
        })
    }

    pub fn file_name(self) -> &'static str {
        match self {
            DroidFile::Persona => "persona.md",
            DroidFile::Memory => "memory.md",
            DroidFile::Standing => "standing.md",
            DroidFile::Config => "droid.toml",
        }
    }
}

/// Replace one of a droid's files. `base` is the content the editor started from: if the file
/// has changed since (the droid edits its own memory!), nothing is written. `droid.toml` is
/// validated first, so a bad edit can never make the daemon skip the droid. The write is
/// atomic (temp file + rename).
pub fn save_droid_file(ctx: &Ctx, name: &str, which: DroidFile, content: &str, base: &str) -> Result<()> {
    let cfg = config::load(ctx, name, false)?;
    let path = cfg.dir.join(which.file_name());
    let current = fs::read_to_string(&path).unwrap_or_default();
    if current != base {
        return die(format!("{} changed: it was edited since you opened it; reload and retry", which.file_name()));
    }
    if which == DroidFile::Config {
        config::parse_config(name, cfg.dir.clone(), content, false)?;
    }
    let tmp = cfg.dir.join(format!(".{}.tmp{}", which.file_name(), std::process::id()));
    fs::write(&tmp, content)?;
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}
