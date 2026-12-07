//! the notification-area icon. the SVGs are macOS template images, black on clear; they're
//! drawn here in white or black to suit the taskbar's theme.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, GetSystemMetrics, HICON, ICONINFO, SM_CXSMICON,
};
use windows::core::w;

/// the callback message the icon sends to the app's window
pub const TRAY_MESSAGE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
const TRAY_ID: u32 = 1;

pub struct Icons {
    pub normal: Option<HICON>,
    pub incoming: Option<HICON>,
    pub disabled: Option<HICON>,
}

impl Icons {
    pub fn render(normal: &[u8], incoming: &[u8], disabled: &[u8]) -> Icons {
        let light = taskbar_is_light();
        // SAFETY: no arguments
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
        Icons {
            normal: icon_from_svg(normal, size, light),
            incoming: icon_from_svg(incoming, size, light),
            disabled: icon_from_svg(disabled, size, light),
        }
    }

    pub fn destroy(&mut self) {
        for icon in [
            self.normal.take(),
            self.incoming.take(),
            self.disabled.take(),
        ]
        .into_iter()
        .flatten()
        {
            // SAFETY: each icon was made by CreateIconIndirect and isn't shown any longer
            let _ = unsafe { DestroyIcon(icon) };
        }
    }
}

fn data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: TRAY_ID,
        ..Default::default()
    }
}

/// adds the icon. false when the shell isn't ready, as early in a login
pub fn add(window: HWND, icon: Option<HICON>, tip: &str) -> bool {
    let mut nid = data(window);
    nid.uFlags = NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP | NIF_ICON;
    nid.uCallbackMessage = TRAY_MESSAGE;
    nid.hIcon = icon.unwrap_or_default();
    copy_tip(&mut nid, tip);
    // SAFETY: `nid` is fully initialised and sized
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: as above
    let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &nid) };
    added
}

pub fn set_icon(window: HWND, icon: Option<HICON>) {
    let mut nid = data(window);
    nid.uFlags = NIF_ICON;
    nid.hIcon = icon.unwrap_or_default();
    // SAFETY: `nid` is fully initialised and sized
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

pub fn set_tip(window: HWND, tip: &str) {
    let mut nid = data(window);
    nid.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_tip(&mut nid, tip);
    // SAFETY: `nid` is fully initialised and sized
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

pub fn remove(window: HWND) {
    let nid = data(window);
    // SAFETY: `nid` is fully initialised and sized
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

/// the icon's place on screen, in physical pixels. None when it's hidden in the overflow
/// flyout or the shell can't say
pub fn rect(window: HWND) -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: window,
        uID: TRAY_ID,
        ..Default::default()
    };
    // SAFETY: `id` is fully initialised and sized
    let rect = unsafe { Shell_NotifyIconGetRect(&id) }.ok()?;
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// the tooltip holds 127 characters and a nul
fn copy_tip(nid: &mut NOTIFYICONDATAW, tip: &str) {
    let wide: Vec<u16> = tip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..wide.len()].copy_from_slice(&wide);
    nid.szTip[wide.len()] = 0;
}

/// whether the taskbar uses the light theme, so the icon is drawn black. dark is Windows
/// 11's default.
pub fn taskbar_is_light() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `value` and `size` describe a DWORD buffer, as RRF_RT_REG_DWORD fills
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    read.is_ok() && value != 0
}

/// None when the SVG doesn't parse or the icon can't be made; the tray then shows a blank
fn icon_from_svg(svg: &[u8], size: u32, light: bool) -> Option<HICON> {
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default()).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
    let scale = size as f32 / tree.size().width().max(tree.size().height());
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // the template's alpha, in the theme's colour. premultiplied BGRA, as a 32-bit icon wants
    let shade: u8 = if light { 0 } else { 255 };
    let pixels: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let a = p.alpha();
            let c = ((shade as u16 * a as u16) / 255) as u8;
            [c, c, c, a]
        })
        .collect();
    bitmap_icon(&pixels, size as i32)
}

/// an icon from top-down BGRA pixels
pub fn bitmap_icon(bgra: &[u8], size: i32) -> Option<HICON> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: a top-down 32-bit DIB; `bits` receives its pixel memory
    let color: HBITMAP =
        unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    // SAFETY: the DIB holds size*size*4 bytes, and `bgra` is that long
    unsafe {
        std::ptr::copy_nonoverlapping(
            bgra.as_ptr(),
            bits as *mut u8,
            bgra.len().min((size * size * 4) as usize),
        );
    }
    // a 32-bit icon takes its transparency from the colour bitmap's alpha; the mask is unused
    // SAFETY: a monochrome bitmap with no initial bits
    let mask = unsafe { CreateBitmap(size, size, 1, 1, None) };
    let icon_info = ICONINFO {
        fIcon: true.into(),
        hbmMask: mask,
        hbmColor: color,
        ..Default::default()
    };
    // SAFETY: both bitmaps are valid; the icon copies them
    let icon = unsafe { CreateIconIndirect(&icon_info) }.ok();
    // SAFETY: the icon holds its own copies
    unsafe {
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
    }
    icon
}
