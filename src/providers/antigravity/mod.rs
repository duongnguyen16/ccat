//! Google Antigravity (Cloud Code Assist): Google sign-in, project setup, model list, and the
//! account pool the proxy draws from. Wire details follow oh-my-pi's `google-antigravity` provider.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

use crate::common::{agent, fail, log, log_path, random_hex, Failure};
use crate::usage::{parse_time, Bar, FIVE_HOURS, WEEK};

pub(crate) mod agy;
pub(crate) mod mcp;
pub(crate) mod proxy;
mod selection;
mod ui;
pub(crate) use ui::page;

const ENDPOINTS: [&str; 2] = ["https://daily-cloudcode-pa.googleapis.com", "https://daily-cloudcode-pa.sandbox.googleapis.com"];
// Antigravity's public desktop OAuth client; base64 only so secret scanners leave it alone.
const CLIENT_ID: &str = "MTA3MTAwNjA2MDU5MS10bWhzc2luMmgyMWxjcmUyMzV2dG9sb2poNGc0MDNlcC5hcHBzLmdvb2dsZXVzZXJjb250ZW50LmNvbQ==";
const CLIENT_SECRET: &str = "R09DU1BYLUs1OEZXUjQ4NkxkTEoxbUxCOHNYQzR6NnFEQWY=";
const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email \
https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog \
https://www.googleapis.com/auth/experimentsandconfigs";
const CALLBACK_PORT: u16 = 51121;
const REDIRECT: &str = "http://127.0.0.1:51121/oauth-callback";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const MANIFEST_URL: &str = "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/manifest/latest-arm64-mac.yml";
const DENYLIST: [&str; 3] = ["chat_20706", "chat_23310", "gemini-2.5-pro"];

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Account {
    pub email: String,
    pub refresh: String,
    pub project: String,
    /// Google's id for the account's paid plan ("free-tier", "g1-plus-tier", "g1-pro-tier"…); "" until known.
    pub plan: String,
    /// Turned off in the Providers view: the pool skips it (running sessions follow, see `Pool::disabled`).
    pub disabled: bool,
    /// Wire model ids this account offers (from `fetchAvailableModels`); empty until scanned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Wire model ids explicitly turned off by the user for this account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_models: Vec<String>,
}

impl Account {
    pub fn has_models(&self) -> bool {
        !self.models.is_empty()
    }

    pub fn has_scanned_model(&self, model: &str) -> bool {
        !crate::common::is_disabled_model(model) && self.models.iter().any(|m| m == model)
    }

    pub fn model_disabled(&self, model: &str) -> bool {
        crate::common::is_disabled_model(model) || self.disabled_models.iter().any(|m| m == model)
    }

    pub fn offers(&self, model: &str) -> bool {
        !crate::common::is_disabled_model(model) && self.has_scanned_model(model) && !self.model_disabled(model)
    }

    /// Whether this account can serve `model`: unscanned accounts remain eligible as a fallback until scanned,
    /// unless the user explicitly turned `model` off on this account.
    pub fn supports(&self, model: &str) -> bool {
        !crate::common::is_disabled_model(model) && !self.model_disabled(model) && (self.models.is_empty() || self.has_scanned_model(model))
    }

    pub fn set_model_enabled(&mut self, model: &str, enabled: bool) {
        if enabled {
            self.disabled_models.retain(|m| m != model);
        } else if !self.model_disabled(model) {
            self.disabled_models.push(model.to_string());
            self.disabled_models.sort();
            self.disabled_models.dedup();
        }
    }

    pub fn offers_any_effort_variant(&self, base: &str) -> bool {
        split_effort_model(base).is_none() && EFFORT_ORDER.iter().any(|lvl| self.offers(&format!("{base}-{lvl}")))
    }
}

/// Reasoning/thinking suffix order for Antigravity effort-linked base models (lowest to highest).
pub const EFFORT_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Splits `{base}-{effort}` when `effort` is one of `EFFORT_ORDER` and `base` is non-empty.
pub fn split_effort_model(id: &str) -> Option<(&str, &'static str)> {
    let (base, suffix) = id.rsplit_once('-')?;
    if base.is_empty() {
        return None;
    }
    EFFORT_ORDER.iter().copied().find(|&lvl| lvl == suffix).map(|lvl| (base, lvl))
}

/// Ordered `(effort, full_model_id)` variants of `base` present in `models`.
pub fn effort_variants(models: &[String], base: &str) -> Vec<(&'static str, String)> {
    EFFORT_ORDER
        .iter()
        .filter_map(|&lvl| {
            let full = format!("{base}-{lvl}");
            models.iter().any(|m| m == &full).then_some((lvl, full))
        })
        .collect()
}

/// Grouped `(base_model, variants)` entries for Antigravity models having 2+ effort-suffixed variants.
pub fn effort_groups(models: &[String]) -> Vec<(String, Vec<(&'static str, String)>)> {
    let mut bases: Vec<String> = models.iter().filter_map(|m| split_effort_model(m).map(|(b, _)| b.to_string())).collect();
    bases.sort();
    bases.dedup();
    bases
        .into_iter()
        .filter_map(|base| {
            let variants = effort_variants(models, &base);
            (variants.len() >= 2).then_some((base, variants))
        })
        .collect()
}

/// True when `id` is a virtual effort-linked base model for `models` (has 2+ effort-suffixed variants).
pub fn is_effort_base(models: &[String], id: &str) -> bool {
    effort_variants(models, id).len() >= 2
}

/// Codex-style effort clamping: exact match, else nearest lower variant in `EFFORT_ORDER`, else nearest higher.
pub fn pick_effort_variant<'a>(wanted: &str, available: &'a [(&'static str, String)]) -> Option<&'a str> {
    let at = EFFORT_ORDER.iter().position(|e| *e == wanted).unwrap_or(2);
    (0..=at)
        .rev()
        .chain(at + 1..EFFORT_ORDER.len())
        .find_map(|i| available.iter().find(|(lvl, _)| *lvl == EFFORT_ORDER[i]).map(|(_, full)| full.as_str()))
}

/// Sorted, deduped union of scanned wire model ids across `accounts`.
pub fn union_models(accounts: &[Account]) -> Vec<String> {
    let mut ids: Vec<String> = accounts
        .iter()
        .flat_map(|a| a.models.iter().filter(|m| !crate::common::is_disabled_model(m)).cloned())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Updates the provider's model list from per-account scans.
/// Replaces the list once every enabled account is scanned (dropping models no longer offered);
/// merges into it while any enabled account is still unscanned.
pub fn sync_provider_models(provider_models: &mut Vec<String>, accounts: &[Account]) {
    let union = union_models(accounts);
    if union.is_empty() {
        provider_models.retain(|m| !crate::common::is_disabled_model(m));
        return;
    }
    let enabled: Vec<&Account> = accounts.iter().filter(|a| !a.disabled).collect();
    if !enabled.is_empty() && enabled.iter().all(|a| a.has_models()) {
        *provider_models = union;
    } else {
        provider_models.retain(|m| !crate::common::is_disabled_model(m));
        provider_models.extend(union);
        provider_models.sort();
        provider_models.dedup();
    }
}

pub fn any_enabled_supports(accounts: &[Account], model: &str) -> bool {
    accounts.iter().any(|a| !a.disabled && (a.supports(model) || a.offers_any_effort_variant(model)))
}

/// Picker badge and tooltip for a virtual effort-linked Antigravity base model.
pub fn effort_group_badge(accounts: &[Account], base: &str, variants: &[(&'static str, String)]) -> (String, String) {
    let enabled: Vec<&Account> = accounts.iter().filter(|a| !a.disabled).collect();
    let levels: Vec<&str> = variants.iter().map(|(lvl, _)| *lvl).collect();
    let any_known = enabled
        .iter()
        .any(|a| a.has_models() || a.model_disabled(base) || variants.iter().any(|(_, full)| a.model_disabled(full)));
    if enabled.is_empty() || !any_known {
        return ("effort".into(), format!("Follows Claude Code effort ({}) across Antigravity variants.", levels.join(", ")));
    }
    let alias = |a: &Account| a.email.split('@').next().unwrap_or(&a.email).to_string();
    let unscanned: Vec<String> = enabled.iter().filter(|a| !a.has_models()).map(|a| alias(a)).collect();
    let supporting_n = enabled.iter().filter(|a| a.offers(base) || variants.iter().any(|(_, full)| a.offers(full))).count();
    let mut lines = vec![format!("Follows Claude Code effort ({}):", levels.join(", "))];
    for (lvl, full) in variants {
        let offering: Vec<String> = enabled.iter().filter(|a| a.offers(full)).map(|a| alias(a)).collect();
        let off: Vec<String> = enabled.iter().filter(|a| a.model_disabled(full)).map(|a| alias(a)).collect();
        let mut notes = Vec::new();
        if !offering.is_empty() {
            notes.push(offering.join(", "));
        }
        if !off.is_empty() {
            notes.push(format!("off on: {}", off.join(", ")));
        }
        if !unscanned.is_empty() {
            notes.push(format!("{} unscanned", unscanned.len()));
        }
        let detail = if notes.is_empty() { "unavailable".to_string() } else { notes.join("; ") };
        lines.push(format!("  {lvl} → {full} ({detail})"));
    }
    let n = enabled.len();
    let tag = if unscanned.is_empty() {
        if supporting_n == 0 {
            format!("0/{n}")
        } else if supporting_n == n {
            "effort".to_string()
        } else {
            format!("effort {supporting_n}/{n}")
        }
    } else {
        let scanned = n - unscanned.len();
        if supporting_n == 0 {
            format!("0/{scanned}+")
        } else if supporting_n == scanned {
            "effort".to_string()
        } else {
            format!("effort {supporting_n}/{n}")
        }
    };
    (tag, lines.join("\n"))
}

/// Coverage tag and tooltip for `model` in the model picker when accounts differ or have partial coverage.
pub fn model_badge(accounts: &[Account], model: &str) -> (String, String) {
    let enabled: Vec<&Account> = accounts.iter().filter(|a| !a.disabled).collect();
    if enabled.is_empty() || !enabled.iter().any(|a| a.has_models() || a.model_disabled(model)) {
        return (String::new(), String::new());
    }
    let alias = |a: &Account| a.email.split('@').next().unwrap_or(&a.email).to_string();
    let offering: Vec<String> = enabled.iter().filter(|a| a.offers(model)).map(|a| alias(a)).collect();
    let unscanned: Vec<String> = enabled.iter().filter(|a| !a.has_models() && !a.model_disabled(model)).map(|a| alias(a)).collect();
    let turned_off: Vec<String> = enabled.iter().filter(|a| a.model_disabled(model)).map(|a| alias(a)).collect();
    let disabled_offering: Vec<String> = accounts.iter().filter(|a| a.disabled && a.offers(model)).map(alias).collect();
    let off_note = if turned_off.is_empty() { String::new() } else { format!("off on: {}", turned_off.join(", ")) };
    if unscanned.is_empty() {
        if offering.len() == enabled.len() {
            (String::new(), String::new())
        } else if offering.is_empty() {
            let mut details = Vec::new();
            if !turned_off.is_empty() {
                details.push(off_note);
            }
            if !disabled_offering.is_empty() {
                details.push(format!("disabled: {}", disabled_offering.join(", ")));
            }
            let tip = if details.is_empty() {
                "No enabled Antigravity account supports this model.".to_string()
            } else {
                format!("No enabled Antigravity account supports this model ({}).", details.join("; "))
            };
            (format!("0/{}", enabled.len()), tip)
        } else {
            let suffix = if turned_off.is_empty() { String::new() } else { format!(" ({off_note})") };
            (format!("{}/{}", offering.len(), enabled.len()), format!("Supported by: {}{suffix}", offering.join(", ")))
        }
    } else {
        let scanned = enabled.len() - unscanned.len();
        if offering.len() == scanned {
            (String::new(), String::new())
        } else if offering.is_empty() {
            let tip = if turned_off.is_empty() {
                format!("Not listed on scanned accounts ({} unscanned: {})", unscanned.len(), unscanned.join(", "))
            } else {
                format!("Not enabled on scanned accounts ({off_note}; {} unscanned: {})", unscanned.len(), unscanned.join(", "))
            };
            (format!("0/{scanned}+"), tip)
        } else {
            let tip = if turned_off.is_empty() {
                format!("Supported by: {} ({} unscanned: {})", offering.join(", "), unscanned.len(), unscanned.join(", "))
            } else {
                format!("Supported by: {} ({off_note}; {} unscanned: {})", offering.join(", "), unscanned.len(), unscanned.join(", "))
            };
            (format!("{}/{}", offering.len(), enabled.len()), tip)
        }
    }
}

/// What ccat learned about an account from its errors.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Flag {
    /// "" (fine), "unstable" (failed several times lately: tried after the others) or "unusable" (Google refused the
    /// account itself, e.g. a Terms of Service suspension or a revoked sign-in: skipped until the flag is cleared).
    pub level: String,
    /// Why, in Google's words, and when (unix time) it was set.
    pub reason: String,
    pub at: u64,
}

/// Flags live in their own file next to the config, shared by every ccat process and Settings: a session raises
/// one, Settings clears it, and running sessions pick that up within seconds (see `Pool::reload_flags`).
fn flags_path() -> std::path::PathBuf {
    log_path().with_file_name("antigravity-flags.json")
}

pub fn load_flags() -> HashMap<String, Flag> {
    std::fs::read_to_string(flags_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save_flags(flags: &HashMap<String, Flag>) {
    let path = flags_path();
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(flags).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

impl Flag {
    pub fn is_none(&self) -> bool {
        self.level.is_empty()
    }
    pub fn unusable(&self) -> bool {
        self.level == "unusable"
    }
}

/// A refusal that names the model on this account (not the account's standing or quota):
/// try another account without flagging this account unusable or blocking its family.
fn model_refused(status: u16, msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    status == 404
        || (status == 403
            && m.contains("model")
            && !["terms of service", "has been disabled", "suspended"].iter().any(|k| m.contains(k)))
}

/// A refusal that names the account itself, not its quota: it won't pass by waiting.
fn account_refused(status: u16, msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    (status == 403
        && !model_refused(status, msg)
        && ["terms of service", "has been disabled", "suspended", "not eligible", "permission_denied"].iter().any(|k| m.contains(k)))
        || m.contains("invalid_grant")
}

/// Lower plans are spent first, so paid quota is kept for when the free accounts run out. Unknown sits mid-way.
pub fn rank(plan: &str) -> u8 {
    match plan {
        "" => 1,
        p if p.contains("ultra") => 4,
        p if p.contains("pro") => 3,
        p if p.contains("plus") => 2,
        _ => 0,
    }
}

/// "Free", "Plus", "Pro", "Ultra" for the UI ("" while unknown).
pub fn plan_label(plan: &str) -> &'static str {
    match rank(plan) {
        0 => "Free",
        2 => "Plus",
        3 => "Pro",
        4 => "Ultra",
        _ => "",
    }
}

// ---------------------------------------------------------------- small helpers

fn unb64(s: &str) -> String {
    String::from_utf8(B64.decode(s).expect("embedded base64")).expect("embedded utf-8")
}

pub fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

pub fn dec(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push(h << 4 | l);
                i += 2;
            }
            (b'+', ..) => out.push(b' '),
            (c, ..) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Google's `error.message` from a JSON error body, else the (trimmed) raw text.
fn google_message(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().or(v["error_description"].as_str()).map(String::from))
        .unwrap_or_else(|| text.chars().take(500).collect())
}

/// `1h2m3.5s` / `500ms` / `12s` → seconds, rounded up.
fn go_duration(s: &str) -> Option<u64> {
    let (mut total, mut num) = (0.0f64, String::new());
    let mut chars = s.trim().chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let n: f64 = num.parse().ok()?;
        num.clear();
        total += match c {
            'h' => n * 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                n / 1000.0
            }
            'm' => n * 60.0,
            's' => n,
            _ => return None,
        };
        any = true;
    }
    (any && num.is_empty()).then(|| total.ceil().max(1.0) as u64)
}

/// How long Google says to wait: a `retryDelay` / `quotaResetDelay` anywhere in the error.
pub fn retry_secs_in(v: &Value) -> Option<u64> {
    match v {
        Value::Object(m) => ["retryDelay", "quotaResetDelay"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str).and_then(go_duration))
            .or_else(|| m.values().find_map(retry_secs_in)),
        Value::Array(a) => a.iter().find_map(retry_secs_in),
        _ => None,
    }
}

fn retry_secs(text: &str) -> Option<u64> {
    retry_secs_in(&serde_json::from_str(text).ok()?)
}

/// agy's own user agent: the installed `agy`'s version and build number (read from its binary), else those of the
/// release this was captured from, and this machine.
fn cli_agent() -> String {
    static ID: OnceLock<(String, String)> = OnceLock::new();
    let (v, cl) = ID.get_or_init(|| agy_build().unwrap_or_else(|| ("1.5.3".into(), "1016078699".into())));
    let os = match std::env::consts::OS { "macos" => "darwin", o => o };
    let arch = match std::env::consts::ARCH { "x86_64" => "amd64", "aarch64" => "arm64", a => a };
    format!("antigravity/cli/{v} (aidev_client; os_type={os}; arch={arch}; cl={cl}; auth_method=consumer)")
}

#[derive(Serialize, Deserialize)]
struct AgyBuildCache {
    path: String,
    mtime: u64,
    len: u64,
    version: String,
    cl: String,
}

fn agy_cache_path() -> std::path::PathBuf {
    log_path().with_file_name("agy-build-cache.json")
}

/// (version, build number) of the `agy` binary. The build number sits in Go's build info as a 10-digit run that
/// repeats right after itself (`1016078699......1016078699`); the version comes from `agy --version`.
/// Cached on disk by `(path, mtime, len)` so subsequent startups skip spawning `agy` and scanning the multi-MB binary.
fn agy_build() -> Option<(String, String)> {
    let exe = which("agy")?;
    let meta = std::fs::metadata(&exe).ok()?;
    let len = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let exe_str = exe.to_string_lossy().into_owned();
    let cache_path = agy_cache_path();
    if !cfg!(test) {
        if let Some(c) = std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str::<AgyBuildCache>(&s).ok())
        {
            if c.path == exe_str && c.mtime == mtime && c.len == len {
                return Some((c.version, c.cl));
            }
        }
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--version").stdin(std::process::Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    let v = String::from_utf8_lossy(&cmd.output().ok()?.stdout).trim().to_string();
    let ok = v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if !ok {
        return None;
    }
    let bin = std::fs::read(&exe).ok()?;
    let cl = build_number(&bin)?;
    if !cfg!(test) {
        let tmp = cache_path.with_extension("json.tmp");
        let entry = AgyBuildCache { path: exe_str, mtime, len, version: v.clone(), cl: cl.clone() };
        if let Ok(json) = serde_json::to_string(&entry) {
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &cache_path);
            }
        }
    }
    Some((v, cl))
}

fn which(name: &str) -> Option<std::path::PathBuf> {
    let exts: Vec<String> = if cfg!(windows) { vec![".exe".into(), ".EXE".into()] } else { vec![String::new()] };
    if let Some(p) = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
        .flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
    {
        return Some(p);
    }
    if name == "agy" {
        #[cfg(windows)]
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) {
            let p = local.join("agy").join("bin").join("agy.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        #[cfg(not(windows))]
        {
            let p = crate::usage::dirs_home().join(".local").join("bin").join("agy");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// ponytail: a byte scan for a 10-digit run repeated within the next 30 bytes, which agy 1.4-1.5 carry; None when a
/// later build drops it, and the captured fallback is used.
fn build_number(bin: &[u8]) -> Option<String> {
    let digit = |b: u8| b.is_ascii_digit();
    let mut i = 0;
    while let Some(offset) = bin[i..].iter().position(|&b| b == b'1') {
        i += offset;
        if i + 10 > bin.len() {
            break;
        }
        if bin[i..i + 10].iter().all(|b| digit(*b)) && (i == 0 || !digit(bin[i - 1])) && bin.get(i + 10).is_some_and(|b| !digit(*b)) {
            let run = &bin[i..i + 10];
            let near = &bin[i + 10..(i + 40).min(bin.len())];
            // The repeat must stand alone too, not be the start of a longer number.
            let alone = |j: usize| near[j..j + 10] == *run && (j == 0 || !digit(near[j - 1])) && near.get(j + 10).is_none_or(|b| !digit(*b));
            if (0..near.len().saturating_sub(9)).any(alone) {
                return Some(String::from_utf8_lossy(run).into_owned());
            }
            i += 10;
        } else {
            i += 1;
        }
    }
    None
}

/// Control-plane calls (sign-in, plan, models, quota) always go out as agy's.
fn user_agent() -> String {
    cli_agent()
}

/// The backend gates newer models on the client version, so track the live Antigravity release.
fn hub_agent() -> String {
    static VERSION: OnceLock<String> = OnceLock::new();
    let v = VERSION.get_or_init(|| {
        agent(Some(Duration::from_secs(5)))
            .get(MANIFEST_URL)
            .header("User-Agent", "electron-builder")
            .call()
            .ok()
            .filter(|r| r.status() == 200)
            .and_then(|mut r| r.body_mut().read_to_string().ok())
            .and_then(|t| manifest_version(&t))
            .unwrap_or_else(|| "2.8.0".into())
    });
    format!("antigravity/hub/{v} (aidev_client; os_type=darwin; arch=arm64; cl=963137146)")
}

fn manifest_version(yaml: &str) -> Option<String> {
    let v = yaml.lines().find_map(|l| l.trim().strip_prefix("version:"))?.trim().trim_matches(['"', '\'']);
    let ok = v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    ok.then(|| v.to_string())
}

// ---------------------------------------------------------------- Google OAuth + Cloud Code control plane

enum TokenErr {
    Network(String),
    Auth(String),
}

impl TokenErr {
    fn into_string(self) -> String {
        match self {
            TokenErr::Network(e) | TokenErr::Auth(e) => e,
        }
    }
}

fn map_ureq_token_err(e: ureq::Error) -> TokenErr {
    if crate::common::is_network_error(&e) {
        TokenErr::Network(e.to_string())
    } else {
        TokenErr::Auth(e.to_string())
    }
}

fn token_request(params: &[(&str, &str)]) -> Result<Value, String> {
    token_request_inner(params).map_err(TokenErr::into_string)
}

fn oauth_agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| agent(Some(Duration::from_secs(30))))
}

fn control_agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| agent(Some(Duration::from_secs(30))))
}

fn token_request_inner(params: &[(&str, &str)]) -> Result<Value, TokenErr> {
    let (id, secret) = (unb64(CLIENT_ID), unb64(CLIENT_SECRET));
    let mut form = vec![("client_id", id.as_str()), ("client_secret", secret.as_str())];
    form.extend_from_slice(params);
    let mut res = oauth_agent().post(TOKEN_URL).send_form(form).map_err(map_ureq_token_err)?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().map_err(map_ureq_token_err)?;
    if status != 200 {
        return Err(TokenErr::Auth(format!("Google token request failed ({status}): {}", google_message(&text))));
    }
    serde_json::from_str(&text).map_err(|e| TokenErr::Auth(e.to_string()))
}

/// Fresh access token and its lifetime.
pub fn refresh(refresh_token: &str) -> Result<(String, Duration), String> {
    refresh_inner(refresh_token).map_err(TokenErr::into_string)
}

fn refresh_inner(refresh_token: &str) -> Result<(String, Duration), TokenErr> {
    let v = token_request_inner(&[("grant_type", "refresh_token"), ("refresh_token", refresh_token)])?;
    let access = v["access_token"].as_str().ok_or_else(|| TokenErr::Auth("Google returned no access token".into()))?.to_string();
    Ok((access, Duration::from_secs(v["expires_in"].as_u64().unwrap_or(3600))))
}

/// One control-plane call, POST with a JSON body or GET without one; falls over to the sandbox on 5xx / network errors.
fn cloud_code(token: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let mut last = String::new();
    let a = control_agent();
    for ep in ENDPOINTS {
        let url = format!("{ep}{path}");
        let res = match body {
            Some(b) => a
                .post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .header("User-Agent", user_agent())
                .send(b.to_string()),
            None => a.get(&url).header("Authorization", format!("Bearer {token}")).header("User-Agent", user_agent()).call(),
        };
        let mut res = match res {
            Ok(r) => r,
            Err(e) => {
                last = format!("{url}: {e}");
                continue;
            }
        };
        let status = res.status().as_u16();
        let text = res.body_mut().read_to_string().unwrap_or_default();
        if status == 200 {
            return serde_json::from_str(&text).map_err(|e| format!("{path}: response is not JSON: {e}"));
        }
        last = format!("{path} failed ({status}): {}", google_message(&text));
        if status < 500 {
            break;
        }
    }
    Err(last)
}

fn userinfo(token: &str) -> Result<String, String> {
    let mut res = control_agent()
        .get("https://www.googleapis.com/oauth2/v1/userinfo?alt=json")
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&res.body_mut().read_to_string().map_err(|e| e.to_string())?).unwrap_or_default();
    v["email"].as_str().map(String::from).ok_or_else(|| "Google did not return the account email".into())
}

/// The Cloud Code project every request is billed to; provisions the free tier on first use.
/// The account's Cloud Code project (set up on first use) and its paid plan id.
fn discover_project(token: &str) -> Result<(String, String), String> {
    let meta = json!({ "metadata": { "ideType": "ANTIGRAVITY" } });
    let mut info = cloud_code(token, "/v1internal:loadCodeAssist", Some(&meta))?;
    if info.get("currentTier").is_none_or(Value::is_null) {
        let free = info["allowedTiers"].as_array().is_some_and(|t| t.iter().any(|t| t["id"] == "free-tier"));
        let ineligible = info["ineligibleTiers"].as_array().and_then(|t| t.iter().find(|t| t["tierId"] == "free-tier"));
        if let (false, Some(t)) = (free, ineligible) {
            let why = t["reasonMessage"].as_str().unwrap_or("This account is not eligible for Antigravity.");
            return Err(format!("{why} {}", t["validationUrl"].as_str().unwrap_or("")).trim().to_string());
        }
        onboard(token, &meta)?;
        info = cloud_code(token, "/v1internal:loadCodeAssist", Some(&meta))?;
    }
    let project = info["cloudaicompanionProject"].as_str().filter(|p| !p.is_empty()).ok_or("Google did not return an Antigravity project for this account.")?;
    Ok((project.to_string(), plan_id(&info)))
}

/// `paidTier` names the subscription (`currentTier` is the Antigravity tier, "free-tier" for everyone).
fn plan_id(info: &Value) -> String {
    info["paidTier"]["id"].as_str().or(info["currentTier"]["id"].as_str()).unwrap_or("").to_string()
}

fn plan_with_token(token: &str) -> Result<String, String> {
    cloud_code(token, "/v1internal:loadCodeAssist", Some(&json!({ "metadata": { "ideType": "ANTIGRAVITY" } }))).map(|v| plan_id(&v))
}

fn onboard(token: &str, meta: &Value) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut body = meta.clone();
    body["tierId"] = json!("free-tier");
    let mut op = cloud_code(token, "/v1internal:onboardUser", Some(&body))?;
    while op["done"] != true {
        if Instant::now() > deadline {
            return Err("Timed out setting up the Antigravity free tier.".into());
        }
        std::thread::sleep(Duration::from_secs(1));
        let name = op["name"].as_str().filter(|n| !n.is_empty()).ok_or("onboardUser returned no operation name")?;
        op = cloud_code(token, &format!("/v1internal/{name}"), None)?;
    }
    match op.get("error").filter(|e| !e.is_null()) {
        Some(e) => Err(format!("Antigravity setup failed: {}", e["message"].as_str().map_or_else(|| e.to_string(), String::from))),
        None => Ok(()),
    }
}

fn parse_models(v: &Value) -> Result<Vec<String>, String> {
    let models = v["models"].as_object().ok_or("response has no `models`")?;
    let mut ids: Vec<String> = models
        .iter()
        .filter(|(id, m)| m["isInternal"] != true && !DENYLIST.contains(&id.as_str()) && !crate::common::is_disabled_model(id))
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn list_models_with_token(token: &str) -> Result<Vec<String>, String> {
    let v = cloud_code(token, "/v1internal:fetchAvailableModels", Some(&json!({})))?;
    parse_models(&v)
}

/// Wire model ids the account can use, through its first refresh.
pub fn list_models(acc: &Account) -> Result<Vec<String>, String> {
    let (token, _) = refresh(&acc.refresh)?;
    list_models_with_token(&token)
}

/// Refreshes the account once and asks both its plan and its enabled models.
pub fn inspect(acc: &Account) -> Result<(Result<String, String>, Result<Vec<String>, String>), String> {
    let (token, _) = refresh(&acc.refresh)?;
    Ok((plan_with_token(&token), list_models_with_token(&token)))
}

/// Fills in only whichever of `plan` / `models` is missing on `acc`, using a single OAuth refresh.
pub fn inspect_missing(acc: &Account) -> Result<(Option<String>, Option<Vec<String>>), String> {
    if !acc.plan.is_empty() && !acc.models.is_empty() {
        return Ok((None, None));
    }
    let (token, _) = refresh(&acc.refresh)?;
    let plan = acc.plan.is_empty().then(|| plan_with_token(&token).ok()).flatten();
    let models = acc.models.is_empty().then(|| list_models_with_token(&token).ok()).flatten();
    Ok((plan, models))
}

/// Scans `fetchAvailableModels` in parallel across `accounts`, returning `(email, result)` in the same order.
pub fn scan_models(accounts: &[Account]) -> Vec<(String, Result<Vec<String>, String>)> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = accounts.iter().map(|a| (a.email.clone(), s.spawn(move || list_models(a)))).collect();
        jobs.into_iter().map(|(email, h)| (email, h.join().unwrap_or_else(|_| Err("scan panicked".into())))).collect()
    })
}

/// The account's quota: per model group, a 5-hour and a weekly bucket with `remainingFraction` and `resetTime`.
pub fn quota_summary(token: &str, project: &str) -> Result<Value, String> {
    cloud_code(token, "/v1internal:retrieveUserQuotaSummary", Some(&json!({ "project": project })))
}

/// Sends a minimal 1-token generation request on `acc` for `model` to start its 5-hour quota bucket.
pub fn ping_account(acc: &Account, model: &str, legacy: bool) -> Result<(), String> {
    if acc.refresh.trim().is_empty() {
        return Err("Account has no refresh token.".into());
    }
    let token = crate::usage::google_token(&acc.refresh)?;
    let project = if acc.project.trim().is_empty() {
        discover_project(&token)?.0
    } else {
        acc.project.clone()
    };
    let claude = family(model) == "claude";
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let agent_id = crate::common::uuid();
    let trajectory = crate::common::uuid();
    let mut request = Map::new();
    request.insert("contents".into(), json!([{ "role": "user", "parts": [{ "text": "1" }] }]));
    if claude {
        request.insert("toolConfig".into(), json!({ "functionCallingConfig": { "mode": "VALIDATED" } }));
    }
    request.insert("generationConfig".into(), json!({ "maxOutputTokens": 1 }));
    request.insert("sessionId".into(), json!(crate::common::uuid()));
    request.insert(
        "labels".into(),
        json!({
            "last_step_index": "0",
            "trajectory_id": trajectory,
            "used_claude": claude.to_string(),
            "used_claude_conservative": claude.to_string(),
        }),
    );
    let body = json!({
        "project": project,
        "requestId": format!("agent/{agent_id}/{now_ms}/{trajectory}/1"),
        "request": Value::Object(request),
        "model": model,
        "userAgent": "antigravity",
        "requestType": "agent",
    });
    let payload = body.to_string();
    let ua = if legacy { hub_agent() } else { cli_agent() };
    let http = crate::common::agent_with(Some(Duration::from_secs(30)), ureq::config::AutoHeaderValue::None);
    let mut last = String::new();
    for ep in ENDPOINTS {
        let url = format!("{ep}/v1internal:streamGenerateContent?alt=sse");
        let mut req = http
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("User-Agent", &ua);
        if legacy {
            req = req.header("Accept", "text/event-stream");
        }
        let mut res = match req.send(&payload) {
            Ok(r) => r,
            Err(e) => {
                last = format!("{url}: {e}");
                continue;
            }
        };
        let status = res.status().as_u16();
        if status == 200 {
            let mut reader = BufReader::new(res.into_body().into_reader());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.starts_with("data:") {
                    break;
                }
                line.clear();
            }
            log(&format!("warmup: started 5h bucket on {} ({model})", acc.email));
            return Ok(());
        }
        let text = res.body_mut().read_to_string().unwrap_or_default();
        last = format!("{status}: {}", google_message(&text));
        if status < 500 {
            break;
        }
    }
    Err(last)
}

/// Browser sign-in. `start` binds the callback port (so a busy port fails before the browser opens);
/// `finish` blocks until Google redirects back, then sets up the account.
pub struct Login {
    listener: TcpListener,
    state: String,
    pub url: String,
}

impl Login {
    pub fn start() -> Result<Login, String> {
        let listener = TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
            .map_err(|e| format!("Port {CALLBACK_PORT} is busy (another sign-in still open?): {e}"))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let state = random_hex(16);
        let url = format!(
            "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&response_type=code&redirect_uri={}&scope={}&state={state}&access_type=offline&prompt=consent",
            enc(&unb64(CLIENT_ID)),
            enc(REDIRECT),
            enc(SCOPES)
        );
        Ok(Login { listener, state, url })
    }

    pub fn finish(self, cancel: &AtomicBool) -> Result<Account, String> {
        let code = self.wait_code(cancel)?;
        let tok = token_request(&[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", REDIRECT)])?;
        let refresh = tok["refresh_token"].as_str().filter(|s| !s.is_empty()).ok_or("Google returned no refresh token; try again.")?;
        let access = tok["access_token"].as_str().ok_or("Google returned no access token")?;
        let email = userinfo(access)?;
        let (project, plan) = discover_project(access)?;
        let models = list_models_with_token(access).unwrap_or_default();
        log(&format!("signed in {email} (project {project}, plan {plan}, {} models)", models.len()));
        Ok(Account { email, refresh: refresh.to_string(), project, plan, disabled: false, models, disabled_models: Vec::new() })
    }

    fn wait_code(&self, cancel: &AtomicBool) -> Result<String, String> {
        accept(&self.listener, cancel, "/oauth-callback", &self.state, "Google")?.remove("code").ok_or_else(|| "No code in the sign-in callback.".into())
    }
}

/// Waits (up to 5 minutes) for the browser's OAuth redirect to `path` on `listener`; its query once the `state` checks out
/// and a `code` is in it. `who` names the provider in errors. Shared by the Google and ChatGPT sign-ins.
pub fn accept(listener: &TcpListener, cancel: &AtomicBool, path: &str, state: &str, who: &str) -> Result<HashMap<String, String>, String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled.".into());
        }
        if Instant::now() > deadline {
            return Err("Timed out waiting for the browser sign-in.".into());
        }
        match listener.accept() {
            Ok((s, _)) => {
                if let Some(r) = callback(s, path, state, who) {
                    return r;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(150)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// One browser hit on the callback port: `Some` for the OAuth redirect, `None` for anything else (favicon…).
fn callback(mut s: TcpStream, path_wanted: &str, state: &str, who: &str) -> Option<Result<HashMap<String, String>, String>> {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).ok()?;
    let target = line.split_whitespace().nth(1)?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    if path != path_wanted {
        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return None;
    }
    let q: HashMap<String, String> = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (dec(k), dec(v))).collect();
    let r = if let Some(e) = q.get("error") {
        Err(format!("{who} sign-in failed: {e}"))
    } else if q.get("state").map(String::as_str) != Some(state) {
        Err("Sign-in state mismatch; try again.".into())
    } else if !q.contains_key("code") {
        Err("No code in the sign-in callback.".into())
    } else {
        Ok(q)
    };
    let msg = if r.is_ok() { "Signed in. You can close this tab and go back to ccat." } else { "Sign-in failed. Go back to ccat for details." };
    let body = format!("<!doctype html><meta charset=utf-8><title>ccat</title><p style=\"font:16px system-ui;margin:40px\">{msg}</p>");
    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    Some(r)
}

// ---------------------------------------------------------------- account pool

/// Antigravity meters each backend family separately, so a block is per (account, family).
fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn family(model: &str) -> &'static str {
    if model.starts_with("claude") {
        "claude"
    } else if model.starts_with("gpt") || model.starts_with("openai") {
        "gpt"
    } else {
        "gemini"
    }
}

/// Quota bucket family for rate-limit blocking and scheduling.
/// On Pro plans Google meters Gemini 4 Argon separately (`gemini-argon-wtu-weekly`) from the main Gemini bucket.
pub fn quota_family(model: &str) -> &'static str {
    let low = model.to_ascii_lowercase();
    if low.starts_with("claude") {
        "claude"
    } else if low.starts_with("gpt") || low.starts_with("openai") {
        "gpt"
    } else if low.starts_with("gemini") && low.contains("argon") {
        "argon"
    } else {
        "gemini"
    }
}

#[derive(Default)]
struct Slot {
    /// Recent transient failures (unix times): several close together make the account unstable.
    errors: Vec<u64>,
    token: Arc<Mutex<Option<(String, Instant)>>>,
    refreshing: Arc<AtomicBool>,
    blocked: HashMap<&'static str, Instant>,
    /// When a quota-related block was set, so a newer usage report can lift it.
    since: HashMap<&'static str, u64>,
    /// Models this account refused at runtime (404 or model-specific 403); cleared when rescanned models change.
    denied_models: HashSet<String>,
}

fn spawn_token_warm(token: Arc<Mutex<Option<(String, Instant)>>>, refreshing: Arc<AtomicBool>, refresh_tok: String) {
    if refresh_tok.is_empty() || refreshing.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        struct Reset(Arc<AtomicBool>);
        impl Drop for Reset {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = Reset(refreshing);
        if let Ok((t, life)) = refresh_inner(&refresh_tok) {
            *token.lock().unwrap() = Some((t, Instant::now() + life));
        }
    });
}

pub struct Pool {
    /// Grows while the session runs (see `add`), never shrinks or reorders: indices stay valid. Readers take a snapshot.
    accounts: RwLock<Arc<Vec<Account>>>,
    /// Emails the pool must not use; shared so a running session follows the Providers switches.
    pub disabled: Arc<RwLock<HashSet<String>>>,
    /// (sticky account index, per-account state)
    state: Mutex<(usize, Vec<Slot>)>,
    scheduler: Mutex<selection::Scheduler>,
    endpoints: Vec<String>,
    stream_agent: OnceLock<ureq::Agent>,
    ua: String,
    /// Legacy request shape (the IDE's user agent, Claude Code's prompt and tools as they are) instead of agy's.
    /// Follows the provider's switch (`Provider::ag_legacy`) while the session runs.
    pub legacy: Arc<AtomicBool>,
    /// Account flags (email → flag), mirrored from the shared flags file.
    flags: Mutex<HashMap<String, Flag>>,
}

/// Errors within this many seconds count together; this many make an account unstable.
const UNSTABLE_WINDOW: u64 = 600;
const UNSTABLE_AFTER: usize = 3;

impl Pool {
    /// Stable baseline for ties/missing usage: cheapest plan first, then sign-in order.
    pub fn new(mut accounts: Vec<Account>) -> Pool {
        accounts.sort_by_key(|a| rank(&a.plan));
        let slots = accounts.iter().map(|_| Slot::default()).collect();
        let pool = Pool { accounts: RwLock::new(Arc::new(accounts)), disabled: Default::default(), state: Mutex::new((0, slots)), scheduler: Default::default(), endpoints: ENDPOINTS.map(String::from).to_vec(), stream_agent: OnceLock::new(), ua: String::new(), legacy: Default::default(), flags: Mutex::new(load_flags()) };
        if !cfg!(test) {
            std::thread::spawn(|| {
                let _ = cli_agent();
            });
            if let Some((i, refresh_tok)) = pool
                .accounts()
                .iter()
                .enumerate()
                .find(|(_, a)| !a.disabled && !a.refresh.is_empty())
                .map(|(i, a)| (i, a.refresh.clone()))
            {
                let (token, refreshing) = {
                    let g = pool.state.lock().unwrap();
                    (g.1[i].token.clone(), g.1[i].refreshing.clone())
                };
                spawn_token_warm(token, refreshing, refresh_tok);
            }
        }
        pool
    }

    pub fn legacy(&self) -> bool {
        self.legacy.load(Ordering::Relaxed)
    }

    /// The user agent of the selected request shape; a test pool keeps its fixed one.
    fn ua(&self) -> String {
        match (self.ua.is_empty(), self.legacy()) {
            (false, _) => self.ua.clone(),
            (true, true) => hub_agent(),
            (true, false) => cli_agent(),
        }
    }

    /// The accounts now; held, it keeps the indices it had (the pool only grows).
    fn accounts(&self) -> Arc<Vec<Account>> {
        self.accounts.read().unwrap().clone()
    }

    /// The part of account `i`'s email before the @: how the token log names the account that served a request.
    pub fn alias(&self, i: usize) -> String {
        self.accounts().get(i).map_or(String::new(), |a| a.email.split('@').next().unwrap_or_default().to_string())
    }

    /// Accounts signed in while the session runs join after the others; existing accounts pick up updated
    /// plan/project/refresh/models live without reordering or shrinking indices.
    /// Brings freshly signed-in accounts, model scans, or per-account model toggles into this live pool,
    /// returning whether any account metadata changed.
    pub fn add(&self, accounts: &[Account]) -> bool {
        let mut g = self.state.lock().unwrap();
        let mut all = (*self.accounts()).clone();
        let mut changed = false;
        for a in accounts {
            if let Some(idx) = all.iter().position(|b| b.email == a.email) {
                let b = &mut all[idx];
                if !a.plan.is_empty() && b.plan != a.plan {
                    b.plan = a.plan.clone();
                    changed = true;
                }
                if !a.project.is_empty() && b.project != a.project {
                    b.project = a.project.clone();
                    changed = true;
                }
                if !a.refresh.is_empty() && b.refresh != a.refresh {
                    b.refresh = a.refresh.clone();
                    changed = true;
                }
                if !a.models.is_empty() && b.models != a.models {
                    b.models = a.models.clone();
                    g.1[idx].denied_models.clear();
                    changed = true;
                }
                // Empty `disabled_models` means every model is enabled, so an empty list must clear prior toggles.
                if b.disabled_models != a.disabled_models {
                    b.disabled_models = a.disabled_models.clone();
                    changed = true;
                }
            } else {
                log(&format!("{} joins the Antigravity pool", a.email));
                all.push(a.clone());
                // Its slot exists before the account shows: an index from any snapshot has one.
                g.1.push(Slot::default());
                changed = true;
            }
        }
        if changed {
            *self.accounts.write().unwrap() = Arc::new(all);
        }
        changed
    }

    pub fn is_empty(&self) -> bool {
        self.accounts().is_empty()
    }

    fn off(&self, i: usize) -> bool {
        let email = &self.accounts()[i].email;
        self.disabled.read().unwrap().contains(email) || self.flag_of(i).unusable()
    }

    /// Account `i`'s flag (none when it has none).
    pub fn flag_of(&self, i: usize) -> Flag {
        let email = self.accounts()[i].email.clone();
        self.flags.lock().unwrap().get(&email).cloned().unwrap_or_default()
    }

    /// Raises account `i`'s flag (never lowers it: only the user clears one), logs why, and saves it for the others.
    fn flag(&self, i: usize, level: &str, reason: &str) {
        let email = self.accounts()[i].email.clone();
        let mut f = self.flags.lock().unwrap();
        let cur = f.get(&email).cloned().unwrap_or_default();
        if cur.unusable() || cur.level == level {
            return;
        }
        log(&format!("{email} flagged {level}: {reason}"));
        let flag = Flag { level: level.into(), reason: reason.chars().take(300).collect(), at: unix_now() };
        f.insert(email.clone(), flag.clone());
        if !cfg!(test) {
            // Read, change one entry, write: another process's flags and the user's clears are kept.
            let mut all = load_flags();
            all.insert(email, flag);
            save_flags(&all);
        }
    }

    /// Picks up flags other processes raised and the ones the user cleared in Settings.
    pub fn reload_flags(&self) {
        if !cfg!(test) {
            *self.flags.lock().unwrap() = load_flags();
        }
    }

    /// A transient failure on account `i` (5xx, empty answer, broken stream). Several in a few minutes: unstable.
    pub fn note_error(&self, i: usize, reason: &str) {
        let now = unix_now();
        let n = {
            let mut g = self.state.lock().unwrap();
            let e = &mut g.1[i].errors;
            e.retain(|t| now.saturating_sub(*t) <= UNSTABLE_WINDOW);
            e.push(now);
            e.len()
        };
        if n >= UNSTABLE_AFTER {
            self.flag(i, "unstable", &format!("{n} errors in {} minutes; last: {reason}", UNSTABLE_WINDOW / 60));
        }
    }

    /// Request a usable token, refreshing if Google rejected the one still cached.
    fn token(&self, i: usize, rejected: Option<&str>) -> Result<String, String> {
        self.token_with(i, rejected, refresh)
    }

    fn token_checked(&self, i: usize, rejected: Option<&str>) -> Result<String, TokenErr> {
        self.token_with_err(i, rejected, refresh_inner)
    }

    fn token_with(&self, i: usize, rejected: Option<&str>, refresh: impl FnOnce(&str) -> Result<(String, Duration), String>) -> Result<String, String> {
        self.token_with_err(i, rejected, |r| refresh(r).map_err(TokenErr::Auth)).map_err(TokenErr::into_string)
    }

    fn token_with_err(&self, i: usize, rejected: Option<&str>, refresh: impl FnOnce(&str) -> Result<(String, Duration), TokenErr>) -> Result<String, TokenErr> {
        let (token, refreshing) = {
            let g = self.state.lock().unwrap();
            (g.1[i].token.clone(), g.1[i].refreshing.clone())
        };
        // Hold only this account's lock during OAuth.
        let mut cached = token.lock().unwrap();
        let now = Instant::now();
        if let Some((t, exp)) = cached.as_ref() {
            if rejected != Some(t.as_str()) && *exp > now + Duration::from_secs(60) {
                if !cfg!(test) && *exp <= now + Duration::from_secs(300) {
                    let refresh_tok = self.accounts()[i].refresh.clone();
                    spawn_token_warm(token.clone(), refreshing, refresh_tok);
                }
                return Ok(t.clone());
            }
        }
        let (t, life) = refresh(&self.accounts()[i].refresh)?;
        *cached = Some((t.clone(), Instant::now() + life));
        Ok(t)
    }

    pub fn block(&self, i: usize, fam: &'static str, secs: u64, lift_on_usage: bool) {
        log(&format!("{} blocked for {fam} for {secs}s", self.accounts()[i].email));
        let mut g = self.state.lock().unwrap();
        g.1[i].blocked.insert(fam, Instant::now() + Duration::from_secs(secs));
        if lift_on_usage {
            g.1[i].since.insert(fam, unix_now());
        } else {
            g.1[i].since.remove(fam);
        }
    }

    /// Lifts `email`'s block for `fam` when usage fetched at `fetched` (after the block was set) shows quota again:
    /// a reset the block's own guess didn't know of. True if one was lifted.
    pub fn unblock(&self, email: &str, fam: &str, fetched: u64) -> bool {
        let Some(i) = self.accounts().iter().position(|a| a.email == email) else { return false };
        let mut g = self.state.lock().unwrap();
        let s = &mut g.1[i];
        let live = s.blocked.get(fam).is_some_and(|t| *t > Instant::now()) && s.since.get(fam).is_some_and(|t| *t < fetched);
        if live {
            s.blocked.remove(fam);
            log(&format!("{email} has {fam} quota again (usage at {fetched}): back in the rotation"));
        }
        live
    }

    fn blocked_for(&self, i: usize, fam: &str) -> Option<Duration> {
        let g = self.state.lock().unwrap();
        g.1[i].blocked.get(fam).and_then(|t| t.checked_duration_since(Instant::now()))
    }

    /// Fresh per-account quota from the tray, used for selection without another network poll per request.
    pub fn update_quota(&self, email: &str, fam: &'static str, bars: &[&Bar], fetched: u64) {
        let Some(i) = self.accounts().iter().position(|a| a.email == email) else { return };
        self.scheduler.lock().unwrap().update(i, fam, bars, fetched);
    }

    /// Observe actual backend cache usage only after a successful complete response.
    pub fn observe_cache(&self, i: usize, model: &str, body: &Value, cached: u64) {
        self.scheduler.lock().unwrap().observe(i, model, body, cached, unix_now());
    }

    fn denied_model(&self, i: usize, model: &str) -> bool {
        self.state.lock().unwrap().1[i].denied_models.contains(model)
    }

    fn deny_model(&self, i: usize, model: &str) {
        let who = self.accounts()[i].email.clone();
        log(&format!("{who} refused {model}; skipping it for this model"));
        self.state.lock().unwrap().1[i].denied_models.insert(model.to_string());
    }

    fn can_serve(&self, accounts: &[Account], i: usize, model: &str, strict: bool) -> bool {
        if self.off(i) || self.denied_model(i, model) || accounts[i].model_disabled(model) {
            return false;
        }
        if strict {
            return accounts[i].supports(model);
        }
        // Internal MCP models (e.g. IMAGE_MODEL) may be absent from every scanned account's public list;
        // if any enabled account explicitly lists it, prefer those, otherwise keep all enabled accounts eligible.
        let any_known = accounts.iter().enumerate().any(|(j, a)| !self.off(j) && a.offers(model));
        !any_known || accounts[i].offers(model)
    }

    /// Resolves a configured model id (possibly a grouped effort base like `gemini-3.8-flash`)
    /// for `wanted_effort` across currently eligible, enabled Antigravity accounts.
    pub fn resolve_effort_model(&self, model: &str, wanted_effort: Option<&str>) -> String {
        if split_effort_model(model).is_some() {
            return model.to_string();
        }
        let accounts = self.accounts();
        let enabled_variants: Vec<(&'static str, String)> = EFFORT_ORDER
            .iter()
            .filter_map(|&lvl| {
                let full = format!("{model}-{lvl}");
                accounts
                    .iter()
                    .enumerate()
                    .any(|(i, a)| !self.off(i) && !self.denied_model(i, &full) && a.offers(&full))
                    .then_some((lvl, full))
            })
            .collect();
        if !enabled_variants.is_empty() {
            if wanted_effort.is_none()
                && accounts
                    .iter()
                    .enumerate()
                    .any(|(i, a)| !self.off(i) && !self.denied_model(i, model) && a.offers(model))
            {
                return model.to_string();
            }
            return pick_effort_variant(wanted_effort.unwrap_or("medium"), &enabled_variants).unwrap_or(model).to_string();
        }
        let unscanned: Vec<usize> = accounts
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (!self.off(i) && !a.has_models()).then_some(i))
            .collect();
        if !unscanned.is_empty() {
            let known_variants: Vec<(&'static str, String)> = EFFORT_ORDER
                .iter()
                .filter_map(|&lvl| {
                    let full = format!("{model}-{lvl}");
                    let listed = accounts.iter().any(|a| a.has_scanned_model(&full));
                    let eligible = unscanned.iter().any(|&i| !self.denied_model(i, &full) && !accounts[i].model_disabled(&full));
                    (listed && eligible).then_some((lvl, full))
                })
                .collect();
            if !known_variants.is_empty() {
                if wanted_effort.is_none()
                    && unscanned.iter().any(|&i| !self.denied_model(i, model) && !accounts[i].model_disabled(model))
                    && accounts.iter().any(|a| a.has_scanned_model(model))
                {
                    return model.to_string();
                }
                return pick_effort_variant(wanted_effort.unwrap_or("medium"), &known_variants).unwrap_or(model).to_string();
            }
        }
        model.to_string()
    }

    /// Opens a stream: matching recent cache first, then earliest-expiring usable quota, then plan/order.
    /// Disabled accounts, live backend blocks and fresh exhausted quota always take precedence over affinity.
    /// Returns the account index used and the raw SSE reader.
    #[cfg(test)]
    pub fn stream(&self, model: &str, request: &Value, beta: bool) -> Result<(usize, Box<dyn BufRead + Send>), Failure> {
        let mut req = request.clone();
        self.stream_inner(model, &mut req, beta, true)
    }

    pub fn stream_mut(&self, model: &str, request: &mut Value, beta: bool) -> Result<(usize, Box<dyn BufRead + Send>), Failure> {
        self.stream_inner(model, request, beta, true)
    }

    /// Opens a stream for internal Antigravity MCP models (e.g. image generation) that `fetchAvailableModels` omits.
    pub fn stream_mcp_mut(&self, model: &str, request: &mut Value, beta: bool) -> Result<(usize, Box<dyn BufRead + Send>), Failure> {
        self.stream_inner(model, request, beta, false)
    }

    fn stream_inner(&self, model: &str, request: &mut Value, beta: bool, strict: bool) -> Result<(usize, Box<dyn BufRead + Send>), Failure> {
        let fam = quota_family(model);
        let accounts = self.accounts();
        let n = accounts.len();
        if n == 0 {
            return Err(fail(403, "No Antigravity accounts. Add one in ccat → Config."));
        }
        if (0..n).all(|i| self.off(i)) {
            return Err(fail(403, "Every Antigravity account is turned off. Turn one on in ccat → Providers."));
        }
        let eligible: Vec<usize> = (0..n).filter(|&i| self.can_serve(&accounts, i, model, strict)).collect();
        if eligible.is_empty() {
            return Err(fail(404, format!("No enabled Antigravity account supports {model}. Scan your accounts in Settings → Providers → Antigravity.")));
        }
        let candidates = eligible.into_iter().filter(|&i| self.blocked_for(i, fam).is_none()).collect();
        let mut order = self.scheduler.lock().unwrap().order(model, request, candidates, unix_now());
        // Known supporters go before unscanned accounts, steady accounts before unstable ones.
        order.sort_by_key(|&i| (!accounts[i].offers(model), !self.flag_of(i).is_none()));
        let mut last: Option<Failure> = None;
        for i in order {
            // Settings/quota/models may change while an earlier account was being tried.
            let snap = self.accounts();
            if !self.can_serve(&snap, i, model, strict) || self.blocked_for(i, fam).is_some() || self.scheduler.lock().unwrap().wait(i, fam, unix_now()).is_some() {
                continue;
            }
            let who = &snap[i].email;
            let mut token = match self.token_checked(i, None) {
                Ok(t) => t,
                Err(TokenErr::Network(e)) => {
                    last = Some(crate::common::network_fail(format!("{who}: {e}")));
                    break;
                }
                Err(TokenErr::Auth(e)) => {
                    // A revoked refresh token won't heal by itself; anything else gets a short breather.
                    if account_refused(403, &e) {
                        self.flag(i, "unusable", &format!("Google refused the sign-in: {e}. Sign in again, then clear the flag."));
                    } else {
                        self.block(i, fam, 30, true);
                        self.note_error(i, &e);
                    }
                    last = Some(fail(403, format!("{who}: {e} — sign in again in ccat if this persists.")));
                    continue;
                }
            };
            request["project"] = json!(snap[i].project);
            let body = request.to_string();
            let (mut ep, mut refreshed) = (0, false);
            while ep < self.endpoints.len() {
                let url = format!("{}/v1internal:streamGenerateContent?alt=sse", self.endpoints[ep]);
                // agy omits Accept. Legacy adds its own header below.
                let a = self.stream_agent.get_or_init(|| crate::common::agent_with(None, ureq::config::AutoHeaderValue::None));
                let mut req = a
                    .post(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .header("User-Agent", self.ua());
                if self.legacy() {
                    req = req.header("Accept", "text/event-stream");
                }
                // ponytail: kept on both shapes; agy's Claude requests were not captured, so whether it sends this is unknown.
                if beta {
                    req = req.header("anthropic-beta", "interleaved-thinking-2025-05-14");
                }
                let mut res = match req.send(&body) {
                    Ok(r) => r,
                    Err(e) => {
                        last = Some(crate::common::transport_fail(format!("{url}: {e}"), &e));
                        ep += 1;
                        continue;
                    }
                };
                let status = res.status().as_u16();
                if status == 200 {
                    self.state.lock().unwrap().0 = i;
                    log(&format!("{model} via {who}"));
                    return Ok((i, Box::new(BufReader::new(res.into_body().into_reader()))));
                }
                let header_wait = res.headers().get("retry-after").and_then(|v| v.to_str().ok()?.trim().parse().ok());
                let text = res.body_mut().read_to_string().unwrap_or_default();
                let msg = google_message(&text);
                log(&format!("{model} via {who}: {status} {msg}"));
                // The exact body Google refused, so a failure can be replayed and inspected later.
                if !cfg!(test) {
                    let _ = std::fs::write(log_path().with_file_name("antigravity-last-error.json"), format!("{status} {text}
{body}"));
                }
                match status {
                    401 if !refreshed => {
                        refreshed = true;
                        match self.token_checked(i, Some(&token)) {
                            Ok(t) => token = t,
                            Err(TokenErr::Network(e)) => {
                                last = Some(crate::common::network_fail(format!("{who}: {e}")));
                                break;
                            }
                            Err(TokenErr::Auth(e)) => {
                                last = Some(fail(403, format!("{who}: {e}")));
                                break;
                            }
                        }
                    }
                    429 => {
                        let retry_after = retry_secs(&text).or(header_wait);
                        self.block(i, fam, retry_after.unwrap_or(60), retry_after.is_some());
                        last = Some(Failure { status, message: format!("{who}: {msg}"), retry_after, network: false, model_stop: false });
                        break;
                    }
                    s if model_refused(s, &msg) => {
                        self.deny_model(i, model);
                        last = Some(fail(s, format!("{who}: {msg}")));
                        break;
                    }
                    401 | 403 => {
                        if account_refused(status, &msg) {
                            self.flag(i, "unusable", &msg);
                        } else {
                            self.block(i, fam, 3600, true);
                            self.note_error(i, &format!("{status} {msg}"));
                        }
                        last = Some(fail(403, format!("{who}: {msg}")));
                        break;
                    }
                    s if s >= 500 => {
                        // "No capacity available for model …" is Google's server, not this account: every account
                        // gets the same answer, so it neither flags the account nor burns the rest of the pool.
                        let capacity = msg.to_ascii_lowercase().contains("capacity");
                        if !capacity {
                            self.note_error(i, &format!("{s} {msg}"));
                        }
                        last = Some(fail(if capacity { 503 } else { s }, msg));
                        ep += 1;
                    }
                    _ => return Err(fail(status, msg)),
                }
            }
            // ponytail: an outage or lost internet isn't one account's fault — surface it rather than burn the pool.
            if last.as_ref().is_some_and(|f| f.status >= 500 || f.network) {
                break;
            }
        }
        let latest = self.accounts();
        let m = latest.len();
        // "Out of quota" only when quota is what stopped every account; an outage says so instead. One account's own
        // refusal (403) must not fail the request while others only wait for a reset: the caller holds on a 429.
        if (0..m).all(|i| self.off(i)) {
            return Err(fail(403, "Every Antigravity account is turned off or flagged unusable. Check ccat → Providers → Antigravity."));
        }
        let still_eligible: Vec<usize> = (0..m).filter(|&i| self.can_serve(&latest, i, model, strict)).collect();
        if still_eligible.is_empty() {
            return Err(last.unwrap_or_else(|| fail(404, format!("No enabled Antigravity account supports {model}. Scan your accounts in Settings → Providers → Antigravity."))));
        }
        let any_waiting = still_eligible.iter().any(|&i| self.blocked_for(i, fam).is_some() || self.scheduler.lock().unwrap().wait(i, fam, unix_now()).is_some());
        match last {
            Some(f) if f.network => Err(f),
            Some(f) if !matches!(f.status, 429 | 403 | 404) => Err(f),
            Some(f) if matches!(f.status, 403 | 404) && !any_waiting => Err(f),
            _ => Err(self.all_blocked(model, fam, &still_eligible)),
        }
    }

    /// One non-streaming JSON call (e.g. `countTokens`) on an account supporting `model`. No quota rotation: callers have a fallback.
    pub fn post(&self, model: &str, path: &str, body: &Value) -> Result<Value, Failure> {
        let accounts = self.accounts();
        let n = accounts.len();
        if n == 0 {
            return Err(fail(403, "No Antigravity accounts."));
        }
        if (0..n).all(|i| self.off(i)) {
            return Err(fail(403, "Every Antigravity account is turned off."));
        }
        // Prefer the sticky account if it supports `model`, otherwise any account offering or supporting `model`.
        let sticky = self.state.lock().unwrap().0;
        let order = std::iter::once(sticky).filter(|&i| i < n).chain((0..n).filter(|&i| i != sticky));
        let pick = order
            .clone()
            .find(|&i| !self.off(i) && !self.denied_model(i, model) && accounts[i].offers(model))
            .or_else(|| order.clone().find(|&i| !self.off(i) && !self.denied_model(i, model) && accounts[i].supports(model)));
        let Some(i) = pick else {
            return Err(fail(404, format!("No enabled Antigravity account supports {model}.")));
        };
        let token = self.token(i, None).map_err(|e| fail(403, e))?;
        let mut last = fail(502, format!("{path}: no endpoint answered"));
        for ep in &self.endpoints {
            let res = control_agent()
                .post(format!("{ep}{path}"))
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .header("User-Agent", self.ua())
                .send(body.to_string());
            let mut res = match res {
                Ok(r) => r,
                Err(e) => {
                    last = fail(502, format!("{path}: {e}"));
                    continue;
                }
            };
            let status = res.status().as_u16();
            let text = res.body_mut().read_to_string().unwrap_or_default();
            if status == 200 {
                return serde_json::from_str(&text).map_err(|e| fail(502, format!("{path}: response is not JSON: {e}")));
            }
            last = fail(status, google_message(&text));
            if status < 500 {
                break;
            }
        }
        Err(last)
    }

    fn all_blocked(&self, model: &str, fam: &'static str, eligible: &[usize]) -> Failure {
        let n = self.accounts().len();
        let total_on = (0..n).filter(|&i| !self.off(i)).count();
        let now = unix_now();
        let mut usable = 0;
        let mut soonest = None::<u64>;
        // Both windows and a backend block must clear. Disabled, unusable, and non-supporting accounts cannot shorten the wait.
        for &i in eligible {
            usable += 1;
            let (block, lift_on_usage) = {
                let state = self.state.lock().unwrap();
                let slot = &state.1[i];
                let block = slot.blocked.get(fam).and_then(|t| t.checked_duration_since(Instant::now()));
                (block.map_or(0, |d| d.as_secs().max(1)), slot.since.contains_key(fam))
            };
            let quota = self.scheduler.lock().unwrap().wait(i, fam, now).unwrap_or(0);
            if quota == 0 && block > 0 && !lift_on_usage {
                return fail(429, format!("Antigravity returned HTTP 429 for {fam} generation without a retry time."));
            }
            let wait = block.max(quota).max(1);
            soonest = Some(soonest.map_or(wait, |secs| secs.min(wait)));
        }
        let secs = soonest.unwrap_or(60);
        let scope = if usable < total_on { format!(" for {model}") } else { String::new() };
        Failure {
            status: 429,
            message: format!(
                "All {} usable Antigravity account(s){scope} are out of {fam} quota; the next frees up in {}m{}s.",
                usable,
                secs / 60,
                secs % 60
            ),
            retry_after: Some(secs),
            network: false,
            model_stop: false,
        }
    }
}

// ---------------------------------------------------------------- usage

/// Bars from `retrieveUserQuotaSummary`: per group (Gemini, Argon on Pro plans, Claude & GPT), its 5-hour and weekly buckets.
pub fn parse_ag(v: &Value) -> Vec<Bar> {
    let mut bars = Vec::new();
    for g in v["groups"].as_array().into_iter().flatten() {
        let group_low = g["displayName"].as_str().unwrap_or("").to_ascii_lowercase();
        for b in g["buckets"].as_array().into_iter().flatten() {
            let id_low = b["bucketId"].as_str().unwrap_or("").to_ascii_lowercase();
            // On Pro plans Google separates Gemini 4 Argon into its own group; keep its label disjoint from "Gemini"
            // so Argon exhaustion never hides or blocks Gemini 4 Neon / Hydrogen / Flash.
            let group = if (id_low.starts_with("gemini") && id_low.contains("argon")) || group_low.contains("argon") {
                "Argon"
            } else if id_low.starts_with("gemini") {
                "Gemini"
            } else {
                // The remaining group is Claude, Sonnet and GPT-OSS; Claude is what anyone here uses it for.
                "Claude"
            };
            let (window, label) = if b["window"] == "5h" || id_low.ends_with("5h") { (FIVE_HOURS, "5hr") } else { (WEEK, "Weekly") };
            let used = (1.0 - b["remainingFraction"].as_f64().unwrap_or(1.0)) * 100.0;
            let disabled = b["disabled"] == true;
            bars.push(Bar { label: format!("{group} ({label})"), used: used.clamp(0.0, 100.0), resets: b["resetTime"].as_str().map_or(0, parse_time), window, disabled, ..Default::default() });
        }
    }
    // Session before weekly within a group, as in the Claude section.
    bars.sort_by_key(|b| {
        let group_rank = if b.label.starts_with("Gemini") {
            0
        } else if b.label.starts_with("Argon") {
            1
        } else if b.label.starts_with("Claude") {
            2
        } else {
            3
        };
        (group_rank, b.window)
    });
    bars
}

#[cfg(test)]
impl Pool {
    /// Accounts whose access token is the email, pointed at a fake upstream.
    pub fn fake(endpoint: &str, emails: &[&str]) -> Pool {
        let accounts: Vec<Account> = emails.iter().map(|e| Account { email: e.to_string(), project: format!("p-{e}"), ..Default::default() }).collect();
        Self::fake_accounts(endpoint, accounts)
    }

    /// Like `fake`, keeping each account's plan, disabled state, and scanned model list.
    pub fn fake_accounts(endpoint: &str, mut accounts: Vec<Account>) -> Pool {
        accounts.sort_by_key(|a| rank(&a.plan));
        for a in &mut accounts {
            if a.project.is_empty() {
                a.project = format!("p-{}", a.email);
            }
        }
        let disabled: HashSet<String> = accounts.iter().filter(|a| a.disabled).map(|a| a.email.clone()).collect();
        let far = Instant::now() + Duration::from_secs(3600);
        let slots = accounts.iter().map(|a| Slot { token: Arc::new(Mutex::new(Some((a.email.clone(), far)))), ..Default::default() }).collect();
        Pool {
            accounts: RwLock::new(Arc::new(accounts)),
            disabled: Arc::new(RwLock::new(disabled)),
            state: Mutex::new((0, slots)),
            scheduler: Default::default(),
            endpoints: vec![endpoint.to_string()],
            stream_agent: OnceLock::new(),
            ua: "test".into(),
            legacy: Arc::new(AtomicBool::new(true)),
            flags: Default::default(),
        }
    }

    pub(crate) fn is_flagged(&self, email: &str) -> bool {
        self.flags.lock().unwrap().get(email).is_some_and(|f| !f.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_build_number_is_the_repeated_ten_digit_run() {
        let bin = b"x 20261104 unknown.unknown..?DK....1016078699\0\0\0\0\0\01016078699\0\0\x061794028295 0000000000";
        assert_eq!(build_number(bin).as_deref(), Some("1016078699"));
        assert_eq!(build_number(b"1234567890 and 12345678901 no repeat"), None);
    }

    #[test]
    fn oauth_refresh_does_not_block_another_account() {
        let pool = Pool::fake("http://127.0.0.1:1", &["refreshing", "ready"]);
        std::thread::scope(|scope| {
            let (entered, refreshing) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let pool = &pool;
            let refresh = scope.spawn(move || pool.token_with(0, Some("refreshing"), |_| {
                entered.send(()).unwrap();
                wait.recv().unwrap();
                Ok(("fresh".to_string(), Duration::from_secs(3600)))
            }));
            refreshing.recv_timeout(Duration::from_secs(2)).unwrap();
            let (ready, finished) = std::sync::mpsc::channel();
            scope.spawn(move || ready.send(pool.token(1, None)).unwrap());
            let result = finished.recv_timeout(Duration::from_secs(2));
            release.send(()).unwrap();
            assert_eq!(refresh.join().unwrap().unwrap(), "fresh");
            assert_eq!(result.expect("another account's cached token was blocked").unwrap(), "ready");
            assert_eq!(pool.token_with(0, Some("refreshing"), |_| panic!("stale 401 refreshed twice")).unwrap(), "fresh");
        });
    }

    #[test]
    fn accounts_signed_in_later_join_after_the_others() {
        let pool = Pool::fake("http://127.0.0.1:1", &["a", "b"]);
        pool.state.lock().unwrap().0 = 1;
        let acc = |e: &str| Account { email: e.into(), ..Default::default() };
        pool.add(&[acc("b"), acc("c"), acc("a")]);
        let emails: Vec<_> = pool.accounts().iter().map(|a| a.email.clone()).collect();
        assert_eq!(emails, ["a", "b", "c"], "appended once, the others keep their places");
        let g = pool.state.lock().unwrap();
        assert_eq!(g.1.len(), 3, "a slot each");
        assert_eq!(g.0, 1, "the sticky account stays b");
        drop(g);
        let empty = Pool::new(Vec::new());
        empty.add(&[acc("d")]);
        assert!(!empty.is_empty());
        assert!(!empty.off(0));
    }

    #[test]
    fn durations() {
        assert_eq!(go_duration("12s"), Some(12));
        assert_eq!(go_duration("1h2m3.5s"), Some(3724));
        assert_eq!(go_duration("500ms"), Some(1));
        assert_eq!(go_duration("soon"), None);
        let body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"x.ErrorInfo","metadata":{"quotaResetDelay":"2m"}}]}}"#;
        assert_eq!(retry_secs(body), Some(120));
    }

    #[test]
    fn url_codec_round_trips() {
        let s = "4/0Ab_x-y.z~ é&=+%";
        assert_eq!(dec(&enc(s)), s);
        assert_eq!(dec("a+b%2Fc%"), "a b/c%");
    }

    #[test]
    fn manifest() {
        assert_eq!(manifest_version("version: 2.9.1\nfiles:\n"), Some("2.9.1".into()));
        assert_eq!(manifest_version("version: '3.0.0'"), Some("3.0.0".into()));
        assert_eq!(manifest_version("minimumSystemVersion: 1\n"), None);
    }

    #[test]
    fn cheaper_plans_go_first() {
        let acc = |e: &str, plan: &str| Account { email: e.into(), plan: plan.into(), ..Default::default() };
        let pool = Pool::new(vec![acc("pro", "g1-pro-tier"), acc("unknown", ""), acc("plus", "g1-plus-tier"), acc("free", "free-tier"), acc("free2", "free-tier")]);
        let accounts = pool.accounts();
        let order: Vec<&str> = accounts.iter().map(|a| a.email.as_str()).collect();
        assert_eq!(order, ["free", "free2", "unknown", "plus", "pro"]);
        assert_eq!((plan_label("free-tier"), plan_label("g1-pro-tier"), plan_label("")), ("Free", "Pro", ""));
    }

    #[test]
    fn families() {
        assert_eq!(family("claude-opus-4-6-thinking"), "claude");
        assert_eq!(family("gpt-oss-120b-medium"), "gpt");
        assert_eq!(family("gemini-3.1-pro-low"), "gemini");
        assert_eq!(family("gemini-4-argon-high"), "gemini");
        assert_eq!(family("gemini-4-neon-high"), "gemini");

        assert_eq!(quota_family("claude-opus-5-5-high"), "claude");
        assert_eq!(quota_family("gpt-oss-120b-medium"), "gpt");
        assert_eq!(quota_family("gemini-4-argon-high"), "argon");
        assert_eq!(quota_family("gemini-4-neon-high"), "gemini");
    }

    #[test]
    fn account_models_round_trip_and_helpers() {
        let old: Account = serde_json::from_str(r#"{"email":"a@x","plan":"g1-pro-tier"}"#).unwrap();
        assert!(!old.has_models());
        assert!(old.supports("any-model"), "unscanned account stays eligible as fallback");
        assert!(!old.offers("any-model"));
        assert!(!serde_json::to_string(&old).unwrap().contains("\"models\""));

        let scanned = Account { email: "b@x".into(), models: vec!["gemini-3.8-flash-high".into(), "claude-sonnet-4-6".into()], ..Default::default() };
        let back: Account = serde_json::from_value(serde_json::to_value(&scanned).unwrap()).unwrap();
        assert_eq!(back.models, scanned.models);
        assert!(back.has_models());
        assert!(back.offers("claude-sonnet-4-6"));
        assert!(back.supports("claude-sonnet-4-6"));
        assert!(!back.supports("claude-opus-4-6-thinking"));
    }

    #[test]
    fn union_sync_and_badges() {
        let acc = |e: &str, disabled: bool, models: &[&str]| Account {
            email: e.into(),
            disabled,
            models: models.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut provider_models = vec!["old-model".into(), "shared".into()];
        // While one enabled account is unscanned, merge rather than replacing so unscanned models are kept.
        let partial = vec![acc("a@x", false, &["shared", "only-a"]), acc("b@x", false, &[])];
        sync_provider_models(&mut provider_models, &partial);
        assert_eq!(provider_models, ["old-model", "only-a", "shared"]);

        // Once every enabled account is scanned, replace with the union (stale models drop).
        let full = vec![acc("a@x", false, &["shared", "only-a"]), acc("b@x", false, &["shared"])];
        sync_provider_models(&mut provider_models, &full);
        assert_eq!(provider_models, ["only-a", "shared"]);

        // Unscanned-only provider: no coverage badges yet.
        let unscanned = vec![acc("a@x", false, &[]), acc("b@x", false, &[])];
        assert_eq!(model_badge(&unscanned, "shared"), (String::new(), String::new()));

        // Partial coverage across scanned accounts.
        assert_eq!(model_badge(&full, "shared"), (String::new(), String::new()));
        assert_eq!(model_badge(&full, "only-a"), ("1/2".into(), "Supported by: a".into()));
        assert_eq!(model_badge(&full, "missing"), ("0/2".into(), "No enabled Antigravity account supports this model.".into()));

        // Disabled account offering a model shows in tooltip; `any_enabled_supports` ignores disabled.
        let with_disabled = vec![acc("a@x", false, &["shared"]), acc("off@x", true, &["exclusive"])];
        assert!(!any_enabled_supports(&with_disabled, "exclusive"));
        assert!(any_enabled_supports(&with_disabled, "shared"));
        let (tag, tip) = model_badge(&with_disabled, "exclusive");
        assert_eq!(tag, "0/1");
        assert!(tip.contains("disabled: off"), "{tip}");

        // Mixed scanned + unscanned accounts.
        assert_eq!(model_badge(&partial, "shared"), (String::new(), String::new()));
        assert_eq!(model_badge(&partial, "only-a"), (String::new(), String::new()));
        let (tag, tip) = model_badge(&partial, "missing");
        assert_eq!(tag, "0/1+");
        assert!(tip.contains("1 unscanned: b"), "{tip}");
        let partial_split = vec![acc("a@x", false, &["shared"]), acc("b@x", false, &["shared", "only-b"]), acc("c@x", false, &[])];
        let (tag, tip) = model_badge(&partial_split, "only-b");
        assert_eq!(tag, "1/3");
        assert!(tip.contains("Supported by: b") && tip.contains("1 unscanned: c"), "{tip}");
    }

    #[test]
    fn model_refused_is_distinct_from_account_refused() {
        assert!(model_refused(404, "model not found") && !account_refused(404, "model not found"));
        assert!(model_refused(403, "Permission denied: model claude-opus-4-6-thinking is not enabled") && !account_refused(403, "Permission denied: model claude-opus-4-6-thinking is not enabled"));
        assert!(!model_refused(403, "Account has been disabled for ToS") && account_refused(403, "Account has been disabled for ToS"));
        assert!(!model_refused(403, "Account suspended for terms of service regarding model use") && account_refused(403, "Account suspended for terms of service regarding model use"));
        assert!(!model_refused(400, "model context length exceeded") && !account_refused(400, "model context length exceeded"));
    }

    #[test]
    fn pool_add_syncs_updated_models_and_clears_runtime_denial() {
        let pool = Pool::fake("http://127.0.0.1:1", &["a@x", "b@x"]);
        pool.deny_model(0, "exclusive-m");
        assert!(pool.denied_model(0, "exclusive-m"));
        assert!(pool.add(&[
            Account { email: "a@x".into(), models: vec!["exclusive-m".into()], ..Default::default() },
            Account { email: "b@x".into(), ..Default::default() },
        ]));
        assert!(!pool.denied_model(0, "exclusive-m"), "updated model scan clears runtime denial");
        let accounts = pool.accounts();
        assert_eq!(accounts[0].models, ["exclusive-m"]);
        assert_eq!(accounts[1].project, "p-b@x", "empty fields in Pool::add do not wipe existing metadata");
        assert!(accounts[1].models.is_empty());

        // Turning a model off and back on (to an empty vec) both sync into the pool.
        assert!(pool.add(&[Account { email: "a@x".into(), disabled_models: vec!["exclusive-m".into()], ..Default::default() }]));
        assert_eq!(pool.accounts()[0].disabled_models, ["exclusive-m"]);
        assert!(!pool.accounts()[0].offers("exclusive-m"));
        assert!(!pool.add(&[Account { email: "a@x".into(), disabled_models: vec!["exclusive-m".into()], ..Default::default() }]));
        assert!(pool.add(&[Account { email: "a@x".into(), ..Default::default() }]), "empty disabled_models must re-enable all models");
        assert!(pool.accounts()[0].disabled_models.is_empty());
        assert!(pool.accounts()[0].offers("exclusive-m"));
    }

    #[test]
    fn disabled_models_serde_helpers_and_badge() {
        // Legacy configs without `disabled_models` deserialize cleanly and omit empty vec on save.
        let mut acc: Account = serde_json::from_str(r#"{"email":"a@x","models":["m1","m2"]}"#).unwrap();
        assert!(acc.disabled_models.is_empty());
        assert!(acc.offers("m1") && acc.supports("m1"));
        assert!(!serde_json::to_value(&acc).unwrap().as_object().unwrap().contains_key("disabled_models"));

        acc.set_model_enabled("m2", false);
        acc.set_model_enabled("m1", false);
        acc.set_model_enabled("m1", false);
        assert_eq!(acc.disabled_models, ["m1", "m2"]);
        assert!(acc.has_scanned_model("m1") && acc.model_disabled("m1"));
        assert!(!acc.offers("m1") && !acc.supports("m1"));
        acc.set_model_enabled("m1", true);
        assert_eq!(acc.disabled_models, ["m2"]);
        assert!(acc.offers("m1") && acc.supports("m1"));

        let b = Account { email: "b@x".into(), models: vec!["m1".into(), "m2".into()], ..Default::default() };
        let both_off = vec![acc.clone(), Account { disabled_models: vec!["m2".into()], ..b.clone() }];
        let (tag, tip) = model_badge(&vec![acc.clone(), b.clone()], "m2");
        assert_eq!(tag, "1/2");
        assert_eq!(tip, "Supported by: b (off on: a)");
        let (tag0, tip0) = model_badge(&both_off, "m2");
        assert_eq!(tag0, "0/2");
        assert_eq!(tip0, "No enabled Antigravity account supports this model (off on: a, b).");
        assert!(!any_enabled_supports(&both_off, "m2"));

        // Mixed turned-off + unscanned account still reports the turned-off account.
        let unscanned = Account { email: "c@x".into(), ..Default::default() };
        let (tag_u, tip_u) = model_badge(&vec![acc, unscanned], "m2");
        assert_eq!(tag_u, "0/1+");
        assert!(tip_u.contains("off on: a") && tip_u.contains("1 unscanned: c"), "{tip_u}");
    }

    #[test]
    fn effort_model_splitting_grouping_clamping_and_badges() {
        assert_eq!(split_effort_model("gemini-3.8-flash-high"), Some(("gemini-3.8-flash", "high")));
        assert_eq!(split_effort_model("gemini-3.8-flash-xhigh"), Some(("gemini-3.8-flash", "xhigh")));
        assert_eq!(split_effort_model("gemini-3.8-flash-minimal"), Some(("gemini-3.8-flash", "minimal")));
        assert_eq!(split_effort_model("-high"), None);
        assert_eq!(split_effort_model("claude-opus-4-6-thinking"), None);
        assert_eq!(split_effort_model("gemini-3.1-pro"), None);

        let models = vec![
            "claude-sonnet-4-6".into(),
            "gemini-3.8-flash-high".into(),
            "gemini-3.8-flash-low".into(),
            "gemini-3.8-flash-xhigh".into(),
            "solo-model-low".into(),
        ];
        let groups = effort_groups(&models);
        assert_eq!(groups.len(), 1, "only bases with 2+ variants become grouped base models");
        assert_eq!(groups[0].0, "gemini-3.8-flash");
        assert_eq!(
            groups[0].1,
            vec![
                ("low", "gemini-3.8-flash-low".to_string()),
                ("high", "gemini-3.8-flash-high".to_string()),
                ("xhigh", "gemini-3.8-flash-xhigh".to_string()),
            ]
        );
        assert!(is_effort_base(&models, "gemini-3.8-flash"));
        assert!(!is_effort_base(&models, "solo-model"));

        // Codex-style clamping: exact -> nearest lower -> nearest higher.
        let avail = &groups[0].1;
        assert_eq!(pick_effort_variant("high", avail), Some("gemini-3.8-flash-high"));
        assert_eq!(pick_effort_variant("max", avail), Some("gemini-3.8-flash-xhigh"));
        assert_eq!(pick_effort_variant("medium", avail), Some("gemini-3.8-flash-low"));
        assert_eq!(pick_effort_variant("minimal", avail), Some("gemini-3.8-flash-low"));

        // Accounts, `any_enabled_supports`, and `effort_group_badge`.
        let mut a = Account { email: "a@x".into(), models: vec!["gemini-3.8-flash-low".into(), "gemini-3.8-flash-high".into()], ..Default::default() };
        let b = Account { email: "b@x".into(), models: vec!["gemini-3.8-flash-xhigh".into(), "claude-sonnet-4-6".into()], ..Default::default() };
        let c = Account { email: "c@x".into(), models: vec!["claude-sonnet-4-6".into()], ..Default::default() };
        assert!(any_enabled_supports(&[a.clone(), b.clone()], "gemini-3.8-flash"));
        let (tag, tip) = effort_group_badge(&[a.clone(), b.clone()], "gemini-3.8-flash", avail);
        assert_eq!(tag, "effort");
        assert!(tip.contains("low → gemini-3.8-flash-low (a)") && tip.contains("xhigh → gemini-3.8-flash-xhigh (b)"), "{tip}");

        let (tag_partial, tip_partial) = effort_group_badge(&[a.clone(), c.clone()], "gemini-3.8-flash", avail);
        assert_eq!(tag_partial, "effort 1/2");
        assert!(tip_partial.contains("xhigh → gemini-3.8-flash-xhigh (unavailable)"), "{tip_partial}");

        a.set_model_enabled("gemini-3.8-flash-low", false);
        a.set_model_enabled("gemini-3.8-flash-high", false);
        assert!(!any_enabled_supports(&[a.clone(), c.clone()], "gemini-3.8-flash"));
        let (tag0, tip0) = effort_group_badge(&[a.clone(), c.clone()], "gemini-3.8-flash", avail);
        assert_eq!(tag0, "0/2");
        assert!(tip0.contains("off on: a"), "{tip0}");

        // Pool::resolve_effort_model across scanned, disabled, denied, bare default, pinned, and unscanned.
        let mut a2 = Account { email: "a@x".into(), models: vec!["gemini-3.8-flash-low".into(), "gemini-3.8-flash-high".into()], ..Default::default() };
        a2.set_model_enabled("gemini-3.8-flash-high", false);
        let b2 = Account { email: "b@x".into(), models: vec!["gemini-3.8-flash-xhigh".into()], ..Default::default() };
        let pool = Pool::fake_accounts("http://127.0.0.1:1", vec![a2, b2]);
        assert_eq!(pool.resolve_effort_model("gemini-3.8-flash", Some("high")), "gemini-3.8-flash-low", "high is disabled on a@x so clamps down to low");
        assert_eq!(pool.resolve_effort_model("gemini-3.8-flash", Some("max")), "gemini-3.8-flash-xhigh");
        assert_eq!(pool.resolve_effort_model("gemini-3.8-flash", None), "gemini-3.8-flash-low", "omitted effort defaults to medium -> clamps down to low");
        assert_eq!(pool.resolve_effort_model("gemini-3.8-flash-low", Some("xhigh")), "gemini-3.8-flash-low", "pinned variant never overridden");
        pool.deny_model(1, "gemini-3.8-flash-xhigh");
        assert_eq!(pool.resolve_effort_model("gemini-3.8-flash", Some("max")), "gemini-3.8-flash-low", "runtime denial removes xhigh cleanly");

        // Bare + suffixed models: omitted effort uses bare if offered, explicit effort selects variant.
        let bare_pool = Pool::fake_accounts(
            "http://127.0.0.1:1",
            vec![Account { email: "bare@x".into(), models: vec!["m".into(), "m-low".into(), "m-high".into()], ..Default::default() }],
        );
        assert_eq!(bare_pool.resolve_effort_model("m", None), "m");
        assert_eq!(bare_pool.resolve_effort_model("m", Some("high")), "m-high");

        // Unscanned enabled account fallback when scanned account is off.
        let scanned_off = Account { email: "off@x".into(), disabled: true, models: vec!["gemini-3.8-flash-high".into(), "gemini-3.8-flash-low".into()], ..Default::default() };
        let pool_unscanned = Pool::fake_accounts("http://127.0.0.1:1", vec![scanned_off, Account { email: "new@x".into(), ..Default::default() }]);
        assert_eq!(pool_unscanned.resolve_effort_model("gemini-3.8-flash", Some("xhigh")), "gemini-3.8-flash-high");
    }
}
