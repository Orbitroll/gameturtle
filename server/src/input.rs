//! Mouse/keyboard injection, limited to the game window, and reading the mouse cursor so the browser can draw it.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Instant;
use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

struct Held {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    last_focus_try: Option<Instant>,
    last_focus_note: Option<Instant>,
}

static HELD: Mutex<Held> = Mutex::new(Held { keys: BTreeSet::new(), buttons: BTreeSet::new(), last_focus_try: None, last_focus_note: None });

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut c_void)
}

fn send_mouse(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, data: u32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_key(code: u16, down: bool) {
    // Num Lock and Pause share scancode 0x45 and Windows tells them apart in its own way, so a bare
    // scancode is not understood reliably. These two are sent by key name instead.
    let named = match code {
        0xE045 => Some((VIRTUAL_KEY(0x90), KEYEVENTF_EXTENDEDKEY)), // Num Lock
        0x0045 => Some((VIRTUAL_KEY(0x13), KEYBD_EVENT_FLAGS(0))),  // Pause
        _ => None,
    };
    if let Some((vk, extra)) = named {
        let flags = if down { extra } else { extra | KEYEVENTF_KEYUP };
        let input = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0x45, dwFlags: flags, time: 0, dwExtraInfo: 0 } } };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
        return;
    }
    let mut flags = KEYEVENTF_SCANCODE;
    if code & 0xFF00 == 0xE000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: code & 0xFF, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

/// True when the game (or one of its own dialogs) is the window in front. Never changes focus.
pub fn game_is_foreground(target: isize) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        fg.0 as isize == target || (!fg.0.is_null() && window_pid(fg) == window_pid(hwnd(target)))
    }
}

/// True when the game has keyboard focus. If it does not, tries to give it focus and reports false,
/// so input is never typed into some other program.
pub fn game_has_focus(target: isize) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0 as isize == target {
            return true;
        }
        if !fg.0.is_null() && window_pid(fg) == window_pid(hwnd(target)) {
            return true; // a dialog or second window of the same game
        }
        let mut held = HELD.lock().unwrap();
        if held.last_focus_try.is_some_and(|t| t.elapsed().as_millis() < 300) {
            return false;
        }
        held.last_focus_try = Some(Instant::now());
        drop(held);
        if IsIconic(hwnd(target)).as_bool() {
            let _ = ShowWindow(hwnd(target), SW_RESTORE);
        }
        // Windows only lets a program take focus right after input; a tap of Alt satisfies that.
        send_key(0x38, true);
        send_key(0x38, false);
        let _ = SetForegroundWindow(hwnd(target));
        if GetForegroundWindow().0 as isize != target {
            // Something holds on to the front (a notification popup did): join its input queue, which lets us take over.
            use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
            let (me, other) = (GetCurrentThreadId(), GetWindowThreadProcessId(fg, None));
            if other != 0 && other != me {
                let _ = AttachThreadInput(me, other, true);
                let _ = BringWindowToTop(hwnd(target));
                let _ = SetForegroundWindow(hwnd(target));
                let _ = SetFocus(hwnd(target));
                let _ = AttachThreadInput(me, other, false);
            }
        }
        let now = GetForegroundWindow();
        if now.0 as isize == target {
            return true;
        }
        let mut held = HELD.lock().unwrap();
        if held.last_focus_note.map_or(true, |t| t.elapsed().as_secs() >= 10) {
            held.last_focus_note = Some(Instant::now());
            let mut title = [0u16; 128];
            let n = GetWindowTextW(now, &mut title).max(0) as usize;
            println!("[{}]   input is held back: the game is not in front, \"{}\" is", crate::clock(), String::from_utf16_lossy(&title[..n]));
        }
        false
    }
}

pub fn mouse_move(dx: i32, dy: i32) {
    send_mouse(dx, dy, MOUSEEVENTF_MOVE, 0);
}

/// Puts the pointer on a spot of the game's picture (a finger touched there on a tablet).
pub fn mouse_to(target: isize, x: i32, y: i32) {
    unsafe {
        let mut client = RECT::default();
        if GetClientRect(hwnd(target), &mut client).is_err() {
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd(target), &mut origin);
        let _ = SetCursorPos(origin.x + x.clamp(0, (client.right - 1).max(0)), origin.y + y.clamp(0, (client.bottom - 1).max(0)));
    }
    send_mouse(0, 0, MOUSEEVENTF_MOVE, 0); // so the game notices at once
}

/// True when the pointer is on the game's own window, with nothing else on top of it at that spot.
pub fn pointer_on_game(target: isize) -> bool {
    unsafe {
        let mut at = POINT::default();
        if GetCursorPos(&mut at).is_err() {
            return false;
        }
        let under = GetAncestor(WindowFromPoint(at), GA_ROOT);
        under.0 as isize == target || (!under.0.is_null() && window_pid(under) == window_pid(hwnd(target)))
    }
}

pub fn mouse_button(button: u8, down: bool) {
    {
        let mut held = HELD.lock().unwrap();
        if down { held.buttons.insert(button); } else { held.buttons.remove(&button); }
    }
    match button {
        0 => send_mouse(0, 0, if down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP }, 0),
        1 => send_mouse(0, 0, if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0),
        2 => send_mouse(0, 0, if down { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP }, 0),
        3 => send_mouse(0, 0, if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
        4 => send_mouse(0, 0, if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
        _ => {}
    }
}

pub fn wheel(dy: i32, dx: i32) {
    if dy != 0 {
        send_mouse(0, 0, MOUSEEVENTF_WHEEL, dy as u32);
    }
    if dx != 0 {
        send_mouse(0, 0, MOUSEEVENTF_HWHEEL, dx as u32);
    }
}

/// `code` is a set-1 scancode; a high byte of 0xE0 marks an extended key.
/// Keys that would leave the game (Windows key, Alt+Tab, Ctrl+Esc, Alt+Esc) are dropped.
pub fn key(code: u16, down: bool) {
    if code & 0xFF == 0 {
        return;
    }
    {
        let mut held = HELD.lock().unwrap();
        if down {
            let alt = held.keys.contains(&0x38) || held.keys.contains(&0xE038);
            let ctrl = held.keys.contains(&0x1D) || held.keys.contains(&0xE01D);
            let blocked = matches!(code, 0xE05B | 0xE05C) || (alt && matches!(code, 0x0F | 0x01)) || (ctrl && code == 0x01);
            if blocked {
                return;
            }
            held.keys.insert(code);
        } else if !held.keys.remove(&code) {
            return; // never pressed (or it was blocked)
        }
    }
    send_key(code, down);
}

/// Releases anything still held, so a dropped connection never leaves a key stuck down.
pub fn release_all() {
    let (keys, buttons): (Vec<u16>, Vec<u8>) = {
        let mut held = HELD.lock().unwrap();
        (std::mem::take(&mut held.keys).into_iter().collect(), std::mem::take(&mut held.buttons).into_iter().collect())
    };
    for k in keys {
        send_key(k, false);
    }
    for b in buttons {
        mouse_button(b, false);
    }
    unsafe {
        let _ = ClipCursor(None);
    }
}

/// The visible bounds of the game window on screen (what the capture shows).
pub fn window_bounds(target: isize) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe {
        DwmGetWindowAttribute(hwnd(target), DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut c_void, std::mem::size_of::<RECT>() as u32).ok()?;
    }
    Some(r)
}

/// Keeps the mouse inside the game's drawing area while the game has focus.
pub fn confine_cursor(target: isize) {
    unsafe {
        let mut client = RECT::default();
        if GetClientRect(hwnd(target), &mut client).is_err() {
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd(target), &mut origin);
        let clip = RECT { left: origin.x, top: origin.y, right: origin.x + client.right, bottom: origin.y + client.bottom };
        if clip.right - clip.left > 16 && clip.bottom - clip.top > 16 {
            let _ = ClipCursor(Some(&clip));
        }
    }
}

pub struct CursorState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub handle: isize,
}

pub fn cursor_state() -> Option<CursorState> {
    let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
    unsafe {
        GetCursorInfo(&mut ci).ok()?;
    }
    Some(CursorState { x: ci.ptScreenPos.x, y: ci.ptScreenPos.y, visible: ci.flags.0 & 1 != 0, handle: ci.hCursor.0 as isize })
}

pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: Vec<u8>,
}

unsafe fn render(cursor: HICON, w: i32, h: i32, background: u32) -> Option<Vec<u32>> {
    let dc = CreateCompatibleDC(HDC::default());
    if dc.is_invalid() {
        return None;
    }
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let Ok(bmp) = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) else {
        let _ = DeleteDC(dc);
        return None;
    };
    let old = SelectObject(dc, bmp);
    let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
    pixels.fill(background);
    let _ = DrawIconEx(dc, 0, 0, cursor, w, h, 0, HBRUSH::default(), DI_NORMAL);
    let _ = GdiFlush();
    let out = pixels.to_vec();
    SelectObject(dc, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(dc);
    Some(out)
}

/// The cursor image as straight-alpha RGBA. Drawing it on black and on white recovers the alpha of any cursor type.
pub fn cursor_shape(handle: isize) -> Option<CursorShape> {
    unsafe {
        let icon = HICON(handle as *mut c_void);
        let mut ii = ICONINFO::default();
        GetIconInfo(icon, &mut ii).ok()?;
        let color = !ii.hbmColor.is_invalid();
        let mut bm = BITMAP::default();
        let source = if color { ii.hbmColor } else { ii.hbmMask };
        let got = GetObjectW(source, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void));
        if color {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(ii.hbmMask);
        }
        if got == 0 {
            return None;
        }
        let (w, h) = (bm.bmWidth, if color { bm.bmHeight } else { bm.bmHeight / 2 });
        if w <= 0 || h <= 0 || w > 256 || h > 256 {
            return None;
        }
        let on_black = render(icon, w, h, 0x0000_0000)?;
        let on_white = render(icon, w, h, 0x00FF_FFFF)?;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for i in 0..(w * h) as usize {
            let ch = |v: u32, s: u32| ((v >> s) & 0xFF) as i32;
            let (bb, bg, br) = (ch(on_black[i], 0), ch(on_black[i], 8), ch(on_black[i], 16));
            let (wb, wg, wr) = (ch(on_white[i], 0), ch(on_white[i], 8), ch(on_white[i], 16));
            let o = i * 4;
            if wr < br || wg < bg || wb < bb {
                // "Invert the screen" pixel (text cursor): solid grey is visible on any background.
                rgba[o..o + 4].copy_from_slice(&[128, 128, 128, 255]);
                continue;
            }
            let a = 255 - (wr - br).max(wg - bg).max(wb - bb);
            if a <= 0 {
                continue;
            }
            rgba[o] = (br * 255 / a).min(255) as u8;
            rgba[o + 1] = (bg * 255 / a).min(255) as u8;
            rgba[o + 2] = (bb * 255 / a).min(255) as u8;
            rgba[o + 3] = a as u8;
        }
        Some(CursorShape { width: w as u32, height: h as u32, hot_x: ii.xHotspot, hot_y: ii.yHotspot, rgba })
    }
}
