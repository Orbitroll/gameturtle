//! Test tool (not shipped): signs in like a browser, starts a game and checks what arrives over the UDP fast path.
//! usage: PFO_TEST_PW=... udpprobe <http base, e.g. http://localhost:8481> <https host:port for UDP> <game name>
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (base, udp_host, game) = (&args[1], &args[2], &args[3]);
    let pw = std::env::var("PFO_TEST_PW").unwrap();
    let _ = rustls::crypto::ring::default_provider().install_default();

    let login = reqwest::Client::new().post(format!("{base}/api/login")).header("Origin", base.as_str()).json(&serde_json::json!({"password": pw})).send().await.unwrap();
    let cookie = login.headers().get("set-cookie").expect("sign-in failed").to_str().unwrap().split(';').next().unwrap().to_string();

    let mut req = format!("{}/ws", base.replacen("http", "ws", 1)).into_client_request().unwrap();
    req.headers_mut().insert("Cookie", cookie.parse().unwrap());
    req.headers_mut().insert("Origin", base.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.expect("websocket");

    let (mut token, mut id) = (None::<String>, None::<String>);
    while token.is_none() || id.is_none() {
        let Some(Ok(Message::Text(t))) = ws.next().await else { continue };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        match v["t"].as_str() {
            Some("udp") => token = v["token"].as_str().map(str::to_string),
            Some("games") => id = v["list"].as_array().unwrap().iter().find(|g| g["name"] == game.as_str()).map(|g| g["id"].as_str().unwrap().to_string()),
            _ => {}
        }
    }
    println!("signed in; got UDP token; game id {}", id.as_ref().unwrap());

    let client = wtransport::Endpoint::client(wtransport::ClientConfig::builder().with_bind_default().with_native_certs().build()).unwrap();
    let conn = client.connect(format!("https://{udp_host}/wt")).await.expect("WebTransport connect");
    let (mut tx, mut rx) = conn.open_bi().await.unwrap().await.unwrap();
    tx.write_all(token.unwrap().as_bytes()).await.unwrap();
    let mut reply = [0u8; 2];
    rx.read_exact(&mut reply).await.unwrap();
    println!("UDP link: {} (max datagram {:?})", String::from_utf8_lossy(&reply), conn.max_datagram_size());

    ws.send(Message::Text(serde_json::json!({"t": "play", "id": id.unwrap(), "codec": args.get(4).map(String::as_str).unwrap_or("h264"), "hdr": args.get(5).is_some_and(|h| h == "hdr"), "screensOff": false, "fps": 60, "bitrate": 20000, "adaptive": true,
        "height": std::env::var("PFO_TEST_HEIGHT").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0),
        "startBitrate": std::env::var("PFO_TEST_START").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0)}).to_string())).await.unwrap();

    let (mut ws_video, mut ws_audio, mut ws_other) = (0u32, 0u32, 0u32);
    let (mut datagrams, mut parity, mut video, mut keys, mut audio, mut small, mut bytes) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u64);
    let mut partial: HashMap<u32, (usize, usize, Vec<Option<Vec<u8>>>)> = HashMap::new();
    let mut first_video = None;
    let mut dump = args.get(6).map(|p| std::fs::File::create(p).unwrap());
    let start = Instant::now();
    let seconds = 12;
    while start.elapsed() < Duration::from_secs(seconds) {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            m = ws.next() => match m {
                Some(Ok(Message::Binary(b))) => match b[0] {
                    1 => {
                        // Full frames arrive here; they belong in the dump and are acknowledged like the rest.
                        ws_video += 1;
                        if let Some(f) = dump.as_mut() { use std::io::Write; f.write_all(&b[16..]).unwrap(); }
                        let mut ack = vec![5u8];
                        ack.extend_from_slice(&b[4..8]);
                        let _ = conn.send_datagram(ack);
                    }
                    2 => ws_audio += 1,
                    _ => ws_other += 1,
                },
                Some(Ok(Message::Text(t))) => { if t.contains("\"state\"") || t.contains("\"cfg\"") { println!("  ws: {t}"); } }
                _ => {}
            },
            d = conn.receive_datagram() => {
                let d = d.expect("datagram").payload();
                datagrams += 1;
                bytes += d.len() as u64;
                match d[0] {
                    0 => small += 1,
                    2 => parity += 1,
                    1 => {
                        let id = u32::from_le_bytes(d[1..5].try_into().unwrap());
                        let index = u16::from_le_bytes(d[5..7].try_into().unwrap()) as usize;
                        let count = u16::from_le_bytes(d[7..9].try_into().unwrap()) as usize;
                        let len = u32::from_le_bytes(d[9..13].try_into().unwrap()) as usize;
                        let e = partial.entry(id).or_insert((0, len, vec![None; count]));
                        if e.2[index].is_none() { e.2[index] = Some(d[13..].to_vec()); e.0 += 1; }
                        if e.0 == count {
                            let (_, len, chunks) = partial.remove(&id).unwrap();
                            let whole: Vec<u8> = chunks.into_iter().flatten().flatten().collect();
                            assert_eq!(whole.len(), len, "reassembled length");
                            match whole[0] {
                                1 => {
                                    video += 1;
                                    keys += (whole[1] & 1) as u32;
                                    if let Some(f) = dump.as_mut() { use std::io::Write; f.write_all(&whole[16..]).unwrap(); }
                                    first_video.get_or_insert(start.elapsed());
                                    let mut ack = vec![5u8];
                                    ack.extend_from_slice(&whole[4..8]);
                                    let _ = conn.send_datagram(ack);
                                }
                                2 => audio += 1,
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    ws.send(Message::Text("{\"t\":\"stop\"}".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    println!("over UDP in {seconds} s: {datagrams} packets ({parity} repair), {:.1} Mbit/s", bytes as f64 * 8.0 / seconds as f64 / 1e6);
    println!("  video frames {video} ({keys} full frames), first after {:?}; audio blocks {audio}; small messages {small}; incomplete {}", first_video, partial.len());
    println!("over WebSocket meanwhile: video {ws_video}, audio {ws_audio}, other {ws_other}");
    println!("link round trip: {:?}", conn.rtt());
}
