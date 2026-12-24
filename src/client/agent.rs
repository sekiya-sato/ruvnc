//! 起動中のビューアーを `ruvnc mcp` から操作するための受け口 (AI 操作)。
//!
//! 利用者がオンにしている間だけ、画面の取得・入力・クリップボードの依頼に応える。
//! 通信の形式は [`crate::mcp::link`]。

use std::io::{self, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ruvnc::remote::{Client, InputSender};
use ruvnc::rfb::{ClipboardLink, Input};
use subtle::ConstantTimeEq;

use super::frames::Frame;
use crate::mcp::link::{self, Event, MAX_WAIT_MS, Registration, Reply, Request, State};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// 待ち時間の途中でも、オフにされたらこの間隔で止まる。
const WAIT_STEP: Duration = Duration::from_millis(20);
/// 渡した入力が接続先へ届くのを待つ上限。
const SEND_WAIT: Duration = Duration::from_secs(20);
/// 最後の入力からこの時間は「操作中」とする。
#[cfg(windows)]
const ACTIVE_TIME: Duration = Duration::from_secs(3);
const DISABLED: &str = "AI control is off for this connection. Ask the user to turn on the AI control button (robot icon) in the ruVNC viewer toolbar, or to set \"mcp\": true in ruvnc.json and reconnect.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 接続先のクリップボードにある (届いたか、こちらから入れた) 最後のテキスト。AI 操作がオンの間だけ残す。
pub(super) struct Inbox {
    enabled: Arc<AtomicBool>,
    latest: Mutex<(u64, Option<String>)>,
}

impl Inbox {
    pub(super) fn new(enabled: Arc<AtomicBool>) -> Self {
        Self {
            enabled,
            latest: Mutex::default(),
        }
    }

    pub(super) fn receive(&self, text: &str) {
        if self.enabled.load(Ordering::Relaxed) {
            let mut latest = lock(&self.latest);
            latest.0 += 1;
            latest.1 = Some(text.replace("\r\n", "\n"));
        }
    }
}

struct Screen {
    pixels: Option<Arc<Vec<u32>>>,
    width: u16,
    height: u16,
    sequence: u64,
    changed: Instant,
}

pub(super) struct Shared {
    enabled: Arc<AtomicBool>,
    closed: AtomicBool,
    /// 閉じるよう頼まれた。
    closing: AtomicBool,
    view_only: bool,
    input: InputSender,
    /// 共有できない通信方式では `None`。
    clipboard: Option<ClipboardLink>,
    /// クリップボード共有のオン/オフ。
    sharing: Option<Arc<AtomicBool>>,
    inbox: Arc<Inbox>,
    screen: Mutex<Screen>,
    /// 入力は 1 件ずつ送る。
    turn: Mutex<()>,
    last_input: Mutex<Option<Instant>>,
}

impl Shared {
    /// 新しい画面なら、AI 操作のために控える。オフの間は持たない。
    pub(super) fn offer(&self, frame: &Frame) {
        let mut screen = lock(&self.screen);
        if !self.enabled.load(Ordering::Relaxed) {
            screen.pixels = None;
        }
        if screen.pixels.is_some() && frame.sequence <= screen.sequence {
            return;
        }
        if frame.sequence > screen.sequence {
            screen.changed = Instant::now();
        } else if frame.sequence < screen.sequence {
            // 表示の遅延で、受信より古い画面を渡された。
            return;
        }
        (screen.width, screen.height) = (frame.width, frame.height);
        screen.sequence = frame.sequence;
        // GPU の画面は画素を持たない。
        screen.pixels = (self.enabled.load(Ordering::Relaxed) && !frame.pixels.is_empty())
            .then(|| frame.pixels.clone());
    }

    fn allowed(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && !self.closed.load(Ordering::Relaxed)
    }

    fn state(&self) -> State {
        let screen = lock(&self.screen);
        State {
            enabled: self.enabled.load(Ordering::Relaxed),
            view_only: self.view_only,
            width: screen.width,
            height: screen.height,
            sequence: screen.sequence,
            idle_ms: screen.changed.elapsed().as_millis() as u64,
        }
    }

    fn writable(&self) -> io::Result<()> {
        if self.view_only {
            return Err(io::Error::other(
                "this connection is view-only; only screenshots are available",
            ));
        }
        Ok(())
    }

    fn sharing(&self) -> io::Result<&ClipboardLink> {
        let link = self.clipboard.as_ref().ok_or_else(|| {
            io::Error::other("this connection does not support clipboard sharing; type ASCII text instead")
        })?;
        if self
            .sharing
            .as_ref()
            .is_some_and(|sharing| !sharing.load(Ordering::Relaxed))
        {
            return Err(io::Error::other(
                "clipboard sharing is off in the ruVNC viewer; ask the user to turn it on",
            ));
        }
        Ok(link)
    }

    fn send_events(&self, size: (u16, u16), events: &[Event]) -> io::Result<()> {
        self.writable()?;
        let total: u64 = events
            .iter()
            .map(Event::wait_ms)
            .sum();
        if total > MAX_WAIT_MS {
            return Err(io::Error::other("the input sequence takes too long"));
        }
        let _turn = lock(&self.turn);
        let mut held = Held::default();
        let result = events.iter().try_for_each(|event| {
            if !self.allowed() {
                return Err(io::Error::other(
                    "the user turned AI control off; the operation stopped partway",
                ));
            }
            let current = {
                let screen = lock(&self.screen);
                (screen.width, screen.height)
            };
            if current != size {
                return Err(io::Error::other(
                    "the remote screen size changed; take a new screenshot first",
                ));
            }
            *lock(&self.last_input) = Some(Instant::now());
            let input = match *event {
                Event::Wait(ms) => {
                    self.input.wait_sent(SEND_WAIT);
                    let until = Instant::now() + Duration::from_millis(u64::from(ms));
                    while self.allowed()
                        && let left = until.saturating_duration_since(Instant::now())
                        && !left.is_zero()
                    {
                        std::thread::sleep(left.min(WAIT_STEP));
                    }
                    return Ok(());
                }
                Event::Key { keysym, down } => Input::Key { keysym, down },
                Event::Pointer { x, y, buttons } => Input::Pointer {
                    x: x.min(size.0.saturating_sub(1)),
                    y: y.min(size.1.saturating_sub(1)),
                    buttons,
                },
            };
            if !self.input.supports(input) {
                return Err(io::Error::other(
                    "this connection cannot type one of the characters or keys; the operation stopped partway",
                ));
            }
            held.note(input);
            self.input.send(input)
        });
        // 途中で止まっても、キーやボタンを押したままにしない。
        for input in held.release() {
            let _ = self.input.send(input);
        }
        self.input.wait_sent(SEND_WAIT);
        result
    }

    fn handle(&self, request: Request, stream: &mut TcpStream) -> io::Result<()> {
        match request {
            Request::State => return reply(stream, &Reply::State(self.state())),
            // 閉じるだけなら、AI 操作がオフでもよい。
            Request::Close => {
                self.closing.store(true, Ordering::Relaxed);
                return reply(stream, &Reply::Done);
            }
            _ => (),
        }
        if !self.allowed() {
            return Err(io::Error::other(DISABLED));
        }
        match request {
            Request::State | Request::Close => unreachable!(),
            Request::Screen => {
                let screen = lock(&self.screen);
                let Some(pixels) = screen.pixels.clone() else {
                    drop(screen);
                    return reply(stream, &Reply::NotReady);
                };
                let header = Reply::Screen {
                    width: screen.width,
                    height: screen.height,
                    sequence: screen.sequence,
                };
                drop(screen);
                reply(stream, &header)?;
                let mut bytes = vec![0; pixels.len() * 4];
                for (out, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(pixels.iter()) {
                    *out = pixel.to_le_bytes();
                }
                stream.write_all(&bytes)
            }
            Request::Input { size, events } => {
                self.send_events(size, &events)?;
                reply(stream, &Reply::Done)
            }
            Request::ReadClipboard => {
                self.sharing()?;
                let latest = lock(&self.inbox.latest).clone();
                reply(
                    stream,
                    &Reply::Clipboard {
                        serial: latest.0,
                        text: latest.1,
                    },
                )
            }
            Request::WriteClipboard { text } => {
                self.writable()?;
                let clipboard = self.sharing()?;
                if !clipboard.can_send(&text)? {
                    return Err(io::Error::other(
                        "the server cannot receive this text: it is too long, or the server only supports Latin-1 text",
                    ));
                }
                clipboard.send(Some(text.clone()))?;
                // サーバーは同じテキストをコピーし直しても知らせないので、入れたものも覚える。
                lock(&self.inbox.latest).1 = Some(text.replace("\r\n", "\n"));
                reply(stream, &Reply::Done)
            }
        }
    }
}

/// 送ったまま離していないキーとボタン。
#[derive(Default)]
struct Held {
    keys: Vec<u32>,
    pointer: (u16, u16, u8),
}

impl Held {
    fn note(&mut self, input: Input) {
        match input {
            Input::Key { keysym, down } => {
                self.keys.retain(|&key| key != keysym);
                if down {
                    self.keys.push(keysym);
                }
            }
            Input::Pointer { x, y, buttons } => self.pointer = (x, y, buttons),
        }
    }

    fn release(self) -> impl Iterator<Item = Input> {
        let (x, y, buttons) = self.pointer;
        let pointer = (buttons != 0).then_some(Input::Pointer { x, y, buttons: 0 });
        let keys = self.keys.into_iter().rev();
        pointer.into_iter().chain(keys.map(|keysym| Input::Key {
            keysym,
            down: false,
        }))
    }
}

fn reply(stream: &mut TcpStream, reply: &Reply) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    stream.write_all(&line)
}

fn serve(shared: &Shared, secret: &str, stream: TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let given = link::read_line(&mut reader, 256)?;
    if !bool::from(given.as_slice().ct_eq(secret.as_bytes())) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let line = link::read_line(&mut reader, link::MAX_LINE)?;
    let result = serde_json::from_slice(&line)
        .map_err(io::Error::from)
        .and_then(|request| shared.handle(request, &mut writer));
    if let Err(error) = result {
        reply(
            &mut writer,
            &Reply::Error {
                message: error.to_string(),
            },
        )?;
    }
    Ok(())
}

pub(super) struct Agent {
    shared: Arc<Shared>,
    address: SocketAddr,
    path: PathBuf,
    listener: Option<JoinHandle<()>>,
}

impl Agent {
    pub(super) fn start(
        name: &str,
        client: &Client,
        view_only: bool,
        inbox: Arc<Inbox>,
        sharing: Option<Arc<AtomicBool>>,
    ) -> io::Result<Self> {
        Self::start_in(&link::directory()?, name, client, view_only, inbox, sharing)
    }

    fn start_in(
        directory: &Path,
        name: &str,
        client: &Client,
        view_only: bool,
        inbox: Arc<Inbox>,
        sharing: Option<Arc<AtomicBool>>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let registration = Registration::new(name.to_owned(), address.port())?;
        let shared = Arc::new(Shared {
            enabled: inbox.enabled.clone(),
            closed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            view_only,
            input: client.input_sender(),
            clipboard: client.clipboard_link(),
            sharing,
            inbox,
            screen: Mutex::new(Screen {
                pixels: None,
                width: client.width(),
                height: client.height(),
                sequence: 0,
                changed: Instant::now(),
            }),
            turn: Mutex::new(()),
            last_input: Mutex::new(None),
        });
        let path = registration.save(directory)?;
        let mut agent = Self {
            shared: shared.clone(),
            address,
            path,
            listener: None,
        };
        let secret: Arc<str> = registration.secret.into();
        agent.listener = Some(
            std::thread::Builder::new()
                .name("ruvnc-agent".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if shared.closed.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(stream) = stream else {
                            std::thread::sleep(WAIT_STEP);
                            continue;
                        };
                        let (shared, secret) = (shared.clone(), secret.clone());
                        let _ = std::thread::Builder::new()
                            .name("ruvnc-agent-request".into())
                            .spawn(move || {
                                if let Err(error) = serve(&shared, &secret, stream) {
                                    ruvnc::log_error!("AI control: {error}");
                                }
                            });
                    }
                })?,
        );
        Ok(agent)
    }

    pub(super) fn closing(&self) -> bool {
        self.shared.closing.load(Ordering::Relaxed)
    }

    pub(super) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    #[cfg(windows)]
    pub(super) fn enabled(&self) -> &Arc<AtomicBool> {
        &self.shared.enabled
    }

    /// 少し前まで AI が入力を送っていたか。
    #[cfg(windows)]
    pub(super) fn active(&self) -> bool {
        lock(&self.shared.last_input).is_some_and(|at| at.elapsed() < ACTIVE_TIME)
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&self.path);
        if let Some(listener) = self.listener.take() {
            // 待ち受けを起こして終わらせる。
            if TcpStream::connect_timeout(&self.address, Duration::from_secs(1)).is_ok() {
                let _ = listener.join();
            }
        }
        // 送っている途中の入力が、キーを離し終えるのを待つ。
        drop(lock(&self.shared.turn));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::link::running;

    #[test]
    fn held_input_is_released_in_reverse() {
        let mut held = Held::default();
        for (keysym, down) in [(1, true), (2, true), (3, true), (3, false)] {
            held.note(Input::Key { keysym, down });
        }
        held.note(Input::Pointer {
            x: 5,
            y: 6,
            buttons: 1,
        });
        let up = |keysym| Input::Key {
            keysym,
            down: false,
        };
        assert_eq!(
            held.release().collect::<Vec<_>>(),
            [
                Input::Pointer {
                    x: 5,
                    y: 6,
                    buttons: 0
                },
                up(2),
                up(1)
            ]
        );
    }

    fn test_client() -> Client {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let password = ruvnc::rfb::Password::new(b"testvnc").unwrap();
            let _ = ruvnc::rfb::serve_test_screen(stream, &password, || {});
        });
        let password = ruvnc::rfb::Password::new(b"testvnc").unwrap();
        let client =
            ruvnc::rfb::Client::new(TcpStream::connect(address).unwrap(), &password).unwrap();
        let mut client = Client::from(client);
        client.update(false).unwrap();
        client
    }

    #[test]
    fn viewer_answers_only_while_enabled() {
        let directory = std::env::temp_dir().join(format!("ruvnc-agent-{}", std::process::id()));
        let client = test_client();
        let enabled = Arc::new(AtomicBool::new(false));
        let inbox = Arc::new(Inbox::new(enabled.clone()));
        inbox.receive("before");
        let agent =
            Agent::start_in(&directory, "作業 PC", &client, false, inbox.clone(), None).unwrap();
        let frame = Frame::snapshot(&client, client.pixels().to_vec(), 0);
        let shared = agent.shared();
        shared.offer(&frame);

        let (viewer, state) = running(&directory).unwrap().pop().unwrap();
        assert_eq!(viewer.name, "作業 PC");
        assert_eq!((state.enabled, state.width, state.height), (false, 640, 360));
        assert!(viewer.screen().is_err_and(|e| e.to_string() == DISABLED));

        enabled.store(true, Ordering::Relaxed);
        assert!(viewer.screen().unwrap().is_none());
        shared.offer(&frame);
        assert!(viewer.screen().unwrap().unwrap().pixels == client.pixels());
        // 表示側から古い画面を渡されても戻らない。
        shared.offer(&Frame::snapshot(&client, vec![1; 640 * 360], 5));
        shared.offer(&frame);
        assert_eq!(viewer.screen().unwrap().unwrap().sequence, 5);

        let click = |size| Request::Input {
            size,
            events: vec![
                Event::Pointer {
                    x: 1,
                    y: 1,
                    buttons: 1,
                },
                Event::Wait(1),
            ],
        };
        assert!(matches!(
            viewer.request(&click((640, 360))).unwrap(),
            Reply::Done
        ));
        assert!(viewer.request(&click((800, 600))).is_err());
        let long = Request::Input {
            size: (640, 360),
            events: vec![Event::Wait(20_000), Event::Wait(20_000)],
        };
        assert!(viewer.request(&long).is_err());

        inbox.receive("a\r\nb");
        let Reply::Clipboard { serial, text } = viewer.request(&Request::ReadClipboard).unwrap()
        else {
            panic!("expected clipboard text");
        };
        // オフの間に届いたテキストは残さない。
        assert_eq!((serial, text.as_deref()), (1, Some("a\nb")));

        // 貼り付けたテキストも、接続先のクリップボードの内容として返す。
        let write = Request::WriteClipboard { text: "c".into() };
        assert!(matches!(viewer.request(&write).unwrap(), Reply::Done));
        let Reply::Clipboard { serial, text } = viewer.request(&Request::ReadClipboard).unwrap()
        else {
            panic!("expected clipboard text");
        };
        assert_eq!((serial, text.as_deref()), (1, Some("c")));

        let mut stranger = viewer.clone();
        stranger.secret = "0".repeat(64);
        assert!(stranger.state().is_err());

        drop(agent);
        assert!(running(&directory).unwrap().is_empty());
        assert!(viewer.state().is_err());
        std::fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn view_only_refuses_input() {
        let directory = std::env::temp_dir().join(format!("ruvnc-agent-v{}", std::process::id()));
        let client = test_client();
        let inbox = Arc::new(Inbox::new(Arc::new(AtomicBool::new(true))));
        let agent = Agent::start_in(&directory, "v", &client, true, inbox, None).unwrap();
        let (viewer, _) = running(&directory).unwrap().pop().unwrap();
        for request in [
            Request::Input {
                size: (640, 360),
                events: vec![],
            },
            Request::WriteClipboard { text: "a".into() },
        ] {
            let error = viewer.request(&request).unwrap_err();
            assert!(error.to_string().contains("view-only"), "{error}");
        }
        drop(agent);
        std::fs::remove_dir(&directory).unwrap();
    }
}
