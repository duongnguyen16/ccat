//! ChatGPT (Responses API): Claude Code's Anthropic request translated to a Responses request, and the event stream
//! translated back, with 4-layer failover (parameter downgrade → intra-account dual-route failover → multi-account pool
//! rotation → tier fallback / hold) and session prompt-cache affinity.

use crate::common::{self, Failure};
use crate::providers::chatgpt::{self};
use crate::proxy::http::{record, respond, respond_error, Meta, Req};
use crate::proxy::sse::{blocks, client_tools, tool_result_text, Stop, Tx};
use crate::proxy::{system_parts, web_search, Ctx, Fail};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io::BufRead,
    net::TcpStream,
    sync::atomic::Ordering,
};

/// What the incoming HTTP request says beyond its body.
pub(crate) struct Hints {
    /// Claude Code's session id (else a hash of the system prompt): the prompt-cache key, so a session's turns share a cache.
    pub(crate) session: String,
}

pub(crate) fn gpt_hints(req: &Req, body: &Value) -> Hints {
    let session = req.header("x-claude-code-session-id").filter(|s| !s.is_empty()).map_or_else(
        || {
            let mut h = DefaultHasher::new();
            body["system"].to_string().hash(&mut h);
            format!("ccat-{:x}", h.finish())
        },
        String::from,
    );
    Hints { session }
}

/// The reasoning effort to send: Claude Code's `output_config.effort` (low … max), else its thinking budget, else the
/// model's own default (as in Codex); always a level the model takes, and never Codex's "ultra".
pub(crate) fn wanted_effort(req: &Value, meta: Option<&chatgpt::ChatgptModel>) -> String {
    let asked = match req["output_config"]["effort"].as_str() {
        Some(e @ ("low" | "medium" | "high" | "xhigh" | "max")) => Some(e),
        _ => match req["thinking"]["type"].as_str() {
            Some("enabled") => Some(match req["thinking"]["budget_tokens"].as_u64() {
                Some(b) if b < 4096 => "low",
                Some(b) if b < 16384 => "medium",
                Some(_) => "high",
                None => "medium",
            }),
            Some("disabled") => Some("low"),
            _ => None,
        },
    };
    let efforts = meta.map_or(&[][..], |m| &m.efforts[..]);
    match (asked, meta.map(|m| m.default_effort.as_str()).filter(|d| !d.is_empty() && *d != "ultra")) {
        (Some(e), _) => chatgpt::clamp_effort(e, efforts),
        (None, Some(d)) => d.to_string(),
        (None, None) => chatgpt::clamp_effort("medium", efforts),
    }
}

fn default_model_effort(meta: Option<&chatgpt::ChatgptModel>) -> String {
    let efforts = meta.map_or(&[][..], |m| &m.efforts[..]);
    match meta.map(|m| m.default_effort.as_str()).filter(|d| !d.is_empty() && *d != "ultra") {
        Some(d) => d.to_string(),
        None => chatgpt::clamp_effort("medium", efforts),
    }
}

fn input_image(b: &Value) -> Option<Value> {
    let src = &b["source"];
    let url = match src["type"].as_str()? {
        "base64" => format!("data:{};base64,{}", src["media_type"].as_str()?, src["data"].as_str()?),
        "url" => src["url"].as_str()?.to_string(),
        _ => return None,
    };
    Some(json!({ "type": "input_image", "image_url": url }))
}

fn input_file(b: &Value) -> Option<Value> {
    let src = &b["source"];
    match src["type"].as_str()? {
        "base64" => Some(json!({
            "type": "input_file",
            "filename": b["title"].as_str().unwrap_or("document.pdf"),
            "file_data": format!("data:{};base64,{}", src["media_type"].as_str()?, src["data"].as_str()?)
        })),
        "text" => Some(json!({ "type": "input_text", "text": src["data"] })),
        _ => None,
    }
}

/// The conversation as Responses `input` items: built cleanly per route so mid-session failover between Codex (`wrap=false`)
/// and Official API (`wrap=true`) never leaks incompatible item shapes.
pub(crate) fn response_input(req: &Value, wrap: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in req["messages"].as_array().into_iter().flatten() {
        let content = blocks(&m["content"]);
        if m["role"] == "assistant" {
            let mut parts: Vec<Value> = Vec::new();
            let flush = |out: &mut Vec<Value>, parts: &mut Vec<Value>| {
                if !parts.is_empty() {
                    out.push(json!({ "type": "message", "role": "assistant", "content": std::mem::take(parts) }));
                }
            };
            for b in &content {
                match b["type"].as_str() {
                    Some("text") => parts.extend(b["text"].as_str().filter(|t| !t.trim().is_empty()).map(|t| json!({ "type": "output_text", "text": t }))),
                    Some("thinking") => {
                        let held = b["signature"]
                            .as_str()
                            .and_then(|s| s.strip_prefix("oa:"))
                            .and_then(|s| B64.decode(s).ok())
                            .and_then(|v| serde_json::from_slice::<Value>(&v).ok());
                        if let Some(r) = held.filter(|r| r["encrypted_content"].is_string()) {
                            // Official API requires a non-empty string `id` on replayed reasoning items; Codex strips `id`.
                            let id_ok = !wrap || r["id"].as_str().is_some_and(|s| !s.is_empty());
                            if id_ok {
                                flush(&mut out, &mut parts);
                                if wrap {
                                    out.push(json!({ "type": "reasoning", "id": r["id"], "encrypted_content": r["encrypted_content"], "summary": [] }));
                                } else {
                                    out.push(json!({ "type": "reasoning", "encrypted_content": r["encrypted_content"], "summary": [] }));
                                }
                            }
                        }
                    }
                    Some("tool_use") => {
                        flush(&mut out, &mut parts);
                        let args = if b["input"].is_object() { b["input"].to_string() } else { "{}".into() };
                        let mut call = json!({ "type": "function_call", "call_id": b["id"], "name": b["name"], "arguments": args });
                        if wrap {
                            call["namespace"] = json!("claude_code");
                        }
                        out.push(call);
                    }
                    _ => {}
                }
            }
            flush(&mut out, &mut parts);
        } else {
            let (mut results, mut rest) = (Vec::new(), Vec::new());
            for b in &content {
                match b["type"].as_str() {
                    Some("tool_result") => {
                        let (mut text, mut images) = (Vec::new(), Vec::new());
                        for c in blocks(&b["content"]) {
                            match c["type"].as_str() {
                                Some("image") => images.extend(input_image(&c)),
                                _ => text.extend(tool_result_text(&c)),
                            }
                        }
                        let output = if !text.is_empty() {
                            text.join("\n")
                        } else if !images.is_empty() {
                            "(see attached image)".into()
                        } else {
                            String::new()
                        };
                        results.push(json!({ "type": "function_call_output", "call_id": b["tool_use_id"], "output": output }));
                        rest.extend(images);
                    }
                    Some("text") => rest.extend(b["text"].as_str().filter(|t| !t.trim().is_empty()).map(|t| json!({ "type": "input_text", "text": t }))),
                    Some("image") => rest.extend(input_image(b)),
                    Some("document") => rest.extend(input_file(b)),
                    _ => {}
                }
            }
            out.extend(results);
            if !rest.is_empty() {
                out.push(json!({ "type": "message", "role": "user", "content": rest }));
            }
        }
    }
    out
}

/// Client tools as function tools (inside one namespace on the Official API route; bare on Codex); hosted `web_search` preserved.
pub(crate) fn response_tools(req: &Value, wrap: bool) -> Vec<Value> {
    let tools = client_tools(req).as_array().cloned().unwrap_or_default();
    let fns: Vec<Value> = tools
        .iter()
        .filter(|t| t.get("input_schema").is_some())
        .map(|t| {
            let mut params = t["input_schema"].clone();
            if let Some(o) = params.as_object_mut() {
                o.remove("$schema");
            }
            json!({ "type": "function", "name": t["name"], "description": t["description"].as_str().unwrap_or(""), "parameters": params, "strict": false })
        })
        .collect();
    let mut out = if wrap && !fns.is_empty() {
        vec![json!({ "type": "namespace", "name": "claude_code", "description": "Claude Code tools", "tools": fns })]
    } else {
        fns
    };
    if tools.iter().any(|t| t["type"].as_str().is_some_and(|k| k.starts_with("web_search"))) {
        out.push(json!({ "type": "web_search" }));
    }
    out
}

pub(crate) fn responses_body(req: &Value, model: &str, meta: Option<&chatgpt::ChatgptModel>, hints: &Hints, pool: &chatgpt::Pool, codex: bool) -> Value {
    responses_body_for(req, model, meta, hints, pool, None, codex, false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn responses_body_for(
    req: &Value,
    model: &str,
    meta: Option<&chatgpt::ChatgptModel>,
    hints: &Hints,
    pool: &chatgpt::Pool,
    acc: Option<&chatgpt::ChatgptAccount>,
    codex: bool,
    effort_disabled: bool,
) -> Value {
    let wrap = !codex;
    let instructions = system_parts(req).iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n\n");
    let effort = if effort_disabled { default_model_effort(meta) } else { wanted_effort(req, meta) };
    let mut body = json!({
        "model": model,
        "instructions": instructions,
        "input": response_input(req, wrap),
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "reasoning": { "effort": effort, "summary": "auto" },
    });

    let mut inst_hasher = DefaultHasher::new();
    model.hash(&mut inst_hasher);
    instructions.hash(&mut inst_hasher);
    let inst_hash = inst_hasher.finish();

    let mut tools = response_tools(req, wrap);
    if !tools.is_empty() {
        let choice = &req["tool_choice"];
        if choice["type"].as_str() != Some("tool") {
            pool.remember_session_tools(&hints.session, wrap, inst_hash, tools.clone());
        }
        body["tool_choice"] = match choice["type"].as_str() {
            Some("any") => json!("required"),
            Some("tool") if wrap => {
                let only = |t: &Value| t["name"] == choice["name"];
                let found = tools.iter().any(|t| t["type"] == "namespace" && t["tools"].as_array().is_some_and(|f| f.iter().any(only)));
                if found {
                    tools.retain(|t| t["type"] == "namespace");
                    tools[0]["tools"] = json!(tools[0]["tools"].as_array().into_iter().flatten().filter(|t| only(t)).collect::<Vec<_>>());
                }
                json!("required")
            }
            Some("tool") => json!({ "type": "function", "name": choice["name"] }),
            Some("none") => json!("none"),
            _ => json!("auto"),
        };
        body["tools"] = json!(tools);
    } else if req["messages"].as_array().is_some_and(|m| m.len() > 1) {
        // Multi-turn toolless continuation with identical instructions: retain cached tool declarations with
        // `tool_choice: "none"` so OpenAI's `(instructions, tools, input)` prompt-cache prefix stays intact.
        if let Some(cached) = pool.cached_session_tools(&hints.session, wrap, inst_hash) {
            body["tools"] = json!(cached);
            body["tool_choice"] = json!("none");
        }
    }

    let send_fast = match acc {
        Some(a) => pool.fast_for_account(a, codex, model, meta),
        None => pool.fast_for(model, meta),
    };
    if send_fast {
        body["service_tier"] = json!("priority");
    }
    if codex || !pool.no_cache_key.load(Ordering::Relaxed) {
        body["prompt_cache_key"] = json!(hints.session);
    }
    if codex {
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

/// Executes a ChatGPT / Codex request across ordered candidate accounts and their configured dual routes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn chatgpt_messages(
    s: &mut TcpStream,
    ctx: &Ctx,
    req: &Req,
    body: &Value,
    asked: &str,
    model: &str,
    tier: &str,
    may_fail: Fail,
) -> Result<(), Failure> {
    if model.is_empty() {
        respond_error(s, &common::fail(400, "no model in request"));
        return Ok(());
    }
    let started = std::time::Instant::now();
    let pool = &ctx.gpt;
    let stream = body["stream"].as_bool().unwrap_or(false);
    let meta = pool.models.read().unwrap().iter().find(|m| m.slug == model).cloned();
    let hints = gpt_hints(req, body);
    let effort_off = ctx.effort_disabled(model);

    let cands = pool.candidates(model, meta.as_ref(), &hints.session, body);
    if cands.is_empty() {
        let f = pool.exhausted(model, meta.as_ref());
        return if may_fail.takes_failure(&f) { Err(f) } else { Ok(respond_error(s, &f)) };
    }

    let mut last: Option<Failure> = None;
    'accounts: for (acc, routes) in cands {
        for codex in routes {
            if pool.is_model_refused(&acc.key, codex, model) {
                continue;
            }
            let (failure, block, code) = loop {
                let payload = responses_body_for(body, model, meta.as_ref(), &hints, pool, Some(&acc), codex, effort_off);
                let (refused, block, failure, code) = match pool.open(&acc, &payload, &hints.session, codex) {
                    Err(d) => (d.param, d.block, d.failure, d.code),
                    Ok(reader) => {
                        let mut tx = Tx::new(model, asked, stream.then_some(&mut *s), &ctx.sigs);
                        tx.wrap = !codex;
                        match tx.run_responses(reader) {
                            Ok(()) => {
                                let msg = tx.message();
                                let prompt = tx.usage.0;
                                drop(tx);
                                pool.observe(&acc.key, codex, model, &hints.session, body);
                                record(tier, "ChatGPT", model, &msg["usage"], Meta { started, stop: msg["stop_reason"].as_str(), acct: acc.display_email() });
                                if web_search(body).is_none() {
                                    ctx.learn("gpt", body, prompt);
                                }
                                if !stream {
                                    respond(s, 200, &msg, "");
                                }
                                return Ok(());
                            }
                            Err(Stop::Retry(f, block)) => (tx.param.clone(), block, f, tx.error_code.clone()),
                            Err(Stop::Gone) => return Ok(()),
                        }
                    }
                };
                common::log(&format!(
                    "{model} via {} ({}): {} {}",
                    acc.email,
                    if codex { "Codex" } else { "Official" },
                    failure.status,
                    failure.message
                ));
                // Layer 1: Optional capability downgrade on the same (account, route)
                if refused.contains("service_tier") && pool.refuse_fast(&acc.key, codex, model) {
                    continue;
                }
                if !codex && refused.contains("prompt_cache_key") && !pool.no_cache_key.swap(true, Ordering::Relaxed) {
                    continue;
                }
                break (failure, block, code);
            };

            if failure.network {
                last = Some(failure);
                break 'accounts;
            }

            if chatgpt::is_route_model_refusal(failure.status, &code, &failure.message) {
                pool.refuse_model_route(&acc.key, codex, model);
                pool.clear_route_affinity(&acc.key, codex);
                last = Some(failure);
                continue;
            }

            if code == "usage_limit_reached" {
                if let Some(secs) = block {
                    pool.block(&acc.key, secs.max(1), &failure);
                }
                pool.clear_route_affinity(&acc.key, true);
                pool.clear_route_affinity(&acc.key, false);
                last = Some(failure);
                continue 'accounts;
            }

            if block.is_none() {
                if code == "subscription_sharing_unsupported_capability" {
                    pool.clear_route_affinity(&acc.key, codex);
                    last = Some(failure);
                    continue;
                }
                last = Some(failure);
                break 'accounts;
            }

            if let Some(secs) = block {
                if secs > 0 {
                    pool.block_route(&acc.key, codex, secs, &failure);
                }
                pool.clear_route_affinity(&acc.key, codex);
            }
            last = Some(failure);
            if code == "subscription_sharing_usage_limit_exceeded" && pool.plan_exhausted(&acc.key) {
                continue 'accounts;
            }
        }
    }

    if last.as_ref().is_some_and(|f| f.status == 429) && pool.candidates(model, meta.as_ref(), &hints.session, body).is_empty() {
        last = Some(pool.exhausted(model, meta.as_ref()));
    }

    match last {
        Some(f) if may_fail.takes_failure(&f) => Err(f),
        Some(f) => Ok(respond_error(s, &f)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------- Responses events → Anthropic SSE

impl<'a> Tx<'a> {
    fn call_name(&self, name: &str) -> String {
        let rest = name.strip_prefix("claude_code").filter(|_| self.wrap);
        rest.and_then(|r| r.strip_prefix(['.', '/', ':']).or_else(|| r.strip_prefix("__"))).unwrap_or(name).to_string()
    }

    fn cite(&mut self, a: &Value) {
        if let Some(url) = a["url"].as_str().filter(|u| a["type"] == "url_citation" && !self.links.iter().any(|(x, _)| x == u)) {
            self.links.push((url.to_string(), a["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(url).to_string()));
        }
    }

    fn item_done(&mut self, item: &Value) -> Result<(), Stop> {
        match item["type"].as_str() {
            Some("reasoning") => {
                self.open_block("thinking")?;
                if let Some(enc) = item["encrypted_content"].as_str().filter(|e| !e.is_empty()) {
                    self.sig = format!("oa:{}", B64.encode(json!({ "id": item["id"], "encrypted_content": enc }).to_string()));
                }
            }
            Some("function_call") => {
                if self.open != Some("tool") {
                    let id = item["call_id"].as_str().or(item["id"].as_str()).unwrap_or("");
                    self.call_start(id, &self.call_name(item["name"].as_str().unwrap_or("")))?;
                }
                if self.args.is_empty() {
                    self.call_args(item["arguments"].as_str().unwrap_or(""))?;
                }
            }
            Some("web_search_call") => {
                let a = &item["action"];
                for q in a["query"].as_str().into_iter().chain(a["queries"].as_array().into_iter().flatten().filter_map(Value::as_str)) {
                    if !q.is_empty() && !self.queries.iter().any(|x| x == q) {
                        self.queries.push(q.to_string());
                    }
                }
            }
            Some("message") => {
                let mut final_text = String::new();
                for part in item["content"].as_array().into_iter().flatten() {
                    let field = match part["type"].as_str() {
                        Some("output_text") => "text",
                        Some("refusal") => "refusal",
                        _ => continue,
                    };
                    final_text.push_str(part[field].as_str().unwrap_or(""));
                    for a in part["annotations"].as_array().into_iter().flatten() {
                        self.cite(a);
                    }
                }
                // Final content can arrive without deltas, or include a suffix that wasn't streamed.
                let missing = if self.open == Some("text") {
                    let streamed = self.blocks.last().and_then(|b| b["text"].as_str()).unwrap_or("");
                    final_text.strip_prefix(streamed).unwrap_or("")
                } else {
                    &final_text
                };
                if !missing.is_empty() {
                    self.pending.clear();
                    self.text(missing)?;
                }
            }
            _ => {}
        }
        self.close()
    }

    fn gpt_fail(&mut self, status: u16, v: &Value) -> Stop {
        let (code, message, param) = chatgpt::error_fields(v);
        let d = chatgpt::with_reset(chatgpt::classify(status, &code, if message.is_empty() { "the request failed" } else { &message }, &param), v);
        self.param = d.param;
        self.error_code = d.code;
        self.fail(d.failure, d.block)
    }

    fn event(&mut self, v: &Value) -> Result<(), Stop> {
        let s = |k: &str| v[k].as_str().unwrap_or("");
        match s("type") {
            "response.output_item.added" if v["item"]["type"] == "function_call" => {
                let i = &v["item"];
                let id = i["call_id"].as_str().or(i["id"].as_str()).filter(|x| !x.is_empty()).map_or_else(|| format!("toolu_{}", common::random_hex(12)), String::from);
                self.call_start(&id, &self.call_name(i["name"].as_str().unwrap_or("")))
            }
            "response.output_text.delta" | "response.refusal.delta" => self.text(s("delta")),
            "response.reasoning_summary_text.delta" => self.delta("thinking", s("delta")),
            "response.reasoning_summary_part.added" if v["summary_index"].as_u64().unwrap_or(0) > 0 && self.open == Some("thinking") => self.delta("thinking", "\n\n"),
            "response.function_call_arguments.delta" => self.call_args(s("delta")),
            "response.output_item.done" => self.item_done(&v["item"]),
            "response.output_text.annotation.added" => {
                self.cite(&v["annotation"]);
                Ok(())
            }
            "response.completed" | "response.incomplete" => {
                let u = &v["response"]["usage"];
                let n = |x: &Value| x.as_u64().unwrap_or(0);
                let input = n(&u["input_tokens"]);
                self.usage = (input, n(&u["input_tokens_details"]["cached_tokens"]).min(input), n(&u["output_tokens"]));
                self.done = true;
                if s("type") == "response.incomplete" {
                    match v["response"]["incomplete_details"]["reason"].as_str().unwrap_or("") {
                        "max_output_tokens" => self.max_tokens = true,
                        other => return Err(self.fail(common::fail(400, format!("Codex stopped generating ({other})")), None)),
                    }
                }
                if !self.blocks.iter().any(|b| b["type"] == "text" || b["type"] == "tool_use") {
                    for item in v["response"]["output"].as_array().into_iter().flatten() {
                        if matches!(item["type"].as_str(), Some("message" | "function_call" | "web_search_call")) {
                            self.item_done(item)?;
                        }
                    }
                }
                Ok(())
            }
            "response.failed" => Err(self.gpt_fail(0, v)),
            "error" => Err(self.gpt_fail(0, v)),
            _ => Ok(()),
        }
    }

    fn run_responses(&mut self, reader: Box<dyn BufRead + Send>) -> Result<(), Stop> {
        let mut data = String::new();
        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => return Err(self.fail(common::network_fail(format!("Codex stream broke: {e}")), Some(0))),
            };
            if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim_start());
            } else if line.trim().is_empty() && !data.is_empty() {
                let v: Value = serde_json::from_str(&std::mem::take(&mut data)).unwrap_or_default();
                self.event(&v)?;
            }
        }
        if !data.is_empty() {
            let v: Value = serde_json::from_str(&data).unwrap_or_default();
            self.event(&v)?;
        }
        if !self.done {
            return Err(self.fail(common::fail(502, "Codex stream ended before the response finished"), Some(0)));
        }
        if !self.started && self.queries.is_empty() && self.links.is_empty() {
            return Err(self.fail(common::fail(529, "Codex returned an empty response"), Some(0)));
        }
        let any_tool = self.blocks.iter().any(|b| b["type"] == "tool_use");
        self.stop_reason = if any_tool {
            "tool_use"
        } else if self.max_tokens {
            "max_tokens"
        } else {
            "end_turn"
        };
        self.search_results()?;
        self.close()?;
        self.begin()?;
        let (usage, stop) = (self.usage_json(), self.stop_reason);
        self.send("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": usage }))?;
        self.send("message_stop", json!({ "type": "message_stop" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::tests::model;

    #[test]
    fn regression_responses_preserve_final_text_and_refusals() {
        let sigs = Default::default();
        for (delta, part) in [
            (None, json!({"type": "output_text", "text": "Here is the answer"})),
            (Some(json!({"type": "response.output_text.delta", "delta": "Here is the answer"})),
                json!({"type": "output_text", "text": "Here is the answer"})),
            (None, json!({"type": "refusal", "refusal": "Here is the answer"})),
            (Some(json!({"type": "response.refusal.delta", "delta": "Here is the answer"})),
                json!({"type": "refusal", "refusal": "Here is the answer"})),
        ] {
            let message = json!({"type": "message", "content": [part]});
            for item_event in [false, true] {
                let mut events: Vec<_> = delta.clone().into_iter().collect();
                if item_event {
                    events.push(json!({"type": "response.output_item.done", "item": message}));
                }
                events.push(json!({"type": "response.completed", "response": {"output": [message]}}));
                let data: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                let mut tx = Tx::new("gpt", "gpt", None, &sigs);
                tx.run_responses(Box::new(std::io::Cursor::new(data))).unwrap();
                assert_eq!(tx.message()["content"], json!([{"type": "text", "text": "Here is the answer"}]));
            }
        }
    }

    #[test]
    fn effort_follows_the_models_own_levels() {
        let with = |efforts: &[&str], default: &str| Some(model("m", efforts, default));
        let req = |e: &str| json!({ "output_config": { "effort": e } });
        let full = with(&["low", "medium", "high", "xhigh"], "low");
        assert_eq!(wanted_effort(&req("max"), full.as_ref()), "xhigh");
        assert_eq!(wanted_effort(&req("high"), full.as_ref()), "high");
        assert_eq!(wanted_effort(&json!({}), full.as_ref()), "low");
        let top = with(&["low", "medium", "high", "xhigh", "max", "ultra"], "low");
        assert_eq!(wanted_effort(&req("max"), top.as_ref()), "max");
        assert_ne!(wanted_effort(&json!({ "output_config": { "effort": "ultra" } }), top.as_ref()), "ultra");
        assert_eq!(wanted_effort(&json!({}), with(&["low", "ultra"], "ultra").as_ref()), "low");
        let gappy = with(&["low", "high"], "high");
        assert_eq!(wanted_effort(&req("medium"), gappy.as_ref()), "low");
        assert_eq!(wanted_effort(&req("low"), with(&["medium", "high"], "medium").as_ref()), "medium");
        let budget = |b: u64| json!({ "thinking": { "type": "enabled", "budget_tokens": b } });
        assert_eq!(
            (wanted_effort(&budget(3000), None), wanted_effort(&budget(8000), None), wanted_effort(&budget(30000), None)),
            ("low".into(), "medium".into(), "high".into())
        );
        assert_eq!(wanted_effort(&budget(30000), with(&["low", "medium"], "low").as_ref()), "medium");
        assert_eq!(wanted_effort(&json!({ "thinking": { "type": "disabled" } }), None), "low");
        assert_eq!((wanted_effort(&json!({}), None), wanted_effort(&req("max"), None)), ("medium".into(), "xhigh".into()));
    }

    #[test]
    fn reasoning_replay_is_safe_when_switching_between_codex_and_official() {
        // Codex turn without an item id: replayed on Codex (no id), dropped safely on Official (avoids 400).
        let sig_no_id = format!("oa:{}", B64.encode(json!({ "id": null, "encrypted_content": "ENC1" }).to_string()));
        // Turn with an item id: replayed with id on Official, without id on Codex.
        let sig_with_id = format!("oa:{}", B64.encode(json!({ "id": "rs_9", "encrypted_content": "ENC2" }).to_string()));
        let req = json!({
            "messages": [
                { "role": "user", "content": "q" },
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": "t1", "signature": sig_no_id },
                    { "type": "thinking", "thinking": "t2", "signature": sig_with_id },
                    { "type": "text", "text": "ans" }
                ] }
            ]
        });
        let official_in = response_input(&req, true);
        let codex_in = response_input(&req, false);
        assert_eq!(official_in.len(), 3, "null-id reasoning skipped on Official");
        assert_eq!(official_in[1], json!({ "type": "reasoning", "id": "rs_9", "encrypted_content": "ENC2", "summary": [] }));
        assert_eq!(codex_in.len(), 4, "both replayed without id on Codex");
        assert!(codex_in[1].get("id").is_none() && codex_in[2].get("id").is_none());
    }
}
