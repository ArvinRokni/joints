// Windows tray through Shell_NotifyIcon (tray-icon crate) + native menu (muda).

use crate::{Action, PeerView};
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use std::sync::{Arc, Mutex};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub struct Tray {
    icon: TrayIcon,
    sig: String,
    peers: Vec<PeerView>,
    paused: bool,
    screen_active: bool,
}

fn peer_sig(peers: &[PeerView]) -> String {
    peers
        .iter()
        .map(|p| format!("{}|{}|{}", p.id, p.name, p.host))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Tray {
    pub fn new(_queue: Arc<Mutex<Vec<Action>>>) -> Result<Self, String> {
        let icon = TrayIconBuilder::new()
            .with_id("copypaste")
            .with_tooltip("copypaste")
            .with_icon(icon_image()?)
            .with_menu(Box::new(build_menu(&[], false, false)))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| format!("tray: {e}"))?;
        Ok(Tray {
            icon,
            sig: String::new(),
            peers: Vec::new(),
            paused: false,
            screen_active: false,
        })
    }

    pub fn set_peers(&mut self, peers: &[PeerView]) {
        let sig = peer_sig(peers);
        if sig == self.sig {
            return;
        }
        self.sig = sig;
        self.peers = peers.to_vec();
        self.update_menu();
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        self.update_menu();
    }

    pub fn set_screen_active(&mut self, active: bool) {
        if self.screen_active != active {
            self.screen_active = active;
            self.update_menu();
        }
    }

    fn update_menu(&self) {
        self.icon.set_menu(Some(Box::new(build_menu(
            &self.peers,
            self.paused,
            self.screen_active,
        ))));
    }

    pub fn poll(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            let id: &str = e.id().as_ref();
            match id {
                "show" => out.push(Action::Show),
                "pause" => out.push(Action::SetPaused(!self.paused)),
                "stop-screen" => out.push(Action::StopScreen),
                "paste" => out.push(Action::PasteInbox),
                "quit" => out.push(Action::Quit),
                _ => {
                    if let Some(peer) = id.strip_prefix("send:") {
                        out.push(Action::Send(peer.to_string()));
                    } else if let Some(peer) = id.strip_prefix("pull:") {
                        out.push(Action::Pull(peer.to_string()));
                    }
                }
            }
        }
        while let Ok(e) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                out.push(Action::Show);
            }
        }
        out
    }
}

fn build_menu(peers: &[PeerView], paused: bool, screen_active: bool) -> Menu {
    let menu = Menu::new();
    let _ = menu.append(&MenuItem::with_id("show", "Open copypaste", true, None));
    let _ = menu.append(&MenuItem::with_id(
        "pause",
        if paused { "Turn on" } else { "Turn off" },
        true,
        None,
    ));
    if screen_active {
        let _ = menu.append(&MenuItem::with_id("stop-screen", "Stop screen sharing", true, None));
    }
    let _ = menu.append(&PredefinedMenuItem::separator());

    let send = Submenu::new("Send clipboard to", true);
    let pull = Submenu::new("Request clipboard from", true);
    if peers.is_empty() {
        let _ = send.append(&MenuItem::new("No one online", false, None));
        let _ = pull.append(&MenuItem::new("No one online", false, None));
    }
    for p in peers {
        let _ = send.append(&MenuItem::with_id(
            format!("send:{}", p.id),
            &p.name,
            true,
            None,
        ));
        let _ = pull.append(&MenuItem::with_id(
            format!("pull:{}", p.id),
            &p.name,
            true,
            None,
        ));
    }
    let _ = menu.append(&send);
    let _ = menu.append(&pull);

    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id(
        "paste",
        "Paste last received",
        true,
        None,
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&MenuItem::with_id("quit", "Quit", true, None));
    menu
}

// Simple 32x32 "two overlapping sheets" tray icon drawn in code, no asset file.
fn icon_image() -> Result<tray_icon::Icon, String> {
    const S: usize = 32;
    let bg: [u8; 4] = [36, 150, 140, 255];
    let fg: [u8; 4] = [255, 255, 255, 255];
    let mut rgba = vec![0u8; S * S * 4];
    {
        let mut put = |x: usize, y: usize, c: [u8; 4]| {
            let i = (y * S + x) * 4;
            rgba[i..i + 4].copy_from_slice(&c);
        };
        for y in 0..S {
            for x in 0..S {
                let dx = x as f32 - 15.5;
                let dy = y as f32 - 15.5;
                if dx * dx + dy * dy <= 15.0 * 15.0 {
                    put(x, y, bg);
                }
            }
        }
        for y in 6..18 {
            for x in 5..17 {
                if y == 6 || y == 17 || x == 5 || x == 16 {
                    put(x, y, fg);
                }
            }
        }
        for y in 13..26 {
            for x in 14..27 {
                if x <= 26 && y <= 25 {
                    let inner = x > 14 && x < 26 && y > 13 && y < 25;
                    put(x, y, if inner { bg } else { fg });
                }
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, S as u32, S as u32).map_err(|e| format!("icon: {e}"))
}
