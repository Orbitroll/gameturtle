//! Play From Outside: stream a game on this PC to a browser with low latency.
//! One program: game library, game-window capture, NVIDIA encoding, HTTPS server, sign-in, certificates.

mod acme;
mod audio;
mod capture;
mod games;
mod hdr;
mod input;
mod monitors;
mod nvenc;
mod nvenc_layout;
mod session;
mod udp;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Notify;

static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since the program started; the shared clock for latency measurements.
pub fn now_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// Local wall-clock time for log lines.
/// 64 hex characters of fresh randomness.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    let _ = SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn clock() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase", default)]
pub struct Config {
    pub port: u16,
    /// Plain-http listener bound to this PC only (127.0.0.1), for local testing. 0 = off.
    pub dev_http_port: u16,
    pub password_hash: Option<String>,
    /// Optional certificate files of your own. Otherwise Let's Encrypt (get-cert) or a self-signed one is used.
    pub cert_pem_path: Option<String>,
    pub key_pem_path: Option<String>,
    /// Name with a Let's Encrypt certificate (set by "pfo-host get-cert").
    pub domain: Option<String>,
    pub acme_tos_agreed: bool,
    pub acme_staging: bool,
    pub max_bitrate_kbps: u32,
    /// Games to show in addition to the ones found automatically.
    pub games: Vec<games::CustomGame>,
}

impl Default for Config {
    fn default() -> Self {
        Config { port: 8443, dev_http_port: 0, password_hash: None, cert_pem_path: None, key_pem_path: None, domain: None, acme_tos_agreed: false, acme_staging: false, max_bitrate_kbps: 80000, games: Vec::new() }
    }
}

impl Config {
    fn load(dir: &Path) -> Config {
        std::fs::read_to_string(dir.join("config.json")).ok().and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()).unwrap_or_default()
    }
    fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::write(dir.join("config.json"), serde_json::to_string_pretty(self).unwrap()).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------- sign-in

const COOKIE: &str = "pfo_session";
const SESSION_HOURS: u64 = 12;
const PBKDF2_ITERATIONS: u32 = 600_000;

fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    SystemRandom::new().fill(&mut salt).unwrap();
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(PBKDF2_ITERATIONS).unwrap(), &salt, password.as_bytes(), &mut out);
    format!("pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}", STANDARD.encode(salt), STANDARD.encode(out))
}

fn verify_password(password: &str, stored: &str) -> bool {
    let p: Vec<&str> = stored.split('$').collect();
    if p.len() != 4 {
        return false;
    }
    let (Ok(iterations), Ok(salt), Ok(hash)) = (p[1].parse::<u32>(), STANDARD.decode(p[2]), STANDARD.decode(p[3])) else { return false };
    let Some(iterations) = NonZeroU32::new(iterations) else { return false };
    ring::pbkdf2::verify(ring::pbkdf2::PBKDF2_HMAC_SHA256, iterations, &salt, password.as_bytes(), &hash).is_ok()
}

#[derive(Default)]
struct Guard {
    /// Signed-in browsers: a hash of the cookie's value and when it ends (seconds since 1970). Kept in a file, so a
    /// restart of the server does not sign anyone out; only hashes are stored, so the file cannot be used as a cookie.
    sessions: HashMap<String, u64>,
    file: Option<PathBuf>,
    failures: HashMap<String, (u32, Option<Instant>)>,
    recent_failures: VecDeque<Instant>,
    global_lock: Option<Instant>,
}

impl Guard {
    /// 5 wrong passwords from one address lock it out for 15 minutes; 30 wrong in an hour from anywhere lock sign-in for everyone.
    fn locked_for(&self, ip: &str) -> u64 {
        let now = Instant::now();
        let until = [self.global_lock, self.failures.get(ip).and_then(|f| f.1)].into_iter().flatten().max();
        until.filter(|u| *u > now).map(|u| (u - now).as_secs() + 1).unwrap_or(0)
    }

    fn fail(&mut self, ip: &str) {
        let now = Instant::now();
        let f = self.failures.entry(ip.to_string()).or_insert((0, None));
        f.0 += 1;
        if f.0 >= 5 {
            *f = (0, Some(now + Duration::from_secs(900)));
        }
        self.recent_failures.push_back(now);
        while self.recent_failures.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(3600)) {
            self.recent_failures.pop_front();
        }
        if self.recent_failures.len() >= 30 {
            self.global_lock = Some(now + Duration::from_secs(900));
            self.recent_failures.clear();
        }
        if self.failures.len() > 10_000 {
            self.failures.clear();
        }
    }

    fn load(file: PathBuf) -> Guard {
        let sessions: HashMap<String, u64> = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let now = unix_now();
        Guard { sessions: sessions.into_iter().filter(|(_, exp)| *exp > now).collect(), file: Some(file), ..Default::default() }
    }

    fn save(&self) {
        if let Some(file) = &self.file {
            let _ = std::fs::write(file, serde_json::to_string(&self.sessions).unwrap_or_default());
        }
    }

    fn key(token: &str) -> String {
        STANDARD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()))
    }

    fn has(&self, token: &str) -> bool {
        self.sessions.get(&Self::key(token)).is_some_and(|exp| *exp > unix_now())
    }

    fn end_session(&mut self, token: &str) {
        if self.sessions.remove(&Self::key(token)).is_some() {
            self.save();
        }
    }

    fn new_session(&mut self) -> String {
        let now = unix_now();
        self.sessions.retain(|_, exp| *exp > now);
        let mut raw = [0u8; 32];
        SystemRandom::new().fill(&mut raw).unwrap();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        self.sessions.insert(Self::key(&token), now + SESSION_HOURS * 3600);
        self.save();
        token
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------- web server

pub struct App {
    config: Config,
    guard: Mutex<Guard>,
    pub max_bitrate: u32,
    /// The connected player, if any; a new connection replaces it.
    pub active: Mutex<Option<Arc<Notify>>>,
    /// One-time tokens that let a signed-in browser session attach its UDP link.
    pub udp_tokens: Mutex<HashMap<String, std::sync::Weak<udp::LinkSlot>>>,
    pub udp_ready: std::sync::atomic::AtomicBool,
    /// Tile pictures already read from disk, by game id.
    art: Mutex<HashMap<String, Option<(&'static str, Arc<Vec<u8>>)>>>,
}

impl App {
    pub fn games(&self) -> Vec<games::Game> {
        games::detect(&self.config.games)
    }
}

#[derive(Clone)]
struct Web {
    app: Arc<App>,
    https: bool,
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    let all = headers.get(header::COOKIE)?.to_str().ok()?;
    all.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == COOKIE).map(|(_, v)| v.to_string())
}

fn signed_in(web: &Web, headers: &HeaderMap) -> bool {
    cookie(headers).is_some_and(|t| web.app.guard.lock().unwrap().has(&t))
}

/// The request must come from our own page (stops other websites driving the socket or the sign-in).
fn same_origin(headers: &HeaderMap) -> bool {
    let (Some(origin), Some(host)) = (headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()), headers.get(header::HOST).and_then(|v| v.to_str().ok())) else { return false };
    origin.split_once("://").is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host))
}

fn page(content_type: &'static str, body: &'static str) -> Response {
    let mut r = (StatusCode::OK, body).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'"));
    r
}

async fn index(State(web): State<Web>, headers: HeaderMap) -> Response {
    if signed_in(&web, &headers) {
        page("text/html; charset=utf-8", include_str!("../../web/index.html"))
    } else {
        page("text/html; charset=utf-8", include_str!("../../web/login.html"))
    }
}

async fn script(State(web): State<Web>, headers: HeaderMap, uri: axum::http::Uri) -> Response {
    if !signed_in(&web, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match uri.path() {
        "/client.js" => page("text/javascript", include_str!("../../web/client.js")),
        _ => page("text/javascript", include_str!("../../web/pcm-worklet.js")),
    }
}

async fn art(State(web): State<Web>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if !signed_in(&web, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let cached = web.app.art.lock().unwrap().get(&id).cloned();
    let picture = match cached {
        Some(p) => p,
        None => {
            let app = web.app.clone();
            let wanted = id.clone();
            let found = tokio::task::spawn_blocking(move || app.games().into_iter().find(|g| g.id == wanted).and_then(|g| g.artwork())).await.ok().flatten();
            let entry = found.map(|(kind, bytes)| (kind, Arc::new(bytes)));
            web.app.art.lock().unwrap().insert(id, entry.clone());
            entry
        }
    };
    match picture {
        Some((kind, bytes)) => (
            [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "private, max-age=86400"), (header::HeaderName::from_static("x-content-type-options"), "nosniff")],
            bytes.as_ref().clone(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

async fn login(State(web): State<Web>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Option<axum::Json<LoginBody>>) -> Response {
    let ip = addr.ip().to_string();
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let wait = web.app.guard.lock().unwrap().locked_for(&ip);
    if wait > 0 {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, wait.to_string())]).into_response();
    }
    let Some(axum::Json(body)) = body else { return StatusCode::BAD_REQUEST.into_response() };
    let stored = web.app.config.password_hash.clone().unwrap_or_default();
    let ok = tokio::task::spawn_blocking(move || verify_password(&body.password, &stored)).await.unwrap_or(false);
    if !ok {
        web.app.guard.lock().unwrap().fail(&ip);
        println!("[{}] FAILED sign-in from {ip}", clock());
        tokio::time::sleep(Duration::from_millis(500)).await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    println!("[{}] sign-in from {ip}", clock());
    let token = web.app.guard.lock().unwrap().new_session();
    let cookie = format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}", SESSION_HOURS * 3600, if web.https { "; Secure" } else { "" });
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

async fn logout(State(web): State<Web>, headers: HeaderMap) -> Response {
    if same_origin(&headers) {
        if let Some(t) = cookie(&headers) {
            web.app.guard.lock().unwrap().end_session(&t);
        }
    }
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, format!("{COOKIE}=; Path=/; Max-Age=0"))]).into_response()
}

async fn socket(State(web): State<Web>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if !signed_in(&web, &headers) || !same_origin(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let app = web.app.clone();
    ws.max_message_size(64 * 1024).on_upgrade(move |s| session::run(s, app, addr.ip().to_string()))
}

fn router(web: Web) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/style.css", get(|| async { page("text/css", include_str!("../../web/style.css")) }))
        .route("/login.js", get(|| async { page("text/javascript", include_str!("../../web/login.js")) }))
        .route("/client.js", get(script))
        .route("/pcm-worklet.js", get(script))
        .route("/art/:id", get(art))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/ws", get(socket))
        .with_state(web)
}

// ---------------------------------------------------------------- certificates

struct CertFiles {
    cert: PathBuf,
    key: PathBuf,
    lets_encrypt: bool,
}

/// Your own files if configured, else the Let's Encrypt certificate, else a self-signed one (created on first run).
fn cert_files(cfg: &Config, data: &Path) -> Result<CertFiles, String> {
    if let (Some(c), Some(k)) = (&cfg.cert_pem_path, &cfg.key_pem_path) {
        return Ok(CertFiles { cert: c.into(), key: k.into(), lets_encrypt: false });
    }
    if acme::cert_path(data).is_file() && acme::key_path(data).is_file() {
        return Ok(CertFiles { cert: acme::cert_path(data), key: acme::key_path(data), lets_encrypt: true });
    }
    let (cert, key) = (data.join("selfsigned-cert.pem"), data.join("selfsigned-key.pem"));
    if !cert.is_file() || !key.is_file() {
        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).map_err(|e| e.to_string())?;
        std::fs::write(&cert, made.cert.pem()).map_err(|e| e.to_string())?;
        std::fs::write(&key, made.key_pair.serialize_pem()).map_err(|e| e.to_string())?;
    }
    Ok(CertFiles { cert, key, lets_encrypt: false })
}

/// TLS settings limited to HTTP/1.1: the stream is a WebSocket, and one protocol keeps the origin checks simple.
fn tls_config(cert: &Path, key: &Path) -> Result<Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs = CertificateDer::pem_file_iter(cert).and_then(|i| i.collect::<Result<Vec<_>, _>>()).map_err(|e| format!("certificate file: {e}"))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("key file: {e}"))?;
    let mut config = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(certs, key).map_err(|e| format!("certificate: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn modified(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Picks up a new certificate without a restart, and renews the Let's Encrypt one every 60 days (it lasts 90).
async fn certificate_keeper(tls: RustlsConfig, cfg: Config, data: PathBuf, mut loaded: Option<SystemTime>) {
    let mut last_try: Option<Instant> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let le = acme::cert_path(&data);
        let stamp = modified(&le);
        if cfg.cert_pem_path.is_none() && stamp.is_some() && stamp != loaded {
            match tls_config(&le, &acme::key_path(&data)) {
                Ok(config) => {
                    tls.reload_from_config(config);
                    loaded = stamp;
                    println!("[{}] certificate loaded (Let's Encrypt)", clock());
                }
                Err(e) => println!("[{}] could not load the new certificate: {e}", clock()),
            }
        }
        let age = stamp.and_then(|s| s.elapsed().ok());
        let due = age.is_some_and(|a| a > Duration::from_secs(60 * 86400));
        // Settings may have been changed by "get-cert" while we run, so read them fresh.
        let live = Config::load(&data);
        if let (true, true, Some(domain)) = (due, live.acme_tos_agreed, live.domain.clone()) {
            if last_try.map_or(true, |t| t.elapsed() > Duration::from_secs(12 * 3600)) {
                last_try = Some(Instant::now());
                println!("[{}] renewing the certificate for {domain}", clock());
                if let Err(e) = acme::issue(&domain, &data, live.acme_staging, &|m| println!("  {m}")).await {
                    println!("[{}] renewal failed: {e}", clock());
                }
            }
        }
    }
}

// ---------------------------------------------------------------- commands

fn prompt(label: &str) -> String {
    use std::io::Write;
    print!("{label}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_string()
}

async fn get_cert(args: &[String], mut cfg: Config, data: &Path) -> Result<(), String> {
    let staging = args.iter().any(|a| a == "--staging");
    let mut domain = args.iter().find(|a| !a.starts_with("--")).cloned().or(cfg.domain.clone()).unwrap_or_default();
    if domain.is_empty() {
        domain = prompt("Name for the certificate (for example play.example.com): ");
    }
    if domain.is_empty() {
        return Err("No name given.".into());
    }
    if !cfg.acme_tos_agreed {
        println!("Let's Encrypt Subscriber Agreement: {}", acme::terms_url(staging).await?);
        if !prompt("Type yes to agree to it: ").eq_ignore_ascii_case("yes") {
            return Err("Not agreed.".into());
        }
    }
    if !acme::token_path(data).is_file() {
        println!("A Cloudflare API token is needed (dashboard > My Profile > API Tokens > Create Token >");
        println!("\"Edit zone DNS\" template, limited to this domain's zone). It is stored only on this PC.");
        let token = rpassword::prompt_password("Paste the token and press Enter: ").map_err(|e| e.to_string())?;
        if token.trim().len() < 20 {
            return Err("That does not look like a token.".into());
        }
        std::fs::write(acme::token_path(data), token.trim()).map_err(|e| e.to_string())?;
    }
    acme::issue(&domain, data, staging, &|m| println!("{m}")).await?;
    cfg.domain = Some(domain.clone());
    cfg.acme_tos_agreed = true;
    cfg.acme_staging = staging;
    cfg.save(data)?;
    println!("Done. Open https://{domain}:{}  (a running server picks the certificate up within a minute)", cfg.port);
    Ok(())
}

/// A named Windows event marks this server as running and lets the control program (PlayFromOutside.exe) turn it off cleanly.
fn stop_signal(port: u16) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    let event = unsafe {
        let event = CreateEventW(None, true, false, &HSTRING::from(format!("Local\\PlayFromOutside-Stop-{port}"))).map_err(|e| format!("stop signal: {e}"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err("The server is already running.".into());
        }
        event.0 as isize
    };
    std::thread::spawn(move || unsafe {
        WaitForSingleObject(windows::Win32::Foundation::HANDLE(event as *mut _), INFINITE);
        input::release_all(); // no key or mouse button stays held down in the game
        monitors::restore_now();
        let _ = windows::Win32::UI::WindowsAndMessaging::ClipCursor(None);
        println!("[{}] turned off", clock());
        std::process::exit(0);
    });
    Ok(())
}

async fn serve(cfg: Config, data: PathBuf) -> Result<(), String> {
    if cfg.password_hash.as_deref().unwrap_or("").is_empty() {
        return Err("No password is set yet. Run:  pfo-host set-password".into());
    }
    stop_signal(cfg.port)?;
    let files = cert_files(&cfg, &data)?;
    let tls = RustlsConfig::from_config(tls_config(&files.cert, &files.key)?);
    let app = Arc::new(App { max_bitrate: cfg.max_bitrate_kbps, config: cfg.clone(), guard: Mutex::new(Guard::load(data.join("sessions.json"))), active: Mutex::new(None), udp_tokens: Mutex::new(HashMap::new()), udp_ready: std::sync::atomic::AtomicBool::new(false), art: Mutex::new(HashMap::new()) });

    monitors::show_popups(true);
    let games = app.games();
    println!("Games found: {}", if games.is_empty() { "none".to_string() } else { games.iter().map(|g| g.name.as_str()).collect::<Vec<_>>().join(", ") });
    println!("Certificate: {}", if files.lets_encrypt { "Let's Encrypt" } else if cfg.cert_pem_path.is_some() { "your own files" } else { "self-signed (browsers will warn)" });

    let secure = router(Web { app: app.clone(), https: true });
    let mut servers = Vec::new();
    for addr in [SocketAddr::from(([0, 0, 0, 0], cfg.port)), SocketAddr::from(([0u16; 8], cfg.port))] {
        let (tls, service) = (tls.clone(), secure.clone().into_make_service_with_connect_info::<SocketAddr>());
        servers.push(tokio::spawn(async move { axum_server::bind_rustls(addr, tls).serve(service).await }));
    }
    if cfg.dev_http_port > 0 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", cfg.dev_http_port)).await.map_err(|e| format!("local test port: {e}"))?;
        let plain = router(Web { app: app.clone(), https: false });
        tokio::spawn(async move { axum::serve(listener, plain.into_make_service_with_connect_info::<SocketAddr>()).await });
    }
    {
        let (cfg, data, fallback) = (cfg.clone(), data.clone(), (files.cert.clone(), files.key.clone()));
        tokio::spawn(udp::run(app.clone(), cfg.port, move || cert_files(&cfg, &data).map(|f| (f.cert, f.key)).unwrap_or_else(|_| fallback.clone())));
    }
    let loaded = if files.lets_encrypt { modified(&files.cert) } else { None };
    tokio::spawn(certificate_keeper(tls, cfg.clone(), data, loaded));

    println!(
        "PlayFromOutside is running on https port {}{}",
        cfg.port,
        if cfg.dev_http_port > 0 { format!(" (and http://localhost:{} for local testing)", cfg.dev_http_port) } else { String::new() }
    );
    // The IPv4 listener is the one that matters; report if it cannot start (port in use).
    match servers.remove(0).await {
        Ok(Err(e)) => Err(format!("could not listen on port {}: {e}", cfg.port)),
        _ => Ok(()),
    }
}

fn main() {
    now_ms();
    unsafe {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2); // cursor coordinates are real pixels
        windows::Win32::Media::timeBeginPeriod(1);
    }
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
    let data = std::env::var_os("PFO_DATA").map(PathBuf::from).unwrap_or_else(|| exe_dir.join("data"));
    let _ = std::fs::create_dir_all(&data);
    let mut cfg = Config::load(&data);
    let args: Vec<String> = std::env::args().skip(1).collect();

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let result = match args.first().map(String::as_str) {
        Some("set-password") => {
            use std::io::IsTerminal;
            let pw = if std::io::stdin().is_terminal() {
                rpassword::prompt_password("New password (min 12 characters): ").unwrap_or_default()
            } else {
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                line.trim().to_string()
            };
            if pw.chars().count() < 12 {
                Err("Password must be at least 12 characters.".to_string())
            } else {
                cfg.password_hash = Some(hash_password(&pw));
                cfg.save(&data).map(|_| println!("Password saved."))
            }
        }
        Some("get-cert") => runtime.block_on(get_cert(&args[1..], cfg, &data)),
        Some("display") => {
            match hdr::sdr_white_nits() {
                Some(nits) => println!("HDR is ON (SDR content brightness: {nits:.0} nits). The stream converts it to normal brightness."),
                None => println!("HDR is off."),
            }
            for (name, what, detail) in monitors::report() {
                println!("Monitor \"{name}\" ({detail}): {what}");
            }
            Ok(())
        }
        Some("screens-test") => {
            monitors::test(true);
            monitors::test(false);
            Ok(())
        }
        Some("cover-test") => {
            monitors::cover_test();
            Ok(())
        }
        Some("games") => {
            for g in games::detect(&cfg.games) {
                println!("{:<45} {:<12} {}", g.name, g.source, if g.find_window().is_some() { "running" } else { "" });
            }
            Ok(())
        }
        _ => runtime.block_on(serve(cfg, data)),
    };
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
