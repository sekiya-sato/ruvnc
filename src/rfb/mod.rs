mod client;
mod server;
mod shared;
pub use shared::{MAX_CONNECTIONS, SharedDesktop};

pub use client::{
    Client, ClientOptions, ClipboardLink, CursorShape, Encoding, MAX_CURSOR_SIDE, Traffic,
};
#[cfg(windows)]
pub use client::VideoAccessUnit;
pub use ruvnc_rfb_core::clipboard::{ClipboardAccess, LocalClipboard, MAX_CLIPBOARD};
pub use ruvnc_rfb_core::desktops::{MAX_DESKTOPS, VirtualDesktops};
pub use ruvnc_rfb_core::Password;
pub(crate) use server::serve_initialized;
pub use server::{Damage, Desktop, MoveRect, serve, serve_test_screen, test_desktop};

use ruvnc_rfb_core::{
    MAX_RECTANGLES, clipboard, desktops, PixelFormat, Version, auth, codec, invalid, read_array, read_text, read_u32,
};
pub use ruvnc_rfb_core::{Rect, framebuffer_area};
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input {
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
}

#[derive(Clone)]
pub struct InputSender(
    Arc<Mutex<client::CountingSocket>>,
    /// 読み取り側がまだ数えていない、`request_full_update` の要求の数。
    Arc<std::sync::atomic::AtomicU8>,
);

impl InputSender {
    pub fn send(&self, event: Input) -> io::Result<()> {
        match event {
            Input::Key { keysym, down } => {
                let mut message = [4, u8::from(down), 0, 0, 0, 0, 0, 0];
                message[4..].copy_from_slice(&keysym.to_be_bytes());
                self.write(&message)
            }
            Input::Pointer { x, y, buttons } => {
                let [xh, xl] = x.to_be_bytes();
                let [yh, yl] = y.to_be_bytes();
                self.write(&[5, buttons, xh, xl, yh, yl])
            }
        }
    }

    /// 画面全体を差分ではなく送るようサーバーへ求める (非差分の FramebufferUpdateRequest)。
    /// サーバーは未処理の要求とまとめて応えるため、画面更新の読み取り側と並行して送ってよい。
    pub fn request_full_update(&self, width: u16, height: u16) -> io::Result<()> {
        let [wh, wl] = width.to_be_bytes();
        let [hh, hl] = height.to_be_bytes();
        self.1.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.write(&[3, 0, 0, 0, 0, 0, wh, wl, hh, hl])
    }

    fn write(&self, message: &[u8]) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("RFB writer unavailable"))?
            .write_all(message)
    }
}

/// Idle time before TCP keepalive probes start, and the time between probes (UltraVNC uses
/// the same values). Without them a half-open connection, such as after a Wi-Fi drop, holds a
/// connection slot and the input control as long as the screen stays still.
const KEEPALIVE_TIME: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// Detects dead peers on an idle connection with TCP keepalive.
pub(crate) fn enable_keepalive<S>(socket: &S) -> io::Result<()>
where
    for<'s> socket2::SockRef<'s>: From<&'s S>,
{
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_TIME)
        .with_interval(KEEPALIVE_INTERVAL);
    socket2::SockRef::from(socket).set_tcp_keepalive(&keepalive)
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    enable_keepalive(stream)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

#[cfg(test)]
mod tests;
