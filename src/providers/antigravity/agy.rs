//! The agy CLI request shape (the default; the provider's Legacy switch turns it off): agy's own system prompt
//! sections, its `<USER_REQUEST>` turns, its file and shell tools under their agy names, one declaration per tool
//! entry, uppercase schema types. Shapes are taken from captured agy 1.4.7 traffic.

use crate::proxy::sse::client_tools;
use serde_json::{json, Map, Value};
use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const TOOLS: &str = include_str!("agy_tools.json");
const SYSTEM: &str = include_str!("agy_system.txt");

pub(crate) fn shell(req: &Value) -> String {
    shell_from(&client_tools(req))
}

/// The Claude Code tool agy's `run_command` stands for: PowerShell on Windows when Claude Code has it, else Bash.
/// `""` when the request has neither.
pub(crate) fn shell_from(tools: &Value) -> String {
    let names: Vec<String> = tools.as_array().into_iter().flatten().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    let has = |n: &str| names.iter().any(|x| x == n);
    if cfg!(windows) && has("PowerShell") {
        "PowerShell".into()
    } else if has("Bash") {
        "Bash".into()
    } else {
        String::new()
    }
}

/// agy's name for a Claude Code tool, if agy has one.
fn agy_name<'a>(name: &str, shell: &str) -> Option<&'a str> {
    match name {
        "Read" => Some("read_file"),
        "Write" => Some("write_file"),
        "Edit" => Some("edit_file"),
        n if !shell.is_empty() && n == shell => Some("run_command"),
        _ => None,
    }
}

fn put(m: &mut Map<String, Value>, k: &str, v: Option<Value>) {
    if let Some(v) = v.filter(|v| !v.is_null()) {
        m.insert(k.into(), v);
    }
}

/// A Claude Code call as agy would have made it: (name, args). Unmapped tools pass through unchanged.
pub(crate) fn to_agy(name: &str, input: &Value, shell: &str) -> (String, Value) {
    let Some(to) = agy_name(name, shell) else { return (name.to_string(), input.clone()) };
    let g = |k: &str| input.get(k).cloned();
    let mut a = Map::new();
    match to {
        "read_file" => {
            let start = input["offset"].as_u64();
            put(&mut a, "Path", g("file_path"));
            put(&mut a, "StartLine", start.map(|s| json!(s)));
            put(&mut a, "EndLine", input["limit"].as_u64().map(|l| json!(start.unwrap_or(1) + l.max(1) - 1)));
        }
        "write_file" => {
            put(&mut a, "Path", g("file_path"));
            put(&mut a, "Content", g("content"));
        }
        "edit_file" => {
            put(&mut a, "Path", g("file_path"));
            put(&mut a, "Target", g("old_string"));
            put(&mut a, "Replacement", g("new_string"));
        }
        _ => {
            let bg = input["run_in_background"] == true;
            put(&mut a, "CommandLine", g("command"));
            put(&mut a, "toolSummary", Some(g("description").unwrap_or_else(|| json!("Command"))));
            put(&mut a, "WaitMsBeforeAsync", Some(json!(if bg { 500 } else { 5000 })));
            put(&mut a, "IsDaemon", bg.then(|| json!(true)));
        }
    }
    (to.to_string(), Value::Object(a))
}

/// An agy-named call back to the Claude Code tool it stands for: (name, input).
pub(crate) fn from_agy(name: &str, args: &Value, shell: &str) -> (String, Value) {
    let g = |k: &str| args.get(k).cloned();
    let mut a = Map::new();
    let to = match name {
        "read_file" => {
            let start = args["StartLine"].as_u64();
            put(&mut a, "file_path", g("Path"));
            put(&mut a, "offset", start.map(|s| json!(s)));
            put(&mut a, "limit", args["EndLine"].as_u64().map(|e| json!(e.saturating_sub(start.unwrap_or(1)) + 1)));
            "Read"
        }
        "write_file" => {
            put(&mut a, "file_path", g("Path"));
            put(&mut a, "content", g("Content"));
            "Write"
        }
        "edit_file" => {
            put(&mut a, "file_path", g("Path"));
            put(&mut a, "old_string", g("Target"));
            put(&mut a, "new_string", g("Replacement"));
            // agy's edit_file replaces every occurrence.
            a.insert("replace_all".into(), json!(true));
            "Edit"
        }
        "run_command" if !shell.is_empty() => {
            put(&mut a, "command", g("CommandLine"));
            put(&mut a, "description", g("toolSummary"));
            put(&mut a, "run_in_background", (args["IsDaemon"] == true).then(|| json!(true)));
            shell
        }
        _ => return (name.to_string(), args.clone()),
    };
    (to.to_string(), Value::Object(a))
}

/// JSON Schema types in Google's uppercase spelling (`OBJECT`, `STRING`…), as agy sends them.
fn upper(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match (k.as_str(), &x) {
                    ("type", Value::String(t)) => *x = json!(t.to_uppercase()),
                    // A property may itself be called "type": recurse into `properties` by value, not by key.
                    _ => upper(x),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(upper),
        _ => {}
    }
}

fn own_tools() -> &'static [Value] {
    static OWN: OnceLock<Vec<Value>> = OnceLock::new();
    OWN.get_or_init(|| serde_json::from_str(TOOLS).expect("embedded agy tools"))
}

/// Client tools as agy sends them: one `functionDeclarations` entry per tool, agy's own declarations for the tools
/// it has, the rest cleaned and uppercased. Server tools (web search…) have no input_schema and are skipped.
#[cfg(test)]
pub(crate) fn tools(req: &Value, shell: &str) -> Vec<Value> {
    tools_from(&client_tools(req), shell)
}

pub(crate) fn tools_from(tools: &Value, shell: &str) -> Vec<Value> {
    let own = own_tools();
    let (os, sh) = (if cfg!(windows) { "windows" } else { std::env::consts::OS }, if shell == "PowerShell" { "powershell" } else { "bash" });
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t.get("input_schema").is_some())
        .map(|t| {
            let name = t["name"].as_str().unwrap_or("");
            let d = match agy_name(name, shell).and_then(|n| own.iter().find(|d| d["name"] == n)) {
                Some(d) => {
                    let mut d = d.clone();
                    let text = d["description"].as_str().unwrap_or("").replace("{os}", os).replace("{shell}", sh);
                    d["description"] = json!(text);
                    d
                }
                None => {
                    let mut p = super::proxy::clean_schema(&t["input_schema"]);
                    upper(&mut p);
                    json!({ "name": name, "description": t["description"].as_str().unwrap_or(""), "parameters": p })
                }
            };
            json!({ "functionDeclarations": [d] })
        })
        .collect()
}

/// Minimal Antigravity system prompt for tool-less (`declared_tools: 0`) turns: omits tool/workspace instructions
/// that tempt Gemini models to emit undeclared `find_by_name` / `grep_search` / `read_file` calls.
pub(crate) fn system_no_tools() -> &'static str {
    "<identity>\nYou are Antigravity, an AI coding assistant designed by the Google Deepmind team.\nThe USER will send you requests enclosed within <USER_REQUEST> tags.\n</identity>\n<constraints>\nNo tools or function calls are declared or available for this request. Do NOT call or invoke any tools or functions (such as find_by_name, grep_search, read_file, write_file, edit_file, or run_command). Answer directly with plain text only.\n</constraints>"
}

/// The agy system prompt and plain, always-on rules in the selected workspace.
pub(crate) fn system(folder: &Path) -> String {
    let mut s = SYSTEM.to_string();
    let mut rules = String::new();
    if folder.is_absolute() {
        let home = crate::usage::dirs_home();
        let mut directories = Vec::new();
        if home.is_absolute() {
            directories.extend([home.join(".gemini"), home.join(".gemini/config")]);
        }
        let root = folder.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(folder);
        let project: Vec<_> = folder.ancestors().take_while(|dir| dir.starts_with(root)).collect();
        directories.extend(project.into_iter().rev().flat_map(|dir| [dir.to_path_buf(), dir.join(".agents")]));
        for path in directories.into_iter().flat_map(|dir| [dir.join("AGENTS.md"), dir.join("GEMINI.md"), dir.join("CLAUDE.md")]) {
            if !path.is_file() {
                continue;
            }
            let Ok(file) = std::fs::File::open(&path) else { continue };
            let mut bytes = Vec::new();
            if file.take(24_000).read_to_end(&mut bytes).is_err() {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim_start_matches('\u{feff}').trim();
            if !text.is_empty() {
                let tag = format!("RULE[{}]", path.display());
                rules.push_str(&format!("<{tag}>\n{text}\n\n</{tag}>\n"));
            }
        }
    }
    if !rules.is_empty() {
        s.push_str("<user_rules>\nThe following are user-defined rules that you MUST ALWAYS FOLLOW WITHOUT ANY EXCEPTION. These rules take precedence over any other instructions.\nReview them carefully and always take them into account when you generate responses and code:\n");
        s.push_str(&rules);
        s.push_str("</user_rules>\n");
    }
    let os = if cfg!(windows) { "windows" } else { std::env::consts::OS };
    s.push_str(&format!("<user_information>\nThe USER's OS version is {os}.\n"));
    if !folder.as_os_str().is_empty() {
        let folder = folder.display();
        s.push_str(&format!("Active Workspaces:\n- {folder}\nCommand Working Directory: {folder}\nCode relating to the user's requests should be written in the locations listed above. Avoid writing project code files to tmp, in the .gemini dir, or directly to the Desktop and similar folders unless explicitly asked.\n"));
    }
    s.push_str("</user_information>");
    s
}

/// A user turn the way agy sends one. `stamp` is when ccat first saw it, so the history stays byte-stable.
/// When Claude Code sends a post-compaction continuation summary, format it in agy's `<CONTEXT_SUMMARY>` block.
pub(crate) fn user_request(text: &str, stamp: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("This session is being continued from a previous conversation") {
        let body = rest
            .split_once("\n\n")
            .map_or(rest, |(_, b)| b)
            .trim();
        return format!(
            "<CONTEXT_SUMMARY>\nThe following is a summary of the conversation history that has been truncated to fit within the context window:\n\n{body}\n</CONTEXT_SUMMARY>\n<USER_REQUEST>\nContinue from the context summary above.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: {stamp}.\n</ADDITIONAL_METADATA>"
        );
    }
    format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: {stamp}.\n</ADDITIONAL_METADATA>")
}

fn stamp_in(cache: &mut (HashMap<u64, String>, HashMap<u64, String>), text: &str, cap: usize, make_stamp: impl FnOnce() -> String) -> String {
    let k = key(text);
    if let Some(s) = cache.0.get(&k) {
        return s.clone();
    }
    let val = cache.1.remove(&k).unwrap_or_else(make_stamp);
    if cache.0.len() >= cap {
        cache.1 = std::mem::take(&mut cache.0);
    }
    cache.0.insert(k, val.clone());
    val
}

/// When ccat first saw this user text: replayed on every later request, so the history stays byte-stable (and cached).
/// Two-generation cache prevents sudden full invalidation of active session timestamps.
pub(crate) fn stamp(text: &str) -> String {
    static SEEN: OnceLock<Mutex<(HashMap<u64, String>, HashMap<u64, String>)>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap();
    stamp_in(&mut seen, text, 5_000, local_now)
}

pub(crate) fn key(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Now as agy writes it: local time with its UTC offset, `2026-11-10T08:43:26+07:00`.
pub(crate) fn local_now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (_, h, m) = crate::usage::local(t);
    let day = crate::usage::local_day(t);
    let local_min = day * 1440 + i64::from(h) * 60 + i64::from(m);
    let utc_min = (t / 60) as i64;
    let off = local_min - utc_min;
    let (y, mo, d) = crate::usage::civil_from_days(day);
    let sign = if off < 0 { '-' } else { '+' };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{:02}{sign}{:02}:{:02}", t % 60, off.abs() / 60, off.abs() % 60)
}

/// The thinking level agy sends for a Gemini model, from its name (`gemini-3.8-flash-high` → `HIGH`).
pub(crate) fn thinking_level(model: &str) -> Option<&'static str> {
    super::split_effort_model(model).map(|(_, lvl)| match lvl {
        "minimal" => "MINIMAL",
        "low" => "LOW",
        "medium" => "MEDIUM",
        "high" => "HIGH",
        "xhigh" | "max" => "XHIGH",
        _ => "MEDIUM",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_round_trip() {
        let read = json!({ "file_path": "C:/a.txt", "offset": 10, "limit": 5 });
        let (n, a) = to_agy("Read", &read, "Bash");
        assert_eq!((n.as_str(), &a), ("read_file", &json!({ "Path": "C:/a.txt", "StartLine": 10, "EndLine": 14 })));
        assert_eq!(from_agy(&n, &a, "Bash"), ("Read".into(), read));
        let (n, a) = to_agy("Bash", &json!({ "command": "ls", "run_in_background": true }), "Bash");
        assert_eq!(a, json!({ "CommandLine": "ls", "toolSummary": "Command", "WaitMsBeforeAsync": 500, "IsDaemon": true }));
        assert_eq!(from_agy(&n, &a, "Bash").1, json!({ "command": "ls", "description": "Command", "run_in_background": true }));
        let (n, a) = to_agy("Edit", &json!({ "file_path": "f", "old_string": "x", "new_string": "y" }), "");
        assert_eq!(from_agy(&n, &a, "").1["replace_all"], true);
        assert_eq!(to_agy("Grep", &json!({ "pattern": "x" }), "Bash").0, "Grep", "unmapped tools pass through");
        assert_eq!(from_agy("run_command", &json!({}), "").0, "run_command", "no shell tool: nothing to map to");
        assert_eq!(from_agy("read_file", &json!({ "Path": "p", "EndLine": 3 }), "").1, json!({ "file_path": "p", "limit": 3 }));
    }

    #[test]
    fn declarations_are_agy_shaped() {
        let req = json!({ "tools": [
            { "name": "Read", "description": "cc read", "input_schema": { "type": "object", "properties": {} } },
            { "name": "Grep", "description": "g", "input_schema": { "type": "object", "properties": { "type": { "type": "string" }, "n": { "type": ["integer", "null"] } } } },
            { "type": "web_search_20250305", "name": "web_search" } ] });
        let t = tools(&req, "");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0]["functionDeclarations"][0]["name"], "read_file");
        assert_eq!(t[0]["functionDeclarations"][0]["parameters"]["type"], "OBJECT");
        let g = &t[1]["functionDeclarations"][0]["parameters"];
        assert_eq!(g["properties"]["type"]["type"], "STRING", "a property named type is still a schema");
        assert_eq!(g["properties"]["n"]["type"], "INTEGER");
    }

    #[test]
    fn local_time_is_iso_with_offset() {
        let s = local_now();
        assert_eq!(s.len(), 25, "{s}");
        assert!(matches!(&s[19..20], "+" | "-") && &s[22..23] == ":" && &s[10..11] == "T", "{s}");
        assert_eq!(thinking_level("gemini-3.8-flash-minimal"), Some("MINIMAL"));
        assert_eq!(thinking_level("gemini-3.8-flash-low"), Some("LOW"));
        assert_eq!(thinking_level("gemini-3.8-flash-medium"), Some("MEDIUM"));
        assert_eq!(thinking_level("gemini-3.8-flash-high"), Some("HIGH"));
        assert_eq!(thinking_level("gemini-3.8-flash-xhigh"), Some("XHIGH"));
        assert_eq!(thinking_level("gemini-3.8-flash-max"), Some("XHIGH"));
        assert_eq!(thinking_level("gemini-3.1-pro"), None);
        assert_eq!(thinking_level("claude-opus-4-6-thinking"), None);
    }

    #[test]
    fn two_generation_stamp_keeps_active_timestamps_across_rotation() {
        let mut cache = (HashMap::new(), HashMap::new());
        let s0 = stamp_in(&mut cache, "turn-0", 3, || "t0".into());
        let _s1 = stamp_in(&mut cache, "turn-1", 3, || "t1".into());
        let _s2 = stamp_in(&mut cache, "turn-2", 3, || "t2".into());
        // Adding turn-3 rotates [turn-0, turn-1, turn-2] into prev instead of clearing.
        let _s3 = stamp_in(&mut cache, "turn-3", 3, || "t3".into());
        // Active turn-0 promotes back to cur with its original timestamp!
        assert_eq!(stamp_in(&mut cache, "turn-0", 3, || "fresh".into()), s0);
    }
}
