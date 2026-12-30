use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(60);
const MAX_PENDING: usize = 16;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Kind {
    Clipboard,
    File { name: String, size: usize },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Notice {
    pub id: u64,
    pub from: String,
    pub ip: IpAddr,
    pub kind: Kind,
}

impl Notice {
    pub fn description(&self) -> String {
        let sender = format!("{} ({})", self.from, self.ip);
        match &self.kind {
            Kind::Clipboard => format!("{sender} wants to read your clipboard."),
            Kind::File { name, size } => format!("{sender} wants to send “{name}” ({size} bytes)."),
        }
    }
}

struct Pending {
    notice: Notice,
    expires: Instant,
    decision: mpsc::Sender<bool>,
}

struct FileGrant {
    token: String,
    ip: IpAddr,
    from: String,
    name: String,
    size: usize,
    expires: Instant,
}

#[derive(Default)]
struct State {
    next_id: u64,
    pending: Vec<Pending>,
    files: Vec<FileGrant>,
}

#[derive(Default)]
pub struct Consent(Mutex<State>);

impl Consent {
    pub fn request(
        &self,
        from: String,
        ip: IpAddr,
        kind: Kind,
    ) -> Option<(Notice, mpsc::Receiver<bool>)> {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        if state.pending.len() >= MAX_PENDING {
            return None;
        }
        state.next_id += 1;
        let notice = Notice {
            id: state.next_id,
            from,
            ip,
            kind,
        };
        let (decision, receiver) = mpsc::channel();
        state.pending.push(Pending {
            notice: notice.clone(),
            expires: now + WAIT,
            decision,
        });
        Some((notice, receiver))
    }

    pub fn pending(&self) -> Vec<Notice> {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap()
            .pending
            .iter()
            .filter(|p| p.expires > now)
            .map(|p| p.notice.clone())
            .collect()
    }

    pub fn file_expected(&self) -> bool {
        let now = Instant::now();
        self.0.lock().unwrap().files.iter().any(|file| file.expires > now)
    }

    pub fn decide(&self, id: u64, allow: bool) -> bool {
        let mut state = self.0.lock().unwrap();
        let Some(index) = state.pending.iter().position(|p| p.notice.id == id) else {
            return false;
        };
        let pending = state.pending.remove(index);
        pending.expires > Instant::now() && pending.decision.send(allow).is_ok()
    }

    pub fn allow_file(
        &self,
        ip: IpAddr,
        from: String,
        name: String,
        size: usize,
    ) -> Result<String, String> {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        state.files.retain(|file| file.expires > now);
        if state.files.len() >= MAX_PENDING {
            return Err("too many approved files waiting for upload".into());
        }
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        state.files.push(FileGrant {
            token: token.clone(),
            ip,
            from,
            name,
            size,
            expires: now + WAIT,
        });
        Ok(token)
    }

    pub fn take_file(&self, token: &str, ip: IpAddr, name: &str, size: usize) -> Option<String> {
        let mut state = self.0.lock().unwrap();
        let now = Instant::now();
        state.files.retain(|file| file.expires > now);
        let index = state.files.iter().position(|file| {
            file.token == token && file.ip == ip && file.name == name && file.size == size
        })?;
        Some(state.files.swap_remove(index).from)
    }

    pub fn cancel_all(&self) {
        let mut state = self.0.lock().unwrap();
        state.pending.clear();
        state.files.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_and_cancelled_requests_cannot_be_approved() {
        let consent = Consent::default();
        let ip = "127.0.0.1".parse().unwrap();
        let (expired, response) = consent.request("alice".into(), ip, Kind::Clipboard).unwrap();
        consent.0.lock().unwrap().pending[0].expires = Instant::now();
        assert!(consent.pending().is_empty());
        assert!(!consent.decide(expired.id, true));
        assert!(matches!(response.try_recv(), Err(mpsc::TryRecvError::Disconnected)));

        let (cancelled, response) = consent.request("alice".into(), ip, Kind::Clipboard).unwrap();
        let token = consent
            .allow_file(ip, "alice".into(), "report.txt".into(), 1)
            .unwrap();
        consent.cancel_all();
        assert!(!consent.decide(cancelled.id, true));
        assert!(matches!(response.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        assert!(consent.take_file(&token, ip, "report.txt", 1).is_none());
    }
}
