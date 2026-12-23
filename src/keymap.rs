use eframe::egui::{Key, Modifiers};

/// Convert egui modifier state to the USB HID modifier bitmask.
pub fn modifiers_bits(m: &Modifiers) -> u8 {
    let mut bits = 0u8;
    if m.ctrl {
        bits |= 0x01; // Left Ctrl
    }
    if m.shift {
        bits |= 0x02; // Left Shift
    }
    if m.alt {
        bits |= 0x04; // Left Alt
    }
    if m.mac_cmd {
        bits |= 0x08; // Left GUI (Cmd/Super)
    }
    bits
}

/// Convert an egui logical key to a USB HID keyboard usage code (page 0x07).
pub fn hid_usage(key: Key) -> Option<u8> {
    use Key::*;
    Some(match key {
        // Letters
        A => 0x04,
        B => 0x05,
        C => 0x06,
        D => 0x07,
        E => 0x08,
        F => 0x09,
        G => 0x0A,
        H => 0x0B,
        I => 0x0C,
        J => 0x0D,
        K => 0x0E,
        L => 0x0F,
        M => 0x10,
        N => 0x11,
        O => 0x12,
        P => 0x13,
        Q => 0x14,
        R => 0x15,
        S => 0x16,
        T => 0x17,
        U => 0x18,
        V => 0x19,
        W => 0x1A,
        X => 0x1B,
        Y => 0x1C,
        Z => 0x1D,

        // Number row
        Num1 => 0x1E,
        Num2 => 0x1F,
        Num3 => 0x20,
        Num4 => 0x21,
        Num5 => 0x22,
        Num6 => 0x23,
        Num7 => 0x24,
        Num8 => 0x25,
        Num9 => 0x26,
        Num0 => 0x27,

        // Editing / control keys
        Enter => 0x28,
        Escape => 0x29,
        Backspace => 0x2A,
        Tab => 0x2B,
        Space => 0x2C,

        // Punctuation (same physical key as on a US keyboard; Shift comes from modifiers)
        Minus => 0x2D,
        Equals => 0x2E,
        OpenBracket => 0x2F,
        CloseBracket => 0x30,
        Backslash => 0x31,
        Semicolon => 0x33,
        Quote => 0x34,
        Backtick => 0x35,
        Comma => 0x36,
        Period => 0x37,
        Slash => 0x38,
        CapsLock => 0x39,

        // Shifted symbols map to their base physical key
        Exclamationmark => 0x1E,
        Colon => 0x33,
        Questionmark => 0x38,
        Plus => 0x2E,
        Pipe => 0x31,
        OpenCurlyBracket => 0x2F,
        CloseCurlyBracket => 0x30,

        // Function keys
        F1 => 0x3A,
        F2 => 0x3B,
        F3 => 0x3C,
        F4 => 0x3D,
        F5 => 0x3E,
        F6 => 0x3F,
        F7 => 0x40,
        F8 => 0x41,
        F9 => 0x42,
        F10 => 0x43,
        F11 => 0x44,
        F12 => 0x45,

        // Navigation and system keys
        PrintScreen => 0x46,
        ScrollLock => 0x47,
        Pause => 0x48,
        Insert => 0x49,
        Home => 0x4A,
        PageUp => 0x4B,
        Delete => 0x4C,
        End => 0x4D,
        PageDown => 0x4E,
        ArrowRight => 0x4F,
        ArrowLeft => 0x50,
        ArrowDown => 0x51,
        ArrowUp => 0x52,
        NumLock => 0x53,
        Menu => 0x65,

        _ => return None,
    })
}
