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
        "created_at": t.created_at, "updated_at": t.updated_at,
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
              "blocked": blocked, "heartbeat": heartbeat}))
}

pub fn overview(ctx: &Ctx, conn: Option<&Connection>) -> Result<Value> {
    let now = db::now();
    let pid = daemon::running_pid(ctx);
    let mut droids = vec![];
    for n in ctx.list_droids() {
        droids.push(droid_json(ctx, conn, &n)?);
    }
    let (mut spend, mut needs, mut recent) = (0.0, vec![], vec![]);
    if let Some(conn) = conn {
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
    }
    Ok(json!({
        "now": now, "home": ctx.home.display().to_string(),
        "daemon": {"running": pid.is_some(), "pid": pid},
        "spend_24h": spend, "droids": droids, "needs_you": needs, "recent": recent,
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
        .map(|n| json!({"author": n.author, "body": n.body, "created_at": n.created_at}))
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

    proptest! {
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
