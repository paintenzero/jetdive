//! Short jitter window for WebRTC RTP, then assemble only intact H.264 frames.
use crate::h264::H264Depacketizer;
use rtc::rtp::Packet;
use std::time::Duration;
use tokio::time::Instant;

const WAIT: Duration = Duration::from_millis(25);
const WINDOW: usize = 64;

#[derive(Default)]
pub struct Receiver {
    next: Option<u16>,
    last_accepted: Option<Instant>,
    pending: Vec<(Packet, Instant)>,
    stamp: Option<u32>,
    damaged: bool,
    depacketizer: H264Depacketizer,
    frame: Vec<u8>,
}

pub struct Received {
    pub lost: u16,
    pub damaged: bool,
    pub frame: Option<Vec<u8>>,
}

impl Receiver {
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.first().map(|(_, time)| *time + WAIT)
    }

    pub fn push(&mut self, packet: Packet, now: Instant) -> bool {
        // An encoder restart may reuse the track but restart sequence numbers.
        // Never wait half a sequence cycle for the old stream to catch up.
        if self
            .last_accepted
            .is_some_and(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            *self = Self::default();
        }
        let seq = packet.header.sequence_number;
        let next = *self.next.get_or_insert(seq);
        if seq.wrapping_sub(next) >= 0x8000
            || self
                .pending
                .iter()
                .any(|(p, _)| p.header.sequence_number == seq)
        {
            return false;
        }
        self.last_accepted = Some(now);
        self.pending.push((packet, now));
        true
    }

    pub fn pop(&mut self, now: Instant) -> Option<Received> {
        let next = self.next?;
        let (index, lost) = self
            .pending
            .iter()
            .enumerate()
            .map(|(i, (p, _))| (i, p.header.sequence_number.wrapping_sub(next)))
            .min_by_key(|&(_, gap)| gap)?;
        if lost != 0 && self.pending.len() < WINDOW && now < self.pending[0].1 + WAIT {
            return None;
        }
        let (packet, _) = self.pending.remove(index);
        self.next = Some(packet.header.sequence_number.wrapping_add(1));
        let stamp = packet.header.timestamp;
        let missing_marker = self.stamp.is_some_and(|prev| prev != stamp);
        if missing_marker {
            self.frame.clear();
            self.depacketizer.reset();
            self.damaged = false;
        }
        self.stamp = Some(stamp);
        self.damaged |= lost != 0;
        if !self.damaged {
            self.depacketizer
                .depacketize(&packet.payload, &mut self.frame);
            self.damaged = self.frame.len() > 8 * 1024 * 1024;
        }
        let mut result = Received {
            lost,
            damaged: missing_marker,
            frame: None,
        };
        if packet.header.marker {
            result.damaged |= self.damaged || !self.depacketizer.complete();
            if !self.damaged && self.depacketizer.complete() && !self.frame.is_empty() {
                result.frame = Some(std::mem::take(&mut self.frame));
            }
            self.frame.clear();
            self.depacketizer.reset();
            self.stamp = None;
            self.damaged = false;
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(seq: u16, stamp: u32, marker: bool, data: &[u8]) -> Packet {
        let mut p = Packet::default();
        p.header.sequence_number = seq;
        p.header.timestamp = stamp;
        p.header.marker = marker;
        p.payload = data.to_vec().into();
        p
    }
    #[test]
    fn restart_after_silence_accepts_new_sequence_base() {
        let mut r = Receiver::default();
        let now = Instant::now();
        r.push(packet(12345, 1, false, &[0x7c, 0x85, 1]), now);
        r.pop(now).unwrap();
        let later = now + Duration::from_secs(2);
        assert!(r.push(packet(1, 2, true, &[0x65, 7]), later));
        assert_eq!(r.pop(later).unwrap().frame.unwrap(), [0, 0, 0, 1, 0x65, 7]);
    }
    #[test]
    fn reorder_across_wrap_without_duplicate_fragments() {
        let mut r = Receiver::default();
        let now = Instant::now();
        r.push(packet(65535, 1, false, &[0x7c, 0x85, 1]), now);
        r.pop(now).unwrap();
        let end = packet(1, 1, true, &[0x7c, 0x45, 3]);
        assert!(r.push(end.clone(), now));
        assert!(!r.push(end.clone(), now));
        assert!(r.pop(now).is_none());
        r.push(packet(0, 1, false, &[0x7c, 5, 2]), now);
        r.pop(now).unwrap();
        assert_eq!(
            r.pop(now).unwrap().frame.unwrap(),
            [0, 0, 0, 1, 0x65, 1, 2, 3]
        );
        assert!(!r.push(end, now));
    }
    #[test]
    fn lost_fragment_and_missing_marker_do_not_contaminate_next_frame() {
        let mut r = Receiver::default();
        let now = Instant::now();
        r.push(packet(1, 1, false, &[0x7c, 0x85, 1]), now);
        r.pop(now).unwrap();
        r.push(packet(3, 1, true, &[0x7c, 0x45, 3]), now);
        let bad = r.pop(now + WAIT).unwrap();
        assert_eq!(bad.lost, 1);
        assert!(bad.frame.is_none());
        r.push(packet(4, 2, false, &[0x61, 4]), now);
        r.pop(now).unwrap();
        r.push(packet(5, 3, true, &[0x65, 5]), now);
        let good = r.pop(now).unwrap();
        assert!(good.damaged);
        assert_eq!(good.frame.unwrap(), [0, 0, 0, 1, 0x65, 5]);
    }
}
