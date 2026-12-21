//! OS-native TTS fallback provider stub (macOS `AVSpeechSynthesizer` / Windows WinRT
//! `SpeechSynthesizer`; full implementation lands in M2-PR2).

#[cfg(target_os = "macos")]
const _: fn() -> std::any::TypeId = || std::any::TypeId::of::<objc2_avf_audio::AVSpeechSynthesizer>();

#[cfg(target_os = "windows")]
const _: fn() -> std::any::TypeId =
    || std::any::TypeId::of::<windows::Media::SpeechSynthesis::SpeechSynthesizer>();
