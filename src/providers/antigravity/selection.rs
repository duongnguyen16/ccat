//! Account selection from observed cache hits and the tray's per-account quota snapshots.
//! No cache inspection API exists here: affinity is a short-lived hint, never a guarantee.
//!
//! Order, best first:
//! 1. an account that recently served a longer prefix of this exact prompt (its prompt cache is warm), until that
//!    account is nearly out;
//! 2. otherwise (a new conversation, a subagent) the account with the most allowance left, by 10-point steps, so
//!    new work spreads out and several accounts' 5-hour windows run at once instead of one after another;
//! 3. among those, the one whose week resets soonest (use it or lose it), then plan order.

use std::{collections::{hash_map::DefaultHasher, HashMap}, hash::{Hash, Hasher}};
use serde_json::Value;
use crate::usage::{Bar, FIVE_HOURS, WEEK};

// ponytail: local evidence, not Google's TTL. Reconsider idle conversations after five minutes;
// keep only digests (not prompts). Cross-process affinity needs a shared registry if measured useful.
// Raised from 300 s: the token log showed sessions idle 5–30 min moving to another account and missing their cache.
const CACHE_HINT_SECS: u64 = 1800;
const MAX_HINTS: usize = 256;
const QUOTA_FRESH_SECS: u64 = 600;
/// A warm cache is worth keeping until the account's window is this close to used up: then a cold account takes
/// over, before a mid-task 429 would force it.
const WARM_UNTIL_USED: f64 = 97.0;

#[derive(Default)]
pub(super) struct Scheduler {
    quotas: HashMap<(usize, &'static str), Quota>,
    hints: Vec<Hint>,
}

struct Quota {
    fetched: u64,
    windows: Vec<Bar>,
}

impl Quota {
    fn fresh(&self, now: u64) -> bool {
        self.fetched > 0 && now + 5 >= self.fetched && now.saturating_sub(self.fetched) <= QUOTA_FRESH_SECS
    }

    /// Windows that apply: Google marks the 5-hour bucket `disabled` (and full) once the week is used up.
    fn live(&self) -> impl Iterator<Item = &Bar> {
        self.windows.iter()
    }

    fn wait(&self, now: u64) -> Option<u64> {
        if !self.fresh(now) { return None; }
        self.live().filter(|b| b.out())
            .filter_map(|b| {
                let deadline = if b.resets == 0 { self.fetched + 60 } else { b.resets };
                (deadline > now).then(|| deadline - now)
            }).max()
    }

    /// Highest use among the windows: how close the account is to its next 429.
    fn used(&self, now: u64) -> f64 {
        if !self.fresh(now) { return 0.0; }
        self.live().filter(|b| b.resets == 0 || b.resets > now).map(|b| b.used).fold(0.0, f64::max)
    }

    /// (used, by 10-point steps, of the tightest window; when the week resets) — smaller sorts first.
    /// Unknown quota sorts mid-way: tried after accounts known to have room, before nearly-out ones.
    fn priority(&self, now: u64) -> (u64, u64) {
        if !self.fresh(now) || self.windows.is_empty() { return (5, u64::MAX); }
        let used = self.used(now).clamp(0.0, 100.0);
        let week = self.live().find(|b| b.window == WEEK && b.resets > now).map_or(u64::MAX, |b| b.resets);
        ((used / 10.0) as u64, week)
    }
}

const MAX_PREFIX_LEN: usize = 128;

pub(crate) fn hash_value(v: &Value, h: &mut impl Hasher) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => {
            1u8.hash(h);
            b.hash(h);
        }
        Value::Number(n) => {
            2u8.hash(h);
            if let Some(u) = n.as_u64() {
                0u8.hash(h);
                u.hash(h);
            } else if let Some(i) = n.as_i64() {
                1u8.hash(h);
                i.hash(h);
            } else {
                2u8.hash(h);
                n.to_string().hash(h);
            }
        }
        Value::String(s) => {
            3u8.hash(h);
            s.len().hash(h);
            s.as_bytes().hash(h);
        }
        Value::Array(a) => {
            4u8.hash(h);
            a.len().hash(h);
            for x in a {
                hash_value(x, h);
            }
        }
        Value::Object(m) => {
            5u8.hash(h);
            m.len().hash(h);
            for (k, x) in m {
                k.len().hash(h);
                k.as_bytes().hash(h);
                hash_value(x, h);
            }
        }
    }
}

struct Hint {
    account: usize,
    head: u64,
    prefixes: Vec<u64>,
    at: u64,
}

/// Hash only stable cache-relevant input, never request IDs, step counters, or output params.
struct Prompt {
    head: u64,
    prefixes: Vec<u64>,
}

impl Prompt {
    fn new(model: &str, body: &Value) -> Self {
        let req = &body["request"];
        let mut h = DefaultHasher::new();
        model.hash(&mut h);
        hash_value(&req["systemInstruction"], &mut h);
        hash_value(&req["tools"], &mut h);
        let head = h.finish();
        let prefixes = req["contents"].as_array().into_iter().flatten().map(|v| {
            hash_value(v, &mut h);
            h.finish()
        }).collect();
        Self { head, prefixes }
    }

    fn common_prefix(&self, hint: &Hint) -> usize {
        if self.head != hint.head {
            return 0;
        }
        self.prefixes.iter().zip(&hint.prefixes).take_while(|(a, b)| a == b).count()
    }
}

impl Scheduler {
    pub(super) fn update(&mut self, account: usize, fam: &'static str, bars: &[&Bar], fetched: u64) {
        if self.quotas.get(&(account, fam)).is_some_and(|q| q.fetched > fetched) { return; }
        let windows = bars.iter().filter(|b| matches!(b.window, FIVE_HOURS | WEEK) && b.used.is_finite() && !b.disabled)
            .map(|b| (*b).clone()).collect();
        self.quotas.insert((account, fam), Quota { fetched, windows });
    }

    pub(super) fn wait(&self, account: usize, fam: &'static str, now: u64) -> Option<u64> {
        self.quotas.get(&(account, fam)).and_then(|q| q.wait(now))
    }

    pub(super) fn order(&mut self, model: &str, body: &Value, candidates: Vec<usize>, now: u64) -> Vec<usize> {
        self.hints.retain(|h| h.at <= now && now - h.at <= CACHE_HINT_SECS);
        let prompt = Prompt::new(model, body);
        let fam = super::quota_family(model);
        let mut candidates: Vec<_> = candidates.into_iter().filter(|&i| self.wait(i, fam, now).is_none()).collect();
        candidates.sort_by_key(|&i| {
            let quota = self.quotas.get(&(i, fam));
            let nearly_out = quota.is_some_and(|q| q.used(now) >= WARM_UNTIL_USED);
            let warm = if nearly_out { (0, 0) } else {
                self.hints.iter()
                    .filter(|h| h.account == i)
                    .map(|h| (prompt.common_prefix(h), h.at))
                    .filter(|(matched, _)| *matched > 0)
                    .max()
                    .unwrap_or_default()
            };
            let pri = quota.map(|q| q.priority(now)).unwrap_or((5, u64::MAX));
            (std::cmp::Reverse(warm), pri, i)
        });
        candidates
    }

    /// Records affinity for the account that served this turn, so subsequent turns (and forks) can hit server prompt cache.
    pub(super) fn observe(&mut self, account: usize, model: &str, body: &Value, _cached: u64, now: u64) {
        let prompt = Prompt::new(model, body);
        if prompt.prefixes.is_empty() { return; }
        self.hints.retain(|h| {
            h.at <= now
                && now - h.at <= CACHE_HINT_SECS
                && !(h.account == account && h.prefixes.len() <= prompt.prefixes.len() && prompt.common_prefix(h) == h.prefixes.len())
        });
        if self.hints.len() >= MAX_HINTS {
            let oldest = self.hints.iter().enumerate().min_by_key(|(_, h)| h.at).map(|(i, _)| i).unwrap();
            self.hints.swap_remove(oldest);
        }
        let prefixes: Vec<u64> = prompt.prefixes.into_iter().take(MAX_PREFIX_LEN).collect();
        self.hints.push(Hint { account, head: prompt.head, prefixes, at: now });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const NOW: u64 = 1_800_000_000;

    fn body() -> Value {
        json!({ "request": { "systemInstruction": { "parts": [{ "text": "system" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }] } })
    }

    fn bar(used: f64, resets: u64, window: u64) -> Bar {
        Bar { used, resets, window, ..Default::default() }
    }

    #[test]
    fn completed_turns_create_affinity_and_idle_expiry_clears_it() {
        let mut s = Scheduler::default();
        let b = body();
        s.observe(1, "gemini-a", &b, 0, NOW);
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW), [1, 0], "turn 1 bootstraps affinity even with cached=0");
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW + CACHE_HINT_SECS - 1), [1, 0], "still warm just inside the idle horizon");
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW + CACHE_HINT_SECS + 1), [0, 1], "idle horizon clears affinity");
    }

    #[test]
    fn longer_matching_history_wins_and_telemetry_does_not_break_affinity() {
        let mut s = Scheduler::default();
        let mut b = body();
        s.observe(0, "gemini-a", &b, 20, NOW);
        b["request"]["contents"].as_array_mut().unwrap().push(json!({ "role": "model", "parts": [{ "text": "reply" }] }));
        s.observe(1, "gemini-a", &b, 40, NOW);
        b["request"]["labels"] = json!({ "last_step_index": 99 });
        b["requestId"] = json!("different-each-time");
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW + 1), [1, 0]);
        b["request"]["tools"] = json!([{ "functionDeclarations": [{ "name": "changed" }] }]);
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW + 1), [0, 1]);
    }

    #[test]
    fn stale_quota_does_not_lock_accounts_and_expired_windows_are_probeable() {
        let mut s = Scheduler::default();
        let exhausted = bar(100.0, NOW + 3600, WEEK);
        s.update(0, "gemini", &[&exhausted], NOW);
        assert_eq!(s.order("gemini-a", &body(), vec![0, 1], NOW), [1]);
        assert_eq!(s.wait(0, "gemini", NOW), Some(3600));
        assert_eq!(s.order("gemini-a", &body(), vec![0, 1], NOW + 601), [0, 1], "a stale snapshot cannot keep an account excluded");
        let expired = bar(100.0, NOW - 1, WEEK);
        s.update(0, "gemini", &[&expired], NOW + 1);
        assert_eq!(s.wait(0, "gemini", NOW + 1), None, "reset boundary allows a probe, not a fabricated full quota");
        s.update(0, "gemini", &[&exhausted], NOW);
        assert_eq!(s.wait(0, "gemini", NOW + 1), None, "an older snapshot cannot resurrect the exhausted window");
    }

    #[test]
    fn quota_is_family_specific_and_a_missing_reset_gets_a_short_retry() {
        let mut s = Scheduler::default();
        s.update(0, "claude", &[&bar(100.0, 0, WEEK)], NOW);
        assert_eq!(s.wait(0, "claude", NOW), Some(60));
        assert_eq!(s.wait(0, "claude", NOW + 30), Some(30));
        assert_eq!(s.wait(0, "claude", NOW + 61), None, "probeable after 60s, not permanently locked");
        assert_eq!(s.order("gemini-a", &body(), vec![0, 1], NOW), [0, 1]);
        assert_eq!(s.order("claude-a", &body(), vec![0, 1], NOW), [1]);
    }

    #[test]
    fn new_work_spreads_to_the_most_allowance_and_soonest_weekly_reset_breaks_ties() {
        let mut s = Scheduler::default();
        let day = 24 * 3600;
        s.update(0, "gemini", &[&bar(40.0, NOW + 3600, FIVE_HOURS), &bar(50.0, NOW + 3 * day, WEEK)], NOW);
        s.update(1, "gemini", &[&bar(0.0, NOW + 5 * 3600, FIVE_HOURS), &bar(20.0, NOW + 6 * day, WEEK)], NOW);
        s.update(2, "gemini", &[&bar(3.0, NOW + 4 * 3600, FIVE_HOURS), &bar(5.0, NOW + 2 * day, WEEK)], NOW);
        s.update(3, "gemini", &[&bar(0.0, NOW + 5 * 3600, FIVE_HOURS), &bar(96.0, NOW + day, WEEK)], NOW);
        // 1 and 2 both have 80+ left in their tightest window; 2's week resets first. 3's week is nearly gone.
        assert_eq!(s.order("gemini-a", &body(), vec![0, 1, 2, 3], NOW), [2, 1, 0, 3]);
        assert_eq!(s.order("gemini-a", &body(), vec![0, 9], NOW), [0, 9], "unknown quota after accounts known to have room");
    }

    #[test]
    fn a_warm_cache_yields_only_when_its_account_is_nearly_out() {
        let mut s = Scheduler::default();
        let b = body();
        s.observe(0, "gemini-a", &b, 100, NOW);
        s.update(0, "gemini", &[&bar(60.0, NOW + 3600, FIVE_HOURS)], NOW);
        s.update(1, "gemini", &[&bar(10.0, NOW + 3600, FIVE_HOURS)], NOW);
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW), [0, 1], "cache wins while quota lasts");
        s.update(0, "gemini", &[&bar(98.0, NOW + 3600, FIVE_HOURS)], NOW + 1);
        assert_eq!(s.order("gemini-a", &b, vec![0, 1], NOW + 1), [1, 0], "hand over before the 429");
    }

    #[test]
    fn a_disabled_five_hour_bucket_is_ignored() {
        let mut s = Scheduler::default();
        let off = Bar { disabled: true, ..bar(0.0, NOW + 3600, FIVE_HOURS) };
        s.update(0, "claude", &[&off, &bar(100.0, NOW + 7 * 3600, WEEK)], NOW);
        assert_eq!(s.wait(0, "claude", NOW), Some(7 * 3600), "the used-up week rules, not the disabled 5h bucket");
    }

    #[test]
    fn hints_are_bounded_and_do_not_cross_models() {
        let mut s = Scheduler::default();
        for i in 0..300 {
            let mut b = body();
            b["request"]["contents"][0]["parts"][0]["text"] = json!(format!("chat {i}"));
            s.observe(1, "gemini-a", &b, 10, NOW + i);
        }
        assert!(s.hints.len() <= 256);
        let b = body();
        s.observe(1, "gemini-a", &b, 10, NOW + 300);
        assert_eq!(s.order("gemini-b", &b, vec![0, 1], NOW + 300), [0, 1]);
    }

    #[test]
    fn output_params_and_subagent_forks_keep_cache_affinity() {
        let mut s = Scheduler::default();
        let mut main = body();
        main["request"]["contents"].as_array_mut().unwrap().extend([
            json!({ "role": "model", "parts": [{ "text": "step 1" }] }),
            json!({ "role": "user", "parts": [{ "text": "step 2" }] }),
        ]);
        s.observe(1, "gemini-3.8-flash-high", &main, 100, NOW);

        // generationConfig + toolConfig changes on the same model stay on warm account 1.
        let mut changed_cfg = main.clone();
        changed_cfg["request"]["generationConfig"] = json!({ "maxOutputTokens": 4096, "thinkingConfig": { "thinkingLevel": "LOW" } });
        changed_cfg["request"]["toolConfig"] = json!({ "functionCallingConfig": { "mode": "ANY" } });
        assert_eq!(s.order("gemini-3.8-flash-high", &changed_cfg, vec![0, 1], NOW + 5), [1, 0]);

        // Subagent forked from prefix [0, 1] with a new third message matches common_prefix=2 and stays on account 1.
        let mut fork = body();
        fork["request"]["contents"].as_array_mut().unwrap().extend([
            json!({ "role": "model", "parts": [{ "text": "step 1" }] }),
            json!({ "role": "user", "parts": [{ "text": "subagent task" }] }),
        ]);
        assert_eq!(s.order("gemini-3.8-flash-high", &fork, vec![0, 1], NOW + 6), [1, 0]);

        // A different model ID (which uses its own backend model cache) and unrelated prompts do not reuse affinity.
        assert_eq!(s.order("gemini-3.8-flash-low", &changed_cfg, vec![0, 1], NOW + 6), [0, 1]);
        let mut unrelated = body();
        unrelated["request"]["contents"][0]["parts"][0]["text"] = json!("brand new chat");
        assert_eq!(s.order("gemini-3.8-flash-high", &unrelated, vec![0, 1], NOW + 7), [0, 1]);
    }

    #[test]
    fn argon_and_gemini_quota_buckets_are_independent() {
        let mut s = Scheduler::default();
        let b = body();
        // Exhaust argon only on account 0; gemini still has room.
        s.update(0, "argon", &[&bar(100.0, NOW + 7 * 3600, WEEK)], NOW);
        s.update(0, "gemini", &[&bar(10.0, NOW + 3600, FIVE_HOURS), &bar(50.0, NOW + 7 * 3600, WEEK)], NOW);
        assert!(s.order("gemini-4-argon-high", &b, vec![0], NOW).is_empty());
        assert_eq!(s.order("gemini-4-neon-high", &b, vec![0], NOW), [0]);

        // Exhaust gemini on account 1 while argon has room.
        s.update(1, "gemini", &[&bar(100.0, NOW + 7 * 3600, WEEK)], NOW);
        s.update(1, "argon", &[&bar(20.0, NOW + 7 * 3600, WEEK)], NOW);
        assert!(s.order("gemini-4-neon-high", &b, vec![1], NOW).is_empty());
        assert_eq!(s.order("gemini-4-argon-high", &b, vec![1], NOW), [1]);
    }
}
