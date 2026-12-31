use crate::gui::{confirm, confirmation_buttons, confirmation_modal};
use crate::screen::{fit, Phase, Session};
use crate::screen_capture::{self, Capture, Region, Source, Stream, Target};
use crate::Ctx;
use eframe::egui::{self, ColorImage, Pos2, Rect, TextureHandle, Vec2};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[derive(Default)]
pub struct ScreenUi {
    session: Option<Arc<Session>>,
    pending_capture: Option<PendingCapture>,
    sources: Option<(Region, Vec<Source>)>,
    mode: SourceMode,
    selected_source: Option<usize>,
    preview: Option<Preview>,
    live: Option<TextureHandle>,
    fullscreen: bool,
    indicator_open: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SourceMode {
    #[default]
    Area,
    Display,
    Window,
}

struct PendingCapture {
    result: mpsc::Receiver<Result<PreparedCapture, String>>,
    minimized: bool,
}

enum PreparedCapture {
    Preview {
        desktop: Region,
        image: image::RgbImage,
        portal: Option<Stream>,
    },
    Ready(Stream),
}

struct Preview {
    desktop: Region,
    portal: Option<Stream>,
    texture: TextureHandle,
    anchor: Option<Pos2>,
    selection: Option<Rect>,
}

impl ScreenUi {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    pub fn window_closed(&mut self) {
        self.pending_capture = None;
    }

    pub fn tick(&mut self, ctx: &egui::Context, daemon: &Ctx) -> Option<String> {
        let Some(session) = daemon.screen.current() else {
            if self.fullscreen {
                self.set_fullscreen(ctx, false);
            }
            return None;
        };
        if self
            .session
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &session))
        {
            if self.fullscreen {
                self.set_fullscreen(ctx, false);
            }
            *self = Self {
                session: Some(session.clone()),
                indicator_open: self.indicator_open,
                ..Self::default()
            };
        }
        session.tick();
        ctx.request_repaint_after(Duration::from_millis(80));
        let phase = session.phase();
        let fullscreen_allowed = (phase == Phase::Live && !session.sharing)
            || (phase == Phase::Picking && self.preview.is_some());
        if self.fullscreen && !fullscreen_allowed {
            self.set_fullscreen(ctx, false);
        }
        match phase {
            Phase::Ended(message) => {
                if self
                    .pending_capture
                    .as_ref()
                    .is_some_and(|pending| pending.minimized)
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                daemon.screen.clear(&session);
                *self = Self {
                    indicator_open: self.indicator_open,
                    ..Self::default()
                };
                return Some(message);
            }
            Phase::Picking => self.update_capture(ctx, daemon, &session),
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

    fn set_fullscreen(&mut self, ctx: &egui::Context, fullscreen: bool) {
        self.fullscreen = fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
        ctx.request_repaint();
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

    fn update_capture(&mut self, ctx: &egui::Context, daemon: &Ctx, session: &Arc<Session>) {
        let Some(pending) = &self.pending_capture else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Screen selection failed.".into()),
        };
        if pending.minimized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        }
        self.pending_capture = None;
        match result {
            Ok(PreparedCapture::Preview {
                desktop,
                image,
                portal,
            }) => {
                let texture = ctx.load_texture(
                    "Screen preview",
                    color_image(&image),
                    egui::TextureOptions::LINEAR,
                );
                self.preview = Some(Preview {
                    desktop,
                    portal,
                    texture,
                    anchor: None,
                    selection: None,
                });
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.set_fullscreen(ctx, true);
            }
            Ok(PreparedCapture::Ready(stream)) => {
                session.start_sharing(stream, None, crate::pct_encode(&daemon.name()));
            }
            Err(error) => session.stop(&error),
        }
    }

    fn prepare_capture(
        &mut self,
        ctx: &egui::Context,
        session: &Arc<Session>,
        target: Option<Target>,
    ) {
        let (send, receive) = mpsc::channel();
        let portal = screen_capture::use_portal();
        let minimized = !portal && self.mode == SourceMode::Area;
        if minimized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        self.pending_capture = Some(PendingCapture {
            result: receive,
            minimized,
        });
        #[cfg(target_os = "linux")]
        let mode = self.mode;
        let repaint = ctx.clone();
        let session = session.clone();
        let native_desktop = self.sources.as_ref().map(|(desktop, _)| *desktop);
        std::thread::spawn(move || {
            let result = (|| {
                if portal {
                    #[cfg(target_os = "linux")]
                    {
                        let mut stream = screen_capture::portal::PortalCapture::open(
                            mode == SourceMode::Window,
                            || session.phase() != Phase::Picking,
                        )?;
                        if mode != SourceMode::Area {
                            return Ok(PreparedCapture::Ready(stream));
                        }
                        let image = stream.frame()?;
                        let desktop = Region {
                            x: 0,
                            y: 0,
                            width: image.width(),
                            height: image.height(),
                        };
                        return Ok(PreparedCapture::Preview {
                            desktop,
                            image: fit(image, 2560, 1440),
                            portal: Some(stream),
                        });
                    }
                    #[cfg(not(target_os = "linux"))]
                    return Err("The Wayland screen sharing portal is unavailable.".into());
                }
                let desktop = native_desktop.ok_or("The display is unavailable.")?;
                if let Some(target) = target {
                    return Stream::native(desktop, target).map(PreparedCapture::Ready);
                }
                // Hide the picker before taking the background for the selection overlay.
                std::thread::sleep(Duration::from_millis(400));
                if session.phase() != Phase::Picking {
                    return Err("Screen selection cancelled.".into());
                }
                let mut capture = Capture::open()?;
                if capture.desktop()? != desktop {
                    return Err("The display layout changed. Select the screen again.".into());
                }
                let image = fit(capture.capture(desktop)?, 2560, 1440);
                Ok(PreparedCapture::Preview {
                    desktop,
                    image,
                    portal: None,
                })
            })();
            let _ = send.send(result);
            repaint.request_repaint();
        });
    }

    fn draw_source_picker(&mut self, ctx: &egui::Context, session: &Arc<Session>) {
        let portal = screen_capture::use_portal();
        if !portal && self.sources.is_none() {
            match Capture::open().and_then(|capture| Ok((capture.desktop()?, capture.sources()?))) {
                Ok(sources) => self.sources = Some(sources),
                Err(error) => {
                    session.stop(&error);
                    return;
                }
            }
        }

        let mut start = false;
        let mut target = None;
        let modal = confirmation_modal(egui::Id::unique("screen source")).show(ctx, |ui| {
            ui.set_width(390.0);
            ui.heading(format!("Share screen with {}", session.peer));
            if self.pending_capture.is_some() {
                ui.label(if portal {
                    "Choose a source in the system dialog."
                } else {
                    "Preparing capture…"
                });
                return confirmation_buttons(ui, ("Cancel", "Share"), false);
            }
            ui.horizontal_wrapped(|ui| {
                let previous = self.mode;
                ui.selectable_value(&mut self.mode, SourceMode::Area, "Screen area");
                ui.selectable_value(&mut self.mode, SourceMode::Display, "Display");
                ui.selectable_value(&mut self.mode, SourceMode::Window, "Window");
                if self.mode != previous {
                    self.selected_source = None;
                }
            });
            if self.mode == SourceMode::Area {
                ui.label("Drag over the part of the screen you want to share.");
            } else if let Some((_, sources)) = &self.sources {
                let mut any = false;
                egui::ScrollArea::vertical()
                    .max_height(225.0)
                    .show(ui, |ui| {
                        for (index, source) in sources.iter().enumerate() {
                            let is_window = matches!(source.target, Target::Window(_));
                            if is_window == (self.mode == SourceMode::Window) {
                                any = true;
                                ui.radio_value(
                                    &mut self.selected_source,
                                    Some(index),
                                    &source.label,
                                );
                            }
                        }
                    });
                if !any {
                    ui.label("No shareable sources are open.");
                }
                target = self.selected_source.map(|index| sources[index].target);
            }
            let needs_picker = portal || self.mode == SourceMode::Area;
            let action = if portal {
                "Choose in system dialog"
            } else if self.mode == SourceMode::Area {
                "Select area"
            } else {
                "Start sharing"
            };
            let decision =
                confirmation_buttons(ui, ("Cancel", action), needs_picker || target.is_some());
            start = decision == Some(true);
            decision
        });
        if start {
            self.prepare_capture(ctx, session, target);
        } else if modal.inner == Some(false) || modal.should_close() {
            session.stop("Screen selection cancelled.");
        }
    }

    fn draw_region_picker(&mut self, ctx: &egui::Context, daemon: &Ctx, session: &Arc<Session>) {
        let preview = self
            .preview
            .as_mut()
            .expect("region picker requires a preview");
        let modal = egui::Modal::new(egui::Id::unique("screen region"))
            .backdrop_color(egui::Color32::BLACK)
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let toolbar = preview.draw(ui, ctx.content_rect().size());
                ui.scope_builder(egui::UiBuilder::new().max_rect(toolbar), |ui| {
                    egui::Frame::window(ui.style())
                        .show(ui, |ui| {
                            ui.label("Drag to select the area to share.");
                            confirmation_buttons(
                                ui,
                                ("Cancel", "Start sharing"),
                                preview.region().is_some(),
                            )
                        })
                        .inner
                })
                .inner
            });
        if modal.inner == Some(true) {
            let Some(area) = preview.region() else { return };
            let desktop = preview.desktop;
            let stream = match preview.portal.take() {
                Some(portal) => Ok((portal, Some((desktop, area)))),
                None => Stream::native(desktop, Target::Display(area)).map(|stream| (stream, None)),
            };
            self.preview = None;
            self.set_fullscreen(ctx, false);
            match stream {
                Ok((stream, crop)) => {
                    session.start_sharing(stream, crop, crate::pct_encode(&daemon.name()))
                }
                Err(error) => session.stop(&error),
            }
        } else if modal.inner == Some(false)
            || ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            session.stop("Screen selection cancelled.");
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
                    "Choose what to share with this device.",
                    "Choose source",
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
            if self.preview.is_some() {
                self.draw_region_picker(ctx, daemon, &session);
            } else {
                self.draw_source_picker(ctx, &session);
            }
            return true;
        }

        if phase == Phase::Live && !session.sharing {
            let fullscreen = self.fullscreen;
            let mut viewer = egui::Modal::new(egui::Id::unique("live screen"));
            if fullscreen {
                viewer = viewer.backdrop_color(egui::Color32::BLACK);
            }
            let modal = viewer.show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.heading(format!("{}’s screen", session.peer));
                    let label = if fullscreen {
                        "Exit full screen"
                    } else {
                        "Full screen"
                    };
                    if ui.button(label).clicked() {
                        self.set_fullscreen(ctx, !fullscreen);
                    }
                    if ui.button("Stop viewing").clicked() {
                        session.stop("Screen sharing stopped.");
                    }
                });
                if let Some(texture) = &self.live {
                    let space = image_space(ctx, 95.0);
                    let resolution = texture.resolution_vec2();
                    let size = if fullscreen {
                        resolution * (space.x / resolution.x).min(space.y / resolution.y)
                    } else {
                        fit_size(resolution, space)
                    };
                    ui.image((texture.id(), size));
                } else {
                    ui.label("Waiting for the first frame…");
                }
            });
            if fullscreen {
                if ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.set_fullscreen(ctx, false);
                }
            } else if modal.should_close() {
                session.stop("Screen sharing stopped.");
            }
            return true;
        }
        false
    }
}

impl Preview {
    fn draw(&mut self, ui: &mut egui::Ui, space: Vec2) -> Rect {
        let source_size = self.texture.resolution_vec2();
        let size = source_size * (space.x / source_size.x).min(space.y / source_size.y);
        let bounds = ui.image((self.texture.id(), size)).rect;
        let toolbar = Rect::from_min_size(bounds.min + Vec2::splat(12.0), Vec2::new(340.0, 112.0));
        let press = ui.input(|input| {
            input
                .pointer
                .primary_pressed()
                .then(|| input.pointer.press_origin())
                .flatten()
        });
        if let Some(pos) = press.filter(|pos| bounds.contains(*pos) && !toolbar.contains(*pos)) {
            self.anchor = Some(pos);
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
        toolbar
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
