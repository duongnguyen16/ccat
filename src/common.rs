//! Provider-agnostic helpers: the error type, logging, ids and the shared HTTP agent.

use std::{io::Write, time::Duration};

/// True when a model identifier ends with `-disabled` (ignoring `@tier` / `[1m]` suffixes).
pub fn is_disabled_model(model: &str) -> bool {
    let base = model.trim();
    let base = base.strip_suffix("[1m]").unwrap_or(base).trim();
    let base = base.split('@').next().unwrap_or(base).trim();
    base.to_ascii_lowercase().ends_with("-disabled")
}

/// Normalizes a model identifier for matching (strips `[1m]`, `@tier`, `anthropic/`, lowercases).
pub fn normalize_model_key(model: &str) -> String {
    let base = model.trim();
    let base = base.split('@').next().unwrap_or(base).trim();
    let base = base.split('[').next().unwrap_or(base).trim();
    let base = base.strip_prefix("anthropic/").unwrap_or(base).trim();
    base.to_ascii_lowercase()
}

/// True when `model` (or its Antigravity effort base, e.g. `gemini-4-hydrogen-sonar` for
/// `gemini-4-hydrogen-sonar-xhigh`) is present in `disabled_effort`.
pub fn is_effort_disabled(disabled_effort: &std::collections::HashSet<String>, model: &str) -> bool {
    if disabled_effort.is_empty() {
        return false;
    }
    let key = normalize_model_key(model);
    if key.is_empty() {
        return false;
    }
    if disabled_effort.contains(&key) {
        return true;
    }
    if let Some((base, _)) = crate::providers::antigravity::split_effort_model(&key) {
        if disabled_effort.contains(base) {
            return true;
        }
    }
    false
}

/// Errors reach the GUI as text and the proxy as an HTTP status for Claude Code.
#[derive(Debug, Default)]
pub struct Failure {
    pub status: u16,
    pub message: String,
    pub retry_after: Option<u64>,
    /// True for connectivity / transport / DNS / TLS / timeout failures (not HTTP API errors),
    /// so the proxy holds waiting requests until the connection returns instead of failing immediately.
    pub network: bool,
    /// True when the model itself stopped anomalously (e.g. `MALFORMED_FUNCTION_CALL`, `SAFETY`):
    /// not an account, capacity, or circuit-breaker failure, and never held as a usage limit.
    pub model_stop: bool,
}

pub(crate) fn fail(status: u16, message: impl Into<String>) -> Failure {
    Failure { status, message: message.into(), retry_after: None, network: false, model_stop: false }
}

pub(crate) fn model_stop_fail(status: u16, message: impl Into<String>) -> Failure {
    Failure { status, message: message.into(), retry_after: None, network: false, model_stop: true }
}

/// True when `ureq` failed due to connectivity, DNS, TLS, timeout, or socket I/O.
pub(crate) fn is_network_error(e: &ureq::Error) -> bool {
    matches!(e, ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) | ureq::Error::Io(_) | ureq::Error::Tls(_))
}

pub(crate) fn transport_fail(message: impl Into<String>, err: &ureq::Error) -> Failure {
    Failure { status: 502, message: message.into(), retry_after: None, network: is_network_error(err), model_stop: false }
}

pub(crate) fn network_fail(message: impl Into<String>) -> Failure {
    Failure { status: 502, message: message.into(), retry_after: None, network: true, model_stop: false }
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("OS randomness");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn uuid() -> String {
    let h = random_hex(16);
    format!("{}-{}-4{}-a{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
}

pub fn agent(global: Option<Duration>) -> ureq::Agent {
    agent_with(global, ureq::config::AutoHeaderValue::Default)
}

/// `agent`, with the `Accept` header it sends by default (`AutoHeaderValue::None`: none at all).
pub fn agent_with(global: Option<Duration>, accept: ureq::config::AutoHeaderValue) -> ureq::Agent {
    let b = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(300)))
        .timeout_global(global)
        .accept(accept);
    // Live tests only: trust a capture proxy's CA (`CCAT_CAPTURE_CA`, a PEM file) to compare ccat's wire with a real client's.
    #[cfg(test)]
    let b = match std::env::var("CCAT_CAPTURE_CA").ok().and_then(|p| std::fs::read(p).ok()) {
        Some(pem) => {
            let ca = ureq::tls::Certificate::from_pem(&pem).expect("CCAT_CAPTURE_CA is a PEM certificate").to_owned();
            b.tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::new_with_certs(&[ca])).build())
        }
        None => b,
    };
    b.build().into()
}

/// Appends to `antigravity.log` next to the config: claude owns the terminal while the proxy runs.
pub fn log(line: &str) {
    if cfg!(test) {
        return;
    }
    let path = log_path();
    let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 2_000_000);
    let file = std::fs::OpenOptions::new().create(true).append(!big).write(true).truncate(big).open(&path);
    if let Ok(mut f) = file {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // Several ccat sessions can share this log; the pid tells their lines apart.
        let _ = writeln!(f, "{secs} [{}] {line}", std::process::id());
    }
}

/// Sends a local desktop notification. Callers provide status text without credentials or account identifiers.
pub(crate) fn notify(title: &str, body: &str) {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if !cfg!(test) {
        let summary = format!("ccat: {title}");
        let body = body.to_owned();
        std::thread::spawn(move || {
            if let Err(e) = notify_rust::Notification::new().summary(&summary).body(&body).show() {
                log(&format!("Could not show desktop notification: {e}"));
            }
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = (title, body);
}

pub fn log_path() -> std::path::PathBuf {
    crate::config_path().with_file_name("antigravity.log")
}

/// Limits a credential file to the current user (and SYSTEM on Windows).
pub fn secure_file(path: &std::path::Path) -> Result<(), String> { secure_path(path, false) }
pub fn secure_directory(path: &std::path::Path) -> Result<(), String> { secure_path(path, true) }
fn secure_path(path: &std::path::Path, directory: bool) -> Result<(), String> {
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 })).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)] {
        let user = std::env::var("USERNAME").map_err(|_| "Cannot determine current Windows user".to_string())?;
        let rights = if directory { "(OI)(CI)(F)" } else { "(F)" };
        let mut cmd = std::process::Command::new("icacls");
        cmd.arg(path).args(["/inheritance:r", "/grant:r"]).arg(format!("{user}:{rights}")).arg(format!("*S-1-5-18:{rights}"));
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
        let status = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map_err(|e| e.to_string())?;
        if !status.success() { return Err("Could not protect credentials with Windows ACLs".into()); }
    }
    Ok(())
}
