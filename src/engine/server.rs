//! The HTTP side of `furet serve`: 127.0.0.1 only, a random token on every request, one server per user.

use super::{Engine, Fail, ModeReq, OpenReq, QueryReq, fail};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const BODY_MAX: u64 = 4 * 1024 * 1024;

pub use herdr_kit::engine::{Info, random_hex};

fn lifecycle() -> herdr_kit::engine::Engine {
    herdr_kit::engine::Engine::new("furet", VERSION)
}

/// furet's state folder: the engine's files, tunnels, history.
pub(crate) fn dir() -> PathBuf {
    std::env::var_os("FURET_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| herdr_kit::scope::state_home().join("furet"))
}

/// Stops the running engine and waits until it has let go of its lock (closing its sessions and
/// tunnels), so another can start right after.
pub fn stop() -> bool {
    lifecycle().stop()
}

/// The running server's address and token, starting one in the background if needed.
pub fn ensure() -> Result<Info> {
    lifecycle().ensure()
}

/// Runs the server in the foreground until it's idle for `idle` with no session open, or told to stop.
pub fn serve(idle: Duration) -> Result<()> {
    let lifecycle = lifecycle();
    let Some(_lock) = lifecycle.lock()? else {
        eprintln!("furet serve is already running");
        return Ok(());
    };
    let _ = crate::panel::PANEL.refresh();
    crate::update::watch();
    let server =
        Arc::new(Server::http("127.0.0.1:0").map_err(|e| anyhow::anyhow!("cannot listen: {e}"))?);
    let port = server
        .server_addr()
        .to_ip()
        .context("not an IP listener")?
        .port();
    let info = lifecycle.publish(port)?;
    crate::tunnel::remove_on_signal(&dir().join("serve.json"));
    eprintln!(
        "furet serve {VERSION} listening on {} (pid {})",
        info.url, info.pid
    );

    let engine = Arc::new(Engine::default());
    *engine.last_request.lock().unwrap() = Some(Instant::now());
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (engine, server, stop) = (engine.clone(), server.clone(), stop.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(20));
                engine.sweep();
                let quiet = engine
                    .last_request
                    .lock()
                    .unwrap()
                    .is_none_or(|t| t.elapsed() > idle);
                if (quiet && engine.session_count() == 0) || stop.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                    server.unblock();
                    return;
                }
            }
        });
    }
    let info = Arc::new(info);
    for req in server.incoming_requests() {
        let (engine, info, flag, server) =
            (engine.clone(), info.clone(), stop.clone(), server.clone());
        std::thread::spawn(move || {
            *engine.last_request.lock().unwrap() = Some(Instant::now());
            if respond(&engine, &info, req) {
                flag.store(true, Ordering::SeqCst);
                server.unblock();
            }
        });
        if stop.load(Ordering::SeqCst) {
            break;
        }
    }
    // Request threads may still hold sessions: stop the tunnels by process group as well.
    engine.close_all();
    crate::tunnel::stop_all();
    lifecycle.retire(&info);
    eprintln!("furet serve stopped");
    Ok(())
}

fn header<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// Answers one request; true when it asked the server to stop.
fn respond(engine: &Engine, info: &Info, mut req: Request) -> bool {
    let allowed = info.allows(header(&req, "Host"), header(&req, "Authorization"));
    let (url, method) = (req.url().to_string(), req.method().clone());
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let params: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let mut body = String::new();
    // Nothing of a request is read before it's authorised.
    let read = if allowed {
        req.as_reader().take(BODY_MAX).read_to_string(&mut body)
    } else {
        Ok(0)
    };

    let mut shutdown = false;
    let result: Result<Value, Fail> = if !allowed {
        fail(401, "unauthorized")
    } else if read.is_err() {
        fail(400, "unreadable body")
    } else {
        let json = |b: &str| -> Result<Value, Fail> {
            serde_json::from_str(b).map_err(|e| Fail(400, format!("bad json: {e}")))
        };
        let parse = |b: &str| json(if b.trim().is_empty() { "{}" } else { b });
        let param = |k: &str| {
            params
                .get(k)
                .cloned()
                .ok_or_else(|| Fail(400, format!("missing ?{k}=")))
        };
        // Session routes act for the repo the caller says it's in, on that repo's sessions only.
        let root = || param("cwd").and_then(|c| engine.root_of(&c));
        match (&method, segments.as_slice()) {
            (Method::Get, ["health"]) => Ok(
                json!({ "version": VERSION, "build": info.build, "pid": info.pid, "sessions": engine.session_count() }),
            ),
            (Method::Post, ["shutdown"]) => {
                shutdown = true;
                Ok(json!({ "stopping": true }))
            }
            (Method::Get, ["connections"]) => param("cwd").and_then(|cwd| engine.connections(&cwd)),
            (Method::Get, ["connections", "draft"]) => {
                param("cwd").and_then(|c| param("name").and_then(|n| engine.draft(&c, &n)))
            }
            (Method::Post, ["connections", "disconnect"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::NameReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|r| engine.disconnect(r)),
            (Method::Post, ["connections", what @ ("test" | "save")]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::DraftReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|r| {
                    if *what == "test" {
                        engine.test(r)
                    } else {
                        engine.save(r)
                    }
                }),
            (Method::Post, ["drift"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::DriftReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|d| engine.drift(d)),
            (Method::Post, ["copy"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::CopyReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|c| engine.copy(c)),
            (Method::Get, ["history"]) => param("cwd").and_then(|c| {
                let limit = params
                    .get("limit")
                    .and_then(|l| l.parse().ok())
                    .unwrap_or(500);
                engine.history(&c, params.get("name").map(String::as_str), limit)
            }),
            (Method::Get, ["queries"]) => param("cwd").and_then(|c| engine.queries(&c)),
            (Method::Post, ["queries"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::SaveQueryReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|q| engine.save_query(q)),
            (Method::Delete, ["queries"]) => {
                param("cwd").and_then(|c| param("name").and_then(|n| engine.remove_query(&c, &n)))
            }
            (Method::Delete, ["connections"]) => {
                param("cwd").and_then(|c| param("name").and_then(|n| engine.remove(&c, &n)))
            }
            (Method::Get, ["sessions"]) => root().map(|r| engine.list(&r)),
            (Method::Post, ["sessions"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<OpenReq>(v).map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|r| engine.open(r)),
            (Method::Delete, ["sessions", id]) => root().and_then(|r| engine.close(&r, id)),
            (Method::Post, ["sessions", id, "query"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<QueryReq>(v).map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|q| root().and_then(|r| engine.query(&r, id, q))),
            (Method::Post, ["sessions", id, "cancel"]) => {
                root().and_then(|r| engine.cancel(&r, id))
            }
            (Method::Post, ["sessions", id, "mode"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<ModeReq>(v).map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|m| root().and_then(|r| engine.mode(&r, id, m))),
            (Method::Post, ["sessions", id, "apply"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::ApplyReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|a| root().and_then(|r| engine.apply(&r, id, a))),
            (Method::Post, ["sessions", id, "lookup"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::LookupReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|l| root().and_then(|r| engine.lookup(&r, id, l))),
            (Method::Post, ["sessions", id, "referrers"]) => parse(&body)
                .and_then(|v| {
                    serde_json::from_value::<super::ReferrersReq>(v)
                        .map_err(|e| Fail(400, e.to_string()))
                })
                .and_then(|q| root().and_then(|r| engine.referrers(&r, id, q))),
            (Method::Get, ["sessions", id, "catalog"]) => {
                root().and_then(|r| engine.catalog(&r, id))
            }
            (Method::Get, ["sessions", id, "table"]) => root().and_then(|r| {
                param("schema")
                    .and_then(|s| param("name").and_then(|n| engine.table(&r, id, &s, &n)))
            }),
            _ => fail(404, format!("no route for {method} {path}")),
        }
    };
    let (status, value) = match result {
        Ok(v) => (200, v),
        Err(Fail(status, msg)) => (status, json!({ "error": msg })),
    };
    let resp = Response::from_string(value.to_string())
        .with_status_code(status)
        .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
    let _ = req.respond(resp);
    shutdown
}
