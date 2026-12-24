use std::collections::VecDeque;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::agent::Shared;

#[cfg(windows)]
use ruvnc::platform::windows::{
    Wake,
    video::{GpuFrame, ScreenDecoder},
};
use ruvnc::rfb::Client;
#[cfg(windows)]
use ruvnc::rfb::CursorShape;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Frame {
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) pixels: Arc<Vec<u32>>,
    #[cfg(windows)]
    pub(super) cursor: Option<Arc<CursorShape>>,
    #[cfg(windows)]
    pub(super) video: Option<GpuFrame>,
    pub(super) sequence: u64,
    #[cfg(windows)]
    pub(super) virtual_desktops: Option<Arc<ruvnc::rfb::VirtualDesktops>>,
    pub(super) encodings: [u64; 6],
    #[cfg(windows)]
    pub(super) encoding: &'static str,
    #[cfg(windows)]
    pub(super) link_kbps: Option<f64>,
    #[cfg(windows)]
    pub(super) paced_rate: Option<f64>,
    #[cfg(windows)]
    pub(super) quality: Option<u8>,
}

impl Frame {
    /// The client's state after an update, with its pixels already copied out.
    pub(super) fn snapshot(client: &Client, pixels: Vec<u32>, sequence: u64) -> Self {
        Self {
            width: client.width,
            height: client.height,
            pixels: Arc::new(pixels),
            #[cfg(windows)]
            cursor: client.cursor(),
            #[cfg(windows)]
            video: None,
            sequence,
            #[cfg(windows)]
            virtual_desktops: client.virtual_desktops(),
            encodings: client.encoding_counts(),
            #[cfg(windows)]
            encoding: client.image_encoding(),
            #[cfg(windows)]
            link_kbps: client.link_kbps(),
            #[cfg(windows)]
            paced_rate: client.paced_rate(),
            #[cfg(windows)]
            quality: client.quality(),
        }
    }
}

/// 受け取った画面を、表示する時刻まで置いておく。遅延 0 なら最新の 1 枚だけを残す。
/// 音声に合わせて表示を遅らせるときは、受信時刻付きで並べ、遅延を過ぎたものから表示する。
pub(super) struct FrameStream {
    pending: Arc<Mutex<DelayQueue<Frame>>>,
    socket: TcpStream,
    worker: Option<JoinHandle<()>>,
    #[cfg(windows)]
    gpu_fallback: Arc<AtomicBool>,
    /// 画面かエラーが届いた合図。
    #[cfg(windows)]
    arrived: Arc<Wake>,
}

impl FrameStream {
    /// `agent` があれば、受け取った画面を AI 操作のためにも渡す。
    pub(super) fn start(mut client: Client, agent: Option<Arc<Shared>>) -> io::Result<Self> {
        // Decoding always advances to preserve CopyRect and zlib state. Only presentation can
        // skip superseded frames or wait for its delay, so the network never waits on the UI.
        let pending = Arc::new(Mutex::new(DelayQueue::default()));
        let producer = pending.clone();
        let socket = client.socket().try_clone()?;
        #[cfg(windows)]
        let gpu_fallback = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let fallback = gpu_fallback.clone();
        #[cfg(windows)]
        let arrived = Arc::new(Wake::new()?);
        #[cfg(windows)]
        let wake = arrived.clone();
        let worker = std::thread::Builder::new()
            .name("ruvnc-frame-reader".into())
            .spawn(move || {
                #[cfg(not(windows))]
                let mut sequence = 0_u64;
                #[cfg(windows)]
                let result = read_windows_frames(
                    &mut client,
                    &producer,
                    &fallback,
                    &wake,
                    agent.as_deref(),
                );
                #[cfg(windows)]
                if let Err(error) = result {
                    producer.lock().unwrap().fail(error);
                    wake.set();
                }
                #[cfg(not(windows))]
                loop {
                    match client.update(true) {
                        Ok(image) => {
                            sequence += 1;
                            let mut queue = producer.lock().unwrap();
                            let mut pixels = queue.spare_pixels();
                            pixels.extend_from_slice(image);
                            let frame = Frame::snapshot(&client, pixels, sequence);
                            if let Some(agent) = &agent {
                                agent.offer(&frame);
                            }
                            queue.push(frame, Instant::now());
                        }
                        Err(error) => {
                            producer.lock().unwrap().fail(error);
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            pending,
            socket,
            worker: Some(worker),
            #[cfg(windows)]
            gpu_fallback,
            #[cfg(windows)]
            arrived,
        })
    }

    /// 表示する画面。遅延なしで、届いた最新の 1 枚。
    #[cfg_attr(windows, allow(dead_code))]
    pub(super) fn next(&self) -> Option<io::Result<Frame>> {
        self.next_delayed(Duration::ZERO)
    }

    /// `delay` より前に届いた画面のうち最新の 1 枚。それより古いものは捨てる。
    pub(super) fn next_delayed(&self, delay: Duration) -> Option<io::Result<Frame>> {
        self.pending.lock().unwrap().take(delay, Instant::now())
    }

    /// 画面が届くかウィンドウのメッセージが来るまで、長くても `timeout` だけ待つ。
    #[cfg(windows)]
    pub(super) fn wait(&self, timeout: Duration) {
        self.arrived.wait_or_message(timeout);
    }

    /// 置いてある画面を、遅延を待たずに表示させる (再表示のとき)。
    #[cfg(windows)]
    pub(super) fn skip_delay(&self) {
        self.pending.lock().unwrap().skip_delay();
    }

    #[cfg(windows)]
    pub(super) fn request_gpu_fallback(&self) {
        self.gpu_fallback.store(true, Ordering::Release);
    }
}

/// 遅延のために置いておく画面の上限 (バイト)。1080p の画素で約 32 枚、600 ms で 50 FPS 分。
/// 超えるときは、間隔の詰まった画面から間引く。
const MAX_QUEUED_BYTES: usize = 256 << 20;
/// 置いておく画面の枚数の上限。
const MAX_QUEUED_FRAMES: usize = 120;
/// 使い回す画素のバッファの数。
const SPARE_BUFFERS: usize = 2;

/// 遅延キューに置く画面。
trait Queued {
    fn dimensions(&self) -> (u16, u16);
    /// 置いておくのにかかるメモリー (バイト)。
    fn cost(&self) -> usize;
    /// 使い終わった画素のバッファ。ほかで使っていれば `None`。
    fn into_pixels(self) -> Option<Vec<u32>>;
}

impl Queued for Frame {
    fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn cost(&self) -> usize {
        #[cfg(windows)]
        if self.video.is_some() {
            // GPU の NV12 テクスチャ。
            return usize::from(self.width) * usize::from(self.height) * 3 / 2;
        }
        self.pixels.len() * 4
    }

    fn into_pixels(self) -> Option<Vec<u32>> {
        Arc::try_unwrap(self.pixels).ok()
    }
}

struct Entry<T> {
    received: Instant,
    /// 遅延を待たずに表示する (解像度が変わった画面と、再表示のとき)。
    immediate: bool,
    frame: T,
}

struct DelayQueue<T> {
    entries: VecDeque<Entry<T>>,
    error: Option<io::Error>,
    /// 表示側が最後に求めた遅延。
    delay: Duration,
    spare: Vec<Vec<u32>>,
    /// 最後に届いた画面の大きさ。
    size: Option<(u16, u16)>,
}

impl<T> Default for DelayQueue<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            error: None,
            delay: Duration::ZERO,
            spare: Vec::new(),
            size: None,
        }
    }
}

impl<T: Queued> DelayQueue<T> {
    fn spare_pixels(&mut self) -> Vec<u32> {
        let mut pixels = self.spare.pop().unwrap_or_default();
        pixels.clear();
        pixels
    }

    fn recycle(&mut self, frame: T) {
        if self.spare.len() < SPARE_BUFFERS
            && let Some(pixels) = frame.into_pixels()
        {
            self.spare.push(pixels);
        }
    }

    fn fail(&mut self, error: io::Error) {
        self.error = Some(error);
    }

    fn push(&mut self, frame: T, now: Instant) {
        let size = frame.dimensions();
        // 解像度や画面の配置が変わったら、古い大きさの画面は表示せず、新しい画面をすぐ出す。
        // 入力の座標を新しい画面に合わせるため。
        let resized = self.size.is_some_and(|previous| previous != size);
        self.size = Some(size);
        if resized || self.delay.is_zero() {
            while let Some(old) = self.entries.pop_front() {
                self.recycle(old.frame);
            }
        }
        self.entries.push_back(Entry {
            received: now,
            immediate: resized,
            frame,
        });
        self.thin_out();
    }

    /// 上限を超えたら、捨てても前後の間隔が最も短く済む画面を捨てる。次に出す最古の画面と
    /// 最新の画面は残す。
    fn thin_out(&mut self) {
        let mut total: usize = self.entries.iter().map(|entry| entry.frame.cost()).sum();
        while self.entries.len() > 2
            && (total > MAX_QUEUED_BYTES || self.entries.len() > MAX_QUEUED_FRAMES)
        {
            let index = (1..self.entries.len() - 1)
                .min_by_key(|&index| {
                    self.entries[index + 1]
                        .received
                        .duration_since(self.entries[index - 1].received)
                })
                .unwrap_or(1);
            let removed = self.entries.remove(index).unwrap();
            if removed.immediate {
                self.entries[index].immediate = true;
            }
            total -= removed.frame.cost();
            self.recycle(removed.frame);
        }
    }

    fn take(&mut self, delay: Duration, now: Instant) -> Option<io::Result<T>> {
        self.delay = delay;
        if let Some(error) = self.error.take() {
            return Some(Err(error));
        }
        let due = self
            .entries
            .iter()
            .rposition(|entry| entry.immediate || entry.received + delay <= now)?;
        for _ in 0..due {
            let old = self.entries.pop_front().unwrap();
            self.recycle(old.frame);
        }
        self.entries.pop_front().map(|entry| Ok(entry.frame))
    }

    fn skip_delay(&mut self) {
        for entry in &mut self.entries {
            entry.immediate = true;
        }
    }
}

#[cfg(windows)]
fn read_windows_frames(
    client: &mut Client,
    producer: &Mutex<DelayQueue<Frame>>,
    fallback: &AtomicBool,
    wake: &Wake,
    agent: Option<&Shared>,
) -> io::Result<()> {
    let mut decoder = if client.gpu_requested() {
        match ScreenDecoder::open() {
            Ok(decoder) => {
                client.enable_gpu()?;
                Some(decoder)
            }
            Err(error) => {
                ruvnc::log_error!("GPU video unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    let mut frame = None::<GpuFrame>;
    let mut sequence = 0;
    loop {
        if fallback.swap(false, Ordering::AcqRel) && decoder.take().is_some() {
            client.disable_gpu()?;
        }
        client.update(true)?;
        if let Some(unit) = client.take_video() {
            let Some(decoder_ref) = decoder.as_mut() else {
                continue;
            };
            match decoder_ref.decode(client.width, client.height, unit.reset, &unit.bytes) {
                Ok(Some(decoded)) => frame = Some(decoded),
                Ok(None) => continue,
                Err(error) => {
                    ruvnc::log_error!("GPU video decode fallback: {error}");
                    decoder = None;
                    client.disable_gpu()?;
                    continue;
                }
            }
        } else if client.image_encoding() != "H.264 GPU" {
            frame = None;
        }
        sequence += 1;
        let mut queue = producer.lock().unwrap();
        let mut pixels = queue.spare_pixels();
        if frame.is_none() {
            pixels.extend_from_slice(client.pixels());
        }
        let mut update = Frame::snapshot(client, pixels, sequence);
        update.video = frame.clone();
        if let Some(agent) = agent {
            agent.offer(&update);
        }
        queue.push(update, Instant::now());
        drop(queue);
        wake.set();
    }
}

impl Drop for FrameStream {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Fake {
        id: u32,
        size: (u16, u16),
        bytes: usize,
    }

    impl Queued for Fake {
        fn dimensions(&self) -> (u16, u16) {
            self.size
        }
        fn cost(&self) -> usize {
            self.bytes
        }
        fn into_pixels(self) -> Option<Vec<u32>> {
            None
        }
    }

    fn fake(id: u32) -> Fake {
        Fake {
            id,
            size: (1920, 1080),
            bytes: 8 << 20,
        }
    }

    fn take_id(queue: &mut DelayQueue<Fake>, delay: u64, now: Instant) -> Option<u32> {
        queue
            .take(Duration::from_millis(delay), now)
            .map(|frame| frame.unwrap().id)
    }

    #[test]
    fn without_delay_only_the_latest_frame_is_kept() {
        let start = Instant::now();
        let mut queue = DelayQueue::default();
        for id in 0..5 {
            queue.push(fake(id), start);
        }
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(take_id(&mut queue, 0, start), Some(4));
        assert_eq!(take_id(&mut queue, 0, start), None);
    }

    #[test]
    fn delayed_frames_wait_and_older_ones_are_skipped() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut queue = DelayQueue::default();
        queue.take(ms(200), start);
        for id in 0..10 {
            queue.push(fake(id), start + ms(u64::from(id) * 33));
        }
        assert_eq!(take_id(&mut queue, 200, start + ms(150)), None);
        // 0 ms と 33 ms に届いた画面のうち、新しい方を出す。
        assert_eq!(take_id(&mut queue, 200, start + ms(233)), Some(1));
        assert_eq!(take_id(&mut queue, 200, start + ms(240)), None);
        assert_eq!(take_id(&mut queue, 200, start + ms(500)), Some(9));
        assert!(queue.entries.is_empty());
    }

    #[test]
    fn a_new_size_is_shown_at_once() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut queue = DelayQueue::default();
        queue.take(ms(400), start);
        queue.push(fake(0), start);
        queue.push(fake(1), start + ms(10));
        let mut resized = fake(2);
        resized.size = (2560, 1440);
        queue.push(resized, start + ms(20));
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(take_id(&mut queue, 400, start + ms(20)), Some(2));
    }

    #[test]
    fn skip_delay_shows_the_newest_frame() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut queue = DelayQueue::default();
        queue.take(ms(600), start);
        for id in 0..3 {
            queue.push(fake(id), start + ms(u64::from(id) * 20));
        }
        queue.skip_delay();
        assert_eq!(take_id(&mut queue, 600, start + ms(50)), Some(2));
    }

    #[test]
    fn memory_limit_thins_the_closest_frames_and_keeps_the_newest() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut queue = DelayQueue::default();
        queue.take(ms(1000), start);
        for id in 0..60 {
            queue.push(fake(id), start + ms(u64::from(id) * 16));
        }
        let total: usize = queue.entries.iter().map(|entry| entry.frame.cost()).sum();
        assert!(total <= MAX_QUEUED_BYTES);
        assert_eq!(queue.entries.back().unwrap().frame.id, 59);
        assert_eq!(queue.entries.front().unwrap().frame.id, 0);
    }

    #[test]
    fn errors_are_reported_without_waiting() {
        let start = Instant::now();
        let mut queue = DelayQueue::<Fake>::default();
        queue.take(Duration::from_millis(400), start);
        queue.push(fake(0), start);
        queue.fail(io::Error::other("closed"));
        assert!(matches!(queue.take(Duration::from_millis(400), start), Some(Err(_))));
    }
}
