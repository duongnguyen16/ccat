//! ccat — pick a provider/folder in a small native window, then run `claude` in this terminal.
//! Overrides live only in the child process env; no Claude config file is read or written.
//! An Antigravity provider is served by an in-process proxy (see `proxy`), so ccat stays alive while claude runs.

mod common;
mod live;
mod profiles;
mod providers;
mod proxy;
mod settings;
mod usage;
mod gateway;
mod backup;
mod orchestrator;
mod warmup;

use providers::{antigravity, chatgpt, gemini_web, kiro, ollama, Provider, AG_NAME, GEMINI_WEB_NAME, GPT_NAME, KIRO_NAME, OLLAMA_NAME};
use providers::claude::fetch_claude_models;
use providers::endpoint::fetch_models;

use eframe::egui::{
    self, vec2, Align, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Key, Layout,
    RichText, Sense, Stroke, StrokeKind, TextEdit, TextStyle, Theme, ViewportCommand,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

/// (UI label, routing key, env var) for each model tier Claude Code knows.
pub const TIERS: [(&str, &str, &str); 4] = [
    ("Fable", "fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
    ("Opus", "opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
    ("Sonnet", "sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
    ("Haiku", "haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
];
/// How the official provider (Claude Code's own login, `Route::provider` "") shows in the UI.
const OFFICIAL: &str = "Claude";

/// Where one tier runs: a provider by name ("" = official Claude), its model ("" = Claude Code's own pick, official
/// only), and the Claude name Claude Code is told instead ("" = the real id). A `modelOverrides` entry sends the
/// real id, so Claude Code's catalog (context window, thinking…) applies to any model.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
struct Route {
    provider: String,
    model: String,
    claude_as: String,
    /// Where the tier's requests go, in order, when its own provider fails (down, out of quota) before anything
    /// has streamed.
    fallbacks: Vec<Fallback>,
    /// The single fallback of configs from before the chain; moved into `fallbacks` on load.
    #[serde(skip_serializing)]
    fallback: Option<Fallback>,
}

/// A tier's second choice: a provider by name ("" = official Claude) and its model.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
struct Fallback {
    provider: String,
    model: String,
}

/// User customization and pinning for a project directory shown in the launcher and Settings → Projects.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct ProjectConfig {
    pub(crate) path: String,
    /// Empty means auto-generated from the folder name.
    pub(crate) name: String,
    /// Icon key from `PROJECT_ICONS`; "" defaults to `"folder"`.
    pub(crate) icon: String,
    /// 24-bit RGB color; 0 selects a deterministic palette color from the path.
    pub(crate) color: u32,
    pub(crate) pinned: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Config {
    providers: Vec<Provider>,
    /// Fable, Opus, Sonnet, Haiku (TIERS order).
    tiers: [Route; 4],
    recents: Vec<String>,
    /// Per-project display name, icon, color, and pin state.
    projects: Vec<ProjectConfig>,
    bypass: bool,
    effort: orchestrator::Effort,
    orchestrator_enabled: bool,
    orchestrator: orchestrator::Settings,
    /// Claude model ids to spoof as, newest first; refreshed from models.dev at most every `REFRESH_SECS`.
    claude_models: Vec<String>,
    /// Latest GitHub release tag, from the same refresh.
    latest: String,
    /// Unix time of that refresh.
    checked: u64,
    /// The usage window's Antigravity view: "" = all accounts combined, else one account's email.
    usage_view: String,
    /// The applied configuration (see `profiles`): the file `tiers` came from and is kept in step with.
    profile: String,
    /// Official Claude models are not offered in the pickers (but Default is) and are skipped as fallbacks.
    claude_off: bool,
    /// The "you're using your ChatGPT plan" note: 0 before the first ChatGPT sign-in, 1 showing, 2 dismissed.
    chatgpt_note: u8,
    /// Which usage sources the popup's Usage tab shows, and which the tray dial draws.
    usage_view_mode: ViewMode,
    tray_mode: ViewMode,
    /// Usage sources top to bottom in the popup and first to last on the dial (names; see `usage::ordered`).
    source_order: Vec<String>,
    /// A routed request whose every route is at its usage limit fails at once, instead of waiting (open) until one
    /// can run. Off by default: an agent pauses at a limit rather than stopping.
    fail_on_limit: bool,
    /// Routed requests never fall back to a custom endpoint (a paid API key); a tier's own primary still runs.
    /// Off by default.
    no_paid_fallback: bool,
    /// Routed requests to third-party models get their command output (Bash/PowerShell results) cleaned (ANSI,
    /// progress redraws, repeated lines); file contents and never Claude. Off by default.
    compress_tool_results: bool,
    /// Auto-compact size (tokens) asked of Claude Code when a tier shows a non-Claude model under a Claude name, whose
    /// Claude window (often 1M) it would otherwise use. 0 = leave it to Claude Code.
    #[serde(default = "default_compact_window")]
    compact_window: u64,
    /// While usage limits are waited out, how long Claude Code waits for an answer (`API_TIMEOUT_MS`), in hours; it
    /// replaces a timeout inherited from the environment. 0 = leave the environment's (or Claude Code's 10 minutes).
    #[serde(default = "default_hold_hours")]
    hold_hours: u64,
    /// Usage: the Antigravity model group shown ("" = all), and Claude's per-model weekly bars (Fable) shown.
    ag_group: String,
    show_fable: bool,
    /// Analytics: the view last open (0 Models, 1 Overview, 2 Live); Live's range (an index into `usage::RANGES`),
    /// calls instead of tokens, grouping (0 total, 1 per model, 2 per provider) and running totals.
    analytics_view: u8,
    live_range: u8,
    #[serde(default)]
    live_calls: bool,
    #[serde(default)]
    live_metric: u8,
    live_by: u8,
    live_cumulative: bool,
    /// Kiro: show credits as "{n}/{m} credits" instead of "{n}%".
    #[serde(default)]
    kiro_credits_amount: bool,
    /// Model ids (or effort base names) for which Claude Code's effort / thinking settings are ignored.
    no_effort_models: Vec<String>,
    /// Route Claude Code via `HTTPS_PROXY` + local CA instead of overriding `ANTHROPIC_BASE_URL` (preserves Remote Control).
    https_proxy: bool,
    /// ccat's tiers served to other apps (see `gateway`).
    gateway: gateway::Gateway,
    /// Automatic 5-hour quota window scheduler (see `warmup`).
    warmup: warmup::Settings,
}

pub(crate) fn effort_disabled_set(models: &[String]) -> HashSet<String> {
    models
        .iter()
        .map(|m| common::normalize_model_key(m))
        .filter(|m| !m.is_empty())
        .collect()
}

fn default_compact_window() -> u64 { 200_000 }
fn default_hold_hours() -> u64 { 7 * 24 }

/// Show every set-up usage source, or only those the applied profile routes to.
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
enum ViewMode {
    #[default]
    All,
    Follow,
}

/// Offline fallback for `Config::claude_models`.
const CLAUDE_MODELS: [&str; 6] = ["claude-sonnet-5-5", "claude-opus-5-5", "claude-fable-5-1", "claude-opus-4-6", "claude-sonnet-4-6", "claude-haiku-4-5-20251001"];
/// models.dev (a multi-MB download) and GitHub (60 unauthenticated calls an hour) are asked at most this often,
/// so a row of ccat windows opened together costs one check, not one each.
const REFRESH_SECS: u64 = 6 * 3600;

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

const REPO_URL: &str = "https://github.com/duongnguyen16/ccat";
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Tag of the latest GitHub release, e.g. "v0.2.0" (public API, no key).
fn fetch_latest_release() -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).build().into();
    let body = agent
        .get("https://api.github.com/repos/duongnguyen16/ccat/releases/latest")
        .header("User-Agent", "ccat")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    v["tag_name"].as_str().map(String::from).ok_or_else(|| "the latest release has no tag".into())
}

/// `v1.10.0` > `1.9.3`: major.minor.patch compared as numbers; a missing or non-numeric part counts as 0.
fn is_newer(latest: &str, current: &str) -> bool {
    let parts = |s: &str| {
        let mut v: Vec<u64> = s.trim_start_matches('v').split(['.', '-', '+']).take(3).map(|x| x.parse().unwrap_or(0)).collect();
        v.resize(3, 0);
        v
    };
    parts(latest) > parts(current)
}

/// Claude models for tier `t`: its own family for spoofing (Fable rows only Fable…), every one for an official tier.
fn claude_choices(models: &[String], t: Option<usize>) -> Vec<String> {
    let all: Vec<String> = if models.is_empty() { CLAUDE_MODELS.map(String::from).to_vec() } else { models.to_vec() };
    all.into_iter().filter(|m| t.is_none_or(|t| m.contains(TIERS[t].1))).collect()
}

struct Launch {
    tiers: [Route; 4],
    providers: Vec<Provider>,
    claude_models: Vec<String>,
    claude_off: bool,
    folder: String,
    bypass: bool,
    claude_args: Vec<String>,
    fail_on_limit: bool,
    no_paid_fallback: bool,
    compress_tool_results: bool,
    compact_window: u64,
    hold_hours: u64,
    no_effort_models: Vec<String>,
    https_proxy: bool,
}

/// Whether a launch goes through ccat's local proxy: anything but every tier on Claude with no fallback. Plain
/// `claude` talks to Anthropic directly; a routed session can switch models and fall back while it runs.
fn routed(tiers: &[Route; 4]) -> bool {
    tiers.iter().any(|r| !r.provider.is_empty() || !r.fallbacks.is_empty())
}

/// Per tier: the model name Claude Code is told (its env var; "" = unset), and `modelOverrides` (Claude name →
/// the id it sends instead). Routed, a non-Claude id carries its tier (`gemini-x@sonnet`), so every tier sends a name
/// of its own and can be switched to another model while the session runs; the proxy swaps in the real one.
/// A Claude name already standing for another id is skipped (first tier wins; the UI flags the clash).
fn tier_names(tiers: &[Route; 4], routed: bool) -> ([String; 4], serde_json::Map<String, serde_json::Value>) {
    let mut names: [String; 4] = Default::default();
    let mut overrides = serde_json::Map::new();
    for (t, r) in tiers.iter().enumerate() {
        let real = bare_id(&r.model);
        // Claude Code strips a `[1m]` hint from a model name, but sends an override target verbatim.
        let id = real.split('[').next().unwrap_or("").trim().to_string();
        let target = if routed { format!("{id}@{}", TIERS[t].1) } else { id.clone() };
        let name = r.claude_as.trim().to_string();
        let spoof = !r.provider.is_empty() && !name.is_empty() && !id.is_empty() && overrides.get(&name).is_none_or(|v| *v == target);
        names[t] = if spoof {
            overrides.insert(name.clone(), target.into());
            name
        } else if routed && !r.provider.is_empty() && !id.is_empty() {
            // Keep a `[1m]` hint where Claude Code reads it: at the end.
            format!("{target}{}", real.find('[').map_or("", |i| &real[i..]))
        } else {
            real
        };
    }
    (names, overrides)
}

// ---------------------------------------------------------------- storage / network

fn user_config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("ccat").join("config.json")
}

#[cfg(not(test))]
pub fn config_path() -> PathBuf {
    std::env::var_os("CCAT_ROOT")
        .map(PathBuf::from)
        .map_or_else(user_config_path, |r| r.join("config.json"))
}

#[cfg(test)]
pub fn config_path() -> PathBuf {
    // App::drop also saves settings; test launchers must never reach live accounts.
    std::env::temp_dir().join(format!("ccat-tests-{}", std::process::id())).join("ccat/config.json")
}

/// The model list prefixes ids with the vendor ("anthropic/…"); endpoints want the bare id.
pub fn bare_id(m: &str) -> String {
    let m = m.trim();
    m.strip_prefix("anthropic/").unwrap_or(m).to_string()
}

/// The config, and the file as it was read: `save` writes back only what this window changed.
fn load() -> (Config, serde_json::Value) {
    let path = config_path();
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        // Don't let the save-on-exit overwrite a file we couldn't read.
        let bad = path.with_extension("json.bad");
        let _ = fs::rename(&path, &bad);
        eprintln!("ccat: {} is invalid ({e}); moved to {}", path.display(), bad.display());
        serde_json::Value::Null
    });
    (from_raw(raw.clone()), raw)
}

/// The config a file's JSON stands for: older shapes migrated, the built-in providers in place.
fn from_raw(raw: serde_json::Value) -> Config {
    // An unreadable file falls back to a fresh config, whose compaction window is the usual one (a derived `Default` says 0 = off).
    let mut cfg: Config = serde_json::from_value(raw.clone()).unwrap_or_else(|_| Config { compact_window: default_compact_window(), hold_hours: default_hold_hours(), ..Default::default() });
    if raw.get("live_metric").is_none() && raw.get("live_calls").and_then(|v| v.as_bool()).unwrap_or(false) {
        cfg.live_metric = 1;
    }
    if raw.get("tiers").is_none() {
        cfg.tiers = migrate_tiers(&raw);
    }
    // Keep old free-tier presets (and their route names), but never store a user key for anonymous access.
    for (i, p) in cfg.providers.iter_mut().enumerate() {
        if p.opencode || (raw["providers"][i].get("opencode").is_none() && providers::opencode::is_free_tier(&p.url)) {
            p.opencode = true;
            p.openai = true;
            p.free_only = true;
            p.key.clear();
        }
    }
    if !cfg.providers.iter().any(|p| p.is_opencode()) {
        let names: Vec<String> = cfg.providers.iter().map(|p| p.name.clone()).collect();
        let name = profiles::unique(&names, "OpenCode Free");
        cfg.providers.push(Provider { name, opencode: true, openai: true, free_only: true, ..Default::default() });
    }
    // ponytail: one-off migration of ids saved before bare_id existed; cheap, so it just runs every load.
    // An OpenAI-compatible endpoint's ids are kept as given (OpenRouter's `anthropic/…` is a real id there).
    for p in cfg.providers.iter_mut().filter(|p| !p.openai) {
        for m in p.models.iter_mut().chain(p.custom.iter_mut()) {
            *m = bare_id(m);
        }
        p.models.dedup();
    }
    cfg.claude_models.retain(|m| !common::is_disabled_model(m));
    for p in &mut cfg.providers {
        p.models.retain(|m| !common::is_disabled_model(m));
        p.custom.retain(|m| !common::is_disabled_model(m));
        p.kiro_models.retain(|m| !common::is_disabled_model(&m.id));
        p.chatgpt_models.retain(|m| !common::is_disabled_model(&m.slug));
        for a in &mut p.accounts {
            a.models.retain(|m| !common::is_disabled_model(m));
            a.disabled_models.retain(|m| !common::is_disabled_model(m));
        }
    }
    let openai: Vec<String> = cfg.providers.iter().filter(|p| p.openai).map(|p| p.name.clone()).collect();
    for r in &mut cfg.tiers {
        if !openai.contains(&r.provider) {
            r.model = bare_id(&r.model);
        }
        r.fallbacks.extend(r.fallback.take());
    }
    builtin_antigravity(&mut cfg);
    builtin_chatgpt(&mut cfg);
    builtin_ollama(&mut cfg);
    builtin_gemini_web(&mut cfg);
    let had_kiro_accounts = raw
        .get("providers")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|p| p["kiro"] == true && p.get("kiro_accounts").is_some()));
    builtin_kiro(&mut cfg, !had_kiro_accounts);
    drop_muse(&mut cfg);
    normalize_spoofing(&mut cfg.tiers, &cfg.claude_models);
    cfg
}

pub(crate) fn normalize_spoofing(tiers: &mut [Route; 4], claude_models: &[String]) {
    for (t, r) in tiers.iter_mut().enumerate() {
        if r.provider.is_empty() {
            r.claude_as.clear();
        } else if r.claude_as.is_empty() {
            r.claude_as = claude_choices(claude_models, Some(t)).into_iter().next().unwrap_or_default();
        }
    }
}

/// Before per-tier routing, tiers lived in each provider and the launcher picked one provider for all of them:
/// that provider's tiers (an empty one meant "same as Default") become the routes. The Default tier itself is
/// gone (Claude Code picks its own default among the four); its Claude name moves to the tier of that family when
/// that tier ran the Default model without a name of its own.
fn migrate_tiers(raw: &serde_json::Value) -> [Route; 4] {
    let mut tiers: [Route; 4] = Default::default();
    let chosen = raw["provider"].as_str().unwrap_or("");
    let Some(p) = raw["providers"].as_array().into_iter().flatten().find(|p| !chosen.is_empty() && p["name"] == chosen) else { return tiers };
    let s = |k: &str| p[k].as_str().unwrap_or("").trim().to_string();
    for (t, r) in tiers.iter_mut().enumerate() {
        let model = Some(s(TIERS[t].1)).filter(|m| !m.is_empty()).unwrap_or_else(|| s("default"));
        if !model.is_empty() {
            *r = Route { provider: chosen.into(), model, claude_as: p["claude_as"][t + 1].as_str().unwrap_or("").into(), ..Default::default() };
        }
    }
    let default_as = p["claude_as"][0].as_str().unwrap_or("").trim();
    if let Some(t) = TIERS.iter().position(|(_, key, _)| default_as.contains(key)).filter(|&t| s(TIERS[t].1).is_empty() && tiers[t].claude_as.is_empty()) {
        tiers[t].claude_as = default_as.into();
    }
    tiers
}

/// Points every tier on provider `from` at `to`.
fn rename_routes(tiers: &mut [Route; 4], from: &str, to: &str) {
    for r in tiers.iter_mut().filter(|_| !from.is_empty()) {
        if r.provider == from {
            r.provider = to.into();
        }
        for f in r.fallbacks.iter_mut().filter(|f| f.provider == from) {
            f.provider = to.into();
        }
    }
}

/// A deleted provider: its tiers go back to Claude Code's pick (keeping their fallbacks), and no fallback uses it.
fn reset_routes(tiers: &mut [Route; 4], gone: &str) {
    for r in tiers.iter_mut() {
        if r.provider == gone {
            *r = Route { fallbacks: std::mem::take(&mut r.fallbacks), ..Default::default() };
        }
        r.fallbacks.retain(|f| f.provider != gone);
    }
}

/// Renames provider `i`; the tiers (applied and in every profile file) follow it.
fn rename_provider(cfg: &mut Config, dir: &Path, i: usize, to: &str) {
    let from = std::mem::replace(&mut cfg.providers[i].name, to.into());
    rename_routes(&mut cfg.tiers, &from, to);
    profiles::edit_all(dir, |t| rename_routes(t, &from, to));
}

/// Deletes provider `i`; its tiers and fallbacks are reset in the applied set and in every profile file.
fn delete_provider(cfg: &mut Config, dir: &Path, i: usize) {
    let gone = cfg.providers.remove(i).name;
    reset_routes(&mut cfg.tiers, &gone);
    profiles::edit_all(dir, |t| reset_routes(t, &gone));
}

/// The new name for provider `i`, trimmed — or why it can't have it. An empty name would read as the official login.
fn check_rename(providers: &[Provider], i: usize, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        Err("Give it a name.".into())
    } else if [AG_NAME, GPT_NAME, OLLAMA_NAME, GEMINI_WEB_NAME, KIRO_NAME].iter().any(|b| name.eq_ignore_ascii_case(b)) || name.eq_ignore_ascii_case(providers::label(GPT_NAME)) {
        Err("That is a built-in provider's name.".into())
    } else if providers.iter().enumerate().any(|(n, p)| n != i && p.name.eq_ignore_ascii_case(name)) {
        Err("Another provider already has that name.".into())
    } else {
        Ok(name.into())
    }
}

/// Models a provider offers: fetched, plus saved custom ids the list doesn't have.
fn model_count(p: &Provider) -> usize {
    model_names(p).len()
}

/// The ids behind `model_count`, in the order the pickers list them.
fn model_names(p: &Provider) -> Vec<&str> {
    p.models
        .iter()
        .chain(p.custom.iter().filter(|c| !p.models.contains(c)))
        .map(String::as_str)
        .filter(|m| !common::is_disabled_model(m))
        .collect()
}

/// Emails of the accounts turned off, for the proxy's pool.
fn off_accounts(providers: &[Provider]) -> HashSet<String> {
    providers.iter().flat_map(|p| &p.accounts).filter(|a| a.disabled).map(|a| a.email.clone()).collect()
}

/// Antigravity is one built-in profile, always first and never deleted — not a type any profile can switch to
/// (one stray click on the old Type box turned an OpenRouter profile into an empty Antigravity one).
/// Older configs: an Antigravity profile with a URL but no accounts was really an endpoint and goes back to being
/// one; the first with accounts becomes the built-in; any other's accounts merge into it.
fn builtin_antigravity(cfg: &mut Config) {
    for p in cfg.providers.iter_mut().filter(|p| p.antigravity && p.accounts.is_empty() && !p.url.trim().is_empty()) {
        p.antigravity = false;
    }
    let main = cfg.providers.iter().position(|p| p.antigravity && !p.accounts.is_empty()).or_else(|| cfg.providers.iter().position(|p| p.antigravity));
    let mut ag = main.map_or_else(|| Provider { antigravity: true, ..Default::default() }, |i| cfg.providers.remove(i));
    let old = std::mem::replace(&mut ag.name, AG_NAME.into());
    rename_routes(&mut cfg.tiers, &old, AG_NAME);
    let mut rest = Vec::new();
    for mut p in std::mem::take(&mut cfg.providers) {
        if !p.antigravity {
            if p.name == AG_NAME {
                p.name = format!("{AG_NAME} endpoint");
            }
            rest.push(p);
            continue;
        }
        for a in p.accounts {
            if !ag.accounts.iter().any(|x| x.email == a.email) {
                ag.accounts.push(a);
            }
        }
        rename_routes(&mut cfg.tiers, &p.name, AG_NAME);
    }
    cfg.providers = std::iter::once(ag).chain(rest).collect();
}

/// ChatGPT is the other built-in provider: exactly one, second in the list. An endpoint a user had named "ChatGPT" is
/// renamed (its tiers follow); any extra built-in's accounts merge into the one.
fn builtin_chatgpt(cfg: &mut Config) {
    // First, so the tiers still pointing at that endpoint aren't mistaken for the built-in's.
    for p in cfg.providers.iter_mut().filter(|p| !p.chatgpt && p.name == GPT_NAME) {
        let to = format!("{GPT_NAME} endpoint");
        rename_routes(&mut cfg.tiers, GPT_NAME, &to);
        p.name = to;
    }
    let main = cfg.providers.iter().position(|p| p.chatgpt);
    let mut gpt = main.map_or_else(|| Provider { chatgpt: true, ..Default::default() }, |i| cfg.providers.remove(i));
    let old = std::mem::replace(&mut gpt.name, GPT_NAME.into());
    rename_routes(&mut cfg.tiers, &old, GPT_NAME);
    let mut rest = Vec::new();
    for p in std::mem::take(&mut cfg.providers) {
        if p.chatgpt {
            for a in p.chatgpt_accounts {
                if !gpt.chatgpt_accounts.iter().any(|x| x.key == a.key) {
                    gpt.chatgpt_accounts.push(a);
                }
            }
            rename_routes(&mut cfg.tiers, &p.name, GPT_NAME);
            continue;
        }
        rest.push(p);
    }
    cfg.providers = rest;
    chatgpt::migrate_provider(&mut gpt);
    cfg.providers.insert(1.min(cfg.providers.len()), gpt);
}

/// Ollama is the Ollama Cloud built-in provider: exactly one, third in the list, always on `ollama::DEFAULT_URL` (a
/// local server URL saved by an older ccat is dropped). An endpoint a user had named "Ollama" is
/// renamed (its tiers follow).
fn builtin_ollama(cfg: &mut Config) {
    for p in cfg.providers.iter_mut().filter(|p| !p.ollama && p.name == OLLAMA_NAME) {
        let to = format!("{OLLAMA_NAME} endpoint");
        rename_routes(&mut cfg.tiers, OLLAMA_NAME, &to);
        p.name = to;
    }
    let main = cfg.providers.iter().position(|p| p.ollama);
    let mut ol = main.map_or_else(|| Provider {
        name: OLLAMA_NAME.into(),
        url: ollama::DEFAULT_URL.into(),
        ollama: true,
        ..Default::default()
    }, |i| cfg.providers.remove(i));
    ol.url = ollama::DEFAULT_URL.into();
    let old = std::mem::replace(&mut ol.name, OLLAMA_NAME.into());
    rename_routes(&mut cfg.tiers, &old, OLLAMA_NAME);
    let mut rest = Vec::new();
    for p in std::mem::take(&mut cfg.providers) {
        if p.ollama {
            rename_routes(&mut cfg.tiers, &p.name, OLLAMA_NAME);
            continue;
        }
        rest.push(p);
    }
    cfg.providers = rest;
    cfg.providers.insert(2.min(cfg.providers.len()), ol);
}

/// Gemini Web is a built-in provider: exactly one, fourth in the list, connects to Argon Local's bridge (default port 4982).
fn builtin_gemini_web(cfg: &mut Config) {
    gemini_web::ensure_installed();
    for p in cfg.providers.iter_mut().filter(|p| !p.gemini_web && p.name == GEMINI_WEB_NAME) {
        let to = format!("{GEMINI_WEB_NAME} endpoint");
        rename_routes(&mut cfg.tiers, GEMINI_WEB_NAME, &to);
        p.name = to;
    }
    let main = cfg.providers.iter().position(|p| p.gemini_web);
    let mut gw = main.map_or_else(|| Provider {
        name: GEMINI_WEB_NAME.into(),
        url: gemini_web::DEFAULT_URL.into(),
        gemini_web: true,
        models: gemini_web::default_models(),
        ..Default::default()
    }, |i| cfg.providers.remove(i));
    if gw.url.trim().is_empty() {
        gw.url = gemini_web::DEFAULT_URL.into();
    }
    if gw.models.is_empty() {
        gw.models = gemini_web::default_models();
    }
    let old = std::mem::replace(&mut gw.name, GEMINI_WEB_NAME.into());
    rename_routes(&mut cfg.tiers, &old, GEMINI_WEB_NAME);
    let mut rest = Vec::new();
    for p in std::mem::take(&mut cfg.providers) {
        if p.gemini_web {
            rename_routes(&mut cfg.tiers, &p.name, GEMINI_WEB_NAME);
            continue;
        }
        rest.push(p);
    }
    cfg.providers = rest;
    cfg.providers.insert(3.min(cfg.providers.len()), gw);
}

/// Kiro is a built-in provider: exactly one, fifth in the list (after Gemini Web). An endpoint a user had named "Kiro"
/// is renamed (its tiers follow).
fn builtin_kiro(cfg: &mut Config, migrate: bool) {
    for p in cfg.providers.iter_mut().filter(|p| !p.kiro && p.name == KIRO_NAME) {
        let to = format!("{KIRO_NAME} endpoint");
        rename_routes(&mut cfg.tiers, KIRO_NAME, &to);
        p.name = to;
    }
    let main = cfg.providers.iter().position(|p| p.kiro);
    let mut k = main.map_or_else(|| Provider { name: KIRO_NAME.into(), kiro: true, ..Default::default() }, |i| cfg.providers.remove(i));
    if migrate && k.kiro_accounts.is_empty() {
        kiro::migrate_legacy_provider(&mut k);
    }
    let old = std::mem::replace(&mut k.name, KIRO_NAME.into());
    rename_routes(&mut cfg.tiers, &old, KIRO_NAME);
    let mut rest = Vec::new();
    for p in std::mem::take(&mut cfg.providers) {
        if p.kiro {
            rename_routes(&mut cfg.tiers, &p.name, KIRO_NAME);
            continue;
        }
        rest.push(p);
    }
    cfg.providers = rest;
    cfg.providers.insert(4.min(cfg.providers.len()), k);
}

/// The retired MuseAI built-in is dropped from old configs; tiers still naming it report the provider gone.
fn drop_muse(cfg: &mut Config) {
    cfg.providers.retain(|p| !p.muse);
}

/// Several ccat windows may be open at once, so the file is never written in place (a reader could catch it half
/// written and start empty) and only the top-level fields this window changed since `loaded` are written over
/// whatever another window saved meanwhile.
fn save(cfg: &Config, loaded: &serde_json::Value) -> Result<(), String> {
    let p = config_path();
    fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
    let mine = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    let disk = fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok());
    let out = merged(disk, loaded, mine);
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(&out).unwrap()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// `disk` (the file now; `None` if missing or unreadable) with the top-level fields of `mine` that differ from `loaded`.
fn merged(disk: Option<serde_json::Value>, loaded: &serde_json::Value, mine: serde_json::Value) -> serde_json::Value {
    let Some(mut out) = disk.filter(|v| v.is_object()) else { return mine };
    for (k, v) in mine.as_object().into_iter().flatten() {
        if loaded.get(k) != Some(v) {
            out[k] = v.clone();
        }
    }
    out
}

/// The config as another process left it, with what this window changed since `loaded` laid over it; and the file as
/// read (the new `loaded`). `None` when the file can't be read: what is in memory stays. Never moves a file aside.
fn reload(cfg: &Config, loaded: &serde_json::Value) -> Option<(Config, serde_json::Value)> {
    let disk: serde_json::Value = serde_json::from_str(&fs::read_to_string(config_path()).ok()?).ok()?;
    // `loaded` as `from_raw` reads it, so a migration or a field the file lacks doesn't count as this window's change.
    let before = serde_json::to_value(from_raw(loaded.clone())).ok()?;
    let out = merged(Some(disk.clone()), &before, serde_json::to_value(cfg).ok()?);
    Some((from_raw(out), disk))
}

/// The config file's modified time, looked at most once a second: another process wrote it.
struct Disk {
    stamp: Option<std::time::SystemTime>,
    polled: std::time::Instant,
}

impl Disk {
    fn new() -> Self {
        Self { stamp: Self::now(), polled: std::time::Instant::now() }
    }

    fn now() -> Option<std::time::SystemTime> {
        fs::metadata(config_path()).and_then(|m| m.modified()).ok()
    }

    /// The file changed since the last time this said so. While `busy` (something is being edited) the change waits.
    fn changed(&mut self, busy: bool) -> bool {
        if self.polled.elapsed() < Duration::from_secs(1) {
            return false;
        }
        self.polled = std::time::Instant::now();
        let now = Self::now();
        let hit = now != self.stamp && !busy;
        if hit {
            self.stamp = now;
        }
        hit
    }
}

// ---------------------------------------------------------------- look: Claude Console palette, compact

struct Pal {
    bg: Color32,
    /// Settings: the sidebar's and the content area's background, the vertical line between them and the horizontal
    /// rules inside the content.
    side: Color32,
    content: Color32,
    vsep: Color32,
    hsep: Color32,
    surface: Color32,
    /// A settings card's fill: lifted a little off `bg`, which the light theme's `surface` is not.
    card: Color32,
    hover: Color32,
    sunken: Color32,
    border: Color32,
    border_strong: Color32,
    fg: Color32,
    muted: Color32,
    subtle: Color32,
    accent: Color32,
    danger: Color32,
    /// Settings: the fill of a text field or a selector, a button, and a button's hover.
    field: Color32,
    btn: Color32,
    btn_hover: Color32,
    /// A primary button's fill, a segmented control's raised segment, and a dropdown's floating panel and its rows.
    strong: Color32,
    pill: Color32,
    pop: Color32,
    item: Color32,
    /// The check mark of a chosen item, and a focused field's outline.
    blue: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const DARK: Pal = Pal {
    bg: hex(0x1a1a19), side: hex(0x191919), content: hex(0x1f1f1f), vsep: hex(0x303030), hsep: hex(0x2a2a2a),
    surface: hex(0x212120), card: hex(0x282828), hover: hex(0x2b2b29), sunken: hex(0x161615),
    border: hex(0x302f2d), border_strong: hex(0x454440), fg: hex(0xf0eee6), muted: hex(0xa8a59c),
    subtle: hex(0x8a8780), accent: hex(0xd97757), danger: hex(0xe5726a),
    // Settings controls sit on the cards (0x282828) or on the content (0x1f1f1f): neutral greys a step above each.
    field: hex(0x313131), btn: hex(0x353535), btn_hover: hex(0x3e3e3e), strong: hex(0x484848), pill: hex(0x434343),
    pop: hex(0x2b2b2b), item: hex(0x383838), blue: hex(0x5b9cf5),
};
const LIGHT: Pal = Pal {
    bg: hex(0xffffff), side: hex(0xf6f5f2), content: hex(0xffffff), vsep: hex(0xe6e4de), hsep: hex(0xece9e3),
    surface: hex(0xffffff), card: hex(0xf5f3ee), hover: hex(0xedebe5), sunken: hex(0xfaf9f7),
    border: hex(0xe6e4de), border_strong: hex(0xd2cfc7), fg: hex(0x191817), muted: hex(0x63605a),
    subtle: hex(0x6e6b63), accent: hex(0xbd5d3c), danger: hex(0xc0392b),
    field: hex(0xebe8e1), btn: hex(0xe4e1d9), btn_hover: hex(0xd9d6cd), strong: hex(0xcfcbc1), pill: hex(0xffffff),
    pop: hex(0xffffff), item: hex(0xefece6), blue: hex(0x2f6fd6),
};

fn pal(ui: &egui::Ui) -> &'static Pal {
    if ui.visuals().dark_mode { &DARK } else { &LIGHT }
}

fn visuals(p: &Pal, dark: bool) -> egui::Visuals {
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.extreme_bg_color = p.sunken;
    v.faint_bg_color = p.hover;
    v.error_fg_color = p.danger;
    v.window_stroke = Stroke::new(1.0, p.border_strong);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.selection.bg_fill = p.accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, p.fg);
    let states = [
        (&mut v.widgets.noninteractive, p.surface, p.border),
        (&mut v.widgets.inactive, p.surface, p.border_strong),
        (&mut v.widgets.hovered, p.hover, p.border_strong),
        (&mut v.widgets.active, p.hover, p.muted),
        (&mut v.widgets.open, p.hover, p.border_strong),
    ];
    for (w, fill, stroke) in states {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0, stroke);
        w.fg_stroke = Stroke::new(1.0, p.fg);
        w.corner_radius = CornerRadius::same(6);
        w.expansion = 0.0;
    }
    v
}

const INPUT_PADDING: egui::Margin = egui::Margin::symmetric(9, 5);

fn setup(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    unsafe {
        use objc2::{class, msg_send};
        use objc2::runtime::AnyObject;
        let defs: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let cls = class!(NSString);
        let key: *mut AnyObject = msg_send![cls, stringWithUTF8String: b"NSAutomaticCustomizeTouchBarMenuItemEnabled\0".as_ptr()];
        let _: () = msg_send![defs, setBool: false, forKey: key];
    }

    let mut fonts = FontDefinitions::default();
    let system_fonts = PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into())).join("Fonts");
    let configured_fonts = config_path().with_file_name("fonts");
    let claude_fonts = configured_fonts.join("Claude");
    let system = |file: &str| fs::read(system_fonts.join(file)).ok();
    let claude = |file: &str| fs::read(claude_fonts.join(file)).ok();
    // These user-provided typefaces are loaded locally. WOFF2 copies are for browsers.
    let faces = [
        ("interface", FontFamily::Proportional, claude("AnthropicInterface-Variable.ttf")),
        ("anthropic", anthropic(), claude("AnthropicSans-Roman-Variable.ttf")),
        ("anthropic-italic", anthropic_italic(), claude("AnthropicSans-Italic-Variable.ttf")),
        ("anthropic-display", anthropic_display(), claude("AnthropicSansMicro-Display-Variable.ttf")),
        ("anthropic-serif", serif(), claude("AnthropicSerif-Roman-Variable.ttf")),
        ("anthropic-serif-italic", serif_italic(), claude("AnthropicSerif-Italic-Variable.ttf")),
        ("anthropic-legacy", anthropic(), fs::read(configured_fonts.join("anthropic-sans-medium.otf")).ok()),
        ("inter", FontFamily::Proportional, Some(include_bytes!("../font/inter.ttf").to_vec())),
        ("segoe", FontFamily::Proportional, system("segoeui.ttf")),
        ("jetbrains", FontFamily::Monospace, Some(include_bytes!("../font/jetbrains-mono.ttf").to_vec())),
        ("consolas", FontFamily::Monospace, system("consola.ttf")),
        ("newsreader", serif(), Some(include_bytes!("../font/newsreader.ttf").to_vec())),
        ("georgia", serif(), system("georgia.ttf")),
    ];
    let mut at = std::collections::HashMap::new();
    for (name, family, bytes) in faces {
        let Some(bytes) = bytes else { continue };
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        let slot = at.entry(family.clone()).or_insert(0);
        fonts.families.entry(family).or_default().insert(*slot, name.into());
        *slot += 1;
    }
    let rest = fonts.families[&FontFamily::Proportional].clone();
    for family in [serif(), serif_italic(), anthropic(), anthropic_italic(), anthropic_display()] {
        fonts.families.entry(family).or_default().extend(rest.iter().cloned());
    }
    ctx.set_fonts(fonts);

    ctx.set_visuals_of(Theme::Dark, visuals(&DARK, true));
    ctx.set_visuals_of(Theme::Light, visuals(&LIGHT, false));
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(10.0, 4.0);
        s.spacing.interact_size.y = 26.0;
        s.text_styles = [
            (TextStyle::Heading, FontId::proportional(17.0)),
            (TextStyle::Body, FontId::proportional(13.0)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();
    });
}

fn serif() -> FontFamily {
    FontFamily::Name("serif".into())
}

/// Anthropic Sans (medium), for the usage window's Claude and Antigravity headings.
fn anthropic() -> FontFamily {
    FontFamily::Name("anthropic".into())
}

fn anthropic_display() -> FontFamily {
    FontFamily::Name("anthropic-display".into())
}

fn anthropic_italic() -> FontFamily {
    FontFamily::Name("anthropic-italic".into())
}

fn serif_italic() -> FontFamily {
    FontFamily::Name("anthropic-serif-italic".into())
}

fn hint(ui: &mut egui::Ui, text: &str) {
    let p = pal(ui);
    ui.label(RichText::new(text).size(11.5).color(p.subtle));
}

/// A thin down chevron centred on `c`.
fn chevron(ui: &egui::Ui, c: egui::Pos2, color: Color32) {
    ui.painter().add(egui::Shape::line(vec![c + vec2(-4.5, -2.0), c + vec2(0.0, 2.5), c + vec2(4.5, -2.0)], Stroke::new(1.4, color)));
}

/// A check mark centred on `c`.
fn check(ui: &egui::Ui, c: egui::Pos2, color: Color32) {
    ui.painter().add(egui::Shape::line(vec![c + vec2(-5.0, 0.5), c + vec2(-1.8, 3.8), c + vec2(5.0, -3.5)], Stroke::new(1.8, color)));
}

/// A selector field: a rounded fill, the value on the left, a chevron on the right; no border. `mono` sets the value in
/// the monospace font (model ids), `muted` in the placeholder's grey.
fn field_btn(ui: &mut egui::Ui, width: f32, text: &str, mono: bool, muted: bool) -> egui::Response {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, ui.spacing().interact_size.y), Sense::click());
    let fill = if resp.hovered() || resp.has_focus() { p.btn } else { p.field };
    ui.painter().rect_filled(rect, 8.0, fill);
    let font = if mono && !muted { TextStyle::Monospace } else { TextStyle::Body }.resolve(ui.style());
    let color = if muted { p.subtle } else { p.fg };
    let text_rect = rect.shrink2(vec2(12.0, 0.0));
    ui.painter().with_clip_rect(text_rect.with_max_x(text_rect.max.x - 20.0)).text(text_rect.left_center(), Align2::LEFT_CENTER, text, font, color);
    chevron(ui, egui::pos2(rect.right() - 16.0, rect.center().y), p.muted);
    resp
}

/// Full-width select-looking button: value on the left, chevron on the right.
fn picker_btn(ui: &mut egui::Ui, width: f32, text: &str, placeholder: bool) -> egui::Response {
    field_btn(ui, width, text, !placeholder, placeholder)
}

/// A floating list's panel: rounded, lifted off the page, a soft shadow, no border.
fn popup_frame(p: &Pal) -> egui::Frame {
    egui::Frame::new()
        .fill(p.pop)
        .corner_radius(12)
        .inner_margin(egui::Margin::same(8))
        .shadow(egui::Shadow { offset: [0, 6], blur: 24, spread: 0, color: Color32::from_black_alpha(90) })
}

/// Frameless list row of a floating list: the chosen one (and the hovered one) on a lighter rounded fill, the chosen
/// one with a blue check on the right, after the `tag`.
fn pick_row(ui: &mut egui::Ui, checked: bool, text: &str, mono: bool, tag: &str) -> egui::Response {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
    if checked || resp.hovered() || resp.has_focus() {
        ui.painter().rect_filled(rect, 7.0, p.item);
    }
    let r = rect.shrink2(vec2(10.0, 0.0));
    let font = if mono { TextStyle::Monospace } else { TextStyle::Body }.resolve(ui.style());
    let tag_galley = (!tag.is_empty() && tag != FREE).then(|| ui.painter().layout_no_wrap(tag.to_string(), FontId::proportional(11.0), p.subtle));
    let reserved = if tag.is_empty() {
        26.0
    } else if tag == FREE {
        72.0
    } else if let Some(g) = &tag_galley {
        (g.size().x + 34.0).max(72.0)
    } else {
        72.0
    };
    ui.painter().with_clip_rect(r.with_max_x(r.max.x - reserved)).text(r.left_center(), Align2::LEFT_CENTER, text, font, p.fg);
    if tag == FREE {
        // A green pill, like a provider's plan badge, so free models stand out in a long list.
        let green = profiles::green(ui);
        let galley = ui.painter().layout_no_wrap(tag.to_string(), FontId::proportional(10.5), green);
        let pill = egui::Rect::from_min_size(r.right_center() - vec2(24.0 + galley.size().x + 12.0, 9.0), vec2(galley.size().x + 12.0, 18.0));
        ui.painter().rect_filled(pill, 9.0, green.gamma_multiply(0.16));
        ui.painter().galley(pill.center() - galley.size() / 2.0, galley, green);
    } else if let Some(galley) = tag_galley {
        ui.painter().galley(r.right_center() - vec2(24.0 + galley.size().x, galley.size().y / 2.0), galley, p.subtle);
    }
    if checked {
        check(ui, egui::pos2(r.right() - 6.0, r.center().y), p.blue);
    }
    resp
}

/// The launcher's minimize button: a thin dash that fills on hover.
fn win_btn(ui: &mut egui::Ui) -> egui::Response {
    icon_btn(ui, Icon::Minimize)
}

/// Chrome for the frameless launcher: no title bar, margins around the body, and the height follows the content, so
/// there is no dead space at the bottom.
fn window(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    const PAD: i8 = 14;
    let p = pal(ui);
    let margin = egui::Margin { left: PAD, right: PAD, top: 4, bottom: PAD };
    let mut used = 0.0;
    egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg).inner_margin(margin)).show(ui, |ui| {
        used = ui.scope(body).response.rect.height();
    });
    // Not resizable, so the window simply follows its content.
    let screen = ui.ctx().content_rect();
    let want = (4.0 + PAD as f32 + used).ceil();
    if (screen.height() - want).abs() > 1.0 {
        ui.send_viewport_cmd(ViewportCommand::InnerSize(vec2(screen.width(), want)));
    }
    outline(ui);
}

/// The thin border a frameless window draws round itself.
fn outline(ui: &egui::Ui) {
    let (p, ctx) = (pal(ui), ui.ctx());
    ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("outline")))
        .rect_stroke(ctx.content_rect(), 0.0, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);
}

/// Toggle switch + label; the whole row is the hit target.
fn switch(ui: &mut egui::Ui, on: &mut bool, text: &str) -> egui::Response {
    let p = pal(ui);
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), p.fg);
    let track = vec2(30.0, 16.0);
    // Without a label the track is the whole control, so it can sit flush right.
    let gap = if text.is_empty() { 0.0 } else { 8.0 };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(track.x + gap + galley.size().x, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let tr = egui::Rect::from_min_size(rect.left_center() - vec2(0.0, track.y / 2.0), track);
    let (fill, knob) = (if *on { p.fg } else { p.hover }, if *on { p.bg } else { p.muted });
    let edge = if resp.hovered() { p.muted } else { p.border_strong };
    ui.painter().rect(tr, 8.0, fill, Stroke::new(1.0, if *on { p.fg } else { edge }), StrokeKind::Inside);
    let x = egui::lerp((tr.left() + 8.0)..=(tr.right() - 8.0), t);
    ui.painter().circle_filled(egui::pos2(x, tr.center().y), 5.0, knob);
    ui.painter().galley(egui::pos2(tr.right() + 8.0, rect.center().y - galley.size().y / 2.0), galley, p.fg);
    resp
}

#[derive(Clone, Copy)]
enum Icon {
    Delete,
    GitHub,
    Reload,
    /// A pencil.
    Rename,
    /// A check, in the accent colour: it confirms the edit under way.
    Save,
    /// An arrow into a tray.
    Fetch,
    Settings,
    Minimize,
    Up,
    Down,
}

/// 28×28 icon button, drawn with strokes (no icon font): fill only on hover (the style's, so rounder in Settings).
fn icon_btn(ui: &mut egui::Ui, icon: Icon) -> egui::Response {
    let p = pal(ui);
    let size = 28.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), match icon {
        Icon::Delete => "Delete", Icon::GitHub => "GitHub", Icon::Reload => "Reload",
        Icon::Rename => "Rename", Icon::Save => "Save", Icon::Fetch => "Fetch", Icon::Settings => "Settings", Icon::Minimize => "Minimize", Icon::Up => "Move up", Icon::Down => "Move down",
    }));
    let danger = matches!(icon, Icon::Delete);
    if hot {
        let w = &ui.visuals().widgets;
        ui.painter().rect_filled(rect, w.hovered.corner_radius, w.hovered.weak_bg_fill);
    }
    let color = match (hot, danger) {
        _ if matches!(icon, Icon::Save) => p.accent,
        (true, true) => p.danger,
        (true, false) => p.fg,
        _ => p.muted,
    };
    let (c, s) = (rect.center(), Stroke::new(1.3, color));
    let pt = ui.painter();
    match icon {
        Icon::Minimize => {
            pt.line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], s);
        }
        Icon::Up | Icon::Down => {
            let d = if matches!(icon, Icon::Up) { 1.0 } else { -1.0 };
            pt.add(egui::Shape::line(vec![c + vec2(-4.5, 2.0 * d), c + vec2(0.0, -2.5 * d), c + vec2(4.5, 2.0 * d)], s));
        }
        Icon::Settings => {
            let teeth = (0..32).map(|i| {
                let a = (i as f32 - 0.5) * std::f32::consts::TAU / 32.0;
                let r = if i % 4 < 2 { 7.0 } else { 5.4 };
                c + vec2(a.cos(), a.sin()) * r
            }).collect();
            pt.add(egui::Shape::closed_line(teeth, s));
            pt.circle_stroke(c, 2.3, s);
        }
        Icon::Delete => {
            pt.line_segment([c + vec2(-5.5, -3.5), c + vec2(5.5, -3.5)], s);
            pt.line_segment([c + vec2(-2.0, -5.5), c + vec2(2.0, -5.5)], s);
            pt.rect_stroke(egui::Rect::from_min_max(c + vec2(-4.0, -3.5), c + vec2(4.0, 5.5)), 1.0, s, StrokeKind::Middle);
        }
        Icon::Rename => {
            pt.line_segment([c + vec2(-2.0, 2.0), c + vec2(4.0, -4.0)], Stroke::new(3.0, color));
            pt.add(egui::Shape::convex_polygon(vec![c + vec2(-5.5, 5.5), c + vec2(-0.9, 3.1), c + vec2(-3.1, 0.9)], color, Stroke::NONE));
        }
        Icon::Save => {
            pt.add(egui::Shape::line(vec![c + vec2(-5.0, 0.5), c + vec2(-1.8, 3.8), c + vec2(5.0, -3.5)], Stroke::new(1.8, color)));
        }
        Icon::Fetch => {
            pt.line_segment([c + vec2(0.0, -6.0), c + vec2(0.0, 2.5)], s);
            pt.add(egui::Shape::line(vec![c + vec2(-3.5, -1.0), c + vec2(0.0, 2.5), c + vec2(3.5, -1.0)], s));
            pt.line_segment([c + vec2(-5.5, 5.5), c + vec2(5.5, 5.5)], s);
        }
        Icon::Reload => {
            // A circular arrow: most of a circle, an arrowhead where it ends.
            let r = 5.0;
            let pts: Vec<egui::Pos2> = (0..=20).map(|i| {
                let a = (-50.0 + 280.0 * i as f32 / 20.0).to_radians();
                c + vec2(a.cos(), a.sin()) * r
            }).collect();
            let end = pts[0];
            pt.add(egui::Shape::line(pts, s));
            pt.add(egui::Shape::convex_polygon(vec![end + vec2(-3.2, -1.2), end + vec2(1.6, -3.0), end + vec2(1.2, 1.8)], color, Stroke::NONE));
        }
        Icon::GitHub => {
            let at = |x: f32, y: f32| c + vec2(x - 12.0, y - 12.0) * 0.7;
            let curve = |points: [(f32, f32); 4]| {
                pt.add(egui::epaint::CubicBezierShape::from_points_stroke(points.map(|(x, y)| at(x, y)), false, Color32::TRANSPARENT, s));
            };
            curve([(9.0, 18.0), (3.0, 18.0), (2.0, 14.0), (4.0, 9.0)]);
            pt.add(egui::Shape::line(vec![at(4.0, 9.0), at(4.0, 3.0), at(9.0, 5.0)], s));
            curve([(9.0, 5.0), (11.0, 4.3), (13.0, 4.3), (15.0, 5.0)]);
            pt.add(egui::Shape::line(vec![at(15.0, 5.0), at(20.0, 3.0), at(20.0, 9.0)], s));
            curve([(20.0, 9.0), (22.0, 14.0), (21.0, 18.0), (15.0, 18.0)]);
            curve([(15.0, 18.0), (16.0, 19.0), (16.0, 20.0), (16.0, 23.0)]);
            curve([(9.0, 18.0), (8.0, 19.0), (8.0, 20.0), (8.0, 23.0)]);
            curve([(8.0, 21.0), (4.0, 22.0), (5.0, 18.0), (2.0, 18.0)]);
        }
    }
    resp
}


// ---------------------------------------------------------------- app

pub(crate) const PROJECT_COLORS: [(u32, &str); 8] = [
    (0xE06C5A, "Coral"),
    (0xD99B26, "Amber"),
    (0x2FA36B, "Emerald"),
    (0x1D9AAA, "Teal"),
    (0x3B82F6, "Blue"),
    (0x6366F1, "Indigo"),
    (0x9B5DE5, "Purple"),
    (0xEC4899, "Pink"),
];

pub(crate) const PROJECT_ICONS: [&str; 8] = ["folder", "diamond", "code", "terminal", "box", "star", "bolt", "globe"];

fn norm_folder_key(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    let stripped = trimmed.trim_end_matches('/');
    if cfg!(windows) { stripped.to_ascii_lowercase() } else { stripped.to_string() }
}

pub(crate) fn same_folder(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && norm_folder_key(a) == norm_folder_key(b)
}

pub(crate) fn default_project_color(path: &str) -> u32 {
    let key = norm_folder_key(path);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in key.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    PROJECT_COLORS[(h as usize) % PROJECT_COLORS.len()].0
}

pub(crate) fn project_auto_name(path: &str) -> String {
    let p = path.trim().trim_end_matches(['/', '\\']);
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.trim().to_string())
}

pub(crate) fn project_short_path(path: &str) -> String {
    let norm = path.trim().replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        norm
    }
}

pub(crate) fn ensure_project<'a>(projects: &'a mut Vec<ProjectConfig>, path: &str) -> &'a mut ProjectConfig {
    if let Some(idx) = projects.iter().position(|p| same_folder(&p.path, path)) {
        if projects[idx].color == 0 {
            projects[idx].color = default_project_color(path);
        }
        if projects[idx].icon.is_empty() {
            projects[idx].icon = "folder".into();
        }
        return &mut projects[idx];
    }
    projects.push(ProjectConfig {
        path: path.to_string(),
        name: String::new(),
        icon: "folder".into(),
        color: default_project_color(path),
        pinned: false,
    });
    projects.last_mut().unwrap()
}

pub(crate) struct ProjectEntry {
    pub(crate) path: String,
    pub(crate) display_name: String,
    pub(crate) short_path: String,
    pub(crate) icon: String,
    pub(crate) color: u32,
    pub(crate) pinned: bool,
}

/// Ordered launcher/settings project entries:
/// 1. `cwd` (current directory, if non-empty)
/// 2. Pinned projects (excluding `cwd`)
/// 3. Recently launched / known projects (excluding `cwd` & pinned)
pub(crate) fn ordered_projects(cfg: &Config, cwd: &str) -> Vec<ProjectEntry> {
    let make = |path: &str| {
        let meta = cfg.projects.iter().find(|p| same_folder(&p.path, path));
        let auto = project_auto_name(path);
        let custom_name = meta.map(|m| m.name.trim()).filter(|n| !n.is_empty());
        let icon = meta.map(|m| m.icon.trim()).filter(|i| !i.is_empty()).unwrap_or("folder").to_string();
        let color = meta.map(|m| m.color).filter(|&c| c != 0).unwrap_or_else(|| default_project_color(path));
        let pinned = meta.is_some_and(|m| m.pinned);
        ProjectEntry {
            path: path.to_string(),
            display_name: custom_name.unwrap_or(&auto).to_string(),
            short_path: project_short_path(path),
            icon,
            color,
            pinned,
        }
    };
    let mut out = Vec::new();
    let seen = |list: &[ProjectEntry], path: &str| list.iter().any(|e| same_folder(&e.path, path));
    if !cwd.trim().is_empty() {
        out.push(make(cwd.trim()));
    }
    for p in cfg.projects.iter().filter(|p| p.pinned && !p.path.trim().is_empty()) {
        if !seen(&out, &p.path) {
            out.push(make(&p.path));
        }
    }
    for r in cfg.recents.iter().chain(cfg.projects.iter().map(|p| &p.path)) {
        if !r.trim().is_empty() && !seen(&out, r) {
            out.push(make(r));
        }
    }
    out
}

pub(crate) fn paint_project_badge(ui: &egui::Ui, rect: egui::Rect, icon: &str, color_rgb: u32) {
    let color = hex(color_rgb);
    ui.painter().rect(
        rect,
        6.0,
        color.gamma_multiply(0.18),
        Stroke::new(1.1, color.gamma_multiply(0.75)),
        StrokeKind::Inside,
    );
    let c = rect.center();
    let s = Stroke::new(1.3, color);
    let pt = ui.painter();
    let r = (rect.width() * 0.28).max(4.5);
    match icon {
        "diamond" => {
            pt.add(egui::Shape::closed_line(vec![c + vec2(0.0, -r), c + vec2(r, 0.0), c + vec2(0.0, r), c + vec2(-r, 0.0)], s));
        }
        "code" => {
            pt.add(egui::Shape::line(vec![c + vec2(-r * 0.4, -r * 0.6), c + vec2(-r * 0.9, 0.0), c + vec2(-r * 0.4, r * 0.6)], s));
            pt.add(egui::Shape::line(vec![c + vec2(r * 0.4, -r * 0.6), c + vec2(r * 0.9, 0.0), c + vec2(r * 0.4, r * 0.6)], s));
        }
        "terminal" => {
            pt.add(egui::Shape::line(vec![c + vec2(-r * 0.7, -r * 0.5), c + vec2(-r * 0.1, 0.0), c + vec2(-r * 0.7, r * 0.5)], s));
            pt.line_segment([c + vec2(r * 0.1, r * 0.5), c + vec2(r * 0.8, r * 0.5)], s);
        }
        "box" => {
            pt.rect_stroke(egui::Rect::from_center_size(c, vec2(r * 1.6, r * 1.4)), 2.0, s, StrokeKind::Middle);
            pt.line_segment([c + vec2(-r * 0.8, -r * 0.1), c + vec2(r * 0.8, -r * 0.1)], s);
        }
        "star" => {
            let pts: Vec<egui::Pos2> = (0..10)
                .map(|k| {
                    let ang = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
                    let rad = if k % 2 == 0 { r } else { r * 0.45 };
                    c + vec2(ang.cos() * rad, ang.sin() * rad)
                })
                .collect();
            pt.add(egui::Shape::closed_line(pts, s));
        }
        "bolt" => {
            pt.add(egui::Shape::line(vec![c + vec2(r * 0.2, -r), c + vec2(-r * 0.4, 0.5), c + vec2(r * 0.4, -0.5), c + vec2(-r * 0.2, r)], s));
        }
        "globe" => {
            pt.circle_stroke(c, r * 0.88, s);
            pt.line_segment([c + vec2(-r * 0.88, 0.0), c + vec2(r * 0.88, 0.0)], s);
            pt.line_segment([c + vec2(0.0, -r * 0.88), c + vec2(0.0, r * 0.88)], s);
        }
        _ => {
            // Default: folder silhouette
            pt.add(egui::Shape::closed_line(
                vec![
                    c + vec2(-r, -r * 0.65),
                    c + vec2(-r * 0.2, -r * 0.65),
                    c + vec2(0.0, -r * 0.35),
                    c + vec2(r, -r * 0.35),
                    c + vec2(r, r * 0.72),
                    c + vec2(-r, r * 0.72),
                ],
                s,
            ));
        }
    }
}

fn paint_pin_mark(ui: &egui::Ui, c: egui::Pos2, color: Color32) {
    let s = Stroke::new(1.2, color);
    let r = 4.2;
    ui.painter().add(egui::Shape::closed_line(
        vec![c + vec2(0.0, -r), c + vec2(r, 0.0), c + vec2(0.0, r), c + vec2(-r, 0.0)],
        s,
    ));
}

struct App {
    cfg: Config,
    /// The config file as loaded, so `save` only writes what this window changed.
    loaded: serde_json::Value,
    /// Watches the file for what the Settings window (or another ccat) saves.
    disk: Disk,
    cwd: String,
    folder: String,
    profile: profiles::Bar,
    running: (std::time::Instant, bool),
    logo: Option<egui::TextureHandle>,
    err: String,
    claude_list: Option<mpsc::Receiver<Result<Vec<String>, String>>>,
    release_rx: Option<mpsc::Receiver<Result<String, String>>>,
    /// Latest GitHub release tag, once the background check is back (or from the cached one).
    latest: Option<Result<String, String>>,
    /// Plans and model lists of Antigravity accounts missing either: `(email, plan, models)`.
    plans: Option<mpsc::Receiver<Vec<(String, Option<String>, Option<Vec<String>>)>>>,
    out: Arc<Mutex<Option<Launch>>>,
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    let r = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(target_os = "macos")]
    let r = Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        eprintln!("ccat: could not open a browser ({e}); use “Copy link”.");
    }
}

/// "Antigravity · gemini-3.8-flash-tiered", "Claude · Claude Code's pick".
fn route_text(r: &Route) -> String {
    target_text(&r.provider, &r.model)
}

fn target_text(provider: &str, model: &str) -> String {
    let provider = if provider.is_empty() { OFFICIAL } else { providers::label(provider) };
    let model = if model.is_empty() { "Claude Code's pick" } else { model };
    format!("{provider} · {model}")
}

/// What a selector shows: "Default", else the model id alone, plus ` (provider)` when 2+ providers offer that
/// same id (Claude counts when it lists it), so the same name on two providers can be told apart.
fn selector_text(provider: &str, model: &str, claude: &[String], providers: &[Provider]) -> String {
    if provider.is_empty() && model.is_empty() {
        return "Default".into();
    }
    let offered = claude.iter().any(|m| m == model) as usize
        + providers
            .iter()
            .filter(|p| p.models.iter().chain(&p.custom).any(|m| m == model) || (p.antigravity && antigravity::is_effort_base(&p.models, model)))
            .count();
    if offered < 2 {
        return model.into();
    }
    format!("{model} ({})", if provider.is_empty() { OFFICIAL } else { providers::label(provider) })
}

impl App {
    fn new((cfg, loaded): (Config, serde_json::Value), cwd: String, out: Arc<Mutex<Option<Launch>>>, ctx: &egui::Context) -> Self {
        // Checked recently (maybe by another ccat window): reuse that answer instead of asking again.
        let fresh = now().saturating_sub(cfg.checked) < REFRESH_SECS && config_path().with_file_name("pricing.json").exists();
        let (mut claude_list, mut release_rx) = (None, None);
        if !fresh {
            let (tx, rx) = mpsc::channel();
            let repaint = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(fetch_claude_models());
                repaint.request_repaint();
            });
            let (rtx, rrx) = mpsc::channel();
            let repaint = ctx.clone();
            std::thread::spawn(move || {
                let _ = rtx.send(fetch_latest_release());
                repaint.request_repaint();
            });
            (claude_list, release_rx) = (Some(rx), Some(rrx));
        }
        // Accounts missing a plan or scanned model list learn them in the background (orders & scopes routing).
        let unknown: Vec<antigravity::Account> = cfg
            .providers
            .iter()
            .filter(|p| p.antigravity)
            .flat_map(|p| p.accounts.iter())
            .filter(|a| !a.disabled && (a.plan.is_empty() || a.models.is_empty()))
            .cloned()
            .collect();
        let plans = (!unknown.is_empty()).then(|| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let found = std::thread::scope(|s| {
                    let jobs: Vec<_> = unknown.iter().map(|a| (a.email.clone(), s.spawn(move || antigravity::inspect_missing(a)))).collect();
                    jobs.into_iter()
                        .filter_map(|(email, h)| h.join().ok().and_then(Result::ok).map(|(plan, models)| (email, plan, models)))
                        .collect()
                });
                let _ = tx.send(found);
            });
            rx
        });
        let latest = fresh.then(|| if cfg.latest.is_empty() { Err("the last check failed; trying again later".to_string()) } else { Ok(cfg.latest.clone()) });
        // Start with the current working directory pre-selected at the top of Projects.
        Self {
            folder: cwd.clone(),
            profile: Default::default(),
            running: (std::time::Instant::now(), live::running()),
            logo: None,
            cfg,
            loaded,
            disk: Disk::new(),
            cwd,
            err: String::new(),
            claude_list,
            release_rx,
            latest,
            plans,
            out,
        }
    }

    /// What stops tier `t` from launching, and whether Config should open for it.
    fn problem(&self, t: usize) -> Option<(String, bool)> {
        let r = &self.cfg.tiers[t];
        let check = |what: String, provider: &str, model: &str| {
            if provider.is_empty() {
                return None;
            }
            let Some(i) = self.cfg.providers.iter().position(|p| p.name == provider) else {
                return Some((format!("{what}: provider “{}” no longer exists.", providers::label(provider)), false));
            };
            let p = &self.cfg.providers[i];
            let name = providers::label(&p.name);
            let clean_model = bare_id(model).split('[').next().unwrap_or("").trim().to_string();
            match () {
                _ if p.disabled => Some((format!("“{name}” is turned off."), true)),
                _ if model.trim().is_empty() => Some((format!("{what} needs a model on {name}."), false)),
                _ if common::is_disabled_model(&clean_model) => Some((format!("“{name}”: model “{clean_model}” is disabled."), false)),
                _ if p.antigravity && p.accounts.is_empty() => Some((format!("“{name}” needs at least one Google account."), true)),
                _ if p.antigravity && p.accounts.iter().all(|a| a.disabled) => Some((format!("“{name}” has every Google account turned off."), true)),
                _ if p.antigravity && !antigravity::any_enabled_supports(&p.accounts, &clean_model) => {
                    Some((format!("“{name}”: no enabled Google account supports “{clean_model}”."), true))
                }
                _ if p.chatgpt && p.chatgpt_accounts.is_empty() => Some((format!("“{name}” needs a signed-in Codex account."), true)),
                _ if p.chatgpt && p.chatgpt_accounts.iter().all(|a| a.disabled) => Some((format!("“{name}” has every account turned off."), true)),
                _ if p.chatgpt && !p.chatgpt_accounts.iter().any(|a| a.usable() && !chatgpt::account_needs_signin(a)) => {
                    Some((format!("“{name}”: no enabled account has a valid sign-in for its selected route; check Settings → Codex."), true))
                }
                _ if p.ollama => p.key.trim().is_empty().then(|| (format!("“{name}” needs an Ollama Cloud API key."), true)),
                _ if p.is_opencode() => {
                    if p.url.trim().is_empty() { Some((format!("“{name}” needs a URL."), true)) }
                    else { providers::opencode::egress::validate(&p.opencode_egress).err().map(|e| (format!("“{name}” pool: {e}"), true)) }
                },
                _ if p.gemini_web => {
                    let accounts = providers::gemini_web::list_accounts();
                    if accounts.is_empty() {
                        Some((format!("“{name}” needs at least one Google account."), true))
                    } else if accounts.iter().all(|a| !a.enabled) {
                        Some((format!("“{name}” has every Google account turned off."), true))
                    } else {
                        None
                    }
                }
                _ if p.kiro => (p.key.trim().is_empty() && !p.kiro_accounts.iter().any(|a| !a.disabled)).then(|| (format!("“{name}” needs at least one Kiro account (Settings → Kiro)."), true)),
                _ if !p.antigravity && !p.chatgpt && !p.gemini_web && (p.url.trim().is_empty() || p.key.trim().is_empty()) => Some((format!("“{name}” needs a URL and a key."), true)),
                _ => None,
            }
        };
        let tier = TIERS[t].0;
        check(tier.to_string(), &r.provider, &r.model)
            // A fallback on a provider that's turned off is simply dropped (see `retarget`), not a reason not to launch.
            .or_else(|| r.fallbacks.iter().enumerate().filter(|(_, f)| !self.cfg.providers.iter().any(|p| p.disabled && p.name == f.provider)).find_map(|(n, f)| check(format!("{tier}'s fallback {}", n + 1), &f.provider, &f.model)))
    }

    fn launch(&mut self, ui: &egui::Ui) {
        if !Path::new(&self.folder).is_dir() {
            self.err = "Choose an existing folder before launching.".into();
            return;
        }
        if let Some((why, open)) = (0..TIERS.len()).find_map(|t| self.problem(t)) {
            self.err = why;
            if open {
                settings::open_settings();
            }
            return;
        }
        let claude_args = match orchestrator::launch_args(&self.cfg, &forwarded_args()) {
            Ok(args) => args,
            Err(error) => {
                self.err = error;
                return;
            }
        };
        self.cfg.recents.retain(|f| !same_folder(f, &self.folder));
        self.cfg.recents.insert(0, self.folder.clone());
        self.cfg.recents.truncate(12);
        ensure_project(&mut self.cfg.projects, &self.folder);
        normalize_spoofing(&mut self.cfg.tiers, &self.cfg.claude_models);
        let (tiers, providers, claude_models) = (self.cfg.tiers.clone(), self.cfg.providers.clone(), self.cfg.claude_models.clone());
        *self.out.lock().unwrap() = Some(Launch {
            tiers,
            providers,
            claude_models,
            claude_off: self.cfg.claude_off,
            folder: self.folder.clone(),
            bypass: self.cfg.bypass,
            claude_args,
            fail_on_limit: self.cfg.fail_on_limit,
            no_paid_fallback: self.cfg.no_paid_fallback,
            compress_tool_results: self.cfg.compress_tool_results,
            compact_window: self.cfg.compact_window,
            hold_hours: self.cfg.hold_hours,
            no_effort_models: self.cfg.no_effort_models.clone(),
            https_proxy: self.cfg.https_proxy,
        });
        ui.send_viewport_cmd(ViewportCommand::Close);
    }

    fn launch_tab(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let p = pal(ui);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if self.logo.is_none() {
                let icon = app_icon();
                let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
                self.logo = Some(ui.ctx().load_texture("ccat-logo", image, Default::default()));
            }
            ui.add(egui::Image::new(self.logo.as_ref().unwrap()).fit_to_exact_size(vec2(30.0, 30.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if win_btn(ui).on_hover_text("Minimize").clicked() {
                    ui.send_viewport_cmd(ViewportCommand::Minimized(true));
                }
                if icon_btn(ui, Icon::Settings).on_hover_text("Settings").clicked() {
                    settings::open_settings();
                }
                let update = match &self.latest {
                    Some(Ok(tag)) if is_newer(tag, VERSION) => format!("{VERSION} → {tag} available"),
                    Some(Err(e)) => format!("{VERSION} · Update check failed: {e}"),
                    None => format!("{VERSION} · Checking for updates…"),
                    _ => format!("{VERSION} · Up to date"),
                };
                if icon_btn(ui, Icon::GitHub).on_hover_text(format!("{REPO_URL}\n{update}")).clicked() {
                    open_browser(REPO_URL);
                }
                let drag = ui.available_rect_before_wrap();
                if ui.interact(drag, ui.id().with("launcher-drag"), Sense::drag()).drag_started() {
                    ui.send_viewport_cmd(ViewportCommand::StartDrag);
                }
            });
        });
        ui.add_space(8.0);

        if self.running.0.elapsed() >= Duration::from_secs(1) {
            self.running = (std::time::Instant::now(), live::running());
        }
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        if !self.running.1 {
            self.profile.show(ui, &mut self.cfg, frame, |ui| {
                ui.label(RichText::new("Profile").size(14.0));
            });
            ui.add_space(6.0);
        }
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 24.0), Layout::right_to_left(Align::Center), |ui| {
            switch(ui, &mut self.cfg.bypass, "").on_hover_text("Bypass permissions: allow Claude Code to run tools without asking.");
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.label(RichText::new("Bypass Permission").size(14.0));
            });
        });
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 24.0), Layout::right_to_left(Align::Center), |ui| {
            if switch(ui, &mut self.cfg.orchestrator_enabled, "").on_hover_text("Use the custom prompt and role models set in Settings.").changed() {
                self.err.clear();
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.label(RichText::new("Intelligence orchestrator").size(14.0));
            });
        });
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 26.0), Layout::right_to_left(Align::Center), |ui| {
            let options = orchestrator::Effort::OPTIONS;
            let label = options.iter().find(|(effort, _)| *effort == self.cfg.effort).map_or("Default", |(_, label)| *label);
            egui::ComboBox::from_id_salt("default-effort").width(112.0).selected_text(label).show_ui(ui, |ui| {
                for (effort, label) in options {
                    ui.selectable_value(&mut self.cfg.effort, effort, label);
                }
            });
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.label(RichText::new("Default effort").size(14.0));
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Projects").size(13.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let browse = egui::Button::new(RichText::new("Browse…").size(11.5).color(p.muted))
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(6.0);
                if ui.add(browse).clicked() {
                    let start = Path::new(&self.folder).exists().then_some(self.folder.as_str()).unwrap_or(&self.cwd);
                    if let Some(d) = rfd::FileDialog::new().set_parent(frame).set_directory(start).pick_folder() {
                        let picked = d.display().to_string();
                        self.cfg.recents.retain(|f| !same_folder(f, &picked));
                        self.cfg.recents.insert(0, picked.clone());
                        ensure_project(&mut self.cfg.projects, &picked);
                        self.folder = picked;
                        self.err.clear();
                    }
                }
            });
        });
        ui.add_space(4.0);
        let projects = ordered_projects(&self.cfg, &self.cwd);
        egui::Frame::NONE
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt("launcher-projects")
                    .max_height(152.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        for entry in &projects {
                            let selected = same_folder(&self.folder, &entry.path);
                            let w = ui.available_width();
                            let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                            let proj_color = hex(entry.color);
                            if selected {
                                ui.painter().rect(
                                    rect,
                                    7.0,
                                    proj_color.gamma_multiply(0.14),
                                    Stroke::new(1.0, proj_color.gamma_multiply(0.65)),
                                    StrokeKind::Inside,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 7.0, p.hover);
                            }
                            let icon_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.left() + 18.0, rect.center().y),
                                vec2(22.0, 22.0),
                            );
                            paint_project_badge(ui, icon_rect, &entry.icon, entry.color);

                            let path_galley = ui.painter().layout_no_wrap(
                                entry.short_path.clone(),
                                FontId::proportional(11.5),
                                p.subtle,
                            );
                            let path_right = rect.right() - 10.0;
                            ui.painter().galley(
                                egui::pos2(path_right - path_galley.size().x, rect.center().y - path_galley.size().y / 2.0),
                                path_galley.clone(),
                                p.subtle,
                            );
                            let right_reserve = path_galley.size().x + if entry.pinned { 30.0 } else { 18.0 };
                            if entry.pinned {
                                paint_pin_mark(
                                    ui,
                                    egui::pos2(path_right - path_galley.size().x - 12.0, rect.center().y),
                                    if selected { proj_color } else { p.muted },
                                );
                            }
                            let name_left = icon_rect.right() + 10.0;
                            let name_max_x = (rect.right() - right_reserve).max(name_left + 40.0);
                            let clip = egui::Rect::from_min_max(
                                egui::pos2(name_left, rect.top()),
                                egui::pos2(name_max_x, rect.bottom()),
                            );
                            let name_font = if selected {
                                FontId::proportional(13.0)
                            } else {
                                FontId::proportional(13.0)
                            };
                            ui.painter().with_clip_rect(clip).text(
                                egui::pos2(name_left, rect.center().y),
                                Align2::LEFT_CENTER,
                                &entry.display_name,
                                name_font,
                                if selected { p.fg } else { p.muted },
                            );
                            let tip = entry.path.clone();
                            if resp.on_hover_text(tip).clicked() {
                                self.folder = entry.path.clone();
                                self.err.clear();
                            }
                        }
                        if projects.is_empty() {
                            ui.label(RichText::new("No project folders yet. Use Browse…").size(12.0).color(p.subtle));
                        }
                    });
            });
        if !self.err.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new(&self.err).size(12.0).color(p.danger));
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let width = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
            if ui.add_sized([width, 30.0], egui::Button::new("Cancel").fill(p.hover).stroke(Stroke::NONE).corner_radius(6)).clicked() {
                self.cancel();
            }
            let launch = egui::Button::new(RichText::new("Launch").strong().color(LIGHT.fg)).fill(Color32::WHITE).stroke(Stroke::NONE).corner_radius(6);
            if ui.add_sized([width, 30.0], launch).clicked() {
                self.launch(ui);
            }
        });
    }

    fn cancel(&mut self) {
        profiles::sync(&profiles::dir(), &self.cfg);
        if let Err(e) = save(&self.cfg, &self.loaded) {
            eprintln!("ccat: could not save settings: {e}");
        }
        std::process::exit(0);
    }

}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(r) = self.claude_list.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match r {
                Ok(models) if !models.is_empty() => (self.cfg.claude_models, self.cfg.checked) = (models, now()),
                Ok(_) => {}
                Err(e) => eprintln!("ccat: could not refresh Claude models from models.dev ({e}); using the saved list"),
            }
            self.claude_list = None;
        }
        if let Some(found) = self.plans.as_ref().and_then(|rx| rx.try_recv().ok()) {
            // `merged` works per top-level field, so a stale `providers` copy would overwrite what Settings saved
            // meanwhile: start from the file, apply the plans/models, and save now instead of on Drop.
            if let Some((cfg, loaded)) = reload(&self.cfg, &self.loaded) {
                (self.cfg, self.loaded) = (cfg, loaded);
            }
            let mut changed = false;
            if let Some(p) = self.cfg.providers.iter_mut().find(|p| p.antigravity) {
                let mut models_updated = false;
                for (email, plan, models) in &found {
                    if let Some(a) = p.accounts.iter_mut().find(|a| a.email == *email) {
                        if let Some(plan) = plan.as_ref().filter(|pl| !pl.is_empty() && a.plan != **pl) {
                            a.plan = plan.clone();
                            changed = true;
                        }
                        if let Some(models) = models.as_ref().filter(|m| !m.is_empty() && a.models != **m) {
                            a.models = models.clone();
                            models_updated = true;
                            changed = true;
                        }
                    }
                }
                if models_updated {
                    antigravity::sync_provider_models(&mut p.models, &p.accounts);
                }
            }
            if changed {
                match save(&self.cfg, &self.loaded) {
                    Ok(()) => (self.loaded, self.disk) = (serde_json::to_value(&self.cfg).unwrap_or_default(), Disk::new()),
                    Err(e) => eprintln!("ccat: could not save settings: {e}"),
                }
            }
            self.plans = None;
        }
        if let Some(r) = self.release_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            if let Ok(tag) = &r {
                self.cfg.latest = tag.clone();
            }
            self.latest = Some(r);
            self.release_rx = None;
        }
        // What the Settings window saved shows here too (not while the profile menu is open).
        if self.disk.changed(self.profile.active()) {
            if let Some((cfg, loaded)) = reload(&self.cfg, &self.loaded) {
                (self.cfg, self.loaded) = (cfg, loaded);
            }
        }
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        if !popup_open && !self.profile.active() && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.cancel();
        }
        window(ui, |ui| self.launch_tab(ui, frame));
        let typing = ui.ctx().egui_wants_keyboard_input();
        if !popup_open && !typing && !self.profile.active() && ui.input(|i| i.key_pressed(Key::Enter)) {
            self.launch(ui);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        profiles::sync(&profiles::dir(), &self.cfg);
        if let Err(e) = save(&self.cfg, &self.loaded) {
            eprintln!("ccat: could not save settings: {e}");
        }
    }
}

// ---------------------------------------------------------------- tier editor

/// Which selector of a tier: its model and fallbacks in order (0 = the model), or its Claude name.
const SPOOF_ROW: usize = usize::MAX;

/// The tiers' editor: the Settings window's Models page, where a change reaches running sessions.
#[derive(Default)]
struct TierEditor {
    /// The selector whose dropdown is open: (tier, row).
    pick: Option<(usize, usize)>,
    query: String,
    focus: bool,
    /// The configuration button beside the page title, its menu and dialogs.
    bar: profiles::Bar,
    /// This frame's row labels, (tier, row, rect): where the route tree is drawn.
    at: Vec<(usize, usize, egui::Rect)>,
    /// What running sessions report (see `live`), read at most once a second.
    live: Option<(std::time::Instant, std::collections::HashMap<String, live::Tier>)>,
}

/// Left of each row's number: room for the route tree.
const GUTTER: f32 = 12.0;

/// One dropdown entry: the (provider, model) it picks, its text, a tag on the right, and an optional hover tip.
struct Choice {
    provider: String,
    model: String,
    text: String,
    tag: String,
    tip: String,
}

impl TierEditor {
    /// A dropdown, menu or dialog is up: Esc and Enter belong to it, and a popup needs room for it.
    fn active(&self) -> bool {
        self.pick.is_some() || self.bar.active()
    }

    /// One settings group per tier: its Spoofing switch, the Claude name it's shown as (while spoofing), its model and
    /// fallbacks as numbered cards in the order they're tried (arrows move one up or down), and an "Add fallback" card.
    fn rows(&mut self, ui: &mut egui::Ui, cfg: &mut Config) {
        let p = pal(ui);
        self.at.clear();
        if self.live.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(1)) {
            self.live = Some((std::time::Instant::now(), live::read(now())));
        }
        let live = self.live.as_ref().map(|l| l.1.clone()).unwrap_or_default();
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        let before = cfg.tiers.clone();
        let (names, _) = tier_names(&cfg.tiers, routed(&cfg.tiers));
        let claude = claude_choices(&cfg.claude_models, None);
        let claude_off = cfg.claude_off;
        let providers = &cfg.providers;
        let tiers = &mut cfg.tiers;
        let mut saved: Vec<(String, String)> = Vec::new();
        for (t, (tier, _, env)) in TIERS.iter().enumerate() {
            ui.label(RichText::new(*tier).size(settings::type_scale::LABEL).color(p.muted).strong()).on_hover_text(*env);
            ui.add_space(6.0);
            let family: Vec<String> = claude.iter().filter(|m| m.contains(TIERS[t].1)).cloned().collect();
            let r = &mut tiers[t];
            if r.provider.is_empty() {
                r.claude_as.clear();
            } else if r.claude_as.is_empty() || (!family.is_empty() && !family.contains(&r.claude_as)) {
                r.claude_as = family.first().cloned().unwrap_or_default();
            }
            settings::group(ui, |ui, g| {
                let w = |ui: &egui::Ui, buttons: f32| ui.available_width() - buttons * (28.0 + ui.spacing().item_spacing.x) - 16.0 - ui.spacing().item_spacing.x - 2.0;
                if !r.provider.is_empty() && !r.claude_as.is_empty() {
                    g.item(ui, |ui| {
                        let shown = self.selector(ui, t, SPOOF_ROW, "=", w(ui, 0.0), &r.claude_as.clone(), false);
                        if let Some(rect) = shown.filter(|_| self.pick == Some((t, SPOOF_ROW))) {
                            let choices: Vec<Choice> = family.iter().map(|m| Choice { provider: String::new(), model: m.clone(), text: m.clone(), tag: String::new(), tip: String::new() }).collect();
                            if let Some(c) = self.dropdown(ui, rect, &[(OFFICIAL.to_string(), choices)], ("", &r.claude_as.clone())) {
                                r.claude_as = c.model;
                            }
                        }
                        if names[t] != r.claude_as {
                            ui.label(RichText::new(format!("{} already stands for another tier; this one keeps its real id.", r.claude_as)).size(settings::type_scale::CAPTION).color(p.danger));
                        }
                    });
                }
                // The model, then the fallbacks: one numbered chain.
                let mut chain: Vec<(String, String)> = std::iter::once((r.provider.clone(), r.model.clone())).chain(r.fallbacks.iter().map(|f| (f.provider.clone(), f.model.clone()))).collect();
                let (mut remove, mut picked, mut moved, mut add) = (None, None, None, false);
                let count = chain.len();
                for (n, (provider, model)) in chain.iter().enumerate() {
                    g.item(ui, |ui| {
                        ui.horizontal(|ui| {
                            let placeholder = provider.is_empty() && model.is_empty();
                            let shown = self.selector(ui, t, n, &(n + 1).to_string(), w(ui, 3.0), &selector_text(provider, model, &claude, providers), placeholder);
                            for (icon, up, tip, on) in [(Icon::Up, true, "Move up (tried earlier)", n > 0), (Icon::Down, false, "Move down (tried later)", n + 1 < count)] {
                                if ui.add_enabled_ui(on, |ui| icon_btn(ui, icon)).inner.on_hover_text(tip).clicked() {
                                    moved = Some((n, up));
                                }
                            }
                            // Nothing to remove from a lone Default; its space stays so every selector keeps its width.
                            if count == 1 && placeholder {
                                ui.allocate_space(vec2(28.0, 28.0));
                            } else {
                                let tip = if n == 0 { "Remove (the first fallback takes its place)" } else { "Remove this fallback" };
                                if icon_btn(ui, Icon::Delete).on_hover_text(tip).clicked() {
                                    remove = Some(n);
                                }
                            }
                            if let Some(rect) = shown.filter(|_| self.pick == Some((t, n))) {
                                if let Some(c) = self.dropdown(ui, rect, &model_groups(providers, &(self.query.trim().to_string(), claude.clone()), claude_off), (provider, model)) {
                                    picked = Some((n, c));
                                }
                            }
                        });
                    });
                }
                g.setting(ui, "Add fallback", "Tried in turn when the routes above are down or out of quota.", |ui| {
                    add = settings::button(ui, "Add").clicked();
                });
                self.tree(ui, t, &chain, live.get(TIERS[t].1));
                if add {
                    chain.push((String::new(), String::new()));
                    self.open(t, chain.len() - 1);
                }
                if let Some((n, c)) = picked {
                    if !c.provider.is_empty() && !c.model.is_empty() {
                        saved.push((c.provider.clone(), c.model.clone()));
                    }
                    chain[n] = (c.provider, c.model);
                    self.pick = None;
                }
                if let Some((n, up)) = moved {
                    shift(&mut chain, n, up);
                    self.pick = None;
                }
                if let Some(n) = remove {
                    chain.remove(n);
                    if chain.is_empty() {
                        chain.push((String::new(), String::new())); // back to Claude Code's own pick
                    }
                    self.pick = None;
                }
                (r.provider, r.model) = chain[0].clone();
                if r.provider.is_empty() {
                    r.claude_as.clear();
                } else if r.claude_as.is_empty() || (!family.is_empty() && !family.contains(&r.claude_as)) {
                    r.claude_as = family.first().cloned().unwrap_or_default();
                }
                r.fallbacks = chain[1..].iter().map(|(provider, model)| Fallback { provider: provider.clone(), model: model.clone() }).collect();
            });
        }
        // A typed id stays on offer under its provider (grouped Antigravity base models are derived virtually).
        for (provider, model) in saved {
            if let Some(p) = cfg.providers.iter_mut().find(|p| p.name == provider) {
                if !p.models.contains(&model) && !p.custom.contains(&model) && !(p.antigravity && antigravity::is_effort_base(&p.models, &model)) {
                    p.custom.push(model);
                }
            }
        }
        // The applied configuration follows, so switching away and back finds the edit.
        if cfg.tiers != before {
            profiles::sync(&profiles::dir(), cfg);
        }
    }

    /// Tier `t`'s route tree in the gutter: from its Claude name (or its first route) to each route, the branch that
    /// served its last request (in a running session, the last 15 minutes) in the accent colour, an orange dot on each
    /// route a held request waits for (the usage window says what for, at its bottom).
    fn tree(&self, ui: &mut egui::Ui, t: usize, chain: &[(String, String)], lt: Option<&live::Tier>) {
        let p = pal(ui);
        let rect = |row: usize| self.at.iter().find(|(tt, r, _)| *tt == t && *r == row).map(|x| x.2);
        let rows: Vec<egui::Rect> = (0..chain.len()).filter_map(rect).collect();
        let row_of = |h: &live::Hop| chain.iter().position(|(pv, m)| live::matches(h, pv, m));
        let held = lt.filter(|l| l.held > 0);
        // A tier that is waiting isn't running anything: no branch lit.
        let active = lt.filter(|_| held.is_none()).and_then(|l| l.used.as_ref()).and_then(row_of);
        let waiting: Vec<usize> = held.map(|l| l.waiting.iter().filter_map(|(h, _)| row_of(h)).collect()).unwrap_or_default();
        let orange = hex(0xe08a2e);
        if let (Some(root), Some(last)) = (rect(SPOOF_ROW).or(rows.first().copied()), rows.last()) {
            if rows.len() > 1 || root != rows[0] {
                let (x, end) = (root.left() - GUTTER + 3.0, root.left() - 3.0);
                let (grey, lit) = (Stroke::new(1.5, p.border_strong), Stroke::new(2.0, p.accent));
                let pt = ui.painter();
                pt.line_segment([egui::pos2(x, root.center().y), egui::pos2(x, last.center().y)], grey);
                for r in rows.iter().chain((root != rows[0]).then_some(&root)) {
                    pt.line_segment([egui::pos2(x, r.center().y), egui::pos2(end, r.center().y)], grey);
                }
                if let Some(n) = active {
                    let y = rows[n].center().y;
                    for seg in [[egui::pos2(x, root.center().y), egui::pos2(x, y)], [egui::pos2(x, y), egui::pos2(end, y)], [egui::pos2(x, root.center().y), egui::pos2(end, root.center().y)]] {
                        pt.line_segment(seg, lit);
                    }
                }
                for n in &waiting {
                    let center = egui::pos2(end, rows[*n].center().y);
                    pt.circle_filled(center, 3.0, orange);
                    if let Some(l) = held {
                        let dot_rect = egui::Rect::from_center_size(center, egui::vec2(14.0, 14.0));
                        ui.interact(dot_rect, ui.id().with(("waiting_dot", t, *n)), egui::Sense::hover())
                            .on_hover_text(format!("Waiting at usage limits: {}", live::waits(l, now())));
                    }
                }
            }
        }
    }

    fn open(&mut self, t: usize, row: usize) {
        (self.pick, self.focus) = (Some((t, row)), true);
        self.query.clear();
    }

    /// A numbered row's selector; clicking toggles its dropdown. Returns its rect while that dropdown is open.
    #[allow(clippy::too_many_arguments)]
    fn selector(&mut self, ui: &mut egui::Ui, t: usize, row: usize, label: &str, w: f32, text: &str, placeholder: bool) -> Option<egui::Rect> {
        let p = pal(ui);
        let mut open = None;
        ui.horizontal(|ui| {
            ui.add_space(GUTTER);
            let at = ui.add_sized([16.0, ui.spacing().interact_size.y], egui::Label::new(RichText::new(label).size(12.5).color(p.subtle))).rect;
            self.at.push((t, row, at));
            let resp = picker_btn(ui, w - GUTTER - ui.spacing().item_spacing.x, text, placeholder);
            if resp.clicked() {
                if self.pick == Some((t, row)) {
                    self.pick = None;
                } else {
                    self.open(t, row);
                }
            }
            open = (self.pick == Some((t, row))).then_some(resp.rect);
        });
        open
    }

    /// The open selector's list, under it: a search box, then the choices grouped by provider. Returns the choice
    /// clicked (or the first one on Enter); closes on a click elsewhere or Esc.
    fn dropdown(&mut self, ui: &egui::Ui, anchor: egui::Rect, groups: &[(String, Vec<Choice>)], cur: (&str, &str)) -> Option<Choice> {
        let p = pal(ui);
        let mut chosen: Option<Choice> = None;
        let q = self.query.trim().to_lowercase();
        // Below the selector, or above it when there's more room there; the list shrinks to fit.
        let screen = ui.ctx().content_rect();
        let (below, above) = (screen.bottom() - anchor.bottom() - 8.0, anchor.top() - screen.top() - 8.0);
        let (pos, pivot, room) = if below >= 260.0 || below >= above {
            (anchor.left_bottom() + vec2(0.0, 4.0), Align2::LEFT_TOP, below)
        } else {
            (anchor.left_top() - vec2(0.0, 4.0), Align2::LEFT_BOTTOM, above)
        };
        let list_h = (room - 70.0).clamp(90.0, 300.0);
        let area = egui::Area::new(ui.id().with("tier-dropdown"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .pivot(pivot)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                popup_frame(p).show(ui, |ui| {
                    settings::style(ui);
                    ui.visuals_mut().extreme_bg_color = p.item;
                    ui.set_width(anchor.width() - 16.0);
                    let te = ui.add(TextEdit::singleline(&mut self.query).margin(crate::INPUT_PADDING).hint_text("Search for models, or type an id").desired_width(f32::INFINITY));
                    if self.focus {
                        te.request_focus();
                        self.focus = false;
                    }
                    let enter = te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.add_space(4.0);
                    let mut first: Option<&Choice> = None;
                    egui::ScrollArea::vertical().max_height(list_h).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for (group, choices) in groups {
                            let shown: Vec<&Choice> = choices.iter().filter(|c| q.is_empty() || c.text.to_lowercase().contains(&q) || c.model.to_lowercase().contains(&q) || c.tag == "custom").collect();
                            if shown.is_empty() {
                                continue;
                            }
                            ui.add_space(6.0);
                            ui.label(RichText::new(providers::label(group)).size(11.5).color(p.subtle));
                            for c in shown {
                                first.get_or_insert(c);
                                let checked = (c.provider.as_str(), c.model.as_str()) == cur;
                                let row = pick_row(ui, checked, &c.text, !c.model.is_empty(), &c.tag);
                                let hover = match (c.text != c.model && !c.model.is_empty(), !c.tip.is_empty()) {
                                    (true, true) => format!("{}\n{}", c.model, c.tip),
                                    (true, false) => c.model.clone(),
                                    (false, true) => c.tip.clone(),
                                    (false, false) => String::new(),
                                };
                                let row = if hover.is_empty() { row } else { row.on_hover_text(hover) };
                                if row.clicked() {
                                    chosen = Some(Choice { provider: c.provider.clone(), model: c.model.clone(), text: String::new(), tag: String::new(), tip: String::new() });
                                }
                            }
                        }
                        if first.is_none() {
                            hint(ui, "No models. Fetch a provider's list in Providers, or type an id.");
                        }
                    });
                    if enter && chosen.is_none() {
                        chosen = first.map(|c| Choice { provider: c.provider.clone(), model: c.model.clone(), text: String::new(), tag: String::new(), tip: String::new() });
                    }
                });
            });
        let click_elsewhere = ui.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|at| !area.response.rect.contains(at) && !anchor.contains(at)));
        if click_elsewhere || ui.input(|i| i.key_pressed(Key::Escape)) {
            self.pick = None;
        }
        // A custom id is only offered under each provider while typing; it's remembered with that provider.
        chosen
    }
}

/// Moves row `n` one place up (earlier, towards the primary) or down; false when it is already at that end.
fn shift<T>(rows: &mut [T], n: usize, up: bool) -> bool {
    let to = if up { n.checked_sub(1) } else { Some(n + 1).filter(|&m| m < rows.len()) };
    match to.filter(|_| n < rows.len()) {
        Some(m) => {
            rows.swap(n, m);
            true
        }
        None => false,
    }
}

/// The selector tag of a model that costs nothing to run (drawn as a green badge by `pick_row`).
const FREE: &str = "Free";

/// Whether a provider's model is free by its name (OpenRouter's `:free`, the `-free` others use). Ollama Cloud has
/// none: every cloud model is billed per token (ollama.com/pricing). OpenCode's free tier serves only free ones.
fn free(p: &Provider, model: &str) -> bool {
    p.is_opencode() || providers::openai::is_free(model)
}

/// Every model the selectors offer, by provider: Claude first (Claude Code's own pick, then the Claude models),
/// then each provider's fetched and custom models. `typed` is offered on every non-Claude provider as a custom id.
/// Providers turned off are left out; so are the Claude models while `claude_off` (Default is Claude Code's own
/// pick and always stays).
fn model_groups(providers: &[Provider], typed_and_claude: &(String, Vec<String>), claude_off: bool) -> Vec<(String, Vec<Choice>)> {
    let (typed, claude) = typed_and_claude;
    let mut groups = vec![(
        OFFICIAL.to_string(),
        std::iter::once(Choice { provider: String::new(), model: String::new(), text: "Default".into(), tag: String::new(), tip: String::new() })
            .chain(claude.iter().filter(|m| !claude_off && !common::is_disabled_model(m)).map(|m| Choice { provider: String::new(), model: m.clone(), text: m.clone(), tag: String::new(), tip: String::new() }))
            .collect(),
    )];
    for p in providers.iter().filter(|p| !p.disabled) {
        // ChatGPT models show their display name; the slug is on hover.
        let shown = |m: &String| p.chatgpt_models.iter().find(|x| x.slug == *m).map(|x| x.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| m.clone());
        let is_ag_effort_base = |id: &str| p.antigravity && antigravity::is_effort_base(&p.models, id);
        let effort_map: std::collections::HashMap<String, Vec<(&'static str, String)>> = if p.antigravity {
            antigravity::effort_groups(&p.models).into_iter().collect()
        } else {
            std::collections::HashMap::new()
        };
        let listed: Vec<String> = if p.antigravity && !effort_map.is_empty() {
            let mut all = p.models.clone();
            all.extend(effort_map.keys().cloned());
            all.retain(|m| !common::is_disabled_model(m));
            all.sort();
            all.dedup();
            all
        } else {
            p.models.iter().filter(|m| !common::is_disabled_model(m)).cloned().collect()
        };
        let mut choices: Vec<Choice> = listed
            .iter()
            .map(|m| {
                let (tag, tip) = if let Some(variants) = effort_map.get(m) {
                    antigravity::effort_group_badge(&p.accounts, m, variants)
                } else if p.antigravity {
                    antigravity::model_badge(&p.accounts, m)
                } else if free(p, m) {
                    (FREE.into(), String::new())
                } else {
                    (String::new(), String::new())
                };
                Choice { provider: p.name.clone(), model: m.clone(), text: shown(m), tag, tip }
            })
            .collect();
        choices.extend(p.custom.iter().filter(|c| !common::is_disabled_model(c) && !p.models.contains(c) && !is_ag_effort_base(c)).map(|m| {
            let (tag, tip) = if free(p, m) {
                (FREE.into(), String::new())
            } else if p.antigravity {
                let (cov, tip) = antigravity::model_badge(&p.accounts, m);
                let tag = if cov.is_empty() { "saved".into() } else { cov };
                let tip = if tip.is_empty() { "Saved custom id".into() } else { tip };
                (tag, tip)
            } else {
                ("saved".into(), String::new())
            };
            Choice { provider: p.name.clone(), model: m.clone(), text: m.clone(), tag, tip }
        }));
        if !typed.is_empty() && !common::is_disabled_model(typed) && !p.models.contains(typed) && !p.custom.contains(typed) && !is_ag_effort_base(typed) {
            let (tag, tip) = if p.antigravity {
                let (_, tip) = antigravity::model_badge(&p.accounts, typed);
                ("custom".into(), tip)
            } else {
                ("custom".into(), String::new())
            };
            choices.push(Choice { provider: p.name.clone(), model: typed.clone(), text: format!("Use “{typed}”"), tag, tip });
        }
        groups.push((p.name.clone(), choices));
    }
    groups
}

// ---------------------------------------------------------------- main / spawn

/// The window/taskbar icon: the repo logo, decoded once.
fn app_icon() -> Arc<egui::IconData> {
    static ICON: std::sync::OnceLock<Arc<egui::IconData>> = std::sync::OnceLock::new();
    ICON.get_or_init(|| Arc::new(eframe::icon_data::from_png_bytes(include_bytes!("../icon.png")).expect("icon.png is a valid PNG"))).clone()
}

/// True on Linux without a display (or with `CCAT_NO_GUI` set): ccat has no window to open there.
fn headless() -> bool {
    cfg!(all(unix, not(target_os = "macos")))
        && (std::env::var_os("CCAT_NO_GUI").is_some() || (std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none()))
}

fn forwarded_args() -> Vec<std::ffi::OsString> {
    std::env::args_os().skip(1).collect()
}

fn main() {
    let _ = usage::exe_path(); // remembered before an install can rename this exe
    // Everything else is forwarded to claude, so these are the only flags ccat keeps for itself
    // (the usage and settings ones are internal: the tray helper and its windows).
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => return println!("ccat {}", &VERSION[1..]),
        #[cfg(any(windows, target_os = "macos"))]
        Some(usage::TRAY_FLAG) => return usage::run_tray(),
        Some(usage::POPUP_FLAG) => {
            let at = |i| std::env::args().nth(i).and_then(|x| x.parse().ok()).unwrap_or(f64::MAX);
            return usage::run_popup((at(2), at(3)));
        }
        Some(usage::SETTINGS_FLAG) => {
            return settings::run(std::env::args().nth(2));
        }
        _ => usage::ensure_tray(),
    }
    let cwd =std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
    // No display (an SSH session, a server): no launcher window; the saved config and this folder are the launch.
    if headless() {
        let (cfg, _) = load();
        let (tiers, providers, claude_models) = (cfg.tiers.clone(), cfg.providers.clone(), cfg.claude_models.clone());
        let claude_args = orchestrator::launch_args(&cfg, &forwarded_args()).unwrap_or_else(|error| {
            eprintln!("ccat: {error}");
            std::process::exit(1);
        });
        let launch = Launch {
            tiers,
            providers,
            claude_models,
            claude_off: cfg.claude_off,
            folder: cwd.clone(),
            bypass: cfg.bypass,
            claude_args,
            fail_on_limit: cfg.fail_on_limit,
            no_paid_fallback: cfg.no_paid_fallback,
            compress_tool_results: cfg.compress_tool_results,
            compact_window: cfg.compact_window,
            hold_hours: cfg.hold_hours,
            no_effort_models: cfg.no_effort_models.clone(),
            https_proxy: cfg.https_proxy,
        };
        usage::spawn_refresher();
        return run_claude(launch, &cwd);
    }
    let out = Arc::new(Mutex::new(None));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ccat")
            .with_icon(app_icon())
            .with_decorations(false) // titlebar is drawn by App::titlebar
            .with_resizable(false)
            .with_inner_size([420.0, 420.0]),
        centered: true,
        ..Default::default()
    };
    let (app_out, app_cwd) = (out.clone(), cwd.clone());
    let result = eframe::run_native(
        "ccat",
        options,
        Box::new(move |cc| {
            setup(&cc.egui_ctx);
            let (mut cfg, loaded) = load();
            profiles::ensure(&profiles::dir(), &mut cfg);
            Ok(Box::new(App::new((cfg, loaded), app_cwd, app_out, &cc.egui_ctx)))
        }),
    );
    if let Err(e) = result {
        eprintln!("ccat: could not open window: {e}");
        return;
    }
    let Some(launch) = out.lock().unwrap().take() else { return };
    run_claude(launch, &cwd);
}


/// What `claude` gets for a launch. A routed launch has started the proxy, which lives as long as this process.
struct Prepared {
    env: Vec<(&'static str, String)>,
    overrides: serde_json::Map<String, serde_json::Value>,
    /// The proxy's MCP endpoint (Antigravity tools) as inline JSON: no file to leave behind when a terminal
    /// is closed mid-session (a file per launch used to pile up next to the config).
    mcp_config: Option<String>,
    names: [String; 4],
    routed: bool,
    uses_ag: bool,
}

/// Where a tier's requests go in the proxy and the model they run there; `None` when that can't be served (a
/// provider gone, no model, no key or account). `sent` is the name Claude Code sends for the tier (fixed at launch).
fn target(provider: &str, model: &str, providers: &[Provider], claude_models: &[String], t: usize, sent: &str) -> Option<(proxy::Upstream, String)> {
    // An OpenAI-compatible endpoint's ids are sent as given (OpenRouter's `anthropic/…`).
    let openai = providers.iter().any(|p| p.name == provider && (p.openai || p.is_opencode()));
    let model = if openai { model.trim().to_string() } else { bare_id(model) };
    let model = model.split('[').next().unwrap_or("").trim().to_string();
    if common::is_disabled_model(&model) {
        return None;
    }
    if provider.is_empty() {
        // Claude Code's pick: the Claude name it sends, unless the tier sends a name only ccat knows (it ran on
        // another provider at launch); then the newest Claude model of the tier's family.
        let model = match model.is_empty() {
            true if sent.is_empty() || (sent.starts_with("claude-") && !sent.contains('@')) => String::new(),
            true => claude_choices(claude_models, Some(t)).into_iter().next()?,
            false => model,
        };
        return Some((proxy::Upstream::Official, model));
    }
    let p = providers.iter().find(|p| p.name == provider)?;
    match () {
        _ if p.disabled || model.is_empty() => None,
        _ if p.antigravity && (p.accounts.iter().all(|a| a.disabled) || !antigravity::any_enabled_supports(&p.accounts, &model)) => None,
        _ if p.antigravity => Some((proxy::Upstream::Antigravity, model)),
        _ if p.chatgpt => p.chatgpt_accounts.iter().any(|a| a.usable()).then_some((proxy::Upstream::ChatGPT, model)),
        _ if p.ollama => (!p.key.trim().is_empty()).then(|| (proxy::Upstream::Ollama { url: p.url.clone(), key: p.key.trim().to_string() }, model)),
        _ if p.is_opencode() => (!p.url.trim().is_empty()).then(|| (proxy::Upstream::OpenAi { name: p.name.clone(), url: p.url.clone(), key: String::new(), free: true, egress: Some(p.opencode_egress.clone()) }, model)),
        _ if p.gemini_web => Some((proxy::Upstream::GeminiWeb, model)),
        // Kiro's ids carry dots (`claude-sonnet-4.6`) and are sent as listed.
        _ if p.kiro => {
            let has_acct = !p.key.trim().is_empty() || p.kiro_accounts.iter().any(|a| !a.disabled);
            has_acct.then(|| {
                let meta = p.kiro_models.iter().find(|m| m.id == model).cloned();
                (proxy::Upstream::Kiro { key: p.key.trim().to_string(), meta }, model)
            })
        }
        _ if p.url.trim().is_empty() || p.key.trim().is_empty() => None,
        _ if p.openai => Some((proxy::Upstream::OpenAi { name: p.name.clone(), url: p.url.clone(), key: p.key.trim().to_string(), free: false, egress: None }, model)),
        _ => Some((proxy::Upstream::Endpoint { name: p.name.clone(), url: p.url.clone(), key: p.key.trim().to_string() }, model)),
    }
}

/// Points the proxy's routes at `tiers`, keeping the names Claude Code sends. A tier that can't be served keeps
/// what it had; those tiers come back, by name. Fallbacks that can't be served are dropped, official Claude
/// ones too while `claude_off`.
fn retarget(routes: &mut [proxy::Route], tiers: &[Route; 4], providers: &[Provider], claude_models: &[String], claude_off: bool) -> Vec<&'static str> {
    let mut bad = Vec::new();
    for (t, (route, r)) in routes.iter_mut().zip(tiers).enumerate() {
        let sent = route.names.first().cloned().unwrap_or_default();
        match target(&r.provider, &r.model, providers, claude_models, t, &sent) {
            Some((up, model)) => (route.upstream, route.model) = (up, model),
            None => bad.push(TIERS[t].0),
        }
        route.fallbacks = r.fallbacks.iter().filter(|f| !(claude_off && f.provider.is_empty())).filter_map(|f| target(&f.provider, &f.model, providers, claude_models, t, &sent)).collect();
    }
    bad
}

/// Watches the config while a routed session runs: a model switched in ccat (Settings) reaches this
/// session's next request, and a Google account signed in joins its pool.
fn follow_config(px: &proxy::Proxy, no_claude: bool) {
    let (routes, disabled, chatgpt, chatgpt_models, fail_on_limit, no_paid_fallback, compress_tool_results, no_effort_models) = (px.routes.clone(), px.disabled.clone(), px.chatgpt.clone(), px.chatgpt_models.clone(), px.fail_on_limit.clone(), px.no_paid_fallback.clone(), px.compress_tool_results.clone(), px.no_effort_models.clone());
    let stamp = || fs::metadata(config_path()).and_then(|m| m.modified()).ok();
    let profiles_stamp = move || {
        no_claude.then(|| fs::read_dir(profiles::dir()).ok().map(|d| d.flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok()).max())).flatten()
    };
    let usage_stamp = || fs::metadata(config_path().with_file_name("usage.json")).and_then(|m| m.modified()).ok();
    let flags_stamp = || fs::metadata(config_path().with_file_name("antigravity-flags.json")).and_then(|m| m.modified()).ok();
    let retry_stamp = || fs::metadata(live::retry_path()).and_then(|m| m.modified()).ok();
    let px = px.clone();
    let mut seen = stamp();
    std::thread::spawn(move || {
        let (mut prof_seen, mut usage_seen, mut flags_seen, mut beat) = (profiles_stamp(), None, flags_stamp(), 0u32);
        let mut retry_seen = retry_stamp();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            // A minute's heartbeat, so the usage window knows this session still runs.
            beat += 1;
            if beat % 30 == 1 {
                px.heartbeat();
            }
            // The tray refreshes usage every few minutes: a reset it sees puts the route back at once.
            if usage_stamp() != usage_seen {
                usage_seen = usage_stamp();
                px.recheck(&usage::load_usage());
            }
            // A flag cleared in Settings (or raised by another session), or Retry in the usage window: held requests try now.
            if flags_stamp() != flags_seen || retry_stamp() != retry_seen {
                (flags_seen, retry_seen) = (flags_stamp(), retry_stamp());
                px.reload_flags();
            }
            let p_now = profiles_stamp();
            let current = stamp();
            if current == seen && p_now == prof_seen {
                continue;
            }
            seen = current;
            prof_seen = p_now;
            // Read only: never move the user's config aside from a background thread.
            let Some(cfg) = fs::read_to_string(config_path()).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).map(from_raw) else { continue };
            let tiers = if no_claude { gateway::tiers(&cfg) } else { cfg.tiers.clone() };
            let mut next = routes.read().unwrap().clone();
            let bad = retarget(&mut next, &tiers, &cfg.providers, &cfg.claude_models, cfg.claude_off || no_claude);
            *disabled.write().unwrap() = off_accounts(&cfg.providers);
            px.add_accounts(cfg.providers.iter().find(|p| p.antigravity).map_or(&[], |p| &p.accounts));
            let gpt = cfg.providers.iter().find(|p| p.chatgpt);
            *chatgpt.write().unwrap() = gpt.map(|p| p.chatgpt_accounts.clone()).unwrap_or_default();
            *chatgpt_models.write().unwrap() = gpt.map(|p| p.chatgpt_models.clone()).unwrap_or_default();
            px.set_ag_legacy(cfg.providers.iter().any(|p| p.antigravity && p.ag_legacy));
            let kiro_accts = cfg.providers.iter().find(|p| p.kiro).map(|p| p.kiro_accounts.as_slice()).unwrap_or(&[]);
            px.set_kiro_accounts(kiro_accts);
            let hold_changed = fail_on_limit.swap(cfg.fail_on_limit, std::sync::atomic::Ordering::Relaxed) != cfg.fail_on_limit;
            let paid_changed = no_paid_fallback.swap(cfg.no_paid_fallback, std::sync::atomic::Ordering::Relaxed) != cfg.no_paid_fallback;
            compress_tool_results.store(cfg.compress_tool_results, std::sync::atomic::Ordering::Relaxed);
            *no_effort_models.write().unwrap() = effort_disabled_set(&cfg.no_effort_models);
            let mut routes_changed = false;
            for (old, new) in routes.read().unwrap().iter().zip(&next) {
                if (&old.upstream, &old.model, &old.fallbacks) != (&new.upstream, &new.model, &new.fallbacks) {
                    routes_changed = true;
                    common::log(&format!("{} now runs {} on {:?}", old.tier, new.model, new.upstream)); // Debug names the provider, never its key
                }
            }
            if !bad.is_empty() {
                common::log(&format!("settings changed, but {} can't be served as set; kept as they were", bad.join(", ")));
            }
            *routes.write().unwrap() = next;
            if routes_changed || hold_changed || paid_changed {
                px.wake_held_requests();
            }
        }
    });
}

/// `CLAUDE_CODE_AUTO_COMPACT_WINDOW` for a routed launch showing a non-Claude model under a Claude name (a non-empty
/// `overrides`): Claude Code would size that session by the Claude model's window. `user_set`: the user's own env has it.
fn compact_window(window: u64, routed: bool, overrides: &serde_json::Map<String, serde_json::Value>, user_set: bool) -> Option<String> {
    (routed && window > 0 && !overrides.is_empty() && !user_set).then(|| window.clamp(100_000, 1_000_000).to_string())
}

/// `API_TIMEOUT_MS` for a routed launch: the hold time while limits are waited out; `None` leaves the environment's.
fn api_timeout(fail_on_limit: bool, hold_hours: u64) -> Option<String> {
    (!fail_on_limit && hold_hours > 0).then(|| (hold_hours.min(24 * 365) * 3600 * 1000).to_string())
}

/// Starts the proxy on `routes` (already targeted) with the routing switches (wait out limits off, no paid fallback,
/// compress tool output), and has it follow the config (see `follow_config`). `no_claude`: Claude fallbacks are
/// dropped then and later (the gateway has no Claude Code login).
fn start_proxy(providers: &[Provider], (fail_on_limit, no_paid_fallback, compress): (bool, bool, bool), no_effort_models: &[String], routes: Vec<proxy::Route>, folder: PathBuf, no_claude: bool) -> std::io::Result<proxy::Proxy> {
    // Every account, used or not at launch: a tier can be switched to Antigravity while the session runs, and
    // an account turned on again joins (one signed in later joins too, see `follow_config`). Those turned off are
    // told to the pool, which skips them.
    let mut accounts = providers.iter().find(|p| p.antigravity).map(|p| p.accounts.clone()).unwrap_or_default();
    // Launched before the launcher learned every plan/model list: ask now, in parallel (it orders & scopes routing).
    std::thread::scope(|s| {
        let asks: Vec<_> = accounts
            .iter_mut()
            .filter(|a| !a.disabled && (a.plan.is_empty() || a.models.is_empty()))
            .map(|a| {
                s.spawn(move || {
                    if let Ok((plan, models)) = antigravity::inspect_missing(a) {
                        if let Some(p) = plan {
                            a.plan = p;
                        }
                        if let Some(m) = models {
                            a.models = m;
                        }
                    }
                })
            })
            .collect();
        asks.into_iter().for_each(|h| drop(h.join()));
    });
    let gpt = providers.iter().find(|p| p.chatgpt);
    let (gpt_accounts, gpt_models) = gpt.map(|p| (p.chatgpt_accounts.clone(), p.chatgpt_models.clone())).unwrap_or_default();
    let px = proxy::start(accounts, gpt_accounts, gpt_models, routes, folder)?;
    *px.disabled.write().unwrap() = off_accounts(providers);
    *px.no_effort_models.write().unwrap() = effort_disabled_set(no_effort_models);
    px.set_ag_legacy(providers.iter().any(|p| p.antigravity && p.ag_legacy));
    let kiro_accts = providers.iter().find(|p| p.kiro).map(|p| p.kiro_accounts.as_slice()).unwrap_or(&[]);
    px.set_kiro_accounts(kiro_accts);
    px.fail_on_limit.store(fail_on_limit, std::sync::atomic::Ordering::Relaxed);
    px.no_paid_fallback.store(no_paid_fallback, std::sync::atomic::Ordering::Relaxed);
    px.compress_tool_results.store(compress, std::sync::atomic::Ordering::Relaxed);
    follow_config(&px, no_claude);
    Ok(px)
}

fn ag_mcp_json(px: &proxy::Proxy) -> String {
    serde_json::json!({ "mcpServers": { "antigravity": {
        "type": "http", "url": format!("{}/mcp", px.url), "headers": { "Authorization": format!("Bearer {}", px.token) },
    } } })
    .to_string()
}

fn merged_no_proxy(existing: Option<&str>) -> String {
    let mut items: Vec<String> = existing
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    for host in ["127.0.0.1", "localhost", "::1"] {
        if !items.iter().any(|h| h.eq_ignore_ascii_case(host)) {
            items.push(host.to_string());
        }
    }
    items.join(",")
}

fn prepare(l: &Launch, folder: &str) -> Result<Prepared, String> {
    let routed = routed(&l.tiers);
    let (names, overrides) = tier_names(&l.tiers, routed);
    let provider = |r: &Route| l.providers.iter().find(|p| !r.provider.is_empty() && p.name == r.provider);
    let uses_ag = l.tiers.iter().any(|r| provider(r).is_some_and(|p| p.antigravity));
    let has_ag = l.providers.iter().any(|p| p.antigravity && !p.disabled && p.accounts.iter().any(|a| !a.disabled));

    let mut env: Vec<(&'static str, String)> = TIERS.iter().zip(&names).filter(|(_, n)| !n.is_empty()).map(|((_, _, var), n)| (*var, n.clone())).collect();
    // Disable Claude Code's experimental Code Mode on every ccat launch so Remote Control stays available and sessions stay portable.
    env.push(("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "0".into()));
    let mut mcp_config = None;
    if let Some(w) = compact_window(l.compact_window, routed, &overrides, std::env::var_os("CLAUDE_CODE_AUTO_COMPACT_WINDOW").is_some()) {
        env.push(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", w));
    }
    if routed {
        let stripped = |n: &str| n.split('[').next().unwrap_or("").trim().to_string();
        let mut routes: Vec<proxy::Route> = (0..TIERS.len())
            .map(|t| {
                // What Claude Code sends for this tier: the override target of a spoofed tier, else its name.
                let sent = overrides.get(&names[t]).and_then(|v| v.as_str()).map_or_else(|| stripped(&names[t]), String::from);
                let spoof = overrides.contains_key(&names[t]).then(|| names[t].clone());
                let names = [Some(sent), spoof].into_iter().flatten().filter(|n| !n.is_empty()).collect();
                proxy::Route { tier: TIERS[t].1, names, upstream: proxy::Upstream::Official, model: String::new(), fallbacks: Vec::new() }
            })
            .collect();
        let bad = retarget(&mut routes, &l.tiers, &l.providers, &l.claude_models, l.claude_off);
        if !bad.is_empty() {
            return Err(format!("{} can't be served as set; check it in ccat", bad.join(", ")));
        }
        {
            match start_proxy(&l.providers, (l.fail_on_limit, l.no_paid_fallback, l.compress_tool_results), &l.no_effort_models, routes, PathBuf::from(folder), false) {
                Ok(px) => {
                    // A request held at a usage limit can wait for hours: Claude Code mustn't give up on it after its
                    // usual 10 minutes, nor after a shorter timeout inherited from the environment.
                    if let Some(ms) = api_timeout(l.fail_on_limit, l.hold_hours) {
                        env.push(("API_TIMEOUT_MS", ms));
                    }
                    if uses_ag || has_ag {
                        mcp_config = Some(ag_mcp_json(&px));
                    }
                    // The token rides in a header of its own: Claude tiers need Claude Code's login in `authorization`,
                    // and any tier may become one while the session runs. Without a login, the token stands in.
                    let mine = std::env::var("ANTHROPIC_CUSTOM_HEADERS").ok().filter(|h| !h.trim().is_empty()).map_or(String::new(), |h| h + "\n");
                    env.push(("ANTHROPIC_CUSTOM_HEADERS", format!("{mine}x-ccat-token: {}", px.token)));
                    if !providers::claude::claude_set_up() {
                        env.push(("ANTHROPIC_AUTH_TOKEN", px.token.clone()));
                    }
                    if l.https_proxy {
                        let ca_cert = px.enable_https_proxy(None).map_err(|e| format!("could not initialize HTTPS proxy CA: {e}"))?;
                        env.push(("HTTPS_PROXY", px.url.clone()));
                        env.push(("https_proxy", px.url.clone()));
                        env.push(("NODE_EXTRA_CA_CERTS", ca_cert.to_string_lossy().into_owned()));
                        let existing_np = std::env::var("NO_PROXY").ok().or_else(|| std::env::var("no_proxy").ok());
                        let np = merged_no_proxy(existing_np.as_deref());
                        env.push(("NO_PROXY", np.clone()));
                        env.push(("no_proxy", np));
                    } else {
                        env.push(("ANTHROPIC_BASE_URL", px.url.clone()));
                    }
                }
                Err(e) => return Err(format!("could not start the local proxy: {e}")),
            }
        }
    } else if has_ag {
        if let Ok(px) = start_proxy(&l.providers, (l.fail_on_limit, l.no_paid_fallback, l.compress_tool_results), &l.no_effort_models, Vec::new(), PathBuf::from(folder), false) {
            mcp_config = Some(ag_mcp_json(&px));
        }
    }
    Ok(Prepared { env, overrides, mcp_config, names, routed, uses_ag })
}

fn claude_settings(overrides: &serde_json::Map<String, serde_json::Value>, env: &[(&str, String)]) -> serde_json::Value {
    let mut settings = serde_json::json!({});
    if !overrides.is_empty() { settings["modelOverrides"] = serde_json::json!(overrides); }
    // Claude settings can override inherited env; pin selected launch vars (when set) without touching HTTPS_PROXY mode's base URL.
    let mut pinned = serde_json::Map::new();
    for (k, v) in env.iter().filter(|(key, _)| ["ANTHROPIC_BASE_URL", "CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "API_TIMEOUT_MS"].contains(key)) {
        pinned.insert((*k).to_string(), v.clone().into());
    }
    if !pinned.is_empty() {
        settings["env"] = serde_json::Value::Object(pinned);
    }
    settings
}

fn run_claude(l: Launch, cwd: &str) {
    let folder = if l.folder.is_empty() { cwd.to_string() } else { l.folder.clone() };
    let Prepared { env, overrides, mcp_config, names, routed, uses_ag } = prepare(&l, &folder).unwrap_or_else(|e| {
        eprintln!("ccat: {e}");
        std::process::exit(1);
    });

    if l.tiers.iter().all(|r| *r == Route::default()) {
        eprintln!("ccat → Claude (default) · {folder}");
    } else {
        eprintln!("ccat → {folder}");
        for (t, r) in l.tiers.iter().enumerate() {
            let shown = if names[t].is_empty() || names[t] == bare_id(&r.model) { String::new() } else { format!(" as {}", names[t]) };
            eprintln!("       {:<6} {}{shown}", TIERS[t].0, route_text(r));
        }
    }
    if routed && l.https_proxy {
        if let Some((_, ca)) = env.iter().find(|(k, _)| *k == "NODE_EXTRA_CA_CERTS") {
            eprintln!("       HTTPS proxy mode: active (Remote Control preserved; CA at {ca})");
        }
    }
    if routed {
        eprintln!("       proxy log: {}", common::log_path().display());
    }
    if uses_ag {
        eprintln!("       Antigravity extras: WebSearch → Google Search, MCP tool mcp__antigravity__generate_image");
    } else if mcp_config.is_some() {
        eprintln!("       Antigravity MCP: mcp__antigravity__generate_image");
    }

    let build = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.current_dir(&folder);
        if l.bypass {
            cmd.arg("--dangerously-skip-permissions");
        }
        let settings = claude_settings(&overrides, &env);
        if settings.as_object().is_some_and(|s| !s.is_empty()) {
            cmd.arg("--settings").arg(settings.to_string());
        }
        cmd.args(&l.claude_args);
        cmd.args(forwarded_args()); // `ccat --resume` → `claude --resume`
        // Last on purpose: `--mcp-config` is variadic and would swallow a positional prompt that followed it.
        if let Some(json) = &mcp_config {
            cmd.arg("--mcp-config").arg(json);
        }
        if env.iter().any(|(k, _)| *k == "ANTHROPIC_AUTH_TOKEN") {
            cmd.env_remove("ANTHROPIC_API_KEY"); // would win over AUTH_TOKEN and trigger the key-approval prompt
        }
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        cmd
    };

    // Keep the parent alive for plain sessions too: its OS lock identifies an active CLI, not a tray or launcher.
    let _session = live::session().map_err(|e| eprintln!("ccat: could not mark the running session: {e}")).ok();

    // Ctrl+C belongs to claude; a handler fn (unlike SIG_IGN) is not inherited by the child.
    let _ = ctrlc::set_handler(|| {});
    // The usage tray is shared by every ccat: bring it back if the terminal that started it went away.
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs(30));
        usage::ensure_tray();
    });
    let status = build("claude")
        .status()
        .or_else(|_| build("claude.cmd").status())
        .or_else(|_| {
            #[cfg(unix)]
            {
                let mut candidates = Vec::new();
                if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                    candidates.push(home.join(".local/bin/claude"));
                    candidates.push(home.join(".claude/bin/claude"));
                }
                candidates.push(PathBuf::from("/opt/homebrew/bin/claude"));
                candidates.push(PathBuf::from("/usr/local/bin/claude"));
                for c in candidates {
                    if c.is_file() {
                        if let Ok(s) = build(&c.to_string_lossy()).status() {
                            return Ok(s);
                        }
                    }
                }
            }
            build("claude").status()
        });
    match status {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("ccat: failed to start claude: {e}");
            std::process::exit(127);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routed_launch_pins_its_endpoint_without_putting_secrets_in_arguments() {
        let overrides = serde_json::Map::from_iter([("claude-haiku-5-5".into(), serde_json::json!("some-model@haiku"))]);
        let env = vec![("ANTHROPIC_BASE_URL", "http://127.0.0.1:54321".into()), ("ANTHROPIC_AUTH_TOKEN", "private-auth".into()), ("ANTHROPIC_CUSTOM_HEADERS", "x-ccat-token: private-header".into())];
        let settings = claude_settings(&overrides, &env);
        assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:54321");
        assert_eq!(settings["modelOverrides"]["claude-haiku-5-5"], "some-model@haiku");
        assert!(!settings.to_string().contains("private-"));
        assert_eq!(settings["env"].as_object().unwrap().len(), 1);
        assert!(claude_settings(&serde_json::Map::new(), &[]).as_object().unwrap().is_empty());
    }

    #[test]
    fn compact_window_only_for_a_routed_launch_that_spoofs_a_claude_name() {
        let spoofed = tier_names(&[Route::default(), route("OR", "gpt-6.1-sol", "claude-opus-5-5"), Route::default(), Route::default()], true).1;
        let plain = tier_names(&Default::default(), false).1;
        assert_eq!(compact_window(272_000, true, &spoofed, false).as_deref(), Some("272000"));
        assert_eq!(compact_window(272_000, false, &plain, false), None, "plain claude stays untouched");
        assert_eq!(compact_window(272_000, true, &plain, false), None, "routed but nothing shown under a Claude name");
        assert_eq!(compact_window(0, true, &spoofed, false), None, "0 = off");
        assert_eq!(compact_window(272_000, true, &spoofed, true), None, "the user's own env wins");
        assert_eq!(compact_window(5, true, &spoofed, false).as_deref(), Some("100000"));
        assert_eq!(compact_window(u64::MAX, true, &spoofed, false).as_deref(), Some("1000000"));
        let env = [("ANTHROPIC_BASE_URL", "http://127.0.0.1:1".to_string()), ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "272000".into())];
        assert_eq!(claude_settings(&spoofed, &env)["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "272000");
    }

    #[test]
    fn hold_time_replaces_an_inherited_api_timeout() {
        assert_eq!(api_timeout(false, 168).as_deref(), Some("604800000"));
        assert_eq!(api_timeout(false, 0), None, "0 = keep the environment's");
        assert_eq!(api_timeout(true, 168), None, "not waiting: nothing to hold");
        assert_eq!(api_timeout(false, u64::MAX).as_deref(), Some("31536000000"), "capped at a year");
        let env = [("ANTHROPIC_BASE_URL", "http://127.0.0.1:1".to_string()), ("API_TIMEOUT_MS", "3600000".into())];
        assert_eq!(claude_settings(&Default::default(), &env)["env"]["API_TIMEOUT_MS"], "3600000", "settings.json can't shorten it");
    }

    /// Held by the tests that write the test config (a launcher saves on drop; the Settings tests save too).
    pub(crate) static CONFIG_FILE: Mutex<()> = Mutex::new(());

    #[test]
    fn project_launch_uses_the_saved_effort_and_cli_override() {
        let cfg = from_raw(serde_json::json!({"effort": "high"}));
        assert_eq!(orchestrator::launch_args(&cfg, &[]).unwrap(), ["--effort", "high"]);
        assert!(orchestrator::launch_args(&cfg, &["--effort=low".into()]).unwrap().is_empty());
        let old = from_raw(serde_json::json!({}));
        assert!(orchestrator::launch_args(&old, &[]).unwrap().is_empty());
    }

    pub(super) fn live_config() -> Config {
        let text = fs::read_to_string(user_config_path()).expect("Existing ccat config required");
        let cfg: Config = serde_json::from_str(&text).unwrap();
        let path = config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        common::secure_directory(path.parent().unwrap()).unwrap();
        save(&cfg, &serde_json::Value::Null).unwrap();
        cfg
    }

    #[test]
    fn unit_tests_never_use_the_live_config() {
        assert!(config_path().starts_with(std::env::temp_dir().join(format!("ccat-tests-{}", std::process::id()))));
    }

    fn route(provider: &str, model: &str, claude_as: &str) -> Route {
        Route { provider: provider.into(), model: model.into(), claude_as: claude_as.into(), ..Default::default() }
    }

    fn endpoint(name: &str) -> Provider {
        Provider { name: name.into(), url: "https://x.io/v1/".into(), key: "k".into(), ..Default::default() }
    }

    #[test]
    fn shift_swaps_with_the_neighbour_and_ignores_the_ends() {
        let mut v = vec!['a', 'b', 'c'];
        assert!(shift(&mut v, 1, true));
        assert_eq!(v, ['b', 'a', 'c']);
        assert!(shift(&mut v, 1, false));
        assert_eq!(v, ['b', 'c', 'a']);
        assert!(!shift(&mut v, 0, true));
        assert!(!shift(&mut v, 2, false));
        assert!(!shift(&mut v, 3, true)); // out of range
        assert_eq!(v, ['b', 'c', 'a']);
        assert!(!shift(&mut ['x'], 0, false));
        assert!(!shift::<char>(&mut [], 0, true));
    }

    #[test]
    fn selector_names_the_provider_only_when_the_model_is_ambiguous() {
        let claude: Vec<String> = ["claude-opus-5-5".into()].to_vec();
        let or = Provider { name: "OR".into(), models: vec!["gemini-x".into(), "claude-opus-5-5".into()], ..Default::default() };
        let ag = Provider { name: AG_NAME.into(), custom: vec!["gemini-x".into()], ..Default::default() };
        let all = [or, ag];
        assert_eq!(selector_text("", "", &claude, &all), "Default");
        assert_eq!(selector_text("OR", "gemini-x", &claude, &all), "gemini-x (OR)", "two providers offer it");
        assert_eq!(selector_text(AG_NAME, "gemini-x", &claude, &all), "gemini-x (Antigravity)", "custom ids count too");
        assert_eq!(selector_text("", "claude-opus-5-5", &claude, &all), "claude-opus-5-5 (Claude)", "Claude counts when it lists the id");
        assert_eq!(selector_text("OR", "claude-opus-5-5", &claude, &all), "claude-opus-5-5 (OR)");
        assert_eq!(selector_text("OR", "only-here", &claude, &all), "only-here");
        assert_eq!(selector_text("", "claude-haiku-4-5", &claude, &all), "claude-haiku-4-5");
    }

    #[test]
    fn only_all_claude_runs_plain() {
        let mut tiers: [Route; 4] = Default::default();
        assert!(!routed(&tiers), "nothing set: plain claude");
        tiers[1] = route("", "claude-opus-5-5", "");
        assert!(!routed(&tiers), "Claude models only: still plain");
        tiers[1].fallbacks = vec![Fallback { provider: AG_NAME.into(), model: "g".into() }];
        assert!(routed(&tiers), "a fallback needs the proxy");
        tiers = std::array::from_fn(|_| route("OR", "m", ""));
        assert!(routed(&tiers), "one endpoint for all four: routed too, so it can be switched while running");
    }

    #[test]
    fn retarget_follows_settings_and_keeps_names() {
        let ag = Provider { name: AG_NAME.into(), antigravity: true, accounts: vec![antigravity::Account::default()], ..Default::default() };
        let providers = vec![ag, endpoint("OR")];
        let models: Vec<String> = ["claude-sonnet-5-5", "claude-opus-5-5"].map(String::from).to_vec();
        let mut tiers: [Route; 4] = Default::default();
        tiers[2] = route(AG_NAME, "gemini-x[1m]", "");
        let (names, _) = tier_names(&tiers, true);
        assert_eq!(names[2], "gemini-x@sonnet[1m]", "routed, every non-Claude tier sends a name of its own");
        let mut routes: Vec<proxy::Route> = (0..4)
            .map(|t| proxy::Route { tier: TIERS[t].1, names: vec![names[t].split('[').next().unwrap().to_string()].into_iter().filter(|n| !n.is_empty()).collect(), upstream: proxy::Upstream::Official, model: String::new(), fallbacks: Vec::new() })
            .collect();
        assert!(retarget(&mut routes, &tiers, &providers, &models, false).is_empty());
        assert_eq!((&routes[2].upstream, routes[2].model.as_str()), (&proxy::Upstream::Antigravity, "gemini-x"));

        // Switched while running: Sonnet to Claude Code's pick, with a fallback; Haiku to a provider that's gone.
        tiers[2] = Route { fallbacks: vec![Fallback { provider: "OR".into(), model: "vendor/m".into() }, Fallback { provider: "Gone".into(), model: "x".into() }], ..Default::default() };
        tiers[3] = route("Gone", "m", "");
        let bad = retarget(&mut routes, &tiers, &providers, &models, false);
        assert_eq!(bad, ["Haiku"]);
        assert_eq!(routes[2].model, "claude-sonnet-5-5", "the tier still sends gemini-x@sonnet: Anthropic gets its family's newest");
        assert_eq!(routes[2].fallbacks.iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), ["vendor/m"], "a fallback that can't be served is skipped");
        assert_eq!(routes[3].upstream, proxy::Upstream::Official, "a tier that can't be served keeps what it had");
        assert_eq!(routes[0].model, "", "an untouched Claude tier passes Claude Code's own name through");
    }

    #[test]
    fn claude_names_become_model_overrides() {
        // The user's example: Fable and Opus official, Sonnet on Antigravity shown as Sonnet 5.5, Haiku a random model.
        let tiers = [
            route("", "claude-fable-5-1", "ignored on an official tier"),
            route("", "", ""),
            route(AG_NAME, "gemini-3.8-flash-tiered", "claude-sonnet-5-5"),
            route("OR", "anthropic/stealth/space-bunny-alpha[1m]", "claude-haiku-4-5"),
        ];
        let (names, o) = tier_names(&tiers, true);
        assert_eq!(names, ["claude-fable-5-1", "", "claude-sonnet-5-5", "claude-haiku-4-5"]);
        assert_eq!(o["claude-sonnet-5-5"], "gemini-3.8-flash-tiered@sonnet", "routed targets carry their tier");
        assert_eq!(o["claude-haiku-4-5"], "stealth/space-bunny-alpha@haiku", "the [1m] hint and vendor prefix are not sent upstream");
        assert_eq!(o.len(), 2);

        let (names, o) = tier_names(&tiers, false);
        assert_eq!(o["claude-sonnet-5-5"], "gemini-3.8-flash-tiered", "direct: the plain id");
        assert_eq!(names[3], "claude-haiku-4-5");

        // One Claude name can stand for one id only: the first tier keeps it.
        let clash = [route("OR", "a", "claude-opus-5-5"), route("OR", "b", "claude-opus-5-5"), Route::default(), route("OR", "c", "")];
        let (names, o) = tier_names(&clash, false);
        assert_eq!(names[..2], ["claude-opus-5-5", "b"]);
        assert_eq!(names[3], "c", "unspoofed: the real id");
        assert_eq!(o.len(), 1);
    }

    #[test]
    fn claude_choices_follow_the_tier_family() {
        let models: Vec<String> = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-1", "claude-haiku-4-5"].map(String::from).to_vec();
        assert_eq!(claude_choices(&models, Some(0)), ["claude-fable-5-1"]);
        assert_eq!(claude_choices(&models, Some(1)), ["claude-opus-5-5"]);
        assert_eq!(claude_choices(&models, None).len(), 4, "an official tier may run any Claude model");
        assert!(claude_choices(&[], Some(2)).iter().all(|m| m.contains("sonnet")), "offline list is used when none was fetched");
    }

    #[test]
    fn release_tags_compare_numerically() {
        assert!(is_newer("v0.2.0", "v0.1.0"));
        assert!(is_newer("v1.10.0", "v1.9.3"), "10 > 9 as numbers, not text");
        assert!(is_newer("0.1.1", "v0.1"), "missing parts count as 0");
        assert!(!is_newer("v0.1.0", "v0.1.0"));
        assert!(!is_newer("v0.1.0-beta", "v0.1.0"), "a pre-release suffix is ignored");
        assert!(!is_newer("garbage", "v0.1.0"));
    }

    #[test]
    fn antigravity_is_one_builtin_profile() {
        let acc = |e: &str| antigravity::Account { email: e.into(), refresh: "r".into(), project: "p".into(), ..Default::default() };
        // The config this came from: OpenRouter flipped to Antigravity by a stray click on the old Type box.
        let mut cfg = Config {
            providers: vec![
                Provider { name: "OpenRouter".into(), antigravity: true, url: "https://openrouter.ai/api/v1".into(), key: "k".into(), ..Default::default() },
                Provider { name: "Gehihi".into(), antigravity: true, accounts: vec![acc("a@x")], ..Default::default() },
                Provider { name: "Provider 2".into(), ..Default::default() },
                Provider { name: "Spare".into(), antigravity: true, accounts: vec![acc("a@x"), acc("b@x")], ..Default::default() },
                Provider { name: AG_NAME.into(), url: "https://x.io".into(), ..Default::default() },
            ],
            tiers: [route("Gehihi", "g", ""), route("Spare", "g", ""), route("OpenRouter", "m", ""), Route::default()],
            ..Default::default()
        };
        builtin_antigravity(&mut cfg);
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [AG_NAME, "OpenRouter", "Provider 2", "Antigravity endpoint"], "built-in first, the rest keep their order");
        let ag = &cfg.providers[0];
        assert_eq!(ag.accounts.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["a@x", "b@x"], "other Antigravity accounts merged, no duplicates");
        assert!(!cfg.providers[1].antigravity && cfg.providers[1].key == "k", "OpenRouter is an endpoint again, key intact");
        let on: Vec<&str> = cfg.tiers.iter().map(|r| r.provider.as_str()).collect();
        assert_eq!(on, [AG_NAME, AG_NAME, "OpenRouter", ""], "tiers follow the merge");
        assert_eq!(cfg.providers.iter().filter(|p| p.antigravity).count(), 1);

        // Idempotent, and a fresh install gets the built-in too.
        let before: Vec<String> = cfg.providers.iter().map(|p| p.name.clone()).collect();
        builtin_antigravity(&mut cfg);
        assert_eq!(cfg.providers.iter().map(|p| p.name.clone()).collect::<Vec<_>>(), before);
        let mut fresh = Config::default();
        builtin_antigravity(&mut fresh);
        assert_eq!(fresh.providers.len(), 1);
        assert!(fresh.providers[0].antigravity && fresh.providers[0].name == AG_NAME);
    }

    #[test]
    fn chatgpt_is_one_builtin_provider_second_in_the_list() {
        let acct = |k: &str| chatgpt::ChatgptAccount { key: k.into(), email: format!("{k}@x"), granted: true, ..Default::default() };
        let mut cfg = Config {
            providers: vec![
                Provider { name: AG_NAME.into(), antigravity: true, ..Default::default() },
                endpoint("OR"),
                Provider { name: GPT_NAME.into(), url: "https://x.io".into(), key: "k".into(), ..Default::default() },
                Provider { name: "Old".into(), chatgpt: true, chatgpt_accounts: vec![acct("a")], ..Default::default() },
                Provider { name: "Spare".into(), chatgpt: true, chatgpt_accounts: vec![acct("a"), acct("b")], ..Default::default() },
            ],
            tiers: [route(GPT_NAME, "m", ""), route("Old", "g", ""), route("Spare", "g", ""), Route::default()],
            ..Default::default()
        };
        builtin_antigravity(&mut cfg);
        builtin_chatgpt(&mut cfg);
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [AG_NAME, GPT_NAME, "OR", "ChatGPT endpoint"], "Antigravity, then ChatGPT, then the rest");
        assert_eq!(cfg.providers.iter().filter(|p| p.chatgpt).count(), 1);
        assert_eq!(cfg.providers[1].chatgpt_accounts.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["a", "b"], "accounts merged, no duplicates");
        assert!(!cfg.providers[3].chatgpt && cfg.providers[3].key == "k", "the user's endpoint is renamed, key intact");
        let on: Vec<&str> = cfg.tiers.iter().map(|r| r.provider.as_str()).collect();
        assert_eq!(on, ["ChatGPT endpoint", GPT_NAME, GPT_NAME, ""], "tiers follow");
        let before: Vec<String> = cfg.providers.iter().map(|p| p.name.clone()).collect();
        builtin_chatgpt(&mut cfg);
        assert_eq!(cfg.providers.iter().map(|p| p.name.clone()).collect::<Vec<_>>(), before, "idempotent");
        let mut fresh = Config::default();
        builtin_antigravity(&mut fresh);
        builtin_chatgpt(&mut fresh);
        assert_eq!(fresh.providers.iter().map(|p| (p.name.as_str(), p.chatgpt)).collect::<Vec<_>>(), [(AG_NAME, false), (GPT_NAME, true)]);
        assert!(check_rename(&fresh.providers, 0, "chatgpt").is_err(), "the name is reserved");
        assert!(check_rename(&fresh.providers, 0, "Codex").is_err(), "so is the name it is shown under");
    }

    #[test]
    fn chatgpt_accounts_migrate_into_per_account_dual_routes() {
        let accts = |raw: serde_json::Value| {
            from_raw(raw)
                .providers
                .into_iter()
                .find(|p| p.chatgpt)
                .map(|p| p.chatgpt_accounts)
                .unwrap_or_default()
        };
        // A legacy Sign in with ChatGPT row migrates to `official_key` + `route: "official"`.
        let own = serde_json::json!({ "providers": [{ "name": "ChatGPT", "chatgpt": true, "chatgpt_accounts": [{ "key": "k_off", "email": "a@b.c", "granted": true }] }] });
        let a = accts(own);
        assert_eq!((a.len(), a[0].official_key.as_str(), a[0].codex_key.as_str(), a[0].route.as_str()), (1, "k_off", "", chatgpt::OFFICIAL));

        // A legacy Codex-client row migrates to `codex_key` + `route: "codex"`.
        let old = serde_json::json!({ "providers": [{ "name": "ChatGPT", "chatgpt": true, "chatgpt_accounts": [{ "key": "k_cx", "email": "a@b.c", "granted": true, "route": "codex" }] }] });
        let a = accts(old);
        assert_eq!((a.len(), a[0].codex_key.as_str(), a[0].official_key.as_str(), a[0].route.as_str()), (1, "k_cx", "", chatgpt::CODEX));

        // Two legacy rows with the same email merge into one dual-login account, inheriting `chatgpt_fast` and `chatgpt_legacy`.
        let both = serde_json::json!({
            "providers": [{
                "name": "ChatGPT", "chatgpt": true, "chatgpt_legacy": false, "chatgpt_fast": true,
                "chatgpt_accounts": [
                    { "key": "k_cx", "email": "A@B.C", "granted": true, "route": "codex" },
                    { "key": "k_off", "email": "a@b.c", "granted": true, "route": "" }
                ]
            }]
        });
        let cfg = from_raw(both);
        let saved = serde_json::to_value(&cfg).unwrap();
        assert!(saved["providers"][1].get("chatgpt_legacy").is_none() && saved["providers"][1].get("chatgpt_fast").is_none());
        let back = from_raw(saved);
        let a = &back.providers[1].chatgpt_accounts;
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].codex_key.as_str(), a[0].official_key.as_str(), a[0].route.as_str(), a[0].fast), ("k_cx", "k_off", chatgpt::OFFICIAL, true));
    }

    #[test]
    fn a_fresh_config_compacts_at_the_usual_window() {
        assert_eq!(from_raw(serde_json::json!({})).compact_window, 200_000, "no file");
        assert_eq!(from_raw(serde_json::Value::Null).compact_window, 200_000, "an unreadable file");
        assert_eq!(from_raw(serde_json::json!({ "providers": 5 })).compact_window, 200_000, "a file that doesn't parse");
        assert_eq!(from_raw(serde_json::json!({ "compact_window": 0 })).compact_window, 0, "off, when the user turned it off");
        assert_eq!(from_raw(serde_json::json!({ "compact_window": 272_000 })).compact_window, 272_000);
    }

    #[test]
    fn chatgpt_needs_a_usable_account_to_route() {
        let mut gpt = Provider { name: GPT_NAME.into(), chatgpt: true, ..Default::default() };
        let claude: Vec<String> = Vec::new();
        assert!(target(GPT_NAME, "gpt-x", &[gpt.clone()], &claude, 1, "").is_none(), "no account");
        gpt.chatgpt_accounts = vec![chatgpt::ChatgptAccount { key: "k".into(), granted: false, ..Default::default() }];
        assert!(target(GPT_NAME, "gpt-x", &[gpt.clone()], &claude, 1, "").is_none(), "plan usage not granted");
        gpt.chatgpt_accounts[0].granted = true;
        assert_eq!(target(GPT_NAME, "gpt-x", &[gpt.clone()], &claude, 1, "").map(|(u, m)| (format!("{u:?}"), m)), Some(("ChatGPT".into(), "gpt-x".into())));
        gpt.chatgpt_accounts[0].disabled = true;
        assert!(target(GPT_NAME, "gpt-x", &[gpt.clone()], &claude, 1, "").is_none(), "turned off");
        // The picker shows the display name; the slug is what is sent.
        gpt.chatgpt_accounts[0].disabled = false;
        gpt.models = vec!["gpt-x".into(), "gpt-y".into()];
        gpt.chatgpt_models = vec![chatgpt::ChatgptModel { slug: "gpt-x".into(), name: "GPT X".into(), ..Default::default() }];
        let groups = model_groups(&[gpt], &(String::new(), claude), false);
        let (text, model): (Vec<&str>, Vec<&str>) = groups[1].1.iter().map(|c| (c.text.as_str(), c.model.as_str())).unzip();
        assert_eq!((text, model), (vec!["GPT X", "gpt-y"], vec!["gpt-x", "gpt-y"]));
    }

    #[test]
    fn ollama_is_one_builtin_provider_third_in_the_list() {
        let mut cfg = Config {
            providers: vec![
                Provider { name: AG_NAME.into(), antigravity: true, ..Default::default() },
                Provider { name: GPT_NAME.into(), chatgpt: true, ..Default::default() },
                endpoint("OR"),
                Provider { name: OLLAMA_NAME.into(), url: "http://192.168.1.5:11434".into(), ..Default::default() },
            ],
            tiers: [route(OLLAMA_NAME, "llama3.3", ""), Route::default(), Route::default(), Route::default()],
            ..Default::default()
        };
        builtin_antigravity(&mut cfg);
        builtin_chatgpt(&mut cfg);
        builtin_ollama(&mut cfg);
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [AG_NAME, GPT_NAME, OLLAMA_NAME, "OR", "Ollama endpoint"], "Antigravity, ChatGPT, Ollama, then endpoints");
        assert_eq!(cfg.providers.iter().filter(|p| p.ollama).count(), 1);
        assert_eq!(cfg.providers[2].url, ollama::DEFAULT_URL);
        assert_eq!(cfg.tiers[0].provider, "Ollama endpoint", "tiers follow rename");

        let claude: Vec<String> = Vec::new();
        let ol = Provider { key: "ok".into(), ..cfg.providers[2].clone() };
        let t = target(OLLAMA_NAME, "kimi-k3", std::slice::from_ref(&ol), &claude, 0, "");
        assert_eq!(t.map(|(u, m)| (format!("{u:?}"), m)), Some(("Ollama".into(), "kimi-k3".into())));
        assert!(target(OLLAMA_NAME, "kimi-k3", &[cfg.providers[2].clone()], &claude, 0, "").is_none(), "no key, no Ollama Cloud route");

        // Free models carry the green Free badge in the selectors; Ollama Cloud's never do (all are billed).
        let or = Provider { models: vec!["a/b:free".into(), "a/c".into()], custom: vec!["a/d:free".into()], ..endpoint("OR") };
        let tags: Vec<(String, String)> = model_groups(&[or, Provider { models: vec!["kimi-k3".into()], ..ol }], &(String::new(), Vec::new()), false)[1..].iter().flat_map(|(_, c)| c.iter().map(|c| (c.model.clone(), c.tag.clone()))).collect();
        assert_eq!(tags, [("a/b:free".to_string(), FREE.to_string()), ("a/c".into(), String::new()), ("a/d:free".into(), FREE.to_string()), ("kimi-k3".into(), String::new())]);

        // A local server URL an older ccat saved for the built-in goes back to Ollama Cloud.
        let mut cfg = Config { providers: vec![Provider { name: OLLAMA_NAME.into(), ollama: true, url: "http://localhost:11434".into(), ..Default::default() }], ..Default::default() };
        builtin_ollama(&mut cfg);
        assert_eq!(cfg.providers[0].url, ollama::DEFAULT_URL);
    }

    #[test]
    fn gemini_web_is_one_builtin_provider_fourth_in_the_list() {
        let mut cfg = Config {
            providers: vec![
                Provider { name: AG_NAME.into(), antigravity: true, ..Default::default() },
                Provider { name: GPT_NAME.into(), chatgpt: true, ..Default::default() },
                Provider { name: OLLAMA_NAME.into(), ollama: true, ..Default::default() },
                endpoint("OR"),
                Provider { name: GEMINI_WEB_NAME.into(), url: "http://127.0.0.1:4985".into(), ..Default::default() },
            ],
            tiers: [route(GEMINI_WEB_NAME, "gemini-4-argon", ""), Route::default(), Route::default(), Route::default()],
            ..Default::default()
        };
        builtin_antigravity(&mut cfg);
        builtin_chatgpt(&mut cfg);
        builtin_ollama(&mut cfg);
        builtin_gemini_web(&mut cfg);
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [AG_NAME, GPT_NAME, OLLAMA_NAME, GEMINI_WEB_NAME, "OR", "Gemini Web endpoint"], "Antigravity, ChatGPT, Ollama, Gemini Web, then endpoints");
        assert_eq!(cfg.providers.iter().filter(|p| p.gemini_web).count(), 1);
        assert_eq!(cfg.providers[3].url, gemini_web::DEFAULT_URL);
        assert_eq!(cfg.tiers[0].provider, "Gemini Web endpoint", "tiers follow rename");

        let claude: Vec<String> = Vec::new();
        let gw = cfg.providers[3].clone();
        let t = target(GEMINI_WEB_NAME, "gemini-4-argon", std::slice::from_ref(&gw), &claude, 0, "");
        assert_eq!(t.map(|(u, m)| (format!("{u:?}"), m)), Some(("Gemini Web".into(), "gemini-4-argon".into())));
    }

    #[test]
    fn kiro_is_one_builtin_provider_after_gemini_web_and_routes_with_its_model_facts() {
        let mut cfg = Config {
            providers: vec![endpoint("OR"), Provider { name: KIRO_NAME.into(), url: "u".into(), key: "k".into(), ..Default::default() }],
            tiers: [route(KIRO_NAME, "m", ""), Route::default(), Route::default(), Route::default()],
            ..Default::default()
        };
        builtin_antigravity(&mut cfg);
        builtin_chatgpt(&mut cfg);
        builtin_ollama(&mut cfg);
        builtin_gemini_web(&mut cfg);
        builtin_kiro(&mut cfg, false);
        builtin_kiro(&mut cfg, false);
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [AG_NAME, GPT_NAME, OLLAMA_NAME, GEMINI_WEB_NAME, KIRO_NAME, "OR", "Kiro endpoint"], "one Kiro, fifth; a user's own \"Kiro\" endpoint is renamed");
        assert_eq!(cfg.tiers[0].provider, "Kiro endpoint", "tiers follow the rename");
        assert!(check_rename(&cfg.providers, 5, "kiro").is_err(), "a built-in's name");

        let mut k = cfg.providers[4].clone();
        k.kiro_models = vec![kiro::KiroModel { id: "claude-sonnet-4.6".into(), max_input: 1_000_000, ..Default::default() }];
        k.kiro_accounts = vec![kiro::KiroAccount { refresh_token: "RT".into(), ..Default::default() }];
        let claude: Vec<String> = Vec::new();
        let (up, model) = target(KIRO_NAME, "claude-sonnet-4.6", std::slice::from_ref(&k), &claude, 0, "").unwrap();
        assert_eq!((format!("{up:?}"), model.as_str()), ("Kiro".into(), "claude-sonnet-4.6"), "ids keep their dots; Debug never shows a key");
        assert!(matches!(up, proxy::Upstream::Kiro { meta: Some(m), .. } if m.max_input == 1_000_000));
        let (up, _) = target(KIRO_NAME, "auto", &[Provider { key: " ksk_1 ".into(), kiro_accounts: Vec::new(), ..k.clone() }], &claude, 0, "").unwrap();
        assert!(matches!(up, proxy::Upstream::Kiro { key, meta: None } if key == "ksk_1"), "an unlisted model goes without facts");
        assert!(target(KIRO_NAME, "auto", &[Provider { kiro_accounts: Vec::new(), ..k.clone() }], &claude, 0, "").is_none(), "no accounts and no key cannot route");
        assert!(target(KIRO_NAME, "auto", &[Provider { disabled: true, ..k }], &claude, 0, "").is_none());
    }

    #[test]
    fn an_old_museai_provider_is_dropped_on_load() {
        let mut cfg: Config = serde_json::from_str(r#"{"providers":[{"name":"MuseAI","muse":true,"url":"http://127.0.0.1:18615"},{"name":"OR","url":"u","key":"k"}]}"#).unwrap();
        drop_muse(&mut cfg);
        assert_eq!(cfg.providers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["OR"]);
        assert!(!serde_json::to_string(&cfg.providers[0]).unwrap().contains("muse"), "never written back");
    }

    #[test]
    fn launcher_and_routing_agree_on_what_needs_a_key() {
        let _files = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner()); // each App saves on drop
        let claude: Vec<String> = Vec::new();
        let make_app = |p: Provider| {
            let cfg = Config {
                providers: vec![p],
                tiers: [route("Local", "m", ""), Route::default(), Route::default(), Route::default()],
                ..Default::default()
            };
            App {
                cfg,
                loaded: serde_json::Value::Null,
                cwd: String::new(),
                disk: Disk::new(),
                folder: String::new(),
                profile: profiles::Bar::default(),
                running: (std::time::Instant::now(), false),
                logo: None,
                err: String::new(),
                claude_list: None,
                release_rx: None,
                latest: None,
                plans: None,
                out: Arc::new(Mutex::new(None)),
            }
        };

        // A plain endpoint without a key is still refused.
        let keyless = Provider { key: String::new(), ..endpoint("OR") };
        let mut app = make_app(keyless.clone());
        app.cfg.tiers[0] = route("OR", "m", "");
        assert_eq!(app.problem(0), Some(("“OR” needs a URL and a key.".into(), true)));
        assert!(target("OR", "m", &[keyless], &claude, 0, "").is_none());

        // OpenCode Free uses anonymous auth, never a user key.
        let free = Provider { name: "Local".into(), url: providers::opencode::URL.into(), openai: true, opencode: true, ..Default::default() };
        assert_eq!(make_app(free.clone()).problem(0), None);
        assert!(target("Local", "big-pickle", &[free], &claude, 0, "").is_some());
        let custom = Provider { name: "Local".into(), opencode: true, url: "http://localhost:1234/v1".into(), key: "ignored".into(), ..Default::default() };
        assert_eq!(make_app(custom.clone()).problem(0), None);
        let (up, _) = target("Local", "big-pickle", &[custom.clone()], &claude, 0, "").unwrap();
        assert!(matches!(up, proxy::Upstream::OpenAi { free: true, key, .. } if key.is_empty()));
        let missing_url = Provider { url: " ".into(), ..custom };
        assert_eq!(make_app(missing_url.clone()).problem(0), Some(("“Local” needs a URL.".into(), true)));
        assert!(target("Local", "big-pickle", &[missing_url], &claude, 0, "").is_none());

        // Ollama Cloud needs only its key.
        let cloud = Provider { name: "Local".into(), ollama: true, url: ollama::DEFAULT_URL.into(), key: "ok".into(), ..Default::default() };
        assert_eq!(make_app(cloud.clone()).problem(0), None);
        assert_eq!(make_app(Provider { key: " ".into(), ..cloud }).problem(0), Some(("“Local” needs an Ollama Cloud API key.".into(), true)));

        // Gemini Web needs at least one account, not an API key.
        let gw_provider = Provider { name: GEMINI_WEB_NAME.into(), gemini_web: true, url: gemini_web::DEFAULT_URL.into(), ..Default::default() };
        let mut gw_app = make_app(gw_provider.clone());
        gw_app.cfg.tiers[0] = route(GEMINI_WEB_NAME, "gemini-4-argon", "");
        assert_eq!(gw_app.problem(0), Some(("“Gemini Web” needs at least one Google account.".into(), true)));
        providers::gemini_web::save_accounts(&[providers::gemini_web::GeminiAccount {
            id: "test".into(),
            name: "Test".into(),
            port: 4982,
            enabled: true,
            ..Default::default()
        }]).unwrap();
        assert_eq!(gw_app.problem(0), None);
    }

    #[test]
    fn opencode_pool_configuration_reaches_live_routes() {
        use providers::opencode::egress::{Config as Egress, Kind, NodeConfig};
        let pool = Egress { nodes: vec![NodeConfig { id: "office".into(), name: "Office".into(), kind: Kind::HttpProxy, address: "http://127.0.0.1:3128".into(), ..Default::default() }], ..Default::default() };
        let p = Provider { name: "OpenCode Free".into(), opencode: true, url: providers::opencode::URL.into(), opencode_egress: pool.clone(), ..Default::default() };
        let (up, _) = target(&p.name, "big-pickle", &[p.clone()], &[], 3, "").unwrap();
        match up {
            proxy::Upstream::OpenAi { free: true, egress: Some(actual), key, .. } => {
                assert_eq!(actual, pool);
                assert!(key.is_empty());
            }
            _ => panic!("the saved pool must not stop at the Settings page"),
        }
    }

    #[test]
    fn opencode_free_is_built_in_and_old_presets_keep_their_routes() {
        let cfg = from_raw(serde_json::json!({}));
        let p = cfg.providers.iter().find(|p| p.is_opencode()).unwrap();
        assert_eq!(p.kind(), providers::Kind::OpenCode);
        assert!(p.url.is_empty() && p.key.is_empty(), "the user supplies only the URL");
        let cfg = from_raw(serde_json::json!({
            "providers": [{ "name": "My free models", "url": "https://opencode.ai/inference/openai/v1/", "key": "public", "openai": true }],
            "tiers": [{ "provider": "My free models", "model": "big-pickle" }, {}, {}, {}]
        }));
        let free: Vec<_> = cfg.providers.iter().filter(|p| p.is_opencode()).collect();
        assert_eq!(free.len(), 1);
        assert!(free[0].opencode && free[0].key.is_empty());
        assert_eq!(cfg.tiers[0].provider, "My free models");
        assert!(target(&cfg.tiers[0].provider, "big-pickle", &cfg.providers, &[], 0, "").is_some());
        let p = Provider { url: "http://localhost:1234/v1".into(), models: vec!["big-pickle".into()], ..free[0].clone() };
        let groups = model_groups(&[p], &(String::new(), Vec::new()), false);
        assert_eq!(groups[1].1[0].tag, FREE, "a custom URL still has free badges");
        let cfg = from_raw(serde_json::json!({ "providers": [{ "name": "OpenCode Free", "url": "https://paid.example/v1", "key": "paid" }] }));
        assert_ne!(cfg.providers.iter().find(|p| p.is_opencode()).unwrap().name, "OpenCode Free", "never shadow an existing endpoint's routes");
        let regular = Provider { name: "Regular".into(), url: providers::opencode::URL.into(), key: "own-key".into(), openai: true, ..Default::default() };
        assert_eq!(regular.kind(), providers::Kind::Endpoint, "typing a URL must not change provider kind");
        let cfg = from_raw(serde_json::json!({ "providers": [regular] }));
        let regular = cfg.providers.iter().find(|p| p.name == "Regular").unwrap();
        assert_eq!(regular.kind(), providers::Kind::Endpoint, "modern endpoint records stay regular after reload");
        assert_eq!(regular.key, "own-key");
    }

    #[test]
    fn a_single_fallback_becomes_the_chain() {
        let c: Config = serde_json::from_str(r#"{"tiers":[{"provider":"","fallback":{"provider":"OR","model":"m"}},{},{},{}]}"#).unwrap();
        let mut r = c.tiers[0].clone();
        r.fallbacks.extend(r.fallback.take());
        assert_eq!(r.fallbacks, [Fallback { provider: "OR".into(), model: "m".into() }]);
        assert!(serde_json::to_string(&r).unwrap().contains("\"fallbacks\""), "saved as the chain only");
        assert!(!serde_json::to_string(&r).unwrap().contains("\"fallback\""));
    }

    #[test]
    fn old_config_still_loads() {
        let c: Config = serde_json::from_str(r#"{"providers":[{"name":"x","url":"u","default":"m"}],"bypass":true}"#).unwrap();
        assert!(c.bypass && c.tiers.iter().all(|r| *r == Route::default()));
    }

    #[test]
    fn per_provider_tiers_become_routes() {
        // The shape the user's config had: one Antigravity profile picked in the launcher, everything on its Default.
        let raw = serde_json::json!({ "provider": "Antigravity", "providers": [
            { "name": "OpenRouter", "default": "or-model" },
            { "name": "Antigravity", "antigravity": true, "default": "gemini-3.8-flash-tiered", "haiku": "gemini-3.5-flash-lite",
              "claude_as": ["claude-sonnet-5-5", "claude-fable-5-1", "claude-opus-5-5", "", "claude-haiku-4-5"] },
        ] });
        let t = migrate_tiers(&raw);
        assert_eq!(t[0], route(AG_NAME, "gemini-3.8-flash-tiered", "claude-fable-5-1"), "an empty tier meant the Default model");
        assert_eq!(t[2], route(AG_NAME, "gemini-3.8-flash-tiered", "claude-sonnet-5-5"), "the Default tier's Claude name lands on its family's tier");
        assert_eq!(t[3], route(AG_NAME, "gemini-3.5-flash-lite", "claude-haiku-4-5"));
        assert_eq!(migrate_tiers(&serde_json::json!({ "provider": "", "providers": [] })), <[Route; 4]>::default(), "launched as plain Claude");
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ccat-main-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn blank_routes() -> Vec<proxy::Route> {
        (0..4).map(|t| proxy::Route { tier: TIERS[t].1, names: Vec::new(), upstream: proxy::Upstream::Official, model: String::new(), fallbacks: Vec::new() }).collect()
    }

    #[test]
    fn rename_and_delete_reach_every_profile_file() {
        let d = tmp_dir("provider-edit");
        let mut cfg = Config { providers: vec![endpoint("OR"), endpoint("Other")], profile: "A".into(), ..Default::default() };
        cfg.tiers = [route("OR", "m", ""), route("Other", "x", ""), Route { fallbacks: vec![Fallback { provider: "OR".into(), model: "f".into() }], ..Default::default() }, Route::default()];
        let other = [
            route("OR", "o", ""),
            Route::default(),
            route("Other", "y", ""),
            Route { fallbacks: vec![Fallback { provider: "OR".into(), model: "g".into() }, Fallback { provider: "Other".into(), model: "h".into() }], ..Default::default() },
        ];
        profiles::write(&d, "A", &cfg.tiers).unwrap();
        profiles::write(&d, "B", &other).unwrap();

        rename_provider(&mut cfg, &d, 0, "Router");
        assert_eq!(cfg.providers[0].name, "Router");
        assert_eq!((cfg.tiers[0].provider.as_str(), cfg.tiers[2].fallbacks[0].provider.as_str()), ("Router", "Router"), "the applied tiers follow");
        let b = profiles::load(&d, "B").unwrap();
        assert_eq!((b[0].provider.as_str(), b[3].fallbacks[0].provider.as_str(), b[3].fallbacks[1].provider.as_str()), ("Router", "Router", "Other"), "so does a profile that isn't applied");
        assert_eq!(profiles::load(&d, "A").unwrap(), cfg.tiers, "and the applied one's file");

        delete_provider(&mut cfg, &d, 0);
        assert_eq!(cfg.providers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Other"]);
        assert_eq!(cfg.tiers[0], Route::default(), "its tier is back to Claude Code's pick");
        assert!(cfg.tiers[2].fallbacks.is_empty(), "and no fallback uses it");
        assert_eq!(cfg.tiers[1].provider, "Other", "the others stay");
        let b = profiles::load(&d, "B").unwrap();
        assert_eq!(b[0], Route::default(), "reset in the other profile too");
        assert_eq!(b[2].provider, "Other");
        assert_eq!(b[3].fallbacks, [Fallback { provider: "Other".into(), model: "h".into() }], "only the deleted provider's fallbacks go");
        assert_eq!(profiles::load(&d, "A").unwrap(), cfg.tiers);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rename_needs_a_free_name() {
        let all = [Provider { name: AG_NAME.into(), antigravity: true, ..Default::default() }, endpoint("OR"), endpoint("Mine")];
        assert_eq!(check_rename(&all, 1, "  Router "), Ok("Router".into()));
        assert_eq!(check_rename(&all, 1, "or"), Ok("or".into()), "it may change its own case");
        assert!(check_rename(&all, 1, "  ").is_err(), "an empty name would read as the official login");
        assert!(check_rename(&all, 1, "mine").is_err(), "taken, whatever the case");
        assert!(check_rename(&all, 2, "antigravity").is_err(), "the built-in's name is reserved");
        for b in ["chatgpt", "OLLAMA"] {
            assert!(check_rename(&all, 2, b).is_err(), "{b}: every built-in's name is reserved");
        }
    }

    #[test]
    fn an_openai_endpoint_keeps_anthropic_ids_and_routes_as_openai() {
        let or = Provider { name: "OR".into(), url: "https://openrouter.ai/api/v1".into(), key: "k".into(), openai: true, ..Default::default() };
        let t = target("OR", "anthropic/claude-x", &[or.clone()], &[], 0, "");
        assert_eq!(t.map(|(u, m)| (format!("{u:?}"), m)), Some(("OR".into(), "anthropic/claude-x".into())));
        let t = target("OR", "anthropic/claude-x", &[Provider { openai: false, ..or }], &[], 0, "");
        assert_eq!(t.map(|(_, m)| m), Some("claude-x".into()), "an Anthropic endpoint still strips it");
    }

    #[test]
    fn turned_off_providers_are_not_served_or_offered() {
        let mut off = endpoint("Off");
        off.disabled = true;
        off.models = vec!["m".into()];
        let mut ag = Provider { name: AG_NAME.into(), antigravity: true, accounts: vec![antigravity::Account { email: "a@x".into(), ..Default::default() }], ..Default::default() };
        let providers = vec![ag.clone(), endpoint("On"), off];
        let claude: Vec<String> = ["claude-opus-5-5".into()].to_vec();
        assert!(target("Off", "m", &providers, &claude, 1, "").is_none(), "a provider that's off can't be a tier's target");
        assert!(target("On", "m", &providers, &claude, 1, "").is_some());
        assert!(target(AG_NAME, "g", &providers, &claude, 1, "").is_some());
        ag.accounts[0].disabled = true;
        assert!(target(AG_NAME, "g", &[ag], &claude, 1, "").is_none(), "Antigravity with every account off can't serve either");

        // Live: a fallback on the provider that was turned off is dropped; a primary on it keeps its old route.
        let mut tiers: [Route; 4] = Default::default();
        tiers[1] = route("On", "m", "");
        tiers[1].fallbacks = vec![Fallback { provider: "Off".into(), model: "m".into() }, Fallback { provider: "On".into(), model: "n".into() }];
        let mut routes = blank_routes();
        assert!(retarget(&mut routes, &tiers, &providers, &claude, false).is_empty());
        assert_eq!(routes[1].fallbacks.iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), ["n"]);
        tiers[1].provider = "Off".into();
        assert_eq!(retarget(&mut routes, &tiers, &providers, &claude, false), ["Opus"], "a primary on a provider that's off is reported");
        assert_eq!(routes[1].model, "m", "and keeps its old route");

        // The pickers leave it out; Claude's models go with claude_off, Default stays.
        let typed = (String::new(), claude.clone());
        let names = |off: bool| model_groups(&providers, &typed, off).into_iter().map(|(g, c)| (g, c.len())).collect::<Vec<_>>();
        assert_eq!(names(false), [(OFFICIAL.to_string(), 2), (AG_NAME.to_string(), 0), ("On".to_string(), 0)]);
        assert_eq!(names(true)[0], (OFFICIAL.to_string(), 1), "only Default is left of Claude");
    }

    #[test]
    fn claude_off_drops_official_fallbacks_only() {
        let providers = vec![endpoint("OR")];
        let claude: Vec<String> = ["claude-sonnet-5-5".into()].to_vec();
        let mut tiers: [Route; 4] = Default::default();
        tiers[2] = route("", "claude-sonnet-5-5", "");
        tiers[2].fallbacks = vec![Fallback { provider: String::new(), model: "claude-sonnet-5-5".into() }, Fallback { provider: "OR".into(), model: "m".into() }];
        let mut routes = blank_routes();
        assert!(retarget(&mut routes, &tiers, &providers, &claude, false).is_empty());
        assert_eq!(routes[2].fallbacks.len(), 2);
        assert!(retarget(&mut routes, &tiers, &providers, &claude, true).is_empty(), "a tier whose primary is official keeps working");
        assert_eq!((&routes[2].upstream, routes[2].model.as_str()), (&proxy::Upstream::Official, "claude-sonnet-5-5"));
        assert_eq!(routes[2].fallbacks.len(), 1, "the official fallback is skipped");
        assert_eq!(routes[2].fallbacks[0].1, "m");
    }

    #[test]
    fn switches_load_on_by_default_and_round_trip() {
        let c: Config = serde_json::from_str(r#"{"providers":[{"name":"x","accounts":[{"email":"a@x"}]}]}"#).unwrap();
        assert!(!c.claude_off && !c.providers[0].disabled && !c.providers[0].accounts[0].disabled);
        let mut c = c;
        c.claude_off = true;
        c.providers[0].accounts[0].disabled = true;
        let back: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert!(back.claude_off && back.providers[0].accounts[0].disabled);
        assert_eq!(off_accounts(&back.providers), HashSet::from(["a@x".to_string()]));
        let p = Provider { models: vec!["a".into(), "b".into()], custom: vec!["b".into(), "c".into()], ..Default::default() };
        assert_eq!(model_count(&p), 3, "a custom id the list already has isn't counted twice");
    }

    #[test]
    fn save_keeps_what_another_window_wrote() {
        let loaded = serde_json::json!({ "recents": ["a"], "providers": [{ "name": "P" }] });
        let theirs = serde_json::json!({ "recents": ["a"], "providers": [{ "name": "P" }, { "name": "Added elsewhere" }] });
        let mine = serde_json::json!({ "recents": ["b", "a"], "providers": [{ "name": "P" }] });
        let out = merged(Some(theirs), &loaded, mine.clone());
        assert_eq!(out["recents"], serde_json::json!(["b", "a"]), "this window's change lands");
        assert_eq!(out["providers"].as_array().unwrap().len(), 2, "the other window's provider survives");
        assert_eq!(merged(None, &loaded, mine.clone()), mine, "no file yet: all of it");
    }

    /// Live, through real `claude -p`: the requested setup (Fable and Opus official, Sonnet on Antigravity shown as
    /// Claude Sonnet 5.5, Haiku left to Claude Code). Needs a Claude login and an Antigravity account in the ccat
    /// config; spends two tiny requests. `cargo test -- --ignored live_mixed --nocapture`
    #[test]
    #[ignore = "uses your Claude login and your Antigravity account"]
    fn live_mixed_tiers() {
        let cfg = live_config();
        let tiers = [Route::default(), Route::default(), route(AG_NAME, "gemini-3.8-flash-tiered", "claude-sonnet-5-5"), Route::default()];
        let l = Launch { tiers, providers: cfg.providers, claude_models: cfg.claude_models, claude_off: false, folder: String::new(), bypass: false, claude_args: Vec::new(), fail_on_limit: false, no_paid_fallback: false, compress_tool_results: false, compact_window: 0, hold_hours: 0, no_effort_models: Vec::new(), https_proxy: false };
        let dir = std::env::temp_dir().display().to_string();
        let p = prepare(&l, &dir).unwrap();
        assert!(p.routed && !p.env.iter().any(|(k, _)| *k == "ANTHROPIC_AUTH_TOKEN"), "official tiers keep the Claude login");
        // Claude Code reports usage under the name it was told; only Anthropic's own answers carry `iterations`.
        for (tier, official) in [("haiku", true), ("sonnet", false)] {
            let cmd = |program: &str| {
                let mut c = Command::new(program);
                // A parent Claude Code session (e.g. the one running this test) passes its own settings down; drop them.
                for (k, _) in std::env::vars_os() {
                    let k = k.to_string_lossy().to_ascii_uppercase();
                    if k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC") {
                        c.env_remove(&k);
                    }
                }
                c.current_dir(&dir).envs(p.env.iter().map(|(k, v)| (*k, v.as_str())));
                // The SDK's debug log prints response headers: the plan limits the status line shows ride on them.
                c.env("ANTHROPIC_LOG", "debug");
                c.args(["-p", "Reply with the single word pong.", "--model", tier, "--output-format", "json"]);
                c.arg("--settings").arg(serde_json::json!({ "modelOverrides": p.overrides }).to_string());
                c.arg("--mcp-config").arg(p.mcp_config.as_deref().expect("an Antigravity tier brings the MCP tools"));
                c.output()
            };
            let out = cmd("claude").or_else(|_| cmd("claude.cmd")).unwrap();
            let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let text = stdout.lines().rfind(|l| l.starts_with("{\"")).unwrap_or_default();
            println!("{tier}: {text}");
            let v: serde_json::Value = serde_json::from_str(text).unwrap();
            let limits = format!("{stdout}{stderr}").contains("anthropic-ratelimit-unified-5h-utilization");
            assert_eq!(limits, official, "{tier}: Claude plan limits reach Claude Code only from the official API");
            assert_eq!(v["is_error"], false, "{tier}: {text}");
            assert!(v["result"].as_str().unwrap_or("").to_lowercase().contains("pong"), "{tier}: {text}");
            let anthropic = v["usage"]["iterations"].as_array().is_some_and(|a| !a.is_empty());
            assert_eq!(anthropic, official, "{tier} went to the wrong provider: {text}");
        }
    }


    /// Live: one session, switched while it runs. Sonnet starts on Antigravity (shown as Claude Sonnet 5.5); the
    /// settings move it to Claude; the next request goes to Anthropic. Uses a copy of the config in a temp folder.
    /// `cargo test -- --ignored live_switch --nocapture`
    #[test]
    #[ignore = "uses your Claude login and your Antigravity account"]
    fn live_switch_while_running() {
        let mut cfg = live_config();
        cfg.tiers = [Route::default(), Route::default(), route(AG_NAME, "gemini-3.8-flash-tiered", "claude-sonnet-5-5"), Route::default()];
        save(&cfg, &serde_json::Value::Null).unwrap();
        let l = Launch { tiers: cfg.tiers.clone(), providers: cfg.providers.clone(), claude_models: cfg.claude_models.clone(), claude_off: false, folder: String::new(), bypass: false, claude_args: Vec::new(), fail_on_limit: false, no_paid_fallback: false, compress_tool_results: false, compact_window: 0, hold_hours: 0, no_effort_models: Vec::new(), https_proxy: false };
        let work = std::env::temp_dir().display().to_string();
        let p = prepare(&l, &work).unwrap();
        let ask = || {
            let mut c = Command::new("claude");
            for (k, _) in std::env::vars_os() {
                let k = k.to_string_lossy().to_ascii_uppercase();
                if k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC") {
                    c.env_remove(&k);
                }
            }
            c.current_dir(&work).envs(p.env.iter().map(|(k, v)| (*k, v.as_str())));
            c.args(["-p", "Reply with the single word pong.", "--model", "sonnet", "--output-format", "json"]);
            c.arg("--settings").arg(serde_json::json!({ "modelOverrides": p.overrides }).to_string());
            let out = c.output().or_else(|_| Command::new("claude.cmd").output()).unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let v: serde_json::Value = serde_json::from_str(text.lines().rfind(|l| l.starts_with("{\"")).unwrap_or("{}")).unwrap();
            assert_eq!(v["is_error"], false, "{text}");
            v["usage"]["iterations"].as_array().is_some_and(|a| !a.is_empty()) // only Anthropic's answers carry these
        };
        assert!(!ask(), "Sonnet starts on Antigravity");
        cfg.tiers[2] = Route::default();
        save(&cfg, &serde_json::to_value(&l.tiers).unwrap()).unwrap();
        std::thread::sleep(Duration::from_secs(5));
        assert!(ask(), "the same session's next Sonnet request went to Anthropic");
    }

    #[test]
    fn antigravity_per_account_models_gate_target_problem_and_picker() {
        let _files = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let acc = |email: &str, disabled: bool, models: &[&str]| antigravity::Account {
            email: email.into(),
            plan: "g1-pro-tier".into(),
            disabled,
            models: models.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut ag = Provider {
            name: AG_NAME.into(),
            antigravity: true,
            models: vec!["exclusive".into(), "shared".into()],
            accounts: vec![acc("a@x", false, &["shared"]), acc("b@x", false, &["shared", "exclusive"])],
            ..Default::default()
        };
        let app_for = |ag: Provider, model: &str| App {
            cfg: Config {
                providers: vec![ag],
                tiers: [route(AG_NAME, model, ""), Route::default(), Route::default(), Route::default()],
                ..Default::default()
            },
            loaded: serde_json::Value::Null,
            cwd: String::new(),
            disk: Disk::new(),
            folder: String::new(),
            profile: profiles::Bar::default(),
            running: (std::time::Instant::now(), false),
            logo: None,
            err: String::new(),
            claude_list: None,
            release_rx: None,
            latest: None,
            plans: None,
            out: Arc::new(Mutex::new(None)),
        };

        // Both enabled: both models route, no launch problem, picker shows 1/2 badge for exclusive.
        assert!(target(AG_NAME, "shared", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert!(target(AG_NAME, "exclusive", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert_eq!(app_for(ag.clone(), "exclusive").problem(0), None);
        let groups = model_groups(std::slice::from_ref(&ag), &(String::new(), Vec::new()), false);
        let ex = groups[1].1.iter().find(|c| c.model == "exclusive").unwrap();
        let sh = groups[1].1.iter().find(|c| c.model == "shared").unwrap();
        assert_eq!((ex.tag.as_str(), ex.tip.as_str()), ("1/2", "Supported by: b"));
        assert_eq!((sh.tag.as_str(), sh.tip.as_str()), ("", ""));

        // Disable b@x: exclusive no longer routes, problem names exclusive, picker shows 0/1 with disabled hint.
        ag.accounts[1].disabled = true;
        assert!(target(AG_NAME, "shared", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert!(target(AG_NAME, "exclusive", std::slice::from_ref(&ag), &[], 0, "").is_none());
        let (msg, open) = app_for(ag.clone(), "exclusive[1m]").problem(0).unwrap();
        assert!(open && msg.contains("exclusive"), "{msg}");
        let groups = model_groups(std::slice::from_ref(&ag), &(String::new(), Vec::new()), false);
        let ex = groups[1].1.iter().find(|c| c.model == "exclusive").unwrap();
        assert_eq!(ex.tag, "0/1");
        assert!(ex.tip.contains("disabled: b"), "{:?}", ex.tip);

        // An unscanned enabled account keeps any model routable as a fallback.
        ag.accounts.push(acc("c@x", false, &[]));
        assert!(target(AG_NAME, "exclusive", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert_eq!(app_for(ag, "exclusive").problem(0), None);
    }

    #[test]
    fn antigravity_disabled_models_gate_target_problem_and_picker() {
        let _files = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let acc = |email: &str, models: &[&str]| antigravity::Account {
            email: email.into(),
            plan: "g1-pro-tier".into(),
            models: models.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut ag = Provider {
            name: AG_NAME.into(),
            antigravity: true,
            models: vec!["exclusive".into(), "shared".into()],
            accounts: vec![acc("a@x", &["shared"]), acc("b@x", &["shared", "exclusive"])],
            ..Default::default()
        };
        let app_for = |ag: Provider, model: &str| App {
            cfg: Config {
                providers: vec![ag],
                tiers: [route(AG_NAME, model, ""), Route::default(), Route::default(), Route::default()],
                ..Default::default()
            },
            loaded: serde_json::Value::Null,
            cwd: String::new(),
            disk: Disk::new(),
            folder: String::new(),
            profile: profiles::Bar::default(),
            running: (std::time::Instant::now(), false),
            logo: None,
            err: String::new(),
            claude_list: None,
            release_rx: None,
            latest: None,
            plans: None,
            out: Arc::new(Mutex::new(None)),
        };

        // Turning `exclusive` off on `b@x` leaves `shared` routable (even on both), blocks `exclusive`, flags problem, and notes `off on: b`.
        ag.accounts[1].set_model_enabled("exclusive", false);
        assert!(target(AG_NAME, "shared", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert!(target(AG_NAME, "exclusive", std::slice::from_ref(&ag), &[], 0, "").is_none());
        let (msg, open) = app_for(ag.clone(), "exclusive[1m]").problem(0).unwrap();
        assert!(open && msg.contains("exclusive"), "{msg}");
        let groups = model_groups(std::slice::from_ref(&ag), &(String::new(), Vec::new()), false);
        let ex = groups[1].1.iter().find(|c| c.model == "exclusive").unwrap();
        assert_eq!(ex.tag, "0/2");
        assert!(ex.tip.contains("off on: b"), "{:?}", ex.tip);

        // Turning `shared` off only on `a@x`: `shared` stays routable via `b@x`, no launch problem, picker badge shows 1/2 (`off on: a`).
        ag.accounts[0].set_model_enabled("shared", false);
        assert!(target(AG_NAME, "shared", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert_eq!(app_for(ag.clone(), "shared").problem(0), None);
        let groups = model_groups(std::slice::from_ref(&ag), &(String::new(), Vec::new()), false);
        let sh = groups[1].1.iter().find(|c| c.model == "shared").unwrap();
        assert_eq!((sh.tag.as_str(), sh.tip.as_str()), ("1/2", "Supported by: b (off on: a)"));

        // Re-enabling `exclusive` on `b@x` restores routing immediately.
        ag.accounts[1].set_model_enabled("exclusive", true);
        assert!(target(AG_NAME, "exclusive", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert_eq!(app_for(ag, "exclusive").problem(0), None);
    }

    #[test]
    fn antigravity_effort_base_model_in_picker_selector_target_and_problem() {
        let _files = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let acc = |email: &str, models: &[&str]| antigravity::Account {
            email: email.into(),
            plan: "g1-pro-tier".into(),
            models: models.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut ag = Provider {
            name: AG_NAME.into(),
            antigravity: true,
            models: vec![
                "claude-sonnet-4-6".into(),
                "gemini-3.8-flash-high".into(),
                "gemini-3.8-flash-low".into(),
                "gemini-3.8-flash-xhigh".into(),
                "solo-low".into(),
            ],
            // Stale custom entry of a grouped base model must not duplicate in the picker.
            custom: vec!["gemini-3.8-flash".into()],
            accounts: vec![
                acc("a@x", &["gemini-3.8-flash-low", "gemini-3.8-flash-high", "claude-sonnet-4-6"]),
                acc("b@x", &["gemini-3.8-flash-xhigh", "solo-low"]),
            ],
            ..Default::default()
        };
        let gw = Provider {
            name: "Gemini Web".into(),
            gemini_web: true,
            models: vec!["gemini-3.8-flash".into()],
            ..Default::default()
        };
        let app_for = |ag: Provider, model: &str| App {
            cfg: Config {
                providers: vec![ag],
                tiers: [route(AG_NAME, model, ""), Route::default(), Route::default(), Route::default()],
                ..Default::default()
            },
            loaded: serde_json::Value::Null,
            cwd: String::new(),
            disk: Disk::new(),
            folder: String::new(),
            profile: profiles::Bar::default(),
            running: (std::time::Instant::now(), false),
            logo: None,
            err: String::new(),
            claude_list: None,
            release_rx: None,
            latest: None,
            plans: None,
            out: Arc::new(Mutex::new(None)),
        };

        let groups = model_groups(&[ag.clone(), gw.clone()], &("gemini-3.8-flash".into(), Vec::new()), false);
        let ag_choices = &groups[1].1;
        let names: Vec<&str> = ag_choices.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(
            names,
            ["claude-sonnet-4-6", "gemini-3.8-flash", "gemini-3.8-flash-high", "gemini-3.8-flash-low", "gemini-3.8-flash-xhigh", "solo-low"],
            "grouped base model appears once before its variants without custom/typed duplicates or lone-variant bases"
        );
        let base_choice = ag_choices.iter().find(|c| c.model == "gemini-3.8-flash").unwrap();
        assert_eq!(base_choice.tag, "effort");
        assert!(base_choice.tip.contains("low → gemini-3.8-flash-low (a)") && base_choice.tip.contains("xhigh → gemini-3.8-flash-xhigh (b)"), "{}", base_choice.tip);

        assert_eq!(selector_text(AG_NAME, "gemini-3.8-flash", &[], &[ag.clone(), gw.clone()]), "gemini-3.8-flash (Antigravity)");
        assert_eq!(selector_text(AG_NAME, "gemini-3.8-flash", &[], std::slice::from_ref(&ag)), "gemini-3.8-flash");
        assert!(target(AG_NAME, "gemini-3.8-flash", std::slice::from_ref(&ag), &[], 0, "").is_some());
        assert_eq!(app_for(ag.clone(), "gemini-3.8-flash").problem(0), None);

        // Turning off all effort variants across all accounts blocks routing and surfaces a problem.
        ag.accounts[0].set_model_enabled("gemini-3.8-flash-low", false);
        ag.accounts[0].set_model_enabled("gemini-3.8-flash-high", false);
        ag.accounts[1].set_model_enabled("gemini-3.8-flash-xhigh", false);
        assert!(target(AG_NAME, "gemini-3.8-flash", std::slice::from_ref(&ag), &[], 0, "").is_none());
        let (msg, open) = app_for(ag.clone(), "gemini-3.8-flash").problem(0).unwrap();
        assert!(open && msg.contains("gemini-3.8-flash"), "{msg}");
        let groups2 = model_groups(std::slice::from_ref(&ag), &(String::new(), Vec::new()), false);
        let base2 = groups2[1].1.iter().find(|c| c.model == "gemini-3.8-flash").unwrap();
        assert_eq!(base2.tag, "0/2");
    }

    #[test]
    fn disabled_suffix_models_are_hidden_and_prohibited() {
        let mut ag = Provider {
            name: AG_NAME.into(),
            antigravity: true,
            models: vec!["gemini-3.8-flash-high".into(), "gemini-4-argon-disabled".into()],
            custom: vec!["test-disabled".into()],
            accounts: vec![antigravity::Account { email: "a@x".into(), ..Default::default() }],
            ..Default::default()
        };
        let groups = model_groups(std::slice::from_ref(&ag), &("foo-disabled".into(), vec!["claude-sonnet-5-5".into(), "claude-disabled".into()]), false);
        let official_names: Vec<&str> = groups[0].1.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(official_names, ["", "claude-sonnet-5-5"]);
        let ag_names: Vec<&str> = groups[1].1.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(ag_names, ["gemini-3.8-flash-high"]);
        assert!(target(AG_NAME, "gemini-4-argon-disabled", std::slice::from_ref(&ag), &[], 0, "").is_none());
        assert!(target(AG_NAME, "gemini-4-argon-disabled[1m]", std::slice::from_ref(&ag), &[], 0, "").is_none());
        assert!(target("", "claude-disabled", std::slice::from_ref(&ag), &[], 0, "").is_none());
        ag.accounts[0].models = vec!["gemini-3.8-flash-high".into(), "gemini-4-argon-disabled".into()];
        assert!(!ag.accounts[0].offers("gemini-4-argon-disabled"));
    }

    #[test]
    fn ordered_projects_puts_current_first_then_pinned_then_recents_with_custom_meta() {
        let mut cfg = Config {
            recents: vec!["D:/Work/alpha".into(), "D:/Dev/ccat".into(), "D:/Work/beta".into()],
            projects: vec![
                ProjectConfig { path: "D:/Work/beta".into(), name: "Beta App".into(), icon: "star".into(), color: 0x3B82F6, pinned: true },
                ProjectConfig { path: "D:/Dev/ccat".into(), name: "ccat Studio".into(), icon: "diamond".into(), color: 0xE06C5A, pinned: false },
            ],
            ..Default::default()
        };
        let list = ordered_projects(&cfg, "D:/Dev/ccat");
        let summary: Vec<(&str, &str, &str, bool)> = list
            .iter()
            .map(|e| (e.display_name.as_str(), e.short_path.as_str(), e.icon.as_str(), e.pinned))
            .collect();
        assert_eq!(
            summary,
            [
                ("ccat Studio", "Dev/ccat", "diamond", false),
                ("Beta App", "Work/beta", "star", true),
                ("alpha", "Work/alpha", "folder", false),
            ]
        );
        cfg.projects[1].pinned = true;
        let list2 = ordered_projects(&cfg, "D:/Dev/ccat");
        assert!(list2[0].pinned);
        assert_eq!(default_project_color("D:/Work/alpha"), default_project_color("D:/Work/alpha"));
    }

    #[test]
    fn antigravity_mcp_attaches_for_plain_and_non_ag_routed_sessions() {
        let mut ag = Provider {
            name: AG_NAME.into(),
            antigravity: true,
            accounts: vec![antigravity::Account {
                email: "img@x".into(),
                plan: "free-tier".into(),
                models: vec!["gemini-3.8-flash-high".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let ep = Provider {
            name: "OR".into(),
            url: "https://openrouter.ai/api".into(),
            key: "sk-test".into(),
            models: vec!["vendor/m".into()],
            ..Default::default()
        };
        let dir = std::env::temp_dir().display().to_string();

        let mk = |tiers: [Route; 4], providers: Vec<Provider>| Launch {
            tiers,
            providers,
            claude_models: Vec::new(),
            claude_off: false,
            folder: dir.clone(),
            bypass: false,
            claude_args: Vec::new(),
            fail_on_limit: false,
            no_paid_fallback: false,
            compress_tool_results: false,
            compact_window: 0,
            hold_hours: 0,
            no_effort_models: Vec::new(),
            https_proxy: false,
        };

        // Plain all-Claude session still leaves ANTHROPIC_BASE_URL untouched while exposing Antigravity MCP.
        let prep_plain = prepare(&mk(Default::default(), vec![ag.clone(), ep.clone()]), &dir).unwrap();
        assert!(!prep_plain.routed && !prep_plain.uses_ag);
        assert!(!prep_plain.env.iter().any(|(k, _)| *k == "ANTHROPIC_BASE_URL"));
        let mcp_json = prep_plain.mcp_config.expect("plain session gets Antigravity MCP");
        assert!(mcp_json.contains("/mcp"));

        // Non-Antigravity routed session (e.g. OpenRouter) also exposes Antigravity MCP.
        let mut or_tiers: [Route; 4] = Default::default();
        or_tiers[2] = route("OR", "vendor/m", "");
        let prep_or = prepare(&mk(or_tiers, vec![ag.clone(), ep.clone()]), &dir).unwrap();
        assert!(prep_or.routed && !prep_or.uses_ag);
        assert!(prep_or.mcp_config.is_some());

        // Disabled Antigravity provider does not expose MCP on non-Antigravity sessions.
        ag.disabled = true;
        let prep_disabled = prepare(&mk(Default::default(), vec![ag, ep]), &dir).unwrap();
        assert!(prep_disabled.mcp_config.is_none());
    }

    #[test]
    fn https_proxy_prepare_sets_proxy_env_and_keeps_anthropic_base_url_unset() {
        let ep = Provider {
            name: "OR".into(),
            url: "https://openrouter.ai/api".into(),
            key: "sk-test".into(),
            models: vec!["vendor/m".into()],
            ..Default::default()
        };
        let mut tiers: [Route; 4] = Default::default();
        tiers[2] = route("OR", "vendor/m", "");
        let dir = std::env::temp_dir().display().to_string();
        let l = Launch {
            tiers,
            providers: vec![ep],
            claude_models: Vec::new(),
            claude_off: false,
            folder: dir.clone(),
            bypass: false,
            claude_args: Vec::new(),
            fail_on_limit: false,
            no_paid_fallback: false,
            compress_tool_results: false,
            compact_window: 0,
            hold_hours: 1,
            no_effort_models: vec!["gemini-4-hydrogen-sonar".into()],
            https_proxy: true,
        };
        let p = prepare(&l, &dir).unwrap();
        let get = |name: &str| p.env.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
        assert!(get("ANTHROPIC_BASE_URL").is_none(), "HTTPS proxy mode must not override ANTHROPIC_BASE_URL");
        assert!(get("HTTPS_PROXY").is_some_and(|u| u.starts_with("http://127.0.0.1:")));
        assert_eq!(get("https_proxy"), get("HTTPS_PROXY"));
        let ca = get("NODE_EXTRA_CA_CERTS").expect("NODE_EXTRA_CA_CERTS must be set");
        assert!(std::path::Path::new(&ca).is_file(), "CA file must exist at {ca}");
        let np = get("NO_PROXY").expect("NO_PROXY must be set");
        assert!(np.contains("127.0.0.1") && np.contains("localhost") && np.contains("::1"), "{np}");
        let settings = claude_settings(&p.overrides, &p.env);
        assert!(settings.get("env").and_then(|e| e.get("ANTHROPIC_BASE_URL")).is_none());
        assert_eq!(settings["env"]["API_TIMEOUT_MS"], "3600000");
        assert_eq!(settings["env"]["CLAUDE_CODE_EXPERIMENTAL_CODE_MODE"], "0");
    }

    #[test]
    fn prepare_and_claude_settings_disable_code_mode_on_all_launches() {
        let dir = std::env::temp_dir().display().to_string();
        let l = Launch {
            tiers: Default::default(),
            providers: Vec::new(),
            claude_models: Vec::new(),
            claude_off: false,
            folder: dir.clone(),
            bypass: false,
            claude_args: Vec::new(),
            fail_on_limit: false,
            no_paid_fallback: false,
            compress_tool_results: false,
            compact_window: 0,
            hold_hours: 0,
            no_effort_models: Vec::new(),
            https_proxy: false,
        };
        let p = prepare(&l, &dir).unwrap();
        assert!(p.env.contains(&("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE", "0".into())));
        let settings = claude_settings(&p.overrides, &p.env);
        assert_eq!(settings["env"]["CLAUDE_CODE_EXPERIMENTAL_CODE_MODE"], "0");
    }
}
