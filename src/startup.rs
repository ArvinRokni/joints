pub use platform::{is_enabled, set_enabled};

#[cfg(target_os = "linux")]
mod platform {
    use std::env;
    use std::fs::{self, OpenOptions};
    use std::io::{self, ErrorKind, Write};
    use std::path::{Path, PathBuf};

    fn entry_path() -> io::Result<PathBuf> {
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                io::Error::new(ErrorKind::NotFound, "user config directory unavailable")
            })?;
        // Reuse the login entry so upgrades keep the existing startup setting.
        Ok(config.join("autostart/copypaste.desktop"))
    }

    pub fn is_enabled() -> io::Result<bool> {
        match fs::read_to_string(entry_path()?) {
            Ok(entry) => Ok(!entry.lines().any(|line| {
                matches!(
                    line.trim(),
                    "Hidden=true" | "X-GNOME-Autostart-enabled=false"
                )
            })),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn set_enabled(enabled: bool) -> io::Result<()> {
        let entry = entry_path()?;
        if !enabled {
            return match fs::remove_file(entry) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }

        let command = desktop_command(&env::current_exe()?)?;
        let contents =
            format!("[Desktop Entry]\nType=Application\nName=نخ (nakh)\nExec={command}\n");
        let temp = entry.with_extension(format!("{}.tmp", crate::random_id()));
        fs::create_dir_all(entry.parent().expect("autostart directory"))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = file
            .write_all(contents.as_bytes())
            .and_then(|()| fs::rename(&temp, entry));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn desktop_command(exe: &Path) -> io::Result<String> {
        let path = exe
            .to_str()
            .filter(|path| !path.contains('=') && !path.chars().any(char::is_control))
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "unsupported executable path"))?;
        // Launchers may check the executable before expanding %% in the arguments.
        // Desktop entry string escaping applies before Exec argument quoting.
        let mut command = String::from("/usr/bin/env -- \"");
        for ch in path.chars() {
            match ch {
                '\\' => command.push_str(r"\\\\"),
                '"' | '`' | '$' => {
                    command.push_str(r"\\");
                    command.push(ch);
                }
                '%' => command.push_str("%%"),
                _ => command.push(ch),
            }
        }
        command.push_str("\" --startup");
        Ok(command)
    }
}

#[cfg(windows)]
mod platform {
    use std::env;
    use std::io::{self, ErrorKind};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
    use windows_sys::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_ANY,
    };

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    // Reuse the login entry so upgrades keep the existing startup setting.
    const NAME: &str = "copypaste";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn is_enabled() -> io::Result<bool> {
        let mut size = 0;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(KEY).as_ptr(),
                wide(NAME).as_ptr(),
                RRF_RT_ANY,
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    pub fn set_enabled(enabled: bool) -> io::Result<()> {
        let key = wide(KEY);
        let name = wide(NAME);
        if !enabled {
            let status =
                unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
            return match status {
                ERROR_FILE_NOT_FOUND => Ok(()),
                status => registry_result(status),
            };
        }

        let exe = env::current_exe()?;
        let mut command = vec![b'"' as u16];
        command.extend(exe.as_os_str().encode_wide());
        command.extend(wide("\" --startup"));
        // Windows limits Run entries to a 260-character command line.
        if command.len() > 261 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "startup command exceeds 260 characters",
            ));
        }
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * size_of::<u16>()) as u32,
            )
        };
        registry_result(status)
    }

    fn registry_result(status: WIN32_ERROR) -> io::Result<()> {
        match status {
            ERROR_SUCCESS => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
}
