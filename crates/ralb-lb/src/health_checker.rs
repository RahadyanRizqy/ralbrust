use std::sync::Arc;
use std::time::{Duration, Instant};

use ralb_common::{BackendServerConfig, HttpCheckConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{interval, timeout, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::balancer::RalbBalancer;

/// Spawns lightweight active HTTP/TCP health checkers matching HAProxy's
/// `option httpchk <METHOD> <PATH>` + `server ... check inter Xs rise R fall F`.
pub fn spawn_health_checkers(
    servers: Vec<BackendServerConfig>,
    httpchk: Option<HttpCheckConfig>,
    connect_timeout_ms: u64,
    balancer: Arc<RalbBalancer>,
    shutdown: watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();

    for server in servers {
        if !server.check {
            continue;
        }
        let chk = httpchk.clone();
        let bal = Arc::clone(&balancer);
        let rx = shutdown.clone();
        handles.push(tokio::spawn(run_server_checker(
            server,
            chk,
            connect_timeout_ms,
            bal,
            rx,
        )));
    }

    handles
}

async fn run_server_checker(
    server: BackendServerConfig,
    httpchk: Option<HttpCheckConfig>,
    connect_timeout_ms: u64,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = interval(Duration::from_millis(server.inter_ms));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let probe_timeout = Duration::from_millis(connect_timeout_ms.min(server.inter_ms.max(1_000)));
    let mut consecutive_ok: u32 = 0;
    let mut consecutive_fail: u32 = 0;
    let mut current_up = false;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let start = Instant::now();
                let res = probe_server(&server.addr, httpchk.as_ref(), probe_timeout).await;
                let elapsed_ms = start.elapsed().as_millis() as u64;

                match res {
                    Ok(code_label) => {
                        consecutive_fail = 0;
                        consecutive_ok = consecutive_ok.saturating_add(1);
                        let status_text = format!("{code_label} {elapsed_ms}ms");

                        if !current_up && consecutive_ok >= server.rise {
                            current_up = true;
                            info!(
                                server = %server.name,
                                addr = %server.addr,
                                check = %status_text,
                                "[SUCCESS] backend healthcheck UP (rise reached)"
                            );
                            balancer.update_http_check(&server.name, true, status_text);
                        } else if current_up {
                            debug!(server = %server.name, check = %status_text, "healthcheck OK");
                            balancer.update_http_check(&server.name, true, status_text);
                        } else {
                            let warming = format!("UP {}/{} ({status_text})", consecutive_ok, server.rise);
                            balancer.update_http_check(&server.name, false, warming);
                        }
                    }
                    Err(err_label) => {
                        consecutive_ok = 0;
                        consecutive_fail = consecutive_fail.saturating_add(1);
                        let status_text = format!("{err_label} {elapsed_ms}ms");

                        if current_up && consecutive_fail >= server.fall {
                            current_up = false;
                            warn!(
                                server = %server.name,
                                addr = %server.addr,
                                check = %status_text,
                                "[WARN] backend healthcheck DOWN (fall reached)"
                            );
                            balancer.update_http_check(&server.name, false, status_text);
                        } else if !current_up {
                            debug!(server = %server.name, check = %status_text, "healthcheck failed");
                            balancer.update_http_check(&server.name, false, status_text);
                        }
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

async fn probe_server(
    addr: &str,
    httpchk: Option<&HttpCheckConfig>,
    probe_timeout: Duration,
) -> std::result::Result<String, String> {
    let mut stream = match timeout(probe_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(_)) => return Err("L4CON".to_string()),
        Err(_) => return Err("L4TOUT".to_string()),
    };

    let Some(chk) = httpchk else {
        return Ok("L4OK".to_string());
    };

    let req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ralb-check\r\nConnection: close\r\n\r\n",
        chk.method, chk.path, addr
    );

    if timeout(probe_timeout, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "L7TOUT".to_string())?
        .is_err()
    {
        return Err("L7WRITE".to_string());
    }

    let mut buf = [0u8; 256];
    let n = match timeout(probe_timeout, stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        Ok(_) => return Err("L7RSP".to_string()),
        Err(_) => return Err("L7TOUT".to_string()),
    };

    let head = String::from_utf8_lossy(&buf[..n]);
    let status_line = head.lines().next().unwrap_or_default();
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok());

    match code {
        Some(c) if (200..400).contains(&c) => Ok(format!("L7OK/{c}")),
        Some(c) => Err(format!("L7STS/{c}")),
        None => Err("L7RSP".to_string()),
    }
}
