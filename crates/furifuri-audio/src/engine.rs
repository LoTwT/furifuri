//! Production local audio engine owning `cpal` I/O, lock-free playback buffering,
//! pure-Rust `sonora` AEC3 processing, 25 Hz metering, and default-device hot-swap.
//!
//! Key invariants:
//! 1. Idle zero-capture: constructing [`AudioEngine`] never opens a microphone stream.
//! 2. Real-time callback safety: `cpal` input/output callbacks perform zero heap
//!    allocations and zero blocking locks.
//! 3. Data-plane isolation: processed 16 kHz mono PCM frames stay strictly inside Rust;
//!    only 20–30 Hz [`AudioMeterSnapshot`] updates cross into UI subscribers.
//! 4. Instant playback interrupt: `clear_playback()` discards queued samples in O(1)
//!    via an atomic watermark (`<= 10 ms` target including hardware buffer period).

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, SampleFormat, Stream, StreamConfig as CpalStreamConfig};

use crate::aec::{AecConfig, AecProcessor, compute_rms};
use crate::device_monitor::DefaultDeviceMonitor;
use crate::error::AudioError;
use crate::meter::{MeterBus, MeterDownsampler, MeterSubscription};
use crate::resampler::MonoResampler;
use crate::ring_buffer::{RingConsumer, RingControl, RingProducer, spsc_ring};
use crate::types::{
    AudioDeviceInfo, AudioDeviceKind, AudioDeviceList, AudioMeterSnapshot, CAPTURE_FRAME_SAMPLES,
    CAPTURE_SAMPLE_RATE_HZ, CaptureConfig, CaptureFrame, CaptureStartReport, CaptureStopReport,
    DEFAULT_METER_INTERVAL_MS, PlaybackClearReport, f32_to_i16,
};

/// Playback ring capacity in mono samples (~4 seconds at 48 kHz, rounded to 262,144).
const PLAYBACK_RING_SAMPLES: usize = 262_144;

/// Raw capture ring capacity (~1 second at 48 kHz mono, rounded to 65,536).
const CAPTURE_RING_SAMPLES: usize = 65_536;

/// Render-reference ring capacity (~1 second at 48 kHz mono, rounded to 65,536).
const RENDER_REF_RING_SAMPLES: usize = 65_536;

/// Stack-allocated chunk size used inside real-time `cpal` callbacks (zero heap alloc).
const RT_STACK_CHUNK: usize = 256;

/// Internal Rust-only callback receiving cleaned 10 ms 16 kHz mono PCM frames.
pub type CaptureFrameSink = Arc<dyn Fn(&CaptureFrame) + Send + Sync + 'static>;

/// Engine configuration options.
#[derive(Debug, Clone)]
pub struct AudioEngineOptions {
    /// Meter emission cadence in ms (clamped to 33–50 ms -> 20–30 Hz).
    pub meter_interval_ms: u64,
    /// Enable OS default-device hot-swap listener.
    pub enable_device_monitor: bool,
    /// Internal test mode: simulate a host with zero audio input/output devices.
    pub(crate) simulate_no_devices: bool,
}

impl Default for AudioEngineOptions {
    fn default() -> Self {
        Self {
            meter_interval_ms: DEFAULT_METER_INTERVAL_MS,
            enable_device_monitor: true,
            simulate_no_devices: false,
        }
    }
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
        reply: mpsc::Sender<Result<(), AudioError>>,
    },
    DefaultDeviceChanged(AudioDeviceKind),
    Shutdown,
}

struct SharedState {
    capturing: AtomicBool,
    playing: AtomicBool,
    out_rms_bits: AtomicU32,
    output_rate_hz: AtomicU32,
    hotswap_rebuilds: AtomicU64,
    playback_ctrl: Mutex<Option<RingControl>>,
    capture_sink: Mutex<Option<CaptureFrameSink>>,
    meter_bus: MeterBus,
}

impl SharedState {
    fn new() -> Self {
        Self {
            capturing: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            out_rms_bits: AtomicU32::new(0),
            output_rate_hz: AtomicU32::new(48_000),
            hotswap_rebuilds: AtomicU64::new(0),
            playback_ctrl: Mutex::new(None),
            capture_sink: Mutex::new(None),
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
}

struct ActiveCapture {
    config: CaptureConfig,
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
    _stream: Stream,
    producer: RingProducer,
    resampler: Option<MonoResampler>,
    native_rate_hz: u32,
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
        let shared = Arc::new(SharedState::new());

        let monitor = if options.enable_device_monitor && !options.simulate_no_devices {
            let tx = cmd_tx.clone();
            Some(DefaultDeviceMonitor::start(Box::new(move |kind| {
                let _ = tx.send(ControlCommand::DefaultDeviceChanged(kind));
            })))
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
            simulate_no_devices: true,
        })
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

    /// Reads the latest 20–30 Hz audio meter snapshot.
    pub fn meter_snapshot(&self) -> AudioMeterSnapshot {
        self.shared.meter_bus.latest()
    }

    /// Creates an async Waker-driven subscription to 20–30 Hz meter snapshots.
    pub fn subscribe_meters(&self) -> MeterSubscription {
        self.shared.meter_bus.subscribe()
    }

    /// Enumerates all available host input and output devices.
    pub fn list_devices(&self) -> Result<AudioDeviceList, AudioError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::ListDevices(reply_tx))?;
        reply_rx.recv().map_err(|_| AudioError::EngineClosed)?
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

    /// Streams PCM samples (e.g. `24 kHz` or `48 kHz`) into the lock-free playback ring buffer.
    pub fn push_playback_pcm(
        &self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
    ) -> Result<(), AudioError> {
        if sample_rate_hz == 0 || channels == 0 {
            return Err(AudioError::InvalidConfig(
                "sample_rate_hz and channels must be non-zero".to_owned(),
            ));
        }
        if samples.is_empty() {
            return Ok(());
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::PushPlayback {
            samples: samples.to_vec(),
            sample_rate_hz,
            channels,
            reply: reply_tx,
        })?;
        reply_rx.recv().map_err(|_| AudioError::EngineClosed)?
    }

    /// Generates and queues a clean diagnostic sine wave (defaulting to 24 kHz mono) for playback testing.
    pub fn play_test_tone(
        &self,
        freq_hz: f32,
        duration_ms: u32,
        sample_rate_hz: u32,
        amplitude: f32,
    ) -> Result<(), AudioError> {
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
    /// Executes in O(1) via an atomic discard watermark so barge-in interruption
    /// completes well within the `<= 10 ms` budget.
    pub fn clear_playback(&self) -> PlaybackClearReport {
        let started = Instant::now();
        let discarded = self
            .shared
            .playback_ctrl
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(RingControl::clear))
            .unwrap_or(0);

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

fn run_control_loop(
    cmd_rx: mpsc::Receiver<ControlCommand>,
    shared: Arc<SharedState>,
    options: AudioEngineOptions,
) {
    let mut active_capture: Option<ActiveCapture> = None;
    let mut active_playback: Option<ActivePlayback> = None;
    let render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>> = Arc::new(Mutex::new(None));
    let mut playback_downsampler = MeterDownsampler::new(options.meter_interval_ms);
    let tick = Duration::from_millis(options.meter_interval_ms.clamp(33, 50));

    loop {
        let recv_result = if shared.playing.load(Ordering::Acquire) && active_capture.is_none() {
            match cmd_rx.recv_timeout(tick) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Publish playback-only 25 Hz meter updates while tone/TTS is playing.
                    let still_playing = shared.playing.load(Ordering::Acquire);
                    let out_rms = if still_playing {
                        shared.current_out_rms()
                    } else {
                        0.0
                    };
                    if let Some(snap) = playback_downsampler.push(
                        Instant::now(),
                        AudioMeterSnapshot {
                            in_rms: 0.0,
                            out_rms,
                            vad_active: false,
                            capturing: false,
                            playing: still_playing,
                        },
                    ) {
                        shared.meter_bus.publish(snap);
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            cmd_rx.recv().ok()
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
                    Ok((capture, report)) => {
                        active_capture = Some(capture);
                        shared.capturing.store(true, Ordering::Release);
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
                        let _ = reply.send(Err(err));
                    }
                }
            }
            ControlCommand::StopCapture { reply } => {
                let started = Instant::now();
                let was_capturing = active_capture.is_some();
                if let Some(cap) = active_capture.take() {
                    cap.stop();
                }
                shared.capturing.store(false, Ordering::Release);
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
                let _ = reply.send(CaptureStopReport {
                    was_capturing,
                    close_ms: started.elapsed().as_secs_f64() * 1000.0,
                });
            }
            ControlCommand::PushPlayback {
                samples,
                sample_rate_hz,
                channels,
                reply,
            } => {
                if options.simulate_no_devices {
                    let _ = reply.send(Err(AudioError::NoOutputDevice));
                    continue;
                }

                if active_playback.is_none() {
                    match start_cpal_playback(
                        Arc::clone(&shared),
                        Arc::clone(&render_ref_prod_slot),
                    ) {
                        Ok(pb) => active_playback = Some(pb),
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            continue;
                        }
                    }
                }

                if let Some(pb) = active_playback.as_mut() {
                    let native_rate = pb.native_rate_hz;
                    let mut mono_resampled = Vec::with_capacity(
                        ((samples.len() / channels.max(1) as usize) as u64 * native_rate as u64
                            / sample_rate_hz.max(1) as u64) as usize
                            + 16,
                    );

                    let needs_new_resampler = pb
                        .resampler
                        .as_ref()
                        .is_none_or(|r| r.in_rate() != sample_rate_hz || r.out_rate() != native_rate);
                    if needs_new_resampler {
                        pb.resampler = Some(MonoResampler::new(sample_rate_hz, native_rate));
                    }
                    if let Some(resampler) = pb.resampler.as_mut() {
                        resampler.process_interleaved(
                            &samples,
                            channels as usize,
                            &mut mono_resampled,
                        );
                    }

                    pb.producer.push_slice(&mono_resampled);
                    shared.playing.store(true, Ordering::Release);
                    let _ = reply.send(Ok(()));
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
                                Ok((rebuilt, _)) => {
                                    active_capture = Some(rebuilt);
                                    shared.capturing.store(true, Ordering::Release);
                                    shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    shared.capturing.store(false, Ordering::Release);
                                    shared.meter_bus.publish(AudioMeterSnapshot {
                                        in_rms: 0.0,
                                        out_rms: shared.current_out_rms(),
                                        vad_active: false,
                                        capturing: false,
                                        playing: shared.playing.load(Ordering::Acquire),
                                    });
                                }
                            }
                        }
                    }
                    AudioDeviceKind::Output => {
                        if active_playback.take().is_some() {
                            match start_cpal_playback(
                                Arc::clone(&shared),
                                Arc::clone(&render_ref_prod_slot),
                            ) {
                                Ok(rebuilt) => {
                                    active_playback = Some(rebuilt);
                                    shared.hotswap_rebuilds.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    shared.playing.store(false, Ordering::Release);
                                    shared.set_out_rms(0.0);
                                }
                            }
                        }
                    }
                }
            }
            ControlCommand::Shutdown => break,
        }
    }

    if let Some(cap) = active_capture.take() {
        cap.stop();
    }
    drop(active_playback);
    shared.capturing.store(false, Ordering::Release);
    shared.playing.store(false, Ordering::Release);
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
            inputs.push(AudioDeviceInfo {
                is_default: default_in_id.as_deref() == Some(id.as_str()),
                id,
                name,
                kind: AudioDeviceKind::Input,
                sample_rate_hz: cfg.as_ref().map(|c| c.sample_rate()),
                channels: cfg.as_ref().map(|c| c.channels()),
            });
        }
    }

    let mut outputs = Vec::new();
    if let Ok(iter) = host.output_devices() {
        for dev in iter {
            let id = device_id_string(&dev);
            let name = device_name_string(&dev);
            let cfg = dev.default_output_config().ok();
            outputs.push(AudioDeviceInfo {
                is_default: default_out_id.as_deref() == Some(id.as_str()),
                id,
                name,
                kind: AudioDeviceKind::Output,
                sample_rate_hz: cfg.as_ref().map(|c| c.sample_rate()),
                channels: cfg.as_ref().map(|c| c.channels()),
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
) -> Result<(ActiveCapture, CaptureStartReport), AudioError> {
    let started = Instant::now();
    let host = cpal::default_host();
    let device = resolve_input_device(&host, config.device_id.as_deref())?;
    let device_id = device_id_string(&device);
    let device_name = device_name_string(&device);

    let supported = device
        .default_input_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    let sample_format = supported.sample_format();
    let native_rate = supported.sample_rate();
    let native_channels = supported.channels().max(1);
    let stream_cfg: CpalStreamConfig = supported.into();

    let (mut cap_prod, mut cap_cons, _cap_ctrl) = spsc_ring(CAPTURE_RING_SAMPLES);
    let (ref_prod, mut ref_cons, _ref_ctrl) = spsc_ring(RENDER_REF_RING_SAMPLES);
    if let Ok(mut guard) = render_ref_prod_slot.lock() {
        *guard = Some(ref_prod);
    }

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

    let open_ms = started.elapsed().as_secs_f64() * 1000.0;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let dsp_stop = Arc::clone(&stop_flag);
    let dsp_shared = Arc::clone(&shared);
    let aec_cfg = AecConfig {
        aec_enabled: config.aec_enabled,
        noise_suppression: config.noise_suppression,
        agc2_enabled: config.agc2_enabled,
    };

    let dsp_thread = thread::Builder::new()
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
        })
        .map_err(|e| AudioError::StreamPlay(format!("failed to spawn DSP thread: {e}")))?;

    let report = CaptureStartReport {
        device_id,
        device_name,
        native_sample_rate_hz: native_rate,
        native_channels,
        open_ms,
    };

    Ok((
        ActiveCapture {
            config,
            _stream: stream,
            stop_flag,
            dsp_thread: Some(dsp_thread),
            render_ref_prod_slot,
        },
        report,
    ))
}

fn start_cpal_playback(
    shared: Arc<SharedState>,
    render_ref_prod_slot: Arc<Mutex<Option<RingProducer>>>,
) -> Result<ActivePlayback, AudioError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(AudioError::NoOutputDevice)?;
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;
    let sample_format = supported.sample_format();
    let native_rate = supported.sample_rate();
    let native_channels = supported.channels().max(1) as usize;
    let stream_cfg: CpalStreamConfig = supported.into();

    shared.output_rate_hz.store(native_rate, Ordering::Release);

    let (prod, mut cons, ctrl) = spsc_ring(PLAYBACK_RING_SAMPLES);
    if let Ok(mut guard) = shared.playback_ctrl.lock() {
        *guard = Some(ctrl);
    }

    let cb_shared = Arc::clone(&shared);
    let ref_slot = Arc::clone(&render_ref_prod_slot);
    let err_fn = |err: cpal::Error| {
        let _ = err;
    };

    // Real-time output callbacks perform ZERO heap allocations and ZERO blocking locks.
    let stream = match sample_format {
        SampleFormat::F32 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [f32], _| {
                    fill_output_f32(data, native_channels, &mut cons, &cb_shared, &ref_slot);
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::I16 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [i16], _| {
                    fill_output_i16(data, native_channels, &mut cons, &cb_shared, &ref_slot);
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioError::StreamBuild(e.to_string()))?,
        SampleFormat::U16 => device
            .build_output_stream(
                stream_cfg,
                move |data: &mut [u16], _| {
                    fill_output_u16(data, native_channels, &mut cons, &cb_shared, &ref_slot);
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

    Ok(ActivePlayback {
        _stream: stream,
        producer: prod,
        resampler: None,
        native_rate_hz: native_rate,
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

fn fill_output_f32(
    data: &mut [f32],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut total_popped = 0usize;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let popped = cons.pop_or_silence(&mut scratch[..frames]);
        total_popped += popped;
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
    let still_has_audio = total_popped > 0 || cons.occupied_len() > 0;
    shared.playing.store(still_has_audio, Ordering::Release);
}

fn fill_output_i16(
    data: &mut [i16],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut total_popped = 0usize;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let popped = cons.pop_or_silence(&mut scratch[..frames]);
        total_popped += popped;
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
    let still_has_audio = total_popped > 0 || cons.occupied_len() > 0;
    shared.playing.store(still_has_audio, Ordering::Release);
}

fn fill_output_u16(
    data: &mut [u16],
    channels: usize,
    cons: &mut RingConsumer,
    shared: &SharedState,
    ref_slot: &Mutex<Option<RingProducer>>,
) {
    let ch = channels.max(1);
    let mut scratch = [0.0f32; RT_STACK_CHUNK];
    let mut total_popped = 0usize;
    let mut sum_sq = 0.0f64;
    let mut total_frames = 0usize;

    for chunk in data.chunks_mut(RT_STACK_CHUNK * ch) {
        let frames = chunk.len() / ch;
        let popped = cons.pop_or_silence(&mut scratch[..frames]);
        total_popped += popped;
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
    let still_has_audio = total_popped > 0 || cons.occupied_len() > 0;
    shared.playing.store(still_has_audio, Ordering::Release);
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
    let mut aec = AecProcessor::new(aec_cfg);
    let mut cap_resampler = MonoResampler::new(input_rate_hz, CAPTURE_SAMPLE_RATE_HZ);
    let mut ref_rate_hz = shared.output_rate_hz.load(Ordering::Acquire).max(8_000);
    let mut ref_resampler = MonoResampler::new(ref_rate_hz, CAPTURE_SAMPLE_RATE_HZ);
    let mut downsampler = MeterDownsampler::new(meter_interval_ms);

    let mut raw_cap_buf = [0.0f32; 1024];
    let mut raw_ref_buf = [0.0f32; 1024];
    let mut cap_16k: Vec<f32> = Vec::with_capacity(2048);
    let mut ref_16k: Vec<f32> = Vec::with_capacity(2048);
    let mut cap_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];
    let mut ref_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];
    let mut cleaned_frame = [0.0f32; CAPTURE_FRAME_SAMPLES];
    let mut pcm_i16 = [0i16; CAPTURE_FRAME_SAMPLES];

    while !stop_flag.load(Ordering::Acquire) {
        // Track output sample rate changes if output device hot-swapped.
        let latest_out_rate = shared.output_rate_hz.load(Ordering::Acquire).max(8_000);
        if latest_out_rate != ref_rate_hz {
            ref_rate_hz = latest_out_rate;
            ref_resampler = MonoResampler::new(ref_rate_hz, CAPTURE_SAMPLE_RATE_HZ);
            ref_16k.clear();
        }

        let popped_ref = ref_cons.pop_slice(&mut raw_ref_buf);
        if popped_ref > 0 {
            ref_resampler.process_mono(&raw_ref_buf[..popped_ref], &mut ref_16k);
        }

        let popped_cap = cap_cons.pop_slice(&mut raw_cap_buf);
        if popped_cap > 0 {
            cap_resampler.process_mono(&raw_cap_buf[..popped_cap], &mut cap_16k);
        }

        let mut processed_any = false;
        while cap_16k.len() >= CAPTURE_FRAME_SAMPLES {
            processed_any = true;
            cap_frame.copy_from_slice(&cap_16k[..CAPTURE_FRAME_SAMPLES]);
            cap_16k.drain(..CAPTURE_FRAME_SAMPLES);

            if ref_16k.len() >= CAPTURE_FRAME_SAMPLES {
                ref_frame.copy_from_slice(&ref_16k[..CAPTURE_FRAME_SAMPLES]);
                ref_16k.drain(..CAPTURE_FRAME_SAMPLES);
            } else {
                ref_frame.fill(0.0);
            }

            let _ = aec.process_render_10ms(&ref_frame);
            let metrics = match aec.process_capture_10ms(&cap_frame, &mut cleaned_frame) {
                Ok(m) => m,
                Err(_) => {
                    cleaned_frame.copy_from_slice(&cap_frame);
                    let rms = compute_rms(&cleaned_frame);
                    crate::aec::AecFrameMetrics {
                        raw_in_rms: rms,
                        cleaned_rms: rms,
                        vad_active: rms > 0.02,
                    }
                }
            };

            if let Ok(guard) = shared.capture_sink.lock()
                && let Some(sink) = guard.as_ref()
            {
                for (dst, &src) in pcm_i16.iter_mut().zip(cleaned_frame.iter()) {
                    *dst = f32_to_i16(src);
                }
                let frame = CaptureFrame {
                    pcm_f32: cleaned_frame,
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
        }

        if !processed_any {
            thread::sleep(Duration::from_millis(2));
        }
    }
}
