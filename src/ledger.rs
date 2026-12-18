//! A task's durable state: two markdown files under `~/.droids/tasks/<id>/`.
//!
//! - `instructions.md`: the operator's words (the objective, then every `droid msg`).
//!   Read-only to droids: the file is mode 0444 and runs deny `Edit` on it.
//! - `ledger.md`: the droid's own working memory (roadmap checklist, what was tried,
//!   next step). Free-form; the runtime only reads its checklist.
//!
//! Every run is a fresh Claude session that is handed both files in full, so the
//! conversation is a cache and these files are the memory.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::db::Task;
use crate::paths::Ctx;
use crate::prompts;

/// The built-in droid that plans goals and assigns their items to the crew.
pub const COORDINATOR: &str = "coordinator";
const MESSAGES_HEADING: &str = "## Operator messages";

pub fn task_dir(ctx: &Ctx, id: i64) -> PathBuf {
    ctx.home.join("tasks").join(id.to_string())
}

pub fn instructions_path(ctx: &Ctx, id: i64) -> PathBuf {
    task_dir(ctx, id).join("instructions.md")
}

pub fn ledger_path(ctx: &Ctx, id: i64) -> PathBuf {
    task_dir(ctx, id).join("ledger.md")
}

pub fn read_instructions(ctx: &Ctx, id: i64) -> String {
    fs::read_to_string(instructions_path(ctx, id)).unwrap_or_default()
}

pub fn read_ledger(ctx: &Ctx, id: i64) -> String {
    fs::read_to_string(ledger_path(ctx, id)).unwrap_or_default()
}

/// Write via a temp file and rename, so a reader never sees half a file.
fn atomic_write(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    let dir = path.parent().expect("task file has a parent");
    fs::create_dir_all(dir)?;
    let name = path.file_name().unwrap().to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp{}", std::process::id()));
    fs::write(&tmp, content)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Replace `instructions.md`. Only operator-side code calls this; the file stays read-only.
pub fn write_instructions(ctx: &Ctx, id: i64, content: &str) -> io::Result<()> {
    atomic_write(&instructions_path(ctx, id), content, 0o444)
}

pub fn write_ledger(ctx: &Ctx, id: i64, content: &str) -> io::Result<()> {
    atomic_write(&ledger_path(ctx, id), content, 0o644)
}

fn initial_instructions(task: &Task, earlier: &[(f64, String)]) -> String {
    let by = match task.created_by.as_str() {
        "operator" | "user" => "the operator".to_string(),
        d => format!("`{d}` (on the operator's behalf)"),
    };
    let mut s = format!(
        "# Instructions: #{} {}\n\n<!-- Written by {by}. Droids read this on every run and cannot edit it. -->\n\n\
         ## Objective\n\n{}\n",
        task.id, task.title, task.title
    );
    if !task.body.trim().is_empty() {
        s += &format!("\n{}\n", task.body.trim());
    }
    for (at, m) in earlier {
        s = with_message(&s, *at, m);
    }
    s
}

pub fn ledger_skeleton(task: &Task) -> String {
    let roadmap_hint = if task.kind == "goal" {
        "One item per line; start each with the droid that should do it, e.g.\n- [ ] @scout reproduce the failure"
    } else {
        "One item per line, e.g. - [ ] reproduce the failure. Tick items - [x] as they are done."
    };
    format!(
        "# Ledger: #{} {}\n\n\
         <!-- Your working memory for this task. Every run starts a fresh session: this file is all\n\
         you will know about earlier runs. Keep it current and keep it short. -->\n\n\
         ## Roadmap\n<!-- {roadmap_hint} -->\n\n\
         ## Tried and learned\n\n\
         ## Next step\n",
        task.id, task.title
    )
}

/// Append one timestamped operator message to instructions text.
fn with_message(text: &str, at: f64, msg: &str) -> String {
    let mut s = text.trim_end().to_string();
    if !s.contains(MESSAGES_HEADING) {
        s += &format!("\n\n{MESSAGES_HEADING}\n");
    }
    let mut lines = msg.trim().lines();
    let first = lines.next().unwrap_or("");
    s += &format!("\n- [{}] {first}", prompts::ts(at));
    for l in lines {
        s += &format!("\n  {l}");
    }
    s + "\n"
}

/// Create the task's files if they don't exist yet (new tasks, and tasks from before
/// ledgers existed). `earlier` are operator messages to carry into new instructions.
pub fn ensure_files(ctx: &Ctx, task: &Task, earlier: &[(f64, String)]) -> io::Result<()> {
    fs::create_dir_all(task_dir(ctx, task.id))?;
    if !instructions_path(ctx, task.id).exists() {
        write_instructions(ctx, task.id, &initial_instructions(task, earlier))?;
    }
    if !ledger_path(ctx, task.id).exists() {
        write_ledger(ctx, task.id, &ledger_skeleton(task))?;
    }
    Ok(())
}

/// Record an operator message in `instructions.md`, where it stays for the life of the task.
pub fn append_message(ctx: &Ctx, task: &Task, at: f64, msg: &str) -> io::Result<()> {
    ensure_files(ctx, task, &[])?;
    let cur = read_instructions(ctx, task.id);
    write_instructions(ctx, task.id, &with_message(&cur, at, msg))
}

/// A recurring task's next occurrence starts with a fresh ledger; the old one is kept
/// beside it as `ledger.prev.md`.
pub fn reset_ledger(ctx: &Ctx, task: &Task) -> io::Result<()> {
    let p = ledger_path(ctx, task.id);
    if p.exists() {
        fs::rename(&p, task_dir(ctx, task.id).join("ledger.prev.md"))?;
    }
    write_ledger(ctx, task.id, &ledger_skeleton(task))
}

// ---- the roadmap: the ledger's checklist ------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub done: bool,
    pub text: String,
    /// `@name` at the start of the item: the droid that should do it (goals)
    pub assignee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Roadmap {
    pub items: Vec<Item>,
}

static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[-*+]\s+\[([ xX])\]\s+(.*\S)\s*$").unwrap());
static ASSIGNEE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@([a-z][a-z0-9_-]{0,31})\b").unwrap());

impl Roadmap {
    /// Every `- [ ]` / `- [x]` line of the ledger, outside HTML comments and code fences.
    pub fn parse(ledger: &str) -> Roadmap {
        let text = COMMENT.replace_all(ledger, "");
        let mut fenced = false;
        let mut items = vec![];
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                continue;
            }
            if let Some(m) = ITEM.captures(line) {
                let text = m[2].to_string();
                let assignee = ASSIGNEE.captures(&text).map(|a| a[1].to_string());
                items.push(Item { done: &m[1] != " ", text, assignee });
            }
        }
        Roadmap { items }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn done_count(&self) -> usize {
        self.items.iter().filter(|i| i.done).count()
    }

    /// There is a checklist and every item on it is ticked.
    pub fn complete(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(|i| i.done)
    }

    /// The first unticked item: the one to work on next.
    pub fn next(&self) -> Option<&Item> {
        self.items.iter().find(|i| !i.done)
    }

    /// The items without their tick marks: a change here means the plan itself changed.
    pub fn structure(&self) -> Vec<String> {
        self.items.iter().map(|i| crate::text::squash(&i.text)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_checklist_outside_comments_and_fences() {
        let r = Roadmap::parse(
            "# L\n<!-- - [ ] not me -->\n## Roadmap\n- [x] one\n  * [ ] @scout two  \n- [X] three\n\
             ```\n- [ ] in code\n```\n- [] malformed\n- [ ]\n",
        );
        assert_eq!(r.items.len(), 3);
        assert_eq!(r.done_count(), 2);
        assert_eq!(r.next().unwrap().text, "@scout two");
        assert_eq!(r.next().unwrap().assignee.as_deref(), Some("scout"));
        assert!(!r.complete());
        assert!(Roadmap::parse("no list").is_empty());
        assert!(!Roadmap::parse("").complete());
        assert!(Roadmap::parse("- [x] a\n- [x] b").complete());
    }

    #[test]
    fn assignee_must_lead() {
        let r = Roadmap::parse("- [ ] ask @scout later\n- [ ] @Bad caps\n- [ ] @ok-1 fine");
        assert_eq!(r.items[0].assignee, None);
        assert_eq!(r.items[1].assignee, None);
        assert_eq!(r.items[2].assignee.as_deref(), Some("ok-1"));
    }

    #[test]
    fn structure_ignores_ticks() {
        let a = Roadmap::parse("- [ ] one\n- [ ] two");
        let b = Roadmap::parse("- [x] one\n- [ ]   two");
        assert_eq!(a.structure(), b.structure());
        assert_ne!(a.structure(), Roadmap::parse("- [ ] one").structure());
    }

    #[test]
    fn messages_append_with_continuations() {
        let s = with_message("# I\n\n## Objective\nx\n", 0.0, "first\nsecond line");
        let s = with_message(&s, 0.0, "again");
        assert_eq!(s.matches(MESSAGES_HEADING).count(), 1);
        assert!(s.contains("] first\n  second line\n"));
        assert!(s.trim_end().ends_with("] again"));
    }
}
