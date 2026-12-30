// HTTP API of the daemon. Local-only endpoints (loopback) are used by the
// CLI and GUI. Peer requests to read a clipboard or transfer a file require approval.

use crate::consent::{self, Kind};
use crate::{http_req, Ctx, FileNotice, InboxView, HTTP_PORT, MAX_FILE};
use serde::Deserialize;
use std::io::Read;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_http::{Method, Request, Response, Server};

const MAX_BODY: usize = MAX_FILE;
const MAX_CLIP: usize = 1024 * 1024;
pub const CLIPBOARD_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

pub struct ClipboardOffer {
    pub id: String,
    pub from: String,
    pub chars: usize,
    pub expires_at: Instant,
    decision: Option<Sender<ClipboardDecision>>,
}

impl ClipboardOffer {
    pub fn awaits_decision(&self) -> bool {
        self.decision.is_some() && Instant::now() < self.expires_at
    }
}

pub enum ClipboardDecision {
    Accept(Sender<Result<String, String>>),
    Decline,
}

impl Ctx {
    pub fn decide_clipboard_offer(
        &self,
        id: &str,
        decision: ClipboardDecision,
    ) -> Result<(), String> {
        let mut pending = self.clipboard_offer.lock().unwrap();
        let Some(offer) = pending
            .as_mut()
            .filter(|offer| offer.id == id && offer.awaits_decision())
        else {
            return Err("This clipboard request has expired.".into());
        };
        offer
            .decision
            .take()
            .unwrap()
            .send(decision)
            .map_err(|_| "This clipboard request has expired.".to_string())
    }

    pub fn cancel_clipboard_offer(&self) {
        let mut pending = self.clipboard_offer.lock().unwrap();
        if let Some(offer) = pending.as_mut() {
            offer.decision.take();
        }
    }
}

/// Binds the HTTP port (fails fast if another instance is running) and serves
/// requests on a background thread.
pub fn start(ctx: Arc<Ctx>) -> Result<(), String> {
    let server = Server::http(("0.0.0.0", HTTP_PORT))
        .map_err(|e| format!("http port {HTTP_PORT}: {e} (is another copypaste running?)"))?;
    // One thread per request: a slow file forward must not block the local
    // /peers and inbox polls of the window.
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let ctx = Arc::clone(&ctx);
            std::thread::spawn(move || handle(req, &ctx));
        }
    });
    Ok(())
}

fn handle(mut req: Request, ctx: &Arc<Ctx>) {
    let is_get = req.method() == &Method::Get;
    let is_post = req.method() == &Method::Post;
    let url = req.url().to_string();
    let local = req.remote_addr().is_some_and(|a| a.ip().is_loopback());

    let _transfer = if is_post && matches!(
        url.as_str(),
        "/push" | "/offer-clipboard" | "/pull" | "/sendfile" | "/decision"
            | "/file-offer" | "/file" | "/clip-request" | "/clipboard-offer" | "/inbox"
            | "/screen-offer" | "/screen-request" | "/screen-frame" | "/screen-stop"
    ) {
        let Ok(guard) = ctx.transfer_gate.try_read() else {
            return reply(req, 503, "copypaste is installing an update");
        };
        if ctx.updating.load(Ordering::Relaxed) {
            return reply(req, 503, "copypaste is installing an update");
        }
        Some(guard)
    } else {
        None
    };

    if is_post {
        match url.as_str() {
            "/screen-offer" | "/screen-request" | "/screen-frame" | "/screen-stop" => {
                return crate::screen::handle(req, ctx, &url);
            }
            _ => {}
        }
    }
    if is_post && url == "/file" {
        return file_post(req, ctx);
    }
    if is_post && matches!(url.as_str(), "/clip-request" | "/file-offer") {
        return approval_request(req, ctx, url == "/file-offer");
    }

    let mut body = Vec::new();
    if is_post {
        if req
            .as_reader()
            .take((MAX_BODY + 1) as u64)
            .read_to_end(&mut body)
            .is_err()
        {
            return reply(req, 400, "cannot read body");
        }
        if body.len() > MAX_BODY {
            return reply(req, 413, "too large (max 32 MiB)");
        }
    }

    if local && is_get && url == "/peers" {
        return reply(
            req,
            200,
            serde_json::to_vec(&ctx.peer_views()).unwrap_or_default(),
        );
    }
    if local && is_post && matches!(url.as_str(), "/push" | "/offer-clipboard") {
        return push(req, ctx, &body, url == "/offer-clipboard");
    }
    if local && is_post && url == "/pull" {
        return pull(req, ctx, &body);
    }
    if local && is_get && url == "/requests" {
        return reply(req, 200, serde_json::to_vec(&ctx.consent.pending()).unwrap_or_default());
    }
    if local && is_post && url == "/decision" {
        let host = header(&req, "host");
        let expected_host = req.remote_addr().map(|addr| addr.ip());
        let host_ip = host.rsplit_once(':').and_then(|(ip, _)| ip.parse().ok());
        if header(&req, "x-copypaste-local") != "1" || host_ip != expected_host {
            return reply(req, 403, "this action requires the local copypaste CLI");
        }
        #[derive(Deserialize)]
        struct Decision {
            id: u64,
            allow: bool,
        }
        let Ok(decision) = serde_json::from_slice::<Decision>(&body) else {
            return reply(req, 400, "bad json");
        };
        if paused(ctx) {
            return reply(req, 409, PAUSED_LOCAL);
        }
        return if ctx.consent.decide(decision.id, decision.allow) {
            reply(req, 200, if decision.allow { "Request approved." } else { "Request declined." })
        } else {
            reply(req, 404, "request expired or already answered");
        };
    }
    if local && is_get && url == "/inbox" {
        let st = ctx.state.lock().unwrap();
        return match &st.inbox {
            Some(v) => reply(req, 200, serde_json::to_vec(v).unwrap_or_default()),
            None => reply(req, 404, "nothing has been sent to you yet"),
        };
    }
    if local && is_post && url == "/focus" {
        if !ctx.gui_attached.load(Ordering::Relaxed) {
            return reply(req, 409, "copypaste is running without a window (serve)");
        }
        ctx.focus.store(true, Ordering::Relaxed);
        return reply(req, 200, "ok");
    }
    if local && is_get && url == "/focus" {
        let pending = ctx.focus.swap(false, Ordering::Relaxed);
        return reply(req, 200, if pending { "1" } else { "0" });
    }
    if local && is_get && url == "/inbox-seq" {
        return reply(req, 200, ctx.inbox_seq.load(Ordering::Relaxed).to_string());
    }
    if local && is_get && url == "/file-notice" {
        let st = ctx.state.lock().unwrap();
        let notice = st.file.clone().unwrap_or(FileNotice {
            seq: 0,
            from: String::new(),
            name: String::new(),
            path: String::new(),
        });
        return reply(req, 200, serde_json::to_vec(&notice).unwrap_or_default());
    }
    if local && is_post && url == "/sendfile" {
        return sendfile(req, ctx, &body);
    }
    if is_post && url == "/inbox" {
        return inbox_post(req, ctx, &body);
    }
    if is_post && url == "/clipboard-offer" {
        return clipboard_offer(req, ctx, &body);
    }
    if is_get && url == "/clip" {
        if !authorized(&req, ctx) {
            return reply(req, 401, "unauthorized: team key does not match");
        }
        if paused(ctx) {
            return reply(req, 503, PAUSED_PEER);
        }
        return reply(req, 403, "clipboard access requires approval; update copypaste on both computers");
    }
    reply(req, 404, "not found");
}

const PAUSED_PEER: &str = "copypaste is turned off on this computer";
const PAUSED_LOCAL: &str = "copypaste is turned off — turn it on first";

fn paused(ctx: &Ctx) -> bool {
    ctx.paused.load(Ordering::Relaxed)
}

fn push(req: Request, ctx: &Arc<Ctx>, body: &[u8], confirm: bool) {
    if paused(ctx) {
        return reply(req, 409, PAUSED_LOCAL);
    }
    #[derive(Deserialize)]
    struct PushReq {
        to: String,
    }
    let Ok(r) = serde_json::from_slice::<PushReq>(body) else {
        return reply(req, 400, "bad json");
    };
    let peer = match ctx.find_peer(&r.to) {
        Ok(p) => p,
        Err(e) => return reply(req, 404, e),
    };
    let text = match (ctx.clip_read)() {
        Ok(t) => t,
        Err(e) => return reply(req, 500, e),
    };
    if text.len() > MAX_CLIP {
        return reply(req, 413, "clipboard too large (max 1 MiB)");
    }
    let name = ctx.name();
    let (path, me) = if confirm {
        ("/clipboard-offer", crate::pct_encode(&name))
    } else {
        ("/inbox", name)
    };
    match forward(ctx, &peer.host, "POST", path, text.as_bytes(), Some(&me), &[]) {
        Ok((200, _)) if confirm => {
            reply(req, 200, format!("{} accepted your clipboard.", peer.name))
        }
        Ok((200, _)) => reply(
            req,
            200,
            format!("sent to {} ({} chars)", peer.name, text.chars().count()),
        ),
        Ok((404, _)) if confirm => reply(
            req,
            502,
            format!(
                "{} needs a version of copypaste that supports clipboard confirmation.",
                peer.name
            ),
        ),
        Ok((403, _)) if confirm => {
            reply(req, 403, format!("{} declined your clipboard.", peer.name))
        }
        Ok((408, _)) if confirm => reply(
            req,
            408,
            format!("{} did not respond to your clipboard request.", peer.name),
        ),
        Ok((code, resp)) => reply(
            req,
            502,
            format!(
                "{} rejected it: {} (HTTP {code})",
                peer.name,
                String::from_utf8_lossy(&resp).trim()
            ),
        ),
        Err(e) => reply(req, 502, format!("could not reach {}: {e}", peer.name)),
    }
}

fn pull(req: Request, ctx: &Arc<Ctx>, body: &[u8]) {
    if paused(ctx) {
        return reply(req, 409, PAUSED_LOCAL);
    }
    #[derive(Deserialize)]
    struct PullReq {
        from: String,
    }
    let Ok(r) = serde_json::from_slice::<PullReq>(body) else {
        return reply(req, 400, "bad json");
    };
    let peer = match ctx.find_peer(&r.from) {
        Ok(p) => p,
        Err(e) => return reply(req, 404, e),
    };
    let sender = crate::pct_encode(&ctx.name());
    let headers = [("X-Requester", sender.as_str())];
    match forward(ctx, &peer.host, "POST", "/clip-request", b"", None, &headers) {
        Ok((200, text)) if !paused(ctx) => reply(req, 200, text),
        Ok((200, _)) => reply(req, 409, PAUSED_LOCAL),
        Ok((404, _)) => reply(req, 502, format!("{} needs a copypaste update to approve clipboard requests", peer.name)),
        Ok((code @ (403 | 408), resp)) => reply(req, code, resp),
        Ok((code, resp)) => reply(
            req,
            502,
            format!(
                "{} could not share its clipboard: {} (HTTP {code})",
                peer.name,
                String::from_utf8_lossy(&resp).trim()
            ),
        ),
        Err(e) => reply(req, 502, format!("could not reach {}: {e}", peer.name)),
    }
}

fn inbox_post(req: Request, ctx: &Arc<Ctx>, body: &[u8]) {
    if !authorized(&req, ctx) {
        return reply(req, 401, "unauthorized: team key does not match");
    }
    if paused(ctx) {
        return reply(req, 503, PAUSED_PEER);
    }
    if body.len() > MAX_CLIP {
        return reply(req, 413, "clipboard too large (max 1 MiB)");
    }
    let from = sender_name(&req);
    let text = String::from_utf8_lossy(body).into_owned();
    let len = text.chars().count();
    ctx.state.lock().unwrap().inbox = Some(InboxView {
        from: from.clone(),
        text,
    });
    ctx.inbox_seq.fetch_add(1, Ordering::Relaxed);
    crate::outln!("received clipboard from {from} ({len} chars)");
    reply(req, 200, "ok");
}

fn clipboard_offer(req: Request, ctx: &Ctx, body: &[u8]) {
    if !authorized(&req, ctx) {
        return reply(req, 401, "unauthorized: team key does not match");
    }
    if body.len() > MAX_CLIP {
        return reply(req, 413, "clipboard too large (max 1 MiB)");
    }
    let from = crate::clean_name(&crate::pct_decode(&header(&req, "x-sender")))
        .unwrap_or_else(|_| "unknown".into());
    let text = String::from_utf8_lossy(body).into_owned();
    let chars = text.chars().count();
    let (decision, response) = mpsc::channel();
    {
        let mut pending = ctx.clipboard_offer.lock().unwrap();
        if paused(ctx) {
            return reply(req, 503, PAUSED_PEER);
        }
        if !ctx.gui_attached.load(Ordering::Relaxed) {
            return reply(
                req,
                409,
                "open copypaste on the receiving computer to accept clipboard requests",
            );
        }
        if pending.is_some() {
            return reply(req, 409, "another clipboard request is awaiting a decision");
        }
        *pending = Some(ClipboardOffer {
            id: crate::random_id(),
            from: from.clone(),
            chars,
            expires_at: Instant::now() + CLIPBOARD_CONFIRM_TIMEOUT,
            decision: Some(decision),
        });
    }

    let (code, message) = match response.recv_timeout(CLIPBOARD_CONFIRM_TIMEOUT) {
        Ok(ClipboardDecision::Accept(result)) => {
            let copied = if paused(ctx) || !authorized(&req, ctx) {
                Err("sharing settings changed".into())
            } else {
                (ctx.clip_write)(&text).map(|()| {
                    let message = format!("Copied clipboard from {from} ({chars} chars).");
                    ctx.state.lock().unwrap().inbox = Some(InboxView { from, text });
                    message
                })
            };
            let _ = result.send(copied.clone());
            match copied {
                Ok(_) => (200, "accepted".into()),
                Err(e) => (500, e),
            }
        }
        Ok(ClipboardDecision::Decline) => (403, "clipboard request declined".into()),
        Err(mpsc::RecvTimeoutError::Disconnected) => (409, "clipboard request cancelled".into()),
        Err(mpsc::RecvTimeoutError::Timeout) => (408, "clipboard request expired".into()),
    };
    ctx.clipboard_offer.lock().unwrap().take();
    reply(req, code, message);
}

fn forward(
    ctx: &Ctx,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    sender: Option<&str>,
    extra: &[(&str, &str)],
) -> Result<(u16, Vec<u8>), String> {
    let key = ctx.key();
    let mut headers = Vec::new();
    if let Some(k) = &key {
        headers.push(("X-Key", k.as_str()));
    }
    if let Some(s) = sender {
        headers.push(("X-Sender", s));
    }
    headers.extend_from_slice(extra);
    http_req(host, method, path, &headers, body)
}

/// Local: read a file's bytes from the body and forward them to the peer.
fn sendfile(req: Request, ctx: &Arc<Ctx>, body: &[u8]) {
    if paused(ctx) {
        return reply(req, 409, PAUSED_LOCAL);
    }
    let to = crate::pct_decode(&header(&req, "x-to"));
    let filename = safe_filename(&crate::pct_decode(&header(&req, "x-filename")));
    let peer = match ctx.find_peer(&to) {
        Ok(p) => p,
        Err(e) => return reply(req, 404, e),
    };
    let me = crate::pct_encode(&ctx.name());
    let enc_name = crate::pct_encode(&filename);
    let size = body.len().to_string();
    let offer = [
        ("X-Requester", me.as_str()),
        ("X-Filename", enc_name.as_str()),
        ("X-File-Size", size.as_str()),
    ];
    let token = match forward(ctx, &peer.host, "POST", "/file-offer", b"", None, &offer) {
        Ok((200, token)) if valid_token(&token) => String::from_utf8(token).unwrap(),
        Ok((404, _)) => return reply(req, 502, format!("{} needs a copypaste update to approve file requests", peer.name)),
        Ok((code @ (403 | 408), resp)) => return reply(req, code, resp),
        Ok((code, resp)) => return reply(req, 502, format!(
            "{} could not approve the file: {} (HTTP {code})", peer.name, String::from_utf8_lossy(&resp).trim()
        )),
        Err(e) => return reply(req, 502, format!("could not reach {}: {e}", peer.name)),
    };
    if paused(ctx) {
        return reply(req, 409, PAUSED_LOCAL);
    }
    let extra = [("X-Filename", enc_name.as_str()), ("X-Approval", token.as_str())];
    match forward(ctx, &peer.host, "POST", "/file", body, None, &extra) {
        Ok((200, saved)) => reply(
            req,
            200,
            format!(
                "sent {filename} to {} ({} bytes) — saved as {}",
                peer.name,
                body.len(),
                String::from_utf8_lossy(&saved).trim()
            ),
        ),
        Ok((code, resp)) => reply(
            req,
            502,
            format!(
                "{} rejected it: {} (HTTP {code})",
                peer.name,
                String::from_utf8_lossy(&resp).trim()
            ),
        ),
        Err(e) => reply(req, 502, format!("could not reach {}: {e}", peer.name)),
    }
}

fn approval_request(req: Request, ctx: &Ctx, is_file: bool) {
    if !authorized(&req, ctx) {
        return reply(req, 401, "unauthorized: team key does not match");
    }
    if paused(ctx) {
        return reply(req, 503, PAUSED_PEER);
    }
    if req.body_length() != Some(0) {
        return reply(req, 400, "approval requests only contain metadata");
    }
    let Some(ip) = req.remote_addr().map(|addr| addr.ip()) else {
        return reply(req, 400, "unknown sender address");
    };
    let from = crate::clean_name(&crate::pct_decode(&header(&req, "x-requester")))
        .unwrap_or_else(|_| "unknown".into());
    let kind = if is_file {
        let Ok(size) = header(&req, "x-file-size").parse::<usize>() else {
            return reply(req, 400, "invalid file size");
        };
        if size > MAX_FILE {
            return reply(req, 413, "file too large (max 32 MiB)");
        }
        let name = safe_filename(&crate::pct_decode(&header(&req, "x-filename")));
        Kind::File { name, size }
    } else {
        Kind::Clipboard
    };
    let Some((notice, decision)) = ctx.consent.request(from, ip, kind) else {
        return reply(req, 429, "too many requests waiting for approval");
    };
    if ctx.gui_attached.load(Ordering::Relaxed) {
        ctx.focus.store(true, Ordering::Relaxed);
    } else {
        crate::outln!("Request {}: {} Run copypaste allow {} or copypaste deny {}.",
            notice.id, notice.description(), notice.id, notice.id);
    }
    match decision.recv_timeout(consent::WAIT) {
        Ok(true) => {}
        Ok(false) => return reply(req, 403, if is_file { "file request declined" } else { "clipboard request declined" }),
        Err(mpsc::RecvTimeoutError::Disconnected) => return reply(req, 409, "request cancelled"),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            ctx.consent.decide(notice.id, false);
            return reply(req, 408, "request expired without approval");
        }
    }
    if paused(ctx) || !authorized(&req, ctx) {
        return reply(req, 409, "sharing settings changed");
    }
    match notice.kind {
        Kind::Clipboard => match (ctx.clip_read)() {
            Ok(text) if text.len() <= MAX_CLIP => reply(req, 200, text),
            Ok(_) => reply(req, 413, "clipboard too large (max 1 MiB)"),
            Err(e) => reply(req, 500, e),
        },
        Kind::File { name, size } => match ctx.consent.allow_file(ip, notice.from, name, size) {
            Ok(token) => reply(req, 200, token),
            Err(e) => reply(req, 503, e),
        },
    }
}

pub(crate) fn valid_token(bytes: &[u8]) -> bool {
    bytes.len() == 32 && bytes.iter().all(u8::is_ascii_hexdigit)
}

/// Peer-facing: save an approved upload into Downloads/copypaste.
fn file_post(mut req: Request, ctx: &Arc<Ctx>) {
    if !authorized(&req, ctx) {
        return reply(req, 401, "unauthorized: team key does not match");
    }
    if paused(ctx) {
        return reply(req, 503, PAUSED_PEER);
    }
    let raw = crate::pct_decode(&header(&req, "x-filename"));
    let name = safe_filename(&raw);
    let token = header(&req, "x-approval");
    let Some(size) = req.body_length().filter(|&size| size <= MAX_FILE) else {
        return reply(req, 413, "invalid file size (max 32 MiB)");
    };
    let from = req.remote_addr().and_then(|addr| ctx.consent.take_file(&token, addr.ip(), &name, size));
    let Some(from) = from else {
        return reply(req, 403, "file upload requires approval");
    };
    let mut body = Vec::new();
    if req.as_reader().read_to_end(&mut body).is_err() || body.len() != size {
        return reply(req, 400, "incomplete file upload");
    }
    if paused(ctx) || !authorized(&req, ctx) {
        return reply(req, 409, "sharing settings changed");
    }
    let saved = match (ctx.save_file)(&name, &body) {
        Ok(p) => p,
        Err(e) => return reply(req, 500, e),
    };
    let path = saved.display().to_string();
    {
        let mut state = ctx.state.lock().unwrap();
        let seq = ctx.file_seq.fetch_add(1, Ordering::Relaxed) + 1;
        state.file = Some(FileNotice {
            seq,
            from: from.clone(),
            name: name.clone(),
            path: path.clone(),
        });
    }
    crate::outln!(
        "received file {name} from {from} ({} bytes) -> {path}",
        body.len()
    );
    reply(req, 200, path);
}

/// Keeps only the final path component and drops control characters, so a
/// hostile sender cannot escape the downloads folder.
fn safe_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base.chars()
        .filter(|c| !c.is_control())
        .map(|c| if matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .take(200)
        .collect();
    let trimmed = clean.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "file".into()
    } else {
        let stem = trimmed.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered_device = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
        if numbered_device || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
            format!("_{trimmed}")
        } else {
            trimmed.to_string()
        }
    }
}

pub(crate) fn header(req: &Request, name: &str) -> String {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().trim().to_string())
        .unwrap_or_default()
}

fn authorized(req: &Request, ctx: &Ctx) -> bool {
    match ctx.key() {
        None => true,
        Some(key) => ct_eq(header(req, "x-key").as_bytes(), key.as_bytes()),
    }
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn sender_name(req: &Request) -> String {
    let clean: String = header(req, "x-sender")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if clean.is_empty() {
        "unknown".into()
    } else {
        clean
    }
}

pub(crate) fn reply(req: Request, code: u16, body: impl Into<Vec<u8>>) {
    let _ = req.respond(Response::from_data(body).with_status_code(code));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::State;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::thread;

    fn test_ctx(name: &str, clip: &str, key: Option<&str>) -> Arc<Ctx> {
        let clip = clip.to_string();
        let dir = std::env::temp_dir().join(format!("copypaste-test-{name}-{}", std::process::id()));
        Arc::new(Ctx {
            name: Mutex::new(name.to_string()),
            id: format!("{name}-id"),
            key: Mutex::new(key.map(|k| k.to_string())),
            state: Mutex::new(State {
                peers: HashMap::new(),
                inbox: None,
                file: None,
            }),
            inbox_seq: std::sync::atomic::AtomicU64::new(0),
            file_seq: std::sync::atomic::AtomicU64::new(0),
            paused: std::sync::atomic::AtomicBool::new(false),
            focus: std::sync::atomic::AtomicBool::new(false),
            gui_attached: std::sync::atomic::AtomicBool::new(false),
            updating: std::sync::atomic::AtomicBool::new(false),
            transfer_gate: std::sync::RwLock::new(()),
            clipboard_offer: Mutex::new(None),
            consent: crate::consent::Consent::default(),
            screen: crate::screen::Screen::default(),
            clip_write: Box::new(|_| panic!("unexpected clipboard write")),
            clip_read: Box::new(move || Ok(clip.clone())),
            save_file: Box::new(move |fname, bytes| {
                std::fs::create_dir_all(&dir).unwrap();
                let p = dir.join(fname);
                std::fs::write(&p, bytes).unwrap();
                Ok(p)
            }),
        })
    }

    fn start(ctx: Arc<Ctx>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        thread::spawn(move || {
            for req in server.incoming_requests() {
                let ctx = ctx.clone();
                thread::spawn(move || handle(req, &ctx));
            }
        });
        format!("{}:{}", addr.ip(), addr.port())
    }

    fn pending_request(host: &str) -> consent::Notice {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (code, body) = http_req(host, "GET", "/requests", &[], b"").unwrap();
            assert_eq!(code, 200);
            let pending: Vec<consent::Notice> = serde_json::from_slice(&body).unwrap();
            if let Some(request) = pending.into_iter().next() {
                return request;
            }
            assert!(Instant::now() < deadline, "approval request did not arrive");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn decide(host: &str, id: u64, allow: bool) -> u16 {
        let body = serde_json::json!({ "id": id, "allow": allow }).to_string();
        http_req(host, "POST", "/decision", &[("X-Copypaste-Local", "1")], body.as_bytes()).unwrap().0
    }

    #[test]
    fn screen_frames_require_approval_and_stop_with_the_session() {
        let viewer = test_ctx("viewer", "", Some("team-key"));
        let host = start(viewer.clone());
        let token = "0123456789abcdef0123456789abcdef";
        let headers = [("X-Screen-Token", token), ("X-Key", "team-key")];
        let frame = image::RgbImage::from_pixel(16, 8, image::Rgb([240, 40, 20]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut bytes).encode_image(&frame).unwrap();
        let send = |headers: &[(&str, &str)]| {
            http_req(&host, "POST", "/screen-frame", headers, &bytes).unwrap().0
        };
        assert_eq!(http_req(&host, "POST", "/screen-offer", &headers, b"").unwrap().0, 503);
        viewer.gui_attached.store(true, Ordering::Relaxed);

        let offer_host = host.clone();
        let offer = thread::spawn(move || {
            http_req(&offer_host, "POST", "/screen-offer", &headers, b"").unwrap().0
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let session = loop {
            if let Some(session) = viewer.screen.current() {
                break session;
            }
            assert!(Instant::now() < deadline, "screen offer did not arrive");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(send(&headers), 410);
        assert!(session.take_frame().is_none());
        session.accept_view();
        assert_eq!(offer.join().unwrap(), 200);
        assert_eq!(send(&[("X-Screen-Token", token)]), 401);
        assert_eq!(send(&[("X-Screen-Token", "f".repeat(32).as_str()), headers[1]]), 410);
        assert_eq!(send(&headers), 200);
        assert_eq!(session.take_frame().unwrap().dimensions(), (16, 8));

        assert_eq!(http_req(&host, "POST", "/screen-stop", &headers, b"").unwrap().0, 200);
        assert_eq!(send(&headers), 410);
        assert!(session.take_frame().is_none());
    }

    #[test]
    fn push_pull_and_key_check() {
        let mut bob = test_ctx("bob", "beta text", Some("team-key"));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = reads.clone();
        Arc::get_mut(&mut bob).unwrap().clip_read = Box::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
            Ok("beta text".into())
        });
        let host_b = start(bob.clone());
        let alice = test_ctx("alice", "alpha text", Some("team-key"));
        let host_a = start(alice.clone());
        alice.add_peer(&bob.id, "bob", &host_b);

        let (code, body) =
            http_req(&host_a, "POST", "/push", &[], br#"{"to":"bob"}"#).unwrap();
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));

        let (code, body) = http_req(&host_b, "GET", "/inbox", &[], b"").unwrap();
        assert_eq!(code, 200);
        let inbox: InboxView = serde_json::from_slice(&body).unwrap();
        assert_eq!(inbox.from, "alice");
        assert_eq!(inbox.text, "alpha text");

        let pull = || {
            let host = host_a.clone();
            thread::spawn(move || http_req(&host, "POST", "/pull", &[], br#"{"from":"bob"}"#).unwrap())
        };
        let denied = pull();
        let request = pending_request(&host_b);
        assert_eq!(request.kind, Kind::Clipboard);
        assert_eq!(request.from, "alice");
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert_eq!(decide(&host_b, request.id, false), 200);
        assert_eq!(denied.join().unwrap().0, 403);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        let approved = pull();
        let request = pending_request(&host_b);
        let body = serde_json::json!({ "id": request.id, "allow": true }).to_string();
        assert_eq!(http_req(&host_b, "POST", "/decision", &[], body.as_bytes()).unwrap().0, 403);
        assert_eq!(decide(&host_b, request.id, true), 200);
        assert_eq!(approved.join().unwrap(), (200, b"beta text".to_vec()));
        assert_eq!(decide(&host_b, request.id, true), 404);

        // wrong team key is rejected by the peer-facing endpoints
        let (code, _) = http_req(&host_b, "GET", "/clip", &[], b"").unwrap();
        assert_eq!(code, 401);
        let (code, _) = http_req(&host_b, "POST", "/inbox", &[], b"intrusion").unwrap();
        assert_eq!(code, 401);
        let (code, _) =
            http_req(&host_b, "GET", "/clip", &[("X-Key", "team-key")], b"").unwrap();
        assert_eq!(code, 403);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        let eve = test_ctx("eve", "x", Some("wrong-key"));
        let host_e = start(eve.clone());
        eve.add_peer(&bob.id, "bob", &host_b);
        let (code, _) = http_req(&host_e, "POST", "/push", &[], br#"{"to":"bob"}"#).unwrap();
        assert_eq!(code, 502);

        // renamed sender shows up under the new name
        alice.set_name("alice2");
        let (code, _) = http_req(&host_a, "POST", "/push", &[], br#"{"to":"bob"}"#).unwrap();
        assert_eq!(code, 200);
        let (_, body) = http_req(&host_b, "GET", "/inbox", &[], b"").unwrap();
        let inbox: InboxView = serde_json::from_slice(&body).unwrap();
        assert_eq!(inbox.from, "alice2");
    }

    #[test]
    fn desktop_clipboard_send_waits_for_recipient() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut bob = test_ctx("bob", "beta", Some("team-key"));
        let observed = writes.clone();
        Arc::get_mut(&mut bob).unwrap().clip_write = Box::new(move |text| {
            observed.lock().unwrap().push(text.to_string());
            Ok(())
        });
        bob.gui_attached.store(true, Ordering::Relaxed);
        let host_b = start(bob.clone());
        let alice = test_ctx("alice", "alpha", Some("team-key"));
        alice.add_peer(&bob.id, "bob", &host_b);
        let host_a = start(alice);
        let send = || {
            let host = host_a.clone();
            thread::spawn(move || {
                http_req(&host, "POST", "/offer-clipboard", &[], br#"{"to":"bob"}"#).unwrap()
            })
        };
        let await_offer = || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(offer) = bob.clipboard_offer.lock().unwrap().as_ref() {
                    assert_eq!(offer.from, "alice");
                    assert_eq!(offer.chars, 5);
                    return offer.id.clone();
                }
                assert!(Instant::now() < deadline, "clipboard offer did not arrive");
                thread::sleep(Duration::from_millis(5));
            }
        };

        let first = send();
        let first_id = await_offer();
        assert!(writes.lock().unwrap().is_empty());
        assert!(bob.state.lock().unwrap().inbox.is_none());
        bob.decide_clipboard_offer(&first_id, ClipboardDecision::Decline).unwrap();
        assert_eq!(first.join().unwrap().0, 403);
        assert!(writes.lock().unwrap().is_empty());
        assert!(bob.state.lock().unwrap().inbox.is_none());

        let second = send();
        let second_id = await_offer();
        assert!(bob.decide_clipboard_offer(&first_id, ClipboardDecision::Decline).is_err());
        let (result, response) = mpsc::channel();
        bob.decide_clipboard_offer(&second_id, ClipboardDecision::Accept(result)).unwrap();
        assert_eq!(second.join().unwrap().0, 200);
        assert!(response.recv().unwrap().is_ok());
        assert_eq!(*writes.lock().unwrap(), ["alpha"]);
        assert_eq!(bob.state.lock().unwrap().inbox.as_ref().unwrap().text, "alpha");

        let third = send();
        await_offer();
        bob.cancel_clipboard_offer();
        assert_eq!(third.join().unwrap().0, 502);
        assert_eq!(*writes.lock().unwrap(), ["alpha"]);
    }

    #[test]
    fn desktop_clipboard_send_requires_confirmation_support() {
        let legacy = Server::http("127.0.0.1:0").unwrap();
        let legacy_host = legacy.server_addr().to_ip().unwrap().to_string();
        let received = thread::spawn(move || {
            let first = legacy.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            let mut paths = vec![first.url().to_string()];
            reply(first, 404, "not found");
            while let Some(req) = legacy.recv_timeout(Duration::from_millis(300)).unwrap() {
                paths.push(req.url().to_string());
                reply(req, 404, "not found");
            }
            paths
        });
        let alice = test_ctx("alice", "alpha", None);
        alice.add_peer("legacy-id", "legacy", &legacy_host);
        let host = start(alice);
        let (code, body) =
            http_req(&host, "POST", "/offer-clipboard", &[], br#"{"to":"legacy"}"#).unwrap();
        assert_eq!(code, 502);
        assert!(String::from_utf8_lossy(&body).contains("supports clipboard confirmation"));
        assert_eq!(received.join().unwrap(), ["/clipboard-offer"]);
    }

    #[test]
    fn focus_needs_window_and_inbox_counts_new_clip() {
        let alice = test_ctx("alice", "a", None);
        let host = start(alice.clone());
        let (code, _) = http_req(&host, "POST", "/focus", &[], b"").unwrap();
        assert_eq!(code, 409);
        alice.gui_attached.store(true, Ordering::Relaxed);
        let (code, _) = http_req(&host, "POST", "/focus", &[], b"").unwrap();
        assert_eq!(code, 200);
        let (_, b) = http_req(&host, "GET", "/focus", &[], b"").unwrap();
        assert_eq!(b, b"1");
        let (_, b) = http_req(&host, "GET", "/focus", &[], b"").unwrap();
        assert_eq!(b, b"0");
        let (_, b) = http_req(&host, "GET", "/inbox-seq", &[], b"").unwrap();
        assert_eq!(b, b"0");
        http_req(&host, "POST", "/inbox", &[("X-Sender", "bob")], b"hi").unwrap();
        let (_, b) = http_req(&host, "GET", "/inbox-seq", &[], b"").unwrap();
        assert_eq!(b, b"1");
    }

    #[test]
    fn unknown_peer_is_reported() {
        let alice = test_ctx("alice", "a", None);
        let host = start(alice.clone());
        let (code, body) =
            http_req(&host, "POST", "/push", &[], br#"{"to":"nobody"}"#).unwrap();
        assert_eq!(code, 404);
        assert!(String::from_utf8_lossy(&body).contains("no peer named"));
    }

    #[test]
    fn sendfile_saves_on_peer_and_notifies() {
        let bob = test_ctx("bob", "b", Some("team-key"));
        let host_b = start(bob.clone());
        let alice = test_ctx("alice", "a", Some("team-key"));
        let host_a = start(alice.clone());
        alice.add_peer(&bob.id, "bob", &host_b);

        // wrong key is rejected by the peer-facing endpoint
        let (code, _) = http_req(
            &host_b,
            "POST",
            "/file",
            &[("X-Filename", "x.txt")],
            b"x",
        )
        .unwrap();
        assert_eq!(code, 401);

        let fname = crate::pct_encode("report final.txt");
        let send = || {
            let host = host_a.clone();
            let fname = fname.clone();
            thread::spawn(move || http_req(
                &host, "POST", "/sendfile", &[("X-To", "bob"), ("X-Filename", &fname)], b"file bytes",
            ).unwrap())
        };
        let denied = send();
        let request = pending_request(&host_b);
        assert_eq!(request.kind, Kind::File { name: "report final.txt".into(), size: 10 });
        assert_eq!(request.from, "alice");
        assert!(bob.state.lock().unwrap().file.is_none());
        let upload = [("X-Key", "team-key"), ("X-Filename", fname.as_str())];
        assert_eq!(http_req(&host_b, "POST", "/file", &upload, b"file bytes").unwrap().0, 403);
        assert_eq!(decide(&host_b, request.id, false), 200);
        assert_eq!(denied.join().unwrap().0, 403);
        assert!(bob.state.lock().unwrap().file.is_none());
        let approved = send();
        let request = pending_request(&host_b);
        assert_eq!(decide(&host_b, request.id, true), 200);
        let (code, body) = approved.join().unwrap();
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
        assert!(String::from_utf8_lossy(&body).contains("report final.txt"));

        let (_, body) = http_req(&host_b, "GET", "/file-notice", &[], b"").unwrap();
        let n: FileNotice = serde_json::from_slice(&body).unwrap();
        assert_eq!(n.seq, 1);
        assert_eq!(n.from, "alice");
        assert_eq!(n.name, "report final.txt");
        assert_eq!(std::fs::read(&n.path).unwrap(), b"file bytes");
        let grant = bob.consent.allow_file("127.0.0.1".parse().unwrap(), "alice".into(), "once.txt".into(), 1).unwrap();
        let upload = [("X-Key", "team-key"), ("X-Filename", "once.txt"), ("X-Approval", grant.as_str())];
        assert_eq!(http_req(&host_b, "POST", "/file", &upload, b"xx").unwrap().0, 403);
        assert_eq!(http_req(&host_b, "POST", "/file", &upload, b"x").unwrap().0, 200);
        assert_eq!(http_req(&host_b, "POST", "/file", &upload, b"x").unwrap().0, 403);

        // path traversal is stripped
        assert_eq!(safe_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_filename("..\\..\\win.ini"), "win.ini");
        assert_eq!(safe_filename(".."), "file");
        assert_eq!(safe_filename("CON.txt"), "_CON.txt");
    }

    #[test]
    fn pause_blocks_send_and_receive() {
        let bob = test_ctx("bob", "beta", None);
        let host_b = start(bob.clone());
        let alice = test_ctx("alice", "alpha", None);
        let host_a = start(alice.clone());
        alice.add_peer(&bob.id, "bob", &host_b);
        bob.add_peer(&alice.id, "alice", &host_a);

        bob.paused.store(true, Ordering::Relaxed);
        let (code, body) =
            http_req(&host_a, "POST", "/push", &[], br#"{"to":"bob"}"#).unwrap();
        assert_eq!(code, 502);
        assert!(String::from_utf8_lossy(&body).contains("turned off"));
        let (code, _) = http_req(&host_b, "GET", "/clip", &[], b"").unwrap();
        assert_eq!(code, 503);
        let (code, _) = http_req(&host_b, "POST", "/inbox", &[], b"hi").unwrap();
        assert_eq!(code, 503);
        let (code, _) = http_req(
            &host_b,
            "POST",
            "/file",
            &[("X-Filename", "a.txt")],
            b"x",
        )
        .unwrap();
        assert_eq!(code, 503);
        // the paused side cannot send either
        let (code, body) =
            http_req(&host_b, "POST", "/push", &[], br#"{"to":"alice"}"#).unwrap();
        assert_eq!(code, 409);
        assert!(String::from_utf8_lossy(&body).contains("turned off"));

        bob.paused.store(false, Ordering::Relaxed);
        let (code, _) =
            http_req(&host_a, "POST", "/push", &[], br#"{"to":"bob"}"#).unwrap();
        assert_eq!(code, 200);
    }

    #[test]
    fn ambiguous_name_asks_for_id() {
        let alice = test_ctx("alice", "a", None);
        alice.add_peer("id-1", "sara", "10.0.0.2:45679");
        alice.add_peer("id-2", "Sara", "10.0.0.3:45679");
        assert!(alice.find_peer("sara").unwrap_err().contains("multiple"));
        assert_eq!(alice.find_peer("id-2").unwrap().host, "10.0.0.3:45679");
    }
}
