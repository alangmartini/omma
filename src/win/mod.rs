//! the Windows app. everything runs on the main thread: a hidden message window owns the
//! tray icon, the timers and the global shortcuts, and the App state lives in a
//! thread-local RefCell that the window procedure borrows for each message. nothing that
//! pumps messages (the tray menu, opening a file) runs while it's borrowed.

mod activity;
mod gfx;
mod hotkey;
mod overlay;
mod sound;
mod startup;
mod tray;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, HMENU, HWND_MESSAGE, KillTimer, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SW_SHOWNORMAL, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_CONTEXTMENU,
    WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::{self, Config, ConfigError, DndAction, KeySpec};
use crate::ipc::{Command, Reply, Request, Server};
use crate::queue::BreakType;
use crate::scheduler::{Core, Event, Phase, fmt_duration};
use hotkey::{Action, Hotkeys};
use overlay::{BreakScreen, Button, ButtonAction, Buttons, PreBreakDialog, WM_ACTION, WM_REDRAW};
use tray::{Icons, TRAY_MESSAGE};

const TRAY_ICON_SVG: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/tray-icon.svg"));
const TRAY_ICON_INCOMING_SVG: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tray-icon-incoming.svg"
));
const TRAY_ICON_DISABLED_SVG: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tray-icon-disabled.svg"
));

/// the tray icon blinks, and the timer ticks fast, this many seconds before the warning
const INCOMING_WINDOW_SECS: u64 = 60;
const FAST_TICK_MS: u32 = 200;
const SLOW_TICK_MS: u32 = 1000;
/// frames while a fade runs
const ANIMATION_MS: u32 = 16;
const TICK_TIMER: usize = 1;
const ANIMATION_TIMER: usize = 2;
/// the config file is checked for changes at most this often
const CONFIG_POLL: Duration = Duration::from_secs(1);
/// the config error, do-not-disturb and problem items are cut to this many characters
const MENU_CHARS: usize = 72;
/// the docs, from their first page
const HELP_URL: &str = "https://museslabs.org/docs/omma/introduction/";

/// hotkey ids: the warning's shortcuts from 1, the break screen's keys from 11
const WARNING_HOTKEYS: i32 = 1;
const BREAK_HOTKEYS: i32 = 11;

/// the menu's command ids
const ID_TAKE_BREAK: usize = 100;
const ID_SHORT_BREAK: usize = 101;
const ID_LONG_BREAK: usize = 102;
const ID_ENABLED: usize = 103;
const ID_OPEN_CONFIG: usize = 104;
const ID_HELP: usize = 105;
const ID_QUIT: usize = 106;
const ID_START_AT_LOGIN: usize = 107;
/// pauses are 200 + their index in PAUSES
const ID_PAUSE: usize = 200;

/// the Pause submenu. 0 lasts until midnight.
const PAUSES: [(&str, u64); 4] = [
    ("For 30 minutes", 30 * 60),
    ("For 1 hour", 60 * 60),
    ("For 2 hours", 2 * 60 * 60),
    ("For the rest of the day", 0),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrayIconState {
    #[default]
    Normal,
    Incoming,
    Disabled,
}

/// what stands in for a config file with an error
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fallback {
    Defaults,
    LastGood,
}

impl Fallback {
    fn describe(self) -> &'static str {
        match self {
            Fallback::Defaults => "using the defaults",
            Fallback::LastGood => "kept the last good config",
        }
    }
}

/// the log file, `%LOCALAPPDATA%\omma\omma.log`. it starts over once it passes 1 MB.
fn log_path() -> Option<PathBuf> {
    crate::ipc::runtime_dir().map(|dir| dir.join("omma.log"))
}

/// appends a timestamped line to the log file. a failed write is dropped.
pub fn log_to_file(args: std::fmt::Arguments) {
    use std::io::Write as _;
    let Some(path) = log_path() else {
        return;
    };
    let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(!too_big)
        .write(true)
        .truncate(too_big)
        .open(&path);
    if let Ok(mut file) = file {
        // SAFETY: no arguments
        let t = unsafe { GetLocalTime() };
        let _ = writeln!(
            file,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{}] {args}",
            t.wYear,
            t.wMonth,
            t.wDay,
            t.wHour,
            t.wMinute,
            t.wSecond,
            t.wMilliseconds,
            std::process::id()
        );
    }
}

/// Windows 10 1803 or later, for AF_UNIX sockets. older systems fail to bind and say so.
pub fn check_system() -> anyhow::Result<()> {
    Ok(())
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// a `quit` request, kept open until the tray icon is gone so `omma --quit` returns
    /// once omma has really stopped
    static QUIT_REQUEST: RefCell<Option<Request>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

/// `config_error` is why the file at `config_path` didn't load, with the defaults in its place
pub fn run(
    config: Config,
    config_path: PathBuf,
    config_error: Option<ConfigError>,
    ipc: Server,
) -> anyhow::Result<()> {
    detach_console();
    // SAFETY: once, before any window exists
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    log!("starting, pid {}", std::process::id());
    let window = make_message_window()?;
    overlay::register(window);

    let now = SystemTime::now();
    let app = App::new(window, config, config_path, config_error, ipc, now);
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with_app(|app| {
        app.add_tray_icon();
        app.sync(now);
    });

    let mut msg = MSG::default();
    // SAFETY: the standard message loop; GetMessageW returns 0 on WM_QUIT and -1 on error
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(mut app) = APP.with(|cell| cell.borrow_mut().take()) {
        app.shut_down();
    }
    log!("quit");
    // the client's connection closes here, after the icon is gone
    QUIT_REQUEST.with(|r| r.borrow_mut().take());
    Ok(())
}

/// started from Explorer, a shortcut or the login Run key, omma owns its console window
/// alone; let it go. started from a terminal, the console is shared and stays.
fn detach_console() {
    let mut processes = [0u32; 2];
    // SAFETY: the buffer's length is passed with it
    let count = unsafe { GetConsoleProcessList(&mut processes) };
    if count == 1 {
        // SAFETY: no arguments
        let _ = unsafe { FreeConsole() };
    }
}

fn make_message_window() -> anyhow::Result<HWND> {
    let class = w!("OmmaMessageWindow");
    // SAFETY: the class's strings are static, and its procedure lives as long as the program
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        // a top-level window that's never shown, rather than a message-only one, so it gets
        // the broadcasts (TaskbarCreated, WM_SETTINGCHANGE) that message-only windows miss
        let _ = HWND_MESSAGE;
        Ok(CreateWindowExW(
            Default::default(),
            class,
            w!("omma"),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?)
    }
}

/// the message the shell broadcasts when the taskbar comes back, as after explorer.exe
/// restarts; every tray icon must be added again
fn taskbar_created() -> u32 {
    thread_local! {
        static ID: u32 = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    }
    ID.with(|id| *id)
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TIMER if wparam.0 == TICK_TIMER => {
            let now = SystemTime::now();
            with_app(|app| app.on_tick(now));
        }
        WM_TIMER if wparam.0 == ANIMATION_TIMER => {
            with_app(|app| app.on_frame());
        }
        TRAY_MESSAGE => {
            // with NOTIFYICON_VERSION_4 the event is in the low word of lParam
            let event = (lparam.0 & 0xffff) as u32;
            if event == WM_CONTEXTMENU || event == WM_LBUTTONUP {
                show_menu(window);
            }
        }
        WM_ACTION => {
            if let Some(action) = ButtonAction::from_wparam(wparam) {
                act(|app, now| match action {
                    ButtonAction::Skip => app.core.skip(now),
                    ButtonAction::Postpone => app.core.postpone(now),
                    ButtonAction::Dismiss => {
                        app.warning_dismissed = true;
                        None
                    }
                });
            }
        }
        WM_REDRAW => {
            with_app(|app| {
                app.pre_break_dialog.redraw();
                app.break_screen.redraw();
            });
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            act(|app, now| {
                // a press queued before its shortcuts were released does nothing
                let action = app
                    .warning_keys
                    .action(id)
                    .or_else(|| app.break_keys.action(id))?;
                match action {
                    Action::Skip => app.core.skip(now),
                    Action::Postpone => app.core.postpone(now),
                }
            });
        }
        WM_SETTINGCHANGE => {
            // the taskbar's theme may have changed
            with_app(|app| app.reload_icons());
        }
        m if m == taskbar_created() => {
            with_app(|app| app.add_tray_icon());
        }
        _ => {
            // SAFETY: the default handling for everything else
            return unsafe { DefWindowProcW(window, message, wparam, lparam) };
        }
    }
    LRESULT(0)
}

/// runs a user action, then lets the app react to it
fn act(action: impl FnOnce(&mut App, SystemTime) -> Option<Event>) {
    let now = SystemTime::now();
    with_app(|app| {
        let event = action(app, now);
        app.react(now, event);
    });
}

/// builds the menu from the app's state, tracks it with the state unborrowed, then runs
/// what was chosen
fn show_menu(window: HWND) {
    let Some(menu) = with_app(|app| app.build_menu()) else {
        return;
    };
    let mut point = POINT::default();
    // SAFETY: the menu is ours and lives until DestroyMenu below. the window must be in
    // front for the menu to close when the user clicks elsewhere.
    let chosen = unsafe {
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(window);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            None,
            window,
            None,
        );
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    };
    match chosen {
        0 => {}
        ID_TAKE_BREAK => act(|app, now| app.core.take_break(now, None)),
        ID_SHORT_BREAK => act(|app, now| app.core.take_break(now, Some(BreakType::Short))),
        ID_LONG_BREAK => act(|app, now| app.core.take_break(now, Some(BreakType::Long))),
        ID_ENABLED => act(|app, now| {
            let on = !app.core.is_enabled();
            app.core.set_enabled(now, on)
        }),
        ID_OPEN_CONFIG => {
            if let Some(path) = with_app(|app| app.config_path.clone()) {
                open_config_file(&path);
            }
        }
        ID_HELP => {
            if !open(HELP_URL) {
                log!("can't open {HELP_URL}");
            }
        }
        ID_START_AT_LOGIN => {
            let on = !startup::is_on();
            if let Err(e) = startup::set(on) {
                log!("can't change starting at login: {e}");
            }
        }
        ID_QUIT => quit(),
        id if (ID_PAUSE..ID_PAUSE + PAUSES.len()).contains(&id) => {
            let secs = PAUSES[id - ID_PAUSE].1;
            act(|app, now| {
                let until = match secs {
                    0 => next_midnight(now),
                    secs => now + Duration::from_secs(secs),
                };
                app.core.disable_until(now, Some(until))
            });
        }
        _ => {}
    }
}

fn quit() {
    // SAFETY: ends the message loop in `run`
    unsafe { PostQuitMessage(0) };
}

/// what went wrong outside the config file. each one shows in the menu and in `omma --status`
#[derive(Clone, Default, PartialEq, Eq)]
struct Problems {
    /// why a break's image didn't load
    image: Option<String>,
    /// the shortcuts the last warning or break couldn't take
    shortcuts: Option<String>,
}

impl Problems {
    fn slots(&self) -> [Option<&str>; 2] {
        [&self.image, &self.shortcuts].map(Option::as_deref)
    }
}

struct App {
    window: HWND,
    core: Core,
    config: Config,
    config_path: PathBuf,
    config_mtime: Option<SystemTime>,
    config_checked: Option<SystemTime>,
    config_error: Option<(ConfigError, Fallback)>,
    ipc: Server,
    icons: Icons,
    tray_added: bool,
    problems: Problems,
    break_screen: BreakScreen,
    pre_break_dialog: PreBreakDialog,
    /// the warning's global shortcuts, held while it shows
    warning_keys: Hotkeys,
    /// the break screen's keys, held once its buttons are up
    break_keys: Hotkeys,
    /// the user closed the warning without skipping or postponing; cleared when it ends
    warning_dismissed: bool,
    /// why do-not-disturb held off the last break, while omma waits for the next one
    suppressed: Option<String>,
    shown: Shown,
    animating: bool,
    /// when the last tick ran, to log stalls
    last_tick: Option<Instant>,
}

#[derive(Default)]
struct Shown {
    countdown: Option<u64>,
    tip: String,
    tray_icon: TrayIconState,
    fast_ticks: Option<bool>,
}

impl App {
    fn new(
        window: HWND,
        config: Config,
        config_path: PathBuf,
        config_error: Option<ConfigError>,
        ipc: Server,
        now: SystemTime,
    ) -> App {
        let core = Core::new(config.schedule.clone(), now);
        let config_mtime = file_mtime(&config_path);
        App {
            window,
            core,
            config,
            config_path,
            config_mtime,
            config_checked: None,
            config_error: config_error.map(|e| (e, Fallback::Defaults)),
            ipc,
            icons: Icons::render(
                TRAY_ICON_SVG,
                TRAY_ICON_INCOMING_SVG,
                TRAY_ICON_DISABLED_SVG,
            ),
            tray_added: false,
            problems: Problems::default(),
            break_screen: BreakScreen::new(),
            pre_break_dialog: PreBreakDialog::new(),
            warning_keys: Hotkeys::new(WARNING_HOTKEYS),
            break_keys: Hotkeys::new(BREAK_HOTKEYS),
            warning_dismissed: false,
            suppressed: None,
            shown: Shown::default(),
            animating: false,
            last_tick: None,
        }
    }

    fn add_tray_icon(&mut self) {
        let icon = self.icon_for(self.shown.tray_icon);
        self.tray_added = tray::add(self.window, icon, &self.shown.tip);
    }

    fn reload_icons(&mut self) {
        self.icons.destroy();
        self.icons = Icons::render(
            TRAY_ICON_SVG,
            TRAY_ICON_INCOMING_SVG,
            TRAY_ICON_DISABLED_SVG,
        );
        tray::set_icon(self.window, self.icon_for(self.shown.tray_icon));
    }

    fn icon_for(
        &self,
        state: TrayIconState,
    ) -> Option<windows::Win32::UI::WindowsAndMessaging::HICON> {
        match state {
            TrayIconState::Normal => self.icons.normal,
            TrayIconState::Incoming => self.icons.incoming.or(self.icons.normal),
            TrayIconState::Disabled => self.icons.disabled.or(self.icons.normal),
        }
    }

    fn on_tick(&mut self, now: SystemTime) {
        let clock = Instant::now();
        if let Some(last) = self.last_tick
            && clock.duration_since(last) > Duration::from_secs(3)
        {
            log!(
                "the main thread missed ticks for {:.1} s",
                clock.duration_since(last).as_secs_f32()
            );
        }
        self.last_tick = Some(clock);
        for request in self.ipc.drain() {
            let event = self.handle_request(now, request);
            self.react(now, event);
        }
        self.maybe_reload_config(now);
        // the shell may not have been ready at login
        if !self.tray_added {
            self.add_tray_icon();
        }
        let event = self.core.tick(now, idle_time());
        self.react(now, event);
    }

    fn on_frame(&mut self) {
        let now = Instant::now();
        let warning = self.pre_break_dialog.animate(now);
        let screen = self.break_screen.animate(now);
        if self.break_screen.is_visible()
            && self.break_screen.buttons_ready()
            && !self.break_keys.is_holding()
        {
            self.hold_break_keys();
        }
        if !warning && !screen {
            self.set_animating(false);
        }
    }

    fn set_animating(&mut self, on: bool) {
        if on == self.animating {
            return;
        }
        self.animating = on;
        // SAFETY: a timer on our own window
        unsafe {
            if on {
                SetTimer(Some(self.window), ANIMATION_TIMER, ANIMATION_MS, None);
            } else {
                let _ = KillTimer(Some(self.window), ANIMATION_TIMER);
            }
        }
    }

    fn handle_request(&mut self, now: SystemTime, request: Request) -> Option<Event> {
        let (event, reply) = self.run_command(now, request.command);
        request.reply(&reply);
        if request.command == Command::Quit {
            QUIT_REQUEST.with(|r| *r.borrow_mut() = Some(request));
            quit();
        }
        event
    }

    fn run_command(&mut self, now: SystemTime, command: Command) -> (Option<Event>, Reply) {
        match command {
            Command::TakeBreak => self.cli_take_break(now, None),
            Command::TakeShortBreak => self.cli_take_break(now, Some(BreakType::Short)),
            Command::TakeLongBreak => self.cli_take_break(now, Some(BreakType::Long)),
            Command::Enable => self.cli_set_enabled(now, true),
            Command::Disable => self.cli_set_enabled(now, false),
            Command::Pause(length) => {
                let event = self.core.disable_until(now, now.checked_add(length));
                (
                    event,
                    Ok(format!("paused for {}", fmt_duration(length.as_secs()))),
                )
            }
            Command::Status => (None, Ok(self.status_report(now))),
            Command::Reload => {
                let reply = self.reload_config();
                if let Err(text) = &reply {
                    log!("{text}");
                }
                (None, reply)
            }
            Command::Quit => (None, Ok("quitting".into())),
        }
    }

    fn cli_take_break(
        &mut self,
        now: SystemTime,
        kind: Option<BreakType>,
    ) -> (Option<Event>, Reply) {
        let event = self.core.take_break(now, kind);
        let reply = if event.is_some() {
            Ok(format!("break started: {}", self.core.current().name))
        } else if self.core.is_enabled() {
            Err("a break is already running".into())
        } else {
            Err("omma is disabled".into())
        };
        (event, reply)
    }

    fn cli_set_enabled(&mut self, now: SystemTime, on: bool) -> (Option<Event>, Reply) {
        let unchanged = match self.core.phase() {
            Phase::Disabled { until } => !on && until.is_none(),
            _ => on,
        };
        let event = self.core.set_enabled(now, on);
        let state = if on { "enabled" } else { "disabled" };
        let text = if unchanged {
            format!("already {state}")
        } else {
            state.into()
        };
        (event, Ok(text))
    }

    fn status_report(&self, now: SystemTime) -> String {
        let error = self
            .config_error
            .as_ref()
            .map(|(e, fallback)| self.describe_config_error(e, *fallback));
        [
            Some(self.core.status_text(now)),
            self.suppressed.clone(),
            error,
        ]
        .into_iter()
        .flatten()
        .chain(
            self.problems
                .slots()
                .into_iter()
                .flatten()
                .map(String::from),
        )
        .collect::<Vec<_>>()
        .join("\n")
    }

    fn react(&mut self, now: SystemTime, event: Option<Event>) {
        if let Some(event) = event {
            self.handle_event(now, event);
        }
        self.sync(now);
    }

    fn handle_event(&mut self, now: SystemTime, event: Event) {
        log!("event: {event:?}");
        let sounds = &self.config.sounds;
        match event {
            Event::Warn => {
                let dnd = &self.config.do_not_disturb;
                self.suppressed = activity::should_suppress(dnd).map(|reason| match dnd.action {
                    DndAction::Skip => format!("Skipped the last break: {reason}"),
                    DndAction::Postpone => format!("Postponed the break: {reason}"),
                });
                if let Some(text) = &self.suppressed {
                    log!("do-not-disturb: {text}");
                    self.core.suppress(now, dnd.action);
                } else if let Some(path) = &sounds.pre_break {
                    sound::play(path);
                }
            }
            Event::BreakEnded { completed: true } => {
                if let Some(path) = &sounds.post_break {
                    sound::play(path);
                }
            }
            Event::BreakStarted | Event::BreakEnded { completed: false } => {}
        }
    }

    /// the only place the warning and the break screen are shown or hidden
    fn sync(&mut self, now: SystemTime) {
        let phase = self.core.phase();
        let remaining = self.core.remaining(now);
        let warning = matches!(phase, Phase::Warning { .. });
        let in_break = matches!(phase, Phase::Break { .. });
        if !warning {
            self.warning_dismissed = false;
        }
        if !matches!(phase, Phase::Waiting { .. }) {
            self.suppressed = None;
        }

        let show_warning =
            warning && !self.config.schedule.pre_break_warning.is_zero() && !self.warning_dismissed;
        if show_warning != self.warning_keys.is_holding() || !show_warning {
            if show_warning {
                if !self.pre_break_dialog.is_visible() {
                    let keys = self.config.keybindings;
                    let wanted: Vec<_> = [
                        (Action::Skip, keys.warning_skip, self.core.can_skip()),
                        (
                            Action::Postpone,
                            keys.warning_postpone,
                            self.core.can_postpone(),
                        ),
                    ]
                    .into_iter()
                    .filter_map(|(action, key, allowed)| Some((action, key.filter(|_| allowed)?)))
                    .collect();
                    let refused = self.warning_keys.hold(self.window, &wanted);
                    set_problem(
                        &mut self.problems.shortcuts,
                        (!refused.is_empty()).then(|| refused.join("; ")),
                    );
                }
            } else {
                self.warning_keys.release(self.window);
            }
        }
        if show_warning != self.pre_break_dialog.is_visible() {
            if show_warning {
                let buttons = self.buttons(
                    self.warning_keys.held(Action::Skip),
                    self.warning_keys.held(Action::Postpone),
                );
                let anchor = tray::rect(self.window);
                self.pre_break_dialog
                    .show(remaining.unwrap_or(0), buttons, anchor);
                log!(
                    "warning: {} s, tray icon at {anchor:?}, shown: {}",
                    remaining.unwrap_or(0),
                    self.pre_break_dialog.is_visible()
                );
                self.shown.countdown = remaining;
                self.set_animating(true);
            } else {
                self.pre_break_dialog.hide();
                self.set_animating(true);
            }
        }

        if in_break != self.break_screen.is_visible() {
            if in_break {
                let keys = self.config.keybindings;
                let buttons = self.buttons(keys.skip, keys.postpone);
                let built =
                    self.break_screen
                        .show(self.core.current(), remaining.unwrap_or(0), buttons);
                log!(
                    "break: \"{}\" {} s, screens: {}",
                    self.core.current().name,
                    remaining.unwrap_or(0),
                    self.break_screen.screens()
                );
                if let Some(built) = built {
                    let built_at = SystemTime::now();
                    self.core.start_countdown_at(now, built_at + built.settling);
                    match built.image {
                        Some(Err(problem)) => set_problem(&mut self.problems.image, Some(problem)),
                        Some(Ok(())) => self.problems.image = None,
                        None => {}
                    }
                }
                self.shown.countdown = remaining;
            } else {
                self.break_keys.release(self.window);
                self.break_screen.hide();
                log!("break screen closed: {}", self.core.status_text(now));
            }
            self.set_animating(true);
        }

        if remaining != self.shown.countdown {
            self.shown.countdown = remaining;
            if let Some(secs) = remaining {
                if self.pre_break_dialog.is_visible() {
                    self.pre_break_dialog.update_countdown(secs);
                }
                if self.break_screen.is_visible() {
                    self.break_screen.update_countdown(secs);
                }
            }
        }

        let tip = format!("omma: {}", self.core.status_text(now));
        if tip != self.shown.tip {
            tray::set_tip(self.window, &tip);
            self.shown.tip = tip;
        }

        let incoming = matches!(phase, Phase::Waiting { .. })
            && remaining.is_some_and(|secs| secs <= INCOMING_WINDOW_SECS);
        let lit = incoming && (!overlay::animations_on() || tray_icon_blink_on(now));
        let state = if matches!(phase, Phase::Disabled { .. }) {
            TrayIconState::Disabled
        } else if lit {
            TrayIconState::Incoming
        } else {
            TrayIconState::Normal
        };
        if state != self.shown.tray_icon {
            self.shown.tray_icon = state;
            tray::set_icon(self.window, self.icon_for(state));
        }
        self.sync_timer(warning || in_break || incoming);
    }

    /// the break screen's skip and postpone keys, once its buttons are up
    fn hold_break_keys(&mut self) {
        let keys = self.config.keybindings;
        let wanted: Vec<_> = [
            (Action::Skip, keys.skip, self.core.can_skip()),
            (Action::Postpone, keys.postpone, self.core.can_postpone()),
        ]
        .into_iter()
        .filter_map(|(action, key, allowed)| Some((action, key.filter(|_| allowed)?)))
        .collect();
        if wanted.is_empty() {
            return;
        }
        let refused = self.break_keys.hold(self.window, &wanted);
        if !refused.is_empty() {
            set_problem(&mut self.problems.shortcuts, Some(refused.join("; ")));
        }
    }

    fn buttons(&self, skip: Option<KeySpec>, postpone: Option<KeySpec>) -> Buttons {
        Buttons {
            skip: self.core.can_skip().then_some(Button { key: skip }),
            postpone: self.core.can_postpone().then_some(Button { key: postpone }),
        }
    }

    /// ticks fast while a countdown is on screen or the warning is near, slowly otherwise
    fn sync_timer(&mut self, fast: bool) {
        if self.shown.fast_ticks == Some(fast) {
            return;
        }
        let interval = if fast { FAST_TICK_MS } else { SLOW_TICK_MS };
        // SAFETY: a timer on our own window; setting it again replaces it
        unsafe { SetTimer(Some(self.window), TICK_TIMER, interval, None) };
        self.shown.fast_ticks = Some(fast);
    }

    fn build_menu(&self) -> HMENU {
        let now = SystemTime::now();
        // SAFETY: the menus are filled here and destroyed by `show_menu`; destroying the
        // main menu destroys its submenu
        unsafe {
            let menu = CreatePopupMenu().unwrap_or_default();
            let disabled = |menu: HMENU, text: &str| {
                let text = HSTRING::from(text);
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &text);
            };
            let item = |menu: HMENU, id: usize, text: &str, checked: bool| {
                let text = HSTRING::from(text);
                let flags = if checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, id, &text);
            };
            let separator = |menu: HMENU| {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            };

            disabled(menu, &self.core.status_text(now));
            if let Some(text) = &self.suppressed {
                disabled(menu, &shorten(text, MENU_CHARS));
            }
            if let Some((error, fallback)) = &self.config_error {
                disabled(menu, &format!("⚠ Config error: {}", fallback.describe()));
                item(
                    menu,
                    ID_OPEN_CONFIG,
                    &shorten(&error.to_string(), MENU_CHARS),
                    false,
                );
            }
            for problem in self.problems.slots().into_iter().flatten() {
                item(
                    menu,
                    ID_OPEN_CONFIG,
                    &format!("⚠ {}", shorten(&capitalized(problem), MENU_CHARS)),
                    false,
                );
            }
            separator(menu);
            item(menu, ID_TAKE_BREAK, "Take a break now", false);
            item(menu, ID_SHORT_BREAK, "Take a short break", false);
            item(menu, ID_LONG_BREAK, "Take a long break", false);
            separator(menu);
            let pauses = CreatePopupMenu().unwrap_or_default();
            for (n, (title, _)) in PAUSES.iter().enumerate() {
                item(pauses, ID_PAUSE + n, title, false);
            }
            let _ = AppendMenuW(menu, MF_POPUP, pauses.0 as usize, w!("Pause"));
            item(menu, ID_ENABLED, "Enabled", self.core.is_enabled());
            separator(menu);
            item(menu, ID_OPEN_CONFIG, "Open config…", false);
            item(menu, ID_START_AT_LOGIN, "Start at login", startup::is_on());
            item(menu, ID_HELP, "Help…", false);
            separator(menu);
            disabled(menu, concat!("omma ", env!("CARGO_PKG_VERSION")));
            item(menu, ID_QUIT, "Quit omma", false);
            menu
        }
    }

    fn maybe_reload_config(&mut self, now: SystemTime) {
        if self
            .config_checked
            .is_some_and(|t| now.duration_since(t).is_ok_and(|d| d < CONFIG_POLL))
        {
            return;
        }
        self.config_checked = Some(now);
        if file_mtime(&self.config_path) != self.config_mtime {
            let (Ok(text) | Err(text)) = self.reload_config();
            log!("{text}");
        }
    }

    fn reload_config(&mut self) -> Reply {
        self.config_mtime = file_mtime(&self.config_path);
        match Config::from_file(&self.config_path) {
            Ok(new) => {
                self.core.reconfigure(new.schedule.clone());
                self.config = new;
                self.problems.image = None;
                self.config_error = None;
                Ok("reloaded the config".into())
            }
            Err(e) => {
                let fallback = match self.config_error {
                    Some((_, Fallback::Defaults)) => Fallback::Defaults,
                    _ => Fallback::LastGood,
                };
                let text = self.describe_config_error(&e, fallback);
                self.config_error = Some((e, fallback));
                Err(text)
            }
        }
    }

    fn describe_config_error(&self, error: &ConfigError, fallback: Fallback) -> String {
        format!(
            "{}: {error}; {}",
            self.config_path.display(),
            fallback.describe()
        )
    }

    fn shut_down(&mut self) {
        self.warning_keys.release(self.window);
        self.break_keys.release(self.window);
        self.pre_break_dialog.hide();
        self.break_screen.hide();
        tray::remove(self.window);
        self.icons.destroy();
    }
}

/// replaces a problem and logs it when it's new
fn set_problem(slot: &mut Option<String>, problem: Option<String>) {
    if let Some(text) = &problem
        && slot.as_ref() != Some(text)
    {
        log!("{text}");
    }
    *slot = problem;
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// `text` cut to `chars` characters, with an ellipsis when it was longer
fn shorten(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.into(),
    }
}

/// each half of the blink lasts a whole number of fast ticks
const BLINK_HALF_MS: u128 = 600;

fn tray_icon_blink_on(now: SystemTime) -> bool {
    now.duration_since(UNIX_EPOCH)
        .is_ok_and(|elapsed| (elapsed.as_millis() / BLINK_HALF_MS).is_multiple_of(2))
}

/// time since the last keyboard or mouse input to any app. needs no permission.
fn idle_time() -> Duration {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is sized as the call requires
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return Duration::ZERO;
    }
    // SAFETY: no arguments. both counts wrap together every 49.7 days
    let now = unsafe { GetTickCount() };
    Duration::from_millis(now.wrapping_sub(info.dwTime) as u64)
}

/// the first midnight after `now` on the local clock
fn next_midnight(now: SystemTime) -> SystemTime {
    // SAFETY: no arguments
    let local = unsafe { GetLocalTime() };
    let since_midnight = Duration::from_secs(
        local.wHour as u64 * 3600 + local.wMinute as u64 * 60 + local.wSecond as u64,
    ) + Duration::from_millis(local.wMilliseconds as u64);
    now + Duration::from_secs(24 * 3600).saturating_sub(since_midnight)
}

/// opens a URL or file with the app set for it. false when none took it
fn open(target: &str) -> bool {
    let target = HSTRING::from(target);
    // SAFETY: the strings live for the call
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value above 32 when it worked
    result.0 as isize > 32
}

/// opens the config file in the app set for .toml files, or else in Notepad. a missing file
/// is created from the defaults first.
fn open_config_file(path: &Path) {
    match path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            if let Err(e) = config::write_default(path) {
                log!("can't create {}: {e}", path.display());
                return;
            }
        }
        Err(e) => log!("can't check for {}: {e}", path.display()),
    }
    let text = path.to_string_lossy();
    if open(&text) {
        return;
    }
    let opened = std::process::Command::new("notepad.exe").arg(path).spawn();
    if opened.is_err() {
        log!("can't open {}", path.display());
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capitalized_uppercases_the_first_character() {
        assert_eq!(capitalized("can't show"), "Can't show");
        assert_eq!(capitalized(""), "");
    }

    #[test]
    fn the_rest_of_the_day_ends_within_a_day() {
        let now = SystemTime::now();
        let midnight = next_midnight(now);
        assert!(midnight > now);
        assert!(midnight.duration_since(now).unwrap() <= Duration::from_secs(24 * 3600));
    }

    #[test]
    fn shorten_cuts_whole_characters() {
        assert_eq!(shorten("Next break", 10), "Next break");
        assert_eq!(shorten("Next break", 4), "Next…");
    }
}
