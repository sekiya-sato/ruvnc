use std::io;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;

use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use ruvnc::remote::{Client, InputSender};
use ruvnc::rfb::Input;

use super::agent::{Agent, Inbox};
use super::frames::{Frame, FrameStream};

pub(super) fn window(
    mut client: Client,
    connection: &str,
    title: &str,
    view_only: bool,
    mcp: bool,
    stats: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut frame = Frame::snapshot(&client, client.pixels().to_vec(), 0);
    let scale = (960.0 / f64::from(frame.width))
        .min(640.0 / f64::from(frame.height))
        .min(1.0);
    let mut window = Window::new(
        title,
        (f64::from(frame.width) * scale).round().max(1.0) as usize,
        (f64::from(frame.height) * scale).round().max(1.0) as usize,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )?;
    window.set_target_fps(60);
    let remote = client.input_sender();
    let mut controls = Controls::default();
    // メニューがないので、AI 操作は設定か --mcp で許可したときだけ受け付ける。
    let agent = if mcp {
        let inbox = Arc::new(Inbox::new(Arc::new(AtomicBool::new(true))));
        let received = inbox.clone();
        client.on_clipboard(move |text| received.receive(&text));
        let agent = Agent::start(connection, &client, view_only, inbox, None)?;
        agent.shared().offer(&frame);
        Some(agent)
    } else {
        None
    };
    let frames = FrameStream::start(client, agent.as_ref().map(Agent::shared))?;
    let mut sample = Instant::now();
    let mut last_sequence = 0;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        while window.is_open() && !agent.as_ref().is_some_and(Agent::closing) {
            if let Some(next) = frames.next() {
                frame = next?;
            }
            window.update_with_buffer(&frame.pixels, frame.width.into(), frame.height.into())?;
            if !view_only {
                controls.update(&mut window, &remote, (frame.width, frame.height))?;
            }
            if stats && sample.elapsed().as_secs_f64() >= 2.0 {
                let fps = (frame.sequence - last_sequence) as f64 / sample.elapsed().as_secs_f64();
                ruvnc::log_info!(
                    "RFB {fps:.1} updates/s; Raw/CopyRect/ZRLE/Tight/Cursor/Size totals: {:?}",
                    frame.encodings
                );
                sample = Instant::now();
                last_sequence = frame.sequence;
            }
        }
        Ok(())
    })();
    let _ = controls.release(&remote);
    result
}

#[derive(Default)]
struct Controls {
    keys: Vec<Key>,
    pointer: (u16, u16),
    buttons: u8,
}

impl Controls {
    fn update(
        &mut self,
        window: &mut Window,
        remote: &InputSender,
        size: (u16, u16),
    ) -> io::Result<()> {
        if !window.is_active() {
            return self.release(remote);
        }

        let mut keys = window.get_keys();
        keys.sort_by_key(|key| !modifier(*key));
        for &key in self.keys.iter().rev().filter(|key| !keys.contains(key)) {
            send_key(remote, key, false)?;
        }
        for &key in keys.iter().filter(|key| !self.keys.contains(key)) {
            send_key(remote, key, true)?;
        }
        self.keys = keys;

        self.pointer.0 = self.pointer.0.min(size.0 - 1);
        self.pointer.1 = self.pointer.1.min(size.1 - 1);
        let position = window
            .get_unscaled_mouse_pos(MouseMode::Discard)
            .and_then(|point| framebuffer_position(point, window.get_size(), size));
        let pressed = u8::from(window.get_mouse_down(MouseButton::Left))
            | (u8::from(window.get_mouse_down(MouseButton::Middle)) << 1)
            | (u8::from(window.get_mouse_down(MouseButton::Right)) << 2);
        if let Some(position) = position {
            self.send_pointer(remote, position, pressed)?;
            if let Some((horizontal, vertical)) = window.get_scroll_wheel() {
                for (delta, negative, positive) in [(vertical, 16, 8), (horizontal, 32, 64)] {
                    if delta != 0.0 {
                        let wheel = if delta < 0.0 { negative } else { positive };
                        self.send_pointer(remote, position, pressed | wheel)?;
                        self.send_pointer(remote, position, pressed)?;
                    }
                }
            }
        } else {
            // Release drags outside the image without starting clicks in the margins.
            self.send_pointer(remote, self.pointer, self.buttons & pressed)?;
        }
        Ok(())
    }

    fn send_pointer(
        &mut self,
        remote: &InputSender,
        position: (u16, u16),
        buttons: u8,
    ) -> io::Result<()> {
        if position != self.pointer || buttons != self.buttons {
            let (x, y) = position;
            remote.send(Input::Pointer { x, y, buttons })?;
            self.pointer = position;
            self.buttons = buttons;
        }
        Ok(())
    }

    fn release(&mut self, remote: &InputSender) -> io::Result<()> {
        for key in self.keys.drain(..).rev() {
            send_key(remote, key, false)?;
        }
        self.send_pointer(remote, self.pointer, 0)
    }
}

fn framebuffer_position(
    (x, y): (f32, f32),
    (window_width, window_height): (usize, usize),
    (width, height): (u16, u16),
) -> Option<(u16, u16)> {
    let (width, height) = (f32::from(width), f32::from(height));
    let (window_width, window_height) = (window_width as f32, window_height as f32);
    let scale = (window_width / width).min(window_height / height);
    let x = (x - (window_width - width * scale) / 2.0) / scale;
    let y = (y - (window_height - height * scale) / 2.0) / scale;
    ((0.0..width).contains(&x) && (0.0..height).contains(&y)).then_some((x as u16, y as u16))
}

fn modifier(key: Key) -> bool {
    matches!(
        key,
        Key::LeftShift
            | Key::RightShift
            | Key::LeftCtrl
            | Key::RightCtrl
            | Key::LeftAlt
            | Key::RightAlt
            | Key::LeftSuper
            | Key::RightSuper
    )
}

fn send_key(remote: &InputSender, key: Key, down: bool) -> io::Result<()> {
    use Key::*;
    // minifb reports physical keys. Use unshifted X11 keysyms and send modifiers separately.
    let keysym = match key {
        key if (Key0..=Key9).contains(&key) => u32::from(b'0') + key as u32 - Key0 as u32,
        key if (A..=Z).contains(&key) => u32::from(b'a') + key as u32 - A as u32,
        key if (F1..=F15).contains(&key) => 0xffbe + key as u32 - F1 as u32,
        key if (NumPad0..=NumPad9).contains(&key) => 0xffb0 + key as u32 - NumPad0 as u32,
        Apostrophe => 0x27,
        Backquote => 0x60,
        Backslash => 0x5c,
        Comma => 0x2c,
        Equal => 0x3d,
        LeftBracket => 0x5b,
        Minus => 0x2d,
        Period => 0x2e,
        RightBracket => 0x5d,
        Semicolon => 0x3b,
        Slash => 0x2f,
        Space => 0x20,
        Backspace => 0xff08,
        Tab => 0xff09,
        Enter => 0xff0d,
        Pause => 0xff13,
        ScrollLock => 0xff14,
        Escape => 0xff1b,
        Home => 0xff50,
        Left => 0xff51,
        Up => 0xff52,
        Right => 0xff53,
        Down => 0xff54,
        PageUp => 0xff55,
        PageDown => 0xff56,
        End => 0xff57,
        Insert => 0xff63,
        Menu => 0xff67,
        NumLock => 0xff7f,
        NumPadEnter => 0xff8d,
        NumPadAsterisk => 0xffaa,
        NumPadPlus => 0xffab,
        NumPadMinus => 0xffad,
        NumPadDot => 0xffae,
        NumPadSlash => 0xffaf,
        LeftShift => 0xffe1,
        RightShift => 0xffe2,
        LeftCtrl => 0xffe3,
        RightCtrl => 0xffe4,
        CapsLock => 0xffe5,
        LeftAlt => 0xffe9,
        RightAlt => 0xffea,
        LeftSuper => 0xffeb,
        RightSuper => 0xffec,
        Delete => 0xffff,
        _ => return Ok(()),
    };
    remote.send(Input::Key { keysym, down })
}

#[cfg(test)]
mod tests {
    use super::framebuffer_position;

    #[test]
    fn pointer_uses_the_scaled_image_and_ignores_letterbox_margins() {
        let map = |point| framebuffer_position(point, (800, 600), (1600, 900));
        assert_eq!(map((400.0, 300.0)), Some((800, 450)));
        assert_eq!(map((0.0, 75.0)), Some((0, 0)));
        assert_eq!(map((400.0, 74.0)), None);
        assert_eq!(map((400.0, 525.0)), None);
    }
}
