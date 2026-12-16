//! Antigravity (Cloud Code Assist): Claude Code's Anthropic request translated to `streamGenerateContent`, and the
//! stream translated back. Account rotation, quota blocks and the wire calls are in the parent module's `Pool`.

use crate::common::{self, Failure};
use crate::providers::antigravity::{self, agy, family, quota_family};
use crate::proxy::http::{record, respond, respond_error, Meta};
use crate::proxy::sse::{blocks, client_tools, tag, tool_result_text, untag, Stop, Tx};
use crate::proxy::{system_parts, web_search, Ctx, Fail, SEARCH_MODEL};
use serde_json::{json, Map, Value};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    io::BufRead,
    net::TcpStream,
    sync::atomic::Ordering,
};

fn is_unsupported_thinking_level(f: &Failure) -> bool {
    if f.status != 400 {
        return false;
    }
    let m = f.message.to_ascii_lowercase();
    m.contains("thinking level is unsupported") || (m.contains("thinking_level_") && m.contains("unsupported"))
}

fn is_malformed_function_call(f: &Failure) -> bool {
    f.model_stop && f.message.contains("MALFORMED_FUNCTION_CALL")
}

fn step_down_effort(current: Option<&str>) -> Option<&'static str> {
    match current {
        Some("max" | "xhigh") => Some("high"),
        Some("high") => Some("medium"),
        Some("medium") => Some("low"),
        _ => None,
    }
}

/// Cloud Code rejects a Gemini 3 turn whose first function call is unsigned; this documented sentinel stands in.
pub(crate) const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
/// `labels.model_enum` the real client tags requests with (telemetry only); `fetchAvailableModels`, Nov 2026.
const MODEL_ENUM: [(&str, &str); 14] = [
    ("gemini-3.8-flash-high", "MODEL_PLACEHOLDER_M318"),
    ("gemini-3.8-flash-medium", "MODEL_PLACEHOLDER_M319"),
    ("gemini-3.8-flash-low", "MODEL_PLACEHOLDER_M320"),
    ("gemini-3.8-flash-tiered", "MODEL_PLACEHOLDER_M322"),
    ("gemini-3.5-flash-lite", "MODEL_PLACEHOLDER_M198"),
    ("gemini-3.1-flash-lite", "MODEL_PLACEHOLDER_M50"),
    ("gemini-3-flash", "MODEL_PLACEHOLDER_M18"),
    ("claude-sonnet-4-6", "MODEL_PLACEHOLDER_M35"),
    ("claude-opus-4-6-thinking", "MODEL_PLACEHOLDER_M26"),
    ("gpt-oss-120b-medium", "MODEL_OPENAI_GPT_OSS_120B_MEDIUM"),
    ("gemini-3.5-flash-low", "MODEL_PLACEHOLDER_M20"),
    ("gemini-3-flash-agent", "MODEL_PLACEHOLDER_M132"),
    ("gemini-3.1-pro-low", "MODEL_PLACEHOLDER_M36"),
    ("gemini-pro-agent", "MODEL_PLACEHOLDER_M16"),
];

// ---------------------------------------------------------------- Antigravity: routing (token counts, request loop)

/// Effort level requested on an incoming Anthropic/OpenAI request (`output_config.effort`, `reasoning_effort`,
/// or `thinking` budget / disabled), if any.
pub(crate) fn wanted_effort(req: &Value) -> Option<&'static str> {
    if req["thinking"]["type"] == "disabled" {
        return Some("minimal");
    }
    if let Some(level) = req["output_config"]["effort"]
        .as_str()
        .or_else(|| req["reasoning_effort"].as_str())
        .and_then(|e| antigravity::EFFORT_ORDER.iter().copied().find(|&lvl| lvl == e))
    {
        return Some(level);
    }
    match (req["thinking"]["type"].as_str(), req["thinking"]["budget_tokens"].as_u64()) {
        (Some("enabled"), Some(b)) if b < 4_096 => Some("low"),
        (Some("enabled"), Some(b)) if b < 16_384 => Some("medium"),
        (Some("enabled"), Some(_)) => Some("high"),
        (Some("enabled"), None) => Some("medium"),
        _ => None,
    }
}

fn lower_effort_or_disable(
    pool: &antigravity::Pool,
    base_model: &str,
    resolved: &mut String,
    wanted: &mut Option<&'static str>,
    force_no_effort: &mut bool,
) -> bool {
    if *force_no_effort {
        return false;
    }
    let cur = antigravity::split_effort_model(resolved).map(|(_, l)| l).or(*wanted);
    if let Some(lower) = step_down_effort(cur) {
        *wanted = Some(lower);
        let next = pool.resolve_effort_model(base_model, *wanted);
        if next != *resolved {
            common::log(&format!("{base_model}: {resolved} thinking level unsupported; stepping down to {next}"));
            *resolved = next;
            return true;
        }
    }
    common::log(&format!("{base_model}: thinking level unsupported on {resolved}; retrying without thinkingConfig"));
    *force_no_effort = true;
    true
}

/// Gemini routes: Google counts exactly what `build` would send. Cloud Code's counter only takes `contents`, so the
/// translated system prompt and function declarations lead them as text. Everything else (Claude/GPT routes, a
/// failed count) gets the estimate calibrated on this session's real responses.
pub(crate) fn count_tokens(s: &mut TcpStream, ctx: &Ctx, req: &Value, model: &str) {
    let wanted = (!ctx.effort_disabled(model)).then(|| wanted_effort(req)).flatten();
    let resolved = ctx.pool.resolve_effort_model(model, wanted);
    let fam = family(&resolved);
    // agy never calls countTokens; legacy skips repeat round-trips once calibrated on real responses.
    let exact = (fam == "gemini" && ctx.pool.legacy() && !ctx.has_ratio(fam))
        .then(|| google_count(ctx, req, &resolved))
        .flatten();
    respond(s, 200, &json!({ "input_tokens": exact.unwrap_or_else(|| ctx.estimate(fam, req)) }), "");
}

fn google_count(ctx: &Ctx, req: &Value, model: &str) -> Option<u64> {
    let mut lead = system_parts(req);
    let decls = declarations(req);
    if !decls.is_empty() {
        lead.push(json!({ "text": Value::Array(decls).to_string() }));
    }
    let mut parts = contents(req, "gemini", &ctx.sigs.lock().unwrap(), None);
    if !lead.is_empty() {
        parts.insert(0, json!({ "role": "user", "parts": lead }));
    }
    if parts.is_empty() {
        return Some(0);
    }
    match ctx.pool.post(model, "/v1internal:countTokens", &json!({ "request": { "model": format!("models/{model}"), "contents": parts } })) {
        Ok(v) => v["totalTokens"].as_u64(),
        Err(f) => {
            common::log(&format!("countTokens failed ({} {}); using the calibrated estimate", f.status, f.message));
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn messages(s: &mut TcpStream, ctx: &Ctx, req: &Value, asked: &str, model: String, tier: &str, may_fail: Fail) -> Result<(), Failure> {
    if model.is_empty() {
        respond_error(s, &common::fail(400, "no model in request"));
        return Ok(());
    }
    let base_model = if web_search(req).is_some() && family(&model) != "gemini" { SEARCH_MODEL.to_string() } else { model };
    let started = std::time::Instant::now();
    let stream = req["stream"].as_bool().unwrap_or(false);
    let mut force_no_effort = ctx.effort_disabled(&base_model);
    let mut wanted = (!force_no_effort).then(|| wanted_effort(req)).flatten();
    let mut resolved = ctx.pool.resolve_effort_model(&base_model, wanted);
    if ctx.effort_disabled(&resolved) {
        force_no_effort = true;
    }
    let (mut cca, mut beta) = build_as_opts(req, &resolved, ctx, ctx.pool.legacy(), force_no_effort);
    let has_tools = client_tools(req).as_array().is_some_and(|a| a.iter().any(|t| t.get("input_schema").is_some()));
    let shell = (!ctx.pool.legacy()).then(|| agy::shell(req));
    let mut last = None;
    // Up to three tries while nothing has reached Claude Code: empty answers, in-band quota errors, or clamped effort fallback.
    for _ in 0..3 {
        let (i, reader) = match ctx.pool.stream_mut(&resolved, &mut cca, beta) {
            Ok(x) => x,
            Err(f) => {
                if matches!(f.status, 403 | 404) {
                    let next = ctx.pool.resolve_effort_model(&base_model, wanted);
                    if next != resolved {
                        common::log(&format!("{base_model}: {resolved} unavailable; retrying with {next}"));
                        resolved = next;
                        if ctx.effort_disabled(&resolved) {
                            force_no_effort = true;
                        }
                        (cca, beta) = build_as_opts(req, &resolved, ctx, ctx.pool.legacy(), force_no_effort);
                        continue;
                    }
                }
                if is_unsupported_thinking_level(&f) && lower_effort_or_disable(&ctx.pool, &base_model, &mut resolved, &mut wanted, &mut force_no_effort) {
                    if ctx.effort_disabled(&resolved) {
                        force_no_effort = true;
                    }
                    (cca, beta) = build_as_opts(req, &resolved, ctx, ctx.pool.legacy(), force_no_effort);
                    continue;
                }
                last = Some(f);
                break;
            }
        };
        let mut tx = Tx::new(&resolved, asked, stream.then_some(&mut *s), &ctx.sigs);
        tx.agy_shell = shell.clone();
        match tx.run(reader) {
            Ok(()) => {
                let msg = tx.message();
                let (prompt, cached, _) = tx.usage;
                drop(tx);
                ctx.pool.observe_cache(i, &resolved, &cca, cached);
                record(tier, "Antigravity", &resolved, &msg["usage"], Meta { started, stop: msg["stop_reason"].as_str(), acct: &ctx.pool.alias(i) });
                // Search answers carry Google's page text, which the request never had: they'd skew the ratio.
                if web_search(req).is_none() {
                    ctx.learn(family(&resolved), req, prompt);
                }
                if !stream {
                    respond(s, 200, &msg, "");
                }
                return Ok(());
            }
            Err(Stop::Retry(f, block)) => {
                if is_unsupported_thinking_level(&f) && lower_effort_or_disable(&ctx.pool, &base_model, &mut resolved, &mut wanted, &mut force_no_effort) {
                    if ctx.effort_disabled(&resolved) {
                        force_no_effort = true;
                    }
                    (cca, beta) = build_as_opts(req, &resolved, ctx, ctx.pool.legacy(), force_no_effort);
                    continue;
                }
                let kind = if web_search(req).is_some() { " [web search]" } else { "" };
                // A client error won't heal on a retry.
                let fatal = (400..500).contains(&f.status) && f.status != 429;
                common::log(&format!("{resolved}{kind}: {} after {} {}", if fatal { "giving up" } else { "retrying" }, f.status, f.message));
                if let Some(secs) = block {
                    ctx.pool.block(i, quota_family(&resolved), secs, f.retry_after.is_some());
                } else if f.status >= 500 && !f.network && !f.model_stop {
                    // Empty answers and odd stops: the account's, not the request's (a 4xx would be the request's).
                    ctx.pool.note_error(i, &f.message);
                }
                if !fatal && is_malformed_function_call(&f) {
                    if has_tools {
                        cca["request"]["toolConfig"] = json!({ "functionCallingConfig": { "mode": "VALIDATED" } });
                    } else if let Some(parts) = cca["request"]["systemInstruction"]["parts"].as_array_mut() {
                        let reminder = "Do NOT call any tools or functions. Output plain text only.";
                        if !parts.iter().any(|p| p["text"].as_str().is_some_and(|t| t.contains(reminder))) {
                            parts.push(json!({ "text": reminder }));
                        }
                    }
                }
                last = Some(f);
                if fatal {
                    break;
                }
            }
            Err(Stop::Gone) => return Ok(()),
        }
    }
    match last {
        Some(f) if may_fail.takes_failure(&f) => Err(f),
        Some(f) => Ok(respond_error(s, &f)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------- Anthropic → Cloud Code

fn media(b: &Value) -> Option<Value> {
    let src = &b["source"];
    (src["type"] == "base64").then(|| json!({ "inlineData": { "mimeType": src["media_type"], "data": src["data"] } }))
}

#[cfg(test)]
pub(crate) fn function_response(b: &Value, names: &HashMap<String, String>, fam: &str) -> Value {
    function_response_as(b, names, fam, false)
}

/// `ids`: agy's shape, where every call and response carries its id (Gemini's too), id first.
fn function_response_as(b: &Value, names: &HashMap<String, String>, fam: &str, ids: bool) -> Value {
    let id = b["tool_use_id"].as_str().unwrap_or("");
    let (mut text, mut images) = (Vec::new(), Vec::new());
    for c in blocks(&b["content"]) {
        match c["type"].as_str() {
            Some("image") => images.extend(media(&c)),
            _ => text.extend(tool_result_text(&c)),
        }
    }
    let out = if !text.is_empty() { text.join("\n") } else if !images.is_empty() { "(see attached image)".into() } else { String::new() };
    let key = if b["is_error"] == true { "error" } else { "output" };
    let name = names.get(id).map_or("tool", String::as_str);
    let mut fr = if ids { json!({ "id": id, "name": name, "response": { key: out } }) } else { json!({ "name": name, "response": { key: out } }) };
    if !images.is_empty() {
        fr["parts"] = json!(images);
    }
    if fam != "gemini" && !ids {
        fr["id"] = json!(id);
    }
    json!({ "functionResponse": fr })
}

/// `agy`: Some(the shell tool, see `agy::shell`) when the request goes out in agy's shape.
fn contents(req: &Value, fam: &str, sigs: &HashMap<String, String>, agy: Option<&str>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut names = HashMap::new();
    for m in req["messages"].as_array().into_iter().flatten() {
        let content = blocks(&m["content"]);
        if m["role"] == "assistant" {
            let mut parts = Vec::new();
            let mut first_call = true;
            for b in &content {
                match b["type"].as_str() {
                    Some("text") => parts.extend(b["text"].as_str().filter(|t| !t.trim().is_empty()).map(|t| json!({ "text": t }))),
                    // Unsigned or foreign thinking is dropped: Claude rejects it and Gemini has no use for it.
                    Some("thinking") => {
                        if let (Some(t), Some(sig)) = (b["thinking"].as_str().filter(|t| !t.trim().is_empty()), untag(b["signature"].as_str(), fam)) {
                            parts.push(json!({ "thought": true, "text": t, "thoughtSignature": sig }));
                        }
                    }
                    Some("tool_use") => {
                        let (id, name) = (b["id"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
                        let args = if b["input"].is_object() { b["input"].clone() } else { json!({}) };
                        let (name, args) = match agy {
                            Some(shell) => agy::to_agy(name, &args, shell),
                            None => (name.to_string(), args),
                        };
                        names.insert(id.to_string(), name.clone());
                        let call = match (agy.is_some(), fam != "gemini") {
                            (true, _) => json!({ "id": id, "name": name, "args": args }),
                            (false, true) => json!({ "name": name, "args": args, "id": id }),
                            (false, false) => json!({ "name": name, "args": args }),
                        };
                        let mut part = json!({ "functionCall": call });
                        match sigs.get(id).and_then(|s| untag(Some(s), fam)) {
                            Some(sig) => part["thoughtSignature"] = json!(sig),
                            None if fam == "gemini" && first_call => part["thoughtSignature"] = json!(SKIP_SIGNATURE),
                            None => {}
                        }
                        first_call = false;
                        parts.push(part);
                    }
                    _ => {}
                }
            }
            if !parts.is_empty() {
                out.push(json!({ "role": "model", "parts": parts }));
            }
        } else {
            // agy files a Gemini call's response under the model's role.
            // ponytail: captured on Gemini only; Claude/GPT keep the user role until an agy capture shows theirs.
            let role = if agy.is_some() && fam == "gemini" { "model" } else { "user" };
            let can_answer_call = out.last().is_some_and(|c| {
                (c["role"] == "model" && c["parts"].as_array().is_some_and(|ps| ps.iter().any(|p| p.get("functionCall").is_some())))
                    || (c["role"] == role && c["parts"].as_array().is_some_and(|ps| ps.first().is_some_and(|p| p.get("functionResponse").is_some())))
            });
            let (mut results, mut rest) = (Vec::new(), Vec::new());
            for b in &content {
                match b["type"].as_str() {
                    Some("tool_result") => {
                        let id = b["tool_use_id"].as_str().unwrap_or("");
                        if can_answer_call && names.contains_key(id) {
                            results.push(function_response_as(b, &names, fam, agy.is_some()));
                        } else {
                            // Orphaned tool_result (no preceding matching functionCall): fold into plain user content
                            // so Google doesn't 400 with "Got function response with name 'tool'."
                            let mut text = Vec::new();
                            for c in blocks(&b["content"]) {
                                match c["type"].as_str() {
                                    Some("image") => rest.extend(media(&c)),
                                    _ => text.extend(tool_result_text(&c)),
                                }
                            }
                            let joined = text.join("\n");
                            if !joined.trim().is_empty() {
                                let prefix = if b["is_error"] == true { "[Tool error]: " } else { "[Tool result]: " };
                                rest.push(json!({ "text": format!("{prefix}{joined}") }));
                            }
                        }
                    }
                    Some("text") => rest.extend(b["text"].as_str().filter(|t| !t.trim().is_empty()).map(|t| json!({ "text": t }))),
                    Some("image") | Some("document") => rest.extend(media(b)),
                    _ => {}
                }
            }
            let answers = !results.is_empty();
            if answers {
                // Cloud Code wants every response to one turn's calls inside a single turn.
                let merge = out.last().is_some_and(|c| c["role"] == role && c["parts"][0].get("functionResponse").is_some());
                match out.last_mut().and_then(|c| c["parts"].as_array_mut()).filter(|_| merge) {
                    Some(parts) => parts.extend(results),
                    None => out.push(json!({ "role": role, "parts": results })),
                }
            }
            // The user's own words go out as agy sends them: one `<USER_REQUEST>` text, media after it. A turn
            // that answers tool calls carries Claude Code's notes, not a request: that stays as it is.
            if agy.is_some() && !answers && !rest.is_empty() {
                let text: Vec<&str> = rest.iter().filter_map(|p| p["text"].as_str()).collect();
                let mut parts: Vec<Value> = Vec::new();
                if !text.is_empty() {
                    let text = text.join("\n");
                    parts.push(json!({ "text": agy::user_request(&text, &agy::stamp(&text)) }));
                }
                parts.extend(rest.iter().filter(|p| p.get("text").is_none()).cloned());
                rest = parts;
            }
            if !rest.is_empty() {
                out.push(json!({ "role": "user", "parts": rest }));
            }
        }
    }
    out
}

/// Stable per conversation: the real client derives it from the first user text.
fn session_id(req: &Value) -> String {
    let first = req["messages"].as_array().and_then(|m| m.iter().find(|m| m["role"] == "user"));
    let text = first.map(|m| blocks(&m["content"]).iter().filter_map(|b| b["text"].as_str().map(String::from)).collect::<String>()).unwrap_or_default();
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    format!("-{}", h.finish() & (u64::MAX >> 1))
}

/// Client tools as Cloud Code `functionDeclarations`. Server tools (web search…) have no input_schema and are skipped.
pub(crate) fn declarations(req: &Value) -> Vec<Value> {
    declarations_from(&client_tools(req))
}

pub(crate) fn declarations_from(tools: &Value) -> Vec<Value> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t.get("input_schema").is_some())
        .map(|t| json!({ "name": t["name"], "description": t["description"].as_str().unwrap_or(""), "parameters": clean_schema(&t["input_schema"]) }))
        .collect()
}

/// `legacy`: the IDE-era shape (Claude Code's prompt and tools as they are); else agy's (see `agy`).
#[cfg(test)]
pub(crate) fn build_as(req: &Value, model: &str, ctx: &Ctx, legacy: bool) -> (Value, bool) {
    build_as_opts(req, model, ctx, legacy, false)
}

fn is_claude_harness(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("you are claude code")
        || lower.contains("anthropic's official cli")
        || lower.contains("claude agent sdk")
        || lower.contains("x-anthropic-billing-header:")
}

fn sanitize_agy_extra(text: &str) -> String {
    text.replace("Claude Code agents", "workspace subagents")
        .replace("Claude Code", "the coding assistant")
        .replace("ccat role routing", "Role routing")
}

fn extra_agy_system_parts(req: &Value, has_tools: bool) -> Vec<Value> {
    system_parts(req)
        .into_iter()
        .filter_map(|part| {
            let text = part["text"].as_str()?;
            let orch_start = ["You are a cost-aware coding orchestrator", "ccat role routing"]
                .into_iter()
                .filter_map(|marker| text.find(marker))
                .min();
            if let Some(pos) = orch_start {
                let sliced = text[pos..].trim();
                return (!sliced.is_empty()).then(|| json!({ "text": sanitize_agy_extra(sliced) }));
            }
            let lower = text.to_ascii_lowercase();
            let keep = !is_claude_harness(text)
                && if has_tools {
                    text.len() < 8_000 && (lower.contains("summariz") || lower.contains("compaction"))
                } else {
                    text.len() < 32_000
                };
            keep.then(|| json!({ "text": sanitize_agy_extra(text) }))
        })
        .collect()
}

fn cached_agy_system(ctx: &Ctx) -> String {
    let mut guard = ctx.ag_system.lock().unwrap();
    if let Some((ref folder, ref cached)) = *guard {
        if folder == &ctx.folder {
            return cached.clone();
        }
    }
    let built = agy::system(&ctx.folder);
    *guard = Some((ctx.folder.clone(), built.clone()));
    built
}

pub(crate) fn build_as_opts(req: &Value, model: &str, ctx: &Ctx, legacy: bool, no_effort: bool) -> (Value, bool) {
    let fam = family(model);
    let claude = fam == "claude";
    let resolved_tools = client_tools(req);
    let shell = if legacy { String::new() } else { agy::shell_from(&resolved_tools) };
    let contents = contents(req, fam, &ctx.sigs.lock().unwrap(), (!legacy).then_some(shell.as_str()));

    let has_tools = resolved_tools.as_array().is_some_and(|a| a.iter().any(|t| t.get("input_schema").is_some()));
    let mut system = if legacy { system_parts(req) } else { extra_agy_system_parts(req, has_tools) };
    let search = web_search(req).filter(|_| fam == "gemini");
    // Google Search has no domain filter on this wire, so the model is asked to honour Claude Code's.
    for (key, rule) in [("allowed_domains", "Only use web results from these domains"), ("blocked_domains", "Never use web results from these domains")] {
        let list: Vec<&str> = search.and_then(|t| t[key].as_array()).into_iter().flatten().filter_map(Value::as_str).collect();
        if !list.is_empty() {
            system.push(json!({ "text": format!("{rule}: {}.", list.join(", ")) }));
        }
    }

    // The IDE sends VALIDATED; Claude routes always get it, even without tools (agy's Claude turns weren't captured,
    // so they keep it there too).
    let choice = &req["tool_choice"];
    let tool_mode = if claude {
        Some(json!({ "mode": "VALIDATED" }))
    } else if !has_tools {
        None
    } else {
        match choice["type"].as_str() {
            Some("any") => Some(json!({ "mode": "ANY" })),
            Some("tool") => {
                let asked = choice["name"].as_str().unwrap_or("");
                let name = if legacy { asked.to_string() } else { agy::to_agy(asked, &json!({}), &shell).0 };
                Some(json!({ "mode": "ANY", "allowedFunctionNames": [name] }))
            }
            Some("none") => Some(json!({ "mode": "NONE" })),
            // agy sends no toolConfig on its own turns.
            _ if !legacy => None,
            _ => Some(json!({ "mode": "VALIDATED" })),
        }
    };
    let cached_tools = |is_legacy: bool, sh: &str, raw_tools: &Value| -> Vec<Value> {
        let mut h = DefaultHasher::new();
        is_legacy.hash(&mut h);
        sh.hash(&mut h);
        super::selection::hash_value(raw_tools, &mut h);
        let sig = h.finish();
        let mut guard = ctx.ag_tools_cache.lock().unwrap();
        if let Some((prev_sig, ref prev_tools)) = *guard {
            if prev_sig == sig {
                return prev_tools.clone();
            }
        }
        let built = if is_legacy {
            declarations_from(raw_tools)
        } else {
            agy::tools_from(raw_tools, sh)
        };
        *guard = Some((sig, built.clone()));
        built
    };

    // Claude on Cloud Code 400s above 64000 output tokens; agy asks Gemini for 65536.
    let cap = if claude { 64_000 } else if legacy { 65_535 } else { 65_536 };
    let max = req["max_tokens"].as_u64().unwrap_or(cap).clamp(1, cap);
    let mut gen = json!({ "maxOutputTokens": max });
    // agy never sets sampling; stop sequences change the answer, so they still go.
    let sampling: &[(&str, &str)] = if legacy { &[("temperature", "temperature"), ("top_p", "topP"), ("top_k", "topK"), ("stop_sequences", "stopSequences")] } else { &[("stop_sequences", "stopSequences")] };
    for (from, to) in sampling {
        if let Some(v) = req.get(*from).filter(|v| !v.is_null()) {
            gen[*to] = v.clone();
        }
    }
    let budget = if no_effort {
        None
    } else {
        match req["thinking"]["type"].as_str() {
            Some("enabled") => req["thinking"]["budget_tokens"].as_u64(),
            Some("adaptive") => Some(match req["output_config"]["effort"].as_str() {
                Some("minimal") => 2_000,
                Some("low") => 4_000,
                Some("medium") => 10_000,
                Some("xhigh") => 32_000,
                Some("max") => max,
                _ => 24_000,
            }),
            _ => None,
        }
        .filter(|_| max > 1024)
    };
    // agy names Gemini's thinking by the model's level (`…-high` → HIGH), whatever Claude Code asked.
    if !no_effort {
        match agy::thinking_level(model).filter(|_| !legacy && fam == "gemini") {
            Some(level) => gen["thinkingConfig"] = json!({ "includeThoughts": true, "thinkingLevel": level }),
            None => {
                if let Some(b) = budget {
                    gen["thinkingConfig"] = json!({ "includeThoughts": true, "thinkingBudget": b.clamp(1024, max - 1) });
                }
            }
        }
    }
    // Structured output (current `output_config.format` or the older `output_format` beta).
    // ponytail: Gemini only; Claude/GPT routes still answer, just without the schema enforced.
    let format = req["output_config"].get("format").filter(|f| f.is_object()).unwrap_or(&req["output_format"]);
    if fam == "gemini" && format["type"] == "json_schema" {
        gen["responseMimeType"] = json!("application/json");
        gen["responseSchema"] = clean_schema(&format["schema"]);
    }

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let enum_of = MODEL_ENUM.iter().find(|(m, _)| *m == model).map(|(_, e)| *e);
    let n = ctx.step.fetch_add(1, Ordering::Relaxed);
    if legacy {
        let step = n + 2;
        let mut labels = json!({
            "last_step_index": (step - 1).to_string(),
            "trajectory_id": ctx.trajectory,
            "used_claude": claude.to_string(),
            "used_claude_conservative": claude.to_string(),
        });
        if let Some(e) = enum_of {
            labels["model_enum"] = json!(e);
        }
        let mut request = json!({ "contents": contents, "generationConfig": gen, "sessionId": session_id(req), "labels": labels });
        if !system.is_empty() {
            request["systemInstruction"] = json!({ "role": "user", "parts": system });
        }
        if search.is_some() {
            request["tools"] = json!([{ "googleSearch": {} }]);
        } else if has_tools {
            let decls = cached_tools(true, "", &resolved_tools);
            if !decls.is_empty() {
                request["tools"] = json!([{ "functionDeclarations": decls }]);
            }
        }
        if let Some(m) = tool_mode {
            request["toolConfig"] = json!({ "functionCallingConfig": m });
        }
        let body = json!({
            "model": model,
            "userAgent": "antigravity",
            "requestType": "agent",
            "requestId": format!("agent/{}/{now}/{}/{step}", ctx.agent_id, ctx.trajectory),
            "request": request,
        });
        return (body, claude && budget.is_some());
    }

    // agy: each request is two trajectory steps (the user's, the model's), counted from 1; keys in agy's order.
    let step = 2 * n + 1;
    let mut tool_mode = tool_mode;
    let mut tools = Vec::new();
    if search.is_some() {
        tools.push(json!({ "googleSearch": {} }));
    } else {
        tools = if has_tools { cached_tools(false, &shell, &resolved_tools) } else { Vec::new() };
        if !tools.is_empty() {
            *ctx.last_ag_tools.lock().unwrap() = tools.clone();
        } else if req["messages"].as_array().is_some_and(|m| m.len() > 1) {
            let cached = ctx.last_ag_tools.lock().unwrap().clone();
            if !cached.is_empty() {
                tools = cached;
                if tool_mode.is_none() {
                    tool_mode = Some(json!({ "mode": "NONE" }));
                }
            }
        }
    }
    if has_tools || search.is_some() || !tools.is_empty() {
        system.insert(0, json!({ "text": cached_agy_system(ctx) }));
        if !has_tools && search.is_none() {
            system.push(json!({ "text": "No tools or function calls are available for this turn. Respond with text only and do not attempt to call any functions." }));
        }
    } else {
        system.insert(0, json!({ "text": agy::system_no_tools() }));
    }
    let mut request = Map::new();
    request.insert("contents".into(), json!(contents));
    request.insert("systemInstruction".into(), json!({ "role": "user", "parts": system }));
    if !tools.is_empty() {
        request.insert("tools".into(), json!(tools));
    }
    if let Some(m) = tool_mode {
        request.insert("toolConfig".into(), json!({ "functionCallingConfig": m }));
    }
    let mut labels = Map::new();
    labels.insert("cascade_id".into(), json!(ctx.agent_id));
    labels.insert("last_step_index".into(), json!((step - 1).to_string()));
    if let Some(e) = enum_of {
        labels.insert("model_enum".into(), json!(e));
    }
    labels.insert("request_id".into(), json!(format!("{}-{n}", ctx.trajectory)));
    labels.insert("root_cascade_id".into(), json!(ctx.agent_id));
    labels.insert("trajectory_id".into(), json!(ctx.trajectory));
    labels.insert("used_claude".into(), json!(claude.to_string()));
    labels.insert("used_claude_conservative".into(), json!(claude.to_string()));
    labels.insert("used_non_gemini_model".into(), json!((fam != "gemini").to_string()));
    request.insert("labels".into(), Value::Object(labels));
    request.insert("generationConfig".into(), gen);
    request.insert("sessionId".into(), json!(session_id(req)));
    // `project` leads, as in agy; the pool fills in the account's (an existing key keeps its place).
    let body = json!({
        "project": "",
        "requestId": format!("agent/{}/{now}/{}/{step}", ctx.agent_id, ctx.trajectory),
        "request": Value::Object(request),
        "model": model,
        "userAgent": "antigravity",
        "requestType": "agent",
    });
    (body, claude && budget.is_some())
}

// ---------------------------------------------------------------- tool schema → Cloud Code `parameters`

/// Keywords that only narrow values: kept for the model as description text, dropped from the wire schema.
const SPILL: [&str; 16] = [
    "pattern", "format", "minLength", "maxLength", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf", "minItems",
    "maxItems", "uniqueItems", "minProperties", "maxProperties", "default", "examples",
];

/// JSON Schema → the subset Cloud Code's `parameters` accepts for every model family: no type arrays, no `null`,
/// no `nullable`, no combiners, no refs — only type/description/enum/properties/required/items/title.
/// ponytail: local `$ref`s and simple unions only; oh-my-pi's 2.4k-line normalizer covers exotic schemas if one ever 400s.
pub(crate) fn clean_schema(schema: &Value) -> Value {
    let out = clean(schema, schema, 0).0;
    if out["type"] == "object" {
        out
    } else {
        json!({ "type": "object", "properties": {} })
    }
}

/// Follows local `$ref`s (`#/$defs/…`); a cycle stops after a few hops and reads as an empty schema.
fn resolve<'a>(root: &'a Value, mut v: &'a Value) -> &'a Value {
    for _ in 0..8 {
        match v["$ref"].as_str().and_then(|r| r.strip_prefix('#')) {
            Some(ptr) => v = root.pointer(ptr).unwrap_or(&Value::Null),
            None => return v,
        }
    }
    &Value::Null
}

/// Folds `anyOf`/`oneOf`/`allOf` into one schema. Returns the merged (still raw) schema and whether a `null` branch was seen.
fn collapse(o: &Map<String, Value>, root: &Value) -> (Value, bool) {
    let mut base: Map<String, Value> = o.iter().filter(|(k, _)| !["anyOf", "oneOf", "allOf"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut nullable = false;
    let merge_objects = |base: &mut Map<String, Value>, branches: &[&Value], all: bool| {
        let mut props = base.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut required: Option<Vec<Value>> = None;
        for b in branches {
            props.extend(b["properties"].as_object().cloned().unwrap_or_default());
            let r = b["required"].as_array().cloned().unwrap_or_default();
            required = Some(match required {
                None => r,
                Some(prev) if all => prev.into_iter().chain(r).collect(),
                Some(prev) => prev.into_iter().filter(|x| r.contains(x)).collect(),
            });
        }
        let mut req: Vec<Value> = base.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
        req.extend(required.unwrap_or_default());
        base.insert("type".into(), json!("object"));
        base.insert("properties".into(), Value::Object(props));
        base.insert("required".into(), json!(req));
    };
    if let Some(all) = o.get("allOf").and_then(Value::as_array) {
        let branches: Vec<&Value> = all.iter().map(|b| resolve(root, b)).collect();
        if branches.iter().all(|b| b["type"] == "object" || b.get("properties").is_some()) {
            merge_objects(&mut base, &branches, true);
        } else if let Some(first) = branches.first().and_then(|b| b.as_object()) {
            for (k, v) in first {
                base.entry(k.clone()).or_insert(v.clone());
            }
        }
    }
    for key in ["anyOf", "oneOf"] {
        let Some(list) = o.get(key).and_then(Value::as_array) else { continue };
        let branches: Vec<&Value> = list.iter().map(|b| resolve(root, b)).filter(|b| if b["type"] == "null" { nullable = true; false } else { true }).collect();
        if branches.len() > 1 && branches.iter().all(|b| b["type"] == "object" || b.get("properties").is_some()) {
            merge_objects(&mut base, &branches, false);
        } else if let Some(first) = branches.first().and_then(|b| b.as_object()) {
            // Mixed types can't be expressed: keep the first, which loses nothing for the common `T | null`.
            for (k, v) in first {
                base.entry(k.clone()).or_insert(v.clone());
            }
            if branches.len() > 1 {
                let kinds: Vec<String> = branches.iter().filter_map(|b| b["type"].as_str().map(String::from)).collect();
                if !kinds.is_empty() {
                    let d = base.get("description").and_then(Value::as_str).unwrap_or("").to_string();
                    base.insert("description".into(), json!(format!("{d} (one of: {})", kinds.join(", ")).trim().to_string()));
                }
            }
        }
    }
    (Value::Object(base), nullable)
}

/// Returns the cleaned schema and whether the value may be null (so the parent drops it from `required`).
fn clean(v: &Value, root: &Value, depth: u32) -> (Value, bool) {
    let v = resolve(root, v);
    let Some(o) = v.as_object().filter(|_| depth < 32) else { return (json!({}), false) };
    if ["anyOf", "oneOf", "allOf"].iter().any(|k| o.contains_key(*k)) {
        let (merged, nullable) = collapse(o, root);
        let (c, n) = clean(&merged, root, depth + 1);
        return (c, nullable || n);
    }
    let mut out = Map::new();
    let mut nullable = o.get("nullable") == Some(&json!(true));
    let mut spill = Vec::new();
    match o.get("type") {
        Some(Value::String(t)) if t == "null" => nullable = true,
        Some(Value::String(t)) => {
            out.insert("type".into(), json!(t));
        }
        Some(Value::Array(ts)) => {
            nullable |= ts.iter().any(|t| t == "null");
            let rest: Vec<&Value> = ts.iter().filter(|t| *t != "null").collect();
            if let Some(t) = rest.first() {
                out.insert("type".into(), (*t).clone());
            }
            if rest.len() > 1 {
                spill.push(format!("type: {}", rest.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(" or ")));
            }
        }
        _ => {}
    }
    for k in ["description", "title"] {
        if let Some(Value::String(s)) = o.get(k) {
            out.insert(k.into(), json!(s));
        }
    }
    let values = o.get("enum").cloned().or_else(|| o.get("const").map(|c| json!([c])));
    if let Some(Value::Array(vals)) = values {
        // Google rejects null and empty-string enum members.
        let vals: Vec<&Value> = vals.iter().filter(|x| !x.is_null() && x.as_str() != Some("")).collect();
        if !vals.is_empty() && vals.iter().all(|x| x.is_string()) {
            out.insert("enum".into(), json!(vals));
            out.entry("type").or_insert(json!("string"));
        } else if !vals.is_empty() {
            spill.push(format!("allowed: {}", vals.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")));
        }
    }
    if let Some(Value::Object(props)) = o.get("properties") {
        let mut clean_props = Map::new();
        let mut optional = Vec::new();
        for (k, p) in props {
            let (c, n) = clean(p, root, depth + 1);
            if n {
                optional.push(k.clone());
            }
            clean_props.insert(k.clone(), c);
        }
        let required: Vec<&Value> = o
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| r.as_str().is_some_and(|r| clean_props.contains_key(r) && !optional.iter().any(|o| o == r)))
            .collect();
        if !required.is_empty() {
            out.insert("required".into(), json!(required));
        }
        out.insert("properties".into(), Value::Object(clean_props));
        out.entry("type").or_insert(json!("object"));
    }
    if out.get("type") == Some(&json!("object")) {
        out.entry("properties").or_insert(json!({}));
    }
    match o.get("items") {
        Some(Value::Array(tuple)) => {
            out.insert("items".into(), tuple.first().map_or(json!({}), |t| clean(t, root, depth + 1).0));
        }
        Some(items) => {
            out.insert("items".into(), clean(items, root, depth + 1).0);
        }
        None => {}
    }
    // Google requires `items` on every array.
    if out.get("type") == Some(&json!("array")) {
        out.entry("items").or_insert(json!({}));
    }
    for k in SPILL {
        if let Some(x) = o.get(k) {
            spill.push(format!("{k}: {x}"));
        }
    }
    if !spill.is_empty() {
        let d = out.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        out.insert("description".into(), json!(format!("{d} ({})", spill.join(", ")).trim().to_string()));
    }
    (Value::Object(out), nullable)
}

// ---------------------------------------------------------------- Cloud Code stream → Anthropic SSE

impl<'a> Tx<'a> {
    fn chunk(&mut self, v: &Value) -> Result<(), Stop> {
        if let Some(e) = v.get("error").filter(|e| e.is_object()) {
            let code = e["code"].as_u64().unwrap_or(500) as u16;
            let quota = code == 429 || e["status"] == "RESOURCE_EXHAUSTED";
            let message = format!("Antigravity: {}", e["message"].as_str().unwrap_or("stream error"));
            let retry_after = quota.then(|| antigravity::retry_secs_in(e)).flatten();
            let block = quota.then(|| retry_after.unwrap_or(60));
            return Err(self.fail(Failure { status: code, message, retry_after, network: false, model_stop: false }, block));
        }
        let r = v.get("response").unwrap_or(v);
        if let Some(u) = r.get("usageMetadata") {
            let get = |k: &str| u[k].as_u64().unwrap_or(0);
            let (cand, thought, tool) = (get("candidatesTokenCount"), get("thoughtsTokenCount"), get("toolUsePromptTokenCount"));
            // Pages a built-in tool (Google Search) fed the model are input too, as on Anthropic's web search.
            let prompt = match get("promptTokenCount") {
                0 => get("totalTokenCount").saturating_sub(cand + thought),
                p => p + tool,
            };
            self.usage = (prompt, get("cachedContentTokenCount").min(prompt), cand + thought);
        }
        let cand = &r["candidates"][0];
        if cand.is_null() {
            if let Some(reason) = r["promptFeedback"]["blockReason"].as_str() {
                return Err(self.fail(common::fail(400, format!("Google blocked the request ({reason})")), None));
            }
        }
        for part in cand["content"]["parts"].as_array().into_iter().flatten() {
            let sig = part["thoughtSignature"].as_str().filter(|s| !s.is_empty());
            if let Some(fc) = part.get("functionCall") {
                let given = fc["id"].as_str().filter(|id| !id.is_empty() && !self.blocks.iter().any(|b| b["id"] == *id));
                let id = given.map_or_else(|| format!("toolu_{}", common::random_hex(12)), String::from);
                if let Some(sig) = sig {
                    self.sigs.lock().unwrap().insert(id.clone(), tag(self.fam, sig));
                }
                let args = if fc["args"].is_object() { fc["args"].clone() } else { json!({}) };
                let name = fc["name"].as_str().unwrap_or("");
                let (name, args) = match &self.agy_shell {
                    Some(shell) => agy::from_agy(name, &args, shell),
                    None => (name.to_string(), args),
                };
                self.tool("tool_use", id, &name, args)?;
                continue;
            }
            match part["text"].as_str().filter(|t| !t.is_empty()) {
                Some(t) if part["thought"] == true => {
                    self.delta("thinking", t)?;
                    if let Some(s) = sig {
                        self.sig = tag(self.fam, s);
                    }
                }
                Some(t) => self.text(t)?,
                // A bare signature part belongs to the thinking block it follows.
                None if self.open == Some("thinking") => {
                    if let Some(s) = sig {
                        self.sig = tag(self.fam, s);
                    }
                }
                None => {}
            }
        }
        let g = &cand["groundingMetadata"];
        for q in g["webSearchQueries"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !self.queries.iter().any(|x| x == q) {
                self.queries.push(q.to_string());
            }
        }
        for web in g["groundingChunks"].as_array().into_iter().flatten().map(|c| &c["web"]) {
            if let Some(url) = web["uri"].as_str().filter(|u| !self.links.iter().any(|(x, _)| x == u)) {
                self.links.push((url.to_string(), web["title"].as_str().unwrap_or(url).to_string()));
            }
        }
        if let Some(f) = cand["finishReason"].as_str() {
            self.finish = Some(f.to_string());
            // Google's explanation of an odd finish (e.g. which call was malformed); only ever used in error text.
            self.finish_note = cand["finishMessage"].as_str().unwrap_or("").chars().take(300).collect();
        }
        Ok(())
    }

    pub(crate) fn run(&mut self, reader: Box<dyn BufRead + Send>) -> Result<(), Stop> {
        let mut data = String::new();
        // The last thing Google sent, quoted when a stream ends oddly (also catches a body that isn't SSE at all).
        let mut tail = String::new();
        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => return Err(self.fail(common::network_fail(format!("Antigravity stream broke: {e}")), None)),
            };
            if !line.trim().is_empty() {
                tail = line.chars().take(400).collect();
            }
            if line.trim_start().starts_with(':') || line.strip_prefix("event:").is_some_and(|event| event.trim() == "ping") {
                self.heartbeat()?;
                continue;
            }
            if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim_start());
            } else if line.trim().is_empty() && !data.is_empty() {
                let v: Value = serde_json::from_str(&std::mem::take(&mut data)).unwrap_or_default();
                if v["type"] == "ping" { self.heartbeat()?; } else { self.chunk(&v)?; }
            }
        }
        if !data.is_empty() {
            let v: Value = serde_json::from_str(&data).unwrap_or_default();
            self.chunk(&v)?;
        }
        let any_tool = self.blocks.iter().any(|b| b["type"] == "tool_use");
        self.stop_reason = match self.finish.as_deref() {
            Some("MAX_TOKENS") => "max_tokens",
            Some("STOP") if !self.started => {
                return Err(self.fail(common::fail(529, "Antigravity returned an empty response"), None))
            }
            Some("STOP") if any_tool => "tool_use",
            Some("STOP") => "end_turn",
            Some(other) => {
                let note = if self.finish_note.is_empty() { String::new() } else { format!(": {}", self.finish_note) };
                let f = common::model_stop_fail(502, format!("Antigravity stopped generating ({other}{note})"));
                return Err(self.fail(f, None));
            }
            None => {
                // A real answer always ends with a finish reason. Words without one are Google talking, not the model
                // (e.g. "this model is no longer available"): a 400 shows them and stops Claude Code retrying for ever.
                let said: String = self.blocks.iter().filter_map(|b| b["text"].as_str()).collect::<String>() + self.pending.trim();
                let f = match said.trim() {
                    "" => common::fail(529, format!("Antigravity stream ended without a finish reason; last line: {tail}")),
                    said => common::fail(400, format!("Antigravity ({}): {said}", self.fam)),
                };
                return Err(self.fail(f, None));
            }
        };
        self.search_results()?;
        self.close()?;
        self.begin()?;
        let usage = self.usage_json();
        let stop = self.stop_reason;
        self.send("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": usage }))?;
        self.send("message_stop", json!({ "type": "message_stop" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::tests::ctx;

    #[test]
    fn schema_is_cloud_code_safe() {
        let s = json!({
            "$schema": "http://json-schema.org/draft-07/schema#", "type": "object", "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "minLength": 1, "description": "File" },
                "limit": { "type": ["integer", "null"], "exclusiveMinimum": 0 },
                "mode": { "anyOf": [{ "type": "string", "enum": ["a", "b"] }, { "type": "null" }] },
                "opts": { "anyOf": [{ "type": "object", "properties": { "x": { "type": "string" } }, "required": ["x"] },
                                     { "type": "object", "properties": { "y": { "type": "number" } }, "required": ["y"] }] },
                "kind": { "const": "fixed" },
                "node": { "$ref": "#/$defs/node" },
                "tags": { "type": "array", "items": { "type": "string", "format": "uri" } },
                "grid": { "type": "array", "items": { "type": "array" } },
                "link": { "type": "string", "enum": ["", "https"] }
            },
            "required": ["path", "limit", "mode", "ghost"],
            "$defs": { "node": { "type": "object", "properties": { "id": { "type": "string" } } } }
        });
        let c = clean_schema(&s);
        let text = c.to_string();
        for banned in ["$schema", "additionalProperties", "anyOf", "null", "nullable", "$ref", "$defs", "minLength", "exclusiveMinimum", "format", "const"] {
            assert!(!text.contains(&format!("\"{banned}\"")), "{banned} left in {text}");
        }
        assert_eq!(c["required"], json!(["path"]), "nullable and unknown props are not required");
        assert_eq!(c["properties"]["path"]["description"], "File (minLength: 1)");
        assert_eq!(c["properties"]["limit"]["type"], "integer");
        assert_eq!(c["properties"]["mode"]["enum"], json!(["a", "b"]));
        assert_eq!(c["properties"]["opts"]["properties"]["y"]["type"], "number");
        assert!(c["properties"]["opts"].get("required").is_none(), "anyOf requires only what every branch requires");
        assert_eq!(c["properties"]["kind"], json!({ "type": "string", "enum": ["fixed"] }));
        assert_eq!(c["properties"]["node"]["properties"]["id"]["type"], "string");
        assert_eq!(c["properties"]["tags"]["items"]["type"], "string");
        assert_eq!(c["properties"]["grid"]["items"], json!({ "type": "array", "items": {} }), "arrays always carry items");
        assert_eq!(c["properties"]["link"]["enum"], json!(["https"]), "no empty enum members");
        assert_eq!(clean_schema(&json!({ "type": "string" })), json!({ "type": "object", "properties": {} }));
        assert_eq!(clean_schema(&json!({ "$ref": "#/$defs/a", "$defs": { "a": { "$ref": "#/$defs/a" } } }))["type"], "object", "self-ref terminates");
    }

    #[test]
    fn agy_request_shape() {
        let mut ctx = ctx();
        let workspace = std::env::temp_dir().join(format!("ccat-agy-rules-{}", common::random_hex(8)));
        ctx.folder = workspace.join("subdir");
        std::fs::create_dir_all(&ctx.folder).unwrap();
        std::fs::write(workspace.join(".git"), "").unwrap();
        let agents = workspace.join("AGENTS.md");
        let gemini = ctx.folder.join("GEMINI.md");
        let claude_md = workspace.join("CLAUDE.md");
        std::fs::write(&agents, "Follow the workspace rule.").unwrap();
        std::fs::write(&gemini, "Follow the subdirectory rule.").unwrap();
        std::fs::write(&claude_md, "Follow the Claude rule.").unwrap();
        let req = json!({
            "model": "gemini-3.8-flash-high", "max_tokens": 32000, "temperature": 0.5, "thinking": { "type": "adaptive" },
            "system": [{ "type": "text", "text": "This is the Claude harness preamble." }],
            "tools": [{ "name": "Read", "input_schema": { "type": "object", "properties": {} } },
                      { "name": "Bash", "input_schema": { "type": "object", "properties": {} } },
                      { "name": "Grep", "description": "g", "input_schema": { "type": "object", "properties": { "p": { "type": "string" } } } }],
            "messages": [
                { "role": "user", "content": "read a.txt" },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "a.txt" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "hi" }] }]
        });
        let (body, _) = build_as(&req, "gemini-3.8-flash-high", &ctx, false);
        let (again, _) = build_as(&req, "gemini-3.8-flash-high", &ctx, false);
        std::fs::remove_dir_all(&workspace).unwrap();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&body), ["project", "requestId", "request", "model", "userAgent", "requestType"]);
        let r = &body["request"];
        assert_eq!(keys(r), ["contents", "systemInstruction", "tools", "labels", "generationConfig", "sessionId"], "no toolConfig");
        assert!(body["requestId"].as_str().unwrap().ends_with("/1"), "steps count from 1");
        assert_eq!(keys(&r["labels"]), ["cascade_id", "last_step_index", "model_enum", "request_id", "root_cascade_id", "trajectory_id",
            "used_claude", "used_claude_conservative", "used_non_gemini_model"]);
        assert_eq!(r["labels"]["last_step_index"], "0");
        assert_eq!(r["labels"]["model_enum"], "MODEL_PLACEHOLDER_M318");
        assert_eq!(r["generationConfig"], json!({ "maxOutputTokens": 32000, "thinkingConfig": { "includeThoughts": true, "thinkingLevel": "HIGH" } }));
        let sys = r["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
        assert!(sys.starts_with("<identity>\nYou are Antigravity") && sys.contains("<user_rules>"));
        assert!(sys.contains(&format!("<RULE[{}]>\nFollow the workspace rule.", agents.display())));
        assert!(sys.contains(&format!("<RULE[{}]>\nFollow the subdirectory rule.", gemini.display())));
        assert!(sys.contains(&format!("<RULE[{}]>\nFollow the Claude rule.", claude_md.display())));
        assert!(!sys.contains("This is the Claude harness preamble."));

        // Compaction turn retains previous tool declarations (mode NONE) and summarization instructions.
        let compact_req = json!({
            "model": "gemini-3.8-flash-high",
            "system": [{ "type": "text", "text": "Summarize the conversation clearly." }],
            "messages": [
                { "role": "user", "content": "read a.txt" },
                { "role": "assistant", "content": [{ "type": "text", "text": "done" }] },
                { "role": "user", "content": "Please compact our conversation." }
            ]
        });
        let (compact_body, _) = build_as(&compact_req, "gemini-3.8-flash-high", &ctx, false);
        assert_eq!(compact_body["request"]["tools"], r["tools"], "compaction keeps tool declarations for cache prefix");
        assert_eq!(compact_body["request"]["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        assert_eq!(compact_body["request"]["systemInstruction"]["parts"][1]["text"], "Summarize the conversation clearly.");

        // Post-compaction continuation turn uses agy's <CONTEXT_SUMMARY> wrapper.
        let cont_req = json!({
            "model": "gemini-3.8-flash-high",
            "messages": [{ "role": "user", "content": "This session is being continued from a previous conversation that ran out of context.\n\nFinished fixing foo." }]
        });
        let (cont_body, _) = build_as(&cont_req, "gemini-3.8-flash-high", &ctx, false);
        let cont_text = cont_body["request"]["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(cont_text.contains("<CONTEXT_SUMMARY>") && cont_text.contains("Finished fixing foo."), "{cont_text}");
        let first = r["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(first.starts_with("<USER_REQUEST>\nread a.txt\n</USER_REQUEST>\n<ADDITIONAL_METADATA>"), "{first}");
        assert_eq!(r["contents"][1]["parts"][0]["functionCall"], json!({ "id": "t1", "name": "read_file", "args": { "Path": "a.txt" } }));
        assert_eq!(r["contents"][2], json!({ "role": "model", "parts": [{ "functionResponse": { "id": "t1", "name": "read_file", "response": { "output": "hi" } } }] }));
        let names: Vec<&str> = r["tools"].as_array().unwrap().iter().map(|t| t["functionDeclarations"][0]["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["read_file", "run_command", "Grep"], "one tool per entry, agy names where agy has the tool");
        assert_eq!(r["tools"][2]["functionDeclarations"][0]["parameters"]["properties"]["p"]["type"], "STRING");
        // The same user turn keeps its stamp on the next request (prompt cache stays warm).
        assert_eq!(again["request"]["contents"][0], r["contents"][0]);
        assert!(again["requestId"].as_str().unwrap().ends_with("/3"));
    }

    #[test]
    fn gemini_history_round_trips() {
        let ctx = ctx();
        ctx.sigs.lock().unwrap().insert("call2".into(), tag("gemini", "U0lH"));
        let req = json!({
            "model": "gemini-3.1-pro-low", "max_tokens": 100000,
            "system": [{ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cc_entrypoint=cli;" },
                       { "type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK.
be brief" }, { "type": "text", "text": " " }],
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "hmm", "signature": "foreign" },
                    { "type": "tool_use", "id": "call1", "name": "Read", "input": { "p": 1 } },
                    { "type": "tool_use", "id": "call2", "name": "Grep", "input": {} } ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "call1", "content": [{ "type": "text", "text": "ok" }] },
                    { "type": "tool_result", "tool_use_id": "call2", "content": "boom", "is_error": true },
                    { "type": "text", "text": "go on" } ] }
            ],
            "tools": [{ "name": "Read", "input_schema": { "type": "object", "properties": {} } }, { "type": "web_search_20250305", "name": "web_search" }],
            "thinking": { "type": "enabled", "budget_tokens": 8000 }
        });
        let (body, beta) = build_as(&req, "gemini-3.1-pro-low", &ctx, true);
        let r = &body["request"];
        assert!(!beta);
        assert_eq!(r["systemInstruction"], json!({ "role": "user", "parts": [{ "text": "be brief" }] }));
        let model = &r["contents"][1]["parts"];
        assert_eq!(model.as_array().unwrap().len(), 2, "foreign thinking dropped");
        assert_eq!(model[0]["thoughtSignature"], SKIP_SIGNATURE);
        assert!(model[0]["functionCall"].get("id").is_none(), "Gemini calls carry no id");
        assert_eq!(model[1]["thoughtSignature"], "U0lH");
        assert_eq!(r["contents"][2]["parts"][1]["functionResponse"], json!({ "name": "Grep", "response": { "error": "boom" } }));
        assert_eq!(r["contents"][3], json!({ "role": "user", "parts": [{ "text": "go on" }] }));
        assert_eq!(r["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 1, "server tools skipped");
        assert_eq!(r["toolConfig"]["functionCallingConfig"]["mode"], "VALIDATED");
        assert_eq!(r["generationConfig"], json!({ "maxOutputTokens": 65535, "thinkingConfig": { "includeThoughts": true, "thinkingBudget": 8000 } }));
        assert_eq!(r["labels"]["model_enum"], "MODEL_PLACEHOLDER_M36");
        assert!(r["sessionId"].as_str().unwrap().starts_with('-'));
    }

    #[test]
    fn claude_request_shape() {
        let ctx = ctx();
        let req = json!({
            "model": "claude-opus-4-6-thinking", "max_tokens": 128000, "thinking": { "type": "adaptive" },
            "messages": [{ "role": "assistant", "content": [
                { "type": "thinking", "thinking": "plan", "signature": tag("claude", "QUJD") },
                { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {} } ] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": "" }] }]
        });
        let (body, beta) = build_as(&req, "claude-opus-4-6-thinking", &ctx, true);
        let r = &body["request"];
        assert!(beta);
        assert_eq!(r["contents"][0]["parts"][0], json!({ "thought": true, "text": "plan", "thoughtSignature": "QUJD" }));
        assert_eq!(r["contents"][0]["parts"][1]["functionCall"]["id"], "toolu_1");
        assert!(r["contents"][0]["parts"][1].get("thoughtSignature").is_none());
        assert_eq!(r["contents"][1]["parts"][0]["functionResponse"]["id"], "toolu_1");
        assert_eq!(r["toolConfig"]["functionCallingConfig"]["mode"], "VALIDATED", "Claude always VALIDATED");
        assert_eq!(r["generationConfig"]["maxOutputTokens"], 64000);
        assert_eq!(r["generationConfig"]["thinkingConfig"]["thinkingBudget"], 24000);
        assert_eq!(body["requestType"], "agent");
    }

    #[test]
    fn wanted_effort_reads_output_config_budget_and_disabled_thinking() {
        assert_eq!(wanted_effort(&json!({})), None);
        assert_eq!(wanted_effort(&json!({ "output_config": { "effort": "xhigh" } })), Some("xhigh"));
        assert_eq!(wanted_effort(&json!({ "reasoning_effort": "max" })), Some("max"));
        assert_eq!(wanted_effort(&json!({ "output_config": { "effort": "high" }, "thinking": { "type": "disabled" } })), Some("minimal"));
        assert_eq!(wanted_effort(&json!({ "thinking": { "type": "enabled", "budget_tokens": 2000 } })), Some("low"));
        assert_eq!(wanted_effort(&json!({ "thinking": { "type": "enabled", "budget_tokens": 8000 } })), Some("medium"));
        assert_eq!(wanted_effort(&json!({ "thinking": { "type": "enabled", "budget_tokens": 24000 } })), Some("high"));
        assert_eq!(wanted_effort(&json!({ "thinking": { "type": "adaptive" } })), None);
    }

    #[test]
    fn agy_strips_claude_harness_slices_orchestrator_and_caches_system_and_tools() {
        let mut ctx = ctx();
        let ws = std::env::temp_dir().join(format!("ccat-agy-cache-{}", common::random_hex(8)));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Initial rule.").unwrap();
        ctx.folder = ws.clone();

        // A Claude Code harness block that happens to contain "summarize" must NOT leak,
        // and an appended Orchestrator section inside it must slice cleanly and strip Claude branding.
        let req = json!({
            "model": "gemini-3.8-flash-high",
            "system": [
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude. Always summarize tool results briefly." },
                { "type": "text", "text": "You are Claude Code, built on Claude Agent SDK.\n\nYou are a cost-aware coding orchestrator. Maximize quality.\n\nccat role routing\nUse these named Claude Code agents for work." }
            ],
            "tools": [{ "name": "Read", "input_schema": { "type": "object", "properties": { "file_path": { "type": "string" } } } }],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let (b1, _) = build_as(&req, "gemini-3.8-flash-high", &ctx, false);
        let sys_parts = b1["request"]["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(sys_parts.len(), 2, "only agy system + sliced orchestrator; Claude summary harness dropped");
        let combined = sys_parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains("You are Claude Code"));
        assert!(!combined.contains("Claude Code"));
        assert!(!combined.contains("ccat role routing"));
        assert!(combined.contains("You are a cost-aware coding orchestrator"));
        assert!(combined.contains("Initial rule."));

        // Editing AGENTS.md mid-session keeps the cached systemInstruction pinned until folder changes.
        std::fs::write(ws.join("AGENTS.md"), "Mutated rule.").unwrap();
        let (b2, _) = build_as(&req, "gemini-3.8-flash-high", &ctx, false);
        assert_eq!(b2["request"]["systemInstruction"], b1["request"]["systemInstruction"]);
        assert_eq!(b2["request"]["tools"], b1["request"]["tools"]);

        // Changing folder or tools invalidates the corresponding cache cleanly.
        let ws2 = ws.join("sub");
        std::fs::create_dir_all(&ws2).unwrap();
        std::fs::write(ws2.join("AGENTS.md"), "Sub rule.").unwrap();
        ctx.folder = ws2;
        let mut req2 = req.clone();
        req2["tools"].as_array_mut().unwrap().push(json!({ "name": "Bash", "input_schema": { "type": "object", "properties": {} } }));
        let (b3, _) = build_as(&req2, "gemini-3.8-flash-high", &ctx, false);
        assert!(b3["request"]["systemInstruction"]["parts"][0]["text"].as_str().unwrap().contains("Sub rule."));
        assert_eq!(b3["request"]["tools"].as_array().unwrap().len(), 2);

        std::fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn no_effort_strips_thinking_config_and_preserves_structured_format() {
        use std::collections::HashSet;
        let disabled: HashSet<String> = ["gemini-4-hydrogen-sonar".to_string()].into_iter().collect();
        assert!(common::is_effort_disabled(&disabled, "gemini-4-hydrogen-sonar"));
        assert!(common::is_effort_disabled(&disabled, "gemini-4-hydrogen-sonar-xhigh"));
        assert!(common::is_effort_disabled(&disabled, "GEMINI-4-HYDROGEN-SONAR[1m]@sonnet"));
        assert!(!common::is_effort_disabled(&disabled, "gemini-4-neon-xhigh"));

        let c = ctx();
        let req = json!({
            "model": "gemini-4-hydrogen-sonar",
            "max_tokens": 4096,
            "thinking": { "type": "adaptive" },
            "output_config": {
                "effort": "xhigh",
                "format": { "type": "json_schema", "schema": { "type": "object", "properties": { "a": { "type": "string" } } } }
            },
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let (stripped_body, beta) = build_as_opts(&req, "gemini-4-hydrogen-sonar-xhigh", &c, false, true);
        assert!(!beta);
        let gen = &stripped_body["request"]["generationConfig"];
        assert!(gen.get("thinkingConfig").is_none(), "effort-disabled model must not send thinkingConfig: {gen}");
        assert_eq!(gen["responseMimeType"], "application/json", "structured output format must survive");

        let (normal_body, _) = build_as_opts(&req, "gemini-4-hydrogen-sonar-xhigh", &c, false, false);
        assert_eq!(normal_body["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH");
    }

    #[test]
    fn agy_toolless_single_turn_uses_no_tools_prompt_and_keeps_non_harness_system() {
        let mut ctx = ctx();
        let ws = std::env::temp_dir().join(format!("ccat-agy-notools-{}", common::random_hex(8)));
        std::fs::create_dir_all(&ws).unwrap();
        ctx.folder = ws.clone();
        let req = json!({
            "model": "gemini-4-hydrogen",
            "system": [
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
                { "type": "text", "text": "Classify the user prompt into a concise 3-word title." }
            ],
            "messages": [{ "role": "user", "content": "Help me debug usage" }]
        });
        let (body, _) = build_as(&req, "gemini-4-hydrogen-medium", &ctx, false);
        std::fs::remove_dir_all(&ws).unwrap();
        let r = &body["request"];
        assert!(r.get("tools").is_none() && r.get("toolConfig").is_none());
        let parts = r["systemInstruction"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        let p0 = parts[0]["text"].as_str().unwrap();
        assert!(p0.contains("No tools or function calls are declared or available"), "{p0}");
        assert!(!p0.contains("<efficient_code_reading>") && !p0.contains("Active Workspaces"), "{p0}");
        assert_eq!(parts[1]["text"], "Classify the user prompt into a concise 3-word title.");
    }

    #[test]
    fn orphaned_tool_result_folds_into_user_text() {
        let ctx = ctx();
        let req = json!({
            "model": "gemini-4-hydrogen",
            "messages": [
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "missing_id", "content": "file contents" },
                    { "type": "text", "text": "next question" }
                ] }
            ]
        });
        let (body, _) = build_as(&req, "gemini-4-hydrogen-medium", &ctx, false);
        let c = &body["request"]["contents"];
        assert_eq!(c.as_array().unwrap().len(), 1);
        assert_eq!(c[0]["role"], "user");
        let text = c[0]["parts"][0]["text"].as_str().unwrap();
        assert!(text.contains("[Tool result]: file contents") && text.contains("next question"), "{text}");
        assert!(c[0]["parts"].as_array().unwrap().iter().all(|p| p.get("functionResponse").is_none()));
    }
}
