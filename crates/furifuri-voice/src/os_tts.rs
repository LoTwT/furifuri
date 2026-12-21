//! OS-native Text-to-Speech provider delivering in-process `f32` PCM chunks (`TtsOutputRouting::InProcessPcm`).
//!
//! Platform implementations:
//! - **macOS**: Dedicated background worker thread driving `AVSpeechSynthesizer::writeUtterance_toBufferCallback`
//!   (`objc2-avf-audio`), extracting mono `Vec<f32>` from `AVAudioPCMBuffer` (supporting f32/i16/i32,
//!   interleaved and non-interleaved, reading dynamic `buffer.format.sampleRate()`), with immediate
//!   cancellation via `stopSpeakingAtBoundary(AVSpeechBoundary::Immediate)`.
//! - **Windows**: Dedicated MTA COM worker thread driving WinRT
//!   `Windows::Media::SpeechSynthesis::SpeechSynthesizer::SynthesizeTextToStreamAsync` + `DataReader`,
//!   decoding the complete in-memory RIFF WAV stream via [`crate::gemini_tts::parse_wav_pcm_f32`],
//!   with cancellation via WinRT `IAsyncOperation::Cancel()`.
//! - **Other platforms**: Explicitly returns [`VoiceError::Unsupported`].

use furifuri_core::SpeechSegment;
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::error::VoiceError;
use crate::traits::{TtsProvider, TtsStreamSession};
use crate::types::{TtsAudioChunk, TtsOutputRouting, TtsSessionConfig};

#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use tokio::sync::mpsc;

/// OS-native TTS fallback provider producing in-process PCM chunks for `AudioEngine` / AEC3.
#[derive(Debug, Default, Clone)]
pub struct OsNativeTtsProvider;

impl OsNativeTtsProvider {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    })
}

impl TtsProvider for OsNativeTtsProvider {
    fn provider_id(&self) -> &str {
        "os-native-tts"
    }

    fn output_routing(&self) -> TtsOutputRouting {
        TtsOutputRouting::InProcessPcm
    }

    fn open_session(
        &self,
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn TtsStreamSession>, VoiceError>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                macos_impl::open_macos_session(config, cancel)
            }
            #[cfg(target_os = "windows")]
            {
                windows_impl::open_windows_session(config, cancel).await
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = (config, cancel);
                Err(VoiceError::Unsupported(
                    "OS-native PCM TTS is only supported on macOS and Windows".into(),
                ))
            }
        })
    }
}

// ============================================================================
// macOS Implementation (`AVSpeechSynthesizer::writeUtterance_toBufferCallback`)
// ============================================================================

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ptr::NonNull;
    use std::sync::mpsc as std_mpsc;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_avf_audio::{
        AVAudioBuffer, AVAudioCommonFormat, AVAudioPCMBuffer, AVSpeechBoundary,
        AVSpeechSynthesisVoice, AVSpeechSynthesizer, AVSpeechSynthesizerDelegate,
        AVSpeechUtterance,
    };
    use objc2_foundation::NSString;

    use super::*;

    enum WorkerCmd {
        Synthesize(SpeechSegment),
        Flush,
    }

    struct UtteranceDoneSignal {
        done: Mutex<bool>,
        cvar: Condvar,
    }

    impl UtteranceDoneSignal {
        fn new() -> Self {
            Self {
                done: Mutex::new(false),
                cvar: Condvar::new(),
            }
        }

        fn mark_done(&self) {
            let mut guard = self.done.lock().unwrap_or_else(|p| p.into_inner());
            *guard = true;
            self.cvar.notify_all();
        }

        fn notify_wake(&self) {
            let _guard = self.done.lock().unwrap_or_else(|p| p.into_inner());
            self.cvar.notify_all();
        }

        fn wait_slice(&self, timeout: Duration) -> bool {
            let guard = self.done.lock().unwrap_or_else(|p| p.into_inner());
            if *guard {
                return true;
            }
            let (guard, _) = self
                .cvar
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|p| p.into_inner());
            *guard
        }
    }

    struct CallbackStats {
        emitted_any: bool,
        emitted_end: bool,
        last_sample_rate_hz: u32,
    }

    type ActiveSignalSlot = Arc<Mutex<Option<(usize, Arc<UtteranceDoneSignal>)>>>;

    struct SynthDelegateIvars {
        active_signal: ActiveSignalSlot,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = SynthDelegateIvars]
        struct FurifuriSpeechSynthDelegate;

        unsafe impl NSObjectProtocol for FurifuriSpeechSynthDelegate {}

        unsafe impl AVSpeechSynthesizerDelegate for FurifuriSpeechSynthDelegate {
            #[unsafe(method(speechSynthesizer:didFinishSpeechUtterance:))]
            fn did_finish_utterance(
                &self,
                _synthesizer: &AVSpeechSynthesizer,
                utterance: &AVSpeechUtterance,
            ) {
                let target_addr = (utterance as *const AVSpeechUtterance) as usize;
                if let Some((expected_addr, sig)) = self
                    .ivars()
                    .active_signal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    && *expected_addr == target_addr
                {
                    sig.mark_done();
                }
            }

            #[unsafe(method(speechSynthesizer:didCancelSpeechUtterance:))]
            fn did_cancel_utterance(
                &self,
                _synthesizer: &AVSpeechSynthesizer,
                utterance: &AVSpeechUtterance,
            ) {
                let target_addr = (utterance as *const AVSpeechUtterance) as usize;
                if let Some((expected_addr, sig)) = self
                    .ivars()
                    .active_signal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    && *expected_addr == target_addr
                {
                    sig.mark_done();
                }
            }
        }
    );

    unsafe impl Send for FurifuriSpeechSynthDelegate {}
    unsafe impl Sync for FurifuriSpeechSynthDelegate {}

    impl FurifuriSpeechSynthDelegate {
        fn new(active_signal: ActiveSignalSlot) -> Retained<Self> {
            let this = Self::alloc().set_ivars(SynthDelegateIvars { active_signal });
            unsafe { msg_send![super(this), init] }
        }
    }

    pub(super) fn open_macos_session(
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> Result<Box<dyn TtsStreamSession>, VoiceError> {
        if cancel.is_cancelled() {
            return Err(VoiceError::Cancelled);
        }

        // Fail fast with `VoiceError::NoVoice` if macOS has zero installed speech voices.
        let has_voices = autoreleasepool(|_| unsafe {
            let voices = AVSpeechSynthesisVoice::speechVoices();
            voices.count() > 0
        });
        if !has_voices {
            return Err(VoiceError::NoVoice(
                "no macOS AVSpeechSynthesis voices installed".into(),
            ));
        }

        let session_cancel = cancel.child_token();
        let cancelled_flag = Arc::new(AtomicBool::new(false));
        let active_signal: ActiveSignalSlot = Arc::new(Mutex::new(None));

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCmd>();
        // Apple's `AVSpeechSynthesizer` delivers buffer callbacks on the main dispatch queue;
        // an unbounded channel ensures the callback NEVER blocks the macOS main thread.
        let (output_tx, output_rx) =
            mpsc::unbounded_channel::<Result<TtsAudioChunk, VoiceError>>();

        let worker_flag = Arc::clone(&cancelled_flag);
        let worker_sig_slot = Arc::clone(&active_signal);
        std::thread::Builder::new()
            .name("furifuri-macos-tts".into())
            .spawn(move || {
                run_macos_worker(config, cmd_rx, output_tx, worker_flag, worker_sig_slot);
            })
            .map_err(|err| {
                VoiceError::Internal(format!("failed to spawn macOS TTS worker thread: {err}"))
            })?;

        // Propagate parent CancellationToken into the atomic flag + worker condvar wake.
        {
            let token = session_cancel.clone();
            let flag = Arc::clone(&cancelled_flag);
            let sig_slot = Arc::clone(&active_signal);
            tokio::spawn(async move {
                token.cancelled().await;
                flag.store(true, Ordering::Release);
                if let Some((_, sig)) = sig_slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
                {
                    sig.notify_wake();
                }
            });
        }

        Ok(Box::new(MacOsTtsSession {
            cmd_tx: Some(cmd_tx),
            output_rx,
            cancel: session_cancel,
            cancelled_flag,
            active_signal,
            closed: false,
        }) as Box<dyn TtsStreamSession>)
    }

    struct MacOsTtsSession {
        cmd_tx: Option<std_mpsc::Sender<WorkerCmd>>,
        output_rx: mpsc::UnboundedReceiver<Result<TtsAudioChunk, VoiceError>>,
        cancel: CancellationToken,
        cancelled_flag: Arc<AtomicBool>,
        active_signal: ActiveSignalSlot,
        closed: bool,
    }

    impl MacOsTtsSession {
        fn trigger_cancel(&mut self) {
            self.closed = true;
            self.cmd_tx = None;
            self.cancelled_flag.store(true, Ordering::Release);
            self.cancel.cancel();
            if let Some((_, sig)) = self
                .active_signal
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                sig.notify_wake();
            }
            self.output_rx.close();
            while self.output_rx.try_recv().is_ok() {}
        }
    }

    impl Drop for MacOsTtsSession {
        fn drop(&mut self) {
            self.trigger_cancel();
        }
    }

    impl TtsStreamSession for MacOsTtsSession {
        fn enqueue_segment(
            &mut self,
            segment: SpeechSegment,
        ) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                if self.cancelled_flag.load(Ordering::Acquire) || self.cancel.is_cancelled() {
                    return Err(VoiceError::Cancelled);
                }
                let Some(tx) = self.cmd_tx.as_ref() else {
                    return Err(VoiceError::Cancelled);
                };
                tx.send(WorkerCmd::Synthesize(segment)).map_err(|_| {
                    VoiceError::Internal("macOS TTS worker thread terminated".into())
                })
            })
        }

        fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                if self.cancelled_flag.load(Ordering::Acquire) || self.cancel.is_cancelled() {
                    return Err(VoiceError::Cancelled);
                }
                if let Some(tx) = self.cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Flush);
                }
                Ok(())
            })
        }

        fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                self.trigger_cancel();
                Ok(())
            })
        }

        fn output_routing(&self) -> TtsOutputRouting {
            TtsOutputRouting::InProcessPcm
        }

        fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>> {
            Box::pin(async move {
                if self.closed {
                    return Ok(None);
                }
                match self.output_rx.recv().await {
                    Some(Ok(chunk)) => Ok(Some(chunk)),
                    Some(Err(err)) => {
                        self.closed = true;
                        Err(err)
                    }
                    None => {
                        self.closed = true;
                        Ok(None)
                    }
                }
            })
        }
    }

    fn select_macos_voice(
        requested_voice: &str,
        language_hint: Option<&str>,
        spoken_text: &str,
    ) -> Option<Retained<AVSpeechSynthesisVoice>> {
        unsafe {
            let voices = AVSpeechSynthesisVoice::speechVoices();
            let count = voices.count();
            if count == 0 {
                return None;
            }

            let req = requested_voice.trim();
            if !req.is_empty() {
                let ns_req = NSString::from_str(req);
                if let Some(v) = AVSpeechSynthesisVoice::voiceWithIdentifier(&ns_req) {
                    return Some(v);
                }
                let req_lower = req.to_ascii_lowercase();
                for idx in 0..count {
                    let v = voices.objectAtIndex(idx);
                    if v.name().to_string().to_ascii_lowercase() == req_lower {
                        return Some(v);
                    }
                }
            }

            if let Some(lang) = language_hint.map(str::trim).filter(|s| !s.is_empty()) {
                let ns_lang = NSString::from_str(lang);
                if let Some(v) = AVSpeechSynthesisVoice::voiceWithLanguage(Some(&ns_lang)) {
                    return Some(v);
                }
            }

            if contains_cjk(spoken_text) {
                for lang in ["zh-CN", "zh-TW", "zh-HK"] {
                    let ns_lang = NSString::from_str(lang);
                    if let Some(v) = AVSpeechSynthesisVoice::voiceWithLanguage(Some(&ns_lang)) {
                        return Some(v);
                    }
                }
                for idx in 0..count {
                    let v = voices.objectAtIndex(idx);
                    if v.language()
                        .to_string()
                        .to_ascii_lowercase()
                        .starts_with("zh")
                    {
                        return Some(v);
                    }
                }
            }

            AVSpeechSynthesisVoice::voiceWithLanguage(None).or_else(|| voices.firstObject())
        }
    }

    fn extract_mono_pcm_f32(pcm: &AVAudioPCMBuffer) -> Option<(Vec<f32>, u32)> {
        unsafe {
            let frame_len = pcm.frameLength() as usize;
            if frame_len == 0 {
                return None;
            }
            let format = pcm.format();
            let sample_rate_hz = format.sampleRate().round().max(1.0) as u32;
            let channels = (format.channelCount() as usize).max(1);
            let interleaved = format.isInterleaved();
            let stride = pcm.stride().max(1);
            let common = format.commonFormat();
            let inv_ch = 1.0 / (channels as f32);

            let mut mono = Vec::with_capacity(frame_len);

            match common {
                AVAudioCommonFormat::PCMFormatFloat32 => {
                    let ch_ptrs = pcm.floatChannelData();
                    if ch_ptrs.is_null() {
                        return None;
                    }
                    if interleaved {
                        let base = (*ch_ptrs).as_ptr();
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                acc += *base.add(frame * channels + ch);
                            }
                            let v = acc * inv_ch;
                            mono.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
                        }
                    } else {
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                let ptr = (*ch_ptrs.add(ch)).as_ptr();
                                acc += *ptr.add(frame * stride);
                            }
                            let v = acc * inv_ch;
                            mono.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
                        }
                    }
                }
                AVAudioCommonFormat::PCMFormatInt16 => {
                    let ch_ptrs = pcm.int16ChannelData();
                    if ch_ptrs.is_null() {
                        return None;
                    }
                    if interleaved {
                        let base = (*ch_ptrs).as_ptr();
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                acc += *base.add(frame * channels + ch) as f32 / 32_768.0;
                            }
                            mono.push((acc * inv_ch).clamp(-1.0, 1.0));
                        }
                    } else {
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                let ptr = (*ch_ptrs.add(ch)).as_ptr();
                                acc += *ptr.add(frame * stride) as f32 / 32_768.0;
                            }
                            mono.push((acc * inv_ch).clamp(-1.0, 1.0));
                        }
                    }
                }
                AVAudioCommonFormat::PCMFormatInt32 => {
                    let ch_ptrs = pcm.int32ChannelData();
                    if ch_ptrs.is_null() {
                        return None;
                    }
                    if interleaved {
                        let base = (*ch_ptrs).as_ptr();
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                acc += *base.add(frame * channels + ch) as f32 / 2_147_483_648.0;
                            }
                            mono.push((acc * inv_ch).clamp(-1.0, 1.0));
                        }
                    } else {
                        for frame in 0..frame_len {
                            let mut acc = 0.0f32;
                            for ch in 0..channels {
                                let ptr = (*ch_ptrs.add(ch)).as_ptr();
                                acc += *ptr.add(frame * stride) as f32 / 2_147_483_648.0;
                            }
                            mono.push((acc * inv_ch).clamp(-1.0, 1.0));
                        }
                    }
                }
                _ => return None,
            }

            Some((mono, sample_rate_hz))
        }
    }

    fn run_macos_worker(
        config: TtsSessionConfig,
        cmd_rx: std_mpsc::Receiver<WorkerCmd>,
        output_tx: mpsc::UnboundedSender<Result<TtsAudioChunk, VoiceError>>,
        cancelled: Arc<AtomicBool>,
        active_signal: ActiveSignalSlot,
    ) {
        autoreleasepool(|_| {
            let synth = unsafe { AVSpeechSynthesizer::new() };
            let delegate = FurifuriSpeechSynthDelegate::new(Arc::clone(&active_signal));
            unsafe {
                synth.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            }

            while !cancelled.load(Ordering::Acquire) {
                match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(WorkerCmd::Flush) => break,
                    Ok(WorkerCmd::Synthesize(segment)) => {
                        let should_break = autoreleasepool(|_| {
                            let text = segment.spoken_text.trim();
                            if text.is_empty() {
                                return false;
                            }
                            if let Err(err) = synthesize_macos_segment(
                                &synth,
                                &config,
                                &segment.segment_id,
                                text,
                                &output_tx,
                                &cancelled,
                                &active_signal,
                            ) {
                                if !matches!(err, VoiceError::Cancelled)
                                    && !cancelled.load(Ordering::Acquire)
                                {
                                    let _ = output_tx.send(Err(err));
                                }
                                return true;
                            }
                            false
                        });
                        if should_break {
                            break;
                        }
                    }
                    Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            if cancelled.load(Ordering::Acquire) {
                unsafe {
                    let _ = synth.stopSpeakingAtBoundary(AVSpeechBoundary::Immediate);
                }
            }
            unsafe {
                synth.setDelegate(None);
            }
            drop(delegate);
        });
    }

    fn synthesize_macos_segment(
        synth: &AVSpeechSynthesizer,
        config: &TtsSessionConfig,
        segment_id: &str,
        text: &str,
        output_tx: &mpsc::UnboundedSender<Result<TtsAudioChunk, VoiceError>>,
        cancelled: &Arc<AtomicBool>,
        active_signal: &ActiveSignalSlot,
    ) -> Result<(), VoiceError> {
        let Some(voice) =
            select_macos_voice(&config.voice, config.language_hint.as_deref(), text)
        else {
            return Err(VoiceError::NoVoice(
                "no suitable macOS AVSpeechSynthesis voice available".into(),
            ));
        };

        let ns_text = NSString::from_str(text);
        let utterance = unsafe { AVSpeechUtterance::speechUtteranceWithString(&ns_text) };
        unsafe {
            utterance.setVoice(Some(&voice));
        }

        let utterance_addr = (&*utterance as *const AVSpeechUtterance) as usize;
        let done_signal = Arc::new(UtteranceDoneSignal::new());
        {
            let mut slot = active_signal.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some((utterance_addr, Arc::clone(&done_signal)));
        }

        let stats = Arc::new(Mutex::new(CallbackStats {
            emitted_any: false,
            emitted_end: false,
            last_sample_rate_hz: config.sample_rate_hz.max(1),
        }));

        let cb_tx = output_tx.clone();
        let cb_cancelled = Arc::clone(cancelled);
        let cb_done = Arc::clone(&done_signal);
        let cb_stats = Arc::clone(&stats);
        let cb_segment_id = segment_id.to_owned();

        let block = RcBlock::new(move |buf_ptr: NonNull<AVAudioBuffer>| {
            if cb_cancelled.load(Ordering::Acquire) {
                cb_done.mark_done();
                return;
            }
            let buf_ref: &AVAudioBuffer = unsafe { buf_ptr.as_ref() };
            let Some(pcm) = buf_ref.downcast_ref::<AVAudioPCMBuffer>() else {
                return;
            };

            let frame_len = unsafe { pcm.frameLength() };
            if frame_len == 0 {
                let end_chunk = {
                    let mut st = cb_stats.lock().unwrap_or_else(|p| p.into_inner());
                    if st.emitted_any && !st.emitted_end {
                        st.emitted_end = true;
                        Some(TtsAudioChunk {
                            segment_id: cb_segment_id.clone(),
                            pcm_f32: Vec::new(),
                            sample_rate_hz: st.last_sample_rate_hz,
                            channels: 1,
                            is_segment_end: true,
                        })
                    } else {
                        None
                    }
                };
                if let Some(chunk) = end_chunk {
                    let _ = cb_tx.send(Ok(chunk));
                }
                cb_done.mark_done();
                return;
            }

            if let Some((pcm_f32, sample_rate_hz)) = extract_mono_pcm_f32(pcm)
                && !pcm_f32.is_empty()
            {
                {
                    let mut st = cb_stats.lock().unwrap_or_else(|p| p.into_inner());
                    st.emitted_any = true;
                    st.last_sample_rate_hz = sample_rate_hz;
                }
                let chunk = TtsAudioChunk {
                    segment_id: cb_segment_id.clone(),
                    pcm_f32,
                    sample_rate_hz,
                    channels: 1,
                    is_segment_end: false,
                };
                if cb_tx.send(Ok(chunk)).is_err() {
                    cb_cancelled.store(true, Ordering::Release);
                    cb_done.mark_done();
                }
            }
        });

        unsafe {
            synth.writeUtterance_toBufferCallback(&utterance, RcBlock::as_ptr(&block));
        }

        let deadline = std::time::Instant::now()
            + Duration::from_millis(config.request_timeout_ms.max(5_000));

        let result = loop {
            if cancelled.load(Ordering::Acquire) {
                unsafe {
                    let _ = synth.stopSpeakingAtBoundary(AVSpeechBoundary::Immediate);
                }
                break Err(VoiceError::Cancelled);
            }
            if done_signal.wait_slice(Duration::from_millis(10)) {
                break Ok(());
            }
            if std::time::Instant::now() >= deadline {
                unsafe {
                    let _ = synth.stopSpeakingAtBoundary(AVSpeechBoundary::Immediate);
                }
                break Err(VoiceError::Internal(format!(
                    "macOS AVSpeechSynthesizer timed out synthesizing segment `{segment_id}`"
                )));
            }
        };

        {
            let mut slot = active_signal.lock().unwrap_or_else(|p| p.into_inner());
            *slot = None;
        }
        drop(block);

        result?;

        let (emitted_any, end_chunk) = {
            let mut st = stats.lock().unwrap_or_else(|p| p.into_inner());
            let end_chunk = if st.emitted_any && !st.emitted_end {
                st.emitted_end = true;
                Some(TtsAudioChunk {
                    segment_id: segment_id.to_owned(),
                    pcm_f32: Vec::new(),
                    sample_rate_hz: st.last_sample_rate_hz,
                    channels: 1,
                    is_segment_end: true,
                })
            } else {
                None
            };
            (st.emitted_any, end_chunk)
        };
        if !emitted_any {
            return Err(VoiceError::Internal(format!(
                "macOS AVSpeechSynthesizer produced zero PCM samples for segment `{segment_id}`"
            )));
        }
        if let Some(chunk) = end_chunk
            && output_tx.send(Ok(chunk)).is_err()
        {
            return Err(VoiceError::Cancelled);
        }

        Ok(())
    }
}

// ============================================================================
// Windows Implementation (WinRT `SpeechSynthesizer` on dedicated MTA COM thread)
// ============================================================================

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::sync::Mutex;
    use std::sync::mpsc as std_mpsc;
    use std::time::{Duration, Instant};

    use tokio::sync::oneshot;
    use windows::Media::SpeechSynthesis::{SpeechSynthesizer, VoiceInformation};
    use windows::Storage::Streams::DataReader;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows_core::HSTRING;

    use crate::gemini_tts::{downmix_interleaved_to_mono, parse_wav_pcm_f32};

    use super::*;

    const WAV_READ_CHUNK_BYTES: usize = 64 * 1024;
    const PCM_EMIT_CHUNK_SAMPLES: usize = 4_096;

    type CancelHook = Box<dyn Fn() + Send + Sync>;

    enum WorkerCmd {
        Synthesize(SpeechSegment),
        Flush,
    }

    struct ComMtaGuard {
        should_uninit: bool,
    }

    impl ComMtaGuard {
        fn init() -> Result<Self, VoiceError> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(VoiceError::Internal(format!(
                    "CoInitializeEx(COINIT_MULTITHREADED) failed: {hr:?}"
                )))
            }
        }
    }

    impl Drop for ComMtaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    fn set_active_cancel(slot: &Arc<Mutex<Option<CancelHook>>>, hook: Option<CancelHook>) {
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        *guard = hook;
    }

    fn invoke_active_cancel(slot: &Arc<Mutex<Option<CancelHook>>>) {
        let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cancel_fn) = guard.as_ref() {
            cancel_fn();
        }
    }

    pub(super) async fn open_windows_session(
        config: TtsSessionConfig,
        cancel: CancellationToken,
    ) -> Result<Box<dyn TtsStreamSession>, VoiceError> {
        if cancel.is_cancelled() {
            return Err(VoiceError::Cancelled);
        }

        let rt_handle = tokio::runtime::Handle::current();
        let session_cancel = cancel.child_token();
        let cancelled_flag = Arc::new(AtomicBool::new(false));
        let active_cancel: Arc<Mutex<Option<CancelHook>>> = Arc::new(Mutex::new(None));

        let (init_tx, init_rx) = oneshot::channel::<Result<(), VoiceError>>();
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCmd>();
        // Unbounded channel prevents the dedicated MTA COM thread from ever blocking
        // indefinitely when the caller cancels or stops draining `output_rx`.
        let (output_tx, output_rx) =
            mpsc::unbounded_channel::<Result<TtsAudioChunk, VoiceError>>();

        let worker_flag = Arc::clone(&cancelled_flag);
        let worker_slot = Arc::clone(&active_cancel);
        std::thread::Builder::new()
            .name("furifuri-win-tts".into())
            .spawn(move || {
                run_windows_worker(
                    config,
                    rt_handle,
                    init_tx,
                    cmd_rx,
                    output_tx,
                    worker_flag,
                    worker_slot,
                );
            })
            .map_err(|err| {
                VoiceError::Internal(format!("failed to spawn Windows TTS worker thread: {err}"))
            })?;

        let init_result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled_flag.store(true, Ordering::Release);
                invoke_active_cancel(&active_cancel);
                return Err(VoiceError::Cancelled);
            }
            res = init_rx => res,
        };

        match init_result {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                cancelled_flag.store(true, Ordering::Release);
                session_cancel.cancel();
                return Err(err);
            }
            Err(_) => {
                cancelled_flag.store(true, Ordering::Release);
                session_cancel.cancel();
                return Err(VoiceError::Internal(
                    "Windows TTS worker terminated during initialization".into(),
                ));
            }
        }

        // Spawn cancellation listener only after initialization succeeds so error paths
        // never leak background tasks.
        {
            let token = session_cancel.clone();
            let flag = Arc::clone(&cancelled_flag);
            let slot = Arc::clone(&active_cancel);
            tokio::spawn(async move {
                token.cancelled().await;
                flag.store(true, Ordering::Release);
                invoke_active_cancel(&slot);
            });
        }

        Ok(Box::new(WindowsTtsSession {
            cmd_tx: Some(cmd_tx),
            output_rx,
            cancel: session_cancel,
            cancelled_flag,
            active_cancel,
            closed: false,
        }) as Box<dyn TtsStreamSession>)
    }

    struct WindowsTtsSession {
        cmd_tx: Option<std_mpsc::Sender<WorkerCmd>>,
        output_rx: mpsc::UnboundedReceiver<Result<TtsAudioChunk, VoiceError>>,
        cancel: CancellationToken,
        cancelled_flag: Arc<AtomicBool>,
        active_cancel: Arc<Mutex<Option<CancelHook>>>,
        closed: bool,
    }

    impl WindowsTtsSession {
        fn trigger_cancel(&mut self) {
            self.closed = true;
            self.cmd_tx = None;
            self.cancelled_flag.store(true, Ordering::Release);
            self.cancel.cancel();
            invoke_active_cancel(&self.active_cancel);
            self.output_rx.close();
            while self.output_rx.try_recv().is_ok() {}
        }
    }

    impl Drop for WindowsTtsSession {
        fn drop(&mut self) {
            self.trigger_cancel();
        }
    }

    impl TtsStreamSession for WindowsTtsSession {
        fn enqueue_segment(
            &mut self,
            segment: SpeechSegment,
        ) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                if self.cancelled_flag.load(Ordering::Acquire) || self.cancel.is_cancelled() {
                    return Err(VoiceError::Cancelled);
                }
                let Some(tx) = self.cmd_tx.as_ref() else {
                    return Err(VoiceError::Cancelled);
                };
                tx.send(WorkerCmd::Synthesize(segment)).map_err(|_| {
                    VoiceError::Internal("Windows TTS worker thread terminated".into())
                })
            })
        }

        fn flush(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                if self.cancelled_flag.load(Ordering::Acquire) || self.cancel.is_cancelled() {
                    return Err(VoiceError::Cancelled);
                }
                if let Some(tx) = self.cmd_tx.take() {
                    let _ = tx.send(WorkerCmd::Flush);
                }
                Ok(())
            })
        }

        fn cancel(&mut self) -> BoxFuture<'_, Result<(), VoiceError>> {
            Box::pin(async move {
                self.trigger_cancel();
                Ok(())
            })
        }

        fn output_routing(&self) -> TtsOutputRouting {
            TtsOutputRouting::InProcessPcm
        }

        fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<TtsAudioChunk>, VoiceError>> {
            Box::pin(async move {
                if self.closed {
                    return Ok(None);
                }
                match self.output_rx.recv().await {
                    Some(Ok(chunk)) => Ok(Some(chunk)),
                    Some(Err(err)) => {
                        self.closed = true;
                        Err(err)
                    }
                    None => {
                        self.closed = true;
                        Ok(None)
                    }
                }
            })
        }
    }

    fn select_windows_voice(
        requested_voice: &str,
        language_hint: Option<&str>,
        spoken_text: &str,
    ) -> Result<Option<VoiceInformation>, VoiceError> {
        let voices = SpeechSynthesizer::AllVoices().map_err(|err| {
            VoiceError::Internal(format!("WinRT SpeechSynthesizer::AllVoices failed: {err}"))
        })?;
        let count = voices.Size().map_err(|err| {
            VoiceError::Internal(format!("WinRT AllVoices::Size failed: {err}"))
        })?;
        if count == 0 {
            return Err(VoiceError::NoVoice(
                "no Windows SpeechSynthesis voices installed".into(),
            ));
        }

        let req_lower = requested_voice.trim().to_ascii_lowercase();
        if !req_lower.is_empty() {
            for i in 0..count {
                if let Ok(v) = voices.GetAt(i) {
                    let id = v.Id().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                    let name = v.DisplayName().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                    if id == req_lower || name == req_lower {
                        return Ok(Some(v));
                    }
                }
            }
        }

        if let Some(lang) = language_hint.map(str::trim).filter(|s| !s.is_empty()) {
            let lang_lower = lang.to_ascii_lowercase();
            // Pass 1: exact BCP-47 tag match.
            for i in 0..count {
                if let Ok(v) = voices.GetAt(i)
                    && let Ok(v_lang) = v.Language()
                    && v_lang.to_string_lossy().to_ascii_lowercase() == lang_lower
                {
                    return Ok(Some(v));
                }
            }
            // Pass 2: primary language subtag boundary match (e.g. `zh` -> `zh` or `zh-*`).
            let prefix = lang_lower.split('-').next().unwrap_or(&lang_lower);
            let prefix_dash = format!("{prefix}-");
            for i in 0..count {
                if let Ok(v) = voices.GetAt(i)
                    && let Ok(v_lang) = v.Language()
                {
                    let vl = v_lang.to_string_lossy().to_ascii_lowercase();
                    if vl == prefix || vl.starts_with(&prefix_dash) {
                        return Ok(Some(v));
                    }
                }
            }
        }

        if contains_cjk(spoken_text) {
            for i in 0..count {
                if let Ok(v) = voices.GetAt(i)
                    && let Ok(v_lang) = v.Language()
                {
                    let vl = v_lang.to_string_lossy().to_ascii_lowercase();
                    if vl == "zh" || vl.starts_with("zh-") {
                        return Ok(Some(v));
                    }
                }
            }
        }

        Ok(SpeechSynthesizer::DefaultVoice().ok().or_else(|| voices.GetAt(0).ok()))
    }

    fn run_windows_worker(
        config: TtsSessionConfig,
        rt_handle: tokio::runtime::Handle,
        init_tx: oneshot::Sender<Result<(), VoiceError>>,
        cmd_rx: std_mpsc::Receiver<WorkerCmd>,
        output_tx: mpsc::UnboundedSender<Result<TtsAudioChunk, VoiceError>>,
        cancelled: Arc<AtomicBool>,
        active_cancel: Arc<Mutex<Option<CancelHook>>>,
    ) {
        let _com_guard = match ComMtaGuard::init() {
            Ok(g) => g,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };

        let synth = match SpeechSynthesizer::new() {
            Ok(s) => s,
            Err(err) => {
                let _ = init_tx.send(Err(VoiceError::Internal(format!(
                    "failed to create WinRT SpeechSynthesizer: {err}"
                ))));
                return;
            }
        };

        // Verify at least one voice is installed before acknowledging open_session().
        match SpeechSynthesizer::AllVoices().and_then(|v| v.Size()) {
            Ok(0) => {
                let _ = init_tx.send(Err(VoiceError::NoVoice(
                    "no Windows SpeechSynthesis voices installed".into(),
                )));
                let _ = synth.Close();
                return;
            }
            Ok(_) => {
                let _ = init_tx.send(Ok(()));
            }
            Err(err) => {
                let _ = init_tx.send(Err(VoiceError::Internal(format!(
                    "failed to query Windows SpeechSynthesis voices: {err}"
                ))));
                let _ = synth.Close();
                return;
            }
        }

        while !cancelled.load(Ordering::Acquire) {
            match cmd_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(WorkerCmd::Flush) => break,
                Ok(WorkerCmd::Synthesize(segment)) => {
                    let text = segment.spoken_text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    if let Err(err) = synthesize_windows_segment(
                        &synth,
                        &config,
                        &rt_handle,
                        &segment.segment_id,
                        text,
                        &output_tx,
                        &cancelled,
                        &active_cancel,
                    ) {
                        if !matches!(err, VoiceError::Cancelled)
                            && !cancelled.load(Ordering::Acquire)
                        {
                            let _ = output_tx.send(Err(err));
                        }
                        break;
                    }
                }
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        let _ = synth.Close();
    }

    #[allow(clippy::too_many_arguments)]
    fn synthesize_windows_segment(
        synth: &SpeechSynthesizer,
        config: &TtsSessionConfig,
        rt_handle: &tokio::runtime::Handle,
        segment_id: &str,
        text: &str,
        output_tx: &mpsc::UnboundedSender<Result<TtsAudioChunk, VoiceError>>,
        cancelled: &Arc<AtomicBool>,
        active_cancel: &Arc<Mutex<Option<CancelHook>>>,
    ) -> Result<(), VoiceError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(VoiceError::Cancelled);
        }

        if let Some(voice) =
            select_windows_voice(&config.voice, config.language_hint.as_deref(), text)?
        {
            let _ = synth.SetVoice(&voice);
        }

        let deadline = Instant::now() + Duration::from_millis(config.request_timeout_ms.max(5_000));

        let op = synth
            .SynthesizeTextToStreamAsync(&HSTRING::from(text))
            .map_err(|err| {
                VoiceError::Internal(format!("SynthesizeTextToStreamAsync failed: {err}"))
            })?;
        let op_cancel = op.clone();
        set_active_cancel(
            active_cancel,
            Some(Box::new(move || {
                let _ = op_cancel.Cancel();
            })),
        );
        if cancelled.load(Ordering::Acquire) {
            let _ = op.Cancel();
        }
        let synth_timed_out = Arc::new(AtomicBool::new(false));
        let synth_timeout_guard = {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let op_timeout = op.clone();
            let flag = Arc::clone(&synth_timed_out);
            rt_handle.spawn(async move {
                tokio::time::sleep(remaining).await;
                flag.store(true, Ordering::Release);
                let _ = op_timeout.Cancel();
            })
        };
        let stream_res = op.join();
        synth_timeout_guard.abort();
        set_active_cancel(active_cancel, None);

        if cancelled.load(Ordering::Acquire) {
            return Err(VoiceError::Cancelled);
        }
        if synth_timed_out.load(Ordering::Acquire) {
            return Err(VoiceError::Internal(format!(
                "Windows WinRT speech synthesis timed out for segment `{segment_id}`"
            )));
        }
        let stream = stream_res.map_err(|err| {
            VoiceError::Internal(format!("WinRT speech synthesis failed: {err}"))
        })?;

        let total_size = stream.Size().map_err(|err| {
            VoiceError::Internal(format!("SpeechSynthesisStream::Size failed: {err}"))
        })? as usize;
        let input_stream = stream.GetInputStreamAt(0).map_err(|err| {
            VoiceError::Internal(format!("SpeechSynthesisStream::GetInputStreamAt failed: {err}"))
        })?;
        let reader = DataReader::CreateDataReader(&input_stream).map_err(|err| {
            VoiceError::Internal(format!("DataReader::CreateDataReader failed: {err}"))
        })?;

        let mut wav_bytes = Vec::with_capacity(total_size);
        let mut remaining = total_size;

        while remaining > 0 {
            if cancelled.load(Ordering::Acquire) {
                let _ = reader.Close();
                let _ = stream.Close();
                return Err(VoiceError::Cancelled);
            }
            let time_left = deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() {
                let _ = reader.Close();
                let _ = stream.Close();
                return Err(VoiceError::Internal(format!(
                    "Windows WinRT stream read timed out for segment `{segment_id}`"
                )));
            }
            let want = remaining.min(WAV_READ_CHUNK_BYTES) as u32;
            let load_op = reader.LoadAsync(want).map_err(|err| {
                VoiceError::Internal(format!("DataReader::LoadAsync failed: {err}"))
            })?;
            let load_cancel = load_op.clone();
            set_active_cancel(
                active_cancel,
                Some(Box::new(move || {
                    let _ = load_cancel.Cancel();
                })),
            );
            if cancelled.load(Ordering::Acquire) {
                let _ = load_op.Cancel();
            }
            let load_timed_out = Arc::new(AtomicBool::new(false));
            let load_timeout_guard = {
                let op_timeout = load_op.clone();
                let flag = Arc::clone(&load_timed_out);
                rt_handle.spawn(async move {
                    tokio::time::sleep(time_left).await;
                    flag.store(true, Ordering::Release);
                    let _ = op_timeout.Cancel();
                })
            };
            let loaded_res = load_op.join();
            load_timeout_guard.abort();
            set_active_cancel(active_cancel, None);

            if cancelled.load(Ordering::Acquire) {
                let _ = reader.Close();
                let _ = stream.Close();
                return Err(VoiceError::Cancelled);
            }
            if load_timed_out.load(Ordering::Acquire) {
                let _ = reader.Close();
                let _ = stream.Close();
                return Err(VoiceError::Internal(format!(
                    "Windows WinRT DataReader::LoadAsync timed out for segment `{segment_id}`"
                )));
            }
            let loaded = loaded_res.map_err(|err| {
                VoiceError::Internal(format!("DataReader::LoadAsync join failed: {err}"))
            })? as usize;
            if loaded == 0 {
                break;
            }
            let mut buf = vec![0u8; loaded];
            reader.ReadBytes(&mut buf).map_err(|err| {
                VoiceError::Internal(format!("DataReader::ReadBytes failed: {err}"))
            })?;
            wav_bytes.extend_from_slice(&buf);
            remaining = remaining.saturating_sub(loaded);
        }

        let _ = reader.Close();
        let _ = stream.Close();

        let decoded = parse_wav_pcm_f32(&wav_bytes)?;
        let mono_pcm = downmix_interleaved_to_mono(&decoded.pcm_f32, decoded.channels);
        if mono_pcm.is_empty() {
            return Err(VoiceError::Internal(format!(
                "Windows WinRT TTS produced empty PCM for segment `{segment_id}`"
            )));
        }

        let total_chunks = mono_pcm.len().div_ceil(PCM_EMIT_CHUNK_SAMPLES);
        for (idx, slice) in mono_pcm.chunks(PCM_EMIT_CHUNK_SAMPLES).enumerate() {
            if cancelled.load(Ordering::Acquire) {
                return Err(VoiceError::Cancelled);
            }
            let chunk = TtsAudioChunk {
                segment_id: segment_id.to_owned(),
                pcm_f32: slice.to_vec(),
                sample_rate_hz: decoded.sample_rate_hz,
                channels: 1,
                is_segment_end: idx + 1 == total_chunks,
            };
            if output_tx.send(Ok(chunk)).is_err() {
                return Err(VoiceError::Cancelled);
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_native_tts_provider_identity_and_routing() {
        let provider = OsNativeTtsProvider::new();
        assert_eq!(provider.provider_id(), "os-native-tts");
        assert_eq!(provider.output_routing(), TtsOutputRouting::InProcessPcm);
    }
}
