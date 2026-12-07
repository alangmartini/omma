//! starting at login, through the current user's Run key. no admin rights needed.

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{HSTRING, w};

const RUN_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const VALUE: windows::core::PCWSTR = w!("omma");

/// whether the Run key starts this omma.exe at login
pub fn is_on() -> bool {
    let Some(wanted) = command() else {
        return false;
    };
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: `buffer` and `size` describe the output buffer in bytes
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if read != ERROR_SUCCESS {
        return false;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len]).eq_ignore_ascii_case(&wanted)
}

/// adds or removes this omma.exe from the Run key
pub fn set(on: bool) -> windows::core::Result<()> {
    let mut key = HKEY::default();
    let access = if on {
        KEY_SET_VALUE
    } else {
        KEY_SET_VALUE | KEY_QUERY_VALUE
    };
    // SAFETY: opens the key for writing; closed below
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, access, &mut key) }.ok()?;
    let result = if on {
        let command = command().unwrap_or_default();
        let wide: Vec<u16> = command.encode_utf16().chain([0]).collect();
        // SAFETY: the data is a nul-terminated wide string, passed as bytes
        unsafe {
            RegSetValueExW(
                key,
                VALUE,
                None,
                REG_SZ,
                Some(std::slice::from_raw_parts(
                    wide.as_ptr() as *const u8,
                    wide.len() * 2,
                )),
            )
        }
        .ok()
    } else {
        // SAFETY: plain delete of our value
        unsafe { RegDeleteValueW(key, VALUE) }.ok()
    };
    // SAFETY: opened above
    let _ = unsafe { RegCloseKey(key) };
    result
}

/// the quoted path of this omma.exe
fn command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let _ = HSTRING::new();
    Some(format!("\"{}\"", exe.display()))
}
