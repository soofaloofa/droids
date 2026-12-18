mod common;

use common::Home;
use droids::db::{self, NewTask, Upd};
use droids::paths::Ctx;
use droids::ui::{Req, Resp, Server, resolve_bind};
use serde_json::{Value, json};

const PORT: u16 = 7878;

fn get(s: &Server, target: &str) -> Resp {
    s.handle(&Req {
        method: "GET".into(),
        target: target.into(),
        host: Some(format!("127.0.0.1:{PORT}")),
        ..Default::default()
    })
}

fn post(s: &Server, target: &str, body: Value) -> Resp {
    s.handle(&Req {
        method: "POST".into(),
        target: target.into(),
        host: Some(format!("127.0.0.1:{PORT}")),
        origin: Some(format!("http://127.0.0.1:{PORT}")),
        token: Some(s.token().into()),
        content_type: Some("application/json".into()),
        body: body.to_string().into_bytes(),
    })
}

fn j(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap_or_else(|_| panic!("not json: {}", String::from_utf8_lossy(&r.body)))
}

fn server(h: &Home) -> Server {
    Server::new(h.ctx.clone(), PORT).unwrap()
}

fn add(h: &Home, title: &str, status: &str) -> i64 {
    let conn = h.conn();
    let id = db::add_task(&conn, &NewTask { body: format!("body {title}"), ..NewTask::new("b1", title) }).unwrap();
    db::update_task(&conn, id, &Upd::status(status)).unwrap();
    id
}

/// What a task looks like, minus ids and timestamps.
fn snap(h: &Home, id: i64) -> Value {
    let t = h.task(id);
    let conn = h.conn();
    let notes: Vec<String> =
        db::notes(&conn, id, 100).unwrap().iter().map(|n| format!("{}:{}", n.author, n.body)).collect();
    let msgs: Vec<String> = db::pending_messages(&conn, id).unwrap().iter().map(|m| m.body.clone()).collect();
    json!({"droid": t.droid, "title": t.title, "body": t.body, "kind": t.kind, "status": t.status,
           "priority": t.priority, "max_it": t.max_iterations, "iters": t.iterations, "budget": t.budget_usd,
           "every": t.every_s, "by": t.created_by, "notes": notes, "msgs": msgs})
}

#[test]
fn empty_home_renders() {
    let h = Home::new();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx { home: dir.path().to_path_buf(), ..h.ctx.clone() };
    let s = Server::new(ctx, PORT).unwrap();
    let o = j(&get(&s, "/api/overview"));
    assert_eq!(o["droids"], json!([]));
    assert_eq!(o["spend_24h"], json!(0.0));
    assert_eq!(o["daemon"]["running"], json!(false));
    assert_eq!(j(&get(&s, "/api/tasks"))["tasks"], json!([]));
    assert_eq!(get(&s, "/api/task/1").status, 404);
    assert_eq!(get(&s, "/api/droid/b1").status, 404);
    assert_eq!(j(&get(&s, "/api/run/1/transcript"))["state"], json!("missing"));
}

#[test]
fn views_with_data() {
    let h = Home::new();
    let s = server(&h);
    let a = add(&h, "alpha", "pending");
    let b = add(&h, "beta", "blocked");
    db::update_task(&h.conn(), b, &Upd { result: Some(Some("need input".into())), ..Default::default() }).unwrap();
    let c = add(&h, "gamma", "done"); // NULL result, NULL budget
    let hb = {
        let conn = h.conn();
        let id = db::add_task(&conn, &NewTask { kind: "heartbeat".into(), ..NewTask::new("b1", "hb") }).unwrap();
        db::update_task(&conn, id, &Upd::status("done")).unwrap();
        id
    };
    let o = j(&get(&s, "/api/overview"));
    assert_eq!(o["droids"][0]["name"], "b1");
    assert_eq!(o["droids"][0]["state"], "idle");
    assert_eq!(o["droids"][0]["pending"], 1);
    assert_eq!(o["needs_you"][0]["id"], b);
    let ids = |q: &str| -> Vec<i64> {
        j(&get(&s, q))["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids("/api/tasks"), vec![b, a]); // active only, no heartbeats
    assert_eq!(ids("/api/tasks?status=all"), vec![c, b, a]);
    assert_eq!(ids("/api/tasks?status=all&kind=heartbeat"), vec![hb]);
    assert_eq!(ids("/api/tasks?status=done&droid=b1"), vec![c]);
    assert_eq!(get(&s, "/api/tasks?status=zzz").status, 400);
    let d = j(&get(&s, &format!("/api/task/{c}")));
    assert_eq!(d["task"]["budget_usd"], Value::Null);
    assert_eq!(d["task"]["result"], Value::Null);
    assert_eq!(d["runs"], json!([])); // no runs
    let dd = j(&get(&s, "/api/droid/b1"));
    assert!(dd["persona"].as_str().unwrap().len() > 5);
    assert!(dd["config"].as_str().unwrap().contains("model"));
    assert_eq!(get(&s, "/api/droid/..%2f").status, 404);
}

#[test]
fn host_origin_token_are_enforced() {
    let h = Home::new();
    let s = server(&h);
    let mk = |m: &str, host: &str, origin: Option<&str>, tok: Option<&str>| Req {
        method: m.into(),
        target: "/api/give".into(),
        host: Some(host.into()),
        origin: origin.map(Into::into),
        token: tok.map(Into::into),
        content_type: Some("application/json".into()),
        body: br#"{"droid":"b1","title":"x"}"#.to_vec(),
    };
    let good = format!("127.0.0.1:{PORT}");
    let ok_origin = format!("http://{good}");
    assert_eq!(s.handle(&mk("POST", &good, Some(&ok_origin), Some(s.token()))).status, 200);
    // DNS rebinding: attacker name resolving to 127.0.0.1
    assert_eq!(s.handle(&mk("GET", &format!("evil.example:{PORT}"), None, None)).status, 421);
    assert_eq!(s.handle(&mk("GET", "127.0.0.1:9999", None, None)).status, 421);
    assert_eq!(s.handle(&mk("GET", "127.0.0.1", None, None)).status, 421);
    assert_eq!(s.handle(&Req { method: "GET".into(), target: "/".into(), ..Default::default() }).status, 421);
    assert_eq!(s.handle(&mk("POST", &good, Some("http://evil.example"), Some(s.token()))).status, 403);
    assert_eq!(s.handle(&mk("POST", &good, None, Some(s.token()))).status, 403);
    assert_eq!(s.handle(&mk("POST", &good, Some(&ok_origin), None)).status, 403);
    assert_eq!(s.handle(&mk("POST", &good, Some(&ok_origin), Some("nope"))).status, 403);
    assert_eq!(s.handle(&mk("GET", &good, Some("http://evil.example"), None)).status, 403);
    assert_eq!(s.handle(&mk("PUT", &good, None, None)).status, 405);
    assert!(get(&s, "/").body.windows(s.token().len()).any(|w| w == s.token().as_bytes()));
    // only one task was created: every rejected POST changed nothing
    assert_eq!(h.conn().query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn malformed_bodies() {
    let h = Home::new();
    let s = server(&h);
    let raw = |body: &[u8], ct: Option<&str>| {
        s.handle(&Req {
            method: "POST".into(),
            target: "/api/give".into(),
            host: Some(format!("127.0.0.1:{PORT}")),
            origin: Some(format!("http://127.0.0.1:{PORT}")),
            token: Some(s.token().into()),
            content_type: ct.map(Into::into),
            body: body.to_vec(),
        })
    };
    assert_eq!(raw(b"{nope", Some("application/json")).status, 400);
    assert_eq!(raw(b"[1]", Some("application/json")).status, 400);
    assert_eq!(raw(b"{}", Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"b1","title":"x"}"#, Some("text/plain")).status, 415);
    assert_eq!(raw(br#"{"droid":"b1","title":"x"}"#, None).status, 415);
    assert_eq!(raw(&vec![b' '; 70_000], Some("application/json")).status, 413);
    assert_eq!(raw(br#"{"droid":"b1","title":"  "}"#, Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"b1","title":"x","budget":-1}"#, Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"b1","title":"x","priority":"hi"}"#, Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"../x","title":"x"}"#, Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"nobody","title":"x"}"#, Some("application/json")).status, 400);
    assert_eq!(raw(br#"{"droid":"b1","title":"x","after":"1h","at":"09:00"}"#, Some("application/json")).status, 400);
}

/// Run the same operation through the CLI on one home and the UI on another: same outcome, same state.
#[test]
fn actions_match_the_cli() {
    let (cli, ui) = (Home::new(), Home::new());
    let s = server(&ui);

    // give / goal with options
    assert_eq!(
        cli.cli(&[
            "give",
            "b1",
            "t1",
            "-b",
            "details",
            "-p",
            "5",
            "--budget",
            "2.5",
            "--every",
            "1d",
            "--max-iterations",
            "7"
        ]),
        0
    );
    let r = post(
        &s,
        "/api/give",
        json!({"droid":"b1","title":"t1","body":"details","priority":5,"budget":2.5,"every":"1d","max_iterations":7}),
    );
    assert_eq!(r.status, 200);
    assert_eq!(snap(&cli, 1), snap(&ui, j(&r)["id"].as_i64().unwrap()));
    assert_eq!(cli.cli(&["goal", "g1"]), 0);
    let r = post(&s, "/api/give", json!({"droid":"b1","title":"g1","goal":true}));
    assert_eq!(snap(&cli, 2), snap(&ui, j(&r)["id"].as_i64().unwrap()));
    assert_eq!(snap(&ui, 2)["kind"], "goal");
    // failures agree
    assert_eq!(cli.cli(&["give", "nobody", "x"]), 2);
    assert_eq!(post(&s, "/api/give", json!({"droid":"nobody","title":"x"})).status, 400);
    assert_eq!(cli.cli(&["give", "b1", "x", "--after", "bogus"]), 2);
    assert_eq!(post(&s, "/api/give", json!({"droid":"b1","title":"x","after":"bogus"})).status, 400);

    // msg: blocked -> reopened; running -> queued only; done -> reopened; no_wake; empty; missing
    for h in [&cli, &ui] {
        let conn = h.conn();
        db::update_task(&conn, 1, &Upd { result: Some(Some("why?".into())), ..Upd::status("blocked") }).unwrap();
        db::update_task(&conn, 2, &Upd::status("running")).unwrap();
        add(h, "t3", "done");
    }
    assert_eq!(cli.cli(&["msg", "1", "the", "answer"]), 0);
    assert_eq!(
        j(&post(&s, "/api/msg", json!({"id":1,"text":"the answer"})))["state"],
        json!({"reopened_from": "blocked"})
    );
    assert_eq!(cli.cli(&["msg", "2", "steer"]), 0);
    assert_eq!(j(&post(&s, "/api/msg", json!({"id":2,"text":"steer"})))["state"], "running");
    assert_eq!(cli.cli(&["msg", "3", "--no-wake", "later"]), 0);
    assert_eq!(j(&post(&s, "/api/msg", json!({"id":3,"text":"later","no_wake":true})))["state"], "queued");
    for id in 1..=3 {
        assert_eq!(snap(&cli, id), snap(&ui, id), "task {id}");
    }
    assert_eq!(snap(&ui, 1)["status"], "pending");
    assert_eq!(snap(&ui, 2)["status"], "running");
    assert_eq!(snap(&ui, 3)["status"], "done");
    assert_eq!(cli.cli(&["msg", "99", "x"]), 2);
    assert_eq!(post(&s, "/api/msg", json!({"id":99,"text":"x"})).status, 404);
    assert_eq!(post(&s, "/api/msg", json!({"id":1,"text":"   "})).status, 400);

    // cancel: running, finished, missing
    assert_eq!(cli.cli(&["cancel", "2"]), 0);
    assert_eq!(j(&post(&s, "/api/cancel", json!({"id":2})))["result"], "cancelled");
    assert_eq!(cli.cli(&["cancel", "3"]), 0);
    assert_eq!(j(&post(&s, "/api/cancel", json!({"id":3})))["result"], "already");
    assert_eq!(cli.cli(&["cancel", "99"]), 2);
    assert_eq!(post(&s, "/api/cancel", json!({"id":99})).status, 404);
    for id in 1..=3 {
        assert_eq!(snap(&cli, id), snap(&ui, id), "task {id}");
    }
    assert_eq!(snap(&ui, 2)["status"], "cancelled");

    // pause / resume
    assert_eq!(cli.cli(&["pause", "b1"]), 0);
    post(&s, "/api/pause", json!({"droid":"b1","paused":true}));
    assert!(ui.ctx.droid_dir("b1").join("paused").exists() && cli.ctx.droid_dir("b1").join("paused").exists());
    assert_eq!(j(&get(&s, "/api/overview"))["droids"][0]["state"], "paused");
    assert_eq!(cli.cli(&["resume", "b1"]), 0);
    post(&s, "/api/pause", json!({"droid":"b1","paused":false}));
    assert!(!ui.ctx.droid_dir("b1").join("paused").exists());
    assert_eq!(post(&s, "/api/pause", json!({"droid":"nobody","paused":true})).status, 400);
}

#[test]
fn cancel_with_stale_expectation_is_refused() {
    let h = Home::new();
    let s = server(&h);
    let id = add(&h, "t", "running");
    let r = post(&s, "/api/cancel", json!({"id": id, "expect": "blocked"}));
    assert_eq!(r.status, 409);
    assert!(j(&r)["error"].as_str().unwrap().contains("now running"));
    assert_eq!(h.task(id).status, "running");
    assert_eq!(post(&s, "/api/cancel", json!({"id": id, "expect": "x'; DROP TABLE tasks;--"})).status, 400);
    assert_eq!(h.task(id).status, "running");
    assert_eq!(post(&s, "/api/cancel", json!({"id": id, "expect": "running"})).status, 200);
    assert_eq!(h.task(id).status, "cancelled");
}

#[test]
fn hostile_text_round_trips_as_data_and_the_frontend_never_uses_html_sinks() {
    let h = Home::new();
    let s = server(&h);
    let evil = "<img src=x onerror=alert(1)>";
    let id = add(&h, evil, "blocked");
    db::update_task(
        &h.conn(),
        id,
        &Upd { result: Some(Some(format!("<script>{evil}</script>"))), ..Default::default() },
    )
    .unwrap();
    db::add_note(&h.conn(), id, "<b>me</b>", evil).unwrap();
    let r = get(&s, &format!("/api/task/{id}"));
    assert_eq!(r.content_type, "application/json; charset=utf-8");
    let d = j(&r);
    assert_eq!(d["task"]["title"], evil);
    assert_eq!(d["notes"][0]["body"], evil);
    assert_eq!(d["notes"][0]["author"], "<b>me</b>");
    // the page itself never contains task text
    let page = String::from_utf8(get(&s, "/").body).unwrap();
    assert!(!page.contains("onerror"));
    // all dynamic text must reach the DOM via textContent: no HTML-parsing sinks in the frontend
    let js = String::from_utf8(get(&s, "/app.js").body).unwrap();
    for sink in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function", "srcdoc"] {
        assert!(!js.contains(sink), "app.js uses {sink}");
    }
    assert!(!page.contains("<script>"), "no inline scripts");
}

#[test]
fn transcript_of_a_real_run_and_pruned_log() {
    let h = Home::new();
    h.set_mode("done", &[]);
    let s = server(&h);
    assert_eq!(h.cli(&["give", "b1", "do it"]), 0);
    h.run_once("b1");
    let d = j(&get(&s, "/api/task/1"));
    let run = d["runs"][0]["id"].as_i64().unwrap();
    assert_eq!(d["runs"][0]["has_log"], true);
    let t = j(&get(&s, &format!("/api/run/{run}/transcript")));
    assert_eq!(t["state"], "ok");
    let text = t["lines"].to_string();
    assert!(!text.contains("\\u001b"), "no ANSI escapes: {text}");
    assert!(text.contains("run 1"), "{text}");
    // resuming from `next` yields nothing new
    let t2 = j(&get(&s, &format!("/api/run/{run}/transcript?after={}", t["next"])));
    assert_eq!(t2["lines"], json!([]));
    // prune the log file
    let path: String = h.conn().query_row("SELECT log_path FROM runs WHERE id=?", [run], |r| r.get(0)).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(j(&get(&s, &format!("/api/run/{run}/transcript")))["state"], "missing");
    assert_eq!(j(&get(&s, "/api/task/1"))["runs"][0]["has_log"], false);
    h.conn().execute("UPDATE runs SET log_path=NULL", []).unwrap();
    assert_eq!(j(&get(&s, &format!("/api/run/{run}/transcript")))["state"], "pruned");
    assert_eq!(get(&s, "/api/run/x/transcript").status, 400);
}

#[test]
fn timeline_and_events_of_a_real_run() {
    let h = Home::new();
    h.set_mode("block", &[]);
    let s = server(&h);
    assert_eq!(get(&s, "/api/droid/nope/timeline").status, 404);
    assert_eq!(get(&s, "/api/droid/b1/timeline?runs=3").status, 200);
    assert_eq!(h.cli(&["give", "b1", "do it"]), 0);
    h.run_once("b1"); // droid blocks itself
    assert_eq!(post(&s, "/api/msg", json!({"id": 1, "text": "go ahead", "no_wake": true})).status, 200);
    let t = j(&get(&s, "/api/droid/b1/timeline"));
    let types: Vec<&str> = t["items"].as_array().unwrap().iter().map(|i| i["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"assignment") && types.contains(&"run") && types.contains(&"operator"), "{types:?}");
    let times: Vec<f64> = t["items"].as_array().unwrap().iter().map(|i| i["t"].as_f64().unwrap()).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "sorted: {times:?}");
    assert_eq!(t["blocked"][0]["id"], 1);
    let op = t["items"].as_array().unwrap().iter().find(|i| i["type"] == "operator").unwrap();
    assert_eq!(op["delivered"], false);
    let run = t["items"].as_array().unwrap().iter().find(|i| i["type"] == "run").unwrap()["run_id"].as_i64().unwrap();
    let e = j(&get(&s, &format!("/api/run/{run}/events")));
    assert_eq!(e["state"], "ok");
    let kinds: Vec<&str> = e["events"].as_array().unwrap().iter().map(|i| i["k"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"prompt"), "{kinds:?}");
    assert!(kinds.contains(&"result") && kinds.contains(&"text"), "{kinds:?}");
    let e2 = j(&get(&s, &format!("/api/run/{run}/events?after={}", e["next"])));
    assert_eq!(e2["events"], json!([]));
    assert_eq!(get(&s, "/api/run/1/events?after=x").status, 400);
    assert_eq!(j(&get(&s, "/api/run/99/events"))["state"], "no-such-run");
    let o = j(&get(&s, "/api/overview"));
    assert_eq!(o["counts"]["blocked"], 1);
    assert_eq!(o["droids"][0]["current"]["id"], 1);
    assert_eq!(o["droids"][0]["activity"].as_array().unwrap().len(), 24);
}

#[test]
fn timeline_window_counts_real_work_not_heartbeats() {
    let h = Home::new();
    let s = server(&h);
    let work = add(&h, "real work", "done");
    let hb = {
        let conn = h.conn();
        db::add_task(&conn, &NewTask { kind: "heartbeat".into(), ..NewTask::new("b1", "hb") }).unwrap()
    };
    let conn = h.conn();
    let now = db::now();
    conn.execute(
        "INSERT INTO runs (task_id,droid,iteration,status,started_at) VALUES (?,?,1,'ok',?)",
        rusqlite::params![work, "b1", now - 10000.0],
    )
    .unwrap();
    for i in 0..30 {
        conn.execute(
            "INSERT INTO runs (task_id,droid,iteration,status,started_at) VALUES (?,?,1,'ok',?)",
            rusqlite::params![hb, "b1", now - 9000.0 + i as f64],
        )
        .unwrap();
    }
    let t = j(&get(&s, "/api/droid/b1/timeline?runs=1"));
    let runs: Vec<&Value> = t["items"].as_array().unwrap().iter().filter(|i| i["type"] == "run").collect();
    assert_eq!(runs.len(), 31, "30 heartbeats must not push the one real run out of the window");
    assert!(runs.iter().any(|r| r["task_id"] == work));
    // an empty droid and a bogus `runs` value still answer
    assert_eq!(get(&s, "/api/droid/b1/timeline?runs=abc").status, 200);
}

#[test]
fn bind_policy() {
    assert!(resolve_bind("127.0.0.1", 1, false).is_ok());
    assert!(resolve_bind("localhost", 1, false).is_ok());
    assert!(resolve_bind("::1", 1, false).is_ok());
    for bad in ["0.0.0.0", "192.168.1.5", "::", "example.com"] {
        assert!(resolve_bind(bad, 1, false).is_err(), "{bad}");
    }
    assert!(resolve_bind("0.0.0.0", 1, true).is_ok());
}

// ---- editing a droid's files -------------------------------------------------------------

fn save(s: &Server, file: &str, content: &str, base: &str) -> Resp {
    post(s, "/api/droid/save", json!({"droid": "b1", "file": file, "content": content, "base": base}))
}

#[test]
fn save_files_roundtrip_and_conflict() {
    let h = Home::new();
    let s = server(&h);
    let dir = h.ctx.droid_dir("b1");
    for (file, name) in [("persona", "persona.md"), ("memory", "memory.md"), ("standing", "standing.md")] {
        let old = std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let r = save(&s, file, "new text\n", &old);
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "new text\n");
        // the editor's base is now stale: the old base must be rejected and nothing written
        let r = save(&s, file, "clobber", &old);
        assert_eq!(r.status, 409, "{}", String::from_utf8_lossy(&r.body));
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "new text\n");
    }
    // visible through the read API
    assert_eq!(j(&get(&s, "/api/droid/b1"))["persona"], "new text\n");
    // no temp files left behind
    let stray: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(stray.is_empty());
}

#[test]
fn save_config_validates_before_writing() {
    let h = Home::new();
    let s = server(&h);
    let f = h.ctx.droid_dir("b1").join("droid.toml");
    let old = std::fs::read_to_string(&f).unwrap();
    for bad in ["model = [", "permission_mode = \"yolo\"", "max_budget_usd = \"lots\"", "active_hours = \"nope\""] {
        let r = save(&s, "config", bad, &old);
        assert_eq!(r.status, 400, "{bad}: {}", String::from_utf8_lossy(&r.body));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), old, "bad config must not be written");
    }
    let good = "model = \"sonnet\"\n";
    assert_eq!(save(&s, "config", good, &old).status, 200);
    assert_eq!(droids::config::load(&h.ctx, "b1", false).unwrap().model, "sonnet");
}

#[test]
fn save_rejects_bad_requests() {
    let h = Home::new();
    let s = server(&h);
    assert_eq!(
        post(&s, "/api/droid/save", json!({"droid": "b1", "file": "../x", "content": "", "base": ""})).status,
        400
    );
    assert_eq!(post(&s, "/api/droid/save", json!({"droid": "b1", "file": "persona", "content": ""})).status, 400);
    assert_eq!(
        post(&s, "/api/droid/save", json!({"droid": "../etc", "file": "persona", "content": "", "base": ""})).status,
        400
    );
    assert_eq!(
        post(&s, "/api/droid/save", json!({"droid": "nope", "file": "persona", "content": "", "base": ""})).status,
        400
    );
    // needs the token like every other write
    let r = s.handle(&Req {
        method: "POST".into(),
        target: "/api/droid/save".into(),
        host: Some(format!("127.0.0.1:{PORT}")),
        origin: Some(format!("http://127.0.0.1:{PORT}")),
        content_type: Some("application/json".into()),
        body: b"{}".to_vec(),
        ..Default::default()
    });
    assert_eq!(r.status, 403);
}

// ---- task files ---------------------------------------------------------------------------

#[test]
fn task_detail_has_files_and_roadmap_and_saves_with_conflict_check() {
    let h = Home::new();
    let s = server(&h);
    assert_eq!(h.cli(&["give", "b1", "two steps"]), 0);
    let lp = droids::ledger::ledger_path(&h.ctx, 1);
    std::fs::write(&lp, "# L\n- [x] one\n- [ ] @b1 two\n").unwrap();
    let d = j(&get(&s, "/api/task/1"));
    assert!(d["instructions"].as_str().unwrap().contains("two steps"));
    assert_eq!(d["roadmap"]["done"], 1);
    assert_eq!(d["roadmap"]["total"], 2);
    assert_eq!(d["roadmap"]["items"][1]["assignee"], "b1");
    assert_eq!(j(&get(&s, "/api/droid/b1"))["roadmaps"]["1"]["next"], "@b1 two");

    let base = d["instructions"].as_str().unwrap().to_string();
    let save = |file: &str, content: &str, base: &str| {
        post(&s, "/api/task/save", json!({"id": 1, "file": file, "content": content, "base": base}))
    };
    assert_eq!(save("instructions", "new rules\n", &base).status, 200);
    assert_eq!(droids::ledger::read_instructions(&h.ctx, 1), "new rules\n");
    use std::os::unix::fs::PermissionsExt;
    let ip = droids::ledger::instructions_path(&h.ctx, 1);
    assert_eq!(std::fs::metadata(&ip).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(save("instructions", "clobber", &base).status, 409);
    assert_eq!(save("ledger", "x", "stale").status, 409);
    assert_eq!(save("ledger", "- [x] all\n", &std::fs::read_to_string(&lp).unwrap()).status, 200);
    assert_eq!(save("persona", "x", "").status, 400);
    assert_eq!(post(&s, "/api/task/save", json!({"id": 99, "file": "ledger", "content": "", "base": ""})).status, 404);
}

#[test]
fn escalate_from_the_ui() {
    let h = Home::new();
    let s = server(&h);
    assert_eq!(h.cli(&["give", "b1", "big"]), 0);
    assert_eq!(post(&s, "/api/escalate", json!({"id": 1})).status, 200);
    assert_eq!(h.task(1).kind, "goal");
    assert_eq!(post(&s, "/api/escalate", json!({"id": 1})).status, 400);
    // a goal given from the UI goes to the coordinator whatever droid it names
    let r = post(&s, "/api/give", json!({"droid": "b1", "title": "crew", "goal": true}));
    assert_eq!(h.task(j(&r)["id"].as_i64().unwrap()).droid, "coordinator");
}

#[test]
fn goals_list_roadmap_holder_and_route() {
    let h = Home::new();
    let s = server(&h);
    assert_eq!(h.cli(&["give", "b1", "plain"]), 0);
    let r = j(&post(&s, "/api/give", json!({"droid": "coordinator", "title": "crew work", "goal": true})));
    let g = r["id"].as_i64().unwrap();
    std::fs::write(droids::ledger::ledger_path(&h.ctx, g), "- [x] @b1 one\n- [ ] @b1 two\n").unwrap();
    let conn = h.conn();
    db::add_note(&conn, g, "runtime", "Run 1 ended without updating ledger.md.").unwrap();
    db::add_note(&conn, g, "runtime", "Assigned to @b1: two").unwrap();
    db::update_task(
        &conn,
        g,
        &Upd { droid: Some("b1".into()), handoff: Some(Some("coordinator".into())), ..Default::default() },
    )
    .unwrap();

    let o = j(&get(&s, "/api/overview"));
    assert_eq!(o["goals_active"], 1);
    let gs = j(&get(&s, "/api/goals"));
    let list = gs["goals"].as_array().unwrap();
    assert_eq!(list.len(), 1, "plain tasks are not goals");
    assert_eq!(list[0]["droid"], "b1");
    assert_eq!(list[0]["handoff"], "coordinator");
    assert_eq!(list[0]["roadmap"]["done"], 1);
    assert_eq!(list[0]["roadmap"]["items"][1]["assignee"], "b1");
    assert_eq!(list[0]["last_route"]["body"], "Assigned to @b1: two");

    let d = j(&get(&s, "/api/task/2"));
    let routes: Vec<&str> = d["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["route"] == true)
        .map(|n| n["body"].as_str().unwrap())
        .collect();
    assert_eq!(routes, ["Assigned to @b1: two"]);

    // escalating carries the operator's reason into the trail
    assert_eq!(post(&s, "/api/escalate", json!({"id": 1, "why": "spans repos"})).status, 200);
    let d = j(&get(&s, "/api/task/1"));
    assert!(
        d["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["route"] == true && n["body"].as_str().unwrap().ends_with(": spans repos"))
    );
    assert_eq!(j(&get(&s, "/api/overview"))["goals_active"], 2);
}
