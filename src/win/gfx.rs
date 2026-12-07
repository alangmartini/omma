//! drawing for the warning and the break screen. each is a layered window: Direct2D draws
//! into a premultiplied 32-bit bitmap, and UpdateLayeredWindow puts it on screen with its
//! alpha, so the windows can be translucent and round without the system's frame.

use std::cell::OnceCell;
use std::path::Path;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_GAMMA_2_2,
    D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap,
    ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory, ID2D1RenderTarget,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory,
    IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC,
    HGDIOBJ, SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICFormatConverter,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeMedianCut,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};
use windows::core::{HSTRING, Interface, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

pub type Color = (f32, f32, f32, f32);

pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a)
}

fn color((r, g, b, a): Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

pub fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

pub fn contains(r: &D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// the factories, made once on the UI thread
struct Factories {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    wic: Option<IWICImagingFactory>,
}

thread_local! {
    static FACTORIES: OnceCell<Option<Factories>> = const { OnceCell::new() };
}

fn with_factories<R>(f: impl FnOnce(&Factories) -> Option<R>) -> Option<R> {
    FACTORIES.with(|cell| {
        cell.get_or_init(|| {
            // SAFETY: plain factory creation, with no options
            let d2d = unsafe {
                D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
            }
            .ok()?;
            // SAFETY: as above
            let dwrite =
                unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }
                    .ok()?;
            // SAFETY: COM is initialised on this thread by `run`
            let wic = unsafe {
                CoCreateInstance::<_, IWICImagingFactory>(
                    &CLSID_WICImagingFactory,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
            }
            .ok();
            Some(Factories { d2d, dwrite, wic })
        })
        .as_ref()
        .and_then(f)
    })
}

/// a font at a size, in physical pixels
pub struct Font {
    pub size: f32,
    pub weight: i32,
}

pub const REGULAR: i32 = 400;
pub const SEMIBOLD: i32 = 600;

#[derive(Clone, Copy)]
pub enum Align {
    Leading,
    Center,
}

fn text_format(font: &Font, align: Align, wrap: bool) -> Option<IDWriteTextFormat> {
    with_factories(|f| {
        // SAFETY: the strings are static and nul-terminated
        let format = unsafe {
            f.dwrite.CreateTextFormat(
                w!("Segoe UI Variable Display"),
                None,
                DWRITE_FONT_WEIGHT(font.weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font.size,
                w!(""),
            )
        }
        .or_else(|_| {
            // SAFETY: as above
            unsafe {
                f.dwrite.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT(font.weight),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font.size,
                    w!(""),
                )
            }
        })
        .ok()?;
        let alignment = match align {
            Align::Leading => DWRITE_TEXT_ALIGNMENT(0),
            Align::Center => DWRITE_TEXT_ALIGNMENT(2),
        };
        // SAFETY: plain setters on a live format
        unsafe {
            let _ = format.SetTextAlignment(alignment);
            // centred vertically in the box it's drawn in
            let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT(2));
            let _ = format.SetWordWrapping(if wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });
        }
        Some(format)
    })
}

/// the width and height `text` takes in `font`, wrapped at `max_width`
pub fn measure(text: &str, font: &Font, max_width: f32) -> (f32, f32) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    with_factories(|f| {
        let format = text_format(font, Align::Leading, true)?;
        // SAFETY: `wide` outlives the call
        let layout = unsafe {
            f.dwrite
                .CreateTextLayout(&wide, &format, max_width, f32::MAX)
        }
        .ok()?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` outlives the call
        unsafe { layout.GetMetrics(&mut metrics) }.ok()?;
        Some((metrics.widthIncludingTrailingWhitespace, metrics.height))
    })
    .unwrap_or((
        text.chars().count() as f32 * font.size * 0.55,
        font.size * 1.3,
    ))
}

/// a pen for one frame: what `Surface::draw` hands its painter
pub struct Pen<'a> {
    target: &'a ID2D1RenderTarget,
}

impl Pen<'_> {
    fn brush(&self, c: Color) -> Option<ID2D1Brush> {
        // SAFETY: a solid brush with default properties
        unsafe { self.target.CreateSolidColorBrush(&color(c), None) }
            .ok()
            .and_then(|b| b.cast().ok())
    }

    pub fn fill_rect(&self, r: D2D_RECT_F, c: Color) {
        if let Some(brush) = self.brush(c) {
            // SAFETY: both live for the call
            unsafe { self.target.FillRectangle(&r, &brush) };
        }
    }

    pub fn fill_round(&self, r: D2D_RECT_F, radius: f32, c: Color) {
        if let Some(brush) = self.brush(c) {
            let rounded = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            };
            // SAFETY: both live for the call
            unsafe { self.target.FillRoundedRectangle(&rounded, &brush) };
        }
    }

    pub fn stroke_round(&self, r: D2D_RECT_F, radius: f32, c: Color, width: f32) {
        if let Some(brush) = self.brush(c) {
            let rounded = D2D1_ROUNDED_RECT {
                rect: r,
                radiusX: radius,
                radiusY: radius,
            };
            // SAFETY: both live for the call
            unsafe {
                self.target
                    .DrawRoundedRectangle(&rounded, &brush, width, None)
            };
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, radius: f32, c: Color) {
        if let Some(brush) = self.brush(c) {
            // SAFETY: both live for the call
            unsafe { self.target.FillEllipse(&ellipse(cx, cy, radius), &brush) };
        }
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, radius: f32, c: Color, width: f32) {
        if let Some(brush) = self.brush(c) {
            // SAFETY: both live for the call
            unsafe {
                self.target
                    .DrawEllipse(&ellipse(cx, cy, radius), &brush, width, None)
            };
        }
    }

    /// fills `r` with a vertical gradient from `top` to `bottom`
    pub fn fill_gradient(&self, r: D2D_RECT_F, top: Color, bottom: Color) {
        let stops = [
            D2D1_GRADIENT_STOP {
                position: 0.0,
                color: color(top),
            },
            D2D1_GRADIENT_STOP {
                position: 1.0,
                color: color(bottom),
            },
        ];
        // SAFETY: the stops outlive the call
        let Ok(collection) = (unsafe {
            self.target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        }) else {
            return;
        };
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: Vector2 {
                x: r.left,
                y: r.top,
            },
            endPoint: Vector2 {
                x: r.left,
                y: r.bottom,
            },
        };
        // SAFETY: the collection lives for the call
        if let Ok(brush) = unsafe {
            self.target
                .CreateLinearGradientBrush(&props, None, &collection)
        } {
            // SAFETY: both live for the call
            unsafe { self.target.FillRectangle(&r, &brush) };
        }
    }

    /// runs `f` with drawing clipped to a circle
    pub fn clip_circle(&self, cx: f32, cy: f32, radius: f32, f: impl FnOnce(&Pen)) {
        let Some(geometry) = with_factories(|fac| {
            // SAFETY: a plain ellipse geometry
            unsafe { fac.d2d.CreateEllipseGeometry(&ellipse(cx, cy, radius)) }.ok()
        }) else {
            return f(self);
        };
        let params = D2D1_LAYER_PARAMETERS {
            contentBounds: rect(f32::MIN, f32::MIN, f32::MAX, f32::MAX),
            geometricMask: std::mem::ManuallyDrop::new(geometry.cast().ok()),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        };
        // SAFETY: a layer with no explicit resource; popped below
        unsafe { self.target.PushLayer(&params, None) };
        f(self);
        // SAFETY: matches the push above
        unsafe { self.target.PopLayer() };
        // the parameters hold a reference to the geometry that ManuallyDrop keeps from being
        // released twice; release it once here
        drop(std::mem::ManuallyDrop::into_inner(params.geometricMask));
    }

    /// draws `text` in `r`, centred vertically, aligned as `align` says
    pub fn text(&self, text: &str, r: D2D_RECT_F, font: &Font, align: Align, c: Color) {
        let Some(format) = text_format(font, align, true) else {
            return;
        };
        let Some(brush) = self.brush(c) else {
            return;
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: everything lives for the call
        unsafe {
            self.target.DrawText(
                &wide,
                &format,
                &r,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            )
        };
    }

    /// draws `image` to cover `r`, cropping what overflows, at `opacity`
    pub fn image_cover(&self, image: &Image, r: D2D_RECT_F, opacity: f32) {
        let Some(bitmap) = image.bitmap_for(self.target) else {
            return;
        };
        let (iw, ih) = image.size;
        let (rw, rh) = (r.right - r.left, r.bottom - r.top);
        let scale = (rw / iw).max(rh / ih);
        let (sw, sh) = (rw / scale, rh / scale);
        let source = rect(
            (iw - sw) / 2.0,
            (ih - sh) / 2.0,
            (iw + sw) / 2.0,
            (ih + sh) / 2.0,
        );
        // SAFETY: the bitmap belongs to this target
        unsafe {
            self.target.DrawBitmap(
                &bitmap,
                Some(&r),
                opacity,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                Some(&source),
            )
        };
    }
}

fn ellipse(cx: f32, cy: f32, radius: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE {
        point: Vector2 { x: cx, y: cy },
        radiusX: radius,
        radiusY: radius,
    }
}

/// a decoded picture, ready to become a bitmap on any surface
pub struct Image {
    converter: IWICFormatConverter,
    size: (f32, f32),
    /// the bitmap made for the last target it was drawn on
    cached: std::cell::RefCell<Option<(usize, ID2D1Bitmap)>>,
}

impl Image {
    /// None when WIC can't decode the file
    pub fn load(path: &Path) -> Option<Image> {
        let path = HSTRING::from(path.as_os_str());
        with_factories(|f| {
            let wic = f.wic.as_ref()?;
            // SAFETY: the path is a valid wide string; the decoder reads the file now
            unsafe {
                let decoder = wic
                    .CreateDecoderFromFilename(
                        &path,
                        None,
                        windows::Win32::Foundation::GENERIC_READ,
                        WICDecodeMetadataCacheOnLoad,
                    )
                    .ok()?;
                let frame = decoder.GetFrame(0).ok()?;
                let converter = wic.CreateFormatConverter().ok()?;
                converter
                    .Initialize(
                        &frame,
                        &GUID_WICPixelFormat32bppPBGRA,
                        WICBitmapDitherTypeNone,
                        None,
                        0.0,
                        WICBitmapPaletteTypeMedianCut,
                    )
                    .ok()?;
                let (mut w, mut h) = (0, 0);
                converter.GetSize(&mut w, &mut h).ok()?;
                if w == 0 || h == 0 {
                    return None;
                }
                Some(Image {
                    converter,
                    size: (w as f32, h as f32),
                    cached: Default::default(),
                })
            }
        })
    }

    fn bitmap_for(&self, target: &ID2D1RenderTarget) -> Option<ID2D1Bitmap> {
        let key = target.as_raw() as usize;
        if let Some((k, bitmap)) = &*self.cached.borrow()
            && *k == key
        {
            return Some(bitmap.clone());
        }
        // SAFETY: the converter outputs premultiplied BGRA, which the target takes
        let bitmap = unsafe { target.CreateBitmapFromWicBitmap(&self.converter, None) }.ok()?;
        *self.cached.borrow_mut() = Some((key, bitmap.clone()));
        Some(bitmap)
    }
}

/// a layered window's pixels: a DIB that Direct2D draws into, put on screen whole
pub struct Surface {
    window: HWND,
    width: i32,
    height: i32,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    target: ID2D1DCRenderTarget,
}

impl Surface {
    pub fn new(window: HWND, width: i32, height: i32) -> Option<Surface> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: a memory DC for the DIB, deleted on drop
        let dc = unsafe { CreateCompatibleDC(None) };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a top-down 32-bit DIB; deleted on drop
        let Ok(bitmap) =
            (unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) })
        else {
            // SAFETY: made above and not used again
            unsafe {
                let _ = DeleteDC(dc);
            }
            return None;
        };
        // SAFETY: both are live; the previous object goes back on drop
        let previous = unsafe { SelectObject(dc, bitmap.into()) };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = with_factories(|f| {
            // SAFETY: plain creation from properties
            unsafe { f.d2d.CreateDCRenderTarget(&props) }.ok()
        });
        let surface = Surface {
            window,
            width,
            height,
            dc,
            bitmap,
            previous,
            target: target?,
        };
        let bounds = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        // SAFETY: the DC holds the DIB, which is as large as `bounds`
        unsafe { surface.target.BindDC(surface.dc, &bounds) }.ok()?;
        // ClearType needs an opaque background; grayscale keeps the text's alpha right
        // SAFETY: a plain setter
        unsafe {
            surface
                .target
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE)
        };
        Some(surface)
    }

    pub fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    /// redraws the whole surface with `paint`, starting from clear
    pub fn draw(&self, paint: impl FnOnce(&Pen)) -> Result<()> {
        let target: ID2D1RenderTarget = self.target.cast()?;
        // SAFETY: BeginDraw and EndDraw bracket the drawing
        unsafe {
            target.BeginDraw();
            target.Clear(Some(&color((0.0, 0.0, 0.0, 0.0))));
        }
        paint(&Pen { target: &target });
        // SAFETY: matches BeginDraw
        unsafe { target.EndDraw(None, None) }
    }

    /// puts the pixels on screen at `(x, y)`, all of them faded by `alpha`
    pub fn present(&self, x: i32, y: i32, alpha: f32) {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let position = POINT { x, y };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let origin = POINT { x: 0, y: 0 };
        // SAFETY: the DC holds a DIB of `size`, and the window is layered
        let _ = unsafe {
            UpdateLayeredWindow(
                self.window,
                None,
                Some(&position),
                Some(&size),
                Some(self.dc),
                Some(&origin),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: each was made in `new` and is used by nothing else
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}
