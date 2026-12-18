//! Google Android TV Voice over BLE (ATVV v0.4e & v1.0) [`VoiceProtocol`] implementation.

pub mod dialect;

use std::time::Duration;

use crate::CoreError;
use crate::profile::InteractionModelConfig;
use crate::protocol::atvv::dialect::{
    AtvvCapabilities, AtvvCodec, AtvvCodecMask, AtvvCtlEvent, AtvvDialect, AtvvVersion,
    AudioStartReason, DEFAULT_V04_BYTES_PER_CHAR, DEFAULT_V04_FRAME_SIZE, MicOpenErrorCode,
    MicOpenMode, STREAM_ID_HOST, dialect_for_version, encode_get_caps, parse_ctl_packet,
};
use crate::protocol::{
    AudioStreamProfile, CaptureStopReason, HostMicCommand, InteractionModel, ProtocolCapabilities,
    ProtocolCommand, ProtocolEvent, ProtocolKind, VoiceProtocol,
};

/// ATVV spec §4.5 recommends refreshing the 15–60s Audio Transfer Timeout every 5–10s.
const ATVV_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(8);

/// Origin of the currently active ATVV audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOrigin {
    HostMicOpen,
    RemotePressToTalk,
    RemoteHoldToTalk,
}

/// Lifecycle phase of an ATVV remote session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtvvSessionPhase {
    Ready,
    Opening,
    Streaming { stream_id: u8, origin: StreamOrigin },
}

/// Unified ATVV v0.4e / v1.0 session state machine implementing [`VoiceProtocol`].
#[derive(Debug)]
pub struct AtvvProtocol {
    preferred_sample_rate: u32,
    interaction_override: InteractionModelConfig,
    version: AtvvVersion,
    dialect: Box<dyn AtvvDialect>,
    caps_negotiated: bool,
    codecs: AtvvCodecMask,
    negotiated_model: InteractionModel,
    active_codec: AtvvCodec,
    audio_frame_size: usize,
    bytes_per_char: usize,
    phase: AtvvSessionPhase,
}

impl AtvvProtocol {
    /// Create a fresh ATVV protocol instance prior to `GET_CAPS` / `CAPS_RESP` negotiation.
    pub fn new(preferred_sample_rate: u32, interaction_override: InteractionModelConfig) -> Self {
        let version = AtvvVersion::V0_4E;
        Self {
            preferred_sample_rate,
            interaction_override,
            version,
            dialect: dialect_for_version(version),
            caps_negotiated: false,
            codecs: AtvvCodecMask(AtvvCodecMask::ADPCM_8K | AtvvCodecMask::ADPCM_16K),
            // Spec §4.5: remotes default to On-request until GET_CAPS/CAPS_RESP completes.
            negotiated_model: InteractionModel::OnRequest,
            active_codec: AtvvCodec::from_sample_rate(preferred_sample_rate),
            audio_frame_size: DEFAULT_V04_FRAME_SIZE,
            bytes_per_char: DEFAULT_V04_BYTES_PER_CHAR,
            phase: AtvvSessionPhase::Ready,
        }
    }

    pub const fn version(&self) -> AtvvVersion {
        self.version
    }

    pub const fn caps_negotiated(&self) -> bool {
        self.caps_negotiated
    }

    pub const fn negotiated_interaction_model(&self) -> InteractionModel {
        self.negotiated_model
    }

    pub const fn effective_interaction_model(&self) -> InteractionModel {
        match InteractionModel::from_config(self.interaction_override) {
            Some(explicit) => explicit,
            None => self.negotiated_model,
        }
    }

    pub const fn bytes_per_char(&self) -> usize {
        self.bytes_per_char
    }

    fn handle_event(&mut self, event: AtvvCtlEvent) -> Vec<ProtocolEvent> {
        match event {
            AtvvCtlEvent::CapsResp(caps) => self.handle_caps_resp(&caps),
            AtvvCtlEvent::StartSearch => self.handle_start_search(),
            AtvvCtlEvent::AudioStart {
                reason,
                codec,
                stream_id,
            } => self.handle_audio_start(reason, codec, stream_id),
            AtvvCtlEvent::AudioStop { reason } => self.handle_audio_stop(reason),
            AtvvCtlEvent::AudioSync {
                codec,
                frame_no,
                predictor,
                step_index,
            } => self.handle_audio_sync(codec, frame_no, predictor, step_index),
            AtvvCtlEvent::MicOpenError(code) => self.handle_mic_open_error(code),
            AtvvCtlEvent::Unknown { .. } => Vec::new(),
        }
    }

    fn handle_caps_resp(&mut self, caps: &AtvvCapabilities) -> Vec<ProtocolEvent> {
        if !caps.version.is_supported() {
            return vec![ProtocolEvent::UnsupportedVersion {
                version: caps.version.to_string(),
            }];
        }

        self.version = caps.version;
        self.dialect = dialect_for_version(caps.version);
        self.caps_negotiated = true;
        self.codecs = caps.codecs;
        self.negotiated_model = caps.interaction_model;
        self.active_codec = caps.codecs.select_preferred(self.preferred_sample_rate);
        self.audio_frame_size = caps.audio_frame_size;
        self.bytes_per_char = caps.bytes_per_char;

        let effective = self.effective_interaction_model();
        vec![ProtocolEvent::CapabilitiesUpdated(ProtocolCapabilities {
            protocol_version: self.version.to_string(),
            interaction_model: effective,
            supports_toggle_capture: effective.supports_toggle_capture(),
            stream: self.audio_profile(),
        })]
    }

    fn handle_start_search(&mut self) -> Vec<ProtocolEvent> {
        match self.phase {
            AtvvSessionPhase::Streaming { stream_id, .. } => {
                if self.effective_interaction_model().supports_toggle_capture() {
                    self.phase = AtvvSessionPhase::Ready;
                    let tx = self.dialect.encode_mic_close(stream_id);
                    vec![
                        ProtocolEvent::Command(ProtocolCommand::SendControl(tx)),
                        ProtocolEvent::CaptureStopped {
                            reason: CaptureStopReason::HostClose,
                        },
                    ]
                } else {
                    Vec::new()
                }
            }
            AtvvSessionPhase::Opening => {
                self.phase = AtvvSessionPhase::Ready;
                let tx = self.dialect.encode_mic_close(STREAM_ID_HOST);
                vec![ProtocolEvent::Command(ProtocolCommand::SendControl(tx))]
            }
            AtvvSessionPhase::Ready => {
                self.phase = AtvvSessionPhase::Opening;
                let tx = self
                    .dialect
                    .encode_mic_open(MicOpenMode::Playback, self.active_codec);
                vec![ProtocolEvent::Command(ProtocolCommand::SendControl(tx))]
            }
        }
    }

    fn handle_audio_start(
        &mut self,
        reason: AudioStartReason,
        codec: Option<AtvvCodec>,
        stream_id: u8,
    ) -> Vec<ProtocolEvent> {
        if let Some(c) = codec {
            self.active_codec = c;
        }
        let origin = match reason {
            AudioStartReason::PressToTalk => StreamOrigin::RemotePressToTalk,
            AudioStartReason::HoldToTalk => StreamOrigin::RemoteHoldToTalk,
            AudioStartReason::MicOpen | AudioStartReason::Unknown(_) => StreamOrigin::HostMicOpen,
        };

        let mut events = Vec::new();
        if matches!(self.phase, AtvvSessionPhase::Streaming { .. }) {
            events.push(ProtocolEvent::CaptureStopped {
                reason: CaptureStopReason::UpcomingStream,
            });
        }
        self.phase = AtvvSessionPhase::Streaming { stream_id, origin };
        events.push(ProtocolEvent::CaptureStarted {
            stream: self.audio_profile(),
            stream_id,
        });
        events
    }

    fn handle_audio_stop(&mut self, reason: CaptureStopReason) -> Vec<ProtocolEvent> {
        match self.phase {
            AtvvSessionPhase::Streaming { .. } => {
                self.phase = AtvvSessionPhase::Ready;
                vec![ProtocolEvent::CaptureStopped { reason }]
            }
            AtvvSessionPhase::Opening => {
                self.phase = AtvvSessionPhase::Ready;
                Vec::new()
            }
            AtvvSessionPhase::Ready => Vec::new(),
        }
    }

    fn handle_audio_sync(
        &mut self,
        codec: AtvvCodec,
        frame_no: u16,
        predictor: i16,
        step_index: u8,
    ) -> Vec<ProtocolEvent> {
        self.active_codec = codec;
        if self.is_capturing() {
            vec![ProtocolEvent::DecoderSync {
                sample_rate: codec.sample_rate(),
                frame_no,
                predictor,
                step_index,
            }]
        } else {
            Vec::new()
        }
    }

    fn handle_mic_open_error(&mut self, code: MicOpenErrorCode) -> Vec<ProtocolEvent> {
        let mut events = vec![ProtocolEvent::ControlRejected {
            detail: code.to_string(),
        }];
        match self.phase {
            // Spec §4.7.5: 0x0F80 means active hold_to_talk/press_to_talk must not be interrupted.
            AtvvSessionPhase::Streaming {
                origin: StreamOrigin::RemoteHoldToTalk | StreamOrigin::RemotePressToTalk,
                ..
            } if code == MicOpenErrorCode::OngoingButtonInteraction => {}
            AtvvSessionPhase::Opening => {
                self.phase = AtvvSessionPhase::Ready;
            }
            AtvvSessionPhase::Streaming {
                origin: StreamOrigin::HostMicOpen,
                ..
            } => {
                self.phase = AtvvSessionPhase::Ready;
                events.push(ProtocolEvent::CaptureStopped {
                    reason: CaptureStopReason::Error,
                });
            }
            AtvvSessionPhase::Ready | AtvvSessionPhase::Streaming { .. } => {}
        }
        events
    }

    fn request_open(&mut self) -> Result<Vec<ProtocolEvent>, CoreError> {
        let model = self.effective_interaction_model();
        if !model.supports_toggle_capture() {
            return Err(CoreError::VoiceControlRejected(format!(
                "remote interaction model '{model}' does not support host-initiated mic open"
            )));
        }
        match self.phase {
            AtvvSessionPhase::Ready => {
                self.phase = AtvvSessionPhase::Opening;
                let tx = self
                    .dialect
                    .encode_mic_open(MicOpenMode::Playback, self.active_codec);
                Ok(vec![ProtocolEvent::Command(ProtocolCommand::SendControl(
                    tx,
                ))])
            }
            AtvvSessionPhase::Opening | AtvvSessionPhase::Streaming { .. } => Ok(Vec::new()),
        }
    }

    fn request_close(&mut self) -> Vec<ProtocolEvent> {
        match self.phase {
            AtvvSessionPhase::Streaming { stream_id, .. } => {
                self.phase = AtvvSessionPhase::Ready;
                let tx = self.dialect.encode_mic_close(stream_id);
                vec![
                    ProtocolEvent::Command(ProtocolCommand::SendControl(tx)),
                    ProtocolEvent::CaptureStopped {
                        reason: CaptureStopReason::HostClose,
                    },
                ]
            }
            AtvvSessionPhase::Opening => {
                self.phase = AtvvSessionPhase::Ready;
                let tx = self.dialect.encode_mic_close(STREAM_ID_HOST);
                vec![ProtocolEvent::Command(ProtocolCommand::SendControl(tx))]
            }
            AtvvSessionPhase::Ready => Vec::new(),
        }
    }
}

impl VoiceProtocol for AtvvProtocol {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::Atvv
    }

    fn initial_commands(&mut self) -> Vec<ProtocolCommand> {
        let supported_models = match self.interaction_override {
            InteractionModelConfig::Auto | InteractionModelConfig::HoldToTalk => {
                InteractionModel::HoldToTalk
            }
            InteractionModelConfig::PressToTalk => InteractionModel::PressToTalk,
            InteractionModelConfig::OnRequest => InteractionModel::OnRequest,
        };
        vec![ProtocolCommand::SendControl(encode_get_caps(
            AtvvVersion::V1_0,
            supported_models,
        ))]
    }

    fn on_control_packet(&mut self, packet: &[u8]) -> Result<Vec<ProtocolEvent>, CoreError> {
        let event = parse_ctl_packet(self.dialect.as_ref(), packet)?;
        Ok(self.handle_event(event))
    }

    fn on_host_command(
        &mut self,
        command: HostMicCommand,
    ) -> Result<Vec<ProtocolEvent>, CoreError> {
        match command {
            HostMicCommand::Open => self.request_open(),
            HostMicCommand::Close => Ok(self.request_close()),
            HostMicCommand::ToggleCapture => {
                let model = self.effective_interaction_model();
                if !model.supports_toggle_capture() {
                    return Err(CoreError::VoiceControlRejected(format!(
                        "remote interaction model '{model}' does not support toggle_capture"
                    )));
                }
                match self.phase {
                    AtvvSessionPhase::Ready => self.request_open(),
                    AtvvSessionPhase::Opening | AtvvSessionPhase::Streaming { .. } => {
                        Ok(self.request_close())
                    }
                }
            }
        }
    }

    fn on_audio_while_inactive(&mut self) -> Vec<ProtocolEvent> {
        if self.phase != AtvvSessionPhase::Opening {
            return Vec::new();
        }
        self.phase = AtvvSessionPhase::Streaming {
            stream_id: STREAM_ID_HOST,
            origin: StreamOrigin::HostMicOpen,
        };
        vec![ProtocolEvent::CaptureStarted {
            stream: self.audio_profile(),
            stream_id: STREAM_ID_HOST,
        }]
    }

    fn on_virtual_mic_busy(&mut self) -> Vec<ProtocolCommand> {
        let AtvvSessionPhase::Streaming { stream_id, .. } = self.phase else {
            return Vec::new();
        };
        self.phase = AtvvSessionPhase::Ready;
        vec![ProtocolCommand::SendControl(
            self.dialect.encode_mic_close(stream_id),
        )]
    }

    fn on_keepalive_tick(&mut self) -> Option<ProtocolCommand> {
        let AtvvSessionPhase::Streaming { stream_id, .. } = self.phase else {
            return None;
        };
        Some(ProtocolCommand::SendControl(
            self.dialect.encode_mic_extend(stream_id, self.active_codec),
        ))
    }

    fn keepalive_interval(&self) -> Option<Duration> {
        Some(ATVV_KEEPALIVE_INTERVAL)
    }

    fn is_capturing(&self) -> bool {
        matches!(self.phase, AtvvSessionPhase::Streaming { .. })
    }

    fn audio_profile(&self) -> AudioStreamProfile {
        AudioStreamProfile {
            framing: self.dialect.audio_framing(),
            sample_rate: self.active_codec.sample_rate(),
            frame_size: self.audio_frame_size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AudioFraming;

    #[test]
    fn get_caps_command_includes_supported_interaction_models_byte() {
        let mut auto_proto = AtvvProtocol::new(16_000, InteractionModelConfig::Auto);
        assert_eq!(
            auto_proto.initial_commands(),
            vec![ProtocolCommand::SendControl(vec![
                0x0A, 0x01, 0x00, 0x00, 0x03, 0x03
            ])]
        );

        let mut ptt_proto = AtvvProtocol::new(16_000, InteractionModelConfig::PressToTalk);
        assert_eq!(
            ptt_proto.initial_commands(),
            vec![ProtocolCommand::SendControl(vec![
                0x0A, 0x01, 0x00, 0x00, 0x03, 0x01
            ])]
        );

        let mut on_req_proto = AtvvProtocol::new(16_000, InteractionModelConfig::OnRequest);
        assert_eq!(
            on_req_proto.initial_commands(),
            vec![ProtocolCommand::SendControl(vec![
                0x0A, 0x01, 0x00, 0x00, 0x03, 0x00
            ])]
        );
    }

    #[test]
    fn replay_v04e_g20s_pro_on_request_toggle_flow() -> Result<(), CoreError> {
        let mut proto: Box<dyn VoiceProtocol> =
            Box::new(AtvvProtocol::new(16_000, InteractionModelConfig::Auto));

        // Real G20S Pro v0.4e CAPS_RESP: ver=0.4, codecs=0x0001 (8k), frame=134, bpc=20.
        let events =
            proto.on_control_packet(&[0x0B, 0x00, 0x04, 0x00, 0x01, 0x00, 0x86, 0x00, 0x14])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CapabilitiesUpdated(ProtocolCapabilities {
                protocol_version: "0.4".into(),
                interaction_model: InteractionModel::OnRequest,
                supports_toggle_capture: true,
                stream: AudioStreamProfile {
                    framing: AudioFraming::AtvvV04SixByteHeader,
                    sample_rate: 8_000,
                    frame_size: 134,
                },
            })]
        );

        // First Voice click -> START_SEARCH -> host sends v0.4e MIC_OPEN(8k).
        let events = proto.on_control_packet(&[0x08])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::Command(ProtocolCommand::SendControl(vec![
                0x0C, 0x00, 0x01
            ]))]
        );
        assert!(!proto.is_capturing());

        // Remote replies AUDIO_START (no payload in v0.4e).
        let events = proto.on_control_packet(&[0x04])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CaptureStarted {
                stream: AudioStreamProfile {
                    framing: AudioFraming::AtvvV04SixByteHeader,
                    sample_rate: 8_000,
                    frame_size: 134,
                },
                stream_id: 0,
            }]
        );
        assert!(proto.is_capturing());

        // Keepalive tick in v0.4e re-sends MIC_OPEN.
        assert_eq!(
            proto.on_keepalive_tick(),
            Some(ProtocolCommand::SendControl(vec![0x0C, 0x00, 0x01]))
        );

        // Second Voice click -> START_SEARCH toggles off via v0.4e MIC_CLOSE (no stream_id).
        let events = proto.on_control_packet(&[0x08])?;
        assert_eq!(
            events,
            vec![
                ProtocolEvent::Command(ProtocolCommand::SendControl(vec![0x0D])),
                ProtocolEvent::CaptureStopped {
                    reason: CaptureStopReason::HostClose,
                },
            ]
        );
        assert!(!proto.is_capturing());

        // Late AUDIO_STOP echo after host already closed is cleanly ignored.
        assert!(proto.on_control_packet(&[0x00])?.is_empty());
        Ok(())
    }

    #[test]
    fn replay_v10_xiaomi_rc001_ms_hold_to_talk_flow() -> Result<(), CoreError> {
        let mut proto: Box<dyn VoiceProtocol> =
            Box::new(AtvvProtocol::new(16_000, InteractionModelConfig::Auto));

        // Real RC001-MS CAPS_RESP: ver=1.0, codec=16k, model=hold_to_talk(3), frame=120.
        let events =
            proto.on_control_packet(&[0x0B, 0x01, 0x00, 0x02, 0x03, 0x00, 0x78, 0x00, 0x00])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CapabilitiesUpdated(ProtocolCapabilities {
                protocol_version: "1.0".into(),
                interaction_model: InteractionModel::HoldToTalk,
                supports_toggle_capture: false,
                stream: AudioStreamProfile {
                    framing: AudioFraming::HeaderlessAdpcmContinuous,
                    sample_rate: 16_000,
                    frame_size: 120,
                },
            })]
        );

        // Host open/toggle must be rejected on hold_to_talk remotes.
        assert!(matches!(
            proto.on_host_command(HostMicCommand::Open),
            Err(CoreError::VoiceControlRejected(_))
        ));
        assert!(matches!(
            proto.on_host_command(HostMicCommand::ToggleCapture),
            Err(CoreError::VoiceControlRejected(_))
        ));

        // User holds Voice -> AUDIO_START reason=hold_to_talk(3), codec=16k(2), stream_id=0x80.
        let events = proto.on_control_packet(&[0x04, 0x03, 0x02, 0x80])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CaptureStarted {
                stream: AudioStreamProfile {
                    framing: AudioFraming::HeaderlessAdpcmContinuous,
                    sample_rate: 16_000,
                    frame_size: 120,
                },
                stream_id: 0x80,
            }]
        );

        // Keepalive uses exact active stream_id (0x80).
        assert_eq!(
            proto.on_keepalive_tick(),
            Some(ProtocolCommand::SendControl(vec![0x0E, 0x80]))
        );

        // Spec §4.7.5: MIC_OPEN_ERROR(0x0F80) must not interrupt active hold_to_talk stream.
        let events = proto.on_control_packet(&[0x0C, 0x0F, 0x80])?;
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], ProtocolEvent::ControlRejected { .. }));
        assert!(proto.is_capturing());

        // User releases Voice -> AUDIO_STOP reason=HoldToTalkRelease(0x02).
        let events = proto.on_control_packet(&[0x00, 0x02])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CaptureStopped {
                reason: CaptureStopReason::HoldToTalkRelease,
            }]
        );
        assert!(!proto.is_capturing());
        assert!(proto.on_keepalive_tick().is_none());
        Ok(())
    }

    #[test]
    fn replay_v10_press_to_talk_with_host_toggle_and_audio_sync() -> Result<(), CoreError> {
        let mut proto: Box<dyn VoiceProtocol> =
            Box::new(AtvvProtocol::new(16_000, InteractionModelConfig::Auto));

        let events =
            proto.on_control_packet(&[0x0B, 0x01, 0x00, 0x03, 0x01, 0x00, 0xA0, 0x01, 0x00])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CapabilitiesUpdated(ProtocolCapabilities {
                protocol_version: "1.0".into(),
                interaction_model: InteractionModel::PressToTalk,
                supports_toggle_capture: true,
                stream: AudioStreamProfile {
                    framing: AudioFraming::HeaderlessAdpcmContinuous,
                    sample_rate: 16_000,
                    frame_size: 160,
                },
            })]
        );

        let events = proto.on_control_packet(&[0x04, 0x01, 0x02, 0x05])?;
        assert!(matches!(
            events.as_slice(),
            [ProtocolEvent::CaptureStarted {
                stream_id: 0x05,
                ..
            }]
        ));

        // Dynamic bandwidth switch to 8kHz via AUDIO_SYNC.
        let pred = (-120_i16).to_be_bytes();
        let events = proto.on_control_packet(&[0x0A, 0x01, 0x00, 42, pred[0], pred[1], 17])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::DecoderSync {
                sample_rate: 8_000,
                frame_no: 42,
                predictor: -120,
                step_index: 17,
            }]
        );
        assert_eq!(proto.audio_profile().sample_rate, 8_000);

        // Host toggles capture off -> MIC_CLOSE(0x05).
        let events = proto.on_host_command(HostMicCommand::ToggleCapture)?;
        assert_eq!(
            events,
            vec![
                ProtocolEvent::Command(ProtocolCommand::SendControl(vec![0x0D, 0x05])),
                ProtocolEvent::CaptureStopped {
                    reason: CaptureStopReason::HostClose,
                },
            ]
        );

        // Host toggles capture back on -> v1.0 MIC_OPEN(0x00).
        let events = proto.on_host_command(HostMicCommand::ToggleCapture)?;
        assert_eq!(
            events,
            vec![ProtocolEvent::Command(ProtocolCommand::SendControl(vec![
                0x0C, 0x00
            ]))]
        );

        // Remote rejects with RemoteInactive (0x0F02) -> returns to Ready.
        let events = proto.on_control_packet(&[0x0C, 0x0F, 0x02])?;
        assert!(matches!(
            events.as_slice(),
            [ProtocolEvent::ControlRejected { .. }]
        ));
        assert!(!proto.is_capturing());
        Ok(())
    }

    #[test]
    fn quirk_override_enforces_hold_to_talk_over_reported_press_to_talk() -> Result<(), CoreError> {
        let mut proto = AtvvProtocol::new(16_000, InteractionModelConfig::HoldToTalk);
        let events =
            proto.on_control_packet(&[0x0B, 0x01, 0x00, 0x02, 0x01, 0x00, 0x78, 0x00, 0x00])?;
        assert_eq!(
            proto.negotiated_interaction_model(),
            InteractionModel::PressToTalk
        );
        assert_eq!(
            proto.effective_interaction_model(),
            InteractionModel::HoldToTalk
        );
        assert!(matches!(
            events.as_slice(),
            [ProtocolEvent::CapabilitiesUpdated(ProtocolCapabilities {
                interaction_model: InteractionModel::HoldToTalk,
                supports_toggle_capture: false,
                ..
            })]
        ));
        assert!(proto.on_host_command(HostMicCommand::Open).is_err());
        Ok(())
    }

    #[test]
    fn rejects_major_v2_and_handles_timeout_and_mic_busy() -> Result<(), CoreError> {
        let mut proto = AtvvProtocol::new(16_000, InteractionModelConfig::Auto);
        let events = proto.on_control_packet(&[0x0B, 0x02, 0x00, 0x02, 0x03, 0x00, 0x78])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::UnsupportedVersion {
                version: "2.0".into(),
            }]
        );
        assert!(!proto.caps_negotiated());

        let _ = proto.on_control_packet(&[0x0B, 0x01, 0x00, 0x02, 0x03, 0x00, 0x78])?;
        let _ = proto.on_control_packet(&[0x04, 0x03, 0x02, 0x09])?;
        assert_eq!(
            proto.on_virtual_mic_busy(),
            vec![ProtocolCommand::SendControl(vec![0x0D, 0x09])]
        );
        assert!(!proto.is_capturing());

        let _ = proto.on_control_packet(&[0x04, 0x03, 0x02, 0x0A])?;
        let events = proto.on_control_packet(&[0x00, 0x08])?;
        assert_eq!(
            events,
            vec![ProtocolEvent::CaptureStopped {
                reason: CaptureStopReason::TransferTimeout,
            }]
        );
        assert!(!proto.is_capturing());
        Ok(())
    }
}
