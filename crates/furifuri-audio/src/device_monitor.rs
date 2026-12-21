//! Cross-platform audio device hot-swap & removal monitor.
//!
//! - macOS: CoreAudio `AudioObjectAddPropertyListenerBlock` for
//!   `kAudioHardwarePropertyDefaultInputDevice`,
//!   `kAudioHardwarePropertyDefaultOutputDevice`, and
//!   `kAudioHardwarePropertyDevices`.
//! - Windows: WASAPI `IMMNotificationClient` (`OnDefaultDeviceChanged`,
//!   `OnDeviceRemoved`, and `OnDeviceStateChanged`).
//! - Other platforms: lightweight no-op fallback.

use crate::types::AudioDeviceKind;

/// Device topology notification emitted by [`DefaultDeviceMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceMonitorEvent {
    /// System default input or output endpoint changed.
    DefaultChanged(AudioDeviceKind),
    /// An endpoint was removed, unplugged, disabled, or added.
    /// `None` means the affected direction could not be narrowed and callers should
    /// verify both active input and output streams.
    DevicesChanged(Option<AudioDeviceKind>),
}

/// Callback invoked whenever the system default input or output audio endpoint changes.
pub type DeviceChangeCallback = Box<dyn Fn(AudioDeviceKind) + Send + Sync + 'static>;

/// Callback invoked for full default-change and device-removal/state-change events.
pub type DeviceEventCallback = Box<dyn Fn(DeviceMonitorEvent) + Send + Sync + 'static>;

/// RAII handle that monitors system default audio device changes and removals until dropped.
pub struct DefaultDeviceMonitor {
    #[allow(dead_code)]
    inner: PlatformMonitor,
}

impl DefaultDeviceMonitor {
    /// Starts monitoring default input and output device changes (and device removals).
    /// Returns cleanly even if the OS notification API cannot be attached in a
    /// headless/sandboxed environment (in which case hot-swap events are simply disabled).
    pub fn start(on_change: DeviceChangeCallback) -> Self {
        Self::start_with_events(Box::new(move |event| match event {
            DeviceMonitorEvent::DefaultChanged(kind) => on_change(kind),
            DeviceMonitorEvent::DevicesChanged(Some(kind)) => on_change(kind),
            DeviceMonitorEvent::DevicesChanged(None) => {
                on_change(AudioDeviceKind::Input);
                on_change(AudioDeviceKind::Output);
            }
        }))
    }

    /// Starts monitoring with full distinction between default-device switches and
    /// device removal / state-change notifications.
    pub fn start_with_events(on_event: DeviceEventCallback) -> Self {
        Self {
            inner: PlatformMonitor::start(on_event),
        }
    }

    /// Returns a human-readable identifier of the active backend mechanism.
    pub fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2_core_audio::{
        AudioObjectAddPropertyListenerBlock, AudioObjectID, AudioObjectPropertyAddress,
        AudioObjectRemovePropertyListenerBlock, kAudioHardwarePropertyDefaultInputDevice,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
        kAudioObjectSystemObject,
    };

    use super::{AudioDeviceKind, DeviceEventCallback, DeviceMonitorEvent};

    type ListenerBlock = RcBlock<dyn Fn(u32, NonNull<AudioObjectPropertyAddress>)>;

    pub(super) struct PlatformMonitor {
        queue: DispatchRetained<DispatchQueue>,
        block: Option<ListenerBlock>,
        stopped: Arc<AtomicBool>,
        input_registered: bool,
        output_registered: bool,
        devices_registered: bool,
    }

    // SAFETY: `DispatchRetained<DispatchQueue>` and `RcBlock` are thread-safe ObjC/GCD
    // reference-counted objects; all callbacks are serialized onto our private serial
    // `DispatchQueue` and drained via `exec_sync` in `Drop` before releasing resources.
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

        pub(super) fn start(on_event: DeviceEventCallback) -> Self {
            let queue = DispatchQueue::new("dev.eruoo.furifuri.audio-devmon", None);
            let on_event = Arc::new(on_event);
            let stopped = Arc::new(AtomicBool::new(false));

            let cb = Arc::clone(&on_event);
            let cb_stopped = Arc::clone(&stopped);
            let block: ListenerBlock = RcBlock::new(
                move |in_number_addresses: u32, in_addresses: NonNull<AudioObjectPropertyAddress>| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        if cb_stopped.load(Ordering::Acquire) {
                            return;
                        }
                        // SAFETY: CoreAudio passes `in_number_addresses` valid property addresses.
                        let addresses = unsafe {
                            std::slice::from_raw_parts(
                                in_addresses.as_ptr(),
                                in_number_addresses as usize,
                            )
                        };
                        for addr in addresses {
                            if addr.mSelector == kAudioHardwarePropertyDefaultInputDevice {
                                cb(DeviceMonitorEvent::DefaultChanged(AudioDeviceKind::Input));
                            } else if addr.mSelector == kAudioHardwarePropertyDefaultOutputDevice {
                                cb(DeviceMonitorEvent::DefaultChanged(AudioDeviceKind::Output));
                            } else if addr.mSelector == kAudioHardwarePropertyDevices {
                                cb(DeviceMonitorEvent::DevicesChanged(None));
                            }
                        }
                    }));
                },
            );

            let input_addr = Self::address(kAudioHardwarePropertyDefaultInputDevice);
            let output_addr = Self::address(kAudioHardwarePropertyDefaultOutputDevice);
            let devices_addr = Self::address(kAudioHardwarePropertyDevices);

            // SAFETY: Valid address pointers, serial dispatch queue, and matching removal +
            // synchronous barrier drain in `Drop`.
            let input_status = unsafe {
                AudioObjectAddPropertyListenerBlock(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&input_addr),
                    Some(&queue),
                    RcBlock::as_ptr(&block),
                )
            };
            let output_status = unsafe {
                AudioObjectAddPropertyListenerBlock(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&output_addr),
                    Some(&queue),
                    RcBlock::as_ptr(&block),
                )
            };
            let devices_status = unsafe {
                AudioObjectAddPropertyListenerBlock(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&devices_addr),
                    Some(&queue),
                    RcBlock::as_ptr(&block),
                )
            };

            Self {
                queue,
                block: Some(block),
                stopped,
                input_registered: input_status == 0,
                output_registered: output_status == 0,
                devices_registered: devices_status == 0,
            }
        }

        pub(super) fn backend_name(&self) -> &'static str {
            if self.input_registered || self.output_registered || self.devices_registered {
                "macos-coreaudio-property-listener"
            } else {
                "macos-coreaudio-unavailable"
            }
        }
    }

    impl Drop for PlatformMonitor {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            let Some(block) = self.block.take() else {
                return;
            };

            let mut all_removed = true;
            if self.input_registered {
                let addr = Self::address(kAudioHardwarePropertyDefaultInputDevice);
                let status = unsafe {
                    AudioObjectRemovePropertyListenerBlock(
                        kAudioObjectSystemObject as AudioObjectID,
                        NonNull::from(&addr),
                        Some(&self.queue),
                        RcBlock::as_ptr(&block),
                    )
                };
                if status != 0 {
                    all_removed = false;
                }
            }
            if self.output_registered {
                let addr = Self::address(kAudioHardwarePropertyDefaultOutputDevice);
                let status = unsafe {
                    AudioObjectRemovePropertyListenerBlock(
                        kAudioObjectSystemObject as AudioObjectID,
                        NonNull::from(&addr),
                        Some(&self.queue),
                        RcBlock::as_ptr(&block),
                    )
                };
                if status != 0 {
                    all_removed = false;
                }
            }
            if self.devices_registered {
                let addr = Self::address(kAudioHardwarePropertyDevices);
                let status = unsafe {
                    AudioObjectRemovePropertyListenerBlock(
                        kAudioObjectSystemObject as AudioObjectID,
                        NonNull::from(&addr),
                        Some(&self.queue),
                        RcBlock::as_ptr(&block),
                    )
                };
                if status != 0 {
                    all_removed = false;
                }
            }

            // Synchronous barrier on our private serial queue drains any in-flight
            // property notifications before dropping our block reference.
            self.queue.exec_sync(|| {});

            if !all_removed {
                // If CoreAudio rejected removal, leak the block handle rather than
                // risking a dangling reference in HAL.
                std::mem::forget(block);
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDeviceEnumerator, IMMEndpoint,
        IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture, eConsole,
        eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::core::{Interface, PCWSTR, Result as WinResult, implement};

    use super::{AudioDeviceKind, DeviceEventCallback, DeviceMonitorEvent};

    fn resolve_endpoint_kind(device_id: &PCWSTR) -> Option<AudioDeviceKind> {
        if device_id.is_null() {
            return None;
        }
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit = com_hr.is_ok();

        let result = (|| {
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
            let device = unsafe { enumerator.GetDevice(*device_id) }.ok()?;
            let endpoint: IMMEndpoint = device.cast().ok()?;
            let flow = unsafe { endpoint.GetDataFlow() }.ok()?;
            if flow == eCapture {
                Some(AudioDeviceKind::Input)
            } else if flow == eRender {
                Some(AudioDeviceKind::Output)
            } else {
                None
            }
        })();

        if should_uninit {
            unsafe { CoUninitialize() };
        }
        result
    }

    #[implement(IMMNotificationClient)]
    struct WasapiDeviceClient {
        on_event: Arc<DeviceEventCallback>,
    }

    impl IMMNotificationClient_Impl for WasapiDeviceClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            pwstrdeviceid: &PCWSTR,
            dwnewstate: DEVICE_STATE,
        ) -> WinResult<()> {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // When the sole active endpoint is unplugged or disabled, Windows may raise
                // `OnDeviceStateChanged` without a subsequent `OnDefaultDeviceChanged`.
                if dwnewstate != DEVICE_STATE_ACTIVE {
                    let kind = resolve_endpoint_kind(pwstrdeviceid);
                    (self.on_event)(DeviceMonitorEvent::DevicesChanged(kind));
                }
            }));
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let kind = resolve_endpoint_kind(pwstrdeviceid);
                (self.on_event)(DeviceMonitorEvent::DevicesChanged(kind));
            }));
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> WinResult<()> {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                if role == eConsole {
                    if flow == eCapture {
                        (self.on_event)(DeviceMonitorEvent::DefaultChanged(AudioDeviceKind::Input));
                    } else if flow == eRender {
                        (self.on_event)(DeviceMonitorEvent::DefaultChanged(AudioDeviceKind::Output));
                    }
                }
            }));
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
        pub(super) fn start(on_event: DeviceEventCallback) -> Self {
            let (stop_tx, stop_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let on_event = Arc::new(on_event);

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
                                WasapiDeviceClient { on_event }.into();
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
    use super::DeviceEventCallback;

    pub(super) struct PlatformMonitor;

    impl PlatformMonitor {
        pub(super) fn start(_on_event: DeviceEventCallback) -> Self {
            Self
        }

        pub(super) fn backend_name(&self) -> &'static str {
            "noop-fallback"
        }
    }
}

use platform::PlatformMonitor;
