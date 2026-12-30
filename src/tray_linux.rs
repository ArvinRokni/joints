// Linux tray through StatusNotifierItem (D-Bus), no GTK/libappindicator needed.

use crate::{Action, PeerView};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{StandardItem, Submenu};
use ksni::MenuItem;
use std::sync::{Arc, Mutex};

pub struct Tray {
    handle: Handle<LinuxTray>,
    queue: Arc<Mutex<Vec<Action>>>,
    sig: String,
    paused: bool,
    screen_active: bool,
}

pub struct LinuxTray {
    queue: Arc<Mutex<Vec<Action>>>,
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
    pub fn new(queue: Arc<Mutex<Vec<Action>>>) -> Result<Self, String> {
        let tray = LinuxTray {
            queue: Arc::clone(&queue),
            peers: Vec::new(),
            paused: false,
            screen_active: false,
        };
        let handle = tray.spawn().map_err(|e| format!("tray: {e}"))?;
        Ok(Tray {
            handle,
            queue,
            sig: String::new(),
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
        let list = peers.to_vec();
        self.handle.update(|t: &mut LinuxTray| t.peers = list);
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        self.handle.update(|t: &mut LinuxTray| t.paused = paused);
    }

    pub fn poll(&mut self) -> Vec<Action> {
        self.queue.lock().unwrap().drain(..).collect()
    }

    pub fn set_screen_active(&mut self, active: bool) {
        if self.screen_active != active {
            self.screen_active = active;
            self.handle.update(|t: &mut LinuxTray| t.screen_active = active);
        }
    }
}

impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        "copypaste".into()
    }

    fn title(&self) -> String {
        "copypaste".into()
    }

    fn icon_name(&self) -> String {
        "edit-copy".into()
    }

    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        self.queue.lock().unwrap().push(Action::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();

        let q = Arc::clone(&self.queue);
        items.push(
            StandardItem {
                label: "Open copypaste".into(),
                activate: Box::new(move |_: &mut Self, _| {
                    q.lock().unwrap().push(Action::Show);
                }),
                ..Default::default()
            }
            .into(),
        );
        let q = Arc::clone(&self.queue);
        let paused = self.paused;
        items.push(
            StandardItem {
                label: if paused { "Turn on" } else { "Turn off" }.into(),
                activate: Box::new(move |_: &mut Self, _| {
                    q.lock().unwrap().push(Action::SetPaused(!paused));
                }),
                ..Default::default()
            }
            .into(),
        );
        if self.screen_active {
            let q = Arc::clone(&self.queue);
            items.push(
                StandardItem {
                    label: "Stop screen sharing".into(),
                    activate: Box::new(move |_: &mut Self, _| {
                        q.lock().unwrap().push(Action::StopScreen);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);

        let mut send_items: Vec<MenuItem<Self>> = Vec::new();
        let mut pull_items: Vec<MenuItem<Self>> = Vec::new();
        for p in &self.peers {
            let q = Arc::clone(&self.queue);
            let id = p.id.clone();
            send_items.push(
                StandardItem {
                    label: p.name.clone(),
                    activate: Box::new(move |_: &mut Self, _| {
                        q.lock().unwrap().push(Action::Send(id.clone()));
                    }),
                    ..Default::default()
                }
                .into(),
            );
            let q = Arc::clone(&self.queue);
            let id = p.id.clone();
            pull_items.push(
                StandardItem {
                    label: p.name.clone(),
                    activate: Box::new(move |_: &mut Self, _| {
                        q.lock().unwrap().push(Action::Pull(id.clone()));
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        if send_items.is_empty() {
            send_items.push(
                StandardItem {
                    label: "No one online".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
            pull_items.push(
                StandardItem {
                    label: "No one online".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(
            Submenu {
                label: "Send clipboard to".into(),
                submenu: send_items,
                ..Default::default()
            }
            .into(),
        );
        items.push(
            Submenu {
                label: "Request clipboard from".into(),
                submenu: pull_items,
                ..Default::default()
            }
            .into(),
        );

        items.push(MenuItem::Separator);
        let q = Arc::clone(&self.queue);
        items.push(
            StandardItem {
                label: "Paste last received".into(),
                activate: Box::new(move |_: &mut Self, _| {
                    q.lock().unwrap().push(Action::PasteInbox);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        let q = Arc::clone(&self.queue);
        items.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(move |_: &mut Self, _| {
                    q.lock().unwrap().push(Action::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}
