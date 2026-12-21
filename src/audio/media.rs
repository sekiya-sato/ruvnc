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

use super::metadata::{MAX_THUMBNAIL, Metadata};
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
    Storage::Streams::{
        DataReader, DataWriter, IRandomAccessStreamReference, InMemoryRandomAccessStream,
        RandomAccessStreamReference,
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

/// 受け取った状態を、映像遅延の判断に使う再生状態にする。
pub(super) fn status(state: State) -> super::MediaStatus {
    match state[0] {
        PLAYING => super::MediaStatus::Playing,
        CHANGING => super::MediaStatus::Changing,
        _ => super::MediaStatus::Idle,
    }
}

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

/// What the media session loop reports: playback state, or new track information.
enum Update {
    State(State),
    Track(Arc<Metadata>),
}

struct Publisher {
    state: watch::Sender<State>,
    track: watch::Sender<Arc<Metadata>>,
}

impl Publisher {
    fn apply(&self, update: Update) {
        match update {
            Update::State(state) => {
                self.state.send_replace(state);
            }
            Update::Track(track) => {
                self.track.send_replace(track);
            }
        }
    }

    fn clear(&self) {
        self.state.send_replace(CLOSED);
        self.track.send_if_modified(|track| {
            let changed = **track != Metadata::default();
            if changed {
                *track = Arc::default();
            }
            changed
        });
    }
}

/// Polls the current Windows media session and applies remote commands.
///
/// The session manager is per user: a SYSTEM worker (`--uac`, the service default) sees no
/// sessions, so `as_user` delegates the polling to `ruvnc media-worker` running as the
/// signed-in user. Audio capture stays in this process either way.
pub(super) type Server = (
    SyncSender<Command>,
    watch::Receiver<State>,
    watch::Receiver<Arc<Metadata>>,
);

pub(super) fn server(stop: Arc<AtomicBool>, as_user: bool) -> io::Result<Server> {
    let (commands, pending) = sync_channel::<Command>(8);
    let (state, published) = watch::channel(CLOSED);
    let (track, tracks) = watch::channel(Arc::default());
    let publisher = Publisher { state, track };
    std::thread::Builder::new()
        .name("ruvnc-media-control".into())
        .spawn(move || {
            let result = if as_user {
                relay(&stop, &pending, &publisher)
            } else {
                control(&stop, &pending, |update| {
                    publisher.apply(update);
                    Ok(())
                })
            };
            if let Err(error) = result {
                crate::log_error!("Remote media controls: {error}");
            }
        })?;
    Ok((commands, published, tracks))
}

/// Track information is read less often than the playback state: asking the player for it
/// is slower, and a track rarely changes.
const TRACK_PERIOD: Duration = Duration::from_secs(1);
/// Players often set the cover art after the title, so it is read again for a while.
const TRACK_SETTLE: Duration = Duration::from_secs(5);

/// Follows the current track and returns its information when it changes.
#[derive(Default)]
struct TrackWatch {
    key: Option<(String, String)>,
    changed: Option<Instant>,
    sent: Option<Metadata>,
}

impl TrackWatch {
    fn poll(&mut self, manager: &SessionManager, now: Instant) -> Option<Metadata> {
        let (title, artist, thumbnail) =
            media_properties(manager).unwrap_or_else(|_| (String::new(), String::new(), None));
        let key = (title, artist);
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key.clone());
            self.changed = Some(now);
        }
        let settling = self
            .changed
            .is_some_and(|changed| now.duration_since(changed) < TRACK_SETTLE);
        if !settling && self.sent.is_some() {
            return None;
        }
        let cover = thumbnail
            .and_then(|reference| read_thumbnail(&reference).ok())
            .unwrap_or_default();
        let track = Metadata::new(&key.0, &key.1, cover);
        if self.sent.as_ref() == Some(&track) {
            return None;
        }
        self.sent = Some(track.clone());
        Some(track)
    }
}

/// Runs the media session loop until the command sender is dropped or `publish` fails.
/// `publish` receives the first state and then only changes.
fn control(
    stop: &AtomicBool,
    pending: &Receiver<Command>,
    mut publish: impl FnMut(Update) -> io::Result<()>,
) -> io::Result<()> {
    let _com = super::windows::Com::start()?;
    let manager = SessionManager::RequestAsync()?.join()?;
    let period = Duration::from_millis(250);
    let mut next_poll = Instant::now();
    let mut next_track = Instant::now();
    let mut tracks = TrackWatch::default();
    let mut current = CLOSED;
    let mut last = None;
    loop {
        let now = Instant::now();
        if now >= next_poll {
            current = playback_state(&manager).unwrap_or(CLOSED);
            if last != Some(current) {
                publish(Update::State(current))?;
                last = Some(current);
            }
            next_poll = now + period;
        }
        if now >= next_track {
            if let Some(track) = tracks.poll(&manager, now) {
                publish(Update::Track(Arc::new(track)))?;
            }
            next_track = Instant::now() + TRACK_PERIOD;
        }
        let wake = next_poll.min(next_track);
        match pending.recv_timeout(wake.saturating_duration_since(Instant::now())) {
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
fn relay(stop: &AtomicBool, pending: &Receiver<Command>, publisher: &Publisher) -> io::Result<()> {
    let mut reported = false;
    loop {
        match start_worker() {
            Ok((process, socket)) => {
                reported = false;
                let outcome = forward(stop, pending, publisher, &socket);
                publisher.clear();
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
    publisher: &Publisher,
    socket: &TcpStream,
) -> io::Result<bool> {
    let done = AtomicBool::new(false);
    let reader = socket.try_clone()?;
    std::thread::scope(|scope| {
        let states = scope.spawn(|| read_updates(reader, &done, publisher));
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

/// Worker messages: a tag, then 2 state bytes or a track information frame.
const STATE_MESSAGE: u8 = 0;
const TRACK_MESSAGE: u8 = 1;

fn encode_update(update: &Update) -> Vec<u8> {
    match update {
        Update::State(state) => vec![STATE_MESSAGE, state[0], state[1]],
        Update::Track(track) => {
            let mut message = vec![TRACK_MESSAGE];
            message.extend_from_slice(&track.encode());
            message
        }
    }
}

/// Takes one whole message from the front of `buffer`, if it has arrived.
fn take_update(buffer: &mut Vec<u8>) -> io::Result<Option<Update>> {
    let invalid = || io::Error::other("invalid media worker message");
    let Some(&tag) = buffer.first() else {
        return Ok(None);
    };
    match tag {
        STATE_MESSAGE => {
            if buffer.len() < 3 {
                return Ok(None);
            }
            let state = valid_state([buffer[1], buffer[2]]).ok_or_else(invalid)?;
            buffer.drain(..3);
            Ok(Some(Update::State(state)))
        }
        TRACK_MESSAGE => {
            if buffer.len() < 5 {
                return Ok(None);
            }
            let len = Metadata::body_len(buffer[1..5].try_into().unwrap())?;
            if buffer.len() < 5 + len {
                return Ok(None);
            }
            let track = Metadata::decode(&buffer[5..5 + len])?;
            buffer.drain(..5 + len);
            Ok(Some(Update::Track(Arc::new(track))))
        }
        _ => Err(invalid()),
    }
}

/// Reads worker messages; the short read timeout lets `done` end the loop.
fn read_updates(mut reader: impl Read, done: &AtomicBool, publisher: &Publisher) -> io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    while !done.load(Ordering::Acquire) {
        match reader.read(&mut chunk) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
        while let Some(update) = take_update(&mut buffer)? {
            publisher.apply(update);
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
    control(&AtomicBool::new(false), &pending, |update| {
        socket.write_all(&encode_update(&update))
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

fn media_properties(
    manager: &SessionManager,
) -> windows::core::Result<(String, String, Option<IRandomAccessStreamReference>)> {
    let properties = manager
        .GetCurrentSession()?
        .TryGetMediaPropertiesAsync()?
        .join()?;
    Ok((
        properties.Title()?.to_string_lossy(),
        properties.Artist()?.to_string_lossy(),
        properties.Thumbnail().ok(),
    ))
}

/// Reads the cover art as the player provides it (usually JPEG or PNG). Images above the
/// size limit are skipped.
fn read_thumbnail(reference: &IRandomAccessStreamReference) -> windows::core::Result<Vec<u8>> {
    let stream = reference.OpenReadAsync()?.join()?;
    let size = stream.Size()?;
    if size == 0 || size > MAX_THUMBNAIL as u64 {
        return Ok(Vec::new());
    }
    let reader = DataReader::CreateDataReader(&stream)?;
    let loaded = reader.LoadAsync(size as u32)?.join()? as usize;
    let mut bytes = vec![0; loaded];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

/// A stream reference for the viewer's media overlay.
fn cover_art(bytes: &[u8]) -> windows::core::Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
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
    pub(super) track: Arc<Metadata>,
}

pub struct MediaControls {
    controls: SystemMediaTransportControls,
    remote: watch::Receiver<Option<RemoteSession>>,
    token: i64,
    status: State,
    /// The track information on display, and the empty value used while none is known.
    shown: Arc<Metadata>,
    none: Arc<Metadata>,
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
        let none = Arc::new(Metadata::default());
        Ok(Self {
            controls,
            remote,
            token,
            status: CLOSED,
            shown: none.clone(),
            none,
            _apartment: apartment,
        })
    }

    /// Shows the server's track on the overlay, or "ruVNC" when it reports none.
    fn show(&self, track: &Metadata) -> windows::core::Result<()> {
        let display = self.controls.DisplayUpdater()?;
        display.SetType(MediaPlaybackType::Music)?;
        let music = display.MusicProperties()?;
        let title = if track.title.is_empty() {
            "ruVNC"
        } else {
            &track.title
        };
        music.SetTitle(&HSTRING::from(title))?;
        music.SetArtist(&HSTRING::from(track.artist.as_str()))?;
        let cover = if track.thumbnail.is_empty() {
            None
        } else {
            cover_art(&track.thumbnail)
                .inspect_err(|error| crate::log_error!("Remote media cover art: {error}"))
                .ok()
        };
        display.SetThumbnail(cover.as_ref())?;
        display.Update()
    }

    pub fn update(&mut self) -> windows::core::Result<()> {
        let (state, track) = self
            .remote
            .borrow()
            .as_ref()
            .map_or((CLOSED, self.none.clone()), |session| {
                (session.state, session.track.clone())
            });
        if !Arc::ptr_eq(&track, &self.shown) {
            if *track != *self.shown
                && let Err(error) = self.show(&track)
            {
                crate::log_error!("Remote media information: {error}");
            }
            self.shown = track;
        }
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

    fn publisher() -> (
        Publisher,
        watch::Receiver<State>,
        watch::Receiver<Arc<Metadata>>,
    ) {
        let (state, states) = watch::channel(CLOSED);
        let (track, tracks) = watch::channel(Arc::default());
        (Publisher { state, track }, states, tracks)
    }

    #[test]
    fn worker_messages_wait_until_complete() {
        let track = Metadata::new("曲名", "歌手", vec![9; 3]);
        let mut stream = encode_update(&Update::State([PLAYING, 0b11]));
        stream.extend(encode_update(&Update::Track(Arc::new(track.clone()))));
        let mut buffer = Vec::new();
        let mut updates = Vec::new();
        for byte in stream {
            buffer.push(byte);
            while let Some(update) = take_update(&mut buffer).unwrap() {
                updates.push(update);
            }
        }
        assert!(buffer.is_empty());
        assert!(matches!(updates[0], Update::State([PLAYING, 0b11])));
        assert!(matches!(&updates[1], Update::Track(t) if **t == track));
        assert!(take_update(&mut vec![STATE_MESSAGE, PAUSED + 1, 0]).is_err());
        assert!(take_update(&mut vec![7]).is_err());
    }

    #[test]
    fn relay_forwards_commands_and_split_states() {
        let (server, mut worker) = pair();
        let (commands, pending) = sync_channel(8);
        let (publisher, mut published, mut tracks) = publisher();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let relay = scope.spawn(move || forward(&stop, &pending, &publisher, &server));
            // A frame split across writes must still arrive whole.
            worker.write_all(&[STATE_MESSAGE, PLAYING]).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            worker.write_all(&[0b10]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while *published.borrow_and_update() != [PLAYING, 0b10] {
                assert!(Instant::now() < deadline, "state was not relayed");
                std::thread::sleep(Duration::from_millis(10));
            }
            let track = Metadata::new("t", "a", Vec::new());
            worker
                .write_all(&encode_update(&Update::Track(Arc::new(track.clone()))))
                .unwrap();
            while **tracks.borrow_and_update() != track {
                assert!(Instant::now() < deadline, "track was not relayed");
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
        let (publisher, _published, _tracks) = publisher();
        let stop = AtomicBool::new(false);
        drop(worker);
        assert!(!forward(&stop, &pending, &publisher, &server).unwrap());

        let (server, mut worker) = pair();
        worker.write_all(&[STATE_MESSAGE, 0xff, 0]).unwrap();
        assert!(forward(&stop, &pending, &publisher, &server).is_err());
    }

    #[test]
    fn stopped_audio_drops_commands() {
        let (server, mut worker) = pair();
        worker
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let (commands, pending) = sync_channel(8);
        let (publisher, _published, _tracks) = publisher();
        let stop = AtomicBool::new(true);
        commands.send(Command::Play).unwrap();
        drop(commands);
        assert!(forward(&stop, &pending, &publisher, &server).unwrap());
        let mut byte = [0u8];
        assert!(worker.read_exact(&mut byte).is_err());
    }
}
