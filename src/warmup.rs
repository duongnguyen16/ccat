//! Automatic 5-hour quota window scheduler (`warmup`).
//! Sends a minimal 1-token request at scheduled times to start 5-hour quota clocks ahead of peak coding hours
//! so windows reset mid-session instead of wasting capacity, with multi-account wave/stagger coordination.

use crate::common::log;
use crate::providers::{antigravity, chatgpt, claude};
use crate::usage::{self, Bar, Call, Usage, FIVE_HOURS, WEEK};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::Duration,
};

/// Multi-account 5-hour trigger strategy when a provider has 2+ eligible accounts.
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MultiAccountMode {
    /// Start all eligible accounts together at each scheduled slot (with ~3s spacing between calls).
    /// Maximizes total daily 5h windows (4x per account) and resets every used account cleanly at slot + 5h.
    #[default]
    AllAtOnce,
    /// Split accounts into 2 waves: Wave 1 at slot + 0m, Wave 2 at slot + 60m.
    /// Keeps 4 windows/day per account while staggering resets by 1h so heavy swarms never hit a simultaneous wall.
    TwoWaves,
    /// Spread accounts evenly across the 5-hour window (`i * 300 / n` minutes).
    /// Smooth rolling resets every `300 / n` minutes for continuous 24/7 workloads.
    Staggered,
}

impl MultiAccountMode {
    pub const OPTIONS: [(&'static str, MultiAccountMode); 3] = [
        ("All at once (Recommended)", MultiAccountMode::AllAtOnce),
        ("Two waves (+1h offset)", MultiAccountMode::TwoWaves),
        ("Rolling stagger (5h / N)", MultiAccountMode::Staggered),
    ];
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Keep tray running & register OS login startup so schedules fire even before opening a terminal.
    pub run_at_startup: bool,
    /// Minutes since local midnight (0..1440), sorted, e.g. [420, 720, 1020, 1320] = 07:00, 12:00, 17:00, 22:00.
    pub slots_mins: Vec<u16>,
    /// Active days of week, indexed by `local(t).0`: 0 = Sun, 1 = Mon, ..., 6 = Sat.
    pub days: [bool; 7],
    /// Maximum minutes after a scheduled slot to catch up if the machine was asleep or previous window just finished.
    pub catchup_mins: u16,
    pub multi_account: MultiAccountMode,
    /// Provider / bucket switches.
    pub claude: bool,
    pub chatgpt: bool,
    pub ag_gemini: bool,
    pub ag_claude: bool,
    pub ag_argon: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            run_at_startup: true,
            // Default aligned to 10:00–02:00 coding: starts at 07:00 -> resets 12:00, 17:00, 22:00, 03:00.
            slots_mins: vec![7 * 60, 12 * 60, 17 * 60, 22 * 60],
            days: [true; 7],
            catchup_mins: 120,
            multi_account: MultiAccountMode::AllAtOnce,
            claude: true,
            chatgpt: true,
            ag_gemini: true,
            ag_claude: true,
            ag_argon: true,
        }
    }
}

impl Settings {
    pub fn normalized_slots(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.slots_mins.iter().copied().filter(|&m| m < 1440).collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TargetState {
    pub last_slot: String,
    pub last_ok_at: u64,
    pub expected_reset: u64,
    pub last_err: String,
    pub last_err_at: u64,
    pub err_slot: String,
    pub err_count: u8,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct WarmupState {
    pub targets: HashMap<String, TargetState>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TargetKind {
    Claude,
    ChatGpt { key: String, codex_key: String, email: String, model: String, legacy: bool },
    Antigravity { email: String, family: &'static str, model: String, legacy: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub id: String,
    pub label: String,
    pub account_idx: usize,
    pub account_count: usize,
    pub kind: TargetKind,
}

fn state_path() -> PathBuf {
    crate::config_path().with_file_name("warmup.json")
}

pub fn load_state() -> WarmupState {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(st: &WarmupState) {
    if cfg!(test) {
        return;
    }
    let p = state_path();
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(json) = serde_json::to_string_pretty(st) {
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

/// Parses `"HH:MM"` or `"H:MM"` into minutes from midnight (`0..1440`).
pub fn parse_hhmm(s: &str) -> Option<u16> {
    let s = s.trim();
    let (h, m) = s.split_once(':')?;
    let h: u16 = h.trim().parse().ok()?;
    let m: u16 = m.trim().parse().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub fn fmt_hhmm(mins: u16) -> String {
    let mins = mins % 1440;
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

/// Builds a 4-slot `+5h` daytime/evening chain starting from `first_mins` (wrapping only while < 24h and >= 4h before `first_mins` next day).
pub fn chain_five_hour_slots(first_mins: u16) -> Vec<u16> {
    let start = first_mins % 1440;
    let mut out = vec![start];
    for step in 1..4u16 {
        let next = start + step * 300;
        if next < 1440 {
            out.push(next);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// True when a 5-hour quota window is already ticking on the backend or in our local warm-up record.
///
/// Provider quirks accounted for:
/// - Claude returns `resets == 0` when unstarted, and locks `resets = start + 5h` on first request (even when `<0.5%` rounds `used` to `0.0`).
/// - Antigravity and ChatGPT `wham/usage` return a floating `resets ≈ server_now + 5h` (`>= fetched + 5h - 90s`) with `used == 0.0` when unstarted.
pub fn is_five_hour_active(bars: &[Bar], fetched: u64, state: Option<&TargetState>, now: u64) -> bool {
    if state.is_some_and(|s| s.expected_reset > now + 30) {
        return true;
    }
    bars.iter()
        .filter(|b| b.window == FIVE_HOURS && !b.disabled && b.resets > now)
        .any(|b| {
            if b.used > 0.0 {
                true
            } else if fetched > 0 {
                // Locked earlier than a fresh floating `fetched + 5h` timestamp.
                b.resets + 90 < fetched.saturating_add(FIVE_HOURS)
            } else {
                false
            }
        })
}

/// Per-account offset (in minutes) added to each scheduled base slot.
pub fn account_offset_mins(mode: MultiAccountMode, idx: usize, total: usize) -> u16 {
    if total <= 1 {
        return 0;
    }
    let idx = idx.min(total - 1);
    match mode {
        MultiAccountMode::AllAtOnce => 0,
        MultiAccountMode::TwoWaves => {
            let first_wave = total.div_ceil(2);
            if idx < first_wave { 0 } else { 60 }
        }
        MultiAccountMode::Staggered => ((idx as u32 * 300) / total as u32) as u16,
    }
}

/// Returns `Some(slot_id)` (`"YYYY-MM-DD@MMMM"`) when `now` falls inside an un-triggered scheduled slot's
/// catch-up window for the given `offset_mins`, respecting weekday filters and error backoff.
pub fn due_slot(
    cfg: &Settings,
    offset_mins: u16,
    state: Option<&TargetState>,
    now: u64,
) -> Option<String> {
    if !cfg.enabled {
        return None;
    }
    let slots = cfg.normalized_slots();
    if slots.is_empty() {
        return None;
    }
    let (wd_today, h, m) = usage::local(now);
    let sec_into_day = u64::from(h) * 3600 + u64::from(m) * 60 + (now % 60);
    let today_midnight = now.saturating_sub(sec_into_day);
    let today_day = usage::local_day(now);
    let catchup_secs = u64::from(cfg.catchup_mins.clamp(5, 285)) * 60;

    // Build all candidate `(trigger_ts, next_trigger_ts, base_day_num, base_weekday, base_slot)` across yesterday, today, tomorrow.
    let mut events: Vec<(u64, i64, u16, u16)> = Vec::with_capacity(slots.len() * 3);
    for delta_days in [-1i64, 0, 1] {
        let day_num = today_day + delta_days;
        let wd = ((i64::from(wd_today) + delta_days).rem_euclid(7)) as u16;
        let midnight = if delta_days < 0 {
            today_midnight.saturating_sub(86_400)
        } else {
            today_midnight + (delta_days as u64) * 86_400
        };
        for &slot in &slots {
            let trig = midnight + u64::from(slot) * 60 + u64::from(offset_mins) * 60;
            events.push((trig, day_num, wd, slot));
        }
    }
    events.sort_by_key(|e| e.0);

    // Find the latest event whose `trig <= now`.
    let pos = events.iter().rposition(|e| e.0 <= now)?;
    let (trig, day_num, wd, slot) = events[pos];
    if !cfg.days.get(wd as usize).copied().unwrap_or(true) {
        return None;
    }
    // Never fire inside the last 15 minutes before the next scheduled event.
    let max_until = match events.get(pos + 1) {
        Some(&(next_trig, ..)) => (trig + catchup_secs).min(next_trig.saturating_sub(15 * 60)),
        None => trig + catchup_secs,
    };
    if now > max_until {
        return None;
    }
    let (y, mo, d) = usage::civil_from_days(day_num);
    let slot_id = format!("{y:04}-{mo:02}-{d:02}@{slot:04}");
    if let Some(st) = state {
        if st.last_slot == slot_id {
            return None;
        }
        if st.err_slot == slot_id {
            if st.err_count >= 2 || now < st.last_err_at.saturating_add(600) {
                return None;
            }
        }
    }
    Some(slot_id)
}

/// Next unix timestamp at which a base slot in `cfg` will fire (`offset_mins = 0`), for display in Settings.
pub fn next_scheduled_time(cfg: &Settings, now: u64) -> Option<u64> {
    let slots = cfg.normalized_slots();
    if slots.is_empty() || cfg.days.iter().all(|&d| !d) {
        return None;
    }
    let (wd_today, h, m) = usage::local(now);
    let sec_into_day = u64::from(h) * 3600 + u64::from(m) * 60 + (now % 60);
    let today_midnight = now.saturating_sub(sec_into_day);
    for delta_days in 0..8u64 {
        let wd = ((u64::from(wd_today) + delta_days) % 7) as usize;
        if !cfg.days[wd] {
            continue;
        }
        let midnight = today_midnight + delta_days * 86_400;
        for &slot in &slots {
            let trig = midnight + u64::from(slot) * 60;
            if trig > now {
                return Some(trig);
            }
        }
    }
    None
}

/// Analyses up to the last 30 days of `tokens.jsonl` calls to recommend optimal 5-hour start slots.
///
/// Strategy:
/// 1. Measure local-time activity across 48 half-hour buckets (combining distinct active days + log-scaled tokens).
/// 2. Identify the 6-hour sleep valley (lowest continuous activity) to find when the user's coding day begins and ends.
/// 3. Pre-warm the first 5-hour window ~3 hours before morning coding begins so Window 1 resets right after the first
///    coding burst, then chain `+5h` windows across all active coding blocks while leaving the sleep valley quiet.
pub fn recommend_slots_from_calls(calls: &[Call], now: u64) -> (Vec<u16>, String) {
    let since = now.saturating_sub(30 * 86_400);
    let mut bucket_score = [0.0f64; 48];
    let mut total_used = 0usize;
    for c in calls.iter().filter(|c| c.t >= since && c.t <= now + 3600) {
        let (_, h, m) = usage::local(c.t);
        let b = ((h as usize) * 2 + usize::from(m >= 30)).min(47);
        let tok = (c.input + c.output + c.cache_read + c.cache_write).max(1) as f64;
        bucket_score[b] += 1.0 + tok.ln_1p() * 0.15;
        total_used += 1;
    }
    if total_used < 8 {
        let def = vec![7 * 60, 12 * 60, 17 * 60, 22 * 60];
        return (def, "Not enough recent history yet — using default 07:00, 12:00, 17:00, 22:00 schedule.".into());
    }

    // Find the quietest 6-hour (12 half-hour) sleep block.
    let mut best_sleep_start = 8usize; // default 04:00
    let mut min_sleep_sum = f64::INFINITY;
    for start in 0..48 {
        let sum: f64 = (0..12).map(|k| bucket_score[(start + k) % 48]).sum();
        if sum < min_sleep_sum {
            min_sleep_sum = sum;
            best_sleep_start = start;
        }
    }
    let wake_bucket = (best_sleep_start + 12) % 48;
    let total_score: f64 = bucket_score.iter().sum();
    let avg = total_score / 48.0;

    // Find first genuinely active half-hour at or after `wake_bucket`.
    let first_active = (0..36)
        .map(|off| (wake_bucket + off) % 48)
        .find(|&b| bucket_score[b] >= avg * 0.45)
        .unwrap_or(20); // 10:00 fallback

    // Find last genuinely active half-hour before sleep starts.
    let last_active = (1..=36)
        .rev()
        .map(| len| (first_active + len) % 48)
        .find(|&b| bucket_score[b] >= avg * 0.40)
        .unwrap_or((first_active + 28) % 48);

    let active_span_half_hours = ((last_active + 48 - first_active) % 48) + 1;
    // Pre-warm 3 hours (6 half-hours) before `first_active`, rounded to whole hours when close.
    let mut anchor = (first_active + 48 - 6) % 48;
    // Prefer clean hour boundaries (:00) by checking `[anchor & !1, (anchor + 1) & !1]` and picking higher reset value.
    let candidates = [anchor & !1, ((anchor + 1) & !1) % 48, anchor];
    let n_windows = if active_span_half_hours >= 24 {
        4usize
    } else if active_span_half_hours >= 14 {
        3
    } else {
        2
    };

    let score_anchor = |a: usize| -> f64 {
        let mut s = 0.0;
        for w in 0..n_windows {
            let win_start = (a + w * 10) % 48;
            let win_sum: f64 = (0..10).map(|k| bucket_score[(win_start + k) % 48]).sum();
            // Reward windows that capture real coding load, and reward resets landing just before heavy coding hours.
            let after_reset: f64 = (0..4).map(|k| bucket_score[(win_start + 10 + k) % 48]).sum();
            if win_sum > 0.0 {
                s += win_sum.sqrt() * 2.0 + after_reset * 0.35;
            }
        }
        s
    };
    anchor = candidates
        .into_iter()
        .max_by(|&a, &b| score_anchor(a).total_cmp(&score_anchor(b)))
        .unwrap_or(anchor & !1);

    let mut slots: Vec<u16> = (0..n_windows)
        .map(|w| (((anchor + w * 10) % 48) * 30) as u16)
        .collect();
    slots.sort_unstable();
    slots.dedup();

    let start_str = fmt_hhmm((first_active * 30) as u16);
    let end_str = fmt_hhmm((((last_active + 1) % 48) * 30) as u16);
    let list_str = slots.iter().map(|&m| fmt_hhmm(m)).collect::<Vec<_>>().join(", ");
    let resets_str = slots.iter().map(|&m| fmt_hhmm((m + 300) % 1440)).collect::<Vec<_>>().join(", ");
    let summary = format!(
        "Active coding {}–{} ({} calls analysed) → start at {} so 5h quotas reset at {}.",
        start_str, end_str, total_used, list_str, resets_str
    );
    (slots, summary)
}

fn pick_lightest_ag_model(acc: &antigravity::Account, provider_models: &[String], family: &'static str) -> Option<String> {
    let preferred: &[&str] = match family {
        "gemini" => &[
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite",
            "gemini-3-flash",
            "gemini-3.5-flash-low",
            "gemini-3.8-flash-minimal",
            "gemini-3.8-flash-low",
            "gemini-4-hydrogen-sonar",
            "gemini-4-hydrogen-low",
        ],
        "argon" => &[
            "gemini-4-argon-low",
            "gemini-4-argon-medium",
            "gemini-4-argon",
        ],
        "claude" => &[
            "gpt-oss-120b-medium",
            "claude-sonnet-4-6",
            "claude-haiku-4-5-20251001",
        ],
        _ => &[],
    };
    for &cand in preferred {
        if acc.has_models() {
            if acc.offers(cand) {
                return Some(cand.to_string());
            }
        } else if !acc.model_disabled(cand) && provider_models.iter().any(|m| m == cand) {
            return Some(cand.to_string());
        }
    }
    let pool: &[String] = if acc.has_models() { &acc.models } else { provider_models };
    pool.iter()
        .filter(|m| !crate::common::is_disabled_model(m) && !acc.model_disabled(m) && antigravity::quota_family(m) == family)
        .min_by_key(|m| {
            let low = m.to_ascii_lowercase();
            let rank = if low.contains("lite") {
                0
            } else if low.contains("flash") || low.contains("haiku") || low.contains("oss") {
                1
            } else if low.contains("low") || low.contains("sonar") {
                2
            } else if low.contains("sonnet") || low.contains("medium") {
                3
            } else {
                4
            };
            (rank, m.len())
        })
        .cloned()
        .or_else(|| {
            // Unscanned paid account fallback when provider_models hasn't been fetched yet.
            (!acc.has_models()).then(|| match family {
                "gemini" => "gemini-3.5-flash-lite".to_string(),
                "claude" => "claude-sonnet-4-6".to_string(),
                _ => String::new(),
            }).filter(|s| !s.is_empty() && !acc.model_disabled(s))
        })
}

fn pick_lightest_gpt_model(p: &crate::Provider) -> String {
    for cand in ["gpt-5-codex-mini", "gpt-5-mini", "gpt-5.1-codex-mini", "o4-mini"] {
        if p.models.iter().any(|m| m == cand) {
            return cand.to_string();
        }
    }
    p.models.first().cloned().unwrap_or_else(|| "gpt-5".to_string())
}

fn week_exhausted(bars: &[Bar], prefix: Option<&str>, now: u64) -> bool {
    bars.iter().any(|b| {
        b.window == WEEK
            && b.out()
            && (b.resets == 0 || b.resets > now)
            && prefix.is_none_or(|p| b.label.starts_with(p))
    })
}

fn bucket_disabled(bars: &[Bar], prefix: &str) -> bool {
    bars.iter()
        .any(|b| b.window == FIVE_HOURS && b.label.starts_with(prefix) && b.disabled)
}

/// Enumerates all currently eligible 5-hour warm-up targets across Claude, ChatGPT/Codex, and Antigravity.
pub(crate) fn collect_targets(cfg: &crate::Config, usage: &Usage, now: u64) -> Vec<Target> {
    let w = &cfg.warmup;
    let mut out = Vec::new();

    // 1. Official Claude Code
    if w.claude && !cfg.claude_off && claude::claude_set_up() && !week_exhausted(&usage.claude.bars, None, now) {
        out.push(Target {
            id: "claude".into(),
            label: "Claude · Session (5hr)".into(),
            account_idx: 0,
            account_count: 1,
            kind: TargetKind::Claude,
        });
    }

    // 2. ChatGPT / Codex accounts
    if w.chatgpt {
        if let Some(p) = cfg.providers.iter().find(|p| p.chatgpt && !p.disabled) {
            let model = pick_lightest_gpt_model(p);
            let eligible: Vec<&chatgpt::ChatgptAccount> = p
                .chatgpt_accounts
                .iter()
                .filter(|a| {
                    if !a.usable() || (!cfg!(test) && chatgpt::account_needs_signin(a)) {
                        return false;
                    }
                    if let Some(eu) = usage.chatgpt_accounts.get(&a.key) {
                        if week_exhausted(&eu.source.bars, None, now) {
                            return false;
                        }
                    }
                    true
                })
                .collect();
            let n = eligible.len();
            for (idx, a) in eligible.into_iter().enumerate() {
                out.push(Target {
                    id: format!("chatgpt:{}", a.key),
                    label: format!("Codex · {}", a.display_email()),
                    account_idx: idx,
                    account_count: n,
                    kind: TargetKind::ChatGpt {
                        key: a.key.clone(),
                        codex_key: a.eff_codex_key().to_string(),
                        email: a.email.clone(),
                        model: model.clone(),
                        legacy: a.prefers_codex(),
                    },
                });
            }
        }
    }

    // 3. Antigravity paid accounts, per enabled 5-hour quota family
    if w.ag_gemini || w.ag_claude || w.ag_argon {
        if let Some(p) = cfg.providers.iter().find(|p| p.antigravity && !p.disabled) {
            let flags = if cfg!(test) { HashMap::new() } else { antigravity::load_flags() };
            let paid_accounts: Vec<&antigravity::Account> = p
                .accounts
                .iter()
                .filter(|a| {
                    if a.disabled || flags.get(&a.email).is_some_and(antigravity::Flag::unusable) {
                        return false;
                    }
                    let has_5h_bar = usage
                        .antigravity
                        .get(&a.email)
                        .is_some_and(|s| s.bars.iter().any(|b| b.window == FIVE_HOURS));
                    antigravity::rank(&a.plan) >= 2 || has_5h_bar
                })
                .collect();
            let total_paid = paid_accounts.len();

            for (acc_idx, acc) in paid_accounts.into_iter().enumerate() {
                let alias = acc.email.split('@').next().unwrap_or(&acc.email);
                let bars = usage.antigravity.get(&acc.email).map_or(&[][..], |s| s.bars.as_slice());
                let has_argon_bar = bars.iter().any(|b| b.label.starts_with("Argon") && b.window == FIVE_HOURS);

                for (enabled, fam, prefix, title) in [
                    (w.ag_gemini, "gemini", "Gemini", "Gemini"),
                    (w.ag_claude, "claude", "Claude", "Claude & GPT"),
                    (w.ag_argon, "argon", "Argon", "Argon"),
                ] {
                    if !enabled {
                        continue;
                    }
                    // Argon only applies on accounts that actually expose an Argon model or Argon 5h bucket.
                    if fam == "argon" && !has_argon_bar && !acc.models.iter().any(|m| antigravity::quota_family(m) == "argon") {
                        continue;
                    }
                    if week_exhausted(bars, Some(prefix), now) || bucket_disabled(bars, prefix) {
                        continue;
                    }
                    let Some(model) = pick_lightest_ag_model(acc, &p.models, fam) else {
                        continue;
                    };
                    out.push(Target {
                        id: format!("ag:{}:{fam}", acc.email),
                        label: format!("Antigravity · {alias} ({title})"),
                        account_idx: acc_idx,
                        account_count: total_paid,
                        kind: TargetKind::Antigravity {
                            email: acc.email.clone(),
                            family: fam,
                            model,
                            legacy: p.ag_legacy,
                        },
                    });
                }
            }
        }
    }

    out
}

/// Checks whether a specific `Target`'s 5-hour window is already active according to `usage` (or per-account Codex wham).
pub(crate) fn target_active(t: &Target, usage: &Usage, st: Option<&TargetState>, now: u64, live_gpt: bool) -> bool {
    match &t.kind {
        TargetKind::Claude => is_five_hour_active(&usage.claude.bars, usage.claude.fetched, st, now),
        TargetKind::Antigravity { email, family, .. } => {
            let prefix = match *family {
                "gemini" => "Gemini",
                "argon" => "Argon",
                _ => "Claude",
            };
            let Some(src) = usage.antigravity.get(email) else {
                return is_five_hour_active(&[], 0, st, now);
            };
            let filtered: Vec<Bar> = src.bars.iter().filter(|b| b.label.starts_with(prefix)).cloned().collect();
            is_five_hour_active(&filtered, src.fetched, st, now)
        }
        TargetKind::ChatGpt { key, codex_key, email, .. } => {
            if st.is_some_and(|s| s.expected_reset > now + 30) {
                return true;
            }
            if live_gpt && !codex_key.is_empty() {
                let acc = chatgpt::ChatgptAccount {
                    key: key.clone(),
                    email: email.clone(),
                    codex_key: codex_key.clone(),
                    route: chatgpt::CODEX.into(),
                    ..Default::default()
                };
                if let Some((fetched, bars)) = chatgpt::fetch_account_wham(&acc) {
                    return is_five_hour_active(&bars, fetched, st, now);
                }
            }
            if let Some(eu) = usage.chatgpt_accounts.get(key) {
                return is_five_hour_active(&eu.source.bars, eu.source.fetched, st, now);
            }
            if t.account_count == 1 {
                return is_five_hour_active(&usage.chatgpt.bars, usage.chatgpt.fetched, st, now);
            }
            false
        }
    }
}

fn execute_target(cfg: &crate::Config, t: &Target) -> Result<(), String> {
    match &t.kind {
        TargetKind::Claude => claude::ping_claude(),
        TargetKind::ChatGpt { key, codex_key, email, model, legacy } => {
            let acc = cfg
                .providers
                .iter()
                .filter(|p| p.chatgpt)
                .flat_map(|p| &p.chatgpt_accounts)
                .find(|a| a.key == *key)
                .cloned()
                .unwrap_or(chatgpt::ChatgptAccount {
                    key: key.clone(),
                    codex_key: codex_key.clone(),
                    email: email.clone(),
                    granted: true,
                    ..Default::default()
                });
            chatgpt::ping_account(&acc, model, *legacy)
        }
        TargetKind::Antigravity { email, model, legacy, .. } => {
            let acc = cfg
                .providers
                .iter()
                .filter(|p| p.antigravity)
                .flat_map(|p| &p.accounts)
                .find(|a| a.email == *email)
                .ok_or_else(|| format!("Antigravity account {email} not found"))?;
            antigravity::ping_account(acc, model, *legacy)
        }
    }
}

static RUNNING: AtomicBool = AtomicBool::new(false);

pub fn is_running_now() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

/// Evaluates all eligible targets once.
/// - `force_manual == false`: runs scheduled due slots only.
/// - `force_manual == true`: immediately starts any unstarted 5h window across all selected providers/accounts!
pub fn run_once(force_manual: bool) -> Vec<(String, Result<String, String>)> {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return vec![("Scheduler".into(), Err("A warm-up run is already in progress.".into()))];
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    let _guard = Guard;

    let cfg = usage::read_config();
    if !force_manual && !cfg.warmup.enabled {
        return Vec::new();
    }
    let mut state = load_state();
    let now0 = usage::now();

    // Quick pre-check before refreshing network usage on background ticks: is ANY target potentially due?
    if !force_manual {
        let preview_usage = usage::load_usage();
        let preview_targets = collect_targets(&cfg, &preview_usage, now0);
        let any_due = preview_targets.iter().any(|t| {
            let off = account_offset_mins(cfg.warmup.multi_account, t.account_idx, t.account_count);
            due_slot(&cfg.warmup, off, state.targets.get(&t.id), now0).is_some()
        });
        if !any_due {
            return Vec::new();
        }
    }

    // Refresh usage first if stale so we never send a warm-up request to an already-active 5h window.
    let mut u = usage::load_usage();
    let stale = now0.saturating_sub(u.claude.fetched.max(u.chatgpt.fetched)) > 90
        || u.antigravity.values().any(|s| now0.saturating_sub(s.fetched) > 90);
    if stale || force_manual {
        u = usage::refresh(force_manual, force_manual, force_manual, false, false, false);
    }

    let now = usage::now();
    let targets = collect_targets(&cfg, &u, now);
    let mut results = Vec::new();
    let mut sent_any = false;
    // Track accounts already pinged in this pass when two buckets share an account: space network sends by 3s.
    let mut first_network_call = true;

    for t in targets {
        let off = account_offset_mins(cfg.warmup.multi_account, t.account_idx, t.account_count);
        let slot_id = if force_manual {
            let (y, mo, d) = usage::local_date(now);
            let (_, h, m) = usage::local(now);
            Some(format!("{y:04}-{mo:02}-{d:02}@manual-{:04}", h * 60 + m))
        } else {
            due_slot(&cfg.warmup, off, state.targets.get(&t.id), now)
        };
        let Some(slot_id) = slot_id else {
            continue;
        };

        if target_active(&t, &u, state.targets.get(&t.id), now, true) {
            if !force_manual {
                // Mark this slot satisfied since the 5h window is already active!
                let entry = state.targets.entry(t.id.clone()).or_default();
                entry.last_slot = slot_id;
                save_state(&state);
            } else {
                results.push((t.label.clone(), Ok("Already active".into())));
            }
            continue;
        }

        if !first_network_call {
            // Small 3s safety spacing across multiple accounts/buckets to avoid simultaneous burst rate limits.
            std::thread::sleep(Duration::from_secs(3));
        }
        first_network_call = false;

        let call_ts = usage::now();
        match execute_target(&cfg, &t) {
            Ok(()) => {
                sent_any = true;
                let entry = state.targets.entry(t.id.clone()).or_default();
                if !force_manual {
                    entry.last_slot = slot_id;
                }
                entry.last_ok_at = call_ts;
                entry.expected_reset = call_ts + FIVE_HOURS;
                entry.last_err.clear();
                entry.err_count = 0;
                save_state(&state);
                log(&format!("warmup: triggered {}", t.label));
                results.push((t.label.clone(), Ok("Started 5h window".into())));
            }
            Err(e) => {
                let entry = state.targets.entry(t.id.clone()).or_default();
                if entry.err_slot == slot_id {
                    entry.err_count = entry.err_count.saturating_add(1);
                } else {
                    entry.err_slot = slot_id;
                    entry.err_count = 1;
                }
                entry.last_err = e.clone();
                entry.last_err_at = call_ts;
                save_state(&state);
                log(&format!("warmup: {} failed: {e}", t.label));
                results.push((t.label.clone(), Err(e)));
            }
        }
    }

    if sent_any {
        let _ = usage::refresh(true, true, true, false, false, false);
    }
    results
}

/// Registers or removes the ccat background tray at OS login (`HKCU\...\Run` on Windows, `LaunchAgents` on macOS).
pub fn sync_startup(want: bool) {
    if cfg!(test) {
        return;
    }
    static LAST: Mutex<Option<bool>> = Mutex::new(None);
    {
        let mut g = LAST.lock().unwrap();
        if *g == Some(want) {
            return;
        }
        *g = Some(want);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if want {
            if let Ok(exe) = usage::exe_path() {
                let val = format!("\"{}\" {}", exe.display(), usage::TRAY_FLAG);
                let _ = Command::new("reg")
                    .args(["add", key, "/v", "ccat", "/t", "REG_SZ", "/d", &val, "/f"])
                    .creation_flags(0x0800_0000)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        } else {
            let _ = Command::new("reg")
                .args(["delete", key, "/v", "ccat", "/f"])
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let plist = usage::dirs_home()
            .join("Library")
            .join("LaunchAgents")
            .join("com.ccat.tray.plist");
        if want {
            if let Ok(exe) = usage::exe_path() {
                if let Some(parent) = plist.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                     <plist version=\"1.0\"><dict>\n\
                     <key>Label</key><string>com.ccat.tray</string>\n\
                     <key>ProgramArguments</key><array><string>{}</string><string>{}</string></array>\n\
                     <key>RunAtLoad</key><true/>\n\
                     </dict></plist>\n",
                    exe.display(),
                    usage::TRAY_FLAG
                );
                let _ = fs::write(plist, xml);
            }
        } else {
            let _ = fs::remove_file(plist);
        }
    }
}

/// Starts the single background scheduler thread inside the tray (or headless refresher).
pub fn spawn() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        std::thread::spawn(|| loop {
            let cfg = usage::read_config();
            sync_startup(cfg.warmup.enabled && cfg.warmup.run_at_startup);
            if cfg.warmup.enabled {
                let _ = run_once(false);
            }
            std::thread::sleep(Duration::from_secs(20));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_879_400;

    fn bar(label: &str, used: f64, resets: u64, window: u64) -> Bar {
        Bar { label: label.into(), used, resets, window, ..Default::default() }
    }

    #[test]
    fn parses_and_formats_hhmm_cleanly() {
        assert_eq!(parse_hhmm("07:00"), Some(420));
        assert_eq!(parse_hhmm("7:05"), Some(425));
        assert_eq!(parse_hhmm("23:59"), Some(1439));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("bad"), None);
        assert_eq!(fmt_hhmm(420), "07:00");
        assert_eq!(fmt_hhmm(1320), "22:00");
        assert_eq!(chain_five_hour_slots(420), [420, 720, 1020, 1320]);
    }

    #[test]
    fn detects_started_vs_floating_five_hour_windows_across_providers() {
        let fetched = NOW - 10;
        // 1. Unstarted Claude: resets == 0
        assert!(!is_five_hour_active(&[bar("Session (5hr)", 0.0, 0, FIVE_HOURS)], fetched, None, NOW));

        // 2. Unstarted Antigravity / ChatGPT: used == 0.0 and resets floats at server_now + 5h (~fetched + 18000)
        assert!(!is_five_hour_active(&[bar("Gemini (5hr)", 0.0, fetched + FIVE_HOURS + 2, FIVE_HOURS)], fetched, None, NOW));

        // 3. Started Claude where 1 tiny ping rounded percent to 0.0, but resets locked 20m into the window!
        assert!(is_five_hour_active(&[bar("Session (5hr)", 0.0, fetched + FIVE_HOURS - 1200, FIVE_HOURS)], fetched, None, NOW));

        // 4. Started window with non-zero usage (even 1 second after starting)
        assert!(is_five_hour_active(&[bar("Gemini (5hr)", 0.01, fetched + FIVE_HOURS - 5, FIVE_HOURS)], fetched, None, NOW));

        // 5. Expired window (resets <= now) is NOT active
        assert!(!is_five_hour_active(&[bar("Session (5hr)", 45.0, NOW, FIVE_HOURS)], fetched, None, NOW));

        // 6. Local state expected_reset > now keeps window marked active before next usage poll
        let st = TargetState { expected_reset: NOW + 3600, ..Default::default() };
        assert!(is_five_hour_active(&[], 0, Some(&st), NOW));
    }

    #[test]
    fn multi_account_modes_compute_expected_offsets() {
        // AllAtOnce: every account gets 0m offset
        for i in 0..7 {
            assert_eq!(account_offset_mins(MultiAccountMode::AllAtOnce, i, 7), 0);
        }
        // TwoWaves: first half (ceil(7/2)=4) at 0m, second half at +60m; single account gets 0m
        assert_eq!(account_offset_mins(MultiAccountMode::TwoWaves, 0, 1), 0);
        assert_eq!(
            (0..4).map(|i| account_offset_mins(MultiAccountMode::TwoWaves, i, 4)).collect::<Vec<_>>(),
            [0, 0, 60, 60]
        );
        assert_eq!(
            (0..7).map(|i| account_offset_mins(MultiAccountMode::TwoWaves, i, 7)).collect::<Vec<_>>(),
            [0, 0, 0, 0, 60, 60, 60]
        );
        // Staggered: evenly spaced across 300 minutes
        assert_eq!(
            (0..5).map(|i| account_offset_mins(MultiAccountMode::Staggered, i, 5)).collect::<Vec<_>>(),
            [0, 60, 120, 180, 240]
        );
    }

    #[test]
    fn due_slot_respects_schedule_catchup_dedup_and_error_backoff() {
        let mut cfg = Settings {
            enabled: true,
            slots_mins: vec![7 * 60, 12 * 60, 17 * 60, 22 * 60],
            catchup_mins: 120,
            ..Default::default()
        };
        let (wd, h, m) = crate::usage::local(NOW);
        let local_midnight = NOW - u64::from(h) * 3600 - u64::from(m) * 60 - (NOW % 60);
        let at_0715 = local_midnight + 7 * 3600 + 15 * 60;
        let at_0930 = local_midnight + 9 * 3600 + 30 * 60;
        let at_1150 = local_midnight + 11 * 3600 + 50 * 60;

        // 07:15 is inside [07:00, 09:00] -> due!
        let slot = due_slot(&cfg, 0, None, at_0715).expect("07:15 should fire 07:00 slot");
        assert!(slot.ends_with("@0420"), "{slot}");

        // Already fired this exact slot -> not due again
        let done = TargetState { last_slot: slot.clone(), last_ok_at: at_0715, ..Default::default() };
        assert_eq!(due_slot(&cfg, 0, Some(&done), at_0715 + 60), None);

        // Outside catch-up window (09:30 > 07:00 + 120m) and right before 12:00 (11:50) -> NOT due!
        assert_eq!(due_slot(&cfg, 0, None, at_0930), None);
        assert_eq!(due_slot(&cfg, 0, None, at_1150), None);

        // Wave 2 (+60m offset -> 08:00..10:00): at 07:15 not yet due, at 09:30 IS due!
        assert_eq!(due_slot(&cfg, 60, None, at_0715), None);
        assert!(due_slot(&cfg, 60, None, at_0930).is_some());

        // Error backoff: recent error (<10m) waits; after 10m retries once; after 2 failures on same slot stops retrying
        let recent_err = TargetState { err_slot: slot.clone(), err_count: 1, last_err_at: at_0715, ..Default::default() };
        assert_eq!(due_slot(&cfg, 0, Some(&recent_err), at_0715 + 120), None, "10m cooldown after error");
        assert_eq!(due_slot(&cfg, 0, Some(&recent_err), at_0715 + 601), Some(slot.clone()), "retries after 10m");
        let maxed_err = TargetState { err_slot: slot, err_count: 2, last_err_at: at_0715, ..Default::default() };
        assert_eq!(due_slot(&cfg, 0, Some(&maxed_err), at_0715 + 700), None, "caps retries per slot");

        // Disabled weekday skips
        let (wd0715, _, _) = crate::usage::local(at_0715);
        cfg.days[wd0715 as usize] = false;
        assert_eq!(due_slot(&cfg, 0, None, at_0715), None);
        let _ = wd;
    }

    #[test]
    fn recommends_four_five_hour_slots_aligned_to_coding_peaks() {
        let (_, h, m) = crate::usage::local(NOW);
        let midnight = NOW - u64::from(h) * 3600 - u64::from(m) * 60;
        let mut calls = Vec::new();
        // Simulate 10 days of heavy coding 10:00..01:00 (peaks at 11:00, 14:00, 20:00..00:00), quiet 03:00..09:00
        for d in 0..10 {
            let base = midnight - d * 86_400;
            for &(hr, weight) in &[(10, 4), (11, 10), (12, 4), (13, 7), (14, 10), (15, 6), (16, 6), (17, 6), (19, 8), (20, 9), (21, 9), (22, 9), (23, 7), (0, 8), (1, 5)] {
                for k in 0..weight {
                    calls.push(Call {
                        t: base + hr * 3600 + k * 60,
                        provider: "Antigravity".into(),
                        tier: "opus".into(),
                        model: "gemini-4-neon".into(),
                        input: 50_000,
                        output: 2_000,
                        cache_read: 0,
                        cache_write: 0,
                        cost: 0.0,
                        ms: None,
                        acct: String::new(),
                        stop: String::new(),
                    });
                }
            }
        }
        let (slots, summary) = recommend_slots_from_calls(&calls, NOW);
        assert_eq!(slots.len(), 4, "16h active coding day fits 4 full 5h windows: {slots:?} ({summary})");
        assert!((390..=510).contains(&slots[0]), "first slot pre-warms morning peak: {:?} ({summary})", slots);
        for w in slots.windows(2) {
            assert_eq!(w[1] - w[0], 300, "5h spacing: {slots:?}");
        }
    }

    #[test]
    fn collects_only_eligible_paid_five_hour_targets_and_skips_exhausted_weeks() {
        let mut cfg = crate::Config::default();
        cfg.warmup.enabled = true;
        cfg.warmup.claude = false;
        let pro_ok = antigravity::Account {
            email: "pro1@x".into(),
            plan: "g1-pro-tier".into(),
            models: vec!["gemini-3.5-flash-lite".into(), "claude-sonnet-4-6".into()],
            ..Default::default()
        };
        let pro_week_out = antigravity::Account {
            email: "pro2@x".into(),
            plan: "g1-pro-tier".into(),
            models: vec!["gemini-3.5-flash-lite".into(), "claude-sonnet-4-6".into()],
            ..Default::default()
        };
        let free_acc = antigravity::Account {
            email: "free@x".into(),
            plan: "free-tier".into(),
            models: vec!["gemini-3.5-flash-lite".into()],
            ..Default::default()
        };
        let disabled_acc = antigravity::Account {
            email: "off@x".into(),
            plan: "g1-pro-tier".into(),
            disabled: true,
            models: vec!["gemini-3.5-flash-lite".into()],
            ..Default::default()
        };
        cfg.providers.push(crate::Provider {
            name: crate::AG_NAME.into(),
            antigravity: true,
            accounts: vec![pro_ok, pro_week_out, free_acc, disabled_acc],
            ..Default::default()
        });
        cfg.providers.push(crate::Provider {
            name: crate::GPT_NAME.into(),
            chatgpt: true,
            models: vec!["gpt-5-mini".into()],
            chatgpt_accounts: vec![
                chatgpt::ChatgptAccount { key: "k1".into(), email: "g1@x".into(), granted: true, ..Default::default() },
                chatgpt::ChatgptAccount { key: "k2".into(), email: "g2@x".into(), granted: true, disabled: true, ..Default::default() },
            ],
            ..Default::default()
        });

        let mut usage = Usage::default();
        usage.antigravity.insert(
            "pro1@x".into(),
            crate::usage::Source {
                bars: vec![
                    bar("Gemini (5hr)", 0.0, NOW + FIVE_HOURS, FIVE_HOURS),
                    bar("Gemini (Weekly)", 20.0, NOW + WEEK, WEEK),
                    bar("Claude (5hr)", 0.0, NOW + FIVE_HOURS, FIVE_HOURS),
                    bar("Claude (Weekly)", 10.0, NOW + WEEK, WEEK),
                ],
                fetched: NOW,
                ..Default::default()
            },
        );
        usage.antigravity.insert(
            "pro2@x".into(),
            crate::usage::Source {
                bars: vec![
                    bar("Gemini (5hr)", 0.0, NOW + FIVE_HOURS, FIVE_HOURS),
                    bar("Gemini (Weekly)", 100.0, NOW + WEEK, WEEK),
                    bar("Claude (5hr)", 0.0, NOW + FIVE_HOURS, FIVE_HOURS),
                    bar("Claude (Weekly)", 50.0, NOW + WEEK, WEEK),
                ],
                fetched: NOW,
                ..Default::default()
            },
        );

        let targets = collect_targets(&cfg, &usage, NOW);
        let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["chatgpt:k1", "ag:pro1@x:gemini", "ag:pro1@x:claude", "ag:pro2@x:claude"],
            "free@x, off@x, g2@x, and pro2@x's exhausted gemini week are all skipped"
        );
    }
}
