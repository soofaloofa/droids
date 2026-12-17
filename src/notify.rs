//! Operator notifications: macOS banners and/or a user-supplied command.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;

use crate::config;
use crate::paths::Ctx;
use crate::text::head;

const TARGET: &str = "droids.notify";

/// Start a detached child and reap it in the background so it never lingers as a zombie.
fn spawn_detached(cmd: &mut Command) -> std::io::Result<()> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let mut child = cmd.spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn osascript(ctx: &Ctx, title: &str, subtitle: &str, message: &str) -> std::io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let Some(osa) = ctx.which("osascript") else {
        return Ok(());
    };
    let q = |s: &str| serde_json::Value::String(s.to_string()).to_string();
    let script = format!(
        "display notification {} with title {} subtitle {}",
        q(head(message, 240)),
        q(title),
        q(subtitle)
    );
    spawn_detached(Command::new(osa).arg("-e").arg(script))
}

pub fn send(ctx: &Ctx, event: &str, droid: &str, task_id: i64, title: &str, message: &str) {
    if let Some(rec) = &ctx.notifier {
        rec.lock().unwrap().push((event.into(), droid.into(), task_id, title.into(), message.into()));
        return;
    }
    let g = match config::load_global(ctx) {
        Ok(g) => g,
        Err(e) => {
            log::warn!(target: TARGET, "notify: {e}");
            return;
        }
    };
    if !g.notify.iter().any(|e| e == event) {
        return;
    }
    log::info!(target: TARGET, "notify {event}: {droid} #{task_id} {}", head(message, 120));
    let mut result = Ok(());
    if g.banner {
        let subtitle = format!("#{task_id} {title}");
        let body = if message.is_empty() { title } else { message };
        result = osascript(ctx, &format!("{droid}: {event}"), head(&subtitle, 80), body);
    }
    if result.is_ok() && !g.notify_command.is_empty() {
        result = spawn_detached(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(&g.notify_command)
                .env("DROID_EVENT", event)
                .env("DROID_NAME", droid)
                .env("DROID_TASK_ID", task_id.to_string())
                .env("DROID_TITLE", title)
                .env("DROID_MESSAGE", head(message, 4000)),
        );
    }
    if let Err(e) = result {
        log::warn!(target: TARGET, "notify failed: {e}");
    }
}
