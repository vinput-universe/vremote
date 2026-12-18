//! Protocol-agnostic voice capture abstraction (`VoiceProtocol`) and factory.
//!
//! Each remote voice protocol family (Google ATVV, future HID report, PipeWire capture,
//! Apple Siri) implements [`VoiceProtocol`] as a pure, hardware-free state machine in
//! `vremote-core`. Concrete transport I/O (BlueZ GATT, `hidraw`, PipeWire) lives in
//! `vremote-daemon` and drives `Box<dyn VoiceProtocol>` through a shared session runner.

pub mod atvv;

use std::fmt;
use std::time::Duration;

use crate::CoreError;
use crate::profile::{AudioConfig, CodecConfig, InteractionModelConfig, TransportConfig};
use crate::protocol::atvv::AtvvProtocol;

/// Voice protocol family identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolKind {
    Atvv,
    None,
}

/// Canonical voice interaction model reported by a protocol or profile override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionModel {
    /// Remote notifies host on voice press; host controls open/close (supports tap toggle).
    OnRequest,
    /// Remote starts streaming on press and stays open until host closes or timeout.
    PressToTalk,
    /// Remote starts streaming on press and stops immediately on release in firmware.
    HoldToTalk,
}

impl InteractionModel {
    /// Canonical `snake_case` identifier used across D-Bus, CLI, and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnRequest => "on_request",
            Self::PressToTalk => "press_to_talk",
            Self::HoldToTalk => "hold_to_talk",
        }
    }

    /// Whether the host can meaningfully open or toggle capture without holding the Voice button.
    pub const fn supports_toggle_capture(self) -> bool {
        matches!(self, Self::OnRequest | Self::PressToTalk)
    }

    /// Resolve an explicit profile/instance configuration override.
    pub const fn from_config(cfg: InteractionModelConfig) -> Option<Self> {
        match cfg {
            InteractionModelConfig::Auto => None,
            InteractionModelConfig::OnRequest => Some(Self::OnRequest),
            InteractionModelConfig::PressToTalk => Some(Self::PressToTalk),
            InteractionModelConfig::HoldToTalk => Some(Self::HoldToTalk),
        }
    }
}

impl fmt::Display for InteractionModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Wire framing & codec expectation selected by the active protocol/dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFraming {
    /// ATVV v0.4e: 6-byte header (`seq + frame_id + pred + step_index`) with per-frame ADPCM reset.
    AtvvV04SixByteHeader,
    /// ATVV v1.0: headerless continuous IMA-ADPCM stream with `AUDIO_SYNC` resets.
    HeaderlessAdpcmContinuous,
    /// Fixed-size leading header stripped before decoding.
    HeaderStrip { offset: usize },
    /// Raw linear S16LE PCM samples.
    RawPcm,
}

/// Active audio stream parameters negotiated by a [`VoiceProtocol`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamProfile {
    pub framing: AudioFraming,
    pub sample_rate: u32,
    pub frame_size: usize,
}

/// Protocol capabilities reported to the daemon / D-Bus layer after handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolCapabilities {
    pub protocol_version: String,
    pub interaction_model: InteractionModel,
    pub supports_toggle_capture: bool,
    pub stream: AudioStreamProfile,
}

/// Normalized reason why a voice capture stream stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStopReason {
    HostClose,
    HoldToTalkRelease,
    UpcomingStream,
    TransferTimeout,
    NotificationsDisabled,
    RemoteStop,
    Error,
    Unknown(u8),
}

/// Host-initiated microphone control command (from D-Bus or input gesture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMicCommand {
    Open,
    Close,
    ToggleCapture,
}

/// Outbound transport command emitted by a [`VoiceProtocol`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolCommand {
    /// Write raw bytes to the transport's control/TX endpoint.
    SendControl(Vec<u8>),
}

/// Normalized side effect produced by a [`VoiceProtocol`] transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolEvent {
    Command(ProtocolCommand),
    CapabilitiesUpdated(ProtocolCapabilities),
    UnsupportedVersion {
        version: String,
    },
    CaptureStarted {
        stream: AudioStreamProfile,
        stream_id: u8,
    },
    CaptureStopped {
        reason: CaptureStopReason,
    },
    DecoderSync {
        sample_rate: u32,
        frame_no: u16,
        predictor: i16,
        step_index: u8,
    },
    ControlRejected {
        detail: String,
    },
}

/// Pure, transport-agnostic voice signaling protocol state machine.
pub trait VoiceProtocol: Send {
    /// Protocol family identifier.
    fn kind(&self) -> ProtocolKind;

    /// Initial handshake commands to write immediately after transport setup.
    fn initial_commands(&mut self) -> Vec<ProtocolCommand>;

    /// Process one control-plane packet received from the remote.
    ///
    /// # Errors
    /// Returns [`CoreError::MalformedAudioPacket`] if the packet is truncated or invalid.
    fn on_control_packet(&mut self, packet: &[u8]) -> Result<Vec<ProtocolEvent>, CoreError>;

    /// Process a host-initiated microphone command (D-Bus `SetMicActive` or button gesture).
    ///
    /// # Errors
    /// Returns [`CoreError::VoiceControlRejected`] when the device's interaction model
    /// cannot satisfy the requested command (e.g. opening mic on a `hold_to_talk` remote).
    fn on_host_command(&mut self, command: HostMicCommand)
    -> Result<Vec<ProtocolEvent>, CoreError>;

    /// Called when audio payload arrives while the session is not yet marked active.
    fn on_audio_while_inactive(&mut self) -> Vec<ProtocolEvent> {
        Vec::new()
    }

    /// Called when virtual microphone arbitration rejects a `CaptureStarted` event.
    fn on_virtual_mic_busy(&mut self) -> Vec<ProtocolCommand> {
        Vec::new()
    }

    /// Periodic keepalive hook invoked while [`Self::is_capturing`] is `true`.
    fn on_keepalive_tick(&mut self) -> Option<ProtocolCommand> {
        None
    }

    /// Desired keepalive interval while capturing, or `None` if no keepalive is needed.
    fn keepalive_interval(&self) -> Option<Duration> {
        None
    }

    /// Whether a capture stream is currently active.
    fn is_capturing(&self) -> bool;

    /// Current audio stream framing, sample rate, and frame size.
    fn audio_profile(&self) -> AudioStreamProfile;
}

/// No-op protocol for microphone-less remotes (`transport = { kind = "none" }`).
#[derive(Debug, Default)]
pub struct NoopVoiceProtocol;

impl VoiceProtocol for NoopVoiceProtocol {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::None
    }

    fn initial_commands(&mut self) -> Vec<ProtocolCommand> {
        Vec::new()
    }

    fn on_control_packet(&mut self, _packet: &[u8]) -> Result<Vec<ProtocolEvent>, CoreError> {
        Ok(Vec::new())
    }

    fn on_host_command(
        &mut self,
        _command: HostMicCommand,
    ) -> Result<Vec<ProtocolEvent>, CoreError> {
        Err(CoreError::VoiceControlRejected(
            "remote has no microphone transport".into(),
        ))
    }

    fn is_capturing(&self) -> bool {
        false
    }

    fn audio_profile(&self) -> AudioStreamProfile {
        AudioStreamProfile {
            framing: AudioFraming::RawPcm,
            sample_rate: 16_000,
            frame_size: 0,
        }
    }
}

/// Factory that instantiates the [`VoiceProtocol`] implementation matching `audio.transport`.
///
/// # Errors
/// Returns [`CoreError::UnsupportedProtocol`] for transport kinds not yet implemented.
pub fn create_voice_protocol(
    audio: &AudioConfig,
    interaction_override: Option<InteractionModelConfig>,
) -> Result<Box<dyn VoiceProtocol>, CoreError> {
    let effective_override = interaction_override.unwrap_or(audio.interaction_model);
    let preferred_rate = match audio.codec {
        CodecConfig::ImaAdpcm {
            preferred_sample_rate,
        } => preferred_sample_rate,
        CodecConfig::Opus { sample_rate } | CodecConfig::PcmS16le { sample_rate } => sample_rate,
        CodecConfig::Msbc => 16_000,
    };

    match &audio.transport {
        TransportConfig::Atvv { .. } => Ok(Box::new(AtvvProtocol::new(
            preferred_rate,
            effective_override,
        ))),
        TransportConfig::None => Ok(Box::new(NoopVoiceProtocol)),
        TransportConfig::HidrawReport { .. } => {
            Err(CoreError::UnsupportedProtocol("hidraw_report"))
        }
        TransportConfig::PipewireCapture => Err(CoreError::UnsupportedProtocol("pipewire_capture")),
        TransportConfig::AppleSiri => Err(CoreError::UnsupportedProtocol("apple_siri")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::DeframerConfig;

    #[test]
    fn factory_creates_atvv_and_noop_and_rejects_unimplemented() -> Result<(), CoreError> {
        let atvv_cfg = AudioConfig {
            transport: TransportConfig::Atvv {
                tx_uuid: "ab5e0002-5a21-4f05-bc7d-af01f617b664".into(),
                rx_uuid: "ab5e0003-5a21-4f05-bc7d-af01f617b664".into(),
                ctl_uuid: "ab5e0004-5a21-4f05-bc7d-af01f617b664".into(),
            },
            deframer: DeframerConfig::Passthrough,
            codec: CodecConfig::ImaAdpcm {
                preferred_sample_rate: 16_000,
            },
            interaction_model: InteractionModelConfig::Auto,
            default_gain_db: 0.0,
        };
        let proto = create_voice_protocol(&atvv_cfg, None)?;
        assert_eq!(proto.kind(), ProtocolKind::Atvv);

        let none_cfg = AudioConfig {
            transport: TransportConfig::None,
            ..atvv_cfg.clone()
        };
        let mut none_proto = create_voice_protocol(&none_cfg, None)?;
        assert_eq!(none_proto.kind(), ProtocolKind::None);
        assert!(matches!(
            none_proto.on_host_command(HostMicCommand::Open),
            Err(CoreError::VoiceControlRejected(_))
        ));

        let hid_cfg = AudioConfig {
            transport: TransportConfig::HidrawReport {
                report_id: 1,
                start_cmd: Vec::new(),
                stop_cmd: Vec::new(),
            },
            ..atvv_cfg
        };
        assert!(matches!(
            create_voice_protocol(&hid_cfg, None),
            Err(CoreError::UnsupportedProtocol("hidraw_report"))
        ));
        Ok(())
    }
}
