use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONNECTION, COOKIE, HOST, SET_COOKIE};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use ralb_common::{BackendConfig, BalanceMode, CookieConfig, FrontendConfig, TimeoutsConfig};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

use crate::balancer::{RalbBalancer, SelectedNode};

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");

/// Shared immutable HTTP proxy configuration derived from `ralb.cfg`.
#[derive(Clone)]
pub struct HttpProxyConfig {
    pub frontend: FrontendConfig,
    pub backend: BackendConfig,
    pub timeouts: TimeoutsConfig,
}

/// Runs the HTTP/1.1 reverse proxy supporting:
/// - HAProxy-compatible cookie persistence (`cookie SERVERID insert indirect nocache`)
/// - Full preservation of backend session cookies & `Set-Cookie` headers
/// - `option forwardfor` (`X-Forwarded-For`)
/// - RALB dynamic weighted / least-busy selection with automatic failover
pub async fn run_http_proxy(
    listener: TcpListener,
    proxy_cfg: HttpProxyConfig,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    let cfg = Arc::new(proxy_cfg);
    info!(
        frontend = %cfg.frontend.name,
        bind = %cfg.frontend.bind,
        backend = %cfg.backend.name,
        cookie = ?cfg.backend.cookie.as_ref().map(|c| c.name.as_str()),
        "[SUCCESS] HTTP reverse proxy listening"
    );

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        let cfg_clone = Arc::clone(&cfg);
                        let bal_clone = Arc::clone(&balancer);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                handle_http_request(req, peer, Arc::clone(&cfg_clone), Arc::clone(&bal_clone))
                            });
                            if let Err(err) = server_http1::Builder::new()
                                .preserve_header_case(true)
                                .serve_connection(io, svc)
                                .await
                            {
                                debug!(peer = %peer, error = %err, "HTTP client connection closed");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "HTTP proxy accept failed");
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("stopping HTTP reverse proxy");
                    break;
                }
            }
        }
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    peer: SocketAddr,
    cfg: Arc<HttpProxyConfig>,
    balancer: Arc<RalbBalancer>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let fe_traffic = balancer.frontend_traffic();
    fe_traffic.on_session_start();

    let (mut parts, body) = req.into_parts();
    let req_bytes = match timeout(
        Duration::from_millis(cfg.timeouts.client_ms),
        body.collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            fe_traffic.on_session_end(0, 0);
            warn!(peer = %peer, error = %err, "[WARN] failed reading client request body");
            return Ok(error_response(StatusCode::BAD_REQUEST, "400 Bad Request"));
        }
        Err(_) => {
            fe_traffic.on_session_end(0, 0);
            warn!(peer = %peer, "[WARN] client request timeout");
            return Ok(error_response(
                StatusCode::REQUEST_TIMEOUT,
                "408 Request Timeout",
            ));
        }
    };

    let bytes_in = req_bytes.len() as u64;

    // 1. Inspect sticky cookie (`SERVERID`) and strip it upstream if `indirect` is enabled.
    let incoming_sticky = cfg
        .backend
        .cookie
        .as_ref()
        .and_then(|c| extract_and_filter_cookie(&mut parts.headers, &c.name, c.indirect));

    // 2. Apply `forward_for` (`X-Forwarded-For`) while keeping all app cookies & headers.
    if cfg.frontend.forward_for {
        append_forwarded_for(&mut parts.headers, peer);
    }

    // 3. Resolve target backend:
    //    - If client has a valid sticky cookie pointing to a healthy server -> pin to that server!
    //    - Otherwise (new session or pinned VM is DOWN) -> choose healthy server via RALB.
    let weighted = matches!(cfg.backend.strategy, BalanceMode::RalbWeighted);
    let (mut target, mut sticky_hit) = match incoming_sticky.as_deref() {
        Some(cookie_val) => match balancer.select_by_cookie(cookie_val) {
            Some(srv) => (srv, true),
            None => match balancer.select_node(weighted) {
                Some(srv) => {
                    debug!(
                        peer = %peer,
                        old_cookie = %cookie_val,
                        new_node = %srv.node_id,
                        "pinned backend DOWN; failing over to healthy RALB node"
                    );
                    (srv, false)
                }
                None => {
                    fe_traffic.on_session_end(bytes_in, 0);
                    return Ok(error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "503 Service Unavailable - no healthy backend server",
                    ));
                }
            },
        },
        None => match balancer.select_node(weighted) {
            Some(srv) => (srv, false),
            None => {
                fe_traffic.on_session_end(bytes_in, 0);
                return Ok(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "503 Service Unavailable - no healthy backend server",
                ));
            }
        },
    };

    // 4. Forward upstream with 1-shot failover retry if selected backend suddenly fails.
    let mut attempt = 0u8;
    let upstream_res = loop {
        attempt += 1;
        let srv_traffic = balancer.server_traffic(&target.node_id);
        if let Some(ref st) = srv_traffic {
            st.on_session_start();
        }

        let res = forward_to_backend(&parts, &req_bytes, &target, &cfg.timeouts).await;
        match res {
            Ok((mut resp, bytes_out)) => {
                if let Some(ref st) = srv_traffic {
                    st.on_session_end(bytes_in, bytes_out);
                }
                // Apply HAProxy `cookie SERVERID insert indirect nocache` on response
                // without touching any backend application `Set-Cookie` headers!
                if let Some(ref cookie_cfg) = cfg.backend.cookie {
                    apply_sticky_response_cookie(
                        resp.headers_mut(),
                        cookie_cfg,
                        target.cookie.as_deref(),
                        sticky_hit,
                    );
                }
                fe_traffic.on_session_end(bytes_in, bytes_out);
                break Ok(resp);
            }
            Err(err_msg) => {
                if let Some(ref st) = srv_traffic {
                    st.on_session_end(bytes_in, 0);
                }
                error!(
                    peer = %peer,
                    node_id = %target.node_id,
                    addr = ?target.addr,
                    error = %err_msg,
                    attempt,
                    "[ERROR] upstream HTTP proxy request failed"
                );

                if attempt == 1 {
                    if let Some(fallback) =
                        balancer.select_node_excluding(weighted, Some(&target.node_id))
                    {
                        warn!(
                            peer = %peer,
                            failed_node = %target.node_id,
                            fallback_node = %fallback.node_id,
                            "[WARN] retrying request on fallback healthy node"
                        );
                        target = fallback;
                        sticky_hit = false;
                        continue;
                    }
                }

                fe_traffic.on_session_end(bytes_in, 0);
                break Err(err_msg);
            }
        }
    };

    match upstream_res {
        Ok(resp) => Ok(resp),
        Err(err_msg) => {
            let status = if err_msg.contains("timeout") {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            Ok(error_response(status, &err_msg))
        }
    }
}

async fn forward_to_backend(
    orig_parts: &http::request::Parts,
    req_bytes: &Bytes,
    target: &SelectedNode,
    timeouts: &TimeoutsConfig,
) -> std::result::Result<(Response<Full<Bytes>>, u64), String> {
    let addr = target
        .addr
        .as_deref()
        .ok_or_else(|| format!("selected node '{}' has no backend address", target.node_id))?;

    let stream = timeout(
        Duration::from_millis(timeouts.connect_ms),
        TcpStream::connect(addr),
    )
    .await
    .map_err(|_| format!("504 Gateway Timeout connecting to {addr}"))?
    .map_err(|e| format!("502 Bad Gateway connecting to {addr}: {e}"))?;

    let _ = stream.set_nodelay(true);
    let io = TokioIo::new(stream);

    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(io)
        .await
        .map_err(|e| format!("502 Bad Gateway handshake {addr}: {e}"))?;

    tokio::spawn(async move {
        if let Err(err) = conn.await {
            debug!(error = %err, "upstream HTTP connection closed");
        }
    });

    // Build upstream request preserving method, path+query, and all non-hop-by-hop headers.
    let path_and_query = orig_parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    let mut builder = Request::builder()
        .method(orig_parts.method.clone())
        .uri(path_and_query);

    for (name, value) in &orig_parts.headers {
        if is_hop_by_hop(name) {
            continue;
        }
        builder = builder.header(name, value);
    }

    if !orig_parts.headers.contains_key(HOST) {
        builder = builder.header(HOST, addr);
    }
    builder = builder.header(CONNECTION, "close");

    let upstream_req = builder
        .body(Full::new(req_bytes.clone()))
        .map_err(|e| format!("500 internal request build error: {e}"))?;

    let upstream_resp = timeout(
        Duration::from_millis(timeouts.server_ms),
        sender.send_request(upstream_req),
    )
    .await
    .map_err(|_| format!("504 Gateway Timeout waiting response from {addr}"))?
    .map_err(|e| format!("502 Bad Gateway from {addr}: {e}"))?;

    let (resp_parts, resp_body) = upstream_resp.into_parts();
    let body_bytes = timeout(
        Duration::from_millis(timeouts.server_ms),
        resp_body.collect(),
    )
    .await
    .map_err(|_| format!("504 Gateway Timeout reading body from {addr}"))?
    .map_err(|e| format!("502 Bad Gateway reading body from {addr}: {e}"))?
    .to_bytes();

    let bytes_out = body_bytes.len() as u64;

    let mut out_builder = Response::builder().status(resp_parts.status);
    for (name, value) in &resp_parts.headers {
        if is_hop_by_hop(name) {
            continue;
        }
        out_builder = out_builder.header(name, value);
    }

    let final_resp = out_builder
        .body(Full::new(body_bytes))
        .map_err(|e| format!("500 response build error: {e}"))?;

    Ok((final_resp, bytes_out))
}

/// Extracts `cookie_name=<val>` from incoming `Cookie` header(s).
/// When `indirect == true`, removes ONLY `cookie_name` from the forwarded `Cookie`
/// header while preserving all application cookies (session IDs, CSRF tokens, etc.).
pub fn extract_and_filter_cookie(
    headers: &mut http::HeaderMap,
    cookie_name: &str,
    indirect: bool,
) -> Option<String> {
    let mut found: Option<String> = None;
    let mut kept_pairs: Vec<String> = Vec::new();

    for val in headers.get_all(COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == cookie_name {
                    found = Some(v.trim().to_string());
                    if indirect {
                        continue; // Strip only SERVERID before sending to backend
                    }
                }
            }
            kept_pairs.push(trimmed.to_string());
        }
    }

    if indirect && found.is_some() {
        headers.remove(COOKIE);
        if !kept_pairs.is_empty() {
            if let Ok(joined) = HeaderValue::from_str(&kept_pairs.join("; ")) {
                headers.insert(COOKIE, joined);
            }
        }
    }

    found
}

/// Inserts `Set-Cookie: <name>=<val>; Path=/; HttpOnly` and `Cache-Control: private`
/// (when `nocache` is enabled) without overwriting any existing backend `Set-Cookie`.
pub fn apply_sticky_response_cookie(
    headers: &mut http::HeaderMap,
    cookie_cfg: &CookieConfig,
    server_cookie: Option<&str>,
    sticky_hit: bool,
) {
    if !cookie_cfg.insert {
        return;
    }
    let Some(val) = server_cookie else {
        return;
    };

    // Only emit Set-Cookie on new sessions or failover reassignment (matches HAProxy `indirect`).
    if sticky_hit && cookie_cfg.indirect {
        return;
    }

    let cookie_header = format!("{}={}; Path=/; HttpOnly", cookie_cfg.name, val);
    if let Ok(hv) = HeaderValue::from_str(&cookie_header) {
        headers.append(SET_COOKIE, hv);
    }

    if cookie_cfg.nocache {
        if let Some(existing) = headers.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()) {
            let lower = existing.to_ascii_lowercase();
            if !lower.contains("private") && !lower.contains("no-cache") && !lower.contains("no-store")
            {
                let updated = format!("{existing}, private");
                if let Ok(hv) = HeaderValue::from_str(&updated) {
                    headers.insert(CACHE_CONTROL, hv);
                }
            }
        } else {
            headers.insert(CACHE_CONTROL, HeaderValue::from_static("private"));
        }
    }
}

fn append_forwarded_for(headers: &mut http::HeaderMap, peer: SocketAddr) {
    let client_ip = peer.ip().to_string();
    let next_val = match headers.get(&X_FORWARDED_FOR).and_then(|v| v.to_str().ok()) {
        Some(existing) if !existing.trim().is_empty() => format!("{existing}, {client_ip}"),
        _ => client_ip,
    };
    if let Ok(hv) = HeaderValue::from_str(&next_val) {
        headers.insert(X_FORWARDED_FOR, hv);
    }
    if !headers.contains_key(&X_FORWARDED_PROTO) {
        headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static("http"));
    }
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn error_response(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(msg.to_string())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::from_static(b"error"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indirect_cookie_strips_only_serverid_and_preserves_app_session() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_static("PHPSESSID=abc123; SERVERID=s2; theme=dark"),
        );

        let found = extract_and_filter_cookie(&mut headers, "SERVERID", true);
        assert_eq!(found.as_deref(), Some("s2"));
        assert_eq!(
            headers.get(COOKIE).unwrap().to_str().unwrap(),
            "PHPSESSID=abc123; theme=dark"
        );
    }

    #[test]
    fn insert_and_nocache_preserve_backend_set_cookie() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("laravel_session=xyz999; Path=/; HttpOnly"),
        );

        let cfg = CookieConfig {
            name: "SERVERID".to_string(),
            insert: true,
            indirect: true,
            nocache: true,
        };

        apply_sticky_response_cookie(&mut headers, &cfg, Some("s1"), false);

        let cookies: Vec<&str> = headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(cookies.len(), 2);
        assert!(cookies[0].starts_with("laravel_session=xyz999"));
        assert_eq!(cookies[1], "SERVERID=s1; Path=/; HttpOnly");
        assert_eq!(
            headers.get(CACHE_CONTROL).unwrap().to_str().unwrap(),
            "private"
        );
    }
}
