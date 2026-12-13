//! Sequence-ordered RTP jitter buffer with PLC gap signaling.

use std::collections::BTreeMap;

/// Next item popped from [`JitterBuffer`].
#[derive(Debug, PartialEq, Eq)]
pub enum JitterFrame {
    Packet(Vec<u8>),
    Missing,
    Waiting,
}

/// Sequence-number-keyed jitter buffer that buffers `target_frames` before playout.
#[derive(Debug)]
pub struct JitterBuffer {
    target_frames: usize,
    max_frames: usize,
    max_plc_frames: usize,
    frames: BTreeMap<i32, Vec<u8>>,
    next_seq: Option<u16>,
    primed: bool,
    consecutive_missing: usize,
}

impl JitterBuffer {
    pub fn new(target_frames: usize, max_frames: usize) -> Self {
        let target_frames = target_frames.max(1);
        let max_frames = max_frames.max(target_frames + 2);
        Self {
            target_frames,
            max_frames,
            max_plc_frames: 5,
            frames: BTreeMap::new(),
            next_seq: None,
            primed: false,
            consecutive_missing: 0,
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.next_seq = None;
        self.primed = false;
        self.consecutive_missing = 0;
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Push a received RTP payload into the jitter buffer.
    pub fn push(&mut self, seq: u16, payload: Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        let Some(base) = self.next_seq else {
            self.next_seq = Some(seq);
            self.frames.insert(0, payload);
            return;
        };

        let delta = i32::from(seq.wrapping_sub(base) as i16);
        // Large jump indicates stream restart or sender discontinuity.
        if delta.abs() > 50 {
            self.clear();
            self.next_seq = Some(seq);
            self.frames.insert(0, payload);
            return;
        }
        if delta < 0 {
            return;
        }

        self.frames.entry(delta).or_insert(payload);

        while self.frames.len() > self.max_frames {
            if let Some(first_delta) = self.frames.keys().next().copied() {
                self.shift_base(first_delta + 1);
            }
        }
    }

    /// Pop the next scheduled frame (or `Missing` for PLC / `Waiting` while priming or idle).
    pub fn pop(&mut self) -> JitterFrame {
        let Some(_base) = self.next_seq else {
            return JitterFrame::Waiting;
        };

        if !self.primed {
            if self.frames.len() < self.target_frames {
                return JitterFrame::Waiting;
            }
            self.primed = true;
            // Start playout at earliest buffered sequence number.
            if let Some(&min_delta) = self.frames.keys().next() {
                if min_delta != 0 {
                    self.shift_base(min_delta);
                }
            }
        }

        if let Some(pkt) = self.frames.remove(&0) {
            self.shift_base(1);
            self.consecutive_missing = 0;
            return JitterFrame::Packet(pkt);
        }

        if self.frames.is_empty() {
            if self.consecutive_missing < self.max_plc_frames {
                self.consecutive_missing += 1;
                self.shift_base(1);
                return JitterFrame::Missing;
            }
            self.clear();
            return JitterFrame::Waiting;
        }

        // Future packet is already buffered -> conceal this missing slot.
        self.consecutive_missing += 1;
        if self.consecutive_missing > self.max_plc_frames {
            if let Some(&min_delta) = self.frames.keys().next() {
                self.shift_base(min_delta);
                if let Some(pkt) = self.frames.remove(&0) {
                    self.shift_base(1);
                    self.consecutive_missing = 0;
                    return JitterFrame::Packet(pkt);
                }
            }
            self.clear();
            return JitterFrame::Waiting;
        }

        self.shift_base(1);
        JitterFrame::Missing
    }

    fn shift_base(&mut self, step: i32) {
        if let Some(base) = self.next_seq {
            self.next_seq = Some(base.wrapping_add(step as u16));
        }
        if step == 0 || self.frames.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.frames);
        for (k, v) in old {
            let nk = k - step;
            if nk >= 0 {
                self.frames.insert(nk, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_out_of_order_and_signals_missing_plc() {
        let mut jb = JitterBuffer::new(2, 8);
        jb.push(65535, vec![1]);
        assert_eq!(jb.pop(), JitterFrame::Waiting);

        jb.push(1, vec![3]);
        assert_eq!(jb.pop(), JitterFrame::Packet(vec![1]));
        assert_eq!(jb.pop(), JitterFrame::Missing);
        assert_eq!(jb.pop(), JitterFrame::Packet(vec![3]));
    }

    #[test]
    fn drops_duplicates_and_caps_plc_on_silence() {
        let mut jb = JitterBuffer::new(2, 8);
        jb.push(10, vec![1]);
        jb.push(10, vec![99]);
        jb.push(11, vec![2]);
        assert_eq!(jb.pop(), JitterFrame::Packet(vec![1]));
        assert_eq!(jb.pop(), JitterFrame::Packet(vec![2]));
        for _ in 0..5 {
            assert_eq!(jb.pop(), JitterFrame::Missing);
        }
        assert_eq!(jb.pop(), JitterFrame::Waiting);
    }
}
