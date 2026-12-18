/// Map key names and Unicode characters to X11 keysyms for RemoteDesktop::notify_keyboard_keysym.
pub fn char_to_keysym(ch: char) -> i32 {
    match ch {
        '\n' | '\r' => 0xff0d, // XK_Return
        '\t' => 0xff09,        // XK_Tab
        '\x08' => 0xff08,      // XK_BackSpace
        '\x1b' => 0xff1b,      // XK_Escape
        ' '..='~' => ch as i32,
        '\u{00a0}'..='\u{00ff}' => ch as i32,
        '€' => 0x20ac,
        c => 0x0100_0000 | (c as i32),
    }
}

pub fn key_name_to_keysym(name: &str) -> Option<i32> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let sym = match low.as_str() {
        "ctrl" | "control" | "control_l" => 0xffe3,
        "control_r" => 0xffe4,
        "shift" | "shift_l" => 0xffe1,
        "shift_r" => 0xffe2,
        "alt" | "alt_l" => 0xffe9,
        "alt_r" => 0xffea,
        "super" | "super_l" | "meta" | "win" => 0xffeb,
        "super_r" => 0xffec,
        "enter" | "return" => 0xff0d,
        "esc" | "escape" => 0xff1b,
        "backspace" => 0xff08,
        "tab" => 0xff09,
        "space" => 0x0020,
        "del" | "delete" => 0xffff,
        "ins" | "insert" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "page_up" | "pgup" => 0xff55,
        "pagedown" | "page_down" | "pgdn" => 0xff56,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "capslock" | "caps_lock" => 0xffe5,
        "print" => 0xff61,
        "plus" => 0x002b,
        "minus" => 0x002d,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        _ => {
            let mut chars = trimmed.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                return Some(char_to_keysym(c));
            }
            return None;
        }
    };
    Some(sym)
}
