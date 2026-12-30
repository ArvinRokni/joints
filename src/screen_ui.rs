use crate::gui::{confirm, confirmation_buttons, confirmation_modal};
use crate::screen::{fit, Phase, Session};
use crate::screen_capture::{Capture, Region};
use crate::Ctx;
use eframe::egui::{self, ColorImage, Pos2, Rect, TextureHandle, Vec2};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[derive(Default)]
pub struct ScreenUi {
    session: Option<Arc<Session>>,
    pending_preview: Option<mpsc::Receiver<Result<(Region, image::RgbImage), String>>>,
    preview: Option<Preview>,
    live: Option<TextureHandle>,
    indicator_open: bool,
}

struct Preview {
    desktop: Region,
    texture: TextureHandle,
    anchor: Option<Pos2>,
    selection: Option<Rect>,
}

impl ScreenUi {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    pub fn window_closed(&mut self) {
        self.pending_preview = None;
    }

    pub fn tick(&mut self, ctx: &egui::Context, daemon: &Ctx) -> Option<String> {
        let session = daemon.screen.current()?;
        if self
            .session
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &session))
        {
            *self = Self {
                session: Some(session.clone()),
                indicator_open: self.indicator_open,
                ..Self::default()
            };
        }
        session.tick();
        ctx.request_repaint_after(Duration::from_millis(80));
        match session.phase() {
            Phase::Ended(message) => {
                if self.pending_preview.is_some() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                daemon.screen.clear(&session);
                *self = Self {
                    indicator_open: self.indicator_open,
                    ..Self::default()
                };
                return Some(message);
            }
            Phase::Picking => self.update_preview(ctx, &session),
            Phase::Live if !session.sharing => {
                if let Some(frame) = session.take_frame() {
                    let image = color_image(&frame);
                    if let Some(texture) = self.live.as_mut() {
                        texture.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        self.live = Some(ctx.load_texture(
                            "Live screen",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
            }
            _ => {}
        }
        None
    }

    pub fn update_indicator(&mut self, ctx: &egui::Context) {
        let id = egui::ViewportId::from_hash_of("screen-sharing-indicator");
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        let sharing = self
            .session
            .as_ref()
            .filter(|session| minimized && session.sharing && session.phase() == Phase::Live);
        let Some(session) = sharing else {
            if self.indicator_open {
                ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Close);
                self.indicator_open = false;
            }
            return;
        };
        let builder = egui::ViewportBuilder::default()
            .with_title("Screen sharing")
            .with_inner_size([238.0, 48.0])
            .with_position([16.0, 48.0])
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_active(false);
        self.indicator_open = true;
        let stop = ctx.show_viewport_immediate(id, builder, |ui, _| {
            let close = ui.input(|input| input.viewport().close_requested());
            let pressed = egui::CentralPanel::default()
                .show(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        let (dot, _) =
                            ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(dot.center(), 4.0, egui::Color32::LIGHT_RED);
                        let label = ui.add(
                            egui::Label::new(egui::RichText::new("Sharing your screen").strong())
                                .sense(egui::Sense::drag()),
                        );
                        if label.drag_started_by(egui::PointerButton::Primary) {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.button("Stop").clicked()
                        })
                        .inner
                    })
                    .inner
                })
                .inner;
            close || pressed
        });
        if stop {
            session.stop("Screen sharing stopped.");
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Close);
            self.indicator_open = false;
            ctx.request_repaint();
        }
    }

    fn update_preview(&mut self, ctx: &egui::Context, session: &Arc<Session>) {
        if self.preview.is_some() {
            return;
        }
        if let Some(pending) = &self.pending_preview {
            let result = match pending.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("Screen preview failed.".into()),
            };
            self.pending_preview = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            match result {
                Ok((desktop, image)) => {
                    let texture = ctx.load_texture(
                        "Screen preview",
                        color_image(&image),
                        egui::TextureOptions::LINEAR,
                    );
                    self.preview = Some(Preview {
                        desktop,
                        texture,
                        anchor: None,
                        selection: None,
                    });
                }
                Err(error) => session.stop(&error),
            }
        } else {
            // Give the window manager time to minimize our window so that the
            // preview includes the content behind it.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            let (send, receive) = mpsc::channel();
            self.pending_preview = Some(receive);
            let session = session.clone();
            let repaint = ctx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                if session.phase() == Phase::Picking {
                    let result = (|| {
                        let mut capture = Capture::open()?;
                        let desktop = capture.desktop()?;
                        let image = fit(capture.capture(desktop)?, 1600, 900);
                        Ok((desktop, image))
                    })();
                    let _ = send.send(result);
                    repaint.request_repaint();
                }
            });
        }
    }

    pub fn banner(&self, ui: &mut egui::Ui) {
        let Some(session) = &self.session else {
            return;
        };
        let label = match session.phase() {
            Phase::Connecting if session.sharing => {
                format!("Waiting for {} to accept your screen…", session.peer)
            }
            Phase::Connecting => format!("Waiting for {} to share their screen…", session.peer),
            Phase::Live if session.sharing => format!("Sharing your screen with {}", session.peer),
            _ => return,
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(label)
                    .strong()
                    .color(super::gui::ACCENT),
            );
            if ui.button("Stop").clicked() {
                session.stop("Screen sharing stopped.");
            }
        });
    }

    pub fn draw(&mut self, ctx: &egui::Context, daemon: &Ctx) -> bool {
        let Some(session) = self.session.clone() else {
            return false;
        };
        let phase = session.phase();
        if phase == Phase::Invited {
            let (title, message, accept) = if session.sharing {
                (
                    "Screen sharing request",
                    "Choose which part of your screen to share with this device.",
                    "Choose area",
                )
            } else {
                (
                    "Screen sharing invitation",
                    "This device wants to show you part of its screen.",
                    "View screen",
                )
            };
            match confirm(
                ctx,
                egui::Id::unique("screen invitation"),
                title,
                Some((&session.peer, &session.address().to_string())),
                message,
                ("Decline", accept),
            ) {
                Some(true) => {
                    if session.sharing {
                        session.choose_region();
                    } else {
                        session.accept_view();
                    }
                    ctx.request_repaint();
                }
                Some(false) => session.stop("Screen request declined."),
                None => {}
            }
            return true;
        }

        if phase == Phase::Picking {
            if let Some(preview) = &mut self.preview {
                let modal = confirmation_modal(egui::Id::unique("screen region")).show(ctx, |ui| {
                    let space = image_space(ctx, 190.0);
                    let width = fit_size(preview.texture.resolution_vec2(), space).x;
                    ui.set_width(width.max(space.x.min(360.0)));
                    ui.heading(format!("Share screen with {}", session.peer));
                    ui.label("Drag over the part of your screen you want to share.");
                    preview.draw(ui, space);
                    confirmation_buttons(
                        ui,
                        ("Cancel", "Start sharing"),
                        preview.region().is_some(),
                    )
                });
                if modal.inner == Some(true) {
                    if let Some(area) = preview.region() {
                        session.start_sharing(
                            preview.desktop,
                            area,
                            crate::pct_encode(&daemon.name()),
                        );
                        self.preview = None;
                    }
                } else if modal.inner == Some(false) || modal.should_close() {
                    session.stop("Screen request cancelled.");
                }
            }
            return true;
        }

        if phase == Phase::Live && !session.sharing {
            let modal = egui::Modal::new(egui::Id::unique("live screen")).show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.heading(format!("{}’s screen", session.peer));
                    if ui.button("Stop viewing").clicked() {
                        session.stop("Screen sharing stopped.");
                    }
                });
                if let Some(texture) = &self.live {
                    let size = fit_size(texture.resolution_vec2(), image_space(ctx, 95.0));
                    ui.image((texture.id(), size));
                } else {
                    ui.label("Waiting for the first frame…");
                }
            });
            if modal.should_close() {
                session.stop("Screen sharing stopped.");
            }
            return true;
        }
        false
    }
}

impl Preview {
    fn draw(&mut self, ui: &mut egui::Ui, space: Vec2) {
        let size = fit_size(self.texture.resolution_vec2(), space);
        let image = ui.add(egui::Image::new((self.texture.id(), size)).sense(egui::Sense::drag()));
        let bounds = image.rect;
        if image.drag_started_by(egui::PointerButton::Primary) {
            self.anchor = ui
                .input(|input| input.pointer.press_origin())
                .map(|pos| bounds.clamp(pos));
            self.selection = None;
        }
        if let Some(anchor) = self.anchor {
            if let Some(pos) = ui.input(|input| input.pointer.latest_pos()) {
                let unit = |point: Pos2| ((point - bounds.min) / bounds.size()).to_pos2();
                self.selection = Some(Rect::from_two_pos(unit(anchor), unit(bounds.clamp(pos))));
            }
            if !ui.input(|input| input.pointer.primary_down()) {
                self.anchor = None;
            }
        }
        if let Some(selection) = self.selection {
            let to_screen = |point: Pos2| bounds.min + point.to_vec2() * bounds.size();
            let selected = Rect::from_min_max(to_screen(selection.min), to_screen(selection.max));
            ui.painter().rect_stroke(
                selected,
                0.0,
                egui::Stroke::new(2.0, super::gui::ACCENT),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn region(&self) -> Option<Region> {
        if self.anchor.is_some() {
            return None;
        }
        let rect = self.selection?;
        let width = self.desktop.width as f32;
        let height = self.desktop.height as f32;
        let x = (rect.min.x * width).ceil() as i32;
        let y = (rect.min.y * height).ceil() as i32;
        let right = (rect.max.x * width).floor() as i32;
        let bottom = (rect.max.y * height).floor() as i32;
        (right - x >= 8 && bottom - y >= 8).then(|| Region {
            x: self.desktop.x + x,
            y: self.desktop.y + y,
            width: (right - x) as u32,
            height: (bottom - y) as u32,
        })
    }
}

fn color_image(image: &image::RgbImage) -> ColorImage {
    ColorImage::from_rgb(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    )
}

fn image_space(ctx: &egui::Context, vertical_margin: f32) -> Vec2 {
    (ctx.content_rect().size() - Vec2::new(48.0, vertical_margin)).max(Vec2::splat(1.0))
}

fn fit_size(size: Vec2, space: Vec2) -> Vec2 {
    size * (space.x / size.x).min(space.y / size.y).min(1.0)
}
