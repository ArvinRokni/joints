use ring::{digest, signature};
use semver::Version;
use serde::Deserialize;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    mpsc::{self, Receiver},
    Arc,
};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const REPO: &str = "https://github.com/ArvinRokni/nakh/releases";
const PUBLIC_KEY: &str = include_str!("update-public-key.hex");
const MAX_BINARY: usize = 64 * 1024 * 1024;
// The updater from 0.1.1 uses these variables to confirm startup and clean up.
const READY: &str = "COPYPASTE_UPDATE_READY";
const CLEANUP: &str = "COPYPASTE_UPDATE_CLEANUP";
const STAGING_PREFIX: &str = ".nakh-update-";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Manifest {
    version: String,
    // These names also bind each binary's digest to its supported platform.
    linux_x86_64: Asset,
    windows_x86_64: Asset,
}

#[derive(Deserialize)]
struct Asset {
    size: usize,
    sha256: String,
}

struct Platform {
    asset: &'static str,
    helper: &'static str,
}

fn platform() -> Option<Platform> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(Platform {
            asset: "nakh-linux-x86_64",
            helper: "installer",
        }),
        ("windows", "x86_64") => Some(Platform {
            asset: "nakh-windows-x86_64.exe",
            helper: "installer.exe",
        }),
        _ => None,
    }
}

pub struct Staged {
    dir: TempDir,
    target: PathBuf,
    version: Version,
    platform: Platform,
}

pub fn watch(ctx: eframe::egui::Context, initial_delay: Duration) -> Receiver<Staged> {
    let (send, receive) = mpsc::channel();
    if platform().is_some() {
        std::thread::spawn(move || {
            std::thread::sleep(initial_delay);
            loop {
                let checked_at = Instant::now();
                match check() {
                    Ok(Some(update)) => {
                        let _ = send.send(update);
                        ctx.request_repaint();
                        break;
                    }
                    Ok(None) => {}
                    Err(error) => crate::log_line(&format!("Update check failed: {error}")),
                }
                std::thread::sleep(CHECK_INTERVAL.saturating_sub(checked_at.elapsed()));
            }
        });
    }
    receive
}

fn download(agent: &ureq::Agent, url: &str, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut response = match agent
        .get(url)
        .header("User-Agent", "nakh-updater")
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let bytes = response
        .body_mut()
        .with_config()
        .limit(limit as u64)
        .read_to_vec()?;
    Ok(Some(bytes))
}

fn verify_manifest(bytes: &[u8], sig: &[u8], key: &[u8]) -> Result<Manifest> {
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(bytes, sig)
        .map_err(|_| "invalid release signature")?;
    Ok(serde_json::from_slice(bytes)?)
}

fn check() -> Result<Option<Staged>> {
    let Some(platform) = platform() else {
        return Ok(None);
    };
    // Use the same crypto library for TLS and release signature verification.
    #[allow(
        deprecated,
        reason = "the bundled ring TLS provider has no post-quantum suites"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(90)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(provider))
                .build(),
        )
        .build()
        .into();
    let latest = format!("{REPO}/latest/download");
    let Some(bytes) = download(&agent, &format!("{latest}/update.json"), 8192)? else {
        return Ok(None);
    };
    let Some(sig) = download(&agent, &format!("{latest}/update.json.sig"), 64)? else {
        return Ok(None);
    };
    let manifest = verify_manifest(&bytes, &sig, &hex::decode(PUBLIC_KEY.trim())?)?;
    let Some(version) = newer_stable(&manifest.version, env!("CARGO_PKG_VERSION"))? else {
        return Ok(None);
    };
    if failed_version()
        .and_then(|path| fs::read_to_string(path).ok())
        .as_deref()
        == Some(manifest.version.as_str())
    {
        return Ok(None);
    }

    let target = std::env::current_exe()?.canonicalize()?;
    let parent = target
        .parent()
        .ok_or("executable has no parent directory")?;
    let dir = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(parent)?;
    let asset = if cfg!(windows) {
        manifest.windows_x86_64
    } else {
        manifest.linux_x86_64
    };
    if !(1..=MAX_BINARY).contains(&asset.size) {
        return Err("invalid binary size".into());
    }
    let url = format!("{REPO}/download/v{version}/{}", platform.asset);
    let bytes = download(&agent, &url, asset.size)?.ok_or("missing release binary")?;
    verify_asset(&bytes, &asset)?;
    let candidate = dir.path().join(platform.asset);
    let mut file = fs::File::create_new(&candidate)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // New code runs with the invoking user's privileges.
        let mode = fs::metadata(&target)?.permissions().mode() & 0o777;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(mode))?;
    }
    Ok(Some(Staged {
        dir,
        target,
        version,
        platform,
    }))
}

fn newer_stable(candidate: &str, installed: &str) -> Result<Option<Version>> {
    let candidate = Version::parse(candidate)?;
    let installed = Version::parse(installed)?;
    Ok(
        (candidate.pre.is_empty() && candidate.build.is_empty() && candidate > installed)
            .then_some(candidate),
    )
}

fn verify_asset(bytes: &[u8], asset: &Asset) -> Result<()> {
    if bytes.len() != asset.size
        || digest::digest(&digest::SHA256, bytes).as_ref() != hex::decode(&asset.sha256)?
    {
        return Err("release binary does not match signed manifest".into());
    }
    Ok(())
}

pub fn schedule(update: Staged, in_tray: bool) -> Result<()> {
    let dir = update.dir.path();
    let helper = dir.join(update.platform.helper);
    fs::copy(&update.target, &helper)?;
    let mut command = Command::new(helper);
    command
        .arg("--apply-update")
        .arg(&update.target)
        .arg(update.version.to_string())
        .args(in_tray.then_some("--startup"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    // The helper waits for EOF. Keep this end open until the GUI process exits.
    std::mem::forget(child.stdin.take().expect("piped installer stdin"));
    let _ = update.dir.keep();
    Ok(())
}

pub fn run_helper(args: impl Iterator<Item = OsString>) -> Result<()> {
    let mut args = args;
    let target = PathBuf::from(args.next().ok_or("missing update target")?);
    let version = args.next().ok_or("missing update version")?;
    let launch_args: Vec<_> = args.collect();
    let helper = std::env::current_exe()?.canonicalize()?;
    let dir = helper.parent().ok_or("installer has no parent directory")?;
    let platform = platform().ok_or("unsupported update platform")?;
    if dir.parent() != target.parent()
        || !dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
        || helper.file_name().unwrap_or_default() != platform.helper
    {
        return Err("invalid staging directory".into());
    }
    if io::stdin().read(&mut [0])? != 0 {
        return Err("invalid installer signal".into());
    }

    let candidate = dir.join(platform.asset);
    let backup = dir.join("previous");
    let ready = dir.join("ready");
    let install = fs::copy(&target, &backup).and_then(|_| replace(&candidate, &target));
    match install {
        Ok(()) => {
            if let Err(error) = launch_checked(&target, &launch_args, &helper, &ready) {
                crate::log_line(&format!("Update {version:?} rolled back: {error}"));
                replace(&backup, &target)?;
                if let Some(path) = failed_version() {
                    let _ = fs::write(path, version.to_string_lossy().as_bytes());
                }
                launch(&target, &launch_args, &helper, None)?;
            }
        }
        Err(error) => {
            crate::log_line(&format!("Could not install update {version:?}: {error}"));
            launch(&target, &launch_args, &helper, None)?;
        }
    }

    // The relaunched app removes the helper itself once Windows releases it.
    for path in [candidate, backup, ready] {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_file(&helper);
    let _ = fs::remove_dir(dir);
    Ok(())
}

fn replace(source: &Path, target: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fs::rename(source, target) {
            Err(error)
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;

    #[test]
    fn only_a_newer_stable_version_is_installed() {
        assert!(newer_stable("0.1.10", "0.1.9").unwrap().is_some());
        for version in ["0.1.9", "0.1.8", "0.2.0-beta.1", "0.2.0+build"] {
            assert!(newer_stable(version, "0.1.9").unwrap().is_none());
        }
        assert!(newer_stable("latest", "0.1.9").is_err());
    }

    #[test]
    fn signed_manifest_binds_payload_bytes_to_release() {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let key = signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let bytes = b"release binary";
        let asset = serde_json::json!({
            "size": bytes.len(),
            "sha256": hex::encode(digest::digest(&digest::SHA256, bytes)),
        });
        let manifest = serde_json::to_vec(&serde_json::json!({
            "version": "0.1.2",
            "linux_x86_64": asset,
            "windows_x86_64": asset,
        }))
        .unwrap();
        let sig = key.sign(&manifest);
        let public = key.public_key().as_ref();
        let verified = verify_manifest(&manifest, sig.as_ref(), public).unwrap();
        assert!(verify_asset(bytes, &verified.linux_x86_64).is_ok());
        assert!(verify_asset(b"binary release", &verified.linux_x86_64).is_err());
        assert!(verify_asset(b"", &verified.linux_x86_64).is_err());
        let mut modified = manifest;
        modified.push(b' ');
        assert!(verify_manifest(&modified, sig.as_ref(), public).is_err());
    }
}
fn failed_version() -> Option<PathBuf> {
    Some(crate::config_dir()?.join("failed-update"))
}

fn launch(
    target: &Path,
    args: &[OsString],
    helper: &Path,
    ready: Option<&Path>,
) -> io::Result<Child> {
    let mut cmd = Command::new(target);
    cmd.args(args)
        .env("NAKH_FOREGROUND", "1")
        .env(CLEANUP, helper)
        .env_remove(READY)
        .stdin(Stdio::null());
    if let Some(ready) = ready {
        cmd.env(READY, ready);
    }
    cmd.spawn()
}

fn launch_checked(target: &Path, args: &[OsString], helper: &Path, ready: &Path) -> Result<()> {
    let mut child = launch(target, args, helper, Some(ready))?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(format!("updated app exited ({status})").into());
        }
        if ready.is_file() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            return Err("updated app did not become ready".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn signal_ready() {
    if let Some(ready) = std::env::var_os(READY) {
        if let Err(error) = fs::write(ready, b"ready") {
            crate::log_line(&format!("Could not report update ready: {error}"));
        }
    }
    if let Some(helper) = std::env::var_os(CLEANUP).map(PathBuf::from) {
        std::thread::spawn(move || {
            let Some(dir) = helper.parent() else { return };
            for _ in 0..60 {
                if fs::remove_file(&helper).is_ok() || !helper.exists() {
                    let _ = fs::remove_dir(dir);
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }
}
