//! Filesystem layout and process context. Everything lives under $DROIDS_HOME
//! (default ~/.droids).
//!
//! ```text
//! ~/.droids/
//!   droids.db              tasks, runs, notes, messages (SQLite, WAL)
//!   daemon.pid / daemon.log
//!   bin/droid              shim so droids can call the CLI from their own Bash tool
//!   droids/<name>/
//!     droid.toml           runtime config (model, permissions, budgets, intervals)
//!     persona.md           who the droid is (appended to Claude Code's system prompt)
//!     memory.md            durable notes the droid maintains itself
//!     workspace/           the droid's working directory
//!     runs/<run>.jsonl     raw stream-json transcript of each run
//!   droids/coordinator/    built-in droid that plans goals and assigns their items
//!   tasks/<id>/
//!     instructions.md      the operator's words: objective + every `droid msg` (read-only to droids)
//!     ledger.md            the droid's working memory: roadmap checklist, tried, next step
//! ```

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// (event, droid, task id, title, message)
pub type Notification = (String, String, i64, String, String);

/// Everything the process learns from its environment, gathered in one place so
/// that library code (and tests) never read or mutate global env vars.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// $DROIDS_HOME
    pub home: PathBuf,
    /// The `droid` executable the shim and the daemon launcher point at.
    pub exe: PathBuf,
    /// $PATH, used to find `claude` and passed on to runs.
    pub path: OsString,
    /// $DROID_ACTOR: set to "operator" inside `droid chat`.
    pub actor: Option<String>,
    /// $DROID_NAME: set inside a run.
    pub droid_name: Option<String>,
    /// $DROID_TASK_ID: set inside a run.
    pub task_id: Option<String>,
    /// When set, notifications are recorded here instead of being sent (tests).
    pub notifier: Option<Arc<Mutex<Vec<Notification>>>>,
}

fn env_nonempty(k: &str) -> Option<String> {
    env::var(k).ok().filter(|s| !s.is_empty())
}

impl Ctx {
    pub fn from_env() -> Ctx {
        let home = match env_nonempty("DROIDS_HOME") {
            Some(h) => expand_tilde(&h),
            None => user_home().join(".droids"),
        };
        let exe = env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_else(|_| PathBuf::from("droid"));
        Ctx {
            home,
            exe,
            path: env::var_os("PATH").unwrap_or_default(),
            actor: env_nonempty("DROID_ACTOR"),
            droid_name: env_nonempty("DROID_NAME"),
            task_id: env_nonempty("DROID_TASK_ID"),
            notifier: None,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.home.join("droids.db")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.home.join("daemon.pid")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.home.join("daemon.log")
    }

    pub fn droids_dir(&self) -> PathBuf {
        self.home.join("droids")
    }

    pub fn droid_dir(&self, name: &str) -> PathBuf {
        self.droids_dir().join(name)
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.home.join("bin")
    }

    pub fn ensure_home(&self) -> io::Result<()> {
        fs::create_dir_all(self.droids_dir())?;
        self.install_shim()?;
        crate::config::seed_coordinator(self)?;
        Ok(())
    }

    /// Write ~/.droids/bin/droid pointing at this executable, so a droid's Bash tool
    /// can always reach the CLI regardless of how it was installed.
    pub fn install_shim(&self) -> io::Result<PathBuf> {
        let b = self.bin_dir();
        fs::create_dir_all(&b)?;
        let shim = b.join("droid");
        let exe = self.exe.to_string_lossy().replace('\'', r"'\''");
        let body = format!("#!/bin/sh\nexec '{exe}' \"$@\"\n");
        if fs::read_to_string(&shim).ok().as_deref() != Some(body.as_str()) {
            fs::write(&shim, &body)?;
            let mut perm = fs::metadata(&shim)?.permissions();
            perm.set_mode(perm.mode() | 0o111);
            fs::set_permissions(&shim, perm)?;
        }
        Ok(shim)
    }

    pub fn list_droids(&self) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.droids_dir()) else {
            return vec![];
        };
        let mut names: Vec<String> = rd
            .filter_map(Result::ok)
            .filter(|e| e.path().join("droid.toml").exists())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Find an executable on this context's PATH.
    pub fn which(&self, prog: &str) -> Option<PathBuf> {
        env::split_paths(&self.path).map(|d| d.join(prog)).find(|p| is_executable(p))
    }
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn user_home() -> PathBuf {
    env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        user_home()
    } else if let Some(rest) = s.strip_prefix("~/") {
        user_home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

/// Droid names: lowercase letters, digits, - and _ (max 32), starting with a letter.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 32
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("scout"));
        assert!(valid_name("r2-d2_x"));
        assert!(!valid_name("2r"));
        assert!(!valid_name("Scout"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"a".repeat(33)));
        assert!(valid_name(&"a".repeat(32)));
    }
}
