#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod engine;
mod update;

use eframe::egui::{self, Color32, RichText, ViewportCommand as Cmd};
use engine::Engine;
use librespot::{core::SpotifyUri, playback::{mixer::Mixer, player::PlayerEvent}};
use rand::Rng;
use std::{collections::{HashMap, HashSet}, sync::{Arc, Mutex}, time::{Duration, Instant}};
use tokio::{runtime::Runtime, sync::Semaphore};

#[derive(Default)]
struct State {
    engine: Option<Engine>,
    busy: bool,
    status: String,
    playlists: Vec<(String, String)>,
    view: (String, Vec<SpotifyUri>),
    view_req: String,
    queue: Vec<SpotifyUri>,
    index: usize,
    info: HashMap<SpotifyUri, (String, String, u32)>,
    pending: HashSet<SpotifyUri>,
    playing: bool,
    pos: u32,
    at: Option<Instant>,
    shuffle: bool,
    repeat: bool,
    update: Option<(String, String)>,
}

impl State {
    fn position(&self) -> u32 {
        self.pos + self.at.filter(|_| self.playing).map_or(0, |t| t.elapsed().as_millis() as u32)
    }
    fn play_at(&mut self, i: usize) {
        if let (Some(e), Some(u)) = (&self.engine, self.queue.get(i)) {
            self.index = i;
            self.pos = 0;
            self.at = None;
            e.player.load(u.clone(), true, 0);
        }
    }
    fn step(&mut self, forward: bool, auto: bool) {
        let n = self.queue.len();
        if n == 0 { return; }
        let i = if self.shuffle && n > 1 {
            (self.index + rand::thread_rng().gen_range(1..n)) % n
        } else if !forward {
            self.index.saturating_sub(1)
        } else if self.index + 1 < n {
            self.index + 1
        } else if auto && !self.repeat {
            self.playing = false;
            return;
        } else {
            0
        };
        self.play_at(i);
    }
    fn toggle(&mut self) {
        if let Some(e) = &self.engine {
            if self.playing { e.player.pause() } else { e.player.play() }
        }
    }
}

type Shared = Arc<Mutex<State>>;

#[derive(Clone)]
struct Look {
    accent: [u8; 3],
    alpha: u8,
    volume: f32,
    top: bool,
}

impl Look {
    fn load() -> Self {
        let v: serde_json::Value = std::fs::read(engine::dir().join("look.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let c = |i: usize, d: u64| v["accent"][i].as_u64().unwrap_or(d) as u8;
        Look {
            accent: [c(0, 167), c(1, 139), c(2, 250)],
            alpha: v["alpha"].as_u64().unwrap_or(215) as u8,
            volume: v["volume"].as_f64().unwrap_or(0.6) as f32,
            top: v["top"].as_bool().unwrap_or(false),
        }
    }
    fn save(&self) {
        let _ = std::fs::create_dir_all(engine::dir());
        let v = serde_json::json!({"accent": self.accent, "alpha": self.alpha, "volume": self.volume, "top": self.top});
        let _ = std::fs::write(engine::dir().join("look.json"), v.to_string());
    }
}

struct App {
    rt: Runtime,
    s: Shared,
    limit: Arc<Semaphore>,
    look: Look,
    query: String,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio");
        let s = Shared::default();
        let (s2, ctx) = (s.clone(), cc.egui_ctx.clone());
        std::thread::spawn(move || {
            let u = update::check();
            s2.lock().unwrap().update = u;
            ctx.request_repaint();
        });
        #[cfg(windows)]
        hotkeys(s.clone(), cc.egui_ctx.clone());
        let app = App { rt, s, limit: Arc::new(Semaphore::new(6)), look: Look::load(), query: String::new() };
        if engine::saved() { app.connect(&cc.egui_ctx) }
        app
    }

    fn connect(&self, ctx: &egui::Context) {
        let (s, ctx) = (self.s.clone(), ctx.clone());
        {
            let mut st = s.lock().unwrap();
            if st.busy { return; }
            st.busy = true;
            st.status = "Connexion…".into();
        }
        self.rt.spawn(async move {
            match engine::connect().await {
                Ok((e, mut events)) => {
                    let v = Look::load().volume;
                    e.mixer.set_volume((v * 65535.0) as u16);
                    { let mut st = s.lock().unwrap(); st.engine = Some(e.clone()); st.status.clear(); }
                    let (s2, c2) = (s.clone(), ctx.clone());
                    tokio::spawn(async move {
                        while let Some(ev) = events.recv().await {
                            let mut st = s2.lock().unwrap();
                            match ev {
                                PlayerEvent::Playing { position_ms, .. } => { st.playing = true; st.pos = position_ms; st.at = Some(Instant::now()) }
                                PlayerEvent::Paused { position_ms, .. } => { st.playing = false; st.pos = position_ms }
                                PlayerEvent::Seeked { position_ms, .. } | PlayerEvent::PositionCorrection { position_ms, .. } => { st.pos = position_ms; st.at = Some(Instant::now()) }
                                PlayerEvent::EndOfTrack { .. } | PlayerEvent::Unavailable { .. } => st.step(true, true),
                                _ => continue,
                            }
                            drop(st);
                            c2.request_repaint();
                        }
                    });
                    match e.playlists().await {
                        Ok(p) => s.lock().unwrap().playlists = p,
                        Err(err) => s.lock().unwrap().status = format!("Playlists : {err}"),
                    }
                }
                Err(err) => s.lock().unwrap().status = format!("Erreur : {err}"),
            }
            s.lock().unwrap().busy = false;
            ctx.request_repaint();
        });
    }

    fn open(&self, ctx: &egui::Context, name: String, uri: String) {
        let Some(e) = self.s.lock().unwrap().engine.clone() else { return };
        if e.session.is_invalid() {
            self.s.lock().unwrap().engine = None;
            return self.connect(ctx);
        }
        let (s, ctx) = (self.s.clone(), ctx.clone());
        { let mut st = s.lock().unwrap(); st.view_req = uri.clone(); st.view = (name.clone(), Vec::new()); st.status = "Chargement…".into(); }
        self.rt.spawn(async move {
            let r = e.tracks(&uri).await;
            let mut st = s.lock().unwrap();
            if st.view_req != uri { return; }
            match r {
                Ok(t) => { st.status = if t.is_empty() { "Aucun titre".into() } else { String::new() }; st.view = (name, t) }
                Err(err) => st.status = format!("Erreur : {err}"),
            }
            ctx.request_repaint();
        });
    }

    fn fetch(&self, ctx: &egui::Context, st: &mut State, uri: &SpotifyUri) {
        let Some(e) = st.engine.clone() else { return };
        if st.info.contains_key(uri) || !st.pending.insert(uri.clone()) { return; }
        let (s, ctx, uri, limit) = (self.s.clone(), ctx.clone(), uri.clone(), self.limit.clone());
        self.rt.spawn(async move {
            let _permit = limit.acquire().await;
            let info = e.info(&uri).await.unwrap_or_else(|_| ("Indisponible".into(), String::new(), 0));
            s.lock().unwrap().info.insert(uri, info);
            ctx.request_repaint();
        });
    }
}

#[cfg(windows)]
fn hotkeys(s: Shared, ctx: egui::Context) {
    use windows_sys::Win32::UI::{Input::KeyboardAndMouse::RegisterHotKey, WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY}};
    std::thread::spawn(move || unsafe {
        for (id, key) in [(1, 0xB3), (2, 0xB0), (3, 0xB1)] {
            RegisterHotKey(std::ptr::null_mut(), id, 0, key);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message != WM_HOTKEY { continue; }
            let mut st = s.lock().unwrap();
            match msg.wParam { 1 => st.toggle(), 2 => st.step(true, false), _ => st.step(false, false) }
            drop(st);
            ctx.request_repaint();
        }
    });
}

fn time(ms: u32) -> String {
    format!("{}:{:02}", ms / 60000, ms / 1000 % 60)
}

fn panel(alpha: u8, shade: u8) -> egui::Frame {
    egui::Frame::new().fill(Color32::from_rgba_unmultiplied(shade, shade, shade + 8, alpha)).inner_margin(10)
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let shared = self.s.clone();
        let mut st = shared.lock().unwrap();
        let [r, g, b] = self.look.accent;
        let accent = Color32::from_rgb(r, g, b);
        let mut v = egui::Visuals::dark();
        v.selection.bg_fill = accent.gamma_multiply(0.45);
        v.selection.stroke.color = Color32::WHITE;
        v.slider_trailing_fill = true;
        v.widgets.hovered.bg_stroke.color = accent;
        ctx.set_visuals(v);
        let alpha = self.look.alpha;
        let mut open = None;
        let mut login = false;
        let mut changed = false;

        egui::TopBottomPanel::top("bar").frame(panel(alpha, 14)).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let title = ui.add(egui::Label::new(RichText::new("● brume").color(accent).strong().size(16.0)).sense(egui::Sense::drag()));
                if title.drag_started() { ctx.send_viewport_cmd(Cmd::StartDrag) }
                let search = ui.add(egui::TextEdit::singleline(&mut self.query).hint_text("Rechercher").desired_width(180.0));
                if search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.query.trim().is_empty() {
                    let q: String = self.query.split_whitespace().map(|w| w.bytes().map(|c| if c.is_ascii_alphanumeric() { (c as char).to_string() } else { format!("%{c:02X}") }).collect::<String>()).collect::<Vec<_>>().join("+");
                    open = Some((format!("Recherche : {}", self.query), format!("spotify:search:{q}")));
                }
                let free = ui.allocate_response(egui::vec2((ui.available_width() - 90.0).max(0.0), 18.0), egui::Sense::drag());
                if free.drag_started() { ctx.send_viewport_cmd(Cmd::StartDrag) }
                ui.menu_button("⚙", |ui| {
                    changed |= ui.color_edit_button_srgb(&mut self.look.accent).changed();
                    changed |= ui.add(egui::Slider::new(&mut self.look.alpha, 80..=255).text("Opacité")).changed();
                    if ui.checkbox(&mut self.look.top, "Toujours devant").changed() {
                        changed = true;
                        let level = if self.look.top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
                        ctx.send_viewport_cmd(Cmd::WindowLevel(level));
                    }
                    if st.engine.is_some() && ui.button("Déconnexion").clicked() {
                        engine::logout();
                        if let Some(e) = st.engine.take() { e.player.stop(); e.session.shutdown() }
                        *st = State { update: st.update.take(), ..Default::default() };
                    }
                    ui.weak(concat!("v", env!("CARGO_PKG_VERSION")));
                });
                if ui.button("—").clicked() { ctx.send_viewport_cmd(Cmd::Minimized(true)) }
                if ui.button("✖").clicked() { ctx.send_viewport_cmd(Cmd::Close) }
            });
            if let Some((tag, url)) = st.update.clone() {
                if ui.button(format!("Mettre à jour vers v{tag}")).clicked() {
                    st.update = None;
                    st.status = "Téléchargement…".into();
                    let (s, c) = (self.s.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let msg = match update::apply(&url) { Ok(()) => "Mis à jour, relance Brume".to_owned(), Err(e) => format!("Échec : {e}") };
                        s.lock().unwrap().status = msg;
                        c.request_repaint();
                    });
                }
            }
            if !st.status.is_empty() { ui.weak(&st.status); }
        });

        egui::TopBottomPanel::bottom("player").frame(panel(alpha, 14)).show(ctx, |ui| {
            let current = st.queue.get(st.index).cloned();
            if let Some(u) = &current { self.fetch(ctx, &mut st, u) }
            let (name, artist, total) = current.and_then(|u| st.info.get(&u).cloned()).unwrap_or_default();
            ui.add(egui::Label::new(RichText::new(if name.is_empty() { "—" } else { &name }).strong()).truncate());
            ui.add(egui::Label::new(RichText::new(artist).weak()).truncate());
            let mut pos = st.position().min(total);
            ui.horizontal(|ui| {
                ui.monospace(time(pos));
                ui.spacing_mut().slider_width = (ui.available_width() - 50.0).max(40.0);
                let bar = ui.add(egui::Slider::new(&mut pos, 0..=total.max(1)).show_value(false));
                if bar.changed() { st.pos = pos; st.at = Some(Instant::now()) }
                if bar.drag_stopped() || bar.clicked() { if let Some(e) = &st.engine { e.player.seek(pos) } }
                ui.monospace(time(total));
            });
            ui.horizontal(|ui| {
                ui.toggle_value(&mut st.shuffle, "🔀");
                if ui.button("⏮").clicked() { st.step(false, false) }
                if ui.button(if st.playing { "⏸" } else { "▶" }).clicked() { st.toggle() }
                if ui.button("⏭").clicked() { st.step(true, false) }
                ui.toggle_value(&mut st.repeat, "🔁");
                ui.spacing_mut().slider_width = 90.0;
                if ui.add(egui::Slider::new(&mut self.look.volume, 0.0..=1.0).show_value(false).text("🔊")).changed() {
                    changed = true;
                    if let Some(e) = &st.engine { e.mixer.set_volume((self.look.volume * 65535.0) as u16) }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Label::new("◢").sense(egui::Sense::drag())).drag_started() {
                        ctx.send_viewport_cmd(Cmd::BeginResize(egui::ResizeDirection::SouthEast));
                    }
                });
            });
        });

        if st.engine.is_some() {
            egui::SidePanel::left("lists").frame(panel(alpha, 18)).default_width(150.0).show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    for (name, uri) in &st.playlists {
                        if ui.add(egui::Button::new(name).selected(*uri == st.view_req).frame(false).truncate()).clicked() {
                            open = Some((name.clone(), uri.clone()));
                        }
                    }
                });
            });
        }

        egui::CentralPanel::default().frame(panel(alpha, 22)).show(ctx, |ui| {
            if st.engine.is_none() {
                ui.centered_and_justified(|ui| login = ui.add_enabled(!st.busy, egui::Button::new("Se connecter à Spotify")).clicked());
                return;
            }
            ui.heading(&st.view.0);
            let h = ui.spacing().interact_size.y;
            let n = st.view.1.len();
            egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, h, n, |ui, rows| {
                for i in rows {
                    let Some(uri) = st.view.1.get(i).cloned() else { break };
                    self.fetch(ctx, &mut st, &uri);
                    let text = st.info.get(&uri).map_or("…".into(), |(n, a, _)| format!("{n}  ·  {a}"));
                    let on = st.queue.get(st.index) == Some(&uri);
                    if ui.add(egui::Button::new(text).selected(on).frame(false).truncate()).clicked() {
                        st.queue = st.view.1.clone();
                        st.play_at(i);
                    }
                }
            });
        });

        if st.playing && !ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        drop(st);
        if let Some((n, u)) = open { self.open(ctx, n, u) }
        if login { self.connect(ctx) }
        if changed { self.look.save() }
    }
}

fn main() -> eframe::Result {
    let look = Look::load();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Brume")
        .with_inner_size([520.0, 420.0])
        .with_min_inner_size([400.0, 300.0])
        .with_decorations(false)
        .with_transparent(true);
    if look.top { viewport = viewport.with_always_on_top() }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("Brume", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
