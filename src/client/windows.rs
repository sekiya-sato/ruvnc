use std::io;
use std::path::PathBuf;

use ruvnc::rfb::Client;

use super::frames::{Frame, FrameStream};

/// A turn of the viewer loop this long means a menu or dialog held it.
const STALLED_TURN: std::time::Duration = std::time::Duration::from_millis(250);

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
    pub(super) versions: String,
    pub(super) server_version: String,
    pub(super) view_only: bool,
    pub(super) audio_playback: Option<&'a ruvnc::audio::Playback>,
    pub(super) clipboard: bool,
    pub(super) stats: bool,
    pub(super) update_peer: Option<ruvnc::update::UpdatePeer>,
    pub(super) transfer: Option<ruvnc::transfer::FilePeer>,
}

pub(super) fn window(
    mut client: Client,
    pixels: Vec<u32>,
    session: ViewerSession<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ViewerSession {
        host,
        port,
        versions,
        server_version,
        view_only,
        audio_playback,
        clipboard,
        stats,
        update_peer,
        transfer,
    } = session;
    use minifb::{ScaleMode, Window, WindowOptions};
    use ruvnc::platform::windows::{
        cursor::RemoteCursor,
        enable_per_monitor_dpi,
        video::Presenter,
        viewer::{
            Command, Controls, enable_smooth_scaling, fit_to_work_area, set_application_icon,
            sync_framebuffer_viewport,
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
        &versions,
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
    let sharing = ClipboardSharing::start(&mut client, clipboard, view_only);
    let mut controls = Controls::install(
        &window,
        current.width,
        current.height,
        !view_only,
        update_peer.is_some(),
        sharing.as_ref().map(|sharing| sharing.enabled.clone()),
        current.virtual_desktops.clone(),
    )?;
    let traffic = client.traffic();
    let mut cursor = RemoteCursor::install(&window)?;
    cursor.show(current.cursor.clone())?;
    fit_to_work_area(&window, current.width, current.height)?;
    window.set_target_fps(60);
    sync_framebuffer_viewport(&window);
    window.update_with_buffer(
        &gdi_buffer,
        usize::from(current.width),
        usize::from(current.height),
    )?;

    let frames = FrameStream::start(client)?;
    let update_peer = update_peer.map(Arc::new);
    let mut updating = None::<std::thread::JoinHandle<io::Result<()>>>;
    let mut connection_error = None;
    let transfer = transfer.filter(|_| !view_only).map(Arc::new);
    let mut transferring = None::<std::thread::JoinHandle<io::Result<String>>>;
    let mut sample = Instant::now();
    let mut previous_bytes = traffic.bytes().1;
    let mut sample_draws = 0u64;
    let mut sample_sequence = 0_u64;
    let mut last_turn = Instant::now();
    let mut fps = 0.0;
    let mut updates = 0.0;
    let mut speed = 0.0;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let (mut start, mut presented, mut last_sequence) = (Instant::now(), 0_u64, 0_u64);
        let mut stats_bytes = traffic.bytes().1;
        let mut last_viewport = None;
        let mut presenter = None::<Presenter>;
        let mut gpu_failed = false;
        // 「再表示」の後は、新しいフレームが来なくても今の画面を描き直す。
        let mut repaint = false;
        while window.is_open() {
            if let Some(controls) = &mut media_controls
                && let Err(error) = controls.update()
            {
                ruvnc::log_error!("Remote media controls: {error}");
                media_controls = None;
            }
            let next = match frames.next() {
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
            let draw = next.is_some()
                || viewport != last_viewport
                || std::mem::take(&mut repaint)
                || controls.take_paint_request();
            if let Some(video) = &frame.video {
                window.update();
                let hwnd = HWND(window.get_window_handle());
                let mut client_area = RECT::default();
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
                let previous_buffer = std::mem::replace(&mut gdi_buffer, frame.pixels.clone());
                window.update_with_buffer(
                    &gdi_buffer,
                    usize::from(frame.width),
                    usize::from(frame.height),
                )?;
                drop(previous_buffer);
                last_viewport = viewport;
                presented += 1;
                sample_draws += 1;
            } else {
                window.update();
            }
            if let Some(image) = next {
                current = image;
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
                    let link = current
                        .link_kbps
                        .map_or_else(|| "測定中".to_owned(), |kbps| format!("{kbps:.0} kbit/s"));
                    let quality = current
                        .quality
                        .map_or_else(|| "可逆".to_owned(), |quality| quality.to_string());
                    let status = format!(
                        "サーバー  {host}\nポート  {port}\n接続状態  接続中\n解像度  {} × {}\nエンコード  {}\nJPEG 画質  {quality}\n受信速度  {speed:.1} kbit/s\n回線の推定  {link}\n受信  {updates:.1} 更新/s\n表示  {fps:.1} FPS\n\nRFB 送信  {sent} B\nRFB 受信  {received} B\n\n{versions}",
                        current.width, current.height, current.encoding
                    );
                    controls.show_info("ruVNC Status", &status);
                }
                Some(Command::File) if updating.is_none() && transferring.is_none() => {
                    if let Some(peer) = transfer.clone() {
                        match controls.choose_transfer(&peer) {
                            Ok(Some(task)) => {
                                transferring = Some(std::thread::spawn(move || task.run(&peer)))
                            }
                            Ok(None) => (),
                            Err(error) => controls.show_info("ruVNC File", &error.to_string()),
                        }
                    } else {
                        controls.show_info("ruVNC File", "ファイル転送には相互 TLS、双方の ruVNC 0.2.0 以降とサーバーの --enable-file-transfer (サービス登録時も同じ) が必要です。閲覧専用では転送できません。");
                    }
                }
                Some(Command::Update)
                    if updating.is_none()
                        && transferring.is_none()
                        && let Some(peer) = update_peer.clone()
                        && controls.confirm_update() =>
                {
                    updating = Some(
                        std::thread::Builder::new()
                            .name("ruvnc-upload-update".into())
                            .spawn(move || peer.upload())?,
                    );
                }
                Some(Command::Update | Command::File) => {
                    controls.show_info("ruVNC", "処理が終わってからもう一度選択してください。")
                }
                None => (),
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
                match result {
                    Ok(summary) => controls.show_info("ruVNC File", &summary),
                    Err(error) => {
                        controls.show_info("ruVNC File", &format!("転送に失敗しました。\n{error}"))
                    }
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
                    "RFB {}; {:.1} updates/s, {:.1} draws/s, {:.0} kbit/s, link {}, JPEG {}; Raw/CopyRect/ZRLE/Tight/Cursor/Size totals: {:?}",
                    current.encoding,
                    (current.sequence - last_sequence) as f64 / elapsed,
                    presented as f64 / elapsed,
                    received.saturating_sub(stats_bytes) as f64 * 0.008 / elapsed,
                    current
                        .link_kbps
                        .map_or_else(|| "-".to_owned(), |kbps| format!("{kbps:.0} kbit/s")),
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
    controls.release(&remote);
    drop(frames);
    drop(sharing);
    if let Some(transfer) = transferring {
        let _ = transfer.join();
    }
    result
}

/// ビューアーのクリップボード共有。ローカルの変更をサーバーへ送り、サーバーのテキストを設定する。
/// 共有をオフにしている間は送受信とも止める。閲覧専用では受信だけ行う。
struct ClipboardSharing {
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hub: std::sync::Arc<ruvnc::platform::windows::ClipboardHub>,
    id: u64,
    sender: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardSharing {
    fn start(client: &mut Client, enabled: bool, view_only: bool) -> Option<Self> {
        use ruvnc::rfb::LocalClipboard;
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering, mpsc};
        use std::time::Duration;

        let hub = ruvnc::platform::windows::clipboard_hub()?;
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (wake, woken) = mpsc::sync_channel(1);
        let id = hub.attach(Box::new(move || {
            let _ = wake.try_send(());
        }));
        let (receiving, local) = (enabled.clone(), hub.clone());
        client.on_clipboard(move |text| {
            if receiving.load(Ordering::Relaxed) {
                local.set_text(id, text);
            }
        });
        let link = client.clipboard_link();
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
