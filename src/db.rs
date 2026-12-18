//! SQLite schema (tasks, runs, notes, messages), migrations and queries.

use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::paths::Ctx;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    droid         TEXT NOT NULL,
    title         TEXT NOT NULL,
    body          TEXT NOT NULL DEFAULT '',
    kind          TEXT NOT NULL DEFAULT 'task',      -- task | goal (coordinator-run)
    status        TEXT NOT NULL DEFAULT 'pending',   -- pending|running|done|failed|blocked|cancelled
    priority      INTEGER NOT NULL DEFAULT 0,
    not_before    REAL NOT NULL DEFAULT 0,
    every_s       INTEGER,                           -- recurring interval
    max_iterations INTEGER,
    iterations    INTEGER NOT NULL DEFAULT 0,
    errors        INTEGER NOT NULL DEFAULT 0,        -- consecutive failed runs
    retries       INTEGER NOT NULL DEFAULT 0,        -- consecutive transient (rate limit/network) retries
    cost_usd      REAL NOT NULL DEFAULT 0,
    budget_usd    REAL,                              -- per-task cap; NULL = droid default
    session_id    TEXT,
    result        TEXT,
    parent_id     INTEGER,
    handoff       TEXT,                              -- set mid-run: hand the task to the coordinator when the run ends
    created_by    TEXT NOT NULL DEFAULT 'operator',
    created_at    REAL NOT NULL,
    updated_at    REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS tasks_due ON tasks(droid, status, not_before);

CREATE TABLE IF NOT EXISTS runs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id     INTEGER NOT NULL,
    droid       TEXT NOT NULL,
    iteration   INTEGER NOT NULL,
    status      TEXT NOT NULL DEFAULT 'running',     -- running|ok|error|killed
    started_at  REAL NOT NULL,
    ended_at    REAL,
    cost_usd    REAL NOT NULL DEFAULT 0,
    turns       INTEGER,
    session_id  TEXT,
    pid         INTEGER,
    log_path    TEXT,
    summary     TEXT
);
CREATE INDEX IF NOT EXISTS runs_task ON runs(task_id);

CREATE TABLE IF NOT EXISTS notes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id     INTEGER NOT NULL,
    author      TEXT NOT NULL,
    body        TEXT NOT NULL,
    created_at  REAL NOT NULL
);

-- operator -> droid messages, injected into the next run of the task
CREATE TABLE IF NOT EXISTS messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id     INTEGER NOT NULL,
    body        TEXT NOT NULL,
    created_at  REAL NOT NULL,
    consumed_at REAL
);
";

/// Columns added after the first release: (table, column, ddl)
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("tasks", "budget_usd", "REAL"),
    ("tasks", "retries", "INTEGER NOT NULL DEFAULT 0"),
    ("tasks", "handoff", "TEXT"),
];

/// Bumped when stored data (not just columns) changes meaning; see `migrate`.
const DATA_VERSION: i64 = 2;

pub fn connect(ctx: &Ctx) -> Result<Connection> {
    fs::create_dir_all(&ctx.home)?;
    let conn = Connection::open(ctx.db_path())?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<()> {
    for (table, col, ddl) in ADDED_COLUMNS {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols: Vec<String> = stmt.query_map([], |r| r.get::<_, String>("name"))?.collect::<Result<_, _>>()?;
        if !cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"), [])?;
        }
    }
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        // A goal used to be one droid iterating on a resumed conversation. That is now
        // simply a task; `goal` means coordinator-planned work.
        conn.execute("UPDATE tasks SET kind='task' WHERE kind='goal'", [])?;
    }
    if version < 2 {
        // Heartbeats were removed: drop their check-in tasks and everything hanging off them.
        let logs: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT log_path FROM runs WHERE log_path IS NOT NULL
                 AND task_id IN (SELECT id FROM tasks WHERE kind='heartbeat')",
            )?;
            stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?
        };
        for p in logs {
            let p = std::path::PathBuf::from(p);
            let _ = fs::remove_file(p.with_extension("stderr"));
            let _ = fs::remove_file(p);
        }
        for (table, col) in [("runs", "task_id"), ("notes", "task_id"), ("messages", "task_id"), ("tasks", "id")] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE {col} IN (SELECT id FROM tasks WHERE kind='heartbeat')"),
                [],
            )?;
        }
    }
    if version < DATA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version={DATA_VERSION}"))?;
    }
    Ok(())
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ---- rows ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub droid: String,
    pub title: String,
    pub body: String,
    pub kind: String,
    pub status: String,
    pub priority: i64,
    pub not_before: f64,
    pub every_s: Option<i64>,
    pub max_iterations: Option<i64>,
    pub iterations: i64,
    pub errors: i64,
    pub retries: i64,
    pub cost_usd: f64,
    pub budget_usd: Option<f64>,
    pub session_id: Option<String>,
    pub result: Option<String>,
    pub parent_id: Option<i64>,
    pub handoff: Option<String>,
    pub created_by: String,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Task {
    pub fn from_row(r: &Row) -> rusqlite::Result<Task> {
        Ok(Task {
            id: r.get("id")?,
            droid: r.get("droid")?,
            title: r.get("title")?,
            body: r.get("body")?,
            kind: r.get("kind")?,
            status: r.get("status")?,
            priority: r.get("priority")?,
            not_before: r.get("not_before")?,
            every_s: r.get("every_s")?,
            max_iterations: r.get("max_iterations")?,
            iterations: r.get("iterations")?,
            errors: r.get("errors")?,
            retries: r.get("retries")?,
            cost_usd: r.get("cost_usd")?,
            budget_usd: r.get("budget_usd")?,
            session_id: r.get("session_id")?,
            result: r.get("result")?,
            parent_id: r.get("parent_id")?,
            // absent on a read-only connection to a database not yet migrated
            handoff: r.get("handoff").unwrap_or(None),
            created_by: r.get("created_by")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
        })
    }

    pub fn result_str(&self) -> &str {
        self.result.as_deref().unwrap_or("")
    }

    pub fn is_recurring(&self) -> bool {
        self.every_s.is_some_and(|e| e != 0)
    }
}

#[derive(Debug, Clone)]
pub struct Run {
    pub id: i64,
    pub task_id: i64,
    pub droid: String,
    pub iteration: i64,
    pub status: String,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    pub cost_usd: f64,
    pub turns: Option<i64>,
    pub session_id: Option<String>,
    pub pid: Option<i64>,
    pub log_path: Option<String>,
    pub summary: Option<String>,
}

impl Run {
    pub fn from_row(r: &Row) -> rusqlite::Result<Run> {
        Ok(Run {
            id: r.get("id")?,
            task_id: r.get("task_id")?,
            droid: r.get("droid")?,
            iteration: r.get("iteration")?,
            status: r.get("status")?,
            started_at: r.get("started_at")?,
            ended_at: r.get("ended_at")?,
            cost_usd: r.get("cost_usd")?,
            turns: r.get("turns")?,
            session_id: r.get("session_id")?,
            pid: r.get("pid")?,
            log_path: r.get("log_path")?,
            summary: r.get("summary")?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Note {
    pub id: i64,
    pub task_id: i64,
    pub author: String,
    pub body: String,
    pub created_at: f64,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub task_id: i64,
    pub body: String,
    pub created_at: f64,
}

pub fn query_tasks(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Task>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, Task::from_row)?.collect::<Result<_, _>>()?;
    Ok(rows)
}

pub fn query_runs(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Run>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, Run::from_row)?.collect::<Result<_, _>>()?;
    Ok(rows)
}

// ---- tasks -----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NewTask {
    pub droid: String,
    pub title: String,
    pub body: String,
    pub kind: String,
    pub priority: i64,
    pub not_before: f64,
    pub every_s: Option<i64>,
    pub max_iterations: Option<i64>,
    pub parent_id: Option<i64>,
    pub created_by: String,
}

impl NewTask {
    pub fn new(droid: &str, title: &str) -> Self {
        NewTask {
            droid: droid.into(),
            title: title.into(),
            body: String::new(),
            kind: "task".into(),
            priority: 0,
            not_before: 0.0,
            every_s: None,
            max_iterations: None,
            parent_id: None,
            created_by: "operator".into(),
        }
    }
}

pub fn add_task(conn: &Connection, t: &NewTask) -> Result<i64> {
    let ts = now();
    conn.execute(
        "INSERT INTO tasks (droid,title,body,kind,priority,not_before,every_s,max_iterations,
                            parent_id,created_by,created_at,updated_at)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            t.droid,
            t.title,
            t.body,
            t.kind,
            t.priority,
            t.not_before,
            t.every_s,
            t.max_iterations,
            t.parent_id,
            t.created_by,
            ts,
            ts
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn get_task(conn: &Connection, id: i64) -> Result<Option<Task>> {
    Ok(conn.query_row("SELECT * FROM tasks WHERE id=?", [id], Task::from_row).optional()?)
}

/// A partial update of a task row; `None` leaves a column alone.
#[derive(Debug, Clone, Default)]
pub struct Upd {
    pub droid: Option<String>,
    pub kind: Option<String>,
    pub handoff: Option<Option<String>>,
    pub status: Option<String>,
    pub not_before: Option<f64>,
    pub max_iterations: Option<Option<i64>>,
    pub iterations: Option<i64>,
    pub errors: Option<i64>,
    pub retries: Option<i64>,
    pub cost_usd: Option<f64>,
    pub budget_usd: Option<Option<f64>>,
    pub session_id: Option<Option<String>>,
    pub result: Option<Option<String>>,
}

impl Upd {
    pub fn status(s: &str) -> Self {
        Upd { status: Some(s.into()), ..Default::default() }
    }

    fn columns(&self) -> Vec<(&'static str, Value)> {
        let mut c: Vec<(&'static str, Value)> = vec![];
        if let Some(v) = &self.droid {
            c.push(("droid", v.clone().into()));
        }
        if let Some(v) = &self.kind {
            c.push(("kind", v.clone().into()));
        }
        if let Some(v) = &self.handoff {
            c.push(("handoff", v.clone().into()));
        }
        if let Some(v) = &self.status {
            c.push(("status", v.clone().into()));
        }
        if let Some(v) = self.not_before {
            c.push(("not_before", v.into()));
        }
        if let Some(v) = self.max_iterations {
            c.push(("max_iterations", v.into()));
        }
        if let Some(v) = self.iterations {
            c.push(("iterations", v.into()));
        }
        if let Some(v) = self.errors {
            c.push(("errors", v.into()));
        }
        if let Some(v) = self.retries {
            c.push(("retries", v.into()));
        }
        if let Some(v) = self.cost_usd {
            c.push(("cost_usd", v.into()));
        }
        if let Some(v) = self.budget_usd {
            c.push(("budget_usd", v.into()));
        }
        if let Some(v) = &self.session_id {
            c.push(("session_id", v.clone().into()));
        }
        if let Some(v) = &self.result {
            c.push(("result", v.clone().into()));
        }
        c.push(("updated_at", now().into()));
        c
    }
}

pub fn update_task(conn: &Connection, id: i64, upd: &Upd) -> Result<usize> {
    update_task_where(conn, id, upd, "")
}

/// Update with an extra SQL condition (e.g. "AND status!='cancelled'"); returns rows changed.
pub fn update_task_where(conn: &Connection, id: i64, upd: &Upd, cond: &str) -> Result<usize> {
    let cols = upd.columns();
    let set = cols.iter().map(|(k, _)| format!("{k}=?")).collect::<Vec<_>>().join(", ");
    let mut vals: Vec<Value> = cols.into_iter().map(|(_, v)| v).collect();
    vals.push(id.into());
    let n = conn.execute(&format!("UPDATE tasks SET {set} WHERE id=? {cond}"), params_from_iter(vals))?;
    Ok(n)
}

/// Atomically move the droid's next due task to running.
pub fn claim_next(conn: &Connection, droid: &str) -> Result<Option<Task>> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let claimed = (|| -> Result<Option<i64>> {
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM tasks WHERE droid=? AND status='pending' AND not_before<=?
                 ORDER BY priority DESC, not_before ASC, id ASC LIMIT 1",
                params![droid, now()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            conn.execute("UPDATE tasks SET status='running', updated_at=? WHERE id=?", params![now(), id])?;
        }
        Ok(id)
    })();
    match claimed {
        Ok(id) => {
            conn.execute_batch("COMMIT")?;
            match id {
                Some(id) => get_task(conn, id),
                None => Ok(None),
            }
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn add_note(conn: &Connection, task_id: i64, author: &str, body: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO notes (task_id,author,body,created_at) VALUES (?,?,?,?)",
        params![task_id, author, body, now()],
    )?;
    Ok(())
}

/// The last `limit` notes of a task, oldest first.
pub fn notes(conn: &Connection, task_id: i64, limit: i64) -> Result<Vec<Note>> {
    let mut stmt =
        conn.prepare("SELECT * FROM (SELECT * FROM notes WHERE task_id=? ORDER BY id DESC LIMIT ?) ORDER BY id ASC")?;
    let rows = stmt
        .query_map(params![task_id, limit], |r| {
            Ok(Note {
                id: r.get("id")?,
                task_id: r.get("task_id")?,
                author: r.get("author")?,
                body: r.get("body")?,
                created_at: r.get("created_at")?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

pub fn add_message(conn: &Connection, task_id: i64, body: &str) -> Result<()> {
    conn.execute("INSERT INTO messages (task_id,body,created_at) VALUES (?,?,?)", params![task_id, body, now()])?;
    Ok(())
}

fn messages(conn: &Connection, task_id: i64) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare("SELECT * FROM messages WHERE task_id=? AND consumed_at IS NULL ORDER BY id")?;
    let rows = stmt
        .query_map([task_id], |r| {
            Ok(Message {
                id: r.get("id")?,
                task_id: r.get("task_id")?,
                body: r.get("body")?,
                created_at: r.get("created_at")?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Unread operator messages for a task, without consuming them.
pub fn pending_messages(conn: &Connection, task_id: i64) -> Result<Vec<Message>> {
    messages(conn, task_id)
}

/// Unread operator messages for a task, marked as read.
pub fn take_messages(conn: &Connection, task_id: i64) -> Result<Vec<Message>> {
    let rows = messages(conn, task_id)?;
    if !rows.is_empty() {
        let q = vec!["?"; rows.len()].join(",");
        let mut vals: Vec<Value> = vec![now().into()];
        vals.extend(rows.iter().map(|m| Value::from(m.id)));
        conn.execute(&format!("UPDATE messages SET consumed_at=? WHERE id IN ({q})"), params_from_iter(vals))?;
    }
    Ok(rows)
}

// ---- runs ------------------------------------------------------------------------

pub fn start_run(conn: &Connection, task_id: i64, droid: &str, iteration: i64, log_path: &str) -> Result<i64> {
    conn.execute(
        "INSERT INTO runs (task_id,droid,iteration,started_at,log_path) VALUES (?,?,?,?,?)",
        params![task_id, droid, iteration, now(), log_path],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn set_run_pid(conn: &Connection, run_id: i64, pid: u32) -> Result<()> {
    conn.execute("UPDATE runs SET pid=? WHERE id=?", params![pid, run_id])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn finish_run(
    conn: &Connection,
    run_id: i64,
    status: &str,
    cost: f64,
    turns: Option<i64>,
    session_id: Option<&str>,
    summary: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE runs SET status=?, ended_at=?, cost_usd=?, turns=?, session_id=?, summary=? WHERE id=?",
        params![status, now(), cost, turns, session_id, summary, run_id],
    )?;
    Ok(())
}

pub fn runs_for(conn: &Connection, task_id: i64) -> Result<Vec<Run>> {
    query_runs(conn, "SELECT * FROM runs WHERE task_id=? ORDER BY id", [task_id])
}
