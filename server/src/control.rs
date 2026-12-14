//! PlayFromOutside.exe: a small window to turn the streaming server on and off.
//! Also works without a window:  PlayFromOutside.exe on   /   PlayFromOutside.exe off
#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateFontW, GetSysColorBrush, COLOR_BTNFACE, HFONT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const ID_ON: usize = 101;
const ID_OFF: usize = 102;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct Ui {
    status: isize,
    detail: isize,
    on: isize,
    off: isize,
    /// Set while a start is in progress: (the server process, when it was started).
    starting: Option<(std::process::Child, std::time::Instant)>,
    note: String,
}

static UI: Mutex<Option<Ui>> = Mutex::new(None);

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn data_dir() -> PathBuf {
    std::env::var_os("PFO_DATA").map(PathBuf::from).unwrap_or_else(|| exe_dir().join("data"))
}

/// (port, certificate name if one is set up)
fn settings() -> (u16, Option<String>) {
    let cfg: serde_json::Value = std::fs::read_to_string(data_dir().join("config.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let port = cfg.get("Port").and_then(|p| p.as_u64()).unwrap_or(8443) as u16;
    let domain = cfg.get("Domain").and_then(|d| d.as_str()).filter(|d| !d.is_empty()).map(str::to_string);
    (port, domain)
}

fn event_name() -> HSTRING {
    HSTRING::from(format!("Local\\PlayFromOutside-Stop-{}", settings().0))
}

/// The server holds a named event while it runs.
fn is_running() -> bool {
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, &event_name()) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

fn turn_off() {
    unsafe {
        if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, &event_name()) {
            let _ = SetEvent(h);
            let _ = CloseHandle(h);
        }
    }
}

fn log_path() -> PathBuf {
    data_dir().join("server.log")
}

/// Starts the server hidden, with its messages written to data\server.log.
fn turn_on() -> Result<std::process::Child, String> {
    let exe = exe_dir().join("pfo-host.exe");
    if !exe.is_file() {
        return Err(format!("pfo-host.exe is missing from {}", exe_dir().display()));
    }
    let _ = std::fs::create_dir_all(data_dir());
    let log = std::fs::File::create(log_path()).map_err(|e| format!("server.log: {e}"))?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .current_dir(exe_dir())
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log2)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("could not start the server: {e}"))
}

fn last_log_line() -> String {
    std::fs::read_to_string(log_path()).ok().and_then(|t| t.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string())).unwrap_or_default()
}

fn set_text(window: isize, text: &str) {
    unsafe {
        let _ = SetWindowTextW(HWND(window as *mut c_void), &HSTRING::from(text));
    }
}

fn refresh() {
    let mut guard = UI.lock().unwrap();
    let Some(ui) = guard.as_mut() else { return };
    let running = is_running();
    let (port, domain) = settings();

    if let Some((child, since)) = ui.starting.as_mut() {
        if running {
            ui.starting = None;
            ui.note.clear();
        } else if let Ok(Some(_)) = child.try_wait() {
            // It stopped straight away: show why (for example, no password set yet).
            ui.note = format!("Could not start: {}", last_log_line());
            ui.starting = None;
        } else if since.elapsed().as_secs() > 20 {
            ui.note = "Still not ready after 20 seconds. See data\\server.log.".into();
            ui.starting = None;
        }
    }

    let starting = ui.starting.is_some();
    let status = if running { "Server is ON" } else if starting { "Starting…" } else { "Server is OFF" };
    let detail = if running {
        match domain {
            Some(d) => format!("Play at  https://{d}:{port}"),
            None => format!("Play at  https://<this PC's Tailscale address>:{port}"),
        }
    } else if !ui.note.is_empty() {
        ui.note.clone()
    } else {
        "Nobody can connect while it is off.".to_string()
    };
    set_text(ui.status, status);
    set_text(ui.detail, &detail);
    unsafe {
        let _ = EnableWindow(HWND(ui.on as *mut c_void), !running && !starting);
        let _ = EnableWindow(HWND(ui.off as *mut c_void), running);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                ID_ON => {
                    let result = turn_on();
                    if let Some(ui) = UI.lock().unwrap().as_mut() {
                        match result {
                            Ok(child) => {
                                ui.starting = Some((child, std::time::Instant::now()));
                                ui.note.clear();
                            }
                            Err(e) => ui.note = e,
                        }
                    }
                }
                ID_OFF => turn_off(),
                _ => {}
            }
            refresh();
            LRESULT(0)
        }
        WM_TIMER => {
            refresh();
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    // Without a window:  on / off
    match std::env::args().nth(1).as_deref() {
        Some("on") => {
            if !is_running() {
                let _ = turn_on();
            }
            return;
        }
        Some("off") => {
            turn_off();
            return;
        }
        _ => {}
    }

    unsafe {
        let instance = GetModuleHandleW(None).unwrap();
        let class = w!("PlayFromOutsideControl");

        // One window is enough: bring an existing one to the front instead.
        if let Ok(existing) = FindWindowW(class, PCWSTR::null()) {
            if !existing.is_invalid() {
                let _ = ShowWindow(existing, SW_RESTORE);
                let _ = SetForegroundWindow(existing);
                return;
            }
        }

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let scale = |v: i32| v * GetDpiForSystem() as i32 / 96;
        let font = |size: i32, weight: i32| -> HFONT { CreateFontW(-scale(size), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, w!("Segoe UI")) };
        let (big, normal) = (font(22, 600), font(14, 400));

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let (width, height) = (scale(440), scale(250));
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Play From Outside"),
            style,
            (GetSystemMetrics(SM_CXSCREEN) - width) / 2,
            (GetSystemMetrics(SM_CYSCREEN) - height) / 2,
            width,
            height,
            None,
            None,
            instance,
            None,
        )
        .unwrap();

        let child = |class: PCWSTR, text: PCWSTR, extra: u32, x: i32, y: i32, w: i32, h: i32, id: usize, font: HFONT| -> isize {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(extra),
                scale(x),
                scale(y),
                scale(w),
                scale(h),
                window,
                HMENU(id as *mut c_void),
                instance,
                None,
            )
            .unwrap();
            SendMessageW(c, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            c.0 as isize
        };
        let status = child(w!("STATIC"), w!(""), 0, 24, 20, 380, 34, 0, big);
        let detail = child(w!("STATIC"), w!(""), 0, 24, 60, 390, 44, 0, normal);
        let on = child(w!("BUTTON"), w!("Turn on"), 0, 24, 116, 180, 40, ID_ON, normal);
        let off = child(w!("BUTTON"), w!("Turn off"), 0, 220, 116, 180, 40, ID_OFF, normal);
        child(w!("STATIC"), w!("Closing this window does not turn the server off."), 0, 24, 172, 390, 22, 0, normal);

        *UI.lock().unwrap() = Some(Ui { status, detail, on, off, starting: None, note: String::new() });
        refresh();
        SetTimer(window, 1, 1000, None);
        let _ = ShowWindow(window, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(window, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
