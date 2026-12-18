//! ATVV wire dialect trait (`AtvvDialect`) and concrete v0.4e / v1.0 adapters.

use std::fmt;

use crate::CoreError;
use crate::protocol::{AudioFraming, CaptureStopReason, InteractionModel};

/// TX command opcodes (Host -> Remote on `ATVV_CHAR_TX`).
pub const CMD_GET_CAPS: u8 = 0x0A;
pub const CMD_MIC_OPEN: u8 = 0x0C;
pub const CMD_MIC_CLOSE: u8 = 0x0D;
pub const CMD_MIC_EXTEND: u8 = 0x0E;

/// CTL notification opcodes (Remote -> Host on `ATVV_CHAR_CTL`).
pub const CTL_AUDIO_STOP: u8 = 0x00;
pub const CTL_AUDIO_START: u8 = 0x04;
pub const CTL_START_SEARCH: u8 = 0x08;
pub const CTL_AUDIO_SYNC: u8 = 0x0A;
pub const CTL_CAPS_RESP: u8 = 0x0B;
pub const CTL_MIC_OPEN_ERROR: u8 = 0x0C;

/// Stream ID assigned to audio streams initiated by host `MIC_OPEN`.
pub const STREAM_ID_HOST: u8 = 0x00;

/// Wildcard stream ID matching any active v1.0 stream.
pub const STREAM_ID_ANY: u8 = 0xFF;

pub const DEFAULT_V04_FRAME_SIZE: usize = 134;
pub const DEFAULT_V04_BYTES_PER_CHAR: usize = 20;
const DEFAULT_V10_FRAME_SIZE: usize = 20;
const MAX_STEP_INDEX: u8 = 88;

/// Wire version reported in `GET_CAPS` / `CAPS_RESP` (big-endian `u16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtvvVersion {
    pub major: u8,
    pub minor: u8,
}

impl AtvvVersion {
    pub const V0_4E: Self = Self { major: 0, minor: 4 };
    pub const V1_0: Self = Self { major: 1, minor: 0 };

    pub const fn from_be_bytes(bytes: [u8; 2]) -> Self {
        Self {
            major: bytes[0],
            minor: bytes[1],
        }
    }

    pub const fn to_u16(self) -> u16 {
        u16::from_be_bytes([self.major, self.minor])
    }

    pub const fn is_v1(self) -> bool {
        self.major >= 1
    }

    /// Spec §3: host v1.0 supports remote versions up to `1.127` and rejects `>= 2.0`.
    pub const fn is_supported(self) -> bool {
        self.major == 0 || (self.major == 1 && self.minor <= 127)
    }
}

impl fmt::Display for AtvvVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Bitmask of codecs supported by an ATVV remote (`CAPS_RESP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtvvCodecMask(pub u16);

impl AtvvCodecMask {
    pub const ADPCM_8K: u16 = 0x0001;
    pub const ADPCM_16K: u16 = 0x0002;

    pub const fn supports_8k(self) -> bool {
        (self.0 & Self::ADPCM_8K) != 0
    }

    pub const fn supports_16k(self) -> bool {
        (self.0 & Self::ADPCM_16K) != 0
    }

    /// Select the best supported codec matching `preferred_sample_rate`.
    pub const fn select_preferred(self, preferred_sample_rate: u32) -> AtvvCodec {
        if preferred_sample_rate == 8_000 && self.supports_8k() {
            return AtvvCodec::Adpcm8k;
        }
        if self.supports_16k() {
            return AtvvCodec::Adpcm16k;
        }
        if self.supports_8k() {
            return AtvvCodec::Adpcm8k;
        }
        if preferred_sample_rate == 8_000 {
            AtvvCodec::Adpcm8k
        } else {
            AtvvCodec::Adpcm16k
        }
    }
}

/// Active ATVV IMA-ADPCM stream codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtvvCodec {
    Adpcm8k,
    Adpcm16k,
}

impl AtvvCodec {
    pub const fn from_wire(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::Adpcm8k),
            0x02 => Some(Self::Adpcm16k),
            _ => None,
        }
    }

    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Adpcm8k => 0x01,
            Self::Adpcm16k => 0x02,
        }
    }

    pub const fn sample_rate(self) -> u32 {
        match self {
            Self::Adpcm8k => 8_000,
            Self::Adpcm16k => 16_000,
        }
    }

    pub const fn from_sample_rate(rate: u32) -> Self {
        if rate == 8_000 {
            Self::Adpcm8k
        } else {
            Self::Adpcm16k
        }
    }
}

/// `MIC_OPEN` audio consumption mode (v1.0 §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicOpenMode {
    Playback,
    Capture,
}

impl MicOpenMode {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Playback => 0x00,
            Self::Capture => 0x01,
        }
    }
}

/// Parsed `CAPS_RESP` payload for either v0.4e or v1.0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtvvCapabilities {
    pub version: AtvvVersion,
    pub codecs: AtvvCodecMask,
    pub interaction_model: InteractionModel,
    pub audio_frame_size: usize,
    pub bytes_per_char: usize,
    pub request_dle: bool,
    pub firmware_data: Vec<u8>,
}

/// Reason why a remote started streaming audio (v1.0 §4.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioStartReason {
    MicOpen,
    PressToTalk,
    HoldToTalk,
    Unknown(u8),
}

impl AudioStartReason {
    pub const fn from_wire(byte: u8) -> Self {
        match byte {
            0x00 => Self::MicOpen,
            0x01 => Self::PressToTalk,
            0x03 => Self::HoldToTalk,
            other => Self::Unknown(other),
        }
    }
}

/// Error code carried by `MIC_OPEN_ERROR` (spec §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicOpenErrorCode {
    Reserved,
    RemoteInactive,
    NotificationsDisabled,
    OngoingButtonInteraction,
    InternalError,
    Unknown(u16),
}

impl MicOpenErrorCode {
    pub const fn from_wire(code: u16) -> Self {
        match code {
            0x0F01 => Self::Reserved,
            0x0F02 => Self::RemoteInactive,
            0x0F03 => Self::NotificationsDisabled,
            0x0F80 => Self::OngoingButtonInteraction,
            0x0FFF => Self::InternalError,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for MicOpenErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reserved => f.write_str("reserved (0x0f01)"),
            Self::RemoteInactive => f.write_str("remote inactive (0x0f02)"),
            Self::NotificationsDisabled => f.write_str("audio notifications disabled (0x0f03)"),
            Self::OngoingButtonInteraction => {
                f.write_str("ongoing hold_to_talk/press_to_talk interaction (0x0f80)")
            }
            Self::InternalError => f.write_str("remote internal error (0x0fff)"),
            Self::Unknown(code) => write!(f, "unknown error (0x{code:04x})"),
        }
    }
}

/// Normalized control event decoded from `ATVV_CHAR_CTL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtvvCtlEvent {
    CapsResp(AtvvCapabilities),
    StartSearch,
    AudioStart {
        reason: AudioStartReason,
        codec: Option<AtvvCodec>,
        stream_id: u8,
    },
    AudioStop {
        reason: CaptureStopReason,
    },
    AudioSync {
        codec: AtvvCodec,
        frame_no: u16,
        predictor: i16,
        step_index: u8,
    },
    MicOpenError(MicOpenErrorCode),
    Unknown {
        cmd: u8,
        raw: Vec<u8>,
    },
}

/// Wire-level dialect adapter isolating v0.4e vs v1.0 encoding and framing differences.
pub trait AtvvDialect: fmt::Debug + Send + Sync {
    /// Human-readable dialect name (`"v0.4e"`, `"v1.0"`).
    fn name(&self) -> &'static str;

    /// Audio framing strategy used on `ATVV_CHAR_AUDIO`.
    fn audio_framing(&self) -> AudioFraming;

    /// Decode an `AUDIO_START` CTL notification.
    fn parse_audio_start(&self, pkt: &[u8]) -> AtvvCtlEvent;

    /// Decode an `AUDIO_STOP` CTL notification.
    fn parse_audio_stop(&self, pkt: &[u8]) -> AtvvCtlEvent;

    /// Encode a `MIC_OPEN` TX command.
    fn encode_mic_open(&self, mode: MicOpenMode, codec: AtvvCodec) -> Vec<u8>;

    /// Encode a `MIC_CLOSE` TX command.
    fn encode_mic_close(&self, stream_id: u8) -> Vec<u8>;

    /// Encode a keepalive TX command (`MIC_EXTEND` in v1.0; `MIC_OPEN` fallback in v0.4e).
    fn encode_mic_extend(&self, stream_id: u8, codec: AtvvCodec) -> Vec<u8>;
}

/// ATVV v0.4e (`0x0004`) wire dialect.
#[derive(Debug, Default)]
pub struct AtvvV04Dialect;

impl AtvvDialect for AtvvV04Dialect {
    fn name(&self) -> &'static str {
        "v0.4e"
    }

    fn audio_framing(&self) -> AudioFraming {
        AudioFraming::AtvvV04SixByteHeader
    }

    fn parse_audio_start(&self, _pkt: &[u8]) -> AtvvCtlEvent {
        AtvvCtlEvent::AudioStart {
            reason: AudioStartReason::MicOpen,
            codec: None,
            stream_id: STREAM_ID_HOST,
        }
    }

    fn parse_audio_stop(&self, _pkt: &[u8]) -> AtvvCtlEvent {
        AtvvCtlEvent::AudioStop {
            reason: CaptureStopReason::RemoteStop,
        }
    }

    fn encode_mic_open(&self, _mode: MicOpenMode, codec: AtvvCodec) -> Vec<u8> {
        vec![CMD_MIC_OPEN, 0x00, codec.to_wire()]
    }

    fn encode_mic_close(&self, _stream_id: u8) -> Vec<u8> {
        vec![CMD_MIC_CLOSE]
    }

    fn encode_mic_extend(&self, _stream_id: u8, codec: AtvvCodec) -> Vec<u8> {
        // v0.4e has no MIC_EXTEND opcode; re-issuing MIC_OPEN resets remote timeout.
        vec![CMD_MIC_OPEN, 0x00, codec.to_wire()]
    }
}

/// ATVV v1.0 (`0x0100`) wire dialect.
#[derive(Debug, Default)]
pub struct AtvvV10Dialect;

impl AtvvDialect for AtvvV10Dialect {
    fn name(&self) -> &'static str {
        "v1.0"
    }

    fn audio_framing(&self) -> AudioFraming {
        AudioFraming::HeaderlessAdpcmContinuous
    }

    fn parse_audio_start(&self, pkt: &[u8]) -> AtvvCtlEvent {
        if pkt.len() >= 4 {
            AtvvCtlEvent::AudioStart {
                reason: AudioStartReason::from_wire(pkt[1]),
                codec: AtvvCodec::from_wire(pkt[2]),
                stream_id: pkt[3],
            }
        } else {
            AtvvCtlEvent::AudioStart {
                reason: AudioStartReason::MicOpen,
                codec: None,
                stream_id: STREAM_ID_HOST,
            }
        }
    }

    fn parse_audio_stop(&self, pkt: &[u8]) -> AtvvCtlEvent {
        let reason = if pkt.len() >= 2 {
            stop_reason_from_wire(pkt[1])
        } else {
            CaptureStopReason::RemoteStop
        };
        AtvvCtlEvent::AudioStop { reason }
    }

    fn encode_mic_open(&self, mode: MicOpenMode, _codec: AtvvCodec) -> Vec<u8> {
        vec![CMD_MIC_OPEN, mode.to_wire()]
    }

    fn encode_mic_close(&self, stream_id: u8) -> Vec<u8> {
        vec![CMD_MIC_CLOSE, stream_id]
    }

    fn encode_mic_extend(&self, stream_id: u8, _codec: AtvvCodec) -> Vec<u8> {
        vec![CMD_MIC_EXTEND, stream_id]
    }
}

/// Dialect factory selecting the wire adapter for a negotiated [`AtvvVersion`].
pub fn dialect_for_version(version: AtvvVersion) -> Box<dyn AtvvDialect> {
    if version.is_v1() {
        Box::new(AtvvV10Dialect)
    } else {
        Box::new(AtvvV04Dialect)
    }
}

/// Encode the spec-compliant 6-byte `GET_CAPS` command (`[0x0A, ver_hi, ver_lo, 0x00, 0x03, models]`).
pub fn encode_get_caps(max_version: AtvvVersion, supported_models: InteractionModel) -> Vec<u8> {
    vec![
        CMD_GET_CAPS,
        max_version.major,
        max_version.minor,
        0x00,
        0x03,
        interaction_model_to_wire(supported_models),
    ]
}

/// Decode one raw `ATVV_CHAR_CTL` packet using `dialect` (`CAPS_RESP` is self-describing).
///
/// # Errors
/// Returns [`CoreError::MalformedAudioPacket`] if the packet is empty or truncated.
pub fn parse_ctl_packet(dialect: &dyn AtvvDialect, pkt: &[u8]) -> Result<AtvvCtlEvent, CoreError> {
    let Some(&cmd) = pkt.first() else {
        return Err(CoreError::MalformedAudioPacket("empty ATVV CTL packet"));
    };

    match cmd {
        CTL_CAPS_RESP => parse_caps_resp(pkt).map(AtvvCtlEvent::CapsResp),
        CTL_START_SEARCH => Ok(AtvvCtlEvent::StartSearch),
        CTL_AUDIO_START => Ok(dialect.parse_audio_start(pkt)),
        CTL_AUDIO_STOP => Ok(dialect.parse_audio_stop(pkt)),
        CTL_AUDIO_SYNC => parse_audio_sync(pkt),
        CTL_MIC_OPEN_ERROR => Ok(parse_mic_open_error(pkt)),
        other => Ok(AtvvCtlEvent::Unknown {
            cmd: other,
            raw: pkt.to_vec(),
        }),
    }
}

const fn interaction_model_from_wire(byte: u8) -> Option<InteractionModel> {
    match byte {
        0x00 => Some(InteractionModel::OnRequest),
        0x01 => Some(InteractionModel::PressToTalk),
        0x03 => Some(InteractionModel::HoldToTalk),
        _ => None,
    }
}

const fn interaction_model_to_wire(model: InteractionModel) -> u8 {
    match model {
        InteractionModel::OnRequest => 0x00,
        InteractionModel::PressToTalk => 0x01,
        InteractionModel::HoldToTalk => 0x03,
    }
}

const fn stop_reason_from_wire(byte: u8) -> CaptureStopReason {
    match byte {
        0x00 => CaptureStopReason::HostClose,
        0x02 => CaptureStopReason::HoldToTalkRelease,
        0x04 => CaptureStopReason::UpcomingStream,
        0x08 => CaptureStopReason::TransferTimeout,
        0x10 => CaptureStopReason::NotificationsDisabled,
        0x80 => CaptureStopReason::RemoteStop,
        other => CaptureStopReason::Unknown(other),
    }
}

fn parse_caps_resp(pkt: &[u8]) -> Result<AtvvCapabilities, CoreError> {
    if pkt.len() < 5 {
        return Err(CoreError::MalformedAudioPacket(
            "ATVV CAPS_RESP shorter than 5 bytes",
        ));
    }

    let version = AtvvVersion::from_be_bytes([pkt[1], pkt[2]]);
    if version.is_v1() {
        let codecs = AtvvCodecMask(u16::from(pkt[3]));
        let interaction_model =
            interaction_model_from_wire(pkt[4]).unwrap_or(InteractionModel::OnRequest);
        let raw_frame_size = if pkt.len() >= 7 {
            usize::from(u16::from_be_bytes([pkt[5], pkt[6]]))
        } else {
            0
        };
        let audio_frame_size = if raw_frame_size > 0 {
            raw_frame_size
        } else {
            DEFAULT_V10_FRAME_SIZE
        };
        let request_dle = pkt.get(7).is_some_and(|&extra| (extra & 0x01) != 0);
        let firmware_data = pkt.get(9..).unwrap_or_default().to_vec();
        Ok(AtvvCapabilities {
            version,
            codecs,
            interaction_model,
            audio_frame_size,
            bytes_per_char: 0,
            request_dle,
            firmware_data,
        })
    } else {
        let codecs = AtvvCodecMask(u16::from_be_bytes([pkt[3], pkt[4]]));
        let raw_frame_size = if pkt.len() >= 7 {
            usize::from(u16::from_be_bytes([pkt[5], pkt[6]]))
        } else {
            0
        };
        let audio_frame_size = if raw_frame_size > 6 {
            raw_frame_size
        } else {
            DEFAULT_V04_FRAME_SIZE
        };
        let bytes_per_char = if pkt.len() >= 9 {
            usize::from(u16::from_be_bytes([pkt[7], pkt[8]]))
        } else {
            DEFAULT_V04_BYTES_PER_CHAR
        };
        Ok(AtvvCapabilities {
            version,
            codecs,
            interaction_model: InteractionModel::OnRequest,
            audio_frame_size,
            bytes_per_char,
            request_dle: false,
            firmware_data: Vec::new(),
        })
    }
}

fn parse_audio_sync(pkt: &[u8]) -> Result<AtvvCtlEvent, CoreError> {
    if pkt.len() < 7 {
        return Err(CoreError::MalformedAudioPacket(
            "ATVV AUDIO_SYNC shorter than 7 bytes",
        ));
    }
    let Some(codec) = AtvvCodec::from_wire(pkt[1]) else {
        return Err(CoreError::MalformedAudioPacket(
            "ATVV AUDIO_SYNC unknown codec byte",
        ));
    };
    let frame_no = u16::from_be_bytes([pkt[2], pkt[3]]);
    let predictor = i16::from_be_bytes([pkt[4], pkt[5]]);
    let step_index = pkt[6].min(MAX_STEP_INDEX);
    Ok(AtvvCtlEvent::AudioSync {
        codec,
        frame_no,
        predictor,
        step_index,
    })
}

fn parse_mic_open_error(pkt: &[u8]) -> AtvvCtlEvent {
    let code = if pkt.len() >= 3 {
        MicOpenErrorCode::from_wire(u16::from_be_bytes([pkt[1], pkt[2]]))
    } else {
        MicOpenErrorCode::Unknown(0)
    };
    AtvvCtlEvent::MicOpenError(code)
}
