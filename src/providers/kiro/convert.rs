//! Claude Code's Anthropic Messages request as a Kiro `GenerateAssistantResponse` payload.
//!
//! Kiro takes a conversation as `history` (alternating `userInputMessage` / `assistantResponseMessage`) plus the
//! `currentMessage`, with the tools, tool results and environment only on the current message. The system prompt
//! has no field of its own: like Kiro CLI it becomes the first history pair (the prompt, then a short assistant
//! acknowledgement). Model options (thinking, effort, `max_tokens`) go in `additionalModelRequestFields`, shaped by the
//! schema `ListAvailableModels` gives each model (`KiroModel`).
//!
//! Everything here is deterministic: the same history gives the same bytes, so Kiro's prompt cache (which keys on the
//! prefix, measured 2026-11-07: a repeated 10k-token prefix cost ~9x fewer credits) keeps hitting.

use super::KiroModel;
use crate::proxy::sse::{blocks, client_tools};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const EMPTY: &str = "(empty)";
const CONTINUE: &str = "Continue";
/// What answers the system prompt in history (any short acknowledgement does; this one is plain).
const ACK: &str = "Understood. I will follow these instructions.";
const MAX_TOOL_NAME: usize = 64;

pub(crate) struct Built {
    pub(crate) payload: Value,
    /// Shortened tool name → the name Claude Code knows.
    pub(crate) names: HashMap<String, String>,
}

/// Claude Code's per-request billing line changes every turn; left in, it would break the prompt cache at the very top.
fn system_text(req: &Value) -> (String, bool) {
    let billing = |l: &str| l.trim_start().starts_with("x-anthropic-billing-header:");
    let clean = |t: &str| t.split('\n').filter(|l| !billing(l)).collect::<Vec<_>>().join("\n");
    match &req["system"] {
        Value::String(s) => (clean(s).trim().to_string(), false),
        Value::Array(a) => {
            let parts: Vec<String> = a.iter().filter_map(|b| b["text"].as_str()).map(clean).filter(|t| !t.trim().is_empty()).collect();
            (parts.join("\n\n"), a.iter().any(|b| b["cache_control"].is_object()))
        }
        _ => (String::new(), false),
    }
}

/// Kiro CLI's `envState` from the `<env>` block Claude Code puts in its system prompt (working directory, platform).
fn env_state(system: &str) -> Option<Value> {
    let start = system.find("<env>")? + 5;
    let block = &system[start..start + system[start..].find("</env>")?];
    let line = |key: &str| block.lines().find_map(|l| l.trim().strip_prefix(key)).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let mut env = Map::new();
    if let Some(os) = line("Platform:") {
        let os = match os.as_str() { "win32" | "windows" => "windows".to_string(), "darwin" => "macos".to_string(), _ => os };
        env.insert("operatingSystem".into(), json!(os));
    }
    if let Some(cwd) = line("Working directory:") {
        env.insert("currentWorkingDirectory".into(), json!(cwd));
    }
    (!env.is_empty()).then(|| Value::Object(env))
}

/// A name Kiro takes (64 characters at most): longer MCP tool names keep their start and a hash of the whole.
fn short_name(name: &str, names: &mut HashMap<String, String>) -> String {
    if name.len() <= MAX_TOOL_NAME {
        return name.to_string();
    }
    let hash: String = crate::providers::chatgpt::sha256(name.as_bytes())[..6].iter().map(|b| format!("{b:02x}")).collect();
    let mut cut = 50;
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    let short = format!("{}_{hash}", &name[..cut]);
    names.insert(short.clone(), name.to_string());
    short
}

/// Schema keywords some Kiro models refuse (`TOOL_SCHEMA_INVALID`), from kirocc's experience. Only used for the retry
/// after such a refusal: the models checked live (2026-11-07) took Claude Code's schemas as they are.
const STRICT_DROP: [&str; 30] = [
    "additionalProperties", "$schema", "propertyNames", "default", "exclusiveMinimum", "exclusiveMaximum", "$defs", "$ref", "patternProperties", "if",
    "then", "else", "dependentRequired", "dependentSchemas", "prefixItems", "unevaluatedProperties", "unevaluatedItems", "contentMediaType", "contentEncoding",
    "format", "pattern", "minLength", "maxLength", "minimum", "maximum", "minItems", "maxItems", "uniqueItems", "multipleOf", "not",
];

/// The schema for a strict retry: refused keywords dropped, `const` as a one-value `enum`, unions flattened to the
/// branch that is not `null` (or the first).
fn strict(schema: &Value) -> Value {
    match schema {
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                match k.as_str() {
                    k if STRICT_DROP.contains(&k) => {}
                    // Property names are names, not keywords: a property called `format` stays.
                    "properties" => {
                        let props = v.as_object().map(|p| p.iter().map(|(n, s)| (n.clone(), strict(s))).collect::<Map<_, _>>()).unwrap_or_default();
                        out.insert(k.clone(), Value::Object(props));
                    }
                    "const" => drop(out.insert("enum".into(), json!([v]))),
                    "anyOf" | "oneOf" | "allOf" => {}
                    "required" if v.as_array().is_some_and(Vec::is_empty) => {}
                    _ => drop(out.insert(k.clone(), strict(v))),
                }
            }
            for k in ["anyOf", "oneOf"] {
                if let Some(branches) = m.get(k).and_then(Value::as_array) {
                    let pick = branches.iter().find(|b| b["type"] != "null").or(branches.first());
                    if let Some(Value::Object(b)) = pick.map(strict) {
                        out.extend(b);
                    }
                }
            }
            for b in m.get("allOf").and_then(Value::as_array).into_iter().flatten() {
                if let Value::Object(b) = strict(b) {
                    out.extend(b);
                }
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(strict).collect()),
        v => v.clone(),
    }
}

/// Kiro (Bedrock underneath) takes only object schemas at the root; Claude Code's are almost always objects already.
fn object_root(schema: Value) -> Value {
    match schema {
        Value::Object(mut m) if m.is_empty() => {
            m.insert("type".into(), json!("object"));
            m.insert("properties".into(), json!({}));
            Value::Object(m)
        }
        Value::Object(m) if m.get("type").is_some_and(|t| t != "object") => json!({ "type": "object", "properties": { "input": Value::Object(m) } }),
        Value::Object(mut m) => {
            m.entry("type").or_insert(json!("object"));
            Value::Object(m)
        }
        _ => json!({ "type": "object", "properties": {} }),
    }
}

/// The text of a tool result's content (a string or blocks); images inside it are moved to the turn's images.
fn result_text(content: &Value, images: &mut Vec<Value>) -> String {
    let mut parts = Vec::new();
    let mut moved = 0;
    for b in blocks(content) {
        match b["type"].as_str() {
            Some("image") => {
                if let Some(i) = image(&b) {
                    images.push(i);
                    moved += 1;
                }
            }
            _ => parts.extend(crate::proxy::sse::tool_result_text(&b)),
        }
    }
    let mut text = parts.join("\n");
    if moved > 0 {
        text.push_str(&format!("{}[{moved} image(s) from this tool result are attached to the message]", if text.is_empty() { "" } else { "\n" }));
    }
    if text.trim().is_empty() { "(empty result)".into() } else { text }
}

/// A base64 Anthropic image as a Kiro image (`format` is the subtype: png, jpeg, gif, webp). URL images are skipped:
/// Kiro takes inline bytes only.
fn image(b: &Value) -> Option<Value> {
    let src = &b["source"];
    if src["type"] != "base64" {
        return None;
    }
    let format = src["media_type"].as_str()?.rsplit('/').next()?.to_string();
    Some(json!({ "format": format, "source": { "bytes": src["data"].as_str()? } }))
}

/// A block Kiro has no field for, as text the model can read: documents inline, anything else named.
fn other_text(b: &Value) -> Option<String> {
    match b["type"].as_str()? {
        "document" if b["source"]["type"] == "text" => b["source"]["data"].as_str().map(String::from),
        "document" => Some(format!("[document: {}]", b["title"].as_str().unwrap_or("attached"))),
        "web_search_tool_result" => {
            let hits: Vec<String> = b["content"].as_array().into_iter().flatten().filter_map(|r| Some(format!("- {} ({})", r["title"].as_str().unwrap_or(""), r["url"].as_str()?))).collect();
            Some(format!("[web search results]\n{}", hits.join("\n")))
        }
        "server_tool_use" => Some(format!("[{}: {}]", b["name"].as_str().unwrap_or("server tool"), b["input"])),
        "thinking" | "redacted_thinking" | "tool_use" | "tool_result" | "image" | "text" | "tool_addition" => None,
        t => Some(format!("[{t}]")),
    }
}

#[derive(Clone)]
struct Msg {
    user: bool,
    blocks: Vec<Value>,
    cache: bool,
}

/// Roles Kiro takes and the order it needs: user first, alternating, with tool calls and results only where they pair.
/// Without tools in the request (a compaction, a title), tool blocks become text: Kiro refuses tool results then.
fn normalize(req: &Value, has_tools: bool) -> Vec<Msg> {
    let mut msgs: Vec<Msg> = req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let b = blocks(&m["content"]);
            let cache = b.last().is_some_and(|x| x["cache_control"].is_object());
            Msg { user: m["role"] != "assistant", blocks: b, cache }
        })
        .collect();
    for i in 0..msgs.len() {
        let asked: Vec<String> = match i.checked_sub(1).map(|p| &msgs[p]) {
            Some(p) if !p.user && has_tools => p.blocks.iter().filter(|b| b["type"] == "tool_use").filter_map(|b| b["id"].as_str().map(String::from)).collect(),
            _ => Vec::new(),
        };
        let m = &mut msgs[i];
        for b in m.blocks.iter_mut() {
            let as_text = match b["type"].as_str() {
                Some("tool_use") if !has_tools => Some(format!("[Tool: {} ({})]\n{}", b["name"].as_str().unwrap_or(""), b["id"].as_str().unwrap_or(""), b["input"])),
                Some("tool_result") if !asked.iter().any(|id| b["tool_use_id"] == id.as_str()) => {
                    Some(format!("[Tool Result ({})]\n{}", b["tool_use_id"].as_str().unwrap_or(""), result_text(&b["content"], &mut Vec::new())))
                }
                _ => None,
            };
            if let Some(t) = as_text {
                *b = json!({ "type": "text", "text": t });
            }
        }
    }
    // A run of one role is one turn (Claude Code sends a tool result then a reminder as two user messages).
    let mut out: Vec<Msg> = Vec::new();
    for m in msgs {
        match out.last_mut() {
            Some(last) if last.user == m.user => {
                last.blocks.extend(m.blocks);
                last.cache |= m.cache;
            }
            _ => out.push(m),
        }
    }
    if out.first().is_some_and(|m| !m.user) {
        out.insert(0, Msg { user: true, blocks: vec![json!({ "type": "text", "text": EMPTY })], cache: false });
    }
    out
}

fn texts(m: &Msg) -> String {
    let mut parts = Vec::new();
    for b in &m.blocks {
        if b["type"] == "text" {
            if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                parts.push(t.to_string());
            }
        } else if let Some(t) = other_text(b) {
            parts.push(t);
        }
    }
    parts.join("\n\n")
}

/// The tool results and images of a user turn, results in the order the assistant called them.
fn user_parts(m: &Msg, order: &[String]) -> (Vec<Value>, Vec<Value>) {
    let (mut results, mut images) = (Vec::new(), Vec::new());
    for b in &m.blocks {
        match b["type"].as_str() {
            Some("tool_result") => {
                let text = result_text(&b["content"], &mut images);
                let status = if b["is_error"] == true { "error" } else { "success" };
                results.push(json!({ "toolUseId": b["tool_use_id"], "status": status, "content": [{ "text": text }] }));
            }
            Some("image") => images.extend(image(b)),
            _ => {}
        }
    }
    results.sort_by_key(|r| order.iter().position(|id| r["toolUseId"] == id.as_str()).unwrap_or(usize::MAX));
    (results, images)
}

fn tool_ids(m: Option<&Msg>) -> Vec<String> {
    m.into_iter().flat_map(|m| &m.blocks).filter(|b| b["type"] == "tool_use").filter_map(|b| b["id"].as_str().map(String::from)).collect()
}

/// An id that is the same every time the same assistant turn is sent (Kiro CLI's are stable across requests).
fn message_id(content: &str, uses: &[Value]) -> String {
    let mut seed = format!("assistant:{content}");
    for u in uses {
        seed.push(':');
        seed.push_str(u["toolUseId"].as_str().unwrap_or(""));
    }
    let h = crate::providers::chatgpt::sha256(seed.as_bytes());
    let x: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-5{}-8{}-{}", &x[0..8], &x[8..12], &x[13..16], &x[17..20], &x[20..32])
}

const RANKS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The effort to send: Claude Code's `output_config.effort`, else its thinking budget; mapped to a level the model
/// lists (the next one up, else its highest). `None` leaves the model's own default.
fn effort(req: &Value, m: &KiroModel) -> Option<String> {
    if m.efforts.is_empty() {
        return None;
    }
    if req["thinking"]["type"] == "disabled" && m.efforts.iter().any(|e| e == "none") {
        return Some("none".into());
    }
    let asked = match req["output_config"]["effort"].as_str().or(req["reasoning_effort"].as_str()) {
        Some(e) if RANKS.contains(&e) => e,
        _ => match (req["thinking"]["type"].as_str(), req["thinking"]["budget_tokens"].as_u64()) {
            (Some("enabled"), Some(b)) if b < 4096 => "low",
            (Some("enabled"), Some(b)) if b < 16384 => "medium",
            (Some("enabled"), Some(_)) => "high",
            _ => return None,
        },
    };
    if m.efforts.iter().any(|e| e == asked) {
        return Some(asked.to_string());
    }
    let rank = |e: &str| RANKS.iter().position(|r| *r == e);
    let want = rank(asked)?;
    let mut listed: Vec<(usize, &String)> = m.efforts.iter().filter_map(|e| rank(e).map(|r| (r, e))).collect();
    listed.sort();
    listed.iter().find(|(r, _)| *r >= want).or(listed.last()).map(|(_, e)| e.to_string())
}

/// `additionalModelRequestFields` for model `m`: only what its schema lists (a field it does not list is a 400).
fn model_fields(req: &Value, m: &KiroModel) -> Option<Value> {
    let mut f = Map::new();
    if let Some(e) = effort(req, m) {
        f.insert(m.effort_key.clone(), json!({ "effort": e }));
    }
    let has = |t: &str| m.thinking.iter().any(|x| x == t);
    match req["thinking"]["type"].as_str() {
        Some("enabled" | "adaptive") if has("adaptive") => {
            let display = if req["thinking"]["display"] == "omitted" { "omitted" } else { "summarized" };
            f.insert("thinking".into(), json!({ "type": "adaptive", "display": display }));
        }
        Some("disabled") if has("disabled") => drop(f.insert("thinking".into(), json!({ "type": "disabled" }))),
        _ => {}
    }
    if m.max_tokens {
        if let Some(n) = req["max_tokens"].as_u64() {
            let top = if m.max_output > 0 { m.max_output } else { 64_000 };
            f.insert("max_tokens".into(), json!(n.clamp(1024, top.max(1024))));
        }
    }
    (!f.is_empty()).then(|| Value::Object(f))
}

/// The payload for `model` (`meta`: what the catalog says of it; without it no model option is sent). `strict_schemas`:
/// the retry after Kiro refused a tool schema. `conversation`: the conversation id (Claude Code's session id).
pub(crate) fn build(req: &Value, model: &str, meta: Option<&KiroModel>, profile_arn: &str, conversation: &str, strict_schemas: bool) -> Built {
    let mut names = HashMap::new();
    let mut cache_left = meta.map_or(4, |m| if m.cache_points > 0 { m.cache_points } else { 4 });
    let caching = meta.is_none_or(|m| m.caching || m.cache_points > 0);
    let mut cache_point = |wanted: bool| -> Option<Value> {
        (wanted && caching && cache_left > 0).then(|| {
            cache_left -= 1;
            json!({ "type": "default" })
        })
    };

    // Tools: Claude Code's client tools (deferred ones once loaded); server tools such as web search have no schema.
    let mut tools = Vec::new();
    for t in client_tools(req).as_array().into_iter().flatten().filter(|t| t["input_schema"].is_object() || t["type"].is_null()) {
        let Some(name) = t["name"].as_str().filter(|n| !n.is_empty()) else { continue };
        let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
        let schema = object_root(if strict_schemas { strict(&schema) } else { schema });
        let description = t["description"].as_str().filter(|d| !d.trim().is_empty()).map_or_else(|| format!("Tool: {name}"), String::from);
        tools.push(json!({ "toolSpecification": { "name": short_name(name, &mut names), "description": description, "inputSchema": { "json": schema } } }));
        if let Some(cp) = cache_point(t["cache_control"].is_object()) {
            tools.push(json!({ "cachePoint": cp }));
        }
    }
    let has_tools = !tools.is_empty();

    let (system, system_cached) = system_text(req);
    let env = env_state(&system);
    let mut msgs = normalize(req, has_tools);
    // Kiro answers a user turn: an assistant prefill is not something it continues.
    let current = match msgs.last() {
        Some(m) if m.user => msgs.pop().unwrap(),
        _ => Msg { user: true, blocks: vec![json!({ "type": "text", "text": CONTINUE })], cache: false },
    };

    let mut history = Vec::new();
    if !system.is_empty() {
        let mut u = json!({ "content": system, "origin": "KIRO_CLI" });
        if let Some(cp) = cache_point(system_cached) {
            u["cachePoint"] = cp;
        }
        history.push(json!({ "userInputMessage": u }));
        history.push(json!({ "assistantResponseMessage": { "messageId": message_id(ACK, &[]), "content": ACK } }));
    }
    let answered: Vec<String> = current.blocks.iter().filter(|b| b["type"] == "tool_result").filter_map(|b| b["tool_use_id"].as_str().map(String::from)).collect();
    let last = msgs.len().checked_sub(1);
    for (i, m) in msgs.iter().enumerate() {
        if m.user {
            let (results, images) = user_parts(m, &tool_ids(i.checked_sub(1).map(|p| &msgs[p])));
            let mut content = texts(m);
            if content.is_empty() && results.is_empty() {
                content = EMPTY.into();
            }
            let mut u = json!({ "content": content, "origin": "KIRO_CLI" });
            if !results.is_empty() {
                u["userInputMessageContext"] = json!({ "toolResults": results });
            }
            if !images.is_empty() {
                u["images"] = json!(images);
            }
            if let Some(cp) = cache_point(m.cache) {
                u["cachePoint"] = cp;
            }
            history.push(json!({ "userInputMessage": u }));
        } else {
            let uses: Vec<Value> = m.blocks.iter().filter(|b| b["type"] == "tool_use").map(|b| {
                let input = if b["input"].is_object() { b["input"].clone() } else { json!({}) };
                json!({ "toolUseId": b["id"], "name": short_name(b["name"].as_str().unwrap_or(""), &mut names), "input": input })
            }).collect();
            let mut content = texts(m);
            if content.is_empty() && uses.is_empty() {
                content = EMPTY.into();
            }
            let mut a = json!({ "messageId": message_id(&content, &uses), "content": content });
            if !uses.is_empty() {
                // GPT models' encrypted reasoning must come back with the tool round it led to (and only that one).
                let in_flight = Some(i) == last && uses.iter().any(|u| answered.iter().any(|id| u["toolUseId"] == id.as_str()));
                a["toolUses"] = json!(uses);
                if in_flight {
                    if let Some(data) = m.blocks.iter().rev().filter(|b| b["type"] == "redacted_thinking").find_map(|b| b["data"].as_str()?.strip_prefix("kr:")) {
                        a["reasoningContent"] = json!({ "redactedContent": data });
                    }
                }
            }
            if let Some(cp) = cache_point(m.cache) {
                a["cachePoint"] = cp;
            }
            history.push(json!({ "assistantResponseMessage": a }));
        }
    }

    let (results, images) = user_parts(&current, &tool_ids(msgs.last()));
    let mut content = texts(&current);
    if content.is_empty() && results.is_empty() {
        content = CONTINUE.into();
    }
    let mut ctx = Map::new();
    if let Some(e) = env {
        ctx.insert("envState".into(), e);
    }
    if has_tools {
        ctx.insert("tools".into(), json!(tools));
    }
    if !results.is_empty() {
        ctx.insert("toolResults".into(), json!(results));
    }
    let mut cur = json!({ "content": content, "modelId": model, "origin": "KIRO_CLI" });
    if !ctx.is_empty() {
        cur["userInputMessageContext"] = Value::Object(ctx);
    }
    if !images.is_empty() {
        cur["images"] = json!(images);
    }
    if let Some(cp) = cache_point(current.cache) {
        cur["cachePoint"] = cp;
    }

    let mut state = json!({ "chatTriggerType": "MANUAL", "agentTaskType": "vibe", "currentMessage": { "userInputMessage": cur } });
    if !conversation.is_empty() {
        state["conversationId"] = json!(conversation);
    }
    if !history.is_empty() {
        state["history"] = json!(history);
    }
    let mut payload = json!({ "conversationState": state });
    if !profile_arn.is_empty() {
        payload["profileArn"] = json!(profile_arn);
    }
    if let Some(f) = meta.and_then(|m| model_fields(req, m)) {
        payload["additionalModelRequestFields"] = f;
    }
    Built { payload, names }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sonnet() -> KiroModel {
        KiroModel {
            id: "claude-sonnet-4.6".into(), max_input: 1_000_000, max_output: 64_000, effort_key: "output_config".into(),
            efforts: ["low", "medium", "high", "max"].map(String::from).to_vec(), thinking: vec!["adaptive".into(), "disabled".into()],
            max_tokens: true, caching: true, cache_points: 4, ..Default::default()
        }
    }

    fn turn(req: &Value) -> Value {
        build(req, "claude-sonnet-4.6", Some(&sonnet()), "arn:aws:codewhisperer:us-east-1:1:profile/P", "sess", false).payload
    }

    #[test]
    fn a_tool_round_trip_has_kiros_shape() {
        let req = json!({
            "model": "claude-sonnet-4-6", "max_tokens": 32000, "stream": true,
            "system": [{ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.9; cch=abc" },
                       { "type": "text", "text": "You are Claude Code.\n<env>\nWorking directory: D:\\Dev\\ccat\nPlatform: win32\n</env>", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "Read", "description": "Read a file", "input_schema": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] } },
                      { "type": "web_search_20250305", "name": "web_search" }],
            "messages": [
                { "role": "user", "content": "Read a.txt" },
                { "role": "assistant", "content": [{ "type": "thinking", "thinking": "hm", "signature": "kr:sig" }, { "type": "text", "text": "Reading." },
                                                   { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a.txt" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": [{ "type": "text", "text": "hello" }] }] },
                { "role": "user", "content": [{ "type": "text", "text": "<system-reminder>be brief</system-reminder>", "cache_control": { "type": "ephemeral" } }] }
            ]
        });
        let p = turn(&req);
        let st = &p["conversationState"];
        assert_eq!((st["chatTriggerType"].as_str(), st["agentTaskType"].as_str(), st["conversationId"].as_str()), (Some("MANUAL"), Some("vibe"), Some("sess")));
        let h = st["history"].as_array().unwrap();
        assert_eq!(h.len(), 4, "system pair + first user + assistant");
        let sys = h[0]["userInputMessage"]["content"].as_str().unwrap();
        assert!(sys.starts_with("You are Claude Code.") && !sys.contains("billing"), "{sys}");
        assert_eq!(h[0]["userInputMessage"]["cachePoint"], json!({ "type": "default" }));
        assert_eq!(h[3]["assistantResponseMessage"]["content"], "Reading.", "thinking never goes back");
        assert_eq!(h[3]["assistantResponseMessage"]["toolUses"], json!([{ "toolUseId": "toolu_1", "name": "Read", "input": { "path": "a.txt" } }]));
        let cur = &st["currentMessage"]["userInputMessage"];
        assert_eq!((cur["modelId"].as_str(), cur["origin"].as_str()), (Some("claude-sonnet-4.6"), Some("KIRO_CLI")));
        assert_eq!(cur["content"], "<system-reminder>be brief</system-reminder>", "the reminder after the tool result is the same turn");
        assert_eq!(cur["userInputMessageContext"]["toolResults"], json!([{ "toolUseId": "toolu_1", "status": "success", "content": [{ "text": "hello" }] }]));
        assert_eq!(cur["userInputMessageContext"]["envState"], json!({ "operatingSystem": "windows", "currentWorkingDirectory": "D:\\Dev\\ccat" }));
        let tools = cur["userInputMessageContext"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "the web search server tool is not a Kiro tool");
        assert_eq!(cur["cachePoint"], json!({ "type": "default" }));
        assert_eq!(p["profileArn"], "arn:aws:codewhisperer:us-east-1:1:profile/P");
        assert_eq!(p["additionalModelRequestFields"], json!({ "max_tokens": 32000 }), "no thinking asked: only max_tokens");
        // Deterministic: the same request is the same bytes (the prompt cache depends on it).
        assert_eq!(turn(&req).to_string(), p.to_string());
    }

    #[test]
    fn thinking_and_effort_follow_the_models_schema() {
        let base = |t: Value, e: Option<&str>| {
            let mut r = json!({ "model": "m", "max_tokens": 128000, "thinking": t, "messages": [{ "role": "user", "content": "hi" }] });
            if let Some(e) = e {
                r["output_config"] = json!({ "effort": e });
            }
            r
        };
        let f = |r: &Value, m: &KiroModel| model_fields(r, m);
        let s = sonnet();
        assert_eq!(f(&base(json!({ "type": "adaptive" }), Some("xhigh")), &s).unwrap(),
            json!({ "output_config": { "effort": "max" }, "thinking": { "type": "adaptive", "display": "summarized" }, "max_tokens": 64000 }), "xhigh is not listed: the next one up");
        assert_eq!(f(&base(json!({ "type": "enabled", "budget_tokens": 8000 }), None), &s).unwrap()["output_config"]["effort"], "medium");
        assert_eq!(f(&base(json!({ "type": "disabled" }), None), &s).unwrap()["thinking"], json!({ "type": "disabled" }));
        let gpt = KiroModel { effort_key: "reasoning".into(), efforts: ["none", "low", "medium", "high", "xhigh", "max"].map(String::from).to_vec(), ..Default::default() };
        assert_eq!(f(&base(json!({ "type": "disabled" }), Some("high")), &gpt).unwrap(), json!({ "reasoning": { "effort": "none" } }), "only the field GPT lists");
        let kimi = KiroModel { effort_key: "reasoning".into(), efforts: ["low", "high", "max"].map(String::from).to_vec(), ..Default::default() };
        assert_eq!(f(&base(Value::Null, Some("medium")), &kimi).unwrap()["reasoning"]["effort"], "high");
        assert_eq!(f(&base(json!({ "type": "adaptive" }), Some("high")), &KiroModel::default()), None, "a model with no options gets none");
    }

    #[test]
    fn without_tools_tool_blocks_become_text_and_roles_alternate() {
        let req = json!({ "messages": [
            { "role": "assistant", "content": "prefill-less start" },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "cmd": "ls" } }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "a\nb" }] }
        ] });
        let p = build(&req, "auto", None, "", "", false).payload;
        let st = &p["conversationState"];
        let h = st["history"].as_array().unwrap();
        assert_eq!(h[0]["userInputMessage"]["content"], EMPTY, "history starts with a user turn");
        let a = h[1]["assistantResponseMessage"]["content"].as_str().unwrap();
        assert!(a.contains("prefill-less start") && a.contains("[Tool: Bash (t1)]"), "{a}");
        assert!(h[1]["assistantResponseMessage"].get("toolUses").is_none());
        let cur = &st["currentMessage"]["userInputMessage"];
        assert!(cur["content"].as_str().unwrap().starts_with("[Tool Result (t1)]\na\nb"));
        assert!(cur.get("userInputMessageContext").is_none() && p.get("additionalModelRequestFields").is_none() && p.get("profileArn").is_none());
    }

    #[test]
    fn a_trailing_assistant_turn_is_continued() {
        let req = json!({ "messages": [{ "role": "user", "content": "hi" }, { "role": "assistant", "content": "Hel" }] });
        let p = build(&req, "auto", None, "", "", false).payload;
        assert_eq!(p["conversationState"]["currentMessage"]["userInputMessage"]["content"], CONTINUE);
        assert_eq!(p["conversationState"]["history"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn images_long_names_and_strict_schemas() {
        let long = format!("mcp__{}__do_it", "x".repeat(80));
        let req = json!({
            "tools": [{ "name": long, "input_schema": { "$schema": "x", "type": "object", "additionalProperties": false,
                "properties": { "n": { "anyOf": [{ "type": "null" }, { "type": "integer", "minimum": 1 }] }, "k": { "const": "a" }, "format": { "type": "string", "format": "uri" } }, "required": [] } }],
            "messages": [
                { "role": "user", "content": "go" },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": long, "input": {} }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": [
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "iVBO" } }] }] }
            ] });
        let b = build(&req, "auto", None, "", "", true);
        let cur = &b.payload["conversationState"]["currentMessage"]["userInputMessage"];
        let tool = &cur["userInputMessageContext"]["tools"][0]["toolSpecification"];
        let short = tool["name"].as_str().unwrap();
        assert!(short.len() <= 64 && b.names[short] == long, "{short}");
        assert_eq!(b.payload["conversationState"]["history"][1]["assistantResponseMessage"]["toolUses"][0]["name"], short);
        assert_eq!(tool["inputSchema"]["json"], json!({ "type": "object", "properties": { "n": { "type": "integer" }, "k": { "enum": ["a"] }, "format": { "type": "string" } } }), "a property named `format` stays, its keyword goes");
        assert_eq!(cur["images"], json!([{ "format": "png", "source": { "bytes": "iVBO" } }]));
        let r = &cur["userInputMessageContext"]["toolResults"][0];
        assert_eq!(r["status"], "error");
        assert!(r["content"][0]["text"].as_str().unwrap().contains("1 image(s)"));
    }

    #[test]
    fn gpt_reasoning_returns_only_with_its_tool_round() {
        let req = json!({ "tools": [{ "name": "Read", "input_schema": { "type": "object" } }], "messages": [
            { "role": "user", "content": "go" },
            { "role": "assistant", "content": [{ "type": "redacted_thinking", "data": "kr:QkxPQg==" }, { "type": "tool_use", "id": "t1", "name": "Read", "input": {} }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }] }
        ] });
        let p = build(&req, "gpt-5.6-sol", None, "", "", false).payload;
        assert_eq!(p["conversationState"]["history"][1]["assistantResponseMessage"]["reasoningContent"], json!({ "redactedContent": "QkxPQg==" }));
        let mut later = req.clone();
        later["messages"].as_array_mut().unwrap().extend([json!({ "role": "assistant", "content": "done" }), json!({ "role": "user", "content": "thanks" })]);
        let p = build(&later, "gpt-5.6-sol", None, "", "", false).payload;
        assert!(p["conversationState"]["history"][1]["assistantResponseMessage"].get("reasoningContent").is_none(), "a finished round is not replayed");
    }

    #[test]
    fn cache_points_stop_at_the_models_limit() {
        let m = KiroModel { caching: true, cache_points: 2, ..Default::default() };
        let cc = json!({ "type": "ephemeral" });
        let req = json!({ "system": [{ "type": "text", "text": "S", "cache_control": cc }],
            "tools": [{ "name": "A", "input_schema": { "type": "object" }, "cache_control": cc }],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "hi", "cache_control": cc }] }] });
        let p = build(&req, "x", Some(&m), "", "", false).payload;
        let s = p.to_string();
        assert_eq!(s.matches("cachePoint").count(), 2, "{s}");
        let none = KiroModel { caching: false, ..Default::default() };
        assert!(!build(&req, "x", Some(&none), "", "", false).payload.to_string().contains("cachePoint"), "a model without prompt caching gets none");
    }
}
