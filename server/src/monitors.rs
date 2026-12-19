//! Makes the PC's own monitors go dark while a game is being streamed, through the monitor's control channel
//! (DDC/CI), not Windows' "turn off display": Windows keeps drawing, so the game and the stream are unaffected.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::core::w;
use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitors, GetCapabilitiesStringLength, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
    PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{BOOL, COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, GetStockObject, BLACK_BRUSH, HBRUSH, HDC, HMONITOR, MONITORINFO};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;

const POWER_MODE: u8 = 0xD6; // 1 = on, 4 = off (standby)
const BRIGHTNESS: u8 = 0x10;
static OFF: AtomicBool = AtomicBool::new(false);
/// The thread that holds the black covers, 0 when there are none.
static COVER_THREAD: AtomicU32 = AtomicU32::new(0);

/// How a monitor can be made to go dark while a game is streamed.
#[derive(PartialEq)]
enum Saving {
    /// It has a switch-off command.
    Off,
    /// No switch-off command: its picture is covered in black instead. Moving it to an unused input was tried and
    /// dropped: Windows then loses the monitor, the game jumps to another screen, and only a button brings it back.
    Cover,
}

unsafe fn saving(monitor: HANDLE) -> Saving {
    let (mut current, mut max) = (0u32, 0u32);
    if GetVCPFeatureAndVCPFeatureReply(monitor, POWER_MODE, None, &mut current, Some(&mut max)) != 0 && max >= 4 {
        return Saving::Off;
    }
    Saving::Cover
}

unsafe extern "system" fn cover_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(window, msg, w, l)
}

/// Black windows over the given screens: always on top, never taking the keyboard, letting every click through.
/// The game underneath keeps drawing and is captured as before; only the monitor itself shows black.
fn cover(areas: Vec<RECT>) {
    uncover();
    if areas.is_empty() {
        return;
    }
    std::thread::spawn(move || unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("PlayFromOutsideCover");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(cover_proc), hInstance: instance.into(), lpszClassName: class, hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0), ..Default::default() });
        let mut windows = Vec::new();
        for r in &areas {
            let style = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            if let Ok(window) = CreateWindowExW(style, class, w!(""), WS_POPUP, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None, instance, None) {
                let _ = SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA);
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                windows.push(window);
            }
        }
        COVER_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
        SetTimer(None, 0, 2000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER {
                for &window in &windows {
                    // Stay above anything that came to the top since.
                    let _ = SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
            DispatchMessageW(&msg);
        }
        for window in windows {
            let _ = DestroyWindow(window);
        }
    });
    // Wait until the covers exist, so taking them away again cannot miss them.
    for _ in 0..100 {
        if COVER_THREAD.load(Ordering::SeqCst) != 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn uncover() {
    let thread = COVER_THREAD.swap(0, Ordering::SeqCst);
    if thread != 0 {
        unsafe { let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)); }
    }
}

/// A monitor that was switched off often stops listening, or drops out of Windows, so waking it by command is only
/// an attempt: the owner may have to press the monitor's own power button. The player is told so.
fn apply(off: bool) {
    let mut areas = Vec::new();
    each_monitor(|monitor, _, area| unsafe {
        if off {
            match saving(monitor) {
                Saving::Off => { SetVCPFeature(monitor, POWER_MODE, 4); }
                Saving::Cover => areas.push(area),
            }
        } else {
            SetVCPFeature(monitor, POWER_MODE, 1);
        }
    });
    if off { cover(areas) } else { uncover() }
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    (*(list.0 as *mut Vec<HMONITOR>)).push(monitor);
    true.into()
}

fn each_monitor(mut f: impl FnMut(HANDLE, String, RECT)) {
    unsafe {
        let mut screens: Vec<HMONITOR> = Vec::new();
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut screens as *mut _ as isize));
        for screen in screens {
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(screen, &mut info);
            let mut count = 0u32;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(screen, &mut count).is_err() || count == 0 {
                continue;
            }
            let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
            if GetPhysicalMonitorsFromHMONITOR(screen, &mut physical).is_err() {
                continue;
            }
            for p in &physical {
                let raw = p.szPhysicalMonitorDescription;
                let name = String::from_utf16_lossy(&raw[..raw.iter().position(|&c| c == 0).unwrap_or(raw.len())]);
                f(p.hPhysicalMonitor, name, info.rcMonitor);
            }
            let _ = DestroyPhysicalMonitors(&physical);
        }
    }
}

/// Turns every monitor that supports it off (true) or back on (false). Does nothing if already in that state.
pub fn set_off(off: bool) {
    if OFF.swap(off, Ordering::SeqCst) == off {
        return;
    }
    // Monitor commands take a moment each, so they run off to the side.
    std::thread::spawn(move || apply(off));
}

/// For the "screens" command: do it now, wait, and say what each monitor's brightness reads afterwards.
pub fn test(off: bool) {
    apply(off);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    each_monitor(|monitor, name, _| unsafe {
        let (mut c, mut m) = (0u32, 0u32);
        let ok = GetVCPFeatureAndVCPFeatureReply(monitor, BRIGHTNESS, None, &mut c, Some(&mut m)) != 0;
        println!("Monitor \"{name}\": brightness {}", if ok { format!("{c} of {m}") } else { "not answering (off)".into() });
    });
    if off {
        std::thread::sleep(std::time::Duration::from_secs(6));
        apply(false);
        println!("Monitors restored.");
    }
}

/// For the "cover-test" command: black out every screen for a few seconds without touching monitor power.
pub fn cover_test() {
    let mut areas = Vec::new();
    each_monitor(|_, name, area| {
        println!("Covering \"{name}\" at {},{} size {}x{}", area.left, area.top, area.right - area.left, area.bottom - area.top);
        areas.push(area);
    });
    cover(areas);
    std::thread::sleep(std::time::Duration::from_secs(6));
    uncover();
    std::thread::sleep(std::time::Duration::from_millis(300));
    println!("Covers removed.");
}

/// Same as `set_off(false)` but waits until done; used when the server is shutting down.
pub fn restore_now() {
    if OFF.swap(false, Ordering::SeqCst) {
        apply(false);
    }
    quiet(false);
}

static QUIET: AtomicBool = AtomicBool::new(false);

/// While a game is streamed, Windows' notification pop-ups stay away: one of them took the keyboard from the game
/// (2026-12-18) and would not give it back. Windows' own switches for this only work after signing out, so the
/// window the pop-ups are drawn in is hidden instead, and shown again when the stream ends (tested 2026-12-19: hidden,
/// no pop-up appears; shown again, they are back). The notifications themselves still arrive in the notification centre.
pub fn quiet(on: bool) {
    if QUIET.swap(on, Ordering::SeqCst) != on {
        show_popups(!on);
    }
}

/// Also called when the server starts, so pop-ups come back if it was ever ended in the middle of a stream.
pub fn show_popups(show: bool) {
    unsafe {
        let mut window = HWND::default();
        while let Ok(next) = FindWindowExW(HWND::default(), window, w!("Windows.UI.Core.CoreWindow"), w!("New notification")) {
            if next.is_invalid() {
                break;
            }
            window = next;
            if IsWindowVisible(window).as_bool() != show {
                let _ = ShowWindow(window, if show { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }
}

/// For each monitor: its name, whether it answers the power command, and what it says about it.
pub fn report() -> Vec<(String, &'static str, String)> {
    let mut out = Vec::new();
    each_monitor(|monitor, name, _| unsafe {
        let (mut current, mut max) = (0u32, 0u32);
        let ok = GetVCPFeatureAndVCPFeatureReply(monitor, POWER_MODE, None, &mut current, Some(&mut max)) != 0;
        let mut detail = format!("power mode now {current}, highest {max}");
        let mut len = 0u32;
        if GetCapabilitiesStringLength(monitor, &mut len) != 0 && len > 0 {
            let mut text = vec![0u8; len as usize];
            if CapabilitiesRequestAndCapabilitiesReply(monitor, &mut text) != 0 {
                let text = String::from_utf8_lossy(&text).to_string();
                let modes = text.to_uppercase().find("D6(").map(|i| text[i..].chars().take_while(|&c| c != ')').collect::<String>() + ")");
                detail += &format!(", modes it lists: {}", modes.unwrap_or_else(|| "none".into()));
            }
        }
        let _ = ok;
        let what = match saving(monitor) {
            Saving::Off => "is switched off while streaming (wake it with its power button if it stays dark)",
            Saving::Cover => "has no switch-off command: it shows a black picture while streaming",
        };
        out.push((name, what, detail));
    });
    out
}
