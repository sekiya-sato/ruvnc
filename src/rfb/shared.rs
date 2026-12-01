use super::{CursorShape, Damage, Desktop, Input};
use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const MAX_CONNECTIONS: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Clone, Default)]
struct Frame {
    sequence: u64,
    size: (u16, u16),
    pixels: Arc<[u32]>,
    cursor: Option<Arc<CursorShape>>,
    damage: Option<Arc<Damage>>,
}

#[derive(Default)]
struct State {
    source: Option<Box<dyn Desktop + Send>>,
    frame: Frame,
    clients: usize,
    next_id: u64,
    controller: Option<u64>,
    next_poll: Option<Instant>,
}

pub struct SharedDesktop<F> {
    open: F,
    state: Arc<Mutex<State>>,
}

impl<F> SharedDesktop<F>
where
    F: Fn() -> io::Result<Box<dyn Desktop + Send>>,
{
    pub fn new(open: F) -> Self {
        Self {
            open,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    pub fn connect(&self) -> io::Result<Box<dyn Desktop>> {
        let mut state = self.state.lock().unwrap();
        if state.source.is_none() {
            let source = (self.open)()?;
            state.frame = Frame {
                size: source.size(),
                pixels: Arc::from(source.pixels()),
                cursor: source.cursor().cloned(),
                ..Frame::default()
            };
            state.source = Some(source);
            state.next_poll = None;
        }
        let name = state.source.as_ref().unwrap().name().to_owned();
        state.clients += 1;
        state.next_id = state.next_id.wrapping_add(1);
        Ok(Box::new(View {
            state: self.state.clone(),
            id: state.next_id,
            name,
            frame: state.frame.clone(),
        }))
    }
}

struct View {
    state: Arc<Mutex<State>>,
    id: u64,
    name: String,
    frame: Frame,
}

impl Desktop for View {
    fn size(&self) -> (u16, u16) {
        self.frame.size
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn pixels(&self) -> &[u32] {
        &self.frame.pixels
    }
    fn cursor(&self) -> Option<&Arc<CursorShape>> {
        self.frame.cursor.as_ref()
    }
    fn damage(&self) -> Option<&Damage> {
        self.frame.damage.as_deref()
    }

    fn refresh(&mut self) -> io::Result<bool> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if state.next_poll.is_none_or(|next| now >= next) {
            state.next_poll = Some(now + POLL_INTERVAL);
            let State { source, frame, .. } = &mut *state;
            let source = source.as_mut().expect("an active view owns the source");
            let changed = source.refresh()?;
            frame.size = source.size();
            frame.cursor = source.cursor().cloned();
            if changed {
                frame.sequence = frame.sequence.wrapping_add(1);
                frame.pixels = Arc::from(source.pixels());
                frame.damage = source.damage().cloned().map(Arc::new);
            } else if source.pixels().is_empty() {
                frame.pixels = Arc::default();
                frame.damage = None;
            }
        }

        let changes = state.frame.sequence.wrapping_sub(self.frame.sequence);
        self.frame = state.frame.clone();
        if changes != 1 {
            // CopyRect and dirty rectangles only describe changes from the preceding frame.
            self.frame.damage = None;
        }
        Ok(changes != 0)
    }

    fn input(&mut self, event: Input) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let State {
            source, controller, ..
        } = &mut *state;
        let source = source.as_mut().expect("an active view owns the source");
        if *controller != Some(self.id) {
            if matches!(event, Input::Key { down: false, .. }) {
                return Ok(());
            }
            source.release_input();
            *controller = Some(self.id);
        }
        source.input(event)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if state.controller == Some(self.id) {
            if let Some(source) = &mut state.source {
                source.release_input();
            }
            state.controller = None;
        }
        state.clients -= 1;
        if state.clients == 0 {
            state.source = None;
            state.frame = Frame::default();
        }
    }
}
