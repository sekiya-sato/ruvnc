use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use ruvnc::remote::Client;

use super::agent::{Agent, Inbox};
use super::file_mode::{self, Step};
use super::frames::{Frame, FrameStream};
use super::memory;

/// A turn of the viewer loop this long means a menu or dialog held it.
const STALLED_TURN: std::time::Duration = std::time::Duration::from_millis(250);
/// 画面もメッセージも来ないときに、転送の完了などを調べる間隔。
const IDLE_TURN: std::time::Duration = std::time::Duration::from_millis(10);
/// 続けて届く画面やマウスの移動を処理する最短の間隔。CPU を使い切らないため。
const MIN_TURN: std::time::Duration = std::time::Duration::from_millis(4);
/// タイトルの進み具合を書き換える間隔と、知らせを出しておく時間。
const TITLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const NOTICE_TIME: std::time::Duration = std::time::Duration::from_secs(5);

/// 大きい転送を確かめる目安。回線の推定速度でかかる時間を見込む。
fn size_warning(threshold: u64, frame: &Frame) -> ruvnc::platform::windows::SizeWarning {
    ruvnc::platform::windows::SizeWarning {
        threshold,
        kbps: frame.link_kbps,
    }
}
/// Enlarging by this much or more first repeats each pixel (see [`prescale_factor`]).
const PRESCALE_FROM: f64 = 1.2;

/// GDI の拡大 (HALFTONE) は文字がぼやける。1.2 倍以上に拡大するときは、先に画素をそのまま
/// 2〜3 倍に広げてから縮小させる (sharp bilinear)。文字の輪郭が締まる。原寸表示では使わない。
fn prescale_factor(client: (i32, i32), frame: (u16, u16)) -> usize {
    if client.0 <= 0 || client.1 <= 0 || frame.0 == 0 || frame.1 == 0 {
        return 1;
    }
    let scale =
        (f64::from(client.0) / f64::from(frame.0)).min(f64::from(client.1) / f64::from(frame.1));
    if scale < PRESCALE_FROM {
        1
    } else {
        (scale.ceil() as usize).clamp(2, 3)
    }
}

/// 各画素を `factor` x `factor` に広げる。
fn upscale_nearest(source: &[u32], width: usize, factor: usize, out: &mut Vec<u32>) {
    out.clear();
    out.reserve(source.len() * factor * factor);
    let row_length = width * factor;
    for row in source.chunks_exact(width) {
        let start = out.len();
        for &pixel in row {
            out.extend(std::iter::repeat_n(pixel, factor));
        }
        for _ in 1..factor {
            out.extend_from_within(start..start + row_length);
        }
    }
}

/// 今の表示の遅延。音声が鳴る状態でなければ、ファイル転送モードの間、また「再生中のみ」で接続先が
/// メディアを再生していなければ遅らせない。
fn presentation_delay(
    setting: Option<&ruvnc::audio::VideoDelay>,
    audio: Option<&ruvnc::audio::Playback>,
    file_mode: bool,
    auto: &mut ruvnc::audio::AutoDelay,
    gate: &mut ruvnc::audio::MediaGate,
    elapsed: std::time::Duration,
) -> std::time::Duration {
    use ruvnc::audio::DelayChoice;

    let (Some(setting), Some(audio)) = (setting, audio) else {
        return std::time::Duration::ZERO;
    };
    let playing = gate.allows(audio.media_status());
    let latency = audio.latency_ms();
    let waiting = setting.media_only() && !playing && setting.choice() != DelayChoice::Off;
    setting.set_waiting(waiting);
    // 音声の接続前や再接続中は、合わせる相手がない。
    let active = !file_mode && !waiting && latency > 0;
    let ms = match setting.choice() {
        DelayChoice::Auto(bluetooth) if active => {
            auto.follow_with(latency, bluetooth, elapsed)
        }
        DelayChoice::Fixed(ms) if active => {
            auto.reset();
            ms
        }
        _ => {
            auto.reset();
            0
        }
    };
    setting.set_effective_ms(ms);
    std::time::Duration::from_millis(u64::from(ms))
}

/// 開いているダイアログ。表示ループを止めないよう別のスレッドで出し、閉じたら続きを行う。
enum Dialog {
    /// 転送するファイルを選んでいる。
    Transfer(
        ruvnc::platform::windows::DialogTask<
            io::Result<Option<ruvnc::platform::windows::Transfer>>,
        >,
        std::sync::Arc<ruvnc::transfer::FilePeer>,
    ),
    /// ファイル転送モードのコピーや貼り付けを始めてよいか確かめている。
    Clipboard(ruvnc::platform::windows::DialogTask<(io::Result<bool>, file_mode::Clip)>),
    /// サーバ更新を始めてよいか確かめている。
    Update(
        ruvnc::platform::windows::DialogTask<bool>,
        std::sync::Arc<ruvnc::update::UpdatePeer>,
    ),
}

impl Dialog {
    fn is_finished(&self) -> bool {
        match self {
            Self::Transfer(task, _) => task.is_finished(),
            Self::Clipboard(task) => task.is_finished(),
            Self::Update(task, _) => task.is_finished(),
        }
    }
}

pub(super) struct ReconnectTarget(PathBuf);

impl ReconnectTarget {
    pub(super) fn save(target: &str) -> Option<Self> {
        use std::io::Write;

        if target.contains(['"', '\r', '\n']) || target.ends_with('\\') {
            return None;
        }
        let path = std::env::temp_dir().join(format!("ruvnc-reconnect-{}.txt", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .ok()?;
        let marker = Self(path);
        file.write_all(target.as_bytes()).ok()?;
        Some(marker)
    }
}

impl Drop for ReconnectTarget {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) struct ViewerSession<'a> {
    pub(super) host: &'a str,
    pub(super) port: u16,
    /// AI 操作で使う接続名。
    pub(super) connection: &'a str,
    pub(super) title: String,
    pub(super) versions: String,
    pub(super) server_version: String,
    /// この大きさ (バイト) 以上のファイル転送は、始める前に確かめる。
    pub(super) transfer_warn: u64,
    pub(super) view_only: bool,
    pub(super) audio_playback: Option<&'a ruvnc::audio::Playback>,
    /// 音声に合わせて映像の表示を遅らせる初期値。音声を受けるときだけ使う。
    pub(super) video_delay: ruvnc::audio::DelayChoice,
    /// 接続先でメディアを再生している間だけ映像を遅らせる初期値。
    pub(super) video_delay_media_only: bool,
    pub(super) clipboard: bool,
    /// AI 操作 (`ruvnc mcp`) の初期状態。
    pub(super) mcp: bool,
    pub(super) stats: bool,
    pub(super) update_peer: Option<ruvnc::update::UpdatePeer>,
    pub(super) transfer: Option<ruvnc::transfer::FilePeer>,
    /// 前の接続で覚えた設定。
    pub(super) remembered: memory::Settings,
}

pub(super) fn window(
    mut client: Client,
    pixels: Vec<u32>,
    session: ViewerSession<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ViewerSession {
        host,
        port,
        connection,
        title,
        versions,
        server_version,
        transfer_warn,
        view_only,
        audio_playback,
        video_delay,
        video_delay_media_only,
        clipboard,
        mcp,
        stats,
        update_peer,
        transfer,
        remembered,
    } = session;
    use minifb::{ScaleMode, Window, WindowOptions};
    use ruvnc::platform::windows::{
        cursor::RemoteCursor,
        enable_per_monitor_dpi,
        video::Presenter,
        viewer::{
            Command, Controls, MenuItems, enable_smooth_scaling, fit_to_work_area,
            restore_placement, set_application_icon, sync_framebuffer_viewport,
        },
    };
    use std::sync::Arc;
    use std::time::Instant;
    use windows::Win32::{
        Foundation::{HWND, RECT},
        UI::WindowsAndMessaging::GetClientRect,
    };

    let mut current = Frame::snapshot(&client, pixels, 0);
    // minifb retains a raw pointer for WM_PAINT. Keep its last software buffer alive
    // while Direct3D presents and until minifb has accepted the replacement.
    let mut gdi_buffer = current.pixels.clone();
    enable_per_monitor_dpi();
    // Open a provisional window so the monitor and menu can be measured.
    let mut window = Window::new(
        &title,
        usize::from(current.width).min(800),
        usize::from(current.height).min(600),
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )?;
    set_application_icon(&window)?;
    enable_smooth_scaling(&window);
    let mut media_controls = audio_playback.filter(|_| !view_only).and_then(|audio| {
        match audio.attach_media_controls(HWND(window.get_window_handle())) {
            Ok(controls) => Some(controls),
            Err(error) => {
                ruvnc::log_error!("Remote media controls: {error}");
                None
            }
        }
    });
    let remote = client.input_sender();
    let rfb = matches!(client, Client::Rfb(_));
    let inbox = Arc::new(Inbox::new(Arc::new(mcp.into())));
    let sharing = ClipboardSharing::start(&mut client, clipboard, view_only, inbox.clone());
    let agent = Agent::start(
        connection,
        &client,
        view_only,
        inbox,
        sharing.as_ref().map(|sharing| sharing.enabled.clone()),
    )
    .inspect_err(|error| ruvnc::log_error!("AI control unavailable: {error}"))
    .ok();
    let transfer = transfer.filter(|_| !view_only).map(Arc::new);
    let video_delay = audio_playback.map(|_| {
        Arc::new(ruvnc::audio::VideoDelay::new(
            video_delay,
            video_delay_media_only,
        ))
    });
    let mut controls = Controls::install(
        &window,
        current.width,
        current.height,
        !view_only,
        MenuItems {
            updates: update_peer.is_some(),
            file_mode: transfer.is_some(),
            video_delay: video_delay.clone(),
            agent: agent.as_ref().map(|agent| agent.enabled().clone()),
        },
        sharing.as_ref().map(|sharing| sharing.enabled.clone()),
        current.virtual_desktops.clone(),
    )?;
    let traffic = client.traffic();
    let mut cursor = RemoteCursor::install(&window)?;
    cursor.show(current.cursor.clone())?;
    fit_to_work_area(&window, current.width, current.height)?;
    if let Some(placement) = remembered.window {
        restore_placement(&window, placement);
    }
    controls.restore_view(
        remembered.original_size.unwrap_or_default(),
        remembered.topmost.unwrap_or_default(),
    );
    let settings = |controls: &Controls| memory::Settings {
        video_delay: video_delay.as_ref().map(|delay| delay.choice().to_string()),
        video_delay_media_only: video_delay.as_ref().map(|delay| delay.media_only()),
        clipboard: sharing
            .as_ref()
            .map(|sharing| sharing.enabled.load(Ordering::Relaxed)),
        topmost: Some(controls.topmost()),
        original_size: Some(controls.original()),
        window: controls.placement(),
    };
    let mut recorder = memory::Recorder::new(connection, settings(&controls));
    let folders = Arc::new(std::sync::Mutex::new(recorder.folders()));
    // 待つのは FrameStream::wait で行う。minifb の待ちは、受け取った入力を送る前に眠る。
    window.set_target_fps(0);
    sync_framebuffer_viewport(&window);
    window.update_with_buffer(
        &gdi_buffer,
        usize::from(current.width),
        usize::from(current.height),
    )?;

    let shared = agent.as_ref().map(Agent::shared);
    let frames = FrameStream::start(client, shared.clone())?;
    let update_peer = update_peer.map(Arc::new);
    let mut updating = None::<std::thread::JoinHandle<io::Result<()>>>;
    let mut connection_error = None;
    let mut transferring = None::<std::thread::JoinHandle<io::Result<Step>>>;
    let mut dialog = None::<Dialog>;
    // 転送した量と合計 (バイト)。タイトルに進み具合を出す。
    let progress = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut progress_total = 0_u64;
    // 計画を立てている間も「準備中」と出すか。接続先でのコピーは、テキストのコピーでも
    // クリップボードを調べるため出さない。
    let mut preparing = false;
    // ビューアーに落としたファイルを送っているとき、落とした場所 (接続先の座標)。
    let mut drop_at = None::<(u16, u16)>;
    // 落とした場所をクリックした後、Ctrl+V を送る時刻。
    let mut paste_at = None::<Instant>;
    // 接続先でドラッグしているファイルを受け取っている間の状態。
    let mut dragging = None::<Dragging>;
    // 接続先のクリップボードの変更番号。前にコピーしたファイルを受け取り直さないため。
    let baseline = Arc::new(std::sync::atomic::AtomicU32::new(0));
    // タイトルにしばらく添える知らせ。
    let mut notice = None::<(String, Instant)>;
    let mut shown_title = title.clone();
    let mut title_checked = Instant::now();
    let mut sample = Instant::now();
    let mut previous_bytes = traffic.bytes().1;
    let mut sample_draws = 0u64;
    let mut sample_sequence = 0_u64;
    let mut last_turn = Instant::now();
    let mut fps = 0.0;
    let mut updates = 0.0;
    let mut speed = 0.0;
    let mut prescale = 1_usize;
    let mut spare_buffer = Vec::new();
    let mut auto_delay = ruvnc::audio::AutoDelay::default();
    let mut media_gate = ruvnc::audio::MediaGate::default();
    let mut delay_checked = Instant::now();
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let (mut start, mut presented, mut last_sequence) = (Instant::now(), 0_u64, 0_u64);
        let mut stats_bytes = traffic.bytes().1;
        let mut last_viewport = None;
        let mut presenter = None::<Presenter>;
        let mut gpu_failed = false;
        let mut agent_pixels = false;
        // 「再表示」の後は、新しいフレームが来なくても今の画面を描き直す。
        let mut repaint = false;
        let mut turn_started = Instant::now();
        while window.is_open() && !agent.as_ref().is_some_and(Agent::closing) {
            frames.wait(IDLE_TURN);
            std::thread::sleep(MIN_TURN.saturating_sub(turn_started.elapsed()));
            turn_started = Instant::now();
            if let Some(controls) = &mut media_controls
                && let Err(error) = controls.update()
            {
                ruvnc::log_error!("Remote media controls: {error}");
                media_controls = None;
            }
            let delay = presentation_delay(
                video_delay.as_deref(),
                audio_playback,
                controls.file_mode(),
                &mut auto_delay,
                &mut media_gate,
                std::mem::replace(&mut delay_checked, Instant::now()).elapsed(),
            );
            let next = match frames.next_delayed(delay) {
                Some(Ok(image)) => Some(image),
                Some(Err(error)) if updating.is_some() => {
                    connection_error = Some(error);
                    None
                }
                Some(Err(error)) => return Err(error.into()),
                None => None,
            };
            if let Some(image) = &next {
                if (image.width, image.height) != (current.width, current.height) {
                    controls.resize(&remote, image.width, image.height);
                }
                cursor.show(image.cursor.clone())?;
                controls.set_virtual_desktops(image.virtual_desktops.clone());
            }
            let frame = next.as_ref().unwrap_or(&current);
            controls.set_gpu_paint(frame.video.is_some());
            let viewport = controls.update_viewport(&frame.pixels)?;
            sync_framebuffer_viewport(&window);
            let hwnd = HWND(window.get_window_handle());
            let mut client_area = RECT::default();
            unsafe { GetClientRect(hwnd, &mut client_area) }.map_err(io::Error::other)?;
            let factor = if viewport.is_some() {
                1
            } else {
                prescale_factor(
                    (client_area.right, client_area.bottom),
                    (frame.width, frame.height),
                )
            };
            let draw = next.is_some()
                || viewport != last_viewport
                || (frame.video.is_none() && factor != prescale)
                || std::mem::take(&mut repaint)
                || controls.take_paint_request();
            if let Some(video) = &frame.video {
                window.update();
                unsafe { GetClientRect(hwnd, &mut client_area) }.map_err(io::Error::other)?;
                if !gpu_failed && client_area.right > 0 && client_area.bottom > 0 && draw {
                    let size = (client_area.right as u32, client_area.bottom as u32);
                    let [width, height] = [i32::from(frame.width), i32::from(frame.height)];
                    let (source, destination) = viewport.map_or_else(
                        || {
                            let scale = (client_area.right as f64 / width as f64)
                                .min(client_area.bottom as f64 / height as f64);
                            let visible = [
                                (width as f64 * scale) as i32,
                                (height as f64 * scale) as i32,
                            ];
                            let [left, top] = [
                                (client_area.right - visible[0]) / 2,
                                (client_area.bottom - visible[1]) / 2,
                            ];
                            (
                                RECT {
                                    left: 0,
                                    top: 0,
                                    right: width,
                                    bottom: height,
                                },
                                RECT {
                                    left,
                                    top,
                                    right: left + visible[0],
                                    bottom: top + visible[1],
                                },
                            )
                        },
                        |viewport| viewport.video_rectangles(),
                    );
                    let drawn = (|| {
                        if presenter.is_none() {
                            presenter = Some(Presenter::new(hwnd, video, size.0, size.1)?);
                        }
                        presenter
                            .as_mut()
                            .unwrap()
                            .draw(video, size, source, destination)
                    })();
                    match drawn {
                        Ok(()) => {
                            last_viewport = viewport;
                            presented += 1;
                            sample_draws += 1;
                        }
                        Err(error) => {
                            ruvnc::log_error!("GPU video display fallback: {error}");
                            presenter = None;
                            gpu_failed = true;
                            frames.request_gpu_fallback();
                            remote.request_full_update(frame.width, frame.height)?;
                        }
                    }
                }
            } else if draw {
                presenter = None;
                let (width, height) = (usize::from(frame.width), usize::from(frame.height));
                let next_buffer = if factor > 1 {
                    let mut upscaled = std::mem::take(&mut spare_buffer);
                    upscale_nearest(&frame.pixels, width, factor, &mut upscaled);
                    Arc::new(upscaled)
                } else {
                    frame.pixels.clone()
                };
                let previous_buffer = std::mem::replace(&mut gdi_buffer, next_buffer);
                window.update_with_buffer(&gdi_buffer, width * factor, height * factor)?;
                prescale = factor;
                // minifb now paints from the new buffer; reuse the old one's memory.
                if let Ok(buffer) = Arc::try_unwrap(previous_buffer) {
                    spare_buffer = buffer;
                }
                last_viewport = viewport;
                presented += 1;
                sample_draws += 1;
            } else {
                window.update();
            }
            if let Some(image) = next {
                current = image;
            }
            if let Some(shared) = &shared {
                // AI 操作をオンにした直後は、次の更新を待たずに今の画面を渡す。
                shared.offer(&current);
            }
            if !agent_pixels
                && current.video.is_some()
                && let Some(agent) = &agent
                && agent.enabled().load(Ordering::Relaxed)
            {
                // GPU の画面からは画素を取れないので、この接続では通常の方式に切り替える。
                agent_pixels = true;
                ruvnc::log_info!("AI control: switching from GPU video to regular encoding");
                frames.request_gpu_fallback();
                remote.request_full_update(current.width, current.height)?;
            }
            let (sent, received) = traffic.bytes();
            let elapsed = sample.elapsed().as_secs_f64();
            // A menu or dialog holds this loop while frames keep arriving: that time would
            // count as frames not drawn, so the sample starts over instead.
            if last_turn.elapsed() > STALLED_TURN {
                sample = Instant::now();
                sample_draws = 0;
                sample_sequence = current.sequence;
                previous_bytes = received;
            } else if elapsed >= 1.0 {
                fps = sample_draws as f64 / elapsed;
                updates = current.sequence.saturating_sub(sample_sequence) as f64 / elapsed;
                speed = received.saturating_sub(previous_bytes) as f64 * 0.008 / elapsed;
                sample = Instant::now();
                sample_draws = 0;
                sample_sequence = current.sequence;
                previous_bytes = received;
            }
            last_turn = Instant::now();
            if connection_error.is_none()
                && let Err(error) = controls.flush(&remote)
            {
                if updating.is_none() {
                    return Err(error.into());
                }
                connection_error = Some(error);
            }
            if paste_at.is_some_and(|at| Instant::now() >= at) {
                paste_at = None;
                controls.send_paste();
            }
            match controls.take_command() {
                Some(Command::Refresh) => {
                    // 差分ではなく画面全体をサーバーへ求め、手元のウィンドウもすべて描き直す。
                    if connection_error.is_none()
                        && let Err(error) = remote.request_full_update(current.width, current.height)
                    {
                        if updating.is_none() {
                            return Err(error.into());
                        }
                        connection_error = Some(error);
                    }
                    frames.skip_delay();
                    repaint = true;
                    controls.repaint();
                }
                Some(Command::About) => controls.show_info(
                    "ruVNC About",
                    &format!(
                        "ruVNC\nServer {server_version}\nClient {} {}\n\nVNCライクなリモートソフト\n(c) 2026, 2027 Sekiya Sato\nhttps://github.com/sekiya-sato/",
                        env!("CARGO_PKG_VERSION"),
                        env!("RUVNC_BUILD_TIME")
                    ),
                ),
                Some(Command::Status) => {
                    let unmeasured = if rfb { "測定中" } else { "対象外" };
                    let link = current
                        .link_kbps
                        .map_or_else(|| unmeasured.to_owned(), |kbps| format!("{kbps:.0} kbit/s"));
                    let quality = current
                        .quality
                        .map_or_else(|| "可逆".to_owned(), |quality| quality.to_string());
                    let paced = current
                        .paced_rate
                        .map_or_else(|| "制限なし".to_owned(), |rate| format!("{rate:.1} 回/s"));
                    let audio = audio_playback.map_or_else(String::new, |audio| {
                        format!(
                            "\n音声の遅れ  {} ms\n映像遅延  {} ms",
                            audio.latency_ms(),
                            delay.as_millis()
                        )
                    });
                    let protocol = if rfb { "RFB" } else { "Brynhildr" };
                    let status = format!(
                        "サーバー  {host}\nポート  {port}\n接続状態  接続中\n解像度  {} × {}\nエンコード  {}\nJPEG 画質  {quality}\n受信速度  {speed:.1} kbit/s\n回線の推定  {link}\n更新の上限  {paced}\n受信  {updates:.1} 更新/s\n表示  {fps:.1} FPS{audio}\n\n{protocol} 送信  {sent} B\n{protocol} 受信  {received} B\n\n{versions}",
                        current.width, current.height, current.encoding
                    );
                    controls.show_info("ruVNC Status", &status);
                }
                Some(Command::File)
                    if updating.is_none() && transferring.is_none() && dialog.is_none() =>
                {
                    if let Some(peer) = transfer.clone() {
                        let warning = size_warning(transfer_warn, &current);
                        match controls.choose_transfer(peer.clone(), warning, folders.clone()) {
                            Ok(task) => dialog = Some(Dialog::Transfer(task, peer)),
                            Err(error) => controls.show_info("ruVNC File", &error.to_string()),
                        }
                    } else {
                        controls.show_info("ruVNC File", "ファイル転送には相互 TLS、双方の ruVNC 0.2.0 以降とサーバーの --enable-file-transfer (サービス登録時も同じ) が必要です。閲覧専用では転送できません。");
                    }
                }
                Some(Command::Update)
                    if updating.is_none()
                        && transferring.is_none()
                        && dialog.is_none()
                        && let Some(peer) = update_peer.clone() =>
                {
                    match controls.confirm_update() {
                        Ok(task) => dialog = Some(Dialog::Update(task, peer)),
                        Err(error) => controls.show_info("ruVNC", &error.to_string()),
                    }
                }
                Some(Command::Update | Command::File) => {
                    controls.show_info("ruVNC", "処理が終わってからもう一度選択してください。")
                }
                Some(Command::FileMode) => {
                    if controls.file_mode() {
                        controls.set_file_mode(false);
                    } else if updating.is_some() || transferring.is_some() || dialog.is_some() {
                        // サーバーはファイル転送の接続を同時に 1 本しか受けない。
                        controls.show_info("ruVNC", "処理が終わってからもう一度選択してください。");
                    } else if let Some(peer) = transfer.clone() {
                        // 対応するサーバーか確かめ、今のクリップボードを基準にする。
                        progress.store(0, Ordering::Relaxed);
                        progress_total = 0;
                        preparing = false;
                        transferring = Some(std::thread::spawn(move || {
                            Ok(Step::Checked(file_mode::check(&peer)))
                        }));
                    }
                }
                Some(Command::CopyFiles) => {
                    if let Some(peer) = transfer.clone()
                        && updating.is_none()
                        && transferring.is_none()
                        && dialog.is_none()
                    {
                        progress.store(0, Ordering::Relaxed);
                        progress_total = 0;
                        preparing = false;
                        let baseline = baseline.clone();
                        transferring = Some(std::thread::spawn(move || {
                            file_mode::plan_copy(&peer, &baseline)
                        }));
                    }
                }
                Some(command @ (Command::PasteFiles | Command::DropFiles(..))) => {
                    let (files, position) = match command {
                        Command::DropFiles(files, position) => (files, Some(position)),
                        _ => (
                            ruvnc::platform::windows::read_clipboard_files()
                                .map(|(_, files)| files)
                                .unwrap_or_default(),
                            None,
                        ),
                    };
                    match transfer.clone() {
                        _ if files.is_empty() => controls.send_paste(),
                        Some(peer)
                            if updating.is_none() && transferring.is_none() && dialog.is_none() =>
                        {
                            drop_at = position;
                            progress.store(0, Ordering::Relaxed);
                            progress_total = 0;
                            preparing = true;
                            transferring = Some(std::thread::spawn(move || {
                                file_mode::plan_paste(&peer, &files)
                            }));
                        }
                        _ => controls.show_info(
                            "ruVNC File",
                            "前の転送が終わってから、もう一度お試しください。",
                        ),
                    }
                }
                Some(Command::DragOut) => match transfer.clone() {
                    Some(peer)
                        if updating.is_none() && transferring.is_none() && dialog.is_none() =>
                    {
                        progress.store(0, Ordering::Relaxed);
                        progress_total = 0;
                        preparing = false;
                        let (state, worker) =
                            Dragging::start(peer, progress.clone(), transfer_warn);
                        dragging = Some(state);
                        transferring = Some(worker);
                    }
                    _ => controls.end_drag_hold(),
                },
                None => (),
            }
            if let Some(state) = &dragging
                && let Ok(files) = state.found.try_recv()
            {
                // 受け取り窓の上で離すので、接続先では何も起きない。
                controls.take_over_drag();
                controls.flush(&remote)?;
                let hwnd = HWND(window.get_window_handle());
                let dropped = if ruvnc::platform::windows::drag::left_button_down() {
                    state.drag(hwnd, &files, &title, &progress)
                } else {
                    notice = Some((
                        "[ボタンを押したまま、少し待ってから落としてください]".to_owned(),
                        Instant::now(),
                    ));
                    Ok(false)
                };
                match dropped {
                    Ok(true) => {
                        notice = Some((
                            format!("[{} 件を受け取りました]", files.len()),
                            Instant::now(),
                        ))
                    }
                    Ok(false) => state.cancel.notify_one(),
                    Err(error) => {
                        state.cancel.notify_one();
                        controls.show_info("ruVNC File", &error.to_string());
                    }
                }
                // ドラッグ中に書き換えたタイトルを戻す。
                shown_title.clear();
            }
            if transferring
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                let result = transferring
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("file transfer worker stopped"))?;
                if dragging.take().is_some() {
                    controls.end_drag_hold();
                }
                match result {
                    // 取り消したドラッグ。
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                    Ok(Step::Dragged) => (),
                    Ok(Step::Checked(Ok(sequence))) => {
                        baseline.store(sequence, Ordering::Relaxed);
                        controls.set_file_mode(true);
                    }
                    Ok(Step::Checked(Err(error))) => controls.show_info(
                        "ruVNC File",
                        &format!("ファイル転送モードを使えません。\n{error}"),
                    ),
                    Ok(Step::Planned(clip)) => {
                        let warning = size_warning(transfer_warn, &current);
                        let asked = controls.dialog(move |owner| {
                            let answer = ruvnc::platform::windows::confirm_clipboard(
                                owner, &clip.plan, clip.free, warning,
                            );
                            (answer, clip)
                        });
                        match asked {
                            Ok(task) => dialog = Some(Dialog::Clipboard(task)),
                            Err(error) => controls.show_info("ruVNC File", &error.to_string()),
                        }
                    }
                    Ok(Step::Nothing) => (),
                    Ok(Step::Summary(summary)) => controls.show_info("ruVNC File", &summary),
                    Ok(Step::Received(files)) => {
                        match ruvnc::platform::windows::write_clipboard_files(&files) {
                            Ok(()) => {
                                notice = Some((
                                    format!("[{} 件をコピーしました。手元で貼り付けられます]", files.len()),
                                    Instant::now(),
                                ))
                            }
                            Err(error) => controls.show_info(
                                "ruVNC File",
                                &format!("受け取ったファイルをクリップボードに入れられませんでした。\n{error}"),
                            ),
                        }
                    }
                    Ok(Step::Sent(sequence)) => {
                        baseline.store(sequence, Ordering::Relaxed);
                        match drop_at.take() {
                            Some(position) => {
                                controls.click(position);
                                paste_at = Some(Instant::now() + DROP_PASTE_DELAY);
                            }
                            None => controls.send_paste(),
                        }
                        notice = Some(("[接続先へ送りました]".to_owned(), Instant::now()));
                    }
                    Err(error) => {
                        controls.show_info("ruVNC File", &format!("転送に失敗しました。\n{error}"))
                    }
                }
            }
            if dialog.as_ref().is_some_and(Dialog::is_finished) {
                match dialog.take().unwrap() {
                    Dialog::Transfer(task, peer) => {
                        let chosen = task.join()?;
                        recorder.save_folders(&folders);
                        match chosen {
                            Ok(Some(task)) => {
                                progress.store(0, Ordering::Relaxed);
                                progress_total = task.total_bytes();
                                preparing = false;
                                let counter = progress.clone();
                                transferring = Some(std::thread::spawn(move || {
                                    task.run(&peer, counter).map(Step::Summary)
                                }))
                            }
                            Ok(None) => (),
                            Err(error) => controls.show_info("ruVNC File", &error.to_string()),
                        }
                    }
                    Dialog::Clipboard(task) => match task.join()? {
                        (Ok(true), clip) => {
                            if let Some(peer) = transfer.clone() {
                                progress.store(0, Ordering::Relaxed);
                                progress_total = clip.plan.total_bytes();
                                let counter = progress.clone();
                                transferring = Some(std::thread::spawn(move || {
                                    file_mode::run(&peer, clip, counter)
                                }));
                            }
                        }
                        (Ok(false), _) => (),
                        (Err(error), _) => controls.show_info("ruVNC File", &error.to_string()),
                    },
                    Dialog::Update(task, peer) => {
                        if task.join()? {
                            updating = Some(
                                std::thread::Builder::new()
                                    .name("ruvnc-upload-update".into())
                                    .spawn(move || peer.upload())?,
                            );
                        }
                    }
                }
            }
            if title_checked.elapsed() >= TITLE_INTERVAL {
                title_checked = Instant::now();
                recorder.observe(settings(&controls));
                if notice
                    .as_ref()
                    .is_some_and(|(_, since)| since.elapsed() >= NOTICE_TIME)
                {
                    notice = None;
                }
                let next = if transferring.is_some() && (progress_total > 0 || preparing) {
                    format!(
                        "{title}  {}",
                        file_mode::progress_label(progress.load(Ordering::Relaxed), progress_total)
                    )
                } else if let Some((text, _)) = &notice {
                    format!("{title}  {text}")
                } else if agent.as_ref().is_some_and(Agent::active) {
                    format!("{title}  [AI が操作中]")
                } else {
                    title.clone()
                };
                if next != shown_title {
                    window.set_title(&next);
                    shown_title = next;
                }
            }
            if updating.as_ref().is_some_and(|worker| worker.is_finished()) {
                let result = updating
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("update worker stopped"))?;
                controls.show_update_result(&result);
                if result.is_ok() {
                    break;
                }
                if let Some(error) = connection_error.take() {
                    return Err(error.into());
                }
            }
            if stats && start.elapsed().as_secs_f64() >= 2.0 {
                let elapsed = start.elapsed().as_secs_f64();
                ruvnc::log_info!(
                    "RFB {}; {:.1} updates/s, {:.1} draws/s, {:.0} kbit/s, link {}, pace {}, JPEG {}; Raw/CopyRect/ZRLE/Tight/Cursor/Size totals: {:?}",
                    current.encoding,
                    (current.sequence - last_sequence) as f64 / elapsed,
                    presented as f64 / elapsed,
                    received.saturating_sub(stats_bytes) as f64 * 0.008 / elapsed,
                    current
                        .link_kbps
                        .map_or_else(|| "-".to_owned(), |kbps| format!("{kbps:.0} kbit/s")),
                    current
                        .paced_rate
                        .map_or_else(|| "-".to_owned(), |rate| format!("{rate:.1}/s")),
                    current
                        .quality
                        .map_or_else(|| "lossless".to_owned(), |quality| quality.to_string()),
                    current.encodings,
                );
                stats_bytes = received;
                (start, presented, last_sequence) = (Instant::now(), 0, current.sequence);
            }
        }
        Ok(())
    })();
    recorder.finish(settings(&controls));
    controls.release(&remote);
    drop(agent);
    // 離したキーとボタンが届いてから切る。
    remote.wait_sent(std::time::Duration::from_secs(1));
    drop(frames);
    drop(sharing);
    if let Some(transfer) = transferring {
        let _ = transfer.join();
    }
    result
}

/// 接続先でドラッグしているファイルを、手元のドラッグに引き継ぐための状態。
struct Dragging {
    /// 受け取った後のパス。ファイルをドラッグしていれば 1 回届く。
    found: std::sync::mpsc::Receiver<Vec<PathBuf>>,
    /// 受信の結果。終わるまでは空。
    outcome: std::sync::Arc<std::sync::OnceLock<bool>>,
    total: std::sync::Arc<std::sync::atomic::AtomicU64>,
    cancel: std::sync::Arc<tokio::sync::Notify>,
}

impl Dragging {
    fn start(
        peer: std::sync::Arc<ruvnc::transfer::FilePeer>,
        progress: std::sync::Arc<std::sync::atomic::AtomicU64>,
        threshold: u64,
    ) -> (Self, std::thread::JoinHandle<io::Result<Step>>) {
        let (sender, found) = std::sync::mpsc::channel();
        let state = Self {
            found,
            outcome: std::sync::Arc::default(),
            total: std::sync::Arc::default(),
            cancel: std::sync::Arc::default(),
        };
        let (outcome, total, cancel) = (
            state.outcome.clone(),
            state.total.clone(),
            state.cancel.clone(),
        );
        let worker = std::thread::spawn(move || {
            let result =
                file_mode::receive_drag(&peer, &sender, progress, &total, cancel, threshold);
            let _ = outcome.set(result.is_ok());
            result
        });
        (state, worker)
    }

    /// 手元でドラッグする。離した後、受信が終わるまでタイトルに進み具合を出して待つ。
    fn drag(
        &self,
        viewer: windows::Win32::Foundation::HWND,
        files: &[PathBuf],
        title: &str,
        progress: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> io::Result<bool> {
        use ruvnc::platform::windows::drag;
        let (outcome, total) = (self.outcome.clone(), self.total.clone());
        let (title, progress) = (title.to_owned(), progress.clone());
        let shown = std::cell::RefCell::new(String::new());
        drag::drag_files(viewer, files, move || {
            let finished = outcome.get().copied();
            let next = match finished {
                Some(_) => title.clone(),
                None => format!(
                    "{title}  {}",
                    file_mode::progress_label(
                        progress.load(Ordering::Relaxed),
                        total.load(Ordering::Relaxed)
                    )
                ),
            };
            if *shown.borrow() != next {
                drag::set_title(viewer, &next);
                *shown.borrow_mut() = next;
            }
            finished
        })
    }
}

/// 落とした場所をクリックしてから Ctrl+V を送るまでの間。接続先のウィンドウが前面に出るのを待つ。
const DROP_PASTE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// ビューアーのクリップボード共有。ローカルの変更をサーバーへ送り、サーバーのテキストを設定する。
/// 共有をオフにしている間は送受信とも止める。閲覧専用では受信だけ行う。
struct ClipboardSharing {
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hub: std::sync::Arc<ruvnc::platform::windows::ClipboardHub>,
    id: u64,
    sender: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardSharing {
    fn start(
        client: &mut Client,
        enabled: bool,
        view_only: bool,
        inbox: std::sync::Arc<Inbox>,
    ) -> Option<Self> {
        use ruvnc::rfb::LocalClipboard;
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering, mpsc};
        use std::time::Duration;

        let link = client.clipboard_link()?;
        let hub = ruvnc::platform::windows::clipboard_hub()?;
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (wake, woken) = mpsc::sync_channel(1);
        let id = hub.attach(Box::new(move || {
            let _ = wake.try_send(());
        }));
        let (receiving, local) = (enabled.clone(), hub.clone());
        client.on_clipboard(move |text| {
            if receiving.load(Ordering::Relaxed) {
                inbox.receive(&text);
                local.set_text(id, text);
            }
        });
        let (sending, local) = (enabled.clone(), hub.clone());
        // 監視スレッドを止めないよう、送信は別のスレッドで行う。接続した時点のテキストは送らず
        // (サーバーのクリップボードを上書きしない)、次のコピーから送る。
        // メニューで Off から On に戻したときだけ、その時点のテキストを送る。
        let sender = (!view_only).then(|| {
            std::thread::spawn(move || {
                let mut was_enabled = sending.load(Ordering::Relaxed);
                loop {
                    let woke = match woken.recv_timeout(Duration::from_millis(250)) {
                        Ok(()) => true,
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let now_enabled = sending.load(Ordering::Relaxed);
                    let result = if now_enabled && (woke || !was_enabled) {
                        link.send(local.text())
                    } else if !now_enabled && was_enabled {
                        link.send(None)
                    } else {
                        Ok(())
                    };
                    if result.is_err() {
                        break;
                    }
                    was_enabled = now_enabled;
                }
            })
        });
        Some(Self {
            enabled,
            hub,
            id,
            sender,
        })
    }
}

impl Drop for ClipboardSharing {
    fn drop(&mut self) {
        use ruvnc::rfb::LocalClipboard;
        // 監視をやめると送信スレッドの待ち受けが切れて終わる。
        self.hub.detach(self.id);
        if let Some(sender) = self.sender.take() {
            let _ = sender.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{prescale_factor, upscale_nearest};

    #[test]
    fn enlargement_repeats_pixels_first() {
        assert_eq!(prescale_factor((1152, 864), (1152, 864)), 1);
        assert_eq!(prescale_factor((1300, 1000), (1152, 864)), 1);
        // 1152x864 を最大化した 2560x1380 に表示する (約 1.6 倍)。
        assert_eq!(prescale_factor((2560, 1380), (1152, 864)), 2);
        assert_eq!(prescale_factor((3840, 2100), (1152, 864)), 3);
        assert_eq!(prescale_factor((0, 0), (1152, 864)), 1);
    }

    #[test]
    fn upscale_repeats_rows_and_columns() {
        let mut out = Vec::new();
        upscale_nearest(&[1, 2, 3, 4], 2, 2, &mut out);
        assert_eq!(out, [1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
    }
}
