//! One connected browser: shows the game library, launches a game, then pumps that game's
//! video/audio/cursor out and mouse/keyboard in over a single WebSocket.

use crate::capture::{run_video, Ctl, VideoSink};
use crate::games::Game;
use crate::{audio, input, monitors, now_ms, udp, App};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::Notify;

type Out = UnboundedSender<Message>;

/// Where stream data goes: over UDP when the browser has that link up, otherwise over the WebSocket.
#[derive(Clone)]
struct Link {
    out: Out,
    slot: Arc<udp::LinkSlot>,
}

impl Link {
    fn media(&self, buf: Vec<u8>) {
        let udp = self.slot.link.lock().unwrap().clone();
        if let Some(udp) = udp {
            if udp.send(&buf) {
                return;
            }
        }
        let _ = self.out.send(Message::Binary(buf));
    }
}

fn send_json(out: &Out, v: serde_json::Value) {
    let _ = out.send(Message::Text(v.to_string()));
}

#[derive(Clone, Copy)]
struct Settings {
    codec: u8,
    fps: u32,
    max_bitrate: u32,
    adaptive: bool,
    /// Send true HDR when the PC's display is in HDR mode (the browser asks for it only on an HDR screen).
    hdr: bool,
    /// Switch the PC's own monitors off while streaming.
    screens_off: bool,
    /// Tallest picture to send, in lines. 0 = choose from the connection's speed.
    max_height: u32,
    /// Bitrate to begin at (what worked last time on this browser). 0 = not known.
    start_bitrate: u32,
}

/// Lowest bitrate the stream will go down to.
const MIN_BITRATE: u32 = 1000;

/// The picture size that still looks decent at a bitrate (kbit/s).
fn height_for(kbps: u32) -> u32 {
    match kbps {
        0..=2499 => 540,
        2500..=4999 => 720,
        5000..=8999 => 1080,
        9000..=13999 => 1440,
        _ => 100_000, // no limit: the game window's own size
    }
}

/// Flow control: the browser acknowledges every frame on arrival. Rising delay over the best-case
/// round trip means the link is saturated, so the bitrate comes down before latency builds up.
struct Flow {
    seq: u32,
    last_ack: u32,
    dropping: bool,
    need_key: bool,
    send_times: [f64; 1024],
    /// Whether each recent frame was acknowledged. Over UDP an overloaded line loses frames instead of delaying them.
    arrived: [bool; 1024],
    /// Frames up to here have been counted for loss; frames up to `tick_seq` were sent at least a second ago.
    counted: u32,
    tick_seq: u32,
    min_rtt: f64,
    min_rtt_next: f64,
    min_rtt_rotate: f64,
    delay: f64,
    last_decrease: f64,
    last_increase: f64,
    height_changed: f64,
    bitrate: u32,
    settings: Settings,
    bytes: u64,
    frames: u32,
    dropped: u32,
    encode_us: u64,
}

impl Flow {
    /// `carry` is the bitrate of the stream this one replaces (the same connection), if any.
    fn new(settings: Settings, carry: Option<u32>) -> Self {
        let max = settings.max_bitrate.max(MIN_BITRATE);
        let start = match (settings.adaptive, carry, settings.start_bitrate) {
            (false, _, _) => max,
            (true, Some(b), _) => b,
            (true, None, 0) => 8000, // unknown connection: begin in the middle and move from there
            (true, None, b) => b,
        }
        .clamp(MIN_BITRATE, max);
        Flow {
            seq: 0, last_ack: 0, dropping: false, need_key: true, send_times: [0.0; 1024], arrived: [false; 1024], counted: 0, tick_seq: 0,
            min_rtt: f64::MAX, min_rtt_next: f64::MAX, min_rtt_rotate: 0.0, delay: 0.0, last_decrease: 0.0, last_increase: 0.0, height_changed: now_ms(),
            bitrate: start, settings, bytes: 0, frames: 0, dropped: 0, encode_us: 0,
        }
    }

    /// The picture height limit to begin with.
    fn height(&self) -> u32 {
        if self.settings.max_height != 0 { self.settings.max_height } else { height_for(self.bitrate) }
    }

    fn set_bitrate(&mut self, kbps: u32, ctl: &Ctl) {
        self.bitrate = kbps.clamp(MIN_BITRATE, self.settings.max_bitrate.max(MIN_BITRATE));
        ctl.bitrate_kbps.store(self.bitrate, Ordering::Relaxed);
        if self.settings.max_height != 0 {
            return; // the player chose a size
        }
        // Follow the connection with the picture size too. Going smaller is quick; going bigger waits until the
        // bitrate is comfortably above the step, so the size does not flip back and forth.
        let (now, current, want) = (now_ms(), ctl.max_height.load(Ordering::Relaxed), height_for(self.bitrate));
        let change = if want < current {
            now - self.height_changed > 3000.0
        } else {
            want > current && now - self.height_changed > 15_000.0 && height_for((self.bitrate as f64 / 1.3) as u32) >= want
        };
        if change {
            ctl.max_height.store(want, Ordering::Relaxed);
            self.height_changed = now;
        }
    }

    /// Once a second: the share of frames sent over a second ago that never arrived. Lowers the bitrate when it is high.
    fn check_loss(&mut self, ctl: Option<&Ctl>) -> f64 {
        let (from, total) = (self.counted, self.tick_seq.wrapping_sub(self.counted));
        self.counted = self.tick_seq;
        self.tick_seq = self.seq;
        if total == 0 || total > 1000 {
            return 0.0;
        }
        let lost = (1..=total).filter(|i| !self.arrived[(from.wrapping_add(*i) & 1023) as usize]).count();
        let loss = lost as f64 / total as f64;
        if let (true, true, Some(ctl)) = (self.settings.adaptive, total >= 10, ctl) {
            if loss > 0.08 {
                self.set_bitrate((self.bitrate as f64 * 0.7) as u32, ctl);
                self.last_decrease = now_ms();
            } else if loss > 0.02 {
                self.last_decrease = now_ms(); // not clean enough to try a higher bitrate yet
            }
        }
        loss
    }

    fn on_ack(&mut self, n: u32, ctl: &Ctl) {
        if n.wrapping_sub(self.last_ack) < 0x8000_0000 {
            self.last_ack = n;
        }
        self.arrived[(n & 1023) as usize] = true;
        let now = now_ms();
        let rtt = now - self.send_times[(n & 1023) as usize];
        if !(0.0..10_000.0).contains(&rtt) {
            return;
        }
        if now - self.min_rtt_rotate > 10_000.0 {
            self.min_rtt = self.min_rtt_next;
            self.min_rtt_next = f64::MAX;
            self.min_rtt_rotate = now;
        }
        self.min_rtt = self.min_rtt.min(rtt);
        self.min_rtt_next = self.min_rtt_next.min(rtt);
        self.delay = self.delay * 0.9 + (rtt - self.min_rtt) * 0.1;
        if !self.settings.adaptive {
            return;
        }
        if self.delay > 40.0 && now - self.last_decrease > 700.0 {
            self.set_bitrate((self.bitrate as f64 * 0.75) as u32, ctl);
            self.last_decrease = now;
            self.delay = 20.0;
        } else if self.delay < 12.0 && now - self.last_decrease > 4000.0 && now - self.last_increase > 1000.0 && self.bitrate < self.settings.max_bitrate {
            self.set_bitrate((self.bitrate as f64 * 1.08) as u32 + 100, ctl);
            self.last_increase = now;
        }
    }
}

struct Sink {
    out: Out,
    link: Link,
    flow: Arc<Mutex<Flow>>,
    ctl: Arc<Ctl>,
    codec: u8,
    fps: u32,
}

impl VideoSink for Sink {
    fn format(&mut self, width: u32, height: u32, hdr: bool, window: (u32, u32)) {
        self.flow.lock().unwrap().need_key = true;
        let codec = match self.codec { 2 => "av1", 1 => "hevc", _ => "h264" };
        send_json(&self.out, json!({"t": "cfg", "codec": codec, "width": width, "height": height, "srcWidth": window.0, "srcHeight": window.1, "fps": self.fps, "hdr": hdr}));
    }

    fn frame(&mut self, data: &[u8], key: bool, capture_ms: f64, encode_us: u32) {
        let mut f = self.flow.lock().unwrap();
        let unacked = f.seq.wrapping_sub(f.last_ack);
        if f.dropping {
            // The network fell behind. Send nothing until the backlog has drained, then restart from a keyframe.
            f.dropped += 1;
            if unacked <= 2 {
                f.dropping = false;
                f.need_key = true;
                self.ctl.idr.store(true, Ordering::Relaxed);
            }
            return;
        }
        if unacked > (self.fps / 2).max(15) {
            f.dropping = true;
            f.dropped += 1;
            if f.settings.adaptive {
                let lower = (f.bitrate as f64 * 0.6) as u32;
                f.set_bitrate(lower, &self.ctl);
            }
            return;
        }
        if f.need_key {
            if !key {
                self.ctl.idr.store(true, Ordering::Relaxed);
                return;
            }
            f.need_key = false;
        }
        f.seq = f.seq.wrapping_add(1);
        let n = f.seq;
        let mut buf = Vec::with_capacity(16 + data.len());
        buf.push(1u8);
        buf.push(key as u8);
        buf.extend_from_slice(&((encode_us / 100).min(65535) as u16).to_le_bytes());
        buf.extend_from_slice(&n.to_le_bytes());
        buf.extend_from_slice(&capture_ms.to_le_bytes());
        buf.extend_from_slice(data);
        f.send_times[(n & 1023) as usize] = now_ms();
        f.arrived[(n & 1023) as usize] = false;
        f.bytes += data.len() as u64;
        f.frames += 1;
        f.encode_us += encode_us as u64;
        drop(f);
        if key {
            // A full frame must arrive whole, so it takes the reliable path; the frames after it use the fast one.
            let _ = self.link.out.send(Message::Binary(buf));
        } else {
            self.link.media(buf);
        }
    }

    fn log(&mut self, msg: &str) {
        println!("[{}]   {msg}", crate::clock());
    }
}

/// A running capture of one game window.
struct Stream {
    hwnd: isize,
    ctl: Arc<Ctl>,
    audio_stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Stream {
    fn stop(mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        self.audio_stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

struct Shared {
    out: Out,
    link: Link,
    settings: Mutex<Settings>,
    flow: Mutex<Arc<Mutex<Flow>>>,
    stream: Mutex<Option<Stream>>,
    /// Window that receives input and whose cursor is reported. 0 = none.
    target: AtomicIsize,
    /// Bumped whenever the user picks a game or stops; older background tasks then quit.
    generation: AtomicU64,
    closed: AtomicBool,
}

impl Shared {
    fn stop_stream(&self) {
        self.target.store(0, Ordering::Relaxed);
        input::release_all();
        if let Some(s) = self.stream.lock().unwrap().take() {
            s.stop();
        }
    }

    fn start_stream(&self, hwnd: isize, pid: u32) {
        // A stream that replaces another one (launcher to game, a new window, changed settings) keeps its bitrate.
        let carry = self.stream.lock().unwrap().is_some().then(|| self.flow.lock().unwrap().lock().unwrap().bitrate);
        self.stop_stream();
        let settings = *self.settings.lock().unwrap();
        let flow = Flow::new(settings, carry);
        let (bitrate, height) = (flow.bitrate, flow.height());
        let flow = Arc::new(Mutex::new(flow));
        *self.flow.lock().unwrap() = flow.clone();
        let ctl = Arc::new(Ctl { stop: AtomicBool::new(false), idr: AtomicBool::new(true), bitrate_kbps: AtomicU32::new(bitrate), max_height: AtomicU32::new(height) });
        let audio_stop = Arc::new(AtomicBool::new(false));

        input::game_has_focus(hwnd); // bring the game to the front (restores it if minimised)
        monitors::set_off(settings.screens_off);
        monitors::quiet(true);

        let sink = Box::new(Sink { out: self.out.clone(), link: self.link.clone(), flow, ctl: ctl.clone(), codec: settings.codec, fps: settings.fps });
        let video_ctl = ctl.clone();
        let video = std::thread::Builder::new().name("video".into()).spawn(move || run_video(hwnd, settings.codec, settings.fps, settings.hdr, video_ctl, sink)).unwrap();

        let (link, stop, audio_ctl) = (self.link.clone(), audio_stop.clone(), ctl.clone());
        let mut compressor = audio::Compressor::new();
        let audio = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                audio::run_audio(
                    pid,
                    stop,
                    Box::new(move |pcm| {
                        // On a slow connection full-quality sound would take most of the line: send it small instead.
                        if audio_ctl.bitrate_kbps.load(Ordering::Relaxed) < 6000 {
                            link.media(compressor.pack(pcm));
                            return;
                        }
                        let mut buf = Vec::with_capacity(8 + pcm.len());
                        buf.extend_from_slice(&[2, 2, 0, 0]);
                        buf.extend_from_slice(&audio::SAMPLE_RATE.to_le_bytes());
                        buf.extend_from_slice(pcm);
                        link.media(buf);
                    }),
                    Box::new(|m| println!("  {m}")),
                )
            })
            .unwrap();

        *self.stream.lock().unwrap() = Some(Stream { hwnd, ctl, audio_stop, threads: vec![video, audio] });
        self.target.store(hwnd, Ordering::Relaxed);
    }
}

/// Starts the game if needed, waits for its window, streams it, and follows it until it closes.
async fn play(shared: Arc<Shared>, game: Game, generation: u64) {
    let current = |s: &Shared| s.generation.load(Ordering::Relaxed) == generation && !s.closed.load(Ordering::Relaxed);
    let mut found = game.find_window();
    if found.is_none() {
        send_json(&shared.out, json!({"t": "state", "s": "starting", "name": game.name}));
        println!("[{}] starting {}", crate::clock(), game.name);
        if let Err(e) = game.launch() {
            monitors::set_off(false); monitors::quiet(false);
            send_json(&shared.out, json!({"t": "state", "s": "error", "msg": e}));
            return;
        }
        // While waiting for the game: if its launcher is showing a window instead (sign-in, an update, a question),
        // stream that window, so it can be dealt with from here. The game takes over as soon as it opens.
        let (mut shown, mut was_sign_in, mut tick, mut limit) = (None::<isize>, false, 0u32, 360u32);
        while tick < limit {
            tick += 1;
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !current(&shared) {
                return;
            }
            found = game.find_window();
            if found.is_some() {
                break;
            }
            if tick < 16 {
                continue;
            }
            match game.launcher_window() {
                Some((h, p, title)) => {
                    let title_low = title.to_lowercase();
                    let sign_in = ["login", "log in", "sign in"].iter().any(|w| title_low.contains(w));
                    if shown != Some(h) {
                        shown = Some(h);
                        limit = 1800; // someone is dealing with the launcher: allow 15 minutes
                        println!("[{}]   the launcher is showing \"{title}\" instead of the game: streaming that window", crate::clock());
                        let msg = if sign_in {
                            format!("{} on your PC is asking you to sign in. Sign in here; {} starts afterwards.", game.source, game.name)
                        } else {
                            format!("{} on your PC is showing its own window. If it asks for something, answer it here; {} starts afterwards.", game.source, game.name)
                        };
                        send_json(&shared.out, json!({"t": "state", "s": "attention", "msg": msg}));
                        shared.start_stream(h, p);
                    }
                    if was_sign_in && !sign_in {
                        println!("[{}]   the launcher is signed in again: starting {}", crate::clock(), game.name);
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        let _ = game.launch();
                    }
                    was_sign_in = sign_in;
                }
                None => {
                    if shown.take().is_some() {
                        shared.stop_stream();
                        if was_sign_in {
                            // The sign-in window closed: the launcher is signed in now, so ask it for the game again.
                            was_sign_in = false;
                            tokio::time::sleep(Duration::from_secs(4)).await;
                            let _ = game.launch();
                        }
                    }
                }
            }
        }
        if found.is_none() && shown.is_some() {
            shared.stop_stream();
        }
        if found.is_some() {
            tokio::time::sleep(Duration::from_millis(1500)).await; // let a splash screen give way to the real window
            found = game.find_window().or(found);
        }
    }
    let Some((mut hwnd, pid)) = found else {
        monitors::set_off(false); monitors::quiet(false);
        send_json(&shared.out, json!({"t": "state", "s": "error", "msg": format!("{} did not open a window. Its launcher may need attention on the PC (sign-in or an update).", game.name)}));
        return;
    };
    if !current(&shared) {
        return;
    }
    println!("[{}] streaming {}", crate::clock(), game.name);
    send_json(&shared.out, json!({"t": "state", "s": "playing", "id": game.id, "name": game.name}));
    shared.start_stream(hwnd, pid);

    let mut missing = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        if !current(&shared) {
            return;
        }
        match game.find_window() {
            None => {
                missing += 1;
                if missing >= 3 {
                    println!("[{}] {} closed", crate::clock(), game.name);
                    shared.stop_stream();
                    monitors::set_off(false); monitors::quiet(false);
                    send_json(&shared.out, json!({"t": "ended"}));
                    return;
                }
            }
            Some((h, p)) => {
                missing = 0;
                if h != hwnd {
                    hwnd = h; // the game replaced its window (launcher -> game, or a display-mode change)
                    shared.start_stream(h, p);
                }
            }
        }
    }
}

fn cursor_loop(shared: Arc<Shared>) {
    let (mut lx, mut ly, mut lv, mut lh) = (i32::MIN, 0, false, -1isize);
    let mut tick = 0u32;
    while !shared.closed.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(4));
        let target = shared.target.load(Ordering::Relaxed);
        if target == 0 {
            (lx, lh) = (i32::MIN, -1);
            continue;
        }
        tick += 1;
        let Some(c) = input::cursor_state() else { continue };
        let Some(bounds) = input::window_bounds(target) else { continue };
        if tick % 64 == 0 && input::game_is_foreground(target) {
            input::confine_cursor(target);
        }
        let inside = c.x >= bounds.left && c.x < bounds.right && c.y >= bounds.top && c.y < bounds.bottom;
        let (x, y, visible) = (c.x - bounds.left, c.y - bounds.top, c.visible && inside);
        if visible && c.handle != lh {
            lh = c.handle;
            if let Some(s) = input::cursor_shape(c.handle) {
                let mut buf = Vec::with_capacity(12 + s.rgba.len());
                buf.extend_from_slice(&[4, 0]);
                for v in [s.width, s.height, s.hot_x, s.hot_y] {
                    buf.extend_from_slice(&(v as u16).to_le_bytes());
                }
                buf.extend_from_slice(&[0, 0]);
                buf.extend_from_slice(&s.rgba);
                let _ = shared.out.send(Message::Binary(buf));
            }
        }
        if x != lx || y != ly || visible != lv {
            (lx, ly, lv) = (x, y, visible);
            let mut buf = vec![3u8, visible as u8];
            buf.extend_from_slice(&(x.clamp(-32768, 32767) as i16).to_le_bytes());
            buf.extend_from_slice(&(y.clamp(-32768, 32767) as i16).to_le_bytes());
            shared.link.media(buf);
        }
    }
}

fn games_json(app: &App) -> serde_json::Value {
    let list: Vec<_> = app
        .games()
        .iter()
        .map(|g| json!({"id": g.id, "name": g.name, "source": g.source, "art": g.art_kind(), "running": g.find_window().is_some()}))
        .collect();
    json!({"t": "games", "list": list})
}

fn on_binary(shared: &Shared, m: &[u8]) {
    let i16_at = |o: usize| i16::from_le_bytes([m[o], m[o + 1]]) as i32;
    if m.is_empty() {
        return;
    }
    if m[0] == 5 && m.len() >= 5 {
        let n = u32::from_le_bytes([m[1], m[2], m[3], m[4]]);
        let flow = shared.flow.lock().unwrap().clone();
        if let Some(s) = shared.stream.lock().unwrap().as_ref() {
            flow.lock().unwrap().on_ack(n, &s.ctl);
        }
        return;
    }
    let target = shared.target.load(Ordering::Relaxed);
    if target == 0 {
        return;
    }
    if !input::game_has_focus(target) {
        // Something else is in front (a notification popup held on to it once, and would not give way). The mouse
        // may still move, and click or scroll where the game's window is under it: that click brings the game to
        // the front, exactly as it would at the PC. Keys wait until then, so nothing is typed into another program.
        match m[0] {
            1 if m.len() >= 5 => input::mouse_move(i16_at(1), i16_at(3)),
            7 if m.len() >= 5 => input::mouse_to(target, u16::from_le_bytes([m[1], m[2]]) as i32, u16::from_le_bytes([m[3], m[4]]) as i32),
            2 if m.len() >= 3 && (m[2] == 0 || input::pointer_on_game(target)) => input::mouse_button(m[1], m[2] != 0),
            3 if m.len() >= 5 && input::pointer_on_game(target) => input::wheel(i16_at(1), i16_at(3)),
            _ => {}
        }
        return; // input only ever goes to the game
    }
    match m[0] {
        1 if m.len() >= 5 => input::mouse_move(i16_at(1), i16_at(3)),
        2 if m.len() >= 3 => input::mouse_button(m[1], m[2] != 0),
        3 if m.len() >= 5 => input::wheel(i16_at(1), i16_at(3)),
        4 if m.len() >= 4 => input::key(u16::from_le_bytes([m[1], m[2]]), m[3] != 0),
        7 if m.len() >= 5 => input::mouse_to(target, u16::from_le_bytes([m[1], m[2]]) as i32, u16::from_le_bytes([m[3], m[4]]) as i32),
        _ => {}
    }
}

fn read_settings(v: &serde_json::Value, max: u32, s: &mut Settings) {
    if let Some(c) = v["codec"].as_str() {
        s.codec = match c { "av1" => 2, "hevc" => 1, _ => 0 };
    }
    if let Some(f) = v["fps"].as_u64() {
        s.fps = (f as u32).clamp(15, 240);
    }
    if let Some(b) = v["bitrate"].as_u64() {
        s.max_bitrate = (b as u32).clamp(MIN_BITRATE, max);
    }
    if let Some(h) = v["height"].as_u64() {
        s.max_height = if h == 0 { 0 } else { (h as u32).clamp(360, 100_000) };
    }
    if let Some(b) = v["startBitrate"].as_u64() {
        s.start_bitrate = (b as u32).min(max);
    }
    if let Some(a) = v["adaptive"].as_bool() {
        s.adaptive = a;
    }
    if let Some(h) = v["hdr"].as_bool() {
        s.hdr = h;
    }
    if let Some(o) = v["screensOff"].as_bool() {
        s.screens_off = o;
    }
}

pub async fn run(socket: WebSocket, app: Arc<App>, from: String) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();

    // A new connection replaces the previous one.
    let kick = Arc::new(Notify::new());
    if let Some(old) = app.active.lock().unwrap().replace(kick.clone()) {
        old.notify_one();
    }
    println!("[{}] client connected from {from}", crate::clock());

    // The UDP fast path attaches here once the browser connects it and presents this one-time token.
    let (udp_tx, mut udp_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let slot = Arc::new(udp::LinkSlot { link: Mutex::new(None), inbound: udp_tx });
    let token = crate::random_token();
    app.udp_tokens.lock().unwrap().insert(token.clone(), Arc::downgrade(&slot));

    let settings = Settings { codec: 0, fps: 60, max_bitrate: 20000, adaptive: true, hdr: false, screens_off: false, max_height: 0, start_bitrate: 0 };
    let shared = Arc::new(Shared {
        out: out.clone(),
        link: Link { out: out.clone(), slot: slot.clone() },
        settings: Mutex::new(settings),
        flow: Mutex::new(Arc::new(Mutex::new(Flow::new(settings, None)))),
        stream: Mutex::new(None),
        target: AtomicIsize::new(0),
        generation: AtomicU64::new(0),
        closed: AtomicBool::new(false),
    });

    let sender = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if ws_tx.send(m).await.is_err() {
                break;
            }
        }
    });
    let cursor = {
        let s = shared.clone();
        std::thread::spawn(move || cursor_loop(s))
    };
    let stats = {
        let s = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if s.target.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let ctl = s.stream.lock().unwrap().as_ref().map(|st| st.ctl.clone()); // taken before the flow lock, never inside it
                let flow = s.flow.lock().unwrap().clone();
                let mut f = flow.lock().unwrap();
                let enc = if f.frames > 0 { f.encode_us as f64 / f.frames as f64 / 1000.0 } else { 0.0 };
                let loss = f.check_loss(ctl.as_deref());
                send_json(&s.out, json!({"t": "stat", "kbps": f.bytes * 8 / 1000, "target": f.bitrate, "fps": f.frames, "loss": (loss * 100.0).round(), "dropped": f.dropped, "encMs": enc, "queueMs": f.delay}));
                (f.bytes, f.frames, f.dropped, f.encode_us) = (0, 0, 0, 0);
            }
        })
    };

    send_json(&out, games_json(&app));
    if app.udp_ready.load(Ordering::Relaxed) {
        send_json(&out, json!({"t": "udp", "token": token}));
    }

    loop {
        let msg = tokio::select! {
            m = ws_rx.next() => m,
            _ = kick.notified() => {
                // Opened somewhere else: tell this browser, so it waits for a click instead of taking the PC straight back.
                send_json(&out, json!({"t": "taken"}));
                tokio::time::sleep(Duration::from_millis(300)).await;
                None
            }
            d = udp_rx.recv() => {
                if let Some(d) = d {
                    if d.first() == Some(&udp::LINK_LOST) {
                        // Packets in flight are gone: restart the picture from a full frame on the WebSocket.
                        let flow = shared.flow.lock().unwrap().clone();
                        flow.lock().unwrap().need_key = true;
                        if let Some(s) = shared.stream.lock().unwrap().as_ref() {
                            s.ctl.idr.store(true, Ordering::Relaxed);
                        }
                    } else {
                        on_binary(&shared, &d);
                    }
                }
                continue;
            }
        };
        let Some(Ok(msg)) = msg else { break };
        match msg {
            Message::Binary(b) => on_binary(&shared, &b),
            Message::Text(t) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
                match v["t"].as_str().unwrap_or("") {
                    "ping" => send_json(&out, json!({"t": "pong", "c": v["c"], "h": now_ms()})),
                    "games" => send_json(&out, games_json(&app)),
                    "log" => {
                        let text: String = v["m"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(200).collect();
                        println!("[{}]   browser: {text}", crate::clock());
                    }
                    "idr" => {
                        let flow = shared.flow.lock().unwrap().clone();
                        flow.lock().unwrap().need_key = true;
                        if let Some(s) = shared.stream.lock().unwrap().as_ref() {
                            s.ctl.idr.store(true, Ordering::Relaxed);
                        }
                    }
                    "release" => input::release_all(),
                    "play" => {
                        read_settings(&v, app.max_bitrate, &mut shared.settings.lock().unwrap());
                        let generation = shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
                        tokio::task::block_in_place(|| shared.stop_stream());
                        match app.games().into_iter().find(|g| Some(g.id.as_str()) == v["id"].as_str()) {
                            Some(game) => {
                                tokio::spawn(play(shared.clone(), game, generation));
                            }
                            None => send_json(&out, json!({"t": "state", "s": "error", "msg": "That game is no longer installed."})),
                        }
                    }
                    "set" => {
                        read_settings(&v, app.max_bitrate, &mut shared.settings.lock().unwrap());
                        let hwnd = shared.stream.lock().unwrap().as_ref().map(|s| s.hwnd);
                        if let Some(hwnd) = hwnd {
                            let mut pid = 0u32;
                            unsafe {
                                windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(windows::Win32::Foundation::HWND(hwnd as *mut _), Some(&mut pid));
                            }
                            tokio::task::block_in_place(|| shared.start_stream(hwnd, pid));
                        }
                    }
                    "stop" => {
                        shared.generation.fetch_add(1, Ordering::Relaxed);
                        tokio::task::block_in_place(|| shared.stop_stream());
                        monitors::set_off(false); monitors::quiet(false);
                        send_json(&out, games_json(&app));
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    app.udp_tokens.lock().unwrap().remove(&token);
    *slot.link.lock().unwrap() = None;
    shared.closed.store(true, Ordering::Relaxed);
    shared.generation.fetch_add(1, Ordering::Relaxed);
    tokio::task::block_in_place(|| shared.stop_stream());
    monitors::set_off(false); monitors::quiet(false);
    stats.abort();
    sender.abort();
    let _ = tokio::task::spawn_blocking(move || cursor.join()).await;
    {
        let mut active = app.active.lock().unwrap();
        if active.as_ref().is_some_and(|k| Arc::ptr_eq(k, &kick)) {
            *active = None;
        }
    }
    println!("[{}] client disconnected ({from})", crate::clock());
}
