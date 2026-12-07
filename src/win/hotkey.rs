//! system-wide shortcuts through RegisterHotKey. they arrive as WM_HOTKEY on the app's
//! message window with the id they were registered under, whichever app has focus.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_BACK, VK_ESCAPE, VK_RETURN, VK_SPACE, VK_TAB, VkKeyScanW,
};

use crate::config::{Key, KeySpec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Skip,
    Postpone,
}

/// a group of shortcuts held together, registered under ids from `base` up
pub struct Hotkeys {
    base: i32,
    held: Vec<(Action, KeySpec, i32)>,
}

impl Hotkeys {
    pub fn new(base: i32) -> Hotkeys {
        Hotkeys {
            base,
            held: Vec::new(),
        }
    }

    /// registers each shortcut, releasing whatever was held before. returns why the ones the
    /// system refused were refused, as when another app holds the same keys.
    pub fn hold(&mut self, window: HWND, keys: &[(Action, KeySpec)]) -> Vec<String> {
        self.release(window);
        let mut refused = Vec::new();
        for (n, &(action, spec)) in keys.iter().enumerate() {
            let id = self.base + n as i32;
            let Some(vk) = virtual_key(spec.key) else {
                refused.push(format!("`{spec}` isn't on the current keyboard layout"));
                continue;
            };
            // SAFETY: `window` is the app's message window, which outlives its hotkeys
            match unsafe { RegisterHotKey(Some(window), id, modifiers(spec), vk) } {
                Ok(()) => self.held.push((action, spec, id)),
                Err(_) => refused.push(format!(
                    "can't use `{spec}` as a shortcut: another app may be using it"
                )),
            }
        }
        refused
    }

    /// the shortcut held for `action`, if any
    pub fn held(&self, action: Action) -> Option<KeySpec> {
        self.held
            .iter()
            .find(|(a, _, _)| *a == action)
            .map(|(_, spec, _)| *spec)
    }

    pub fn is_holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// the action registered under `id`, when it's one of this group's
    pub fn action(&self, id: i32) -> Option<Action> {
        self.held
            .iter()
            .find(|(_, _, held)| *held == id)
            .map(|(action, _, _)| *action)
    }

    pub fn release(&mut self, window: HWND) {
        for (_, _, id) in self.held.drain(..) {
            // SAFETY: the id was registered on this window
            let _ = unsafe { UnregisterHotKey(Some(window), id) };
        }
    }
}

fn modifiers(spec: KeySpec) -> HOT_KEY_MODIFIERS {
    let mut mods = MOD_NOREPEAT;
    for (held, flag) in [
        (spec.mods.ctrl, MOD_CONTROL),
        (spec.mods.alt, MOD_ALT),
        (spec.mods.shift, MOD_SHIFT),
        (spec.mods.cmd, MOD_WIN),
    ] {
        if held {
            mods |= flag;
        }
    }
    mods
}

/// the virtual-key code for `key` on the current keyboard layout
fn virtual_key(key: Key) -> Option<u32> {
    Some(match key {
        Key::Escape => VK_ESCAPE.0 as u32,
        Key::Space => VK_SPACE.0 as u32,
        Key::Enter => VK_RETURN.0 as u32,
        Key::Tab => VK_TAB.0 as u32,
        Key::Delete => VK_BACK.0 as u32,
        Key::Char(c) => {
            let mut units = [0u16; 2];
            let encoded = c.encode_utf16(&mut units);
            if encoded.len() != 1 {
                return None;
            }
            // SAFETY: no pointers
            let scan = unsafe { VkKeyScanW(units[0]) };
            // the low byte is the key, -1 when the layout has none. the high byte says which
            // modifiers type the character; the shortcut names its own.
            if scan == -1 {
                return None;
            }
            (scan & 0xff) as u32
        }
    })
}

/// how a shortcut reads on a button, such as `Esc` or `Ctrl+Shift+S`
pub fn label(spec: KeySpec) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (held, name) in [
        (spec.mods.ctrl, "Ctrl"),
        (spec.mods.alt, "Alt"),
        (spec.mods.shift, "Shift"),
        (spec.mods.cmd, "Win"),
    ] {
        if held {
            parts.push(name.into());
        }
    }
    parts.push(match spec.key {
        Key::Escape => "Esc".into(),
        Key::Space => "Space".into(),
        Key::Enter => "Enter".into(),
        Key::Tab => "Tab".into(),
        Key::Delete => "Backspace".into(),
        Key::Char(c) => c.to_uppercase().collect(),
    });
    parts.join("+")
}
