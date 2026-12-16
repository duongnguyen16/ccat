//! ChatGPT / Codex multi-account & dual-route provider:
//!
//! Each `ChatgptAccount` represents one unified OpenAI/ChatGPT account with independent per-account settings:
//! - **Login via Codex** (`codex_key`): Codex CLI OAuth client (`chatgpt.com/backend-api/codex`); required to read
//!   5-hour & weekly quota (`wham/usage`) and supports bare function tools, `parallel_tool_calls`, and `zstd` bodies.
//! - **Login via Official API** (`official_key`): OpenAI's documented "Sign in with ChatGPT" token sharing
//!   (`api.openai.com/v1/responses`); optional and encouraged as OpenAI officially supports it and never gates newer
//!   models behind `CODEX_VERSION`.
//! - **Per-account Route Selection** (`route`: `"codex"` or `"official"`) + **Auto-fallback** (`fallback_route`):
//!   when both logins are connected on an account, route-specific failures (model version gate, 5xx on one host,
//!   per-app sharing cap while plan quota remains, or one login's token expiring) fail over transparently to the other
//!   route on the same account before rotating to the next account in the pool.
//! - **Per-account Fast Mode** (`fast`): sends `service_tier: "priority"` for accounts where enabled.
//!
//! Secrets live in `%APPDATA%\ccat\chatgpt\<cred_key>.json` (never in `config.json`), with per-credential cross-process
//! lock files (`<cred_key>.lock`) protecting refresh-token rotation across concurrent `ccat` sessions.

pub(crate) mod proxy;
pub(crate) mod selection;
mod ui;
pub(crate) use ui::page;

use crate::usage::{plan_name, Bar, Source, FIVE_HOURS, WEEK};
use crate::{
    common::{agent, log, random_hex, uuid, Failure},
    now,
    providers::antigravity::{self, enc},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64U, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant, SystemTime},
};

const ISSUER: &str = "https://auth.openai.com";
const AUTH_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
/// The client id of a first registration; OpenAI answers with the `oaiapp_…` id this install uses from then on.
const FIRST_CLIENT: &str = "dynamic_agent_client";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const RESOURCE: &str = "https://api.openai.com/v1";
/// Where plan usage is spent (models, inference) on the Official API route.
pub const API: &str = RESOURCE;
pub const USAGE_PAGE: &str = "https://chatgpt.com/settings/usage";
/// An access token is replaced this long before it expires.
const EARLY: u64 = 300;

// The Codex route: what OpenAI's Codex CLI talks to (`chatgpt.com/backend-api`).
const CODEX_CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_SCOPE: &str = "openid profile email offline_access api.connectors.read api.connectors.invoke";
const CODEX_PORT: u16 = 1455;
const CODEX_REDIRECT: &str = "http://localhost:1455/auth/callback";
pub const CODEX_BASE: &str = "https://chatgpt.com/backend-api";
const CODEX_VERSION: &str = "0.170.0";
const ORIGINATOR: &str = "ccat";
pub const WHAM_USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Route value for the Codex backend (`chatgpt.com/backend-api/codex/responses`).
pub const CODEX: &str = "codex";
/// Route value for the Official API (`api.openai.com/v1/responses`).
pub const OFFICIAL: &str = "official";
/// Legacy leftover import from Codex CLI's `~/.codex/auth.json` (no stored token; replaced on next sign-in).
pub const CODEX_CLI: &str = "codex-cli";

/// Request bodies over this many bytes are zstd-compressed on the Codex route.
const ZSTD_OVER: usize = 256 * 1024;
const AUTH_CLAIM: &str = "https://api.openai.com/auth";
const TERMINAL: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

fn default_true() -> bool {
    true
}

/// Connection state of an individual login slot (Codex or Official API) on an account.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotState {
    Missing,
    Connected,
    NotGranted,
    Expired,
}

/// Non-secret metadata & per-account settings stored in `config.json`; tokens live in `chatgpt/<cred_key>.json`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct ChatgptAccount {
    /// Stable account identifier (16 lowercase hex chars).
    pub key: String,
    pub email: String,
    /// Turned off in Settings → Codex: skipped by proxy routing, aggregated usage, and warm-up.
    pub disabled: bool,
    /// Whether the Official API login granted `chatgpt.tokens.use.direct`.
    pub granted: bool,
    /// Preferred route for this account: `"codex"` or `"official"`.
    pub route: String,
    /// Subscription plan from token claims or `wham/usage` ("plus", "pro", "team"…).
    pub plan: String,
    /// Credential file stem (`chatgpt/<codex_key>.json`) for Login via Codex (`""` = not connected).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codex_key: String,
    /// ChatGPT workspace selected during Codex sign-in.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    /// Credential file stem (`chatgpt/<official_key>.json`) for Login via Official API (`""` = not connected).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub official_key: String,
    /// Per-account Fast Mode (`service_tier: "priority"`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// Automatically fail over to the other connected login on this account on route-specific errors.
    #[serde(default = "default_true")]
    pub fallback_route: bool,
}

impl Default for ChatgptAccount {
    fn default() -> Self {
        Self {
            key: String::new(),
            email: String::new(),
            disabled: false,
            granted: false,
            route: String::new(),
            plan: String::new(),
            codex_key: String::new(),
            workspace_id: String::new(),
            official_key: String::new(),
            fast: false,
            fallback_route: true,
        }
    }
}

impl ChatgptAccount {
    pub fn display_email(&self) -> &str {
        if self.email.is_empty() { &self.key } else { &self.email }
    }

    /// Leftover import from an old ccat version that copied `~/.codex/auth.json`.
    pub fn cli(&self) -> bool {
        self.route == CODEX_CLI && self.codex_key.is_empty() && self.official_key.is_empty()
    }

    /// Effective credential file key for the Codex login (supports unmigrated legacy structs too).
    pub fn eff_codex_key(&self) -> &str {
        if !self.codex_key.is_empty() {
            &self.codex_key
        } else if self.official_key.is_empty() && self.route == CODEX && !self.key.is_empty() {
            &self.key
        } else {
            ""
        }
    }

    /// Effective credential file key for the Official API login (supports unmigrated legacy structs too).
    pub fn eff_official_key(&self) -> &str {
        if !self.official_key.is_empty() {
            &self.official_key
        } else if self.codex_key.is_empty() && self.route != CODEX && self.route != CODEX_CLI && !self.key.is_empty() {
            &self.key
        } else {
            ""
        }
    }

    pub fn has_codex(&self) -> bool {
        !self.eff_codex_key().is_empty()
    }

    pub fn has_official(&self) -> bool {
        !self.eff_official_key().is_empty()
    }

    pub fn official_usable(&self) -> bool {
        self.has_official() && self.granted
    }

    /// Whether this account's preferred route is Codex (`true`) vs Official API (`false`).
    pub fn prefers_codex(&self) -> bool {
        match self.route.as_str() {
            CODEX => true,
            OFFICIAL => false,
            _ => self.has_codex() && !self.official_usable(),
        }
    }

    /// Credential file key for `codex` (`true` = Codex, `false` = Official API).
    pub fn cred_key(&self, codex: bool) -> &str {
        if codex {
            self.eff_codex_key()
        } else {
            self.eff_official_key()
        }
    }

    /// Whether this account is enabled and has credentials configured for `codex` (`true` = Codex, `false` = Official).
    pub fn can_try_route(&self, codex: bool) -> bool {
        !self.disabled && !self.cli() && if codex { self.has_codex() } else { self.official_usable() }
    }

    /// Ordered routes (`true` = Codex, `false` = Official API) this account may try for a request.
    /// Respects preferred `route`, `fallback_route`, model catalog route availability (`on_codex` / `on_official`),
    /// and warm server-cache route affinity (`warm_codex`).
    pub fn route_order(&self, meta: Option<&ChatgptModel>, warm_codex: Option<bool>) -> Vec<bool> {
        if self.disabled || self.cli() {
            return Vec::new();
        }
        let pref = self.prefers_codex();
        if !self.fallback_route {
            return if self.can_try_route(pref) { vec![pref] } else { Vec::new() };
        }
        let mut r: Vec<bool> = [pref, !pref].into_iter().filter(|&c| self.can_try_route(c)).collect();
        if r.len() == 2 {
            let codex_missing = meta.and_then(|m| m.on_codex) == Some(false) && meta.and_then(|m| m.on_official) == Some(true);
            let official_missing = meta.and_then(|m| m.on_official) == Some(false) && meta.and_then(|m| m.on_codex) == Some(true);
            if r[0] && codex_missing {
                r.swap(0, 1);
            } else if !r[0] && official_missing {
                r.swap(0, 1);
            } else if let Some(warm) = warm_codex {
                if r[1] == warm {
                    r.swap(0, 1);
                }
            }
        }
        r
    }

    /// Whether this account is enabled and has at least one usable route configured.
    pub fn usable(&self) -> bool {
        !self.route_order(None, None).is_empty()
    }
}

/// Migrates legacy single-route `ChatgptAccount` entries and provider-wide `chatgpt_legacy` / `chatgpt_fast` settings
/// into per-account dual-login records while retaining separate Codex workspaces.
pub(crate) fn migrate_provider(pr: &mut crate::Provider) {
    let d = dir();
    let old_legacy = pr.chatgpt_legacy.take();
    let old_fast = std::mem::replace(&mut pr.chatgpt_fast, false);
    let mut merged: Vec<ChatgptAccount> = Vec::new();

    for mut a in std::mem::take(&mut pr.chatgpt_accounts) {
        if a.cli() {
            merged.push(a);
            continue;
        }
        let legacy = a.codex_key.is_empty() && a.official_key.is_empty();
        if legacy {
            if a.route == CODEX {
                a.codex_key = a.key.clone();
            } else if !a.key.is_empty() {
                a.official_key = a.key.clone();
            }
            if old_fast {
                a.fast = true;
            }
            a.route = match old_legacy {
                Some(true) if !a.codex_key.is_empty() => CODEX.into(),
                Some(false) if !a.official_key.is_empty() => OFFICIAL.into(),
                _ if !a.codex_key.is_empty() => CODEX.into(),
                _ => OFFICIAL.into(),
            };
        } else {
            if old_fast {
                a.fast = true;
            }
            if a.key.is_empty() {
                a.key = if !a.official_key.is_empty() { a.official_key.clone() } else { a.codex_key.clone() };
            }
            if a.route != CODEX && a.route != OFFICIAL {
                a.route = if a.prefers_codex() { CODEX.into() } else { OFFICIAL.into() };
            }
        }

        if a.workspace_id.is_empty() {
            a.workspace_id = read(&d, &a.codex_key).map(|c| c.account_id).unwrap_or_default();
        }

        let norm_email = a.email.trim().to_lowercase();
        let existing = merged.iter_mut().find(|x| {
            !x.cli()
                && ((!a.key.is_empty() && x.key == a.key)
                    || (legacy && !norm_email.is_empty() && x.email.trim().to_lowercase() == norm_email
                        && ((x.codex_key.is_empty() && a.official_key.is_empty() && !a.codex_key.is_empty())
                            || (x.official_key.is_empty() && a.codex_key.is_empty() && !a.official_key.is_empty()))))
        });

        if let Some(ex) = existing {
            if ex.codex_key.is_empty() && !a.codex_key.is_empty() {
                ex.codex_key = a.codex_key;
                ex.workspace_id = a.workspace_id;
            } else if ex.codex_key == a.codex_key && ex.workspace_id.is_empty() {
                ex.workspace_id = a.workspace_id;
            }
            if ex.official_key.is_empty() && !a.official_key.is_empty() {
                ex.official_key = a.official_key;
            }
            ex.granted |= a.granted;
            if ex.plan.is_empty() && !a.plan.is_empty() {
                ex.plan = a.plan;
            }
            ex.disabled = ex.disabled && a.disabled;
            ex.fast |= a.fast;
            if let Some(leg) = old_legacy {
                ex.route = if leg && !ex.codex_key.is_empty() {
                    CODEX.into()
                } else if !leg && !ex.official_key.is_empty() {
                    OFFICIAL.into()
                } else if !ex.codex_key.is_empty() {
                    CODEX.into()
                } else {
                    OFFICIAL.into()
                };
            }
        } else {
            merged.push(a);
        }
    }

    if merged.iter().any(|a| !a.cli()) {
        merged.retain(|a| !a.cli());
    }
    pr.chatgpt_accounts = merged;
}

/// What ccat knows of one ChatGPT model (kept in `config.json`, so pickers and proxy need no network).
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct ChatgptModel {
    pub slug: String,
    pub name: String,
    /// Reasoning efforts the model takes, lowest first (never "ultra": that is Codex's own task delegation).
    pub efforts: Vec<String>,
    pub default_effort: String,
    /// Whether the catalog lists the priority / Fast service tier (`None` when the model endpoint didn't report tiers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// Whether `/codex/models` listed this model (`None` when Codex catalog was not queried).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_codex: Option<bool>,
    /// Whether official `/v1/models` listed this model (`None` when Official catalog was not queried).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_official: Option<bool>,
}

/// An account's secrets. No `Debug` on purpose: nothing here may reach a log by accident.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Creds {
    pub client_id: String,
    pub refresh_token: String,
    pub access_token: String,
    /// Unix seconds.
    pub expires_at: u64,
    pub earliest_refresh_at: u64,
    pub scope: String,
    pub id_token: String,
    pub email: String,
    pub sub: String,
    /// `"codex"` for the Codex OAuth credential; `""` for Official Sign-in-with-ChatGPT.
    pub route: String,
    /// The ChatGPT workspace id the Codex backend expects in `chatgpt-account-id`.
    pub account_id: String,
    pub plan: String,
    /// The refresh token is dead (revoked, expired, reused): needs a new browser sign-in.
    pub reauth: bool,
    /// Legacy field kept for JSON compatibility.
    #[serde(default)]
    pub legacy_refused_at: u64,
    /// When this credential was last signed in (a refresh keeps it): lifts auth blocks set before it.
    pub signed_in: u64,
}

pub enum TokenErr {
    /// Terminal: the user must sign in again.
    SignIn(String),
    /// Server / lock error (non-offline): credentials are kept, try later.
    Later(String),
    /// Offline / DNS / connection / timeout failure: credentials kept and proxy holds without blocking the account.
    Network(String),
}

impl TokenErr {
    pub fn message(&self) -> &str {
        match self {
            TokenErr::SignIn(m) | TokenErr::Later(m) | TokenErr::Network(m) => m,
        }
    }
}

// ---------------------------------------------------------------- small helpers: SHA-256, PKCE, time

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74,
    0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d,
    0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e,
    0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5,
    0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let t1 = v[7].wrapping_add(s1).wrapping_add((v[4] & v[5]) ^ (!v[4] & v[6])).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let t2 = s0.wrapping_add((v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]));
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (o, x) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn challenge(verifier: &str) -> String {
    B64U.encode(sha256(verifier.as_bytes()))
}

pub fn key_of(sub: &str) -> String {
    hex(&sha256(sub.as_bytes()))[..16].to_string()
}

fn unix_time(v: &Value) -> u64 {
    let secs = |n: f64| if n > 1e11 { (n / 1000.0) as u64 } else { n as u64 };
    match v {
        Value::Number(n) => secs(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => s.trim().parse::<f64>().map(secs).unwrap_or_else(|_| rfc3339(s).unwrap_or(0)),
        _ => 0,
    }
}

fn rfc3339(s: &str) -> Option<u64> {
    let (date, time) = s.trim().split_once(['T', 't', ' '])?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let at = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
    let (clock, zone) = time.split_at(at);
    let mut c = clock.split(':');
    let (h, mi) = (c.next()?.parse::<i64>().ok()?, c.next()?.parse::<i64>().ok()?);
    let sec = c.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) as i64;
    let offset = match zone.get(..1) {
        Some(sign @ ("+" | "-")) => {
            let (zh, zm) = zone[1..].split_once(':').unwrap_or((&zone[1..], "0"));
            (if sign == "-" { -1 } else { 1 }) * (zh.parse::<i64>().ok()? * 3600 + zm.parse::<i64>().ok()? * 60)
        }
        _ => 0,
    };
    let y = if m <= 2 { y - 1 } else { y };
    let (era, mp) = (y.div_euclid(400), if m > 2 { m - 3 } else { m + 9 });
    let yoe = y - era * 400;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec - offset).ok()
}

// ---------------------------------------------------------------- credential files

/// `%APPDATA%\ccat\chatgpt`.
pub fn dir() -> PathBuf {
    crate::config_path().with_file_name("chatgpt")
}

fn creds_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

pub fn read(dir: &Path, key: &str) -> Option<Creds> {
    if key.is_empty() {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(creds_path(dir, key)).ok()?).ok()
}

fn make_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let tmp = path.with_extension(format!("{}.{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or(""), std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    open.open(&tmp).and_then(|mut f| f.write_all(data)).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

fn write(dir: &Path, key: &str, c: &Creds) -> Result<(), String> {
    make_dir(dir).map_err(|e| e.to_string())?;
    write_private(&creds_path(dir, key), serde_json::to_string_pretty(c).map_err(|e| e.to_string())?.as_bytes())
}

fn host_id(dir: &Path) -> Result<String, String> {
    let path = dir.join("host-id");
    if let Some(id) = std::fs::read_to_string(&path).ok().map(|t| t.trim().to_string()).filter(|t| t.starts_with("urn:uuid:")) {
        return Ok(id);
    }
    make_dir(dir).map_err(|e| e.to_string())?;
    let id = format!("urn:uuid:{}", uuid());
    write_private(&path, id.as_bytes())?;
    Ok(id)
}

struct Lock(PathBuf);

impl Lock {
    fn take(dir: &Path, key: &str) -> Result<Lock, TokenErr> {
        let path = dir.join(format!("{key}.lock"));
        let _ = make_dir(dir);
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Lock(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
                    if age.is_some_and(|a| a > Duration::from_secs(60)) {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                Err(e) => return Err(TokenErr::Later(format!("could not lock the ChatGPT sign-in: {e}"))),
            }
            if Instant::now() > end {
                return Err(TokenErr::Later("another ccat is refreshing this ChatGPT sign-in; try again".into()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Returns a valid `(access_token, expires_at)` for credential file `key`, refreshing under `<key>.lock` when needed.
pub fn access(dir: &Path, key: &str, rejected: Option<&str>, refresh: &dyn Fn(&Creds) -> Result<Creds, TokenErr>) -> Result<(String, u64), TokenErr> {
    let again = || TokenErr::SignIn("This Codex login must be signed in again.".into());
    let usable = |c: &Creds| c.expires_at > now() + EARLY && Some(c.access_token.as_str()) != rejected;
    let c = read(dir, key).ok_or_else(again)?;
    if c.reauth {
        return Err(again());
    }
    if usable(&c) {
        return Ok((c.access_token, c.expires_at));
    }
    let _lock = Lock::take(dir, key)?;
    let mut c = read(dir, key).ok_or_else(again)?;
    if c.reauth {
        return Err(again());
    }
    if usable(&c) {
        return Ok((c.access_token, c.expires_at));
    }
    if now() < c.earliest_refresh_at {
        return match c.expires_at > now() && Some(c.access_token.as_str()) != rejected {
            true => Ok((c.access_token, c.expires_at)),
            false => Err(TokenErr::Later("too early to refresh this ChatGPT sign-in".into())),
        };
    }
    let refreshed = refresh(&c).and_then(|n| {
        if c.route == CODEX && !c.account_id.is_empty() && n.account_id != c.account_id {
            return Err(TokenErr::SignIn("OpenAI refreshed the login for a different workspace. Sign in to this workspace again.".into()));
        }
        Ok(n)
    });
    match refreshed {
        Ok(n) => {
            write(dir, key, &n).map_err(|e| TokenErr::Later(format!("could not save the ChatGPT sign-in: {e}")))?;
            Ok((n.access_token, n.expires_at))
        }
        Err(TokenErr::SignIn(m)) => {
            c.reauth = true;
            let _ = write(dir, key, &c);
            Err(TokenErr::SignIn(m))
        }
        Err(e) => Err(e),
    }
}

/// True when an account has NO healthy login for any route it can use.
pub fn account_needs_signin(acc: &ChatgptAccount) -> bool {
    let d = dir();
    let codex_ok = acc.has_codex() && !signed_out(&d, acc.eff_codex_key());
    let off_ok = acc.official_usable() && !signed_out(&d, acc.eff_official_key());
    let pref = acc.prefers_codex();
    if acc.fallback_route {
        !(codex_ok || off_ok)
    } else if pref {
        !codex_ok
    } else {
        !off_ok
    }
}

/// Inspects both login slots `(codex_slot, official_slot)` of `acc` on disk.
pub fn account_slots(acc: &ChatgptAccount) -> (SlotState, SlotState) {
    account_slots_in(&dir(), acc)
}

fn account_slots_in(dir: &Path, acc: &ChatgptAccount) -> (SlotState, SlotState) {
    let cx_key = acc.eff_codex_key();
    let cx = if cx_key.is_empty() {
        SlotState::Missing
    } else if signed_out(dir, cx_key) {
        SlotState::Expired
    } else {
        SlotState::Connected
    };

    let of_key = acc.eff_official_key();
    let of = if of_key.is_empty() {
        SlotState::Missing
    } else if !acc.granted {
        SlotState::NotGranted
    } else if signed_out(dir, of_key) {
        SlotState::Expired
    } else {
        SlotState::Connected
    };
    (cx, of)
}

fn signed_out_by(c: Option<&Creds>) -> bool {
    c.is_none_or(|c| c.reauth || (c.route != CODEX && !c.scope.split_whitespace().any(|s| s == PLAN_SCOPE)))
}

fn signed_out(dir: &Path, key: &str) -> bool {
    signed_out_by(read(dir, key).as_ref())
}

// ---------------------------------------------------------------- OpenAI endpoints

fn oauth_code(v: &Value) -> &str {
    v["error"].as_str().or(v["error"]["code"].as_str()).unwrap_or("")
}

fn token_post(url: &str, form: &[(&str, &str)]) -> Result<Value, TokenErr> {
    let mut res = agent(Some(Duration::from_secs(30))).post(url).send_form(form.iter().copied()).map_err(|e| {
        let msg = format!("OpenAI token request failed: {e}");
        if crate::common::is_network_error(&e) { TokenErr::Network(msg) } else { TokenErr::Later(msg) }
    })?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    if status == 200 {
        return Ok(v);
    }
    let why = v["error_description"].as_str().or(v["error"]["message"].as_str()).unwrap_or(oauth_code(&v));
    let msg = format!("OpenAI token request failed ({status}): {why}");
    Err(if TERMINAL.contains(&oauth_code(&v)) { TokenErr::SignIn(msg) } else { TokenErr::Later(msg) })
}

fn apply(c: &mut Creds, v: &Value) -> Result<(), TokenErr> {
    let access = v["access_token"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| TokenErr::Later("OpenAI returned no access token".into()))?;
    c.access_token = access.to_string();
    c.expires_at = now() + v["expires_in"].as_u64().unwrap_or(3600);
    c.earliest_refresh_at = unix_time(&v["earliest_refresh_at"]);
    for (field, key) in [(&mut c.refresh_token, "refresh_token"), (&mut c.scope, "scope"), (&mut c.id_token, "id_token")] {
        if let Some(s) = v[key].as_str().filter(|s| !s.is_empty()) {
            *field = s.to_string();
        }
    }
    Ok(())
}

fn fill_profile(c: &mut Creds) {
    let (account_id, plan, ..) = codex_profile(&c.access_token, &c.id_token);
    for (field, new) in [(&mut c.account_id, account_id), (&mut c.plan, plan)] {
        if !new.is_empty() {
            *field = new;
        }
    }
}

fn refresh_tokens(c: &Creds) -> Result<Creds, TokenErr> {
    let mut n = c.clone();
    let v = if c.route == CODEX {
        token_post(CODEX_TOKEN_URL, &[("grant_type", "refresh_token"), ("client_id", &c.client_id), ("refresh_token", &c.refresh_token)])?
    } else {
        token_post(TOKEN_URL, &[("grant_type", "refresh_token"), ("client_id", &c.client_id), ("refresh_token", &c.refresh_token), ("resource", RESOURCE)])?
    };
    apply(&mut n, &v)?;
    fill_profile(&mut n);
    Ok(n)
}

fn claims(jwt: &str) -> Value {
    jwt.split('.').nth(1).and_then(|p| B64U.decode(p.trim_end_matches('=')).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn codex_profile(access: &str, id: &str) -> (String, String, String, String) {
    let (a, i) = (claims(access), claims(id));
    let auth = |k: &str| a[AUTH_CLAIM][k].as_str().or(i[AUTH_CLAIM][k].as_str()).unwrap_or("").trim().to_string();
    let email = a["https://api.openai.com/profile"]["email"]
        .as_str()
        .or(i["https://api.openai.com/profile"]["email"].as_str())
        .or(i["email"].as_str())
        .unwrap_or("");
    (
        auth("chatgpt_account_id"),
        auth("chatgpt_plan_type").to_lowercase(),
        email.trim().to_lowercase(),
        i["sub"].as_str().or(a["sub"].as_str()).unwrap_or("").to_string(),
    )
}

fn codex_headers(token: &str, account_id: &str) -> Vec<(&'static str, String)> {
    let mut h = vec![("Authorization", format!("Bearer {token}"))];
    if !account_id.is_empty() {
        h.push(("chatgpt-account-id", account_id.to_string()));
    }
    h.extend([
        ("originator", ORIGINATOR.to_string()),
        ("OpenAI-Beta", "responses=experimental".to_string()),
        ("version", CODEX_VERSION.to_string()),
        ("User-Agent", concat!("ccat/", env!("CARGO_PKG_VERSION")).to_string()),
    ]);
    h
}

fn get_json(url: &str, headers: &[(&str, String)]) -> Result<Value, String> {
    let mut req = agent(Some(Duration::from_secs(30))).get(url).header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let mut res = req.call().map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("response is not JSON: {e}"))?;
    if status != 200 {
        return Err(format!("Codex request failed ({status}): {}", error_fields(&v).1));
    }
    Ok(v)
}

/// Fetches models for a single credential key (`codex == true` queries `/codex/models`, else `/v1/models`).
pub fn list_models(cred_key: &str, codex: bool) -> Result<Vec<ChatgptModel>, String> {
    let d = dir();
    let creds = read(&d, cred_key).ok_or("This Codex login must be signed in again.")?;
    let (token, _) = access(&d, cred_key, None, &refresh_tokens).map_err(|e| e.message().to_string())?;
    if codex || creds.route == CODEX {
        let url = format!("{CODEX_BASE}/codex/models?client_version={CODEX_VERSION}");
        let v = get_json(&url, &codex_headers(&token, &creds.account_id))?;
        let mut out = parse_models(v["models"].as_array().ok_or("response has no `models`")?);
        for m in &mut out {
            m.on_codex = Some(true);
        }
        return Ok(out);
    }
    let v = get_json(&format!("{API}/models"), &[("Authorization", format!("Bearer {token}"))])?;
    let mut out = parse_models(v["models"].as_array().ok_or("response has no `models`")?);
    for m in &mut out {
        m.on_official = Some(true);
    }
    Ok(out)
}

/// Fetches and merges the model catalog across enabled Codex workspaces (`/codex/models`) and
/// Official API (`/v1/models`: newly released models not yet gated into `CODEX_VERSION`), in parallel when both exist.
pub fn list_models_for_accounts(accounts: &[ChatgptAccount]) -> Result<Vec<ChatgptModel>, String> {
    let d = dir();
    let cx_keys: Vec<_> = accounts
        .iter()
        .filter(|a| !a.disabled && a.has_codex())
        .map(ChatgptAccount::eff_codex_key)
        .filter(|k| !signed_out(&d, k))
        .collect();
    let of_key = accounts
        .iter()
        .filter(|a| !a.disabled && a.official_usable())
        .map(|a| a.eff_official_key().to_string())
        .find(|k| !signed_out(&d, k));

    if cx_keys.is_empty() && of_key.is_none() {
        // Fall back to trying any configured credential so a refreshable token still gets a chance.
        let any_cx = accounts.iter().filter(|a| !a.disabled && a.has_codex()).map(|a| a.eff_codex_key().to_string()).next();
        let any_of = accounts.iter().filter(|a| !a.disabled && a.official_usable()).map(|a| a.eff_official_key().to_string()).next();
        return match (any_cx, any_of) {
            (Some(k), _) => list_models(&k, true),
            (None, Some(k)) => list_models(&k, false),
            (None, None) => Err("Sign in to at least one Codex account (and turn it on) first.".into()),
        };
    }

    let (cx_res, of_res) = std::thread::scope(|s| {
        let h_cx = (!cx_keys.is_empty()).then(|| s.spawn(move || {
            let mut models = Vec::new();
            let mut seen = HashSet::new();
            let mut first_error = None;
            let mut fetched = false;
            for key in cx_keys {
                match list_models(key, true) {
                    Ok(catalog) => {
                        fetched = true;
                        models.extend(catalog.into_iter().filter(|model| seen.insert(model.slug.clone())));
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if fetched {
                Ok((models, first_error.is_none()))
            } else {
                Err(first_error.unwrap())
            }
        }));
        let h_of = of_key.as_deref().map(|k| s.spawn(move || list_models(k, false)));
        (h_cx.and_then(|h| h.join().ok()), h_of.and_then(|h| h.join().ok()))
    });

    match (cx_res, of_res) {
        (Some(Ok((mut cx, complete))), Some(Ok(of))) => {
            let of_slugs: HashSet<&str> = of.iter().map(|m| m.slug.as_str()).collect();
            for m in &mut cx {
                m.on_codex = Some(true);
                m.on_official = Some(of_slugs.contains(m.slug.as_str()));
            }
            let cx_slugs: HashSet<String> = cx.iter().map(|m| m.slug.clone()).collect();
            for mut m in of {
                if !cx_slugs.contains(&m.slug) {
                    m.on_codex = complete.then_some(false);
                    m.on_official = Some(true);
                    cx.push(m);
                }
            }
            Ok(cx)
        }
        (Some(Ok((cx, _))), _) => Ok(cx),
        (_, Some(Ok(of))) => Ok(of),
        (Some(Err(e)), _) | (_, Some(Err(e))) => Err(e),
        _ => Err("Sign in to at least one Codex account first.".into()),
    }
}

fn model_of(m: &Value) -> ChatgptModel {
    let efforts = m["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["effort"].as_str().or(l.as_str()))
        .filter(|e| *e != "ultra")
        .map(String::from)
        .collect();
    let tiers = m.get("service_tiers").and_then(Value::as_array);
    let speeds = m.get("additional_speed_tiers").and_then(Value::as_array);
    let fast = (tiers.is_some() || speeds.is_some()).then(|| {
        tiers.into_iter().flatten().any(|t| matches!(t["id"].as_str().or(t.as_str()), Some("priority" | "fast")))
            || speeds.into_iter().flatten().any(|s| matches!(s.as_str(), Some("fast" | "priority")))
    });
    ChatgptModel {
        slug: m["slug"].as_str().unwrap_or("").into(),
        name: m["display_name"].as_str().unwrap_or("").into(),
        efforts,
        default_effort: m["default_reasoning_level"].as_str().unwrap_or("").into(),
        fast,
        on_codex: None,
        on_official: None,
    }
}

fn parse_models(api: &[Value]) -> Vec<ChatgptModel> {
    api.iter()
        .filter(|m| m["visibility"] == "list")
        .map(model_of)
        .filter(|m| !m.slug.is_empty() && !crate::common::is_disabled_model(&m.slug))
        .collect()
}

const ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

pub fn clamp_effort(wanted: &str, supported: &[String]) -> String {
    let at = ORDER.iter().position(|e| *e == wanted).unwrap_or(2);
    let has = |i: usize| supported.iter().any(|s| s == ORDER[i]);
    if supported.is_empty() {
        return ORDER[at.min(4)].into();
    }
    let pick = (0..=at).rev().chain(at + 1..ORDER.len()).find(|&i| has(i));
    pick.map_or_else(|| supported[0].clone(), |i| ORDER[i].into())
}

/// `(access_token, ChatGPT account id)` for credential file `cred_key`, refreshed under its lock.
pub fn account_token(cred_key: &str) -> Result<(String, String), String> {
    let d = dir();
    let (token, _) = access(&d, cred_key, None, &refresh_tokens).map_err(|e| e.message().to_string())?;
    let id = read(&d, cred_key).map(|c| c.account_id).unwrap_or_default();
    Ok((token, id))
}

fn remove_cred_files(d: &Path, cred_key: &str) {
    if cred_key.is_empty() {
        return;
    }
    for f in [format!("{cred_key}.json"), format!("{cred_key}.lock")] {
        let _ = std::fs::remove_file(d.join(f));
    }
}

/// Disconnects only the Codex login file (`<codex_key>.json`).
pub fn disconnect_codex(codex_key: &str) {
    remove_cred_files(&dir(), codex_key);
}

/// Revokes the Official API refresh token at OpenAI and deletes `<official_key>.json`. Blocking: run on a thread.
pub fn disconnect_official(official_key: &str) {
    if official_key.is_empty() {
        return;
    }
    let d = dir();
    if let Some(c) = read(&d, official_key).filter(|c| c.route != CODEX) {
        if let Err(e) = revoke(&c) {
            log(&format!("Codex sign-out: could not revoke Official token at OpenAI ({e}); deleting local copy anyway"));
        }
    }
    remove_cred_files(&d, official_key);
}

/// Signs out and deletes all stored credential files of an entire `ChatgptAccount`. Blocking: run on a thread.
pub fn sign_out_account(acc: &ChatgptAccount) {
    let of = acc.eff_official_key();
    let cx = acc.eff_codex_key();
    if !of.is_empty() {
        disconnect_official(of);
    }
    if !cx.is_empty() && cx != of {
        disconnect_codex(cx);
    }
    if !acc.key.is_empty() && acc.key != of && acc.key != cx {
        remove_cred_files(&dir(), &acc.key);
    }
}

fn revoke(c: &Creds) -> Result<(), String> {
    let a = agent(Some(Duration::from_secs(10)));
    let mut res = a.get(DISCOVERY_URL).call().map_err(|e| e.to_string())?;
    let found: Value = serde_json::from_str(&res.body_mut().read_to_string().map_err(|e| e.to_string())?).unwrap_or_default();
    let url = found["revocation_endpoint"].as_str().ok_or("no revocation_endpoint")?;
    let res = a
        .post(url)
        .send_form([("token", c.refresh_token.as_str()), ("token_type_hint", "refresh_token"), ("client_id", c.client_id.as_str())])
        .map_err(|e| e.to_string())?;
    match res.status().as_u16() {
        200..=299 => Ok(()),
        s => Err(format!("revocation answered {s}")),
    }
}

// ---------------------------------------------------------------- browser sign-in

fn authorize_url(port: u16, host: &str, state: &str, nonce: &str, verifier: &str, again: Option<(&str, &str, &str)>) -> String {
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let mut q = vec![
        ("response_type", "code"),
        ("client_id", again.map_or(FIRST_CLIENT, |a| a.0)),
        ("ext_agent_host_id", host),
        ("redirect_uri", &redirect),
        ("scope", SCOPES),
        ("resource", RESOURCE),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge_method", "S256"),
    ];
    let code_challenge = challenge(verifier);
    q.push(("code_challenge", &code_challenge));
    match again {
        None => q.extend([("agent_name_hint", "ccat"), ("prompt", "login")]),
        Some((_, id_token, email)) => {
            q.extend([("id_token_hint", id_token), ("login_hint", email)].into_iter().filter(|(_, v)| !v.is_empty()));
        }
    }
    format!("{AUTH_URL}?{}", q.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect::<Vec<_>>().join("&"))
}

fn codex_authorize_url(state: &str, verifier: &str, email: &str) -> String {
    let code_challenge = challenge(verifier);
    let mut q = vec![
        ("response_type", "code"),
        ("client_id", CODEX_CLIENT),
        ("redirect_uri", CODEX_REDIRECT),
        ("scope", CODEX_SCOPE),
        ("code_challenge", &code_challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", ORIGINATOR),
        ("prompt", "login"),
    ];
    if !email.is_empty() {
        q.push(("login_hint", email));
    }
    format!("{CODEX_AUTH_URL}?{}", q.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect::<Vec<_>>().join("&"))
}

fn save_login(dir: &Path, previous_key: Option<&str>, creds: &mut Creds) -> Result<String, String> {
    let route = if creds.route == CODEX { CODEX } else { OFFICIAL };
    let email = creds.email.trim().to_lowercase();
    let identity = if creds.sub.is_empty() { &creds.account_id } else { &creds.sub };
    let legacy = key_of(&format!("{route}:{}", if creds.sub.is_empty() && !email.is_empty() { &email } else { identity }));
    let previous_format = key_of(&format!("{route}:{identity}:{email}"));
    let scoped_key = if route == CODEX {
        key_of(&format!("{route}:{identity}:{email}:{}", creds.account_id))
    } else {
        previous_format.clone()
    };

    // A targeted sign-in can return a different user or workspace.
    let same_login = [previous_key, Some(&legacy), Some(&previous_format), Some(&scoped_key)].into_iter().flatten().find_map(|key| {
        let saved = read(dir, key)?;
        let same_subject = if creds.sub.is_empty() {
            !email.is_empty() && saved.sub.is_empty() && saved.account_id == *identity && saved.email.trim().eq_ignore_ascii_case(&email)
        } else {
            saved.sub == *identity
        };
        let saved_email = saved.email.trim().to_lowercase();
        (saved.route == creds.route && same_subject && (route != CODEX || saved.account_id == creds.account_id)
            && (email.is_empty() || saved_email.is_empty() || saved_email == email))
            .then(|| (key.to_string(), saved.email))
    });
    let key = if let Some((key, saved_email)) = same_login {
        if email.is_empty() {
            creds.email = saved_email;
        }
        key
    } else {
        scoped_key
    };
    let _lock = Lock::take(dir, &key).map_err(|e| e.message().to_string())?;
    write(dir, &key, creds)?;
    Ok(key)
}

/// Outcome of a completed browser sign-in (`Codex` or `Official API`).
#[derive(Clone, Debug)]
pub struct LoginOutcome {
    /// `ChatgptAccount::key` when started from inside a specific account card; `None` when adding a new account.
    pub target_key: Option<String>,
    pub codex: bool,
    pub cred_key: String,
    pub email: String,
    pub sub: String,
    pub workspace_id: String,
    pub plan: String,
    pub granted: bool,
}

/// Links a completed login to its existing card or creates a card for the new user or workspace.
pub fn apply_login(accounts: &mut Vec<ChatgptAccount>, out: LoginOutcome) -> Option<String> {
    accounts.retain(|a| !a.cli());
    let email = out.email.trim();
    let norm_email = email.to_lowercase();
    let same_email = |a: &ChatgptAccount| !norm_email.is_empty() && a.email.trim().to_lowercase() == norm_email;
    let workspace_matches = |a: &ChatgptAccount| {
        !out.workspace_id.is_empty() && out.workspace_id == a.workspace_id && same_email(a)
    };

    let attach = |a: &mut ChatgptAccount, out: &LoginOutcome| {
        if out.codex {
            if !a.codex_key.is_empty() && a.codex_key != out.cred_key {
                remove_cred_files(&dir(), &a.codex_key);
            }
            a.codex_key = out.cred_key.clone();
            a.workspace_id = out.workspace_id.clone();
            if !a.official_usable() || a.route.is_empty() {
                a.route = CODEX.into();
            }
        } else {
            if !a.official_key.is_empty() && a.official_key != out.cred_key {
                remove_cred_files(&dir(), &a.official_key);
            }
            a.official_key = out.cred_key.clone();
            a.granted = out.granted;
            if !a.has_codex() || a.route.is_empty() {
                a.route = OFFICIAL.into();
            }
        }
        if !out.email.is_empty() {
            a.email = out.email.clone();
        }
        if !out.plan.is_empty() {
            a.plan = out.plan.clone();
        }
    };

    let target = out.target_key.as_ref().and_then(|key| accounts.iter().position(|a| &a.key == key));
    let existing = accounts.iter()
        .position(|a| a.cred_key(out.codex) == out.cred_key)
        .or_else(|| accounts.iter().position(|a| out.codex && workspace_matches(a)))
        .or_else(|| target.filter(|&i| same_email(&accounts[i]) && (!out.codex || accounts[i].workspace_id.is_empty())))
        .or_else(|| {
            let mut matches = accounts.iter().enumerate().filter(|(_, a)| same_email(a));
            let (i, a) = matches.next()?;
            let can_link = !out.codex || (!a.has_codex() && a.workspace_id.is_empty());
            (can_link && matches.next().is_none()).then_some(i)
        });
    let note = target.filter(|i| Some(*i) != existing).map(|i| {
        if out.codex && same_email(&accounts[i]) {
            "Signed in to a different Codex workspace. It has its own card.".into()
        } else if same_email(&accounts[i]) {
            "This Official API login is already linked to another card.".into()
        } else if email.is_empty() {
            "The sign-in returned no email. Its login is on a separate account card.".into()
        } else {
            format!("Signed in as {email}. Its login is on a separate card from {}.", accounts[i].display_email())
        }
    });

    if let Some(i) = existing {
        attach(&mut accounts[i], &out);
        return note.or_else(|| (target.is_none() && !email.is_empty()).then(|| {
            if out.codex {
                "Updated the existing Codex workspace card.".into()
            } else {
                format!("Signed in as {email} and updated its existing account card.")
            }
        }));
    }

    let mut acct_key = if out.codex {
        key_of(&format!("workspace:{}", out.cred_key))
    } else if !out.sub.is_empty() {
        key_of(&out.sub)
    } else if !email.is_empty() {
        key_of(&norm_email)
    } else {
        key_of(&out.cred_key)
    };
    if accounts.iter().any(|a| a.key == acct_key) {
        acct_key = out.cred_key.clone();
    }
    let mut fresh = ChatgptAccount {
        key: acct_key,
        email: out.email.clone(),
        plan: out.plan.clone(),
        route: if out.codex { CODEX.into() } else { OFFICIAL.into() },
        fallback_route: true,
        ..Default::default()
    };
    attach(&mut fresh, &out);
    accounts.push(fresh);
    note
}

pub struct Login {
    listener: TcpListener,
    state: String,
    nonce: String,
    verifier: String,
    redirect: String,
    saved_client: Option<String>,
    existing_cred_key: Option<String>,
    target_key: Option<String>,
    codex: bool,
    dir: PathBuf,
    pub url: String,
}

impl Login {
    /// `again`: an existing `ChatgptAccount` when signing in from an account card (keeps Official `client_id` & hints);
    /// `None` when adding a brand-new account. `codex`: `true` for Codex OAuth, `false` for Official API OAuth.
    pub fn start(again: Option<&ChatgptAccount>, codex: bool) -> Result<Login, String> {
        Self::start_in(&dir(), again, codex)
    }

    fn start_in(dir: &Path, again: Option<&ChatgptAccount>, codex: bool) -> Result<Login, String> {
        let listener = if codex {
            TcpListener::bind(("127.0.0.1", CODEX_PORT))
        } else {
            TcpListener::bind(("127.0.0.1", CODEX_PORT)).or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        }
        .map_err(|e| {
            if codex {
                format!("Port {CODEX_PORT} is busy (another Codex login may still be open); finish or close it and try again: {e}")
            } else {
                format!("Could not listen for the ChatGPT sign-in: {e}")
            }
        })?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let verifier = B64U.encode(random_hex(32));
        let (state, nonce) = (random_hex(16), random_hex(16));
        let target_key = again.map(|a| a.key.clone()).filter(|k| !k.is_empty());
        let existing_cred_key = again.map(|a| a.cred_key(codex).to_string()).filter(|k| !k.is_empty());

        let login = |url: String, redirect: String, saved_client: Option<String>| Login {
            listener,
            state: state.clone(),
            nonce: nonce.clone(),
            verifier: verifier.clone(),
            redirect,
            saved_client,
            existing_cred_key: existing_cred_key.clone(),
            target_key: target_key.clone(),
            codex,
            dir: dir.to_path_buf(),
            url,
        };
        if codex {
            let email = again.map_or("", |a| a.email.trim());
            return Ok(login(codex_authorize_url(&state, &verifier, email), CODEX_REDIRECT.into(), None));
        }
        let saved = existing_cred_key.as_deref().and_then(|k| read(dir, k)).filter(|c| !c.client_id.is_empty());
        let hint = saved.as_ref().map(|c| (c.client_id.as_str(), c.id_token.as_str(), c.email.as_str()));
        let url = authorize_url(port, &host_id(dir)?, &state, &nonce, &verifier, hint);
        Ok(login(url, format!("http://127.0.0.1:{port}/auth/callback"), saved.map(|c| c.client_id)))
    }

    pub fn finish(self, cancel: &AtomicBool) -> Result<LoginOutcome, String> {
        let q = antigravity::accept(&self.listener, cancel, "/auth/callback", &self.state, "ChatGPT").map_err(|e| {
            if e.contains("access_denied") {
                "Sign-in was declined in ChatGPT.".to_string()
            } else {
                e
            }
        })?;
        let code = &q["code"];
        if self.codex {
            return self.finish_codex(code);
        }
        let issued = q.get("client_id").filter(|c| !c.is_empty());
        let client = match (&self.saved_client, issued) {
            (None, Some(id)) => id.clone(),
            (None, None) => return Err("OpenAI did not issue a client id for ccat; try again.".into()),
            (Some(old), Some(id)) if id != old => return Err("OpenAI answered with a different client id than this account's; refusing it.".into()),
            (Some(old), _) => old.clone(),
        };
        let tok = token_post(
            TOKEN_URL,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client),
                ("code", code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", RESOURCE),
            ],
        )
        .map_err(|e| e.message().to_string())?;
        let (sub, email) = check_id_token(tok["id_token"].as_str().unwrap_or(""), &client, &self.nonce, now())?;
        let mut c = Creds {
            client_id: client,
            email: email.clone(),
            sub: sub.clone(),
            signed_in: now(),
            ..Default::default()
        };
        apply(&mut c, &tok).map_err(|e| e.message().to_string())?;
        if c.refresh_token.is_empty() {
            return Err("OpenAI returned no refresh token; try again.".into());
        }
        fill_profile(&mut c);
        let granted = c.scope.split_whitespace().any(|s| s == PLAN_SCOPE);
        let cred_key = save_login(&self.dir, self.existing_cred_key.as_deref(), &mut c)?;
        let email = c.email;
        log(&format!("Codex (Official API) signed in {email} (plan usage {})", if granted { "granted" } else { "NOT granted" }));
        Ok(LoginOutcome {
            target_key: self.target_key,
            codex: false,
            cred_key,
            email,
            sub,
            workspace_id: String::new(),
            plan: c.plan,
            granted,
        })
    }

    fn finish_codex(&self, code: &str) -> Result<LoginOutcome, String> {
        let tok = token_post(
            CODEX_TOKEN_URL,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", CODEX_CLIENT),
                ("code", code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", CODEX_REDIRECT),
            ],
        )
        .map_err(|e| e.message().to_string())?;
        let mut c = Creds {
            client_id: CODEX_CLIENT.into(),
            route: CODEX.into(),
            signed_in: now(),
            ..Default::default()
        };
        apply(&mut c, &tok).map_err(|e| e.message().to_string())?;
        let (account_id, plan, email, sub) = codex_profile(&c.access_token, &c.id_token);
        if account_id.is_empty() || c.refresh_token.is_empty() {
            return Err("OpenAI's Codex sign-in returned no ChatGPT account id or refresh token; try again.".into());
        }
        if email.is_empty() && sub.is_empty() {
            return Err("OpenAI's Codex sign-in did not identify the signed-in user; try again.".into());
        }
        (c.account_id, c.plan, c.email, c.sub) = (account_id, plan.clone(), email, sub.clone());
        let cred_key = save_login(&self.dir, self.existing_cred_key.as_deref(), &mut c)?;
        let email = c.email;
        log(&format!("Codex signed in {email} (plan {plan})"));
        Ok(LoginOutcome {
            target_key: self.target_key.clone(),
            codex: true,
            cred_key,
            email,
            sub,
            workspace_id: c.account_id,
            plan,
            granted: true,
        })
    }
}

fn check_id_token(jwt: &str, client_id: &str, nonce: &str, now: u64) -> Result<(String, String), String> {
    let bad = |what: &str| format!("OpenAI's ID token is not valid ({what}); try again.");
    let payload = jwt.split('.').nth(1).ok_or_else(|| bad("missing"))?;
    let claims: Value = B64U
        .decode(payload.trim_end_matches('='))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| bad("unreadable"))?;
    let aud = &claims["aud"];
    match () {
        _ if claims["iss"] != ISSUER => Err(bad("issuer")),
        _ if !(aud == client_id || aud.as_array().is_some_and(|a| a.iter().any(|x| x == client_id))) => Err(bad("audience")),
        _ if claims["exp"].as_u64().is_none_or(|e| e <= now) => Err(bad("expired")),
        _ if claims["nonce"] != nonce => Err(bad("nonce")),
        _ => match claims["sub"].as_str().filter(|s| !s.is_empty()) {
            Some(sub) => Ok((sub.to_string(), claims["email"].as_str().unwrap_or("").to_string())),
            None => Err(bad("no subject")),
        },
    }
}

// ---------------------------------------------------------------- errors

pub struct Denied {
    pub failure: Failure,
    /// Keep the `(account, route)` out of rotation this many seconds; `None`: request/capability fault.
    pub block: Option<u64>,
    /// What an `unsupported_capability` refusal named (`error.param`); `""` otherwise.
    pub param: String,
    /// Upstream error code (`usage_limit_reached`, `subscription_sharing_usage_limit_exceeded`, `context_length_exceeded`, …).
    pub code: String,
}

pub fn error_fields(v: &Value) -> (String, String, String) {
    let e = [&v["error"], &v["response"]["error"], v]
        .into_iter()
        .find(|e| e["message"].is_string() || e["code"].is_string() || e["type"].is_string() && e.get("type") != Some(&Value::String("error".into())))
        .unwrap_or(&Value::Null);
    let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
    (if e["code"].is_string() { s("code") } else { s("type") }, s("message"), s("param"))
}

pub fn classify(status: u16, code: &str, message: &str, param: &str) -> Denied {
    let tier_refused = matches!(status, 0 | 400) && (param.contains("service_tier") || message.to_ascii_lowercase().contains("service_tier"));
    let (st, block) = match code {
        "subscription_sharing_usage_limit_exceeded" | "usage_limit_reached" => (429, Some(3600)),
        "token_revoked" | "token_invalidated" | "invalid_token" | "token_expired" => (401, Some(86_400)),
        "usage_not_included" => (403, Some(86_400)),
        "subscription_sharing_user_not_eligible" => (403, Some(86_400)),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => (503, Some(30)),
        "subscription_sharing_unsupported_capability" => (400, None),
        "subscription_sharing_route_not_supported" => (403, None),
        "subscription_sharing_invalid_user" => (401, Some(86_400)),
        "chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context" => (403, Some(86_400)),
        "context_length_exceeded" => (400, None),
        _ if tier_refused => (400, None),
        _ if status == 0 => (502, Some(30)),
        _ if status >= 500 => (status, Some(30)),
        _ if status == 429 => (429, Some(60)),
        _ if status == 401 || status == 403 => (status, Some(3600)),
        _ => (status, None),
    };
    let unsupported = code == "subscription_sharing_unsupported_capability";
    let message = match (unsupported, param.is_empty()) {
        _ if code == "context_length_exceeded" => format!("prompt is too long: {message}"),
        (true, false) => format!("Codex: {message} (unsupported: {param})"),
        _ => format!("Codex: {message}"),
    };
    let out_param = if unsupported {
        param.to_string()
    } else if tier_refused && st == 400 {
        if param.is_empty() { "service_tier".to_string() } else { param.to_string() }
    } else {
        String::new()
    };
    Denied {
        failure: Failure {
            status: st,
            message,
            retry_after: block.filter(|_| st == 429),
            network: false,
            model_stop: false,
        },
        block,
        param: out_param,
        code: code.to_string(),
    }
}

pub fn with_reset(mut d: Denied, v: &Value) -> Denied {
    let e = [&v["error"], &v["response"]["error"], v]
        .into_iter()
        .find(|e| e["message"].is_string() || e["code"].is_string())
        .unwrap_or(&Value::Null);
    let secs = e["resets_in_seconds"]
        .as_u64()
        .or_else(|| Some(unix_time(&e["resets_at"]).saturating_sub(now())).filter(|s| *s > 0));
    if let (429, Some(secs)) = (d.failure.status, secs) {
        (d.block, d.failure.retry_after) = (Some(secs.max(1)), Some(secs.max(1)));
    }
    d
}

/// True when a 400/403/404 refusal indicates that this specific route (`Codex` vs `Official API`) does not serve `model`
/// (e.g. `CODEX_VERSION` gate, `subscription_sharing_route_not_supported`, or `model_not_found`), so the other route on
/// the same account should take over.
pub fn is_route_model_refusal(status: u16, code: &str, message: &str) -> bool {
    if code == "subscription_sharing_route_not_supported" || code == "model_not_found" {
        return true;
    }
    let m = message.to_ascii_lowercase();
    matches!(status, 400 | 403 | 404)
        && m.contains("model")
        && ["newer version", "upgrade", "not supported", "does not exist", "not found"]
            .iter()
            .any(|k| m.contains(k))
}

fn limit_headers(h: &ureq::http::HeaderMap) -> Vec<String> {
    h.iter()
        .filter(|(k, _)| ["ratelimit", "limit", "usage"].iter().any(|w| k.as_str().contains(w)) && !k.as_str().contains("auth"))
        .map(|(k, v)| match v.to_str().ok().filter(|v| v.trim().parse::<f64>().is_ok()) {
            Some(n) => format!("{k}={n}"),
            None => k.to_string(),
        })
        .collect()
}

// ---------------------------------------------------------------- account pool

const MAX_SESSION_TOOLS: usize = 64;

#[derive(Default)]
pub struct Pool {
    pub accounts: Arc<RwLock<Vec<ChatgptAccount>>>,
    dir: PathBuf,
    base: String,
    codex_base: String,
    /// Persistent HTTP/TLS connection pool reused across all turns to avoid TCP+TLS handshakes per request.
    http: Option<ureq::Agent>,
    /// Access tokens by `cred_key` (`codex_key` or `official_key`), cached in memory until 5 minutes before expiry.
    cache: Mutex<HashMap<String, (String, Instant)>>,
    /// Per-`(account_key, codex_route)` block state: `(until, status, message)`.
    blocked: Mutex<HashMap<(String, bool), (Instant, u16, String)>>,
    /// Unix timestamp when each `(account_key, codex_route)` block was set.
    since: Mutex<HashMap<(String, bool), u64>>,
    /// Cache-affinity + per-account `wham/usage` quota scheduler.
    scheduler: Mutex<selection::Scheduler>,
    /// `(account_key, codex_route, model_slug)` entries where `service_tier` was refused.
    no_fast: Mutex<HashSet<(String, bool, String)>>,
    /// `(account_key, codex_route, model_slug)` entries where the model was refused.
    no_model_route: Mutex<HashSet<(String, bool, String)>>,
    /// Bounded LRU of `(session, wrap, instructions_hash, tools)` to preserve prompt-cache prefix on toolless sub-turns.
    session_tools: Mutex<Vec<(String, bool, u64, Vec<Value>)>>,
    /// Official API refused `prompt_cache_key` once: dropped for the rest of the process on Official route.
    pub no_cache_key: AtomicBool,
    pub(crate) refresher: Option<fn(&Creds) -> Result<Creds, TokenErr>>,
    pub models: Arc<RwLock<Vec<ChatgptModel>>>,
}

impl Pool {
    pub fn new(accounts: Vec<ChatgptAccount>, models: Vec<ChatgptModel>) -> Pool {
        let mut p = Pool::default();
        (p.accounts, p.models, p.dir, p.base, p.codex_base, p.http) = (
            Arc::new(RwLock::new(accounts)),
            Arc::new(RwLock::new(models)),
            dir(),
            API.into(),
            CODEX_BASE.into(),
            Some(agent(None)),
        );
        p
    }

    fn client(&self) -> ureq::Agent {
        self.http.clone().unwrap_or_else(|| agent(None))
    }

    /// Test / compatibility helper: sets `fast` across all accounts in the pool.
    pub fn set_fast(&self, on: bool) {
        for a in self.accounts.write().unwrap().iter_mut() {
            a.fast = on;
        }
        if !on {
            self.no_fast.lock().unwrap().clear();
        }
    }

    /// Whether `acc` on `codex` route should send `service_tier: "priority"` for `model`.
    pub fn fast_for_account(&self, acc: &ChatgptAccount, codex: bool, model: &str, meta: Option<&ChatgptModel>) -> bool {
        acc.fast
            && meta.and_then(|m| m.fast) != Some(false)
            && !self.no_fast.lock().unwrap().contains(&(acc.key.clone(), codex, model.to_string()))
    }

    /// Compatibility helper used by direct `responses_body` unit tests (`acc` defaults to first account or off).
    pub fn fast_for(&self, model: &str, meta: Option<&ChatgptModel>) -> bool {
        let any_fast = self.accounts.read().unwrap().iter().any(|a| !a.disabled && a.fast);
        any_fast
            && meta.and_then(|m| m.fast) != Some(false)
            && !self.no_fast.lock().unwrap().iter().any(|(_, _, m)| m == model)
    }

    pub fn refuse_fast(&self, key: &str, codex: bool, model: &str) -> bool {
        self.no_fast.lock().unwrap().insert((key.to_string(), codex, model.to_string()))
    }

    pub fn refuse_model_route(&self, key: &str, codex: bool, model: &str) -> bool {
        self.no_model_route.lock().unwrap().insert((key.to_string(), codex, model.to_string()))
    }

    pub fn is_model_refused(&self, key: &str, codex: bool, model: &str) -> bool {
        self.no_model_route.lock().unwrap().contains(&(key.to_string(), codex, model.to_string()))
    }

    pub fn remember_session_tools(&self, session: &str, wrap: bool, inst_hash: u64, tools: Vec<Value>) {
        if session.is_empty() || tools.is_empty() {
            return;
        }
        let mut g = self.session_tools.lock().unwrap();
        g.retain(|(s, w, _, _)| !(s == session && *w == wrap));
        if g.len() >= MAX_SESSION_TOOLS {
            g.remove(0);
        }
        g.push((session.to_string(), wrap, inst_hash, tools));
    }

    pub fn cached_session_tools(&self, session: &str, wrap: bool, inst_hash: u64) -> Option<Vec<Value>> {
        if session.is_empty() {
            return None;
        }
        self.session_tools
            .lock()
            .unwrap()
            .iter()
            .find(|(s, w, h, _)| s == session && *w == wrap && *h == inst_hash)
            .map(|(_, _, _, t)| t.clone())
    }

    pub fn update_quota(&self, key: &str, bars: &[Bar], fetched: u64) {
        self.scheduler.lock().unwrap().update(key, bars, fetched);
    }

    pub fn plan_exhausted(&self, key: &str) -> bool {
        self.scheduler.lock().unwrap().wait(key, now()).is_some()
    }

    pub fn observe(&self, key: &str, codex: bool, model: &str, session: &str, req: &Value) {
        self.scheduler.lock().unwrap().observe(key, codex, model, session, req, now());
    }

    pub fn clear_route_affinity(&self, key: &str, codex: bool) {
        self.scheduler.lock().unwrap().clear_route(key, codex);
    }

    fn route_blocked_for(&self, key: &str, codex: bool) -> Option<Duration> {
        self.blocked
            .lock()
            .unwrap()
            .get(&(key.to_string(), codex))
            .and_then(|(t, ..)| t.checked_duration_since(Instant::now()))
    }

    /// Blocks a single `(account_key, codex)` route without taking down the other login on the same account.
    pub fn block_route(&self, key: &str, codex: bool, secs: u64, why: &Failure) {
        let who = self.accounts.read().unwrap().iter().find(|a| a.key == key).map_or(key.to_string(), |a| a.email.clone());
        let rname = if codex { "Codex" } else { "Official" };
        log(&format!("Codex {who} ({rname}) skipped for {secs}s: {} {}", why.status, why.message));
        self.blocked.lock().unwrap().insert((key.to_string(), codex), (Instant::now() + Duration::from_secs(secs), why.status, why.message.clone()));
        self.since.lock().unwrap().insert((key.to_string(), codex), crate::now());
    }

    /// Blocks both routes of `key` (plan-wide 5h/weekly quota limit).
    pub fn block(&self, key: &str, secs: u64, why: &Failure) {
        let who = self.accounts.read().unwrap().iter().find(|a| a.key == key).map_or(key.to_string(), |a| a.email.clone());
        log(&format!("Codex {who} (all routes) skipped for {secs}s: {} {}", why.status, why.message));
        let until = Instant::now() + Duration::from_secs(secs);
        let t = crate::now();
        let mut b = self.blocked.lock().unwrap();
        let mut s = self.since.lock().unwrap();
        for codex in [true, false] {
            b.insert((key.to_string(), codex), (until, why.status, why.message.clone()));
            s.insert((key.to_string(), codex), t);
        }
    }

    /// Lifts 429 blocks on a specific account `key` set before `fetched`.
    pub fn unblock_account(&self, key: &str, fetched: u64) -> bool {
        let since = self.since.lock().unwrap();
        let mut blocked = self.blocked.lock().unwrap();
        let before = blocked.len();
        blocked.retain(|(k, r), (t, status, _)| {
            !(k == key && *status == 429 && *t > Instant::now() && since.get(&(k.clone(), *r)).is_some_and(|s| *s < fetched))
        });
        let lifted = blocked.len() < before;
        if lifted {
            log(&format!("Codex {key} has plan usage again (usage at {fetched}): back in rotation"));
        }
        lifted
    }

    /// Lifts 429 blocks across all accounts set before `fetched`.
    pub fn unblock(&self, fetched: u64) -> bool {
        let since = self.since.lock().unwrap();
        let mut blocked = self.blocked.lock().unwrap();
        let before = blocked.len();
        blocked.retain(|k, (t, status, _)| !(*status == 429 && *t > Instant::now() && since.get(k).is_some_and(|s| *s < fetched)));
        let lifted = blocked.len() < before;
        if lifted {
            log(&format!("Codex has plan usage again (usage at {fetched}): back in the rotation"));
        }
        lifted
    }

    fn lift_resigned(&self, acc: &ChatgptAccount) {
        for codex in [true, false] {
            let ck = acc.cred_key(codex);
            if ck.is_empty() {
                continue;
            }
            let pair = (acc.key.clone(), codex);
            let Some(since) = self.since.lock().unwrap().get(&pair).copied() else { continue };
            let is_auth = self.blocked.lock().unwrap().get(&pair).is_some_and(|(_, st, _)| matches!(st, 401 | 403));
            if !is_auth || read(&self.dir, ck).is_none_or(|c| c.signed_in <= since) {
                continue;
            }
            log(&format!("Codex {} ({}) signed in again: its block is lifted", acc.key, if codex { "Codex" } else { "Official" }));
            self.blocked.lock().unwrap().remove(&pair);
            self.since.lock().unwrap().remove(&pair);
            self.cache.lock().unwrap().remove(ck);
        }
    }

    fn route_ready(&self, acc: &ChatgptAccount, codex: bool, model: &str) -> bool {
        if !acc.can_try_route(codex) {
            return false;
        }
        if !model.is_empty() && self.is_model_refused(&acc.key, codex, model) {
            return false;
        }
        let ck = acc.cred_key(codex);
        !signed_out(&self.dir, ck) && self.route_blocked_for(&acc.key, codex).is_none()
    }

    /// Ordered candidate `(account, routes_to_try)` pairs for `(model, session, req)`.
    pub fn candidates(&self, model: &str, meta: Option<&ChatgptModel>, session: &str, req: &Value) -> Vec<(ChatgptAccount, Vec<bool>)> {
        let accounts = self.accounts.read().unwrap().clone();
        for a in &accounts {
            self.lift_resigned(a);
        }
        let ready_indices: Vec<usize> = (0..accounts.len())
            .filter(|&i| {
                accounts[i]
                    .route_order(meta, None)
                    .into_iter()
                    .any(|codex| self.route_ready(&accounts[i], codex, model))
            })
            .collect();

        let ordered = self.scheduler.lock().unwrap().order(&accounts, ready_indices, model, session, req, now());
        ordered
            .into_iter()
            .filter_map(|(i, warm_codex)| {
                let routes: Vec<bool> = accounts[i]
                    .route_order(meta, warm_codex)
                    .into_iter()
                    .filter(|&codex| self.route_ready(&accounts[i], codex, model))
                    .collect();
                (!routes.is_empty()).then(|| (accounts[i].clone(), routes))
            })
            .collect()
    }

    /// Picks the top ready account (used by simple callers / tests).
    pub fn pick(&self) -> Option<ChatgptAccount> {
        self.candidates("", None, "", &Value::Null).into_iter().next().map(|(a, _)| a)
    }

    /// Why no account/route could serve `model`.
    pub fn exhausted(&self, model: &str, meta: Option<&ChatgptModel>) -> Failure {
        let accounts = self.accounts.read().unwrap();
        let fail = |message: &str| Failure { status: 403, message: message.into(), retry_after: None, network: false, model_stop: false };
        if accounts.is_empty() {
            return fail("No Codex accounts. Add an account in ccat → Settings → Codex.");
        }
        let configured: Vec<(&ChatgptAccount, Vec<bool>)> = accounts
            .iter()
            .map(|a| {
                let r: Vec<bool> = a
                    .route_order(meta, None)
                    .into_iter()
                    .filter(|&codex| !signed_out(&self.dir, a.cred_key(codex)))
                    .collect();
                (a, r)
            })
            .filter(|(_, r)| !r.is_empty())
            .collect();

        if configured.is_empty() {
            return fail("No Codex account has a valid login for its selected route: turn one on, or sign in (again) in ccat → Settings → Codex.");
        }

        if !model.is_empty()
            && configured
                .iter()
                .all(|(a, routes)| routes.iter().all(|&codex| self.is_model_refused(&a.key, codex, model)))
        {
            return Failure {
                status: 400,
                message: format!("Codex: model “{model}” is not supported on the connected route(s). Sign in via Official API in Settings → Codex to access newer models."),
                retry_after: None,
                network: false,
                model_stop: false,
            };
        }

        let t_now = now();
        let blocked = self.blocked.lock().unwrap();
        let sched = self.scheduler.lock().unwrap();
        let mut best: Option<(u64, u16, String)> = None;
        let consider = |best: &mut Option<(u64, u16, String)>, cand: (u64, u16, String)| {
            if best.as_ref().is_none_or(|b| cand.0 < b.0) {
                *best = Some(cand);
            }
        };

        for (a, routes) in &configured {
            if let Some(wait) = sched.wait(&a.key, t_now) {
                consider(&mut best, (wait.max(1), 429, String::new()));
            }
            for &codex in routes {
                if let Some((until, st, msg)) = blocked.get(&(a.key.clone(), codex)).filter(|(u, ..)| *u > Instant::now()) {
                    let secs = until.saturating_duration_since(Instant::now()).as_secs().max(1);
                    consider(&mut best, (secs, *st, msg.clone()));
                }
            }
        }

        let (secs, status, why) = best.unwrap_or((60, 429, String::new()));
        let wait = format!("{}m{}s", secs / 60, secs % 60);
        match status {
            429 => Failure {
                status: 429,
                message: format!("All {} Codex account(s) are over their plan usage; trying again in {wait}.", configured.len()),
                retry_after: Some(secs),
                network: false,
                model_stop: false,
            },
            401 => Failure {
                status: 401,
                message: format!("{why}. Sign in again in ccat → Settings → Codex."),
                retry_after: None,
                network: false,
                model_stop: false,
            },
            st => Failure {
                status: st,
                message: format!("{why} (Codex is skipped for {wait})."),
                retry_after: None,
                network: false,
                model_stop: false,
            },
        }
    }

    fn token(&self, cred_key: &str, rejected: Option<&str>) -> Result<String, TokenErr> {
        if rejected.is_none() {
            if let Some((t, _)) = self.cache.lock().unwrap().get(cred_key).filter(|(_, until)| *until > Instant::now()) {
                return Ok(t.clone());
            }
        }
        let refresh = self.refresher.unwrap_or(refresh_tokens);
        let (t, expires) = access(&self.dir, cred_key, rejected, &refresh)?;
        let life = expires.saturating_sub(now() + EARLY);
        self.cache.lock().unwrap().insert(cred_key.to_string(), (t.clone(), Instant::now() + Duration::from_secs(life)));
        Ok(t)
    }

    /// Opens the `/responses` SSE stream for `body` on account `a` using `codex` (`true` = Codex backend, `false` = Official API).
    pub fn open(&self, a: &ChatgptAccount, body: &Value, session: &str, codex: bool) -> Result<Box<dyn BufRead + Send>, Denied> {
        let deny = |status: u16, message: String, block: u64, code: &str| Denied {
            failure: Failure { status, message, retry_after: None, network: false, model_stop: false },
            block: Some(block),
            param: String::new(),
            code: code.to_string(),
        };
        let cred_key = a.cred_key(codex);
        if cred_key.is_empty() {
            let which = if codex { "Codex" } else { "Official API" };
            return Err(deny(403, format!("{}: not signed in via {which}.", a.email), 86_400, "missing_login"));
        }
        let (bytes, zstd) = encode_body(body, codex);
        let mut rejected: Option<String> = None;
        let mut prior: Option<Denied> = None;
        let http = self.client();

        loop {
            let token = match self.token(cred_key, rejected.as_deref()) {
                Ok(t) => t,
                Err(TokenErr::Later(_) | TokenErr::Network(_)) if prior.is_some() => return Err(prior.take().unwrap()),
                Err(TokenErr::Network(m)) => {
                    return Err(Denied {
                        failure: crate::common::network_fail(format!("{}: {m}", a.email)),
                        block: None,
                        param: String::new(),
                        code: String::new(),
                    })
                }
                Err(TokenErr::SignIn(m)) => return Err(deny(403, format!("{}: {m}", a.email), 86_400, "token_revoked")),
                Err(TokenErr::Later(m)) => return Err(deny(502, format!("{}: {m}", a.email), 30, "refresh_failed")),
            };

            let (url, mut headers) = if codex {
                let id = read(&self.dir, cred_key).map(|c| c.account_id).unwrap_or_default();
                if id.is_empty() {
                    return Err(deny(403, format!("{}: no ChatGPT account id on Codex login; sign in again.", a.email), 86_400, "missing_account_id"));
                }
                let mut h = codex_headers(&token, &id);
                let model = body["model"].as_str().unwrap_or("");
                let hint = match body["service_tier"].as_str() {
                    Some(t) if !t.is_empty() => format!("model={model};tier={t}"),
                    _ => format!("model={model}"),
                };
                h.push(("x-codex-routing-hint", hint));
                (format!("{}/codex/responses", self.codex_base), h)
            } else {
                (
                    format!("{}/responses", self.base),
                    vec![
                        ("Authorization", format!("Bearer {token}")),
                        ("User-Agent", concat!("ccat/", env!("CARGO_PKG_VERSION")).to_string()),
                    ],
                )
            };

            headers.extend([
                ("session-id", session.to_string()),
                ("thread-id", session.to_string()),
                ("x-client-request-id", session.to_string()),
                ("Content-Type", "application/json".to_string()),
                ("Accept", "text/event-stream".to_string()),
            ]);
            if zstd {
                headers.push(("Content-Encoding", "zstd".to_string()));
            }
            let mut req = http.post(&url);
            for (k, v) in &headers {
                req = req.header(*k, v);
            }
            let sent = req.send(&bytes[..]);
            let mut res = sent.map_err(|e| {
                let f = crate::common::transport_fail(format!("{url}: {e}"), &e);
                Denied { block: (!f.network).then_some(30), failure: f, param: String::new(), code: String::new() }
            })?;

            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                let h = limit_headers(res.headers());
                log(&format!("Codex response headers about limits: {}", if h.is_empty() { "none".to_string() } else { h.join(" ") }));
            }

            let status = res.status().as_u16();
            if status == 200 {
                return Ok(Box::new(BufReader::new(res.into_body().into_reader())));
            }
            let text = res.body_mut().read_to_string().unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
            let (code, message, param) = error_fields(&parsed);
            let message = if message.is_empty() { text.chars().take(300).collect() } else { message };
            log(&format!("Codex {} ({}): {status} {code} {message}", a.email, if codex { "Codex" } else { "Official" }));

            if status == 401 && code.is_empty() && rejected.is_none() {
                self.cache.lock().unwrap().remove(cred_key);
                prior = Some(with_reset(classify(status, &code, &message, &param), &parsed));
                rejected = Some(token);
                continue;
            }

            let mut d = with_reset(classify(status, &code, &message, &param), &parsed);
            if codex && is_route_model_refusal(status, &code, &message) {
                d.failure.message.push_str(" (Codex backend does not serve this model yet; Official API login can run it.)");
            }
            return Err(d);
        }
    }
}

pub fn encode_body(body: &Value, codex: bool) -> (Vec<u8>, bool) {
    let plain = body.to_string().into_bytes();
    if codex && plain.len() > ZSTD_OVER {
        if let Ok(z) = zstd::encode_all(&plain[..], 3) {
            return (z, true);
        }
    }
    (plain, false)
}

// ---------------------------------------------------------------- usage (multi-account via Codex logins)

pub fn parse_wham(v: &Value, now: u64) -> (String, Vec<Bar>) {
    let window = |w: &Value, label: &str, default: u64| {
        let used = w["used_percent"].as_f64()?;
        let resets = w["reset_at"]
            .as_u64()
            .filter(|r| *r > 0)
            .or_else(|| w["reset_after_seconds"].as_u64().map(|s| now + s))
            .unwrap_or(0);
        Some(Bar {
            label: label.into(),
            used,
            resets,
            window: w["limit_window_seconds"].as_u64().filter(|s| *s > 0).unwrap_or(default),
            ..Default::default()
        })
    };
    let limit = &v["rate_limit"];
    let bars = [
        window(&limit["primary_window"], "Session (5hr)", FIVE_HOURS),
        window(&limit["secondary_window"], "Weekly (7 day)", WEEK),
    ]
    .into_iter()
    .flatten()
    .collect();
    (plan_name(v["plan_type"].as_str().unwrap_or(""), ""), bars)
}

/// True when any enabled Codex provider has at least one account with a Codex login (the login `wham/usage` requires).
pub(crate) fn gpt_has_login(cfg: &crate::Config) -> bool {
    cfg.providers
        .iter()
        .filter(|p| p.chatgpt && !p.disabled)
        .flat_map(|p| &p.chatgpt_accounts)
        .any(|a| !a.disabled && a.has_codex())
}

/// Queries `/backend-api/wham/usage` for one specific `ChatgptAccount` using its `codex_key`.
pub(crate) fn fetch_account_usage(a: &ChatgptAccount) -> Result<(String, Vec<Bar>), (String, u64)> {
    let ck = a.eff_codex_key();
    if ck.is_empty() {
        return Err(("Login via Codex to see usage.".into(), 0));
    }
    let (token, id) = account_token(ck).map_err(|e| (e, 0))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut req = agent
        .get(WHAM_USAGE)
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", "codex-cli")
        .header("Accept", "application/json");
    if !id.is_empty() {
        req = req.header("ChatGPT-Account-Id", id);
    }
    let mut res = req.call().map_err(|e| (format!("Can't reach Codex: {e}"), 0))?;
    let status = res.status().as_u16();
    let retry = res.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let body = res.body_mut().read_to_string().unwrap_or_default();
    match status {
        200 => serde_json::from_str::<Value>(&body)
            .map(|v| parse_wham(&v, now()))
            .map_err(|e| (format!("Unreadable answer: {e}"), 0)),
        429 => {
            let wait = retry.unwrap_or(300).max(60);
            Err((format!("Rate limited, trying again in {} min.", wait.div_ceil(60)), wait))
        }
        401 | 403 => Err(("Codex login expired: sign in again in Settings → Codex.".into(), 0)),
        s => Err((format!("Codex answered {s}."), 0)),
    }
}

/// Aggregates `wham/usage` bars across multiple enabled Codex accounts for the tray icon and usage popup:
/// Pools Plus and Team using an estimated 2× allowance for Team. Other weekly plans keep their own bars.
pub fn gpt_bars(sources: &[(&str, &Source)]) -> Vec<Bar> {
    if sources.is_empty() {
        return Vec::new();
    }
    if sources.len() == 1 {
        return sources[0].1.bars.clone();
    }
    fn find(s: &Source, w: u64) -> Option<&Bar> {
        s.bars.iter().find(|b| b.window == w)
    }
    let plan_label = |p: &str| -> String {
        let low = p.trim().to_ascii_lowercase();
        match low.as_str() {
            "pro" => "Pro".into(),
            "plus" => "Plus".into(),
            "team" | "business" => "Team".into(),
            "enterprise" => "Enterprise".into(),
            "" => "Plan".into(),
            other => plan_name(other, ""),
        }
    };
    let each: Vec<_> = sources
        .iter()
        .map(|(plan, s)| {
            let plan = plan_label(plan);
            let weight = if plan == "Team" { 2 } else { 1 };
            (find(s, FIVE_HOURS), find(s, WEEK), plan, weight)
        })
        .collect();

    let avg = |bars: Vec<(&Bar, u32)>| -> Option<(f64, u64, Option<u8>)> {
        if bars.is_empty() {
            return None;
        }
        let total: u32 = bars.iter().map(|(_, weight)| weight).sum();
        let used = bars.iter().map(|(b, weight)| b.used * f64::from(*weight)).sum::<f64>() / f64::from(total);
        let resets = bars.iter().map(|(b, _)| b.resets).filter(|r| *r > 0).min().unwrap_or(0);
        let matching: u32 = bars.iter().filter(|(b, _)| b.resets > 0 && b.resets.saturating_sub(resets) <= 600).map(|(_, weight)| weight).sum();
        let reset_pct = (resets > 0 && matching < total).then(|| (f64::from(matching) * 100.0 / f64::from(total)).round() as u8);
        Some((used, resets, reset_pct))
    };

    let mut out = Vec::new();
    if let Some((used, resets, reset_pct)) = avg(each.iter().filter(|e| !e.1.is_some_and(Bar::out)).filter_map(|e| e.0.map(|b| (b, e.3))).collect()) {
        out.push(Bar {
            label: "Session (5hr)".into(),
            used,
            resets,
            window: FIVE_HOURS,
            reset_pct,
            ..Default::default()
        });
    }
    let merge = ["Plus", "Team"].into_iter().all(|plan| each.iter().any(|(_, weekly, label, _)| weekly.is_some() && label == plan));
    let mut groups = Vec::<(&str, Vec<(&Bar, u32)>)>::new();
    for (_, weekly, plan, weight) in &each {
        if let Some(bar) = weekly {
            let group = if merge && matches!(plan.as_str(), "Plus" | "Team") { "Plus + Team" } else { plan };
            if let Some((_, bars)) = groups.iter_mut().find(|(name, _)| *name == group) {
                bars.push((bar, *weight));
            } else {
                groups.push((group, vec![(bar, *weight)]));
            }
        }
    }
    let split = groups.len() > 1;
    for (plan, bars) in groups {
        if let Some((used, resets, reset_pct)) = avg(bars) {
            let part = if split { plan.to_owned() } else { String::new() };
            out.push(Bar {
                label: "Weekly (7 day)".into(),
                used,
                resets,
                window: WEEK,
                part,
                reset_pct,
                ..Default::default()
            });
        }
    }
    out
}

/// Queries `/backend-api/wham/usage` for one specific `ChatgptAccount` when possible, returning `(fetched_at, bars)`.
pub(crate) fn fetch_account_wham(a: &ChatgptAccount) -> Option<(u64, Vec<Bar>)> {
    if a.disabled || !a.has_codex() {
        return None;
    }
    let (_, bars) = fetch_account_usage(a).ok()?;
    Some((now(), bars))
}

/// Sends a minimal 1-token Responses request on `a` to start its 5-hour quota window.
pub(crate) fn ping_account(a: &ChatgptAccount, model: &str, codex: bool) -> Result<(), String> {
    let pool = Pool::new(vec![a.clone()], Vec::new());
    let use_codex = if a.can_try_route(codex) {
        codex
    } else if a.can_try_route(!codex) {
        !codex
    } else {
        return Err(format!("{}: no usable login to warm up", a.email));
    };
    let mut body = serde_json::json!({
        "model": model,
        "instructions": "Reply 1",
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "1" }] }],
        "store": false,
        "stream": true,
        "reasoning": { "effort": "low", "summary": "auto" },
    });
    if use_codex {
        body["parallel_tool_calls"] = serde_json::json!(true);
    }
    let session = format!("ccat-warmup-{}", uuid());
    let mut reader = pool.open(a, &body, &session, use_codex).map_err(|d| d.failure.message)?;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let data = rest.trim();
            if data == "[DONE]" {
                break;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                match v["type"].as_str() {
                    Some("error" | "response.failed") => {
                        let (_, msg, _) = error_fields(&v);
                        return Err(if msg.is_empty() { "Codex warm-up stream failed.".into() } else { msg });
                    }
                    Some("response.output_text.delta" | "response.completed") => break,
                    _ => {}
                }
            }
        }
        line.clear();
    }
    log(&format!("warmup: started Codex 5h window on {} ({model})", a.email));
    Ok(())
}

#[cfg(test)]
impl Pool {
    /// Fake test pool: names starting `"cx"` have a Codex login; `"dual_*"` have BOTH Codex (`cx_<name>`) and Official
    /// (`of_<name>`) logins; other names have an Official API login.
    pub fn fake(base: &str, names: &[&str]) -> Pool {
        let dir = std::env::temp_dir().join(format!("ccat-gpt-{}", crate::common::random_hex(6)));
        let accounts = names
            .iter()
            .map(|n| {
                if let Some(stem) = n.strip_prefix("dual_") {
                    let cx_k = format!("cx_{stem}");
                    let of_k = format!("of_{stem}");
                    write(
                        &dir,
                        &cx_k,
                        &Creds {
                            client_id: CODEX_CLIENT.into(),
                            refresh_token: "r_cx".into(),
                            access_token: cx_k.clone(),
                            expires_at: now() + 86_400,
                            email: format!("{stem}@x"),
                            sub: stem.to_string(),
                            route: CODEX.into(),
                            account_id: format!("acct-{stem}"),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    write(
                        &dir,
                        &of_k,
                        &Creds {
                            client_id: "oaiapp_t".into(),
                            refresh_token: "r_of".into(),
                            access_token: of_k.clone(),
                            expires_at: now() + 86_400,
                            scope: PLAN_SCOPE.into(),
                            email: format!("{stem}@x"),
                            sub: stem.to_string(),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    return ChatgptAccount {
                        key: stem.to_string(),
                        email: format!("{stem}@x"),
                        granted: true,
                        route: CODEX.into(),
                        codex_key: cx_k,
                        official_key: of_k,
                        fallback_route: true,
                        ..Default::default()
                    };
                }
                let codex = n.starts_with("cx");
                let c = Creds {
                    client_id: "oaiapp_t".into(),
                    refresh_token: "r".into(),
                    access_token: n.to_string(),
                    expires_at: now() + 86_400,
                    scope: if codex { String::new() } else { PLAN_SCOPE.into() },
                    email: format!("{n}@x"),
                    sub: n.to_string(),
                    route: if codex { CODEX.into() } else { String::new() },
                    account_id: if codex { format!("acct-{n}") } else { String::new() },
                    ..Default::default()
                };
                write(&dir, n, &c).unwrap();
                ChatgptAccount {
                    key: n.to_string(),
                    email: c.email,
                    granted: true,
                    route: if codex { CODEX.into() } else { OFFICIAL.into() },
                    codex_key: if codex { n.to_string() } else { String::new() },
                    official_key: if codex { String::new() } else { n.to_string() },
                    fallback_route: true,
                    ..Default::default()
                }
            })
            .collect();
        let mut p = Pool::default();
        (p.accounts, p.dir, p.base, p.codex_base, p.http) = (
            Arc::new(RwLock::new(accounts)),
            dir,
            base.into(),
            base.into(),
            Some(agent(None)),
        );
        p
    }
}

#[cfg(test)]
impl Drop for Pool {
    fn drop(&mut self) {
        if self.dir.starts_with(std::env::temp_dir()) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ccat-gpt-{tag}-{}", crate::common::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn creds(access: &str, expires_in: i64) -> Creds {
        Creds {
            client_id: "oaiapp_t".into(),
            refresh_token: "r1".into(),
            access_token: access.into(),
            expires_at: (now() as i64 + expires_in) as u64,
            scope: PLAN_SCOPE.into(),
            ..Default::default()
        }
    }

    fn kind(r: Result<(String, u64), TokenErr>) -> String {
        match r {
            Ok((t, _)) => format!("ok {t}"),
            Err(TokenErr::SignIn(_)) => "sign-in".into(),
            Err(TokenErr::Later(_)) => "later".into(),
            Err(TokenErr::Network(_)) => "network".into(),
        }
    }

    #[test]
    fn times_in_any_shape() {
        assert_eq!(unix_time(&json!(1_800_000_000)), 1_800_000_000);
        assert_eq!(unix_time(&json!(1_800_000_000_000u64)), 1_800_000_000, "milliseconds");
        assert_eq!(unix_time(&json!("1800000000")), 1_800_000_000);
        assert_eq!(unix_time(&json!("2027-01-15T08:00:00Z")), 1_800_000_000, "RFC 3339");
        assert_eq!(unix_time(&json!("2027-01-15T10:00:00+02:00")), 1_800_000_000);
        assert_eq!(unix_time(&json!("2027-01-15T08:00:00.5Z")), 1_800_000_000);
        assert_eq!((unix_time(&json!("soon")), unix_time(&json!(null))), (0, 0), "unreadable means no restriction");
    }

    fn jwt(claims: Value) -> String {
        format!("{}.{}.sig", B64U.encode("{}"), B64U.encode(claims.to_string()))
    }

    #[test]
    fn refresh_waits_for_the_lock_and_reuses_what_another_process_wrote() {
        let d = scratch("lock");
        write(&d, "k", &creds("old", 10)).unwrap();
        let lock = d.join("k.lock");
        std::fs::write(&lock, "").unwrap();
        let (d2, lock2) = (d.clone(), lock.clone());
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let mut c = creds("rotated", 3600);
            c.refresh_token = "r2".into();
            write(&d2, "k", &c).unwrap();
            std::fs::remove_file(lock2).unwrap();
        });
        let start = Instant::now();
        let got = access(&d, "k", None, &|_| panic!("the other process already refreshed: this must not refresh again"));
        assert_eq!(kind(got), "ok rotated");
        assert!(start.elapsed() >= Duration::from_millis(300), "it waited for the lock");
        other.join().unwrap();
        assert!(!lock.exists(), "released");

        write(&d, "k", &creds("old", 10)).unwrap();
        let calls = std::cell::Cell::new(0);
        let got = access(&d, "k", None, &|c| {
            calls.set(calls.get() + 1);
            assert!(c.refresh_token == "r1" && d.join("k.lock").exists());
            let mut n = c.clone();
            (n.access_token, n.refresh_token, n.expires_at) = ("new".into(), "r2".into(), now() + 3600);
            Ok(n)
        });
        assert_eq!((kind(got), calls.get()), ("ok new".into(), 1));
        assert_eq!(read(&d, "k").unwrap().refresh_token, "r2");
        assert!(!lock.exists());
        assert_eq!(kind(access(&d, "k", None, &|_| panic!("still valid"))), "ok new");
        assert_eq!(kind(access(&d, "k", Some("new"), &|c| Ok(Creds { access_token: "newer".into(), expires_at: now() + 3600, ..c.clone() }))), "ok newer");

        write(&d, "k", &creds("old", 10)).unwrap();
        assert_eq!(kind(access(&d, "k", None, &|_| Err(TokenErr::SignIn("invalid_grant".into())))), "sign-in");
        assert!(read(&d, "k").unwrap().reauth && signed_out(&d, "k"));
        assert_eq!(kind(access(&d, "k", None, &|_| panic!("not asked again"))), "sign-in");

        write(&d, "k", &creds("old", 10)).unwrap();
        assert_eq!(kind(access(&d, "k", None, &|_| Err(TokenErr::Later("down".into())))), "later");
        assert!(!read(&d, "k").unwrap().reauth && !lock.exists());

        let mut c = creds("alive", 100);
        c.earliest_refresh_at = now() + 1000;
        write(&d, "k", &c).unwrap();
        assert_eq!(kind(access(&d, "k", None, &|_| panic!("too early"))), "ok alive");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stale_lock_is_taken_over() {
        let d = scratch("stale");
        write(&d, "k", &creds("old", 10)).unwrap();
        let lock = d.join("k.lock");
        let f = std::fs::File::create(&lock).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(90)).unwrap();
        drop(f);
        let got = access(&d, "k", None, &|c| Ok(Creds { access_token: "fresh".into(), expires_at: now() + 3600, ..c.clone() }));
        assert_eq!(kind(got), "ok fresh");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn codex_profiles_and_limits() {
        let access = jwt(json!({ AUTH_CLAIM: { "chatgpt_account_id": "acct-1" }, "https://api.openai.com/profile": { "email": "Me@X.io " } }));
        let id = jwt(json!({ AUTH_CLAIM: { "chatgpt_plan_type": "Plus" }, "sub": "user-9" }));
        assert_eq!(codex_profile(&access, &id), ("acct-1".into(), "plus".into(), "me@x.io".into(), "user-9".into()));
        assert_eq!(codex_profile("junk", "junk").0, "");

        let body = json!({ "error": { "type": "usage_limit_reached", "message": "m", "resets_in_seconds": 5400 } });
        let (code, message, param) = error_fields(&body);
        assert_eq!(code, "usage_limit_reached");
        let d = with_reset(classify(429, &code, &message, &param), &body);
        assert_eq!((d.failure.status, d.block, d.failure.retry_after), (429, Some(5400), Some(5400)));
        let at = json!({ "error": { "code": "usage_limit_reached", "message": "m", "resets_at": now() + 600 } });
        assert!(with_reset(classify(429, "usage_limit_reached", "m", ""), &at).block.is_some_and(|b| (590..=600).contains(&b)));
    }

    #[test]
    fn models_are_the_listed_ones_with_what_the_answer_says() {
        let api = json!([
            { "slug": "gpt-6.1-sol", "visibility": "list" },
            { "slug": "gpt-reserve", "visibility": "hide", "display_name": "Reserve" },
            { "slug": "gpt-6-sol", "visibility": "list", "display_name": "GPT-6 Sol", "default_reasoning_level": "low",
              "service_tiers": [{ "id": "priority", "name": "Fast" }], "additional_speed_tiers": ["fast"],
              "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "max" }, { "effort": "ultra" }] },
            { "slug": "gpt-slow", "visibility": "list", "service_tiers": [], "additional_speed_tiers": [] }
        ]);
        let m = parse_models(api.as_array().unwrap());
        assert_eq!(m.len(), 3);
        assert_eq!((m[0].slug.as_str(), m[0].name.as_str(), m[0].efforts.len(), m[0].fast), ("gpt-6.1-sol", "", 0, None));
        assert_eq!((m[1].name.as_str(), m[1].default_effort.as_str(), m[1].efforts.clone(), m[1].fast), ("GPT-6 Sol", "low", vec!["low".to_string(), "max".to_string()], Some(true)));
        assert_eq!(m[2].fast, Some(false));
        assert_eq!(clamp_effort("max", &m[1].efforts), "max");
        assert_eq!(clamp_effort("max", &m[0].efforts), "xhigh");
    }

    #[test]
    fn a_revoked_sign_in_says_so_instead_of_plan_usage() {
        let d = classify(401, "token_revoked", "Encountered invalidated oauth token for user, failing request", "");
        assert_eq!((d.failure.status, d.block), (401, Some(86_400)));
        let p = Pool::fake("http://127.0.0.1:1", &["cxa"]);
        p.block("cxa", 60, &d.failure);
        let f = p.exhausted("", None);
        assert_eq!(f.status, 401);
        assert!(f.message.contains("invalidated oauth token") && f.message.contains("Settings → Codex") && !f.message.contains("plan usage"), "{}", f.message);
    }

    #[test]
    fn errors_tell_the_pool_what_to_do() {
        let d = |status, code| classify(status, code, "m", "");
        let (limit, eligible, down, scope) = (
            d(429, "subscription_sharing_usage_limit_exceeded"),
            d(403, "subscription_sharing_user_not_eligible"),
            d(503, "subscription_sharing_usage_unavailable"),
            d(403, "chatpass_v2_scope_not_authorized"),
        );
        assert_eq!((limit.failure.status, limit.block), (429, Some(3600)));
        assert_eq!(limit.failure.retry_after, Some(3600));
        assert_eq!((eligible.block, down.block, scope.block), (Some(86_400), Some(30), Some(86_400)));
        assert_eq!(d(502, "").block, Some(30));
        assert_eq!(classify(0, "server_error", "boom", "").failure.status, 502);
        let u = classify(400, "subscription_sharing_unsupported_capability", "no", "tools[0]");
        assert!(u.block.is_none() && u.param == "tools[0]" && u.failure.message.contains("tools[0]"));
        assert!(classify(500, "x", "no", "background").param.is_empty());
        assert_eq!(error_fields(&json!({ "response": { "error": { "code": "c", "message": "m", "param": "p" } } })), ("c".into(), "m".into(), "p".into()));
        assert_eq!(error_fields(&json!({ "type": "error", "code": "c", "message": "m" })).0, "c");
    }

    #[test]
    fn rate_headers_are_named_and_auth_never() {
        let mut h = ureq::http::HeaderMap::new();
        for (k, v) in [("x-ratelimit-remaining", "42"), ("x-usage-reset", "soon"), ("content-type", "text/event-stream"), ("authorization-limit", "9")] {
            h.insert(ureq::http::HeaderName::from_static(k), v.parse().unwrap());
        }
        let mut got = limit_headers(&h);
        got.sort();
        assert_eq!(got, ["x-ratelimit-remaining=42", "x-usage-reset"]);
    }

    fn query(url: &str) -> Vec<(String, String)> {
        url.split_once('?').unwrap().1.split('&').map(|kv| kv.split_once('=').unwrap()).map(|(k, v)| (k.to_string(), antigravity::dec(v))).collect()
    }

    #[test]
    fn sha256_and_pkce_known_answers() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let two_blocks = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(hex(&sha256(two_blocks)), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let c = challenge(&B64U.encode(random_hex(32)));
        assert!(c.len() == 43 && !c.contains(['=', '+', '/']));
        assert_eq!(key_of("user-1").len(), 16);
    }

    #[test]
    fn authorize_url_params() {
        let verifier = "v".repeat(43);
        fn keys(q: &[(String, String)]) -> Vec<&str> {
            let mut k: Vec<&str> = q.iter().map(|(k, _)| k.as_str()).collect();
            k.sort();
            k
        }
        let get = |q: &[(String, String)], k: &str| q.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());

        let first = query(&authorize_url(4242, "urn:uuid:h", "st", "no", &verifier, None));
        assert_eq!(
            keys(&first),
            ["agent_name_hint", "client_id", "code_challenge", "code_challenge_method", "ext_agent_host_id", "nonce", "prompt", "redirect_uri", "resource", "response_type", "scope", "state"],
        );
        assert_eq!(get(&first, "client_id").unwrap(), "dynamic_agent_client");
        assert_eq!(get(&first, "agent_name_hint").unwrap(), "ccat");
        assert_eq!(get(&first, "prompt").unwrap(), "login");
        assert_eq!(get(&first, "redirect_uri").unwrap(), "http://127.0.0.1:4242/auth/callback");
        assert_eq!(get(&first, "scope").unwrap(), "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct");
        assert_eq!(get(&first, "resource").unwrap(), "https://api.openai.com/v1");
        assert_eq!(get(&first, "code_challenge").unwrap(), challenge(&verifier));

        let again = query(&authorize_url(4242, "urn:uuid:h", "st", "no", &verifier, Some(("oaiapp_x", "idtok", "a@b.c"))));
        assert_eq!(
            keys(&again),
            ["client_id", "code_challenge", "code_challenge_method", "ext_agent_host_id", "id_token_hint", "login_hint", "nonce", "redirect_uri", "resource", "response_type", "scope", "state"],
        );
        assert_eq!((get(&again, "client_id").unwrap(), get(&again, "id_token_hint").unwrap(), get(&again, "login_hint").unwrap()), ("oaiapp_x".into(), "idtok".into(), "a@b.c".into()));
    }

    #[test]
    fn login_starts_with_its_own_host_id_and_a_listener_first() {
        let d = scratch("login");
        let a = Login::start_in(&d, None, false).unwrap();
        let q = query(&a.url);
        let id = std::fs::read_to_string(d.join("host-id")).unwrap();
        assert!(id.starts_with("urn:uuid:") && id.len() == 9 + 36, "{id}");
        assert!(q.iter().any(|(k, v)| k == "ext_agent_host_id" && *v == id));
        let port = a.listener.local_addr().unwrap().port();
        assert!(q.iter().any(|(k, v)| k == "redirect_uri" && *v == format!("http://127.0.0.1:{port}/auth/callback")));
        assert_eq!(host_id(&d).unwrap(), id);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn id_token_claims_are_checked() {
        let good = json!({ "iss": ISSUER, "aud": ["x", "oaiapp_t"], "exp": 2_000_000_000u64, "nonce": "n1", "sub": "user-1", "email": "me@x.io" });
        assert_eq!(check_id_token(&jwt(good.clone()), "oaiapp_t", "n1", 1_900_000_000), Ok(("user-1".into(), "me@x.io".into())));
        let with = |k: &str, v: Value| {
            let mut c = good.clone();
            c[k] = v;
            check_id_token(&jwt(c), "oaiapp_t", "n1", 1_900_000_000).is_err()
        };
        assert!(with("iss", json!("https://evil.example")) && with("aud", json!("someone-else")) && with("exp", json!(1_800_000_000u64)) && with("nonce", json!("n2")) && with("sub", json!("")));
        assert!(check_id_token("not-a-jwt", "oaiapp_t", "n1", 0).is_err());
    }

    #[test]
    fn the_codex_sign_in_uses_codexs_client_and_port() {
        let q = query(&codex_authorize_url("st", &"v".repeat(43), "person@example.net"));
        let get = |k: &str| q.iter().find(|(x, _)| x == k).map(|(_, v)| v.as_str());
        assert_eq!((get("client_id"), get("redirect_uri")), (Some("app_EMoamEEZ73f0CkXaXp7hrann"), Some("http://localhost:1455/auth/callback")));
        assert_eq!(get("scope"), Some("openid profile email offline_access api.connectors.read api.connectors.invoke"));
        assert_eq!(get("prompt"), Some("login"));
        assert_eq!(get("login_hint"), Some("person@example.net"));
        assert!(codex_authorize_url("s", "v", "").starts_with("https://auth.openai.com/oauth/authorize?"));
    }

    #[test]
    fn regression_signing_into_a_different_email_preserves_the_previous_credential() {
        let d = scratch("login-switch-user");
        let mut login = Creds { sub: "same-subject".into(), email: "person@example.com".into(), ..Default::default() };
        let old = key_of("official:same-subject");
        write(&d, &old, &login).unwrap();
        assert_eq!(save_login(&d, Some(&old), &mut login).unwrap(), old);
        login.email = "person@example.net".into();
        let new_key = save_login(&d, Some(&old), &mut login).unwrap();
        assert_ne!(new_key, old);
        assert_eq!(read(&d, &old).unwrap().email, "person@example.com");
        assert_eq!(read(&d, &new_key).unwrap().email, "person@example.net");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn codex_workspace_sign_in_keeps_the_other_credential() {
        let d = scratch("login-workspaces");
        let mut login = Creds { route: CODEX.into(), sub: "user-1".into(), email: "person@example.com".into(), account_id: "personal".into(), ..Default::default() };
        let personal = key_of("codex:user-1:person@example.com");
        write(&d, &personal, &login).unwrap();
        assert_eq!(save_login(&d, None, &mut login).unwrap(), personal);
        login.account_id = "work".into();
        let work = save_login(&d, Some(&personal), &mut login).unwrap();
        assert_ne!(personal, work);
        assert_eq!(read(&d, &personal).unwrap().account_id, "personal");
        assert_eq!(read(&d, &work).unwrap().account_id, "work");
        assert_eq!(save_login(&d, None, &mut login).unwrap(), work);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn codex_workspace_cards_survive_relogin_and_config_reload() {
        let mut pr = crate::Provider { chatgpt: true, ..Default::default() };
        let sign_in = |workspace: &str, key: &str, target_key| LoginOutcome {
            target_key,
            codex: true,
            cred_key: key.into(),
            email: "person@example.com".into(),
            sub: "user-1".into(),
            workspace_id: workspace.into(),
            plan: "plus".into(),
            granted: true,
        };
        let accounts = &mut pr.chatgpt_accounts;
        apply_login(accounts, sign_in("personal", "personal-token", None));
        accounts[0].disabled = true;
        let personal_key = accounts[0].key.clone();
        assert!(apply_login(accounts, sign_in("work", "work-token", Some(personal_key.clone()))).is_some());
        assert_eq!(accounts.len(), 2);
        let work_key = accounts[1].key.clone();
        assert_ne!(personal_key, work_key);
        apply_login(accounts, sign_in("work", "work-token", None));

        let mut reloaded: crate::Provider = serde_json::from_value(serde_json::to_value(pr).unwrap()).unwrap();
        migrate_provider(&mut reloaded);
        let accounts = &reloaded.chatgpt_accounts;
        assert_eq!(accounts.len(), 2);
        assert_eq!((&accounts[0].key, accounts[0].workspace_id.as_str(), accounts[0].codex_key.as_str()), (&personal_key, "personal", "personal-token"));
        assert_eq!((&accounts[1].key, accounts[1].workspace_id.as_str(), accounts[1].codex_key.as_str()), (&work_key, "work", "work-token"));
        assert!(accounts[0].disabled && !accounts[1].disabled);
    }

    #[test]
    fn codex_workspace_refresh_cannot_replace_the_selected_workspace() {
        let d = scratch("refresh-workspace");
        let original = Creds { route: CODEX.into(), account_id: "personal".into(), ..creds("expired", 0) };
        write(&d, "personal", &original).unwrap();
        let result = access(&d, "personal", None, &|c| Ok(Creds { account_id: "work".into(), ..c.clone() }));
        assert_eq!(kind(result), "sign-in");
        let saved = read(&d, "personal").unwrap();
        assert_eq!(saved.account_id, "personal");
        assert!(saved.reauth);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn codex_workspace_model_refusal_leaves_other_workspaces_eligible() {
        let pool = Pool::fake("http://127.0.0.1:1", &["cx_a", "cx_b"]);
        pool.refuse_model_route("cx_a", true, "gpt-5");
        let candidates = pool.candidates("gpt-5", None, "session", &Value::Null);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0.key, "cx_b");

        pool.refuse_fast("cx_a", true, "gpt-5");
        pool.set_fast(true);
        let accounts = pool.accounts.read().unwrap();
        assert!(!pool.fast_for_account(&accounts[0], true, "gpt-5", None));
        assert!(pool.fast_for_account(&accounts[1], true, "gpt-5", None));
    }

    #[test]
    fn regression_login_keeps_distinct_emails_with_the_same_local_part() {
        let mut accounts = Vec::new();
        let login = |email: &str, cred_key: &str, target_key| LoginOutcome {
            target_key,
            codex: true,
            cred_key: cred_key.into(),
            email: email.into(),
            sub: "same-subject".into(),
            workspace_id: "workspace".into(),
            plan: "plus".into(),
            granted: true,
        };
        apply_login(&mut accounts, login("person@example.com", "company", None));
        let target = accounts[0].key.clone();
        apply_login(&mut accounts, login("person@example.net", "personal", Some(target.clone())));
        assert_eq!(accounts.len(), 2);
        assert_eq!((&accounts[0].key, accounts[0].codex_key.as_str()), (&target, "company"));
        assert_eq!(accounts[1].codex_key, "personal");
        assert_ne!(accounts[1].key, target);

        // An unaffiliated callback without an email cannot replace a known card's login.
        apply_login(&mut accounts, login("", "unknown", Some(target)));
        assert_eq!(accounts[0].codex_key, "company");
    }

    #[test]
    fn legacy_rows_merge_by_email_and_preserve_both_logins_and_settings() {
        let mut pr = crate::Provider {
            chatgpt: true,
            chatgpt_legacy: Some(true),
            chatgpt_fast: true,
            chatgpt_accounts: vec![
                ChatgptAccount { key: "k_off".into(), email: "Me@X.io".into(), granted: true, route: String::new(), plan: String::new(), ..Default::default() },
                ChatgptAccount { key: "k_cx".into(), email: "me@x.io".into(), granted: true, route: CODEX.into(), plan: "pro".into(), ..Default::default() },
                ChatgptAccount { key: CODEX_CLI.into(), route: CODEX_CLI.into(), ..Default::default() },
            ],
            ..Default::default()
        };
        migrate_provider(&mut pr);
        assert_eq!(pr.chatgpt_accounts.len(), 1, "merged same email and dropped leftover CLI import");
        let a = &pr.chatgpt_accounts[0];
        assert_eq!((a.codex_key.as_str(), a.official_key.as_str(), a.route.as_str(), a.plan.as_str(), a.fast), ("k_cx", "k_off", CODEX, "pro", true));
        assert!(a.has_codex() && a.official_usable() && a.fallback_route);
    }

    #[test]
    fn apply_login_links_both_slots_onto_the_same_account() {
        let mut list = Vec::new();
        apply_login(
            &mut list,
            LoginOutcome {
                target_key: None,
                codex: true,
                cred_key: "cx_1".into(),
                email: "alice@x.io".into(),
                sub: "u1".into(),
                workspace_id: "workspace".into(),
                plan: "plus".into(),
                granted: true,
            },
        );
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].codex_key.as_str(), list[0].official_key.as_str(), list[0].route.as_str()), ("cx_1", "", CODEX));

        // Now Alice signs in via Official API: links onto the same account without changing her Codex route preference.
        let tk = list[0].key.clone();
        apply_login(
            &mut list,
            LoginOutcome {
                target_key: Some(tk),
                codex: false,
                cred_key: "of_1".into(),
                email: "alice@x.io".into(),
                sub: "u1".into(),
                workspace_id: String::new(),
                plan: "plus".into(),
                granted: true,
            },
        );
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].codex_key.as_str(), list[0].official_key.as_str(), list[0].route.as_str()), ("cx_1", "of_1", CODEX));
        assert_eq!(list[0].route_order(None, None), vec![true, false]);
    }

    #[test]
    fn route_blocks_isolate_codex_and_official_on_the_same_account() {
        let p = Pool::fake("http://127.0.0.1:1", &["dual_a", "dual_b"]);
        // Blocking Codex on `a` leaves Official API on `a` ready before falling back to `b`!
        p.block_route("a", true, 300, &crate::common::fail(401, "codex expired"));
        let cands = p.candidates("gpt-5", None, "s1", &json!({}));
        assert_eq!(cands[0].0.key, "a");
        assert_eq!(cands[0].1, vec![false], "Official API on `a` stays ready");

        // Blocking the whole account `a` (plan-wide 429) moves immediately to `b`.
        p.block("a", 300, &crate::common::fail(429, "plan out"));
        let cands = p.candidates("gpt-5", None, "s1", &json!({}));
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].0.key, "b");
    }

    #[test]
    fn signing_in_again_lifts_the_block_of_the_old_sign_in() {
        let p = Pool::fake("http://127.0.0.1:1", &["a", "b"]);
        let denied = |status| crate::common::fail(status, "m");
        p.block("a", 86_400, &denied(403));
        p.block("b", 86_400, &denied(429));
        assert!(p.pick().is_none());

        let mut c = read(&p.dir, "a").unwrap();
        c.signed_in = now() + 5;
        write(&p.dir, "a", &c).unwrap();
        assert_eq!(p.pick().map(|x| x.key), Some("a".into()));

        let mut c = read(&p.dir, "b").unwrap();
        c.signed_in = now() + 5;
        write(&p.dir, "b", &c).unwrap();
        p.accounts.write().unwrap().retain(|x| x.key == "b");
        assert!(p.pick().is_none(), "a 429 usage-limit block waits for reset or fresh usage");
    }

    #[test]
    fn a_too_long_prompt_is_the_requests_fault_not_the_accounts() {
        for status in [0, 400] {
            let d = classify(status, "context_length_exceeded", "Your input exceeds the context window of this model.", "");
            assert_eq!((d.failure.status, d.block, d.failure.retry_after), (400, None, None));
            assert!(d.failure.message.starts_with("prompt is too long: Your input exceeds"));
        }
    }

    #[test]
    fn big_bodies_are_zstd_compressed_on_the_codex_route_only() {
        let big = json!({ "model": "m", "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "lorem ipsum ".repeat(40_000) }] }] });
        let plain = big.to_string().into_bytes();
        assert!(plain.len() > ZSTD_OVER);
        let (z, compressed) = encode_body(&big, true);
        assert!(compressed && z.len() < plain.len() / 10);
        assert_eq!(zstd::decode_all(&z[..]).unwrap(), plain);
        assert_eq!(encode_body(&big, false), (plain, false));
    }

    #[test]
    fn codex_headers_name_the_workspace_only_when_known() {
        let names = |id: &str| codex_headers("tok", id).into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        let h = codex_headers("tok", "acct-1");
        assert_eq!(h[0], ("Authorization", "Bearer tok".to_string()));
        assert!(h.contains(&("chatgpt-account-id", "acct-1".to_string())) && h.contains(&("originator", ORIGINATOR.to_string())) && h.contains(&("version", CODEX_VERSION.to_string())));
        assert!(names("acct-1").contains(&"User-Agent") && !names("").contains(&"chatgpt-account-id"));
    }
}
