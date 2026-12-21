//! Native audio capture, playback, and AEC3 exports registered into `furifuri-native`.
//!
//! Threading model:
//! - `AudioEngine` owns `cpal` streams on its dedicated Rust control thread and runs
//!   `sonora` AEC3 on its DSP thread; real-time callbacks never touch QuickJS or `!Send` handles.
//! - `Audio.subscribeMeters` spawns an engine-thread task (`nsh_core::prelude::spawn`)
//!   that awaits `Waker`-driven 20–30 Hz `AudioMeterSnapshot` updates and posts them to
//!   the JS `Callback` strictly on the NSH engine thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use furifuri_audio::{
    AudioDeviceInfo as RustDeviceInfo, AudioDeviceKind, AudioDeviceList as RustDeviceList,
    AudioEngine, AudioError, AudioMeterSnapshot as RustMeterSnapshot, CaptureConfig,
    CaptureStartReport as RustStartReport, CaptureStopReport as RustStopReport,
    PlaybackClearReport as RustClearReport,
};
use nsh_core::prelude::{
    CallCx, Callback, JsError, JsObject, Registry, Spawned, Stop, module, spawn,
};

use crate::agent_host;

fn engine() -> Arc<AudioEngine> {
    agent_host::shared_audio()
}

fn map_audio_error(err: AudioError) -> JsError {
    match err {
        AudioError::NoInputDevice => JsError::Error("ERR_NO_INPUT_DEVICE: no audio input device available".to_owned()),
        AudioError::NoOutputDevice => JsError::Error("ERR_NO_OUTPUT_DEVICE: no audio output device available".to_owned()),
        AudioError::DeviceNotFound(id) => JsError::Error(format!("ERR_DEVICE_NOT_FOUND: {id}")),
        AudioError::InvalidConfig(msg) => JsError::Type(msg),
        other => JsError::Error(other.to_string()),
    }
}

/// Host audio device entry exposed to TSX.
#[derive(Debug, Clone, Default, JsObject)]
pub struct AudioDeviceInfo {
    /// Stable host device identifier.
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// Whether this device is currently the OS default endpoint.
    pub is_default: bool,
    /// Endpoint direction: `"input"` or `"output"`.
    pub kind: String,
    /// Default sample rate in Hz, if reported.
    pub sample_rate_hz: Option<f64>,
    /// Default channel count, if reported.
    pub channels: Option<f64>,
}

impl From<RustDeviceInfo> for AudioDeviceInfo {
    fn from(info: RustDeviceInfo) -> Self {
        Self {
            id: info.id,
            name: info.name,
            is_default: info.is_default,
            kind: match info.kind {
                AudioDeviceKind::Input => "input".to_owned(),
                AudioDeviceKind::Output => "output".to_owned(),
            },
            sample_rate_hz: info.sample_rate_hz.map(f64::from),
            channels: info.channels.map(f64::from),
        }
    }
}

/// Enumerated host input and output audio endpoints.
#[derive(Debug, Clone, Default, JsObject)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
}

impl From<RustDeviceList> for AudioDeviceList {
    fn from(list: RustDeviceList) -> Self {
        Self {
            inputs: list.inputs.into_iter().map(Into::into).collect(),
            outputs: list.outputs.into_iter().map(Into::into).collect(),
        }
    }
}

/// 20–30 Hz downsampled control-plane meter snapshot (zero raw PCM).
#[derive(Debug, Clone, Default, JsObject)]
pub struct AudioMeterSnapshot {
    /// Normalized capture RMS in `[0, 1]`.
    pub in_rms: f64,
    /// Normalized playback RMS in `[0, 1]`.
    pub out_rms: f64,
    /// Voice activity detection flag on cleaned capture audio.
    pub vad_active: bool,
    /// Whether microphone capture is currently active.
    pub capturing: bool,
    /// Whether playback audio is currently active.
    pub playing: bool,
}

impl From<RustMeterSnapshot> for AudioMeterSnapshot {
    fn from(snap: RustMeterSnapshot) -> Self {
        Self {
            in_rms: f64::from(snap.in_rms),
            out_rms: f64::from(snap.out_rms),
            vad_active: snap.vad_active,
            capturing: snap.capturing,
            playing: snap.playing,
        }
    }
}

/// Options accepted by `Audio.startCapture`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct StartCaptureOptions {
    /// Optional explicit input device ID or name (omit to follow OS default).
    pub device_id: Option<String>,
    /// Enable pure-Rust `sonora` AEC3 (defaults to `true`).
    pub aec_enabled: Option<bool>,
    /// Enable `sonora` noise suppression (defaults to `true`).
    pub noise_suppression: Option<bool>,
    /// Enable `sonora` AGC2 (defaults to `true`).
    pub agc2_enabled: Option<bool>,
}

/// Telemetry returned by `Audio.startCapture`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct CaptureStartReport {
    pub device_id: String,
    pub device_name: String,
    pub native_sample_rate_hz: f64,
    pub native_channels: f64,
    pub open_ms: f64,
}

impl From<RustStartReport> for CaptureStartReport {
    fn from(r: RustStartReport) -> Self {
        Self {
            device_id: r.device_id,
            device_name: r.device_name,
            native_sample_rate_hz: f64::from(r.native_sample_rate_hz),
            native_channels: f64::from(r.native_channels),
            open_ms: r.open_ms,
        }
    }
}

/// Telemetry returned by `Audio.stopCapture`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct CaptureStopReport {
    pub was_capturing: bool,
    pub close_ms: f64,
}

impl From<RustStopReport> for CaptureStopReport {
    fn from(r: RustStopReport) -> Self {
        Self {
            was_capturing: r.was_capturing,
            close_ms: r.close_ms,
        }
    }
}

/// Options accepted by `Audio.playTestTone`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct PlayTestToneOptions {
    /// Sine wave frequency in Hz (default `440`).
    pub freq_hz: Option<f64>,
    /// Tone duration in milliseconds (default `1200`).
    pub duration_ms: Option<f64>,
    /// Source sample rate in Hz (`24000` or `48000`, default `24000`).
    pub sample_rate_hz: Option<f64>,
    /// Linear amplitude in `[0.01, 0.5]` (default `0.15`).
    pub amplitude: Option<f64>,
}

/// Telemetry returned by `Audio.interruptPlayback`.
#[derive(Debug, Clone, Default, JsObject)]
pub struct PlaybackClearReport {
    pub discarded_samples: f64,
    pub clear_ms: f64,
}

impl From<RustClearReport> for PlaybackClearReport {
    fn from(r: RustClearReport) -> Self {
        Self {
            discarded_samples: r.discarded_samples as f64,
            clear_ms: r.clear_ms,
        }
    }
}

/// Local audio capture, playback, AEC3, and 20–30 Hz meter bridge for Furifuri.
#[module]
pub struct Audio;

#[module]
impl Audio {
    /// Lists currently available physical/virtual input and output audio endpoints.
    pub fn list_devices() -> Result<AudioDeviceList, JsError> {
        let list = engine()
            .list_devices()
            .map(Into::into)
            .map_err(map_audio_error)?;
        agent_host::refresh_voice_transports();
        Ok(list)
    }

    /// Explicitly opens a non-VoIP `cpal` capture stream (16 kHz mono + `sonora` AEC3).
    pub fn start_capture(options: Option<StartCaptureOptions>) -> Result<CaptureStartReport, JsError> {
        let opts = options.unwrap_or_default();
        let config = CaptureConfig {
            device_id: opts.device_id.filter(|s| !s.trim().is_empty()),
            aec_enabled: opts.aec_enabled.unwrap_or(true),
            noise_suppression: opts.noise_suppression.unwrap_or(true),
            agc2_enabled: opts.agc2_enabled.unwrap_or(true),
        };
        let report = engine()
            .start_capture(config)
            .map(Into::into)
            .map_err(map_audio_error)?;
        agent_host::refresh_voice_transports();
        Ok(report)
    }

    /// Immediately stops microphone capture and releases the input hardware.
    pub fn stop_capture() -> CaptureStopReport {
        engine().stop_capture().into()
    }

    /// Streams a diagnostic sine wave through the lock-free playback ring buffer.
    pub fn play_test_tone(options: Option<PlayTestToneOptions>) -> Result<(), JsError> {
        let opts = options.unwrap_or_default();
        let freq_hz = opts.freq_hz.unwrap_or(440.0) as f32;
        let duration_ms = opts.duration_ms.unwrap_or(1200.0).clamp(20.0, 3500.0) as u32;
        let sample_rate_hz = opts.sample_rate_hz.unwrap_or(24_000.0).clamp(8000.0, 96_000.0) as u32;
        let amplitude = opts.amplitude.unwrap_or(0.15) as f32;
        engine()
            .play_test_tone(freq_hz, duration_ms, sample_rate_hz, amplitude)
            .map(|_| ())
            .map_err(map_audio_error)
    }

    /// Immediately discards all queued playback audio (`<= 10 ms` interrupt path).
    pub fn interrupt_playback() -> PlaybackClearReport {
        engine().clear_playback().into()
    }

    /// Reads the latest 20–30 Hz control-plane audio meter snapshot.
    pub fn get_meter_snapshot() -> AudioMeterSnapshot {
        engine().meter_snapshot().into()
    }

    /// Subscribes to 20–30 Hz `AudioMeterSnapshot` updates on the NSH engine thread.
    ///
    /// Audio threads only wake a `Send` `Waker`; the `!Send` JS `Callback` is invoked
    /// exclusively on the NSH engine thread and unsubscribes automatically on cleanup.
    pub fn subscribe_meters(
        #[args(snapshot)] listener: Callback<AudioMeterSnapshot>,
        cx: CallCx<'_>,
    ) -> Stop {
        let cancelled = Rc::new(Cell::new(false));
        let handle_slot: Rc<RefCell<Option<Spawned<()>>>> = Rc::new(RefCell::new(None));

        let sub_cancelled = cancelled.clone();
        let sub_handle = handle_slot.clone();

        let audio_engine = engine();

        // Deliver initial snapshot on the next JS turn (on the engine thread).
        listener.post(audio_engine.meter_snapshot().into());

        // Enter the engine executor once via `cx.start`, immediately spawn a detached
        // engine-thread subscription loop (`spawn` does not keep `async_calls_pending` true),
        // and finish the starter op right away so headless tests never stall.
        cx.start(async move {
            if sub_cancelled.get() {
                return;
            }
            let mut subscription = audio_engine.subscribe_meters();
            let loop_cancelled = sub_cancelled.clone();
            let spawned = spawn(async move {
                while !loop_cancelled.get() {
                    let Some(snap) = subscription.recv().await else {
                        break;
                    };
                    if loop_cancelled.get() {
                        break;
                    }
                    listener.post(snap.into());
                }
            });
            *sub_handle.borrow_mut() = Some(spawned);
        });

        Stop::new(move || {
            cancelled.set(true);
            if let Some(spawned) = handle_slot.borrow_mut().take() {
                spawned.cancel();
            }
        })
    }
}

pub(crate) fn register(registry: &mut Registry) {
    registry.module::<Audio>();
}
