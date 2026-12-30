// LAN peer discovery over UDP broadcast. Every instance announces
// {id, name} every 2s and drops peers it has not heard from for 6s.

use crate::{Ctx, HTTP_PORT};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const UDP_PORT: u16 = 45678;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(2);
const PEER_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_ANNOUNCE: usize = 512;

#[derive(Serialize, Deserialize)]
struct Announce {
    id: String,
    name: String,
}

pub fn start(ctx: Arc<Ctx>) -> Result<(), String> {
    let rx = UdpSocket::bind(("0.0.0.0", UDP_PORT))
        .map_err(|e| format!("udp port {UDP_PORT}: {e} (is another copypaste running?)"))?;
    let tx = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| e.to_string())?;
    tx.set_broadcast(true).map_err(|e| e.to_string())?;

    let rx_ctx = Arc::clone(&ctx);
    thread::spawn(move || recv_loop(rx, rx_ctx));
    thread::spawn(move || send_loop(tx, ctx));
    Ok(())
}

fn recv_loop(sock: UdpSocket, ctx: Arc<Ctx>) {
    let mut buf = [0u8; MAX_ANNOUNCE];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let Ok(a) = serde_json::from_slice::<Announce>(&buf[..n]) else {
            continue;
        };
        if a.id == ctx.id || a.id.is_empty() || a.name.is_empty() || a.name.len() > 64 {
            continue;
        }
        let host = format!("{}:{}", from.ip(), HTTP_PORT);
        if ctx.add_peer(&a.id, &a.name, &host) {
            crate::outln!("peer online: {} ({}:{})", a.name, from.ip(), HTTP_PORT);
        }
    }
}

fn send_loop(sock: UdpSocket, ctx: Arc<Ctx>) {
    loop {
        // While paused we stay silent so peers drop us after PEER_TIMEOUT.
        if !ctx.paused.load(std::sync::atomic::Ordering::Relaxed) {
            // Rebuilt every round so a name change reaches peers immediately.
            let msg = serde_json::to_vec(&Announce {
                id: ctx.id.clone(),
                name: ctx.name(),
            })
            .unwrap_or_default();
            for ip in broadcast_targets() {
                let _ = sock.send_to(&msg, SocketAddr::from((ip, UDP_PORT)));
            }
        }
        for name in ctx.prune(PEER_TIMEOUT) {
            crate::outln!("peer offline: {name}");
        }
        thread::sleep(ANNOUNCE_EVERY);
    }
}

fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                if v4.ip.is_link_local() {
                    continue;
                }
                let b = broadcast_of(v4.ip, v4.prefixlen);
                if !out.contains(&b) {
                    out.push(b);
                }
            }
        }
    }
    if out.is_empty() {
        out.push(Ipv4Addr::BROADCAST);
    }
    out
}

fn broadcast_of(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let mask: u32 = match prefix {
        0 => 0,
        p if p >= 32 => u32::MAX,
        p => u32::MAX << (32 - p),
    };
    Ipv4Addr::from(u32::from(ip) | !mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_addresses() {
        assert_eq!(
            broadcast_of(Ipv4Addr::new(192, 168, 1, 7), 24),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert_eq!(
            broadcast_of(Ipv4Addr::new(172, 16, 3, 9), 16),
            Ipv4Addr::new(172, 16, 255, 255)
        );
        assert_eq!(
            broadcast_of(Ipv4Addr::new(10, 0, 0, 1), 0),
            Ipv4Addr::BROADCAST
        );
    }
}
