//! Best-effort external system media playback activity probe ([`MediaActivity`]).
//!
//! - **macOS**:
//!   - Primary (macOS 14.2+): CoreAudio Process Objects
//!     (`kAudioHardwarePropertyProcessObjectList` + `kAudioProcessPropertyPID` +
//!     `kAudioProcessPropertyIsRunningOutput`), excluding the current process PID.
//!     Requires zero TCC permissions and uses zero private frameworks.
//!   - Fallback (older macOS): checks `kAudioDevicePropertyDeviceIsRunningSomewhere`
//!     on the default output device **only when this process's own output stream is
//!     closed**; otherwise returns [`MediaActivity::Unknown`] to avoid self-interference.
//! - **Windows**:
//!   - WASAPI `IAudioSessionManager2::GetSessionEnumerator` across active render
//!     endpoints, excluding the current process PID, checking `AudioSessionStateActive`
//!     combined with `IAudioMeterInformation::GetPeakValue`.

use furifuri_core::MediaActivity;

/// Peak meter floor above which an active Windows audio session is considered audible.
pub const WINDOWS_SESSION_PEAK_THRESHOLD: f32 = 0.001;

/// Pure evaluator for macOS CoreAudio Process Object `(pid, is_running_output)` tuples.
pub fn evaluate_macos_process_output_activity(
    self_pid: i32,
    processes: &[(i32, bool)],
) -> MediaActivity {
    for &(pid, is_running_output) in processes {
        if pid > 0 && pid != self_pid && is_running_output {
            return MediaActivity::Active;
        }
    }
    MediaActivity::Inactive
}

/// Pure evaluator for macOS pre-14.2 fallback using `DeviceIsRunningSomewhere`.
///
/// When our own output stream is open, `DeviceIsRunningSomewhere` cannot distinguish our
/// own playback from external apps, so it conservatively returns [`MediaActivity::Unknown`].
pub fn evaluate_macos_fallback_device_running(
    own_output_stream_open: bool,
    device_is_running_somewhere: Option<bool>,
) -> MediaActivity {
    if own_output_stream_open {
        return MediaActivity::Unknown;
    }
    match device_is_running_somewhere {
        Some(true) => MediaActivity::Active,
        Some(false) => MediaActivity::Inactive,
        None => MediaActivity::Unknown,
    }
}

/// Pure evaluator for a single Windows WASAPI audio session.
pub fn is_windows_session_active_external(
    state_active: bool,
    session_pid: u32,
    self_pid: u32,
    peak_value: Option<f32>,
) -> bool {
    if !state_active || session_pid == 0 || session_pid == self_pid {
        return false;
    }
    match peak_value {
        Some(peak) => peak > WINDOWS_SESSION_PEAK_THRESHOLD,
        // If `IAudioMeterInformation` is unsupported by the driver, trust `AudioSessionStateActive`.
        None => true,
    }
}

/// Best-effort probe reporting whether another process is currently playing audio.
pub fn probe_external_media(own_output_stream_open: bool) -> MediaActivity {
    platform::probe_external_media(own_output_stream_open)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::NonNull;

    use furifuri_core::MediaActivity;
    use objc2_core_audio::{
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectHasProperty,
        AudioObjectID, AudioObjectPropertyAddress, kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
        kAudioObjectSystemObject, kAudioObjectUnknown, kAudioProcessPropertyIsRunningOutput,
        kAudioProcessPropertyPID,
    };

    use super::{evaluate_macos_fallback_device_running, evaluate_macos_process_output_activity};

    fn prop_addr(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn probe_via_process_objects() -> Option<MediaActivity> {
        let list_addr = prop_addr(kAudioHardwarePropertyProcessObjectList);
        let has_prop = unsafe {
            AudioObjectHasProperty(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&list_addr),
            )
        };
        if !has_prop {
            return None;
        }

        let mut data_size: u32 = 0;
        let size_status = unsafe {
            AudioObjectGetPropertyDataSize(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&list_addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut data_size),
            )
        };
        if size_status != 0 {
            return None;
        }

        let count = (data_size as usize) / size_of::<AudioObjectID>();
        if count == 0 {
            return Some(MediaActivity::Inactive);
        }

        let mut proc_ids = vec![0 as AudioObjectID; count];
        let mut io_size = (count * size_of::<AudioObjectID>()) as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&list_addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut io_size),
                NonNull::new(proc_ids.as_mut_ptr().cast::<c_void>()).expect("non-empty vec"),
            )
        };
        if status != 0 {
            return None;
        }
        proc_ids.truncate((io_size as usize) / size_of::<AudioObjectID>());

        let pid_addr = prop_addr(kAudioProcessPropertyPID);
        let running_out_addr = prop_addr(kAudioProcessPropertyIsRunningOutput);
        let self_pid = std::process::id() as i32;

        let mut entries = Vec::with_capacity(proc_ids.len());
        for proc_id in proc_ids {
            if proc_id == kAudioObjectUnknown {
                continue;
            }
            let mut pid: i32 = 0;
            let mut pid_size = size_of::<i32>() as u32;
            let pid_status = unsafe {
                AudioObjectGetPropertyData(
                    proc_id,
                    NonNull::from(&pid_addr),
                    0,
                    std::ptr::null(),
                    NonNull::from(&mut pid_size),
                    NonNull::from(&mut pid).cast::<c_void>(),
                )
            };
            if pid_status != 0 {
                continue;
            }

            let mut running_out: u32 = 0;
            let mut out_size = size_of::<u32>() as u32;
            let out_status = unsafe {
                AudioObjectGetPropertyData(
                    proc_id,
                    NonNull::from(&running_out_addr),
                    0,
                    std::ptr::null(),
                    NonNull::from(&mut out_size),
                    NonNull::from(&mut running_out).cast::<c_void>(),
                )
            };
            if out_status == 0 {
                entries.push((pid, running_out != 0));
            }
        }

        Some(evaluate_macos_process_output_activity(self_pid, &entries))
    }

    fn query_default_output_running_somewhere() -> Option<bool> {
        let def_addr = prop_addr(kAudioHardwarePropertyDefaultOutputDevice);
        let mut device_id: AudioObjectID = kAudioObjectUnknown;
        let mut dev_size = size_of::<AudioObjectID>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&def_addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut dev_size),
                NonNull::from(&mut device_id).cast::<c_void>(),
            )
        };
        if status != 0 || device_id == kAudioObjectUnknown {
            return None;
        }

        let run_addr = prop_addr(kAudioDevicePropertyDeviceIsRunningSomewhere);
        let mut running: u32 = 0;
        let mut run_size = size_of::<u32>() as u32;
        let run_status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                NonNull::from(&run_addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut run_size),
                NonNull::from(&mut running).cast::<c_void>(),
            )
        };
        if run_status == 0 {
            Some(running != 0)
        } else {
            None
        }
    }

    pub(super) fn probe_external_media(own_output_stream_open: bool) -> MediaActivity {
        if let Some(activity) = probe_via_process_objects() {
            return activity;
        }
        let running = if own_output_stream_open {
            None
        } else {
            query_default_output_running_somewhere()
        };
        evaluate_macos_fallback_device_running(own_output_stream_open, running)
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use furifuri_core::MediaActivity;
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::core::Interface;

    use super::is_windows_session_active_external;

    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init_mta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn probe_device_sessions(device: &IMMDevice, self_pid: u32) -> Result<bool, ()> {
        let manager =
            unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }.map_err(|_| ())?;
        let enumerator = unsafe { manager.GetSessionEnumerator() }.map_err(|_| ())?;
        let count = unsafe { enumerator.GetCount() }.map_err(|_| ())?;

        for idx in 0..count {
            let Ok(ctrl) = (unsafe { enumerator.GetSession(idx) }) else {
                continue;
            };
            let Ok(state) = (unsafe { ctrl.GetState() }) else {
                continue;
            };
            let state_active = state == AudioSessionStateActive;
            if !state_active {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { ctrl2.GetProcessId() }) else {
                continue;
            };
            let peak = ctrl
                .cast::<IAudioMeterInformation>()
                .ok()
                .and_then(|meter| unsafe { meter.GetPeakValue() }.ok());

            if is_windows_session_active_external(state_active, pid, self_pid, peak) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn probe_external_media(_own_output_stream_open: bool) -> MediaActivity {
        let _com = ComInitGuard::init_mta();
        let Ok(enumerator) = (unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            return MediaActivity::Unknown;
        };

        let self_pid = std::process::id();
        let mut probed_any = false;

        if let Ok(collection) =
            unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        {
            if let Ok(count) = unsafe { collection.GetCount() } {
                if count == 0 {
                    return MediaActivity::Inactive;
                }
                for idx in 0..count {
                    if let Ok(device) = unsafe { collection.Item(idx) }
                        && let Ok(active) = probe_device_sessions(&device, self_pid)
                    {
                        probed_any = true;
                        if active {
                            return MediaActivity::Active;
                        }
                    }
                }
            }
        } else if let Ok(default_dev) =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            && let Ok(active) = probe_device_sessions(&default_dev, self_pid)
        {
            probed_any = true;
            if active {
                return MediaActivity::Active;
            }
        }

        if probed_any {
            MediaActivity::Inactive
        } else {
            MediaActivity::Unknown
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use furifuri_core::MediaActivity;

    pub(super) fn probe_external_media(_own_output_stream_open: bool) -> MediaActivity {
        MediaActivity::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_process_list_excludes_self_pid() {
        assert_eq!(
            evaluate_macos_process_output_activity(1234, &[(1234, true), (5678, false)]),
            MediaActivity::Inactive
        );
        assert_eq!(
            evaluate_macos_process_output_activity(1234, &[(1234, false), (5678, true)]),
            MediaActivity::Active
        );
        assert_eq!(
            evaluate_macos_process_output_activity(1234, &[(0, true), (-1, true)]),
            MediaActivity::Inactive
        );
    }

    #[test]
    fn macos_fallback_returns_unknown_when_own_output_stream_open() {
        assert_eq!(
            evaluate_macos_fallback_device_running(true, Some(true)),
            MediaActivity::Unknown
        );
        assert_eq!(
            evaluate_macos_fallback_device_running(true, Some(false)),
            MediaActivity::Unknown
        );
        assert_eq!(
            evaluate_macos_fallback_device_running(false, Some(true)),
            MediaActivity::Active
        );
        assert_eq!(
            evaluate_macos_fallback_device_running(false, Some(false)),
            MediaActivity::Inactive
        );
        assert_eq!(
            evaluate_macos_fallback_device_running(false, None),
            MediaActivity::Unknown
        );
    }

    #[test]
    fn windows_session_evaluator_filters_self_pid_and_silent_peaks() {
        assert!(!is_windows_session_active_external(true, 42, 42, Some(0.5)));
        assert!(!is_windows_session_active_external(true, 0, 42, Some(0.5)));
        assert!(!is_windows_session_active_external(false, 99, 42, Some(0.5)));
        assert!(!is_windows_session_active_external(true, 99, 42, Some(0.0)));
        assert!(!is_windows_session_active_external(
            true,
            99,
            42,
            Some(0.0005)
        ));
        assert!(is_windows_session_active_external(true, 99, 42, Some(0.05)));
        // Missing meter falls back to trusting AudioSessionStateActive.
        assert!(is_windows_session_active_external(true, 99, 42, None));
    }
}
