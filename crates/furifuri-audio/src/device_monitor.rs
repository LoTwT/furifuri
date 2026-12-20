//! Cross-platform default audio device hot-swap monitor.
//!
//! - macOS: CoreAudio `AudioObjectAddPropertyListener` for
//!   `kAudioHardwarePropertyDefaultInputDevice` and `kAudioHardwarePropertyDefaultOutputDevice`.
//! - Windows: WASAPI `IMMNotificationClient::OnDefaultDeviceChanged` (`eConsole`).
//! - Other platforms: lightweight polling fallback.

use crate::types::AudioDeviceKind;

/// Callback invoked whenever the system default input or output audio endpoint changes.
pub type DeviceChangeCallback = Box<dyn Fn(AudioDeviceKind) + Send + Sync + 'static>;

/// RAII handle that monitors system default audio device changes until dropped.
pub struct DefaultDeviceMonitor {
    #[allow(dead_code)]
    inner: PlatformMonitor,
}

impl DefaultDeviceMonitor {
    /// Starts monitoring default input and output device changes.
    /// Returns `Ok` even if the OS notification API cannot be attached in a
    /// headless/sandboxed environment (in which case hot-swap events are simply disabled).
    pub fn start(on_change: DeviceChangeCallback) -> Self {
        Self {
            inner: PlatformMonitor::start(on_change),
        }
    }

    /// Returns a human-readable identifier of the active backend mechanism.
    pub fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::Arc;

    use objc2_core_audio::{
        AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
        AudioObjectRemovePropertyListener, kAudioHardwarePropertyDefaultInputDevice,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    };

    use super::{AudioDeviceKind, DeviceChangeCallback};

    struct ListenerCtx {
        on_change: Arc<DeviceChangeCallback>,
    }

    unsafe extern "C-unwind" fn property_listener(
        _in_object_id: AudioObjectID,
        in_number_addresses: u32,
        in_addresses: NonNull<AudioObjectPropertyAddress>,
        in_client_data: *mut c_void,
    ) -> i32 {
        if in_client_data.is_null() {
            return 0;
        }
        // SAFETY: `in_client_data` is kept alive until `AudioObjectRemovePropertyListener`
        // completes in `Drop`.
        let ctx = unsafe { &*(in_client_data as *const ListenerCtx) };
        let addresses = unsafe {
            std::slice::from_raw_parts(in_addresses.as_ptr(), in_number_addresses as usize)
        };

        for addr in addresses {
            if addr.mSelector == kAudioHardwarePropertyDefaultInputDevice {
                (ctx.on_change)(AudioDeviceKind::Input);
            } else if addr.mSelector == kAudioHardwarePropertyDefaultOutputDevice {
                (ctx.on_change)(AudioDeviceKind::Output);
            }
        }
        0
    }

    pub(super) struct PlatformMonitor {
        ctx_ptr: *mut ListenerCtx,
        input_registered: bool,
        output_registered: bool,
    }

    // SAFETY: `ctx_ptr` points to a heap-allocated `ListenerCtx` containing only
    // `Arc<DeviceChangeCallback>` (Send + Sync) and is only mutated/freed in `Drop`
    // after unregistering from CoreAudio.
    unsafe impl Send for PlatformMonitor {}
    unsafe impl Sync for PlatformMonitor {}

    impl PlatformMonitor {
        fn address(selector: u32) -> AudioObjectPropertyAddress {
            AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            }
        }

        pub(super) fn start(on_change: DeviceChangeCallback) -> Self {
            let ctx = Box::new(ListenerCtx {
                on_change: Arc::new(on_change),
            });
            let ctx_ptr = Box::into_raw(ctx);

            let input_addr = Self::address(kAudioHardwarePropertyDefaultInputDevice);
            let output_addr = Self::address(kAudioHardwarePropertyDefaultOutputDevice);

            // SAFETY: Valid pointers and matching removal in `Drop`.
            let input_status = unsafe {
                AudioObjectAddPropertyListener(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&input_addr),
                    Some(property_listener),
                    ctx_ptr.cast::<c_void>(),
                )
            };
            let output_status = unsafe {
                AudioObjectAddPropertyListener(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&output_addr),
                    Some(property_listener),
                    ctx_ptr.cast::<c_void>(),
                )
            };

            Self {
                ctx_ptr,
                input_registered: input_status == 0,
                output_registered: output_status == 0,
            }
        }

        pub(super) fn backend_name(&self) -> &'static str {
            if self.input_registered || self.output_registered {
                "macos-coreaudio-property-listener"
            } else {
                "macos-coreaudio-unavailable"
            }
        }
    }

    impl Drop for PlatformMonitor {
        fn drop(&mut self) {
            if self.input_registered {
                let addr = Self::address(kAudioHardwarePropertyDefaultInputDevice);
                unsafe {
                    let _ = AudioObjectRemovePropertyListener(
                        kAudioObjectSystemObject as AudioObjectID,
                        NonNull::from(&addr),
                        Some(property_listener),
                        self.ctx_ptr.cast::<c_void>(),
                    );
                }
            }
            if self.output_registered {
                let addr = Self::address(kAudioHardwarePropertyDefaultOutputDevice);
                unsafe {
                    let _ = AudioObjectRemovePropertyListener(
                        kAudioObjectSystemObject as AudioObjectID,
                        NonNull::from(&addr),
                        Some(property_listener),
                        self.ctx_ptr.cast::<c_void>(),
                    );
                }
            }
            if !self.ctx_ptr.is_null() {
                // SAFETY: Both CoreAudio listeners have been unregistered above.
                unsafe {
                    drop(Box::from_raw(self.ctx_ptr));
                }
                self.ctx_ptr = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::core::{PCWSTR, Result as WinResult, implement};

    use super::{AudioDeviceKind, DeviceChangeCallback};

    #[implement(IMMNotificationClient)]
    struct WasapiDeviceClient {
        on_change: Arc<DeviceChangeCallback>,
    }

    impl IMMNotificationClient_Impl for WasapiDeviceClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> WinResult<()> {
            if role == eConsole {
                if flow == eCapture {
                    (self.on_change)(AudioDeviceKind::Input);
                } else if flow == eRender {
                    (self.on_change)(AudioDeviceKind::Output);
                }
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> WinResult<()> {
            Ok(())
        }
    }

    pub(super) struct PlatformMonitor {
        stop_tx: Option<mpsc::Sender<()>>,
        worker: Option<JoinHandle<()>>,
        active: bool,
    }

    impl PlatformMonitor {
        pub(super) fn start(on_change: DeviceChangeCallback) -> Self {
            let (stop_tx, stop_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let on_change = Arc::new(on_change);

            let worker = thread::Builder::new()
                .name("furifuri-wasapi-devmon".to_owned())
                .spawn(move || {
                    let com_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                    let should_uninit = com_init.is_ok();

                    let enumerator: WinResult<IMMDeviceEnumerator> =
                        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) };

                    match enumerator {
                        Ok(enumerator) => {
                            let client: IMMNotificationClient =
                                WasapiDeviceClient { on_change }.into();
                            let reg_ok = unsafe {
                                enumerator
                                    .RegisterEndpointNotificationCallback(&client)
                                    .is_ok()
                            };
                            let _ = ready_tx.send(reg_ok);
                            if reg_ok {
                                let _ = stop_rx.recv();
                                unsafe {
                                    let _ = enumerator
                                        .UnregisterEndpointNotificationCallback(&client);
                                }
                            }
                        }
                        Err(_) => {
                            let _ = ready_tx.send(false);
                        }
                    }

                    if should_uninit {
                        unsafe { CoUninitialize() };
                    }
                })
                .ok();

            let active = ready_rx.recv().unwrap_or(false);
            Self {
                stop_tx: Some(stop_tx),
                worker,
                active,
            }
        }

        pub(super) fn backend_name(&self) -> &'static str {
            if self.active {
                "windows-wasapi-imm-notification-client"
            } else {
                "windows-wasapi-unavailable"
            }
        }
    }

    impl Drop for PlatformMonitor {
        fn drop(&mut self) {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::DeviceChangeCallback;

    pub(super) struct PlatformMonitor;

    impl PlatformMonitor {
        pub(super) fn start(_on_change: DeviceChangeCallback) -> Self {
            Self
        }

        pub(super) fn backend_name(&self) -> &'static str {
            "noop-fallback"
        }
    }
}

use platform::PlatformMonitor;
