//! droid.toml and config.toml parsing and validation, plus time helpers.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use regex::Regex;

use crate::paths::{Ctx, expand_tilde};

pub const PERMISSION_MODES: [&str; 6] = ["auto", "acceptEdits", "dontAsk", "bypassPermissions", "manual", "plan"];

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

// ---- durations and times ----------------------------------------------------

static DUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+(?:\.\d+)?)\s*([smhdw]?)\s*$").unwrap());

/// "30s", "5m", "2h", "1d", "1w", or a bare number of seconds. Empty means 0.
pub fn parse_duration(s: &str) -> Result<i64, ConfigError> {
    if s.is_empty() {
        return Ok(0);
    }
    let Some(m) = DUR.captures(s) else {
        return err(format!("bad duration '{s}' (use e.g. 30s, 5m, 2h, 1d)"));
    };
    let n: f64 = m[1].parse().unwrap();
    let unit = match &m[2] {
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 604800,
        _ => 1,
    };
    Ok((n * unit as f64) as i64)
}

fn duration_value(v: &toml::Value) -> Option<Result<i64, ConfigError>> {
    match v {
        toml::Value::Integer(i) => Some(Ok(*i)),
        toml::Value::Float(f) => Some(Ok(*f as i64)),
        toml::Value::String(s) => Some(parse_duration(s)),
        _ => None,
    }
}

pub fn fmt_duration(sec: f64) -> String {
    let sec = sec.abs() as i64;
    for (unit, n) in [("d", 86400), ("h", 3600), ("m", 60)] {
        if sec >= n {
            return format!("{}{unit}", sec / n);
        }
    }
    format!("{sec}s")
}

fn local_ts(naive: NaiveDateTime) -> Option<f64> {
    let t = Local.from_local_datetime(&naive).earliest()?;
    Some(t.timestamp_millis() as f64 / 1000.0)
}

/// "09:30" is the next occurrence of that time today or tomorrow;
/// "2026-12-18 09:30" is that time (local).
pub fn parse_at(s: &str, now: DateTime<Local>) -> Result<f64, ConfigError> {
    let s = s.trim();
    let bad = || ConfigError(format!("bad time '{s}' (use HH:MM or YYYY-MM-DD HH:MM)"));
    if let Some(t) = hm(s) {
        let today = now.date_naive().and_time(t);
        let mut ts = local_ts(today).ok_or_else(bad)?;
        if ts <= now.timestamp_millis() as f64 / 1000.0 {
            ts = local_ts(today + chrono::Duration::days(1)).ok_or_else(bad)?;
        }
        return Ok(ts);
    }
    for fmt in ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return local_ts(dt).ok_or_else(bad);
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return local_ts(d.and_time(NaiveTime::MIN)).ok_or_else(bad);
    }
    Err(bad())
}

/// "H:MM" or "HH:MM".
fn hm(s: &str) -> Option<NaiveTime> {
    let (h, m) = s.trim().split_once(':')?;
    let ok = |x: &str| !x.is_empty() && x.len() <= 2 && x.bytes().all(|b| b.is_ascii_digit());
    if !ok(h) || m.len() != 2 || !ok(m) {
        return None;
    }
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, 0)
}

fn hours(spec: &str) -> Option<(NaiveTime, NaiveTime)> {
    let (a, b) = spec.split_once('-')?;
    Some((hm(a)?, hm(b)?))
}

/// spec like "08:00-20:00" (local); wraps past midnight ("22:00-06:00"). Empty = always.
pub fn in_active_hours(spec: &str, now: NaiveTime) -> bool {
    if spec.is_empty() {
        return true;
    }
    let Some((start, end)) = hours(spec) else {
        return true;
    };
    if start <= end { start <= now && now < end } else { now >= start || now < end }
}

pub fn in_active_hours_now(spec: &str) -> bool {
    in_active_hours(spec, Local::now().time())
}

pub fn check_hours(spec: &str) -> Result<(), ConfigError> {
    if !spec.is_empty() && hours(spec).is_none() {
        return err(format!("bad active_hours '{spec}' (use e.g. 08:00-20:00)"));
    }
    Ok(())
}

// ---- droid.toml ---------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DroidConfig {
    pub name: String,
    pub dir: PathBuf,
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub add_dirs: Vec<String>,
    pub workspace: String,
    /// per run (claude --max-budget-usd)
    pub max_budget_usd: f64,
    /// cumulative per task; the task pauses when exceeded
    pub task_budget_usd: f64,
    pub run_timeout: i64,
    /// pause between runs of a task that isn't finished yet
    pub goal_interval: i64,
    /// default cap on runs per task
    pub max_iterations: i64,
    /// consecutive failed runs before a task fails
    pub max_errors: i64,
    /// check-in interval; 0 = off
    pub heartbeat: i64,
    /// empty = model
    pub heartbeat_model: String,
    pub heartbeat_budget_usd: f64,
    /// heartbeats only fire inside this window
    pub active_hours: String,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl DroidConfig {
    pub fn new(name: &str, dir: PathBuf) -> Self {
        DroidConfig {
            name: name.to_string(),
            dir,
            model: String::new(),
            effort: String::new(),
            permission_mode: "auto".into(),
            allowed_tools: vec![],
            disallowed_tools: vec![],
            add_dirs: vec![],
            workspace: String::new(),
            max_budget_usd: 5.0,
            task_budget_usd: 25.0,
            run_timeout: 3600,
            goal_interval: 300,
            max_iterations: 50,
            max_errors: 3,
            heartbeat: 0,
            heartbeat_model: String::new(),
            heartbeat_budget_usd: 0.5,
            active_hours: String::new(),
            extra_args: vec![],
            env: BTreeMap::new(),
        }
    }

    pub fn cwd(&self) -> PathBuf {
        if self.workspace.is_empty() { self.dir.join("workspace") } else { expand_tilde(&self.workspace) }
    }

    fn read(&self, fname: &str) -> String {
        fs::read_to_string(self.dir.join(fname)).unwrap_or_default()
    }

    pub fn persona(&self) -> String {
        self.read("persona.md")
    }

    pub fn memory(&self) -> String {
        self.read("memory.md")
    }

    /// Standing orders with HTML comments and the heading stripped.
    pub fn standing(&self) -> String {
        static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
        let text = COMMENT.replace_all(&self.read("standing.md"), "").into_owned();
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with("# ")).collect();
        lines.join("\n").trim().to_string()
    }

    pub fn paused(&self) -> bool {
        self.dir.join("paused").exists()
    }
}

fn type_name(v: &toml::Value) -> &'static str {
    match v {
        toml::Value::String(_) => "str",
        toml::Value::Integer(_) => "int",
        toml::Value::Float(_) => "float",
        toml::Value::Boolean(_) => "bool",
        toml::Value::Datetime(_) => "datetime",
        toml::Value::Array(_) => "list",
        toml::Value::Table(_) => "dict",
    }
}

fn parse_toml(f: &Path, text: &str) -> Result<toml::Table, ConfigError> {
    text.parse::<toml::Table>().map_err(|e| ConfigError(format!("{}: {}", f.display(), e.message())))
}

fn strings(v: &toml::Value) -> Option<Vec<String>> {
    v.as_array()?.iter().map(|x| x.as_str().map(str::to_string)).collect()
}

pub fn load(ctx: &Ctx, name: &str, warn: bool) -> Result<DroidConfig, ConfigError> {
    let dir = ctx.droid_dir(name);
    let f = dir.join("droid.toml");
    if !f.exists() {
        return err(format!("no such droid: {name} (create it with: droid new {name})"));
    }
    let text = fs::read_to_string(&f).map_err(|e| ConfigError(format!("{}: {e}", f.display())))?;
    parse_config(name, dir, &text, warn)
}

/// Parse and validate the text of `<dir>/droid.toml` without touching disk, so an edit can
/// be checked before it replaces the file.
pub fn parse_config(name: &str, dir: PathBuf, text: &str, warn: bool) -> Result<DroidConfig, ConfigError> {
    let f = dir.join("droid.toml");
    let raw = parse_toml(&f, text)?;
    let mut cfg = DroidConfig::new(name, dir);
    for (k, v) in &raw {
        let wrong =
            |want: &str| ConfigError(format!("{}: {k} should be {want}, got {v} ({})", f.display(), type_name(v)));
        let s = || v.as_str().map(str::to_string).ok_or_else(|| wrong("str"));
        let num = || match v {
            toml::Value::Float(x) => Ok(*x),
            toml::Value::Integer(i) => Ok(*i as f64),
            _ => Err(wrong("float")),
        };
        let int = || v.as_integer().ok_or_else(|| wrong("int"));
        let dur = || duration_value(v).unwrap_or_else(|| Err(wrong("int")));
        let list = || strings(v).ok_or_else(|| wrong("list of str"));
        match k.as_str() {
            "model" => cfg.model = s()?,
            "effort" => cfg.effort = s()?,
            "permission_mode" => cfg.permission_mode = s()?,
            "workspace" => cfg.workspace = s()?,
            "heartbeat_model" => cfg.heartbeat_model = s()?,
            "active_hours" => cfg.active_hours = s()?,
            "allowed_tools" => cfg.allowed_tools = list()?,
            "disallowed_tools" => cfg.disallowed_tools = list()?,
            "add_dirs" => cfg.add_dirs = list()?,
            "extra_args" => cfg.extra_args = list()?,
            "max_budget_usd" => cfg.max_budget_usd = num()?,
            "task_budget_usd" => cfg.task_budget_usd = num()?,
            "heartbeat_budget_usd" => cfg.heartbeat_budget_usd = num()?,
            "max_iterations" => cfg.max_iterations = int()?,
            "max_errors" => cfg.max_errors = int()?,
            "run_timeout" => cfg.run_timeout = dur()?,
            "goal_interval" => cfg.goal_interval = dur()?,
            "heartbeat" => cfg.heartbeat = dur()?,
            "env" => {
                let t = v.as_table().ok_or_else(|| wrong("dict"))?;
                cfg.env = t
                    .iter()
                    .map(|(k, v)| {
                        let s = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                        (k.clone(), s)
                    })
                    .collect();
            }
            _ => {
                if warn {
                    eprintln!("warning: {}: unknown key '{k}'", f.display());
                }
            }
        }
    }
    if !PERMISSION_MODES.contains(&cfg.permission_mode.as_str()) {
        return err(format!("{}: permission_mode must be one of {}", f.display(), PERMISSION_MODES.join(", ")));
    }
    check_hours(&cfg.active_hours)?;
    Ok(cfg)
}

// ---- config.toml --------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GlobalConfig {
    /// droids running at once
    pub max_concurrent: usize,
    pub notify: Vec<String>,
    /// macOS notification banners
    pub banner: bool,
    /// shell command; gets DROID_EVENT, DROID_NAME, DROID_TASK_ID, ...
    pub notify_command: String,
    /// finished heartbeats and run logs older than this are pruned
    pub retention: i64,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        GlobalConfig {
            max_concurrent: 4,
            notify: vec!["blocked".into(), "failed".into(), "done".into()],
            banner: true,
            notify_command: String::new(),
            retention: 30 * 86400,
        }
    }
}

pub fn load_global(ctx: &Ctx) -> Result<GlobalConfig, ConfigError> {
    let f = ctx.home.join("config.toml");
    let mut g = GlobalConfig::default();
    if !f.exists() {
        return Ok(g);
    }
    let text = fs::read_to_string(&f).map_err(|e| ConfigError(format!("{}: {e}", f.display())))?;
    let raw = parse_toml(&f, &text)?;
    for (k, v) in &raw {
        let wrong = |want: &str| ConfigError(format!("{}: {k} should be {want}, got {v}", f.display()));
        match k.as_str() {
            "max_concurrent" => {
                g.max_concurrent = v.as_integer().filter(|n| *n > 0).ok_or_else(|| wrong("a positive int"))? as usize
            }
            "notify" => g.notify = strings(v).ok_or_else(|| wrong("list of str"))?,
            "banner" => g.banner = v.as_bool().ok_or_else(|| wrong("bool"))?,
            "notify_command" => g.notify_command = v.as_str().ok_or_else(|| wrong("str"))?.to_string(),
            "retention" => g.retention = duration_value(v).unwrap_or_else(|| Err(wrong("int")))?,
            _ => {}
        }
    }
    Ok(g)
}

// ---- templates ------------------------------------------------------------------

/// A TOML basic string literal.
pub fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

pub fn default_toml(
    name: &str,
    model: &str,
    permission_mode: &str,
    workspace: &str,
    heartbeat: &str,
    active_hours: &str,
) -> String {
    DEFAULT_TOML
        .replace("{name}", name)
        .replace("\"{model}\"", &toml_str(model))
        .replace("\"{permission_mode}\"", &toml_str(permission_mode))
        .replace("\"{workspace}\"", &toml_str(workspace))
        .replace("\"{heartbeat}\"", &toml_str(heartbeat))
        .replace("\"{active_hours}\"", &toml_str(active_hours))
}

const DEFAULT_TOML: &str = r#"# Runtime config for droid "{name}". Edits take effect on the next run.

model = "{model}"              # e.g. "opus", "sonnet"; empty = Claude Code default
effort = ""                    # low | medium | high | xhigh | max; empty = default

# Droids run unattended, so nobody can answer a permission prompt.
#   auto              - Claude Code's classifier approves safe actions (recommended)
#   acceptEdits       - file edits ok; other tools need allowed_tools
#   dontAsk           - only allowed_tools, everything else denied
#   bypassPermissions - anything goes (only in a sandbox)
permission_mode = "{permission_mode}"
allowed_tools = []             # e.g. ["Bash(git *)", "Bash(gh *)", "WebFetch"]
disallowed_tools = []
add_dirs = []                  # extra directories the droid may touch
workspace = "{workspace}"      # working dir; empty = ~/.droids/droids/{name}/workspace

max_budget_usd = 5.0           # hard cap per run
task_budget_usd = 25.0         # cumulative cap per task/goal
run_timeout = "1h"             # kill a run after this long
goal_interval = "5m"           # pause between runs of an unfinished task
max_iterations = 50            # default cap on runs per task
max_errors = 3                 # consecutive failed runs before a task fails

# Heartbeat: a periodic, cheap check-in while the droid is idle. It reviews
# standing.md and the droid's queue, and queues work for itself when needed.
heartbeat = "{heartbeat}"      # e.g. "30m"; empty = off
heartbeat_model = ""           # e.g. "haiku" to keep check-ins cheap; empty = model
heartbeat_budget_usd = 0.5
active_hours = "{active_hours}"  # e.g. "08:00-20:00" (local); heartbeats only inside it

extra_args = []                # passed straight to `claude`

[env]                          # extra environment variables for the droid
"#;

pub fn default_persona(name: &str) -> String {
    format!(
        "# {name}

You are {name}, a dependable autonomous engineer. You work steadily toward the
goals you are given, keep a clear record of what you did and why, and prefer
small verified steps over large speculative ones.

## Style
- Be concrete. Verify your work (run it, test it, read it back) before calling it done.
- When something is ambiguous and a wrong guess would be costly, block and ask.
- Otherwise make a sensible decision, record it in a note, and keep going.
"
    )
}

const COORDINATOR_PERSONA: &str = "# coordinator

You are the coordinator, the crew's dispatcher. You never do the work yourself. You turn a
goal into a short roadmap of concrete items, give each item to the droid best suited to it,
and step back in only when something needs a decision: an item is blocked or failed, the
plan has to change, or the roadmap is complete.

## Style
- Plan in small, verifiable items, each one droid's job.
- Assign by persona and workspace. If no droid fits, block and ask the operator.
- When the roadmap is done, check the result against the operator's instructions before
  you call it done.
";

/// The built-in coordinator droid: created once, never removed. Its persona and config
/// are the operator's to edit afterwards.
pub fn seed_coordinator(ctx: &Ctx) -> std::io::Result<()> {
    let name = crate::ledger::COORDINATOR;
    let d = ctx.droid_dir(name);
    if d.join("droid.toml").exists() {
        return Ok(());
    }
    fs::create_dir_all(d.join("workspace"))?;
    fs::create_dir_all(d.join("runs"))?;
    // A dispatcher: it reads, edits the goal's ledger (allowed per run) and uses `droid`.
    let toml = default_toml(name, "", "dontAsk", "", "", "").replace(
        "allowed_tools = []             # e.g.",
        "allowed_tools = [\"Read\", \"Glob\", \"Grep\"]  # dispatcher only; e.g.",
    );
    fs::write(d.join("persona.md"), COORDINATOR_PERSONA)?;
    fs::write(d.join("memory.md"), format!("# {name} memory\n"))?;
    fs::write(d.join("standing.md"), default_standing(name))?;
    // droid.toml last: it is what marks the droid as existing
    fs::write(d.join("droid.toml"), toml)
}

pub fn default_standing(name: &str) -> String {
    format!(
        "# Standing orders

<!--
Things {name} should keep an eye on, checked on every heartbeat. One per line, e.g.
- Every morning, summarize overnight CI failures in repo X and queue fixes for flaky tests.
- Watch my open PRs; if review comments arrive, queue a task to address them.
Add lines with `droid standing {name} \"...\"` or edit this file (`droid edit {name} standing`).
-->
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration(" 1.5h ").unwrap(), 5400);
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("").unwrap(), 0);
        assert!(parse_duration("soon").is_err());
        assert_eq!(fmt_duration(59.9), "59s");
        assert_eq!(fmt_duration(-7200.0), "2h");
        assert_eq!(fmt_duration(90000.0), "1d");
    }

    #[test]
    fn active_hours_wraps_midnight() {
        let at = |h| NaiveTime::from_hms_opt(h, 0, 0).unwrap();
        assert!(in_active_hours("22:00-06:00", at(23)));
        assert!(in_active_hours("22:00-06:00", at(3)));
        assert!(!in_active_hours("22:00-06:00", at(12)));
        assert!(in_active_hours("08:00-20:00", at(8)));
        assert!(!in_active_hours("08:00-20:00", at(20)));
        assert!(check_hours("8:00-20:00").is_ok());
        assert!(check_hours("8-20").is_err());
        assert!(check_hours("25:00-20:00").is_err());
    }

    #[test]
    fn at_times() {
        let now = Local.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
        let ts = |y, mo, d, h, mi| Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp() as f64;
        assert_eq!(parse_at("11:30", now).unwrap(), ts(2026, 6, 1, 11, 30));
        assert_eq!(parse_at("09:00", now).unwrap(), ts(2026, 6, 2, 9, 0));
        assert_eq!(parse_at("2026-12-18 09:30", now).unwrap(), ts(2026, 12, 18, 9, 30));
        assert!(parse_at("tomorrow", now).is_err());
        assert!(parse_at("24:00", now).is_err());
    }

    #[test]
    fn coordinator_template_is_valid() {
        let t = default_toml("coordinator", "", "dontAsk", "", "", "").replace(
            "allowed_tools = []             # e.g.",
            "allowed_tools = [\"Read\", \"Glob\", \"Grep\"]  # dispatcher only; e.g.",
        );
        let cfg = parse_config("coordinator", PathBuf::from("/x"), &t, false).unwrap();
        assert_eq!(cfg.allowed_tools, ["Read", "Glob", "Grep"]);
        assert_eq!(cfg.permission_mode, "dontAsk");
    }

    #[test]
    fn template_is_valid_toml() {
        let t = default_toml("x", "opus", "auto", "/tmp/a \"b\"", "30m", "");
        let parsed: toml::Table = t.parse().unwrap();
        assert_eq!(parsed["workspace"].as_str(), Some("/tmp/a \"b\""));
        assert_eq!(parsed["heartbeat"].as_str(), Some("30m"));
    }
}
