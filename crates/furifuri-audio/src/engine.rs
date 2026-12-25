//! Production local audio engine owning `cpal` I/O, lock-free playback buffering,
//! pure-Rust `sonora` AEC3 processing, 25 Hz metering, consumer-side playback cursor
//! tracking, automatic idle output release, external media probing, and device hot-swap.
//!
//! Key invariants:
//! 1. Idle zero-capture: constructing [`AudioEngine`] never opens a microphone stream.
//! 2. Real-time callback safety: `cpal` input/output callbacks perform zero heap
//!    allocations and zero blocking locks.
//! 3. Data-plane isolation: processed 16 kHz mono PCM frames stay strictly inside Rust;
//!    only 20–30 Hz [`AudioMeterSnapshot`] updates cross into UI subscribers.
//! 4. Instant playback interrupt: `clear_playback()` discards queued samples in O(1)
//!    via an atomic watermark (`<= 10 ms` target including hardware buffer period).
//! 5. Consumer-side progress: `playback_cursor()` derives `played_ms` strictly from
//!    `RingControl::effective_read_cursor()`, never from producer enqueue timing.

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, SampleFormat, Stream, StreamConfig as CpalStreamConfig};
use furifuri_core::{AudioTransport, FollowUpEnvironment, MediaActivity};

use crate::aec::{AecConfig, AecProcessor, compute_rms};
use crate::device_monitor::{DefaultDeviceMonitor, DeviceMonitorEvent};
use crate::error::AudioError;
use crate::media_probe;
use crate::meter::{MeterBus, MeterDownsampler, MeterSubscription};
use crate::playback_tracker::{
    EarconKind, PlaybackCursor, PlaybackTag, SegmentPlaybackTracker, synthesize_earcon_pcm,
};
use crate::resampler::MonoResampler;
use crate::ring_buffer::{RingConsumer, RingControl, RingProducer, spsc_ring};
use crate::transport::{detect_device_transport, is_bluetooth_transport};
use crate::types::{
    AudioDeviceInfo, AudioDeviceKind, AudioDeviceList, AudioMeterSnapshot, CAPTURE_FRAME_SAMPLES,
    CAPTURE_SAMPLE_RATE_HZ, CaptureConfig, CaptureFrame, CaptureStartReport, CaptureStopReport,
    DEFAULT_DECLICK_FADE_MS, DEFAULT_IDLE_OUTPUT_RELEASE_MS, DEFAULT_METER_INTERVAL_MS,
    PlaybackClearReport, f32_to_i16,
};

/// Playback ring capacity in mono samples (~5.46 seconds at 48 kHz, rounded to 262,144).
const PLAYBACK_RING_SAMPLES: usize = 262_144;

/// Raw capture ring capacity (~1 second at 48 kHz mono, rounded to 65,536).
const CAPTURE_RING_SAMPLES: usize = 65_536;

/// Render-reference ring capacity (~1 second at 48 kHz mono, rounded to 65,536).
const RENDER_REF_RING_SAMPLES: usize = 65_536;

/// Upper bound on queued 16 kHz mono render-reference samples (200 ms = 20 frames)
/// to prevent unbounded growth under heterogeneous clock drift or bursty output callbacks.
const MAX_REF_16K_SAMPLES: usize = CAPTURE_FRAME_SAMPLES * 20;

/// Stack-allocated chunk size used inside real-time `cpal` callbacks (zero heap alloc).
const RT_STACK_CHUNK: usize = 256;

/// Sleep interval used between backpressure retries in blocking segment writes.
const BACKPRESSURE_POLL_INTERVAL: Duration = Duration::from_millis(4);

/// Maximum wait budget for atomic whole-earcon writes after a full-ring `clear_playback()`.
const EARCON_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(80);

/// Poll interval while waiting for the next audio callback to free ring space for an earcon.
const EARCON_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Internal Rust-only callback receiving cleaned 10 ms 16 kHz mono PCM frames.
pub type CaptureFrameSink = Arc<dyn Fn(&CaptureFrame) + Send + Sync + 'static>;

/// Engine configuration options.
#[derive(Debug, Clone)]
pub struct AudioEngineOptions {
    /// Meter emission cadence in ms (clamped to 33–50 ms -> 20–30 Hz).
    pub meter_interval_ms: u64,
    /// Enable OS default-device hot-swap and removal listener.
    pub enable_device_monitor: bool,
    /// Idle duration in milliseconds before automatically releasing an open output stream
    /// once playback has drained (`0` disables automatic idle release; default `3_000` ms).
    pub idle_output_release_ms: u64,
    /// Streaming downlink playout jitter pre-roll watermark in milliseconds (defaults to `0` ms
    /// so standard Cascade TTS / short clips never stall; Live sessions explicitly enable
    /// [`DEFAULT_PLAYOUT_JITTER_MS`] (`70` ms) via [`AudioEngine::set_playout_jitter_ms`]).
    pub playout_jitter_ms: u64,
    /// Internal test mode: simulate a host with zero audio input/output devices.
    pub(crate) simulate_no_devices: bool,
    /// Internal test hook: provide a deterministic virtual output ring without OS audio I/O.
    pub(crate) virtual_output: Option<VirtualOutputConfig>,
}

#[derive(Clone)]
pub(crate) struct VirtualOutputConfig {
    pub(crate) sample_rate_hz: u32,
    pub(crate) ring_capacity: usize,
    pub(crate) consumer_slot: Arc<Mutex<Option<RingConsumer>>>,
    pub(crate) rebuilds: Arc<AtomicU64>,
}

impl std::fmt::Debug for VirtualOutputConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualOutputConfig")
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("ring_capacity", &self.ring_capacity)
            .finish()
    }
}

/// Deterministic test handle for draining a virtual playback ring without OS audio hardware.
#[doc(hidden)]
pub struct VirtualPlaybackHandle {
    consumer_slot: Arc<Mutex<Option<RingConsumer>>>,
    shared: Arc<SharedState>,
}

impl VirtualPlaybackHandle {
    /// Pops up to `max_samples` from the virtual playback ring and clears `playing` when empty.
    pub fn drain_samples(&self, max_samples: usize) -> usize {
        if max_samples == 0 {
            return 0;
        }
        let mut buf = vec![0.0f32; max_samples];
        let mut guard = self
            .consumer_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(consumer) = guard.as_mut() else {
            self.shared.playing.store(false, Ordering::Release);
            return 0;
        };
        let popped = consumer.pop_slice(&mut buf);
        if consumer.occupied_len() == 0 {
            self.shared.playing.store(false, Ordering::Release);
        }
        popped
    }

    /// Drains all currently queued samples from the virtual playback ring.
    pub fn drain_all(&self) -> usize {
        let mut total = 0usize;
        loop {
            let n = self.drain_samples(4096);
            total = total.saturating_add(n);
            if n < 4096 {
                break;
            }
        }
        total
    }

    /// Returns the number of times `AudioEngine::flush_playback()` has been invoked.
    pub fn flush_seq(&self) -> u64 {
        self.shared.playout_flush_seq.load(Ordering::Acquire)
    }
}

impl Default for AudioEngineOptions {
    fn default() -> Self {
        Self {
            meter_interval_ms: DEFAULT_METER_INTERVAL_MS,
            enable_device_monitor: true,
            idle_output_release_ms: DEFAULT_IDLE_OUTPUT_RELEASE_MS,
            playout_jitter_ms: 0,
            simulate_no_devices: false,
            virtual_output: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushMode {
    /// Non-blocking single attempt (writes as much as currently fits).
    BestEffort,
    /// Atomic chunk check: verifies `producer.free_len()` BEFORE resampling so
    /// no samples are dropped or double-resampled on backpressure.
    AllOrBackpressure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    Written(usize),
    Backpressure,
    Cancelled,
}

enum ControlCommand {
    ListDevices(mpsc::Sender<Result<AudioDeviceList, AudioError>>),
    StartCapture {
        config: CaptureConfig,
        reply: mpsc::Sender<Result<CaptureStartReport, AudioError>>,
    },
    StopCapture {
        reply: mpsc::Sender<CaptureStopReport>,
    },
    PushPlayback {
        samples: Vec<f32>,
        sample_rate_hz: u32,
        channels: u16,
        epoch: u64,
        tag: PlaybackTag,
        mode: PushMode,
        reply: mpsc::Sender<Result<PushOutcome, AudioError>>,
    },
    DefaultDeviceChanged(AudioDeviceKind),
    DevicesChanged(Option<AudioDeviceKind>),
    SetPlaybackKeepalive(bool),
    Shutdown,
}

#[inline]
fn encode_transport(t: AudioTransport) -> u8 {
    match t {
        AudioTransport::Unknown => 0,
        AudioTransport::BuiltIn => 1,
        AudioTransport::Usb => 2,
        AudioTransport::Bluetooth => 3,
        AudioTransport::Other => 4,
    }
}

#[inline]
fn decode_transport(v: u8) -> AudioTransport {
    match v {
        1 => AudioTransport::BuiltIn,
        2 => AudioTransport::Usb,
        3 => AudioTransport::Bluetooth,
        4 => AudioTransport::Other,
        _ => AudioTransport::Unknown,
    }
}

/// Authoritative control-plane playback state guarded by a single lock.
///
/// Real-time `cpal` output callbacks never acquire this lock; unifying `epoch`,
/// `RingControl`, and `SegmentPlaybackTracker` ensures `clear_playback()`,
/// `playback_cursor()`, `release_active_playback()`, `push_playback_samples_for_epoch()`,
/// and new-stream attachment are mutually atomic.
struct PlaybackControlState {
    epoch: u64,
    ctrl: Option<RingControl>,
    tracker: SegmentPlaybackTracker,
}

impl PlaybackControlState {
    fn new() -> Self {
        Self {
            epoch: 0,
            ctrl: None,
            tracker: SegmentPlaybackTracker::new(),
        }
    }
}

struct SharedState {
    capturing: AtomicBool,
    playing: AtomicBool,
    output_stream_open: AtomicBool,
    /// Suppresses idle output stream release while full-duplex Live AEC3 requires a steady render reference.
    playback_keepalive: AtomicBool,
    /// Lock-free mirror of `playback.epoch` for fast pre-checks; always updated under `playback`.
    playback_epoch: AtomicU64,
    /// Playout jitter pre-roll target in milliseconds (read lock-free in real-time output callback).
    playout_jitter_ms: AtomicU64,
    /// Monotonic flush counter bumped by `flush_playback()` to release sub-watermark tails immediately.
    playout_flush_seq: AtomicU64,
    out_rms_bits: AtomicU32,
    output_rate_hz: AtomicU32,
    hotswap_rebuilds: AtomicU64,
    active_capture_transport: AtomicU8,
    playback: Mutex<PlaybackControlState>,
    capture_sink: Mutex<Option<CaptureFrameSink>>,
    mock_media_activity: Mutex<Option<MediaActivity>>,
    meter_bus: MeterBus,
}

impl SharedState {
    fn new(default_mock_media: Option<MediaActivity>, playout_jitter_ms: u64) -> Self {
        Self {
            capturing: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            output_stream_open: AtomicBool::new(false),
            playback_keepalive: AtomicBool::new(false),
            playback_epoch: AtomicU64::new(0),
            playout_jitter_ms: AtomicU64::new(playout_jitter_ms.min(500)),
            playout_flush_seq: AtomicU64::new(0),
            out_rms_bits: AtomicU32::new(0),
            output_rate_hz: AtomicU32::new(48_000),
            hotswap_rebuilds: AtomicU64::new(0),
            active_capture_transport: AtomicU8::new(encode_transport(AudioTransport::Unknown)),
            playback: Mutex::new(PlaybackControlState::new()),
            capture_sink: Mutex::new(None),
            mock_media_activity: Mutex::new(default_mock_media),
            meter_bus: MeterBus::new(),
        }
    }

    fn current_out_rms(&self) -> f32 {
        f32::from_bits(self.out_rms_bits.load(Ordering::Relaxed))
    }

    fn set_out_rms(&self, rms: f32) {
        self.out_rms_bits
            .store(rms.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn active_capture_transport(&self) -> AudioTransport {
        decode_transport(self.active_capture_transport.load(Ordering::Acquire))
    }

    fn set_active_capture_transport(&self, transport: AudioTransport) {
        self.active_capture_transport
            .store(encode_transport(transport), Ordering::Release);
    }
}

struct ActiveCapture {
    config: CaptureConfig,
    active_device_id: String,
    _stream: Stream,
    stop_flag: Arc<AtomicBool>,
    dsp_thread: Option<JoinHandle<()>>,
    /// Keeps the capture-side render reference consumer connected when output restarts.
    render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>>,
}

impl ActiveCapture {
    fn stop(mut self) {
        // Drop the `cpal` input stream immediately so hardware / privacy light / Bluetooth HFP
        // is released before waiting on the DSP worker join.
        drop(self._stream);
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut guard) = self.render_ref_prod_slot.lock() {
            *guard = None;
        }
        if let Some(handle) = self.dsp_thread.take() {
            let _ = handle.join();
        }
    }
}

struct ActivePlayback {
    _stream: Option<Stream>,
    active_device_id: String,
    producer: RingProducer,
    resampler: Option<MonoResampler>,
    native_rate_hz: u32,
    last_epoch: u64,
}

/// Thread-safe handle to Furifuri's local audio graph.
///
/// Safe to hold in a `OnceLock<AudioEngine>` and share across NSH bridge calls.
pub struct AudioEngine {
    cmd_tx: Mutex<mpsc::Sender<ControlCommand>>,
    shared: Arc<SharedState>,
    monitor_backend: &'static str,
    monitor: Mutex<Option<DefaultDeviceMonitor>>,
    control_thread: Mutex<Option<JoinHandle<()>>>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<AudioEngine>;
};

impl AudioEngine {
    /// Creates a new idle audio engine. Does NOT open any microphone or speaker stream.
    pub fn new() -> Self {
        Self::with_options(AudioEngineOptions::default())
    }

    /// Creates a new audio engine with explicit options.
    pub fn with_options(options: AudioEngineOptions) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let default_mock_media = if options.simulate_no_devices {
            Some(MediaActivity::Inactive)
        } else {
            None
        };
        let shared = Arc::new(SharedState::new(
            default_mock_media,
            options.playout_jitter_ms,
        ));

        let monitor = if options.enable_device_monitor && !options.simulate_no_devices {
            let tx = cmd_tx.clone();
            Some(DefaultDeviceMonitor::start_with_events(Box::new(
                move |event| match event {
                    DeviceMonitorEvent::DefaultChanged(kind) => {
                        let _ = tx.send(ControlCommand::DefaultDeviceChanged(kind));
                    }
                    DeviceMonitorEvent::DevicesChanged(kind) => {
                        let _ = tx.send(ControlCommand::DevicesChanged(kind));
                    }
                },
            )))
        } else {
            None
        };
        let monitor_backend = monitor
            .as_ref()
            .map_or("disabled", DefaultDeviceMonitor::backend_name);

        let thread_shared = Arc::clone(&shared);
        let control_thread = thread::Builder::new()
            .name("furifuri-audio-ctrl".to_owned())
            .spawn(move || {
                run_control_loop(cmd_rx, thread_shared, options);
            })
            .expect("spawn furifuri-audio control thread");

        Self {
            cmd_tx: Mutex::new(cmd_tx),
            shared,
            monitor_backend,
            monitor: Mutex::new(monitor),
            control_thread: Mutex::new(Some(control_thread)),
        }
    }

    fn send_command(&self, cmd: ControlCommand) -> Result<(), AudioError> {
        self.cmd_tx
            .lock()
            .map_err(|_| AudioError::EngineClosed)?
            .send(cmd)
            .map_err(|_| AudioError::EngineClosed)
    }

    /// Creates an engine simulating a host with zero audio devices (for deterministic Gate A tests).
    #[doc(hidden)]
    pub fn with_no_devices_for_test() -> Self {
        Self::with_options(AudioEngineOptions {
            meter_interval_ms: DEFAULT_METER_INTERVAL_MS,
            enable_device_monitor: false,
            idle_output_release_ms: DEFAULT_IDLE_OUTPUT_RELEASE_MS,
            playout_jitter_ms: 0,
            simulate_no_devices: true,
            virtual_output: None,
        })
    }

    /// Creates an engine backed by a deterministic virtual playback ring without OS audio I/O
    /// (for cross-crate tests verifying playback drain alignment and `clear_playback()`).
    #[doc(hidden)]
    pub fn with_virtual_output_for_test(
        sample_rate_hz: u32,
        ring_capacity: usize,
    ) -> (Self, VirtualPlaybackHandle) {
        let consumer_slot = Arc::new(Mutex::new(None));
        let rebuilds = Arc::new(AtomicU64::new(0));
        let engine = Self::with_options(AudioEngineOptions {
            meter_interval_ms: DEFAULT_METER_INTERVAL_MS,
            enable_device_monitor: false,
            idle_output_release_ms: 0,
            playout_jitter_ms: 0,
            simulate_no_devices: true,
            virtual_output: Some(VirtualOutputConfig {
                sample_rate_hz,
                ring_capacity,
                consumer_slot: Arc::clone(&consumer_slot),
                rebuilds,
            }),
        });
        let handle = VirtualPlaybackHandle {
            consumer_slot,
            shared: Arc::clone(&engine.shared),
        };
        (engine, handle)
    }

    /// Name of the active OS default-device monitor backend.
    pub fn device_monitor_backend(&self) -> &'static str {
        self.monitor_backend
    }

    /// Returns whether a microphone capture stream is currently active.
    pub fn is_capturing(&self) -> bool {
        self.shared.capturing.load(Ordering::Acquire)
    }

    /// Returns whether audio playback is currently active.
    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
    }

    /// Returns whether an OS output stream is currently open (becomes `false` after idle release).
    pub fn is_output_stream_open(&self) -> bool {
        self.shared.output_stream_open.load(Ordering::Acquire)
    }

    /// Enables or disables AEC3 full-duplex playback output stream keepalive.
    ///
    /// When `enabled == true`, suppresses `DEFAULT_IDLE_OUTPUT_RELEASE_MS` (3000ms) idle output
    /// release and keeps the `cpal` output stream & `sonora` AEC3 render reference converged
    /// across turns. When `enabled == false`, immediately restores normal idle output release.
    pub fn set_playback_keepalive(&self, enabled: bool) {
        self.shared
            .playback_keepalive
            .store(enabled, Ordering::Release);
        let _ = self.send_command(ControlCommand::SetPlaybackKeepalive(enabled));
    }

    /// Returns whether AEC3 playback output stream keepalive is currently active.
    pub fn is_playback_keepalive(&self) -> bool {
        self.shared.playback_keepalive.load(Ordering::Acquire)
    }

    /// Configures the streaming downlink playout jitter pre-roll watermark in milliseconds
    /// (clamped to `0..=500`, default `0` ms for Cascade; Live enables `70` ms while active).
    pub fn set_playout_jitter_ms(&self, ms: u64) {
        self.shared
            .playout_jitter_ms
            .store(ms.min(500), Ordering::Release);
    }

    /// Returns the configured streaming playout jitter pre-roll watermark in milliseconds.
    pub fn playout_jitter_ms(&self) -> u64 {
        self.shared.playout_jitter_ms.load(Ordering::Acquire)
    }

    /// Immediately releases any queued samples currently held below the playout jitter pre-roll
    /// watermark (e.g. on Live `turnComplete` or short earcon chimes).
    pub fn flush_playback(&self) {
        self.shared
            .playout_flush_seq
            .fetch_add(1, Ordering::AcqRel);
    }

    /// Returns the current monotonic playback epoch (incremented on every `clear_playback()`).
    pub fn playback_epoch(&self) -> u64 {
        self.shared.playback_epoch.load(Ordering::Acquire)
    }

    /// Number of successful default-device hot-swap stream rebuilds observed.
    pub fn hotswap_rebuild_count(&self) -> u64 {
        self.shared.hotswap_rebuilds.load(Ordering::Acquire)
    }

    /// Registers or clears an internal Rust-only consumer for cleaned 10 ms 16 kHz mono PCM frames.
    pub fn set_capture_frame_sink(&self, sink: Option<CaptureFrameSink>) {
        if let Ok(mut guard) = self.shared.capture_sink.lock() {
            *guard = sink;
        }
    }

    /// Invokes the currently registered [`CaptureFrameSink`] directly with a synthetic
    /// 10 ms frame (enabling deterministic end-to-end verification of lock-free
    /// `CaptureFrameSink` gating without real OS microphone hardware).
    #[doc(hidden)]
    pub fn dispatch_capture_frame(&self, frame: &CaptureFrame) {
        let sink = self
            .shared
            .capture_sink
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if let Some(sink) = sink {
            sink(frame);
        }
    }

    /// Reads the latest 20–30 Hz audio meter snapshot.
    pub fn meter_snapshot(&self) -> AudioMeterSnapshot {
        self.shared.meter_bus.latest()
    }

    /// Creates an async Waker-driven subscription to 20–30 Hz meter snapshots.
    pub fn subscribe_meters(&self) -> MeterSubscription {
        self.shared.meter_bus.subscribe()
    }

    /// Enumerates all available host input and output devices (including physical transport type).
    pub fn list_devices(&self) -> Result<AudioDeviceList, AudioError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::ListDevices(reply_tx))?;
        reply_rx.recv().map_err(|_| AudioError::EngineClosed)?
    }

    /// Returns the physical [`AudioTransport`] of the current system default input device.
    pub fn default_input_transport(&self) -> AudioTransport {
        self.list_devices()
            .ok()
            .and_then(|list| list.inputs.into_iter().find(|d| d.is_default))
            .map_or(AudioTransport::Unknown, |d| d.transport)
    }

    /// Returns the physical [`AudioTransport`] of the current system default output device.
    pub fn default_output_transport(&self) -> AudioTransport {
        self.list_devices()
            .ok()
            .and_then(|list| list.outputs.into_iter().find(|d| d.is_default))
            .map_or(AudioTransport::Unknown, |d| d.transport)
    }

    /// Returns the [`AudioTransport`] of the effective capture endpoint:
    /// - If capture is currently running, returns the active capture device's transport;
    /// - Otherwise, if `configured_device_id` is non-empty, resolves that input device;
    /// - Otherwise, resolves the current system default input device.
    pub fn active_or_default_input_transport(
        &self,
        configured_device_id: Option<&str>,
    ) -> AudioTransport {
        if self.is_capturing() {
            let active = self.shared.active_capture_transport();
            if active != AudioTransport::Unknown {
                return active;
            }
        }
        let Ok(list) = self.list_devices() else {
            return AudioTransport::Unknown;
        };
        if let Some(target) = configured_device_id.filter(|s| !s.trim().is_empty()) {
            return list
                .inputs
                .into_iter()
                .find(|d| d.id == target || d.name == target)
                .map_or(AudioTransport::Unknown, |d| d.transport);
        }
        list.inputs
            .into_iter()
            .find(|d| d.is_default)
            .map_or(AudioTransport::Unknown, |d| d.transport)
    }

    /// Returns `true` only when the effective **capture (microphone)** endpoint is Bluetooth.
    ///
    /// A Bluetooth output paired with a built-in/USB microphone returns `false` so
    /// post-speech follow-up listening remains available without triggering HFP.
    pub fn is_effective_input_bluetooth(&self, configured_device_id: Option<&str>) -> bool {
        is_bluetooth_transport(self.active_or_default_input_transport(configured_device_id))
    }

    /// Probes whether another process is currently playing system media (best-effort).
    pub fn probe_external_media(&self) -> MediaActivity {
        if let Ok(guard) = self.shared.mock_media_activity.lock()
            && let Some(mock) = *guard
        {
            return mock;
        }
        media_probe::probe_external_media(self.is_output_stream_open())
    }

    /// Configures a deterministic [`MediaActivity`] override for tests (`None` restores live probe).
    pub fn set_mock_media_activity(&self, activity: Option<MediaActivity>) {
        if let Ok(mut guard) = self.shared.mock_media_activity.lock() {
            *guard = activity;
        }
    }

    /// Captures a full [`FollowUpEnvironment`] snapshot (input/output transports, external
    /// media activity, and optional `last_ptt_rms`) for post-speech follow-up gating.
    pub fn follow_up_environment(
        &self,
        configured_input_device_id: Option<&str>,
        last_ptt_rms: Option<f32>,
    ) -> FollowUpEnvironment {
        let list = self.list_devices().ok();
        let input_transport = if self.is_capturing() {
            let active = self.shared.active_capture_transport();
            if active != AudioTransport::Unknown {
                active
            } else {
                resolve_input_transport_from_list(list.as_ref(), configured_input_device_id)
            }
        } else {
            resolve_input_transport_from_list(list.as_ref(), configured_input_device_id)
        };
        let output_transport = list
            .as_ref()
            .and_then(|l| l.outputs.iter().find(|d| d.is_default))
            .map_or(AudioTransport::Unknown, |d| d.transport);

        FollowUpEnvironment {
            input_transport,
            output_transport,
            media_activity: self.probe_external_media(),
            last_ptt_rms,
        }
    }

    /// Returns the consumer-aligned [`PlaybackCursor`] resolved atomically from
    /// `(epoch, RingControl::effective_read_cursor(), SegmentPlaybackTracker)`.
    pub fn playback_cursor(&self) -> PlaybackCursor {
        let Ok(mut state) = self.shared.playback.lock() else {
            let epoch = self.shared.playback_epoch.load(Ordering::Acquire);
            return PlaybackCursor {
                epoch,
                segment_id: None,
                played_ms: 0,
                is_playing: self.shared.playing.load(Ordering::Acquire),
                completed_segment_ids: Vec::new(),
            };
        };
        let epoch = state.epoch;
        let (effective_read, ring_has_audio) = state
            .ctrl
            .as_ref()
            .map_or((0, false), |ctrl| (ctrl.effective_read_cursor(), !ctrl.is_empty()));
        let is_playing = self.shared.playing.load(Ordering::Acquire) || ring_has_audio;
        state.tracker.resolve(epoch, effective_read, is_playing)
    }

    /// Explicitly opens a non-VoIP `cpal` microphone stream and starts the 16 kHz AEC3 capture loop.
    pub fn start_capture(&self, config: CaptureConfig) -> Result<CaptureStartReport, AudioError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::StartCapture {
            config,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| AudioError::EngineClosed)?
    }

    /// Immediately stops capture and releases the input device.
    pub fn stop_capture(&self) -> CaptureStopReport {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .send_command(ControlCommand::StopCapture { reply: reply_tx })
            .is_err()
        {
            return CaptureStopReport {
                was_capturing: false,
                close_ms: 0.0,
            };
        }
        reply_rx.recv().unwrap_or(CaptureStopReport {
            was_capturing: false,
            close_ms: 0.0,
        })
    }

    /// Streams untagged/diagnostic PCM samples (e.g. `24 kHz` or `48 kHz`) into the lock-free
    /// playback ring buffer and returns the actual number of native-rate mono samples written.
    ///
    /// Samples written via this method are tagged as [`PlaybackTag::Earcon`] so diagnostic
    /// tones never pollute [`SegmentPlaybackTracker`].
    pub fn push_playback_pcm(
        &self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
    ) -> Result<usize, AudioError> {
        let epoch = self.shared.playback_epoch.load(Ordering::Acquire);
        match self.push_playback_pcm_tagged(
            samples,
            sample_rate_hz,
            channels,
            epoch,
            PlaybackTag::Earcon,
        ) {
            Ok(written) => Ok(written),
            Err(AudioError::PlaybackCancelled) => Ok(0),
            Err(err) => Err(err),
        }
    }

    /// Non-blocking single push of PCM samples tagged with `epoch` and [`PlaybackTag`].
    ///
    /// Returns `Err(AudioError::PlaybackCancelled)` if `epoch` has already been superseded
    /// by [`Self::clear_playback`].
    pub fn push_playback_pcm_tagged(
        &self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
        epoch: u64,
        tag: PlaybackTag,
    ) -> Result<usize, AudioError> {
        if sample_rate_hz == 0 || channels == 0 {
            return Err(AudioError::InvalidConfig(
                "sample_rate_hz and channels must be non-zero".to_owned(),
            ));
        }
        if samples.is_empty() {
            return Ok(0);
        }
        if self.shared.playback_epoch.load(Ordering::Acquire) != epoch {
            return Err(AudioError::PlaybackCancelled);
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::PushPlayback {
            samples: samples.to_vec(),
            sample_rate_hz,
            channels,
            epoch,
            tag,
            mode: PushMode::BestEffort,
            reply: reply_tx,
        })?;
        match reply_rx.recv().map_err(|_| AudioError::EngineClosed)?? {
            PushOutcome::Written(n) => Ok(n),
            PushOutcome::Backpressure => Ok(0),
            PushOutcome::Cancelled => Err(AudioError::PlaybackCancelled),
        }
    }

    /// Backpressure-friendly blocking write for arbitrarily long PCM buffers (including
    /// buffers exceeding the 5.46 s ring capacity).
    ///
    /// Writes in small chunks (~50 ms) without blocking the audio control thread and without
    /// truncating or double-resampling on backpressure. Aborts promptly with
    /// `Err(AudioError::PlaybackCancelled)` whenever `cancel` fires or `epoch` becomes stale.
    pub fn push_playback_pcm_blocking(
        &self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
        epoch: u64,
        tag: PlaybackTag,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize, AudioError> {
        if sample_rate_hz == 0 || channels == 0 {
            return Err(AudioError::InvalidConfig(
                "sample_rate_hz and channels must be non-zero".to_owned(),
            ));
        }
        if samples.is_empty() {
            return Ok(0);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Acquire))
            || self.shared.playback_epoch.load(Ordering::Acquire) != epoch
        {
            return Err(AudioError::PlaybackCancelled);
        }

        let ch = channels as usize;
        // Align input to complete frames.
        let aligned_len = (samples.len() / ch) * ch;
        if aligned_len == 0 {
            return Ok(0);
        }
        // ~50 ms per chunk keeps control-thread commands responsive and avoids truncation even
        // when the ring is nearly full.
        let chunk_frames = ((sample_rate_hz as usize) / 20).clamp(128, 2_400);
        let chunk_samples = chunk_frames * ch;

        let mut total_written = 0usize;
        for chunk in samples[..aligned_len].chunks(chunk_samples) {
            loop {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                    || self.shared.playback_epoch.load(Ordering::Acquire) != epoch
                {
                    return Err(AudioError::PlaybackCancelled);
                }

                let (reply_tx, reply_rx) = mpsc::channel();
                self.send_command(ControlCommand::PushPlayback {
                    samples: chunk.to_vec(),
                    sample_rate_hz,
                    channels,
                    epoch,
                    tag: tag.clone(),
                    mode: PushMode::AllOrBackpressure,
                    reply: reply_tx,
                })?;

                match reply_rx.recv().map_err(|_| AudioError::EngineClosed)?? {
                    PushOutcome::Written(n) => {
                        total_written = total_written.saturating_add(n);
                        break;
                    }
                    PushOutcome::Backpressure => {
                        if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                            || self.shared.playback_epoch.load(Ordering::Acquire) != epoch
                        {
                            return Err(AudioError::PlaybackCancelled);
                        }
                        thread::sleep(BACKPRESSURE_POLL_INTERVAL);
                    }
                    PushOutcome::Cancelled => {
                        return Err(AudioError::PlaybackCancelled);
                    }
                }
            }
        }

        Ok(total_written)
    }

    /// Convenience wrapper around [`Self::push_playback_pcm_blocking`] for [`PlaybackTag::Speech`].
    pub fn push_segment_pcm_blocking(
        &self,
        segment_id: impl Into<String>,
        epoch: u64,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
        cancel: &AtomicBool,
    ) -> Result<usize, AudioError> {
        self.push_playback_pcm_blocking(
            samples,
            sample_rate_hz,
            channels,
            epoch,
            PlaybackTag::Speech {
                segment_id: segment_id.into(),
            },
            Some(cancel),
        )
    }

    /// Plays a built-in dual-frequency enveloped PTT earcon tagged as [`PlaybackTag::Earcon`].
    ///
    /// Uses atomic whole-earcon space checking with a short bounded backpressure wait
    /// (`<= 80 ms`) so an earcon triggered immediately after a full-ring `clear_playback()`
    /// waits one output callback period for `read_pos` to reclaim space instead of writing
    /// a truncated half-envelope click/pop. If the device remains stalled past the timeout,
    /// cleanly skips playback (`Ok(0)`) without writing partial audio.
    ///
    /// Flows through the playback ring and AEC3 render reference stream, while never
    /// entering [`SegmentPlaybackTracker`] or polluting [`Self::playback_cursor`].
    pub fn play_earcon(&self, kind: EarconKind) -> Result<usize, AudioError> {
        let rate = 24_000u32;
        let pcm = synthesize_earcon_pcm(kind, rate);
        let epoch = self.shared.playback_epoch.load(Ordering::Acquire);
        let deadline = Instant::now() + EARCON_BACKPRESSURE_TIMEOUT;

        loop {
            if self.shared.playback_epoch.load(Ordering::Acquire) != epoch {
                return Err(AudioError::PlaybackCancelled);
            }

            let (reply_tx, reply_rx) = mpsc::channel();
            self.send_command(ControlCommand::PushPlayback {
                samples: pcm.clone(),
                sample_rate_hz: rate,
                channels: 1,
                epoch,
                tag: PlaybackTag::Earcon,
                mode: PushMode::AllOrBackpressure,
                reply: reply_tx,
            })?;

            match reply_rx.recv().map_err(|_| AudioError::EngineClosed)?? {
                PushOutcome::Written(n) => {
                    if n > 0 {
                        self.flush_playback();
                    }
                    return Ok(n);
                }
                PushOutcome::Cancelled => return Err(AudioError::PlaybackCancelled),
                PushOutcome::Backpressure => {
                    let now = Instant::now();
                    if now >= deadline {
                        // Cleanly drop rather than emitting a truncated half-envelope click.
                        return Ok(0);
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(EARCON_POLL_INTERVAL.min(remaining));
                }
            }
        }
    }

    /// Generates and queues a clean diagnostic sine wave (defaulting to 24 kHz mono) for playback testing.
    pub fn play_test_tone(
        &self,
        freq_hz: f32,
        duration_ms: u32,
        sample_rate_hz: u32,
        amplitude: f32,
    ) -> Result<usize, AudioError> {
        let rate = if sample_rate_hz == 0 {
            24_000
        } else {
            sample_rate_hz
        };
        let duration_ms = duration_ms.clamp(20, 3_500);
        let freq = freq_hz.clamp(80.0, 4_000.0);
        let amp = amplitude.clamp(0.01, 0.5);

        let total_samples = ((rate as u64 * duration_ms as u64) / 1000) as usize;
        let fade_samples = ((rate as usize) / 100).min(total_samples / 4);
        let mut samples = Vec::with_capacity(total_samples);

        for i in 0..total_samples {
            let phase = TAU * freq * (i as f32) / (rate as f32);
            let mut env = 1.0f32;
            if fade_samples > 0 && i < fade_samples {
                env = i as f32 / fade_samples as f32;
            } else if fade_samples > 0 && i + fade_samples >= total_samples {
                env = (total_samples - 1 - i) as f32 / fade_samples as f32;
            }
            samples.push(phase.sin() * amp * env);
        }

        self.push_playback_pcm(&samples, rate, 1)
    }

    /// Immediately clears all queued playback audio without waiting on the control thread.
    ///
    /// Executes in O(1) via an atomic discard watermark under the unified control-plane
    /// playback lock so barge-in interruption completes well within the `<= 10 ms` budget
    /// and concurrent `playback_cursor()` readers never observe discarded samples as completed.
    pub fn clear_playback(&self) -> PlaybackClearReport {
        let started = Instant::now();
        // Atomically advance epoch, clear ring discard watermark, and reset tracker under
        // the single playback control lock so no concurrent `playback_cursor()` can observe
        // the raised `discard_before` watermark against the prior epoch's spans.
        let discarded = if let Ok(mut state) = self.shared.playback.lock() {
            let new_epoch = state.epoch.saturating_add(1);
            state.epoch = new_epoch;
            self.shared
                .playback_epoch
                .store(new_epoch, Ordering::Release);
            let discarded = state.ctrl.as_ref().map_or(0, RingControl::clear);
            state.tracker.reset_for_epoch(new_epoch);
            discarded
        } else {
            self.shared.playback_epoch.fetch_add(1, Ordering::AcqRel);
            0
        };

        self.shared.playing.store(false, Ordering::Release);
        self.shared.set_out_rms(0.0);

        let snap = AudioMeterSnapshot {
            in_rms: if self.is_capturing() {
                self.shared.meter_bus.latest().in_rms
            } else {
                0.0
            },
            out_rms: 0.0,
            vad_active: self.is_capturing() && self.shared.meter_bus.latest().vad_active,
            capturing: self.is_capturing(),
            playing: false,
        };
        self.shared.meter_bus.publish(snap);

        PlaybackClearReport {
            discarded_samples: discarded,
            clear_ms: started.elapsed().as_secs_f64() * 1000.0,
        }
    }

    /// Triggers a simulated default-device change event (primarily for testing).
    pub fn notify_default_device_changed(&self, kind: AudioDeviceKind) {
        let _ = self.send_command(ControlCommand::DefaultDeviceChanged(kind));
    }

    /// Triggers a simulated device removal / availability change event (primarily for testing).
    pub fn notify_devices_changed(&self, kind: Option<AudioDeviceKind>) {
        let _ = self.send_command(ControlCommand::DevicesChanged(kind));
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.monitor.lock() {
            let _ = guard.take();
        }
        let _ = self.send_command(ControlCommand::Shutdown);
        self.shared.meter_bus.close();
        if let Ok(mut guard) = self.control_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn resolve_input_transport_from_list(
    list: Option<&AudioDeviceList>,
    configured_device_id: Option<&str>,
) -> AudioTransport {
    let Some(list) = list else {
        return AudioTransport::Unknown;
    };
    if let Some(target) = configured_device_id.filter(|s| !s.trim().is_empty()) {
        return list
            .inputs
            .iter()
            .find(|d| d.id == target || d.name == target)
            .map_or(AudioTransport::Unknown, |d| d.transport);
    }
    list.inputs
        .iter()
        .find(|d| d.is_default)
        .map_or(AudioTransport::Unknown, |d| d.transport)
}

/// Publishes a terminal `playing: false` meter snapshot whenever playback has drained
/// or stopped while `MeterBus` still reports `playing: true`.
fn sync_terminal_playback_meter(shared: &SharedState) -> bool {
    if !shared.playing.load(Ordering::Acquire) && shared.meter_bus.latest().playing {
        let prev = shared.meter_bus.latest();
        let capturing = shared.capturing.load(Ordering::Acquire);
        shared.set_out_rms(0.0);
        shared.meter_bus.publish(AudioMeterSnapshot {
            in_rms: if capturing { prev.in_rms } else { 0.0 },
            out_rms: 0.0,
            vad_active: capturing && prev.vad_active,
            capturing,
            playing: false,
        });
        return true;
    }
    false
}

fn handle_output_rebuild_failure(shared: &SharedState) {
    shared.output_stream_open.store(false, Ordering::Release);
    shared.playing.store(false, Ordering::Release);
    shared.set_out_rms(0.0);
    sync_terminal_playback_meter(shared);
}

fn release_active_playback(active_playback: &mut Option<ActivePlayback>, shared: &SharedState) {
    let Some(pb) = active_playback.take() else {
        return;
    };
    if let Ok(mut state) = shared.playback.lock() {
        let epoch = state.epoch;
        let final_read_cursor = state
            .ctrl
            .take()
            .map_or(0, |ctrl| ctrl.effective_read_cursor());
        state.tracker.sync_and_reset_ring(epoch, final_read_cursor);
    }
    drop(pb);
    shared.output_stream_open.store(false, Ordering::Release);
    shared.playing.store(false, Ordering::Release);
    shared.set_out_rms(0.0);
    sync_terminal_playback_meter(shared);
}

/// Atomically attaches a newly started ring's [`RingControl`] under the unified playback lock.
fn attach_playback_ring_control(shared: &SharedState, ctrl: RingControl) {
    if let Ok(mut state) = shared.playback.lock() {
        if let Some(old_ctrl) = state.ctrl.take() {
            let epoch = state.epoch;
            let final_read = old_ctrl.effective_read_cursor();
            state.tracker.sync_and_reset_ring(epoch, final_read);
        }
        state.ctrl = Some(ctrl);
    }
}

/// Writes `mono_resampled` into `producer` atomically under the unified playback control
/// lock only if `epoch` still matches the authoritative `state.epoch`.
///
/// Records [`PlaybackTag::Speech`] spans in [`SegmentPlaybackTracker`] and never records
/// [`PlaybackTag::Earcon`]. Because `clear_playback()` acquires the same lock to advance
/// `epoch` and clear `ctrl`, a write and span registration can never interleave with clear.
fn push_playback_samples_for_epoch(
    shared: &SharedState,
    producer: &mut RingProducer,
    mono_resampled: &[f32],
    epoch: u64,
    tag: &PlaybackTag,
    native_rate_hz: u32,
) -> PushOutcome {
    let written = {
        let Ok(mut state) = shared.playback.lock() else {
            return PushOutcome::Cancelled;
        };
        if state.epoch != epoch {
            return PushOutcome::Cancelled;
        }
        let start_sample = producer.write_cursor();
        let written = producer.push_slice(mono_resampled);
        if written > 0 {
            let end_sample = start_sample.saturating_add(written as u64);
            if matches!(tag, PlaybackTag::Speech { .. }) {
                state
                    .tracker
                    .record_span(tag, epoch, start_sample, end_sample, native_rate_hz);
            }
            shared.playing.store(true, Ordering::Release);
        }
        written
    };

    if written > 0 {
        let prev = shared.meter_bus.latest();
        if !prev.playing {
            let capturing = shared.capturing.load(Ordering::Acquire);
            shared.meter_bus.publish(AudioMeterSnapshot {
                in_rms: if capturing { prev.in_rms } else { 0.0 },
                out_rms: shared.current_out_rms(),
                vad_active: capturing && prev.vad_active,
                capturing,
                playing: true,
            });
        }
    }
    PushOutcome::Written(written)
}

fn open_playback_stream(
    shared: &Arc<SharedState>,
    render_ref_prod_slot: &Arc<Mutex<Option<RingProducer>>>,
    options: &AudioEngineOptions,
    initial_epoch: u64,
) -> Result<ActivePlayback, AudioError> {
    if let Some(ref virt) = options.virtual_output {
        return Ok(start_virtual_playback(
            Arc::clone(shared),
            virt,
            initial_epoch,
        ));
    }
    if options.simulate_no_devices {
        return Err(AudioError::NoOutputDevice);
    }
    start_cpal_playback(
        Arc::clone(shared),
        Arc::clone(render_ref_prod_slot),
        initial_epoch,
    )
}

fn start_virtual_playback(
    shared: Arc<SharedState>,
    virt: &VirtualOutputConfig,
    initial_epoch: u64,
) -> ActivePlayback {
    let rate = virt.sample_rate_hz.max(8_000);
    shared.output_rate_hz.store(rate, Ordering::Release);
    let (prod, cons, ctrl) = spsc_ring(virt.ring_capacity.max(256));
    if let Ok(mut slot) = virt.consumer_slot.lock() {
        *slot = Some(cons);
    }
    attach_playback_ring_control(&shared, ctrl);
    virt.rebuilds.fetch_add(1, Ordering::AcqRel);
    shared.output_stream_open.store(true, Ordering::Release);
    ActivePlayback {
        _stream: None,
        active_device_id: "virtual:output".to_owned(),
        producer: prod,
        resampler: None,
        native_rate_hz: rate,
        last_epoch: initial_epoch,
    }
}

fn maybe_release_idle_playback(
    active_playback: &mut Option<ActivePlayback>,
    output_idle_since: &mut Option<Instant>,
    shared: &SharedState,
    idle_release_timeout: Duration,
) {
    if shared.playback_keepalive.load(Ordering::Acquire) {
        *output_idle_since = None;
        return;
    }
    let Some(pb) = active_playback.as_ref() else {
        *output_idle_since = None;
        return;
    };
    let is_idle = !shared.playing.load(Ordering::Acquire) && pb.producer.occupied_len() == 0;
    if !is_idle {
        *output_idle_since = None;
        return;
    }
    let since = *output_idle_since.get_or_insert_with(Instant::now);
    if !idle_release_timeout.is_zero() && since.elapsed() >= idle_release_timeout {
        release_active_playback(active_playback, shared);
        *output_idle_since = None;
    }
}

fn input_device_still_present(host: &Host, active_device_id: &str) -> bool {
    host.input_devices()
        .ok()
        .is_some_and(|mut iter| iter.any(|d| device_id_string(&d) == active_device_id))
}

fn output_device_still_present(host: &Host, active_device_id: &str) -> bool {
    host.output_devices()
        .ok()
        .is_some_and(|mut iter| iter.any(|d| device_id_string(&d) == active_device_id))
}

fn stop_dead_capture(active_capture: &mut Option<ActiveCapture>, shared: &SharedState) {
    if let Some(cap) = active_capture.take() {
        cap.stop();
    }
    shared.capturing.store(false, Ordering::Release);
    shared.set_active_capture_transport(AudioTransport::Unknown);
    shared.meter_bus.publish(AudioMeterSnapshot {
        in_rms: 0.0,
        out_rms: if shared.playing.load(Ordering::Acquire) {
            shared.current_out_rms()
        } else {
            0.0
        },
        vad_active: false,
        capturing: false,
        playing: shared.playing.load(Ordering::Acquire),
    });
}

fn run_control_loop(
    cmd_rx: mpsc::Receiver<ControlCommand>,
    shared: Arc<SharedState>,
    options: AudioEngineOptions,
) {
    let mut active_capture: Option<ActiveCapture> = None;
    let mut active_playback: Option<ActivePlayback> = None;
    let mut output_idle_since: Option<Instant> = None;
    let render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>> = Arc::new(Mutex::new(None));
    let mut playback_downsampler = MeterDownsampler::new(options.meter_interval_ms);
    let tick = Duration::from_millis(options.meter_interval_ms.clamp(33, 50));
    let idle_release_timeout = Duration::from_millis(options.idle_output_release_ms);

    loop {
        // Never enter blocking `cmd_rx.recv()` while `MeterBus` still reports `playing: true`
        // after the output callback has already drained `shared.playing` to `false`.
        sync_terminal_playback_meter(&shared);

        // Release idle output stream once its queue is empty for `idle_release_timeout`.
        maybe_release_idle_playback(
            &mut active_playback,
            &mut output_idle_since,
            &shared,
            idle_release_timeout,
        );

        let should_poll_playback = active_capture.is_none()
            && (shared.playing.load(Ordering::Acquire) || shared.meter_bus.latest().playing);

        let wait_timeout = if should_poll_playback {
            Some(tick)
        } else if active_playback.is_some()
            && !idle_release_timeout.is_zero()
            && !shared.playback_keepalive.load(Ordering::Acquire)
        {
            match output_idle_since {
                Some(since) => {
                    let remaining = idle_release_timeout.saturating_sub(since.elapsed());
                    Some(
                        remaining
                            .max(Duration::from_millis(1))
                            .min(Duration::from_millis(200)),
                    )
                }
                None => Some(tick),
            }
        } else {
            None
        };

        let recv_result = match wait_timeout {
            Some(timeout) => match cmd_rx.recv_timeout(timeout) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let still_playing = shared.playing.load(Ordering::Acquire);
                    if !still_playing {
                        sync_terminal_playback_meter(&shared);
                        maybe_release_idle_playback(
                            &mut active_playback,
                            &mut output_idle_since,
                            &shared,
                            idle_release_timeout,
                        );
                        continue;
                    }
                    if should_poll_playback {
                        // Publish playback-only 25 Hz meter updates while tone/TTS is playing.
                        let out_rms = shared.current_out_rms();
                        if let Some(snap) = playback_downsampler.push(
                            Instant::now(),
                            AudioMeterSnapshot {
                                in_rms: 0.0,
                                out_rms,
                                vad_active: false,
                                capturing: false,
                                playing: true,
                            },
                        ) {
                            shared.meter_bus.publish(snap);
                        }
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => cmd_rx.recv().ok(),
        };

        let Some(cmd) = recv_result else {
            break;
        };

        match cmd {
            ControlCommand::ListDevices(reply) => {
                let result = if options.simulate_no_devices {
                    Ok(AudioDeviceList::default())
                } else {
                    enumerate_cpal_devices()
                };
                let _ = reply.send(result);
            }
            ControlCommand::StartCapture { config, reply } => {
                if let Some(prev) = active_capture.take() {
                    prev.stop();
                }
                let result = if options.simulate_no_devices {
                    Err(AudioError::NoInputDevice)
                } else {
                    start_cpal_capture(
                        config,
                        Arc::clone(&shared),
                        Arc::clone(&render_ref_prod_slot),
                        options.meter_interval_ms,
                    )
                };

                match result {
                    Ok((capture, report, transport)) => {
                        active_capture = Some(capture);
                        shared.capturing.store(true, Ordering::Release);
                        shared.set_active_capture_transport(transport);
                        shared.meter_bus.publish(AudioMeterSnapshot {
                            in_rms: 0.0,
                            out_rms: if shared.playing.load(Ordering::Acquire) {
                                shared.current_out_rms()
                            } else {
                                0.0
                            },
                            vad_active: false,
                            capturing: true,
                            playing: shared.playing.load(Ordering::Acquire),
                        });
                        let _ = reply.send(Ok(report));
                    }
                    Err(err) => {
                        shared.capturing.store(false, Ordering::Release);
                        shared.set_active_capture_transport(AudioTransport::Unknown);
                        let _ = reply.send(Err(err));
                    }
                }
            }
            ControlCommand::StopCapture { reply } => {
                let started = Instant::now();
                let was_capturing = active_capture.is_some();
                stop_dead_capture(&mut active_capture, &shared);
                let _ = reply.send(CaptureStopReport {
                    was_capturing,
                    close_ms: started.elapsed().as_secs_f64() * 1000.0,
                });
            }
            ControlCommand::PushPlayback {
                samples,
                sample_rate_hz,
                channels,
                epoch,
                tag,
                mode,
                reply,
            } => {
                // Drop stale commands queued prior to a `clear_playback()` barge-in.
                if shared.playback_epoch.load(Ordering::Acquire) != epoch {
                    let _ = reply.send(Ok(PushOutcome::Cancelled));
                    continue;
                }

                if active_playback.is_none() {
                    match open_playback_stream(&shared, &render_ref_prod_slot, &options, epoch) {
                        Ok(pb) => {
                            active_playback = Some(pb);
                            output_idle_since = None;
                        }
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            continue;
                        }
                    }
                }

                if let Some(pb) = active_playback.as_mut() {
                    let native_rate = pb.native_rate_hz;
                    let ch = channels.max(1) as usize;
                    let in_frames = samples.len() / ch;

                    if mode == PushMode::AllOrBackpressure {
                        // Estimate worst-case resampled output length BEFORE advancing
                        // `MonoResampler` state so backpressure retries never drop or
                        // double-resample samples. Require the full chunk (or whole earcon)
                        // to fit atomically without truncation.
                        let est_out = ((in_frames as u64).saturating_mul(u64::from(native_rate)))
                            .div_ceil(u64::from(sample_rate_hz.max(1)))
                            as usize
                            + 8;
                        if est_out > pb.producer.capacity() || pb.producer.free_len() < est_out {
                            let _ = reply.send(Ok(PushOutcome::Backpressure));
                            continue;
                        }
                    }

                    // Reset resampler filter/interpolation state whenever playback epoch changes
                    // so stale samples from an interrupted turn never bleed into the new turn.
                    if pb.last_epoch != epoch {
                        if let Some(resampler) = pb.resampler.as_mut() {
                            resampler.reset();
                        }
                        pb.last_epoch = epoch;
                    }

                    let mut mono_resampled = Vec::with_capacity(
                        ((in_frames as u64 * u64::from(native_rate))
                            / u64::from(sample_rate_hz.max(1))) as usize
                            + 16,
                    );

                    let needs_new_resampler = pb.resampler.as_ref().is_none_or(|r| {
                        r.in_rate() != sample_rate_hz || r.out_rate() != native_rate
                    });
                    if needs_new_resampler {
                        pb.resampler = Some(MonoResampler::new(sample_rate_hz, native_rate));
                    }
                    if let Some(resampler) = pb.resampler.as_mut() {
                        resampler.process_interleaved(&samples, ch, &mut mono_resampled);
                    }

                    let outcome = push_playback_samples_for_epoch(
                        &shared,
                        &mut pb.producer,
                        &mono_resampled,
                        epoch,
                        &tag,
                        native_rate,
                    );
                    if matches!(outcome, PushOutcome::Written(n) if n > 0) {
                        output_idle_since = None;
                    }
                    let _ = reply.send(Ok(outcome));
                }
            }
            ControlCommand::DefaultDeviceChanged(kind) => {
                if options.simulate_no_devices {
                    continue;
                }
                match kind {
                    AudioDeviceKind::Input => {
                        // Rebuild active capture stream only if it tracks the system default.
                        let should_rebuild = active_capture
                            .as_ref()
                            .is_some_and(|cap| cap.config.device_id.is_none());
                        if should_rebuild && let Some(prev) = active_capture.take() {
                            let cfg = prev.config.clone();
                            prev.stop();
                            match start_cpal_capture(
                                cfg,
                                Arc::clone(&shared),
                                Arc::clone(&render_ref_prod_slot),
                                options.meter_interval_ms,
                            ) {
                                Ok((rebuilt, _, transport)) => {
                                    active_capture = Some(rebuilt);
                                    shared.capturing.store(true, Ordering::Release);
                                    shared.set_active_capture_transport(transport);
                                    shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    stop_dead_capture(&mut active_capture, &shared);
                                }
                            }
                        }
                    }
                    AudioDeviceKind::Output => {
                        if active_playback.is_some() {
                            release_active_playback(&mut active_playback, &shared);
                            output_idle_since = None;
                            let current_epoch = shared.playback_epoch.load(Ordering::Acquire);
                            match open_playback_stream(
                                &shared,
                                &render_ref_prod_slot,
                                &options,
                                current_epoch,
                            ) {
                                Ok(rebuilt) => {
                                    active_playback = Some(rebuilt);
                                    shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    handle_output_rebuild_failure(&shared);
                                }
                            }
                        }
                    }
                }
            }
            ControlCommand::DevicesChanged(kind) => {
                if options.simulate_no_devices {
                    continue;
                }
                let host = cpal::default_host();

                let check_input = matches!(kind, None | Some(AudioDeviceKind::Input));
                if check_input
                    && let Some(cap) = active_capture.as_ref()
                    && !input_device_still_present(&host, &cap.active_device_id)
                {
                    let follow_default = cap.config.device_id.is_none();
                    let cfg = cap.config.clone();
                    stop_dead_capture(&mut active_capture, &shared);
                    if follow_default
                        && let Ok((rebuilt, _, transport)) = start_cpal_capture(
                            cfg,
                            Arc::clone(&shared),
                            Arc::clone(&render_ref_prod_slot),
                            options.meter_interval_ms,
                        )
                    {
                        active_capture = Some(rebuilt);
                        shared.capturing.store(true, Ordering::Release);
                        shared.set_active_capture_transport(transport);
                        shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                    }
                }

                let check_output = matches!(kind, None | Some(AudioDeviceKind::Output));
                if check_output
                    && let Some(pb) = active_playback.as_ref()
                    && !output_device_still_present(&host, &pb.active_device_id)
                {
                    release_active_playback(&mut active_playback, &shared);
                    output_idle_since = None;
                    let current_epoch = shared.playback_epoch.load(Ordering::Acquire);
                    match open_playback_stream(
                        &shared,
                        &render_ref_prod_slot,
                        &options,
                        current_epoch,
                    ) {
                        Ok(rebuilt) => {
                            active_playback = Some(rebuilt);
                            shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            handle_output_rebuild_failure(&shared);
                        }
                    }
                }
            }
            ControlCommand::SetPlaybackKeepalive(enabled) => {
                if enabled {
                    output_idle_since = None;
                    if active_playback.is_none() {
                        let current_epoch = shared.playback_epoch.load(Ordering::Acquire);
                        if let Ok(pb) = open_playback_stream(
                            &shared,
                            &render_ref_prod_slot,
                            &options,
                            current_epoch,
                        ) {
                            active_playback = Some(pb);
                        }
                    }
                } else {
                    // Immediately re-arm idle release countdown if playback is already drained.
                    maybe_release_idle_playback(
                        &mut active_playback,
                        &mut output_idle_since,
                        &shared,
                        idle_release_timeout,
                    );
                }
            }
            ControlCommand::Shutdown => break,
        }
    }

    stop_dead_capture(&mut active_capture, &shared);
    release_active_playback(&mut active_playback, &shared);
}

fn device_id_string(device: &Device) -> String {
    if let Ok(id) = device.id() {
        let s = id.to_string();
        if !s.is_empty() {
            return s;
        }
    }
    device_name_string(device)
}

fn device_name_string(device: &Device) -> String {
    device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| "Unknown Audio Device".to_owned())
}

fn enumerate_cpal_devices() -> Result<AudioDeviceList, AudioError> {
    let host = cpal::default_host();
    let default_in_id = host.default_input_device().map(|d| device_id_string(&d));
    let default_out_id = host.default_output_device().map(|d| device_id_string(&d));

    let mut inputs = Vec::new();
    if let Ok(iter) = host.input_devices() {
        for dev in iter {
            let id = device_id_string(&dev);
            let name = device_name_string(&dev);
            let cfg = dev.default_input_config().ok();
            let transport = detect_device_transport(&id);
            inputs.push(AudioDeviceInfo {
                is_default: default_in_id.as_deref() == Some(id.as_str()),
                id,
                name,
                kind: AudioDeviceKind::Input,
                sample_rate_hz: cfg.as_ref().map(|c| c.sample_rate()),
                channels: cfg.as_ref().map(|c| c.channels()),
                transport,
            });
        }
    }

    let mut outputs = Vec::new();
    if let Ok(iter) = host.output_devices() {
        for dev in iter {
            let id = device_id_string(&dev);
            let name = device_name_string(&dev);
            let cfg = dev.default_output_config().ok();
            let transport = detect_device_transport(&id);
            outputs.push(AudioDeviceInfo {
                is_default: default_out_id.as_deref() == Some(id.as_str()),
                id,
                name,
                kind: AudioDeviceKind::Output,
                sample_rate_hz: cfg.as_ref().map(|c| c.sample_rate()),
                channels: cfg.as_ref().map(|c| c.channels()),
                transport,
            });
        }
    }

    Ok(AudioDeviceList { inputs, outputs })
}

fn resolve_input_device(host: &Host, requested: Option<&str>) -> Result<Device, AudioError> {
    if let Some(target) = requested.filter(|s| !s.trim().is_empty()) {
        let devices = host
            .input_devices()
            .map_err(|_| AudioError::NoInputDevice)?;
        for dev in devices {
            let id = device_id_string(&dev);
            let name = device_name_string(&dev);
            if id == target || name == target {
                return Ok(dev);
            }
        }
        return Err(AudioError::DeviceNotFound(target.to_owned()));
    }

    host.default_input_device().ok_or(AudioError::NoInputDevice)
}

fn start_cpal_capture(
    config: CaptureConfig,
    shared: Arc<SharedState>,
    render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>>,
    meter_interval_ms: u64,
) -> Result<(ActiveCapture, CaptureStartReport, AudioTransport), AudioError> {
    let started = Instant::now();
    let host = cpal::default_host();
    let device = resolve_input_device(&host, config.device_id.as_deref())?;
    let device_id = device_id_string(&device);
    let device_name = device_name_string(&device);
    let transport = detect_device_transport(&device_id);

    let supported = device
        .default_input_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    let sample_format = supported.sample_format();
    let native_rate = supported.sample_rate();
    let native_channels = supported.channels().max(1);
    let stream_cfg: CpalStreamConfig = supported.into();

    let (mut cap_prod, mut cap_cons, _cap_ctrl) = spsc_ring(CAPTURE_RING_SAMPLES);
    let (ref_prod, mut ref_cons, ref_ctrl) = spsc_ring(RENDER_REF_RING_SAMPLES);

    let ch = native_channels as usize;
    let err_fn = |err: cpal::Error| {
        let _ = err;
    };

    // Real-time input callbacks perform ZERO heap allocations: interleaved samples are
    // downmixed to mono inside a fixed stack buffer and pushed into the SPSC ring.
    let stream = match sample_format {
        SampleFormat::F32 => device
            .build_input_stream(
                stream_cfg,
                move |data: &[f32], _| {
                    push_interleaved_f32_to_mono_ring(data, ch, &mut cap_prod);
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::I16 => device
            .build_input_stream(
                stream_cfg,
                move |data: &[i16], _| {
                    push_interleaved_i16_to_mono_ring(data, ch, &mut cap_prod);
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::U16 => device
            .build_input_stream(
                stream_cfg,
                move |data: &[u16], _| {
                    push_interleaved_u16_to_mono_ring(data, ch, &mut cap_prod);
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        other => {
            return Err(AudioError::UnsupportedSampleFormat(format!("{other:?}")));
        }
    };

    stream
        .play()
        .map_err(|e| AudioError::StreamPlay(e.to_string()))?;

    // Attach the render-reference tap ONLY after `stream.play()` succeeds so cold-start
    // `open_ms` latency (95–428 ms) never pre-backlogs stale far-end audio into AEC3.
    ref_ctrl.clear();
    if let Ok(mut guard) = render_ref_prod_slot.lock() {
        *guard = Some(ref_prod);
    }

    let open_ms = started.elapsed().as_secs_f64() * 1000.0;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let dsp_stop = Arc::clone(&stop_flag);
    let dsp_shared = Arc::clone(&shared);
    let aec_cfg = AecConfig {
        aec_enabled: config.aec_enabled,
        noise_suppression: config.noise_suppression,
        agc2_enabled: config.agc2_enabled,
    };

    let dsp_thread = match thread::Builder::new()
        .name("furifuri-audio-dsp".to_owned())
        .spawn(move || {
            run_capture_dsp_loop(
                &mut cap_cons,
                &mut ref_cons,
                native_rate,
                aec_cfg,
                dsp_shared,
                dsp_stop,
                meter_interval_ms,
            );
        }) {
        Ok(handle) => handle,
        Err(e) => {
            if let Ok(mut guard) = render_ref_prod_slot.lock() {
                *guard = None;
            }
            return Err(AudioError::StreamPlay(format!(
                "failed to spawn DSP thread: {e}"
            )));
        }
    };

    let report = CaptureStartReport {
        device_id: device_id.clone(),
        device_name,
        native_sample_rate_hz: native_rate,
        native_channels,
        open_ms,
    };

    Ok((
        ActiveCapture {
            config,
            active_device_id: device_id,
            _stream: stream,
            stop_flag,
            dsp_thread: Some(dsp_thread),
            render_ref_prod_slot,
        },
        report,
        transport,
    ))
}

fn start_cpal_playback(
    shared: Arc<SharedState>,
    render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>>,
    initial_epoch: u64,
) -> Result<ActivePlayback, AudioError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(AudioError::NoOutputDevice)?;
    let device_id = device_id_string(&device);
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    let sample_format = supported.sample_format();
    let native_rate = supported.sample_rate();
    let native_channels = supported.channels().max(1) as usize;
    let stream_cfg: CpalStreamConfig = supported.into();

    shared.output_rate_hz.store(native_rate, Ordering::Release);

    let (prod, mut cons, ctrl) = spsc_ring(PLAYBACK_RING_SAMPLES);

    let cb_shared = Arc::clone(&shared);
    let ref_slot = Arc::clone(&render_ref_prod_slot);
    let mut playout = OutputPlayoutState::new(native_rate, initial_epoch);
    let err_fn = |err: cpal::Error| {
        let _ = err;
    };

    // Real-time output callbacks perform ZERO heap allocations and ZERO blocking locks.
    let stream = match sample_format {
        SampleFormat::F32 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [f32], _| {
                    fill_output_f32(
                        data,
                        native_channels,
                        &mut cons,
                        &cb_shared,
                        &ref_slot,
                        &mut playout,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::I16 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [i16], _| {
                    fill_output_i16(
                        data,
                        native_channels,
                        &mut cons,
                        &cb_shared,
                        &ref_slot,
                        &mut playout,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::U16 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [u16], _| {
                    fill_output_u16(
                        data,
                        native_channels,
                        &mut cons,
                        &cb_shared,
                        &ref_slot,
                        &mut playout,
                    );
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        other => {
            return Err(AudioError::UnsupportedSampleFormat(format!("{other:?}")));
        }
    };

    stream
        .play()
        .map_err(|e| AudioError::StreamPlay(e.to_string()))?;

    // Attach `RingControl` ONLY after both `build_output_stream` and `stream.play()`
    // succeed so a failed stream startup never leaves an orphaned `RingControl`.
    attach_playback_ring_control(&shared, ctrl);
    shared.output_stream_open.store(true, Ordering::Release);

    Ok(ActivePlayback {
        _stream: Some(stream),
        active_device_id: device_id,
        producer: prod,
        resampler: None,
        native_rate_hz: native_rate,
        last_epoch: initial_epoch,
    })
}

#[inline]
fn push_interleaved_f32_to_mono_ring(data: &[f32], channels: usize, prod: &mut RingProducer) {
    if channels <= 1 {
        let _ = prod.push_slice(data);
        return;
    }
    let inv = 1.0 / channels as f32;
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut filled = 0usize;
    for frame in data.chunks_exact(channels) {
        let mut sum = 0.0f32;
        for &s in frame {
            sum += s;
        }
        scratch[filled] = sum * inv;
        filled += 1;
        if filled == RT_STACK_CHUNK {
            let _ = prod.push_slice(&scratch);
            filled = 0;
        }
    }
    if filled > 0 {
        let _ = prod.push_slice(&scratch[..filled]);
    }
}

#[inline]
fn push_interleaved_i16_to_mono_ring(data: &[i16], channels: usize, prod: &mut RingProducer) {
    let inv = 1.0 / (channels.max(1) as f32 * 32768.0);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut filled = 0usize;
    for frame in data.chunks_exact(channels.max(1)) {
        let mut sum = 0.0f32;
        for &s in frame {
            sum += s as f32;
        }
        scratch[filled] = sum * inv;
        filled += 1;
        if filled == RT_STACK_CHUNK {
            let _ = prod.push_slice(&scratch);
            filled = 0;
        }
    }
    if filled > 0 {
        let _ = prod.push_slice(&scratch[..filled]);
    }
}

#[inline]
fn push_interleaved_u16_to_mono_ring(data: &[u16], channels: usize, prod: &mut RingProducer) {
    let inv = 1.0 / channels.max(1) as f32;
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut filled = 0usize;
    for frame in data.chunks_exact(channels.max(1)) {
        let mut sum = 0.0f32;
        for &s in frame {
            sum += (s as f32 / 32768.0) - 1.0;
        }
        scratch[filled] = sum * inv;
        filled += 1;
        if filled == RT_STACK_CHUNK {
            let _ = prod.push_slice(&scratch);
            filled = 0;
        }
    }
    if filled > 0 {
        let _ = prod.push_slice(&scratch[..filled]);
    }
}

#[inline]
fn forward_render_ref(mono: &[f32], ref_slot: &Mutex<Option<RingProducer>>) {
    // Non-blocking `try_lock`: audio callback never waits for a lock.
    if let Ok(mut guard) = ref_slot.try_lock()
        && let Some(prod) = guard.as_mut()
    {
        let _ = prod.push_slice(mono);
    }
}

/// Lock-free bounded starvation failsafe duration in milliseconds while holding a partial
/// jitter pre-roll buffer: if queued occupancy (`0 < occ < target`) does not grow for `~120ms`
/// of output callback time, automatically release playback so short tails can never deadlock.
const PLAYOUT_JITTER_STAGNATION_FAILSAFE_MS: u64 = 120;

/// Real-time-safe, zero-allocation, lock-free output callback state implementing:
/// - configurable `~70ms` streaming playout jitter pre-roll watermark with immediate
///   `flush_playback()` bypass and `~120ms` lock-free starvation failsafe;
/// - `~2ms` linear de-click fade-out from the last rendered sample to `0.0` whenever
///   `clear_playback()` advances `playback_epoch`.
struct OutputPlayoutState {
    native_rate_hz: u32,
    last_epoch: u64,
    last_sample: f32,
    fade_start_sample: f32,
    fade_total: usize,
    fade_remaining: usize,
    buffering: bool,
    seen_flush_seq: u64,
    buffering_last_occ: usize,
    buffering_stagnant_samples: usize,
}

impl OutputPlayoutState {
    fn new(native_rate_hz: u32, initial_epoch: u64) -> Self {
        Self {
            native_rate_hz: native_rate_hz.max(8_000),
            last_epoch: initial_epoch,
            last_sample: 0.0,
            fade_start_sample: 0.0,
            fade_total: 0,
            fade_remaining: 0,
            buffering: true,
            seen_flush_seq: 0,
            buffering_last_occ: 0,
            buffering_stagnant_samples: 0,
        }
    }

    #[inline]
    fn declick_samples(&self) -> usize {
        ((self.native_rate_hz as usize) * (DEFAULT_DECLICK_FADE_MS as usize))
            .div_ceil(1_000)
            .max(1)
    }

    #[inline]
    fn starvation_limit_samples(&self) -> usize {
        ((self.native_rate_hz as u64) * PLAYOUT_JITTER_STAGNATION_FAILSAFE_MS / 1_000)
            .max(1) as usize
    }

    /// Populates `dst` with mono output samples without heap allocations or blocking locks.
    /// Returns `(non_silence_samples, ring_still_active)`.
    #[inline]
    fn render_mono_into(
        &mut self,
        dst: &mut [f32],
        cons: &mut RingConsumer,
        shared: &SharedState,
    ) -> (usize, bool) {
        let cur_epoch = shared.playback_epoch.load(Ordering::Acquire);
        if cur_epoch != self.last_epoch {
            self.last_epoch = cur_epoch;
            if self.last_sample.abs() > 1e-6 {
                let ramp = self.declick_samples();
                self.fade_start_sample = self.last_sample;
                self.fade_total = ramp;
                self.fade_remaining = ramp;
            } else {
                self.fade_remaining = 0;
            }
            self.buffering = true;
            self.buffering_last_occ = 0;
            self.buffering_stagnant_samples = 0;
            self.seen_flush_seq = shared.playout_flush_seq.load(Ordering::Acquire);
        }

        let mut offset = 0usize;
        let mut active_samples = 0usize;

        // 1. Complete any active ~2ms linear de-click fade-out before reading new audio.
        while offset < dst.len() && self.fade_remaining > 0 {
            let gain = if self.fade_total > 0 {
                (self.fade_remaining - 1) as f32 / self.fade_total as f32
            } else {
                0.0
            };
            let sample = self.fade_start_sample * gain;
            dst[offset] = sample;
            self.last_sample = sample;
            self.fade_remaining -= 1;
            offset += 1;
            active_samples += 1;
        }

        if offset < dst.len() {
            let tail = &mut dst[offset..];
            let jitter_ms = shared.playout_jitter_ms.load(Ordering::Acquire);
            let target_samples = ((self.native_rate_hz as u64) * jitter_ms / 1_000) as usize;
            let flush_seq = shared.playout_flush_seq.load(Ordering::Acquire);
            let flushed = flush_seq != self.seen_flush_seq;

            if self.buffering {
                let occ = cons.occupied_len();
                if occ == 0 {
                    self.buffering_last_occ = 0;
                    self.buffering_stagnant_samples = 0;
                } else if occ != self.buffering_last_occ {
                    self.buffering_last_occ = occ;
                    self.buffering_stagnant_samples = 0;
                } else {
                    self.buffering_stagnant_samples =
                        self.buffering_stagnant_samples.saturating_add(tail.len());
                }

                let starved =
                    occ > 0 && self.buffering_stagnant_samples >= self.starvation_limit_samples();
                if target_samples == 0 || occ >= target_samples || (flushed && occ > 0) || starved {
                    self.buffering = false;
                    self.buffering_last_occ = 0;
                    self.buffering_stagnant_samples = 0;
                } else {
                    tail.fill(0.0);
                    self.last_sample = 0.0;
                    // Keep `playing == true` while pre-rolling non-empty audio so idle release does
                    // not close the stream mid-watermark.
                    return (active_samples, active_samples > 0 || occ > 0);
                }
            }

            let popped = cons.pop_or_silence(tail);
            active_samples += popped;
            if let Some(&last) = tail.last() {
                self.last_sample = last;
            }
            if popped < tail.len() && cons.occupied_len() == 0 {
                // Burst drained cleanly: re-arm jitter pre-roll for the next utterance burst.
                self.buffering = true;
                self.buffering_last_occ = 0;
                self.buffering_stagnant_samples = 0;
                self.seen_flush_seq = shared.playout_flush_seq.load(Ordering::Acquire);
            }
        }

        let still_active = active_samples > 0 || self.fade_remaining > 0 || cons.occupied_len() > 0;
        (active_samples, still_active)
    }
}

fn fill_output_f32(
    data: &mut [f32],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
    playout: &mut OutputPlayoutState,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut any_active = false;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let (_popped, chunk_active) =
            playout.render_mono_into(&mut scratch[..frames], cons, shared);
        any_active |= chunk_active;
        total_frames += frames;
        forward_render_ref(&scratch[..frames], ref_slot);

        for (i, &sample) in scratch[..frames].iter().enumerate() {
            let v = sample as f64;
            sum_sq += v * v;
            let base = i * ch;
            for c in 0..ch {
                chunk[base + c] = sample;
            }
        }
    }

    let rms = if total_frames > 0 {
        (sum_sq / total_frames as f64).sqrt() as f32
    } else {
        0.0
    };
    shared.set_out_rms(rms);
    shared.playing.store(any_active, Ordering::Release);
}

fn fill_output_i16(
    data: &mut [i16],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
    playout: &mut OutputPlayoutState,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut any_active = false;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let (_popped, chunk_active) =
            playout.render_mono_into(&mut scratch[..frames], cons, shared);
        any_active |= chunk_active;
        total_frames += frames;
        forward_render_ref(&scratch[..frames], ref_slot);

        for (i, &sample) in scratch[..frames].iter().enumerate() {
            let v = sample as f64;
            sum_sq += v * v;
            let q = f32_to_i16(sample);
            let base = i * ch;
            for c in 0..ch {
                chunk[base + c] = q;
            }
        }
    }

    let rms = if total_frames > 0 {
        (sum_sq / total_frames as f64).sqrt() as f32
    } else {
        0.0
    };
    shared.set_out_rms(rms);
    shared.playing.store(any_active, Ordering::Release);
}

fn fill_output_u16(
    data: &mut [u16],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
    playout: &mut OutputPlayoutState,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut any_active = false;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let (_popped, chunk_active) =
            playout.render_mono_into(&mut scratch[..frames], cons, shared);
        any_active |= chunk_active;
        total_frames += frames;
        forward_render_ref(&scratch[..frames], ref_slot);

        for (i, &sample) in scratch[..frames].iter().enumerate() {
            let v = sample as f64;
            sum_sq += v * v;
            let q = ((sample.clamp(-1.0, 1.0) + 1.0) * 32767.5).round() as u16;
            let base = i * ch;
            for c in 0..ch {
                chunk[base + c] = q;
            }
        }
    }

    let rms = if total_frames > 0 {
        (sum_sq / total_frames as f64).sqrt() as f32
    } else {
        0.0
    };
    shared.set_out_rms(rms);
    shared.playing.store(any_active, Ordering::Release);
}

/// Encapsulates resampling and AEC3 frame feeding between asynchronous render-reference
/// and capture ring buffers without 1:1 zero-insertion drift.
pub(crate) struct CaptureAecPipeline {
    aec: AecProcessor,
    cap_resampler: MonoResampler,
    ref_resampler: MonoResampler,
    ref_rate_hz: u32,
    raw_cap_buf: [f32; 1024],
    raw_ref_buf: [f32; 1024],
    cap_16k: Vec<f32>,
    ref_16k: Vec<f32>,
    cap_frame: [f32; CAPTURE_FRAME_SAMPLES],
    ref_frame: [f32; CAPTURE_FRAME_SAMPLES],
    cleaned_frame: [f32; CAPTURE_FRAME_SAMPLES],
}

impl CaptureAecPipeline {
    pub(crate) fn new(input_rate_hz: u32, initial_out_rate_hz: u32, aec_cfg: AecConfig) -> Self {
        let out_rate = initial_out_rate_hz.max(8_000);
        Self {
            aec: AecProcessor::new(aec_cfg),
            cap_resampler: MonoResampler::new(input_rate_hz, CAPTURE_SAMPLE_RATE_HZ),
            ref_resampler: MonoResampler::new(out_rate, CAPTURE_SAMPLE_RATE_HZ),
            ref_rate_hz: out_rate,
            raw_cap_buf: [0.0; 1024],
            raw_ref_buf: [0.0; 1024],
            cap_16k: Vec::with_capacity(2048),
            ref_16k: Vec::with_capacity(MAX_REF_16K_SAMPLES),
            cap_frame: [0.0; CAPTURE_FRAME_SAMPLES],
            ref_frame: [0.0; CAPTURE_FRAME_SAMPLES],
            cleaned_frame: [0.0; CAPTURE_FRAME_SAMPLES],
        }
    }

    #[cfg(test)]
    pub(crate) fn set_stream_delay_ms(&mut self, delay_ms: i32) {
        self.aec.set_stream_delay_ms(delay_ms);
    }

    #[cfg(test)]
    pub(crate) fn queued_ref_samples(&self) -> usize {
        self.ref_16k.len()
    }

    /// Drains all available samples from `ref_cons`, caps `ref_16k` to prevent unbounded
    /// drift, and feeds every complete 10 ms render frame into `sonora` AEC3 before capture
    /// frames run (relying on AEC3's internal `RenderDelayBuffer` rather than inserting zeros).
    pub(crate) fn drain_render_frames(
        &mut self,
        ref_cons: &mut RingConsumer,
        latest_out_rate_hz: u32,
    ) -> usize {
        let latest_out_rate = latest_out_rate_hz.max(8_000);
        if latest_out_rate != self.ref_rate_hz {
            self.ref_rate_hz = latest_out_rate;
            self.ref_resampler = MonoResampler::new(self.ref_rate_hz, CAPTURE_SAMPLE_RATE_HZ);
            self.ref_16k.clear();
        }

        loop {
            let popped = ref_cons.pop_slice(&mut self.raw_ref_buf);
            if popped == 0 {
                break;
            }
            self.ref_resampler
                .process_mono(&self.raw_ref_buf[..popped], &mut self.ref_16k);
            if self.ref_16k.len() > MAX_REF_16K_SAMPLES {
                let excess = self.ref_16k.len() - MAX_REF_16K_SAMPLES;
                self.ref_16k.drain(..excess);
            }
        }

        let mut fed = 0usize;
        while self.ref_16k.len() >= CAPTURE_FRAME_SAMPLES {
            self.ref_frame
                .copy_from_slice(&self.ref_16k[..CAPTURE_FRAME_SAMPLES]);
            self.ref_16k.drain(..CAPTURE_FRAME_SAMPLES);
            let _ = self.aec.process_render_10ms(&self.ref_frame);
            fed += 1;
        }
        fed
    }

    /// Drains all available samples from `cap_cons` and processes every complete 10 ms
    /// capture frame through `sonora` AEC3, invoking `on_frame` for each cleaned frame.
    pub(crate) fn drain_capture_frames<F>(
        &mut self,
        cap_cons: &mut RingConsumer,
        mut on_frame: F,
    ) -> usize
    where
        F: FnMut(
            &[f32; CAPTURE_FRAME_SAMPLES],
            &[f32; CAPTURE_FRAME_SAMPLES],
            crate::aec::AecFrameMetrics,
        ),
    {
        loop {
            let popped = cap_cons.pop_slice(&mut self.raw_cap_buf);
            if popped == 0 {
                break;
            }
            self.cap_resampler
                .process_mono(&self.raw_cap_buf[..popped], &mut self.cap_16k);
        }

        let mut processed = 0usize;
        while self.cap_16k.len() >= CAPTURE_FRAME_SAMPLES {
            self.cap_frame
                .copy_from_slice(&self.cap_16k[..CAPTURE_FRAME_SAMPLES]);
            self.cap_16k.drain(..CAPTURE_FRAME_SAMPLES);

            let metrics = match self
                .aec
                .process_capture_10ms(&self.cap_frame, &mut self.cleaned_frame)
            {
                Ok(m) => m,
                Err(_) => {
                    self.cleaned_frame.copy_from_slice(&self.cap_frame);
                    let rms = compute_rms(&self.cleaned_frame);
                    crate::aec::AecFrameMetrics {
                        raw_in_rms: rms,
                        cleaned_rms: rms,
                        vad_active: rms > 0.02,
                    }
                }
            };
            on_frame(&self.cap_frame, &self.cleaned_frame, metrics);
            processed += 1;
        }
        processed
    }
}

fn run_capture_dsp_loop(
    cap_cons: &mut RingConsumer,
    ref_cons: &mut RingConsumer,
    input_rate_hz: u32,
    aec_cfg: AecConfig,
    shared: Arc<SharedState>,
    stop_flag: Arc<AtomicBool>,
    meter_interval_ms: u64,
) {
    let initial_out_rate = shared.output_rate_hz.load(Ordering::Acquire).max(8_000);
    let mut pipeline = CaptureAecPipeline::new(input_rate_hz, initial_out_rate, aec_cfg);
    let mut downsampler = MeterDownsampler::new(meter_interval_ms);
    let mut pcm_i16 = [0i16; CAPTURE_FRAME_SAMPLES];

    while !stop_flag.load(Ordering::Acquire) {
        let latest_out_rate = shared.output_rate_hz.load(Ordering::Acquire).max(8_000);
        let fed_render = pipeline.drain_render_frames(ref_cons, latest_out_rate);

        let processed_capture = pipeline.drain_capture_frames(cap_cons, |_raw, cleaned, metrics| {
            if let Ok(guard) = shared.capture_sink.lock()
                && let Some(sink) = guard.as_ref()
            {
                for (dst, &src) in pcm_i16.iter_mut().zip(cleaned.iter()) {
                    *dst = f32_to_i16(src);
                }
                let frame = CaptureFrame {
                    pcm_f32: *cleaned,
                    pcm_i16,
                    rms: metrics.cleaned_rms,
                    vad_active: metrics.vad_active,
                };
                sink(&frame);
            }

            let playing = shared.playing.load(Ordering::Acquire);
            let out_rms = if playing {
                shared.current_out_rms()
            } else {
                0.0
            };
            if let Some(snap) = downsampler.push(
                Instant::now(),
                AudioMeterSnapshot {
                    in_rms: metrics.cleaned_rms,
                    out_rms,
                    vad_active: metrics.vad_active,
                    capturing: true,
                    playing,
                },
            ) {
                shared.meter_bus.publish(snap);
            }
        });

        if fed_render == 0 && processed_capture == 0 {
            thread::sleep(Duration::from_millis(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DEFAULT_PLAYOUT_JITTER_MS;

    fn make_virtual_engine(
        sample_rate_hz: u32,
        ring_capacity: usize,
        idle_output_release_ms: u64,
    ) -> (
        AudioEngine,
        Arc<Mutex<Option<RingConsumer>>>,
        Arc<AtomicU64>,
    ) {
        let consumer_slot = Arc::new(Mutex::new(None));
        let rebuilds = Arc::new(AtomicU64::new(0));
        let engine = AudioEngine::with_options(AudioEngineOptions {
            meter_interval_ms: 40,
            enable_device_monitor: false,
            idle_output_release_ms,
            playout_jitter_ms: 0,
            simulate_no_devices: true,
            virtual_output: Some(VirtualOutputConfig {
                sample_rate_hz,
                ring_capacity,
                consumer_slot: Arc::clone(&consumer_slot),
                rebuilds: Arc::clone(&rebuilds),
            }),
        });
        (engine, consumer_slot, rebuilds)
    }

    /// Verifies Fix 1: discarding cold-start `open_ms` render pre-backlog and aligning
    /// mismatched render/capture callback chunk sizes without injecting zero render frames.
    #[test]
    fn aec_pipeline_discards_pre_backlog_and_aligns_mismatched_blocks() {
        let native_rate = 48_000u32;
        let (mut ref_prod, mut ref_cons, ref_ctrl) = spsc_ring(RENDER_REF_RING_SAMPLES);
        let (mut cap_prod, mut cap_cons, _cap_ctrl) = spsc_ring(CAPTURE_RING_SAMPLES);

        // Simulate 350 ms of active playback that occurred during `open_ms` before `stream.play()`.
        let stale_backlog = vec![0.4f32; (native_rate as usize * 350) / 1000];
        let _ = ref_prod.push_slice(&stale_backlog);
        assert!(ref_ctrl.occupied_len() > 16_000);

        // Attach/clear right after `stream.play()` succeeds (discards stale cold-start backlog).
        let discarded = ref_ctrl.clear();
        assert_eq!(discarded, stale_backlog.len());
        assert!(ref_ctrl.is_empty());

        let mut pipeline = CaptureAecPipeline::new(
            native_rate,
            native_rate,
            AecConfig {
                aec_enabled: true,
                noise_suppression: false,
                agc2_enabled: false,
            },
        );
        pipeline.set_stream_delay_ms(30);

        // Generate 4.5 s of broadband far-end audio at 48 kHz and 30 ms delayed room echo.
        let total_samples = (native_rate as usize * 45) / 10;
        let mut far_48k = vec![0.0f32; total_samples];
        let mut rng_state: u64 = 0xD1B5_4A32_D192_ED03;
        let mut lp = 0.0f32;
        for (i, slot) in far_48k.iter_mut().enumerate() {
            rng_state ^= rng_state >> 12;
            rng_state ^= rng_state << 25;
            rng_state ^= rng_state >> 27;
            let raw = (rng_state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32
                / ((1u32 << 24) as f32)
                * 2.0
                - 1.0;
            lp = 0.72 * lp + 0.28 * raw;
            let env = 0.55 + 0.45 * (TAU * 2.5 * i as f32 / native_rate as f32).sin();
            *slot = (lp * 0.55 * env).clamp(-0.85, 0.85);
        }

        let delay_samples = (native_rate as usize * 30) / 1000; // 1440 samples = 30 ms @ 48 kHz
        let mut mic_48k = vec![0.0f32; total_samples];
        for i in delay_samples..total_samples {
            mic_48k[i] = far_48k[i - delay_samples] * 0.40;
        }

        // Feed render in 1440-sample (30 ms) bursts and capture in 256-sample (~5.33 ms) chunks
        // to simulate asynchronous OS audio callbacks with mismatched block sizes.
        let mut ref_cursor = 0usize;
        let mut cap_cursor = 0usize;
        let mut frame_index = 0usize;
        let mut steady_in_energy = 0.0f64;
        let mut steady_out_energy = 0.0f64;

        while cap_cursor < total_samples {
            if ref_cursor <= cap_cursor && ref_cursor < total_samples {
                let ref_end = (ref_cursor + 1440).min(total_samples);
                let _ = ref_prod.push_slice(&far_48k[ref_cursor..ref_end]);
                ref_cursor = ref_end;
            }

            let cap_end = (cap_cursor + 256).min(total_samples);
            let _ = cap_prod.push_slice(&mic_48k[cap_cursor..cap_end]);
            cap_cursor = cap_end;

            pipeline.drain_render_frames(&mut ref_cons, native_rate);
            assert!(
                pipeline.queued_ref_samples() < CAPTURE_FRAME_SAMPLES,
                "drain_render_frames must leave < 1 partial 10ms frame queued"
            );

            pipeline.drain_capture_frames(&mut cap_cons, |raw, cleaned, _| {
                if frame_index >= 200 {
                    for &s in raw {
                        steady_in_energy += (s as f64) * (s as f64);
                    }
                    for &s in cleaned {
                        steady_out_energy += (s as f64) * (s as f64);
                    }
                }
                frame_index += 1;
            });
        }

        let erle_db = 10.0 * (steady_in_energy / steady_out_energy.max(1e-12)).log10();
        assert!(
            erle_db > 15.0,
            "expected ERLE > 15 dB under pre-backlog discard + mismatched 30ms/5.33ms blocks, got {erle_db:.2} dB"
        );
    }

    /// Verifies Fix 3: `MeterBus` never freezes on `playing: true` when output drains
    /// before the control loop blocks or when default output hot-swap rebuild fails.
    #[test]
    fn meter_bus_emits_terminal_playing_false_on_drain_and_output_rebuild_failure() {
        let shared = Arc::new(SharedState::new(Some(MediaActivity::Inactive), 0));
        shared.playing.store(true, Ordering::Release);
        shared.set_out_rms(0.25);
        shared.meter_bus.publish(AudioMeterSnapshot {
            in_rms: 0.0,
            out_rms: 0.25,
            vad_active: false,
            capturing: false,
            playing: true,
        });
        assert!(shared.meter_bus.latest().playing);

        shared.playing.store(false, Ordering::Release);
        assert!(sync_terminal_playback_meter(&shared));
        let after_drain = shared.meter_bus.latest();
        assert!(!after_drain.playing);
        assert_eq!(after_drain.out_rms, 0.0);
        assert!(!sync_terminal_playback_meter(&shared));

        shared.playing.store(true, Ordering::Release);
        shared.set_out_rms(0.30);
        shared.meter_bus.publish(AudioMeterSnapshot {
            in_rms: 0.12,
            out_rms: 0.30,
            vad_active: true,
            capturing: true,
            playing: true,
        });
        shared.capturing.store(true, Ordering::Release);
        handle_output_rebuild_failure(&shared);
        let after_fail = shared.meter_bus.latest();
        assert!(!after_fail.playing);
        assert_eq!(after_fail.out_rms, 0.0);
        assert!(after_fail.capturing);
        assert!(after_fail.vad_active);

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let loop_shared = Arc::new(SharedState::new(Some(MediaActivity::Inactive), 0));
        loop_shared.playing.store(true, Ordering::Release);
        loop_shared.meter_bus.publish(AudioMeterSnapshot {
            in_rms: 0.0,
            out_rms: 0.20,
            vad_active: false,
            capturing: false,
            playing: true,
        });
        let thread_shared = Arc::clone(&loop_shared);
        let handle = thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                thread_shared,
                AudioEngineOptions {
                    meter_interval_ms: 40,
                    enable_device_monitor: false,
                    idle_output_release_ms: 0,
                    playout_jitter_ms: 0,
                    simulate_no_devices: true,
                    virtual_output: None,
                },
            );
        });

        loop_shared.playing.store(false, Ordering::Release);
        let (reply_tx, reply_rx) = mpsc::channel();
        cmd_tx.send(ControlCommand::ListDevices(reply_tx)).unwrap();
        let _ = reply_rx.recv().unwrap();

        let deadline = Instant::now() + Duration::from_millis(200);
        while loop_shared.meter_bus.latest().playing && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !loop_shared.meter_bus.latest().playing,
            "control loop must publish terminal playing:false before blocking"
        );
        assert_eq!(loop_shared.meter_bus.latest().out_rms, 0.0);

        cmd_tx.send(ControlCommand::Shutdown).unwrap();
        handle.join().unwrap();
    }

    /// Verifies that `playback_epoch` incremented by `clear_playback()` safely discards
    /// pre-interrupt queued `ControlCommand::PushPlayback` items and resets `playing`/`out_rms`.
    #[test]
    fn playback_epoch_discards_stale_queued_push_after_clear() {
        let shared = Arc::new(SharedState::new(Some(MediaActivity::Inactive), 0));
        let (mut prod, _cons, ctrl) = spsc_ring(16);
        attach_playback_ring_control(&shared, ctrl.clone());

        let initial_epoch = shared.playback_epoch.load(Ordering::Acquire);
        let written = push_playback_samples_for_epoch(
            &shared,
            &mut prod,
            &[0.25; 10],
            initial_epoch,
            &PlaybackTag::Earcon,
            48_000,
        );
        assert_eq!(written, PushOutcome::Written(10));
        assert!(shared.playing.load(Ordering::Acquire));
        assert!(shared.meter_bus.latest().playing);

        let partial = push_playback_samples_for_epoch(
            &shared,
            &mut prod,
            &[0.25; 10],
            initial_epoch,
            &PlaybackTag::Earcon,
            48_000,
        );
        assert!(matches!(partial, PushOutcome::Written(n) if n > 0 && n < 10));

        // Simulate barge-in clear under the unified lock: bump epoch, clear ring, reset tracker & meter.
        {
            let mut state = shared.playback.lock().unwrap();
            let next_epoch = state.epoch.saturating_add(1);
            state.epoch = next_epoch;
            shared.playback_epoch.store(next_epoch, Ordering::Release);
            let _ = state.ctrl.as_ref().map(RingControl::clear);
            state.tracker.reset_for_epoch(next_epoch);
        }
        shared.playing.store(false, Ordering::Release);
        shared.set_out_rms(0.0);
        shared.meter_bus.publish(AudioMeterSnapshot::default());

        let stale_written = push_playback_samples_for_epoch(
            &shared,
            &mut prod,
            &[0.5; 8],
            initial_epoch,
            &PlaybackTag::Earcon,
            48_000,
        );
        assert_eq!(stale_written, PushOutcome::Cancelled);
        assert!(ctrl.is_empty());
        assert!(!shared.playing.load(Ordering::Acquire));
        assert_eq!(shared.current_out_rms(), 0.0);
        assert!(!shared.meter_bus.latest().playing);

        // Concurrent control-loop queue test: pre-queued stale `PushPlayback` commands
        // arriving after `playback_epoch` advances are discarded safely with `Cancelled`.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let loop_shared = Arc::new(SharedState::new(Some(MediaActivity::Inactive), 0));
        let epoch_before_clear = loop_shared.playback_epoch.load(Ordering::Acquire);

        let mut replies = Vec::new();
        for _ in 0..4 {
            let (reply_tx, reply_rx) = mpsc::channel();
            cmd_tx
                .send(ControlCommand::PushPlayback {
                    samples: vec![0.3; 240],
                    sample_rate_hz: 24_000,
                    channels: 1,
                    epoch: epoch_before_clear,
                    tag: PlaybackTag::Speech {
                        segment_id: "stale-seg".to_owned(),
                    },
                    mode: PushMode::BestEffort,
                    reply: reply_tx,
                })
                .unwrap();
            replies.push(reply_rx);
        }

        {
            let mut state = loop_shared.playback.lock().unwrap();
            let next_epoch = state.epoch.saturating_add(1);
            state.epoch = next_epoch;
            loop_shared
                .playback_epoch
                .store(next_epoch, Ordering::Release);
            state.tracker.reset_for_epoch(next_epoch);
        }
        loop_shared.playing.store(false, Ordering::Release);

        let thread_shared = Arc::clone(&loop_shared);
        let handle = thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                thread_shared,
                AudioEngineOptions {
                    meter_interval_ms: 40,
                    enable_device_monitor: false,
                    idle_output_release_ms: 0,
                    playout_jitter_ms: 0,
                    simulate_no_devices: true,
                    virtual_output: None,
                },
            );
        });

        for rx in replies {
            assert_eq!(rx.recv().unwrap().unwrap(), PushOutcome::Cancelled);
        }
        assert!(!loop_shared.playing.load(Ordering::Acquire));
        assert!(!loop_shared.meter_bus.latest().playing);

        cmd_tx.send(ControlCommand::Shutdown).unwrap();
        handle.join().unwrap();
    }

    /// Verifies >5.46 s long audio backpressure writing completes without truncation and
    /// `AudioEngine::playback_cursor()` tracks consumer progress accurately.
    #[test]
    fn engine_long_segment_over_5_46s_backpressure_writes_without_truncation() {
        let (engine, consumer_slot, _rebuilds) =
            make_virtual_engine(48_000, PLAYBACK_RING_SAMPLES, 0);
        let engine = Arc::new(engine);
        let epoch = engine.playback_epoch();

        // 6.0 s @ 24 kHz mono -> ~288,000 samples @ 48 kHz (> 262,144 ring capacity = 5.46 s!).
        let total_24k = 24_000 * 6;
        let pcm_24k: Vec<f32> = (0..total_24k)
            .map(|i| (TAU * 440.0 * i as f32 / 24_000.0).sin() * 0.3)
            .collect();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop_drain = Arc::new(AtomicBool::new(false));
        let consumed_total = Arc::new(AtomicU64::new(0));

        // Background consumer thread draining the virtual output ring in 2,400-sample chunks.
        let drain_slot = Arc::clone(&consumer_slot);
        let drain_stop = Arc::clone(&stop_drain);
        let drain_count = Arc::clone(&consumed_total);
        let drainer = thread::spawn(move || {
            let mut buf = [0.0f32; 2_400];
            while !drain_stop.load(Ordering::Acquire) {
                let mut popped_any = false;
                if let Ok(mut guard) = drain_slot.lock()
                    && let Some(cons) = guard.as_mut()
                {
                    let n = cons.pop_slice(&mut buf);
                    if n > 0 {
                        drain_count.fetch_add(n as u64, Ordering::AcqRel);
                        popped_any = true;
                    }
                }
                if !popped_any {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // Final drain after writer finishes.
            if let Ok(mut guard) = drain_slot.lock()
                && let Some(cons) = guard.as_mut()
            {
                loop {
                    let n = cons.pop_slice(&mut buf);
                    if n == 0 {
                        break;
                    }
                    drain_count.fetch_add(n as u64, Ordering::AcqRel);
                }
            }
        });

        let written = engine
            .push_segment_pcm_blocking("long-seg", epoch, &pcm_24k, 24_000, 1, &cancel)
            .expect("6s backpressure write must succeed without truncation");

        assert!(
            (287_990..=288_010).contains(&written),
            "expected ~288,000 native 48 kHz samples written (> 262,144 ring), got {written}"
        );

        stop_drain.store(true, Ordering::Release);
        drainer.join().unwrap();
        assert_eq!(consumed_total.load(Ordering::Acquire), written as u64);

        let cursor = engine.playback_cursor();
        assert_eq!(cursor.epoch, epoch);
        assert_eq!(cursor.segment_id, None);
        assert_eq!(cursor.completed_segment_ids, vec!["long-seg".to_owned()]);
    }

    /// Verifies mid-write epoch bump (barge-in) and `cancel` flag abort blocking writes promptly.
    #[test]
    fn engine_backpressure_write_aborts_immediately_on_epoch_clear_and_cancel() {
        // Small 4,096-sample ring so a 2 s write hits backpressure right away.
        let (engine, _consumer_slot, _rebuilds) = make_virtual_engine(48_000, 4_096, 0);
        let engine = Arc::new(engine);
        let pcm = vec![0.2f32; 48_000]; // 2 s @ 24 kHz -> 96,000 @ 48 kHz

        // Case 1: Abort via `clear_playback()` bumping epoch while blocked on backpressure.
        let epoch1 = engine.playback_epoch();
        let cancel1 = Arc::new(AtomicBool::new(false));
        let eng1 = Arc::clone(&engine);
        let c1 = Arc::clone(&cancel1);
        let pcm1 = pcm.clone();
        let writer1 = thread::spawn(move || {
            eng1.push_segment_pcm_blocking("seg-cancel-epoch", epoch1, &pcm1, 24_000, 1, &c1)
        });

        thread::sleep(Duration::from_millis(25));
        let t0 = Instant::now();
        let _ = engine.clear_playback();
        let res1 = writer1.join().unwrap();
        assert_eq!(res1, Err(AudioError::PlaybackCancelled));
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "epoch clear abort took too long: {:?}",
            t0.elapsed()
        );

        // Case 2: Abort via explicit `cancel` flag while blocked on backpressure.
        let epoch2 = engine.playback_epoch();
        let cancel2 = Arc::new(AtomicBool::new(false));
        let eng2 = Arc::clone(&engine);
        let c2 = Arc::clone(&cancel2);
        let writer2 = thread::spawn(move || {
            eng2.push_segment_pcm_blocking("seg-cancel-flag", epoch2, &pcm, 24_000, 1, &c2)
        });

        thread::sleep(Duration::from_millis(25));
        let t1 = Instant::now();
        cancel2.store(true, Ordering::Release);
        let res2 = writer2.join().unwrap();
        assert_eq!(res2, Err(AudioError::PlaybackCancelled));
        assert!(
            t1.elapsed() < Duration::from_millis(150),
            "cancel flag abort took too long: {:?}",
            t1.elapsed()
        );
    }

    /// Verifies `play_earcon` outputs audio into the ring buffer without polluting
    /// `SegmentPlaybackTracker` or `playback_cursor()`.
    #[test]
    fn engine_play_earcon_does_not_pollute_playback_cursor() {
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 65_536, 0);
        let epoch = engine.playback_epoch();

        // Play earcon first (~75 ms -> ~3,600 samples @ 48 kHz).
        let earcon_written = engine
            .play_earcon(EarconKind::PttStart)
            .expect("earcon must write to virtual ring");
        assert!(earcon_written > 3_000);

        // Immediately queue speech segment right after the earcon (200 ms @ 48 kHz = 9,600 samples).
        let speech_written = engine
            .push_playback_pcm_tagged(
                &vec![0.25f32; 9_600],
                48_000,
                1,
                epoch,
                PlaybackTag::Speech {
                    segment_id: "seg-after-earcon".to_owned(),
                },
            )
            .expect("speech push must succeed");
        assert_eq!(speech_written, 9_600);

        // While consumer is mid-earcon, `playback_cursor()` MUST NOT claim speech is playing!
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            let mut half_earcon = vec![0.0f32; earcon_written / 2];
            assert_eq!(cons.pop_slice(&mut half_earcon), earcon_written / 2);
            // Verify earcon actually has non-zero audio energy (flows to speaker & AEC3 ref).
            assert!(compute_rms(&half_earcon) > 0.01);
        }
        let during_earcon = engine.playback_cursor();
        assert_eq!(during_earcon.segment_id, None);
        assert_eq!(during_earcon.played_ms, 0);
        assert!(during_earcon.completed_segment_ids.is_empty());

        // Drain remainder of earcon + 100 ms (4,800 samples) of speech -> played_ms == 100 ms!
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            let remaining_earcon = earcon_written - (earcon_written / 2);
            let mut skip = vec![0.0f32; remaining_earcon + 4_800];
            assert_eq!(cons.pop_slice(&mut skip), remaining_earcon + 4_800);
        }
        let mid_speech = engine.playback_cursor();
        assert_eq!(mid_speech.segment_id.as_deref(), Some("seg-after-earcon"));
        assert_eq!(mid_speech.played_ms, 100);
    }

    /// Verifies `ActivePlayback` resets `MonoResampler` state when `playback_epoch` advances
    /// (closing M0-Cleanup Follow-up #1) so prior epoch samples never bleed across barge-in.
    #[test]
    fn engine_active_playback_resets_resampler_on_epoch_change() {
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 65_536, 0);

        // Epoch 0: push a non-zero constant DC chunk at 24 kHz -> 48 kHz so the resampler's
        // `prev_sample` is primed to `0.8` and `has_prev == true`.
        let epoch0 = engine.playback_epoch();
        let written0 = engine
            .push_playback_pcm_tagged(
                &[0.8f32; 64],
                24_000,
                1,
                epoch0,
                PlaybackTag::Speech {
                    segment_id: "seg-old".to_owned(),
                },
            )
            .unwrap();
        assert!(written0 > 100);

        // Barge-in clear bumps epoch to 1.
        let _ = engine.clear_playback();
        let epoch1 = engine.playback_epoch();
        assert_eq!(epoch1, epoch0 + 1);

        // Epoch 1: push silence / 0.0 followed by -0.5. If resampler were NOT reset,
        // interpolation from old `prev_sample = 0.8` to `0.0` would emit `~0.4` as sample 0!
        let written1 = engine
            .push_playback_pcm_tagged(
                &[0.0f32, -0.5, -0.5, -0.5],
                24_000,
                1,
                epoch1,
                PlaybackTag::Speech {
                    segment_id: "seg-new".to_owned(),
                },
            )
            .unwrap();
        assert!(written1 >= 4);

        let mut out = vec![0.0f32; written1];
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            assert_eq!(cons.pop_slice(&mut out), written1);
        }
        assert!(
            out[0].abs() < 1e-6,
            "resampler must reset on epoch change; first sample bled from previous epoch: {}",
            out[0]
        );
    }

    /// Verifies automatic idle output stream release after queue drains and seamless rebuild
    /// on the next `push_playback_pcm`.
    #[test]
    fn engine_idle_output_stream_releases_and_rebuilds_seamlessly() {
        let (engine, consumer_slot, rebuilds) = make_virtual_engine(48_000, 16_384, 80);
        assert!(!engine.is_output_stream_open());

        let epoch = engine.playback_epoch();
        let written = engine
            .push_playback_pcm_tagged(
                &vec![0.2f32; 960],
                48_000,
                1,
                epoch,
                PlaybackTag::Speech {
                    segment_id: "seg-idle".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(written, 960);
        assert!(engine.is_output_stream_open());
        assert_eq!(rebuilds.load(Ordering::Acquire), 1);

        // Simulate output callback draining all samples and setting `playing = false`.
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            let mut drain = vec![0.0f32; 960];
            assert_eq!(cons.pop_slice(&mut drain), 960);
        }
        engine.shared.playing.store(false, Ordering::Release);

        // Wait for idle output release (> 80 ms).
        let deadline = Instant::now() + Duration::from_millis(600);
        while engine.is_output_stream_open() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !engine.is_output_stream_open(),
            "idle output stream must be automatically released after timeout"
        );

        // Completed segment state must survive idle output release cleanly!
        let cursor_after_release = engine.playback_cursor();
        assert_eq!(cursor_after_release.segment_id, None);
        assert!(!cursor_after_release.is_playing);
        assert_eq!(
            cursor_after_release.completed_segment_ids,
            vec!["seg-idle".to_owned()]
        );

        // Next push must seamlessly rebuild the output stream with fresh ring cursor `0`.
        let written2 = engine
            .push_playback_pcm_tagged(
                &vec![0.3f32; 2_400],
                48_000,
                1,
                epoch,
                PlaybackTag::Speech {
                    segment_id: "seg-rebuilt".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(written2, 2_400);
        assert!(engine.is_output_stream_open());
        assert_eq!(rebuilds.load(Ordering::Acquire), 2);

        // Regression [R-1](c): old ring's `960` cursor must NOT leak into the rebuilt ring's
        // fresh `0`-based span; consumer has popped 0 samples on the new ring -> `played_ms == 0`.
        let cursor_rebuilt = engine.playback_cursor();
        assert_eq!(cursor_rebuilt.segment_id.as_deref(), Some("seg-rebuilt"));
        assert_eq!(cursor_rebuilt.played_ms, 0);
        assert_eq!(
            cursor_rebuilt.completed_segment_ids,
            vec!["seg-idle".to_owned()]
        );

        // Pop 480 samples (10 ms @ 48 kHz) from the rebuilt ring -> `played_ms == 10`.
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            let mut head = vec![0.0f32; 480];
            assert_eq!(cons.pop_slice(&mut head), 480);
        }
        let cursor_after_10ms = engine.playback_cursor();
        assert_eq!(cursor_after_10ms.segment_id.as_deref(), Some("seg-rebuilt"));
        assert_eq!(cursor_after_10ms.played_ms, 10);
        assert_eq!(
            cursor_after_10ms.completed_segment_ids,
            vec!["seg-idle".to_owned()]
        );
    }

    /// Regression [R-1](b): concurrent `clear_playback()` and `playback_cursor()` polling
    /// must NEVER falsely mark unplayed discarded segments as completed (`completed_segment_ids`).
    #[test]
    fn engine_concurrent_clear_playback_never_false_completes_discarded_segments() {
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 65_536, 0);
        let engine = Arc::new(engine);
        let stop = Arc::new(AtomicBool::new(false));
        let false_completions = Arc::new(AtomicU64::new(0));

        // Spawn 2 reader threads hammering `playback_cursor()` concurrently with push + clear.
        let mut readers = Vec::new();
        for _ in 0..2 {
            let eng = Arc::clone(&engine);
            let st = Arc::clone(&stop);
            let fc = Arc::clone(&false_completions);
            readers.push(thread::spawn(move || {
                while !st.load(Ordering::Acquire) {
                    let cur = eng.playback_cursor();
                    if !cur.completed_segment_ids.is_empty() {
                        fc.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }

        // Push unplayed speech segments and immediately interrupt with `clear_playback()` across
        // 80 cycles; consumer only advances after clear so NO segment is ever actually played.
        let payload = vec![0.2f32; 4_800];
        for iter in 0..80u32 {
            let epoch = engine.playback_epoch();
            let written = engine
                .push_playback_pcm_tagged(
                    &payload,
                    48_000,
                    1,
                    epoch,
                    PlaybackTag::Speech {
                        segment_id: format!("seg-unplayed-{iter}"),
                    },
                )
                .unwrap();
            assert_eq!(written, 4_800);
            let _ = engine.clear_playback();

            // Simulate next audio callback reclaiming discarded slots (never reading audio).
            if let Ok(mut guard) = consumer_slot.lock()
                && let Some(cons) = guard.as_mut()
            {
                let mut scratch = [0.0f32; 64];
                assert_eq!(cons.pop_slice(&mut scratch), 0);
            }
        }

        stop.store(true, Ordering::Release);
        for h in readers {
            h.join().unwrap();
        }
        assert_eq!(
            false_completions.load(Ordering::Acquire),
            0,
            "clear_playback() must never let concurrent playback_cursor() report discarded segments as completed"
        );
    }

    /// Regression [R-2](a): after a full ring is cleared via `clear_playback()`, an immediate
    /// `play_earcon()` waits for the next output callback (~6 ms) to advance `read_pos` and
    /// writes the entire enveloped earcon atomically with zero truncation or click/pop.
    #[test]
    fn engine_play_earcon_after_full_ring_clear_waits_for_callback_without_truncation() {
        // 8,192-sample ring @ 48 kHz; fill completely so `free_len == 0`.
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 8_192, 0);
        let engine = Arc::new(engine);
        let epoch0 = engine.playback_epoch();

        let filled = engine
            .push_playback_pcm_tagged(
                &vec![0.3f32; 8_192],
                48_000,
                1,
                epoch0,
                PlaybackTag::Speech {
                    segment_id: "seg-full".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(filled, 8_192);

        // User interrupts with PTT: `clear_playback()` sets `discard_before = 8_192`,
        // but `free_len` stays 0 until the audio callback runs `pop_slice()`.
        let clear = engine.clear_playback();
        assert_eq!(clear.discarded_samples, 8_192);

        // Simulate audio callback waking up 6 ms later, reclaiming discarded slots, then
        // letting `play_earcon()` write the complete waveform.
        let slot_clone = Arc::clone(&consumer_slot);
        let callback_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(6));
            let mut guard = slot_clone.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            let mut scratch = [0.0f32; 256];
            // Discarded audio yields 0 samples while advancing `read_pos` to `8_192`.
            assert_eq!(cons.pop_slice(&mut scratch), 0);
        });

        let expected_earcon_24k = synthesize_earcon_pcm(EarconKind::PttStart, 24_000);
        let mut ref_rs = MonoResampler::new(24_000, 48_000);
        let mut expected_48k = Vec::new();
        ref_rs.process_mono(&expected_earcon_24k, &mut expected_48k);

        let written = engine
            .play_earcon(EarconKind::PttStart)
            .expect("earcon must succeed after callback frees discarded ring slots");
        callback_thread.join().unwrap();

        assert_eq!(
            written,
            expected_48k.len(),
            "earcon must be written intact without truncation"
        );

        let mut played = vec![0.0f32; written];
        {
            let mut guard = consumer_slot.lock().unwrap();
            let cons = guard.as_mut().unwrap();
            assert_eq!(cons.pop_slice(&mut played), written);
        }
        assert!(
            played.first().copied().unwrap().abs() < 1e-4,
            "earcon leading sample must start smoothly near 0, got {}",
            played[0]
        );
        assert!(
            played.last().copied().unwrap().abs() < 1e-4,
            "earcon trailing sample must decay smoothly to 0 (no click/pop), got {}",
            played[written - 1]
        );
        assert!(compute_rms(&played) > 0.01);
        // Must still never pollute SegmentPlaybackTracker.
        let cursor = engine.playback_cursor();
        assert_eq!(cursor.segment_id, None);
        assert!(cursor.completed_segment_ids.is_empty());
    }

    /// Regression [R-2](b): when the ring remains full and no output callback advances
    /// `read_pos` (stalled device), `play_earcon()` returns cleanly within the short timeout
    /// without deadlocking and without writing a truncated half-earcon.
    #[test]
    fn engine_play_earcon_stalled_full_ring_times_out_cleanly_with_zero_partial_write() {
        let (engine, _consumer_slot, _rebuilds) = make_virtual_engine(48_000, 8_192, 0);
        let epoch0 = engine.playback_epoch();
        let filled = engine
            .push_playback_pcm_tagged(
                &vec![0.3f32; 8_192],
                48_000,
                1,
                epoch0,
                PlaybackTag::Speech {
                    segment_id: "seg-stalled".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(filled, 8_192);
        let _ = engine.clear_playback();

        // No consumer pops from the ring -> `free_len` stays 0.
        let started = Instant::now();
        let written = engine
            .play_earcon(EarconKind::PttStart)
            .expect("stalled earcon timeout must return Ok(0) cleanly");
        let elapsed = started.elapsed();

        assert_eq!(written, 0, "must not write a truncated partial earcon");
        assert!(
            elapsed >= EARCON_BACKPRESSURE_TIMEOUT && elapsed < Duration::from_millis(300),
            "unexpected earcon timeout duration: {elapsed:?}"
        );
        let state = engine.shared.playback.lock().unwrap();
        assert!(
            state.ctrl.as_ref().unwrap().is_empty(),
            "no partial earcon samples may be queued in the ring"
        );
    }

    /// Verifies follow-up Bluetooth mic rule: Bluetooth output + built-in mic is NOT flagged
    /// as Bluetooth capture, while Bluetooth capture device IS flagged.
    #[test]
    fn resolve_input_transport_respects_configured_builtin_mic_over_bluetooth_default() {
        let list = AudioDeviceList {
            inputs: vec![
                AudioDeviceInfo {
                    id: "coreaudio:AirPodsMic".to_owned(),
                    name: "AirPods Pro".to_owned(),
                    is_default: true,
                    kind: AudioDeviceKind::Input,
                    sample_rate_hz: Some(16_000),
                    channels: Some(1),
                    transport: AudioTransport::Bluetooth,
                },
                AudioDeviceInfo {
                    id: "coreaudio:BuiltInMicrophoneDevice".to_owned(),
                    name: "MacBook Pro Microphone".to_owned(),
                    is_default: false,
                    kind: AudioDeviceKind::Input,
                    sample_rate_hz: Some(48_000),
                    channels: Some(1),
                    transport: AudioTransport::BuiltIn,
                },
            ],
            outputs: vec![AudioDeviceInfo {
                id: "coreaudio:AirPodsOut".to_owned(),
                name: "AirPods Pro".to_owned(),
                is_default: true,
                kind: AudioDeviceKind::Output,
                sample_rate_hz: Some(48_000),
                channels: Some(2),
                transport: AudioTransport::Bluetooth,
            }],
        };

        // Default input falls on AirPods -> Bluetooth capture!
        let default_in = resolve_input_transport_from_list(Some(&list), None);
        assert_eq!(default_in, AudioTransport::Bluetooth);
        assert!(is_bluetooth_transport(default_in));

        // Explicit built-in mic override while output stays Bluetooth -> NOT Bluetooth capture!
        let pinned_in = resolve_input_transport_from_list(
            Some(&list),
            Some("coreaudio:BuiltInMicrophoneDevice"),
        );
        assert_eq!(pinned_in, AudioTransport::BuiltIn);
        assert!(!is_bluetooth_transport(pinned_in));
    }

    /// M5-PR1: Verifies AEC3 `set_playback_keepalive(true)` suppresses idle output release
    /// and `set_playback_keepalive(false)` immediately restores normal idle release.
    #[test]
    fn playback_keepalive_suppresses_and_restores_idle_output_release() {
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 16_384, 40);
        engine.set_playback_keepalive(true);
        assert!(engine.is_playback_keepalive());

        let deadline = Instant::now() + Duration::from_millis(200);
        while !engine.is_output_stream_open() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            engine.is_output_stream_open(),
            "set_playback_keepalive(true) must open and hold virtual output stream"
        );

        // Push a short burst and drain it completely so output is idle.
        let epoch = engine.playback_epoch();
        let written = engine
            .push_playback_pcm_tagged(
                &[0.25f32; 240],
                24_000,
                1,
                epoch,
                PlaybackTag::Speech {
                    segment_id: "live-keepalive".to_owned(),
                },
            )
            .unwrap();
        assert!(written > 0);
        if let Ok(mut guard) = consumer_slot.lock()
            && let Some(cons) = guard.as_mut()
        {
            let mut drain = [0.0f32; 1024];
            let _ = cons.pop_slice(&mut drain);
        }
        engine.shared.playing.store(false, Ordering::Release);

        // Wait well beyond idle_output_release_ms (40ms): stream MUST stay open!
        thread::sleep(Duration::from_millis(120));
        assert!(
            engine.is_output_stream_open(),
            "output stream must remain open while keepalive is enabled"
        );

        // Disable keepalive -> idle release must close the output stream promptly.
        engine.set_playback_keepalive(false);
        assert!(!engine.is_playback_keepalive());
        let release_deadline = Instant::now() + Duration::from_millis(300);
        while engine.is_output_stream_open() && Instant::now() < release_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !engine.is_output_stream_open(),
            "output stream must release promptly once keepalive is disabled"
        );
    }

    /// M5-PR1: Verifies ~70ms playout jitter pre-roll watermark and explicit flush release.
    #[test]
    fn playout_jitter_buffer_holds_until_watermark_or_flush() {
        let rate = 24_000u32;
        let shared = Arc::new(SharedState::new(
            Some(MediaActivity::Inactive),
            DEFAULT_PLAYOUT_JITTER_MS, // 70ms => 1,680 samples @ 24kHz
        ));
        let (mut prod, mut cons, ctrl) = spsc_ring(16_384);
        attach_playback_ring_control(&shared, ctrl);
        let ref_slot: Mutex<Option<RingProducer>> = Mutex::new(None);
        let mut playout = OutputPlayoutState::new(rate, 0);

        // Push 40ms (960 samples < 1,680 watermark): callback must output silence and keep samples buffered.
        assert_eq!(prod.push_slice(&vec![0.4f32; 960]), 960);
        let mut out = vec![1.0f32; 240];
        fill_output_f32(&mut out, 1, &mut cons, &shared, &ref_slot, &mut playout);
        assert!(
            out.iter().all(|&s| s == 0.0),
            "sub-70ms pre-roll must emit silence while accumulating jitter buffer"
        );
        assert_eq!(cons.occupied_len(), 960);
        assert!(shared.playing.load(Ordering::Acquire));

        // Push another 40ms (total 1,920 >= 1,680 watermark): callback must release audio immediately!
        assert_eq!(prod.push_slice(&vec![0.4f32; 960]), 960);
        fill_output_f32(&mut out, 1, &mut cons, &shared, &ref_slot, &mut playout);
        assert!(
            out.iter().all(|&s| (s - 0.4).abs() < 1e-6),
            "once >= 70ms is buffered, audio must play cleanly"
        );

        // Drain the rest so jitter buffer re-arms for next burst.
        let mut drain = vec![0.0f32; 2_048];
        fill_output_f32(&mut drain, 1, &mut cons, &shared, &ref_slot, &mut playout);
        assert_eq!(cons.occupied_len(), 0);

        // Push a short 20ms tail (480 samples < 1,680) and explicitly flush (e.g. turnComplete):
        assert_eq!(prod.push_slice(&vec![0.3f32; 480]), 480);
        shared.playout_flush_seq.fetch_add(1, Ordering::AcqRel);
        let mut flushed_out = vec![0.0f32; 480];
        fill_output_f32(
            &mut flushed_out,
            1,
            &mut cons,
            &shared,
            &ref_slot,
            &mut playout,
        );
        assert!(
            flushed_out.iter().all(|&s| (s - 0.3).abs() < 1e-6),
            "explicit flush must release sub-70ms tail immediately"
        );
    }

    /// M5-PR1 Required-2 regression: default `playout_jitter_ms == 0` plays `< 70ms` Cascade
    /// clips immediately through `OutputPlayoutState::render_mono_into` without `flush_playback()`
    /// and releases the idle output stream; when `70ms` jitter is enabled, `~120ms` starvation
    /// failsafe prevents permanent deadlock even if `flush_playback()` is omitted.
    #[test]
    fn default_zero_jitter_consumes_short_cascade_audio_and_starvation_failsafe_unblocks_live_tail()
    {
        assert_eq!(AudioEngineOptions::default().playout_jitter_ms, 0);

        // 1. Default Cascade path (0ms jitter): 30ms clip @ 24kHz (720 samples < 70ms) plays
        //    immediately without flush_playback() and allows idle release!
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(24_000, 16_384, 40);
        assert_eq!(engine.playout_jitter_ms(), 0);
        let epoch = engine.playback_epoch();
        let written = engine
            .push_playback_pcm_tagged(
                &vec![0.35f32; 720],
                24_000,
                1,
                epoch,
                PlaybackTag::Speech {
                    segment_id: "short-cascade".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(written, 720);

        let mut cons = consumer_slot.lock().unwrap().take().unwrap();
        let ref_slot: Mutex<Option<RingProducer>> = Mutex::new(None);
        let mut playout = OutputPlayoutState::new(24_000, epoch);
        let mut out = vec![0.0f32; 720];
        fill_output_f32(&mut out, 1, &mut cons, &engine.shared, &ref_slot, &mut playout);
        assert!(
            out.iter().all(|&s| (s - 0.35).abs() < 1e-5),
            "default 0ms jitter must play short <70ms Cascade clip immediately"
        );
        // One more callback renders silence and drops playing=false so idle release fires.
        let mut silence = vec![1.0f32; 240];
        fill_output_f32(
            &mut silence,
            1,
            &mut cons,
            &engine.shared,
            &ref_slot,
            &mut playout,
        );
        assert!(!engine.is_playing());
        let deadline = Instant::now() + Duration::from_millis(300);
        while engine.is_output_stream_open() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !engine.is_output_stream_open(),
            "short Cascade clip must drain cleanly and release idle output stream"
        );

        // 2. Live 70ms jitter path WITHOUT flush_playback(): 20ms tail (480 samples) stalls
        //    initially during pre-roll, then auto-releases after ~120ms starvation failsafe.
        let shared_live = Arc::new(SharedState::new(
            Some(MediaActivity::Inactive),
            DEFAULT_PLAYOUT_JITTER_MS,
        ));
        let (mut prod, mut cons_live, ctrl_live) = spsc_ring(8_192);
        attach_playback_ring_control(&shared_live, ctrl_live);
        let mut playout_live = OutputPlayoutState::new(24_000, 0);
        assert_eq!(prod.push_slice(&vec![0.5f32; 480]), 480);

        // First 100ms (10 x 240 samples = 2,400 < 2,880 = 120ms): still buffering silence.
        let mut chunk = vec![0.0f32; 240];
        for _ in 0..10 {
            fill_output_f32(
                &mut chunk,
                1,
                &mut cons_live,
                &shared_live,
                &ref_slot,
                &mut playout_live,
            );
            assert!(chunk.iter().all(|&s| s == 0.0));
        }
        assert_eq!(cons_live.occupied_len(), 480);

        // Next 40ms crosses 120ms stagnation threshold -> auto-releases without flush_playback()!
        let mut released_non_zero = 0usize;
        for _ in 0..4 {
            fill_output_f32(
                &mut chunk,
                1,
                &mut cons_live,
                &shared_live,
                &ref_slot,
                &mut playout_live,
            );
            released_non_zero += chunk.iter().filter(|&&s| (s - 0.5).abs() < 1e-5).count();
        }
        assert_eq!(
            released_non_zero, 480,
            "120ms starvation failsafe must release stuck <70ms tail without deadlock"
        );
        assert_eq!(cons_live.occupied_len(), 0);
    }

    /// M5-PR1: Verifies lock-free ~2ms linear de-click fade-out on `clear_playback()` epoch jump
    /// and strict `PlaybackCancelled` zero-write rejection for stale epochs.
    #[test]
    fn playout_declick_fade_out_on_clear_and_stale_epoch_rejection() {
        let (engine, consumer_slot, _rebuilds) = make_virtual_engine(48_000, 16_384, 0);
        engine.set_playout_jitter_ms(0);
        let epoch0 = engine.playback_epoch();
        // Fill steady DC signal at 0.8 (resampled 48k -> 48k 1:1).
        let written = engine
            .push_playback_pcm_tagged(
                &vec![0.8f32; 2_048],
                48_000,
                1,
                epoch0,
                PlaybackTag::Speech {
                    segment_id: "declick-seg".to_owned(),
                },
            )
            .unwrap();
        assert_eq!(written, 2_048);

        let mut cons = consumer_slot.lock().unwrap().take().unwrap();
        let ref_slot: Mutex<Option<RingProducer>> = Mutex::new(None);
        let mut playout = OutputPlayoutState::new(48_000, epoch0);

        // Render first 256 samples -> steady 0.8.
        let mut block1 = vec![0.0f32; 256];
        fill_output_f32(
            &mut block1,
            1,
            &mut cons,
            &engine.shared,
            &ref_slot,
            &mut playout,
        );
        assert!((block1[255] - 0.8).abs() < 1e-5);

        // Trigger barge-in clear!
        let _ = engine.clear_playback();
        let epoch1 = engine.playback_epoch();
        assert_eq!(epoch1, epoch0 + 1);

        // Stale epoch write MUST fail with PlaybackCancelled and zero ring writes.
        let stale_err = engine.push_playback_pcm_tagged(
            &[0.5f32; 128],
            48_000,
            1,
            epoch0,
            PlaybackTag::Speech {
                segment_id: "stale".to_owned(),
            },
        );
        assert_eq!(stale_err, Err(AudioError::PlaybackCancelled));
        assert_eq!(cons.occupied_len(), 0);

        // Next callback block must linearly fade from ~0.8 -> 0.0 over ~2ms (96 samples @ 48kHz).
        let mut block2 = vec![0.0f32; 256];
        fill_output_f32(
            &mut block2,
            1,
            &mut cons,
            &engine.shared,
            &ref_slot,
            &mut playout,
        );
        let fade_len = 96usize;
        assert!(block2[0] > 0.78 && block2[0] < 0.8);
        assert_eq!(block2[fade_len - 1], 0.0);
        assert!(block2[fade_len..].iter().all(|&s| s == 0.0));
        // Every consecutive step during the 2ms ramp must be strictly monotonically decreasing
        // with bounded slope (eliminating click discontinuity).
        let max_step = (0.8 / fade_len as f32) + 1e-4;
        let mut prev = 0.8f32;
        for &s in &block2[..fade_len] {
            assert!(s <= prev, "fade must decrease monotonically");
            assert!(
                (prev - s) <= max_step,
                "fade step {} exceeded bounded linear slope {}",
                prev - s,
                max_step
            );
            prev = s;
        }
    }
}
