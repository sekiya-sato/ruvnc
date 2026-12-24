//! キーの名前と文字を X11 の keysym にする。

use super::link::Event;

/// キーを押してから離すまでと、次のキーまでの時間。
const HOLD_MS: u32 = 8;

const NAMED: &[(&str, u32)] = &[
    ("ctrl", 0xffe3),
    ("control", 0xffe3),
    ("shift", 0xffe1),
    ("alt", 0xffe9),
    ("win", 0xffeb),
    ("windows", 0xffeb),
    ("super", 0xffeb),
    ("cmd", 0xffeb),
    ("meta", 0xffeb),
    ("enter", 0xff0d),
    ("return", 0xff0d),
    ("tab", 0xff09),
    ("esc", 0xff1b),
    ("escape", 0xff1b),
    ("backspace", 0xff08),
    ("delete", 0xffff),
    ("del", 0xffff),
    ("insert", 0xff63),
    ("home", 0xff50),
    ("end", 0xff57),
    ("pageup", 0xff55),
    ("pagedown", 0xff56),
    ("left", 0xff51),
    ("up", 0xff52),
    ("right", 0xff53),
    ("down", 0xff54),
    ("space", 0x20),
    ("plus", 0x2b),
    ("minus", 0x2d),
    ("printscreen", 0xff61),
    ("pause", 0xff13),
    ("capslock", 0xffe5),
    ("numlock", 0xff7f),
    ("menu", 0xff67),
    ("apps", 0xff67),
    // 日本語キーボードの IME キー。
    ("hankaku", 0xff28),
    ("zenkaku", 0xff28),
    ("henkan", 0xff23),
    ("muhenkan", 0xff22),
    ("eisu", 0xff30),
    ("kana", 0xff25),
];

const SHIFT: u32 = 0xffe1;

/// 1 文字の keysym。補助文字 (絵文字など) は UltraVNC も ruVNC も受け取れないので `None`。
fn character(c: char) -> Option<u32> {
    match u32::from(c) {
        0x0a | 0x0d => Some(0xff0d),
        0x09 => Some(0xff09),
        code @ (0x20..=0x7e | 0xa0..=0xff) => Some(code),
        code @ 0x100..=0xffff => Some(0x0100_0000 | code),
        _ => None,
    }
}

fn key(name: &str) -> Result<u32, String> {
    let lower = name.to_lowercase();
    if let Some((_, keysym)) = NAMED.iter().find(|(known, _)| *known == lower) {
        return Ok(*keysym);
    }
    if let Some(number) = lower.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&number)
    {
        return Ok(0xffbe + number - 1);
    }
    let mut chars = lower.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && !c.is_control()
        && let Some(keysym) = character(c)
    {
        return Ok(keysym);
    }
    Err(format!(
        "unknown key \"{name}\"; use names such as ctrl, shift, alt, win, enter, tab, esc, f5, left, pagedown, or a single character"
    ))
}

/// `ctrl+shift+s` の形の同時押し。
pub fn chord(text: &str) -> Result<Vec<u32>, String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // 先頭の文字は `+` そのものでもよい (`ctrl++`)。
        let end = rest
            .char_indices()
            .skip(1)
            .find(|(_, c)| *c == '+')
            .map_or(rest.len(), |(index, _)| index);
        keys.push(key(&rest[..end])?);
        rest = rest[end..].strip_prefix('+').unwrap_or("");
    }
    if keys.is_empty() {
        return Err("no key given".into());
    }
    // サーバーは文字の keysym を大文字小文字込みで受け取る。Shift だけとの組は大文字で送る。
    if let [SHIFT, letter @ 0x61..=0x7a] = keys.as_mut_slice() {
        *letter -= 0x20;
    }
    Ok(keys)
}

/// 空白で区切った同時押しを順に送る。
pub fn press(text: &str, repeat: u32) -> Result<Vec<Event>, String> {
    let chords = text
        .split_whitespace()
        .map(chord)
        .collect::<Result<Vec<_>, _>>()?;
    if chords.is_empty() {
        return Err("no key given".into());
    }
    let mut events = Vec::new();
    for _ in 0..repeat {
        for keys in &chords {
            hold(&mut events, keys, true);
            events.push(Event::Wait(HOLD_MS));
            hold(&mut events, keys, false);
            events.push(Event::Wait(HOLD_MS));
        }
    }
    Ok(events)
}

/// 同時押しの押下 (並び順) または解放 (逆順)。
pub fn hold(events: &mut Vec<Event>, keys: &[u32], down: bool) {
    let event = |&keysym: &u32| Event::Key { keysym, down };
    if down {
        events.extend(keys.iter().map(event));
    } else {
        events.extend(keys.iter().rev().map(event));
    }
}

pub fn type_text(text: &str) -> Result<Vec<Event>, String> {
    let mut events = Vec::new();
    for c in text.replace("\r\n", "\n").chars() {
        let keysym = character(c).ok_or_else(|| {
            format!("{c:?} cannot be typed as a key; use paste_text for this text")
        })?;
        for down in [true, false] {
            events.push(Event::Key { keysym, down });
        }
        events.push(Event::Wait(1));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_accept_names_characters_and_plus() {
        assert_eq!(chord("Ctrl+Shift+S").unwrap(), [0xffe3, 0xffe1, 0x73]);
        assert_eq!(chord("ctrl++").unwrap(), [0xffe3, 0x2b]);
        assert_eq!(chord("+").unwrap(), [0x2b]);
        assert_eq!(chord("shift+a").unwrap(), [0xffe1, 0x41]);
        assert_eq!(chord("alt+F4").unwrap(), [0xffe9, 0xffc1]);
        assert!(chord("ctrl+nope").is_err());
        assert!(chord("f25").is_err());
        assert!(chord("").is_err());
    }

    #[test]
    fn keys_are_released_in_reverse_and_repeated() {
        let events = press("ctrl+k a", 2).unwrap();
        let keys: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Key { keysym, down } => Some((*keysym, *down)),
                _ => None,
            })
            .collect();
        let once = [
            (0xffe3, true),
            (0x6b, true),
            (0x6b, false),
            (0xffe3, false),
            (0x61, true),
            (0x61, false),
        ];
        assert_eq!(keys, [once, once].concat());
    }

    #[test]
    fn text_uses_unicode_keysyms() {
        let events = type_text("Aあ\r\n").unwrap();
        let down: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Key { keysym, down: true } => Some(*keysym),
                _ => None,
            })
            .collect();
        assert_eq!(down, [0x41, 0x0100_3042, 0xff0d]);
        assert!(type_text("😀").is_err());
    }
}
