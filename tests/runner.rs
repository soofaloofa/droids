//! Runner state machine, exercised against a fake `claude` binary.

mod common;

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use common::{Home, fakebin};
use droids::config;
use droids::daemon::Daemon;
use droids::db::{self, Upd};
use droids::prompts;
use droids::runner::{self, Outcome};

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn task_completes_with_final_message() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    h.cli(&["give", "b1", "hello"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "done");
    assert_eq!(t.result.as_deref(), Some("result plain"));
    assert_eq!(t.iterations, 1);
    assert!(approx(t.cost_usd, 0.5));
    assert_eq!(h.events()[0], "done");
}

#[test]
fn droid_done_via_cli() {
    let h = Home::new();
    h.set_mode("done", &[]);
    h.cli(&["give", "b1", "hello"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "done");
    assert_eq!(t.result.as_deref(), Some("done via fake"));
    assert_eq!(h.calls()[0].task, t.id.to_string());
    let n = &h.notifications()[0];
    assert_eq!(n.0, "done");
    assert_eq!(n.4, "done via fake");
}

#[test]
fn unfinished_roadmap_keeps_a_task_going_until_the_cap() {
    let h = Home::new();
    h.set_mode("plan", &[("goal_interval", "\"0s\"")]);
    h.cli(&["give", "b1", "keep going", "--max-iterations", "2"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "pending"); // two unticked items
    assert!(h.events().is_empty());
    h.set_mode("plain", &[("goal_interval", "\"0s\"")]);
    let t2 = h.run_once("b1");
    assert_eq!(t2.status, "blocked");
    assert!(t2.result_str().contains("iteration cap"));
    assert_eq!(h.calls()[1].arg("--resume"), None, "every run is a fresh session");
    assert_eq!(h.events().last().unwrap(), "blocked");
    // an operator message reopens it and extends the cap
    h.cli(&["msg", &t.id.to_string(), "carry", "on"]);
    let t3 = h.task(t.id);
    assert_eq!(t3.status, "pending");
    assert!(t3.max_iterations.unwrap() > 2);
    h.run_once("b1");
    assert!(h.calls()[2].arg("-p").unwrap().contains("carry on"));
}

#[test]
fn block_and_snooze() {
    let h = Home::new();
    h.set_mode("block", &[]);
    h.cli(&["give", "b1", "needs input"]);
    assert_eq!(h.run_once("b1").status, "blocked");
    h.set_mode("snooze", &[]);
    h.cli(&["give", "b1", "later"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "pending");
    assert!(t.not_before > db::now() + 3500.0);
}

#[test]
fn errors_back_off_then_fail() {
    let h = Home::new();
    h.set_mode("error", &[("max_errors", "2")]);
    h.cli(&["give", "b1", "flaky"]);
    let t = h.run_once("b1");
    assert_eq!((t.status.as_str(), t.errors), ("pending", 1));
    assert!(t.not_before > db::now());
    db::update_task(&h.conn(), t.id, &Upd { not_before: Some(0.0), ..Default::default() }).unwrap();
    let t = h.run_once("b1");
    assert_eq!((t.status.as_str(), t.errors), ("failed", 2));
    assert_eq!(h.events().last().unwrap(), "failed");
}

#[test]
fn rate_limit_is_not_an_error() {
    let h = Home::new();
    h.set_mode("ratelimit", &[]);
    h.cli(&["give", "b1", "busy"]);
    let t = h.run_once("b1");
    assert_eq!((t.status.as_str(), t.errors, t.iterations), ("pending", 0, 0));
    assert_eq!(t.not_before, 4102444800.0); // resetsAt from the rate limit event
    assert!(h.events().is_empty());
}

#[test]
fn recurring_task_reschedules_fresh() {
    let h = Home::new();
    h.set_mode("done", &[]);
    h.cli(&["give", "b1", "daily", "--every", "1d"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "pending");
    assert!(t.session_id.is_none());
    assert!(t.not_before > db::now() + 86000.0);
}

#[test]
fn budget_blocks_unfinished_task() {
    let h = Home::new();
    h.set_mode("plan", &[("goal_interval", "\"0s\""), ("task_budget_usd", "0.6")]);
    h.cli(&["give", "b1", "pricey"]);
    assert_eq!(h.run_once("b1").status, "pending"); // $0.50 spent
    h.set_mode("plain", &[("goal_interval", "\"0s\""), ("task_budget_usd", "0.6")]);
    assert_eq!(h.run_once("b1").status, "blocked"); // $1.00 >= $0.60
}

#[test]
fn delegation_records_parent() {
    let h = Home::new();
    h.cli(&["new", "b2"]);
    h.cli(&["give", "b1", "parent"]);
    h.cli_as(&h.as_droid("b1", "1"), &["give", "b2", "child"]);
    let child = h.task(2);
    assert_eq!(child.droid, "b2");
    assert_eq!(child.parent_id, Some(1));
    assert_eq!(child.created_by, "b1");
}

#[test]
fn chat_actor_counts_as_operator() {
    let h = Home::new();
    let ctx = droids::paths::Ctx { actor: Some("operator".into()), droid_name: Some("b1".into()), ..h.ctx.clone() };
    h.cli_as(&ctx, &["give", "b1", "from chat"]);
    let t = h.task(1);
    assert_eq!(t.created_by, "operator");
    assert_eq!(t.parent_id, None);
}

#[test]
fn give_at_schedules_future() {
    let h = Home::new();
    assert_eq!(h.cli(&["give", "b1", "later", "--at", "2099-01-01 09:00"]), 0);
    assert!(h.task(1).not_before > db::now() + 86400.0);
}

#[test]
fn memory_and_standing_in_system_prompt() {
    let h = Home::new();
    std::fs::write(h.ctx.droid_dir("b1").join("memory.md"), "# b1 memory\n- repo uses pnpm\n").unwrap();
    h.cli(&["standing", "b1", "watch", "the", "CI"]);
    let cfg = config::load(&h.ctx, "b1", false).unwrap();
    for chat in [false, true] {
        let sp = prompts::system_prompt(&cfg, chat);
        assert!(sp.contains("repo uses pnpm"));
        assert!(sp.contains("- watch the CI"));
        assert!(sp.contains("Permanent rules from the operator"));
    }
}

#[test]
fn standing_orders_are_rules_on_every_run_not_tasks() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    h.cli(&["standing", "b1", "never", "push", "to", "main"]);
    h.cli(&["give", "b1", "fix the build"]);
    h.run_once("b1");
    let calls = h.calls();
    let c = &calls[0];
    assert!(c.arg("--append-system-prompt").unwrap().contains("- never push to main"));
    assert!(!c.arg("-p").unwrap().contains("never push to main"));
    // standing orders alone never create work
    assert_eq!(h.conn().query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn empty_standing_orders_leave_no_section() {
    let h = Home::new();
    let sp = prompts::system_prompt(&config::load(&h.ctx, "b1", false).unwrap(), false);
    assert!(!sp.contains("## Standing orders"));
}

#[test]
fn bad_config_reports_error() {
    let h = Home::new();
    let f = h.ctx.droid_dir("b1").join("droid.toml");
    let text = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, text.replace("permission_mode = \"auto\"", "permission_mode = \"yolo\"")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_droid"))
        .args(["give", "b1", "x"])
        .env("DROIDS_HOME", h.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("permission_mode"));
}

#[test]
fn old_database_is_migrated() {
    let h = Home::new();
    let old_schema: String = db::SCHEMA.lines().filter(|l| !l.contains("budget_usd")).collect::<Vec<_>>().join("\n");
    let conn = rusqlite::Connection::open(h.ctx.db_path()).unwrap();
    conn.execute_batch(&old_schema).unwrap();
    drop(conn);
    let conn = h.conn();
    let mut stmt = conn.prepare("PRAGMA table_info(tasks)").unwrap();
    let cols: Vec<String> = stmt.query_map([], |r| r.get("name")).unwrap().map(Result::unwrap).collect();
    assert!(cols.contains(&"budget_usd".to_string()));
}

// ---- regressions from code review ---------------------------------------------

#[test]
fn settled_task_still_notifies_when_run_errors() {
    let h = Home::new();
    h.set_mode("block+error", &[]);
    h.cli(&["give", "b1", "needs creds"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "blocked");
    assert_eq!(t.result.as_deref(), Some("block via fake"));
    assert_eq!(h.events(), ["blocked"]);
}

#[test]
fn recurring_reschedules_even_if_run_errors_after_done() {
    let h = Home::new();
    h.set_mode("done+error", &[]);
    h.cli(&["give", "b1", "hourly", "--every", "1h"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "pending");
    assert!(t.not_before > db::now() + 3500.0);
}

#[test]
fn recurring_cost_is_per_occurrence() {
    let h = Home::new();
    h.set_mode("done", &[("task_budget_usd", "0.6")]);
    h.cli(&["give", "b1", "daily", "--every", "1d"]);
    for _ in 0..3 {
        let t = h.run_once("b1");
        assert_eq!(t.status, "pending");
        assert_eq!(t.cost_usd, 0.0);
        db::update_task(&h.conn(), t.id, &Upd { not_before: Some(0.0), ..Default::default() }).unwrap();
    }
}

#[test]
fn snoozing_task_still_hits_iteration_cap() {
    let h = Home::new();
    h.set_mode("snooze", &[]);
    h.cli(&["give", "b1", "snoozer", "--max-iterations", "2"]);
    assert_eq!(h.run_once("b1").status, "pending");
    db::update_task(&h.conn(), 1, &Upd { not_before: Some(0.0), ..Default::default() }).unwrap();
    let t = h.run_once("b1");
    assert_eq!(t.status, "blocked");
    assert!(t.result_str().contains("iteration cap"));
}

#[test]
fn error_text_mentioning_429_is_a_real_failure() {
    let h = Home::new();
    h.set_mode_with(
        "error",
        "b1",
        &[("max_errors", "1")],
        &[("FAKE_ERROR", "expected 429 got 500; rate limit tests failed")],
    );
    h.cli(&["give", "b1", "x"]);
    assert_eq!(h.run_once("b1").status, "failed");
}

#[test]
fn transient_retries_are_bounded() {
    let h = Home::new();
    h.set_mode("ratelimit", &[]);
    h.cli(&["give", "b1", "x"]);
    db::update_task(&h.conn(), 1, &Upd { retries: Some(runner::MAX_TRANSIENT_RETRIES), ..Default::default() }).unwrap();
    let t = h.run_once("b1");
    assert_eq!((t.status.as_str(), t.errors), ("pending", 1)); // now counted as a real failure
}

#[test]
fn at_sign_in_messages_is_text() {
    let h = Home::new();
    h.cli(&["give", "b1", "x"]);
    assert_eq!(h.cli(&["msg", "1", "@bob", "please", "retry"]), 0);
    let body: String = h.conn().query_row("SELECT body FROM messages", [], |r| r.get(0)).unwrap();
    assert_eq!(body, "@bob please retry");
}

#[test]
fn message_during_run_reopens_task() {
    let h = Home::new();
    h.set_mode("msg", &[]); // the message arrives after the prompt was built
    h.cli(&["give", "b1", "x"]);
    let t = h.run_once("b1");
    assert_eq!(t.status, "pending");
    h.set_mode("plain", &[]);
    h.run_once("b1");
    assert!(h.calls()[1].arg("-p").unwrap().contains("also do y"));
}

#[test]
fn bare_done_keeps_final_message() {
    let h = Home::new();
    h.cli(&["give", "b1", "q"]);
    let conn = h.conn();
    let task = db::claim_next(&conn, "b1").unwrap().unwrap();
    // no summary: the answer is in the final prose
    assert_eq!(h.cli_as(&h.as_droid("b1", &task.id.to_string()), &["done"]), 0);
    let run_id = db::start_run(&conn, task.id, "b1", 1, "/dev/null").unwrap();
    let cfg = config::load(&h.ctx, "b1", false).unwrap();
    runner::finalize(&h.ctx, &conn, &cfg, task.id, run_id, &Outcome::ok("the answer is 4"), None).unwrap();
    assert_eq!(h.task(task.id).result.as_deref(), Some("the answer is 4"));
}

#[test]
fn recover_kills_orphaned_claude() {
    let h = Home::new();
    let mut child = Command::new(fakebin().join("claude"))
        .args(["-p", "x", "--output-format", "stream-json"])
        .env("FAKE_MODE", "sleep")
        .env_remove("FAKE_LOG")
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    h.cli(&["give", "b1", "x"]);
    let conn = h.conn();
    db::claim_next(&conn, "b1").unwrap();
    let run_id = db::start_run(&conn, 1, "b1", 1, "/dev/null").unwrap();
    db::set_run_pid(&conn, run_id, child.id()).unwrap();
    thread::sleep(Duration::from_millis(300));
    Daemon::new(&h.ctx, None).unwrap().recover().unwrap();
    assert!(!child.wait().unwrap().success());
    assert_eq!(h.task(1).status, "pending");
}

#[test]
fn droid_cannot_undo_cancel() {
    let h = Home::new();
    h.cli(&["give", "b1", "x"]);
    h.cli(&["cancel", "1"]);
    assert_eq!(h.cli_as(&h.as_droid("b1", "1"), &["done", "finished anyway"]), 2);
    assert_eq!(h.task(1).status, "cancelled");
}

#[test]
fn run_budget_capped_by_task_budget() {
    let h = Home::new();
    h.set_mode("plain", &[("max_budget_usd", "5.0")]);
    h.cli(&["give", "b1", "cheap", "--budget", "0.30"]);
    h.run_once("b1");
    assert_eq!(h.calls()[0].arg("--max-budget-usd"), Some("0.30"));
}

#[test]
fn cancel_kills_running_process() {
    let h = Home::new();
    h.set_mode("sleep", &[]);
    h.cli(&["give", "b1", "hang"]);
    let task = db::claim_next(&h.conn(), "b1").unwrap().unwrap();
    let ctx = h.ctx.clone();
    let t = task.clone();
    let run = thread::spawn(move || {
        let conn = db::connect(&ctx).unwrap();
        runner::execute(&ctx, &conn, &t, &AtomicBool::new(false)).unwrap()
    });
    thread::sleep(Duration::from_secs(1));
    h.cli(&["cancel", &task.id.to_string()]);
    let out = run.join().unwrap().unwrap();
    assert_eq!(out.killed.as_deref(), Some("cancel"));
    let r = &db::runs_for(&h.conn(), task.id).unwrap()[0];
    assert_eq!(r.status, "killed");
    assert_eq!(h.task(task.id).status, "cancelled");
}

#[test]
fn timeout_kills_run_and_counts_as_error() {
    let h = Home::new();
    h.set_mode("sleep", &[("run_timeout", "\"1s\"")]);
    h.cli(&["give", "b1", "hang"]);
    let t = h.run_once("b1");
    assert_eq!((t.status.as_str(), t.errors), ("pending", 1));
    let r = &db::runs_for(&h.conn(), t.id).unwrap()[0];
    assert_eq!(r.status, "killed");
    assert_eq!(r.summary.as_deref(), Some("timed out after 1s"));
}

#[test]
fn shutdown_requeues_without_counting() {
    let h = Home::new();
    h.set_mode("sleep", &[]);
    h.cli(&["give", "b1", "hang"]);
    let conn = h.conn();
    let task = db::claim_next(&conn, "b1").unwrap().unwrap();
    let out = runner::execute(&h.ctx, &conn, &task, &AtomicBool::new(true)).unwrap().unwrap();
    assert_eq!(out.killed.as_deref(), Some("shutdown"));
    let t = h.task(task.id);
    assert_eq!((t.status.as_str(), t.errors, t.iterations), ("pending", 0, 0));
}

#[test]
fn views_render_without_errors() {
    let h = Home::new();
    h.set_mode("done", &[]);
    h.cli(&["give", "b1", "hello", "--body", "details"]);
    h.run_once("b1");
    h.cli(&["give", "b1", "later", "--after", "1h", "--every", "1d"]);
    h.cli(&["goal", "crew work", "--after", "1h"]);
    for args in [
        &["list"][..],
        &["ps", "-a"],
        &["show", "b1"],
        &["show", "#1"],
        &["task", "show", "1"],
        &["task", "show", "3"],
        &["logs", "1"],
        &["logs", "b1", "--all-runs"],
        &["logs", "1", "-f"],
        &["status"],
        &["standing", "b1"],
        &["doctor"],
        &["prune", "--older", "1d"],
        &["daemon"],
    ] {
        let code = h.cli(args);
        assert!(
            code == 0 || (args[0] == "doctor" && code == 1) || (args[0] == "daemon" && code == 3),
            "{args:?} exited {code}"
        );
    }
    assert_eq!(h.cli(&["nonsense"]), 2);
    assert_eq!(h.cli(&["give", "nobody", "x"]), 2);
}
