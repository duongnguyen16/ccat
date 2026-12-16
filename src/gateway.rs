//! The gateway: ccat's tiers offered to other apps (Cursor, Cline, opencode, scripts…) at a fixed local URL, in both
//! dialects: Anthropic Messages (`/v1/messages`), OpenAI Chat Completions (`/v1/chat/completions`) and Ollama
//! (`/api/chat`, `/api/generate`, `/api/tags`, `/api/show`: apps with an "Ollama" instance host), with `/v1/models` for their pickers. Each tier shows under a name of its own (Settings → Gateway; by default its model
//! id); a request runs that tier's route and fallbacks through an in-process proxy (see `proxy`), reached over
//! loopback with its token, so the gateway's keys never travel further. Claude tiers are not served: the gateway has
//! no Claude Code login. The tray (and `ccat --serve`) runs it, following the config while it runs.

use crate::common::{self, Failure};
use crate::proxy::http::{error_kind, read_request, respond, Req};
use crate::proxy::{self, Upstream};
use crate::{Config, TIERS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::Duration,
};

pub(crate) const DEFAULT_PORT: u16 = 8789;
/// Anthropic requires `max_tokens`; Chat Completions clients often leave it out. The tiers already take Claude Code's
/// 32k, so this is known to pass.
const MAX_TOKENS: u64 = 32_000;

/// Settings → Gateway.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Gateway {
    pub(crate) on: bool,
    pub(crate) port: u16,
    /// Any key, or none, is let in.
    pub(crate) any_key: bool,
    pub(crate) keys: Vec<String>,
    /// Preferred routing profile name for the gateway; "" = follow the active profile.
    pub(crate) profile: String,
    /// The model name each tier (TIERS order) shows under; "" = its default (see `default_name`).
    pub(crate) names: [String; 4],
    /// When true for tier `t`, expose its default Claude model name instead of `names[t]` / underlying model id.
    pub(crate) claude_names: [bool; 4],
    /// Emulate Anthropic's Platform API strictly (`anthropic-version` required, org & rate-limit headers,
    /// normalized SSE error/ping frames, and `/v1/messages/batches`).
    pub(crate) claude_platform_sim: bool,
    /// Allow browser SDK requests (`Origin` + `anthropic-dangerous-direct-browser-access: true`) when an API key is configured.
    pub(crate) allow_browser_cors: bool,
}

impl Default for Gateway {
    fn default() -> Self {
        Self {
            on: false,
            port: DEFAULT_PORT,
            any_key: false,
            keys: Vec::new(),
            profile: String::new(),
            names: Default::default(),
            claude_names: Default::default(),
            claude_platform_sim: false,
            allow_browser_cors: false,
        }
    }
}

pub(crate) fn new_key() -> String {
    format!("sk-ccat-{}", common::random_hex(24))
}

/// The tier routes used by the gateway: its preferred profile if configured and readable, else `cfg.tiers`.
pub(crate) fn tiers(cfg: &Config) -> [crate::Route; 4] {
    let p = cfg.gateway.profile.trim();
    if !p.is_empty() {
        if let Some(loaded) = crate::profiles::load(&crate::profiles::dir(), p) {
            return loaded;
        }
    }
    cfg.tiers.clone()
}

/// Default Claude model name for tier `t` in the gateway's active tiers.
pub(crate) fn claude_name(cfg: &Config, t: usize) -> String {
    let tiers = tiers(cfg);
    let configured = tiers[t].claude_as.trim();
    if !configured.is_empty() {
        configured.to_string()
    } else {
        crate::claude_choices(&cfg.claude_models, Some(t))
            .into_iter()
            .next()
            .unwrap_or_else(|| TIERS[t].1.to_string())
    }
}

/// Tier `t`'s name when none is set: its model id, else its key (`opus`) for a tier left at Claude Code's pick.
pub(crate) fn default_name(cfg: &Config, t: usize) -> String {
    let tiers = tiers(cfg);
    let model = crate::bare_id(&tiers[t].model);
    let model = model.split('[').next().unwrap_or("").trim();
    if model.is_empty() { TIERS[t].1.to_string() } else { model.to_string() }
}

pub(crate) fn names(cfg: &Config) -> [String; 4] {
    std::array::from_fn(|t| {
        if cfg.gateway.claude_names[t] {
            claude_name(cfg, t)
        } else {
            Some(cfg.gateway.names[t].trim())
                .filter(|n| !n.is_empty())
                .map_or_else(|| default_name(cfg, t), String::from)
        }
    })
}

/// The tier a model name asks for: a tier's name, then its key (`opus`, or an `@opus` suffix), then a name with a
/// tier's key in it (`claude-opus-…`, what Claude Code itself sends).
fn tier_of(names: &[String; 4], asked: &str) -> Option<usize> {
    let a = asked.split('[').next().unwrap_or("").trim().to_lowercase();
    let (base, suffix) = a.rsplit_once('@').unwrap_or((&a, ""));
    (0..4)
        .find(|&t| names[t].to_lowercase() == a)
        .or_else(|| (0..4).find(|&t| TIERS[t].1 == a || TIERS[t].1 == suffix))
        .or_else(|| (0..4).find(|&t| base.contains(TIERS[t].1) || (t == 0 && base.contains("mythos"))))
}

fn allowed(g: &Gateway, req: &Req) -> bool {
    if g.any_key {
        return true;
    }
    let bearer = req.header("authorization").and_then(|a| a.strip_prefix("Bearer "));
    let given = [req.header("x-api-key"), bearer];
    g.keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).any(|k| given.contains(&Some(k)))
}

fn status_path() -> PathBuf {
    crate::config_path().with_file_name("gateway-status.txt")
}

/// What the gateway last said about itself ("" = never ran), for Settings.
pub(crate) fn status() -> String {
    std::fs::read_to_string(status_path()).unwrap_or_default()
}

fn set_status(text: &str) {
    let _ = std::fs::write(status_path(), text);
}

/// Runs the gateway in the background while the config has it on, moving it when the port changes.
pub fn spawn() {
    std::thread::spawn(|| {
        let mut px: Option<proxy::Proxy> = None;
        // The address listened on (or tried), and the switch that stops its loop.
        let mut bound: Option<(String, Arc<AtomicBool>)> = None;
        loop {
            let cfg = crate::usage::read_config();
            let want = cfg.gateway.on.then(|| format!("127.0.0.1:{}", cfg.gateway.port));
            if bound.as_ref().map(|b| &b.0) != want.as_ref() {
                if let Some((_, stop)) = bound.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                match want {
                    None => set_status("off"),
                    Some(addr) => {
                        let stop = Arc::new(AtomicBool::new(false));
                        match start(&mut px, &cfg, &addr, stop.clone()) {
                            Ok(()) => set_status(&format!("listening on {addr}")),
                            Err(e) => {
                                common::log(&format!("gateway: cannot listen on {addr}: {e}"));
                                set_status(&format!("cannot listen on {addr}: {e}"));
                            }
                        }
                        // ponytail: a failed address is tried again only once the setting changes (or the tray restarts).
                        bound = Some((addr, stop));
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn start(px: &mut Option<proxy::Proxy>, cfg: &Config, addr: &str, stop: Arc<AtomicBool>) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    if px.is_none() {
        // Claude Code's tier names never reach it: the gateway sends `@tier` (see `ask`). No Claude fallbacks: no login here.
        let mut routes: Vec<proxy::Route> = (0..4).map(|t| proxy::Route { tier: TIERS[t].1, names: Vec::new(), upstream: Upstream::Official, model: String::new(), fallbacks: Vec::new() }).collect();
        // A tier that can't be served stays on Claude, which the gateway refuses with a reason.
        let tiers = tiers(cfg);
        crate::retarget(&mut routes, &tiers, &cfg.providers, &cfg.claude_models, true);
        let started = crate::start_proxy(&cfg.providers, (cfg.fail_on_limit, cfg.no_paid_fallback, cfg.compress_tool_results), &cfg.no_effort_models, routes, PathBuf::new(), true)?;
        *px = Some(started);
    }
    let px = px.clone().expect("started above");
    let http: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_connect(Some(Duration::from_secs(5))).build().into();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nodelay(true);
                    let (px, http) = (px.clone(), http.clone());
                    std::thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        serve(s, &px, &http, &crate::usage::read_config());
                    });
                }
                // ponytail: polled, so a new connection waits up to 50 ms; fine for a local API.
                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(())
}

/// Whose error shape (and request shape) a path speaks.
#[derive(Clone, Copy, PartialEq)]
enum Dialect {
    Anthropic,
    OpenAi,
    Ollama,
}

fn response_headers(sim: bool, status: u16, retry_after: Option<u64>, req_id: &str, cors_origin: Option<&str>) -> String {
    let mut h = format!("request-id: {req_id}\r\nx-request-id: {req_id}\r\n");
    if let Some(origin) = cors_origin {
        h.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\n\
             Access-Control-Expose-Headers: request-id, x-request-id, retry-after, anthropic-organization-id, anthropic-ratelimit-requests-limit, anthropic-ratelimit-requests-remaining, anthropic-ratelimit-requests-reset, anthropic-ratelimit-input-tokens-limit, anthropic-ratelimit-input-tokens-remaining, anthropic-ratelimit-input-tokens-reset, anthropic-ratelimit-output-tokens-limit, anthropic-ratelimit-output-tokens-remaining, anthropic-ratelimit-output-tokens-reset, anthropic-ratelimit-tokens-limit, anthropic-ratelimit-tokens-remaining, anthropic-ratelimit-tokens-reset\r\n"
        ));
    }
    let ra = retry_after.or((status == 429).then_some(5));
    if let Some(r) = ra {
        h.push_str(&format!("Retry-After: {r}\r\n"));
    }
    if sim {
        let reset_at = rfc3339(crate::now() + ra.unwrap_or(60));
        let (req_rem, tok_rem) = if status == 429 { (0, 0) } else { (999, 999_999) };
        h.push_str(&format!(
            "anthropic-organization-id: org_ccat_local\r\n\
             anthropic-ratelimit-requests-limit: 1000\r\n\
             anthropic-ratelimit-requests-remaining: {req_rem}\r\n\
             anthropic-ratelimit-requests-reset: {reset_at}\r\n\
             anthropic-ratelimit-input-tokens-limit: 1000000\r\n\
             anthropic-ratelimit-input-tokens-remaining: {tok_rem}\r\n\
             anthropic-ratelimit-input-tokens-reset: {reset_at}\r\n\
             anthropic-ratelimit-output-tokens-limit: 1000000\r\n\
             anthropic-ratelimit-output-tokens-remaining: {tok_rem}\r\n\
             anthropic-ratelimit-output-tokens-reset: {reset_at}\r\n\
             anthropic-ratelimit-tokens-limit: 1000000\r\n\
             anthropic-ratelimit-tokens-remaining: {tok_rem}\r\n\
             anthropic-ratelimit-tokens-reset: {reset_at}\r\n"
        ));
    } else if status == 429 || retry_after.is_some() {
        h.push_str("anthropic-ratelimit-requests-remaining: 0\r\nanthropic-ratelimit-tokens-remaining: 0\r\n");
    }
    h
}

fn valid_anthropic_version(v: &str) -> bool {
    v.len() == 10
        && v.as_bytes()[4] == b'-'
        && v.as_bytes()[7] == b'-'
        && v.bytes().enumerate().all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (char::from(b[i + 1]).to_digit(16), char::from(b[i + 2]).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(raw_path: &str, key: &str) -> Option<String> {
    let (_, qs) = raw_path.split_once('?')?;
    qs.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (percent_decode(k) == key).then(|| percent_decode(v))
    })
}

fn paginate_by_id(data: &mut Vec<Value>, raw_path: &str) -> (bool, Option<Value>, Option<Value>) {
    let after_id = query_param(raw_path, "after_id");
    let before_id = query_param(raw_path, "before_id");
    let limit = query_param(raw_path, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .map(|n| n.clamp(1, 1000))
        .unwrap_or(20);
    if let Some(ref aid) = after_id {
        if let Some(pos) = data.iter().position(|m| m["id"] == *aid) {
            data.drain(..=pos);
        } else {
            data.clear();
        }
    }
    if let Some(ref bid) = before_id {
        if let Some(pos) = data.iter().position(|m| m["id"] == *bid) {
            data.truncate(pos);
        } else {
            data.clear();
        }
    }
    let has_more = data.len() > limit;
    if has_more {
        if before_id.is_some() && after_id.is_none() {
            let drop_n = data.len() - limit;
            data.drain(..drop_n);
        } else {
            data.truncate(limit);
        }
    }
    let first = data.first().map(|d| d["id"].clone());
    let last = data.last().map(|d| d["id"].clone());
    (has_more, first, last)
}

fn display_name_for(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    if !lower.starts_with("claude-") {
        return id.to_string();
    }
    let mut parts: Vec<&str> = lower.split('-').filter(|p| !p.is_empty()).collect();
    if parts.last().is_some_and(|p| p.len() == 8 && p.bytes().all(|b| b.is_ascii_digit())) {
        parts.pop();
    }
    let mut out: Vec<String> = Vec::new();
    let mut nums: Vec<&str> = Vec::new();
    let flush_nums = |nums: &mut Vec<&str>, out: &mut Vec<String>| {
        if !nums.is_empty() {
            out.push(nums.join("."));
            nums.clear();
        }
    };
    for part in parts {
        if part.bytes().all(|b| b.is_ascii_digit()) {
            nums.push(part);
        } else {
            flush_nums(&mut nums, &mut out);
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                out.push(format!("{}{}", first.to_ascii_uppercase(), chars.as_str()));
            }
        }
    }
    flush_nums(&mut nums, &mut out);
    out.join(" ")
}

fn model_entry(id: &str, tier: &str, is_claude: bool, effort_supported: bool) -> Value {
    json!({
        "id": id,
        "object": "model",
        "type": "model",
        "display_name": display_name_for(id),
        "created": 1_767_225_600u64,
        "created_at": "2026-01-01T00:00:00Z",
        "owned_by": if is_claude { "anthropic" } else { "ccat" },
        "tier": tier,
        "max_input_tokens": if is_claude && (id.contains("-5-") || id.contains("-5.")) { 1_000_000 } else { 200_000 },
        "max_tokens": 64_000,
        "capabilities": {
            "batch": { "supported": true },
            "citations": { "supported": true },
            "code_execution": { "supported": false },
            "context_management": {
                "supported": true,
                "clear_thinking_20251015": { "supported": true },
                "clear_tool_uses_20250919": { "supported": true },
                "compact_20260112": { "supported": true }
            },
            "effort": {
                "supported": effort_supported,
                "low": { "supported": effort_supported },
                "medium": { "supported": effort_supported },
                "high": { "supported": effort_supported },
                "xhigh": { "supported": effort_supported },
                "max": { "supported": effort_supported }
            },
            "image_input": { "supported": true },
            "pdf_input": { "supported": true },
            "structured_outputs": { "supported": true },
            "thinking": {
                "supported": true,
                "types": {
                    "adaptive": { "supported": effort_supported },
                    "enabled": { "supported": true }
                }
            }
        }
    })
}

fn fail_with(s: &mut TcpStream, dialect: Dialect, f: Failure, sim: bool, cors_origin: Option<&str>) {
    let req_id = format!("req_{}", common::random_hex(12));
    let extra = response_headers(sim && dialect == Dialect::Anthropic, f.status, f.retry_after, &req_id, cors_origin);
    match dialect {
        Dialect::OpenAi => respond(s, f.status, &json!({ "error": { "message": f.message, "type": error_kind(f.status), "code": f.status } }), &extra),
        Dialect::Ollama => respond(s, f.status, &json!({ "error": f.message }), &extra),
        Dialect::Anthropic => respond(s, f.status, &json!({ "type": "error", "error": { "type": error_kind(f.status), "message": f.message }, "request_id": req_id }), &extra),
    }
}

fn failure(status: u16, message: String) -> Failure {
    Failure { status, message, retry_after: None, network: false, model_stop: false }
}

fn resolve_tier(px: &proxy::Proxy, names: &[String; 4], asked: &str) -> Result<usize, Failure> {
    let asked_clean = asked.strip_suffix(":latest").unwrap_or(asked);
    if common::is_disabled_model(asked_clean) {
        return Err(failure(400, format!("model \"{asked}\" is disabled and cannot be called")));
    }
    let t = tier_of(names, asked_clean).ok_or_else(|| failure(404, format!("ccat gateway has no model \"{asked}\"; it serves {}", names.join(", "))))?;
    let routes = px.routes.read().unwrap();
    let route_disabled = routes.get(t).is_some_and(|r| common::is_disabled_model(&r.model) && r.fallbacks.iter().all(|(_, fm)| common::is_disabled_model(fm)));
    if route_disabled {
        return Err(failure(400, format!("{}'s model is disabled and cannot be called.", TIERS[t].0)));
    }
    if routes.get(t).is_some_and(|r| r.upstream != Upstream::Official) {
        Ok(t)
    } else {
        Err(failure(400, format!("{} runs on Claude (or can't be served as set), which the gateway can't use: it has no Claude Code login. Pick another provider for it in ccat.", TIERS[t].0)))
    }
}

fn forward_anthropic(s: &mut TcpStream, px: &proxy::Proxy, http: &ureq::Agent, req: &Req, body: Value, shown_model: &str, sim: bool, cors_origin: Option<&str>) {
    let mut b = ureq::http::Request::builder().method(req.method.as_str()).uri(format!("{}{}", px.url, req.path));
    for (k, v) in &req.headers {
        let hop = matches!(
            k.as_str(),
            "host" | "content-length" | "connection" | "transfer-encoding" | "accept-encoding" | "x-ccat-token" | "x-ccat-shown-model" | "authorization" | "x-api-key"
        );
        if hop {
            continue;
        }
        let v = if k == "anthropic-beta" {
            v.split(',').map(str::trim).filter(|f| !f.starts_with("oauth-")).collect::<Vec<_>>().join(",")
        } else {
            v.clone()
        };
        if !v.is_empty() {
            b = b.header(k.as_str(), v);
        }
    }
    if req.header("anthropic-version").is_none() {
        b = b.header("anthropic-version", "2023-06-01");
    }
    b = b
        .header("x-api-key", &px.token)
        .header("authorization", format!("Bearer {}", px.token))
        .header("x-ccat-shown-model", shown_model);
    let payload = body.to_string().into_bytes();
    let mut res = match b.body(payload).map(|r| http.run(r)) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return fail_with(s, Dialect::Anthropic, failure(529, format!("ccat gateway: {e}")), sim, cors_origin),
        Err(e) => return fail_with(s, Dialect::Anthropic, failure(400, format!("ccat gateway: {e}")), sim, cors_origin),
    };
    let status = res.status().as_u16();
    let req_id = res
        .headers()
        .get("request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("req_{}", common::random_hex(12)), str::to_string);
    let retry_after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()?.trim().parse().ok());
    let extra = response_headers(sim, status, retry_after, &req_id, cors_origin);
    if status != 200 {
        let text = res.body_mut().with_config().limit(1 << 20).read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let msg = v["error"]["message"].as_str().map_or_else(|| if text.trim().is_empty() { format!("HTTP {status}") } else { text }, String::from);
        let err_type = v["error"]["type"].as_str().unwrap_or_else(|| error_kind(status));
        return respond(s, status, &json!({ "type": "error", "error": { "type": err_type, "message": msg }, "request_id": req_id }), &extra);
    }
    let sse = res.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("event-stream"));
    if !sse {
        let content_type = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let mut bytes = Vec::new();
        let _ = res.into_body().into_reader().take(64 << 20).read_to_end(&mut bytes);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n", bytes.len());
        if s.write_all(head.as_bytes()).is_ok() {
            let _ = s.write_all(&bytes);
        }
        return;
    }
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n{extra}\r\n");
    if s.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut reader = res.into_body().into_reader();
    let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(16);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 << 10];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    break;
                }
            }
        }
    });
    let mut tail: Vec<u8> = Vec::new();
    let mut saw_end = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(bytes)) => {
                if s.write_all(&bytes).is_err() || s.flush().is_err() {
                    return;
                }
                tail.extend_from_slice(&bytes);
                if tail.len() > 512 {
                    let drop_n = tail.len() - 512;
                    tail.drain(..drop_n);
                }
                let t = String::from_utf8_lossy(&tail);
                if t.contains("message_stop") || t.contains("event: error") || t.contains("\"type\":\"error\"") || t.contains("\"type\": \"error\"") {
                    saw_end = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if s.write_all(b"event: ping\ndata: {\"type\":\"ping\"}\n\n").is_err() || s.flush().is_err() {
                    return;
                }
            }
            Ok(Err(err)) => {
                if !saw_end {
                    let ev = json!({ "type": "error", "error": { "type": "api_error", "message": format!("upstream stream error: {err}") } });
                    let _ = s.write_all(format!("event: error\ndata: {ev}\n\n").as_bytes());
                    let _ = s.flush();
                }
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !saw_end {
                    let ev = json!({ "type": "error", "error": { "type": "overloaded_error", "message": "upstream stream ended unexpectedly before message_stop" } });
                    let _ = s.write_all(format!("event: error\ndata: {ev}\n\n").as_bytes());
                    let _ = s.flush();
                }
                return;
            }
        }
    }
}

mod batches {
    use super::*;

    pub(super) enum BatchItemState {
        Processing,
        Succeeded(Value),
        Errored(Value),
        Canceled,
    }

    pub(super) struct BatchItem {
        custom_id: String,
        state: BatchItemState,
    }

    pub(super) struct BatchRecord {
        pub(super) id: String,
        created_at: String,
        expires_at: String,
        ended_at: Option<String>,
        cancel_initiated_at: Option<String>,
        canceling: bool,
        pub(super) processing_status: &'static str,
        items: Vec<BatchItem>,
    }

    impl BatchRecord {
        pub(super) fn to_json(&self) -> Value {
            let (mut processing, mut succeeded, mut errored, mut canceled) = (0u64, 0u64, 0u64, 0u64);
            for item in &self.items {
                match item.state {
                    BatchItemState::Processing => processing += 1,
                    BatchItemState::Succeeded(_) => succeeded += 1,
                    BatchItemState::Errored(_) => errored += 1,
                    BatchItemState::Canceled => canceled += 1,
                }
            }
            let results_url = (self.processing_status == "ended").then(|| format!("/v1/messages/batches/{}/results", self.id));
            json!({
                "id": self.id,
                "type": "message_batch",
                "processing_status": self.processing_status,
                "request_counts": {
                    "processing": processing,
                    "succeeded": succeeded,
                    "errored": errored,
                    "canceled": canceled,
                    "expired": 0
                },
                "ended_at": self.ended_at,
                "created_at": self.created_at,
                "expires_at": self.expires_at,
                "cancel_initiated_at": self.cancel_initiated_at,
                "archived_at": Value::Null,
                "results_url": results_url
            })
        }

        pub(super) fn results_jsonl(&self) -> String {
            let mut out = String::new();
            for item in &self.items {
                let result = match &item.state {
                    BatchItemState::Succeeded(msg) => json!({ "type": "succeeded", "message": msg }),
                    BatchItemState::Errored(err) => json!({ "type": "errored", "error": err }),
                    BatchItemState::Canceled | BatchItemState::Processing => json!({ "type": "canceled" }),
                };
                out.push_str(&json!({ "custom_id": item.custom_id, "result": result }).to_string());
                out.push('\n');
            }
            out
        }
    }

    fn store() -> &'static Mutex<Vec<Arc<Mutex<BatchRecord>>>> {
        static STORE: OnceLock<Mutex<Vec<Arc<Mutex<BatchRecord>>>>> = OnceLock::new();
        STORE.get_or_init(Default::default)
    }

    fn find(id: &str) -> Option<Arc<Mutex<BatchRecord>>> {
        store().lock().unwrap().iter().find(|b| b.lock().unwrap().id == id).cloned()
    }

    pub(super) fn list(raw_path: &str) -> Value {
        let mut data: Vec<Value> = store().lock().unwrap().iter().map(|b| b.lock().unwrap().to_json()).collect();
        let (has_more, first_id, last_id) = paginate_by_id(&mut data, raw_path);
        json!({ "data": data, "has_more": has_more, "first_id": first_id, "last_id": last_id })
    }

    pub(super) fn get(id: &str) -> Result<Value, Failure> {
        let b = find(id).ok_or_else(|| failure(404, format!("message batch {id} not found")))?;
        let v = b.lock().unwrap().to_json();
        Ok(v)
    }

    pub(super) fn cancel(id: &str) -> Result<Value, Failure> {
        let b = find(id).ok_or_else(|| failure(404, format!("message batch {id} not found")))?;
        let mut g = b.lock().unwrap();
        if g.processing_status == "ended" {
            return Err(failure(409, format!("message batch {id} has already ended")));
        }
        g.canceling = true;
        g.processing_status = "canceling";
        if g.cancel_initiated_at.is_none() {
            g.cancel_initiated_at = Some(rfc3339(crate::now()));
        }
        Ok(g.to_json())
    }

    pub(super) fn results(id: &str) -> Result<String, Failure> {
        let b = find(id).ok_or_else(|| failure(404, format!("message batch {id} not found")))?;
        let g = b.lock().unwrap();
        if g.processing_status != "ended" {
            return Err(failure(409, format!("message batch {id} is still {}", g.processing_status)));
        }
        Ok(g.results_jsonl())
    }

    pub(super) fn delete(id: &str) -> Result<Value, Failure> {
        let b = find(id).ok_or_else(|| failure(404, format!("message batch {id} not found")))?;
        if b.lock().unwrap().processing_status != "ended" {
            return Err(failure(409, format!("cannot delete message batch {id} while still processing")));
        }
        store().lock().unwrap().retain(|x| x.lock().unwrap().id != id);
        Ok(json!({ "id": id, "type": "message_batch_deleted" }))
    }

    pub(super) fn create(req_body: &[u8], px: proxy::Proxy, http: ureq::Agent, names: [String; 4], claude_names: [bool; 4]) -> Result<Value, Failure> {
        let body: Value = serde_json::from_slice(req_body).map_err(|e| failure(400, format!("body is not JSON: {e}")))?;
        let list = body["requests"].as_array().ok_or_else(|| failure(400, "`requests` must be a non-empty array".into()))?;
        if list.is_empty() {
            return Err(failure(400, "`requests` must contain at least 1 request".into()));
        }
        let mut seen = HashSet::with_capacity(list.len());
        let mut jobs: Vec<(String, Value)> = Vec::with_capacity(list.len());
        let mut items: Vec<BatchItem> = Vec::with_capacity(list.len());
        for (idx, item) in list.iter().enumerate() {
            let cid = item["custom_id"].as_str().map(str::trim).unwrap_or("");
            if cid.is_empty() || cid.len() > 64 {
                return Err(failure(400, format!("requests[{idx}].custom_id must be 1..=64 characters")));
            }
            if !seen.insert(cid.to_string()) {
                return Err(failure(400, format!("duplicate custom_id \"{cid}\"")));
            }
            let params = item.get("params").filter(|p| p.is_object()).ok_or_else(|| failure(400, format!("requests[{idx}].params must be an object")))?;
            jobs.push((cid.to_string(), params.clone()));
            items.push(BatchItem { custom_id: cid.to_string(), state: BatchItemState::Processing });
        }
        let now = crate::now();
        let rec = Arc::new(Mutex::new(BatchRecord {
            id: format!("msgbatch_{}", common::random_hex(12)),
            created_at: rfc3339(now),
            expires_at: rfc3339(now + 86_400),
            ended_at: None,
            cancel_initiated_at: None,
            canceling: false,
            processing_status: "in_progress",
            items,
        }));
        let initial = rec.lock().unwrap().to_json();
        {
            let mut st = store().lock().unwrap();
            st.insert(0, rec.clone());
            if st.len() > 200 {
                st.truncate(200);
            }
        }
        std::thread::spawn(move || {
            for (idx, (_, mut params)) in jobs.into_iter().enumerate() {
                if rec.lock().unwrap().canceling {
                    let mut g = rec.lock().unwrap();
                    for it in g.items.iter_mut().skip(idx) {
                        if matches!(it.state, BatchItemState::Processing) {
                            it.state = BatchItemState::Canceled;
                        }
                    }
                    break;
                }
                let asked = params["model"].as_str().unwrap_or("").to_string();
                let state = match resolve_tier(&px, &names, &asked) {
                    Ok(t) => {
                        let shown = if claude_names[t] {
                            names[t].clone()
                        } else {
                            let clean = asked.split('[').next().unwrap_or("").trim();
                            if clean.is_empty() { names[t].clone() } else { clean.to_string() }
                        };
                        params["model"] = json!(format!("{}@{}", names[t], TIERS[t].1));
                        params["stream"] = json!(false);
                        match http
                            .post(format!("{}/v1/messages", px.url))
                            .header("x-api-key", &px.token)
                            .header("authorization", format!("Bearer {}", px.token))
                            .header("x-ccat-shown-model", &shown)
                            .header("anthropic-version", "2023-06-01")
                            .header("content-type", "application/json")
                            .send(params.to_string())
                        {
                            Ok(mut res) => {
                                let status = res.status().as_u16();
                                let text = res.body_mut().with_config().limit(16 << 20).read_to_string().unwrap_or_default();
                                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                                if status == 200 {
                                    BatchItemState::Succeeded(v)
                                } else {
                                    let msg = v["error"]["message"].as_str().unwrap_or(&text);
                                    let kind = v["error"]["type"].as_str().unwrap_or_else(|| error_kind(status));
                                    BatchItemState::Errored(json!({ "type": "error", "error": { "type": kind, "message": msg } }))
                                }
                            }
                            Err(e) => BatchItemState::Errored(json!({ "type": "error", "error": { "type": "api_error", "message": format!("batch request error: {e}") } })),
                        }
                    }
                    Err(f) => BatchItemState::Errored(json!({ "type": "error", "error": { "type": error_kind(f.status), "message": f.message } })),
                };
                rec.lock().unwrap().items[idx].state = state;
            }
            let mut g = rec.lock().unwrap();
            g.processing_status = "ended";
            g.ended_at = Some(rfc3339(crate::now()));
        });
        Ok(initial)
    }
}

fn serve(mut s: TcpStream, px: &proxy::Proxy, http: &ureq::Agent, cfg: &Config) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    let sim = cfg.gateway.claude_platform_sim;
    let req = match read_request(&s) {
        Ok(r) => r,
        Err(e) => return fail_with(&mut s, Dialect::Anthropic, failure(400, format!("bad request: {e}")), sim, None),
    };
    let path = req.path.split('?').next().unwrap_or("").to_string();
    let dialect = if path.ends_with("/chat/completions") {
        Dialect::OpenAi
    } else if path.starts_with("/api/") || path == "/" {
        Dialect::Ollama
    } else {
        Dialect::Anthropic
    };
    // Claude Code probes connectivity before its first request.
    if path == "/api/hello" {
        return respond(&mut s, 200, &json!({}), &response_headers(sim, 200, None, &format!("req_{}", common::random_hex(12)), None));
    }
    // Web pages are kept out unless explicitly enabled in Settings (`allow_browser_cors`) AND carrying
    // `anthropic-dangerous-direct-browser-access: true` with API key enforcement (`!any_key`).
    let host = req.header("host").unwrap_or("").rsplit_once(':').map_or(req.header("host").unwrap_or(""), |(h, _)| h);
    let allowed_host = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "desktop-mpfdrrg")
        || host.starts_with("100.")
        || host.ends_with(".ts.net")
        || host.starts_with("192.168.")
        || host.starts_with("10.")
        || host.starts_with("172.");
    if !allowed_host {
        return fail_with(&mut s, dialect, failure(403, "ccat gateway: only apps on this machine or tailnet (no browser pages)".into()), sim, None);
    }
    let browser_opt_in = cfg.gateway.allow_browser_cors
        && !cfg.gateway.any_key
        && (req.header("anthropic-dangerous-direct-browser-access").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || (req.method == "OPTIONS"
                && req
                    .header("access-control-request-headers")
                    .is_some_and(|h| h.to_ascii_lowercase().contains("anthropic-dangerous-direct-browser-access"))));
    let cors_origin = req.header("origin").filter(|o| browser_opt_in && !o.contains(['\r', '\n'])).map(str::to_string);
    if req.header("origin").is_some() && cors_origin.is_none() {
        return fail_with(&mut s, dialect, failure(403, "ccat gateway: only apps on this machine or tailnet (no browser pages)".into()), sim, None);
    }
    if req.method == "OPTIONS" {
        if let Some(origin) = cors_origin.as_deref() {
            let _ = write!(
                s,
                "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, authorization, x-api-key, anthropic-version, anthropic-beta, anthropic-dangerous-direct-browser-access\r\nAccess-Control-Max-Age: 86400\r\nConnection: close\r\n\r\n"
            );
            return;
        }
    }
    if !cfg.gateway.on {
        return fail_with(&mut s, dialect, failure(503, "ccat gateway is turned off (Settings → Gateway)".into()), sim, cors_origin.as_deref());
    }
    let req_id = format!("req_{}", common::random_hex(12));
    let extra = response_headers(sim && dialect == Dialect::Anthropic, 200, None, &req_id, cors_origin.as_deref());
    // What Ollama clients ask before anything else (they have no key to send): nothing private in the answers.
    match (req.method.as_str(), path.as_str()) {
        ("GET" | "HEAD", "/") => {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 17\r\nConnection: close\r\n\r\nOllama is running");
            return;
        }
        ("GET", "/api/version") => return respond(&mut s, 200, &json!({ "version": OLLAMA_VERSION }), &extra),
        _ => {}
    }
    if !allowed(&cfg.gateway, &req) {
        return fail_with(&mut s, dialect, failure(401, "ccat gateway: unknown API key (Settings → Gateway)".into()), sim, cors_origin.as_deref());
    }
    if dialect == Dialect::Anthropic {
        match req.header("anthropic-version").map(str::trim) {
            Some(ver) if !valid_anthropic_version(ver) => {
                return fail_with(
                    &mut s,
                    dialect,
                    failure(400, format!("invalid anthropic-version \"{ver}\"; expected YYYY-MM-DD (e.g. 2023-06-01)")),
                    sim,
                    cors_origin.as_deref(),
                );
            }
            None if sim => {
                return fail_with(
                    &mut s,
                    dialect,
                    failure(400, "missing required header: anthropic-version (expected YYYY-MM-DD, e.g. 2023-06-01)".into()),
                    sim,
                    cors_origin.as_deref(),
                );
            }
            _ => {}
        }
    }
    let names = names(cfg);
    let no_effort = crate::effort_disabled_set(&cfg.no_effort_models);
    let served = |t: usize| px.routes.read().unwrap().get(t).is_some_and(|r| r.upstream != Upstream::Official);
    let tier_entry = |t: usize, id: &str| {
        let is_claude = cfg.gateway.claude_names[t] || id.to_ascii_lowercase().starts_with("claude-");
        let tier_model = px.routes.read().unwrap().get(t).map(|r| r.model.clone()).unwrap_or_default();
        let effort_on = !common::is_effort_disabled(&no_effort, &tier_model);
        model_entry(id, TIERS[t].1, is_claude, effort_on)
    };
    let resolve = |asked: &str| resolve_tier(px, &names, asked);
    let fail_req = |s: &mut TcpStream, d: Dialect, f: Failure| fail_with(s, d, f, sim, cors_origin.as_deref());

    if path == "/v1/messages/batches" || path.starts_with("/v1/messages/batches/") {
        if !sim {
            return fail_req(&mut s, dialect, failure(404, "Claude Platform simulation API is off (Settings → Gateway)".into()));
        }
        match (req.method.as_str(), path.as_str()) {
            ("POST", "/v1/messages/batches") => match batches::create(&req.body, px.clone(), http.clone(), names, cfg.gateway.claude_names) {
                Ok(v) => return respond(&mut s, 200, &v, &extra),
                Err(f) => return fail_req(&mut s, dialect, f),
            },
            ("GET", "/v1/messages/batches") => return respond(&mut s, 200, &batches::list(&req.path), &extra),
            (m, p) => {
                let tail = p.strip_prefix("/v1/messages/batches/").unwrap_or("");
                if let Some(id) = tail.strip_suffix("/cancel").filter(|_| m == "POST" && !tail.contains("//")) {
                    match batches::cancel(id) {
                        Ok(v) => return respond(&mut s, 200, &v, &extra),
                        Err(f) => return fail_req(&mut s, dialect, f),
                    }
                } else if let Some(id) = tail.strip_suffix("/results").filter(|_| m == "GET") {
                    match batches::results(id) {
                        Ok(jsonl) => {
                            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-jsonl\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n", jsonl.len());
                            if s.write_all(head.as_bytes()).is_ok() {
                                let _ = s.write_all(jsonl.as_bytes());
                            }
                            return;
                        }
                        Err(f) => return fail_req(&mut s, dialect, f),
                    }
                } else if !tail.is_empty() && !tail.contains('/') && m == "GET" {
                    match batches::get(tail) {
                        Ok(v) => return respond(&mut s, 200, &v, &extra),
                        Err(f) => return fail_req(&mut s, dialect, f),
                    }
                } else if !tail.is_empty() && !tail.contains('/') && m == "DELETE" {
                    match batches::delete(tail) {
                        Ok(v) => return respond(&mut s, 200, &v, &extra),
                        Err(f) => return fail_req(&mut s, dialect, f),
                    }
                } else {
                    return fail_req(&mut s, dialect, failure(404, format!("ccat gateway has no {} {}", req.method, req.path)));
                }
            }
        }
    }

    match (req.method.as_str(), path.as_str()) {
        ("GET", "/api/tags") => {
            let mut models: Vec<Value> = Vec::new();
            for n in names.iter().enumerate().filter(|(t, _)| served(*t)).map(|(_, n)| n) {
                if !models.iter().any(|m| m["name"] == *n) {
                    models.push(json!({ "name": n, "model": n, "modified_at": rfc3339(0), "size": 0, "digest": common::random_hex(32),
                        "details": { "parent_model": "", "format": "ccat", "family": "ccat", "families": ["ccat"], "parameter_size": "", "quantization_level": "" } }));
                }
            }
            respond(&mut s, 200, &json!({ "models": models }), &extra);
        }
        ("GET", "/api/ps") => respond(&mut s, 200, &json!({ "models": [] }), &extra),
        ("POST", "/api/show") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let asked = body["model"].as_str().or(body["name"].as_str()).unwrap_or("");
            if let Err(f) = resolve(asked) {
                return fail_req(&mut s, dialect, f);
            }
            // Clients size their prompts from `<arch>.context_length`; the tiers take Claude Code's long prompts.
            respond(&mut s, 200, &json!({ "license": "", "modelfile": "", "parameters": "", "template": "", "modified_at": rfc3339(0),
                "details": { "parent_model": "", "format": "ccat", "family": "ccat", "families": ["ccat"], "parameter_size": "", "quantization_level": "" },
                "model_info": { "general.architecture": "ccat", "ccat.context_length": OLLAMA_CONTEXT },
                "capabilities": ["completion", "tools", "vision"] }), &extra);
        }
        ("POST", "/api/chat" | "/api/generate") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return fail_req(&mut s, dialect, failure(400, format!("body is not JSON: {e}"))),
            };
            let asked = body["model"].as_str().unwrap_or("").to_string();
            match resolve(&asked) {
                Ok(t) => ollama(&mut s, px, http, &body, &format!("{}@{}", names[t], TIERS[t].1), &asked, path == "/api/generate", &extra),
                Err(f) => fail_req(&mut s, dialect, f),
            }
        }
        ("GET", "/v1/models" | "/models") => {
            let mut data: Vec<Value> = Vec::new();
            for (t, n) in names.iter().enumerate().filter(|(t, _)| served(*t)) {
                if !data.iter().any(|d| d["id"] == *n) {
                    data.push(tier_entry(t, n));
                }
            }
            let (has_more, first, last) = paginate_by_id(&mut data, &req.path);
            respond(&mut s, 200, &json!({ "object": "list", "data": data, "has_more": has_more, "first_id": first, "last_id": last }), &extra);
        }
        ("GET", p) if p.starts_with("/v1/models/") || p.starts_with("/models/") => {
            let raw_id = p.strip_prefix("/v1/models/").or_else(|| p.strip_prefix("/models/")).unwrap_or("");
            let asked = percent_decode(raw_id);
            if asked.is_empty() {
                fail_req(&mut s, dialect, failure(404, format!("ccat gateway has no {} {}", req.method, req.path)));
            } else {
                match resolve(&asked) {
                    Ok(t) => respond(&mut s, 200, &tier_entry(t, &names[t]), &extra),
                    Err(f) => fail_req(&mut s, dialect, f),
                }
            }
        }
        ("POST", "/v1/messages" | "/v1/messages/count_tokens" | "/v1/chat/completions" | "/chat/completions") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return fail_req(&mut s, dialect, failure(400, format!("body is not JSON: {e}"))),
            };
            let asked = body["model"].as_str().unwrap_or("").to_string();
            let t = match resolve(&asked) {
                Ok(t) => t,
                Err(f) => return fail_req(&mut s, dialect, f),
            };
            // The tier by its suffix: the proxy's route for it, whatever the name (see `proxy::Ctx::resolve`).
            let model = format!("{}@{}", names[t], TIERS[t].1);
            if dialect == Dialect::OpenAi {
                chat(&mut s, px, http, &body, &model, &asked, &extra);
            } else {
                let shown = if cfg.gateway.claude_names[t] {
                    names[t].clone()
                } else {
                    let clean = asked.split('[').next().unwrap_or("").trim();
                    if clean.is_empty() { names[t].clone() } else { clean.to_string() }
                };
                let mut body = body;
                body["model"] = model.into();
                forward_anthropic(&mut s, px, http, &req, body, &shown, sim, cors_origin.as_deref());
            }
        }
        _ => fail_req(&mut s, dialect, failure(404, format!("ccat gateway has no {} {}", req.method, req.path))),
    }
}

// ---------------------------------------------------------------- Chat Completions ⇄ Anthropic Messages

/// The text of a Chat Completions `content`: a string, or the text parts of an array.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// A user message's `content` as Anthropic blocks: text and images (data URLs inline, others by URL).
fn user_blocks(content: &Value) -> Vec<Value> {
    let parts = match content {
        Value::Array(parts) => parts.clone(),
        other => vec![json!({ "type": "text", "text": text_of(other) })],
    };
    parts
        .iter()
        .filter_map(|p| match p["type"].as_str()? {
            "text" => p["text"].as_str().filter(|t| !t.is_empty()).map(|t| json!({ "type": "text", "text": t })),
            "image_url" => {
                let url = p["image_url"]["url"].as_str().or(p["image_url"].as_str())?;
                let source = match url.strip_prefix("data:").and_then(|d| d.split_once(";base64,")) {
                    Some((media, data)) => json!({ "type": "base64", "media_type": media, "data": data }),
                    None => json!({ "type": "url", "url": url }),
                };
                Some(json!({ "type": "image", "source": source }))
            }
            _ => None,
        })
        .collect()
}

/// A Chat Completions request as Anthropic Messages, for the model `model`.
fn to_messages(o: &Value, model: &str, stream: bool) -> Value {
    let mut system: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    // Neighbours of one role become one message (tool results after a call, then the user's text).
    let mut push = |role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        match messages.last_mut() {
            Some(m) if m["role"] == role => m["content"].as_array_mut().unwrap().extend(blocks),
            _ => messages.push(json!({ "role": role, "content": blocks })),
        }
    };
    for m in o["messages"].as_array().into_iter().flatten() {
        match m["role"].as_str().unwrap_or("") {
            "system" | "developer" => system.push(text_of(&m["content"])),
            "assistant" => {
                let mut blocks: Vec<Value> = Some(text_of(&m["content"])).filter(|t| !t.is_empty()).map(|t| json!({ "type": "text", "text": t })).into_iter().collect();
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let args = c["function"]["arguments"].as_str().unwrap_or("");
                    let input = serde_json::from_str::<Value>(args).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                    blocks.push(json!({ "type": "tool_use", "id": c["id"], "name": c["function"]["name"], "input": input }));
                }
                push("assistant", blocks);
            }
            "tool" => push("user", vec![json!({ "type": "tool_result", "tool_use_id": m["tool_call_id"], "content": text_of(&m["content"]) })]),
            _ => push("user", user_blocks(&m["content"])),
        }
    }
    let max = o["max_completion_tokens"].as_u64().or(o["max_tokens"].as_u64()).unwrap_or(MAX_TOKENS);
    let mut body = json!({ "model": model, "max_tokens": max, "messages": messages, "stream": stream });
    let system: Vec<String> = system.into_iter().filter(|s| !s.is_empty()).collect();
    if !system.is_empty() {
        body["system"] = system.join("\n\n").into();
    }
    for k in ["temperature", "top_p"] {
        if o[k].is_number() {
            body[k] = o[k].clone();
        }
    }
    match &o["stop"] {
        Value::String(s) => body["stop_sequences"] = json!([s]),
        Value::Array(a) if !a.is_empty() => body["stop_sequences"] = json!(a),
        _ => {}
    }
    if o["top_k"].is_number() {
        body["top_k"] = o["top_k"].clone();
    }
    if let Some(effort_val) = o["reasoning_effort"].as_str().or_else(|| o["reasoning"]["effort"].as_str()) {
        let low = if effort_val.eq_ignore_ascii_case("minimal") { "low".to_string() } else { effort_val.to_ascii_lowercase() };
        if matches!(low.as_str(), "none" | "disabled") {
            body["thinking"] = json!({ "type": "disabled" });
        } else if matches!(low.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
            body["output_config"] = json!({ "effort": low });
            body["thinking"] = json!({ "type": "adaptive" });
        }
    }
    if o["output_config"].is_object() {
        body["output_config"] = o["output_config"].clone();
    }
    if o["thinking"].is_object() {
        body["thinking"] = o["thinking"].clone();
    }
    if o["metadata"].is_object() {
        body["metadata"] = o["metadata"].clone();
    } else if let Some(user) = o["user"].as_str().filter(|u| !u.is_empty()) {
        body["metadata"] = json!({ "user_id": user });
    }
    let tools: Vec<Value> = o["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "function")
        .map(|t| {
            let f = &t["function"];
            let schema = if f["parameters"].is_object() { f["parameters"].clone() } else { json!({ "type": "object", "properties": {} }) };
            json!({ "name": f["name"], "description": f["description"].as_str().unwrap_or(""), "input_schema": schema })
        })
        .collect();
    if !tools.is_empty() {
        let choice = match &o["tool_choice"] {
            Value::String(c) if c == "none" => Some(json!({ "type": "none" })),
            Value::String(c) if c == "required" => Some(json!({ "type": "any" })),
            Value::Object(c) => c.get("function").and_then(|f| f["name"].as_str()).map(|n| json!({ "type": "tool", "name": n })),
            _ => None,
        };
        body["tools"] = tools.into();
        if let Some(c) = choice {
            body["tool_choice"] = c;
        }
    }
    body
}

fn finish_reason(stop: &Value) -> &'static str {
    match stop.as_str().unwrap_or("") {
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => "stop",
    }
}

/// Anthropic usage as OpenAI's: the prompt counts cached tokens too.
fn usage_of(u: &Value) -> Value {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let prompt = n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
    let out = n("output_tokens");
    json!({ "prompt_tokens": prompt, "completion_tokens": out, "total_tokens": prompt + out, "prompt_tokens_details": { "cached_tokens": n("cache_read_input_tokens") } })
}

/// A finished Anthropic message as a `chat.completion`.
fn completion(m: &Value, model: &str) -> Value {
    let blocks = m["content"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let join = |kind: &str, field: &str| blocks.iter().filter(|b| b["type"] == kind).filter_map(|b| b[field].as_str()).collect::<String>();
    let (text, reasoning) = (join("text", "text"), join("thinking", "thinking"));
    let calls: Vec<Value> = blocks
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| json!({ "id": b["id"], "type": "function", "function": { "name": b["name"], "arguments": b["input"].to_string() } }))
        .collect();
    let mut msg = json!({ "role": "assistant", "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { text.into() } });
    if !reasoning.is_empty() {
        msg["reasoning_content"] = reasoning.into();
    }
    if !calls.is_empty() {
        msg["tool_calls"] = calls.into();
    }
    json!({
        "id": format!("chatcmpl-{}", m["id"].as_str().unwrap_or("")), "object": "chat.completion", "created": crate::now(), "model": model,
        "choices": [{ "index": 0, "message": msg, "finish_reason": finish_reason(&m["stop_reason"]) }], "usage": usage_of(&m["usage"]),
    })
}

/// An Anthropic event stream turned into `chat.completion.chunk`s, one event at a time.
struct Chunks {
    id: String,
    model: String,
    created: u64,
    /// Content block index → tool call index.
    tools: HashMap<u64, usize>,
    finish: &'static str,
    /// The latest of each usage count (Anthropic's are running totals).
    usage: Map<String, Value>,
    include_usage: bool,
    done: bool,
}

impl Chunks {
    fn new(model: &str, include_usage: bool) -> Self {
        Self { id: format!("chatcmpl-{}", common::random_hex(12)), model: model.into(), created: crate::now(), tools: HashMap::new(), finish: "stop", usage: Map::new(), include_usage, done: false }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Value {
        json!({ "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model, "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] })
    }

    fn add_usage(&mut self, u: &Value) {
        for (k, v) in u.as_object().into_iter().flatten().filter(|(_, v)| v.is_u64()) {
            self.usage.insert(k.clone(), v.clone());
        }
    }

    fn event(&mut self, ev: &Value) -> Vec<Value> {
        let delta = &ev["delta"];
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                if let Some(id) = ev["message"]["id"].as_str() {
                    self.id = format!("chatcmpl-{id}");
                }
                self.add_usage(&ev["message"]["usage"]);
                vec![self.chunk(json!({ "role": "assistant", "content": "" }), None)]
            }
            "content_block_start" => {
                let b = &ev["content_block"];
                match b["type"].as_str() {
                    Some("tool_use") => {
                        let k = self.tools.len();
                        self.tools.insert(ev["index"].as_u64().unwrap_or(0), k);
                        vec![self.chunk(json!({ "tool_calls": [{ "index": k, "id": b["id"], "type": "function", "function": { "name": b["name"], "arguments": "" } }] }), None)]
                    }
                    Some("text") if b["text"].as_str().is_some_and(|t| !t.is_empty()) => vec![self.chunk(json!({ "content": b["text"] }), None)],
                    _ => Vec::new(),
                }
            }
            "content_block_delta" => match delta["type"].as_str().unwrap_or("") {
                "text_delta" => vec![self.chunk(json!({ "content": delta["text"] }), None)],
                "thinking_delta" => vec![self.chunk(json!({ "reasoning_content": delta["thinking"] }), None)],
                "input_json_delta" => match self.tools.get(&ev["index"].as_u64().unwrap_or(0)) {
                    Some(k) => vec![self.chunk(json!({ "tool_calls": [{ "index": k, "function": { "arguments": delta["partial_json"] } }] }), None)],
                    None => Vec::new(),
                },
                _ => Vec::new(),
            },
            "message_delta" => {
                self.finish = finish_reason(&delta["stop_reason"]);
                self.add_usage(&ev["usage"]);
                Vec::new()
            }
            "message_stop" => self.finish(),
            "error" => {
                self.done = true;
                vec![json!({ "error": { "message": ev["error"]["message"], "type": ev["error"]["type"] } })]
            }
            _ => Vec::new(),
        }
    }

    /// The closing chunk (and the usage one, when asked for); nothing once done.
    fn finish(&mut self) -> Vec<Value> {
        if std::mem::replace(&mut self.done, true) {
            return Vec::new();
        }
        let mut out = vec![self.chunk(json!({}), Some(self.finish))];
        if self.include_usage {
            out.push(json!({ "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model, "choices": [], "usage": usage_of(&Value::Object(self.usage.clone())) }));
        }
        out
    }
}

/// A Chat Completions request: run as Anthropic Messages on the proxy, answered in OpenAI's shape. `shown` is the
/// name the app asked for, which the answer carries.
fn chat(s: &mut TcpStream, px: &proxy::Proxy, http: &ureq::Agent, o: &Value, model: &str, shown: &str, extra: &str) {
    let stream = o["stream"].as_bool().unwrap_or(false);
    let body = to_messages(o, model, stream);
    let sent = http.post(format!("{}/v1/messages", px.url)).header("x-api-key", &px.token).header("content-type", "application/json").send(body.to_string());
    let mut res = match sent {
        Ok(r) => r,
        Err(e) => return fail_with(s, Dialect::OpenAi, failure(502, format!("ccat gateway: {e}")), false, None),
    };
    let status = res.status().as_u16();
    if status != 200 || !stream {
        let text = res.body_mut().with_config().limit(64 << 20).read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        return match status {
            200 => respond(s, 200, &completion(&v, shown), extra),
            _ => fail_with(s, Dialect::OpenAi, failure(status, v["error"]["message"].as_str().map_or(text.clone(), String::from)), false, None),
        };
    }
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n{extra}\r\n");
    if s.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut chunks = Chunks::new(shown, o["stream_options"]["include_usage"].as_bool().unwrap_or(false));
    let send = |s: &mut TcpStream, out: Vec<Value>| out.iter().all(|c| s.write_all(format!("data: {c}\n\n").as_bytes()).is_ok());
    for line in BufReader::new(res.into_body().into_reader()).lines() {
        let Ok(line) = line else { break };
        let Some(ev) = line.strip_prefix("data:").and_then(|d| serde_json::from_str::<Value>(d.trim()).ok()) else { continue };
        if !send(s, chunks.event(&ev)) {
            return; // the app hung up
        }
    }
    let rest = chunks.finish();
    if send(s, rest) {
        let _ = s.write_all(b"data: [DONE]\n\n");
    }
}

// ---------------------------------------------------------------- Ollama ⇄ Anthropic Messages

/// What `/api/version` says: clients gate features on it, so it is recent enough for tools and thinking.
const OLLAMA_VERSION: &str = "0.12.6";
/// What `/api/show` says the context is.
const OLLAMA_CONTEXT: u64 = 200_000;

/// Unix seconds as `2006-01-02T15:04:05Z` (Hinnant's civil-from-days).
fn rfc3339(t: u64) -> String {
    let (days, secs) = ((t / 86_400) as i64, t % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

/// A text and its base64 images as a Chat Completions `content`.
fn ollama_content(text: &str, images: &Value) -> Value {
    let images = images.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if images.is_empty() {
        return text.into();
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    for data in images.iter().filter_map(Value::as_str) {
        // Ollama's images carry no type; the first bytes say.
        let media = match &data[..data.len().min(4)] {
            "/9j/" => "image/jpeg",
            "R0lG" => "image/gif",
            "UklG" => "image/webp",
            _ => "image/png",
        };
        parts.push(json!({ "type": "image_url", "image_url": { "url": format!("data:{media};base64,{data}") } }));
    }
    parts.into()
}

/// An Ollama `/api/chat` or `/api/generate` request as Chat Completions, which `to_messages` takes.
fn ollama_to_chat(o: &Value, generate: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if generate {
        if let Some(system) = o["system"].as_str().filter(|s| !s.is_empty()) {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.push(json!({ "role": "user", "content": ollama_content(o["prompt"].as_str().unwrap_or(""), &o["images"]) }));
    } else {
        // Ollama's tool calls and results carry no ids; a result answers the oldest call still open.
        let mut open: std::collections::VecDeque<String> = Default::default();
        for m in o["messages"].as_array().into_iter().flatten() {
            let text = m["content"].as_str().unwrap_or("");
            match m["role"].as_str().unwrap_or("user") {
                "assistant" => {
                    let calls: Vec<Value> = m["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| {
                            let id = c["id"].as_str().map_or_else(|| format!("call_{}", common::random_hex(8)), String::from);
                            open.push_back(id.clone());
                            let args = c["function"]["arguments"].as_str().map_or_else(|| c["function"]["arguments"].to_string(), String::from);
                            json!({ "id": id, "type": "function", "function": { "name": c["function"]["name"], "arguments": args } })
                        })
                        .collect();
                    let mut a = json!({ "role": "assistant", "content": text });
                    if !calls.is_empty() {
                        a["tool_calls"] = calls.into();
                    }
                    messages.push(a);
                }
                "tool" => {
                    let id = open.pop_front().unwrap_or_else(|| format!("call_{}", common::random_hex(8)));
                    messages.push(json!({ "role": "tool", "tool_call_id": id, "content": text }));
                }
                role => messages.push(json!({ "role": role, "content": ollama_content(text, &m["images"]) })),
            }
        }
    }
    let opt = &o["options"];
    let mut chat = json!({ "messages": messages, "tools": o["tools"], "temperature": opt["temperature"], "top_p": opt["top_p"], "stop": opt["stop"] });
    // `num_predict` of -1 (or 0) is Ollama's "no limit".
    if let Some(n) = opt["num_predict"].as_u64().filter(|n| *n > 0) {
        chat["max_tokens"] = n.into();
    }
    chat
}

/// One Ollama answer line: the text, thinking and tool calls so far (a `generate` one has `response` for the message).
fn ollama_line(shown: &str, generate: bool, text: &str, thinking: &str, calls: Vec<Value>) -> Value {
    let mut v = json!({ "model": shown, "created_at": rfc3339(crate::now()), "done": false });
    if generate {
        v["response"] = text.into();
        if !thinking.is_empty() {
            v["thinking"] = thinking.into();
        }
        return v;
    }
    let mut m = json!({ "role": "assistant", "content": text });
    if !thinking.is_empty() {
        m["thinking"] = thinking.into();
    }
    if !calls.is_empty() {
        m["tool_calls"] = calls.into();
    }
    v["message"] = m;
    v
}

/// Marks `v` the last line, with the stop reason and the counts.
fn ollama_done(v: &mut Value, stop: &Value, usage: &Value, started: std::time::Instant) {
    let n = |k: &str| usage[k].as_u64().unwrap_or(0);
    v["done"] = true.into();
    v["done_reason"] = if stop == "max_tokens" { "length" } else { "stop" }.into();
    v["total_duration"] = (started.elapsed().as_nanos() as u64).into();
    v["load_duration"] = 0.into();
    v["prompt_eval_count"] = (n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens")).into();
    v["eval_count"] = n("output_tokens").into();
}

fn ollama_call(id: &Value, name: &Value, args: Value, index: usize) -> Value {
    json!({ "id": id, "function": { "index": index, "name": name, "arguments": args } })
}

/// An Ollama chat or generate request: run as Anthropic Messages on the proxy, answered in Ollama's shape (newline-delimited
/// JSON unless `stream` is false; unlike OpenAI's, Ollama streams by default).
fn ollama(s: &mut TcpStream, px: &proxy::Proxy, http: &ureq::Agent, o: &Value, model: &str, shown: &str, generate: bool, extra: &str) {
    let started = std::time::Instant::now();
    let stream = o["stream"].as_bool().unwrap_or(true);
    let body = to_messages(&ollama_to_chat(o, generate), model, stream);
    let sent = http.post(format!("{}/v1/messages", px.url)).header("x-api-key", &px.token).header("content-type", "application/json").send(body.to_string());
    let mut res = match sent {
        Ok(r) => r,
        Err(e) => return fail_with(s, Dialect::Ollama, failure(502, format!("ccat gateway: {e}")), false, None),
    };
    let status = res.status().as_u16();
    if status != 200 || !stream {
        let text = res.body_mut().with_config().limit(64 << 20).read_to_string().unwrap_or_default();
        let m: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status != 200 {
            return fail_with(s, Dialect::Ollama, failure(status, m["error"]["message"].as_str().map_or(text.clone(), String::from)), false, None);
        }
        let blocks = m["content"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let join = |kind: &str, field: &str| blocks.iter().filter(|b| b["type"] == kind).filter_map(|b| b[field].as_str()).collect::<String>();
        let calls = blocks.iter().filter(|b| b["type"] == "tool_use").enumerate().map(|(i, b)| ollama_call(&b["id"], &b["name"], b["input"].clone(), i)).collect();
        let mut line = ollama_line(shown, generate, &join("text", "text"), &join("thinking", "thinking"), calls);
        ollama_done(&mut line, &m["stop_reason"], &m["usage"], started);
        return respond(s, 200, &line, extra);
    }
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nCache-Control: no-cache\r\nConnection: close\r\n{extra}\r\n");
    if s.write_all(head.as_bytes()).is_err() {
        return;
    }
    let send = |s: &mut TcpStream, line: Value| s.write_all(format!("{line}\n").as_bytes()).is_ok();
    // Content block index → the tool call being read (id, name, its JSON so far).
    let mut tools: HashMap<u64, (Value, Value, String)> = HashMap::new();
    let (mut stop, mut usage, mut called, mut finished) = (Value::Null, Map::new(), 0, false);
    for line in BufReader::new(res.into_body().into_reader()).lines() {
        let Ok(line) = line else { break };
        let Some(ev) = line.strip_prefix("data:").and_then(|d| serde_json::from_str::<Value>(d.trim()).ok()) else { continue };
        let (delta, index) = (&ev["delta"], ev["index"].as_u64().unwrap_or(0));
        let out = match ev["type"].as_str().unwrap_or("") {
            "message_start" | "message_delta" => {
                let u = if ev["type"] == "message_start" { &ev["message"]["usage"] } else { &ev["usage"] };
                // Anthropic's counts are running totals: the latest of each wins.
                for (k, v) in u.as_object().into_iter().flatten().filter(|(_, v)| v.is_u64()) {
                    usage.insert(k.clone(), v.clone());
                }
                if ev["type"] == "message_delta" {
                    stop = delta["stop_reason"].clone();
                }
                None
            }
            "content_block_start" => {
                let b = &ev["content_block"];
                if b["type"] == "tool_use" {
                    tools.insert(index, (b["id"].clone(), b["name"].clone(), String::new()));
                }
                None
            }
            "content_block_delta" => match delta["type"].as_str().unwrap_or("") {
                "text_delta" => Some(ollama_line(shown, generate, delta["text"].as_str().unwrap_or(""), "", Vec::new())),
                "thinking_delta" => Some(ollama_line(shown, generate, "", delta["thinking"].as_str().unwrap_or(""), Vec::new())),
                "input_json_delta" => {
                    if let Some(t) = tools.get_mut(&index) {
                        t.2.push_str(delta["partial_json"].as_str().unwrap_or(""));
                    }
                    None
                }
                _ => None,
            },
            // A tool call goes out whole, its arguments an object, once its JSON is complete.
            "content_block_stop" => tools.remove(&index).map(|(id, name, json)| {
                let args = serde_json::from_str::<Value>(&json).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                called += 1;
                ollama_line(shown, generate, "", "", vec![ollama_call(&id, &name, args, called - 1)])
            }),
            "message_stop" => {
                finished = true;
                let mut last = ollama_line(shown, generate, "", "", Vec::new());
                ollama_done(&mut last, &stop, &Value::Object(usage.clone()), started);
                Some(last)
            }
            "error" => {
                let _ = send(s, json!({ "error": ev["error"]["message"] }));
                return;
            }
            _ => None,
        };
        if out.is_some_and(|l| !send(s, l)) {
            return; // the app hung up
        }
    }
    if !finished {
        let mut last = ollama_line(shown, generate, "", "", Vec::new());
        ollama_done(&mut last, &stop, &Value::Object(usage), started);
        let _ = send(s, last);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(models: [&str; 4]) -> Config {
        let mut cfg = Config::default();
        for (t, m) in models.iter().enumerate() {
            cfg.tiers[t].model = m.to_string();
            cfg.tiers[t].provider = if m.is_empty() { String::new() } else { "OR".into() };
        }
        cfg
    }

    #[test]
    fn tiers_show_under_their_model_id_claude_name_or_custom_name() {
        let mut cfg = cfg_with(["", "anthropic/gpt-x[1m]", "gemini-3.8-flash-high", ""]);
        cfg.claude_models = vec!["claude-opus-5-5".into(), "claude-sonnet-5-5".into()];
        cfg.gateway.names[3] = " fast ".into();
        cfg.gateway.claude_names[1] = true;
        let n = names(&cfg);
        assert_eq!(n, ["fable", "claude-opus-5-5", "gemini-3.8-flash-high", "fast"]);
        assert_eq!(tier_of(&n, "gemini-3.8-flash-high"), Some(2));
        assert_eq!(tier_of(&n, "claude-opus-5-5"), Some(1));
        assert_eq!(tier_of(&n, "FAST"), Some(3), "names match whatever the case");
        assert_eq!(tier_of(&n, "haiku"), Some(3), "a tier's key always works");
        assert_eq!(tier_of(&n, "whatever@opus"), Some(1));
        assert_eq!(tier_of(&n, "claude-sonnet-5-5[1m]"), Some(2), "Claude Code's own names");
        assert_eq!(tier_of(&n, "gpt-4o"), None);
    }

    #[test]
    fn chat_requests_become_anthropic_messages() {
        let o = json!({ "model": "m", "max_tokens": 50, "temperature": 0.2, "stop": "END", "messages": [
            { "role": "system", "content": "Be brief." },
            { "role": "developer", "content": [{ "type": "text", "text": "Use tools." }] },
            { "role": "user", "content": [{ "type": "text", "text": "look" }, { "type": "image_url", "image_url": { "url": "data:image/png;base64,QUJD" } }] },
            { "role": "assistant", "content": null, "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{\"path\":\"a\"}" } }] },
            { "role": "tool", "tool_call_id": "c1", "content": "file a" },
            { "role": "user", "content": "thanks" } ],
            "tools": [{ "type": "function", "function": { "name": "read", "description": "Reads", "parameters": { "type": "object", "properties": { "path": { "type": "string" } } } } }],
            "tool_choice": "required" });
        let a = to_messages(&o, "m@opus", true);
        assert_eq!(a["system"], "Be brief.\n\nUse tools.");
        assert_eq!((&a["max_tokens"], &a["temperature"], &a["stop_sequences"], &a["stream"]), (&json!(50), &json!(0.2), &json!(["END"]), &json!(true)));
        let m = a["messages"].as_array().unwrap();
        assert_eq!(m.len(), 3, "the tool result and the next user text share a message");
        assert_eq!(m[0]["content"][1]["source"], json!({ "type": "base64", "media_type": "image/png", "data": "QUJD" }));
        assert_eq!(m[1]["content"], json!([{ "type": "tool_use", "id": "c1", "name": "read", "input": { "path": "a" } }]));
        assert_eq!(m[2]["content"][0], json!({ "type": "tool_result", "tool_use_id": "c1", "content": "file a" }));
        assert_eq!(m[2]["content"][1]["text"], "thanks");
        assert_eq!(a["tools"][0]["input_schema"]["properties"]["path"]["type"], "string");
        assert_eq!(a["tool_choice"], json!({ "type": "any" }));
        let bare = to_messages(&json!({ "messages": [{ "role": "user", "content": "hi" }] }), "m", false);
        assert_eq!(bare["max_tokens"], MAX_TOKENS, "Anthropic needs one");
        assert!(bare.get("system").is_none() && bare.get("tools").is_none());
    }

    #[test]
    fn anthropic_answers_become_chat_completions() {
        let m = json!({ "id": "msg_1", "stop_reason": "tool_use", "usage": { "input_tokens": 10, "cache_read_input_tokens": 90, "output_tokens": 5 },
            "content": [{ "type": "thinking", "thinking": "hmm" }, { "type": "tool_use", "id": "t1", "name": "read", "input": { "path": "a" } }] });
        let c = completion(&m, "shown");
        assert_eq!((&c["model"], &c["choices"][0]["finish_reason"]), (&json!("shown"), &json!("tool_calls")));
        let msg = &c["choices"][0]["message"];
        assert_eq!((&msg["content"], &msg["reasoning_content"]), (&Value::Null, &json!("hmm")));
        assert_eq!(msg["tool_calls"][0]["function"], json!({ "name": "read", "arguments": "{\"path\":\"a\"}" }));
        assert_eq!((&c["usage"]["prompt_tokens"], &c["usage"]["total_tokens"], &c["usage"]["prompt_tokens_details"]["cached_tokens"]), (&json!(100), &json!(105), &json!(90)));

        let mut ch = Chunks::new("shown", true);
        let events = [
            json!({ "type": "message_start", "message": { "id": "msg_2", "usage": { "input_tokens": 7, "output_tokens": 1 } } }),
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Hi" } }),
            json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "tool_use", "id": "t2", "name": "ls", "input": {} } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "{\"d\":1}" } }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 9 } }),
            json!({ "type": "message_stop" }),
        ];
        let out: Vec<Value> = events.iter().flat_map(|e| ch.event(e)).collect();
        assert_eq!(out[0]["id"], "chatcmpl-msg_2");
        assert_eq!(out[1]["choices"][0]["delta"]["content"], "Hi");
        assert_eq!(out[2]["choices"][0]["delta"]["tool_calls"][0], json!({ "index": 0, "id": "t2", "type": "function", "function": { "name": "ls", "arguments": "" } }));
        assert_eq!(out[3]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"], "{\"d\":1}");
        assert_eq!(out[4]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!((&out[5]["usage"]["prompt_tokens"], &out[5]["usage"]["completion_tokens"]), (&json!(7), &json!(9)), "the latest running totals");
        assert!(ch.finish().is_empty(), "closed once");
    }

    #[test]
    fn ollama_requests_become_chat_completions() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        let o = json!({ "model": "m", "options": { "temperature": 0.5, "num_predict": -1, "stop": ["END"] }, "messages": [
            { "role": "system", "content": "Be brief." },
            { "role": "user", "content": "look", "images": ["/9j/QUJD"] },
            { "role": "assistant", "content": "", "tool_calls": [{ "function": { "name": "read", "arguments": { "path": "a" } } }] },
            { "role": "tool", "tool_name": "read", "content": "file a" }],
            "tools": [{ "type": "function", "function": { "name": "read", "parameters": { "type": "object" } } }] });
        let c = ollama_to_chat(&o, false);
        let m = c["messages"].as_array().unwrap();
        assert_eq!(m[1]["content"][1]["image_url"]["url"], "data:image/jpeg;base64,/9j/QUJD");
        assert_eq!(m[2]["tool_calls"][0]["function"]["arguments"], "{\"path\":\"a\"}");
        assert_eq!(m[3]["tool_call_id"], m[2]["tool_calls"][0]["id"], "the result answers the call before it");
        assert!(c.get("max_tokens").is_none_or(Value::is_null), "-1 is no limit");
        let a = to_messages(&c, "m@opus", false);
        assert_eq!((&a["temperature"], &a["stop_sequences"], &a["messages"][2]["content"][0]["type"]), (&json!(0.5), &json!(["END"]), &json!("tool_result")));
        let g = ollama_to_chat(&json!({ "prompt": "hi", "system": "s", "options": { "num_predict": 7 } }), true);
        assert_eq!((&g["messages"][0]["content"], &g["messages"][1]["content"], &g["max_tokens"]), (&json!("s"), &json!("hi"), &json!(7)));
    }

    /// A fake Anthropic-compatible endpoint: a streamed or whole answer with a tool call, and what reached it.
    fn fake_endpoint() -> (String, Arc<std::sync::Mutex<Vec<(Value, String)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let req = read_request(&s).unwrap();
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let auth = format!("{} {}", req.header("x-api-key").unwrap_or("-"), req.header("authorization").unwrap_or("-"));
                log.lock().unwrap().push((body.clone(), auth));
                let (kind, text) = if body["stream"] == true {
                    let ev = |v: Value| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
                    let text = [
                        json!({ "type": "message_start", "message": { "id": "msg_s", "usage": { "input_tokens": 3 } } }),
                        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "tool_use", "id": "t1", "name": "read", "input": {} } }),
                        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "input_json_delta", "partial_json": "{\"path\":\"x\"}" } }),
                        json!({ "type": "content_block_stop", "index": 0 }),
                        json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 4 } }),
                        json!({ "type": "message_stop" }),
                    ].map(ev).concat();
                    ("text/event-stream", text)
                } else {
                    ("application/json", json!({ "id": "msg_j", "type": "message", "role": "assistant", "stop_reason": "end_turn", "usage": { "input_tokens": 3, "output_tokens": 1 }, "content": [{ "type": "text", "text": "pong" }] }).to_string())
                };
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n{text}", text.len());
            }
        });
        (url, seen)
    }

    #[test]
    fn gateway_serves_both_dialects_with_its_own_keys() {
        let (url, seen) = fake_endpoint();
        let up = Upstream::Endpoint { name: "OR".into(), url, key: "endpoint-key".into() };
        let mut routes: Vec<proxy::Route> = (0..4).map(|t| proxy::Route { tier: TIERS[t].1, names: Vec::new(), upstream: Upstream::Official, model: String::new(), fallbacks: Vec::new() }).collect();
        routes[2] = proxy::Route { upstream: up, model: "vendor/m".into(), ..routes[2].clone() };
        let px = proxy::start(Vec::new(), Vec::new(), Vec::new(), routes, PathBuf::new()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // Read for each request, as the real one reads the config.
        let shared = Arc::new(std::sync::Mutex::new(Gateway { on: true, keys: vec!["sk-ccat-good".into()], ..Default::default() }));
        let (gpx, gate) = (px.clone(), shared.clone());
        std::thread::spawn(move || {
            let http: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            for s in listener.incoming().flatten() {
                let mut cfg = cfg_with(["", "", "vendor/m", ""]);
                cfg.gateway = gate.lock().unwrap().clone();
                serve(s, &gpx, &http, &cfg);
            }
        });
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let post = |path: &str, key: &str, body: Value| {
            let mut r = agent.post(format!("{base}{path}")).header("authorization", format!("Bearer {key}")).send(body.to_string()).unwrap();
            (r.status().as_u16(), r.body_mut().read_to_string().unwrap())
        };
        let hi = |model: &str, stream: bool| json!({ "model": model, "stream": stream, "messages": [{ "role": "user", "content": "ping" }] });

        assert_eq!(post("/v1/chat/completions", "sk-ccat-bad", hi("vendor/m", false)).0, 401);
        let (status, text) = post("/v1/chat/completions", "sk-ccat-good", hi("vendor/m", false));
        assert_eq!(status, 200, "{text}");
        let c: Value = serde_json::from_str(&text).unwrap();
        assert_eq!((&c["choices"][0]["message"]["content"], &c["model"]), (&json!("pong"), &json!("vendor/m")));
        let (body, auth) = seen.lock().unwrap().last().cloned().unwrap();
        assert_eq!(body["model"], "vendor/m");
        assert_eq!(auth, "endpoint-key Bearer endpoint-key", "the endpoint gets its own key; the app's key stays in the gateway");

        let (status, text) = post("/v1/chat/completions", "sk-ccat-good", hi("sonnet", true));
        assert_eq!(status, 200, "{text}");
        assert!(text.contains(r#""tool_calls":[{"index":0,"id":"t1","type":"function","function":{"name":"read","arguments":""}}]"#), "{text}");
        assert!(text.contains(r#""finish_reason":"tool_calls""#) && text.trim_end().ends_with("data: [DONE]"), "{text}");

        let anthropic = json!({ "model": "vendor/m", "max_tokens": 9, "messages": [{ "role": "user", "content": "ping" }] });
        let mut r = agent.post(format!("{base}/v1/messages")).header("x-api-key", "sk-ccat-good").header("anthropic-version", "2023-06-01").send(anthropic.to_string()).unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert!(r.body_mut().read_to_string().unwrap().contains("pong"));
        assert!(!seen.lock().unwrap().iter().any(|(_, a)| a.contains("sk-ccat")), "no gateway key ever reaches the endpoint");

        assert_eq!(post("/v1/chat/completions", "sk-ccat-good", hi("gpt-4o", false)).0, 404, "unknown names are refused, never sent on");
        let (status, text) = post("/v1/chat/completions", "sk-ccat-good", hi("opus", false));
        assert_eq!(status, 400, "a Claude tier has no login here: {text}");

        let mut r = agent.get(format!("{base}/v1/models")).header("x-api-key", "sk-ccat-good").call().unwrap();
        let models: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(), ["vendor/m"], "only the tiers it serves");

        // Ollama clients: the greeting and version need no key; the rest does, and errors are `{ "error": "…" }`.
        let (mut hello, mut version) = (agent.get(format!("{base}/")).call().unwrap(), agent.get(format!("{base}/api/version")).call().unwrap());
        assert_eq!(hello.body_mut().read_to_string().unwrap(), "Ollama is running");
        assert_eq!(serde_json::from_str::<Value>(&version.body_mut().read_to_string().unwrap()).unwrap()["version"], OLLAMA_VERSION);
        let mut r = agent.get(format!("{base}/api/tags")).call().unwrap();
        assert_eq!(r.status().as_u16(), 401);
        assert!(serde_json::from_str::<Value>(&r.body_mut().read_to_string().unwrap()).unwrap()["error"].is_string());
        let mut r = agent.get(format!("{base}/api/tags")).header("authorization", "Bearer sk-ccat-good").call().unwrap();
        let tags: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(tags["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect::<Vec<_>>(), ["vendor/m"]);
        let (status, text) = post("/api/show", "sk-ccat-good", json!({ "model": "vendor/m:latest" }));
        assert_eq!(status, 200, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["model_info"]["ccat.context_length"], OLLAMA_CONTEXT);
        assert_eq!(post("/api/show", "sk-ccat-good", json!({ "model": "gpt-4o" })).0, 404);
        let (status, text) = post("/api/chat", "sk-ccat-good", hi("vendor/m:latest", false));
        assert_eq!(status, 200, "{text}");
        let c: Value = serde_json::from_str(&text).unwrap();
        assert_eq!((&c["message"]["content"], &c["model"], &c["done"], &c["done_reason"]), (&json!("pong"), &json!("vendor/m:latest"), &json!(true), &json!("stop")));
        assert_eq!((&c["prompt_eval_count"], &c["eval_count"]), (&json!(3), &json!(1)));
        let (status, text) = post("/api/generate", "sk-ccat-good", json!({ "model": "vendor/m", "prompt": "ping", "system": "s", "stream": false }));
        assert_eq!((status, serde_json::from_str::<Value>(&text).unwrap()["response"].clone()), (200, json!("pong")), "{text}");
        assert_eq!(seen.lock().unwrap().last().unwrap().0["system"], "s");
        // Streams by default, one JSON line each; the tool call whole, then the closing line.
        let (status, text) = post("/api/chat", "sk-ccat-good", json!({ "model": "sonnet", "messages": [{ "role": "user", "content": "ping" }] }));
        assert_eq!(status, 200, "{text}");
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["message"]["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(lines[0]["message"]["tool_calls"][0]["function"]["arguments"], json!({ "path": "x" }));
        assert_eq!((&lines[1]["done"], &lines[1]["done_reason"], &lines[1]["eval_count"]), (&json!(true), &json!("stop"), &json!(4)));

        let page = agent.post(format!("{base}/v1/chat/completions")).header("authorization", "Bearer sk-ccat-good").header("origin", "https://evil.example").send(hi("vendor/m", false).to_string()).unwrap();
        assert_eq!(page.status().as_u16(), 403, "browser pages are kept out");
        let rebound = agent.post(format!("{base}/v1/chat/completions")).header("host", "evil.example").header("authorization", "Bearer sk-ccat-good").send(hi("vendor/m", false).to_string()).unwrap();
        assert_eq!(rebound.status().as_u16(), 403, "a rebound name too");

        shared.lock().unwrap().any_key = true;
        assert_eq!(post("/v1/chat/completions", "anything", hi("vendor/m", false)).0, 200, "any key");
        shared.lock().unwrap().on = false;
        assert_eq!(post("/v1/chat/completions", "sk-ccat-good", hi("vendor/m", false)).0, 503);
    }

    #[test]
    fn official_anthropic_models_headers_browser_opt_in_and_reasoning() {
        // OpenAI thinking / effort / metadata translation.
        let o = json!({
            "model": "m",
            "reasoning_effort": "minimal",
            "top_k": 40,
            "user": "usr-42",
            "thinking": { "type": "adaptive" },
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let a = to_messages(&o, "m@opus", false);
        assert_eq!(a["output_config"], json!({ "effort": "low" }));
        assert_eq!(a["thinking"], json!({ "type": "adaptive" }));
        assert_eq!(a["top_k"], 40);
        assert_eq!(a["metadata"], json!({ "user_id": "usr-42" }));
        let o2 = json!({
            "model": "m",
            "reasoning": { "effort": "xhigh" },
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let a2 = to_messages(&o2, "m@opus", false);
        assert_eq!(a2["output_config"], json!({ "effort": "xhigh" }));
        assert_eq!(a2["thinking"], json!({ "type": "adaptive" }));
        let o3 = json!({
            "model": "m",
            "reasoning_effort": "none",
            "messages": [{ "role": "user", "content": "hi" }]
        });
        assert_eq!(to_messages(&o3, "m@opus", false)["thinking"], json!({ "type": "disabled" }));

        let (url, _seen) = fake_endpoint();
        let up = Upstream::Endpoint { name: "OR".into(), url, key: "endpoint-key".into() };
        let mut routes: Vec<proxy::Route> = (0..4)
            .map(|t| proxy::Route { tier: TIERS[t].1, names: Vec::new(), upstream: Upstream::Official, model: String::new(), fallbacks: Vec::new() })
            .collect();
        routes[1] = proxy::Route { upstream: up.clone(), model: "opus-m".into(), ..routes[1].clone() };
        routes[2] = proxy::Route { upstream: up.clone(), model: "vendor/m".into(), ..routes[2].clone() };
        routes[3] = proxy::Route { upstream: up, model: "haiku-m".into(), ..routes[3].clone() };
        let px = proxy::start(Vec::new(), Vec::new(), Vec::new(), routes, PathBuf::new()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(std::sync::Mutex::new(Gateway { on: true, keys: vec!["sk-ccat-good".into()], ..Default::default() }));
        let (gpx, gate) = (px.clone(), shared.clone());
        std::thread::spawn(move || {
            let http: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            for s in listener.incoming().flatten() {
                let mut cfg = cfg_with(["", "opus-m", "vendor/m", "haiku-m"]);
                cfg.gateway = gate.lock().unwrap().clone();
                serve(s, &gpx, &http, &cfg);
            }
        });
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();

        // Pagination via `limit`, `after_id`, and `before_id`.
        let mut r = agent.get(format!("{base}/v1/models?limit=1")).header("x-api-key", "sk-ccat-good").call().unwrap();
        assert!(r.headers().get("request-id").and_then(|v| v.to_str().ok()).is_some_and(|id| id.starts_with("req_")));
        let p1: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(p1["has_more"], true);
        assert_eq!(p1["first_id"], "opus-m");
        assert_eq!(p1["last_id"], "opus-m");
        assert_eq!(p1["data"][0]["type"], "model");
        assert_eq!(p1["data"][0]["capabilities"]["thinking"]["supported"], true);
        assert_eq!(p1["data"][0]["capabilities"]["effort"]["supported"], true);

        let mut r = agent.get(format!("{base}/v1/models?after_id=opus-m&limit=1")).header("x-api-key", "sk-ccat-good").call().unwrap();
        let p2: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!((&p2["first_id"], &p2["has_more"]), (&json!("vendor/m"), &json!(true)));

        let mut r = agent.get(format!("{base}/v1/models?before_id=haiku-m&limit=1")).header("x-api-key", "sk-ccat-good").call().unwrap();
        let p3: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!((&p3["first_id"], &p3["has_more"]), (&json!("vendor/m"), &json!(true)));

        // Single model lookup (`GET /v1/models/{model_id}`): URL-encoded, tier alias, and unknown 404.
        let mut r = agent.get(format!("{base}/v1/models/vendor%2Fm")).header("x-api-key", "sk-ccat-good").call().unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let one: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!((&one["id"], &one["display_name"], &one["type"]), (&json!("vendor/m"), &json!("vendor/m"), &json!("model")));

        let mut r = agent.get(format!("{base}/v1/models/sonnet")).header("x-api-key", "sk-ccat-good").call().unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(serde_json::from_str::<Value>(&r.body_mut().read_to_string().unwrap()).unwrap()["id"], "vendor/m");

        let mut r = agent.get(format!("{base}/v1/models/no-such-model")).header("x-api-key", "sk-ccat-good").call().unwrap();
        assert_eq!(r.status().as_u16(), 404);
        assert!(r.headers().get("request-id").is_some());
        let err: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(err["error"]["type"], "not_found_error");
        assert!(err["request_id"].as_str().is_some_and(|s| s.starts_with("req_")));

        // Malformed `anthropic-version` is rejected; missing version on POST `/v1/messages` works cleanly and returns `request-id`.
        let mut bad_ver = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "bad")
            .send(r#"{"model":"sonnet","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(bad_ver.status().as_u16(), 400);
        assert_eq!(serde_json::from_str::<Value>(&bad_ver.body_mut().read_to_string().unwrap()).unwrap()["error"]["type"], "invalid_request_error");

        let ok_msg = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .send(r#"{"model":"sonnet","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(ok_msg.status().as_u16(), 200);
        assert!(ok_msg.headers().get("request-id").and_then(|v| v.to_str().ok()).is_some_and(|id| id.starts_with("req_")));

        // Browser SDK opt-in: blocked by default (`allow_browser_cors = false`), allowed with `allow_browser_cors = true`
        // + `anthropic-dangerous-direct-browser-access: true` + valid API key, and still forbidden when `any_key` is on.
        let browser_default_denied = agent
            .get(format!("{base}/v1/models"))
            .header("origin", "http://localhost:3000")
            .header("anthropic-dangerous-direct-browser-access", "true")
            .header("x-api-key", "sk-ccat-good")
            .call()
            .unwrap();
        assert_eq!(browser_default_denied.status().as_u16(), 403);

        shared.lock().unwrap().allow_browser_cors = true;
        let opt = ureq::http::Request::builder()
            .method("OPTIONS")
            .uri(format!("{base}/v1/messages"))
            .header("origin", "http://localhost:3000")
            .header("access-control-request-headers", "content-type, x-api-key, anthropic-dangerous-direct-browser-access")
            .body(())
            .unwrap();
        let preflight = agent.run(opt).unwrap();
        assert_eq!(preflight.status().as_u16(), 204);
        assert_eq!(preflight.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some("http://localhost:3000"));
        assert!(preflight
            .headers()
            .get("access-control-allow-methods")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|m| m.contains("DELETE")));

        let browser_ok = agent
            .get(format!("{base}/v1/models"))
            .header("origin", "http://localhost:3000")
            .header("anthropic-dangerous-direct-browser-access", "true")
            .header("x-api-key", "sk-ccat-good")
            .call()
            .unwrap();
        assert_eq!(browser_ok.status().as_u16(), 200);
        assert_eq!(browser_ok.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some("http://localhost:3000"));

        let browser_msg = agent
            .post(format!("{base}/v1/messages"))
            .header("origin", "http://localhost:3000")
            .header("anthropic-dangerous-direct-browser-access", "true")
            .header("x-api-key", "sk-ccat-good")
            .send(r#"{"model":"sonnet","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(browser_msg.status().as_u16(), 200);
        assert_eq!(browser_msg.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some("http://localhost:3000"));

        shared.lock().unwrap().any_key = true;
        let browser_denied = agent
            .get(format!("{base}/v1/models"))
            .header("origin", "http://localhost:3000")
            .header("anthropic-dangerous-direct-browser-access", "true")
            .header("x-api-key", "sk-ccat-good")
            .call()
            .unwrap();
        assert_eq!(browser_denied.status().as_u16(), 403);
    }

    #[test]
    fn claude_platform_simulation_api_mode_and_message_batches() {
        let ep_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ep_url = format!("http://{}", ep_listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in ep_listener.incoming().flatten() {
                let req = read_request(&s).unwrap();
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                if body["stream"] == true {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let partial = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_p\",\"usage\":{\"input_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n"
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(partial.as_bytes());
                    let _ = s.flush();
                } else {
                    let msg = json!({
                        "id": "msg_batch", "type": "message", "role": "assistant", "stop_reason": "end_turn",
                        "usage": { "input_tokens": 3, "output_tokens": 2 },
                        "content": [{ "type": "text", "text": "pong" }]
                    })
                    .to_string();
                    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{msg}", msg.len());
                }
            }
        });

        let up = Upstream::Endpoint { name: "OR".into(), url: ep_url, key: "endpoint-key".into() };
        let mut routes: Vec<proxy::Route> = (0..4)
            .map(|t| proxy::Route { tier: TIERS[t].1, names: Vec::new(), upstream: Upstream::Official, model: String::new(), fallbacks: Vec::new() })
            .collect();
        routes[2] = proxy::Route { upstream: up, model: "vendor/m".into(), ..routes[2].clone() };
        let px = proxy::start(Vec::new(), Vec::new(), Vec::new(), routes, PathBuf::new()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(std::sync::Mutex::new(Gateway {
            on: true,
            keys: vec!["sk-ccat-good".into()],
            claude_platform_sim: false,
            ..Default::default()
        }));
        let (gpx, gate) = (px.clone(), shared.clone());
        std::thread::spawn(move || {
            let http: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            for s in listener.incoming().flatten() {
                let mut cfg = cfg_with(["", "", "vendor/m", ""]);
                cfg.gateway = gate.lock().unwrap().clone();
                serve(s, &gpx, &http, &cfg);
            }
        });
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();

        // When simulation mode is off, /v1/messages/batches returns 404.
        let off_batch = agent
            .get(format!("{base}/v1/messages/batches"))
            .header("x-api-key", "sk-ccat-good")
            .call()
            .unwrap();
        assert_eq!(off_batch.status().as_u16(), 404);

        shared.lock().unwrap().claude_platform_sim = true;

        // Strict anthropic-version enforcement when claude_platform_sim is true.
        let mut missing_ver = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .send(r#"{"model":"sonnet","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(missing_ver.status().as_u16(), 400);
        let mv_body: Value = serde_json::from_str(&missing_ver.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(mv_body["error"]["type"], "invalid_request_error");
        assert_eq!(
            missing_ver.headers().get("anthropic-organization-id").and_then(|v| v.to_str().ok()),
            Some("org_ccat_local")
        );

        // Full platform headers on normal response.
        let ok = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send(r#"{"model":"sonnet","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        for h in [
            "request-id",
            "anthropic-organization-id",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-input-tokens-limit",
            "anthropic-ratelimit-output-tokens-limit",
        ] {
            assert!(ok.headers().get(h).is_some(), "missing header {h}");
        }

        // Premature upstream SSE EOF emits a normalized SSE `event: error` frame.
        let mut broken = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send(r#"{"model":"sonnet","max_tokens":5,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        assert_eq!(broken.status().as_u16(), 200);
        let stream_text = broken.body_mut().read_to_string().unwrap();
        assert!(stream_text.contains("event: error") && stream_text.contains("overloaded_error"), "{stream_text}");

        // Message Batches API lifecycle: create, poll until ended, list, JSONL results, cancel->409, delete->200->404.
        let create_payload = json!({
            "requests": [
                { "custom_id": "ok-1", "params": { "model": "sonnet", "max_tokens": 16, "messages": [{ "role": "user", "content": "hi" }] } },
                { "custom_id": "bad-2", "params": { "model": "vendor/m-disabled", "max_tokens": 16, "messages": [{ "role": "user", "content": "hi" }] } }
            ]
        });
        let mut created_res = agent
            .post(format!("{base}/v1/messages/batches"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send(create_payload.to_string())
            .unwrap();
        assert_eq!(created_res.status().as_u16(), 200);
        let created: Value = serde_json::from_str(&created_res.body_mut().read_to_string().unwrap()).unwrap();
        let batch_id = created["id"].as_str().unwrap().to_string();
        assert!(batch_id.starts_with("msgbatch_"));
        assert_eq!(created["type"], "message_batch");

        let mut ended = Value::Null;
        for _ in 0..40 {
            let mut poll = agent
                .get(format!("{base}/v1/messages/batches/{batch_id}"))
                .header("x-api-key", "sk-ccat-good")
                .header("anthropic-version", "2023-06-01")
                .call()
                .unwrap();
            let v: Value = serde_json::from_str(&poll.body_mut().read_to_string().unwrap()).unwrap();
            if v["processing_status"] == "ended" {
                ended = v;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(ended["processing_status"], "ended");
        assert_eq!((&ended["request_counts"]["succeeded"], &ended["request_counts"]["errored"]), (&json!(1), &json!(1)));
        assert_eq!(ended["results_url"], format!("/v1/messages/batches/{batch_id}/results"));

        let mut list_res = agent
            .get(format!("{base}/v1/messages/batches?limit=1"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .call()
            .unwrap();
        let listed: Value = serde_json::from_str(&list_res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(listed["first_id"], batch_id);

        let mut results_res = agent
            .get(format!("{base}/v1/messages/batches/{batch_id}/results"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .call()
            .unwrap();
        assert_eq!(results_res.status().as_u16(), 200);
        let jsonl = results_res.body_mut().read_to_string().unwrap();
        let lines: Vec<Value> = jsonl.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!((&lines[0]["custom_id"], &lines[0]["result"]["type"]), (&json!("ok-1"), &json!("succeeded")));
        assert_eq!(lines[0]["result"]["message"]["content"][0]["text"], "pong");
        assert_eq!((&lines[1]["custom_id"], &lines[1]["result"]["type"]), (&json!("bad-2"), &json!("errored")));

        let mut cancel_res = agent
            .post(format!("{base}/v1/messages/batches/{batch_id}/cancel"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send("")
            .unwrap();
        assert_eq!(cancel_res.status().as_u16(), 409);
        assert_eq!(serde_json::from_str::<Value>(&cancel_res.body_mut().read_to_string().unwrap()).unwrap()["error"]["type"], "conflict_error");

        let mut del_res = agent
            .delete(format!("{base}/v1/messages/batches/{batch_id}"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .call()
            .unwrap();
        assert_eq!(del_res.status().as_u16(), 200);
        let del: Value = serde_json::from_str(&del_res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!((&del["id"], &del["type"]), (&json!(batch_id), &json!("message_batch_deleted")));

        let gone = agent
            .get(format!("{base}/v1/messages/batches/{batch_id}"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .call()
            .unwrap();
        assert_eq!(gone.status().as_u16(), 404);
    }

    #[test]
    fn claude_names_expose_official_metadata_clean_model_and_effort_disable() {
        let mut cfg = cfg_with(["gemini-4-hydrogen-sonar", "gemini-4-neon", "gemini-3.8-flash", "haiku-m"]);
        cfg.claude_models = vec![
            "claude-fable-5-2".into(),
            "claude-opus-5-5".into(),
            "claude-sonnet-5-5".into(),
            "claude-haiku-5-5".into(),
        ];
        cfg.gateway.claude_names = [true, true, true, true];
        let n = names(&cfg);
        assert_eq!(n, ["claude-fable-5-2", "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]);
        assert_eq!(tier_of(&n, "claude-mythos-5-1"), Some(0), "mythos maps to Fable tier");
        assert_eq!(tier_of(&n, "mythos"), Some(0));

        let openai_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let openai_url = format!("http://{}", openai_listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in openai_listener.incoming().flatten() {
                let _ = read_request(&s);
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
            }
        });
        let routes_clean: Vec<proxy::Route> = [
            "gemini-4-hydrogen-sonar",
            "gemini-4-neon",
            "gemini-3.8-flash",
            "haiku-m",
        ]
        .into_iter()
        .enumerate()
        .map(|(t, m)| proxy::Route {
            tier: TIERS[t].1,
            names: Vec::new(),
            upstream: Upstream::OpenAi { name: "TestOAI".into(), url: openai_url.clone(), key: "k".into(), free: false, egress: None },
            model: m.into(),
            fallbacks: Vec::new(),
        })
        .collect();
        let px = proxy::start(Vec::new(), Vec::new(), Vec::new(), routes_clean, PathBuf::new()).unwrap();
        let gw_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", gw_listener.local_addr().unwrap());
        cfg.gateway.on = true;
        cfg.gateway.keys = vec!["sk-ccat-good".into()];
        cfg.no_effort_models = vec!["gemini-4-hydrogen-sonar".into()];
        let shared_cfg = Arc::new(std::sync::Mutex::new((cfg.claude_models, cfg.gateway, cfg.no_effort_models)));
        let (gpx, scfg) = (px, shared_cfg);
        std::thread::spawn(move || {
            let http: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            for s in gw_listener.incoming().flatten() {
                let (cm, gw, ne) = scfg.lock().unwrap().clone();
                let mut c = cfg_with(["gemini-4-hydrogen-sonar", "gemini-4-neon", "gemini-3.8-flash", "haiku-m"]);
                c.claude_models = cm;
                c.gateway = gw;
                c.no_effort_models = ne;
                serve(s, &gpx, &http, &c);
            }
        });
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();

        let mut list_res = agent.get(format!("{base}/v1/models")).header("x-api-key", "sk-ccat-good").call().unwrap();
        let list: Value = serde_json::from_str(&list_res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(list["data"][0]["id"], "claude-fable-5-2");
        assert_eq!(list["data"][0]["display_name"], "Claude Fable 5.2");
        assert_eq!(list["data"][0]["owned_by"], "anthropic");
        assert_eq!(list["data"][0]["capabilities"]["effort"]["supported"], false, "disabled effort reflected in model capabilities");
        assert_eq!(list["data"][1]["id"], "claude-opus-5-5");
        assert_eq!(list["data"][1]["display_name"], "Claude Opus 5.5");
        assert_eq!(list["data"][1]["max_input_tokens"], 1_000_000);
        assert_eq!(list["data"][1]["capabilities"]["effort"]["supported"], true);
        assert_eq!(list["data"][1]["capabilities"]["effort"]["xhigh"]["supported"], true);
        assert_eq!(list["data"][1]["capabilities"]["thinking"]["types"]["adaptive"]["supported"], true);

        let mut single_res = agent.get(format!("{base}/v1/models/claude-opus-5-5")).header("x-api-key", "sk-ccat-good").call().unwrap();
        let single: Value = serde_json::from_str(&single_res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(single["display_name"], "Claude Opus 5.5");
        assert_eq!(single["capabilities"]["effort"]["supported"], true);

        // Non-streaming JSON + streaming SSE return clean `claude-opus-5-5`, never `claude-opus-5-5@opus`.
        let mut msg_res = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send(r#"{"model":"claude-opus-5-5","max_tokens":16,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        let msg: Value = serde_json::from_str(&msg_res.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(msg["model"], "claude-opus-5-5");

        let mut sse_res = agent
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", "sk-ccat-good")
            .header("anthropic-version", "2023-06-01")
            .send(r#"{"model":"claude-opus-5-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
        let sse_text = sse_res.body_mut().read_to_string().unwrap();
        assert!(sse_text.contains(r#""model":"claude-opus-5-5""#), "{sse_text}");
        assert!(!sse_text.contains("@opus"), "internal @tier must never leak to clients: {sse_text}");
    }
}
