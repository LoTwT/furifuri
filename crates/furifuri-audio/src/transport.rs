//! Cross-platform audio device transport detection (`AudioTransport`) and Bluetooth
//! microphone classification.
//!
//! Policy note: follow-up listening is only suppressed when the **effective capture
//! (microphone) endpoint** uses Bluetooth (to avoid HFP profile switching and A2DP
//! quality degradation). A Bluetooth output paired with a built-in/USB microphone may
//! retain follow-up listening.

use furifuri_core::AudioTransport;

/// CoreAudio `kAudioDeviceTransportTypeUnknown`.
pub const COREAUDIO_TRANSPORT_UNKNOWN: u32 = 0;
/// CoreAudio `kAudioDeviceTransportTypeBuiltIn` (`'bltn'`).
pub const COREAUDIO_TRANSPORT_BUILT_IN: u32 = 0x626c_746e;
/// CoreAudio `kAudioDeviceTransportTypeAggregate` (`'grup'`).
pub const COREAUDIO_TRANSPORT_AGGREGATE: u32 = 0x6772_7570;
/// CoreAudio `kAudioDeviceTransportTypeUSB` (`'usb '`).
pub const COREAUDIO_TRANSPORT_USB: u32 = 0x7573_6220;
/// CoreAudio `kAudioDeviceTransportTypeBluetooth` (`'blue'`).
pub const COREAUDIO_TRANSPORT_BLUETOOTH: u32 = 0x626c_7565;
/// CoreAudio `kAudioDeviceTransportTypeBluetoothLE` (`'blea'`).
pub const COREAUDIO_TRANSPORT_BLUETOOTH_LE: u32 = 0x626c_6561;

/// Strips `cpal`'s host prefix (`"coreaudio:"` or `"wasapi:"`) from a formatted device ID.
pub fn strip_cpal_device_id_prefix(device_id: &str) -> &str {
    let trimmed = device_id.trim();
    trimmed
        .strip_prefix("coreaudio:")
        .or_else(|| trimmed.strip_prefix("wasapi:"))
        .unwrap_or(trimmed)
}

/// Returns `true` when the given transport requires disabling post-speech follow-up
/// on the capture (microphone) side.
#[inline]
pub fn is_bluetooth_transport(transport: AudioTransport) -> bool {
    transport == AudioTransport::Bluetooth
}

/// Pure classifier mapping a macOS CoreAudio `kAudioDevicePropertyTransportType` FourCC
/// into [`AudioTransport`].
pub fn classify_macos_transport_code(code: u32) -> AudioTransport {
    match code {
        COREAUDIO_TRANSPORT_BLUETOOTH | COREAUDIO_TRANSPORT_BLUETOOTH_LE => {
            AudioTransport::Bluetooth
        }
        COREAUDIO_TRANSPORT_BUILT_IN => AudioTransport::BuiltIn,
        COREAUDIO_TRANSPORT_USB => AudioTransport::Usb,
        COREAUDIO_TRANSPORT_UNKNOWN => AudioTransport::Unknown,
        _ => AudioTransport::Other,
    }
}

/// Pure combiner for macOS aggregate device active sub-device transports.
///
/// If any active sub-device is Bluetooth, the aggregate is classified as
/// [`AudioTransport::Bluetooth`] so HFP/A2DP protection always applies conservatively.
pub fn classify_aggregate_subdevice_transports(transports: &[AudioTransport]) -> AudioTransport {
    if transports.contains(&AudioTransport::Bluetooth) {
        AudioTransport::Bluetooth
    } else if transports.contains(&AudioTransport::Usb) {
        AudioTransport::Usb
    } else if transports.contains(&AudioTransport::BuiltIn) {
        AudioTransport::BuiltIn
    } else if transports.contains(&AudioTransport::Other) {
        AudioTransport::Other
    } else {
        AudioTransport::Unknown
    }
}

/// Pure classifier mapping a Windows hardware/topology device ID or
/// `PKEY_Device_EnumeratorName` string into [`AudioTransport`].
///
/// Supports both `\`-delimited PnP instance IDs (`BTHENUM\...`, `HDAUDIO\...`) and
/// `#`-delimited WASAPI `IDeviceTopology::GetDeviceId()` paths (`{2}.\\?\BTHENUM#...`)
/// as well as bare enumerator names (`BTHENUM`, `BTHHFENUM`, `BTHLE`, `BTHLEDEVICE`,
/// `USB`, `HDAUDIO`, `INTELAUDIO`).
pub fn classify_windows_hardware_id(hw_id_or_enumerator: &str) -> AudioTransport {
    let trimmed = hw_id_or_enumerator.trim();
    if trimmed.is_empty() {
        return AudioTransport::Unknown;
    }
    let upper = trimmed.to_ascii_uppercase();

    // Check Bluetooth buses first so Bluetooth-over-USB dongles or composite IDs
    // carrying a Bluetooth enumerator token are accurately flagged as Bluetooth.
    const BT_TOKENS: &[&str] = &["BTHENUM", "BTHHFENUM", "BTHLEDEVICE", "BTHLE"];
    if matches_windows_bus_token(&upper, BT_TOKENS) {
        return AudioTransport::Bluetooth;
    }

    const USB_TOKENS: &[&str] = &["USBAUDIO", "USB"];
    if matches_windows_bus_token(&upper, USB_TOKENS) {
        return AudioTransport::Usb;
    }

    const BUILTIN_TOKENS: &[&str] = &["HDAUDIO", "INTELAUDIO", "ACPI"];
    if matches_windows_bus_token(&upper, BUILTIN_TOKENS) {
        return AudioTransport::BuiltIn;
    }

    const OTHER_TOKENS: &[&str] = &["PCI", "ROOT", "DISPLAY", "IEEE1394", "THUNDERBOLT"];
    if matches_windows_bus_token(&upper, OTHER_TOKENS) {
        return AudioTransport::Other;
    }

    AudioTransport::Unknown
}

fn matches_windows_bus_token(upper: &str, tokens: &[&str]) -> bool {
    for &tok in tokens {
        if upper == tok {
            return true;
        }
        // Match `<TOK>\`, `<TOK>#`, `\<TOK>\`, `\<TOK>#`, `?<TOK>#`, etc.
        let mut search_from = 0usize;
        while let Some(rel) = upper[search_from..].find(tok) {
            let start = search_from + rel;
            let end = start + tok.len();
            let before_ok = start == 0
                || matches!(
                    upper.as_bytes()[start - 1],
                    b'\\' | b'#' | b'/' | b'?' | b'.' | b' '
                );
            let after_ok = end == upper.len()
                || matches!(upper.as_bytes()[end], b'\\' | b'#' | b'/' | b' ');
            if before_ok && after_ok {
                return true;
            }
            search_from = start + 1;
        }
    }
    false
}

/// Detects the physical [`AudioTransport`] of a host audio device from its `cpal` device ID.
///
/// Best-effort: returns [`AudioTransport::Unknown`] if the device cannot be queried.
pub fn detect_device_transport(cpal_device_id: &str) -> AudioTransport {
    let raw_id = strip_cpal_device_id_prefix(cpal_device_id);
    if raw_id.is_empty() {
        return AudioTransport::Unknown;
    }
    platform::detect_device_transport(raw_id)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::NonNull;

    use furifuri_core::AudioTransport;
    use objc2_core_audio::{
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
        AudioObjectPropertyAddress, kAudioAggregateDevicePropertyActiveSubDeviceList,
        kAudioDevicePropertyTransportType, kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
        kAudioObjectSystemObject, kAudioObjectUnknown,
    };

    use super::{
        COREAUDIO_TRANSPORT_AGGREGATE, classify_aggregate_subdevice_transports,
        classify_macos_transport_code,
    };

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    struct CfStringGuard(*const c_void);

    impl CfStringGuard {
        fn from_str(s: &str) -> Option<Self> {
            let ptr = unsafe {
                CFStringCreateWithBytes(
                    std::ptr::null(),
                    s.as_ptr(),
                    s.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }
    }

    impl Drop for CfStringGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn prop_addr(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    fn translate_uid_to_device(uid: &str) -> Option<AudioObjectID> {
        let cf_uid = CfStringGuard::from_str(uid)?;
        let addr = prop_addr(kAudioHardwarePropertyTranslateUIDToDevice);
        let qualifier: *const c_void = cf_uid.0;
        let mut device_id: AudioObjectID = kAudioObjectUnknown;
        let mut data_size = size_of::<AudioObjectID>() as u32;

        // SAFETY: `qualifier` is a valid `CFStringRef` alive across the call; `device_id`
        // and `data_size` are valid writable pointers of matching sizes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&addr),
                size_of::<*const c_void>() as u32,
                (&qualifier as *const *const c_void).cast::<c_void>(),
                NonNull::from(&mut data_size),
                NonNull::from(&mut device_id).cast::<c_void>(),
            )
        };
        if status == 0 && device_id != kAudioObjectUnknown {
            Some(device_id)
        } else {
            None
        }
    }

    fn query_transport_code(device_id: AudioObjectID) -> Option<u32> {
        let addr = prop_addr(kAudioDevicePropertyTransportType);
        let mut transport: u32 = 0;
        let mut data_size = size_of::<u32>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                NonNull::from(&addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut data_size),
                NonNull::from(&mut transport).cast::<c_void>(),
            )
        };
        if status == 0 && data_size as usize >= size_of::<u32>() {
            Some(transport)
        } else {
            None
        }
    }

    fn query_active_subdevices(aggregate_id: AudioObjectID) -> Vec<AudioObjectID> {
        let addr = prop_addr(kAudioAggregateDevicePropertyActiveSubDeviceList);
        let mut data_size: u32 = 0;
        let size_status = unsafe {
            AudioObjectGetPropertyDataSize(
                aggregate_id,
                NonNull::from(&addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut data_size),
            )
        };
        if size_status != 0 || data_size == 0 {
            return Vec::new();
        }
        let count = (data_size as usize) / size_of::<AudioObjectID>();
        if count == 0 {
            return Vec::new();
        }
        let mut ids = vec![0 as AudioObjectID; count];
        let mut io_size = (count * size_of::<AudioObjectID>()) as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                aggregate_id,
                NonNull::from(&addr),
                0,
                std::ptr::null(),
                NonNull::from(&mut io_size),
                NonNull::new(ids.as_mut_ptr().cast::<c_void>()).expect("non-empty vec"),
            )
        };
        if status != 0 {
            return Vec::new();
        }
        let actual = (io_size as usize) / size_of::<AudioObjectID>();
        ids.truncate(actual);
        ids
    }

    fn resolve_device_transport(device_id: AudioObjectID, depth: u8) -> AudioTransport {
        let Some(code) = query_transport_code(device_id) else {
            return AudioTransport::Unknown;
        };
        if code == COREAUDIO_TRANSPORT_AGGREGATE && depth < 2 {
            let subdevices = query_active_subdevices(device_id);
            if !subdevices.is_empty() {
                let sub_transports: Vec<AudioTransport> = subdevices
                    .into_iter()
                    .filter(|&sub_id| sub_id != kAudioObjectUnknown && sub_id != device_id)
                    .map(|sub_id| resolve_device_transport(sub_id, depth + 1))
                    .collect();
                let combined = classify_aggregate_subdevice_transports(&sub_transports);
                if combined != AudioTransport::Unknown {
                    return combined;
                }
            }
        }
        classify_macos_transport_code(code)
    }

    pub(super) fn detect_device_transport(raw_uid: &str) -> AudioTransport {
        let Some(device_id) = translate_uid_to_device(raw_uid) else {
            return AudioTransport::Unknown;
        };
        resolve_device_transport(device_id, 0)
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;

    use furifuri_core::AudioTransport;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_EnumeratorName;
    use windows::Win32::Devices::Properties::DEVPKEY_Device_InstanceId;
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IPart, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::{Interface, PCWSTR, PWSTR};

    use super::classify_windows_hardware_id;

    struct ComInitGuard {
        should_uninit: bool,
    }

    impl ComInitGuard {
        fn init_mta() -> Self {
            // S_OK or S_FALSE both require a paired `CoUninitialize`;
            // RPC_E_CHANGED_MODE means COM is already initialized on this thread as STA.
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

    struct CoTaskPwstr(PWSTR);

    impl CoTaskPwstr {
        fn to_string_lossy(&self) -> Option<String> {
            if self.0.is_null() {
                return None;
            }
            unsafe { self.0.to_string().ok() }
        }
    }

    impl Drop for CoTaskPwstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
            }
        }
    }

    struct PropVariantGuard(PROPVARIANT);

    impl PropVariantGuard {
        fn as_lpwstr_string(&self) -> Option<String> {
            unsafe {
                let inner = &*self.0.Anonymous.Anonymous;
                if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().ok()
                } else {
                    None
                }
            }
        }
    }

    impl Drop for PropVariantGuard {
        fn drop(&mut self) {
            let _ = unsafe { PropVariantClear(&mut self.0) };
        }
    }

    fn read_property_string(device: &IMMDevice, key: &PROPERTYKEY) -> Option<String> {
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
        let prop = unsafe { store.GetValue(key) }.ok()?;
        let guard = PropVariantGuard(prop);
        guard.as_lpwstr_string()
    }

    fn classify_device_properties(device: &IMMDevice) -> AudioTransport {
        if let Some(enumerator_name) = read_property_string(device, &PKEY_Device_EnumeratorName) {
            let t = classify_windows_hardware_id(&enumerator_name);
            if t != AudioTransport::Unknown {
                return t;
            }
        }
        let instance_key = PROPERTYKEY {
            fmtid: DEVPKEY_Device_InstanceId.fmtid,
            pid: DEVPKEY_Device_InstanceId.pid,
        };
        if let Some(instance_id) = read_property_string(device, &instance_key) {
            let t = classify_windows_hardware_id(&instance_id);
            if t != AudioTransport::Unknown {
                return t;
            }
        }
        AudioTransport::Unknown
    }

    fn detect_via_topology(
        enumerator: &IMMDeviceEnumerator,
        endpoint: &IMMDevice,
    ) -> AudioTransport {
        let Ok(topology) = (unsafe { endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None) })
        else {
            return AudioTransport::Unknown;
        };
        let Ok(connector_count) = (unsafe { topology.GetConnectorCount() }) else {
            return AudioTransport::Unknown;
        };

        for idx in 0..connector_count {
            let Ok(connector) = (unsafe { topology.GetConnector(idx) }) else {
                continue;
            };
            let Ok(connected_to) = (unsafe { connector.GetConnectedTo() }) else {
                continue;
            };
            let Ok(part) = connected_to.cast::<IPart>() else {
                continue;
            };
            let Ok(adapter_topology) = (unsafe { part.GetTopologyObject() }) else {
                continue;
            };
            let Ok(hw_id_pwstr) = (unsafe { adapter_topology.GetDeviceId() }) else {
                continue;
            };
            let hw_id_guard = CoTaskPwstr(hw_id_pwstr);

            // First inspect the underlying adapter IMMDevice properties when available.
            if let Ok(adapter_device) = unsafe { enumerator.GetDevice(PCWSTR(hw_id_guard.0.0)) } {
                let from_props = classify_device_properties(&adapter_device);
                if from_props != AudioTransport::Unknown {
                    return from_props;
                }
                if let Ok(adapter_id_pwstr) = unsafe { adapter_device.GetId() } {
                    let adapter_id_guard = CoTaskPwstr(adapter_id_pwstr);
                    if let Some(adapter_id) = adapter_id_guard.to_string_lossy() {
                        let from_adapter_id = classify_windows_hardware_id(&adapter_id);
                        if from_adapter_id != AudioTransport::Unknown {
                            return from_adapter_id;
                        }
                    }
                }
            }

            // Directly classify the topology device ID string (e.g. `{2}.\\?\BTHENUM#...`).
            if let Some(hw_id) = hw_id_guard.to_string_lossy() {
                let from_hw_id = classify_windows_hardware_id(&hw_id);
                if from_hw_id != AudioTransport::Unknown {
                    return from_hw_id;
                }
            }
        }

        AudioTransport::Unknown
    }

    pub(super) fn detect_device_transport(raw_id: &str) -> AudioTransport {
        let _com = ComInitGuard::init_mta();
        let Ok(enumerator) =
            (unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) })
        else {
            return AudioTransport::Unknown;
        };

        let wide_id: Vec<u16> = raw_id.encode_utf16().chain(std::iter::once(0)).collect();
        let Ok(endpoint) = (unsafe { enumerator.GetDevice(PCWSTR(wide_id.as_ptr())) }) else {
            return AudioTransport::Unknown;
        };

        let from_topology = detect_via_topology(&enumerator, &endpoint);
        if from_topology != AudioTransport::Unknown {
            return from_topology;
        }

        let from_endpoint_props = classify_device_properties(&endpoint);
        if from_endpoint_props != AudioTransport::Unknown {
            return from_endpoint_props;
        }

        classify_windows_hardware_id(raw_id)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use furifuri_core::AudioTransport;

    pub(super) fn detect_device_transport(_raw_id: &str) -> AudioTransport {
        AudioTransport::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_cpal_host_prefixes() {
        assert_eq!(
            strip_cpal_device_id_prefix("coreaudio:BuiltInMicrophoneDevice"),
            "BuiltInMicrophoneDevice"
        );
        assert_eq!(
            strip_cpal_device_id_prefix("wasapi:{0.0.1.00000000}.{1234-5678}"),
            "{0.0.1.00000000}.{1234-5678}"
        );
        assert_eq!(
            strip_cpal_device_id_prefix("plain-uid"),
            "plain-uid"
        );
    }

    #[test]
    fn classifies_macos_coreaudio_transport_codes() {
        assert_eq!(
            classify_macos_transport_code(COREAUDIO_TRANSPORT_BLUETOOTH),
            AudioTransport::Bluetooth
        );
        assert_eq!(
            classify_macos_transport_code(COREAUDIO_TRANSPORT_BLUETOOTH_LE),
            AudioTransport::Bluetooth
        );
        assert_eq!(
            classify_macos_transport_code(COREAUDIO_TRANSPORT_BUILT_IN),
            AudioTransport::BuiltIn
        );
        assert_eq!(
            classify_macos_transport_code(COREAUDIO_TRANSPORT_USB),
            AudioTransport::Usb
        );
        assert_eq!(
            classify_macos_transport_code(COREAUDIO_TRANSPORT_UNKNOWN),
            AudioTransport::Unknown
        );
        // Virtual / HDMI / AirPlay map to Other.
        assert_eq!(classify_macos_transport_code(0x7669_7274), AudioTransport::Other);
        assert_eq!(classify_macos_transport_code(0x6864_6d69), AudioTransport::Other);
    }

    #[test]
    fn classifies_macos_aggregate_subdevices_conservatively_for_bluetooth() {
        assert_eq!(
            classify_aggregate_subdevice_transports(&[
                AudioTransport::BuiltIn,
                AudioTransport::Bluetooth,
            ]),
            AudioTransport::Bluetooth
        );
        assert_eq!(
            classify_aggregate_subdevice_transports(&[
                AudioTransport::BuiltIn,
                AudioTransport::Usb,
            ]),
            AudioTransport::Usb
        );
        assert_eq!(
            classify_aggregate_subdevice_transports(&[AudioTransport::BuiltIn]),
            AudioTransport::BuiltIn
        );
        assert_eq!(
            classify_aggregate_subdevice_transports(&[]),
            AudioTransport::Unknown
        );
    }

    #[test]
    fn classifies_windows_hardware_ids_and_enumerators() {
        // Bluetooth PnP instance IDs, topology `#` paths, and bare enumerator names.
        for bt in [
            r"BTHENUM\{0000111e-0000-1000-8000-00805f9b34fb}_VID&0001004c_PID&2014\7&1234",
            r"BTHHFENUM\BthHFPAudio\8&abc123&0&97",
            r"BTHLE\Dev_aabbccddeeff\7&1",
            r"BTHLEDEVICE\{00001800-0000-1000-8000-00805f9b34fb}\8&2",
            r"{2}.\\?\BTHENUM#{0000111e-0000-1000-8000-00805f9b34fb}#8&1234",
            r"{2}.\\?\bthhfenum#bthhfpaudio#8&abc",
            "BTHENUM",
            "BTHHFENUM",
            "BTHLE",
            "BTHLEDEVICE",
        ] {
            assert_eq!(
                classify_windows_hardware_id(bt),
                AudioTransport::Bluetooth,
                "expected Bluetooth for {bt:?}"
            );
        }

        // USB devices.
        for usb in [
            r"USB\VID_0D8C&PID_0014&MI_00\6&1234",
            r"{2}.\\?\USB#VID_1234&PID_5678#5&abcd",
            "USB",
            "USBAUDIO",
        ] {
            assert_eq!(
                classify_windows_hardware_id(usb),
                AudioTransport::Usb,
                "expected Usb for {usb:?}"
            );
        }

        // Built-in HDAUDIO / INTELAUDIO / ACPI endpoints.
        for builtin in [
            r"HDAUDIO\FUNC_01&VEN_10EC&DEV_0295&SUBSYS_1028081C\4&1234",
            r"{2}.\\?\HDAUDIO#FUNC_01&VEN_10EC#4&1234",
            r"INTELAUDIO\FUNC_01&VEN_8086&DEV_280B\4&abcd",
            "HDAUDIO",
            "INTELAUDIO",
            "ACPI",
        ] {
            assert_eq!(
                classify_windows_hardware_id(builtin),
                AudioTransport::BuiltIn,
                "expected BuiltIn for {builtin:?}"
            );
        }

        // Other buses and unknown / opaque IDs.
        assert_eq!(
            classify_windows_hardware_id(r"PCI\VEN_10DE&DEV_0FB8"),
            AudioTransport::Other
        );
        assert_eq!(
            classify_windows_hardware_id(r"ROOT\MEDIA\0000"),
            AudioTransport::Other
        );
        assert_eq!(
            classify_windows_hardware_id("{0.0.0.00000000}.{deadbeef}"),
            AudioTransport::Unknown
        );
        assert_eq!(classify_windows_hardware_id(""), AudioTransport::Unknown);
    }
}
