/// Minimal H.264 RTP depacketizer (RFC 6184).
///
/// Accepts single NAL units, STAP-A and FU-A packets. Output is Annex B
/// (each NAL unit prefixed with a 4-byte start code), ready for OpenH264.
#[derive(Default)]
pub struct H264Depacketizer {
    fu_active: bool,
    invalid: bool,
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

impl H264Depacketizer {
    /// Append the payload of one RTP packet to `out`.
    pub fn depacketize(&mut self, payload: &[u8], out: &mut Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        let nal_type = payload[0] & 0x1F;
        if self.fu_active && nal_type != 28 {
            self.invalid = true;
        }
        match nal_type {
            // Single NAL unit packet
            1..=23 => {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(payload);
            }
            // STAP-A: several NAL units in one packet
            24 => {
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let size = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if size == 0 || i + size > payload.len() {
                        self.invalid = true;
                        break;
                    }
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(&payload[i..i + size]);
                    i += size;
                }
                self.invalid |= i != payload.len();
            }
            // FU-A: one NAL unit split over several packets
            28 => {
                if payload.len() < 2 {
                    self.invalid = true;
                    return;
                }
                let indicator = payload[0];
                let fu_header = payload[1];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                let original_type = fu_header & 0x1F;
                if start {
                    self.invalid |= self.fu_active;
                    out.extend_from_slice(&START_CODE);
                    // Rebuild the original NAL header: NRI bits from the FU indicator, type from FU header.
                    out.push((indicator & 0xE0) | original_type);
                    self.fu_active = true;
                } else if !self.fu_active {
                    self.invalid = true;
                    // Lost the first fragment; drop the rest.
                    return;
                }
                out.extend_from_slice(&payload[2..]);
                if end {
                    self.fu_active = false;
                }
            }
            // Other packetization modes (STAP-B, MTAP, FU-B) are not used by JetKVM.
            _ => {}
        }
    }

    pub fn complete(&self) -> bool {
        !self.invalid && !self.fu_active
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}
