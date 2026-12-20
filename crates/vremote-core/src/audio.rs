//! Audio deframing, IMA/DVI ADPCM decoding, 8kHz->16kHz upsampling, gain scaling,
//! and RMS level metering for `vremote`.

use crate::CoreError;

const ATVV_HEADER_LEN: usize = 6;
const MAX_STEP_INDEX: usize = 88;

/// Standard IMA/DVI ADPCM step size table (89 entries).
const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Standard IMA/DVI ADPCM index adjustment table (16 entries).
const INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Parsed ATVV 6-byte header + compressed nibble payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtvvFrame<'a> {
    pub sequence: u16,
    pub frame_id: u8,
    pub init_predictor: i16,
    pub init_step_index: u8,
    pub payload: &'a [u8],
}

/// Deframe an ATVV 6-byte header packet (`3B App + 3B DVI + N bytes ADPCM nibbles`).
///
/// # Errors
/// Returns [`CoreError::MalformedAudioPacket`] if the packet is shorter than 7 bytes.
pub fn deframe_atvv_6b(packet: &[u8]) -> Result<AtvvFrame<'_>, CoreError> {
    if packet.len() <= ATVV_HEADER_LEN {
        return Err(CoreError::MalformedAudioPacket(
            "ATVV packet shorter than 6-byte header + payload",
        ));
    }

    let sequence = u16::from_be_bytes([packet[0], packet[1]]);
    let frame_id = packet[2];
    let init_predictor = i16::from_be_bytes([packet[3], packet[4]]);
    let init_step_index = packet[5].min(u8::try_from(MAX_STEP_INDEX).unwrap_or(88));

    Ok(AtvvFrame {
        sequence,
        frame_id,
        init_predictor,
        init_step_index,
        payload: &packet[ATVV_HEADER_LEN..],
    })
}

/// Strip a fixed-size header offset from a generic HID audio report.
///
/// # Errors
/// Returns [`CoreError::MalformedAudioPacket`] if the packet is shorter than `offset`.
pub fn deframe_header_strip(packet: &[u8], offset: usize) -> Result<&[u8], CoreError> {
    packet.get(offset..).ok_or(CoreError::MalformedAudioPacket(
        "HID audio packet shorter than configured header offset",
    ))
}

/// Stateful IMA/DVI ADPCM decoder.
#[derive(Debug, Clone, Default)]
pub struct ImaAdpcmDecoder {
    predictor: i32,
    step_index: usize,
}

impl ImaAdpcmDecoder {
    /// Create a fresh decoder initialized to zero state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset predictor and step index (e.g. from an ATVV per-frame DVI header).
    pub fn reset(&mut self, predictor: i16, step_index: u8) {
        self.predictor = i32::from(predictor);
        self.step_index = usize::from(step_index).min(MAX_STEP_INDEX);
    }

    /// Decode a single 4-bit IMA-ADPCM nibble into a 16-bit PCM sample.
    #[inline]
    pub fn decode_nibble(&mut self, nibble: u8) -> i16 {
        let code = usize::from(nibble & 0x0f);
        let step = STEP_TABLE[self.step_index];

        let mut diff = step >> 3;
        if (code & 4) != 0 {
            diff += step;
        }
        if (code & 2) != 0 {
            diff += step >> 1;
        }
        if (code & 1) != 0 {
            diff += step >> 2;
        }

        if (code & 8) != 0 {
            self.predictor -= diff;
        } else {
            self.predictor += diff;
        }

        self.predictor = self
            .predictor
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX));

        let next_idx = i32::try_from(self.step_index).unwrap_or(0) + INDEX_TABLE[code];
        self.step_index = usize::try_from(next_idx.clamp(0, 88)).unwrap_or(0);

        i16::try_from(self.predictor).unwrap_or(0)
    }

    /// Decode an ATVV v0.4 frame (resets state per frame, MSB nibble first) into `out`.
    pub fn decode_atvv_frame(&mut self, frame: &AtvvFrame<'_>, out: &mut Vec<i16>) {
        self.reset(frame.init_predictor, frame.init_step_index);
        self.decode_raw_bytes(frame.payload, out);
    }

    /// Decode headerless IMA-ADPCM bytes (ATVV v1.0, continuous state, MSB nibble first) into `out`.
    pub fn decode_raw_bytes(&mut self, payload: &[u8], out: &mut Vec<i16>) {
        out.reserve(payload.len() * 2);
        for &byte in payload {
            out.push(self.decode_nibble(byte >> 4));
            out.push(self.decode_nibble(byte & 0x0f));
        }
    }
}

/// First-order DC-blocking high-pass filter (~20 Hz cutoff at 16 kHz).
///
/// Removes DC bias accumulated by stateful IMA-ADPCM decoders or MEMS
/// microphone preamps without affecting speech frequencies.
#[derive(Debug, Clone, Default)]
pub struct DcBlocker {
    prev_in: f32,
    prev_out: f32,
}

impl DcBlocker {
    /// Pole radius for ~20 Hz cutoff at 16 kHz (`1 - 2*pi*20/16000 ≈ 0.992`).
    const R: f32 = 0.992;

    /// Create a new DC blocker with zeroed filter state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset internal filter state (call at stream start or decoder resync).
    pub fn reset(&mut self) {
        self.prev_in = 0.0;
        self.prev_out = 0.0;
    }

    /// Filter PCM S16LE samples in place with saturation.
    #[allow(clippy::cast_possible_truncation)]
    pub fn process_in_place(&mut self, samples: &mut [i16]) {
        for sample in samples {
            let x = f32::from(*sample);
            let y = x - self.prev_in + Self::R * self.prev_out;
            self.prev_in = x;
            self.prev_out = y;
            *sample = y.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        }
    }
}

/// Apply gain in dB to PCM S16LE samples with saturation.
#[allow(clippy::cast_possible_truncation)]
pub fn apply_gain_db(samples: &mut [i16], gain_db: f32) {
    if gain_db.abs() < 0.01 {
        return;
    }
    let scale = 10.0_f32.powf(gain_db / 20.0);
    for sample in samples {
        let scaled = (f32::from(*sample) * scale)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX));
        *sample = scaled as i16;
    }
}

/// Linearly upsample 8kHz mono PCM to 16kHz mono PCM.
pub fn upsample_8k_to_16k(input: &[i16], out: &mut Vec<i16>) {
    out.reserve(input.len() * 2);
    for (idx, &cur) in input.iter().enumerate() {
        out.push(cur);
        let next = input.get(idx + 1).copied().unwrap_or(cur);
        let mid = i16::try_from(i32::midpoint(i32::from(cur), i32::from(next))).unwrap_or(cur);
        out.push(mid);
    }
}

/// Compute RMS level in dBFS (`-96.0..=0.0`) for UI audio visualization.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn rms_db(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return -96.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let norm = f64::from(s) / f64::from(i16::MAX);
            norm * norm
        })
        .sum();
    let rms = (sum_sq / samples.len() as f64).sqrt();
    if rms <= 1e-5 {
        -96.0
    } else {
        (20.0 * rms.log10()) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_134_byte_atvv_frame_to_256_samples() -> Result<(), CoreError> {
        let mut packet = vec![0_u8; 134];
        packet[0] = 0x00;
        packet[1] = 0x07; // seq = 7
        packet[3] = 0x00;
        packet[4] = 0x10; // predictor = 16
        packet[5] = 10; // step_index = 10

        let frame = deframe_atvv_6b(&packet)?;
        assert_eq!(frame.sequence, 7);
        assert_eq!(frame.init_predictor, 16);
        assert_eq!(frame.init_step_index, 10);
        assert_eq!(frame.payload.len(), 128);

        let mut decoder = ImaAdpcmDecoder::new();
        let mut pcm = Vec::new();
        decoder.decode_atvv_frame(&frame, &mut pcm);
        assert_eq!(pcm.len(), 256);
        Ok(())
    }

    #[test]
    fn rejects_truncated_atvv_packet() {
        assert!(matches!(
            deframe_atvv_6b(&[0, 1, 2, 3, 4, 5]),
            Err(CoreError::MalformedAudioPacket(_))
        ));
    }

    #[test]
    fn upsample_doubles_sample_count_with_linear_midpoint() {
        let mut out = Vec::new();
        upsample_8k_to_16k(&[0, 1000, 2000], &mut out);
        assert_eq!(out, vec![0, 500, 1000, 1500, 2000, 2000]);
    }

    #[test]
    fn gain_scales_and_clamps() {
        let mut samples = [1000_i16, 20000_i16, -20000_i16];
        apply_gain_db(&mut samples, 6.0206); // ~2x
        assert!((samples[0] - 2000).abs() <= 2);
        assert_eq!(samples[1], i16::MAX);
        assert_eq!(samples[2], i16::MIN);
    }

    #[test]
    fn rms_db_of_silence_is_floor() {
        assert!((rms_db(&[0, 0, 0, 0]) - (-96.0)).abs() < 0.01);
        assert!(rms_db(&[i16::MAX, i16::MAX]) > -0.1);
    }

    #[test]
    fn dc_blocker_removes_constant_bias_while_preserving_speech_tone() {
        let mut blocker = DcBlocker::new();
        let mut dc = vec![2000_i16; 1600];
        blocker.process_in_place(&mut dc);
        let tail_avg: f32 = dc[1200..].iter().map(|&s| f32::from(s)).sum::<f32>() / 400.0;
        assert!(tail_avg.abs() < 5.0, "expected DC removed, got {tail_avg}");

        blocker.reset();
        let mut tone: Vec<i16> = (0..1600)
            .map(|i| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let v =
                    (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 16_000.0).sin() * 10_000.0;
                #[allow(clippy::cast_possible_truncation)]
                {
                    v.round() as i16
                }
            })
            .collect();
        blocker.process_in_place(&mut tone);
        let peak = tone[400..].iter().map(|&s| s.abs()).max().unwrap_or(0);
        assert!(peak > 9800, "expected 1 kHz tone preserved, peak={peak}");
    }
}
