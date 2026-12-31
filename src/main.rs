// GUI app on Windows: no console window when double-clicked. CLI subcommands
// attach to the parent console in main().
#![cfg_attr(windows, windows_subsystem = "windows")]

mod clip;
mod consent;
mod daemon;
mod discovery;
mod gui;
mod hotkey;
mod screen;
mod screen_capture;
mod screen_ui;
mod startup;
mod update;
#[cfg(target_os = "linux")]
mod tray_linux;
#[cfg(windows)]
mod tray_win;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const HTTP_PORT: u16 = 45679;
pub const MAX_FILE: usize = 32 * 1024 * 1024;

/// Prints a line without panicking when there is no console (Windows GUI
/// subsystem apps have invalid stdout, where `println!` panics and can abort).
#[macro_export]
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// Commands the tray (or window) can trigger on the running app.
#[derive(Clone, Debug)]
pub enum Action {
    Show,
    Send(String),
    Pull(String),
    SendFile(String),
    StopScreen,
    PasteInbox,
    SetPaused(bool),
    Quit,
}

pub struct Ctx {
    name: Mutex<String>,
    pub id: String,
    pub key: Mutex<Option<String>>,
    pub state: Mutex<State>,
    pub inbox_seq: AtomicU64,
    pub file_seq: AtomicU64,
    pub paused: AtomicBool,
    pub focus: AtomicBool,
    pub gui_attached: AtomicBool,
    pub updating: AtomicBool,
    pub transfer_gate: RwLock<()>,
    pub clipboard_offer: Mutex<Option<daemon::ClipboardOffer>>,
    pub consent: consent::Consent,
    pub screen: screen::Screen,
    pub clip_write: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    pub clip_read: Box<dyn Fn() -> Result<String, String> + Send + Sync>,
    pub save_file: Box<dyn Fn(&str, &[u8]) -> Result<PathBuf, String> + Send + Sync>,
}

pub struct State {
    pub peers: HashMap<String, PeerEntry>,
    pub inbox: Option<InboxView>,
    pub file: Option<FileNotice>,
}

/// A file received from a peer; seq increments per received file so the GUI
/// only announces each one once.
#[derive(Serialize, Deserialize, Clone)]
pub struct FileNotice {
    pub seq: u64,
    pub from: String,
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct PeerEntry {
    pub id: String,
    pub name: String,
    pub host: String,
    pub last_seen: Instant,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct InboxView {
    pub from: String,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PeerView {
    pub name: String,
    pub id: String,
    pub host: String,
}

impl Ctx {
    pub fn name(&self) -> String {
        self.name.lock().unwrap().clone()
    }

    pub fn set_name(&self, name: &str) {
        *self.name.lock().unwrap() = name.to_string();
    }

    pub fn key(&self) -> Option<String> {
        self.key.lock().unwrap().clone()
    }

    pub fn key_is_set(&self) -> bool {
        self.key.lock().unwrap().is_some()
    }

    pub fn set_key(&self, key: Option<String>) {
        *self.key.lock().unwrap() = key;
        self.consent.cancel_all();
        self.cancel_clipboard_offer();
        self.screen.stop();
    }

    pub fn add_peer(&self, id: &str, name: &str, host: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let is_new = !st.peers.contains_key(id);
        st.peers.insert(
            id.to_string(),
            PeerEntry {
                id: id.to_string(),
                name: name.to_string(),
                host: host.to_string(),
                last_seen: Instant::now(),
            },
        );
        is_new
    }

    pub fn prune(&self, timeout: Duration) -> Vec<String> {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        let stale: Vec<String> = st
            .peers
            .iter()
            .filter(|(_, p)| now.duration_since(p.last_seen) > timeout)
            .map(|(id, _)| id.clone())
            .collect();
        stale
            .iter()
            .filter_map(|id| st.peers.remove(id).map(|p| p.name))
            .collect()
    }

    pub fn find_peer(&self, query: &str) -> Result<PeerEntry, String> {
        let st = self.state.lock().unwrap();
        if let Some(p) = st.peers.get(query) {
            return Ok(p.clone());
        }
        let matches: Vec<&PeerEntry> = st
            .peers
            .values()
            .filter(|p| p.name.eq_ignore_ascii_case(query))
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => {
                let mut names: Vec<&str> = st.peers.values().map(|p| p.name.as_str()).collect();
                names.sort_unstable();
                if names.is_empty() {
                    Err(format!(
                        "no peer named '{query}' — no peers are online yet"
                    ))
                } else {
                    Err(format!(
                        "no peer named '{query}' (online: {})",
                        names.join(", ")
                    ))
                }
            }
            _ => Err(format!(
                "multiple peers are named '{query}' — use an id from `nakh peers`"
            )),
        }
    }

    pub fn peer_views(&self) -> Vec<PeerView> {
        let st = self.state.lock().unwrap();
        let mut v: Vec<PeerView> = st
            .peers
            .values()
            .map(|p| PeerView {
                name: p.name.clone(),
                id: p.id.clone(),
                host: p.host.clone(),
            })
            .collect();
        v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        v
    }
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--apply-update") {
        if let Err(error) = update::run_helper(args) {
            log_line(&format!("Update installer failed: {error}"));
            std::process::exit(1);
        }
        return;
    }

    let mut name_flag: Option<String> = None;
    let mut help = false;
    let mut at_login = false;
    let mut rest: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--name" {
            name_flag = Some(it.next().unwrap_or_default());
        } else if let Some(v) = a.strip_prefix("--name=") {
            name_flag = Some(v.to_string());
        } else if a == "-h" || a == "--help" {
            help = true;
        } else if a == "--startup" {
            at_login = true;
        } else {
            rest.push(a);
        }
    }

    #[cfg(windows)]
    if help || !rest.is_empty() {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }

    let gui_mode = !help && rest.is_empty();
    let res = if help {
        print_help();
        Ok(())
    } else {
        match rest.first().map(|s| s.as_str()) {
            None => gui_launch(name_flag, at_login),
            Some("serve") => serve_main(name_flag),
            Some("peers") => cmd_peers(),
            Some("copy") => match rest.get(1) {
                Some(p) => cmd_copy(p),
                None => Err("usage: nakh copy <peer>".into()),
            },
            Some("paste") => cmd_paste(rest.get(1).map(|s| s.as_str())),
            Some("requests") => cmd_requests(),
            Some("allow" | "deny") => match rest.get(1).and_then(|id| id.parse().ok()) {
                Some(id) => cmd_decide(id, rest[0] == "allow"),
                None => Err(format!("usage: nakh {} <request-id>", rest[0])),
            },
            Some("sendfile") => match (rest.get(1), rest.get(2)) {
                (Some(p), Some(f)) => cmd_sendfile(p, f),
                _ => Err("usage: nakh sendfile <peer> <file>".into()),
            },
            Some(other) => Err(format!("unknown command '{other}' — run `nakh --help`")),
        }
    };
    if let Err(e) = res {
        if gui_mode {
            report_fatal(&e);
        } else {
            eprintln!("error: {e}");
        }
        std::process::exit(1);
    }
}

/// Linux GUI launch from a terminal: fork a detached child and give the shell
/// its prompt back right away. Set NAKH_FOREGROUND=1 to stay attached.
fn gui_launch(name: Option<String>, at_login: bool) -> Result<(), String> {
    let running = if at_login {
        matches!(local_req("GET", "/peers", b""), Ok((200, _)))
    } else {
        show_existing() == Some(true)
    };
    if running {
        return Ok(());
    }
    #[cfg(unix)]
    if std::env::var_os("NAKH_FOREGROUND").is_none()
        && std::env::var_os("COPYPASTE_FOREGROUND").is_none()
        && tty_attached()
    {
        if let Some(code) = detach_from_terminal() {
            std::process::exit(code);
        }
    }
    gui::run(name, at_login)
}

#[cfg(unix)]
static READY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
fn tty_attached() -> bool {
    unsafe { libc::isatty(0) == 1 || libc::isatty(1) == 1 }
}

/// Some(code): we are the waiting parent and should exit with `code`.
/// None: we are the detached child (or detaching failed, so run in the foreground).
#[cfg(unix)]
fn detach_from_terminal() -> Option<i32> {
    let mut fds = [0_i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return None;
    }
    if pid == 0 {
        // Child: new session (no controlling terminal), stdio on /dev/null.
        unsafe { libc::close(fds[0]) };
        unsafe { libc::setsid() };
        let devnull = unsafe { libc::open(b"/dev/null\0".as_ptr().cast(), libc::O_RDWR) };
        if devnull >= 0 {
            unsafe {
                libc::dup2(devnull, 0);
                libc::dup2(devnull, 1);
                libc::dup2(devnull, 2);
                if devnull > 2 {
                    libc::close(devnull);
                }
            }
        }
        READY_FD.store(fds[1], std::sync::atomic::Ordering::Relaxed);
        return None;
    }

    // Parent: wait briefly for the child's "ok" (window up) or an error text.
    unsafe { libc::close(fds[1]) };
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut data = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = left.as_millis().min(1000) as i32;
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r < 0 {
            break;
        }
        if r == 0 {
            continue;
        }
        let n = unsafe { libc::read(fds[0], buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
        data.extend_from_slice(&buf[..n as usize]);
        if data.starts_with(b"ok") || data.len() > 4096 {
            break;
        }
    }
    unsafe { libc::close(fds[0]) };
    if data.starts_with(b"ok") {
        return Some(0);
    }
    if data.is_empty() {
        let log = config_dir()
            .map(|d| d.join("error.log").display().to_string())
            .unwrap_or_else(|| "error.log".into());
        eprintln!("nakh did not start — details in {log}");
    } else {
        eprintln!("error: {}", String::from_utf8_lossy(&data));
    }
    Some(1)
}

/// Tells the waiting terminal parent that the window is up.
pub fn signal_ready() {
    #[cfg(unix)]
    {
        let fd = READY_FD.swap(-1, std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            unsafe {
                libc::write(fd, b"ok".as_ptr().cast(), 2);
                libc::close(fd);
            }
        }
    }
}

/// Appends one line to `<config>/nakh/error.log` (no-op if the dir is unavailable).
pub fn log_line(msg: &str) {
    if let Some(dir) = config_dir() {
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("error.log"))
        {
            use std::io::Write;
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(f, "[{secs}] {msg}");
        }
    }
}

/// GUI-mode failures are invisible when the Windows exe has no console:
/// log to the config folder and pop a native message box.
pub fn report_fatal(msg: &str) {
    #[cfg(unix)]
    {
        let fd = READY_FD.swap(-1, std::sync::atomic::Ordering::Relaxed);
        if fd >= 0 {
            unsafe {
                libc::write(fd, msg.as_ptr().cast(), msg.len());
                libc::close(fd);
            }
        }
    }
    let _ = {
        use std::io::Write as _;
        writeln!(std::io::stderr(), "error: {msg}")
    };
    log_line(msg);
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let title = wide("nakh");
        let body = wide(msg);
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

fn print_help() {
    println!(
        "nakh — share clipboard across machines on the same LAN

USAGE:
  nakh [--name <you>]          open the window + tray app (remembers your name)
  nakh serve [--name <you>]    headless daemon, no window (for servers)
  nakh peers                   list peers found on the LAN
  nakh copy <peer>             send your clipboard to <peer>
  nakh paste [<peer>]          put the clipboard received from someone on your
                                    clipboard, or request <peer>'s clipboard
  nakh sendfile <peer> <file>  request to send a file to their Downloads/nakh
  nakh requests               list pending clipboard and file requests
  nakh allow <request-id>      approve one request
  nakh deny <request-id>       decline one request
  nakh --help

<peer> is a name from `nakh peers` (or its id when two people share a name).
NAKH_KEY, if set, must be the same on every machine."
    );
}

pub fn team_key_from_env() -> Option<String> {
    std::env::var("NAKH_KEY")
        .or_else(|_| std::env::var("COPYPASTE_KEY"))
        .ok()
        .filter(|key| !key.is_empty())
}

pub fn start_daemon(raw_name: &str) -> Result<Arc<Ctx>, String> {
    let name = clean_name(raw_name)?;
    let key = match team_key_from_env() {
        Some(k) => clean_key(&k)?,
        None => load_key(),
    };
    let ctx = Arc::new(Ctx {
        id: random_id(),
        name: Mutex::new(name),
        key: Mutex::new(key),
        state: Mutex::new(State {
            peers: HashMap::new(),
            inbox: None,
            file: None,
        }),
        inbox_seq: AtomicU64::new(0),
        file_seq: AtomicU64::new(0),
        paused: AtomicBool::new(false),
        focus: AtomicBool::new(false),
        gui_attached: AtomicBool::new(false),
        updating: AtomicBool::new(false),
        transfer_gate: RwLock::new(()),
        clipboard_offer: Mutex::new(None),
        consent: consent::Consent::default(),
        screen: screen::Screen::default(),
        clip_write: Box::new(clip::write),
        clip_read: Box::new(clip::read),
        save_file: Box::new(save_download),
    });
    daemon::start(Arc::clone(&ctx))?;
    discovery::start(Arc::clone(&ctx))?;
    Ok(ctx)
}

fn serve_main(name_flag: Option<String>) -> Result<(), String> {
    let raw = match name_flag {
        Some(n) => n,
        None => prompt_line("Your name: ")?,
    };
    let ctx = start_daemon(&raw)?;
    if !ctx.key_is_set() {
        eprintln!("warning: no team key is set — anyone on this LAN can send clipboard text or request approval");
    }
    println!(
        "nakh: {} — listening on udp/{} and http/{} (Ctrl+C to stop)",
        ctx.name(),
        discovery::UDP_PORT,
        HTTP_PORT
    );
    loop {
        std::thread::park();
    }
}

fn config_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(config_path(&base))
}

fn config_path(base: &Path) -> PathBuf {
    let current = base.join("nakh");
    let previous = base.join("copypaste");
    if !current.exists() && previous.is_dir() {
        return previous;
    }
    current
}

pub fn load_name() -> Option<String> {
    let raw = std::fs::read_to_string(config_dir()?.join("name")).ok()?;
    clean_name(&raw).ok()
}

pub fn save_name(name: &str) {
    if let Some(dir) = config_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("name"), name);
    }
}

/// Empty input means "no key". Returns the cleaned key.
pub fn clean_key(raw: &str) -> Result<Option<String>, String> {
    let k = raw.trim();
    if k.is_empty() {
        return Ok(None);
    }
    if k.chars().count() > 256 {
        return Err("team key is longer than 256 characters".into());
    }
    if k.chars().any(|c| c.is_control()) {
        return Err("team key contains control characters".into());
    }
    Ok(Some(k.to_string()))
}

fn load_key() -> Option<String> {
    let raw = std::fs::read_to_string(config_dir()?.join("key")).ok()?;
    clean_key(&raw).ok()?
}

pub fn save_key(key: &Option<String>) -> Result<(), String> {
    let dir = config_dir().ok_or("cannot find a config directory")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create config dir: {e}"))?;
    let path = dir.join("key");
    match key {
        Some(k) => {
            std::fs::write(&path, k).map_err(|e| format!("cannot save key: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

pub fn downloads_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(PathBuf::from)
    }?;
    Some(base.join("Downloads").join("nakh"))
}

/// Saves a received file into ~/Downloads/nakh without overwriting
/// existing files (adds " (1)", " (2)", ...).
fn save_download(name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = downloads_dir().ok_or("cannot find your Downloads folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    save_new_file(&dir, name, bytes)
}

fn save_new_file(dir: &std::path::Path, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    use std::io::{ErrorKind, Write};

    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    for i in 0..10_000 {
        let path = if i == 0 { dir.join(name) } else { dir.join(format!("{stem} ({i}){ext}")) };
        let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
        };
        if let Err(e) = file.write_all(bytes) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("cannot write {}: {e}", path.display()));
        }
        return Ok(path);
    }
    Err(format!("no unused filename for {name} in {}", dir.display()))
}

// Filenames and peer names travel in HTTP headers, so non-ASCII bytes are
// percent-encoded.
pub fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn clean_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("a name is required — type one at the prompt or pass --name <name>".into());
    }
    if name.chars().count() > 64 {
        return Err("name is longer than 64 characters".into());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("name contains control characters".into());
    }
    Ok(name.to_string())
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    use std::io::{BufRead, Write};
    print!("{prompt}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn random_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

fn cmd_peers() -> Result<(), String> {
    let peers = peers_list()?;
    if peers.is_empty() {
        println!("no peers found yet — make sure other machines are running nakh on the same network");
        return Ok(());
    }
    println!("{:<20} {:<18} {}", "NAME", "ID", "ADDRESS");
    for p in peers {
        println!("{:<20} {:<18} {}", p.name, p.id, p.host);
    }
    Ok(())
}

fn cmd_copy(peer: &str) -> Result<(), String> {
    println!("{}", push_to(peer)?);
    Ok(())
}

fn cmd_paste(peer: Option<&str>) -> Result<(), String> {
    let (text, source) = match peer {
        Some(p) => (pull_from(p)?, format!("{p}'s clipboard")),
        None => {
            let v = inbox_get()?;
            (v.text, format!("clipboard from {}", v.from))
        }
    };
    clip::write_for_exit(&text)?;
    println!("pasted {source} ({} chars)", text.chars().count());
    Ok(())
}

fn cmd_sendfile(peer: &str, file: &str) -> Result<(), String> {
    println!("{}", send_file_to(peer, std::path::Path::new(file))?);
    Ok(())
}

pub fn peers_list() -> Result<Vec<PeerView>, String> {
    let b = checked(local_req("GET", "/peers", b""))?;
    serde_json::from_slice(&b).map_err(|e| e.to_string())
}

fn push_to(peer: &str) -> Result<String, String> {
    let body = serde_json::json!({ "to": peer }).to_string();
    let msg = checked(local_req("POST", "/push", body.as_bytes()))?;
    Ok(String::from_utf8_lossy(&msg).trim().to_string())
}

pub fn offer_clipboard_to(peer: &str) -> Result<String, String> {
    let body = serde_json::json!({ "to": peer }).to_string();
    let msg = checked(local_req("POST", "/offer-clipboard", body.as_bytes()))?;
    Ok(String::from_utf8_lossy(&msg).trim().to_string())
}

pub fn pull_from(peer: &str) -> Result<String, String> {
    let body = serde_json::json!({ "from": peer }).to_string();
    let b = checked(local_req("POST", "/pull", body.as_bytes()))?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

pub fn inbox_get() -> Result<InboxView, String> {
    let b = checked(local_req("GET", "/inbox", b""))?;
    serde_json::from_slice(&b).map_err(|e| e.to_string())
}

pub fn file_notice() -> Option<FileNotice> {
    let b = checked(local_req("GET", "/file-notice", b"")).ok()?;
    serde_json::from_slice(&b).ok()
}

fn cmd_requests() -> Result<(), String> {
    let body = checked(local_req("GET", "/requests", b""))?;
    let requests: Vec<consent::Notice> = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    if requests.is_empty() {
        println!("No pending requests.");
    }
    for request in requests {
        println!("{}  {}", request.id, request.description());
    }
    Ok(())
}

fn cmd_decide(id: u64, allow: bool) -> Result<(), String> {
    let body = serde_json::json!({ "id": id, "allow": allow }).to_string();
    let msg = checked(http_req(
        &format!("127.0.0.1:{HTTP_PORT}"),
        "POST",
        "/decision",
        &[("X-Copypaste-Local", "1")],
        body.as_bytes(),
    ))?;
    println!("{}", String::from_utf8_lossy(&msg));
    Ok(())
}

/// Sends a local file to a peer through the local daemon.
pub fn send_file_to(peer: &str, path: &std::path::Path) -> Result<String, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("choose a file to send")?
        .to_string();
    let size = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {name}: {e}"))?
        .len();
    if size > MAX_FILE as u64 {
        return Err(format!(
            "{name} is too large (max {} MiB)",
            MAX_FILE / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {name}: {e}"))?;
    let to = pct_encode(peer);
    let fname = pct_encode(&name);
    let headers = [("X-To", to.as_str()), ("X-Filename", fname.as_str())];
    let res = http_req(
        &format!("127.0.0.1:{HTTP_PORT}"),
        "POST",
        "/sendfile",
        &headers,
        &bytes,
    )
    .map_err(|e| {
        format!("cannot reach the local nakh daemon — run `nakh` in another terminal first ({e})")
    })?;
    let msg = checked(Ok(res))?;
    Ok(String::from_utf8_lossy(&msg).trim().to_string())
}

/// Asks an already running instance to show its window.
/// Some(true): window app was focused, Some(false): a headless `serve` holds the port.
pub fn show_existing() -> Option<bool> {
    let host = format!("127.0.0.1:{HTTP_PORT}");
    match http_req(&host, "POST", "/focus", &[], b"") {
        Ok((200, _)) => Some(true),
        Ok(_) => Some(false),
        Err(_) => None,
    }
}

pub fn focus_poll() -> bool {
    matches!(local_req("GET", "/focus", b""), Ok((200, b)) if b == b"1")
}

pub fn inbox_seq() -> Option<u64> {
    let (code, b) = local_req("GET", "/inbox-seq", b"").ok()?;
    if code != 200 {
        return None;
    }
    String::from_utf8(b).ok()?.trim().parse().ok()
}

fn local_req(method: &str, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    http_req(
        &format!("127.0.0.1:{HTTP_PORT}"),
        method,
        path,
        &[],
        body,
    )
    .map_err(|e| {
        format!("cannot reach the local nakh daemon — run `nakh` in another terminal first ({e})")
    })
}

fn checked(res: Result<(u16, Vec<u8>), String>) -> Result<Vec<u8>, String> {
    let (code, body) = res?;
    if code == 200 {
        Ok(body)
    } else {
        let msg = String::from_utf8_lossy(&body).trim().to_string();
        Err(if msg.is_empty() {
            format!("HTTP {code}")
        } else {
            msg
        })
    }
}

pub fn http_req(
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    http_req_limited(host, method, path, headers, body, u64::MAX)
}

fn http_req_limited(
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    max_response: u64,
) -> Result<(u16, Vec<u8>), String> {
    let read_timeout = match path {
        "/clipboard-offer" => daemon::CLIPBOARD_CONFIRM_TIMEOUT + Duration::from_secs(20),
        "/offer-clipboard" => daemon::CLIPBOARD_CONFIRM_TIMEOUT + Duration::from_secs(35),
        "/clip-request" | "/file-offer" => consent::WAIT + Duration::from_secs(10),
        "/pull" => consent::WAIT + Duration::from_secs(25),
        "/sendfile" => consent::WAIT + Duration::from_secs(65),
        "/screen-offer" | "/screen-request" => consent::WAIT + Duration::from_secs(5),
        "/screen-frame" | "/screen-stop" => Duration::from_secs(3),
        _ => Duration::from_secs(30),
    };
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let addr = host
        .to_socket_addrs()
        .map_err(|e| format!("bad address {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("bad address {host}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {host}: {e}"))?;
    let _ = stream.set_read_timeout(Some(read_timeout));
    let write_timeout = match path {
        "/screen-frame" | "/screen-stop" => read_timeout,
        _ => Duration::from_secs(30),
    };
    let _ = stream.set_write_timeout(Some(write_timeout));
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|e| format!("send to {host}: {e}"))?;
    let mut raw = Vec::new();
    stream
        .take(max_response.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| format!("read from {host}: {e}"))?;
    if raw.len() as u64 > max_response {
        return Err(format!("response from {host} is too large"));
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("bad HTTP response from {host}"))?;
    let status_line = String::from_utf8_lossy(&raw[..split]);
    let code: u16 = status_line
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad HTTP status from {host}"))?;
    Ok((code, raw[split + 4..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::{clean_key, config_path, pct_decode, pct_encode, save_new_file};

    #[test]
    fn existing_settings_stay_in_use_after_rename() {
        let base = tempfile::tempdir().unwrap();
        let current = base.path().join("nakh");
        let previous = base.path().join("copypaste");
        assert_eq!(config_path(base.path()), current);
        std::fs::create_dir(&previous).unwrap();
        assert_eq!(config_path(base.path()), previous);
        std::fs::create_dir(&current).unwrap();
        assert_eq!(config_path(base.path()), current);
    }

    #[test]
    fn team_key_validation() {
        assert_eq!(clean_key("   ").unwrap(), None);
        assert_eq!(clean_key("  abc  ").unwrap().as_deref(), Some("abc"));
        assert!(clean_key("bad\nkey").is_err());
        assert!(clean_key(&"x".repeat(257)).is_err());
    }

    #[test]
    fn pct_and_unique_path() {
        let enc = pct_encode("گزارش final (1).txt");
        assert!(enc.is_ascii() && !enc.contains(' '));
        assert_eq!(pct_decode(&enc), "گزارش final (1).txt");
        assert_eq!(pct_decode("bad%2"), "bad%2");

        let dir = std::env::temp_dir().join(format!("nakh-uniq-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"1").unwrap();
        assert_eq!(save_new_file(&dir, "a.txt", b"2").unwrap(), dir.join("a (1).txt"));
        assert_eq!(save_new_file(&dir, "b.txt", b"3").unwrap(), dir.join("b.txt"));
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
