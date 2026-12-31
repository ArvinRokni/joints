// Linux clipboard tools can keep owning the selection after nakh exits.
// For a running app, arboard also works when those tools are missing.

#[cfg(not(windows))]
fn spawn_err(prog: &str, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{prog}: not installed")
    } else {
        format!("{prog}: {e}")
    }
}

#[cfg(not(windows))]
fn wait_timeout(
    child: &mut std::process::Child,
    dur: std::time::Duration,
) -> Result<std::process::ExitStatus, String> {
    let start = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait().map_err(|e| format!("wait: {e}"))? {
            return Ok(st);
        }
        if start.elapsed() > dur {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(not(windows))]
fn tool(prog: &str, args: &[&str], input: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    if let Some(text) = input {
        // Write tools fork a background process that keeps owning the
        // selection, and that process inherits piped stdio — waiting on the
        // pipes blocked forever. Only wait for the short-lived parent.
        let mut child = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| spawn_err(prog, e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("{prog}: {e}"))?;
        }
        let status =
            wait_timeout(&mut child, Duration::from_secs(5)).map_err(|e| format!("{prog}: {e}"))?;
        if !status.success() {
            return Err(format!("{prog}: exit {status}"));
        }
        return Ok(String::new());
    }

    let child = Command::new(prog)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_err(prog, e))?;
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel();
    let prog_name = prog.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(
            child
                .wait_with_output()
                .map_err(|e| format!("{prog_name}: {e}")),
        );
    });
    let out = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(r) => r?,
        Err(_) => {
            // A frozen clipboard owner would otherwise hang this thread forever.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            return Err(format!("{prog}: timed out"));
        }
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!(
            "{prog}: {}",
            if err.is_empty() {
                format!("exit {}", out.status)
            } else {
                err
            }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(windows))]
fn linux_read_cmds() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut cmds = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        cmds.push(("wl-paste", vec!["--no-newline"]));
    }
    cmds.push(("xclip", vec!["-selection", "clipboard", "-out"]));
    cmds.push(("xsel", vec!["--clipboard", "--output"]));
    cmds
}

#[cfg(not(windows))]
fn linux_write_cmds() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut cmds = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        cmds.push(("wl-copy", vec![]));
    }
    cmds.push(("xclip", vec!["-selection", "clipboard", "-in"]));
    cmds.push(("xsel", vec!["--clipboard", "--input"]));
    cmds
}

pub fn read() -> Result<String, String> {
    #[cfg(windows)]
    {
        read_native().map_err(|e| format!("clipboard: {e}"))
    }
    #[cfg(not(windows))]
    {
        let mut last = String::from("no clipboard tool worked");
        for (prog, args) in linux_read_cmds() {
            match tool(prog, &args, None) {
                Ok(out) => return Ok(out),
                Err(e) if e.contains("timed out") => {
                    return Err(format!("clipboard read failed: {e}"))
                }
                Err(e) => last = e,
            }
        }
        #[cfg(target_os = "linux")]
        return read_native().map_err(|e| format!("clipboard read failed: {e} ({last})"));

        #[cfg(not(target_os = "linux"))]
        Err(format!(
            "clipboard read failed: {last} (need wl-clipboard, xclip or xsel and a desktop session)"
        ))
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn read_native() -> Result<String, arboard::Error> {
    match arboard::Clipboard::new()?.get_text() {
        Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
        result => result,
    }
}

pub fn write(text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::Mutex;

        // X11 needs a live Clipboard to keep serving the copied text.
        static OWNER: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
        write_with_tools(text).or_else(|tools_error| {
            let mut owner = OWNER.lock().unwrap();
            let result = arboard::Clipboard::new().and_then(|mut clipboard| {
                clipboard.set_text(text)?;
                *owner = Some(clipboard);
                Ok(())
            });
            result.map_err(|e| format!("clipboard write failed: {e} ({tools_error})"))
        })
    }
    #[cfg(not(target_os = "linux"))]
    write_for_exit(text)
}

pub fn write_for_exit(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let mut cb = arboard::Clipboard::new().map_err(|e| format!("clipboard: {e}"))?;
        cb.set_text(text).map_err(|e| format!("clipboard: {e}"))
    }
    #[cfg(not(windows))]
    {
        write_with_tools(text).map_err(|e| format!(
            "clipboard write failed: {e} (need wl-clipboard, xclip or xsel and a desktop session for CLI paste)"
        ))
    }
}

#[cfg(not(windows))]
fn write_with_tools(text: &str) -> Result<(), String> {
    let mut last = String::from("no clipboard tool worked");
    for (prog, args) in linux_write_cmds() {
        match tool(prog, &args, Some(text)) {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    #[ignore = "requires a disposable desktop session with no clipboard tools on PATH"]
    fn clipboard_round_trip_without_tools() {
        for text in ["سلام\nclipboard\n", "updated clipboard"] {
            super::write(text).unwrap();
            assert_eq!(super::read().unwrap(), text);
        }
    }
}
