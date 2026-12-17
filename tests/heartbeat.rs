//! Heartbeat scheduling and the daemon's tick loop.

mod common;

use std::collections::HashSet;

use chrono::{Local, Timelike};
use common::Home;
use droids::config;
use droids::daemon::{self, Daemon};
use droids::db::{self, Upd};

#[test]
fn heartbeat_off_by_default() {
    let h = Home::new();
    let cfg = config::load(&h.ctx, "b1", false).unwrap();
    assert!(!daemon::heartbeat_due(&h.conn(), &cfg, None).unwrap());
}

#[test]
fn heartbeat_due_and_interval() {
    let h = Home::new();
    h.set_mode("plain", &[("heartbeat", "\"30m\"")]);
    let (conn, cfg) = (h.conn(), config::load(&h.ctx, "b1", false).unwrap());
    assert!(daemon::heartbeat_due(&conn, &cfg, None).unwrap());
    let tid = daemon::enqueue_heartbeat(&conn, "b1").unwrap();
    assert!(!daemon::heartbeat_due(&conn, &cfg, None).unwrap()); // one open heartbeat at a time
    db::update_task(&conn, tid, &Upd::status("done")).unwrap();
    assert!(!daemon::heartbeat_due(&conn, &cfg, None).unwrap()); // just ran
    assert!(daemon::heartbeat_due(&conn, &cfg, Some(db::now() + 1801.0)).unwrap());
}

#[test]
fn heartbeat_respects_pause_and_active_hours() {
    let h = Home::new();
    h.set_mode("plain", &[("heartbeat", "\"30m\"")]);
    let cfg = config::load(&h.ctx, "b1", false).unwrap();
    std::fs::write(cfg.dir.join("paused"), "").unwrap();
    assert!(!daemon::heartbeat_due(&h.conn(), &cfg, None).unwrap());
    std::fs::remove_file(cfg.dir.join("paused")).unwrap();
    let hour = Local::now().hour();
    let off = format!("\"{:02}:00-{:02}:00\"", (hour + 2) % 24, (hour + 3) % 24);
    h.set_mode("plain", &[("heartbeat", "\"30m\""), ("active_hours", &off)]);
    let cfg = config::load(&h.ctx, "b1", false).unwrap();
    assert!(!daemon::heartbeat_due(&h.conn(), &cfg, None).unwrap());
}

#[test]
fn heartbeat_run_uses_cheap_model_fresh_session() {
    let h = Home::new();
    h.set_mode(
        "plain",
        &[
            ("heartbeat", "\"30m\""),
            ("model", "\"opus\""),
            ("heartbeat_model", "\"haiku\""),
            ("heartbeat_budget_usd", "0.25"),
        ],
    );
    h.cli(&["standing", "b1", "check", "open", "PRs"]);
    h.cli(&["give", "b1", "blocked thing"]);
    let conn = h.conn();
    db::update_task(&conn, 1, &Upd { result: Some(Some("need creds".into())), ..Upd::status("blocked") }).unwrap();
    let hb = daemon::enqueue_heartbeat(&conn, "b1").unwrap();
    db::update_task(&conn, hb, &Upd { session_id: Some(Some("should-not-resume".into())), ..Default::default() })
        .unwrap();
    let t = h.run_once("b1");
    assert_eq!((t.kind.as_str(), t.status.as_str()), ("heartbeat", "done"));
    let calls = h.calls();
    let c = &calls[0];
    assert_eq!(c.arg("--model"), Some("haiku"));
    assert_eq!(c.arg("--max-budget-usd"), Some("0.25"));
    assert_eq!(c.arg("--resume"), None);
    let prompt = c.arg("-p").unwrap();
    assert!(prompt.contains("check open PRs"));
    assert!(prompt.contains("#1 task blocked"));
    assert!(prompt.contains("need creds"));
    assert!(h.events().is_empty()); // heartbeat "done" is not newsworthy
}

#[test]
fn heartbeat_can_queue_work() {
    let h = Home::new();
    h.set_mode("give", &[("heartbeat", "\"30m\"")]);
    daemon::enqueue_heartbeat(&h.conn(), "b1").unwrap();
    let hb = h.run_once("b1");
    let child = db::query_tasks(&h.conn(), "SELECT * FROM tasks WHERE kind='task'", []).unwrap().remove(0);
    assert_eq!(child.parent_id, Some(hb.id));
    assert_eq!(child.created_by, "b1");
}

#[test]
fn daemon_tick_runs_heartbeat_when_idle_and_skips_paused() {
    let h = Home::new();
    h.set_mode("plain", &[("heartbeat", "\"30m\"")]);
    h.cli(&["new", "b2"]);
    h.set_mode_with("plain", "b2", &[], &[]);
    h.cli(&["give", "b2", "work"]);
    h.cli(&["pause", "b2"]);

    let mut d = Daemon::new(&h.ctx, Some(4)).unwrap();
    d.tick().unwrap();
    assert_eq!(d.active.keys().cloned().collect::<HashSet<_>>(), HashSet::from(["b1".to_string()]));
    d.wait_all();

    let mut stmt = h.conn();
    let rows: Vec<(String, String, String)> = {
        let s = &mut stmt;
        let mut q = s.prepare("SELECT droid, kind, status FROM tasks ORDER BY id").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
    };
    let rows: Vec<(&str, &str, &str)> = rows.iter().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())).collect();
    assert_eq!(rows, [("b2", "task", "pending"), ("b1", "heartbeat", "done")]);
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
fn prune_removes_old_heartbeats_and_logs() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    for _ in 0..2 {
        daemon::enqueue_heartbeat(&h.conn(), "b1").unwrap();
        h.run_once("b1");
    }
    h.cli(&["give", "b1", "keep me"]);
    let t = h.run_once("b1");
    let conn = h.conn();
    conn.execute("UPDATE tasks SET updated_at=0", []).unwrap();
    conn.execute("UPDATE runs SET ended_at=1", []).unwrap();
    let (hb, files) = daemon::prune(&conn, 86400).unwrap();
    assert_eq!(hb, 1); // the latest heartbeat survives: it anchors the schedule
    assert!(files >= 2);
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM tasks WHERE kind='heartbeat'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    assert!(db::get_task(&conn, t.id).unwrap().is_some()); // real tasks are kept
    assert!(db::runs_for(&conn, t.id).unwrap()[0].log_path.is_none());
}
