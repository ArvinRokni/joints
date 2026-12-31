use ashpd::desktop::{
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    PersistMode, Session,
};
use futures_util::StreamExt;
use image::RgbImage;
use std::io::{BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use super::{Region, Stream};

const MAX_PNG_BYTES: usize = 64 * 1024 * 1024;
const PORTAL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct PortalCapture {
    runtime: tokio::runtime::Runtime,
    session: Arc<Session<Screencast>>,
    child: Child,
    frames: Arc<Frames>,
    last_frame: Option<RgbImage>,
    closed: mpsc::Receiver<()>,
}

#[derive(Default)]
struct Frames {
    latest: Mutex<Option<Result<RgbImage, String>>>,
    changed: Condvar,
}

impl PortalCapture {
    pub fn open(window: bool, cancelled: impl Fn() -> bool) -> Result<Stream, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let (portal, session) = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                // Each capture owns its connection and the runtime that drives it.
                let connection = ashpd::zbus::Connection::session().await?;
                let portal = Screencast::with_connection(connection).await?;
                let session = portal.create_session(Default::default()).await?;
                Ok::<_, ashpd::Error>((portal, session))
            })
            .await
            .map_err(|_| "The Wayland screen sharing portal did not respond.".to_string())?
            .map_err(|error| format!("The Wayland screen sharing portal is unavailable: {error}"))
        })?;

        let result = runtime.block_on(async {
            let open = async {
                let source = if window {
                    SourceType::WINDOW
                } else {
                    SourceType::MONITOR
                };
                let available = portal
                    .available_source_types()
                    .await
                    .map_err(|e| e.to_string())?;
                if !available.contains(source) {
                    return Err(if window {
                        "This Wayland desktop does not offer window sharing."
                    } else {
                        "This Wayland desktop does not offer display sharing."
                    }
                    .into());
                }
                let modes = portal
                    .available_cursor_modes()
                    .await
                    .map_err(|e| e.to_string())?;
                let cursor = if modes.contains(CursorMode::EMBEDDED) {
                    CursorMode::EMBEDDED
                } else {
                    CursorMode::HIDDEN
                };
                portal
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_sources(source)
                            .set_multiple(false)
                            .set_cursor_mode(cursor)
                            .set_persist_mode(PersistMode::DoNot),
                    )
                    .await
                    .and_then(|request| request.response())
                    .map_err(|e| e.to_string())?;
                let streams = portal
                    .start(&session, None, Default::default())
                    .await
                    .and_then(|request| request.response())
                    .map_err(|e| format!("Screen selection ended: {e}"))?;
                let [stream] = streams.streams() else {
                    return Err("The portal did not return exactly one capture source.".into());
                };
                let fd = portal
                    .open_pipe_wire_remote(&session, Default::default())
                    .await
                    .map_err(|e| e.to_string())?;
                Ok((fd, stream.pipe_wire_node_id()))
            };
            let mut open = std::pin::pin!(open);
            let deadline = tokio::time::Instant::now() + PORTAL_TIMEOUT;
            loop {
                if cancelled() {
                    break Err("Screen selection cancelled.".into());
                }
                if tokio::time::Instant::now() >= deadline {
                    break Err("Screen selection timed out.".into());
                }
                if let Ok(result) =
                    tokio::time::timeout(Duration::from_millis(150), &mut open).await
                {
                    break result;
                }
            }
        });

        let child = result.and_then(|(fd, node)| {
            // The authorized PipeWire file descriptor is inherited as fd 0.
            // No global PipeWire connection or shell is involved.
            Command::new("gst-launch-1.0")
                .args([
                    "-q",
                    "pipewiresrc",
                    "fd=0",
                    &format!("path={node}"),
                    "do-timestamp=true",
                    "always-copy=true",
                    "!",
                    "videoconvert",
                    "!",
                    "videorate",
                    "drop-only=true",
                    "max-rate=8",
                    "!",
                    "pngenc",
                    "compression-level=1",
                    "!",
                    "fdsink",
                    "fd=1",
                    "sync=false",
                ])
                .stdin(Stdio::from(fd))
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Cannot start the Wayland capture pipeline: {e}"))
        });
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                close(&runtime, &session);
                return Err(error);
            }
        };
        let mut output = BufReader::new(child.stdout.take().expect("piped capture output"));
        let frames = Arc::new(Frames::default());
        let published = frames.clone();
        std::thread::spawn(move || loop {
            let frame = read_png(&mut output).map_err(|e| format!("Wayland capture stopped: {e}"));
            let failed = frame.is_err();
            *published.latest.lock().unwrap() = Some(frame);
            published.changed.notify_one();
            if failed {
                break;
            }
        });
        let (send_closed, closed) = mpsc::channel();
        let session = Arc::new(session);
        let watched_session = session.clone();
        runtime.spawn(async move {
            if let Ok(stream) = watched_session.receive_closed().await {
                let mut stream = std::pin::pin!(stream);
                let _ = stream.next().await;
            }
            let _ = send_closed.send(());
        });
        Ok(Stream::Portal(Box::new(Self {
            runtime,
            session,
            child,
            frames,
            last_frame: None,
            closed,
        })))
    }

    pub fn frame(&mut self) -> Result<RgbImage, String> {
        if self.closed.try_recv().is_ok() {
            return Err("The Wayland screen sharing portal closed the session.".into());
        }
        let mut latest = self.frames.latest.lock().unwrap();
        if self.last_frame.is_none() {
            (latest, _) = self
                .frames
                .changed
                .wait_timeout_while(latest, Duration::from_secs(4), |frame| frame.is_none())
                .unwrap();
        }
        if let Some(frame) = latest.take() {
            self.last_frame = Some(frame?);
        }
        // Some compositors send updates only when the selected content changes.
        // Repeat the last image so the remote viewer can distinguish a static
        // source from a disconnected sender.
        self.last_frame.clone().ok_or_else(|| {
            "Wayland did not supply a frame. Check the screen sharing portal and GStreamer PipeWire and PNG plugins.".into()
        })
    }
}

impl Drop for PortalCapture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        close(&self.runtime, &self.session);
    }
}

fn close(runtime: &tokio::runtime::Runtime, session: &Session<Screencast>) {
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(1), session.close()).await;
    });
}

fn read_png(reader: &mut impl Read) -> Result<RgbImage, Box<dyn std::error::Error>> {
    let mut signature = [0; 8];
    reader.read_exact(&mut signature)?;
    if signature != *b"\x89PNG\r\n\x1a\n" {
        return Err("The capture pipe returned an invalid PNG signature.".into());
    }
    let mut bytes = signature.to_vec();
    loop {
        let mut header = [0; 8];
        reader.read_exact(&mut header)?;
        let length = u32::from_be_bytes(header[..4].try_into()?) as usize;
        let end = bytes
            .len()
            .checked_add(12)
            .and_then(|size| size.checked_add(length))
            .filter(|&size| size <= MAX_PNG_BYTES)
            .ok_or("Wayland capture frame is too large.")?;
        bytes.extend_from_slice(&header);
        let start = bytes.len();
        bytes.resize(end, 0);
        reader.read_exact(&mut bytes[start..])?;
        if &header[4..] == b"IHDR" {
            if length != 13 {
                return Err("The capture pipe returned an invalid PNG header.".into());
            }
            Region {
                x: 0,
                y: 0,
                width: u32::from_be_bytes(bytes[start..start + 4].try_into()?),
                height: u32::from_be_bytes(bytes[start + 4..start + 8].try_into()?),
            }
            .pixel_count()?;
        }
        if &header[4..] == b"IEND" {
            return Ok(
                image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)?.into_rgb8(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_consecutive_capture_frames_without_consuming_the_next_image() {
        let frame = RgbImage::from_pixel(2, 1, image::Rgb([17, 33, 65]));
        let mut encoded = Cursor::new(Vec::new());
        frame
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        frame
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        encoded.set_position(0);
        assert_eq!(read_png(&mut encoded).unwrap(), frame);
        assert_eq!(read_png(&mut encoded).unwrap(), frame);
        assert!(read_png(&mut encoded).is_err());
    }
}
