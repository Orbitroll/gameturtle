//! Makes the PC's own monitors go dark while a game is being streamed, through the monitor's control channel
//! (DDC/CI), not Windows' "turn off display": Windows keeps drawing, so the game and the stream are unaffected.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitors, GetCapabilitiesStringLength, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
    PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{BOOL, HANDLE, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

const POWER_MODE: u8 = 0xD6; // 1 = on, 4 = off (standby)
const BRIGHTNESS: u8 = 0x10;
const INPUT: u8 = 0x60;
static OFF: AtomicBool = AtomicBool::new(false);
/// The input each monitor was on before it was moved to an unused one, so it can be put back if it still listens.
static INPUTS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// How a monitor can be made to go dark while a game is streamed.
#[derive(PartialEq)]
enum Saving {
    /// It has a switch-off command.
    Off,
    /// No switch-off command, but it can be moved to an input with nothing plugged in, where it goes to sleep. Holds its input now.
    Input(u32),
    Nothing,
}

unsafe fn saving(monitor: HANDLE) -> Saving {
    let (mut current, mut max) = (0u32, 0u32);
    if GetVCPFeatureAndVCPFeatureReply(monitor, POWER_MODE, None, &mut current, Some(&mut max)) != 0 && max >= 4 {
        return Saving::Off;
    }
    if GetVCPFeatureAndVCPFeatureReply(monitor, INPUT, None, &mut current, Some(&mut max)) != 0 && current & 0xFF != 0 {
        return Saving::Input(current & 0xFF);
    }
    Saving::Nothing
}

/// A monitor that has gone dark often stops listening, or drops out of Windows, so waking it by command is only
/// an attempt: the owner may have to press the monitor's own power or input button. The player is told so.
fn apply(off: bool) {
    let mut inputs = INPUTS.lock().unwrap();
    each_monitor(|monitor, _| unsafe {
        if off {
            match saving(monitor) {
                Saving::Off => { SetVCPFeature(monitor, POWER_MODE, 4); }
                Saving::Input(before) => {
                    for other in [0x11u32, 0x12, 0x05, 0x06, 0x10] {
                        if other == before { continue; }
                        SetVCPFeature(monitor, INPUT, other);
                        std::thread::sleep(std::time::Duration::from_millis(2500));
                        let (mut now, mut max) = (0u32, 0u32);
                        let read = GetVCPFeatureAndVCPFeatureReply(monitor, INPUT, None, &mut now, Some(&mut max)) != 0;
                        if !read || now & 0xFF != before {
                            inputs.push(before);
                            break;
                        }
                    }
                }
                Saving::Nothing => {}
            }
        } else {
            SetVCPFeature(monitor, POWER_MODE, 1);
            if let Some(&before) = inputs.first() {
                let (mut now, mut max) = (0u32, 0u32);
                if GetVCPFeatureAndVCPFeatureReply(monitor, INPUT, None, &mut now, Some(&mut max)) != 0 && now & 0xFF != before && saving(monitor) != Saving::Off {
                    SetVCPFeature(monitor, INPUT, before);
                }
            }
        }
    });
    if !off { inputs.clear(); }
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    (*(list.0 as *mut Vec<HMONITOR>)).push(monitor);
    true.into()
}

fn each_monitor(mut f: impl FnMut(HANDLE, String)) {
    unsafe {
        let mut screens: Vec<HMONITOR> = Vec::new();
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut screens as *mut _ as isize));
        for screen in screens {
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
                f(p.hPhysicalMonitor, name);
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
    each_monitor(|monitor, name| unsafe {
        let (mut c, mut m) = (0u32, 0u32);
        let ok = GetVCPFeatureAndVCPFeatureReply(monitor, BRIGHTNESS, None, &mut c, Some(&mut m)) != 0;
        println!("Monitor \"{name}\": brightness {}", if ok { format!("{c} of {m}") } else { "not answering (off)".into() });
    });
    if off {
        // A separate run puts them back, so remember nothing here: restore by the saved list in this same process.
        std::thread::sleep(std::time::Duration::from_secs(6));
        apply(false);
        println!("Monitors restored.");
    }
}

/// Same as `set_off(false)` but waits until done; used when the server is shutting down.
pub fn restore_now() {
    if OFF.swap(false, Ordering::SeqCst) {
        apply(false);
    }
}

/// For each monitor: its name, whether it answers the power command, and what it says about it.
pub fn report() -> Vec<(String, &'static str, String)> {
    let mut out = Vec::new();
    each_monitor(|monitor, name| unsafe {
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
            Saving::Input(_) => "is put to sleep on an unused input while streaming (wake it with its input button)",
            Saving::Nothing => "does not answer power or brightness commands (it stays on)",
        };
        out.push((name, what, detail));
    });
    out
}
