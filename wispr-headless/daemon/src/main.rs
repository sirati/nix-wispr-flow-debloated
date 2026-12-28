// Safe Rust, except the macOS modules that call C APIs: mic_mac.rs (objc2
// marks AVFoundation calls unsafe until they are reviewed upstream),
// hotkey/mac.rs and typing/mac.rs; each allows it (see their headers).
#![deny(unsafe_code)]
//! Stands in for Wispr Flow's hidden windows while they are not rendered:
//! records the microphone for its dictation and draws the speech indicator.
//! Spawned by the Electron shim (wispr-headless/shim.js), which speaks to it
//! in JSON lines on stdin/stdout. Exits when stdin closes.
//!
//! It can also watch the dictation shortcut itself (`--hotkey`, hotkey/)
//! and type text into the focused app (typing/), for dictation that does
//! not go through Wispr. `--hotkey-test` and `--type-test` try them out.

mod asr;
mod bar;
mod cloud;
mod control;
mod destination;
mod hotkey;
mod icon;
mod log;
#[cfg(target_os = "macos")]
mod mic_mac;
mod mics;
mod oklab;
#[cfg(target_os = "macos")]
mod pill_mac;
#[cfg(target_os = "linux")]
mod pill_x11;
mod protocol;
mod recorder;
mod resample;
#[cfg(target_os = "macos")]
mod sound_mac;
#[cfg(target_os = "linux")]
mod text;
mod typing;
mod wave;

#[cfg(target_os = "macos")]
use pill_mac as pill;
#[cfg(target_os = "linux")]
use pill_x11 as pill;

use std::io::{BufRead, Read, Write};
use std::process::{Command as Process, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bar::{BarEvent, PillCommand};
use control::{Action, Control};
use hotkey::Hotkey;
use protocol::{Backend, Command, Event};
use recorder::{Progress, Recording};

/// What the process is run for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// Wispr's recorder and bar, for the shim.
    Shim,
    /// Prints the keys and what the `--hotkey` bindings make of them.
    HotkeyTest,
    /// Types stdin into the focused app.
    TypeTest,
}

struct Config {
    run: Run,
    /// `--hotkey` bindings (hotkey/keys.rs).
    hotkeys: Vec<String>,
    typing: typing::Options,
    /// The capture command without its device (see `capture_for`).
    capture: Vec<String>,
    /// The input given on the command line (Nix's micTarget), which wins over
    /// the one Wispr would pick.
    target: Option<String>,
    device: String,
    player: Vec<String>,
    sounds: Option<String>,
    /// Played when a local dictation starts and when it stops recording:
    /// sounds of their own, so the key pressed can be heard.
    local_start_sound: Option<String>,
    local_stop_sound: Option<String>,
    /// Played when the dictation broker rejects a dictation for insufficient
    /// provider security or switches providers on a security boundary.
    security_warning_sound: Option<String>,
    /// Figtree for the bar's text (Linux; macOS uses its system font).
    fonts: Option<String>,
    /// Where dictations this process starts itself go (`dictate`), unless
    /// one says otherwise. Default: the local model if there is one.
    backend: Option<Backend>,
    /// The local model's settings (asr/mod.rs).
    asr_config: Option<String>,
    /// The bar's fill for Wispr and for the local model.
    fill: [u8; 3],
    local_fill: [u8; 3],
    /// Two presses of a hold shortcut this close make a hands-free dictation.
    double_press: Duration,
    /// The longest a local dictation records.
    max_dictation: Duration,
    /// The daemon's log file (log.rs); None: none.
    log_file: Option<std::path::PathBuf>,
    hotkey_source: HotkeySource,
}

/// Where `--hotkey` keys come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeySource {
    Keyboards,
    /// Tests: `key` commands on stdin.
    Stdin,
}

fn config() -> Config {
    let mut capture = vec![
        "pw-cat".into(),
        "--record".into(),
        "--raw".into(),
        "--rate".into(),
        "16000".into(),
        "--channels".into(),
        "1".into(),
        "--format".into(),
        "s16".into(),
        "--latency".into(),
        "20ms".into(),
        "--media-category".into(),
        "Capture".into(),
        "--media-role".into(),
        "Communication".into(),
    ];
    let mut device = "Default (PipeWire)".to_string();
    let mut player = vec!["pw-cat".into(), "--playback".into()];
    let mut sounds = None;
    let mut fonts = None;
    let mut target = None;
    let mut backend = None;
    let mut asr_config = None;
    let mut fill = bar::WISPR_FILL;
    let mut local_fill = bar::LOCAL_FILL;
    let mut local_start_sound = None;
    let mut local_stop_sound = None;
    let mut security_warning_sound = None;
    let mut run = Run::Shim;
    let mut hotkeys = Vec::new();
    let mut typing = typing::Options::default();
    let mut double_press = hotkey::DOUBLE_PRESS;
    let mut max_dictation = Duration::from_secs(600);
    let mut log_file = log::default_path();
    let mut hotkey_source = HotkeySource::Keyboards;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            // A dictation shortcut, e.g. RightAlt or toggle:RightAlt+Space;
            // may be given more than once.
            "--hotkey" => hotkeys.extend(args.next()),
            // auto, ime, keys or paste (typing/mod.rs).
            "--type-with" => {
                if let Some(m) = args.next() {
                    match typing::Method::parse(&m) {
                        Ok(m) => typing.method = m,
                        Err(e) => eprintln!("wispr-headless: --type-with {e}"),
                    }
                }
            }
            "--wl-copy" => typing.wl_copy = args.next(),
            "--hotkey-test" => run = Run::HotkeyTest,
            // Milliseconds between a tap and the second press that make a
            // hands-free dictation; 0 turns double presses off.
            "--double-press-ms" => {
                if let Some(ms) = args.next().and_then(|v| v.parse().ok()) {
                    double_press = Duration::from_millis(ms);
                }
            }
            "--max-dictation-seconds" => {
                if let Some(s) = args.next().and_then(|v| v.parse::<f64>().ok()) {
                    if s > 0.0 && s.is_finite() {
                        max_dictation = Duration::from_secs_f64(s);
                    }
                }
            }
            // "" for none.
            "--log-file" => log_file = args.next().filter(|f| !f.is_empty()).map(Into::into),
            // Tests: keys come as `key` commands on stdin.
            "--hotkey-source" => {
                if args.next().as_deref() == Some("stdin") {
                    hotkey_source = HotkeySource::Stdin;
                }
            }
            "--type-test" => run = Run::TypeTest,
            "--pw-cat" => {
                if let Some(p) = args.next() {
                    capture[0] = p.clone();
                    player[0] = p;
                }
            }
            "--target" => target = args.next(),
            "--sounds" => sounds = args.next(),
            "--font-dir" => fonts = args.next(),
            // "wispr" or "local".
            "--backend" => backend = args.next().as_deref().and_then(Backend::parse),
            "--asr-config" => asr_config = args.next().filter(|c| !c.is_empty()),
            // "#rrggbb".
            "--bar-color" => fill = args.next().and_then(|c| color(&c)).unwrap_or(fill),
            "--local-start-sound" => local_start_sound = args.next().filter(|p| !p.is_empty()),
            "--local-stop-sound" => local_stop_sound = args.next().filter(|p| !p.is_empty()),
            "--security-warning-sound" => {
                security_warning_sound = args.next().filter(|p| !p.is_empty())
            }
            "--local-bar-color" => {
                local_fill = args.next().and_then(|c| color(&c)).unwrap_or(local_fill)
            }
            // Any command that writes 16 kHz s16 mono PCM to stdout: ffmpeg on
            // macOS, a stand-in microphone in tests.
            "--capture-cmd" => {
                if let Some(c) = args.next() {
                    capture = c.split_whitespace().map(String::from).collect();
                    device = "test source".into();
                }
            }
            // What Wispr is told the device is called (after --capture-cmd).
            "--device-name" => {
                if let Some(d) = args.next() {
                    device = d;
                }
            }
            // A command that plays the WAV file given as its last argument.
            "--player-cmd" => {
                if let Some(c) = args.next() {
                    player = c.split_whitespace().map(String::from).collect();
                }
            }
            "--version" => {
                println!("wispr-headless {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => {}
        }
    }
    Config {
        run,
        hotkeys,
        typing,
        capture,
        target: target.filter(|t| !t.is_empty()),
        device,
        player,
        sounds,
        local_start_sound,
        local_stop_sound,
        security_warning_sound,
        fonts,
        backend,
        asr_config,
        fill,
        local_fill,
        double_press,
        max_dictation,
        log_file,
        hotkey_source,
    }
}

/// "#rrggbb" (or without "#") as red, green, blue.
fn color(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

/// The capture command for one recording, and the device name Wispr is told:
/// the input from the command line if given, else the one Wispr's ranking
/// picks (`chosen`), else the system default.
fn capture_for(cfg: &Config, chosen: Option<&mics::Native>) -> (Vec<String>, String) {
    let mut capture = cfg.capture.clone();
    let mut device = cfg.device.clone();
    let input = cfg
        .target
        .clone()
        .map(|t| (t.clone(), t))
        .or_else(|| chosen.map(|n| (n.id.clone(), n.name.clone())));
    match mics::Backend::of(&capture) {
        mics::Backend::PipeWire => {
            if let Some((id, name)) = input {
                capture.extend(["--target".into(), id]);
                device = name;
            }
            capture.push("-".into());
        }
        mics::Backend::AvFoundation => {
            if let Some((id, name)) = input {
                for arg in capture.iter_mut().filter(|a| *a == ":default") {
                    *arg = format!(":{id}");
                }
                device = name;
            }
        }
        mics::Backend::Fixed => {}
    }
    (capture, device)
}

/// Starts a recording of `chosen` (see `capture_for`). On macOS the daemon
/// captures the microphone itself, which starts sooner; the capture command
/// (ffmpeg) is the fallback.
fn start_recording(
    cfg: &Config,
    uuid: &str,
    chosen: Option<&mics::Native>,
    clock_ms: f64,
    out: &Out,
    ready: &mut Ready,
) -> Result<Recording, String> {
    let (capture, device) = capture_for(cfg, chosen);
    #[cfg(target_os = "macos")]
    if let Some(unit) = ready.prepare(cfg, chosen) {
        match Recording::start_native(uuid.to_string(), unit, device.clone(), clock_ms) {
            Ok(r) => return Ok(r),
            Err(_) => {
                // Perhaps the device went away: prepare afresh next time.
                ready.unit = None;
                out.send(&Event::Log {
                    msg: "native capture failed; using the capture command".into(),
                });
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (out, ready);
    Recording::start(uuid.to_string(), &capture, device, clock_ms)
}

/// A recording started ahead of Wispr's request (`early` in serve()).
fn start_early(
    cfg: &Config,
    chosen: Option<&mics::Native>,
    clock_ms: f64,
    out: &Out,
    ready: &mut Ready,
) -> Option<(Recording, Instant)> {
    start_recording(cfg, "", chosen, clock_ms, out, ready)
        .ok()
        .map(|r| (r, Instant::now()))
}

/// macOS: the input unit kept prepared (microphone off) for the input the
/// next recording will use, so starting it is all a dictation waits for.
#[derive(Default)]
struct Ready {
    #[cfg(target_os = "macos")]
    unit: Option<Arc<mic_mac::Prepared>>,
}

impl Ready {
    /// The unit for the input `capture_for` would pick, prepared if it is
    /// not yet (macOS with the AVFoundation capture command only).
    #[cfg(target_os = "macos")]
    fn prepare(
        &mut self,
        cfg: &Config,
        chosen: Option<&mics::Native>,
    ) -> Option<Arc<mic_mac::Prepared>> {
        if mics::Backend::of(&cfg.capture) != mics::Backend::AvFoundation {
            return None;
        }
        let input = cfg.target.as_deref().or(chosen.map(|n| n.id.as_str()));
        if !self
            .unit
            .as_ref()
            .is_some_and(|u| u.input.as_deref() == input)
        {
            self.unit = mic_mac::Prepared::new(input).ok().map(Arc::new);
        }
        self.unit.clone()
    }

    #[cfg(not(target_os = "macos"))]
    fn prepare(&mut self, _cfg: &Config, _chosen: Option<&mics::Native>) -> Option<()> {
        None
    }
}

/// How long an early start waits for Wispr's request to record.
const EARLY_START_PATIENCE: Duration = Duration::from_millis(500);

struct Out(Arc<Mutex<std::io::Stdout>>);

impl Out {
    fn send(&self, event: &Event) {
        if let Event::Log { msg } = event {
            log::write(msg);
        }
        let mut out = self.0.lock().expect("stdout lock poisoned");
        let _ = writeln!(out, "{}", protocol::encode(event));
        let _ = out.flush();
    }
}

fn play(cfg: &Config, name: &str, out: &Out) {
    let Some(dir) = &cfg.sounds else { return };
    let file = match name {
        "start" => "dictation-start.wav",
        "stop" => "dictation-stop.wav",
        "paste" => "paste.wav",
        "achievement" => "achievement.wav",
        "popo" => "popo-lock.wav",
        _ => return,
    };
    play_file(cfg, &format!("{dir}/{file}"), out);
}

fn play_file(cfg: &Config, path: &str, out: &Out) {
    #[cfg(target_os = "macos")]
    if sound_mac::uses_native(&cfg.player) && sound_mac::play(path) {
        return;
    }
    let (program, args) = match cfg.player.split_first() {
        Some(p) => p,
        None => return,
    };
    match Process::new(program)
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        // Reap the player when it exits; an unwaited child stays a zombie and
        // each sound would use up one of the user's process slots for good.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => out.send(&Event::Log {
            msg: format!("cannot play {path}: {e}"),
        }),
    }
}

/// A dictation transcribed here: its recording and its transcription.
struct Local {
    recording: Recording,
    dictation: asr::Dictation,
    /// The bar's level for this dictation's audio.
    level: bar::LevelScale,
    /// Unclipped dynamic level meter for DDP visualization frames.
    viz_level: bar::VizLevelScale,
    destination: destination::Session,
}

struct CloudCapture {
    recording: Recording,
    id: u64,
    hands_free: bool,
    level: bar::LevelScale,
    viz_level: bar::VizLevelScale,
    since: Instant,
}

struct SecurityHandoff {
    recording: Option<Recording>,
    buffered_pcm: Vec<u8>,
    hands_free: bool,
    ended: bool,
    deadline: Instant,
}

const SECURITY_HANDOFF_TIMEOUT: Duration = Duration::from_millis(1_500);
const SUPPRESS_SECURITY_REJECT_TTL: Duration = Duration::from_secs(5);
const SECURITY_NOTICE_TITLE: &str = "Blocked: secure provider required";
const SECURITY_NOTICE_FOR: Duration = Duration::from_secs(4);

fn play_security_warning(cfg: &Config, out: &Out) {
    if let Some(sound) = &cfg.security_warning_sound {
        play_file(cfg, sound, out);
    }
}

fn show_security_blocked_notice(
    local_notice: &mut Option<LocalNotice>,
    pill_tx: &mpsc::Sender<PillCommand>,
) {
    *local_notice = Some(LocalNotice {
        dictation: None,
        text: None,
    });
    let _ = pill_tx.send(PillCommand::Notify {
        title: SECURITY_NOTICE_TITLE.into(),
        actions: Vec::new(),
        timeout: SECURITY_NOTICE_FOR,
        local: false,
    });
}

#[allow(clippy::too_many_arguments)]
fn adopt_local_session(
    asr: &asr::Asr,
    recording: Recording,
    buffered_pcm: Vec<u8>,
    session: destination::Session,
    hands_free: bool,
    local: &mut Option<Local>,
    shown_destination: &mut Option<u64>,
    pill_tx: &mpsc::Sender<PillCommand>,
    pending: &mut std::collections::VecDeque<control::Input>,
) {
    let icon = session.icon();
    *shown_destination = Some(session.id);
    let _ = pill_tx.send(PillCommand::Destination(icon));
    let mut dictation = asr.start_with_live(Some(Arc::new(session.status_handle())));
    if !buffered_pcm.is_empty() {
        dictation.feed(&buffered_pcm);
    }
    *local = Some(Local {
        recording,
        dictation,
        level: bar::LevelScale::new(),
        viz_level: bar::VizLevelScale::new(),
        destination: session,
    });
    let _ = pill_tx.send(PillCommand::Local);
    let _ = pill_tx.send(PillCommand::Status("listening".into()));
    if hands_free {
        let _ = pill_tx.send(PillCommand::Popo);
    }
    let _ = pill_tx.send(PillCommand::Mic(true));
    pending.push_back(control::Input::SwitchToLocal { hands_free });
}

#[allow(clippy::too_many_arguments)]
fn cancel_cloud_job_for_security(
    id: u64,
    cloud: &mut cloud::Queue<destination::Session>,
    out: &Out,
    slot_pressed: &mut Option<(u64, Instant)>,
    cancelled_unbound: &mut Option<(u64, Instant)>,
    shown_destination: &mut Option<u64>,
    pill_tx: &mpsc::Sender<PillCommand>,
) {
    let was_active = cloud.active == Some(id);
    let was_external = cloud.jobs.get(&id).is_some_and(|j| j.external);
    let was_active_unbound =
        was_active && cloud.jobs.get(&id).is_some_and(|j| j.uuid.is_none() && !j.external);
    cloud.cancel(id);
    if was_active {
        out.send(&Event::Click {
            action: "cancel".into(),
        });
        if !was_external {
            out.send(&Event::WisprKey {
                action: "ptt".into(),
                down: false,
            });
        }
        if slot_pressed.is_some_and(|(jid, _)| jid == id) {
            *slot_pressed = None;
        }
        if was_active_unbound {
            *cancelled_unbound = Some((id, Instant::now() + Duration::from_millis(1_500)));
        }
    }
    if *shown_destination == Some(id) {
        *shown_destination = None;
        let _ = pill_tx.send(PillCommand::Destination(None));
    }
}

fn finish_cloud(
    capture: CloudCapture,
    cloud: &mut cloud::Queue<destination::Session>,
    clock_ms: f64,
) {
    let (rest, timing) = capture.recording.finish_retained(clock_ms);
    cloud.feed(capture.id, &rest);
    cloud.end(capture.id, timing);
    let code = if cloud.active == Some(capture.id) {
        dictation_api::status_codes::UPLOADING
    } else {
        dictation_api::status_codes::QUEUED
    };
    if let Some(destination) = cloud
        .jobs
        .get(&capture.id)
        .and_then(|j| j.destination.as_ref())
    {
        destination.processing_with(code);
    }
}

fn empty_cloud(cloud: &mut cloud::Queue<destination::Session>, id: u64, out: &Out) {
    if let Some(job) = cloud.jobs.get_mut(&id).filter(|job| !job.claimed) {
        job.cloud_empty = true;
        // A local attempt already in flight may still find words. Keep its
        // captured route until that attempt also returns an empty result.
        if !job.local_running {
            if let Some(destination) = job.destination.take() {
                destination.cancel_with(Some(dictation_api::ended_codes::NO_SPEECH), None);
            }
            cloud.cancel(id);
        }
        out.send(&Event::CloudEmpty { id });
    }
}

/// A native notice owns either an unfinished recording for Undo or completed
/// text for Copy, for either backend.
fn retain_cloud_event(cloud: &mut cloud::Queue<destination::Session>, id: u64, event: &Event) {
    use base64::Engine;
    match event {
        Event::Chunk { pcm, .. } => {
            if let Ok(pcm) = base64::engine::general_purpose::STANDARD.decode(pcm) {
                cloud.feed(id, &pcm);
            }
        }
        Event::Done { timing, .. } => {
            cloud.end(id, timing.clone());
            if let Some(destination) = cloud.jobs.get(&id).and_then(|j| j.destination.as_ref()) {
                destination.processing_with(dictation_api::status_codes::UPLOADING);
            }
        }
        _ => {}
    }
}

struct LocalNotice {
    dictation: Option<asr::Dictation>,
    text: Option<String>,
}

fn recover(
    text: String,
    local: bool,
    notice: &mut Option<LocalNotice>,
    pill: &mpsc::Sender<PillCommand>,
) {
    if text.trim().is_empty() {
        return;
    }
    *notice = Some(LocalNotice {
        dictation: None,
        text: Some(text),
    });
    let _ = pill.send(PillCommand::Notify {
        title: "Copy dictation?".into(),
        actions: vec!["Copy".into()],
        timeout: Duration::ZERO,
        local,
    });
}

/// How long the notice of a cancelled local dictation offers its Undo (the
/// bar holds it while the pointer is over it).
const UNDO_FOR: Duration = Duration::from_secs(5);

/// Stops a local dictation's recording; the rest of its audio goes to the
/// model.
fn stop_local(local: Local) -> (asr::Dictation, destination::Session) {
    let Local {
        recording,
        mut dictation,
        destination,
        ..
    } = local;
    dictation.feed(&recording.finish_pcm());
    (dictation, destination)
}

/// The text of a stopped local dictation comes back as
/// Command::Transcribed.
fn transcribe(
    (dictation, destination): (asr::Dictation, destination::Session),
    commands: &mpsc::Sender<Option<Command>>,
) {
    if dictation.is_loaded() {
        destination.processing_with(dictation_api::status_codes::TRANSCRIBING);
    } else {
        destination.processing_with(dictation_api::status_codes::MODEL_LOADING);
        let status = destination.status_handle();
        dictation.on_loaded(move || {
            status.processing_with(dictation_api::status_codes::TRANSCRIBING);
        });
    }
    let commands = commands.clone();
    std::thread::spawn(move || {
        let id = destination.id;
        let result = deliver_transcript(dictation.finish(), |text| {
            destination.complete_with_post_process(text, false, true)
        });
        let _ = commands.send(Some(Command::Transcribed {
            result,
            destination: id,
        }));
    });
}

fn deliver_transcript(
    result: Result<String, String>,
    deliver: impl FnOnce(&str) -> destination::Delivery,
) -> Result<(String, destination::Delivery), String> {
    result.map(|text| {
        let delivery = deliver(&text);
        (text, delivery)
    })
}

/// A thread that types the transcripts sent to it, in order (a paste on
/// macOS waits half a second to put the clipboard back).
fn typing_thread(
    cfg: &Config,
    out: &Out,
    commands: mpsc::Sender<Option<Command>>,
) -> Option<mpsc::Sender<(String, bool)>> {
    let log_out = Out(out.0.clone());
    let log: typing::Log = Arc::new(move |msg| log_out.send(&Event::Log { msg }));
    let mut typist = match typing::Typist::new(cfg.typing.clone(), log.clone()) {
        Ok(t) => t,
        Err(e) => {
            log(format!("transcripts will not be typed: {e}"));
            return None;
        }
    };
    let (tx, rx) = mpsc::channel::<(String, bool)>();
    std::thread::spawn(move || {
        for (text, submit) in rx {
            if let Err(e) = typist.type_transcript(&text, submit) {
                let _ = commands.send(Some(Command::InsertionFailed { text, error: e }));
            }
        }
    });
    Some(tx)
}

/// `--hotkey-test`: prints each key going down and up, by the name a
/// binding would use, and what the `--hotkey` bindings make of it. Without
/// bindings every device with keys is read, to find a key's name.
fn hotkey_test(cfg: &Config) -> ! {
    let bindings = hotkey::parse_bindings(&cfg.hotkeys).unwrap_or_else(|e| {
        eprintln!("wispr-headless: --hotkey {e}");
        std::process::exit(2)
    });
    let wanted: Vec<hotkey::Key> = if bindings.is_empty() {
        (1..0x300).collect()
    } else {
        bindings
            .iter()
            .flat_map(|b| b.keys.clone())
            .chain(hotkey::parse_key("Escape"))
            .collect()
    };
    let (tx, rx) = mpsc::channel();
    let log: hotkey::Log = Arc::new(|msg| eprintln!("{msg}"));
    if let Err(e) = hotkey::watch(&wanted, tx, log) {
        eprintln!("wispr-headless: {e}");
        std::process::exit(1);
    }
    let out = std::cell::RefCell::new(std::io::stdout().lock());
    let escape = hotkey::parse_key("Escape").ok();
    hotkey::drive(
        hotkey::Chord::new(bindings, hotkey::ARM)
            .double_press(cfg.double_press)
            .escape(escape),
        rx,
        |key, down| {
            let mut out = out.borrow_mut();
            let state = if down { "down" } else { "up" };
            let _ = writeln!(out, "{} {state}", hotkey::key_name(key));
            let _ = out.flush();
        },
        |events, binding| {
            let mut out = out.borrow_mut();
            for e in events {
                let _ = match &binding.backend {
                    Some(backend) => writeln!(out, "  {} {backend}", e.name()),
                    None => writeln!(out, "  {}", e.name()),
                };
            }
            let _ = out.flush();
        },
    );
    std::process::exit(1)
}

/// `--type-test`: types stdin (one final new line dropped) into whatever
/// has focus three seconds later (tests: WISPR_HEADLESS_TEST_TYPE_DELAY_MS).
fn type_test(cfg: &Config) -> ! {
    let mut text = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut text) {
        eprintln!("wispr-headless: stdin: {e}");
        std::process::exit(2);
    }
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let log: typing::Log = Arc::new(|msg| eprintln!("{msg}"));
    let mut typist = typing::Typist::new(cfg.typing.clone(), log).unwrap_or_else(|e| {
        eprintln!("wispr-headless: {e}");
        std::process::exit(1)
    });
    let delay = std::env::var("WISPR_HEADLESS_TEST_TYPE_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(3000);
    eprintln!("typing in {} seconds; focus a text field", delay / 1000);
    std::thread::sleep(Duration::from_millis(delay));
    match typist.type_text(text) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("wispr-headless: {e}");
            std::process::exit(1)
        }
    }
}

fn main() {
    let cfg = config();
    match cfg.run {
        Run::HotkeyTest => hotkey_test(&cfg),
        Run::TypeTest => type_test(&cfg),
        Run::Shim => {}
    }
    log::init(cfg.log_file.clone());
    let out = Out(Arc::new(Mutex::new(std::io::stdout())));

    // The flow bar keeps the main thread (AppKit needs it on macOS); commands
    // and the recorder run on their own, and the process ends with them.
    // There is one bar and only serve() tells it what to show.
    let (pill_tx, pill_rx) = mpsc::channel::<PillCommand>();
    let _ = pill_tx.send(PillCommand::Fills {
        wispr: cfg.fill,
        local: cfg.local_fill,
    });
    let fonts = cfg.fonts.clone();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Option<Command>>();
    let clicks = cmd_tx.clone();
    {
        let out = Out(out.0.clone());
        std::thread::spawn(move || {
            serve(&cfg, &out, &pill_tx, cmd_tx, cmd_rx);
            std::process::exit(0);
        });
    }
    let log_out = Out(out.0.clone());
    pill::run(
        pill_rx,
        fonts.as_deref(),
        move |msg| log_out.send(&Event::Log { msg }),
        move |e| match e {
            // The bar's buttons may be a local dictation's: serve() decides.
            BarEvent::Click(action) => {
                let _ = clicks.send(Some(Command::BarClick(action.to_string())));
            }
            // Notification results go straight to the shim.
            // The notice may be a cancelled local dictation's: serve()
            // decides.
            BarEvent::NoticeAction(index) => {
                let _ = clicks.send(Some(Command::NoticeAction { index }));
            }
            BarEvent::NoticeClosed(reason) => {
                let _ = clicks.send(Some(Command::NoticeClosed {
                    reason: reason.to_string(),
                }));
            }
            BarEvent::LocalAlternative(id) => {
                let _ = clicks.send(Some(Command::LocalAlternative { id }));
            }
        },
    );
    // The bar only stops once serve() is done and about to exit.
    loop {
        std::thread::park();
    }
}

/// What a batch of shortcut events means for control.rs: a press that is
/// at once hands-free (a double press, a toggle binding) is one start.
fn hotkey_inputs(events: &[Hotkey], backend: Backend) -> Vec<control::Input> {
    let mut inputs = Vec::new();
    let mut i = 0;
    while i < events.len() {
        inputs.push(match events[i] {
            Hotkey::Down => control::Input::Down(backend),
            Hotkey::Pressed => {
                let hands_free = events.get(i + 1) == Some(&Hotkey::HandsFree);
                i += usize::from(hands_free);
                control::Input::Start {
                    backend,
                    hands_free,
                }
            }
            Hotkey::HandsFree => control::Input::HandsFree,
            Hotkey::Released => control::Input::End,
            Hotkey::Cancelled => control::Input::Cancel,
        });
        i += 1;
    }
    inputs
}

/// How long a recording started ahead of a dictation may wait: for Wispr's
/// request after its dictation began, for the shortcut to decide whether a
/// press is a dictation (a hold or a double press), and for Wispr's request
/// after our shortcut pressed Wispr's.
const EARLY_FOR_WISPR: Duration = EARLY_START_PATIENCE;
const EARLY_FOR_SHORTCUT: Duration = Duration::from_secs(3);
const EARLY_FOR_WISPR_KEY: Duration = Duration::from_millis(1_500);

/// How long Wispr may take to ask to record a queued job after its key is
/// pressed (about 0.2 s, or a few seconds while Wispr starts its helper)
/// before the job counts as unanswered and the slot moves on.
const WISPR_ACCEPT_FOR: Duration = Duration::from_secs(10);
/// How long a Wispr status that is not about any job of ours (one left from
/// a dictation that already ended) may hold the queue back.
const UPSTREAM_STALE_FOR: Duration = Duration::from_secs(15);

fn serve(
    cfg: &Config,
    out: &Out,
    pill_tx: &mpsc::Sender<PillCommand>,
    cmd_tx: mpsc::Sender<Option<Command>>,
    cmd_rx: mpsc::Receiver<Option<Command>>,
) {
    let clock = Instant::now();
    let clock_ms = || clock.elapsed().as_secs_f64() * 1_000.0;
    let log = |msg: String| out.send(&Event::Log { msg });

    // Load cues before accepting a shortcut. Native playback avoids starting
    // afplay (and its audio setup) while local inference is busy.
    #[cfg(target_os = "macos")]
    if sound_mac::uses_native(&cfg.player) {
        let mut paths = Vec::new();
        if let Some(dir) = &cfg.sounds {
            for file in [
                "dictation-start.wav",
                "dictation-stop.wav",
                "paste.wav",
                "achievement.wav",
                "popo-lock.wav",
            ] {
                paths.push(format!("{dir}/{file}"));
            }
        }
        paths.extend(cfg.local_start_sound.iter().cloned());
        paths.extend(cfg.local_stop_sound.iter().cloned());
        paths.extend(cfg.security_warning_sound.iter().cloned());
        for path in sound_mac::prepare(paths) {
            log(format!(
                "cannot preload sound {path}; using configured player"
            ));
        }
    }

    // The system's inputs, listed in the background (ffmpeg takes a moment)
    // at start, when Wispr's ranking changes and after each recording, so a
    // start never waits for it.
    let mic_backend = mics::Backend::of(&cfg.capture);
    let inputs = Arc::new(Mutex::new(Vec::<mics::Native>::new()));
    let (relist, relist_rx) = mpsc::channel::<()>();
    if cfg.target.is_none() && mic_backend != mics::Backend::Fixed {
        let inputs = inputs.clone();
        let program = cfg.capture.first().cloned().unwrap_or_default();
        let done = cmd_tx.clone();
        std::thread::spawn(move || {
            while relist_rx.recv().is_ok() {
                while relist_rx.try_recv().is_ok() {}
                let found = mics::list(mic_backend, &program);
                *inputs.lock().expect("inputs lock poisoned") = found;
                // So the next recording's input gets prepared.
                if done.send(Some(Command::Relisted)).is_err() {
                    return;
                }
            }
        });
    }
    let _ = relist.send(());
    let mut ranked: Vec<mics::Ranked> = Vec::new();
    let mut ready = Ready::default();
    // Prepares for the input the next recording will use (macOS).
    let prepare = |ready: &mut Ready, ranked: &[mics::Ranked]| {
        let inputs = inputs.lock().expect("inputs lock poisoned");
        let _ = ready.prepare(cfg, mics::choose(ranked, &inputs));
    };
    prepare(&mut ready, &ranked);

    // Local transcription; Core ML prepares its caches in the background.
    let asr = cfg
        .asr_config
        .as_deref()
        .and_then(|path| match asr::Settings::load(path) {
            Ok(settings) => {
                let log_out = Out(out.0.clone());
                Some(asr::Asr::new(settings, move |msg| {
                    log_out.send(&Event::Log { msg })
                }))
            }
            Err(e) => {
                log(format!("no local transcription: {e}"));
                None
            }
        });
    let _ = pill_tx.send(PillCommand::LocalAvailable(asr.is_some()));
    let backend = cfg.backend.unwrap_or(if asr.is_some() {
        Backend::Local
    } else {
        Backend::Wispr
    });
    let internal = cmd_tx.clone();
    let broker = {
        let broker_tx = cmd_tx.clone();
        destination::BrokerClient::start(asr.is_some(), move |event| {
            let cmd = match event {
                destination::BrokerEvent::Destination { id, icon } => {
                    Command::Destination { id, icon }
                }
                destination::BrokerEvent::StartSession(start) => {
                    Command::BrokerStartSession(start)
                }
                destination::BrokerEvent::EndRequested { id, request_id } => {
                    Command::BrokerEndRequested { id, request_id }
                }
                destination::BrokerEvent::SessionEnded { id, code, message } => {
                    Command::BrokerSessionEnded { id, code, message }
                }
                destination::BrokerEvent::SecurityRejected {
                    id,
                    backend,
                    message,
                } => Command::BrokerSecurityRejected {
                    id,
                    backend,
                    message,
                },
            };
            let _ = broker_tx.send(Some(cmd));
        })
    };

    // Our own dictation shortcut (--hotkey). A hold records from the moment
    // it goes down, for whichever backend it turns out to be for; Wispr
    // adopts that recording as it does Early's.
    let mut shortcut: Option<hotkey::Control> = None;
    let mut hidden: Vec<u16> = Vec::new();
    if !cfg.hotkeys.is_empty() {
        let log_out = Out(out.0.clone());
        let hotkey_log: hotkey::Log = Arc::new(move |msg| log_out.send(&Event::Log { msg }));
        let to_serve = cmd_tx.clone();
        let started = hotkey::parse_bindings(&cfg.hotkeys).and_then(|bindings| {
            for b in &bindings {
                if let Some(name) = &b.backend {
                    Backend::parse(name).ok_or(format!("{name}: no such backend"))?;
                }
            }
            let for_wispr = |b: &hotkey::Binding| {
                b.backend
                    .as_deref()
                    .and_then(Backend::parse)
                    .unwrap_or(backend)
                    == Backend::Wispr
            };
            hidden = bindings
                .iter()
                .filter(|b| for_wispr(b))
                .flat_map(|b| b.keys.iter().filter_map(|&k| hotkey::wispr_code(k)))
                .collect();
            hidden.sort_unstable();
            hidden.dedup();
            let source = match cfg.hotkey_source {
                HotkeySource::Keyboards => hotkey::Source::Keyboards,
                HotkeySource::Stdin => hotkey::Source::Fed,
            };
            hotkey::spawn(
                bindings,
                cfg.double_press,
                source,
                move |events, binding| {
                    let b = binding
                        .backend
                        .as_deref()
                        .and_then(Backend::parse)
                        .unwrap_or(backend);
                    let names: Vec<&str> = events.iter().map(|e| e.name()).collect();
                    log::write(&format!("shortcut: {} ({b:?})", names.join(" ")));
                    let _ = to_serve.send(Some(Command::Hotkey(hotkey_inputs(events, b))));
                },
                hotkey_log.clone(),
            )
        });
        match started {
            Ok(control) => shortcut = Some(control),
            Err(e) => hotkey_log(format!("no dictation shortcut: {e}")),
        }
    }

    // Types what the local model heard; set up now, as a uinput keyboard
    // needs a moment before the compositor takes keys from it.
    let typist = asr
        .as_ref()
        .and_then(|_| typing_thread(cfg, out, internal.clone()));

    {
        let log_out = Out(out.0.clone());
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match protocol::parse(&line) {
                    Ok(c) => {
                        if cmd_tx.send(Some(c)).is_err() {
                            return;
                        }
                    }
                    Err(e) => log_out.send(&Event::Log {
                        msg: format!("bad command: {e}"),
                    }),
                }
            }
            let _ = cmd_tx.send(None);
        });
    }

    out.send(&Event::Ready);
    if shortcut.is_some() {
        out.send(&Event::HideKeys {
            keys: hidden.clone(),
        });
    }
    let mut ctl = Control::new(cfg.max_dictation);
    let mut recording: Option<Recording> = None;
    // Started ahead of a dictation: when Wispr's begins ("initializing"),
    // before it asks to record (about 25 ms later), or when our shortcut goes
    // down. Handed over with everything it heard, or dropped at its deadline.
    let mut early: Option<(Recording, Instant)> = None;
    // A dictation of our own that the local model transcribes.
    let mut local: Option<Local> = None;
    // The bar's notice is a cancelled local dictation's, not Wispr's.
    let mut local_notice: Option<LocalNotice> = None;
    let mut shown_destination = None;
    let mut pending_session: Option<destination::Session> = None;
    let mut cloud = cloud::Queue::<destination::Session>::default();
    let mut cloud_capture: Option<CloudCapture> = None;
    let mut security_handoff: Option<SecurityHandoff> = None;
    let mut suppressed_security_reject: Option<(u64, Instant)> = None;
    let mut suppress_next_local_start_sound = false;
    let mut cancelled_unbound: Option<(u64, Instant)> = None;
    let mut upstream_busy = false;
    // Wispr's last status while no job of ours had the slot, and when.
    let mut upstream_status = (String::from("idle"), Instant::now());
    // The job whose key was pressed for Wispr, until Wispr asks to record it.
    let mut slot_pressed: Option<(u64, Instant)> = None;
    let accept_for = std::env::var("WISPR_HEADLESS_TEST_ACCEPT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(WISPR_ACCEPT_FOR);
    let mut local_processing = std::collections::BTreeMap::<u64, Option<Arc<icon::Icon>>>::new();
    let chosen = |ranked: &[mics::Ranked]| {
        let inputs = inputs.lock().expect("inputs lock poisoned");
        mics::choose(ranked, &inputs).cloned()
    };
    // What control.rs is told; its answers may tell it more.
    let mut pending: std::collections::VecDeque<control::Input> = Default::default();
    loop {
        let wait = if recording.is_some()
            || local.is_some()
            || cloud_capture.is_some()
            || security_handoff.is_some()
        {
            Duration::from_millis(5)
        } else if early.is_some() || cancelled_unbound.is_some() {
            Duration::from_millis(25)
        } else if !cloud.jobs.is_empty() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(3600)
        };
        // Wispr's bar status, for the bar if its dictation has it.
        let mut forward: Option<PillCommand> = None;
        let command = cmd_rx.recv_timeout(wait);
        match command {
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Some(Command::Start { uuid })) => {
                if let Some(id) = cloud.bind(uuid.clone()) {
                    if let Some((_, at)) = slot_pressed.take().filter(|(job, _)| *job == id) {
                        let after = at.elapsed().as_secs_f64();
                        if after >= 1.0 {
                            log(format!("Wispr took job {id} after {after:.1} s"));
                        }
                    }
                    out.send(&Event::Started { uuid });
                    if cloud.jobs[&id].cancelled {
                        out.send(&Event::Click {
                            action: "cancel".into(),
                        });
                    }
                    for event in cloud.events() {
                        out.send(&event);
                    }
                    continue;
                }
                let before = ctl.describe();
                let mut refused = cloud_capture.is_some() || security_handoff.is_some();
                for a in ctl.input(control::Input::WisprStart, Instant::now()) {
                    refused |= a == Action::RefuseWisprStart;
                }
                if refused {
                    log(format!("Wispr asked to record while {before}: refused"));
                    out.send(&Event::MicFailed {
                        uuid,
                        error: "the microphone is taken by a local dictation".into(),
                    });
                } else {
                    // A new start replaces an unfinished recording, as Wispr's
                    // Hub does.
                    if let Some(old) = recording.take() {
                        for e in old.stop(clock_ms()) {
                            out.send(&e);
                        }
                    }
                    let started = match early.take() {
                        Some((mut r, _)) => {
                            r.adopt(uuid.clone());
                            Ok(r)
                        }
                        None => {
                            let mic = chosen(&ranked);
                            start_recording(cfg, &uuid, mic.as_ref(), clock_ms(), out, &mut ready)
                        }
                    };
                    match started {
                        Ok(r) => {
                            let destination = broker.begin(Backend::Wispr);
                            let id = destination.id;
                            if let Some(active_id) = cloud.active {
                                if let Some(job) = cloud
                                    .jobs
                                    .get_mut(&active_id)
                                    .filter(|j| j.local_empty && !j.claimed)
                                {
                                    if let Some(dest) = job.destination.take() {
                                        dest.cancel_with(
                                            Some(dictation_api::ended_codes::NO_SPEECH),
                                            None,
                                        );
                                    }
                                }
                            }
                            cloud.available();
                            shown_destination = Some(id);
                            let _ = pill_tx.send(PillCommand::Destination(None));
                            cloud.add(id, destination);
                            cloud.external(id, uuid.clone());
                            out.send(&Event::CloudStart { id });
                            out.send(&Event::Started { uuid });
                            let _ = pill_tx.send(PillCommand::Status("listening".into()));
                            let _ = pill_tx.send(PillCommand::Mic(true));
                            recording = Some(r);
                            pending.push_back(control::Input::WisprStatus("listening".into()));
                        }
                        Err(error) => out.send(&Event::MicFailed { uuid, error }),
                    }
                }
            }
            Ok(Some(Command::Stop)) => {
                if cloud
                    .active
                    .is_some_and(|id| !cloud.jobs.get(&id).is_some_and(|j| j.external))
                {
                    if cloud_capture
                        .as_ref()
                        .is_some_and(|c| Some(c.id) == cloud.active)
                    {
                        let capture = cloud_capture.take().unwrap();
                        finish_cloud(capture, &mut cloud, clock_ms());
                        pending.push_back(control::Input::CloudStopped);
                    }
                    for event in cloud.events() {
                        out.send(&event);
                    }
                    if let Some(event) = cloud.stop() {
                        out.send(&event);
                    }
                } else if let Some(r) = recording.take() {
                    let id = cloud.id_for(r.uuid());
                    for e in r.stop(clock_ms()) {
                        if let Some(id) = id {
                            retain_cloud_event(&mut cloud, id, &e);
                        }
                        out.send(&e);
                    }
                    pending.push_back(control::Input::CloudStopped);
                }
                let _ = relist.send(());
            }
            Ok(Some(Command::Mics { ranked: r })) => {
                ranked = r;
                let _ = relist.send(());
            }
            Ok(Some(Command::Relisted)) => {
                if recording.is_none()
                    && local.is_none()
                    && cloud_capture.is_none()
                    && security_handoff.is_none()
                {
                    prepare(&mut ready, &ranked);
                }
            }
            // Wispr's own shortcut went down (the shim saw it): start ahead
            // of Wispr's request.
            Ok(Some(Command::Early)) => {
                if recording.is_none()
                    && early.is_none()
                    && local.is_none()
                    && cloud_capture.is_none()
                    && security_handoff.is_none()
                    && !ctl.busy()
                {
                    let mic = chosen(&ranked);
                    early = start_early(cfg, mic.as_ref(), clock_ms(), out, &mut ready)
                        .map(|(r, at)| (r, at + EARLY_FOR_WISPR));
                }
            }
            Ok(Some(Command::EarlyCancel)) => {
                if !ctl.busy() {
                    early = None;
                }
            }
            Ok(Some(Command::Status { value })) => {
                if cloud.active.is_none() {
                    upstream_status = (value.clone(), Instant::now());
                    if matches!(
                        value.as_str(),
                        "initializing"
                            | "listening"
                            | "stopping"
                            | "processing"
                            | "retrying"
                            | "error"
                    ) {
                        upstream_busy = true;
                    } else if matches!(value.as_str(), "idle" | "dismissed") {
                        upstream_busy = false;
                    }
                    if value == "initializing"
                        && recording.is_none()
                        && early.is_none()
                        && local.is_none()
                    {
                        let mic = chosen(&ranked);
                        early = start_early(cfg, mic.as_ref(), clock_ms(), out, &mut ready)
                            .map(|(r, at)| (r, at + EARLY_FOR_WISPR));
                    }
                    if matches!(value.as_str(), "idle" | "dismissed" | "error") && !ctl.busy() {
                        early = None;
                    }
                    pending.push_back(control::Input::WisprStatus(value.clone()));
                    // After control.rs heard it: Wispr's start takes the bar.
                    forward = Some(PillCommand::Status(value));
                }
            }
            Ok(Some(Command::Popo)) => {
                if recording.is_some() {
                    pending.push_back(control::Input::WisprPopo);
                    forward = Some(PillCommand::Popo);
                }
            }
            // Wispr's indicator: only while its dictation has the bar.
            Ok(Some(Command::Level { value })) => {
                if let Some(r) = recording.as_ref() {
                    if let Some(destination) = cloud
                        .id_for(r.uuid())
                        .and_then(|id| cloud.jobs.get(&id))
                        .and_then(|job| job.destination.as_ref())
                    {
                        destination.level(value);
                    }
                }
                if ctl.wispr_owns_bar()
                    && cloud_capture.is_none()
                    && local.is_none()
                    && security_handoff.is_none()
                {
                    let _ = pill_tx.send(PillCommand::Level(value));
                }
            }
            Ok(Some(Command::Mic { active })) => {
                if ctl.wispr_owns_bar()
                    && cloud_capture.is_none()
                    && local.is_none()
                    && security_handoff.is_none()
                {
                    let _ = pill_tx.send(PillCommand::Mic(active));
                }
            }
            Ok(Some(Command::Silence { value })) => {
                if let Some(r) = recording.as_ref() {
                    if let Some(destination) = cloud
                        .id_for(r.uuid())
                        .and_then(|id| cloud.jobs.get(&id))
                        .and_then(|job| job.destination.as_ref())
                    {
                        destination.status(dictation_api::ProviderStatus {
                            phase: dictation_api::SessionPhase::Capturing,
                            state: if value {
                                dictation_api::status_states::DEGRADED
                            } else {
                                dictation_api::status_states::OK
                            }
                            .into(),
                            code: value.then(|| dictation_api::status_codes::MIC_SILENT.into()),
                            retry_after_ms: None,
                            message: None,
                        });
                    }
                }
                if ctl.wispr_owns_bar()
                    && cloud_capture.is_none()
                    && local.is_none()
                    && security_handoff.is_none()
                {
                    let _ = pill_tx.send(PillCommand::Silence(value));
                }
            }
            Ok(Some(Command::Commanding { active })) => {
                if ctl.wispr_owns_bar()
                    && cloud_capture.is_none()
                    && local.is_none()
                    && security_handoff.is_none()
                {
                    let _ = pill_tx.send(PillCommand::CommandMode(active));
                }
            }
            Ok(Some(Command::Indicator { state })) => {
                if ctl.wispr_owns_bar()
                    && cloud_capture.is_none()
                    && local.is_none()
                    && security_handoff.is_none()
                {
                    let _ = pill_tx.send(PillCommand::Indicator(state));
                }
            }
            Ok(Some(Command::Pill { enabled })) => {
                let _ = pill_tx.send(PillCommand::Enabled(enabled));
            }
            Ok(Some(Command::Sound { name })) => play(cfg, &name, out),
            Ok(Some(Command::Bar { visible })) => {
                let _ = pill_tx.send(PillCommand::RestingBar(visible));
            }
            Ok(Some(Command::MicNotice { label })) => {
                let _ = pill_tx.send(PillCommand::MicNotice(label));
            }
            Ok(Some(Command::Notify {
                title,
                actions,
                timeout,
            })) => {
                // Wispr's notice takes the bar's place.
                local_notice = None;
                let _ = pill_tx.send(PillCommand::Notify {
                    title,
                    actions,
                    timeout: Duration::from_secs_f64(timeout.max(0.0) / 1000.0),
                    local: false,
                });
            }
            Ok(Some(Command::NotifyClear)) => {
                if local_notice.is_none() {
                    let _ = pill_tx.send(PillCommand::NotifyClear);
                }
            }
            Ok(Some(Command::Recover { text, local })) => {
                recover(text, local, &mut local_notice, pill_tx);
            }
            Ok(Some(Command::TypeTranscript { text, submit })) => {
                if let Some(typist) = &typist {
                    if let Err(error) = typist.send((text, submit)) {
                        recover(error.0 .0, true, &mut local_notice, pill_tx);
                    }
                } else {
                    recover(text, true, &mut local_notice, pill_tx);
                }
            }
            Ok(Some(Command::InsertionFailed { text, error })) => {
                log(format!("inserting local dictation failed: {error}"));
                recover(text, true, &mut local_notice, pill_tx);
            }
            Ok(Some(Command::NoticeAction { index })) => match &local_notice {
                Some(n) => {
                    if n.dictation.is_some() {
                        pending.push_back(control::Input::Undo);
                    } else if index == 0 {
                        if let Some(text) = &n.text {
                            out.send(&Event::CopyTranscript { text: text.clone() });
                        }
                    }
                }
                None => out.send(&Event::NoticeAction { index }),
            },
            Ok(Some(Command::NoticeClosed { reason })) => {
                if local_notice.take().is_none() {
                    out.send(&Event::NoticeClosed { reason });
                }
            }
            Ok(Some(Command::Key { key, down })) => {
                if let (Some(s), HotkeySource::Stdin) = (&shortcut, cfg.hotkey_source) {
                    s.key(key, down);
                }
            }
            Ok(Some(Command::Hotkey(inputs))) => pending.extend(inputs),
            Ok(Some(Command::BarClick(action))) => {
                pending.push_back(match (
                    action.as_str(),
                    cloud_capture.is_some() || security_handoff.is_some(),
                ) {
                    ("startLocal", false) if asr.is_some() => control::Input::Start {
                        backend: Backend::Local,
                        hands_free: true,
                    },
                    ("start", false) => control::Input::Start {
                        backend: Backend::Wispr,
                        hands_free: true,
                    },
                    ("stop", true) => control::Input::End,
                    ("cancel", true) => control::Input::Cancel,
                    _ => control::Input::BarClick(action),
                });
            }
            Ok(Some(Command::Dictate {
                backend: wanted,
                hands_free,
            })) => {
                pending.push_back(control::Input::Start {
                    backend: wanted.unwrap_or(backend),
                    hands_free,
                });
            }
            Ok(Some(Command::DictateEnd)) => pending.push_back(control::Input::End),
            Ok(Some(Command::DictateCancel)) => pending.push_back(control::Input::Cancel),
            Ok(Some(Command::Destination { id, icon })) => {
                if let Some(job) = cloud.jobs.get_mut(&id) {
                    job.icon = icon.clone();
                }
                if let Some(shown) = local_processing.get_mut(&id) {
                    *shown = icon.clone();
                }
                if shown_destination == Some(id) {
                    let _ = pill_tx.send(PillCommand::Destination(icon));
                }
            }
            Ok(Some(Command::BrokerStartSession(incoming))) => {
                let is_security_switch = incoming.reason.as_deref()
                    == Some(dictation_api::start_reasons::SECURITY_SWITCH);
                if is_security_switch
                    && incoming.backend == Backend::Local
                    && security_handoff.is_some()
                {
                    // Ordering 3: completes a pending handoff (warning sound already played).
                    let handoff = security_handoff.take().unwrap();
                    let Some(asr) = asr.as_ref() else {
                        incoming.reject("no local model");
                        let _ = pill_tx.send(PillCommand::Mic(false));
                        let _ = pill_tx.send(PillCommand::Status("idle".into()));
                        pending.push_back(control::Input::RemoteCancel);
                        show_security_blocked_notice(&mut local_notice, pill_tx);
                        let _ = relist.send(());
                        continue;
                    };
                    match incoming.accept() {
                        Ok(session) => {
                            if handoff.ended {
                                let icon = session.icon();
                                local_processing.insert(session.id, icon.clone());
                                shown_destination = Some(session.id);
                                let _ = pill_tx.send(PillCommand::Destination(icon));
                                let _ = pill_tx.send(PillCommand::Local);
                                let mut dictation = asr
                                    .start_with_live(Some(Arc::new(session.status_handle())));
                                if !handoff.buffered_pcm.is_empty() {
                                    dictation.feed(&handoff.buffered_pcm);
                                }
                                transcribe((dictation, session), &internal);
                                pending.push_back(control::Input::SwitchToLocal {
                                    hands_free: handoff.hands_free,
                                });
                                pending.push_back(control::Input::End);
                                let _ = relist.send(());
                            } else if let Some(rec) = handoff.recording {
                                adopt_local_session(
                                    asr,
                                    rec,
                                    handoff.buffered_pcm,
                                    session,
                                    handoff.hands_free,
                                    &mut local,
                                    &mut shown_destination,
                                    pill_tx,
                                    &mut pending,
                                );
                            } else {
                                session.cancel_with(
                                    Some(dictation_api::ended_codes::ERROR),
                                    Some("microphone stopped during security handoff".into()),
                                );
                                let _ = pill_tx.send(PillCommand::Mic(false));
                                let _ = pill_tx.send(PillCommand::Status("idle".into()));
                                pending.push_back(control::Input::RemoteCancel);
                                show_security_blocked_notice(&mut local_notice, pill_tx);
                                let _ = relist.send(());
                            }
                        }
                        Err(error) => {
                            log(format!("broker security_switch start_result failed: {error}"));
                            let _ = pill_tx.send(PillCommand::Mic(false));
                            let _ = pill_tx.send(PillCommand::Status("idle".into()));
                            pending.push_back(control::Input::RemoteCancel);
                            show_security_blocked_notice(&mut local_notice, pill_tx);
                            let _ = relist.send(());
                        }
                    }
                } else if is_security_switch
                    && incoming.backend == Backend::Local
                    && (cloud_capture.is_some() || recording.is_some())
                {
                    // Ordering 2: security_switch arrived before BrokerSecurityRejected(Wispr).
                    let Some(asr) = asr.as_ref() else {
                        incoming.reject("no local model");
                        continue;
                    };
                    match incoming.accept() {
                        Ok(session) => {
                            play_security_warning(cfg, out);
                            if let Some(mut capture) = cloud_capture.take() {
                                let old_id = capture.id;
                                suppressed_security_reject =
                                    Some((old_id, Instant::now() + SUPPRESS_SECURITY_REJECT_TTL));
                                let mut buffered_pcm = cloud
                                    .jobs
                                    .get_mut(&old_id)
                                    .map(|j| std::mem::take(&mut j.audio))
                                    .unwrap_or_default();
                                if let Ok(more) = capture.recording.poll_pcm(Duration::ZERO) {
                                    buffered_pcm.extend_from_slice(&more);
                                }
                                cancel_cloud_job_for_security(
                                    old_id,
                                    &mut cloud,
                                    out,
                                    &mut slot_pressed,
                                    &mut cancelled_unbound,
                                    &mut shown_destination,
                                    pill_tx,
                                );
                                adopt_local_session(
                                    asr,
                                    capture.recording,
                                    buffered_pcm,
                                    session,
                                    capture.hands_free,
                                    &mut local,
                                    &mut shown_destination,
                                    pill_tx,
                                    &mut pending,
                                );
                            } else if let Some(mut r) = recording.take() {
                                let old_id = cloud.id_for(r.uuid());
                                let mut buffered_pcm = old_id
                                    .and_then(|id| cloud.jobs.get_mut(&id))
                                    .map(|j| std::mem::take(&mut j.audio))
                                    .unwrap_or_default();
                                buffered_pcm.extend_from_slice(&r.take_pending_pcm());
                                if let Ok(more) = r.poll_pcm(Duration::ZERO) {
                                    buffered_pcm.extend_from_slice(&more);
                                }
                                if let Some(old_id) = old_id {
                                    suppressed_security_reject = Some((
                                        old_id,
                                        Instant::now() + SUPPRESS_SECURITY_REJECT_TTL,
                                    ));
                                    cancel_cloud_job_for_security(
                                        old_id,
                                        &mut cloud,
                                        out,
                                        &mut slot_pressed,
                                        &mut cancelled_unbound,
                                        &mut shown_destination,
                                        pill_tx,
                                    );
                                } else {
                                    out.send(&Event::Click {
                                        action: "cancel".into(),
                                    });
                                }
                                adopt_local_session(
                                    asr,
                                    r,
                                    buffered_pcm,
                                    session,
                                    true,
                                    &mut local,
                                    &mut shown_destination,
                                    pill_tx,
                                    &mut pending,
                                );
                            }
                        }
                        Err(error) => {
                            log(format!("broker security_switch start_result failed: {error}"));
                        }
                    }
                } else if !ctl.can_start()
                    || local.is_some()
                    || cloud_capture.is_some()
                    || recording.is_some()
                    || security_handoff.is_some()
                {
                    incoming.reject("already recording");
                } else {
                    // Ordering 4 (idle security_switch) or normal Broker start_session.
                    let target_backend = incoming.backend;
                    if is_security_switch {
                        play_security_warning(cfg, out);
                    }
                    if target_backend == Backend::Local && asr.is_none() {
                        incoming.reject("no local model");
                    } else {
                        match incoming.accept() {
                            Ok(session) => {
                                pending_session = Some(session);
                                if is_security_switch && target_backend == Backend::Local {
                                    suppress_next_local_start_sound = true;
                                }
                                pending.push_back(control::Input::Start {
                                    backend: target_backend,
                                    hands_free: true,
                                });
                            }
                            Err(error) => {
                                log(format!("broker start_result failed: {error}"));
                            }
                        }
                    }
                }
            }
            Ok(Some(Command::BrokerSecurityRejected {
                id,
                backend: rejected_backend,
                message,
            })) => {
                if let Some((sup_id, until)) = suppressed_security_reject {
                    if Instant::now() > until {
                        suppressed_security_reject = None;
                    } else if sup_id == id {
                        suppressed_security_reject = None;
                        continue;
                    }
                }
                log(format!(
                    "broker rejected session {id} ({rejected_backend:?}) for insufficient security{}",
                    message
                        .as_deref()
                        .map(|m| format!(": {m}"))
                        .unwrap_or_default()
                ));
                play_security_warning(cfg, out);
                match rejected_backend {
                    Backend::Local => {
                        if local.as_ref().is_some_and(|l| l.destination.id == id) {
                            pending.push_back(control::Input::RemoteCancel);
                        }
                        if shown_destination == Some(id) {
                            shown_destination = None;
                            let _ = pill_tx.send(PillCommand::Destination(None));
                        }
                        show_security_blocked_notice(&mut local_notice, pill_tx);
                    }
                    Backend::Wispr => {
                        if cloud_capture.as_ref().is_some_and(|c| c.id == id) {
                            let mut capture = cloud_capture.take().unwrap();
                            let mut buffered_pcm = cloud
                                .jobs
                                .get_mut(&id)
                                .map(|j| std::mem::take(&mut j.audio))
                                .unwrap_or_default();
                            if let Ok(more) = capture.recording.poll_pcm(Duration::ZERO) {
                                buffered_pcm.extend_from_slice(&more);
                            }
                            cancel_cloud_job_for_security(
                                id,
                                &mut cloud,
                                out,
                                &mut slot_pressed,
                                &mut cancelled_unbound,
                                &mut shown_destination,
                                pill_tx,
                            );
                            if asr.is_some() {
                                security_handoff = Some(SecurityHandoff {
                                    recording: Some(capture.recording),
                                    buffered_pcm,
                                    hands_free: capture.hands_free,
                                    ended: false,
                                    deadline: Instant::now() + SECURITY_HANDOFF_TIMEOUT,
                                });
                            } else {
                                drop(capture.recording);
                                let _ = pill_tx.send(PillCommand::Mic(false));
                                let _ = pill_tx.send(PillCommand::Status("idle".into()));
                                pending.push_back(control::Input::RemoteCancel);
                                show_security_blocked_notice(&mut local_notice, pill_tx);
                                let _ = relist.send(());
                            }
                        } else if recording.as_ref().and_then(|r| cloud.id_for(r.uuid()))
                            == Some(id)
                        {
                            let mut r = recording.take().unwrap();
                            let mut buffered_pcm = cloud
                                .jobs
                                .get_mut(&id)
                                .map(|j| std::mem::take(&mut j.audio))
                                .unwrap_or_default();
                            buffered_pcm.extend_from_slice(&r.take_pending_pcm());
                            if let Ok(more) = r.poll_pcm(Duration::ZERO) {
                                buffered_pcm.extend_from_slice(&more);
                            }
                            cancel_cloud_job_for_security(
                                id,
                                &mut cloud,
                                out,
                                &mut slot_pressed,
                                &mut cancelled_unbound,
                                &mut shown_destination,
                                pill_tx,
                            );
                            if asr.is_some() {
                                security_handoff = Some(SecurityHandoff {
                                    recording: Some(r),
                                    buffered_pcm,
                                    hands_free: true,
                                    ended: false,
                                    deadline: Instant::now() + SECURITY_HANDOFF_TIMEOUT,
                                });
                            } else {
                                drop(r);
                                let _ = pill_tx.send(PillCommand::Mic(false));
                                let _ = pill_tx.send(PillCommand::Status("idle".into()));
                                pending.push_back(control::Input::RemoteCancel);
                                show_security_blocked_notice(&mut local_notice, pill_tx);
                                let _ = relist.send(());
                            }
                        } else if cloud.jobs.contains_key(&id) {
                            cancel_cloud_job_for_security(
                                id,
                                &mut cloud,
                                out,
                                &mut slot_pressed,
                                &mut cancelled_unbound,
                                &mut shown_destination,
                                pill_tx,
                            );
                            show_security_blocked_notice(&mut local_notice, pill_tx);
                        } else {
                            if shown_destination == Some(id) {
                                shown_destination = None;
                                let _ = pill_tx.send(PillCommand::Destination(None));
                            }
                            show_security_blocked_notice(&mut local_notice, pill_tx);
                        }
                    }
                }
            }
            Ok(Some(Command::BrokerEndRequested { id, request_id })) => {
                let active_id = local
                    .as_ref()
                    .map(|l| l.destination.id)
                    .or_else(|| cloud_capture.as_ref().map(|c| c.id))
                    .or_else(|| recording.as_ref().and_then(|r| cloud.id_for(r.uuid())));
                if active_id != Some(id) {
                    // Capture already ended on our side (status(processing) or
                    // cancel is already queued) or belongs to another session.
                    continue;
                }
                match ctl.capture_mode() {
                    control::CaptureMode::PttHeld => {
                        let _ = broker.resolve_end(
                            id,
                            request_id,
                            false,
                            Some(dictation_api::end_reject_codes::USER_CONTINUING),
                            Some("Push-to-talk key is still held"),
                        );
                    }
                    control::CaptureMode::HandsFree => {
                        // RFC §7.4: stop capture ONLY if resolve_end(accepted: true) succeeds.
                        match broker.resolve_end(id, request_id, true, None, None) {
                            Ok(()) => {
                                pending.push_back(control::Input::RemoteEnd);
                            }
                            Err(error) => {
                                log(format!("broker resolve_end rejected: {error}"));
                            }
                        }
                    }
                    control::CaptureMode::None => {
                        let _ = broker.resolve_end(
                            id,
                            request_id,
                            false,
                            Some(dictation_api::end_reject_codes::BUSY),
                            Some("No active capture"),
                        );
                    }
                }
            }
            Ok(Some(Command::BrokerSessionEnded { id, code, message })) => {
                log(format!(
                    "broker ended session {id} ({code}){}",
                    message
                        .as_deref()
                        .map(|m| format!(": {m}"))
                        .unwrap_or_default()
                ));
                let active_id = local
                    .as_ref()
                    .map(|l| l.destination.id)
                    .or_else(|| cloud_capture.as_ref().map(|c| c.id))
                    .or_else(|| recording.as_ref().and_then(|r| cloud.id_for(r.uuid())));
                if active_id == Some(id) {
                    pending.push_back(control::Input::RemoteCancel);
                }
            }
            Ok(Some(Command::CloudTranscript {
                request,
                uuid,
                text,
                submit,
            })) => {
                let managed = cloud.id_for(&uuid);
                let empty_without_submit = text.trim().is_empty() && !submit;
                if empty_without_submit || cloud.handled(&uuid) {
                    if empty_without_submit && !cloud.handled(&uuid) {
                        if let Some(id) = managed {
                            empty_cloud(&mut cloud, id, out);
                        }
                    }
                    out.send(&Event::CloudDelivery {
                        request,
                        fallback: false,
                        applied: true,
                        error: None,
                    });
                } else {
                    let destination = managed.and_then(|id| cloud.claim(id));
                    let commands = internal.clone();
                    std::thread::spawn(move || {
                        let result = destination
                            .ok_or_else(|| "no captured dictation session".to_string())
                            .and_then(|destination| {
                                destination.complete_with_post_process(&text, submit, false)
                            });
                        let _ = commands.send(Some(Command::CloudDelivered { request, result }));
                    });
                }
            }
            Ok(Some(Command::CloudEmpty { uuid })) => {
                if let Some(id) = cloud.id_for(&uuid) {
                    empty_cloud(&mut cloud, id, out);
                }
            }
            Ok(Some(Command::CloudDelivered { request, result })) => {
                out.send(&Event::CloudDelivery {
                    request,
                    fallback: matches!(result, Ok(destination::DeliveryOutcome::Fallback(_))),
                    applied: matches!(result, Ok(destination::DeliveryOutcome::Applied)),
                    error: result.err(),
                });
            }
            Ok(Some(Command::Transcribed {
                result,
                destination,
            })) => {
                local_processing.remove(&destination);
                if shown_destination == Some(destination) {
                    shown_destination = None;
                    let _ = pill_tx.send(PillCommand::Destination(None));
                }
                pending.push_back(control::Input::Transcribed { ok: result.is_ok() });
                match result {
                    Ok((text, delivery)) => {
                        let final_text = match delivery {
                            Ok(destination::DeliveryOutcome::Applied) => text,
                            Ok(destination::DeliveryOutcome::Fallback(refined)) => {
                                let (fallback_text, submit) = match refined {
                                    Some(t) => (t.text, t.submit),
                                    None => (text, false),
                                };
                                if !fallback_text.is_empty() || submit {
                                    out.send(&Event::InsertTranscript {
                                        text: fallback_text.clone(),
                                        submit,
                                    });
                                }
                                fallback_text
                            }
                            Err(error) => {
                                log(format!("delivering local dictation failed: {error}"));
                                recover(text.clone(), true, &mut local_notice, pill_tx);
                                text
                            }
                        };
                        out.send(&Event::Transcript { text: final_text });
                    }
                    Err(error) => {
                        log(format!("local transcription failed: {error}"));
                        out.send(&Event::TranscriptFailed { error });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Some(Command::CloudState {
                value,
                id,
                attempt,
                retry_after_ms,
                reason,
            })) => {
                if id.is_some() && cloud.active != id {
                    continue;
                }
                if let Some(job) = cloud.active.and_then(|id| cloud.jobs.get_mut(&id)) {
                    let retry_code = match reason.as_deref() {
                        Some("offline") => dictation_api::status_codes::OFFLINE,
                        _ => dictation_api::status_codes::NETWORK_ERROR,
                    };
                    match value.as_str() {
                        "retryWaiting" => {
                            let ms = retry_after_ms.min(30_000);
                            job.retry_status = Some(bar::RetryStatus::Waiting {
                                attempt,
                                at: Instant::now() + Duration::from_millis(ms),
                            });
                            if let Some(destination) = job.destination.as_ref() {
                                destination.status(dictation_api::ProviderStatus {
                                    phase: dictation_api::SessionPhase::Processing,
                                    state: dictation_api::status_states::RETRYING.into(),
                                    code: Some(retry_code.into()),
                                    retry_after_ms: Some(ms as u32),
                                    message: Some(
                                        if retry_code == dictation_api::status_codes::OFFLINE {
                                            "Offline; retrying upload"
                                        } else {
                                            "Network error; retrying upload"
                                        }
                                        .into(),
                                    ),
                                });
                            }
                        }
                        "retrying" => {
                            job.retry_status = Some(bar::RetryStatus::Running { attempt });
                            if let Some(destination) = job.destination.as_ref() {
                                destination.status(dictation_api::ProviderStatus {
                                    phase: dictation_api::SessionPhase::Processing,
                                    state: dictation_api::status_states::RETRYING.into(),
                                    code: Some(retry_code.into()),
                                    retry_after_ms: None,
                                    message: Some("Retrying upload".into()),
                                });
                            }
                        }
                        "idle" if attempt > 0 => {
                            job.retry_status = Some(bar::RetryStatus::Finished { attempt });
                        }
                        _ => {
                            job.retry_status = None;
                        }
                    }
                }
                if matches!(value.as_str(), "idle" | "dismissed" | "empty") {
                    upstream_busy = false;
                    if cancelled_unbound
                        .is_some_and(|(cid, _)| cloud.active == Some(cid))
                    {
                        cancelled_unbound = None;
                    }
                    if value == "empty" {
                        if let Some(id) = cloud.active {
                            empty_cloud(&mut cloud, id, out);
                        }
                    }
                    if value == "dismissed" {
                        if let Some(id) = cloud.active {
                            if cloud_capture
                                .as_ref()
                                .is_some_and(|capture| capture.id == id)
                            {
                                cloud_capture = None;
                                pending.push_back(control::Input::CloudStopped);
                            }
                            if cloud.jobs.get(&id).is_some_and(|job| job.external)
                                && recording.is_some()
                            {
                                recording = None;
                                pending.push_back(control::Input::CloudStopped);
                            }
                            cloud.cancel(id);
                            if shown_destination == Some(id) {
                                shown_destination = None;
                                let _ = pill_tx.send(PillCommand::Destination(None));
                            }
                        }
                    }
                    if let Some(active_id) = cloud.active {
                        if let Some(job) = cloud
                            .jobs
                            .get_mut(&active_id)
                            .filter(|j| j.local_empty && !j.claimed)
                        {
                            if let Some(dest) = job.destination.take() {
                                dest.cancel_with(Some(dictation_api::ended_codes::NO_SPEECH), None);
                            }
                        }
                    }
                    cloud.available();
                }
            }
            Ok(Some(Command::LocalAlternative { id })) => {
                if let (Some(asr), Some(job)) = (asr.as_ref(), cloud.jobs.get_mut(&id)) {
                    if job.timing.is_some()
                        && !job.local_running
                        && !job.local_empty
                        && !job.cloud_empty
                        && !job.claimed
                    {
                        job.local_running = true;
                        let live = job
                            .destination
                            .as_ref()
                            .map(|d| Arc::new(d.status_handle()) as Arc<dyn asr::Live>);
                        let mut dictation = asr.start_with_live(live);
                        dictation.feed(&job.audio);
                        if let Some(destination) = job.destination.as_ref() {
                            if dictation.is_loaded() {
                                destination
                                    .processing_with(dictation_api::status_codes::TRANSCRIBING);
                            } else {
                                destination
                                    .processing_with(dictation_api::status_codes::MODEL_LOADING);
                                let status = destination.status_handle();
                                dictation.on_loaded(move || {
                                    status
                                        .processing_with(dictation_api::status_codes::TRANSCRIBING);
                                });
                            }
                        }
                        let commands = internal.clone();
                        std::thread::spawn(move || {
                            let result = dictation.finish();
                            let _ =
                                commands.send(Some(Command::AlternativeTranscribed { id, result }));
                        });
                    }
                }
            }
            Ok(Some(Command::AlternativeTranscribed { id, result })) => {
                if let Some(job) = cloud.jobs.get_mut(&id) {
                    job.local_running = false;
                }
                match result {
                    Ok(text) if !text.trim().is_empty() => {
                        if let Some(destination) = cloud.claim(id) {
                            if cloud.delivered_locally(id) {
                                log(format!(
                                    "job {id} went to the local model before Wispr took it"
                                ));
                                slot_pressed = None;
                                upstream_busy = false;
                                out.send(&Event::WisprKey {
                                    action: "ptt".into(),
                                    down: false,
                                });
                            }
                            let commands = internal.clone();
                            std::thread::spawn(move || {
                                let result = destination.complete_with_post_process(&text, false, true);
                                let _ = commands.send(Some(Command::AlternativeDelivered {
                                    id,
                                    text,
                                    result,
                                }));
                            });
                        }
                    }
                    Err(error) => {
                        log(format!("local alternative failed: {error}"));
                        if cloud.jobs.get(&id).is_some_and(|job| job.cloud_empty) {
                            empty_cloud(&mut cloud, id, out);
                        }
                    }
                    Ok(_) => {
                        if let Some(job) = cloud.jobs.get_mut(&id).filter(|job| !job.claimed) {
                            job.local_empty = true;
                            if job.cloud_empty || job.cloud_done {
                                empty_cloud(&mut cloud, id, out);
                            } else {
                                // Do not retry silence. A cloud request already
                                // processing can still supply a nonempty result.
                                out.send(&Event::CloudEmpty { id });
                            }
                        }
                    }
                }
                cloud.prune();
            }
            Ok(Some(Command::AlternativeDelivered {
                id: _,
                text,
                result,
            })) => {
                let final_text = match result {
                    Ok(destination::DeliveryOutcome::Applied) => text,
                    Ok(destination::DeliveryOutcome::Fallback(refined)) => {
                        let (fallback_text, submit) = match refined {
                            Some(t) => (t.text, t.submit),
                            None => (text, false),
                        };
                        if !fallback_text.is_empty() || submit {
                            out.send(&Event::InsertTranscript {
                                text: fallback_text.clone(),
                                submit,
                            });
                        }
                        fallback_text
                    }
                    Err(error) => {
                        log(format!("delivering local alternative failed: {error}"));
                        recover(text.clone(), true, &mut local_notice, pill_tx);
                        text
                    }
                };
                out.send(&Event::Transcript { text: final_text });
            }
        }
        if let Some(h) = security_handoff.as_mut() {
            if let Some(r) = h.recording.as_mut() {
                match r.poll_pcm(Duration::ZERO) {
                    Ok(pcm) if !pcm.is_empty() => {
                        h.buffered_pcm.extend_from_slice(&pcm);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        log(format!("microphone failed during security handoff: {error}"));
                        h.recording = None;
                        h.ended = true;
                    }
                }
            }
        }
        if security_handoff.is_some() && !pending.is_empty() {
            let drained: Vec<control::Input> = pending.drain(..).collect();
            for input in drained {
                if let Some(h) = security_handoff.as_mut() {
                    match input {
                        control::Input::End => {
                            if let Some(r) = h.recording.take() {
                                h.buffered_pcm.extend_from_slice(&r.finish_pcm());
                            }
                            h.ended = true;
                            continue;
                        }
                        control::Input::HandsFree => {
                            h.hands_free = true;
                            continue;
                        }
                        control::Input::Cancel => {
                            security_handoff = None;
                            let _ = pill_tx.send(PillCommand::Mic(false));
                            let _ = pill_tx.send(PillCommand::Status("idle".into()));
                            let _ = relist.send(());
                            pending.push_back(control::Input::Cancel);
                            continue;
                        }
                        other => {
                            pending.push_back(other);
                            continue;
                        }
                    }
                }
                pending.push_back(input);
            }
        }
        if security_handoff
            .as_ref()
            .is_some_and(|h| Instant::now() >= h.deadline)
        {
            security_handoff = None;
            let _ = pill_tx.send(PillCommand::Mic(false));
            let _ = pill_tx.send(PillCommand::Status("idle".into()));
            pending.push_back(control::Input::RemoteCancel);
            show_security_blocked_notice(&mut local_notice, pill_tx);
            let _ = relist.send(());
        }
        if suppressed_security_reject.is_some_and(|(_, until)| Instant::now() > until) {
            suppressed_security_reject = None;
        }
        if let Some(capture) = cloud_capture.as_mut() {
            match capture.recording.poll_pcm(Duration::ZERO) {
                Ok(pcm) => {
                    if !pcm.is_empty() {
                        let db = recorder::volume_db(&pcm);
                        let level = capture.level.level(db);
                        let viz_level = capture.viz_level.level(db);
                        cloud.feed(capture.id, &pcm);
                        let _ = pill_tx.send(PillCommand::Level(level));
                        if let Some(destination) = cloud
                            .jobs
                            .get(&capture.id)
                            .and_then(|j| j.destination.as_ref())
                        {
                            destination.level(viz_level);
                        }
                    }
                }
                Err(error) => {
                    log(format!("cloud microphone failed: {error}"));
                    pending.push_back(control::Input::End);
                }
            }
            if capture.since.elapsed() >= cfg.max_dictation {
                pending.push_back(control::Input::End);
            }
        }
        if let Some(l) = local.as_mut() {
            match l.recording.poll_pcm(Duration::from_millis(15)) {
                Ok(pcm) if pcm.is_empty() => {}
                Ok(pcm) => {
                    if ctl.local_recording() && !ctl.wispr_owns_bar() {
                        let db = recorder::volume_db(&pcm);
                        let level = l.level.level(db);
                        let viz_level = l.viz_level.level(db);
                        let _ = pill_tx.send(PillCommand::Level(level));
                        l.destination.level(viz_level);
                    }
                    l.dictation.feed(&pcm);
                }
                Err(error) => pending.push_back(control::Input::LocalFailed(error)),
            }
            // The model (llama-server) died while it recorded.
            if let Some(error) = l.dictation.failure() {
                pending.push_back(control::Input::LocalFailed(error));
            }
        }
        if ctl.local_recording() {
            pending.push_back(control::Input::Tick);
        }
        if !pending.is_empty() {
            let mut effects = Effects {
                cfg,
                out,
                pill_tx,
                asr: asr.as_ref(),
                broker: &broker,
                internal: &internal,
                relist: &relist,
                shortcut: shortcut.as_ref(),
                ranked: &ranked,
                chosen: &chosen,
                clock_ms: clock_ms(),
                ready: &mut ready,
                early: &mut early,
                local: &mut local,
                local_notice: &mut local_notice,
                shown_destination: &mut shown_destination,
                pending_session: &mut pending_session,
                cloud: &mut cloud,
                cloud_capture: &mut cloud_capture,
                local_processing: &mut local_processing,
                suppress_next_local_start_sound: &mut suppress_next_local_start_sound,
            };
            run_control(&mut ctl, &mut pending, &mut |a| act(a, &mut effects));
        }
        if let Some((id, until)) = cancelled_unbound {
            if cloud.active != Some(id) {
                cancelled_unbound = None;
            } else if Instant::now() >= until {
                cancelled_unbound = None;
                if cloud
                    .jobs
                    .get(&id)
                    .is_some_and(|j| j.cancelled && j.uuid.is_none() && !j.external)
                {
                    upstream_busy = false;
                    cloud.available();
                }
            }
        }
        // Wispr never asked to record the job whose key was pressed (it was
        // still starting, or stuck): its bubble says so and keeps the audio
        // for the local model, and the next job gets the slot.
        if let Some((id, at)) = slot_pressed {
            if cloud.active != Some(id) {
                slot_pressed = None;
            } else if at.elapsed() >= accept_for {
                slot_pressed = None;
                if let Some(unanswered_id) = cloud.unanswered() {
                    if let Some(destination) = cloud
                        .jobs
                        .get(&unanswered_id)
                        .and_then(|j| j.destination.as_ref())
                    {
                        destination.status(dictation_api::ProviderStatus {
                            phase: dictation_api::SessionPhase::Processing,
                            state: dictation_api::status_states::DEGRADED.into(),
                            code: Some(dictation_api::status_codes::SERVICE_UNAVAILABLE.into()),
                            retry_after_ms: None,
                            message: Some(
                                "Wispr did not accept dictation; waiting for local retry".into(),
                            ),
                        });
                    }
                    log(format!(
                        "Wispr did not take job {id} within {:.1} s; it waits for the local model",
                        accept_for.as_secs_f64()
                    ));
                    upstream_busy = false;
                    out.send(&Event::WisprKey {
                        action: "ptt".into(),
                        down: false,
                    });
                }
            }
        }
        // Neither may a status left from a dictation that already ended.
        if upstream_busy
            && cloud.active.is_none()
            && cloud.has_waiting()
            && upstream_status.1.elapsed() >= UPSTREAM_STALE_FOR
        {
            log(format!(
                "Wispr still says {} after {} s with no job in its slot; the queue goes on",
                upstream_status.0,
                upstream_status.1.elapsed().as_secs()
            ));
            upstream_busy = false;
        }
        if let Some(id) = (!upstream_busy).then(|| cloud.next()).flatten() {
            upstream_busy = true;
            slot_pressed = Some((id, Instant::now()));
            if let Some(job) = cloud.jobs.get(&id).filter(|j| j.timing.is_some()) {
                if let Some(destination) = job.destination.as_ref() {
                    destination.processing_with(dictation_api::status_codes::UPLOADING);
                }
            }
            out.send(&Event::CloudStart { id });
            out.send(&Event::WisprKey {
                action: "ptt".into(),
                down: true,
            });
        }
        for event in cloud.events() {
            out.send(&event);
        }
        cloud.prune();
        let mut processing: Vec<bar::Processing> = local_processing
            .iter()
            .map(|(&id, icon)| bar::Processing {
                id,
                local: true,
                retry: false,
                queued: false,
                retry_status: None,
                icon: icon.clone(),
            })
            .collect();
        processing.extend(
            cloud
                .jobs
                .iter()
                // A delivered job is done, whoever delivered it: Wispr's
                // later answer for it is dropped, not waited for.
                .filter(|(&id, job)| {
                    !job.cancelled
                        && job.timing.is_some()
                        && (!job.claimed || job.local_running)
                        && cloud_capture.as_ref().is_none_or(|c| c.id != id)
                })
                .map(|(&id, job)| bar::Processing {
                    id,
                    local: job.local_running,
                    retry: asr.is_some()
                        && !job.claimed
                        && !job.local_running
                        && !job.local_empty
                        && !job.cloud_empty,
                    queued: !job.cloud_done && cloud.active != Some(id) && !job.local_running,
                    retry_status: if job.unanswered && !job.local_running {
                        Some(bar::RetryStatus::Unanswered)
                    } else {
                        job.retry_status.clone()
                    },
                    icon: job.icon.clone(),
                }),
        );
        processing.sort_by_key(|job| job.id);
        let _ = pill_tx.send(PillCommand::Processing(processing));
        if !local_processing.is_empty() || !cloud.jobs.is_empty() {
            if local.is_none()
                && cloud_capture.is_none()
                && recording.is_none()
                && security_handoff.is_none()
            {
                let _ = pill_tx.send(PillCommand::Status("idle".into()));
            }
        }
        if let Some(p) = forward {
            if ctl.wispr_owns_bar() {
                let _ = pill_tx.send(p);
            }
        }
        // No request to record followed: stop and forget what it heard.
        if early
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() > *until)
        {
            early = None;
            let _ = relist.send(());
        }
        if let Some(r) = recording.as_mut() {
            match r.poll(Duration::from_millis(15)) {
                Progress::Chunks(events) => {
                    for e in events {
                        if let Some(id) = cloud.id_for(r.uuid()) {
                            retain_cloud_event(&mut cloud, id, &e);
                        }
                        out.send(&e);
                    }
                }
                Progress::Failed(e) => {
                    if let Some(id) = cloud.id_for(r.uuid()) {
                        if let Some(destination) =
                            cloud.jobs.get_mut(&id).and_then(|j| j.destination.take())
                        {
                            destination.cancel_with(
                                Some(dictation_api::ended_codes::ERROR),
                                Some("microphone failed".into()),
                            );
                        }
                        cloud.cancel(id);
                        cloud.available();
                    }
                    out.send(&e);
                    recording = None;
                }
            }
        }
    }
    if let Some(r) = recording.take() {
        let _ = r.uuid();
    }
}

/// Feeds control.rs until it has nothing more to say, logging how its state
/// changes. Its answers can feed it again (a local dictation that cannot
/// start fails), through `pending`.
fn run_control(
    ctl: &mut Control,
    pending: &mut std::collections::VecDeque<control::Input>,
    act: &mut dyn FnMut(Action) -> Option<control::Input>,
) {
    while let Some(input) = pending.pop_front() {
        let before = ctl.describe();
        let quiet = input == control::Input::Tick;
        let label = format!("{input:?}");
        let actions = ctl.input(input, Instant::now());
        let after = ctl.describe();
        if !quiet || !actions.is_empty() {
            if before != after || !actions.is_empty() {
                log::write(&format!(
                    "control: {label}: {before} -> {after}; {actions:?}"
                ));
            }
        }
        for a in actions {
            if let Some(more) = act(a) {
                pending.push_back(more);
            }
        }
    }
}

/// What control.rs's answers act on.
struct Effects<'a> {
    cfg: &'a Config,
    out: &'a Out,
    pill_tx: &'a mpsc::Sender<PillCommand>,
    asr: Option<&'a asr::Asr>,
    broker: &'a destination::BrokerClient,
    internal: &'a mpsc::Sender<Option<Command>>,
    relist: &'a mpsc::Sender<()>,
    shortcut: Option<&'a hotkey::Control>,
    ranked: &'a [mics::Ranked],
    chosen: &'a dyn Fn(&[mics::Ranked]) -> Option<mics::Native>,
    clock_ms: f64,
    ready: &'a mut Ready,
    early: &'a mut Option<(Recording, Instant)>,
    local: &'a mut Option<Local>,
    local_notice: &'a mut Option<LocalNotice>,
    shown_destination: &'a mut Option<u64>,
    pending_session: &'a mut Option<destination::Session>,
    cloud: &'a mut cloud::Queue<destination::Session>,
    cloud_capture: &'a mut Option<CloudCapture>,
    local_processing: &'a mut std::collections::BTreeMap<u64, Option<Arc<icon::Icon>>>,
    suppress_next_local_start_sound: &'a mut bool,
}

fn start_cloud(e: &mut Effects, hands_free: bool) -> Option<control::Input> {
    let pending_dest = e.pending_session.take();
    let started = match e.early.take() {
        Some((r, _)) => Ok(r),
        None => {
            let mic = (e.chosen)(e.ranked);
            start_recording(e.cfg, "", mic.as_ref(), e.clock_ms, e.out, e.ready)
        }
    };
    match started {
        Ok(recording) => {
            let destination = pending_dest.unwrap_or_else(|| e.broker.begin(Backend::Wispr));
            let id = destination.id;
            let icon = destination.icon();
            e.cloud.add(id, destination);
            if let Some(job) = e.cloud.jobs.get_mut(&id) {
                job.icon = icon.clone();
            }
            *e.shown_destination = Some(id);
            *e.cloud_capture = Some(CloudCapture {
                recording,
                id,
                hands_free,
                level: bar::LevelScale::new(),
                viz_level: bar::VizLevelScale::new(),
                since: Instant::now(),
            });
            let _ = e.pill_tx.send(PillCommand::Destination(icon));
            let _ = e.pill_tx.send(PillCommand::Status("initializing".into()));
            let _ = e.pill_tx.send(PillCommand::Status("listening".into()));
            if hands_free {
                let _ = e.pill_tx.send(PillCommand::Popo);
            }
            let _ = e.pill_tx.send(PillCommand::Mic(true));
        }
        Err(error) => {
            if let Some(dest) = pending_dest {
                dest.cancel_with(
                    Some(dictation_api::ended_codes::ERROR),
                    Some(error.clone()),
                );
            }
            e.out.send(&Event::TranscriptFailed { error });
            return Some(control::Input::Cancel);
        }
    }
    None
}

fn end_cloud(e: &mut Effects) {
    if let Some(capture) = e.cloud_capture.take() {
        finish_cloud(capture, e.cloud, e.clock_ms);
        let _ = e.pill_tx.send(PillCommand::Status("idle".into()));
        *e.shown_destination = None;
        let _ = e.relist.send(());
    }
}

/// Carries out one of control.rs's answers; may have news for it.
fn act(action: Action, e: &mut Effects) -> Option<control::Input> {
    match action {
        Action::StartEarly => {
            if e.early.is_none() && e.local.is_none() && e.cloud_capture.is_none() {
                let mic = (e.chosen)(e.ranked);
                *e.early = start_early(e.cfg, mic.as_ref(), e.clock_ms, e.out, e.ready)
                    .map(|(r, at)| (r, at + EARLY_FOR_SHORTCUT));
            }
        }
        Action::DropEarly => {
            if e.early.take().is_some() {
                let _ = e.relist.send(());
            }
        }
        Action::StartLocal { hands_free } => {
            let suppress_start_sound = std::mem::take(e.suppress_next_local_start_sound);
            let pending_dest = e.pending_session.take();
            let Some(asr) = e.asr else {
                if let Some(dest) = pending_dest {
                    dest.cancel_with(
                        Some(dictation_api::ended_codes::ERROR),
                        Some("no local model".into()),
                    );
                }
                *e.early = None;
                return Some(control::Input::LocalFailed(
                    "no local model (--asr-config)".into(),
                ));
            };
            // What the shortcut recorded since it went down.
            let started = match e.early.take() {
                Some((r, _)) => Ok(r),
                None => {
                    let mic = (e.chosen)(e.ranked);
                    start_recording(e.cfg, "", mic.as_ref(), e.clock_ms, e.out, e.ready)
                }
            };
            match started {
                Ok(r) => {
                    let destination = pending_dest.unwrap_or_else(|| e.broker.begin(Backend::Local));
                    let icon = destination.icon();
                    *e.shown_destination = Some(destination.id);
                    let _ = e.pill_tx.send(PillCommand::Destination(icon));
                    let dictation = asr.start_with_live(Some(Arc::new(destination.status_handle())));
                    *e.local = Some(Local {
                        recording: r,
                        dictation,
                        level: bar::LevelScale::new(),
                        viz_level: bar::VizLevelScale::new(),
                        destination,
                    });
                    let _ = e.pill_tx.send(PillCommand::Local);
                    let _ = e.pill_tx.send(PillCommand::Status("listening".into()));
                    if hands_free {
                        let _ = e.pill_tx.send(PillCommand::Popo);
                    }
                    let _ = e.pill_tx.send(PillCommand::Mic(true));
                    if !suppress_start_sound {
                        if let Some(sound) = &e.cfg.local_start_sound {
                            play_file(e.cfg, sound, e.out);
                        }
                    }
                }
                Err(error) => {
                    if let Some(dest) = pending_dest {
                        dest.cancel_with(
                            Some(dictation_api::ended_codes::ERROR),
                            Some(error.clone()),
                        );
                    }
                    return Some(control::Input::LocalFailed(error));
                }
            }
        }
        Action::EndLocal => {
            if let Some(l) = e.local.take() {
                if let Some(sound) = &e.cfg.local_stop_sound {
                    play_file(e.cfg, sound, e.out);
                }
                e.local_processing
                    .insert(l.destination.id, l.destination.icon());
                transcribe(stop_local(l), e.internal);
                let _ = e.relist.send(());
            }
        }
        Action::CancelLocal => {
            if let Some(l) = e.local.take() {
                let (dictation, destination) = stop_local(l);
                dictation.set_live(None);
                // Cancel is terminal for the accepting application. Keep
                // audio for Undo without keeping that broker session open.
                drop(destination);
                *e.local_notice = Some(LocalNotice {
                    dictation: Some(dictation),
                    text: None,
                });
                let _ = e.pill_tx.send(PillCommand::Notify {
                    title: "Transcript cancelled".into(),
                    actions: vec!["Undo".into()],
                    timeout: UNDO_FOR,
                    local: true,
                });
                let _ = e.relist.send(());
            }
        }
        Action::AbortLocal => {
            if let Some(l) = e.local.take() {
                if *e.shown_destination == Some(l.destination.id) {
                    *e.shown_destination = None;
                    let _ = e.pill_tx.send(PillCommand::Destination(None));
                }
                drop(l);
                let _ = e.relist.send(());
            }
        }
        Action::UndoLocal => match e.local_notice.as_mut().and_then(|n| n.dictation.take()) {
            Some(dictation) => {
                let destination = e.broker.begin(Backend::Local);
                dictation.set_live(Some(Arc::new(destination.status_handle())));
                e.local_processing.insert(destination.id, None);
                *e.shown_destination = Some(destination.id);
                let _ = e.pill_tx.send(PillCommand::Destination(None));
                let _ = e.pill_tx.send(PillCommand::Local);
                transcribe((dictation, destination), e.internal);
            }
            None => return Some(control::Input::Transcribed { ok: false }),
        },
        Action::DropCancelled => {
            if e.local_notice.take().is_some() {
                let _ = e.pill_tx.send(PillCommand::NotifyClear);
            }
        }
        Action::FailLocal(error) => {
            if let Some(l) = e.local.take() {
                l.destination.cancel_with(
                    Some(dictation_api::ended_codes::ERROR),
                    Some(error.clone()),
                );
            }
            *e.shown_destination = None;
            let _ = e.pill_tx.send(PillCommand::Destination(None));
            let _ = e.relist.send(());
            e.out.send(&Event::TranscriptFailed { error });
        }
        Action::WisprKey(key, down) => match (key, down) {
            (control::WisprKey::Ptt, true) => return start_cloud(e, false),
            (control::WisprKey::Ptt, false) => {
                if e.cloud_capture.as_ref().is_some_and(|c| !c.hands_free) {
                    end_cloud(e);
                }
                return None;
            }
            (control::WisprKey::Popo, true) => {
                match e.cloud_capture.as_mut() {
                    Some(capture) if !capture.hands_free => {
                        capture.hands_free = true;
                        let _ = e.pill_tx.send(PillCommand::Popo);
                    }
                    Some(_) => end_cloud(e),
                    None => return start_cloud(e, true),
                }
                return None;
            }
            (control::WisprKey::Popo, false) => return None,
        },
        Action::WisprClick(action) => {
            if e.cloud_capture.is_some() {
                match action {
                    "cancel" => {
                        let capture = e.cloud_capture.take().unwrap();
                        let id = capture.id;
                        let (rest, timing) = capture.recording.finish_retained(e.clock_ms);
                        e.cloud.feed(id, &rest);
                        e.cloud.end(id, timing);
                        e.cloud.cancel(id);
                        if *e.shown_destination == Some(id) {
                            *e.shown_destination = None;
                            let _ = e.pill_tx.send(PillCommand::Destination(None));
                        }
                        if e.cloud.active == Some(id) {
                            e.out.send(&Event::Click {
                                action: "cancel".into(),
                            });
                            e.out.send(&Event::WisprKey {
                                action: "ptt".into(),
                                down: false,
                            });
                        }
                        let _ = e.pill_tx.send(PillCommand::Status("idle".into()));
                    }
                    "stop" => end_cloud(e),
                    _ => {}
                }
                return None;
            }
            if action == "cancel" {
                if let Some(id) = e.cloud.active {
                    if let Some(job) = e.cloud.jobs.get(&id) {
                        if job.cancelled || job.timing.is_some() {
                            return None;
                        }
                    }
                    e.cloud.cancel(id);
                    if *e.shown_destination == Some(id) {
                        *e.shown_destination = None;
                        let _ = e.pill_tx.send(PillCommand::Destination(None));
                    }
                }
            }
            if action == "start" {
                if let Some((_, until)) = e.early.as_mut() {
                    *until = Instant::now() + EARLY_FOR_WISPR_KEY;
                }
            }
            e.out.send(&Event::Click {
                action: action.into(),
            });
        }
        // Answered where Wispr's request is handled.
        Action::RefuseWisprStart => {}
        Action::BarStatus(status) => {
            if status == "processing" || status == "idle" || status == "error" {
                let _ = e.pill_tx.send(PillCommand::Mic(false));
            }
            let _ = e.pill_tx.send(PillCommand::Status(status.into()));
        }
        Action::BarHandsFree => {
            let _ = e.pill_tx.send(PillCommand::Popo);
        }
        Action::ResetShortcut => {
            if let Some(s) = e.shortcut {
                s.reset();
            }
        }
        Action::Log(msg) => e.out.send(&Event::Log { msg }),
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_delivery_keeps_the_successful_transcript_for_copy() {
        let result = deliver_transcript(Ok("Testing one two three.".into()), |_| {
            Err("The original input is no longer available.".into())
        });
        let (text, delivery) = result.expect("delivery failure is not an ASR failure");
        assert_eq!(text, "Testing one two three.");
        assert_eq!(
            delivery,
            Err("The original input is no longer available.".into())
        );
        let (pill, commands) = mpsc::channel();
        let mut notice = None;
        recover(text, true, &mut notice, &pill);
        assert_eq!(
            notice.unwrap().text.as_deref(),
            Some("Testing one two three.")
        );
        assert!(
            matches!(commands.recv().unwrap(), PillCommand::Notify { timeout, actions, local: true, .. } if timeout.is_zero() && actions == ["Copy"])
        );
        assert!(
            deliver_transcript(Err("no speech model".into()), |_| panic!(
                "no insertion without text"
            ))
            .is_err()
        );
    }

    fn cfg(capture: &str, target: Option<&str>) -> Config {
        Config {
            run: Run::Shim,
            hotkeys: Vec::new(),
            typing: typing::Options::default(),
            capture: capture.split(' ').map(String::from).collect(),
            target: target.map(String::from),
            device: "Default".into(),
            player: Vec::new(),
            sounds: None,
            local_start_sound: None,
            local_stop_sound: None,
            security_warning_sound: None,
            fonts: None,
            backend: None,
            asr_config: None,
            fill: bar::WISPR_FILL,
            local_fill: bar::LOCAL_FILL,
            double_press: hotkey::DOUBLE_PRESS,
            max_dictation: Duration::from_secs(600),
            log_file: None,
            hotkey_source: HotkeySource::Keyboards,
        }
    }

    fn jabra() -> mics::Native {
        mics::Native {
            id: "alsa_input.jabra".into(),
            name: "Jabra Evolve2 65".into(),
        }
    }

    #[test]
    fn pipewire_records_wispr_s_choice_unless_a_target_is_given() {
        let c = cfg("pw-cat --record --raw", None);
        assert_eq!(capture_for(&c, None).0.join(" "), "pw-cat --record --raw -");
        let (capture, device) = capture_for(&c, Some(&jabra()));
        assert_eq!(
            capture.join(" "),
            "pw-cat --record --raw --target alsa_input.jabra -"
        );
        assert_eq!(device, "Jabra Evolve2 65");
        let c = cfg("pw-cat --record --raw", Some("my-mic"));
        let (capture, device) = capture_for(&c, Some(&jabra()));
        assert_eq!(capture.join(" "), "pw-cat --record --raw --target my-mic -");
        assert_eq!(device, "my-mic");
    }

    #[test]
    fn bar_colours_are_hex_triplets() {
        assert_eq!(color("#c81414"), Some([0xc8, 0x14, 0x14]));
        assert_eq!(color("15803d"), Some([0x15, 0x80, 0x3d]));
        assert_eq!(color("#c8141"), None);
        assert_eq!(color("#gg0000"), None);
        assert_eq!(color("#ä00000"), None);
    }

    #[test]
    fn avfoundation_names_the_chosen_device() {
        let c = cfg("ffmpeg -f avfoundation -i :default -ac 1 -", None);
        assert_eq!(
            capture_for(&c, None).0.join(" "),
            "ffmpeg -f avfoundation -i :default -ac 1 -"
        );
        let mac = mics::Native {
            id: "MacBook Pro Microphone".into(),
            name: "MacBook Pro Microphone".into(),
        };
        let (capture, device) = capture_for(&c, Some(&mac));
        assert_eq!(
            capture[4], ":MacBook Pro Microphone",
            "one argument, spaces and all"
        );
        assert_eq!(device, "MacBook Pro Microphone");
    }
}
