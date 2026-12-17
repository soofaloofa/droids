//! Human-readable rendering of run transcripts (claude stream-json), and terminal colors.

use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal};
use std::path::Path;
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::text::squash;

pub struct Pal {
    pub dim: &'static str,
    pub bold: &'static str,
    pub red: &'static str,
    pub green: &'static str,
    pub cyan: &'static str,
    pub yellow: &'static str,
    pub reset: &'static str,
}

pub static PAL: LazyLock<Pal> = LazyLock::new(|| {
    let on = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let c = |s: &'static str| if on { s } else { "" };
    Pal {
        dim: c("\x1b[2m"),
        bold: c("\x1b[1m"),
        red: c("\x1b[31m"),
        green: c("\x1b[32m"),
        cyan: c("\x1b[36m"),
        yellow: c("\x1b[33m"),
        reset: c("\x1b[0m"),
    }
});

fn short(v: &Value, n: usize) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let s = squash(&s);
    if s.chars().count() <= n { s } else { format!("{}…", crate::text::head(&s, n - 1)) }
}

pub fn tool_summary(name: &str, inp: &Value) -> String {
    for key in ["command", "file_path", "pattern", "url", "query", "description", "prompt"] {
        if let Some(v) = inp.get(key) {
            return format!("{name}({})", short(v, 120));
        }
    }
    format!("{name}({})", short(inp, 120))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn plain(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

pub fn render_event(ev: &Value, full: bool) -> Option<String> {
    render_event_with(ev, full, &PAL)
}

/// Uncolored palette, for rendering transcripts into HTML/JSON.
pub const PLAIN: Pal = Pal { dim: "", bold: "", red: "", green: "", cyan: "", yellow: "", reset: "" };

pub fn render_event_with(ev: &Value, full: bool, p: &Pal) -> Option<String> {
    let (dim, bold, reset) = (p.dim, p.bold, p.reset);
    match s(ev, "type") {
        "droids_run" => Some(format!(
            "{bold}── run {} · task #{} ──{reset}\n{dim}{}{reset}",
            plain(ev.get("run_id")),
            plain(ev.get("task_id")),
            s(ev, "prompt").trim()
        )),
        "system" if s(ev, "subtype") == "init" => {
            Some(format!("{dim}session {} · model {}{reset}", plain(ev.get("session_id")), plain(ev.get("model"))))
        }
        "assistant" => {
            let mut out = vec![];
            let empty = vec![];
            let content = ev.pointer("/message/content").and_then(Value::as_array).unwrap_or(&empty);
            for block in content {
                match s(block, "type") {
                    "text" if !s(block, "text").trim().is_empty() => out.push(s(block, "text").trim().to_string()),
                    "tool_use" => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("?");
                        let inp = block
                            .get("input")
                            .filter(|i| !i.is_null())
                            .cloned()
                            .unwrap_or(Value::Object(Default::default()));
                        out.push(format!("{}→ {}{reset}", p.cyan, tool_summary(name, &inp)));
                    }
                    _ => {}
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        "user" => {
            let mut out = vec![];
            if let Some(content) = ev.pointer("/message/content").and_then(Value::as_array) {
                for block in content {
                    if s(block, "type") != "tool_result" {
                        continue;
                    }
                    let c = match block.get("content") {
                        Some(Value::Array(items)) => items
                            .iter()
                            .filter_map(|x| x.as_object())
                            .map(|x| x.get("text").and_then(Value::as_str).unwrap_or(""))
                            .collect::<Vec<_>>()
                            .join(" "),
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => String::new(),
                        Some(other) => other.to_string(),
                    };
                    let color = if truthy(block.get("is_error")) { p.red } else { dim };
                    let body = if full { c.trim().to_string() } else { short(&Value::String(c), 160) };
                    out.push(format!("{color}  ← {body}{reset}"));
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        "result" => {
            let ok = !truthy(ev.get("is_error")) && s(ev, "subtype") == "success";
            let mark =
                if ok { format!("{}✔", p.green) } else { format!("{}✘ {}", p.red, plain(ev.get("subtype"))) };
            let denials = ev.get("permission_denials").and_then(Value::as_array).map_or(0, Vec::len);
            let extra = if denials > 0 { format!(" · {denials} permission denial(s)") } else { String::new() };
            let cost = ev.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
            let secs = ev.get("duration_ms").and_then(Value::as_f64).unwrap_or(0.0).trunc() / 1000.0;
            Some(format!("{mark} {} turns · ${cost:.3} · {secs:.0}s{extra}{reset}", plain(ev.get("num_turns"))))
        }
        _ => None,
    }
}

/// Print a transcript. With `follow`, keep reading as it grows until a result
/// arrives or `stop()` says the run is over.
pub fn render_file(path: &Path, full: bool, follow: bool, stop: &dyn Fn() -> bool) -> io::Result<()> {
    let mut f = BufReader::new(File::open(path)?);
    let mut line = String::new();
    loop {
        let n = f.read_line(&mut line)?;
        if n == 0 || !line.ends_with('\n') {
            // At the end (possibly mid-line): wait for more when following.
            if !follow || stop() || crate::cli::interrupted() {
                if !line.is_empty() {
                    print_line(&line, full);
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let done = print_line(&line, full) && follow;
        line.clear();
        if done {
            return Ok(());
        }
    }
}

/// Render one stream-json line; returns true if it was the final result.
fn print_line(line: &str, full: bool) -> bool {
    let Ok(ev) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if let Some(out) = render_event(&ev, full) {
        println!("{out}");
    }
    s(&ev, "type") == "result"
}
