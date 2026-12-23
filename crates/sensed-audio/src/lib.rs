//! Virtual 4-channel `DualSense` PipeWire/PulseAudio haptics sink and capture watchdog.
//!
//! Loads `libpulse-simple.so.0` dynamically at runtime (zero C headers required)
//! with `PULSE_PROP="node.dont-reconnect=true stream.capture.sink=true"` so
//! `WirePlumber` never silently re-links capture onto desktop speakers.

use libloading::Library;
use sensed_core::HapticBlock2k;
use sensed_dsp::decimator::Decimator2k;
use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static PULSE_ENV_INIT: Once = Once::new();

/// Initializes `PULSE_PROP` once for the process so `PipeWire`/`WirePlumber`
/// never silently re-links haptics capture onto desktop speakers.
///
/// Safe to invoke at single-threaded daemon startup or before spawning audio
/// worker threads; subsequent calls are no-ops under [`std::sync::Once`].
#[allow(unsafe_code)]
pub fn init_pulse_env() {
    PULSE_ENV_INIT.call_once(|| {
        // SAFETY: Guarded by `Once` and called before spawning audio capture
        // worker threads (at daemon startup and at the top of `AudioEndpoint::start`),
        // avoiding concurrent environment mutation across threads.
        unsafe {
            std::env::set_var(
                "PULSE_PROP",
                "node.dont-reconnect=true stream.capture.sink=true",
            );
        }
    });
}

/// 4 ms capture chunks at 48 kHz (`192` frames = `1536 B`; 2 chunks = 1 8 ms block).
pub const CAPTURE_FRAMES: usize = 192;
/// Byte size per 4-channel `s16le` frame.
pub const BYTES_PER_FRAME: usize = 8;
/// Byte size per 4 ms capture read.
pub const CAPTURE_CHUNK_BYTES: usize = CAPTURE_FRAMES * BYTES_PER_FRAME;

/// Result of invoking `pactl` (or a mock runner in unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit status code (`0` = success).
    pub code: i32,
    /// Captured stdout text.
    pub stdout: String,
    /// Captured stderr text.
    pub stderr: String,
}

/// Abstract command runner enabling unit tests without calling real `pactl`.
pub trait PactlRunner: Send + Sync {
    /// Runs `pactl <args...>`.
    fn run(&self, args: &[&str]) -> CommandOutput;
}

/// Default `pactl` subprocess runner.
#[derive(Debug, Default)]
pub struct SystemPactlRunner;

impl PactlRunner for SystemPactlRunner {
    fn run(&self, args: &[&str]) -> CommandOutput {
        match Command::new("pactl").args(args).output() {
            Ok(out) => CommandOutput {
                code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Err(err) => CommandOutput {
                code: -1,
                stdout: String::new(),
                stderr: err.to_string(),
            },
        }
    }
}

/// Builds the `pactl load-module module-null-sink` arguments keeping the virtual
/// haptics sink out of desktop default audio routing.
#[must_use]
pub fn build_null_sink_args(sink_name: &str) -> Vec<String> {
    vec![
        "load-module".to_owned(),
        "module-null-sink".to_owned(),
        format!("sink_name={sink_name}"),
        "channels=4".to_owned(),
        "channel_map=front-left,front-right,rear-left,rear-right".to_owned(),
        "rate=48000".to_owned(),
        "format=s16le".to_owned(),
        "sink_properties=device.description=\"DualSense\\ Wireless\\ Controller\" \
         node.description=\"Wireless\\ Controller\" \
         device.product.name=\"Wireless\\ Controller\" \
         device.vendor.id=\"0x054c\" device.product.id=\"0x0ce6\" \
         node.want-driver=\"false\" session.suspend-timeout-seconds=\"0\" \
         priority.session=0 priority.driver=0"
            .to_owned(),
    ]
}

/// Ensures the virtual 4ch null sink exists and restores `default-sink` if hijacked.
///
/// # Errors
/// Returns an `io::Error` if `pactl load-module` fails or returns an invalid module ID.
pub fn ensure_virtual_sink(
    runner: &dyn PactlRunner,
    sink_name: &str,
) -> io::Result<Option<String>> {
    let list = runner.run(&["list", "short", "sinks"]);
    if list.code == 0
        && list
            .stdout
            .lines()
            .any(|l| l.split('\t').nth(1) == Some(sink_name))
    {
        return Ok(None);
    }

    let prev_default = {
        let res = runner.run(&["get-default-sink"]);
        let trimmed = res.stdout.trim();
        if res.code == 0 && !trimmed.is_empty() && trimmed != sink_name {
            Some(trimmed.to_owned())
        } else {
            None
        }
    };

    let args = build_null_sink_args(sink_name);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let loaded = runner.run(&arg_refs);
    if loaded.code != 0 {
        return Err(io::Error::other(format!(
            "pactl load-module failed ({}): {}",
            loaded.code, loaded.stderr
        )));
    }
    let module_id = loaded.stdout.trim().to_owned();
    if module_id.is_empty() || !module_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(io::Error::other(format!(
            "invalid module id from pactl: {module_id:?}"
        )));
    }
    let _ = runner.run(&["set-sink-mute", sink_name, "0"]);
    let _ = runner.run(&[
        "set-sink-volume",
        sink_name,
        "65536",
        "65536",
        "65536",
        "65536",
    ]);
    if let Some(prev) = prev_default {
        let cur = runner.run(&["get-default-sink"]);
        if cur.code == 0 && cur.stdout.trim() == sink_name {
            let _ = runner.run(&["set-default-sink", &prev]);
        }
    }
    Ok(Some(module_id))
}

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaChannelMap {
    channels: u8,
    map: [c_int; 32],
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNew = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const PaChannelMap,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;

type PaSimpleRead = unsafe extern "C" fn(
    s: *mut c_void,
    data: *mut c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;

type PaSimpleFree = unsafe extern "C" fn(s: *mut c_void);

#[allow(unsafe_code)]
struct PulseSimpleStream {
    _lib: Library,
    handle: *mut c_void,
    pa_read: PaSimpleRead,
    pa_free: PaSimpleFree,
}

#[allow(unsafe_code)]
impl PulseSimpleStream {
    fn open(monitor_device: &str) -> io::Result<Self> {
        let lib = unsafe { Library::new("libpulse-simple.so.0") }
            .or_else(|_| unsafe { Library::new("libpulse-simple.so") })
            .map_err(|e| io::Error::other(format!("dlopen libpulse-simple failed: {e}")))?;
        let pa_new: PaSimpleNew = *unsafe { lib.get(b"pa_simple_new\0") }
            .map_err(|e| io::Error::other(format!("missing pa_simple_new: {e}")))?;
        let pa_read: PaSimpleRead = *unsafe { lib.get(b"pa_simple_read\0") }
            .map_err(|e| io::Error::other(format!("missing pa_simple_read: {e}")))?;
        let pa_free: PaSimpleFree = *unsafe { lib.get(b"pa_simple_free\0") }
            .map_err(|e| io::Error::other(format!("missing pa_simple_free: {e}")))?;

        let app_name = CString::new("sensed").map_err(io::Error::other)?;
        let dev = CString::new(monitor_device).map_err(io::Error::other)?;
        let stream_name = CString::new("DualSense Audio Haptics").map_err(io::Error::other)?;
        let mut map = PaChannelMap {
            channels: 4,
            map: [0; 32],
        };
        map.map[0] = 1; // front-left
        map.map[1] = 2; // front-right
        map.map[2] = 5; // rear-left
        map.map[3] = 6; // rear-right
        let ss = PaSampleSpec {
            format: 3, // PA_SAMPLE_S16LE
            rate: 48_000,
            channels: 4,
        };
        let chunk = u32::try_from(CAPTURE_CHUNK_BYTES).unwrap_or(1536);
        let attr = PaBufferAttr {
            maxlength: chunk * 4,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: chunk,
        };
        let mut err: c_int = 0;

        let handle = unsafe {
            pa_new(
                std::ptr::null(),
                app_name.as_ptr(),
                2, // PA_STREAM_RECORD
                dev.as_ptr(),
                stream_name.as_ptr(),
                &raw const ss,
                &raw const map,
                &raw const attr,
                &raw mut err,
            )
        };
        if handle.is_null() {
            return Err(io::Error::other(format!(
                "pa_simple_new failed for {monitor_device} (err={err})"
            )));
        }
        Ok(Self {
            _lib: lib,
            handle,
            pa_read,
            pa_free,
        })
    }

    fn read_chunk(&mut self, buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()> {
        let mut err: c_int = 0;
        let rc = unsafe {
            (self.pa_read)(
                self.handle,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len(),
                &raw mut err,
            )
        };
        if rc < 0 {
            return Err(io::Error::other(format!("pa_simple_read error={err}")));
        }
        Ok(())
    }
}

#[allow(unsafe_code)]
impl Drop for PulseSimpleStream {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.pa_free)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

trait CaptureStream {
    fn read_chunk(&mut self, buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()>;
}

#[allow(unsafe_code)]
impl CaptureStream for PulseSimpleStream {
    fn read_chunk(&mut self, buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()> {
        PulseSimpleStream::read_chunk(self, buf)
    }
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    const SLICE: Duration = Duration::from_millis(50);
    let mut remaining = total;
    while !remaining.is_zero() && !stop.load(Ordering::Acquire) {
        let nap = remaining.min(SLICE);
        thread::sleep(nap);
        remaining = remaining.saturating_sub(nap);
    }
}

fn refresh_virtual_sink(
    runner: &dyn PactlRunner,
    sink_name: &str,
    module_id: &Mutex<Option<String>>,
    health: &AudioHealth,
    context: &str,
) -> bool {
    match ensure_virtual_sink(runner, sink_name) {
        Ok(Some(new_id)) => {
            tracing::warn!(
                sink = %sink_name,
                module_id = %new_id,
                "{context}: recreated missing virtual haptics sink"
            );
            *module_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(new_id);
            health.sink_ready.store(true, Ordering::Release);
            true
        }
        Ok(None) => {
            health.sink_ready.store(true, Ordering::Release);
            false
        }
        Err(err) => {
            health.sink_ready.store(false, Ordering::Release);
            tracing::warn!(error = %err, "{context}: failed to check virtual sink");
            false
        }
    }
}

/// Shared live status flags exposed by [`AudioEndpoint`].
#[derive(Debug, Default)]
pub struct AudioHealth {
    /// True when the `PipeWire` virtual sink module is confirmed loaded.
    pub sink_ready: AtomicBool,
    /// True when capture stream reads are succeeding.
    pub capture_alive: AtomicBool,
}

/// Returns `true` when `libpulse-simple.so.0` can be loaded dynamically at runtime.
#[must_use]
pub fn probe_pulse_library() -> bool {
    unsafe { Library::new("libpulse-simple.so.0").is_ok() }
}

/// Managed virtual 4ch audio haptics sink + auto-recovering capture thread.
pub struct AudioEndpoint {
    sink_name: String,
    module_id: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    /// Shared health flags updated by the capture/watchdog thread.
    pub health: Arc<AudioHealth>,
    runner: Arc<dyn PactlRunner>,
    worker: Option<JoinHandle<()>>,
}

impl AudioEndpoint {
    /// Starts the virtual sink immediately (even before a controller connects) and
    /// spawns the 4 ms capture + watchdog thread feeding `on_block`.
    ///
    /// # Errors
    /// Returns an `io::Error` if the virtual sink cannot be created.
    pub fn start<F>(sink_name: &str, watchdog_interval: Duration, on_block: F) -> io::Result<Self>
    where
        F: FnMut(HapticBlock2k) + Send + 'static,
    {
        init_pulse_env();
        Self::start_with(
            sink_name,
            watchdog_interval,
            Arc::new(SystemPactlRunner),
            PulseSimpleStream::open,
            on_block,
        )
    }

    fn start_with<F, S, O>(
        sink_name: &str,
        watchdog_interval: Duration,
        runner: Arc<dyn PactlRunner>,
        mut open_stream: O,
        mut on_block: F,
    ) -> io::Result<Self>
    where
        F: FnMut(HapticBlock2k) + Send + 'static,
        S: CaptureStream,
        O: FnMut(&str) -> io::Result<S> + Send + 'static,
    {
        let module_id = Arc::new(Mutex::new(ensure_virtual_sink(runner.as_ref(), sink_name)?));
        let stop = Arc::new(AtomicBool::new(false));
        let health = Arc::new(AudioHealth::default());
        health.sink_ready.store(true, Ordering::Release);

        let thread_stop = Arc::clone(&stop);
        let thread_health = Arc::clone(&health);
        let thread_module_id = Arc::clone(&module_id);
        let thread_runner = Arc::clone(&runner);
        let thread_sink = sink_name.to_owned();
        let worker = thread::Builder::new()
            .name("sensed-audio".to_owned())
            .spawn(move || {
                let monitor = format!("{thread_sink}.monitor");
                let mut decimator = Decimator2k::new();
                let mut buf = [0_u8; CAPTURE_CHUNK_BYTES];
                let mut stream: Option<S> = None;
                let mut retry_delay = Duration::from_millis(250);
                let mut last_watch = Instant::now();

                while !thread_stop.load(Ordering::Acquire) {
                    if last_watch.elapsed() >= watchdog_interval
                        && !thread_stop.load(Ordering::Acquire)
                    {
                        last_watch = Instant::now();
                        if refresh_virtual_sink(
                            thread_runner.as_ref(),
                            &thread_sink,
                            &thread_module_id,
                            &thread_health,
                            "watchdog",
                        ) {
                            stream = None;
                        }
                    }

                    if stream.is_none() {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        thread_health.capture_alive.store(false, Ordering::Release);
                        match open_stream(&monitor) {
                            Ok(s) => {
                                decimator.reset();
                                stream = Some(s);
                                retry_delay = Duration::from_millis(250);
                                thread_health.capture_alive.store(true, Ordering::Release);
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "audio capture open failed; retrying");
                                sleep_interruptible(&thread_stop, retry_delay);
                                retry_delay = (retry_delay * 2).min(Duration::from_millis(2000));
                                continue;
                            }
                        }
                    }

                    if let Some(ref mut s) = stream {
                        if thread_stop.load(Ordering::Acquire) {
                            break;
                        }
                        if let Err(e) = s.read_chunk(&mut buf) {
                            tracing::warn!(error = %e, "audio capture interrupted; reconnecting");
                            stream = None;
                            thread_health.capture_alive.store(false, Ordering::Release);
                            if !thread_stop.load(Ordering::Acquire) {
                                let _ = refresh_virtual_sink(
                                    thread_runner.as_ref(),
                                    &thread_sink,
                                    &thread_module_id,
                                    &thread_health,
                                    "reconnect",
                                );
                            }
                            sleep_interruptible(&thread_stop, retry_delay);
                            retry_delay = (retry_delay * 2).min(Duration::from_millis(2000));
                            continue;
                        }
                        for chunk in buf.as_chunks::<BYTES_PER_FRAME>().0 {
                            let h_left = i16::from_le_bytes([chunk[4], chunk[5]]);
                            let h_right = i16::from_le_bytes([chunk[6], chunk[7]]);
                            if let Some(block) = decimator.push(h_left, h_right) {
                                on_block(block);
                            }
                        }
                    }
                }
                thread_health.capture_alive.store(false, Ordering::Release);
            })?;

        Ok(Self {
            sink_name: sink_name.to_owned(),
            module_id,
            stop,
            health,
            runner,
            worker: Some(worker),
        })
    }

    /// Returns the managed `PipeWire` sink name.
    #[must_use]
    pub fn sink_name(&self) -> &str {
        &self.sink_name
    }

    fn unload_stored_module(&self) {
        if let Some(id) = self
            .module_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = self.runner.run(&["unload-module", &id]);
        }
    }
}

impl Drop for AudioEndpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unload first to close the monitor stream and unblock `pa_simple_read`.
        self.unload_stored_module();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // Re-check in case the worker recreated a sink module during teardown.
        self.unload_stored_module();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Condvar;
    use std::sync::atomic::AtomicUsize;

    struct MockPactl {
        calls: Mutex<Vec<Vec<String>>>,
        default_sink: Mutex<String>,
        exists: bool,
    }

    impl PactlRunner for MockPactl {
        fn run(&self, args: &[&str]) -> CommandOutput {
            self.calls
                .lock()
                .expect("lock")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            match args {
                ["list", "short", "sinks"] => CommandOutput {
                    code: 0,
                    stdout: if self.exists {
                        "10\tsensed_dualsense_audio\tPipeWire\ts16le 4ch 48000Hz\tIDLE\n".to_owned()
                    } else {
                        "1\tanalog\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n".to_owned()
                    },
                    stderr: String::new(),
                },
                ["get-default-sink"] => CommandOutput {
                    code: 0,
                    stdout: self.default_sink.lock().expect("lock").clone(),
                    stderr: String::new(),
                },
                ["load-module", ..] => {
                    *self.default_sink.lock().expect("lock") = "sensed_dualsense_audio".to_owned();
                    CommandOutput {
                        code: 0,
                        stdout: "99\n".to_owned(),
                        stderr: String::new(),
                    }
                }
                ["set-default-sink", next] => {
                    *self.default_sink.lock().expect("lock") = (*next).to_owned();
                    CommandOutput {
                        code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                }
                _ => CommandOutput {
                    code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }
    }

    struct ReconnectPactl {
        exists: AtomicBool,
        next_id: AtomicUsize,
        unloaded: Mutex<Vec<String>>,
    }

    impl PactlRunner for ReconnectPactl {
        fn run(&self, args: &[&str]) -> CommandOutput {
            match args {
                ["list", "short", "sinks"] => CommandOutput {
                    code: 0,
                    stdout: if self.exists.load(Ordering::Acquire) {
                        "10\tsensed_dualsense_audio\tPipeWire\ts16le 4ch 48000Hz\tIDLE\n".to_owned()
                    } else {
                        "1\tanalog\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n".to_owned()
                    },
                    stderr: String::new(),
                },
                ["get-default-sink"] => CommandOutput {
                    code: 0,
                    stdout: "analog\n".to_owned(),
                    stderr: String::new(),
                },
                ["load-module", ..] => {
                    self.exists.store(true, Ordering::Release);
                    let id = self.next_id.fetch_add(1, Ordering::AcqRel);
                    CommandOutput {
                        code: 0,
                        stdout: format!("{id}\n"),
                        stderr: String::new(),
                    }
                }
                ["unload-module", id] => {
                    self.unloaded.lock().expect("lock").push((*id).to_owned());
                    self.exists.store(false, Ordering::Release);
                    CommandOutput {
                        code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                }
                _ => CommandOutput {
                    code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }
    }

    struct ScriptedStream {
        pactl: Arc<ReconnectPactl>,
        fail_once: bool,
        failed_tx: Option<Arc<AtomicBool>>,
    }

    impl CaptureStream for ScriptedStream {
        fn read_chunk(&mut self, buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()> {
            if self.fail_once {
                self.fail_once = false;
                self.pactl.exists.store(false, Ordering::Release);
                if let Some(flag) = self.failed_tx.take() {
                    flag.store(true, Ordering::Release);
                }
                return Err(io::Error::other("sink disappeared"));
            }
            buf.fill(0);
            thread::sleep(Duration::from_millis(5));
            Ok(())
        }
    }

    struct TeardownState {
        events: Mutex<Vec<String>>,
        unloaded_10: Mutex<bool>,
        cv: Condvar,
        in_read: AtomicBool,
        allow_second_load: Mutex<bool>,
        load_calls: AtomicUsize,
    }

    impl TeardownState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
                unloaded_10: Mutex::new(false),
                cv: Condvar::new(),
                in_read: AtomicBool::new(false),
                allow_second_load: Mutex::new(false),
                load_calls: AtomicUsize::new(0),
            })
        }
    }

    struct RacingPactl {
        state: Arc<TeardownState>,
    }

    impl PactlRunner for RacingPactl {
        fn run(&self, args: &[&str]) -> CommandOutput {
            match args {
                ["list", "short", "sinks"] => CommandOutput {
                    code: 0,
                    stdout: "1\tanalog\tPipeWire\ts32le 2ch 48000Hz\tIDLE\n".to_owned(),
                    stderr: String::new(),
                },
                ["get-default-sink"] => CommandOutput {
                    code: 0,
                    stdout: "analog\n".to_owned(),
                    stderr: String::new(),
                },
                ["load-module", ..] => {
                    let call = self.state.load_calls.fetch_add(1, Ordering::AcqRel);
                    if call == 0 {
                        self.state
                            .events
                            .lock()
                            .expect("lock")
                            .push("load:10".to_owned());
                        CommandOutput {
                            code: 0,
                            stdout: "10\n".to_owned(),
                            stderr: String::new(),
                        }
                    } else {
                        let mut guard = self.state.allow_second_load.lock().expect("lock");
                        while !*guard {
                            guard = self.state.cv.wait(guard).expect("wait");
                        }
                        self.state
                            .events
                            .lock()
                            .expect("lock")
                            .push("load:99".to_owned());
                        CommandOutput {
                            code: 0,
                            stdout: "99\n".to_owned(),
                            stderr: String::new(),
                        }
                    }
                }
                ["unload-module", id] => {
                    self.state
                        .events
                        .lock()
                        .expect("lock")
                        .push(format!("unload:{id}"));
                    if *id == "10" {
                        *self.state.unloaded_10.lock().expect("lock") = true;
                        *self.state.allow_second_load.lock().expect("lock") = true;
                        self.state.cv.notify_all();
                    }
                    CommandOutput {
                        code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                }
                _ => CommandOutput {
                    code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                },
            }
        }
    }

    struct BlockingReadStream {
        state: Arc<TeardownState>,
    }

    impl CaptureStream for BlockingReadStream {
        fn read_chunk(&mut self, _buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()> {
            self.state
                .events
                .lock()
                .expect("lock")
                .push("read_enter".to_owned());
            self.state.in_read.store(true, Ordering::Release);
            let mut guard = self.state.unloaded_10.lock().expect("lock");
            while !*guard {
                guard = self.state.cv.wait(guard).expect("wait");
            }
            self.state
                .events
                .lock()
                .expect("lock")
                .push("read_unblocked".to_owned());
            Err(io::Error::other("monitor closed"))
        }
    }

    struct FailReadStream {
        state: Arc<TeardownState>,
    }

    impl CaptureStream for FailReadStream {
        fn read_chunk(&mut self, _buf: &mut [u8; CAPTURE_CHUNK_BYTES]) -> io::Result<()> {
            self.state.in_read.store(true, Ordering::Release);
            Err(io::Error::other("boom"))
        }
    }

    #[test]
    fn ensure_sink_creates_and_restores_hijacked_default() {
        let mock = MockPactl {
            calls: Mutex::new(Vec::new()),
            default_sink: Mutex::new("analog".to_owned()),
            exists: false,
        };
        let id = ensure_virtual_sink(&mock, "sensed_dualsense_audio").expect("ok");
        assert_eq!(id.as_deref(), Some("99"));
        assert_eq!(*mock.default_sink.lock().expect("lock"), "analog");
    }

    #[test]
    fn init_pulse_env_is_idempotent() {
        init_pulse_env();
        init_pulse_env();
        assert_eq!(
            std::env::var("PULSE_PROP").ok().as_deref(),
            Some("node.dont-reconnect=true stream.capture.sink=true")
        );
    }

    #[test]
    fn reconnect_tracks_recreated_module_id_and_drop_unloads_it() {
        let pactl = Arc::new(ReconnectPactl {
            exists: AtomicBool::new(false),
            next_id: AtomicUsize::new(10),
            unloaded: Mutex::new(Vec::new()),
        });
        let failed_once = Arc::new(AtomicBool::new(false));
        let outcomes = Mutex::new(VecDeque::from([true, false]));

        let pactl_for_open = Arc::clone(&pactl);
        let failed_for_open = Arc::clone(&failed_once);
        let endpoint = AudioEndpoint::start_with(
            "sensed_dualsense_audio",
            Duration::from_secs(60),
            Arc::clone(&pactl) as Arc<dyn PactlRunner>,
            move |_| {
                let fail = outcomes.lock().expect("lock").pop_front().unwrap_or(false);
                Ok(ScriptedStream {
                    pactl: Arc::clone(&pactl_for_open),
                    fail_once: fail,
                    failed_tx: Some(Arc::clone(&failed_for_open)),
                })
            },
            |_| {},
        )
        .expect("start_with");

        assert_eq!(
            endpoint.module_id.lock().expect("lock").as_deref(),
            Some("10")
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if endpoint.module_id.lock().expect("lock").as_deref() == Some("11") {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(failed_once.load(Ordering::Acquire));
        assert_eq!(
            endpoint.module_id.lock().expect("lock").as_deref(),
            Some("11")
        );
        assert!(endpoint.health.sink_ready.load(Ordering::Acquire));

        let start = Instant::now();
        drop(endpoint);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(*pactl.unloaded.lock().expect("lock"), vec!["11".to_owned()]);
    }

    #[test]
    fn drop_unloads_before_join_to_unblock_read() {
        let state = TeardownState::new();
        let pactl = Arc::new(RacingPactl {
            state: Arc::clone(&state),
        });
        let state_for_open = Arc::clone(&state);
        let endpoint = AudioEndpoint::start_with(
            "sensed_dualsense_audio",
            Duration::from_secs(60),
            pactl,
            move |_| {
                Ok(BlockingReadStream {
                    state: Arc::clone(&state_for_open),
                })
            },
            |_| {},
        )
        .expect("start_with");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.in_read.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(state.in_read.load(Ordering::Acquire));

        drop(endpoint);
        assert_eq!(
            *state.events.lock().expect("lock"),
            vec!["load:10", "read_enter", "unload:10", "read_unblocked"]
        );
    }

    #[test]
    fn drop_double_checks_module_id_created_during_teardown() {
        let state = TeardownState::new();
        let pactl = Arc::new(RacingPactl {
            state: Arc::clone(&state),
        });
        let state_for_open = Arc::clone(&state);
        let endpoint = AudioEndpoint::start_with(
            "sensed_dualsense_audio",
            Duration::from_secs(60),
            pactl,
            move |_| {
                Ok(FailReadStream {
                    state: Arc::clone(&state_for_open),
                })
            },
            |_| {},
        )
        .expect("start_with");

        let deadline = Instant::now() + Duration::from_secs(2);
        while state.load_calls.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(state.load_calls.load(Ordering::Acquire), 2);

        drop(endpoint);
        assert_eq!(
            *state.events.lock().expect("lock"),
            vec!["load:10", "unload:10", "load:99", "unload:99"]
        );
    }
}
