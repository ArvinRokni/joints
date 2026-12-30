use image::RgbImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    fn pixel_count(self) -> Result<usize, String> {
        self.width
            .checked_mul(self.height)
            .filter(|&n| n > 0 && n <= 40_000_000)
            .map(|n| n as usize)
            .ok_or_else(|| "The screen capture area is empty or too large.".into())
    }
}

pub fn check_platform() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|session| session == "wayland")
    {
        return Err("Sharing your screen on Linux requires an X11 session.".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat, ImageOrder, VisualClass, Window};
    use x11rb::rust_connection::RustConnection;

    pub struct Capture {
        conn: RustConnection,
        root: Window,
        bits: u8,
        pad: u8,
        little_endian: bool,
        masks: [u32; 3],
    }

    impl Capture {
        pub fn open() -> Result<Self, String> {
            check_platform()?;
            let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
            let setup = conn.setup();
            let screen = &setup.roots[screen];
            let visual = screen
                .allowed_depths
                .iter()
                .flat_map(|depth| &depth.visuals)
                .find(|visual| visual.visual_id == screen.root_visual);
            let format = setup
                .pixmap_formats
                .iter()
                .find(|f| f.depth == screen.root_depth);
            let (Some(visual), Some(format)) = (visual, format) else {
                return Err("Cannot determine the X11 screen pixel format.".into());
            };
            if visual.class != VisualClass::TRUE_COLOR
                || !matches!(format.bits_per_pixel, 16 | 24 | 32)
                || format.scanline_pad == 0
            {
                return Err("This X11 screen pixel format is unsupported.".into());
            }
            Ok(Self {
                root: screen.root,
                bits: format.bits_per_pixel,
                pad: format.scanline_pad,
                little_endian: setup.image_byte_order == ImageOrder::LSB_FIRST,
                masks: [visual.red_mask, visual.green_mask, visual.blue_mask],
                conn,
            })
        }

        pub fn desktop(&self) -> Result<Region, String> {
            let geometry = self
                .conn
                .get_geometry(self.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(Region {
                x: 0,
                y: 0,
                width: geometry.width.into(),
                height: geometry.height.into(),
            })
        }

        pub fn capture(&mut self, area: Region) -> Result<RgbImage, String> {
            let count = area.pixel_count()?;
            let outside = |_| "Screen area is outside the X11 capture range.".to_string();
            let x = i16::try_from(area.x).map_err(outside)?;
            let y = i16::try_from(area.y).map_err(outside)?;
            let width = u16::try_from(area.width).map_err(outside)?;
            let height = u16::try_from(area.height).map_err(outside)?;
            let image = self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.root,
                    x,
                    y,
                    width,
                    height,
                    u32::MAX,
                )
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| format!("Cannot capture X11 screen: {e}"))?;
            let bits = usize::from(self.bits);
            let pad = usize::from(self.pad);
            let stride = (usize::from(width) * bits).div_ceil(pad) * pad / 8;
            if image.data.len() < stride * usize::from(height) {
                return Err("X11 returned an incomplete capture.".into());
            }
            let bytes = bits / 8;
            let channels = self.masks.map(|mask| {
                let shift = mask.trailing_zeros().min(31);
                (mask, shift, (mask >> shift).max(1))
            });
            let mut rgb = Vec::with_capacity(count * 3);
            for row in image.data.chunks_exact(stride).take(usize::from(height)) {
                for pixel in row[..usize::from(width) * bytes].chunks_exact(bytes) {
                    let mut padded = [0; 4];
                    let value = if self.little_endian {
                        padded[..bytes].copy_from_slice(pixel);
                        u32::from_le_bytes(padded)
                    } else {
                        padded[4 - bytes..].copy_from_slice(pixel);
                        u32::from_be_bytes(padded)
                    };
                    for (mask, shift, max) in channels {
                        rgb.push((((value & mask) >> shift) * 255 / max) as u8);
                    }
                }
            }
            RgbImage::from_raw(area.width, area.height, rgb).ok_or("Invalid X11 capture.".into())
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    pub struct Capture;

    impl Capture {
        pub fn open() -> Result<Self, String> {
            Ok(Self)
        }

        pub fn desktop(&self) -> Result<Region, String> {
            // eframe is per-monitor DPI aware. Capture uses physical pixels.
            unsafe {
                let desktop = Region {
                    x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                    y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                    width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(0) as u32,
                    height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(0) as u32,
                };
                desktop.pixel_count()?;
                Ok(desktop)
            }
        }

        pub fn capture(&mut self, area: Region) -> Result<RgbImage, String> {
            let count = area.pixel_count()?;
            let width = i32::try_from(area.width).map_err(|e| e.to_string())?;
            let height = i32::try_from(area.height).map_err(|e| e.to_string())?;
            // The DIB belongs to this thread and its pixel pointer is only used
            // while the bitmap is alive. Restore the selected GDI object first.
            unsafe {
                let source = GetDC(null_mut());
                if source.is_null() {
                    return Err("Cannot open the Windows desktop for capture.".into());
                }
                let dc = CreateCompatibleDC(source);
                let mut info = BITMAPINFO::default();
                info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                info.bmiHeader.biWidth = width;
                info.bmiHeader.biHeight = -height;
                info.bmiHeader.biPlanes = 1;
                info.bmiHeader.biBitCount = 32;
                info.bmiHeader.biCompression = BI_RGB;
                let mut bits = null_mut();
                let bitmap =
                    CreateDIBSection(source, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                let mut image = None;
                if !dc.is_null() && !bitmap.is_null() && !bits.is_null() {
                    let original = SelectObject(dc, bitmap);
                    if !original.is_null() && original as isize != -1 {
                        if BitBlt(
                            dc,
                            0,
                            0,
                            width,
                            height,
                            source,
                            area.x,
                            area.y,
                            SRCCOPY | CAPTUREBLT,
                        ) != 0
                            && GdiFlush() != 0
                        {
                            let pixels = std::slice::from_raw_parts(bits.cast::<u8>(), count * 4);
                            let mut rgb = Vec::with_capacity(count * 3);
                            for pixel in pixels.chunks_exact(4) {
                                rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                            }
                            image = RgbImage::from_raw(area.width, area.height, rgb);
                        }
                        SelectObject(dc, original);
                    }
                }
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                if !dc.is_null() {
                    DeleteDC(dc);
                }
                ReleaseDC(null_mut(), source);
                image.ok_or("Cannot capture the Windows desktop.".into())
            }
        }
    }
}

pub use platform::Capture;
