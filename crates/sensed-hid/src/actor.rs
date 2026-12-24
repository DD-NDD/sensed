//! Non-blocking dual-actor HID runtime separating realtime `0x57` writes from
//! `0xEF` IMU demuxing, `0x01` battery polling, and RAM-4 RGB transactions.

use crate::{HidTransport, RgbState, color_within_tolerance};
use sensed_core::{BatteryState, MotionSample, MotorFrame, RgbColor};
use sensed_proto::flydigi_v3::{
    CMD_RAM_READ, CMD_RAM_WRITE, DEVICE_TYPE_APEX6_PRO, RAM_LIGHTING_ID, REPORT_LEN,
    build_get_info, build_motor_disable, build_motor_enable, build_realtime_motor,
    build_set_raw_routing, parse_device_info, parse_operator_motion,
};
use sensed_proto::lighting::{
    RAM_CHUNK_SIZE, build_ram_info_request, build_ram_read_request, build_ram_write_abort,
    build_ram_write_begin, build_ram_write_chunk, build_ram_write_commit, build_solid_lighting_ram,
    parse_lighting_ram, parse_ram_block, parse_ram_commit, parse_ram_info, ram_crc32,
    ram_reply_payload,
};
use std::fs;
use std::io;
#[cfg(unix)]
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DONGLE_SLEEP_GAP: Duration = Duration::from_millis(1500);
const WAKE_KICK_MIN_INTERVAL: Duration = Duration::from_millis(2000);
const RAM_TRANSACTION_GAP: Duration = Duration::from_millis(220);
const RAM_REPLY_TIMEOUT: Duration = Duration::from_millis(750);
const SHUTDOWN_RESTORE_TIMEOUT: Duration = Duration::from_millis(1500);
const SHUTDOWN_RESTORE_ATTEMPTS: usize = 3;

fn elapsed_ms(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Shared lock-free/low-contention telemetry updated by the HID actors.
#[derive(Debug, Default)]
pub struct HidTelemetry {
    /// Set to `true` if either actor hit a fatal transport disconnect.
    pub disconnected: AtomicBool,
    /// Number of transient write retries (`0x57` / `0x53`).
    pub write_retries: AtomicU64,
    /// Number of automatic `0x53` motor re-arms after dongle sleep -> wake.
    pub dongle_wake_rearms: AtomicU64,
    /// Successful RAM-4 RGB writes committed.
    pub rgb_writes: AtomicU64,
    /// Current `RgbState` encoded as `u8` (`0=Ready, 1=PausedAtLimit, 2=Degraded`).
    pub rgb_state: AtomicU8,
    /// Realtime `0x57` frames successfully written.
    pub haptic_frames: AtomicU64,
    /// Latest decoded battery state from `0x01`.
    pub battery: Mutex<Option<BatteryState>>,
    /// Latest decoded IMU sample from `0xEF`.
    pub latest_motion: Mutex<Option<MotionSample>>,
    /// Runtime enable flag for RGB lightbar writes.
    rgb_enabled: AtomicBool,
    /// Set by reader when `0xEF` resumes after `DONGLE_SLEEP_GAP`.
    wake_pending: AtomicBool,
    /// Set by `HidActorHandle::notify_input_activity` on evdev activity.
    input_activity: AtomicBool,
    /// Milliseconds since actor spawn when the last `0xEF` packet arrived.
    last_ef_ms: AtomicU64,
    /// Maximum allowed RAM-4 RGB writes (`0` = unlimited).
    max_rgb_writes: AtomicU64,
}

impl HidTelemetry {
    /// Reads the current RGB health state.
    #[must_use]
    pub fn rgb_state(&self) -> RgbState {
        match self.rgb_state.load(Ordering::Acquire) {
            1 => RgbState::PausedAtLimit,
            2 => RgbState::Degraded,
            _ => RgbState::Ready,
        }
    }

    fn set_rgb_state(&self, st: RgbState) {
        let code = match st {
            RgbState::Ready => 0,
            RgbState::PausedAtLimit => 1,
            RgbState::Degraded => 2,
        };
        self.rgb_state.store(code, Ordering::Release);
    }

    /// Updates `max_rgb_writes` (`0` = unlimited) and resumes immediately if paused.
    pub fn set_max_rgb_writes(&self, max: u64) {
        self.max_rgb_writes.store(max, Ordering::Release);
        if self.rgb_state() == RgbState::PausedAtLimit
            && (max == 0 || self.rgb_writes.load(Ordering::Acquire) < max)
        {
            self.set_rgb_state(RgbState::Ready);
        }
    }

    /// Enables or disables RGB lightbar writes dynamically.
    pub fn set_rgb_enabled(&self, enabled: bool) {
        self.rgb_enabled.store(enabled, Ordering::Release);
    }

    /// Returns whether RGB lightbar writes are currently enabled.
    #[must_use]
    pub fn rgb_enabled(&self) -> bool {
        self.rgb_enabled.load(Ordering::Acquire)
    }

    /// Returns the latest IMU motion sample.
    #[must_use]
    pub fn motion(&self) -> Option<MotionSample> {
        *self
            .latest_motion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the latest battery state.
    #[must_use]
    pub fn battery(&self) -> Option<BatteryState> {
        *self
            .battery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Configuration for the non-blocking RGB state machine inside the HID writer actor.
#[derive(Debug, Clone)]
pub struct RgbActorConfig {
    /// Enable host-driven RGB lightbar updates.
    pub enabled: bool,
    /// Minimum interval between RAM-4 writes.
    pub min_interval: Duration,
    /// Per-channel delta threshold (`0..=255`) ignoring negligible changes.
    pub color_tolerance: u8,
    /// Maximum RAM-4 writes (`0` = unlimited).
    pub max_writes: u64,
    /// Persistent backup path for restoring original RAM-4 on shutdown / post-crash.
    pub backup_path: PathBuf,
}

enum ControlCmd {
    GetInfo,
    SetRawImu(bool),
    SetRgb(RgbColor),
}

enum RamMsg {
    Reply {
        cmd: u8,
        mode: u8,
        payload: [u8; 28],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RamPurpose {
    BackupOrRestore,
    StartupRestore,
    ApplyColor,
    ShutdownRestore,
}

enum RamPhase {
    Idle,
    ReadInfo {
        purpose: RamPurpose,
        started: Instant,
    },
    ReadBlock {
        purpose: RamPurpose,
        expected_len: usize,
        expected_crc: u32,
        index: u8,
        buf: Vec<u8>,
        started: Instant,
    },
    WriteBegin {
        purpose: RamPurpose,
        data: Vec<u8>,
        crc: u32,
        color: Option<RgbColor>,
        started: Instant,
    },
    WriteChunk {
        purpose: RamPurpose,
        data: Vec<u8>,
        crc: u32,
        offset: usize,
        color: Option<RgbColor>,
        started: Instant,
    },
    WriteCommit {
        purpose: RamPurpose,
        len: u16,
        crc: u32,
        color: Option<RgbColor>,
        started: Instant,
    },
}

struct RgbStateMachine {
    cfg: RgbActorConfig,
    phase: RamPhase,
    next_ready_at: Instant,
    last_write_at: Option<Instant>,
    last_color: Option<RgbColor>,
    backup: Option<Vec<u8>>,
    dirty: bool,
    startup_restore_pending: bool,
    shutdown_verified: bool,
    pending_color: Option<RgbColor>,
}

impl RgbStateMachine {
    fn new(cfg: RgbActorConfig) -> Self {
        Self {
            cfg,
            phase: RamPhase::Idle,
            next_ready_at: Instant::now(),
            last_write_at: None,
            last_color: None,
            backup: None,
            dirty: false,
            startup_restore_pending: false,
            shutdown_verified: false,
            pending_color: None,
        }
    }

    fn is_idle(&self) -> bool {
        matches!(self.phase, RamPhase::Idle)
    }

    fn start_read_info<W: HidTransport>(
        &mut self,
        writer: &mut W,
        purpose: RamPurpose,
    ) -> io::Result<()> {
        writer.write_report(&build_ram_info_request(RAM_LIGHTING_ID))?;
        self.phase = RamPhase::ReadInfo {
            purpose,
            started: Instant::now(),
        };
        Ok(())
    }

    fn start_write_begin<W: HidTransport>(
        &mut self,
        writer: &mut W,
        purpose: RamPurpose,
        data: Vec<u8>,
        color: Option<RgbColor>,
    ) -> io::Result<()> {
        let len = u16::try_from(data.len()).map_err(io::Error::other)?;
        let crc = ram_crc32(&data);
        writer.write_report(&build_ram_write_begin(RAM_LIGHTING_ID, len, crc))?;
        self.phase = RamPhase::WriteBegin {
            purpose,
            data,
            crc,
            color,
            started: Instant::now(),
        };
        Ok(())
    }

    fn queue_color(&mut self, color: RgbColor, telemetry: &HidTelemetry) {
        if !telemetry.rgb_enabled.load(Ordering::Acquire) {
            return;
        }
        if let Some(prev) = self.last_color
            && color_within_tolerance(prev, color, self.cfg.color_tolerance)
        {
            self.pending_color = None;
            return;
        }
        self.pending_color = Some(color);
        let max_w = telemetry.max_rgb_writes.load(Ordering::Acquire);
        if max_w > 0 && telemetry.rgb_writes.load(Ordering::Acquire) >= max_w {
            telemetry.set_rgb_state(RgbState::PausedAtLimit);
        }
    }

    fn fail_non_fatal(&mut self, writer: &mut impl HidTransport, telemetry: &HidTelemetry) {
        let _ = writer.write_report(&build_ram_write_abort());
        self.phase = RamPhase::Idle;
        self.next_ready_at = Instant::now() + RAM_TRANSACTION_GAP;
        telemetry.set_rgb_state(RgbState::Degraded);
    }

    fn step<W: HidTransport>(
        &mut self,
        writer: &mut W,
        ram_rx: &Receiver<RamMsg>,
        telemetry: &HidTelemetry,
    ) {
        // First handle any reply packet received from the Reader actor.
        while let Ok(RamMsg::Reply { cmd, mode, payload }) = ram_rx.try_recv() {
            self.on_reply(writer, cmd, mode, payload, telemetry);
        }

        // Check timeouts without blocking the writer loop.
        let timed_out = match &self.phase {
            RamPhase::Idle => false,
            RamPhase::ReadInfo { started, .. }
            | RamPhase::ReadBlock { started, .. }
            | RamPhase::WriteBegin { started, .. }
            | RamPhase::WriteChunk { started, .. }
            | RamPhase::WriteCommit { started, .. } => started.elapsed() >= RAM_REPLY_TIMEOUT,
        };
        if timed_out {
            tracing::debug!("RAM-4 RGB reply timed out; marking Degraded");
            self.fail_non_fatal(writer, telemetry);
            return;
        }

        // Kick off pending color write if idle and rate-limit cooldown elapsed.
        if self.is_idle()
            && Instant::now() >= self.next_ready_at
            && let Some(color) = self.pending_color
        {
            if !telemetry.rgb_enabled.load(Ordering::Acquire) {
                self.pending_color = None;
                return;
            }
            let max_w = telemetry.max_rgb_writes.load(Ordering::Acquire);
            if max_w > 0 && telemetry.rgb_writes.load(Ordering::Acquire) >= max_w {
                telemetry.set_rgb_state(RgbState::PausedAtLimit);
                return;
            }
            if let Some(last) = self.last_write_at
                && last.elapsed() < self.cfg.min_interval
            {
                return;
            }
            let ram = build_solid_lighting_ram(color, 100, false);
            self.pending_color = None;
            self.dirty = true;
            if self
                .start_write_begin(writer, RamPurpose::ApplyColor, ram, Some(color))
                .is_err()
            {
                self.fail_non_fatal(writer, telemetry);
            }
        }
    }

    fn finish_read(
        &mut self,
        writer: &mut impl HidTransport,
        purpose: RamPurpose,
        buf: Vec<u8>,
        telemetry: &HidTelemetry,
    ) {
        self.next_ready_at = Instant::now() + RAM_TRANSACTION_GAP;
        match purpose {
            RamPurpose::BackupOrRestore => {
                if parse_lighting_ram(&buf).is_some() {
                    if let Ok(stale) = fs::read(&self.cfg.backup_path)
                        && parse_lighting_ram(&stale).is_some()
                        && stale != buf
                    {
                        self.backup = Some(stale.clone());
                        self.startup_restore_pending = true;
                        if self
                            .start_write_begin(writer, RamPurpose::StartupRestore, stale, None)
                            .is_err()
                        {
                            self.fail_non_fatal(writer, telemetry);
                        }
                    } else {
                        if let Some(parent) = self.cfg.backup_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let tmp_path = self.cfg.backup_path.with_extension("bin.tmp");
                        if fs::write(&tmp_path, &buf).is_ok() {
                            let _ = fs::rename(&tmp_path, &self.cfg.backup_path);
                        }
                        self.backup = Some(buf);
                    }
                }
            }
            RamPurpose::StartupRestore => {
                if let Some(ref expected) = self.backup
                    && &buf == expected
                {
                    self.startup_restore_pending = false;
                } else {
                    telemetry.set_rgb_state(RgbState::Degraded);
                }
            }
            RamPurpose::ShutdownRestore => {
                if let Some(ref expected) = self.backup
                    && &buf == expected
                {
                    self.shutdown_verified = true;
                    let _ = fs::remove_file(&self.cfg.backup_path);
                } else {
                    telemetry.set_rgb_state(RgbState::Degraded);
                }
            }
            RamPurpose::ApplyColor => {}
        }
    }

    fn on_read_block<W: HidTransport>(
        &mut self,
        writer: &mut W,
        job: (RamPurpose, usize, u32, u8, Vec<u8>),
        payload: &[u8; 28],
        telemetry: &HidTelemetry,
    ) {
        let (purpose, expected_len, expected_crc, index, mut buf) = job;
        let blk = parse_ram_block(payload);
        if blk.status != 0 || blk.index != index || blk.data.is_empty() {
            self.fail_non_fatal(writer, telemetry);
            return;
        }
        let take = blk.data.len().min(expected_len.saturating_sub(buf.len()));
        buf.extend_from_slice(&blk.data[..take]);
        if buf.len() < expected_len {
            if index == u8::MAX {
                self.fail_non_fatal(writer, telemetry);
                return;
            }
            let next_idx = index + 1;
            if writer
                .write_report(&build_ram_read_request(RAM_LIGHTING_ID, next_idx))
                .is_err()
            {
                self.fail_non_fatal(writer, telemetry);
                return;
            }
            self.phase = RamPhase::ReadBlock {
                purpose,
                expected_len,
                expected_crc,
                index: next_idx,
                buf,
                started: Instant::now(),
            };
        } else if ram_crc32(&buf) != expected_crc {
            self.fail_non_fatal(writer, telemetry);
        } else {
            self.finish_read(writer, purpose, buf, telemetry);
        }
    }

    fn on_write_commit<W: HidTransport>(
        &mut self,
        writer: &mut W,
        job: (RamPurpose, u16, u32, Option<RgbColor>),
        payload: &[u8; 28],
        telemetry: &HidTelemetry,
    ) {
        let (purpose, len, crc, color) = job;
        let commit = parse_ram_commit(payload);
        self.next_ready_at = Instant::now() + RAM_TRANSACTION_GAP;
        if commit.status != 0 || commit.length != len || commit.crc32 != crc {
            self.fail_non_fatal(writer, telemetry);
            return;
        }
        match purpose {
            RamPurpose::ApplyColor => {
                if let Some(c) = color {
                    self.last_color = Some(c);
                }
                telemetry.rgb_writes.fetch_add(1, Ordering::Release);
                telemetry.set_rgb_state(RgbState::Ready);
                self.last_write_at = Some(Instant::now());
            }
            RamPurpose::StartupRestore => {
                if self
                    .start_read_info(writer, RamPurpose::StartupRestore)
                    .is_err()
                {
                    self.fail_non_fatal(writer, telemetry);
                }
            }
            RamPurpose::ShutdownRestore => {
                if self
                    .start_read_info(writer, RamPurpose::ShutdownRestore)
                    .is_err()
                {
                    self.fail_non_fatal(writer, telemetry);
                }
            }
            RamPurpose::BackupOrRestore => {}
        }
    }

    fn on_write_chunk<W: HidTransport>(
        &mut self,
        writer: &mut W,
        job: (RamPurpose, Vec<u8>, u32, usize, Option<RgbColor>),
        status: u8,
        telemetry: &HidTelemetry,
    ) {
        let (purpose, data, crc, offset, color) = job;
        if status != 0 {
            self.fail_non_fatal(writer, telemetry);
            return;
        }
        if offset < data.len() {
            let end = (offset + RAM_CHUNK_SIZE).min(data.len());
            let off_u16 = u16::try_from(offset).unwrap_or(0);
            if writer
                .write_report(&build_ram_write_chunk(off_u16, &data[offset..end]))
                .is_err()
            {
                self.fail_non_fatal(writer, telemetry);
                return;
            }
            self.phase = RamPhase::WriteChunk {
                purpose,
                data,
                crc,
                offset: end,
                color,
                started: Instant::now(),
            };
            return;
        }
        let len_u16 = u16::try_from(data.len()).unwrap_or(0);
        if writer
            .write_report(&build_ram_write_commit(len_u16, crc))
            .is_err()
        {
            self.fail_non_fatal(writer, telemetry);
            return;
        }
        self.phase = RamPhase::WriteCommit {
            purpose,
            len: len_u16,
            crc,
            color,
            started: Instant::now(),
        };
    }

    fn on_reply<W: HidTransport>(
        &mut self,
        writer: &mut W,
        cmd: u8,
        mode: u8,
        payload: [u8; 28],
        telemetry: &HidTelemetry,
    ) {
        let phase = std::mem::replace(&mut self.phase, RamPhase::Idle);
        match phase {
            RamPhase::ReadInfo { purpose, .. } if cmd == CMD_RAM_READ && mode == 1 => {
                let info = parse_ram_info(&payload);
                if info.status != 0
                    || info.ram_id != RAM_LIGHTING_ID
                    || info.length == 0
                    || info.length > 4096
                    || writer
                        .write_report(&build_ram_read_request(RAM_LIGHTING_ID, 0))
                        .is_err()
                {
                    self.fail_non_fatal(writer, telemetry);
                    return;
                }
                self.phase = RamPhase::ReadBlock {
                    purpose,
                    expected_len: usize::from(info.length),
                    expected_crc: info.crc32,
                    index: 0,
                    buf: Vec::with_capacity(usize::from(info.length)),
                    started: Instant::now(),
                };
            }
            RamPhase::ReadBlock {
                purpose,
                expected_len,
                expected_crc,
                index,
                buf,
                ..
            } if cmd == CMD_RAM_READ && mode == 0 => {
                self.on_read_block(
                    writer,
                    (purpose, expected_len, expected_crc, index, buf),
                    &payload,
                    telemetry,
                );
            }
            RamPhase::WriteBegin {
                purpose,
                data,
                crc,
                color,
                ..
            } if cmd == CMD_RAM_WRITE && mode == 0 => {
                self.on_write_chunk(
                    writer,
                    (purpose, data, crc, 0, color),
                    payload[1],
                    telemetry,
                );
            }
            RamPhase::WriteChunk {
                purpose,
                data,
                crc,
                offset,
                color,
                ..
            } if cmd == CMD_RAM_WRITE && mode == 1 => {
                self.on_write_chunk(
                    writer,
                    (purpose, data, crc, offset, color),
                    payload[1],
                    telemetry,
                );
            }
            RamPhase::WriteCommit {
                purpose,
                len,
                crc,
                color,
                ..
            } if cmd == CMD_RAM_WRITE && mode == 2 => {
                self.on_write_commit(writer, (purpose, len, crc, color), &payload, telemetry);
            }
            other => {
                self.phase = other;
            }
        }
    }
}

/// Dual-thread actor handle giving lock-free realtime `0x57` writes and `0xEF` IMU reads.
pub struct HidActorHandle {
    motor_tx: SyncSender<MotorFrame>,
    ctrl_tx: SyncSender<ControlCmd>,
    writer_stop: Arc<AtomicBool>,
    reader_stop: Arc<AtomicBool>,
    telemetry: Arc<HidTelemetry>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl HidActorHandle {
    /// Spawns the Reader/Demuxer and prioritized Writer threads for a split transport pair.
    ///
    /// # Errors
    /// Returns an `io::Error` if OS thread creation fails.
    pub fn spawn<R, W>(
        reader: R,
        writer: W,
        rgb_cfg: RgbActorConfig,
        initial_battery: Option<BatteryState>,
        enable_imu: bool,
    ) -> io::Result<Self>
    where
        R: HidTransport + 'static,
        W: HidTransport + 'static,
    {
        let telemetry = Arc::new(HidTelemetry::default());
        telemetry
            .max_rgb_writes
            .store(rgb_cfg.max_writes, Ordering::Release);
        telemetry
            .rgb_enabled
            .store(rgb_cfg.enabled, Ordering::Release);
        *telemetry
            .battery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = initial_battery;

        let writer_stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::new(AtomicBool::new(false));
        let epoch = Instant::now();
        let (motor_tx, motor_rx) = mpsc::sync_channel::<MotorFrame>(4);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<ControlCmd>(16);
        let (ram_tx, ram_rx) = mpsc::channel::<RamMsg>();

        let r_stop = Arc::clone(&reader_stop);
        let r_tel = Arc::clone(&telemetry);
        let reader_thread = thread::Builder::new()
            .name("sensed-hid-rd".to_owned())
            .spawn(move || run_reader_loop(reader, epoch, &r_stop, &r_tel, &ram_tx))?;

        let w_stop = Arc::clone(&writer_stop);
        let w_tel = Arc::clone(&telemetry);
        let writer_thread = thread::Builder::new()
            .name("sensed-hid-wr".to_owned())
            .spawn(move || {
                run_writer_loop(
                    writer, rgb_cfg, enable_imu, epoch, &w_stop, &w_tel, &motor_rx, &ctrl_rx,
                    &ram_rx,
                );
            })?;

        Ok(Self {
            motor_tx,
            ctrl_tx,
            writer_stop,
            reader_stop,
            telemetry,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        })
    }

    /// Submits one realtime 4 ms [`MotorFrame`] without blocking the caller.
    pub fn send_motor_frame(&self, frame: MotorFrame) {
        let _ = self.motor_tx.try_send(frame);
    }

    /// Queues a non-blocking `0x01 GetInfo` battery refresh.
    pub fn request_battery_refresh(&self) {
        let _ = self.ctrl_tx.try_send(ControlCmd::GetInfo);
    }

    /// Queues an RGB lightbar color update (throttled and tolerance-filtered in the actor).
    pub fn set_lightbar(&self, color: RgbColor) {
        let _ = self.ctrl_tx.try_send(ControlCmd::SetRgb(color));
    }

    /// Queues enabling/disabling raw `0xEF` IMU streaming.
    pub fn set_raw_imu(&self, enable: bool) {
        let _ = self.ctrl_tx.try_send(ControlCmd::SetRawImu(enable));
    }

    /// Signals active `evdev` input so the writer can kick `0x11` if `0xEF` has gone silent
    /// across a dongle sleep/wake cycle (non-blocking).
    pub fn notify_input_activity(&self) {
        self.telemetry.input_activity.store(true, Ordering::Release);
    }

    /// Returns shared live telemetry.
    #[must_use]
    pub fn telemetry(&self) -> &Arc<HidTelemetry> {
        &self.telemetry
    }
}

impl Drop for HidActorHandle {
    fn drop(&mut self) {
        self.writer_stop.store(true, Ordering::Release);
        if let Some(h) = self.writer_thread.take() {
            let _ = h.join();
        }
        self.reader_stop.store(true, Ordering::Release);
        if let Some(h) = self.reader_thread.take() {
            let _ = h.join();
        }
    }
}

fn run_reader_loop<R: HidTransport>(
    mut reader: R,
    epoch: Instant,
    stop: &AtomicBool,
    tel: &HidTelemetry,
    ram_tx: &mpsc::Sender<RamMsg>,
) {
    let mut buf = [0_u8; 64];
    let sleep_gap_ms = u64::try_from(DONGLE_SLEEP_GAP.as_millis()).unwrap_or(1500);
    while !stop.load(Ordering::Acquire) {
        let n = match reader.try_read_report(&mut buf) {
            Ok(0) => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(error = %e, "HID reader disconnected");
                tel.disconnected.store(true, Ordering::Release);
                break;
            }
        };
        let slice = &buf[..n];
        if let Some(sample) = parse_operator_motion(slice) {
            let now_ms = elapsed_ms(epoch);
            let prev_ms = tel.last_ef_ms.swap(now_ms, Ordering::AcqRel);
            if now_ms.saturating_sub(prev_ms) > sleep_gap_ms {
                tel.wake_pending.store(true, Ordering::Release);
            }
            *tel.latest_motion
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sample);
            continue;
        }
        if let Some(info) = parse_device_info(slice)
            && info.device_type == DEVICE_TYPE_APEX6_PRO
            && let Some(bat) = info.battery
        {
            *tel.battery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bat);
            continue;
        }
        for (cmd, mode) in [
            (CMD_RAM_READ, 1),
            (CMD_RAM_READ, 0),
            (CMD_RAM_WRITE, 0),
            (CMD_RAM_WRITE, 1),
            (CMD_RAM_WRITE, 2),
        ] {
            if let Some(payload) = ram_reply_payload(slice, cmd, mode) {
                let _ = ram_tx.send(RamMsg::Reply { cmd, mode, payload });
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer_loop<W: HidTransport>(
    mut writer: W,
    rgb_cfg: RgbActorConfig,
    enable_imu: bool,
    epoch: Instant,
    stop: &AtomicBool,
    tel: &HidTelemetry,
    motor_rx: &Receiver<MotorFrame>,
    ctrl_rx: &Receiver<ControlCmd>,
    ram_rx: &Receiver<RamMsg>,
) {
    #[cfg(unix)]
    if let Some(one) = NonZeroU64::new(1) {
        let _ = rustix::thread::set_current_timer_slack(Some(one));
    }
    for pkt in &build_motor_enable(true) {
        if write_retry(&mut writer, pkt, tel).is_err() {
            tel.disconnected.store(true, Ordering::Release);
            return;
        }
    }
    if enable_imu {
        let _ = write_retry(&mut writer, &build_set_raw_routing(true), tel);
    }

    let mut rgb = RgbStateMachine::new(rgb_cfg);
    if rgb.cfg.enabled {
        let _ = rgb.start_read_info(&mut writer, RamPurpose::BackupOrRestore);
    }

    let sleep_gap_ms = u64::try_from(DONGLE_SLEEP_GAP.as_millis()).unwrap_or(1500);
    let mut last_wake_kick_at: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) && !tel.disconnected.load(Ordering::Acquire) {
        if tel.wake_pending.swap(false, Ordering::AcqRel) {
            for pkt in &build_motor_enable(true) {
                let _ = write_retry(&mut writer, pkt, tel);
            }
            if enable_imu {
                let _ = write_retry(&mut writer, &build_set_raw_routing(true), tel);
            }
            tel.dongle_wake_rearms.fetch_add(1, Ordering::Release);
            if let Some(prev) = rgb.last_color {
                rgb.last_color = None;
                if rgb.pending_color.is_none() {
                    rgb.queue_color(prev, tel);
                }
            }
        }

        if tel.input_activity.swap(false, Ordering::AcqRel) && enable_imu {
            let now_ms = elapsed_ms(epoch);
            let last_ef = tel.last_ef_ms.load(Ordering::Acquire);
            if now_ms.saturating_sub(last_ef) > sleep_gap_ms
                && last_wake_kick_at.is_none_or(|t| t.elapsed() >= WAKE_KICK_MIN_INTERVAL)
            {
                let _ = write_retry(&mut writer, &build_set_raw_routing(true), tel);
                last_wake_kick_at = Some(Instant::now());
            }
        }

        let mut newest_frame = match motor_rx.recv_timeout(Duration::from_millis(1)) {
            Ok(frame) => Some(frame),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        while let Ok(frame) = motor_rx.try_recv() {
            newest_frame = Some(frame);
        }
        if let Some(frame) = newest_frame {
            let pkt = build_realtime_motor(&frame, false);
            if let Err(e) = write_retry(&mut writer, &pkt, tel) {
                tracing::warn!(error = %e, "HID writer failed on 0x57");
                tel.disconnected.store(true, Ordering::Release);
                break;
            }
            tel.haptic_frames.fetch_add(1, Ordering::Release);
        }

        loop {
            match ctrl_rx.try_recv() {
                Ok(ControlCmd::GetInfo) => {
                    let _ = write_retry(&mut writer, &build_get_info(), tel);
                }
                Ok(ControlCmd::SetRawImu(en)) => {
                    let _ = write_retry(&mut writer, &build_set_raw_routing(en), tel);
                }
                Ok(ControlCmd::SetRgb(color)) => rgb.queue_color(color, tel),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }

        rgb.step(&mut writer, ram_rx, tel);
    }

    if !tel.disconnected.load(Ordering::Acquire) {
        shutdown_rgb_and_motors(&mut writer, &mut rgb, ram_rx, tel);
    }
}

fn shutdown_rgb_and_motors<W: HidTransport>(
    writer: &mut W,
    rgb: &mut RgbStateMachine,
    ram_rx: &Receiver<RamMsg>,
    tel: &HidTelemetry,
) {
    rgb.pending_color = None;
    if !rgb.is_idle() {
        let _ = writer.write_report(&build_ram_write_abort());
        rgb.phase = RamPhase::Idle;
        while ram_rx.try_recv().is_ok() {}
        if (rgb.dirty || rgb.startup_restore_pending) && rgb.backup.is_some() {
            thread::sleep(RAM_TRANSACTION_GAP);
            while ram_rx.try_recv().is_ok() {}
        }
    }

    if (rgb.dirty || rgb.startup_restore_pending)
        && let Some(backup) = rgb.backup.clone()
    {
        let deadline = Instant::now() + SHUTDOWN_RESTORE_TIMEOUT;
        for attempt in 0..SHUTDOWN_RESTORE_ATTEMPTS {
            if Instant::now() >= deadline || tel.disconnected.load(Ordering::Acquire) {
                break;
            }
            if attempt > 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(RAM_TRANSACTION_GAP.min(remaining));
                while ram_rx.try_recv().is_ok() {}
                if Instant::now() >= deadline || tel.disconnected.load(Ordering::Acquire) {
                    break;
                }
            }
            rgb.shutdown_verified = false;
            if rgb
                .start_write_begin(writer, RamPurpose::ShutdownRestore, backup.clone(), None)
                .is_err()
            {
                rgb.fail_non_fatal(writer, tel);
                continue;
            }
            while !rgb.is_idle()
                && Instant::now() < deadline
                && !tel.disconnected.load(Ordering::Acquire)
            {
                match ram_rx.recv_timeout(Duration::from_millis(2)) {
                    Ok(RamMsg::Reply { cmd, mode, payload }) => {
                        rgb.on_reply(writer, cmd, mode, payload, tel);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                rgb.step(writer, ram_rx, tel);
            }
            if !rgb.is_idle() {
                let _ = writer.write_report(&build_ram_write_abort());
                rgb.phase = RamPhase::Idle;
                while ram_rx.try_recv().is_ok() {}
            }
            if rgb.shutdown_verified {
                break;
            }
        }
    } else if !rgb.dirty && !rgb.startup_restore_pending && rgb.backup.is_some() {
        let _ = fs::remove_file(&rgb.cfg.backup_path);
    }
    for pkt in &build_motor_disable() {
        let _ = writer.write_report(pkt);
    }
}

fn write_retry<W: HidTransport>(
    writer: &mut W,
    report: &[u8; REPORT_LEN],
    telemetry: &HidTelemetry,
) -> io::Result<()> {
    for attempt in 0..3 {
        match writer.write_report(report) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 2 => {
                telemetry.write_retries.fetch_add(1, Ordering::Release);
                tracing::debug!(attempt, error = %e, "retrying transient HID write");
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sensed_core::TriggerRoute;
    use sensed_proto::flydigi_v3::{
        CMD_GET_INFO, CMD_SET_TRANSPORT, FRAME_LEN, MAGIC_0, MAGIC_1, frame_checksum,
    };
    use std::collections::VecDeque;
    use std::path::Path;

    #[derive(Clone)]
    struct SharedMock {
        writes: Arc<AtomicU64>,
        fail_once: Arc<AtomicBool>,
    }

    impl HidTransport for SharedMock {
        fn write_report(&mut self, _report: &[u8; REPORT_LEN]) -> io::Result<()> {
            if self.fail_once.swap(false, Ordering::AcqRel) {
                return Err(io::Error::other("transient RF glitch"));
            }
            self.writes.fetch_add(1, Ordering::Release);
            Ok(())
        }
        fn try_read_report(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Ok(0)
        }
    }

    struct MockDeviceState {
        ram_data: Vec<u8>,
        staged_ram: Vec<u8>,
        staged_len: usize,
        staged_crc: u32,
        replies: VecDeque<[u8; REPORT_LEN]>,
        sent_reports: Vec<[u8; REPORT_LEN]>,
        fail_next_commits: usize,
        stall_commit: bool,
    }

    impl MockDeviceState {
        fn new(ram_data: Vec<u8>) -> Self {
            Self {
                ram_data,
                staged_ram: Vec::new(),
                staged_len: 0,
                staged_crc: 0,
                replies: VecDeque::new(),
                sent_reports: Vec::new(),
                fail_next_commits: 0,
                stall_commit: false,
            }
        }

        fn push_reply(&mut self, cmd: u8, payload: &[u8]) {
            let mut r = [0_u8; REPORT_LEN];
            r[1] = MAGIC_0;
            r[2] = MAGIC_1;
            r[3] = cmd;
            let n = payload.len().min(27);
            r[4..4 + n].copy_from_slice(&payload[..n]);
            let frame: [u8; FRAME_LEN] = r[1..].try_into().expect("slice");
            r[32] = frame_checksum(&frame);
            self.replies.push_back(r);
        }

        fn push_ef_motion(&mut self) {
            let mut r = [0_u8; REPORT_LEN];
            r[1] = MAGIC_0;
            r[2] = MAGIC_1;
            r[3] = sensed_proto::flydigi_v3::CMD_OPERATOR_DATA;
            r[24..26].copy_from_slice(&500_i16.to_le_bytes());
            let frame: [u8; FRAME_LEN] = r[1..].try_into().expect("slice");
            r[32] = frame_checksum(&frame);
            self.replies.push_back(r);
        }
    }

    #[derive(Clone)]
    struct MockDeviceTransport {
        state: Arc<Mutex<MockDeviceState>>,
    }

    impl HidTransport for MockDeviceTransport {
        fn write_report(&mut self, report: &[u8; REPORT_LEN]) -> io::Result<()> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.sent_reports.push(*report);
            match report[3] {
                CMD_GET_INFO => {
                    let mut r = [0_u8; REPORT_LEN];
                    r[1] = MAGIC_0;
                    r[2] = MAGIC_1;
                    r[3] = CMD_GET_INFO;
                    r[4] = 1;
                    r[6] = DEVICE_TYPE_APEX6_PRO;
                    let frame: [u8; FRAME_LEN] = r[1..].try_into().expect("slice");
                    r[32] = frame_checksum(&frame);
                    st.replies.push_back(r);
                }
                CMD_RAM_READ => match report[5] {
                    1 => {
                        let len = u16::try_from(st.ram_data.len()).unwrap_or(0);
                        let crc = ram_crc32(&st.ram_data);
                        let mut p = [0_u8; 10];
                        p[0] = 1;
                        p[1] = u8::from(st.ram_data.is_empty());
                        p[2] = report[6];
                        p[4..6].copy_from_slice(&len.to_le_bytes());
                        p[6..10].copy_from_slice(&crc.to_le_bytes());
                        st.push_reply(CMD_RAM_READ, &p);
                    }
                    0 => {
                        let idx = report[7];
                        let start = usize::from(idx) * RAM_CHUNK_SIZE;
                        let end = (start + RAM_CHUNK_SIZE).min(st.ram_data.len());
                        let chunk = if start < end {
                            &st.ram_data[start..end]
                        } else {
                            &[]
                        };
                        let mut p = vec![0_u8; 8 + chunk.len()];
                        p[0] = 0;
                        p[1] = u8::from(chunk.is_empty());
                        p[2] = report[6];
                        p[6] = idx;
                        p[7] = u8::try_from(chunk.len()).unwrap_or(0);
                        p[8..].copy_from_slice(chunk);
                        st.push_reply(CMD_RAM_READ, &p);
                    }
                    _ => {}
                },
                CMD_RAM_WRITE => match report[5] {
                    0 => {
                        st.staged_len = usize::from(u16::from_le_bytes([report[7], report[8]]));
                        st.staged_crc =
                            u32::from_le_bytes([report[9], report[10], report[11], report[12]]);
                        st.staged_ram.clear();
                        st.push_reply(CMD_RAM_WRITE, &[0, 0]);
                    }
                    1 => {
                        let count = usize::from(report[8]);
                        st.staged_ram.extend_from_slice(&report[9..9 + count]);
                        st.push_reply(CMD_RAM_WRITE, &[1, 0]);
                    }
                    2 => {
                        if st.stall_commit {
                            return Ok(());
                        }
                        let status = if st.fail_next_commits > 0 {
                            st.fail_next_commits -= 1;
                            1
                        } else {
                            0
                        };
                        if status == 0
                            && st.staged_ram.len() == st.staged_len
                            && ram_crc32(&st.staged_ram) == st.staged_crc
                        {
                            st.ram_data = st.staged_ram.clone();
                        }
                        let mut p = [0_u8; 10];
                        p[0] = 2;
                        p[1] = status;
                        p[4..6].copy_from_slice(&report[6..8]);
                        p[6..10].copy_from_slice(&report[8..12]);
                        st.push_reply(CMD_RAM_WRITE, &p);
                    }
                    3 => {
                        st.staged_ram.clear();
                    }
                    _ => {}
                },
                _ => {}
            }
            Ok(())
        }

        fn try_read_report(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(r) = st.replies.pop_front() {
                let n = buf.len().min(r.len());
                buf[..n].copy_from_slice(&r[..n]);
                Ok(n)
            } else {
                Ok(0)
            }
        }
    }

    fn temp_backup_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sensed-actor-test-{}-{name}.bin",
            std::process::id()
        ))
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    fn cleanup_file(path: &Path) {
        let _ = fs::remove_file(path);
    }

    #[test]
    fn actor_sends_motor_frames_without_rgb_blocking() {
        let writes = Arc::new(AtomicU64::new(0));
        let fail_once = Arc::new(AtomicBool::new(true));
        let r = SharedMock {
            writes: Arc::clone(&writes),
            fail_once: Arc::new(AtomicBool::new(false)),
        };
        let w = SharedMock {
            writes: Arc::clone(&writes),
            fail_once: Arc::clone(&fail_once),
        };
        let cfg = RgbActorConfig {
            enabled: false,
            min_interval: Duration::from_millis(1500),
            color_tolerance: 12,
            max_writes: 3000,
            backup_path: temp_backup_path("unused"),
        };
        let handle = HidActorHandle::spawn(r, w, cfg, None, false).expect("spawn");
        let frame = MotorFrame {
            route: TriggerRoute::Right,
            enable_trigger: true,
            enable_grips: true,
            ..MotorFrame::default()
        };
        handle.send_motor_frame(frame);
        thread::sleep(Duration::from_millis(20));
        assert!(handle.telemetry().haptic_frames.load(Ordering::Acquire) >= 1);
        assert!(handle.telemetry().write_retries.load(Ordering::Acquire) >= 1);
        assert!(!handle.telemetry().disconnected.load(Ordering::Acquire));
    }

    #[test]
    fn stale_backup_restores_and_clean_shutdown_aborts_inflight_and_verifies() {
        let stale = build_solid_lighting_ram(
            RgbColor {
                r: 10,
                g: 20,
                b: 30,
            },
            80,
            false,
        );
        let crashed = build_solid_lighting_ram(RgbColor { r: 255, g: 0, b: 0 }, 100, false);
        let backup_path = temp_backup_path("stale-shutdown");
        cleanup_file(&backup_path);
        fs::write(&backup_path, &stale).expect("write stale");

        let dev = Arc::new(Mutex::new(MockDeviceState::new(crashed)));
        let transport = MockDeviceTransport {
            state: Arc::clone(&dev),
        };
        let cfg = RgbActorConfig {
            enabled: true,
            min_interval: Duration::from_millis(10),
            color_tolerance: 0,
            max_writes: 100,
            backup_path: backup_path.clone(),
        };
        let handle =
            HidActorHandle::spawn(transport.clone(), transport, cfg, None, false).expect("spawn");

        // StartupRestore restores stale to device while keeping backup file intact on disk.
        assert!(wait_until(Duration::from_millis(1000), || {
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ram_data
                == stale
        }));
        thread::sleep(Duration::from_millis(30));
        assert!(
            backup_path.exists(),
            "StartupRestore must keep backup file on disk"
        );

        // Wait past RAM_TRANSACTION_GAP, then stall ApplyColor mid-commit so shutdown must abort.
        thread::sleep(Duration::from_millis(260));
        {
            let mut st = dev
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stall_commit = true;
            st.sent_reports.clear();
        }
        handle.set_lightbar(RgbColor { r: 0, g: 255, b: 0 });
        assert!(wait_until(Duration::from_millis(500), || {
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sent_reports
                .iter()
                .any(|r| r[3] == CMD_RAM_WRITE && r[5] == 2)
        }));

        // Allow ShutdownRestore to fail commit once and succeed on retry.
        {
            let mut st = dev
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stall_commit = false;
            st.fail_next_commits = 1;
            st.sent_reports.clear();
        }
        drop(handle);

        assert!(
            !backup_path.exists(),
            "ShutdownRestore verified readback must remove backup file"
        );
        let st = dev
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(st.ram_data, stale);
        assert!(
            st.sent_reports
                .iter()
                .any(|r| *r == build_ram_write_abort()),
            "in-flight ApplyColor must be aborted before ShutdownRestore"
        );
        assert!(
            st.sent_reports
                .iter()
                .any(|r| *r == build_motor_disable()[0]),
            "motors must be disabled after ShutdownRestore"
        );
    }

    #[test]
    fn failed_apply_color_does_not_poison_last_color() {
        let initial = build_solid_lighting_ram(RgbColor { r: 1, g: 2, b: 3 }, 50, false);
        let target = RgbColor {
            r: 200,
            g: 50,
            b: 10,
        };
        let target_ram = build_solid_lighting_ram(target, 100, false);
        let backup_path = temp_backup_path("fail-no-poison");
        cleanup_file(&backup_path);

        let dev = Arc::new(Mutex::new(MockDeviceState::new(initial)));
        let transport = MockDeviceTransport {
            state: Arc::clone(&dev),
        };
        let cfg = RgbActorConfig {
            enabled: true,
            min_interval: Duration::from_millis(10),
            color_tolerance: 12,
            max_writes: 100,
            backup_path: backup_path.clone(),
        };
        let handle =
            HidActorHandle::spawn(transport.clone(), transport, cfg, None, false).expect("spawn");

        assert!(wait_until(Duration::from_millis(1000), || {
            backup_path.exists()
        }));
        thread::sleep(Duration::from_millis(260));

        dev.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fail_next_commits = 1;
        handle.set_lightbar(target);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_state() == RgbState::Degraded
        }));
        assert_eq!(handle.telemetry().rgb_writes.load(Ordering::Acquire), 0);

        // Wait past RAM_TRANSACTION_GAP and send the exact same color again.
        thread::sleep(Duration::from_millis(260));
        handle.set_lightbar(target);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_writes.load(Ordering::Acquire) == 1
        }));
        assert_eq!(handle.telemetry().rgb_state(), RgbState::Ready);
        assert_eq!(
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ram_data,
            target_ram
        );

        drop(handle);
        cleanup_file(&backup_path);
    }

    #[test]
    fn paused_at_limit_preserves_pending_color_until_limit_increases() {
        let initial = build_solid_lighting_ram(RgbColor { r: 5, g: 5, b: 5 }, 50, false);
        let red = RgbColor { r: 255, g: 0, b: 0 };
        let green = RgbColor { r: 0, g: 255, b: 0 };
        let green_ram = build_solid_lighting_ram(green, 100, false);
        let backup_path = temp_backup_path("pause-pending");
        cleanup_file(&backup_path);

        let dev = Arc::new(Mutex::new(MockDeviceState::new(initial)));
        let transport = MockDeviceTransport {
            state: Arc::clone(&dev),
        };
        let cfg = RgbActorConfig {
            enabled: true,
            min_interval: Duration::from_millis(10),
            color_tolerance: 0,
            max_writes: 1,
            backup_path: backup_path.clone(),
        };
        let handle =
            HidActorHandle::spawn(transport.clone(), transport, cfg, None, false).expect("spawn");

        assert!(wait_until(Duration::from_millis(1000), || {
            backup_path.exists()
        }));
        thread::sleep(Duration::from_millis(260));

        handle.set_lightbar(red);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_writes.load(Ordering::Acquire) == 1
        }));

        // This color hits max_writes == 1 and should be preserved in pending_color.
        handle.set_lightbar(green);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_state() == RgbState::PausedAtLimit
        }));
        assert_eq!(handle.telemetry().rgb_writes.load(Ordering::Acquire), 1);

        // Raising the limit must flush the preserved pending color automatically.
        handle.telemetry().set_max_rgb_writes(2);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_writes.load(Ordering::Acquire) == 2
        }));
        assert_eq!(
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ram_data,
            green_ram
        );

        drop(handle);
        cleanup_file(&backup_path);
    }

    #[test]
    fn notify_input_activity_kicks_imu_and_wake_preserves_newer_pending_color() {
        let initial = build_solid_lighting_ram(RgbColor { r: 1, g: 1, b: 1 }, 50, false);
        let red = RgbColor { r: 255, g: 0, b: 0 };
        let green = RgbColor { r: 0, g: 255, b: 0 };
        let green_ram = build_solid_lighting_ram(green, 100, false);
        let backup_path = temp_backup_path("wake-kick");
        cleanup_file(&backup_path);

        let dev = Arc::new(Mutex::new(MockDeviceState::new(initial)));
        let transport = MockDeviceTransport {
            state: Arc::clone(&dev),
        };
        let cfg = RgbActorConfig {
            enabled: true,
            min_interval: Duration::from_millis(10),
            color_tolerance: 0,
            max_writes: 1,
            backup_path: backup_path.clone(),
        };
        let handle =
            HidActorHandle::spawn(transport.clone(), transport, cfg, None, true).expect("spawn");

        assert!(wait_until(Duration::from_millis(1000), || {
            backup_path.exists()
        }));
        thread::sleep(Duration::from_millis(260));

        // Commit `red`, then queue `green` while PausedAtLimit.
        handle.set_lightbar(red);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_writes.load(Ordering::Acquire) == 1
        }));
        handle.set_lightbar(green);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_state() == RgbState::PausedAtLimit
        }));

        // Simulate silent 0xEF gap > 1500 ms.
        thread::sleep(Duration::from_millis(1300));
        dev.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sent_reports
            .clear();

        handle.notify_input_activity();
        assert!(wait_until(Duration::from_millis(500), || {
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sent_reports
                .iter()
                .any(|r| r[3] == CMD_SET_TRANSPORT)
        }));
        assert_eq!(
            handle
                .telemetry()
                .dongle_wake_rearms
                .load(Ordering::Acquire),
            0,
            "0x11 kick must not increment dongle_wake_rearms before 0xEF resumes"
        );

        // Rate-limited within 2000 ms: second kick must not emit another 0x11.
        dev.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sent_reports
            .clear();
        handle.notify_input_activity();
        thread::sleep(Duration::from_millis(20));
        assert!(
            !dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sent_reports
                .iter()
                .any(|r| r[3] == CMD_SET_TRANSPORT),
            "0x11 kick must be rate-limited to >= 2000 ms"
        );

        // Now simulate 0xEF resuming -> triggers wake_pending, increments dongle_wake_rearms,
        // and must NOT overwrite pending `green` with `red`.
        dev.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_ef_motion();
        assert!(wait_until(Duration::from_millis(500), || {
            handle
                .telemetry()
                .dongle_wake_rearms
                .load(Ordering::Acquire)
                == 1
        }));
        handle.telemetry().set_max_rgb_writes(2);
        assert!(wait_until(Duration::from_millis(1000), || {
            handle.telemetry().rgb_writes.load(Ordering::Acquire) == 2
        }));
        assert_eq!(
            dev.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ram_data,
            green_ram
        );

        drop(handle);
        cleanup_file(&backup_path);
    }
}
