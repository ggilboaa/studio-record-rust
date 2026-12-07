//! The program mixer: turns the current scene plus the newest frame from
//! every source into one picture, at a steady frame rate, and hands that
//! picture to the preview, the recorder and the virtual camera.

use crate::frame::{Frame, FrameRef, FrameSlot};
use crossbeam_channel::Sender;
use fast_image_resize::{images::Image, images::ImageRef, FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    Camera,
    Screen,
    Tablet,
    /// A web page (slides) from the Link bar.
    Link,
}

impl Role {
    /// Roles backed by a capture device (Link is fed by the web page).
    pub const DEVICES: [Role; 3] = [Role::Camera, Role::Screen, Role::Tablet];
    pub fn label(self) -> &'static str {
        match self {
            Role::Camera => "Camera",
            Role::Screen => "Screen or window",
            Role::Tablet => "iPad",
            Role::Link => "Link",
        }
    }
    pub fn short(self) -> &'static str {
        match self {
            Role::Camera => "Camera",
            Role::Screen => "Screen",
            Role::Tablet => "iPad",
            Role::Link => "Link",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Layout {
    Full(Role),
    /// `main` fills the frame, `pip` floats in a corner.
    Pip { main: Role, pip: Role },
    /// `left` takes the larger share, `right` sits beside it.
    Split { left: Role, right: Role },
}

impl Layout {
    pub fn roles(&self) -> Vec<Role> {
        match *self {
            Layout::Full(r) => vec![r],
            Layout::Pip { main, pip } => vec![main, pip],
            Layout::Split { left, right } => vec![left, right],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scene {
    pub name: String,
    pub layout: Layout,
    #[serde(default)]
    pub overlay: Option<Overlay>,
    #[serde(default)]
    pub window: Option<WindowSource>,
    #[serde(default)]
    pub link_url: Option<String>,
    #[serde(default)]
    pub overlay_hidden: bool,
    #[serde(default)]
    pub shared_file: Option<String>,
    #[serde(default)]
    pub mirror_camera: Option<bool>,
}

impl Scene {
    pub fn output_layout(&self) -> Layout {
        match self.layout {
            Layout::Pip { mut main, pip: Role::Camera } => {
                if main == Role::Screen && self.shared_file.is_some() {
                    main = Role::Link;
                }
                if self.overlay_hidden { Layout::Full(main) } else { Layout::Pip { main, pip: Role::Camera } }
            }
            Layout::Full(Role::Screen) if self.shared_file.is_some() => Layout::Full(Role::Link),
            layout => layout,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Overlay {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub shape: PipShape,
}

impl Overlay {
    pub fn default_scene_placement() -> Self {
        Self { x: 0.029, y: 0.94, width: 0.1645, shape: PipShape::Circle }
    }

    pub fn from_settings(settings: &MixSettings) -> Self {
        let width = settings.pip_size.fraction()
            * if settings.pip_shape == PipShape::Circle { 0.75 } else { 1.0 };
        let height = match settings.pip_shape {
            PipShape::Rounded => width,
            PipShape::Square | PipShape::Circle => width * 16.0 / 9.0,
        };
        let x = 0.022 / (1.0 - width);
        let y = (0.022 * 16.0 / 9.0) / (1.0 - height);
        let (x, y) = match settings.pip_corner {
            Corner::TopLeft => (x, y),
            Corner::TopRight => (1.0 - x, y),
            Corner::BottomLeft => (x, 1.0 - y),
            Corner::BottomRight => (1.0 - x, 1.0 - y),
        };
        Self { x, y, width, shape: settings.pip_shape }
    }

    fn rect(self, w: i32, h: i32) -> Rect {
        let width = ((w as f32 * self.width.clamp(0.05, 1.0)) as i32).clamp(1, w);
        let (width, height) = match self.shape {
            PipShape::Rounded => (width, (width * 9 / 16).clamp(1, h)),
            PipShape::Square | PipShape::Circle => (width.min(h), width.min(h)),
        };
        Rect {
            x: (self.x.clamp(0.0, 1.0) * (w - width) as f32).round() as i32,
            y: (self.y.clamp(0.0, 1.0) * (h - height) as f32).round() as i32,
            w: width,
            h: height,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSource {
    #[serde(default)]
    pub stopped: bool,
    pub device: Option<String>,
}

pub const SCENE_SET: u32 = 2;

pub fn default_scenes() -> Vec<Scene> {
    [
        ("Camera", Layout::Full(Role::Camera)),
        ("Window sharing", Layout::Pip { main: Role::Screen, pip: Role::Camera }),
        ("Link", Layout::Pip { main: Role::Link, pip: Role::Camera }),
    ].into_iter().map(|(name, layout)| Scene {
        name: name.into(),
        layout,
        overlay: matches!(layout, Layout::Pip { .. }).then(Overlay::default_scene_placement),
        window: None,
        link_url: None,
        overlay_hidden: false,
        shared_file: None,
        mirror_camera: None,
    }).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PipSize {
    Small,
    Medium,
    Large,
}

impl PipSize {
    fn fraction(self) -> f32 {
        match self {
            PipSize::Small => 0.20,
            PipSize::Medium => 0.27,
            PipSize::Large => 0.36,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PipShape {
    Rounded,
    Square,
    Circle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputSize {
    P720,
    P1080,
    P2160,
}

impl OutputSize {
    pub fn dims(self) -> (u32, u32) {
        match self {
            OutputSize::P720 => (1280, 720),
            OutputSize::P1080 => (1920, 1080),
            OutputSize::P2160 => (3840, 2160),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            OutputSize::P720 => "720p",
            OutputSize::P1080 => "1080p",
            OutputSize::P2160 => "4K",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transition {
    Cut,
    Fade,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MixSettings {
    pub size: OutputSize,
    pub fps: u32,
    pub pip_corner: Corner,
    pub pip_size: PipSize,
    pub pip_shape: PipShape,
    pub mirror_camera: bool,
    pub shared_overlay: Option<Overlay>,
    pub transition: Transition,
}

impl Default for MixSettings {
    fn default() -> Self {
        MixSettings {
            size: OutputSize::P1080,
            fps: 30,
            pip_corner: Corner::BottomRight,
            pip_size: PipSize::Medium,
            pip_shape: PipShape::Rounded,
            mirror_camera: false,
            shared_overlay: None,
            transition: Transition::Fade,
        }
    }
}

pub const FADE: Duration = Duration::from_millis(200);

pub struct MixerState {
    pub settings: MixSettings,
    pub scenes: Vec<Scene>,
    pub active: usize,
    pub from: Option<(usize, Instant)>,
    pub sources: HashMap<Role, FrameSlot>,
    /// Pause: outputs show a still of the last picture with a pause mark.
    pub hold: bool,
    pub standby: Option<FrameRef>,
    slide_fade: Option<SlideFade>,
}

struct SlideFade {
    before: FrameRef,
    requested: Instant,
    started: Option<Instant>,
}

impl SlideFade {
    fn progress(&mut self, current: &Frame, now: Instant) -> Option<f32> {
        if self.before.width != current.width || self.before.height != current.height {
            return None;
        }
        if self.started.is_none() {
            if now.duration_since(self.requested) >= Duration::from_secs(1) {
                return None;
            }
            // Ignore page chrome at the bottom and small changes such as hover.
            let w = current.width as usize;
            let h = current.height as usize;
            let changed = (1..16).flat_map(|y| (1..16).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let i = ((y * h / 18) * w + x * w / 16) * 4;
                    (0..3).any(|c| self.before.data[i + c].abs_diff(current.data[i + c]) > 12)
                })
                .take(3).count() >= 3;
            if changed {
                self.started = Some(now);
            }
        }
        let progress = self.started.map_or(0.0, |start| now.duration_since(start).as_secs_f32() / FADE.as_secs_f32());
        (progress < 1.0).then_some(progress)
    }
}

#[derive(Clone, Copy, Default)]
pub struct MixStats {
    pub fps: f32,
    pub render_ms: f32,
}

#[derive(Clone)]
pub struct Mixer {
    pub state: Arc<Mutex<MixerState>>,
    pub program: FrameSlot,
    pub outputs: Arc<Mutex<Vec<(u64, Sender<FrameRef>)>>>,
    pub stats: Arc<Mutex<MixStats>>,
    /// The paused still, while Pause is on (the preview shows it).
    pub hold_frame: FrameSlot,
    stop: Arc<AtomicBool>,
}

impl Mixer {
    pub fn start(settings: MixSettings, scenes: Vec<Scene>, active: usize) -> Mixer {
        let active = active.min(scenes.len().saturating_sub(1));
        let m = Mixer {
            state: Arc::new(Mutex::new(MixerState { settings, scenes, active, from: None, sources: HashMap::new(), hold: false, standby: None, slide_fade: None })),
            program: FrameSlot::default(),
            outputs: Arc::new(Mutex::new(Vec::new())),
            stats: Arc::new(Mutex::new(MixStats::default())),
            hold_frame: FrameSlot::default(),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let m2 = m.clone();
        let _ = std::thread::Builder::new().name("mixer".into()).spawn(move || m2.run());
        m
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn fade_next_slide(&self) {
        let mut state = self.state.lock();
        state.slide_fade = state.sources.get(&Role::Link).and_then(FrameSlot::get).map(|before| SlideFade {
            before,
            requested: Instant::now(),
            started: None,
        });
    }

    pub fn switch_to(&self, idx: usize) {
        let mut s = self.state.lock();
        if idx >= s.scenes.len() || idx == s.active {
            return;
        }
        s.from = match s.settings.transition {
            Transition::Fade => Some((s.active, Instant::now())),
            Transition::Cut => None,
        };
        s.active = idx;
    }

    pub fn set_hold(&self, on: bool) {
        self.state.lock().hold = on;
    }

    pub fn hold(&self) -> bool {
        self.state.lock().hold
    }

    pub fn active(&self) -> usize {
        self.state.lock().active
    }

    pub fn set_source(&self, role: Role, slot: Option<FrameSlot>) {
        let mut s = self.state.lock();
        if role == Role::Link {
            s.slide_fade = None;
        }
        match slot {
            Some(sl) => {
                s.sources.insert(role, sl);
            }
            None => {
                s.sources.remove(&role);
            }
        }
    }

    pub fn add_output(&self, id: u64, tx: Sender<FrameRef>) {
        let mut o = self.outputs.lock();
        o.retain(|(i, _)| *i != id);
        o.push((id, tx));
    }

    pub fn remove_output(&self, id: u64) {
        self.outputs.lock().retain(|(i, _)| *i != id);
    }

    fn run(&self) {
        let mut painter = Painter::default();
        let mut pool: Vec<FrameRef> = Vec::new();
        let mut from_pool: Vec<FrameRef> = Vec::new();
        let mut next = Instant::now();
        let mut ticks: std::collections::VecDeque<Instant> = Default::default();
        let mut held: Option<FrameRef> = None;

        while !self.stop.load(Ordering::SeqCst) {
            let (settings, layout, from_layout, t, slots, hold, standby) = {
                let mut s = self.state.lock();
                let mut t = 1.0f32;
                let mut from_layout = None;
                if let Some((fi, started)) = s.from {
                    let e = started.elapsed();
                    if e >= FADE {
                        s.from = None;
                    } else {
                        t = e.as_secs_f32() / FADE.as_secs_f32();
                        from_layout = s.scenes.get(fi).map(|sc| (sc.output_layout(), sc.overlay, sc.mirror_camera));
                    }
                }
                let layout = s.scenes.get(s.active).map(|sc| (sc.output_layout(), sc.overlay, sc.mirror_camera)).unwrap_or((Layout::Full(Role::Camera), None, None));
                (s.settings.clone(), layout, from_layout, t, s.sources.clone(), s.hold, s.standby.clone())
            };
            let period = Duration::from_secs_f64(1.0 / settings.fps.clamp(5, 60) as f64);
            let started = Instant::now();
            let (w, h) = settings.size.dims();

            let mut frames: HashMap<Role, FrameRef> =
                slots.iter().filter_map(|(r, sl)| sl.get().map(|f| (*r, f))).collect();

            let slide = {
                let mut state = self.state.lock();
                let slide = state.slide_fade.as_mut().and_then(|fade| {
                    let current = frames.get(&Role::Link)?;
                    if hold || from_layout.is_some() || !layout.0.roles().contains(&Role::Link) {
                        return None;
                    }
                    fade.progress(current, started).map(|t| (fade.before.clone(), t))
                });
                if slide.is_none() {
                    state.slide_fade = None;
                }
                slide
            };

            let mut out = take_buffer(&mut pool, w, h);
            if hold {
                // Freeze on the last live picture, dimmed, with a pause mark.
                if held.as_ref().is_none_or(|f| f.width != w || f.height != h) {
                    held = self.program.get().filter(|f| f.width == w && f.height == h);
                }
                let buf = Arc::get_mut(&mut out).expect("unique");
                if let Some(card) = standby {
                    buf.data.fill(0);
                    for pixel in buf.data.chunks_exact_mut(4) {
                        pixel[3] = 255;
                    }
                    painter.draw(&mut buf.data, w, h, &card, Rect { x: 0, y: 0, w: w as i32, h: h as i32 },
                        Fit::Contain, false, Mask::None, Role::Link);
                } else {
                    match &held {
                        Some(src) => buf.data.copy_from_slice(&src.data),
                        None => buf.data.fill(0),
                    }
                    paint_hold(&mut buf.data, w, h);
                }
                buf.restamp();
                for (_, tx) in self.outputs.lock().iter() {
                    let _ = tx.try_send(out.clone());
                }
                self.hold_frame.put_ref(out.clone());
                pool.push(out);
                next += period;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
                continue;
            }
            held = None;
            self.hold_frame.clear();
            {
                let buf = Arc::get_mut(&mut out).expect("unique");
                painter.paint(layout, &frames, &settings, &mut buf.data, w, h);
                if let Some(fl) = from_layout {
                    let mut prev = take_buffer(&mut from_pool, w, h);
                    let pb = Arc::get_mut(&mut prev).expect("unique");
                    painter.paint(fl, &frames, &settings, &mut pb.data, w, h);
                    let eased = ease_out(t);
                    blend(&mut buf.data, &pb.data, eased);
                    from_pool.push(prev);
                } else if let Some((before, progress)) = slide.filter(|(before, _)| {
                    frames.get(&Role::Link).is_some_and(|current| !Arc::ptr_eq(before, current))
                }) {
                    let mut prev = take_buffer(&mut from_pool, w, h);
                    let pb = Arc::get_mut(&mut prev).expect("unique");
                    let current = frames.insert(Role::Link, before);
                    painter.paint(layout, &frames, &settings, &mut pb.data, w, h);
                    if let Some(current) = current {
                        frames.insert(Role::Link, current);
                    }
                    blend(&mut buf.data, &pb.data, ease_out(progress));
                    from_pool.push(prev);
                }
                buf.restamp();
            }

            self.program.put_ref(out.clone());
            for (_, tx) in self.outputs.lock().iter() {
                let _ = tx.try_send(out.clone());
            }
            pool.push(out);

            let now = Instant::now();
            ticks.push_back(now);
            while ticks.front().is_some_and(|f| now.duration_since(*f) > Duration::from_secs(1)) {
                ticks.pop_front();
            }
            {
                let mut st = self.stats.lock();
                st.fps = ticks.len() as f32;
                st.render_ms = st.render_ms * 0.9 + started.elapsed().as_secs_f32() * 1000.0 * 0.1;
            }

            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else if now - next > period * 4 {
                next = now; // fell far behind (e.g. laptop slept): don't sprint to catch up
            }
        }
    }
}

/// Dims the picture and draws two rounded pause bars in the middle.
fn paint_hold(buf: &mut [u8], w: u32, h: u32) {
    for px in buf.chunks_exact_mut(4) {
        px[0] = (px[0] as u16 * 38 / 100) as u8;
        px[1] = (px[1] as u16 * 38 / 100) as u8;
        px[2] = (px[2] as u16 * 38 / 100) as u8;
    }
    let (w, h) = (w as f32, h as f32);
    let bh = h * 0.16;
    let bw = bh * 0.28;
    let gap = bw * 0.9;
    let cx = w / 2.0;
    let cy = h / 2.0;
    let r = bw / 2.0;
    for (x0, _) in [(cx - gap / 2.0 - bw, 0), (cx + gap / 2.0, 0)] {
        let (ys, ye) = ((cy - bh / 2.0) as i32, (cy + bh / 2.0) as i32);
        for y in ys..ye {
            for x in (x0 as i32)..((x0 + bw) as i32 + 1) {
                if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                    continue;
                }
                let lx = x as f32 + 0.5 - x0;
                let ly = y as f32 + 0.5 - (cy - bh / 2.0);
                let ccx = lx.clamp(r, bw - r);
                let ccy = ly.clamp(r, bh - r);
                let d = ((lx - ccx).powi(2) + (ly - ccy).powi(2)).sqrt();
                let a = (r - d + 0.5).clamp(0.0, 1.0) * 0.92;
                if a <= 0.0 {
                    continue;
                }
                let i = ((y as u32 * w as u32 + x as u32) * 4) as usize;
                for c in 0..3 {
                    buf[i + c] = (buf[i + c] as f32 * (1.0 - a) + 240.0 * a) as u8;
                }
            }
        }
    }
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Reuse a frame buffer nobody else is holding, or make a new one.
fn take_buffer(pool: &mut Vec<FrameRef>, w: u32, h: u32) -> FrameRef {
    if let Some(i) = pool.iter().position(|f| Arc::strong_count(f) == 1 && f.width == w && f.height == h) {
        return pool.swap_remove(i);
    }
    pool.retain(|f| Arc::strong_count(f) > 1 || (f.width == w && f.height == h));
    if pool.len() > 8 {
        pool.remove(0);
    }
    Arc::new(Frame::new(w, h, vec![0u8; (w * h * 4) as usize]))
}

impl Frame {
    pub fn restamp(&mut self) {
        let fresh = Frame::new(1, 1, vec![0; 4]);
        self.seq = fresh.seq;
        self.captured = fresh.captured;
    }
}

/// `dst = dst * t + src * (1 - t)`
fn blend(dst: &mut [u8], src: &[u8], t: f32) {
    let a = (t * 256.0) as u32;
    let b = 256 - a;
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        *d = ((*d as u32 * a + *s as u32 * b) >> 8) as u8;
    }
}

// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Clone, Copy, PartialEq)]
enum Fit {
    Contain,
    Cover,
}

#[derive(Clone, Copy)]
enum Mask {
    None,
    Rounded(f32),
    Circle,
}

pub const BACKGROUND: [u8; 3] = [16, 16, 18];

#[derive(Default)]
struct Painter {
    resizer: Resizer,
    scratch: Vec<u8>,
}

impl Painter {
    fn paint(&mut self, (layout, overlay, mirror): (Layout, Option<Overlay>, Option<bool>), frames: &HashMap<Role, FrameRef>, s: &MixSettings, out: &mut [u8], w: u32, h: u32) {
        for px in out.chunks_exact_mut(4) {
            px[0] = BACKGROUND[0];
            px[1] = BACKGROUND[1];
            px[2] = BACKGROUND[2];
            px[3] = 255;
        }
        let (wi, hi) = (w as i32, h as i32);
        let fit_for = |r: Role| if r == Role::Camera { Fit::Cover } else { Fit::Contain };
        let _ = Role::Link;
        let mirror = if s.shared_overlay.is_some() { s.mirror_camera } else { mirror.unwrap_or(s.mirror_camera) };
        let mirror_for = |r: Role| r == Role::Camera && mirror;
        match layout {
            Layout::Full(r) => {
                if let Some(f) = frames.get(&r) {
                    self.draw(out, w, h, f, Rect { x: 0, y: 0, w: wi, h: hi }, fit_for(r), mirror_for(r), Mask::None, r);
                }
            }
            Layout::Pip { main, pip } => {
                let main_frame = frames.get(&main);
                if let Some(f) = main_frame {
                    self.draw(out, w, h, f, Rect { x: 0, y: 0, w: wi, h: hi }, fit_for(main), mirror_for(main), Mask::None, main);
                }
                if let Some(f) = frames.get(&pip) {
                    let overlay = s.shared_overlay.or(overlay).unwrap_or_else(|| Overlay::from_settings(s));
                    let r = overlay.rect(wi, hi);
                    let mask = match overlay.shape {
                        PipShape::Rounded => Mask::Rounded(r.h as f32 * 0.09),
                        PipShape::Square => Mask::Rounded(r.h as f32 * 0.107),
                        PipShape::Circle => Mask::Circle,
                    };
                    shadow(out, w, h, r, mask);
                    overlay_outline(out, w, h, r, mask);
                    self.draw(out, w, h, f, r, Fit::Cover, mirror_for(pip), mask, pip);
                }
            }
            Layout::Split { left, right } => {
                let pad = (wi as f32 * 0.025) as i32;
                let lw = ((wi - pad * 3) as f32 * 0.64) as i32;
                let rw = wi - pad * 3 - lw;
                let lr = Rect { x: pad, y: pad, w: lw, h: hi - pad * 2 };
                if let Some(f) = frames.get(&left) {
                    let fit = fit_for(left);
                    let r = if fit == Fit::Contain { contain_rect(f, lr) } else { lr };
                    shadow(out, w, h, r, Mask::Rounded(pad as f32 * 0.6));
                    self.draw(out, w, h, f, r, fit, mirror_for(left), Mask::Rounded(pad as f32 * 0.6), left);
                }
                if let Some(f) = frames.get(&right) {
                    // A portrait-ish card for the face, vertically centred.
                    let rh = ((rw as f32) * 1.25).min((hi - pad * 2) as f32) as i32;
                    let rr = Rect { x: pad * 2 + lw, y: (hi - rh) / 2, w: rw, h: rh };
                    shadow(out, w, h, rr, Mask::Rounded(pad as f32 * 0.6));
                    self.draw(out, w, h, f, rr, fit_for(right), mirror_for(right), Mask::Rounded(pad as f32 * 0.6), right);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, out: &mut [u8], ow: u32, oh: u32, f: &Frame, rect: Rect, fit: Fit, mirror: bool, mask: Mask, role: Role) {
        if f.width == 0 || f.height == 0 || rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let (sw, sh) = (f.width as f64, f.height as f64);
        let (rw, rh) = (rect.w as f64, rect.h as f64);
        // Work out the destination box and the source crop.
        let (dst, crop) = match fit {
            Fit::Contain => {
                let sc = (rw / sw).min(rh / sh);
                let dw = (sw * sc).round().max(1.0) as i32;
                let dh = (sh * sc).round().max(1.0) as i32;
                (Rect { x: rect.x + (rect.w - dw) / 2, y: rect.y + (rect.h - dh) / 2, w: dw, h: dh }, (0.0, 0.0, sw, sh))
            }
            Fit::Cover => {
                let sc = (rw / sw).max(rh / sh);
                let cw = rw / sc;
                let ch = rh / sc;
                (rect, ((sw - cw) / 2.0, (sh - ch) / 2.0, cw, ch))
            }
        };
        let (dw, dh) = (dst.w as u32, dst.h as u32);
        let need = (dw * dh * 4) as usize;

        let pixels: &[u8] = if dw == f.width && dh == f.height {
            &f.data
        } else {
            self.scratch.resize(need, 0);
            let Ok(src) = ImageRef::new(f.width, f.height, &f.data, PixelType::U8x4) else { return };
            let Ok(mut dimg) = Image::from_slice_u8(dw, dh, &mut self.scratch, PixelType::U8x4) else { return };
            let filter = if role == Role::Link { FilterType::Lanczos3 } else { FilterType::Bilinear };
            let opts = ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(filter))
                .use_alpha(false)
                .crop(crop.0, crop.1, crop.2, crop.3);
            if self.resizer.resize(&src, &mut dimg, &opts).is_err() {
                return;
            }
            &self.scratch
        };

        let (ow, oh) = (ow as i32, oh as i32);
        for y in 0..dst.h {
            let oy = dst.y + y;
            if oy < 0 || oy >= oh {
                continue;
            }
            let x0 = dst.x.max(0);
            let x1 = (dst.x + dst.w).min(ow);
            if x1 <= x0 {
                continue;
            }
            let row = &pixels[(y * dst.w * 4) as usize..((y + 1) * dst.w * 4) as usize];
            let orow = &mut out[((oy * ow + x0) * 4) as usize..((oy * ow + x1) * 4) as usize];
            match mask {
                Mask::None if !mirror => {
                    let sx = (x0 - dst.x) as usize * 4;
                    orow.copy_from_slice(&row[sx..sx + orow.len()]);
                }
                _ => {
                    for x in x0..x1 {
                        let lx = x - dst.x;
                        let cov = coverage(mask, lx as f32 + 0.5, y as f32 + 0.5, dst.w as f32, dst.h as f32);
                        if cov <= 0.0 {
                            continue;
                        }
                        let sx = if mirror { dst.w - 1 - lx } else { lx } as usize * 4;
                        let o = ((x - x0) * 4) as usize;
                        if cov >= 1.0 {
                            orow[o..o + 3].copy_from_slice(&row[sx..sx + 3]);
                        } else {
                            for c in 0..3 {
                                orow[o + c] = (orow[o + c] as f32 * (1.0 - cov) + row[sx + c] as f32 * cov) as u8;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn contain_rect(f: &Frame, r: Rect) -> Rect {
    let sc = (r.w as f32 / f.width as f32).min(r.h as f32 / f.height as f32);
    let dw = (f.width as f32 * sc) as i32;
    let dh = (f.height as f32 * sc) as i32;
    Rect { x: r.x + (r.w - dw) / 2, y: r.y + (r.h - dh) / 2, w: dw, h: dh }
}

/// Anti-aliased coverage (0..1) of a pixel centre inside the mask shape.
fn coverage(mask: Mask, x: f32, y: f32, w: f32, h: f32) -> f32 {
    match mask {
        Mask::None => 1.0,
        Mask::Circle => {
            let r = w.min(h) / 2.0;
            let d = ((x - w / 2.0).powi(2) + (y - h / 2.0).powi(2)).sqrt();
            (r - d + 0.5).clamp(0.0, 1.0)
        }
        Mask::Rounded(r) => {
            let cx = x.clamp(r, w - r);
            let cy = y.clamp(r, h - r);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            (r - d + 0.5).clamp(0.0, 1.0)
        }
    }
}

fn overlay_outline(out: &mut [u8], width: u32, height: u32, overlay: Rect, mask: Mask) {
    let scale = (width as f32 * 3.0 / 912.0).max(1.0);
    let margin = scale.ceil() as i32;
    let width = width as i32;
    let outer_mask = match mask {
        Mask::Rounded(radius) => Mask::Rounded(radius + scale),
        other => other,
    };
    for y in (overlay.y - margin).max(0)..(overlay.y + overlay.h + margin).min(height as i32) {
        for x in (overlay.x - margin).max(0)..(overlay.x + overlay.w + margin).min(width) {
            let (lx, ly) = ((x - overlay.x) as f32 + 0.5, (y - overlay.y) as f32 + 0.5);
            let (w, h) = (overlay.w as f32, overlay.h as f32);
            if coverage(mask, lx, ly, w, h) >= 1.0 {
                continue;
            }
            let alpha = 0.92 * coverage(outer_mask, lx + scale, ly + scale, w + 2.0 * scale, h + 2.0 * scale);
            let start = ((y * width + x) * 4) as usize;
            for channel in &mut out[start..start + 3] {
                *channel = (*channel as f32 * (1.0 - alpha) + 255.0 * alpha).round() as u8;
            }
        }
    }
}

/// A soft, low shadow under floating cards so they read against any screen.
fn shadow(out: &mut [u8], ow: u32, oh: u32, r: Rect, mask: Mask) {
    let spread = (r.w.min(r.h) as f32 * 0.08).max(6.0);
    let (ow, oh) = (ow as i32, oh as i32);
    let s = spread as i32;
    let dy = (spread * 0.35) as i32;
    for y in (r.y - s + dy).max(0)..(r.y + r.h + s + dy).min(oh) {
        for x in (r.x - s).max(0)..(r.x + r.w + s).min(ow) {
            let lx = (x - r.x) as f32 + 0.5;
            let ly = (y - r.y - dy) as f32 + 0.5;
            // distance outside the shape
            let d = match mask {
                Mask::Circle => {
                    let rad = r.w.min(r.h) as f32 / 2.0;
                    (((lx - r.w as f32 / 2.0).powi(2) + (ly - r.h as f32 / 2.0).powi(2)).sqrt() - rad).max(0.0)
                }
                Mask::Rounded(rad) => {
                    let cx = lx.clamp(rad, r.w as f32 - rad);
                    let cy = ly.clamp(rad, r.h as f32 - rad);
                    (((lx - cx).powi(2) + (ly - cy).powi(2)).sqrt() - rad).max(0.0)
                }
                Mask::None => 0.0,
            };
            let a = (1.0 - d / spread).clamp(0.0, 1.0);
            let a = a * a * 0.45;
            if a <= 0.0 {
                continue;
            }
            let i = ((y * ow + x) * 4) as usize;
            for c in 0..3 {
                out[i + c] = (out[i + c] as f32 * (1.0 - a)) as u8;
            }
        }
    }
}

/// Where each source lands in a layout, as fractions of the output
/// (x, y, w, h) for the source indicators in the preview.
pub fn layout_boxes(layout: Layout, overlay: Option<Overlay>, s: &MixSettings) -> Vec<(Role, [f32; 4], bool)> {
    let (w, h) = (1600.0f32, 900.0f32);
    let n = |x: f32, y: f32, bw: f32, bh: f32| [x / w, y / h, bw / w, bh / h];
    match layout {
        Layout::Full(r) => vec![(r, [0.0, 0.0, 1.0, 1.0], false)],
        Layout::Pip { main, pip } => {
            let overlay = s.shared_overlay.or(overlay).unwrap_or_else(|| Overlay::from_settings(s));
            let r = overlay.rect(w as i32, h as i32);
            vec![
                (main, [0.0, 0.0, 1.0, 1.0], false),
                (pip, n(r.x as f32, r.y as f32, r.w as f32, r.h as f32), overlay.shape == PipShape::Circle),
            ]
        }
        Layout::Split { left, right } => {
            let pad = w * 0.025;
            let lw = (w - pad * 3.0) * 0.64;
            let rw = w - pad * 3.0 - lw;
            let rh = (rw * 1.25).min(h - pad * 2.0);
            vec![
                (left, n(pad, pad, lw, h - pad * 2.0), false),
                (right, n(pad * 2.0 + lw, (h - rh) / 2.0, rw, rh), false),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slide_fade_waits_for_new_content_and_finishes_at_full_opacity() {
        let before = Arc::new(Frame::new(32, 32, vec![0; 32 * 32 * 4]));
        let after = Frame::new(32, 32, vec![255; 32 * 32 * 4]);
        let requested = Instant::now();
        let mut fade = SlideFade { before: before.clone(), requested, started: None };
        let first_new_frame = requested + Duration::from_millis(90);
        assert_eq!(fade.progress(&before, requested), Some(0.0));
        assert!(fade.started.is_none());
        assert_eq!(fade.progress(&after, first_new_frame), Some(0.0));
        let halfway = fade.progress(&after, first_new_frame + FADE / 2).unwrap();
        assert!((halfway - 0.5).abs() < 0.001);
        let mut pixel = [255; 4];
        blend(&mut pixel, &[0; 4], halfway);
        assert_eq!(pixel, [127; 4]);
        assert_eq!(fade.progress(&after, first_new_frame + FADE), None);
    }

    #[test]
    fn each_scene_uses_its_own_camera_geometry() {
        let layout = Layout::Pip { main: Role::Link, pip: Role::Camera };
        let settings = MixSettings::default();
        let center = Overlay { x: 0.5, y: 0.5, width: 0.4, shape: PipShape::Circle };
        let corner = Overlay { x: 1.0, y: 1.0, width: 0.2, shape: PipShape::Rounded };

        let (_, first, circle) = layout_boxes(layout, Some(center), &settings)[1];
        let (_, second, rounded) = layout_boxes(layout, Some(corner), &settings)[1];
        assert!(circle);
        assert!(!rounded);
        assert!((first[0] + first[2] / 2.0 - 0.5).abs() < 0.001);
        assert!((first[1] + first[3] / 2.0 - 0.5).abs() < 0.001);
        assert!((second[0] + second[2] - 1.0).abs() < 0.001);
        assert!((second[1] + second[3] - 1.0).abs() < 0.001);
        assert!(second[2] < first[2]);
    }
}
