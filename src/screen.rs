// One short-lived screen session per desktop. Frames are pushed by the
// presenter and kept only as the latest image in memory at the viewer.
use crate::daemon::{ct_eq, header, reply, valid_token};
use crate::screen_capture::{Region, Stream};
use crate::{clean_name, http_req_limited, pct_decode, pct_encode, Ctx, HTTP_PORT};
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{DynamicImage, ImageDecoder, RgbImage};
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tiny_http::Request;

const FRAME_INTERVAL: Duration = Duration::from_millis(125);
const FRAME_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_FRAME: usize = 2 * 1024 * 1024;
const FRAME_WIDTH: u32 = 1920;
const FRAME_HEIGHT: u32 = 1080;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Invited,
    Picking,
    Connecting,
    Live,
    Ended(String),
}

struct State {
    phase: Phase,
    last_frame: Instant,
    frame: Option<RgbImage>,
}

pub struct Session {
    pub sharing: bool,
    pub incoming: bool,
    pub peer: String,
    host: SocketAddr,
    key: Option<String>,
    token: String,
    expires: Instant,
    state: Mutex<State>,
    changed: Condvar,
    decoding: Mutex<()>,
}

impl Session {
    fn new(
        sharing: bool,
        incoming: bool,
        peer: String,
        host: SocketAddr,
        key: Option<String>,
        token: String,
    ) -> Self {
        let phase = if incoming {
            Phase::Invited
        } else if sharing {
            Phase::Picking
        } else {
            Phase::Connecting
        };
        Self {
            sharing,
            incoming,
            peer,
            host,
            key,
            token,
            expires: Instant::now()
                + if !incoming && !sharing {
                    crate::consent::WAIT + Duration::from_secs(10)
                } else {
                    crate::consent::WAIT
                },
            state: Mutex::new(State {
                phase,
                last_frame: Instant::now(),
                frame: None,
            }),
            changed: Condvar::new(),
            decoding: Mutex::new(()),
        }
    }

    pub fn phase(&self) -> Phase {
        self.state.lock().unwrap().phase.clone()
    }

    pub fn address(&self) -> IpAddr {
        self.host.ip()
    }

    pub fn take_frame(&self) -> Option<RgbImage> {
        self.state.lock().unwrap().frame.take()
    }

    fn advance(&self, from: Phase, to: Phase) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.phase != from || Instant::now() >= self.expires {
            return false;
        }
        state.phase = to;
        state.last_frame = Instant::now();
        self.changed.notify_all();
        true
    }

    fn end(&self, message: impl Into<String>) -> bool {
        let mut state = self.state.lock().unwrap();
        if matches!(state.phase, Phase::Ended(_)) {
            return false;
        }
        state.phase = Phase::Ended(message.into());
        state.frame = None;
        self.changed.notify_all();
        true
    }

    pub fn stop(self: &Arc<Self>, message: &str) {
        if self.end(message) {
            let session = self.clone();
            std::thread::spawn(move || {
                let _ = session.call("/screen-stop", "", &[]);
            });
        }
    }

    pub fn tick(self: &Arc<Self>) {
        let state = self.state.lock().unwrap();
        let reason = match state.phase {
            Phase::Live if !self.sharing && state.last_frame.elapsed() >= FRAME_TIMEOUT => {
                "Screen stream disconnected."
            }
            Phase::Invited | Phase::Picking | Phase::Connecting
                if Instant::now() >= self.expires =>
            {
                // Outgoing offers give the viewer their own approval window.
                // The worker enforces it while the invitation is in flight.
                if !self.incoming && self.sharing && state.phase == Phase::Connecting {
                    return;
                }
                "Screen request expired."
            }
            _ => return,
        };
        drop(state);
        self.stop(reason);
    }

    pub fn accept_view(&self) {
        self.advance(Phase::Invited, Phase::Live);
    }

    pub fn choose_region(&self) {
        self.advance(Phase::Invited, Phase::Picking);
    }

    fn call(&self, path: &str, name: &str, frame: &[u8]) -> Result<(), String> {
        let mut headers = vec![("X-Screen-Token", self.token.as_str())];
        if let Some(key) = &self.key {
            headers.push(("X-Key", key));
        }
        if !name.is_empty() {
            headers.push(("X-Requester", name));
        }
        let response =
            http_req_limited(&self.host.to_string(), "POST", path, &headers, frame, 8192)?;
        match response.0 {
            200 => Ok(()),
            404 => Err("Screen sharing is unavailable on the other computer.".into()),
            _ => crate::checked(Ok(response)).map(|_| ()),
        }
    }

    fn request_view(self: &Arc<Self>, name: String) {
        let session = self.clone();
        std::thread::spawn(move || match session.call("/screen-request", &name, &[]) {
            Ok(()) => {
                session.advance(Phase::Connecting, Phase::Live);
            }
            Err(error) => {
                session.end(error);
            }
        });
    }

    pub fn start_sharing(self: &Arc<Self>, mut stream: Stream, crop: Option<(Region, Region)>, name: String) {
        if !self.advance(Phase::Picking, Phase::Connecting) {
            return;
        }
        let session = self.clone();
        std::thread::spawn(move || {
            if let Err(error) = session.share(&mut stream, crop, &name) {
                session.stop(&error);
            }
        });
    }

    fn share(&self, stream: &mut Stream, crop: Option<(Region, Region)>, name: &str) -> Result<(), String> {
        // Let the picker disappear before grabbing the first live frame.
        std::thread::sleep(Duration::from_millis(400));
        if self.phase() != Phase::Connecting {
            return Ok(());
        }
        capture_frame(stream, crop)?;
        if self.phase() != Phase::Connecting {
            return Ok(());
        }
        if !self.incoming {
            self.call("/screen-offer", name, &[])?;
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.phase != Phase::Connecting {
                return Ok(());
            }
            if self.incoming && Instant::now() >= self.expires {
                return Err("Screen request expired.".into());
            }
            state.phase = Phase::Live;
            self.changed.notify_all();
        }

        while self.phase() == Phase::Live {
            let start = Instant::now();
            let image = fit(capture_frame(stream, crop)?, FRAME_WIDTH, FRAME_HEIGHT);
            let mut frame = Vec::new();
            JpegEncoder::new_with_quality(&mut frame, 78)
                .encode_image(&image)
                .map_err(|e| format!("Cannot encode screen frame: {e}"))?;
            if self.phase() != Phase::Live {
                break;
            }
            self.call("/screen-frame", "", &frame)?;
            std::thread::sleep(FRAME_INTERVAL.saturating_sub(start.elapsed()));
        }
        Ok(())
    }

    fn can_receive(&self, state: &State) -> bool {
        !self.sharing
            && ((state.phase == Phase::Live && state.last_frame.elapsed() < FRAME_TIMEOUT)
                || (!self.incoming
                    && state.phase == Phase::Connecting
                    && Instant::now() < self.expires))
    }

    fn store_frame(&self, req: &mut Request) -> (u16, &'static str) {
        let Ok(_decoding) = self.decoding.try_lock() else {
            return (429, "Screen viewer is already decoding a frame.");
        };
        if !self.can_receive(&self.state.lock().unwrap()) {
            return (410, "Screen sharing ended on the other computer.");
        }
        let Some(size) = req.body_length().filter(|n| (1..=MAX_FRAME).contains(n)) else {
            return (413, "Invalid screen frame size.");
        };
        let mut bytes = Vec::with_capacity(size);
        if req.as_reader().read_to_end(&mut bytes).is_err() || bytes.len() != size {
            return (400, "Incomplete screen frame.");
        }
        let Ok(decoder) = JpegDecoder::new(Cursor::new(bytes)) else {
            return (400, "Invalid screen frame.");
        };
        let (width, height) = decoder.dimensions();
        if width == 0 || height == 0 || width > FRAME_WIDTH || height > FRAME_HEIGHT {
            return (413, "Screen frame dimensions are too large.");
        }
        let Ok(image) = DynamicImage::from_decoder(decoder) else {
            return (400, "Cannot decode screen frame.");
        };
        let mut state = self.state.lock().unwrap();
        if !self.can_receive(&state) {
            return (410, "Screen sharing ended on the other computer.");
        }
        state.frame = Some(image.into_rgb8());
        state.last_frame = Instant::now();
        (200, "")
    }

    fn answer(&self, req: Request) {
        let state = self.state.lock().unwrap();
        let (mut state, _) = self
            .changed
            .wait_timeout_while(
                state,
                self.expires.saturating_duration_since(Instant::now()),
                |state| !matches!(state.phase, Phase::Live | Phase::Ended(_)),
            )
            .unwrap();
        let phase = state.phase.clone();
        if !matches!(phase, Phase::Live | Phase::Ended(_)) {
            state.phase = Phase::Ended("Screen request expired.".into());
        }
        drop(state);
        match phase {
            Phase::Live => reply(req, 200, ""),
            Phase::Ended(message) => reply(req, 403, message),
            _ => reply(req, 408, "Screen request expired."),
        }
    }
}

#[derive(Default)]
pub struct Screen(Mutex<Option<Arc<Session>>>);

impl Screen {
    pub fn current(&self) -> Option<Arc<Session>> {
        self.0.lock().unwrap().clone()
    }

    pub fn clear(&self, session: &Arc<Session>) {
        let mut current = self.0.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, session))
        {
            *current = None;
        }
    }

    pub fn stop(&self) {
        let current = self.0.lock().unwrap();
        if let Some(session) = current.as_ref() {
            session.stop("Screen sharing stopped.");
        }
    }

    fn install(&self, ctx: &Ctx, session: Session) -> Result<Arc<Session>, &'static str> {
        let mut current = self.0.lock().unwrap();
        if !ctx.gui_attached.load(Ordering::Relaxed) || ctx.paused.load(Ordering::Relaxed) {
            return Err("Screen sharing requires an online desktop app.");
        }
        if session.key != ctx.key() {
            return Err("The team key changed. Try again.");
        }
        if current
            .as_ref()
            .is_some_and(|s| !matches!(s.phase(), Phase::Ended(_)))
        {
            return Err("This computer already has a screen session.");
        }
        let session = Arc::new(session);
        *current = Some(session.clone());
        Ok(session)
    }

    pub fn begin(&self, ctx: &Ctx, peer_id: &str, sharing: bool) -> Result<(), String> {
        if sharing {
            crate::screen_capture::check_platform()?;
        }
        let peer = ctx.find_peer(peer_id)?;
        let host = peer.host.parse().map_err(|_| "Invalid peer address.")?;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let session = self.install(
            ctx,
            Session::new(sharing, false, peer.name, host, ctx.key(), token),
        )?;
        if !sharing {
            session.request_view(pct_encode(&ctx.name()));
        }
        Ok(())
    }
}

pub fn handle(mut req: Request, ctx: &Ctx, path: &str) {
    let key = ctx.key();
    if key
        .as_ref()
        .is_some_and(|key| !ct_eq(header(&req, "x-key").as_bytes(), key.as_bytes()))
    {
        return reply(req, 401, "unauthorized: team key does not match");
    }
    if !ctx.gui_attached.load(Ordering::Relaxed) || ctx.paused.load(Ordering::Relaxed) {
        return reply(req, 503, "Screen sharing requires an online desktop app.");
    }
    let Some(ip) = req.remote_addr().map(|addr| addr.ip()) else {
        return reply(req, 400, "Unknown peer address.");
    };
    let token = header(&req, "x-screen-token");
    if !valid_token(token.as_bytes()) {
        return reply(req, 400, "Invalid screen session token.");
    }
    if path != "/screen-frame" && req.body_length() != Some(0) {
        return reply(req, 400, "Screen requests only contain metadata.");
    }
    match path {
        "/screen-offer" | "/screen-request" => {
            let sharing = path == "/screen-request";
            if sharing {
                if let Err(error) = crate::screen_capture::check_platform() {
                    return reply(req, 503, error);
                }
            }
            let name = clean_name(&pct_decode(&header(&req, "x-requester")))
                .unwrap_or_else(|_| "Unknown peer".into());
            let session = Session::new(
                sharing,
                true,
                name,
                SocketAddr::new(ip, HTTP_PORT),
                key,
                token,
            );
            let session = match ctx.screen.install(ctx, session) {
                Ok(session) => session,
                Err(error) => return reply(req, 409, error),
            };
            ctx.focus.store(true, Ordering::Relaxed);
            session.answer(req);
        }
        _ => {
            let Some(session) = ctx
                .screen
                .current()
                .filter(|s| s.key == key && matches_peer(s, ip, &token))
            else {
                return reply(req, 410, "Screen sharing ended on the other computer.");
            };
            if path == "/screen-frame" {
                let (code, message) = session.store_frame(&mut req);
                reply(req, code, message);
            } else {
                session.end("Screen sharing ended on the other computer.");
                reply(req, 200, "");
            }
        }
    }
}

fn matches_peer(session: &Session, ip: IpAddr, token: &str) -> bool {
    session.host.ip() == ip && ct_eq(session.token.as_bytes(), token.as_bytes())
}

fn capture_frame(stream: &mut Stream, crop: Option<(Region, Region)>) -> Result<RgbImage, String> {
    let frame = stream.frame()?;
    let Some((source, area)) = crop else {
        return Ok(frame);
    };
    if frame.dimensions() != (source.width, source.height) {
        return Err("The selected source changed size. Select the area again.".into());
    }
    let x = u32::try_from(area.x).map_err(|_| "The selected area is outside the source.")?;
    let y = u32::try_from(area.y).map_err(|_| "The selected area is outside the source.")?;
    if x.saturating_add(area.width) > frame.width() || y.saturating_add(area.height) > frame.height() {
        return Err("The selected area is outside the source.".into());
    }
    Ok(image::imageops::crop_imm(&frame, x, y, area.width, area.height).to_image())
}

pub fn fit(image: RgbImage, width: u32, height: u32) -> RgbImage {
    if image.width() <= width && image.height() <= height {
        return image;
    }
    DynamicImage::ImageRgb8(image)
        .resize(width, height, image::imageops::FilterType::Triangle)
        .into_rgb8()
}
