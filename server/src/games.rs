//! Finds the games installed on this PC (Battle.net, Steam, Epic, plus any added by hand),
//! launches them, and finds a running game's window.

use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winreg::RegKey;

#[derive(Clone)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub source: &'static str,
    /// Any window of a program inside this folder counts as the game.
    pub dir: PathBuf,
    launch_file: String,
    launch_args: String,
    art: Art,
}

/// Where a game's picture comes from. Everything is read from this PC; nothing is fetched from the internet.
#[derive(Clone)]
enum Art {
    /// Steam's own artwork cache folder for the game.
    SteamCache(PathBuf),
    /// The icon inside the game's program file.
    ExeIcon(PathBuf),
    None,
}

/// A game added by hand in config.json: { "Name": "...", "Exe": "D:\\Games\\x\\x.exe", "Args": "" }
#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CustomGame {
    pub name: String,
    pub exe: String,
    #[serde(default)]
    pub args: String,
}

fn slug(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn battle_net(out: &mut Vec<Game>) {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let mut launcher: Option<String> = None;
    let mut found: Vec<(String, String, String)> = Vec::new(); // name, dir, uid
    for root in [r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall", r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"] {
        let Ok(key) = hklm.open_subkey(root) else { continue };
        for sub in key.enum_keys().flatten() {
            let Ok(k) = key.open_subkey(&sub) else { continue };
            let uninstall: String = k.get_value("UninstallString").unwrap_or_default();
            if !uninstall.contains("Blizzard Uninstaller") {
                continue;
            }
            let name: String = k.get_value("DisplayName").unwrap_or_default();
            let dir: String = k.get_value("InstallLocation").unwrap_or_default();
            if name.is_empty() || dir.is_empty() || !Path::new(&dir).is_dir() {
                continue;
            }
            let uid = uninstall.split("--uid=").nth(1).and_then(|s| s.split_whitespace().next()).unwrap_or("").to_string();
            if uid == "battle.net" {
                launcher = Some(format!(r"{dir}\Battle.net.exe"));
            } else if !found.iter().any(|f| f.1.eq_ignore_ascii_case(&dir)) {
                found.push((name, dir, uid));
            }
        }
    }
    for (name, dir, uid) in found {
        if uid == "wow" {
            // One World of Warcraft install holds several versions, each in its own _folder_.
            wow_versions(out, &dir, launcher.as_deref());
            continue;
        }
        // Launching through Battle.net signs the game in with the launcher's saved account.
        let code = match uid.as_str() {
            "wow" => "WoW",
            "wow_classic" => "WoWC",
            "w3" => "W3",
            "d3" => "D3",
            "heroes" => "Hero",
            "pro" => "Pro",
            "s1" => "S1",
            "s2" => "S2",
            "hs_beta" | "hsb" => "WTCG",
            "fenris" => "Fen",
            "osi" => "OSI",
            _ => "",
        };
        let Some(launcher) = launcher.clone().filter(|l| !code.is_empty() && Path::new(l).is_file()) else { continue };
        out.push(Game {
            id: format!("bnet-{}", slug(&uid)),
            name,
            source: "Battle.net",
            launch_file: launcher,
            launch_args: format!("--exec=\"launch {code}\""),
            art: main_exe(Path::new(&dir)).map_or(Art::None, Art::ExeIcon),
            dir: PathBuf::from(dir),
        });
    }
}

fn wow_versions(out: &mut Vec<Game>, root: &str, launcher: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let folder = entry.file_name().to_string_lossy().to_string();
        if !(folder.starts_with('_') && folder.ends_with('_') && entry.path().is_dir()) {
            continue;
        }
        let exe = std::fs::read_dir(entry.path()).ok().and_then(|files| {
            files.flatten().map(|f| f.file_name().to_string_lossy().to_string()).find(|f| {
                let l = f.to_lowercase();
                l.starts_with("wow") && l.ends_with(".exe") && !l.contains("error")
            })
        });
        let Some(exe) = exe else { continue };
        let flavor = std::fs::read_to_string(entry.path().join(".flavor.info")).ok().and_then(|t| t.lines().nth(1).map(|l| l.trim().to_string())).unwrap_or_else(|| folder.trim_matches('_').to_string());
        let name = match flavor.as_str() {
            "wow" => "World of Warcraft".to_string(),
            "wowf" => "World of Warcraft Forever".to_string(),
            "wow_classic" => "World of Warcraft Classic".to_string(),
            "wow_classic_era" => "World of Warcraft Classic Era".to_string(),
            "wowt" | "wowxptr" | "wow_classic_ptr" | "wow_classic_era_ptr" => format!("World of Warcraft test realm ({flavor})"),
            other => format!("World of Warcraft ({})", if other.is_empty() { folder.trim_matches('_') } else { other }),
        };
        // Battle.net starts the versions it has a launch code for, already signed in. Any other is started directly and asks for the account in the game.
        let code = match flavor.as_str() {
            "wow" => Some("WoW"),
            "wowf" => Some("WoWF"), // confirmed against Battle.net's own log
            _ => None,
        };
        let via_launcher = launcher.filter(|l| Path::new(l).is_file()).zip(code);
        let (launch_file, launch_args) = match via_launcher {
            Some((l, code)) => (l.to_string(), format!("--exec=\"launch {code}\"")),
            None => (entry.path().join(&exe).to_string_lossy().to_string(), String::new()),
        };
        out.push(Game { id: format!("bnet-{}", slug(&flavor)), name, source: "Battle.net", dir: entry.path(), launch_file, launch_args, art: Art::ExeIcon(entry.path().join(&exe)) });
    }
}

fn vdf_value(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    for line in text.lines() {
        let line = line.trim();
        if line.len() >= needle.len() && line[..needle.len()].eq_ignore_ascii_case(&needle) {
            let rest = line[needle.len()..].trim().trim_matches('"');
            return Some(rest.replace("\\\\", "\\"));
        }
    }
    None
}

fn steam(out: &mut Vec<Game>) {
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Valve\Steam") else { return };
    let Ok(root) = key.get_value::<String, _>("SteamPath") else { return };
    let mut libraries = vec![PathBuf::from(&root)];
    if let Ok(text) = std::fs::read_to_string(Path::new(&root).join("steamapps").join("libraryfolders.vdf")) {
        for line in text.lines() {
            if let Some(p) = vdf_value(line, "path") {
                let p = PathBuf::from(p);
                if !libraries.iter().any(|l| l.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy())) {
                    libraries.push(p);
                }
            }
        }
    }
    for lib in libraries {
        let apps = lib.join("steamapps");
        let Ok(entries) = std::fs::read_dir(&apps) else { continue };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().to_string();
            if !file.starts_with("appmanifest_") || !file.ends_with(".acf") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
            let (Some(id), Some(name), Some(dir)) = (vdf_value(&text, "appid"), vdf_value(&text, "name"), vdf_value(&text, "installdir")) else { continue };
            let lower = name.to_lowercase();
            if id == "228980" || ["redistributable", "runtime", "proton", "steamworks"].iter().any(|w| lower.contains(w)) {
                continue;
            }
            let dir = apps.join("common").join(dir);
            if dir.is_dir() {
                let cache = Path::new(&root).join("appcache").join("librarycache").join(&id);
                let art = if cache.is_dir() { Art::SteamCache(cache) } else { main_exe(&dir).map_or(Art::None, Art::ExeIcon) };
                out.push(Game { id: format!("steam-{id}"), name, source: "Steam", dir, launch_file: format!("steam://rungameid/{id}"), launch_args: String::new(), art });
            }
        }
    }
}

fn epic(out: &mut Vec<Game>) {
    let Ok(entries) = std::fs::read_dir(r"C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests") else { return };
    for entry in entries.flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) != Some("item") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let is_game = v["AppCategories"].as_array().is_some_and(|a| a.iter().any(|c| c == "games"));
        let (Some(name), Some(app), Some(dir)) = (v["DisplayName"].as_str(), v["AppName"].as_str(), v["InstallLocation"].as_str()) else { continue };
        if is_game && Path::new(dir).is_dir() {
            out.push(Game {
                id: format!("epic-{}", slug(app)),
                name: name.to_string(),
                source: "Epic Games",
                dir: PathBuf::from(dir),
                launch_file: format!("com.epicgames.launcher://apps/{app}?action=launch&silent=true"),
                launch_args: String::new(),
                art: main_exe(Path::new(dir)).map_or(Art::None, Art::ExeIcon),
            });
        }
    }
}

pub fn detect(custom: &[CustomGame]) -> Vec<Game> {
    let mut games = Vec::new();
    battle_net(&mut games);
    steam(&mut games);
    epic(&mut games);
    for (i, c) in custom.iter().enumerate() {
        let exe = PathBuf::from(&c.exe);
        if let (true, Some(dir)) = (exe.is_file(), exe.parent()) {
            games.push(Game { id: format!("custom-{i}"), name: c.name.clone(), source: "Added by you", dir: dir.to_path_buf(), launch_file: c.exe.clone(), launch_args: c.args.clone(), art: Art::ExeIcon(exe.clone()) });
        }
    }
    let mut seen = std::collections::HashSet::new();
    games.retain(|g| seen.insert(g.id.clone()));
    games.sort_by_key(|g| g.name.to_lowercase());
    games
}

/// The biggest program file in a game folder (looking a few levels deep), skipping launchers and tools.
fn main_exe(dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: u32, best: &mut Option<(u64, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                if depth < 3 {
                    walk(&path, depth + 1, best);
                }
                continue;
            }
            let name = e.file_name().to_string_lossy().to_lowercase();
            if !name.ends_with(".exe") || ["launcher", "crash", "error", "unins", "setup", "install", "editor", "redist", "helper", "report"].iter().any(|w| name.contains(w)) {
                continue;
            }
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            if best.as_ref().map_or(true, |b| size > b.0) {
                *best = Some((size, path));
            }
        }
    }
    let mut best = None;
    walk(dir, 0, &mut best);
    best.map(|b| b.1)
}

/// Finds a named picture in a Steam artwork folder (files sit directly in it or one folder down).
fn steam_picture(cache: &Path) -> Option<PathBuf> {
    let mut files = Vec::new();
    for e in std::fs::read_dir(cache).ok()?.flatten() {
        if e.path().is_dir() {
            files.extend(std::fs::read_dir(e.path()).into_iter().flatten().flatten().map(|f| f.path()));
        } else {
            files.push(e.path());
        }
    }
    ["library_header.jpg", "header.jpg", "library_hero.jpg", "library_600x900.jpg", "library_capsule.jpg"]
        .iter()
        .find_map(|want| files.iter().find(|f| f.file_name().is_some_and(|n| n.eq_ignore_ascii_case(want))).cloned())
}

/// A minimal PNG writer (no compression), enough to send a small icon to the browser.
fn png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let c = crc(&out[start..]);
        out.extend_from_slice(&c.to_be_bytes());
    }
    let mut raw = Vec::with_capacity((width * height * 4 + height) as usize);
    for row in rgba.chunks((width * 4) as usize) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(block) = blocks.next() {
        z.push(blocks.peek().is_none() as u8);
        z.extend_from_slice(&(block.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        z.extend_from_slice(block);
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn exe_icon_png(exe: &Path) -> Option<Vec<u8>> {
    use windows::Win32::UI::Shell::SHDefExtractIconW;
    unsafe {
        let mut icon = HICON::default();
        SHDefExtractIconW(&HSTRING::from(exe.as_os_str()), 0, 0, Some(&mut icon), None, 256).ok().ok()?;
        if icon.is_invalid() {
            return None;
        }
        let shape = crate::input::cursor_shape(icon.0 as isize);
        let _ = DestroyIcon(icon);
        let shape = shape?;
        Some(png(shape.width, shape.height, &shape.rgba))
    }
}

impl Game {
    /// "cover" for full artwork, "icon" for a program icon, "" for none.
    pub fn art_kind(&self) -> &'static str {
        match &self.art {
            Art::SteamCache(_) => "cover",
            Art::ExeIcon(_) => "icon",
            Art::None => "",
        }
    }

    /// The picture for the tile: (content type, bytes).
    pub fn artwork(&self) -> Option<(&'static str, Vec<u8>)> {
        match &self.art {
            Art::SteamCache(cache) => {
                let file = steam_picture(cache)?;
                let kind = if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")) { "image/png" } else { "image/jpeg" };
                Some((kind, std::fs::read(file).ok()?))
            }
            Art::ExeIcon(exe) => Some(("image/png", exe_icon_png(exe)?)),
            Art::None => None,
        }
    }

    pub fn launch(&self) -> Result<(), String> {
        let dir = if self.launch_file.contains("://") { String::new() } else { Path::new(&self.launch_file).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default() };
        let result = unsafe {
            ShellExecuteW(HWND::default(), &HSTRING::from("open"), &HSTRING::from(&self.launch_file), &HSTRING::from(&self.launch_args), &HSTRING::from(dir), SW_SHOWNORMAL)
        };
        if result.0 as isize > 32 { Ok(()) } else { Err(format!("Windows could not start {}", self.name)) }
    }

    /// The launcher's own window (for example Battle.net asking to sign in), its process and its title,
    /// when this game is started through a launcher program that is showing one.
    pub fn launcher_window(&self) -> Option<(isize, u32, String)> {
        struct Scan {
            exe: String,
            paths: HashMap<u32, Option<String>>,
            best: Option<(isize, u32, i64)>,
        }
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
            let scan = &mut *(l.0 as *mut Scan);
            if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return true.into();
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let path = scan.paths.entry(pid).or_insert_with(|| process_path(pid));
            if path.as_deref() != Some(scan.exe.as_str()) {
                return true.into();
            }
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            if r.right - r.left >= 300 && r.bottom - r.top >= 200 && scan.best.map_or(true, |b| area > b.2) {
                scan.best = Some((h.0 as isize, pid, area));
            }
            true.into()
        }
        let exe = self.launch_file.to_lowercase();
        if !exe.ends_with(".exe") || exe.starts_with(&format!("{}\\", self.dir.to_string_lossy().trim_end_matches('\\').to_lowercase())) {
            return None;
        }
        let mut scan = Scan { exe, paths: HashMap::new(), best: None };
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut scan as *mut _ as isize));
            scan.best.map(|b| {
                let mut title = [0u16; 256];
                let n = GetWindowTextW(HWND(b.0 as *mut c_void), &mut title).max(0) as usize;
                (b.0, b.1, String::from_utf16_lossy(&title[..n]))
            })
        }
    }

    /// The game's main window and its process, if the game is running.
    pub fn find_window(&self) -> Option<(isize, u32)> {
        struct Scan {
            prefix: String,
            paths: HashMap<u32, Option<String>>,
            best: Option<(isize, u32, i64)>,
        }
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
            let scan = &mut *(l.0 as *mut Scan);
            if !IsWindowVisible(h).as_bool() || GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return true.into();
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let path = scan.paths.entry(pid).or_insert_with(|| process_path(pid));
            let Some(path) = path else { return true.into() };
            if !path.starts_with(&scan.prefix) {
                return true.into();
            }
            let exe = path.rsplit('\\').next().unwrap_or("");
            if ["launcher", "crash", "error", "unins", "setup", "install", "updater", "helper"].iter().any(|w| exe.contains(w)) {
                return true.into();
            }
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let minimised = IsIconic(h).as_bool();
            let area = if minimised { 1 } else { (r.right - r.left) as i64 * (r.bottom - r.top) as i64 };
            if (minimised || (r.right - r.left >= 320 && r.bottom - r.top >= 200)) && scan.best.map_or(true, |b| area > b.2) {
                scan.best = Some((h.0 as isize, pid, area));
            }
            true.into()
        }
        let mut scan = Scan { prefix: format!("{}\\", self.dir.to_string_lossy().trim_end_matches('\\').to_lowercase()), paths: HashMap::new(), best: None };
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut scan as *mut _ as isize));
        }
        scan.best.map(|b| (b.0, b.1))
    }
}

fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(handle);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]).to_lowercase())
    }
}

#[allow(dead_code)]
fn _unused(_: *mut c_void) {}
