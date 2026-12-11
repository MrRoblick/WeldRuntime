use std::ptr;
use windows::Win32::Foundation::{COLORREF, GlobalFree, HANDLE, HGLOBAL, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, Result, w};
use windows_numerics::Vector2;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::text_input::{Alignment, TextBoxView};

pub(crate) fn window_handle(window: &Window) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as _)),
        _ => None,
    }
}

struct Clipboard;

impl Clipboard {
    fn open(owner: usize) -> Result<Self> {
        // Keep the HWND's clipboard ownership even when called from the WASM thread.
        unsafe { OpenClipboard(Some(HWND(owner as _)))? };
        Ok(Self)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

pub(crate) fn paste(owner: usize) -> Result<Option<String>> {
    let _clipboard = Clipboard::open(owner)?;
    let format = u32::from(CF_UNICODETEXT.0);
    // The clipboard remains open while its global memory is borrowed.
    unsafe {
        if IsClipboardFormatAvailable(format).is_err() {
            return Ok(None);
        }
        let handle = HGLOBAL(GetClipboardData(format)?.0);
        let len = GlobalSize(handle) / size_of::<u16>();
        let data = GlobalLock(handle).cast::<u16>();
        if data.is_null() {
            return Err(Error::from_thread());
        }
        let words = std::slice::from_raw_parts(data, len);
        let end = words.iter().position(|&word| word == 0).unwrap_or(len);
        let text = String::from_utf16_lossy(&words[..end]);
        let _ = GlobalUnlock(handle);
        Ok(Some(text))
    }
}

pub(crate) fn copy(owner: usize, text: &str) -> Result<()> {
    let text: Vec<u16> = text
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain([0])
        .collect();
    let _clipboard = Clipboard::open(owner)?;
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, size_of_val(text.as_slice()))?;
        let data = GlobalLock(handle).cast::<u16>();
        let result = if data.is_null() {
            Err(Error::from_thread())
        } else {
            data.copy_from_nonoverlapping(text.as_ptr(), text.len());
            let _ = GlobalUnlock(handle);
            EmptyClipboard().and_then(|()| {
                SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(handle.0))).map(|_| ())
            })
        };
        if result.is_err() {
            // On success the clipboard owns the allocation.
            let _ = GlobalFree(Some(handle));
        }
        result
    }
}

#[derive(Default)]
pub(crate) struct Overlay {
    window: Option<OverlayWindow>,
    reported_error: bool,
}

impl Overlay {
    pub(crate) fn update(&mut self, owner: &Window, view: Option<TextBoxView>) {
        if let Err(err) = self.sync(owner, view) {
            self.window = None;
            if !self.reported_error {
                eprintln!("[TextInput] Windows overlay failed: {err}");
                self.reported_error = true;
            }
        }
    }

    fn sync(&mut self, owner: &Window, view: Option<TextBoxView>) -> Result<()> {
        let active = owner.has_focus() && owner.is_minimized() != Some(true);
        let overlay = view.and_then(|view| {
            let bounds = OverlayBounds::new(owner, &view)?;
            let hwnd = window_handle(owner)?;
            active.then_some((view, bounds, hwnd))
        });
        let Some((view, bounds, hwnd)) = overlay else {
            self.window = None;
            self.reported_error = false;
            return Ok(());
        };
        if self.window.is_none() {
            self.window = Some(OverlayWindow::new(hwnd)?);
        }
        if let Some(window) = &mut self.window {
            window.update(hwnd, view, bounds)?;
        }
        self.reported_error = false;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
struct OverlayBounds {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    text_origin: Vector2,
    layout_width: f32,
    layout_height: f32,
    scale: f32,
}

impl OverlayBounds {
    fn new(window: &Window, view: &TextBoxView) -> Option<Self> {
        let scale = window.scale_factor() as f32;
        let [x, y, w, h] = view.style.rect;
        if ![x, y, w, h].into_iter().all(f32::is_finite) || w <= 0.0 || h <= 0.0 {
            return None;
        }
        let [clip_top, clip_right, clip_bottom, clip_left] = view.style.clip;
        let size = window.inner_size();
        let left = (((x + clip_left) * scale).ceil() as i32).clamp(0, size.width as i32);
        let top = (((y + clip_top) * scale).ceil() as i32).clamp(0, size.height as i32);
        let right = (((x + w - clip_right) * scale).ceil() as i32).clamp(left, size.width as i32);
        let bottom = (((y + h - clip_bottom) * scale).ceil() as i32).clamp(top, size.height as i32);
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            width: right - left,
            height: bottom - top,
            text_origin: Vector2 {
                X: x * scale - left as f32,
                Y: y * scale - top as f32,
            },
            layout_width: (w * scale).max(1.0),
            layout_height: (h * scale).max(1.0),
            scale,
        })
    }
}

struct OverlayWindow {
    hwnd: HWND,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    displayed: Option<(TextBoxView, OverlayBounds, POINT)>,
}

impl OverlayWindow {
    fn new(owner: HWND) -> Result<Self> {
        // An owned, non-activating popup is composited above the WebGPU surface.
        // WS_EX_TRANSPARENT passes clicks through to the game for normal focus handling.
        unsafe {
            let d2d = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(owner),
                None,
                None,
                None,
            )?;
            Ok(Self {
                hwnd,
                d2d,
                dwrite,
                displayed: None,
            })
        }
    }

    fn update(&mut self, owner: HWND, view: TextBoxView, bounds: OverlayBounds) -> Result<()> {
        let mut screen = POINT {
            x: bounds.left,
            y: bounds.top,
        };
        unsafe {
            ClientToScreen(owner, &mut screen).ok()?;
            if let Some((old_view, old_bounds, old_pos)) = &mut self.displayed
                && *old_bounds == bounds
                && *old_view == view
            {
                if *old_pos != screen {
                    SetWindowPos(
                        self.hwnd,
                        None,
                        screen.x,
                        screen.y,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                    )?;
                    *old_pos = screen;
                }
                return Ok(());
            }
            let surface = Bitmap::new(bounds.width, bounds.height)?;
            self.draw(&surface, &view, bounds)?;
            let size = SIZE {
                cx: bounds.width,
                cy: bounds.height,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&screen),
                Some(&size),
                Some(surface.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
            if self.displayed.is_none() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.displayed = Some((view, bounds, screen));
        Ok(())
    }

    fn draw(&self, surface: &Bitmap, view: &TextBoxView, bounds: OverlayBounds) -> Result<()> {
        let style = view.style;
        let font_size = if style.font_size.is_finite() && style.font_size > 0.0 {
            style.font_size
        } else {
            16.0
        };
        let [r, g, b, a] = style.color;
        unsafe {
            let target = self
                .d2d
                .CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                })?;
            target.BindDC(
                surface.dc,
                &RECT {
                    right: bounds.width,
                    bottom: bounds.height,
                    ..Default::default()
                },
            )?;
            let font = self.dwrite.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT(style.font_weight),
                if style.italic {
                    DWRITE_FONT_STYLE_ITALIC
                } else {
                    DWRITE_FONT_STYLE_NORMAL
                },
                DWRITE_FONT_STRETCH_NORMAL,
                font_size * bounds.scale,
                w!(""),
            )?;
            font.SetTextAlignment(match style.horizontal {
                Alignment::Start => DWRITE_TEXT_ALIGNMENT_LEADING,
                Alignment::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Alignment::End => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })?;
            font.SetParagraphAlignment(match style.vertical {
                Alignment::Start => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                Alignment::Center => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                Alignment::End => DWRITE_PARAGRAPH_ALIGNMENT_FAR,
            })?;
            if !view.multiline {
                font.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            }
            let layout = self.dwrite.CreateTextLayout(
                &view.text,
                &font,
                bounds.layout_width,
                bounds.layout_height,
            )?;
            let ink = target.CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a }, None)?;
            let highlight = target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.25,
                    g: 0.53,
                    b: 1.0,
                    a: 0.6,
                },
                None,
            )?;
            let mut caret_x = 0.0;
            let mut caret_y = 0.0;
            let mut caret = DWRITE_HIT_TEST_METRICS::default();
            layout.HitTestTextPosition(
                view.cursor,
                false,
                &mut caret_x,
                &mut caret_y,
                &mut caret,
            )?;
            let mut origin = bounds.text_origin;
            let caret_width = bounds.scale.max(1.0);
            if !view.multiline {
                origin.X -=
                    (caret_x - bounds.layout_width + caret_width).max(0.0) + caret_x.min(0.0);
            }
            let caret_height = caret.height.max(font_size * bounds.scale);
            origin.Y -= (caret_y + caret_height - bounds.layout_height).max(0.0);

            let start = view.anchor.min(view.cursor);
            let length = view.anchor.abs_diff(view.cursor);
            let mut rectangles = Vec::new();
            if length != 0 {
                let mut count = 0;
                let _ =
                    layout.HitTestTextRange(start, length, origin.X, origin.Y, None, &mut count);
                rectangles.resize(count as usize, DWRITE_HIT_TEST_METRICS::default());
                layout.HitTestTextRange(
                    start,
                    length,
                    origin.X,
                    origin.Y,
                    Some(&mut rectangles),
                    &mut count,
                )?;
                rectangles.truncate(count as usize);
            }
            target.BeginDraw();
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.Clear(Some(&D2D1_COLOR_F::default()));
            for rect in rectangles {
                target.FillRectangle(
                    &D2D_RECT_F {
                        left: rect.left,
                        top: rect.top,
                        right: rect.left + rect.width,
                        bottom: rect.top + rect.height,
                    },
                    &highlight,
                );
            }
            target.DrawTextLayout(origin, &layout, &ink, D2D1_DRAW_TEXT_OPTIONS_NONE);
            if length == 0 {
                let left = origin.X + caret_x;
                let top = origin.Y + caret_y;
                target.FillRectangle(
                    &D2D_RECT_F {
                        left,
                        top,
                        right: left + caret_width,
                        bottom: top + caret_height,
                    },
                    &ink,
                );
            }
            target.EndDraw(None, None)
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

struct Bitmap {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    #[cfg(test)]
    pixels: *const u32,
}

impl Bitmap {
    fn new(width: i32, height: i32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut pixels = ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                let err = Error::from_thread();
                let _ = DeleteObject(bitmap.into());
                return Err(err);
            }
            let previous = SelectObject(dc, bitmap.into());
            let surface = Self {
                dc,
                bitmap,
                previous,
                #[cfg(test)]
                pixels: pixels.cast(),
            };
            if previous.is_invalid() {
                return Err(Error::from_thread());
            }
            Ok(surface)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_input::TextBox;

    #[test]
    fn renders_focused_text_and_selection_over_transparent_pixels() -> Result<()> {
        let renderer = OverlayWindow::new(HWND::default())?;
        let bitmap = Bitmap::new(200, 28)?;
        let mut input = TextBox::new(false);
        input.focused = true;
        input.overlay = true;
        input.set_text("тест🙂".into());
        input.set_selection(0, input.value.len() as i32);
        let bounds = OverlayBounds {
            left: 0,
            top: 0,
            width: 200,
            height: 28,
            text_origin: Vector2 { X: 0.0, Y: 0.0 },
            layout_width: 200.0,
            layout_height: 28.0,
            scale: 1.0,
        };
        renderer.draw(&bitmap, &input.view().unwrap(), bounds)?;
        // GDI may batch writes to a DIB section.
        unsafe { GdiFlush().ok()? };
        let pixels = unsafe { std::slice::from_raw_parts(bitmap.pixels, 200 * 28) };
        assert!(pixels.iter().any(|&pixel| pixel >> 24 > 0));
        assert!(pixels.iter().any(|&pixel| pixel >> 24 == 0));
        Ok(())
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}
