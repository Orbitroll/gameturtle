//! The fast path: video, sound and mouse movement over UDP (WebTransport / QUIC datagrams) instead of the
//! WebSocket. A lost packet then costs one small repair instead of stalling everything behind it.
//! The WebSocket stays open for control messages and remains the fallback when UDP is not available.

use crate::App;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use wtransport::{Endpoint, Identity, ServerConfig};

/// Payload bytes per packet. Small enough for any path, including Tailscale's 1280-byte tunnel.
const CHUNK: usize = 1000;
/// One repair packet is added for every this many data packets; it can rebuild any single lost one.
const GROUP: usize = 8;
/// Sent to the session when the UDP link goes away.
pub const LINK_LOST: u8 = 0xFF;

/// Where a browser session's UDP link is attached once it has connected and proven who it is.
pub struct LinkSlot {
    pub link: Mutex<Option<Arc<UdpLink>>>,
    /// Packets from the browser (mouse movement, frame acknowledgements).
    pub inbound: UnboundedSender<Vec<u8>>,
}

pub struct UdpLink {
    conn: wtransport::Connection,
    next_id: AtomicU32,
}

impl UdpLink {
    /// Sends one message. Large ones are split into packets, with repair packets added. False = not sent.
    pub fn send(&self, msg: &[u8]) -> bool {
        if msg.len() <= CHUNK {
            let mut d = Vec::with_capacity(1 + msg.len());
            d.push(0);
            d.extend_from_slice(msg);
            return self.conn.send_datagram(d).is_ok();
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let count = msg.len().div_ceil(CHUNK);
        if count > u16::MAX as usize {
            return false;
        }
        let header = |kind: u8, index: usize| {
            let mut d = Vec::with_capacity(13 + CHUNK);
            d.push(kind);
            d.extend_from_slice(&id.to_le_bytes());
            d.extend_from_slice(&(index as u16).to_le_bytes());
            d.extend_from_slice(&(count as u16).to_le_bytes());
            d.extend_from_slice(&(msg.len() as u32).to_le_bytes());
            d
        };
        for (group, chunks) in msg.chunks(CHUNK * GROUP).enumerate() {
            let mut parity = [0u8; CHUNK];
            for (i, chunk) in chunks.chunks(CHUNK).enumerate() {
                let mut d = header(1, group * GROUP + i);
                d.extend_from_slice(chunk);
                if self.conn.send_datagram(d).is_err() {
                    return false;
                }
                for (p, b) in parity.iter_mut().zip(chunk) {
                    *p ^= b;
                }
            }
            let mut d = header(2, group);
            d.extend_from_slice(&parity);
            if self.conn.send_datagram(d).is_err() {
                return false;
            }
        }
        true
    }
}

async fn config(cert: &PathBuf, key: &PathBuf, port: u16) -> Result<ServerConfig, String> {
    let identity = Identity::load_pemfiles(cert, key).await.map_err(|e| format!("certificate: {e}"))?;
    Ok(ServerConfig::builder()
        .with_bind_default(port)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10)))
        .map_err(|_| "timeout".to_string())?
        .build())
}

/// Listens on the same port number as the web server, but UDP. `files` returns the certificate files in use now.
pub async fn run(app: Arc<App>, port: u16, files: impl Fn() -> (PathBuf, PathBuf) + Send + 'static) {
    let (mut cert, key) = files();
    let endpoint = match config(&cert, &key, port).await.and_then(|c| Endpoint::server(c).map_err(|e| e.to_string())) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            println!("UDP fast path is off ({e}); streaming uses the WebSocket.");
            return;
        }
    };
    app.udp_ready.store(true, Ordering::Relaxed);

    // Pick up a new or renewed certificate.
    {
        let endpoint = endpoint.clone();
        let stamp = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let mut loaded = stamp(&cert);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let (c, k) = files();
                if c != cert || stamp(&c) != loaded {
                    if let Ok(new) = config(&c, &k, port).await {
                        if endpoint.reload_config(new, false).is_ok() {
                            (cert, loaded) = (c.clone(), stamp(&c));
                            let _ = k;
                        }
                    }
                }
            }
        });
    }

    loop {
        let incoming = endpoint.accept().await;
        tokio::spawn(handle(app.clone(), incoming));
    }
}

async fn handle(app: Arc<App>, incoming: wtransport::endpoint::IncomingSession) {
    let Ok(request) = incoming.await else { return };
    if request.path() != "/wt" {
        request.not_found().await;
        return;
    }
    let Ok(conn) = request.accept().await else { return };

    // The browser proves which signed-in session it belongs to with the one-time token it got over the WebSocket.
    let Ok(Ok((mut tx, mut rx))) = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi()).await else { return };
    let mut token = [0u8; 64];
    if !matches!(tokio::time::timeout(Duration::from_secs(5), rx.read_exact(&mut token)).await, Ok(Ok(()))) {
        return;
    }
    let token = String::from_utf8_lossy(&token).to_string();
    let slot = app.udp_tokens.lock().unwrap().get(&token).and_then(|w| w.upgrade());
    let Some(slot) = slot else { return };
    if conn.max_datagram_size().unwrap_or(0) < CHUNK + 16 {
        let _ = tx.write_all(b"no").await;
        return;
    }

    let link = Arc::new(UdpLink { conn: conn.clone(), next_id: AtomicU32::new(0) });
    *slot.link.lock().unwrap() = Some(link.clone());
    let _ = tx.write_all(b"ok").await;
    println!("[{}]   UDP fast path connected", crate::clock());

    while let Ok(d) = conn.receive_datagram().await {
        if slot.inbound.send(d.payload().to_vec()).is_err() {
            break;
        }
    }

    let mut current = slot.link.lock().unwrap();
    if current.as_ref().is_some_and(|l| Arc::ptr_eq(l, &link)) {
        *current = None;
        let _ = slot.inbound.send(vec![LINK_LOST]);
        println!("[{}]   UDP fast path closed; using the WebSocket", crate::clock());
    }
}
