//! the warning and the break screen. both are layered, topmost windows that never take
//! focus. clicks on their buttons go to the app's message window as WM_ACTION, so nothing
//! here borrows the app's state from inside a window procedure.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, HTCLIENT, IDC_ARROW,
    IDC_HAND, LoadCursorW, MA_NOACTIVATE, PostMessageW, RegisterClassW, SPI_GETCLIENTAREAANIMATION,
    SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursor, ShowWindow,
    SystemParametersInfoW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::{BOOL, w};

use super::gfx::{
    Align, Color, Font, Image, Pen, REGULAR, SEMIBOLD, Surface, contains, measure, rect, rgba,
};
use super::hotkey;
use crate::config::KeySpec;
use crate::queue::Break;

/// sent to the app's message window with the button's action in wParam
pub const WM_ACTION: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;
/// sent when a button's hover changed, so the app redraws
pub const WM_REDRAW: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum ButtonAction {
    Skip = 1,
    Postpone = 2,
    /// closes the warning, in strict mode where it can't skip
    Dismiss = 3,
}

impl ButtonAction {
    pub fn from_wparam(w: WPARAM) -> Option<ButtonAction> {
        [Self::Skip, Self::Postpone, Self::Dismiss]
            .into_iter()
            .find(|a| *a as usize == w.0)
    }
}

/// the buttons a window shows: skip and postpone, when allowed, with their shortcuts
#[derive(Clone, Copy)]
pub struct Buttons {
    pub skip: Option<Button>,
    pub postpone: Option<Button>,
}

#[derive(Clone, Copy)]
pub struct Button {
    pub key: Option<KeySpec>,
}

/// where each window's buttons are, and which one the pointer is over. read by the window
/// procedure, which can't reach the app's state.
#[derive(Default)]
struct Hits {
    buttons: Vec<(D2D_RECT_F, ButtonAction)>,
    hover: Option<ButtonAction>,
    pressed: Option<ButtonAction>,
    tracking: bool,
}

thread_local! {
    static HITS: RefCell<HashMap<isize, Hits>> = RefCell::new(HashMap::new());
    static OWNER: RefCell<Option<HWND>> = const { RefCell::new(None) };
}

fn hover_of(window: HWND) -> Option<ButtonAction> {
    HITS.with(|h| h.borrow().get(&(window.0 as isize)).and_then(|h| h.hover))
}

fn set_buttons(window: HWND, buttons: Vec<(D2D_RECT_F, ButtonAction)>) {
    HITS.with(|h| {
        let mut map = h.borrow_mut();
        let hits = map.entry(window.0 as isize).or_default();
        if hits
            .hover
            .is_some_and(|a| !buttons.iter().any(|(_, b)| *b == a))
        {
            hits.hover = None;
        }
        hits.buttons = buttons;
    });
}

const CLASS: windows::core::PCWSTR = w!("OmmaOverlay");

/// registers the overlays' window class. `owner` is the app's message window, which gets
/// their button clicks.
pub fn register(owner: HWND) {
    OWNER.with(|o| *o.borrow_mut() = Some(owner));
    // SAFETY: the class's strings are static, and its procedure lives as long as the program
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&class);
    }
}

fn post_owner(message: u32, wparam: usize) {
    if let Some(owner) = OWNER.with(|o| *o.borrow()) {
        // SAFETY: posting copies the values; the owner outlives every overlay
        let _ = unsafe { PostMessageW(Some(owner), message, WPARAM(wparam), LPARAM(0)) };
    }
}

unsafe extern "system" fn overlay_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let key = window.0 as isize;
    let point = || {
        let x = (lparam.0 & 0xffff) as i16 as f32;
        let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
        (x, y)
    };
    match message {
        // a click mustn't take focus from the app the user is typing in
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let (x, y) = point();
            let (changed, start_tracking) = HITS.with(|h| {
                let mut map = h.borrow_mut();
                let hits = map.entry(key).or_default();
                let over = hits
                    .buttons
                    .iter()
                    .find(|(r, _)| contains(r, x, y))
                    .map(|(_, a)| *a);
                let changed = over != hits.hover;
                hits.hover = over;
                let start = !hits.tracking;
                hits.tracking = true;
                (changed, start)
            });
            if start_tracking {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                // SAFETY: `track` is sized and names this window
                let _ = unsafe { TrackMouseEvent(&mut track) };
            }
            if changed {
                post_owner(WM_REDRAW, 0);
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            let changed = HITS.with(|h| {
                let mut map = h.borrow_mut();
                let hits = map.entry(key).or_default();
                hits.tracking = false;
                hits.pressed = None;
                hits.hover.take().is_some()
            });
            if changed {
                post_owner(WM_REDRAW, 0);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            HITS.with(|h| {
                if let Some(hits) = h.borrow_mut().get_mut(&key) {
                    hits.pressed = hits.hover;
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            let clicked = HITS.with(|h| {
                let mut map = h.borrow_mut();
                let hits = map.get_mut(&key)?;
                let pressed = hits.pressed.take()?;
                hits.buttons
                    .iter()
                    .any(|(r, a)| *a == pressed && contains(r, x, y))
                    .then_some(pressed)
            });
            if let Some(action) = clicked {
                post_owner(WM_ACTION, action as usize);
            }
            return LRESULT(0);
        }
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            let cursor = if hover_of(window).is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            // SAFETY: a system cursor, shared and never freed
            unsafe { SetCursor(LoadCursorW(None, cursor).ok()) };
            return LRESULT(1);
        }
        _ => {}
    }
    // SAFETY: the default handling for everything else
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// a topmost, layered window that never takes focus and has no taskbar button
fn make_window(r: RECT) -> Option<HWND> {
    // SAFETY: the class is registered by `register`; the window is destroyed by its owner
    let made = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("omma"),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        )
    };
    if let Err(e) = &made {
        log!("can't make an overlay window at {r:?}: {e}");
    }
    made.ok()
}

fn show(window: HWND) {
    // SAFETY: a window this module made
    let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
}

fn destroy(window: HWND) {
    HITS.with(|h| h.borrow_mut().remove(&(window.0 as isize)));
    // SAFETY: a window this module made, destroyed once
    let _ = unsafe { DestroyWindow(window) };
}

/// whether the system's animation setting is on. off is Windows' "reduce motion"
pub fn animations_on() -> bool {
    let mut on = BOOL(1);
    // SAFETY: the parameter fills a BOOL
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut BOOL as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_err() || on.as_bool()
}

/// a monitor's whole area, its work area (without the taskbar) and its scale
#[derive(Clone, Copy)]
struct Monitor {
    area: RECT,
    work: RECT,
    scale: f32,
}

fn monitor_info(monitor: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is sized as the call requires
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let (mut dx, mut dy) = (96u32, 96u32);
    // SAFETY: plain out-parameters
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    Some(Monitor {
        area: info.rcMonitor,
        work: info.rcWork,
        scale: dx.max(96) as f32 / 96.0,
    })
}

fn monitors() -> Vec<Monitor> {
    let mut found: Vec<HMONITOR> = Vec::new();
    unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `monitors` passes its Vec, alive for the whole enumeration
        unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) }.push(m);
        true.into()
    }
    // SAFETY: the callback runs only during the call
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut found as *mut _ as isize),
        )
    };
    found.into_iter().filter_map(monitor_info).collect()
}

// the palette: a calm blue for the bead's liquid, white text on dark glass
const LIQUID_TOP: Color = (0.47, 0.78, 0.98, 1.0);
const LIQUID_BOTTOM: Color = (0.16, 0.45, 0.86, 1.0);
const GLASS: Color = (1.0, 1.0, 1.0, 0.10);
const GLASS_EDGE: Color = (1.0, 1.0, 1.0, 0.32);
const TEXT: Color = (1.0, 1.0, 1.0, 0.96);
const TEXT_DIM: Color = (1.0, 1.0, 1.0, 0.62);

/// a bead: a glass ball whose liquid stands at `level`, 0 to 1, with `label` across it
fn draw_bead(pen: &Pen, cx: f32, cy: f32, radius: f32, level: f32, label: &str, font: &Font) {
    pen.fill_circle(cx, cy, radius, GLASS);
    let level = level.clamp(0.0, 1.0);
    if level > 0.0 {
        pen.clip_circle(cx, cy, radius, |pen| {
            let top = cy + radius - 2.0 * radius * level;
            pen.fill_gradient(
                rect(cx - radius, top, cx + radius, cy + radius),
                LIQUID_TOP,
                LIQUID_BOTTOM,
            );
            // the liquid's surface catches the light
            pen.fill_rect(
                rect(cx - radius, top, cx + radius, top + radius * 0.025),
                (1.0, 1.0, 1.0, 0.35),
            );
        });
    }
    // a soft highlight, up and to the left
    pen.fill_circle(
        cx - radius * 0.35,
        cy - radius * 0.42,
        radius * 0.22,
        (1.0, 1.0, 1.0, 0.10),
    );
    pen.stroke_circle(cx, cy, radius - 0.75, GLASS_EDGE, 1.5);
    if !label.is_empty() {
        pen.text(
            label,
            rect(cx - radius, cy - radius, cx + radius, cy + radius),
            font,
            Align::Center,
            TEXT,
        );
    }
}

/// a capsule button with its title and its shortcut's hint after it
fn draw_button(
    pen: &Pen,
    r: D2D_RECT_F,
    title: &str,
    hint: Option<&str>,
    hover: bool,
    scale: f32,
    solid: bool,
) {
    let h = r.bottom - r.top;
    let fill = match (solid, hover) {
        (true, false) => rgba(255, 255, 255, 0.12),
        (true, true) => rgba(255, 255, 255, 0.22),
        (false, false) => rgba(255, 255, 255, 0.14),
        (false, true) => rgba(255, 255, 255, 0.26),
    };
    pen.fill_round(r, h / 2.0, fill);
    pen.stroke_round(r, h / 2.0, (1.0, 1.0, 1.0, 0.22), 1.0 * scale);
    let title_font = Font {
        size: 15.0 * scale,
        weight: SEMIBOLD,
    };
    let hint_font = Font {
        size: 12.0 * scale,
        weight: REGULAR,
    };
    match hint {
        Some(hint) => {
            let (tw, _) = measure(title, &title_font, f32::MAX);
            let (hw, _) = measure(hint, &hint_font, f32::MAX);
            let gap = 8.0 * scale;
            let left = (r.left + r.right - tw - gap - hw) / 2.0;
            pen.text(
                title,
                rect(left, r.top, left + tw + 1.0, r.bottom),
                &title_font,
                Align::Leading,
                TEXT,
            );
            pen.text(
                hint,
                rect(left + tw + gap, r.top, left + tw + gap + hw + 1.0, r.bottom),
                &hint_font,
                Align::Leading,
                TEXT_DIM,
            );
        }
        None => pen.text(title, r, &title_font, Align::Center, TEXT),
    }
}

/// a button's width for its title and hint
fn button_width(title: &str, hint: Option<&str>, scale: f32, padding: f32, min: f32) -> f32 {
    let (tw, _) = measure(
        title,
        &Font {
            size: 15.0 * scale,
            weight: SEMIBOLD,
        },
        f32::MAX,
    );
    let hw = hint.map_or(0.0, |hint| {
        measure(
            hint,
            &Font {
                size: 12.0 * scale,
                weight: REGULAR,
            },
            f32::MAX,
        )
        .0 + 8.0 * scale
    });
    (tw + hw + padding * scale).max(min * scale)
}

/// how a row of buttons is sized, in points
struct RowStyle {
    height: f32,
    gap: f32,
    /// each button is as wide as its title and hint plus this, and no narrower than `min`
    padding: f32,
    min: f32,
}

/// lays out a centred row of buttons whose top is at `top`
fn button_row(
    specs: &[(ButtonAction, &str, Option<String>)],
    center_x: f32,
    top: f32,
    style: RowStyle,
    scale: f32,
) -> Vec<(D2D_RECT_F, ButtonAction)> {
    let RowStyle {
        height,
        gap,
        padding,
        min,
    } = style;
    let (height, gap) = (height * scale, gap * scale);
    let widths: Vec<f32> = specs
        .iter()
        .map(|(_, title, hint)| button_width(title, hint.as_deref(), scale, padding, min))
        .collect();
    let total = widths.iter().sum::<f32>() + gap * specs.len().saturating_sub(1) as f32;
    let mut x = center_x - total / 2.0;
    specs
        .iter()
        .zip(widths)
        .map(|((action, _, _), w)| {
            let r = rect(x, top, x + w, top + height);
            x += w + gap;
            (r, *action)
        })
        .collect()
}

fn title_of(action: ButtonAction) -> &'static str {
    match action {
        ButtonAction::Skip => "Skip",
        ButtonAction::Postpone => "Postpone",
        ButtonAction::Dismiss => "Dismiss",
    }
}

/// how long the warning and the break screen take to fade in and out
fn fade_in() -> Duration {
    if animations_on() {
        Duration::from_millis(600)
    } else {
        Duration::from_millis(250)
    }
}
const FADE_OUT: Duration = Duration::from_millis(300);
const WARNING_FADE: Duration = Duration::from_millis(220);

/// a fade from `from` to `to` over `length`, started at `begin`
#[derive(Clone, Copy)]
struct Fade {
    begin: Instant,
    length: Duration,
    from: f32,
    to: f32,
}

impl Fade {
    fn at(&self, now: Instant) -> f32 {
        let t = now.saturating_duration_since(self.begin).as_secs_f32()
            / self.length.as_secs_f32().max(0.001);
        let t = t.clamp(0.0, 1.0);
        // ease out
        let eased = 1.0 - (1.0 - t).powi(3);
        self.from + (self.to - self.from) * eased
    }

    fn done(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.begin) >= self.length
    }
}

// ---------------------------------------------------------------------------------------
// the warning

const WARN_W: f32 = 336.0;
const WARN_PAD: f32 = 16.0;
const WARN_BEAD: f32 = 52.0;
const WARN_BUTTON_H: f32 = 36.0;
const WARN_EDGE: f32 = 12.0;

pub struct PreBreakDialog {
    shown: Option<Warning>,
    leaving: Vec<(HWND, Surface, (i32, i32), Fade)>,
}

struct Warning {
    window: HWND,
    surface: Surface,
    origin: (i32, i32),
    scale: f32,
    fade: Fade,
    seconds: u64,
    /// the warning's length, which its bead drains against
    total: u64,
    buttons: Vec<(ButtonAction, &'static str, Option<String>)>,
}

impl PreBreakDialog {
    pub fn new() -> PreBreakDialog {
        PreBreakDialog {
            shown: None,
            leaving: Vec::new(),
        }
    }

    /// `anchor` is the tray icon's rect; without it the warning sits at the bottom right of
    /// the primary display. a skip or postpone key is a global shortcut held by `Hotkeys`;
    /// the button only shows its hint. without skip, the warning offers Dismiss.
    pub fn show(&mut self, seconds: u64, buttons: Buttons, anchor: Option<RECT>) {
        self.hide();
        let point = anchor.map_or(
            POINT {
                x: i32::MAX / 2,
                y: i32::MAX / 2,
            },
            |r| POINT {
                x: (r.left + r.right) / 2,
                y: (r.top + r.bottom) / 2,
            },
        );
        // SAFETY: plain query
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        let Some(m) = monitor_info(monitor) else {
            return;
        };
        let s = m.scale;
        let mut specs = Vec::new();
        if let Some(b) = buttons.postpone {
            specs.push((ButtonAction::Postpone, "Postpone", b.key.map(hotkey::label)));
        }
        match buttons.skip {
            Some(b) => specs.push((ButtonAction::Skip, "Skip", b.key.map(hotkey::label))),
            None => specs.push((ButtonAction::Dismiss, "Dismiss", None)),
        }
        let width = (WARN_W * s).round() as i32;
        let height = ((WARN_PAD * 2.0 + WARN_BEAD + 14.0 + WARN_BUTTON_H) * s).round() as i32;
        let edge = (WARN_EDGE * s).round() as i32;
        let work = m.work;
        // in the corner of the work area nearest the tray icon: over a bottom taskbar, beside
        // a side one, under a top one
        let x = if point.x - work.left < work.right - point.x {
            work.left + edge
        } else {
            work.right - width - edge
        };
        let y = if point.y - work.top < work.bottom - point.y {
            work.top + edge
        } else {
            work.bottom - height - edge
        };
        let r = RECT {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        };
        let Some(window) = make_window(r) else {
            return;
        };
        let Some(surface) = Surface::new(window, width, height) else {
            log!("can't draw the warning ({width}x{height})");
            destroy(window);
            return;
        };
        let fade = Fade {
            begin: Instant::now(),
            length: WARNING_FADE,
            from: 0.0,
            to: 1.0,
        };
        let warning = Warning {
            window,
            surface,
            origin: (x, y),
            scale: s,
            fade,
            seconds,
            total: seconds.max(1),
            buttons: specs,
        };
        warning.draw();
        warning.surface.present(x, y, 0.0);
        show(window);
        self.shown = Some(warning);
    }

    pub fn is_visible(&self) -> bool {
        self.shown.is_some()
    }

    pub fn update_countdown(&mut self, seconds: u64) {
        if let Some(w) = &mut self.shown {
            w.seconds = seconds;
            w.draw();
            w.surface
                .present(w.origin.0, w.origin.1, w.fade.at(Instant::now()));
        }
    }

    pub fn redraw(&self) {
        if let Some(w) = &self.shown {
            w.draw();
            w.surface
                .present(w.origin.0, w.origin.1, w.fade.at(Instant::now()));
        }
    }

    pub fn hide(&mut self) {
        if let Some(w) = self.shown.take() {
            let now = Instant::now();
            let fade = Fade {
                begin: now,
                length: WARNING_FADE,
                from: w.fade.at(now),
                to: 0.0,
            };
            self.leaving.push((w.window, w.surface, w.origin, fade));
        }
    }

    /// steps the fades; true while one runs
    pub fn animate(&mut self, now: Instant) -> bool {
        let mut running = false;
        if let Some(w) = &self.shown
            && !w.fade.done(now)
        {
            w.surface.present(w.origin.0, w.origin.1, w.fade.at(now));
            running = true;
        }
        self.leaving.retain(|(window, surface, origin, fade)| {
            surface.present(origin.0, origin.1, fade.at(now));
            if fade.done(now) {
                destroy(*window);
                false
            } else {
                true
            }
        });
        running || !self.leaving.is_empty()
    }
}

impl Warning {
    fn draw(&self) {
        let s = self.scale;
        let (w, h) = self.surface.size();
        let (w, h) = (w as f32, h as f32);
        let pad = WARN_PAD * s;
        let radius = (WARN_BUTTON_H / 2.0 + WARN_PAD) * s;
        let rows = button_row(
            &self.buttons,
            0.0,
            0.0,
            RowStyle {
                height: WARN_BUTTON_H,
                gap: 8.0,
                padding: 32.0,
                min: 0.0,
            },
            s,
        );
        // the buttons sit at the bottom right, in a row
        let row_w =
            rows.last().map_or(0.0, |(r, _)| r.right) - rows.first().map_or(0.0, |(r, _)| r.left);
        let dx = w - pad - row_w - rows.first().map_or(0.0, |(r, _)| r.left);
        let dy = h - pad - WARN_BUTTON_H * s;
        let rows: Vec<(D2D_RECT_F, ButtonAction)> = rows
            .into_iter()
            .map(|(r, a)| {
                (
                    rect(r.left + dx, r.top + dy, r.right + dx, r.bottom + dy),
                    a,
                )
            })
            .collect();
        let hover = hover_of(self.window);
        let seconds = self.seconds;
        let level = seconds as f32 / self.total as f32;
        let _ = self.surface.draw(|pen| {
            let body = rect(0.5, 0.5, w - 0.5, h - 0.5);
            pen.fill_round(body, radius, rgba(32, 33, 38, 0.97));
            pen.stroke_round(body, radius, rgba(255, 255, 255, 0.14), 1.0);
            let bead_r = WARN_BEAD * s / 2.0;
            let (bx, by) = (pad + bead_r, pad + bead_r);
            draw_bead(
                pen,
                bx,
                by,
                bead_r,
                level,
                "",
                &Font {
                    size: 13.0 * s,
                    weight: SEMIBOLD,
                },
            );
            let text_left = pad + WARN_BEAD * s + 14.0 * s;
            pen.text(
                "Time to rest your eyes",
                rect(text_left, pad, w - pad, pad + 24.0 * s),
                &Font {
                    size: 15.0 * s,
                    weight: SEMIBOLD,
                },
                Align::Leading,
                TEXT,
            );
            pen.text(
                &format!("Your break begins in {}", fmt_seconds(seconds)),
                rect(text_left, pad + 24.0 * s, w - pad, pad + 46.0 * s),
                &Font {
                    size: 13.0 * s,
                    weight: REGULAR,
                },
                Align::Leading,
                TEXT_DIM,
            );
            for ((r, action), (_, title, hint)) in rows.iter().zip(&self.buttons) {
                debug_assert_eq!(title_of(*action), *title);
                draw_button(
                    pen,
                    *r,
                    title,
                    hint.as_deref(),
                    hover == Some(*action),
                    s,
                    true,
                );
            }
        });
        set_buttons(self.window, rows);
    }
}

/// "9s", or "2:05" from 100 seconds up
fn fmt_seconds(seconds: u64) -> String {
    if seconds >= 100 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

// ---------------------------------------------------------------------------------------
// the break screen

/// the bead's diameter, and at most this share of the display's height
const BEAD_SIZE: f32 = 224.0;
const BEAD_SHARE: f32 = 0.28;
const BEAD_GAP: f32 = 40.0;
const TITLE_SIZE: f32 = 34.0;
const BUTTON_H: f32 = 40.0;
/// the buttons appear this long after the screen does, and then take clicks and keys. a key
/// the user was typing as the break began doesn't skip it.
pub const BUTTONS_AFTER: Duration = Duration::from_millis(1140);
/// the backdrop with no image. Windows can't blur what's behind a layered window the way
/// macOS does, so the scrim is darker to keep the desktop from competing with the break
const SCRIM: Color = (0.03, 0.04, 0.06, 0.94);
const IMAGE_OPACITY: f32 = 0.75;

/// a break screen that `show` put up
pub struct Built {
    /// how long after `show` returned the countdown comes into focus
    pub settling: Duration,
    /// whether the break's image loaded, or why not. None when the break has no image
    pub image: Option<Result<(), String>>,
}

pub struct BreakScreen {
    overlays: Vec<Overlay>,
    leaving: Vec<(HWND, Surface, (i32, i32), Fade)>,
    shown_at: Option<Instant>,
    fade: Option<Fade>,
    name: String,
    seconds: u64,
    total: u64,
    buttons: Vec<(ButtonAction, &'static str, Option<String>)>,
    image: Option<Image>,
    buttons_drawn: bool,
}

struct Overlay {
    window: HWND,
    surface: Surface,
    origin: (i32, i32),
    scale: f32,
}

impl BreakScreen {
    pub fn new() -> BreakScreen {
        BreakScreen {
            overlays: Vec::new(),
            leaving: Vec::new(),
            shown_at: None,
            fade: None,
            name: String::new(),
            seconds: 0,
            total: 1,
            buttons: Vec::new(),
            image: None,
            buttons_drawn: false,
        }
    }

    /// covers every display. None when no overlay could be made
    pub fn show(&mut self, brk: &Break, seconds: u64, buttons: Buttons) -> Option<Built> {
        self.hide();
        self.name = brk.name.clone();
        self.seconds = seconds;
        self.total = brk.duration.as_secs().max(1);
        self.buttons_drawn = false;
        self.buttons.clear();
        if let Some(b) = buttons.skip {
            self.buttons
                .push((ButtonAction::Skip, "Skip", b.key.map(hotkey::label)));
        }
        if let Some(b) = buttons.postpone {
            self.buttons
                .push((ButtonAction::Postpone, "Postpone", b.key.map(hotkey::label)));
        }
        let image = brk.image.as_deref().map(|path| {
            let loaded = Image::load(path);
            let result = loaded
                .is_some()
                .then_some(())
                .ok_or_else(|| cant_show(path));
            self.image = loaded;
            result
        });
        if brk.image.is_none() {
            self.image = None;
        }

        for m in monitors() {
            let r = m.area;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let Some(window) = make_window(r) else {
                continue;
            };
            let Some(surface) = Surface::new(window, w, h) else {
                log!("can't draw the break screen ({w}x{h})");
                destroy(window);
                continue;
            };
            self.overlays.push(Overlay {
                window,
                surface,
                origin: (r.left, r.top),
                scale: m.scale,
            });
        }
        if self.overlays.is_empty() {
            return None;
        }
        let length = fade_in();
        let now = Instant::now();
        self.fade = Some(Fade {
            begin: now,
            length,
            from: 0.0,
            to: 1.0,
        });
        self.shown_at = Some(now);
        for o in &self.overlays {
            self.draw(o);
            o.surface.present(o.origin.0, o.origin.1, 0.0);
            show(o.window);
        }
        Some(Built {
            settling: length,
            image,
        })
    }

    pub fn is_visible(&self) -> bool {
        !self.overlays.is_empty()
    }

    /// each overlay's place and scale, for the log
    pub fn screens(&self) -> String {
        self.overlays
            .iter()
            .map(|o| {
                let (w, h) = o.surface.size();
                format!("{w}x{h} at {:?} x{}", o.origin, o.scale)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// whether the buttons are up and take their keys
    pub fn buttons_ready(&self) -> bool {
        self.shown_at.is_some_and(|t| t.elapsed() >= BUTTONS_AFTER)
    }

    pub fn update_countdown(&mut self, seconds: u64) {
        self.seconds = seconds;
        self.redraw();
    }

    pub fn redraw(&self) {
        let alpha = self.alpha(Instant::now());
        for o in &self.overlays {
            self.draw(o);
            o.surface.present(o.origin.0, o.origin.1, alpha);
        }
    }

    fn alpha(&self, now: Instant) -> f32 {
        self.fade.map_or(1.0, |f| f.at(now))
    }

    pub fn hide(&mut self) {
        let now = Instant::now();
        let from = self.alpha(now);
        for o in self.overlays.drain(..) {
            HITS.with(|h| h.borrow_mut().remove(&(o.window.0 as isize)));
            let fade = Fade {
                begin: now,
                length: if animations_on() {
                    FADE_OUT
                } else {
                    Duration::from_millis(120)
                },
                from,
                to: 0.0,
            };
            self.leaving.push((o.window, o.surface, o.origin, fade));
        }
        self.shown_at = None;
        self.fade = None;
        self.image = None;
    }

    /// steps the fades and brings in the buttons on time; true while there's more to do
    pub fn animate(&mut self, now: Instant) -> bool {
        let mut running = false;
        if let Some(fade) = self.fade
            && !self.overlays.is_empty()
        {
            if !fade.done(now) {
                running = true;
                for o in &self.overlays {
                    o.surface.present(o.origin.0, o.origin.1, fade.at(now));
                }
            }
            if !self.buttons_drawn {
                if self.buttons_ready() {
                    self.buttons_drawn = true;
                    self.redraw();
                } else {
                    running = true;
                }
            }
        }
        self.leaving.retain(|(window, surface, origin, fade)| {
            surface.present(origin.0, origin.1, fade.at(now));
            if fade.done(now) {
                destroy(*window);
                false
            } else {
                true
            }
        });
        running || !self.leaving.is_empty()
    }

    fn draw(&self, o: &Overlay) {
        let s = o.scale;
        let (w, h) = o.surface.size();
        let (w, h) = (w as f32, h as f32);
        let bead = (BEAD_SIZE * s).min(h * BEAD_SHARE);
        let (cx, cy) = (w / 2.0, h / 2.0);
        let gap = BEAD_GAP * s;
        let title_font = Font {
            size: TITLE_SIZE * s,
            weight: SEMIBOLD,
        };
        let count_font = Font {
            size: bead * 0.24,
            weight: SEMIBOLD,
        };
        let rows = if self.buttons_drawn {
            button_row(
                &self.buttons,
                cx,
                cy + bead / 2.0 + gap,
                RowStyle {
                    height: BUTTON_H,
                    gap: 12.0,
                    padding: 64.0,
                    min: 120.0,
                },
                s,
            )
        } else {
            Vec::new()
        };
        let hover = hover_of(o.window);
        let level = self.seconds as f32 / self.total as f32;
        let count = fmt_count(self.seconds);
        let _ = o.surface.draw(|pen| {
            match &self.image {
                Some(image) => {
                    pen.fill_rect(rect(0.0, 0.0, w, h), (0.0, 0.0, 0.0, 1.0));
                    pen.image_cover(image, rect(0.0, 0.0, w, h), IMAGE_OPACITY);
                }
                None => pen.fill_rect(rect(0.0, 0.0, w, h), SCRIM),
            }
            let title_w = (w * 0.7).min(900.0 * s);
            let title_bottom = cy - bead / 2.0 - gap;
            pen.text(
                &self.name,
                rect(
                    cx - title_w / 2.0,
                    title_bottom - 160.0 * s,
                    cx + title_w / 2.0,
                    title_bottom,
                ),
                &title_font,
                Align::Center,
                TEXT,
            );
            draw_bead(pen, cx, cy, bead / 2.0, level, &count, &count_font);
            for ((r, action), (_, title, hint)) in rows.iter().zip(&self.buttons) {
                draw_button(
                    pen,
                    *r,
                    title,
                    hint.as_deref(),
                    hover == Some(*action),
                    s,
                    false,
                );
            }
        });
        set_buttons(o.window, rows);
    }
}

/// a clock-style countdown, with the same format throughout the break
fn fmt_count(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// the problem a break reports for an image it can't show
fn cant_show(path: &Path) -> String {
    format!("can't show {} as an image", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warning_counts_in_seconds_then_minutes() {
        assert_eq!(fmt_seconds(9), "9s");
        assert_eq!(fmt_seconds(99), "99s");
        assert_eq!(fmt_seconds(100), "1:40");
        assert_eq!(fmt_seconds(600), "10:00");
    }

    #[test]
    fn the_break_counts_like_a_clock() {
        assert_eq!(fmt_count(5), "0:05");
        assert_eq!(fmt_count(60), "1:00");
        assert_eq!(fmt_count(305), "5:05");
    }
}
