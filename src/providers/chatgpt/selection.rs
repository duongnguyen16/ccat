//! Multi-account & dual-route scheduler for ChatGPT / Codex.
//!
//! Combines:
//! 1. **Sticky `(account, route)` prompt-cache affinity** (30-min horizon): keeps active Claude Code sessions and
//!    forked subagents on the exact `(account_key, codex_or_official)` whose server-side prompt cache is warm, until
//!    that account reaches 97% of a quota window (handing over proactively before a mid-turn 429).
//! 2. **Per-account `wham/usage` quota spreading** (from each account's Codex login, even when inference runs on
//!    Official API): skips exhausted accounts until `resets_at`, spreads new work to accounts with the most allowance
//!    left (10% steps), and breaks ties by soonest weekly/5h reset ("use it before it resets").

use crate::usage::{Bar, FIVE_HOURS, WEEK};
use serde_json::Value;
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
};

fn hash_value(v: &Value, h: &mut impl Hasher) {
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

const CACHE_HINT_SECS: u64 = 1800;
const MAX_HINTS: usize = 256;
const MAX_PREFIX_LEN: usize = 128;
const QUOTA_FRESH_SECS: u64 = 600;
/// Hand over to a fresher account before hitting a hard 429 mid-task.
const WARM_UNTIL_USED: f64 = 97.0;

#[derive(Default)]
pub(super) struct Scheduler {
    quotas: HashMap<String, Quota>,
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

    fn live(&self) -> impl Iterator<Item = &Bar> {
        self.windows.iter().filter(|b| !b.disabled)
    }

    pub(super) fn wait(&self, now: u64) -> Option<u64> {
        if !self.fresh(now) {
            return None;
        }
        self.live()
            .filter(|b| b.out())
            .filter_map(|b| {
                let deadline = if b.resets == 0 { self.fetched + 60 } else { b.resets };
                (deadline > now).then(|| deadline - now)
            })
            .max()
    }

    fn used(&self, now: u64) -> f64 {
        if !self.fresh(now) {
            return 0.0;
        }
        self.live().filter(|b| b.resets == 0 || b.resets > now).map(|b| b.used).fold(0.0, f64::max)
    }

    /// `(10%-decile of tightest window, weekly reset, 5h reset)` — smaller sorts first.
    /// Unknown quota sorts mid-way `(5, MAX, MAX)`: after accounts known to have >50% room, before nearly-out ones.
    fn priority(&self, now: u64) -> (u64, u64, u64) {
        if !self.fresh(now) || self.windows.is_empty() {
            return (5, u64::MAX, u64::MAX);
        }
        let used = self.used(now).clamp(0.0, 100.0);
        let week = self.live().find(|b| b.window == WEEK && b.resets > now).map_or(u64::MAX, |b| b.resets);
        let five = self.live().find(|b| b.window == FIVE_HOURS && b.resets > now).map_or(u64::MAX, |b| b.resets);
        ((used / 10.0) as u64, week, five)
    }
}

fn plan_rank(plan: &str) -> u8 {
    match plan.trim().to_ascii_lowercase().as_str() {
        "pro" | "enterprise" | "team" | "business" => 0,
        "plus" => 1,
        _ => 2,
    }
}

struct Hint {
    account_key: String,
    codex: bool,
    session: String,
    head: u64,
    prefixes: Vec<u64>,
    at: u64,
}

struct Prompt {
    head: u64,
    prefixes: Vec<u64>,
}

impl Prompt {
    fn new(model: &str, req: &Value) -> Self {
        let mut h = DefaultHasher::new();
        model.hash(&mut h);
        hash_value(&req["system"], &mut h);
        // Hash tool names (ignoring dynamic additions order noise where identical).
        for t in req["tools"].as_array().into_iter().flatten() {
            hash_value(&t["name"], &mut h);
            hash_value(&t["type"], &mut h);
        }
        let head = h.finish();
        let prefixes = req["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_PREFIX_LEN)
            .map(|m| {
                hash_value(m, &mut h);
                h.finish()
            })
            .collect();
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
    pub(super) fn update(&mut self, key: &str, bars: &[Bar], fetched: u64) {
        if self.quotas.get(key).is_some_and(|q| q.fetched > fetched) {
            return;
        }
        let windows = bars
            .iter()
            .filter(|b| matches!(b.window, FIVE_HOURS | WEEK) && b.used.is_finite() && !b.disabled)
            .cloned()
            .collect();
        self.quotas.insert(key.to_string(), Quota { fetched, windows });
    }

    pub(super) fn wait(&self, key: &str, now: u64) -> Option<u64> {
        self.quotas.get(key).and_then(|q| q.wait(now))
    }

    /// Orders candidate account indices `(idx, warm_codex_route)` best-first.
    /// Excludes accounts whose fresh `wham/usage` snapshot shows a 100% exhausted window.
    pub(super) fn order(
        &mut self,
        accounts: &[super::ChatgptAccount],
        candidates: Vec<usize>,
        model: &str,
        session: &str,
        req: &Value,
        now: u64,
    ) -> Vec<(usize, Option<bool>)> {
        self.hints.retain(|h| h.at <= now && now - h.at <= CACHE_HINT_SECS);
        let prompt = Prompt::new(model, req);
        let mut scored: Vec<(usize, (u8, usize, u64), Option<bool>, (u64, u64, u64), u8)> = candidates
            .into_iter()
            .filter(|&i| self.wait(&accounts[i].key, now).is_none())
            .map(|i| {
                let acc = &accounts[i];
                let quota = self.quotas.get(&acc.key);
                let nearly_out = quota.is_some_and(|q| q.used(now) >= WARM_UNTIL_USED);
                let (warm, warm_route) = if nearly_out {
                    ((0, 0, 0), None)
                } else {
                    self.hints
                        .iter()
                        .filter(|h| h.account_key == acc.key && acc.can_try_route(h.codex))
                        .filter_map(|h| {
                            let matched = prompt.common_prefix(h);
                            let same_sess = !session.is_empty() && h.session == session && h.head == prompt.head;
                            if same_sess || matched > 0 {
                                Some(((u8::from(same_sess), matched, h.at), h.codex))
                            } else {
                                None
                            }
                        })
                        .max_by_key(|(s, _)| *s)
                        .map_or(((0, 0, 0), None), |(s, r)| (s, Some(r)))
                };
                let pri = quota.map_or((5, u64::MAX, u64::MAX), |q| q.priority(now));
                (i, warm, warm_route, pri, plan_rank(&acc.plan))
            })
            .collect();

        scored.sort_by_key(|&(i, warm, _, pri, rank)| (std::cmp::Reverse(warm), pri, rank, i));
        scored.into_iter().map(|(i, _, warm_route, _, _)| (i, warm_route)).collect()
    }

    pub(super) fn observe(&mut self, account_key: &str, codex: bool, model: &str, session: &str, req: &Value, now: u64) {
        let prompt = Prompt::new(model, req);
        if prompt.prefixes.is_empty() && session.is_empty() {
            return;
        }
        self.hints.retain(|h| {
            h.at <= now
                && now - h.at <= CACHE_HINT_SECS
                && !(h.account_key == account_key
                    && h.codex == codex
                    && ((!session.is_empty() && h.session == session && h.head == prompt.head)
                        || (h.prefixes.len() <= prompt.prefixes.len() && prompt.common_prefix(h) == h.prefixes.len())))
        });
        if self.hints.len() >= MAX_HINTS {
            if let Some(oldest) = self.hints.iter().enumerate().min_by_key(|(_, h)| h.at).map(|(i, _)| i) {
                self.hints.swap_remove(oldest);
            }
        }
        self.hints.push(Hint {
            account_key: account_key.to_string(),
            codex,
            session: session.to_string(),
            head: prompt.head,
            prefixes: prompt.prefixes,
            at: now,
        });
    }

    pub(super) fn clear_route(&mut self, account_key: &str, codex: bool) {
        self.hints.retain(|h| !(h.account_key == account_key && h.codex == codex));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::chatgpt::{ChatgptAccount, CODEX};
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    fn dual_acc(key: &str, plan: &str) -> ChatgptAccount {
        ChatgptAccount {
            key: key.into(),
            email: format!("{key}@x.io"),
            plan: plan.into(),
            granted: true,
            codex_key: format!("cx_{key}"),
            official_key: format!("of_{key}"),
            route: CODEX.into(),
            fallback_route: true,
            ..Default::default()
        }
    }

    fn bar(used: f64, resets: u64, window: u64) -> Bar {
        Bar { used, resets, window, ..Default::default() }
    }

    #[test]
    fn sticky_affinity_keeps_the_same_account_and_route_until_97_percent() {
        let mut s = Scheduler::default();
        let accounts = vec![dual_acc("a", "plus"), dual_acc("b", "plus")];
        let req = json!({ "system": "sys", "messages": [{ "role": "user", "content": "hello" }] });

        // Account b served turn 1 on Official route (false): turn 2 sticks to (b, Official).
        s.observe("b", false, "gpt-5", "sess-1", &req, NOW);
        s.update("a", &[bar(10.0, NOW + 3600, FIVE_HOURS)], NOW);
        s.update("b", &[bar(65.0, NOW + 3600, FIVE_HOURS)], NOW);
        let ord = s.order(&accounts, vec![0, 1], "gpt-5", "sess-1", &req, NOW + 5);
        assert_eq!(ord, vec![(1, Some(false)), (0, None)]);

        // Once b reaches 97%+, it hands over proactively to a before a 429 happens.
        s.update("b", &[bar(97.5, NOW + 3600, FIVE_HOURS)], NOW + 10);
        let ord = s.order(&accounts, vec![0, 1], "gpt-5", "sess-1", &req, NOW + 10);
        assert_eq!(ord[0].0, 0);
    }

    #[test]
    fn new_sessions_spread_by_remaining_quota_and_soonest_weekly_reset() {
        let mut s = Scheduler::default();
        let day = 86_400;
        let accounts = vec![dual_acc("a", "plus"), dual_acc("b", "plus"), dual_acc("c", "plus")];
        s.update("a", &[bar(45.0, NOW + 3600, FIVE_HOURS), bar(50.0, NOW + 4 * day, WEEK)], NOW);
        s.update("b", &[bar(5.0, NOW + 3600, FIVE_HOURS), bar(15.0, NOW + 5 * day, WEEK)], NOW);
        s.update("c", &[bar(8.0, NOW + 3600, FIVE_HOURS), bar(12.0, NOW + 2 * day, WEEK)], NOW);
        let req = json!({ "messages": [{ "role": "user", "content": "fresh" }] });
        // b and c are both in decile 1 (10..20% max used), c's week resets sooner -> [c, b, a].
        let ord: Vec<usize> = s.order(&accounts, vec![0, 1, 2], "gpt-5", "new", &req, NOW).into_iter().map(|x| x.0).collect();
        assert_eq!(ord, vec![2, 1, 0]);

        // Exhausted window is excluded until reset.
        s.update("c", &[bar(100.0, NOW + 1800, FIVE_HOURS)], NOW + 1);
        assert_eq!(s.wait("c", NOW + 1), Some(1799));
        let ord: Vec<usize> = s.order(&accounts, vec![0, 1, 2], "gpt-5", "new", &req, NOW + 1).into_iter().map(|x| x.0).collect();
        assert_eq!(ord, vec![1, 0]);
    }
}
