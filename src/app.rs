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
use crate::widgets::{self, font, font_medium, font_semibold, mono, mono_medium, HoverTr, Variant};
use crate::i18n::{self, tr, trf, Lang};
use crossbeam_channel::{unbounded, Receiver};
use egui::{pos2, vec2, Align, Align2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
    pub recording_prefix: String,
    pub recording_timestamp: bool,
    pub standby_text: String,
    pub standby_image: Option<PathBuf>,
    pub standby_uses_image: bool,
    pub global_shortcuts: bool,
    pub shortcut_overrides: HashMap<String, String>,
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
    pub independent_screen_audio: bool,
    pub screen_audio_volume: u8,
    pub screen_audio_muted: bool,
    pub bridge_output: Option<String>,
    pub bridge_on: bool,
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
            recording_prefix: "StudioRecord".into(),
            recording_timestamp: true,
            standby_text: String::new(),
            standby_image: None,
            standby_uses_image: false,
            global_shortcuts: true,
            shortcut_overrides: HashMap::new(),
            panel_height: 50.0,
            panel_opacity: 88,
            panel_buttons: [true, true, true, true, true, true, true, true, false],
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
            record_screen_audio: cfg!(target_os = "macos"),
            independent_screen_audio: true,
            screen_audio_volume: 100,
            screen_audio_muted: false,
            bridge_output: None,
            bridge_on: false,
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
    ScreenMute,
    Video,
    Lock,
    Panel,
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

    fn for_scene(scene: &Scene) -> Option<Self> {
        let roles = scene.layout.roles();
        if roles.contains(&Role::Screen) {
            Some(Self::Window)
        } else if roles.contains(&Role::Link) {
            Some(Self::Link)
        } else if scene.layout == Layout::Full(Role::Camera) {
            Some(Self::Camera)
        } else {
            None
        }
    }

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
            overlay_hidden: false,
            shared_file: None,
            mirror_camera: None,
        }
    }

    fn apply_to(self, scene: &mut Scene) {
        let (_, _, role) = self.details();
        if self == Self::Camera {
            scene.layout = Layout::Full(role);
        } else {
            scene.layout = Layout::Pip { main: role, pip: Role::Camera };
            scene.overlay.get_or_insert_with(Overlay::default_scene_placement);
        }
        scene.window = (self == Self::Window).then(WindowSource::default);
        scene.link_url = (self == Self::Link).then(String::new);
        scene.shared_file = None;
    }
}

enum SceneEditor {
    List,
    ChooseType,
    Edit { index: Option<usize>, draft: Scene },
}

#[derive(Default)]
struct SharePicker {
    search: String,
    choice: ShareChoice,
    file: Option<String>,
    thumbnails: HashMap<String, egui::TextureHandle>,
    incoming: Option<Receiver<(String, egui::ColorImage)>>,
    previews_started: bool,
}

#[derive(Default, PartialEq, Eq)]
enum ShareChoice {
    #[default]
    Screen,
    Window(String),
    File,
}

pub struct StudioApp {
    s: Settings,
    live: bool,
    shot: Option<ScreenshotJob>,
    #[cfg(target_os = "macos")]
    system_window_picker: Option<(usize, capture::mac::SystemWindowPicker)>,
    #[cfg(target_os = "macos")]
    system_windows: HashMap<String, capture::mac::SystemWindowSelection>,
    watcher: DeviceWatcher,
    devices: Vec<DeviceInfo>,
    dev_gen: u64,
    sources: HashMap<Role, CaptureHandle>,
    retry_at: HashMap<Role, Instant>,
    mixer: Mixer,
    program_tex: Option<egui::TextureHandle>,
    program_seq: u64,
    recording: Option<Recording>,
    standby_record_until: Option<Instant>,
    #[cfg(target_os = "macos")]
    menu_bar: Option<crate::menu_bar::MenuBar>,
    #[cfg(target_os = "macos")]
    menu_events: Receiver<crate::menu_bar::Action>,
    finishing: Vec<Recording>,
    engine: Arc<Mutex<Engine>>,
    mics: Vec<String>,
    audio_scan: Option<Receiver<(Vec<String>, Vec<String>)>>,
    audio_scan_at: Instant,
    vcam: Option<VirtualCamera>,
    vcam_targets: Vec<String>,
    palette: Option<Palette>,
    output_window: bool,
    mini: bool,
    hotkeys: Option<Hotkeys>,
    editing_shortcut: Option<usize>,
    hot_rx: Receiver<Hot>,
    toasts: Vec<Toast>,
    started: Instant,
    link: Option<LinkPage>,
    link_input: String,
    mic_muted: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    system_audio: Option<CaptureHandle>,
    #[cfg(target_os = "macos")]
    system_audio_retry: Instant,
    screen_audio_feed: ScreenAudioFeed,
    call_screen_audible: Arc<AtomicBool>,
    call_screen_volume: Arc<AtomicU8>,
    call_mic_volume: Arc<AtomicU8>,
    #[cfg(target_os = "macos")]
    zoom_processes: Vec<i32>,
    mic_meter: Option<(Option<String>, AudioCapture, Arc<InputTrack>)>,
    bridge: Option<AudioBridge>,
    outputs: Vec<String>,
    setup_open: bool,
    reopen_requested: bool,
    settings_open: bool,
    scene_controls_open: bool,
    share_picker: Option<SharePicker>,
    standby_preview: Option<egui::TextureHandle>,
    camera_overlay_unlocked: bool,
    settings_tab: usize,
    scene_editor: SceneEditor,
    selected_scene_row: usize,
    panel_locked: bool,
    floated_from_minimize: bool,
    dock_origin: Option<egui::Pos2>,
    last_studio_size: Option<egui::Vec2>,
    #[cfg(not(target_os = "macos"))]
    folder_input: String,
    perms: HashMap<PermKind, PermStatus>,
    screen_requested: bool,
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
        if cfg!(target_os = "macos") {
            s.theme = ThemeChoice::Light;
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
        let hotkeys = if live {
            Hotkeys::new(&cc.egui_ctx, hot_tx).map(|keys| {
                keys.configure(&s);
                keys
            })
        } else {
            None
        };

        let vcam_targets = if live { vcam::list_targets() } else { Vec::new() };
        let mic_muted = Arc::new(AtomicBool::new(s.mic_muted));
        let link_input = s.link_url.clone();
        if live {
            // The control panel must keep working while this window is
            // minimised or hidden.
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }

        #[cfg(target_os = "macos")]
        let (menu_bar, menu_events) = {
            let (sender, receiver) = unbounded();
            let bar = if live {
                objc2::MainThreadMarker::new().map(|marker| crate::menu_bar::MenuBar::new(marker, cc.egui_ctx.clone(), sender))
            } else {
                None
            };
            (bar, receiver)
        };
        let mut app = StudioApp {
            s,
            live,
            shot: shot.map(|path| ScreenshotJob { path, frames: 0, requested: false, done: Arc::new(AtomicBool::new(false)) }),
            #[cfg(target_os = "macos")]
            system_window_picker: None,
            #[cfg(target_os = "macos")]
            system_windows: HashMap::new(),
            watcher,
            devices: Vec::new(),
            dev_gen: u64::MAX,
            sources: HashMap::new(),
            retry_at: HashMap::new(),
            mixer,
            program_tex: None,
            program_seq: 0,
            recording: None,
            standby_record_until: None,
            #[cfg(target_os = "macos")]
            menu_bar,
            #[cfg(target_os = "macos")]
            menu_events,
            finishing: Vec::new(),
            engine,
            mics: Vec::new(),
            audio_scan: None,
            audio_scan_at: Instant::now(),
            vcam: None,
            vcam_targets,
            palette: None,
            output_window: false,
            mini: false,
            hotkeys,
            editing_shortcut: None,
            hot_rx,
            toasts: Vec::new(),
            started: Instant::now(),
            link: None,
            link_input,
            mic_muted,
            #[cfg(target_os = "macos")]
            system_audio: None,
            #[cfg(target_os = "macos")]
            system_audio_retry: Instant::now(),
            screen_audio_feed: ScreenAudioFeed::default(),
            call_screen_audible: Arc::new(AtomicBool::new(false)),
            call_screen_volume: Arc::new(AtomicU8::new(100)),
            call_mic_volume: Arc::new(AtomicU8::new(100)),
            #[cfg(target_os = "macos")]
            zoom_processes: Vec::new(),
            mic_meter: None,
            bridge: None,
            outputs: Vec::new(),
            setup_open: false,
            reopen_requested: false,
            settings_open: false,
            scene_controls_open: true,
            share_picker: None,
            standby_preview: None,
            camera_overlay_unlocked: false,
            settings_tab: 0,
            scene_editor: SceneEditor::List,
            selected_scene_row: 0,
            panel_locked: false,
            floated_from_minimize: false,
            dock_origin: None,
            last_studio_size: None,
            #[cfg(not(target_os = "macos"))]
            folder_input: String::new(),
            perms: HashMap::new(),
            screen_requested: false,
            perms_at: Instant::now() - Duration::from_secs(10),
            perm_note: None,
            synthetic_until: Instant::now(),
        };
        app.refresh_standby(&cc.egui_ctx);
        if !live {
            // Pictures for checks: list devices once so the panel is real,
            // but never open a camera or the screen.
            app.watcher.refresh_now();
        }
        if live {
            app.refresh_perms();
            app.scan_audio();
            if app.s.vcam_on_launch {
                app.toggle_vcam();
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
            if let Ok(mode) = std::env::var("STUDIO_RECORD_TEST_PANEL") {
                app.s.panel_height = if mode.starts_with("compact") { 32.0 } else { 56.0 };
                app.scene_controls_open = mode.ends_with("open");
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
        #[cfg(target_os = "macos")]
        if let Some(selection) = self.system_windows.get(id) {
            return Some(&selection.device);
        }
        self.devices.iter().find(|d| d.id == id)
    }

    fn active_device(&self, role: Role) -> &Option<String> {
        if role == Role::Screen {
            if let Some(scene) = self.s.scenes.get(self.s.active_scene) {
                if let Some(window) = &scene.window {
                    if window.stopped || window.device.is_some() || scene.shared_file.is_some() {
                        return &window.device;
                    }
                }
            }
        }
        self.s.device_for(role)
    }

    fn ensure_sources(&mut self) {
        if !self.live {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let sharing_picture = self.preview_layout().roles().contains(&Role::Screen)
                && self.sources.get(&Role::Screen).is_some_and(|source|
                    self.active_device(Role::Screen).as_ref() == Some(&source.device.id)
                        && matches!(source.state(), SourceState::Live));
            let enabled = (self.s.independent_screen_audio || sharing_picture)
                && self.s.record_screen_audio && !self.s.screen_audio_muted
                && self.perm(PermKind::Screen) == PermStatus::Granted && capture::screen_audio_supported();
            if !enabled {
                self.system_audio = None;
            } else {
                if self.system_audio.as_ref().is_some_and(|h| matches!(h.state(), SourceState::Error(_))) {
                    self.system_audio = None;
                    self.system_audio_retry = Instant::now() + Duration::from_secs(4);
                }
                if self.system_audio.is_none() && Instant::now() >= self.system_audio_retry {
                    if let Some(display) = self.devices.iter().find(|d| d.kind == DeviceKind::Display) {
                        self.system_audio = Some(capture::mac::open_system_audio(display, self.screen_audio_feed.clone()));
                    }
                }
            }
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
                let source_opts = opts.clone();
                #[cfg(target_os = "macos")]
                let h = if let Some(selection) = self.system_windows.get(&id) {
                    selection.open(source_opts)
                } else {
                    capture::open(&dev, source_opts)
                };
                #[cfg(not(target_os = "macos"))]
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
        i18n::set(l);
        self.refresh_standby(ctx);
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
        scene.shared_file.as_deref().or_else(|| {
            scene.layout.roles().contains(&Role::Link).then(|| scene.link_url.as_deref().unwrap_or(&self.s.link_url))
        })
    }

    fn show_scene_link(&mut self) {
        let Some(address) = self.scene_link(self.s.active_scene).map(str::to_owned) else { return };
        self.link_input.clone_from(&address);
        if self.link.as_ref().is_some_and(|page| page.url == address && page.error.lock().is_none()) {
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
        if self.scene_link(self.s.active_scene).is_some() {
            if let Some(page) = &self.link {
                self.mixer.fade_next_slide();
                if forward { page.next(); } else { page.prev(); }
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(window) = self.active_device(Role::Screen).as_deref().filter(|id| self.is_window_source(id)) {
            if self.s.scenes[self.s.active_scene].layout.roles().contains(&Role::Screen) {
                let moved = self.system_windows.get(window).map_or_else(|| capture::mac::navigate_window(window, forward), |selection| selection.navigate(forward));
                if !moved {
                    self.toast("Allow Accessibility to navigate the shared window.".into(), None, true);
                }
            }
        }
    }

    fn is_window_source(&self, id: &str) -> bool {
        if id.starts_with("window:") {
            return true;
        }
        #[cfg(target_os = "macos")]
        if self.system_windows.contains_key(id) {
            return true;
        }
        false
    }

    // -- pause / mute / camera / audio bridge --------------------------------

    fn toggle_hold(&mut self) {
        let on = !self.mixer.hold();
        self.mixer.set_hold(on);
        if !on {
            self.standby_record_until = None;
            if let Some(recording) = &self.recording {
                recording.set_paused(false);
            }
        } else if self.recording.is_some() {
            self.standby_record_until = Some(Instant::now() + Duration::from_secs(1));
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
            self.screen_audio_feed.disconnect_bridge();
            self.s.bridge_on = false;
        } else if !self.start_call_audio() {
            self.toast("Install a virtual microphone first (BlackHole on Mac, VB-CABLE on Windows) — see Setup check.".into(), None, true);
        }
    }

    fn scan_audio(&mut self) {
        if self.audio_scan.is_some() { return; }
        let (send, receive) = crossbeam_channel::bounded(1);
        self.audio_scan = Some(receive);
        self.audio_scan_at = Instant::now();
        std::thread::spawn(move || {
            let _ = send.send((recorder::list_microphones(), audio_bridge::list_outputs()));
        });
    }

    fn start_call_audio(&mut self) -> bool {
        if self.bridge.is_some() {
            return true;
        }
        if self.perm(PermKind::Microphone) != PermStatus::Granted || self.outputs.is_empty() && self.audio_scan.is_some() {
            self.s.bridge_on = true;
            return true;
        }
        let out = self.s.bridge_output.clone().filter(|name| self.outputs.contains(name))
            .or_else(|| self.outputs.iter().find(|n| n.to_ascii_lowercase().contains("blackhole")).cloned())
            .or_else(|| self.outputs.iter().find(|n| audio_bridge::is_virtual_name(n)).cloned());
        let Some(out) = out else {
            self.s.bridge_on = false;
            return false;
        };
        self.s.bridge_output = Some(out.clone());
        let (send, screen) = crossbeam_channel::bounded(12);
        self.screen_audio_feed.connect_bridge(send);
        self.bridge = Some(AudioBridge::start(self.s.mic.clone(), out, self.mic_muted.clone(), audio_bridge::CallAudio {
            screen,
            screen_audible: self.call_screen_audible.clone(),
            screen_volume: self.call_screen_volume.clone(),
            mic_volume: self.call_mic_volume.clone(),
        }));
        self.s.bridge_on = true;
        true
    }

    fn update_call_audio(&self) {
        self.call_screen_audible.store(self.s.record_screen_audio && !self.s.screen_audio_muted, Ordering::Relaxed);
        self.call_screen_volume.store(self.s.screen_audio_volume, Ordering::Relaxed);
        self.call_mic_volume.store(self.s.mic_volume, Ordering::Relaxed);
    }

    // -- actions -------------------------------------------------------------

    fn switch_scene(&mut self, index: usize) {
        if index >= self.s.scenes.len() || index == self.s.active_scene {
            return;
        }
        let previous = self.active_device(Role::Screen).clone();
        self.s.active_scene = index;
        self.camera_overlay_unlocked = false;
        self.share_picker = None;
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
        #[cfg(target_os = "macos")]
        self.system_windows.retain(|id, _| self.s.scenes.iter().any(|scene| {
            scene.window.as_ref().and_then(|window| window.device.as_deref()) == Some(id.as_str())
        }));
        self.show_scene_link();
    }

    fn open_scene_editor(&mut self, index: usize) {
        if let Some(scene) = self.s.scenes.get(index) {
            self.settings_open = true;
            self.settings_tab = 1;
            self.selected_scene_row = index;
            self.scene_editor = SceneEditor::Edit { index: Some(index), draft: scene.clone() };
        }
    }

    fn push_mix_settings(&mut self) {
        self.mixer.state.lock().settings = self.s.mix.clone();
    }

    fn toggle_record(&mut self) {
        if let Some(rec) = self.recording.take() {
            self.standby_record_until = None;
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
            prefix: self.s.recording_prefix.clone(),
            timestamp: self.s.recording_timestamp,
            encoder,
            folder: self.s.folder(),
            mic: self.s.mic.clone(),
            record_audio: self.s.record_audio,
            mic_volume: self.s.mic_volume,
            screen_audio: capture::screen_audio_supported().then(|| ScreenAudioRequest {
                feed: self.screen_audio_feed.clone(),
                volume: self.s.screen_audio_volume,
                muted: !self.s.record_screen_audio || self.s.screen_audio_muted,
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
                    self.standby_record_until = Some(Instant::now() + Duration::from_secs(1));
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
            self.bridge = None;
            self.s.bridge_on = false;
            self.screen_audio_feed.disconnect_bridge();
            return;
        }
        let (w, h) = self.s.mix.size.dims();
        let v = VirtualCamera::start(w, h, self.s.mix.fps, self.s.vcam_target.clone());
        self.mixer.add_output(v.id, v.sender());
        self.vcam = Some(v);
        self.s.vcam_on_launch = true;
        if cfg!(target_os = "macos") && !self.start_call_audio() {
            self.toast("Set up BlackHole in Permissions to send audio to Zoom.".into(), None, true);
        }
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
                let mirror = !self.camera_mirrored();
                if self.s.mix.shared_overlay.is_some() {
                    self.s.mix.mirror_camera = mirror;
                    self.push_mix_settings();
                } else if let Some(scene) = self.s.scenes.get_mut(self.s.active_scene) {
                    scene.mirror_camera = Some(mirror);
                    self.mixer.state.lock().scenes[self.s.active_scene].mirror_camera = Some(mirror);
                }
            }
            Command::Refresh => {
                self.watcher.refresh_now();
                self.scan_audio();
                self.mic_meter = None;
                self.vcam_targets = vcam::list_targets();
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
        #[cfg(target_os = "macos")]
        self.poll_system_window_picker();
        if self.standby_record_until.is_some_and(|deadline| Instant::now() >= deadline) {
            self.standby_record_until = None;
            if let Some(recording) = &self.recording {
                recording.set_paused(true);
            }
        }
        #[cfg(target_os = "macos")]
        self.update_menu_bar(ctx);
        while let Ok(h) = self.hot_rx.try_recv() {
            match h {
                Hot::Scene(i) => self.switch_scene(i),
                Hot::Record => self.toggle_record(),
                Hot::Vcam => self.toggle_vcam(),
                Hot::Next => self.slide(true),
                Hot::Prev => self.slide(false),
                Hot::Hold => self.toggle_hold(),
                Hot::Mute => self.toggle_mute(),
                Hot::ScreenMute => self.toggle_screen_mute(),
                Hot::Video => self.toggle_camera(),
                Hot::Lock => self.panel_locked = !self.panel_locked,
                Hot::Panel => self.mini = !self.mini,
            }
        }
        if self.live && self.perms_at.elapsed() > Duration::from_millis(1000) {
            let previous = self.perms.clone();
            self.refresh_perms();
            if previous != self.perms {
                self.perm_note = None;
                self.watcher.refresh_now();
                self.scan_audio();
            }
            self.vcam_targets = vcam::list_targets();
            #[cfg(target_os = "macos")]
            if self.s.record_screen_audio {
                let zoom = objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(
                    &objc2_foundation::NSString::from_str("us.zoom.xos"));
                let mut processes = zoom.iter().map(|app| app.processIdentifier()).collect::<Vec<_>>();
                processes.sort_unstable();
                if processes != self.zoom_processes {
                    self.zoom_processes = processes;
                    self.system_audio = None;
                }
            }
            if previous.get(&PermKind::Microphone) != self.perms.get(&PermKind::Microphone) {
                self.bridge = None;
                self.screen_audio_feed.disconnect_bridge();
            }
            if self.audio_scan_at.elapsed() >= Duration::from_secs(5) {
                self.scan_audio();
            }
        }
        if let Some(Ok((mics, outputs))) = self.audio_scan.as_ref().map(Receiver::try_recv) {
            self.audio_scan = None;
            let changed = outputs != self.outputs || mics != self.mics;
            self.mics = mics;
            self.outputs = outputs;
            if (changed || self.s.bridge_on && self.bridge.is_none()) && (self.s.bridge_on || self.vcam.is_some()) {
                self.bridge = None;
                self.screen_audio_feed.disconnect_bridge();
                if !self.start_call_audio() && self.vcam.is_some() {
                    self.toast("Set up BlackHole in Permissions to send audio to Zoom.".into(), None, true);
                }
            }
        }
        self.update_mic_meter();
        if let Some(l) = &mut self.link {
            l.max_width = self.s.mix.size.dims().0;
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

    #[cfg(target_os = "macos")]
    fn update_menu_bar(&mut self, ctx: &egui::Context) {
        use crate::menu_bar::Action;
        while let Ok(action) = self.menu_events.try_recv() {
            match action {
                Action::Scene(index) => self.switch_scene(index),
                Action::Record => self.toggle_record(),
                Action::Broadcast => self.toggle_vcam(),
                Action::Standby => self.toggle_hold(),
                Action::Microphone => self.toggle_mute(),
                Action::ScreenAudio => self.toggle_screen_mute(),
                Action::Camera => self.toggle_camera(),
                Action::CameraOverlay => {
                    if let Some(scene) = self.s.scenes.get_mut(self.s.active_scene) {
                        scene.overlay_hidden = !scene.overlay_hidden;
                        self.mixer.state.lock().scenes[self.s.active_scene].overlay_hidden = scene.overlay_hidden;
                    }
                }
                Action::Restore => self.restore_studio(ctx),
                Action::Settings => {
                    self.restore_studio(ctx);
                    self.settings_open = true;
                }
                Action::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        }
        let Some(bar) = &mut self.menu_bar else { return };
        let Some(marker) = objc2::MainThreadMarker::new() else { return };
        let live = self.vcam.as_ref().is_some_and(|camera| matches!(camera.status(), VcamStatus::On { .. }));
        let recording = self.recording.as_ref().map(Recording::elapsed).map(|time| time.as_secs());
        let mut status = if live { tr("Live").into_owned() } else { String::new() };
        if let Some(seconds) = recording {
            if !status.is_empty() {
                status.push_str(" · ");
            }
            status.push_str(&format!("REC {:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60));
        }
        let mut rows = vec![("Studio Record".into(), None)];
        if !status.is_empty() {
            rows.push((status, None));
        }
        rows.extend([(String::new(), None), (tr("Switch scene").into_owned(), None)]);
        rows.extend(self.s.scenes.iter().enumerate().map(|(index, scene)| {
            let selected = if self.s.active_scene == index { "✓  " } else { "" };
            (format!("{selected}{}  {}  ⌃⌥{}", index + 1, tr(&scene.name), index + 1), Some(Action::Scene(index)))
        }));
        rows.push((String::new(), None));
        let key = |index: usize, text: &str| {
            let (name, default, _) = SHORTCUTS[index];
            let binding = self.s.shortcut_overrides.get(name).map_or(default, String::as_str);
            if self.s.global_shortcuts { format!("{}  {}", tr(text), shortcut_label(binding)) } else { tr(text).into_owned() }
        };
        rows.extend([
            (key(0, if recording.is_some() { "Stop recording" } else { "Start recording" }), Some(Action::Record)),
            (key(2, "Standby"), Some(Action::Standby)),
        ]);
        if let Some(scene) = self.s.scenes.get(self.s.active_scene) {
            if matches!(scene.layout, Layout::Pip { pip: Role::Camera, .. }) {
                rows.push((tr(if scene.overlay_hidden { "Show camera overlay" } else { "Hide camera overlay" }).into_owned(), Some(Action::CameraOverlay)));
            }
        }
        rows.extend([
            (key(1, if live { "Stop broadcasting" } else { "Go live" }), Some(Action::Broadcast)),
            (key(3, "Microphone audio"), Some(Action::Microphone)),
            (key(4, "Screen audio"), Some(Action::ScreenAudio)),
            (key(5, "Camera video"), Some(Action::Camera)),
        ]);
        rows.push((String::new(), None));
        rows.extend([
            (tr("Open the studio window").into_owned(), Some(Action::Restore)),
            (format!("{}…  ⌘,", tr("Settings")), Some(Action::Settings)),
            (tr("Quit").into_owned(), Some(Action::Quit)),
        ]);
        bar.update(marker, rows);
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

const SHORTCUTS: [(&str, &str, Hot); 10] = [
    ("Record", "Ctrl+Alt+R", Hot::Record),
    ("Go live", "Ctrl+Alt+B", Hot::Vcam),
    ("Standby", "Ctrl+Alt+S", Hot::Hold),
    ("Mic", "Ctrl+Alt+M", Hot::Mute),
    ("Screen audio", "Ctrl+Alt+A", Hot::ScreenMute),
    ("Video", "Ctrl+Alt+V", Hot::Video),
    ("Back", "Ctrl+Alt+ArrowLeft", Hot::Prev),
    ("Next", "Ctrl+Alt+ArrowRight", Hot::Next),
    ("Lock", "Ctrl+Alt+L", Hot::Lock),
    ("Control panel", "Ctrl+Alt+P", Hot::Panel),
];

type Shortcut = global_hotkey::hotkey::HotKey;

struct Hotkeys {
    manager: global_hotkey::GlobalHotKeyManager,
    routes: Arc<Mutex<HashMap<u32, (Shortcut, Hot)>>>,
}

impl Hotkeys {
    fn new(ctx: &egui::Context, sender: crossbeam_channel::Sender<Hot>) -> Option<Self> {
        let manager = global_hotkey::GlobalHotKeyManager::new().ok()?;
        let routes: Arc<Mutex<HashMap<u32, (Shortcut, Hot)>>> = Arc::new(Mutex::new(HashMap::new()));
        let events = routes.clone();
        let ctx = ctx.clone();
        global_hotkey::GlobalHotKeyEvent::set_event_handler(Some(move |event: global_hotkey::GlobalHotKeyEvent| {
            if event.state == global_hotkey::HotKeyState::Pressed {
                if let Some((_, action)) = events.lock().get(&event.id) {
                    let _ = sender.send(*action);
                    ctx.request_repaint();
                }
            }
        }));
        Some(Self { manager, routes })
    }

    fn configure(&self, settings: &Settings) -> bool {
        let mut routes = self.routes.lock();
        for (key, _) in routes.values() {
            let _ = self.manager.unregister(*key);
        }
        routes.clear();
        if !settings.global_shortcuts {
            return true;
        }
        let add = |binding: &str, action, routes: &mut HashMap<u32, (Shortcut, Hot)>| {
            let Ok(key) = binding.parse::<Shortcut>() else { return false };
            if routes.contains_key(&key.id()) || self.manager.register(key).is_err() {
                return false;
            }
            routes.insert(key.id(), (key, action));
            true
        };
        let mut okay = true;
        for index in 0..9 {
            okay &= add(&format!("Ctrl+Alt+{}", index + 1), Hot::Scene(index), &mut routes);
        }
        for (label, default, action) in SHORTCUTS {
            let binding = settings.shortcut_overrides.get(label).map_or(default, String::as_str);
            okay &= add(binding, action, &mut routes);
        }
        okay
    }
}

fn shortcut_label(shortcut: &str) -> String {
    shortcut.replace("Ctrl+", "⌃").replace("Alt+", "⌥").replace("Shift+", "⇧")
        .replace("Cmd+", "⌘").replace("ArrowLeft", "←").replace("ArrowRight", "→")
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
        if self.mini && self.shot.is_some() {
            self.draw_floating_panel(ui, &t, 940.0, self.s.panel_height, ui.available_height());
            self.screenshot_step(&ctx);
            return;
        }
        ui.painter().rect_filled(ui.max_rect(), 0.0, t.bg_base);
        self.sync_devices();
        self.poll(&ctx);
        self.keyboard(&ctx);
        self.ensure_sources();
        self.update_call_audio();
        self.update_program_texture(&ctx);

        let scene = self.s.scenes.get(self.s.active_scene).map_or("", |scene| scene.name.as_str());
        let scene_name = tr(scene);
        let title = format!("Studio Record — {scene_name}");
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        #[cfg(target_os = "macos")]
        let minimize = {
            let number = trf("Scene {}", &[&(self.s.active_scene + 1)]);
            let title = format!("{number} — {scene_name}");
            let minimize = studio_title_bar(ui, &t, &title);
            if minimize {
                self.floated_from_minimize = true;
            }
            minimize
        };
        let preview = self.docked_panel(ui, &t);
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(Color32::from_rgb(233, 233, 238))
                .inner_margin(egui::Margin::ZERO))
            .show(ui, |ui| self.stage(ui, &t, preview));

        self.settings_window(&ctx, &t);
        self.share_picker_window(&ctx, &t);
        self.palette_ui(&ctx, &t);
        self.setup_ui(&ctx, &t);
        self.toasts_ui(&ctx, &t);
        self.extra_windows(&ctx, &t);
        #[cfg(target_os = "macos")]
        if minimize {
            // Show the child viewport before minimizing. eframe skips UI for
            // a hidden root that doesn't yet have a visible child viewport.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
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
    fn docked_panel(&mut self, ui: &mut Ui, t: &Tokens) -> Rect {
        let area = ui.available_rect_before_wrap();
        let height = 56.0;
        self.last_studio_size = ui.input(|i| i.viewport().outer_rect.map(|r| r.size())).or(self.last_studio_size);
        let preview = studio_preview_rect(area, height + 64.0);
        let reveal = ui.ctx().animate_bool(egui::Id::unique("scene-controls-reveal"), self.scene_controls_open);
        let dock = egui::Panel::bottom("transport")
            .exact_size(height + 17.0 + 47.0 * reveal)
            .resizable(false)
            .frame(egui::Frame::new().fill(Color32::from_rgb(245, 245, 247))
                .inner_margin(egui::Margin::symmetric(10, 8)))
            .show_separator_line(true)
            .show(ui, |ui| self.panel_contents(ui, t, false, reveal > 0.0));
        if !self.floated_from_minimize {
            if let Some(window) = ui.input(|i| i.viewport().inner_rect) {
                self.dock_origin = Some(window.min + dock.response.rect.min.to_vec2());
            }
        }
        preview
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        let typing = ctx.egui_wants_keyboard_input();
        if ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::Comma)) {
            self.settings_open = !self.settings_open;
        }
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

    fn stage(&mut self, ui: &mut Ui, t: &Tokens, rect: Rect) {
        self.monitor(ui, t, rect);
        self.overlay_handles(ui, t, rect);
    }

    fn scene_controls(&mut self, ui: &mut Ui, t: &Tokens) {
        let index = self.s.active_scene;
        let Some(scene) = self.s.scenes.get(index) else { return };
        let layout = scene.layout;
        let roles = layout.roles();
        let overlay = matches!(layout, Layout::Pip { pip: Role::Camera, .. });
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 30.0), panel_direction(), |ui| {
            ui.set_min_height(30.0);
            ui.spacing_mut().interact_size.y = 30.0;
            ui.spacing_mut().item_spacing.x = 8.0;
            let full_width = ui.available_width();
            let camera_width = (full_width * 0.24).clamp(133.0, 182.0);
            let mic_width = (full_width * 0.21).clamp(135.0, 168.0);
            let source_width = (full_width - camera_width - mic_width - 3.0 * 26.0 - 7.0 * 8.0 - 2.0).max(80.0);
            let current = self.s.camera.as_deref().and_then(|id| self.device(id))
                .map_or("Camera", |device| device.name.as_str()).to_owned();
            let devices = self.devices_for(Role::Camera);
            let camera = panel_field(ui, t, camera_width, &current, Icon::Camera, true, true);
            egui::Popup::menu(&camera).width(camera_width).show(|ui| {
                for device in devices {
                    if ui.selectable_value(&mut self.s.camera, Some(device.id), widgets::Txt::new(device.name)).clicked() {
                        ui.close();
                    }
                }
            });
            if widgets::source_button(ui, t, Icon::Mirror, "Mirror the camera", self.camera_mirrored()).clicked() {
                self.run(ui.ctx(), Command::Mirror);
            }
            ui.add_enabled_ui(overlay, |ui| {
                if widgets::source_button(ui, t, Icon::CameraLock, "Edit camera position and size", self.camera_overlay_unlocked).clicked() {
                    self.camera_overlay_unlocked = !self.camera_overlay_unlocked;
                }
                let placement = self.s.mix.shared_overlay.or(self.s.scenes[index].overlay).unwrap_or_else(|| Overlay::from_settings(&self.s.mix));
                let icon = if placement.shape == PipShape::Circle { Icon::Circle } else { Icon::Square };
                if widgets::source_button(ui, t, icon, "Change camera shape", false).clicked() {
                    let shape = if placement.shape == PipShape::Circle { PipShape::Square } else { PipShape::Circle };
                    self.update_overlay(Overlay { shape, ..placement });
                }
            });
            panel_divider(ui, t, 30.0);
            if roles.contains(&Role::Link) && cfg!(target_os = "macos") {
                let (address, reload) = egui::Frame::new().fill(Color32::from_rgb(233, 233, 237)).corner_radius(7)
                    .stroke(Stroke::new(1.0, Color32::from_black_alpha(16)))
                    .show(ui, |ui| ui.allocate_ui_with_layout(vec2(source_width - 2.0, 28.0), panel_direction(), |ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        let (icon, edit) = ui.allocate_exact_size(vec2(21.0, 24.0), Sense::click());
                        icons::paint(ui.painter(), icon.shrink(4.0), Icon::Link, t.text_secondary);
                        let address = ui.add_sized([source_width - 57.0, 24.0], egui::TextEdit::singleline(&mut self.link_input)
                            .frame(egui::Frame::NONE).hint_text(widgets::Txt::new("Paste a link")).align(Align2::LEFT_CENTER));
                        if edit.on_hover_tr("Edit link").clicked() {
                            address.request_focus();
                        }
                        link_paste_menu(&address);
                        let reload = widgets::button(ui, t, Variant::Ghost, Some(Icon::Refresh), "", None, Some(24.0), 26.0)
                            .on_hover_tr("Reload the page").accessible_name(tr("Reload the page"));
                        (address, reload.clicked())
                    }).inner).inner;
                let enter = address.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if reload || enter {
                    let value = self.link_input.clone();
                    if let Some(page) = &self.link {
                        if page.url == value && page.error.lock().is_none() {
                            page.reload();
                        } else {
                            self.load_link(&value);
                        }
                    } else {
                        self.load_link(&value);
                    }
                }
            } else if let Some(role) = [Role::Screen, Role::Tablet, Role::Link].into_iter().find(|role| roles.contains(role)) {
                if role == Role::Screen {
                    let label = self.s.scenes[index].shared_file.as_deref()
                        .and_then(|url| url.rsplit('/').next())
                        .or_else(|| self.active_device(role).as_deref().map(|id| {
                            self.device(id).map_or("Select a window again", |device| device.name.as_str())
                        }))
                        .unwrap_or("Entire screen");
                    if panel_field(ui, t, source_width, label, Icon::Window, true, false).clicked() {
                        self.share_picker = Some(SharePicker::default());
                    }
                } else {
                    self.panel_source(ui, role, source_width);
                }
            } else {
                panel_field(ui, t, source_width, "Source not used", Icon::Link, false, false);
            }
            panel_divider(ui, t, 30.0);
            let previous_mic = self.s.mic.clone();
            let mic = panel_field(ui, t, mic_width, previous_mic.as_deref().unwrap_or("Default microphone"), Icon::Mic, true, true);
            egui::Popup::menu(&mic).width(mic_width).show(|ui| {
                if ui.selectable_value(&mut self.s.mic, None, widgets::Txt::new("Default microphone")).clicked() {
                    ui.close();
                }
                for name in &self.mics {
                    if ui.selectable_value(&mut self.s.mic, Some(name.clone()), widgets::Txt::new(name)).clicked() {
                        ui.close();
                    }
                }
            });
            if self.s.mic != previous_mic && self.bridge.is_some() {
                self.toggle_bridge();
                self.toggle_bridge();
            }
        });
    }

    fn share_picker_window(&mut self, ctx: &egui::Context, t: &Tokens) {
        let Some(mut picker) = self.share_picker.take() else { return };
        let can_capture = self.perm(PermKind::Screen) == PermStatus::Granted;
        if !picker.previews_started && self.live && can_capture {
            let ids: Vec<_> = self.devices.iter().filter(|device| device.kind == DeviceKind::Window).take(20)
                .filter_map(|device| device.id.strip_prefix("window:").and_then(|value| value.parse::<u32>().ok()))
                .collect();
            if !ids.is_empty() {
                picker.previews_started = true;
                let (send, receive) = unbounded();
                picker.incoming = Some(receive);
                let ctx = ctx.clone();
                let _ = std::thread::Builder::new().name("window-previews".into()).spawn(move || {
                    let Ok(windows) = xcap::Window::all() else { return };
                    for window in windows {
                        let Ok(id) = window.id() else { continue };
                        if !ids.contains(&id) { continue; }
                        let Ok(image) = window.capture_image() else { continue };
                        let preview = image::DynamicImage::ImageRgba8(image).thumbnail(320, 180).to_rgba8();
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [preview.width() as usize, preview.height() as usize], preview.as_raw());
                        if send.send((format!("window:{id}"), image)).is_err() { break; }
                        ctx.request_repaint();
                    }
                });
            }
        }
        if let Some(receiver) = &picker.incoming {
            for (id, image) in receiver.try_iter() {
                let texture = ctx.load_texture(&id, image, egui::TextureOptions::LINEAR);
                picker.thumbnails.insert(id, texture);
            }
        }
        let mut cancelled = false;
        let mut share = false;
        let mut stop = false;
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("share-picker"),
            egui::ViewportBuilder::default().with_title(tr("Choose a source to share"))
                .with_inner_size([720.0, 520.0]).with_min_inner_size([560.0, 390.0]),
            |ui, _| {
                cancelled |= ui.ctx().input(|input| input.viewport().close_requested() || input.key_pressed(egui::Key::Escape));
                let picker_background = Color32::from_rgb(248, 248, 250);
                egui::Panel::bottom("picker-actions").exact_size(45.0).resizable(false)
                    .frame(egui::Frame::new().fill(picker_background).inner_margin(egui::Margin::symmetric(16, 10)))
                    .show(ui, |ui| {
                        ui.with_layout(widgets::end(Align::Center), |ui| {
                            let ready = match &picker.choice {
                                ShareChoice::Screen => can_capture && self.devices.iter().any(|device| device.kind == DeviceKind::Display),
                                ShareChoice::Window(id) => can_capture && self.device(id).is_some(),
                                ShareChoice::File => picker.file.is_some(),
                            };
                            share = ui.add_enabled_ui(ready, |ui| {
                                widgets::button(ui, t, Variant::Primary, None, "Share selected source", None, Some(64.0), 24.0)
                            }).inner.clicked();
                            if self.active_device(Role::Screen).is_some() || self.s.scenes[self.s.active_scene].shared_file.is_some() {
                                stop = widgets::button(ui, t, Variant::Outline, Some(Icon::Stop), "Stop sharing", None, None, 24.0).clicked();
                            }
                            cancelled |= widgets::button(ui, t, Variant::Outline, None, "Cancel", None, Some(60.0), 24.0).clicked();
                        });
                    });
                egui::Panel::top("picker-header").exact_size(59.0).resizable(false)
                    .frame(egui::Frame::new().fill(picker_background).inner_margin(egui::Margin::symmetric(16, 7)))
                    .show(ui, |ui| {
                        let chosen = match &picker.choice {
                            ShareChoice::Screen => tr("Entire screen").into_owned(),
                            ShareChoice::Window(id) => self.device(id).map_or_else(|| tr("Disconnected").into_owned(), |d| d.name.clone()),
                            ShareChoice::File => picker.file.as_deref().and_then(|url| url.rsplit('/').next())
                                .map_or_else(|| tr("File").into_owned(), str::to_owned),
                        };
                        preference_row(ui, 44.0, |ui| {
                            preference_description(ui, t, "Choose a source to share", &trf("Selected: {}", &[&chosen]));
                            ui.with_layout(widgets::end(Align::Center), |ui| {
                                let width = ui.available_width().min(220.0);
                                ui.add_sized([width, 26.0], egui::TextEdit::singleline(&mut picker.search)
                                    .hint_text(widgets::Txt::new("Search open windows"))
                                    .align(if i18n::rtl() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER }));
                            });
                        });
                    });
                egui::CentralPanel::no_frame().frame(egui::Frame::new()
                    .fill(Color32::from_rgb(243, 243, 245)).inner_margin(egui::Margin::symmetric(16, 14)))
                    .show(ui, |ui| {
                        let width = (ui.available_width() - 12.0) / 2.0;
                        let panel_height = width * 0.37 + 40.0;
                        preference_row(ui, panel_height, |ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            let (screen, clicked) = ui.allocate_exact_size(vec2(width, panel_height), Sense::click());
                            if clicked.accessible_name(tr("Entire screen")).clicked() {
                                picker.choice = ShareChoice::Screen;
                            }
                            let active = picker.choice == ShareChoice::Screen;
                            let thumb = picker_card(ui, screen, active);
                            let painter = ui.painter();
                            painter.rect_filled(thumb, 7, Color32::from_rgb(155, 169, 199));
                            let rect = |x, y, w, h| Rect::from_min_size(thumb.min + vec2(x * thumb.width(), y * thumb.height()),
                                vec2(w * thumb.width(), h * thumb.height()));
                            painter.rect_filled(rect(0.47, 0.19, 0.44, 0.56), 5, Color32::from_rgb(250, 250, 252));
                            painter.rect_filled(rect(0.10, 0.31, 0.37, 0.48), 5, Color32::from_rgb(250, 250, 252));
                            painter.rect_filled(rect(0.28, 0.88, 0.44, 0.07), 4, Color32::from_white_alpha(135));
                            if active { picker_check(painter, thumb); }
                            let display = self.devices.iter().find(|device| device.kind == DeviceKind::Display);
                            picker_caption(ui, t, screen, "Entire screen", display.map_or("Display", |device| device.name.as_str()), Icon::Screen);
                            #[cfg(target_os = "macos")]
                            {
                                let (bounds, card) = ui.allocate_exact_size(vec2(width, panel_height), Sense::click());
                                if card.accessible_name(tr("File")).clicked() { picker.choice = ShareChoice::File; }
                                let thumb = picker_card(ui, bounds, picker.choice == ShareChoice::File);
                                let (hovered, file) = ui.input(|input| {
                                    if input.raw.hovered_files.is_empty() && input.raw.dropped_files.is_empty() {
                                        return (false, None);
                                    }
                                    let inside = picker_cursor_position(&tr("Choose a source to share"))
                                        .or_else(|| input.pointer.latest_pos()).is_some_and(|point| thumb.contains(point));
                                    let file = if inside { input.raw.dropped_files.iter().find_map(|file| local_media_url(file.path())) } else { None };
                                    (inside && !input.raw.hovered_files.is_empty(), file)
                                });
                                if let Some(url) = file {
                                    picker.file = Some(url);
                                    picker.choice = ShareChoice::File;
                                }
                                let painter = ui.painter();
                                painter.rect(thumb, 7, if hovered { t.accent_soft } else { Color32::from_rgb(244, 244, 246) },
                                    Stroke::new(1.0, if hovered { t.accent } else { t.border_default }), StrokeKind::Inside);
                                icons::paint(painter, Rect::from_center_size(thumb.center() - vec2(0.0, 11.0), vec2(26.0, 26.0)),
                                    Icon::Upload, if hovered { t.accent } else { t.text_secondary });
                                let text = if hovered { "Release to share" } else { picker.file.as_deref().and_then(|file| file.rsplit('/').next())
                                    .unwrap_or("Drop a file here") };
                                widgets::paint_text(&painter.with_clip_rect(thumb.shrink(7.0)), thumb.center() + vec2(0.0, 14.0), Align2::CENTER_CENTER,
                                    &tr(text), font_medium(12.0), t.text_secondary);
                                if picker.choice == ShareChoice::File { picker_check(painter, thumb); }
                                picker_caption(ui, t, bounds, "File", "Image · PDF · Video", Icon::Folder);
                                let browse = Rect::from_center_size(
                                    pos2(if i18n::rtl() { bounds.left() + 65.0 } else { bounds.right() - 65.0 }, bounds.bottom() - 17.0),
                                    vec2(110.0, 22.0));
                                let mut action = ui.new_child(egui::UiBuilder::new().max_rect(browse));
                                if widgets::button(&mut action, t, Variant::Outline, None, "Browse files", None, Some(110.0), 22.0).clicked() {
                                    picker.choice = ShareChoice::File;
                                    if let Some(url) = choose_local_url(false).and_then(|url| url.path())
                                        .and_then(|path| local_media_url(std::path::Path::new(&path.to_string())))
                                    {
                                        picker.file = Some(url);
                                    }
                                }
                            }
                        });
                        ui.add_space(16.0);
                        #[cfg(target_os = "macos")]
                        self.system_window_picker_button(ui, t);
                        widgets::caption(ui, t, "Open windows");
                        if !can_capture {
                            widgets::label(ui, widgets::Txt::new("Allow Screen & System Audio Recording to list open windows here.")
                                .font(font(12.0)).color(t.text_secondary));

                            widgets::row(ui, |ui| {
                                if widgets::button(ui, t, Variant::Primary, None, "Allow screen sharing", None, None, 30.0).clicked() {
                                    permissions::request(PermKind::Screen, |_| {});
                                    permissions::open_settings(PermKind::Screen);
                                }
                                if widgets::button(ui, t, Variant::Outline, None, "Reopen Studio Record", None, None, 30.0).clicked() {
                                    self.reopen_requested = true;
                                }
                            });
                            return;
                        }
                        let search = picker.search.trim().to_lowercase();
                        let mut windows = self.devices.iter().filter(|device| device.kind == DeviceKind::Window
                            && (device.name.to_lowercase().contains(&search) || device.detail.to_lowercase().contains(&search)))
                            .peekable();
                        if windows.peek().is_none() {
                            let message = if search.is_empty() { "No shareable windows found. Open a window to share." } else { "No windows match your search." };
                            widgets::label(ui, widgets::Txt::new(message).font(font(12.0)).color(t.text_secondary));

                            return;
                        }
                        let width = (ui.available_width() - 26.0) / 4.0;
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            egui::Grid::new("picker-windows").num_columns(4).spacing(vec2(6.0, 6.0)).show(ui, |ui| {
                                for (index, window) in windows.enumerate() {
                                    let candidate = ShareChoice::Window(window.id.clone());
                                    let (bounds, tile) = ui.allocate_exact_size(vec2(width, width * 0.62 + 27.0), Sense::click());
                                    let picked = picker.choice == candidate;
                                    let painter = ui.painter().with_clip_rect(bounds);
                                    painter.rect(bounds, R_SM, t.bg_surface, Stroke::new(1.0,
                                        if picked { t.accent } else { t.border_subtle }), StrokeKind::Inside);
                                    let picture = Rect::from_min_max(bounds.min + vec2(4.0, 4.0), bounds.max - vec2(4.0, 27.0));
                                    painter.rect_filled(picture, R_SM, t.bg_inset);
                                    if let Some(texture) = picker.thumbnails.get(&window.id) {
                                        let [w, h] = texture.size();
                                        let fit = picture.width().min(picture.height() * w as f32 / h as f32);
                                        let image = Rect::from_center_size(picture.center(), vec2(fit, fit * h as f32 / w as f32));
                                        painter.image(texture.id(), image, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                                    } else {
                                        icons::paint(&painter, Rect::from_center_size(picture.center(), vec2(22.0, 22.0)), Icon::Window, t.text_tertiary);
                                    }
                                    let short: String = window.name.chars().take(19).collect();
                                    widgets::paint_text(&painter, bounds.center_bottom() - vec2(0.0, 17.0), Align2::CENTER_CENTER,
                                        &short, font_medium(11.0), t.text_primary);
                                    widgets::paint_text(&painter, bounds.center_bottom() - vec2(0.0, 6.0), Align2::CENTER_CENTER,
                                        &window.detail, font(9.0), t.text_secondary);
                                    if tile.accessible_name(window.name.clone()).on_hover_tr(&window.name).clicked() {
                                        picker.choice = candidate;
                                    }
                                    if index % 4 == 3 { ui.end_row(); }
                                }
                            });
                        });
                    });
            },
        );
        if stop {
            let previous = self.active_device(Role::Screen).clone();
            let scene = &mut self.s.scenes[self.s.active_scene];
            scene.window = Some(WindowSource { device: None, stopped: true });
            scene.shared_file = None;
            self.apply_scene_changes(previous);
            return;
        }
        if cancelled {
            return;
        }
        if !share {
            self.share_picker = Some(picker);
            return;
        }
        let previous = self.active_device(Role::Screen).clone();
        let (device, file) = match picker.choice {
            ShareChoice::Screen => (self.devices.iter().find(|device| device.kind == DeviceKind::Display).map(|device| device.id.clone()), None),
            ShareChoice::Window(id) => (Some(id), None),
            ShareChoice::File => (None, picker.file),
        };
        if let Some(scene) = self.s.scenes.get_mut(self.s.active_scene) {
            scene.window = Some(WindowSource { device, stopped: false });
            scene.shared_file = file;
            self.apply_scene_changes(previous);
        }
    }

    #[cfg(target_os = "macos")]
    fn system_window_picker_button(&mut self, ui: &mut Ui, t: &Tokens) {
        if !capture::mac::system_window_picker_available() {
            return;
        }
        let response = ui.add_enabled_ui(self.system_window_picker.is_none(), |ui| {
            widgets::button(ui, t, Variant::Outline, Some(Icon::Window), "Choose a window in macOS", None, None, 30.0)
        }).inner;
        if response.clicked() {
            self.system_window_picker = capture::mac::SystemWindowPicker::present().map(|picker| (self.s.active_scene, picker));
        }
    }

    #[cfg(target_os = "macos")]
    fn poll_system_window_picker(&mut self) {
        let Some((index, picker)) = &self.system_window_picker else { return };
        let Ok(result) = picker.result.try_recv() else { return };
        let index = *index;
        self.system_window_picker = None;
        match result {
            Ok(Some(selection)) if index == self.s.active_scene && self.s.scenes[index].layout.roles().contains(&Role::Screen) => {
                let previous = self.active_device(Role::Screen).clone();
                let id = selection.device.id.clone();
                self.system_windows.insert(id.clone(), selection);
                self.s.scenes[index].window = Some(WindowSource { device: Some(id), stopped: false });
                self.s.scenes[index].shared_file = None;
                self.share_picker = None;
                self.apply_scene_changes(previous);
            }
            Err(error) => self.toast(error, None, true),
            _ => {}
        }
    }

    fn panel_source(&mut self, ui: &mut Ui, role: Role, width: f32) {
        let index = self.s.active_scene;
        let previous = self.active_device(role).clone();
        let mut choice = previous.clone();
        let devices = self.devices_for(role);
        let label = previous.as_deref().and_then(|id| self.device(id)).map_or(role.label(), |device| device.name.as_str());
        egui::ComboBox::from_id_salt(("panel-source", role)).width(width).truncate()
            .selected_text(widgets::Txt::new(label)).show_ui(ui, |ui| {
                for device in devices {
                    ui.selectable_value(&mut choice, Some(device.id), widgets::Txt::new(device.name));
                }
            });
        if choice != previous {
            if let Some(window) = self.s.scenes[index].window.as_mut().filter(|_| role == Role::Screen) {
                window.device = choice;
                self.apply_scene_changes(previous);
            } else {
                *self.s.device_for_mut(role) = choice;
            }
        }
    }

    fn camera_mirrored(&self) -> bool {
        if self.s.mix.shared_overlay.is_some() {
            return self.s.mix.mirror_camera;
        }
        self.s.scenes.get(self.s.active_scene).and_then(|scene| scene.mirror_camera).unwrap_or(self.s.mix.mirror_camera)
    }

    fn update_overlay(&mut self, placement: Overlay) {
        if self.s.mix.shared_overlay.is_some() {
            self.s.mix.shared_overlay = Some(placement);
            self.push_mix_settings();
            return;
        }
        if let Some(scene) = self.s.scenes.get_mut(self.s.active_scene) {
            scene.overlay = Some(placement);
            if let Some(active) = self.mixer.state.lock().scenes.get_mut(self.s.active_scene) {
                active.overlay = Some(placement);
            }
        }
    }

    fn overlay_handles(&mut self, ui: &mut Ui, t: &Tokens, preview: Rect) {
        if !self.camera_overlay_unlocked || self.panel_locked || !self.s.camera_on {
            return;
        }
        let Some(scene) = self.s.scenes.get(self.s.active_scene) else { return };
        if scene.overlay_hidden || !matches!(scene.layout, Layout::Pip { pip: Role::Camera, .. }) {
            return;
        }
        let mut placement = self.s.mix.shared_overlay.or(scene.overlay).unwrap_or_else(|| Overlay::from_settings(&self.s.mix));
        let Some((_, [x, y, w, h], _)) = mixer::layout_boxes(scene.layout, Some(placement), &self.s.mix).last().copied() else { return };
        let bounds = Rect::from_min_size(preview.min + vec2(x * preview.width(), y * preview.height()),
            vec2(w * preview.width(), h * preview.height()));
        let drag = ui.interact(bounds, ui.scope_id().with("overlay-drag"), Sense::drag()).on_hover_cursor(egui::CursorIcon::Grab);
        let motion = ui.input(|input| input.pointer.delta());
        let mut changed = false;
        if drag.dragged() && motion != egui::Vec2::ZERO {
            placement.x = (placement.x + motion.x / (preview.width() - bounds.width()).max(1.0)).clamp(0.0, 1.0);
            placement.y = (placement.y + motion.y / (preview.height() - bounds.height()).max(1.0)).clamp(0.0, 1.0);
            changed = true;
        }
        let stroke = Stroke::new(1.5, t.accent);
        let paint = ui.painter();
        for (a, b) in [(bounds.left_top(), bounds.right_top()), (bounds.right_top(), bounds.right_bottom()),
            (bounds.right_bottom(), bounds.left_bottom()), (bounds.left_bottom(), bounds.left_top())]
        {
            let d = b - a;
            let length = d.length();
            if length > 0.0 {
                let direction = d / length;
                for offset in (0..length.ceil() as usize).step_by(8) {
                    paint.line_segment([a + direction * offset as f32, a + direction * (offset as f32 + 4.0).min(length)], stroke);
                }
            }
        }
        for (index, corner) in [bounds.left_top(), bounds.right_top(), bounds.left_bottom(), bounds.right_bottom()].into_iter().enumerate() {
            let hit = Rect::from_center_size(corner, vec2(16.0, 16.0));
            let cursor = if index == 0 || index == 3 { egui::CursorIcon::ResizeNwSe } else { egui::CursorIcon::ResizeNeSw };
            let resize = ui.interact(hit, ui.scope_id().with(("overlay-resize", index)), Sense::drag()).on_hover_cursor(cursor);
            paint.circle_filled(corner, 4.0, t.accent);
            if resize.dragged() && motion != egui::Vec2::ZERO {
                let side = if index % 2 == 0 { -1.0 } else { 1.0 };
                let top = if index < 2 { -1.0 } else { 1.0 };
                let delta = (motion.x * side + motion.y * top) / preview.width();
                placement.width = (placement.width + delta).clamp(0.10, if placement.shape == PipShape::Rounded { 1.0 } else { 9.0 / 16.0 });
                changed = true;
            }
        }
        if changed {
            self.update_overlay(placement);
        }
    }

    /// The Link bar: slide Back / Next, the address, Load, page controls.
    fn link_bar(&mut self, ui: &mut Ui, t: &Tokens) {
        let has_link = self.link.as_ref().is_some_and(|l| !l.url.is_empty());
        let h = 36.0;
        #[cfg(target_os = "macos")]
        let mut local_file = None;
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 52.0), panel_direction(), |ui| {
            ui.set_min_height(52.0);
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
            link_paste_menu(&resp);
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
        let radius = CornerRadius::same(10);
        let shadow = egui::epaint::Shadow { offset: [0, 4], blur: 14, spread: 0, color: Color32::from_black_alpha(56) };
        p.add(shadow.as_shape(rect, radius));
        p.rect_filled(rect, radius, t.monitor_bg);
        if let Some(tex) = &self.program_tex {
            p.add(egui::Shape::Rect(
                egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
            ));
        }

        // Explain empty slots right where they appear.
        let scene = self.s.scenes.get(self.s.active_scene);
        let layout = self.preview_layout();
        let any_live = layout.roles().iter().any(|r| self.role_live(*r));
        for (role, b, round) in mixer::layout_boxes(layout, scene.and_then(|scene| scene.overlay), &self.s.mix) {
            if self.mixer.hold() || self.role_live(role) {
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

        let colors = [t.accent, t.accent, t.danger];
        let active = [
            self.vcam.as_ref().is_some_and(|camera| matches!(camera.status(), VcamStatus::On { .. })),
            self.mixer.hold(),
            self.s.mic_muted,
        ];
        let labels = ["Live", "Standby", "Mic muted"];
        let icons = [Some(Icon::Live), Some(Icon::Pause), None];
        let mut offset = 12.0;
        for index in 0..labels.len() {
            if active[index] {
                let color = colors[index];
                offset += preview_badge(&p, rect, offset, &tr(labels[index]), icons[index], color, true) + 6.0;
            }
        }
        if let Some(recording) = &self.recording {
            let seconds = recording.elapsed().as_secs();
            preview_badge(&p, rect, 12.0, &format!("REC  {:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60),
                Some(Icon::Record), t.danger, false);
        }
        // Tally frame.
        let border = if recording { Stroke::new(2.0, t.accent) } else { Stroke::new(1.0, t.border_subtle) };
        p.rect_stroke(rect, radius, border, StrokeKind::Outside);
    }

    fn preview_layout(&self) -> Layout {
        let layout = self.s.scenes.get(self.s.active_scene).map_or(Layout::Full(Role::Camera), Scene::output_layout);
        match layout {
            Layout::Pip { main, pip: Role::Camera } if !self.s.camera_on => Layout::Full(main),
            _ => layout,
        }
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
                _ => ("No link yet".into(), "Paste a link below the preview, or type an address and press Return.".into()),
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
            if role == Role::Screen && (id.starts_with("system-window:") || id.starts_with("window:")) {
                return ("Select a window again".into(), "Open the source selector below the preview and choose the window.".into());
            }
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

    fn settings_window(&mut self, ctx: &egui::Context, t: &Tokens) {
        if !self.settings_open {
            return;
        }
        let size = ctx.input(|i| i.viewport().monitor_size.unwrap_or(vec2(800.0, 800.0)));
        let viewport = egui::ViewportBuilder::default()
            .with_title(tr(SETTINGS_TABS[self.settings_tab].0))
            .with_inner_size([640.0_f32.min(size.x - 24.0), 560.0_f32.min(size.y - 80.0)])
            .with_resizable(false);
        #[cfg(target_os = "macos")]
        let viewport = viewport.with_fullsize_content_view(true)
            .with_titlebar_shown(false).with_title_shown(false).with_titlebar_buttons_shown(false);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("studio-settings"),
            viewport,
            |ui, _| {
                if ui.ctx().input(|input| input.viewport().close_requested()) {
                    self.settings_open = false;
                }
                #[cfg(target_os = "macos")]
                if preference_title_bar(ui, SETTINGS_TABS[self.settings_tab].0) {
                    self.settings_open = false;
                }
                egui::CentralPanel::no_frame()
                    .frame(egui::Frame::new().fill(Color32::from_rgb(243, 243, 245)))
                    .show(ui, |ui| self.sidebar(ui, t));
            },
        );
    }

    fn sidebar(&mut self, ui: &mut Ui, t: &Tokens) {
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::Frame::new().fill(Color32::from_rgb(241, 241, 243)).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(2.0);
                let width = (ui.available_width().min(454.0) - 10.0) / SETTINGS_TABS.len() as f32;
                ui.allocate_ui_with_layout(vec2(width * 6.0 + 10.0, 48.0), panel_direction(), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (index, (label, icon)) in SETTINGS_TABS.iter().enumerate() {
                        let (bounds, tab) = ui.allocate_exact_size(vec2(width, 48.0), Sense::click());
                        let tab = tab.accessible_name(tr(label)).on_hover_cursor(egui::CursorIcon::PointingHand);
                        let selected = index == self.settings_tab;
                        if selected || tab.hovered() {
                            ui.painter().rect_filled(bounds, 7, Color32::from_black_alpha(if selected { 17 } else { 8 }));
                        }
                        let color = if selected { Color32::from_rgb(10, 124, 240) } else { Color32::from_rgb(90, 90, 95) };
                        icons::paint(ui.painter(), Rect::from_center_size(pos2(bounds.center().x, bounds.top() + 15.0), vec2(20.0, 20.0)), *icon, color);
                        widgets::paint_text(ui.painter(), pos2(bounds.center().x, bounds.top() + 35.0),
                            Align2::CENTER_CENTER, &tr(label), font_medium(11.0), color);
                        if tab.clicked() {
                            self.settings_tab = index;
                        }
                    }
                });
                ui.add_space(7.0);
            });
        });
        preference_divider(ui);
        egui::ScrollArea::vertical().id_salt(("settings-content", self.settings_tab))
            .auto_shrink([false, false]).show(ui, |ui| egui::Frame::new().inner_margin(egui::Margin::symmetric(18, 16)).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.visuals_mut().override_text_color = Some(t.text_primary);
            match self.settings_tab {
                0 => self.recording_settings(ui, t),
                1 => self.scene_settings(ui, t),
                2 => self.standby_settings(ui, t),
                3 => self.shortcut_settings(ui, t),
                4 => self.permissions_settings(ui, t),
                _ => self.general_settings(ui, t),
            }
        }));
    }

    fn general_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        preference_group(ui, |ui| {
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Interface language"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    let selected = usize::from(i18n::lang() == Lang::En);
                    if let Some(index) = widgets::preference_segments(ui, t, "preference-language",
                        &["עברית", "English"], selected, 148.0)
                    {
                        self.set_lang(ui.ctx(), [Lang::He, Lang::En][index]);
                    }
                });
            });
        });
        ui.add_space(S8);
        self.look_card(ui, t);
        ui.add_space(6.0);
        ui.scope(|ui| {
            egui::CollapsingHeader::new(widgets::Txt::new("Output and audio")).show(ui, |ui| {
                self.output_card(ui, t);
                ui.checkbox(&mut self.s.high_quality, widgets::Txt::new("High-quality recording"));
                if self.s.folder.is_some() && ui.button(widgets::Txt::new("Use default folder")).clicked() {
                    self.s.folder = None;
                }
            });
            egui::CollapsingHeader::new(widgets::Txt::new("Sources")).show(ui, |ui| {
                for role in Role::DEVICES {
                    self.source_card(ui, t, role);
                }
                if cfg!(target_os = "macos") {
                    self.link_card(ui, t);
                } else {
                    self.source_card(ui, t, Role::Link);
                }
            });
        });
    }

    fn permissions_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        #[cfg(target_os = "macos")]
        let accessibility = self.live && permissions::accessibility_granted();
        #[cfg(not(target_os = "macos"))]
        let accessibility = true;
        let camera_for_calls = !self.vcam_targets.is_empty();
        let requested = [
            (PermKind::Camera, Icon::Camera, Color32::from_rgb(52, 199, 89), "Camera", "Face video in every scene"),
            (PermKind::Microphone, Icon::Mic, Color32::from_rgb(255, 159, 10), "Microphone", "Microphone audio in calls and recordings"),
            (PermKind::Screen, Icon::Screen, Color32::from_rgb(175, 82, 222), "Screen and system audio", "Share a window or screen with its audio"),
        ];
        let granted = requested.iter().filter(|(kind, ..)| self.perm(*kind) == PermStatus::Granted).count()
            + usize::from(camera_for_calls) + usize::from(accessibility);
        preference_row(ui, 16.0, |ui| {
            widgets::caption(ui, t, "System permissions");
            ui.with_layout(widgets::end(Align::Center), |ui| {
                let summary = if granted == 5 { tr("All permissions granted").into_owned() }
                    else { trf("{} of 5 permissions granted", &[&granted]) };
                widgets::label(ui, widgets::Txt::new(summary).font(font_semibold(11.5))
                    .color(if granted == 5 { Color32::from_rgb(36, 161, 72) } else { Color32::from_rgb(163, 99, 10) }));
            });
        });
        preference_group(ui, |ui| {
            for (kind, icon, color, title, detail) in requested {
                let status = self.perm(kind);
                preference_permission(ui, t, (icon, color, title, detail), status == PermStatus::Granted, |ui| {
                    let label = if status == PermStatus::NotAsked || kind == PermKind::Screen && !self.screen_requested { "Allow" } else { "Open System Settings" };
                    if widgets::button(ui, t, Variant::Outline, None, label, None, None, 22.0).clicked() {
                        let ctx = ui.ctx().clone();
                        let first_screen_request = kind == PermKind::Screen && !self.screen_requested;
                        if first_screen_request { self.screen_requested = true; }
                        if status == PermStatus::NotAsked || first_screen_request {
                            permissions::request(kind, move |_| ctx.request_repaint());
                        } else {
                            permissions::open_settings(kind);
                        }
                    }
                });
                preference_divider(ui);
            }
            let camera_detail = match self.vcam.as_ref().map(|v| v.status()) {
                Some(VcamStatus::On { target }) => trf("Select {} in Zoom", &[&target]),
                Some(VcamStatus::Error(e)) => e,
                _ => tr("Use Studio Record as a camera in Zoom").into_owned(),
            };
            preference_permission(ui, t, (Icon::Live, Color32::from_rgb(10, 132, 255), "Virtual camera extension",
                &camera_detail), camera_for_calls, |ui| {
                if widgets::button(ui, t, Variant::Outline, None, "Get driver", None, None, 22.0).clicked() {
                    let _ = open::that(if cfg!(target_os = "linux") { "https://github.com/umlaeute/v4l2loopback#install" }
                        else { "https://obsproject.com/download" });
                }
            });
            preference_divider(ui);
            preference_permission(ui, t, (Icon::Accessibility, Color32::from_rgb(94, 92, 230), "Accessibility",
                "Previous and next in the shared window"), accessibility, |ui| {
                #[cfg(target_os = "macos")]
                if widgets::button(ui, t, Variant::Outline, None, "Open System Settings", None, None, 22.0).clicked() {
                    permissions::open_accessibility_settings();
                }
            });
            #[cfg(target_os = "macos")]
            {
                preference_divider(ui);
                let installed = self.outputs.iter().any(|name| name.to_ascii_lowercase().contains("blackhole"));
                let audio_detail = match self.bridge.as_ref().map(|b| b.status()) {
                    Some(BridgeStatus::On(name)) => trf("Select {} in Zoom", &[&name]),
                    Some(BridgeStatus::Error(e)) => e,
                    _ => tr("BlackHole sends microphone audio from Studio Record to Zoom").into_owned(),
                };
                preference_permission(ui, t, (Icon::Mic, Color32::from_rgb(10, 132, 255), "Virtual microphone",
                    &audio_detail), installed, |ui| {
                    if widgets::button(ui, t, Variant::Outline, None, "Download BlackHole", None, None, 22.0).clicked() {
                        let _ = open::that("https://existential.audio/blackhole/");
                    }
                });
            }
        });
        preference_row(ui, 26.0, |ui| {
            widgets::label(ui, widgets::Txt::new("Some permissions take effect after reopening Studio Record.")
                .font(font(11.5)).color(t.text_secondary));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                if widgets::button(ui, t, Variant::Outline, None, "Reopen", None, None, 22.0).clicked() {
                    self.reopen_requested = true;
                }
            });
        });
        egui::CollapsingHeader::new(widgets::Txt::new("Device diagnostics")).show(ui, |ui| {
            for kind in [PermKind::Camera, PermKind::Microphone, PermKind::Screen] {
                self.perm_row(ui, t, kind);
            }
            self.vcam_row(ui, t);
            self.bridge_row(ui, t);
            if let Some(note) = &self.perm_note {
                widgets::label(ui, widgets::Txt::new(note).font(font(12.0)).color(t.text_secondary));
            }
        });
    }

    fn shortcut_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        let mut refresh = preference_group(ui, |ui| {
            preference_row(ui, 48.0, |ui| {
                preference_description(ui, t, "Global shortcuts", "Active with Zoom or another app in front");
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    widgets::switch(ui, t, &mut self.s.global_shortcuts).accessible_name(tr("Global shortcuts")).changed()
                }).inner
            })
        });
        let captions = ["Start or stop recording", "Broadcast to the virtual camera", "Standby",
            "Microphone audio", "Screen audio", "Camera video", "Back", "Next", "Lock the control panel", "Show or hide the control panel"];
        for (section, indices) in [("Broadcast and recording", 0..3), ("Audio and video", 3..6), ("Navigation and panel", 6..10)] {
            ui.add_space(6.0);
            widgets::caption(ui, t, section);
            preference_group(ui, |ui| {
                for (row, index) in indices.enumerate() {
                    if row > 0 { preference_divider(ui); }
                    let (label, default, _) = SHORTCUTS[index];
                    let custom = self.s.shortcut_overrides.get(label);
                    let editing = self.editing_shortcut == Some(index);
                    let key = if editing { tr("Press a shortcut").into_owned() }
                        else { shortcut_label(custom.map_or(default, String::as_str)) };
                    ui.add_enabled_ui(self.s.global_shortcuts, |ui| preference_row(ui, 36.0, |ui| {
                        widgets::label(ui, widgets::Txt::new(captions[index]));
                        ui.with_layout(widgets::end(Align::Center), |ui| {
                            if widgets::button(ui, t, if editing || custom.is_some() { Variant::AccentOutline } else { Variant::Outline },
                                None, &key, None, Some(74.0), 22.0).on_hover_tr("Press a shortcut").clicked()
                            {
                                self.editing_shortcut = Some(index);
                            }
                        });
                    }));
                }
            });
        }
        ui.add_space(6.0);
        widgets::caption(ui, t, "Scenes");
        preference_group(ui, |ui| preference_row(ui, 36.0, |ui| {
            widgets::label(ui, widgets::Txt::new("Switch to scenes 1–9"));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                widgets::label(ui, widgets::Txt::new("⌃⌥ 1…9").font(mono(11.5)));
            });
        }));
        preference_row(ui, 32.0, |ui| {
            widgets::label(ui, widgets::Txt::new("Click a shortcut and enter a new combination.")
                .font(font(11.5)).color(t.text_secondary));
            ui.with_layout(widgets::end(Align::Center), |ui| {
                if widgets::button(ui, t, Variant::Outline, None, "Restore shortcut defaults", None, None, 22.0).clicked() {
                    self.s.shortcut_overrides.clear();
                    self.editing_shortcut = None;
                    refresh = true;
                }
            });
        });
        if let Some(index) = self.editing_shortcut {
            let event = ui.input(|input| input.events.iter().find_map(|event| match event {
                egui::Event::Key { key, modifiers, pressed: true, repeat: false, .. } => Some((*key, *modifiers)),
                _ => None,
            }));
            if let Some((key, modifiers)) = event {
                if key == egui::Key::Escape {
                    self.editing_shortcut = None;
                } else if modifiers.alt || modifiers.ctrl || modifiers.mac_cmd || modifiers.shift {
                    let mut binding = String::new();
                    for (pressed, prefix) in [(modifiers.ctrl, "Ctrl+"), (modifiers.alt, "Alt+"),
                        (modifiers.shift, "Shift+"), (modifiers.mac_cmd, "Cmd+")]
                    {
                        if pressed { binding.push_str(prefix); }
                    }
                    binding.push_str(key.name());
                    if let Ok(parsed) = binding.parse::<Shortcut>() {
                        let (label, default, _) = SHORTCUTS[index];
                        let reserved = (1..=9).any(|digit| format!("Ctrl+Alt+{digit}").parse::<Shortcut>().ok() == Some(parsed));
                        let in_use = SHORTCUTS.iter().enumerate().any(|(other, (name, default, _))| {
                            other != index && self.s.shortcut_overrides.get(*name).map_or(*default, String::as_str)
                                .parse::<Shortcut>().ok() == Some(parsed)
                        });
                        if reserved || in_use {
                            self.toast("This shortcut is already assigned.".into(), None, true);
                        } else {
                            let old = self.s.shortcut_overrides.clone();
                            if binding == default {
                                self.s.shortcut_overrides.remove(label);
                            } else {
                                self.s.shortcut_overrides.insert(label.into(), binding);
                            }
                            if self.hotkeys.as_ref().is_some_and(|keys| !keys.configure(&self.s)) {
                                self.s.shortcut_overrides = old;
                                refresh = true;
                                self.toast("The system could not register this shortcut.".into(), None, true);
                            }
                            self.editing_shortcut = None;
                        }
                    }
                }
            }
        }
        if refresh {
            if let Some(keys) = &self.hotkeys {
                keys.configure(&self.s);
            }
        }
    }

    fn standby_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        widgets::caption(ui, t, "What appears during standby");
        let mut changed = false;
        preference_group(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(12.0);
                let width = ui.available_width().min(360.0);
                let (area, _) = ui.allocate_exact_size(vec2(width, width * 9.0 / 16.0), Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(area, 8, Color32::from_rgb(20, 20, 22));
                if let Some(texture) = &self.standby_preview {
                    let ratio = texture.size()[0] as f32 / texture.size()[1] as f32;
                    let width = area.width().min(area.height() * ratio);
                    let image = Rect::from_center_size(area.center(), vec2(width, width / ratio));
                    painter.add(egui::epaint::RectShape::filled(image, 8, Color32::WHITE)
                        .with_texture(texture.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))));
                } else {
                    let text = if self.s.standby_uses_image { "Choose standby image" } else { "Starting shortly" };
                    widgets::paint_text(painter, area.center(), Align2::CENTER_CENTER, &tr(text), font_semibold(24.0), Color32::WHITE);
                }
                let label = widgets::text_galley(painter, &tr("Preview"), font_semibold(10.0), Color32::WHITE);
                let badge = Align2::RIGHT_TOP.anchor_size(area.right_top() + vec2(-7.0, 7.0), vec2(label.size().x + 25.0, 18.0));
                painter.rect_filled(badge, 9, Color32::from_black_alpha(128));
                icons::paint(painter, Rect::from_center_size(badge.left_center() + vec2(11.0, 0.0), vec2(11.0, 11.0)), Icon::Pause, Color32::WHITE);
                painter.galley(pos2(badge.left() + 18.0, badge.center().y - label.size().y / 2.0), label, Color32::WHITE);
                ui.add_space(12.0);
            });
            preference_divider(ui);
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Type"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    if let Some(mode) = widgets::preference_segments(ui, t, "standby-mode",
                        &["Text", "Image"], usize::from(self.s.standby_uses_image), 126.0)
                    {
                        self.s.standby_uses_image = mode == 1;
                        changed = true;
                    }
                });
            });
            preference_divider(ui);
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new(if self.s.standby_uses_image { "Image · 16:9 recommended" } else { "Text" }));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    if self.s.standby_uses_image {
                        #[cfg(target_os = "macos")]
                        if widgets::button(ui, t, Variant::Outline, None, "Choose standby image", None, None, 22.0).clicked() {
                            if let Some(path) = choose_local_url(false).and_then(|url| url.path()).map(|path| PathBuf::from(path.to_string())) {
                                match image::open(&path) {
                                    Ok(_) => {
                                        self.s.standby_image = Some(path);
                                        changed = true;
                                    }
                                    Err(_) => self.toast("Couldn't read the standby image.".into(), None, true),
                                }
                            }
                        }
                    } else {
                        changed |= ui.add(egui::TextEdit::singleline(&mut self.s.standby_text)
                            .hint_text(widgets::Txt::new("Starting shortly")).desired_width(ui.available_width().min(240.0))
                            .align(if i18n::rtl() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER })).changed();
                    }
                });
            });
        });
        if changed {
            self.refresh_standby(ui.ctx());
        }
    }

    fn refresh_standby(&mut self, ctx: &egui::Context) {
        let card = if self.s.standby_uses_image {
            self.s.standby_image.as_ref().and_then(|path| image::open(path).ok()).map(|image| {
                let image = image.thumbnail(1920, 1080).to_rgba8();
                let (width, height) = image.dimensions();
                crate::frame::Frame::new(width, height, image.into_raw())
            })
        } else {
            let text = self.s.standby_text.trim();
            let text = if text.is_empty() { tr("Starting shortly") } else { std::borrow::Cow::Borrowed(text) };
            Some(standby_text_frame(&text))
        };
        self.standby_preview = card.as_ref().map(|frame| {
            ctx.load_texture("standby-card", egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize], &frame.data), egui::TextureOptions::LINEAR)
        });
        self.mixer.state.lock().standby = card.map(Arc::new);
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
        let status = self.bridge.as_ref().map(AudioBridge::status);
        let detail = match (&virt, &status) {
            (_, Some(BridgeStatus::On(_))) => "Live — choose it as the microphone in your call (Mute here mutes the call too).".to_string(),
            (_, Some(BridgeStatus::Error(error))) => error.clone(),
            (_, Some(BridgeStatus::Starting)) => tr("Starting…").into_owned(),
            (Some(_), None) if self.perm(PermKind::Microphone) != PermStatus::Granted =>
                tr("Allow microphone access in Setup check to use audio for calls.").into_owned(),
            (Some(v), None) => trf("Optional. \"{}\" found — turn on to send your voice through Studio Record.", &[v]),
            (None, None) => "Optional. Calls can use your microphone directly. For one Mute button for everything, add a free virtual mic.".into(),
        };
        let mut toggle = false;
        let ok = match status {
            Some(BridgeStatus::On(_)) => Some(true),
            Some(BridgeStatus::Error(_)) => Some(false),
            _ => None,
        };
        Self::setup_row(ui, t, Icon::Mic, "Audio for calls", ok, &detail, |ui| {
            if on || virt.is_some() {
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
                    widgets::switch(ui, t, &mut self.s.record_screen_audio)
                        .accessible_name(tr("Record screen audio"))
                        .on_hover_tr("Record screen audio");
                });
            });
        });
        if !supported {
            widgets::label(ui, widgets::Txt::new("Screen audio requires macOS 13 or later.").font(font(12.0)).color(t.text_tertiary));
            return;
        }
        if self.s.record_screen_audio {
            if self.live && self.perm(PermKind::Screen) != PermStatus::Granted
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
            let engine = self.engine.lock().clone();
            let full = ui.available_width();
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

        });
    }

    fn recording_settings(&mut self, ui: &mut Ui, t: &Tokens) {
        widgets::caption(ui, t, "Quality");
        preference_group(ui, |ui| {
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Recording resolution"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    let sizes = [OutputSize::P720, OutputSize::P1080, OutputSize::P2160];
                    let selected = sizes.iter().position(|size| *size == self.s.mix.size).unwrap_or(1);
                    if let Some(index) = ui.add_enabled_ui(self.recording.is_none(), |ui| {
                        widgets::preference_segments(ui, t, "recording-resolution", &["720p", "1080p", "4K"], selected, 150.0)
                    }).inner {
                        if sizes[index] != self.s.mix.size {
                            self.s.mix.size = sizes[index];
                            self.push_mix_settings();
                            self.restart_sources();
                            self.restart_vcam();
                        }
                    }
                });
            });
        });
        ui.add_space(S8);
        widgets::caption(ui, t, "Save recordings");
        preference_group(ui, |ui| {
            let folder = self.s.folder();
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Destination folder"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    #[cfg(target_os = "macos")]
                    if widgets::button(ui, t, Variant::Outline, None, "Choose recordings folder", None, None, 22.0).clicked() {
                        if let Some(folder) = choose_recordings_folder() {
                            self.s.folder = Some(folder);
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        if widgets::button(ui, t, Variant::Outline, None, "Choose recordings folder", None, None, 22.0).clicked() {
                            let path = PathBuf::from(self.folder_input.trim());
                            if path.is_absolute() {
                                self.s.folder = Some(path);
                            }
                        }
                        ui.text_edit_singleline(&mut self.folder_input);
                    }
                    let (icon, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                    icons::paint(ui.painter(), icon, Icon::Folder, Color32::from_rgb(94, 167, 248));
                    let display = dirs::home_dir().and_then(|home| folder.strip_prefix(home).ok().map(|path| format!("~/{}", path.display())))
                        .unwrap_or_else(|| folder.display().to_string());
                    widgets::label_trunc(ui, widgets::Txt::new(display).font(font(12.0)).color(t.text_secondary))
                        .on_hover_tr(folder.display().to_string());
                });
            });
            preference_divider(ui);
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("File name"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                        ui.add_sized([200.0, 24.0], egui::TextEdit::singleline(&mut self.s.recording_prefix)
                        .align(Align2::LEFT_CENTER).hint_text("StudioRecord"));
                });
            });
            preference_divider(ui);
            preference_row(ui, 40.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Automatically add date and time"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    widgets::switch(ui, t, &mut self.s.recording_timestamp)
                        .accessible_name(tr("Automatically add date and time"));
                });
            });
        });
        let example = recorder::recording_stem(&self.s.recording_prefix, self.s.recording_timestamp, chrono::Local::now());
        preference_row(ui, 40.0, |ui| {
            widgets::label(ui, widgets::Txt::new(trf("Example: {}", &[&format!("{example}.mp4")]))
                .font(mono(11.0)).color(t.text_secondary));
            if (self.s.recording_prefix != "StudioRecord" || !self.s.recording_timestamp)
                && ui.link(widgets::Txt::new("Restore file naming defaults")).clicked()
            {
                self.s.recording_prefix = "StudioRecord".into();
                self.s.recording_timestamp = true;
            }
        });
    }

    fn look_card(&mut self, ui: &mut Ui, t: &Tokens) {
        preference_group(ui, |ui| {
            widgets::caption(ui, t, "Appearance");
            preference_row(ui, 42.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Panel height"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    ui.spacing_mut().slider_width = 140.0;
                    ui.spacing_mut().slider_rail_height = 5.0;
                    ui.visuals_mut().widgets.inactive.bg_fill = Color32::from_rgb(142, 142, 147);
                    ui.visuals_mut().selection.bg_fill = t.accent;
                    ui.add(egui::Slider::new(&mut self.s.panel_height, 32.0..=56.0).trailing_fill(true).integer().suffix(" pt"))
                        .accessible_name(tr("Panel height"));
                });
            });
            preference_divider(ui);
            preference_row(ui, 42.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Panel opacity"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    ui.spacing_mut().slider_width = 140.0;
                    ui.spacing_mut().slider_rail_height = 5.0;
                    ui.visuals_mut().widgets.inactive.bg_fill = Color32::from_rgb(142, 142, 147);
                    ui.visuals_mut().selection.bg_fill = t.accent;
                    ui.add(egui::Slider::new(&mut self.s.panel_opacity, 30..=100).trailing_fill(true).suffix("%"))
                        .accessible_name(tr("Panel opacity"));
                });
            });
            let selected = usize::from(self.s.mix.transition == Transition::Fade);
            if let Some(transition) = widgets::preference_segments(ui, t, "panel-transition",
                &["Cut", "Quick fade"], selected, ui.available_width())
            {
                self.s.mix.transition = if transition == 0 { Transition::Cut } else { Transition::Fade };
                self.push_mix_settings();
            }
            preference_divider(ui);
            widgets::caption(ui, t, "Panel buttons");
            for (visible, label) in self.s.panel_buttons.iter_mut().zip(PANEL_BUTTONS) {
                preference_row(ui, 32.0, |ui| {
                    widgets::label(ui, widgets::Txt::new(label));
                    ui.with_layout(widgets::end(Align::Center), |ui| widgets::switch(ui, t, visible).accessible_name(tr(label)));
                });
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
        let mut changed = false;
        let mut remove = false;
        let previous_device = self.active_device(Role::Screen).clone();
        self.selected_scene_row = self.selected_scene_row.min(self.s.scenes.len().saturating_sub(1));
        widgets::caption(ui, t, "Scenes in the panel");
        let can_remove = self.s.scenes.len() > 1;
        preference_group(ui, |ui| {
            for (index, scene) in self.s.scenes.iter_mut().enumerate() {
                let (label, icon) = scene_label(scene);
                ui.push_id(index, |ui| {
                    preference_row(ui, 40.0, |ui| {
                        let current = index == self.selected_scene_row;
                        if current {
                            ui.painter().rect_filled(ui.max_rect(), 0, Color32::from_rgba_unmultiplied(10, 132, 255, 20));
                        }
                        let (badge, number) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                        let number = number.on_hover_tr("Scene settings");
                        ui.painter().rect_filled(badge, 5, Color32::from_rgb(10, 132, 255));
                        widgets::paint_text(ui.painter(), badge.center(), Align2::CENTER_CENTER,
                            &(index + 1).to_string(), font_semibold(11.5), Color32::WHITE);
                        if number.clicked() {
                            self.selected_scene_row = index;
                        }
                        if number.double_clicked() {
                            editor = SceneEditor::Edit { index: Some(index), draft: scene.clone() };
                        }
                        let rename = ui.add(egui::TextEdit::singleline(&mut scene.name)
                            .desired_width((ui.available_width() - 320.0).clamp(75.0, 215.0))
                            .align(if i18n::rtl() { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER }));
                        if rename.changed() {
                            changed = true;
                            self.selected_scene_row = index;
                        }
                        if rename.lost_focus() && scene.name.trim().is_empty() {
                            scene.name = tr("Scene").into_owned();
                            changed = true;
                        }
                        if let Some(kind) = SceneKind::for_scene(scene) {
                            let selection = match kind {
                                SceneKind::Camera => 0,
                                SceneKind::Window => 1,
                                SceneKind::Link => 2,
                            };
                            if let Some(mode) = widgets::preference_segments(ui, t, &format!("scene-mode-{index}"),
                                &["Camera", "Window sharing", "Link"], selection, 204.0).filter(|mode| *mode != selection)
                            {
                                SceneKind::ALL[mode].apply_to(scene);
                                self.selected_scene_row = index;
                                changed = true;
                            }
                        } else if widgets::button(ui, t, Variant::Outline, Some(icon), label, None, Some(165.0), 26.0).clicked() {
                            self.selected_scene_row = index;
                            editor = SceneEditor::Edit { index: Some(index), draft: scene.clone() };
                        }
                        widgets::label(ui, widgets::Txt::new(format!("⌃⌥{}", index + 1)).font(mono(11.0)).color(t.text_secondary));
                        if ui.add_enabled_ui(can_remove, |ui| {
                            widgets::button(ui, t, Variant::Ghost, None, "×", None, Some(22.0), 22.0)
                                .on_hover_tr("Remove scene").accessible_name(tr("Remove scene"))
                        }).inner.clicked() {
                            self.selected_scene_row = index;
                            remove = true;
                        }
                    });
                    preference_divider(ui);
                });
            }
            preference_row(ui, 26.0, |ui| {
                ui.painter().rect_filled(ui.max_rect(), 0, Color32::from_rgb(247, 247, 248));
                if ui.add_enabled_ui(self.s.scenes.len() < 9, |ui| {
                    widgets::button(ui, t, Variant::Ghost, None, "+", None, Some(27.0), 24.0).on_hover_tr("Add scene").accessible_name(tr("Add scene"))
                }).inner.clicked() {
                    editor = SceneEditor::ChooseType;
                }
                remove |= ui.add_enabled_ui(self.s.scenes.len() > 1, |ui| {
                    widgets::button(ui, t, Variant::Ghost, None, "−", None, Some(27.0), 24.0).on_hover_tr("Remove selected scene").accessible_name(tr("Remove selected scene"))
                }).inner.clicked();
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    widgets::label(ui, widgets::Txt::new(trf("{} of 9", &[&self.s.scenes.len()])).font(font(11.5)).color(t.text_secondary));
                });
            });
        });
        widgets::label(ui, widgets::Txt::new("New scenes appear immediately in the control panel.")
            .font(font(11.5)).color(t.text_secondary));
        if remove {
            let index = self.selected_scene_row;
            self.s.scenes.remove(index);
            if self.s.active_scene > index {
                self.s.active_scene -= 1;
            }
            self.s.active_scene = self.s.active_scene.min(self.s.scenes.len() - 1);
            self.selected_scene_row = index.min(self.s.scenes.len() - 1);
            changed = true;
        }
        if changed {
            self.apply_scene_changes(previous_device);
        }
        widgets::caption(ui, t, "Camera");
        preference_group(ui, |ui| {
            let separate = self.s.mix.shared_overlay.is_none();
            let choice = preference_row(ui, 48.0, |ui| {
                let width = (ui.available_width() - 92.0 - ui.spacing().item_spacing.x).max(1.0);
                let (bounds, _) = ui.allocate_exact_size(vec2(width, 44.0), Sense::hover());
                let rtl = i18n::rtl();
                let x = if rtl { bounds.right() } else { bounds.left() };
                let align = if rtl { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
                widgets::paint_text(ui.painter(), pos2(x, bounds.center().y - 8.0), align,
                    &tr("Separate camera settings for each scene"), font_medium(13.0), t.text_primary);
                widgets::paint_text(ui.painter(), pos2(x, bounds.center().y + 9.0), align,
                    &tr("Position, size, mirroring and shape are saved for each scene."), font(11.5), t.text_secondary);
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    widgets::preference_segments(ui, t, "separate-scene-camera",
                        &["Yes", "No"], usize::from(!separate), 92.0)
                }).inner
            });
            if let Some(next) = choice.map(|index| index == 0).filter(|next| *next != separate) {
                if next {
                    let shared = self.s.mix.shared_overlay.take();
                    for scene in &mut self.s.scenes {
                        if scene.overlay.is_none() {
                            scene.overlay = shared;
                        }
                    }
                } else {
                    let placement = self.s.scenes.get(self.s.active_scene).and_then(|scene| scene.overlay)
                        .unwrap_or_else(|| Overlay::from_settings(&self.s.mix));
                    self.s.mix.mirror_camera = self.camera_mirrored();
                    self.s.mix.shared_overlay = Some(placement);
                }
                self.push_mix_settings();
                self.mixer.state.lock().scenes.clone_from(&self.s.scenes);
            }
        });
        if capture::screen_audio_supported() {
            ui.add_space(S8);
            widgets::caption(ui, t, "Screen audio");
            preference_group(ui, |ui| preference_row(ui, 42.0, |ui| {
                widgets::label(ui, widgets::Txt::new("Share system audio independently of window sharing"));
                ui.with_layout(widgets::end(Align::Center), |ui| {
                    let selected = usize::from(!self.s.independent_screen_audio);
                    if let Some(choice) = widgets::preference_segments(ui, t, "independent-screen-audio",
                        &["Yes", "No"], selected, 92.0) {
                        self.s.independent_screen_audio = choice == 0;
                    }
                });
            }));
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
            ui.vertical_centered(|ui| widgets::caption(ui, t, label));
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
                let mut overlay = self.s.mix.shared_overlay.or(draft.overlay).unwrap_or_else(Overlay::default_scene_placement);
                let selected = usize::from(overlay.shape == PipShape::Circle);
                if let Some(index) = widgets::segmented(ui, t, "draft-shape", &["Rounded square", "Circle"], selected, ui.available_width()) {
                    overlay.shape = if index == 0 { PipShape::Square } else { PipShape::Circle };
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
            let mut settings = self.s.mix.clone();
            settings.shared_overlay = None;
            scene_preview(ui, t, draft, &settings);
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
                if self.s.mix.shared_overlay.is_some() && matches!(saved.layout, Layout::Pip { pip: Role::Camera, .. }) {
                    self.s.mix.shared_overlay = saved.overlay;
                    self.push_mix_settings();
                }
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
        let selected = current.as_deref().and_then(|id| self.device(id));
        let label = selected.map_or_else(|| if current.is_some() { "Select a window again" } else { "Entire screen" },
            |device| device.name.as_str());
        egui::ComboBox::from_id_salt(id).selected_text(widgets::Txt::new(label).font(font(13.0)))
            .width(200.0).truncate().show_ui(ui, |ui| {
                ui.selectable_value(current, None, widgets::Txt::new("Entire screen"));
                if let Some(device) = selected.filter(|device| device.id.starts_with("system-window:")) {
                    ui.selectable_value(current, Some(device.id.clone()), widgets::Txt::new(&device.name));
                } else if windows.is_empty() {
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
        let screen_width = ctx.input(|i| i.viewport().monitor_size.map_or(940.0, |size| size.x));
        let controls_height = self.s.panel_height.clamp(32.0, 56.0);
        let width = floating_panel_width(controls_height, self.s.scenes.len(), &self.s.panel_buttons, screen_width);
        let height = controls_height + if self.scene_controls_open { 69.0 } else { 22.0 };
        let mut builder = egui::ViewportBuilder::default()
                .with_title(tr("Studio Record — Control panel"))
                .with_inner_size([width, height])
                .with_transparent(true).with_decorations(false).with_has_shadow(true)
                .with_resizable(false).with_minimize_button(false).with_maximize_button(false)
                .with_always_on_top();
        if let Some(position) = self.dock_origin {
            builder = builder.with_position(position);
        }
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("control-panel"), builder,
            |ui, _| {
                self.draw_floating_panel(ui, t, screen_width, controls_height, height);
                if ui.ctx().input(|i| i.viewport().close_requested()) {
                    self.restore_studio(ctx);
                }
            },
        );
    }

    fn draw_floating_panel(&mut self, ui: &mut Ui, t: &Tokens, screen_width: f32, controls_height: f32, height: f32) {
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::new().fill(Color32::from_rgb(248, 248, 250).gamma_multiply(self.s.panel_opacity as f32 / 100.0))
                .corner_radius(14)
                .stroke(Stroke::new(1.0, Color32::from_white_alpha(150)))
                .inner_margin(egui::Margin::symmetric(8, 7)))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let rtl = i18n::rtl();
                let panel = ui.max_rect();
                let outline = panel.expand2(vec2(9.0, 8.0));
                ui.painter().rect_stroke(outline, 14, Stroke::new(0.5, Color32::from_black_alpha(31)), StrokeKind::Inside);
                #[cfg(target_os = "macos")]
                decorate_panel(ui, &tr("Studio Record — Control panel"), self.s.panel_opacity);
                let grip_x = if rtl { panel.right() - 7.0 } else { panel.left() + 7.0 };
                let grip = Rect::from_center_size(pos2(grip_x, panel.top() + controls_height / 2.0), vec2(20.0, controls_height));
                let move_id = ui.scope_id().with("floating-move");
                let drag = ui.interact(grip.expand2(vec2(5.0, 4.0)), move_id, Sense::drag())
                    .on_hover_cursor(egui::CursorIcon::Grab).on_hover_tr("Move the control panel");
                if drag.dragged() && !(cfg!(target_os = "macos") && self.live) {
                    if let Some((origin, pointer, press)) = ui.input(|i| Some((
                        i.viewport().outer_rect?.min, i.pointer.interact_pos()?, i.pointer.press_origin()?,
                    ))) {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::OuterPosition(origin + (pointer - press)));
                    }
                }
                for x in [-2.0, 2.0] {
                    for y in [-5.0, 0.0, 5.0] {
                        ui.painter().rect_filled(Rect::from_center_size(grip.center() + vec2(x, y), vec2(2.2, 2.2)), 0, t.text_tertiary);
                    }
                }
                let mut controls = panel;
                if rtl { controls.max.x -= 24.0; } else { controls.min.x += 24.0; }
                ui.scope_builder(egui::UiBuilder::new().max_rect(controls),
                    |ui| self.panel_contents(ui, t, true, false));
                if self.scene_controls_open {
                    ui.add_space(5.0);
                    preference_divider(ui);
                    ui.add_space(8.0);
                    ui.add_enabled_ui(!self.panel_locked, |ui| self.scene_controls(ui, t));
                }
                let center = panel.center_bottom() + vec2(0.0, 3.0);
                let handle = Rect::from_center_size(center, vec2((panel.width() * 0.45).min(250.0), 14.0));
                let id = ui.scope_id().with("floating-height");
                let resize = ui.interact(handle, id, Sense::click_and_drag())
                    .on_hover_cursor(egui::CursorIcon::ResizeVertical).on_hover_tr("Change panel height");
                ui.painter().rect_filled(Rect::from_center_size(center, vec2(34.0, 4.0)), 2, Color32::from_rgb(209, 209, 212));
                #[cfg(target_os = "macos")]
                if self.live && native_panel_handles(ui, grip.expand2(vec2(5.0, 4.0)), handle, &mut self.s.panel_height) {
                    return;
                }
                if resize.clicked() {
                    self.s.panel_height = if controls_height < 46.0 { 56.0 } else { 32.0 };
                }
                if resize.drag_started() {
                    let origin = ui.input(|input| input.pointer.press_origin()).unwrap_or(center);
                    ui.data_mut(|data| data.insert_temp(id, (origin.y, self.s.panel_height)));
                }
                if let Some((origin, initial)) = ui.data(|data| data.get_temp::<(f32, f32)>(id)) {
                    if let Some(point) = ui.input(|input| input.pointer.interact_pos()) {
                        let next_height = (initial + point.y - origin).clamp(32.0, 56.0);
                        if next_height != self.s.panel_height {
                            let change = next_height - self.s.panel_height;
                            self.s.panel_height = next_height;
                            let next_width = floating_panel_width(next_height, self.s.scenes.len(), &self.s.panel_buttons, screen_width);
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(next_width, height + change)));
                        }
                    }
                    if resize.drag_stopped() {
                        ui.data_mut(|data| data.remove::<(f32, f32)>(id));
                    }
                }
            });
    }

    fn restore_studio(&mut self, ctx: &egui::Context) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            if let (Some(panel), Some(studio)) = (ctx.input(|i| i.viewport().outer_rect), self.last_studio_size) {
                let position = pos2(panel.left(), (panel.bottom() - studio.y).max(0.0));
                ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::OuterPosition(position));
            }
        }
        self.mini = false;
        self.floated_from_minimize = false;
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    }

    fn panel_contents(&mut self, ui: &mut Ui, t: &Tokens, floating: bool, show_scene_controls: bool) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let locked = self.panel_locked;
        let root = ui.ctx().clone();
        let height = if floating { self.s.panel_height.clamp(32.0, 56.0) } else { 56.0 };
        let fixed = self.s.panel_buttons.iter().enumerate().filter(|(_, on)| **on)
            .map(|(index, _)| transport_width(index, height, self.recording.is_some()) + 5.0).sum::<f32>();
        let width = ui.available_width();
        let available_for_scenes = (width - fixed - 147.0).max(30.0);
        let count = self.s.scenes.len().max(1) as f32;
        let preferred_tab = if height >= 46.0 { 60.0 } else { height - 8.0 };
        let minimum_tab = if height >= 46.0 { 44.0 } else { 22.0 };
        let tab_width = ((available_for_scenes - 4.0) / count - 2.0).floor().clamp(minimum_tab, preferred_tab);
        let tabs_width = count * (tab_width + 2.0) + 4.0;
        let scenes_width = tabs_width.min(available_for_scenes);
        ui.allocate_ui_with_layout(vec2(width, height), panel_direction(), |ui| {
            ui.set_min_size(vec2(width, height));
            ui.spacing_mut().item_spacing.x = 7.0;
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                self.transport_buttons(ui, t, 0..3, locked, height);
            });
            panel_divider(ui, t, height);
            ui.add_enabled_ui(!locked, |ui| {
                self.scene_tabs(ui, t, scenes_width, tabs_width, tab_width, height, floating);
            });
            panel_divider(ui, t, height);
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                self.transport_buttons(ui, t, 3..6, locked, height);
            });
            if self.s.panel_buttons[6..].iter().any(|on| *on) {
                panel_divider(ui, t, height);
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    self.transport_buttons(ui, t, 6..PANEL_BUTTONS.len(), locked, height);
                });
            }
            let utility_width = if floating { 94.0 } else { 100.0 };
            ui.add_space((ui.available_width() - utility_width - 7.0).max(0.0));
            ui.allocate_ui_with_layout(vec2(utility_width, height), panel_direction(), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let tooltip = if locked { "Double-click to unlock the panel" } else { "Lock" };
                let mut lock_tokens = *t;
                if locked {
                    lock_tokens.accent = Color32::from_rgb(255, 159, 10);
                    lock_tokens.accent_soft = lock_tokens.accent.gamma_multiply(0.16);
                }
                let lock = widgets::icon_button(ui, &lock_tokens, if locked { Icon::Lock } else { Icon::Unlock }, tooltip, locked);
                if (!locked && lock.clicked()) || (locked && lock.double_clicked()) {
                    self.panel_locked = !locked;
                }
                ui.add_enabled_ui(!locked, |ui| {
                    if floating {
                        if widgets::icon_button(ui, t, Icon::Window, "Open the studio window", false).clicked() {
                            self.restore_studio(&root);
                        }
                    } else {
                        if widgets::icon_button(ui, t, Icon::Settings, "Settings ⌘,", self.settings_open).clicked() {
                            self.settings_open = !self.settings_open;
                        }
                    }
                    let icon = if self.scene_controls_open { Icon::ChevronUp } else { Icon::ChevronDown };
                    if widgets::icon_button(ui, t, icon, "Scene controls", false).clicked() {
                        self.scene_controls_open = !self.scene_controls_open;
                    }
                });
            });
        });
        if show_scene_controls {
            ui.add_space(7.0);
            ui.add(egui::Separator::default().spacing(1.0));
            ui.add_space(8.0);
            ui.add_enabled_ui(!locked, |ui| self.scene_controls(ui, t));
        }
    }

    fn scene_tabs(&mut self, ui: &mut Ui, t: &Tokens, width: f32, full_width: f32, tile_width: f32, height: f32, floating: bool) {
        let ctx = ui.ctx().clone();
        let mut selected = None;
        let mut edit = None;
        let (bounds, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        ui.painter().rect_filled(bounds, 9, Color32::from_rgb(231, 231, 236));
        let inset = bounds.shrink(3.0);
        let mut strip = ui.new_child(egui::UiBuilder::new().max_rect(inset).layout(egui::Layout::top_down(Align::Min)));
        strip.shrink_clip_rect(bounds);
        let mut tabs = |ui: &mut Ui| {
            ui.allocate_ui_with_layout(vec2(full_width - 6.0, height - 6.0), panel_direction(), |ui| {
                ui.set_min_size(vec2(full_width - 6.0, height - 6.0));
                ui.spacing_mut().item_spacing.x = 2.0;
                for (index, scene) in self.s.scenes.iter().enumerate() {
                    let name = tr(&scene.name);
                    let active = index == self.s.active_scene;
                    let tile = widgets::scene_tab(ui, t, vec2(tile_width, height - 6.0), index + 1, &name, active, height < 46.0);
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
            });
        };
        if width < full_width {
            egui::ScrollArea::horizontal().max_width(inset.width()).auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .stick_to_right(i18n::rtl()).show(&mut strip, tabs);
        } else {
            tabs(&mut strip);
        }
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

    fn transport_buttons(&mut self, ui: &mut Ui, t: &Tokens, range: std::ops::Range<usize>, locked: bool, height: f32) {
        let rec = self.recording.as_ref();
        let elapsed = rec.map(|r| r.elapsed().as_secs());
        let record_label = elapsed.map(|s| format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60))
            .unwrap_or_else(|| if i18n::rtl() { "הקלט".into() } else { "Record".into() });
        let mic_level = rec.and_then(|r| r.microphone.as_ref())
            .or_else(|| self.mic_meter.as_ref().map(|(_, _, track)| track))
            .map_or(0.0, |track| track.level());
        let screen_level = rec.and_then(|r| r.screen_audio.as_ref()).map_or_else(
            || if self.s.record_screen_audio { self.screen_audio_feed.level() * self.s.screen_audio_volume as f32 / 100.0 } else { 0.0 },
            |track| track.level(),
        );
        let hold = self.mixer.hold();
        let mic = self.s.mic_muted;
        let screen = !self.s.record_screen_audio || self.s.screen_audio_muted;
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
            (Icon::Pause, "Standby", hold, false),
            (if mic { Icon::MicOff } else { Icon::Mic }, "Microphone audio", false, mic),
            (Icon::Speaker, "Screen audio", false, screen),
            (if video { Icon::Camera } else { Icon::CameraOff }, "Camera video", false, !video),
            (Icon::Back, "Back", false, false),
            (Icon::Forward, "Next", false, false),
            (Icon::Window, "Output", self.output_window, false),
        ];
        let can_slide = self.scene_link(self.s.active_scene).is_some()
            && self.link.as_ref().is_some_and(|page| !page.url.is_empty())
            || cfg!(target_os = "macos") && self.s.scenes.get(self.s.active_scene).is_some_and(|scene| scene.layout.roles().contains(&Role::Screen))
                && self.active_device(Role::Screen).as_deref().is_some_and(|id| self.is_window_source(id));
        let mut action = None;
        for index in range {
            if !self.s.panel_buttons[index] {
                continue;
            }
            let (icon, label, active, warning) = actions[index];
            let enabled = !locked && (index != 6 && index != 7 || can_slide);
            let mut colors = *t;
            if !t.dark {
                colors.bg_surface = Color32::WHITE;
                colors.text_secondary = Color32::from_rgb(58, 58, 60);
            }
            if index == 1 && active || warning {
                colors.accent = Color32::from_rgb(209, 41, 31);
                colors.accent_soft = Color32::from_rgb(255, 228, 226);
                colors.warning = colors.accent;
                colors.hover_tint = colors.accent_soft;
            } else if index == 1 {
                colors.text_primary = Color32::from_rgb(255, 59, 48);
            } else if (3..=5).contains(&index) {
                colors.text_primary = Color32::from_rgb(36, 161, 72);
            }
            let width = transport_width(index, height, elapsed.is_some());
            let level = match index {
                3 | 4 if hold || warning => Some(0.0),
                3 => Some(mic_level),
                4 => Some(screen_level),
                _ => None,
            };
            let tile = ui.add_enabled_ui(enabled, |ui| {
                widgets::tile(ui, &colors, vec2(width, height), icon, level, label, active, warning)
            }).inner;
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
        if !self.s.record_screen_audio && capture::screen_audio_supported() {
            self.s.record_screen_audio = true;
            self.s.screen_audio_muted = false;
        } else {
            self.s.screen_audio_muted = !self.s.screen_audio_muted;
        }
        self.update_call_audio();
        if let Some(track) = self.recording.as_ref().and_then(|rec| rec.screen_audio.as_ref()) {
            track.set_muted(self.s.screen_audio_muted);
        }
    }

    fn screenshot_step(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.shot else { return };
        job.frames += 1;
        ctx.request_repaint();
        if job.done.load(Ordering::SeqCst) {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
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
            if test_link {
                for (label, frame) in [
                    ("source", self.link.as_ref().and_then(|page| page.slot.get())),
                    ("program", self.mixer.program.get()),
                ] {
                    if let Some(frame) = frame {
                        let path = job.path.with_extension(format!("{label}.png"));
                        if let Err(error) = image::save_buffer(&path, &frame.data, frame.width, frame.height, image::ColorType::Rgba8) {
                            eprintln!("link quality check: {error}");
                        }
                    }
                }
            }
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
        if !cfg!(target_os = "macos") {
            v.push(("Switch light / dark".into(), None, Command::ToggleTheme));
        }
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

fn preview_badge(painter: &egui::Painter, preview: Rect, offset: f32, text: &str, icon: Option<Icon>, color: Color32, right: bool) -> f32 {
    let font = if right { font_medium(12.0) } else { mono_medium(12.0) };
    let galley = widgets::text_galley(painter, text, font, Color32::WHITE);
    let inset = if icon.is_some() { 23.0 } else { 10.0 };
    let size = galley.size() + vec2(inset + 10.0, 10.0);
    let x = if right { preview.right() - offset - size.x } else { preview.left() + offset };
    let badge = Rect::from_min_size(pos2(x, preview.top() + 11.0), size);
    let fill = if icon.is_some() { Color32::from_black_alpha(155) } else { Color32::from_rgba_unmultiplied(215, 40, 32, 216) };
    painter.rect_filled(badge, 20, fill);
    if matches!(icon, Some(Icon::Pause)) {
        icons::paint(painter, Rect::from_center_size(badge.left_center() + vec2(13.0, 0.0), vec2(10.0, 10.0)), Icon::Pause, Color32::WHITE);
    } else if icon.is_some() {
        painter.circle_filled(badge.left_center() + vec2(13.0, 0.0), 3.5, color);
    }
    painter.galley(badge.min + vec2(inset, 5.0), galley, Color32::WHITE);
    size.x
}

fn standby_text_frame(text: &str) -> crate::frame::Frame {
    use ab_glyph::{point, Font, FontRef, ScaleFont};
    let (width, height) = (960, 540);
    let mut image = vec![0; (width * height * 4) as usize];
    for pixel in image.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[21, 23, 29, 255]);
    }
    let font = FontRef::try_from_slice(include_bytes!("../assets/fonts/heebo-500.ttf")).expect("bundled font");
    let bidi = unicode_bidi::BidiInfo::new(text, None);
    let text = bidi.paragraphs.first().map_or_else(|| std::borrow::Cow::Borrowed(text), |p| bidi.reorder_line(p, p.range.clone()));
    let glyphs = text.chars().take(180).map(|c| font.glyph_id(c)).collect::<Vec<_>>();
    let scale = |size| font.as_scaled(size);
    let max_width = width as f32 * 0.85;
    let base_width = glyphs.iter().map(|id| scale(58.0).h_advance(*id)).sum::<f32>();
    let font = scale(58.0 * (max_width / base_width.max(1.0)).min(1.0));
    let mut x = (width as f32 - glyphs.iter().map(|id| font.h_advance(*id)).sum::<f32>()) / 2.0;
    let baseline = (height as f32 + font.ascent() + font.descent()) / 2.0;
    for id in glyphs {
        let glyph = id.with_scale_and_position(font.scale(), point(x, baseline));
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, coverage| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if (0..width).contains(&px) && (0..height).contains(&py) {
                    let offset = ((py * width + px) * 4) as usize;
                    for c in &mut image[offset..offset + 3] {
                        *c = (*c as f32 + (246.0 - *c as f32) * coverage) as u8;
                    }
                }
            });
        }
        x += font.h_advance(id);
    }
    crate::frame::Frame::new(width as u32, height as u32, image)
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

const SETTINGS_TABS: [(&str, Icon); 6] = [
    ("Record", Icon::RecordOutline), ("Scenes", Icon::Window), ("Standby", Icon::Pause),
    ("Shortcuts", Icon::Keyboard), ("Permissions", Icon::Shield), ("General", Icon::Settings),
];

fn panel_direction() -> egui::Layout {
    if i18n::rtl() {
        egui::Layout::right_to_left(Align::Center)
    } else {
        egui::Layout::left_to_right(Align::Center)
    }
}

fn preference_group<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new().fill(Color32::WHITE).corner_radius(10)
        .stroke(Stroke::new(1.0, Color32::from_black_alpha(15)))
        .inner_margin(egui::Margin::symmetric(12, 0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.spacing_mut().interact_size.y = 22.0;
            ui.visuals_mut().text_edit_bg_color = Some(Color32::WHITE);
            contents(ui)
        }).inner
}

fn preference_row<R>(ui: &mut Ui, height: f32, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, height), panel_direction(), |ui| {
        ui.set_min_size(vec2(width, height));
        ui.spacing_mut().item_spacing.x = 10.0;
        contents(ui)
    }).inner
}

fn preference_divider(ui: &mut Ui) {
    let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(line.x_range(), line.center().y, Stroke::new(1.0, Color32::from_black_alpha(15)));
}

#[cfg(target_os = "macos")]
fn preference_title_bar(ui: &mut Ui, title: &str) -> bool {
    egui::Panel::top("preferences-title").exact_size(30.0).resizable(false).show_separator_line(false)
        .frame(egui::Frame::new().fill(Color32::from_rgb(248, 248, 250))).show(ui, |ui| {
            let bounds = ui.max_rect();
            let colors = [Color32::from_rgb(255, 95, 87), Color32::from_rgb(220, 220, 222), Color32::from_rgb(220, 220, 222)];
            for (index, color) in colors.into_iter().enumerate() {
                ui.painter().circle_filled(pos2(bounds.left() + 18.0 + index as f32 * 20.0, bounds.center().y), 6.0, color);
            }
            widgets::paint_text(ui.painter(), bounds.center(), Align2::CENTER_CENTER, &tr(title),
                font_semibold(13.0), Color32::from_rgb(58, 58, 60));
            let drag = Rect::from_min_max(bounds.left_top() + vec2(75.0, 0.0), bounds.right_bottom());
            if ui.interact(drag, ui.scope_id().with("preferences-move"), Sense::drag()).drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            let close = Rect::from_center_size(pos2(bounds.left() + 18.0, bounds.center().y), vec2(19.0, 24.0));
            ui.interact(close, ui.scope_id().with("preferences-close"), Sense::click())
                .accessible_name(tr("Close settings")).on_hover_tr("Close settings").clicked()
        }).inner
}

fn preference_description(ui: &mut Ui, t: &Tokens, label: &str, detail: &str) {
    let rtl = i18n::rtl();
    let width = (ui.available_width() - 170.0).max(40.0);
    let (bounds, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
    let painter = ui.painter().with_clip_rect(bounds);
    let x = if rtl { bounds.right() } else { bounds.left() };
    let align = if rtl { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
    widgets::paint_text(&painter, pos2(x, bounds.center().y - 8.0), align, &tr(label), font_medium(13.0), t.text_primary);
    widgets::paint_text(&painter, pos2(x, bounds.center().y + 9.0), align, &tr(detail), font(11.5), t.text_secondary);
}

fn picker_card(ui: &Ui, rect: Rect, active: bool) -> Rect {
    let border = if active { Stroke::new(1.5, Color32::from_rgb(10, 132, 255)) }
        else { Stroke::new(1.0, Color32::from_black_alpha(22)) };
    ui.painter().rect(rect, 9, Color32::WHITE, border, StrokeKind::Inside);
    Rect::from_min_max(rect.min + vec2(7.0, 7.0), rect.max - vec2(7.0, 36.0))
}

fn picker_check(painter: &egui::Painter, thumb: Rect) {
    let center = thumb.left_top() + vec2(16.0, 16.0);
    painter.circle_filled(center, 11.0, Color32::WHITE);
    painter.circle_filled(center, 9.0, Color32::from_rgb(10, 132, 255));
    icons::paint(painter, Rect::from_center_size(center, vec2(13.0, 13.0)), Icon::Check, Color32::WHITE);
}

fn picker_caption(ui: &Ui, t: &Tokens, card: Rect, label: &str, detail: &str, icon: Icon) {
    let rtl = i18n::rtl();
    let start = if rtl { card.right() - 14.0 } else { card.left() + 14.0 };
    let sign = if rtl { -1.0 } else { 1.0 };
    let align = if rtl { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
    let p = ui.painter().with_clip_rect(card.shrink(5.0));
    icons::paint(&p, Rect::from_center_size(pos2(start, card.bottom() - 18.0), vec2(16.0, 16.0)), icon, t.text_secondary);
    widgets::paint_text(&p, pos2(start + sign * 15.0, card.bottom() - 23.0), align, &tr(label), font_semibold(12.0), t.text_primary);
    widgets::paint_text(&p, pos2(start + sign * 15.0, card.bottom() - 10.0), align, &tr(detail), font(11.0), t.text_secondary);
}

fn preference_permission(
    ui: &mut Ui, t: &Tokens, item: (Icon, Color32, &str, &str), granted: bool, action: impl FnOnce(&mut Ui),
) {
    let (icon, tint, label, detail) = item;
    preference_row(ui, 47.0, |ui| {
        let (icon_box, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
        ui.painter().rect_filled(icon_box, 6, tint);
        icons::paint(ui.painter(), icon_box.shrink(4.0), icon, Color32::WHITE);
        preference_description(ui, t, label, detail);
        ui.with_layout(widgets::end(Align::Center), |ui| {
            let (indicator, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
            if granted {
                ui.painter().circle_filled(indicator.center(), 10.0, Color32::from_rgb(52, 199, 89));
                icons::paint(ui.painter(), indicator.shrink(3.0), Icon::Check, Color32::WHITE);
            } else {
                ui.painter().circle_stroke(indicator.center(), 9.0, Stroke::new(1.5, Color32::from_rgb(209, 209, 214)));
                action(ui);
            }
        });
    });
}

fn studio_preview_rect(mut stage: Rect, panel_height: f32) -> Rect {
    stage.max.y = (stage.max.y - panel_height).max(stage.min.y);
    let width = stage.width().min(stage.height() * 16.0 / 9.0);
    Rect::from_center_size(stage.center(), vec2(width, width * 9.0 / 16.0))
}

fn link_paste_menu(field: &egui::Response) {
    field.context_menu(|ui| {
        if ui.button(tr("Paste a link")).clicked() {
            ui.close();
            field.request_focus();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
    });
}

fn floating_panel_width(height: f32, scenes: usize, buttons: &[bool; 9], available: f32) -> f32 {
    let compact = height < 46.0;
    let tab = if compact { height - 6.0 } else { 62.0 };
    let width = 594.0 + (height - 32.0).clamp(0.0, 14.0) * (288.0 / 14.0);
    let defaults = [true, true, true, true, true, true, true, true, false];
    let difference = buttons.iter().zip(defaults).enumerate().map(|(i, (&on, default))| {
        let count = (i32::from(on) - i32::from(default)) as f32;
        count * (transport_width(i, height, true) + 5.0)
    }).sum::<f32>();
    (width + (scenes as f32 - 3.0) * tab + difference).min(available.min(940.0)).max(480.0)
}

fn panel_divider(ui: &mut Ui, t: &Tokens, height: f32) {
    let (rule, _) = ui.allocate_exact_size(vec2(1.0, height - 12.0), Sense::hover());
    ui.painter().vline(rule.center().x, rule.y_range(), Stroke::new(1.0, t.border_subtle));
}

fn panel_field(ui: &mut Ui, t: &Tokens, width: f32, label: &str, icon: Icon, active: bool, white: bool) -> egui::Response {
    let (bounds, response) = ui.allocate_exact_size(vec2(width, 30.0), if active { Sense::click() } else { Sense::hover() });
    let painter = ui.painter();
    let enabled = active && ui.is_enabled();
    let fill = if white {
        if response.hovered() { Color32::from_rgb(252, 252, 254) } else { Color32::WHITE }
    } else if enabled { Color32::from_rgb(233, 233, 237) } else { Color32::from_rgb(242, 242, 244) };
    painter.add(egui::epaint::Shadow { offset: [0, 1], blur: 2, spread: 0, color: Color32::from_black_alpha(12) }
        .as_shape(bounds, 7));
    painter.rect(bounds, 7, fill, Stroke::new(1.0, Color32::from_black_alpha(if enabled { 23 } else { 9 })), StrokeKind::Inside);
    let rtl = i18n::rtl();
    let direction = if rtl { -1.0 } else { 1.0 };
    let start = if rtl { bounds.right() } else { bounds.left() };
    let end = if rtl { bounds.left() } else { bounds.right() };
    let color = if enabled { t.text_primary } else { Color32::from_rgb(180, 180, 184) };
    let mid = bounds.center().y;
    icons::paint(painter, Rect::from_center_size(pos2(start + direction * 15.0, mid), vec2(15.0, 15.0)),
        icon, if enabled { t.text_secondary } else { color });
    if active {
        icons::paint(painter, Rect::from_center_size(pos2(end - direction * 13.0, mid), vec2(13.0, 13.0)),
            Icon::ChevronDown, t.text_secondary);
    }
    let mut text = bounds.shrink2(vec2(24.0, 1.0));
    if rtl { text.max.x -= 2.0; } else { text.min.x += 2.0; }
    let x = if rtl { text.right() } else { text.left() };
    let align = if rtl { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER };
    let caption = tr(label);
    let galley = widgets::single_line_galley(painter, &caption, font_semibold(12.0), color, text.width());
    painter.with_clip_rect(text).galley(align.anchor_size(pos2(x, mid), galley.size()).min, galley, color);
    response.accessible_name(caption).on_hover_tr(label)
}

#[cfg(target_os = "macos")]
fn studio_title_bar(ui: &mut Ui, t: &Tokens, title: &str) -> bool {
    let mut minimize = ui.input(|input| input.modifiers.command && input.key_pressed(egui::Key::M));
    egui::Panel::top("studio-title").exact_size(40.0).resizable(false).show_separator_line(false)
        .frame(egui::Frame::new().fill(Color32::from_rgb(247, 247, 249)))
        .show(ui, |ui| {
            let bounds = ui.max_rect();
            let painter = ui.painter();
            painter.hline(bounds.x_range(), bounds.bottom() - 0.5, Stroke::new(1.0, t.border_subtle));
            let color = Color32::from_rgb(74, 74, 77);
            let brand = widgets::text_galley(painter, "Studio Record — ", font_semibold(13.0), color);
            let scene = widgets::text_galley(painter, title, font_semibold(13.0), color);
            let total = vec2(brand.size().x + scene.size().x, brand.size().y.max(scene.size().y));
            let start = bounds.center() - total / 2.0;
            painter.galley(start, brand.clone(), color);
            painter.galley(start + vec2(brand.size().x, 0.0), scene, color);

            let drag_area = Rect::from_min_max(bounds.left_top() + vec2(77.0, 0.0), bounds.right_bottom());
            let drag = ui.interact(drag_area, ui.scope_id().with("title-drag"), Sense::click_and_drag());
            let maximized = ui.input(|input| input.viewport().maximized.unwrap_or(false));
            if drag.drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
            let buttons = [
                ("Close window", Color32::from_rgb(255, 95, 87)),
                ("Minimize to the control panel", Color32::from_rgb(254, 188, 46)),
                ("Full screen", Color32::from_rgb(40, 200, 64)),
            ];
            for (index, (label, color)) in buttons.into_iter().enumerate() {
                let center = pos2(bounds.left() + 20.0 + index as f32 * 20.0, bounds.center().y);
                let hit = Rect::from_center_size(center, vec2(19.0, 24.0));
                let button = ui.interact(hit, ui.scope_id().with(("title-button", index)), Sense::click())
                    .accessible_name(tr(label)).on_hover_tr(label);
                painter.circle_filled(center, 6.0, color);
                if index == 1 && button.hovered() {
                    painter.line_segment([center - vec2(3.0, 0.0), center + vec2(3.0, 0.0)],
                        Stroke::new(1.4, Color32::from_rgb(126, 78, 12)));
                }
                if button.clicked() {
                    match index {
                        0 => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                        1 => minimize = true,
                        _ => {
                            let fullscreen = ui.input(|input| input.viewport().fullscreen.unwrap_or(false));
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                        }
                    }
                }
            }
        });
    minimize
}

#[cfg(target_os = "macos")]
mod panel_mouse {
    use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
    use objc2_app_kit::{NSEvent, NSView};
    use std::cell::Cell;

    pub(super) struct Gesture {
        resize: bool,
        height: Cell<f32>,
        press: Cell<(f64, f32)>,
        dragged: Cell<bool>,
        pending: Cell<Option<f32>>,
        ctx: egui::Context,
    }

    define_class!(
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[name = "StudioRecordPanelHandle"]
        #[ivars = Gesture]
        pub(super) struct Handle;

        impl Handle {
            #[unsafe(method(acceptsFirstMouse:))]
            fn first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }

            #[unsafe(method(mouseDown:))]
            fn down(&self, event: &NSEvent) {
                let state = self.ivars();
                if state.resize {
                    state.press.set((NSEvent::mouseLocation().y, state.height.get()));
                    state.dragged.set(false);
                } else if let Some(window) = self.window() {
                    window.performWindowDragWithEvent(event);
                }
            }

            #[unsafe(method(mouseDragged:))]
            fn moved(&self, _event: &NSEvent) {
                let state = self.ivars();
                if !state.resize { return; }
                let (y, initial) = state.press.get();
                let delta = (y - NSEvent::mouseLocation().y) as f32;
                if delta.abs() >= 2.0 || state.dragged.get() {
                    state.dragged.set(true);
                    state.pending.set(Some((initial + delta).round().clamp(32.0, 56.0)));
                    state.ctx.request_repaint();
                }
            }

            #[unsafe(method(mouseUp:))]
            fn up(&self, _event: &NSEvent) {
                let state = self.ivars();
                if state.resize && !state.dragged.get() {
                    state.pending.set(Some(if state.press.get().1 < 46.0 { 56.0 } else { 32.0 }));
                    state.ctx.request_repaint();
                }
            }
        }
    );

    pub(super) fn install(ui: &egui::Ui, grip: egui::Rect, bottom: egui::Rect, height: &mut f32) -> bool {
        use objc2_app_kit::NSApplication;
        use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};
        let Some(marker) = MainThreadMarker::new() else { return false };
        let title = super::tr("Studio Record — Control panel");
        let Some(window) = NSApplication::sharedApplication(marker).windows().iter()
            .find(|w| w.title().to_string() == title.as_ref()) else { return false };
        let Some(view) = window.contentView() else { return false };
        let scale = f64::from(ui.ctx().pixels_per_point()) / window.backingScaleFactor();
        for (resize, area) in [(false, grip), (true, bottom)] {
            let y = if view.isFlipped() { f64::from(area.top()) * scale }
                else { view.bounds().size.height - f64::from(area.bottom()) * scale };
            let frame = NSRect::new(NSPoint::new(f64::from(area.left()) * scale, y),
                NSSize::new(f64::from(area.width()) * scale, f64::from(area.height()) * scale));
            let handle = view.subviews().iter().filter_map(|v| v.downcast::<Handle>().ok())
                .find(|h| h.ivars().resize == resize).unwrap_or_else(|| {
                    let obj = Handle::alloc(marker).set_ivars(Gesture { resize, height: Cell::new(*height),
                        press: Cell::new((0.0, *height)), dragged: Cell::new(false), pending: Cell::new(None),
                        ctx: ui.ctx().clone() });
                    let handle: objc2::rc::Retained<Handle> = unsafe { msg_send![super(obj), initWithFrame: frame] };
                    view.addSubview(&handle);
                    handle
                });
            if let Some(next) = handle.ivars().pending.take() { *height = next; ui.ctx().request_repaint(); }
            handle.ivars().height.set(*height);
            if handle.frame() != frame { handle.setFrame(frame); }
        }
        true
    }
}

#[cfg(target_os = "macos")]
use panel_mouse::install as native_panel_handles;

/// Put the native material behind the GL view so it never intercepts panel input.
#[cfg(target_os = "macos")]
fn decorate_panel(ui: &Ui, title: &str, opacity: u8) {
    use objc2::{msg_send, MainThreadOnly};
    use objc2_app_kit::{NSApplication, NSAutoresizingMaskOptions, NSVisualEffectBlendingMode,
        NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode};
    let Some(marker) = objc2_foundation::MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(marker);
    let Some(window) = app.windows().iter().find(|w| w.title().to_string() == title) else { return };
    let id = egui::Id::unique("panel-material");
    let state = (window.windowNumber(), ui.max_rect().size(), opacity);
    if ui.data(|d| d.get_temp::<(isize, egui::Vec2, u8)>(id)) == Some(state) { return; }
    let Some(view) = window.contentView() else { return };
    let Some(parent) = (unsafe { view.superview() }) else { return };
    let effect = parent.subviews().iter().find_map(|v| v.downcast::<NSVisualEffectView>().ok())
        .unwrap_or_else(|| {
            let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(marker), view.frame());
            effect.setMaterial(NSVisualEffectMaterial::Popover);
            effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            effect.setState(NSVisualEffectState::Active);
            effect.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            parent.addSubview_positioned_relativeTo(&effect, NSWindowOrderingMode::Below, Some(&view));
            effect
        });
    effect.setFrame(view.frame());
    effect.setAlphaValue(f64::from(opacity) / 100.0);
    parent.setWantsLayer(true);
    unsafe {
        let layer: *mut objc2::runtime::AnyObject = msg_send![&*parent, layer];
        if let Some(layer) = layer.as_ref() {
            let _: () = msg_send![layer, setCornerRadius: 14.0_f64];
            let _: () = msg_send![layer, setMasksToBounds: true];
        }
    }
    window.setHasShadow(true);
    window.invalidateShadow();
    ui.data_mut(|d| d.insert_temp(id, state));
}

#[cfg(target_os = "macos")]
fn picker_cursor_position(title: &str) -> Option<egui::Pos2> {
    use objc2_app_kit::NSApplication;
    use objc2_foundation::MainThreadMarker;

    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    let window = app.windows().iter().find(|window| window.title().to_string() == title)?;
    let view = window.contentView()?;
    let point = view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
    let bounds = view.bounds();
    let x = point.x - bounds.origin.x;
    let y = point.y - bounds.origin.y;
    Some(pos2(x as f32, if view.isFlipped() { y } else { bounds.size.height - y } as f32))
}

fn transport_width(index: usize, height: f32, recording: bool) -> f32 {
    if height < 46.0 {
        return height + match index {
            3 => 12.0,
            4 => 14.0,
            _ => 0.0,
        };
    }
    if index == 1 && recording {
        return 68.0;
    }
    [54.0, 54.0, 54.0, 80.0, 64.0, 72.0, 42.0, 42.0, 46.0][index]
}

const PANEL_BUTTONS: [&str; 9] = ["Go live", "Record", "Pause", "Mic", "Screen audio", "Video", "Back", "Next", "Output"];

#[cfg(target_os = "macos")]
fn local_media_url(path: &std::path::Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf" | "mp4" | "mov" | "m4v" | "webm") {
        return None;
    }
    let path = objc2_foundation::NSString::from_str(path.to_str()?);
    let url = objc2_foundation::NSURL::fileURLWithPath(&path);
    url.absoluteString().map(|address| address.to_string())
}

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
    fn standby_card_and_camera_layer_are_independent_of_camera_capture() {
        let card = standby_text_frame("תכף מתחילים");
        assert_eq!((card.width, card.height), (960, 540));
        assert!(card.data.chunks_exact(4).any(|p| p[0] >= 200));
        let mut scene = SceneKind::Window.draft();
        scene.layout = Layout::Pip { main: Role::Screen, pip: Role::Camera };
        scene.overlay_hidden = true;
        assert_eq!(scene.output_layout(), Layout::Full(Role::Screen));
        scene.shared_file = Some("file:///sample.pdf".into());
        assert_eq!(scene.output_layout(), Layout::Full(Role::Link));
        scene.overlay_hidden = false;
        assert_eq!(scene.output_layout(), Layout::Pip { main: Role::Link, pip: Role::Camera });
    }

    #[test]
    fn panel_order_and_clicks_match_the_design_twice() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused.png")));
        let tokens = Tokens::light();
        i18n::set(Lang::En);
        let frame = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(920.0, 180.0))),
            ..Default::default()
        };
        let draw = |input, app: &mut StudioApp| ctx.run_ui(input, |ui| app.panel_contents(ui, &tokens, false, true));
        for _ in 0..2 {
            app.s.mic_muted = false;
            app.s.screen_audio_muted = true;
            app.s.camera_on = true;
            app.mixer.set_hold(false);
            let output = draw(frame(), &mut app);
            let position = |caption: &str| output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(label) if label.galley.text() == caption => Some(label.pos + label.galley.size() / 2.0),
                _ => None
            }).unwrap_or_else(|| panic!("missing control: {caption}"));
            let ordered = ["Go live", "Record", "Standby", "Microphone audio", "Screen audio", "Camera video", "Back", "Next"]
                .map(position);
            assert!(ordered.windows(2).all(|pair| pair[0].x < pair[1].x), "{ordered:?}");
            assert!(ordered.iter().all(|pos| pos.x < 920.0 && (pos.y - ordered[0].y).abs() < 1.0), "{ordered:?}");
            for point in [ordered[2], ordered[3], ordered[4], ordered[5]] {
                for pressed in [true, false] {
                    let mut input = frame();
                    input.events.extend([egui::Event::PointerMoved(point), egui::Event::PointerButton {
                        pos: point, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                    }]);
                    draw(input, &mut app).drop_without_applying_deltas();
                }
            }
            assert!(app.mixer.hold());
            assert!(app.s.mic_muted);
            assert!(!app.s.screen_audio_muted);
            assert!(!app.s.camera_on);
        }
        app.mixer.stop();
    }

    #[test]
    fn docked_hebrew_panel_keeps_controls_inside_the_window() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused.png")));
        let tokens = Tokens::light();
        ctx.global_style_mut(|style| style.animation_time = 0.0);
        i18n::set(Lang::He);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(880.0, 560.0));
        let frame = || egui::RawInput { screen_rect: Some(screen), ..Default::default() };
        let draw = |input, app: &mut StudioApp| ctx.run_ui(input, |ui| { app.docked_panel(ui, &tokens); });
        let mut fourth = app.s.scenes[0].clone();
        fourth.name = "Demo".to_owned();
        app.s.scenes.push(fourth);
        for index in 0..app.s.scenes.len() {
            app.switch_scene(index);
            for open in [false, true] {
                app.scene_controls_open = open;
                let output = draw(frame(), &mut app);
                let position = |caption| {
                    let painter = ctx.layer_painter(egui::LayerId::background());
                    let text = widgets::text_galley(&painter, &tr(caption), font(10.5), Color32::WHITE);
                    output.shapes.iter().find_map(|entry| match &entry.shape {
                        egui::Shape::Text(label) if label.galley.text() == text.text() => {
                            let bounds = Rect::from_min_size(label.pos, label.galley.size());
                            assert!(screen.contains_rect(bounds) && entry.clip_rect.contains_rect(bounds),
                                "{caption} is clipped: {bounds:?} vs {:?}", entry.clip_rect);
                            Some(bounds.center())
                        }
                        _ => None,
                    }).unwrap_or_else(|| panic!("missing control: {caption}"))
                };
                let buttons = ["Go live", "הקלט", "Standby", "Microphone audio", "Screen audio", "Camera video", "Back", "Next"]
                    .map(position);
                assert!(buttons.windows(2).all(|pair| pair[0].x > pair[1].x), "{buttons:?}");
                assert!(buttons.iter().all(|point| (point.y - buttons[0].y).abs() < 1.0), "{buttons:?}");
                let fourth = position("Demo");
                assert!(fourth.x < buttons[2].x && fourth.x > buttons[3].x, "{fourth:?}");
                if open {
                    let microphone = position("Default microphone");
                    assert!(microphone.x < buttons[7].x && microphone.y > buttons[0].y, "{microphone:?}");
                }
            }
        }
        i18n::set(Lang::En);
        app.mixer.stop();
    }

    #[test]
    fn dragging_the_panel_handle_collapses_and_expands_the_controls() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused.png")));
        app.scene_controls_open = false;
        app.s.panel_height = 56.0;
        for (start, end) in [(56.0, 32.0), (32.0, 56.0)] {
            let width = floating_panel_width(start, 3, &app.s.panel_buttons, 1440.0);
            let from = pos2(width / 2.0, start + 17.0);
            let to = from + vec2(0.0, end - start);
            let button = |pos, pressed| egui::Event::PointerButton {
                pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
            };
            for events in [vec![], vec![egui::Event::PointerMoved(from), button(from, true)],
                vec![egui::Event::PointerMoved(to)], vec![button(to, false)]]
            {
                let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(width, start + 22.0));
                let _ = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
                    app.draw_floating_panel(ui, &Tokens::light(), 1440.0, start, start + 22.0);
                });
            }
            assert_eq!(app.s.panel_height, end);
        }
        app.mixer.stop();
    }

    #[test]
    fn floating_panel_matches_the_reference_width_in_both_modes() {
        let buttons = [true, true, true, true, true, true, true, true, false];
        assert_eq!(floating_panel_width(32.0, 3, &buttons, 1440.0), 594.0);
        assert_eq!(floating_panel_width(56.0, 3, &buttons, 1440.0), 882.0);
        assert_eq!(transport_width(3, 32.0, false), 44.0);
        assert_eq!(transport_width(4, 32.0, false), 46.0);
        assert!(floating_panel_width(38.0, 5, &buttons, 700.0) <= 700.0);
    }

    #[test]
    fn collapsing_scene_controls_keeps_preview_position_and_size() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused.png")));
        let tokens = Tokens::light();
        let mut draw = |time, open| {
            app.scene_controls_open = open;
            let input = egui::RawInput { time: Some(time), screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(940.0, 692.0))), ..Default::default() };
            let mut result = (0.0, Rect::ZERO);
            ctx.run_ui(input, |ui| {
                let rect = app.docked_panel(ui, &tokens);
                result = (ui.available_height(), rect);
            }).drop_without_applying_deltas();
            result
        };
        let start = draw(1.0, true);
        draw(1.016, false);
        let middle = draw(1.085, false);
        let end = draw(1.3, false);
        assert!(start.0 < middle.0 && middle.0 < end.0);
        assert_eq!(start.1, middle.1);
        assert_eq!(start.1, end.1);
        app.mixer.stop();
    }

    #[test]
    fn disabling_video_hides_only_the_overlay_in_shared_scenes() {
        let cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused.png")));
        for (index, source) in [Role::Camera, Role::Screen, Role::Link].into_iter().enumerate() {
            app.switch_scene(index);
            let enabled_layout = app.preview_layout();
            let geometry = |app: &StudioApp| app.s.scenes[index].overlay.map(|o| (o.x, o.y, o.width, o.shape));
            let placement = geometry(&app);
            app.toggle_camera();
            assert_eq!(app.preview_layout(), Layout::Full(source));
            assert_eq!(geometry(&app), placement);
            app.toggle_camera();
            assert_eq!(app.preview_layout(), enabled_layout);
        }
        app.mixer.stop();
    }

    #[test]
    fn saved_scene_appears_in_the_same_panel_for_all_three_layouts() {
        fn text_center(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Pos2> {
            shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(label) if label.galley.text() == text => Some(label.pos + label.galley.size() / 2.0),
                _ => None,
            })
        }

        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused-panel-screenshot.png")));
        let tokens = Tokens::light();
        app.open_scene_editor(0);
        let mut draft = SceneKind::Camera.draft();
        draft.name = "Teaching".into();
        app.scene_editor = SceneEditor::Edit { index: None, draft };
        let raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let form = |ui: &mut Ui, app: &mut StudioApp| {
            ui.set_width(520.0);
            app.scene_settings(ui, &tokens);
        };
        let frame = ctx.run_ui(raw(), |ui| form(ui, &mut app));
        let save = text_center(&frame.shapes, "Create scene").expect("creation button is visible");
        for pressed in [true, false] {
            let mut input = raw();
            input.events.extend([egui::Event::PointerMoved(save), egui::Event::PointerButton {
                pos: save, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
            ctx.run_ui(input, |ui| form(ui, &mut app)).drop_without_applying_deltas();
        }
        assert_eq!(app.s.scenes.len(), 4);
        for index in 0..3 {
            app.switch_scene(index);
            let panel = ctx.run_ui(raw(), |ui| app.panel_contents(ui, &tokens, false, true));
            assert!(text_center(&panel.shapes, "Teaching").is_some(), "new scene is visible from scene {index}");
            assert!(text_center(&panel.shapes, "4").is_some());
        }

        app.restore_studio(&ctx);
        app.s.panel_height = 40.0;
        let compact = ctx.run_ui(raw(), |ui| app.panel_contents(ui, &tokens, true, true));
        assert!(text_center(&compact.shapes, "Teaching").is_none());
        assert!(text_center(&compact.shapes, "4").is_some());
        app.mixer.stop();
    }

    #[test]
    fn scene_editor_keeps_drafts_separate_and_builds_the_three_scene_types() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = StudioApp::new(&cc, Some(PathBuf::from("unused-test-screenshot.png")));
        let tokens = Tokens::light();
        let count = app.s.scenes.len();
        let initial = app.s.scenes[0].name.clone();

        app.open_scene_editor(0);
        assert_eq!(app.settings_tab, 1);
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
