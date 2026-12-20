//! Dedicated PipeWire OS thread exposing a persistent `Audio/Source` virtual
//! microphone (`16kHz / mono / S16_LE`) fed via a lock-free ring buffer.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pipewire::spa::pod::Pod;
use pipewire::stream::{StreamBox, StreamFlags};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use thiserror::Error;
use tracing::{error, info, warn};
use vremote_core::profile::InstanceId;

/// Fixed virtual microphone sample rate (16 kHz mono S16LE).
pub const VIRTUAL_MIC_SAMPLE_RATE: u32 = 16_000;
const RING_CAPACITY_SAMPLES: usize = 16_000; // 1.0s jitter buffer
const DEFAULT_FRAME_SAMPLES: usize = 320; // 20ms fallback when PipeWire reports requested=0
const INITIAL_PREBUFFER_SAMPLES: usize = 720; // 45ms jitter pre-buffer on capture start
const REBUFFER_SAMPLES: usize = 320; // 20ms refill target after a mid-stream underrun
const FADE_SAMPLES: usize = 48; // 3ms ramp preventing hard-step clicks/buzz

#[derive(Debug, Default)]
struct MicStats {
    capturing: AtomicBool,
    underruns: AtomicU64,
    overruns: AtomicU64,
}

impl MicStats {
    fn begin_capture(&self) {
        self.underruns.store(0, Ordering::Relaxed);
        self.overruns.store(0, Ordering::Relaxed);
        self.capturing.store(true, Ordering::Release);
    }

    fn end_capture(&self) {
        self.capturing.store(false, Ordering::Release);
    }

    fn take_counts(&self) -> (u64, u64) {
        (
            self.underruns.swap(0, Ordering::Relaxed),
            self.overruns.swap(0, Ordering::Relaxed),
        )
    }
}

/// Errors produced by the PipeWire virtual microphone thread.
#[derive(Debug, Error)]
pub enum MicError {
    #[error("failed to spawn PipeWire thread: {0}")]
    ThreadSpawn(#[from] std::io::Error),

    #[error("PipeWire initialization error: {0}")]
    PipeWire(String),
}

/// Multi-device audio arbitration (`first_active_lock`).
#[derive(Debug, Default)]
pub struct AudioArbiter {
    owner: Mutex<Option<InstanceId>>,
}

impl AudioArbiter {
    /// Create a new idle arbiter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attempt to acquire the virtual microphone for `instance`.
    /// Succeeds if idle or already owned by `instance`.
    pub fn try_acquire(&self, instance: &InstanceId) -> bool {
        let Ok(mut guard) = self.owner.lock() else {
            return false;
        };
        match guard.as_ref() {
            None => {
                *guard = Some(instance.clone());
                true
            }
            Some(current) => current == instance,
        }
    }

    /// Release the virtual microphone if currently owned by `instance`.
    pub fn release(&self, instance: &InstanceId) {
        if let Ok(mut guard) = self.owner.lock()
            && guard.as_ref() == Some(instance)
        {
            *guard = None;
        }
    }

    /// Check whether `instance` currently owns the virtual microphone.
    pub fn is_owner(&self, instance: &InstanceId) -> bool {
        self.owner
            .lock()
            .is_ok_and(|guard| guard.as_ref() == Some(instance))
    }
}

/// Thread-safe handle for pushing PCM samples into the persistent virtual mic.
pub struct VirtualMicWriter {
    producer: Mutex<HeapProd<i16>>,
    arbiter: Arc<AudioArbiter>,
    stats: Arc<MicStats>,
}

impl std::fmt::Debug for VirtualMicWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualMicWriter")
            .field("arbiter", &self.arbiter)
            .finish_non_exhaustive()
    }
}

impl VirtualMicWriter {
    /// Acquire audio ownership for `instance`.
    pub fn acquire(&self, instance: &InstanceId) -> bool {
        if self.arbiter.try_acquire(instance) {
            self.stats.begin_capture();
            true
        } else {
            false
        }
    }

    /// Release audio ownership for `instance`.
    pub fn release(&self, instance: &InstanceId) {
        if self.arbiter.is_owner(instance) {
            self.stats.end_capture();
            self.arbiter.release(instance);
        }
    }

    /// Read and reset session `(underruns, overruns)` counters.
    pub fn take_stats(&self) -> (u64, u64) {
        self.stats.take_counts()
    }

    /// Push decoded 16kHz mono S16LE samples if `instance` owns the microphone.
    /// Returns the number of samples accepted into the ring buffer.
    pub fn push_samples(&self, instance: &InstanceId, samples: &[i16]) -> usize {
        if !self.arbiter.is_owner(instance) {
            return 0;
        }
        let Ok(mut prod) = self.producer.lock() else {
            return 0;
        };
        let accepted = prod.push_slice(samples);
        if accepted < samples.len() {
            self.stats.overruns.fetch_add(1, Ordering::Relaxed);
        }
        accepted
    }
}

/// Handle managing the lifetime of the dedicated PipeWire virtual mic thread.
pub struct VirtualMicHandle {
    writer: Arc<VirtualMicWriter>,
    quit_tx: Option<pipewire::channel::Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for VirtualMicHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualMicHandle")
            .field("writer", &self.writer)
            .finish_non_exhaustive()
    }
}

impl VirtualMicHandle {
    /// Spawn the persistent PipeWire `Audio/Source` node on a dedicated OS thread.
    ///
    /// # Errors
    /// Returns [`MicError`] if the OS thread cannot be spawned or PipeWire fails to initialize.
    pub fn spawn(node_name: &str, node_description: &str) -> Result<Self, MicError> {
        let rb = HeapRb::<i16>::new(RING_CAPACITY_SAMPLES);
        let (prod, cons) = rb.split();
        let stats = Arc::new(MicStats::default());
        let rt_stats = Arc::clone(&stats);

        let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let name = node_name.to_owned();
        let desc = node_description.to_owned();

        let join_handle =
            thread::Builder::new()
                .name("pw-virtual-mic".into())
                .spawn(move || {
                    if let Err(err) =
                        run_pipewire_loop(&name, &desc, cons, rt_stats, quit_rx, &ready_tx)
                    {
                        error!("PipeWire virtual mic loop exited with error: {err}");
                    }
                })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => return Err(MicError::PipeWire(msg)),
            Err(_) => {
                return Err(MicError::PipeWire(
                    "PipeWire thread terminated before ready".into(),
                ));
            }
        }

        let writer = Arc::new(VirtualMicWriter {
            producer: Mutex::new(prod),
            arbiter: Arc::new(AudioArbiter::new()),
            stats,
        });

        Ok(Self {
            writer,
            quit_tx: Some(quit_tx),
            join_handle: Some(join_handle),
        })
    }

    /// Borrow the shared writer handle for audio transports.
    pub fn writer(&self) -> Arc<VirtualMicWriter> {
        Arc::clone(&self.writer)
    }

    /// Gracefully stop the PipeWire main loop and join the thread.
    pub fn shutdown(mut self) {
        if let Some(tx) = self.quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VirtualMicHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_pipewire_loop(
    node_name: &str,
    node_description: &str,
    mut consumer: HeapCons<i16>,
    stats: Arc<MicStats>,
    quit_rx: pipewire::channel::Receiver<()>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    pipewire::init();

    let mainloop = MainLoopRc::new(None).map_err(|e| format!("MainLoopRc::new: {e}"))?;
    let context = pipewire::context::ContextRc::new(&mainloop, None)
        .map_err(|e| format!("ContextRc: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("ContextRc::connect_rc: {e}"))?;

    let mainloop_weak = mainloop.downgrade();
    let _quit_listener = quit_rx.attach(mainloop.loop_(), move |()| {
        if let Some(ml) = mainloop_weak.upgrade() {
            ml.quit();
        }
    });

    let stream = StreamBox::new(
        &core,
        node_name,
        properties! {
            *pipewire::keys::MEDIA_TYPE => "Audio",
            *pipewire::keys::MEDIA_CATEGORY => "Capture",
            *pipewire::keys::MEDIA_ROLE => "Communication",
            *pipewire::keys::MEDIA_CLASS => "Audio/Source",
            *pipewire::keys::NODE_NAME => node_name,
            *pipewire::keys::NODE_DESCRIPTION => node_description,
            *pipewire::keys::NODE_PAUSE_ON_IDLE => "false",
            "node.suspend-on-idle" => "false",
            "audio.rate" => "16000",
            *pipewire::keys::AUDIO_CHANNELS => "1",
        },
    )
    .map_err(|e| format!("StreamBox::new: {e}"))?;

    let mut output_stage = MicOutputStage::new();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(|_, (), old, new| {
            info!("PipeWire virtual mic state: {old:?} -> {new:?}");
        })
        .process(move |stream, ()| {
            fill_audio_buffer(stream, &mut consumer, &mut output_stage, &stats);
        })
        .register()
        .map_err(|e| format!("Stream listener register: {e}"))?;

    let pod_bytes = build_audio_format_pod()?;
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        return Err("failed to construct SPA Pod from serialized bytes".into());
    };
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| format!("Stream::connect: {e}"))?;

    info!(
        node_name,
        sample_rate = VIRTUAL_MIC_SAMPLE_RATE,
        "PipeWire persistent virtual microphone ready"
    );
    let _ = ready_tx.send(Ok(()));

    mainloop.run();
    warn!("PipeWire virtual microphone loop stopped");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputState {
    Idle,
    Streaming { fade_in_step: usize },
    FadingOut { start_sample: i16, step: usize },
    Rebuffering,
}

/// Real-time-safe jitter pre-buffer and click-free fade stage for PipeWire output.
#[derive(Debug)]
struct MicOutputStage {
    state: OutputState,
    last_sample: i16,
}

impl MicOutputStage {
    const fn new() -> Self {
        Self {
            state: OutputState::Idle,
            last_sample: 0,
        }
    }

    fn fill_pcm_bytes(
        &mut self,
        frames: usize,
        consumer: &mut HeapCons<i16>,
        stats: &MicStats,
        dst: &mut [u8],
    ) {
        let capturing = stats.capturing.load(Ordering::Acquire);
        for i in 0..frames {
            let sample = self.next_sample(capturing, consumer, stats);
            let bytes = sample.to_le_bytes();
            dst[i * 2] = bytes[0];
            dst[i * 2 + 1] = bytes[1];
        }
    }

    fn next_sample(
        &mut self,
        capturing: bool,
        consumer: &mut HeapCons<i16>,
        stats: &MicStats,
    ) -> i16 {
        match self.state {
            OutputState::Idle => {
                let avail = consumer.occupied_len();
                if avail >= INITIAL_PREBUFFER_SAMPLES || (!capturing && avail > 0) {
                    self.state = OutputState::Streaming { fade_in_step: 0 };
                    self.pop_streaming(capturing, consumer, stats)
                } else {
                    self.last_sample = 0;
                    0
                }
            }
            OutputState::Rebuffering => {
                let avail = consumer.occupied_len();
                if avail >= REBUFFER_SAMPLES || (!capturing && avail > 0) {
                    self.state = OutputState::Streaming { fade_in_step: 0 };
                    self.pop_streaming(capturing, consumer, stats)
                } else {
                    if !capturing {
                        self.state = OutputState::Idle;
                    }
                    self.last_sample = 0;
                    0
                }
            }
            OutputState::Streaming { .. } => self.pop_streaming(capturing, consumer, stats),
            OutputState::FadingOut { start_sample, step } => {
                let remaining = FADE_SAMPLES.saturating_sub(step + 1);
                let sample = scale_ramp(start_sample, remaining, FADE_SAMPLES);
                self.last_sample = sample;
                if step + 1 >= FADE_SAMPLES {
                    self.state = if capturing {
                        OutputState::Rebuffering
                    } else {
                        OutputState::Idle
                    };
                } else {
                    self.state = OutputState::FadingOut {
                        start_sample,
                        step: step + 1,
                    };
                }
                sample
            }
        }
    }

    fn pop_streaming(
        &mut self,
        capturing: bool,
        consumer: &mut HeapCons<i16>,
        stats: &MicStats,
    ) -> i16 {
        let fade_in_step = match self.state {
            OutputState::Streaming { fade_in_step } => fade_in_step,
            _ => FADE_SAMPLES,
        };
        if let Some(raw) = consumer.try_pop() {
            let sample = if fade_in_step < FADE_SAMPLES {
                self.state = OutputState::Streaming {
                    fade_in_step: fade_in_step + 1,
                };
                scale_ramp(raw, fade_in_step, FADE_SAMPLES)
            } else {
                raw
            };
            self.last_sample = sample;
            return sample;
        }
        if capturing {
            stats.underruns.fetch_add(1, Ordering::Relaxed);
        }
        if self.last_sample == 0 {
            self.state = if capturing {
                OutputState::Rebuffering
            } else {
                OutputState::Idle
            };
            return 0;
        }
        let start_sample = self.last_sample;
        let sample = scale_ramp(start_sample, FADE_SAMPLES - 1, FADE_SAMPLES);
        self.last_sample = sample;
        self.state = OutputState::FadingOut {
            start_sample,
            step: 1,
        };
        sample
    }
}

fn scale_ramp(sample: i16, numerator: usize, denominator: usize) -> i16 {
    let num = i32::try_from(numerator).unwrap_or(0);
    let den = i32::try_from(denominator).unwrap_or(1).max(1);
    let scaled = (i32::from(sample) * num) / den;
    i16::try_from(scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).unwrap_or(0)
}

fn resolve_frame_count(requested: usize, max_frames: usize) -> usize {
    if requested > 0 {
        requested.min(max_frames)
    } else {
        max_frames.min(DEFAULT_FRAME_SAMPLES)
    }
}

fn fill_audio_buffer(
    stream: &pipewire::stream::Stream,
    consumer: &mut HeapCons<i16>,
    output_stage: &mut MicOutputStage,
    stats: &MicStats,
) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let requested = usize::try_from(buffer.requested()).unwrap_or(0);
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let Some(slice) = data.data() else {
        return;
    };

    let max_frames = slice.len() / std::mem::size_of::<i16>();
    let frames = resolve_frame_count(requested, max_frames);
    output_stage.fill_pcm_bytes(frames, consumer, stats, slice);

    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = 2;
    *chunk.size_mut() = u32::try_from(frames * 2).unwrap_or(0);
}

fn build_audio_format_pod() -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::S16LE);
    audio_info.set_rate(VIRTUAL_MIC_SAMPLE_RATE);
    audio_info.set_channels(1);

    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: audio_info.into(),
        }),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("PodSerializer: {e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_le(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect()
    }

    #[test]
    fn resolve_frame_count_honors_pipewire_requested_quantum() {
        assert_eq!(resolve_frame_count(341, 4096), 341);
        assert_eq!(resolve_frame_count(342, 4096), 342);
        assert_eq!(resolve_frame_count(168, 4096), 168);
        assert_eq!(resolve_frame_count(5000, 4096), 4096);
        assert_eq!(resolve_frame_count(0, 4096), DEFAULT_FRAME_SAMPLES);
    }

    #[test]
    fn prebuffers_then_fades_in_and_passes_through_bit_exact() {
        let rb = HeapRb::<i16>::new(4096);
        let (mut prod, mut cons) = rb.split();
        let stats = MicStats::default();
        stats.begin_capture();
        let mut stage = MicOutputStage::new();

        // Below INITIAL_PREBUFFER_SAMPLES -> stays silent while buffering.
        prod.push_slice(&vec![10_000_i16; INITIAL_PREBUFFER_SAMPLES - 1]);
        let mut buf = vec![0_u8; 320 * 2];
        stage.fill_pcm_bytes(320, &mut cons, &stats, &mut buf);
        assert!(decode_le(&buf).iter().all(|&s| s == 0));

        // Crossing threshold starts smooth fade-in, then bit-exact passthrough.
        prod.push_slice(&vec![10_000_i16; 200]);
        stage.fill_pcm_bytes(320, &mut cons, &stats, &mut buf);
        let out = decode_le(&buf);
        assert_eq!(out[0], 0);
        assert!(out[FADE_SAMPLES / 2] > 4_000 && out[FADE_SAMPLES / 2] < 6_000);
        assert_eq!(out[FADE_SAMPLES], 10_000);
        assert_eq!(out[319], 10_000);
        assert_eq!(stats.take_counts(), (0, 0));
    }

    #[test]
    fn underrun_fades_out_without_hard_step_and_rebuffers_cleanly() {
        let rb = HeapRb::<i16>::new(4096);
        let (mut prod, mut cons) = rb.split();
        let stats = MicStats::default();
        stats.begin_capture();
        let mut stage = MicOutputStage::new();

        prod.push_slice(&vec![12_000_i16; INITIAL_PREBUFFER_SAMPLES]);
        let mut buf = vec![0_u8; (INITIAL_PREBUFFER_SAMPLES + FADE_SAMPLES + 32) * 2];
        stage.fill_pcm_bytes(
            INITIAL_PREBUFFER_SAMPLES + FADE_SAMPLES + 32,
            &mut cons,
            &stats,
            &mut buf,
        );
        let out = decode_le(&buf);
        // No hard step > 400 at underrun boundary (12000 / 48 = 250 per sample).
        for win in out[FADE_SAMPLES..].windows(2) {
            assert!(
                (i32::from(win[1]) - i32::from(win[0])).abs() <= 300,
                "hard discontinuity found: {win:?}"
            );
        }
        assert_eq!(out[INITIAL_PREBUFFER_SAMPLES + FADE_SAMPLES - 1], 0);
        assert_eq!(stats.take_counts(), (1, 0));

        // Refilling to REBUFFER_SAMPLES resumes cleanly.
        prod.push_slice(&vec![8_000_i16; REBUFFER_SAMPLES]);
        let mut resume_buf = vec![0_u8; 100 * 2];
        stage.fill_pcm_bytes(100, &mut cons, &stats, &mut resume_buf);
        let resumed = decode_le(&resume_buf);
        assert_eq!(resumed[0], 0);
        assert_eq!(resumed[FADE_SAMPLES], 8_000);
    }

    #[test]
    fn stopping_capture_drains_remaining_tail_without_counting_underrun() {
        let rb = HeapRb::<i16>::new(4096);
        let (mut prod, mut cons) = rb.split();
        let stats = MicStats::default();
        stats.begin_capture();
        let mut stage = MicOutputStage::new();

        // Short tap smaller than prebuffer, then release immediately.
        prod.push_slice(&vec![6_000_i16; 120]);
        stats.end_capture();

        let mut buf = vec![0_u8; 240 * 2];
        stage.fill_pcm_bytes(240, &mut cons, &stats, &mut buf);
        let out = decode_le(&buf);
        assert_eq!(out[FADE_SAMPLES], 6_000);
        assert_eq!(out[120 + FADE_SAMPLES - 1], 0);
        assert_eq!(stats.take_counts(), (0, 0));
    }
}
