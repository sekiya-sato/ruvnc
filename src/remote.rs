//! ビューアーから見た接続先。通信方式 (RFB と Brynhildr) の違いをここで吸収する。

use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use crate::brynhildr;
#[cfg(windows)]
use crate::rfb::VideoAccessUnit;
use crate::rfb::{self, CursorShape, Input, Traffic, VirtualDesktops};

pub enum Client {
    Rfb(Box<rfb::Client>),
    Brynhildr(Box<brynhildr::Client>),
}

impl From<rfb::Client> for Client {
    fn from(client: rfb::Client) -> Self {
        Self::Rfb(Box::new(client))
    }
}

impl From<brynhildr::Client> for Client {
    fn from(client: brynhildr::Client) -> Self {
        Self::Brynhildr(Box::new(client))
    }
}

impl Client {
    pub fn width(&self) -> u16 {
        match self {
            Self::Rfb(client) => client.width,
            Self::Brynhildr(client) => client.size().0,
        }
    }

    pub fn height(&self) -> u16 {
        match self {
            Self::Rfb(client) => client.height,
            Self::Brynhildr(client) => client.size().1,
        }
    }

    pub fn pixels(&self) -> &[u32] {
        match self {
            Self::Rfb(client) => client.pixels(),
            Self::Brynhildr(client) => client.pixels(),
        }
    }

    /// 次の画面を受け取る。`incremental` なら画面が変わるまで待つ。
    pub fn update(&mut self, incremental: bool) -> io::Result<()> {
        match self {
            Self::Rfb(client) => client.update(incremental).map(drop),
            Self::Brynhildr(client) => client.update(incremental),
        }
    }

    pub fn input_sender(&self) -> InputSender {
        match self {
            Self::Rfb(client) => InputSender::Rfb(client.input_sender()),
            Self::Brynhildr(client) => InputSender::Brynhildr(client.input_sender()),
        }
    }

    /// 受信を待っているスレッドを、別のスレッドから終わらせるためのもの。
    pub fn closer(&self) -> io::Result<Closer> {
        Ok(Closer(match self {
            Self::Rfb(client) => vec![client.socket().try_clone()?],
            Self::Brynhildr(client) => client.sockets()?,
        }))
    }

    pub fn traffic(&self) -> Traffic {
        match self {
            Self::Rfb(client) => client.traffic(),
            Self::Brynhildr(client) => client.traffic(),
        }
    }

    pub fn encoding_counts(&self) -> [u64; 6] {
        match self {
            Self::Rfb(client) => client.encoding_counts(),
            Self::Brynhildr(_) => [0; 6],
        }
    }

    pub fn image_encoding(&self) -> &'static str {
        match self {
            Self::Rfb(client) => client.image_encoding(),
            Self::Brynhildr(_) => "Motion JPEG",
        }
    }

    pub fn link_kbps(&self) -> Option<f64> {
        match self {
            Self::Rfb(client) => client.link_kbps(),
            Self::Brynhildr(_) => None,
        }
    }

    pub fn paced_rate(&self) -> Option<f64> {
        match self {
            Self::Rfb(client) => client.paced_rate(),
            Self::Brynhildr(_) => None,
        }
    }

    pub fn quality(&self) -> Option<u8> {
        match self {
            Self::Rfb(client) => client.quality(),
            Self::Brynhildr(client) => Some(client.quality()),
        }
    }

    pub fn server_build_time(&self) -> Option<&str> {
        match self {
            Self::Rfb(client) => client.server_build_time(),
            Self::Brynhildr(_) => None,
        }
    }

    pub fn virtual_desktops(&self) -> Option<Arc<VirtualDesktops>> {
        match self {
            Self::Rfb(client) => client.virtual_desktops(),
            Self::Brynhildr(_) => None,
        }
    }

    pub fn cursor(&self) -> Option<Arc<CursorShape>> {
        match self {
            Self::Rfb(client) => client.cursor(),
            Self::Brynhildr(_) => None,
        }
    }

    /// クリップボードの送り先。共有できない通信方式では `None`。
    pub fn clipboard_link(&self) -> Option<rfb::ClipboardLink> {
        match self {
            Self::Rfb(client) => Some(client.clipboard_link()),
            Self::Brynhildr(_) => None,
        }
    }

    pub fn on_clipboard(&mut self, sink: impl FnMut(String) + Send + 'static) {
        if let Self::Rfb(client) = self {
            client.on_clipboard(sink);
        }
    }

    #[cfg(windows)]
    pub fn gpu_requested(&self) -> bool {
        matches!(self, Self::Rfb(client) if client.gpu_requested())
    }

    #[cfg(windows)]
    pub fn enable_gpu(&mut self) -> io::Result<()> {
        match self {
            Self::Rfb(client) => client.enable_gpu(),
            Self::Brynhildr(_) => Ok(()),
        }
    }

    #[cfg(windows)]
    pub fn disable_gpu(&mut self) -> io::Result<()> {
        match self {
            Self::Rfb(client) => client.disable_gpu(),
            Self::Brynhildr(_) => Ok(()),
        }
    }

    #[cfg(windows)]
    pub fn take_video(&mut self) -> Option<VideoAccessUnit> {
        match self {
            Self::Rfb(client) => client.take_video(),
            Self::Brynhildr(_) => None,
        }
    }
}

pub struct Closer(Vec<TcpStream>);

impl Closer {
    pub fn close(&self) {
        for socket in &self.0 {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Clone)]
pub enum InputSender {
    Rfb(rfb::InputSender),
    Brynhildr(brynhildr::InputSender),
}

impl InputSender {
    pub fn send(&self, event: Input) -> io::Result<()> {
        match self {
            Self::Rfb(sender) => sender.send(event),
            Self::Brynhildr(sender) => sender.send(event),
        }
    }

    /// 接続先へ送れる入力か。送れないキーは `send` で捨てられる。
    pub fn supports(&self, event: Input) -> bool {
        match self {
            Self::Rfb(_) => true,
            Self::Brynhildr(sender) => sender.supports(event),
        }
    }

    /// 渡した入力が接続先へ届くのを、長くても `timeout` だけ待つ。
    pub fn wait_sent(&self, timeout: Duration) {
        if let Self::Brynhildr(sender) = self {
            sender.wait_sent(timeout);
        }
    }

    /// 画面全体を送り直すよう求める。Brynhildr は常に画面全体を送るので何もしない。
    pub fn request_full_update(&self, width: u16, height: u16) -> io::Result<()> {
        match self {
            Self::Rfb(sender) => sender.request_full_update(width, height),
            Self::Brynhildr(_) => Ok(()),
        }
    }
}
