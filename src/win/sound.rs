use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
use windows::core::HSTRING;

/// `path` is a .wav file the config found. one that has gone since plays nothing.
pub fn play(path: &str) {
    let path = HSTRING::from(path);
    // SAFETY: the path is a valid, nul-terminated wide string for the length of the call;
    // SND_ASYNC copies what it needs before returning
    let _ = unsafe { PlaySoundW(&path, None, SND_FILENAME | SND_ASYNC | SND_NODEFAULT) };
}
