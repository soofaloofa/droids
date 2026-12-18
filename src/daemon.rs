//! The scheduler: a single long-running process that wakes droids up.
//!
//! Each droid works on one task at a time (its workspace is shared state); different
//! droids run in parallel up to max_concurrent. All state is in SQLite, so the CLI
//! never talks to the daemon directly: it writes tasks, the daemon picks them up.
//!
//! When a droid is idle and its heartbeat is due, the daemon enqueues a heartbeat
//! task: a short check-in where the droid reviews standing orders and its queue.
//!
//! A goal is one task row whose `droid` column moves: to the built-in coordinator
//! while it plans, then to whichever droid owns the next roadmap item (see
//! `runner::finalize`). So a goal runs strictly one item at a time, and never at once
//! with other work of the droid it is with.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::config::{self, DroidConfig, GlobalConfig, fmt_duration};
use crate::db::{self, NewTask, Task, Upd};
use crate::paths::{Ctx, user_home};
use crate::runner::{self, Outcome};

const TARGET: &str = "droids.daemon";
pub const POLL: Duration = Duration::from_secs(2);
pub const PRUNE_EVERY_S: f64 = 6.0 * 3600.0;
pub const LABEL: &str = "local.droids.daemon";

pub fn heartbeat_due(conn: &Connection, cfg: &DroidConfig, now: Option<f64>) -> Result<bool> {
    if cfg.heartbeat == 0 || cfg.paused() || !config::in_active_hours_now(&cfg.active_hours) {
        return Ok(false);
    }
    let (last, open): (Option<f64>, i64) = conn.query_row(
        "SELECT MAX(created_at), COALESCE(SUM(status IN ('pending','running')), 0)
         FROM tasks WHERE droid=? AND kind='heartbeat'",
        [&cfg.name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if open > 0 {
        return Ok(false);
    }
    Ok(now.unwrap_or_else(db::now) - last.unwrap_or(0.0) >= cfg.heartbeat as f64)
}

pub fn enqueue_heartbeat(conn: &Connection, droid: &str) -> Result<i64> {
    db::add_task(
        conn,
        &NewTask { kind: "heartbeat".into(), created_by: "runtime".into(), ..NewTask::new(droid, "heartbeat") },
    )
}

/// Drop finished heartbeats and run logs older than the retention window.
/// Returns (heartbeats deleted, log files deleted).
pub fn prune(conn: &Connection, retention_s: i64) -> Result<(usize, usize)> {
    let cutoff = db::now() - retention_s as f64;
    const FINISHED: &str = "('done','failed','cancelled')";
    let old_hb: Vec<i64> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM tasks t WHERE kind='heartbeat' AND status IN {FINISHED} AND updated_at<?
             AND id < (SELECT MAX(id) FROM tasks h WHERE h.droid=t.droid AND h.kind='heartbeat')"
        ))?;
        stmt.query_map([cutoff], |r| r.get(0))?.collect::<Result<_, _>>()?
    };
    let logs: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT r.id, r.log_path FROM runs r JOIN tasks t ON t.id=r.task_id
             WHERE r.log_path IS NOT NULL AND r.ended_at<? AND
                   (t.status IN {FINISHED} OR t.kind='heartbeat')"
        ))?;
        stmt.query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
    };
    let mut files = 0;
    for (id, log_path) in logs {
        let p = PathBuf::from(&log_path);
        for f in [p.clone(), p.with_extension("stderr")] {
            if f.exists() && fs::remove_file(&f).is_ok() {
                files += 1;
            }
        }
        conn.execute("UPDATE runs SET log_path=NULL WHERE id=?", [id])?;
    }
    if !old_hb.is_empty() {
        let q = vec!["?"; old_hb.len()].join(",");
        for (table, col) in [("runs", "task_id"), ("notes", "task_id"), ("messages", "task_id"), ("tasks", "id")] {
            conn.execute(&format!("DELETE FROM {table} WHERE {col} IN ({q})"), rusqlite::params_from_iter(&old_hb))?;
        }
    }
    Ok((old_hb.len(), files))
}

pub struct Daemon {
    pub ctx: Ctx,
    pub conn: Connection,
    pub shutdown: Arc<AtomicBool>,
    /// droid name -> running run
    pub active: HashMap<String, JoinHandle<Option<Outcome>>>,
    /// global pause after a rate limit
    pub hold_until: f64,
    pub droid_errors: HashMap<String, String>,
    last_prune: f64,
    gcfg: GlobalConfig,
    max_concurrent_override: Option<usize>,
}

impl Daemon {
    pub fn new(ctx: &Ctx, max_concurrent: Option<usize>) -> Result<Daemon> {
        Ok(Daemon {
            ctx: ctx.clone(),
            conn: db::connect(ctx)?,
            shutdown: Arc::new(AtomicBool::new(false)),
            active: HashMap::new(),
            hold_until: 0.0,
            droid_errors: HashMap::new(),
            last_prune: 0.0,
            gcfg: GlobalConfig::default(),
            max_concurrent_override: max_concurrent,
        })
    }

    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent_override.unwrap_or(self.gcfg.max_concurrent)
    }

    pub fn recover(&self) -> Result<()> {
        let mut stmt = self.conn.prepare("SELECT id, pid FROM runs WHERE status='running' AND pid IS NOT NULL")?;
        let orphans: Vec<(i64, i64)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        for (id, pid) in orphans {
            if is_our_claude(pid as i32) {
                log::info!(target: TARGET, "killing orphaned run {id} (pgid {pid})");
                runner::kill(pid as i32, libc::SIGTERM);
            }
        }
        // a worker reported back to the coordinator, then the run died before it ended
        self.conn.execute(
            "UPDATE tasks SET droid=handoff, handoff=NULL, not_before=0 WHERE status='running' AND handoff IS NOT NULL",
            [],
        )?;
        let n =
            self.conn.execute("UPDATE tasks SET status='pending', updated_at=? WHERE status='running'", [db::now()])?;
        self.conn.execute(
            "UPDATE runs SET status='killed', ended_at=?, summary='daemon restarted' \
                           WHERE status='running'",
            [db::now()],
        )?;
        if n > 0 {
            log::info!(target: TARGET, "recovered {n} interrupted task(s)");
        }
        Ok(())
    }

    pub fn serve(&mut self) -> Result<()> {
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            signal_hook::flag::register(sig, Arc::clone(&self.shutdown))?;
        }
        self.recover()?;
        self.reload_global();
        log::info!(target: TARGET, "daemon up (pid {}, home {}, max_concurrent {})",
                   std::process::id(), self.ctx.home.display(), self.max_concurrent());
        while !self.shutdown.load(Ordering::SeqCst) {
            self.reload_global();
            if let Err(e) = self.tick().and_then(|_| self.maybe_prune()) {
                log::error!(target: TARGET, "scheduler tick failed: {e:#}");
            }
            let wake = Instant::now() + POLL;
            while Instant::now() < wake && !self.shutdown.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(100));
            }
        }
        let running = self.active.values().filter(|h| !h.is_finished()).count();
        log::info!(target: TARGET, "shutting down; stopping {running} run(s)");
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end && self.active.values().any(|h| !h.is_finished()) {
            thread::sleep(Duration::from_millis(100));
        }
        log::info!(target: TARGET, "bye");
        Ok(())
    }

    fn reload_global(&mut self) {
        match config::load_global(&self.ctx) {
            Ok(g) => self.gcfg = g,
            Err(e) => {
                if self.droid_errors.get("*") != Some(&e.0) {
                    log::error!(target: TARGET, "{e}");
                    self.droid_errors.insert("*".into(), e.0);
                }
            }
        }
    }

    fn maybe_prune(&mut self) -> Result<()> {
        if db::now() - self.last_prune < PRUNE_EVERY_S {
            return Ok(());
        }
        self.last_prune = db::now();
        let (hb, files) = prune(&self.conn, self.gcfg.retention)?;
        if hb > 0 || files > 0 {
            log::info!(target: TARGET, "pruned {hb} old heartbeat(s), {files} log file(s)");
        }
        Ok(())
    }

    /// Collect finished runs; hold the crew after a rate limit.
    fn reap(&mut self) {
        let done: Vec<String> = self.active.iter().filter(|(_, h)| h.is_finished()).map(|(n, _)| n.clone()).collect();
        for name in done {
            let Some(handle) = self.active.remove(&name) else { continue };
            if let Ok(Some(out)) = handle.join()
                && out.rate_limited
                && out.killed.is_none()
                && let Some(retry_at) = out.retry_at
            {
                // A rate limit hits every droid on this account: hold the whole crew.
                self.hold_until = self.hold_until.max(retry_at);
                log::warn!(target: TARGET, "rate limited ({}); holding new runs for {}",
                           crate::text::head(&out.error, 120), fmt_duration(retry_at - db::now()));
            }
        }
    }

    pub fn tick(&mut self) -> Result<()> {
        self.reap();
        if db::now() < self.hold_until {
            return Ok(());
        }
        for name in self.ctx.list_droids() {
            if self.active.len() >= self.max_concurrent() {
                return Ok(());
            }
            if self.active.contains_key(&name) {
                continue;
            }
            let cfg = match config::load(&self.ctx, &name, false) {
                Ok(c) => c,
                Err(e) => {
                    if self.droid_errors.get(&name) != Some(&e.0) {
                        log::error!(target: TARGET, "droid {name} skipped: {e}");
                        self.droid_errors.insert(name.clone(), e.0);
                    }
                    continue;
                }
            };
            if self.droid_errors.remove(&name).is_some() {
                log::info!(target: TARGET, "droid {name} config ok again");
            }
            if cfg.paused() {
                continue;
            }
            let mut task = db::claim_next(&self.conn, &name)?;
            if task.is_none() && heartbeat_due(&self.conn, &cfg, None)? {
                enqueue_heartbeat(&self.conn, &name)?;
                task = db::claim_next(&self.conn, &name)?;
            }
            if let Some(task) = task {
                let ctx = self.ctx.clone();
                let shutdown = Arc::clone(&self.shutdown);
                let handle = thread::Builder::new()
                    .name(format!("droid:{name}"))
                    .spawn(move || run_task(&ctx, task, &shutdown))?;
                self.active.insert(name, handle);
            }
        }
        Ok(())
    }

    /// Wait for every active run to finish (tests, shutdown).
    pub fn wait_all(&mut self) {
        for (_, h) in self.active.drain() {
            let _ = h.join();
        }
    }
}

fn run_task(ctx: &Ctx, task: Task, shutdown: &AtomicBool) -> Option<Outcome> {
    let conn = match db::connect(ctx) {
        Ok(c) => c,
        Err(e) => {
            log::error!(target: TARGET, "task #{}: cannot open database: {e:#}", task.id);
            return None;
        }
    };
    match runner::execute(ctx, &conn, &task, shutdown) {
        Ok(out) => {
            let status = db::get_task(&conn, task.id).ok().flatten().map_or("?".into(), |t| t.status);
            let cost = out.as_ref().map_or(String::new(), |o| format!(" ${:.3}", o.cost));
            log::info!(target: TARGET, "task #{} ({}) -> {status}{cost}", task.id, task.kind);
            out
        }
        Err(e) => {
            log::error!(target: TARGET, "task #{} crashed: {e:#}", task.id);
            let errors = task.errors + 1;
            let _ = conn.execute(
                "UPDATE runs SET status='error', ended_at=? WHERE task_id=? AND status='running'",
                params![db::now(), task.id],
            );
            let _ = db::update_task(
                &conn,
                task.id,
                &Upd {
                    errors: Some(errors),
                    not_before: Some(db::now() + 300.0),
                    ..Upd::status(if errors >= 3 { "failed" } else { "pending" })
                },
            );
            let _ = db::add_note(&conn, task.id, "runtime", &format!("Runtime error: {e:#}"));
            None
        }
    }
}

// ---- process management -----------------------------------------------------

/// True if pid is still a claude process leading its own process group (one of ours).
pub fn is_our_claude(pid: i32) -> bool {
    // SAFETY: plain syscall.
    if unsafe { libc::getpgid(pid) } != pid {
        return false;
    }
    let Ok(out) = Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).output() else {
        return false;
    };
    let cmd = String::from_utf8_lossy(&out.stdout);
    cmd.contains("claude") && cmd.contains("stream-json")
}

fn try_flock(f: &File) -> bool {
    // SAFETY: valid fd for the lifetime of `f`.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn open_pid_file(p: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).append(true).create(true).open(p)
}

/// Take the daemon lock and record our pid. The returned file holds the lock.
fn lock(ctx: &Ctx) -> Result<Option<File>> {
    fs::create_dir_all(&ctx.home)?;
    let mut f = open_pid_file(&ctx.pid_file())?;
    let mut attempt = 0;
    while !try_flock(&f) {
        // running_pid() probes hold the lock for an instant; only a live daemon holds it long
        attempt += 1;
        if attempt == 30 {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(100));
    }
    f.set_len(0)?;
    f.write_all(std::process::id().to_string().as_bytes())?;
    f.flush()?;
    Ok(Some(f))
}

/// The pid of a live daemon (-1 if it holds the lock but its pid is unreadable).
pub fn running_pid(ctx: &Ctx) -> Option<i64> {
    let p = ctx.pid_file();
    if !p.exists() {
        return None;
    }
    let mut f = open_pid_file(&p).ok()?;
    if try_flock(&f) {
        // SAFETY: valid fd.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        return None;
    }
    let mut txt = String::new();
    let _ = f.seek(SeekFrom::Start(0));
    let _ = f.read_to_string(&mut txt);
    Some(txt.trim().parse::<i64>().unwrap_or(-1))
}

struct Logger;

static LOGGER: Logger = Logger;

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level()
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
            eprintln!("{ts} {} {}: {}", r.level(), r.target(), r.args());
        }
    }

    fn flush(&self) {}
}

pub fn init_logging(verbose: bool) {
    let level = if verbose { log::LevelFilter::Debug } else { log::LevelFilter::Info };
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(level);
    }
}

pub fn run_foreground(ctx: &Ctx, max_concurrent: Option<usize>, verbose: bool) -> Result<i32> {
    ctx.ensure_home()?; // also seeds the built-in coordinator
    init_logging(verbose);
    let Some(_lock) = lock(ctx)? else {
        eprintln!("daemon already running (pid {})", running_pid(ctx).map_or("?".into(), |p| p.to_string()));
        return Ok(1);
    };
    Daemon::new(ctx, max_concurrent)?.serve()?;
    Ok(0)
}

fn daemon_argv(ctx: &Ctx, max_concurrent: Option<usize>) -> Vec<String> {
    let mut argv = vec![ctx.exe.to_string_lossy().into_owned(), "daemon".into(), "run".into()];
    if let Some(n) = max_concurrent {
        argv.extend(["--max-concurrent".into(), n.to_string()]);
    }
    argv
}

fn uid() -> u32 {
    // SAFETY: plain syscall.
    unsafe { libc::getuid() }
}

pub fn start_background(ctx: &Ctx, max_concurrent: Option<usize>) -> Result<i32> {
    if let Some(pid) = running_pid(ctx) {
        println!("daemon already running (pid {pid})");
        return Ok(0);
    }
    if service_installed() {
        let ok = Command::new("launchctl")
            .args(["kickstart", &format!("gui/{}/{LABEL}", uid())])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("daemon started via launchd");
            return Ok(0);
        }
    }
    ctx.ensure_home()?;
    let logf = OpenOptions::new().create(true).append(true).open(ctx.daemon_log())?;
    let argv = daemon_argv(ctx, max_concurrent);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(logf.try_clone()?)
        .stderr(logf)
        .current_dir(&ctx.home)
        .env("DROIDS_HOME", &ctx.home);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if running_pid(ctx).is_some() {
            println!("daemon started (pid {}); log: {}", child.id(), ctx.daemon_log().display());
            thread::spawn(move || child.wait());
            return Ok(0);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
    }
    eprintln!("daemon failed to start; see {}", ctx.daemon_log().display());
    Ok(1)
}

pub fn stop(ctx: &Ctx, timeout: Duration) -> i32 {
    let pid = match running_pid(ctx) {
        Some(pid) if pid > 0 => pid,
        _ => {
            println!("daemon not running");
            return 0;
        }
    };
    // SAFETY: plain syscall.
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if running_pid(ctx).is_none() {
            println!("daemon stopped");
            return 0;
        }
        thread::sleep(Duration::from_millis(250));
    }
    eprintln!("daemon (pid {pid}) did not stop within {}s", timeout.as_secs());
    1
}

// ---- launchd (macOS) --------------------------------------------------------

pub fn plist_path() -> PathBuf {
    user_home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

pub fn service_installed() -> bool {
    cfg!(target_os = "macos") && plist_path().exists()
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn plist(ctx: &Ctx, max_concurrent: Option<usize>) -> String {
    let args: String =
        daemon_argv(ctx, max_concurrent).iter().map(|a| format!("\t\t<string>{}</string>\n", xml(a))).collect();
    let env = [
        ("PATH", ctx.path.to_string_lossy().into_owned()),
        ("DROIDS_HOME", ctx.home.to_string_lossy().into_owned()),
        ("HOME", user_home().to_string_lossy().into_owned()),
    ];
    let env: String =
        env.iter().map(|(k, v)| format!("\t\t<key>{k}</key>\n\t\t<string>{}</string>\n", xml(v))).collect();
    let home = xml(&ctx.home.to_string_lossy());
    let log = xml(&ctx.daemon_log().to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
	<key>EnvironmentVariables</key>
	<dict>
{env}	</dict>
	<key>WorkingDirectory</key>
	<string>{home}</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>30</integer>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

pub fn install_service(ctx: &Ctx, max_concurrent: Option<usize>) -> Result<i32> {
    if !cfg!(target_os = "macos") {
        println!("service install is macOS-only; run `droid daemon run` under your init system");
        return Ok(1);
    }
    if running_pid(ctx).is_some() {
        stop(ctx, Duration::from_secs(45));
    }
    ctx.ensure_home()?;
    let p = plist_path();
    fs::create_dir_all(p.parent().unwrap())?;
    let target = format!("gui/{}/{LABEL}", uid());
    let _ = Command::new("launchctl").args(["bootout", &target]).output();
    fs::write(&p, plist(ctx, max_concurrent))?;
    let ok = Command::new("launchctl")
        .args(["bootstrap", &format!("gui/{}", uid())])
        .arg(&p)
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        println!("installed {}; the daemon now starts at login", p.display());
        Ok(0)
    } else {
        println!("launchctl bootstrap failed");
        Ok(1)
    }
}

pub fn uninstall_service() -> Result<i32> {
    let _ = Command::new("launchctl").args(["bootout", &format!("gui/{}/{LABEL}", uid())]).output();
    let p = plist_path();
    if p.exists() {
        fs::remove_file(&p)?;
    }
    println!("service removed");
    Ok(0)
}

/// `droid daemon log`
pub fn tail_log(ctx: &Ctx) -> std::io::Error {
    Command::new("tail").args(["-n", "50", "-F"]).arg(ctx.daemon_log()).exec()
}
