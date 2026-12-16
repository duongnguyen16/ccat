//! Kiro (AWS Kiro / CodeWhisperer): independent multi-account authentication (direct Google / GitHub / AWS Builder ID
//! browser flows, local auto-import from Kiro IDE / CLI / AWS SSO cache, and token / API key import), model catalog,
//! credit tracking, hosted `web_search`, and `GenerateAssistantResponse` proxying (see `proxy`, `convert`, `wire`).
//! No external `kiro-cli` binary is required at runtime; tokens refresh directly over HTTPS.

pub(crate) mod convert;
pub(crate) mod proxy;
pub(crate) mod wire;

use crate::settings::type_scale as ty;
use crate::common::{self, Failure};
use crate::settings::providers::LoginJob;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

/// What every request to Kiro says it is.
pub(crate) const USER_AGENT: &str = concat!("ccat/", env!("CARGO_PKG_VERSION"));
/// A token is refreshed this long before it expires.
const EARLY: u64 = 300;
const API_KEY_REGION: &str = "us-east-1";
const BUILDER_ID_START_URL: &str = "https://view.awsapps.com/start";
const IDC_ISSUER_URL: &str = "https://identitycenter.amazonaws.com/ssoins-722374e8c3c8e6c6";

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
    pub fn window(&self) -> u64 {
        if self.max_input > 0 { self.max_input } else { 200_000 }
    }
}

/// The catalog as `ListAvailableModels` answers it (`models[]` with `additionalModelRequestFieldsSchema`).
pub fn parse_models(v: &Value) -> Vec<KiroModel> {
    let mut out = Vec::new();
    for m in v["models"].as_array().into_iter().flatten() {
        let Some(id) = m["modelId"].as_str().filter(|s| !s.is_empty() && !common::is_disabled_model(s)) else {
            continue;
        };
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

const KNOWN_IDS: [&str; 15] = [
    "auto", "claude-opus-5.5", "claude-sonnet-5.5", "claude-haiku-5.5", "claude-opus-5", "claude-sonnet-5",
    "claude-opus-4.8", "claude-opus-4.7", "claude-opus-4.6", "claude-sonnet-4.6", "claude-haiku-4.5",
    "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "kimi-k3",
];

// ---------------------------------------------------------------- accounts & credentials

/// One saved Kiro account (no `Debug`: tokens never reach logs).
#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
pub struct KiroAccount {
    pub id: String,
    pub email: String,
    pub label: String,
    /// "social" | "idc" | "imported" | "api_key"
    pub auth_method: String,
    /// "Google" | "Github" | "Cognito" | "BuilderId" | "Enterprise" | "Imported" | "ApiKey"
    pub provider: String,
    pub refresh_token: String,
    pub access_token: String,
    pub expires_at: u64,
    pub profile_arn: String,
    pub region: String,
    pub sso_region: String,
    pub client_id: String,
    pub client_secret: String,
    pub start_url: String,
    pub plan: String,
    pub disabled: bool,
}

impl KiroAccount {
    pub fn stable_id(&self) -> String {
        if !self.id.is_empty() {
            return self.id.clone();
        }
        if !self.email.is_empty() {
            return self.email.clone();
        }
        if !self.profile_arn.is_empty() {
            return self.profile_arn.clone();
        }
        let prefix: String = self.refresh_token.chars().take(16).collect();
        format!("kiro:{}:{prefix}", self.provider)
    }

    pub fn display_name(&self) -> String {
        if !self.email.is_empty() {
            return self.email.clone();
        }
        if !self.label.is_empty() {
            return self.label.clone();
        }
        if self.is_api_key() {
            let tail: String = self.refresh_token.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
            return if tail.is_empty() { "Kiro API key".into() } else { format!("ksk_…{tail}") };
        }
        if let Some(tail) = self.profile_arn.rsplit('/').next().filter(|s| !s.is_empty() && *s != self.profile_arn) {
            return format!("{} · {tail}", self.provider_badge());
        }
        self.provider_badge().to_string()
    }

    pub fn alias(&self) -> String {
        let name = self.display_name();
        name.split('@').next().unwrap_or(&name).to_string()
    }

    pub fn provider_badge(&self) -> &str {
        match self.provider.as_str() {
            "" => match self.auth_method.as_str() {
                "api_key" => "API key",
                "idc" => "Builder ID",
                "imported" => "Imported",
                _ => "Kiro",
            },
            "BuilderId" => "Builder ID",
            p => p,
        }
    }

    pub fn is_api_key(&self) -> bool {
        self.auth_method == "api_key" || self.refresh_token.trim().starts_with("ksk_")
    }

    pub fn api_region(&self) -> String {
        let from_arn = arn_region(&self.profile_arn);
        if !from_arn.is_empty() {
            return from_arn.to_string();
        }
        if !self.region.is_empty() {
            return self.region.clone();
        }
        if !self.sso_region.is_empty() {
            return self.sso_region.clone();
        }
        API_KEY_REGION.to_string()
    }

    pub fn fresh(&self, rejected: Option<&str>) -> bool {
        if self.is_api_key() {
            return !self.refresh_token.trim().is_empty() && Some(self.refresh_token.trim()) != rejected;
        }
        !self.access_token.is_empty() && self.expires_at > crate::now() + EARLY && Some(self.access_token.as_str()) != rejected
    }

    pub fn creds(&self) -> Creds {
        if self.is_api_key() {
            let region = std::env::var("KIRO_API_REGION").ok().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| {
                if self.region.is_empty() { API_KEY_REGION.into() } else { self.region.clone() }
            });
            return Creds { token: self.refresh_token.trim().to_string(), region, profile_arn: String::new(), api_key: true };
        }
        Creds { token: self.access_token.clone(), region: self.api_region(), profile_arn: self.profile_arn.clone(), api_key: false }
    }

    pub fn matches(&self, other: &KiroAccount) -> bool {
        (!self.email.is_empty() && self.email.eq_ignore_ascii_case(&other.email) && self.provider.eq_ignore_ascii_case(&other.provider))
            || (!self.id.is_empty() && self.id == other.id)
            || (!self.refresh_token.is_empty() && self.refresh_token == other.refresh_token)
    }
}

/// Where requests go and with what. No `Debug`: nothing here may reach a log by accident.
#[derive(Clone)]
pub(crate) struct Creds {
    pub(crate) token: String,
    pub(crate) region: String,
    pub(crate) profile_arn: String,
    pub(crate) api_key: bool,
}

#[derive(Clone)]
pub(crate) enum TokenErr {
    SignIn(String),
    Later(String),
    Network(String),
}

impl TokenErr {
    pub(crate) fn failure(&self) -> Failure {
        match self {
            TokenErr::SignIn(m) => Failure { status: 401, message: m.clone(), retry_after: None, network: false, model_stop: false },
            TokenErr::Later(m) => Failure { status: 502, message: m.clone(), retry_after: None, network: false, model_stop: false },
            TokenErr::Network(m) => common::network_fail(m.clone()),
        }
    }
}

// ---------------------------------------------------------------- helpers

#[cfg(test)]
pub(crate) static FAKE_HOST: Mutex<Option<String>> = Mutex::new(None);
#[cfg(test)]
pub(crate) static FAKE_OIDC_HOST: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn host(service: &str, region: &str) -> String {
    #[cfg(test)]
    if let Some(h) = FAKE_HOST.lock().unwrap().clone() {
        return h;
    }
    format!("https://{service}.{region}.kiro.dev")
}

fn social_auth_base(region: &str) -> String {
    #[cfg(test)]
    if let Some(h) = FAKE_OIDC_HOST.lock().unwrap().clone() {
        return h;
    }
    format!("https://prod.{region}.auth.desktop.kiro.dev")
}

fn oidc_base(region: &str) -> String {
    #[cfg(test)]
    if let Some(h) = FAKE_OIDC_HOST.lock().unwrap().clone() {
        return h;
    }
    format!("https://oidc.{region}.amazonaws.com")
}

fn pick<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|k| v[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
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

fn arn_region(arn: &str) -> &str {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() == 6 && parts[0] == "arn" { parts[3] } else { "" }
}

/// Decodes a JWT payload to extract email if present (no signature check needed: display label only).
pub fn extract_jwt_email(token: &str) -> String {
    let Some(payload) = token.split('.').nth(1) else { return String::new() };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')) else {
        return String::new();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return String::new() };
    pick(&v, &["email", "preferred_username", "upn", "sub"]).trim().to_string()
}

/// Normalizes social provider strings (`"google"` → `"Google"`, `"github"` → `"Github"`, `"builder-id"` → `"BuilderId"`).
fn norm_provider(raw: &str, auth_method: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "google" => "Google".into(),
        "github" => "Github".into(),
        "cognito" => "Cognito".into(),
        "builder-id" | "builderid" => "BuilderId".into(),
        "enterprise" | "iam" | "idc" => "Enterprise".into(),
        "apikey" | "api_key" => "ApiKey".into(),
        "" => match auth_method {
            "idc" => "BuilderId".into(),
            "api_key" => "ApiKey".into(),
            "imported" => "Imported".into(),
            _ => "Kiro".into(),
        },
        other => {
            let mut ch = other.chars();
            ch.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + ch.as_str())
        }
    }
}

// ---------------------------------------------------------------- token refresh & profile discovery

fn register_idc_client(sso_region: &str, start_url: &str, issuer_url: Option<&str>) -> Result<(String, String), TokenErr> {
    let url = format!("{}/client/register", oidc_base(sso_region));
    let issuer = issuer_url.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        if start_url.contains("view.awsapps.com/start") || start_url.is_empty() {
            IDC_ISSUER_URL
        } else {
            start_url
        }
    });
    let body = json!({
        "clientName": "kiro-oauth-client",
        "clientType": "public",
        "scopes": [
            "codewhisperer:completions",
            "codewhisperer:analysis",
            "codewhisperer:conversations"
        ],
        "grantTypes": ["urn:ietf:params:oauth:grant-type:device_code", "refresh_token"],
        "issuerUrl": issuer,
    });
    let mut res = common::agent(Some(Duration::from_secs(30)))
        .post(&url)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send(body.to_string())
        .map_err(|e| {
            let msg = format!("Kiro OIDC client registration failed: {e}");
            if common::is_network_error(&e) { TokenErr::Network(msg) } else { TokenErr::Later(msg) }
        })?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(TokenErr::Later(format!("Kiro OIDC registration returned {status}: {text}")));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| TokenErr::Later("Kiro OIDC registration was not JSON".into()))?;
    let cid = pick(&v, &["clientId", "client_id"]).to_string();
    let sec = pick(&v, &["clientSecret", "client_secret"]).to_string();
    if cid.is_empty() || sec.is_empty() {
        return Err(TokenErr::Later("Kiro OIDC registration missing credentials".into()));
    }
    Ok((cid, sec))
}

fn post_refresh_social(acc: &KiroAccount, custom_url: Option<&str>) -> Result<KiroAccount, TokenErr> {
    let region = if acc.region.is_empty() { API_KEY_REGION } else { &acc.region };
    let url = custom_url
        .map(String::from)
        .unwrap_or_else(|| format!("{}/refreshToken", social_auth_base(region)));
    let body = json!({ "refreshToken": acc.refresh_token });
    let mut res = common::agent(Some(Duration::from_secs(30)))
        .post(&url)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send(body.to_string())
        .map_err(|e| {
            let msg = format!("Kiro token refresh failed: {e}");
            if common::is_network_error(&e) { TokenErr::Network(msg) } else { TokenErr::Later(msg) }
        })?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let code = pick(&v, &["error", "__type", "message"]);
        let msg = format!("Kiro token refresh failed ({status}{}{code})", if code.is_empty() { "" } else { ": " });
        return Err(if matches!(status, 400 | 401 | 403) { TokenErr::SignIn(msg) } else { TokenErr::Later(msg) });
    }
    parse_refresh_response(acc, &text)
}

fn post_refresh_idc(acc: &KiroAccount, custom_url: Option<&str>) -> Result<KiroAccount, TokenErr> {
    let sso_region = if acc.sso_region.is_empty() {
        if acc.region.is_empty() { API_KEY_REGION } else { &acc.region }
    } else {
        &acc.sso_region
    };
    let send_idc = |cid: &str, csec: &str| {
        let url = custom_url
            .map(String::from)
            .unwrap_or_else(|| format!("{}/token", oidc_base(sso_region)));
        let body = json!({
            "grantType": "refresh_token",
            "clientId": cid,
            "clientSecret": csec,
            "refreshToken": acc.refresh_token,
        });
        let mut res = common::agent(Some(Duration::from_secs(30)))
            .post(&url)
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(body.to_string())
            .map_err(|e| {
                let msg = format!("Kiro OIDC refresh failed: {e}");
                if common::is_network_error(&e) { TokenErr::Network(msg) } else { TokenErr::Later(msg) }
            })?;
        let status = res.status().as_u16();
        let text = res.body_mut().read_to_string().unwrap_or_default();
        Ok::<(u16, String), TokenErr>((status, text))
    };

    let (mut cid, mut csec) = (acc.client_id.clone(), acc.client_secret.clone());
    if cid.is_empty() || csec.is_empty() {
        let (new_id, new_sec) = register_idc_client(sso_region, &acc.start_url, None)?;
        (cid, csec) = (new_id, new_sec);
    }
    let (mut status, mut text) = send_idc(&cid, &csec)?;
    // OmniRoute fix: if registered OIDC client credentials expired, re-register client and retry once.
    if matches!(status, 400 | 401 | 403) && custom_url.is_none() && (text.contains("InvalidClient") || text.contains("invalid_client")) {
        if let Ok((new_id, new_sec)) = register_idc_client(sso_region, &acc.start_url, None) {
            (cid, csec) = (new_id, new_sec);
            (status, text) = send_idc(&cid, &csec)?;
        }
    }
    if status != 200 {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let code = pick(&v, &["error", "__type", "message"]);
        let msg = format!("Kiro token refresh failed ({status}{}{code})", if code.is_empty() { "" } else { ": " });
        return Err(if matches!(status, 400 | 401 | 403) { TokenErr::SignIn(msg) } else { TokenErr::Later(msg) });
    }
    let mut updated = parse_refresh_response(acc, &text)?;
    updated.client_id = cid;
    updated.client_secret = csec;
    Ok(updated)
}

fn parse_refresh_response(base: &KiroAccount, text: &str) -> Result<KiroAccount, TokenErr> {
    let v: Value = serde_json::from_str(text).map_err(|_| TokenErr::Later("Kiro token refresh answered non-JSON".into()))?;
    let access = pick(&v, &["accessToken", "access_token"]);
    let life = v["expiresIn"].as_u64().or(v["expires_in"].as_u64()).unwrap_or(3600);
    if access.is_empty() || life == 0 {
        return Err(TokenErr::Later("Kiro token refresh returned no usable access token".into()));
    }
    let mut next = base.clone();
    next.access_token = access.to_string();
    next.expires_at = crate::now() + life;
    let new_refresh = pick(&v, &["refreshToken", "refresh_token"]);
    if !new_refresh.is_empty() {
        next.refresh_token = new_refresh.to_string();
    }
    let arn = pick(&v, &["profileArn", "profile_arn"]);
    if !arn.is_empty() {
        next.profile_arn = arn.to_string();
        let r = arn_region(arn);
        if !r.is_empty() {
            next.region = r.to_string();
        }
    }
    if next.email.is_empty() {
        next.email = extract_jwt_email(&next.access_token);
    }
    Ok(next)
}

/// Refreshes an account directly over HTTPS (social desktop endpoint or AWS SSO OIDC).
pub fn refresh_account(acc: &KiroAccount, custom_url: Option<&str>) -> Result<KiroAccount, TokenErr> {
    if acc.is_api_key() {
        return Ok(acc.clone());
    }
    if acc.refresh_token.trim().is_empty() {
        return Err(TokenErr::SignIn("Account has no refresh token; sign in again in Settings → Kiro.".into()));
    }
    let updated = if acc.auth_method == "idc" && !acc.client_id.is_empty() && !acc.client_secret.is_empty() {
        post_refresh_idc(acc, custom_url)?
    } else if acc.auth_method == "idc" {
        match post_refresh_idc(acc, custom_url) {
            Ok(a) => a,
            Err(e @ TokenErr::Network(_)) => return Err(e),
            Err(_) => post_refresh_social(acc, custom_url)?,
        }
    } else {
        post_refresh_social(acc, custom_url)?
    };
    let mut updated = updated;
    if updated.profile_arn.is_empty() && custom_url.is_none() {
        if let Some(arn) = discover_profile_arn(&updated.access_token, &updated.api_region()) {
            updated.profile_arn = arn;
        }
    }
    Ok(updated)
}

/// Discovers the first CodeWhisperer profile ARN when missing (matching OmniRoute & `probe_signin.py`).
pub fn discover_profile_arn(access_token: &str, region: &str) -> Option<String> {
    let region = if region.is_empty() { API_KEY_REGION } else { region };
    let urls = [
        host("management", region),
        #[cfg(not(test))]
        format!("https://codewhisperer.{region}.amazonaws.com"),
    ];
    for url in urls {
        let endpoint = if url.ends_with('/') { url } else { format!("{url}/") };
        let res = common::agent(Some(Duration::from_secs(15)))
            .post(&endpoint)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Content-Type", "application/x-amz-json-1.0")
            .header("X-Amz-Target", "AmazonCodeWhispererService.ListAvailableProfiles")
            .header("User-Agent", USER_AGENT)
            .send(json!({ "maxResults": 10 }).to_string());
        if let Ok(mut r) = res {
            if r.status().as_u16() == 200 {
                if let Ok(text) = r.body_mut().read_to_string() {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        if let Some(arn) = v["profiles"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(|p| p["arn"].as_str())
                            .filter(|s| !s.is_empty())
                        {
                            return Some(arn.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn enrich_account(acc: &mut KiroAccount) {
    if acc.is_api_key() {
        return;
    }
    if acc.profile_arn.is_empty() && !acc.access_token.is_empty() {
        if let Some(arn) = discover_profile_arn(&acc.access_token, &acc.api_region()) {
            acc.profile_arn = arn;
        }
    }
    if let Ok((plan, _)) = fetch_account_usage(acc) {
        if !plan.is_empty() {
            acc.plan = plan;
        }
    }
    if acc.id.is_empty() {
        acc.id = acc.stable_id();
    }
}

/// Best-effort write-back when a background token refresh rotates an account's access/refresh token.
fn persist_refreshed_account(acc: &KiroAccount) {
    if cfg!(test) {
        return;
    }
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _g = WRITE_LOCK.lock().unwrap();
    let path = crate::config_path();
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let Ok(mut root) = serde_json::from_str::<Value>(&text) else { return };
    let Some(providers) = root.get_mut("providers").and_then(Value::as_array_mut) else { return };
    let Some(kp) = providers.iter_mut().find(|p| p["kiro"] == true) else { return };
    let Some(list) = kp.get_mut("kiro_accounts").and_then(Value::as_array_mut) else { return };
    let mut changed = false;
    for item in list.iter_mut() {
        if let Ok(existing) = serde_json::from_value::<KiroAccount>(item.clone()) {
            if existing.matches(acc) {
                let mut merged = acc.clone();
                merged.disabled = existing.disabled;
                if let Ok(v) = serde_json::to_value(&merged) {
                    *item = v;
                    changed = true;
                }
                break;
            }
        }
    }
    if changed {
        if let Ok(out) = serde_json::to_string_pretty(&root) {
            let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
            if std::fs::write(&tmp, out).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

// ---------------------------------------------------------------- account pool

/// Thread-safe Kiro multi-account pool with self-refresh and cooldown tracking.
pub(crate) struct Pool {
    accounts: Mutex<Vec<KiroAccount>>,
    cooling: Mutex<HashMap<String, u64>>,
    next: AtomicUsize,
    refresh_lock: Mutex<()>,
    refresh_url: Option<String>,
}

impl Pool {
    pub(crate) fn new() -> Self {
        Self::from_accounts(Vec::new())
    }

    pub(crate) fn from_accounts(accounts: Vec<KiroAccount>) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            cooling: Mutex::new(HashMap::new()),
            next: AtomicUsize::new(0),
            refresh_lock: Mutex::new(()),
            refresh_url: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_refresh_url(&mut self, url: Option<String>) {
        self.refresh_url = url;
    }

    pub(crate) fn set_accounts(&self, next: &[KiroAccount]) {
        let mut cur = self.accounts.lock().unwrap();
        // Keep fresher tokens cached in memory for matching accounts that still use the same refresh token.
        let old = cur.clone();
        *cur = next
            .iter()
            .cloned()
            .map(|mut a| {
                if let Some(prev) = old.iter().find(|o| o.matches(&a) && o.expires_at > a.expires_at && o.refresh_token == a.refresh_token) {
                    a.access_token = prev.access_token.clone();
                    a.expires_at = prev.expires_at;
                    if a.profile_arn.is_empty() {
                        a.profile_arn = prev.profile_arn.clone();
                    }
                }
                a
            })
            .collect();
    }

    pub(crate) fn has_accounts(&self) -> bool {
        self.accounts.lock().unwrap().iter().any(|a| !a.disabled)
    }

    /// Snapshot ordered candidates starting from round-robin cursor, preferring un-cooled accounts first.
    pub(crate) fn candidates(&self, exclude: &[String]) -> (Vec<(usize, KiroAccount)>, Option<u64>) {
        let now = crate::now();
        let mut cooling = self.cooling.lock().unwrap();
        cooling.retain(|_, until| *until > now);
        let accounts = self.accounts.lock().unwrap();
        let enabled: Vec<(usize, KiroAccount)> = accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| !a.disabled && !exclude.contains(&a.stable_id()))
            .map(|(i, a)| (i, a.clone()))
            .collect();
        if enabled.is_empty() {
            return (Vec::new(), None);
        }
        let start = self.next.fetch_add(1, Ordering::Relaxed) % enabled.len();
        let rotated: Vec<_> = enabled[start..].iter().chain(enabled[..start].iter()).cloned().collect();
        let ready: Vec<_> = rotated.iter().filter(|(_, a)| !cooling.contains_key(&a.stable_id())).cloned().collect();
        if !ready.is_empty() {
            (ready, None)
        } else {
            let earliest = rotated
                .iter()
                .filter_map(|(_, a)| cooling.get(&a.stable_id()).copied())
                .filter(|&u| u > now)
                .map(|u| u - now)
                .min();
            (Vec::new(), earliest)
        }
    }

    pub(crate) fn mark_cooldown(&self, account_id: &str, secs: u64) {
        let until = crate::now() + secs.max(5);
        self.cooling.lock().unwrap().insert(account_id.to_string(), until);
    }

    /// Acquires fresh `Creds` for account at `idx` (or matching `stable_id`), refreshing over HTTPS if needed.
    pub(crate) fn creds_for(&self, account_id: &str, rejected: Option<&str>) -> Result<Creds, Failure> {
        let current = {
            let list = self.accounts.lock().unwrap();
            list.iter().find(|a| a.stable_id() == account_id).cloned()
        }
        .ok_or_else(|| common::fail(401, "Kiro account is no longer configured"))?;
        if current.fresh(rejected) {
            return Ok(current.creds());
        }
        let _g = self.refresh_lock.lock().unwrap();
        let latest = {
            let list = self.accounts.lock().unwrap();
            list.iter().find(|a| a.stable_id() == account_id).cloned()
        }
        .ok_or_else(|| common::fail(401, "Kiro account was removed"))?;
        if latest.fresh(rejected) {
            return Ok(latest.creds());
        }
        let refreshed = refresh_account(&latest, self.refresh_url.as_deref()).map_err(|e| e.failure())?;
        let creds = refreshed.creds();
        {
            let mut list = self.accounts.lock().unwrap();
            if let Some(slot) = list.iter_mut().find(|a| a.stable_id() == account_id || a.matches(&refreshed)) {
                *slot = refreshed.clone();
            }
        }
        persist_refreshed_account(&refreshed);
        Ok(creds)
    }
}

// ---------------------------------------------------------------- local auto-import & token import

/// Kiro CLI's SQLite path (read-only import candidate; `kiro-cli` itself is never invoked).
pub fn cli_db() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support")).unwrap_or_default();
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))).unwrap_or_default();
    base.join("kiro-cli").join("data.sqlite3")
}

/// Kiro IDE's SQLite path (`%APPDATA%\kiro\storage.db` on Windows).
pub fn ide_db() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support")).unwrap_or_default();
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))).unwrap_or_default();
    base.join("kiro").join("storage.db")
}

/// AWS SSO token cache dir (`~/.aws/sso/cache`).
pub fn sso_cache_dir() -> PathBuf {
    crate::usage::dirs_home().join(".aws").join("sso").join("cache")
}

/// Kiro IDE's globalStorage `profile.json`.
fn ide_profile_arn() -> Option<String> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        crate::usage::dirs_home().join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| crate::usage::dirs_home().join(".config"))
    };
    let path = base.join("Kiro").join("User").join("globalStorage").join("kiro.kiroagent").join("profile.json");
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let s = pick(&v, &["arn", "profileArn"]).trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Reads all available logins from a Kiro SQLite DB (`auth_kv` / `ItemTable` / `storage` + optional `state` table).
pub fn read_sqlite_accounts(path: &Path) -> Vec<KiroAccount> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let mut found = Vec::new();
    if !path.is_file() {
        return found;
    }
    let Ok(db) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return found;
    };
    let _ = db.busy_timeout(Duration::from_secs(2));

    let kv_all = |table: &str| -> Vec<(String, String)> {
        let sql = format!("SELECT key, value FROM {table}");
        let Ok(mut stmt) = db.prepare(&sql) else { return Vec::new() };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
            return Vec::new();
        };
        rows.flatten().collect()
    };

    let state_profile = db
        .query_row("SELECT value FROM state WHERE key = 'api.codewhisperer.profile'", [], |r| {
            r.get_ref(0).map(|v| String::from_utf8_lossy(v.as_bytes().unwrap_or(&[])).into_owned())
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|p| match serde_json::from_str::<Value>(&p) {
            Ok(v) if v["arn"].is_string() => Some(v["arn"].as_str().unwrap_or("").to_string()),
            Ok(Value::String(s)) => Some(s),
            _ => Some(p.trim().to_string()),
        })
        .filter(|s| !s.is_empty());

    let state_region = db
        .query_row("SELECT value FROM state WHERE key = 'auth.idc.region'", [], |r| {
            r.get_ref(0).map(|v| String::from_utf8_lossy(v.as_bytes().unwrap_or(&[])).into_owned())
        })
        .optional()
        .ok()
        .flatten()
        .map(|r| serde_json::from_str::<String>(&r).unwrap_or(r))
        .unwrap_or_default();

    let mut reg_map: HashMap<String, (String, String)> = HashMap::new();
    let mut entries = Vec::new();
    for table in ["auth_kv", "ItemTable", "storage"] {
        for (k, v) in kv_all(table) {
            if k.ends_with(":device-registration") || k.ends_with(":device_registration") {
                if let Ok(rv) = serde_json::from_str::<Value>(&v) {
                    let cid = pick(&rv, &["client_id", "clientId"]).to_string();
                    let sec = pick(&rv, &["client_secret", "clientSecret"]).to_string();
                    if !cid.is_empty() && !sec.is_empty() {
                        reg_map.insert(k, (cid, sec));
                    }
                }
            } else if k.ends_with(":token") || k.contains("kiro:auth:token") {
                entries.push((k, v));
            }
        }
    }

    for (key, raw) in entries {
        let Ok(t) = serde_json::from_str::<Value>(&raw) else { continue };
        let refresh = pick(&t, &["refresh_token", "refreshToken"]).to_string();
        let access = pick(&t, &["access_token", "accessToken"]).to_string();
        if refresh.is_empty() && access.is_empty() {
            continue;
        }
        let auth_method = if key.contains(":social:") || t["authMethod"] == "social" {
            "social"
        } else {
            "idc"
        }
        .to_string();
        let (cid, csec) = reg_map
            .get(&key.replace(":token", ":device-registration"))
            .or_else(|| reg_map.get(&key.replace(":token", ":device_registration")))
            .cloned()
            .unwrap_or_default();
        let mut arn = pick(&t, &["profile_arn", "profileArn"]).to_string();
        if arn.is_empty() {
            arn = state_profile.clone().unwrap_or_default();
        }
        let sso_region = {
            let r = pick(&t, &["region"]);
            if r.is_empty() { state_region.clone() } else { r.to_string() }
        };
        let region = {
            let r = arn_region(&arn);
            if !r.is_empty() { r.to_string() } else if !sso_region.is_empty() { sso_region.clone() } else { API_KEY_REGION.to_string() }
        };
        let email = {
            let e = pick(&t, &["email"]).to_string();
            if e.is_empty() { extract_jwt_email(&access) } else { e }
        };
        let provider = norm_provider(pick(&t, &["provider"]), &auth_method);
        let mut acc = KiroAccount {
            email,
            auth_method,
            provider,
            refresh_token: refresh,
            access_token: access,
            expires_at: expiry(&t),
            profile_arn: arn,
            region,
            sso_region,
            client_id: cid,
            client_secret: csec,
            start_url: pick(&t, &["startUrl", "start_url"]).to_string(),
            ..Default::default()
        };
        acc.id = acc.stable_id();
        if !found.iter().any(|existing: &KiroAccount| existing.matches(&acc)) {
            found.push(acc);
        }
    }
    found
}

/// Scans AWS SSO cache (`~/.aws/sso/cache/*.json`) for Kiro / CodeWhisperer tokens and pairs them with client registrations.
pub fn read_sso_cache_accounts(dir: &Path) -> Vec<KiroAccount> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return found };
    let mut jsons: Vec<(String, PathBuf, Value)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            if let Ok(txt) = std::fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    jsons.push((name, p, v));
                }
            }
        }
    }
    // Prioritize `kiro-auth-token.json` first.
    jsons.sort_by_key(|(name, ..)| name != "kiro-auth-token.json");

    // Collect client registrations keyed by stem (clientIdHash) and by clientId.
    let mut regs_by_hash: HashMap<String, (String, String)> = HashMap::new();
    let mut regs_by_id: HashMap<String, (String, String)> = HashMap::new();
    for (name, _, v) in &jsons {
        let cid = pick(v, &["clientId", "client_id"]).to_string();
        let csec = pick(v, &["clientSecret", "client_secret"]).to_string();
        if !cid.is_empty() && !csec.is_empty() && pick(v, &["refreshToken", "refresh_token"]).is_empty() {
            let stem = name.strip_suffix(".json").unwrap_or(name).to_string();
            regs_by_hash.insert(stem, (cid.clone(), csec.clone()));
            regs_by_id.insert(cid, (pick(v, &["clientId", "client_id"]).to_string(), csec));
        }
    }

    let fallback_profile = ide_profile_arn().unwrap_or_default();
    for (name, _, v) in &jsons {
        let rt = pick(v, &["refreshToken", "refresh_token"]).to_string();
        let at = pick(v, &["accessToken", "access_token"]).to_string();
        let is_kiro = name == "kiro-auth-token.json" || rt.starts_with("aorAAAAAG") || !pick(v, &["profileArn", "profile_arn"]).is_empty();
        if !is_kiro || (rt.is_empty() && at.is_empty()) {
            continue;
        }
        let mut cid = pick(v, &["clientId", "client_id"]).to_string();
        let mut csec = pick(v, &["clientSecret", "client_secret"]).to_string();
        if cid.is_empty() || csec.is_empty() {
            let hash = pick(v, &["clientIdHash", "client_id_hash"]);
            if let Some((rcid, rsec)) = regs_by_hash.get(hash) {
                cid = rcid.clone();
                csec = rsec.clone();
            } else if !cid.is_empty() {
                if let Some((rcid, rsec)) = regs_by_id.get(&cid) {
                    cid = rcid.clone();
                    csec = rsec.clone();
                }
            }
        }
        let raw_method = pick(v, &["authMethod", "auth_method"]);
        let auth_method = if raw_method.eq_ignore_ascii_case("social") {
            "social".to_string()
        } else if !cid.is_empty() && !csec.is_empty() {
            "idc".to_string()
        } else if rt.starts_with("aorAAAAAG") {
            "imported".to_string()
        } else {
            "social".to_string()
        };
        let mut arn = pick(v, &["profileArn", "profile_arn"]).to_string();
        if arn.is_empty() {
            arn = fallback_profile.clone();
        }
        let sso_region = pick(v, &["region", "ssoRegion"]).to_string();
        let region = {
            let r = arn_region(&arn);
            if !r.is_empty() { r.to_string() } else if !sso_region.is_empty() { sso_region.clone() } else { API_KEY_REGION.to_string() }
        };
        let email = {
            let e = pick(v, &["email"]).to_string();
            if e.is_empty() { extract_jwt_email(&at) } else { e }
        };
        let provider = norm_provider(pick(v, &["provider"]), &auth_method);
        let mut acc = KiroAccount {
            email,
            auth_method,
            provider,
            refresh_token: rt,
            access_token: at,
            expires_at: expiry(v),
            profile_arn: arn,
            region,
            sso_region,
            client_id: cid,
            client_secret: csec,
            start_url: pick(v, &["startUrl", "start_url"]).to_string(),
            ..Default::default()
        };
        acc.id = acc.stable_id();
        if !found.iter().any(|existing: &KiroAccount| existing.matches(&acc)) {
            found.push(acc);
        }
    }
    found
}

/// Collects locally stored Kiro accounts across Kiro IDE DB, Kiro CLI DB, and `~/.aws/sso/cache` without network calls.
pub fn auto_import_offline() -> Vec<KiroAccount> {
    let mut out = Vec::new();
    let mut push_unique = |list: Vec<KiroAccount>| {
        for acc in list {
            if !out.iter().any(|e: &KiroAccount| e.matches(&acc)) {
                out.push(acc);
            }
        }
    };
    push_unique(read_sqlite_accounts(&ide_db()));
    push_unique(read_sqlite_accounts(&cli_db()));
    push_unique(read_sso_cache_accounts(&sso_cache_dir()));
    out
}

/// Scans local Kiro IDE / CLI / AWS SSO stores, validates/refreshes tokens over HTTPS, discovers emails & plans, and returns all usable accounts.
pub fn auto_import_accounts() -> Result<Vec<KiroAccount>, String> {
    let raw = auto_import_offline();
    if raw.is_empty() {
        return Err("No local Kiro logins found in Kiro IDE, Kiro CLI DB, or ~/.aws/sso/cache.".into());
    }
    let mut valid = Vec::new();
    let mut errs = Vec::new();
    for mut acc in raw {
        if !acc.fresh(None) && !acc.refresh_token.is_empty() {
            match refresh_account(&acc, None) {
                Ok(refreshed) => acc = refreshed,
                Err(e) => {
                    errs.push(e.failure().message);
                    continue;
                }
            }
        }
        enrich_account(&mut acc);
        if !valid.iter().any(|e: &KiroAccount| e.matches(&acc)) {
            valid.push(acc);
        }
    }
    if valid.is_empty() {
        return Err(errs.into_iter().next().unwrap_or_else(|| "Found local Kiro tokens, but none could be refreshed.".into()));
    }
    Ok(valid)
}

/// Imports a pasted refresh token (`aorAAAAAG...`), JSON credential object, or API key (`ksk_...`).
pub fn import_token_or_key(raw: &str) -> Result<KiroAccount, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Paste a Kiro refresh token, JSON object, or API key (ksk_…).".into());
    }
    if raw.starts_with("ksk_") {
        return Ok(KiroAccount {
            id: format!("apikey:{}", hex(&crate::providers::chatgpt::sha256(raw.as_bytes()))[..12].to_string()),
            auth_method: "api_key".into(),
            provider: "ApiKey".into(),
            refresh_token: raw.to_string(),
            region: API_KEY_REGION.into(),
            ..Default::default()
        });
    }
    let mut acc = if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("Invalid JSON: {e}"))?;
        let rt = pick(&v, &["refreshToken", "refresh_token"]).to_string();
        if rt.is_empty() {
            return Err("JSON object does not contain `refreshToken`.".into());
        }
        let cid = pick(&v, &["clientId", "client_id"]).to_string();
        let csec = pick(&v, &["clientSecret", "client_secret"]).to_string();
        let auth_method = if !cid.is_empty() && !csec.is_empty() {
            "idc"
        } else if pick(&v, &["authMethod", "auth_method"]).eq_ignore_ascii_case("social") {
            "social"
        } else {
            "imported"
        }
        .to_string();
        let arn = pick(&v, &["profileArn", "profile_arn"]).to_string();
        let region = {
            let r = arn_region(&arn);
            if !r.is_empty() { r.to_string() } else { pick(&v, &["region"]).to_string() }
        };
        KiroAccount {
            email: pick(&v, &["email"]).to_string(),
            label: pick(&v, &["label"]).to_string(),
            auth_method,
            provider: norm_provider(pick(&v, &["provider"]), "imported"),
            refresh_token: rt,
            access_token: pick(&v, &["accessToken", "access_token"]).to_string(),
            expires_at: expiry(&v),
            profile_arn: arn,
            region: if region.is_empty() { API_KEY_REGION.into() } else { region },
            sso_region: pick(&v, &["ssoRegion", "sso_region", "region"]).to_string(),
            client_id: cid,
            client_secret: csec,
            start_url: pick(&v, &["startUrl", "start_url"]).to_string(),
            ..Default::default()
        }
    } else {
        // Raw refresh token (e.g. `aorAAAAAG...`): check AWS SSO cache for any matching client creds too.
        let mut seed = KiroAccount {
            auth_method: "imported".into(),
            provider: "Imported".into(),
            refresh_token: raw.to_string(),
            region: API_KEY_REGION.into(),
            ..Default::default()
        };
        for cached in read_sso_cache_accounts(&sso_cache_dir()) {
            if cached.refresh_token == raw {
                seed = cached;
                break;
            }
        }
        seed
    };

    if !acc.fresh(None) {
        acc = refresh_account(&acc, None).map_err(|e| e.failure().message)?;
    }
    enrich_account(&mut acc);
    Ok(acc)
}

/// One-time migration for upgraded configs before `kiro_accounts` existed.
pub fn migrate_legacy_provider(pr: &mut crate::providers::Provider) {
    if !pr.key.trim().is_empty() && !pr.kiro_accounts.iter().any(|a| a.refresh_token.trim() == pr.key.trim()) {
        if let Ok(acc) = import_token_or_key(pr.key.trim()) {
            pr.kiro_accounts.push(acc);
        }
    }
    if pr.kiro_accounts.is_empty() && !cfg!(test) {
        pr.kiro_accounts = auto_import_offline();
    }
}

// ---------------------------------------------------------------- browser sign-in flows

/// Direct Google or GitHub sign-in via Kiro desktop device flow (`https://prod.us-east-1.auth.desktop.kiro.dev/oauth/device/authorization`).
pub fn start_social_login(ctx: &eframe::egui::Context, provider: &str) -> Result<LoginJob<KiroAccount>, String> {
    let url = format!("{}/oauth/device/authorization", social_auth_base("us-east-1"));
    let body = json!({ "clientId": "kiro-cli", "loginProvider": provider });
    let mut res = common::agent(Some(Duration::from_secs(20)))
        .post(&url)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send(body.to_string())
        .map_err(|e| format!("Kiro {provider} login start failed: {e}"))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(format!("Kiro {provider} login start returned {status}: {text}"));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| "Kiro login start answered non-JSON".to_string())?;
    let device_code = pick(&v, &["deviceCode", "device_code"]).to_string();
    let verify_url = pick(&v, &["verificationUriComplete", "verification_uri_complete", "verificationUri", "verification_uri"]).to_string();
    if device_code.is_empty() || verify_url.is_empty() {
        return Err("Kiro login start response missed deviceCode or verificationUri".into());
    }
    let expires_ms = v["expiresInMilliseconds"].as_u64().or_else(|| v["expiresIn"].as_u64().map(|s| s * 1000)).unwrap_or(300_000);
    let interval_ms = v["intervalInMilliseconds"].as_u64().or_else(|| v["interval"].as_u64().map(|s| s * 1000)).unwrap_or(5_000);

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let cancel2 = cancel.clone();
    let ctx = ctx.clone();
    let prov = provider.to_string();
    std::thread::spawn(move || {
        let res = poll_social(&device_code, &prov, expires_ms, interval_ms, &cancel2);
        let _ = tx.send(res);
        ctx.request_repaint();
    });
    Ok(LoginJob { url: verify_url, cancel, rx })
}

fn poll_social(device_code: &str, provider: &str, expires_ms: u64, mut interval_ms: u64, cancel: &AtomicBool) -> Result<KiroAccount, String> {
    let poll_url = format!("{}/oauth/device/poll", social_auth_base("us-east-1"));
    let deadline = std::time::Instant::now() + Duration::from_millis(expires_ms);
    let agent = common::agent(Some(Duration::from_secs(20)));
    while std::time::Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled.".into());
        }
        std::thread::sleep(Duration::from_millis(interval_ms.clamp(2000, 15_000)));
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled.".into());
        }
        let Ok(mut res) = agent
            .post(&poll_url)
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(json!({ "clientId": "kiro-cli", "deviceCode": device_code }).to_string())
        else {
            continue;
        };
        let status = res.status().as_u16();
        let text = res.body_mut().read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let access = pick(&v, &["accessToken", "access_token"]).to_string();
        let refresh = pick(&v, &["refreshToken", "refresh_token"]).to_string();
        if status == 200 && !access.is_empty() && !refresh.is_empty() {
            let arn = pick(&v, &["profileArn", "profile_arn"]).to_string();
            let life = v["expiresIn"].as_u64().or_else(|| v["expiresInMilliseconds"].as_u64().map(|ms| ms / 1000)).unwrap_or(3600);
            let region = {
                let r = arn_region(&arn);
                if r.is_empty() { API_KEY_REGION.to_string() } else { r.to_string() }
            };
            let mut acc = KiroAccount {
                email: extract_jwt_email(&access),
                auth_method: "social".into(),
                provider: norm_provider(pick(&v, &["identityProvider"]).is_empty().then_some(provider).unwrap_or(pick(&v, &["identityProvider"])), "social"),
                refresh_token: refresh,
                access_token: access,
                expires_at: crate::now() + life,
                profile_arn: arn,
                region,
                ..Default::default()
            };
            enrich_account(&mut acc);
            return Ok(acc);
        }
        let state = pick(&v, &["status", "error"]);
        match state {
            "authorization_pending" | "" if status == 200 => continue,
            "slow_down" => interval_ms = (interval_ms + 5000).min(20_000),
            "expired_token" => return Err("Login session timed out; try signing in again.".into()),
            "access_denied" => return Err("Sign-in was denied in browser.".into()),
            other if !other.is_empty() => return Err(format!("Kiro login failed: {other}")),
            _ if status >= 400 => return Err(format!("Kiro login poll returned {status}: {text}")),
            _ => {}
        }
    }
    Err("Kiro login timed out waiting for browser authorization.".into())
}

/// Direct AWS Builder ID (or IAM Identity Center) sign-in via AWS SSO OIDC device flow.
pub fn start_builder_id_login(ctx: &eframe::egui::Context, sso_region: &str, start_url: &str) -> Result<LoginJob<KiroAccount>, String> {
    let sso_region = if sso_region.trim().is_empty() { API_KEY_REGION } else { sso_region.trim() };
    let start_url = if start_url.trim().is_empty() { BUILDER_ID_START_URL } else { start_url.trim() };
    let (cid, csec) = register_idc_client(sso_region, start_url, None).map_err(|e| e.failure().message)?;
    let url = format!("{}/device_authorization", oidc_base(sso_region));
    let mut res = common::agent(Some(Duration::from_secs(20)))
        .post(&url)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .send(json!({ "clientId": cid, "clientSecret": csec, "startUrl": start_url }).to_string())
        .map_err(|e| format!("AWS Builder ID login failed: {e}"))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(format!("AWS Builder ID device authorization returned {status}: {text}"));
    }
    let v: Value = serde_json::from_str(&text).map_err(|_| "AWS Builder ID answered non-JSON".to_string())?;
    let device_code = pick(&v, &["deviceCode", "device_code"]).to_string();
    let verify_url = pick(&v, &["verificationUriComplete", "verificationUri"]).to_string();
    let expires = v["expiresIn"].as_u64().unwrap_or(600);
    let interval = v["interval"].as_u64().unwrap_or(5);
    if device_code.is_empty() || verify_url.is_empty() {
        return Err("AWS Builder ID response missed deviceCode or verificationUriComplete".into());
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let cancel2 = cancel.clone();
    let ctx = ctx.clone();
    let (reg_clone, start_clone) = (sso_region.to_string(), start_url.to_string());
    std::thread::spawn(move || {
        let res = poll_builder_id(&reg_clone, &start_clone, &cid, &csec, &device_code, expires, interval, &cancel2);
        let _ = tx.send(res);
        ctx.request_repaint();
    });
    Ok(LoginJob { url: verify_url, cancel, rx })
}

#[allow(clippy::too_many_arguments)]
fn poll_builder_id(sso_region: &str, start_url: &str, cid: &str, csec: &str, device_code: &str, expires: u64, mut interval: u64, cancel: &AtomicBool) -> Result<KiroAccount, String> {
    let token_url = format!("{}/token", oidc_base(sso_region));
    let deadline = std::time::Instant::now() + Duration::from_secs(expires);
    let agent = common::agent(Some(Duration::from_secs(20)));
    while std::time::Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled.".into());
        }
        std::thread::sleep(Duration::from_secs(interval.clamp(2, 15)));
        if cancel.load(Ordering::Relaxed) {
            return Err("Sign-in cancelled.".into());
        }
        let Ok(mut res) = agent
            .post(&token_url)
            .header("Content-Type", "application/json")
            .header("User-Agent", USER_AGENT)
            .send(json!({
                "clientId": cid,
                "clientSecret": csec,
                "grantType": "urn:ietf:params:oauth:grant-type:device_code",
                "deviceCode": device_code,
            }).to_string())
        else {
            continue;
        };
        let status = res.status().as_u16();
        let text = res.body_mut().read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        if status == 200 {
            let access = pick(&v, &["accessToken", "access_token"]).to_string();
            let refresh = pick(&v, &["refreshToken", "refresh_token"]).to_string();
            if access.is_empty() || refresh.is_empty() {
                return Err("AWS Builder ID token response missing tokens".into());
            }
            let life = v["expiresIn"].as_u64().unwrap_or(3600);
            let mut acc = KiroAccount {
                email: extract_jwt_email(&access),
                auth_method: "idc".into(),
                provider: if start_url == BUILDER_ID_START_URL { "BuilderId".into() } else { "Enterprise".into() },
                refresh_token: refresh,
                access_token: access,
                expires_at: crate::now() + life,
                region: sso_region.to_string(),
                sso_region: sso_region.to_string(),
                client_id: cid.to_string(),
                client_secret: csec.to_string(),
                start_url: start_url.to_string(),
                ..Default::default()
            };
            enrich_account(&mut acc);
            return Ok(acc);
        }
        match pick(&v, &["error"]) {
            "authorization_pending" => continue,
            "slow_down" => interval = (interval + 5).min(20),
            "expired_token" => return Err("AWS Builder ID login timed out.".into()),
            "access_denied" => return Err("AWS Builder ID login was denied.".into()),
            other if !other.is_empty() => return Err(format!("AWS Builder ID error: {other}")),
            _ => return Err(format!("AWS Builder ID poll returned {status}: {text}")),
        }
    }
    Err("AWS Builder ID login timed out waiting for browser authorization.".into())
}

// ---------------------------------------------------------------- endpoints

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

fn control(c: &Creds, target: &str, mut body: Value) -> Result<Value, String> {
    if !c.api_key && !c.profile_arn.is_empty() {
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
            401 | 403 => "Kiro refused the token; sign in or refresh the account in Settings → Kiro.".to_string(),
            _ => format!("Kiro answered {status}{}{code}", if code.is_empty() { "" } else { ": " }),
        });
    }
    Ok(v)
}

pub fn list_models_for_creds(c: &Creds) -> Result<Vec<KiroModel>, String> {
    if c.api_key {
        return Ok(KNOWN_IDS.iter().map(|id| KiroModel { id: id.to_string(), name: id.to_string(), ..Default::default() }).collect());
    }
    let models = parse_models(&control(c, "AmazonCodeWhispererService.ListAvailableModels", json!({ "origin": "KIRO_CLI" }))?);
    if models.is_empty() {
        return Err("Kiro listed no models for this account.".into());
    }
    Ok(models)
}

/// Fetches models across enabled Kiro accounts (first successful one wins), falling back to an API key or offline import.
pub fn list_models_from_provider(accounts: &[KiroAccount], fallback_key: &str) -> Result<Vec<KiroModel>, String> {
    let mut errs = Vec::new();
    for acc in accounts.iter().filter(|a| !a.disabled) {
        let mut cur = acc.clone();
        if !cur.fresh(None) {
            match refresh_account(&cur, None) {
                Ok(n) => cur = n,
                Err(e) => {
                    errs.push(e.failure().message);
                    continue;
                }
            }
        }
        match list_models_for_creds(&cur.creds()) {
            Ok(m) => return Ok(m),
            Err(e) => errs.push(e),
        }
    }
    if !fallback_key.trim().is_empty() {
        let c = Creds { token: fallback_key.trim().into(), region: API_KEY_REGION.into(), profile_arn: String::new(), api_key: true };
        return list_models_for_creds(&c);
    }
    Err(errs.into_iter().next().unwrap_or_else(|| "No enabled Kiro accounts. Sign in or import an account in Settings → Kiro.".into()))
}

#[cfg(test)]
pub fn list_models(key: &str) -> Result<Vec<KiroModel>, String> {
    list_models_from_provider(&auto_import_offline(), key)
}

// ---------------------------------------------------------------- credits

fn plan_title(s: &str) -> String {
    s.split_whitespace().map(|w| {
        let w = w.to_lowercase();
        let mut c = w.chars();
        c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str())
    }).collect::<Vec<_>>().join(" ")
}

pub fn enhance_bonus_name(raw: &str) -> String {
    let clean = raw.strip_prefix("Bonus · ")
        .or_else(|| raw.strip_prefix("Bonus • "))
        .or_else(|| raw.strip_prefix("Bonus . "))
        .or_else(|| raw.strip_prefix("Bonus."))
        .unwrap_or(raw);
    clean.split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn bonus_plan(credits: f64) -> &'static str {
    match credits.round() as i64 {
        0..=499 => "Free*",
        500..=1999 => "Pro*",
        2000..=3999 => "Pro+*",
        4000..=6999 => "Pro Max*",
        _ => "Power*",
    }
}

pub fn parse_usage(v: &Value) -> (String, Vec<crate::usage::Bar>) {
    let mut bars = Vec::new();
    let mut bar = |label: String, used: f64, limit: f64, resets: f64, expires: bool| {
        if limit > 0.0 {
            bars.push(crate::usage::Bar {
                label,
                used: (used / limit * 100.0).clamp(0.0, 100.0),
                resets: resets.max(0.0) as u64,
                window: 30 * 86_400,
                part: format!("{}/{} credits", trim_num(used), trim_num(limit)),
                expires,
                ..Default::default()
            });
        }
    };
    let active = |s: &Value| s.as_str().is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
    let mut bonus_credits = 0.0;
    let mut has_bonus = false;
    for b in v["usageBreakdownList"].as_array().into_iter().flatten() {
        let reset = b["nextDateReset"].as_f64().or(v["nextDateReset"].as_f64()).unwrap_or(0.0);
        let num = |o: &Value, k: &str| o[format!("{k}WithPrecision")].as_f64().or(o[k].as_f64()).unwrap_or(0.0);
        bar("Monthly:".into(), num(b, "currentUsage"), num(b, "usageLimit"), reset, false);
        let trial = &b["freeTrialInfo"];
        if trial.is_object() && active(&trial["freeTrialStatus"]) {
            bar("Free trial".into(), num(trial, "currentUsage"), num(trial, "usageLimit"), trial["freeTrialExpiry"].as_f64().unwrap_or(0.0), true);
        }
        for bonus in b["bonuses"].as_array().into_iter().flatten().filter(|x| active(&x["status"])) {
            has_bonus = true;
            let limit = bonus["usageLimit"].as_f64().unwrap_or(0.0);
            bonus_credits += limit;
            let raw_name = bonus["displayName"].as_str().unwrap_or("bonus");
            let name = enhance_bonus_name(raw_name);
            bar(name, bonus["currentUsage"].as_f64().unwrap_or(0.0), limit, bonus["expiresAt"].as_f64().unwrap_or(0.0), true);
        }
    }
    let plan = if has_bonus {
        bonus_plan(bonus_credits).to_string()
    } else {
        plan_title(v["subscriptionInfo"]["subscriptionTitle"].as_str().unwrap_or(""))
    };
    (plan, bars)
}

fn trim_num(n: f64) -> String {
    if (n - n.round()).abs() < 0.05 { format!("{}", n.round() as i64) } else { format!("{n:.1}") }
}

/// Fetches plan, credit bars, and email (from `userInfo.email` when missing) for `acc`.
pub fn fetch_account_usage(acc: &mut KiroAccount) -> Result<(String, Vec<crate::usage::Bar>), String> {
    if acc.is_api_key() {
        return Ok(("API key".into(), Vec::new()));
    }
    if !acc.fresh(None) {
        *acc = refresh_account(acc, None).map_err(|e| e.failure().message)?;
        persist_refreshed_account(acc);
    }
    let c = acc.creds();
    let v = control(&c, "AmazonCodeWhispererService.GetUsageLimits", json!({ "origin": "KIRO_CLI", "resourceType": "AGENTIC_REQUEST", "isEmailRequired": true }))?;
    if acc.email.is_empty() {
        if let Some(email) = v["userInfo"]["email"].as_str().filter(|s| !s.is_empty()) {
            acc.email = email.to_string();
        }
    }
    let (plan, bars) = parse_usage(&v);
    if !plan.is_empty() {
        acc.plan = plan.clone();
    }
    Ok((plan, bars))
}

#[cfg(test)]
pub fn fetch_usage(key: &str) -> Result<(String, Vec<crate::usage::Bar>), String> {
    if !key.trim().is_empty() {
        return Ok(("API key".into(), Vec::new()));
    }
    let mut acc = auto_import_offline().into_iter().next().ok_or("No Kiro account found locally.")?;
    fetch_account_usage(&mut acc)
}

pub(crate) fn credits_back() -> Option<u64> {
    let now = crate::now();
    crate::usage::load_usage().kiro.bars.iter().filter(|b| b.out() && b.resets > now).map(|b| b.resets - now).min()
}

// ---------------------------------------------------------------- web search

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hit {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
    pub(crate) published: Option<u64>,
}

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

pub(crate) fn web_search(c: &Creds, query: &str) -> Result<Vec<Hit>, Failure> {
    let id = format!("web_search_{}", common::random_hex(8));
    let mut body = json!({ "id": id, "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "web_search", "arguments": { "query": query } } });
    if !c.api_key && !c.profile_arn.is_empty() {
        body["profileArn"] = json!(c.profile_arn);
    }
    let mut req = common::agent(Some(Duration::from_secs(60))).post(format!("{}/mcp", host("runtime", &c.region)));
    for (k, v) in headers(c, "") {
        if k != "X-Amz-Target" && k != "Content-Type" {
            req = req.header(k, v);
        }
    }
    let mut res = req.header("Content-Type", "application/json").send(body.to_string()).map_err(|e| common::transport_fail(format!("Kiro web search: {e}"), &e))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(Failure { status, message: format!("Kiro web search answered {status}"), retry_after: None, network: false, model_stop: false });
    }
    parse_hits(&serde_json::from_str(&text).unwrap_or_default()).map_err(|m| Failure { status: 502, message: m, retry_after: None, network: false, model_stop: false })
}

// ---------------------------------------------------------------- settings page

/// Settings → Kiro: multi-account management (Google/GitHub/Builder ID browser sign-in, auto-import, token/key import),
/// per-account enable switches & usage bars, and model catalog.
pub(crate) fn page(ed: &mut crate::settings::providers::ProvidersEditor, ui: &mut eframe::egui::Ui, cfg: &mut crate::Config, feed: &crate::usage::Feed) {
    use crate::settings::{group, providers::{badge, count, field, head, login_menu, name, note, reload, row, trash}};
    use eframe::egui::{self, Layout, RichText, TextEdit};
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
        g.setting_w(ui, "Credit display", "Show as used / total credits instead of percentage.", 240.0, |ui| {
            ui.push_id("kiro-credit-format", |ui| crate::usage::segmented_lg(ui, &mut cfg.kiro_credits_amount, &[(false, "%"), (true, "Credits")]));
        });
    });

    // Account sign-in & import bar
    let acc_count = pr.kiro_accounts.len();
    row(ui, |ui, _| {
        let busy = ed.kiro_login.is_some() || ed.kiro_auto_rx.is_some() || ed.kiro_import_rx.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            if let Some(action) = login_menu(ui, "Builder ID", "Sign in with Builder ID.") {
                match start_builder_id_login(ui.ctx(), API_KEY_REGION, BUILDER_ID_START_URL) {
                    Ok(job) => {
                        action.dispatch(ui, &job.url);
                        (ed.kiro_login, ed.kiro_err) = (Some(job), String::new());
                    }
                    Err(e) => ed.kiro_err = e,
                }
            }
            if let Some(action) = login_menu(ui, "GitHub", "Sign in with GitHub.") {
                match start_social_login(ui.ctx(), "Github") {
                    Ok(job) => {
                        action.dispatch(ui, &job.url);
                        (ed.kiro_login, ed.kiro_err) = (Some(job), String::new());
                    }
                    Err(e) => ed.kiro_err = e,
                }
            }
            if let Some(action) = login_menu(ui, "Google", "Sign in with Google.") {
                match start_social_login(ui.ctx(), "Google") {
                    Ok(job) => {
                        action.dispatch(ui, &job.url);
                        (ed.kiro_login, ed.kiro_err) = (Some(job), String::new());
                    }
                    Err(e) => ed.kiro_err = e,
                }
            }
            if crate::settings::button(ui, if ed.kiro_auto_rx.is_some() { "Importing…" } else { "Auto-import" })
                .on_hover_text("Scan Kiro IDE, Kiro CLI SQLite, and ~/.aws/sso/cache without needing kiro-cli")
                .clicked()
            {
                ed.start_kiro_auto_import(ui.ctx());
            }
        });
        count(ui, "Accounts", acc_count);
    });

    if let Some(job) = &ed.kiro_login {
        job.show(ui);
    }
    if !ed.kiro_err.is_empty() {
        note(ui, &ed.kiro_err, p.danger);
    }

    // Paste refresh token (`aorAAAAAG...`), JSON, or `ksk_...` API key
    group(ui, |ui, g| {
        g.item(ui, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_add = ed.kiro_import_rx.is_none() && !ed.kiro_import.trim().is_empty();
                    let label = if ed.kiro_import_rx.is_some() { "Adding…" } else { "Import" };
                    if ui.add_enabled_ui(can_add, |ui| crate::settings::button(ui, label)).inner.clicked() {
                        ed.start_kiro_import(ui.ctx());
                    }
                    ui.add(
                        TextEdit::singleline(&mut ed.kiro_import).margin(crate::INPUT_PADDING)
                            .hint_text("Paste refresh token (aorAAAAAG…), JSON, or ksk_… API key")
                            .desired_width(ui.available_width()),
                    );
                });
            });
        });
    });

    // Connected accounts list
    let pr = &mut cfg.providers[i];
    let mut remove = None;
    if !pr.kiro_accounts.is_empty() {
        group(ui, |ui, g| {
            for (n, acc) in pr.kiro_accounts.iter_mut().enumerate() {
                let id = acc.stable_id();
                g.item(ui, |ui| {
                    row(ui, |ui, hot| {
                        let mut on = !acc.disabled;
                        if crate::switch(ui, &mut on, "").on_hover_text("Off: the proxy skips this account.").changed() {
                            acc.disabled = !on;
                        }
                        if trash(ui, hot, "Remove this account") {
                            remove = Some(n);
                        }
                        if reload(ui, hot, ed.kiro_checks.contains_key(&id), "Refresh token and check credits for this account") {
                            ed.check_kiro_account(ui.ctx(), acc.clone());
                        }
                        ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.label(RichText::new(acc.alias()).size(ty::DETAIL).color(if on { p.fg } else { p.muted }))
                                .on_hover_text(acc.display_name());
                            badge(ui, acc.provider_badge(), on);
                            if !acc.plan.is_empty() {
                                badge(ui, &acc.plan, on);
                            } else if let Some(src) = feed.usage.kiro_accounts.get(&id) {
                                let eff = crate::usage::kiro_effective_plan(&src.plan, &src.bars);
                                if !eff.is_empty() {
                                    badge(ui, eff.as_ref(), on);
                                }
                            }
                        });
                    });
                    if !acc.is_api_key() {
                        if let Some(src) = feed.usage.kiro_accounts.get(&id) {
                            crate::usage::account_limits(ui, &src.bars, &src.error, acc.disabled);
                        } else if let Some(msg) = ed.kiro_check_errs.get(&id) {
                            note(ui, msg, p.danger);
                        }
                    }
                });
            }
        });
    } else if pr.key.trim().is_empty() {
        note(ui, "No Kiro accounts yet. Sign in with Google, GitHub, AWS Builder ID, click Auto-import, or paste a token above.", p.subtle);
    }

    if let Some(idx) = remove {
        pr.kiro_accounts.remove(idx);
    }

    // Optional legacy fallback API key field (collapsible note if present)
    if !pr.key.trim().is_empty() {
        group(ui, |ui, g| {
            g.item(ui, |ui| {
                field(ui, "Legacy API key", &mut pr.key, egui::Id::new("ccat-kiro-legacy-key"), true, "optional fallback ksk_…");
            });
        });
    }

    let n = crate::model_count(pr);
    row(ui, |ui, _| {
        ed.fetch_btn(ui, pr);
        count(ui, "Models", n);
    });
    if let Some(e) = ed.fetch_errs.get(&pr.name) {
        note(ui, e, p.danger);
    } else if pr.models.is_empty() && pr.custom.is_empty() {
        note(ui, "Click Fetch (↻) to list the models your Kiro accounts offer.", p.subtle);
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

    fn fake_server(answers: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Value>>>) {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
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
    fn imports_from_sqlite_and_aws_sso_cache_without_kiro_cli() {
        let d = scratch("imports");
        let exp = crate::now() + 3600;
        let db = fake_db(&d, &json!({
            "access_token": "AT_SQL",
            "refresh_token": "aorAAAAAG_sql",
            "expires_at": exp,
            "provider": "google",
            "email": "sql@example.com"
        }), Some(r#"{"arn":"arn:aws:codewhisperer:eu-central-1:111122223333:profile/ABC"}"#));
        let sql_accs = read_sqlite_accounts(&db);
        assert_eq!(sql_accs.len(), 1);
        assert_eq!((sql_accs[0].email.as_str(), sql_accs[0].provider.as_str(), sql_accs[0].region.as_str()), ("sql@example.com", "Google", "eu-central-1"));

        let sso = d.join("sso_cache");
        std::fs::create_dir_all(&sso).unwrap();
        std::fs::write(sso.join("hash123.json"), json!({ "clientId": "CID", "clientSecret": "CSEC" }).to_string()).unwrap();
        std::fs::write(sso.join("kiro-auth-token.json"), json!({
            "accessToken": "AT_SSO",
            "refreshToken": "aorAAAAAG_sso",
            "expiresAt": exp,
            "clientIdHash": "hash123",
            "region": "us-east-1",
            "provider": "BuilderId"
        }).to_string()).unwrap();
        let sso_accs = read_sso_cache_accounts(&sso);
        assert_eq!(sso_accs.len(), 1);
        assert_eq!((sso_accs[0].auth_method.as_str(), sso_accs[0].client_id.as_str(), sso_accs[0].client_secret.as_str()), ("idc", "CID", "CSEC"));

        let key_acc = import_token_or_key("ksk_test_1234").unwrap();
        assert!(key_acc.is_api_key());
        assert_eq!(key_acc.creds().token, "ksk_test_1234");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pool_refreshes_expired_account_and_rotates_on_cooldown() {
        let mut a1 = KiroAccount {
            id: "a1".into(),
            email: "one@example.com".into(),
            auth_method: "social".into(),
            provider: "Google".into(),
            refresh_token: "RT1".into(),
            access_token: "OLD".into(),
            expires_at: crate::now().saturating_sub(10),
            region: "us-east-1".into(),
            profile_arn: "arn:aws:codewhisperer:us-east-1:1:profile/P1".into(),
            ..Default::default()
        };
        let a2 = KiroAccount {
            id: "a2".into(),
            email: "two@example.com".into(),
            auth_method: "social".into(),
            provider: "Github".into(),
            refresh_token: "RT2".into(),
            access_token: "AT2".into(),
            expires_at: crate::now() + 3600,
            region: "us-east-1".into(),
            profile_arn: "arn:aws:codewhisperer:us-east-1:1:profile/P2".into(),
            ..Default::default()
        };
        let (url, seen) = fake_server(vec![(200, json!({ "accessToken": "NEW1", "refreshToken": "RT1_NEW", "expiresIn": 3600 }).to_string())]);
        let mut pool = Pool::from_accounts(vec![a1.clone(), a2]);
        pool.set_refresh_url(Some(url));
        a1.disabled = false;
        let c1 = pool.creds_for(&a1.stable_id(), None).unwrap();
        assert_eq!(c1.token, "NEW1");
        assert_eq!(seen.lock().unwrap()[0], json!({ "refreshToken": "RT1" }));

        pool.mark_cooldown(&a1.stable_id(), 120);
        let (cands, _) = pool.candidates(&[]);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].1.email, "two@example.com");
    }

    #[test]
    fn the_catalog_becomes_models_and_excludes_disabled() {
        let v = json!({ "models": [
            { "modelId": "auto", "modelName": "auto", "tokenLimits": { "maxInputTokens": 1000000 } },
            { "modelId": "gemini-4-argon-disabled", "modelName": "Disabled" },
            { "modelId": "claude-sonnet-4.6", "tokenLimits": { "maxInputTokens": 1000000, "maxOutputTokens": 64000 },
              "additionalModelRequestFieldsSchema": { "type": "object", "properties": {
                "thinking": { "type": "object", "properties": { "type": { "type": "string", "enum": ["adaptive", "disabled"] } } },
                "output_config": { "type": "object", "properties": { "effort": { "type": "string", "enum": ["low", "medium", "high", "max"], "default": "high" } } },
                "max_tokens": { "type": "integer" } } } }
        ] });
        let m = parse_models(&v);
        assert_eq!(m.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["auto", "claude-sonnet-4.6"]);
    }

    #[test]
    fn credits_become_bars_with_amounts() {
        let v = json!({ "nextDateReset": 1796083200.0, "subscriptionInfo": { "subscriptionTitle": "KIRO FREE" }, "usageBreakdownList": [{
            "bonuses": [{ "currentUsage": 81.06, "displayName": "kiroween-26", "expiresAt": 1798790400.0, "status": "ACTIVE", "usageLimit": 4000.0 },
                        { "currentUsage": 5.0, "displayName": "old", "status": "EXPIRED", "usageLimit": 10.0 }],
            "currentUsageWithPrecision": 0.0, "displayNamePlural": "Credits",
            "freeTrialInfo": { "currentUsageWithPrecision": 500.0, "freeTrialStatus": "EXPIRED", "usageLimitWithPrecision": 500.0 },
            "nextDateReset": 1796083200.0, "resourceType": "CREDIT", "usageLimitWithPrecision": 50.0 }] });
        let (plan, bars) = parse_usage(&v);
        assert_eq!(plan, "Pro Max*");
        assert_eq!(bars.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["Monthly:", "Kiroween 26"]);
        assert_eq!(bonus_plan(4000.0), "Pro Max*");
    }

    #[test]
    fn web_search_hits_are_read_from_the_mcp_answer() {
        let inner = json!({ "results": [
            { "title": "Rust Release Notes", "url": "https://doc.rust-lang.org/beta/releases.html", "snippet": "1", "publishedDate": 1788393600000u64 },
            { "title": "no url", "url": "" }
        ] });
        let v = json!({ "error": null, "id": "x", "jsonrpc": "2.0", "result": { "content": [{ "type": "text", "text": inner.to_string() }] } });
        let hits = parse_hits(&v).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].title.as_str(), hits[0].published), ("Rust Release Notes", Some(1788393600)));
    }
}
