//! Optional WebTransport (HTTP/3 QUIC) server for lossy-network resilience.
//!
//! When enabled (`--webtransport` or `--webtransport-port=<port>`), voxl listens on UDP
//! with a browser-compatible short-lived (14-day ECDSA) self-signed certificate whose
//! SHA-256 hash is advertised in `hello.webtransport`. Browsers that can reach the UDP
//! port upgrade automatically to WebTransport (per-frame unidirectional QUIC streams for
//! video and QUIC datagrams for audio, eliminating TCP head-of-line blocking); browsers
//! behind TCP-only proxies such as Cloudflare Tunnel stay seamlessly on WebSocket.

use crate::hub::Out;
use crate::input::InputEvent;
use crate::login::Login;
use crate::server::{handle_binary, handle_text, send_input, AppState};
use base64::Engine;
use bytes::Bytes;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use wtransport::{Endpoint, Identity, ServerConfig};

pub struct WebTransportInfo {
    pub port: u16,
    pub cert_hash_b64: String,
}

/// Starts the WebTransport server on `(addr, port)` and returns the advertised metadata.
pub fn spawn(
    addr: &str,
    port: u16,
    names: Vec<String>,
    state: AppState,
    login: Option<Arc<Login>>,
) -> Result<WebTransportInfo, String> {
    let ip: std::net::IpAddr = addr
        .parse()
        .map_err(|e| format!("webtransport bind addr {addr}: {e}"))?;
    let sock_addr = SocketAddr::new(ip, port);

    let san: Vec<String> = if names.is_empty() {
        vec!["localhost".into(), "127.0.0.1".into()]
    } else {
        names
    };
    let identity = Identity::self_signed(&san)
        .map_err(|e| format!("webtransport self-signed cert failed: {e}"))?;
    let hash_bytes = identity.certificate_chain().as_slice()[0].hash();
    let cert_hash_b64 = base64::engine::general_purpose::STANDARD.encode(hash_bytes.as_ref());

    let config = ServerConfig::builder()
        .with_bind_address(sock_addr)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(5)))
        .build();

    let server = Endpoint::server(config)
        .map_err(|e| format!("webtransport bind {sock_addr} failed: {e}"))?;

    log::info!(
        "WebTransport (HTTP/3 QUIC) listening on udp://{sock_addr} (cert sha256={cert_hash_b64})"
    );

    tokio::spawn(async move {
        loop {
            let incoming = server.accept().await;
            let st = state.clone();
            let lg = login.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_session(incoming, st, lg).await {
                    log::debug!("webtransport session ended: {e}");
                }
            });
        }
    });

    Ok(WebTransportInfo {
        port,
        cert_hash_b64,
    })
}

fn check_token(path: &str, login: Option<&Login>) -> bool {
    let Some(login) = login else {
        return true;
    };
    let Some((_, query)) = path.split_once('?') else {
        return false;
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "token" {
                let decoded = percent_decode(v);
                if decoded == login.password() {
                    return true;
                }
            }
        }
    }
    false
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn write_ctrl_frame(
    send: &mut wtransport::SendStream,
    kind: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut hdr = [0u8; 5];
    hdr[0] = kind;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    send.write_all(&hdr).await.map_err(|e| e.to_string())?;
    send.write_all(payload).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn handle_session(
    incoming: wtransport::endpoint::IncomingSession,
    s: AppState,
    login: Option<Arc<Login>>,
) -> Result<(), String> {
    let req = incoming.await.map_err(|e| e.to_string())?;
    if !check_token(req.path(), login.as_deref()) {
        req.forbidden().await;
        return Err("unauthorized webtransport token".into());
    }
    let conn = req.accept().await.map_err(|e| e.to_string())?;

    // Client opens one bidirectional stream for control messages (text commands & JSON).
    let (mut ctrl_send, mut ctrl_recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let client = s.hub.add_client(tx);
    log::info!("client {} connected via WebTransport (QUIC)", client.id);

    #[cfg(target_os = "macos")]
    crate::mac::wake_display();

    client.send(Out::Text(s.hub.hello()));
    if let Some(c) = s.hub.cursor.lock().clone() {
        client.send(Out::Bin(c));
    }

    let conn_writer = conn.clone();
    let writer = tokio::spawn(async move {
        let max_dgram = conn_writer.max_datagram_size().unwrap_or(0);
        while let Some(m) = rx.recv().await {
            match m {
                Out::Text(t) => {
                    if write_ctrl_frame(&mut ctrl_send, 0x00, t.as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Out::Bin(b) => {
                    // Send small Opus audio packets over unreliable QUIC datagrams (zero HoL).
                    if b.first() == Some(&0x02) && max_dgram > 0 && b.len() <= max_dgram {
                        let _ = conn_writer.send_datagram(b);
                        continue;
                    }
                    // Each video frame / binary payload gets its own unidirectional QUIC stream
                    // so loss on one frame never stalls delivery of subsequent frames.
                    let conn_u = conn_writer.clone();
                    tokio::spawn(async move {
                        if let Ok(opening) = conn_u.open_uni().await {
                            if let Ok(mut stream) = opening.await {
                                let _ = stream.write_all(&b).await;
                                let _ = stream.finish().await;
                            }
                        }
                    });
                }
            }
        }
    });

    let pinger = {
        let c = client.clone();
        let epoch = s.epoch;
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(500));
            loop {
                iv.tick().await;
                let t = epoch.elapsed().as_micros() as u64;
                c.send(Out::Text(format!("{{\"t\":\"ping\",\"s\":{t}}}")));
            }
        })
    };

    let mut rtts: VecDeque<u32> = VecDeque::new();
    let mut hdr = [0u8; 5];
    loop {
        if ctrl_recv.read_exact(&mut hdr).await.is_err() {
            break;
        }
        let kind = hdr[0];
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if len > (16 << 20) {
            break;
        }
        let mut buf = vec![0u8; len];
        if ctrl_recv.read_exact(&mut buf).await.is_err() {
            break;
        }
        if kind == 0x00 {
            if let Ok(text) = std::str::from_utf8(&buf) {
                handle_text(&s, &client, text, &mut rtts);
            }
        } else if kind == 0x01 {
            handle_binary(&s, &client, Bytes::from(buf));
        }
    }

    pinger.abort();
    writer.abort();
    send_input(&s.hub, &client, InputEvent::ReleaseAll);
    if let Some(tx) = &s.mic {
        let _ = tx.send(crate::mic::MicMsg::Stop(client.id));
    }
    s.hub.remove_client(client.id);
    log::info!("client {} disconnected (WebTransport)", client.id);
    Ok(())
}
