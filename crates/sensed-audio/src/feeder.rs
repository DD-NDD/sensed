//! Cross-platform 4-channel 48 kHz `s16le` PCM -> 2 kHz `HapticBlock2k` feeder.
//!
//! Accumulates arbitrary-sized USB/IP isochronous OUT frames (e.g. `384 B` per
//! 1 ms USB SOF), extracts channels 3/4 (rear-left / rear-right `DualSense`
//! haptics), decimates to 2 kHz, and emits one [`HapticBlock2k`] every 8 ms.

use sensed_core::HapticBlock2k;
use sensed_dsp::decimator::Decimator2k;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// 4 ms capture chunks at 48 kHz (`192` frames = `1536 B`; 2 chunks = 1 8 ms block).
pub const CAPTURE_FRAMES: usize = 192;
/// Byte size per 4-channel `s16le` frame.
pub const BYTES_PER_FRAME: usize = 8;
/// Byte size per 4 ms capture read.
pub const CAPTURE_CHUNK_BYTES: usize = CAPTURE_FRAMES * BYTES_PER_FRAME;
/// Maximum queued 8 ms haptics blocks before producer drops oldest (`48 ms` hard cap).
pub const WAVE_QUEUE_MAX_BLOCKS: usize = 6;
/// Target steady-state depth retained when draining burst excess (`<= 32 ms`).
pub const WAVE_QUEUE_DRAIN_TARGET: usize = 4;
/// Maximum block age before consumer discards it as stale.
pub const WAVE_STALE_AGE: Duration = Duration::from_millis(48);

/// Pushes one 8 ms block into the bounded queue; returns `true` if the oldest block was evicted.
pub fn push_haptic_block(
    queue: &mut VecDeque<(HapticBlock2k, Instant)>,
    block: HapticBlock2k,
    now: Instant,
) -> bool {
    let mut overflowed = false;
    while queue.len() >= WAVE_QUEUE_MAX_BLOCKS {
        let _ = queue.pop_front();
        overflowed = true;
    }
    queue.push_back((block, now));
    overflowed
}

/// Pops the next fresh 8 ms block, pruning stale entries and capping burst backlog to
/// [`WAVE_QUEUE_DRAIN_TARGET`] so steady-state latency never drifts upward.
/// Returns `(chosen_block, dropped_count)`.
pub fn pop_haptic_block(
    queue: &mut VecDeque<(HapticBlock2k, Instant)>,
    now: Instant,
) -> (Option<HapticBlock2k>, u64) {
    let mut dropped = 0_u64;
    while let Some(&(_, ts)) = queue.front() {
        if now.duration_since(ts) > WAVE_STALE_AGE {
            let _ = queue.pop_front();
            dropped += 1;
        } else {
            break;
        }
    }
    while queue.len() > WAVE_QUEUE_DRAIN_TARGET {
        let _ = queue.pop_front();
        dropped += 1;
    }
    (queue.pop_front().map(|(b, _)| b), dropped)
}

/// Shared live status flags exposed by audio endpoints on all platforms.
#[derive(Debug, Default)]
pub struct AudioHealth {
    /// True when the virtual audio sink/endpoint is ready.
    pub sink_ready: AtomicBool,
    /// True when PCM capture is active.
    pub capture_alive: AtomicBool,
}

/// Stateful accumulator converting raw 4-channel 48 kHz `s16le` PCM into 8 ms
/// [`HapticBlock2k`] blocks via [`Decimator2k`].
pub struct PcmHapticsFeeder {
    decimator: Decimator2k,
    rem: [u8; BYTES_PER_FRAME],
    rem_len: usize,
}

impl Default for PcmHapticsFeeder {
    fn default() -> Self {
        Self::new()
    }
}

impl PcmHapticsFeeder {
    /// Creates a zero-initialized PCM haptics feeder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            decimator: Decimator2k::new(),
            rem: [0_u8; BYTES_PER_FRAME],
            rem_len: 0,
        }
    }

    /// Feeds raw 4-channel 48 kHz `s16le` PCM bytes, invoking `on_block` for every
    /// completed 8 ms (`16`-sample @ 2 kHz) block.
    pub fn push_pcm<F>(&mut self, mut bytes: &[u8], mut on_block: F)
    where
        F: FnMut(HapticBlock2k),
    {
        if self.rem_len > 0 {
            let need = BYTES_PER_FRAME - self.rem_len;
            let take = need.min(bytes.len());
            self.rem[self.rem_len..self.rem_len + take].copy_from_slice(&bytes[..take]);
            self.rem_len += take;
            bytes = &bytes[take..];
            if self.rem_len == BYTES_PER_FRAME {
                self.rem_len = 0;
                let h_left = i16::from_le_bytes([self.rem[4], self.rem[5]]);
                let h_right = i16::from_le_bytes([self.rem[6], self.rem[7]]);
                if let Some(block) = self.decimator.push(h_left, h_right) {
                    on_block(block);
                }
            } else {
                return;
            }
        }

        let (frames, tail) = bytes.as_chunks::<BYTES_PER_FRAME>();
        for frame in frames {
            let h_left = i16::from_le_bytes([frame[4], frame[5]]);
            let h_right = i16::from_le_bytes([frame[6], frame[7]]);
            if let Some(block) = self.decimator.push(h_left, h_right) {
                on_block(block);
            }
        }
        if !tail.is_empty() {
            self.rem[..tail.len()].copy_from_slice(tail);
            self.rem_len = tail.len();
        }
    }

    /// Clears partial frame remainder and FIR decimator history.
    pub fn reset(&mut self) {
        self.rem_len = 0;
        self.decimator.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feeder_accumulates_384b_usb_iso_packets_into_8ms_blocks() {
        let mut feeder = PcmHapticsFeeder::new();
        let mut blocks = Vec::new();
        // 8 * 384 B = 3072 B = 384 frames (8 ms @ 48 kHz) = 16 samples @ 2 kHz
        let frame = [0x10_u8, 0x00, 0x20, 0x00, 0x00, 0x04, 0x00, 0x02];
        let mut iso_pkt = Vec::with_capacity(384);
        for _ in 0..48 {
            iso_pkt.extend_from_slice(&frame);
        }
        assert_eq!(iso_pkt.len(), 384);
        for _ in 0..8 {
            feeder.push_pcm(&iso_pkt, |b| blocks.push(b));
        }
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].left.len(), 16);
    }

    #[test]
    fn feeder_handles_unaligned_byte_splits_cleanly() {
        let mut feeder = PcmHapticsFeeder::new();
        let mut blocks = Vec::new();
        let frame = [0_u8, 0, 0, 0, 0x00, 0x08, 0x00, 0x08];
        let stream: Vec<u8> = std::iter::repeat_n(frame, 384).flatten().collect();
        for chunk in stream.chunks(7) {
            feeder.push_pcm(chunk, |b| blocks.push(b));
        }
        assert_eq!(blocks.len(), 1);
    }

    #[test]
    fn queue_policy_caps_backlog_and_drops_stale_blocks() {
        let mut q = VecDeque::new();
        let t0 = Instant::now();
        let mk = |seq: u32| HapticBlock2k {
            left: [0; 16],
            right: [0; 16],
            sequence: seq,
        };
        assert!(!push_haptic_block(&mut q, mk(1), t0));
        assert!(!push_haptic_block(&mut q, mk(2), t0));
        assert!(!push_haptic_block(&mut q, mk(3), t0));
        assert!(!push_haptic_block(&mut q, mk(4), t0));
        assert!(!push_haptic_block(&mut q, mk(5), t0));
        assert!(!push_haptic_block(&mut q, mk(6), t0));
        assert!(push_haptic_block(&mut q, mk(7), t0));
        assert_eq!(q.len(), WAVE_QUEUE_MAX_BLOCKS);

        let (chosen, dropped) = pop_haptic_block(&mut q, t0 + Duration::from_millis(4));
        assert_eq!(dropped, 2);
        assert_eq!(chosen.expect("fresh block").sequence, 4);
        assert_eq!(q.len(), 3);

        let (stale_chosen, stale_dropped) =
            pop_haptic_block(&mut q, t0 + Duration::from_millis(60));
        assert!(stale_chosen.is_none());
        assert_eq!(stale_dropped, 3);
    }
}
