//! The window: which folders are shared, and which computers may use them.

use crate::background;
use crate::cli::address;
use crate::config::{Config, Home, shown};
use crate::server::Server;
use crate::system_accent;
use crate::theme::{self, Tone, card, palette, text_on, tone};
use anyhow::{Result, anyhow};
use eframe::egui::{self, Align, Color32, Layout, RichText, vec2};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

pub fn run(args: &[&str]) -> Result<()> {
    let flag = |name: &str| args.iter().position(|a| *a == name).and_then(|n| args.get(n + 1)).copied();
    let size = flag("--size").and_then(|s| s.split_once('x')).and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?])).unwrap_or([560.0, 700.0]);
    let theme = flag("--theme").map(str::to_owned);
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/twinhold-link.png"))?;
    let viewport =
        egui::ViewportBuilder::default().with_app_id("twinhold-link").with_inner_size(size).with_min_inner_size([460.0, 520.0]).with_icon(icon);
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    let start = move |cc: &eframe::CreationContext<'_>| Ok(Box::new(App::new(cc, theme.as_deref())) as Box<dyn eframe::App>);
    eframe::run_native("TwinHold Link", options, Box::new(start)).map_err(|e| anyhow!("The window couldn't be opened: {e}"))
}

struct App {
    home: Home,
    config: Config,
    /// The config can't be read.
    broken: Option<String>,
    /// Only while the service isn't running on its own.
    server: Option<Server>,
    state: Result<String, String>,
    /// What the theme choice is called: system, light or dark.
    theme: String,
    picking: Option<Receiver<Option<PathBuf>>>,
    message: String,
    /// Turning the background service on or off.
    switching: Option<Receiver<Result<()>>>,
    ask: Option<Ask>,
    known: usize,
    looked: Option<Instant>,
    last_accent: Option<Color32>,
}

enum Ask {
    Folder(String),
    Computer(String),
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, theme: Option<&str>) -> App {
        system_accent::start(&cc.egui_ctx);
        theme::fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        let saved = cc.storage.and_then(|s| eframe::get_value::<String>(s, "theme"));
        let theme = theme.map(str::to_owned).or(saved).unwrap_or_else(|| "system".into());
        cc.egui_ctx.set_theme(preference(&theme));
        let mut app = App {
            home: Home::user(),
            config: Config::default(),
            broken: None,
            server: None,
            state: Err("Starting…".into()),
            theme,
            picking: None,
            message: String::new(),
            switching: None,
            ask: None,
            known: 0,
            looked: None,
            last_accent: None,
        };
        app.known = usize::MAX;
        app.look();
        app
    }

    /// Follows changes from the command line and the service, and keeps something running.
    fn look(&mut self) {
        self.looked = Some(Instant::now());
        match self.home.load() {
            Ok(c) => (self.config, self.broken) = (c, None),
            Err(e) => {
                self.broken = Some(format!("{e:#}"));
                return;
            }
        }
        let port = self.config.port;
        if self.config.background {
            self.server = None;
            self.state = if background::running(port) { Ok(address(port)) } else { Err("Starting…".into()) };
        } else if self.server.is_none() && self.switching.is_none() {
            // The service may need a moment to let go of the port.
            match Server::start(&self.home) {
                Ok(s) => self.server = Some(s),
                Err(e) => self.state = Err(format!("{e:#}")),
            }
        }
        if let Some(s) = &self.server {
            self.state = Ok(address(s.port));
        }
        if self.config.computers.len() > self.known
            && let Some(c) = self.config.computers.last()
        {
            self.message = format!("{} can connect now.", c.name);
        }
        self.known = self.config.computers.len();
    }

    fn done(&mut self, r: Result<()>) {
        self.message = r.map_or_else(|e| format!("{e:#}"), |()| String::new());
        self.look();
    }

    fn status(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (text, t) = match (&self.state, self.config.folders.is_empty()) {
                    (Err(e), _) => (e.clone(), Tone::Warn),
                    (Ok(_), true) => ("Ready. Share a folder to begin.".into(), Tone::Good),
                    (Ok(_), false) => ("Ready".into(), Tone::Good),
                };
                let (dot, _) = ui.allocate_exact_size(vec2(12.0, 20.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 5.0, tone(ui, t));
                ui.add(egui::Label::new(RichText::new(&text).strong()).truncate()).on_hover_text(&text);
            });
            ui.add_space(4.0);
            row(ui, "This device", |ui| ui.label(&self.config.name));
            row(ui, "Address", |ui| ui.add(egui::Label::new(self.state.as_deref().unwrap_or("-")).selectable(true)));
            let mut on = self.config.background;
            let switch = ui.add_enabled(self.switching.is_none(), egui::Checkbox::new(&mut on, "Keep running when this window is closed"));
            if switch.on_hover_text("It also starts by itself whenever you sign in to this computer").changed() {
                let (tx, rx) = channel();
                let (home, ctx) = (self.home.clone(), ui.ctx().clone());
                self.server = None;
                std::thread::spawn(move || {
                    let _ = tx.send(background::set(&home, on));
                    ctx.request_repaint();
                });
                self.switching = Some(rx);
            }
        });
    }

    fn folders(&mut self, ui: &mut egui::Ui) {
        let mut flip = None;
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Shared folders").size(16.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(self.picking.is_none(), primary(ui, "Share a folder…")).clicked() {
                        let (tx, rx) = channel();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(rfd::FileDialog::new().set_title("Share a folder").pick_folder());
                            ctx.request_repaint();
                        });
                        self.picking = Some(rx);
                    }
                });
            });
            if self.config.folders.is_empty() {
                ui.label(RichText::new("None yet. Paired computers can only reach the folders you share here.").weak());
            }
            for f in &self.config.folders {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Remove").clicked() {
                            self.ask = Some(Ask::Folder(f.name.clone()));
                        }
                        let mut only = f.read_only;
                        let tip = "Paired computers can copy from this folder, but can't change anything in it";
                        if ui.checkbox(&mut only, "Read-only").on_hover_text(tip).changed() {
                            flip = Some(f.name.clone());
                        }
                        ui.with_layout(Layout::top_down(Align::Min), |ui| {
                            ui.add(egui::Label::new(RichText::new(&f.name).strong()).truncate());
                            let path = shown(&f.path);
                            ui.add(egui::Label::new(RichText::new(&path).small().weak()).truncate()).on_hover_text(path);
                        });
                    });
                });
            }
        });
        if let Some(name) = flip {
            let r = self.home.update(|c| {
                c.folders.iter_mut().filter(|f| f.name == name).for_each(|f| f.read_only = !f.read_only);
                Ok(())
            });
            self.done(r);
        }
    }

    fn computers(&mut self, ui: &mut egui::Ui) {
        let pairing = self.home.pairing();
        let (mut begin, mut stop) = (false, false);
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Paired computers").size(16.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pairing.is_some() {
                        stop = ui.add(egui::Button::new("Cancel").min_size(vec2(140.0, 30.0))).clicked();
                    } else {
                        begin = ui.add_enabled(self.state.is_ok(), primary(ui, "Pair a computer")).clicked();
                    }
                });
            });
            if let Some((code, left)) = &pairing {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    ui.add(egui::Label::new(RichText::new(code).monospace().size(26.0).strong()).selectable(true));
                    ui.label(format!("Works once, for another {}:{:02} minutes", left / 60, left % 60));
                });
                ui.add_space(6.0);
                let at = self.state.as_deref().unwrap_or_default();
                ui.label(format!(
                    "In TwinHold, open Remotes and add a server or account. Choose \"Computer with TwinHold Link\", then type the address {at} and this code."
                ));
            } else if self.config.computers.is_empty() {
                ui.label(RichText::new("None yet. Choose \"Pair a computer\", then add this device in TwinHold there.").weak());
            }
            for c in &self.config.computers {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Remove").clicked() {
                            self.ask = Some(Ask::Computer(c.name.clone()));
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&c.name).strong()).truncate())
                        });
                    });
                });
            }
        });
        if begin {
            let r = self.home.start_pairing().map(drop);
            self.done(r);
        }
        if stop {
            self.home.stop_pairing();
        }
        if pairing.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }

    fn question(&mut self, ctx: &egui::Context) {
        let Some(ask) = &self.ask else { return };
        let (title, text) = match ask {
            Ask::Folder(n) => (format!("Stop sharing {n}?"), "The folder and its files stay. Paired computers can't reach it any more."),
            Ask::Computer(n) => (format!("Remove {n}?"), "It can't connect any more until it's paired again."),
        };
        let (mut yes, mut no) = (false, false);
        let r = egui::Modal::new(egui::Id::unique("ask")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(RichText::new(title).size(17.0).strong());
            ui.label(text);
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                yes = ui.add(primary(ui, "Remove")).clicked();
                no = ui.add(egui::Button::new("Cancel").min_size(vec2(100.0, 30.0))).clicked();
            });
        });
        if yes {
            let r = match ask {
                Ask::Folder(n) => self.home.remove_folder(n),
                Ask::Computer(n) => self.home.remove_computer(n),
            };
            self.ask = None;
            self.done(r);
        } else if no || r.should_close() {
            self.ask = None;
        }
    }
}

fn preference(name: &str) -> egui::ThemePreference {
    match name {
        "light" => egui::ThemePreference::Light,
        "dark" => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    }
}

fn row<R>(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> R) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(90.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(90.0);
            ui.label(RichText::new(label).weak());
        });
        add(ui);
    });
}

fn primary(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let accent = palette(ui).accent;
    egui::Button::new(RichText::new(text).color(text_on(accent)).strong()).fill(accent).min_size(vec2(140.0, 30.0))
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        theme::refresh(&ctx, &mut self.last_accent);
        if let Some(r) = self.picking.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.picking = None;
            if let Some(path) = r {
                let r = self.home.add_folder(&path, false).map(drop);
                self.done(r);
            }
        }
        if let Some(r) = self.switching.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.switching = None;
            self.done(r);
        }
        if self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.look();
        }
        ctx.request_repaint_after(Duration::from_secs(1));
        let frame = egui::Frame::new().fill(palette(ui).bg);
        egui::Panel::bottom("foot").frame(frame.inner_margin(egui::Margin::symmetric(16, 8))).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("theme").width(90.0).selected_text(label(&self.theme)).show_ui(ui, |ui| {
                        for t in ["system", "light", "dark"] {
                            if ui.selectable_label(self.theme == t, label(t)).clicked() {
                                self.theme = t.into();
                                ctx.set_theme(preference(t));
                            }
                        }
                    });
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(&self.message).truncate()).on_hover_text(&self.message);
                    });
                });
            });
        });
        egui::CentralPanel::default().frame(frame.inner_margin(egui::Margin::same(16))).show(ui, |ui| {
            if let Some(e) = &self.broken {
                ui.colored_label(tone(ui, Tone::Bad), e);
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                self.status(ui);
                ui.add_space(6.0);
                self.folders(ui);
                ui.add_space(6.0);
                self.computers(ui);
            });
        });
        self.question(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "theme", &self.theme);
    }
}

fn label(theme: &str) -> &'static str {
    match theme {
        "light" => "Light",
        "dark" => "Dark",
        _ => "System",
    }
}
