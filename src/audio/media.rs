use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, watch};
use windows::{
    Foundation::TypedEventHandler,
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSessionManager as SessionManager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
        },
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
        SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs,
    },
    Win32::{
        Foundation::HWND,
        System::WinRT::{
            ISystemMediaTransportControlsInterop, RO_INIT_SINGLETHREADED, RoGetActivationFactory,
            RoInitialize, RoUninitialize,
        },
    },
    core::{HSTRING, RuntimeName},
};

// Audio v2 prefixes each packet with playback status and enabled-command bits.
pub(super) type State = [u8; 2];
pub(super) const CLOSED: State = [0, 0];
const CHANGING: u8 = 1;
const STOPPED: u8 = 2;
const PLAYING: u8 = 3;
const PAUSED: u8 = 4;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Command {
    Play = 0,
    Pause = 1,
    Stop = 2,
    Next = 3,
    Previous = 4,
}

impl Command {
    pub(super) fn from_wire(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Play),
            1 => Some(Self::Pause),
            2 => Some(Self::Stop),
            3 => Some(Self::Next),
            4 => Some(Self::Previous),
            _ => None,
        }
    }

    fn enabled(self, state: State) -> bool {
        state[0] != CLOSED[0] && state[1] & (1 << self as u8) != 0
    }
}

/// Polls the current Windows media session and applies remote commands.
///
/// The session manager is per user: a SYSTEM worker (`--uac`, the service default) sees no
/// sessions, so `as_user` delegates the polling to `ruvnc media-worker` running as the
/// signed-in user. Audio capture stays in this process either way.
pub(super) fn server(
    stop: Arc<AtomicBool>,
    as_user: bool,
) -> io::Result<(SyncSender<Command>, watch::Receiver<State>)> {
    let (commands, pending) = sync_channel::<Command>(8);
    let (state, published) = watch::channel(CLOSED);
    std::thread::Builder::new()
        .name("ruvnc-media-control".into())
        .spawn(move || {
            let result = if as_user {
                relay(&stop, &pending, &state)
            } else {
                control(&stop, &pending, |current| {
                    state.send_replace(current);
                    Ok(())
                })
            };
            if let Err(error) = result {
                crate::log_error!("Remote media controls: {error}");
            }
        })?;
    Ok((commands, published))
}

/// Runs the media session loop until the command sender is dropped or `publish` fails.
/// `publish` receives the first state and then only changes.
fn control(
    stop: &AtomicBool,
    pending: &Receiver<Command>,
    mut publish: impl FnMut(State) -> io::Result<()>,
) -> io::Result<()> {
    let _com = super::windows::Com::start()?;
    let manager = SessionManager::RequestAsync()?.join()?;
    let period = Duration::from_millis(250);
    let mut next_poll = Instant::now();
    let mut current = CLOSED;
    let mut last = None;
    loop {
        let now = Instant::now();
        if now >= next_poll {
            current = playback_state(&manager).unwrap_or(CLOSED);
            if last != Some(current) {
                publish(current)?;
                last = Some(current);
            }
            next_poll = now + period;
        }
        match pending.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(command) if !stop.load(Ordering::Acquire) && command.enabled(current) => {
                if let Err(error) = apply(&manager, command) {
                    crate::log_error!("Remote media command: {error}");
                }
                next_poll = Instant::now();
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

const WORKER_START: Duration = Duration::from_secs(10);
const WORKER_RETRY: Duration = Duration::from_secs(5);
const WORKER_POLL: Duration = Duration::from_millis(250);

/// SYSTEM side of the media worker: (re)starts it while the audio channel is open.
/// Without a signed-in user (logon screen) the state stays closed and audio is unaffected.
fn relay(
    stop: &AtomicBool,
    pending: &Receiver<Command>,
    state: &watch::Sender<State>,
) -> io::Result<()> {
    let mut reported = false;
    loop {
        match start_worker() {
            Ok((process, socket)) => {
                reported = false;
                let outcome = forward(stop, pending, state, &socket);
                state.send_replace(CLOSED);
                drop(process);
                match outcome {
                    Ok(true) => return Ok(()),
                    Ok(false) => (),
                    Err(error) => crate::log_error!("Remote media worker: {error}"),
                }
            }
            Err(error) if !reported => {
                crate::log_error!("Remote media worker: {error}");
                reported = true;
            }
            Err(_) => (),
        }
        // No worker can apply commands now; drop them until the next attempt.
        let retry = Instant::now() + WORKER_RETRY;
        loop {
            match pending.recv_timeout(retry.saturating_duration_since(Instant::now())) {
                Ok(_) => (),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }
}

fn start_worker() -> io::Result<(crate::uac::UserProcess, TcpStream)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(io::Error::other)?;
    let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    let process = crate::uac::launch_as_session_user(&format!("media-worker {port} {hex}"))?;
    let deadline = Instant::now() + WORKER_START;
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                if let Some(socket) = authenticate(socket, &secret) {
                    return Ok((process, socket));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "media worker did not start",
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Accepts only the worker that presents the secret given on its command line.
fn authenticate(mut socket: TcpStream, secret: &[u8; 32]) -> Option<TcpStream> {
    use subtle::ConstantTimeEq;
    // Accepted sockets inherit the listener's non-blocking mode on Windows.
    socket.set_nonblocking(false).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut received = [0u8; 32];
    socket.read_exact(&mut received).ok()?;
    if !bool::from(received.ct_eq(secret)) {
        return None;
    }
    socket.set_nodelay(true).ok()?;
    socket.set_read_timeout(Some(WORKER_POLL)).ok()?;
    Some(socket)
}

/// Forwards commands to the worker and its states back. Returns `Ok(true)` when the audio
/// channel closed and `Ok(false)` when the worker ended.
fn forward(
    stop: &AtomicBool,
    pending: &Receiver<Command>,
    state: &watch::Sender<State>,
    socket: &TcpStream,
) -> io::Result<bool> {
    let done = AtomicBool::new(false);
    let reader = socket.try_clone()?;
    std::thread::scope(|scope| {
        let states = scope.spawn(|| read_states(reader, &done, state));
        let outcome = loop {
            if states.is_finished() {
                break Ok(false);
            }
            match pending.recv_timeout(WORKER_POLL) {
                Ok(command) if !stop.load(Ordering::Acquire) => {
                    let mut writer = socket;
                    if let Err(error) = writer.write_all(&[command as u8]) {
                        break Err(error);
                    }
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => (),
                Err(RecvTimeoutError::Disconnected) => break Ok(true),
            }
        };
        done.store(true, Ordering::Release);
        let _ = socket.shutdown(Shutdown::Both);
        let read = states
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("media state reader panicked")));
        match (outcome, read) {
            (Ok(false), Err(error)) if error.kind() != io::ErrorKind::UnexpectedEof => Err(error),
            (outcome, _) => outcome,
        }
    })
}

/// Reads 2-byte state frames; the short read timeout lets `done` end the loop.
fn read_states(
    mut reader: impl Read,
    done: &AtomicBool,
    state: &watch::Sender<State>,
) -> io::Result<()> {
    let mut frame = [0u8; 2];
    let mut filled = 0;
    while !done.load(Ordering::Acquire) {
        match reader.read(&mut frame[filled..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => filled += read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
        if filled == frame.len() {
            filled = 0;
            let received =
                valid_state(frame).ok_or_else(|| io::Error::other("invalid media worker state"))?;
            state.send_replace(received);
        }
    }
    Ok(())
}

fn valid_state(state: State) -> Option<State> {
    (state[0] <= PAUSED && state[1] < 1 << 5).then_some(state)
}

/// `ruvnc media-worker PORT SECRET`: polls the signed-in user's media session for the
/// SYSTEM worker and applies its commands.
pub fn run_user_worker(port: u16, secret: &str) -> io::Result<()> {
    let secret: Vec<u8> = (0..secret.len())
        .step_by(2)
        .map(|i| {
            secret
                .get(i..i + 2)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        })
        .collect::<Option<_>>()
        .filter(|bytes: &Vec<u8>| bytes.len() == 32)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid media worker secret")
        })?;
    let mut socket = TcpStream::connect(("127.0.0.1", port))?;
    socket.set_nodelay(true)?;
    socket.write_all(&secret)?;
    let (commands, pending) = sync_channel::<Command>(8);
    let mut reader = socket.try_clone()?;
    std::thread::spawn(move || {
        // Dropping the sender ends `control` once the SYSTEM worker disconnects.
        let mut byte = [0u8];
        while reader.read_exact(&mut byte).is_ok() {
            if let Some(command) = Command::from_wire(byte[0])
                && let Err(TrySendError::Disconnected(_)) = commands.try_send(command)
            {
                break;
            }
        }
    });
    control(&AtomicBool::new(false), &pending, |state| {
        socket.write_all(&state)
    })
}

fn playback_state(manager: &SessionManager) -> windows::core::Result<State> {
    let playback = manager.GetCurrentSession()?.GetPlaybackInfo()?;
    let status = match playback.PlaybackStatus()? {
        PlaybackStatus::Playing => PLAYING,
        PlaybackStatus::Paused => PAUSED,
        PlaybackStatus::Stopped => STOPPED,
        PlaybackStatus::Opened | PlaybackStatus::Changing => CHANGING,
        _ => return Ok(CLOSED),
    };
    let controls = playback.Controls()?;
    let mut enabled = 0;
    for (command, available) in [
        (Command::Play, controls.IsPlayEnabled()?),
        (Command::Pause, controls.IsPauseEnabled()?),
        (Command::Stop, controls.IsStopEnabled()?),
        (Command::Next, controls.IsNextEnabled()?),
        (Command::Previous, controls.IsPreviousEnabled()?),
    ] {
        enabled |= u8::from(available) << command as u8;
    }
    Ok([status, enabled])
}

fn apply(manager: &SessionManager, command: Command) -> windows::core::Result<()> {
    let session = manager.GetCurrentSession()?;
    match command {
        Command::Play => session.TryPlayAsync(),
        Command::Pause => session.TryPauseAsync(),
        Command::Stop => session.TryStopAsync(),
        Command::Next => session.TrySkipNextAsync(),
        Command::Previous => session.TrySkipPreviousAsync(),
    }?
    .join()?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct RemoteSession {
    pub(super) state: State,
    pub(super) commands: mpsc::Sender<Command>,
}

pub struct MediaControls {
    controls: SystemMediaTransportControls,
    remote: watch::Receiver<Option<RemoteSession>>,
    token: i64,
    status: State,
    _apartment: Apartment,
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

impl MediaControls {
    pub(super) fn attach(
        hwnd: HWND,
        remote: watch::Receiver<Option<RemoteSession>>,
    ) -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let apartment = Apartment;
        let factory: ISystemMediaTransportControlsInterop =
            unsafe { RoGetActivationFactory(&HSTRING::from(SystemMediaTransportControls::NAME))? };
        let controls: SystemMediaTransportControls = unsafe { factory.GetForWindow(hwnd)? };
        controls.SetIsEnabled(false)?;
        let display = controls.DisplayUpdater()?;
        display.SetType(MediaPlaybackType::Music)?;
        display
            .MusicProperties()?
            .SetTitle(&HSTRING::from("ruVNC"))?;
        display.Update()?;

        let target = remote.clone();
        let handler = TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let command = match args.Button()? {
                Button::Play => Command::Play,
                Button::Pause => Command::Pause,
                Button::Stop => Command::Stop,
                Button::Next => Command::Next,
                Button::Previous => Command::Previous,
                _ => return Ok(()),
            };
            if let Some(session) = target.borrow().as_ref()
                && command.enabled(session.state)
            {
                let _ = session.commands.try_send(command);
            }
            Ok(())
        });
        let token = controls.ButtonPressed(&handler)?;
        Ok(Self {
            controls,
            remote,
            token,
            status: CLOSED,
            _apartment: apartment,
        })
    }

    pub fn update(&mut self) -> windows::core::Result<()> {
        let state = self
            .remote
            .borrow()
            .as_ref()
            .map_or(CLOSED, |session| session.state);
        if state == self.status {
            return Ok(());
        }
        let status = match state[0] {
            CHANGING => MediaPlaybackStatus::Changing,
            STOPPED => MediaPlaybackStatus::Stopped,
            PLAYING => MediaPlaybackStatus::Playing,
            PAUSED => MediaPlaybackStatus::Paused,
            _ => MediaPlaybackStatus::Closed,
        };
        self.controls
            .SetIsPlayEnabled(Command::Play.enabled(state))?;
        self.controls
            .SetIsPauseEnabled(Command::Pause.enabled(state))?;
        self.controls
            .SetIsStopEnabled(Command::Stop.enabled(state))?;
        self.controls
            .SetIsNextEnabled(Command::Next.enabled(state))?;
        self.controls
            .SetIsPreviousEnabled(Command::Previous.enabled(state))?;
        self.controls.SetPlaybackStatus(status)?;
        self.controls
            .SetIsEnabled(state[1] != 0 && status != MediaPlaybackStatus::Closed)?;
        self.status = state;
        Ok(())
    }
}

impl Drop for MediaControls {
    fn drop(&mut self) {
        let _ = self.controls.RemoveButtonPressed(self.token);
        let _ = self.controls.SetIsEnabled(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_read_timeout(Some(WORKER_POLL)).unwrap();
        (server, client)
    }

    #[test]
    fn worker_states_are_validated() {
        assert_eq!(valid_state([PLAYING, 0b11111]), Some([PLAYING, 0b11111]));
        assert_eq!(valid_state(CLOSED), Some(CLOSED));
        assert_eq!(valid_state([PAUSED + 1, 0]), None);
        assert_eq!(valid_state([PAUSED, 1 << 5]), None);
    }

    #[test]
    fn worker_rejects_wrong_secret() {
        let (server, mut client) = pair();
        client.write_all(&[1u8; 32]).unwrap();
        assert!(authenticate(server, &[2u8; 32]).is_none());
        let (server, mut client) = pair();
        client.write_all(&[3u8; 32]).unwrap();
        assert!(authenticate(server, &[3u8; 32]).is_some());
    }

    #[test]
    fn relay_forwards_commands_and_split_states() {
        let (server, mut worker) = pair();
        let (commands, pending) = sync_channel(8);
        let (state, mut published) = watch::channel(CLOSED);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let relay = scope.spawn(move || forward(&stop, &pending, &state, &server));
            // A frame split across writes must still arrive whole.
            worker.write_all(&[PLAYING]).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            worker.write_all(&[0b10]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while *published.borrow_and_update() != [PLAYING, 0b10] {
                assert!(Instant::now() < deadline, "state was not relayed");
                std::thread::sleep(Duration::from_millis(10));
            }
            commands.send(Command::Pause).unwrap();
            let mut byte = [0u8];
            worker.read_exact(&mut byte).unwrap();
            assert_eq!(byte[0], Command::Pause as u8);
            // Closing the audio channel ends the relay without waiting for the worker.
            drop(commands);
            assert!(relay.join().unwrap().unwrap());
        });
    }

    #[test]
    fn relay_ends_when_worker_exits_or_misbehaves() {
        let (server, worker) = pair();
        let (_commands, pending) = sync_channel(8);
        let (state, _published) = watch::channel(CLOSED);
        let stop = AtomicBool::new(false);
        drop(worker);
        assert!(!forward(&stop, &pending, &state, &server).unwrap());

        let (server, mut worker) = pair();
        worker.write_all(&[0xff, 0]).unwrap();
        assert!(forward(&stop, &pending, &state, &server).is_err());
    }

    #[test]
    fn stopped_audio_drops_commands() {
        let (server, mut worker) = pair();
        worker.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let (commands, pending) = sync_channel(8);
        let (state, _published) = watch::channel(CLOSED);
        let stop = AtomicBool::new(true);
        commands.send(Command::Play).unwrap();
        drop(commands);
        assert!(forward(&stop, &pending, &state, &server).unwrap());
        let mut byte = [0u8];
        assert!(worker.read_exact(&mut byte).is_err());
    }
}
