//! A Kiro route: Claude Code's request goes to `GenerateAssistantResponse` (see `convert`), Kiro's event stream (see
//! `wire`) comes back as Anthropic events through `Tx`, and Claude Code's WebSearch runs on Kiro's own web search.
//!
//! Kiro's events, as seen live (2026-11-07): `assistantResponseEvent {content}`, `reasoningContentEvent {text |
//! signature | redactedContent}`, `toolUseEvent {toolUseId, name, input (a JSON fragment), stop}`, `metadataEvent
//! {stopReason, tokenUsage?}`, `contextUsageEvent {contextUsagePercentage}`, `meteringEvent {usage (credits)}`, and
//! `invalidStateEvent` / exception frames for errors.

use super::{convert, wire, Creds, KiroModel};
use crate::common::{self, Failure};
use crate::proxy::http::{record, respond, respond_error, Meta, Req};
use crate::proxy::sse::{Stop, Tx};
use crate::proxy::{web_search, Ctx, Fail};
use serde_json::{json, Value};
use std::{collections::HashMap, io::Read, net::TcpStream, time::{Duration, Instant}};

/// Why a request did not open.
enum Refused {
    /// The token was refused (403): refresh it and try once more.
    Token,
    /// A tool schema was refused: try once more with strict schemas.
    Schema,
    /// The conversation id is stale or invalid: once more without it.
    State,
    /// Throttled or a server error: worth a short wait and another try.
    Transient(Failure),
    Final(Failure),
}

/// Upstream error bodies stay out of messages and logs (see IMPLEMENTATION_DECISION 2026-11-03); Kiro's `reason` and
/// exception names are fixed codes, so they are what a message names.
fn codes(text: &str, header_type: Option<&str>) -> (String, String) {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let short = |t: &str| t.rsplit('#').next().unwrap_or(t).split(':').next().unwrap_or(t).to_string();
    let kind = v["__type"].as_str().map(short).or_else(|| header_type.map(short)).unwrap_or_default();
    let reason = v["reason"].as_str().unwrap_or("").to_string();
    (kind, reason)
}

/// What a refusal means for Claude Code. Contexts too long become Anthropic's "prompt is too long" (Claude Code compacts
/// on it); used-up credits a 429 that waits for the reset; an unknown model a 404, so a fallback takes over.
fn classify(status: u16, text: &str, header_type: Option<&str>) -> Refused {
    let (kind, reason) = codes(text, header_type);
    let named = |s: &str| text.contains(s) || reason == s;
    let fail = |status: u16, message: String| Failure { status, message, retry_after: None, network: false, model_stop: false };
    if named("CONTENT_LENGTH_EXCEEDS_THRESHOLD") || text.contains("Input is too long") || named("INPUT_TOO_LONG") {
        return Refused::Final(fail(400, "prompt is too long: the conversation is longer than this Kiro model's context".into()));
    }
    if named("MONTHLY_REQUEST_COUNT") || named("INSUFFICIENT_CREDITS") || named("OVERAGE_REQUEST_LIMIT_EXCEEDED") || status == 402 {
        return Refused::Final(Failure { status: 429, message: format!("Kiro: your plan's credits are used up{}", if reason.is_empty() { String::new() } else { format!(" ({reason})") }), retry_after: super::credits_back(), network: false, model_stop: false });
    }
    if named("INVALID_MODEL_ID") {
        return Refused::Final(fail(404, "Kiro: this model is not offered to your account (INVALID_MODEL_ID)".into()));
    }
    if named("TOOL_SCHEMA_INVALID") || (status == 400 && (text.contains("inputSchema") || text.contains("toolSpec"))) {
        return Refused::Schema;
    }
    if named("INVALID_CONVERSATION_STATE") || named("STALE_CONVERSATION") {
        return Refused::State;
    }
    let what = [kind.as_str(), reason.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    let message = format!("Kiro answered {status}{}{what}", if what.is_empty() { "" } else { ": " });
    match status {
        403 if kind != "ValidationException" => Refused::Token,
        401 => Refused::Token,
        429 => Refused::Transient(fail(429, message)),
        _ if kind.contains("Throttling") || kind == "TooManyRequestsException" => Refused::Transient(fail(429, message)),
        _ if status >= 500 || kind.contains("InternalServer") || kind == "ServiceUnavailableException" => Refused::Transient(fail(if status >= 500 { status } else { 503 }, message)),
        _ => Refused::Final(fail(if status == 200 { 502 } else { status }, message)),
    }
}

/// Opens the event stream for `payload`.
fn open(c: &Creds, payload: &Value, attempt: u32) -> Result<Box<dyn Read + Send>, Refused> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(600)))
        .build()
        .into();
    let mut req = agent.post(format!("{}/", super::host("runtime", &c.region)));
    for (k, v) in super::headers(c, "AmazonCodeWhispererStreamingService.GenerateAssistantResponse") {
        req = req.header(k, v);
    }
    req = req.header("amz-sdk-invocation-id", common::uuid()).header("amz-sdk-request", format!("attempt={}; max=3", attempt + 1));
    let mut res = req.send(payload.to_string()).map_err(|e| Refused::Transient(common::transport_fail(format!("Kiro: {e}"), &e)))?;
    let status = res.status().as_u16();
    let content_type = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let error_type = res.headers().get("x-amzn-errortype").and_then(|v| v.to_str().ok()).map(String::from);
    if status == 200 && content_type.starts_with("application/vnd.amazon.eventstream") {
        return Ok(Box::new(res.into_body().into_reader()));
    }
    // Kiro sometimes answers 200 with a JSON exception instead of a stream.
    let mut text = String::new();
    let _ = res.body_mut().as_reader().take(16 << 10).read_to_string(&mut text);
    Err(classify(status, &text, error_type.as_deref()))
}

/// What the stream said beyond content.
#[derive(Default)]
struct Run {
    stop: Option<String>,
    context_pct: Option<f64>,
    /// metadataEvent `tokenUsage`: (uncached input, cache read, cache write, output).
    tokens: Option<(u64, u64, u64, u64)>,
    credits: Option<f64>,
    out_chars: usize,
    tool_open: Option<String>,
    /// An invalid-state event before anything was sent: its reason.
    invalid: Option<String>,
    /// GPT reasoning not yet sent: it goes out with the first visible content, so an answer that is reasoning alone
    /// (nothing for Claude Code to show) can still be asked again.
    held: Vec<String>,
}

impl Tx<'_> {
    /// A `redacted_thinking` block: a GPT model's encrypted reasoning, tagged `kr:` so it only ever returns to Kiro.
    fn redacted(&mut self, data: &str) -> Result<(), Stop> {
        self.close()?;
        self.begin()?;
        let block = json!({ "type": "redacted_thinking", "data": format!("kr:{data}") });
        let index = self.blocks.len();
        self.send("content_block_start", json!({ "type": "content_block_start", "index": index, "content_block": block }))?;
        self.send("content_block_stop", json!({ "type": "content_block_stop", "index": index }))?;
        self.blocks.push(block);
        Ok(())
    }

    /// Kiro's event stream → Anthropic events. Tool calls stream as Kiro sends them (name first, then JSON fragments).
    fn run_kiro(&mut self, frames: &mut wire::Frames<Box<dyn Read + Send>>, names: &HashMap<String, String>, run: &mut Run) -> Result<(), Stop> {
        loop {
            let frame = match frames.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => return Err(self.fail(common::network_fail(format!("Kiro: {e}")), Some(0))),
            };
            let p = &frame.payload;
            if frame.message_type == "exception" || frame.message_type == "error" {
                let f = match classify(500, &json!({ "__type": frame.kind, "reason": p["reason"] }).to_string(), None) {
                    Refused::Final(f) | Refused::Transient(f) => f,
                    _ => common::fail(502, format!("Kiro: {}", frame.kind)),
                };
                return Err(self.fail(f, None));
            }
            if self.open != Some("tool") {
                run.tool_open = None;
            }
            let visible = match frame.kind.as_str() {
                "assistantResponseEvent" => p["content"].as_str().is_some_and(|t| !t.is_empty()),
                "reasoningContentEvent" => p["text"].as_str().is_some_and(|t| !t.is_empty()),
                "toolUseEvent" => true,
                _ => false,
            };
            if visible {
                for data in std::mem::take(&mut run.held) {
                    self.redacted(&data)?;
                }
            }
            match frame.kind.as_str() {
                "assistantResponseEvent" => {
                    if let Some(t) = p["content"].as_str().filter(|t| !t.is_empty()) {
                        run.out_chars += t.chars().count();
                        self.text(t)?;
                    }
                }
                "reasoningContentEvent" => {
                    if let Some(t) = p["text"].as_str().filter(|t| !t.is_empty()) {
                        run.out_chars += t.chars().count();
                        self.delta("thinking", t)?;
                    }
                    if let Some(sig) = p["signature"].as_str().filter(|s| !s.is_empty()) {
                        if self.open == Some("thinking") {
                            self.sig = format!("kr:{sig}");
                        }
                    }
                    if let Some(data) = p["redactedContent"].as_str().filter(|s| !s.is_empty()) {
                        run.out_chars += data.len() / 4;
                        run.held.push(data.to_string());
                    }
                }
                "toolUseEvent" => {
                    let id = p["toolUseId"].as_str().unwrap_or("").to_string();
                    if run.tool_open.as_deref() != Some(id.as_str()) {
                        let name = p["name"].as_str().unwrap_or("");
                        let name = names.get(name).map_or(name, String::as_str);
                        let id = if id.is_empty() { format!("toolu_{}", common::random_hex(12)) } else { id.clone() };
                        self.call_start(&id, name)?;
                        run.tool_open = Some(p["toolUseId"].as_str().unwrap_or("").to_string());
                    }
                    match &p["input"] {
                        Value::String(s) => {
                            run.out_chars += s.chars().count();
                            self.call_args(s)?;
                        }
                        Value::Object(_) if self.args.is_empty() => self.call_args(&p["input"].to_string())?,
                        _ => {}
                    }
                    if p["stop"] == true {
                        self.close()?;
                        run.tool_open = None;
                    }
                }
                "metadataEvent" => {
                    if let Some(s) = p["stopReason"].as_str() {
                        run.stop = Some(s.to_string());
                    }
                    let u = &p["tokenUsage"];
                    let n = |k: &str| u[k].as_u64().unwrap_or(0);
                    if u.is_object() && (n("uncachedInputTokens") + n("cacheReadInputTokens") + n("outputTokens")) > 0 {
                        run.tokens = Some((n("uncachedInputTokens"), n("cacheReadInputTokens"), n("cacheWriteInputTokens"), n("outputTokens")));
                    }
                }
                "contextUsageEvent" => run.context_pct = p["contextUsagePercentage"].as_f64().filter(|x| x.is_finite() && *x >= 0.0),
                "meteringEvent" => run.credits = p["usage"].as_f64().filter(|x| x.is_finite() && *x >= 0.0),
                "invalidStateEvent" => {
                    let reason = p["reason"].as_str().unwrap_or("INVALID_STATE").to_string();
                    let f = match classify(400, &json!({ "reason": reason }).to_string(), None) {
                        Refused::Final(f) | Refused::Transient(f) => f,
                        _ => common::fail(400, format!("Kiro refused the conversation ({reason})")),
                    };
                    if !self.started {
                        run.invalid = Some(reason);
                    }
                    return Err(self.fail(f, None));
                }
                _ => {}
            }
        }
        self.close()?;
        if !self.started && self.blocks.is_empty() && (run.stop.is_none() || !run.held.is_empty()) {
            let why = if run.held.is_empty() { "Kiro's stream ended without an answer" } else { "Kiro answered with reasoning only" };
            return Err(self.fail(common::fail(502, why), Some(0)));
        }
        // Reasoning after the last visible content only matters for a tool round (it goes back with the results); at the
        // end of a turn it is dropped: as the last block it would hide the answer from `claude -p`, which reads the last one.
        let tools = self.blocks.iter().any(|b| b["type"] == "tool_use");
        for data in std::mem::take(&mut run.held) {
            if tools {
                self.redacted(&data)?;
            }
        }
        self.begin()?;
        let tools = self.blocks.iter().any(|b| b["type"] == "tool_use");
        self.stop_reason = match run.stop.as_deref() {
            _ if tools => "tool_use",
            Some("MAX_TOKENS") => "max_tokens",
            Some("STOP_SEQUENCE") => "stop_sequence",
            _ => "end_turn",
        };
        Ok(())
    }
}

/// Claude Code's WebSearch sub-request asks "Perform a web search for the query: …".
fn search_query(body: &Value) -> String {
    let last = body["messages"].as_array().and_then(|m| m.iter().rev().find(|m| m["role"] == "user"));
    let text = last.map(|m| match &m["content"] {
        Value::String(s) => s.clone(),
        c => c.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" "),
    }).unwrap_or_default();
    let t = text.trim();
    t.strip_prefix("Perform a web search for the query:").unwrap_or(t).trim().chars().take(200).collect()
}

/// Whether `url`'s host is `domain` or under it.
fn in_domain(url: &str, domain: &str) -> bool {
    let host = url.split("://").nth(1).unwrap_or(url).split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
    let d = domain.trim().trim_start_matches("*.").to_ascii_lowercase();
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

/// The search results as Anthropic web-search blocks, then the snippets as text (they are what Claude Code's main
/// model reads; Kiro returns them with each hit).
#[allow(clippy::too_many_arguments)]
fn search_answer(s: &mut TcpStream, ctx: &Ctx, body: &Value, asked: &str, model: &str, c: &Creds, stream: bool, may_fail: Fail) -> Result<(), Failure> {
    let query = search_query(body);
    let tool = web_search(body).cloned().unwrap_or_default();
    let list = |k: &str| tool[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>();
    let (allowed, blocked) = (list("allowed_domains"), list("blocked_domains"));
    let hits = match super::web_search(c, &query) {
        Ok(h) => h,
        Err(f) if may_fail.takes_failure(&f) => return Err(f),
        Err(f) => {
            respond_error(s, &f);
            return Ok(());
        }
    };
    let hits: Vec<_> = hits.into_iter().filter(|h| (allowed.is_empty() || allowed.iter().any(|d| in_domain(&h.url, d))) && !blocked.iter().any(|d| in_domain(&h.url, d))).collect();
    let mut tx = Tx::new(model, asked, stream.then_some(&mut *s), &ctx.sigs);
    tx.queries = vec![query.clone()];
    tx.links = hits.iter().map(|h| (h.url.clone(), h.title.clone())).collect();
    let mut text = if hits.is_empty() { format!("Kiro web search found nothing for \"{query}\".") } else { format!("Kiro web search results for \"{query}\":\n") };
    for (n, h) in hits.iter().enumerate() {
        text.push_str(&format!("\n{}. {} — {}\n", n + 1, h.title, h.url));
        if !h.snippet.trim().is_empty() {
            text.push_str(&format!("   {}\n", h.snippet.trim()));
        }
    }
    let sent = (|| -> Result<(), Stop> {
        tx.search_results()?;
        tx.text(&text)?;
        tx.close()?;
        tx.begin()?;
        tx.usage = (0, 0, (text.len() / 4) as u64);
        let usage = tx.usage_json();
        tx.send("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn", "stop_sequence": null }, "usage": usage }))?;
        tx.send("message_stop", json!({ "type": "message_stop" }))
    })();
    if sent.is_ok() && !stream {
        let msg = tx.message();
        drop(tx);
        respond(s, 200, &msg, "");
    }
    common::log(&format!("{model} via Kiro: web search \"{query}\": {} results", hits.len()));
    Ok(())
}

/// A Kiro route using `ctx.kiro_pool` (rotating across enabled Kiro accounts and automatically refreshing expired
/// tokens over HTTPS without `kiro-cli`), with fallback to `key` (or offline auto-import if the pool is empty).
#[allow(clippy::too_many_arguments)]
pub(crate) fn kiro_messages(s: &mut TcpStream, ctx: &Ctx, req: &Req, body: &Value, asked: &str, model: &str, key: &str, meta: Option<&KiroModel>, tier: &str, may_fail: Fail) -> Result<(), Failure> {
    let give_up = |s: &mut TcpStream, f: Failure| {
        common::log(&format!("{model} via Kiro: {} {}", f.status, f.message));
        if may_fail.takes_failure(&f) {
            return Err(f);
        }
        respond_error(s, &f);
        Ok(())
    };
    if model.is_empty() {
        respond_error(s, &common::fail(400, "no model in request"));
        return Ok(());
    }
    let stream = body["stream"].as_bool().unwrap_or(false);

    // If pool has no configured accounts yet (e.g., direct test or fresh API-key-only config), populate temporary
    // candidate from `key` or offline local auto-import (without mutating persistent settings).
    if !ctx.kiro_pool.has_accounts() {
        if !key.trim().is_empty() {
            if let Ok(acc) = super::import_token_or_key(key.trim()) {
                return kiro_with_single(s, ctx, req, body, asked, model, meta, tier, may_fail, acc.creds(), &acc.alias());
            }
        }
        let offline = super::auto_import_offline();
        if !offline.is_empty() {
            ctx.kiro_pool.set_accounts(&offline);
        }
    }

    let mut tried: Vec<String> = Vec::new();
    let mut last_fail: Option<Failure> = None;

    loop {
        let (cands, wait_hint) = ctx.kiro_pool.candidates(&tried);
        let Some((_, acc)) = cands.into_iter().next() else {
            let f = last_fail.unwrap_or_else(|| match wait_hint {
                Some(wait) => Failure { status: 429, message: "Kiro: every enabled account is in cooldown or at its credit limit".into(), retry_after: Some(wait), network: false, model_stop: false },
                None => common::fail(401, "No enabled Kiro accounts. Sign in or import an account in Settings → Kiro."),
            });
            return give_up(s, f);
        };
        let acc_id = acc.stable_id();
        let alias = acc.alias();
        tried.push(acc_id.clone());

        let mut creds = match ctx.kiro_pool.creds_for(&acc_id, None) {
            Ok(c) => c,
            Err(f) => {
                if f.status == 401 {
                    ctx.kiro_pool.mark_cooldown(&acc_id, 300);
                }
                last_fail = Some(f);
                continue;
            }
        };

        if web_search(body).is_some() {
            match search_answer(s, ctx, body, asked, model, &creds, stream, may_fail) {
                Ok(()) => return Ok(()),
                Err(f) if f.status == 429 || f.status == 401 || f.status == 403 => {
                    ctx.kiro_pool.mark_cooldown(&acc_id, f.retry_after.unwrap_or(60));
                    last_fail = Some(f);
                    continue;
                }
                Err(f) => return give_up(s, f),
            }
        }

        let started = Instant::now();
        let mut conversation = req.header("x-claude-code-session-id").filter(|v| !v.is_empty()).unwrap_or("").to_string();
        let (mut strict, mut refreshed, mut retries, mut state_reset) = (false, false, 0u32, false);
        loop {
            let built = convert::build(body, model, meta, &creds.profile_arn, &conversation, strict);
            let reader = match open(&creds, &built.payload, retries) {
                Ok(r) => r,
                Err(Refused::Token) if !refreshed && !creds.api_key => {
                    refreshed = true;
                    match ctx.kiro_pool.creds_for(&acc_id, Some(&creds.token)) {
                        Ok(c) => creds = c,
                        Err(f) => {
                            ctx.kiro_pool.mark_cooldown(&acc_id, 300);
                            last_fail = Some(f);
                            break;
                        }
                    }
                    continue;
                }
                Err(Refused::Token) => {
                    ctx.kiro_pool.mark_cooldown(&acc_id, 300);
                    last_fail = Some(common::fail(403, format!("Kiro refused account {alias}; check or re-sign in Settings → Kiro")));
                    break;
                }
                Err(Refused::Schema) if !strict => {
                    common::log(&format!("{model} via Kiro ({alias}): tool schema refused; retrying with strict schemas"));
                    strict = true;
                    continue;
                }
                Err(Refused::State) if !state_reset => {
                    (state_reset, conversation) = (true, String::new());
                    continue;
                }
                Err(Refused::Schema) => return give_up(s, common::fail(400, "Kiro refused a tool schema (TOOL_SCHEMA_INVALID)")),
                Err(Refused::State) => return give_up(s, common::fail(400, "Kiro refused the conversation state")),
                Err(Refused::Transient(f)) if f.status == 429 => {
                    ctx.kiro_pool.mark_cooldown(&acc_id, f.retry_after.unwrap_or(60));
                    last_fail = Some(f);
                    break;
                }
                Err(Refused::Transient(f)) if retries < 2 && !(f.network && may_fail.takes_failure(&f)) => {
                    retries += 1;
                    common::log(&format!("{model} via Kiro ({alias}): {} {}; trying again", f.status, f.message));
                    std::thread::sleep(Duration::from_secs(retries as u64 * 2));
                    continue;
                }
                Err(Refused::Final(f)) if f.status == 429 || f.status == 402 => {
                    ctx.kiro_pool.mark_cooldown(&acc_id, f.retry_after.unwrap_or(300));
                    last_fail = Some(f);
                    break;
                }
                Err(Refused::Transient(f) | Refused::Final(f)) => return give_up(s, f),
            };
            let mut frames = wire::Frames::new(reader);
            let mut run = Run::default();
            let mut tx = Tx::new(model, asked, stream.then_some(&mut *s), &ctx.sigs);
            match tx.run_kiro(&mut frames, &built.names, &mut run) {
                Ok(()) => {
                    let window = meta.map_or(200_000, KiroModel::window);
                    let (prompt, cached, output) = match run.tokens {
                        Some((fresh, read, _, out)) => (fresh + read, read, out),
                        None => {
                            let prompt = run.context_pct.map_or_else(|| ctx.estimate("kiro", body), |p| (p / 100.0 * window as f64).round() as u64);
                            (prompt, 0, (run.out_chars as u64).div_ceil(4))
                        }
                    };
                    tx.usage = (prompt, cached, output);
                    let (usage, stop) = (tx.usage_json(), tx.stop_reason);
                    let sent = tx.send("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": usage }))
                        .and_then(|_| tx.send("message_stop", json!({ "type": "message_stop" })));
                    let msg = tx.message();
                    drop(tx);
                    if let Some(c) = run.credits {
                        common::log(&format!("{model} via Kiro ({alias}): {c:.4} credits"));
                    }
                    record(tier, crate::providers::KIRO_NAME, model, &msg["usage"], Meta { started, stop: msg["stop_reason"].as_str(), acct: &alias });
                    if run.tokens.is_some() || run.context_pct.is_some() {
                        ctx.learn("kiro", body, prompt);
                    }
                    if sent.is_ok() && !stream {
                        respond(s, 200, &msg, "");
                    }
                    return Ok(());
                }
                Err(Stop::Retry(_, _)) if run.invalid.as_deref().is_some_and(|r| matches!(r, "INVALID_CONVERSATION_STATE" | "STALE_CONVERSATION")) && !state_reset => {
                    (state_reset, conversation) = (true, String::new());
                }
                Err(Stop::Retry(f, _)) if f.status == 429 => {
                    ctx.kiro_pool.mark_cooldown(&acc_id, f.retry_after.unwrap_or(60));
                    last_fail = Some(f);
                    break;
                }
                Err(Stop::Retry(f, _)) if f.status >= 500 && retries < 2 => {
                    retries += 1;
                    common::log(&format!("{model} via Kiro ({alias}): {}; trying again", f.message));
                    std::thread::sleep(Duration::from_secs(retries as u64 * 2));
                }
                Err(Stop::Retry(f, _)) => return give_up(s, f),
                Err(Stop::Gone) => return Ok(()),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn kiro_with_single(s: &mut TcpStream, ctx: &Ctx, req: &Req, body: &Value, asked: &str, model: &str, meta: Option<&KiroModel>, tier: &str, may_fail: Fail, creds: Creds, alias: &str) -> Result<(), Failure> {
    let give_up = |s: &mut TcpStream, f: Failure| {
        common::log(&format!("{model} via Kiro: {} {}", f.status, f.message));
        if may_fail.takes_failure(&f) {
            return Err(f);
        }
        respond_error(s, &f);
        Ok(())
    };
    let stream = body["stream"].as_bool().unwrap_or(false);
    if web_search(body).is_some() {
        return search_answer(s, ctx, body, asked, model, &creds, stream, may_fail);
    }
    let started = Instant::now();
    let mut conversation = req.header("x-claude-code-session-id").filter(|v| !v.is_empty()).unwrap_or("").to_string();
    let (mut strict, mut retries, mut state_reset) = (false, 0u32, false);
    loop {
        let built = convert::build(body, model, meta, &creds.profile_arn, &conversation, strict);
        let reader = match open(&creds, &built.payload, retries) {
            Ok(r) => r,
            Err(Refused::Token) => return give_up(s, common::fail(403, "Kiro refused the API key")),
            Err(Refused::Schema) if !strict => {
                strict = true;
                continue;
            }
            Err(Refused::State) if !state_reset => {
                (state_reset, conversation) = (true, String::new());
                continue;
            }
            Err(Refused::Schema) => return give_up(s, common::fail(400, "Kiro refused a tool schema (TOOL_SCHEMA_INVALID)")),
            Err(Refused::State) => return give_up(s, common::fail(400, "Kiro refused the conversation state")),
            Err(Refused::Transient(f)) if retries < 2 && !(f.network && may_fail.takes_failure(&f)) => {
                retries += 1;
                std::thread::sleep(Duration::from_secs(retries as u64 * 2));
                continue;
            }
            Err(Refused::Transient(f) | Refused::Final(f)) => return give_up(s, f),
        };
        let mut frames = wire::Frames::new(reader);
        let mut run = Run::default();
        let mut tx = Tx::new(model, asked, stream.then_some(&mut *s), &ctx.sigs);
        match tx.run_kiro(&mut frames, &built.names, &mut run) {
            Ok(()) => {
                let window = meta.map_or(200_000, KiroModel::window);
                let (prompt, cached, output) = match run.tokens {
                    Some((fresh, read, _, out)) => (fresh + read, read, out),
                    None => {
                        let prompt = run.context_pct.map_or_else(|| ctx.estimate("kiro", body), |p| (p / 100.0 * window as f64).round() as u64);
                        (prompt, 0, (run.out_chars as u64).div_ceil(4))
                    }
                };
                tx.usage = (prompt, cached, output);
                let (usage, stop) = (tx.usage_json(), tx.stop_reason);
                let sent = tx.send("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": usage }))
                    .and_then(|_| tx.send("message_stop", json!({ "type": "message_stop" })));
                let msg = tx.message();
                drop(tx);
                record(tier, crate::providers::KIRO_NAME, model, &msg["usage"], Meta { started, stop: msg["stop_reason"].as_str(), acct: alias });
                if sent.is_ok() && !stream {
                    respond(s, 200, &msg, "");
                }
                return Ok(());
            }
            Err(Stop::Retry(_, _)) if run.invalid.as_deref().is_some_and(|r| matches!(r, "INVALID_CONVERSATION_STATE" | "STALE_CONVERSATION")) && !state_reset => {
                (state_reset, conversation) = (true, String::new());
            }
            Err(Stop::Retry(f, _)) if f.status >= 500 && retries < 2 => {
                retries += 1;
                std::thread::sleep(Duration::from_secs(retries as u64 * 2));
            }
            Err(Stop::Retry(f, _)) => return give_up(s, f),
            Err(Stop::Gone) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::kiro::wire::encode;
    use std::collections::HashMap as Map;
    use std::sync::Mutex;

    fn stream(events: &[(&str, Value)]) -> Box<dyn Read + Send> {
        let bytes: Vec<u8> = events.iter().flat_map(|(k, p)| encode("event", k, p)).collect();
        Box::new(std::io::Cursor::new(bytes))
    }

    fn run(events: &[(&str, Value)], names: &Map<String, String>) -> (Result<(), Stop>, Value, Run) {
        let sigs = Mutex::new(HashMap::new());
        let mut tx = Tx::new("claude-sonnet-4.6", "claude-sonnet-4-6", None, &sigs);
        let mut r = Run::default();
        let out = tx.run_kiro(&mut wire::Frames::new(stream(events)), names, &mut r);
        (out, tx.message(), r)
    }

    #[test]
    fn text_thinking_and_a_streamed_tool_call() {
        // The shapes of a live answer (2026-11-07): thinking with its signature last, then a tool call in fragments.
        let (out, msg, r) = run(&[
            ("initial-response", json!({ "conversationId": "" })),
            ("reasoningContentEvent", json!({ "text": "The user" })),
            ("reasoningContentEvent", json!({ "text": " wants weather." })),
            ("reasoningContentEvent", json!({ "signature": "CAQS" })),
            ("assistantResponseEvent", json!({ "content": "Checking." })),
            ("toolUseEvent", json!({ "name": "get_weather", "toolUseId": "toolu_1" })),
            ("toolUseEvent", json!({ "input": "{\"city\"", "name": "get_weather", "toolUseId": "toolu_1" })),
            ("toolUseEvent", json!({ "input": ": \"Paris\"}", "name": "get_weather", "toolUseId": "toolu_1" })),
            ("toolUseEvent", json!({ "name": "get_weather", "stop": true, "toolUseId": "toolu_1" })),
            ("metadataEvent", json!({ "stopReason": "TOOL_USE" })),
            ("contextUsageEvent", json!({ "contextUsagePercentage": 0.23 })),
            ("meteringEvent", json!({ "unit": "credit", "usage": 0.0029 })),
        ], &Map::new());
        assert!(out.is_ok());
        let c = msg["content"].as_array().unwrap();
        assert_eq!((c[0]["type"].as_str(), c[0]["thinking"].as_str(), c[0]["signature"].as_str()), (Some("thinking"), Some("The user wants weather."), Some("kr:CAQS")));
        assert_eq!((c[1]["type"].as_str(), c[1]["text"].as_str()), (Some("text"), Some("Checking.")));
        assert_eq!((c[2]["type"].as_str(), c[2]["id"].as_str(), c[2]["input"].clone()), (Some("tool_use"), Some("toolu_1"), json!({ "city": "Paris" })));
        assert_eq!(msg["stop_reason"], "tool_use");
        assert_eq!((r.context_pct, r.credits), (Some(0.23), Some(0.0029)));
    }

    #[test]
    fn a_tool_without_its_stop_frame_and_shortened_names_are_restored() {
        let names: Map<String, String> = [("mcp__x_abc".to_string(), "mcp__a_very_long_name".to_string())].into();
        let (out, msg, _) = run(&[
            ("toolUseEvent", json!({ "name": "mcp__x_abc", "toolUseId": "t1", "input": "{}" })),
            ("toolUseEvent", json!({ "name": "Read", "toolUseId": "t2", "input": "{\"p\":1}" })),
        ], &names);
        assert!(out.is_ok());
        let c = msg["content"].as_array().unwrap();
        assert_eq!((c[0]["name"].as_str(), c[1]["name"].as_str(), c[1]["input"]["p"].as_u64()), (Some("mcp__a_very_long_name"), Some("Read"), Some(1)));
        assert_eq!(msg["stop_reason"], "tool_use");
    }

    #[test]
    fn gpt_reasoning_waits_for_visible_content_and_alone_is_retried() {
        let (out, msg, _) = run(&[
            ("reasoningContentEvent", json!({ "redactedContent": "QkxPQg==" })),
            ("toolUseEvent", json!({ "name": "Bash", "toolUseId": "c1", "input": "{}", "stop": true })),
            ("reasoningContentEvent", json!({ "redactedContent": "VEFJTA==" })),
            ("metadataEvent", json!({ "stopReason": "TOOL_USE" })),
        ], &Map::new());
        assert!(out.is_ok());
        let kinds: Vec<&str> = msg["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["redacted_thinking", "tool_use", "redacted_thinking"]);
        assert_eq!(msg["content"][0]["data"], "kr:QkxPQg==");
        let (out, _, _) = run(&[("reasoningContentEvent", json!({ "redactedContent": "QkxPQg==" })), ("metadataEvent", json!({ "stopReason": "END_TURN" }))], &Map::new());
        assert!(matches!(out, Err(Stop::Retry(f, _)) if f.status == 502 && f.message.contains("reasoning only")), "nothing to show: asked again");
        let (_, msg, _) = run(&[
            ("assistantResponseEvent", json!({ "content": "kiro-ccat-ok" })),
            ("reasoningContentEvent", json!({ "redactedContent": "VEFJTA==" })),
            ("metadataEvent", json!({ "stopReason": "END_TURN" })),
        ], &Map::new());
        assert_eq!(msg["content"].as_array().unwrap().last().unwrap()["text"], "kiro-ccat-ok", "the answer stays the last block");
    }

    #[test]
    fn errors_before_and_after_output() {
        let (out, _, r) = run(&[("invalidStateEvent", json!({ "reason": "CONTENT_LENGTH_EXCEEDS_THRESHOLD", "message": "x" }))], &Map::new());
        assert!(matches!(out, Err(Stop::Retry(f, _)) if f.status == 400 && f.message.starts_with("prompt is too long")), "Claude Code compacts on this");
        assert_eq!(r.invalid.as_deref(), Some("CONTENT_LENGTH_EXCEEDS_THRESHOLD"));
        let (out, _, _) = run(&[], &Map::new());
        assert!(matches!(out, Err(Stop::Retry(f, _)) if f.status == 502), "an empty stream is retried, not an empty answer");
        let mut bytes = encode("event", "assistantResponseEvent", &json!({ "content": "par" }));
        bytes.extend(encode("exception", "ThrottlingException", &json!({ "message": "slow" })));
        let sigs = Mutex::new(HashMap::new());
        let mut tx = Tx::new("m", "m", None, &sigs);
        let reader: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(bytes));
        // Not streaming (no socket): nothing reached a client, so the 429 is still retryable.
        assert!(matches!(tx.run_kiro(&mut wire::Frames::new(reader), &Map::new(), &mut Run::default()), Err(Stop::Retry(f, _)) if f.status == 429));
        let mut cut = encode("event", "assistantResponseEvent", &json!({ "content": "hello" }));
        cut.truncate(cut.len() - 2);
        let reader: Box<dyn Read + Send> = Box::new(std::io::Cursor::new(cut));
        let mut tx = Tx::new("m", "m", None, &sigs);
        assert!(matches!(tx.run_kiro(&mut wire::Frames::new(reader), &Map::new(), &mut Run::default()), Err(Stop::Retry(f, _)) if f.status == 502 && f.message.contains("mid-frame")));
    }

    #[test]
    fn refusals_are_classified_without_echoing_bodies() {
        let body = r#"{"__type":"com.amazon.kiro.runtimeservice#ValidationException","message":"Invalid model ID. Please select a different model to continue.","reason":"INVALID_MODEL_ID"}"#;
        assert!(matches!(classify(400, body, None), Refused::Final(f) if f.status == 404));
        assert!(matches!(classify(400, r#"{"reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#, None), Refused::Final(f) if f.message.starts_with("prompt is too long")));
        assert!(matches!(classify(402, r#"{"reason":"MONTHLY_REQUEST_COUNT"}"#, None), Refused::Final(f) if f.status == 429));
        assert!(matches!(classify(403, r#"{"message":"The bearer token included in the request is invalid."}"#, None), Refused::Token));
        assert!(matches!(classify(429, "{}", Some("ThrottlingException:http://x")), Refused::Transient(f) if f.message.contains("ThrottlingException")));
        assert!(matches!(classify(200, r#"{"__type":"InternalServerException","message":"secret prompt echo"}"#, None), Refused::Transient(f) if !f.message.contains("secret")));
        assert!(matches!(classify(400, r#"{"message":"toolConfig.tools.0.toolSpec.inputSchema.json.type must be object","reason":"TOOL_SCHEMA_INVALID"}"#, None), Refused::Schema));
        assert!(matches!(classify(400, r#"{"reason":"STALE_CONVERSATION"}"#, None), Refused::State));
    }

    #[test]
    fn web_search_queries_and_domains() {
        let body = json!({ "messages": [{ "role": "user", "content": "Perform a web search for the query: rust 1.100 release date" }] });
        assert_eq!(search_query(&body), "rust 1.100 release date");
        assert!(in_domain("https://blog.rust-lang.org/x", "rust-lang.org") && in_domain("https://rust-lang.org", "*.rust-lang.org"));
        assert!(!in_domain("https://notrust-lang.org/", "rust-lang.org"));
    }
}
