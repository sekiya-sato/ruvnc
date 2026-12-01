//! UAC 補助プロセスの試作 (RustDesk 方式)。
//!
//! 管理者コンソールで `uac_probe start` を実行している間だけ、LocalSystem の一時サービスを登録する。
//! サービスはコンソールセッションに SYSTEM トークンの補助プロセスを起動し、補助プロセスは
//! 入力デスクトップ (Default / Winlogon=UAC) に追従しながら RFB を待ち受ける。
//! デスクトップが切り替わる直前に画面取得を止めて最後の画面を保持し、切り替え先で取得を
//! 開き直してから全画面を再描画するため、接続を維持したまま UAC の「はい」「いいえ」を操作できる。
//!
//! 使い方 (管理者 PowerShell):
//!   cargo build --release --example uac_probe
//!   target\release\examples\uac_probe.exe start [--listen 0.0.0.0] [--port 5901] [--password PASS]
//! 接続:  ruvnc client HOST::5901 --password PASS
//! Enter で終了するとサービス登録と設定を削除する。

#[cfg(not(windows))]
fn main() {
    eprintln!("uac_probe requires Windows");
}

#[cfg(windows)]
fn main() {
    if let Err(error) = probe::main() {
        eprintln!("uac_probe: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod probe {
    use std::{
        cell::RefCell,
        ffi::OsStr,
        fs,
        io::{self, BufRead, Read, Seek, SeekFrom, Write},
        net::TcpListener,
        os::windows::{ffi::OsStrExt, process::CommandExt},
        path::PathBuf,
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use ruvnc::rfb::{CursorShape, Damage, Desktop, Input};
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
            Security::{
                DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS,
                TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
            },
            System::{
                Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
                RemoteDesktop::WTSGetActiveConsoleSessionId,
                Services::*,
                StationsAndDesktops::{
                    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
                    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
                },
                Threading::{
                    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
                    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, TerminateProcess,
                    WaitForSingleObject,
                },
            },
        },
        core::{PCWSTR, PWSTR, w},
    };

    const SERVICE: PCWSTR = w!("ruVNC-UacProbe");
    const DIR: &str = "ruVNC-uac-probe";
    const EXE: &str = "uac_probe.exe";
    static STOP: AtomicBool = AtomicBool::new(false);

    type AppResult = Result<(), Box<dyn std::error::Error>>;

    pub fn main() -> AppResult {
        let mut args = std::env::args().skip(1);
        match args.next().as_deref() {
            Some("start") => start(args),
            Some("stop") => Ok(remove_service()?),
            Some("service") => Ok(dispatch()?),
            Some("helper") => helper(),
            _ => {
                println!(
                    "uac_probe start [--listen IP] [--port PORT] [--password PASS] | stop\n管理者 PowerShell で実行してください。"
                );
                Ok(())
            }
        }
    }

    // ---------- 共通 ----------

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
    struct Sc(SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            let _ = unsafe { CloseServiceHandle(self.0) };
        }
    }

    fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
        value.as_ref().encode_wide().chain(Some(0)).collect()
    }

    fn install_dir() -> PathBuf {
        let root = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
        PathBuf::from(root).join(DIR)
    }

    fn private_dir() -> PathBuf {
        install_dir().join("private")
    }

    fn log(message: impl AsRef<str>) {
        let line = format!(
            "{} [{}] {}\n",
            unix_time(),
            std::process::id(),
            message.as_ref()
        );
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(private_dir().join("probe.log"))
        {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn unix_time() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs() + 9 * 3600; // JST 表示
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            secs / 3600 % 24,
            secs / 60 % 60,
            secs % 60,
            now.subsec_millis()
        )
    }

    struct Config {
        listen: String,
        port: u16,
        password: String,
    }

    fn read_config() -> io::Result<Config> {
        let text = fs::read_to_string(private_dir().join("config"))?;
        let mut lines = text.lines();
        let mut next = || {
            lines
                .next()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("broken probe config"))
        };
        Ok(Config {
            listen: next()?,
            port: next()?.parse().map_err(io::Error::other)?,
            password: next()?,
        })
    }

    // ---------- start: 管理者コンソール ----------

    fn start(mut args: impl Iterator<Item = String>) -> AppResult {
        let mut listen = "0.0.0.0".to_owned();
        let mut port = 5901u16;
        let mut password = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--listen" => listen = args.next().ok_or("missing IP")?,
                "--port" => port = args.next().ok_or("missing port")?.parse()?,
                "--password" => password = Some(args.next().ok_or("missing password")?),
                _ => return Err(format!("unknown argument: {arg}").into()),
            }
        }
        listen.parse::<std::net::IpAddr>()?;
        let manager = match unsafe {
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE)
        } {
            Ok(handle) => Sc(handle),
            Err(_) => {
                return Err("管理者として実行してください (サービス登録の権限がありません)".into());
            }
        };
        let password = match password {
            Some(value) => value,
            None => rpassword::prompt_password("VNC password: ")?,
        };
        ruvnc::rfb::Password::new(password.as_bytes())?;
        if password.contains(['\r', '\n']) {
            return Err("invalid password".into());
        }

        // 前回の残りを掃除してから、管理者のみ書き込める場所へ実行ファイルを配置する。
        let _ = remove_service();
        let dir = install_dir();
        fs::create_dir_all(&dir)?;
        let exe = dir.join(EXE);
        fs::copy(std::env::current_exe()?, &exe)?;
        let private = private_dir();
        fs::create_dir_all(&private)?;
        let system = std::env::var_os("SystemRoot").ok_or("SystemRoot is missing")?;
        let status = Command::new(PathBuf::from(system).join("System32").join("icacls.exe"))
            .arg(&private)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
            ])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            return Err("could not protect the private directory".into());
        }
        fs::write(
            private.join("config"),
            format!("{listen}\n{port}\n{password}\n"),
        )?;
        let _ = fs::remove_file(private.join("probe.log"));

        let command = wide(format!("\"{}\" service", exe.display()));
        let service = Sc(unsafe {
            CreateServiceW(
                manager.0,
                SERVICE,
                w!("ruVNC UAC probe (prototype)"),
                SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(), // LocalSystem
                PCWSTR::null(),
            )
        }?);
        // サービスは管理者コンソールのプロセスが終われば自分で停止する。
        let pid = wide(std::process::id().to_string());
        unsafe { StartServiceW(service.0, Some(&[PCWSTR(pid.as_ptr())])) }?;
        drop(service);

        println!("UAC 補助サービスを起動しました。待受: {listen}:{port}");
        println!("接続: ruvnc client <このPC>::{port} --password ****");
        println!("Enter で終了し、サービス登録を削除します。以下は補助プロセスのログです。");
        let done = Arc::new(AtomicBool::new(false));
        {
            let done = done.clone();
            thread::spawn(move || {
                let _ = io::stdin().lock().read_line(&mut String::new());
                done.store(true, Ordering::Release);
            });
        }
        let mut offset = 0u64;
        while !done.load(Ordering::Acquire) {
            if let Ok(mut file) = fs::File::open(private.join("probe.log"))
                && file.seek(SeekFrom::Start(offset)).is_ok()
            {
                let mut text = String::new();
                if file.read_to_string(&mut text).is_ok() {
                    offset += text.len() as u64;
                    print!("{text}");
                    let _ = io::stdout().flush();
                }
            }
            thread::sleep(Duration::from_millis(300));
        }
        remove_service()?;
        let _ = fs::remove_file(private.join("config"));
        println!("サービス登録を削除しました。");
        Ok(())
    }

    fn remove_service() -> io::Result<()> {
        let manager =
            Sc(
                unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
                    .map_err(io::Error::other)?,
            );
        let Ok(service) = (unsafe {
            OpenServiceW(
                manager.0,
                SERVICE,
                SERVICE_STOP | SERVICE_QUERY_STATUS | windows::Win32::Storage::FileSystem::DELETE.0,
            )
        }) else {
            return Ok(());
        };
        let service = Sc(service);
        let mut status = SERVICE_STATUS::default();
        let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok()
            && status.dwCurrentState != SERVICE_STOPPED
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(150));
        }
        unsafe { DeleteService(service.0) }.map_err(io::Error::other)
    }

    // ---------- service: LocalSystem ----------

    fn dispatch() -> io::Result<()> {
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(SERVICE.0.cast_mut()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.map_err(io::Error::other)
    }

    unsafe extern "system" fn control(code: u32) {
        if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
            STOP.store(true, Ordering::Release);
        }
    }

    fn set_status(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
            } else {
                0
            },
            ..Default::default()
        };
        let _ = unsafe { SetServiceStatus(handle, &status) };
    }

    unsafe extern "system" fn service_main(count: u32, values: *mut PWSTR) {
        let Ok(status) = (unsafe { RegisterServiceCtrlHandlerW(SERVICE, Some(control)) }) else {
            return;
        };
        set_status(status, SERVICE_RUNNING);
        let admin = (count >= 2 && !values.is_null())
            .then(|| unsafe { (*values.add(1)).to_string() }.ok())
            .flatten()
            .and_then(|text| text.parse::<u32>().ok())
            .and_then(|pid| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok())
            .map(Handle);
        match &admin {
            None => log("service: 管理者コンソールが確認できないため起動しません"),
            Some(admin) => {
                if let Err(error) = supervise(admin) {
                    log(format!("service: {error}"));
                }
            }
        }
        set_status(status, SERVICE_STOPPED);
    }

    struct Helper {
        process: Handle,
        session: u32,
    }
    impl Drop for Helper {
        fn drop(&mut self) {
            unsafe {
                if WaitForSingleObject(self.process.0, 0) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.process.0, 0);
                    let _ = WaitForSingleObject(self.process.0, 3000);
                }
            }
        }
    }

    fn supervise(admin: &Handle) -> io::Result<()> {
        log("service: LocalSystem で開始");
        let mut helper: Option<Helper> = None;
        let mut next_start = Instant::now();
        while !STOP.load(Ordering::Acquire) {
            if unsafe { WaitForSingleObject(admin.0, 0) } == WAIT_OBJECT_0 {
                log("service: 管理者コンソールが終了したため停止");
                break;
            }
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            if helper.as_ref().is_some_and(|h| {
                h.session != session
                    || unsafe { WaitForSingleObject(h.process.0, 0) } == WAIT_OBJECT_0
            }) {
                log("service: 補助プロセスを再起動");
                helper = None;
            }
            if helper.is_none() && session != u32::MAX && Instant::now() >= next_start {
                match launch_helper(session) {
                    Ok(value) => {
                        log(format!(
                            "service: 補助プロセスをセッション {session} に起動"
                        ));
                        helper = Some(value);
                    }
                    Err(error) => log(format!("service: 補助プロセス起動失敗: {error}")),
                }
                next_start = Instant::now() + Duration::from_secs(2);
            }
            thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    /// RustDesk と同じく、サービス自身の SYSTEM トークンを複製してセッション ID だけ差し替える。
    fn launch_helper(session: u32) -> io::Result<Helper> {
        let mut own = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
                &mut own,
            )
        }
        .map_err(io::Error::other)?;
        let own = Handle(own);
        let mut token = HANDLE::default();
        unsafe {
            DuplicateTokenEx(
                own.0,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            )
        }
        .map_err(io::Error::other)?;
        let token = Handle(token);
        unsafe {
            SetTokenInformation(
                token.0,
                TokenSessionId,
                (&session as *const u32).cast(),
                size_of::<u32>() as u32,
            )
        }
        .map_err(io::Error::other)?;

        let exe = install_dir().join(EXE);
        let binary = wide(&exe);
        let mut command = wide(format!("\"{}\" helper", exe.display()));
        let directory = wide(install_dir());
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(w!("winsta0\\default").0.cast_mut()),
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        let mut environment = std::ptr::null_mut();
        unsafe { CreateEnvironmentBlock(&mut environment, Some(token.0), false) }
            .map_err(io::Error::other)?;
        let result = unsafe {
            CreateProcessAsUserW(
                Some(token.0),
                PCWSTR(binary.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                Some(environment),
                PCWSTR(directory.as_ptr()),
                &startup,
                &mut info,
            )
        };
        let _ = unsafe { DestroyEnvironmentBlock(environment) };
        result.map_err(io::Error::other)?;
        drop(Handle(info.hThread));
        Ok(Helper {
            process: Handle(info.hProcess),
            session,
        })
    }

    // ---------- helper: コンソールセッションの SYSTEM プロセス ----------

    fn helper() -> AppResult {
        let config = read_config()?;
        ruvnc::platform::windows::enable_per_monitor_dpi();
        let password = Arc::new(ruvnc::rfb::Password::new(config.password.as_bytes())?);
        let listener =
            TcpListener::bind((config.listen.parse::<std::net::IpAddr>()?, config.port))?;
        log(format!(
            "helper: SYSTEM 補助プロセス待受 {} (入力デスクトップ {})",
            listener.local_addr()?,
            follow_input_desktop().unwrap_or_else(|| "?".into())
        ));
        let desktop = Arc::new(ruvnc::rfb::SharedDesktop::new(|| {
            Ok(Box::new(Follow::open()?) as Box<dyn Desktop + Send>)
        }));
        for connection in listener.incoming() {
            let Ok(stream) = connection else { continue };
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_default();
            log(format!("helper: {peer} 接続"));
            let desktop = desktop.clone();
            let password = password.clone();
            thread::spawn(move || {
                let result = ruvnc::rfb::serve(stream, &password, || desktop.connect(), || {});
                log(format!("helper: {peer} 切断 {result:?}"));
            });
        }
        Ok(())
    }

    struct ThreadDesktop {
        handle: HDESK,
        name: String,
    }
    thread_local! {
        static CURRENT: RefCell<Option<ThreadDesktop>> = const { RefCell::new(None) };
    }

    fn desktop_name(desk: HDESK) -> Option<String> {
        let mut buffer = [0u16; 128];
        let mut needed = 0;
        unsafe {
            GetUserObjectInformationW(
                HANDLE(desk.0),
                UOI_NAME,
                Some(buffer.as_mut_ptr().cast()),
                (buffer.len() * 2) as u32,
                Some(&mut needed),
            )
        }
        .ok()?;
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..len]))
    }

    /// 呼び出しスレッドを現在の入力デスクトップへ移す。切り替えたときは新しい名前を返す。
    fn follow_input_desktop() -> Option<String> {
        // GENERIC_ALL 相当。SYSTEM なら Winlogon デスクトップも開ける。
        let input = unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(0x1000_0000),
            )
        }
        .ok()?;
        let Some(name) = desktop_name(input) else {
            let _ = unsafe { CloseDesktop(input) };
            return None;
        };
        CURRENT.with(|current| {
            let mut current = current.borrow_mut();
            let thread_name = current.as_ref().map(|d| d.name.clone()).or_else(|| {
                unsafe { GetThreadDesktop(GetCurrentThreadId()) }
                    .ok()
                    .and_then(desktop_name)
            });
            if thread_name.as_deref() == Some(name.as_str()) {
                let _ = unsafe { CloseDesktop(input) };
                return None;
            }
            if let Err(error) = unsafe { SetThreadDesktop(input) } {
                log(format!("helper: SetThreadDesktop({name}) 失敗: {error}"));
                let _ = unsafe { CloseDesktop(input) };
                return None;
            }
            if let Some(old) = current.replace(ThreadDesktop {
                handle: input,
                name: name.clone(),
            }) {
                let _ = unsafe { CloseDesktop(old.handle) };
            }
            Some(name)
        })
    }

    /// 入力デスクトップに追従する Capture。
    /// 切り替え時は取得を止めて最後の画面を保持し、切り替え先で開き直せたら全画面を再描画する。
    struct Follow {
        capture: Option<ruvnc::platform::windows::Capture>,
        size: (u16, u16),
        frozen: Vec<u32>,
        cursor: Option<Arc<CursorShape>>,
        next_check: Instant,
        next_open: Instant,
        desktop: String,
    }

    impl Follow {
        fn open() -> io::Result<Self> {
            let desktop = follow_input_desktop()
                .or_else(|| CURRENT.with(|c| c.borrow().as_ref().map(|d| d.name.clone())))
                .unwrap_or_else(|| "Default".into());
            let capture = ruvnc::platform::windows::Capture::open(false, false, None)?;
            Ok(Self {
                size: capture.size(),
                capture: Some(capture),
                frozen: Vec::new(),
                cursor: None,
                next_check: Instant::now(),
                next_open: Instant::now(),
                desktop,
            })
        }

        fn check_desktop(&mut self) {
            let now = Instant::now();
            if now < self.next_check {
                return;
            }
            self.next_check = now + Duration::from_millis(100);
            if let Some(name) = follow_input_desktop() {
                log(format!(
                    "helper: 入力デスクトップ {} -> {name}、描画を停止して取得を開き直します",
                    self.desktop
                ));
                self.desktop = name;
                self.pause();
            }
        }

        fn pause(&mut self) {
            if let Some(capture) = self.capture.take() {
                if !capture.pixels().is_empty() {
                    self.frozen = capture.pixels().to_vec();
                }
                self.cursor = capture.cursor().cloned();
                drop(capture);
            }
            self.next_open = Instant::now();
        }
    }

    impl Desktop for Follow {
        fn release_input(&mut self) {
            if let Some(capture) = &mut self.capture {
                capture.release_input();
            }
        }
        fn size(&self) -> (u16, u16) {
            self.size
        }
        fn name(&self) -> &str {
            "ruVNC UAC probe"
        }
        fn pixels(&self) -> &[u32] {
            match &self.capture {
                Some(capture) if !capture.pixels().is_empty() => capture.pixels(),
                _ => &self.frozen,
            }
        }
        fn damage(&self) -> Option<&Damage> {
            self.capture.as_ref().and_then(|c| c.damage())
        }
        fn cursor(&self) -> Option<&Arc<CursorShape>> {
            self.capture
                .as_ref()
                .and_then(|c| c.cursor())
                .or(self.cursor.as_ref())
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.check_desktop();
            if self.capture.is_none() {
                let now = Instant::now();
                if now < self.next_open {
                    return Ok(false);
                }
                match ruvnc::platform::windows::Capture::open(false, false, None) {
                    Ok(capture) if capture.size() == self.size => {
                        log(format!("helper: {} で描画を再開", self.desktop));
                        self.capture = Some(capture);
                    }
                    Ok(_) => return Err(io::Error::other("画面サイズが変わりました")),
                    Err(error) => {
                        // 静止画のまま接続を維持し、少し待って再試行する。
                        log(format!("helper: {} の取得待ち: {error}", self.desktop));
                        self.next_open = now + Duration::from_millis(250);
                        return Ok(false);
                    }
                }
            }
            match self.capture.as_mut().unwrap().refresh() {
                Ok(changed) => Ok(changed),
                Err(error) => {
                    log(format!("helper: 取得エラー {error}、開き直します"));
                    self.pause();
                    self.next_open = Instant::now() + Duration::from_millis(100);
                    Ok(false)
                }
            }
        }
        fn input(&mut self, event: Input) -> io::Result<()> {
            self.check_desktop();
            if let Some(capture) = &mut self.capture
                && let Err(error) = capture.input(event)
            {
                log(format!("helper: 入力拒否 ({}): {error}", self.desktop));
            }
            Ok(())
        }
    }
}
