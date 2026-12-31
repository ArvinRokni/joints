# nakh (نخ)

**English** · [فارسی](README.fa.md)

nakh shares clipboard text, files, and a live region of your screen between Windows and Linux computers on the same local network. Devices discover one another automatically. The application executable and CLI are named `nakh`.

## Get started

1. Download the x86-64 executable for your platform from [GitHub Releases](https://github.com/ArvinRokni/nakh/releases/latest).
2. On Windows, open `nakh-windows-x86_64.exe`. If Windows Firewall prompts you, allow access on your trusted private network. On Linux, run these commands from the download directory:

   ```sh
   chmod +x nakh-linux-x86_64
   ./nakh-linux-x86_64
   ```

3. Open nakh on both computers, connect them to the same LAN, and enter a display name on each. After a few seconds, the other computer should appear under **People on this LAN**.

On Linux, nakh can access the clipboard directly on X11 and on Wayland compositors that support clipboard data control. `wl-clipboard` on Wayland or `xclip` or `xsel` on X11 also keeps copied text available after nakh exits and is required for the `nakh paste` CLI command. The desktop file picker uses `zenity` or `kdialog`. The tray uses StatusNotifierItem, which GNOME typically exposes through an AppIndicator extension. When the tray is available, closing the window hides nakh and **Quit** exits it. Without a tray, closing the window exits the app.

## Share with another device

| Action | How it works |
| --- | --- |
| **Send clipboard** | The recipient chooses **Copy to clipboard** to replace their clipboard with your text. |
| **Request clipboard** | The other person chooses **Share clipboard** to copy their current text to your clipboard. |
| **Send file** | The recipient sees the filename and size. After **Accept file**, nakh saves it to `Downloads/nakh` in their home directory and adds a number if the filename already exists. |
| **Paste last received** | Put the last received text back on your clipboard. |
| **Screen** | Choose **Share screen** to share a live area, display, or window. Choose **Request screen** to ask the other person to share. |

Clipboard transfers support text up to 1 MiB. File transfers support files up to 32 MiB through **Send file** or the CLI. Unanswered desktop clipboard offers and clipboard or file requests expire after 60 seconds.

### Share a screen or window

Choose **Share screen**, then select **Screen area**, **Display**, or **Window**. For a screen area, drag with the mouse on the full-screen selection overlay and click **Start sharing**. For a display or window, select the source and confirm. The recipient clicks **View screen**. When responding to **Request screen**, click **Choose source** to open the same picker.

The selection stays at fixed screen coordinates, so windows that move over that region appear in the stream. Minimize nakh to reveal the content behind it. The sharer can stop from the **Sharing your screen** indicator or the tray, and the viewer can click **Stop viewing**. While watching, click **Full screen** to enlarge the stream. Press **Esc** or click **Exit full screen** to return to the window. Closing the main window or turning sharing off also ends the session. nakh does not save the stream.

On Wayland, the system's screen-sharing dialog grants access to the selected display or window. For **Screen area**, first select a display in that dialog, then drag over its full-screen preview. Sharing requires PipeWire, a ScreenCast-capable XDG Desktop Portal backend for your desktop, and GStreamer with the PipeWire and PNG plugins. On Debian or Ubuntu, install `gstreamer1.0-tools`, `gstreamer1.0-pipewire`, `gstreamer1.0-plugins-base`, and `gstreamer1.0-plugins-good`. Window sharing depends on the desktop portal backend. On Windows and X11, minimized windows and some protected or hardware-rendered windows may be unavailable. Use current desktop builds on both computers.

### Quick paste and settings

- Press `Ctrl+Alt+V` to open **Quick paste** near the pointer. Use the arrow keys and `Enter` to choose **Myself** or request a peer’s clipboard. Press `Esc` to dismiss the menu. If the original window is still active when a peer approves, nakh pastes there automatically. Otherwise, press `Ctrl+V` when you’re ready.
- The global shortcut and automatic paste work on Windows and X11. On Wayland, use the **Quick paste** button and paste manually if needed.
- Click your name to open **Settings**, where you can change your display name, customize the shortcut, and enable **Run at startup**. When startup is enabled, nakh opens in the tray if available.
- Use **Online** in the window or **Turn off** in the tray to pause discovery and transfers. Turn sharing back on the same way.

## Network and privacy

Use nakh on a trusted LAN. Discovery broadcasts the device name and ID over IPv4 on UDP port `45678`. Transfers use unencrypted HTTP on TCP port `45679`, including clipboard text, files, and screen frames.

To restrict incoming requests, set the same **Team key** on every device. Use **Remove key** to clear it. The key does not encrypt transfers or hide devices from discovery. For a terminal or script, set `NAKH_KEY` before launch. The environment value takes precedence over the saved key at startup.

If peers do not appear, check that sharing is on for both devices, that both are on the same network, and that the firewall or guest Wi-Fi does not block local connections. On Linux, set `NAKH_FOREGROUND=1` when launching from the terminal to keep the desktop app attached for troubleshooting. nakh stores its settings and logs under `~/.config/nakh/` on Linux (`$XDG_CONFIG_HOME/nakh/` if set) and `%APPDATA%\nakh\` on Windows.

## Command line

Start the desktop app or run the headless daemon first. The examples below use the executable name from a local build. Substitute the downloaded filename when running a release binary.

```sh
./nakh serve --name ali
./nakh peers
./nakh copy sara
./nakh paste
./nakh paste sara
./nakh sendfile sara report.pdf
./nakh requests
./nakh allow 1
./nakh deny 1
```

Run `serve` in its own terminal. Only one desktop instance or daemon can listen on the fixed ports at a time. Use a peer name from `peers` or the displayed ID if names are duplicated. On Windows, use `.\nakh.exe` in PowerShell.

The CLI command `copy sara` sends text to Sara’s inbox. She can retrieve it with **Paste last received** or `nakh paste`. The commands `paste sara` and `sendfile sara report.pdf` ask Sara to approve. On a headless receiver, use `requests` to find the pending request ID and answer with `allow` or `deny`. Reading and writing the system clipboard still requires access to a desktop clipboard session.

## Build and contribute

Use stable Rust and Cargo. On Debian or Ubuntu, install `build-essential` and `pkg-config`. On Windows, use the Rust MSVC toolchain and the Visual Studio C++ Build Tools.

```sh
git clone https://github.com/ArvinRokni/nakh.git
cd nakh
cargo test --locked
cargo build --locked --release
```

The executable is `target/release/nakh` on Linux and `target/release/nakh.exe` on Windows. On x86-64 Linux, `./build.sh` also copies the build to `dist/linux-x86_64/`. To cross-compile for Windows, install the `x86_64-pc-windows-gnu` Rust target and MinGW-w64, then set `MINGW_CC` to the path of `x86_64-w64-mingw32-gcc-posix` when you run the script. It places the Windows build in `dist/windows-x86_64/`.

Bug reports and pull requests are welcome. For bugs, include the app version, operating system, desktop session (X11 or Wayland on Linux), and steps to reproduce. [Open an issue](https://github.com/ArvinRokni/nakh/issues).

## Updates and releases

The x86-64 desktop builds check GitHub for a stable update after startup and then every 15 minutes. nakh verifies the signed manifest and downloaded binary, waits for active transfers and screen sharing to finish, and restarts to install the update. If the new executable fails its startup check, nakh restores the previous one. Automatic installation needs write access to the executable’s directory. Replace builds older than `0.1.1` manually.

Version `0.1.1` can upgrade in place. The updater keeps the installed filename, and nakh reuses the existing `copypaste` settings directory unless a `nakh` directory already exists. New downloads go to `Downloads/nakh`. Existing scripts can still use `COPYPASTE_KEY` and `COPYPASTE_FOREGROUND`.

To publish a release, update the package version in `Cargo.toml` and `Cargo.lock`, then push the matching `v<version>` tag. The [release workflow](.github/workflows/build.yml) tests and builds both platforms, then publishes the binaries, `update.json`, and `update.json.sig`. The repository’s `UPDATE_SIGNING_KEY` Actions secret must contain the Ed25519 private key in PEM format that matches the embedded [public key](src/update-public-key.hex).

## License

This repository does not yet include a license.
