//! do-not-disturb. Windows lets any program list processes and windows, so every rule works
//! without asking for a permission.

use std::fmt;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, MAX_PATH, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};
use windows::core::BOOL;

use crate::config::{AppName, DoNotDisturb, TitlePattern};

/// a do-not-disturb rule that held, with the app's name or the window's title
pub enum Reason {
    Running(String),
    Frontmost(String),
    Fullscreen(String),
    Window(String),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Reason::Running(app) => write!(f, "{app} is running"),
            Reason::Frontmost(app) => write!(f, "{app} is in front"),
            Reason::Fullscreen(app) => write!(f, "{app} is fullscreen"),
            // a line break in a title would split a menu item
            Reason::Window(title) => {
                write!(f, "“{}” is on screen", title.replace(char::is_control, " "))
            }
        }
    }
}

/// the first rule that holds now
pub fn should_suppress(dnd: &DoNotDisturb) -> Option<Reason> {
    let front = foreground_window();
    if !dnd.apps_in_front.is_empty()
        && let Some(exe) = front.and_then(window_exe)
        && app_matches(&dnd.apps_in_front, &exe)
    {
        return Some(Reason::Frontmost(display_name(&exe)));
    }
    if !dnd.apps_running.is_empty()
        && let Some(exe) = running_exes()
            .into_iter()
            .find(|exe| app_matches(&dnd.apps_running, exe))
    {
        return Some(Reason::Running(display_name(&exe)));
    }
    if dnd.fullscreen
        && let Some(window) = front
        && is_fullscreen(window)
    {
        let name = window_exe(window).map_or_else(|| "an app".into(), |exe| display_name(&exe));
        return Some(Reason::Fullscreen(name));
    }
    matching_title(&dnd.window_titles).map(Reason::Window)
}

/// whether a rule names part of the program's file name
fn app_matches(rules: &[AppName], exe: &str) -> bool {
    let exe = exe.to_lowercase();
    rules
        .iter()
        .map(AppName::as_str)
        .any(|rule| exe.contains(rule))
}

/// `Zoom.exe` reads as `Zoom`
fn display_name(exe: &str) -> String {
    Path::new(exe)
        .file_stem()
        .map_or_else(|| exe.into(), |stem| stem.to_string_lossy().into_owned())
}

fn foreground_window() -> Option<HWND> {
    // SAFETY: no arguments
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then_some(window)
}

/// the file names of every running process, such as `Zoom.exe`
fn running_exes() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: a snapshot of every process; closed below
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return names;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry` is sized as the calls require, and the snapshot is open
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        names.push(wide_to_string(&entry.szExeFile));
        // SAFETY: as above
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    // SAFETY: the snapshot was opened above and isn't used again
    let _ = unsafe { CloseHandle(snapshot) };
    names
}

/// the file name of the program that owns `window`
fn window_exe(window: HWND) -> Option<String> {
    let mut pid = 0;
    // SAFETY: `pid` outlives the call
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    // SAFETY: a query-only handle; closed below
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = [0u16; MAX_PATH as usize * 4];
    let mut len = buffer.len() as u32;
    // SAFETY: `len` holds the buffer's length in characters, as the call expects
    let named = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    };
    // SAFETY: opened above and not used again
    let _ = unsafe { CloseHandle(process) };
    named.ok()?;
    let path = String::from_utf16_lossy(&buffer[..len as usize]);
    Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// whether `window` covers its whole monitor, as a fullscreen video, game or presentation
/// does. the desktop and the shell's own windows don't count.
fn is_fullscreen(window: HWND) -> bool {
    // SAFETY: no arguments
    if window == unsafe { GetShellWindow() } {
        return false;
    }
    if matches!(
        class_name(window).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return false;
    }
    let mut rect = RECT::default();
    // SAFETY: `rect` outlives the call
    if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return false;
    }
    // SAFETY: plain handle query
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return false;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is sized as the call requires
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let screen = info.rcMonitor;
    rect.left <= screen.left
        && rect.top <= screen.top
        && rect.right >= screen.right
        && rect.bottom >= screen.bottom
}

fn class_name(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: the buffer's length is passed with it
    let len = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

/// the title of the first window on screen that a pattern matches. minimized windows,
/// windows on other virtual desktops and hidden ones don't count.
fn matching_title(patterns: &[TitlePattern]) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    let mut titles: Vec<String> = Vec::new();
    // SAFETY: the callback runs only during the call, while `titles` lives
    let _ = unsafe { EnumWindows(Some(collect_title), LPARAM(&mut titles as *mut _ as isize)) };
    titles
        .into_iter()
        .find(|title| patterns.iter().any(|p| p.is_match(title)))
}

unsafe extern "system" fn collect_title(window: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `matching_title` passes a pointer to its Vec, alive for the whole enumeration
    let titles = unsafe { &mut *(lparam.0 as *mut Vec<String>) };
    if is_on_screen(window) {
        // SAFETY: plain handle query
        let len = unsafe { GetWindowTextLengthW(window) };
        if len > 0 {
            let mut buffer = vec![0u16; len as usize + 1];
            // SAFETY: the buffer's length is passed with it
            let read = unsafe { GetWindowTextW(window, &mut buffer) };
            titles.push(String::from_utf16_lossy(&buffer[..read.max(0) as usize]));
        }
    }
    true.into()
}

fn is_on_screen(window: HWND) -> bool {
    // SAFETY: plain handle queries
    if !unsafe { IsWindowVisible(window) }.as_bool() || unsafe { IsIconic(window) }.as_bool() {
        return false;
    }
    // a window on another virtual desktop, or a suspended UWP app's, is cloaked
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a DWORD, as DWMWA_CLOAKED fills
    let read = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
    };
    read.is_err() || cloaked == 0
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_matches_part_of_the_file_name_ignoring_case() {
        let rules: Vec<AppName> = vec!["zoom".to_string().try_into().unwrap()];
        assert!(app_matches(&rules, "Zoom.exe"));
        assert!(app_matches(&rules, "CptHost_zoom.exe"));
        assert!(!app_matches(&rules, "Teams.exe"));
    }

    #[test]
    fn the_name_drops_the_extension() {
        assert_eq!(display_name("Zoom.exe"), "Zoom");
        assert_eq!(display_name("notepad"), "notepad");
    }
}
