//! The window: profiles on the left; changes, old versions and history for the chosen one.

use crate::computers::{self, Computer, Summary};
use crate::mail;
use crate::model::{Conflict, DAYS, Dirs, Email, Mode, Power, Profile, Schedule};
use crate::plan::{Action, Item, Side};
use crate::run::{self, Options, Prepared, Progress, Report, Status, Version, size};
use crate::store::{Entry, Kind};
use crate::{compare, conditions, devices, mailbox, rclone, remotes, schedule};
use chrono::{Local, TimeZone};
use eframe::egui::{self, Align, Color32, Layout, RichText, Sense, Stroke, vec2};
use egui_extras::{Column, TableBuilder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twinhold_link::theme::{self, Tone, card, palette, tone};

const APP: &str = "TwinHold";

pub fn run(args: &[String]) -> ExitCode {
    let window = flag(args, "--size")
        .and_then(|v| v.split_once('x'))
        .and_then(|(w, h)| Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?]))
        .unwrap_or([1180.0, 760.0]);
    let mut viewport =
        egui::ViewportBuilder::default().with_title(APP).with_app_id("twinhold").with_inner_size(window).with_min_inner_size([900.0, 560.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/twinhold.png")) {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions { viewport, renderer: eframe::Renderer::Glow, ..Default::default() };
    let args = args.to_vec();
    match eframe::run_native("twinhold", options, Box::new(move |cc| Ok(Box::new(App::new(cc, &args))))) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("TwinHold couldn't open its window: {e}\nRun `twinhold --help` to use it from a terminal.");
            ExitCode::FAILURE
        }
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct Prefs {
    theme: String,
    selected: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Changes,
    Versions,
    History,
}

enum Outcome {
    Preview(Box<anyhow::Result<Prepared>>),
    Ran(Report),
    Versions(anyhow::Result<Vec<Version>>),
    Restored(anyhow::Result<()>, String),
    Mailed(anyhow::Result<()>),
    Compared(String, anyhow::Result<Vec<compare::Row>>),
    RemoteAdded(String, anyhow::Result<()>),
    Computers(Vec<(String, anyhow::Result<Vec<Summary>>)>),
    /// Something done on another computer, and what to say about it.
    Elsewhere(anyhow::Result<String>),
    RemoteRemoved(String, anyhow::Result<()>),
}

#[derive(Default)]
struct ComputersView {
    all: Vec<Computer>,
    /// What each one answered, by host.
    found: HashMap<String, Result<Vec<Summary>, String>>,
    host: String,
    command: String,
    message: (String, bool),
}

#[derive(Default)]
struct RemoteForm {
    service: usize,
    name: String,
    values: Vec<String>,
    error: String,
    busy: bool,
}

struct MailForm {
    settings: mail::Settings,
    password: String,
    error: String,
}

struct Job {
    id: String,
    /// Can be stopped half way.
    stoppable: bool,
    progress: Arc<Progress>,
    slot: Arc<Mutex<Option<Outcome>>>,
}

/// Filled in when the system's folder dialog closes; the inner None means it was cancelled.
type Picked = Arc<Mutex<Option<Option<PathBuf>>>>;

struct Editor {
    profile: Profile,
    add_remote: bool,
    password: String,
    again: String,
    has_password: bool,
    error: String,
    /// A folder being chosen in the system's dialog, and for which side.
    picking: Option<(Side, Picked)>,
    /// Whether the devices were asked what they share.
    asked: bool,
}

enum Ask {
    Alarm(String),
    DeleteProfile,
    RestoreVersion(Box<Version>),
    /// Replacing a profile on another computer.
    Send(Computer),
    /// A server, account or mailbox, as it's written in a path.
    RemoveRemote(String),
}

pub struct App {
    dirs: Dirs,
    prefs: Prefs,
    profiles: Vec<Profile>,
    last: HashMap<String, Report>,
    /// Profiles running in another process, such as a scheduled run.
    elsewhere: HashSet<String>,
    /// The newest log of each profile when they were last read.
    seen_logs: Vec<Option<PathBuf>>,
    selected: Option<String>,
    tab: Tab,
    editor: Option<Editor>,
    job: Option<Job>,
    queue: VecDeque<String>,
    preview: Option<Prepared>,
    search: String,
    versions: Option<Vec<Version>>,
    history: Vec<Report>,
    open_report: usize,
    ask: Option<Ask>,
    mail: Option<MailForm>,
    remote: Option<RemoteForm>,
    compared: Option<(String, Vec<compare::Row>)>,
    computers: Option<ComputersView>,
    /// The list of servers and accounts is open.
    places: bool,
    /// A file being chosen to import from (true) or export to.
    file: Option<(bool, Picked)>,
    mailboxes: Vec<String>,
    /// Computers with TwinHold Link, and the folders they share.
    devices: Vec<String>,
    shared: Vec<String>,
    /// Asking the devices what they share now.
    asking: Option<std::sync::mpsc::Receiver<()>>,
    message: (String, bool),
    remotes: Option<Vec<String>>,
    closing: bool,
    refreshed: Instant,
    last_accent: Option<Color32>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, args: &[String]) -> App {
        twinhold_link::system_accent::start(&cc.egui_ctx);
        theme::fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        let prefs: Prefs = cc.storage.and_then(|s| eframe::get_value(s, "prefs")).unwrap_or_default();
        set_theme(&cc.egui_ctx, flag(args, "--theme").unwrap_or(&prefs.theme));
        let mut app = App {
            dirs: Dirs::user(),
            selected: Some(flag(args, "--profile").unwrap_or(&prefs.selected).to_owned()),
            prefs,
            profiles: vec![],
            last: HashMap::new(),
            elsewhere: HashSet::new(),
            seen_logs: vec![],
            tab: Tab::Changes,
            editor: None,
            job: None,
            queue: VecDeque::new(),
            preview: None,
            search: String::new(),
            versions: None,
            history: vec![],
            open_report: 0,
            ask: None,
            mail: None,
            remote: None,
            compared: None,
            computers: None,
            places: false,
            file: None,
            mailboxes: vec![],
            devices: vec![],
            shared: vec![],
            asking: None,
            message: (String::new(), false),
            remotes: rclone::remotes(),
            closing: false,
            refreshed: Instant::now(),
            last_accent: None,
        };
        app.reload();
        app
    }

    fn reload(&mut self) {
        let (profiles, errors) = self.dirs.load();
        self.profiles = profiles;
        if let Some(e) = errors.first() {
            self.message = (format!("Couldn't read {e}"), true);
        }
        if self.current().is_none() {
            let first = self.profiles.first().map(|p| p.id.clone());
            self.select(first);
        }
        self.refresh_reports();
    }

    fn refresh_reports(&mut self) {
        let logs: Vec<_> = self.profiles.iter().map(|p| run::newest_log(&self.dirs, &p.id)).collect();
        if logs != self.seen_logs {
            self.read_reports();
            self.seen_logs = logs;
        }
        let ours = self.job.as_ref().map(|j| &j.id);
        self.elsewhere = self.profiles.iter().map(|p| &p.id).filter(|id| Some(*id) != ours && run::is_running(&self.dirs, id)).cloned().collect();
        self.refreshed = Instant::now();
    }

    fn read_reports(&mut self) {
        self.last = self.profiles.iter().filter_map(|p| Some((p.id.clone(), run::last_report(&self.dirs, &p.id)?))).collect();
        self.history = self.selected.as_ref().map(|id| run::reports(&self.dirs, id)).unwrap_or_default();
    }

    fn current(&self) -> Option<&Profile> {
        self.profiles.iter().find(|p| Some(&p.id) == self.selected.as_ref())
    }

    fn select(&mut self, id: Option<String>) {
        if self.selected != id {
            self.preview = None;
            self.versions = None;
            self.open_report = 0;
            self.search.clear();
        }
        self.prefs.selected = id.clone().unwrap_or_default();
        self.selected = id;
        self.history = self.selected.as_ref().map(|id| run::reports(&self.dirs, id)).unwrap_or_default();
    }

    fn start(&mut self, ctx: &egui::Context, id: &str, stoppable: bool, work: impl FnOnce(&Progress) -> Outcome + Send + 'static) {
        let progress = Arc::new(Progress::default());
        let slot = Arc::new(Mutex::new(None));
        self.job = Some(Job { id: id.to_owned(), stoppable, progress: progress.clone(), slot: slot.clone() });
        self.message = (String::new(), false);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&progress)))
                .unwrap_or_else(|_| Outcome::Versions(Err(anyhow::anyhow!("Something went wrong inside TwinHold. Preview again before running."))));
            *slot.lock().unwrap() = Some(result);
            ctx.request_repaint();
        });
    }

    fn start_preview(&mut self, ctx: &egui::Context, restore: bool) {
        let Some(p) = self.current().cloned() else { return };
        self.preview = None;
        self.tab = Tab::Changes;
        let dirs = self.dirs.clone();
        self.start(ctx, &p.id.clone(), true, move |pr| Outcome::Preview(Box::new(run::prepare(&dirs, &p, restore, pr))));
    }

    fn start_run(&mut self, ctx: &egui::Context, id: &str) {
        let Some(p) = self.profiles.iter().find(|p| p.id == id).cloned() else { return };
        let dirs = self.dirs.clone();
        self.start(ctx, id, true, move |pr| Outcome::Ran(run::run(&dirs, &p, Options::default(), pr)));
    }

    fn run_preview(&mut self, ctx: &egui::Context) {
        let Some(pre) = self.preview.take() else { return };
        let (dirs, id) = (self.dirs.clone(), pre.profile.id.clone());
        self.start(ctx, &id, true, move |pr| Outcome::Ran(run::run_prepared(&dirs, pre, Options { force: true, ..Default::default() }, pr)));
    }

    fn load_versions(&mut self, ctx: &egui::Context) {
        let Some(p) = self.current().cloned() else { return };
        let dirs = self.dirs.clone();
        self.start(ctx, &p.id.clone(), false, move |_| Outcome::Versions(run::versions(&dirs, &p)));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.job {
            let outcome = job.slot.lock().unwrap().take();
            match outcome {
                None => ctx.request_repaint_after(Duration::from_millis(100)),
                Some(o) => {
                    let job = self.job.take().unwrap();
                    self.finished(ctx, &job.id, o);
                }
            }
        } else if self.closing {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if let Some(next) = self.queue.pop_front() {
            self.start_run(ctx, &next);
        } else if self.refreshed.elapsed() > Duration::from_secs(10) {
            // Scheduled runs happen in another process.
            self.refresh_reports();
            ctx.request_repaint_after(Duration::from_secs(10));
        } else {
            ctx.request_repaint_after(Duration::from_secs(10));
        }
    }

    fn finished(&mut self, ctx: &egui::Context, id: &str, outcome: Outcome) {
        match outcome {
            Outcome::Preview(result) => match *result {
                Ok(p) if self.selected.as_deref() == Some(id) => self.preview = Some(p),
                Ok(_) => {}
                Err(e) => self.message = (format!("{e:#}"), true),
            },
            Outcome::Versions(Err(e)) => self.message = (format!("{e:#}"), true),
            Outcome::Ran(r) => {
                self.message = (format!("{}: {}. {}", self.name(id), r.status.label(), r.summary()), r.status != Status::Ok);
                self.versions = None;
                self.refresh_reports();
                if self.selected.as_deref() == Some(id) {
                    self.open_report = 0;
                    self.tab = Tab::History;
                }
            }
            Outcome::Versions(Ok(v)) => {
                if self.selected.as_deref() == Some(id) {
                    self.versions = Some(v);
                }
            }
            Outcome::Restored(Ok(()), path) => {
                self.load_versions(ctx);
                self.message = (format!("Restored {path}"), false);
            }
            Outcome::Compared(path, Ok(rows)) => self.compared = Some((path, rows)),
            Outcome::Compared(path, Err(e)) => self.message = (format!("{path}: {e:#}"), true),
            Outcome::RemoteAdded(name, Ok(())) => {
                self.remote = None;
                self.find_places();
                self.message = (format!("Added {name}. Choose it under Remotes."), false);
            }
            Outcome::RemoteAdded(_, Err(e)) => match &mut self.remote {
                Some(f) => (f.error, f.busy) = (format!("{e:#}"), false),
                None => self.message = (format!("{e:#}"), true),
            },
            Outcome::Computers(all) => {
                if let Some(v) = &mut self.computers {
                    v.found.extend(all.into_iter().map(|(host, r)| (host, r.map_err(|e| format!("{e:#}")))));
                }
            }
            Outcome::Elsewhere(result) => {
                let bad = result.is_err();
                let message = (result.unwrap_or_else(|e| format!("{e:#}")), bad);
                match &mut self.computers {
                    Some(v) => v.message = message,
                    None => self.message = message,
                }
                self.ask_computers(ctx);
            }
            Outcome::RemoteRemoved(name, result) => {
                self.find_places();
                self.message = match result {
                    Ok(()) => (format!("Removed {name}"), false),
                    Err(e) => (format!("Couldn't remove {name}: {e:#}"), true),
                };
            }
            Outcome::Mailed(Ok(())) => self.message = ("The test email was sent.".into(), false),
            Outcome::Mailed(Err(e)) => self.message = (format!("The test email failed: {e:#}"), true),
            Outcome::Restored(Err(e), path) => self.message = (format!("Couldn't restore {path}: {e:#}"), true),
        }
    }

    fn name<'a>(&'a self, id: &'a str) -> &'a str {
        self.profiles.iter().find(|p| p.id == id).map_or(id, |p| &p.name)
    }

    /// Shows what's known about the devices straight away, and what they share now as soon as they answer.
    fn ask_devices(&mut self, ctx: &egui::Context) {
        self.find_places();
        if self.devices.is_empty() || self.asking.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (dirs, ctx) = (self.dirs.clone(), ctx.clone());
        std::thread::spawn(move || {
            devices::refresh(&dirs);
            let _ = tx.send(());
            ctx.request_repaint();
        });
        self.asking = Some(rx);
    }

    fn find_places(&mut self) {
        self.remotes = rclone::remotes();
        let (mailboxes, devices) = (mailbox::load(&self.dirs), devices::load(&self.dirs));
        if let Some(e) = mailboxes.as_ref().err().or(devices.as_ref().err()) {
            self.message = (format!("{e:#}"), true);
        }
        self.mailboxes = mailboxes.unwrap_or_default().into_keys().map(|n| format!("{}{n}", mailbox::PREFIX)).collect();
        self.devices = devices.unwrap_or_default().into_keys().map(|n| format!("{}{n}", devices::PREFIX)).collect();
        self.shared = devices::places(&self.dirs);
    }

    fn remove_remote(&mut self, ctx: &egui::Context, path: String) {
        let dirs = self.dirs.clone();
        self.start(ctx, "Servers and accounts", false, move |_| {
            let done = match path.strip_prefix(mailbox::PREFIX) {
                Some(name) if !name.is_empty() => mailbox::remove(&dirs, name),
                _ => match path.strip_prefix(devices::PREFIX) {
                    Some(name) if !name.is_empty() => devices::remove(&dirs, name),
                    _ => remotes::remove(path.trim_end_matches(':'), None),
                },
            };
            Outcome::RemoteRemoved(path, done)
        });
    }

    fn ask_computers(&mut self, ctx: &egui::Context) {
        let Some(v) = &self.computers else { return };
        if v.all.is_empty() || self.job.is_some() {
            return;
        }
        let all = v.all.clone();
        self.start(ctx, "Other computers", true, move |pr| {
            std::thread::scope(|s| {
                let asked: Vec<_> = all.iter().map(|c| s.spawn(|| (c.host.clone(), computers::profiles(c, &pr.meter)))).collect();
                Outcome::Computers(asked.into_iter().filter_map(|t| t.join().ok()).collect())
            })
        });
    }

    fn send_profile(&mut self, ctx: &egui::Context, to: Computer) {
        let Some(p) = self.current().cloned() else { return };
        self.start(ctx, &to.host.clone(), true, move |pr| {
            let sent = Dirs::export(std::slice::from_ref(&p)).and_then(|text| computers::send(&to, &text, &pr.meter));
            Outcome::Elsewhere(sent.map(|()| format!("{} is on {} now. Passwords aren't sent along.", p.name, to.host)))
        });
    }

    /// Imports or exports once the system's file dialog has closed.
    fn poll_file(&mut self) {
        let Some((import, slot)) = &self.file else { return };
        let Some(chosen) = slot.lock().unwrap().take() else { return };
        let import = *import;
        self.file = None;
        let Some(path) = chosen else { return };
        let done = if import {
            std::fs::read_to_string(&path).map_err(Into::into).and_then(|t| self.dirs.import(&t, false, false)).map(|new| {
                let commands = new.iter().any(|p| !(p.before.is_empty() && p.after.is_empty() && p.password_command.is_empty()));
                let look = if commands { " Some start commands, so read those first." } else { "" };
                format!("Added {} profiles. Their automatic runs are off until you turn them on.{look}", new.len())
            })
        } else {
            let text = Dirs::export(&self.profiles);
            text.and_then(|t| crate::model::write_private(&path, t.as_bytes()))
                .map(|()| format!("Exported {} profiles, without passwords", self.profiles.len()))
        };
        self.message = match done {
            Ok(m) => (m, false),
            Err(e) => (format!("{e:#}"), true),
        };
        self.reload();
    }

    fn pick_file(&mut self, ctx: &egui::Context, import: bool) {
        let slot: Picked = Arc::default();
        self.file = Some((import, slot.clone()));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let d = rfd::FileDialog::new().add_filter("TwinHold profiles", &["json"]);
            let chosen = if import { d.pick_file() } else { d.set_file_name("twinhold-profiles.json").save_file() };
            *slot.lock().unwrap() = Some(chosen);
            ctx.request_repaint();
        });
    }

    fn edit(&mut self, profile: Profile) {
        let has_password = !profile.id.is_empty() && self.dirs.password(&profile.id).is_some();
        self.editor = Some(Editor {
            profile,
            add_remote: false,
            password: String::new(),
            again: String::new(),
            has_password,
            error: String::new(),
            picking: None,
            asked: false,
        });
    }

    fn save_editor(&mut self) {
        let Some(ed) = &mut self.editor else { return };
        if ed.profile.encrypt && ed.profile.password_command.trim().is_empty() {
            if ed.password != ed.again {
                ed.error = "The two passwords are different.".into();
                return;
            }
            if ed.password.is_empty() && !ed.has_password {
                ed.error = "Choose a password for the encrypted destination.".into();
                return;
            }
        }
        let mut save = || -> anyhow::Result<()> {
            self.dirs.save(&mut ed.profile)?;
            if ed.profile.encrypt && !ed.password.is_empty() {
                self.dirs.set_password(&ed.profile.id, &ed.password)?;
            }
            Ok(())
        };
        if let Err(e) = save() {
            ed.error = format!("{e:#}");
            return;
        }
        let p = self.editor.take().unwrap().profile;
        self.message = match schedule::apply(&p).and_then(|()| schedule::apply_watcher(&self.dirs.load().0)) {
            Ok(()) => (format!("Saved {}", p.name), false),
            Err(e) => (format!("Saved, but the schedule couldn't be set: {e:#}"), true),
        };
        self.preview = None;
        self.versions = None;
        self.select(Some(p.id));
        self.reload();
    }

    fn delete_profile(&mut self) {
        let Some(id) = self.editor.take().map(|e| e.profile.id) else { return };
        let result = schedule::remove(&id).and_then(|()| self.dirs.delete(&id)).and_then(|()| schedule::apply_watcher(&self.dirs.load().0));
        self.message = match result {
            Ok(()) => ("Profile deleted. The files on both sides are untouched.".into(), false),
            Err(e) => (format!("Couldn't delete the profile: {e:#}"), true),
        };
        self.reload();
    }
}

fn set_theme(ctx: &egui::Context, name: &str) {
    ctx.set_theme(match name {
        "light" => egui::ThemePreference::Light,
        "dark" => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    });
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "prefs", &self.prefs);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        theme::refresh(&ctx, &mut self.last_accent);
        if let Some(ed) = self.editor.as_mut().filter(|e| !e.asked) {
            ed.asked = true;
            self.ask_devices(&ctx);
        }
        if self.asking.as_ref().is_some_and(|rx| !matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))) {
            self.asking = None;
            self.shared = devices::places(&self.dirs);
        }
        if ctx.input(|i| i.viewport().close_requested())
            && let Some(job) = &self.job
        {
            // Let the files being copied finish or be cleaned up first.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            job.progress.meter.cancel.store(true, Ordering::Relaxed);
            self.queue.clear();
            self.closing = true;
        }
        self.poll(&ctx);
        self.poll_file();

        let pal = palette(ui);
        let frame = |x, y| egui::Frame::new().fill(pal.card).inner_margin(egui::Margin::symmetric(x, y)).stroke(Stroke::new(1.0, pal.card_stroke));
        egui::Panel::bottom("status").frame(frame(16, 6)).exact_size(40.0).show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("profiles")
            .frame(frame(10, 12))
            .resizable(true)
            .default_size(250.0)
            .size_range(200.0..=380.0)
            .show(ui, |ui| self.sidebar(ui));
        let central = egui::Frame::new().fill(pal.bg).inner_margin(egui::Margin::symmetric(18, 14));
        egui::CentralPanel::default().frame(central).show(ui, |ui| {
            if self.editor.is_some() {
                self.editor_view(ui);
            } else if self.current().is_some() {
                self.profile_view(ui);
            } else {
                self.welcome(ui);
            }
        });
        self.mail_dialog(&ctx);
        self.places_dialog(&ctx);
        self.remote_dialog(&ctx);
        self.compare_dialog(&ctx);
        self.computers_dialog(&ctx);
        self.dialogs(&ctx);
    }
}

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(APP).size(20.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let now = match self.prefs.theme.as_str() {
                    "light" => "Light",
                    "dark" => "Dark",
                    _ => "System",
                };
                egui::ComboBox::from_id_salt("theme").selected_text(now).width(84.0).show_ui(ui, |ui| {
                    for (id, label) in [("", "System"), ("light", "Light"), ("dark", "Dark")] {
                        if ui.selectable_label(label == now, label).clicked() {
                            self.prefs.theme = id.into();
                            set_theme(ui.ctx(), id);
                        }
                    }
                });
            });
        });
        ui.add_space(8.0);
        let idle = self.job.is_none() && self.queue.is_empty();
        let mut choose = None;
        egui::Panel::bottom("profile-buttons").frame(egui::Frame::new()).show_separator_line(false).exact_size(72.0).show(ui, |ui| {
            let row = vec2(ui.available_width(), 30.0);
            let (free, ctx) = (self.editor.is_none() && self.file.is_none(), ui.ctx().clone());
            ui.allocate_ui_with_layout(row, Layout::centered_and_justified(egui::Direction::TopDown), |ui| {
                egui::containers::menu::MenuButton::from_button(egui::Button::new("More…").min_size(row)).ui(ui, |ui| {
                    if ui.button("Email settings…").clicked() {
                        let (settings, error) = match mail::load(&self.dirs) {
                            Ok(s) => (s, String::new()),
                            Err(e) => (mail::Settings::default(), format!("{e:#}. Saving replaces it")),
                        };
                        self.mail = Some(MailForm { settings, password: String::new(), error });
                    }
                    if ui.add_enabled(free, egui::Button::new("Servers and accounts…")).clicked() {
                        self.places = true;
                        self.find_places();
                    }
                    if ui.add_enabled(free, egui::Button::new("Other computers…")).clicked() {
                        match computers::load(&self.dirs) {
                            Ok(all) => self.computers = Some(ComputersView { all, ..Default::default() }),
                            Err(e) => self.message = (format!("{e:#}"), true),
                        }
                        self.ask_computers(&ctx);
                    }
                    if ui.add_enabled(free, egui::Button::new("Import profiles…")).clicked() {
                        self.pick_file(&ctx, true);
                    }
                    if ui.add_enabled(free && !self.profiles.is_empty(), egui::Button::new("Export profiles…")).clicked() {
                        self.pick_file(&ctx, false);
                    }
                });
            });
            ui.add_space(2.0);
            ui.columns(2, |c| {
                let full = vec2(c[0].available_width(), 30.0);
                if c[0].add_enabled_ui(self.editor.is_none(), |ui| ui.add_sized(full, egui::Button::new("New profile"))).inner.clicked() {
                    self.edit(Profile::default());
                }
                if c[1]
                    .add_enabled_ui(idle && self.editor.is_none() && !self.profiles.is_empty(), |ui| ui.add_sized(full, egui::Button::new("Run all")))
                    .inner
                    .clicked()
                {
                    self.queue = self.profiles.iter().map(|p| p.id.clone()).collect();
                }
            });
        });
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut group = None;
            for p in &self.profiles {
                if group != Some(p.group.trim()) {
                    group = Some(p.group.trim());
                    if !p.group.trim().is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(p.group.trim()).small().weak());
                    }
                }
                let running = self.job.as_ref().is_some_and(|j| j.id == p.id) || self.elsewhere.contains(&p.id);
                let (text, colour) = match self.last.get(&p.id) {
                    _ if running => ("Working…".to_owned(), None),
                    None => ("Never run".to_owned(), None),
                    Some(r) => {
                        let t = match r.status {
                            Status::Ok => Tone::Good,
                            Status::Failed => Tone::Bad,
                            _ => Tone::Warn,
                        };
                        (format!("{}, {}", r.status.label(), ago(r.started)), Some(tone(ui, t)))
                    }
                };
                if profile_row(ui, p, self.selected.as_ref() == Some(&p.id), &text, colour).clicked() && self.editor.is_none() {
                    choose = Some(p.id.clone());
                }
            }
        });
        if choose.is_some() {
            self.select(choose);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // Always in the same place, whether or not there's something to stop.
            let can_stop = self.job.as_ref().is_some_and(|j| j.stoppable && !j.progress.meter.cancel.load(Ordering::Relaxed));
            if ui.add_enabled(can_stop, egui::Button::new("Stop").min_size(vec2(70.0, 26.0))).clicked()
                && let Some(j) = &self.job
            {
                j.progress.meter.cancel.store(true, Ordering::Relaxed);
                self.queue.clear();
            }
            let Some(job) = &self.job else {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let (text, bad) = &self.message;
                    let colour = if *bad { tone(ui, Tone::Bad) } else { palette(ui).text };
                    ui.add(egui::Label::new(RichText::new(text).color(colour)).truncate()).on_hover_text(text);
                });
                return;
            };
            let pr = &job.progress;
            let (done, total) = (pr.done.load(Ordering::Relaxed), pr.total.load(Ordering::Relaxed));
            let (bytes, all) = (pr.meter.bytes.load(Ordering::Relaxed), pr.total_bytes.load(Ordering::Relaxed));
            let part = if all > 0 { bytes as f32 / all as f32 } else { done as f32 / total.max(1) as f32 };
            let bar = egui::ProgressBar::new(if total > 0 { part.min(1.0) } else { 0.0 }).desired_width(220.0).desired_height(8.0);
            ui.add(bar);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let stage = if pr.meter.cancel.load(Ordering::Relaxed) { "Stopping after the current files".to_owned() } else { pr.stage_name() };
                let detail = if total > 0 {
                    format!("{done} of {total}, {} of {}", size(bytes), size(all))
                } else {
                    match pr.meter.seen.load(Ordering::Relaxed) {
                        0 => String::new(),
                        n => format!("{n} items"),
                    }
                };
                ui.add(egui::Label::new(format!("{}: {stage}  {detail}", self.name(&job.id))).truncate());
            });
        });
    }

    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.add_space(ui.available_height() * 0.25);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("Keep a second copy of what matters").size(24.0).strong());
            ui.add_space(6.0);
            ui.label(
                RichText::new("A profile says which two folders to keep together, and how. You can preview every change before it's made.").weak(),
            );
            ui.add_space(16.0);
            if ui.add(primary(ui, "New profile", 160.0)).clicked() {
                self.edit(Profile::default());
            }
        });
    }

    fn profile_view(&mut self, ui: &mut egui::Ui) {
        let Some(p) = self.current().cloned() else { return };
        let ctx = ui.ctx().clone();
        let idle = self.job.is_none() && self.queue.is_empty();
        ui.horizontal(|ui| {
            ui.label(RichText::new(&p.name).size(22.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, tip) = match &self.preview {
                    Some(pre) if pre.restore => ("Restore", "Carry out the changes listed below"),
                    Some(_) => ("Run", "Carry out the changes listed below"),
                    None => ("Run", "Run this profile now"),
                };
                let nothing = self.preview.as_ref().is_some_and(|pre| pre.items.iter().all(|i| matches!(i.action, Action::Skip | Action::Conflict)));
                let button = primary(ui, label, 100.0);
                if ui.add_enabled(idle && !nothing, button).on_hover_text(tip).clicked() {
                    match self.preview.as_ref().map(Prepared::alarm) {
                        Some(Some(why)) => self.ask = Some(Ask::Alarm(why)),
                        Some(None) => self.run_preview(&ctx),
                        None => self.start_run(&ctx, &p.id),
                    }
                }
                if ui.add_enabled(idle, wide("Preview")).on_hover_text("Show what would change, without changing anything").clicked() {
                    self.start_preview(&ctx, false);
                }
                if ui.add_enabled(idle, wide("Edit")).clicked() {
                    self.edit(p.clone());
                }
            });
        });
        let arrow = if p.mode == Mode::Sync { "↔" } else { "→" };
        ui.add(egui::Label::new(format!("{}   {arrow}   {}", p.left.path, p.right.path)).truncate());
        let mut facts = vec![p.mode.label().to_owned(), p.schedule.describe()];
        if p.encrypt {
            facts.push("Encrypted".into());
        }
        if p.compress {
            facts.push("Compressed".into());
        }
        if p.versions {
            facts.push("Keeps old versions".into());
        }
        if p.on_change {
            facts.push("Runs on changes".into());
        }
        if p.on_mount {
            facts.push("Runs when the drive connects".into());
        }
        if p.on_login {
            facts.push("Runs at login".into());
        }
        if p.waits_for_program() {
            facts.push(format!("Runs with {}", p.program.trim()));
        }
        ui.label(RichText::new(facts.join("  ·  ")).weak());
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            for (t, label) in [(Tab::Changes, "Changes"), (Tab::Versions, "Old versions"), (Tab::History, "History")] {
                if ui.add(egui::Button::selectable(self.tab == t, label).min_size(vec2(110.0, 28.0))).clicked() {
                    self.tab = t;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled(
                    self.tab != Tab::History,
                    egui::TextEdit::singleline(&mut self.search).hint_text("Filter by name").desired_width(200.0),
                );
            });
        });
        ui.add_space(8.0);
        match self.tab {
            Tab::Changes => self.changes(ui, &p),
            Tab::Versions => self.versions_view(ui, &p, idle),
            Tab::History => self.history_view(ui),
        }
    }

    fn changes(&mut self, ui: &mut egui::Ui, p: &Profile) {
        let Some(pre) = &mut self.preview else {
            let text =
                if self.job.is_some() { "Working…" } else { "Choose Preview to see what would change. Nothing is touched until you choose Run." };
            return centred(ui, text);
        };
        summary(ui, pre);
        if !pre.warnings.is_empty() {
            let title = format!("{} warnings", pre.warnings.len());
            egui::CollapsingHeader::new(RichText::new(title).color(tone(ui, Tone::Warn))).id_salt("warnings").show(ui, |ui| {
                lines(ui, "warning-list", &pre.warnings, 130.0);
            });
        }
        if pre.items.is_empty() {
            let archive = "Nothing has changed since the newest archive, so there's no need for another.";
            return centred(ui, if p.mode == Mode::Archive { archive } else { "Both sides match. There's nothing to do." });
        }
        let needle = self.search.to_lowercase();
        let rows: Vec<usize> = (0..pre.items.len()).filter(|&i| needle.is_empty() || pre.items[i].path.to_lowercase().contains(&needle)).collect();
        let mut decide = None;
        let mut look = None;
        let restore = pre.restore;
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(132.0))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(150.0))
            .column(Column::exact(150.0))
            .column(Column::initial(200.0).at_least(80.0).clip(true))
            .header(24.0, |mut h| {
                for t in ["Action", "Name", "Left", "Right", "Why"] {
                    h.col(|ui| {
                        ui.label(RichText::new(t).weak());
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, rows.len(), |mut row| {
                    let n = rows[row.index()];
                    let i = &pre.items[n];
                    row.col(|ui| {
                        let (text, colour) = action_label(ui, i.action);
                        let options = choices(i, p.mode, restore);
                        ui.add_enabled_ui(options.len() > 1, |ui| {
                            egui::ComboBox::from_id_salt(n).selected_text(RichText::new(text).color(colour)).width(120.0).show_ui(ui, |ui| {
                                for a in options {
                                    let (text, colour) = action_label(ui, a);
                                    if ui.selectable_label(a == i.action, RichText::new(text).color(colour)).clicked() {
                                        decide = Some((n, a));
                                    }
                                }
                            });
                        });
                    });
                    row.col(|ui| {
                        let name = match &i.from {
                            Some(from) => format!("{}  (was {from})", i.path),
                            None if i.is_dir() => format!("{}/", i.path),
                            None => i.path.clone(),
                        };
                        let file = !i.is_dir() && !i.clash() && i.action != Action::Move(Side::Right) && i.action != Action::Move(Side::Left);
                        let label = ui.add_enabled(
                            file || i.is_dir(),
                            egui::Label::new(&name).truncate().sense(if file { Sense::click() } else { Sense::hover() }),
                        );
                        if label.on_hover_text(if file { format!("{name}\nClick to compare both sides") } else { name.clone() }).clicked() {
                            look = Some(n);
                        }
                    });
                    for e in [&i.left, &i.right] {
                        row.col(|ui| {
                            ui.label(RichText::new(describe(e.as_ref())).weak());
                        });
                    }
                    row.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(i.why).weak()).truncate()).on_hover_text(i.why);
                    });
                });
            });
        if let Some((n, a)) = decide {
            set_action(&mut pre.items, n, a);
        }
        if let (Some(n), None) = (look, &self.job) {
            let (i, left, right) = (pre.items[n].clone(), pre.stores.left.clone(), pre.stores.right.clone());
            let ctx = ui.ctx().clone();
            self.start(&ctx, &p.id, false, move |_| {
                let rows = compare::files(&i.path, [(&left, i.left.as_ref()), (&right, i.right.as_ref())]);
                Outcome::Compared(i.path, rows)
            });
        }
    }

    fn versions_view(&mut self, ui: &mut egui::Ui, p: &Profile, idle: bool) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let folder = p.mode != Mode::Archive;
            if ui.add_enabled(idle && folder, wide("Load list")).clicked() {
                self.load_versions(&ctx);
            }
            let tip = "Preview copying the whole backup to the source, for example onto a new computer";
            if ui
                .add_enabled(idle && folder && p.mode != Mode::Sync && !p.left.is_mailbox(), egui::Button::new("Restore everything…"))
                .on_hover_text(tip)
                .clicked()
            {
                self.start_preview(&ctx, true);
            }
            let local = !p.remote_engine();
            let tip = "Read every file at the destination and report any whose contents went bad since the last check";
            if ui.add_enabled(idle && local, egui::Button::new("Check for damage")).on_hover_text(tip).clicked() {
                let (dirs, p) = (self.dirs.clone(), p.clone());
                self.start(&ctx, &p.id.clone(), true, move |pr| Outcome::Ran(run::check(&dirs, &p, pr)));
            }
        });
        ui.add_space(6.0);
        let Some(versions) = &self.versions else {
            let text = if p.mode == Mode::Archive {
                "Each archive is an ordinary zip file in the destination folder. Open it with any archive program."
            } else if p.versions {
                "Files that a run replaces or deletes are kept here, so you can get them back."
            } else {
                "This profile doesn't keep old versions. You can turn that on under Edit."
            };
            return centred(ui, text);
        };
        if versions.is_empty() {
            return centred(ui, "There are no old versions yet.");
        }
        let needle = self.search.to_lowercase();
        let rows: Vec<&Version> = versions.iter().filter(|v| needle.is_empty() || v.path.to_lowercase().contains(&needle)).collect();
        let mut ask = None;
        TableBuilder::new(ui)
            .striped(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(100.0))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(150.0))
            .column(Column::exact(90.0))
            .column(Column::exact(60.0))
            .header(24.0, |mut h| {
                for t in ["", "Name", "Replaced or deleted", "Size", "Side"] {
                    h.col(|ui| {
                        ui.label(RichText::new(t).weak());
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, rows.len(), |mut row| {
                    let v = rows[row.index()];
                    row.col(|ui| {
                        if ui.add_enabled(idle, egui::Button::new("Restore…").small()).clicked() {
                            ask = Some(Ask::RestoreVersion(Box::new(v.clone())));
                        }
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(&v.path).truncate()).on_hover_text(&v.path);
                    });
                    for text in
                        [v.when.format("%Y-%m-%d %H:%M").to_string(), size(v.entry.size), if v.side == Side::Left { "Left" } else { "Right" }.into()]
                    {
                        row.col(|ui| {
                            ui.label(RichText::new(text).weak());
                        });
                    }
                });
            });
        if ask.is_some() {
            self.ask = ask;
        }
    }

    fn history_view(&mut self, ui: &mut egui::Ui) {
        if self.history.is_empty() {
            return centred(ui, "This profile hasn't run yet.");
        }
        let height = (ui.available_height() * 0.42).max(120.0);
        let mut open = None;
        ui.push_id("runs", |ui| {
            TableBuilder::new(ui)
                .striped(true)
                .cell_layout(Layout::left_to_right(Align::Center))
                .sense(Sense::click())
                .max_scroll_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false])
                .column(Column::exact(140.0))
                .column(Column::exact(130.0))
                .column(Column::exact(90.0))
                .column(Column::remainder().clip(true))
                .body(|body| {
                    body.rows(26.0, self.history.len(), |mut row| {
                        let n = row.index();
                        let r = &self.history[n];
                        row.set_selected(n == self.open_report);
                        row.col(|ui| {
                            ui.add(egui::Label::new(local(r.started)).selectable(false));
                        });
                        row.col(|ui| {
                            let t = match r.status {
                                Status::Ok => Tone::Good,
                                Status::Failed => Tone::Bad,
                                _ => Tone::Warn,
                            };
                            ui.add(egui::Label::new(RichText::new(r.status.label()).color(tone(ui, t))).selectable(false));
                        });
                        row.col(|ui| {
                            let kind = if r.restore {
                                "Restore"
                            } else if r.scheduled {
                                "Scheduled"
                            } else {
                                "By hand"
                            };
                            ui.add(egui::Label::new(RichText::new(kind).weak()).selectable(false));
                        });
                        row.col(|ui| {
                            ui.add(egui::Label::new(r.summary()).selectable(false).truncate());
                        });
                        if row.response().clicked() {
                            open = Some(n);
                        }
                    });
                });
        });
        if let Some(n) = open {
            self.open_report = n;
        }
        ui.add_space(8.0);
        let Some(r) = self.history.get(self.open_report) else { return };
        card(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.label(RichText::new(format!("{}, took {} s", local(r.started), r.seconds)).strong());
            if !r.message.is_empty() {
                ui.label(&r.message);
            }
            let all: Vec<String> = r
                .errors
                .iter()
                .map(|e| format!("Problem: {e}"))
                .chain(r.warnings.iter().map(|w| format!("Warning: {w}")))
                .chain(r.actions.iter().cloned())
                .collect();
            lines(ui, "report", &all, ui.available_height());
        });
    }

    fn editor_view(&mut self, ui: &mut egui::Ui) {
        let Some(ed) = &mut self.editor else { return };
        if let Some((side, slot)) = &ed.picking {
            let done = slot.lock().unwrap().take();
            if let Some(chosen) = done {
                if let Some(path) = chosen {
                    let loc = if *side == Side::Left { &mut ed.profile.left } else { &mut ed.profile.right };
                    loc.path = path.display().to_string();
                }
                ed.picking = None;
            }
        }
        let new = ed.profile.id.is_empty();
        let (mut save, mut cancel, mut delete) = (false, false, false);
        egui::Panel::bottom("editor-buttons").frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 6))).show(ui, |ui| {
            let error = RichText::new(&ed.error).color(tone(ui, Tone::Bad));
            ui.add_sized([ui.available_width(), 20.0], egui::Label::new(error).truncate()).on_hover_text(&ed.error);
            ui.horizontal(|ui| {
                if ui.add_enabled(!new && self.job.is_none(), egui::Button::new("Delete profile…").min_size(vec2(120.0, 30.0))).clicked() {
                    delete = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    save = ui.add_enabled(self.job.is_none(), primary(ui, "Save", 100.0)).clicked();
                    cancel = ui.add(wide("Cancel")).clicked();
                });
            });
        });
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.label(RichText::new(if new { "New profile" } else { "Edit profile" }).size(22.0).strong());
            ui.add_space(6.0);
            form(ui, ed, self.remotes.as_deref(), &self.mailboxes, &self.shared);
            if std::mem::take(&mut ed.add_remote) {
                self.remote = Some(RemoteForm::default());
            }
        });
        if save {
            self.save_editor();
        } else if cancel {
            self.editor = None;
        } else if delete {
            self.ask = Some(Ask::DeleteProfile);
        }
    }

    fn compare_dialog(&mut self, ctx: &egui::Context) {
        let Some((path, rows)) = &self.compared else { return };
        let mut close = false;
        let area = ctx.content_rect().size() - vec2(80.0, 90.0);
        let response = egui::Modal::new(egui::Id::unique("compare")).show(ctx, |ui| {
            ui.set_width(area.x);
            let changed = rows.iter().filter(|r| !r.same).count();
            ui.horizontal(|ui| {
                ui.label(RichText::new(path).size(17.0).strong());
                ui.label(RichText::new(format!("{changed} different lines")).weak());
            });
            let half = (area.x - 24.0) / 2.0;
            ui.horizontal(|ui| {
                for side in ["Left", "Right"] {
                    ui.add_sized([half, 18.0], egui::Label::new(RichText::new(side).weak()));
                }
            });
            let (old, new) = (tone(ui, Tone::Bad), tone(ui, Tone::Good));
            let height = area.y - 100.0;
            egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, false]).show_rows(
                ui,
                18.0,
                rows.len(),
                |ui, range| {
                    for r in &rows[range] {
                        ui.horizontal(|ui| {
                            for (line, colour) in [(&r.left, old), (&r.right, new)] {
                                let (rect, _) = ui.allocate_exact_size(vec2(half, 18.0), Sense::hover());
                                if !r.same {
                                    ui.painter().rect_filled(rect, 2.0, colour.gamma_multiply(if line.is_some() { 0.18 } else { 0.05 }));
                                }
                                if let Some((n, text)) = line {
                                    let paint = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
                                    let font = egui::FontId::monospace(12.5);
                                    let pal = palette(ui);
                                    paint.text(rect.left_center() + vec2(38.0, 0.0), egui::Align2::RIGHT_CENTER, n, font.clone(), pal.weak);
                                    paint.text(
                                        rect.left_center() + vec2(48.0, 0.0),
                                        egui::Align2::LEFT_CENTER,
                                        text.chars().take(400).collect::<String>(),
                                        font,
                                        pal.text,
                                    );
                                }
                            }
                        });
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| close = ui.add(wide("Close")).clicked());
        });
        if close || response.should_close() {
            self.compared = None;
        }
    }

    fn remote_dialog(&mut self, ctx: &egui::Context) {
        let Some(form) = &mut self.remote else { return };
        let (mut add, mut cancel) = (false, false);
        let idle = self.job.is_none();
        let service = &remotes::SERVICES[form.service];
        form.values.resize(service.fields.len(), String::new());
        let response = egui::Modal::new(egui::Id::unique("remote")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(RichText::new("Add a server or account").size(17.0).strong());
            ui.add_space(6.0);
            ui.add_enabled_ui(!form.busy, |ui| {
                field(ui, "Service", |ui| {
                    egui::ComboBox::from_id_salt("service").selected_text(service.label).width(300.0).height(340.0).show_ui(ui, |ui| {
                        for (n, s) in remotes::SERVICES.iter().enumerate() {
                            if ui.selectable_label(n == form.service, s.label).clicked() && n != form.service {
                                form.service = n;
                                form.values.clear();
                            }
                        }
                    });
                });
                field(ui, "Name", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut form.name).hint_text("What to call it, such as nas").desired_width(300.0))
                });
                // Always five rows, so the buttons stay where they are.
                for n in 0..5 {
                    match (service.fields.get(n), form.values.get_mut(n)) {
                        (Some(f), Some(v)) => field(ui, f.label, |ui| {
                            let hint = if f.needed { "" } else { "Optional" };
                            ui.add(egui::TextEdit::singleline(v).password(f.secret).hint_text(hint).desired_width(300.0))
                        }),
                        _ if n == 0 => field(ui, "", |ui| ui.label("Your web browser opens, so you can sign in there.")),
                        _ => field(ui, "", |ui| ui.label("")),
                    }
                }
            });
            let text = if form.busy { "Connecting…" } else { &form.error };
            let colour = if form.busy { palette(ui).weak } else { tone(ui, Tone::Bad) };
            ui.add_sized([ui.available_width(), 20.0], egui::Label::new(RichText::new(text).color(colour)).truncate()).on_hover_text(text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                add = ui.add_enabled(idle && !form.busy, primary(ui, "Add", 100.0)).clicked();
                cancel = ui.add(wide("Cancel")).clicked();
            });
        });
        if add {
            (form.busy, form.error) = (true, String::new());
            let (service, name, values) = (&remotes::SERVICES[form.service], form.name.trim().to_owned(), form.values.clone());
            let dirs = self.dirs.clone();
            self.start(ctx, "New remote", true, move |pr| {
                let done = if service.id == remotes::DEVICE {
                    devices::add(&dirs, &name, &values)
                } else if matches!(service.id, remotes::MAILBOX | remotes::POP3) {
                    mailbox::add(&dirs, &name, service.id == remotes::POP3, &values)
                } else {
                    remotes::add(service, &name, &values, None, &pr.meter)
                };
                Outcome::RemoteAdded(name, done)
            });
        } else if cancel || response.should_close() && !form.busy {
            if let (true, Some(job)) = (form.busy, &self.job) {
                job.progress.meter.cancel.store(true, Ordering::Relaxed);
            }
            self.remote = None;
        }
    }

    fn places_dialog(&mut self, ctx: &egui::Context) {
        if !self.places {
            return;
        }
        let idle = self.job.is_none();
        let (mut add, mut close) = (false, false);
        let response = egui::Modal::new(egui::Id::unique("places")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(RichText::new("Servers and accounts").size(17.0).strong());
            ui.label(RichText::new("Where profiles can copy to and from, besides folders on this computer.").weak());
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(280.0).min_scrolled_height(280.0).auto_shrink([false, false]).show(ui, |ui| {
                let all = self.devices.iter().chain(self.remotes.iter().flatten()).chain(&self.mailboxes);
                for path in all {
                    ui.horizontal(|ui| {
                        if ui.add_enabled(idle, egui::Button::new("Remove…")).clicked() {
                            self.ask = Some(Ask::RemoveRemote(path.clone()));
                        }
                        ui.label(path);
                        let uses = |p: &&Profile| [&p.left, &p.right].iter().any(|l| belongs(&l.path, path));
                        let used: Vec<&str> = self.profiles.iter().filter(uses).map(|p| p.name.as_str()).collect();
                        if !used.is_empty() {
                            ui.add(egui::Label::new(RichText::new(format!("Used by {}", used.join(", "))).weak()).truncate());
                        }
                    });
                }
                if self.devices.is_empty() && self.mailboxes.is_empty() && self.remotes.iter().flatten().next().is_none() {
                    ui.label(RichText::new("None yet.").weak());
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                add = ui.add_enabled(idle, primary(ui, "Add…", 100.0)).clicked();
                close = ui.add(wide("Close")).clicked();
            });
        });
        if add {
            self.remote = Some(RemoteForm::default());
        }
        // Escape belongs to the dialog on top, if there is one.
        if close || response.should_close() && self.ask.is_none() && self.remote.is_none() {
            self.places = false;
        }
    }

    fn computers_dialog(&mut self, ctx: &egui::Context) {
        let Some(v) = &mut self.computers else { return };
        let (idle, current) = (self.job.is_none(), self.selected.clone().and_then(|id| self.profiles.iter().find(|p| p.id == id)));
        let (mut close, mut refresh, mut changed) = (false, false, false);
        let (mut remove, mut run, mut send) = (None, None, None);
        let response = egui::Modal::new(egui::Id::unique("computers")).show(ctx, |ui| {
            ui.set_width(640.0);
            ui.label(RichText::new("Other computers").size(17.0).strong());
            ui.label(RichText::new("Computers with TwinHold that you can reach with ssh, without typing a password.").weak());
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut v.host).hint_text("anna@laptop").desired_width(220.0));
                ui.add(egui::TextEdit::singleline(&mut v.command).hint_text("twinhold, or its full path there").desired_width(250.0));
                if ui.add_enabled(idle, wide("Add")).clicked() {
                    let c = Computer { host: v.host.trim().into(), command: v.command.trim().into() };
                    match computers::validate(&c) {
                        Err(e) => v.message = (format!("{e:#}"), true),
                        Ok(()) if v.all.iter().any(|x| x.host == c.host) => v.message = (format!("{} is already in the list.", c.host), true),
                        Ok(()) => {
                            v.all.push(c);
                            (v.host, v.command, v.message) = Default::default();
                            (changed, refresh) = (true, true);
                        }
                    }
                }
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(360.0).min_scrolled_height(360.0).auto_shrink([false, false]).show(ui, |ui| {
                for c in &v.all {
                    let found = v.found.get(&c.host);
                    card(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&c.host).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add_enabled(idle, egui::Button::new("Remove")).clicked() {
                                    remove = Some(c.host.clone());
                                }
                                if let Some(p) = current {
                                    let there = matches!(found, Some(Ok(list)) if list.iter().any(|s| s.id == p.id));
                                    let tip = "Its schedule goes along. The folders must exist there too.";
                                    if ui
                                        .add_enabled(
                                            idle && matches!(found, Some(Ok(_))),
                                            egui::Button::new(format!("Copy {} there", p.name)).truncate(),
                                        )
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        send = Some((c.clone(), there));
                                    }
                                }
                            });
                        });
                        match found {
                            None => drop(ui.label(RichText::new("Asking…").weak())),
                            Some(Err(e)) => drop(ui.add(egui::Label::new(RichText::new(e).color(tone(ui, Tone::Bad))).wrap())),
                            Some(Ok(list)) if list.is_empty() => drop(ui.label(RichText::new("No profiles yet.").weak())),
                            Some(Ok(list)) => {
                                for s in list {
                                    ui.horizontal(|ui| {
                                        if ui.add_enabled(idle && !s.running, egui::Button::new("Run").min_size(vec2(60.0, 26.0))).clicked() {
                                            run = Some((c.clone(), s.id.clone()));
                                        }
                                        let (text, t) = match &s.last {
                                            _ if s.running => ("working…".to_owned(), None),
                                            None => ("never run".to_owned(), None),
                                            Some(l) => (
                                                format!("{}, {}. {}", l.status.label(), ago(l.started), l.summary),
                                                Some(match l.status {
                                                    Status::Ok => Tone::Good,
                                                    Status::Failed => Tone::Bad,
                                                    _ => Tone::Warn,
                                                }),
                                            ),
                                        };
                                        let dot = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover()).0.center();
                                        let colour = t.map_or(palette(ui).weak.gamma_multiply(0.5), |t| tone(ui, t));
                                        ui.painter().circle_filled(dot, 4.0, colour);
                                        ui.label(&s.name);
                                        ui.add(egui::Label::new(RichText::new(&text).weak()).truncate())
                                            .on_hover_text(format!("{text}\n{} → {}\n{}", s.left, s.right, s.schedule));
                                    });
                                }
                            }
                        }
                    });
                    ui.add_space(4.0);
                }
            });
            let colour = if v.message.1 { tone(ui, Tone::Bad) } else { palette(ui).text };
            let text = if idle { v.message.0.as_str() } else { "Waiting for an answer…" };
            ui.add_sized([ui.available_width(), 20.0], egui::Label::new(RichText::new(text).color(colour)).truncate()).on_hover_text(text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close = ui.add(wide("Close")).clicked();
                refresh |= ui.add_enabled(idle && !v.all.is_empty(), wide("Refresh")).clicked();
            });
        });
        if let Some(host) = remove {
            v.all.retain(|c| c.host != host);
            changed = true;
        }
        if changed && let Err(e) = computers::save(&self.dirs, &v.all) {
            v.message = (format!("{e:#}"), true);
        }
        if let Some((c, id)) = run {
            self.start(ctx, &c.host.clone(), true, move |pr| Outcome::Elsewhere(computers::run(&c, &id, &pr.meter)));
        } else if let Some((c, there)) = send {
            if there { self.ask = Some(Ask::Send(c)) } else { self.send_profile(ctx, c) }
        } else if refresh {
            self.ask_computers(ctx);
        }
        // Escape belongs to the question on top, if there is one.
        if close || response.should_close() && self.ask.is_none() {
            if let Some(job) = &self.job {
                job.progress.meter.cancel.store(true, Ordering::Relaxed);
            }
            self.computers = None;
        }
    }

    fn mail_dialog(&mut self, ctx: &egui::Context) {
        let Some(form) = &mut self.mail else { return };
        let (mut save, mut test, mut close) = (false, false, false);
        let idle = self.job.is_none();
        let response = egui::Modal::new(egui::Id::unique("mail")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(RichText::new("Email settings").size(17.0).strong());
            ui.label(RichText::new("The mail server TwinHold sends reports through. Each profile chooses when to send one.").weak());
            ui.add_space(6.0);
            let s = &mut form.settings;
            field(ui, "Mail server", |ui| {
                ui.add(egui::TextEdit::singleline(&mut s.server).hint_text("smtp.example.com").desired_width(220.0));
                ui.add(egui::DragValue::new(&mut s.port).range(1..=65535).speed(0.1));
            });
            field(ui, "Encryption", |ui| {
                for o in mail::Security::ALL {
                    if ui.add(egui::Button::selectable(s.security == o, o.label()).min_size(vec2(90.0, 28.0))).clicked() {
                        s.security = o;
                        s.port = match o {
                            mail::Security::Tls => 465,
                            mail::Security::StartTls => 587,
                            mail::Security::None => 25,
                        };
                    }
                }
            });
            field(ui, "User name", |ui| ui.add(egui::TextEdit::singleline(&mut s.user).desired_width(300.0)));
            field(ui, "Password", |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut form.password).password(true).hint_text("Leave empty to keep the saved one").desired_width(300.0),
                )
            });
            field(ui, "From", |ui| ui.add(egui::TextEdit::singleline(&mut s.from).hint_text("The user name, if empty").desired_width(300.0)));
            field(ui, "To", |ui| ui.add(egui::TextEdit::singleline(&mut s.to).hint_text("me@example.com, you@example.com").desired_width(300.0)));
            let error = RichText::new(&form.error).color(tone(ui, Tone::Bad));
            ui.add_sized([ui.available_width(), 20.0], egui::Label::new(error).truncate());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                save = ui.add(primary(ui, "Save", 100.0)).clicked();
                test = ui.add_enabled(idle, egui::Button::new("Save and test").min_size(vec2(110.0, 30.0))).clicked();
                close = ui.add(wide("Cancel")).clicked();
            });
        });
        if save || test {
            let password = (!form.password.is_empty()).then_some(form.password.as_str());
            if let Err(e) = mail::save(&self.dirs, &form.settings, password) {
                form.error = format!("{e:#}");
                return;
            }
            self.mail = None;
            self.message = ("Saved the email settings".into(), false);
            if test {
                let dirs = self.dirs.clone();
                self.start(ctx, "Test email", false, move |_| {
                    Outcome::Mailed(mail::send(&dirs, "TwinHold test", "Email reports from TwinHold work."))
                });
            }
        } else if close || response.should_close() {
            self.mail = None;
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(ask) = &self.ask else { return };
        let (title, text, button) = match ask {
            Ask::Alarm(why) => ("This would change a lot", why.clone(), "Run anyway"),
            Ask::DeleteProfile => (
                "Delete this profile?",
                "Its settings, schedule and history are removed. The files on both sides stay as they are. An encrypted copy can only be opened again with its password.".into(),
                "Delete",
            ),
            Ask::RestoreVersion(v) => (
                "Restore this version?",
                format!("{}\nas it was before {}.\n\nIf there's a file there now, it's kept as an old version.", v.path, v.when.format("%Y-%m-%d %H:%M")),
                "Restore",
            ),
            Ask::Send(c) => (
                "Replace the profile there?",
                format!("{} already has a profile with this id. Its settings and schedule are replaced by the ones from this computer.", c.host),
                "Replace",
            ),
            Ask::RemoveRemote(path) => (
                "Remove this server or account?",
                format!("{path}\nIts settings and password are removed here, and remotes also for other programs that use rclone. The files there stay, but profiles that use it stop working."),
                "Remove",
            ),
        };
        let (mut yes, mut no) = (false, false);
        let response = egui::Modal::new(egui::Id::unique("ask")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new(title).size(17.0).strong());
            ui.add_space(6.0);
            ui.label(text);
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                yes = ui.add(primary(ui, button, 110.0)).clicked();
                no = ui.add(wide("Cancel")).clicked();
            });
        });
        if yes {
            match self.ask.take() {
                Some(Ask::Alarm(_)) => self.run_preview(ctx),
                Some(Ask::DeleteProfile) => self.delete_profile(),
                Some(Ask::Send(c)) => self.send_profile(ctx, c),
                Some(Ask::RemoveRemote(path)) => self.remove_remote(ctx, path),
                Some(Ask::RestoreVersion(v)) => {
                    if let Some(p) = self.current().cloned() {
                        let dirs = self.dirs.clone();
                        self.start(ctx, &p.id.clone(), false, move |_| Outcome::Restored(run::restore_version(&dirs, &p, &v), v.path.clone()));
                    }
                }
                None => {}
            }
        } else if no || response.should_close() {
            self.ask = None;
        }
    }
}

fn profile_row(ui: &mut egui::Ui, p: &Profile, selected: bool, status: &str, colour: Option<Color32>) -> egui::Response {
    let pal = palette(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &p.name));
    let fill = if selected {
        ui.visuals().selection.bg_fill
    } else if resp.hovered() {
        pal.track
    } else {
        Color32::TRANSPARENT
    };
    let paint = ui.painter().with_clip_rect(rect.shrink2(vec2(8.0, 0.0)));
    ui.painter().rect_filled(rect, 7.0, fill);
    paint.text(rect.left_top() + vec2(10.0, 6.0), egui::Align2::LEFT_TOP, &p.name, egui::FontId::proportional(14.5), pal.text);
    let dot = rect.left_top() + vec2(14.0, 35.0);
    paint.circle_filled(dot, 4.0, colour.unwrap_or(pal.weak.gamma_multiply(0.5)));
    paint.text(dot + vec2(9.0, 0.0), egui::Align2::LEFT_CENTER, format!("{}. {status}", p.mode.label()), egui::FontId::proportional(11.5), pal.weak);
    resp
}

fn form(ui: &mut egui::Ui, ed: &mut Editor, remotes: Option<&[String]>, mailboxes: &[String], shared: &[String]) {
    let p = &mut ed.profile;
    let picking = ed.picking.is_some();
    let mut add_remote = false;
    let mut pick = None;
    section(ui, "What to do", |ui| {
        field(ui, "Name", |ui| ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(280.0)));
        field(ui, "Group", |ui| ui.add(egui::TextEdit::singleline(&mut p.group).hint_text("Optional").desired_width(280.0)));
        field(ui, "Type", |ui| {
            for m in Mode::ALL {
                ui.add_space(0.0);
                if ui.add(egui::Button::selectable(p.mode == m, m.label()).min_size(vec2(90.0, 28.0))).clicked() {
                    p.mode = m;
                }
            }
        });
        field(ui, "", |ui| ui.label(RichText::new(p.mode.explain()).weak()));
    });
    let (a, b) = if p.mode == Mode::Sync { ("Left folder", "Right folder") } else { ("Source", "Destination") };
    section(ui, "Where", |ui| {
        for (side, label) in [(Side::Left, a), (Side::Right, b)] {
            let loc = if side == Side::Left { &mut p.left } else { &mut p.right };
            field(ui, label, |ui| {
                let width = (ui.available_width() - 210.0).max(160.0);
                ui.add(egui::TextEdit::singleline(&mut loc.path).hint_text("/folder or remote:folder").desired_width(width));
                if ui.add_enabled(!picking, egui::Button::new("Browse…")).clicked() {
                    pick = Some((side, loc.local()));
                }
                let mail = if side == Side::Left { mailboxes } else { &[] };
                egui::ComboBox::from_id_salt(label).selected_text("Remotes").width(90.0).show_ui(ui, |ui| {
                    for r in shared.iter().chain(remotes.unwrap_or_default()).chain(mail) {
                        if ui.selectable_label(loc.path.starts_with(r.as_str()), r).clicked() {
                            loc.path.clone_from(r);
                        }
                    }
                    if ui.selectable_label(false, "Add a server or account…").clicked() {
                        add_remote = true;
                    }
                });
            });
        }
        let hint = match remotes {
            None => "Add another computer under Remotes. Install rclone to use SFTP, cloud storage or encryption.",
            Some([]) => "For another computer, SFTP, S3, Google Drive and others, add a server or account under Remotes.",
            Some(_) => "Remotes are the servers and accounts set up in rclone. Type the folder after the colon.",
        };
        field(ui, "", |ui| ui.label(RichText::new(hint).weak()));
        field(ui, "", |ui| {
            let names = "{date}, {year}, {month}, {day}, {hour}, {week}, {weekday}, {computer}, {user}";
            ui.label(RichText::new("A path can hold {date}, {weekday}, {computer} and more.").weak()).on_hover_text(names)
        });
        let zip = p.mode == Mode::Archive;
        field(ui, "Encryption", |ui| {
            let tip = if zip {
                "Files in the archive are encrypted with AES-256. Their names stay readable"
            } else {
                "Files and names are encrypted in rclone's crypt format before they reach this folder"
            };
            ui.add_enabled(remotes.is_some() || zip || p.encrypt, egui::Checkbox::new(&mut p.encrypt, format!("Encrypt the {}", b.to_lowercase())))
                .on_hover_text(tip);
        });
        field(ui, "Compression", |ui| {
            let tip = "Files are stored in rclone's compressed format, which only rclone and TwinHold can read back";
            ui.add_enabled(
                (remotes.is_some() || p.compress) && !zip,
                egui::Checkbox::new(&mut p.compress, format!("Compress the {}", b.to_lowercase())),
            )
            .on_hover_text(tip)
            .on_disabled_hover_text(if zip { "Archives are always compressed" } else { "Needs rclone" });
        });
        field(ui, "Password", |ui| {
            let hint = if ed.has_password { "Saved. Leave empty to keep" } else { "Password" };
            let typed = p.encrypt && p.password_command.trim().is_empty();
            ui.add_enabled(typed, egui::TextEdit::singleline(&mut ed.password).password(true).hint_text(hint).desired_width(200.0));
            ui.add_enabled(typed, egui::TextEdit::singleline(&mut ed.again).password(true).hint_text("Again").desired_width(200.0));
        });
        field(ui, "or a command", |ui| {
            let hint = "One that prints the password, such as: pass show backup";
            ui.add_enabled(p.encrypt, egui::TextEdit::singleline(&mut p.password_command).code_editor().hint_text(hint).desired_width(410.0));
        });
        field(ui, "", |ui| {
            ui.label(RichText::new("Write the password down somewhere safe. Without it, the encrypted files can't be recovered.").weak())
        });
    });
    section(ui, "When", |ui| {
        schedule_fields(ui, &mut p.schedule);
        field(ui, "Also run", |ui| {
            ui.checkbox(&mut p.on_change, "when files change, after");
            ui.add_enabled(p.on_change, egui::DragValue::new(&mut p.change_delay).range(2..=3600).suffix(" s"));
            ui.label("of quiet");
        });
        field(ui, "", |ui| {
            ui.checkbox(&mut p.on_mount, "when its drive is connected");
            ui.checkbox(&mut p.on_login, "when I log in");
        });
        field(ui, "", |ui| {
            ui.label("with the program");
            ui.add(egui::TextEdit::singleline(&mut p.program).hint_text("Such as firefox").desired_width(170.0));
            ui.checkbox(&mut p.on_start, "when it starts");
            ui.checkbox(&mut p.on_exit, "when it closes");
        });
        field(ui, "Allowed hours", |ui| {
            ui.add(egui::DragValue::new(&mut p.from_hour).range(0..=23).custom_formatter(|n, _| format!("{n:02}:00")));
            ui.label("to");
            ui.add(egui::DragValue::new(&mut p.to_hour).range(0..=23).custom_formatter(|n, _| format!("{n:02}:00")));
            ui.label(RichText::new(if p.from_hour == p.to_hour { "Any time" } else { "Automatic runs wait outside these hours" }).weak());
        });
        field(ui, "Wait for", |ui| {
            ui.label("network");
            ui.add(egui::TextEdit::singleline(&mut p.network).hint_text("Any").desired_width(170.0));
            if ui.button("Use this one").on_hover_text("The network this computer is connected to now").clicked()
                && let Some(n) = conditions::networks().into_iter().next()
            {
                p.network = n;
            }
            ui.checkbox(&mut p.on_mains, "mains power");
        });
        field(ui, "", |ui| {
            ui.label("nobody using the computer for");
            ui.add(
                egui::DragValue::new(&mut p.idle_minutes)
                    .range(0..=600)
                    .custom_formatter(|n, _| if n == 0.0 { "Don't wait".into() } else { format!("{n} min") }),
            );
        });
        field(ui, "Afterwards", |ui| {
            egui::ComboBox::from_id_salt("power").selected_text(p.power.label()).width(220.0).show_ui(ui, |ui| {
                for o in Power::ALL {
                    ui.selectable_value(&mut p.power, o, o.label());
                }
            });
            ui.label(RichText::new("after daily, weekly or repeated runs").weak());
        });
        field(ui, "Email me", |ui| {
            egui::ComboBox::from_id_salt("email").selected_text(p.email.label()).width(220.0).show_ui(ui, |ui| {
                for e in Email::ALL {
                    ui.selectable_value(&mut p.email, e, e.label());
                }
            });
        });
    });
    section(ui, "Safety", |ui| {
        field(ui, "Old versions", |ui| {
            ui.checkbox(&mut p.versions, "Keep files that get replaced or deleted");
        });
        field(ui, "", |ui| {
            ui.add_enabled(
                p.versions,
                egui::DragValue::new(&mut p.keep_versions)
                    .range(0..=10_000)
                    .custom_formatter(|n, _| if n == 0.0 { "All".into() } else { format!("{n}") }),
            );
            ui.label("versions of each file, for");
            ui.add_enabled(
                p.versions,
                egui::DragValue::new(&mut p.keep_days)
                    .range(0..=36_500)
                    .custom_formatter(|n, _| if n == 0.0 { "any number of".into() } else { format!("{n}") }),
            );
            ui.label("days");
        });
        field(ui, "Stop if over", |ui| {
            ui.add(
                egui::DragValue::new(&mut p.max_change_percent)
                    .range(0..=100)
                    .custom_formatter(|n, _| if n == 0.0 { "Off".into() } else { format!("{n}%") }),
            );
            ui.label("of the files on a side would be replaced or deleted");
        });
        field(ui, "Conflicts", |ui| {
            ui.add_enabled_ui(p.mode == Mode::Sync, |ui| {
                egui::ComboBox::from_id_salt("conflict").selected_text(p.conflict.label()).width(220.0).show_ui(ui, |ui| {
                    for c in Conflict::ALL {
                        ui.selectable_value(&mut p.conflict, c, c.label());
                    }
                });
            });
            ui.label(RichText::new("when a file changed on both sides of a sync").weak());
        });
        field(ui, "Checks", |ui| {
            ui.checkbox(&mut p.verify, "Read every copy back and compare it").on_hover_text("Slower. Remotes are always checked by rclone.");
            ui.checkbox(&mut p.compare_content, "Compare contents, not just size and date")
                .on_hover_text("Reads every file on both sides on every run");
        });
        field(ui, "Files in use", |ui| {
            ui.add_enabled(
                matches!(p.mode, Mode::Backup | Mode::Mirror | Mode::Archive) || p.snapshot,
                egui::Checkbox::new(&mut p.snapshot, "Copy from a snapshot of the source"),
            )
            .on_hover_text("For sources on btrfs. It needs permission to make snapshots, which the user guide explains");
        });
    });
    section(ui, "Speed", |ui| {
        field(ui, "Renames", |ui| {
            ui.checkbox(&mut p.detect_moves, "Move files that were renamed, instead of copying them again")
                .on_hover_text("For mirrors and syncs between folders on this computer")
        });
        field(ui, "Fast backup", |ui| {
            let tip = "The destination is still looked through once a week, and every file is checked before it's replaced";
            ui.add_enabled(
                p.mode != Mode::Sync,
                egui::Checkbox::new(&mut p.fast, "Remember what the destination holds instead of looking through it"),
            )
            .on_hover_text(tip);
        });
        field(ui, "Large files", |ui| {
            ui.checkbox(&mut p.delta, "Only write the parts that changed")
                .on_hover_text("On btrfs and XFS destinations. Old versions then share what stayed the same")
        });
        field(ui, "At once", |ui| {
            ui.add(egui::DragValue::new(&mut p.workers).range(1..=32));
            ui.label("files");
        });
        field(ui, "Speed limit", |ui| {
            ui.add(
                egui::DragValue::new(&mut p.speed_limit)
                    .range(0..=10_000_000)
                    .speed(50)
                    .custom_formatter(|n, _| if n == 0.0 { "None".into() } else { format!("{n} kB/s") }),
            );
        });
    });
    section(ui, "Leave out", |ui| {
        field(ui, "Patterns", |ui| ui.add(egui::TextEdit::multiline(&mut p.exclude).code_editor().desired_rows(4).desired_width(340.0)));
        field(ui, "", |ui| ui.label(RichText::new("One per line, as in .gitignore: *.tmp, node_modules/, /only-at-the-top").weak()));
        field(ui, "Files over", |ui| {
            ui.add(
                egui::DragValue::new(&mut p.max_size_mb)
                    .range(0..=100_000_000)
                    .custom_formatter(|n, _| if n == 0.0 { "No limit".into() } else { format!("{n} MB") }),
            );
        });
    });
    section(ui, "Extras", |ui| {
        field(ui, "Command before", |ui| ui.add(egui::TextEdit::singleline(&mut p.before).code_editor().desired_width(420.0)));
        field(ui, "Command after", |ui| ui.add(egui::TextEdit::singleline(&mut p.after).code_editor().desired_width(420.0)));
        field(ui, "Script", |ui| {
            let hint = "fn decide(file) {\n    if file.name.ends_with(\".iso\") { \"skip\" }\n}";
            ui.add(egui::TextEdit::multiline(&mut p.script).code_editor().hint_text(hint).desired_rows(4).desired_width(420.0));
        });
        field(ui, "", |ui| {
            ui.label(RichText::new("Decides file by file: return \"skip\", \"left\", \"right\", \"both\", or nothing to keep the plan.").weak())
        });
        field(ui, "Notifications", |ui| ui.checkbox(&mut p.notify_success, "Also tell me when a scheduled run goes well"));
    });
    ed.add_remote = add_remote;
    if let Some((side, at)) = pick {
        let slot = Arc::new(Mutex::new(None));
        ed.picking = Some((side, slot.clone()));
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new();
            if let Some(at) = at.filter(|a| a.is_dir()) {
                d = d.set_directory(at);
            }
            *slot.lock().unwrap() = Some(d.pick_folder());
            ctx.request_repaint();
        });
    }
}

fn schedule_fields(ui: &mut egui::Ui, s: &mut Schedule) {
    let (hour, minute) = match *s {
        Schedule::Daily { hour, minute } | Schedule::Weekly { hour, minute, .. } => (hour, minute),
        _ => (18, 0),
    };
    let options = [Schedule::Never, Schedule::Minutes { n: 60 }, Schedule::Daily { hour, minute }, Schedule::Weekly { day: 6, hour, minute }];
    field(ui, "Run", |ui| {
        for (o, label) in options.into_iter().zip(["By hand", "Repeatedly", "Daily", "Weekly"]) {
            let now = std::mem::discriminant(s) == std::mem::discriminant(&o);
            if ui.add(egui::Button::selectable(now, label).min_size(vec2(90.0, 28.0))).clicked() && !now {
                *s = o;
            }
        }
    });
    field(ui, "", |ui| {
        if let Schedule::Weekly { day, .. } = s {
            egui::ComboBox::from_id_salt("day").selected_text(DAYS[usize::from(*day % 7)]).show_ui(ui, |ui| {
                for (n, name) in (0u8..).zip(DAYS) {
                    ui.selectable_value(day, n, name);
                }
            });
        }
        match s {
            Schedule::Never => {
                ui.label(RichText::new("Only when you start it.").weak());
            }
            Schedule::Minutes { n } => {
                ui.label("Every");
                ui.add(egui::DragValue::new(n).range(5..=10_080));
                ui.label("minutes");
            }
            Schedule::Daily { hour, minute } | Schedule::Weekly { hour, minute, .. } => {
                ui.label("at");
                ui.add(egui::DragValue::new(hour).range(0..=23).custom_formatter(|n, _| format!("{n:02}")));
                ui.label(":");
                ui.add(egui::DragValue::new(minute).range(0..=59).custom_formatter(|n, _| format!("{n:02}")));
                ui.label(RichText::new("If the computer is off then, it runs when you're next logged in.").weak());
            }
        }
    });
}

fn section<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) {
    card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).strong());
        ui.add_space(2.0);
        add(ui);
    });
    ui.add_space(8.0);
}

fn field<R>(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> R) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(120.0, 26.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(120.0);
            ui.label(label);
        });
        add(ui);
    });
}

fn primary(ui: &egui::Ui, text: &str, width: f32) -> egui::Button<'static> {
    let accent = palette(ui).accent;
    egui::Button::new(RichText::new(text).color(theme::text_on(accent)).strong()).fill(accent).min_size(vec2(width, 30.0))
}

fn wide(text: &str) -> egui::Button<'static> {
    egui::Button::new(text.to_owned()).min_size(vec2(90.0, 30.0))
}

fn centred(ui: &mut egui::Ui, text: &str) {
    ui.add_space(ui.available_height() * 0.3);
    ui.vertical_centered(|ui| ui.label(RichText::new(text).weak()));
}

/// A long list of text lines, only laying out the visible ones.
fn lines(ui: &mut egui::Ui, id: &str, all: &[String], height: f32) {
    let row = ui.text_style_height(&egui::TextStyle::Body);
    egui::ScrollArea::vertical().id_salt(id).max_height(height).auto_shrink([false, true]).show_rows(ui, row, all.len(), |ui, range| {
        for l in &all[range] {
            ui.add(egui::Label::new(l).truncate()).on_hover_text(l);
        }
    });
}

fn summary(ui: &mut egui::Ui, pre: &Prepared) {
    let count = |f: &dyn Fn(&Item) -> bool| pre.items.iter().filter(|i| !i.is_dir() && f(i)).count();
    let copy = count(&|i| matches!(i.action, Action::Copy(_) | Action::KeepBoth));
    let moves = count(&|i| matches!(i.action, Action::Move(_)));
    let delete = count(&|i| matches!(i.action, Action::Delete(_)));
    let decide = pre.items.iter().filter(|i| i.action == Action::Conflict).count();
    let bytes = pre.items.iter().map(Item::bytes).sum();
    ui.horizontal(|ui| {
        if pre.restore {
            ui.label(RichText::new("Restoring from the backup:").strong());
        }
        ui.label(format!("{copy} to copy ({})", size(bytes)));
        ui.label("·");
        ui.label(format!("{moves} to move"));
        ui.label("·");
        ui.label(RichText::new(format!("{delete} to delete")).color(if delete > 0 { tone(ui, Tone::Bad) } else { palette(ui).text }));
        ui.label("·");
        ui.label(RichText::new(format!("{decide} to decide")).color(if decide > 0 { tone(ui, Tone::Warn) } else { palette(ui).text }));
        ui.label("·");
        ui.label(format!("{} already the same", pre.same.len()));
    });
}

fn action_label(ui: &egui::Ui, a: Action) -> (&'static str, Color32) {
    let text = palette(ui).text;
    match a {
        Action::Copy(Side::Right) => ("Copy →", text),
        Action::Copy(Side::Left) => ("← Copy", text),
        Action::Delete(Side::Left) => ("Delete left", tone(ui, Tone::Bad)),
        Action::Delete(Side::Right) => ("Delete right", tone(ui, Tone::Bad)),
        Action::Move(Side::Right) => ("Move →", text),
        Action::Move(Side::Left) => ("← Move", text),
        Action::KeepBoth => ("Keep both", text),
        Action::Conflict => ("Decide…", tone(ui, Tone::Warn)),
        Action::Skip => ("Skip", palette(ui).weak),
    }
}

/// What the user may pick for an item. The plan's own choice is always there.
fn choices(i: &Item, mode: Mode, restore: bool) -> Vec<Action> {
    let mut c = vec![i.planned];
    if i.clash() {
        return c;
    }
    if mode == Mode::Sync && !restore {
        let file = !i.is_dir();
        if i.left.is_some() {
            c.push(Action::Copy(Side::Right));
        }
        if i.right.is_some() {
            c.push(Action::Copy(Side::Left));
        }
        if file && i.left.is_some() && i.right.is_some() {
            c.push(Action::KeepBoth);
        }
    }
    c.push(Action::Skip);
    let mut seen = vec![];
    c.retain(|a| {
        !seen.contains(a) && {
            seen.push(*a);
            true
        }
    });
    c
}

/// Keeps folders and their contents consistent: skipping a folder skips what's in it, and copying
/// something brings along the folders above it.
fn set_action(items: &mut [Item], n: usize, action: Action) {
    items[n].action = action;
    let (path, dir) = (items[n].path.clone(), items[n].is_dir());
    let inside = format!("{path}/");
    let stays = items[n].from.clone().unwrap_or_else(|| path.clone());
    for i in items.iter_mut() {
        if dir && i.path.starts_with(&inside) && !i.clash() {
            let follow = match action {
                Action::Copy(to) if i.on(to.other()).is_some() => Action::Copy(to),
                Action::Skip => Action::Skip,
                _ => i.planned,
            };
            i.action = follow;
        }
        if let Action::Copy(to) = action
            && path.starts_with(&format!("{}/", i.path))
            && i.is_dir()
        {
            i.action = Action::Copy(to);
        }
        // A folder can't be deleted while something in it stays.
        if !matches!(action, Action::Delete(_) | Action::Move(_))
            && matches!(i.action, Action::Delete(_))
            && i.is_dir()
            && stays.starts_with(&format!("{}/", i.path))
        {
            i.action = Action::Skip;
        }
    }
}

/// Whether a profile's path is on this server, account, mailbox or device.
fn belongs(path: &str, to: &str) -> bool {
    path.trim().strip_prefix(to).is_some_and(|rest| to.ends_with(':') || rest.is_empty() || rest.starts_with('/'))
}

fn describe(e: Option<&Entry>) -> String {
    match e {
        None => "-".into(),
        Some(e) => match &e.kind {
            Kind::Dir => "Folder".into(),
            Kind::Link(_) => "Link".into(),
            Kind::File => format!("{}, {}", size(e.size), Local.timestamp_nanos(e.mtime).format("%d %b %Y")),
        },
    }
}

fn local(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn ago(ms: i64) -> String {
    let mins = (Local::now().timestamp_millis() - ms).max(0) / 60_000;
    match mins {
        0 => "just now".into(),
        1..60 => format!("{mins} min ago"),
        60..1440 => format!("{} h ago", mins / 60),
        1440..2880 => "yesterday".into(),
        _ => format!("{} days ago", mins / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, dir: bool) -> Item {
        let e = Entry { kind: if dir { Kind::Dir } else { Kind::File }, size: 1, mtime: 0, mode: 0 };
        Item {
            path: path.into(),
            left: Some(e),
            right: None,
            action: Action::Copy(Side::Right),
            planned: Action::Copy(Side::Right),
            why: "New",
            from: None,
        }
    }

    #[test]
    fn tells_similar_names_apart() {
        assert!(belongs("nas:backup", "nas:") && belongs("device:pc/Docs", "device:pc") && belongs("mailbox:work", "mailbox:work"));
        assert!(!belongs("device:pc2/Docs", "device:pc") && !belongs("mailbox:work2", "mailbox:work"));
    }

    #[test]
    fn keeping_a_file_keeps_its_folder() {
        let gone = |path, dir| Item { action: Action::Delete(Side::Left), planned: Action::Delete(Side::Left), ..item(path, dir) };
        let mut v = vec![gone("a", true), gone("a/x", false), gone("a/y", false)];
        set_action(&mut v, 1, Action::Skip);
        assert_eq!(v.iter().map(|i| i.action).collect::<Vec<_>>(), [Action::Skip, Action::Skip, Action::Delete(Side::Left)]);
    }

    #[test]
    fn decisions_keep_folders_and_contents_together() {
        let mut v = vec![item("a", true), item("a/b", true), item("a/b/c", false), item("ab", false)];
        set_action(&mut v, 0, Action::Skip);
        let actions = |v: &[Item]| v.iter().map(|i| i.action != Action::Skip).collect::<Vec<_>>();
        assert_eq!(actions(&v), [false, false, false, true]);
        set_action(&mut v, 2, Action::Copy(Side::Right));
        assert_eq!(actions(&v), [true, true, true, true]);
    }
}
