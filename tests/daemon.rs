//! The daemon's tick loop, pruning, and the removal of heartbeats.

mod common;

use std::collections::HashSet;

use common::Home;
use droids::daemon::{self, Daemon};
use droids::db::{self, NewTask};

#[test]
fn daemon_tick_runs_queued_work_and_skips_paused() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    h.cli(&["give", "b1", "work"]);
    h.cli(&["new", "b2"]);
    h.set_mode_with("plain", "b2", &[], &[]);
    h.cli(&["give", "b2", "work"]);
    h.cli(&["pause", "b2"]);
    h.cli(&["new", "b3"]); // idle: nothing queued, so nothing runs

    let mut d = Daemon::new(&h.ctx, Some(4)).unwrap();
    d.tick().unwrap();
    assert_eq!(d.active.keys().cloned().collect::<HashSet<_>>(), HashSet::from(["b1".to_string()]));
    d.wait_all();
    d.tick().unwrap();
    assert!(d.active.is_empty(), "an idle droid is never woken on its own");

    let conn = h.conn();
    let mut q = conn.prepare("SELECT droid, kind, status FROM tasks ORDER BY id").unwrap();
    let rows: Vec<(String, String, String)> =
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    let rows: Vec<(&str, &str, &str)> = rows.iter().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())).collect();
    assert_eq!(rows, [("b1", "task", "done"), ("b2", "task", "pending")]);
}

#[test]
fn daemon_skips_broken_droid() {
    let h = Home::new();
    h.cli(&["new", "b2"]);
    std::fs::write(h.ctx.droid_dir("b2").join("droid.toml"), "this is = = not toml").unwrap();
    h.set_mode("plain", &[]);
    h.cli(&["give", "b1", "work"]);

    let mut d = Daemon::new(&h.ctx, None).unwrap();
    d.tick().unwrap();
    assert_eq!(d.active.keys().cloned().collect::<Vec<_>>(), ["b1"]);
    assert!(d.droid_errors.contains_key("b2"));
    d.wait_all();
}

#[test]
fn daemon_holds_crew_after_rate_limit() {
    let h = Home::new();
    h.set_mode("ratelimit", &[]);
    h.cli(&["give", "b1", "busy"]);
    let mut d = Daemon::new(&h.ctx, None).unwrap();
    d.tick().unwrap();
    while d.active.values().any(|t| !t.is_finished()) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    h.cli(&["give", "b1", "next"]);
    d.tick().unwrap(); // reaps the rate-limited run, then holds
    assert_eq!(d.hold_until, 4102444800.0);
    assert!(d.active.is_empty());
}

#[test]
fn prune_removes_old_logs_of_finished_tasks() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    h.cli(&["give", "b1", "old"]);
    let t = h.run_once("b1");
    let conn = h.conn();
    conn.execute("UPDATE tasks SET updated_at=0", []).unwrap();
    conn.execute("UPDATE runs SET ended_at=1", []).unwrap();
    let files = daemon::prune(&conn, 86400).unwrap();
    assert!(files >= 1);
    assert!(db::get_task(&conn, t.id).unwrap().is_some()); // tasks are kept
    assert!(db::runs_for(&conn, t.id).unwrap()[0].log_path.is_none());
}

#[test]
fn migration_drops_old_heartbeats() {
    let h = Home::new();
    h.cli(&["give", "b1", "real work"]);
    let conn = h.conn();
    let hb = db::add_task(&conn, &NewTask { kind: "heartbeat".into(), ..NewTask::new("b1", "heartbeat") }).unwrap();
    db::add_note(&conn, hb, "b1", "checked CI").unwrap();
    conn.execute("INSERT INTO runs (task_id,droid,iteration,status,started_at) VALUES (?,'b1',1,'ok',0)", [hb])
        .unwrap();
    conn.execute_batch("PRAGMA user_version=1").unwrap();
    drop(conn);

    let conn = h.conn(); // connecting migrates
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM tasks WHERE kind='heartbeat'"), 0);
    assert_eq!(count(&format!("SELECT COUNT(*) FROM runs WHERE task_id={hb}")), 0);
    assert_eq!(count(&format!("SELECT COUNT(*) FROM notes WHERE task_id={hb}")), 0);
    assert_eq!(count("SELECT COUNT(*) FROM tasks"), 1);
}

#[test]
fn legacy_heartbeat_keys_are_ignored() {
    let h = Home::new();
    h.set_mode(
        "plain",
        &[
            ("heartbeat", "\"30m\""),
            ("heartbeat_model", "\"haiku\""),
            ("heartbeat_budget_usd", "0.25"),
            ("active_hours", "\"08:00-20:00\""),
        ],
    );
    droids::config::load(&h.ctx, "b1", false).unwrap();
    assert_eq!(h.cli(&["show", "b1"]), 0);
}
