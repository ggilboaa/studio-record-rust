//! The studio window.

use crate::audio_bridge::{self, AudioBridge, BridgeStatus};
use crate::link::{self, LinkPage};
use crate::permissions::{self, Kind as PermKind, Status as PermStatus};
use crate::capture::{self, CaptureHandle, CaptureOptions, DeviceInfo, DeviceKind, DeviceWatcher, Permission, SourceState};
use crate::icons::{self, Icon};
use crate::mixer::{self, Layout, MixSettings, Mixer, OutputSize, Overlay, PipShape, Role, Scene, Transition, WindowSource};
use crate::recorder::{self, RecStatus, RecordRequest, Recording};
use crate::recording_audio::{self, AudioCapture, InputState, InputTrack, ScreenAudioFeed, ScreenAudioRequest};
use crate::theme::{self, ThemeChoice, Tokens, R, R_SM, S12, S16, S4, S8};
use crate::vcam::{self, VcamStatus, VirtualCamera};
use crate::widgets::{self, font, font_medium, font_semibold, mono, HoverTr, Variant};
use crate::i18n::{self, tr, trf, Lang};
use crossbeam_channel::{unbounded, Receiver};
use egui::{pos2, vec2, Align, Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Settings

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub camera: Option<String>,
    pub screen: Option<String>,
    pub tablet: Option<String>,
    pub mic: Option<String>,
    pub record_audio: bool,
    pub mix: MixSettings,
    pub scenes: Vec<Scene>,
    pub active_scene: usize,
    pub folder: Option<PathBuf>,
    pub high_quality: bool,
    pub panel_height: f32,
    pub panel_opacity: u8,
    pub panel_buttons: [bool; 9],
    pub theme: ThemeChoice,
    pub vcam_target: Option<String>,
    pub vcam_on_launch: bool,
    pub auto_picked: bool,
    pub auto_picked_screen: bool,
    /// Last link loaded in the Link bar, and recent ones.
    pub link_url: String,
    pub recent_links: Vec<String>,
    /// Windows/Linux: the browser window that shows the link.
    pub link_window: Option<String>,
    pub scene_set: u32,
    pub camera_on: bool,
    pub mic_muted: bool,
    pub mic_volume: u8,
    pub record_screen_audio: bool,
    pub screen_audio_volume: u8,
    pub screen_audio_muted: bool,
    pub bridge_output: Option<String>,
    pub bridge_on: bool,
    pub setup_seen: bool,
    /// None until chosen: follows the system language.
    pub lang: Option<Lang>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            camera: None,
            screen: None,
            tablet: None,
            mic: None,
            record_audio: true,
            mix: MixSettings::default(),
            scenes: mixer::default_scenes(),
            active_scene: 0,
            folder: None,
            high_quality: false,
            panel_height: 56.0,
            panel_opacity: 100,
            panel_buttons: [true, true, true, true, true, true, false, false, true],
            theme: ThemeChoice::System,
            vcam_target: None,
            vcam_on_launch: false,
            auto_picked: false,
            auto_picked_screen: false,
            link_url: String::new(),
            recent_links: Vec::new(),
            link_window: None,
            scene_set: mixer::SCENE_SET,
            camera_on: true,
            mic_muted: false,
            mic_volume: 100,
            record_screen_audio: false,
            screen_audio_volume: 100,
            screen_audio_muted: false,
            bridge_output: None,
            bridge_on: false,
            setup_seen: false,
            lang: None,
        }
    }
}

impl Settings {
    fn device_for(&self, role: Role) -> &Option<String> {
        match role {
            Role::Camera => &self.camera,
            Role::Screen => &self.screen,
            Role::Tablet => &self.tablet,
            Role::Link => &self.link_window,
        }
    }
    fn device_for_mut(&mut self, role: Role) -> &mut Option<String> {
        match role {
            Role::Camera => &mut self.camera,
            Role::Screen => &mut self.screen,
            Role::Tablet => &mut self.tablet,
            Role::Link => &mut self.link_window,
        }
    }
    fn folder(&self) -> PathBuf {
        self.folder.clone().unwrap_or_else(default_folder)
    }
}

fn default_folder() -> PathBuf {
    dirs::video_dir().or_else(dirs::home_dir).unwrap_or_else(std::env::temp_dir).join("Studio Record")
}

// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Engine {
    Looking,
    Ready { path: PathBuf, encoder: String },
    Missing,
    Downloading(Arc<Mutex<String>>),
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
enum Hot {
    Scene(usize),
    Record,
    Vcam,
    Next,
    Prev,
    Hold,
    Mute,
}

struct Toast {
    text: String,
    action: Option<(String, PathBuf)>,
    born: Instant,
    error: bool,
}

struct Palette {
    query: String,
    selected: usize,
    opened: Instant,
}

#[derive(Clone)]
enum Command {
    Scene(usize),
    ToggleRecord,
    ToggleVcam,
    OutputWindow,
    MiniControls,
    OpenFolder,
    ToggleTheme,
    Mirror,
    Refresh,
    Setup,
    SetLanguage(Lang),
    NextSlide,
    PrevSlide,
    Hold,
    Mute,
    CameraOnOff,
    ShowPage,
}

pub struct ScreenshotJob {
    pub path: PathBuf,
    pub frames: u32,
    pub requested: bool,
    pub done: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SceneKind {
    Camera,
    Window,
    Link,
}

impl SceneKind {
    const ALL: [Self; 3] = [Self::Camera, Self::Window, Self::Link];

    fn details(self) -> (&'static str, Icon, Role) {
        match self {
            Self::Camera => ("Camera scene", Icon::Camera, Role::Camera),
            Self::Window => ("Window sharing", Icon::Screen, Role::Screen),
            Self::Link => ("Link sharing", Icon::Link, Role::Link),
        }
    }

    fn draft(self) -> Scene {
        let (name, _, role) = self.details();
        Scene {
            name: tr(name).into_owned(),
            layout: Layout::Full(role),
            overlay: None,
            window: (self == Self::Window).then(WindowSource::default),
            link_url: (self == Self::Link).then(String::new),
        }
    }
}

enum SceneEditor {
    List,
    ChooseType,
    Edit { index: Option<usize>, draft: Scene },
}

pub struct StudioApp {
    s: Settings,
    live: bool,
    shot: Option<ScreenshotJob>,
    watcher: DeviceWatcher,
    devices: Vec<DeviceInfo>,
    dev_gen: u64,
    sources: HashMap<Role, CaptureHandle>,
    retry_at: HashMap<Role, Instant>,
    mixer: Mixer,
    program_tex: Option<egui::TextureHandle>,
    program_seq: u64,
    recording: Option<Recording>,
    finishing: Vec<Recording>,
    engine: Arc<Mutex<Engine>>,
    mics: Vec<String>,
    vcam: Option<VirtualCamera>,
    vcam_targets: Vec<String>,
    palette: Option<Palette>,
    output_window: bool,
    mini: bool,
    _hotkeys: Option<global_hotkey::GlobalHotKeyManager>,
    hot_rx: Receiver<Hot>,
    toasts: Vec<Toast>,
    started: Instant,
    link: Option<LinkPage>,
    link_input: String,
    mic_muted: Arc<AtomicBool>,
    screen_audio_feed: ScreenAudioFeed,
    mic_meter: Option<(Option<String>, AudioCapture, Arc<InputTrack>)>,
    bridge: Option<AudioBridge>,
    outputs: Vec<String>,
    setup_open: bool,
    reopen_requested: bool,
    settings_open: bool,
    settings_tab: usize,
    scene_editor: SceneEditor,
    panel_locked: bool,
    floated_from_minimize: bool,
    #[cfg(not(target_os = "macos"))]
    folder_input: String,
    perms: HashMap<PermKind, PermStatus>,
    perms_at: Instant,
    perm_note: Option<String>,
    /// Arrow keys we send into the page can bounce back to this window;
    /// ignore slide keys until this moment.
    synthetic_until: Instant,
}

impl StudioApp {
    pub fn new(cc: &eframe::CreationContext<'_>, shot: Option<PathBuf>) -> Self {
        #[cfg(target_os = "macos")]
        capture::mac::keep_awake();
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        let live = shot.is_none();
        let s: Settings = if live {
            cc.storage.and_then(|st| eframe::get_value(st, eframe::APP_KEY)).unwrap_or_default()
        } else {
            let light = std::env::var("STUDIO_RECORD_THEME").map(|v| v == "light").unwrap_or(false);
            Settings { theme: if light { ThemeChoice::Light } else { ThemeChoice::Dark }, ..Default::default() }
        };
        let mut s = s;
        if !live && std::env::var_os("STUDIO_RECORD_TEST_AUDIO").is_some() {
            s.record_screen_audio = true;
        }
        if s.scenes.is_empty() || s.scene_set < mixer::SCENE_SET {
            s.scenes = mixer::default_scenes();
            s.scene_set = mixer::SCENE_SET;
            s.active_scene = 0;
        }
        theme::set_choice(&cc.egui_ctx, s.theme);
        let lang = if live {
            s.lang.unwrap_or_else(Lang::system)
        } else {
            std::env::var("STUDIO_RECORD_LANG").ok().and_then(|locale| Lang::from_locale(&locale)).unwrap_or(Lang::En)
        };
        i18n::set(lang);

        let mixer = Mixer::start(s.mix.clone(), s.scenes.clone(), s.active_scene);
        let watcher = DeviceWatcher::start();

        // Recording engine discovery happens off the UI thread.
        let engine = Arc::new(Mutex::new(Engine::Looking));
        {
            let e = engine.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let found = recorder::find_ffmpeg();
                *e.lock() = match found {
                    Some(p) => {
                        let enc = recorder::pick_encoder(&p);
                        Engine::Ready { path: p, encoder: enc }
                    }
                    None => Engine::Missing,
                };
                ctx.request_repaint();
            });
        }

        let (hot_tx, hot_rx) = unbounded();
        let hotkeys = if live { register_hotkeys(&cc.egui_ctx, hot_tx) } else { None };

        let mics = if live { recorder::list_microphones() } else { Vec::new() };
        let vcam_targets = if live { vcam::list_targets() } else { Vec::new() };
        let outputs = if live { audio_bridge::list_outputs() } else { Vec::new() };
        let mic_muted = Arc::new(AtomicBool::new(s.mic_muted));
        let link_input = s.link_url.clone();
        if live {
            // The control panel must keep working while this window is
            // minimised or hidden.
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }

        let mut app = StudioApp {
            s,
            live,
            shot: shot.map(|path| ScreenshotJob { path, frames: 0, requested: false, done: Arc::new(AtomicBool::new(false)) }),
            watcher,
            devices: Vec::new(),
            dev_gen: u64::MAX,
            sources: HashMap::new(),
            retry_at: HashMap::new(),
            mixer,
            program_tex: None,
            program_seq: 0,
            recording: None,
            finishing: Vec::new(),
            engine,
            mics,
            vcam: None,
            vcam_targets,
            palette: None,
            output_window: false,
            mini: false,
            _hotkeys: hotkeys,
            hot_rx,
            toasts: Vec::new(),
            started: Instant::now(),
            link: None,
            link_input,
            mic_muted,
            screen_audio_feed: ScreenAudioFeed::default(),
            mic_meter: None,
            bridge: None,
            outputs,
            setup_open: false,
            reopen_requested: false,
            settings_open: false,
            settings_tab: 0,
            scene_editor: SceneEditor::List,
            panel_locked: false,
            floated_from_minimize: false,
            #[cfg(not(target_os = "macos"))]
            folder_input: String::new(),
            perms: HashMap::new(),
            perms_at: Instant::now() - Duration::from_secs(10),
            perm_note: None,
            synthetic_until: Instant::now(),
        };
        if !live {
            // Pictures for checks: list devices once so the panel is real,
            // but never open a camera or the screen.
            app.watcher.refresh_now();
        }
        if live && app.s.vcam_on_launch {
            app.toggle_vcam();
        }
        if live {
            app.refresh_perms();
            // First launch, or something essential isn't allowed: open the
            // setup check so it's one click to fix.
            let missing = [PermKind::Camera, PermKind::Microphone].iter().any(|k| app.perms.get(k) != Some(&PermStatus::Granted));
            if !app.s.setup_seen || missing {
                app.setup_open = true;
                app.s.setup_seen = true;
            }
            if app.s.bridge_on {
                app.toggle_bridge();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            app.link = Some(LinkPage::new());
        }
        if live {
            app.show_scene_link();
        }
        if !live {
            // Developer check: STUDIO_RECORD_TEST_LINK=<url> shows a page in
            // the screenshot (and _NEXT presses Next once).
            if let Ok(u) = std::env::var("STUDIO_RECORD_TEST_LINK") {
                app.load_link(&u);
            }
            if std::env::var("STUDIO_RECORD_TEST_SETUP").is_ok() {
                app.setup_open = true;
            }
            if std::env::var("STUDIO_RECORD_TEST_PANEL").is_ok() {
                // Draw the floating panel inside the window so it's in the picture.
                cc.egui_ctx.set_embed_viewports(true);
                app.mini = true;
            }
        }
        app
    }

    fn capture_opts(&self) -> CaptureOptions {
        let (w, h) = self.s.mix.size.dims();
        CaptureOptions { max_width: w, max_height: h, fps: self.s.mix.fps, screen_audio: None }
    }

    // -- devices -----------------------------------------------------------

    fn sync_devices(&mut self) {
        let gen = self.watcher.generation.load(Ordering::SeqCst);
        if gen == self.dev_gen {
            return;
        }
        self.dev_gen = gen;
        let before: Vec<String> = self.devices.iter().map(|d| d.id.clone()).collect();
        self.devices = self.watcher.snapshot();
        if std::env::var("STUDIO_RECORD_DEBUG").is_ok() {
            eprintln!("devices gen {gen}: {:?}", self.devices.iter().map(|d| (&d.name, d.kind)).collect::<Vec<_>>());
        }
        if self.devices.is_empty() {
            return;
        }

        // First launch: choose sensible defaults so it works immediately.
        // (Camera and screen separately: each list can arrive a moment apart.)
        if !self.s.auto_picked {
            if let Some(cam) = pick_default_camera(&self.devices) {
                self.s.auto_picked = true;
                if self.s.camera.is_none() {
                    self.s.camera = Some(cam.id.clone());
                }
            }
        }
        if !self.s.auto_picked_screen {
            if let Some(d) = self.devices.iter().find(|d| d.kind == DeviceKind::Display) {
                self.s.auto_picked_screen = true;
                if self.s.screen.is_none() {
                    self.s.screen = Some(d.id.clone());
                }
            }
        }
        // An iPad plugged in while the iPad slot is empty: use it.
        if self.s.tablet.is_none() || !self.devices.iter().any(|d| Some(&d.id) == self.s.tablet.as_ref()) {
            if let Some(ipad) = self.devices.iter().find(|d| d.kind == DeviceKind::MobileScreen && !before.contains(&d.id)) {
                if self.s.tablet.as_ref() != Some(&ipad.id) {
                    let was_empty = self.s.tablet.is_none();
                    self.s.tablet = Some(ipad.id.clone());
                    if !before.is_empty() || was_empty {
                        self.toast(trf("{} connected — ready in the iPad scenes.", &[&ipad.name]), None, false);
                    }
                }
            }
        }
    }

    fn device(&self, id: &str) -> Option<&DeviceInfo> {
        self.devices.iter().find(|d| d.id == id)
    }

    fn active_device(&self, role: Role) -> &Option<String> {
        if role == Role::Screen {
            if let Some(window) = self.s.scenes.get(self.s.active_scene).and_then(|scene| scene.window.as_ref()) {
                return &window.device;
            }
        }
        self.s.device_for(role)
    }

    fn ensure_sources(&mut self) {
        if !self.live {
            return;
        }
        let opts = self.capture_opts();
        let roles: &[Role] = if cfg!(target_os = "macos") { &Role::DEVICES } else { &[Role::Camera, Role::Screen, Role::Tablet, Role::Link] };
        for &role in roles {
            let mut want = self.active_device(role).clone();
            if role == Role::Camera && !self.s.camera_on {
                want = None; // "Video off": the camera light goes out too
            }
            let current = self.sources.get(&role).map(|h| h.device.id.clone());
            if want != current {
                self.sources.remove(&role);
                self.mixer.set_source(role, None);
            }
            let Some(id) = want else { continue };
            let Some(dev) = self.device(&id).cloned() else {
                // Unplugged: drop the session; it restarts when it's back.
                if self.sources.remove(&role).is_some() {
                    self.mixer.set_source(role, None);
                }
                continue;
            };
            if let Some(h) = self.sources.get(&role) {
                if matches!(h.state(), SourceState::Error(_)) {
                    let due = self.retry_at.entry(role).or_insert_with(|| Instant::now() + Duration::from_secs(4));
                    if Instant::now() >= *due {
                        self.retry_at.remove(&role);
                        self.sources.remove(&role);
                    }
                }
            }
            if !self.sources.contains_key(&role) {
                let mut source_opts = opts.clone();
                if role == Role::Screen && self.s.record_screen_audio && capture::screen_audio_supported() {
                    source_opts.screen_audio = Some(self.screen_audio_feed.clone());
                }
                let h = capture::open(&dev, source_opts);
                self.mixer.set_source(role, Some(h.slot.clone()));
                self.sources.insert(role, h);
            }
        }
    }

    fn restart_sources(&mut self) {
        self.sources.clear();
        for r in Role::DEVICES {
            self.mixer.set_source(r, None);
        }
    }

    fn set_lang(&mut self, ctx: &egui::Context, l: Lang) {
        self.s.lang = Some(l);
        ctx.request_repaint();
    }

    fn lang_picker(&mut self, ui: &mut Ui, width: f32, id: &str) {
        if let Some(language) = widgets::language_picker(ui, width, id, i18n::lang()) {
            self.set_lang(ui.ctx(), language);
        }
    }

    // -- permissions ---------------------------------------------------------

    fn refresh_perms(&mut self) {
        for k in [PermKind::Camera, PermKind::Microphone, PermKind::Screen] {
            self.perms.insert(k, permissions::status(k));
        }
        self.perms_at = Instant::now();
    }

    fn perm(&self, k: PermKind) -> PermStatus {
        self.perms.get(&k).copied().unwrap_or(PermStatus::NotAsked)
    }

    fn setup_issues(&self) -> usize {
        if !self.live {
            return 0;
        }
        [PermKind::Camera, PermKind::Microphone, PermKind::Screen].iter().filter(|k| self.perm(**k) != PermStatus::Granted).count()
    }

    // -- link ----------------------------------------------------------------

    fn scene_link(&self, index: usize) -> Option<&str> {
        let scene = self.s.scenes.get(index)?;
        scene.layout.roles().contains(&Role::Link).then(|| scene.link_url.as_deref().unwrap_or(&self.s.link_url))
    }

    fn show_scene_link(&mut self) {
        let Some(address) = self.scene_link(self.s.active_scene).map(str::to_owned) else { return };
        self.link_input.clone_from(&address);
        if self.link.as_ref().is_some_and(|page| page.url == address) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            self.mixer.set_source(Role::Link, None);
            self.link = None;
        }
        if address.is_empty() {
            #[cfg(not(target_os = "macos"))]
            if let Some(page) = &mut self.link {
                page.url.clear();
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(marker) = objc2::MainThreadMarker::new() {
            let mut page = LinkPage::new(marker);
            page.max_width = self.s.mix.size.dims().0;
            self.mixer.set_source(Role::Link, Some(page.slot.clone()));
            self.link = Some(page);
        }
        if let Some(page) = &mut self.link {
            page.load(&address);
        }
    }

    fn load_link(&mut self, url: &str) {
        let Some(url) = link::normalize_url(url) else { return };
        let index = if self.scene_link(self.s.active_scene).is_some() {
            Some(self.s.active_scene)
        } else {
            self.s.scenes.iter().position(|scene| scene.layout.roles().contains(&Role::Link))
        };
        if let Some(index) = index {
            if let Some(address) = &mut self.s.scenes[index].link_url {
                address.clone_from(&url);
            } else {
                self.s.link_url.clone_from(&url);
            }
        } else {
            self.s.link_url.clone_from(&url);
        }
        self.s.recent_links.retain(|item| item != &url);
        self.s.recent_links.insert(0, url);
        self.s.recent_links.truncate(8);
        if let Some(index) = index {
            if index != self.s.active_scene {
                self.switch_scene(index);
            } else {
                self.show_scene_link();
            }
        }
    }

    fn slide(&mut self, forward: bool) {
        self.synthetic_until = Instant::now() + Duration::from_millis(250);
        if let Some(l) = &self.link {
            if forward {
                l.next();
            } else {
                l.prev();
            }
        }
    }

    // -- pause / mute / camera / audio bridge --------------------------------

    fn toggle_hold(&mut self) {
        let on = !self.mixer.hold();
        self.mixer.set_hold(on);
        if let Some(r) = &self.recording {
            r.set_paused(on);
        }
    }

    fn toggle_mute(&mut self) {
        self.s.mic_muted = !self.s.mic_muted;
        self.mic_muted.store(self.s.mic_muted, Ordering::SeqCst);
        if let Some(track) = self.recording.as_ref().and_then(|rec| rec.microphone.as_ref()) {
            track.set_muted(self.s.mic_muted);
        }
    }

    fn toggle_camera(&mut self) {
        self.s.camera_on = !self.s.camera_on;
    }

    fn toggle_bridge(&mut self) {
        if self.bridge.take().is_some() {
            self.s.bridge_on = false;
            return;
        }
        let out = self.s.bridge_output.clone().or_else(|| self.outputs.iter().find(|n| audio_bridge::is_virtual_name(n)).cloned());
        let Some(out) = out else {
            self.s.bridge_on = false;
            self.toast("Install a virtual microphone first (BlackHole on Mac, VB-CABLE on Windows) — see Setup check.".into(), None, true);
            return;
        };
        self.s.bridge_output = Some(out.clone());
        self.bridge = Some(AudioBridge::start(self.s.mic.clone(), out, self.mic_muted.clone()));
        self.s.bridge_on = true;
    }

    // -- actions -------------------------------------------------------------

    fn switch_scene(&mut self, index: usize) {
        if index >= self.s.scenes.len() || index == self.s.active_scene {
            return;
        }
        let previous = self.active_device(Role::Screen).clone();
        self.s.active_scene = index;
        let source_changed = self.active_device(Role::Screen) != &previous;
        let link_changed = self.scene_link(index).is_some_and(|address| self.link.as_ref().map_or("", |page| page.url.as_str()) != address);
        if source_changed || link_changed {
            if source_changed {
                self.sources.remove(&Role::Screen);
                self.retry_at.remove(&Role::Screen);
            }
            let mut mixer = self.mixer.state.lock();
            if source_changed {
                mixer.sources.remove(&Role::Screen);
            }
            #[cfg(target_os = "macos")]
            if link_changed {
                mixer.sources.remove(&Role::Link);
            }
            mixer.active = index;
            mixer.from = None;
        } else {
            self.mixer.switch_to(index);
        }
        self.show_scene_link();
    }

    fn apply_scene_changes(&mut self, previous_device: Option<String>) {
        let source_changed = self.active_device(Role::Screen) != &previous_device;
        #[cfg(target_os = "macos")]
        let link_changed = self.scene_link(self.s.active_scene)
            .is_some_and(|address| self.link.as_ref().map_or("", |page| page.url.as_str()) != address);
        if source_changed {
            self.sources.remove(&Role::Screen);
            self.retry_at.remove(&Role::Screen);
        }
        let mut mixer = self.mixer.state.lock();
        if source_changed {
            mixer.sources.remove(&Role::Screen);
        }
        #[cfg(target_os = "macos")]
        if link_changed {
            mixer.sources.remove(&Role::Link);
        }
        mixer.scenes.clone_from(&self.s.scenes);
        mixer.active = self.s.active_scene;
        mixer.from = None;
        drop(mixer);
        self.show_scene_link();
    }

    fn open_scene_editor(&mut self, index: usize) {
        if let Some(scene) = self.s.scenes.get(index) {
            self.settings_open = true;
            self.settings_tab = 0;
            self.scene_editor = SceneEditor::Edit { index: Some(index), draft: scene.clone() };
        }
    }

    fn push_mix_settings(&mut self) {
        self.mixer.state.lock().settings = self.s.mix.clone();
    }

    fn toggle_record(&mut self) {
        if let Some(rec) = self.recording.take() {
            rec.stop();
            self.mixer.remove_output(rec.id);
            self.finishing.push(rec);
            return;
        }
        if !self.finishing.is_empty() {
            return;
        }
        let engine = self.engine.lock().clone();
        let Engine::Ready { path, encoder } = engine else {
            self.toast("Recording needs the free FFmpeg engine — set it up in Output.".into(), None, true);
            return;
        };
        let (w, h) = self.s.mix.size.dims();
        let req = RecordRequest {
            ffmpeg: path,
            high_quality: self.s.high_quality,
            encoder,
            folder: self.s.folder(),
            mic: self.s.mic.clone(),
            record_audio: self.s.record_audio,
            mic_volume: self.s.mic_volume,
            screen_audio: (self.s.record_screen_audio && capture::screen_audio_supported()).then(|| ScreenAudioRequest {
                feed: self.screen_audio_feed.clone(),
                volume: self.s.screen_audio_volume,
                muted: self.s.screen_audio_muted,
            }),
            width: w,
            height: h,
            fps: self.s.mix.fps,
            muted: self.mic_muted.clone(),
        };
        self.mic_meter = None;
        match Recording::start(req) {
            Ok(rec) => {
                if self.mixer.hold() {
                    rec.set_paused(true);
                }
                self.mixer.add_output(rec.id, rec.sender());
                self.recording = Some(rec);
            }
            Err(e) => self.toast(e, None, true),
        }
    }

    fn toggle_vcam(&mut self) {
        if let Some(v) = self.vcam.take() {
            self.mixer.remove_output(v.id);
            self.s.vcam_on_launch = false;
            return;
        }
        let (w, h) = self.s.mix.size.dims();
        let v = VirtualCamera::start(w, h, self.s.mix.fps, self.s.vcam_target.clone());
        self.mixer.add_output(v.id, v.sender());
        self.vcam = Some(v);
        self.s.vcam_on_launch = true;
    }

    fn restart_vcam(&mut self) {
        if self.vcam.is_some() {
            self.toggle_vcam();
            self.toggle_vcam();
        }
    }

    fn run(&mut self, ctx: &egui::Context, c: Command) {
        match c {
            Command::Scene(i) => self.switch_scene(i),
            Command::ToggleRecord => self.toggle_record(),
            Command::ToggleVcam => self.toggle_vcam(),
            Command::OutputWindow => self.output_window = !self.output_window,
            Command::MiniControls => self.mini = !self.mini,
            Command::OpenFolder => {
                let f = self.s.folder();
                let _ = std::fs::create_dir_all(&f);
                let _ = open::that(f);
            }
            Command::ToggleTheme => {
                self.s.theme = if theme::current(ctx).dark { ThemeChoice::Light } else { ThemeChoice::Dark };
                theme::set_choice(ctx, self.s.theme);
            }
            Command::Mirror => {
                self.s.mix.mirror_camera = !self.s.mix.mirror_camera;
                self.push_mix_settings();
            }
            Command::Refresh => {
                self.watcher.refresh_now();
                self.mics = recorder::list_microphones();
                self.mic_meter = None;
                self.vcam_targets = vcam::list_targets();
                self.outputs = audio_bridge::list_outputs();
            }
            Command::Setup => self.setup_open = !self.setup_open,
            Command::SetLanguage(language) => self.set_lang(ctx, language),
            Command::NextSlide => self.slide(true),
            Command::PrevSlide => self.slide(false),
            Command::Hold => self.toggle_hold(),
            Command::Mute => self.toggle_mute(),
            Command::CameraOnOff => self.toggle_camera(),
            Command::ShowPage => {
                if let Some(l) = &mut self.link {
                    let s = !l.shown();
                    l.set_shown(s);
                }
            }
        }
    }

    fn toast(&mut self, text: String, action: Option<(String, PathBuf)>, error: bool) {
        self.toasts.push(Toast { text, action, born: Instant::now(), error });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(h) = self.hot_rx.try_recv() {
            match h {
                Hot::Scene(i) => self.switch_scene(i),
                Hot::Record => self.toggle_record(),
                Hot::Vcam => self.toggle_vcam(),
                Hot::Next => self.slide(true),
                Hot::Prev => self.slide(false),
                Hot::Hold => self.toggle_hold(),
                Hot::Mute => self.toggle_mute(),
            }
        }
        if self.live && self.perms_at.elapsed() > Duration::from_millis(1000) {
            let previous = self.perms.clone();
            self.refresh_perms();
            if previous != self.perms {
                self.perm_note = None;
                self.watcher.refresh_now();
                self.mics = recorder::list_microphones();
            }
            self.vcam_targets = vcam::list_targets();
        }
        self.update_mic_meter();
        if let Some(l) = &mut self.link {
            l.tick();
        }
        self.s.active_scene = self.mixer.active();
        let mut done = Vec::new();
        for (i, r) in self.finishing.iter().enumerate() {
            match r.status() {
                RecStatus::Saved(p) => {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let size_mb = std::fs::metadata(&p)
                        .map(|m| format!("{:.1}", m.len() as f64 / 1_000_000.0))
                        .unwrap_or_else(|_| "—".into());
                    let audio_issue = [
                        ("Microphone", r.microphone.as_deref()),
                        ("Screen audio", r.screen_audio.as_deref()),
                    ]
                    .into_iter()
                    .filter_map(|(name, input)| {
                        input.filter(|input| !matches!(input.state(), InputState::Receiving)).map(|_| tr(name))
                    })
                    .collect::<Vec<_>>().join(" · ");
                    let text = if audio_issue.is_empty() {
                        trf("Saved \"{}\" · {} MB", &[&name, &size_mb])
                    } else {
                        trf("Saved \"{}\" · {} MB. Check audio from {}.", &[&name, &size_mb, &audio_issue])
                    };
                    done.push((i, text, Some(p), !audio_issue.is_empty()));
                }
                RecStatus::Failed(e) => done.push((i, e, None, true)),
                _ => {}
            }
        }
        for (i, text, path, err) in done.into_iter().rev() {
            self.finishing.remove(i);
            let label = if cfg!(target_os = "macos") { "Show in Finder" } else { "Show file" };
            self.toast(text, path.map(|p| (label.to_string(), p)), err);
        }
        if let Some(r) = &self.recording {
            if let RecStatus::Failed(e) = r.status() {
                let rec = self.recording.take().unwrap();
                self.mixer.remove_output(rec.id);
                self.toast(e, None, true);
            }
        }
        self.toasts.retain(|t| t.born.elapsed() < Duration::from_secs(if t.action.is_some() { 8 } else { 5 }));
        let _ = ctx;
    }

    fn update_mic_meter(&mut self) {
        if !self.live || !self.s.record_audio || (!self.s.panel_buttons[3] && !self.setup_open)
            || self.perm(PermKind::Microphone) != PermStatus::Granted || self.recording.is_some()
        {
            self.mic_meter = None;
            return;
        }
        if let Some((device, _, track)) = &self.mic_meter {
            if *device == self.s.mic {
                track.set_volume(self.s.mic_volume);
                return;
            }
        }
        let track = InputTrack::new(self.s.mic_volume, self.mic_muted.clone());
        let capture = recording_audio::microphone(
            self.s.mic.clone(), None, Instant::now(), Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new((Duration::ZERO, None))), track.clone(),
        );
        self.mic_meter = Some((self.s.mic.clone(), capture, track));
    }

    fn update_program_texture(&mut self, ctx: &egui::Context) {
        let frame = if self.mixer.hold() { self.mixer.hold_frame.get().or_else(|| self.mixer.program.get()) } else { self.mixer.program.get() };
        if let Some(f) = frame {
            if f.seq != self.program_seq {
                self.program_seq = f.seq;
                let img = egui::ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.data);
                match &mut self.program_tex {
                    Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                    None => self.program_tex = Some(ctx.load_texture("program", img, egui::TextureOptions::LINEAR)),
                }
            }
        }
    }
}

fn pick_default_camera(devs: &[DeviceInfo]) -> Option<&DeviceInfo> {
    let cams: Vec<&DeviceInfo> = devs.iter().filter(|d| d.kind == DeviceKind::Camera && !d.is_virtual).collect();
    // An external webcam beats the laptop camera; Continuity Camera last
    // (the phone may not stay nearby).
    cams.iter()
        .find(|d| d.detail.starts_with("USB"))
        .or_else(|| cams.iter().find(|d| d.detail != "Built-in" && d.detail != "Continuity Camera" && d.detail != "Camera"))
        .or_else(|| cams.iter().find(|d| d.detail == "Built-in"))
        .or_else(|| cams.first())
        .copied()
}

fn register_hotkeys(ctx: &egui::Context, tx: crossbeam_channel::Sender<Hot>) -> Option<global_hotkey::GlobalHotKeyManager> {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    let mgr = global_hotkey::GlobalHotKeyManager::new().ok()?;
    let mods = Some(Modifiers::CONTROL | Modifiers::ALT);
    let digits = [Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4, Code::Digit5, Code::Digit6, Code::Digit7, Code::Digit8, Code::Digit9];
    let mut map: HashMap<u32, Hot> = HashMap::new();
    for (i, d) in digits.iter().enumerate() {
        let hk = HotKey::new(mods, *d);
        if mgr.register(hk).is_ok() {
            map.insert(hk.id(), Hot::Scene(i));
        }
    }
    for (code, act) in [
        (Code::KeyR, Hot::Record),
        (Code::KeyC, Hot::Vcam),
        (Code::ArrowRight, Hot::Next),
        (Code::ArrowLeft, Hot::Prev),
        (Code::KeyP, Hot::Hold),
        (Code::KeyM, Hot::Mute),
    ] {
        let hk = HotKey::new(mods, code);
        if mgr.register(hk).is_ok() {
            map.insert(hk.id(), act);
        }
    }
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("hotkeys".into())
        .spawn(move || {
            let rx = global_hotkey::GlobalHotKeyEvent::receiver();
            while let Ok(ev) = rx.recv() {
                if ev.state != global_hotkey::HotKeyState::Pressed {
                    continue;
                }
                if let Some(a) = map.get(&ev.id) {
                    let _ = tx.send(*a);
                    ctx.request_repaint();
                }
            }
        })
        .ok();
    Some(mgr)
}

// ---------------------------------------------------------------------------
// UI

impl eframe::App for StudioApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if self.live {
            eframe::set_value(storage, eframe::APP_KEY, &self.s);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(r) = self.recording.take() {
            r.stop();
            // Give the encoder a moment to close the file cleanly.
            let t = Instant::now();
            while !matches!(r.status(), RecStatus::Saved(_) | RecStatus::Failed(_)) && t.elapsed() < Duration::from_secs(8) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.mixer.stop();
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(minimized) = ctx.input(|input| input.viewport().minimized) {
            self.floated_from_minimize = minimized;
            if minimized {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
            }
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(language) = self.s.lang {
            i18n::set(language);
        }
        let t = theme::current(&ctx);
        ui.painter().rect_filled(ui.max_rect(), 0.0, t.bg_base);
        self.sync_devices();
        self.poll(&ctx);
        self.keyboard(&ctx);
        self.ensure_sources();
        self.update_program_texture(&ctx);

        egui::Panel::top("top")
            .exact_size(self.s.panel_height + 14.0)
            .frame(egui::Frame::new().fill(t.bg_base).inner_margin(egui::Margin::symmetric(8, 7)))
            .show_separator_line(false)
            .show(ui, |ui| self.panel_contents(ui, &t, false));
        let side = if i18n::rtl() { egui::Panel::left("side") } else { egui::Panel::right("side") };
        let side_margin = if i18n::rtl() { egui::Margin { left: 16, right: 4, top: 4, bottom: 8 } } else { egui::Margin { left: 4, right: 16, top: 4, bottom: 8 } };
        if self.settings_open {
            side.exact_size(380.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(t.bg_base).inner_margin(side_margin))
                .show_separator_line(false)
                .show(ui, |ui| {
                    self.sidebar(ui, &t);
                });
        }
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().inner_margin(egui::Margin { left: 16, right: 16, top: 4, bottom: 8 }))
            .show(ui, |ui| self.stage(ui, &t));

        self.palette_ui(&ctx, &t);
        self.setup_ui(&ctx, &t);
        self.toasts_ui(&ctx, &t);
        self.extra_windows(&ctx, &t);
        if self.reopen_requested {
            self.reopen_requested = false;
            if let Some(storage) = frame.storage_mut() {
                self.save(storage);
                storage.flush();
            }
            if permissions::relaunch() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.perm_note = Some("Couldn't reopen Studio Record.".into());
            }
        }

        // Keep the preview moving even while the window is in the background.
        ctx.request_repaint_after(Duration::from_millis(16));
        self.screenshot_step(&ctx);
    }
}

impl StudioApp {
    fn keyboard(&mut self, ctx: &egui::Context) {
        let typing = ctx.egui_wants_keyboard_input();
        let (cmd_k, digits, esc, cmd_r) = ctx.input(|i| {
            let cmd_k = i.modifiers.command && i.key_pressed(egui::Key::K);
            let cmd_r = i.modifiers.command && i.key_pressed(egui::Key::R);
            let keys = [egui::Key::Num1, egui::Key::Num2, egui::Key::Num3, egui::Key::Num4, egui::Key::Num5, egui::Key::Num6, egui::Key::Num7, egui::Key::Num8, egui::Key::Num9];
            let d = keys.iter().position(|k| i.key_pressed(*k) && !i.modifiers.command && !i.modifiers.alt);
            (cmd_k, d, i.key_pressed(egui::Key::Escape), cmd_r)
        });
        if cmd_k {
            self.palette = if self.palette.is_some() { None } else { Some(Palette { query: String::new(), selected: 0, opened: Instant::now() }) };
        }
        if esc {
            self.palette = None;
        }
        if cmd_r && self.palette.is_none() {
            self.toggle_record();
        }
        if !typing && self.palette.is_none() && !egui::Popup::is_any_open(ctx) {
            if let Some(i) = digits {
                self.switch_scene(i);
            }
            // Presentation clickers send arrows / Page Up / Page Down.
            let ours = Instant::now() < self.synthetic_until;
            let (fwd, back) = ctx.input(|i| {
                if ours || !i.focused {
                    return (false, false);
                }
                (
                    i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::PageDown) || i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::PageUp),
                )
            });
            if fwd {
                self.slide(true);
            }
            if back {
                self.slide(false);
            }
        }
    }

    fn stage(&mut self, ui: &mut Ui, t: &Tokens) {
        let layout = self.s.scenes.get(self.s.active_scene).map(|scene| scene.layout);
        let roles = layout.map(|layout| layout.roles()).unwrap_or_default();
        egui::Frame::new().fill(t.bg_surface)
            .corner_radius(CornerRadius::same(R))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                widgets::row(ui, |ui| {
                    if widgets::icon_button(ui, t, Icon::Mirror, "Mirror the camera", self.s.mix.mirror_camera).clicked() {
                        self.run(ui.ctx(), Command::Mirror);
                    }
                    if !roles.contains(&Role::Link) || !cfg!(target_os = "macos") {
                        for role in roles.iter().copied() {
                            let index = self.s.active_scene;
                            if role == Role::Screen && self.s.scenes.get(index).is_some_and(|scene| scene.window.is_some()) {
                                let previous = self.active_device(Role::Screen).clone();
                                let mut choice = previous.clone();
                                self.window_picker(ui, "stage-window", &mut choice);
                                if choice != previous {
                                    if let Some(window) = &mut self.s.scenes[index].window {
                                        window.device = choice;
                                    }
                                    self.apply_scene_changes(previous);
                                }
                                continue;
                            }
                            let devices = self.devices_for(role);
                            let current = self.active_device(role).clone();
                            let selected = devices.iter().find(|device| Some(&device.id) == current.as_ref());
                            let label = selected.map(|device| device.name.as_str()).unwrap_or_else(|| role.label());
                            let mut choice = None;
                            egui::ComboBox::from_id_salt(("stage-source", role)).selected_text(label).show_ui(ui, |ui| {
                                for device in devices {
                                    if ui.selectable_label(Some(&device.id) == current.as_ref(), &device.name).clicked() {
                                        choice = Some(device.id.clone());
                                    }
                                }
                            });
                            if let Some(id) = choice {
                                *self.s.device_for_mut(role) = Some(id);
                            }
                        }
                    }
                });
                if roles.contains(&Role::Link) {
                    self.link_bar(ui, t);
                }
            });
        ui.add_space(S12);
        let avail = ui.available_size();
        let mon_w = avail.x.min(avail.y.max(0.0) * 16.0 / 9.0);
        ui.add_space(((avail.y - mon_w * 9.0 / 16.0) / 2.0).max(0.0));
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(mon_w, mon_w * 9.0 / 16.0), Sense::hover());
            self.monitor(ui, t, rect);
        });
    }

    /// The Link bar: slide Back / Next, the address, Load, page controls.
    fn link_bar(&mut self, ui: &mut Ui, t: &Tokens) {
        let has_link = self.link.as_ref().is_some_and(|l| !l.url.is_empty());
        let h = 36.0;
        #[cfg(target_os = "macos")]
        let mut local_file = None;
        widgets::row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add_enabled_ui(has_link, |ui| {
                if widgets::button(ui, t, Variant::Outline, None, "‹  Back", None, Some(84.0), h).on_hover_tr("Previous slide  (←)").clicked() {
                    self.slide(false);
                }
                if widgets::button(ui, t, Variant::Outline, None, "Next  ›", None, Some(84.0), h).on_hover_tr("Next slide  (→, Space)").clicked() {
                    self.slide(true);
                }
            });
            ui.add_space(6.0);
            #[cfg(target_os = "macos")]
            if widgets::icon_button(ui, t, Icon::Folder, "Open a local file", false).clicked() {
                local_file = choose_local_url(false).and_then(|url| url.absoluteString()).map(|url| url.to_string());
            }
            let right_w = 84.0 + 6.0 + 32.0 * 4.0 + 6.0 * 4.0;
            let field_w = (ui.available_width() - right_w).max(160.0);
            let (frect, _) = ui.allocate_exact_size(vec2(field_w, h), Sense::hover());
            let focused_id = egui::Id::unique("link-field");
            let focused = ui.ctx().memory(|m| m.has_focus(focused_id));
            ui.painter().rect(
                frect,
                CornerRadius::same(R_SM + 2),
                t.bg_surface,
                Stroke::new(1.0, if focused { t.accent.gamma_multiply(0.6) } else { t.border_default }),
                StrokeKind::Inside,
            );
            if focused {
                ui.painter().rect_stroke(frect.expand(2.0), CornerRadius::same(R_SM + 4), Stroke::new(2.0, t.accent_soft), StrokeKind::Outside);
            }
            let rtl = i18n::rtl();
            let icon_c = if rtl { frect.right_center() - vec2(18.0, 0.0) } else { frect.left_center() + vec2(18.0, 0.0) };
            icons::paint(ui.painter(), Rect::from_center_size(icon_c, vec2(16.0, 16.0)), Icon::External, t.text_tertiary);
            let inner = if rtl {
                Rect::from_min_max(frect.min + vec2(8.0, 0.0), frect.max - vec2(34.0, 0.0))
            } else {
                Rect::from_min_max(frect.min + vec2(34.0, 0.0), frect.max - vec2(8.0, 0.0))
            };
            let field_align = if rtl && self.link_input.is_empty() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
            let te = egui::TextEdit::singleline(&mut self.link_input)
                .id(focused_id)
                .hint_text(widgets::Txt::new("Paste a link to your slides — Google Slides, PowerPoint, Canva, a PDF…").font(font(14.0)))
                .font(font(13.0))
                .frame(egui::Frame::NONE)
                .align(field_align)
                .desired_width(inner.width());
            let resp = ui.put(inner, te);
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let load = widgets::button(ui, t, Variant::Outline, None, "Load", None, Some(84.0), h).on_hover_tr("Show this page in the Link scenes");
            if enter || load.clicked() {
                let u = self.link_input.clone();
                self.load_link(&u);
            }
            ui.add_enabled_ui(has_link, |ui| {
                if widgets::icon_button(ui, t, Icon::Refresh, "Reload the page", false).clicked() {
                    if let Some(l) = &self.link {
                        l.reload();
                    }
                }
                if cfg!(target_os = "macos") {
                    if widgets::icon_button(ui, t, Icon::Back, "Previous page", false).clicked() {
                        if let Some(l) = &self.link {
                            l.back();
                        }
                    }
                    if widgets::icon_button(ui, t, Icon::Forward, "Next page", false).clicked() {
                        if let Some(l) = &self.link {
                            l.forward();
                        }
                    }
                    let shown = self.link.as_ref().is_some_and(|l| l.shown());
                    if widgets::icon_button(ui, t, Icon::Window, "Show the page to click, scroll or sign in", shown).clicked() {
                        if let Some(l) = &mut self.link {
                            l.set_shown(!shown);
                        }
                    }
                }
            });
        });
        #[cfg(target_os = "macos")]
        if let Some(url) = local_file {
            self.load_link(&url);
        }
    }

    fn monitor(&mut self, ui: &mut Ui, t: &Tokens, rect: Rect) {
        let p = ui.painter().clone();
        let recording = self.recording.is_some();
        let radius = CornerRadius::same(theme::R_LG);
        p.rect_filled(rect, radius, t.monitor_bg);
        if let Some(tex) = &self.program_tex {
            p.add(egui::Shape::Rect(
                egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
            ));
        }

        // Explain empty slots right where they appear.
        let scene = self.s.scenes.get(self.s.active_scene);
        let layout = scene.map_or(Layout::Full(Role::Camera), |scene| scene.layout);
        let any_live = layout.roles().iter().any(|r| self.role_live(*r));
        for (role, b, round) in mixer::layout_boxes(layout, scene.and_then(|scene| scene.overlay), &self.s.mix) {
            if self.role_live(role) {
                continue;
            }
            let r = Rect::from_min_size(rect.min + vec2(b[0] * rect.width(), b[1] * rect.height()), vec2(b[2] * rect.width(), b[3] * rect.height()));
            let full = b[2] > 0.9;
            if !full || any_live {
                let rr = if round { CornerRadius::same(255) } else { CornerRadius::same(R_SM + 2) };
                p.rect(r.shrink(if full { 0.0 } else { 1.0 }), rr, Color32::from_white_alpha(6), Stroke::new(1.0, Color32::from_white_alpha(28)), StrokeKind::Inside);
            }
            let (title, detail) = self.role_message(role);
            let big = r.width() > 360.0;
            let icon_size = if big { 28.0 } else { 18.0 };
            let c = r.center();
            let ic = match role {
                Role::Camera => Icon::Camera,
                Role::Screen => Icon::Screen,
                Role::Tablet => Icon::Tablet,
                Role::Link => Icon::Link,
            };
            let fg = Color32::from_white_alpha(200);
            let fg2 = Color32::from_white_alpha(120);
            if big {
                icons::paint(&p, Rect::from_center_size(c - vec2(0.0, 36.0), vec2(icon_size, icon_size)), ic, fg2);
                widgets::paint_text(&p, c, Align2::CENTER_CENTER, &tr(&title), font_medium(16.0), fg);
                widgets::paint_text(&p, c + vec2(0.0, 24.0), Align2::CENTER_CENTER, &tr(&detail), font(13.0), fg2);
            } else {
                icons::paint(&p, Rect::from_center_size(c - vec2(0.0, 12.0), vec2(icon_size, icon_size)), ic, fg2);
                widgets::paint_text(&p, c + vec2(0.0, 10.0), Align2::CENTER_CENTER, &tr(&title), font_medium(12.0), fg);
            }
        }

        let status = if self.mixer.hold() {
            Some("Paused")
        } else if recording {
            Some("Record")
        } else if self.vcam.as_ref().is_some_and(|vcam| matches!(vcam.status(), VcamStatus::On { .. })) {
            Some("Live")
        } else {
            None
        };
        if let Some(status) = status {
            let g = widgets::text_galley(&p, &tr(status), font_medium(12.0), t.accent);
            let size = g.size() + vec2(36.0, 10.0);
            let left = if i18n::rtl() { rect.right() - size.x - 12.0 } else { rect.left() + 12.0 };
            let badge = Rect::from_min_size(pos2(left, rect.top() + 12.0), size);
            p.rect(badge, CornerRadius::same(R_SM), t.bg_surface,
                Stroke::new(1.0, t.accent.gamma_multiply(0.5)), StrokeKind::Inside);
            p.circle_stroke(badge.left_center() + vec2(12.0, 0.0), 4.0, Stroke::new(1.5, t.accent));
            p.galley(badge.min + vec2(24.0, 5.0), g, t.accent);
        }

        // Tally frame.
        let border = if recording { Stroke::new(2.0, t.accent) } else { Stroke::new(1.0, t.border_subtle) };
        p.rect_stroke(rect, radius, border, StrokeKind::Outside);
    }

    fn role_live(&self, role: Role) -> bool {
        if role == Role::Link && cfg!(target_os = "macos") {
            return self.link.as_ref().is_some_and(|l| l.slot.get().is_some());
        }
        if !self.live {
            return false;
        }
        if role == Role::Camera && !self.s.camera_on {
            return false;
        }
        if role == Role::Link && cfg!(target_os = "macos") {
            return self.link.as_ref().is_some_and(|l| l.slot.get().is_some());
        }
        self.sources.get(&role).map(|h| h.slot.get().is_some()).unwrap_or(false)
    }

    fn role_message(&self, role: Role) -> (String, String) {
        let label = role.label();
        if role == Role::Camera && !self.s.camera_on {
            return ("Video is off".into(), "Turn it back on with Video in the control panel.".into());
        }
        if role == Role::Link && cfg!(target_os = "macos") {
            return match &self.link {
                Some(l) if !l.url.is_empty() => {
                    if let Some(e) = l.error.lock().clone() {
                        ("The page didn't open".into(), e)
                    } else {
                        ("Opening the page…".into(), short_url(&l.url, 64))
                    }
                }
                _ => ("No link yet".into(), "Paste a link to your slides in the bar above and press Load.".into()),
            };
        }
        if role == Role::Link && self.s.link_window.is_none() {
            return (
                "No link window".into(),
                "Load the link (it opens in your browser), then pick that browser window under Sources → Link.".into(),
            );
        }
        let Some(id) = self.active_device(role) else {
            return match role {
                Role::Tablet => (
                    "No iPad yet".into(),
                    if cfg!(target_os = "macos") {
                        "Connect it with a cable and unlock it — it appears automatically.".into()
                    } else {
                        "Pick a capture adapter or display under Sources.".into()
                    },
                ),
                _ => (
                    match role {
                        Role::Camera => "No camera chosen",
                        Role::Screen => "No screen or window chosen",
                        _ => "No link chosen",
                    }
                    .into(),
                    "Choose one under Sources.".into(),
                ),
            };
        };
        if !self.live {
            let name = self.device(id).map(|d| i18n::tr_device_name(&d.name)).unwrap_or_else(|| label.to_string());
            return (name, "Starts when Studio Record opens".into());
        }
        let Some(dev) = self.device(id) else {
            return (trf("{} disconnected", &[&tr(label)]), "Plug it back in and it resumes on its own.".into());
        };
        match self.sources.get(&role).map(|h| h.state()) {
            Some(SourceState::NeedsPermission(Permission::Camera)) => ("Camera access is off".into(), "Allow Studio Record in Privacy settings.".into()),
            Some(SourceState::NeedsPermission(Permission::ScreenRecording)) => {
                ("Screen recording is off".into(), "Allow Studio Record in Privacy settings, then reopen it.".into())
            }
            Some(SourceState::Error(e)) => (trf("{} isn't available", &[&i18n::tr_device_name(&dev.name)]), e),
            Some(SourceState::Waiting(w)) => (i18n::tr_device_name(&dev.name), w),
            _ => (i18n::tr_device_name(&dev.name), "Starting…".into()),
        }
    }

    // -- sidebar ---------------------------------------------------------------

    fn sidebar(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.spacing_mut().item_spacing.y = S8;
        widgets::row(ui, |ui| {
            widgets::label(ui, widgets::Txt::new("Settings").font(font_semibold(18.0)).color(t.text_primary));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                if widgets::icon_button(ui, t, Icon::Close, "Close settings", false).clicked() {
                    self.settings_open = false;
                }
            });
        });
        if let Some(tab) = widgets::segmented(ui, t, "settings-tabs",
            &["Scenes", "Sources", "Output", "Panel"], self.settings_tab, ui.available_width())
        {
            self.settings_tab = tab;
        }
        ui.add_space(S8);
        egui::ScrollArea::vertical().id_salt(("settings-content", self.settings_tab))
            .auto_shrink([false, false]).show(ui, |ui| match self.settings_tab {
                0 => self.scene_settings(ui, t),
                1 => {
                    let issues = self.setup_issues();
                    let label = if issues == 0 { "Setup check".into() } else { trf("Setup check · {}", &[&issues]) };
                    if widgets::button(ui, t, Variant::Outline, Some(Icon::Check), &label, None, Some(ui.available_width()), 34.0).clicked() {
                        self.setup_open = true;
                    }
                    for role in Role::DEVICES {
                        self.source_card(ui, t, role);
                    }
                    if cfg!(target_os = "macos") {
                        self.link_card(ui, t);
                    } else {
                        self.source_card(ui, t, Role::Link);
                    }
                }
                2 => self.output_card(ui, t),
                _ => self.look_card(ui, t),
            });
    }

    fn link_card(&mut self, ui: &mut Ui, t: &Tokens) {
        let (title, url, fps, live, loading) = match &self.link {
            Some(l) if !l.url.is_empty() => {
                let fr = l.slot.get().map(|f| (f.width, f.height));
                (l.title(), l.current_url().unwrap_or_else(|| l.url.clone()), l.fps.lock().fps(), fr, l.is_loading())
            }
            _ => (String::new(), String::new(), 0.0, None, false),
        };
        widgets::card(ui, t, |ui| {
            widgets::row(ui, |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                ui.painter().rect(r, CornerRadius::same(R_SM + 2), t.bg_inset, Stroke::new(1.0, t.border_subtle), StrokeKind::Inside);
                icons::paint(ui.painter(), Rect::from_center_size(r.center(), vec2(18.0, 18.0)), Icon::Link, t.text_primary);
                ui.add_space(S4);
                widgets::col(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    widgets::label(ui, widgets::Txt::new("Link").font(font_medium(14.0)).color(t.text_primary));
                    let (dot, text, pulse) = if url.is_empty() {
                        (t.text_tertiary, "No link loaded".to_string(), false)
                    } else if loading && live.is_none() {
                        (t.warning, "Opening the page…".to_string(), true)
                    } else if let Some((w, h)) = live {
                        (t.success, trf("Live  ·  {}×{}  ·  {} fps", &[&w, &h, &format!("{fps:.0}")]), false)
                    } else {
                        (t.warning, "Waiting for the page…".to_string(), true)
                    };
                    widgets::row(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::status_dot(ui, dot, pulse);
                        widgets::label(ui, widgets::Txt::new(text).font(font(12.0)).color(t.text_secondary));
                    });
                });
            });
            if !url.is_empty() {
                let shown_title = if title.is_empty() { url.clone() } else { title };
                ui.add(egui::Label::new(widgets::Txt::new(short_url(&shown_title, 48)).font(font_medium(13.0)).color(t.text_primary)).truncate());
                ui.add(egui::Label::new(widgets::Txt::new(short_url(&url, 60)).font(mono(11.0)).color(t.text_tertiary)).truncate());
                let shown = self.link.as_ref().is_some_and(|l| l.shown());
                let label = if shown { "Hide the page window" } else { "Show page to click or sign in" };
                if widgets::button(ui, t, Variant::Outline, Some(Icon::Window), label, None, Some(ui.available_width()), 32.0).clicked() {
                    if let Some(l) = &mut self.link {
                        l.set_shown(!shown);
                    }
                }
            } else {
                widgets::label(
                    ui,
                    widgets::Txt::new("Paste a link to your slides in the bar above the preview. Next and Back move the slides — also from the control panel and ⌃⌥← →.")
                        .font(font(12.0))
                        .color(t.text_tertiary),
                );
            }
            if !self.s.recent_links.is_empty() {
                let mut pick = None;
                egui::ComboBox::from_id_salt("recent-links")
                    .selected_text(widgets::Txt::new("Recent links").font(font(13.0)))
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for u in &self.s.recent_links {
                            if ui.selectable_label(false, widgets::Txt::new(short_url(u, 52)).font(font(12.0))).clicked() {
                                pick = Some(u.clone());
                            }
                        }
                    });
                if let Some(u) = pick {
                    self.load_link(&u);
                }
            }
        });
    }

    // -- setup check -------------------------------------------------------------

    fn setup_ui(&mut self, ctx: &egui::Context, t: &Tokens) {
        if !self.setup_open {
            return;
        }
        let screen = ctx.content_rect();
        let popup_was_open = egui::Popup::is_any_open(ctx);
        egui::Area::new(egui::Id::unique("setup-dim")).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha(110));
            if resp.clicked() {
                self.setup_open = false;
            }
        });
        let width = 650.0_f32.min(screen.width() - 24.0);
        let mut close = false;
        egui::Area::new(egui::Id::unique("setup"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos2(screen.center().x - width / 2.0, (screen.top() + 64.0).max(screen.center().y - 330.0)))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(t.bg_elevated)
                    .stroke(Stroke::new(1.0, t.border_default))
                    .corner_radius(CornerRadius::same(theme::R_LG))
                    .shadow(ui.visuals().popup_shadow)
                    .inner_margin(egui::Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_width(width - 48.0);
                        egui::ScrollArea::vertical().max_height((screen.height() - 120.0).max(180.0)).show(ui, |ui| {
                        widgets::row(ui, |ui| {
                            widgets::col(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                widgets::label(ui, widgets::Txt::new("Setup check").font(font_semibold(20.0)).color(t.text_primary));
                                widgets::label(
                                    ui,
                                    widgets::Txt::new("Everything Studio Record needs, with one button to fix each. It updates live.")
                                        .font(font(13.0))
                                        .color(t.text_secondary),
                                );
                            });
                            ui.with_layout(widgets::end(Align::Min), |ui| {
                                if widgets::button(ui, t, Variant::Outline, None, "Done", None, None, 32.0).clicked() {
                                    close = true;
                                }
                            });
                        });
                        ui.add_space(S16);
                        // Language first: it's the first thing a new person chooses.
                        widgets::row(ui, |ui| {
                            widgets::label(ui, widgets::Txt::new("Language").font(font_medium(14.0)).color(t.text_primary));
                            ui.with_layout(widgets::end(Align::Center), |ui| {
                                self.lang_picker(ui, 200.0, "lang-setup");
                            });
                        });
                        ui.add_space(S8);
                        #[cfg(target_os = "macos")]
                        if self.live && permissions::bundle_id().is_none() {
                            // A bare program can't show macOS permission dialogs:
                            // the request is charged to whatever app started it.
                            let mut reopen = false;
                            Self::setup_row(
                                ui,
                                t,
                                Icon::Alert,
                                "Open Studio Record as an app first",
                                Some(false),
                                "macOS only shows the Allow dialogs to a real app. This installs Studio Record in your Applications folder and reopens it there.",
                                |ui| {
                                    if widgets::button(ui, t, Variant::Primary, None, "Reopen as app", None, Some(128.0), 32.0).clicked() {
                                        reopen = true;
                                    }
                                },
                            );
                            if reopen {
                                if crate::macapp::relaunch_as_app_if_needed(&[]) {
                                    std::process::exit(0);
                                }
                                self.perm_note = Some("Couldn't reopen as an app. Build it with the bundle script and open Studio Record.app.".into());
                            }
                            ui.add_space(S8);
                        }
                        for k in [PermKind::Camera, PermKind::Microphone, PermKind::Screen] {
                            self.perm_row(ui, t, k);
                        }
                        self.vcam_row(ui, t);
                        self.bridge_row(ui, t);
                        ui.add_space(S8);
                        let mic_ready = self.recording.as_ref().and_then(|recording| recording.microphone.as_ref())
                            .or_else(|| self.mic_meter.as_ref().map(|(_, _, track)| track))
                            .is_some_and(|track| matches!(track.state(), InputState::Receiving));
                        let screen_ready = self.screen_audio_feed.level() > 0.001;
                        widgets::label(ui, widgets::Txt::new(if mic_ready { "Microphone input is active" } else { "Waiting for microphone input" }).font(font(12.0)));
                        widgets::label(ui, widgets::Txt::new(if screen_ready { "Screen audio detected" } else { "Play audio from the selected screen or app to check the signal" }).font(font(12.0)));
                        let recording = self.recording.is_some();
                        if ui.button(widgets::Txt::new(if recording { "Stop recording" } else { "Start recording" })).clicked() {
                            self.toggle_record();
                        }
                        if let Some(n) = &self.perm_note {
                            ui.add_space(S8);
                            widgets::label(ui, widgets::Txt::new(n).font(font(12.0)).color(t.text_tertiary));
                        }
                        });
                    });
            });
        if close || (!popup_was_open && ctx.input(|i| i.key_pressed(egui::Key::Escape))) {
            self.setup_open = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setup_row(ui: &mut Ui, t: &Tokens, icon: Icon, title: &str, ok: Option<bool>, detail: &str, add: impl FnOnce(&mut Ui)) {
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(t.bg_surface)
            .stroke(Stroke::new(1.0, t.border_subtle))
            .corner_radius(CornerRadius::same(R))
            .inner_margin(egui::Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                widgets::row(ui, |ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                    let c = match ok {
                        Some(true) => t.success,
                        Some(false) => t.warning,
                        None => t.text_tertiary,
                    };
                    ui.painter().rect(r, CornerRadius::same(R_SM + 2), t.bg_inset, Stroke::new(1.0, t.border_subtle), StrokeKind::Inside);
                    icons::paint(ui.painter(), Rect::from_center_size(r.center(), vec2(18.0, 18.0)), icon, t.text_primary);
                    ui.painter().circle_filled(r.right_top() + vec2(-3.0, 3.0), 4.0, c);
                    ui.add_space(S4);
                    widgets::col(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.set_max_width(290.0);
                        widgets::label(ui, widgets::Txt::new(title).font(font_medium(14.0)).color(t.text_primary));
                        widgets::label(ui, widgets::Txt::new(detail).font(font(12.0)).color(t.text_secondary));
                    });
                    ui.with_layout(widgets::end(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        add(ui);
                    });
                });
            });
    }

    fn perm_row(&mut self, ui: &mut Ui, t: &Tokens, k: PermKind) {
        let st = if self.live { self.perm(k) } else { PermStatus::NotAsked };
        let icon = match k {
            PermKind::Camera => Icon::Camera,
            PermKind::Microphone => Icon::Mic,
            PermKind::Screen => Icon::Screen,
        };
        let live_note = match k {
            PermKind::Camera => self.sources.get(&Role::Camera).and_then(|h| {
                h.slot.get().map(|f| trf("Working — {} · {}×{} · {} fps", &[&h.device.name, &f.width, &f.height, &format!("{:.0}", h.fps())]))
            }),
            PermKind::Screen => self.sources.get(&Role::Screen).and_then(|h| h.slot.get().map(|_| trf("Working — sharing {}", &[&h.device.name]))),
            PermKind::Microphone => None,
        };
        let detail = match st {
            PermStatus::Granted => live_note.unwrap_or_else(|| "Allowed".into()),
            PermStatus::NotAsked => "Not asked yet — press Allow and the system asks once.".into(),
            PermStatus::Denied => match k {
                PermKind::Screen => "Not allowed yet. Allow, switch Studio Record on in Settings, then Reopen.".into(),
                _ => "Turned off for Studio Record. Reset asks again from scratch.".into(),
            },
            PermStatus::Restricted => "Blocked by this computer's management profile.".into(),
        };
        let mut action: Option<u8> = None;
        Self::setup_row(ui, t, icon, k.label(), Some(st == PermStatus::Granted), &detail, |ui| match st {
            PermStatus::Granted => {
                let (r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                icons::paint(ui.painter(), r, Icon::Check, t.success);
            }
            PermStatus::NotAsked => {
                let can_ask = !cfg!(target_os = "macos") || !self.live || permissions::bundle_id().is_some();
                let r = ui.add_enabled_ui(can_ask, |ui| widgets::button(ui, t, Variant::Primary, None, "Allow", None, Some(92.0), 32.0)).inner;
                if r.clicked() {
                    action = Some(1);
                }
            }
            PermStatus::Denied | PermStatus::Restricted => {
                if k == PermKind::Screen {
                    if widgets::button(ui, t, Variant::Outline, None, "Reopen", None, Some(80.0), 32.0).on_hover_tr("Screen recording applies after a restart").clicked() {
                        action = Some(4);
                    }
                    if widgets::button(ui, t, Variant::Primary, None, "Allow", None, Some(80.0), 32.0).clicked() {
                        action = Some(1);
                    }
                } else {
                    if widgets::button(ui, t, Variant::Ghost, None, "Settings", None, None, 32.0).clicked() {
                        action = Some(3);
                    }
                    if widgets::button(ui, t, Variant::Primary, None, "Reset & ask", None, Some(112.0), 32.0)
                        .on_hover_tr("Clears a stuck approval and shows the system question again")
                        .clicked()
                    {
                        action = Some(2);
                    }
                }
            }
        });
        match action {
            Some(1) => {
                if k == PermKind::Screen {
                    permissions::request(k, |_| {});
                    permissions::open_settings(k);
                    self.perm_note = Some("In Settings, switch Studio Record on under Screen & System Audio Recording, then press Reopen.".into());
                } else {
                    let ctx2 = ui.ctx().clone();
                    permissions::request(k, move |_| ctx2.request_repaint());
                    self.perm_note = Some(trf("macOS is asking about the {} — answer the dialog.", &[&tr(k.label()).to_lowercase()]));
                }
            }
            Some(2) => match permissions::reset(k) {
                Ok(()) => {
                    permissions::request(k, |_| {});
                    self.perm_note = Some(trf("{} permission reset — answer the question that just appeared.", &[&tr(k.label())]));
                }
                Err(e) => {
                    self.perm_note = Some(trf("Couldn't reset ({}). Opening Settings instead.", &[&e]));
                    permissions::open_settings(k);
                }
            },
            Some(3) => permissions::open_settings(k),
            Some(4) => self.reopen_requested = true,
            _ => {}
        }
        if action.is_some() {
            self.perms_at = Instant::now() - Duration::from_secs(5);
        }
    }

    fn vcam_row(&mut self, ui: &mut Ui, t: &Tokens) {
        let ready = !self.vcam_targets.is_empty();
        let on = self.vcam.as_ref().map(|v| v.status());
        let target = self.s.vcam_target.clone().or_else(|| self.vcam_targets.first().cloned()).unwrap_or_default();
        let detail = match (&on, ready) {
            (Some(VcamStatus::On { target }), _) => trf("Live — in Meet, Zoom or Teams choose the camera \"{}\".", &[target]),
            (_, true) => trf("Driver ready (\"{}\"). Turn it on, then pick it as your camera in the call.", &[&target]),
            (_, false) if cfg!(target_os = "macos") => {
                "One-time: install the free OBS Studio, open it once, click Start Virtual Camera and Allow, then quit OBS.".into()
            }
            (_, false) if cfg!(target_os = "linux") => "One-time: sudo modprobe v4l2loopback exclusive_caps=1 card_label=\"Studio Record\"".into(),
            _ => "One-time: install the free OBS Studio (it adds \u{201c}OBS Virtual Camera\u{201d}).".into(),
        };
        let mut toggle = false;
        Self::setup_row(ui, t, Icon::Broadcast, "Camera for calls", Some(ready), &detail, |ui| {
            if ready {
                let label = if on.is_some() { "Turn off" } else { "Turn on" };
                if widgets::button(ui, t, if on.is_some() { Variant::Outline } else { Variant::Primary }, None, label, None, Some(92.0), 32.0).clicked() {
                    toggle = true;
                }
            } else if widgets::button(ui, t, Variant::Outline, Some(Icon::External), "Get driver", None, None, 32.0).clicked() {
                let url = if cfg!(target_os = "linux") { "https://github.com/umlaeute/v4l2loopback#install" } else { "https://obsproject.com/download" };
                let _ = open::that(url);
            }
        });
        if toggle {
            self.toggle_vcam();
        }
    }

    fn bridge_row(&mut self, ui: &mut Ui, t: &Tokens) {
        let virt = self.outputs.iter().find(|n| audio_bridge::is_virtual_name(n)).cloned();
        let on = self.bridge.is_some();
        let detail = match (&virt, on) {
            (_, true) => "Live — choose it as the microphone in your call (Mute here mutes the call too).".to_string(),
            (Some(v), false) => trf("Optional. \"{}\" found — turn on to send your voice through Studio Record.", &[v]),
            (None, false) => "Optional. Calls can use your microphone directly. For one Mute button for everything, add a free virtual mic.".into(),
        };
        let mut toggle = false;
        Self::setup_row(ui, t, Icon::Mic, "Audio for calls", if on { Some(true) } else { None }, &detail, |ui| {
            if virt.is_some() {
                if widgets::button(ui, t, Variant::Outline, None, if on { "Turn off" } else { "Turn on" }, None, Some(92.0), 32.0).clicked() {
                    toggle = true;
                }
            } else if widgets::button(ui, t, Variant::Ghost, Some(Icon::External), "Get virtual mic", None, None, 32.0).clicked() {
                let url = if cfg!(target_os = "macos") {
                    "https://existential.audio/blackhole/"
                } else if cfg!(windows) {
                    "https://vb-audio.com/Cable/"
                } else {
                    "https://wiki.archlinux.org/title/PulseAudio/Examples"
                };
                let _ = open::that(url);
            }
        });
        if toggle {
            self.toggle_bridge();
        }
    }

    fn devices_for(&self, role: Role) -> Vec<DeviceInfo> {
        let candidates: Vec<DeviceInfo> = self
            .devices
            .iter()
            .filter(|d| match role {
                Role::Camera => d.kind == DeviceKind::Camera,
                Role::Screen => d.kind == DeviceKind::Display || d.kind == DeviceKind::Window,
                Role::Tablet => d.kind != DeviceKind::Window,
                Role::Link => d.kind == DeviceKind::Window,
            })
            .cloned()
            .collect();
        let mut candidates = candidates;
        if role == Role::Camera {
            candidates.sort_by_key(|d| d.is_virtual);
        }
        if role == Role::Tablet {
            // iPads first, then displays (Sidecar / AirPlay), then cameras (capture adapters).
            candidates.sort_by_key(|d| match d.kind {
                DeviceKind::MobileScreen => 0,
                DeviceKind::Display => 1,
                DeviceKind::Camera => 2,
                DeviceKind::Window => 3,
            });
        }
        candidates
    }

    fn source_card(&mut self, ui: &mut Ui, t: &Tokens, role: Role) {
        let candidates = self.devices_for(role);
        let current = self.s.device_for(role).clone();
        let current_dev = current.as_ref().and_then(|id| self.device(id)).cloned();
        let state = self.sources.get(&role).map(|h| h.state());
        let fps = self.sources.get(&role).map(|h| h.fps()).unwrap_or(0.0);
        let frame_dims = self.sources.get(&role).and_then(|h| h.slot.get()).map(|f| (f.width, f.height));

        widgets::card(ui, t, |ui| {
            widgets::row(ui, |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                ui.painter().rect(r, CornerRadius::same(R_SM + 2), t.bg_inset, Stroke::new(1.0, t.border_subtle), StrokeKind::Inside);
                let ic = match role {
                    Role::Camera => Icon::Camera,
                    Role::Screen => Icon::Screen,
                    Role::Tablet => Icon::Tablet,
                Role::Link => Icon::Link,
                };
                icons::paint(ui.painter(), Rect::from_center_size(r.center(), vec2(18.0, 18.0)), ic, t.text_primary);
                ui.add_space(S4);
                widgets::col(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    widgets::label(ui, widgets::Txt::new(role.label()).font(font_medium(14.0)).color(t.text_primary));
                    let (dot, text, pulse) = status_line(t, self.live, &current, current_dev.as_ref(), state.as_ref(), fps, frame_dims);
                    widgets::row(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::status_dot(ui, dot, pulse);
                        widgets::label(ui, widgets::Txt::new(text).font(font(12.0)).color(t.text_secondary));
                    });
                });
                if role == Role::Camera {
                    ui.with_layout(widgets::end(Align::Center), |ui| {
                        let mut on = self.s.camera_on;
                        if widgets::switch(ui, t, &mut on).on_hover_tr("Video on / off (the camera light goes out)").changed() {
                            self.toggle_camera();
                        }
                    });
                }
            });
            ui.add_space(S4);
            let selected_text = current_dev.as_ref().map(|d| i18n::tr_device_name(&d.name)).unwrap_or_else(|| {
                if current.is_some() {
                    "Disconnected".into()
                } else {
                    "None".into()
                }
            });
            let mut choice = current.clone();
            egui::ComboBox::from_id_salt(("dev", role.label()))
                .selected_text(widgets::Txt::new(selected_text).font(font(13.0)))
                .width(ui.available_width())
                .height(360.0)
                .show_ui(ui, |ui| {
                    ui.set_min_width(280.0);
                    ui.selectable_value(&mut choice, None, widgets::Txt::new("None").color(t.text_secondary));
                    let mut last_kind = None;
                    for d in &candidates {
                        if (role == Role::Tablet || role == Role::Screen) && last_kind != Some(d.kind) {
                            last_kind = Some(d.kind);
                            ui.add_space(4.0);
                            widgets::label(
                                ui,
                                widgets::Txt::new(match d.kind {
                                    DeviceKind::MobileScreen => "iPad & iPhone (cable)",
                                    DeviceKind::Display => "Displays (Sidecar, AirPlay receiver)",
                                    DeviceKind::Camera => "Capture adapters & cameras",
                                    DeviceKind::Window => "Single windows (only that window is shared)",
                                })
                                .font(font_medium(11.0))
                                .color(t.text_tertiary),
                            );
                        }
                        let label = widgets::Txt::new(format!("{}   {}", i18n::tr_device_name(&d.name), i18n::tr_parts(&d.detail))).font(font(13.0));
                        ui.selectable_value(&mut choice, Some(d.id.clone()), label);
                    }
                    if candidates.is_empty() {
                        widgets::label(ui, widgets::Txt::new("Nothing found yet").color(t.text_tertiary));
                    }
                });
            if choice != current {
                *self.s.device_for_mut(role) = choice;
            }
            // Contextual help.
            match (&state, role) {
                (Some(SourceState::NeedsPermission(_)), _) => {
                    widgets::label(ui, widgets::Txt::new("Waiting for your permission — it starts by itself once allowed.").font(font(12.0)).color(t.text_tertiary));
                    if widgets::button(ui, t, Variant::Primary, Some(Icon::Check), "Fix in Setup check", None, Some(ui.available_width()), 32.0).clicked() {
                        self.setup_open = true;
                    }
                }
                (_, Role::Screen) if self.live && self.perm(PermKind::Screen) != PermStatus::Granted => {
                    widgets::label(
                        ui,
                        widgets::Txt::new("Allow screen recording in Setup check to share your screen or a single window.")
                            .font(font(12.0))
                            .color(t.text_tertiary),
                    );
                }
                (_, Role::Link) if current_dev.is_none() => {
                    widgets::label(
                        ui,
                        widgets::Txt::new("Load your link in the bar above — it opens in your browser. Then choose that browser window here.")
                            .font(font(12.0))
                            .color(t.text_tertiary),
                    );
                }
                (_, Role::Tablet) if current_dev.is_none() => {
                    let help = if cfg!(target_os = "macos") {
                        "Plug the iPad in with a USB cable, unlock it and tap Trust. It shows up here on its own — no app needed on the iPad."
                    } else {
                        "Connect the iPad through an HDMI capture adapter (it appears as a camera), or mirror it to an AirPlay receiver app and choose that display."
                    };
                    widgets::label(ui, widgets::Txt::new(help).font(font(12.0)).color(t.text_tertiary));
                }
                _ => {}
            }
        });
    }

    fn recording_audio_ui(&mut self, ui: &mut Ui, t: &Tokens) {
        let active = self.recording.is_some();
        let full = ui.available_width();
        widgets::caption(ui, t, "Recording audio");
        widgets::row(ui, |ui| {
            widgets::label(ui, widgets::Txt::new("Microphone").font(font_medium(13.0)).color(t.text_primary));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                ui.add_enabled_ui(!active, |ui| {
                    widgets::switch(ui, t, &mut self.s.record_audio)
                        .accessible_name(tr("Record your voice with the video"))
                        .on_hover_tr("Record your voice with the video");
                });
            });
        });
        if self.s.record_audio {
            let sel = self.s.mic.clone().unwrap_or_else(|| "System default".into());
            let mut choice = self.s.mic.clone();
            ui.add_enabled_ui(!active, |ui| {
                egui::ComboBox::from_id_salt("mic")
                    .selected_text(widgets::Txt::new(sel).font(font(13.0)))
                    .width(ui.available_width())
                    .truncate()
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut choice, None, widgets::Txt::new("System default"));
                        for m in &self.mics {
                            ui.selectable_value(&mut choice, Some(m.clone()), m);
                        }
                    })
                    .response
                    .accessible_name(tr("Microphone"));
            });
            if choice != self.s.mic {
                self.s.mic = choice;
                if self.bridge.is_some() {
                    self.toggle_bridge();
                    self.toggle_bridge();
                }
            }
            let rec = self.recording.as_ref();
            Self::audio_fader(
                ui, t, "Microphone volume", &mut self.s.mic_volume,
                rec.and_then(|r| r.microphone.as_deref()), rec.is_some_and(Recording::is_paused),
            );
            if self.live && self.perm(PermKind::Microphone) != PermStatus::Granted
                && widgets::button(ui, t, Variant::Outline, None, "Allow microphone in Setup check", None, Some(full), 32.0).clicked()
            {
                self.setup_open = true;
            }
        }
        let muted = self.s.mic_muted;
        if widgets::button(
            ui, t, if muted { Variant::AccentOutline } else { Variant::Ghost },
            Some(if muted { Icon::MicOff } else { Icon::Mic }),
            if muted { "Unmute microphone" } else { "Mute microphone" },
            Some(if cfg!(target_os = "macos") { "⌃⌥M" } else { "Ctrl Alt M" }),
            Some(full), 32.0,
        ).clicked() {
            self.toggle_mute();
        }

        let supported = capture::screen_audio_supported();
        ui.separator();
        widgets::row(ui, |ui| {
            widgets::label(ui, widgets::Txt::new("Screen audio").font(font_medium(13.0)).color(t.text_primary));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                ui.add_enabled_ui(supported && !active, |ui| {
                    if widgets::switch(ui, t, &mut self.s.record_screen_audio)
                        .accessible_name(tr("Record screen audio"))
                        .on_hover_tr("Record screen audio")
                        .changed()
                    {
                        self.sources.remove(&Role::Screen);
                        self.mixer.set_source(Role::Screen, None);
                    }
                });
            });
        });
        if !supported {
            widgets::label(ui, widgets::Txt::new("Screen audio requires macOS 13 or later.").font(font(12.0)).color(t.text_tertiary));
            return;
        }
        if self.s.record_screen_audio {
            if self.s.screen.as_deref().and_then(|id| self.device(id)).is_none() {
                widgets::label(ui, widgets::Txt::new("Choose a screen or window in Sources.").font(font(12.0)).color(t.text_tertiary));
            } else if self.live && self.perm(PermKind::Screen) != PermStatus::Granted
                && widgets::button(ui, t, Variant::Outline, None, "Allow screen recording in Setup check", None, Some(full), 32.0).clicked()
            {
                self.setup_open = true;
            }
            let rec = self.recording.as_ref();
            Self::audio_fader(
                ui, t, "Screen audio volume", &mut self.s.screen_audio_volume,
                rec.and_then(|r| r.screen_audio.as_deref()), rec.is_some_and(Recording::is_paused),
            );
            let muted = self.s.screen_audio_muted;
            if widgets::button(
                ui, t, if muted { Variant::AccentOutline } else { Variant::Ghost }, None,
                if muted { "Unmute screen audio" } else { "Mute screen audio" }, None, Some(full), 32.0,
            ).clicked() {
                self.toggle_screen_mute();
            }
        } else {
            widgets::label(ui, widgets::Txt::new("Include sound from the selected screen or window’s app.").font(font(12.0)).color(t.text_tertiary));
        }
    }

    fn audio_fader(ui: &mut Ui, t: &Tokens, name: &str, volume: &mut u8, track: Option<&InputTrack>, paused: bool) {
        ui.scope(|ui| {
            widgets::col(ui, |ui| widgets::label(ui, widgets::Txt::new(name).font(font(12.0)).color(t.text_secondary)));
            ui.spacing_mut().slider_width = (ui.available_width() - 64.0).max(48.0);
            let changed = ui.add(egui::Slider::new(volume, 0..=100).suffix("%").trailing_fill(true))
                .accessible_name(tr(name))
                .changed();
            if let Some(track) = track {
                if changed {
                    track.set_volume(*volume);
                }
                widgets::meter(ui, t, if paused { 0.0 } else { track.level() }, ui.available_width());
                match track.state() {
                    InputState::Waiting if !paused => {
                        widgets::label(ui, widgets::Txt::new("Waiting for audio…").font(font(12.0)).color(t.text_tertiary));
                    }
                    InputState::Error(message) => {
                        widgets::label(ui, widgets::Txt::new("Audio unavailable").font(font(12.0)).color(t.danger)).on_hover_tr(message);
                    }
                    _ => {}
                }
            }
        });
    }

    fn output_card(&mut self, ui: &mut Ui, t: &Tokens) {
        let ctx = ui.ctx().clone();
        widgets::card(ui, t, |ui| {
            // Recording: THE primary action.
            let engine = self.engine.lock().clone();
            let full = ui.available_width();
            if let Some(rec) = &self.recording {
                let el = rec.elapsed().as_secs();
                let label = trf("Stop recording   {}", &[&format!("{:02}:{:02}:{:02}", el / 3600, (el / 60) % 60, el % 60)]);
                if widgets::button(ui, t, Variant::AccentOutline, Some(Icon::Stop), &label, None, Some(full), 40.0).clicked() {
                    self.toggle_record();
                }
            } else if !self.finishing.is_empty() {
                widgets::button(ui, t, Variant::Outline, None, "Saving recording…", None, Some(full), 40.0);
            } else {
                let hint = if cfg!(target_os = "macos") { "⌘R" } else { "Ctrl R" };
                let enabled = matches!(engine, Engine::Ready { .. });
                let r = ui.add_enabled_ui(enabled, |ui| widgets::button(ui, t, Variant::Primary, Some(Icon::Record), "Start recording", Some(hint), Some(full), 40.0)).inner;
                if r.clicked() {
                    self.toggle_record();
                }
            }
            match engine {
                Engine::Looking => {
                    widgets::label(ui, widgets::Txt::new("Checking the recording engine…").font(font(12.0)).color(t.text_tertiary));
                }
                Engine::Missing => {
                    widgets::label(
                        ui,
                        widgets::Txt::new("Recording uses FFmpeg, a free video engine. It isn't on this computer yet.")
                            .font(font(12.0))
                            .color(t.text_secondary),
                    );
                    if widgets::button(ui, t, Variant::Outline, None, "Set up recording (≈80 MB)", None, Some(full), 32.0).clicked() {
                        let msg = Arc::new(Mutex::new("Starting…".to_string()));
                        *self.engine.lock() = Engine::Downloading(msg.clone());
                        let e = self.engine.clone();
                        let c2 = ctx.clone();
                        std::thread::spawn(move || {
                            let r = recorder::download_ffmpeg(msg);
                            *e.lock() = match r {
                                Ok(p) => {
                                    let enc = recorder::pick_encoder(&p);
                                    Engine::Ready { path: p, encoder: enc }
                                }
                                Err(err) => Engine::Failed(err),
                            };
                            c2.request_repaint();
                        });
                    }
                }
                Engine::Downloading(m) => {
                    let m = m.lock().clone();
                    widgets::label(ui, widgets::Txt::new(m).font(font(12.0)).color(t.text_secondary));
                }
                Engine::Failed(e) => {
                    widgets::label(ui, widgets::Txt::new(trf("Setup failed: {}", &[&tr(&e)])).font(font(12.0)).color(t.danger));
                }
                Engine::Ready { .. } => {}
            }

            ui.add_space(S4);
            self.recording_audio_ui(ui, t);
            ui.add_space(S4);
            ui.separator();
            ui.add_space(S4);

            // Camera output for calls.
            let mut on = self.vcam.is_some();
            widgets::row(ui, |ui| {
                icons::paint(ui.painter(), Rect::from_center_size(ui.cursor().min + vec2(9.0, 10.0), vec2(18.0, 18.0)), Icon::Broadcast, t.text_primary);
                ui.add_space(26.0);
                widgets::col(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    widgets::label(ui, widgets::Txt::new("Camera for calls").font(font_medium(14.0)).color(t.text_primary));
                    widgets::label(ui, widgets::Txt::new("Teams, Meet and Zoom see this picture").font(font(12.0)).color(t.text_tertiary));
                });
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    if widgets::switch(ui, t, &mut on).changed() {
                        self.toggle_vcam();
                    }
                });
            });
            if let Some(v) = &self.vcam {
                match v.status() {
                    VcamStatus::Starting => {
                        widgets::label(ui, widgets::Txt::new("Connecting…").font(font(12.0)).color(t.text_tertiary));
                    }
                    VcamStatus::On { target } => {
                        widgets::row_wrapped(ui, |ui| {
                            widgets::status_dot(ui, t.success, false);
                            widgets::label(
                                ui,
                                widgets::Txt::new(trf("Live. In your call, pick the camera \"{}\".", &[&target]))
                                    .font(font(12.0))
                                    .color(t.text_secondary),
                            );
                        });
                    }
                    VcamStatus::NeedsDriver(msg) => {
                        widgets::label(ui, widgets::Txt::new(msg).font(font(12.0)).color(t.text_secondary));
                        if widgets::button(ui, t, Variant::Outline, Some(Icon::External), "Get the free camera driver", None, Some(full), 32.0).clicked() {
                            let url = if cfg!(target_os = "linux") {
                                "https://github.com/umlaeute/v4l2loopback#install"
                            } else {
                                "https://obsproject.com/download"
                            };
                            let _ = open::that(url);
                        }
                        widgets::label(
                            ui,
                            widgets::Txt::new(if cfg!(target_os = "macos") {
                                "After installing OBS, open it once and click Start Virtual Camera to approve the driver, then quit OBS."
                            } else {
                                "Studio Record connects automatically as soon as it's there."
                            })
                            .font(font(12.0))
                            .color(t.text_tertiary),
                        );
                    }
                    VcamStatus::Error(e) => {
                        widgets::label(ui, widgets::Txt::new(e).font(font(12.0)).color(t.danger));
                    }
                }
            }
            if self.vcam_targets.len() > 1 {
                let sel = self.s.vcam_target.clone().unwrap_or_else(|| "Automatic".into());
                let mut choice = self.s.vcam_target.clone();
                egui::ComboBox::from_id_salt("vcam-target").selected_text(widgets::Txt::new(&sel)).width(ui.available_width()).show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, None, widgets::Txt::new("Automatic"));
                    for n in &self.vcam_targets {
                        ui.selectable_value(&mut choice, Some(n.clone()), n);
                    }
                });
                if choice != self.s.vcam_target {
                    self.s.vcam_target = choice;
                    self.restart_vcam();
                }
            }
            // Audio for calls.
            let mut bon = self.bridge.is_some();
            widgets::row(ui, |ui| {
                icons::paint(ui.painter(), Rect::from_center_size(ui.cursor().min + vec2(9.0, 10.0), vec2(18.0, 18.0)), Icon::Mic, t.text_primary);
                ui.add_space(26.0);
                widgets::col(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    widgets::label(ui, widgets::Txt::new("Audio for calls").font(font_medium(14.0)).color(t.text_primary));
                    widgets::label(ui, widgets::Txt::new("Your voice through Studio Record, with Mute").font(font(12.0)).color(t.text_tertiary));
                });
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    if widgets::switch(ui, t, &mut bon).changed() {
                        self.toggle_bridge();
                    }
                });
            });
            if let Some(b) = &self.bridge {
                match b.status() {
                    BridgeStatus::On(dev) => {
                        let mic_name = audio_bridge_input_name(&dev);
                        widgets::row_wrapped(ui, |ui| {
                            widgets::status_dot(ui, t.success, false);
                            widgets::label(ui, widgets::Txt::new(trf("Live. In your call, pick the microphone \"{}\".", &[&mic_name])).font(font(12.0)).color(t.text_secondary));
                        });
                    }
                    BridgeStatus::Starting => {
                        widgets::label(ui, widgets::Txt::new("Connecting…").font(font(12.0)).color(t.text_tertiary));
                    }
                    BridgeStatus::Error(e) => {
                        widgets::label(ui, widgets::Txt::new(e).font(font(12.0)).color(t.danger));
                    }
                }
            }
            if widgets::button(ui, t, Variant::Ghost, Some(Icon::Window), "Open output window to share", None, Some(full), 32.0)
                .on_hover_tr("A clean window with just the picture — choose it when you share a window in a call.")
                .clicked()
            {
                self.output_window = true;
            }

            ui.add_space(S4);
            ui.separator();
            ui.add_space(S4);
            widgets::row(ui, |ui| {
                widgets::label(ui, widgets::Txt::new("Quality").font(font(13.0)).color(t.text_secondary));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    let busy = self.recording.is_some();
                    ui.add_enabled_ui(!busy, |ui| {
                        let sel = if self.s.mix.size == OutputSize::P720 { 0 } else { 1 };
                        if let Some(i) = widgets::segmented(ui, t, "quality", &["720p", "1080p"], sel, 140.0) {
                            let new = if i == 0 { OutputSize::P720 } else { OutputSize::P1080 };
                            if new != self.s.mix.size && !busy {
                                self.s.mix.size = new;
                                self.push_mix_settings();
                                self.restart_sources();
                                self.restart_vcam();
                            }
                        }
                    });
                });
            });
            widgets::row(ui, |ui| {
                widgets::label(ui, widgets::Txt::new("Saves to").font(font(13.0)).color(t.text_secondary));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    if widgets::icon_button(ui, t, Icon::Folder, "Open the recordings folder", false).clicked() {
                        self.run(&ctx, Command::OpenFolder);
                    }
                    let f = self.s.folder();
                    let short = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let parent = f.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    widgets::label(ui, widgets::Txt::new(format!("{parent} / {short}")).font(mono(12.0)).color(t.text_primary)).on_hover_tr(f.display().to_string());
                });
            });
            ui.checkbox(&mut self.s.high_quality, tr("High-quality recording"));
            #[cfg(target_os = "macos")]
            if ui.button(tr("Choose recordings folder")).clicked() {
                if let Some(folder) = choose_recordings_folder() {
                    self.s.folder = Some(folder);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                ui.text_edit_singleline(&mut self.folder_input);
                if ui.button(tr("Choose recordings folder")).clicked() {
                    let path = PathBuf::from(self.folder_input.trim());
                    if path.is_absolute() {
                        self.s.folder = Some(path);
                    }
                }
            }
            if self.s.folder.is_some() && ui.button(tr("Use default folder")).clicked() {
                self.s.folder = None;
            }

        });
    }

    fn look_card(&mut self, ui: &mut Ui, t: &Tokens) {
        widgets::card(ui, t, |ui| {
            widgets::caption(ui, t, "Appearance");
            self.lang_picker(ui, ui.available_width(), "lang-settings");
            ui.add(egui::Slider::new(&mut self.s.panel_height, 42.0..=76.0).integer().text(widgets::Txt::new("Panel height")));
            ui.add(egui::Slider::new(&mut self.s.panel_opacity, 30..=100).suffix("%").text(widgets::Txt::new("Panel opacity")));
            let selected = usize::from(self.s.mix.transition == Transition::Fade);
            if let Some(transition) = widgets::segmented(ui, t, "panel-transition",
                &["Cut", "Quick fade"], selected, ui.available_width())
            {
                self.s.mix.transition = if transition == 0 { Transition::Cut } else { Transition::Fade };
                self.push_mix_settings();
            }
            ui.separator();
            widgets::caption(ui, t, "Panel buttons");
            for (visible, label) in self.s.panel_buttons.iter_mut().zip(PANEL_BUTTONS) {
                ui.checkbox(visible, widgets::Txt::new(label));
            }
        });
    }

    fn scene_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        self.scene_editor = match std::mem::replace(&mut self.scene_editor, SceneEditor::List) {
            SceneEditor::List => self.scene_list(ui, t),
            SceneEditor::ChooseType => self.choose_scene_kind(ui, t),
            SceneEditor::Edit { index, mut draft } => {
                if self.scene_form(ui, t, index, &mut draft) {
                    SceneEditor::Edit { index, draft }
                } else {
                    SceneEditor::List
                }
            }
        };
    }

    fn scene_list(&mut self, ui: &mut Ui, t: &Tokens) -> SceneEditor {
        let mut editor = SceneEditor::List;
        let mut remove = None;
        for (index, scene) in self.s.scenes.iter().enumerate() {
            let active = index == self.s.active_scene;
            let (label, icon) = scene_label(scene);
            ui.push_id(index, |ui| {
                egui::Frame::new()
                    .fill(t.bg_surface)
                    .stroke(Stroke::new(1.0, if active { t.accent.gamma_multiply(0.55) } else { t.border_subtle }))
                    .corner_radius(CornerRadius::same(R))
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| widgets::row(ui, |ui| {
                        let width = (ui.available_width() - 38.0).max(80.0);
                        let full_title = tr(&scene.name);
                        let mut title: String = full_title.chars().take(28).collect();
                        if full_title.chars().count() > 28 {
                            title.push('…');
                        }
                        let title = format!("{}  ·  {}", index + 1, title);
                        if widgets::button(ui, t, Variant::Ghost, Some(icon), &title, None, Some(width), 36.0)
                            .on_hover_tr(format!("{full_title} · {}", tr(label))).clicked()
                        {
                            editor = SceneEditor::Edit { index: Some(index), draft: scene.clone() };
                        }
                        if ui.add_enabled_ui(self.s.scenes.len() > 1, |ui| {
                            widgets::icon_button(ui, t, Icon::Close, "Remove scene", false)
                        }).inner.clicked() {
                            remove = Some(index);
                        }
                    }));
            });
        }
        if let Some(index) = remove {
            let previous_device = self.active_device(Role::Screen).clone();
            self.s.scenes.remove(index);
            if self.s.active_scene > index {
                self.s.active_scene -= 1;
            }
            self.s.active_scene = self.s.active_scene.min(self.s.scenes.len() - 1);
            self.apply_scene_changes(previous_device);
        }
        ui.add_space(S4);
        if ui.add_enabled_ui(self.s.scenes.len() < 9, |ui| {
            widgets::button(ui, t, Variant::Primary, Some(Icon::Plus), "Add scene", None, Some(ui.available_width()), 36.0)
        }).inner.on_hover_tr("Add up to nine scenes").clicked() {
            editor = SceneEditor::ChooseType;
        }
        editor
    }

    fn choose_scene_kind(&mut self, ui: &mut Ui, t: &Tokens) -> SceneEditor {
        widgets::caption(ui, t, "Choose a scene type");
        for kind in SceneKind::ALL {
            let (label, icon, _) = kind.details();
            if widgets::button(ui, t, Variant::Outline, Some(icon), label, None, Some(ui.available_width()), 44.0).clicked() {
                return SceneEditor::Edit { index: None, draft: kind.draft() };
            }
        }
        if widgets::button(ui, t, Variant::Ghost, None, "Cancel", None, None, 32.0).clicked() {
            SceneEditor::List
        } else {
            SceneEditor::ChooseType
        }
    }

    fn scene_form(&mut self, ui: &mut Ui, t: &Tokens, index: Option<usize>, draft: &mut Scene) -> bool {
        let (label, _) = scene_label(draft);
        widgets::card(ui, t, |ui| {
            widgets::caption(ui, t, label);
            widgets::label(ui, widgets::Txt::new("Scene name").font(font_medium(13.0)).color(t.text_secondary));
            ui.add(egui::TextEdit::singleline(&mut draft.name).desired_width(ui.available_width())
                .align(if i18n::rtl() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER }))
                .accessible_name(tr("Scene name"));
            if let Some(window) = &mut draft.window {
                widgets::label(ui, widgets::Txt::new("Window to share").font(font_medium(13.0)).color(t.text_secondary));
                self.window_picker(ui, "draft-window", &mut window.device);
            }
            if draft.layout.roles().contains(&Role::Link) {
                widgets::label(ui, widgets::Txt::new("Link address").font(font_medium(13.0)).color(t.text_secondary));
                let address = draft.link_url.get_or_insert_with(|| self.s.link_url.clone());
                ui.add(egui::TextEdit::singleline(address).desired_width(ui.available_width()).hint_text("https://"))
                    .accessible_name(tr("Link address"));
            }
            match draft.layout {
                Layout::Full(role) | Layout::Pip { main: role, pip: Role::Camera } if role != Role::Camera => {
                    let mut show_camera = matches!(draft.layout, Layout::Pip { .. });
                    if ui.checkbox(&mut show_camera, widgets::Txt::new("Show camera overlay")).changed() {
                        draft.layout = if show_camera { Layout::Pip { main: role, pip: Role::Camera } } else { Layout::Full(role) };
                    }
                }
                _ => {}
            }
            if matches!(draft.layout, Layout::Pip { pip: Role::Camera, .. }) {
                let mut overlay = draft.overlay.unwrap_or_else(|| Overlay::from_settings(&self.s.mix));
                let selected = usize::from(overlay.shape == PipShape::Circle);
                if let Some(index) = widgets::segmented(ui, t, "draft-shape", &["Rounded", "Circle"], selected, ui.available_width()) {
                    overlay.shape = if index == 0 { PipShape::Rounded } else { PipShape::Circle };
                }
                for (label, value, min) in [
                    ("Face size", &mut overlay.width, 5.0),
                    ("Horizontal position", &mut overlay.x, 0.0),
                    ("Vertical position", &mut overlay.y, 0.0),
                ] {
                    widgets::row(ui, |ui| {
                        widgets::label(ui, widgets::Txt::new(label).font(font(12.0)));
                        ui.with_layout(widgets::end(Align::Center), |ui| {
                            ui.spacing_mut().slider_width = 92.0;
                            let mut percent = *value * 100.0;
                            if ui.add(egui::Slider::new(&mut percent, min..=100.0).suffix("%").integer())
                                .accessible_name(tr(label)).changed()
                            {
                                *value = percent / 100.0;
                            }
                        });
                    });
                }
                draft.overlay = Some(overlay);
            }
            scene_preview(ui, t, draft, &self.s.mix);
        });
        ui.add_space(S4);
        let mut keep_open = true;
        widgets::row(ui, |ui| {
            let name = draft.name.trim();
            if ui.add_enabled_ui(!name.is_empty(), |ui| {
                widgets::button(ui, t, Variant::Primary, Some(Icon::Check),
                    if index.is_some() { "Save changes" } else { "Create scene" }, None, None, 34.0)
            }).inner.clicked() {
                let previous_device = self.active_device(Role::Screen).clone();
                let mut saved = Scene { name: name.to_owned(), ..draft.clone() };
                if let Some(address) = &mut saved.link_url {
                    *address = link::normalize_url(address).unwrap_or_default();
                }
                if let Some(index) = index {
                    self.s.scenes[index] = saved;
                } else {
                    self.s.scenes.push(saved);
                }
                self.apply_scene_changes(previous_device);
                keep_open = false;
            }
            if widgets::button(ui, t, Variant::Ghost, None, "Cancel", None, None, 34.0).clicked() {
                keep_open = false;
            }
        });
        keep_open
    }

    fn window_picker(&self, ui: &mut Ui, id: &'static str, current: &mut Option<String>) {
        let windows = self.devices.iter().filter(|device| device.kind == DeviceKind::Window).collect::<Vec<_>>();
        let label = current.as_ref().and_then(|id| windows.iter().find(|device| &device.id == id))
            .map_or_else(|| if current.is_some() { "Disconnected" } else { "Choose window" }, |device| device.name.as_str());
        egui::ComboBox::from_id_salt(id).selected_text(widgets::Txt::new(label).font(font(13.0)))
            .width(200.0).truncate().show_ui(ui, |ui| {
                if windows.is_empty() {
                    widgets::label(ui, widgets::Txt::new("No windows found"));
                }
                for device in windows {
                    ui.selectable_value(current, Some(device.id.clone()), widgets::Txt::new(&device.name));
                }
            });
    }

    // -- overlays --------------------------------------------------------------

    fn palette_ui(&mut self, ctx: &egui::Context, t: &Tokens) {
        let Some(pal) = &mut self.palette else { return };
        let k = (pal.opened.elapsed().as_secs_f32() / 0.16).min(1.0);
        let ease = 1.0 - (1.0 - k).powi(3);
        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::unique("palette-dim")).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha((90.0 * ease) as u8));
            if resp.clicked() {
                self.palette = None;
            }
        });
        let Some(pal) = &mut self.palette else { return };
        let q = pal.query.to_lowercase();
        let mut list =
            StudioCommands { scenes: self.s.scenes.iter().map(|x| x.name.clone()).collect(), rec: self.recording.is_some(), vc: self.vcam.is_some() }.build();
        list.retain(|(n, _, _)| q.is_empty() || fuzzy(&n.to_lowercase(), &q));
        let Some(pal) = &mut self.palette else { return };
        if pal.selected >= list.len() {
            pal.selected = list.len().saturating_sub(1);
        }
        let (up, down, enter) = ctx.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::Enter)));
        if down {
            pal.selected = (pal.selected + 1).min(list.len().saturating_sub(1));
        }
        if up {
            pal.selected = pal.selected.saturating_sub(1);
        }
        let mut run: Option<Command> = None;
        if enter {
            run = list.get(pal.selected).map(|c| c.2.clone());
        }
        let width = 520.0;
        egui::Area::new(egui::Id::unique("palette"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos2(screen.center().x - width / 2.0, screen.top() + 96.0 - 8.0 * (1.0 - ease)))
            .show(ctx, |ui| {
                ui.set_opacity(ease);
                egui::Frame::new()
                    .fill(t.bg_elevated)
                    .stroke(Stroke::new(1.0, t.border_default))
                    .corner_radius(CornerRadius::same(theme::R_LG))
                    .shadow(ui.visuals().popup_shadow)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        let te = egui::TextEdit::singleline(&mut pal.query)
                            .hint_text(widgets::Txt::new("Type a command…").font(font(16.0)))
                            .font(font(16.0))
                            .frame(egui::Frame::NONE)
                            .margin(egui::Margin::symmetric(12, 10))
                            .desired_width(f32::INFINITY);
                        let r = ui.add(te);
                        r.request_focus();
                        ui.painter().hline(ui.min_rect().x_range(), ui.cursor().top(), Stroke::new(1.0, t.border_subtle));
                        ui.add_space(6.0);
                        if list.is_empty() {
                            ui.add_space(S12);
                            ui.vertical_centered(|ui| {
                                widgets::label(ui, widgets::Txt::new("No command matches.").color(t.text_tertiary));
                            });
                            ui.add_space(S12);
                        }
                        for (i, (name, key, cmd)) in list.iter().enumerate() {
                            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                            if resp.hovered() {
                                pal.selected = i;
                            }
                            let sel = i == pal.selected;
                            if sel {
                                ui.painter().rect_filled(r, CornerRadius::same(R_SM + 2), t.hover_tint.gamma_multiply(2.0));
                            }
                            let nc = if sel { t.text_primary } else { t.text_secondary };
                            if i18n::rtl() {
                                widgets::paint_text(ui.painter(), r.right_center() - vec2(12.0, 0.0), Align2::RIGHT_CENTER, &tr(name), font(14.0), nc);
                                if let Some(k) = key {
                                    widgets::keycap(ui.painter(), t, r.left_center() + vec2(10.0, 0.0), k, Align2::LEFT_CENTER);
                                }
                            } else {
                                widgets::paint_text(ui.painter(), r.left_center() + vec2(12.0, 0.0), Align2::LEFT_CENTER, &tr(name), font(14.0), nc);
                                if let Some(k) = key {
                                    widgets::keycap(ui.painter(), t, r.right_center() - vec2(10.0, 0.0), k, Align2::RIGHT_CENTER);
                                }
                            }
                            if resp.clicked() {
                                run = Some(cmd.clone());
                            }
                        }
                    });
            });
        if let Some(c) = run {
            self.palette = None;
            self.run(ctx, c);
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context, t: &Tokens) {
        if self.toasts.is_empty() {
            return;
        }
        let screen = ctx.content_rect();
        let mut open_path: Option<PathBuf> = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, vec2(0.0, 60.0))
            .show(ctx, |ui| {
                for toast in &self.toasts {
                    let age = toast.born.elapsed().as_secs_f32();
                    let k = (age / 0.18).min(1.0);
                    ui.set_opacity(1.0 - (1.0 - k).powi(3));
                    egui::Frame::new()
                        .fill(t.bg_elevated)
                        .stroke(Stroke::new(1.0, if toast.error { t.danger.gamma_multiply(0.6) } else { t.border_default }))
                        .corner_radius(CornerRadius::same(R))
                        .shadow(ui.visuals().popup_shadow)
                        .inner_margin(egui::Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.set_max_width((screen.width() - 64.0).min(560.0));
                            widgets::row(ui, |ui| {
                                if toast.error {
                                    let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                    icons::paint(ui.painter(), r, Icon::Alert, t.danger);
                                }
                                widgets::label(ui, widgets::Txt::new(&toast.text).font(font(13.0)).color(t.text_primary));
                                if let Some((label, path)) = &toast.action {
                                    if ui.link(widgets::Txt::new(label).font(font_medium(13.0)).color(t.accent)).clicked() {
                                        open_path = Some(path.clone());
                                    }
                                }
                            });
                        });
                    ui.add_space(S8);
                }
            });
        if let Some(p) = open_path {
            reveal(&p);
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn extra_windows(&mut self, ctx: &egui::Context, t: &Tokens) {
        if self.output_window {
            let tex = self.program_tex.as_ref().map(|t| t.id());
            let mut close = false;
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("output-window"),
                egui::ViewportBuilder::default().with_title(tr("Studio Record — Output")).with_inner_size([960.0, 540.0]).with_min_inner_size([320.0, 180.0]),
                |ui, _| {
                    egui::CentralPanel::no_frame().frame(egui::Frame::new().fill(Color32::BLACK)).show(ui, |ui| {
                        let r = ui.max_rect();
                        let w = r.width().min(r.height() * 16.0 / 9.0);
                        let rr = Rect::from_center_size(r.center(), vec2(w, w * 9.0 / 16.0));
                        if let Some(id) = tex {
                            ui.painter().image(id, rr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                        }
                    });
                    if ui.ctx().input(|i| i.viewport().close_requested()) {
                        close = true;
                    }
                },
            );
            if close {
                self.output_window = false;
            }
        }
        if self.mini || self.floated_from_minimize {
            self.control_panel(ctx, t);
        }
    }

    /// The floating control panel: everything you need while presenting,
    /// without the studio window. Always on top; works while the main
    /// window is minimised.
    fn control_panel(&mut self, ctx: &egui::Context, t: &Tokens) {
        let width = (self.s.scenes.len() as f32 * 69.0
            + self.s.panel_buttons.iter().filter(|on| **on).count() as f32 * 62.0 + 94.0).max(280.0);
        let height = self.s.panel_height + 14.0;
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("control-panel"),
            egui::ViewportBuilder::default()
                .with_title(tr("Studio Record — Control panel"))
                .with_inner_size([width, height])
                .with_transparent(true)
                .with_resizable(false)
                .with_minimize_button(false)
                .with_maximize_button(false)
                .with_always_on_top(),
            |ui, _| {
                egui::CentralPanel::no_frame()
                    .frame(egui::Frame::new().fill(t.bg_base.gamma_multiply(self.s.panel_opacity as f32 / 100.0))
                        .inner_margin(egui::Margin::symmetric(8, 7)))
                    .show(ui, |ui| self.panel_contents(ui, t, true));
                if ui.ctx().input(|i| i.viewport().close_requested()) {
                    self.restore_studio(ctx);
                }
            },
        );
    }

    fn restore_studio(&mut self, ctx: &egui::Context) {
        self.mini = false;
        self.floated_from_minimize = false;
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    }

    fn panel_contents(&mut self, ui: &mut Ui, t: &Tokens, floating: bool) {
        let locked = self.panel_locked;
        let root = ui.ctx().clone();
        let action_count = self.s.panel_buttons.iter().filter(|visible| **visible).count();
        let action_width = if ui.available_width() < 1120.0 { 52.0 } else { 61.0 };
        let scene_width = (ui.available_width() - action_count as f32 * (action_width + 5.0) - 160.0)
            .clamp(100.0, 580.0);
        widgets::row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            self.transport_buttons(ui, t, 0..3, action_width, locked);
            ui.add_space(S4);
            ui.add_enabled_ui(!locked, |ui| {
                self.scene_tabs(ui, t, scene_width, floating);
            });
            ui.add_space(S4);
            self.transport_buttons(ui, t, 3..PANEL_BUTTONS.len(), action_width, locked);
            ui.with_layout(widgets::end(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let tooltip = if locked { "Double-click to unlock the panel" } else { "Lock" };
                let lock = widgets::icon_button(ui, t, Icon::Lock, tooltip, locked);
                if (!locked && lock.clicked()) || (locked && lock.double_clicked()) {
                    self.panel_locked = !locked;
                }
                ui.add_enabled_ui(!locked, |ui| {
                    if floating {
                        if widgets::icon_button(ui, t, Icon::Window, "Open the studio window", false).clicked() {
                            self.restore_studio(&root);
                        }
                    } else {
                        if widgets::icon_button(ui, t, Icon::Settings, "Settings", self.settings_open).clicked() {
                            self.settings_open = !self.settings_open;
                        }
                        if widgets::icon_button(ui, t, Icon::Minimize, "Minimize to the control panel", false).clicked() {
                            self.floated_from_minimize = true;
                            root.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
                            root.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                    }
                });
            });
        });
    }

    fn scene_tabs(&mut self, ui: &mut Ui, t: &Tokens, width: f32, floating: bool) {
        let height = self.s.panel_height - 8.0;
        let ctx = ui.ctx().clone();
        let mut selected = None;
        let mut edit = None;
        egui::Frame::new().fill(t.bg_inset).corner_radius(CornerRadius::same(R))
            .inner_margin(egui::Margin::same(4)).show(ui, |ui| {
                egui::ScrollArea::horizontal().max_width(width).auto_shrink([true, true])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| widgets::row(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let tile_width = (width / self.s.scenes.len().max(1) as f32 - 3.0).clamp(58.0, 110.0);
                        for (index, scene) in self.s.scenes.iter().enumerate() {
                            let name = tr(&scene.name);
                            let active = index == self.s.active_scene;
                            let tile = widgets::scene_tab(ui, t, vec2(tile_width, height), index + 1, &name, active);
                            if tile.clicked() {
                                selected = Some(index);
                            }
                            tile.context_menu(|ui| {
                                if ui.button(widgets::Txt::new("Scene settings")).clicked() {
                                    edit = Some(index);
                                    ui.close();
                                }
                            });
                        }
                    }));
            });
        if let Some(index) = selected {
            self.switch_scene(index);
        }
        if let Some(index) = edit {
            self.open_scene_editor(index);
            if floating {
                self.restore_studio(&ctx);
            }
        }
    }

    fn transport_buttons(&mut self, ui: &mut Ui, t: &Tokens, range: std::ops::Range<usize>, width: f32, locked: bool) {
        let rec = self.recording.as_ref();
        let elapsed = rec.map(|r| r.elapsed().as_secs());
        let record_label = elapsed.map(|s| format!("{:02}:{:02}", s / 60, s % 60)).unwrap_or_else(|| "Record".into());
        let mic_level = rec.and_then(|r| r.microphone.as_ref())
            .or_else(|| self.mic_meter.as_ref().map(|(_, _, track)| track))
            .map_or(0.0, |track| track.level());
        let screen_level = rec.and_then(|r| r.screen_audio.as_ref()).map_or_else(
            || if self.s.record_screen_audio { self.screen_audio_feed.level() * self.s.screen_audio_volume as f32 / 100.0 } else { 0.0 },
            |track| track.level(),
        );
        let hold = self.mixer.hold();
        let mic = self.s.mic_muted;
        let screen = self.s.screen_audio_muted;
        let video = self.s.camera_on;
        let live = self.vcam.as_ref().map(|camera| camera.status());
        let live_label = match live {
            Some(VcamStatus::On { .. }) => "Live",
            Some(VcamStatus::Starting) => "Connecting",
            _ => "Go live",
        };
        let actions = [
            (Icon::Live, live_label, live.is_some(), false),
            (if elapsed.is_some() { Icon::Stop } else { Icon::Record }, record_label.as_str(), elapsed.is_some(), false),
            (Icon::Pause, if hold { "Paused" } else { "Pause" }, hold, false),
            (if mic { Icon::MicOff } else { Icon::Mic }, if mic { "Muted" } else { "Mic" }, false, mic),
            (Icon::Screen, "Screen audio", false, screen),
            (if video { Icon::Camera } else { Icon::CameraOff }, "Video", false, !video),
            (Icon::Back, "Back", false, false),
            (Icon::Forward, "Next", false, false),
            (Icon::Window, "Output", self.output_window, false),
        ];
        let can_slide = self.scene_link(self.s.active_scene).is_some()
            && self.link.as_ref().is_some_and(|page| !page.url.is_empty());
        let mut action = None;
        for index in range {
            if !self.s.panel_buttons[index] {
                continue;
            }
            let (icon, label, active, warning) = actions[index];
            let enabled = !locked && (index != 6 && index != 7 || can_slide);
            let tile = ui.add_enabled_ui(enabled, |ui| {
                widgets::tile(ui, t, vec2(width, self.s.panel_height), Some(icon), None, label, active, warning)
            }).inner;
            if index == 3 || index == 4 {
                let level = if hold || warning { 0.0 } else if index == 3 { mic_level } else { screen_level };
                let pos = tile.rect.left_bottom() + vec2(7.0, -5.0);
                let width = tile.rect.width() - 14.0;
                let fill = ((20.0 * level.max(1e-5).log10() + 60.0) / 60.0).clamp(0.0, 1.0);
                ui.painter().rect_filled(Rect::from_min_size(pos, vec2(width, 2.0)), 1, t.border_default);
                ui.painter().rect_filled(Rect::from_min_size(pos, vec2(width * fill, 2.0)), 1, t.success);
            }
            if tile.clicked() {
                action = Some(index);
            }
        }
        match action {
            Some(0) => self.toggle_vcam(),
            Some(1) => self.toggle_record(),
            Some(2) => self.toggle_hold(),
            Some(3) => self.toggle_mute(),
            Some(4) => self.toggle_screen_mute(),
            Some(5) => self.toggle_camera(),
            Some(6) => self.slide(false),
            Some(7) => self.slide(true),
            Some(8) => self.output_window = !self.output_window,
            _ => {}
        }
    }

    fn toggle_screen_mute(&mut self) {
        self.s.screen_audio_muted = !self.s.screen_audio_muted;
        if let Some(track) = self.recording.as_ref().and_then(|rec| rec.screen_audio.as_ref()) {
            track.set_muted(self.s.screen_audio_muted);
        }
    }

    fn screenshot_step(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.shot else { return };
        job.frames += 1;
        ctx.request_repaint();
        if job.done.load(Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let test_link = std::env::var("STUDIO_RECORD_TEST_LINK").is_ok();
        if test_link && job.frames == 300 && std::env::var("STUDIO_RECORD_TEST_NEXT").is_ok() {
            self.synthetic_until = Instant::now() + Duration::from_millis(250);
            if let Some(l) = &self.link {
                l.next();
                l.next();
            }
        }
        let shoot_at = if test_link {
            std::env::var("STUDIO_RECORD_TEST_SHOT_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(520)
        } else {
            120
        };
        if job.frames >= shoot_at && !job.requested {
            job.requested = true;
            let path = job.path.clone();
            let done = job.done.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                let [w, h] = img.size;
                let mut buf = Vec::with_capacity(w * h * 4);
                for p in &img.pixels {
                    buf.extend_from_slice(&p.to_srgba_unmultiplied());
                }
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match image::RgbaImage::from_raw(w as u32, h as u32, buf) {
                    Some(im) => {
                        if let Err(e) = im.save(&path) {
                            eprintln!("screenshot: {e}");
                        }
                    }
                    None => eprintln!("screenshot: bad image"),
                }
                done.store(true, Ordering::SeqCst);
                c2.request_repaint();
            });
        }
        if job.frames > 1500 {
            eprintln!("screenshot: timed out");
            std::process::exit(2);
        }
        let _ = self.started;
    }
}

struct StudioCommands {
    scenes: Vec<String>,
    rec: bool,
    vc: bool,
}

impl StudioCommands {
    fn build(self) -> Vec<(String, Option<String>, Command)> {
        let mac = cfg!(target_os = "macos");
        let mut v: Vec<(String, Option<String>, Command)> =
            self.scenes.iter().enumerate().map(|(i, s)| (trf("Switch to {}", &[&tr(s)]), Some((i + 1).to_string()), Command::Scene(i))).collect();
        v.push((
            if self.rec { "Stop recording".into() } else { "Start recording".into() },
            Some(if mac { "⌘R".into() } else { "Ctrl R".into() }),
            Command::ToggleRecord,
        ));
        v.push((
            if self.vc { "Turn camera for calls off".into() } else { "Turn camera for calls on".into() },
            Some(if mac { "⌃⌥C".into() } else { "Ctrl Alt C".into() }),
            Command::ToggleVcam,
        ));
        v.push(("Open output window".into(), None, Command::OutputWindow));
        v.push(("Toggle mini controls".into(), None, Command::MiniControls));
        v.push(("Open recordings folder".into(), None, Command::OpenFolder));
        v.push(("Mirror camera".into(), None, Command::Mirror));
        v.push(("Switch light / dark".into(), None, Command::ToggleTheme));
        v.push(("Look for cameras and iPads again".into(), None, Command::Refresh));
        v.extend(Lang::ALL.iter().copied().filter(|&language| language != i18n::lang()).map(|language| {
            (trf("Change language to {}", &[&language.native()]), None, Command::SetLanguage(language))
        }));
        v.push(("Open Setup check".into(), None, Command::Setup));
        v
    }
}

fn short_url(u: &str, n: usize) -> String {
    let u = u.trim_start_matches("https://").trim_start_matches("http://");
    if u.chars().count() <= n {
        u.to_string()
    } else {
        format!("{}…", u.chars().take(n - 1).collect::<String>())
    }
}

/// The name a call app shows for the other end of a virtual cable.
fn audio_bridge_input_name(output: &str) -> String {
    let l = output.to_lowercase();
    if l.contains("cable input") {
        output.replace("Input", "Output").replace("input", "output")
    } else {
        output.to_string()
    }
}

fn fuzzy(hay: &str, needle: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|c| c == ' ' || it.any(|h| h == c))
}

fn reveal(p: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", p.display())).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = open::that(p.parent().unwrap_or(p));
    }
}

fn tally_chip(ui: &mut Ui, t: &Tokens, text: &str, blink: bool) {
    let g = widgets::text_galley(ui.painter(), &tr(text), widgets::mono_medium(11.0), t.accent);
    let size = vec2(g.size().x + 30.0, 24.0);
    let (r, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect(r, CornerRadius::same(R_SM), t.accent_soft, Stroke::new(1.0, t.accent.gamma_multiply(0.5)), StrokeKind::Inside);
    let time = ui.input(|i| i.time);
    let on = !blink || (time * 1.2).fract() < 0.6;
    let dot_c = if on { t.accent } else { t.accent.gamma_multiply(0.3) };
    if i18n::rtl() {
        p.circle_filled(pos2(r.right() - 12.0, r.center().y), 3.5, dot_c);
        p.galley(pos2(r.right() - 22.0 - g.size().x, r.center().y - g.size().y / 2.0), g, t.accent);
    } else {
        p.circle_filled(pos2(r.left() + 12.0, r.center().y), 3.5, dot_c);
        p.galley(pos2(r.left() + 22.0, r.center().y - g.size().y / 2.0), g, t.accent);
    }
}

#[allow(clippy::too_many_arguments)]
fn status_line(
    t: &Tokens,
    live: bool,
    chosen: &Option<String>,
    dev: Option<&DeviceInfo>,
    state: Option<&SourceState>,
    fps: f32,
    dims: Option<(u32, u32)>,
) -> (Color32, String, bool) {
    if chosen.is_none() {
        return (t.text_tertiary, "Not chosen".into(), false);
    }
    let Some(dev) = dev else {
        return (t.warning, "Disconnected — waiting for it".into(), true);
    };
    if !live {
        return (t.text_tertiary, i18n::tr_parts(&dev.detail), false);
    }
    match state {
        Some(SourceState::Live) => {
            let d = dims.map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
            (t.success, trf("Live  ·  {}  ·  {} fps", &[&d, &format!("{fps:.0}")]), false)
        }
        Some(SourceState::Starting) | None => (t.warning, "Starting…".into(), true),
        Some(SourceState::Waiting(w)) => (t.warning, w.clone(), true),
        Some(SourceState::NeedsPermission(_)) => (t.danger, "Needs your permission".into(), false),
        Some(SourceState::Error(e)) => (t.danger, e.clone(), false),
        Some(SourceState::Off) => (t.text_tertiary, "Off".into(), false),
    }
}

fn scene_label(scene: &Scene) -> (&'static str, Icon) {
    match scene.layout {
        Layout::Full(Role::Camera) => ("Camera scene", Icon::Camera),
        Layout::Full(Role::Link) | Layout::Pip { main: Role::Link, .. } => ("Link sharing", Icon::Link),
        Layout::Full(Role::Tablet) | Layout::Pip { main: Role::Tablet, .. } | Layout::Split { left: Role::Tablet, .. } => ("iPad", Icon::Tablet),
        _ if scene.window.is_some() => ("Window sharing", Icon::Screen),
        _ => ("Screen sharing", Icon::Screen),
    }
}

fn scene_preview(ui: &mut Ui, t: &Tokens, scene: &Scene, settings: &MixSettings) {
    let width = ui.available_width();
    let (preview, _) = ui.allocate_exact_size(vec2(width, width * 9.0 / 16.0), Sense::hover());
    let p = ui.painter();
    p.rect(preview, R, t.bg_inset, Stroke::new(1.0, t.border_subtle), StrokeKind::Inside);
    for (role, [x, y, w, h], circle) in mixer::layout_boxes(scene.layout, scene.overlay, settings) {
        let area = Rect::from_min_size(
            preview.min + vec2(x * preview.width(), y * preview.height()),
            vec2(w * preview.width(), h * preview.height()),
        ).shrink(2.0);
        let icon = match role {
            Role::Camera => Icon::Camera,
            Role::Screen => Icon::Screen,
            Role::Link => Icon::Link,
            Role::Tablet => Icon::Tablet,
        };
        if role == Role::Camera && w < 0.99 {
            let radius = if circle { (area.height() / 2.0).round().clamp(0.0, 255.0) as u8 } else { R_SM };
            p.rect(area, radius, t.bg_elevated, Stroke::new(1.5, t.accent), StrokeKind::Inside);
        }
        let icon_size = (area.height().min(area.width()) * 0.45).clamp(4.0, 22.0);
        icons::paint(p, Rect::from_center_size(area.center(), vec2(icon_size, icon_size)), icon, t.text_secondary);
    }
}

const PANEL_BUTTONS: [&str; 9] = ["Go live", "Record", "Pause", "Mic", "Screen audio", "Video", "Back", "Next", "Output"];

#[cfg(target_os = "macos")]
fn choose_recordings_folder() -> Option<PathBuf> {
    choose_local_url(true)?.path().map(|path| PathBuf::from(path.to_string()))
}

#[cfg(target_os = "macos")]
fn choose_local_url(directory: bool) -> Option<objc2::rc::Retained<objc2_foundation::NSURL>> {
    let marker = objc2::MainThreadMarker::new()?;
    let panel = objc2_app_kit::NSOpenPanel::openPanel(marker);
    panel.setCanChooseDirectories(directory);
    panel.setCanChooseFiles(!directory);
    panel.setCanCreateDirectories(directory);
    const MODAL_OK: isize = 1;
    if panel.runModal() != MODAL_OK {
        return None;
    }
    panel.URL()
}

#[cfg(test)]
mod scene_editor_tests {
    use super::*;

    #[test]
    fn scene_editor_keeps_drafts_separate_and_builds_the_three_scene_types() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused-test-screenshot.png")));
        let tokens = Tokens::light();
        let count = app.s.scenes.len();
        let initial = app.s.scenes[0].name.clone();

        app.open_scene_editor(0);
        let SceneEditor::Edit { index: Some(0), draft } = &mut app.scene_editor else {
            panic!("opening settings should edit the selected scene");
        };
        draft.name = "Unsaved edit".into();
        assert_eq!(app.s.scenes[0].name, initial);

        let choices = SceneKind::ALL.map(SceneKind::draft);
        assert_eq!(choices[0].layout, Layout::Full(Role::Camera));
        assert_eq!(choices[1].layout, Layout::Full(Role::Screen));
        assert_eq!(choices[1].window, Some(WindowSource::default()));
        assert_eq!(choices[2].layout, Layout::Full(Role::Link));
        assert_eq!(choices[2].link_url.as_deref(), Some(""));

        for editor in [SceneEditor::List, SceneEditor::ChooseType,
            SceneEditor::Edit { index: None, draft: choices[1].clone() }]
        {
            app.scene_editor = editor;
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1040.0, 680.0))),
                ..Default::default()
            }, |ui| {
                ui.set_width(350.0);
                app.sidebar(ui, &tokens);
            });
            assert!(!output.shapes.is_empty());
            output.drop_without_applying_deltas();
            assert_eq!(app.s.scenes.len(), count);
        }
        app.mixer.stop();
    }
}
