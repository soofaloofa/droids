#![allow(dead_code)]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use droids::db::{self, Task};
use droids::paths::{Ctx, Notification};
use droids::{cli, runner};
use rusqlite::Connection;
use tempfile::TempDir;

pub fn fakebin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakebin")
}

/// A throwaway $DROIDS_HOME with droid "b1", a fake `claude` on PATH, and
/// notifications recorded instead of sent.
pub struct Home {
    pub dir: TempDir,
    pub ctx: Ctx,
    pub sent: Arc<Mutex<Vec<Notification>>>,
}

pub struct Call {
    pub task: String,
    pub args: Vec<String>,
}

impl Call {
    pub fn arg(&self, flag: &str) -> Option<&str> {
        let i = self.args.iter().position(|a| a == flag)?;
        self.args.get(i + 1).map(String::as_str)
    }
}

impl Home {
    pub fn new() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let sent = Arc::new(Mutex::new(vec![]));
        let mut path = OsString::from(fakebin());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let ctx = Ctx {
            home: dir.path().to_path_buf(),
            exe: PathBuf::from(env!("CARGO_BIN_EXE_droid")),
            path,
            actor: None,
            droid_name: None,
            task_id: None,
            notifier: Some(Arc::clone(&sent)),
        };
        let h = Home { dir, ctx, sent };
        assert_eq!(h.cli(&["new", "b1"]), 0);
        h
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn cli(&self, args: &[&str]) -> i32 {
        self.cli_as(&self.ctx, args)
    }

    pub fn cli_as(&self, ctx: &Ctx, args: &[&str]) -> i32 {
        let argv: Vec<String> = std::iter::once("droid").chain(args.iter().copied()).map(String::from).collect();
        cli::run(ctx, &argv)
    }

    /// The context of a process running inside a droid's run.
    pub fn as_droid(&self, name: &str, task: &str) -> Ctx {
        Ctx { droid_name: Some(name.into()), task_id: Some(task.into()), ..self.ctx.clone() }
    }

    pub fn conn(&self) -> Connection {
        db::connect(&self.ctx).unwrap()
    }

    pub fn task(&self, id: i64) -> Task {
        db::get_task(&self.conn(), id).unwrap().unwrap()
    }

    /// Rewrite a droid's config: set `toml` keys (raw TOML values) and the fake's mode.
    pub fn set_mode_with(&self, mode: &str, droid: &str, toml: &[(&str, &str)], env: &[(&str, &str)]) {
        let f = self.ctx.droid_dir(droid).join("droid.toml");
        let text = fs::read_to_string(&f).unwrap();
        let mut lines: Vec<String> = text
            .lines()
            .filter(|l| !l.starts_with("[env]") && !toml.iter().any(|(k, _)| l.split(" = ").next() == Some(k)))
            .map(String::from)
            .collect();
        lines.extend(toml.iter().map(|(k, v)| format!("{k} = {v}")));
        lines.push("[env]".into());
        lines.push(format!("FAKE_MODE = \"{mode}\""));
        lines.push(format!("FAKE_LOG = \"{}\"", self.path().join("fake.log").display()));
        lines.extend(env.iter().map(|(k, v)| format!("{k} = \"{v}\"")));
        fs::write(&f, lines.join("\n") + "\n").unwrap();
    }

    pub fn set_mode(&self, mode: &str, toml: &[(&str, &str)]) {
        self.set_mode_with(mode, "b1", toml, &[]);
    }

    /// Claim the droid's next due task and run it once against the fake claude.
    pub fn run_once(&self, droid: &str) -> Task {
        let conn = self.conn();
        let task = db::claim_next(&conn, droid).unwrap().expect("nothing due");
        runner::execute(&self.ctx, &conn, &task, &AtomicBool::new(false)).unwrap();
        db::get_task(&conn, task.id).unwrap().unwrap()
    }

    pub fn calls(&self) -> Vec<Call> {
        let dir = self.path().join("fake.log");
        let Ok(rd) = fs::read_dir(&dir) else { return vec![] };
        let mut files: Vec<PathBuf> = rd.map(|e| e.unwrap().path()).collect();
        files.sort();
        files
            .iter()
            .map(|f| {
                let raw = fs::read(f).unwrap();
                let mut parts: Vec<String> = raw
                    .split(|b| *b == 0)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
                parts.pop(); // trailing terminator
                let task = parts.remove(0);
                Call { task, args: parts }
            })
            .collect()
    }

    pub fn events(&self) -> Vec<String> {
        self.sent.lock().unwrap().iter().map(|n| n.0.clone()).collect()
    }

    pub fn notifications(&self) -> Vec<Notification> {
        self.sent.lock().unwrap().clone()
    }
}
