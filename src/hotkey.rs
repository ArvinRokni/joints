// X11 uses a passive key grab. Windows uses RegisterHotKey on the listener thread.
use std::fmt;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
    key: String,
}

impl Default for Shortcut {
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            super_key: false,
            key: "V".into(),
        }
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (enabled, name) in [
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
            (self.super_key, "Super"),
        ] {
            if enabled {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&self.key)
    }
}

const NAMED_KEYS: &[(&str, u32, u32)] = &[
    // Name, X11 keysym, Windows virtual-key code
    ("Space", 0x20, 0x20),
    ("Enter", 0xff0d, 0x0d),
    ("Esc", 0xff1b, 0x1b),
    ("Tab", 0xff09, 0x09),
    ("Insert", 0xff63, 0x2d),
    ("Delete", 0xffff, 0x2e),
    ("Home", 0xff50, 0x24),
    ("End", 0xff57, 0x23),
    ("PageUp", 0xff55, 0x21),
    ("PageDown", 0xff56, 0x22),
    ("Left", 0xff51, 0x25),
    ("Up", 0xff52, 0x26),
    ("Right", 0xff53, 0x27),
    ("Down", 0xff54, 0x28),
];

impl std::str::FromStr for Shortcut {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        let mut parts = raw.split('+').map(str::trim);
        let key = parts.next_back().unwrap_or_default().to_ascii_uppercase();
        let key = match key.as_bytes() {
            [ch] if ch.is_ascii_alphanumeric() => key,
            _ => {
                if let Some((name, _, _)) = NAMED_KEYS
                    .iter()
                    .find(|(name, _, _)| name.eq_ignore_ascii_case(&key))
                {
                    (*name).into()
                } else if let Some(n) = key
                    .strip_prefix('F')
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| (1..=12).contains(n))
                {
                    format!("F{n}")
                } else {
                    return Err("Use a letter, digit, F1–F12, or a key such as Space or Up.".into());
                }
            }
        };
        let mut shortcut = Self {
            ctrl: false,
            alt: false,
            shift: false,
            super_key: false,
            key,
        };
        for part in parts {
            let modifier = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => &mut shortcut.ctrl,
                "alt" => &mut shortcut.alt,
                "shift" => &mut shortcut.shift,
                "super" | "win" => &mut shortcut.super_key,
                _ => return Err(format!("Unknown modifier: {part}. Use Ctrl, Alt, Shift, or Super.")),
            };
            if *modifier {
                return Err(format!("Duplicate modifier: {part}."));
            }
            *modifier = true;
        }
        if !(shortcut.ctrl || shortcut.alt || shortcut.shift || shortcut.super_key) {
            return Err("Include at least one modifier, for example Ctrl+Shift+V.".into());
        }
        if shortcut.to_string() == "Ctrl+V" {
            return Err("Ctrl+V is reserved for pasting.".into());
        }
        Ok(shortcut)
    }
}

impl Shortcut {
    pub fn load() -> Self {
        crate::config_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("hotkey")).ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or_default()
    }

    fn save(&self) -> Result<(), String> {
        let dir = crate::config_dir().ok_or("Cannot find a config directory.")?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create config directory: {e}"))?;
        let temp = dir.join("hotkey.tmp");
        std::fs::write(&temp, self.to_string())
            .and_then(|()| std::fs::rename(&temp, dir.join("hotkey")))
            .map_err(|e| format!("Cannot save shortcut: {e}"))
    }

    fn key_code(&self) -> u32 {
        if let Some((_, x11, windows)) = NAMED_KEYS.iter().find(|(name, _, _)| *name == self.key) {
            return if cfg!(windows) { *windows } else { *x11 };
        }
        if self.key.len() == 1 {
            let key = self.key.as_bytes()[0];
            return if cfg!(windows) { key } else { key.to_ascii_lowercase() }.into();
        }
        let function = self.key[1..].parse::<u32>().expect("validated function key");
        if cfg!(windows) { 0x6f + function } else { 0xffbd + function }
    }
}

pub enum Event {
    Unavailable(String),
    Changed(Result<Shortcut, String>),
    Pressed(Option<usize>),
}

pub fn spawn(
    initial: Shortcut,
    wake: impl Fn() + Send + 'static,
) -> (Sender<Shortcut>, Receiver<Event>) {
    let (change, changes) = mpsc::channel::<Shortcut>();
    let (event_tx, events) = mpsc::channel();
    std::thread::spawn(move || {
        let notify = |event| {
            let _ = event_tx.send(event);
            wake();
        };
        let mut current = initial;
        let mut registered = match Registration::new(&current, 1) {
            Ok(binding) => Some(binding),
            Err(e) => {
                crate::log_line(&format!("hotkey {current} unavailable: {e}"));
                notify(Event::Unavailable(e));
                None
            }
        };
        let mut next_id = 2;
        loop {
            let change = if registered.is_some() {
                changes.recv_timeout(Duration::from_millis(24))
            } else {
                changes.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match change {
                Ok(shortcut) => {
                    let result = if shortcut == current && registered.is_some() {
                        shortcut.save()
                    } else {
                        // Keep the existing registration until the replacement is registered and saved.
                        Registration::new(&shortcut, next_id).and_then(|binding| {
                            shortcut.save()?;
                            registered = Some(binding);
                            next_id = 3 - next_id;
                            Ok(())
                        })
                    };
                    if result.is_ok() {
                        current = shortcut.clone();
                    }
                    notify(Event::Changed(result.map(|()| shortcut)));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }

            if let Some(binding) = &mut registered {
                match binding.pressed() {
                    Ok(true) => notify(Event::Pressed(active_window())),
                    Ok(false) => {}
                    Err(e) => {
                        registered = None;
                        notify(Event::Unavailable(e));
                    }
                }
            }
        }
    });
    (change, events)
}

/// Mouse position and screen size in physical pixels.
pub fn cursor_place() -> Option<(f32, f32, f32, f32)> {
    #[cfg(target_os = "linux")]
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::*;
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        let q = conn.query_pointer(root).ok()?.reply().ok()?;
        let screen = &conn.setup().roots[screen_num];
        Some((
            q.root_x as f32,
            q.root_y as f32,
            screen.width_in_pixels as f32,
            screen.height_in_pixels as f32,
        ))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
        };
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return None;
            }
            Some((
                pt.x as f32,
                pt.y as f32,
                GetSystemMetrics(SM_CXSCREEN) as f32,
                GetSystemMetrics(SM_CYSCREEN) as f32,
            ))
        }
    }
}

/// The window that currently has keyboard focus, so we can give it back
/// focus after the menu closes and send Ctrl+V to it.
fn active_window() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::*;
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
            if let Ok(reply) = cookie.reply() {
                if let Ok(prop) = conn
                    .get_property(false, root, reply.atom, AtomEnum::WINDOW, 0, 1)
                    .ok()?
                    .reply()
                {
                    if let Some(w) = prop.value32().and_then(|mut it| it.next()) {
                        if w > 1 {
                            return Some(w as usize);
                        }
                    }
                }
            }
        }
        let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
        (focus > 1).then_some(focus as usize)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        let h = unsafe { GetForegroundWindow() };
        (!h.is_null()).then_some(h as usize)
    }
}

/// Focus `target` again and press Ctrl+V there. Runs on its own thread so the
/// caller (a background task) is not blocked; waits first so the menu window
/// is gone and focus has settled.
pub fn paste_into(target: usize) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(220));
        #[cfg(target_os = "linux")]
        linux_paste(target, true);
        #[cfg(windows)]
        win_paste(target, true);
    });
}

/// A delayed approval may arrive after the user has switched applications.
pub fn paste_if_active(target: usize) -> bool {
    #[cfg(target_os = "linux")]
    return linux_paste(target, false);
    #[cfg(windows)]
    return win_paste(target, false);
}

#[cfg(target_os = "linux")]
fn keycode(conn: &impl x11rb::connection::Connection, keysym: u32) -> Option<u8> {
    use x11rb::protocol::xproto::ConnectionExt;
    let first = conn.setup().min_keycode;
    let count = conn.setup().max_keycode - first + 1;
    let map = conn.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
    let per = map.keysyms_per_keycode as usize;
    (0..count as usize)
        .find(|i| map.keysyms.get(i * per).copied() == Some(keysym))
        .map(|i| first + i as u8)
}

#[cfg(target_os = "linux")]
fn linux_paste(target: usize, restore_focus: bool) -> bool {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::xtest::ConnectionExt as _;

    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return false;
    };
    let root = conn.setup().roots[screen_num].root;
    let w = target as u32;
    if restore_focus && w > 1 {
        // Ask the window manager to activate the window again (EWMH), then
        // fall back to setting X input focus directly.
        if let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
            if let Ok(reply) = cookie.reply() {
                let ev = ClientMessageEvent::new(32, w, reply.atom, [1u32, 0, 0, 0, 0]);
                let _ = conn.send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    ev,
                );
            }
        }
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, w, 0u32);
        let _ = conn.flush();
        std::thread::sleep(std::time::Duration::from_millis(140));
    }

    let (Some(ctrl), Some(v)) = (keycode(&conn, 0xffe3), keycode(&conn, 0x76)) else {
        return false;
    };
    if !restore_focus && active_window() != Some(target) {
        return false;
    }
    for (ev, code) in [
        (KEY_PRESS_EVENT, ctrl),
        (KEY_PRESS_EVENT, v),
        (KEY_RELEASE_EVENT, v),
        (KEY_RELEASE_EVENT, ctrl),
    ] {
        let _ = conn.xtest_fake_input(ev, code, 0u32, root, 0, 0, 0);
        let _ = conn.flush();
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    true
}

#[cfg(windows)]
fn win_paste(target: usize, restore_focus: bool) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_CONTROL, VK_V,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

    let h = target as HWND;
    if restore_focus && !h.is_null() {
        unsafe {
            SetForegroundWindow(h);
        }
        std::thread::sleep(std::time::Duration::from_millis(140));
    }
    let key = |vk: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ];
    if !restore_focus && active_window() != Some(target) {
        return false;
    }
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    sent == inputs.len() as u32
}

#[cfg(target_os = "linux")]
struct Registration {
    conn: x11rb::rust_connection::RustConnection,
    keycode: u8,
    held: bool,
}

#[cfg(target_os = "linux")]
impl Registration {
    fn new(shortcut: &Shortcut, _id: i32) -> Result<Self, String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xkb::{self, BoolCtrl, PerClientFlag, ID};
        use x11rb::protocol::xproto::*;

        let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("no X11 display ({e})"))?;
        let root = conn.setup().roots[screen_num].root;
        let keycode = keycode(&conn, shortcut.key_code())
            .ok_or_else(|| format!("{} is missing from the X11 keymap", shortcut.key))?;
        let mut mods = ModMask::default();
        for (enabled, mask) in [
            (shortcut.ctrl, ModMask::CONTROL),
            (shortcut.alt, ModMask::M1),
            (shortcut.shift, ModMask::SHIFT),
            (shortcut.super_key, ModMask::M4),
        ] {
            if enabled {
                mods |= mask;
            }
        }
        // Receive repeated presses without synthetic releases while the key is held.
        if xkb::use_extension(&conn, 1, 0)
            .ok()
            .and_then(|request| request.reply().ok())
            .is_some_and(|reply| reply.supported)
        {
            let empty = BoolCtrl::from(0u32);
            let flag = PerClientFlag::DETECTABLE_AUTO_REPEAT;
            if let Ok(request) =
                xkb::per_client_flags(&conn, ID::USE_CORE_KBD.into(), flag, flag, empty, empty, empty)
            {
                let _ = request.reply();
            }
        }
        for locks in [ModMask::default(), ModMask::LOCK, ModMask::M2, ModMask::LOCK | ModMask::M2] {
            conn.grab_key(false, root, mods | locks, keycode, GrabMode::ASYNC, GrabMode::ASYNC)
                .map_err(|e| e.to_string())?
                .check()
                .map_err(|_| "already used by another program".to_string())?;
        }
        // Dropping the connection releases its grabs, including partial registrations.
        Ok(Self { conn, keycode, held: false })
    }

    fn pressed(&mut self) -> Result<bool, String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::Event;

        let mut pressed = false;
        while let Some(event) = self.conn.poll_for_event().map_err(|e| e.to_string())? {
            match event {
                Event::KeyPress(e) if e.detail == self.keycode => {
                    pressed |= !self.held;
                    self.held = true;
                }
                Event::KeyRelease(e) if e.detail == self.keycode => self.held = false,
                _ => {}
            }
        }
        Ok(pressed)
    }
}

#[cfg(windows)]
struct Registration(i32);

#[cfg(windows)]
impl Registration {
    fn new(shortcut: &Shortcut, id: i32) -> Result<Self, String> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_NOREMOVE};

        let mut mods = MOD_NOREPEAT;
        for (enabled, mask) in [
            (shortcut.ctrl, MOD_CONTROL),
            (shortcut.alt, MOD_ALT),
            (shortcut.shift, MOD_SHIFT),
            (shortcut.super_key, MOD_WIN),
        ] {
            if enabled {
                mods |= mask;
            }
        }
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
            if RegisterHotKey(std::ptr::null_mut(), id, mods, shortcut.key_code()) == 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        Ok(Self(id))
    }

    fn pressed(&mut self) -> Result<bool, String> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY};

        let mut pressed = false;
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), WM_HOTKEY, WM_HOTKEY, PM_REMOVE) != 0 {
                pressed |= msg.wParam == self.0 as usize;
            }
        }
        Ok(pressed)
    }
}

#[cfg(windows)]
impl Drop for Registration {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
        unsafe {
            UnregisterHotKey(std::ptr::null_mut(), self.0);
        }
    }
}
