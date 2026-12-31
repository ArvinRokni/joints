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

pub fn use_portal() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|session| session == "wayland"))
}

pub fn check_platform() -> Result<(), String> {
    if use_portal()
        && !std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join("gst-launch-1.0").is_file())
        })
    {
        return Err(
            "Wayland screen sharing requires GStreamer with the PipeWire and PNG plugins.".into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct WindowId {
    handle: usize,
    owner: u32,
}

#[derive(Clone, Copy)]
pub enum Target {
    Display(Region),
    Window(WindowId),
}

pub struct Source {
    pub label: String,
    pub target: Target,
}

pub enum Stream {
    Native {
        capture: Capture,
        desktop: Region,
        target: Target,
    },
    #[cfg(target_os = "linux")]
    Portal(Box<portal::PortalCapture>),
}

impl Stream {
    pub fn native(desktop: Region, target: Target) -> Result<Self, String> {
        let capture = Capture::open()?;
        if let Target::Window(window) = target {
            capture.prepare_window(window)?;
        }
        Ok(Self::Native {
            capture,
            desktop,
            target,
        })
    }

    pub fn frame(&mut self) -> Result<RgbImage, String> {
        match self {
            Self::Native {
                capture,
                desktop,
                target,
            } => match *target {
                Target::Display(area) => {
                    if capture.desktop()? != *desktop {
                        return Err("The display layout changed. Select the screen again.".into());
                    }
                    capture.capture(area)
                }
                Target::Window(window) => capture.capture_window(window),
            },
            #[cfg(target_os = "linux")]
            Self::Portal(capture) => capture.frame(),
        }
    }
}

#[cfg(target_os = "linux")]
pub mod portal;

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt, Drawable, EventMask, ImageFormat,
        ImageOrder, MapState, VisualClass, Window,
    };
    use x11rb::protocol::{composite, randr, Event};
    use x11rb::rust_connection::RustConnection;

    pub struct Capture {
        conn: RustConnection,
        root: Window,
        depth: u8,
        visual: u32,
    }

    impl Capture {
        pub fn open() -> Result<Self, String> {
            let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
            let screen = &conn.setup().roots[screen];
            Ok(Self {
                root: screen.root,
                depth: screen.root_depth,
                visual: screen.root_visual,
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

        pub fn sources(&self) -> Result<Vec<Source>, String> {
            let desktop = self.desktop()?;
            let mut sources = Vec::new();
            if let Some(reply) = randr::get_monitors(&self.conn, self.root, true)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            {
                for (index, monitor) in reply.monitors.iter().enumerate() {
                    let area = Region {
                        x: monitor.x.into(),
                        y: monitor.y.into(),
                        width: monitor.width.into(),
                        height: monitor.height.into(),
                    };
                    if area.pixel_count().is_ok() {
                        sources.push(Source {
                            label: format!(
                                "Display {} ({} × {})",
                                index + 1,
                                area.width,
                                area.height
                            ),
                            target: Target::Display(area),
                        });
                    }
                }
            }
            if sources.is_empty() {
                sources.push(Source {
                    label: "Entire desktop".into(),
                    target: Target::Display(desktop),
                });
            }
            let atom = |name| {
                self.conn
                    .intern_atom(true, name)
                    .ok()?
                    .reply()
                    .ok()
                    .map(|a| a.atom)
            };
            let Some(clients) = atom(b"_NET_CLIENT_LIST") else {
                return Ok(sources);
            };
            let Some(reply) = self
                .conn
                .get_property(false, self.root, clients, AtomEnum::WINDOW, 0, 4096)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            else {
                return Ok(sources);
            };
            let Some(windows) = reply.value32() else {
                return Ok(sources);
            };
            let net_name = atom(b"_NET_WM_NAME").filter(|atom| *atom != 0);
            let pid = atom(b"_NET_WM_PID").filter(|atom| *atom != 0);
            for window in windows {
                if !self
                    .conn
                    .get_window_attributes(window)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .is_some_and(|attrs| attrs.map_state == MapState::VIEWABLE)
                    || self.window_pid(window, pid) == std::process::id()
                {
                    continue;
                }
                let title = [net_name, Some(u32::from(AtomEnum::WM_NAME))]
                    .into_iter()
                    .flatten()
                    .find_map(|property| {
                        let reply = self
                            .conn
                            .get_property(false, window, property, AtomEnum::ANY, 0, 256)
                            .ok()?
                            .reply()
                            .ok()?;
                        (reply.format == 8 && !reply.value.is_empty()).then(|| {
                            String::from_utf8_lossy(&reply.value)
                                .trim()
                                .chars()
                                .take(100)
                                .collect::<String>()
                        })
                    });
                if let Some(label) = title.filter(|title| !title.is_empty()) {
                    sources.push(Source {
                        label,
                        target: Target::Window(WindowId {
                            handle: window as usize,
                            owner: self.window_pid(window, pid),
                        }),
                    });
                }
            }
            Ok(sources)
        }

        fn window_pid(&self, window: Window, atom: Option<u32>) -> u32 {
            atom.and_then(|atom| {
                self.conn
                    .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
                    .ok()?
                    .reply()
                    .ok()?
                    .value32()?
                    .next()
            })
            .unwrap_or(0)
        }

        pub fn prepare_window(&self, id: WindowId) -> Result<(), String> {
            composite::query_version(&self.conn, 0, 4)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            self.conn
                .change_window_attributes(
                    id.handle as Window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )
                .map_err(|e| e.to_string())?
                .check()
                .map_err(|e| e.to_string())?;
            composite::redirect_window(
                &self.conn,
                id.handle as Window,
                composite::Redirect::AUTOMATIC,
            )
            .map_err(|e| e.to_string())?
            .check()
            .map_err(|e| format!("Cannot capture this window: {e}"))
        }

        pub fn capture_window(&mut self, id: WindowId) -> Result<RgbImage, String> {
            let result = (|| -> Result<_, Box<dyn std::error::Error>> {
                let window = id.handle as Window;
                while let Some(event) = self.conn.poll_for_event()? {
                    if matches!(event, Event::DestroyNotify(event) if event.window == window)
                        || matches!(event, Event::UnmapNotify(event) if event.window == window)
                    {
                        return Err("The selected window was closed, minimized or hidden.".into());
                    }
                }
                let attrs = self.conn.get_window_attributes(window)?.reply()?;
                if attrs.map_state != MapState::VIEWABLE {
                    return Err("The selected window was minimized or hidden.".into());
                }
                let pid = self.conn.intern_atom(true, b"_NET_WM_PID")?.reply()?.atom;
                if self.window_pid(window, Some(pid).filter(|atom| *atom != 0)) != id.owner {
                    return Err("The selected window changed.".into());
                }
                let pixmap = self.conn.generate_id()?;
                composite::name_window_pixmap(&self.conn, window, pixmap)?.check()?;
                let frame = (|| -> Result<_, Box<dyn std::error::Error>> {
                    let geometry = self.conn.get_geometry(pixmap)?.reply()?;
                    let area = Region {
                        x: 0,
                        y: 0,
                        width: geometry.width.into(),
                        height: geometry.height.into(),
                    };
                    Ok(self.capture_drawable(pixmap, area, geometry.depth, attrs.visual)?)
                })();
                self.conn.free_pixmap(pixmap)?.check()?;
                frame
            })();
            result.map_err(|e| format!("Cannot capture the selected window: {e}"))
        }

        pub fn capture(&mut self, area: Region) -> Result<RgbImage, String> {
            self.capture_drawable(self.root, area, self.depth, self.visual)
        }

        fn capture_drawable(
            &self,
            drawable: Drawable,
            area: Region,
            depth: u8,
            visual_id: u32,
        ) -> Result<RgbImage, String> {
            let count = area.pixel_count()?;
            let setup = self.conn.setup();
            let visual = setup
                .roots
                .iter()
                .flat_map(|screen| &screen.allowed_depths)
                .flat_map(|depth| &depth.visuals)
                .find(|visual| visual.visual_id == visual_id);
            let format = setup.pixmap_formats.iter().find(|f| f.depth == depth);
            let (Some(visual), Some(format)) = (visual, format) else {
                return Err("Cannot determine the X11 pixel format.".into());
            };
            if visual.class != VisualClass::TRUE_COLOR
                || !matches!(format.bits_per_pixel, 16 | 24 | 32)
                || format.scanline_pad == 0
            {
                return Err("This X11 pixel format is unsupported.".into());
            }
            let outside = |_| "Screen area is outside the X11 capture range.".to_string();
            let x = i16::try_from(area.x).map_err(outside)?;
            let y = i16::try_from(area.y).map_err(outside)?;
            let width = u16::try_from(area.width).map_err(outside)?;
            let height = u16::try_from(area.height).map_err(outside)?;
            let image = self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    drawable,
                    x,
                    y,
                    width,
                    height,
                    u32::MAX,
                )
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| format!("Cannot capture X11 screen: {e}"))?;
            let bits = usize::from(format.bits_per_pixel);
            let pad = usize::from(format.scanline_pad);
            let stride = (usize::from(width) * bits).div_ceil(pad) * pad / 8;
            if image.data.len() < stride * usize::from(height) {
                return Err("X11 returned an incomplete capture.".into());
            }
            let bytes = bits / 8;
            let channels = [visual.red_mask, visual.green_mask, visual.blue_mask].map(|mask| {
                let shift = mask.trailing_zeros().min(31);
                (mask, shift, (mask >> shift).max(1))
            });
            let mut rgb = Vec::with_capacity(count * 3);
            for row in image.data.chunks_exact(stride).take(usize::from(height)) {
                for pixel in row[..usize::from(width) * bytes].chunks_exact(bytes) {
                    let mut padded = [0; 4];
                    let value = if setup.image_byte_order == ImageOrder::LSB_FIRST {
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
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetSystemMetrics, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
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

        pub fn sources(&self) -> Result<Vec<Source>, String> {
            unsafe extern "system" fn monitor(
                _: HMONITOR,
                _: HDC,
                rect: *mut RECT,
                data: LPARAM,
            ) -> i32 {
                let sources = unsafe { &mut *(data as *mut Vec<Source>) };
                let rect = unsafe { &*rect };
                let area = Region {
                    x: rect.left,
                    y: rect.top,
                    width: (rect.right - rect.left).max(0) as u32,
                    height: (rect.bottom - rect.top).max(0) as u32,
                };
                if area.pixel_count().is_ok() {
                    sources.push(Source {
                        label: format!(
                            "Display {} ({} × {})",
                            sources.len() + 1,
                            area.width,
                            area.height
                        ),
                        target: Target::Display(area),
                    });
                }
                1
            }

            unsafe extern "system" fn window(hwnd: HWND, data: LPARAM) -> i32 {
                let sources = unsafe { &mut *(data as *mut Vec<Source>) };
                let mut title = [0; 256];
                let mut owner = 0;
                unsafe {
                    if IsWindowVisible(hwnd) == 0
                        || IsIconic(hwnd) != 0
                        || GetWindowThreadProcessId(hwnd, &mut owner) == 0
                        || owner == std::process::id()
                    {
                        return 1;
                    }
                    let length = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
                    if length > 0 {
                        let label = String::from_utf16_lossy(&title[..length as usize]);
                        sources.push(Source {
                            label,
                            target: Target::Window(WindowId {
                                handle: hwnd as usize,
                                owner,
                            }),
                        });
                    }
                }
                1
            }

            let mut sources = Vec::new();
            unsafe {
                let data = (&mut sources as *mut Vec<Source>) as LPARAM;
                EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(monitor), data);
                if sources.is_empty() {
                    sources.push(Source {
                        label: "Entire desktop".into(),
                        target: Target::Display(self.desktop()?),
                    });
                }
                EnumWindows(Some(window), data);
            }
            Ok(sources)
        }

        fn window_region(&self, id: WindowId) -> Result<Region, String> {
            let hwnd = id.handle as HWND;
            let mut owner = 0;
            let mut rect = RECT::default();
            unsafe {
                if GetWindowThreadProcessId(hwnd, &mut owner) == 0
                    || owner != id.owner
                    || IsWindowVisible(hwnd) == 0
                    || IsIconic(hwnd) != 0
                    || GetWindowRect(hwnd, &mut rect) == 0
                {
                    return Err("The selected window was closed, minimized or hidden.".into());
                }
            }
            Ok(Region {
                x: 0,
                y: 0,
                width: (rect.right - rect.left).max(0) as u32,
                height: (rect.bottom - rect.top).max(0) as u32,
            })
        }

        pub fn prepare_window(&self, id: WindowId) -> Result<(), String> {
            self.window_region(id)?.pixel_count().map(|_| ())
        }

        pub fn capture_window(&mut self, id: WindowId) -> Result<RgbImage, String> {
            self.capture_bitmap(self.window_region(id)?, Some(id.handle as HWND))
        }

        pub fn capture(&mut self, area: Region) -> Result<RgbImage, String> {
            self.capture_bitmap(area, None)
        }

        fn capture_bitmap(&self, area: Region, window: Option<HWND>) -> Result<RgbImage, String> {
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
                        std::ptr::write_bytes(bits.cast::<u8>(), 0, count * 4);
                        let captured = if let Some(window) = window {
                            // PW_RENDERFULLCONTENT asks the window to render into our bitmap.
                            // The desktop is never used as a fallback for window capture.
                            PrintWindow(window, dc, 2)
                        } else {
                            BitBlt(
                                dc,
                                0,
                                0,
                                width,
                                height,
                                source,
                                area.x,
                                area.y,
                                SRCCOPY | CAPTUREBLT,
                            )
                        };
                        if captured != 0 && GdiFlush() != 0 {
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
