//! Transparent HTTPS proxy support (`CONNECT api.anthropic.com:443` MITM + passthrough tunneling).
//!
//! When enabled in Settings → Routing (`https_proxy`), ccat keeps `ANTHROPIC_BASE_URL` untouched so native
//! Claude Code features (such as Remote Control) stay active, while launching Claude Code with `HTTPS_PROXY`,
//! `NODE_EXTRA_CA_CERTS`, and `NO_PROXY=127.0.0.1,localhost,::1`.
//! - `CONNECT api.anthropic.com:443` is terminated locally with a per-install ECDSA P-256 CA + leaf cert:
//!   - `POST /v1/messages` & `POST /v1/messages/count_tokens` bridge through the local proxy engine (`ctx.local_addr`).
//!   - All other `api.anthropic.com` paths (Remote Control, OAuth, org endpoints, WebSocket Upgrade) forward directly
//!     to real `api.anthropic.com` with original auth/headers preserved and internal `x-ccat-token` stripped.
//! - Any other `CONNECT host:port` is tunneled as raw TCP bytes without decrypting TLS.

use super::http::{self, anthropic_api, read_request_from, Req};
use super::{Ctx, Fail};
use crate::common;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyIdMethod, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::{
    fs,
    io::{self, Read, Write},
    net::{Shutdown, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(crate) struct HttpsState {
    pub(crate) ca_cert_path: PathBuf,
    pub(crate) server_config: Arc<ServerConfig>,
}

/// Persisted Root CA certificate (`ca-cert.pem`) trusted via `NODE_EXTRA_CA_CERTS`.
pub(crate) fn ca_cert_path() -> PathBuf {
    crate::config_path().with_file_name("ca-cert.pem")
}

/// Persisted Root CA private key (`ca-key.pem`) inside `dir`.
fn ca_key_path_in(dir: &Path) -> PathBuf {
    dir.join("ca-key.pem")
}

fn set_validity_days(params: &mut CertificateParams, start_offset_days: i64, end_offset_days: i64) {
    let today_days = (crate::now() / 86_400) as i64;
    let (sy, sm, sd) = crate::usage::civil_from_days(today_days + start_offset_days);
    let (ey, em, ed) = crate::usage::civil_from_days(today_days + end_offset_days);
    params.not_before = rcgen::date_time_ymd(sy as i32, sm as u8, sd as u8);
    params.not_after = rcgen::date_time_ymd(ey as i32, em as u8, ed as u8);
}

fn parse_first_pem_cert_der(pem: &str) -> Result<Vec<u8>, String> {
    let start_tag = "-----BEGIN CERTIFICATE-----";
    let end_tag = "-----END CERTIFICATE-----";
    let start = pem.find(start_tag).ok_or("missing BEGIN CERTIFICATE header")? + start_tag.len();
    let end = pem[start..].find(end_tag).ok_or("missing END CERTIFICATE footer")? + start;
    let b64: String = pem[start..end].lines().map(str::trim).collect();
    B64.decode(b64).map_err(|e| format!("invalid CA certificate base64: {e}"))
}

fn create_ca_in(cert_path: &Path, key_path: &Path) -> Result<(Certificate, KeyPair, Vec<u8>), String> {
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("generate CA key: {e}"))?;
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.key_identifier_method = KeyIdMethod::Sha256;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "ccat Local Proxy CA");
    dn.push(DnType::OrganizationName, "ccat");
    ca_params.distinguished_name = dn;
    set_validity_days(&mut ca_params, -1, 3650);
    let ca_cert = ca_params.self_signed(&ca_key).map_err(|e| format!("sign CA cert: {e}"))?;
    let cert_pem = ca_cert.pem();
    let key_pem = ca_key.serialize_pem();
    let ca_der = ca_cert.der().to_vec();
    fs::write(cert_path, &cert_pem).map_err(|e| format!("write {}: {e}", cert_path.display()))?;
    fs::write(key_path, &key_pem).map_err(|e| format!("write {}: {e}", key_path.display()))?;
    let _ = common::secure_file(key_path);
    Ok((ca_cert, ca_key, ca_der))
}

fn load_existing_ca(cert_path: &Path, key_path: &Path) -> Result<(Certificate, KeyPair, Vec<u8>), String> {
    let cert_pem = fs::read_to_string(cert_path).map_err(|e| format!("read {}: {e}", cert_path.display()))?;
    let key_pem = fs::read_to_string(key_path).map_err(|e| format!("read {}: {e}", key_path.display()))?;
    let ca_der = parse_first_pem_cert_der(&cert_pem)?;
    let ca_key = KeyPair::from_pem(&key_pem).map_err(|e| format!("parse CA key: {e}"))?;
    let mut ca_params = CertificateParams::from_ca_cert_pem(&cert_pem).map_err(|e| format!("parse CA cert: {e}"))?;
    ca_params.key_identifier_method = KeyIdMethod::Sha256;
    let ca_cert = ca_params.self_signed(&ca_key).map_err(|e| format!("reconstruct CA issuer: {e}"))?;
    Ok((ca_cert, ca_key, ca_der))
}

/// Loads or creates the per-install Root CA in `dir` and builds a TLS `ServerConfig` for `api.anthropic.com`.
pub(crate) fn load_or_create_in(dir: &Path) -> Result<HttpsState, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let cert_path = dir.join("ca-cert.pem");
    let key_path = ca_key_path_in(dir);
    let (ca_cert, ca_key, ca_der) = if cert_path.is_file() && key_path.is_file() {
        match load_existing_ca(&cert_path, &key_path) {
            Ok(loaded) => loaded,
            Err(err) => {
                common::log(&format!("https proxy: invalid persisted CA ({err}); regenerating"));
                create_ca_in(&cert_path, &key_path)?
            }
        }
    } else {
        create_ca_in(&cert_path, &key_path)?
    };

    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("generate leaf key: {e}"))?;
    let mut leaf_params = CertificateParams::new(vec!["api.anthropic.com".to_string()]).map_err(|e| format!("leaf SAN: {e}"))?;
    leaf_params.is_ca = IsCa::ExplicitNoCa;
    leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.key_identifier_method = KeyIdMethod::Sha256;
    let mut leaf_dn = DistinguishedName::new();
    leaf_dn.push(DnType::CommonName, "api.anthropic.com");
    leaf_params.distinguished_name = leaf_dn;
    set_validity_days(&mut leaf_params, -1, 397);

    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).map_err(|e| format!("sign leaf cert: {e}"))?;
    let chain = vec![CertificateDer::from(leaf_cert.der().to_vec()), CertificateDer::from(ca_der)];
    let private_key = PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());

    let mut cfg = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(chain, private_key)
        .map_err(|e| format!("tls server cert: {e}"))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(HttpsState { ca_cert_path: cert_path, server_config: Arc::new(cfg) })
}

pub(crate) fn load_or_create() -> Result<HttpsState, String> {
    let p = ca_cert_path();
    let dir = p.parent().ok_or("invalid ca_cert_path")?;
    load_or_create_in(dir)
}

/// Splits `host:port` (or `[ipv6]:port`, or bare host defaulting to 443) cleanly.
pub(crate) fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let a = authority.trim();
    if a.is_empty() {
        return None;
    }
    if let Some(rest) = a.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().ok()?,
            None if tail.is_empty() => default_port,
            None => return None,
        };
        return Some((host.to_string(), port));
    }
    if let Some((host, p)) = a.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        return Some((host.to_string(), port));
    }
    Some((a.to_string(), default_port))
}

fn connect_host(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
    let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no addresses resolved");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn tunnel_raw(mut client: TcpStream, host: &str, port: u16) {
    let upstream = match connect_host(host, port, Duration::from_secs(15)) {
        Ok(u) => u,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = client.flush();
            return;
        }
    };
    if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err() || client.flush().is_err() {
        return;
    }
    let _ = client.set_read_timeout(None);
    let _ = upstream.set_read_timeout(None);
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (Ok(mut c_read), Ok(mut u_write)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let mut c_write = client;
    let mut u_read = upstream;
    let h = std::thread::spawn(move || {
        let _ = io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut u_read, &mut c_write);
    let _ = c_write.shutdown(Shutdown::Write);
    let _ = h.join();
}

/// Checks whether the client socket is still open (returns `false` on EOF / hangup, e.g. Esc).
fn client_alive(s: &TcpStream) -> bool {
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let alive = match s.peek(&mut [0u8; 1]) {
        Ok(0) => false,
        Err(e) if e.kind() != io::ErrorKind::WouldBlock => false,
        _ => true,
    };
    alive && s.set_nonblocking(false).is_ok()
}

fn bridge_inference(tls: &mut StreamOwned<ServerConnection, TcpStream>, req: &Req, ctx: &Ctx) {
    let mut loopback = match TcpStream::connect_timeout(&ctx.local_addr, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(e) => {
            http::respond_error(tls, &common::fail(502, format!("ccat https proxy loopback error: {e}")));
            return;
        }
    };
    let _ = loopback.set_nodelay(true);
    let mut out = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n", req.method, req.path, req.body.len());
    for (k, v) in &req.headers {
        if matches!(k.as_str(), "host" | "content-length" | "transfer-encoding" | "connection") {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    if loopback.write_all(out.as_bytes()).is_err() || (!req.body.is_empty() && loopback.write_all(&req.body).is_err()) || loopback.flush().is_err() {
        http::respond_error(tls, &common::fail(502, "ccat https proxy failed to forward inference request"));
        return;
    }
    let _ = loopback.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = vec![0u8; 16 << 10];
    loop {
        match loopback.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tls.write_all(&buf[..n]).is_err() || tls.flush().is_err() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                if !client_alive(tls.get_ref()) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn serialize_upgrade_request(req: &Req, host_header: &str) -> Vec<u8> {
    let mut head = format!("{} {} HTTP/1.1\r\nHost: {host_header}\r\n", req.method, req.path);
    for (k, v) in &req.headers {
        if matches!(k.as_str(), "host" | "x-ccat-token" | "x-ccat-shown-model") {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(&req.body);
    bytes
}

fn upstream_tls_config() -> Arc<ClientConfig> {
    static CFG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("safe tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

fn is_would_block(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock
}

/// Relays an HTTP Upgrade / WebSocket connection over decrypted client TLS to real `anthropic_api()`.
fn relay_upgrade(tls: StreamOwned<ServerConnection, TcpStream>, req: &Req) {
    let base = anthropic_api();
    let (use_tls, authority) = if let Some(rest) = base.strip_prefix("https://") {
        (true, rest.split('/').next().unwrap_or("api.anthropic.com"))
    } else if let Some(rest) = base.strip_prefix("http://") {
        (false, rest.split('/').next().unwrap_or("127.0.0.1"))
    } else {
        (true, "api.anthropic.com")
    };
    let Some((host, port)) = split_host_port(authority, if use_tls { 443 } else { 80 }) else {
        return;
    };
    let mut up_tcp = match connect_host(&host, port, Duration::from_secs(15)) {
        Ok(s) => s,
        Err(_) => return,
    };
    let _ = up_tcp.set_nodelay(true);

    let (mut client_conn, mut client_tcp) = (tls.conn, tls.sock);
    let _ = client_tcp.set_nonblocking(true);
    let _ = up_tcp.set_nonblocking(true);

    let mut up_tls = if use_tls {
        let Ok(name) = ServerName::try_from(host.clone()) else {
            return;
        };
        ClientConnection::new(upstream_tls_config(), name).ok()
    } else {
        None
    };

    let init_bytes = serialize_upgrade_request(req, authority);
    if let Some(uc) = up_tls.as_mut() {
        let _ = uc.writer().write_all(&init_bytes);
    } else {
        let _ = up_tcp.set_nonblocking(false);
        if up_tcp.write_all(&init_bytes).is_err() || up_tcp.flush().is_err() {
            return;
        }
        let _ = up_tcp.set_nonblocking(true);
    }

    let mut buf = [0u8; 16 << 10];
    let mut client_eof = false;
    let mut up_eof = false;
    loop {
        let mut progressed = false;

        match client_conn.read_tls(&mut client_tcp) {
            Ok(0) => client_eof = true,
            Ok(_) => {
                progressed = true;
                if client_conn.process_new_packets().is_err() {
                    break;
                }
                while let Ok(n) = client_conn.reader().read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let res = match up_tls.as_mut() {
                        Some(uc) => uc.writer().write_all(&buf[..n]),
                        None => up_tcp.write_all(&buf[..n]),
                    };
                    if res.is_err() {
                        return;
                    }
                }
            }
            Err(ref e) if is_would_block(e) => {}
            Err(_) => break,
        }

        if let Some(uc) = up_tls.as_mut() {
            while uc.wants_write() {
                match uc.write_tls(&mut up_tcp) {
                    Ok(0) => break,
                    Ok(_) => progressed = true,
                    Err(ref e) if is_would_block(e) => break,
                    Err(_) => return,
                }
            }
            match uc.read_tls(&mut up_tcp) {
                Ok(0) => up_eof = true,
                Ok(_) => {
                    progressed = true;
                    if uc.process_new_packets().is_err() {
                        break;
                    }
                    while let Ok(n) = uc.reader().read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        if client_conn.writer().write_all(&buf[..n]).is_err() {
                            return;
                        }
                    }
                }
                Err(ref e) if is_would_block(e) => {}
                Err(_) => break,
            }
        } else {
            match up_tcp.read(&mut buf) {
                Ok(0) => up_eof = true,
                Ok(n) => {
                    progressed = true;
                    if client_conn.writer().write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
                Err(ref e) if is_would_block(e) => {}
                Err(_) => break,
            }
        }

        while client_conn.wants_write() {
            match client_conn.write_tls(&mut client_tcp) {
                Ok(0) => break,
                Ok(_) => progressed = true,
                Err(ref e) if is_would_block(e) => break,
                Err(_) => return,
            }
        }

        if client_eof && up_eof && !client_conn.wants_write() {
            break;
        }
        if client_eof || up_eof {
            if !client_conn.wants_write() && up_tls.as_ref().is_none_or(|uc| !uc.wants_write()) {
                break;
            }
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Handles an incoming `CONNECT host:port` request on `proxy::serve`.
pub(crate) fn handle_connect(mut s: TcpStream, req: &Req, ctx: &Ctx, state: &HttpsState) {
    let Some((host, port)) = split_host_port(&req.path, 443) else {
        let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = s.flush();
        return;
    };
    if !host.eq_ignore_ascii_case("api.anthropic.com") {
        tunnel_raw(s, &host, port);
        return;
    }
    if s.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err() || s.flush().is_err() {
        return;
    }
    let Ok(conn) = ServerConnection::new(state.server_config.clone()) else {
        return;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    let mut tls = StreamOwned::new(conn, s);
    let inner_req = match read_request_from(&mut tls) {
        Ok(r) => r,
        Err(_) => {
            tls.conn.send_close_notify();
            let _ = tls.flush();
            return;
        }
    };
    let path = inner_req.path.split('?').next().unwrap_or("");
    let has_upgrade = inner_req.header("upgrade").is_some_and(|v| !v.trim().is_empty());
    if has_upgrade {
        relay_upgrade(tls, &inner_req);
        return;
    }
    if inner_req.method == "POST" && matches!(path, "/v1/messages" | "/v1/messages/count_tokens") {
        bridge_inference(&mut tls, &inner_req, ctx);
    } else {
        let _ = http::forward(&mut tls, &ctx.http, &inner_req, &anthropic_api(), None, inner_req.body.clone(), None, Fail::Never);
    }
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn split_host_port_handles_ipv4_ipv6_and_default_port() {
        assert_eq!(split_host_port("api.anthropic.com:443", 443), Some(("api.anthropic.com".into(), 443)));
        assert_eq!(split_host_port("api.anthropic.com", 443), Some(("api.anthropic.com".into(), 443)));
        assert_eq!(split_host_port("[::1]:8443", 443), Some(("::1".into(), 8443)));
        assert_eq!(split_host_port("[::1]", 443), Some(("::1".into(), 443)));
        assert_eq!(split_host_port("", 443), None);
    }

    #[test]
    fn ca_reloads_and_verifies_real_rustls_handshake() {
        let dir = std::env::temp_dir().join(format!("ccat-ca-test-{}", common::random_hex(8)));
        let first = load_or_create_in(&dir).unwrap();
        let pem = fs::read_to_string(&first.ca_cert_path).unwrap();
        assert!(pem.contains("BEGIN CERTIFICATE"));
        let ca_der = CertificateDer::from(parse_first_pem_cert_der(&pem).unwrap());

        // Reload persisted CA from disk on second call (simulates next launch / restart).
        let reloaded = load_or_create_in(&dir).unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(ca_der).unwrap();
        let client_cfg = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scfg = reloaded.server_config.clone();
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let conn = ServerConnection::new(scfg).unwrap();
            let mut tls = StreamOwned::new(conn, sock);
            let mut req_buf = [0u8; 4];
            tls.read_exact(&mut req_buf).unwrap();
            assert_eq!(&req_buf, b"ping");
            tls.write_all(b"pong").unwrap();
            tls.conn.send_close_notify();
            tls.flush().unwrap();
        });

        let sock = TcpStream::connect(addr).unwrap();
        let name = ServerName::try_from("api.anthropic.com").unwrap();
        let conn = ClientConnection::new(client_cfg, name).unwrap();
        let mut tls = StreamOwned::new(conn, sock);
        tls.write_all(b"ping").unwrap();
        tls.flush().unwrap();
        let mut reply = String::new();
        tls.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "pong");
        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
