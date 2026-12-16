//! Usage tray: while any ccat runs, one helper process (`ccat --ccat-tray`) shows Claude and Antigravity quota in the
//! system tray; clicking it opens the popup (`ccat --ccat-usage X`), a second small process, since winit allows one
//! event loop per process. Both share `usage.json` next to the config: the data and the fetch cooldowns.
//! Claude: Claude Code's own login (read only, never refreshed here) against `/api/oauth/usage`.
//! Antigravity: `retrieveUserQuotaSummary` per Google account.

use crate::providers::antigravity::parse_ag;
use crate::providers::chatgpt::{fetch_account_usage, gpt_bars, gpt_has_login};
use crate::providers::claude::{claude_login, claude_set_up, fetch_claude};
use crate::antigravity;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, fs, path::PathBuf, sync::Mutex, time::Duration};

pub const TRAY_FLAG: &str = "--ccat-tray";
pub const POPUP_FLAG: &str = "--ccat-usage";
/// The Settings window (`--ccat-settings [page]`): its own process, shared by the launcher and the tray.
pub const SETTINGS_FLAG: &str = "--ccat-settings";
/// Set on a tray started by Restart: it waits for the old one to let go of the single-tray mutex.
const RESTART_ENV: &str = "CCAT_TRAY_RESTART";

/// The tray's Reload: each Antigravity account's plan and enabled models asked again (in parallel), then
/// every usage source fetched. Running sessions follow the saved config.
fn reload_all() {
    let (mut cfg, loaded) = crate::load();
    if let Some(p) = cfg.providers.iter_mut().find(|p| p.antigravity) {
        let updated = std::thread::scope(|s| {
            let handles: Vec<_> = p
                .accounts
                .iter_mut()
                .map(|a| {
                    s.spawn(move || {
                        let mut got_models = false;
                        if let Ok((plan_res, models_res)) = antigravity::inspect(a) {
                            if let Ok(plan) = plan_res {
                                a.plan = plan;
                            }
                            if let Ok(models) = models_res {
                                a.models = models;
                                got_models = true;
                            }
                        }
                        got_models
                    })
                })
                .collect();
            handles.into_iter().any(|h| h.join().unwrap_or(false))
        });
        if updated {
            antigravity::sync_provider_models(&mut p.models, &p.accounts);
        }
    }
    let _ = crate::save(&cfg, &loaded);
    refresh(true, true, true, true, true, true);
}
/// How often the tray refreshes: the reference monitor's cadence, gentle on `/api/oauth/usage`'s rate limit.
const POLL_SECS: u64 = 180;
/// The reload buttons can't go faster than this.
const RELOAD_SECS: u64 = 30;
pub(crate) const FIVE_HOURS: u64 = 5 * 3600;
pub(crate) const WEEK: u64 = 7 * 24 * 3600;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Bar {
    pub label: String,
    /// Percent used, 0–100.
    pub used: f64,
    /// Unix time the window resets; 0 = not started.
    pub resets: u64,
    /// Window length in seconds (5 h or a week).
    pub window: u64,
    /// One plan's share of a merged row ("Free", "Pro"): bars with the same label and a part sit side by side.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part: String,
    /// When accounts reset at different times: percentage of total quota that resets at `resets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_pct: Option<u8>,
    /// Provider-supplied reset text when no timestamp is available.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reset_label: String,
    /// Whether this quota expires rather than resets periodically (e.g. bonus credits).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expires: bool,
    /// The provider says this window does not apply now (Antigravity's 5-hour bucket once the week is used up).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

impl Bar {
    /// How far through its window we are, 0–1; `None` before the window starts.
    pub fn elapsed(&self, now: u64) -> Option<f64> {
        (self.resets > 0 && self.window > 0).then(|| (1.0 - self.resets.saturating_sub(now) as f64 / self.window as f64).clamp(0.0, 1.0))
    }

    /// Used up as far as anyone can tell: it reads 100% (99.96% left nothing worth a request).
    pub fn out(&self) -> bool {
        self.used.round() >= 100.0
    }

    /// How it looks: used up (red), 75% or more (orange), a week nearly over with much of it left, so likely to go
    /// to waste (purple), else fine (green).
    pub fn level(&self, now: u64) -> Level {
        if self.out() {
            Level::Full
        } else if self.used >= 75.0 {
            Level::Warn
        // ponytail: a rule of thumb (the last quarter of the week, 25 points behind an even pace)
        } else if self.window == WEEK && self.elapsed(now).is_some_and(|e| e >= 0.75 && self.used + 25.0 < e * 100.0) {
            Level::Low
        } else {
            Level::Ok
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    Ok,
    Low,
    Warn,
    Full,
}

impl Bar {
}

/// One quota source: its bars, the last error, and the fetch bookkeeping both processes respect.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Source {
    pub bars: Vec<Bar>,
    pub error: String,
    pub fetched: u64,
    /// No request before this (a 429's Retry-After).
    pub not_before: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Usage {
    /// "Team", "Max 5x"…; empty when there is no Claude login.
    pub plan: String,
    pub claude: Source,
    /// ChatGPT's aggregated allowance (from enabled Codex logins), plus per-account breakdown for Settings → Codex & Pool scheduling.
    pub chatgpt: Source,
    pub chatgpt_plan: String,
    pub chatgpt_on: bool,
    #[serde(default)]
    pub chatgpt_accounts: HashMap<String, ChatgptAccountUsage>,
    /// Google account email → its quota.
    pub antigravity: HashMap<String, Source>,
    /// Ollama Cloud allowance / balance.
    pub ollama: Source,
    pub ollama_on: bool,
    /// Gemini Web sessions & status.
    pub gemini_web: Source,
    pub gemini_web_on: bool,
    /// Kiro's credits (`kiro_plan` is the subscription), plus per-account breakdown for Settings → Kiro.
    pub kiro: Source,
    pub kiro_on: bool,
    pub kiro_plan: String,
    #[serde(default)]
    pub kiro_accounts: HashMap<String, KiroAccountUsage>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct ChatgptAccountUsage {
    pub plan: String,
    pub source: Source,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct KiroAccountUsage {
    pub plan: String,
    pub bars: Vec<Bar>,
    pub error: String,
    pub fetched: u64,
}

/// The config, read only: the tray runs unseen, so it must never move a file it can't parse aside as `load` does.
pub(crate) fn read_config() -> crate::Config {
    let mut cfg: crate::Config = fs::read_to_string(crate::config_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    for p in cfg.providers.iter_mut().filter(|p| p.chatgpt) {
        crate::providers::chatgpt::migrate_provider(p);
    }
    cfg
}

fn config_stamp() -> Option<std::time::SystemTime> {
    fs::metadata(crate::config_path()).and_then(|m| m.modified()).ok()
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn usage_path() -> PathBuf {
    crate::config_path().with_file_name("usage.json")
}

pub fn load_usage() -> Usage {
    fs::read_to_string(usage_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Written whole and renamed into place: the tray and the popup both read it.
fn save_usage(u: &Usage) {
    let p = usage_path();
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    if fs::write(&tmp, serde_json::to_string_pretty(u).unwrap()).is_ok() {
        let _ = fs::rename(&tmp, &p);
    }
}

/// Modified time of `usage.json`, to notice the other process's writes.
pub fn usage_stamp() -> Option<std::time::SystemTime> {
    fs::metadata(usage_path()).and_then(|m| m.modified()).ok()
}

// ---------------------------------------------------------------- time

/// Unix seconds of an RFC 3339 time ("2026-10-19T12:38:11Z", "…T11:50:00.349366+00:00"); 0 when absent or unreadable.
pub fn parse_time(s: &str) -> u64 {
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (num(0, 4), num(5, 7), num(8, 10), num(11, 13), num(14, 16), num(17, 19)) else { return 0 };
    let rest = s[19..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest.as_bytes().first() {
        Some(b'+' | b'-') => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest.get(1..3).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) * 3600 + rest.get(4..6).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) * 60)
        }
        _ => 0,
    };
    u64::try_from(civil_days(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset).unwrap_or(0)
}

/// Days since 1970-01-01 of a date (Howard Hinnant's days_from_civil).
pub(crate) fn civil_days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The date of a day number (civil_from_days).
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The local calendar day of a unix time, as a day number.
pub(crate) fn local_day(t: u64) -> i64 {
    let (y, m, d) = local_date(t);
    civil_days(y, m, d)
}

#[cfg(windows)]
pub fn local_date(t: u64) -> (i64, i64, i64) {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    let ticks = t.min(1 << 40) * 10_000_000 + 116_444_736_000_000_000; // a corrupt huge `t` must not overflow
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: plain out-parameters on the stack.
    unsafe {
        let (mut utc, mut loc): (SYSTEMTIME, SYSTEMTIME) = (std::mem::zeroed(), std::mem::zeroed());
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            return civil_from_days((t / 86_400) as i64);
        }
        (loc.wYear as i64, loc.wMonth as i64, loc.wDay as i64)
    }
}

#[cfg(unix)]
pub fn local_date(t: u64) -> (i64, i64, i64) {
    let sec = (t.min(i64::MAX as u64)) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    unsafe {
        if libc::localtime_r(&sec, tm.as_mut_ptr()).is_null() {
            civil_from_days((t / 86_400) as i64)
        } else {
            let tm = tm.assume_init();
            ((tm.tm_year + 1900) as i64, (tm.tm_mon + 1) as i64, tm.tm_mday as i64)
        }
    }
}

#[cfg(not(any(windows, unix)))]
pub fn local_date(t: u64) -> (i64, i64, i64) {
    civil_from_days((t / 86_400) as i64)
}

/// Local (weekday 0 = Sunday, hour, minute) of a unix time.
#[cfg(windows)]
pub fn local(t: u64) -> (u16, u16, u16) {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    let ticks = t.min(1 << 40) * 10_000_000 + 116_444_736_000_000_000; // a corrupt huge `t` must not overflow
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: plain out-parameters on the stack.
    unsafe {
        let (mut utc, mut loc): (SYSTEMTIME, SYSTEMTIME) = (std::mem::zeroed(), std::mem::zeroed());
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            return utc_parts(t);
        }
        (loc.wDayOfWeek, loc.wHour, loc.wMinute)
    }
}

#[cfg(unix)]
pub fn local(t: u64) -> (u16, u16, u16) {
    let sec = (t.min(i64::MAX as u64)) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    unsafe {
        if libc::localtime_r(&sec, tm.as_mut_ptr()).is_null() {
            utc_parts(t)
        } else {
            let tm = tm.assume_init();
            (tm.tm_wday as u16, tm.tm_hour as u16, tm.tm_min as u16)
        }
    }
}

#[cfg(not(any(windows, unix)))]
pub fn local(t: u64) -> (u16, u16, u16) {
    utc_parts(t)
}

fn utc_parts(t: u64) -> (u16, u16, u16) {
    (((t / 86_400 + 4) % 7) as u16, (t % 86_400 / 3600) as u16, (t % 3600 / 60) as u16)
}

/// "Resets in 30m (22:00)" within an hour, natural today/tomorrow/2-6 days ("tonight (22:00)", "tomorrow morning (09:00)", "in 3 days (14:00)"), "Resets on 30/10 (10:00)" beyond 6 days.
/// When accounts reset at different times, specifies the fraction freed: "{pct}% free ...".
pub fn reset_text(resets: u64, now: u64, pct: Option<u8>) -> String {
    if resets == 0 {
        return "Starts when used".into();
    }
    if resets <= now {
        return "Resetting…".into();
    }
    let left = resets - now;
    let (_, h, m) = local(resets);
    let days = if left < 3600 { 0 } else { (local_day(resets) - local_day(now)).max(0) };
    let date = if days >= 7 {
        let (_, mo, d) = local_date(resets);
        Some((mo, d))
    } else {
        None
    };
    format_reset(left, days, h, m, date, pct)
}

fn format_reset(left: u64, days: i64, h: u16, m: u16, date: Option<(i64, i64)>, pct: Option<u8>) -> String {
    let prefix = match pct {
        Some(p) => format!("{p}% free "),
        None => "Resets ".into(),
    };
    let label = if left < 3600 {
        format!("in {}m", (left / 60).max(1))
    } else {
        match days {
            0 => match h {
                0..6 => "early morning".into(),
                6..12 => "morning".into(),
                12..18 => "afternoon".into(),
                _ => "tonight".into(),
            },
            1 => match h {
                0..6 => "early morning tomorrow".into(),
                6..12 => "tomorrow morning".into(),
                12..18 => "tomorrow afternoon".into(),
                _ => "tomorrow night".into(),
            },
            2..=6 => format!("in {days} days"),
            _ => {
                let (mo, d) = date.unwrap_or((0, 0));
                return format!("{prefix}on {d:02}/{mo:02} ({h:02}:{m:02})");
            }
        }
    };
    format!("{prefix}{label} ({h:02}:{m:02})")
}

// ---------------------------------------------------------------- Claude

pub(crate) fn dirs_home() -> PathBuf {
    PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default())
}

/// "team" → "Team", "max" + "default_claude_max_20x" → "Max 20x".
pub(crate) fn plan_name(kind: &str, tier: &str) -> String {
    let mut name: String = kind.chars().take(1).flat_map(char::to_uppercase).chain(kind.chars().skip(1)).collect();
    if kind == "max" {
        if let Some(x) = tier.rsplit('_').next().filter(|x| x.ends_with('x')) {
            name = format!("{name} {x}");
        }
    }
    name
}

// ---------------------------------------------------------------- Antigravity

/// Google access tokens live an hour: kept per refresh token so a poll every few minutes doesn't refresh each time.
pub(crate) fn google_token(refresh: &str) -> Result<String, String> {
    static CACHE: Mutex<Option<HashMap<String, (String, std::time::Instant)>>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap();
    let cache = g.get_or_insert_with(HashMap::new);
    if let Some((t, _)) = cache.get(refresh).filter(|(_, exp)| *exp > std::time::Instant::now() + Duration::from_secs(60)) {
        return Ok(t.clone());
    }
    let (t, life) = antigravity::refresh(refresh)?;
    cache.insert(refresh.to_string(), (t.clone(), std::time::Instant::now() + life));
    Ok(t)
}

/// The Antigravity bars of `group` ("" = every group, each label led by its name). Per group: a session bar, the
/// 5-hour use of the accounts that still have some of their week (none: no bar, the week decides), and a weekly row
/// with one bar per plan. Accounts are averaged only within a plan: they have the same quota, so their average means
/// something, while one across plans (a free account has no 5-hour bucket at all) is a number no account has.
pub fn ag_bars(sources: &[(&antigravity::Account, &Source)], group: &str) -> Vec<Bar> {
    let name = |b: &Bar| b.label.split(" (").next().unwrap_or("").to_string();
    let mut groups: Vec<String> = Vec::new();
    for g in sources.iter().flat_map(|(_, s)| &s.bars).map(name) {
        if !groups.contains(&g) && (group.is_empty() || g == group) {
            groups.push(g);
        }
    }
    groups.sort_by_key(|g| match g.as_str() {
        "Gemini" => 0,
        "Argon" => 1,
        "Claude" => 2,
        _ => 3,
    });
    let mut out = Vec::new();
    for g in &groups {
        let label = |what: &str| if group.is_empty() { format!("{g} · {what}") } else { what.to_string() };
        fn find<'a>(s: &'a Source, g: &str, w: u64) -> Option<&'a Bar> {
            s.bars.iter().find(|b| b.label.split(" (").next() == Some(g) && b.window == w)
        }
        // (5-hour, weekly, plan rank) per account
        let each: Vec<_> = sources.iter().map(|(a, s)| (find(s, g, FIVE_HOURS), find(s, g, WEEK), antigravity::rank(&a.plan))).collect();
        // The average use, soonest reset, and percentage that resets if accounts differ.
        let avg = |bars: Vec<&Bar>| {
            if bars.is_empty() {
                return None;
            }
            let used = bars.iter().map(|b| b.used).sum::<f64>() / bars.len() as f64;
            let active: Vec<u64> = bars.iter().map(|b| b.resets).filter(|r| *r > 0).collect();
            let resets = active.iter().copied().min().unwrap_or(0);
            let reset_pct = if resets > 0 && bars.len() > 1 {
                let matching = bars.iter().filter(|b| b.resets > 0 && b.resets.saturating_sub(resets) <= 600).count();
                if matching < bars.len() {
                    Some(((matching as f64 / bars.len() as f64) * 100.0).round() as u8)
                } else {
                    None
                }
            } else {
                None
            };
            Some((used, resets, reset_pct))
        };
        if let Some((used, resets, reset_pct)) = avg(each.iter().filter(|e| !e.1.is_some_and(Bar::out)).filter_map(|e| e.0).collect()) {
            out.push(Bar { label: label("Session (5hr)"), used, resets, window: FIVE_HOURS, part: String::new(), reset_pct, ..Default::default() });
        }
        let mut ranks: Vec<u8> = each.iter().filter(|e| e.1.is_some()).map(|e| e.2).collect();
        ranks.sort();
        ranks.dedup();
        for r in &ranks {
            if let Some((used, resets, reset_pct)) = avg(each.iter().filter(|e| e.2 == *r).filter_map(|e| e.1).collect()) {
                let part = if ranks.len() > 1 { ["Free", "Other", "Plus", "Pro", "Ultra"][*r as usize].to_string() } else { String::new() };
                out.push(Bar { label: label("Weekly (7 day)"), used, resets, window: WEEK, part, reset_pct, ..Default::default() });
            }
        }
    }
    out
}

/// The Antigravity accounts of `view` ("" = all, else one email) with their last answers; failed ones only if
/// `stale` (every one failed: their last answers, greyed out). A turned-off account is left out of the "all" view (its
/// numbers would skew the averages and the reset percentage); picked on its own, it still shows.
fn ag_sources<'a>(u: &'a Usage, accounts: &'a [antigravity::Account], view: &str, stale: bool) -> Vec<(&'a antigravity::Account, &'a Source)> {
    accounts.iter().filter(|a| if view.is_empty() { !a.disabled } else { a.email == view }).filter_map(|a| u.antigravity.get(&a.email).map(|s| (a, s))).filter(|(_, s)| stale || s.error.is_empty()).collect()
}

/// The Antigravity bars the popup shows, which the tray dial and tooltip follow.
pub fn ag_view(u: &Usage, accounts: &[antigravity::Account], view: &str, group: &str) -> Vec<Bar> {
    ag_bars(&ag_sources(u, accounts, view, false), group)
}

/// What a Claude or ChatGPT section shows: once the week is used up only the weekly bar (the week decides), and
/// per-model weekly bars (Fable) only when `models`.
pub(crate) fn tidy(bars: &[Bar], models: bool) -> Vec<Bar> {
    let week = |b: &Bar| b.label == "Weekly (7 day)";
    let week_out = bars.iter().any(week) && bars.iter().filter(|b| week(b)).all(Bar::out);
    bars.iter().filter(|b| week(b) || (!week_out && (models || b.window != WEEK))).cloned().collect()
}

// ---------------------------------------------------------------- refresh

/// Whether Ollama is configured with an API key and enabled in settings.
pub fn ollama_active(cfg: &crate::Config) -> bool {
    cfg.providers.iter().any(|p| p.ollama && !p.disabled && !p.key.trim().is_empty())
}

/// Whether Kiro is enabled with at least one non-API-key account (whose credits can be queried).
pub fn kiro_active(cfg: &crate::Config) -> bool {
    cfg.providers.iter().any(|p| p.kiro && !p.disabled && p.kiro_accounts.iter().any(|a| !a.disabled && !a.is_api_key()))
}

/// Whether Gemini Web is enabled in settings.
pub fn gemini_web_active(cfg: &crate::Config) -> bool {
    cfg.providers.iter().any(|p| p.gemini_web && !p.disabled)
}

fn due(s: &Source, force: bool, now: u64) -> bool {
    now >= s.not_before && now.saturating_sub(s.fetched) >= if force { RELOAD_SECS } else { POLL_SECS }
}

/// ChatGPT's usage asked again at once across all Codex-connected accounts.
pub fn refresh_chatgpt() -> Usage {
    let mut u = load_usage();
    (u.chatgpt.fetched, u.chatgpt.not_before) = (0, 0);
    for e in u.chatgpt_accounts.values_mut() {
        (e.source.fetched, e.source.not_before) = (0, 0);
    }
    save_usage(&u);
    refresh(false, false, true, false, false, false)
}

/// Refreshes a single Codex account's `wham/usage` immediately (and updates the aggregated summary).
pub fn refresh_chatgpt_account(key: &str) -> Usage {
    let mut u = load_usage();
    (u.chatgpt.fetched, u.chatgpt.not_before) = (0, 0);
    let e = u.chatgpt_accounts.entry(key.to_string()).or_default();
    (e.source.fetched, e.source.not_before) = (0, 0);
    save_usage(&u);
    refresh(false, false, true, false, false, false)
}

pub fn refresh_kiro() -> Usage {
    let mut u = load_usage();
    (u.kiro.fetched, u.kiro.not_before) = (0, 0);
    for a in u.kiro_accounts.values_mut() {
        a.fetched = 0;
    }
    save_usage(&u);
    refresh(false, false, false, false, false, true)
}

/// Fetches whatever is due (`force` = a reload click: due after `RELOAD_SECS` instead of `POLL_SECS`; a 429's wait
/// always holds), then saves. Errors stay with their own source.
pub fn refresh(force_claude: bool, force_ag: bool, force_gpt: bool, force_ollama: bool, force_gw: bool, force_kiro: bool) -> Usage {
    let cfg = read_config();
    let accounts: Vec<antigravity::Account> = cfg.providers.iter().filter(|p| p.antigravity).flat_map(|p| p.accounts.clone()).collect();
    let mut u = load_usage();
    let t = now();
    match claude_login() {
        None => (u.plan, u.claude) = (String::new(), Source::default()),
        Some(Err(e)) => {
            let (plan, msg) = e.split_once('|').unwrap_or(("", &e));
            u.plan = plan.into();
            u.claude.error = msg.into();
        }
        Some(Ok((token, plan))) if due(&u.claude, force_claude, t) => {
            u.plan = plan;
            u.claude.fetched = t;
            match fetch_claude(&token) {
                Ok(bars) => (u.claude.bars, u.claude.error) = (bars, String::new()),
                Err((e, wait)) => (u.claude.error, u.claude.not_before) = (e, t + wait),
            }
        }
        Some(Ok((_, plan))) => u.plan = plan,
    }
    let gpt_accounts: Vec<crate::providers::chatgpt::ChatgptAccount> = cfg
        .providers
        .iter()
        .filter(|p| p.chatgpt && !p.disabled)
        .flat_map(|p| p.chatgpt_accounts.iter().filter(|a| a.has_codex()).cloned())
        .collect();
    u.chatgpt_accounts.retain(|k, _| gpt_accounts.iter().any(|a| a.key == *k));
    u.chatgpt_on = gpt_has_login(&cfg);
    if gpt_accounts.is_empty() {
        (u.chatgpt, u.chatgpt_plan) = (Source::default(), String::new());
    } else {
        for a in &gpt_accounts {
            let entry = u.chatgpt_accounts.entry(a.key.clone()).or_default();
            if (!a.disabled || entry.source.fetched == 0) && due(&entry.source, force_gpt, t) {
                entry.source.fetched = t;
                match fetch_account_usage(a) {
                    Ok((plan, bars)) => {
                        if !plan.is_empty() {
                            entry.plan = plan;
                        }
                        entry.source.bars = bars;
                        entry.source.error.clear();
                    }
                    Err((e, wait)) => {
                        entry.source.error = e;
                        entry.source.not_before = t + wait;
                    }
                }
            }
        }
        if !u.chatgpt_on {
            (u.chatgpt, u.chatgpt_plan) = (Source::default(), String::new());
        } else {
            let enabled_pairs: Vec<_> = gpt_accounts
                .iter()
                .filter(|a| !a.disabled)
                .filter_map(|a| {
                    let e = u.chatgpt_accounts.get(&a.key)?;
                    let plan = if e.plan.is_empty() { &a.plan } else { &e.plan };
                    Some((plan.as_str(), &e.source))
                })
                .collect();
            let healthy: Vec<_> = enabled_pairs
                .iter()
                .copied()
                .filter(|(_, s)| s.error.is_empty() && !s.bars.is_empty())
                .collect();
            if !healthy.is_empty() {
                u.chatgpt.bars = gpt_bars(&healthy);
                u.chatgpt.error.clear();
                u.chatgpt.fetched = healthy.iter().map(|(_, s)| s.fetched).max().unwrap_or(t);
                let mut plans: Vec<String> = healthy
                    .iter()
                    .filter(|(plan, _)| !plan.is_empty())
                    .map(|(plan, _)| plan_name(&plan.to_lowercase(), ""))
                    .collect();
                plans.sort_unstable();
                plans.dedup();
                u.chatgpt_plan = match (healthy.len(), plans.len()) {
                    (1, _) => plans.into_iter().next().unwrap_or_default(),
                    (n, 1) => format!("{} · {n}", plans[0]),
                    (n, _) => format!("{n} accts"),
                };
            } else if let Some((_, first_err)) = enabled_pairs.iter().find(|(_, s)| !s.error.is_empty()) {
                u.chatgpt.error = first_err.error.clone();
                u.chatgpt.fetched = first_err.fetched;
                u.chatgpt.bars = gpt_bars(&enabled_pairs);
            } else {
                (u.chatgpt, u.chatgpt_plan) = (Source::default(), String::new());
            }
        }
    }
    u.antigravity.retain(|email, _| accounts.iter().any(|a| a.email == *email));
    for a in &accounts {
        let s = u.antigravity.entry(a.email.clone()).or_default();
        if !due(s, force_ag, t) {
            continue;
        }
        s.fetched = t;
        match google_token(&a.refresh).and_then(|tok| antigravity::quota_summary(&tok, &a.project)) {
            Ok(v) => (s.bars, s.error) = (parse_ag(&v), String::new()),
            Err(e) => s.error = e,
        }
    }
    let ol_active = ollama_active(&cfg);
    u.ollama_on = ol_active;
    if !ol_active {
        u.ollama = Source::default();
    } else if let Some(ol) = cfg.providers.iter().find(|p| p.ollama && !p.disabled && !p.key.trim().is_empty()) {
        if due(&u.ollama, force_ollama, t) {
            u.ollama.fetched = t;
            match crate::ollama::fetch_balance(&ol.url, &ol.key) {
                Ok(bars) => (u.ollama.bars, u.ollama.error) = (bars, String::new()),
                Err(e) => u.ollama.error = e,
            }
        }
    }
    let gw_active = gemini_web_active(&cfg);
    u.gemini_web_on = gw_active;
    if !gw_active {
        u.gemini_web = Source::default();
    } else if due(&u.gemini_web, force_gw, t) {
        u.gemini_web.fetched = t;
        let (bars, err) = crate::providers::gemini_web::fetch_usage_bars(&cfg);
        u.gemini_web.bars = bars;
        u.gemini_web.error = err;
    }
    u.kiro_on = kiro_active(&cfg);
    if !u.kiro_on {
        (u.kiro, u.kiro_plan) = (Source::default(), String::new());
        u.kiro_accounts.clear();
    } else {
        let kaccounts: Vec<crate::kiro::KiroAccount> = cfg
            .providers
            .iter()
            .filter(|p| p.kiro && !p.disabled)
            .flat_map(|p| p.kiro_accounts.iter().filter(|a| !a.is_api_key()).cloned())
            .collect();
        let active_ids: Vec<String> = kaccounts.iter().map(|a| a.stable_id()).collect();
        u.kiro_accounts.retain(|id, _| active_ids.contains(id));
        for mut acc in kaccounts {
            let id = acc.stable_id();
            let entry = u.kiro_accounts.entry(id).or_default();
            if force_kiro || t.saturating_sub(entry.fetched) >= POLL_SECS {
                entry.fetched = t;
                match crate::kiro::fetch_account_usage(&mut acc) {
                    Ok((plan, bars)) => {
                        entry.plan = plan;
                        entry.bars = bars;
                        entry.error.clear();
                    }
                    Err(e) => entry.error = e,
                }
            }
        }
        // Summary for tray / usage popup: first enabled non-error account, else first enabled account.
        let primary = cfg
            .providers
            .iter()
            .filter(|p| p.kiro && !p.disabled)
            .flat_map(|p| p.kiro_accounts.iter().filter(|a| !a.disabled && !a.is_api_key()))
            .filter_map(|a| u.kiro_accounts.get(&a.stable_id()))
            .max_by_key(|s| (s.error.is_empty(), !s.bars.is_empty()));
        if let Some(s) = primary {
            u.kiro_plan = s.plan.clone();
            u.kiro.bars = s.bars.clone();
            u.kiro.error = s.error.clone();
            u.kiro.fetched = s.fetched;
        }
    }
    save_usage(&u);
    u
}

// ---------------------------------------------------------------- tray icon

/// One source on the tray icon: its 5-hour use (the number) and its weekly use (the arc).
#[derive(Clone, Debug, Default)]
pub struct Dial {
    pub five: Option<Bar>,
    pub week: Option<Bar>,
}

/// A usage source: what the popup's sections and the tray dial's parts are made of.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Src {
    Claude,
    ChatGpt,
    Antigravity,
    Ollama,
    GeminiWeb,
    Kiro,
}

impl Src {
    pub const ALL: [Src; 6] = [Src::Claude, Src::ChatGpt, Src::Antigravity, Src::Ollama, Src::GeminiWeb, Src::Kiro];

    /// What the user sees (the stored `name` stays "ChatGPT").
    fn label(self) -> &'static str {
        crate::providers::label(self.name())
    }

    fn name(self) -> &'static str {
        match self {
            Src::Claude => "Claude",
            Src::ChatGpt => "ChatGPT",
            Src::Antigravity => "Antigravity",
            Src::Ollama => "Ollama",
            Src::GeminiWeb => "Gemini Web",
            Src::Kiro => "Kiro",
        }
    }
}

/// The saved `source_order` as sources: known names in their saved order, then the rest in the default order,
/// so a missing, short or garbled list still gives all three.
fn ordered(saved: &[String]) -> Vec<Src> {
    let mut out: Vec<Src> = Vec::new();
    for n in saved {
        if let Some(s) = Src::ALL.into_iter().find(|s| s.name() == n) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    let rest: Vec<Src> = Src::ALL.into_iter().filter(|s| !out.contains(s)).collect();
    out.extend(rest);
    out
}

/// Which sources the applied tiers route to, primary or fallback (endpoints have no usage source).
fn uses(cfg: &crate::Config) -> [bool; 6] {
    let mut on = [false; 6];
    for r in &cfg.tiers {
        for name in std::iter::once(&r.provider).chain(r.fallbacks.iter().map(|f| &f.provider)) {
            match cfg.providers.iter().find(|p| p.name == *name && !p.disabled) {
                _ if name.is_empty() && !cfg.claude_off => on[0] = true,
                Some(p) if p.chatgpt => on[1] = true,
                Some(p) if p.antigravity => on[2] = true,
                Some(p) if p.ollama => on[3] = true,
                Some(p) if p.gemini_web => on[4] = true,
                Some(p) if p.kiro => on[5] = true,
                _ => {}
            }
        }
    }
    on
}

/// The sources to show, in the saved order: those set up (`avail`, indexed like `Src::ALL`), narrowed to the
/// profile's when following it, unless that would leave nothing.
fn shown(cfg: &crate::Config, mode: crate::ViewMode, avail: [bool; 6]) -> Vec<Src> {
    let mine = uses(cfg);
    let pick = |follow: bool| -> Vec<Src> { ordered(&cfg.source_order).into_iter().filter(|s| avail[*s as usize] && (!follow || mine[*s as usize])).collect() };
    let v = pick(mode == crate::ViewMode::Follow);
    if v.is_empty() { pick(false) } else { v }
}

fn tray_sources(cfg: &crate::Config, u: &Usage, claude: bool) -> (Vec<Src>, Vec<Bar>) {
    let accounts = ag_accounts(cfg);
    let ag = ag_view(u, &accounts, ag_selected_view(cfg, &accounts), &cfg.ag_group);
    let sources = shown(cfg, cfg.tray_mode, [
        claude && !cfg.claude_off,
        gpt_has_login(cfg) && (!u.chatgpt.bars.is_empty() || !u.chatgpt.error.is_empty() || u.chatgpt.fetched == 0),
        !ag.is_empty(),
        ollama_active(cfg),
        gemini_web_active(cfg),
        kiro_active(cfg),
    ]);
    (sources, ag)
}

/// One dial part per shown source, in order. Antigravity takes the worse of its groups (Gemini, Claude & GPT)
/// in the chosen view.
pub fn icon_dials(u: &Usage, shown: &[Src], ag: &[Bar]) -> Vec<Dial> {
    let find = |bars: &[Bar], window: u64| bars.iter().filter(|b| b.window == window).max_by(|a, b| a.used.total_cmp(&b.used)).cloned();
    let dial = |s: &Source| {
        let bars = if s.error.is_empty() { s.bars.as_slice() } else { &[] };
        Dial { five: find(bars, FIVE_HOURS), week: find(bars, WEEK) }
    };
    shown
        .iter()
        .map(|s| match s {
            Src::Claude => dial(&u.claude),
            Src::ChatGpt => dial(&u.chatgpt),
            Src::Ollama => dial(&u.ollama),
            Src::GeminiWeb => dial(&u.gemini_web),
            Src::Kiro => {
                let bars = if u.kiro.error.is_empty() { u.kiro.bars.as_slice() } else { &[] };
                let monthly = bars.iter().find(|b| !is_bonus_bar(b) && (b.label == "Monthly:" || b.label.starts_with("Monthly"))).cloned();
                let bonus = bars.iter().filter(|b| is_bonus_bar(b)).max_by(|a, b| a.used.total_cmp(&b.used)).cloned();
                Dial { five: bonus, week: monthly }
            }
            // Antigravity: within a row the plan with the most room (any of them serves those models), across model
            // groups the fullest (each group is different models)
            Src::Antigravity => {
                let pick = |w: u64| {
                    let row_best = |l: &str| ag.iter().filter(|b| b.window == w && b.label == l).min_by(|a, b| a.used.total_cmp(&b.used));
                    ag.iter().filter(|b| b.window == w).filter_map(|b| row_best(&b.label)).max_by(|a, b| a.used.total_cmp(&b.used)).cloned()
                };
                Dial { five: pick(FIVE_HOURS), week: pick(WEEK) }
            }
        })
        .collect()
}

/// An arc of the dial: centre-line radius, start angle and signed sweep (radians, y up; negative = clockwise),
/// half its thickness. Ends are rounded.
struct Arc {
    r: f32,
    start: f32,
    sweep: f32,
    half: f32,
}

impl Arc {
    /// How much of pixel (x, y) (offsets from the centre, y up) the first `f` of the arc covers, 0–1.
    fn cover(&self, x: f32, y: f32, f: f32) -> f32 {
        if f <= 0.0 {
            return 0.0;
        }
        let span = self.sweep.abs() * f.min(1.0);
        let tau = std::f32::consts::TAU;
        let along = ((y.atan2(x) - self.start) * self.sweep.signum()).rem_euclid(tau);
        let dist = if along <= span {
            ((x * x + y * y).sqrt() - self.r).abs()
        } else {
            let end = |a: f32| ((x - self.r * a.cos()).powi(2) + (y - self.r * a.sin()).powi(2)).sqrt();
            end(self.start).min(end(self.start + span * self.sweep.signum()))
        };
        (self.half - dist + 0.5).clamp(0.0, 1.0)
    }
}

/// RGBA pixels of a `size`² tray icon, one part per dial (1–3), each a pie of its weekly use inside a ring arc of
/// its 5-hour use. One: a full pie in a full ring, filling clockwise from the top. Two: a dial cut across the
/// middle, the first above, the second below, both filling from the left. Three: 120° sectors, the first centred
/// at 12 o'clock, then 4 and 8, each filling clockwise from its start edge. Blank bands separate the parts.
/// Light taskbar → black ink; orange from 75%, red when used up.
pub fn icon_pixels(size: u32, dials: &[Dial], light_taskbar: bool, now: u64) -> Vec<u8> {
    use std::f32::consts::{PI, TAU};
    let s = size as f32;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let ink: [u8; 3] = if light_taskbar { [0, 0, 0] } else { [255, 255, 255] };
    let tint = |b: Option<&Bar>| match b.map(|b| b.level(now)) {
        Some(Level::Full) => [224, 80, 80],
        Some(Level::Warn) => [240, 150, 50],
        _ => ink,
    };
    let (c, outer) = (s / 2.0, s / 2.0 - 0.5);
    let w = (s * 0.13).max(2.0);
    let r = outer - w / 2.0;
    let inner = outer - w;
    let gap = (s * 0.06).max(1.0); // half a blank band
    let blank = Dial::default();
    let dials: Vec<&Dial> = if dials.is_empty() { vec![&blank] } else { dials.iter().take(3).collect() };
    let n = dials.len();
    let span = TAU / n as f32;
    // Each part's start angle and direction (-1 clockwise, +1 counter-clockwise; y up).
    let starts: Vec<(f32, f32)> = match n {
        1 => vec![(PI / 2.0, -1.0)],
        2 => vec![(PI, -1.0), (-PI, 1.0)],
        _ => (0..3).map(|k| (5.0 * PI / 6.0 - k as f32 * TAU / 3.0, -1.0)).collect(),
    };
    // Ends clear the bands, caps included.
    let t0 = ((gap + w / 2.0) / r).clamp(0.0, 1.0).asin();
    let arcs: Vec<Arc> = starts
        .iter()
        .map(|&(a, d)| if n == 1 { Arc { r, start: a, sweep: -TAU + 0.001, half: w / 2.0 } } else { Arc { r, start: a + d * t0, sweep: d * (span - 2.0 * t0), half: w / 2.0 } })
        .collect();
    // The pies sit inside the ring with a gap, clipped to their sector by the two bounding rays.
    let pie_r_normal = inner - (s * 0.07).max(1.0);
    let pie = |x: f32, y: f32, (start, dir): (f32, f32), f: f32, pie_r: f32| -> f32 {
        let d = x.hypot(y);
        let mut cover = (pie_r - d + 0.5).clamp(0.0, 1.0);
        if n > 1 {
            let side = |a: f32| a.cos() * y - a.sin() * x; // which side of the ray at angle a
            cover *= (dir * side(start) - gap + 0.5).clamp(0.0, 1.0) * (-dir * side(start + dir * span) - gap + 0.5).clamp(0.0, 1.0);
        }
        if f < 1.0 {
            let along = ((y.atan2(x) - start) * dir).rem_euclid(TAU);
            cover *= (d * (span * f.max(0.0) - along) + 0.5).clamp(0.0, 1.0);
        }
        cover
    };
    for py in 0..size {
        for pxx in 0..size {
            let (x, y) = (pxx as f32 + 0.5 - c, c - (py as f32 + 0.5));
            let (mut rgb, mut a) = (ink, 0.0f32);
            for (i, dial) in dials.iter().enumerate() {
                let has_ring = dial.five.is_some();
                let pie_r = if has_ring { pie_r_normal } else { outer };
                let week = dial.week.as_ref();
                let track = pie(x, y, starts[i], 1.0, pie_r) * 80.0 / 255.0;
                let fill = pie(x, y, starts[i], week.map_or(0.0, |b| b.used as f32 / 100.0), pie_r);
                if track + fill > 0.0 {
                    rgb = if fill > 0.0 { tint(week) } else { ink };
                    a = fill + (1.0 - fill) * track;
                }
                if let Some(five) = dial.five.as_ref() {
                    let track = arcs[i].cover(x, y, 1.0) * 80.0 / 255.0;
                    let fill = arcs[i].cover(x, y, five.used as f32 / 100.0);
                    if track + fill > 0.0 {
                        rgb = if fill > 0.0 { tint(Some(five)) } else { ink };
                        a = fill + (1.0 - fill) * track;
                    }
                }
            }
            let i = ((py * size + pxx) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], (a * 255.0).round() as u8]);
        }
    }

    px
}

/// "Claude 5h 39% · 7d 35%" style lines for the tooltip, one per shown source (Windows cuts it at 127 characters).
pub fn tooltip(u: &Usage, shown: &[Src], ag: &[Bar]) -> String {
    let short = |bars: &[Bar]| {
        let pick = |w| bars.iter().filter(|b| b.window == w).map(|b| b.used).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        [("5h", pick(FIVE_HOURS)), ("7d", pick(WEEK))].iter().filter_map(|(n, v)| v.map(|v| format!("{n} {v:.0}%"))).collect::<Vec<_>>().join(" · ")
    };
    let short_kiro = |bars: &[Bar]| {
        let monthly = bars.iter().find(|b| !is_bonus_bar(b) && (b.label == "Monthly:" || b.label.starts_with("Monthly"))).map(|b| format!("Monthly {:.0}%", b.used));
        let bonus = bars.iter().filter(|b| is_bonus_bar(b)).max_by(|a, b| a.used.total_cmp(&b.used)).map(|b| {
            let name = crate::providers::kiro::enhance_bonus_name(&b.label);
            format!("{name} {:.0}%", b.used)
        });
        [monthly, bonus].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    };
    let mut lines = vec!["ccat usage".to_string()];
    for s in shown {
        // Antigravity reads as its dial does.
        let d = icon_dials(u, &[Src::Antigravity], ag).pop().unwrap_or_default();
        let ag_src = Source { bars: d.five.into_iter().chain(d.week).collect(), ..Default::default() };
        let src = match s {
            Src::Claude => &u.claude,
            Src::ChatGpt => &u.chatgpt,
            Src::Antigravity => &ag_src,
            Src::Ollama => &u.ollama,
            Src::GeminiWeb => &u.gemini_web,
            Src::Kiro => &u.kiro,
        };
        lines.push(if src.error.is_empty() {
            let details = if *s == Src::Kiro { short_kiro(&src.bars) } else { short(&src.bars) };
            if details.is_empty() { s.label().to_string() } else { format!("{} {}", s.label(), details) }
        } else {
            format!("{}: see window", s.label())
        });
    }
    lines.join("\n").chars().take(127).collect()
}

// ---------------------------------------------------------------- tray process (macOS)

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::{class, msg_send, sel};
    use objc2::runtime::{AnyClass, AnyObject, Sel};
    use std::{
        fs::{File, OpenOptions},
        os::unix::fs::OpenOptionsExt,
        os::unix::io::AsRawFd,
        path::PathBuf,
        sync::Mutex,
        time::{Duration, Instant},
    };

    #[repr(C)]
    #[derive(Copy, Clone, Debug, Default)]
    pub struct NSPoint {
        pub x: f64,
        pub y: f64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug, Default)]
    pub struct NSSize {
        pub width: f64,
        pub height: f64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug, Default)]
    pub struct NSRect {
        pub origin: NSPoint,
        pub size: NSSize,
    }

    unsafe impl objc2::Encode for NSPoint {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGPoint", &[objc2::Encoding::Double, objc2::Encoding::Double]);
    }

    unsafe impl objc2::Encode for NSSize {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGSize", &[objc2::Encoding::Double, objc2::Encoding::Double]);
    }

    unsafe impl objc2::Encode for NSRect {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGRect", &[NSPoint::ENCODING, NSSize::ENCODING]);
    }

    fn lockfile_path() -> PathBuf {
        crate::config_path().with_file_name("tray.lock")
    }

    pub fn tray_running() -> bool {
        let path = lockfile_path();
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) {
            let res = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if res != 0 {
                return true;
            }
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
        false
    }

    pub fn claim() -> Option<File> {
        let path = lockfile_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let res = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if res == 0 {
            Some(file)
        } else {
            None
        }
    }

    unsafe fn ns_string(s: &str) -> *mut AnyObject {
        let cls = class!(NSString);
        msg_send![cls, stringWithBytes: s.as_ptr(), length: s.len(), encoding: 4usize]
    }

    unsafe fn create_ns_image(pixels: &[u8], size: u32) -> *mut AnyObject {
        let rep: *mut AnyObject = msg_send![class!(NSBitmapImageRep), alloc];
        let mut planes = [pixels.as_ptr()];
        let rep: *mut AnyObject = msg_send![
            rep,
            initWithBitmapDataPlanes: planes.as_mut_ptr(),
            pixelsWide: size as isize,
            pixelsHigh: size as isize,
            bitsPerSample: 8isize,
            samplesPerPixel: 4isize,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: ns_string("NSDeviceRGBColorSpace"),
            bytesPerRow: (size * 4) as isize,
            bitsPerPixel: 32isize
        ];
        if rep.is_null() {
            return std::ptr::null_mut();
        }
        let image: *mut AnyObject = msg_send![class!(NSImage), alloc];
        let pt = (size / 2) as f64;
        let image: *mut AnyObject = msg_send![image, initWithSize: NSSize { width: pt, height: pt }];
        let _: () = msg_send![image, addRepresentation: rep];
        image
    }

    static STATE: Mutex<State> = Mutex::new(State {
        menu: None,
        status_item: None,
    });

    struct State {
        menu: Option<*mut AnyObject>,
        status_item: Option<*mut AnyObject>,
    }
    unsafe impl Send for State {}

    unsafe extern "C" fn status_item_clicked(_this: *mut AnyObject, _cmd: Sel, sender: *mut AnyObject) {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let event: *mut AnyObject = msg_send![app, currentEvent];
        let event_type: usize = if !event.is_null() { msg_send![event, type] } else { 0 };
        let modifier_flags: usize = if !event.is_null() { msg_send![event, modifierFlags] } else { 0 };

        let is_right_click = event_type == 3 || (modifier_flags & 0x0004_0000) != 0;

        if is_right_click {
            let guard = STATE.lock().unwrap();
            if let (Some(menu), Some(item)) = (guard.menu, guard.status_item) {
                let _: () = msg_send![item, popUpStatusItemMenu: menu];
            }
        } else {
            let window: *mut AnyObject = msg_send![sender, window];
            let frame: NSRect = msg_send![sender, frame];
            let screen_frame: NSRect = if !window.is_null() {
                msg_send![window, convertRectToScreen: frame]
            } else {
                frame
            };
            let screen: *mut AnyObject = if !window.is_null() {
                msg_send![window, screen]
            } else {
                msg_send![class!(NSScreen), mainScreen]
            };
            let screen_rect: NSRect = if !screen.is_null() {
                msg_send![screen, frame]
            } else {
                NSRect { origin: NSPoint { x: 0.0, y: 0.0 }, size: NSSize { width: 1920.0, height: 1080.0 } }
            };

            let click_x = screen_frame.origin.x + screen_frame.size.width / 2.0;
            let click_y_from_top = (screen_rect.size.height - screen_frame.origin.y).max(24.0);

            if let Ok(exe) = crate::usage::exe_path() {
                let _ = std::process::Command::new(exe)
                    .args([POPUP_FLAG, &click_x.to_string(), &click_y_from_top.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
    }

    unsafe extern "C" fn menu_settings(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
        crate::settings::open_settings();
    }

    unsafe extern "C" fn menu_reload(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
        reload_all();
    }

    unsafe extern "C" fn menu_restart(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
        if let Ok(exe) = crate::usage::exe_path() {
            let _ = std::process::Command::new(exe)
                .arg(TRAY_FLAG)
                .env(RESTART_ENV, "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        std::process::exit(0);
    }

    unsafe extern "C" fn menu_quit(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
        std::process::exit(0);
    }

    unsafe extern "C" fn timer_tick(_this: *mut AnyObject, _cmd: Sel, _timer: *mut AnyObject) {
        let guard = STATE.lock().unwrap();
        if let Some(status_item) = guard.status_item {
            let button: *mut AnyObject = msg_send![status_item, button];
            if !button.is_null() {
                update_button(button);
            }
        }
    }

    unsafe fn update_button(button: *mut AnyObject) {
        let u = load_usage();
        let cfg = read_config();
        let (src, ag) = tray_sources(&cfg, &u, claude_set_up());

        let size = 36u32;
        let pixels = icon_pixels(size, &icon_dials(&u, &src, &ag), false, now());
        let image = create_ns_image(&pixels, size);
        if !image.is_null() {
            let _: () = msg_send![button, setImage: image];
        }
        let tip = tooltip(&u, &src, &ag);
        let _: () = msg_send![button, setToolTip: ns_string(&tip)];
    }

    fn register_handler_class() -> &'static AnyClass {
        extern "C" {
            fn objc_allocateClassPair(superclass: *const AnyClass, name: *const std::ffi::c_char, extra_bytes: usize) -> *mut AnyClass;
            fn class_addMethod(cls: *mut AnyClass, name: Sel, imp: *const std::ffi::c_void, types: *const std::ffi::c_char) -> bool;
            fn objc_registerClassPair(cls: *mut AnyClass);
        }

        static REGISTER: std::sync::Once = std::sync::Once::new();
        const CLASS_NAME: &[u8] = b"CcatStatusItemHandler\0";

        REGISTER.call_once(|| unsafe {
            let superclass = class!(NSObject);
            let cls = objc_allocateClassPair(superclass as *const _, CLASS_NAME.as_ptr() as *const _, 0);
            if !cls.is_null() {
                class_addMethod(cls, sel!(statusItemClicked:), status_item_clicked as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                class_addMethod(cls, sel!(menuSettings:), menu_settings as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                class_addMethod(cls, sel!(menuReload:), menu_reload as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                class_addMethod(cls, sel!(menuRestart:), menu_restart as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                class_addMethod(cls, sel!(menuQuit:), menu_quit as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                class_addMethod(cls, sel!(timerTick:), timer_tick as *const () as *const _, b"v@:@\0".as_ptr() as *const _);
                objc_registerClassPair(cls);
            }
        });

        AnyClass::get("CcatStatusItemHandler").expect("CcatStatusItemHandler registered")
    }

    pub fn run_tray() {
        let restarted = std::env::var_os(RESTART_ENV).is_some();
        let until = Instant::now() + Duration::from_secs(10);
        let _lock = loop {
            if let Some(f) = claim() {
                break f;
            }
            if !restarted || Instant::now() > until {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        };

        crate::gateway::spawn();
        crate::warmup::spawn();
        std::thread::spawn(|| loop {
            refresh(false, false, false, false, false, false);
            std::thread::sleep(Duration::from_secs(15));
        });

        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![app, setActivationPolicy: 1isize];

            let handler_cls = register_handler_class();
            let handler: *mut AnyObject = msg_send![handler_cls, alloc];
            let handler: *mut AnyObject = msg_send![handler, init];

            let status_bar: *mut AnyObject = msg_send![class!(NSStatusBar), systemStatusBar];
            let status_item: *mut AnyObject = msg_send![status_bar, statusItemWithLength: -1.0f64];

            let button: *mut AnyObject = msg_send![status_item, button];
            if !button.is_null() {
                let _: () = msg_send![button, setTarget: handler];
                let _: () = msg_send![button, setAction: sel!(statusItemClicked:)];
                let _: () = msg_send![button, sendActionOn: (1usize << 2) | (1usize << 3)];
                update_button(button);
            }

            let menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
            let menu: *mut AnyObject = msg_send![menu, initWithTitle: ns_string("ccat")];

            let add_item = |title: &str, action: Sel, key: &str| {
                let item: *mut AnyObject = msg_send![
                    menu,
                    addItemWithTitle: ns_string(title),
                    action: action,
                    keyEquivalent: ns_string(key)
                ];
                let _: () = msg_send![item, setTarget: handler];
            };

            add_item("Settings", sel!(menuSettings:), ",");
            add_item("Reload", sel!(menuReload:), "r");
            add_item("Restart", sel!(menuRestart:), "");
            let sep: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
            let _: () = msg_send![menu, addItem: sep];
            add_item("Quit ccat", sel!(menuQuit:), "q");

            {
                let mut guard = STATE.lock().unwrap();
                guard.menu = Some(menu);
                guard.status_item = Some(status_item);
            }

            let _: *mut AnyObject = msg_send![
                class!(NSTimer),
                scheduledTimerWithTimeInterval: 3.0f64,
                target: handler,
                selector: sel!(timerTick:),
                userInfo: std::ptr::null_mut::<AnyObject>(),
                repeats: true
            ];

            let _: () = msg_send![app, run];
        }
    }
}

// ---------------------------------------------------------------- tray process (Windows)

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, RECT},
        System::{
            Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS},
            Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
            Threading::{CreateMutexW, OpenMutexW},
        },
        UI::{
            HiDpi::GetDpiForSystem,
            WindowsAndMessaging::{FindWindowW, GetSystemMetrics, GetWindowThreadProcessId, SystemParametersInfoW, SM_CXSMICON, SPI_GETWORKAREA},
        },
    };

    pub const MUTEX: &str = "Local\\ccat-usage-tray";

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Takes the tray's single-instance mutex; `false` when another tray holds it. The handle lives until exit.
    pub fn claim() -> bool {
        // SAFETY: a named mutex; the handle is kept for the process lifetime when it's ours, closed when it isn't
        // (an open handle would keep the mutex alive after its owner quits).
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, wide(MUTEX).as_ptr());
            if h.is_null() {
                return false;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return false;
            }
            true
        }
    }

    pub fn tray_running() -> bool {
        // SAFETY: opened only to test that it exists, then closed.
        unsafe {
            let h = OpenMutexW(0x0010_0000, 0, wide(MUTEX).as_ptr()); // SYNCHRONIZE
            if h.is_null() {
                return false;
            }
            CloseHandle(h);
            true
        }
    }

    /// Other running processes with this exe's file name, not counting `skip` or the Settings window's.
    pub fn others(skip: &[u32]) -> usize {
        pids(skip).map_or(1, |p| p.len()) // can't tell: assume someone still needs the tray
    }

    /// The Settings process, found by its window (it isn't the tray's child, so the tray can't track its pid like the
    /// popup's): it is a tool window, not a session, so it neither keeps the tray alive nor counts at Quit.
    /// ponytail: a Settings process still starting (no window yet) counts as a session for that moment.
    fn settings_pid() -> Option<u32> {
        // SAFETY: a top-level window found by its title; asking for its owner pid takes one valid out pointer.
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), wide(crate::settings::TITLE).as_ptr());
            let mut pid = 0;
            (!hwnd.is_null() && GetWindowThreadProcessId(hwnd, &mut pid) != 0 && pid != 0).then_some(pid)
        }
    }

    /// Their ids; `None` when the processes can't be listed.
    pub fn pids(skip: &[u32]) -> Option<Vec<u32>> {
        let settings = settings_pid();
        let me = crate::usage::exe_path().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase())).unwrap_or_default();
        let mut n = Vec::new();
        // SAFETY: a process snapshot walked with a correctly sized entry, then closed.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap as isize == -1 {
                return None;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut e) != 0;
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
                if name == me && e.th32ProcessID != std::process::id() && !skip.contains(&e.th32ProcessID) && Some(e.th32ProcessID) != settings {
                    n.push(e.th32ProcessID);
                }
                ok = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        Some(n)
    }

    /// A Yes/No question in a plain Windows dialog, on top.
    pub fn confirm(text: &str) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO};
        // SAFETY: a modal message box with no owner; both strings outlive the call.
        unsafe { MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide("ccat").as_ptr(), MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST) == IDYES }
    }

    /// Per-monitor DPI aware before anything measures the screen: tray clicks, the work area and the DPI then all
    /// come in physical pixels (eframe would set this too, but only once its window exists).
    pub fn dpi_aware() {
        use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        // SAFETY: a process-wide setting, made before any window exists.
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    /// Turns off the window's open/close animation: the popup should just be there.
    pub fn no_transitions(title: &str) {
        use windows_sys::Win32::{Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED}, UI::WindowsAndMessaging::FindWindowW};
        let on: i32 = 1;
        // SAFETY: our own top-level window, found by its title (hidden windows are found too); a BOOL attribute.
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), wide(title).as_ptr());
            if !hwnd.is_null() {
                DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED as u32, &on as *const i32 as *const c_void, 4);
            }
        }
    }

    pub fn light_taskbar() -> bool {
        let mut v: u32 = 0;
        let mut size = 4u32;
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        // SAFETY: a DWORD read into a 4-byte buffer.
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide("SystemUsesLightTheme").as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut v as *mut u32 as *mut c_void, &mut size) };
        r == 0 && v == 1
    }

    pub fn icon_size() -> u32 {
        // SAFETY: no arguments beyond the metric id.
        (unsafe { GetSystemMetrics(SM_CXSMICON) }).clamp(16, 64) as u32
    }

    /// Work area (physical pixels) and the display scale.
    pub fn work_area() -> (RECT, f32) {
        let mut r = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        // SAFETY: SPI_GETWORKAREA writes one RECT.
        unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut c_void, 0);
            (r, GetDpiForSystem() as f32 / 96.0)
        }
    }
}

/// Starts the tray helper unless one is running. Every ccat calls this at start and then now and then, so the tray
/// comes back if the terminal that started it was closed while other sessions go on.
/// Where there is no tray to fetch usage (a headless Linux session, `ccat --web`): fetches what is due every
/// `POLL_SECS`, so a route held at a usage limit is put back when it resets. Sources fetched lately are skipped.
pub fn spawn_refresher() {
    crate::warmup::spawn();
    std::thread::spawn(|| loop {
        refresh(false, false, false, false, false, false);
        std::thread::sleep(std::time::Duration::from_secs(POLL_SECS));
    });
}

/// This program's path as it was when it started. An install over a running exe renames the old copy aside (Windows
/// won't overwrite it), so `current_exe` would then name that copy; helpers started from here must run the new one.
pub(crate) fn exe_path() -> std::io::Result<std::path::PathBuf> {
    static EXE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    EXE.get_or_init(|| std::env::current_exe().ok()).clone().ok_or_else(|| std::io::Error::other("no exe path"))
}

pub fn ensure_tray() {
    #[cfg(windows)]
    if !win::tray_running() {
        use std::os::windows::process::CommandExt;
        if let Ok(exe) = crate::usage::exe_path() {
            // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no console, and not killed with this terminal.
            let _ = std::process::Command::new(exe)
                .arg(TRAY_FLAG)
                .creation_flags(0x0000_0008 | 0x0000_0200)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }
    #[cfg(target_os = "macos")]
    if !macos::tray_running() {
        if let Ok(exe) = crate::usage::exe_path() {
            let _ = std::process::Command::new(exe)
                .arg(TRAY_FLAG)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }
}

#[cfg(target_os = "macos")]
pub fn run_tray() {
    macos::run_tray();
}

/// The tray helper: one per user session (a named mutex), gone a little after the last ccat closes.
#[cfg(windows)]
pub fn run_tray() {
    use std::{
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex as M},
        time::Instant,
    };
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
        Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    };
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{AllowSetForegroundWindow, DispatchMessageW, GetMessageW, PostThreadMessageW, SetTimer, TranslateMessage, MSG, WM_APP, WM_TIMER},
    };

    win::dpi_aware();
    // A tray that restarts itself starts this one and quits: wait for it to let go.
    let restarted = std::env::var_os(RESTART_ENV).is_some();
    let until = Instant::now() + Duration::from_secs(10);
    while !win::claim() {
        if !restarted || Instant::now() > until {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // SAFETY: plain Win32 calls on this thread; it owns the message queue the tray posts to.
    let tid = unsafe { GetCurrentThreadId() };
    // Clicks wake the loop at once (a timer would add up to its period of lag); only a left release counts.
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, position, .. } = e {
            // SAFETY: posting to our own thread's queue.
            unsafe { PostThreadMessageW(tid, WM_APP, position.x.max(0.0) as usize, position.y.max(0.0) as isize) };
        }
    }));

    // The tray is the one ccat that always runs: it serves the gateway and the 5h quota scheduler (when Settings has them on).
    crate::gateway::spawn();
    crate::warmup::spawn();
    // Fetching happens off the message loop, so the tray stays responsive; results arrive through usage.json.
    std::thread::spawn(|| loop {
        refresh(false, false, false, false, false, false);
        std::thread::sleep(Duration::from_secs(15));
    });

    let draw = |u: &Usage| {
        let cfg = read_config();
        let (src, ag) = tray_sources(&cfg, u, claude_set_up());
        let size = win::icon_size();
        let icon = Icon::from_rgba(icon_pixels(size, &icon_dials(u, &src, &ag), win::light_taskbar(), now()), size, size).ok();
        (icon, tooltip(u, &src, &ag))
    };
    let (icon, tip) = draw(&load_usage());
    // Right click: Settings, Reload, Restart, Quit. Picks reach the loop as WM_APP + 1 with 1, 2, 3, 4.
    let (settings, reload, restart, quit) = (MenuItem::new("Settings", true, None), MenuItem::new("Reload", true, None), MenuItem::new("Restart", true, None), MenuItem::new("Quit ccat", true, None));
    let menu = Menu::new();
    let _ = menu.append_items(&[&settings, &reload, &restart, &PredefinedMenuItem::separator(), &quit]);
    let ids = [settings.id().clone(), reload.id().clone(), restart.id().clone(), quit.id().clone()];
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if let Some(i) = ids.iter().position(|id| *id == e.id) {
            // SAFETY: posting to our own thread's queue.
            unsafe { PostThreadMessageW(tid, WM_APP + 1, i + 1, 0) };
        }
    }));
    let builder = TrayIconBuilder::new().with_icon(icon.unwrap_or_else(|| Icon::from_rgba(vec![0; 16 * 16 * 4], 16, 16).unwrap())).with_tooltip(tip);
    let Ok(tray) = builder.with_menu(Box::new(menu)).with_menu_on_left_click(false).build() else { return };

    // SAFETY: a thread timer (no window): WM_TIMER lands in this thread's queue every 2 s.
    unsafe { SetTimer(std::ptr::null_mut(), 0, 2000, None) };
    let mut stamp = (usage_stamp(), config_stamp());
    let mut lonely_since: Option<Instant> = None;
    let mut last_draw = Instant::now();
    let popup: Arc<M<Option<Child>>> = Arc::new(M::new(None));
    let closed_at: Arc<M<Option<Instant>>> = Arc::new(M::new(None));
    // SAFETY: the standard message loop; MSG is plain data.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.hwnd.is_null() && msg.message == WM_APP {
            let mut p = popup.lock().unwrap();
            let open = p.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none());
            // The press that reached the tray already took focus from an open popup, which closes itself on that:
            // this release must not open it again.
            let just_closed = closed_at.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(500));
            if open {
                if let Some(c) = p.as_mut() {
                    let _ = c.kill();
                }
                *p = None;
            } else if !just_closed {
                use std::os::windows::process::CommandExt;
                // SAFETY: the tray just got the click, so it may hand the foreground on.
                unsafe { AllowSetForegroundWindow(u32::MAX) };
                let child = crate::usage::exe_path().and_then(|exe| {
                    Command::new(exe).args([POPUP_FLAG, &msg.wParam.to_string(), &msg.lParam.to_string()]).creation_flags(0x0000_0008 | 0x0000_0200).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
                });
                if let Ok(c) = child {
                    let (watch, at) = (popup.clone(), closed_at.clone());
                    *p = Some(c);
                    std::thread::spawn(move || loop {
                        std::thread::sleep(Duration::from_millis(50));
                        let mut g = watch.lock().unwrap();
                        match g.as_mut().map(|c| c.try_wait()) {
                            Some(Ok(None)) => continue,
                            Some(Ok(Some(_))) => {
                                *g = None;
                                *at.lock().unwrap() = Some(Instant::now());
                            }
                            _ => {}
                        }
                        break;
                    });
                }
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_APP + 1 {
            use std::os::windows::process::CommandExt;
            let kill_popup = || {
                if let Some(c) = popup.lock().unwrap().as_mut() {
                    let _ = c.kill();
                }
            };
            match msg.wParam {
                1 => crate::settings::open_settings(),
                // Reload: every account's plan asked again, the ChatGPT login re-read, every source fetched now.
                2 => {
                    std::thread::spawn(reload_all);
                }
                // Restart: a fresh tray (the installed exe, as it is now), sessions untouched.
                3 => {
                    kill_popup();
                    let fresh = crate::usage::exe_path().and_then(|exe| Command::new(exe).arg(TRAY_FLAG).env(RESTART_ENV, "1").creation_flags(0x0800_0000).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn());
                    if fresh.is_ok() {
                        break;
                    }
                }
                // Quit: every ccat with what it runs (Claude Code), so each terminal is back at its shell; then the tray.
                _ => {
                    let popup_pid: Vec<u32> = popup.lock().unwrap().as_ref().map(|c| c.id()).into_iter().collect();
                    let sessions = win::pids(&popup_pid).unwrap_or_default();
                    let ask = format!("Quit ccat?\n\nThis ends {} running ccat session(s) and the Claude Code in each.", sessions.len());
                    if sessions.is_empty() || win::confirm(&ask) {
                        for pid in sessions {
                            let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(0x0800_0000).stdout(Stdio::null()).stderr(Stdio::null()).status();
                        }
                        kill_popup();
                        break;
                    }
                }
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_TIMER {
            let popup_pid: Vec<u32> = popup.lock().unwrap().as_ref().map(|c| c.id()).into_iter().collect();
            let stay_resident = {
                let c = read_config();
                c.warmup.enabled || c.gateway.on
            };
            if !stay_resident && win::others(&popup_pid) == 0 {
                // Grace for a restart: a new ccat started within the window keeps the tray.
                if lonely_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(10) {
                    if let Some(c) = popup.lock().unwrap().as_mut() {
                        let _ = c.kill();
                    }
                    break;
                }
            } else {
                lonely_since = None;
            }
            // Redraw on new data or a changed config (Antigravity view, tray mode, order), and every minute anyway: the time markers move.
            let now_stamp = (usage_stamp(), config_stamp());
            if now_stamp != stamp || last_draw.elapsed() > Duration::from_secs(60) {
                stamp = now_stamp;
                last_draw = Instant::now();
                let (icon, tip) = draw(&load_usage());
                let _ = tray.set_icon(icon);
                let _ = tray.set_tooltip(Some(tip));
            }
            continue;
        }
        // SAFETY: standard dispatch for the tray's hidden window.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ---------------------------------------------------------------- popup

const POPUP_W: f32 = 340.0;
const BLUE: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x78, 0xd6);
const GREEN: egui::Color32 = egui::Color32::from_rgb(0x3f, 0xa8, 0x5f);
const GREEN_TRACK: egui::Color32 = egui::Color32::from_rgb(0x0d, 0x2e, 0x18);
const PURPLE: egui::Color32 = egui::Color32::from_rgb(0x9a, 0x6c, 0xe0);
const PURPLE_TRACK: egui::Color32 = egui::Color32::from_rgb(0x28, 0x1a, 0x42);
pub(crate) const ORANGE: egui::Color32 = egui::Color32::from_rgb(0xe0, 0x8a, 0x2e);
const ORANGE_TRACK: egui::Color32 = egui::Color32::from_rgb(0x3d, 0x26, 0x0c);
const RED: egui::Color32 = egui::Color32::from_rgb(0xcf, 0x3b, 0x3b);
const RED_TRACK: egui::Color32 = egui::Color32::from_rgb(0x42, 0x10, 0x10);

// Every row has a fixed height, so the window knows its size before it opens (no growing into place).
const PAD: f32 = 14.0;
const HEADER_H: f32 = 30.0;
/// The header icon's height in points; its texture is 96px, so it stays sharp on a hi-dpi screen.
const ICON_H: f32 = 22.0;

/// `rgba` (w x h, straight alpha) averaged down to `to` x `to`: a plain GPU minify of the 1254px logo aliases.
pub(crate) fn shrink(rgba: &[u8], w: usize, h: usize, to: usize) -> egui::ColorImage {
    let mut pixels = Vec::with_capacity(to * to);
    for ty in 0..to {
        let (y0, y1) = (ty * h / to, ((ty + 1) * h / to).max(ty * h / to + 1));
        for tx in 0..to {
            let (x0, x1) = (tx * w / to, ((tx + 1) * w / to).max(tx * w / to + 1));
            let mut sum = [0.0f32; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let px = &rgba[(y * w + x) * 4..][..4];
                    let a = px[3] as f32 / 255.0;
                    // Premultiplied, so a transparent pixel's colour doesn't bleed into the edge.
                    sum[..3].iter_mut().zip(px).for_each(|(s, c)| *s += *c as f32 * a);
                    sum[3] += px[3] as f32;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as f32;
            let c = |i: usize| (sum[i] / n).round().clamp(0.0, 255.0) as u8;
            pixels.push(egui::Color32::from_rgba_premultiplied(c(0), c(1), c(2), c(3)));
        }
    }
    egui::ColorImage::new([to, to], pixels)
}

pub(crate) fn icon_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let src = crate::app_icon();
    ctx.load_texture("ccat-icon", shrink(&src.rgba, src.width as usize, src.height as usize, 96), egui::TextureOptions::LINEAR)
}
const SECTION_H: f32 = 30.0;
const LABEL_H: f32 = 20.0;
const BAR_H: f32 = 7.0;
const RESET_H: f32 = 18.0;
const BAR_GAP: f32 = 4.0;
const BAR_BLOCK: f32 = 6.0 + LABEL_H + BAR_GAP + BAR_H + BAR_GAP + RESET_H;
const ERROR_H: f32 = 17.0;
/// A split row's plan line, between its bars and their resets.
const PART_H: f32 = 18.0;
/// Between sections, with a 1px rule across its middle; the footer has one above it too.
const SECTION_GAP: f32 = 21.0;

use eframe::egui;

/// Where the popup sits, in points: its left edge, the lowest its bottom may go, and the highest its top may go.
/// It opens next to the tray click (pixels) and stays inside the work area, so a taskbar on any side works.
fn anchor(click: (f64, f64)) -> (f32, f32, f32) {
    #[cfg(windows)]
    {
        win::dpi_aware();
        let (wa, scale) = win::work_area();
        let w = POPUP_W * scale;
        let x = (click.0 as f32 - w / 2.0).clamp(wa.left as f32 + 8.0, (wa.right as f32 - w - 8.0).max(wa.left as f32));
        let bottom = (click.1 as f32).min(wa.bottom as f32 - 8.0);
        (x / scale, bottom / scale, (wa.top as f32 + 8.0) / scale)
    }
    #[cfg(target_os = "macos")]
    {
        let x = (click.0 as f32 - POPUP_W / 2.0).max(10.0);
        let top = (click.1 as f32).max(24.0) + 4.0;
        let bottom = top + 800.0;
        (x, bottom, top)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = click;
        (100.0, 700.0, 0.0)
    }
}

/// One block of the popup: Claude, ChatGPT, or Antigravity in the chosen view.
struct Section {
    src: Src,
    title: &'static str,
    /// 0 = Claude, 1 = Antigravity, 2 = ChatGPT: which reload it triggers.
    which: usize,
    bars: Vec<Bar>,
    errors: Vec<String>,
    /// The last fetch failed: the bars are the last answers, drawn greyed out.
    stale: bool,
}

/// The Usage tab's blocks: the shown sources, in the saved order.
fn sections(cfg: &crate::Config, u: &Usage, claude: bool) -> Vec<Section> {
    let accounts = ag_accounts(cfg);
    let alias = |e: &str| e.split('@').next().unwrap_or(e).to_string();
    let mut out = Vec::new();
    if claude && !cfg.claude_off {
        out.push(Section { src: Src::Claude, title: "Claude", which: 0, bars: tidy(&u.claude.bars, cfg.show_fable), errors: [u.claude.error.clone()].into_iter().filter(|e| !e.is_empty()).collect(), stale: !u.claude.error.is_empty() });
    }
    if gpt_has_login(cfg) {
        let errors = account_errors(
            cfg.providers.iter().filter(|p| p.chatgpt && !p.disabled)
                .flat_map(|p| &p.chatgpt_accounts)
                .filter(|a| !a.disabled && a.has_codex())
                .filter_map(|a| u.chatgpt_accounts.get(&a.key).map(|e| (a.email.as_str(), e.source.error.as_str()))),
            &u.chatgpt.error,
        );
        if !u.chatgpt.bars.is_empty() || !errors.is_empty() {
            out.push(Section { src: Src::ChatGpt, title: "Codex", which: 2, bars: tidy(&u.chatgpt.bars, false), errors, stale: !u.chatgpt.error.is_empty() });
        }
    }
    if ollama_active(cfg) && (!u.ollama.bars.is_empty() || !u.ollama.error.is_empty()) {
        out.push(Section { src: Src::Ollama, title: "Ollama", which: 3, bars: u.ollama.bars.clone(), errors: [u.ollama.error.clone()].into_iter().filter(|e| !e.is_empty()).collect(), stale: !u.ollama.error.is_empty() });
    }
    if kiro_active(cfg) {
        let errors = account_errors(
            cfg.providers.iter().filter(|p| p.kiro && !p.disabled)
                .flat_map(|p| &p.kiro_accounts)
                .filter(|a| !a.disabled && !a.is_api_key())
                .filter_map(|a| u.kiro_accounts.get(&a.stable_id()).map(|e| (a.display_name(), e.error.as_str()))),
            &u.kiro.error,
        );
        if !u.kiro.bars.is_empty() || !errors.is_empty() {
            out.push(Section { src: Src::Kiro, title: "Kiro", which: 5, bars: u.kiro.bars.clone(), errors, stale: !u.kiro.error.is_empty() });
        }
    }
    if gemini_web_active(cfg) && (!u.gemini_web.bars.is_empty() || !u.gemini_web.error.is_empty()) {
        out.push(Section { src: Src::GeminiWeb, title: "Gemini Web", which: 4, bars: u.gemini_web.bars.clone(), errors: [u.gemini_web.error.clone()].into_iter().filter(|e| !e.is_empty()).collect(), stale: !u.gemini_web.error.is_empty() });
    }
    if !accounts.is_empty() {
        let view = ag_selected_view(cfg, &accounts);
        let mine = accounts.iter().filter(|a| if view.is_empty() { !a.disabled } else { a.email == view });
        let errors = mine.clone().filter_map(|a| u.antigravity.get(&a.email).filter(|s| !s.error.is_empty()).map(|s| format!("{}: {}", alias(&a.email), s.error))).collect();
        let sources: Vec<&Source> = mine.filter_map(|a| u.antigravity.get(&a.email)).collect();
        // Every account failed: show what they last said, greyed out, rather than nothing.
        let stale = !sources.is_empty() && sources.iter().all(|s| !s.error.is_empty());
        let bars = ag_bars(&ag_sources(u, &accounts, view, stale), &cfg.ag_group);
        out.push(Section { src: Src::Antigravity, title: "Antigravity", which: 1, bars, errors, stale });
    }
    let keep = shown(cfg, cfg.usage_view_mode, Src::ALL.map(|s| out.iter().any(|x| x.src == s)));
    keep.iter().filter_map(|s| out.iter().position(|x| x.src == *s).map(|i| out.swap_remove(i))).collect()
}

fn account_errors<'a>(accounts: impl Iterator<Item = (impl AsRef<str>, &'a str)>, summary: &str) -> Vec<String> {
    let mut errors: Vec<_> = accounts.filter(|(_, error)| !error.is_empty()).map(|(name, error)| {
        let name = name.as_ref();
        if name.is_empty() { error.to_owned() } else { format!("{name}: {error}") }
    }).collect();
    if errors.is_empty() && !summary.is_empty() {
        errors.push(summary.to_owned());
    }
    errors
}

/// Whether a row of bars is split into multiple columns or is a balance row.
fn is_split(bars: &[Bar]) -> bool {
    bars.len() > 1 || (!bars.is_empty() && bars[0].window == 0 && !bars[0].part.is_empty())
}

/// The window height the sections need, in points: the same sums the layout below adds up.
fn height(sections: &[Section]) -> f32 {
    let body: f32 = sections.iter().map(|s| SECTION_H + rows(&s.bars).iter().map(|r| if is_split(r) { BAR_BLOCK + PART_H } else { BAR_BLOCK }).sum::<f32>()).sum();
    let gaps = sections.len().saturating_sub(1) as f32 * SECTION_GAP;
    let empty = if sections.is_empty() { ERROR_H * 2.0 } else { 0.0 };
    (PAD + HEADER_H + body + gaps + empty + PAD).ceil()
}

fn ag_accounts(cfg: &crate::Config) -> Vec<antigravity::Account> {
    cfg.providers.iter().filter(|p| p.antigravity && !p.disabled).flat_map(|p| p.accounts.clone()).collect()
}

fn ag_selected_view<'a>(cfg: &'a crate::Config, accounts: &[antigravity::Account]) -> &'a str {
    if accounts.iter().any(|a| a.email == cfg.usage_view) { &cfg.usage_view } else { "" }
}

/// `h` points of space with a 1px rule across the middle.
fn rule(ui: &mut egui::Ui, h: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::hover());
    let y = rect.center().y.round() + 0.5;
    ui.painter().line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], egui::Stroke::new(1.0, crate::pal(ui).border));
}

/// "just now", "45s ago", "3m ago", "2h ago"; "never" before the first answer.
pub(crate) fn ago(t: u64, now: u64) -> String {
    match now.saturating_sub(t) {
        _ if t == 0 => "never".into(),
        0..10 => "just now".into(),
        d @ 10..60 => format!("{d}s ago"),
        d @ 60..3600 => format!("{}m ago", d / 60),
        d => format!("{}h ago", d / 3600),
    }
}

/// A full-width row of exactly `h` points.
fn row<R>(ui: &mut egui::Ui, h: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_size(egui::vec2(ui.available_width(), h));
        add(ui)
    })
    .inner
}

/// Consecutive bars with the same label and a plan part share a row; any other bar is a row of its own.
fn rows(bars: &[Bar]) -> Vec<&[Bar]> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bars.len() {
        let mut j = i + 1;
        while j < bars.len() && !bars[i].part.is_empty() && bars[j].label == bars[i].label && !bars[j].part.is_empty() {
            j += 1;
        }
        out.push(&bars[i..j]);
        i = j;
    }
    out
}

/// (fill, track) of a bar: each fill sits on a dark track of its own hue; greyed out when `stale`.
fn tone(b: &Bar, now: u64, stale: bool, p: &crate::Pal) -> (egui::Color32, egui::Color32) {
    match b.level(now) {
        _ if stale => (p.border_strong, p.sunken),
        Level::Full => (RED, RED_TRACK),
        Level::Warn => (ORANGE, ORANGE_TRACK),
        Level::Low => (PURPLE, PURPLE_TRACK),
        Level::Ok => (GREEN, GREEN_TRACK),
    }
}

/// Whether this bar represents a bonus/trial quota that expires rather than resets.
pub fn is_bonus_bar(b: &Bar) -> bool {
    b.expires
        || b.label.starts_with("Bonus")
        || b.label.to_lowercase().contains("kiroween")
        || (!b.label.starts_with("Monthly") && !b.label.contains("5hr") && !b.label.contains("Session") && !b.label.contains("Weekly") && !b.label.is_empty())
}

/// Changes "Reset in ..." / "Resets in ..." / "Resets on ..." to "Expired in ...".
pub fn format_expired(text: &str) -> String {
    if let Some(rest) = text.strip_prefix("Resets in ") {
        format!("Expired in {rest}")
    } else if let Some(rest) = text.strip_prefix("Resets on ") {
        format!("Expired in {rest}")
    } else if let Some(rest) = text.strip_prefix("Resets ") {
        format!("Expired in {rest}")
    } else if let Some(rest) = text.strip_prefix("Reset in ") {
        format!("Expired in {rest}")
    } else {
        format!("Expired in {text}")
    }
}

/// Derives the effective plan name for Kiro (e.g. "Pro Max*" from a 4000-credit bonus).
pub fn kiro_effective_plan<'a>(plan: &'a str, bars: &[Bar]) -> std::borrow::Cow<'a, str> {
    let bonus_credits: f64 = bars.iter().filter(|b| is_bonus_bar(b)).filter_map(|b| {
        b.part.split('/').nth(1).and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse::<f64>().ok())
    }).sum();
    if bonus_credits > 0.0 {
        std::borrow::Cow::Borrowed(crate::providers::kiro::bonus_plan(bonus_credits))
    } else if plan.is_empty() {
        std::borrow::Cow::Borrowed("Kiro Free")
    } else {
        std::borrow::Cow::Borrowed(plan)
    }
}

/// One row: its label, then its bars side by side (one bar: the whole width, its use beside the label; several: a
/// line under each with its plan and use), each with its reset below.
fn bar_row(ui: &mut egui::Ui, bars: &[Bar], now: u64, stale: bool, credits_amount: bool) {
    let p = crate::pal(ui);
    let ink = if stale { p.muted } else { p.fg };
    let split = is_split(bars);
    ui.add_space(6.0);
    row(ui, LABEL_H, |ui| {
        let label = if is_bonus_bar(&bars[0]) {
            crate::providers::kiro::enhance_bonus_name(&bars[0].label)
        } else {
            bars[0].label.clone()
        };
        ui.label(egui::RichText::new(label).size(13.0).color(ink));
        if !split {
            let right = if credits_amount && !bars[0].part.is_empty() {
                bars[0].part.clone()
            } else {
                format!("{:.0}%", bars[0].used)
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(egui::RichText::new(right).size(13.0).color(ink)));
        }
    });
    ui.add_space(BAR_GAP);
    let gap = 10.0;
    let width = ui.available_width();
    let col = (width - gap * (bars.len() - 1) as f32) / bars.len() as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, BAR_H), egui::Sense::hover());
    let pt = ui.painter();
    let cols: Vec<egui::Rect> = (0..bars.len()).map(|i| egui::Rect::from_min_size(rect.min + egui::vec2(i as f32 * (col + gap), 0.0), egui::vec2(col, BAR_H))).collect();
    for (b, r) in bars.iter().zip(&cols) {
        let (fill_color, track) = tone(b, now, stale, p);
        pt.rect_filled(*r, 2.0, track);
        let fill = r.width() * (b.used.clamp(0.0, 100.0) / 100.0) as f32;
        if fill > 0.0 {
            pt.rect_filled(egui::Rect::from_min_size(r.min, egui::vec2(fill, r.height())), 2.0, fill_color);
        }
        // A week reads in days: a notch between each.
        if b.window == WEEK {
            for d in 1..7 {
                let x = r.left() + r.width() * d as f32 / 7.0;
                pt.line_segment([egui::pos2(x, r.top() + 2.0), egui::pos2(x, r.bottom() - 2.0)], egui::Stroke::new(1.0, p.bg));
            }
        }
    }
    ui.add_space(BAR_GAP);
    // The text under each column, cut to its width.
    let line = |ui: &mut egui::Ui, h: f32, text: &dyn Fn(&Bar) -> (String, String), size: f32, color: egui::Color32| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::hover());
        for (b, c) in bars.iter().zip(&cols) {
            let (left, right) = text(b);
            let cell = egui::Rect::from_x_y_ranges(c.x_range(), r.y_range());
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(cell).layout(egui::Layout::left_to_right(egui::Align::Center)));
            if !right.is_empty() {
                child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(right).size(size).color(ink));
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| ui.add(egui::Label::new(egui::RichText::new(&left).size(size).color(color)).truncate()));
                });
            } else {
                child.add(egui::Label::new(egui::RichText::new(&left).size(size).color(color)).truncate()).on_hover_text(&left);
            }
        }
    };
    if split {
        line(ui, PART_H, &|b: &Bar| (b.part.clone(), format!("{:.0}%", b.used)), 12.0, ink);
    }
    // Narrow columns drop the "Resets" and the clock time: "on Wed, 00:09", "in 3h 0m".
    let reset = |b: &Bar| {
        if !b.reset_label.is_empty() {
            b.reset_label.clone()
        } else if is_bonus_bar(b) {
            if b.resets == 0 {
                "No expiry".to_string()
            } else if b.resets <= now {
                "Expired".to_string()
            } else {
                format_expired(&reset_text(b.resets, now, b.reset_pct))
            }
        } else {
            let text = reset_text(b.resets, now, b.reset_pct);
            if split {
                text.replacen("Resets ", "", 1).split(" (").next().unwrap_or("").to_string()
            } else {
                text
            }
        }
    };
    line(ui, RESET_H, &|b: &Bar| (reset(b), String::new()), 11.5, p.subtle);
}

// ---------------------------------------------------------------- Settings: limits blocks

/// What the provider pages draw their limits from: the `usage.json` Settings last read (the tray and popup write it)
/// and which reloads are running.
pub(crate) struct Feed {
    pub usage: Usage,
    stamp: Option<std::time::SystemTime>,
    polled: std::time::Instant,
    busy: [std::sync::Arc<std::sync::atomic::AtomicBool>; Src::ALL.len()],
    /// Per provider: its token stats, the `tokens.jsonl` stamp and day they were read at, and when that was last looked at.
    stats: std::cell::RefCell<HashMap<String, (Stats, Option<std::time::SystemTime>, i64, std::time::Instant)>>,
}

impl Feed {
    pub(crate) fn new() -> Self {
        Self { stamp: usage_stamp(), usage: load_usage(), polled: std::time::Instant::now(), busy: Default::default(), stats: Default::default() }
    }

    /// A provider page's tokens card (an item of `g`): its tokens per day by model over the last `DAYS`, counted from `tokens.jsonl`
    /// records whose provider is `provider`. The file is looked at every 3 seconds and read again only when it changed.
    pub(crate) fn analytics(&self, ui: &mut egui::Ui, g: &mut crate::settings::Cards, provider: &str) {
        let (p, today) = (crate::pal(ui), local_day(now()));
        // The range is shared by the provider pages and lasts as long as this window.
        let range_id = egui::Id::new("tokens-range-days");
        let mut days = ui.data(|d| d.get_temp::<i64>(range_id)).unwrap_or(DAYS);
        let key = format!("{provider}|{days}");
        let mut cache = self.stats.borrow_mut();
        if cache.get(&key).is_none_or(|e| e.3.elapsed() > Duration::from_secs(3)) {
            let stamp = fs::metadata(tokens_path()).and_then(|m| m.modified()).ok();
            if cache.get(&key).is_none_or(|e| e.1 != stamp || e.2 != today) {
                let text = fs::read_to_string(tokens_path()).unwrap_or_default();
                cache.insert(key.clone(), (load_stats(&text, true, today, days, Some(provider)), stamp, today, std::time::Instant::now()));
            } else if let Some(e) = cache.get_mut(&key) {
                e.3 = std::time::Instant::now();
            }
        }
        let st = &cache[&key].0;
        g.item(ui, |ui| {
            row(ui, SECTION_H.max(34.0), |ui| {
                ui.label(egui::RichText::new("Tokens by model").family(crate::anthropic()).size(16.0).color(p.fg));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if segmented_lg(ui, &mut days, &[(7, "7d"), (30, "30d"), (90, "90d")]) {
                        ui.data_mut(|d| d.insert_temp(range_id, days));
                    }
                });
            });
            if st.keys.is_empty() {
                ui.label(egui::RichText::new("No usage through ccat yet").size(11.5).color(p.subtle));
                return;
            }
            chart(ui, st, 120.0);
            ui.add_space(8.0);
            let id = ui.id().with(("more-models", provider));
            let mut more = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
            legend(ui, st, &mut more);
            ui.data_mut(|d| d.insert_temp(id, more));
        });
    }

    /// Re-reads `usage.json` when someone wrote it (the other process, or a reload here); looked at once a second.
    pub(crate) fn poll(&mut self) {
        if self.polled.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.polled = std::time::Instant::now();
        let stamp = usage_stamp();
        if stamp != self.stamp {
            (self.stamp, self.usage) = (stamp, load_usage());
        }
    }

    /// A provider's block, headed "Your usage limits" with its plan, when it was updated and a reload (`which` as in
    /// `spawn_refresh`); a failed fetch shows its error over the last bars, greyed out.
    pub(crate) fn limits(&self, ui: &mut egui::Ui, which: usize, plan: &str, bars: &[Bar], fetched: u64, error: &str, credits_amount: bool) {
        let (p, now) = (crate::pal(ui), now());
        row(ui, SECTION_H, |ui| {
            ui.label(egui::RichText::new("Your usage limits").family(crate::anthropic()).size(16.0).color(p.fg));
            if !plan.is_empty() {
                ui.label(egui::RichText::new(plan).size(13.0).color(p.muted));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.busy[which].load(std::sync::atomic::Ordering::SeqCst) {
                    ui.add_sized([28.0, 28.0], egui::Spinner::new().size(14.0));
                } else if crate::icon_btn(ui, crate::Icon::Reload).on_hover_text("Reload now").clicked() {
                    spawn_refresh(which, Some(self.busy[which].clone()), ui.ctx());
                }
                ui.label(egui::RichText::new(updated(fetched, now)).size(11.5).color(p.subtle));
            });
        });
        if !error.is_empty() {
            row(ui, ERROR_H, |ui| ui.add(egui::Label::new(egui::RichText::new(error.replace(['\n', '\r'], " ")).size(12.0).color(p.danger)).truncate()).on_hover_text(error));
        }
        limit_rows(ui, bars, now, !error.is_empty(), false, credits_amount);
    }
}

/// A small block under an account row, in the account's card: no header, `off` (a disabled account) and failed fetches greyed out.
pub(crate) fn account_limits(ui: &mut egui::Ui, bars: &[Bar], error: &str, off: bool) {
    let (p, now) = (crate::pal(ui), now());
    if !error.is_empty() {
        ui.add(egui::Label::new(egui::RichText::new(error.replace(['\n', '\r'], " ")).size(crate::settings::type_scale::CAPTION).color(p.danger)).truncate()).on_hover_text(error);
    }
    limit_rows(ui, bars, now, off || !error.is_empty(), true, false);
}

/// "Updated 3m ago".
fn updated(t: u64, now: u64) -> String {
    if t == 0 { "Not updated yet".into() } else { format!("Updated {}", ago(t, now)) }
}

/// A block's bars in reading order: the 5-hour ones, the weekly ones (under a "Weekly limits" caption), then the rest
/// (a month, a balance) as plain rows.
fn limit_groups(bars: &[Bar]) -> [Vec<&Bar>; 3] {
    let pick = |f: &dyn Fn(&Bar) -> bool| bars.iter().filter(|b| f(b)).collect();
    [pick(&|b| b.window == FIVE_HOURS), pick(&|b| b.window == WEEK), pick(&|b| b.window != FIVE_HOURS && b.window != WEEK)]
}

/// A row's name as Claude's own page words it: "Session (5hr)" → "Current session", "Weekly (7 day)" → "All models",
/// "Weekly Fable" → "Fable"; Antigravity's "Gemini · Weekly (7 day)" → "Gemini" (its weekly rows sit under the caption).
fn limit_name(label: &str) -> String {
    if label.starts_with("Bonus") || label.to_lowercase().contains("kiroween") {
        return crate::providers::kiro::enhance_bonus_name(label);
    }
    if let Some((group, what)) = label.split_once(" · ") {
        return if what.starts_with("Weekly") { group.into() } else { format!("{group} · {}", limit_name(what).to_lowercase()) };
    }
    match label {
        "Session (5hr)" | "Session" => "Current session".into(),
        "Weekly (7 day)" => "All models".into(),
        l => l.strip_prefix("Weekly ").unwrap_or(l).into(),
    }
}

/// "15% used"; a balance row (no window, a `part` such as "$12.40") says its part instead.
fn used_text(b: &Bar, credits_amount: bool) -> String {
    if credits_amount && !b.part.is_empty() {
        b.part.clone()
    } else if b.window == 0 && !b.part.is_empty() {
        b.part.clone()
    } else {
        format!("{:.0}% used", b.used)
    }
}

/// The grey line under a row's name: the provider's own words, else when the window resets; nothing for a row with
/// no window at all (a balance).
fn reset_line(b: &Bar, now: u64) -> String {
    if !b.reset_label.is_empty() {
        b.reset_label.clone()
    } else if b.window == 0 {
        String::new()
    } else if is_bonus_bar(b) {
        if b.resets == 0 {
            "No expiry".to_string()
        } else if b.resets <= now {
            "Expired".to_string()
        } else {
            format_expired(&reset_text(b.resets, now, b.reset_pct))
        }
    } else {
        reset_text(b.resets, now, b.reset_pct)
    }
}

fn limit_rows(ui: &mut egui::Ui, bars: &[Bar], now: u64, stale: bool, compact: bool, credits_amount: bool) {
    let p = crate::pal(ui);
    if bars.is_empty() {
        ui.add_space(4.0);
        ui.label(egui::RichText::new("No usage yet").size(11.5).color(p.subtle));
        return;
    }
    let groups = limit_groups(bars);
    for (n, (caption, group)) in [("", &groups[0]), ("Weekly limits", &groups[1]), ("", &groups[2])].into_iter().filter(|(_, g)| !g.is_empty()).enumerate() {
        ui.add_space(if compact { 6.0 } else { 10.0 });
        if !caption.is_empty() {
            let (size, color) = if compact { (crate::settings::type_scale::CAPTION, p.muted) } else { (15.0, p.fg) };
            ui.label(egui::RichText::new(caption).family(crate::anthropic()).size(size).color(color));
        } else if n > 0 {
            ui.add_space(4.0);
        }
        for b in group {
            limit_row(ui, b, now, stale, compact, credits_amount);
        }
    }
}

/// One limit: its name with the reset under it, a wide rounded bar, "15% used".
fn limit_row(ui: &mut egui::Ui, b: &Bar, now: u64, stale: bool, compact: bool, credits_amount: bool) {
    let p = crate::pal(ui);
    let (h, name_w, pct_w, bar_h, (big, small)): (f32, f32, f32, f32, (f32, f32)) = if compact { (36.0, 170.0, 78.0, 8.0, (crate::settings::type_scale::DETAIL, crate::settings::type_scale::CAPTION)) } else { (52.0, 210.0, 92.0, 10.0, (14.0, 12.0)) };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::hover());
    let name_w = name_w.min(rect.width() * 0.38);
    let ink = if stale { p.muted } else { p.fg };
    let (reset, mid) = (reset_line(b, now), rect.center().y);
    // ponytail: a name or reset too long for its column is clipped, not ellipsised
    let left = ui.painter().with_clip_rect(rect.with_max_x(rect.left() + name_w));
    let at = |y: f32| egui::pos2(rect.left(), y);
    if reset.is_empty() {
        left.text(at(mid), egui::Align2::LEFT_CENTER, limit_name(&b.label), egui::FontId::proportional(big), ink);
    } else {
        left.text(at(mid - big * 0.6), egui::Align2::LEFT_CENTER, limit_name(&b.label), egui::FontId::proportional(big), ink);
        left.text(at(mid + small * 0.9), egui::Align2::LEFT_CENTER, reset, egui::FontId::proportional(small), p.subtle);
    }
    ui.painter().text(egui::pos2(rect.right(), mid), egui::Align2::RIGHT_CENTER, used_text(b, credits_amount), egui::FontId::proportional(big), ink);
    let track = egui::Rect::from_x_y_ranges((rect.left() + name_w + 12.0)..=(rect.right() - pct_w - 12.0), (mid - bar_h / 2.0)..=(mid + bar_h / 2.0));
    let (fill_color, track_color) = tone(b, now, stale, p);
    ui.painter().rect_filled(track, bar_h / 2.0, track_color);
    // A sliver of use still shows as a pill, not a hairline.
    let fill = if b.used > 0.0 { (track.width() * (b.used.clamp(0.0, 100.0) / 100.0) as f32).max(bar_h).min(track.width()) } else { 0.0 };
    if fill > 0.0 {
        ui.painter().rect_filled(egui::Rect::from_min_size(track.min, egui::vec2(fill, bar_h)), bar_h / 2.0, fill_color);
    }
}

// ---------------------------------------------------------------- analytics

/// Tokens per local day over the last `DAYS`, by model or by provider, from the proxy's `tokens.jsonl`.
const DAYS: i64 = 30;

#[derive(Default)]
struct Stats {
    /// (name, tokens in, tokens out), most tokens first.
    keys: Vec<(String, u64, u64)>,
    /// The first day shown (a day number; see `civil_days`).
    first: i64,
    /// How many days from `first` (the range picked).
    days: i64,
    /// (day - first, key index) → tokens.
    cells: HashMap<(i64, usize), u64>,
}

pub(crate) fn tokens_path() -> PathBuf {
    crate::config_path().with_file_name("tokens.jsonl")
}

fn is_variant_tag(w: &str) -> bool {
    matches!(w.to_ascii_lowercase().as_str(), "tiered" | "thinking" | "high" | "medium" | "low" | "free")
}

fn clean_model_name(mut m: &str) -> &str {
    let m_trim = m.trim().strip_prefix("anthropic/").unwrap_or(m.trim());
    m = m_trim;
    loop {
        let prev = m;
        for s in [":free", "-free", "-tiered", "-thinking", "-high", "-medium", "-low"] {
            if let Some(rest) = m.strip_suffix(s) {
                m = rest;
            }
        }
        if m == prev {
            break;
        }
    }
    m
}

/// "claude-opus-5-5" → "Claude Opus 5.5", "gpt-6-astra" → "GPT 6 Astra", "gemini-3.8-flash-tiered" → "Gemini 3.8 Flash".
pub fn pretty_model(m: &str) -> String {
    let m = clean_model_name(m);
    if let Some(rest) = m.strip_prefix("claude-") {
        let parts: Vec<&str> = rest.split('-').filter(|p| !is_variant_tag(p)).collect();
        let mut res = vec!["Claude".to_string()];
        if parts.first().is_some_and(|p| p.chars().all(|c| c.is_ascii_digit())) {
            let mut ver = Vec::new();
            let mut rest_parts = &parts[..];
            for (i, p) in parts.iter().enumerate() {
                if p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit()) {
                    ver.push(*p);
                } else {
                    rest_parts = &parts[i..];
                    break;
                }
            }
            if !ver.is_empty() {
                res.push(ver.join("."));
            }
            for p in rest_parts {
                if p.len() == 8 && p.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                res.push(capitalize_word(p));
            }
        } else if let Some((fam, tails)) = parts.split_first() {
            res.push(capitalize_word(fam));
            let mut ver = Vec::new();
            let mut extra = Vec::new();
            for p in tails {
                if p.chars().all(|c| c.is_ascii_digit()) {
                    if p.len() == 8 {
                        continue; // Date snapshot e.g. 20251001
                    }
                    if p.len() <= 2 {
                        ver.push(*p);
                    } else {
                        extra.push(p.to_string());
                    }
                } else {
                    extra.push(capitalize_word(p));
                }
            }
            if !ver.is_empty() {
                res.push(ver.join("."));
            }
            res.extend(extra);
        }
        return res.join(" ");
    }
    if let Some(rest) = m.strip_prefix("gpt-") {
        let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty() && !is_variant_tag(p)).collect();
        let mut res = vec!["GPT".to_string()];
        for p in parts {
            if p.starts_with(|c: char| c.is_ascii_digit()) && p.chars().all(|c| c.is_ascii_digit() || c == '.') {
                res.push(p.to_string());
            } else if p.eq_ignore_ascii_case("4o") {
                res.push("4o".to_string());
            } else {
                res.push(capitalize_word(p));
            }
        }
        return res.join(" ");
    }
    if let Some(rest) = m.strip_prefix("gemini-") {
        let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty() && !is_variant_tag(p)).collect();
        let mut res = vec!["Gemini".to_string()];
        for p in parts {
            if p.starts_with(|c: char| c.is_ascii_digit()) && p.chars().all(|c| c.is_ascii_digit() || c == '.') {
                res.push(p.to_string());
            } else {
                res.push(capitalize_word(p));
            }
        }
        return res.join(" ");
    }
    if let Some(rest) = m.strip_prefix("deepseek-") {
        let parts: Vec<&str> = rest.split('-').filter(|p| !p.is_empty() && !is_variant_tag(p)).collect();
        let mut res = vec!["DeepSeek".to_string()];
        for p in parts {
            res.push(capitalize_word(p));
        }
        return res.join(" ");
    }
    if m.starts_with('o') && m.len() >= 2 && m.as_bytes()[1].is_ascii_digit() {
        let parts: Vec<&str> = m.split('-').filter(|p| !p.is_empty() && !is_variant_tag(p)).collect();
        let mut res = vec![parts[0].to_uppercase()];
        for p in &parts[1..] {
            res.push(capitalize_word(p));
        }
        return res.join(" ");
    }
    m.to_string()
}

fn capitalize_word(w: &str) -> String {
    let mut chars = w.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().chain(chars).collect(),
    }
}

/// 950, 405.6k, 21.9M, 1.6B.
pub fn fmt_tokens(n: f64) -> String {
    let (v, unit) = match n {
        n if n >= 1e9 => (n / 1e9, "B"),
        n if n >= 1e6 => (n / 1e6, "M"),
        n if n >= 1e3 => (n / 1e3, "k"),
        n => return format!("{n:.0}"),
    };
    let s = format!("{v:.1}");
    format!("{}{unit}", s.strip_suffix(".0").unwrap_or(&s))
}

/// `provider`: only the records of that provider (a provider page's own usage), else all of them.
fn load_stats(text: &str, by_model: bool, today: i64, days: i64, provider: Option<&str>) -> Stats {
    let first = today - days + 1;
    let mut st = Stats { first, days, ..Default::default() };
    let mut totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut by_day: Vec<(i64, String, u64)> = Vec::new();
    for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let day = local_day(v["t"].as_u64().unwrap_or(0));
        if day < first || day > today || provider.is_some_and(|p| v["provider"].as_str() != Some(p)) {
            continue;
        }
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        let (input, output) = (n("input") + n("cache_read") + n("cache_write"), n("output"));
        let key = if by_model { pretty_model(v["model"].as_str().unwrap_or("?")) } else { crate::providers::label(v["provider"].as_str().unwrap_or("?")).to_string() };
        let t = totals.entry(key.clone()).or_default();
        (t.0, t.1) = (t.0 + input, t.1 + output);
        by_day.push((day - first, key, input + output));
    }
    st.keys = totals.into_iter().map(|(k, (i, o))| (k, i, o)).collect();
    st.keys.sort_by(|a, b| (b.1 + b.2).cmp(&(a.1 + a.2)).then(a.0.cmp(&b.0)));
    for (d, key, n) in by_day {
        let i = st.keys.iter().position(|k| k.0 == key).unwrap_or(0);
        *st.cells.entry((d, i)).or_default() += n;
    }
    st
}

/// Blues from dark to light for the biggest keys; the rest share a grey.
const SHADES: [u32; 6] = [0x3c6fd6, 0x5c8be3, 0x7ca5ec, 0x9cbff3, 0xbdd5f8, 0xdbe8fb];

fn shade(i: usize, p: &crate::Pal) -> egui::Color32 {
    SHADES.get(i).map_or(p.subtle, |&v| crate::hex(v))
}

/// "Oct 4" for a day number.
pub(crate) fn day_label(day: i64) -> String {
    let (_, m, d) = civil_from_days(day);
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(m as usize).clamp(1, 12) - 1];
    format!("{month} {d}")
}

/// What `bar_chart` draws: `count` stacked bars, `names.len()` stack layers, `value(bar, layer)` high.
pub(crate) struct Bars<'a> {
    pub count: usize,
    pub names: &'a [String],
    pub value: &'a dyn Fn(usize, usize) -> f64,
    /// Axis and tooltip numbers.
    pub fmt: &'a dyn Fn(f64) -> String,
    /// A bar's label under the axis (only every `every`th, from `first`) and its tooltip heading.
    pub label: &'a dyn Fn(usize) -> String,
    pub title: &'a dyn Fn(usize) -> String,
    pub every: usize,
    pub first: usize,
    pub color: &'a dyn Fn(usize, &crate::Pal) -> egui::Color32,
}

/// Stacked bars with a bar's breakdown on hover.
pub(crate) fn bar_chart(ui: &mut egui::Ui, height: f32, bars: &Bars) {
    let p = crate::pal(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover());
    let plot = egui::Rect::from_min_max(rect.min + egui::vec2(40.0, 6.0), rect.max - egui::vec2(0.0, 18.0));
    let keys = bars.names.len();
    let bar_total = |d: usize| (0..keys).map(|i| (bars.value)(d, i)).sum::<f64>();
    let max = (0..bars.count).map(bar_total).fold(0.0, f64::max);
    let max = if max > 0.0 { max } else { 1.0 };
    // A round step: 1, 2 or 5 × 10^n, about four lines high.
    let raw = max / 4.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0].iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(raw);
    let top = (max / step).ceil() * step;
    let pt = ui.painter();
    let y_of = |v: f64| plot.bottom() - (v / top) as f32 * plot.height();
    let mut v = 0.0;
    while v <= top + step * 0.01 {
        let y = y_of(v);
        if v > 0.0 {
            pt.line_segment([egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)], egui::Stroke::new(1.0, p.border));
        }
        pt.text(egui::pos2(plot.left() - 8.0, y), egui::Align2::RIGHT_CENTER, (bars.fmt)(v), egui::FontId::proportional(10.5), p.subtle);
        v += step;
    }
    let slot = plot.width() / bars.count.max(1) as f32;
    let hover = resp.hover_pos().filter(|h| plot.x_range().contains(h.x)).map(|h| (((h.x - plot.left()) / slot) as usize).min(bars.count.saturating_sub(1)));
    for d in 0..bars.count {
        let x = plot.left() + slot * (d as f32 + 0.19);
        let mut base = 0.0;
        // Only the bar's outer ends are rounded: the segments meet square, with no gap.
        let layers: Vec<usize> = (0..keys).filter(|&i| (bars.value)(d, i) > 0.0).collect();
        for (pos, &i) in layers.iter().enumerate() {
            let n = (bars.value)(d, i);
            let bar = egui::Rect::from_min_max(egui::pos2(x, y_of(base + n)), egui::pos2(x + slot * 0.62, y_of(base)));
            let c = (bars.color)(i, p);
            let (top, bottom) = (if pos + 1 == layers.len() { 2 } else { 0 }, if pos == 0 { 2 } else { 0 });
            let radius = egui::CornerRadius { nw: top, ne: top, sw: bottom, se: bottom };
            pt.rect_filled(bar, radius, if hover.is_some_and(|h| h != d) { c.gamma_multiply(0.55) } else { c });
            base += n;
        }
        if d % bars.every.max(1) == bars.first % bars.every.max(1) {
            pt.text(egui::pos2(x + slot * 0.31, plot.bottom() + 4.0), egui::Align2::CENTER_TOP, (bars.label)(d), egui::FontId::proportional(10.5), p.subtle);
        }
    }
    if let Some(d) = hover {
        let rows: Vec<(usize, f64)> = (0..keys).map(|i| (i, (bars.value)(d, i))).filter(|(_, n)| *n > 0.0).collect();
        resp.on_hover_ui_at_pointer(|ui| {
            ui.label(egui::RichText::new((bars.title)(d)).strong().color(p.fg));
            if rows.is_empty() {
                ui.label(egui::RichText::new("Nothing").color(p.subtle));
            }
            for (i, n) in rows {
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.5, (bars.color)(i, p));
                    ui.label(format!("{}: {}", bars.names[i], (bars.fmt)(n)));
                });
            }
        });
    }
}

/// The tray's and provider pages' chart: tokens per day, one layer per model or provider.
fn chart(ui: &mut egui::Ui, st: &Stats, height: f32) {
    let names: Vec<String> = st.keys.iter().map(|k| k.0.clone()).collect();
    let label = |d: usize| day_label(st.first + d as i64);
    // About four day labels, whatever the range.
    let every = match st.days { 7 => 1, 30 => 7, _ => 14 };
    let bars = Bars {
        count: st.days as usize,
        names: &names,
        value: &|d, i| st.cells.get(&(d as i64, i)).copied().unwrap_or(0) as f64,
        fmt: &fmt_tokens,
        label: &label,
        title: &label,
        every,
        first: 2,
        color: &shade,
    };
    bar_chart(ui, height, &bars);
}

/// The legend: each key's share, tokens in and out; the biggest six unless `more`.
fn legend(ui: &mut egui::Ui, st: &Stats, more: &mut bool) {
    let p = crate::pal(ui);
    let total: u64 = st.keys.iter().map(|k| k.1 + k.2).sum::<u64>().max(1);
    let shown = if *more { st.keys.len() } else { st.keys.len().min(6) };
    for (i, (name, input, output)) in st.keys.iter().take(shown).enumerate() {
        row(ui, 22.0, |ui| {
            let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(dot, 2.0, shade(i, p));
            // Numbers first, from the right; the name takes what's left and is cut short if it must be.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let share = (input + output) as f64 / total as f64 * 100.0;
                ui.allocate_ui_with_layout(egui::vec2(42.0, 18.0), egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(egui::RichText::new(format!("{share:.1}%")).size(12.0).color(p.fg)));
                ui.label(egui::RichText::new(format!("{} in · {} out", fmt_tokens(*input as f64), fmt_tokens(*output as f64))).size(11.5).color(p.muted));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(name).size(12.5).color(p.fg)).truncate()).on_hover_text(name);
                });
            });
        });
    }
    let hidden = st.keys.len() - shown;
    if hidden > 0 || *more && st.keys.len() > 6 {
        let text = if *more { "Show less".to_string() } else { format!("Show {hidden} more") };
        if ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(p.subtle)).sense(egui::Sense::click())).clicked() {
            *more = !*more;
        }
    }
}

// ---------------------------------------------------------------- live

/// Live's ranges, in the order its list shows them reversed: the last hour by the minute (sliding), today since
/// local midnight by 15 minutes, this week since Monday by the hour.
const RANGES: [&str; 3] = ["Recently", "Today", "This week"];

/// (first bucket's start, bucket seconds, buckets) of range `r` at `now`.
pub(crate) fn range_span(r: u8, now: u64) -> (u64, u64, usize) {
    let (wd, _, _) = local(now);
    let midnight = midnight(now);
    match r {
        1 => (midnight, 900, 96),
        // ponytail: seven 24-hour days back from midnight; a week with a DST change is an hour off
        2 => (midnight.saturating_sub(u64::from((wd + 6) % 7) * 86_400), 3600, 168),
        _ => trailing(now, 60, 60),
    }
}

/// Local midnight of the day holding `t`.
pub(crate) fn midnight(t: u64) -> u64 {
    let (_, h, m) = local(t);
    t.saturating_sub(u64::from(h) * 3600 + u64::from(m) * 60 + t % 60)
}

/// The last `n` buckets of `w` seconds, the newest one holding `now`: a window that slides with the clock.
pub(crate) fn trailing(now: u64, w: u64, n: usize) -> (u64, u64, usize) {
    ((now / w + 1).saturating_sub(n as u64) * w, w, n)
}

/// Model pricing from models.dev: model_id -> [input, output, cache_read, cache_write] in USD per 1M tokens.
pub type Pricing = HashMap<String, [f64; 4]>;

pub fn pricing_path() -> PathBuf {
    crate::config_path().with_file_name("pricing.json")
}

pub fn load_pricing() -> Pricing {
    fs::read_to_string(pricing_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn fallback_rates(m: &str) -> [f64; 4] {
    let lower = m.to_ascii_lowercase();
    if lower.contains("opus") {
        [15.0, 75.0, 1.5, 18.75]
    } else if lower.contains("haiku") {
        [0.80, 4.0, 0.08, 1.0]
    } else if lower.contains("sonnet") || lower.contains("fable") {
        [3.0, 15.0, 0.30, 3.75]
    } else if lower.contains("flash") {
        [0.15, 0.60, 0.0375, 0.15]
    } else if lower.contains("gemini") && lower.contains("pro") {
        [1.25, 5.0, 0.3125, 1.25]
    } else if lower.contains("gpt-5") || lower.contains("gpt-6") || lower.contains("gpt-4o") {
        [2.5, 10.0, 1.25, 2.5]
    } else {
        [1.0, 3.0, 0.25, 1.0]
    }
}

pub fn model_cost(pricing: &Pricing, model: &str, inp: u64, out: u64, cr: u64, cw: u64) -> f64 {
    let clean = model.trim().strip_suffix("-tiered").or_else(|| model.strip_suffix("-thinking")).unwrap_or(model);
    let r = pricing.get(clean).copied().or_else(|| pricing.get(model).copied()).unwrap_or_else(|| fallback_rates(clean));
    (inp as f64 * r[0] + out as f64 * r[1] + cr as f64 * r[2] + cw as f64 * r[3]) / 1_000_000.0
}

pub fn fmt_cost(v: f64) -> String {
    if v >= 100.0 {
        format!("${v:.0}")
    } else if v >= 10.0 {
        format!("${v:.1}")
    } else if v >= 0.05 {
        format!("${v:.2}")
    } else if v >= 0.005 {
        format!("${v:.3}")
    } else if v > 0.0 {
        format!("${v:.4}")
    } else {
        "$0.00".to_string()
    }
}

/// One finished request, as the proxy logged it. Old lines have no `ms`, `stop` or `acct`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Call {
    pub t: u64,
    pub tier: String,
    pub provider: String,
    /// The model, as `pretty_model` names it.
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// What the tokens would cost on the API (subscription plans don't bill per token).
    pub cost: f64,
    /// How long the request took, when the line says.
    pub ms: Option<u64>,
    pub stop: String,
    pub acct: String,
}

impl Call {
    /// One `tokens.jsonl` record; `None` for one without a time. Fields it doesn't know are ignored.
    pub(crate) fn parse(v: &Value, pricing: &Pricing) -> Option<Call> {
        let t = v["t"].as_u64()?;
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        let s = |k: &str, d: &str| v[k].as_str().unwrap_or(d).to_string();
        let raw = v["model"].as_str().unwrap_or("?");
        let (input, output, cache_read, cache_write) = (n("input"), n("output"), n("cache_read"), n("cache_write"));
        Some(Call {
            t,
            tier: s("tier", ""),
            provider: s("provider", "?"),
            model: pretty_model(raw),
            input,
            output,
            cache_read,
            cache_write,
            cost: model_cost(pricing, raw, input, output, cache_read, cache_write),
            ms: v["ms"].as_u64(),
            stop: s("stop", ""),
            acct: s("acct", ""),
        })
    }

    /// Everything the request moved.
    pub(crate) fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

/// The proxy's requests since `since`, oldest first.
fn load_calls(text: &str, since: u64, pricing: &Pricing) -> Vec<Call> {
    let mut calls: Vec<Call> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| Call::parse(&v, pricing))
        .filter(|c| c.t >= since)
        .collect();
    calls.sort_by_key(|c| c.t);
    calls
}

/// Per key ("Total", or each model, or each provider: `by` 0, 1, 2), its tokens, calls, or cost per bucket of `span`, running
/// totals if `cumulative`. Keys biggest first.
pub(crate) fn live_series(calls: &[Call], span: (u64, u64, usize), by: u8, metric: u8, cumulative: bool) -> (Vec<String>, Vec<Vec<f64>>) {
    let (start, w, n) = span;
    let key = |c: &Call| match by {
        1 => c.model.clone(),
        2 => crate::providers::label(&c.provider).to_string(),
        _ => "Total".to_string(),
    };
    let mut keys: Vec<(String, f64)> = Vec::new();
    let mut cells: Vec<(usize, String, f64)> = Vec::new();
    for c in calls.iter().filter(|c| c.t >= start && c.t < start + w * n as u64) {
        let (k, v) = (key(c), match metric {
            1 => 1.0,
            2 => c.cost,
            _ => c.tokens() as f64,
        });
        match keys.iter_mut().find(|x| x.0 == k) {
            Some(x) => x.1 += v,
            None => keys.push((k.clone(), v)),
        }
        cells.push((((c.t - start) / w) as usize, k, v));
    }
    keys.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let names: Vec<String> = keys.into_iter().map(|k| k.0).collect();
    let mut series = vec![vec![0.0; n]; names.len()];
    for (b, k, v) in cells {
        if let Some(i) = names.iter().position(|x| *x == k) {
            series[i][b] += v;
        }
    }
    if cumulative {
        for s in &mut series {
            for b in 1..n {
                s[b] += s[b - 1];
            }
        }
    }
    (names, series)
}

/// How `area_chart` lays its buckets along x. `Slide`: each at its real time, so the chart drifts left with the clock.
/// `Fit`: the first at the left edge and the latest at the right one. `Full`: the whole span, its future part empty.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum XMode {
    Slide,
    Fit,
    Full,
}

/// What `area_chart` draws: one translucent area per name, `series[i][bucket]` high, over the buckets of `span`.
pub(crate) struct Area<'a> {
    pub names: &'a [String],
    pub series: &'a [Vec<f64>],
    pub span: (u64, u64, usize),
    pub mode: XMode,
    /// 0 tokens, 1 calls, 2 cost.
    pub metric: u8,
    pub cumulative: bool,
    pub height: f32,
    /// Time marks under the plot: a position from 0 to 1 and its text.
    pub marks: &'a [(f32, String)],
    /// The hover heading for the bucket starting at a time.
    pub when: &'a dyn Fn(u64) -> String,
    /// Whether a name is serving a request right now.
    pub running: &'a dyn Fn(&str) -> bool,
    /// Where the eased scale is remembered; it must differ whenever the scale's meaning does.
    pub id: egui::Id,
    /// A running name's dot pulses (needs a frame every ~30 ms); else it is a still halo.
    pub pulse: bool,
}

/// The bucket of `span` that holds `now` (the last one when `now` is past it).
pub(crate) fn current_bucket(span: (u64, u64, usize), now: u64) -> usize {
    let (start, w, n) = span;
    (now.saturating_sub(start) / w.max(1)).min(n.max(1) as u64 - 1) as usize
}

/// Whether a request of `by` (1 model, 2 provider, else all) named `name` finished in the last minute.
pub(crate) fn running(calls: &[Call], now: u64, by: u8, name: &str) -> bool {
    calls.iter().rev().take_while(|c| c.t + 60 >= now).any(|c| by == 0 || (if by == 1 { &c.model } else { crate::providers::label(&c.provider) }) == name)
}

/// One translucent area and line per name, each from zero so they overlap, up to now. The scale eases to new heights,
/// and a name with a request finished in the last minute has a dot at its edge.
pub(crate) fn area_chart(ui: &mut egui::Ui, exact: f64, a: &Area) {
    let p = crate::pal(ui);
    let now = exact as u64;
    let span @ (start, w, n) = a.span;
    let (names, series, metric) = (a.names, a.series, a.metric);
    let cur = current_bucket(span, now);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), a.height), egui::Sense::hover());
    let plot = egui::Rect::from_min_max(rect.min + egui::vec2(38.0, 6.0), rect.max - egui::vec2(0.0, 18.0));
    // Each key from zero, overlapping: the scale is the highest single one.
    let max = series.iter().flat_map(|s| &s[..=cur]).cloned().fold(0.0, f64::max).max(match metric {
        1 => 4.0,
        2 => 0.05,
        _ => 1000.0,
    });
    // A round step: 1, 2 or 5 × 10^n, about four lines high.
    let raw = max / 4.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0].iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(raw);
    let target = (max / step).ceil() * step;
    let top = ui.ctx().animate_value_with_time(a.id, target as f32, 0.35).max(if metric == 2 { 0.005 } else { 1.0 }) as f64;
    let pt = ui.painter_at(rect);
    let y_of = |v: f64| plot.bottom() - (v / top).min(1.05) as f32 * plot.height();
    let fmt = |v: f64| match metric {
        0 => fmt_tokens(v),
        1 => format!("{v:.0}"),
        _ => fmt_cost(v),
    };
    let mut v = 0.0;
    while v <= top + step * 0.01 {
        let y = y_of(v);
        if v > 0.0 {
            pt.line_segment([egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)], egui::Stroke::new(1.0, p.border));
        }
        pt.text(egui::pos2(plot.left() - 8.0, y), egui::Align2::RIGHT_CENTER, fmt(v), egui::FontId::proportional(10.5), p.subtle);
        v += step;
    }
    let x_of = |k: usize| match a.mode {
        XMode::Slide => plot.right() - (((exact - (start + k as u64 * w) as f64 - w as f64 / 2.0) / (n as u64 * w) as f64) as f32 * plot.width()),
        XMode::Fit if cur > 0 => plot.left() + (k as f32 / cur as f32) * plot.width(),
        _ => plot.left() + (k as f32 + 0.5) / n as f32 * plot.width(),
    };
    let clip = pt.with_clip_rect(plot);
    // Biggest first, so the smaller ones are drawn over it and stay visible.
    for (i, s) in series.iter().enumerate() {
        let c = hue(i, p);
        // One mesh per layer: no anti-aliased seams between its slices. Its top edge is a line of its own.
        let mut mesh = egui::Mesh::default();
        let mut edge = Vec::new();
        for k in 0..=cur {
            let x = x_of(k);
            let at = mesh.vertices.len() as u32;
            mesh.colored_vertex(egui::pos2(x, y_of(s[k])), c.gamma_multiply(0.28));
            mesh.colored_vertex(egui::pos2(x, plot.bottom()), c.gamma_multiply(0.28));
            if k > 0 {
                mesh.add_triangle(at - 2, at - 1, at);
                mesh.add_triangle(at - 1, at + 1, at);
            }
            edge.push(egui::pos2(x, y_of(s[k])));
        }
        if s[..=cur].iter().any(|v| *v > 0.0) {
            clip.add(mesh);
            clip.add(egui::Shape::line(edge, egui::Stroke::new(2.0, c)));
        }
        if (a.running)(&names[i]) {
            let pulse = if a.pulse { (exact.fract() * std::f64::consts::TAU).sin() as f32 * 0.5 + 0.5 } else { 0.5 };
            let at = egui::pos2(x_of(cur), y_of(s[cur]));
            pt.circle_filled(at, 3.0 + 3.0 * pulse, c.gamma_multiply(0.35 * (1.0 - pulse)));
            pt.circle_filled(at, 3.0, c);
        }
    }
    // Time along the bottom.
    for (frac, text) in a.marks {
        let align = if *frac <= 0.05 { egui::Align2::LEFT_TOP } else if *frac >= 0.95 { egui::Align2::RIGHT_TOP } else { egui::Align2::CENTER_TOP };
        pt.text(egui::pos2(plot.left() + plot.width() * frac.clamp(0.0, 1.0), plot.bottom() + 4.0), align, text, egui::FontId::proportional(10.5), p.subtle);
    }
    // Hover: the bucket under the pointer, per key.
    if let Some(h) = resp.hover_pos().filter(|h| plot.contains(*h)) {
        let k = (0..=cur).min_by(|a, b| (x_of(*a) - h.x).abs().total_cmp(&(x_of(*b) - h.x).abs())).unwrap_or(0);
        clip.line_segment([egui::pos2(x_of(k), plot.top()), egui::pos2(x_of(k), plot.bottom())], egui::Stroke::new(1.0, p.border_strong));
        let when = (a.when)(start + k as u64 * w);
        let rows: Vec<(usize, f64)> = series.iter().enumerate().map(|(i, s)| (i, s[k])).filter(|(_, v)| *v > 0.0).collect();
        resp.on_hover_ui_at_pointer(|ui| {
            ui.label(egui::RichText::new(if a.cumulative { format!("{when}, so far") } else { when }).strong().color(p.fg));
            if rows.is_empty() {
                ui.label(egui::RichText::new("None").color(p.subtle));
            }
            for (i, v) in rows {
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.5, hue(i, p));
                    ui.label(format!("{}: {}", names[i], fmt(v)));
                });
            }
        });
    }
}

/// The tray's Live chart, with its legend under it. Recently slides left with the clock.
fn live_chart(ui: &mut egui::Ui, calls: &[Call], range: u8, by: u8, metric: u8, cumulative: bool) {
    let p = crate::pal(ui);
    let exact = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let now = exact as u64;
    let span @ (_, w, _) = range_span(range, now);
    let (names, series) = live_series(calls, span, by, metric, cumulative);
    let cur = current_bucket(span, now);
    let clock = |t: u64| {
        let (_, h, m) = local(t);
        format!("{h:02}:{m:02}")
    };
    let (wd, _, _) = local(now);
    let cur_day = ((wd + 6) % 7) as usize;
    let days = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    // Time along the bottom.
    let marks: Vec<(f32, String)> = match range {
        0 => vec![(0.0, "-60m".into()), (0.5, "-30m".into()), (1.0, "now".into())],
        1 => (0..=4).map(|q| (q as f32 / 4.0, format!("{:02}:00", q * 6))).collect(),
        _ if cur == 0 => vec![(0.0, "Mon".into())],
        _ => (0..=cur_day)
            .map(|d| {
                let center = if d < cur_day { d as f32 * 24.0 + 12.0 } else { ((d * 24 + cur) as f32 / 2.0).min(cur as f32) };
                (center / cur as f32, days[d].to_string())
            })
            .collect(),
    };
    let when = |at: u64| match range {
        0 => format!("{} ({})", clock(at), match now.saturating_sub(at) / 60 { 0 => "this minute".to_string(), m => format!("{m}m ago") }),
        1 => format!("{} – {}", clock(at), clock(at + w)),
        _ => format!("{} {}", ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][local(at).0 as usize % 7], clock(at)),
    };
    let is_running = |name: &str| running(calls, now, by, name);
    // Recently: each bucket's centre sits at its real time, so the chart drifts left as the clock runs. This week
    // scales from Monday to the latest bucket so the line meets the right edge. Today keeps its 24 hours.
    let mode = match range {
        0 => XMode::Slide,
        2 => XMode::Fit,
        _ => XMode::Full,
    };
    let area = Area { names: &names, series: &series, span, mode, metric, cumulative, height: 170.0, marks: &marks, when: &when, running: &is_running, id: egui::Id::new(("live-top", range, by, metric, cumulative)), pulse: true };
    area_chart(ui, exact, &area);
    ui.add_space(6.0);
    let unit = match metric {
        1 => " calls",
        _ => "",
    };
    let fmt = |v: f64| match metric {
        0 => fmt_tokens(v),
        1 => format!("{v:.0}"),
        _ => fmt_cost(v),
    };
    for (i, name) in names.iter().enumerate() {
        let total = if cumulative { series[i][cur] } else { series[i].iter().sum() };
        row(ui, 20.0, |ui| {
            let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(dot, 2.0, hue(i, p));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("{}{unit}", fmt(total))).size(12.0).color(p.fg));
                if is_running(name) {
                    ui.label(egui::RichText::new("running").size(11.0).color(BLUE));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(name).size(12.5).color(p.fg)).truncate()).on_hover_text(name);
                });
            });
        });
    }
    if names.is_empty() {
        ui.label(egui::RichText::new(format!("Nothing {} yet.", ["in the last hour", "today", "this week"][range as usize])).size(11.5).color(p.subtle));
    }
}

/// Live's colours: one clearly different hue per key, so a moving layer is easy to tell; the rest share a grey.
pub(crate) fn hue(i: usize, p: &crate::Pal) -> egui::Color32 {
    [0x3c6fd6, 0xe08a2e, 0x3fa85f, 0x9a6ce0, 0x2ab3b0, 0xd65c8f].get(i).map_or(p.subtle, |&v| crate::hex(v))
}

/// The ⋮ button: three dots, a little brighter on hover.
fn dots(ui: &mut egui::Ui) -> egui::Response {
    let p = crate::pal(ui);
    let (r, resp) = ui.allocate_exact_size(egui::vec2(20.0, 26.0), egui::Sense::click());
    let color = if resp.hovered() { p.fg } else { p.muted };
    for d in [-5.0, 0.0, 5.0] {
        ui.painter().circle_filled(r.center() + egui::vec2(0.0, d), 1.6, color);
    }
    resp
}

// ---------------------------------------------------------------- popup window

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Usage,
    Analytics,
}

/// A row of options in a sunken track, the chosen one raised. Returns whether the choice changed.
pub(crate) fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, cur: &mut T, items: &[(T, &str)]) -> bool {
    segmented_layout(ui, cur, items, false, false)
}

/// `segmented`, the Settings window's size: taller, larger text, wider segments.
pub(crate) fn segmented_lg<T: PartialEq + Copy>(ui: &mut egui::Ui, cur: &mut T, items: &[(T, &str)]) -> bool {
    segmented_layout(ui, cur, items, false, true)
}

#[cfg(test)]
pub(super) fn segmented_full_width<T: PartialEq + Copy>(ui: &mut egui::Ui, cur: &mut T, items: &[(T, &str)]) -> bool {
    segmented_layout(ui, cur, items, true, false)
}

fn segmented_layout<T: PartialEq + Copy>(ui: &mut egui::Ui, cur: &mut T, items: &[(T, &str)], full_width: bool, lg: bool) -> bool {
    if items.is_empty() {
        return false;
    }
    let p = crate::pal(ui);
    // The Settings size has no borders and a track that is only a fill; the raised segment is a clearly lighter pill.
    let (font, track, pill, inset, min_h) = if lg { (egui::FontId::proportional(13.0), 8.0, 6.0, 2.0, 30.0) } else { (egui::FontId::proportional(11.5), 6.0, 5.0, 2.0, 24.0) };
    let pad = if lg { 12.0 } else if full_width { 6.0 } else { 9.0 };
    let cell = (ui.available_width() - 2.0 * inset) / items.len() as f32;
    let multiline = items.iter().any(|(_, t)| t.contains('\n'));
    let natural: Vec<_> = items.iter().map(|(_, t)| ui.painter().layout_no_wrap(t.to_string(), font.clone(), p.fg).size().x).collect();
    let scale = ((ui.available_width() - 2.0 * inset) / natural.iter().map(|w| w + 18.0).sum::<f32>()).min(1.0);
    let galleys: Vec<_> = items.iter().zip(natural).map(|((_, t), width)| {
        let width = if full_width { (cell - 2.0 * pad).max(1.0) } else if multiline { ((width + 18.0) * scale - 18.0).max(1.0) } else { f32::INFINITY };
        let mut job = egui::text::LayoutJob::simple(t.to_string(), font.clone(), p.fg, width);
        job.halign = egui::Align::Center;
        job.wrap.max_rows = 2;
        ui.painter().layout_job(job)
    }).collect();
    let w = if full_width { ui.available_width() } else { galleys.iter().map(|g| g.size().x + 2.0 * pad).sum::<f32>() + 2.0 * inset };
    let h = galleys.iter().map(|g| g.size().y + 8.0).fold(min_h, f32::max);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    ui.painter().rect_filled(rect, track, if lg { p.field } else { p.sunken });
    let mut x = rect.left() + inset;
    let mut changed = false;
    for ((v, text), g) in items.iter().zip(galleys) {
        let width = if full_width { cell } else { g.size().x + 2.0 * pad };
        let seg = egui::Rect::from_min_size(egui::pos2(x, rect.top() + inset), egui::vec2(width, rect.height() - 2.0 * inset));
        let resp = ui.interact(seg, ui.id().with(("seg", x as i32)), egui::Sense::click());
        let on = *cur == *v;
        resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), on, *text));
        if on || resp.has_focus() {
            ui.painter().rect_filled(seg, pill, if lg { p.pill } else { p.hover });
        }
        let color = if on || resp.hovered() { p.fg } else { p.muted };
        ui.painter().galley_with_override_text_color(seg.center() - g.rect.center().to_vec2(), g, color);
        if resp.clicked() && !on {
            *cur = *v;
            changed = true;
        }
        x = seg.right();
    }
    changed
}

/// One reorder chip: the name between two chevrons; returns -1 / 1 when the left / right one is clicked.
fn chip(ui: &mut egui::Ui, name: &str, left: bool, right: bool) -> i32 {
    let p = crate::pal(ui);
    let g = ui.painter().layout_no_wrap(name.to_string(), egui::FontId::proportional(11.5), p.fg);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(g.size().x + 32.0, 28.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 7.0, p.btn);
    ui.painter().galley_with_override_text_color(rect.center() - g.size() / 2.0, g, p.fg);
    let mut moved = 0;
    for (dir, on) in [(-1, left), (1, right)] {
        let zone = egui::Rect::from_min_size(egui::pos2(if dir < 0 { rect.left() } else { rect.right() - 15.0 }, rect.top()), egui::vec2(15.0, 28.0));
        let resp = ui.interact(zone, ui.id().with((name, dir)), egui::Sense::click());
        let color = if !on { p.subtle.gamma_multiply(0.4) } else if resp.hovered() { p.fg } else { p.muted };
        let (c, d) = (zone.center(), dir as f32 * 2.5);
        ui.painter().add(egui::Shape::line(vec![egui::pos2(c.x - d, c.y - 4.0), egui::pos2(c.x + d, c.y), egui::pos2(c.x - d, c.y + 4.0)], egui::Stroke::new(1.5, color)));
        if on && resp.clicked() {
            moved = dir;
        }
    }
    moved
}

/// Settings → Display: which usage sources the Usage tab and the tray dial show, and in what order.
pub(crate) fn display_block(ui: &mut egui::Ui, g: &mut crate::settings::Cards, cfg: &mut crate::Config) {
    use crate::ViewMode::{All, Follow};
    use crate::settings::SETTING_W;
    let modes = [(All, "All"), (Follow, "Follow profile")];
    g.setting_w(ui, "Usage view", "Which providers the usage window lists.", 260.0, |ui| {
        ui.push_id("usage-view", |ui| segmented_lg(ui, &mut cfg.usage_view_mode, &modes));
    });
    g.setting_w(ui, "Tray icon", "Which providers the tray icon shows.", 260.0, |ui| {
        ui.push_id("tray-mode", |ui| segmented_lg(ui, &mut cfg.tray_mode, &modes));
    });
    g.setting_w(ui, "Order", "Move a provider with its arrows.", 460.0, |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let mut list = ordered(&cfg.source_order);
        let last = list.len() - 1;
        let mut swap = None;
        // Right to left, so the chips read in order.
        for (i, s) in list.iter().enumerate().rev() {
            let m = chip(ui, s.label(), i > 0, i < last);
            if m != 0 {
                swap = Some((i, (i as i32 + m) as usize));
            }
        }
        if let Some((a, b)) = swap {
            list.swap(a, b);
            cfg.source_order = list.iter().map(|s| s.name().to_string()).collect();
        }
    });
    g.setting_w(ui, "Show Fable limit bar", "Claude's page and the usage window.", SETTING_W, |ui| {
        crate::switch(ui, &mut cfg.show_fable, "");
    });
    g.setting_w(ui, "Kiro credits", "Show as used / total credits ({n}/{m}) instead of percentage.", 240.0, |ui| {
        ui.push_id("kiro-credits-amount", |ui| segmented_lg(ui, &mut cfg.kiro_credits_amount, &[(false, "%"), (true, "Credits")]));
    });
}

/// A small down chevron after a word that opens a list.
fn chevron(ui: &mut egui::Ui, color: egui::Color32) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
    let c = r.center() + egui::vec2(0.0, 1.0);
    ui.painter().add(egui::Shape::line(vec![c + egui::vec2(-3.5, -2.0), c + egui::vec2(0.0, 1.5), c + egui::vec2(3.5, -2.0)], egui::Stroke::new(1.5, color)));
}

/// An orange status badge (e.g. "Waiting for reset limit").
fn orange_badge(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let orange = ORANGE;
    let galley = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(11.0), orange);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + egui::vec2(10.0, 4.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, orange.gamma_multiply(0.18));
    ui.painter().galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, orange);
    resp
}

/// `refresh` on its own thread (`which`: 0 Claude, 1 Antigravity, 2 ChatGPT, 3 Ollama, 4 Gemini Web, 5 Kiro forces that source, else
/// only what is due), `busy` up while it runs (already up: nothing starts); repaints `ctx` after.
fn spawn_refresh(which: usize, busy: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>, ctx: &egui::Context) {
    if busy.as_ref().is_some_and(|f| f.swap(true, std::sync::atomic::Ordering::SeqCst)) {
        return;
    }
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        refresh(which == 0, which == 1, which == 2, which == 3, which == 4, which == 5);
        if let Some(f) = busy {
            f.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        ctx.request_repaint();
    });
}

/// After the popup resizes, moves or switches tab, a focus loss this soon is Windows reshuffling, not a click elsewhere.
const FOCUS_GRACE: Duration = Duration::from_millis(600);

/// Esc always closes; losing focus closes only after the window has been focused once and the resize grace is over.
fn should_close(focused_once: bool, focused: Option<bool>, ignore_until: std::time::Instant, now: std::time::Instant, esc: bool) -> bool {
    esc || (focused_once && focused == Some(false) && now >= ignore_until)
}

struct Popup {
    cfg: crate::Config,
    loaded: Value,
    usage: Usage,
    stamp: Option<std::time::SystemTime>,
    disk: crate::Disk,
    claude: bool,
    busy: [std::sync::Arc<std::sync::atomic::AtomicBool>; Src::ALL.len()],
    anchor: (f32, f32, f32),
    focused_once: bool,
    /// Our own resize/move (or a tab switch) can make Windows report a transient focus loss: ignored until then.
    ignore_focus_until: std::time::Instant,
    /// The window's fade-in is off (done on the first frame, before eframe shows it).
    styled: bool,
    tab: Tab,
    /// Analytics: by model (else by provider), the shown data and the file stamp it was read at, "show more".
    by_model: bool,
    /// What running sessions report (see `live`), read at most once a second; the height of the notes it gives.
    live: Option<(std::time::Instant, HashMap<String, crate::live::Tier>)>,
    notes_h: f32,
    /// Analytics → Live: the requests read and the file stamp they were read at, plus pricing stamp.
    calls: Option<(Vec<Call>, Option<std::time::SystemTime>, Option<std::time::SystemTime>)>,
    stats: Option<(Stats, bool, Option<std::time::SystemTime>)>,
    more: bool,
    /// Content height measured last frame, for the tabs whose height isn't known up front.
    measured: f32,
    /// The header's icon, made on the first frame.
    icon: Option<egui::TextureHandle>,
}

impl Popup {
    /// A refresh in the background; `which` < Src::ALL.len() = specific source, or Src::ALL.len() for all due on opening.
    fn reload(&self, which: usize, ctx: &egui::Context) {
        spawn_refresh(which, (which < Src::ALL.len()).then(|| self.busy[which].clone()), ctx);
    }

    /// Tiers with requests held at their usage limits, in tier order: (UI name, what they wait for).
    fn held(&mut self) -> Vec<(&'static str, crate::live::Tier)> {
        if self.live.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(1)) {
            self.live = Some((std::time::Instant::now(), crate::live::read(now())));
        }
        let live = &self.live.as_ref().unwrap().1;
        crate::TIERS.iter().filter_map(|(name, key, _)| live.get(*key).filter(|l| l.held > 0).map(|l| (*name, l.clone()))).collect()
    }

    /// Re-read `tokens.jsonl` when it changed or the grouping did.
    fn stats(&mut self) -> &Stats {
        let stamp = fs::metadata(tokens_path()).and_then(|m| m.modified()).ok();
        if self.stats.as_ref().is_none_or(|(_, b, s)| *b != self.by_model || *s != stamp) {
            let text = fs::read_to_string(tokens_path()).unwrap_or_default();
            self.stats = Some((load_stats(&text, self.by_model, local_day(now()), DAYS, None), self.by_model, stamp));
        }
        &self.stats.as_ref().unwrap().0
    }

    fn usage_tab(&mut self, ui: &mut egui::Ui, blocks: &[Section], reload: &mut Option<usize>) {
        let p = crate::pal(ui);
        let now = now();
        let accounts = ag_accounts(&self.cfg);
        let alias = |e: &str| e.split('@').next().unwrap_or(e).to_string();
        // When each source last answered: said on its reload button.
        let fetched: Vec<u64> = blocks
            .iter()
            .map(|s| match s.which {
                0 => self.usage.claude.fetched,
                1 => accounts.iter().filter_map(|a| self.usage.antigravity.get(&a.email)).map(|x| x.fetched).max().unwrap_or(0),
                2 => self.usage.chatgpt.fetched,
                3 => self.usage.ollama.fetched,
                5 => self.usage.kiro.fetched,
                _ => 0,
            })
            .collect();
        for (n, s) in blocks.iter().enumerate() {
            if n > 0 {
                rule(ui, SECTION_GAP);
            }
            row(ui, SECTION_H, |ui| {
                ui.label(egui::RichText::new(s.title).family(crate::anthropic()).size(15.0).color(p.fg));
                if !s.errors.is_empty() {
                    let (rect, response) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                    let center = rect.center();
                    let stroke = egui::Stroke::new(1.2, p.danger);
                    ui.painter().add(egui::Shape::closed_line(vec![
                        center + egui::vec2(0.0, -6.0),
                        center + egui::vec2(6.0, 5.0),
                        center + egui::vec2(-6.0, 5.0),
                    ], stroke));
                    ui.painter().line_segment([center + egui::vec2(0.0, -2.0), center + egui::vec2(0.0, 1.0)], stroke);
                    ui.painter().circle_filled(center + egui::vec2(0.0, 3.0), 0.7, p.danger);
                    response.on_hover_ui(|ui| {
                        ui.set_max_width(280.0);
                        for error in &s.errors {
                            ui.add(egui::Label::new(format!("• {error}")).wrap());
                        }
                    });
                }
                if s.which == 1 {
                    // Which model group: a title-sized word that opens a list.
                    let has_argon = self.cfg.ag_group == "Argon"
                        || accounts.iter().any(|a| {
                            self.usage
                                .antigravity
                                .get(&a.email)
                                .is_some_and(|src| src.bars.iter().any(|b| b.label.starts_with("Argon")))
                        });
                    let group = &mut self.cfg.ag_group;
                    let shown = if group.is_empty() { "All" } else { group.as_str() };
                    let at = ui.add(egui::Label::new(egui::RichText::new(shown).family(crate::anthropic()).size(15.0).color(p.muted)).sense(egui::Sense::click()));
                    chevron(ui, p.muted);
                    egui::Popup::menu(&at).show(|ui| {
                        ui.set_min_width(140.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for (v, name) in [("", "All"), ("Gemini", "Gemini"), ("Argon", "Argon"), ("Claude", "Claude")] {
                            if v == "Argon" && !has_argon {
                                continue;
                            }
                            if crate::pick_row(ui, group == v, name, false, "").clicked() {
                                *group = v.to_string();
                                ui.close();
                            }
                        }
                    });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.busy[s.which].load(std::sync::atomic::Ordering::SeqCst) {
                        ui.add_sized([28.0, 28.0], egui::Spinner::new().size(14.0));
                    } else if crate::icon_btn(ui, crate::Icon::Reload).on_hover_text(format!("Reload now (updated {})", ago(fetched[n], now))).clicked() {
                        *reload = Some(s.which);
                    }
                    if s.which != 1 {
                        let effective_kiro = kiro_effective_plan(&self.usage.kiro_plan, &self.usage.kiro.bars);
                        let plan = match s.which {
                            0 => self.usage.plan.as_str(),
                            2 => self.usage.chatgpt_plan.as_str(),
                            5 => effective_kiro.as_ref(),
                            _ => "",
                        };
                        if !plan.is_empty() {
                            ui.label(egui::RichText::new(plan).monospace().size(11.5).color(p.muted));
                        }
                    } else {
                        let before = self.cfg.usage_view.clone();
                        let view = &mut self.cfg.usage_view;
                        let all_plan = {
                            let mut plans: Vec<u8> = accounts.iter().map(|a| antigravity::rank(&a.plan)).collect();
                            plans.sort();
                            plans.dedup();
                            if plans.len() == 1 {
                                let label = antigravity::plan_label(&accounts[0].plan);
                                if !label.is_empty() { Some(label) } else { None }
                            } else {
                                None
                            }
                        };
                        let general_label = all_plan.unwrap_or("General");
                        let shown = if accounts.iter().any(|a| a.email == *view) { alias(view) } else { general_label.to_string() };
                        // Plain mono text like the Claude plan beside it; a click lists the accounts with their plans.
                        let at = ui.add(egui::Label::new(egui::RichText::new(shown).monospace().size(11.5).color(p.muted)).sense(egui::Sense::click()));
                        egui::Popup::menu(&at).show(|ui| {
                            ui.set_min_width(210.0);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let mut picked = None;
                            if crate::pick_row(ui, view.is_empty(), general_label, false, "").clicked() {
                                picked = Some(String::new());
                            }
                            for a in &accounts {
                                if crate::pick_row(ui, *view == a.email, &alias(&a.email), false, antigravity::plan_label(&a.plan)).on_hover_text(&a.email).clicked() {
                                    picked = Some(a.email.clone());
                                }
                            }
                            if let Some(v) = picked {
                                *view = v;
                                ui.close();
                            }
                        });
                        // Saved now, not on close: the tray closes the popup by ending its process.
                        if self.cfg.usage_view != before {
                            self.save();
                        }
                    }
                });
            });
            for r in rows(&s.bars) {
                bar_row(ui, r, now, s.stale, self.cfg.kiro_credits_amount);
            }
        }
        if blocks.is_empty() {
            ui.add(egui::Label::new(egui::RichText::new("No usage to show for enabled providers.").size(11.5).color(p.subtle)).wrap());
        }
    }

    /// At the bottom of the Usage tab: what held requests wait for, one row per tier with badge on the right. Returns its height.
    fn notes(&mut self, ui: &mut egui::Ui) -> f32 {
        let held = self.held();
        if held.is_empty() {
            return 0.0;
        }
        let top = ui.cursor().top();
        rule(ui, 16.0);
        let now = now();
        let p = crate::pal(ui);
        for (tier, l) in held {
            let tip = format!("{} waiting at usage limits: {}", if l.held == 1 { "1 request".to_string() } else { format!("{} requests", l.held) }, crate::live::waits(&l, now));
            let badge_text = format!("Waiting for reset limit · {}", crate::live::nearest_wait(&l, now));
            row(ui, 28.0, |ui| {
                ui.label(egui::RichText::new(tier).size(12.5).color(p.fg).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if crate::icon_btn(ui, crate::Icon::Reload).on_hover_text("Retry now (e.g. after the internet comes back)").clicked() {
                        // Wake held requests in every session, and refresh usage so an account whose quota is back is unblocked.
                        crate::live::ask_retry();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            refresh(true, true, true, true, true, true);
                            crate::live::ask_retry();
                            ctx.request_repaint();
                        });
                    }
                    orange_badge(ui, &badge_text).on_hover_text(&tip);
                });
            });
            ui.add_space(2.0);
        }
        ui.cursor().top() - top
    }

    fn analytics_tab(&mut self, ui: &mut egui::Ui) {
        let p = crate::pal(ui);
        ui.add_space(8.0);
        // The view last open, kept for the next time the window opens.
        let mut view = self.cfg.analytics_view;
        row(ui, 26.0, |ui| {
            segmented(ui, &mut view, &[(1, "Overview"), (0, "Models"), (2, "Live")]);
            if view != 2 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(egui::RichText::new(format!("Last {DAYS} days")).size(11.5).color(p.subtle)));
            }
        });
        self.cfg.analytics_view = view;
        if view != 2 {
            self.by_model = view == 0;
        }
        ui.add_space(8.0);
        if view == 2 {
            self.live_tab(ui);
            return;
        }
        let mut more = self.more;
        let st = self.stats();
        if st.keys.is_empty() {
            ui.add(egui::Label::new(egui::RichText::new("No tokens recorded yet. ccat counts the requests that go through its proxy: launches with a tier on another provider, or with a fallback.").size(11.5).color(p.subtle)).wrap());
            return;
        }
        chart(ui, st, 150.0);
        ui.add_space(8.0);
        legend(ui, st, &mut more);
        self.more = more;
    }

    fn live_tab(&mut self, ui: &mut egui::Ui) {
        let p = crate::pal(ui);
        let c = &mut self.cfg;
        let range = (c.live_range as usize).min(RANGES.len() - 1);
        row(ui, 28.0, |ui| {
            // The range: a title that opens a list.
            let at = ui.add(egui::Label::new(egui::RichText::new(RANGES[range]).family(crate::anthropic()).size(15.0).color(p.fg)).sense(egui::Sense::click()));
            chevron(ui, p.muted);
            egui::Popup::menu(&at).show(|ui| {
                ui.set_min_width(140.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                for r in (0..RANGES.len()).rev() {
                    if crate::pick_row(ui, range == r, RANGES[r], false, "").clicked() {
                        c.live_range = r as u8;
                        ui.close();
                    }
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let more = dots(ui);
                egui::Popup::menu(&more).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    ui.set_min_width(200.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(egui::RichText::new("Show by").size(11.0).color(p.subtle));
                    for (v, name) in [(0, "Total usage"), (1, "Each model"), (2, "Each provider")] {
                        if crate::pick_row(ui, c.live_by == v, name, false, "").clicked() {
                            c.live_by = v;
                        }
                    }
                    ui.add_space(4.0);
                    ui.separator();
                    row(ui, 28.0, |ui| {
                        ui.label(egui::RichText::new("Cumulative").size(13.0).color(p.fg));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| crate::switch(ui, &mut c.live_cumulative, ""));
                    });
                });
                segmented(ui, &mut c.live_metric, &[(0, "Tokens"), (1, "Calls"), (2, "Cost")]);
            });
        });
        ui.add_space(8.0);
        let stamp = fs::metadata(tokens_path()).and_then(|m| m.modified()).ok();
        let p_stamp = fs::metadata(pricing_path()).and_then(|m| m.modified()).ok();
        if self.calls.as_ref().is_none_or(|(_, s, ps)| *s != stamp || *ps != p_stamp) {
            let text = fs::read_to_string(tokens_path()).unwrap_or_default();
            let pricing = load_pricing();
            self.calls = Some((load_calls(&text, now().saturating_sub(8 * 86_400), &pricing), stamp, p_stamp));
        }
        let c = &self.cfg;
        live_chart(ui, &self.calls.as_ref().unwrap().0, range as u8, c.live_by, c.live_metric, c.live_cumulative);
        // It moves: about 30 frames a second while it is shown.
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }

    fn save(&mut self) {
        let _ = crate::save(&self.cfg, &self.loaded);
        // What's on disk now: the next save only writes what changes after this.
        self.loaded = serde_json::to_value(&self.cfg).unwrap_or_default();
    }
}

impl eframe::App for Popup {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = crate::pal(ui);
        // The other process (or our reload) wrote new data.
        let stamp = usage_stamp();
        if stamp != self.stamp {
            (self.stamp, self.usage) = (stamp, load_usage());
        }
        if self.disk.changed(false) {
            if let Some((cfg, loaded)) = crate::reload(&self.cfg, &self.loaded) {
                (self.cfg, self.loaded) = (cfg, loaded);
            }
        }
        ctx.request_repaint_after(Duration::from_secs(1));
        #[cfg(windows)]
        if !self.styled {
            self.styled = true;
            win::no_transitions("ccat usages");
        }
        let focused = ui.input(|i| i.viewport().focused);
        self.focused_once |= focused == Some(true);
        let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
        if should_close(self.focused_once, focused, self.ignore_focus_until, std::time::Instant::now(), esc) {
            ui.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        let blocks = sections(&self.cfg, &self.usage, self.claude);
        // Usage knows its height up front; the other tabs take last frame's. The bottom edge stays put.
        let h = match self.tab {
            // Usage knows its own height; the notes under it, last frame's.
            Tab::Usage => height(&blocks) + self.notes_h,
            _ => self.measured,
        };
        let h = h.min(self.anchor.1 - self.anchor.2).max(120.0);
        if let Some(r) = ui.input(|i| i.viewport().inner_rect) {
            if (r.height() - h).abs() > 0.5 {
                self.ignore_focus_until = std::time::Instant::now() + FOCUS_GRACE;
                ui.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(POPUP_W, h)));
            }
            #[cfg(target_os = "macos")]
            let want = egui::pos2(self.anchor.0, self.anchor.2);
            #[cfg(not(target_os = "macos"))]
            let want = egui::pos2(self.anchor.0, (self.anchor.1 - h).max(self.anchor.2));
            if ui.input(|i| i.viewport().outer_rect).is_some_and(|o| (o.min - want).length() > 1.0) {
                self.ignore_focus_until = std::time::Instant::now() + FOCUS_GRACE;
                ui.send_viewport_cmd(egui::ViewportCommand::OuterPosition(want));
            }
        }

        let mut reload = None;
        // What this window edits: the Antigravity view and the Analytics options.
        let snapshot = |c: &crate::Config| (c.ag_group.clone(), [c.analytics_view, c.live_range, c.live_by], c.live_metric, c.live_cumulative);
        let before = snapshot(&self.cfg);
        let tab_before = self.tab;
        let icon = self.icon.get_or_insert_with(|| icon_texture(&ctx)).clone();
        let frame = egui::Frame::new().fill(p.bg).inner_margin(egui::Margin::same(PAD as i8));
        let measured = egui::CentralPanel::default()
            .frame(frame)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                // No close button: a click anywhere else (or Esc) closes it.
                row(ui, HEADER_H, |ui| {
                    ui.image((icon.id(), egui::vec2(ICON_H, ICON_H)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if crate::icon_btn(ui, crate::Icon::Settings).on_hover_text("Settings").clicked() {
                            crate::settings::open_settings();
                            ui.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        segmented(ui, &mut self.tab, &[(Tab::Analytics, "Analytics"), (Tab::Usage, "Usage")]);
                    });
                });
                let body = ui.vertical(|ui| {
                    match self.tab {
                        Tab::Usage => {
                            self.usage_tab(ui, &blocks, &mut reload);
                            self.notes_h = self.notes(ui);
                        }
                        Tab::Analytics => {
                            self.notes_h = 0.0;
                            self.analytics_tab(ui);
                        }
                    }
                });
                HEADER_H + body.response.rect.height()
            })
            .inner;
        let measured = (measured + 2.0 * PAD).ceil();
        if (measured - self.measured).abs() > 0.5 {
            self.measured = measured;
            ctx.request_repaint();
        }
        if self.tab != tab_before || snapshot(&self.cfg) != before {
            self.ignore_focus_until = std::time::Instant::now() + FOCUS_GRACE;
        }
        if snapshot(&self.cfg) != before {
            self.save(); // running sessions follow the config file
        }
        ui.ctx()
            .layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("outline")))
            .rect_stroke(ui.ctx().content_rect(), 0.0, egui::Stroke::new(1.0, p.border_strong), egui::StrokeKind::Inside);
        if let Some(w) = reload {
            self.reload(w, &ctx);
        }
    }
}

/// The usage window: opened by the tray, closes when it loses focus.
pub fn run_popup(click: (f64, f64)) {
    let (mut cfg, mut loaded) = crate::load();
    // First open after the update: the current tiers become the `Default` configuration, saved right away.
    if crate::profiles::ensure(&crate::profiles::dir(), &mut cfg) {
        let _ = crate::save(&cfg, &loaded);
        loaded = serde_json::to_value(&cfg).unwrap_or_default();
    }
    let (usage, claude) = (load_usage(), claude_set_up());
    let anchor = anchor(click);
    // Its real size from the start: the window opens where it ends up.
    let h = height(&sections(&cfg, &usage, claude));
    #[cfg(target_os = "macos")]
    let pos = egui::pos2(anchor.0, anchor.2);
    #[cfg(not(target_os = "macos"))]
    let pos = egui::pos2(anchor.0, (anchor.1 - h).max(anchor.2));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ccat usages")
            .with_icon(crate::app_icon())
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_active(true)
            .with_inner_size([POPUP_W, h])
            .with_position(pos),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "ccat usages",
        options,
        Box::new(move |cc| {
            crate::setup(&cc.egui_ctx);
            let by_model = cfg.analytics_view == 0;
            let app = Popup {
                cfg,
                loaded,
                usage,
                stamp: usage_stamp(),
                disk: crate::Disk::new(),
                claude,
                busy: Default::default(),
                anchor,
                focused_once: false,
                ignore_focus_until: std::time::Instant::now(),
                styled: false,
                tab: Tab::Usage,
                by_model,
                live: None,
                notes_h: 0.0,
                calls: None,
                stats: None,
                more: false,
                measured: h,
                icon: None,
            };
            app.reload(Src::ALL.len(), &cc.egui_ctx);
            Ok(Box::new(app))
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::chatgpt::parse_wham;
    use crate::providers::claude::parse_claude;

    use serde_json::json;

    #[test]
    fn icon_shrinks_by_averaging_and_keeps_transparency() {
        // 4x4: opaque white on the left two pixels, transparent (with junk colour) on the right two.
        let px = |c: [u8; 4]| c;
        let rgba: Vec<u8> = [px([255, 255, 255, 255]), px([255, 255, 255, 255]), px([9, 9, 9, 0]), px([9, 9, 9, 0])].repeat(4).concat();
        let img = shrink(&rgba, 4, 4, 2);
        assert_eq!(img.pixels, [egui::Color32::WHITE, egui::Color32::TRANSPARENT].repeat(2), "no junk bleeds from the transparent side");
        let half = shrink(&[255, 255, 255, 255, 0, 0, 0, 0], 2, 1, 1);
        assert_eq!(half.pixels[0], egui::Color32::from_rgba_premultiplied(128, 128, 128, 128));
    }

    #[test]
    fn folder_segments_fill_the_row_and_select_each_third() {
        let ctx = egui::Context::default();
        let items = [(0, "Current location\n/project"), (1, "Previous workspace\n/previous"), (2, "Custom")];
        let mut selected = 0;
        let mut rect = egui::Rect::NOTHING;
        let mut draw = |input| {
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_width(372.0);
                rect = ui.scope(|ui| { segmented_full_width(ui, &mut selected, &items); }).response.rect;
                assert!((rect.width() - 372.0).abs() < 0.1, "the track must keep both margins");
            });
            output.textures_delta.clear();
            (rect, selected)
        };
        let (rect, _) = draw(egui::RawInput::default());
        for i in [1, 2, 0] {
            let pos = egui::pos2(rect.left() + rect.width() * (i as f32 + 0.5) / 3.0, rect.center().y);
            let (_, selected) = draw(egui::RawInput {
                events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }, egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
                ..Default::default()
            });
            assert_eq!(selected, i, "each equal-width third selects its own option");
        }
    }

    #[test]
    fn times_parse_with_offsets_and_fractions() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), 0);
        assert_eq!(parse_time("2026-10-19T12:38:11Z"), 1_792_413_491);
        assert_eq!(parse_time("2026-10-19T11:50:00.349366+00:00"), 1_792_410_600);
        assert_eq!(parse_time("2026-10-19T18:50:00+07:00"), 1_792_410_600, "an offset is taken back out");
        assert_eq!(parse_time(""), 0);
        assert_eq!(parse_time("garbage"), 0);
    }

    #[test]
    fn reset_text_switches_to_a_weekday_after_a_day() {
        let now = 1_792_400_000;
        assert!(reset_text(now + 30 * 60, now, None).starts_with("Resets in 30m ("));
        assert!(reset_text(now + 3 * 86_400, now, None).starts_with("Resets in 3 days ("));
        assert!(reset_text(now + 7 * 86_400, now, None).starts_with("Resets on "));
        assert!(reset_text(now + 7 * 86_400, now, None).contains("/"));
        assert_eq!(reset_text(0, now, None), "Starts when used");
        assert_eq!(reset_text(now, now, None), "Resetting…");
        assert_eq!(utc_parts(0), (4, 0, 0), "1970-01-01 was a Thursday");
    }

    #[test]
    fn reset_labels_natural_and_deterministic() {
        // Imminent (<1h)
        assert_eq!(format_reset(30, 0, 14, 30, None, None), "Resets in 1m (14:30)");
        assert_eq!(format_reset(1800, 0, 14, 30, None, None), "Resets in 30m (14:30)");
        assert_eq!(format_reset(3540, 0, 14, 59, None, None), "Resets in 59m (14:59)");
        assert_eq!(format_reset(1800, 1, 0, 15, None, None), "Resets in 30m (00:15)");

        // Today (days == 0, left >= 3600)
        assert_eq!(format_reset(7200, 0, 4, 30, None, None), "Resets early morning (04:30)");
        assert_eq!(format_reset(7200, 0, 9, 0, None, None), "Resets morning (09:00)");
        assert_eq!(format_reset(7200, 0, 15, 0, None, None), "Resets afternoon (15:00)");
        assert_eq!(format_reset(7200, 0, 21, 0, None, None), "Resets tonight (21:00)");

        // Tomorrow (days == 1, left >= 3600)
        assert_eq!(format_reset(40000, 1, 4, 30, None, None), "Resets early morning tomorrow (04:30)");
        assert_eq!(format_reset(50000, 1, 9, 0, None, None), "Resets tomorrow morning (09:00)");
        assert_eq!(format_reset(60000, 1, 15, 0, None, None), "Resets tomorrow afternoon (15:00)");
        assert_eq!(format_reset(70000, 1, 21, 0, None, None), "Resets tomorrow night (21:00)");

        // 2..6 days
        assert_eq!(format_reset(2 * 86_400, 2, 10, 0, None, None), "Resets in 2 days (10:00)");
        assert_eq!(format_reset(3 * 86_400, 3, 14, 30, None, None), "Resets in 3 days (14:30)");
        assert_eq!(format_reset(6 * 86_400, 6, 18, 0, None, None), "Resets in 6 days (18:00)");

        // >= 7 days
        assert_eq!(format_reset(7 * 86_400, 7, 10, 0, Some((11, 4)), None), "Resets on 04/11 (10:00)");

        // Percentage prefix for merged accounts
        assert_eq!(format_reset(1800, 0, 14, 30, None, Some(25)), "25% free in 30m (14:30)");
        assert_eq!(format_reset(7200, 0, 21, 0, None, Some(50)), "50% free tonight (21:00)");
        assert_eq!(format_reset(50000, 1, 9, 0, None, Some(75)), "75% free tomorrow morning (09:00)");
        assert_eq!(format_reset(3 * 86_400, 3, 14, 30, None, Some(33)), "33% free in 3 days (14:30)");
        assert_eq!(format_reset(7 * 86_400, 7, 10, 0, Some((11, 4)), Some(20)), "20% free on 04/11 (10:00)");
    }

    #[test]
    fn limits_blocks_group_name_and_word_their_rows() {
        let bar = |label: &str, window, used| Bar { label: label.into(), window, used, ..Default::default() };
        let bars = [
            bar("Weekly (7 day)", WEEK, 5.0),
            bar("Additional tokens", 0, 40.0),
            bar("Session (5hr)", FIVE_HOURS, 15.4),
            bar("Weekly Fable", WEEK, 0.0),
            bar("Monthly", 30 * 86_400, 80.0),
        ];
        let [five, week, rest] = limit_groups(&bars);
        let labels = |g: &[&Bar]| g.iter().map(|b| b.label.clone()).collect::<Vec<_>>();
        assert_eq!(labels(&five), ["Session (5hr)"]);
        assert_eq!(labels(&week), ["Weekly (7 day)", "Weekly Fable"], "their order kept");
        assert_eq!(labels(&rest), ["Additional tokens", "Monthly"], "no window, or another one: plain rows last");
        let names: Vec<String> = bars.iter().map(|b| limit_name(&b.label)).collect();
        assert_eq!(names, ["All models", "Additional tokens", "Current session", "Fable", "Monthly"]);
        assert_eq!((limit_name("Gemini · Session (5hr)"), limit_name("Gemini · Weekly (7 day)")), ("Gemini · current session".into(), "Gemini".into()));
        assert_eq!((used_text(&bars[2], false), used_text(&bars[3], false)), ("15% used".into(), "0% used".into()));
        let credits = Bar { label: "Credits".into(), part: "$12.40".into(), ..Default::default() };
        assert_eq!((used_text(&credits, false), reset_line(&credits, 1)), ("$12.40".into(), String::new()), "a balance has no window to reset");
        assert_eq!(reset_line(&Bar { reset_label: "Resets Sun".into(), ..bar("x", 0, 0.0) }, 1), "Resets Sun");
        assert_eq!(reset_line(&bar("Session (5hr)", FIVE_HOURS, 1.0), 1), "Starts when used");
        assert_eq!(tone(&bar("x", FIVE_HOURS, 100.0), 1, false, &crate::DARK).0, RED, "level colours as in the tray");
        assert_eq!(tone(&bar("x", FIVE_HOURS, 100.0), 1, true, &crate::DARK), (crate::DARK.border_strong, crate::DARK.sunken), "a failed fetch greys it");
        assert_eq!((updated(0, 500), updated(440, 500), updated(500, 500)), ("Not updated yet".into(), "Updated 1m ago".into(), "Updated just now".into()));
    }

    #[test]
    fn reset_text_shows_fraction_when_accounts_differ() {
        let now = 1_792_400_000;
        assert!(reset_text(now + 30 * 60, now, Some(25)).starts_with("25% free in 30m ("));
        assert!(reset_text(now + 3 * 86_400, now, Some(25)).starts_with("25% free in 3 days ("));
        assert!(reset_text(now + 7 * 86_400, now, Some(25)).starts_with("25% free on "));
        assert!(reset_text(now + 7 * 86_400, now, Some(25)).contains("/"));
    }

    fn ag_summary(gemini_5h: f64, gemini_week: f64) -> Value {
        json!({ "groups": [
            { "displayName": "Gemini Models", "buckets": [
                { "bucketId": "gemini-weekly", "remainingFraction": gemini_week, "resetTime": "2026-10-24T10:51:27Z", "window": "weekly" },
                { "bucketId": "gemini-5h", "remainingFraction": gemini_5h, "resetTime": "2026-10-19T12:38:11Z", "window": "5h" } ] },
            { "displayName": "Claude and GPT models", "buckets": [
                { "bucketId": "3p-weekly", "remainingFraction": 1, "resetTime": "2026-10-26T09:07:02Z", "window": "weekly" },
                { "bucketId": "3p-5h", "remainingFraction": 1, "resetTime": "2026-10-19T14:07:02Z", "window": "5h" } ] } ] })
    }

    #[test]
    fn wham_usage_becomes_session_and_weekly_bars() {
        let v: Value = serde_json::from_str(r#"{ "plan_type": "plus", "rate_limit": { "allowed": true, "limit_reached": false,
            "primary_window": { "used_percent": 12, "limit_window_seconds": 18000, "reset_after_seconds": 3000, "reset_at": 1792303000 },
            "secondary_window": { "used_percent": 40.5, "limit_window_seconds": 604800, "reset_after_seconds": 90000 } }, "credits": { "has_credits": false } }"#).unwrap();
        let (plan, bars) = parse_wham(&v, 1_792_300_000);
        assert_eq!(plan, "Plus");
        assert_eq!(bars, [
            Bar { label: "Session (5hr)".into(), used: 12.0, resets: 1_792_303_000, window: 18_000, ..Default::default() },
            Bar { label: "Weekly (7 day)".into(), used: 40.5, resets: 1_792_390_000, window: 604_800, ..Default::default() },
        ], "a missing reset_at falls back to now + reset_after_seconds");
        assert!(parse_wham(&serde_json::json!({}), 0).1.is_empty());

        let cfg = crate::Config {
            providers: vec![crate::Provider {
                chatgpt: true,
                chatgpt_accounts: vec![crate::providers::chatgpt::ChatgptAccount { codex_key: "codex".into(), ..Default::default() }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut u = Usage { chatgpt_on: true, chatgpt_plan: plan, chatgpt: Source { bars, ..Default::default() }, ..Default::default() };
        let s = sections(&cfg, &u, true);
        assert_eq!(s.iter().map(|s| s.title).collect::<Vec<_>>(), ["Claude", "Codex"], "between Claude and Antigravity");
        assert_eq!(tray_sources(&cfg, &u, true).0, [Src::Claude, Src::ChatGpt]);
        let mut cfg = cfg;
        let account = &mut cfg.providers[0].chatgpt_accounts[0];
        account.key = "codex".into();
        account.email = "codex@example.com".into();
        u.chatgpt_accounts.insert(account.key.clone(), ChatgptAccountUsage {
            source: Source { error: "Login expired".into(), ..Default::default() },
            ..Default::default()
        });
        assert_eq!(sections(&cfg, &u, false)[0].errors, ["codex@example.com: Login expired"]);
        assert!(!sections(&cfg, &u, false)[0].stale);
        cfg.providers[0].disabled = true;
        cfg.claude_off = true;
        u.claude = u.chatgpt.clone();
        assert!(sections(&cfg, &u, true).is_empty(), "disabled providers must hide even with cached usage");
        assert!(tray_sources(&cfg, &u, true).0.is_empty());
    }

    #[test]
    fn codex_combines_plus_and_team_quota_by_capacity() {
        let source = |used, resets| Source {
            bars: [FIVE_HOURS, WEEK].map(|window| Bar { used, resets, window, ..Default::default() }).to_vec(),
            ..Default::default()
        };
        let plus = source(0.0, 1_000);
        let team = source(90.0, 2_000);
        let bars = gpt_bars(&[("Plus", &plus), ("Business", &team)]);
        assert_eq!(bars.len(), 2);
        for bar in bars {
            assert_eq!(bar.used, 60.0);
            assert_eq!(bar.resets, 1_000);
            assert_eq!(bar.reset_pct, Some(33));
            assert!(bar.part.is_empty());
        }
        let pro = source(100.0, 3_000);
        let bars = gpt_bars(&[("Plus", &plus), ("Team", &team), ("Pro", &pro)]);
        assert_eq!(bars[1].part, "Plus + Team");
        assert_eq!(bars[1].used, 60.0);
        assert_eq!(bars[2].part, "Pro");
        assert_eq!(bars[2].used, 100.0);
        assert_eq!(tidy(&bars, false).len(), 3, "the pooled session remains visible while Plus or Team has weekly quota");
    }

    #[test]
    fn antigravity_groups_become_bars() {
        let a = parse_ag(&ag_summary(0.98, 0.73));
        let labels: Vec<&str> = a.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Gemini (5hr)", "Gemini (Weekly)", "Claude (5hr)", "Claude (Weekly)"]);
        assert!((a[1].used - 27.0).abs() < 0.01);

    }

    #[test]
    fn failed_fetches_keep_their_last_bars_greyed_out() {
        let acct = |e: &str, plan: &str| antigravity::Account { email: e.into(), plan: plan.into(), ..Default::default() };
        let ag = crate::Provider { name: "Antigravity".into(), antigravity: true, accounts: vec![acct("a@x", "free-tier"), acct("b@x", "g1-pro-tier")], ..Default::default() };
        let cfg = crate::Config { providers: vec![ag], ..Default::default() };
        let bars = parse_ag(&ag_summary(0.5, 0.5));
        let src = |err: &str| Source { bars: bars.clone(), error: err.into(), ..Default::default() };
        let mut u = Usage::default();
        u.antigravity.insert("a@x".into(), src(""));
        u.antigravity.insert("b@x".into(), src("boom"));
        let s = &sections(&cfg, &u, false)[0];
        assert_eq!(s.errors, ["b: boom"]);
        assert!(!s.stale && !s.bars.is_empty() && s.bars.iter().all(|b| b.part.is_empty()), "one account answered: its bars, normal, not split");

        u.antigravity.insert("a@x".into(), src(""));
        u.antigravity.insert("b@x".into(), src(""));
        assert!(sections(&cfg, &u, false)[0].bars.iter().any(|b| !b.part.is_empty()), "two accounts with different plans: weekly split by plan");

        // When all accounts have the same plan, they are not split.
        let ag_same = crate::Provider { name: "Antigravity".into(), antigravity: true, accounts: vec![acct("a@x", "g1-pro-tier"), acct("b@x", "g1-pro-tier")], ..Default::default() };
        let cfg_same = crate::Config { providers: vec![ag_same], ..Default::default() };
        assert!(sections(&cfg_same, &u, false)[0].bars.iter().all(|b| b.part.is_empty()), "same plan: no split");

        u.antigravity.insert("a@x".into(), src("down"));
        u.antigravity.insert("b@x".into(), src("down"));
        let s = &sections(&cfg, &u, false)[0];
        assert!(s.stale && !s.bars.is_empty(), "every account failed: the last answers stay, greyed out");

        u.claude = src("nope");
        let s = &sections(&cfg, &u, true)[0];
        assert!(s.stale && !s.bars.is_empty());

        u.antigravity.insert("a@x".into(), src(""));
        let mut cfg = cfg;
        cfg.usage_view = "a@x".into();
        assert_eq!(tray_sources(&cfg, &u, false).0, [Src::Antigravity]);
        cfg.providers[0].disabled = true;
        assert!(sections(&cfg, &u, false).is_empty());
        assert!(tray_sources(&cfg, &u, false).0.is_empty());
    }

    #[test]
    fn test_ollama_usage_visibility_predicate() {
        let make_cfg = |provider: Option<crate::Provider>| crate::Config {
            usage_view_mode: crate::ViewMode::All,
            tray_mode: crate::ViewMode::All,
            providers: provider.into_iter().collect(),
            ..Default::default()
        };
        let stale_u = Usage {
            ollama_on: true,
            ollama: Source {
                bars: vec![Bar { label: "Monthly".into(), used: 10.0, window: 0, ..Default::default() }],
                error: "some error".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        // 1. Enabled with valid key -> visible in sections and tray availability
        let cfg_enabled = make_cfg(Some(crate::Provider {
            name: "Ollama".into(),
            ollama: true,
            key: "valid-key-123".into(),
            disabled: false,
            ..Default::default()
        }));
        assert!(ollama_active(&cfg_enabled));
        let s_enabled = sections(&cfg_enabled, &stale_u, false);
        assert!(s_enabled.iter().any(|s| s.src == Src::Ollama), "enabled key should show Ollama");
        let tray_avail_enabled = shown(&cfg_enabled, cfg_enabled.tray_mode, [false, false, false, ollama_active(&cfg_enabled), false, false]);
        assert!(tray_avail_enabled.contains(&Src::Ollama));

        // 2. Disabled provider with non-empty key and stale cache -> hidden
        let cfg_disabled = make_cfg(Some(crate::Provider {
            name: "Ollama".into(),
            ollama: true,
            key: "valid-key-123".into(),
            disabled: true,
            ..Default::default()
        }));
        assert!(!ollama_active(&cfg_disabled));
        let s_disabled = sections(&cfg_disabled, &stale_u, false);
        assert!(!s_disabled.iter().any(|s| s.src == Src::Ollama), "disabled provider must hide Ollama even with stale cache");
        let tray_avail_disabled = shown(&cfg_disabled, cfg_disabled.tray_mode, [false, false, false, ollama_active(&cfg_disabled), false, false]);
        assert!(!tray_avail_disabled.contains(&Src::Ollama));

        // 3. Enabled but empty or whitespace key with stale cache -> hidden
        let cfg_empty_key = make_cfg(Some(crate::Provider {
            name: "Ollama".into(),
            ollama: true,
            key: "   ".into(),
            disabled: false,
            ..Default::default()
        }));
        assert!(!ollama_active(&cfg_empty_key));
        let s_empty_key = sections(&cfg_empty_key, &stale_u, false);
        assert!(!s_empty_key.iter().any(|s| s.src == Src::Ollama), "empty/whitespace key must hide Ollama even with stale cache");

        // 4. Absent Ollama provider -> hidden
        let cfg_absent = make_cfg(None);
        assert!(!ollama_active(&cfg_absent));
        let s_absent = sections(&cfg_absent, &stale_u, false);
        assert!(!s_absent.iter().any(|s| s.src == Src::Ollama), "absent provider must hide Ollama");
    }

    #[test]
    fn test_gemini_web_usage_visibility_predicate() {
        let make_cfg = |provider: Option<crate::Provider>| crate::Config {
            usage_view_mode: crate::ViewMode::All,
            tray_mode: crate::ViewMode::All,
            providers: provider.into_iter().collect(),
            ..Default::default()
        };
        let u = Usage {
            gemini_web_on: true,
            gemini_web: Source {
                bars: vec![Bar { label: "Personal".into(), used: 0.0, window: 0, part: "Online".into(), ..Default::default() }],
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg_enabled = make_cfg(Some(crate::Provider {
            name: "Gemini Web".into(),
            gemini_web: true,
            disabled: false,
            ..Default::default()
        }));
        assert!(gemini_web_active(&cfg_enabled));
        let s_enabled = sections(&cfg_enabled, &u, false);
        assert!(s_enabled.iter().any(|s| s.src == Src::GeminiWeb));

        let cfg_disabled = make_cfg(Some(crate::Provider {
            name: "Gemini Web".into(),
            gemini_web: true,
            disabled: true,
            ..Default::default()
        }));
        assert!(!gemini_web_active(&cfg_disabled));
        let s_disabled = sections(&cfg_disabled, &u, false);
        assert!(!s_disabled.iter().any(|s| s.src == Src::GeminiWeb));
    }

    #[test]
    fn dial_puts_claude_on_top_and_takes_the_whole_icon_alone() {
        let u = Usage { claude: Source { bars: parse_claude(&json!({ "limits": [
            { "kind": "session", "percent": 39, "resets_at": null }, { "kind": "weekly_all", "percent": 35, "resets_at": null } ] })), ..Default::default() }, ..Default::default() };
        let ag = parse_ag(&ag_summary(0.5, 0.9));
        let five = |d: &Option<Dial>| d.as_ref().and_then(|d| d.five.as_ref()).map(|b| b.used.round());
        let week = |d: &Option<Dial>| d.as_ref().and_then(|d| d.week.as_ref()).map(|b| b.used.round());
        let d = icon_dials(&u, &[Src::Claude, Src::Antigravity], &ag);
        let (top, bottom) = (d.first().cloned(), d.get(1).cloned());
        assert_eq!((five(&top), week(&top), five(&bottom), week(&bottom)), (Some(39.0), Some(35.0), Some(50.0), Some(10.0)), "Claude above, Antigravity below");
        let d = icon_dials(&Usage::default(), &[Src::Antigravity], &ag);
        assert_eq!((five(&d.first().cloned()), d.len()), (Some(50.0), 1), "Antigravity alone takes the whole dial");
    }

    #[test]
    fn general_splits_the_week_by_plan_and_drops_used_up_sessions() {
        // The live mix: free accounts out for the week, a Pro out for the week despite an unused 5 hours, a Pro with a
        // quarter of its 5 hours left; Claude out everywhere.
        let bar = |label: &str, used, resets, window| Bar { label: label.into(), used, resets, window, ..Default::default() };
        let acct = |e: &str, plan: &str| antigravity::Account { email: e.into(), plan: plan.into(), ..Default::default() };
        let src = |bars: Vec<Bar>| Source { bars, ..Default::default() };
        let h = 3600;
        let free = src(vec![bar("Gemini (Weekly)", 100.0, 165 * h, WEEK), bar("Claude (Weekly)", 100.0, 167 * h, WEEK)]);
        let free2 = src(vec![bar("Gemini (Weekly)", 60.0, 100 * h, WEEK), bar("Claude (Weekly)", 100.0, 167 * h, WEEK)]);
        let pro_a = src(vec![bar("Gemini (5hr)", 2.7, 2 * h, FIVE_HOURS), bar("Gemini (Weekly)", 99.96, 74 * h, WEEK), bar("Claude (5hr)", 100.0, 4 * h, FIVE_HOURS), bar("Claude (Weekly)", 100.0, 167 * h, WEEK)]);
        let pro_b = src(vec![bar("Gemini (5hr)", 75.5, 4 * h, FIVE_HOURS), bar("Gemini (Weekly)", 72.0, 150 * h, WEEK), bar("Claude (5hr)", 100.0, 4 * h, FIVE_HOURS), bar("Claude (Weekly)", 100.0, 154 * h, WEEK)]);
        let (f1, f2, a, b) = (acct("f1@x", "free-tier"), acct("f2@x", "free-tier"), acct("pa@x", "g1-pro-tier"), acct("pb@x", "g1-pro-tier"));
        let all = [(&f1, &free), (&f2, &free2), (&a, &pro_a), (&b, &pro_b)];
        let gemini = ag_bars(&all, "Gemini");
        let got: Vec<(&str, &str, f64, u64)> = gemini.iter().map(|b| (b.label.as_str(), b.part.as_str(), (b.used * 100.0).round() / 100.0, b.resets)).collect();
        assert_eq!(got, [("Session (5hr)", "", 75.5, 4 * h), ("Weekly (7 day)", "Free", 80.0, 100 * h), ("Weekly (7 day)", "Pro", 85.98, 74 * h)], "pa's week reads 100%, so its 5 hours don't count; each plan averaged, its soonest reset");
        assert_eq!(gemini[0].reset_pct, None, "only one account has an active session: no fraction");
        assert_eq!(gemini[1].reset_pct, Some(50), "1 of 2 free accounts resets first: 50% free");
        assert_eq!(gemini[2].reset_pct, Some(50), "1 of 2 pro accounts resets first: 50% free");
        let claude = ag_bars(&all, "Claude");
        assert!(claude.iter().all(|b| b.window == WEEK), "every Claude week used up: no session bar");
        let both = ag_bars(&all, "");
        assert_eq!((both[0].label.as_str(), both.last().unwrap().label.as_str()), ("Gemini · Session (5hr)", "Claude · Weekly (7 day)"));
        let one = ag_bars(&[(&b, &pro_b)], "Gemini");
        assert!(one.len() == 2 && one.iter().all(|b| b.part.is_empty()), "one account: its own two bars, not split");
        assert_eq!(rows(&gemini).iter().map(|r| r.len()).collect::<Vec<_>>(), [1, 2], "the plans share a row");
        // A turned-off account is not averaged into the "all" view, but shows when picked on its own.
        let u = Usage { antigravity: [("pa@x".to_string(), pro_a.clone()), ("pb@x".to_string(), pro_b.clone())].into(), ..Default::default() };
        let accts = [antigravity::Account { disabled: true, ..a.clone() }, b.clone()];
        let emails = |v: &str| ag_sources(&u, &accts, v, false).iter().map(|(a, _)| a.email.clone()).collect::<Vec<_>>();
        assert_eq!((emails(""), emails("pa@x")), (vec!["pb@x".to_string()], vec!["pa@x".to_string()]));

        // Claude and ChatGPT: a used-up week hides the session, and Fable shows only when asked.
        let claude_code = vec![bar("Session (5hr)", 10.0, 0, FIVE_HOURS), bar("Weekly (7 day)", 50.0, 0, WEEK), bar("Weekly Fable", 3.0, 0, WEEK)];
        assert_eq!(tidy(&claude_code, false).len(), 2);
        assert_eq!(tidy(&claude_code, true).len(), 3);
        let mut out = claude_code.clone();
        out[1].used = 100.0;
        assert_eq!(tidy(&out, true).iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["Weekly (7 day)"]);
    }

    #[test]
    fn live_counts_per_bucket_by_key_and_runs_totals() {
        let line = |t: u64, m: &str, prov: &str, n: u64| json!({ "t": t, "model": m, "provider": prov, "input": n, "output": 1 }).to_string();
        let text = [line(100, "claude-opus-5-5", "Claude", 9), line(130, "claude-opus-5-5", "Claude", 9), line(170, "gpt-6.1-sol", "ChatGPT", 99), line(3_000, "claude-opus-5-5", "Antigravity", 9)].join("\n");
        let pricing = Pricing::default();
        let calls = load_calls(&text, 120, &pricing);
        assert_eq!(calls.len(), 3, "older than `since` is left out");
        let span = (60, 60, 60); // minutes 1 to 60
        let (names, s) = live_series(&calls, span, 1, 1, false);
        assert_eq!(names, ["Claude Opus 5.5", "GPT 6.1 Sol"], "most first");
        assert_eq!((s[0][1], s[1][1], s[0][49]), (1.0, 1.0, 1.0));
        let (names, s) = live_series(&calls, span, 0, 0, false);
        assert_eq!((names.len(), s[0][1], s[0][49]), (1, 110.0, 10.0), "total tokens, in and out");
        let (names, c) = live_series(&calls, span, 2, 1, true);
        assert_eq!(names, ["Antigravity", "Claude", "Codex"]);
        assert_eq!((c[2][0], c[2][1], c[2][59], c[0][48], c[0][49]), (0.0, 1.0, 1.0, 0.0, 1.0), "cumulative: only ever rises");
        let (_names, cost) = live_series(&calls, span, 0, 2, false);
        assert!(cost[0][1] > 0.0, "cost is computed from model rates");
        assert_eq!(fmt_cost(0.0), "$0.00");
        assert_eq!(fmt_cost(1.5), "$1.50");
        assert_eq!(fmt_cost(120.0), "$120");
    }

    #[test]
    fn this_week_marks_scale_to_elapsed_days() {
        // Thursday 15:00 UTC
        let now = 1_792_681_200;
        let (wd, _, _) = local(now);
        let cur_day = ((wd + 6) % 7) as usize;
        let days = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        let (start, w, n) = range_span(2, now);
        assert_eq!((w, n), (3600, 168));
        let cur = (now.saturating_sub(start) / w).min(n as u64 - 1) as usize;
        assert!(cur > 0);
        let marks: Vec<(f32, String)> = (0..=cur_day)
            .map(|d| {
                let center = if d < cur_day { d as f32 * 24.0 + 12.0 } else { ((d * 24 + cur) as f32 / 2.0).min(cur as f32) };
                (center / cur as f32, days[d].to_string())
            })
            .collect();
        assert_eq!(marks.len(), cur_day + 1);
        assert_eq!(marks[0].1, "Mon");
        assert_eq!(marks[cur_day].1, days[cur_day]);
        assert!(marks[cur_day].0 <= 1.0);
    }

    #[test]
    fn colors_follow_use_and_waste() {
        let now = 1_000_000;
        let bar = |used, left: u64, window| Bar { label: "x".into(), used, resets: now + left, window, ..Default::default() };
        assert_eq!(bar(70.0, 60, FIVE_HOURS).level(now), Level::Ok, "green below 75%, whatever the pace");
        assert_eq!(bar(75.0, FIVE_HOURS, FIVE_HOURS).level(now), Level::Warn, "orange from 75%");
        assert_eq!(bar(99.96, 60, FIVE_HOURS).level(now), Level::Full, "red when it reads 100%");
        assert_eq!(bar(30.0, WEEK / 10, WEEK).level(now), Level::Low, "purple: 90% of the week gone, 30% used");
        assert_eq!(bar(70.0, WEEK / 10, WEEK).level(now), Level::Ok, "near enough the pace");
        assert_eq!(bar(10.0, WEEK / 10, FIVE_HOURS).level(now), Level::Ok, "weekly only");
        assert_eq!((ago(0, now), ago(now - 5, now), ago(now - 125, now)), ("never".into(), "just now".into(), "2m ago".into()));
    }

    #[test]
    fn dial_arcs_fill_from_the_left() {
        let bar = |used, window| Some(Bar { label: "x".into(), used, resets: 0, window, ..Default::default() });
        let dial = |five, week| Dial { five: bar(five, FIVE_HOURS), week: bar(week, WEEK) };
        let size = 32;
        let px = icon_pixels(size, &[dial(50.0, 30.0), dial(100.0, 20.0)], false, 0);
        let alpha = |x: u32, y: u32| px[((y * size + x) * 4 + 3) as usize];
        // On each arc's centre line: just past its left end, the top (12 o'clock), just short of its right end.
        let r = 15.5 - (32.0 * 0.13) / 2.0;
        let at = |deg: f32| {
            let a = deg.to_radians();
            ((16.0 + r * a.cos()) as u32, (16.0 - r * a.sin()) as u32)
        };
        let (l, top, rt) = (at(150.0), at(90.0), at(30.0));
        assert_eq!(alpha(l.0, l.1), 255, "50% 5hr: the left end is filled");
        assert_eq!(alpha(rt.0, rt.1), 80, "…the right end is still track");
        assert!(alpha(top.0, top.1) >= 80);
        let b = at(-30.0);
        assert_eq!(alpha(b.0, b.1), 255, "100% 5hr: the bottom arc is full");
        assert_eq!((alpha(0, 16), alpha(31, 16), alpha(0, 15), alpha(31, 15)), (0, 0, 0, 0), "a blank band across the middle");
        // The pies, halfway out: 30% of the top half from the left, 20% of the bottom one.
        let pie_at = |deg: f32| {
            let a = deg.to_radians();
            ((16.0 + 6.0 * a.cos()) as u32, (16.0 - 6.0 * a.sin()) as u32)
        };
        let (a, b) = (pie_at(160.0), pie_at(60.0));
        assert_eq!((alpha(a.0, a.1), alpha(b.0, b.1)), (255, 80), "top pie (weekly): filled near the left, track further round");
        let (a, b) = (pie_at(-155.0), pie_at(-90.0));
        assert_eq!((alpha(a.0, a.1), alpha(b.0, b.1)), (255, 80), "bottom pie (weekly) the same way");
        assert_eq!(tooltip(&Usage::default(), &[], &[]), "ccat usage");
    }

    #[test]
    fn three_sources_split_the_dial_into_sectors() {
        let bar = |used, window| Some(Bar { label: "x".into(), used, resets: 0, window, ..Default::default() });
        let dial = |five, week| Dial { five: bar(five, FIVE_HOURS), week: bar(week, WEEK) };
        let size = 32;
        let px = icon_pixels(size, &[dial(50.0, 50.0), dial(0.0, 0.0), dial(100.0, 100.0)], false, 0);
        let alpha = |x: u32, y: u32| px[((y * size + x) * 4 + 3) as usize];
        let (r, pr) = (15.5 - 32.0 * 0.13 / 2.0, 6.0);
        let at = |rad: f32, deg: f32| {
            let a = deg.to_radians();
            ((16.0 + rad * a.cos()) as u32, (16.0 - rad * a.sin()) as u32)
        };
        // Sector 0 runs clockwise from 150° (50%: filled to 90°, track after); sector 1 from 30°, empty; sector 2 from -90°, full.
        let near = |rad, deg| alpha(at(rad, deg).0, at(rad, deg).1);
        assert_eq!((near(r, 120.0), near(r, 60.0)), (255, 80), "weekly arc of the first sector: filled near its start, track near its end");
        assert_eq!((near(pr, 110.0), near(pr, 70.0)), (255, 80), "…and its pie");
        assert_eq!((near(r, -30.0), near(pr, -30.0), near(r, 0.0)), (80, 80, 80), "an empty source is all track");
        assert_eq!((near(r, -120.0), near(pr, -170.0), near(pr, 195.0)), (255, 255, 255), "a full one is solid to its end edge");
        for deg in [150.0, 30.0, -90.0] {
            assert_eq!((near(r, deg), near(pr, deg)), (0, 0), "blank band at {deg}°");
        }
    }

    #[test]
    fn sources_follow_saved_order_and_the_profile() {
        let names = |v: Vec<Src>| v.iter().map(|s| s.name()).collect::<Vec<_>>();
        assert_eq!(names(ordered(&["Antigravity".into(), "bogus".into(), "Claude".into()])), ["Antigravity", "Claude", "ChatGPT", "Ollama", "Gemini Web", "Kiro"]);
        assert_eq!(names(ordered(&[])), ["Claude", "ChatGPT", "Antigravity", "Ollama", "Gemini Web", "Kiro"]);
        let gpt = crate::Provider { name: "ChatGPT".into(), chatgpt: true, ..Default::default() };
        let ag = crate::Provider { name: "Antigravity".into(), antigravity: true, ..Default::default() };
        let mut cfg = crate::Config { providers: vec![gpt, ag], ..Default::default() };
        cfg.tiers[0].provider = "ChatGPT".into();
        cfg.tiers[1].provider = "some-endpoint".into();
        cfg.tiers[1].fallbacks = vec![crate::Fallback { provider: "Antigravity".into(), model: String::new() }];
        cfg.tiers[2].provider = "some-endpoint".into();
        cfg.tiers[3].provider = "some-endpoint".into();
        assert_eq!(uses(&cfg), [false, true, true, false, false, false], "primaries and fallbacks count; endpoints and unused official don't");
        let all = [true; 6];
        assert_eq!(names(shown(&cfg, crate::ViewMode::All, all)), ["Claude", "ChatGPT", "Antigravity", "Ollama", "Gemini Web", "Kiro"]);
        assert_eq!(names(shown(&cfg, crate::ViewMode::Follow, all)), ["ChatGPT", "Antigravity"]);
        assert_eq!(names(shown(&cfg, crate::ViewMode::Follow, [true, false, false, false, false, false])), ["Claude"], "nothing left: back to all");
        cfg.tiers[3].provider = String::new();
        assert_eq!(names(shown(&cfg, crate::ViewMode::Follow, all)), ["Claude", "ChatGPT", "Antigravity"], "official Claude counts");
    }

    #[test]
    fn analytics_counts_per_day_and_formats_like_the_console() {
        assert_eq!((fmt_tokens(950.0), fmt_tokens(405_600.0), fmt_tokens(21_900_000.0), fmt_tokens(1.6e9), fmt_tokens(4e9)), ("950".into(), "405.6k".into(), "21.9M".into(), "1.6B".into(), "4B".into()));
        assert_eq!((pretty_model("claude-opus-5-5"), pretty_model("claude-haiku-4-5-20251001"), pretty_model("gpt-6-astra"), pretty_model("gemini-3.8-flash-tiered")), ("Claude Opus 5.5".into(), "Claude Haiku 4.5".into(), "GPT 6 Astra".into(), "Gemini 3.8 Flash".into()));
        assert_eq!(pretty_model("claude-opus-4-6-thinking"), "Claude Opus 4.6");
        assert_eq!(pretty_model("claude-3-7-sonnet-thinking"), "Claude 3.7 Sonnet");
        assert_eq!(pretty_model("gpt-5-high"), "GPT 5");
        assert_eq!(pretty_model("deepseek-r1-free"), "DeepSeek R1");
        assert_eq!(pretty_model("deepseek-r1:free"), "DeepSeek R1");
        assert_eq!(civil_from_days(civil_days(2026, 10, 4)), (2026, 10, 4));
        assert_eq!(day_label(civil_days(2026, 10, 4)), "Oct 4");
        let t = 1_792_400_000u64;
        let today = local_day(t);
        let line = |dt: u64, model: &str, provider: &str, i: u64, o: u64| json!({ "t": t - dt, "tier": "opus", "provider": provider, "model": model, "input": i, "output": o, "cache_read": 1000, "cache_write": 0 }).to_string();
        let text = [line(0, "claude-opus-5-5", "Claude", 10, 5), line(0, "gemini-x", "Antigravity", 1, 1), line(86_400, "claude-opus-5-5", "Claude", 0, 100), line(40 * 86_400, "old", "Claude", 9, 9), "garbage".into()].join("\n");
        let st = load_stats(&text, true, today, DAYS, None);
        assert_eq!(st.keys.iter().map(|k| (k.0.as_str(), k.1, k.2)).collect::<Vec<_>>(), [("Claude Opus 5.5", 2010, 105), ("Gemini X", 1001, 1)], "cache reads count as input; a 40-day-old line is out");
        assert_eq!(st.cells[&(DAYS - 1, 0)], 1015, "today's Opus: in + out");
        let by_provider = load_stats(&text, false, today, DAYS, None);
        assert_eq!(by_provider.keys[0].0, "Claude");
        let ag = load_stats(&text, true, today, DAYS, Some("Antigravity"));
        let week = load_stats(&text, true, today, 7, None);
        assert_eq!((week.days, week.keys.len()), (7, 2), "7 days: the 40-day-old line is out, yesterday and today stay");
        let wide = load_stats(&format!("{text}
{}", line(60 * 86_400, "older", "Claude", 3, 3)), true, today, 90, None);
        assert_eq!(wide.keys.len(), 4, "90 days reaches the 40-day-old line and the 60-day-old one");
        assert_eq!(wide.cells[&(89, 0)], 1015, "today is the last day of any range");
        assert_eq!(ag.keys.iter().map(|k| k.0.as_str()).collect::<Vec<_>>(), ["Gemini X"], "a provider page counts only its own records");
    }

    #[test]
    fn analytics_edge_data_does_not_panic() {
        let today = local_day(1_792_400_000);
        // Empty file, garbage only, a record from the future (today before the first record), a corrupt huge time.
        for text in ["", "garbage\n\n{}", r#"{"t":9999999999,"provider":"X","model":"m","input":1}"#, r#"{"t":18446744073709551615,"model":"m"}"#] {
            for days in [1, 7, DAYS] {
                let st = load_stats(text, true, today, days, None);
                assert!(st.keys.is_empty() && st.days == days, "{text}");
            }
        }
        let one = r#"{"t":1792400000,"provider":"Claude","model":"claude-opus-5-5","input":3,"output":4}"#;
        let st = load_stats(one, true, today, DAYS, None);
        assert_eq!((st.keys.len(), st.cells[&(DAYS - 1, 0)]), (1, 7), "one record is today's last bar");
        let (names, series) = live_series(&[], range_span(1, 1_792_400_000), 1, 0, true);
        assert!(names.is_empty() && series.is_empty());
        assert!(load_calls("", 0, &Pricing::default()).is_empty());
        let calls = load_calls(&format!("{one}\n{{}}"), 0, &Pricing::default());
        for r in 0..3 {
            let (n, s) = live_series(&calls, range_span(r, 1_792_400_000), 2, 2, true);
            assert!(s.iter().all(|x| x.len() == range_span(r, 1_792_400_000).2), "{n:?}");
        }
    }

    #[test]
    fn popup_focus_loss_closes_only_after_the_grace() {
        let t0 = std::time::Instant::now();
        let later = t0 + FOCUS_GRACE;
        assert!(should_close(false, None, t0, t0, true), "Esc always closes, even inside the grace");
        assert!(should_close(true, Some(false), t0, t0, false), "a click elsewhere closes once the grace is over");
        assert!(!should_close(true, Some(false), later, t0, false), "a focus loss inside the grace is ignored");
        assert!(should_close(true, Some(false), later, later, false), "...and counts again when it ends");
        assert!(!should_close(false, Some(false), t0, later, false), "never focused yet: not a click-away");
        assert!(!should_close(true, Some(true), t0, later, false) && !should_close(true, None, t0, later, false));
    }

    #[test]
    fn kiro_icon_dials_and_big_pie() {
        let monthly = Bar { label: "Monthly:".into(), used: 40.0, resets: 1000, window: 30 * 86_400, part: "20/50 credits".into(), expires: false, ..Default::default() };
        let bonus = Bar { label: "kiroween-26".into(), used: 60.0, resets: 2000, window: 30 * 86_400, part: "60/100 credits".into(), expires: true, ..Default::default() };
        let u_both = Usage { kiro: Source { bars: vec![monthly.clone(), bonus.clone()], ..Default::default() }, ..Default::default() };
        let dials_both = icon_dials(&u_both, &[Src::Kiro], &[]);
        assert_eq!(dials_both.len(), 1);
        assert_eq!(dials_both[0].week.as_ref().unwrap().label, "Monthly:");
        assert_eq!(dials_both[0].five.as_ref().unwrap().label, "kiroween-26");

        let u_monthly = Usage { kiro: Source { bars: vec![monthly.clone()], ..Default::default() }, ..Default::default() };
        let dials_monthly = icon_dials(&u_monthly, &[Src::Kiro], &[]);
        assert_eq!(dials_monthly.len(), 1);
        assert_eq!(dials_monthly[0].week.as_ref().unwrap().label, "Monthly:");
        assert!(dials_monthly[0].five.is_none(), "no bonus means no five/ring");

        // Verify big pie fills out to outer radius when five is None
        let size = 32;
        let px_big = icon_pixels(size, &[dials_monthly[0].clone()], false, 0);
        let alpha_big = |x: u32, y: u32| px_big[((y * size + x) * 4 + 3) as usize];
        let px_ring = icon_pixels(size, &[dials_both[0].clone()], false, 0);
        let alpha_ring = |x: u32, y: u32| px_ring[((y * size + x) * 4 + 3) as usize];
        assert!(alpha_big(16, 2) > 0, "big pie covers top near outer edge");
        assert!(alpha_ring(16, 2) > 0, "outer ring also covers top near outer edge");

        // Tooltip checks
        assert_eq!(tooltip(&u_both, &[Src::Kiro], &[]), "ccat usage\nKiro Monthly 40% · Kiroween 26 60%");
        assert_eq!(tooltip(&u_monthly, &[Src::Kiro], &[]), "ccat usage\nKiro Monthly 40%");

        // Stripping of old "Bonus · " labels and name enhancement
        let old_bonus = Bar { label: "Bonus · summer".into(), used: 10.0, resets: 1000, window: 30 * 86_400, part: "10/100 credits".into(), expires: true, ..Default::default() };
        let u_old = Usage { kiro: Source { bars: vec![old_bonus], ..Default::default() }, ..Default::default() };
        assert_eq!(tooltip(&u_old, &[Src::Kiro], &[]), "ccat usage\nKiro Summer 10%");
        assert_eq!(limit_name("Bonus · special-pack"), "Special Pack");

        // Format expired
        assert_eq!(format_expired("Resets in 53 days (07:00)"), "Expired in 53 days (07:00)");
        assert_eq!(format_expired("Resets on 30/10 (10:00)"), "Expired in 30/10 (10:00)");

        // Effective plan derives Pro Max* from 4000 credits
        let kiro_4000 = Bar { label: "Bonus · kiroween-26".into(), used: 17.0, resets: 1000, window: 30 * 86_400, part: "680.3 / 4000".into(), expires: false, ..Default::default() };
        assert_eq!(kiro_effective_plan("Kiro Free", &[kiro_4000]), "Pro Max*");

        // Split check: Kiro bars are single rows (not split columns)
        assert!(!is_split(&[monthly]), "monthly credit bar is not split");
        assert!(!is_split(&[bonus]), "bonus credit bar is not split");
    }

    #[test]
    fn antigravity_argon_bucket_is_parsed_and_displayed_separately_from_gemini() {
        let summary = json!({ "groups": [
            { "displayName": "Gemini Models", "buckets": [
                { "bucketId": "gemini-weekly", "remainingFraction": 0.46, "resetTime": "2026-11-28T08:49:32Z", "window": "weekly" },
                { "bucketId": "gemini-5h", "remainingFraction": 0.96, "resetTime": "2026-11-23T07:53:54Z", "window": "5h" } ] },
            { "displayName": "Claude and GPT models", "buckets": [
                { "bucketId": "3p-weekly", "remainingFraction": 0, "resetTime": "2026-11-28T07:40:56Z", "window": "weekly" },
                { "bucketId": "3p-5h", "remainingFraction": 0.38, "resetTime": "2026-11-23T07:14:13Z", "window": "5h", "disabled": true } ] },
            { "displayName": "Gemini 4 Argon", "buckets": [
                { "bucketId": "gemini-argon-wtu-weekly", "remainingFraction": 0, "resetTime": "2026-11-28T12:19:37Z", "window": "weekly" } ] }
        ] });
        let parsed = parse_ag(&summary);
        let labels: Vec<&str> = parsed.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Gemini (5hr)", "Gemini (Weekly)", "Argon (Weekly)", "Claude (5hr)", "Claude (Weekly)"]);
        assert!((parsed[1].used - 54.0).abs() < 0.01);
        assert!((parsed[2].used - 100.0).abs() < 0.01);

        let acct = antigravity::Account { email: "pro@x".into(), plan: "g1-pro-tier".into(), ..Default::default() };
        let src = Source { bars: parsed, ..Default::default() };

        let all = ag_bars(&[(&acct, &src)], "");
        assert_eq!(
            all.iter().map(|b| (b.label.as_str(), b.used.round())).collect::<Vec<_>>(),
            [
                ("Gemini · Session (5hr)", 4.0),
                ("Gemini · Weekly (7 day)", 54.0),
                ("Argon · Weekly (7 day)", 100.0),
                ("Claude · Weekly (7 day)", 100.0),
            ]
        );
        assert_eq!(limit_name("Argon · Weekly (7 day)"), "Argon");
        assert!(!is_bonus_bar(&all[2]));

        let gemini_only = ag_bars(&[(&acct, &src)], "Gemini");
        assert_eq!(
            gemini_only.iter().map(|b| (b.label.as_str(), b.used.round())).collect::<Vec<_>>(),
            [("Session (5hr)", 4.0), ("Weekly (7 day)", 54.0)]
        );

        let argon_only = ag_bars(&[(&acct, &src)], "Argon");
        assert_eq!(
            argon_only.iter().map(|b| (b.label.as_str(), b.used.round())).collect::<Vec<_>>(),
            [("Weekly (7 day)", 100.0)]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_macos_tray_lock() {
        assert!(!macos::tray_running());
        let lock = macos::claim();
        assert!(lock.is_some());
        assert!(macos::tray_running());
        drop(lock);
        assert!(!macos::tray_running());
    }
}
