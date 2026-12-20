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

/// Upper bound on queued 16 kHz mono render-reference samples (200 ms = 20 frames)
/// to prevent unbounded growth under heterogeneous clock drift or bursty output callbacks.
const MAX_REF_16K_SAMPLES: usize = CAPTURE_FRAME_SAMPLES * 20;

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
        epoch: u64,
        reply: mpsc::Sender<Result<usize, AudioError>>,
    },
    DefaultDeviceChanged(AudioDeviceKind),
    Shutdown,
}

struct SharedState {
    capturing: AtomicBool,
    playing: AtomicBool,
    playback_epoch: AtomicU64,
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
            playback_epoch: AtomicU64::new(0),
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

    /// Streams PCM samples (e.g. `24 kHz` or `48 kHz`) into the lock-free playback ring buffer
    /// and returns the actual number of native-rate mono samples written.
    pub fn push_playback_pcm(
        &self,
        samples: &[f32],
        sample_rate_hz: u32,
        channels: u16,
    ) -> Result<usize, AudioError> {
        if sample_rate_hz == 0 || channels == 0 {
            return Err(AudioError::InvalidConfig(
                "sample_rate_hz and channels must be non-zero".to_owned(),
            ));
        }
        if samples.is_empty() {
            return Ok(0);
        }
        let epoch = self.shared.playback_epoch.load(Ordering::Acquire);
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_command(ControlCommand::PushPlayback {
            samples: samples.to_vec(),
            sample_rate_hz,
            channels,
            epoch,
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
    /// Executes in O(1) via an atomic discard watermark so barge-in interruption
    /// completes well within the `<= 10 ms` budget.
    pub fn clear_playback(&self) -> PlaybackClearReport {
        let started = Instant::now();
        // Advance epoch before clearing the ring so any `PushPlayback` already queued
        // in the control channel is discarded rather than re-populating audio after barge-in.
        self.shared.playback_epoch.fetch_add(1, Ordering::AcqRel);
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
    shared.playing.store(false, Ordering::Release);
    shared.set_out_rms(0.0);
    sync_terminal_playback_meter(shared);
}

/// Writes `mono_resampled` into `producer` only if `epoch` still matches `shared.playback_epoch`.
/// Returns the actual number of samples retained in the ring buffer (`0` if superseded by a clear).
fn push_playback_samples_for_epoch(
    shared: &SharedState,
    producer: &mut RingProducer,
    mono_resampled: &[f32],
    epoch: u64,
) -> usize {
    if shared.playback_epoch.load(Ordering::Acquire) != epoch {
        return 0;
    }
    let written = producer.push_slice(mono_resampled);
    // Re-check epoch in case `clear_playback()` raced with `push_slice`.
    if shared.playback_epoch.load(Ordering::Acquire) != epoch {
        if let Ok(guard) = shared.playback_ctrl.lock()
            && let Some(ctrl) = guard.as_ref()
        {
            let _ = ctrl.clear();
        }
        return 0;
    }
    if written > 0 {
        shared.playing.store(true, Ordering::Release);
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
    written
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
        // Never enter blocking `cmd_rx.recv()` while `MeterBus` still reports `playing: true`
        // after the output callback has already drained `shared.playing` to `false`.
        sync_terminal_playback_meter(&shared);

        let should_poll_playback = active_capture.is_none()
            && (shared.playing.load(Ordering::Acquire) || shared.meter_bus.latest().playing);

        let recv_result = if should_poll_playback {
            match cmd_rx.recv_timeout(tick) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let still_playing = shared.playing.load(Ordering::Acquire);
                    if !still_playing {
                        sync_terminal_playback_meter(&shared);
                        continue;
                    }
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
                epoch,
                reply,
            } => {
                // Drop stale commands queued prior to a `clear_playback()` barge-in.
                if shared.playback_epoch.load(Ordering::Acquire) != epoch {
                    let _ = reply.send(Ok(0));
                    continue;
                }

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

                    let written = push_playback_samples_for_epoch(
                        &shared,
                        &mut pb.producer,
                        &mono_resampled,
                        epoch,
                    );
                    let _ = reply.send(Ok(written));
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
                                    handle_output_rebuild_failure(&shared);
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
        F: FnMut(&[f32; CAPTURE_FRAME_SAMPLES], &[f32; CAPTURE_FRAME_SAMPLES], crate::aec::AecFrameMetrics),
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
            // Output callback burst (30 ms) whenever render lags behind capture cursor.
            if ref_cursor <= cap_cursor && ref_cursor < total_samples {
                let ref_end = (ref_cursor + 1440).min(total_samples);
                let _ = ref_prod.push_slice(&far_48k[ref_cursor..ref_end]);
                ref_cursor = ref_end;
            }

            // Input callback small chunk (~5.33 ms).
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
        let shared = Arc::new(SharedState::new());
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

        // Case A: Audio output callback drains buffer (`shared.playing -> false`) right before
        // `run_control_loop` decides whether to block in `cmd_rx.recv()`.
        shared.playing.store(false, Ordering::Release);
        assert!(sync_terminal_playback_meter(&shared));
        let after_drain = shared.meter_bus.latest();
        assert!(!after_drain.playing);
        assert_eq!(after_drain.out_rms, 0.0);
        // Repeated sync is a clean no-op.
        assert!(!sync_terminal_playback_meter(&shared));

        // Case B: `DefaultDeviceChanged(Output)` rebuild fails while `playing: true` was published.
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

        // Case C: Real `run_control_loop` woken by a command right after drain must emit
        // terminal `playing: false` before parking in blocking `cmd_rx.recv()`.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let loop_shared = Arc::new(SharedState::new());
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
                    simulate_no_devices: true,
                },
            );
        });

        // Simulate output callback finishing immediately, then send an unrelated command.
        loop_shared.playing.store(false, Ordering::Release);
        let (reply_tx, reply_rx) = mpsc::channel();
        cmd_tx.send(ControlCommand::ListDevices(reply_tx)).unwrap();
        let _ = reply_rx.recv().unwrap();

        // Wait briefly for the loop top to run `sync_terminal_playback_meter` before blocking.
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
    /// pre-interrupt queued `ControlCommand::PushPlayback` items without writing samples or
    /// flipping `playing` back to `true`, and returns actual written sample counts.
    #[test]
    fn playback_epoch_discards_stale_queued_push_after_clear() {
        // 1. Ring-level epoch check & actual written sample count (including ring saturation).
        let shared = Arc::new(SharedState::new());
        let (mut prod, _cons, ctrl) = spsc_ring(16);
        *shared.playback_ctrl.lock().unwrap() = Some(ctrl.clone());

        let initial_epoch = shared.playback_epoch.load(Ordering::Acquire);
        let written = push_playback_samples_for_epoch(&shared, &mut prod, &[0.25; 10], initial_epoch);
        assert_eq!(written, 10);
        assert!(shared.playing.load(Ordering::Acquire));
        assert!(shared.meter_bus.latest().playing);

        // Ring capacity is 16 (usable 15 in SPSC); pushing 10 more writes only remaining slots.
        let partial = push_playback_samples_for_epoch(&shared, &mut prod, &[0.25; 10], initial_epoch);
        assert!(partial < 10 && partial > 0);

        // Simulate barge-in clear: bump epoch, clear ring, reset playing & meter.
        shared.playback_epoch.fetch_add(1, Ordering::AcqRel);
        let _ = ctrl.clear();
        shared.playing.store(false, Ordering::Release);
        shared.meter_bus.publish(AudioMeterSnapshot::default());

        // Stale push carrying `initial_epoch` must write 0 samples and leave `playing == false`.
        let stale_written =
            push_playback_samples_for_epoch(&shared, &mut prod, &[0.5; 8], initial_epoch);
        assert_eq!(stale_written, 0);
        assert!(ctrl.is_empty());
        assert!(!shared.playing.load(Ordering::Acquire));
        assert!(!shared.meter_bus.latest().playing);

        // 2. Concurrent control-loop queue test: pre-queued stale `PushPlayback` commands
        // arriving after `playback_epoch` advances are discarded safely with `Ok(0)`.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let loop_shared = Arc::new(SharedState::new());
        let epoch_before_clear = loop_shared.playback_epoch.load(Ordering::Acquire);

        // Enqueue multiple PushPlayback commands BEFORE starting the control loop, then
        // simulate `clear_playback()` advancing the epoch before the control thread drains them.
        let mut replies = Vec::new();
        for _ in 0..4 {
            let (reply_tx, reply_rx) = mpsc::channel();
            cmd_tx
                .send(ControlCommand::PushPlayback {
                    samples: vec![0.3; 240],
                    sample_rate_hz: 24_000,
                    channels: 1,
                    epoch: epoch_before_clear,
                    reply: reply_tx,
                })
                .unwrap();
            replies.push(reply_rx);
        }

        // Barge-in happens concurrently before the control thread consumes those queued commands.
        loop_shared.playback_epoch.fetch_add(1, Ordering::AcqRel);
        loop_shared.playing.store(false, Ordering::Release);

        let thread_shared = Arc::clone(&loop_shared);
        let handle = thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                thread_shared,
                AudioEngineOptions {
                    meter_interval_ms: 40,
                    enable_device_monitor: false,
                    simulate_no_devices: true,
                },
            );
        });

        for rx in replies {
            assert_eq!(rx.recv().unwrap().unwrap(), 0);
        }
        assert!(!loop_shared.playing.load(Ordering::Acquire));
        assert!(!loop_shared.meter_bus.latest().playing);

        cmd_tx.send(ControlCommand::Shutdown).unwrap();
        handle.join().unwrap();
    }
}
