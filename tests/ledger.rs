//! Task files (instructions + ledger), fresh runs, the roadmap, goals and the coordinator.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::Home;
use droids::db::{self, Upd};
use droids::ledger::{self, COORDINATOR};

const FAST: &[(&str, &str)] = &[("goal_interval", "\"0s\"")];

fn instructions(h: &Home, id: i64) -> String {
    ledger::read_instructions(&h.ctx, id)
}

fn notes(h: &Home, id: i64) -> Vec<String> {
    db::notes(&h.conn(), id, 100).unwrap().into_iter().map(|n| format!("{}: {}", n.author, n.body)).collect()
}

/// Run whichever droid holds the goal now.
fn step(h: &Home, id: i64) -> db::Task {
    let droid = h.task(id).droid;
    h.run_once(&droid)
}

#[test]
fn task_gets_files_and_every_run_sees_them_fresh() {
    let h = Home::new();
    h.set_mode("plain", &[]);
    h.cli(&["give", "b1", "fix the build", "--body", "use the staging cluster"]);
    let ip = ledger::instructions_path(&h.ctx, 1);
    let text = instructions(&h, 1);
    assert!(text.contains("fix the build") && text.contains("use the staging cluster"), "{text}");
    assert_eq!(fs::metadata(&ip).unwrap().permissions().mode() & 0o777, 0o444, "read-only to droids");
    assert!(ledger::ledger_path(&h.ctx, 1).exists());

    h.run_once("b1");
    let c = &h.calls()[0];
    let prompt = c.arg("-p").unwrap();
    assert!(prompt.contains("use the staging cluster") && prompt.contains("## Ledger (ledger.md)"), "{prompt}");
    assert_eq!(c.arg("--resume"), None);
    let dir = ledger::task_dir(&h.ctx, 1).display().to_string();
    assert!(c.args.windows(2).any(|w| w[0] == "--add-dir" && w[1] == dir));
    assert!(c.arg("--allowedTools").unwrap().contains(&format!("Edit(/{}/ledger.md)", dir)));
    assert!(c.arg("--disallowedTools").unwrap().contains(&format!("Edit(/{}/instructions.md)", dir)));
}

#[test]
fn operator_messages_stay_in_instructions_for_every_later_run() {
    let h = Home::new();
    h.set_mode("plan", FAST);
    h.cli(&["give", "b1", "long job", "--max-iterations", "10"]);
    h.run_once("b1");
    h.cli(&["msg", "1", "never", "touch", "prod"]);
    assert!(instructions(&h, 1).contains("never touch prod"));
    assert_eq!(
        fs::metadata(ledger::instructions_path(&h.ctx, 1)).unwrap().permissions().mode() & 0o777,
        0o444,
        "still read-only after an append"
    );
    h.set_mode("plain", FAST);
    for _ in 0..4 {
        h.run_once("b1");
    }
    // the correction was delivered once as "new", but is still in front of the droid every run
    let calls = h.calls();
    for c in &calls[1..] {
        assert!(c.arg("-p").unwrap().contains("never touch prod"));
    }
    assert!(calls[1].arg("-p").unwrap().contains("New from the operator"));
    assert!(!calls[2].arg("-p").unwrap().contains("New from the operator"));
}

#[test]
fn roadmap_drives_completion() {
    let h = Home::new();
    h.set_mode("plan", FAST);
    h.cli(&["give", "b1", "two steps"]);
    assert_eq!(h.run_once("b1").status, "pending");
    h.set_mode("tick", FAST);
    assert_eq!(h.run_once("b1").status, "pending"); // 1 of 2
    let t = h.run_once("b1");
    assert_eq!(t.status, "done"); // 2 of 2
    assert_eq!(t.iterations, 3);
    assert!(h.calls()[1].arg("-p").unwrap().contains("Roadmap: 0 of 2 done. Next: **one**"));
}

#[test]
fn a_run_that_leaves_the_ledger_alone_is_flagged() {
    let h = Home::new();
    h.set_mode("plan", FAST);
    h.cli(&["give", "b1", "x"]);
    h.run_once("b1");
    h.set_mode("plain", FAST);
    h.run_once("b1");
    assert!(notes(&h, 1).iter().any(|n| n.contains("without updating ledger.md")), "{:?}", notes(&h, 1));
}

#[test]
fn recurring_occurrence_starts_with_a_fresh_ledger() {
    let h = Home::new();
    h.set_mode("plan+done", &[]);
    h.cli(&["give", "b1", "daily", "--every", "1d"]);
    h.run_once("b1");
    let led = ledger::read_ledger(&h.ctx, 1);
    assert!(!led.contains("- [ ] one"), "{led}");
    assert!(ledger::task_dir(&h.ctx, 1).join("ledger.prev.md").exists());
}

#[test]
fn goal_runs_serially_through_the_crew() {
    let h = Home::new();
    h.cli(&["new", "b2"]);
    h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "@b1 build it|@b2 ship it")]);
    h.set_mode_with("tick", "b1", FAST, &[]);
    h.set_mode_with("tick", "b2", FAST, &[]);
    assert_eq!(h.cli(&["goal", "ship the feature"]), 0);
    let g = h.task(1);
    assert_eq!((g.kind.as_str(), g.droid.as_str()), ("goal", COORDINATOR));

    let t = step(&h, 1); // coordinator plans
    assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", "b1"));
    let plan_prompt = h.calls()[0].arg("-p").unwrap().to_string();
    assert!(plan_prompt.contains("Plan this goal") && plan_prompt.contains("@b2"), "{plan_prompt}");

    let t = step(&h, 1); // b1 does its item
    assert_eq!(t.droid, "b2");
    assert!(h.calls()[1].arg("-p").unwrap().contains("Your item: @b1 build it"));
    let t = step(&h, 1); // b2 does its item: roadmap complete, back to the coordinator
    assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", COORDINATOR));

    h.set_mode_with("plain", COORDINATOR, FAST, &[]);
    let t = step(&h, 1); // coordinator closes it
    assert_eq!(t.status, "done");
    assert!(h.calls()[3].arg("-p").unwrap().contains("Every roadmap item is ticked"));
    assert_eq!(h.events(), ["done"]);
    let runs: Vec<String> = db::runs_for(&h.conn(), 1).unwrap().into_iter().map(|r| r.droid).collect();
    assert_eq!(runs, [COORDINATOR, "b1", "b2", COORDINATOR]);
}

#[test]
fn worker_on_its_item_for_several_runs_keeps_it() {
    let h = Home::new();
    h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "@b1 big item")]);
    h.set_mode("plain", FAST);
    h.cli(&["goal", "g"]);
    step(&h, 1);
    for _ in 0..2 {
        let t = step(&h, 1);
        assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", "b1"));
    }
}

#[test]
fn worker_block_fail_or_done_hands_the_goal_back() {
    for mode in ["block", "fail", "done"] {
        let h = Home::new();
        h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "@b1 item")]);
        h.set_mode(mode, FAST);
        h.cli(&["goal", "g"]);
        step(&h, 1);
        let t = step(&h, 1);
        assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", COORDINATOR), "{mode}");
        assert!(t.handoff.is_none());
        assert!(notes(&h, 1).iter().any(|n| n.starts_with("b1: ")), "{mode}: {:?}", notes(&h, 1));
        assert!(h.events().is_empty(), "{mode}: the operator isn't interrupted for a worker's report");
        // the coordinator now sees a hand-back brief
        h.set_mode_with("plain", COORDINATOR, FAST, &[]);
        let t = step(&h, 1);
        assert!(h.calls()[2].arg("-p").unwrap().contains("handed this goal back"), "{mode}");
        assert_eq!(t.droid, "b1", "{mode}: re-dispatched to the unticked item's droid");
    }
}

#[test]
fn coordinator_must_assign_to_a_real_droid() {
    let h = Home::new();
    h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "@ghost do it")]);
    h.cli(&["goal", "g"]);
    let t = step(&h, 1);
    assert_eq!(t.status, "blocked");
    assert!(t.result_str().contains("@ghost"));
    let h = Home::new();
    h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "nobody named")]);
    h.cli(&["goal", "g"]);
    assert_eq!(step(&h, 1).status, "blocked");
    let h = Home::new();
    h.set_mode_with("plain", COORDINATOR, FAST, &[]);
    h.cli(&["goal", "g"]);
    let t = step(&h, 1);
    assert_eq!(t.status, "blocked");
    assert!(t.result_str().contains("without writing a roadmap"));
    // the operator's reply goes to the coordinator
    h.cli(&["msg", "1", "plan it with b1"]);
    let t = h.task(1);
    assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", COORDINATOR));
}

#[test]
fn worker_rewriting_the_plan_wakes_the_coordinator() {
    let h = Home::new();
    h.set_mode_with("plan", COORDINATOR, FAST, &[("FAKE_PLAN", "@b1 a|@b1 b")]);
    h.set_mode_with("plan", "b1", FAST, &[("FAKE_PLAN", "@b1 a|@b1 b|@b1 c")]);
    h.cli(&["goal", "g"]);
    step(&h, 1);
    let t = step(&h, 1);
    assert_eq!(t.droid, COORDINATOR);
    assert!(notes(&h, 1).iter().any(|n| n.contains("changed the roadmap")));
}

#[test]
fn escalate_turns_a_task_into_a_goal() {
    let h = Home::new();
    h.set_mode("escalate", FAST);
    h.cli(&["give", "b1", "too big"]);
    let t = h.run_once("b1");
    assert_eq!((t.kind.as_str(), t.droid.as_str(), t.status.as_str()), ("goal", COORDINATOR, "pending"));
    assert!(notes(&h, 1).iter().any(|n| n.contains("escalated")));
    // the operator can escalate a queued task directly
    h.cli(&["give", "b1", "also big"]);
    assert_eq!(h.cli(&["escalate", "--task", "2", "needs two droids"]), 0);
    assert_eq!(h.task(2).droid, COORDINATOR);
    assert_eq!(h.cli(&["escalate", "--task", "2"]), 2, "already a goal");
}

#[test]
fn coordinator_is_built_in() {
    let h = Home::new();
    assert!(h.ctx.list_droids().contains(&COORDINATOR.to_string()));
    let cfg = droids::config::load(&h.ctx, COORDINATOR, false).unwrap();
    assert_eq!(cfg.permission_mode, "dontAsk");
    assert_eq!(h.cli(&["rm", COORDINATOR, "--yes"]), 2);
    assert_eq!(h.cli(&["new", COORDINATOR]), 2);
    assert_eq!(h.cli(&["give", COORDINATOR, "x"]), 2, "the coordinator only takes goals");
}

#[test]
fn old_goals_become_tasks_and_get_files_on_their_next_run() {
    let h = Home::new();
    let conn = h.conn();
    conn.execute(
        "INSERT INTO tasks (droid,title,kind,created_at,updated_at,session_id) VALUES ('b1','legacy','goal',0,0,'s1')",
        [],
    )
    .unwrap();
    db::add_note(&conn, 1, "operator", "an old correction").unwrap();
    conn.execute_batch("PRAGMA user_version=0").unwrap();
    drop(conn);
    let t = h.task(1); // connecting migrates
    assert_eq!(t.kind, "task");
    h.set_mode("plain", &[]);
    h.run_once("b1");
    assert_eq!(h.calls()[0].arg("--resume"), None);
    assert!(instructions(&h, 1).contains("an old correction"));
}

#[test]
fn recover_applies_a_handoff_left_by_a_dead_run() {
    let h = Home::new();
    h.cli(&["goal", "g"]);
    let conn = h.conn();
    db::update_task(
        &conn,
        1,
        &Upd { droid: Some("b1".into()), handoff: Some(Some(COORDINATOR.into())), ..Upd::status("running") },
    )
    .unwrap();
    droids::daemon::Daemon::new(&h.ctx, None).unwrap().recover().unwrap();
    let t = h.task(1);
    assert_eq!((t.status.as_str(), t.droid.as_str()), ("pending", COORDINATOR));
    assert!(t.handoff.is_none());
}

#[test]
fn droid_cannot_write_its_instructions() {
    let h = Home::new();
    h.cli(&["give", "b1", "x"]);
    let p = ledger::instructions_path(&h.ctx, 1);
    if unsafe { libc::geteuid() } != 0 {
        assert!(fs::OpenOptions::new().append(true).open(&p).is_err());
    }
}
