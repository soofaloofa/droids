//! `droid` - the operator CLI, and the droids' own reporting interface.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use clap::builder::PossibleValuesParser;
use clap::{Args, Parser, Subcommand};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::actions;
use crate::config::{self, ConfigError, PERMISSION_MODES, fmt_duration};
use crate::daemon;
use crate::db::{self, Run, Task, Upd};
use crate::ledger::{self, COORDINATOR, Roadmap};
use crate::paths::{Ctx, expand_tilde, valid_name};
use crate::prompts;
use crate::render::{self, PAL};
use crate::runner;
use crate::text::{head, num, squash};

#[derive(Debug)]
pub struct CliError(pub String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

fn die<T>(msg: impl Into<String>) -> Result<T> {
    Err(CliError(msg.into()).into())
}

// ---- Ctrl-C ------------------------------------------------------------------------

static INTERRUPT: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// From now on, Ctrl-C sets a flag instead of killing the process.
pub fn watch_interrupt() {
    INTERRUPT.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&flag));
        flag
    });
}

pub fn interrupted() -> bool {
    INTERRUPT.get().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// Sleep, waking early on Ctrl-C. Returns false if interrupted.
fn nap(d: Duration) -> bool {
    let steps = (d.as_millis() / 100).max(1);
    for _ in 0..steps {
        if interrupted() {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !interrupted()
}

// ---- helpers -------------------------------------------------------------------------

/// Who is calling: a droid (inside a run), or the operator (incl. via `droid chat`).
fn me(ctx: &Ctx) -> String {
    ctx.actor.clone().or_else(|| ctx.droid_name.clone()).unwrap_or_else(|| "operator".into())
}

fn ago(t: f64) -> String {
    let d = db::now() - t;
    if d < 0.0 { format!("in {}", fmt_duration(d)) } else { format!("{} ago", fmt_duration(d)) }
}

fn task_or_die(conn: &Connection, id: i64) -> Result<Task> {
    match db::get_task(conn, id)? {
        Some(t) => Ok(t),
        None => die(format!("no task #{id}")),
    }
}

fn current_task(ctx: &Ctx, task: Option<i64>) -> Result<i64> {
    if let Some(t) = task {
        return Ok(t);
    }
    match ctx.task_id.as_deref().map(str::parse::<i64>) {
        Some(Ok(t)) => Ok(t),
        Some(Err(_)) => die("DROID_TASK_ID is not a task id"),
        None => die("no current task: pass --task ID (DROID_TASK_ID is only set inside a droid run)"),
    }
}

/// `-` reads stdin; with files=true (task bodies, personas) `@path` reads a file.
fn read_body(body: Option<&str>, files: bool) -> Result<String> {
    match body {
        Some("-") => {
            let mut s = String::new();
            io::stdin().read_to_string(&mut s)?;
            Ok(s)
        }
        Some(b) if files && b.starts_with('@') => {
            let p = expand_tilde(&b[1..]);
            if !p.is_file() {
                return die(format!("no such file: {}", p.display()));
            }
            Ok(fs::read_to_string(p)?)
        }
        Some(b) => Ok(b.to_string()),
        None => Ok(String::new()),
    }
}

fn daemon_hint(ctx: &Ctx) {
    if me(ctx) == "operator" && daemon::running_pid(ctx).is_none() {
        println!("  {}(daemon not running: `droid daemon start`){}", PAL.dim, PAL.reset);
    }
}

fn status_color(st: &str) -> &'static str {
    match st {
        "running" => PAL.cyan,
        "blocked" => PAL.yellow,
        "failed" => PAL.red,
        "done" => PAL.green,
        "cancelled" => PAL.dim,
        _ => "",
    }
}

fn status_col(st: &str) -> String {
    format!("{}{st:<9}{}", status_color(st), PAL.reset)
}

fn parse_id(s: &str) -> Option<i64> {
    let s = s.trim_start_matches('#');
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) { s.parse().ok() } else { None }
}

fn sum_cost(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<f64> {
    Ok(conn.query_row(sql, p, |r| r.get(0))?)
}

// ---- command line --------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "droid",
    version,
    about = "Long-running Claude Code droids you hand tasks and goals to.",
    after_help = "start here:  droid new scout && droid daemon start && droid give scout \"...\"",
    subcommand_value_name = "command"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct TaskOpts {
    droid: String,
    title: String,
    /// details: text, @file, or - for stdin
    #[arg(short, long)]
    body: Option<String>,
    /// delay start, e.g. 30m
    #[arg(long)]
    after: Option<String>,
    /// start at HH:MM (next occurrence) or 'YYYY-MM-DD HH:MM'
    #[arg(long)]
    at: Option<String>,
    /// repeat after each completion, e.g. 1d
    #[arg(long)]
    every: Option<String>,
    #[arg(short, long, default_value_t = 0, allow_negative_numbers = true)]
    priority: i64,
    #[arg(long)]
    max_iterations: Option<i64>,
    /// USD cap for this task
    #[arg(long)]
    budget: Option<f64>,
    /// follow the logs until it finishes
    #[arg(short, long)]
    wait: bool,
}

/// A goal: the coordinator plans it and assigns each item to a droid.
#[derive(Args)]
struct GoalOpts {
    title: String,
    /// details: text, @file, or - for stdin
    #[arg(short, long)]
    body: Option<String>,
    /// delay start, e.g. 30m
    #[arg(long)]
    after: Option<String>,
    /// start at HH:MM (next occurrence) or 'YYYY-MM-DD HH:MM'
    #[arg(long)]
    at: Option<String>,
    #[arg(short, long, default_value_t = 0, allow_negative_numbers = true)]
    priority: i64,
    /// cap on runs, across every droid that works on it
    #[arg(long)]
    max_iterations: Option<i64>,
    /// USD cap for the whole goal
    #[arg(long)]
    budget: Option<f64>,
    /// follow the logs until it finishes
    #[arg(short, long)]
    wait: bool,
}

#[derive(Args)]
struct Report {
    /// defaults to $DROID_TASK_ID
    #[arg(long)]
    task: Option<i64>,
}

#[derive(Subcommand)]
enum Cmd {
    /// create a droid
    New {
        name: String,
        /// persona text, @file, or - for stdin
        #[arg(long)]
        persona: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "auto", value_parser = PossibleValuesParser::new(PERMISSION_MODES))]
        permission_mode: String,
        /// working directory (default: the droid's own)
        #[arg(long)]
        workspace: Option<String>,
        /// check-in interval, e.g. 30m
        #[arg(long)]
        heartbeat: Option<String>,
        /// heartbeat window, e.g. 08:00-20:00
        #[arg(long)]
        active_hours: Option<String>,
        /// standing order (repeatable)
        #[arg(long, value_name = "ORDER")]
        standing: Vec<String>,
    },
    /// list droids
    #[command(visible_alias = "ls")]
    List,
    /// show a droid (or a task, given an id)
    Show { name: String },
    /// edit a droid's persona, config, standing orders or memory, or a task's instructions or ledger
    Edit {
        #[arg(value_name = "droid|id")]
        name: String,
        /// droid: persona (default), config, standing, memory; task: instructions (default), ledger
        #[arg(value_parser = ["persona", "config", "standing", "memory", "instructions", "ledger"])]
        what: Option<String>,
    },
    /// delete a droid (moved to ~/.droids/trash)
    Rm {
        name: String,
        #[arg(short, long)]
        yes: bool,
    },
    /// stop starting new runs for droids
    Pause {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// un-pause droids
    Resume {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// show or add standing orders (checked each heartbeat)
    Standing { name: String, order: Vec<String> },
    /// run a heartbeat check-in now
    Heartbeat {
        name: String,
        #[arg(short, long)]
        wait: bool,
    },
    /// talk to a droid interactively (it can queue work for itself)
    Chat {
        name: String,
        #[arg(long, value_name = "SESSION")]
        resume: Option<String>,
        /// extra args for claude (after --)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        claude_args: Vec<String>,
    },

    /// give a droid a task (it plans and works it, over as many runs as it takes)
    Give {
        #[command(flatten)]
        opts: TaskOpts,
    },
    /// give the crew a goal: the coordinator plans it and assigns each item to a droid
    Goal {
        #[command(flatten)]
        opts: GoalOpts,
    },
    /// ask a droid something now and print the answer
    Ask {
        droid: String,
        #[arg(value_name = "question")]
        title: String,
        #[arg(short, long)]
        body: Option<String>,
        #[arg(long)]
        budget: Option<f64>,
    },
    /// list tasks (active ones by default)
    #[command(visible_alias = "ps")]
    Tasks {
        droid: Option<String>,
        #[arg(short, long)]
        all: bool,
        #[arg(long, value_parser = ["pending", "running", "blocked", "done", "failed", "cancelled"])]
        status: Option<String>,
        /// include heartbeat check-ins
        #[arg(long)]
        heartbeats: bool,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// task details: droid task show <id>
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// message a task: answer a block, steer it, or reopen it
    Msg {
        id: i64,
        #[arg(required = true)]
        text: Vec<String>,
        /// queue without reopening
        #[arg(long)]
        no_wake: bool,
    },
    /// cancel tasks (kills a running run)
    Cancel {
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// show run transcripts for a task id or a droid
    Logs {
        #[arg(value_name = "id|droid")]
        target: String,
        #[arg(short, long)]
        follow: bool,
        #[arg(long)]
        all_runs: bool,
        #[arg(long)]
        run: Option<i64>,
        /// don't truncate tool output
        #[arg(long)]
        full: bool,
    },

    /// overview: daemon, droids, what needs you, recent results
    #[command(visible_alias = "st")]
    Status,
    /// check the install
    Doctor,
    /// serve the web UI (loopback only by default)
    Ui {
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// address to bind (must be loopback unless --allow-remote)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        /// allow binding a non-loopback address (the UI can cancel tasks and message droids)
        #[arg(long)]
        allow_remote: bool,
        /// open the UI in the default browser once it is listening
        #[arg(long)]
        open: bool,
    },
    /// delete old heartbeats and run logs
    Prune {
        /// age, default: retention from ~/.droids/config.toml
        #[arg(long)]
        older: Option<String>,
    },
    /// run/start/stop/install the scheduler
    Daemon {
        #[arg(default_value = "status",
              value_parser = ["run", "start", "stop", "restart", "status", "log", "install", "uninstall"])]
        action: String,
        #[arg(long)]
        max_concurrent: Option<usize>,
        #[arg(short, long)]
        verbose: bool,
    },

    /// (droid) record progress on the current task
    Note {
        text: String,
        #[command(flatten)]
        r: Report,
    },
    /// (droid) mark the current task done
    Done {
        text: Option<String>,
        #[command(flatten)]
        r: Report,
    },
    /// (droid) pause for operator input
    Block {
        text: String,
        #[command(flatten)]
        r: Report,
    },
    /// (droid) hand the current task to the coordinator to plan as a goal
    Escalate {
        text: Option<String>,
        #[command(flatten)]
        r: Report,
    },
    /// (droid) give up on the current task
    Fail {
        text: String,
        #[command(flatten)]
        r: Report,
    },
    /// (droid) pause the current task for a while
    Snooze {
        duration: String,
        text: Option<String>,
        #[command(flatten)]
        r: Report,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    Show { id: i64 },
}

/// Parse `argv` (including the program name) and run the command; returns the exit code.
pub fn run(ctx: &Ctx, argv: &[String]) -> i32 {
    let cli = match Cli::try_parse_from(argv) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return e.exit_code();
        }
    };
    match dispatch(ctx, cli.cmd) {
        Ok(code) => code,
        Err(e) => {
            if e.downcast_ref::<CliError>().is_some() || e.downcast_ref::<ConfigError>().is_some() {
                eprintln!("droid: {e}");
                2
            } else if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
                0
            } else {
                eprintln!("droid: error: {e:#}");
                1
            }
        }
    }
}

fn dispatch(ctx: &Ctx, cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::New { name, persona, model, permission_mode, workspace, heartbeat, active_hours, standing } => {
            cmd_new(ctx, &name, persona, model, &permission_mode, workspace, heartbeat, active_hours, standing)
        }
        Cmd::List => cmd_list(ctx),
        Cmd::Show { name } => cmd_show(ctx, &name),
        Cmd::Edit { name, what } => cmd_edit(ctx, &name, what.as_deref()),
        Cmd::Rm { name, yes } => cmd_rm(ctx, &name, yes),
        Cmd::Pause { names } => cmd_pause(ctx, &names, true),
        Cmd::Resume { names } => cmd_pause(ctx, &names, false),
        Cmd::Standing { name, order } => cmd_standing(ctx, &name, &order),
        Cmd::Heartbeat { name, wait } => cmd_heartbeat(ctx, &name, wait),
        Cmd::Chat { name, resume, claude_args } => cmd_chat(ctx, &name, resume, claude_args),
        Cmd::Give { opts } => cmd_give(ctx, &opts, false, false),
        Cmd::Goal { opts: g } => {
            let opts = TaskOpts {
                droid: COORDINATOR.into(),
                title: g.title,
                body: g.body,
                after: g.after,
                at: g.at,
                every: None,
                priority: g.priority,
                max_iterations: g.max_iterations,
                budget: g.budget,
                wait: g.wait,
            };
            cmd_give(ctx, &opts, true, false)
        }
        Cmd::Ask { droid, title, body, budget } => {
            if daemon::running_pid(ctx).is_none() {
                return die("the daemon isn't running: `droid daemon start`");
            }
            let opts = TaskOpts {
                droid,
                title,
                body,
                after: None,
                at: None,
                every: None,
                priority: 100,
                max_iterations: None,
                budget,
                wait: false,
            };
            cmd_give(ctx, &opts, false, true)
        }
        Cmd::Tasks { droid, all, status, heartbeats, limit } => cmd_tasks(ctx, droid, all, status, heartbeats, limit),
        Cmd::Task { cmd: TaskCmd::Show { id } } => cmd_task_show(ctx, id),
        Cmd::Msg { id, text, no_wake } => cmd_msg(ctx, id, &text, no_wake),
        Cmd::Cancel { ids } => cmd_cancel(ctx, &ids),
        Cmd::Logs { target, follow, all_runs, run, full } => cmd_logs(ctx, &target, follow, all_runs, run, full),
        Cmd::Status => cmd_status(ctx),
        Cmd::Doctor => cmd_doctor(ctx),
        Cmd::Ui { port, bind, allow_remote, open } => crate::ui::serve(ctx, &bind, port, allow_remote, open),
        Cmd::Prune { older } => cmd_prune(ctx, older),
        Cmd::Daemon { action, max_concurrent, verbose } => cmd_daemon(ctx, &action, max_concurrent, verbose),
        Cmd::Note { text, r } => report(ctx, r.task, None, "", false, Some(text), Upd::default()),
        Cmd::Done { text, r } => report(ctx, r.task, Some("done"), "done", true, text, Upd::default()),
        Cmd::Block { text, r } => report(ctx, r.task, Some("blocked"), "blocked", true, Some(text), Upd::default()),
        Cmd::Fail { text, r } => report(ctx, r.task, Some("failed"), "failed", true, Some(text), Upd::default()),
        Cmd::Escalate { text, r } => {
            let tid = current_task(ctx, r.task)?;
            actions::escalate(ctx, tid, text.as_deref().unwrap_or(""))?;
            println!("#{tid}: escalated to the {COORDINATOR} (it will plan it as a goal)");
            Ok(0)
        }
        Cmd::Snooze { duration, text, r } => {
            let secs = config::parse_duration(&duration)?;
            let label = format!("snoozed {}", fmt_duration(secs as f64));
            let extra = Upd { not_before: Some(db::now() + secs as f64), ..Default::default() };
            report(ctx, r.task, Some("pending"), &label, false, text, extra)
        }
    }
}

// ---- droids --------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn cmd_new(
    ctx: &Ctx,
    name: &str,
    persona: Option<String>,
    model: Option<String>,
    permission_mode: &str,
    workspace: Option<String>,
    heartbeat: Option<String>,
    active_hours: Option<String>,
    standing: Vec<String>,
) -> Result<i32> {
    if !valid_name(name) {
        return die("droid names are lowercase letters, digits, - and _ (max 32), starting with a letter");
    }
    if name == COORDINATOR {
        return die(format!("{COORDINATOR} is the built-in droid that plans goals; pick another name"));
    }
    let d = ctx.droid_dir(name);
    if d.join("droid.toml").exists() {
        return die(format!("droid {name} already exists at {}", d.display()));
    }
    let heartbeat = heartbeat.unwrap_or_default();
    let active_hours = active_hours.unwrap_or_default();
    config::parse_duration(&heartbeat)?;
    config::check_hours(&active_hours)?;
    ctx.ensure_home()?;
    fs::create_dir_all(d.join("workspace"))?;
    fs::create_dir_all(d.join("runs"))?;
    let ws = match workspace.as_deref() {
        Some(w) if !w.is_empty() => absolute(&expand_tilde(w)).to_string_lossy().into_owned(),
        _ => String::new(),
    };
    let toml =
        config::default_toml(name, model.as_deref().unwrap_or(""), permission_mode, &ws, &heartbeat, &active_hours);
    fs::write(d.join("droid.toml"), toml)?;
    let persona = match persona.as_deref() {
        Some(p) => {
            let text = read_body(Some(p), true)?;
            if text.trim_start().starts_with('#') { text } else { format!("# {name}\n\n{}\n", text.trim()) }
        }
        None => config::default_persona(name),
    };
    fs::write(d.join("persona.md"), persona)?;
    fs::write(d.join("memory.md"), format!("# {name} memory\n"))?;
    let mut standing_md = config::default_standing(name);
    for line in &standing {
        standing_md += &format!("- {line}\n");
    }
    fs::write(d.join("standing.md"), standing_md)?;
    config::load(ctx, name, false)?; // validate
    println!("created droid {name} at {}", d.display());
    println!("  edit with: droid edit {name} [persona|config|standing|memory]");
    if !heartbeat.is_empty() {
        let during = if active_hours.is_empty() { String::new() } else { format!(" during {active_hours}") };
        println!("  heartbeat every {heartbeat}{during}");
    }
    daemon_hint(ctx);
    Ok(0)
}

fn absolute(p: &Path) -> PathBuf {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    p.canonicalize().unwrap_or(p)
}

fn droid_line(ctx: &Ctx, conn: &Connection, n: &str) -> Result<String> {
    let cfg = match config::load(ctx, n, false) {
        Ok(c) => c,
        Err(e) => return Ok(format!("{n:<14} {}config error{}: {e}", PAL.red, PAL.reset)),
    };
    let counts: HashMap<String, i64> = {
        let mut stmt =
            conn.prepare("SELECT status, COUNT(*) FROM tasks WHERE droid=? AND kind!='heartbeat' GROUP BY status")?;
        stmt.query_map([n], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
    };
    let running: Option<(i64, String)> = conn
        .query_row("SELECT id,kind FROM tasks WHERE droid=? AND status='running'", [n], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (state, color) = if cfg.paused() {
        ("paused".to_string(), PAL.yellow)
    } else if let Some((id, kind)) = running {
        let what = if kind == "heartbeat" { "heartbeat" } else { "working" };
        (format!("{what} #{id}"), PAL.cyan)
    } else {
        ("idle".to_string(), "")
    };
    let q: Vec<String> = ["pending", "blocked"]
        .iter()
        .filter_map(|s| counts.get(*s).filter(|c| **c > 0).map(|c| format!("{c} {s}")))
        .collect();
    let q = if q.is_empty() { "-".to_string() } else { q.join(", ") };
    let mut hb = "-".to_string();
    if cfg.heartbeat != 0 {
        let last: Option<f64> =
            conn.query_row("SELECT MAX(created_at) FROM tasks WHERE droid=? AND kind='heartbeat'", [n], |r| r.get(0))?;
        let nxt = last.unwrap_or(0.0) + cfg.heartbeat as f64;
        hb = format!("♥ {}", fmt_duration(cfg.heartbeat as f64));
        if !config::in_active_hours_now(&cfg.active_hours) {
            hb += &format!(" (off-hours, {})", cfg.active_hours);
        } else if !cfg.paused() {
            hb += &if nxt <= db::now() { " (due)".to_string() } else { format!(" (next {})", ago(nxt)) };
        }
    }
    Ok(format!("{n:<14} {color}{state:<20}{} {q:<22} {hb}", PAL.reset))
}

fn droids_header() -> String {
    format!("{}{:<14} {:<20} {:<22} HEARTBEAT{}", PAL.dim, "DROID", "STATE", "QUEUE", PAL.reset)
}

fn cmd_list(ctx: &Ctx) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let names = ctx.list_droids();
    if names.is_empty() {
        println!("no droids yet: droid new <name>");
        return Ok(0);
    }
    println!("{}", droids_header());
    for n in &names {
        println!("{}", droid_line(ctx, &conn, n)?);
    }
    Ok(0)
}

fn cmd_show(ctx: &Ctx, name: &str) -> Result<i32> {
    if let Some(id) = parse_id(name) {
        return cmd_task_show(ctx, id);
    }
    let cfg = config::load(ctx, name, true)?;
    let conn = db::connect(ctx)?;
    let spent = sum_cost(&conn, "SELECT COALESCE(SUM(cost_usd),0) FROM runs WHERE droid=?", [&cfg.name])?;
    let day = sum_cost(
        &conn,
        "SELECT COALESCE(SUM(cost_usd),0) FROM runs WHERE droid=? AND started_at>?",
        params![cfg.name, db::now() - 86400.0],
    )?;
    let (b, d, r) = (PAL.bold, PAL.dim, PAL.reset);
    let paused = if cfg.paused() { format!("  {}paused{r}", PAL.yellow) } else { String::new() };
    println!("{b}{}{r}  {d}{}{r}{paused}", cfg.name, cfg.dir.display());
    println!(
        "  model={} permissions={} budget=${}/run ${}/task  spent ${day:.2} today, ${spent:.2} total",
        if cfg.model.is_empty() { "default" } else { &cfg.model },
        cfg.permission_mode,
        num(cfg.max_budget_usd),
        num(cfg.task_budget_usd)
    );
    if cfg.heartbeat != 0 {
        let with =
            if cfg.heartbeat_model.is_empty() { String::new() } else { format!(" with {}", cfg.heartbeat_model) };
        let during = if cfg.active_hours.is_empty() { String::new() } else { format!(" during {}", cfg.active_hours) };
        println!("  heartbeat every {}{with}{during}", fmt_duration(cfg.heartbeat as f64));
    }
    println!("  workspace: {}", cfg.cwd().display());
    println!("\n{b}persona{r}\n{}", cfg.persona().trim());
    let standing = cfg.standing();
    let standing = if standing.is_empty() { format!("{d}(none){r}") } else { standing };
    println!("\n{b}standing orders{r}\n{standing}");
    println!("\n{b}memory{r}\n{}\n", cfg.memory().trim());
    cmd_tasks(ctx, Some(cfg.name.clone()), false, None, false, 20)
}

fn open_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "vi".into());
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("vi");
    Command::new(prog).args(parts).arg(path).status()?;
    Ok(())
}

/// `droid edit <id> [instructions|ledger]`. instructions.md stays read-only to droids.
fn edit_task_file(ctx: &Ctx, id: i64, what: Option<&str>) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    if t.kind == "heartbeat" {
        return die("heartbeats have no task files");
    }
    ledger::ensure_files(ctx, &t, &[])?;
    match what.unwrap_or("instructions") {
        "ledger" => open_editor(&ledger::ledger_path(ctx, id))?,
        "instructions" => {
            let path = ledger::instructions_path(ctx, id);
            // edit a writable copy, then put it back read-only
            let tmp = ledger::task_dir(ctx, id).join(".instructions.edit.md");
            fs::write(&tmp, ledger::read_instructions(ctx, id))?;
            open_editor(&tmp)?;
            let text = fs::read_to_string(&tmp)?;
            let _ = fs::remove_file(&tmp);
            ledger::write_instructions(ctx, id, &text)?;
            println!("saved {}", path.display());
        }
        w => return die(format!("a task has instructions and a ledger, not {w}")),
    }
    Ok(0)
}

fn cmd_edit(ctx: &Ctx, name: &str, what: Option<&str>) -> Result<i32> {
    if let Some(id) = parse_id(name) {
        return edit_task_file(ctx, id, what);
    }
    let what = what.unwrap_or("persona");
    if matches!(what, "instructions" | "ledger") {
        return die(format!("{what} belongs to a task: droid edit <task id> {what}"));
    }
    let cfg = config::load(ctx, name, false)?;
    let file = match what {
        "config" => "droid.toml",
        "standing" => "standing.md",
        "memory" => "memory.md",
        _ => "persona.md",
    };
    let path = cfg.dir.join(file);
    if !path.exists() {
        fs::write(&path, "")?;
    }
    open_editor(&path)?;
    if what == "config" {
        match config::load(ctx, name, true) {
            Ok(_) => println!("config ok"),
            Err(e) => {
                println!("{}config error{}: {e}\nthe daemon will skip {name} until it's fixed", PAL.red, PAL.reset);
                return Ok(1);
            }
        }
    }
    Ok(0)
}

fn cmd_rm(ctx: &Ctx, name: &str, yes: bool) -> Result<i32> {
    if name == COORDINATOR {
        return die(format!("{COORDINATOR} is built in and can't be removed (`droid pause {COORDINATOR}` stops it)"));
    }
    let cfg = config::load(ctx, name, false)?;
    let conn = db::connect(ctx)?;
    if !yes {
        if !io::stdin().is_terminal() {
            return die("pass --yes to delete a droid non-interactively");
        }
        print!("delete droid {} and cancel its tasks? [y/N] ", cfg.name);
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if answer.trim().to_lowercase() != "y" {
            return Ok(1);
        }
    }
    let n = conn.execute(
        "UPDATE tasks SET status='cancelled', updated_at=? WHERE droid=? AND status IN ('pending','running','blocked')",
        params![db::now(), cfg.name],
    )?;
    let trash = ctx.home.join("trash");
    fs::create_dir_all(&trash)?;
    let dest = trash.join(format!("{}-{}", cfg.name, db::now() as i64));
    fs::rename(&cfg.dir, &dest)?;
    println!("removed {} ({n} task(s) cancelled); files moved to {}", cfg.name, dest.display());
    Ok(0)
}

fn cmd_pause(ctx: &Ctx, names: &[String], pause: bool) -> Result<i32> {
    for name in names {
        actions::set_paused(ctx, name, pause)?;
        if pause {
            println!("{name} paused (a run in progress finishes; nothing new starts)");
        } else {
            println!("{name} resumed");
        }
    }
    Ok(0)
}

fn cmd_standing(ctx: &Ctx, name: &str, order: &[String]) -> Result<i32> {
    let cfg = config::load(ctx, name, false)?;
    let path = cfg.dir.join("standing.md");
    if !path.exists() {
        fs::write(&path, config::default_standing(&cfg.name))?;
    }
    if !order.is_empty() {
        let text = fs::read_to_string(&path)?;
        fs::write(&path, format!("{}\n- {}\n", text.trim_end_matches('\n'), order.join(" ")))?;
        println!("added standing order for {}", cfg.name);
    } else {
        let s = cfg.standing();
        if s.is_empty() {
            println!("(no standing orders: droid standing {} \"...\")", cfg.name);
        } else {
            println!("{s}");
        }
    }
    if cfg.heartbeat == 0 {
        println!(
            "{}heartbeat is off for {n}, so standing orders are only context for its tasks. \
                  Set heartbeat = \"30m\" via `droid edit {n} config`.{}",
            PAL.dim,
            PAL.reset,
            n = cfg.name
        );
    }
    Ok(0)
}

fn cmd_heartbeat(ctx: &Ctx, name: &str, wait: bool) -> Result<i32> {
    let cfg = config::load(ctx, name, false)?;
    let conn = db::connect(ctx)?;
    let open: Option<i64> = conn
        .query_row(
            "SELECT id FROM tasks WHERE droid=? AND kind='heartbeat' AND status IN ('pending','running')",
            [&cfg.name],
            |r| r.get(0),
        )
        .optional()?;
    let tid = match open {
        Some(id) => id,
        None => daemon::enqueue_heartbeat(&conn, &cfg.name)?,
    };
    println!("#{tid} heartbeat for {}{}", cfg.name, if open.is_some() { " (already queued)" } else { "" });
    daemon_hint(ctx);
    if wait {
        return follow_task(&conn, tid, false);
    }
    Ok(0)
}

// ---- tasks ---------------------------------------------------------------------------

fn cmd_give(ctx: &Ctx, o: &TaskOpts, goal: bool, quiet: bool) -> Result<i32> {
    if !goal {
        config::load(ctx, &o.droid, false)?;
    }
    let body = read_body(o.body.as_deref(), true)?;
    let g = actions::give(
        ctx,
        &actions::GiveOpts {
            droid: o.droid.clone(),
            title: o.title.clone(),
            body,
            after: o.after.clone(),
            at: o.at.clone(),
            every: o.every.clone(),
            priority: o.priority,
            max_iterations: o.max_iterations,
            budget: o.budget,
        },
        goal,
    )?;
    let tid = g.id;
    let conn = db::connect(ctx)?;
    if quiet {
        return wait_quiet(&conn, tid);
    }
    let kind = if goal { "goal" } else { "task" };
    let o = &TaskOpts { droid: if goal { COORDINATOR.into() } else { o.droid.clone() }, ..o.clone() };
    let when = if g.start > db::now() + 1.0 { format!(", starts {}", ago(g.start)) } else { String::new() };
    let rep = g.every.map_or(String::new(), |e| format!(", every {}", fmt_duration(e as f64)));
    println!("#{tid} {kind} for {}{when}{rep}: {}", o.droid, o.title);
    if g.droid_paused {
        println!("  {}{} is paused{}: `droid resume {}`", PAL.yellow, o.droid, PAL.reset, o.droid);
    }
    daemon_hint(ctx);
    if o.wait {
        return follow_task(&conn, tid, false);
    }
    Ok(0)
}

fn run_busy(conn: &Connection, tid: i64) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM runs WHERE task_id=? AND status='running'", [tid], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Wait for a task to settle, then print just its result.
fn wait_quiet(conn: &Connection, tid: i64) -> Result<i32> {
    watch_interrupt();
    let t = loop {
        let t = task_or_die(conn, tid)?;
        if t.status != "pending" && t.status != "running" && !run_busy(conn, tid)? {
            break t;
        }
        if !nap(Duration::from_secs(1)) {
            eprintln!("\n(still running as #{tid}: droid logs {tid} -f)");
            return Ok(130);
        }
    };
    if t.status == "done" {
        println!("{}", t.result_str().trim());
        return Ok(0);
    }
    eprintln!("#{tid} {}: {}", t.status, t.result_str().trim());
    if t.status == "blocked" {
        eprintln!("reply with: droid msg {tid} \"...\"");
    }
    Ok(1)
}

fn cmd_tasks(
    ctx: &Ctx,
    droid: Option<String>,
    all: bool,
    status: Option<String>,
    heartbeats: bool,
    limit: i64,
) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let mut clauses: Vec<String> = vec![];
    let mut vals: Vec<Value> = vec![];
    let droid = droid.or_else(|| if me(ctx) != "operator" { ctx.droid_name.clone() } else { None });
    if let Some(d) = droid {
        clauses.push("droid=?".into());
        vals.push(d.into());
    }
    if let Some(s) = status {
        clauses.push("status=?".into());
        vals.push(s.into());
    } else if !all {
        clauses.push("status IN ('pending','running','blocked')".into());
    }
    if !heartbeats {
        clauses.push("(kind!='heartbeat' OR status='running')".into());
    }
    let mut sql = "SELECT * FROM tasks".to_string();
    if !clauses.is_empty() {
        sql += &format!(" WHERE {}", clauses.join(" AND "));
    }
    sql += " ORDER BY id DESC LIMIT ?";
    vals.push(limit.into());
    let rows = db::query_tasks(&conn, &sql, params_from_iter(vals))?;
    if rows.is_empty() {
        println!("no tasks{}", if all { "" } else { " (--all includes finished ones)" });
        return Ok(0);
    }
    println!(
        "{}{:<6}{:<13}{:<6}{:<10}{:<7}{:<8}{:<13}TITLE{}",
        PAL.dim, "ID", "DROID", "KIND", "STATUS", "ITER", "COST", "WHEN", PAL.reset
    );
    let now = db::now();
    for t in rows.iter().rev() {
        let st = t.status.as_str();
        let when = if st == "pending" && t.not_before > now {
            ago(t.not_before)
        } else if st == "running" {
            let started: Option<f64> = conn
                .query_row("SELECT started_at FROM runs WHERE task_id=? AND status='running'", [t.id], |r| r.get(0))
                .optional()?;
            started.map_or(String::new(), |s| format!("for {}", fmt_duration(now - s)))
        } else if st != "pending" {
            ago(t.updated_at)
        } else {
            String::new()
        };
        let mut kind = if t.kind == "heartbeat" { "♥".to_string() } else { t.kind.clone() };
        if t.is_recurring() {
            kind += "↻";
        }
        let it = match t.max_iterations {
            Some(m) if m != 0 => format!("{}/{m}", t.iterations),
            _ => t.iterations.to_string(),
        };
        let cost = format!("{:.2}", t.cost_usd);
        println!(
            "{:<6}{:<13}{:<6}{} {it:<7}${cost:<7}{when:<13}{}",
            format!("#{}", t.id),
            t.droid,
            kind,
            status_col(st),
            head(&t.title, 70)
        );
    }
    Ok(0)
}

fn cmd_task_show(ctx: &Ctx, id: i64) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let t = task_or_die(&conn, id)?;
    let (b, d, r) = (PAL.bold, PAL.dim, PAL.reset);
    println!("{b}#{} {}{r}", t.id, t.title);
    let mut meta = vec![
        format!("droid={}", t.droid),
        format!("kind={}", t.kind),
        format!("status={}{}{r}", status_color(&t.status), t.status),
        match t.max_iterations {
            Some(m) if m != 0 => format!("iterations={}/{m}", t.iterations),
            _ => format!("iterations={}", t.iterations),
        },
        format!("cost=${:.2}", t.cost_usd),
        format!("by={}", t.created_by),
    ];
    if let Some(budget) = t.budget_usd {
        meta.push(format!("budget=${budget:.2}"));
    }
    if let Some(every) = t.every_s.filter(|e| *e != 0) {
        meta.push(format!("every={}", fmt_duration(every as f64)));
    }
    if t.status == "pending" && t.not_before > db::now() {
        meta.push(format!("next run {}", ago(t.not_before)));
    }
    if let Some(p) = t.parent_id {
        meta.push(format!("parent=#{p}"));
    }
    let kids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM tasks WHERE parent_id=?")?;
        stmt.query_map([t.id], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    if !kids.is_empty() {
        meta.push(format!("children={}", kids.iter().map(|k| format!("#{k}")).collect::<Vec<_>>().join(",")));
    }
    println!("  {}", meta.join(" "));
    if let Some(sid) = &t.session_id
        && let Ok(cfg) = config::load(ctx, &t.droid, false)
    {
        println!("  {d}last session {sid} · open it: cd {} && claude --resume {sid}{r}", cfg.cwd().display());
    }
    if !t.body.is_empty() {
        println!("\n{}", t.body.trim());
    }
    if t.kind != "heartbeat" {
        let ip = ledger::instructions_path(ctx, t.id);
        let lp = ledger::ledger_path(ctx, t.id);
        if ip.exists() || lp.exists() {
            println!("\n{b}files{r}  {d}(droid edit {} [instructions|ledger]){r}", t.id);
            println!("  {}\n  {}", ip.display(), lp.display());
        }
        let rm = Roadmap::parse(&ledger::read_ledger(ctx, t.id));
        if !rm.is_empty() {
            println!("\n{b}roadmap{r}  {}/{} done", rm.done_count(), rm.items.len());
            for it in &rm.items {
                let mark = if it.done { format!("{}✔{r}", PAL.green) } else { "·".into() };
                println!("  {mark} {}", it.text);
            }
        }
    }
    let ns = db::notes(&conn, t.id, 1000)?;
    let pending = db::pending_messages(&conn, t.id)?;
    if !ns.is_empty() || !pending.is_empty() {
        println!("\n{b}notes{r}");
        for n in &ns {
            println!("  {d}{} {:<9}{r} {}", prompts::fmt_local(n.created_at, "%m-%d %H:%M"), n.author, n.body);
        }
        for m in &pending {
            println!("  {d}(queued)       {r} {}", m.body);
        }
    }
    let rs = db::runs_for(&conn, t.id)?;
    if !rs.is_empty() {
        println!("\n{b}runs{r}");
        if rs.len() > 10 {
            println!("  {d}… {} earlier{r}", rs.len() - 10);
        }
        for run in &rs[rs.len().saturating_sub(10)..] {
            let dur = run.ended_at.unwrap_or_else(db::now) - run.started_at;
            let summary = squash(run.summary.as_deref().unwrap_or(""));
            println!(
                "  run {:<5} it {:<3} {:<7} {:>4} ${:.3}  {d}{}{r}",
                run.id,
                run.iteration,
                run.status,
                fmt_duration(dur),
                run.cost_usd,
                head(&summary, 90)
            );
        }
    }
    if let Some(res) = t.result.as_deref().filter(|r| !r.is_empty()) {
        println!("\n{b}result{r}\n{}", res.trim());
    }
    Ok(0)
}

/// Operator -> task. Reopens finished/blocked tasks so the droid acts on it.
fn cmd_msg(ctx: &Ctx, id: i64, text: &[String], no_wake: bool) -> Result<i32> {
    let body = read_body(Some(&text.join(" ")), false)?;
    let m = actions::msg(ctx, id, &body, no_wake)?;
    let state = match m.state {
        actions::MsgState::Running => "it will see this on its next run".to_string(),
        actions::MsgState::Queued => "queued for its next run".to_string(),
        actions::MsgState::Reopened(from) => format!("reopened from {from}"),
        actions::MsgState::Woken => "woken up".to_string(),
    };
    println!("message added to #{} ({}: {state})", m.id, m.droid);
    daemon_hint(ctx);
    Ok(0)
}

fn cmd_cancel(ctx: &Ctx, ids: &[i64]) -> Result<i32> {
    for &tid in ids {
        match actions::cancel(ctx, tid, None)? {
            actions::Cancelled::Already(st) => println!("#{tid} already {st}"),
            actions::Cancelled::Cancelled { was_running } => {
                println!("#{tid} cancelled{}", if was_running { " (stopping its run)" } else { "" });
            }
        }
    }
    Ok(0)
}

// ---- droid-side reporting --------------------------------------------------------------

fn report(
    ctx: &Ctx,
    task: Option<i64>,
    status: Option<&str>,
    label: &str,
    result: bool,
    text: Option<String>,
    extra: Upd,
) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let tid = current_task(ctx, task)?;
    let t = task_or_die(&conn, tid)?;
    let text = read_body(text.as_deref(), false)?;
    if status.is_none() && text.is_empty() {
        return die("nothing to note");
    }
    let cancelled = || die(format!("task #{tid} was cancelled by the operator; stop working on it"));
    if t.status == "cancelled" {
        return cancelled();
    }
    // A worker's done/block/fail on a goal is a report to the coordinator, not a verdict:
    // the goal goes back to it when this run ends.
    let who = me(ctx);
    let worker = t.kind == "goal" && who != COORDINATOR && who != "operator" && t.status == "running";
    if worker && let Some(st @ ("done" | "blocked" | "failed")) = status {
        let upd = Upd { handoff: Some(Some(COORDINATOR.into())), ..Default::default() };
        if db::update_task_where(&conn, tid, &upd, "AND status!='cancelled'")? == 0 {
            return cancelled();
        }
        let text = if text.is_empty() { label.to_string() } else { format!("{label}: {text}") };
        db::add_note(&conn, tid, &who, &text)?;
        println!("#{tid}: {st} reported to the {COORDINATOR}; it takes over when this run ends");
        return Ok(0);
    }
    if let Some(status) = status {
        let mut upd = Upd { status: Some(status.into()), ..extra };
        if result {
            upd.result = Some(Some(text.clone()).filter(|t| !t.is_empty()));
        }
        // don't overwrite a cancel that lands between the check above and this write
        if db::update_task_where(&conn, tid, &upd, "AND status!='cancelled'")? == 0 {
            return cancelled();
        }
    }
    if !text.is_empty() {
        let body = if label.is_empty() { text } else { format!("{label}: {text}") };
        db::add_note(&conn, tid, &me(ctx), &body)?;
    }
    println!("#{tid}: {}", if label.is_empty() { "noted" } else { label });
    Ok(0)
}

// ---- logs ------------------------------------------------------------------------------

fn render_run(conn: &Connection, run: &Run, full: bool) -> Result<()> {
    let (d, r) = (PAL.dim, PAL.reset);
    let Some(log_path) = &run.log_path else {
        println!("{d}run {}: log pruned{r}", run.id);
        return Ok(());
    };
    let p = PathBuf::from(log_path);
    for _ in 0..20 {
        if p.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    if !p.exists() {
        println!("{d}run {}: log missing{r}", run.id);
        return Ok(());
    }
    let finished = || {
        conn.query_row("SELECT status FROM runs WHERE id=?", [run.id], |r| r.get::<_, String>(0))
            .optional()
            .map_or(true, |s| s.is_none_or(|s| s != "running"))
    };
    render::render_file(&p, full, run.status == "running", &finished)?;
    Ok(())
}

fn follow_task(conn: &Connection, tid: i64, full: bool) -> Result<i32> {
    watch_interrupt();
    let (b, d, r) = (PAL.bold, PAL.dim, PAL.reset);
    let t = task_or_die(conn, tid)?;
    let rs = db::runs_for(conn, tid)?;
    let mut seen: std::collections::HashSet<i64> = rs.iter().filter(|r| r.status != "running").map(|r| r.id).collect();
    if let Some(last) = rs.last()
        && t.status != "pending"
        && t.status != "running"
        && !rs.iter().any(|r| r.status == "running")
    {
        seen.remove(&last.id); // finished task: show its last run, then exit
    }
    let mut announced = 0.0;
    loop {
        for run in db::runs_for(conn, tid)? {
            if seen.insert(run.id) {
                render_run(conn, &run, full)?;
            }
        }
        if interrupted() {
            return Ok(0);
        }
        let cur = task_or_die(conn, tid)?;
        if cur.status != "pending" && cur.status != "running" && !run_busy(conn, tid)? {
            let res = cur.result_str().trim();
            let tail = if res.is_empty() { String::new() } else { format!(": {}", head(res, 800)) };
            println!("{b}#{} is {}{r}{tail}", cur.id, cur.status);
            if cur.status == "blocked" {
                println!("{d}reply with: droid msg {tid} \"...\"{r}");
            }
            return Ok(if cur.status == "done" { 0 } else { 1 });
        }
        if cur.status == "pending" && cur.not_before > db::now() + 5.0 && cur.not_before != announced {
            announced = cur.not_before;
            println!("{d}next run {}… (Ctrl-C to stop watching){r}", ago(cur.not_before));
        }
        if !nap(Duration::from_secs(1)) {
            return Ok(0);
        }
    }
}

fn follow_droid(conn: &Connection, droid: &str, full: bool) -> Result<i32> {
    watch_interrupt();
    let mut seen: std::collections::HashSet<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM runs WHERE droid=? AND status!='running'")?;
        stmt.query_map([droid], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    println!("{}following {droid} (Ctrl-C to stop){}", PAL.dim, PAL.reset);
    loop {
        for run in db::query_runs(conn, "SELECT * FROM runs WHERE droid=? ORDER BY id", [droid])? {
            if !seen.insert(run.id) {
                continue;
            }
            let title = db::get_task(conn, run.task_id)?.map(|t| t.title).unwrap_or_default();
            println!("{}{droid} · #{} {title}{}", PAL.bold, run.task_id, PAL.reset);
            render_run(conn, &run, full)?;
        }
        if !nap(Duration::from_secs(1)) {
            return Ok(0);
        }
    }
}

fn cmd_logs(ctx: &Ctx, target: &str, follow: bool, all_runs: bool, run: Option<i64>, full: bool) -> Result<i32> {
    let conn = db::connect(ctx)?;
    let rs = if let Some(tid) = parse_id(target) {
        task_or_die(&conn, tid)?;
        if follow {
            return follow_task(&conn, tid, full);
        }
        let mut rs = db::runs_for(&conn, tid)?;
        if let Some(run) = run {
            rs.retain(|r| r.id == run);
        } else if !all_runs {
            rs = rs.split_off(rs.len().saturating_sub(1));
        }
        rs
    } else {
        config::load(ctx, target, false)?;
        if follow {
            return follow_droid(&conn, target, full);
        }
        let mut rs = db::query_runs(
            &conn,
            "SELECT * FROM runs WHERE droid=? ORDER BY id DESC LIMIT ?",
            params![target, if all_runs { 20 } else { 1 }],
        )?;
        rs.reverse();
        rs
    };
    if rs.is_empty() {
        println!("no runs yet");
    }
    for r in &rs {
        render_run(&conn, r, full)?;
    }
    Ok(0)
}

// ---- status / chat / doctor / daemon ------------------------------------------------------

fn cmd_status(ctx: &Ctx) -> Result<i32> {
    let (b, d, r) = (PAL.bold, PAL.dim, PAL.reset);
    let pid = daemon::running_pid(ctx);
    let svc = if daemon::service_installed() { " (launchd)" } else { "" };
    let state = match pid {
        Some(pid) => format!("{}running{r} pid {pid}{svc}", PAL.green),
        None => format!("{}stopped{r}{svc}", PAL.red),
    };
    let conn = db::connect(ctx)?;
    let day = sum_cost(&conn, "SELECT COALESCE(SUM(cost_usd),0) FROM runs WHERE started_at>?", [db::now() - 86400.0])?;
    println!("daemon {state} · spent ${day:.2} in the last 24h · {d}{}{r}", ctx.home.display());
    let names = ctx.list_droids();
    if !names.is_empty() {
        println!("\n{}", droids_header());
        for n in &names {
            println!("{}", droid_line(ctx, &conn, n)?);
        }
    }
    let blocked = db::query_tasks(&conn, "SELECT * FROM tasks WHERE status='blocked' ORDER BY id", [])?;
    if !blocked.is_empty() {
        println!("\n{b}needs you{r}");
        for t in &blocked {
            let why = squash(t.result_str());
            println!(
                "  #{:<4} {:<12} {}\n        {}{}{r}  {d}→ droid msg {} \"...\"{r}",
                t.id,
                t.droid,
                head(&t.title, 50),
                PAL.yellow,
                head(&why, 110),
                t.id
            );
        }
    }
    let recent = db::query_tasks(
        &conn,
        "SELECT * FROM tasks WHERE status IN ('done','failed') AND kind!='heartbeat'
         AND updated_at>? ORDER BY updated_at DESC LIMIT 8",
        [db::now() - 86400.0],
    )?;
    if !recent.is_empty() {
        println!("\n{b}finished (24h){r}");
        for t in &recent {
            let res = squash(t.result_str());
            println!(
                "  #{:<4} {:<12} {} {:<9} {}  {d}{}{r}",
                t.id,
                t.droid,
                status_col(&t.status),
                ago(t.updated_at),
                head(&t.title, 40),
                head(&res, 80)
            );
        }
    }
    if pid.is_none() {
        println!("\n{d}start the scheduler with `droid daemon start` (or `droid daemon install`){r}");
    }
    Ok(0)
}

fn cmd_chat(ctx: &Ctx, name: &str, resume: Option<String>, mut claude_args: Vec<String>) -> Result<i32> {
    let cfg = config::load(ctx, name, false)?;
    fs::create_dir_all(cfg.cwd())?;
    let Some(claude) = ctx.which("claude") else {
        return die("claude not found on PATH");
    };
    let mut cmd = Command::new(&claude);
    cmd.arg("--append-system-prompt").arg(prompts::system_prompt(&cfg, true)).args([
        "--allowedTools",
        runner::DROID_TOOL,
        "-n",
        &format!("droid:{}", cfg.name),
    ]);
    if !cfg.model.is_empty() {
        cmd.args(["--model", &cfg.model]);
    }
    let dir = cfg.dir.to_string_lossy().into_owned();
    for d in std::iter::once(&dir).chain(&cfg.add_dirs) {
        cmd.arg("--add-dir").arg(expand_tilde(d));
    }
    if let Some(s) = resume {
        cmd.args(["--resume", &s]);
    }
    if claude_args.first().map(String::as_str) == Some("--") {
        claude_args.remove(0);
    }
    cmd.args(claude_args).current_dir(cfg.cwd()).env_clear().envs(runner::chat_env(ctx, &cfg));
    Err(cmd.exec().into())
}

fn cmd_doctor(ctx: &Ctx) -> Result<i32> {
    let mut ok = true;
    let mut check = |cond: bool, label: &str, hint: &str| {
        ok &= cond;
        let mark = if cond { format!("{}✔{}", PAL.green, PAL.reset) } else { format!("{}✘{}", PAL.red, PAL.reset) };
        let hint = if !hint.is_empty() && !cond { format!("  {}{hint}{}", PAL.dim, PAL.reset) } else { String::new() };
        println!("{mark} {label}{hint}");
    };
    let claude = ctx.which("claude");
    let shown = claude.as_ref().map_or("missing".into(), |c| c.display().to_string());
    check(claude.is_some(), &format!("claude on PATH ({shown})"), "install Claude Code");
    if let Some(claude) = &claude {
        let v = Command::new(claude).arg("--version").output();
        let (vok, vout) = match &v {
            Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_string()),
            Err(e) => (false, e.to_string()),
        };
        check(vok, &format!("claude version: {vout}"), "");
        let logged_in = match Command::new(claude).args(["auth", "status"]).output() {
            Ok(o) => match serde_json::from_slice::<serde_json::Value>(&o.stdout) {
                Ok(j) => j.get("loggedIn").and_then(serde_json::Value::as_bool).unwrap_or(false),
                Err(_) => o.status.success(),
            },
            Err(_) => false,
        };
        check(logged_in, "claude is logged in", "run `claude auth login`");
    }
    let shim = ctx.install_shim()?;
    let (sok, serr) = match Command::new(&shim).arg("--version").output() {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => (false, e.to_string()),
    };
    check(sok, &format!("droid shim works ({})", shim.display()), head(&serr, 200));
    match db::connect(ctx).and_then(|c| Ok(c.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, i64>(0))?)) {
        Ok(_) => check(true, &format!("database ok ({})", ctx.db_path().display()), ""),
        Err(e) => check(false, "database", &e.to_string()),
    }
    match config::load_global(ctx) {
        Ok(_) => check(true, "global config ok", ""),
        Err(e) => check(false, "global config", &e.0),
    }
    let pid = daemon::running_pid(ctx);
    let label = pid.map_or("daemon running".to_string(), |p| format!("daemon running (pid {p})"));
    check(pid.is_some(), &label, "droid daemon start");
    for n in ctx.list_droids() {
        match config::load(ctx, &n, true) {
            Ok(cfg) => check(
                cfg.cwd().exists() || cfg.workspace.is_empty(),
                &format!("droid {n}"),
                &format!("workspace {} does not exist", cfg.cwd().display()),
            ),
            Err(e) => check(false, &format!("droid {n}"), &e.0),
        }
    }
    // informational: the UI is optional, so this never fails the check
    let ui_note = match std::net::TcpListener::bind(("127.0.0.1", 7878)) {
        Ok(_) => "ui: `droid ui` will serve on http://127.0.0.1:7878 (port is free)".to_string(),
        Err(e) => format!("ui: port 7878 is not available ({e}); use `droid ui --port N`"),
    };
    println!("{}· {ui_note}{}", PAL.dim, PAL.reset);
    Ok(if ok { 0 } else { 1 })
}

fn cmd_prune(ctx: &Ctx, older: Option<String>) -> Result<i32> {
    let retention = match older {
        Some(o) => config::parse_duration(&o)?,
        None => config::load_global(ctx)?.retention,
    };
    let (hb, files) = daemon::prune(&db::connect(ctx)?, retention)?;
    println!("pruned {hb} heartbeat(s) and {files} log file(s) older than {}", fmt_duration(retention as f64));
    Ok(0)
}

fn cmd_daemon(ctx: &Ctx, action: &str, max_concurrent: Option<usize>, verbose: bool) -> Result<i32> {
    let stop_timeout = Duration::from_secs(45);
    match action {
        "run" => daemon::run_foreground(ctx, max_concurrent, verbose),
        "start" => daemon::start_background(ctx, max_concurrent),
        "stop" => Ok(daemon::stop(ctx, stop_timeout)),
        "restart" => {
            daemon::stop(ctx, stop_timeout);
            daemon::start_background(ctx, max_concurrent)
        }
        "install" => daemon::install_service(ctx, max_concurrent),
        "uninstall" => daemon::uninstall_service(),
        "log" => Err(daemon::tail_log(ctx).into()),
        _ => {
            let pid = daemon::running_pid(ctx);
            match pid {
                Some(pid) => println!("running (pid {pid})"),
                None => println!("stopped"),
            }
            Ok(if pid.is_some() { 0 } else { 3 })
        }
    }
}
