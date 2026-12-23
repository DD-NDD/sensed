//! Black-box CLI subprocess and end-to-end synthetic haptics pipeline integration tests.

#![cfg(unix)]

use rustix::process::{Pid, Signal, kill_process};
use sensed_core::HapticBlock2k;
use sensed_dsp::decimator::Decimator2k;
use sensed_dsp::pipeline::{HapticsPipeline, PipelineConfig};
use sensed_proto::dualsense::{
    FLAG0_HAPTICS_SELECT, FLAG0_LEFT_TRIGGER, FLAG0_RIGHT_TRIGGER, FLAG0_RUMBLE, FLAG1_LIGHTBAR,
    REPORT_ID_OUTPUT, parse_output_report,
};
use sensed_proto::flydigi_v3::{
    CMD_REALTIME_MOTOR, MAGIC_0, MAGIC_1, REPORT_LEN, build_realtime_motor, frame_checksum,
    locate_frame,
};
use sensed_proto::trigger_effects::{
    TriggerEffect, TriggerRenderer, TriggerTuning, decode_trigger_block,
};
use std::f64::consts::PI;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sensed_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sensed")
}

fn sensed_run_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sensed-run")
}

fn verify_v3_frame(packet: &[u8; REPORT_LEN], expected_cmd: u8) -> bool {
    let Some(frame) = locate_frame(packet) else {
        return false;
    };
    frame[0] == MAGIC_0
        && frame[1] == MAGIC_1
        && frame[2] == expected_cmd
        && frame[31] == frame_checksum(frame)
}

#[test]
fn cli_help_commands_exit_zero() {
    for bin in [sensed_bin(), sensed_run_bin()] {
        let out = Command::new(bin)
            .arg("--help")
            .output()
            .expect("spawn --help");
        assert!(
            out.status.success(),
            "{bin} --help failed: status={:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.stdout.is_empty(), "{bin} --help produced empty stdout");
    }
}

#[test]
fn sensed_run_propagates_exit_code_without_daemon() {
    let tmp = TempDir::new("sensed-run-exit");
    let out = Command::new(sensed_run_bin())
        .env("XDG_RUNTIME_DIR", tmp.path())
        .args(["--profile", "test-prof", "--", "sh", "-c", "exit 42"])
        .output()
        .expect("spawn sensed-run");
    assert_eq!(
        out.status.code(),
        Some(42),
        "expected exit code 42, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

struct MockIpcServer {
    stop: Arc<AtomicBool>,
    messages: Arc<Mutex<Vec<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockIpcServer {
    fn start(sock_path: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind mock control.sock");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop_flag = Arc::clone(&stop);
        let msgs_ref = Arc::clone(&messages);
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                        let mut reader = BufReader::new(&stream).take(1024);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_ok() {
                            let trimmed = line.trim().to_owned();
                            if !trimmed.is_empty() {
                                msgs_ref
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(trimmed);
                            }
                        }
                        let _ = stream.write_all(b"ok\n");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            stop,
            messages,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("join mock ipc thread");
        }
        self.messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[test]
fn sensed_run_forwards_sigterm_and_unpins_via_ipc() {
    let tmp = TempDir::new("sensed-run-sigterm");
    let sock_dir = tmp.path().join("sensed");
    fs::create_dir_all(&sock_dir).expect("create sock dir");
    let ipc = MockIpcServer::start(&sock_dir.join("control.sock"));

    let ready_file = tmp.path().join("child.ready");
    let marker_file = tmp.path().join("child.sigterm");
    let child_script = "trap 'kill $sleep_pid 2>/dev/null || true; touch \"$MARKER\"; exit 0' TERM; \
                        touch \"$READY\"; sleep 30 & sleep_pid=$!; wait $sleep_pid";

    let mut wrapper = Command::new(sensed_run_bin())
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("READY", &ready_file)
        .env("MARKER", &marker_file)
        .args(["--profile", "sig-prof", "--", "sh", "-c", child_script])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sensed-run");

    let wait_start = Instant::now();
    while !ready_file.exists() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "child script did not become ready within 5s"
        );
        if let Some(status) = wrapper.try_wait().expect("poll wrapper") {
            panic!("sensed-run exited prematurely with {status}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let wrapper_pid = i32::try_from(wrapper.id()).expect("pid fits i32");
    let pid = Pid::from_raw(wrapper_pid).expect("valid non-zero pid");
    kill_process(pid, Signal::TERM).expect("send SIGTERM to sensed-run");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = wrapper.try_wait().expect("wait wrapper") {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "sensed-run did not exit after SIGTERM within 5s"
        );
        std::thread::sleep(Duration::from_millis(15));
    };

    let received = ipc.finish();
    assert!(
        status.success(),
        "expected clean exit 0 after trapped SIGTERM, got {:?}",
        status.code()
    );
    assert!(
        marker_file.exists(),
        "child script did not receive SIGTERM and write marker file"
    );

    let expected_pin = format!("profile.pin sig-prof {wrapper_pid}");
    let expected_unpin = format!("profile.unpin {wrapper_pid}");
    assert!(
        received.contains(&expected_pin),
        "missing {expected_pin:?} in IPC log: {received:?}"
    );
    assert!(
        received.contains(&expected_unpin),
        "missing {expected_unpin:?} in IPC log: {received:?}"
    );
}

#[test]
fn sensed_ipc_clients_fail_cleanly_without_daemon() {
    let tmp = TempDir::new("sensed-no-daemon");
    for args in [vec!["status"], vec!["profile", "list"]] {
        let out = Command::new(sensed_bin())
            .env("XDG_RUNTIME_DIR", tmp.path())
            .args(&args)
            .output()
            .expect("spawn sensed ipc client");
        assert!(
            !out.status.success(),
            "sensed {args:?} unexpectedly succeeded without daemon"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "sensed {args:?} panicked on missing socket: {stderr}"
        );
    }
}

fn synthesize_4ch_48k_haptic_block() -> HapticBlock2k {
    let mut decimator = Decimator2k::new();
    let mut blocks: Vec<HapticBlock2k> = Vec::new();
    for frame_idx in 0..768_u32 {
        #[allow(clippy::cast_possible_truncation)]
        let h_left =
            (14_000.0 * (2.0 * PI * 750.0 * f64::from(frame_idx) / 48_000.0).sin()).round() as i16;
        let h_right = h_left.saturating_neg();
        let mut frame_4ch = [0_u8; 8];
        // Channels 0/1: front stereo audio; Channels 2/3: DualSense haptic PCM.
        frame_4ch[0..2].copy_from_slice(&1000_i16.to_le_bytes());
        frame_4ch[2..4].copy_from_slice(&(-1000_i16).to_le_bytes());
        frame_4ch[4..6].copy_from_slice(&h_left.to_le_bytes());
        frame_4ch[6..8].copy_from_slice(&h_right.to_le_bytes());

        let extracted_l = i16::from_le_bytes([frame_4ch[4], frame_4ch[5]]);
        let extracted_r = i16::from_le_bytes([frame_4ch[6], frame_4ch[7]]);
        if let Some(block) = decimator.push(extracted_l, extracted_r) {
            blocks.push(block);
        }
    }
    blocks.pop().expect("768 frames yield 2x 8ms HapticBlock2k")
}

#[test]
fn synthetic_end_to_end_dualsense_audio_triggers_to_v3_motor_packets() {
    // 1. Parse a rumble-enabled DualSense 0x02 Output Report -> has_rumble() == true.
    let mut rumble_report = [0_u8; 48];
    rumble_report[0] = REPORT_ID_OUTPUT;
    rumble_report[1] =
        FLAG0_RUMBLE | FLAG0_HAPTICS_SELECT | FLAG0_LEFT_TRIGGER | FLAG0_RIGHT_TRIGGER;
    rumble_report[3] = 150;
    rumble_report[4] = 210;
    // Left trigger: 0x21 Feedback on zone 7 (mask = 0x0080), force 5 at bits 21..23 (fx[5] >> 5).
    rumble_report[22] = 0x21;
    rumble_report[23] = 0x80;
    rumble_report[27] = 5 << 5;
    // Right trigger: 0x25 Weapon bitmask 0x0048 -> start_zone=3, end_zone=6, strength=5 (raw 4).
    rumble_report[11] = 0x25;
    rumble_report[12..14].copy_from_slice(&0x0048_u16.to_le_bytes());
    rumble_report[14] = 4;

    let out1 = parse_output_report(&rumble_report).expect("valid initial 0x02 output report");
    assert!(out1.has_rumble());

    let (mut active_rumble_low, mut active_rumble_high) = (0_u8, 0_u8);
    if out1.has_rumble() {
        active_rumble_low = out1.rumble_low;
        active_rumble_high = out1.rumble_high;
    }
    assert_eq!((active_rumble_low, active_rumble_high), (210, 150));

    let left_fx = decode_trigger_block(&out1.left_trigger.expect("left trigger block"));
    assert_eq!(
        left_fx,
        TriggerEffect::Feedback {
            start_zone: 7,
            strength: 6,
        }
    );
    let right_fx = decode_trigger_block(&out1.right_trigger.expect("right trigger block"));
    assert_eq!(
        right_fx,
        TriggerEffect::Weapon {
            start_zone: 3,
            end_zone: 6,
            strength: 5,
        }
    );

    // 2. Subsequent LED-only / trigger-only 0x02 Output Report -> has_rumble() == false retains rumble.
    let mut led_trig_only = [0_u8; 48];
    led_trig_only[0] = REPORT_ID_OUTPUT;
    led_trig_only[1] = FLAG0_RIGHT_TRIGGER;
    led_trig_only[2] = FLAG1_LIGHTBAR;
    led_trig_only[11] = 0x25;
    led_trig_only[12..14].copy_from_slice(&0x0048_u16.to_le_bytes());
    led_trig_only[14] = 4;
    led_trig_only[45..48].copy_from_slice(&[0x10, 0x80, 0xFF]);

    let out2 = parse_output_report(&led_trig_only).expect("valid LED/trigger-only 0x02 report");
    assert!(!out2.has_rumble());
    if out2.has_rumble() {
        active_rumble_low = out2.rumble_low;
        active_rumble_high = out2.rumble_high;
    }
    assert_eq!((active_rumble_low, active_rumble_high), (210, 150));

    // 3. Render triggers (including fast right-trigger pull jumping past end_zone=6 straight to zone 9).
    let tuning = TriggerTuning::default();
    let mut left_renderer = TriggerRenderer::default();
    let mut right_renderer = TriggerRenderer::default();
    let (lt_pre, lt_pre_burst) = left_renderer.render(left_fx, 0, tuning);
    let (rt_pre, rt_pre_burst) = right_renderer.render(right_fx, 0, tuning);
    assert!(lt_pre.iter().all(|&s| s == 0) && !lt_pre_burst);
    assert!(rt_pre.iter().all(|&s| s == 0) && !rt_pre_burst);

    let (lt_samples, lt_burst) = left_renderer.render(left_fx, 210, tuning);
    assert!(!lt_burst && lt_samples.iter().any(|&s| s != 0));
    let (rt_samples, rt_burst) = right_renderer.render(right_fx, 255, tuning);
    assert!(rt_burst && rt_samples.iter().any(|&s| s != 0));

    // 4. Feed 4ch 48 kHz synthetic audio -> HapticBlock2k -> HapticsPipeline -> 0x57 packets.
    let haptic_block = synthesize_4ch_48k_haptic_block();
    let mut pipeline = HapticsPipeline::new();
    let tick = pipeline.render_pair(
        &PipelineConfig::default(),
        Some(&haptic_block),
        active_rumble_low,
        active_rumble_high,
        lt_samples,
        rt_samples,
        lt_burst,
        rt_burst,
    );
    assert!(tick.first_half.enable_grips && tick.first_half.enable_trigger);
    assert!(tick.second_half.enable_grips && tick.second_half.enable_trigger);

    for half in [tick.first_half, tick.second_half] {
        let mut packet = build_realtime_motor(&half, true);
        assert_eq!(packet.len(), REPORT_LEN);
        assert_eq!(packet[0..4], [0x00, MAGIC_0, MAGIC_1, CMD_REALTIME_MOTOR]);
        assert!(verify_v3_frame(&packet, CMD_REALTIME_MOTOR));
        packet[32] ^= 0x01;
        assert!(!verify_v3_frame(&packet, CMD_REALTIME_MOTOR));
    }
}
