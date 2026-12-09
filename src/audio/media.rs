use std::{
    sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel},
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

pub(super) fn server(
    stop: Arc<AtomicBool>,
) -> std::io::Result<(SyncSender<Command>, watch::Receiver<State>)> {
    let (commands, pending) = sync_channel::<Command>(8);
    let (state, published) = watch::channel(CLOSED);
    std::thread::Builder::new()
        .name("ruvnc-media-control".into())
        .spawn(move || {
            let result = (|| {
                let _com = super::windows::Com::start()?;
                let manager = SessionManager::RequestAsync()?.join()?;
                let period = Duration::from_millis(250);
                let mut next_poll = Instant::now();
                let mut current = CLOSED;
                loop {
                    let now = Instant::now();
                    if now >= next_poll {
                        current = playback_state(&manager).unwrap_or(CLOSED);
                        state.send_if_modified(|previous| {
                            let changed = *previous != current;
                            *previous = current;
                            changed
                        });
                        next_poll = now + period;
                    }
                    match pending.recv_timeout(next_poll.saturating_duration_since(Instant::now()))
                    {
                        Ok(command)
                            if !stop.load(Ordering::Acquire) && command.enabled(current) =>
                        {
                            if let Err(error) = apply(&manager, command) {
                                crate::log_error!("Remote media command: {error}");
                            }
                            next_poll = Instant::now();
                        }
                        Ok(_) | Err(RecvTimeoutError::Timeout) => (),
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                Ok::<(), std::io::Error>(())
            })();
            if let Err(error) = result {
                crate::log_error!("Remote media controls: {error}");
            }
        })?;
    Ok((commands, published))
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
