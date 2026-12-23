//! Protocol-agnostic voice capture session runner shared across hardware transports.
//!
//! Owns a `Box<dyn VoiceProtocol>` created by `vremote_core::protocol::create_voice_protocol`
//! and translates normalized [`ProtocolEvent`]s and raw audio payloads into:
//! - PipeWire virtual microphone arbitration & PCM streaming,
//! - optional `org.vinput.Daemon` `TranscribeStream` piping,
//! - per-instance gain scaling and host-side mute gating,
//! - D-Bus capability & audio-level updates,
//! - on-demand keepalive scheduling (zero wakeups while idle).

use std::io::Write;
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
    AudioFraming, AudioStreamProfile, CaptureStopReason, HostMicCommand, ProtocolCommand,
    ProtocolEvent, VoiceProtocol,
};

use crate::pipewire_mic::VirtualMicWriter;
use crate::state::{DaemonState, MicControlCommand};

/// Narrow seam for pushing decoded 16 kHz mono PCM into the `Virtual Mic`.
pub trait VirtualMicSink: Send + Sync {
    fn acquire(&self, instance: &InstanceId) -> bool;
    fn release(&self, instance: &InstanceId);
    fn push_samples(&self, instance: &InstanceId, samples: &[i16]) -> usize;
    fn take_stats(&self) -> (u64, u64);
}

impl VirtualMicSink for VirtualMicWriter {
    fn acquire(&self, instance: &InstanceId) -> bool {
        Self::acquire(self, instance)
    }

    fn release(&self, instance: &InstanceId) {
        Self::release(self, instance);
    }

    fn push_samples(&self, instance: &InstanceId, samples: &[i16]) -> usize {
        Self::push_samples(self, instance, samples)
    }

    fn take_stats(&self) -> (u64, u64) {
        Self::take_stats(self)
    }
}

/// Narrow seam for opening an optional downstream transcript stream (`vinput_sync`).
pub trait TranscriptSink: Send {
    fn start_stream(&mut self) -> Option<Box<dyn Write + Send>>;
}

/// Production `TranscriptSink` adapter piping PCM to `org.vinput.Daemon.TranscribeStream`.
#[derive(Debug, Default)]
pub struct DbusTranscriptSink;

impl TranscriptSink for DbusTranscriptSink {
    fn start_stream(&mut self) -> Option<Box<dyn Write + Send>> {
        start_vinput_stream().map(|writer| Box::new(writer) as Box<dyn Write + Send>)
    }
}

/// Transport-independent runtime driving any [`VoiceProtocol`] implementation.
pub struct VoiceSession<'a> {
    instance_id: &'a InstanceId,
    profile: &'a Profile,
    mic: &'a dyn VirtualMicSink,
    daemon_state: &'a Arc<DaemonState>,
    protocol: Box<dyn VoiceProtocol>,
    transcript: Box<dyn TranscriptSink>,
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
    vinput_pipe: Option<Box<dyn Write + Send>>,
    frame_count: u64,
}

impl<'a> VoiceSession<'a> {
    /// Wrap a [`VoiceProtocol`] instance with the production D-Bus `vinput` adapter.
    pub fn new(
        instance_id: &'a InstanceId,
        profile: &'a Profile,
        mic: &'a dyn VirtualMicSink,
        daemon_state: &'a Arc<DaemonState>,
        protocol: Box<dyn VoiceProtocol>,
    ) -> Self {
        Self::with_transcript_sink(
            instance_id,
            profile,
            mic,
            daemon_state,
            protocol,
            Box::new(DbusTranscriptSink),
        )
    }

    /// Wrap a [`VoiceProtocol`] instance with an explicit [`TranscriptSink`] adapter.
    pub fn with_transcript_sink(
        instance_id: &'a InstanceId,
        profile: &'a Profile,
        mic: &'a dyn VirtualMicSink,
        daemon_state: &'a Arc<DaemonState>,
        protocol: Box<dyn VoiceProtocol>,
        transcript: Box<dyn TranscriptSink>,
    ) -> Self {
        let stream = protocol.audio_profile();
        Self {
            instance_id,
            profile,
            mic,
            daemon_state,
            protocol,
            transcript,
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

    /// Release `Virtual Mic`, close any active transcript stream, and reset daemon audio state.
    pub fn on_disconnect(&mut self) {
        if self.mic_active {
            self.stop_capture(CaptureStopReason::RemoteStop);
        } else {
            self.vinput_pipe = None;
            self.mic.release(self.instance_id);
            self.daemon_state
                .update_instance(self.instance_id, |i| i.active_audio = false);
            self.daemon_state
                .emit_audio_level(self.instance_id, false, -96.0);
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
        self.vinput_pipe = if self.daemon_state.vinput_sync() {
            self.transcript.start_stream()
        } else {
            None
        };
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

impl Drop for VoiceSession<'_> {
    fn drop(&mut self) {
        self.on_disconnect();
    }
}

fn start_vinput_stream() -> Option<std::io::PipeWriter> {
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use vremote_core::profile::{BusType, Profile};
    use vremote_core::protocol::create_voice_protocol;
    use vremote_core::store::LocalStore;
    use vremote_dbus::RemoteInstanceInfo;

    use super::*;
    use crate::state::DaemonEvent;

    #[derive(Default)]
    struct InMemoryMicSink {
        busy: bool,
        owner: Mutex<Option<InstanceId>>,
        samples: Mutex<Vec<i16>>,
    }

    impl VirtualMicSink for InMemoryMicSink {
        fn acquire(&self, instance: &InstanceId) -> bool {
            if self.busy {
                return false;
            }
            if let Ok(mut guard) = self.owner.lock() {
                *guard = Some(instance.clone());
                true
            } else {
                false
            }
        }

        fn release(&self, instance: &InstanceId) {
            if let Ok(mut guard) = self.owner.lock()
                && guard.as_ref() == Some(instance)
            {
                *guard = None;
            }
        }

        fn push_samples(&self, instance: &InstanceId, samples: &[i16]) -> usize {
            let owned = self
                .owner
                .lock()
                .is_ok_and(|g| g.as_ref() == Some(instance));
            if !owned {
                return 0;
            }
            if let Ok(mut buf) = self.samples.lock() {
                buf.extend_from_slice(samples);
                samples.len()
            } else {
                0
            }
        }

        fn take_stats(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut out) = self.0.lock() {
                out.extend_from_slice(buf);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct InMemoryTranscriptSink {
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    impl TranscriptSink for InMemoryTranscriptSink {
        fn start_stream(&mut self) -> Option<Box<dyn Write + Send>> {
            Some(Box::new(SharedWriter(Arc::clone(&self.bytes))))
        }
    }

    fn test_profile() -> Result<Profile, String> {
        let toml = format!(
            r#"
schema_version = "{}"

[meta]
id = "remote.test.atvv"
vendor = "Test"
model = "ATVV"

[match]
bus = "bluetooth"
bustype = "0005"
vid = "2717"
pid = "32b8"

[audio]
transport = {{ kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }}
codec = {{ kind = "ima_adpcm", preferred_sample_rate = 8000 }}
interaction_model = "auto"
default_gain_db = 0.0

[input]
grab = true
"#,
            vremote_core::CONFIG_SCHEMA_VERSION
        );
        Profile::from_toml_str(&toml).map_err(|e| e.to_string())
    }

    fn test_state(
        instance_id: &InstanceId,
    ) -> Result<(tempfile::TempDir, Arc<DaemonState>), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = LocalStore::new(dir.path().join("data"), dir.path().join("config"));
        let state = Arc::new(DaemonState::with_store("test", "vremote", store));
        state.upsert_instance(RemoteInstanceInfo {
            instance_id: instance_id.as_str().into(),
            profile_id: "remote.test.atvv".into(),
            profile_overridden: false,
            bus: "bluetooth".into(),
            vid: "2717".into(),
            pid: "32b8".into(),
            version: String::new(),
            model_number: String::new(),
            connected: true,
            evdev_grabbed: true,
            active_audio: false,
            muted: false,
            battery: 90,
            gain_db: 0.0,
            protocol_version: String::new(),
            interaction_model: "unknown".into(),
            supports_toggle_capture: false,
        });
        Ok((dir, state))
    }

    #[test]
    fn atvv_capture_decodes_upsamples_pipes_vinput_and_cleans_up_on_disconnect()
    -> Result<(), String> {
        let instance_id = InstanceId::new(BusType::Bluetooth, "2717", "32b8", "aa:bb:cc");
        let profile = test_profile()?;
        let (_dir, state) = test_state(&instance_id)?;
        state.set_vinput_sync(true);
        state.add_audio_listener(":1.42");
        let mut events = state.subscribe();

        let mic = InMemoryMicSink::default();
        let transcript_bytes = Arc::new(Mutex::new(Vec::new()));
        let protocol = create_voice_protocol(&profile.audio, None).map_err(|e| e.to_string())?;

        {
            let mut session = VoiceSession::with_transcript_sink(
                &instance_id,
                &profile,
                &mic,
                &state,
                protocol,
                Box::new(InMemoryTranscriptSink {
                    bytes: Arc::clone(&transcript_bytes),
                }),
            );

            // Negotiate ATVV v0.4e (8 kHz, 134-byte 6B header frames).
            let _ =
                session.on_control_packet(&[0x0A, 0x00, 0x04, 0x00, 0x01, 0x00, 0x86, 0x00, 0x14]);
            // Remote starts audio (AUDIO_START = 0x04).
            let _ = session.on_control_packet(&[0x04, 0x00, 0x01]);
            assert!(mic.owner.lock().is_ok_and(|g| g.is_some()));

            // Send one valid 134-byte ATVV v0.4e frame (6B header + 128B ADPCM = 256 samples @ 8kHz -> 512 @ 16kHz).
            let mut frame = vec![0x11_u8; 134];
            frame[0] = 0x00;
            frame[1] = 0x01;
            frame[2] = 0x00;
            frame[3] = 0x10; // predictor = 16
            frame[4] = 0x00;
            frame[5] = 0x05; // step_index = 5
            let _ = session.on_audio_packet(&frame);

            let pushed_len = mic.samples.lock().map_or(0, |s| s.len());
            assert_eq!(
                pushed_len, 512,
                "8 kHz ADPCM frame should upsample to 512 samples"
            );
            let piped_len = transcript_bytes.lock().map_or(0, |b| b.len());
            assert_eq!(
                piped_len, 1024,
                "vinput transcript sink should receive 512 * 2 bytes"
            );
        }

        // Dropping VoiceSession triggers on_disconnect cleanup automatically.
        assert!(mic.owner.lock().is_ok_and(|g| g.is_none()));
        assert_eq!(
            state.list_instances().first().map(|i| i.active_audio),
            Some(false)
        );
        let mut saw_stop_level = false;
        while let Ok(evt) = events.try_recv() {
            if matches!(evt, DaemonEvent::AudioLevel { active: false, .. }) {
                saw_stop_level = true;
            }
        }
        assert!(
            saw_stop_level,
            "disconnect should emit active=false audio level"
        );
        Ok(())
    }

    #[test]
    fn mute_gating_outputs_silence_and_busy_mic_rejects_capture() -> Result<(), String> {
        let instance_id = InstanceId::new(BusType::Bluetooth, "2717", "32b8", "dd:ee:ff");
        let profile = test_profile()?;
        let (_dir, state) = test_state(&instance_id)?;
        assert!(state.set_mic_muted(instance_id.as_str(), true));

        let mic = InMemoryMicSink::default();
        let protocol = create_voice_protocol(&profile.audio, None).map_err(|e| e.to_string())?;
        let mut session = VoiceSession::with_transcript_sink(
            &instance_id,
            &profile,
            &mic,
            &state,
            protocol,
            Box::new(InMemoryTranscriptSink {
                bytes: Arc::new(Mutex::new(Vec::new())),
            }),
        );
        let _ = session.on_control_packet(&[0x0A, 0x00, 0x04, 0x00, 0x01, 0x00, 0x86, 0x00, 0x14]);
        let _ = session.on_control_packet(&[0x04, 0x00, 0x01]);
        let mut frame = vec![0x77_u8; 134];
        frame[5] = 0x0a;
        let _ = session.on_audio_packet(&frame);
        let all_zero = mic
            .samples
            .lock()
            .is_ok_and(|s| s.len() == 512 && s.iter().all(|&v| v == 0));
        assert!(all_zero, "muted instance must output zeroed PCM");
        drop(session);

        // Busy mic rejects capture and returns protocol busy commands.
        let busy_mic = InMemoryMicSink {
            busy: true,
            ..InMemoryMicSink::default()
        };
        let protocol2 = create_voice_protocol(&profile.audio, None).map_err(|e| e.to_string())?;
        let mut busy_session = VoiceSession::with_transcript_sink(
            &instance_id,
            &profile,
            &busy_mic,
            &state,
            protocol2,
            Box::new(InMemoryTranscriptSink {
                bytes: Arc::new(Mutex::new(Vec::new())),
            }),
        );
        let _ =
            busy_session.on_control_packet(&[0x0A, 0x00, 0x04, 0x00, 0x01, 0x00, 0x86, 0x00, 0x14]);
        let cmds = busy_session.on_control_packet(&[0x04, 0x00, 0x01]);
        assert!(!cmds.is_empty(), "busy mic should issue MIC_CLOSE command");
        assert_eq!(
            state.list_instances().first().map(|i| i.active_audio),
            Some(false)
        );
        Ok(())
    }
}
