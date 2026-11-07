//! Kiro (AWS's Kiro CLI / IDE plans) behind Claude Code: the sign-in is Kiro CLI's own, the models are the ones your
//! Kiro plan lists, and requests go to Kiro's `GenerateAssistantResponse` (an AWS event stream, see `wire`).
//!
//! Sign-in: ccat never asks for Kiro credentials. It reads the login Kiro CLI keeps (`data.sqlite3`, opened read-only)
//! and, when that token is about to expire, lets Kiro CLI itself refresh it (`kiro-cli whoami`) so the stored refresh
//! token stays Kiro CLI's. Only when Kiro CLI is not on this machine any more does ccat refresh with Kiro's documented
//! token endpoints, keeping the result in its own `%APPDATA%\ccat\kiro\session.json`. A Kiro API key (`ksk_…`, Kiro's
//! headless-mode credential) can stand in for the CLI login.
//!
//! Hosts (checked live on 2026-11-07, see `docs/kiro-compatibility.md`): `runtime.<region>.kiro.dev` (inference and the
//! hosted `web_search` MCP tool), `management.<region>.kiro.dev` (model catalog, credits). Requests say they come from
//! ccat (`User-Agent: ccat/<version>`): nothing here imitates the Kiro clients.
//!
//! Protocol knowledge comes from reading d-kuro/kirocc (Apache-2.0), TsinHzl/kiro2cc-proxy (MIT) and
//! Ant-Intelligence/CLIProxyAPIPlus (MIT); the Rust here is written for ccat, no code was copied.

pub(crate) mod convert;
pub(crate) mod proxy;
pub(crate) mod wire;

use crate::common::{self, Failure};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

/// What every request to Kiro says it is.
pub(crate) const USER_AGENT: &str = concat!("ccat/", env!("CARGO_PKG_VERSION"));
/// A token is refreshed this long before it expires.
const EARLY: u64 = 300;
/// The region an API key goes to (a key carries none; Kiro's own default).
const API_KEY_REGION: &str = "us-east-1";

// ---------------------------------------------------------------- models

/// What ccat knows of one Kiro model, from `ListAvailableModels` (kept in the config, so the proxy needs no network).
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct KiroModel {
    pub id: String,
    pub name: String,
    pub description: String,
    pub max_input: u64,
    pub max_output: u64,
    /// Where the reasoning effort goes: `output_config` (Claude), `reasoning` (GPT, Kimi) or "" (none).
    pub effort_key: String,
    /// The effort levels the model takes, as listed.
    pub efforts: Vec<String>,
    pub default_effort: String,
    /// `thinking.type` values the model takes ("adaptive", "disabled", "between_tools").
    pub thinking: Vec<String>,
    /// The model takes `max_tokens`.
    pub max_tokens: bool,
    /// Kiro's credit multiplier for the model (1.0 = the standard rate).
    pub rate: f64,
    pub images: bool,
    pub caching: bool,
    /// Prompt-cache checkpoints a request may carry (0 = not listed).
    pub cache_points: u32,
}

impl KiroModel {
    /// The context window the model was listed with, or a conservative 200k when unknown.
    pub fn window(&self) -> u64 {
        if self.max_input > 0 { self.max_input } else { 200_000 }
    }
}

/// The catalog as `ListAvailableModels` answers it (`models[]` with `additionalModelRequestFieldsSchema`).
pub fn parse_models(v: &Value) -> Vec<KiroModel> {
    let mut out = Vec::new();
    for m in v["models"].as_array().into_iter().flatten() {
        let Some(id) = m["modelId"].as_str().filter(|s| !s.is_empty()) else { continue };
        let props = &m["additionalModelRequestFieldsSchema"]["properties"];
        let strings = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>();
        let (effort_key, effort) = if props["output_config"].is_object() {
            ("output_config", &props["output_config"]["properties"]["effort"])
        } else if props["reasoning"].is_object() {
            ("reasoning", &props["reasoning"]["properties"]["effort"])
        } else {
            ("", &Value::Null)
        };
        out.push(KiroModel {
            id: id.to_string(),
            name: m["modelName"].as_str().unwrap_or(id).to_string(),
            description: m["description"].as_str().unwrap_or("").to_string(),
            max_input: m["tokenLimits"]["maxInputTokens"].as_u64().unwrap_or(0),
            max_output: m["tokenLimits"]["maxOutputTokens"].as_u64().unwrap_or(0),
            effort_key: if strings(&effort["enum"]).is_empty() { String::new() } else { effort_key.to_string() },
            efforts: strings(&effort["enum"]),
            default_effort: effort["default"].as_str().unwrap_or("").to_string(),
            thinking: strings(&props["thinking"]["properties"]["type"]["enum"]),
            max_tokens: props["max_tokens"].is_object(),
            rate: m["rateMultiplier"].as_f64().unwrap_or(0.0),
            images: m["supportedInputTypes"].as_array().is_some_and(|t| t.iter().any(|x| x == "IMAGE")),
            caching: m["promptCaching"]["supportsPromptCaching"].as_bool().unwrap_or(false),
            cache_points: m["promptCaching"]["maximumCacheCheckpointsPerRequest"].as_u64().unwrap_or(0) as u32,
        });
    }
    out
}

/// The model list Kiro answered `ListAvailableModels` with on 2026-11-07 (a free plan), for an API key: the catalog
/// needs a profile ARN, which a key has none of. Ids only; their capabilities are unknown, so no effort is sent.
const KNOWN_IDS: [&str; 15] = [
    "auto", "claude-opus-5.5", "claude-sonnet-5.5", "claude-haiku-5.5", "claude-opus-5", "claude-sonnet-5", "claude-opus-4.8", "claude-opus-4.7",
    "claude-opus-4.6", "claude-sonnet-4.6", "claude-haiku-4.5", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "kimi-k3",
];

// ---------------------------------------------------------------- credentials

/// Where requests go and with what. No `Debug`: nothing here may reach a log by accident.
#[derive(Clone)]
pub(crate) struct Creds {
    pub(crate) token: String,
    pub(crate) region: String,
    pub(crate) profile_arn: String,
    /// A Kiro API key: sent with `TokenType: API_KEY` and no profile ARN.
    pub(crate) api_key: bool,
    pub(crate) expires_at: u64,
}

/// A login as Kiro CLI stores it (or ccat's own refresh of it).
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Login {
    access: String,
    refresh: String,
    expires_at: u64,
    /// The API region (from the profile ARN), and the region the sign-in was issued in (IAM Identity Center only).
    region: String,
    sso_region: String,
    profile_arn: String,
    /// "social" (Google / GitHub, refreshed at Kiro's auth service) or "idc" (Builder ID / Identity Center, AWS OIDC).
    kind: String,
    client_id: String,
    client_secret: String,
    /// The social provider ("google", "github"): shown, never used.
    provider: String,
    /// In `session.json`: SHA-256 of the Kiro CLI refresh token this one descends from (see `Auth::access`).
    from: String,
}

impl Login {
    fn fresh(&self, rejected: Option<&str>) -> bool {
        !self.access.is_empty() && self.expires_at > crate::now() + EARLY && Some(self.access.as_str()) != rejected
    }

    fn creds(&self) -> Creds {
        Creds { token: self.access.clone(), region: self.region.clone(), profile_arn: self.profile_arn.clone(), api_key: false, expires_at: self.expires_at }
    }
}

pub(crate) enum TokenErr {
    /// Terminal: the user must sign in to Kiro CLI again.
    SignIn(String),
    /// Network trouble or a server error: try later.
    Later(String),
}

impl TokenErr {
    pub(crate) fn failure(&self) -> Failure {
        match self {
            TokenErr::SignIn(m) => Failure { status: 401, message: m.clone(), retry_after: None },
            TokenErr::Later(m) => Failure { status: 502, message: m.clone(), retry_after: None },
        }
    }
}

/// Kiro CLI's database: `%LOCALAPPDATA%\kiro-cli\data.sqlite3`, `~/Library/Application Support/kiro-cli/…`,
/// `~/.local/share/kiro-cli/…`.
pub fn cli_db() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support")).unwrap_or_default();
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))).unwrap_or_default();
    base.join("kiro-cli").join("data.sqlite3")
}

/// The `kiro-cli` program: on PATH, else where its installers put it.
pub fn find_cli() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "kiro-cli.exe" } else { "kiro-cli" };
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).map(|d| d.join(exe));
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let known = [
        std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Kiro-Cli").join(exe)),
        Some(home.join(".local/bin").join(exe)),
        Some(PathBuf::from("/Applications/Kiro CLI.app/Contents/MacOS").join(exe)),
    ];
    on_path.chain(known.into_iter().flatten()).find(|p| p.is_file())
}

/// `%APPDATA%\ccat\kiro`: ccat's own refreshed session (only when it had to refresh itself) and the refresh lock.
pub fn dir() -> PathBuf {
    crate::config_path().with_file_name("kiro")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The JSON values Kiro CLI keeps: camelCase or snake_case, times as RFC 3339 or unix seconds.
fn pick<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|k| v[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("")
}

fn expiry(v: &Value) -> u64 {
    for k in ["expires_at", "expiresAt"] {
        match &v[k] {
            Value::String(s) => {
                let t = crate::usage::parse_time(s);
                if t > 0 {
                    return t;
                }
                if let Ok(n) = s.parse::<f64>() {
                    return n as u64;
                }
            }
            Value::Number(n) => return n.as_f64().unwrap_or(0.0) as u64,
            _ => {}
        }
    }
    0
}

/// The region of `arn:aws:codewhisperer:<region>:…`.
fn arn_region(arn: &str) -> &str {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() == 6 && parts[0] == "arn" { parts[3] } else { "" }
}

/// Reads the login from Kiro CLI's database, read-only: the token row (`kirocli:social:token` first, then the
/// Identity Center ones), its device registration, and the profile in `state`.
fn read_db(path: &Path) -> Result<Login, String> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    if !path.is_file() {
        return Err("Kiro CLI is not signed in on this computer: run `kiro-cli login`.".into());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| format!("could not open Kiro CLI's login: {e}"))?;
    let _ = db.busy_timeout(Duration::from_secs(3));
    let kv = |key: &str| -> Option<String> { db.query_row("SELECT value FROM auth_kv WHERE key = ?1", [key], |r| r.get::<_, String>(0)).optional().ok().flatten() };
    let tokens = [
        ("kirocli:social:token", "social"),
        ("kirocli:odic:token", "idc"),
        ("kirocli:oidc:token", "idc"),
        ("codewhisperer:odic:token", "idc"),
        ("codewhisperer:oidc:token", "idc"),
    ];
    let Some((raw, kind, key)) = tokens.iter().find_map(|(k, kind)| kv(k).map(|v| (v, *kind, *k))) else {
        return Err("Kiro CLI is not signed in: run `kiro-cli login`.".into());
    };
    let t: Value = serde_json::from_str(&raw).map_err(|_| "Kiro CLI's stored login is not readable.".to_string())?;
    let mut l = Login {
        access: pick(&t, &["access_token", "accessToken"]).to_string(),
        refresh: pick(&t, &["refresh_token", "refreshToken"]).to_string(),
        expires_at: expiry(&t),
        sso_region: pick(&t, &["region"]).to_string(),
        profile_arn: pick(&t, &["profile_arn", "profileArn"]).to_string(),
        kind: kind.to_string(),
        provider: pick(&t, &["provider"]).to_string(),
        ..Default::default()
    };
    let reg_key = key.replace(":token", ":device-registration");
    if let Some(r) = kv(&reg_key).or_else(|| kv(&key.replace(":token", ":device_registration"))).and_then(|r| serde_json::from_str::<Value>(&r).ok()) {
        l.client_id = pick(&r, &["client_id", "clientId"]).to_string();
        l.client_secret = pick(&r, &["client_secret", "clientSecret"]).to_string();
    }
    let state = |key: &str| -> Option<String> {
        let v: Option<Vec<u8>> = db
            .query_row("SELECT value FROM state WHERE key = ?1", [key], |r| r.get_ref(0).map(|v| v.as_bytes().map(<[u8]>::to_vec).unwrap_or_default()))
            .optional()
            .ok()
            .flatten();
        v.map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    if l.profile_arn.is_empty() {
        if let Some(p) = state("api.codewhisperer.profile") {
            l.profile_arn = match serde_json::from_str::<Value>(&p) {
                Ok(v) if v["arn"].is_string() => v["arn"].as_str().unwrap_or("").to_string(),
                Ok(Value::String(s)) => s,
                _ => p.trim().to_string(),
            };
        }
    }
    if l.sso_region.is_empty() {
        l.sso_region = state("auth.idc.region").map(|r| serde_json::from_str::<String>(&r).unwrap_or(r)).unwrap_or_default();
    }
    // The API region is the profile's; the token's own region is where it was issued (Identity Center).
    l.region = Some(arn_region(&l.profile_arn)).filter(|r| !r.is_empty()).map(String::from).unwrap_or_else(|| if l.sso_region.is_empty() { "us-east-1".into() } else { l.sso_region.clone() });
    if l.access.is_empty() {
        return Err("Kiro CLI's stored login has no token: run `kiro-cli login`.".into());
    }
    Ok(l)
}

/// The refresh lock between ccat processes. Dropping it releases it.
struct Lock(PathBuf);

impl Lock {
    fn take(dir: &Path) -> Result<Lock, TokenErr> {
        let path = dir.join("refresh.lock");
        let _ = std::fs::create_dir_all(dir);
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Lock(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
                    if age.is_some_and(|a| a > Duration::from_secs(90)) {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                Err(e) => return Err(TokenErr::Later(format!("could not lock the Kiro sign-in: {e}"))),
            }
            if Instant::now() > end {
                return Err(TokenErr::Later("another ccat is refreshing the Kiro sign-in; try again".into()));
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Where the login lives and how it is refreshed. `Auth::new()` is this machine's; tests point it elsewhere.
pub(crate) struct Auth {
    pub(crate) db: PathBuf,
    pub(crate) dir: PathBuf,
    /// The `kiro-cli` that refreshes its own login (`None`: not installed).
    pub(crate) cli: Option<PathBuf>,
    /// The token endpoint for a refresh ccat does itself (tests: a fake server).
    pub(crate) refresh_url: Option<String>,
    cache: Mutex<Option<Creds>>,
    busy: Mutex<()>,
}

impl Auth {
    pub(crate) fn new() -> Auth {
        Auth::with(cli_db(), dir(), find_cli(), None)
    }

    pub(crate) fn with(db: PathBuf, dir: PathBuf, cli: Option<PathBuf>, refresh_url: Option<String>) -> Auth {
        Auth { db, dir, cli, refresh_url, cache: Mutex::new(None), busy: Mutex::new(()) }
    }

    fn session(&self) -> Option<Login> {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("session.json")).ok()?).ok()
    }

    /// A token to call Kiro with. `key` is the provider's Kiro API key ("" = Kiro CLI's login); `rejected` a token Kiro
    /// just refused (403), which is never handed out again.
    ///
    /// Order: the token in memory; Kiro CLI's stored one; Kiro CLI refreshing its own (`kiro-cli whoami`, which writes the
    /// new token where Kiro CLI keeps it); ccat's own earlier refresh of this very login; a refresh by ccat.
    pub(crate) fn access(&self, key: &str, rejected: Option<&str>) -> Result<Creds, TokenErr> {
        if !key.trim().is_empty() {
            let region = std::env::var("KIRO_API_REGION").ok().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| API_KEY_REGION.into());
            return Ok(Creds { token: key.trim().to_string(), region, profile_arn: String::new(), api_key: true, expires_at: u64::MAX });
        }
        let usable = |c: &Creds| c.expires_at > crate::now() + EARLY && Some(c.token.as_str()) != rejected;
        if let Some(c) = self.cache.lock().unwrap().clone().filter(usable) {
            return Ok(c);
        }
        let _one = self.busy.lock().unwrap();
        if let Some(c) = self.cache.lock().unwrap().clone().filter(usable) {
            return Ok(c);
        }
        let keep = |c: Creds| {
            *self.cache.lock().unwrap() = Some(c.clone());
            Ok(c)
        };
        let stored = read_db(&self.db).map_err(TokenErr::SignIn)?;
        if stored.fresh(rejected) {
            return keep(stored.creds());
        }
        let _lock = Lock::take(&self.dir)?;
        // Another process may have refreshed while this one waited.
        let stored = read_db(&self.db).map_err(TokenErr::SignIn)?;
        if stored.fresh(rejected) {
            return keep(stored.creds());
        }
        let origin = hex(&crate::providers::chatgpt::sha256(stored.refresh.as_bytes()));
        let ours = self.session().filter(|s| s.from == origin);
        if let Some(s) = ours.as_ref().filter(|s| s.fresh(rejected)) {
            return keep(s.creds());
        }
        if let Some(cli) = &self.cli {
            refresh_with_cli(cli);
            if let Ok(after) = read_db(&self.db) {
                if after.fresh(rejected) {
                    common::log("Kiro: Kiro CLI refreshed its login");
                    return keep(after.creds());
                }
            }
        }
        // Kiro CLI could not do it (not installed, or it did not refresh): ccat refreshes, from the newest token it has.
        let base = ours.unwrap_or_else(|| stored.clone());
        if base.refresh.is_empty() {
            return Err(TokenErr::SignIn("Kiro CLI's login expired: run `kiro-cli login`.".into()));
        }
        let mut next = refresh_tokens(&base, self.refresh_url.as_deref())?;
        next.from = origin;
        let text = serde_json::to_string(&next).map_err(|e| TokenErr::Later(e.to_string()))?;
        crate::providers::gemini_web::store::write_atomic_secure(&self.dir.join("session.json"), text.as_bytes()).map_err(|e| TokenErr::Later(format!("could not save the Kiro session: {e}")))?;
        common::log("Kiro: refreshed the Kiro CLI login (kept in ccat's own session file)");
        keep(next.creds())
    }

    /// For the Settings page: who is signed in, from Kiro CLI's stored login (nothing is refreshed).
    pub(crate) fn status(&self) -> Result<(String, String, u64), String> {
        let l = read_db(&self.db)?;
        let how = match (l.kind.as_str(), l.provider.as_str()) {
            ("social", p) if !p.is_empty() => format!("Kiro CLI · {}{}", p[..1].to_uppercase(), &p[1..]),
            ("social", _) => "Kiro CLI · social login".to_string(),
            _ => "Kiro CLI · AWS Builder ID / IAM Identity Center".to_string(),
        };
        let expires = self.session().filter(|s| s.expires_at > l.expires_at).map_or(l.expires_at, |s| s.expires_at);
        Ok((how, l.region, expires))
    }
}

/// `kiro-cli whoami` checks the login with Kiro's servers, refreshing it the way Kiro CLI always does. Waits up to
/// 45 s, without a window.
fn refresh_with_cli(cli: &Path) {
    let mut cmd = std::process::Command::new(cli);
    cmd.arg("whoami").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let Ok(mut child) = cmd.spawn() else { return };
    let end = Instant::now() + Duration::from_secs(45);
    while Instant::now() < end {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
}

/// A refresh by ccat: social logins at Kiro's auth service, Builder ID / Identity Center at AWS SSO OIDC (the
/// endpoints Kiro's clients use). A rotated refresh token replaces the old one.
fn refresh_tokens(l: &Login, url: Option<&str>) -> Result<Login, TokenErr> {
    let (url, body) = if l.kind == "social" {
        (url.map(String::from).unwrap_or_else(|| format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", l.region)), json!({ "refreshToken": l.refresh }))
    } else {
        if l.client_id.is_empty() || l.client_secret.is_empty() || l.sso_region.is_empty() {
            return Err(TokenErr::SignIn("Kiro CLI's login expired and cannot be refreshed here: run `kiro-cli login`.".into()));
        }
        (url.map(String::from).unwrap_or_else(|| format!("https://oidc.{}.amazonaws.com/token", l.sso_region)), json!({ "grantType": "refresh_token", "clientId": l.client_id, "clientSecret": l.client_secret, "refreshToken": l.refresh }))
    };
    let sent = common::agent(Some(Duration::from_secs(30))).post(&url).header("Content-Type", "application/json").header("User-Agent", USER_AGENT).send(body.to_string());
    let mut res = sent.map_err(|e| TokenErr::Later(format!("Kiro token refresh failed: {e}")))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let code = v["error"].as_str().or(v["__type"].as_str()).unwrap_or("");
        let msg = format!("Kiro token refresh failed ({status}{}{code})", if code.is_empty() { "" } else { ": " });
        return Err(if matches!(status, 400 | 401 | 403) { TokenErr::SignIn(format!("{msg}; sign in again with `kiro-cli login`.")) } else { TokenErr::Later(msg) });
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| TokenErr::Later("Kiro token refresh answered something that is not JSON".into()))?;
    let access = pick(&v, &["accessToken", "access_token"]);
    let life = v["expiresIn"].as_u64().or(v["expires_in"].as_u64()).unwrap_or(0);
    if access.is_empty() || life == 0 {
        return Err(TokenErr::Later("Kiro token refresh returned no usable token".into()));
    }
    let mut n = l.clone();
    n.access = access.to_string();
    n.expires_at = crate::now() + life;
    if let Some(r) = Some(pick(&v, &["refreshToken", "refresh_token"])).filter(|s| !s.is_empty()) {
        n.refresh = r.to_string();
    }
    if let Some(a) = Some(pick(&v, &["profileArn"])).filter(|s| !s.is_empty()) {
        n.profile_arn = a.to_string();
    }
    Ok(n)
}

/// The process's sign-in (Kiro CLI's login on this machine).
pub(crate) fn auth() -> &'static Auth {
    static AUTH: std::sync::OnceLock<Auth> = std::sync::OnceLock::new();
    AUTH.get_or_init(Auth::new)
}

// ---------------------------------------------------------------- endpoints

#[cfg(test)]
pub(crate) static FAKE_HOST: Mutex<Option<String>> = Mutex::new(None);

/// `runtime` or `management`, in the region: `https://<service>.<region>.kiro.dev`.
pub(crate) fn host(service: &str, region: &str) -> String {
    #[cfg(test)]
    if let Some(h) = FAKE_HOST.lock().unwrap().clone() {
        return h;
    }
    format!("https://{service}.{region}.kiro.dev")
}

/// The headers every Kiro call carries: the bearer (an API key says so), the AWS JSON target, and who is asking.
pub(crate) fn headers(c: &Creds, target: &str) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("Authorization", format!("Bearer {}", c.token)),
        ("Content-Type", "application/x-amz-json-1.0".to_string()),
        ("Accept", "*/*".to_string()),
        ("X-Amz-Target", target.to_string()),
        ("User-Agent", USER_AGENT.to_string()),
    ];
    if c.api_key {
        h.push(("TokenType", "API_KEY".to_string()));
    }
    h
}

/// A JSON call to the control plane (model catalog, credits).
fn control(c: &Creds, target: &str, mut body: Value) -> Result<Value, String> {
    if !c.api_key {
        body["profileArn"] = json!(c.profile_arn);
    }
    let mut req = common::agent(Some(Duration::from_secs(30))).post(format!("{}/", host("management", &c.region)));
    for (k, v) in headers(c, target) {
        req = req.header(k, v);
    }
    let mut res = req.send(body.to_string()).map_err(|e| format!("Kiro: {e}"))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    if status != 200 {
        let code = v["reason"].as_str().filter(|r| !r.is_empty()).or_else(|| v["__type"].as_str().map(|t| t.rsplit('#').next().unwrap_or(t))).unwrap_or("");
        return Err(match status {
            401 | 403 => "Kiro refused the sign-in (run `kiro-cli login` again).".to_string(),
            _ => format!("Kiro answered {status}{}{code}", if code.is_empty() { "" } else { ": " }),
        });
    }
    Ok(v)
}

/// The models the plan offers, as Kiro lists them. An API key has no profile, so Kiro lists nothing for it: the ids
/// Kiro listed on 2026-11-07 stand in (without capabilities).
pub fn list_models(key: &str) -> Result<Vec<KiroModel>, String> {
    let c = auth().access(key, None).map_err(|e| e.failure().message)?;
    if c.api_key {
        return Ok(KNOWN_IDS.iter().map(|id| KiroModel { id: id.to_string(), name: id.to_string(), ..Default::default() }).collect());
    }
    let models = parse_models(&control(&c, "AmazonCodeWhispererService.ListAvailableModels", json!({ "origin": "KIRO_CLI" }))?);
    if models.is_empty() {
        return Err("Kiro listed no models for this account.".into());
    }
    Ok(models)
}

// ---------------------------------------------------------------- credits

/// "KIRO FREE" → "Kiro Free".
fn plan_title(s: &str) -> String {
    s.split_whitespace().map(|w| {
        let w = w.to_lowercase();
        let mut c = w.chars();
        c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str())
    }).collect::<Vec<_>>().join(" ")
}

/// `GetUsageLimits` as bars: the plan's monthly credits, an active free trial and each active bonus, with how much of
/// each is spent (`part`: "81.1 / 4000"). Times are unix seconds (as Kiro answered on 2026-11-07).
pub fn parse_usage(v: &Value) -> (String, Vec<crate::usage::Bar>) {
    let plan = plan_title(v["subscriptionInfo"]["subscriptionTitle"].as_str().unwrap_or(""));
    let mut bars = Vec::new();
    let mut bar = |label: String, used: f64, limit: f64, resets: f64| {
        if limit > 0.0 {
            bars.push(crate::usage::Bar {
                label,
                used: (used / limit * 100.0).clamp(0.0, 100.0),
                resets: resets.max(0.0) as u64,
                window: 30 * 86_400,
                part: format!("{} / {}", trim_num(used), trim_num(limit)),
                ..Default::default()
            });
        }
    };
    let active = |s: &Value| s.as_str().is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
    for b in v["usageBreakdownList"].as_array().into_iter().flatten() {
        let unit = b["displayNamePlural"].as_str().unwrap_or("Credits");
        let reset = b["nextDateReset"].as_f64().or(v["nextDateReset"].as_f64()).unwrap_or(0.0);
        let num = |o: &Value, k: &str| o[format!("{k}WithPrecision")].as_f64().or(o[k].as_f64()).unwrap_or(0.0);
        bar(format!("Monthly {}", unit.to_lowercase()), num(b, "currentUsage"), num(b, "usageLimit"), reset);
        let trial = &b["freeTrialInfo"];
        if trial.is_object() && active(&trial["freeTrialStatus"]) {
            bar("Free trial".into(), num(trial, "currentUsage"), num(trial, "usageLimit"), trial["freeTrialExpiry"].as_f64().unwrap_or(0.0));
        }
        for bonus in b["bonuses"].as_array().into_iter().flatten().filter(|x| active(&x["status"])) {
            let name = bonus["displayName"].as_str().unwrap_or("bonus");
            bar(format!("Bonus · {name}"), bonus["currentUsage"].as_f64().unwrap_or(0.0), bonus["usageLimit"].as_f64().unwrap_or(0.0), bonus["expiresAt"].as_f64().unwrap_or(0.0));
        }
    }
    (plan, bars)
}

fn trim_num(n: f64) -> String {
    if (n - n.round()).abs() < 0.05 { format!("{}", n.round() as i64) } else { format!("{n:.1}") }
}

/// The plan and its credit bars (`usage` polls this every few minutes). An API key's usage is not listed.
pub fn fetch_usage(key: &str) -> Result<(String, Vec<crate::usage::Bar>), String> {
    let c = auth().access(key, None).map_err(|e| e.failure().message)?;
    if c.api_key {
        return Ok((String::new(), Vec::new()));
    }
    let v = control(&c, "AmazonCodeWhispererService.GetUsageLimits", json!({ "origin": "KIRO_CLI", "resourceType": "AGENTIC_REQUEST" }))?;
    Ok(parse_usage(&v))
}

/// Seconds until the earliest credit bar that is used up resets, from the tray's last reading: what a "credits used
/// up" refusal tells the proxy to wait.
pub(crate) fn credits_back() -> Option<u64> {
    let now = crate::now();
    crate::usage::load_usage().kiro.bars.iter().filter(|b| b.out() && b.resets > now).map(|b| b.resets - now).min()
}

// ---------------------------------------------------------------- web search

/// One hit of Kiro's hosted `web_search` tool.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hit {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
    pub(crate) published: Option<u64>,
}

/// The hits inside a `tools/call` answer: `result.content[0].text` is itself JSON (`{"results":[…]}`).
pub(crate) fn parse_hits(v: &Value) -> Result<Vec<Hit>, String> {
    if let Some(e) = v["error"].as_object() {
        return Err(format!("Kiro web search failed: {}", e.get("message").and_then(Value::as_str).unwrap_or("error")));
    }
    if v["result"]["isError"] == true {
        return Err("Kiro web search reported an error".into());
    }
    let text = v["result"]["content"].as_array().into_iter().flatten().find(|c| c["type"] == "text").and_then(|c| c["text"].as_str()).ok_or("Kiro web search answered without results")?;
    let inner: Value = serde_json::from_str(text).map_err(|_| "Kiro web search results are not JSON".to_string())?;
    Ok(inner["results"].as_array().into_iter().flatten().filter_map(|r| {
        Some(Hit {
            title: r["title"].as_str().unwrap_or("").to_string(),
            url: r["url"].as_str().filter(|u| !u.is_empty())?.to_string(),
            snippet: r["snippet"].as_str().unwrap_or("").to_string(),
            published: r["publishedDate"].as_u64().map(|ms| ms / 1000),
        })
    }).collect())
}

/// Kiro's own web search (the `web_search` tool of its hosted MCP server, `runtime.<region>.kiro.dev/mcp`), as Kiro
/// CLI runs it.
pub(crate) fn web_search(c: &Creds, query: &str) -> Result<Vec<Hit>, Failure> {
    let id = format!("web_search_{}", common::random_hex(8));
    let mut body = json!({ "id": id, "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "web_search", "arguments": { "query": query } } });
    if !c.api_key {
        body["profileArn"] = json!(c.profile_arn);
    }
    let mut req = common::agent(Some(Duration::from_secs(60))).post(format!("{}/mcp", host("runtime", &c.region)));
    for (k, v) in headers(c, "") {
        if k != "X-Amz-Target" && k != "Content-Type" {
            req = req.header(k, v);
        }
    }
    let mut res = req.header("Content-Type", "application/json").send(body.to_string()).map_err(|e| Failure { status: 502, message: format!("Kiro web search: {e}"), retry_after: None })?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(Failure { status, message: format!("Kiro web search answered {status}"), retry_after: None });
    }
    parse_hits(&serde_json::from_str(&text).unwrap_or_default()).map_err(|m| Failure { status: 502, message: m, retry_after: None })
}

// ---------------------------------------------------------------- settings page

/// Opens a terminal running `kiro-cli login`, Kiro's own browser sign-in.
fn open_login(cli: &Path) -> Result<(), String> {
    use std::process::Command;
    let cli = cli.display().to_string();
    #[cfg(windows)]
    let r = Command::new("cmd").args(["/c", "start", "Kiro CLI login", &cli, "login"]).spawn();
    #[cfg(target_os = "macos")]
    let r = Command::new("osascript").args(["-e", &format!("tell application \"Terminal\" to do script \"'{}' login\"", cli.replace('\'', "'\\''")), "-e", "tell application \"Terminal\" to activate"]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = Command::new("x-terminal-emulator").args(["-T", "Kiro CLI login", "-e", &cli, "login"]).spawn();
    r.map(|_| ()).map_err(|e| format!("could not open a terminal: {e}"))
}

/// How someone is signed in, the region, and when the token expires.
type Status = Result<(String, String, u64), String>;

/// The sign-in line, read from Kiro CLI's database at most every 3 seconds.
fn status_line() -> Status {
    static LAST: Mutex<Option<(Instant, Status)>> = Mutex::new(None);
    let mut g = LAST.lock().unwrap();
    if let Some((_, r)) = g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(3)) {
        return r.clone();
    }
    let r = Auth::with(cli_db(), dir(), None, None).status();
    *g = Some((Instant::now(), r.clone()));
    r
}

/// Settings → Kiro: its switch, the sign-in (Kiro CLI's), an optional API key, the credits and the model list.
pub(crate) fn page(ed: &mut crate::settings::providers::ProvidersEditor, ui: &mut eframe::egui::Ui, cfg: &mut crate::Config, feed: &crate::usage::Feed) {
    use crate::settings::{group, providers::{count, field, head, name, note, row}};
    use eframe::egui::{self, RichText};
    let p = crate::pal(ui);
    let Some(i) = cfg.providers.iter().position(|p| p.kiro) else { return };
    let pr = &mut cfg.providers[i];
    let title = pr.name.clone();
    head(ui, |ui| {
        let mut on = !pr.disabled;
        if crate::switch(ui, &mut on, "").on_hover_text("Off: Kiro is not offered in the pickers and not used for routing.").changed() {
            pr.disabled = !on;
        }
        name(ui, &title, on);
    });
    group(ui, |ui, g| {
        feed.analytics(ui, g, &title);
        if pr.key.trim().is_empty() {
            g.item(ui, |ui| feed.limits(ui, crate::usage::Src::Kiro as usize, &feed.usage.kiro_plan, &feed.usage.kiro.bars, feed.usage.kiro.fetched, &feed.usage.kiro.error));
        }
    });
    group(ui, |ui, g| {
        g.item(ui, |ui| {
            ui.label(RichText::new("Sign-in").size(14.5).color(p.fg));
            let cli = find_cli();
            match status_line() {
                Ok((how, region, expires)) => {
                    let left = expires.saturating_sub(crate::now());
                    let when = if left == 0 { "token expired; ccat lets Kiro CLI refresh it on the next request".to_string() } else { format!("token valid for {}m", left / 60) };
                    note(ui, &format!("{how} · {region} · {when}"), p.subtle);
                }
                Err(e) => note(ui, &e, if pr.key.trim().is_empty() { p.danger } else { p.subtle }),
            }
            ui.horizontal(|ui| {
                match &cli {
                    Some(cli) => {
                        if ui.button("Sign in with Kiro CLI").on_hover_text("Opens a terminal running `kiro-cli login` (Kiro's own browser sign-in)").clicked() {
                            if let Err(e) = open_login(cli) {
                                ed.fetch_errs.insert(title.clone(), e);
                            }
                        }
                    }
                    None => {
                        let link = egui::Label::new(RichText::new("Install Kiro CLI").size(11.5).color(p.subtle).underline()).sense(egui::Sense::click());
                        if ui.add(link).on_hover_text("https://kiro.dev/cli/").clicked() {
                            crate::open_browser("https://kiro.dev/cli/");
                        }
                    }
                }
            });
            note(ui, "ccat reads Kiro CLI's login read-only and lets Kiro CLI refresh it; it never stores your Kiro password.", p.subtle);
        });
        g.item(ui, |ui| {
            field(ui, "API key", &mut pr.key, egui::Id::new("ccat-kiro-key"), true, "optional · ksk_… (Kiro headless mode)");
            note(ui, "Leave empty to use Kiro CLI's login. An API key (Kiro Pro and up, app.kiro.dev → API Keys) needs no CLI; its credits are not shown.", p.subtle);
        });
    });
    let n = crate::model_count(pr);
    row(ui, |ui, _| {
        ed.fetch_btn(ui, pr);
        count(ui, "Models", n);
    });
    if let Some(e) = ed.fetch_errs.get(&pr.name) {
        note(ui, e, p.danger);
    } else if pr.models.is_empty() && pr.custom.is_empty() {
        note(ui, "Click Fetch (↻) to list the models your Kiro plan offers.", p.subtle);
    } else if !pr.kiro_models.is_empty() {
        let line = pr.kiro_models.iter().filter(|m| m.rate > 0.0).map(|m| format!("{} ×{}", m.id, (m.rate * 100.0).round() / 100.0)).collect::<Vec<_>>().join(" · ");
        if !line.is_empty() {
            note(ui, &format!("Credit multipliers: {line}"), p.subtle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ccat-kiro-{tag}-{}", common::random_hex(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A Kiro CLI database with the tables and rows it really has (values made up).
    fn fake_db(dir: &Path, token: &Value, profile: Option<&str>) -> PathBuf {
        let path = dir.join("data.sqlite3");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE auth_kv (key TEXT PRIMARY KEY, value TEXT); CREATE TABLE state (key TEXT PRIMARY KEY, value BLOB);").unwrap();
        db.execute("INSERT INTO auth_kv VALUES ('kirocli:social:token', ?1)", [token.to_string()]).unwrap();
        if let Some(p) = profile {
            db.execute("INSERT INTO state VALUES ('api.codewhisperer.profile', ?1)", [p]).unwrap();
        }
        path
    }

    fn rfc3339(t: u64) -> String {
        // Days from the civil calendar (Howard Hinnant's algorithm), enough for a test timestamp.
        let (days, secs) = ((t / 86_400) as i64, t % 86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + (m <= 2) as i64;
        format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.7687767Z", secs / 3600, secs / 60 % 60, secs % 60)
    }

    #[test]
    fn reads_kiro_clis_social_login_and_profile() {
        let d = scratch("read");
        let exp = crate::now() + 3600;
        let db = fake_db(&d, &json!({ "access_token": "AT", "refresh_token": "RT", "expires_at": rfc3339(exp), "provider": "google", "profile_arn": "" }),
            Some(r#"{"arn":"arn:aws:codewhisperer:eu-central-1:111122223333:profile/ABC","profile_name":"Social_Default_Profile"}"#));
        let l = read_db(&db).unwrap();
        assert_eq!((l.access.as_str(), l.refresh.as_str(), l.kind.as_str(), l.region.as_str()), ("AT", "RT", "social", "eu-central-1"));
        assert_eq!(l.expires_at, exp, "Kiro CLI's 7-digit fraction parses");
        assert!(l.profile_arn.ends_with("profile/ABC"));
        let a = Auth::with(db, d.join("ccat"), None, None);
        let c = a.access("", None).ok().unwrap();
        assert_eq!((c.token.as_str(), c.api_key), ("AT", false));
        assert_eq!(a.status().unwrap().0, "Kiro CLI · Google");
    }

    #[test]
    fn a_missing_login_asks_for_kiro_cli_login() {
        let d = scratch("none");
        let a = Auth::with(d.join("nope.sqlite3"), d.join("ccat"), None, None);
        assert!(matches!(a.access("", None), Err(TokenErr::SignIn(m)) if m.contains("kiro-cli login")));
        let c = a.access(" ksk_abc ", None).ok().unwrap();
        assert_eq!((c.token.as_str(), c.api_key, c.profile_arn.as_str()), ("ksk_abc", true, ""), "an API key needs no CLI login");
    }

    /// One HTTP answer per connection, each request's body logged.
    fn fake_server(answers: Vec<(u16, String)>) -> (String, std::sync::Arc<Mutex<Vec<Value>>>) {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (mut s, (status, body)) in l.incoming().flatten().zip(answers) {
                let req = crate::proxy::http::read_request(&s).unwrap();
                log.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap_or_default());
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (url, seen)
    }

    #[test]
    fn an_expired_login_is_refreshed_once_kept_aside_and_reused() {
        let d = scratch("refresh");
        let db = fake_db(&d, &json!({ "access_token": "OLD", "refresh_token": "RT1", "expires_at": rfc3339(crate::now() - 10), "provider": "github" }),
            Some(r#"{"arn":"arn:aws:codewhisperer:us-east-1:1:profile/P"}"#));
        let (url, seen) = fake_server(vec![(200, json!({ "accessToken": "NEW", "refreshToken": "RT2", "expiresIn": 3600, "profileArn": "arn:aws:codewhisperer:us-east-1:1:profile/P" }).to_string())]);
        let a = Auth::with(db.clone(), d.join("ccat"), None, Some(url.clone()));
        assert_eq!(a.access("", None).ok().unwrap().token, "NEW");
        assert_eq!(seen.lock().unwrap()[0], json!({ "refreshToken": "RT1" }));
        // Another process (no memory cache) finds ccat's session, which still descends from Kiro CLI's token.
        let b = Auth::with(db.clone(), d.join("ccat"), None, Some(url));
        assert_eq!(b.access("", None).ok().unwrap().token, "NEW");
        assert_eq!(seen.lock().unwrap().len(), 1, "no second refresh");
        let kept: Login = serde_json::from_str(&std::fs::read_to_string(d.join("ccat").join("session.json")).unwrap()).unwrap();
        assert_eq!(kept.refresh, "RT2", "the rotated refresh token is the one kept");
        // Kiro CLI's database itself is never written.
        assert_eq!(read_db(&db).unwrap().access, "OLD");
    }

    #[test]
    fn a_refused_refresh_means_sign_in_again() {
        let d = scratch("refused");
        let db = fake_db(&d, &json!({ "access_token": "OLD", "refresh_token": "RT1", "expires_at": rfc3339(crate::now() - 10) }), None);
        let (url, _) = fake_server(vec![(400, r#"{"error":"invalid_grant"}"#.into())]);
        let a = Auth::with(db, d.join("ccat"), None, Some(url));
        assert!(matches!(a.access("", None), Err(TokenErr::SignIn(m)) if m.contains("invalid_grant") && m.contains("kiro-cli login")));
    }

    #[test]
    fn a_rejected_token_is_not_handed_out_again() {
        let d = scratch("rejected");
        let db = fake_db(&d, &json!({ "access_token": "AT", "refresh_token": "RT", "expires_at": rfc3339(crate::now() + 3600) }), None);
        let (url, _) = fake_server(vec![(200, json!({ "accessToken": "AT2", "expiresIn": 3600 }).to_string())]);
        let a = Auth::with(db, d.join("ccat"), None, Some(url));
        assert_eq!(a.access("", None).ok().unwrap().token, "AT");
        assert_eq!(a.access("", Some("AT")).ok().unwrap().token, "AT2");
    }

    #[test]
    fn the_catalog_becomes_models_with_their_request_fields() {
        // Trimmed from the live ListAvailableModels answer (2026-11-07).
        let v = json!({ "defaultModel": { "modelId": "auto" }, "models": [
            { "modelId": "auto", "modelName": "auto", "tokenLimits": { "maxInputTokens": 1000000, "maxOutputTokens": 64000 }, "rateMultiplier": 1.0,
              "supportedInputTypes": ["TEXT", "IMAGE"], "additionalModelRequestFieldsSchema": {}, "promptCaching": { "maximumCacheCheckpointsPerRequest": 4, "supportsPromptCaching": true } },
            { "modelId": "claude-sonnet-4.6", "tokenLimits": { "maxInputTokens": 1000000, "maxOutputTokens": 64000 }, "rateMultiplier": 1.3,
              "additionalModelRequestFieldsSchema": { "type": "object", "properties": {
                "thinking": { "type": "object", "properties": { "type": { "type": "string", "enum": ["adaptive", "disabled"] } } },
                "output_config": { "type": "object", "properties": { "effort": { "type": "string", "enum": ["low", "medium", "high", "max"], "default": "high" } } },
                "max_tokens": { "type": "integer", "minimum": 1024, "maximum": 64000 } }, "additionalProperties": false } },
            { "modelId": "kimi-k3", "tokenLimits": { "maxInputTokens": 1000000 }, "additionalModelRequestFieldsSchema": { "type": "object", "properties": {
                "reasoning": { "type": "object", "properties": { "effort": { "type": "string", "enum": ["low", "high", "max"], "default": "max" } } } } } },
            { "modelName": "no id" }
        ] });
        let m = parse_models(&v);
        assert_eq!(m.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["auto", "claude-sonnet-4.6", "kimi-k3"]);
        assert_eq!((m[0].effort_key.as_str(), m[0].caching, m[0].cache_points, m[0].images), ("", true, 4, true));
        assert_eq!((m[1].effort_key.as_str(), m[1].efforts.len(), m[1].default_effort.as_str(), m[1].max_tokens), ("output_config", 4, "high", true));
        assert_eq!(m[1].thinking, ["adaptive", "disabled"]);
        assert_eq!((m[2].effort_key.as_str(), m[2].efforts.clone(), m[2].window()), ("reasoning", vec!["low".to_string(), "high".into(), "max".into()], 1_000_000));
    }

    #[test]
    fn credits_become_bars_with_amounts() {
        // The live GetUsageLimits answer of a free plan with a bonus (2026-11-07), trimmed.
        let v = json!({ "nextDateReset": 1796083200.0, "subscriptionInfo": { "subscriptionTitle": "KIRO FREE" }, "usageBreakdownList": [{
            "bonuses": [{ "currentUsage": 81.06, "displayName": "kiroween-26", "expiresAt": 1798790400.0, "status": "ACTIVE", "usageLimit": 4000.0 },
                        { "currentUsage": 5.0, "displayName": "old", "status": "EXPIRED", "usageLimit": 10.0 }],
            "currentUsageWithPrecision": 0.0, "displayNamePlural": "Credits",
            "freeTrialInfo": { "currentUsageWithPrecision": 500.0, "freeTrialStatus": "EXPIRED", "usageLimitWithPrecision": 500.0 },
            "nextDateReset": 1796083200.0, "resourceType": "CREDIT", "usageLimitWithPrecision": 50.0 }] });
        let (plan, bars) = parse_usage(&v);
        assert_eq!(plan, "Kiro Free");
        assert_eq!(bars.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["Monthly credits", "Bonus · kiroween-26"], "expired trial and bonus left out");
        assert_eq!((bars[0].used, bars[0].resets, bars[0].part.as_str()), (0.0, 1796083200, "0 / 50"));
        assert_eq!((bars[1].part.as_str(), bars[1].resets), ("81.1 / 4000", 1798790400));
        assert!((bars[1].used - 2.0265).abs() < 0.01);
    }

    #[test]
    fn web_search_hits_are_read_from_the_mcp_answer() {
        let inner = json!({ "results": [
            { "title": "Rust Release Notes", "url": "https://doc.rust-lang.org/beta/releases.html", "snippet": "1 (2026-09-03)", "publishedDate": 1788393600000u64 },
            { "title": "no url", "url": "" }
        ] });
        let v = json!({ "error": null, "id": "x", "jsonrpc": "2.0", "result": { "content": [{ "type": "text", "text": inner.to_string() }] } });
        let hits = parse_hits(&v).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].title.as_str(), hits[0].published), ("Rust Release Notes", Some(1788393600)));
        assert!(parse_hits(&json!({ "error": { "message": "boom" } })).unwrap_err().contains("boom"));
        assert!(parse_hits(&json!({ "result": { "content": [] } })).is_err());
    }
}
