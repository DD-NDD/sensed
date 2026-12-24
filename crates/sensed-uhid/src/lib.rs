//! Clean-room virtual `DualSense` backends (Linux `/dev/uhid` and cross-platform USB/IP).
//!
//! Uses a mockable [`UhidBackend`] trait so lifecycle and report-handling logic
//! can be tested without touching kernel `/dev/uhid` or USB/IP drivers.

pub mod usbip;

#[cfg(any(unix, test))]
use sensed_proto::dualsense::{DUALSENSE_PID, SONY_VID};
use sensed_proto::dualsense::{DualSenseInputState, encode_input_report};
use sensed_proto::hid_descriptor::{
    FEATURE_ID_CALIBRATION, FEATURE_ID_FIRMWARE, FEATURE_ID_PAIRING, FEATURE_ID_VERSION,
    HID_REPORT_DESCRIPTOR, REPORT_ID_INPUT, build_calibration_feature, build_firmware_feature,
    build_pairing_feature, build_version_feature,
};
#[cfg(unix)]
use std::fs;
use std::io;
#[cfg(any(unix, test))]
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

#[cfg(any(unix, test))]
const UHID_CREATE2: u32 = 11;
#[cfg(unix)]
const UHID_DESTROY: u32 = 1;
#[cfg(any(unix, test))]
const UHID_START: u32 = 2;
#[cfg(any(unix, test))]
const UHID_STOP: u32 = 3;
#[cfg(any(unix, test))]
const UHID_OUTPUT: u32 = 6;
#[cfg(any(unix, test))]
const UHID_GET_REPORT: u32 = 9;
#[cfg(any(unix, test))]
const UHID_GET_REPORT_REPLY: u32 = 10;
#[cfg(unix)]
const UHID_INPUT2: u32 = 12;
#[cfg(any(unix, test))]
const UHID_SET_REPORT: u32 = 13;
#[cfg(any(unix, test))]
const UHID_SET_REPORT_REPLY: u32 = 14;
#[cfg(any(unix, test))]
const UHID_DATA_MAX: usize = 4096;
#[cfg(any(unix, test))]
const UHID_OUTPUT_REPORT: u8 = 1;
#[cfg(any(unix, test))]
const UHID_EVENT_SIZE: usize = 4380;
const EIO_ERR: u16 = 5;

/// Neutral 64-byte `DualSense` USB Input Report `0x01`.
#[must_use]
pub fn neutral_input_report(seq: u8) -> [u8; 64] {
    let mut r = [0_u8; 64];
    r[0] = REPORT_ID_INPUT;
    r[1] = 128; // LX
    r[2] = 128; // LY
    r[3] = 128; // RX
    r[4] = 128; // RY
    r[7] = seq;
    r[8] = 0x08; // neutral hat
    r
}

/// Abstract event emitted by the kernel UHID device (or a mock backend).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UhidEvent {
    /// Kernel started the virtual device (`hid-playstation` bound).
    Started,
    /// Kernel stopped the virtual device.
    Stopped,
    /// Output report bytes sent by host/game.
    Output(Vec<u8>),
    /// Feature report query from host/kernel.
    GetReport {
        /// Request identifier echoed in the reply.
        id: u32,
        /// Requested report number.
        report_num: u8,
    },
    /// Set report request from host/kernel (`UHID_SET_REPORT`).
    SetReport {
        /// Request identifier echoed in `UHID_SET_REPORT_REPLY`.
        id: u32,
        /// Target report number.
        report_num: u8,
        /// Report type (`0` = feature, `1` = output, `2` = input).
        rtype: u8,
        /// Report payload bytes.
        data: Vec<u8>,
    },
}

/// Mockable transport trait for `/dev/uhid`.
pub trait UhidBackend: Send {
    /// Sends the `UHID_CREATE2` descriptor registration.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing fails.
    fn create_device(&mut self, name: &str, descriptor: &[u8]) -> io::Result<()>;

    /// Sends one 64-byte Input Report `0x01`.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing fails.
    fn send_input(&mut self, report: &[u8; 64]) -> io::Result<()>;

    /// Sends a feature report reply for `UHID_GET_REPORT`.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing fails.
    fn reply_feature(&mut self, id: u32, data: &[u8]) -> io::Result<()>;

    /// Sends a feature report error reply for an unsupported `UHID_GET_REPORT`.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing fails.
    fn reply_feature_error(&mut self, _id: u32, _err: u16) -> io::Result<()> {
        Ok(())
    }

    /// Sends a `UHID_SET_REPORT_REPLY` acknowledgement for `UHID_SET_REPORT`.
    ///
    /// # Errors
    /// Returns an `io::Error` if writing fails.
    fn reply_set_report(&mut self, _id: u32, _err: u16) -> io::Result<()> {
        Ok(())
    }

    /// Non-blocking poll for the next kernel event.
    ///
    /// # Errors
    /// Returns an `io::Error` on fatal disconnect.
    fn poll_event(&mut self) -> io::Result<Option<UhidEvent>>;
}

/// Builds a clean-room feature reply payload for supported `DualSense` report IDs.
#[must_use]
pub fn build_feature_reply(report_num: u8, mac: [u8; 6]) -> Option<Vec<u8>> {
    match report_num {
        FEATURE_ID_CALIBRATION => Some(build_calibration_feature().to_vec()),
        FEATURE_ID_FIRMWARE => Some(build_firmware_feature().to_vec()),
        FEATURE_ID_PAIRING => Some(build_pairing_feature(mac).to_vec()),
        FEATURE_ID_VERSION => Some(build_version_feature().to_vec()),
        _ => None,
    }
}

#[cfg(any(unix, test))]
fn encode_create2_event(name: &str, descriptor: &[u8]) -> Vec<u8> {
    // Exact `struct uhid_event` layout (`4380` bytes on Linux).
    let mut ev = vec![0_u8; UHID_EVENT_SIZE];
    ev[0..4].copy_from_slice(&UHID_CREATE2.to_le_bytes());
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len().min(127);
    ev[4..4 + name_len].copy_from_slice(&name_bytes[..name_len]);
    let phys = b"sensed/input0";
    ev[132..132 + phys.len()].copy_from_slice(phys);
    let rd_size = u16::try_from(descriptor.len().min(UHID_DATA_MAX)).unwrap_or(0);
    ev[260..262].copy_from_slice(&rd_size.to_le_bytes());
    ev[262..264].copy_from_slice(&3_u16.to_le_bytes()); // BUS_USB
    ev[264..268].copy_from_slice(&u32::from(SONY_VID).to_le_bytes());
    ev[268..272].copy_from_slice(&u32::from(DUALSENSE_PID).to_le_bytes());
    ev[272..276].copy_from_slice(&0x0100_u32.to_le_bytes()); // version
    ev[280..280 + usize::from(rd_size)].copy_from_slice(&descriptor[..usize::from(rd_size)]);
    ev
}

#[cfg(unix)]
fn encode_input2_event(report: &[u8; 64]) -> [u8; 6 + 64] {
    let mut ev = [0_u8; 6 + 64];
    ev[0..4].copy_from_slice(&UHID_INPUT2.to_le_bytes());
    ev[4..6].copy_from_slice(&64_u16.to_le_bytes());
    ev[6..70].copy_from_slice(report);
    ev
}

#[cfg(any(unix, test))]
fn encode_get_report_reply(id: u32, err: u16, data: &[u8]) -> Vec<u8> {
    let len = data.len().min(UHID_DATA_MAX);
    let mut ev = vec![0_u8; 12 + len];
    ev[0..4].copy_from_slice(&UHID_GET_REPORT_REPLY.to_le_bytes());
    ev[4..8].copy_from_slice(&id.to_le_bytes());
    ev[8..10].copy_from_slice(&err.to_le_bytes());
    let size = u16::try_from(len).unwrap_or(0);
    ev[10..12].copy_from_slice(&size.to_le_bytes());
    ev[12..12 + len].copy_from_slice(&data[..len]);
    ev
}

#[cfg(any(unix, test))]
fn encode_set_report_reply(id: u32, err: u16) -> [u8; 10] {
    let mut ev = [0_u8; 10];
    ev[0..4].copy_from_slice(&UHID_SET_REPORT_REPLY.to_le_bytes());
    ev[4..8].copy_from_slice(&id.to_le_bytes());
    ev[8..10].copy_from_slice(&err.to_le_bytes());
    ev
}

#[cfg(any(unix, test))]
fn decode_uhid_event(buf: &[u8]) -> Option<UhidEvent> {
    let n = buf.len();
    if n < 4 {
        return None;
    }
    let kind = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    match kind {
        UHID_START => Some(UhidEvent::Started),
        UHID_STOP => Some(UhidEvent::Stopped),
        UHID_OUTPUT if n >= 7 + UHID_DATA_MAX && buf[6 + UHID_DATA_MAX] == UHID_OUTPUT_REPORT => {
            let size = usize::from(u16::from_le_bytes([
                buf[4 + UHID_DATA_MAX],
                buf[5 + UHID_DATA_MAX],
            ]));
            let safe_size = size.min(UHID_DATA_MAX).min(n.saturating_sub(4));
            Some(UhidEvent::Output(buf[4..4 + safe_size].to_vec()))
        }
        UHID_GET_REPORT if n >= 10 => {
            let id = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let report_num = buf[8];
            Some(UhidEvent::GetReport { id, report_num })
        }
        UHID_SET_REPORT if n >= 12 => {
            let id = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let report_num = buf[8];
            let rtype = buf[9];
            let size = usize::from(u16::from_le_bytes([buf[10], buf[11]]));
            let safe_size = size.min(UHID_DATA_MAX).min(n.saturating_sub(12));
            Some(UhidEvent::SetReport {
                id,
                report_num,
                rtype,
                data: buf[12..12 + safe_size].to_vec(),
            })
        }
        _ => None,
    }
}

#[cfg(any(unix, test))]
fn poll_event_from_reader_buf<R: Read>(
    reader: &mut R,
    buf: &mut [u8; UHID_EVENT_SIZE],
) -> io::Result<Option<UhidEvent>> {
    let n = match reader.read(buf) {
        Ok(n) => n,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    Ok(decode_uhid_event(&buf[..n]))
}

#[cfg(test)]
fn poll_event_from_reader<R: Read>(reader: &mut R) -> io::Result<Option<UhidEvent>> {
    let mut buf = vec![0_u8; UHID_EVENT_SIZE];
    let arr: &mut [u8; UHID_EVENT_SIZE] = buf
        .as_mut_slice()
        .try_into()
        .expect("fixed UHID_EVENT_SIZE");
    poll_event_from_reader_buf(reader, arr)
}

/// Real Linux `/dev/uhid` implementation matching the kernel `uhid_event` ABI.
#[cfg(unix)]
pub struct LinuxUhidBackend {
    file: fs::File,
    poll_buf: Box<[u8; UHID_EVENT_SIZE]>,
}

#[cfg(unix)]
impl LinuxUhidBackend {
    /// Opens `/dev/uhid` non-blocking.
    ///
    /// # Errors
    /// Returns an `io::Error` if `/dev/uhid` is missing or lacks read/write permissions.
    pub fn open() -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x0008_0800) // O_CLOEXEC | O_NONBLOCK
            .open("/dev/uhid")?;
        Ok(Self {
            file,
            poll_buf: Box::new([0_u8; UHID_EVENT_SIZE]),
        })
    }

    fn write_u32_buf(file: &mut fs::File, buf: &[u8]) -> io::Result<()> {
        file.write_all(buf)
    }
}

#[cfg(unix)]
impl UhidBackend for LinuxUhidBackend {
    fn create_device(&mut self, name: &str, descriptor: &[u8]) -> io::Result<()> {
        let ev = encode_create2_event(name, descriptor);
        Self::write_u32_buf(&mut self.file, &ev)
    }

    fn send_input(&mut self, report: &[u8; 64]) -> io::Result<()> {
        let ev = encode_input2_event(report);
        Self::write_u32_buf(&mut self.file, &ev)
    }

    fn reply_feature(&mut self, id: u32, data: &[u8]) -> io::Result<()> {
        let ev = encode_get_report_reply(id, 0, data);
        Self::write_u32_buf(&mut self.file, &ev)
    }

    fn reply_feature_error(&mut self, id: u32, err: u16) -> io::Result<()> {
        let ev = encode_get_report_reply(id, err, &[]);
        Self::write_u32_buf(&mut self.file, &ev)
    }

    fn reply_set_report(&mut self, id: u32, err: u16) -> io::Result<()> {
        let ev = encode_set_report_reply(id, err);
        Self::write_u32_buf(&mut self.file, &ev)
    }

    fn poll_event(&mut self) -> io::Result<Option<UhidEvent>> {
        poll_event_from_reader_buf(&mut self.file, &mut self.poll_buf)
    }
}

#[cfg(unix)]
impl Drop for LinuxUhidBackend {
    fn drop(&mut self) {
        let destroy = UHID_DESTROY.to_le_bytes();
        let _ = self.file.write_all(&destroy);
    }
}

/// High-level virtual `DualSense` endpoint wrapper.
pub struct VirtualDualSense<B: UhidBackend> {
    backend: B,
    mac: [u8; 6],
    seq: u8,
    started_at: Instant,
}

impl<B: UhidBackend> VirtualDualSense<B> {
    /// Creates and registers the virtual `DualSense` using our clean-room descriptor.
    ///
    /// # Errors
    /// Returns an `io::Error` if device creation fails.
    pub fn create(mut backend: B, mac: [u8; 6]) -> io::Result<Self> {
        backend.create_device("DualSense Wireless Controller", HID_REPORT_DESCRIPTOR)?;
        Ok(Self {
            backend,
            mac,
            seq: 0,
            started_at: Instant::now(),
        })
    }

    /// Sends one complete gamepad input state as USB Input Report `0x01`.
    ///
    /// # Errors
    /// Returns an `io::Error` if the backend write fails.
    pub fn send_input_state(&mut self, state: &DualSenseInputState) -> io::Result<()> {
        // DualSense sensor timestamp ticks at 3 MHz (0.333 us).
        #[allow(clippy::cast_possible_truncation)]
        let ts = (self.started_at.elapsed().as_nanos() / 333) as u32;
        let r = encode_input_report(state, self.seq, ts);
        self.seq = self.seq.wrapping_add(1);
        self.backend.send_input(&r)
    }

    /// Sends one neutral heartbeat report (used at 4 ms idle cadence).
    ///
    /// # Errors
    /// Returns an `io::Error` if the backend write fails.
    pub fn send_neutral(&mut self) -> io::Result<()> {
        let r = neutral_input_report(self.seq);
        self.seq = self.seq.wrapping_add(1);
        self.backend.send_input(&r)
    }

    /// Returns a reference to the underlying backend (for diagnostics/tests).
    #[must_use]
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Polls one event, automatically answering `GetReport` and `SetReport` queries.
    ///
    /// # Errors
    /// Returns an `io::Error` if polling or replying fails.
    pub fn poll(&mut self) -> io::Result<Option<UhidEvent>> {
        let ev = self.backend.poll_event()?;
        match &ev {
            Some(UhidEvent::GetReport { id, report_num }) => {
                if let Some(reply) = build_feature_reply(*report_num, self.mac) {
                    self.backend.reply_feature(*id, &reply)?;
                } else {
                    self.backend.reply_feature_error(*id, EIO_ERR)?;
                }
            }
            Some(UhidEvent::SetReport { id, .. }) => {
                self.backend.reply_set_report(*id, 0)?;
            }
            _ => {}
        }
        Ok(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockUhid {
        created: bool,
        inputs: usize,
        replies: Vec<(u32, u8)>,
        feature_errors: Vec<(u32, u16)>,
        set_report_replies: Vec<(u32, u16)>,
        queued: VecDeque<UhidEvent>,
    }

    impl MockUhid {
        fn with_events(events: impl IntoIterator<Item = UhidEvent>) -> Self {
            Self {
                created: false,
                inputs: 0,
                replies: Vec::new(),
                feature_errors: Vec::new(),
                set_report_replies: Vec::new(),
                queued: events.into_iter().collect(),
            }
        }
    }

    impl UhidBackend for MockUhid {
        fn create_device(&mut self, _name: &str, desc: &[u8]) -> io::Result<()> {
            assert_ne!(desc, []);
            self.created = true;
            Ok(())
        }
        fn send_input(&mut self, report: &[u8; 64]) -> io::Result<()> {
            assert_eq!(report[0], REPORT_ID_INPUT);
            self.inputs += 1;
            Ok(())
        }
        fn reply_feature(&mut self, id: u32, data: &[u8]) -> io::Result<()> {
            self.replies.push((id, data[0]));
            Ok(())
        }
        fn reply_feature_error(&mut self, id: u32, err: u16) -> io::Result<()> {
            self.feature_errors.push((id, err));
            Ok(())
        }
        fn reply_set_report(&mut self, id: u32, err: u16) -> io::Result<()> {
            self.set_report_replies.push((id, err));
            Ok(())
        }
        fn poll_event(&mut self) -> io::Result<Option<UhidEvent>> {
            Ok(self.queued.pop_front())
        }
    }

    struct ErrReader(io::ErrorKind);

    impl Read for ErrReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }
    }

    #[test]
    fn virtual_dualsense_answers_feature_queries_and_heartbeats() {
        let mock = MockUhid::with_events([UhidEvent::GetReport {
            id: 7,
            report_num: FEATURE_ID_VERSION,
        }]);
        let mut pad = VirtualDualSense::create(mock, [0x02, 1, 2, 3, 4, 5]).expect("create");
        let _ = pad.poll().expect("poll");
        pad.send_neutral().expect("heartbeat");
        assert!(pad.backend.created);
        assert_eq!(pad.backend.inputs, 1);
        assert_eq!(pad.backend.replies, vec![(7, FEATURE_ID_VERSION)]);
        assert_eq!(pad.backend.feature_errors, Vec::new());
    }

    #[test]
    fn virtual_dualsense_replies_eio_on_unknown_get_report_and_ok_on_set_report() {
        let mock = MockUhid::with_events([
            UhidEvent::GetReport {
                id: 42,
                report_num: 0xFE,
            },
            UhidEvent::SetReport {
                id: 99,
                report_num: 0x05,
                rtype: 0,
                data: vec![0x05, 0xAA, 0xBB],
            },
        ]);
        let mut pad = VirtualDualSense::create(mock, [0x02, 1, 2, 3, 4, 5]).expect("create");

        let ev1 = pad.poll().expect("poll unknown get_report");
        assert_eq!(
            ev1,
            Some(UhidEvent::GetReport {
                id: 42,
                report_num: 0xFE,
            })
        );
        let ev2 = pad.poll().expect("poll set_report");
        assert_eq!(
            ev2,
            Some(UhidEvent::SetReport {
                id: 99,
                report_num: 0x05,
                rtype: 0,
                data: vec![0x05, 0xAA, 0xBB],
            })
        );

        assert_eq!(pad.backend().replies, Vec::new());
        assert_eq!(pad.backend().feature_errors, vec![(42, 5)]);
        assert_eq!(pad.backend().set_report_replies, vec![(99, 0)]);
    }

    #[test]
    fn encode_create2_layout_is_4380_bytes() {
        let desc = [0x05_u8, 0x01, 0x09, 0x05, 0xA1, 0x01, 0xC0];
        let ev = encode_create2_event("DualSense Wireless Controller", &desc);
        assert_eq!(ev.len(), 4380);
        assert_eq!(&ev[0..4], &UHID_CREATE2.to_le_bytes());
        assert!(ev[4..33].starts_with(b"DualSense Wireless Controller"));
        assert_eq!(ev[260..262], 7_u16.to_le_bytes());
        assert_eq!(ev[262..264], 3_u16.to_le_bytes());
        assert_eq!(ev[264..268], u32::from(SONY_VID).to_le_bytes());
        assert_eq!(ev[268..272], u32::from(DUALSENSE_PID).to_le_bytes());
        assert_eq!(ev[272..276], 0x0100_u32.to_le_bytes());
        assert_eq!(&ev[280..280 + desc.len()], &desc);
    }

    #[test]
    fn decode_uhid_output_enforces_bounds_and_rtype() {
        let mut short = vec![0_u8; 4102];
        short[0..4].copy_from_slice(&UHID_OUTPUT.to_le_bytes());
        assert_eq!(decode_uhid_event(&short), None);

        let mut wrong_rtype = vec![0_u8; 4103];
        wrong_rtype[0..4].copy_from_slice(&UHID_OUTPUT.to_le_bytes());
        wrong_rtype[4..8].copy_from_slice(&[0x02, 0x01, 0x00, 0xFF]);
        wrong_rtype[4 + UHID_DATA_MAX..6 + UHID_DATA_MAX].copy_from_slice(&4_u16.to_le_bytes());
        wrong_rtype[6 + UHID_DATA_MAX] = 0; // UHID_FEATURE_REPORT, not UHID_OUTPUT_REPORT
        assert_eq!(decode_uhid_event(&wrong_rtype), None);

        let mut valid = vec![0_u8; 4103];
        valid[0..4].copy_from_slice(&UHID_OUTPUT.to_le_bytes());
        valid[4..8].copy_from_slice(&[0x02, 0x01, 0x00, 0xFF]);
        valid[4 + UHID_DATA_MAX..6 + UHID_DATA_MAX].copy_from_slice(&4_u16.to_le_bytes());
        valid[6 + UHID_DATA_MAX] = 1; // UHID_OUTPUT_REPORT
        assert_eq!(
            decode_uhid_event(&valid),
            Some(UhidEvent::Output(vec![0x02, 0x01, 0x00, 0xFF]))
        );
    }

    #[test]
    fn decode_uhid_set_report_and_clamp_payload() {
        let mut short = vec![0_u8; 11];
        short[0..4].copy_from_slice(&UHID_SET_REPORT.to_le_bytes());
        assert_eq!(decode_uhid_event(&short), None);

        let mut buf = vec![0_u8; 16];
        buf[0..4].copy_from_slice(&UHID_SET_REPORT.to_le_bytes());
        buf[4..8].copy_from_slice(&0x1234_5678_u32.to_le_bytes());
        buf[8] = 0x05; // rnum
        buf[9] = 0x00; // rtype (feature)
        buf[10..12].copy_from_slice(&64_u16.to_le_bytes()); // larger than buffer
        buf[12..16].copy_from_slice(&[0x05, 0x10, 0x20, 0x30]);

        assert_eq!(
            decode_uhid_event(&buf),
            Some(UhidEvent::SetReport {
                id: 0x1234_5678,
                report_num: 0x05,
                rtype: 0x00,
                data: vec![0x05, 0x10, 0x20, 0x30],
            })
        );
    }

    #[test]
    fn encode_replies_match_kernel_layout() {
        let set_reply = encode_set_report_reply(0xAABB_CCDD, 0);
        assert_eq!(set_reply.len(), 10);
        assert_eq!(&set_reply[0..4], &UHID_SET_REPORT_REPLY.to_le_bytes());
        assert_eq!(&set_reply[4..8], &0xAABB_CCDD_u32.to_le_bytes());
        assert_eq!(&set_reply[8..10], &0_u16.to_le_bytes());

        let get_err = encode_get_report_reply(0x0102_0304, 5, &[]);
        assert_eq!(get_err.len(), 12);
        assert_eq!(&get_err[0..4], &UHID_GET_REPORT_REPLY.to_le_bytes());
        assert_eq!(&get_err[4..8], &0x0102_0304_u32.to_le_bytes());
        assert_eq!(&get_err[8..10], &5_u16.to_le_bytes());
        assert_eq!(&get_err[10..12], &0_u16.to_le_bytes());
    }

    #[test]
    fn poll_treats_eintr_and_wouldblock_as_non_fatal_none() {
        let mut eintr = ErrReader(io::ErrorKind::Interrupted);
        assert_eq!(poll_event_from_reader(&mut eintr).expect("eintr"), None);

        let mut would_block = ErrReader(io::ErrorKind::WouldBlock);
        assert_eq!(
            poll_event_from_reader(&mut would_block).expect("wouldblock"),
            None
        );

        let mut broken = ErrReader(io::ErrorKind::BrokenPipe);
        assert!(poll_event_from_reader(&mut broken).is_err());
    }
}
