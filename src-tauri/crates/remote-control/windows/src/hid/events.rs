//! Platform-neutral input events from the capture layer to the encoder.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Back / X1
    X1,
    /// Forward / X2
    X2,
}

impl MouseButton {
    /// Bit in the mouse report's button byte (Button page usages 1..=5).
    pub const fn bit(self) -> u8 {
        match self {
            MouseButton::Left => 1 << 0,
            MouseButton::Right => 1 << 1,
            MouseButton::Middle => 1 << 2,
            MouseButton::X1 => 1 << 3,
            MouseButton::X2 => 1 << 4,
        }
    }
}

/// Windows VK, the set 1 make code and its E0 flag. The scan code picks the physical key (the
/// phone applies its own layout); 0 means unknown, and the VK decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyId {
    pub vk: u16,
    pub extended: bool,
    pub scan: u8,
}

impl KeyId {
    pub const fn new(vk: u16, extended: bool) -> Self {
        Self { vk, extended, scan: 0 }
    }

    pub const fn with_scan(vk: u16, scan: u8, extended: bool) -> Self {
        Self { vk, extended, scan }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    KeyDown(KeyId),
    KeyUp(KeyId),

    MouseButtonDown(MouseButton),
    MouseButtonUp(MouseButton),

    /// Relative device units from Raw Input, not cursor position diffs.
    MouseMove { dx: i32, dy: i32 },

    /// Vertical wheel in detents (positive = scroll up).
    Wheel(i32),
    /// Horizontal wheel / AC Pan (positive = right).
    Pan(i32),

    /// Raw wheel delta, 120 per notch; the coalescer applies the step and multiplier.
    WheelDelta(i32),
    /// Raw horizontal wheel delta (positive = right), as `WheelDelta`.
    PanDelta(i32),

    /// One-shot horizontal scroll (positive = right), played as a glide by the coalescer.
    SideScroll(i32),

    /// One-shot vertical scroll (positive = up), played as a glide by the coalescer.
    VertScroll(i32),

    /// A Consumer-page usage (media/volume). `usage == 0` means release.
    Consumer(u16),

    /// Panic release / teardown.
    ReleaseAll,
}
