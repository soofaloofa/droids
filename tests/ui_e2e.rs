//! End to end: run the real `droid ui` binary against a temp DROIDS_HOME and talk HTTP to it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_droid");

struct Ui {
    child: Child,
    port: u16,
    home: tempfile::TempDir,
}

impl Drop for Ui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn droid(home: &std::path::Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("DROIDS_HOME", home).env_remove("DROID_NAME").env_remove("DROID_TASK_ID").env_remove("DROID_ACTOR");
    c
}

fn start() -> Ui {
    let home = tempfile::tempdir().unwrap();
    assert!(droid(home.path()).args(["new", "e2e"]).output().unwrap().status.success());
    let mut child = droid(home.path()).args(["ui", "--port", "0"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.split("127.0.0.1:").nth(1).unwrap().split('/').next().unwrap().parse().unwrap();
    Ui { child, port, home }
}

/// (status, body)
fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    if let Some(b) = body {
        req += &format!("Content-Length: {}\r\n", b.len());
    }
    req += "\r\n";
    s.write_all(req.as_bytes()).unwrap();
    if let Some(b) = body {
        s.write_all(b.as_bytes()).unwrap();
    }
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out.split(' ').nth(1).unwrap().parse().unwrap();
    (status, out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("").to_string())
}

#[test]
fn serves_pages_and_performs_an_action() {
    let ui = start();
    let p = ui.port;
    let (st, page) = http(p, "GET", "/", &[], None);
    assert_eq!(st, 200);
    let token = page.split("name=\"token\" content=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    assert_eq!(token.len(), 48);
    for path in ["/app.js", "/app.css"] {
        assert_eq!(http(p, "GET", path, &[], None).0, 200);
    }
    let (st, ov) = http(p, "GET", "/api/overview", &[], None);
    assert_eq!(st, 200);
    let names: Vec<String> = serde_json::from_str::<Value>(&ov).unwrap()["droids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["coordinator", "e2e"]); // the coordinator is built in
    assert_eq!(http(p, "GET", "/api/tasks", &[], None).0, 200);

    // foreign Host / Origin
    assert_eq!(http(p, "GET", "/api/overview", &[("Host", "evil.example")], None).0, 421);
    let origin = format!("http://127.0.0.1:{p}");
    let body = json!({"droid": "e2e", "title": "via http"}).to_string();
    let hdrs = |tok: &str, origin: &str| {
        vec![
            ("Origin".to_string(), origin.to_string()),
            ("X-Droid-Token".to_string(), tok.to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ]
    };
    let call = |h: Vec<(String, String)>| {
        let h: Vec<(&str, &str)> = h.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        http(p, "POST", "/api/give", &h, Some(&body))
    };
    assert_eq!(call(hdrs(&token, "http://evil.example")).0, 403);
    assert_eq!(call(hdrs("wrong", &origin)).0, 403);
    let (st, resp) = call(hdrs(&token, &origin));
    assert_eq!(st, 200, "{resp}");
    // visible to the CLI, and to the UI's read path
    let ps = droid(ui.home.path()).arg("ps").output().unwrap();
    assert!(String::from_utf8_lossy(&ps.stdout).contains("via http"));
    let (_, tasks) = http(p, "GET", "/api/tasks", &[], None);
    assert!(tasks.contains("via http"));
    // exactly one task was created: the rejected posts did nothing
    assert_eq!(tasks.matches("\"title\"").count(), 1);
}

#[test]
fn refuses_non_loopback_without_flag_and_reports_port_in_use() {
    let ui = start();
    let home = ui.home.path();
    let out = droid(home).args(["ui", "--bind", "0.0.0.0", "--port", "0"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--allow-remote"), "{err}");
    let out = droid(home).args(["ui", "--port", &ui.port.to_string()]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot listen"));
}
