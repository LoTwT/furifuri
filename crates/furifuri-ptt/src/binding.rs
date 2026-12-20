//! Key binding definitions and timing configuration for push-to-talk (PTT).

use std::time::Duration;

use crate::error::PttError;

/// Unified single Hold / Tap-to-Latch threshold (250ms, eliminating any threshold gap).
///
/// - Release strictly `< 250ms`: enters `Latched` (Tap-to-Latch) mode; press + release again to end.
/// - Release `>= 250ms`: ends immediately as `Hold` release.
pub const DEFAULT_LATCH_THRESHOLD_MS: u64 = 250;

/// Physical key-state watchdog polling interval while actively expecting key-down.
pub const DEFAULT_WATCHDOG_INTERVAL_MS: u64 = 50;

/// Consecutive released polls required before synthesizing a lost `keyUp` (2 * 50ms = 100ms <= 180ms).
pub const DEFAULT_WATCHDOG_CONFIRM_POLLS: u32 = 2;

/// Absolute safety cap for any active PTT listening session (60s) to prevent stuck-mic.
pub const DEFAULT_HARD_TIMEOUT_MS: u64 = 60_000;

/// Single modifier key binding (default PTT trigger on both macOS and Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SingleModifier {
    /// Right Option (`kVK_RightOption`) on macOS, Right Alt (`VK_RMENU`) on Windows.
    RightAltOption,
    /// Left Option (`kVK_Option`) on macOS, Left Alt (`VK_LMENU`) on Windows.
    LeftAltOption,
    /// Right Control (`kVK_RightControl`) on macOS, Right Control (`VK_RCONTROL`) on Windows.
    RightControl,
    /// Left Control (`kVK_Control`) on macOS, Left Control (`VK_LCONTROL`) on Windows.
    LeftControl,
    /// Right Shift (`kVK_RightShift`) on macOS, Right Shift (`VK_RSHIFT`) on Windows.
    RightShift,
    /// Left Shift (`kVK_Shift`) on macOS, Left Shift (`VK_LSHIFT`) on Windows.
    LeftShift,
}

impl SingleModifier {
    pub fn as_id(self) -> &'static str {
        match self {
            Self::RightAltOption => "right_alt_option",
            Self::LeftAltOption => "left_alt_option",
            Self::RightControl => "right_control",
            Self::LeftControl => "left_control",
            Self::RightShift => "right_shift",
            Self::LeftShift => "left_shift",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "right_alt_option" | "right_option" | "right_alt" | "roption" | "ralt" => {
                Some(Self::RightAltOption)
            }
            "left_alt_option" | "left_option" | "left_alt" | "loption" | "lalt" => {
                Some(Self::LeftAltOption)
            }
            "right_control" | "right_ctrl" | "rctrl" => Some(Self::RightControl),
            "left_control" | "left_ctrl" | "lctrl" => Some(Self::LeftControl),
            "right_shift" | "rshift" => Some(Self::RightShift),
            "left_shift" | "lshift" => Some(Self::LeftShift),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::RightAltOption => "Right Option (⌥)",
                Self::LeftAltOption => "Left Option (⌥)",
                Self::RightControl => "Right Control (⌃)",
                Self::LeftControl => "Left Control (⌃)",
                Self::RightShift => "Right Shift (⇧)",
                Self::LeftShift => "Left Shift (⇧)",
            }
        }
        #[cfg(target_os = "windows")]
        {
            match self {
                Self::RightAltOption => "Right Alt",
                Self::LeftAltOption => "Left Alt",
                Self::RightControl => "Right Ctrl",
                Self::LeftControl => "Left Ctrl",
                Self::RightShift => "Right Shift",
                Self::LeftShift => "Left Shift",
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            match self {
                Self::RightAltOption => "Right Alt/Option",
                Self::LeftAltOption => "Left Alt/Option",
                Self::RightControl => "Right Control",
                Self::LeftControl => "Left Control",
                Self::RightShift => "Right Shift",
                Self::LeftShift => "Left Shift",
            }
        }
    }

    /// macOS virtual key code (`HIToolbox/Events.h`).
    pub fn macos_key_code(self) -> u16 {
        match self {
            Self::RightAltOption => 0x3D, // kVK_RightOption
            Self::LeftAltOption => 0x3A,  // kVK_Option
            Self::RightControl => 0x3E,   // kVK_RightControl
            Self::LeftControl => 0x3B,    // kVK_Control
            Self::RightShift => 0x3C,     // kVK_RightShift
            Self::LeftShift => 0x38,      // kVK_Shift
        }
    }

    /// macOS device-dependent modifier bitmask (`IOKit/hidsystem/IOLLEvent.h`).
    pub fn macos_device_flag_mask(self) -> u64 {
        match self {
            Self::RightAltOption => 0x0000_0040, // NX_DEVICERALTKEYMASK
            Self::LeftAltOption => 0x0000_0020,  // NX_DEVICELALTKEYMASK
            Self::RightControl => 0x0000_2000,   // NX_DEVICERCTLKEYMASK
            Self::LeftControl => 0x0000_0001,    // NX_DEVICELCTLKEYMASK
            Self::RightShift => 0x0000_0004,     // NX_DEVICERSHIFTKEYMASK
            Self::LeftShift => 0x0000_0002,      // NX_DEVICELSHIFTKEYMASK
        }
    }

    /// Combined left + right macOS device-dependent bitmask for this modifier's family.
    pub fn macos_family_device_flag_mask(self) -> u64 {
        match self {
            Self::RightAltOption | Self::LeftAltOption => {
                Self::LeftAltOption.macos_device_flag_mask()
                    | Self::RightAltOption.macos_device_flag_mask()
            }
            Self::RightControl | Self::LeftControl => {
                Self::LeftControl.macos_device_flag_mask()
                    | Self::RightControl.macos_device_flag_mask()
            }
            Self::RightShift | Self::LeftShift => {
                Self::LeftShift.macos_device_flag_mask() | Self::RightShift.macos_device_flag_mask()
            }
        }
    }

    /// macOS device-independent modifier bitmask (`NSEventModifierFlags` / `CGEventFlags`).
    pub fn macos_independent_flag_mask(self) -> u64 {
        match self {
            Self::RightAltOption | Self::LeftAltOption => 1 << 19, // NSEventModifierFlagOption
            Self::RightControl | Self::LeftControl => 1 << 18,     // NSEventModifierFlagControl
            Self::RightShift | Self::LeftShift => 1 << 17,         // NSEventModifierFlagShift
        }
    }

    /// Windows virtual-key code (`WinUser.h`).
    pub fn windows_vk(self) -> u32 {
        match self {
            Self::RightAltOption => 0xA5, // VK_RMENU
            Self::LeftAltOption => 0xA4,  // VK_LMENU
            Self::RightControl => 0xA3,   // VK_RCONTROL
            Self::LeftControl => 0xA2,    // VK_LCONTROL
            Self::RightShift => 0xA1,     // VK_RSHIFT
            Self::LeftShift => 0xA0,      // VK_LSHIFT
        }
    }

    /// Whether this modifier is an Alt key (requires menu/Ribbon suppression on Windows).
    pub fn is_alt(self) -> bool {
        matches!(self, Self::RightAltOption | Self::LeftAltOption)
    }
}

/// Modifier set for a global hotkey combination.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ComboModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl ComboModifiers {
    pub fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.meta
    }

    pub fn to_strings(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.ctrl {
            out.push("ctrl");
        }
        if self.alt {
            out.push("alt");
        }
        if self.shift {
            out.push("shift");
        }
        if self.meta {
            out.push("meta");
        }
        out
    }

    pub fn from_strings<S: AsRef<str>>(items: &[S]) -> Result<Self, PttError> {
        let mut mods = Self::default();
        for item in items {
            match item.as_ref().trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" | "option" | "opt" => mods.alt = true,
                "shift" => mods.shift = true,
                "meta" | "cmd" | "command" | "super" | "win" => mods.meta = true,
                other => {
                    return Err(PttError::InvalidBinding {
                        detail: format!("unknown combo modifier `{other}`"),
                    });
                }
            }
        }
        Ok(mods)
    }

    /// Carbon `RegisterEventHotKey` modifier bitmask (`Events.h`).
    pub fn macos_carbon_mask(self) -> u32 {
        let mut mask = 0u32;
        if self.meta {
            mask |= 1 << 8; // cmdKey
        }
        if self.shift {
            mask |= 1 << 9; // shiftKey
        }
        if self.alt {
            mask |= 1 << 11; // optionKey
        }
        if self.ctrl {
            mask |= 1 << 12; // controlKey
        }
        mask
    }

    /// Win32 `RegisterHotKey` modifier bitmask (`WinUser.h`, without `MOD_NOREPEAT`).
    pub fn windows_mod_mask(self) -> u32 {
        let mut mask = 0u32;
        if self.alt {
            mask |= 0x0001; // MOD_ALT
        }
        if self.ctrl {
            mask |= 0x0002; // MOD_CONTROL
        }
        if self.shift {
            mask |= 0x0004; // MOD_SHIFT
        }
        if self.meta {
            mask |= 0x0008; // MOD_WIN
        }
        mask
    }
}

/// Primary non-modifier key for a global combo hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Space,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}

impl KeyCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Space => "Space",
            Self::KeyA => "KeyA",
            Self::KeyB => "KeyB",
            Self::KeyC => "KeyC",
            Self::KeyD => "KeyD",
            Self::KeyE => "KeyE",
            Self::KeyF => "KeyF",
            Self::KeyG => "KeyG",
            Self::KeyH => "KeyH",
            Self::KeyI => "KeyI",
            Self::KeyJ => "KeyJ",
            Self::KeyK => "KeyK",
            Self::KeyL => "KeyL",
            Self::KeyM => "KeyM",
            Self::KeyN => "KeyN",
            Self::KeyO => "KeyO",
            Self::KeyP => "KeyP",
            Self::KeyQ => "KeyQ",
            Self::KeyR => "KeyR",
            Self::KeyS => "KeyS",
            Self::KeyT => "KeyT",
            Self::KeyU => "KeyU",
            Self::KeyV => "KeyV",
            Self::KeyW => "KeyW",
            Self::KeyX => "KeyX",
            Self::KeyY => "KeyY",
            Self::KeyZ => "KeyZ",
            Self::Digit0 => "Digit0",
            Self::Digit1 => "Digit1",
            Self::Digit2 => "Digit2",
            Self::Digit3 => "Digit3",
            Self::Digit4 => "Digit4",
            Self::Digit5 => "Digit5",
            Self::Digit6 => "Digit6",
            Self::Digit7 => "Digit7",
            Self::Digit8 => "Digit8",
            Self::Digit9 => "Digit9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Space => "Space",
            Self::KeyA => "A",
            Self::KeyB => "B",
            Self::KeyC => "C",
            Self::KeyD => "D",
            Self::KeyE => "E",
            Self::KeyF => "F",
            Self::KeyG => "G",
            Self::KeyH => "H",
            Self::KeyI => "I",
            Self::KeyJ => "J",
            Self::KeyK => "K",
            Self::KeyL => "L",
            Self::KeyM => "M",
            Self::KeyN => "N",
            Self::KeyO => "O",
            Self::KeyP => "P",
            Self::KeyQ => "Q",
            Self::KeyR => "R",
            Self::KeyS => "S",
            Self::KeyT => "T",
            Self::KeyU => "U",
            Self::KeyV => "V",
            Self::KeyW => "W",
            Self::KeyX => "X",
            Self::KeyY => "Y",
            Self::KeyZ => "Z",
            Self::Digit0 => "0",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        let upper = trimmed.to_ascii_uppercase();
        match upper.as_str() {
            "SPACE" => Some(Self::Space),
            "A" | "KEYA" => Some(Self::KeyA),
            "B" | "KEYB" => Some(Self::KeyB),
            "C" | "KEYC" => Some(Self::KeyC),
            "D" | "KEYD" => Some(Self::KeyD),
            "E" | "KEYE" => Some(Self::KeyE),
            "F" | "KEYF" => Some(Self::KeyF),
            "G" | "KEYG" => Some(Self::KeyG),
            "H" | "KEYH" => Some(Self::KeyH),
            "I" | "KEYI" => Some(Self::KeyI),
            "J" | "KEYJ" => Some(Self::KeyJ),
            "K" | "KEYK" => Some(Self::KeyK),
            "L" | "KEYL" => Some(Self::KeyL),
            "M" | "KEYM" => Some(Self::KeyM),
            "N" | "KEYN" => Some(Self::KeyN),
            "O" | "KEYO" => Some(Self::KeyO),
            "P" | "KEYP" => Some(Self::KeyP),
            "Q" | "KEYQ" => Some(Self::KeyQ),
            "R" | "KEYR" => Some(Self::KeyR),
            "S" | "KEYS" => Some(Self::KeyS),
            "T" | "KEYT" => Some(Self::KeyT),
            "U" | "KEYU" => Some(Self::KeyU),
            "V" | "KEYV" => Some(Self::KeyV),
            "W" | "KEYW" => Some(Self::KeyW),
            "X" | "KEYX" => Some(Self::KeyX),
            "Y" | "KEYY" => Some(Self::KeyY),
            "Z" | "KEYZ" => Some(Self::KeyZ),
            "0" | "DIGIT0" => Some(Self::Digit0),
            "1" | "DIGIT1" => Some(Self::Digit1),
            "2" | "DIGIT2" => Some(Self::Digit2),
            "3" | "DIGIT3" => Some(Self::Digit3),
            "4" | "DIGIT4" => Some(Self::Digit4),
            "5" | "DIGIT5" => Some(Self::Digit5),
            "6" | "DIGIT6" => Some(Self::Digit6),
            "7" | "DIGIT7" => Some(Self::Digit7),
            "8" | "DIGIT8" => Some(Self::Digit8),
            "9" | "DIGIT9" => Some(Self::Digit9),
            "F1" => Some(Self::F1),
            "F2" => Some(Self::F2),
            "F3" => Some(Self::F3),
            "F4" => Some(Self::F4),
            "F5" => Some(Self::F5),
            "F6" => Some(Self::F6),
            "F7" => Some(Self::F7),
            "F8" => Some(Self::F8),
            "F9" => Some(Self::F9),
            "F10" => Some(Self::F10),
            "F11" => Some(Self::F11),
            "F12" => Some(Self::F12),
            _ => None,
        }
    }

    /// macOS Carbon virtual key code (`HIToolbox/Events.h`).
    pub fn macos_key_code(self) -> u16 {
        match self {
            Self::Space => 0x31,
            Self::KeyA => 0x00,
            Self::KeyB => 0x0B,
            Self::KeyC => 0x08,
            Self::KeyD => 0x02,
            Self::KeyE => 0x0E,
            Self::KeyF => 0x03,
            Self::KeyG => 0x05,
            Self::KeyH => 0x04,
            Self::KeyI => 0x22,
            Self::KeyJ => 0x26,
            Self::KeyK => 0x28,
            Self::KeyL => 0x25,
            Self::KeyM => 0x2E,
            Self::KeyN => 0x2D,
            Self::KeyO => 0x1F,
            Self::KeyP => 0x23,
            Self::KeyQ => 0x0C,
            Self::KeyR => 0x0F,
            Self::KeyS => 0x01,
            Self::KeyT => 0x11,
            Self::KeyU => 0x20,
            Self::KeyV => 0x09,
            Self::KeyW => 0x0D,
            Self::KeyX => 0x07,
            Self::KeyY => 0x10,
            Self::KeyZ => 0x06,
            Self::Digit0 => 0x1D,
            Self::Digit1 => 0x12,
            Self::Digit2 => 0x13,
            Self::Digit3 => 0x14,
            Self::Digit4 => 0x15,
            Self::Digit5 => 0x17,
            Self::Digit6 => 0x16,
            Self::Digit7 => 0x1A,
            Self::Digit8 => 0x1C,
            Self::Digit9 => 0x19,
            Self::F1 => 0x7A,
            Self::F2 => 0x78,
            Self::F3 => 0x63,
            Self::F4 => 0x76,
            Self::F5 => 0x60,
            Self::F6 => 0x61,
            Self::F7 => 0x62,
            Self::F8 => 0x64,
            Self::F9 => 0x65,
            Self::F10 => 0x6D,
            Self::F11 => 0x67,
            Self::F12 => 0x6F,
        }
    }

    /// Windows virtual-key code (`WinUser.h`).
    pub fn windows_vk(self) -> u32 {
        match self {
            Self::Space => 0x20,
            Self::KeyA => 0x41,
            Self::KeyB => 0x42,
            Self::KeyC => 0x43,
            Self::KeyD => 0x44,
            Self::KeyE => 0x45,
            Self::KeyF => 0x46,
            Self::KeyG => 0x47,
            Self::KeyH => 0x48,
            Self::KeyI => 0x49,
            Self::KeyJ => 0x4A,
            Self::KeyK => 0x4B,
            Self::KeyL => 0x4C,
            Self::KeyM => 0x4D,
            Self::KeyN => 0x4E,
            Self::KeyO => 0x4F,
            Self::KeyP => 0x50,
            Self::KeyQ => 0x51,
            Self::KeyR => 0x52,
            Self::KeyS => 0x53,
            Self::KeyT => 0x54,
            Self::KeyU => 0x55,
            Self::KeyV => 0x56,
            Self::KeyW => 0x57,
            Self::KeyX => 0x58,
            Self::KeyY => 0x59,
            Self::KeyZ => 0x5A,
            Self::Digit0 => 0x30,
            Self::Digit1 => 0x31,
            Self::Digit2 => 0x32,
            Self::Digit3 => 0x33,
            Self::Digit4 => 0x34,
            Self::Digit5 => 0x35,
            Self::Digit6 => 0x36,
            Self::Digit7 => 0x37,
            Self::Digit8 => 0x38,
            Self::Digit9 => 0x39,
            Self::F1 => 0x70,
            Self::F2 => 0x71,
            Self::F3 => 0x72,
            Self::F4 => 0x73,
            Self::F5 => 0x74,
            Self::F6 => 0x75,
            Self::F7 => 0x76,
            Self::F8 => 0x77,
            Self::F9 => 0x78,
            Self::F10 => 0x79,
            Self::F11 => 0x7A,
            Self::F12 => 0x7B,
        }
    }
}

/// Configured PTT trigger binding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PttBinding {
    /// Default mode: single modifier key (macOS Right Option / Windows Right Alt).
    SingleModifier(SingleModifier),
    /// Optional mode: global modifier + primary key combination.
    Combo {
        modifiers: ComboModifiers,
        key: KeyCode,
    },
}

impl Default for PttBinding {
    fn default() -> Self {
        Self::default_single_modifier()
    }
}

impl PttBinding {
    pub fn default_single_modifier() -> Self {
        Self::SingleModifier(SingleModifier::RightAltOption)
    }

    pub fn default_combo() -> Self {
        Self::Combo {
            modifiers: ComboModifiers {
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
            },
            key: KeyCode::Space,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::SingleModifier(_) => "single_modifier",
            Self::Combo { .. } => "combo",
        }
    }

    pub fn validate(&self) -> Result<(), PttError> {
        match self {
            Self::SingleModifier(_) => Ok(()),
            Self::Combo { modifiers, .. } => {
                if !modifiers.any() {
                    return Err(PttError::InvalidBinding {
                        detail: "combo binding must include at least one modifier".to_owned(),
                    });
                }
                Ok(())
            }
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::SingleModifier(m) => m.label().to_owned(),
            Self::Combo { modifiers, key } => {
                let mut parts: Vec<&'static str> = Vec::new();
                if modifiers.ctrl {
                    parts.push("Ctrl");
                }
                if modifiers.alt {
                    #[cfg(target_os = "macos")]
                    parts.push("Option");
                    #[cfg(not(target_os = "macos"))]
                    parts.push("Alt");
                }
                if modifiers.shift {
                    parts.push("Shift");
                }
                if modifiers.meta {
                    #[cfg(target_os = "macos")]
                    parts.push("Cmd");
                    #[cfg(not(target_os = "macos"))]
                    parts.push("Win");
                }
                parts.push(key.display_label());
                parts.join("+")
            }
        }
    }
}

/// Complete configuration for the PTT state machine and watchdog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PttConfig {
    pub binding: PttBinding,
    /// Unified single Hold vs Tap-to-Latch threshold (default: 250ms).
    pub latch_threshold: Duration,
    /// Watchdog physical key-state probe period (default: 50ms).
    pub watchdog_interval: Duration,
    /// Consecutive released polls before synthesizing a lost `keyUp` (default: 2 => 100ms <= 180ms).
    pub watchdog_confirm_polls: u32,
    /// Hard upper bound for any active listening session (default: 60s).
    pub hard_timeout: Duration,
}

impl Default for PttConfig {
    fn default() -> Self {
        Self {
            binding: PttBinding::default(),
            latch_threshold: Duration::from_millis(DEFAULT_LATCH_THRESHOLD_MS),
            watchdog_interval: Duration::from_millis(DEFAULT_WATCHDOG_INTERVAL_MS),
            watchdog_confirm_polls: DEFAULT_WATCHDOG_CONFIRM_POLLS,
            hard_timeout: Duration::from_secs(DEFAULT_HARD_TIMEOUT_MS / 1000),
        }
    }
}

impl PttConfig {
    pub fn with_binding(binding: PttBinding) -> Self {
        Self {
            binding,
            ..Self::default()
        }
    }
}
