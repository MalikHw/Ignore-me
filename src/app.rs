use crate::gamelist::{self, FetchEvent, Game, GameExecutable, Source};
use crate::process::{self, ExeSpec};
use crate::rpc::{self, RpcCommand, RpcEvent};
use eframe::egui::{self, Color32, RichText};
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use std::collections::HashMap;
use std::process::Child;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

const SEARCH_LIMIT: usize = 12;
const MAX_LOG_LINES: usize = 500;

#[derive(Clone, Copy, PartialEq)]
enum LogKind {
    Info,
    Error,
}

#[derive(Default)]
struct Logs(Vec<(LogKind, String)>);

impl Logs {
    fn push(&mut self, kind: LogKind, text: impl Into<String>) {
        self.0.push((kind, text.into()));
        if self.0.len() > MAX_LOG_LINES {
            self.0.remove(0);
        }
    }
    fn info(&mut self, text: impl Into<String>) {
        self.push(LogKind::Info, text);
    }
    fn error(&mut self, text: impl Into<String>) {
        self.push(LogKind::Error, text);
    }
}

/// A game the user added to their list.
struct Entry {
    uid: u64,
    game: Game,
    /// Running dummy processes keyed by executable name.
    /// `None` = running but not owned by us (macOS `open`).
    running: HashMap<String, Option<Child>>,
}

#[derive(Clone, Copy, PartialEq)]
enum RpcState {
    Idle,
    Connecting,
    Connected,
}

#[derive(PartialEq)]
enum Dialog {
    None,
    RpcRisk,
    NoGameSelected,
}

enum Action {
    Add(Game),
    Remove(usize),
    Select(u64),
    Play { idx: usize, exe: String },
    Stop { idx: usize, exe: String },
    Refetch,
    ToggleRpc,
    AcceptRpcRisk,
    CloseDialog,
}

pub struct App {
    games: Vec<Game>,
    source: Option<Source>,
    fetching: bool,
    fetch_rx: Option<Receiver<FetchEvent>>,

    search: String,
    last_search: String,
    results: Vec<usize>,
    matcher: SkimMatcherV2,

    list: Vec<Entry>,
    next_uid: u64,
    selected: Option<u64>,

    rpc_tx: Sender<RpcCommand>,
    rpc_rx: Receiver<RpcEvent>,
    rpc_state: RpcState,
    rpc_game_id: Option<String>,

    dialog: Dialog,
    logs: Logs,
}

fn current_os() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn strip_symbols(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\u{00A9}' | '\u{2122}' | '\u{00AE}')).collect()
}

fn valid_exe_name(name: &str) -> bool {
    !name.chars().any(|c| matches!(c, '>' | '<' | ':' | '"' | '|' | '?' | '*'))
}

/// `bin/win64/game.exe` -> `bin › win64 › game`
fn breadcrumb(name: &str) -> String {
    let mut parts: Vec<&str> = name.split(['\\', '/']).collect();
    let last = parts.pop().unwrap_or("");
    let stem = match last.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => last,
    };
    parts.push(stem);
    parts.join(" › ")
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let (rpc_tx, rpc_rx) = rpc::spawn(move || ctx.request_repaint());

        let mut app = Self {
            games: Vec::new(),
            source: None,
            fetching: false,
            fetch_rx: None,
            search: String::new(),
            last_search: String::new(),
            results: Vec::new(),
            matcher: SkimMatcherV2::default().ignore_case(),
            list: Vec::new(),
            next_uid: 1,
            selected: None,
            rpc_tx,
            rpc_rx,
            rpc_state: RpcState::Idle,
            rpc_game_id: None,
            dialog: Dialog::None,
            logs: Logs::default(),
        };
        app.start_fetch(&cc.egui_ctx);
        app
    }

    // ---- game list ---------------------------------------------------------

    fn start_fetch(&mut self, ctx: &egui::Context) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        let (tx, rx) = channel();
        self.fetch_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            gamelist::fetch_all(|event| {
                let _ = tx.send(event);
                ctx.request_repaint();
            });
        });
    }

    fn poll_fetch(&mut self) {
        let Some(rx) = &self.fetch_rx else { return };
        let mut done = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                FetchEvent::Progress(line) => self.logs.info(line),
                FetchEvent::Done { source, games } => {
                    self.logs.info(format!("Using game list from {}. {} entries.", source.label(), games.len()));
                    self.games = games;
                    self.source = Some(source);
                    self.last_search.clear(); // force re-search against the new list
                    done = true;
                }
            }
        }
        if done {
            self.fetching = false;
            self.fetch_rx = None;
        }
    }

    fn update_search(&mut self) {
        if self.search == self.last_search {
            return;
        }
        self.last_search = self.search.clone();
        self.results.clear();
        let query = strip_symbols(self.search.trim());
        if query.is_empty() {
            return;
        }
        // name weighs most, then aliases, then executable names (same priorities as before).
        let mut scored: Vec<(i64, usize)> = Vec::new();
        for (i, g) in self.games.iter().enumerate() {
            // Weighted best score across name (1.0), aliases (0.7) and executables (0.4).
            let mut best: Option<i64> = None;
            let mut consider = |score: Option<i64>, weight: f64| {
                if let Some(s) = score {
                    let weighted = (s as f64 * weight) as i64;
                    best = Some(best.map_or(weighted, |b| b.max(weighted)));
                }
            };
            consider(self.matcher.fuzzy_match(&strip_symbols(&g.name), &query), 1.0);
            for alias in &g.aliases {
                consider(self.matcher.fuzzy_match(&strip_symbols(alias), &query), 0.7);
            }
            for exe in &g.executables {
                consider(self.matcher.fuzzy_match(&exe.name, &query), 0.4);
            }
            if let Some(score) = best {
                scored.push((score, i));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        self.results = scored.into_iter().take(SEARCH_LIMIT).map(|(_, i)| i).collect();
    }

    // ---- actions -----------------------------------------------------------

    fn selected_idx(&self) -> Option<usize> {
        let uid = self.selected?;
        self.list.iter().position(|e| e.uid == uid)
    }

    fn reap_children(&mut self) {
        for entry in &mut self.list {
            entry.running.retain(|_, child| match child {
                Some(c) => matches!(c.try_wait(), Ok(None)),
                None => true,
            });
        }
    }

    fn apply(&mut self, action: Action, ctx: &egui::Context) {
        match action {
            Action::Add(game) => {
                if !self.list.iter().any(|e| e.game.id == game.id) {
                    let uid = self.next_uid;
                    self.next_uid += 1;
                    self.list.push(Entry { uid, game, running: HashMap::new() });
                }
                self.search.clear();
            }
            Action::Remove(idx) => {
                if idx < self.list.len() {
                    let removed = self.list.remove(idx);
                    if self.selected == Some(removed.uid) {
                        self.selected = None;
                    }
                }
            }
            Action::Select(uid) => self.selected = Some(uid),
            Action::Refetch => self.start_fetch(ctx),
            Action::Play { idx, exe } => self.play(idx, &exe),
            Action::Stop { idx, exe } => self.stop(idx, &exe),
            Action::ToggleRpc => match self.rpc_state {
                RpcState::Connecting | RpcState::Connected => {
                    let _ = self.rpc_tx.send(RpcCommand::Disconnect);
                    self.rpc_state = RpcState::Idle;
                    self.rpc_game_id = None;
                }
                RpcState::Idle => {
                    self.dialog = if self.selected_idx().is_some() { Dialog::RpcRisk } else { Dialog::NoGameSelected };
                }
            },
            Action::AcceptRpcRisk => {
                self.dialog = Dialog::None;
                if let Some(idx) = self.selected_idx() {
                    let id = self.list[idx].game.id.clone();
                    self.rpc_state = RpcState::Connecting;
                    self.rpc_game_id = Some(id.clone());
                    let _ = self.rpc_tx.send(RpcCommand::Connect { app_id: id });
                }
            }
            Action::CloseDialog => self.dialog = Dialog::None,
        }
    }

    fn play(&mut self, idx: usize, exe_name: &str) {
        let Some(entry) = self.list.get_mut(idx) else { return };
        let Some(spec) = ExeSpec::from_name(exe_name) else {
            self.logs.error(format!("Refusing unsafe executable path: {exe_name}"));
            return;
        };
        let (id, name) = (entry.game.id.clone(), entry.game.name.clone());

        if !process::is_installed(&id, &spec) {
            match process::install(&id, &spec, &name) {
                Ok(path) => self.logs.info(format!("Dummy game created at {}", path.display())),
                Err(e) => {
                    self.logs.error(format!("Failed to create game: {e}"));
                    return;
                }
            }
        }

        self.logs.info(format!("Playing game: {name}"));
        self.logs.info(format!("Executable: {exe_name}"));
        match process::launch(&id, &spec, &name) {
            Ok(child) => {
                entry.running.insert(exe_name.to_string(), child);
            }
            Err(e) => self.logs.error(format!("Failed to launch game: {e}")),
        }
    }

    fn stop(&mut self, idx: usize, exe_name: &str) {
        let Some(entry) = self.list.get_mut(idx) else { return };
        let Some(spec) = ExeSpec::from_name(exe_name) else { return };
        let mut child = entry.running.remove(exe_name).flatten();
        match process::stop(&spec, child.as_mut()) {
            Ok(()) => {
                self.logs.info(format!("Stopped game process: {}", entry.game.name));
                self.logs.info(format!("Stopped executable: {exe_name}"));
            }
            Err(e) => self.logs.error(format!("Failed to stop game process: {e}")),
        }
    }

    fn poll_rpc(&mut self) {
        while let Ok(event) = self.rpc_rx.try_recv() {
            match event {
                RpcEvent::Connecting { app_id } => self.logs.info(format!("Connecting to Discord RPC as app {app_id}...")),
                RpcEvent::Connected { app_id } => {
                    self.rpc_state = RpcState::Connected;
                    self.logs.info(format!("Connected to Discord RPC as app {app_id}"));
                }
                RpcEvent::Disconnected => self.logs.info("Disconnected from Discord RPC"),
                RpcEvent::Failed(e) => {
                    self.rpc_state = RpcState::Idle;
                    self.rpc_game_id = None;
                    self.logs.error(format!("Discord RPC: {e}"));
                }
            }
        }
    }

    // ---- UI ----------------------------------------------------------------

    fn ui_search(&mut self, ui: &mut egui::Ui, pending: &mut Option<Action>) {
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 130.0).max(100.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search Discord Verified games...")
                    .desired_width(width),
            );
            let label = if self.fetching { "Fetching..." } else { "Refetch Game List" };
            if ui.add_enabled(!self.fetching, egui::Button::new(label)).clicked() {
                *pending = Some(Action::Refetch);
            }
        });

        let status = if self.fetching {
            "Fetching game list...".to_string()
        } else if let Some(source) = self.source {
            format!("{} games loaded from {}", self.games.len(), source.label())
        } else {
            String::new()
        };
        ui.weak(status);

        if self.search.trim().is_empty() {
            return;
        }
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.results.is_empty() {
                ui.weak("No matches.");
                return;
            }
            egui::ScrollArea::vertical().max_height(240.0).id_salt("search_results").show(ui, |ui| {
                for &i in &self.results {
                    let game = &self.games[i];
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.strong(&game.name);
                            ui.weak(format!("ID: {}", game.id));
                            for exe in &game.executables {
                                ui.label(RichText::new(format!("{} ({})", exe.name, exe.os)).monospace().small());
                            }
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Add game to list").clicked() {
                                *pending = Some(Action::Add(game.clone()));
                            }
                        });
                    });
                    ui.separator();
                }
            });
        });
    }

    fn ui_game_list(&mut self, ui: &mut egui::Ui, pending: &mut Option<Action>) {
        ui.heading("Games");
        ui.separator();
        if self.list.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.weak("No games selected. Search and add games from the search bar."));
            return;
        }
        egui::ScrollArea::vertical().id_salt("game_list").show(ui, |ui| {
            for (idx, entry) in self.list.iter().enumerate() {
                let running = !entry.running.is_empty() || self.rpc_game_id.as_deref() == Some(&entry.game.id) && self.rpc_state == RpcState::Connected;
                ui.horizontal(|ui| {
                    if ui.selectable_label(self.selected == Some(entry.uid), &entry.game.name).clicked() {
                        *pending = Some(Action::Select(entry.uid));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if running {
                            ui.colored_label(Color32::from_rgb(74, 190, 110), "Running");
                        } else if ui.small_button("Remove").clicked() {
                            *pending = Some(Action::Remove(idx));
                        }
                    });
                });
            }
        });
    }

    fn ui_actions(&mut self, ui: &mut egui::Ui, pending: &mut Option<Action>) {
        ui.heading("Game Actions");
        ui.separator();

        let selected = self.selected_idx();
        let Some(idx) = selected else {
            ui.weak("Select a game from the left to perform actions.");
            self.ui_rpc_button(ui, pending);
            return;
        };

        let (name, id, aliases, executables, running_names) = {
            let e = &self.list[idx];
            (
                e.game.name.clone(),
                e.game.id.clone(),
                e.game.aliases.clone(),
                e.game.executables.clone(),
                e.running.keys().cloned().collect::<Vec<_>>(),
            )
        };

        ui.label(RichText::new("Name: ").strong());
        ui.label(&name);
        ui.label(RichText::new("ID: ").strong());
        ui.label(&id);
        if !aliases.is_empty() {
            ui.label(RichText::new("Aliases:").strong());
            for alias in &aliases {
                ui.label(RichText::new(format!("• {alias}")).monospace());
            }
        }
        ui.add_space(6.0);
        self.ui_rpc_button(ui, pending);
        ui.separator();

        // Executables for this platform, falling back to all valid ones.
        let os = current_os();
        let valid: Vec<&GameExecutable> = executables.iter().filter(|e| valid_exe_name(&e.name)).collect();
        let for_os: Vec<&GameExecutable> = valid.iter().copied().filter(|e| e.os == os).collect();
        let (shown, fallback) = if for_os.is_empty() { (valid.clone(), !valid.is_empty()) } else { (for_os, false) };

        if cfg!(target_os = "macos") {
            ui.weak("A small game window opens while playing. Discord on macOS usually only detects apps with a visible window.");
        }
        if shown.is_empty() {
            ui.colored_label(
                Color32::YELLOW,
                format!("Discord has not registered any launchable executables for this game, or none are available for your platform ({os})."),
            );
        } else {
            ui.label("Select an executable to launch:");
        }
        if fallback {
            ui.colored_label(
                Color32::from_rgb(230, 160, 40),
                format!("No {os} executable is registered for this game. Using another platform's executable name as a fallback."),
            );
        }

        for exe in shown {
            let is_running = running_names.contains(&exe.name);
            let installed = ExeSpec::from_name(&exe.name).map_or(false, |s| process::is_installed(&id, &s));
            ui.horizontal(|ui| {
                ui.label(RichText::new(&exe.os).small().background_color(ui.visuals().faint_bg_color));
                ui.label(RichText::new(breadcrumb(&exe.name)).monospace().small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if is_running {
                        if ui.button("Stop").clicked() {
                            *pending = Some(Action::Stop { idx, exe: exe.name.clone() });
                        }
                    } else {
                        let label = if installed { "Play" } else { "Install & Play" };
                        if ui.button(label).clicked() {
                            *pending = Some(Action::Play { idx, exe: exe.name.clone() });
                        }
                    }
                });
            });
        }

        ui.separator();
        ui.strong("Status");
        ui.weak("Check Discord to see if it displays that you are playing a game.");
        let playing: Vec<&str> = self
            .list
            .iter()
            .filter(|e| !e.running.is_empty())
            .map(|e| e.game.name.as_str())
            .collect();
        if playing.is_empty() {
            ui.label("Not playing any game");
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label("Currently playing:");
                ui.colored_label(Color32::from_rgb(74, 190, 110), playing.join(", "));
            });
        }
    }

    fn ui_rpc_button(&mut self, ui: &mut egui::Ui, pending: &mut Option<Action>) {
        let label = match self.rpc_state {
            RpcState::Idle => "Test RPC",
            _ => "Disconnect from Discord Gateway",
        };
        if ui.add_sized([ui.available_width(), 28.0], egui::Button::new(label)).clicked() {
            *pending = Some(Action::ToggleRpc);
        }
        if self.rpc_state == RpcState::Connecting {
            ui.weak("Connecting...");
        }
    }

    fn ui_dialog(&mut self, ctx: &egui::Context, pending: &mut Option<Action>) {
        if self.dialog == Dialog::None {
            return;
        }
        egui::Window::new("Notice")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                match self.dialog {
                    Dialog::RpcRisk => {
                        ui.label("This is only a feature in development.");
                        ui.add_space(4.0);
                        ui.label(
                            "It works, but it tricks Discord into thinking you are playing a game by sending an RPC \
                             using the actual game ID, rather than letting Discord detect a running game/application.",
                        );
                        ui.add_space(4.0);
                        ui.label("This may flag your account as suspicious for self-botting.");
                    }
                    Dialog::NoGameSelected => {
                        ui.label("No game selected. Please select a game from the list on the left.");
                    }
                    Dialog::None => {}
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let risk = self.dialog == Dialog::RpcRisk;
                    if ui.button(if risk { "Cancel" } else { "OK" }).clicked() {
                        *pending = Some(Action::CloseDialog);
                    }
                    if risk && ui.button("Accept risk and continue").clicked() {
                        *pending = Some(Action::AcceptRpcRisk);
                    }
                });
            });
    }

    fn ui_log(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Log").default_open(false).show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(140.0).stick_to_bottom(true).id_salt("log").show(ui, |ui| {
                for (kind, text) in &self.logs.0 {
                    let color = if *kind == LogKind::Error { Color32::LIGHT_RED } else { ui.visuals().text_color() };
                    ui.label(RichText::new(text).monospace().small().color(color));
                }
            });
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_fetch();
        self.poll_rpc();
        self.reap_children();
        self.update_search();

        let mut pending: Option<Action> = None;

        egui::TopBottomPanel::bottom("log_panel").show(ctx, |ui| self.ui_log(ui));

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| ui.heading("Discord Quest Completer"));
            ui.add_space(6.0);
            self.ui_search(ui, &mut pending);
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                self.ui_game_list(&mut cols[0], &mut pending);
                egui::ScrollArea::vertical().id_salt("actions").show(&mut cols[1], |ui| {
                    self.ui_actions(ui, &mut pending);
                });
            });
        });

        self.ui_dialog(ctx, &mut pending);

        if let Some(action) = pending {
            self.apply(action, ctx);
        }

        // Poll for exited dummy processes while any are running.
        if self.list.iter().any(|e| !e.running.is_empty()) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }
}
