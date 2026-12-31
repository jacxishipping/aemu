//! Virtio-input device model (device id 18).
//!
//! Mirrors the Linux `virtio_input` driver contract: a 136-byte configuration
//! space (`select`, `subsel`, `size`, union) that describes a single-touch
//! absolute pointer with a keyboard, queue 0 (`events`) that delivers
//! `virtio_input_event` records (8 bytes each) to guest buffers, and queue 1
//! (`status`) that accepts LED/status events from the guest.
//!
//! Host-side input entry points:
//! * [`InputDevice::queue_pointer`] and [`InputDevice::queue_gesture`] convert
//!   `aemu-input` pointer samples into `EV_ABS`/`EV_KEY`/`EV_SYN` events.
//! * [`InputDevice::queue_key`] maps Android key names (via
//!   [`aemu_input::map_key`]) to Linux evdev key codes.
//! * [`InputDevice::queue_event`] queues raw evdev events.

use crate::mmio::{DEVICE_TYPE_INPUT, VIRTIO_F_VERSION_1, VirtioDevice};
use crate::queue::{GuestMem, VirtQueue};
use aemu_core::{AemuError, Result};
use aemu_input::{GesturePlan, PointerAction};
use std::collections::VecDeque;

/// Event virtual queue index (device → guest).
pub const INPUT_EVENT_QUEUE: usize = 0;
/// Status queue index (guest → device).
pub const INPUT_STATUS_QUEUE: usize = 1;

/// Size of `struct virtio_input_config`.
pub const CONFIG_LEN: usize = 136;
const CONFIG_SIZE_OFFSET: usize = 2;
const CONFIG_UNION_OFFSET: usize = 8;

/// `virtio_input_config.select` values.
pub const CFG_UNSET: u8 = 0x00;
pub const CFG_ID_NAME: u8 = 0x01;
pub const CFG_ID_SERIAL: u8 = 0x02;
pub const CFG_ID_DEVIDS: u8 = 0x03;
pub const CFG_PROP_BITS: u8 = 0x10;
pub const CFG_EV_BITS: u8 = 0x11;
pub const CFG_ABS_INFO: u8 = 0x12;
pub const CFG_KEY_BITS: u8 = 0x20;
pub const CFG_REL_BITS: u8 = 0x21;
pub const CFG_MSC_BITS: u8 = 0x22;
pub const CFG_LED_BITS: u8 = 0x23;
pub const CFG_REP_BITS: u8 = 0x24;
pub const CFG_SW_BITS: u8 = 0x25;

/// Linux input event types.
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_MSC: u16 = 0x04;
pub const EV_SW: u16 = 0x05;
pub const EV_LED: u16 = 0x11;
pub const EV_SND: u16 = 0x12;
pub const EV_REP: u16 = 0x14;

/// `EV_SYN` codes.
pub const SYN_REPORT: u16 = 0;
/// `EV_KEY` codes.
pub const BTN_TOUCH: u16 = 0x14a;
/// `EV_ABS` codes.
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

/// Linux `INPUT_PROP_DIRECT` (the pointer maps directly to a screen).
pub const INPUT_PROP_DIRECT: u8 = 0x01;
/// Linux `BUS_VIRTUAL` (used as the bus type in `virtio_input_devids`).
pub const BUS_VIRTUAL: u16 = 0x06;

/// Size of one encoded `virtio_input_event`.
pub const EVENT_SIZE: usize = 8;
/// Size of `virtio_input_absinfo`.
pub const ABSINFO_SIZE: usize = 20;
const EVENT_BUFFER_LIMIT: usize = 4096;
const NAME_LIMIT: usize = 127;
const KEY_BITMAP_BYTES: usize = 32;

/// One evdev-style input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: u32,
}

impl InputEvent {
    pub const fn new(kind: u16, code: u16, value: u32) -> Self {
        Self { kind, code, value }
    }

    /// `struct virtio_input_event` wire encoding (little-endian).
    pub fn to_bytes(self) -> [u8; EVENT_SIZE] {
        let mut out = [0u8; EVENT_SIZE];
        out[0..2].copy_from_slice(&self.kind.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < EVENT_SIZE {
            return None;
        }
        let kind = u16::from_le_bytes([bytes[0], bytes[1]]);
        let code = u16::from_le_bytes([bytes[2], bytes[3]]);
        let value = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        Some(Self { kind, code, value })
    }
}

/// Linux evdev key codes advertised in `EV_BITS`/`EV_KEY`.
///
/// Covers a full US keyboard, navigation keys, and the Android system keys
/// (`POWER`, `VOLUMEUP`, `VOLUMEDOWN`, `MENU`, `BACK`, `HOMEPAGE`).
pub const SUPPORTED_KEYS: &[u16] = &[
    1, // KEY_ESC
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, // KEY_1 .. KEY_0
    12, // KEY_MINUS
    13, // KEY_EQUAL
    14, // KEY_BACKSPACE
    15, // KEY_TAB
    16, 17, 18, 19, 20, 21, 22, 23, 24, 25, // KEY_Q .. KEY_P
    26, // KEY_LEFTBRACE
    27, // KEY_RIGHTBRACE
    28, // KEY_ENTER
    29, // KEY_LEFTCTRL
    30, 31, 32, 33, 34, 35, 36, 37, 38, // KEY_A .. KEY_L
    39, // KEY_SEMICOLON
    40, // KEY_APOSTROPHE
    41, // KEY_GRAVE
    42, // KEY_LEFTSHIFT
    43, // KEY_BACKSLASH
    44, 45, 46, 47, 48, 49, 50, // KEY_Z .. KEY_M
    51, // KEY_COMMA
    52, // KEY_DOT
    53, // KEY_SLASH
    54, // KEY_RIGHTSHIFT
    56, // KEY_LEFTALT
    57, // KEY_SPACE
    58, // KEY_CAPSLOCK
    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70,  // KEY_F1 .. KEY_F11
    97,  // KEY_RIGHTCTRL
    100, // KEY_RIGHTALT
    102, 103, 104, 105, 106, 107, 108, 109, 110, 111, // HOME .. DELETE
    113, // KEY_MUTE
    114, 115, // KEY_VOLUMEDOWN, KEY_VOLUMEUP
    116, // KEY_POWER
    119, // KEY_PAUSE
    139, // KEY_MENU
    142, // KEY_SLEEP
    143, // KEY_WAKEUP
    158, // KEY_BACK
    163, // KEY_NEXTSONG
    164, // KEY_PLAYPAUSE
    165, // KEY_PREVIOUSSONG
    172, // KEY_HOMEPAGE
    207, // KEY_PLAY
    212, // KEY_CAMERA
    217, // KEY_SEARCH
    224, // KEY_BRIGHTNESSDOWN
    225, // KEY_BRIGHTNESSUP
];

fn key_bitmap() -> [u8; KEY_BITMAP_BYTES] {
    let mut bits = [0u8; KEY_BITMAP_BYTES];
    for &code in SUPPORTED_KEYS {
        let index = usize::from(code);
        if index < KEY_BITMAP_BYTES * 8 {
            bits[index / 8] |= 1 << (index % 8);
        }
    }
    bits
}

fn is_supported_key(code: u16) -> bool {
    SUPPORTED_KEYS.contains(&code)
}

/// Map an Android key name, keycode, or single printable ASCII character to a
/// Linux evdev key code (`KEY_*`), or `None` when the key has no mapping on
/// this device.
///
/// Names are resolved with [`aemu_input::map_key`], so aliases (`"enter"`,
/// `"volume_up"`), explicit Android keycodes (`"KEYCODE_A"`), and single
/// characters (`"a"`, `"7"`, `" "`) are all accepted.
pub fn linux_keycode(name: &str) -> Option<u16> {
    let canonical = aemu_input::map_key(name).ok()?;
    let suffix = canonical.strip_prefix("KEYCODE_")?;
    let code = match suffix {
        "A" => 30,
        "B" => 48,
        "C" => 46,
        "D" => 32,
        "E" => 18,
        "F" => 33,
        "G" => 34,
        "H" => 35,
        "I" => 23,
        "J" => 36,
        "K" => 37,
        "L" => 38,
        "M" => 50,
        "N" => 49,
        "O" => 24,
        "P" => 25,
        "Q" => 16,
        "R" => 19,
        "S" => 31,
        "T" => 20,
        "U" => 22,
        "V" => 47,
        "W" => 17,
        "X" => 45,
        "Y" => 21,
        "Z" => 44,
        "0" => 11,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "SPACE" => 57,
        "ENTER" => 28,
        "TAB" => 15,
        "DEL" => 14,
        "FORWARD_DEL" => 111,
        "ESCAPE" => 1,
        "MINUS" => 12,
        "EQUALS" => 13,
        "LEFT_BRACKET" => 26,
        "RIGHT_BRACKET" => 27,
        "BACKSLASH" => 43,
        "SEMICOLON" => 39,
        "APOSTROPHE" => 40,
        "GRAVE" => 41,
        "COMMA" => 51,
        "PERIOD" => 52,
        "SLASH" => 53,
        "DPAD_UP" => 103,
        "DPAD_DOWN" => 108,
        "DPAD_LEFT" => 105,
        "DPAD_RIGHT" => 106,
        "DPAD_CENTER" => 28,
        "HOME" => 102,
        "MOVE_HOME" => 102,
        "MOVE_END" => 107,
        "PAGE_UP" => 104,
        "PAGE_DOWN" => 109,
        "INSERT" => 110,
        "MENU" => 139,
        "BACK" => 158,
        "SEARCH" => 217,
        "VOLUME_UP" => 115,
        "VOLUME_DOWN" => 114,
        "MUTE" => 113,
        "POWER" => 116,
        "CAMERA" => 212,
        "SHIFT_LEFT" => 42,
        "SHIFT_RIGHT" => 54,
        "CTRL_LEFT" => 29,
        "CTRL_RIGHT" => 97,
        "ALT_LEFT" => 56,
        "ALT_RIGHT" => 100,
        "CAPS_LOCK" => 58,
        "BRIGHTNESS_UP" => 225,
        "BRIGHTNESS_DOWN" => 224,
        "SLEEP" => 142,
        "WAKEUP" => 143,
        "MEDIA_PLAY_PAUSE" => 164,
        "MEDIA_PLAY" => 207,
        "MEDIA_PAUSE" => 119,
        "MEDIA_NEXT" => 163,
        "MEDIA_PREVIOUS" => 165,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "F11" => 69,
        "F12" => 70,
        _ => return None,
    };
    Some(code)
}

/// Host-side state of a virtio-input device.
pub struct InputDevice {
    events: VirtQueue,
    status: VirtQueue,
    select: u8,
    subsel: u8,
    width: u32,
    height: u32,
    name: String,
    serial: String,
    pending: VecDeque<InputEvent>,
    dropped_events: u64,
    led_state: u32,
    status_events: u64,
}

impl InputDevice {
    /// Create a single-touch absolute pointer sized `width` x `height` px.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(AemuError::InvalidInput(format!(
                "virtio-input display must be non-zero (got {width}x{height})"
            )));
        }
        Ok(Self {
            events: VirtQueue::default(),
            status: VirtQueue::default(),
            select: CFG_UNSET,
            subsel: 0,
            width,
            height,
            name: "AEMU virtio-input touchscreen".to_string(),
            serial: "aemu-input-0".to_string(),
            pending: VecDeque::new(),
            dropped_events: 0,
            led_state: 0,
            status_events: 0,
        })
    }

    /// Pointer coordinate space width (pixels).
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Pointer coordinate space height (pixels).
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Events waiting for a guest buffer.
    pub fn pending_events(&self) -> usize {
        self.pending.len()
    }

    /// Events discarded because the pending queue was full.
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// Whether the guest should be notified that events are waiting.
    pub fn has_pending_events(&self) -> bool {
        !self.pending.is_empty()
    }

    /// LED state most recently set by the guest through the status queue.
    pub fn led_state(&self) -> u32 {
        self.led_state
    }

    /// Number of status events consumed from the guest since construction.
    pub fn status_event_count(&self) -> u64 {
        self.status_events
    }

    pub fn queues(&self) -> [&VirtQueue; 2] {
        [&self.events, &self.status]
    }

    /// Mutable access to a queue (tests and snapshot restore).
    pub fn queue_mut(&mut self, index: usize) -> Option<&mut VirtQueue> {
        match index {
            INPUT_EVENT_QUEUE => Some(&mut self.events),
            INPUT_STATUS_QUEUE => Some(&mut self.status),
            _ => None,
        }
    }

    /// Queue one raw evdev event. Returns `false` (and drops it) when the
    /// bounded pending queue is full.
    pub fn queue_event(&mut self, kind: u16, code: u16, value: u32) -> bool {
        if self.pending.len() >= EVENT_BUFFER_LIMIT {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return false;
        }
        self.pending.push_back(InputEvent::new(kind, code, value));
        true
    }

    /// Queue a key press (`pressed = true`) or release followed by `SYN_REPORT`.
    ///
    /// `key` accepts the same names as [`linux_keycode`]. Returns
    /// `AemuError::InvalidInput` for unknown or unmappable keys.
    pub fn queue_key(&mut self, key: &str, pressed: bool) -> Result<()> {
        let code = linux_keycode(key).ok_or_else(|| {
            AemuError::InvalidInput(format!("virtio-input has no Linux key code for {key:?}"))
        })?;
        if !is_supported_key(code) {
            return Err(AemuError::InvalidInput(format!(
                "virtio-input does not advertise Linux key code {code} ({key:?})"
            )));
        }
        self.queue_event(EV_KEY, code, u32::from(pressed));
        self.queue_event(EV_SYN, SYN_REPORT, 0);
        Ok(())
    }

    /// Queue pointer events for one `aemu-input` sample, clamped to the
    /// display. Non-finite coordinates are rejected.
    pub fn queue_pointer(&mut self, action: PointerAction, x: f32, y: f32) -> Result<()> {
        if !x.is_finite() || !y.is_finite() {
            return Err(AemuError::InvalidInput(format!(
                "virtio-input pointer coordinates must be finite (got {x}, {y})"
            )));
        }
        let abs_x = scale_coordinate(x, self.width);
        let abs_y = scale_coordinate(y, self.height);
        self.queue_event(EV_ABS, ABS_X, abs_x);
        self.queue_event(EV_ABS, ABS_Y, abs_y);
        match action {
            PointerAction::Down => {
                self.queue_event(EV_KEY, BTN_TOUCH, 1);
            }
            PointerAction::Move => {}
            PointerAction::Up => {
                self.queue_event(EV_KEY, BTN_TOUCH, 0);
            }
        }
        self.queue_event(EV_SYN, SYN_REPORT, 0);
        Ok(())
    }

    /// Queue all samples of a gesture plan in sorted order, returning the
    /// number of pointer samples encoded.
    pub fn queue_gesture(&mut self, plan: &GesturePlan) -> Result<usize> {
        let mut count = 0;
        for sample in &plan.samples {
            self.queue_pointer(sample.action, sample.x, sample.y)?;
            count += 1;
        }
        Ok(count)
    }

    /// Queue a tap at pixel `(x, y)`: down, then up.
    pub fn queue_tap(&mut self, x: u32, y: u32) -> Result<()> {
        self.queue_pointer(PointerAction::Down, x as f32, y as f32)?;
        self.queue_pointer(PointerAction::Up, x as f32, y as f32)
    }

    /// Process every available descriptor on the given queue index.
    pub fn process_queue(&mut self, index: usize, mem: &impl GuestMem) -> Result<usize> {
        match index {
            INPUT_EVENT_QUEUE => self.process_events(mem),
            INPUT_STATUS_QUEUE => self.process_status(mem),
            other => Err(AemuError::InvalidInput(format!(
                "virtio-input has no queue {other}"
            ))),
        }
    }

    fn process_events(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.events.is_ready() {
            return Err(AemuError::InvalidInput(
                "virtio-input event queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while !self.pending.is_empty() {
            // With no events pending, guest buffers stay in the available ring
            // untouched until something is queued.
            let Some(chain) = self.events.pop_available(mem)? else {
                break;
            };
            let capacity = chain.writable_len();
            let fit = capacity / EVENT_SIZE;
            if fit == 0 {
                // Buffer too small for even one event: return it unused.
                self.events.push_used(mem, chain.head, 0)?;
                completed += 1;
                continue;
            }
            let take = fit.min(self.pending.len());
            let mut bytes = Vec::with_capacity(take * EVENT_SIZE);
            for _ in 0..take {
                if let Some(event) = self.pending.pop_front() {
                    bytes.extend_from_slice(&event.to_bytes());
                }
            }
            let written = chain.write_all(mem, &bytes)?;
            self.events.push_used(mem, chain.head, written as u32)?;
            completed += 1;
        }
        Ok(completed)
    }

    fn process_status(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.status.is_ready() {
            return Err(AemuError::InvalidInput(
                "virtio-input status queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.status.pop_available(mem)? {
            let data = chain.read_all(mem)?;
            for chunk in data.chunks_exact(EVENT_SIZE) {
                if let Some(event) = InputEvent::from_bytes(chunk) {
                    self.handle_status_event(event);
                }
            }
            self.status.push_used(mem, chain.head, 0)?;
            completed += 1;
        }
        Ok(completed)
    }

    fn handle_status_event(&mut self, event: InputEvent) {
        self.status_events = self.status_events.saturating_add(1);
        if event.kind == EV_LED && event.code < 32 {
            let bit = 1u32 << event.code;
            if event.value != 0 {
                self.led_state |= bit;
            } else {
                self.led_state &= !bit;
            }
        }
    }

    /// Full 136-byte configuration space as the guest would read it.
    pub fn config_bytes(&self) -> [u8; CONFIG_LEN] {
        let mut config = [0u8; CONFIG_LEN];
        config[0] = self.select;
        config[1] = self.subsel;
        let union = &mut config[CONFIG_UNION_OFFSET..];
        let mut size = 0usize;
        match self.select {
            CFG_ID_NAME => {
                let bytes = self.name.as_bytes();
                let len = bytes.len().min(NAME_LIMIT);
                union[..len].copy_from_slice(&bytes[..len]);
                size = len;
            }
            CFG_ID_SERIAL => {
                let bytes = self.serial.as_bytes();
                let len = bytes.len().min(NAME_LIMIT);
                union[..len].copy_from_slice(&bytes[..len]);
                size = len;
            }
            CFG_ID_DEVIDS => {
                // struct virtio_input_devids { __le16 bustype, vendor, product, version }
                let ids: [u16; 4] = [BUS_VIRTUAL, 0x0001, 0x0001, 0x0001];
                for (index, value) in ids.iter().enumerate() {
                    union[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
                }
                size = 8;
            }
            CFG_PROP_BITS => {
                union[0] = INPUT_PROP_DIRECT;
                size = 1;
            }
            CFG_EV_BITS => {
                if self.subsel == EV_SYN as u8 {
                    union[0] = 1 << EV_SYN;
                    size = 1;
                } else if self.subsel == EV_KEY as u8 {
                    let bits = key_bitmap();
                    union[..KEY_BITMAP_BYTES].copy_from_slice(&bits);
                    size = KEY_BITMAP_BYTES;
                } else if self.subsel == EV_ABS as u8 {
                    union[0] = (1 << ABS_X) | (1 << ABS_Y);
                    size = 1;
                }
            }
            CFG_ABS_INFO => {
                let max = match self.subsel {
                    0 => self.width.saturating_sub(1),
                    1 => self.height.saturating_sub(1),
                    _ => {
                        config[CONFIG_SIZE_OFFSET] = 0;
                        return config;
                    }
                };
                // min, max, fuzz, flat, res
                let fields: [u32; 5] = [0, max, 0, 0, 1];
                for (index, value) in fields.iter().enumerate() {
                    union[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
                }
                size = ABSINFO_SIZE;
            }
            // KEY_BITS, REL_BITS, MSC_BITS, LED_BITS, REP_BITS, SW_BITS and
            // UNSET are all reported as empty.
            _ => {}
        }
        config[CONFIG_SIZE_OFFSET] = size as u8;
        config
    }
}

/// Clamp a logical pixel coordinate into the integer `0..=extent-1` range.
fn scale_coordinate(value: f32, extent: u32) -> u32 {
    let max = extent.saturating_sub(1) as f32;
    let clamped = value.clamp(0.0, max);
    clamped.round() as u32
}

impl VirtioDevice for InputDevice {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_INPUT
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn queue_reset(&mut self, _index: usize) {}

    fn reset(&mut self) {
        self.events.reset();
        self.status.reset();
        self.pending.clear();
        self.select = CFG_UNSET;
        self.subsel = 0;
        // LED state and counters survive for post-mortem inspection.
    }

    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let config = self.config_bytes();
        let start = offset as usize;
        let slice = config.get(start..start + buf.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "virtio-input config read at {offset:#x} length {} out of range",
                buf.len()
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let start = offset as usize;
        let end = start.checked_add(data.len()).ok_or_else(|| {
            AemuError::InvalidInput("virtio-input config write overflows".to_string())
        })?;
        if end > CONFIG_LEN {
            return Err(AemuError::InvalidInput(format!(
                "virtio-input config write [{start:#x}, {end:#x}) out of range"
            )));
        }
        for (index, byte) in data.iter().enumerate() {
            match start + index {
                0 => self.select = *byte,
                1 => self.subsel = *byte,
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Descriptor, SharedMem, write_descriptor};
    use aemu_input::{GesturePlan, PointerSample};

    const RECV_BUF: u64 = 0x18_000;
    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;
    const MEM_SIZE: usize = 0x60_000;

    struct Harness {
        dev: InputDevice,
        mem: SharedMem,
        avail_idx: [u16; 2],
        next_desc: [u16; 2],
    }

    impl Harness {
        fn new(width: u32, height: u32) -> Self {
            let mut dev = InputDevice::new(width, height).unwrap();
            for i in 0..2u64 {
                let base = 0x2000 * (i + 1);
                let q = dev.queue_mut(i as usize).unwrap();
                q.configure(8, DESC + base, AVAIL + base, USED + base)
                    .unwrap();
                q.set_ready(true).unwrap();
            }
            Self {
                dev,
                mem: SharedMem::new(MEM_SIZE),
                avail_idx: [0, 0],
                next_desc: [0, 0],
            }
        }

        /// Publish one guest buffer of `len` writable bytes on `queue`.
        fn add_buffer(&mut self, queue: usize, addr: u64, len: u32) -> (u64, u64) {
            let base = 0x2000 * (queue as u64 + 1);
            let (desc, avail, used) = (DESC + base, AVAIL + base, USED + base);
            let index = self.next_desc[queue] % 8;
            self.next_desc[queue] = self.next_desc[queue].wrapping_add(1);
            write_descriptor(
                &self.mem,
                desc + u64::from(index) * 16,
                &Descriptor {
                    addr,
                    len,
                    flags: crate::queue::VIRTQ_DESC_F_WRITE,
                    next: 0,
                },
            )
            .unwrap();
            let slot = self.avail_idx[queue] % 8;
            self.avail_idx[queue] = self.avail_idx[queue].wrapping_add(1);
            self.mem
                .write_bytes(avail + 2, &self.avail_idx[queue].to_le_bytes())
                .unwrap();
            self.mem
                .write_bytes(avail + 4 + u64::from(slot) * 2, &index.to_le_bytes())
                .unwrap();
            (used + 4 + u64::from(slot) * 8, u64::from(index))
        }

        fn used_len(&self, used_entry: u64) -> u32 {
            let mut raw = [0u8; 8];
            self.mem.read_bytes(used_entry, &mut raw).unwrap();
            u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]])
        }

        fn deliver(&mut self, addr: u64, cap: u32) -> (usize, u32) {
            let (entry, _) = self.add_buffer(INPUT_EVENT_QUEUE, addr, cap);
            let completed = self
                .dev
                .process_queue(INPUT_EVENT_QUEUE, &self.mem)
                .unwrap();
            (completed, self.used_len(entry))
        }

        fn read_event(&self, addr: u64) -> InputEvent {
            let mut raw = [0u8; EVENT_SIZE];
            self.mem.read_bytes(addr, &mut raw).unwrap();
            InputEvent::from_bytes(&raw).unwrap()
        }

        fn select(&mut self, select: u8, subsel: u8) -> ([u8; CONFIG_LEN], u8) {
            self.dev.write_config(0, &[select]).unwrap();
            self.dev.write_config(1, &[subsel]).unwrap();
            let cfg = self.dev.config_bytes();
            (cfg, cfg[CONFIG_SIZE_OFFSET])
        }
    }

    #[test]
    fn identity_strings_and_device_ids() {
        let mut h = Harness::new(1280, 720);
        let (cfg, size) = h.select(CFG_ID_NAME, 0);
        assert_eq!(usize::from(size), "AEMU virtio-input touchscreen".len());
        assert_eq!(
            &cfg[8..8 + usize::from(size)],
            b"AEMU virtio-input touchscreen"
        );
        let (cfg, size) = h.select(CFG_ID_SERIAL, 0);
        assert_eq!(usize::from(size), "aemu-input-0".len());
        assert_eq!(&cfg[8..8 + usize::from(size)], b"aemu-input-0");
        let (cfg, size) = h.select(CFG_ID_DEVIDS, 0);
        assert_eq!(size, 8);
        let read_u16 = |off: usize| u16::from_le_bytes([cfg[off], cfg[off + 1]]);
        assert_eq!(read_u16(8), BUS_VIRTUAL);
        assert_eq!(read_u16(10), 0x0001);
        assert_eq!(read_u16(12), 0x0001);
        assert_eq!(read_u16(14), 0x0001);
        // UNSET reports no data.
        let (_cfg, size) = h.select(CFG_UNSET, 0);
        assert_eq!(size, 0);
    }

    #[test]
    fn ev_bits_describe_keyboard_and_touchscreen() {
        let mut h = Harness::new(1280, 720);
        let (cfg, size) = h.select(CFG_EV_BITS, EV_KEY as u8);
        assert_eq!(usize::from(size), KEY_BITMAP_BYTES);
        let bit = |code: u16| cfg[8 + usize::from(code) / 8] & (1 << (code % 8)) != 0;
        assert!(bit(30), "KEY_A");
        assert!(bit(57), "KEY_SPACE");
        assert!(bit(116), "KEY_POWER");
        assert!(bit(158), "KEY_BACK");
        assert!(bit(172), "KEY_HOMEPAGE");
        assert!(!bit(200), "KEY_? unsupported");
        // EV_ABS: ABS_X (0) and ABS_Y (1).
        let (cfg, size) = h.select(CFG_EV_BITS, EV_ABS as u8);
        assert_eq!(size, 1);
        assert_eq!(cfg[8], 0x03);
        // EV_SYN.
        let (cfg, size) = h.select(CFG_EV_BITS, EV_SYN as u8);
        assert_eq!(size, 1);
        assert_eq!(cfg[8], 0x01);
        // Unsupported types report no bits, so the driver does not set them.
        for subsel in [
            EV_REL as u8,
            EV_MSC as u8,
            EV_SW as u8,
            EV_LED as u8,
            EV_SND as u8,
            EV_REP as u8,
            0x30,
        ] {
            let (_cfg, size) = h.select(CFG_EV_BITS, subsel);
            assert_eq!(size, 0, "EV_BITS subsel {subsel}");
        }
    }

    #[test]
    fn prop_bits_mark_direct_pointer() {
        let mut h = Harness::new(1280, 720);
        let (cfg, size) = h.select(CFG_PROP_BITS, 0);
        assert_eq!(size, 1);
        assert_eq!(cfg[8] & INPUT_PROP_DIRECT, INPUT_PROP_DIRECT);
    }

    #[test]
    fn abs_info_reports_panel_extent() {
        let mut h = Harness::new(1080, 1920);
        let (cfg, size) = h.select(CFG_ABS_INFO, ABS_X as u8);
        assert_eq!(usize::from(size), ABSINFO_SIZE);
        let field = |i: usize| u32::from_le_bytes(cfg[8 + i * 4..12 + i * 4].try_into().unwrap());
        assert_eq!(field(0), 0);
        assert_eq!(field(1), 1079);
        assert_eq!(field(2), 0);
        assert_eq!(field(3), 0);
        let (cfg, size) = h.select(CFG_ABS_INFO, ABS_Y as u8);
        assert_eq!(usize::from(size), ABSINFO_SIZE);
        assert_eq!(u32::from_le_bytes(cfg[12..16].try_into().unwrap()), 1919);
        let (_cfg, size) = h.select(CFG_ABS_INFO, 7);
        assert_eq!(size, 0);
    }

    #[test]
    fn config_space_is_bounded_and_select_writes_apply() {
        let mut h = Harness::new(640, 480);
        // Read at the very end of the config space works; one byte past fails.
        let mut byte = [0u8; 1];
        h.dev
            .read_config((CONFIG_LEN - 1) as u32, &mut byte)
            .unwrap();
        assert!(h.dev.read_config(CONFIG_LEN as u32, &mut byte).is_err());
        let mut two = [0u8; 2];
        assert!(
            h.dev
                .read_config((CONFIG_LEN - 1) as u32, &mut two)
                .is_err()
        );
        // Writes that cover select/subsel in one transfer apply both.
        h.dev.write_config(0, &[CFG_EV_BITS, EV_ABS as u8]).unwrap();
        let cfg = h.dev.config_bytes();
        assert_eq!(cfg[0], CFG_EV_BITS);
        assert_eq!(cfg[1], EV_ABS as u8);
        assert_eq!(cfg[2], 1);
        // Writes past the end are rejected.
        assert!(h.dev.write_config(CONFIG_LEN as u32, &[0]).is_err());
        // Unknown selectors report empty config.
        h.dev.write_config(0, &[CFG_KEY_BITS, 0]).unwrap();
        assert_eq!(h.dev.config_bytes()[2], 0);
    }

    #[test]
    fn key_names_map_to_linux_keycodes() {
        assert_eq!(linux_keycode("a"), Some(30));
        assert_eq!(linux_keycode("KEYCODE_A"), Some(30));
        assert_eq!(linux_keycode("Z"), Some(44));
        assert_eq!(linux_keycode("0"), Some(11));
        assert_eq!(linux_keycode("1"), Some(2));
        assert_eq!(linux_keycode("9"), Some(10));
        assert_eq!(linux_keycode("enter"), Some(28));
        assert_eq!(linux_keycode("space"), Some(57));
        assert_eq!(linux_keycode("tab"), Some(15));
        assert_eq!(linux_keycode("delete"), Some(14));
        assert_eq!(linux_keycode("forward_del"), Some(111));
        assert_eq!(linux_keycode("escape"), Some(1));
        assert_eq!(linux_keycode("back"), Some(158));
        assert_eq!(linux_keycode("home"), Some(102));
        assert_eq!(linux_keycode("menu"), Some(139));
        assert_eq!(linux_keycode("power"), Some(116));
        assert_eq!(linux_keycode("volume_up"), Some(115));
        assert_eq!(linux_keycode("volume_down"), Some(114));
        assert_eq!(linux_keycode("dpad_up"), Some(103));
        assert_eq!(linux_keycode("dpad_center"), Some(28));
        assert_eq!(linux_keycode("KEYCODE_MEDIA_PLAY"), Some(207));
        assert_eq!(linux_keycode("f1"), None, "no F-key aliases in aemu-input");
        assert_eq!(linux_keycode("KEYCODE_F1"), Some(59));
        assert_eq!(linux_keycode("not-a-key"), None);
    }

    #[test]
    fn queue_key_delivers_press_and_sync() {
        let mut h = Harness::new(1280, 720);
        h.dev.queue_key("a", true).unwrap();
        assert_eq!(h.dev.pending_events(), 2);
        let (completed, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(completed, 1);
        assert_eq!(used, 16);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_KEY, 30, 1));
        assert_eq!(
            h.read_event(RECV_BUF + 8),
            InputEvent::new(EV_SYN, SYN_REPORT, 0)
        );
        assert_eq!(h.dev.pending_events(), 0);
        // Release.
        h.dev.queue_key("a", false).unwrap();
        let (_completed, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(used, 16);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_KEY, 30, 0));
        // Unknown key is an error and queues nothing.
        assert!(h.dev.queue_key("nope", true).is_err());
        assert_eq!(h.dev.pending_events(), 0);
    }

    #[test]
    fn pending_events_leave_guest_buffers_untouched() {
        let mut h = Harness::new(1280, 720);
        let (entry, _) = h.add_buffer(INPUT_EVENT_QUEUE, RECV_BUF, 64);
        // No events: the buffer must not be consumed.
        assert_eq!(h.dev.process_queue(INPUT_EVENT_QUEUE, &h.mem).unwrap(), 0);
        let mut used_raw = [0u8; 8];
        h.mem.read_bytes(entry, &mut used_raw).unwrap();
        assert_eq!(used_raw, [0u8; 8], "used ring untouched");
        // Queueing an event then processing reuses the same buffer.
        h.dev.queue_event(EV_KEY, 30, 1);
        assert_eq!(h.dev.process_queue(INPUT_EVENT_QUEUE, &h.mem).unwrap(), 1);
        assert_eq!(h.used_len(entry), 8);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_KEY, 30, 1));
    }

    #[test]
    fn event_queue_batches_and_splits_across_buffers() {
        let mut h = Harness::new(1280, 720);
        h.dev.queue_tap(100, 200).unwrap();
        assert_eq!(h.dev.pending_events(), 8);
        // A 64-byte buffer holds exactly 8 events: everything fits.
        let (completed, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(completed, 1);
        assert_eq!(used, 64);
        assert_eq!(h.dev.pending_events(), 0);

        // Two taps = 16 events; a 64-byte buffer takes 8, the next takes 8.
        h.dev.queue_tap(1, 2).unwrap();
        h.dev.queue_tap(3, 4).unwrap();
        assert_eq!(h.dev.pending_events(), 16);
        let (completed, used) = h.deliver(RECV_BUF, 40);
        assert_eq!(completed, 1);
        assert_eq!(used, 40, "40 bytes holds 5 events");
        assert_eq!(h.dev.pending_events(), 11);
        let (completed, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(completed, 1);
        assert_eq!(used, 64);
        assert_eq!(h.dev.pending_events(), 3);
        let (completed, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(completed, 1);
        assert_eq!(used, 24);
        assert_eq!(h.dev.pending_events(), 0);
    }

    #[test]
    fn tap_encodes_abs_btn_touch_and_sync() {
        let mut h = Harness::new(1000, 500);
        h.dev.queue_tap(100, 400).unwrap();
        let (_, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(used, 64, "a tap is eight 8-byte events");
        let expected = [
            InputEvent::new(EV_ABS, ABS_X, 100),
            InputEvent::new(EV_ABS, ABS_Y, 400),
            InputEvent::new(EV_KEY, BTN_TOUCH, 1),
            InputEvent::new(EV_SYN, SYN_REPORT, 0),
        ];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(h.read_event(RECV_BUF + (i as u64) * 8), *want);
        }
    }

    #[test]
    fn pointer_samples_round_clamp_and_validate() {
        let mut h = Harness::new(100, 50);
        h.dev
            .queue_pointer(PointerAction::Down, 10.4, 20.6)
            .unwrap();
        assert_eq!(h.dev.pending_events(), 4);
        // Drain events to inspect them.
        h.deliver(RECV_BUF, 64);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_ABS, ABS_X, 10));
        assert_eq!(
            h.read_event(RECV_BUF + 8),
            InputEvent::new(EV_ABS, ABS_Y, 21)
        );
        assert_eq!(
            h.read_event(RECV_BUF + 16),
            InputEvent::new(EV_KEY, BTN_TOUCH, 1)
        );
        assert_eq!(
            h.read_event(RECV_BUF + 24),
            InputEvent::new(EV_SYN, SYN_REPORT, 0)
        );
        // Move: no BTN_TOUCH, three events; out-of-range coordinates clamp.
        h.dev
            .queue_pointer(PointerAction::Move, -50.0, 9999.0)
            .unwrap();
        assert_eq!(h.dev.pending_events(), 3);
        h.deliver(RECV_BUF, 64);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_ABS, ABS_X, 0));
        assert_eq!(
            h.read_event(RECV_BUF + 8),
            InputEvent::new(EV_ABS, ABS_Y, 49)
        );
        assert_eq!(
            h.read_event(RECV_BUF + 16),
            InputEvent::new(EV_SYN, SYN_REPORT, 0)
        );
        // Up releases BTN_TOUCH.
        h.dev.queue_pointer(PointerAction::Up, 99.0, 0.0).unwrap();
        h.deliver(RECV_BUF, 64);
        assert_eq!(h.read_event(RECV_BUF), InputEvent::new(EV_ABS, ABS_X, 99));
        assert_eq!(
            h.read_event(RECV_BUF + 8),
            InputEvent::new(EV_ABS, ABS_Y, 0)
        );
        assert_eq!(
            h.read_event(RECV_BUF + 16),
            InputEvent::new(EV_KEY, BTN_TOUCH, 0)
        );
        // Non-finite coordinates are rejected and queue nothing.
        assert!(
            h.dev
                .queue_pointer(PointerAction::Move, f32::NAN, 1.0)
                .is_err()
        );
        assert!(
            h.dev
                .queue_pointer(PointerAction::Move, 1.0, f32::INFINITY)
                .is_err()
        );
        assert_eq!(h.dev.pending_events(), 0);
    }

    #[test]
    fn gesture_plan_samples_are_encoded_in_order() {
        let mut h = Harness::new(100, 50);
        let plan = GesturePlan {
            duration_ms: 100,
            samples: vec![
                PointerSample {
                    pointer_id: 0,
                    x: 10.0,
                    y: 10.0,
                    time_ms: 0,
                    action: PointerAction::Down,
                },
                PointerSample {
                    pointer_id: 0,
                    x: 50.0,
                    y: 25.0,
                    time_ms: 50,
                    action: PointerAction::Move,
                },
                PointerSample {
                    pointer_id: 0,
                    x: 50.0,
                    y: 25.0,
                    time_ms: 100,
                    action: PointerAction::Up,
                },
            ],
            description: "tap-drag".to_string(),
        };
        assert_eq!(h.dev.queue_gesture(&plan).unwrap(), 3);
        assert_eq!(h.dev.pending_events(), 4 + 3 + 4);
        assert!(h.dev.has_pending_events());
        // Everything fits in 3 x 64-byte buffers.
        let (_, used) = h.deliver(RECV_BUF, 64);
        assert_eq!(used, 64);
        let (_, used) = h.deliver(RECV_BUF, 40);
        assert_eq!(used, 24, "three remaining events");
        assert_eq!(h.dev.pending_events(), 0);
        // A plan with a bad coordinate fails atomically at that sample.
        let bad = GesturePlan {
            duration_ms: 0,
            samples: vec![PointerSample {
                pointer_id: 0,
                x: f32::NAN,
                y: 0.0,
                time_ms: 0,
                action: PointerAction::Down,
            }],
            description: "nan".to_string(),
        };
        assert!(h.dev.queue_gesture(&bad).is_err());
        assert_eq!(h.dev.pending_events(), 0);
    }

    #[test]
    fn tiny_event_buffer_is_returned_unused() {
        let mut h = Harness::new(640, 480);
        h.dev.queue_event(EV_KEY, 30, 1);
        let (completed, used) = h.deliver(RECV_BUF, 4);
        assert_eq!(completed, 1);
        assert_eq!(used, 0, "4 bytes cannot hold one 8-byte event");
        assert_eq!(h.dev.pending_events(), 1, "event stays queued");
        let (completed, used) = h.deliver(RECV_BUF, 8);
        assert_eq!(completed, 1);
        assert_eq!(used, 8);
        assert_eq!(h.dev.pending_events(), 0);
    }

    #[test]
    fn pending_queue_is_bounded() {
        let mut h = Harness::new(640, 480);
        for _ in 0..EVENT_BUFFER_LIMIT {
            assert!(h.dev.queue_event(EV_SYN, 0, 0));
        }
        assert_eq!(h.dev.pending_events(), EVENT_BUFFER_LIMIT);
        assert!(!h.dev.queue_event(EV_SYN, 0, 0));
        assert_eq!(h.dev.dropped_events(), 1);
    }

    #[test]
    fn status_queue_tracks_led_state() {
        let mut h = Harness::new(640, 480);
        // Guest -> device status buffer at 0x30000: LED_CAPSL (1) on, LED_NUML (0) off.
        let addr = 0x30_000u64;
        let mut data = Vec::new();
        data.extend_from_slice(&InputEvent::new(EV_LED, 1, 1).to_bytes());
        data.extend_from_slice(&InputEvent::new(EV_LED, 0, 0).to_bytes());
        data.extend_from_slice(&InputEvent::new(EV_SND, 0, 1).to_bytes());
        h.mem.write_bytes(addr, &data).unwrap();
        let base = 0x2000 * (INPUT_STATUS_QUEUE as u64 + 1);
        let desc = DESC + base;
        write_descriptor(
            &h.mem,
            desc,
            &Descriptor {
                addr,
                len: data.len() as u32,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        let slot = h.avail_idx[INPUT_STATUS_QUEUE] % 8;
        h.avail_idx[INPUT_STATUS_QUEUE] += 1;
        h.mem
            .write_bytes(
                AVAIL + base + 2,
                &h.avail_idx[INPUT_STATUS_QUEUE].to_le_bytes(),
            )
            .unwrap();
        h.mem
            .write_bytes(AVAIL + base + 4 + u64::from(slot) * 2, &0u16.to_le_bytes())
            .unwrap();
        assert_eq!(h.dev.process_queue(INPUT_STATUS_QUEUE, &h.mem).unwrap(), 1);
        assert_eq!(h.dev.led_state(), 0b10, "caps lock bit set");
        assert_eq!(h.dev.status_event_count(), 3);
        let mut used_raw = [0u8; 8];
        h.mem
            .read_bytes(USED + base + 4 + u64::from(slot) * 8, &mut used_raw)
            .unwrap();
        assert_eq!(used_raw, [0u8; 8], "status buffers return zero used length");

        // Clearing caps lock.
        let data = InputEvent::new(EV_LED, 1, 0).to_bytes();
        h.mem.write_bytes(addr, &data).unwrap();
        write_descriptor(
            &h.mem,
            desc + 16,
            &Descriptor {
                addr,
                len: 8,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        let slot = h.avail_idx[INPUT_STATUS_QUEUE] % 8;
        h.avail_idx[INPUT_STATUS_QUEUE] += 1;
        h.mem
            .write_bytes(
                AVAIL + base + 2,
                &h.avail_idx[INPUT_STATUS_QUEUE].to_le_bytes(),
            )
            .unwrap();
        h.mem
            .write_bytes(AVAIL + base + 4 + u64::from(slot) * 2, &1u16.to_le_bytes())
            .unwrap();
        h.dev.process_queue(INPUT_STATUS_QUEUE, &h.mem).unwrap();
        assert_eq!(h.dev.led_state(), 0);
    }

    #[test]
    fn reset_clears_queues_and_pending_events() {
        let mut h = Harness::new(640, 480);
        h.dev.queue_tap(10, 10).unwrap();
        h.select(CFG_EV_BITS, EV_KEY as u8);
        VirtioDevice::reset(&mut h.dev);
        assert_eq!(h.dev.pending_events(), 0);
        assert_eq!(h.dev.config_bytes()[0], CFG_UNSET);
        assert!(!h.dev.queues()[0].is_ready());
        assert!(!h.dev.queues()[1].is_ready());
        assert!(h.dev.process_queue(INPUT_EVENT_QUEUE, &h.mem).is_err());
        assert!(h.dev.process_queue(INPUT_STATUS_QUEUE, &h.mem).is_err());
        assert!(h.dev.process_queue(5, &h.mem).is_err());
    }

    #[test]
    fn device_type_features_and_queue_count() {
        let dev = InputDevice::new(640, 480).unwrap();
        assert_eq!(dev.device_type(), 18);
        assert_eq!(dev.device_features(), VIRTIO_F_VERSION_1);
        assert_eq!(dev.queue_count(), 2);
        assert!(InputDevice::new(0, 480).is_err());
        assert!(InputDevice::new(640, 0).is_err());
    }

    #[test]
    fn encoded_events_round_trip() {
        let event = InputEvent::new(EV_ABS, ABS_X, 0x1234_5678);
        let bytes = event.to_bytes();
        assert_eq!(bytes, [0x03, 0x00, 0x00, 0x00, 0x78, 0x56, 0x34, 0x12]);
        assert_eq!(InputEvent::from_bytes(&bytes), Some(event));
        assert_eq!(InputEvent::from_bytes(&bytes[..4]), None);
    }
}
