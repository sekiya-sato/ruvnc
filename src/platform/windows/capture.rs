use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{E_ACCESSDENIED, HMODULE, RECT},
    Graphics::{
        Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
        Direct3D11::*,
        Dxgi::{Common::*, *},
        Gdi::{GetMonitorInfoW, MONITORINFO},
    },
};
use windows::core::Interface;

use crate::rfb::{
    CursorShape, Damage, Desktop, Input, MAX_CURSOR_SIDE, MoveRect, Rect, framebuffer_area,
};

use super::gdi;
use super::input::{Injector, KEEP_AWAKE, wake_display, wake_monitor};

fn desktop_access_lost(error: &windows::core::Error) -> bool {
    matches!(error.code(), DXGI_ERROR_ACCESS_LOST | E_ACCESSDENIED)
}

/// UAC、ロック画面、画面の切り替え中など、一時的に画面を取得できないエラーか。
pub(super) fn is_desktop_access_lost(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<windows::core::Error>())
        .is_some_and(desktop_access_lost)
}

/// 画面を複製せずに、取得対象の画面サイズだけを返す。
pub(super) fn output_bounds(display: Option<u32>) -> io::Result<RECT> {
    Ok(select_output(display)?.2.DesktopCoordinates)
}

pub(super) fn output_size(display: Option<u32>) -> io::Result<(u16, u16)> {
    let bounds = output_bounds(display)?;
    let width = u16::try_from(bounds.right - bounds.left).map_err(io::Error::other)?;
    let height = u16::try_from(bounds.bottom - bounds.top).map_err(io::Error::other)?;
    framebuffer_area(width, height)?;
    Ok((width, height))
}

fn is_black(pixels: &[u32]) -> bool {
    !pixels.is_empty() && pixels.iter().all(|&pixel| pixel == 0)
}

pub struct Capture {
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    staging: ID3D11Texture2D,
    source_width: usize,
    source_height: usize,
    width: u16,
    height: u16,
    rotation: DXGI_MODE_ROTATION,
    pixels: Vec<u32>,
    video_bitrate: Option<u32>,
    video_frame: Option<super::video::CaptureFrame>,
    gpu_only: bool,
    damage: Option<Damage>,
    desktops: super::DesktopList,
    cursor: Option<Arc<CursorShape>>,
    pointer_shape: Option<Arc<CursorShape>>,
    cursor_visible: bool,
    view_only: bool,
    allow_sas: bool,
    display: Option<u32>,
    recovery: Option<(Instant, Instant)>,
    /// 開き直しでアクセスを拒否され始めた時刻。
    denied: Option<Instant>,
    injector: Option<Injector>,
    /// 直前の入力を Windows が拒否した。ログを繰り返さないために使う。
    input_rejected: bool,
    /// 画面の複製を作った時刻。作り直した直後の再表示では作り直さない。
    opened: Instant,
    /// 取り込む範囲 (デスクトップ座標)。
    bounds: RECT,
    /// 今の複製から DXGI の画像が届いた。
    received: bool,
    /// 画像が届かないため、モニターの点灯を試した。
    woke: bool,
    /// DXGI の画像が使えず、GDI で取り込んでいる。
    gdi: Option<Gdi>,
    /// DXGI が変化を知らせない間の確認。次に確かめる時刻と、前回 GDI で読んだ画像。
    idle: (Instant, Vec<u32>),
    /// DXGI の真っ黒な画像を、次に GDI と比べる時刻。
    next_black_check: Instant,
}

/// GDI での取り込みの状態。
struct Gdi {
    /// 次に取り込む時刻。
    next: Instant,
    /// 次に DXGI の複製を作り直す時刻。
    reopen: Instant,
    /// 直前の取り込みに失敗した。ログを繰り返さないために使う。
    failed: bool,
}

/// 接続時に画面を取り込めるようになるまで待つ時間。
const CONNECT_WAIT: Duration = Duration::from_secs(8);
/// 点灯を試してもこの間複製を開けなければ、GDI で取り込む。
pub(super) const GDI_OPEN_WAIT: Duration = Duration::from_secs(2);
/// 複製を開いてもこの間画像が届かなければ、モニターを点灯させる。正常なら最初の画像はすぐ届く。
const FIRST_FRAME_WAKE: Duration = Duration::from_millis(400);
/// 複製を開いてもこの間画像が届かなければ、GDI で取り込む。
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(1);
/// GDI で取り込む最短の間隔。毎回画面全体を読むため、DXGI より間を空ける。
const GDI_INTERVAL: Duration = Duration::from_millis(66);
/// GDI で取り込んでいる間、DXGI の複製を作り直して復帰を試す間隔。
const GDI_REOPEN: Duration = Duration::from_secs(10);
/// DXGI が変化を知らせない間、画面が本当に止まっているかを GDI で確かめる間隔。
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// DXGI の真っ黒な画像を GDI と比べる最短の間隔。
const BLACK_CHECK: Duration = Duration::from_secs(1);
/// 再表示で画面の複製を作り直す最短の間隔。
const RESYNC_INTERVAL: Duration = Duration::from_secs(1);
/// 作り直した複製から最初の画像が届くまで待つ時間。
const RESYNC_WAIT: Duration = Duration::from_millis(700);

impl Capture {
    /// クライアントの接続時に開く。モニターが消灯中で取り込めなければ点灯させて待つ。
    ///
    /// 省電力で消えた画面は DXGI で複製できないことがあり、そのままでは接続が失敗する。
    /// `stop_on_access_lost` が真なら、UAC やロック画面で取り込めないときはすぐに返す。
    pub(super) fn open_waking(
        view_only: bool,
        allow_sas: bool,
        display: Option<u32>,
        stop_on_access_lost: bool,
    ) -> io::Result<Self> {
        let started = Instant::now();
        let mut woke = false;
        loop {
            let error = match Self::open(view_only, allow_sas, display) {
                Ok(capture) => {
                    crate::log_info!(
                        "screen capture opened: {}x{} after {:.1}s",
                        capture.width,
                        capture.height,
                        started.elapsed().as_secs_f64()
                    );
                    return Ok(capture);
                }
                Err(error) => error,
            };
            if stop_on_access_lost && is_desktop_access_lost(&error) {
                return Err(error);
            }
            if started.elapsed() >= GDI_OPEN_WAIT
                && !is_desktop_access_lost(&error)
                && let Ok(capture) = Self::open_gdi(view_only, allow_sas, display, &error)
            {
                return Ok(capture);
            }
            if started.elapsed() >= CONNECT_WAIT {
                crate::log_error!("screen capture could not be opened: {error}");
                return Err(error);
            }
            if !woke {
                crate::log_info!("screen capture unavailable ({error}); waking the monitor");
                woke = true;
            }
            wake_monitor();
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// クライアント接続用。消灯中のモニターを起こしてから開く。
    pub fn open_for_client(
        view_only: bool,
        allow_sas: bool,
        display: Option<u32>,
    ) -> io::Result<Self> {
        Self::open_waking(view_only, allow_sas, display, false)
    }

    pub fn open(view_only: bool, allow_sas: bool, display: Option<u32>) -> io::Result<Self> {
        Self::create(view_only, allow_sas, display, true)
    }

    /// DXGI の複製を開けないときに、GDI だけで始める。複製は取り込みながら開き直しを試す。
    ///
    /// アクセス拒否は UAC やロック画面への切り替え中にも起きる。そのときの GDI は黒い画像を
    /// 返すことがあるため、最後の画面を黒で消さないよう、画像が見えるときだけ始める。
    pub(super) fn open_gdi(
        view_only: bool,
        allow_sas: bool,
        display: Option<u32>,
        error: &io::Error,
    ) -> io::Result<Self> {
        let mut capture = Self::create(view_only, allow_sas, display, false)?;
        let pixels = gdi::grab(capture.bounds)?;
        if is_desktop_access_lost(error) && is_black(&pixels) {
            return Err(io::Error::other("GDI returned a black image"));
        }
        capture.start_gdi(&format!("DXGI capture is unavailable ({error})"));
        Ok(capture)
    }

    fn create(
        view_only: bool,
        allow_sas: bool,
        display: Option<u32>,
        duplicate: bool,
    ) -> io::Result<Self> {
        let (adapter, output, desc) = select_output(display)?;
        let bounds = desc.DesktopCoordinates;
        let width = u16::try_from(bounds.right - bounds.left).map_err(io::Error::other)?;
        let height = u16::try_from(bounds.bottom - bounds.top).map_err(io::Error::other)?;
        framebuffer_area(width, height)?;

        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(io::Error::other)?;
        let device = device.ok_or_else(|| io::Error::other("missing D3D11 device"))?;
        let context = context.ok_or_else(|| io::Error::other("missing D3D11 context"))?;
        let output: IDXGIOutput1 = output.cast().map_err(io::Error::other)?;
        let duplication = duplicate
            .then(|| unsafe { output.DuplicateOutput(&device) })
            .transpose()
            .map_err(io::Error::other)?;

        let (source_width, source_height) = if matches!(
            desc.Rotation,
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
        ) {
            (height, width)
        } else {
            (width, height)
        };
        let mut staging = None;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: u32::from(source_width),
            Height: u32::from(source_height),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(io::Error::other)?;

        Ok(Self {
            context,
            duplication,
            staging: staging.ok_or_else(|| io::Error::other("missing staging texture"))?,
            source_width: usize::from(source_width),
            source_height: usize::from(source_height),
            width,
            height,
            rotation: desc.Rotation,
            pixels: Vec::new(),
            video_bitrate: None,
            video_frame: None,
            gpu_only: false,
            damage: None,
            desktops: super::DesktopList::default(),
            cursor: None,
            pointer_shape: None,
            cursor_visible: false,
            view_only,
            allow_sas,
            display,
            recovery: None,
            denied: None,
            input_rejected: false,
            opened: Instant::now(),
            bounds,
            received: false,
            woke: false,
            gdi: None,
            idle: (Instant::now() + IDLE_CHECK, Vec::new()),
            next_black_check: Instant::now(),
            injector: (!view_only)
                .then(|| Injector::new(bounds, allow_sas))
                .transpose()?,
        })
    }

    pub fn set_video_bitrate(&mut self, bitrate: Option<u32>) {
        self.video_bitrate = bitrate;
    }

    fn active_duplication(&self) -> &IDXGIOutputDuplication {
        self.duplication
            .as_ref()
            .expect("active capture owns desktop duplication")
    }

    fn collect_damage(&self, metadata_size: u32) -> Option<Damage> {
        if self.pixels.is_empty()
            || metadata_size == 0
            || metadata_size > 256 * 1024
            || !matches!(
                self.rotation,
                DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
            )
        {
            return None;
        }

        let mut moved = vec![
            DXGI_OUTDUPL_MOVE_RECT::default();
            (metadata_size as usize).div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
        ];
        let mut dirty = vec![RECT::default(); (metadata_size as usize).div_ceil(size_of::<RECT>())];
        let mut move_bytes = 0;
        let mut dirty_bytes = 0;
        unsafe {
            self.active_duplication()
                .GetFrameMoveRects(metadata_size, moved.as_mut_ptr(), &mut move_bytes)
                .ok()?;
            self.active_duplication()
                .GetFrameDirtyRects(metadata_size, dirty.as_mut_ptr(), &mut dirty_bytes)
                .ok()?;
        }
        let rectangle = |bounds: RECT| -> Option<Rect> {
            let (x, y) = (
                u16::try_from(bounds.left).ok()?,
                u16::try_from(bounds.top).ok()?,
            );
            let (right, bottom) = (
                u16::try_from(bounds.right).ok()?,
                u16::try_from(bounds.bottom).ok()?,
            );
            (right > x && bottom > y && right <= self.width && bottom <= self.height).then(|| {
                Rect {
                    x,
                    y,
                    width: right - x,
                    height: bottom - y,
                }
            })
        };
        let rectangles = dirty
            .get(..dirty_bytes as usize / size_of::<RECT>())?
            .iter()
            .map(|bounds| rectangle(*bounds))
            .collect::<Option<Vec<_>>>()?;
        let moves = moved
            .get(..move_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>())?
            .iter()
            .map(|entry| {
                Some(MoveRect {
                    source_x: u16::try_from(entry.SourcePoint.x).ok()?,
                    source_y: u16::try_from(entry.SourcePoint.y).ok()?,
                    destination: rectangle(entry.DestinationRect)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let area = rectangles.iter().map(|r| r.area()).sum::<usize>()
            + moves.iter().map(|r| r.destination.area()).sum::<usize>();
        if area == 0
            || area >= usize::from(self.width) * usize::from(self.height) * 3 / 4
            || rectangles.len() + moves.len() > 64
        {
            return None;
        }
        Some(Damage { rectangles, moves })
    }

    fn update_cursor(&mut self, frame: DXGI_OUTDUPL_FRAME_INFO) {
        let was_visible = self.cursor_visible;
        if frame.LastMouseUpdateTime != 0 {
            self.cursor_visible = frame.PointerPosition.Visible.as_bool();
        }
        let mut changed = false;
        if frame.PointerShapeBufferSize != 0 && frame.PointerShapeBufferSize <= 1024 * 1024 {
            let mut bytes = vec![0; frame.PointerShapeBufferSize as usize];
            let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut used = 0;
            let result = unsafe {
                self.active_duplication().GetFramePointerShape(
                    frame.PointerShapeBufferSize,
                    bytes.as_mut_ptr().cast(),
                    &mut used,
                    &mut info,
                )
            };
            if result.is_ok()
                && let Some(bytes) = bytes.get(..used as usize)
                && let Some(shape) = decode_cursor(info, bytes)
            {
                self.pointer_shape = Some(Arc::new(shape));
                changed = true;
            }
        }
        if was_visible != self.cursor_visible || (self.cursor_visible && changed) {
            self.cursor = if self.cursor_visible {
                self.pointer_shape.clone()
            } else {
                Some(Arc::new(CursorShape::hidden()))
            };
        }
    }

    fn reopen(&mut self) -> io::Result<bool> {
        let now = Instant::now();
        let (started, next_try) = self.recovery.get_or_insert((now, now));
        if now < *next_try {
            return Ok(false);
        }
        *next_try = now + Duration::from_millis(50);
        let started_at = *started;
        match Self::open(self.view_only, self.allow_sas, self.display) {
            Ok(mut new) => {
                new.video_bitrate = self.video_bitrate;
                new.gpu_only = self.gpu_only;
                crate::log_info!(
                    "screen capture reopened: {}x{} after {:.1}s",
                    new.width,
                    new.height,
                    now.duration_since(started_at).as_secs_f64()
                );
                *self = new;
                Ok(false)
            }
            Err(error) if is_desktop_access_lost(&error) => {
                // UAC and the lock screen can temporarily make the output inaccessible.
                // Keep the RFB request pending and retry at a lower rate.
                *started = now;
                *next_try = now + Duration::from_millis(250);
                // 画面が見えているのに拒否され続けることもある。GDI で読めればそれを送る。
                let denied = *self.denied.get_or_insert(now);
                if now.duration_since(denied) >= GDI_OPEN_WAIT
                    && let Ok(mut new) =
                        Self::open_gdi(self.view_only, self.allow_sas, self.display, &error)
                {
                    new.video_bitrate = self.video_bitrate;
                    new.gpu_only = self.gpu_only;
                    *self = new;
                }
                Ok(false)
            }
            Err(error) => {
                self.denied = None;
                let waited = now.duration_since(started_at);
                if waited >= GDI_OPEN_WAIT
                    && let Ok(mut new) =
                        Self::open_gdi(self.view_only, self.allow_sas, self.display, &error)
                {
                    new.video_bitrate = self.video_bitrate;
                    new.gpu_only = self.gpu_only;
                    *self = new;
                    return Ok(false);
                }
                if waited >= CONNECT_WAIT {
                    return Err(error);
                }
                // モニターの消灯や構成の変更が落ち着くまで待つ。長引くときは点灯させる。
                if waited >= FIRST_FRAME_WAKE {
                    *next_try = now + Duration::from_millis(250);
                    wake_monitor();
                }
                Ok(false)
            }
        }
    }

    /// 画面の複製 (Desktop Duplication) を作り直し、最初の画像で画面全体を取り込み直す。
    ///
    /// 普段は DXGI が知らせる変更範囲だけを写す。その知らせが漏れたり、変更を取りこぼしたり
    /// すると古い画像が残る。作り直した複製の最初のフレームは画面全体を含むため、それで
    /// 置き換える。作り直せないときは今の画像を残し、開き直しを続ける。
    pub(super) fn resync(&mut self) -> bool {
        if let Some(gdi) = &mut self.gdi {
            // DXGI の画像は届かないので、GDI で読み直す。
            gdi.next = Instant::now();
            return self.poll_gdi();
        }
        if self.recovery.is_some()
            || self.duplication.is_none()
            || self.opened.elapsed() < RESYNC_INTERVAL
        {
            return false;
        }
        let previous = std::mem::take(&mut self.pixels);
        // 同じ出力の複製は同時に一つしか作れないため、先に古い複製を手放す。
        self.duplication = None;
        let mut fresh = match Self::open(self.view_only, self.allow_sas, self.display) {
            Ok(fresh) => fresh,
            Err(error) => {
                crate::log_error!("resync: screen capture unavailable: {error}");
                self.pixels = previous;
                self.recovery = Some((Instant::now(), Instant::now()));
                return false;
            }
        };
        // 押したままのキーとボタンを引き継ぐ。カーソルは次の変更まで今の形を使う。
        if self.injector.is_some() {
            fresh.injector = self.injector.take();
        }
        fresh.cursor = self.cursor.take();
        fresh.pointer_shape = self.pointer_shape.take();
        fresh.cursor_visible = self.cursor_visible;
        fresh.input_rejected = self.input_rejected;
        fresh.video_bitrate = self.video_bitrate;
        fresh.gpu_only = self.gpu_only;
        *self = fresh;

        let deadline = Instant::now() + RESYNC_WAIT;
        loop {
            match self.refresh() {
                Ok(true) if !self.pixels.is_empty() || self.video_frame.is_some() => return true,
                Ok(_) if self.recovery.is_some() => break,
                Ok(_) => (),
                Err(error) => {
                    crate::log_error!("resync: screen capture failed: {error}");
                    self.duplication = None;
                    self.recovery = Some((Instant::now(), Instant::now()));
                    break;
                }
            }
            if Instant::now() >= deadline {
                crate::log_error!("resync: no desktop image yet; keeping the previous one");
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.pixels.is_empty()
            && previous.len() == usize::from(self.width) * usize::from(self.height)
        {
            self.pixels = previous;
        }
        false
    }

    fn reset_duplication(&mut self) -> io::Result<bool> {
        // 入力は残す。消灯やロックで取り込めない間も、操作で画面を起こせるようにする。
        self.duplication = None;
        self.pixels.clear();
        self.video_frame = None;
        self.reopen()
    }

    fn start_gdi(&mut self, reason: &str) {
        crate::log_error!("{reason}; capturing with GDI until DXGI recovers");
        let now = Instant::now();
        self.idle.1 = Vec::new();
        self.video_frame = None;
        self.gdi = Some(Gdi {
            next: now,
            reopen: now + GDI_REOPEN,
            failed: false,
        });
    }

    /// DXGI から新しい画像が届かなかったときの処理。
    ///
    /// モニターがない、消えているなどの理由で、エラーにならないまま画像が届かないことがある。
    /// そのままではビューアーが最初の画像を待ち続けるため、点灯を試してから GDI に切り替える。
    fn without_frame(&mut self) -> bool {
        if self.gdi.is_none() {
            if self.received {
                self.check_idle();
            } else {
                let waited = self.opened.elapsed();
                if waited >= FIRST_FRAME_WAKE && !self.woke {
                    crate::log_info!("no desktop image from DXGI yet; waking the monitor");
                    self.woke = true;
                    wake_monitor();
                }
                if waited >= FIRST_FRAME_WAIT {
                    self.start_gdi("DXGI returned no desktop image");
                }
            }
        }
        self.gdi.is_some() && self.poll_gdi()
    }

    /// 画面が変わっているのに DXGI が知らせてこなければ、GDI に切り替える。
    /// 色の扱いが違うことがあるため、DXGI の画像とではなく GDI の画像どうしを比べる。
    fn check_idle(&mut self) {
        let now = Instant::now();
        if now < self.idle.0 {
            return;
        }
        self.idle.0 = now + IDLE_CHECK;
        let Ok(pixels) = gdi::grab(self.bounds) else {
            return;
        };
        if is_black(&self.pixels) && !is_black(&pixels) {
            // 黒い画像を最後に DXGI が止まった。静止画面では GDI どうしの差も出ない。
            self.start_gdi("DXGI stopped after a black image");
        } else if !self.idle.1.is_empty() && self.idle.1 != pixels {
            self.start_gdi("the screen changes but DXGI reports nothing");
        } else {
            self.idle.1 = pixels;
        }
    }

    /// GDI で画面全体を読む。前回から変わっていれば true を返す。
    fn poll_gdi(&mut self) -> bool {
        let Some(gdi) = &mut self.gdi else {
            return false;
        };
        let started = Instant::now();
        if started < gdi.next {
            return false;
        }
        let changed = match gdi::grab(self.bounds) {
            Ok(pixels) => {
                gdi.failed = false;
                let changed = pixels != self.pixels;
                if changed {
                    self.pixels = pixels;
                    self.damage = None;
                }
                changed
            }
            Err(error) => {
                if !gdi.failed {
                    crate::log_error!("GDI capture failed: {error}");
                    gdi.failed = true;
                }
                false
            }
        };
        // 読み取りが遅い PC では、読み取りだけで時間を使い切らないように間を空ける。
        let now = Instant::now();
        gdi.next = now + GDI_INTERVAL.max((now - started) * 3);
        if now >= gdi.reopen {
            gdi.reopen = now + GDI_REOPEN;
            self.retry_duplication();
        }
        changed
    }

    /// GDI で取り込みながら、DXGI の複製だけを作り直す。画像が届けば DXGI に戻る。
    fn retry_duplication(&mut self) {
        // 同じ出力の複製は同時に一つしか作れないため、先に古い複製を手放す。
        self.duplication = None;
        // 開けない間も GDI で続け、次の間隔でまた試す。
        let Ok(fresh) = Self::open(true, self.allow_sas, self.display) else {
            return;
        };
        if fresh.bounds != self.bounds || fresh.rotation != self.rotation {
            // 画面の構成が変わった。通常の開き直しで大きさから取り直す。
            drop(fresh);
            self.recovery = Some((Instant::now(), Instant::now()));
            return;
        }
        self.context = fresh.context;
        self.staging = fresh.staging;
        self.duplication = fresh.duplication;
        self.opened = fresh.opened;
    }

    /// DXGI から届いた画像を取り込む。真っ黒なら GDI で確かめる。
    fn receive(&mut self, frame: &DXGI_OUTDUPL_FRAME_INFO, resource: IDXGIResource) -> io::Result<bool> {
        self.received = true;
        self.idle = (Instant::now() + IDLE_CHECK, Vec::new());
        // GDI の画像との差分にならないよう、GDI から戻るときは全体を写す。
        let previous = self.gdi.is_some().then(|| std::mem::take(&mut self.pixels));
        self.damage = self.collect_damage(frame.TotalMetadataBufferSize);
        self.copy_texture(resource)?;
        let black = is_black(&self.pixels);
        if let Some(previous) = previous {
            if black && !is_black(&previous) {
                self.pixels = previous;
                return Ok(self.poll_gdi());
            }
            crate::log_info!("DXGI recovered; GDI capture stopped");
            self.gdi = None;
            return Ok(true);
        }
        let now = Instant::now();
        if black && now >= self.next_black_check {
            self.next_black_check = now + BLACK_CHECK;
            if let Ok(pixels) = gdi::grab(self.bounds)
                && !is_black(&pixels)
            {
                self.start_gdi("DXGI returned a black image");
                self.pixels = pixels;
                self.damage = None;
            }
        }
        Ok(true)
    }

    fn copy_texture(&mut self, resource: IDXGIResource) -> io::Result<()> {
        let texture: ID3D11Texture2D = resource.cast().map_err(io::Error::other)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width as usize != self.source_width
            || desc.Height as usize != self.source_height
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "desktop mode changed",
            ));
        }

        if let Some(bitrate) = self
            .video_bitrate
            .filter(|_| self.gpu_only && self.supports_video())
        {
            let snapshot = unsafe { self.staging.GetDevice() }.and_then(|device| {
                super::video::create_texture(&device, desc.Width, desc.Height, desc.Format, 0, None)
            });
            match snapshot {
                Ok(snapshot) => {
                    unsafe { self.context.CopyResource(&snapshot, &texture) };
                    self.video_frame = Some(super::video::CaptureFrame {
                        texture: snapshot,
                        bitrate,
                    });
                    self.pixels.clear();
                    self.damage = None;
                    return Ok(());
                }
                Err(error) => {
                    crate::log_error!("GPU capture fallback: {error}");
                    self.video_bitrate = None;
                    self.video_frame = None;
                }
            }
        }
        if self.pixels.is_empty() {
            self.damage = None;
        }
        self.copy_pixels(&texture)
    }

    fn copy_pixels(&mut self, texture: &ID3D11Texture2D) -> io::Result<()> {
        self.pixels
            .resize(usize::from(self.width) * usize::from(self.height), 0);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            if let Some(damage) = &self.damage {
                for rect in damage
                    .rectangles
                    .iter()
                    .chain(damage.moves.iter().map(|movement| &movement.destination))
                {
                    let area = D3D11_BOX {
                        left: u32::from(rect.x),
                        top: u32::from(rect.y),
                        front: 0,
                        right: u32::from(rect.x + rect.width),
                        bottom: u32::from(rect.y + rect.height),
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &self.staging,
                        0,
                        area.left,
                        area.top,
                        0,
                        texture,
                        0,
                        Some(&area),
                    );
                }
            } else {
                self.context.CopyResource(&self.staging, texture);
            }
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(io::Error::other)?;
        let pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || pitch < self.source_width * 4 {
            unsafe { self.context.Unmap(&self.staging, 0) };
            return Err(io::Error::other("invalid staging texture layout"));
        }

        // The mapped bytes are owned by D3D11 and remain valid until Unmap.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                mapped.pData.cast::<u8>(),
                pitch * (self.source_height - 1) + self.source_width * 4,
            )
        };
        let width = usize::from(self.width);
        let sw = self.source_width;
        let sh = self.source_height;
        if matches!(
            self.rotation,
            DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
        ) {
            let full = [Rect {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            }];
            let copy = |rect: &Rect, pixels: &mut [u32]| {
                let x = usize::from(rect.x);
                let right = x + usize::from(rect.width);
                for y in usize::from(rect.y)..usize::from(rect.y + rect.height) {
                    let start = y * pitch;
                    let source = &bytes[start + x * 4..start + right * 4];
                    let destination = &mut pixels[y * width + x..y * width + right];
                    for (value, pixel) in source.as_chunks::<4>().0.iter().zip(destination) {
                        *pixel = u32::from_le_bytes(*value) & 0x00ff_ffff;
                    }
                }
            };
            if let Some(damage) = &self.damage {
                for rect in damage
                    .rectangles
                    .iter()
                    .chain(damage.moves.iter().map(|movement| &movement.destination))
                {
                    copy(rect, &mut self.pixels);
                }
            } else {
                copy(&full[0], &mut self.pixels);
            }
        } else {
            for (y, row) in self.pixels.chunks_exact_mut(width).enumerate() {
                for (x, pixel) in row.iter_mut().enumerate() {
                    let (sx, sy) = match self.rotation {
                        DXGI_MODE_ROTATION_ROTATE90 => (y, sh - 1 - x),
                        DXGI_MODE_ROTATION_ROTATE180 => (sw - 1 - x, sh - 1 - y),
                        _ => (sw - 1 - y, x), // Rotate 270 degrees.
                    };
                    let offset = sy * pitch + sx * 4;
                    *pixel = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
                        & 0x00ff_ffff;
                }
            }
        }
        unsafe { self.context.Unmap(&self.staging, 0) };
        Ok(())
    }
}

impl Desktop for Capture {
    fn video_frame(&self) -> Option<&super::video::CaptureFrame> {
        self.video_frame.as_ref()
    }

    fn supports_video(&self) -> bool {
        self.video_bitrate.is_some()
            && self.gdi.is_none()
            && matches!(
                self.rotation,
                DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
            )
            && self.width.is_multiple_of(2)
            && self.height.is_multiple_of(2)
    }

    fn use_video(&mut self, enabled: bool) -> io::Result<bool> {
        self.gpu_only = enabled && self.supports_video();
        if !self.gpu_only
            && let Some(frame) = self.video_frame.take()
        {
            self.damage = None;
            self.copy_pixels(&frame.texture)?;
        }
        Ok(self.gpu_only)
    }
    fn release_input(&mut self) {
        if let Some(injector) = &mut self.injector {
            injector.release();
        }
    }
    fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn name(&self) -> &str {
        concat!("ruVNC Desktop ", env!("CARGO_PKG_VERSION"))
    }

    fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    fn damage(&self) -> Option<&Damage> {
        self.damage.as_ref()
    }

    fn cursor(&self) -> Option<&Arc<CursorShape>> {
        self.cursor.as_ref()
    }

    fn refresh(&mut self) -> io::Result<bool> {
        wake_display(KEEP_AWAKE);
        if self.recovery.is_some() {
            return self.reopen();
        }
        // GDI で取り込んでいる間は、複製を開き直せずに持っていないことがある。
        let Some(duplication) = &self.duplication else {
            return Ok(self.without_frame());
        };
        let mut frame = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        match unsafe { duplication.AcquireNextFrame(0, &mut frame, &mut resource) } {
            Ok(()) => (),
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                return Ok(self.without_frame());
            }
            Err(error) if desktop_access_lost(&error) => {
                crate::log_info!("screen capture lost ({error}); reopening");
                return self.reset_duplication();
            }
            Err(error) => return Err(io::Error::other(error)),
        }

        // Pointer-only events can arrive before DXGI has provided the first desktop image.
        let updated = frame.LastPresentTime != 0;
        self.update_cursor(frame);
        let result = if updated {
            resource
                .ok_or_else(|| io::Error::other("DXGI returned no desktop resource"))
                .and_then(|resource| self.receive(&frame, resource))
        } else {
            Ok(false)
        };
        let release = unsafe { self.active_duplication().ReleaseFrame() };
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
            || release.as_ref().is_err_and(desktop_access_lost)
        {
            return self.reset_duplication();
        }
        let changed = result?;
        release.map_err(io::Error::other)?;
        Ok(if updated {
            changed
        } else {
            self.without_frame()
        })
    }

    fn clipboard(&self) -> Option<crate::rfb::ClipboardAccess> {
        Some(crate::rfb::ClipboardAccess {
            local: super::clipboard_hub()?,
            writable: !self.view_only,
        })
    }

    fn virtual_desktops(&mut self) -> Option<crate::rfb::VirtualDesktops> {
        // 閲覧専用では切り替えられないので送らない。
        (!self.view_only).then(|| self.desktops.read()).flatten()
    }

    fn input(&mut self, event: Input) -> io::Result<()> {
        if let Some(injector) = &mut self.injector {
            // Windows が入力を拒否しても接続は切らない (UltraVNC も SendInput の結果を無視する)。
            // UAC やロック画面への切り替え直後、権限の高いウィンドウが前面にあるときに起きる。
            // 続けて失敗する間は最初の 1 回だけ記録する。
            match injector.apply(event) {
                Ok(()) => self.input_rejected = false,
                Err(error) if !self.input_rejected && self.recovery.is_none() => {
                    crate::log_error!("Input: {error}");
                    self.input_rejected = true;
                }
                Err(_) => (),
            }
        }
        Ok(())
    }
}

fn decode_cursor(info: DXGI_OUTDUPL_POINTER_SHAPE_INFO, source: &[u8]) -> Option<CursorShape> {
    let shape = DXGI_OUTDUPL_POINTER_SHAPE_TYPE(info.Type as i32);
    let mono = shape == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME;
    let width = u16::try_from(info.Width).ok()?;
    let height = u16::try_from(if mono { info.Height / 2 } else { info.Height }).ok()?;
    let hot_x = u16::try_from(info.HotSpot.x).ok()?;
    let hot_y = u16::try_from(info.HotSpot.y).ok()?;
    if width > MAX_CURSOR_SIDE || height > MAX_CURSOR_SIDE || hot_x >= width || hot_y >= height {
        return None;
    }
    let pitch = info.Pitch as usize;
    let w = usize::from(width);
    let h = usize::from(height);
    let mask_stride = w.div_ceil(8);
    let input_row = if mono { mask_stride } else { w * 4 };
    if pitch < input_row || pitch.checked_mul(h * (1 + usize::from(mono)))? > source.len() {
        return None;
    }
    if !matches!(
        shape,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME
            | DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR
            | DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR
    ) {
        return None;
    }
    let mut pixels = Vec::with_capacity(w * h);
    let mut mask = vec![0; mask_stride * h];
    for y in 0..h {
        for x in 0..w {
            let bit = 128 >> (x % 8);
            let (color, visible) = if mono {
                let and_mask = source[y * pitch + x / 8] & bit != 0;
                let xor_mask = source[(y + h) * pitch + x / 8] & bit != 0;
                // RFB transparency has no XOR operation; use an opaque light pixel for inversion.
                (if xor_mask { 0xffffff } else { 0 }, !and_mask || xor_mask)
            } else {
                let offset = y * pitch + x * 4;
                let value = u32::from_le_bytes(source[offset..offset + 4].try_into().unwrap());
                (
                    value & 0xffffff,
                    shape == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR || value >> 24 >= 128,
                )
            };
            pixels.push(color);
            if visible {
                mask[y * mask_stride + x / 8] |= bit;
            }
        }
    }
    Some(CursorShape {
        width,
        height,
        hot_x,
        hot_y,
        pixels,
        mask,
    })
}

fn select_output(
    display: Option<u32>,
) -> io::Result<(IDXGIAdapter1, IDXGIOutput, DXGI_OUTPUT_DESC)> {
    let requested = display.map(|number| format!(r"\\.\DISPLAY{number}"));
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(io::Error::other)?;
    for adapter_index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(io::Error::other(error)),
        };
        for output_index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(io::Error::other(error)),
            };
            let desc = unsafe { output.GetDesc() }.map_err(io::Error::other)?;
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            if let Some(name) = &requested {
                let len = desc
                    .DeviceName
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(desc.DeviceName.len());
                if String::from_utf16_lossy(&desc.DeviceName[..len]).eq_ignore_ascii_case(name) {
                    return Ok((adapter, output, desc));
                }
                continue;
            }
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetMonitorInfoW(desc.Monitor, &mut info) }.as_bool()
                && info.dwFlags & 1 != 0
            {
                return Ok((adapter, output, desc));
            }
        }
    }
    Err(io::Error::other(requested.map_or(
        "DXGI primary display is unavailable".into(),
        |name| format!("DXGI display {name} is unavailable"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_zero_image_is_black() {
        assert!(is_black(&[0; 4]));
        assert!(!is_black(&[0, 0, 1, 0]));
        // まだ届いていない画像は黒とみなさない。
        assert!(!is_black(&[]));
    }
}
