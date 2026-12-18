//! Executes one run of a task: a single headless `claude -p` invocation.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::config::{self, DroidConfig, fmt_duration};
use crate::db::{self, Task, Upd};
use crate::ledger::{self, COORDINATOR, Roadmap};
use crate::notify;
use crate::paths::{Ctx, expand_tilde};
use crate::prompts;
use crate::text::{head, tail};

const TARGET: &str = "droids.runner";

pub const DROID_TOOL: &str = "Bash(droid *)";
/// Environment set by a parent Claude Code session that would confuse a child.
const STRIP_ENV: &[&str] =
    &["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_SSE_PORT", "DROID_TASK_ID", "DROID_RUN_ID", "DROID_ACTOR"];
// Matched only against claude's own stderr / API error text, never the droid's prose.
static RATE_LIMITED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)rate_limit_error|rate limit(ed)? exceeded|usage limit reached|overloaded_error|API Error: (429|529)",
    )
    .unwrap()
});
static NETWORK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)ECONNRESET|ETIMEDOUT|ENOTFOUND|ECONNREFUSED|socket hang up|fetch failed|API Error: 5\d\d|Connection error",
    )
    .unwrap()
});
pub const TRANSIENT_BACKOFF: f64 = 900.0;
pub const MAX_TRANSIENT_RETRIES: i64 = 8;
pub const MIN_RUN_BUDGET: f64 = 0.05;

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub ok: bool,
    /// cancel | timeout | shutdown
    pub killed: Option<String>,
    pub result: String,
    pub cost: f64,
    pub turns: Option<i64>,
    pub session_id: Option<String>,
    pub error: String,
    /// set for transient failures
    pub retry_at: Option<f64>,
    /// transient failure that affects the whole account
    pub rate_limited: bool,
}

impl Outcome {
    pub fn ok(result: &str) -> Self {
        Outcome { ok: true, result: result.into(), ..Default::default() }
    }
}

pub fn task_budget(cfg: &DroidConfig, task: &Task) -> f64 {
    task.budget_usd.unwrap_or(cfg.task_budget_usd)
}

pub fn run_budget(cfg: &DroidConfig, task: Option<&Task>, heartbeat: bool) -> f64 {
    if heartbeat {
        return cfg.heartbeat_budget_usd;
    }
    let mut budget = cfg.max_budget_usd;
    if let Some(task) = task {
        let remaining = (task_budget(cfg, task) - task.cost_usd).max(MIN_RUN_BUDGET);
        budget = if budget != 0.0 { budget.min(remaining) } else { remaining };
    }
    budget
}

/// A Claude Code permission rule path for an absolute filesystem path (`//abs/path`).
fn rule_path(p: &Path) -> String {
    format!("/{}", p.display())
}

/// Every run is a fresh session: there is no `--resume`. The task's files are its memory.
pub fn build_command(ctx: &Ctx, cfg: &DroidConfig, prompt: &str, heartbeat: bool, task: Option<&Task>) -> Vec<String> {
    let claude = ctx.which("claude").map_or("claude".into(), |p| p.to_string_lossy().into_owned());
    let mut allowed = vec![DROID_TOOL.to_string()];
    allowed.extend(cfg.allowed_tools.iter().cloned());
    let mut denied = cfg.disallowed_tools.clone();
    let mut dirs = vec![cfg.dir.to_string_lossy().into_owned()];
    if let Some(t) = task.filter(|t| t.kind != "heartbeat") {
        // the ledger is the droid's to edit; instructions.md is the operator's (also mode 0444)
        allowed.push(format!("Edit({})", rule_path(&ledger::ledger_path(ctx, t.id))));
        denied.push(format!("Edit({})", rule_path(&ledger::instructions_path(ctx, t.id))));
        dirs.push(ledger::task_dir(ctx, t.id).to_string_lossy().into_owned());
    }
    let mut cmd: Vec<String> = vec![
        claude,
        "-p".into(),
        prompt.into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--permission-mode".into(),
        cfg.permission_mode.clone(),
        "--append-system-prompt".into(),
        prompts::system_prompt(cfg, false),
        "--allowedTools".into(),
        allowed.join(","),
    ];
    let model = if heartbeat && !cfg.heartbeat_model.is_empty() { &cfg.heartbeat_model } else { &cfg.model };
    if !model.is_empty() {
        cmd.extend(["--model".into(), model.clone()]);
    }
    if !cfg.effort.is_empty() {
        cmd.extend(["--effort".into(), cfg.effort.clone()]);
    }
    let budget = run_budget(cfg, task, heartbeat);
    if budget != 0.0 {
        cmd.extend(["--max-budget-usd".into(), format!("{budget:.2}")]);
    }
    if !denied.is_empty() {
        cmd.extend(["--disallowedTools".into(), denied.join(",")]);
    }
    for d in dirs.iter().chain(&cfg.add_dirs) {
        cmd.extend(["--add-dir".into(), expand_tilde(d).to_string_lossy().into_owned()]);
    }
    cmd.extend(cfg.extra_args.iter().cloned());
    cmd
}

pub fn build_env(
    ctx: &Ctx,
    cfg: &DroidConfig,
    task_id: Option<i64>,
    run_id: Option<i64>,
) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> =
        std::env::vars_os().filter(|(k, _)| !STRIP_ENV.iter().any(|s| k == s)).collect();
    let mut path = ctx.bin_dir().into_os_string();
    path.push(":");
    path.push(&ctx.path);
    env.insert("PATH".into(), path);
    env.insert("DROIDS_HOME".into(), ctx.home.clone().into_os_string());
    env.insert("DROID_NAME".into(), cfg.name.clone().into());
    if let Some(t) = task_id {
        env.insert("DROID_TASK_ID".into(), t.to_string().into());
    }
    if let Some(r) = run_id {
        env.insert("DROID_RUN_ID".into(), r.to_string().into());
    }
    for (k, v) in &cfg.env {
        env.insert(k.into(), v.into());
    }
    env
}

/// Run a claimed task once. Returns None when the task was paused before starting.
pub fn execute(ctx: &Ctx, conn: &Connection, task: &Task, shutdown: &AtomicBool) -> Result<Option<Outcome>> {
    let cfg = config::load(ctx, &task.droid, false)?;
    fs::create_dir_all(cfg.cwd())?;
    let runs_dir = cfg.dir.join("runs");
    fs::create_dir_all(&runs_dir)?;
    let heartbeat = task.kind == "heartbeat";

    let budget = task_budget(&cfg, task);
    if !heartbeat && task.cost_usd >= budget {
        pause(ctx, conn, task, &format!("task budget ${budget:.2} exhausted"))?;
        return Ok(None);
    }
    if let Some(cap) = task.max_iterations.filter(|c| *c != 0)
        && !heartbeat
        && task.iterations >= cap
    {
        pause(ctx, conn, task, &format!("iteration cap ({cap}) reached"))?;
        return Ok(None);
    }

    let before = if heartbeat {
        None
    } else {
        let earlier = db::notes(conn, task.id, 1000)?
            .into_iter()
            .filter(|n| n.author == "operator")
            .map(|n| (n.created_at, n.body))
            .collect::<Vec<_>>();
        ledger::ensure_files(ctx, task, &earlier)?;
        Some(ledger::read_ledger(ctx, task.id))
    };
    let iteration = task.iterations + 1;
    let log_path = runs_dir.join(format!("{:05}-{iteration:03}-{}.jsonl", task.id, db::now() as i64));
    let run_id = db::start_run(conn, task.id, &cfg.name, iteration, &log_path.to_string_lossy())?;
    let prompt = prompts::run_prompt(ctx, conn, task, &cfg)?;
    let cmd = build_command(ctx, &cfg, &prompt, heartbeat, Some(task));

    log::info!(target: TARGET, "run {run_id}: droid={} task=#{} ({}) iter={iteration}", cfg.name, task.id, task.kind);
    let out = spawn(ctx, conn, &cmd, &prompt, &cfg, task.id, run_id, &log_path, shutdown)?;
    finalize(ctx, conn, &cfg, task.id, run_id, &out, before.as_deref())?;
    Ok(Some(out))
}

fn pause(ctx: &Ctx, conn: &Connection, task: &Task, reason: &str) -> Result<()> {
    db::update_task(conn, task.id, &Upd { result: Some(Some(reason.into())), ..Upd::status("blocked") })?;
    db::add_note(
        conn,
        task.id,
        "runtime",
        &format!("Paused: {reason}. `droid msg {} ...` extends it and continues.", task.id),
    )?;
    notify_task(ctx, task, "blocked", reason);
    Ok(())
}

#[derive(Default)]
struct Stream {
    ok: bool,
    result: String,
    cost: f64,
    turns: Option<i64>,
    session_id: Option<String>,
    error: String,
    rate_limit: serde_json::Map<String, Value>,
}

fn read_stream(stdout: impl std::io::Read, mut logf: File, state: &Mutex<Stream>) {
    let mut rd = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match rd.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let _ = logf.write_all(&buf);
        let _ = logf.flush();
        let Ok(ev) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        let mut st = state.lock().unwrap();
        if let Some(sid) = ev.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            st.session_id = Some(sid.into());
        }
        match ev.get("type").and_then(Value::as_str) {
            Some("rate_limit_event") => {
                if let Some(info) = ev.get("rate_limit_info").and_then(Value::as_object) {
                    st.rate_limit.extend(info.clone());
                }
            }
            Some("result") => {
                let is_error = ev.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let subtype = ev.get("subtype").and_then(Value::as_str).unwrap_or("");
                st.ok = !is_error && subtype == "success";
                st.result = ev.get("result").and_then(Value::as_str).unwrap_or("").into();
                st.cost = ev.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
                st.turns = ev.get("num_turns").and_then(Value::as_i64);
                if !st.ok {
                    st.error = if !st.result.is_empty() {
                        st.result.clone()
                    } else if !subtype.is_empty() {
                        subtype.into()
                    } else {
                        "error".into()
                    };
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn(
    ctx: &Ctx,
    conn: &Connection,
    cmd: &[String],
    prompt: &str,
    cfg: &DroidConfig,
    task_id: i64,
    run_id: i64,
    log_path: &Path,
    shutdown: &AtomicBool,
) -> Result<Outcome> {
    let mut out = Outcome::default();
    let stderr_path = log_path.with_extension("stderr");
    let mut logf = File::create(log_path)?;
    let errf = File::create(&stderr_path)?;
    let header = json!({"type": "droids_run", "run_id": run_id, "task_id": task_id,
                        "prompt": prompt, "ts": db::now()});
    writeln!(logf, "{header}")?;

    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .current_dir(cfg.cwd())
        .env_clear()
        .envs(build_env(ctx, cfg, Some(task_id), Some(run_id)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errf);
    // SAFETY: setsid is async-signal-safe; it puts claude in its own session and
    // process group so it can be signalled as a unit.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            out.error = format!("could not start claude: {e}");
            return Ok(out);
        }
    };
    let pid = child.id();
    db::set_run_pid(conn, run_id, pid)?;

    let state = Arc::new(Mutex::new(Stream::default()));
    let stdout = child.stdout.take().expect("piped stdout");
    let reader = {
        let state = Arc::clone(&state);
        thread::spawn(move || read_stream(stdout, logf, &state))
    };

    // Watchdog: stop the run on shutdown, timeout or cancel.
    let deadline = Instant::now() + Duration::from_secs(cfg.run_timeout.max(0) as u64);
    let mut next_check = Instant::now();
    while !reader.is_finished() {
        let killed = if shutdown.load(Ordering::SeqCst) {
            Some("shutdown")
        } else if Instant::now() > deadline {
            Some("timeout")
        } else if Instant::now() >= next_check {
            next_check = Instant::now() + Duration::from_secs(2);
            match db::get_task(conn, task_id) {
                Ok(None) => Some("cancel"),
                Ok(Some(t)) if t.status == "cancelled" => Some("cancel"),
                Ok(Some(_)) => None,
                Err(e) => {
                    // e.g. database locked; try again shortly
                    log::warn!(target: TARGET, "watchdog: {e}");
                    None
                }
            }
        } else {
            None
        };
        if let Some(k) = killed {
            out.killed = Some(k.into());
            kill(pid as i32, libc::SIGTERM);
            wait_until(Duration::from_secs(10), || reader.is_finished());
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let exited = wait_until(Duration::from_secs(15), || matches!(child.try_wait(), Ok(Some(_))));
    if !exited {
        kill(pid as i32, libc::SIGKILL);
    }
    let status = child.wait()?;
    let rc = status.code().unwrap_or_else(|| -status.signal().unwrap_or(1));
    if reader.is_finished() {
        let _ = reader.join();
    }

    let st = std::mem::take(&mut *state.lock().unwrap());
    out.ok = st.ok && out.killed.is_none();
    out.result = st.result;
    out.cost = st.cost;
    out.turns = st.turns;
    out.session_id = st.session_id;
    out.error = st.error;

    if rc != 0 && out.ok {
        out.ok = false;
        out.error = format!("claude exited {rc}");
    }
    if !out.ok {
        let stderr = String::from_utf8_lossy(&fs::read(&stderr_path).unwrap_or_default()).into_owned();
        let stderr_tail = tail(&stderr, 1500).trim().to_string();
        match out.killed.as_deref() {
            Some("timeout") => out.error = format!("timed out after {}", fmt_duration(cfg.run_timeout as f64)),
            Some(k) => out.error = k.to_string(),
            None if out.error.is_empty() => {
                out.error = if stderr_tail.is_empty() {
                    format!("claude exited {rc} without a result")
                } else {
                    stderr_tail.clone()
                }
            }
            None => {}
        }
        if out.killed.is_none() {
            classify_transient(&mut out, &st.rate_limit, &stderr_tail);
        }
    }
    Ok(out)
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

/// Rate limits and network trouble aren't the droid's fault: retry without counting.
///
/// Only claude's own signals are consulted (the rate-limit event, stderr, and the error
/// text of a run that produced no turns), never prose a droid may have written.
fn classify_transient(out: &mut Outcome, rate_limit: &serde_json::Map<String, Value>, stderr_tail: &str) {
    let no_turns = out.turns.is_none_or(|t| t == 0);
    let mut api_text = stderr_tail.to_string();
    if no_turns {
        api_text += "\n";
        api_text += &out.error;
    }
    let status = rate_limit.get("status").and_then(Value::as_str);
    let limited = !rate_limit.is_empty()
        && !matches!(rate_limit.get("status"), None | Some(Value::Null))
        && !matches!(status, Some("allowed" | "allowed_warning"));
    if limited {
        out.rate_limited = true;
        out.retry_at = Some(match rate_limit.get("resetsAt").and_then(Value::as_f64) {
            Some(r) if r != 0.0 => r,
            _ => db::now() + TRANSIENT_BACKOFF,
        });
    } else if RATE_LIMITED.is_match(&api_text) {
        out.rate_limited = true;
        out.retry_at = Some(db::now() + TRANSIENT_BACKOFF);
    } else if NETWORK.is_match(&api_text) {
        out.retry_at = Some(db::now() + 120.0);
    }
}

pub fn kill(pgid: i32, sig: i32) {
    // SAFETY: plain syscall; errors (no such process, not permitted) are ignored.
    unsafe {
        libc::killpg(pgid, sig);
    }
}

fn notify_task(ctx: &Ctx, task: &Task, event: &str, message: &str) {
    if task.kind == "heartbeat" && event == "done" {
        return;
    }
    notify::send(ctx, event, &task.droid, task.id, &task.title, message);
}

/// Where an unfinished goal goes after a clean run, judged from its roadmap.
struct Route {
    status: &'static str,
    droid: Option<String>,
    not_before: f64,
    note: Option<String>,
    result: Option<String>,
}

impl Route {
    fn to(droid: &str, after: f64, note: Option<String>) -> Route {
        Route { status: "pending", droid: Some(droid.into()), not_before: db::now() + after, note, result: None }
    }

    fn block(reason: String) -> Route {
        Route { status: "blocked", droid: None, not_before: 0.0, note: None, result: Some(reason) }
    }
}

fn can_take_work(ctx: &Ctx, droid: &str) -> bool {
    droid != COORDINATOR && config::load(ctx, droid, false).is_ok()
}

/// Goals are serial: the next unticked item's `@droid` runs next. The coordinator only
/// runs to plan, and again when the plan changes or the roadmap is complete.
fn route_goal(ctx: &Ctx, cfg: &DroidConfig, out: &Outcome, before: &Roadmap, after: &Roadmap) -> Route {
    if cfg.name == COORDINATOR {
        if after.is_empty() {
            return Route::block("the coordinator ended without writing a roadmap".into());
        }
        if after.complete() {
            return Route {
                status: "done",
                droid: None,
                not_before: 0.0,
                note: None,
                result: Some(out.result.clone()),
            };
        }
        let next = after.next().expect("incomplete roadmap has a next item");
        return match next.assignee.as_deref() {
            None => Route::block(format!("the next roadmap item names no droid: {}", next.text)),
            Some(d) if !can_take_work(ctx, d) => {
                Route::block(format!("the next roadmap item is assigned to @{d}, which cannot take work"))
            }
            Some(d) => Route::to(d, 0.0, Some(format!("Assigned to @{d}: {}", next.text))),
        };
    }
    let back = |why: &str| Route::to(COORDINATOR, 0.0, Some(format!("Back to the coordinator: {why}.")));
    if after.structure() != before.structure() {
        return back(&format!("@{} changed the roadmap", cfg.name));
    }
    if after.complete() {
        return back("every roadmap item is ticked");
    }
    match after.next().and_then(|i| i.assignee.clone()) {
        Some(d) if d == cfg.name => Route::to(&d, cfg.goal_interval as f64, None),
        Some(d) if can_take_work(ctx, &d) => Route::to(&d, 0.0, Some(format!("Next item to @{d}."))),
        Some(d) => back(&format!("the next item is assigned to @{d}, which cannot take work")),
        None => back("the next item names no droid"),
    }
}

/// Apply a finished run to its task.
///
/// The droid may already have settled the task mid-run (`droid done/block/fail/snooze`),
/// so the task's current status wins over anything inferred from the run, and settled
/// tasks always go through the same notify / recurring / unread-message handling.
/// `ledger_before` is the ledger as the run started (None for heartbeats).
pub fn finalize(
    ctx: &Ctx,
    conn: &Connection,
    cfg: &DroidConfig,
    task_id: i64,
    run_id: i64,
    out: &Outcome,
    ledger_before: Option<&str>,
) -> Result<()> {
    let task = db::get_task(conn, task_id)?;
    let run_status = if out.ok {
        "ok"
    } else if out.killed.is_some() {
        "killed"
    } else {
        "error"
    };
    let summary = head(if out.ok { &out.result } else { &out.error }, 4000);
    db::finish_run(conn, run_id, run_status, out.cost, out.turns, out.session_id.as_deref(), summary)?;
    let Some(task) = task else {
        return Ok(());
    };

    let mut status = task.status.clone();
    let kind = task.kind.as_str();
    let cost = task.cost_usd + out.cost;
    let mut upd = Upd { cost_usd: Some(cost), ..Default::default() };
    if kind != "heartbeat" {
        // kept only so the operator can open the last conversation; runs never resume it
        upd.session_id = Some(out.session_id.clone().or_else(|| task.session_id.clone()));
    }
    // A worker on a goal blocked, failed, finished its item or escalated mid-run.
    let handoff = task.handoff.clone().filter(|_| status == "running");
    if let Some(to) = &handoff {
        upd.droid = Some(to.clone());
        upd.handoff = Some(None);
    }
    // A run interrupted by infrastructure (shutdown, rate limit, network) is redone later
    // without counting it, unless retries keep failing.
    let transient =
        out.killed.as_deref() == Some("shutdown") || (out.retry_at.is_some() && task.retries < MAX_TRANSIENT_RETRIES);

    if status == "running" && transient {
        upd.status = Some("pending".into());
        if let Some(retry_at) = out.retry_at {
            upd.not_before = Some(retry_at);
            upd.retries = Some(task.retries + 1);
            db::add_note(
                conn,
                task_id,
                "runtime",
                &format!(
                    "Run {run_id} hit a transient error ({}); retrying in {}.",
                    head(&out.error, 160),
                    fmt_duration(retry_at - db::now())
                ),
            )?;
        }
        db::update_task(conn, task_id, &upd)?;
        return Ok(());
    }

    let mut iterations = task.iterations;
    if !transient {
        iterations += 1;
        upd.iterations = Some(iterations);
    }
    if status == "cancelled" {
        db::update_task(conn, task_id, &upd)?;
        return Ok(());
    }

    let mut errors = task.errors;
    if out.ok {
        errors = 0;
        upd.errors = Some(0);
        upd.retries = Some(0);
    } else if !transient {
        errors += 1;
        upd.errors = Some(errors);
        db::add_note(conn, task_id, "runtime", &format!("Run {run_id} failed: {}", head(&out.error, 500)))?;
    }

    let ledger_after = if kind == "heartbeat" { String::new() } else { ledger::read_ledger(ctx, task_id) };
    let roadmap = Roadmap::parse(&ledger_after);

    // --- the run left the task open: decide what happens next ---
    if status == "running" {
        let mut continues = false;
        if handoff.is_some() {
            status = "pending".into();
            upd.not_before = Some(0.0);
        } else if !out.ok {
            if kind == "heartbeat" || errors >= cfg.max_errors {
                status = "failed".into();
                upd.result = Some(Some(head(&out.error, 4000).into()));
            } else {
                status = "pending".into();
                upd.not_before = Some(db::now() + 60.0 * (errors * errors) as f64);
            }
        } else if kind == "goal" {
            let before = Roadmap::parse(ledger_before.unwrap_or(""));
            let r = route_goal(ctx, cfg, out, &before, &roadmap);
            status = r.status.into();
            continues = r.status == "pending" && r.droid.as_deref() == Some(cfg.name.as_str());
            if let Some(d) = r.droid {
                upd.droid = Some(d);
            }
            if r.status == "pending" {
                upd.not_before = Some(r.not_before);
            }
            if let Some(n) = r.note {
                db::add_note(conn, task_id, "runtime", &n)?;
            }
            if let Some(res) = r.result {
                upd.result = Some(Some(res));
            }
            if r.status == "blocked" {
                let reason = upd.result.clone().flatten().unwrap_or_default();
                db::add_note(
                    conn,
                    task_id,
                    "runtime",
                    &format!("Paused: {reason}. `droid msg {task_id} ...` replies to the coordinator."),
                )?;
            }
        } else if kind == "heartbeat" || roadmap.is_empty() || roadmap.complete() {
            // no checklist: a one-sitting task, done with its final message
            status = "done".into();
            upd.result = Some(Some(out.result.clone()));
        } else {
            status = "pending".into();
            upd.not_before = Some(db::now() + cfg.goal_interval as f64);
            continues = true;
        }
        if continues && ledger_before == Some(ledger_after.as_str()) {
            db::add_note(conn, task_id, "runtime", &format!("Run {run_id} ended without updating ledger.md."))?;
        }
        upd.status = Some(status.clone());
    }

    // --- open tasks pause at their caps, whether they ended the run or snoozed ---
    if kind != "heartbeat" && status == "pending" {
        let reason = match task.max_iterations.filter(|c| *c != 0) {
            Some(cap) if iterations >= cap => Some(format!("iteration cap ({cap}) reached")),
            _ if cost >= task_budget(cfg, &task) => Some("task budget exhausted".to_string()),
            _ => None,
        };
        if let Some(reason) = reason {
            status = "blocked".into();
            upd.status = Some(status.clone());
            db::add_note(
                conn,
                task_id,
                "runtime",
                &format!("Paused: {reason}. `droid msg {task_id} ...` extends it and continues."),
            )?;
            upd.result = Some(Some(reason));
        }
    }

    let current = db::get_task(conn, task_id)?;
    let mut result = match &upd.result {
        Some(Some(r)) if !r.is_empty() => Some(r.clone()),
        _ => current.and_then(|c| c.result),
    }
    .filter(|r| !r.is_empty());
    if status == "done" && result.is_none() {
        // bare `droid done`: keep the final message
        result = Some(out.result.clone());
        upd.result = Some(Some(out.result.clone()));
    }
    let result = result.unwrap_or_default();

    // --- operator messages that arrived during the run: deliver them in a new run ---
    let unread: i64 =
        conn.query_row("SELECT COUNT(*) FROM messages WHERE task_id=? AND consumed_at IS NULL", [task_id], |r| {
            r.get(0)
        })?;
    if unread > 0 && (status == "done" || status == "blocked") && kind != "heartbeat" {
        db::add_note(conn, task_id, "runtime", &format!("Reopened ({status}) to read a new operator message."))?;
        upd.status = Some("pending".into());
        upd.not_before = Some(0.0);
        if kind == "goal" {
            upd.droid = Some(COORDINATOR.into());
        }
        db::update_task(conn, task_id, &upd)?;
        return Ok(());
    }

    let event = matches!(status.as_str(), "done" | "blocked" | "failed").then(|| status.clone());
    if status == "done"
        && let Some(every) = task.every_s.filter(|e| *e != 0)
    {
        // Recurring: record this occurrence, schedule the next one fresh.
        db::add_note(conn, task_id, "runtime", &format!("Occurrence done (${cost:.2}): {}", head(&result, 300)))?;
        upd.status = Some("pending".into());
        upd.not_before = Some(db::now() + every as f64);
        upd.session_id = Some(None);
        upd.iterations = Some(0);
        upd.cost_usd = Some(0.0);
        ledger::reset_ledger(ctx, &task)?;
    }
    db::update_task(conn, task_id, &upd)?;
    if let Some(event) = event {
        notify_task(ctx, &task, &event, &result);
    }
    Ok(())
}

/// For `droid chat`: the environment a droid runs with, as an operator session.
pub fn chat_env(ctx: &Ctx, cfg: &DroidConfig) -> HashMap<OsString, OsString> {
    let mut env: HashMap<OsString, OsString> = build_env(ctx, cfg, None, None).into_iter().collect();
    env.insert("DROID_ACTOR".into(), "operator".into());
    env
}
