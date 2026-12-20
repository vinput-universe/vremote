//! Protocol-agnostic voice capture session runner shared across hardware transports.
//!
//! Owns a `Box<dyn VoiceProtocol>` created by `vremote_core::protocol::create_voice_protocol`
//! and translates normalized [`ProtocolEvent`]s and raw audio payloads into:
//! - PipeWire virtual microphone arbitration & PCM streaming,
//! - optional `org.vinput.Daemon` `TranscribeStream` piping,
//! - per-instance gain scaling and host-side mute gating,
//! - D-Bus capability & audio-level updates,
//! - on-demand keepalive scheduling (zero wakeups while idle).

use std::io::{PipeWriter, Write};
use std::os::fd::OwnedFd as StdOwnedFd;
use std::sync::Arc;

use tokio::time::Instant;
use tracing::{debug, info, warn};
use vremote_core::audio::{
    DcBlocker, ImaAdpcmDecoder, apply_gain_db, deframe_atvv_6b, deframe_header_strip, rms_db,
    upsample_8k_to_16k,
};
use vremote_core::profile::{InstanceId, Profile};
use vremote_core::protocol::{
    AudioFraming, AudioStreamProfile, HostMicCommand, ProtocolCommand, ProtocolEvent, VoiceProtocol,
};

use crate::pipewire_mic::VirtualMicWriter;
use crate::state::{DaemonState, MicControlCommand};

/// Transport-independent runtime driving any [`VoiceProtocol`] implementation.
pub struct VoiceSession<'a> {
    instance_id: &'a InstanceId,
    profile: &'a Profile,
    mic: &'a Arc<VirtualMicWriter>,
    daemon_state: &'a Arc<DaemonState>,
    protocol: Box<dyn VoiceProtocol>,
    stream: AudioStreamProfile,
    mic_active: bool,
    keepalive_deadline: Option<Instant>,
    decoder: ImaAdpcmDecoder,
    dc_blocker: DcBlocker,
    rx_accum: Vec<u8>,
    frame_buf: Vec<u8>,
    pcm_buf: Vec<i16>,
    upsample_buf: Vec<i16>,
    pcm_bytes: Vec<u8>,
    vinput_pipe: Option<PipeWriter>,
    frame_count: u64,
}

impl<'a> VoiceSession<'a> {
    /// Wrap a [`VoiceProtocol`] instance for a connected remote.
    pub fn new(
        instance_id: &'a InstanceId,
        profile: &'a Profile,
        mic: &'a Arc<VirtualMicWriter>,
        daemon_state: &'a Arc<DaemonState>,
        protocol: Box<dyn VoiceProtocol>,
    ) -> Self {
        let stream = protocol.audio_profile();
        Self {
            instance_id,
            profile,
            mic,
            daemon_state,
            protocol,
            stream,
            mic_active: false,
            keepalive_deadline: None,
            decoder: ImaAdpcmDecoder::new(),
            dc_blocker: DcBlocker::new(),
            rx_accum: Vec::with_capacity(256),
            frame_buf: Vec::with_capacity(256),
            pcm_buf: Vec::with_capacity(512),
            upsample_buf: Vec::with_capacity(512),
            pcm_bytes: Vec::with_capacity(1024),
            vinput_pipe: None,
            frame_count: 0,
        }
    }

    /// Initial protocol handshake commands to send immediately over the transport.
    pub fn initial_commands(&mut self) -> Vec<ProtocolCommand> {
        self.protocol.initial_commands()
    }

    /// Next keepalive deadline while capturing, or `None` when idle (zero wakeups).
    pub const fn keepalive_deadline(&self) -> Option<Instant> {
        self.keepalive_deadline
    }

    /// Process one control-plane packet from the remote and return outbound commands.
    pub fn on_control_packet(&mut self, packet: &[u8]) -> Vec<ProtocolCommand> {
        match self.protocol.on_control_packet(packet) {
            Ok(events) => self.apply_events(events),
            Err(err) => {
                debug!(
                    instance = %self.instance_id,
                    raw = ?packet,
                    "Ignoring malformed voice control packet: {err}"
                );
                Vec::new()
            }
        }
    }

    /// Process one host microphone command (from D-Bus or input gesture) and return outbound commands.
    pub fn on_host_command(&mut self, cmd: MicControlCommand) -> Vec<ProtocolCommand> {
        match cmd {
            MicControlCommand::SetActive { active, reply } => {
                let host_cmd = if active {
                    HostMicCommand::Open
                } else {
                    HostMicCommand::Close
                };
                match self.protocol.on_host_command(host_cmd) {
                    Ok(events) => {
                        let out = self.apply_events(events);
                        let _ = reply.send(Ok(()));
                        out
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.to_string()));
                        Vec::new()
                    }
                }
            }
            MicControlCommand::ToggleCapture { reply } => {
                let was_active = self.protocol.is_capturing();
                match self.protocol.on_host_command(HostMicCommand::ToggleCapture) {
                    Ok(events) => {
                        let out = self.apply_events(events);
                        let _ = reply.send(Ok(!was_active));
                        out
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.to_string()));
                        Vec::new()
                    }
                }
            }
        }
    }

    /// Handle a keepalive timer tick and return any outbound keepalive command.
    pub fn on_keepalive_tick(&mut self) -> Option<ProtocolCommand> {
        let cmd = self.protocol.on_keepalive_tick();
        if cmd.is_some() {
            self.keepalive_deadline = self
                .protocol
                .keepalive_interval()
                .map(|interval| Instant::now() + interval);
        } else {
            self.keepalive_deadline = None;
        }
        cmd
    }

    /// Process one incoming raw audio packet from the transport.
    pub fn on_audio_packet(&mut self, packet: &[u8]) -> Vec<ProtocolCommand> {
        let mut outbound = Vec::new();
        if !self.mic_active {
            let promoted = self.protocol.on_audio_while_inactive();
            if promoted.is_empty() {
                return outbound;
            }
            outbound.extend(self.apply_events(promoted));
            if !self.mic_active {
                return outbound;
            }
        }

        let frame_len = self.stream.frame_size;
        if frame_len == 0 {
            return outbound;
        }
        if self.frame_count == 0 && self.rx_accum.is_empty() {
            debug!(
                instance = %self.instance_id,
                pkt_len = packet.len(),
                expected_frame = frame_len,
                "First voice audio packet received"
            );
        }

        self.rx_accum.extend_from_slice(packet);
        let mut consumed = 0;

        while self.rx_accum.len() - consumed >= frame_len {
            let mut frame = std::mem::take(&mut self.frame_buf);
            frame.clear();
            frame.extend_from_slice(&self.rx_accum[consumed..consumed + frame_len]);
            consumed += frame_len;
            self.decode_and_push_frame(&frame);
            self.frame_buf = frame;
        }
        if consumed == self.rx_accum.len() {
            self.rx_accum.clear();
        } else if consumed > 0 {
            self.rx_accum.drain(..consumed);
        }
        outbound
    }

    fn apply_events(&mut self, events: Vec<ProtocolEvent>) -> Vec<ProtocolCommand> {
        let mut outbound = Vec::new();
        for event in events {
            match event {
                ProtocolEvent::Command(cmd) => outbound.push(cmd),
                ProtocolEvent::CapabilitiesUpdated(caps) => self.on_capabilities_updated(caps),
                ProtocolEvent::UnsupportedVersion { version } => {
                    warn!(instance = %self.instance_id, %version, "Unsupported voice protocol version");
                }
                ProtocolEvent::CaptureStarted { stream, stream_id } => {
                    outbound.extend(self.start_capture(stream, stream_id));
                }
                ProtocolEvent::CaptureStopped { reason } => self.stop_capture(reason),
                ProtocolEvent::DecoderSync {
                    sample_rate,
                    frame_no,
                    predictor,
                    step_index,
                } => {
                    debug!(
                        instance = %self.instance_id,
                        sample_rate,
                        frame_no,
                        predictor,
                        step_index,
                        "Voice decoder sync"
                    );
                    self.stream.sample_rate = sample_rate;
                    self.rx_accum.clear();
                    self.decoder.reset(predictor, step_index);
                    self.dc_blocker.reset();
                }
                ProtocolEvent::ControlRejected { detail } => {
                    warn!(instance = %self.instance_id, %detail, "Voice protocol rejected control request");
                }
            }
        }
        outbound
    }

    fn on_capabilities_updated(&mut self, caps: vremote_core::protocol::ProtocolCapabilities) {
        self.stream = caps.stream;
        info!(
            instance = %self.instance_id,
            protocol = ?self.protocol.kind(),
            version = %caps.protocol_version,
            interaction_model = %caps.interaction_model,
            supports_toggle_capture = caps.supports_toggle_capture,
            sample_rate = caps.stream.sample_rate,
            frame_size = caps.stream.frame_size,
            "Voice protocol capabilities negotiated"
        );
        self.daemon_state.update_instance(self.instance_id, |i| {
            i.protocol_version = caps.protocol_version;
            caps.interaction_model
                .as_str()
                .clone_into(&mut i.interaction_model);
            i.supports_toggle_capture = caps.supports_toggle_capture;
        });
    }

    fn start_capture(&mut self, stream: AudioStreamProfile, stream_id: u8) -> Vec<ProtocolCommand> {
        if !self.mic.acquire(self.instance_id) {
            warn!(
                instance = %self.instance_id,
                "Voice capture rejected: virtual mic busy with another remote"
            );
            return self.protocol.on_virtual_mic_busy();
        }
        info!(
            instance = %self.instance_id,
            stream_id,
            sample_rate = stream.sample_rate,
            frame_size = stream.frame_size,
            "Voice capture started (virtual mic acquired)"
        );
        self.stream = stream;
        self.mic_active = true;
        self.keepalive_deadline = self
            .protocol
            .keepalive_interval()
            .map(|interval| Instant::now() + interval);
        self.rx_accum.clear();
        self.decoder.reset(0, 0);
        self.dc_blocker.reset();
        self.frame_count = 0;
        self.vinput_pipe = start_vinput_stream(self.daemon_state.vinput_sync());
        self.daemon_state
            .update_instance(self.instance_id, |i| i.active_audio = true);
        Vec::new()
    }

    fn stop_capture(&mut self, reason: vremote_core::protocol::CaptureStopReason) {
        let (underruns, overruns) = self.mic.take_stats();
        info!(
            instance = %self.instance_id,
            frames = self.frame_count,
            underruns,
            overruns,
            ?reason,
            "Voice capture stopped"
        );
        self.mic_active = false;
        self.keepalive_deadline = None;
        self.rx_accum.clear();
        self.vinput_pipe = None;
        self.mic.release(self.instance_id);
        self.daemon_state
            .update_instance(self.instance_id, |i| i.active_audio = false);
        self.daemon_state
            .emit_audio_level(self.instance_id, false, -96.0);
    }

    fn decode_and_push_frame(&mut self, frame_bytes: &[u8]) {
        self.pcm_buf.clear();
        let seq = match self.stream.framing {
            AudioFraming::HeaderlessAdpcmContinuous => {
                self.decoder
                    .decode_raw_bytes(frame_bytes, &mut self.pcm_buf);
                u16::try_from(self.frame_count & 0xffff).unwrap_or(0)
            }
            AudioFraming::AtvvV04SixByteHeader => {
                let Ok(frame) = deframe_atvv_6b(frame_bytes) else {
                    debug!(
                        instance = %self.instance_id,
                        len = frame_bytes.len(),
                        "Ignoring malformed ATVV v0.4e audio frame"
                    );
                    return;
                };
                self.decoder.decode_atvv_frame(&frame, &mut self.pcm_buf);
                frame.sequence
            }
            AudioFraming::HeaderStrip { offset } => {
                let Ok(payload) = deframe_header_strip(frame_bytes, offset) else {
                    debug!(
                        instance = %self.instance_id,
                        len = frame_bytes.len(),
                        offset,
                        "Ignoring short header-stripped audio frame"
                    );
                    return;
                };
                self.decoder.decode_raw_bytes(payload, &mut self.pcm_buf);
                u16::try_from(self.frame_count & 0xffff).unwrap_or(0)
            }
            AudioFraming::RawPcm => {
                for &chunk in frame_bytes.as_chunks::<2>().0 {
                    self.pcm_buf.push(i16::from_le_bytes(chunk));
                }
                u16::try_from(self.frame_count & 0xffff).unwrap_or(0)
            }
        };

        let out_samples: &mut [i16] = if self.stream.sample_rate == 8_000 {
            self.upsample_buf.clear();
            upsample_8k_to_16k(&self.pcm_buf, &mut self.upsample_buf);
            &mut self.upsample_buf
        } else {
            &mut self.pcm_buf
        };

        if self.daemon_state.is_muted(self.instance_id) {
            out_samples.fill(0);
        } else {
            self.dc_blocker.process_in_place(out_samples);
            let gain_db = self
                .daemon_state
                .effective_gain_db(self.instance_id, self.profile.audio.default_gain_db);
            apply_gain_db(out_samples, gain_db);
        }

        let pushed = self.mic.push_samples(self.instance_id, out_samples);
        if let Some(writer) = self.vinput_pipe.as_mut() {
            self.pcm_bytes.clear();
            self.pcm_bytes.reserve(out_samples.len() * 2);
            for &s in out_samples.iter() {
                self.pcm_bytes.extend_from_slice(&s.to_le_bytes());
            }
            if let Err(err) = writer.write_all(&self.pcm_bytes) {
                warn!(instance = %self.instance_id, "vinput_sync PCM pipe closed: {err}");
                self.vinput_pipe = None;
            }
        }
        self.frame_count += 1;

        let need_level = self.frame_count == 1
            || (self.frame_count % 4 == 1 && self.daemon_state.has_audio_listeners());
        if need_level {
            let level_db = rms_db(out_samples);
            self.daemon_state
                .emit_audio_level(self.instance_id, true, level_db);
            if self.frame_count == 1 {
                info!(
                    instance = %self.instance_id,
                    seq,
                    pushed,
                    rms_db = %format_args!("{level_db:.1}"),
                    "First voice audio frame decoded"
                );
            }
        }
    }
}

fn start_vinput_stream(enabled: bool) -> Option<PipeWriter> {
    if !enabled {
        return None;
    }
    let (reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(err) => {
            warn!("vinput_sync: failed to create PCM pipe: {err}");
            return None;
        }
    };
    let read_fd = zbus::zvariant::OwnedFd::from(StdOwnedFd::from(reader));
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::session().await else {
            warn!("vinput_sync: session D-Bus unavailable");
            return;
        };
        // `org.vinput.Daemon.TranscribeStream(fd: h, scene_id: s, ime: b) -> s`
        // consumes raw 16 kHz mono S16_LE PCM directly from `fd` and commits via IME on EOF.
        if let Err(err) = conn
            .call_method(
                Some("org.vinput.Daemon"),
                "/org/vinput/Daemon",
                Some("org.vinput.Daemon"),
                "TranscribeStream",
                &(read_fd, "", true),
            )
            .await
        {
            warn!("vinput_sync TranscribeStream failed: {err}");
        }
    });
    Some(writer)
}
