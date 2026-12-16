//! Dedicated PipeWire OS thread exposing a persistent `Audio/Source` virtual
//! microphone (`16kHz / mono / S16_LE`) fed via a lock-free ring buffer.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pipewire::spa::pod::Pod;
use pipewire::stream::{StreamBox, StreamFlags};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use thiserror::Error;
use tracing::{error, info, warn};
use vinput_remote_core::profile::InstanceId;

/// Fixed virtual microphone sample rate (16 kHz mono S16LE).
pub const VIRTUAL_MIC_SAMPLE_RATE: u32 = 16_000;
const RING_CAPACITY_SAMPLES: usize = 16_000; // 1.0s jitter buffer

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
        self.arbiter.try_acquire(instance)
    }

    /// Release audio ownership for `instance`.
    pub fn release(&self, instance: &InstanceId) {
        self.arbiter.release(instance);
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
        prod.push_slice(samples)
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

        let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let name = node_name.to_owned();
        let desc = node_description.to_owned();

        let join_handle =
            thread::Builder::new()
                .name("pw-virtual-mic".into())
                .spawn(move || {
                    if let Err(err) = run_pipewire_loop(&name, &desc, cons, quit_rx, &ready_tx) {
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

    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(|_, (), old, new| {
            info!("PipeWire virtual mic state: {old:?} -> {new:?}");
        })
        .process(move |stream, ()| {
            fill_audio_buffer(stream, &mut consumer);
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

fn fill_audio_buffer(stream: &pipewire::stream::Stream, consumer: &mut HeapCons<i16>) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let Some(slice) = data.data() else {
        return;
    };

    let max_frames = slice.len() / std::mem::size_of::<i16>();
    let frames = max_frames.min(320); // 20ms @ 16kHz
    for i in 0..frames {
        let sample = consumer.try_pop().unwrap_or(0);
        let bytes = sample.to_le_bytes();
        slice[i * 2] = bytes[0];
        slice[i * 2 + 1] = bytes[1];
    }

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
