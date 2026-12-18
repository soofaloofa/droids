//! Read-only views over the droids database and run logs, as JSON.
//!
//! Everything here takes a read-only connection; nothing writes. Missing
//! databases, tables, droids and logs yield empty or explanatory values, never
//! errors, so the UI renders on a fresh install.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};

use crate::config;
use crate::daemon;
use crate::db::{self, Run, Task};
use crate::ledger::{self, Roadmap};
use crate::paths::{Ctx, valid_name};
use crate::render;

pub const STATUSES: [&str; 6] = ["pending", "running", "blocked", "done", "failed", "cancelled"];
pub const KINDS: [&str; 3] = ["task", "goal", "heartbeat"];

/// Open the database read-only. `None` when it doesn't exist yet (or has no
/// schema): callers treat that as "empty".
pub fn open_ro(ctx: &Ctx) -> Result<Option<Connection>> {
    let path = ctx.db_path();
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let has: Option<i64> = conn
        .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='tasks'", [], |r| r.get(0))
        .optional()?;
    Ok(has.map(|_| conn))
}

// ---- query strings ---------------------------------------------------------------------

/// Decode `a=b&c=d%20e+f` into pairs. Invalid UTF-8 is replaced, bad escapes are kept literally.
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    fn dec(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < b.len()
                    && (b[i + 1] as char).is_ascii_hexdigit()
                    && (b[i + 2] as char).is_ascii_hexdigit() =>
                {
                    let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00");
                    out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                    i += 2;
                }
                c => out.push(c),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (dec(k), dec(v)),
            None => (dec(p), String::new()),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum StatusSel {
    /// pending, running, blocked (the `droid ps` default)
    Active,
    All,
    Only(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskFilter {
    pub droid: Option<String>,
    pub status: StatusSel,
    /// `None` = every kind (heartbeats still hidden unless `heartbeats`)
    pub kind: Option<&'static str>,
    pub heartbeats: bool,
    pub limit: i64,
}

impl Default for TaskFilter {
    fn default() -> Self {
        TaskFilter { droid: None, status: StatusSel::Active, kind: None, heartbeats: false, limit: 100 }
    }
}

impl TaskFilter {
    pub fn parse(query: &str) -> Result<TaskFilter, String> {
        let mut f = TaskFilter::default();
        for (k, v) in parse_query(query) {
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "droid" => {
                    if !valid_name(&v) {
                        return Err(format!("bad droid name {v:?}"));
                    }
                    f.droid = Some(v);
                }
                "status" => {
                    f.status = match v.as_str() {
                        "active" => StatusSel::Active,
                        "all" => StatusSel::All,
                        s => StatusSel::Only(
                            STATUSES.iter().find(|x| **x == s).ok_or_else(|| format!("bad status {s:?}"))?,
                        ),
                    }
                }
                "kind" => {
                    f.kind = match v.as_str() {
                        "any" => None,
                        s => Some(KINDS.iter().find(|x| **x == s).ok_or_else(|| format!("bad kind {s:?}"))?),
                    }
                }
                "heartbeats" => f.heartbeats = matches!(v.as_str(), "1" | "true" | "on"),
                "limit" => {
                    f.limit = v.parse::<i64>().map_err(|_| format!("bad limit {v:?}"))?.clamp(1, 500);
                }
                _ => {}
            }
        }
        Ok(f)
    }

    fn sql(&self) -> (String, Vec<Sql>) {
        let mut c: Vec<String> = vec![];
        let mut v: Vec<Sql> = vec![];
        if let Some(d) = &self.droid {
            c.push("droid=?".into());
            v.push(d.clone().into());
        }
        match &self.status {
            StatusSel::Active => c.push("status IN ('pending','running','blocked')".into()),
            StatusSel::All => {}
            StatusSel::Only(s) => {
                c.push("status=?".into());
                v.push((*s).to_string().into());
            }
        }
        if let Some(k) = self.kind {
            c.push("kind=?".into());
            v.push(k.to_string().into());
        } else if !self.heartbeats {
            c.push("(kind!='heartbeat' OR status='running')".into());
        }
        let mut sql = "SELECT * FROM tasks".to_string();
        if !c.is_empty() {
            sql += &format!(" WHERE {}", c.join(" AND "));
        }
        sql += " ORDER BY id DESC LIMIT ?";
        v.push(self.limit.into());
        (sql, v)
    }
}

// ---- JSON shapes -----------------------------------------------------------------------

pub fn task_json(t: &Task) -> Value {
    json!({
        "id": t.id, "droid": t.droid, "title": t.title, "body": t.body, "kind": t.kind,
        "status": t.status, "priority": t.priority, "not_before": t.not_before,
        "every_s": t.every_s, "max_iterations": t.max_iterations, "iterations": t.iterations,
        "cost_usd": t.cost_usd, "budget_usd": t.budget_usd, "session_id": t.session_id,
        "result": t.result, "parent_id": t.parent_id, "created_by": t.created_by,
        "created_at": t.created_at, "updated_at": t.updated_at, "handoff": t.handoff,
    })
}

/// Every goal (newest first, up to 100) with its roadmap and the runtime's latest
/// routing note: who holds it now and why.
pub fn goals(ctx: &Ctx, conn: Option<&Connection>) -> Result<Value> {
    let Some(conn) = conn else { return Ok(json!({"now": db::now(), "goals": []})) };
    let rows = db::query_tasks(conn, "SELECT * FROM tasks WHERE kind='goal' ORDER BY id DESC LIMIT 100", [])?;
    let mut out = vec![];
    for t in &rows {
        let mut v = task_json(t);
        v["roadmap"] = roadmap_json(ctx, t.id);
        v["last_route"] = db::notes(conn, t.id, 200)?
            .iter()
            .rev()
            .find(|n| is_route_note(&n.author, &n.body))
            .map(|n| json!({"body": n.body, "created_at": n.created_at}))
            .unwrap_or(Value::Null);
        out.push(v);
    }
    Ok(json!({"now": db::now(), "goals": out}))
}

/// A note recording where a goal went next (see `runner::route_goal` and `actions::escalate`).
pub fn is_route_note(author: &str, body: &str) -> bool {
    (author == "runtime"
        && ["Assigned to @", "Next item to @", "Back to the coordinator", "Paused: "]
            .iter()
            .any(|p| body.starts_with(p)))
        || body.starts_with("escalated to the ")
}

/// A task's roadmap (the ledger's checklist) as JSON.
pub fn roadmap_json(ctx: &Ctx, id: i64) -> Value {
    let rm = Roadmap::parse(&ledger::read_ledger(ctx, id));
    json!({
        "done": rm.done_count(), "total": rm.items.len(),
        "next": rm.next().map(|i| i.text.clone()),
        "items": rm.items.iter().map(|i| json!({"done": i.done, "text": i.text, "assignee": i.assignee})).collect::<Vec<_>>(),
    })
}

fn run_json(r: &Run) -> Value {
    let has_log = r.log_path.as_deref().is_some_and(|p| Path::new(p).is_file());
    json!({
        "id": r.id, "iteration": r.iteration, "status": r.status, "started_at": r.started_at,
        "ended_at": r.ended_at, "cost_usd": r.cost_usd, "turns": r.turns,
        "summary": r.summary, "session_id": r.session_id, "has_log": has_log,
    })
}

// ---- overview --------------------------------------------------------------------------

fn droid_json(ctx: &Ctx, conn: Option<&Connection>, name: &str) -> Result<Value> {
    let cfg = match config::load(ctx, name, false) {
        Ok(c) => c,
        Err(e) => return Ok(json!({"name": name, "state": "config-error", "error": e.0})),
    };
    let (mut pending, mut blocked, mut running) = (0i64, 0i64, None::<Value>);
    let mut last_hb = 0.0;
    if let Some(conn) = conn {
        let mut stmt =
            conn.prepare("SELECT status, COUNT(*) FROM tasks WHERE droid=? AND kind!='heartbeat' GROUP BY status")?;
        for row in stmt.query_map([name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (s, n) = row?;
            match s.as_str() {
                "pending" => pending = n,
                "blocked" => blocked = n,
                _ => {}
            }
        }
        running = conn
            .query_row("SELECT id,kind FROM tasks WHERE droid=? AND status='running' LIMIT 1", [name], |r| {
                Ok(json!({"id": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?}))
            })
            .optional()?;
        last_hb = conn
            .query_row("SELECT MAX(created_at) FROM tasks WHERE droid=? AND kind='heartbeat'", [name], |r| {
                r.get::<_, Option<f64>>(0)
            })?
            .unwrap_or(0.0);
    }
    let (mut spend, mut current, mut activity) = (0.0, None::<Value>, vec![0.0f64; 24]);
    if let Some(conn) = conn {
        let now = db::now();
        spend = conn.query_row(
            "SELECT COALESCE(SUM(cost_usd),0) FROM runs WHERE droid=? AND started_at>?",
            rusqlite::params![name, now - 86400.0],
            |r| r.get::<_, f64>(0),
        )?;
        current = conn
            .query_row(
                "SELECT id,title,kind FROM tasks WHERE droid=? AND kind!='heartbeat' AND status IN ('running','blocked')
                 ORDER BY (status='blocked') DESC, id DESC LIMIT 1",
                [name],
                |r| Ok(json!({"id": r.get::<_, i64>(0)?, "title": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?})),
            )
            .optional()?;
        let mut stmt =
            conn.prepare("SELECT started_at, ended_at FROM runs WHERE droid=? AND COALESCE(ended_at,?)>?")?;
        let rows = stmt.query_map(rusqlite::params![name, now, now - 86400.0], |r| {
            Ok((r.get::<_, f64>(0)?, r.get::<_, Option<f64>>(1)?))
        })?;
        for row in rows {
            let (a, b) = row?;
            add_activity(&mut activity, now, a, b.unwrap_or(now));
        }
    }
    let state = if cfg.paused() {
        "paused"
    } else if running.is_some() {
        "working"
    } else {
        "idle"
    };
    let heartbeat = (cfg.heartbeat != 0).then(|| {
        json!({
            "every_s": cfg.heartbeat,
            "next_at": last_hb + cfg.heartbeat as f64,
            "in_active_hours": config::in_active_hours_now(&cfg.active_hours),
            "active_hours": cfg.active_hours,
        })
    });
    Ok(json!({"name": name, "state": state, "running": running, "pending": pending,
              "blocked": blocked, "heartbeat": heartbeat, "spend_24h": spend, "current": current,
              "activity": activity}))
}

/// Add the run interval `[a, b]` to 24 hourly buckets ending at `now` (bucket 23 = the last hour),
/// as seconds of run time. Intervals are clipped to the 24h window.
pub fn add_activity(buckets: &mut [f64], now: f64, a: f64, b: f64) {
    let n = buckets.len();
    let w = 3600.0;
    let start = now - w * n as f64;
    let (a, b) = (a.max(start), b.min(now));
    if b <= a {
        return;
    }
    for (i, slot) in buckets.iter_mut().enumerate() {
        let (lo, hi) = (start + w * i as f64, start + w * (i + 1) as f64);
        let o = b.min(hi) - a.max(lo);
        if o > 0.0 {
            *slot += o;
        }
    }
}

pub fn overview(ctx: &Ctx, conn: Option<&Connection>) -> Result<Value> {
    let now = db::now();
    let pid = daemon::running_pid(ctx);
    let mut droids = vec![];
    for n in ctx.list_droids() {
        droids.push(droid_json(ctx, conn, &n)?);
    }
    let (mut spend, mut needs, mut recent, mut goals_active) = (0.0, vec![], vec![], 0i64);
    let mut counts = serde_json::Map::new();
    for st in STATUSES {
        counts.insert(st.into(), 0.into());
    }
    if let Some(conn) = conn {
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM tasks WHERE kind!='heartbeat' GROUP BY status")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (st, n) = row?;
            counts.insert(st, n.into());
        }
        spend =
            conn.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM runs WHERE started_at>?", [now - 86400.0], |r| {
                r.get::<_, f64>(0)
            })?;
        // blocked always; failed within the last week
        let t = db::query_tasks(
            conn,
            "SELECT * FROM tasks WHERE status='blocked' OR (status='failed' AND kind!='heartbeat' AND updated_at>?)
             ORDER BY id DESC LIMIT 50",
            [now - 7.0 * 86400.0],
        )?;
        needs = t.iter().map(task_json).collect();
        let t = db::query_tasks(
            conn,
            "SELECT * FROM tasks WHERE status IN ('done','failed') AND kind!='heartbeat' AND updated_at>?
             ORDER BY updated_at DESC LIMIT 10",
            [now - 86400.0],
        )?;
        recent = t.iter().map(task_json).collect();
        goals_active = conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind='goal' AND status IN ('pending','running','blocked')",
            [],
            |r| r.get(0),
        )?;
    }
    Ok(json!({
        "now": now, "home": ctx.home.display().to_string(),
        "daemon": {"running": pid.is_some(), "pid": pid},
        "spend_24h": spend, "counts": counts, "droids": droids, "needs_you": needs, "recent": recent,
        "goals_active": goals_active,
    }))
}

// ---- task list / detail ----------------------------------------------------------------

pub fn tasks(conn: Option<&Connection>, f: &TaskFilter) -> Result<Value> {
    let Some(conn) = conn else { return Ok(json!({"now": db::now(), "tasks": []})) };
    let (sql, vals) = f.sql();
    let rows = db::query_tasks(conn, &sql, params_from_iter(vals))?;
    Ok(json!({"now": db::now(), "tasks": rows.iter().map(task_json).collect::<Vec<_>>()}))
}

/// `None` when there is no such task.
pub fn task_detail(ctx: &Ctx, conn: Option<&Connection>, id: i64) -> Result<Option<Value>> {
    let Some(conn) = conn else { return Ok(None) };
    let Some(t) = db::get_task(conn, id)? else { return Ok(None) };
    let notes: Vec<Value> = db::notes(conn, id, 1000)?
        .iter()
        .map(|n| {
            json!({"author": n.author, "body": n.body, "created_at": n.created_at,
                   "route": is_route_note(&n.author, &n.body)})
        })
        .collect();
    let queued: Vec<Value> =
        db::pending_messages(conn, id)?.iter().map(|m| json!({"body": m.body, "created_at": m.created_at})).collect();
    let runs = db::runs_for(conn, id)?;
    let children = db::query_tasks(conn, "SELECT * FROM tasks WHERE parent_id=? ORDER BY id", [id])?;
    let parent = match t.parent_id {
        Some(p) => db::get_task(conn, p)?,
        None => None,
    };
    let resume = t
        .session_id
        .as_deref()
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .map(|sid| match config::load(ctx, &t.droid, false) {
            Ok(cfg) => {
                format!("cd '{}' && claude --resume {sid}", cfg.cwd().display().to_string().replace('\'', r"'\''"))
            }
            Err(_) => format!("claude --resume {sid}"),
        });
    let mini = |t: &Task| json!({"id": t.id, "title": t.title, "status": t.status, "droid": t.droid});
    Ok(Some(json!({
        "now": db::now(), "task": task_json(&t), "notes": notes, "queued": queued,
        "runs": runs.iter().map(run_json).collect::<Vec<_>>(),
        "children": children.iter().map(mini).collect::<Vec<_>>(),
        "parent": parent.as_ref().map(mini), "resume_cmd": resume,
        "instructions": ledger::read_instructions(ctx, id), "ledger": ledger::read_ledger(ctx, id),
        "roadmap": roadmap_json(ctx, id),
        "live_run": runs.iter().rev().find(|r| r.status == "running").map(|r| r.id),
    })))
}

// ---- droid detail ----------------------------------------------------------------------

pub fn droid_detail(ctx: &Ctx, conn: Option<&Connection>, name: &str) -> Result<Option<Value>> {
    if !valid_name(name) || !ctx.list_droids().iter().any(|d| d == name) {
        return Ok(None);
    }
    let mut v = droid_json(ctx, conn, name)?;
    let dir = ctx.droid_dir(name);
    let read = |f: &str| fs::read_to_string(dir.join(f)).unwrap_or_default();
    v["persona"] = read("persona.md").into();
    v["standing"] = read("standing.md").into();
    v["memory"] = read("memory.md").into();
    v["config"] = read("droid.toml").into();
    v["tasks"] =
        tasks(conn, &TaskFilter { droid: Some(name.into()), status: StatusSel::All, ..Default::default() })?["tasks"]
            .take();
    // roadmap progress of the droid's open tasks, by id
    let mut roadmaps = serde_json::Map::new();
    for t in v["tasks"].as_array().into_iter().flatten() {
        if let (Some(id), Some(st)) = (t["id"].as_i64(), t["status"].as_str())
            && matches!(st, "pending" | "running" | "blocked")
        {
            roadmaps.insert(id.to_string(), roadmap_json(ctx, id));
        }
    }
    v["roadmaps"] = roadmaps.into();
    Ok(Some(v))
}

// ---- transcript tail -------------------------------------------------------------------

pub const DEFAULT_TAIL_BYTES: u64 = 256 * 1024;
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct RawChunk {
    /// complete lines (without the newline), lossily decoded
    pub lines: Vec<String>,
    /// offset to resume from (always at a line boundary, or `size` when mid-line data is pending)
    pub next: u64,
    pub size: u64,
    /// bytes were skipped (window start was cut, or an oversized line dropped)
    pub skipped: bool,
}

/// Read complete lines from `path` starting at `after` (or the last `max_bytes` when `None`),
/// reading at most about `max_bytes`. Never loads the whole file.
pub fn read_lines(path: &Path, after: Option<u64>, max_bytes: u64) -> std::io::Result<RawChunk> {
    let max_bytes = max_bytes.clamp(1, MAX_LINE_BYTES);
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    let mut skipped = false;
    let mut start = match after {
        Some(a) if a <= size => a,
        Some(_) => 0, // file shrank (rewritten): start over
        None => size.saturating_sub(max_bytes),
    };
    if after.is_none() && start > 0 {
        // inside a line: begin at the next line boundary
        f.seek(SeekFrom::Start(start - 1))?;
        let mut prev = [0u8; 1];
        f.read_exact(&mut prev)?;
        skipped = true;
        if prev[0] != b'\n' {
            start = advance_to_line(&mut f, start, size)?;
        }
    } else if after.is_some_and(|a| a > size) {
        skipped = true;
    }
    let mut want = max_bytes;
    loop {
        let len = want.min(size - start);
        f.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; len as usize];
        f.read_exact(&mut buf)?;
        if let Some(end) = buf.iter().rposition(|b| *b == b'\n') {
            buf.truncate(end);
            let lines = buf.split(|b| *b == b'\n').map(|l| String::from_utf8_lossy(l).into_owned()).collect();
            return Ok(RawChunk { lines, next: start + end as u64 + 1, size, skipped });
        }
        if start + len >= size {
            // only a partial line so far: wait for the rest
            return Ok(RawChunk { lines: vec![], next: start, size, skipped });
        }
        if want >= MAX_LINE_BYTES {
            // oversized line: drop the window and resync at the next boundary
            let next = advance_to_line(&mut f, start + len, size)?;
            return Ok(RawChunk { lines: vec![], next, size, skipped: true });
        }
        want = (want * 2).min(MAX_LINE_BYTES);
    }
}

/// Offset just past the next `\n` at or after `from` (or `size` if none).
fn advance_to_line(f: &mut File, from: u64, size: u64) -> std::io::Result<u64> {
    let mut pos = from;
    let mut buf = vec![0u8; 64 * 1024];
    while pos < size {
        f.seek(SeekFrom::Start(pos))?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Some(i) = buf[..n].iter().position(|b| *b == b'\n') {
            return Ok(pos + i as u64 + 1);
        }
        pos += n as u64;
    }
    Ok(size)
}

/// The transcript of a run, rendered as `droid logs` does (uncolored), a page at a time.
pub fn transcript(
    conn: Option<&Connection>,
    run_id: i64,
    after: Option<u64>,
    max_bytes: u64,
    full: bool,
) -> Result<Value> {
    let Some(conn) = conn else { return Ok(json!({"state": "missing"})) };
    let run: Option<Run> = conn.query_row("SELECT * FROM runs WHERE id=?", [run_id], Run::from_row).optional()?;
    let Some(run) = run else { return Ok(json!({"state": "no-such-run"})) };
    let running = run.status == "running";
    let Some(log) = run.log_path.as_deref() else {
        return Ok(json!({"state": "pruned", "running": running}));
    };
    let chunk = match read_lines(Path::new(log), after, max_bytes) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"state": "missing", "running": running}));
        }
        Err(e) => return Ok(json!({"state": "unreadable", "error": e.to_string(), "running": running})),
    };
    let mut out = vec![];
    let mut result_seen = false;
    for l in &chunk.lines {
        let Ok(ev) = serde_json::from_str::<Value>(l) else { continue };
        result_seen |= ev.get("type").and_then(Value::as_str) == Some("result");
        if let Some(s) = render::render_event_with(&ev, full, &render::PLAIN) {
            out.push(s);
        }
    }
    Ok(json!({
        "state": "ok", "lines": out, "next": chunk.next, "size": chunk.size,
        "skipped": chunk.skipped, "running": running, "result_seen": result_seen,
    }))
}

// ---- structured chat events / timeline ---------------------------------------------------

const RESULT_TEXT_CHARS: usize = 1500;

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n { t.to_string() } else { format!("{}…", crate::text::head(t, n)) }
}

/// One stream-json line as zero or more chat events (`k` = prompt | text | tool | tool_result | result).
pub fn chat_events(ev: &Value) -> Vec<Value> {
    let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let mut out = vec![];
    match ty {
        "droids_run" => {
            let p = ev.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
            out.push(json!({"k": "prompt", "text": clip(p, 20_000)}));
        }
        "assistant" => {
            let content = ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            for b in content {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        if !t.is_empty() {
                            out.push(json!({"k": "text", "text": t}));
                        }
                    }
                    Some("tool_use") => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("?");
                        let inp = b.get("input").filter(|i| !i.is_null()).cloned().unwrap_or(json!({}));
                        out.push(json!({"k": "tool", "id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                            "name": name, "summary": render::tool_summary(name, &inp)}));
                    }
                    _ => {}
                }
            }
        }
        "user" => {
            let content = ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            for b in content {
                if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let text = match b.get("content") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(|x| x.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Some(Value::String(s)) => s.clone(),
                    None | Some(Value::Null) => String::new(),
                    Some(o) => o.to_string(),
                };
                let err = matches!(b.get("is_error"), Some(Value::Bool(true)));
                out.push(json!({"k": "tool_result", "id": b.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                    "error": err, "text": clip(&text, RESULT_TEXT_CHARS)}));
            }
        }
        "result" => {
            let ok = ev.get("is_error").and_then(Value::as_bool) != Some(true)
                && ev.get("subtype").and_then(Value::as_str) == Some("success");
            out.push(json!({"k": "result", "ok": ok,
                "subtype": ev.get("subtype").and_then(Value::as_str).unwrap_or(""),
                "turns": ev.get("num_turns").and_then(Value::as_i64),
                "cost": ev.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
                "secs": ev.get("duration_ms").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0}));
        }
        _ => {}
    }
    out
}

/// A run's transcript as structured chat events, a page at a time (same paging as `transcript`).
pub fn run_events(conn: Option<&Connection>, run_id: i64, after: Option<u64>, max_bytes: u64) -> Result<Value> {
    let Some(conn) = conn else { return Ok(json!({"state": "missing"})) };
    let run: Option<Run> = conn.query_row("SELECT * FROM runs WHERE id=?", [run_id], Run::from_row).optional()?;
    let Some(run) = run else { return Ok(json!({"state": "no-such-run"})) };
    let running = run.status == "running";
    let Some(log) = run.log_path.as_deref() else { return Ok(json!({"state": "pruned", "running": running})) };
    let chunk = match read_lines(Path::new(log), after, max_bytes) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"state": "missing", "running": running}));
        }
        Err(e) => return Ok(json!({"state": "unreadable", "error": e.to_string(), "running": running})),
    };
    let events: Vec<Value> = chunk
        .lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .flat_map(|ev| chat_events(&ev))
        .collect();
    Ok(json!({"state": "ok", "events": events, "next": chunk.next, "size": chunk.size,
              "skipped": chunk.skipped, "running": running}))
}

/// Everything that happened to a droid, oldest first: assignments, runs, notes and operator messages.
/// Covers the last `max_runs` runs (and anything after the oldest of them).
pub fn timeline(ctx: &Ctx, conn: Option<&Connection>, name: &str, max_runs: i64) -> Result<Option<Value>> {
    if !valid_name(name) || !ctx.list_droids().iter().any(|d| d == name) {
        return Ok(None);
    }
    let mut items: Vec<(f64, Value)> = vec![];
    let mut blocked = vec![];
    if let Some(conn) = conn {
        // `max_runs` counts real work: heartbeat check-ins ride along inside that window but never shrink it.
        let runs = db::query_runs(
            conn,
            "SELECT * FROM (SELECT * FROM runs WHERE droid=?1 AND started_at >= COALESCE(
                 (SELECT MIN(s) FROM (SELECT r.started_at AS s FROM runs r JOIN tasks t ON t.id=r.task_id
                  WHERE r.droid=?1 AND t.kind!='heartbeat' ORDER BY r.id DESC LIMIT ?2)), 0)
              ORDER BY id DESC LIMIT 500) ORDER BY id",
            rusqlite::params![name, max_runs],
        )?;
        let since = runs.first().map_or(0.0, |r| r.started_at);
        let tasks = db::query_tasks(
            conn,
            "SELECT * FROM tasks WHERE droid=? AND (created_at>=? OR status IN ('running','blocked')) ORDER BY id",
            rusqlite::params![name, since],
        )?;
        let kind_of = |id: i64| tasks.iter().find(|t| t.id == id).map(|t| t.kind.clone());
        for t in tasks.iter().filter(|t| t.kind != "heartbeat") {
            items.push((t.created_at, json!({"type": "assignment", "t": t.created_at, "task": task_json(t)})));
        }
        for t in tasks.iter().filter(|t| t.status == "blocked") {
            blocked.push(task_json(t));
        }
        for r in &runs {
            let t = db::get_task(conn, r.task_id)?;
            let mut v = run_json(r);
            v["type"] = "run".into();
            v["t"] = r.started_at.into();
            v["run_id"] = r.id.into();
            v["task_id"] = r.task_id.into();
            v["task_title"] = t.as_ref().map(|t| t.title.clone()).into();
            v["kind"] = t.as_ref().map(|t| t.kind.clone()).or_else(|| kind_of(r.task_id)).into();
            items.push((r.started_at, v));
        }
        let mut stmt = conn.prepare(
            "SELECT n.task_id, n.author, n.body, n.created_at FROM notes n JOIN tasks t ON t.id=n.task_id
             WHERE t.droid=? AND n.created_at>=? ORDER BY n.id",
        )?;
        let notes = stmt.query_map(rusqlite::params![name, since], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, f64>(3)?))
        })?;
        for n in notes {
            let (task_id, author, body, at) = n?;
            items.push((at, json!({"type": "note", "t": at, "task_id": task_id, "author": author, "body": body})));
        }
        let mut stmt = conn.prepare(
            "SELECT m.task_id, m.body, m.created_at, m.consumed_at FROM messages m JOIN tasks t ON t.id=m.task_id
             WHERE t.droid=? AND (m.created_at>=? OR m.consumed_at IS NULL) ORDER BY m.id",
        )?;
        let msgs = stmt.query_map(rusqlite::params![name, since], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?, r.get::<_, Option<f64>>(3)?))
        })?;
        for m in msgs {
            let (task_id, body, at, consumed) = m?;
            items.push((
                at,
                json!({"type": "operator", "t": at, "task_id": task_id, "body": body,
                                   "delivered": consumed.is_some()}),
            ));
        }
    }
    items.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(Some(json!({"now": db::now(), "droid": name, "items": items.into_iter().map(|i| i.1).collect::<Vec<_>>(),
                   "blocked": blocked})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write;

    fn tmp_with(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    #[test]
    fn query_decoding() {
        assert_eq!(
            parse_query("a=b%20c+d&e&f=%zz&g=%E2%82%AC"),
            vec![
                ("a".into(), "b c d".into()),
                ("e".into(), "".into()),
                ("f".into(), "%zz".into()),
                ("g".into(), "€".into()),
            ]
        );
        assert_eq!(parse_query("x=%"), vec![("x".into(), "%".into())]);
    }

    #[test]
    fn filter_defaults_and_errors() {
        let f = TaskFilter::parse("").unwrap();
        assert_eq!(f, TaskFilter::default());
        let (sql, _) = f.sql();
        assert!(sql.contains("kind!='heartbeat'"));
        assert!(TaskFilter::parse("status=bogus").is_err());
        assert!(TaskFilter::parse("kind=x").is_err());
        assert!(TaskFilter::parse("droid=../etc").is_err());
        assert!(TaskFilter::parse("limit=abc").is_err());
        assert_eq!(TaskFilter::parse("limit=99999").unwrap().limit, 500);
        let f = TaskFilter::parse("kind=heartbeat&status=all&droid=b1").unwrap();
        assert_eq!(f.kind, Some("heartbeat"));
        assert_eq!(f.status, StatusSel::All);
    }

    #[test]
    fn tail_basics() {
        let f = tmp_with(b"one\ntwo\nthr");
        let c = read_lines(f.path(), Some(0), 1024).unwrap();
        assert_eq!(c.lines, vec!["one", "two"]);
        assert_eq!(c.next, 8); // partial "thr" is held back
        let c2 = read_lines(f.path(), Some(c.next), 1024).unwrap();
        assert!(c2.lines.is_empty());
        assert_eq!(c2.next, 8);
        // shrunk file restarts
        let c3 = read_lines(f.path(), Some(9999), 1024).unwrap();
        assert_eq!(c3.lines, vec!["one", "two"]);
        assert!(c3.skipped);
    }

    #[test]
    fn tail_non_utf8_and_empty() {
        let f = tmp_with(b"ok\n\xff\xfe\nend\n");
        let c = read_lines(f.path(), Some(0), 1024).unwrap();
        assert_eq!(c.lines.len(), 3);
        assert!(c.lines[1].contains('\u{fffd}'));
        let e = tmp_with(b"");
        let c = read_lines(e.path(), None, 10).unwrap();
        assert!(c.lines.is_empty() && c.next == 0);
    }

    #[test]
    fn tail_starts_on_a_line_boundary() {
        let f = tmp_with(b"aaaa\nbbbb\ncccc\n");
        let c = read_lines(f.path(), None, 7).unwrap();
        assert!(c.skipped);
        assert_eq!(c.lines, vec!["cccc"]);
    }

    #[test]
    fn chat_events_shapes() {
        let ev = json!({"type":"assistant","message":{"content":[
            {"type":"thinking","thinking":""},
            {"type":"text","text":"  hi  "},{"type":"text","text":"   "},
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}});
        assert_eq!(
            chat_events(&ev),
            vec![json!({"k":"text","text":"hi"}), json!({"k":"tool","id":"t1","name":"Bash","summary":"Bash(ls)"})]
        );
        let big = "x".repeat(5000);
        let ev = json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t1","content":big,"is_error":true},
            {"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}]}});
        let out = chat_events(&ev);
        assert_eq!(out[0]["error"], true);
        assert_eq!(out[0]["text"].as_str().unwrap().chars().count(), RESULT_TEXT_CHARS + 1);
        assert_eq!(out[1]["text"], "a\nb");
        assert_eq!(chat_events(&json!({"type":"system"})), Vec::<Value>::new());
        assert_eq!(chat_events(&json!({"type":"user","message":{"content":"plain"}})), Vec::<Value>::new());
        let r = chat_events(
            &json!({"type":"result","subtype":"success","num_turns":3,"total_cost_usd":0.5,"duration_ms":2500}),
        );
        assert_eq!((r[0]["ok"].clone(), r[0]["secs"].clone()), (json!(true), json!(2.5)));
    }

    #[test]
    fn activity_clips_to_window() {
        let mut b = vec![0.0; 24];
        add_activity(&mut b, 100_000.0, 99_000.0, 100_000.0);
        assert_eq!(b[23], 1000.0);
        let mut b = vec![0.0; 24];
        add_activity(&mut b, 100_000.0, 0.0, 200_000.0); // wider than the window
        assert!(b.iter().all(|x| *x == 3600.0));
        let mut b = vec![0.0; 24];
        add_activity(&mut b, 100_000.0, 5.0, 10.0); // before the window
        add_activity(&mut b, 100_000.0, 60.0, 50.0); // inverted
        assert!(b.iter().all(|x| *x == 0.0));
    }

    proptest! {
        #[test]
        fn activity_conserves_clipped_duration(a in 0f64..200_000.0, d in 0f64..100_000.0) {
            let now = 150_000.0;
            let mut b = vec![0.0; 24];
            add_activity(&mut b, now, a, a + d);
            let lo = a.max(now - 86400.0);
            let hi = (a + d).min(now);
            let want = (hi - lo).max(0.0);
            prop_assert!((b.iter().sum::<f64>() - want).abs() < 1e-6);
            prop_assert!(b.iter().all(|x| *x >= 0.0 && *x <= 3600.0 + 1e-9));
        }

        #[test]
        fn chat_events_never_panics(s in ".*") {
            if let Ok(v) = serde_json::from_str::<Value>(&s) { let _ = chat_events(&v); }
            let _ = chat_events(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","input":s}]}}));
        }

        // Paging from 0 with any window at least as big as the longest line yields every line exactly once.
        #[test]
        fn paging_is_lossless(lines in proptest::collection::vec("[a-z0-9 ]{0,40}", 0..30), extra in 0u64..100, trailing in any::<bool>()) {
            let mut data = lines.join("\n").into_bytes();
            if !lines.is_empty() && trailing { data.push(b'\n'); }
            let f = tmp_with(&data);
            let max = 41 + extra;
            let mut got = vec![];
            let mut off = 0u64;
            let mut last = u64::MAX;
            for _ in 0..1000 {
                let c = read_lines(f.path(), Some(off), max).unwrap();
                prop_assert!(c.next <= c.size && c.next >= off);
                got.extend(c.lines);
                if c.next == off || c.next == last { break; }
                last = off;
                off = c.next;
            }
            let complete: Vec<String> = if trailing || lines.is_empty() { lines.clone() } else { lines[..lines.len() - 1].to_vec() };
            // a lone empty "line" without newline is not a complete line
            let expected: Vec<String> = if data.is_empty() { vec![] } else { complete };
            prop_assert_eq!(got, expected);
        }

        #[test]
        fn tail_never_panics(data in proptest::collection::vec(any::<u8>(), 0..400), after in proptest::option::of(0u64..500), max in 1u64..64) {
            let f = tmp_with(&data);
            let c = read_lines(f.path(), after, max).unwrap();
            prop_assert!(c.next <= c.size);
        }

        #[test]
        fn query_parse_never_panics(s in ".*") {
            let _ = parse_query(&s);
            let _ = TaskFilter::parse(&s);
        }

        #[test]
        fn filter_accepts_only_known_values(v in "[a-z]{0,10}") {
            let r = TaskFilter::parse(&format!("status={v}"));
            let ok = v.is_empty() || v == "active" || v == "all" || STATUSES.contains(&v.as_str());
            prop_assert_eq!(r.is_ok(), ok);
        }
    }
}
