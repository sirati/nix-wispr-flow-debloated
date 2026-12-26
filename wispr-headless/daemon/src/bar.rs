//! What Wispr's flow bar shows, independent of how it is drawn. This follows
//! the indicator state machine of Wispr's status page (renderer/status):
//!
//! - `status:dictationStatus` "initializing" shows the push-to-talk pill with
//!   still, dim bars; "listening" makes it push-to-talk (or keeps hands-free);
//!   "stopping", "processing" and "retrying" show the processing spinner;
//!   "idle" and "dismissed" go back to rest; "error" flashes a red outline for
//!   500 ms.
//! - `status:popo` makes the dictation hands-free: a wider pill with a cancel
//!   button (sends `status:cancelClicked`) and an accept button
//!   (`status:stopClicked`) on either side of the waveform.
//! - The bars only move after `status:micActive` true (or
//!   `status:micSilence` false) while push-to-talk or hands-free; otherwise
//!   they are 2x2 dots. See wave.rs for the movement.
//! - `status:commandModeStatus` turns outline and bars orange.
//! - Simple notifications (Wispr's "condensed" layout, such as "Transcript
//!   cancelled" with Undo) replace the bar: a title, up to two buttons and a
//!   progress bar. As on Wispr's page, the timer runs here (paused while the
//!   pointer is on it), and a clicked button shows a check for 600 ms.
//!
//! Anything else the page shows (polish results, instruct mode, reminders,
//! other notifications) loads Wispr's own page instead; the shim decides that.
//!
//! The output is a list of shapes and texts in Wispr's CSS pixels relative to
//! the pill's top left corner, y down; pill_x11.rs (Linux) and pill_mac.rs
//! (macOS) draw them. The pill is Wispr's black unless --bar-color says
//! otherwise (a red one makes it clear on screen whether Rust or Wispr's page
//! draws it); while a dictation goes to the local model it has a colour of
//! its own, green unless --local-bar-color says otherwise.

use std::time::{Duration, Instant};

use crate::wave;

/// Gap between the bottom of the pill and the bottom of the screen.
pub const BOTTOM_MARGIN: f64 = 10.0;
pub const FRAME: Duration = Duration::from_millis(16);
/// The largest thing drawn (a notification), for a fixed-size window.
#[cfg(target_os = "linux")]
pub const WINDOW_SIZE: (f64, f64) = (NOTICE_MAX_WIDTH, NOTICE_HEIGHT);
const HANDS_FREE: (f64, f64) = (102.5, 30.0);

/// Pill fill: Wispr's black, opaque while dictating, 50 % at rest.
pub const WISPR_FILL: [u8; 3] = [0x00, 0x00, 0x00];
/// While a dictation goes to the local model.
pub const LOCAL_FILL: [u8; 3] = [0x15, 0x80, 0x3d];
const REST_OUTLINE: [u8; 4] = [0xaa, 0xaa, 0xaa, 0xc0];
const OUTLINE: [u8; 4] = [0x30, 0x30, 0x2f, 0xff];
const COMMAND: [u8; 3] = [0xff, 0xa9, 0x46];
const ERROR_OUTLINE: [u8; 4] = [0xee, 0x6a, 0x6a, 0xff];
const CANCEL_BG: [u8; 4] = [0x4d, 0x4a, 0x42, 0xff];
const CANCEL_FG: [u8; 4] = [0xfc, 0xfc, 0xfb, 0xff];
const ACCEPT_BG: [u8; 4] = [0xfc, 0xfc, 0xfb, 0xff];
const ACCEPT_FG: [u8; 4] = [0x1a, 0x1a, 0x1a, 0xff];
const SPINNER: [u8; 3] = [0xa3, 0x94, 0xc7];
const ERROR_TIME: Duration = Duration::from_millis(500);

/// Waveform box: 10 bars of 2 px with 2 px gaps, 4 px padding each side.
const WAVE_BOX: f64 = 46.0;
const WAVE_PAD: f64 = 4.0;
const BAR_GAP: f64 = 2.0;
const BUTTON: f64 = 18.0;
const GAP: f64 = 4.0;
const SPINNER_BOX: f64 = 16.0;
const SPINNER_GAP: f64 = 6.0;

/// Notification ("condensed"): padding 8x16, Figtree 15/20 px, buttons with
/// 6x10 padding and radius 8, a 3 px progress bar along the bottom.
const NOTICE_HEIGHT: f64 = 48.0;
const NOTICE_MAX_WIDTH: f64 = 440.0;
const NOTICE_PAD: f64 = 16.0;
const NOTICE_RADIUS: f64 = 24.0;
const NOTICE_GAP: f64 = 16.0;
const NOTICE_BUTTON_PAD: f64 = 10.0;
const NOTICE_BUTTON_GAP: f64 = 8.0;
const TEXT_SIZE: f64 = 15.0;
const TEXT_LINE: f64 = 20.0;
const TEXT: [u8; 4] = [0xfc, 0xfc, 0xfb, 0xff];
const BUTTON_FILL: [u8; 4] = [0xff, 0xff, 0xff, 0x14];
const BUTTON_HOVER: [u8; 4] = [0xff, 0xff, 0xff, 0x1f];
const TRACK: [u8; 4] = [0x9d, 0x9c, 0x98, 0x66];
const PROGRESS: [u8; 4] = [0xff, 0xff, 0xeb, 0xff];
const ACTION_SHOWN: Duration = Duration::from_millis(600);

/// What the bar shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Hidden,
    Resting,
    /// Push-to-talk pill before the recording runs.
    Initializing,
    PushToTalk,
    HandsFree,
    Processing,
    Error,
    Notice,
}

impl Mode {
    /// Pill size, CSS pixels (Wispr's horizontal layout); a notification's
    /// depends on its text.
    fn size(self) -> (f64, f64) {
        match self {
            Mode::Hidden | Mode::Resting => (40.0, 8.0),
            Mode::Initializing | Mode::PushToTalk => (73.0, 30.0),
            Mode::HandsFree => HANDS_FREE,
            Mode::Processing => (98.0, 30.0),
            Mode::Error => (91.0, 30.0),
            Mode::Notice => (NOTICE_MAX_WIDTH, NOTICE_HEIGHT),
        }
    }
}

/// Something the bar reports to the shim.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BarEvent {
    LocalAlternative(u64),
    /// "start", "stop" or "cancel".
    Click(&'static str),
    /// A notification button, by index.
    NoticeAction(usize),
    /// The notification closed: "timeout" or "action".
    NoticeClosed(&'static str),
}

/// The page's indicator state (only what we draw).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Indicator {
    Rest,
    Initializing,
    PushToTalk,
    HandsFree,
    Processing,
    Error(Instant),
}

/// Centre x of the hands-free cancel and accept buttons.
fn buttons() -> (f64, f64) {
    let content = BUTTON + GAP + WAVE_BOX + GAP + BUTTON;
    let left = (HANDS_FREE.0 - content) / 2.0;
    (left + BUTTON / 2.0, left + content - BUTTON / 2.0)
}

/// What a click at `x` (CSS pixels in the pill) means in a dictation mode.
fn click_action(mode: Mode, x: f64) -> Option<&'static str> {
    match mode {
        Mode::Resting => Some("start"),
        Mode::PushToTalk => Some("stop"),
        Mode::HandsFree => {
            let (cancel, accept) = buttons();
            if x <= cancel + BUTTON / 2.0 + GAP / 2.0 {
                Some("cancel")
            } else if x >= accept - BUTTON / 2.0 - GAP / 2.0 {
                Some("stop")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Wispr's audio level is 0..1; tolerate dB just in case.
pub fn normalize_level(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else if v < 0.0 {
        ((v + 60.0) / 60.0).clamp(0.0, 1.0)
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// Turns a dictation's volumes (dB) into 0..1 levels the way Wispr does
/// for its own: against the quietest volume heard so far (but no lower than
/// -60 dB), with the 20 dB above it filling the bar. A fixed -60..0 dB scale
/// leaves speech at about half height.
pub struct LevelScale {
    floor: f64,
}

impl LevelScale {
    pub fn new() -> LevelScale {
        LevelScale { floor: 0.0 }
    }

    pub fn level(&mut self, db: f64) -> f64 {
        if !db.is_finite() {
            return 0.0;
        }
        if db < self.floor {
            self.floor = db.max(-60.0);
        }
        ((db - self.floor) / 20.0).clamp(0.0, 1.0)
    }
}

/// Unclipped dynamic audio meter for DDP `VisualizationFrame.level`.
///
/// Tracks an ambient noise floor (-55 dB initial, down to -60 dB, rising slowly
/// up to -42 dB in noisy rooms) and an adaptive speech ceiling (-15 dB initial,
/// rising immediately to peaks up to 0 dBFS and decaying slowly back to -15 dB)
/// with headroom toward 0 dBFS and a minimum 38 dB dynamic span. A soft noise
/// gate near the floor keeps ambient noise calm near 0 while conversational
/// speech modulates smoothly across ~0.20..0.95 without saturating flat at 1.0.
pub struct VizLevelScale {
    floor: f64,
    ceiling: f64,
}

impl Default for VizLevelScale {
    fn default() -> VizLevelScale {
        VizLevelScale::new()
    }
}

impl VizLevelScale {
    const INIT_FLOOR: f64 = -55.0;
    const MIN_FLOOR: f64 = -60.0;
    const MAX_FLOOR: f64 = -42.0;
    const INIT_CEILING: f64 = -15.0;
    const MAX_CEILING: f64 = 0.0;
    const MIN_SPAN: f64 = 38.0;
    const HEADROOM_FRACTION: f64 = 0.25;
    const NOISE_GATE: f64 = 0.08;
    const GATE_OUTPUT: f64 = 0.04;

    pub fn new() -> VizLevelScale {
        VizLevelScale {
            floor: Self::INIT_FLOOR,
            ceiling: Self::INIT_CEILING,
        }
    }

    pub fn level(&mut self, db: f64) -> f64 {
        if !db.is_finite() || db <= -100.0 {
            return 0.0;
        }
        if db < self.floor {
            let target = db.max(Self::MIN_FLOOR);
            self.floor =
                (self.floor * 0.85 + target * 0.15).clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
        } else if db <= Self::MAX_FLOOR {
            let target = db.min(Self::MAX_FLOOR);
            self.floor =
                (self.floor * 0.992 + target * 0.008).clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
        }

        if db > self.ceiling {
            self.ceiling = db.min(Self::MAX_CEILING);
        } else {
            self.ceiling =
                (self.ceiling * 0.995 + Self::INIT_CEILING * 0.005).max(Self::INIT_CEILING);
        }

        let effective_ceiling = self.ceiling * (1.0 - Self::HEADROOM_FRACTION);
        let span = (effective_ceiling - self.floor).max(Self::MIN_SPAN);
        let raw = ((db - self.floor) / span).clamp(0.0, 1.0);
        if raw < Self::NOISE_GATE {
            let t = raw / Self::NOISE_GATE;
            Self::GATE_OUTPUT * t * t
        } else {
            let u = (raw - Self::NOISE_GATE) / (1.0 - Self::NOISE_GATE);
            (Self::GATE_OUTPUT + (1.0 - Self::GATE_OUTPUT) * u.powf(1.05)).clamp(0.0, 1.0)
        }
    }
}

/// Alpha of spinner bar `i` (0..8) at `t` seconds: each fades from .88 to .15
/// over 1.1 s, bar i starting (7 - i) x 0.1375 s into the loop.
pub fn spinner_alpha(t: f64, i: usize) -> f64 {
    let p = (t + (7 - i) as f64 * 0.1375) / 1.1;
    0.88 - 0.73 * (p - p.floor())
}

/// Commands for the bar.
pub enum PillCommand {
    Processing(Vec<Processing>),
    Destination(Option<std::sync::Arc<crate::icon::Icon>>),
    Status(String),
    Popo,
    Level(f64),
    /// `status:micActive`.
    Mic(bool),
    /// `status:micSilence`.
    Silence(bool),
    CommandMode(bool),
    /// `status:setIndicatorState`.
    Indicator(String),
    /// Wispr's own status page is up and draws the bar itself.
    Enabled(bool),
    /// Whether Wispr shows its resting bar (its hideFlowBarPermanently and
    /// snooze preferences).
    RestingBar(bool),
    LocalAvailable(bool),
    MicNotice(String),
    /// Show a notification: title, button labels, timeout, and whether it
    /// is a local dictation's (drawn in its fill).
    Notify {
        title: String,
        actions: Vec<String>,
        timeout: Duration,
        local: bool,
    },
    /// Main closed the notification.
    NotifyClear,
    /// Pill fills: for Wispr (also at rest and for notifications) and for
    /// dictations to the local model.
    Fills {
        wispr: [u8; 3],
        local: [u8; 3],
    },
    /// This dictation goes to the local model: its fill until the bar rests.
    Local,
}

#[derive(Clone)]
pub enum RetryStatus {
    Waiting {
        attempt: u32,
        at: Instant,
    },
    Running {
        attempt: u32,
    },
    Finished {
        attempt: u32,
    },
    /// Wispr never started it; only the local model can still take it.
    Unanswered,
}

impl RetryStatus {
    fn label(&self, now: Instant) -> String {
        match self {
            Self::Unanswered => "No reply".into(),
            Self::Waiting { attempt, at } => {
                let seconds = at
                    .saturating_duration_since(now)
                    .as_millis()
                    .div_ceil(1000)
                    .min(30);
                format!("{} · {seconds}s", retry_count(*attempt))
            }
            Self::Running { attempt } | Self::Finished { attempt } => retry_count(*attempt),
        }
    }
}

fn retry_count(attempt: u32) -> String {
    if attempt > 99 {
        "99+".into()
    } else {
        attempt.to_string()
    }
}

#[derive(Clone)]
pub struct Processing {
    pub id: u64,
    pub local: bool,
    pub retry: bool,
    pub queued: bool,
    pub retry_status: Option<RetryStatus>,
    pub icon: Option<std::sync::Arc<crate::icon::Icon>>,
}

pub struct PlacedIcon {
    pub icon: std::sync::Arc<crate::icon::Icon>,
    pub x: f64,
    pub y: f64,
}

/// A rectangle with rounded corners, rotated about its centre; CSS pixels,
/// y down, angle in radians clockwise.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shape {
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
    pub angle: f64,
    pub radius: f64,
    pub fill: [u8; 4],
    /// Outline colour and width, drawn inside the shape.
    pub border: Option<([u8; 4], f64)>,
}

impl Shape {
    fn rect(x: f64, y: f64, w: f64, h: f64, radius: f64, fill: [u8; 4]) -> Shape {
        Shape {
            cx: x + w / 2.0,
            cy: y + h / 2.0,
            w,
            h,
            angle: 0.0,
            radius,
            fill,
            border: None,
        }
    }

    /// A stroke from `a` to `b` with round ends.
    fn line(a: (f64, f64), b: (f64, f64), width: f64, fill: [u8; 4]) -> Shape {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        Shape {
            cx: (a.0 + b.0) / 2.0,
            cy: (a.1 + b.1) / 2.0,
            w: (dx * dx + dy * dy).sqrt() + width,
            h: width,
            angle: dy.atan2(dx),
            radius: width / 2.0,
            fill,
            border: None,
        }
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        (x - self.cx).abs() <= self.w / 2.0 && (y - self.cy).abs() <= self.h / 2.0
    }
}

/// One line of text: its line box starts at (`x`, `top`). `bg` is the colour
/// under it, for drawing code that cannot blend.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub x: f64,
    pub top: f64,
    pub line: f64,
    pub size: f64,
    /// Semibold (Wispr's 550) rather than regular.
    pub bold: bool,
    pub color: [u8; 4],
    pub bg: [u8; 4],
    pub text: String,
}

/// Text width in CSS pixels, from the platform's font: (text, size, bold).
pub type Measure<'a> = &'a dyn Fn(&str, f64, bool) -> f64;

/// One frame to draw.
pub struct Frame {
    pub mode: Mode,
    /// Pill size; shapes and texts are relative to its top left.
    pub size: (f64, f64),
    /// The pill first, then everything on it.
    pub shapes: Vec<Shape>,
    pub texts: Vec<Text>,
    pub icons: Vec<PlacedIcon>,
    /// Whether the next frame differs (animation running).
    pub animated: bool,
    /// For the shim.
    pub events: Vec<BarEvent>,
}

struct Notice {
    title: String,
    actions: Vec<String>,
    timeout: Duration,
    /// 0..1 of the timeout, not counting time with the pointer on it.
    progress: f64,
    /// The clicked button and when.
    clicked: Option<(usize, Instant)>,
    /// Button areas in the last frame.
    buttons: Vec<Shape>,
    /// A local dictation's: the local fill.
    local: bool,
}

/// The bar's state, fed with commands; the drawing code asks it what to show.
pub struct BarState {
    indicator: Indicator,
    notice: Option<Notice>,
    resting_bar: bool,
    local_available: bool,
    hover_since: Option<Instant>,
    picker_phase: f64,
    picker_size: (f64, f64),
    mic_notice: String,
    enabled: bool,
    mic_active: bool,
    waving: bool,
    command_mode: bool,
    target: f64,
    level: f64,
    last_frame: Instant,
    start: Instant,
    /// The mode of the last frame, for clicks.
    shown: Mode,
    wispr_fill: [u8; 3],
    local_fill: [u8; 3],
    /// The dictation shown goes to the local model.
    local: bool,
    destination: Option<std::sync::Arc<crate::icon::Icon>>,
    icon_shown: bool,
    processing: Vec<Processing>,
    main_origin: (f64, f64),
    retry_buttons: Vec<(u64, Shape)>,
}

impl Default for BarState {
    fn default() -> BarState {
        let now = Instant::now();
        BarState {
            indicator: Indicator::Rest,
            notice: None,
            resting_bar: false,
            local_available: false,
            hover_since: None,
            picker_phase: 0.,
            picker_size: Mode::Resting.size(),
            mic_notice: String::new(),
            enabled: true,
            mic_active: false,
            waving: false,
            command_mode: false,
            target: 0.0,
            level: 0.0,
            last_frame: now,
            start: now,
            shown: Mode::Hidden,
            wispr_fill: WISPR_FILL,
            local_fill: LOCAL_FILL,
            local: false,
            destination: None,
            icon_shown: false,
            processing: Vec::new(),
            main_origin: (0., 0.),
            retry_buttons: Vec::new(),
        }
    }
}

impl BarState {
    fn recording(&self) -> bool {
        matches!(self.indicator, Indicator::PushToTalk | Indicator::HandsFree)
    }

    /// The pill's fill, with `alpha`.
    fn fill(&self, alpha: u8) -> [u8; 4] {
        let [r, g, b] = if self.local {
            self.local_fill
        } else {
            self.wispr_fill
        };
        [r, g, b, alpha]
    }

    fn rest(&mut self) {
        self.indicator = Indicator::Rest;
        self.destination = None;
        self.local = false;
        self.command_mode = false;
        self.mic_active = false;
        self.waving = false;
    }

    pub fn apply(&mut self, command: PillCommand) {
        match command {
            PillCommand::Processing(jobs) => self.processing = jobs,
            PillCommand::Destination(icon) => self.destination = icon,
            PillCommand::Status(s) => match s.as_str() {
                "initializing" => {
                    // A new dictation closes a notification (main clears it too).
                    self.notice = None;
                    self.indicator = Indicator::Initializing;
                    self.waving = false;
                    // Wispr's own: a local dictation ended before it.
                    self.local = false;
                }
                "listening" => {
                    if self.indicator != Indicator::HandsFree {
                        self.indicator = Indicator::PushToTalk;
                    }
                    self.mic_active = false;
                }
                "stopping" | "processing" | "retrying" => {
                    self.indicator = Indicator::Processing;
                    self.mic_active = false;
                    self.waving = false;
                }
                "idle" | "dismissed" => self.rest(),
                "error" => self.indicator = Indicator::Error(Instant::now() + ERROR_TIME),
                _ => {}
            },
            PillCommand::Popo => self.indicator = Indicator::HandsFree,
            PillCommand::Level(v) => {
                if self.recording() {
                    self.target = normalize_level(v);
                }
            }
            PillCommand::Mic(on) => {
                if self.recording() {
                    self.mic_active = on;
                    self.waving = on;
                }
            }
            PillCommand::Silence(silent) => {
                if silent {
                    self.mic_active = false;
                    self.waving = false;
                } else if self.recording() {
                    self.mic_active = true;
                    self.waving = true;
                }
            }
            PillCommand::CommandMode(on) => self.command_mode = on,
            PillCommand::Indicator(state) => {
                if state == "resting" {
                    self.rest();
                }
            }
            PillCommand::Enabled(e) => self.enabled = e,
            PillCommand::LocalAvailable(available) => self.local_available = available,
            PillCommand::MicNotice(label) => self.mic_notice = label,
            PillCommand::RestingBar(r) => self.resting_bar = r,
            PillCommand::Notify {
                title,
                actions,
                timeout,
                local,
            } => {
                self.notice = Some(Notice {
                    title,
                    actions: actions.into_iter().take(2).collect(),
                    timeout,
                    progress: 0.0,
                    clicked: None,
                    buttons: Vec::new(),
                    local,
                })
            }
            PillCommand::NotifyClear => self.notice = None,
            PillCommand::Fills { wispr, local } => {
                self.wispr_fill = wispr;
                self.local_fill = local;
            }
            PillCommand::Local => self.local = true,
        }
        if !self.recording() {
            self.target = 0.0;
        }
    }

    /// The mode on screen: Hidden while Wispr's own page draws the bar.
    fn mode(&self, now: Instant) -> Mode {
        if !self.enabled {
            return Mode::Hidden;
        }
        if self.notice.is_some() {
            return Mode::Notice;
        }
        match self.indicator {
            Indicator::Rest if self.resting_bar => Mode::Resting,
            Indicator::Rest => Mode::Hidden,
            Indicator::Error(until) if now >= until => {
                if self.resting_bar {
                    Mode::Resting
                } else {
                    Mode::Hidden
                }
            }
            Indicator::Error(_) => Mode::Error,
            Indicator::Initializing => Mode::Initializing,
            Indicator::PushToTalk => Mode::PushToTalk,
            Indicator::HandsFree => Mode::HandsFree,
            Indicator::Processing => Mode::Processing,
        }
    }

    /// A left click at `(x, y)` CSS pixels in the pill drawn last.
    pub fn click(&mut self, x: f64, y: f64) -> Option<BarEvent> {
        if let Some((id, _)) = self
            .retry_buttons
            .iter()
            .find(|(_, shape)| shape.contains(x, y))
        {
            return Some(BarEvent::LocalAlternative(*id));
        }
        let (x, y) = (x - self.main_origin.0, y - self.main_origin.1);
        if y < 0. {
            return None;
        }
        if self.shown == Mode::Resting {
            let width = self.picker_size.0;
            if x < 0. || x >= width {
                return None;
            }
            if self.picker_phase >= 0.4 && self.local_available && x < width / 2. {
                return Some(BarEvent::Click("startLocal"));
            }
        }
        if self.shown == Mode::Notice {
            let n = self.notice.as_mut()?;
            if n.clicked.is_some() {
                return None;
            }
            let i = n.buttons.iter().position(|b| b.contains(x, y))?;
            n.clicked = Some((i, Instant::now()));
            return Some(BarEvent::NoticeAction(i));
        }
        click_action(self.shown, x - if self.icon_shown { 26.0 } else { 0.0 }).map(BarEvent::Click)
    }

    /// Advances the animations to `now` and returns what to draw. `pointer`
    /// is the mouse position in the pill, if it is on it.
    pub fn frame(&mut self, now: Instant, measure: Measure, pointer: Option<(f64, f64)>) -> Frame {
        if let Indicator::Error(until) = self.indicator {
            if now >= until {
                self.rest();
            }
        }
        let dt = now.duration_since(self.last_frame);
        self.level = wave::smooth(self.level, self.target, dt.as_secs_f64() * 1000.0);
        self.last_frame = now;
        let mut events = Vec::new();
        if let Some(closed) = self.advance_notice(now, dt, pointer.is_some()) {
            events.push(closed);
        }
        let t = now.duration_since(self.start).as_secs_f64();
        let mode = self.mode(now);
        let hovering = pointer.is_some_and(|(x, y)| {
            let (left, top) = self.main_origin;
            let (w, h) = self.picker_size;
            mode == Mode::Resting
                && self.shown == Mode::Resting
                && (left..left + w).contains(&x)
                && (top..top + h).contains(&y)
        });
        // Use the last drawn bounds for hit testing. Reverse along the same
        // curve on re-entry without repeating the dwell or jumping to an end.
        if mode != Mode::Resting {
            self.picker_phase = 0.;
            self.hover_since = None;
        } else if hovering {
            let since = *self.hover_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            let advance = if self.picker_phase > 0. {
                dt
            } else {
                elapsed.saturating_sub(Duration::from_millis(200))
            };
            self.picker_phase = (self.picker_phase + advance.as_secs_f64() / 0.210).min(1.);
        } else {
            let leaving = self.hover_since.take().is_some();
            if !leaving {
                self.picker_phase = (self.picker_phase - dt.as_secs_f64() / 0.160).max(0.);
            }
        }
        self.shown = mode;
        let mut shapes = Vec::new();
        let mut texts = Vec::new();
        let (size, animated) = match mode {
            Mode::Hidden => (mode.size(), false),
            Mode::Resting => {
                self.picker_size = draw_picker(
                    self.picker_phase,
                    self.local_available,
                    self.wispr_fill,
                    &mut shapes,
                );
                (
                    self.picker_size,
                    if hovering {
                        self.picker_phase < 1.
                    } else {
                        self.picker_phase > 0.
                    },
                )
            }
            Mode::Notice => match self.notice.as_mut() {
                Some(n) => {
                    let [r, g, b] = if n.local {
                        self.local_fill
                    } else {
                        self.wispr_fill
                    };
                    let fill = [r, g, b, 0xff];
                    (
                        n.draw(measure, pointer, fill, &mut shapes, &mut texts),
                        true,
                    )
                }
                None => (mode.size(), false),
            },
            _ => {
                let size = mode.size();
                let outline = match mode {
                    Mode::Error => (ERROR_OUTLINE, 1.5),
                    _ if self.command_mode => ([COMMAND[0], COMMAND[1], COMMAND[2], 0xff], 1.0),
                    _ => (OUTLINE, 1.0),
                };
                shapes.push(pill(size, self.fill(0xff), outline.0, outline.1));
                (size, self.content(mode, size, t, &mut shapes))
            }
        };
        let icon = self.destination.clone().filter(|_| {
            matches!(
                mode,
                Mode::Initializing | Mode::PushToTalk | Mode::HandsFree | Mode::Processing
            )
        });
        self.icon_shown = icon.is_some();
        let mut size = size;
        if self.icon_shown {
            size.0 += 26.0;
            if let Some(body) = shapes.first_mut() {
                body.w += 26.0;
                body.cx += 13.0;
            }
            for shape in shapes.iter_mut().skip(1) {
                shape.cx += 26.0;
            }
        }
        let mut icons = Vec::new();
        let base_size = size;
        // Retry progress uses the existing 98 px content slot. It must never
        // move the destination icon, local button, or widen a processing row.
        let row_width = |job: &Processing| {
            98.0 + if job.icon.is_some() { 26.0 } else { 0.0 } + if job.retry { 30.0 } else { 0.0 }
        };
        // Keep the live waveform and its buttons anchored at the bottom.
        let mic = if !self.mic_notice.is_empty()
            && matches!(
                mode,
                Mode::Initializing | Mode::PushToTalk | Mode::HandsFree
            ) {
            let mut label = format!(
                "Using {}",
                self.mic_notice
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let mut shortened = false;
            while measure(&label, 13., false) > 204. && !label.is_empty() {
                if shortened {
                    label.pop();
                }
                if label.pop().is_none() {
                    break;
                }
                label.push('…');
                shortened = true;
            }
            Some((measure(&label, 13., false).ceil() + 32., label))
        } else {
            None
        };
        let width = self
            .processing
            .iter()
            .map(row_width)
            .fold(size.0, f64::max)
            .max(mic.as_ref().map_or(0., |(w, _)| *w));
        let extra = if self.enabled {
            self.processing.len() as f64 * 38.0 + if mic.is_some() { 38. } else { 0. }
        } else {
            0.0
        };
        self.main_origin = ((width - base_size.0) / 2.0, extra);
        for shape in &mut shapes {
            shape.cx += self.main_origin.0;
            shape.cy += extra;
        }
        for text in &mut texts {
            text.x += self.main_origin.0;
            text.top += extra;
        }
        if let Some(icon) = &icon {
            icons.push(PlacedIcon {
                icon: icon.clone(),
                x: self.main_origin.0 + 8.0,
                y: extra + 6.0,
            });
        }
        if let Some((w, label)) = mic {
            let x = (width - w) / 2.;
            let y = extra - 38.;
            let bg = [0, 0, 0, 255];
            shapes.push(Shape::rect(x, y, w, 30., 15., bg));
            texts.push(Text {
                x: x + 16.,
                top: y + 6.,
                line: 18.,
                size: 13.,
                bold: false,
                color: TEXT,
                bg,
                text: label,
            });
        }
        self.retry_buttons.clear();
        if self.enabled {
            for (index, job) in self.processing.iter().enumerate() {
                let w = row_width(job);
                let (x, y) = ((width - w) / 2.0, index as f64 * 38.0);
                let color = if job.local {
                    self.local_fill
                } else {
                    self.wispr_fill
                };
                shapes.push(Shape::rect(
                    x,
                    y,
                    w,
                    30.,
                    15.,
                    [color[0], color[1], color[2], 0xff],
                ));
                let inset = if let Some(icon) = &job.icon {
                    icons.push(PlacedIcon {
                        icon: icon.clone(),
                        x: x + 8.,
                        y: y + 6.,
                    });
                    26.
                } else {
                    0.
                };
                if let Some(status) = &job.retry_status {
                    let label = status.label(now);
                    let width_at = |size: f64| {
                        measure(&label, size, false)
                            .max(label.chars().count() as f64 * size * 0.55)
                            .ceil()
                            + 2.0 // Native rasterizers reserve a trailing pixel margin.
                    };
                    let mut size = 12.0;
                    let mut text_width = width_at(size);
                    // Leave 10 px at either edge of the original content slot,
                    // 16 px for the icon, and a 6 px gap. Measure the actual
                    // platform font, including on macOS, rather than expanding.
                    for _ in 0..4 {
                        if text_width <= 56.0 {
                            break;
                        }
                        size *= 55.5 / text_width;
                        text_width = width_at(size);
                    }
                    let left = x + inset + (98.0 - 22.0 - text_width) / 2.0;
                    let (cx, cy) = (left + 8.0, y + 15.0);
                    match status {
                        RetryStatus::Waiting { .. } => retry_arrow(
                            cx,
                            cy,
                            6.0,
                            0.0,
                            [SPINNER[0], SPINNER[1], SPINNER[2], 0xb0],
                            &mut shapes,
                        ),
                        RetryStatus::Running { .. } => retry_arrow(
                            cx,
                            cy,
                            6.0,
                            t * std::f64::consts::TAU / 1.1,
                            [SPINNER[0], SPINNER[1], SPINNER[2], 0xff],
                            &mut shapes,
                        ),
                        RetryStatus::Finished { .. } => {
                            check_icon(cx, cy, 16.0, [0x86, 0xef, 0xac, 0xff], &mut shapes)
                        }
                        RetryStatus::Unanswered => {
                            alert_icon(cx, cy, 16.0, [0xfc, 0xd3, 0x4d, 0xff], &mut shapes)
                        }
                    }
                    texts.push(Text {
                        x: left + 22.,
                        top: y + 6.,
                        line: 18.,
                        size,
                        bold: false,
                        color: TEXT,
                        bg: [color[0], color[1], color[2], 0xff],
                        text: label,
                    });
                } else {
                    let spinner_x = x + inset + 45.;
                    for i in 0..8 {
                        let angle = i as f64 * std::f64::consts::PI / 4.;
                        let alpha = if job.queued {
                            0x70
                        } else {
                            (spinner_alpha(t, i) * 255.) as u8
                        };
                        shapes.push(Shape {
                            cx: spinner_x + angle.cos() * 6.,
                            cy: y + 15. + angle.sin() * 6.,
                            w: 3.,
                            h: 2.,
                            angle,
                            radius: 1.,
                            fill: [SPINNER[0], SPINNER[1], SPINNER[2], alpha],
                            border: None,
                        });
                    }
                }
                if job.retry {
                    let button =
                        Shape::rect(x + w - 27., y + 4., 22., 22., 11., [0x15, 0x80, 0x3d, 0xff]);
                    let (cx, cy) = (button.cx, button.cy);
                    shapes.push(button);
                    self.retry_buttons.push((job.id, button));
                    retry_arrow(cx, cy, 5.0, 0.0, [0xff; 4], &mut shapes);
                }
            }
        }
        size = (width, base_size.1 + extra);
        Frame {
            mode: if extra > 0. && mode == Mode::Hidden {
                Mode::Processing
            } else {
                mode
            },
            size,
            icons,
            shapes,
            texts,
            animated: animated || extra > 0.,
            events,
        }
    }

    /// Runs the notification's timer; returns its close event when it ends.
    fn advance_notice(&mut self, now: Instant, dt: Duration, hovered: bool) -> Option<BarEvent> {
        let n = self.notice.as_mut()?;
        let reason = match n.clicked {
            Some((_, at)) if now.duration_since(at) >= ACTION_SHOWN => Some("action"),
            Some(_) => None,
            None => {
                if !hovered && self.shown == Mode::Notice && !n.timeout.is_zero() {
                    n.progress += dt.as_secs_f64() / n.timeout.as_secs_f64();
                }
                (n.progress >= 1.0).then_some("timeout")
            }
        };
        if reason.is_some() {
            self.notice = None;
        }
        reason.map(BarEvent::NoticeClosed)
    }

    /// The pill's content; returns whether it is animated.
    fn content(&self, mode: Mode, size: (f64, f64), t: f64, shapes: &mut Vec<Shape>) -> bool {
        let cy = size.1 / 2.0;
        let wave_left = match mode {
            Mode::HandsFree => {
                let (cancel, accept) = buttons();
                cancel_button(cancel, cy, shapes);
                accept_button(accept, cy, shapes);
                cancel + BUTTON / 2.0 + GAP
            }
            Mode::Processing => {
                let left = (size.0 - (SPINNER_BOX + SPINNER_GAP + WAVE_BOX)) / 2.0;
                spinner(left + SPINNER_BOX / 2.0, cy, t, self.command_mode, shapes);
                left + SPINNER_BOX + SPINNER_GAP
            }
            Mode::Error => return true,
            _ => (size.0 - WAVE_BOX) / 2.0,
        };
        let waving = self.waving && matches!(mode, Mode::PushToTalk | Mode::HandsFree);
        let heights = if waving {
            wave::heights(t, self.level)
        } else {
            [wave::BAR_BASE; wave::BARS]
        };
        let alpha = if self.mic_active { 0xff } else { 0x66 };
        let [r, g, b] = if self.command_mode {
            COMMAND
        } else {
            [0xff; 3]
        };
        for (i, h) in heights.iter().enumerate() {
            let x = wave_left + WAVE_PAD + i as f64 * (wave::BAR_WIDTH + BAR_GAP);
            let h = h.max(wave::BAR_BASE);
            shapes.push(Shape::rect(
                x,
                cy - h / 2.0,
                wave::BAR_WIDTH,
                h,
                0.0,
                [r, g, b, alpha],
            ));
        }
        waving || mode == Mode::Processing
    }
}

impl Notice {
    /// Lays out and draws the notification; returns its size.
    fn draw(
        &mut self,
        measure: Measure,
        pointer: Option<(f64, f64)>,
        fill: [u8; 4],
        shapes: &mut Vec<Shape>,
        texts: &mut Vec<Text>,
    ) -> (f64, f64) {
        let title_w = measure(&self.title, TEXT_SIZE, true).ceil();
        let labels: Vec<f64> = self
            .actions
            .iter()
            .map(|a| measure(a, TEXT_SIZE, false).ceil())
            .collect();
        let buttons_w: f64 = labels
            .iter()
            .map(|w| w + 2.0 * NOTICE_BUTTON_PAD)
            .sum::<f64>()
            + NOTICE_BUTTON_GAP * labels.len().saturating_sub(1) as f64;
        let gap = if labels.is_empty() { 0.0 } else { NOTICE_GAP };
        let w = (NOTICE_PAD * 2.0 + title_w + gap + buttons_w).min(NOTICE_MAX_WIDTH);
        let h = NOTICE_HEIGHT;
        shapes.push(Shape::rect(0.0, 0.0, w, h, NOTICE_RADIUS, fill));
        let text_top = (h - TEXT_LINE) / 2.0;
        texts.push(Text {
            x: NOTICE_PAD,
            top: text_top,
            line: TEXT_LINE,
            size: TEXT_SIZE,
            bold: true,
            color: TEXT,
            bg: fill,
            text: self.title.clone(),
        });

        self.buttons.clear();
        let mut x = w - NOTICE_PAD - buttons_w;
        for (i, (label, lw)) in self.actions.iter().zip(&labels).enumerate() {
            let bw = lw + 2.0 * NOTICE_BUTTON_PAD;
            let hovered = pointer
                .is_some_and(|(px, py)| px >= x && px <= x + bw && py >= 8.0 && py <= h - 8.0);
            let button = Shape::rect(
                x,
                8.0,
                bw,
                h - 16.0,
                8.0,
                if hovered { BUTTON_HOVER } else { BUTTON_FILL },
            );
            shapes.push(button);
            self.buttons.push(button);
            match self.clicked {
                // Wispr swaps the label for a check while the action runs.
                Some((c, _)) if c == i => check_icon(x + bw / 2.0, h / 2.0, 16.0, TEXT, shapes),
                _ => texts.push(Text {
                    x: x + NOTICE_BUTTON_PAD,
                    top: text_top,
                    line: TEXT_LINE,
                    size: TEXT_SIZE,
                    bold: false,
                    color: TEXT,
                    bg: over(button.fill, fill),
                    text: label.clone(),
                }),
            }
            x += bw + NOTICE_BUTTON_GAP;
        }

        if !self.timeout.is_zero() {
            // Along the bottom edge, inside the rounded corners.
            let (left, right) = (NOTICE_RADIUS / 2.0, w - NOTICE_RADIUS / 2.0);
            shapes.push(Shape::rect(left, h - 3.0, right - left, 3.0, 1.5, TRACK));
            let done = (right - left) * self.progress.clamp(0.0, 1.0);
            if done > 0.0 {
                shapes.push(Shape::rect(left, h - 3.0, done, 3.0, 1.5, PROGRESS));
            }
        }
        (w, h)
    }
}

fn pill(size: (f64, f64), fill: [u8; 4], outline: [u8; 4], width: f64) -> Shape {
    let mut s = Shape::rect(0.0, 0.0, size.0, size.1, size.1 / 2.0, fill);
    s.border = Some((outline, width));
    s
}

/// A lucide icon line (24-unit viewBox) drawn `size` pixels wide at stroke
/// `stroke` units.
fn icon_line(
    cx: f64,
    cy: f64,
    size: f64,
    stroke: f64,
    a: (f64, f64),
    b: (f64, f64),
    fill: [u8; 4],
) -> Shape {
    let k = size / 24.0;
    let p = |(x, y): (f64, f64)| (cx + (x - 12.0) * k, cy + (y - 12.0) * k);
    Shape::line(p(a), p(b), stroke * k, fill)
}

fn cancel_button(cx: f64, cy: f64, shapes: &mut Vec<Shape>) {
    let r = BUTTON / 2.0;
    shapes.push(Shape::rect(cx - r, cy - r, BUTTON, BUTTON, r, CANCEL_BG));
    // lucide x, 12 px, stroke 3: M18 6 6 18, m6 6 12 12
    shapes.push(icon_line(
        cx,
        cy,
        12.0,
        3.0,
        (18.0, 6.0),
        (6.0, 18.0),
        CANCEL_FG,
    ));
    shapes.push(icon_line(
        cx,
        cy,
        12.0,
        3.0,
        (6.0, 6.0),
        (18.0, 18.0),
        CANCEL_FG,
    ));
}

fn accept_button(cx: f64, cy: f64, shapes: &mut Vec<Shape>) {
    let r = BUTTON / 2.0;
    shapes.push(Shape::rect(cx - r, cy - r, BUTTON, BUTTON, r, ACCEPT_BG));
    shapes.push(icon_line(
        cx,
        cy,
        12.0,
        3.0,
        (20.0, 6.0),
        (9.0, 17.0),
        ACCEPT_FG,
    ));
    shapes.push(icon_line(
        cx,
        cy,
        12.0,
        3.0,
        (9.0, 17.0),
        (4.0, 12.0),
        ACCEPT_FG,
    ));
}

/// lucide check (M20 6 9 17l-5-5), stroke 2.
fn check_icon(cx: f64, cy: f64, size: f64, fill: [u8; 4], shapes: &mut Vec<Shape>) {
    shapes.push(icon_line(cx, cy, size, 2.0, (20.0, 6.0), (9.0, 17.0), fill));
    shapes.push(icon_line(cx, cy, size, 2.0, (9.0, 17.0), (4.0, 12.0), fill));
}

/// An exclamation mark (lucide circle-alert's lines, M12 8v4 and the dot at
/// 12 16, taller), stroke 2.5.
fn alert_icon(cx: f64, cy: f64, size: f64, fill: [u8; 4], shapes: &mut Vec<Shape>) {
    shapes.push(icon_line(
        cx,
        cy,
        size,
        2.5,
        (12.0, 4.0),
        (12.0, 14.0),
        fill,
    ));
    shapes.push(icon_line(
        cx,
        cy,
        size,
        2.5,
        (12.0, 19.0),
        (12.0, 19.5),
        fill,
    ));
}

fn smoothstep(t: f64) -> f64 {
    t * t * (3. - 2. * t)
}

fn draw_picker(phase: f64, local: bool, rest: [u8; 3], shapes: &mut Vec<Shape>) -> (f64, f64) {
    use crate::oklab::Lab;
    let p = smoothstep(phase);
    let w = 40. + (if local { 40. } else { 8. }) * p;
    let h = 8. + 28. * p;
    let size = (w, h);
    if phase == 0. {
        shapes.push(pill(
            size,
            [rest[0], rest[1], rest[2], 128],
            REST_OUTLINE,
            1.,
        ));
        return size;
    }
    // A soft violet rim moves inward as the strip darkens. Both the
    // temporal blend and the inset gradient interpolate in OKLab.
    let black = Lab::from_rgb([0; 3]);
    let base = Lab::from_rgb(rest).mix(black, p);
    let glow = 4. * p * (1. - p);
    let edge = base.mix(Lab::from_rgb(SPINNER), 0.72 * glow);
    let alpha = (128. + 127. * p).round() as u8;
    let mut body = Shape::rect(0., 0., w, h, h / 2., edge.rgba(alpha));
    if p < 1. {
        body.border = Some((
            REST_OUTLINE.map(|v| (v as f64 * (1. - p)).round() as u8),
            1. - p,
        ));
    }
    shapes.push(body);
    if p < 1. {
        let steps = (h / 2. - 2.).floor() as usize;
        for i in 1..=steps {
            let inset = i as f64;
            let color = edge.mix(base, smoothstep(inset / steps as f64));
            shapes.push(Shape::rect(
                inset,
                inset,
                w - 2. * inset,
                h - 2. * inset,
                h / 2. - inset,
                color.rgba((255. * (p * 4.).min(1.)).round() as u8),
            ));
        }
    }
    let reveal = smoothstep(((phase - 0.25) / 0.75).clamp(0., 1.));
    if reveal > 0. {
        let first = shapes.len();
        if local {
            shapes.push(Shape::rect(
                w / 2. - 0.5,
                h / 2. - 9.,
                1.,
                18.,
                0.5,
                [60, 60, 62, 255],
            ));
            microphone(w / 2. - 19., h / 2., [74, 222, 128, 255], shapes);
            microphone(w / 2. + 19., h / 2., [255, 92, 92, 255], shapes);
        } else {
            microphone(w / 2., h / 2., TEXT, shapes);
        }
        let scale = 0.4 + 0.6 * reveal;
        for shape in &mut shapes[first..] {
            shape.cx = w / 2. + (shape.cx - w / 2.) * scale;
            shape.cy = h / 2. + (shape.cy - h / 2.) * scale;
            shape.w *= scale;
            shape.h *= scale;
            shape.radius *= scale;
            shape.fill[3] = (255. * reveal).round() as u8;
        }
    }
    size
}

fn microphone(cx: f64, cy: f64, color: [u8; 4], shapes: &mut Vec<Shape>) {
    shapes.push(Shape::rect(cx - 3.5, cy - 10., 7., 12., 3.5, color));
    let mut previous = (cx - 7., cy - 3.);
    for i in 0..=16 {
        let angle = std::f64::consts::PI * i as f64 / 16.;
        let next = (cx - 7. * angle.cos(), cy - 2. + 7. * angle.sin());
        shapes.push(Shape::line(previous, next, 1.7, color));
        previous = next;
    }
    shapes.push(Shape::line(previous, (cx + 7., cy - 3.), 1.7, color));
    shapes.push(Shape::line((cx, cy + 5.), (cx, cy + 9.), 1.7, color));
    shapes.push(Shape::line(
        (cx - 3., cy + 9.),
        (cx + 3., cy + 9.),
        1.7,
        color,
    ));
}

/// Round-capped clockwise retry arrow, shared with the local action button.
fn retry_arrow(
    cx: f64,
    cy: f64,
    radius: f64,
    rotation: f64,
    fill: [u8; 4],
    shapes: &mut Vec<Shape>,
) {
    let point = |x: f64, y: f64| {
        let (sin, cos) = rotation.sin_cos();
        (cx + x * cos - y * sin, cy + x * sin + y * cos)
    };
    for i in 0..24 {
        let a = (-90. + i as f64 * 270. / 24.).to_radians();
        let b = (-90. + (i + 1) as f64 * 270. / 24.).to_radians();
        shapes.push(Shape::line(
            point(a.cos() * radius, a.sin() * radius),
            point(b.cos() * radius, b.sin() * radius),
            1.5,
            fill,
        ));
    }
    shapes.push(Shape::line(
        point(-radius - 2., 2.5),
        point(-radius, 0.),
        1.5,
        fill,
    ));
    shapes.push(Shape::line(
        point(-radius, 0.),
        point(-radius + 2., 2.5),
        1.5,
        fill,
    ));
}

/// Wispr's processing spinner: 8 bars of 2x5 px, 6 px from the centre.
fn spinner(cx: f64, cy: f64, t: f64, command_mode: bool, shapes: &mut Vec<Shape>) {
    let [r, g, b] = if command_mode { COMMAND } else { SPINNER };
    for i in 0..8 {
        let angle = (i as f64 * 45.0).to_radians();
        let alpha = (spinner_alpha(t, i) * 255.0).round() as u8;
        shapes.push(Shape {
            cx: cx + 6.0 * angle.sin(),
            cy: cy - 6.0 * angle.cos(),
            w: 2.0,
            h: 5.0,
            angle,
            radius: 1.0,
            fill: [r, g, b, alpha],
            border: None,
        });
    }
}

/// `top` composited over `bottom` (both straight alpha), for drawing code
/// that cannot blend.
pub fn over(top: [u8; 4], bottom: [u8; 4]) -> [u8; 4] {
    let (ta, ba) = (f64::from(top[3]) / 255.0, f64::from(bottom[3]) / 255.0);
    let a = ta + ba * (1.0 - ta);
    if a <= 0.0 {
        return [0; 4];
    }
    let mix =
        |t: u8, b: u8| ((f64::from(t) * ta + f64::from(b) * ba * (1.0 - ta)) / a).round() as u8;
    [
        mix(top[0], bottom[0]),
        mix(top[1], bottom[1]),
        mix(top[2], bottom[2]),
        (a * 255.0).round() as u8,
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn hover_opens_only_on_the_resting_bar_and_routes_the_selected_microphone() {
        for local in [false, true] {
            let mut s = state();
            s.apply(PillCommand::LocalAvailable(local));
            let now = Instant::now();
            let at = |ms| now + Duration::from_millis(ms);
            s.frame(now, &measure, None);
            let point = Some((20., 4.));
            s.frame(now, &measure, point);
            assert_eq!(s.frame(at(199), &measure, point).size, (40., 8.));
            s.frame(at(200), &measure, None);
            s.frame(at(210), &measure, point);
            assert_eq!(s.frame(at(409), &measure, point).size, (40., 8.));
            let strip = s.frame(at(410), &measure, point);
            assert_eq!(strip.size, (40., 8.));
            let mid = s.frame(at(515), &measure, point);
            assert_eq!(mid.size, (if local { 60. } else { 44. }, 22.));
            assert_ne!(mid.shapes[0].fill, mid.shapes[5].fill);
            assert!(mid.animated);
            s.frame(at(516), &measure, None);
            let closing = s.frame(at(555), &measure, None);
            assert!(closing.size.1 < mid.size.1 && closing.size.1 > 8.);
            let reversed = s.frame(at(570), &measure, point);
            assert!(reversed.size.1 > closing.size.1 && reversed.size.1 < 36.);
            let frame = s.frame(at(800), &measure, point);
            assert!(!frame.animated);
            assert_eq!(frame.size, (if local { 80. } else { 48. }, 36.));
            assert_eq!(frame.shapes[0].fill, [0, 0, 0, 255]);
            assert_eq!(
                s.click(21., 18.),
                Some(BarEvent::Click(if local { "startLocal" } else { "start" }))
            );
            if local {
                assert_eq!(s.click(59., 18.), Some(BarEvent::Click("start")));
            }
            assert_eq!(s.frame(at(5000), &measure, None).size, frame.size);
            let closed = s.frame(at(5160), &measure, None);
            assert_eq!(closed.size, (40., 8.));
            assert!(!closed.animated);
        }
    }

    #[test]
    fn microphone_notice_preserves_recording_controls_and_waveform() {
        let mut s = state();
        s.apply(PillCommand::Popo);
        s.apply(PillCommand::Mic(true));
        s.apply(PillCommand::Level(1.));
        s.apply(PillCommand::MicNotice(
            "A very long microphone name with 日本語 characters".into(),
        ));
        let f = s.frame(Instant::now() + Duration::from_millis(250), &measure, None);
        assert_eq!(f.mode, Mode::HandsFree);
        assert!(f.animated && f.size.0 <= 236.);
        assert!(f.texts[0].text.ends_with('…'));
        assert!(f
            .shapes
            .iter()
            .any(|a| a.cy > 38. && a.w == wave::BAR_WIDTH && a.h > 2.));
        assert_eq!(
            s.click(f.size.0 / 2. - 37., 53.),
            Some(BarEvent::Click("cancel"))
        );
        assert_eq!(
            s.click(f.size.0 / 2. + 37., 53.),
            Some(BarEvent::Click("stop"))
        );
        s.apply(PillCommand::MicNotice(String::new()));
        assert_eq!(
            s.frame(Instant::now() + Duration::from_millis(300), &measure, None)
                .size,
            HANDS_FREE
        );
    }

    fn png_test_icon(width: u32, height: u32, rgba: [u8; 4]) -> crate::icon::Icon {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        let b64 = dictation_api::encode_png_base64(&bytes).unwrap();
        crate::icon::Icon::load(&b64).unwrap()
    }

    fn retry_test_icon() -> std::sync::Arc<crate::icon::Icon> {
        std::sync::Arc::new(png_test_icon(18, 18, [0x3b, 0x82, 0xf6, 0xff]))
    }

    #[test]
    fn retry_rows_keep_the_original_size_and_fit_text_icons_and_buttons() {
        #[cfg(target_os = "linux")]
        let fonts = std::env::var("WISPR_TEST_FONT_DIR")
            .ok()
            .map(|dir| crate::text::Fonts::load(&dir).unwrap());
        let platform = |label: &str, size: f64, bold: bool| {
            #[cfg(target_os = "linux")]
            if let Some(fonts) = &fonts {
                return fonts.width(label, size, bold);
            }
            let _ = bold;
            label.chars().count() as f64 * size * 0.55
        };
        // A font much wider than Figtree also has to fit without row growth.
        let wide = |label: &str, size: f64, _: bool| label.chars().count() as f64 * size;
        let now = Instant::now();
        for measure in [&platform as Measure, &wide as Measure] {
            let mut cancelled = BarState::default();
            cancelled.apply(PillCommand::Notify {
                title: "Transcript cancelled".into(),
                actions: vec!["Undo".into()],
                timeout: Duration::ZERO,
                local: false,
            });
            let cancel_size = cancelled.frame(now, measure, None).size;
            for with_icon in [false, true] {
                for with_button in [false, true] {
                    let mut state = BarState::default();
                    let mut job = Processing {
                        id: 11,
                        local: false,
                        retry: with_button,
                        queued: false,
                        retry_status: None,
                        icon: with_icon.then(retry_test_icon),
                    };
                    state.apply(PillCommand::Processing(vec![job.clone()]));
                    let baseline = state.frame(now, measure, None).size;
                    assert_eq!(
                        baseline.0,
                        98. + if with_icon { 26. } else { 0. } + if with_button { 30. } else { 0. }
                    );
                    for attempt in [1, 2, 99, u32::MAX] {
                        for status in [
                            RetryStatus::Waiting {
                                attempt,
                                at: now + Duration::from_secs(30),
                            },
                            RetryStatus::Waiting {
                                attempt,
                                at: now + Duration::from_secs(4),
                            },
                            RetryStatus::Waiting { attempt, at: now },
                            RetryStatus::Running { attempt },
                            RetryStatus::Finished { attempt },
                            RetryStatus::Unanswered,
                        ] {
                            let expected = status.label(now);
                            assert!(!expected.contains("Retry") && !expected.contains("finished"));
                            job.retry_status = Some(status);
                            state.apply(PillCommand::Processing(vec![job.clone()]));
                            let frame = state.frame(now, measure, None);
                            assert_eq!(frame.size, baseline, "{expected}");
                            let body = frame.shapes[0];
                            assert!(body.w <= cancel_size.0 && body.h <= cancel_size.1);
                            let text = frame
                                .texts
                                .iter()
                                .find(|text| text.text == expected)
                                .unwrap();
                            let inset = if with_icon { 26. } else { 0. };
                            let right = if with_button {
                                state.retry_buttons[0].1.cx - 11.
                            } else {
                                body.w - 10.
                            };
                            for scale in [1., 1.25, 1.5, 2., 3.] {
                                assert!(
                                    (text.x + measure(&text.text, text.size, text.bold) + 2.)
                                        * scale
                                        <= right * scale
                                );
                                assert!(text.x >= inset + 10.);
                                assert!(text.top >= 6. && text.top + text.line <= body.h - 6.);
                                #[cfg(target_os = "linux")]
                                if let Some(fonts) = &fonts {
                                    let (width, _, _) = fonts.render(text, scale);
                                    assert!(text.x * scale + f64::from(width) <= right * scale);
                                }
                            }
                            for shape in frame.shapes.iter().skip(1) {
                                let (sin, cos) = shape.angle.sin_cos();
                                let hw = (shape.w * cos.abs() + shape.h * sin.abs()) / 2.;
                                let hh = (shape.w * sin.abs() + shape.h * cos.abs()) / 2.;
                                assert!(shape.cx - hw >= 0. && shape.cx + hw <= body.w);
                                assert!(shape.cy - hh >= 0. && shape.cy + hh <= body.h);
                            }
                            if with_button {
                                let button = state.retry_buttons[0].1;
                                assert_eq!(
                                    state.click(button.cx, button.cy),
                                    Some(BarEvent::LocalAlternative(11))
                                );
                            }
                        }
                    }
                    state.apply(PillCommand::Processing(vec![]));
                    assert!(state.frame(now, measure, None).texts.is_empty());
                }
            }
        }
    }

    // This executes only in a private Xvfb inside the KDE VM. It renders the
    // production X11 pill with real Figtree text, rather than an HTML mockup.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "native screenshots run separately on private Xvfb in the VM"]
    fn native_retry_layout_screenshots() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, PropMode};
        use x11rb::wrapper::ConnectionExt;
        let scale: u32 = std::env::var("WISPR_TEST_SCALE").unwrap().parse().unwrap();
        let output = std::path::PathBuf::from(std::env::var("WISPR_TEST_SCREENSHOTS").unwrap());
        std::fs::create_dir_all(&output).unwrap();
        let fonts = std::env::var("WISPR_TEST_FONT_DIR").unwrap();
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            format!("Xft.dpi: {}\n", 96 * scale).as_bytes(),
        )
        .unwrap();
        conn.flush().unwrap();
        assert!(std::process::Command::new("xsetroot")
            .args(["-solid", "#18202b"])
            .status()
            .unwrap()
            .success());
        let (tx, rx) = std::sync::mpsc::channel();
        let pill = std::thread::spawn(move || {
            crate::pill_x11::run(rx, Some(&fonts), |error| panic!("{error}"), |_| {})
        });
        let capture = |name: &str| {
            std::thread::sleep(Duration::from_millis(150));
            assert!(std::process::Command::new("import")
                .args(["-window", "root"])
                .arg(output.join(format!("{name}-{scale}x.png")))
                .status()
                .unwrap()
                .success());
        };
        tx.send(PillCommand::Fills {
            wispr: [0xc8, 0x14, 0x14],
            local: LOCAL_FILL,
        })
        .unwrap();
        tx.send(PillCommand::Notify {
            title: "Transcript cancelled".into(),
            actions: vec!["Undo".into()],
            timeout: Duration::ZERO,
            local: false,
        })
        .unwrap();
        capture("cancel");
        tx.send(PillCommand::NotifyClear).unwrap();
        tx.send(PillCommand::RestingBar(true)).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert!(std::process::Command::new("xdotool")
            .args(["mousemove", "640", &(800 - 14 * scale).to_string()])
            .status()
            .unwrap()
            .success());
        std::thread::sleep(Duration::from_millis(300));
        capture("single-mic");
        tx.send(PillCommand::LocalAvailable(true)).unwrap();
        capture("dual-mic");
        // Capture the actual transition on a second hover.
        let move_pointer = |x: &str| {
            assert!(std::process::Command::new("xdotool")
                .args(["mousemove", x, &(800 - 14 * scale).to_string()])
                .status()
                .unwrap()
                .success());
        };
        move_pointer("300");
        std::thread::sleep(Duration::from_millis(300));
        move_pointer("640");
        std::thread::sleep(Duration::from_millis(150));
        capture("expanding-mic");
        tx.send(PillCommand::Popo).unwrap();
        tx.send(PillCommand::Mic(true)).unwrap();
        tx.send(PillCommand::Level(0.9)).unwrap();
        tx.send(PillCommand::MicNotice("MacBook Neo Microphone".into()))
            .unwrap();
        capture("mic-notice");
        tx.send(PillCommand::MicNotice(String::new())).unwrap();
        tx.send(PillCommand::Status("idle".into())).unwrap();
        tx.send(PillCommand::RestingBar(false)).unwrap();
        tx.send(PillCommand::NotifyClear).unwrap();
        let job = |id, retry_status, icon, retry| Processing {
            id,
            local: false,
            queued: false,
            retry_status,
            icon,
            retry,
        };
        tx.send(PillCommand::Processing(vec![job(
            11,
            None,
            Some(retry_test_icon()),
            true,
        )]))
        .unwrap();
        capture("baseline");
        tx.send(PillCommand::Processing(vec![job(
            11,
            Some(RetryStatus::Waiting {
                attempt: 2,
                at: Instant::now() + Duration::from_secs(4),
            }),
            Some(retry_test_icon()),
            true,
        )]))
        .unwrap();
        capture("waiting");
        tx.send(PillCommand::Processing(vec![job(
            11,
            Some(RetryStatus::Waiting {
                attempt: u32::MAX,
                at: Instant::now() + Duration::from_secs(30),
            }),
            Some(retry_test_icon()),
            true,
        )]))
        .unwrap();
        capture("waiting-limit");
        tx.send(PillCommand::Processing(vec![job(
            11,
            Some(RetryStatus::Running { attempt: 2 }),
            Some(retry_test_icon()),
            true,
        )]))
        .unwrap();
        capture("running");
        capture("running-next-frame");
        tx.send(PillCommand::Processing(vec![job(
            11,
            Some(RetryStatus::Finished { attempt: 2 }),
            Some(retry_test_icon()),
            true,
        )]))
        .unwrap();
        capture("finished");
        tx.send(PillCommand::Processing(vec![
            job(
                11,
                Some(RetryStatus::Waiting {
                    attempt: 2,
                    at: Instant::now() + Duration::from_secs(4),
                }),
                Some(retry_test_icon()),
                true,
            ),
            job(12, Some(RetryStatus::Running { attempt: 2 }), None, true),
            job(13, Some(RetryStatus::Finished { attempt: 2 }), None, false),
        ]))
        .unwrap();
        tx.send(PillCommand::Status("listening".into())).unwrap();
        capture("stack");
        drop(tx);
        pill.join().unwrap();
    }

    #[test]
    fn processing_stacks_above_recording_and_green_buttons_keep_their_job() {
        use super::*;
        let mut state = BarState::default();
        state.apply(PillCommand::Status("listening".into()));
        state.apply(PillCommand::Processing(vec![
            Processing {
                id: 11,
                local: false,
                retry: true,
                queued: false,
                retry_status: None,
                icon: None,
            },
            Processing {
                id: 12,
                local: false,
                retry: false,
                queued: true,
                retry_status: None,
                icon: None,
            },
            Processing {
                id: 13,
                local: true,
                retry: false,
                queued: false,
                retry_status: None,
                icon: None,
            },
        ]));
        let frame = state.frame(Instant::now(), &|_, _, _| 0., None);
        assert_eq!(frame.size.1, 30. + 3. * 38.);
        assert_eq!(state.retry_buttons.len(), 1);
        let button = state.retry_buttons[0].1;
        assert_eq!(button.fill, [0x15, 0x80, 0x3d, 0xff]);
        assert_eq!(
            state.click(button.cx, button.cy),
            Some(BarEvent::LocalAlternative(11))
        );
        assert_eq!(
            state.click(frame.size.0 / 2., 3. * 38. + 15.),
            Some(BarEvent::Click("stop"))
        );
        assert_eq!(state.click(frame.size.0 / 2., 76. + 15.), None);
        state.apply(PillCommand::Processing(vec![]));
        assert_eq!(state.frame(Instant::now(), &|_, _, _| 0., None).size.1, 30.);
    }
    #[test]
    fn destination_icon_expands_content_and_preserves_hands_free_buttons() {
        let mut state = super::BarState::default();
        state.apply(super::PillCommand::Popo);
        let now = std::time::Instant::now();
        let measure = |_: &str, _: f64, _: bool| 0.0;
        let plain = state.frame(now, &measure, None);
        let icon = png_test_icon(8, 8, [0, 0, 0, 255]);
        state.apply(super::PillCommand::Destination(Some(std::sync::Arc::new(
            icon,
        ))));
        let routed = state.frame(now, &measure, None);
        assert_eq!(routed.size.0, plain.size.0 + 26.0);
        assert_eq!(routed.icons.len(), 1);
        let (cancel, accept) = super::buttons();
        assert_eq!(
            state.click(cancel + 26.0, 15.0),
            Some(super::BarEvent::Click("cancel"))
        );
        assert_eq!(
            state.click(accept + 26.0, 15.0),
            Some(super::BarEvent::Click("stop"))
        );
        state.apply(super::PillCommand::Status("processing".into()));
        assert_eq!(state.frame(now, &measure, None).icons.len(), 1);
        state.apply(super::PillCommand::Status("idle".into()));
        assert!(state.frame(now, &measure, None).icons.is_empty());
    }

    use super::*;

    /// 8 px per character.
    fn measure(text: &str, _size: f64, _bold: bool) -> f64 {
        8.0 * text.chars().count() as f64
    }

    fn state() -> BarState {
        let mut s = BarState::default();
        s.apply(PillCommand::RestingBar(true));
        s
    }

    fn now() -> Instant {
        Instant::now()
    }

    fn mode(s: &mut BarState) -> Mode {
        s.frame(now(), &measure, None).mode
    }

    fn fill(s: &mut BarState) -> [u8; 4] {
        s.frame(now(), &measure, None).shapes[0].fill
    }

    #[test]
    fn the_pill_has_the_colour_of_where_the_dictation_goes() {
        let mut s = state();
        assert_eq!(fill(&mut s), [0, 0, 0, 0x80], "Wispr's black at rest");
        s.apply(PillCommand::Fills {
            wispr: [0xc8, 0x14, 0x14],
            local: [1, 2, 3],
        });
        assert_eq!(fill(&mut s), [0xc8, 0x14, 0x14, 0x80]);
        s.apply(PillCommand::Local);
        s.apply(PillCommand::Status("listening".into()));
        assert_eq!(fill(&mut s), [1, 2, 3, 0xff]);
        s.apply(PillCommand::Status("processing".into()));
        assert_eq!(fill(&mut s), [1, 2, 3, 0xff], "until the text is out");
        s.apply(PillCommand::Status("idle".into()));
        assert_eq!(fill(&mut s), [0xc8, 0x14, 0x14, 0x80]);
        // Wispr's own dictation after a local one.
        s.apply(PillCommand::Local);
        s.apply(PillCommand::Status("initializing".into()));
        assert_eq!(fill(&mut s), [0xc8, 0x14, 0x14, 0xff]);
    }

    #[test]
    fn push_to_talk_goes_through_wispr_states() {
        let mut s = state();
        assert_eq!(mode(&mut s), Mode::Resting);
        s.apply(PillCommand::Status("initializing".into()));
        assert_eq!(mode(&mut s), Mode::Initializing);
        s.apply(PillCommand::Status("listening".into()));
        assert_eq!(mode(&mut s), Mode::PushToTalk);
        s.apply(PillCommand::Status("stopping".into()));
        assert_eq!(mode(&mut s), Mode::Processing);
        s.apply(PillCommand::Status("idle".into()));
        assert_eq!(mode(&mut s), Mode::Resting);
    }

    #[test]
    fn bars_move_only_once_the_mic_is_active_while_recording() {
        let mut s = state();
        s.apply(PillCommand::Status("initializing".into()));
        s.apply(PillCommand::Mic(true));
        assert!(
            !s.frame(now(), &measure, None).animated,
            "dropped while initializing, as in Wispr"
        );
        s.apply(PillCommand::Status("listening".into()));
        assert!(
            !s.frame(now(), &measure, None).animated,
            "still dots until the first audio"
        );
        s.apply(PillCommand::Mic(true));
        s.apply(PillCommand::Level(1.0));
        let f = s.frame(now() + Duration::from_secs(1), &measure, None);
        assert!(f.animated);
        let tallest = f.shapes[1..].iter().map(|b| b.h).fold(0.0, f64::max);
        assert!(
            tallest > 2.0 * wave::BAR_BASE,
            "a loud voice makes tall bars"
        );
        s.apply(PillCommand::Silence(true));
        assert!(!s.frame(now(), &measure, None).animated);
    }

    #[test]
    fn hands_free_keeps_its_pill_and_its_buttons_work() {
        let mut s = state();
        s.apply(PillCommand::Status("initializing".into()));
        s.apply(PillCommand::Popo);
        s.apply(PillCommand::Status("listening".into()));
        let f = s.frame(now(), &measure, None);
        assert_eq!((f.mode, f.size), (Mode::HandsFree, (102.5, 30.0)));
        let (cancel, accept) = buttons();
        assert_eq!(s.click(cancel, 15.0), Some(BarEvent::Click("cancel")));
        assert_eq!(s.click(accept, 15.0), Some(BarEvent::Click("stop")));
        assert_eq!(s.click(HANDS_FREE.0 / 2.0, 15.0), None);
        // [cancel 18] 4 [waveform 46] 4 [accept 18], centred.
        assert!((accept - cancel - (18.0 + 4.0 + 46.0 + 4.0)).abs() < 1e-9);
        assert!((cancel - 9.0 - (HANDS_FREE.0 - 90.0) / 2.0).abs() < 1e-9);
    }

    #[test]
    fn rest_and_push_to_talk_clicks() {
        let mut s = state();
        mode(&mut s);
        assert_eq!(s.click(10.0, 4.0), Some(BarEvent::Click("start")));
        s.apply(PillCommand::Status("listening".into()));
        mode(&mut s);
        assert_eq!(s.click(10.0, 15.0), Some(BarEvent::Click("stop")));
        s.apply(PillCommand::Status("processing".into()));
        mode(&mut s);
        assert_eq!(s.click(10.0, 15.0), None);
    }

    #[test]
    fn errors_flash_then_rest() {
        let mut s = state();
        s.apply(PillCommand::Status("error".into()));
        assert_eq!(mode(&mut s), Mode::Error);
        let later = now() + Duration::from_millis(600);
        assert_eq!(s.frame(later, &measure, None).mode, Mode::Resting);
    }

    #[test]
    fn wispr_page_hides_the_bar() {
        let mut s = state();
        s.apply(PillCommand::Enabled(false));
        let f = s.frame(now(), &measure, None);
        assert_eq!(f.mode, Mode::Hidden);
        assert!(f.shapes.is_empty());
    }

    fn cancelled(s: &mut BarState) {
        s.apply(PillCommand::Notify {
            title: "Transcript cancelled".into(),
            actions: vec!["Undo".into()],
            timeout: Duration::from_secs(3),
            local: false,
        });
    }

    #[test]
    fn a_notification_replaces_the_bar_and_times_out() {
        let mut s = state();
        cancelled(&mut s);
        let t0 = now();
        let f = s.frame(t0, &measure, None);
        assert_eq!(f.mode, Mode::Notice);
        // 16 + 160 (title) + 16 + 10 + 32 (Undo) + 10 + 16
        assert_eq!(f.size, (260.0, 48.0));
        assert_eq!(f.texts[0].text, "Transcript cancelled");
        assert_eq!(f.texts[1].text, "Undo");
        let f = s.frame(t0 + Duration::from_millis(3100), &measure, None);
        assert_eq!(f.events, vec![BarEvent::NoticeClosed("timeout")]);
        assert_eq!(f.mode, Mode::Resting);
    }

    #[test]
    fn hovering_pauses_the_notification() {
        let mut s = state();
        cancelled(&mut s);
        let t0 = now();
        s.frame(t0, &measure, None);
        let f = s.frame(t0 + Duration::from_secs(5), &measure, Some((20.0, 20.0)));
        assert!(f.events.is_empty() && f.mode == Mode::Notice);
        let f = s.frame(t0 + Duration::from_secs(9), &measure, None);
        assert_eq!(f.events, vec![BarEvent::NoticeClosed("timeout")]);
    }

    #[test]
    fn undo_reports_the_action_shows_a_check_then_closes() {
        let mut s = state();
        cancelled(&mut s);
        s.frame(now(), &measure, None);
        // Undo sits at the right: x from 260 - 16 - 52 = 192 to 244.
        assert_eq!(s.click(100.0, 24.0), None, "the title is not a button");
        assert_eq!(s.click(210.0, 24.0), Some(BarEvent::NoticeAction(0)));
        assert_eq!(s.click(210.0, 24.0), None, "only once");
        let f = s.frame(now(), &measure, None);
        assert_eq!(f.texts.len(), 1, "the label became a check");
        let f = s.frame(now() + Duration::from_millis(700), &measure, None);
        assert_eq!(f.events, vec![BarEvent::NoticeClosed("action")]);
    }

    #[test]
    fn a_new_dictation_or_main_closes_the_notification() {
        let mut s = state();
        cancelled(&mut s);
        s.apply(PillCommand::Status("initializing".into()));
        assert_eq!(mode(&mut s), Mode::Initializing);
        cancelled(&mut s);
        s.apply(PillCommand::NotifyClear);
        assert_eq!(mode(&mut s), Mode::Initializing);
    }

    #[test]
    fn level_scale_follows_the_quietest_volume() {
        let mut s = LevelScale::new();
        // The first volume sets the floor: nothing to show yet.
        assert_eq!(s.level(-50.0), 0.0);
        assert!((s.level(-40.0) - 0.5).abs() < 1e-9);
        assert_eq!(s.level(-25.0), 1.0);
        // Silence lowers the floor, but not below -60 dB.
        assert_eq!(s.level(-200.0), 0.0);
        assert!((s.level(-50.0) - 0.5).abs() < 1e-9);
        assert_eq!(s.level(f64::NAN), 0.0);
    }

    #[test]
    fn viz_level_scale_gates_room_noise_and_keeps_speech_unclipped() {
        let mut s = VizLevelScale::new();
        assert_eq!(s.level(f64::NAN), 0.0);
        assert_eq!(s.level(f64::NEG_INFINITY), 0.0);
        assert_eq!(s.level(f64::INFINITY), 0.0);
        assert_eq!(s.level(-200.0), 0.0);
        assert_eq!(s.level(-100.0), 0.0);

        // Quiet ambient room noise (-58..-52 dB), including after brief -60 dB
        // dips, stays calm and below 0.12.
        for &db in &[-60.0, -58.0, -56.0, -55.0, -53.0, -52.0, -58.0, -52.0] {
            let v = s.level(db);
            assert!(v < 0.12, "quiet noise {db} dB produced {v}");
        }

        // Normal conversational speech (-32, -24, -16 dB) produces distinct,
        // strictly increasing unclipped values in 0.20..0.95 (never flat 1.0).
        let soft = s.level(-32.0);
        let medium = s.level(-24.0);
        let strong = s.level(-16.0);
        assert!(
            (0.20..=0.95).contains(&soft)
                && (0.20..=0.95).contains(&medium)
                && (0.20..=0.95).contains(&strong),
            "speech levels out of unclipped range: soft={soft}, medium={medium}, strong={strong}"
        );
        assert!(
            soft < medium && medium < strong && strong < 1.0,
            "speech levels must be strictly increasing and unclipped: {soft}, {medium}, {strong}"
        );

        // Loud shout (-2 dB) approaches 1.0; true clipping (0 dBFS) reaches 1.0.
        let shout = s.level(-2.0);
        assert!(shout > 0.90 && shout <= 1.0, "shout {shout}");
        assert_eq!(s.level(0.0), 1.0);
    }

    #[test]
    fn viz_level_scale_adapts_floor_in_noisy_room_and_decays_ceiling() {
        let mut s = VizLevelScale::new();
        // Sustained noisy room at -45 dB slowly raises floor (capped at -42 dB)
        // without collapsing dynamic range below 38 dB.
        for _ in 0..400 {
            let _ = s.level(-45.0);
        }
        assert!(s.floor <= -42.0 && s.floor > -50.0, "floor {}", s.floor);
        assert!(s.level(-45.0) < 0.06);
        let speech = s.level(-24.0);
        assert!(
            (0.20..=0.95).contains(&speech),
            "speech in noisy room: {speech}"
        );

        // Peak at -2 dB raises ceiling immediately, then decays slowly back
        // toward -15 dB during subsequent quieter audio.
        let _ = s.level(-2.0);
        assert!((s.ceiling - (-2.0)).abs() < 1e-9);
        for _ in 0..600 {
            let _ = s.level(-30.0);
        }
        assert!(s.ceiling < -10.0 && s.ceiling >= -15.0, "ceiling {}", s.ceiling);
    }

    #[test]
    fn levels_are_clamped_and_db_tolerated() {
        assert_eq!(normalize_level(0.5), 0.5);
        assert_eq!(normalize_level(3.0), 1.0);
        assert_eq!(normalize_level(f64::NAN), 0.0);
        assert!((normalize_level(-30.0) - 0.5).abs() < 1e-9);
        assert_eq!(normalize_level(-200.0), 0.0);
    }

    #[test]
    fn spinner_fades_within_range() {
        for i in 0..8 {
            for k in 0..200 {
                let a = spinner_alpha(k as f64 * 0.013, i);
                assert!((0.15..=0.88).contains(&a), "{a}");
            }
        }
    }

    #[test]
    fn compositing_matches_source_over() {
        assert_eq!(
            over([255, 255, 255, 255], [200, 0, 0, 255]),
            [255, 255, 255, 255]
        );
        assert_eq!(over([0, 0, 0, 0], [200, 0, 0, 255]), [200, 0, 0, 255]);
        let half = over([255, 255, 255, 0x66], [200, 20, 20, 255]);
        assert_eq!(half[3], 255);
        assert!(half[0] > 200 && half[1] > 20);
    }
}
