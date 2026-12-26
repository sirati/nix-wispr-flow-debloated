//! Runs the real binary with a known "microphone" and checks what it reports.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;

struct Daemon {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    // Tests with a real broker explicitly override this private directory.
    // Fixture transcripts must never reach the user's desktop broker.
    _broker_home: tempfile::TempDir,
}

/// The binary under test. Cross-built tests run on another machine than the
/// build, so its path can be given there.
fn binary() -> String {
    std::env::var("WISPR_HEADLESS_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_wispr-headless").into())
}

impl Daemon {
    fn start(capture: &str) -> Daemon {
        Daemon::start_with(capture, &[])
    }

    fn start_with(capture: &str, args: &[&str]) -> Daemon {
        Self::start_with_env(capture, args, &[])
    }

    fn start_with_env(capture: &str, args: &[&str], env: &[(&str, &str)]) -> Daemon {
        let broker_home = tempfile::tempdir().unwrap();
        let mut child = Command::new(binary())
            .args(["--capture-cmd", capture])
            .args(args)
            .env("DICTATION_API_HOME", broker_home.path())
            .envs(env.iter().copied())
            .env_remove("DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        let mut d = Daemon {
            child,
            stdin,
            lines,
            _broker_home: broker_home,
        };
        assert_eq!(d.next_op("ready")["op"], "ready");
        d
    }

    fn send(&mut self, json: &str) {
        writeln!(self.stdin, "{json}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn next(&self) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(10))
            .expect("daemon answered")
    }

    /// Next message with this op, skipping log lines.
    fn next_op(&mut self, op: &str) -> Value {
        loop {
            let v = self.next();
            if v["op"] == "log"
                || (v["op"] == "hideKeys" && op != "hideKeys")
                || (v["op"] == "cloudStart" && op != "cloudStart")
                || (v["op"] == "cloudEmpty" && op != "cloudEmpty")
                || (v["op"] == "chunk" && op == "wisprKey")
            {
                continue;
            }
            assert_eq!(v["op"], op, "unexpected message {v}");
            return v;
        }
    }
}

#[test]
fn cloud_capture_queues_while_processing_or_retrying_then_replays_every_sample() {
    let (_tone, path, expected) = tone_file(5000);
    let mut daemon = Daemon::start(&format!("cat {path}"));
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", true));
    daemon.send(r#"{"op":"start","uuid":"first"}"#);
    daemon.next_op("started");
    daemon.send(r#"{"op":"dictateEnd"}"#);
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", false));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(r#"{"op":"status","value":"processing"}"#);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    daemon.quiet(100);
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.send(r#"{"op":"cloudState","value":"retrying"}"#);
    daemon.quiet(50);
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", true));
    daemon.send(r#"{"op":"start","uuid":"second"}"#);
    daemon.next_op("started");
    let mut audio = Vec::new();
    let mut index = 0;
    loop {
        let event = daemon.next();
        match event["op"].as_str() {
            Some("log") => {}
            Some("chunk") => {
                assert_eq!(event["uuid"], "second");
                assert_eq!(event["index"], index);
                index += 1;
                audio.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(event["pcm"].as_str().unwrap())
                        .unwrap(),
                );
            }
            Some("wisprKey") => {
                assert_eq!(event, wispr_key("ptt", false));
                daemon.send(r#"{"op":"stop"}"#);
            }
            Some("done") => break,
            _ => panic!("unexpected queue event {event}"),
        }
    }
    assert_eq!(
        audio, expected,
        "all audio recorded while Wispr was busy is replayed exactly once"
    );
}

// The test executable doubles as a model server, so target tests need no
// Python or downloaded model and exercise the real socket/process lifecycle.
#[test]
fn fake_model_server() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let Some(socket) = std::env::var_os("WISPR_TEST_MODEL_SOCKET") else {
        return;
    };
    if let Some(log) = std::env::var_os("WISPR_TEST_MODEL_STARTS") {
        use std::fs::OpenOptions;
        writeln!(
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(log)
                .unwrap(),
            "{}",
            std::process::id()
        )
        .unwrap();
    }
    let listener = UnixListener::bind(socket).unwrap();
    let transcript = serde_json::json!({"text": std::env::var("WISPR_TEST_MODEL_TEXT")
        .unwrap_or_else(|_| "local words".into())})
    .to_string();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = if first.contains("/tokenize") {
            r#"{"tokens":[1]}"#
        } else if first.contains("/transcriptions") {
            if let Some(gate) = std::env::var_os("WISPR_TEST_TRANSCRIPTION_GATE") {
                let until = std::time::Instant::now() + Duration::from_secs(10);
                while !std::path::Path::new(&gate).exists() {
                    assert!(std::time::Instant::now() < until, "transcription gate");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            std::thread::sleep(Duration::from_millis(200));
            &transcript
        } else {
            "{}"
        };
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    }
}

fn working_asr_config() -> (tempfile::TempDir, String, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("fake-model");
    let starts = dir.path().join("starts");
    let executable = std::env::current_exe().unwrap();
    std::fs::write(&server, format!("#!/bin/sh\nexport WISPR_TEST_MODEL_SOCKET=\"$6\"\nexport WISPR_TEST_MODEL_STARTS='{}'\nexec '{}' --exact fake_model_server --nocapture\n", starts.display(), executable.display())).unwrap();
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = dir.path().join("asr.json");
    std::fs::write(
        &config,
        serde_json::json!({ "server": server, "idleSeconds": 0 }).to_string(),
    )
    .unwrap();
    let config = config.to_string_lossy().into_owned();
    let starts = starts.to_string_lossy().into_owned();
    (dir, config, starts)
}

#[test]
fn local_alternative_inserts_once_and_suppresses_the_later_cloud_result() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with(&format!("cat {path}"), &["--asr-config", &config]);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"race"}"#);
    daemon.next_op("started");
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    assert_eq!(daemon.next_op("insertTranscript")["text"], "local words");
    assert_eq!(daemon.next_op("transcript")["text"], "local words");
    daemon.send(
        r#"{"op":"cloudTranscript","request":"late","uuid":"race","text":"later cloud words"}"#,
    );
    let delivery = daemon.next_op("cloudDelivery");
    assert_eq!(delivery["applied"], true);
    assert_eq!(delivery["fallback"], false);
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);
    daemon.send(
        r#"{"op":"cloudTranscript","request":"even-later","uuid":"race","text":"duplicate"}"#,
    );
    assert_eq!(daemon.next_op("cloudDelivery")["applied"], true);
}

#[test]
fn a_job_wispr_never_takes_gives_the_slot_to_the_next_and_keeps_its_audio() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &["--asr-config", &config],
        &[("WISPR_HEADLESS_TEST_ACCEPT_MS", "300")],
    );
    // Wispr misses the first press (its helper was not running yet).
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let first = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", true));
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    // The key is let go, and the next dictation does not wait behind it.
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", false));
    assert_eq!(daemon.next_op("cloudStart")["id"], first + 1);
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", true));
    // The first one's audio still goes to the local model.
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{first}}}"#));
    assert_eq!(daemon.until("insertTranscript")["text"], "local words");
}

#[test]
fn a_queued_job_delivered_locally_is_never_sent_to_wispr() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with(&format!("cat {path}"), &["--asr-config", &config]);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let first = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"first"}"#);
    daemon.next_op("started");
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", false));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    // The second waits behind the first while Wispr processes it, and the
    // local model takes it meanwhile.
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.quiet(100);
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{}}}"#, first + 1));
    assert_eq!(daemon.next_op("insertTranscript")["text"], "local words");
    assert_eq!(daemon.next_op("transcript")["text"], "local words");
    // Once Wispr is done with the first, nothing is left for it.
    daemon.send(&format!(
        r#"{{"op":"cloudState","value":"idle","id":{first},"attempt":0}}"#
    ));
    daemon.quiet(1500);
}

#[test]
fn overlapping_local_dictations_share_one_model_process() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, starts) = working_asr_config();
    let mut daemon = Daemon::start_with(&format!("cat {path}"), &["--asr-config", &config]);
    for _ in 0..2 {
        daemon.send(r#"{"op":"dictate","backend":"local"}"#);
        std::thread::sleep(Duration::from_millis(50));
        daemon.send(r#"{"op":"dictateEnd"}"#);
    }
    for _ in 0..2 {
        assert_eq!(daemon.next_op("insertTranscript")["text"], "local words");
        assert_eq!(daemon.next_op("transcript")["text"], "local words");
    }
    assert_eq!(
        std::fs::read_to_string(starts).unwrap().lines().count(),
        1,
        "the weights are loaded only once"
    );
}

#[test]
fn empty_cloud_result_preserves_an_in_flight_local_attempt() {
    let (_tone, path, _) = tone_file(16000);
    let (model, config, _) = working_asr_config();
    let gate = model.path().join("release");
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &["--asr-config", &config],
        &[("WISPR_TEST_TRANSCRIPTION_GATE", gate.to_str().unwrap())],
    );
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"cloud-empty-local-pending"}"#);
    daemon.next_op("started");
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    daemon.send(r#"{"op":"cloudEmpty","uuid":"cloud-empty-local-pending"}"#);
    assert_eq!(daemon.next_op("cloudEmpty")["id"], id);
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);
    std::fs::write(gate, "release").unwrap();
    assert_eq!(daemon.next_op("insertTranscript")["text"], "local words");
    assert_eq!(daemon.next_op("transcript")["text"], "local words");
    daemon.send(r#"{"op":"cloudTranscript","request":"duplicate","uuid":"cloud-empty-local-pending","text":"late"}"#);
    assert_eq!(daemon.next_op("cloudDelivery")["applied"], true);
}

#[test]
fn empty_local_alternative_does_not_discard_words_still_processing_in_cloud() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &["--asr-config", &config],
        &[("WISPR_TEST_MODEL_TEXT", "")],
    );
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"local-empty-cloud-pending"}"#);
    daemon.next_op("started");
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    assert_eq!(daemon.next_op("cloudEmpty")["id"], id);
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    daemon.quiet(300);
    daemon.send(r#"{"op":"cloudTranscript","request":"cloud-words","uuid":"local-empty-cloud-pending","text":"actual words"}"#);
    assert_eq!(daemon.next_op("cloudDelivery")["fallback"], true);
}

#[test]
fn cloud_wins_once_while_the_local_alternative_is_still_processing() {
    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with(&format!("cat {path}"), &["--asr-config", &config]);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"cloud-wins"}"#);
    daemon.next_op("started");
    std::thread::sleep(Duration::from_millis(100));
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    daemon.send(
        r#"{"op":"cloudTranscript","request":"winner","uuid":"cloud-wins","text":"cloud words"}"#,
    );
    assert_eq!(daemon.next_op("cloudDelivery")["fallback"], true);
    daemon.send(&format!(
        r#"{{"op":"cloudState","value":"idle","id":{id}}}"#
    ));
    daemon.quiet(500);
    daemon.send(r#"{"op":"cloudTranscript","request":"duplicate","uuid":"cloud-wins","text":"cloud words"}"#);
    assert_eq!(daemon.next_op("cloudDelivery")["applied"], true);
}

#[test]
fn a_cancel_before_wispr_starts_never_delivers_or_holds_its_key() {
    let (_tone, path, _) = tone_file(1600);
    let mut daemon = Daemon::start(&format!("cat {path}"));
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"dictateCancel"}"#);
    assert_eq!(daemon.next_op("click")["action"], "cancel");
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", false));
    daemon.send(r#"{"op":"start","uuid":"cancelled-before-start"}"#);
    daemon.next_op("started");
    assert_eq!(daemon.next_op("click")["action"], "cancel");
    assert_eq!(daemon.next_op("wisprKey"), wispr_key("ptt", false));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(r#"{"op":"cloudTranscript","request":"cancelled","uuid":"cancelled-before-start","text":"discard"}"#);
    assert_eq!(daemon.next_op("cloudDelivery")["applied"], true);
}

fn test_png_icon_b64(rgba: [u8; 4]) -> String {
    use image::ImageEncoder;
    let img = image::RgbaImage::from_pixel(8, 8, image::Rgba(rgba));
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    dictation_api::encode_png_base64(&bytes).unwrap()
}

/// Helper process providing a second OS PID for multi-app DDP 0.1 focus tests.
#[test]
fn test_consumer_helper() {
    use dictation_api::{ApplicationInfo, CORE_FEATURES, Consumer};
    let Some(endpoint) = std::env::var_os("WISPR_TEST_CONSUMER_ENDPOINT") else {
        return;
    };
    let id = std::env::var("WISPR_TEST_CONSUMER_ID").unwrap_or_else(|_| "org.test.b".into());
    let consumer = Consumer::connect(
        ApplicationInfo {
            id: id.clone(),
            name: id,
            icon_png: Some(test_png_icon_b64([0, 0, 255, 255])),
        },
        CORE_FEATURES.iter().map(|s| (*s).to_string()).collect(),
        Some(std::path::Path::new(&endpoint)),
    )
    .unwrap();
    let mut out = std::io::stdout().lock();
    writeln!(out, r#"{{"ready":true}}"#).unwrap();
    out.flush().unwrap();
    for line in BufReader::new(std::io::stdin()).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = serde_json::from_str(&line).unwrap();
        let reply = match req["op"].as_str().unwrap() {
            "next_event" => {
                let ms = req["ms"].as_u64().unwrap_or(3000);
                match consumer.next_event(Duration::from_millis(ms)) {
                    Ok(ev) => serde_json::json!({ "ok": ev }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            "accept" => {
                let session = req["session"].as_str().unwrap();
                match consumer.accept(session, None) {
                    Ok(snap) => serde_json::json!({ "ok": snap }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            "decline" => {
                let session = req["session"].as_str().unwrap();
                match consumer.decline(session) {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            "start" => match consumer.start(None) {
                Ok(snap) => serde_json::json!({ "ok": snap }),
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            },
            "claim" => match consumer.claim(None) {
                Ok(snap) => serde_json::json!({ "ok": snap }),
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            },
            "end" => {
                let session = req["session"].as_str().unwrap();
                match consumer.end(session) {
                    Ok(res) => serde_json::json!({ "ok": res }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            "ack" => {
                let session = req["session"].as_str().unwrap();
                let applied = req["applied"].as_bool().unwrap();
                let msg = req["message"].as_str().map(String::from);
                match consumer.ack(session, applied, msg) {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            "cancel" => {
                let session = req["session"].as_str().unwrap();
                let code = req["code"].as_str().map(String::from);
                match consumer.cancel(session, code, None) {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                }
            }
            other => serde_json::json!({ "error": format!("unknown op {other}") }),
        };
        writeln!(out, "{reply}").unwrap();
        out.flush().unwrap();
    }
}

struct RemoteConsumer {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl RemoteConsumer {
    fn spawn(endpoint: &std::path::Path, id: &str) -> Self {
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args(["--exact", "test_consumer_helper", "--nocapture"])
            .env("WISPR_TEST_CONSUMER_ENDPOINT", endpoint)
            .env("WISPR_TEST_CONSUMER_ID", id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "consumer helper exited early");
            if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                if val["ready"] == true {
                    break;
                }
            }
        }
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn call(&mut self, req: Value) -> Value {
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0);
        let val: Value = serde_json::from_str(line.trim()).unwrap();
        assert!(val.get("error").is_none(), "remote consumer error: {val}");
        val["ok"].clone()
    }

    fn next_event(&mut self, ms: u64) -> Option<dictation_api::ConsumerEvent> {
        let val = self.call(serde_json::json!({ "op": "next_event", "ms": ms }));
        if val.is_null() {
            None
        } else {
            Some(serde_json::from_value(val).unwrap())
        }
    }
}

impl Drop for RemoteConsumer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
#[test]
fn ddp01_daemon_handles_start_session_end_intent_status_submit_only_and_fail_closed() {
    use dictation_api::wire::{encode_event, encode_ok, parse_raw_command, read_frame};
    use dictation_api::{
        ApplicationInfo, BeginReply, EmptyOk, Endpoint, HelloReply, ProviderEvent, ProviderRequest,
        ProviderRole, SessionPhase, Transport, FEATURE_CONTEXT, FEATURE_END_INTENT,
        FEATURE_LIVE_TRANSCRIPT, FEATURE_VISUALIZATION, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    };
    use std::os::unix::net::UnixListener;

    let home = tempfile::tempdir().unwrap();
    let sock = home.path().join("provider.sock");
    let endpoint = home.path().join("endpoint.json");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::write(
        &endpoint,
        serde_json::to_vec(&Endpoint {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            transport: Transport::Unix,
            consumer: None,
            provider: Some(sock.to_string_lossy().into_owned()),
        })
        .unwrap(),
    )
    .unwrap();

    let (broker_done_tx, broker_done_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let send = |s: &mut std::os::unix::net::UnixStream, bytes: &[u8]| {
            s.write_all(bytes).unwrap();
            s.flush().unwrap();
        };

        // 1. Handshake: hello(0, 1) with ["visualization", "end_intent", "context"].
        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        let features = match cmd.parse_provider_request().unwrap() {
            ProviderRequest::Hello {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                name,
                role,
                features,
            } => {
                assert_eq!(name, "Wispr Flow");
                assert!(matches!(role, None | Some(ProviderRole::Capture)));
                assert!(features.iter().any(|f| f == FEATURE_VISUALIZATION));
                assert!(features.iter().any(|f| f == FEATURE_LIVE_TRANSCRIPT));
                assert!(features.iter().any(|f| f == FEATURE_END_INTENT));
                assert!(features.iter().any(|f| f == FEATURE_CONTEXT));
                features
            }
            other => panic!("expected hello, got {other:?}"),
        };
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &HelloReply {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    features: features.clone(),
                },
            )
            .unwrap(),
        );

        // 2. Consumer-initiated start_session (hands-free local capture).
        send(
            &mut stream,
            &encode_event(&ProviderEvent::StartSession {
                session: "s-consumer-start".into(),
                captured: true,
                target: Some(ApplicationInfo {
                    id: "org.test.app".into(),
                    name: "App".into(),
                    icon_png: Some(test_png_icon_b64([255, 0, 0, 255])),
                }),
                context: None,
                features: features.clone(),
            })
            .unwrap(),
        );
        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        assert!(matches!(
            cmd.parse_provider_request().unwrap(),
            ProviderRequest::StartResult {
                session,
                accepted: true,
                ..
            } if session == "s-consumer-start"
        ));
        send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());

        // Second start_session while busy MUST be rejected with accepted: false.
        send(
            &mut stream,
            &encode_event(&ProviderEvent::StartSession {
                session: "s-busy".into(),
                captured: true,
                target: None,
                context: None,
                features: features.clone(),
            })
            .unwrap(),
        );
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            if let ProviderRequest::StartResult {
                session, accepted, ..
            } = req
            {
                assert_eq!(session, "s-busy");
                assert!(!accepted, "busy daemon must reject concurrent start_session");
                break;
            }
        }

        // Send end_requested for the hands-free session -> daemon MUST accept resolve_end,
        // stop capture, transcribe, and complete with "local words".
        send(
            &mut stream,
            &encode_event(&ProviderEvent::EndRequested {
                session: "s-consumer-start".into(),
                request_id: 1,
            })
            .unwrap(),
        );
        let mut resolved_end = false;
        let mut saw_processing_status = false;
        let mut saw_live_transcript = false;
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            match req {
                ProviderRequest::ResolveEnd {
                    session,
                    request_id: 1,
                    accepted: true,
                    ..
                } if session == "s-consumer-start" => {
                    resolved_end = true;
                }
                ProviderRequest::Status { session, status }
                    if session == "s-consumer-start"
                        && status.phase == SessionPhase::Processing =>
                {
                    saw_processing_status = true;
                }
                ProviderRequest::LiveTranscript {
                    session,
                    transcript,
                } if session == "s-consumer-start" => {
                    assert!(transcript.revision >= 1);
                    if transcript.stable == "local words" && transcript.tentative.is_empty() {
                        saw_live_transcript = true;
                    }
                }
                ProviderRequest::Complete {
                    session,
                    transcript,
                    post_process,
                } if session == "s-consumer-start" => {
                    assert!(resolved_end, "resolve_end must precede complete");
                    assert!(saw_processing_status, "processing status expected");
                    assert!(saw_live_transcript, "live_transcript expected before complete");
                    assert_eq!(post_process, Some(true), "local ASR must request post_process");
                    assert_eq!(transcript.text, "local words");
                    assert!(!transcript.submit);
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::Finished {
                            session,
                            applied: true,
                            transcript: None,
                            message: None,
                        })
                        .unwrap(),
                    );
                    break;
                }
                _ => {}
            }
        }

        // 3. Provider-initiated PTT cloud dictation: end_requested MUST be rejected
        //    with user_continuing, retryWaiting(offline) emits ProviderStatus, and
        //    empty text with submit=true calls complete({ text: "", submit: true })!
        let sid = loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            match cmd.parse_provider_request().unwrap() {
                ProviderRequest::Begin => {
                    let sid = "s-ptt-cloud".to_string();
                    send(
                        &mut stream,
                        &encode_ok(cmd.id, &BeginReply { session: sid.clone() }).unwrap(),
                    );
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::TargetUpdated {
                            session: sid.clone(),
                            captured: true,
                            target: Some(ApplicationInfo {
                                id: "org.test.chat".into(),
                                name: "Chat".into(),
                                icon_png: Some(test_png_icon_b64([0, 255, 0, 255])),
                            }),
                            context: None,
                            features: features.clone(),
                        })
                        .unwrap(),
                    );
                    break sid;
                }
                _ => send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap()),
            }
        };

        send(
            &mut stream,
            &encode_event(&ProviderEvent::EndRequested {
                session: sid.clone(),
                request_id: 1,
            })
            .unwrap(),
        );
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            if let ProviderRequest::ResolveEnd {
                session,
                request_id: 1,
                accepted,
                code,
                ..
            } = req
            {
                assert_eq!(session, sid);
                assert!(!accepted, "PTT held must reject end_requested");
                assert_eq!(code.as_deref(), Some("user_continuing"));
                break;
            }
        }

        let _ = broker_done_tx.send("ptt-rejected");

        let mut saw_offline_retry = false;
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            match req {
                ProviderRequest::Status { session, status }
                    if session == sid
                        && status.phase == SessionPhase::Processing
                        && status.state == "retrying"
                        && status.code.as_deref() == Some("offline")
                        && status.retry_after_ms == Some(2000) =>
                {
                    saw_offline_retry = true;
                }
                ProviderRequest::Complete {
                    session,
                    transcript,
                    post_process,
                } if session == sid => {
                    assert!(saw_offline_retry, "expected offline retrying status before complete");
                    assert_eq!(post_process, Some(false), "Wispr cloud must skip post_process");
                    assert_eq!(transcript.text, "");
                    assert!(transcript.submit, "empty transcript with submit=true is valid");
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::Finished {
                            session,
                            applied: true,
                            transcript: None,
                            message: None,
                        })
                        .unwrap(),
                    );
                    break;
                }
                _ => {}
            }
        }
        // 4. Fail-closed finished(applied: false) -> cloudDelivery { applied: false, fallback: false }.
        let fail_sid = loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            match cmd.parse_provider_request().unwrap() {
                ProviderRequest::Begin => {
                    let sid = "s-fail-closed".to_string();
                    send(
                        &mut stream,
                        &encode_ok(cmd.id, &BeginReply { session: sid.clone() }).unwrap(),
                    );
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::TargetUpdated {
                            session: sid.clone(),
                            captured: true,
                            target: Some(ApplicationInfo {
                                id: "org.test.chat".into(),
                                name: "Chat".into(),
                                icon_png: None,
                            }),
                            context: None,
                            features: features.clone(),
                        })
                        .unwrap(),
                    );
                    break sid;
                }
                _ => send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap()),
            }
        };
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            if matches!(req, ProviderRequest::Complete { ref session, post_process: Some(false), .. } if session == &fail_sid) {
                send(
                    &mut stream,
                    &encode_event(&ProviderEvent::Finished {
                        session: fail_sid,
                        applied: false,
                        transcript: None,
                        message: Some("field destroyed".into()),
                    })
                    .unwrap(),
                );
                break;
            }
        }
        let _ = broker_done_tx.send("all-done");
    });

    let (_tone, path, _) = tone_file(16000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &["--asr-config", &config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );

    // Consumer-initiated local dictation completes with transcript "local words" and NO insertTranscript.
    assert_eq!(daemon.next_op("transcript")["text"], "local words");

    // Start PTT cloud dictation.
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let cloud_id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"ptt-submit-only"}"#);
    daemon.next_op("started");
    assert_eq!(
        broker_done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "ptt-rejected"
    );
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(&format!(
        r#"{{"op":"cloudState","value":"retryWaiting","id":{cloud_id},"attempt":1,"retryAfterMs":2000,"reason":"offline"}}"#
    ));
    daemon.send(
        r#"{"op":"cloudTranscript","request":"submit-only","uuid":"ptt-submit-only","text":"","submit":true}"#,
    );
    let delivery = daemon.next_op("cloudDelivery");
    assert_eq!(delivery["applied"], true);
    assert_eq!(delivery["fallback"], false);

    // Fail-closed delivery when Broker reports Finished { applied: false }.
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);
    daemon.send(r#"{"op":"start","uuid":"fail-closed-mock"}"#);
    daemon.next_op("started");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(
        r#"{"op":"cloudTranscript","request":"fc","uuid":"fail-closed-mock","text":"secret"}"#,
    );
    let delivery = daemon.next_op("cloudDelivery");
    assert_eq!(delivery["applied"], false);
    assert_eq!(delivery["fallback"], false);
    assert_eq!(delivery["error"], "field destroyed");

    assert_eq!(
        broker_done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "all-done"
    );
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn ddp01_local_dictation_streams_live_transcripts_while_capturing() {
    use dictation_api::wire::{encode_event, encode_ok, parse_raw_command, read_frame};
    use dictation_api::{
        ApplicationInfo, BeginReply, EmptyOk, Endpoint, HelloReply, ProviderEvent, ProviderRequest,
        Transport, FEATURE_LIVE_TRANSCRIPT, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    };
    use std::os::unix::net::UnixListener;
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let sock = home.path().join("provider.sock");
    let endpoint = home.path().join("endpoint.json");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::write(
        &endpoint,
        serde_json::to_vec(&Endpoint {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            transport: Transport::Unix,
            consumer: None,
            provider: Some(sock.to_string_lossy().into_owned()),
        })
        .unwrap(),
    )
    .unwrap();

    let (preview_tx, preview_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let send = |s: &mut std::os::unix::net::UnixStream, bytes: &[u8]| {
            s.write_all(bytes).unwrap();
            s.flush().unwrap();
        };

        // 1. Handshake.
        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        let features = match cmd.parse_provider_request().unwrap() {
            ProviderRequest::Hello { features, .. } => {
                assert!(features.iter().any(|f| f == FEATURE_LIVE_TRANSCRIPT));
                features
            }
            other => panic!("expected hello, got {other:?}"),
        };
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &HelloReply {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    features: features.clone(),
                },
            )
            .unwrap(),
        );

        // 2. Provider begin -> Broker accepts with live_transcript.
        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        assert!(matches!(
            cmd.parse_provider_request().unwrap(),
            ProviderRequest::Begin
        ));
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &BeginReply {
                    session: "s-live".into(),
                },
            )
            .unwrap(),
        );
        send(
            &mut stream,
            &encode_event(&ProviderEvent::TargetUpdated {
                session: "s-live".into(),
                captured: true,
                target: Some(ApplicationInfo {
                    id: "org.test.live".into(),
                    name: "Live".into(),
                    icon_png: None,
                }),
                context: None,
                features: vec![FEATURE_LIVE_TRANSCRIPT.into()],
            })
            .unwrap(),
        );

        // 3. Expect a tentative live_transcript while still Capturing.
        let mut last_rev = 0u64;
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            if let ProviderRequest::LiveTranscript {
                session,
                transcript,
            } = req
            {
                assert_eq!(session, "s-live");
                assert!(transcript.revision > last_rev);
                last_rev = transcript.revision;
                assert!(transcript.stable.is_empty());
                assert_eq!(transcript.tentative, "local words");
                preview_tx.send(()).unwrap();
                break;
            }
        }

        // 4. After dictateEnd, expect promotion to stable and then Complete.
        let mut saw_stable = false;
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            match req {
                ProviderRequest::LiveTranscript {
                    session,
                    transcript,
                } if session == "s-live" => {
                    assert!(transcript.revision > last_rev);
                    last_rev = transcript.revision;
                    if transcript.stable == "local words" && transcript.tentative.is_empty() {
                        saw_stable = true;
                    }
                }
                ProviderRequest::Complete {
                    session,
                    transcript,
                    post_process,
                } if session == "s-live" => {
                    assert!(saw_stable, "expected stable live_transcript before complete");
                    assert_eq!(post_process, Some(true));
                    assert_eq!(transcript.text, "local words");
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::Finished {
                            session,
                            applied: true,
                            transcript: None,
                            message: None,
                        })
                        .unwrap(),
                    );
                    break;
                }
                _ => {}
            }
        }
    });

    // Stream 1.5 s of speech then keep the capture pipe open until dictateEnd.
    let (_tone, tone_path, _) = tone_file(24_000);
    let capture_script = home.path().join("capture-live.sh");
    std::fs::write(&capture_script, format!("#!/bin/sh\ncat '{tone_path}'\nexec sleep 30\n")).unwrap();
    std::fs::set_permissions(&capture_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        capture_script.to_str().unwrap(),
        &["--asr-config", &config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );

    daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    preview_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("tentative live_transcript while capturing");
    daemon.send(r#"{"op":"dictateEnd"}"#);
    assert_eq!(daemon.next_op("transcript")["text"], "local words");
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn ddp01_uncaptured_local_uses_processor_refined_transcript_and_submit() {
    use dictation_api::wire::{encode_event, encode_ok, parse_raw_command, read_frame};
    use dictation_api::{
        BeginReply, EmptyOk, Endpoint, HelloReply, ProviderEvent, ProviderRequest, SessionPhase,
        Transcript, Transport, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    };
    use std::os::unix::net::UnixListener;

    let home = tempfile::tempdir().unwrap();
    let sock = home.path().join("provider.sock");
    let endpoint = home.path().join("endpoint.json");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::write(
        &endpoint,
        serde_json::to_vec(&Endpoint {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            transport: Transport::Unix,
            consumer: None,
            provider: Some(sock.to_string_lossy().into_owned()),
        })
        .unwrap(),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let send = |s: &mut std::os::unix::net::UnixStream, bytes: &[u8]| {
            s.write_all(bytes).unwrap();
            s.flush().unwrap();
        };

        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        let features = match cmd.parse_provider_request().unwrap() {
            ProviderRequest::Hello { features, .. } => features,
            other => panic!("expected hello, got {other:?}"),
        };
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &HelloReply {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    features,
                },
            )
            .unwrap(),
        );

        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        assert!(matches!(
            cmd.parse_provider_request().unwrap(),
            ProviderRequest::Begin
        ));
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &BeginReply {
                    session: "s-uncaptured-pp".into(),
                },
            )
            .unwrap(),
        );
        send(
            &mut stream,
            &encode_event(&ProviderEvent::TargetUpdated {
                session: "s-uncaptured-pp".into(),
                captured: false,
                target: None,
                context: None,
                features: Vec::new(),
            })
            .unwrap(),
        );

        let mut saw_processing = false;
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            match req {
                ProviderRequest::Status { session, status }
                    if session == "s-uncaptured-pp"
                        && status.phase == SessionPhase::Processing =>
                {
                    saw_processing = true;
                }
                ProviderRequest::Complete {
                    session,
                    transcript,
                    post_process,
                } if session == "s-uncaptured-pp" => {
                    assert!(
                        saw_processing,
                        "uncaptured local session must remain alive through Processing"
                    );
                    assert_eq!(post_process, Some(true));
                    assert_eq!(transcript.text, "local words");
                    assert!(!transcript.submit);
                    send(
                        &mut stream,
                        &encode_event(&ProviderEvent::Finished {
                            session,
                            applied: false,
                            transcript: Some(Transcript {
                                text: "Refined local words.".into(),
                                submit: true,
                                acked_edit_revision: None,
                            }),
                            message: None,
                        })
                        .unwrap(),
                    );
                    break;
                }
                ProviderRequest::Cancel { .. } => {
                    panic!("uncaptured local session must not cancel before post-processing");
                }
                _ => {}
            }
        }
    });

    let (_tone, path, _) = tone_file(16_000);
    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &["--asr-config", &config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );

    daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    std::thread::sleep(Duration::from_millis(80));
    daemon.send(r#"{"op":"dictateEnd"}"#);

    let insert = daemon.next_op("insertTranscript");
    assert_eq!(insert["text"], "Refined local words.");
    assert_eq!(insert["submit"], true);
    assert_eq!(daemon.next_op("transcript")["text"], "Refined local words.");
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn ddp01_visualization_levels_stay_unclipped_for_conversational_speech() {
    use dictation_api::wire::{encode_event, encode_ok, parse_raw_command, read_frame};
    use dictation_api::{
        ApplicationInfo, BeginReply, EmptyOk, Endpoint, HelloReply, ProviderEvent, ProviderRequest,
        Transport, FEATURE_VISUALIZATION, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let home = tempfile::tempdir().unwrap();
    let sock = home.path().join("provider.sock");
    let endpoint = home.path().join("endpoint.json");
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::write(
        &endpoint,
        serde_json::to_vec(&Endpoint {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            transport: Transport::Unix,
            consumer: None,
            provider: Some(sock.to_string_lossy().into_owned()),
        })
        .unwrap(),
    )
    .unwrap();

    // Build PCM chunks: silence (-200 dB, which used to latch LevelScale floor
    // to -60 dB and clip all speech > -40 dB flat to 1.0) followed by repeated
    // moderate speech (~ -24 dB RMS, amplitude ~2900).
    let silence_path = home.path().join("silence.raw");
    std::fs::write(&silence_path, vec![0u8; 2560]).unwrap();
    let speech_chunk: Vec<u8> = (0..640)
        .flat_map(|i| (((i as f64 * 0.08).sin() * 2_900.0) as i16).to_le_bytes())
        .collect();
    let speech_path = home.path().join("speech.raw");
    std::fs::write(&speech_path, &speech_chunk).unwrap();
    let capture_script = home.path().join("capture-viz.sh");
    std::fs::write(
        &capture_script,
        format!(
            "#!/bin/sh\ncat '{}'\nsleep 0.08\ni=0\nwhile [ \"$i\" -lt 40 ]; do\n  cat '{}'\n  sleep 0.04\n  i=$((i + 1))\ndone\nexec sleep 30\n",
            silence_path.display(),
            speech_path.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&capture_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (got_speech_tx, got_speech_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let send = |s: &mut std::os::unix::net::UnixStream, bytes: &[u8]| {
            s.write_all(bytes).unwrap();
            s.flush().unwrap();
        };

        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        let features = match cmd.parse_provider_request().unwrap() {
            ProviderRequest::Hello { features, .. } => features,
            other => panic!("expected hello, got {other:?}"),
        };
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &HelloReply {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    features,
                },
            )
            .unwrap(),
        );

        let frame = read_frame(&mut reader).unwrap().unwrap();
        let cmd = parse_raw_command(&frame).unwrap();
        assert!(matches!(
            cmd.parse_provider_request().unwrap(),
            ProviderRequest::Begin
        ));
        send(
            &mut stream,
            &encode_ok(
                cmd.id,
                &BeginReply {
                    session: "s-viz".into(),
                },
            )
            .unwrap(),
        );
        send(
            &mut stream,
            &encode_event(&ProviderEvent::TargetUpdated {
                session: "s-viz".into(),
                captured: true,
                target: Some(ApplicationInfo {
                    id: "org.test.viz".into(),
                    name: "Viz".into(),
                    icon_png: None,
                }),
                context: None,
                features: vec![FEATURE_VISUALIZATION.into()],
            })
            .unwrap(),
        );

        let mut speech_levels = Vec::new();
        loop {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            send(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            match req {
                ProviderRequest::Visualization { session, frame } if session == "s-viz" => {
                    if frame.level > 0.15 {
                        speech_levels.push(frame.level);
                        if speech_levels.len() == 1 {
                            let _ = got_speech_tx.send(());
                        }
                    }
                }
                ProviderRequest::Cancel { session, .. } if session == "s-viz" => break,
                _ => {}
            }
        }
        assert!(
            !speech_levels.is_empty(),
            "expected speech visualization frames"
        );
        for level in &speech_levels {
            assert!(
                *level > 0.20 && *level < 0.95,
                "moderate speech (-24 dB) must stay unclipped in (0.20, 0.95), got {level}"
            );
        }
    });

    let (_model, config, _) = working_asr_config();
    let mut daemon = Daemon::start_with_env(
        capture_script.to_str().unwrap(),
        &["--asr-config", &config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );

    daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    got_speech_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("speech visualization frame");
    daemon.send(r#"{"op":"dictateCancel"}"#);
    server.join().unwrap();
}

/// Run against the SDK's real DDP 0.1 broker, isolated from the user's service:
/// DICTATION_BROKER_EXE=/path/to/dictation-broker cargo test --test daemon broker_routes -- --ignored
#[test]
#[ignore = "requires DICTATION_BROKER_EXE"]
fn broker_routes_to_the_original_app_and_falls_back_only_on_decline() {
    use dictation_api::{
        ApplicationInfo, CORE_FEATURES, Consumer, ConsumerEvent, SessionPhase,
    };
    use std::os::unix::net::UnixStream;

    struct Broker(Child);
    impl Drop for Broker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let home = tempfile::tempdir().unwrap();
    let control = home.path().join("control.sock");
    let _broker = Broker(
        Command::new(std::env::var_os("DICTATION_BROKER_EXE").expect("broker executable"))
            .arg("run")
            .env("DICTATION_API_HOME", home.path())
            .env("DICTATION_API_NO_NATIVE_FOCUS", "1")
            .env("DICTATION_API_NO_DBUS", "1")
            .env("DICTATION_BROKER_TEST_CONTROL_SOCK", &control)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let endpoint = home.path().join("endpoint.json");
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while !endpoint.exists() || !control.exists() {
        assert!(std::time::Instant::now() < until, "broker startup");
        std::thread::sleep(Duration::from_millis(20));
    }

    let focus = |pid: u32, app: &str| {
        let mut stream = UnixStream::connect(&control).unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::json!({ "op": "focus", "pid": pid, "app": app })
        )
        .unwrap();
        stream.flush().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let val: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(val["ok"], true, "focus failed: {val}");
    };

    let all_features: Vec<String> = CORE_FEATURES.iter().map(|s| (*s).to_string()).collect();
    let a = Consumer::connect(
        ApplicationInfo {
            id: "org.test.a".into(),
            name: "App A".into(),
            icon_png: Some(test_png_icon_b64([255, 0, 0, 255])),
        },
        all_features.clone(),
        Some(&endpoint),
    )
    .unwrap();
    let mut b = RemoteConsumer::spawn(&endpoint, "org.test.b");

    let next_non_status = |client: &Consumer| loop {
        let event = client
            .next_event(Duration::from_secs(3))
            .unwrap()
            .expect("broker event");
        if !matches!(event, ConsumerEvent::Status { .. }) {
            break event;
        }
    };
    let next_non_status_b = |client: &mut RemoteConsumer| loop {
        let event = client.next_event(3000).expect("broker event b");
        if !matches!(event, ConsumerEvent::Status { .. }) {
            break event;
        }
    };
    let offer_a = |client: &Consumer| match next_non_status(client) {
        ConsumerEvent::Offer { session, .. } => session,
        e => panic!("expected offer for a, got {e:?}"),
    };
    let offer_b = |client: &mut RemoteConsumer| match next_non_status_b(client) {
        ConsumerEvent::Offer { session, .. } => session,
        e => panic!("expected offer for b, got {e:?}"),
    };

    let mut daemon = Daemon::start_with_env(
        "sleep 30",
        &[],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );

    focus(std::process::id(), "a");
    daemon.send(r#"{"op":"start","uuid":"direct"}"#);
    daemon.next_op("started");
    let session = offer_a(&a);
    // Changing focus cannot retarget the captured session.
    focus(b.pid(), "b");
    a.accept(&session, None).unwrap();
    // Wait briefly for TargetUpdated to reach the daemon before sending level.
    std::thread::sleep(Duration::from_millis(50));
    daemon.send(r#"{"op":"level","value":0.7}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Visualization { frame, .. }
            if (frame.level - 0.7).abs() < 1e-6 && frame.bands.is_none()
    ));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);

    // The next dictation may start before the older transcript arrives.
    daemon.send(r#"{"op":"start","uuid":"declined"}"#);
    daemon.next_op("started");
    let b_declined = offer_b(&mut b);
    b.call(serde_json::json!({ "op": "decline", "session": b_declined }));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");

    daemon.send(r#"{"op":"cloudTranscript","request":"one","uuid":"direct","text":"captured field","submit":true}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Transcript { transcript, .. }
            if transcript.text == "captured field" && transcript.submit
    ));
    assert!(b.next_event(50).is_none());
    a.ack(&session, true, None).unwrap();
    let result = daemon.next_op("cloudDelivery");
    assert_eq!(result["applied"], true);
    assert_eq!(result["fallback"], false);
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);

    daemon.send(
        r#"{"op":"cloudTranscript","request":"two","uuid":"declined","text":"ordinary paste"}"#,
    );
    assert_eq!(daemon.next_op("cloudDelivery")["fallback"], true);
    daemon.send(r#"{"op":"status","value":"idle"}"#);

    // Fail-closed delivery: ack(applied: false) NEVER falls back to global typing.
    daemon.send(r#"{"op":"start","uuid":"failed"}"#);
    daemon.next_op("started");
    let b_failed = offer_b(&mut b);
    b.call(serde_json::json!({ "op": "accept", "session": b_failed }));
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    daemon.send(r#"{"op":"cloudTranscript","request":"three","uuid":"failed","text":"keep out of other windows"}"#);
    assert!(matches!(
        next_non_status_b(&mut b),
        ConsumerEvent::Transcript { .. }
    ));
    b.call(serde_json::json!({
        "op": "ack",
        "session": b_failed,
        "applied": false,
        "message": "field destroyed"
    }));
    let result = daemon.next_op("cloudDelivery");
    assert_eq!(result["applied"], false);
    assert_eq!(result["fallback"], false);
    assert_eq!(result["error"], "field destroyed");

    // Overlapping queued cloud sessions keep each session's original Consumer target.
    daemon.send(r#"{"op":"cloudState","value":"idle"}"#);
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let busy_id = daemon.next_op("cloudStart")["id"].as_u64().unwrap();
    daemon.next_op("wisprKey");
    let busy = offer_b(&mut b);
    b.call(serde_json::json!({ "op": "accept", "session": busy }));
    daemon.send(r#"{"op":"start","uuid":"busy"}"#);
    daemon.next_op("started");
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");

    focus(std::process::id(), "a");
    daemon.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let queued = offer_a(&a); // Offered now, before Wispr can start this job.
    a.accept(&queued, None).unwrap();
    daemon.send(r#"{"op":"dictateEnd"}"#);
    daemon.quiet(50);
    focus(b.pid(), "b");
    daemon.send(&format!(
        r#"{{"op":"cloudState","value":"idle","id":{busy_id}}}"#
    ));
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"start","uuid":"queued"}"#);
    daemon.next_op("started");
    daemon.next_op("wisprKey");
    daemon.send(r#"{"op":"stop"}"#);
    daemon.until("done");
    // A stale completion cannot release the newer job's Wispr slot.
    daemon.send(&format!(
        r#"{{"op":"cloudState","value":"idle","id":{busy_id}}}"#
    ));
    daemon.send(r#"{"op":"cloudTranscript","request":"queued-delivery","uuid":"queued","text":"original queued app"}"#);
    match next_non_status(&a) {
        ConsumerEvent::Transcript { transcript, .. }
            if transcript.text == "original queued app" => {}
        other => panic!("expected queued transcript for a, got {other:?}"),
    }
    a.ack(&queued, true, None).unwrap();
    assert_eq!(daemon.next_op("cloudDelivery")["applied"], true);

    // Heartbeat keeps the earlier `busy` session alive past STALL_TIMEOUT (1 s) without stalling!
    std::thread::sleep(Duration::from_millis(1200));
    while let Some(ev) = b.next_event(20) {
        if let ConsumerEvent::Status { session, status } = ev {
            if session == busy {
                assert!(!status.stalled, "heartbeat must prevent stall on Processing session");
            }
        }
    }

    // Drop first daemon before starting lifecycle daemon so only one Provider handles start/begin.
    drop(daemon);
    // Drain any provider_disconnected for `busy` on b.
    while b.next_event(50).is_some() {}

    let (_model, config, _) = working_asr_config();
    let mut lifecycle = Daemon::start_with_env(
        "sleep 30",
        &["--asr-config", &config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );
    focus(std::process::id(), "a");
    // Wait until the persistent Provider worker completes `hello` with the Broker.
    let start_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let snap = loop {
        match a.start(None) {
            Ok(snap) => break snap,
            Err(dictation_api::Error::Broker(err))
                if err.code == dictation_api::error_codes::PROVIDER_UNAVAILABLE
                    && std::time::Instant::now() < start_deadline =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => panic!("consumer start failed: {err}"),
        }
    };
    let started_sid = snap.session.clone();
    let end_reply = a.end(&started_sid).unwrap();
    assert!(end_reply.accepted, "hands-free Consumer start must accept end");
    // sleep 30 has no audio -> cancels with no_speech.
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == started_sid && code == "no_speech"
    ));
    assert_eq!(lifecycle.next_op("transcript")["text"], "");

    // PTT held rejects Consumer `end` with `user_continuing`, then cancels on dictateCancel.
    lifecycle.send(r#"{"op":"dictate","backend":"local"}"#);
    let cancelled_local = offer_a(&a);
    a.accept(&cancelled_local, None).unwrap();
    let ptt_end = a.end(&cancelled_local).unwrap();
    assert!(!ptt_end.accepted, "PTT held must reject end");
    assert_eq!(ptt_end.code.as_deref(), Some("user_continuing"));
    lifecycle.send(r#"{"op":"dictateCancel"}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == cancelled_local && code == "user_cancelled"
    ));

    // Processing lifecycle & retry status.
    lifecycle.send(r#"{"op":"dictate","backend":"wispr"}"#);
    lifecycle.next_op("cloudStart");
    lifecycle.next_op("wisprKey");
    let processing = offer_a(&a);
    a.accept(&processing, None).unwrap();
    lifecycle.send(r#"{"op":"start","uuid":"processing-lifecycle"}"#);
    lifecycle.next_op("started");
    lifecycle.send(r#"{"op":"dictateEnd"}"#);
    lifecycle.next_op("wisprKey");
    assert!(matches!(
        a.next_event(Duration::from_secs(3)).unwrap(),
        Some(ConsumerEvent::Status { session, status })
            if session == processing
                && status.phase == SessionPhase::Processing
                && status.state == "ok"
                && !status.stalled
    ));
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");

    lifecycle.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let cancelled_queued = offer_a(&a);
    a.accept(&cancelled_queued, None).unwrap();
    lifecycle.send(r#"{"op":"dictateCancel"}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, .. } if session == cancelled_queued
    ));
    lifecycle.send(r#"{"op":"cloudState","value":"dismissed"}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, .. } if session == processing
    ));

    lifecycle.send(r#"{"op":"start","uuid":"external-cancel"}"#);
    lifecycle.next_op("started");
    let external = offer_a(&a);
    a.accept(&external, None).unwrap();
    lifecycle.send(r#"{"op":"dictateCancel"}"#);
    lifecycle.next_op("click");
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, .. } if session == external
    ));

    lifecycle.send(r#"{"op":"cloudState","value":"dismissed"}"#);
    lifecycle.send(r#"{"op":"start","uuid":"empty-transcript"}"#);
    lifecycle.next_op("started");
    let empty = offer_a(&a);
    a.accept(&empty, None).unwrap();
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");
    lifecycle
        .send(r#"{"op":"cloudTranscript","request":"empty","uuid":"empty-transcript","text":" "}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == empty && code == "no_speech"
    ));
    assert_eq!(lifecycle.next_op("cloudDelivery")["applied"], true);

    // Submit-only dictation (empty text + submit: true) delivers as Transcript!
    lifecycle.send(r#"{"op":"cloudState","value":"idle"}"#);
    lifecycle.send(r#"{"op":"start","uuid":"submit-only-real"}"#);
    lifecycle.next_op("started");
    let submit_only = offer_a(&a);
    a.accept(&submit_only, None).unwrap();
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");
    lifecycle.send(r#"{"op":"cloudTranscript","request":"sub","uuid":"submit-only-real","text":"","submit":true}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Transcript { session, transcript }
            if session == submit_only && transcript.text.is_empty() && transcript.submit
    ));
    a.ack(&submit_only, true, None).unwrap();
    assert_eq!(lifecycle.next_op("cloudDelivery")["applied"], true);

    // Wispr can finish without ever issuing PasteText. Its exact terminal
    // signal must cancel the accepted route even after its earlier idle.
    lifecycle.send(r#"{"op":"cloudState","value":"idle"}"#);
    lifecycle.send(r#"{"op":"start","uuid":"empty-without-paste"}"#);
    lifecycle.next_op("started");
    let empty = offer_a(&a);
    a.accept(&empty, None).unwrap();
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");
    lifecycle.send(r#"{"op":"cloudState","value":"idle"}"#);
    lifecycle.send(r#"{"op":"cloudEmpty","uuid":"empty-without-paste"}"#);
    lifecycle.next_op("cloudEmpty");
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == empty && code == "no_speech"
    ));
    lifecycle.send(r#"{"op":"cloudTranscript","request":"retired-empty","uuid":"empty-without-paste","text":"late duplicate"}"#);
    assert_eq!(lifecycle.next_op("cloudDelivery")["applied"], true);

    // A recording with no captured samples also terminates through local
    // recognition, without sending an empty Transcript/submit to the app.
    lifecycle.send(r#"{"op":"dictate","backend":"local"}"#);
    let empty_local = offer_a(&a);
    a.accept(&empty_local, None).unwrap();
    lifecycle.send(r#"{"op":"dictateEnd"}"#);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == empty_local && code == "no_speech"
    ));
    assert_eq!(lifecycle.next_op("transcript")["text"], "");

    lifecycle.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = lifecycle.next_op("cloudStart")["id"].as_u64().unwrap();
    lifecycle.next_op("wisprKey");
    let empty_retry = offer_a(&a);
    a.accept(&empty_retry, None).unwrap();
    lifecycle.send(r#"{"op":"start","uuid":"empty-local-retry"}"#);
    lifecycle.next_op("started");
    lifecycle.send(r#"{"op":"dictateEnd"}"#);
    lifecycle.next_op("wisprKey");
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");
    lifecycle.send(r#"{"op":"cloudState","value":"retrying","reason":"offline"}"#);
    lifecycle.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    assert_eq!(lifecycle.next_op("cloudEmpty")["id"], id);
    // The shim stops retrying once the local recognizer confirms no words.
    lifecycle.send(&format!(
        r#"{{"op":"cloudState","value":"empty","id":{id}}}"#
    ));
    lifecycle.next_op("cloudEmpty");
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == empty_retry && code == "no_speech"
    ));
    lifecycle.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    lifecycle.quiet(300);

    // The same empty local attempt is terminal when Wispr already went idle
    // without a paste. No follow-up cloud status is needed to clear the app.
    lifecycle.send(r#"{"op":"dictate","backend":"wispr"}"#);
    let id = lifecycle.next_op("cloudStart")["id"].as_u64().unwrap();
    lifecycle.next_op("wisprKey");
    let empty_after_idle = offer_a(&a);
    a.accept(&empty_after_idle, None).unwrap();
    lifecycle.send(r#"{"op":"start","uuid":"empty-after-idle"}"#);
    lifecycle.next_op("started");
    lifecycle.send(r#"{"op":"dictateEnd"}"#);
    lifecycle.next_op("wisprKey");
    lifecycle.send(r#"{"op":"stop"}"#);
    lifecycle.next_op("done");
    lifecycle.send(r#"{"op":"cloudState","value":"idle"}"#);
    lifecycle.send(&format!(r#"{{"op":"localAlternative","id":{id}}}"#));
    assert_eq!(lifecycle.next_op("cloudEmpty")["id"], id);
    assert!(matches!(
        next_non_status(&a),
        ConsumerEvent::Ended { session, code, .. }
            if session == empty_after_idle && code == "no_speech"
    ));

    // Real-broker end-to-end live_transcript: local ASR streams tentative preview
    // during Capturing, promotes to stable during Processing, then delivers final Transcript.
    drop(lifecycle);
    let (_live_tone, live_tone_path, _) = tone_file(24_000);
    let live_capture = home.path().join("real-broker-live-capture.sh");
    std::fs::write(
        &live_capture,
        format!("#!/bin/sh\ncat '{live_tone_path}'\nexec sleep 30\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&live_capture, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (_live_model, live_config, _) = working_asr_config();
    let mut live_daemon = Daemon::start_with_env(
        live_capture.to_str().unwrap(),
        &["--asr-config", &live_config],
        &[("DICTATION_API_HOME", home.path().to_str().unwrap())],
    );
    focus(std::process::id(), "a");
    live_daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    let live_sid = offer_a(&a);
    let snap = a.accept(&live_sid, None).unwrap();
    assert!(
        snap.features
            .iter()
            .any(|f| f == dictation_api::FEATURE_LIVE_TRANSCRIPT),
        "live_transcript must be active in real broker snapshot: {:?}",
        snap.features
    );
    let first_rev = loop {
        match next_non_status(&a) {
            ConsumerEvent::Visualization { .. } => continue,
            ConsumerEvent::LiveTranscript {
                session,
                transcript,
            } => {
                assert_eq!(session, live_sid);
                assert!(transcript.revision >= 1);
                assert!(transcript.stable.is_empty());
                assert_eq!(transcript.tentative, "local words");
                break transcript.revision;
            }
            other => panic!("expected tentative LiveTranscript, got {other:?}"),
        }
    };
    live_daemon.send(r#"{"op":"dictateEnd"}"#);
    let mut saw_stable = false;
    loop {
        match next_non_status(&a) {
            ConsumerEvent::Visualization { .. } => continue,
            ConsumerEvent::LiveTranscript {
                session,
                transcript,
            } => {
                assert_eq!(session, live_sid);
                assert!(transcript.revision > first_rev);
                if transcript.stable == "local words" && transcript.tentative.is_empty() {
                    saw_stable = true;
                }
            }
            ConsumerEvent::Transcript {
                session,
                transcript,
            } => {
                assert_eq!(session, live_sid);
                assert!(saw_stable, "expected stable LiveTranscript before final Transcript");
                assert_eq!(transcript.text, "local words");
                assert!(!transcript.submit);
                break;
            }
            other => panic!("expected stable LiveTranscript or Transcript, got {other:?}"),
        }
    }
    a.ack(&live_sid, true, None).unwrap();
    assert_eq!(live_daemon.next_op("transcript")["text"], "local words");

    // Real-broker end-to-end DDP 0.1 Rev2 processor pipeline:
    // 1) Captured local dictation runs through the processor with Consumer DictationContext.
    // 2) Uncaptured local dictation runs through the processor and returns Finished.transcript.
    // 3) Cloud dictation (post_process: false) bypasses the processor completely.
    let processor = dictation_api::Provider::connect_processor(
        "Test Processor",
        vec![dictation_api::FEATURE_CONTEXT.into()],
        Some(&endpoint),
    )
    .unwrap();
    let (proc_stop_tx, proc_stop_rx) = mpsc::channel::<()>();
    let proc_thread = std::thread::spawn(move || {
        let mut processed = Vec::new();
        while proc_stop_rx.try_recv().is_err() {
            match processor.next_event(Duration::from_millis(50)) {
                Ok(Some(dictation_api::ProviderEvent::ProcessSession {
                    session,
                    transcript,
                    captured,
                    context,
                    ..
                })) => {
                    processed.push((
                        captured,
                        transcript.text.clone(),
                        context.as_ref().and_then(|c| c.field_kind.clone()),
                    ));
                    let refined = if captured {
                        dictation_api::Transcript {
                            text: format!("Refined ({}): {}", context.and_then(|c| c.title).unwrap_or_default(), transcript.text),
                            submit: false,
                            acked_edit_revision: None,
                        }
                    } else {
                        dictation_api::Transcript {
                            text: format!("Uncaptured refined: {}", transcript.text),
                            submit: true,
                            acked_edit_revision: None,
                        }
                    };
                    processor.complete(&session, refined).unwrap();
                }
                Ok(Some(_)) | Ok(None) => {}
                Err(_) => break,
            }
        }
        processed
    });

    // 1) Captured local dictation WITH structured DictationContext.
    focus(std::process::id(), "a");
    live_daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    let proc_captured_sid = offer_a(&a);
    a.accept(
        &proc_captured_sid,
        Some(dictation_api::DictationContext {
            field_kind: Some("code".into()),
            title: Some("main.rs".into()),
            ..Default::default()
        }),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    live_daemon.send(r#"{"op":"dictateEnd"}"#);
    loop {
        match next_non_status(&a) {
            ConsumerEvent::Visualization { .. } | ConsumerEvent::LiveTranscript { .. } => continue,
            ConsumerEvent::Transcript {
                session,
                transcript,
            } => {
                assert_eq!(session, proc_captured_sid);
                assert_eq!(transcript.text, "Refined (main.rs): local words");
                assert!(!transcript.submit);
                break;
            }
            other => panic!("expected refined captured transcript, got {other:?}"),
        }
    }
    a.ack(&proc_captured_sid, true, None).unwrap();
    assert_eq!(live_daemon.next_op("transcript")["text"], "local words");

    // 2) Uncaptured local dictation (Consumer declines) -> processor refines
    //    and daemon emits insertTranscript with refined text + submit: true.
    live_daemon.send(r#"{"op":"dictate","backend":"local"}"#);
    let proc_declined_sid = offer_a(&a);
    a.decline(&proc_declined_sid).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    live_daemon.send(r#"{"op":"dictateEnd"}"#);
    let insert = live_daemon.next_op("insertTranscript");
    assert_eq!(insert["text"], "Uncaptured refined: local words");
    assert_eq!(insert["submit"], true);
    assert_eq!(
        live_daemon.next_op("transcript")["text"],
        "Uncaptured refined: local words"
    );

    // 3) Captured Wispr Cloud dictation (post_process: false) bypasses the processor.
    live_daemon.send(r#"{"op":"start","uuid":"cloud-skip-proc"}"#);
    live_daemon.next_op("started");
    let cloud_skip_sid = offer_a(&a);
    a.accept(&cloud_skip_sid, None).unwrap();
    live_daemon.send(r#"{"op":"stop"}"#);
    live_daemon.until("done");
    live_daemon.send(
        r#"{"op":"cloudTranscript","request":"skip-pp","uuid":"cloud-skip-proc","text":"already cleaned by wispr"}"#,
    );
    loop {
        match next_non_status(&a) {
            ConsumerEvent::Visualization { .. } => continue,
            ConsumerEvent::Transcript {
                session,
                transcript,
            } => {
                assert_eq!(session, cloud_skip_sid);
                assert_eq!(transcript.text, "already cleaned by wispr");
                break;
            }
            other => panic!("expected un-reprocessed cloud transcript, got {other:?}"),
        }
    }
    a.ack(&cloud_skip_sid, true, None).unwrap();
    assert_eq!(live_daemon.next_op("cloudDelivery")["applied"], true);

    let _ = proc_stop_tx.send(());
    let processed = proc_thread.join().unwrap();
    assert_eq!(
        processed,
        vec![
            (true, "local words".into(), Some("code".into())),
            (false, "local words".into(), None),
        ],
        "processor must run on local sessions (captured + uncaptured) and skip cloud"
    );
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tone_file(samples: usize) -> (tempfile::TempDir, String, Vec<u8>) {
    let pcm: Vec<u8> = (0..samples)
        .flat_map(|i| (((i as f64 * 0.05).sin() * 8_000.0) as i16).to_le_bytes())
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tone.raw");
    std::fs::write(&path, &pcm).unwrap();
    let p = path.to_string_lossy().into_owned();
    (dir, p, pcm)
}

#[test]
fn records_a_known_tone_in_order_and_reports_timing() {
    // 1 s plus a bit: 25 whole chunks and a partial one.
    let (_dir, path, pcm) = tone_file(16_000 + 100);
    let mut d = Daemon::start(&format!("cat {path}"));
    d.send(r#"{"op":"start","uuid":"session-1"}"#);
    assert_eq!(d.next_op("started")["uuid"], "session-1");

    let mut got = Vec::new();
    let mut indices = Vec::new();
    while indices.len() < 25 {
        let c = d.next_op("chunk");
        assert_eq!(c["uuid"], "session-1");
        indices.push(c["index"].as_u64().unwrap());
        assert_eq!(c["duration"], 40.0);
        let v = c["volume"].as_f64().unwrap();
        assert!(v > -20.0 && v < -9.0, "volume {v}");
        got.extend(
            base64::engine::general_purpose::STANDARD
                .decode(c["pcm"].as_str().unwrap())
                .unwrap(),
        );
    }
    d.send(r#"{"op":"stop"}"#);
    // The partial chunk comes last, then the report.
    let tail = d.next_op("chunk");
    indices.push(tail["index"].as_u64().unwrap());
    got.extend(
        base64::engine::general_purpose::STANDARD
            .decode(tail["pcm"].as_str().unwrap())
            .unwrap(),
    );
    assert_eq!(tail["duration"], 100.0 / 16.0);

    let done = d.next_op("done");
    assert_eq!(done["uuid"], "session-1");
    let t = &done["timing"];
    assert_eq!(t["micAcquisitionSucceeded"], true);
    assert!(t["recordingTime"].as_f64().unwrap() > 0.0);
    assert!(t["absoluteStopTime"].as_f64().unwrap() > 1.7e12);
    assert_eq!(t["audioDeviceName"], "test source");

    assert_eq!(
        indices,
        (0..indices.len() as u64).collect::<Vec<_>>(),
        "indices are consecutive from 0"
    );
    assert_eq!(got, pcm, "audio arrives unchanged");
}

#[test]
fn a_second_session_starts_counting_at_zero() {
    let (_dir, path, _) = tone_file(2_000);
    let mut d = Daemon::start(&format!("cat {path}"));
    for uuid in ["a", "b"] {
        d.send(&format!(r#"{{"op":"start","uuid":"{uuid}"}}"#));
        d.next_op("started");
        let first = d.next_op("chunk");
        assert_eq!(first["index"], 0);
        assert_eq!(first["uuid"], uuid);
        d.send(r#"{"op":"stop"}"#);
        loop {
            let v = d.next();
            if v["op"] == "done" {
                assert_eq!(v["uuid"], uuid);
                break;
            }
        }
    }
}

#[test]
fn no_audio_is_reported_as_a_mic_failure() {
    let mut d = Daemon::start("true");
    d.send(r#"{"op":"start","uuid":"silent"}"#);
    d.next_op("started");
    let f = d.next_op("micFailed");
    assert_eq!(f["uuid"], "silent");
}

#[test]
fn a_missing_capture_program_is_reported_as_a_mic_failure() {
    let mut d = Daemon::start("/nonexistent/capture");
    d.send(r#"{"op":"start","uuid":"x"}"#);
    let f = d.next_op("micFailed");
    assert_eq!(f["uuid"], "x");
    assert!(f["error"].as_str().unwrap().contains("cannot run"));
}

#[test]
fn closing_stdin_ends_the_process() {
    let mut d = Daemon::start("true");
    // Replace stdin with a pipe end that is already closed.
    let closed = Command::new("true")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap()
        .stdin
        .take()
        .unwrap();
    drop(std::mem::replace(&mut d.stdin, closed));
    for _ in 0..50 {
        if d.child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("daemon kept running after stdin closed");
}

/// Everything decoded from the chunks of one session, until its report.
fn collect_session(d: &mut Daemon, uuid: &str) -> (Vec<u8>, Vec<u64>) {
    let mut got = Vec::new();
    let mut indices = Vec::new();
    loop {
        let v = d.next();
        match v["op"].as_str() {
            Some("chunk") => {
                assert_eq!(v["uuid"], uuid);
                indices.push(v["index"].as_u64().unwrap());
                got.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(v["pcm"].as_str().unwrap())
                        .unwrap(),
                );
            }
            Some("done") => return (got, indices),
            Some("log") => {}
            other => panic!("unexpected message {other:?}: {v}"),
        }
    }
}

#[test]
fn recording_starts_when_the_dictation_does_and_keeps_that_audio() {
    let (_dir, path, pcm) = tone_file(2_000);
    let mut d = Daemon::start(&format!("cat {path}"));
    // Wispr's dictation begins; its request to record comes a bit later.
    d.send(r#"{"op":"status","value":"initializing"}"#);
    std::thread::sleep(Duration::from_millis(150));
    d.send(r#"{"op":"start","uuid":"early-1"}"#);
    assert_eq!(d.next_op("started")["uuid"], "early-1");
    std::thread::sleep(Duration::from_millis(100));
    d.send(r#"{"op":"stop"}"#);
    let (got, indices) = collect_session(&mut d, "early-1");
    assert_eq!(got, pcm, "the audio from before the request is all there");
    assert_eq!(indices, (0..indices.len() as u64).collect::<Vec<_>>());
}

#[test]
fn an_early_start_without_a_request_is_dropped() {
    let (_dir, path, pcm) = tone_file(2_000);
    let mut d = Daemon::start(&format!("cat {path}"));
    d.send(r#"{"op":"status","value":"initializing"}"#);
    // Longer than the daemon waits for the request: nothing may come out.
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        d.lines.try_recv().is_err(),
        "an unclaimed early start sends nothing"
    );
    // A later dictation records afresh.
    d.send(r#"{"op":"start","uuid":"late-1"}"#);
    assert_eq!(d.next_op("started")["uuid"], "late-1");
    std::thread::sleep(Duration::from_millis(100));
    d.send(r#"{"op":"stop"}"#);
    let (got, _) = collect_session(&mut d, "late-1");
    assert_eq!(got, pcm);
}

/// A local model whose server never gets ready.
fn sleeping_asr_config() -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("llama-server");
    std::fs::write(&server, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.path().join("asr.json");
    std::fs::write(&path, format!(r#"{{"server":"{}"}}"#, server.display())).unwrap();
    let p = path.to_string_lossy().into_owned();
    (dir, p)
}

/// A local model whose server cannot start.
fn broken_asr_config() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("asr.json");
    std::fs::write(&path, r#"{"server":"/nonexistent/llama-server"}"#).unwrap();
    let p = path.to_string_lossy().into_owned();
    (dir, p)
}

#[test]
fn a_dictation_of_our_own_for_wispr_holds_its_push_to_talk_key() {
    let mut d = Daemon::start("sleep 30");
    d.send(r#"{"op":"dictate","backend":"wispr"}"#);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"start","uuid":"owned"}"#);
    d.next_op("started");
    d.send(r#"{"op":"dictateEnd"}"#);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
}

fn wispr_key(action: &str, down: bool) -> Value {
    serde_json::json!({"op": "wisprKey", "action": action, "down": down})
}

#[test]
fn a_cancelled_dictation_for_wispr_clicks_its_cancel_then_lets_go() {
    let mut d = Daemon::start("true");
    d.send(r#"{"op":"dictate","backend":"wispr"}"#);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"dictateCancel"}"#);
    assert_eq!(d.next_op("click")["action"], "cancel");
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
}

#[test]
fn a_cancelled_local_dictation_is_not_transcribed() {
    let (_tone_dir, tone, _) = tone_file(16_000);
    let (_dir, config) = sleeping_asr_config();
    let mut d = Daemon::start_with(&format!("cat {tone}"), &["--asr-config", &config]);
    // As the shortcut does it: recording from the key going down.
    d.send(r#"{"op":"early"}"#);
    d.send(r#"{"op":"dictate","backend":"local"}"#);
    std::thread::sleep(Duration::from_millis(100));
    d.send(r#"{"op":"dictateCancel"}"#);
    // The next thing said is about the next dictation, not a transcript.
    d.send(r#"{"op":"dictate","backend":"wispr"}"#);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
}

#[test]
fn without_a_local_model_our_dictations_go_to_wispr() {
    let mut d = Daemon::start("true");
    d.send(r#"{"op":"dictate"}"#);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
}

#[test]
fn a_local_dictation_without_a_model_fails() {
    let mut d = Daemon::start("true");
    d.send(r#"{"op":"dictate","backend":"local"}"#);
    let f = d.next_op("transcriptFailed");
    assert!(
        f["error"].as_str().unwrap().contains("no local model"),
        "{f}"
    );
}

#[test]
fn a_local_dictation_records_and_reports_the_model_s_failure() {
    let (_tone_dir, tone, _) = tone_file(16_000);
    let (_dir, config) = broken_asr_config();
    let mut d = Daemon::start_with(&format!("cat {tone}"), &["--asr-config", &config]);
    // The local model is the default now.
    d.send(r#"{"op":"dictate"}"#);
    std::thread::sleep(Duration::from_millis(100));
    d.send(r#"{"op":"dictateEnd"}"#);
    let f = d.next_op("transcriptFailed");
    assert!(
        f["error"].as_str().unwrap().contains("llama-server ended"),
        "{f}"
    );
}

#[test]
fn wispr_s_own_dictations_are_unchanged_with_a_local_model() {
    let (_tone_dir, tone, pcm) = tone_file(2_000);
    let (_dir, config) = broken_asr_config();
    let mut d = Daemon::start_with(&format!("cat {tone}"), &["--asr-config", &config]);
    d.send(r#"{"op":"start","uuid":"w-1"}"#);
    assert_eq!(d.next_op("started")["uuid"], "w-1");
    std::thread::sleep(Duration::from_millis(100));
    d.send(r#"{"op":"stop"}"#);
    let (got, _) = collect_session(&mut d, "w-1");
    assert_eq!(got, pcm);
}

/// Key codes as the shortcut reads them on this platform.
#[cfg(target_os = "macos")]
const KEYS: (u16, u16, u16) = (61, 54, 53);
#[cfg(not(target_os = "macos"))]
const KEYS: (u16, u16, u16) = (100, 126, 1);
const RIGHT_ALT: u16 = KEYS.0;
const RIGHT_META: u16 = KEYS.1;
const ESCAPE: u16 = KEYS.2;

fn check_local_stop_sound(hands_free: bool) {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let (_tone, path, _) = tone_file(16000);
    let (model, config, _) = working_asr_config();
    let gate = model.path().join("transcription-release");
    let sound_log = model.path().join("sounds");
    let player = model.path().join("player");
    std::fs::write(
        &player,
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$WISPR_TEST_SOUND_LOG\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = Daemon::start_with_env(
        &format!("cat {path}"),
        &[
            "--asr-config",
            &config,
            "--hotkey-source",
            "stdin",
            "--hotkey",
            "local:RightCommand",
            "--player-cmd",
            player.to_str().unwrap(),
            "--local-start-sound",
            "start.wav",
            "--local-stop-sound",
            "stop.wav",
        ],
        &[
            ("WISPR_TEST_TRANSCRIPTION_GATE", gate.to_str().unwrap()),
            ("WISPR_TEST_SOUND_LOG", sound_log.to_str().unwrap()),
        ],
    );
    let sounds = || std::fs::read_to_string(&sound_log).unwrap_or_default();
    let wait_for_sound = |expected: &str, timeout: Duration| {
        let until = Instant::now() + timeout;
        while sounds() != expected {
            assert!(
                Instant::now() < until,
                "expected {expected:?}, got {:?}",
                sounds()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if hands_free {
        daemon.tap(RIGHT_META);
        std::thread::sleep(Duration::from_millis(80));
    }
    daemon.key(RIGHT_META, true);
    wait_for_sound("start.wav\n", Duration::from_secs(5));
    if hands_free {
        daemon.key(RIGHT_META, false);
        daemon.quiet(100);
        daemon.key(RIGHT_META, true);
    }
    daemon.key(RIGHT_META, false);
    // Recognition cannot finish until released. The cue must still be played
    // promptly by both hold-release and hands-free stop, exactly once.
    wait_for_sound("start.wav\nstop.wav\n", Duration::from_millis(500));
    daemon.quiet(100);
    std::fs::write(gate, "release").unwrap();
    assert_eq!(daemon.next_op("insertTranscript")["text"], "local words");
    assert_eq!(daemon.next_op("transcript")["text"], "local words");
    daemon.quiet(100);
    assert_eq!(sounds(), "start.wav\nstop.wav\n");
}

#[test]
fn local_hold_release_plays_stop_sound_before_transcription_finishes() {
    check_local_stop_sound(false);
}

#[test]
fn local_hands_free_stop_plays_stop_sound_before_transcription_finishes() {
    check_local_stop_sound(true);
}

impl Daemon {
    /// With the shortcut wispr:RightAlt + local:RightCommand fed from stdin.
    fn with_keys(capture: &str, more: &[&str]) -> Daemon {
        let mut args = vec![
            "--hotkey-source",
            "stdin",
            "--hotkey",
            "wispr:RightAlt",
            "--hotkey",
            "local:RightCommand",
            "--log-file",
            "",
        ];
        args.extend_from_slice(more);
        Daemon::start_with(capture, &args)
    }

    fn key(&mut self, key: u16, down: bool) {
        self.send(&format!(r#"{{"op":"key","key":{key},"down":{down}}}"#));
    }

    fn tap(&mut self, key: u16) {
        self.key(key, true);
        std::thread::sleep(Duration::from_millis(60));
        self.key(key, false);
    }

    /// No message but logs for `ms`.
    /// The next message with this op, whatever comes before it.
    fn until(&mut self, op: &str) -> Value {
        loop {
            let v = self.next();
            if v["op"] == op {
                return v;
            }
        }
    }

    fn quiet(&mut self, ms: u64) {
        let end = std::time::Instant::now() + Duration::from_millis(ms);
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(v) if v["op"] == "log" || v["op"] == "hideKeys" => {}
                Ok(v) => panic!("unexpected message {v}"),
                Err(_) => return,
            }
        }
    }
}

#[test]
fn wispr_s_shortcut_keys_are_hidden_from_wispr() {
    let mut d = Daemon::with_keys("true", &[]);
    let hidden = d.next_op("hideKeys");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        hidden["keys"],
        serde_json::json!([0xa5]),
        "Right Alt's VK code"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(hidden["keys"], serde_json::json!([61]));
}

#[test]
fn holding_the_wispr_shortcut_holds_wispr_s_push_to_talk_key() {
    let mut d = Daemon::with_keys("sleep 30", &[]);
    d.key(RIGHT_ALT, true);
    // Not before the press is a dictation (200 ms).
    d.quiet(120);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"start","uuid":"owned"}"#);
    d.next_op("started");
    d.key(RIGHT_ALT, false);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
    // A tap: nothing at all.
    d.tap(RIGHT_ALT);
    d.quiet(700);
}

#[test]
fn a_double_press_presses_wispr_s_hands_free_key_and_any_shortcut_ends_it() {
    let mut d = Daemon::with_keys("sleep 30", &[]);
    d.tap(RIGHT_ALT);
    std::thread::sleep(Duration::from_millis(80));
    d.key(RIGHT_ALT, true);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"start","uuid":"owned"}"#);
    d.next_op("started");
    d.key(RIGHT_ALT, false);
    // Wispr reports its dictation as it would.
    d.send(r#"{"op":"status","value":"initializing"}"#);
    d.send(r#"{"op":"popo"}"#);
    d.send(r#"{"op":"status","value":"listening"}"#);
    d.quiet(500);
    // The local shortcut stops it, as Wispr's own key would, and starts
    // nothing of its own.
    d.key(RIGHT_META, true);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
    std::thread::sleep(Duration::from_millis(400));
    d.key(RIGHT_META, false);
    d.send(r#"{"op":"status","value":"processing"}"#);
    d.send(r#"{"op":"status","value":"idle"}"#);
    d.quiet(600);
}

#[test]
fn escape_cancels_a_local_hands_free_dictation() {
    let (_tone_dir, tone, _) = tone_file(16_000 * 5);
    // A model that never loads: only a cancel ends this without text.
    let (_dir, config) = sleeping_asr_config();
    let mut d = Daemon::with_keys(&format!("cat {tone}"), &["--asr-config", &config]);
    d.tap(RIGHT_META);
    std::thread::sleep(Duration::from_millis(80));
    d.tap(RIGHT_META);
    d.quiet(500);
    d.key(ESCAPE, true);
    d.key(ESCAPE, false);
    // No transcript, no failure: dropped.
    d.quiet(800);
}

#[test]
fn a_local_dictation_ends_itself_at_the_time_limit() {
    let (_tone_dir, tone, _) = tone_file(16_000 * 5);
    let (_dir, config) = broken_asr_config();
    let mut d = Daemon::with_keys(
        &format!("cat {tone}"),
        &["--asr-config", &config, "--max-dictation-seconds", "0.5"],
    );
    d.tap(RIGHT_META);
    std::thread::sleep(Duration::from_millis(80));
    d.tap(RIGHT_META);
    // The model cannot start, so the dictation fails; the time limit or the
    // failure ends it, and the next press is a new dictation.
    let f = d.next_op("transcriptFailed");
    assert!(f["error"].as_str().unwrap().contains("llama-server"), "{f}");
    d.key(RIGHT_ALT, true);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"start","uuid":"owned"}"#);
    d.next_op("started");
    d.key(RIGHT_ALT, false);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
}

#[test]
fn the_log_file_records_the_dictations() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("logs/wispr-headless.log");
    let mut d = Daemon::start_with(
        "true",
        &[
            "--hotkey-source",
            "stdin",
            "--hotkey",
            "wispr:RightAlt",
            "--log-file",
            log.to_str().unwrap(),
        ],
    );
    d.key(RIGHT_ALT, true);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", true));
    d.send(r#"{"op":"start","uuid":"owned"}"#);
    d.next_op("started");
    d.key(RIGHT_ALT, false);
    assert_eq!(d.next_op("wisprKey"), wispr_key("ptt", false));
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("started (pid"), "{text}");
    assert!(text.contains("shortcut: down"), "{text}");
    assert!(text.contains("control: Start"), "{text}");
}

/// Whether `pid` runs (a zombie does not count).
fn running(pid: &str) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn spamming_both_shortcuts_never_runs_two_model_servers() {
    use std::os::unix::fs::PermissionsExt;
    let (_tone_dir, tone, _) = tone_file(16_000 * 30);
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    std::fs::create_dir(&pids).unwrap();
    let server = dir.path().join("llama-server");
    std::fs::write(
        &server,
        format!("#!/bin/sh\necho > {}/$$\nexec sleep 60\n", pids.display()),
    )
    .unwrap();
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = dir.path().join("asr.json");
    std::fs::write(&config, format!(r#"{{"server":"{}"}}"#, server.display())).unwrap();
    let mut d = Daemon::with_keys(
        &format!("cat {tone}"),
        &["--asr-config", config.to_str().unwrap()],
    );
    let alive = || {
        std::fs::read_dir(&pids)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| running(&e.file_name().to_string_lossy()))
            .count()
    };
    let mut most = 0;
    let mut seed: u64 = 0x1234_5678_9abc_def1;
    let mut rand = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let keys = [RIGHT_META, RIGHT_META, RIGHT_ALT, ESCAPE];
    let mut held = std::collections::BTreeSet::new();
    let end = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < end {
        let key = keys[rand(keys.len() as u64) as usize];
        let down = held.insert(key);
        if !down {
            held.remove(&key);
        }
        d.key(key, down);
        std::thread::sleep(Duration::from_millis(rand(300)));
        most = most.max(alive());
    }
    for key in held {
        d.key(key, false);
    }
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        most = most.max(alive());
    }
    assert!(most <= 1, "{most} model servers at once");
    assert!(
        std::fs::read_dir(&pids).unwrap().count() > 0,
        "the spam started local dictations"
    );
}
