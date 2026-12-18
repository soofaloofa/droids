//! `droid ui`: a local web UI served by the droid binary.
//!
//! Reads go through [`query`] on a read-only connection; every write goes through
//! [`crate::actions`], the same functions the CLI calls. [`Server::handle`] is a pure
//! request -> response function so it can be tested without sockets.

pub mod query;

use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::thread;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::actions::{self, Cancelled, DroidFile, GiveOpts, MsgState, TaskFile};
use crate::cli::CliError;
use crate::config::ConfigError;
use crate::paths::Ctx;

const INDEX: &str = include_str!("assets/index.html");
const APP_JS: &str = include_str!("assets/app.js");
const APP_CSS: &str = include_str!("assets/app.css");
const MAX_BODY: usize = 64 * 1024;
pub const TOKEN_HEADER: &str = "x-droid-token";

#[derive(Debug, Clone, Default)]
pub struct Req {
    pub method: String,
    /// path and query, as on the request line
    pub target: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub token: Option<String>,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Resp {
    fn json(status: u16, v: Value) -> Resp {
        Resp { status, content_type: "application/json; charset=utf-8", body: v.to_string().into_bytes() }
    }
    fn err(status: u16, msg: impl Into<String>) -> Resp {
        Resp::json(status, json!({"error": msg.into()}))
    }
    fn asset(content_type: &'static str, body: String) -> Resp {
        Resp { status: 200, content_type, body: body.into_bytes() }
    }
}

/// Validate and resolve the listen address. Loopback only unless `allow_remote`.
pub fn resolve_bind(host: &str, port: u16, allow_remote: bool) -> Result<SocketAddr> {
    let ip: IpAddr = if host == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.trim_matches(|c| c == '[' || c == ']')
            .parse()
            .map_err(|_| CliError(format!("bad bind address {host:?}: use an IP address or localhost")))?
    };
    if !ip.is_loopback() && !allow_remote {
        return Err(CliError(format!(
            "refusing to listen on {ip}: the UI can cancel tasks and message droids. \
             Pass --allow-remote if you really mean it"
        ))
        .into());
    }
    Ok(SocketAddr::new(ip, port))
}

/// Is `host` (a `Host` header value, with optional port) one we serve? Only `localhost` and
/// IP literals on our own port: a rebound DNS name never matches.
pub fn host_ok(host: &str, port: u16) -> bool {
    let (name, p) = match host.rsplit_once(':') {
        Some((n, p)) if !host.ends_with(']') => (n, p),
        _ => (host, ""),
    };
    if p.parse::<u16>().ok() != Some(port) {
        return false;
    }
    let name = name.trim_matches(|c| c == '[' || c == ']');
    name == "localhost" || name.parse::<IpAddr>().is_ok()
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn new_token() -> Result<String> {
    let mut b = [0u8; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

pub struct Server {
    ctx: Ctx,
    port: u16,
    token: String,
}

impl Server {
    pub fn new(ctx: Ctx, port: u16) -> Result<Server> {
        Ok(Server { ctx, port, token: new_token()? })
    }

    pub fn with_token(ctx: Ctx, port: u16, token: &str) -> Server {
        Server { ctx, port, token: token.into() }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn handle(&self, req: &Req) -> Resp {
        let Some(host) = req.host.as_deref().filter(|h| host_ok(h, self.port)) else {
            return Resp::err(421, "bad Host header");
        };
        let post = match req.method.as_str() {
            "GET" | "HEAD" => false,
            "POST" => true,
            _ => return Resp::err(405, "method not allowed"),
        };
        if let Some(o) = &req.origin {
            // a present Origin must be exactly us (cross-site GETs of JSON are also refused)
            if *o != format!("http://{host}") {
                return Resp::err(403, "bad Origin header");
            }
        }
        if post {
            if req.origin.is_none() {
                return Resp::err(403, "missing Origin header");
            }
            if !req.token.as_deref().is_some_and(|t| ct_eq(t, &self.token)) {
                return Resp::err(403, "missing or wrong token");
            }
            if req.body.len() > MAX_BODY {
                return Resp::err(413, "body too large");
            }
            if !req.content_type.as_deref().is_some_and(|c| c.starts_with("application/json")) {
                return Resp::err(415, "expected application/json");
            }
        }
        let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
        let res = if post { self.post(path, &req.body) } else { self.get(path, query) };
        match res {
            Ok(r) => r,
            Err(e) => error_resp(&e),
        }
    }

    fn get(&self, path: &str, q: &str) -> Result<Resp> {
        match path {
            "/" => return Ok(Resp::asset("text/html; charset=utf-8", INDEX.replace("{{TOKEN}}", &self.token))),
            "/app.js" => return Ok(Resp::asset("text/javascript; charset=utf-8", APP_JS.into())),
            "/app.css" => return Ok(Resp::asset("text/css; charset=utf-8", APP_CSS.into())),
            _ => {}
        }
        let Some(api) = path.strip_prefix("/api/") else { return Ok(Resp::err(404, "not found")) };
        let conn = query::open_ro(&self.ctx)?;
        let conn = conn.as_ref();
        let parts: Vec<&str> = api.split('/').collect();
        let id = |s: &str| s.parse::<i64>().map_err(|_| CliError(format!("bad id {s:?}")));
        let v = match parts.as_slice() {
            ["overview"] => query::overview(&self.ctx, conn)?,
            ["goals"] => query::goals(&self.ctx, conn)?,
            ["tasks"] => match query::TaskFilter::parse(q) {
                Ok(f) => query::tasks(conn, &f)?,
                Err(e) => return Ok(Resp::err(400, e)),
            },
            ["task", n] => match query::task_detail(&self.ctx, conn, id(n)?)? {
                Some(v) => v,
                None => return Ok(Resp::err(404, format!("no task #{n}"))),
            },
            ["droid", name] => match query::droid_detail(&self.ctx, conn, name)? {
                Some(v) => v,
                None => return Ok(Resp::err(404, format!("no droid {name:?}"))),
            },
            ["droid", name, "timeline"] => {
                let runs = query::parse_query(q)
                    .iter()
                    .find(|(k, _)| k == "runs")
                    .and_then(|(_, v)| v.parse::<i64>().ok())
                    .unwrap_or(25)
                    .clamp(1, 200);
                match query::timeline(&self.ctx, conn, name, runs)? {
                    Some(v) => v,
                    None => return Ok(Resp::err(404, format!("no droid {name:?}"))),
                }
            }
            ["run", n, "events"] => {
                let (mut after, mut max) = (None, query::DEFAULT_TAIL_BYTES);
                for (k, v) in query::parse_query(q) {
                    match k.as_str() {
                        "after" => after = Some(v.parse::<u64>().map_err(|_| CliError("bad after".into()))?),
                        "max" => max = v.parse::<u64>().map_err(|_| CliError("bad max".into()))?,
                        _ => {}
                    }
                }
                query::run_events(conn, id(n)?, after, max.clamp(1024, 4 * 1024 * 1024))?
            }
            ["run", n, "transcript"] => {
                let mut after = None;
                let mut max = query::DEFAULT_TAIL_BYTES;
                let mut full = false;
                for (k, v) in query::parse_query(q) {
                    match k.as_str() {
                        "after" => after = Some(v.parse::<u64>().map_err(|_| CliError("bad after".into()))?),
                        "max" => max = v.parse::<u64>().map_err(|_| CliError("bad max".into()))?,
                        "full" => full = v == "1",
                        _ => {}
                    }
                }
                query::transcript(conn, id(n)?, after, max, full)?
            }
            _ => return Ok(Resp::err(404, "not found")),
        };
        Ok(Resp::json(200, v))
    }

    fn post(&self, path: &str, body: &[u8]) -> Result<Resp> {
        let b: Value = serde_json::from_slice(body).map_err(|e| CliError(format!("malformed JSON: {e}")))?;
        if !b.is_object() {
            return Err(CliError("expected a JSON object".into()).into());
        }
        let s = |k: &str| b.get(k).and_then(Value::as_str);
        let req_s = |k: &str| s(k).ok_or_else(|| CliError(format!("missing string field {k:?}")));
        let int = |k: &str| match b.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_i64().map(Some).ok_or_else(|| CliError(format!("{k} must be an integer"))),
        };
        let req_id = || int("id")?.ok_or_else(|| CliError("missing id".into()));
        let flag = |k: &str| b.get(k).and_then(Value::as_bool).unwrap_or(false);
        let nonempty = |k: &str| s(k).map(str::trim).filter(|x| !x.is_empty()).map(String::from);
        match path {
            "/api/give" => {
                let budget = match b.get("budget") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(
                        v.as_f64()
                            .filter(|x| x.is_finite() && *x >= 0.0)
                            .ok_or_else(|| CliError("budget must be a non-negative number".into()))?,
                    ),
                };
                let title = req_s("title")?;
                if title.trim().is_empty() {
                    return Err(CliError("empty title".into()).into());
                }
                let o = GiveOpts {
                    droid: req_s("droid")?.to_string(),
                    title: title.to_string(),
                    body: s("body").unwrap_or("").to_string(),
                    after: nonempty("after"),
                    at: nonempty("at"),
                    every: nonempty("every"),
                    priority: int("priority")?.unwrap_or(0),
                    max_iterations: int("max_iterations")?,
                    budget,
                };
                let g = actions::give(&self.ctx, &o, flag("goal"))?;
                Ok(Resp::json(200, json!({"id": g.id, "droid_paused": g.droid_paused})))
            }
            "/api/msg" => {
                let m = actions::msg(&self.ctx, req_id()?, req_s("text")?, flag("no_wake"))?;
                let state = match m.state {
                    MsgState::Running => json!("running"),
                    MsgState::Queued => json!("queued"),
                    MsgState::Reopened(from) => json!({"reopened_from": from}),
                    MsgState::Woken => json!("woken"),
                };
                Ok(Resp::json(200, json!({"id": m.id, "state": state})))
            }
            "/api/cancel" => {
                let id = req_id()?;
                let r = match actions::cancel(&self.ctx, id, s("expect"))? {
                    Cancelled::Already(st) => json!({"id": id, "result": "already", "status": st}),
                    Cancelled::Cancelled { was_running } => {
                        json!({"id": id, "result": "cancelled", "was_running": was_running})
                    }
                };
                Ok(Resp::json(200, r))
            }
            "/api/pause" => {
                let paused =
                    b.get("paused").and_then(Value::as_bool).ok_or_else(|| CliError("paused must be a bool".into()))?;
                actions::set_paused(&self.ctx, req_s("droid")?, paused)?;
                Ok(Resp::json(200, json!({"paused": paused})))
            }
            "/api/droid/save" => {
                let which = DroidFile::parse(req_s("file")?)
                    .ok_or_else(|| CliError("file must be persona, memory, standing or config".into()))?;
                actions::save_droid_file(&self.ctx, req_s("droid")?, which, req_s("content")?, req_s("base")?)?;
                Ok(Resp::json(200, json!({"saved": true})))
            }
            "/api/task/save" => {
                let which = TaskFile::parse(req_s("file")?)
                    .ok_or_else(|| CliError("file must be instructions or ledger".into()))?;
                actions::save_task_file(&self.ctx, req_id()?, which, req_s("content")?, req_s("base")?)?;
                Ok(Resp::json(200, json!({"saved": true})))
            }
            "/api/escalate" => {
                actions::escalate(&self.ctx, req_id()?, s("why").unwrap_or(""))?;
                Ok(Resp::json(200, json!({"escalated": true})))
            }
            _ => Ok(Resp::err(404, "not found")),
        }
    }
}

fn error_resp(e: &anyhow::Error) -> Resp {
    if let Some(c) = e.downcast_ref::<CliError>() {
        let status = if c.0.contains("changed: it is now") || c.0.contains("it was edited since") {
            409
        } else if c.0.starts_with("no task") {
            404
        } else {
            400
        };
        Resp::err(status, c.0.clone())
    } else if let Some(c) = e.downcast_ref::<ConfigError>() {
        Resp::err(400, c.0.clone())
    } else if let Some(rusqlite::Error::SqliteFailure(f, _)) = e.downcast_ref::<rusqlite::Error>()
        && matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    {
        Resp::err(503, "database is busy, try again")
    } else {
        Resp::err(500, format!("{e:#}"))
    }
}

/// Run the server until the process is killed.
pub fn serve(ctx: &Ctx, host: &str, port: u16, allow_remote: bool, open: bool) -> Result<i32> {
    let addr = resolve_bind(host, port, allow_remote)?;
    let http =
        tiny_http::Server::http(addr).map_err(|e| CliError(format!("cannot listen on {addr}: {e} (try --port)")))?;
    let port = http.server_addr().to_ip().map_or(port, |a| a.port());
    // Actions are the operator's, whatever environment `droid ui` was started from.
    let mut ctx = ctx.clone();
    ctx.droid_name = None;
    ctx.task_id = None;
    ctx.actor = Some("operator".into());
    let server = Arc::new(Server::new(ctx, port)?);
    let http = Arc::new(http);
    let url = format!(
        "http://{}:{port}/",
        if addr.ip().is_loopback() { "127.0.0.1".to_string() } else { addr.ip().to_string() }
    );
    println!("droid ui: {url}  (Ctrl-C to stop)");
    if open {
        // best effort: a missing opener must not stop the server
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        if let Err(e) = std::process::Command::new(opener).arg(&url).spawn() {
            eprintln!("droid ui: could not run {opener}: {e}");
        }
    }
    if allow_remote && !addr.ip().is_loopback() {
        println!("  warning: reachable from the network; anyone who can load the page can act as you");
    }
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (http, server) = (http.clone(), server.clone());
            thread::spawn(move || {
                while let Ok(rq) = http.recv() {
                    respond(&server, rq);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().map_err(|_| anyhow!("ui worker panicked"))?;
    }
    Ok(0)
}

fn respond(server: &Server, mut rq: tiny_http::Request) {
    let hdr =
        |name: &'static str| rq.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_string());
    let (host, origin, token, content_type) = (hdr("host"), hdr("origin"), hdr(TOKEN_HEADER), hdr("content-type"));
    let mut body = vec![];
    // read at most MAX_BODY+1 so oversized bodies are detected without buffering them
    let _ = rq.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut body);
    let req = Req {
        method: rq.method().as_str().to_string(),
        target: rq.url().to_string(),
        host,
        origin,
        token,
        content_type,
        body,
    };
    let resp = server.handle(&req);
    let h = |k: &str, v: &str| tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).ok();
    let mut out = tiny_http::Response::from_data(if req.method == "HEAD" { vec![] } else { resp.body })
        .with_status_code(resp.status);
    for (k, v) in [
        ("Content-Type", resp.content_type),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        ("Referrer-Policy", "no-referrer"),
        (
            "Content-Security-Policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ] {
        if let Some(h) = h(k, v) {
            out.add_header(h);
        }
    }
    let _ = rq.respond(out);
}
