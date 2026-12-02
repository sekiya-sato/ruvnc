//! `ruvnc server --uac`: 管理者コンソールで起動している間だけ、遠隔から UAC を操作できるようにする。
//!
//! RustDesk と同じく LocalSystem のサービスから、SYSTEM トークンのセッション ID をコンソール
//! セッションへ差し替えた補助プロセスを起動する。補助プロセスは通常のサーバーとして待ち受け、
//! 画面取得と入力は入力デスクトップ (Default / Winlogon) に追従する。
//! 管理者コンソールが終了すると、サービスは補助プロセスを止めて自身も停止し、登録は削除される。

use std::{
    ffi::OsStr,
    fs,
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    os::windows::{ffi::OsStrExt, io::AsRawHandle, process::CommandExt},
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
        },
        Security::{
            DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS,
            TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
        },
        Storage::FileSystem::DELETE,
        System::{
            Console::SetConsoleCtrlHandler,
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::*,
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
                PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
                WaitForSingleObject,
            },
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

const SERVICE: PCWSTR = w!("ruVNC-UAC");
const DIRECTORY: &str = "ruVNC-UAC";
const EXE: &str = "ruvnc.exe";
const CONFIG: &str = "server-arguments";
const LOG: &str = "uac.log";
static STOP: AtomicBool = AtomicBool::new(false);
static CONSOLE_DONE: AtomicBool = AtomicBool::new(false);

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

fn other(error: windows::core::Error) -> io::Error {
    io::Error::other(error)
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn install_dir() -> PathBuf {
    let root = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    PathBuf::from(root).join(DIRECTORY)
}

fn private_dir() -> PathBuf {
    install_dir().join("private")
}

fn service_log(message: impl AsRef<str>) {
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(private_dir().join(LOG))
    {
        let _ = writeln!(
            file,
            "{} [service] {}",
            crate::log::timestamp(),
            message.as_ref()
        );
    }
}

// ---------- 管理者コンソール ----------

unsafe extern "system" fn console_control(_: u32) -> BOOL {
    CONSOLE_DONE.store(true, Ordering::Release);
    BOOL(1)
}

/// 管理者コンソールから呼ぶ。`arguments` は補助プロセスに渡すサーバー引数 (パスワードを含む)。
pub fn run_console(arguments: Vec<String>) -> io::Result<()> {
    let manager = match unsafe {
        OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE)
    } {
        Ok(handle) => Sc(handle),
        Err(_) => {
            return Err(io::Error::other(
                "--uac は管理者として起動したコンソールで実行してください",
            ));
        }
    };
    if arguments
        .iter()
        .any(|part| part.is_empty() || part.contains(['\r', '\n', '\0']))
    {
        return Err(io::Error::other("invalid server arguments"));
    }

    // 前回の残りを片付け、管理者だけが書き込める場所へ実行ファイルを置く。
    remove_service()?;
    let directory = install_dir();
    fs::create_dir_all(&directory)?;
    let exe = directory.join(EXE);
    if fs::canonicalize(std::env::current_exe()?)? != fs::canonicalize(&exe).unwrap_or_default() {
        fs::copy(std::env::current_exe()?, &exe)?;
    }
    let private = private_dir();
    fs::create_dir_all(&private)?;
    let system =
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot is missing"))?;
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
        return Err(io::Error::other(
            "could not protect the UAC helper configuration",
        ));
    }
    fs::write(private.join(CONFIG), arguments.join("\n"))?;
    fs::write(private.join(LOG), "")?;

    let result = (|| {
        let command = wide(format!("\"{}\" uac-service", exe.display()));
        let service = Sc(unsafe {
            CreateServiceW(
                manager.0,
                SERVICE,
                w!("ruVNC UAC helper"),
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
        }
        .map_err(other)?);
        let pid = wide(std::process::id().to_string());
        unsafe { StartServiceW(service.0, Some(&[PCWSTR(pid.as_ptr())])) }.map_err(other)?;
        drop(service);
        let _ = unsafe { SetConsoleCtrlHandler(Some(console_control), true) };

        println!("ruVNC UAC 補助プロセスを起動しました。");
        println!("この画面を開いている間、接続元から UAC の確認画面を操作できます。");
        println!("Enter または Ctrl+C で終了し、補助サービスの登録を削除します。");
        thread::spawn(|| {
            let _ = io::stdin().lock().read_line(&mut String::new());
            CONSOLE_DONE.store(true, Ordering::Release);
        });
        let mut offset = 0u64;
        while !CONSOLE_DONE.load(Ordering::Acquire) {
            if let Ok(mut file) = fs::File::open(private.join(LOG))
                && file.seek(SeekFrom::Start(offset)).is_ok()
            {
                let mut bytes = Vec::new();
                if file.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                    offset += bytes.len() as u64;
                    print!("{}", String::from_utf8_lossy(&bytes));
                    let _ = io::stdout().flush();
                }
            }
            thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    })();
    let cleanup = remove_service();
    let _ = fs::remove_file(private.join(CONFIG));
    result.and(cleanup)?;
    println!("補助サービスの登録を削除しました。");
    Ok(())
}

/// 補助サービスを停止して登録を削除する。登録がなければ何もしない。
pub fn remove_service() -> io::Result<()> {
    let manager = Sc(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(other)?,
    );
    let Ok(service) = (unsafe {
        OpenServiceW(
            manager.0,
            SERVICE,
            SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE.0,
        )
    }) else {
        return Ok(());
    };
    let service = Sc(service);
    let mut status = SERVICE_STATUS::default();
    let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
    let deadline = Instant::now() + Duration::from_secs(15);
    while unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok()
        && status.dwCurrentState != SERVICE_STOPPED
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(150));
    }
    unsafe { DeleteService(service.0) }.map_err(other)
}

// ---------- LocalSystem サービス ----------

pub fn dispatch() -> io::Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(SERVICE.0.cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.map_err(other)
}

unsafe extern "system" fn control(code: u32) {
    if matches!(code, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        STOP.store(true, Ordering::Release);
    }
}

fn set_status(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE, code: u32) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: code,
        ..Default::default()
    };
    let _ = unsafe { SetServiceStatus(handle, &status) };
}

unsafe extern "system" fn service_main(count: u32, values: *mut PWSTR) {
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerW(SERVICE, Some(control)) }) else {
        return;
    };
    set_status(status, SERVICE_RUNNING, 0);
    // 起動した管理者コンソールのプロセスが生きている間だけ動く。
    let console = (count == 2 && !values.is_null())
        .then(|| unsafe { (*values.add(1)).to_string() }.ok())
        .flatten()
        .and_then(|text| text.parse::<u32>().ok())
        .and_then(|pid| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok())
        .map(Handle);
    let result = match console {
        Some(console) => supervise(&console),
        None => Err(io::Error::other("the administrator console is not running")),
    };
    if let Err(error) = &result {
        service_log(error.to_string());
    }
    set_status(status, SERVICE_STOPPED, u32::from(result.is_err()));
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

fn supervise(console: &Handle) -> io::Result<()> {
    let mut helper: Option<Helper> = None;
    let mut next_start = Instant::now();
    while !STOP.load(Ordering::Acquire) {
        if unsafe { WaitForSingleObject(console.0, 0) } == WAIT_OBJECT_0 {
            service_log("administrator console closed; stopping");
            break;
        }
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if helper.as_ref().is_some_and(|h| {
            h.session != session || unsafe { WaitForSingleObject(h.process.0, 0) } == WAIT_OBJECT_0
        }) {
            service_log("restarting the helper");
            helper = None;
        }
        if helper.is_none() && session != u32::MAX && Instant::now() >= next_start {
            match launch_helper(session) {
                Ok(value) => {
                    service_log(format!("LocalSystem helper started in session {session}"));
                    helper = Some(value);
                }
                Err(error) => service_log(format!("could not start the helper: {error}")),
            }
            next_start = Instant::now() + Duration::from_secs(2);
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// サービス自身の SYSTEM トークンを複製し、セッション ID だけを `session` に差し替える。
/// 呼び出し側が CloseHandle する。
pub(crate) fn system_token(session: u32) -> io::Result<HANDLE> {
    let mut own = HANDLE::default();
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut own,
        )
    }
    .map_err(other)?;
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
    .map_err(other)?;
    let token = Handle(token);
    unsafe {
        SetTokenInformation(
            token.0,
            TokenSessionId,
            (&raw const session).cast(),
            size_of::<u32>() as u32,
        )
    }
    .map_err(other)?;
    let handle = token.0;
    std::mem::forget(token);
    Ok(handle)
}

/// SYSTEM トークンの補助プロセスをコンソールセッションに起動する。
fn launch_helper(session: u32) -> io::Result<Helper> {
    let token = Handle(system_token(session)?);

    // 補助プロセスの出力は保護されたログへ書き、管理者コンソールが表示する。
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(private_dir().join(LOG))?;
    let log_handle = HANDLE(log.as_raw_handle());
    unsafe { SetHandleInformation(log_handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        .map_err(other)?;

    let exe = install_dir().join(EXE);
    let binary = wide(&exe);
    let mut command = wide(format!("\"{}\" uac-helper", exe.display()));
    let directory = wide(install_dir());
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(w!("winsta0\\default").0.cast_mut()),
        dwFlags: STARTF_USESTDHANDLES,
        hStdOutput: log_handle,
        hStdError: log_handle,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let mut environment = std::ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut environment, Some(token.0), false) }.map_err(other)?;
    let result = unsafe {
        CreateProcessAsUserW(
            Some(token.0),
            PCWSTR(binary.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(environment),
            PCWSTR(directory.as_ptr()),
            &startup,
            &mut info,
        )
    };
    let _ = unsafe { DestroyEnvironmentBlock(environment) };
    drop(log);
    result.map_err(other)?;
    drop(Handle(info.hThread));
    Ok(Helper {
        process: Handle(info.hProcess),
        session,
    })
}

// ---------- 補助プロセス ----------

/// 補助プロセスのサーバー引数。保護された設定から読む。
pub fn helper_arguments() -> io::Result<Vec<String>> {
    let text = fs::read_to_string(private_dir().join(CONFIG))?;
    Ok(text.lines().map(str::to_owned).collect())
}

// ---------- ファイル転送の利用者プロセス ----------

/// 利用者の権限で動くファイル転送プロセス。破棄すると終了させる。
pub(crate) struct UserProcess(Handle);
// プロセスハンドルはどのスレッドから閉じてもよい。
unsafe impl Send for UserProcess {}
impl Drop for UserProcess {
    fn drop(&mut self) {
        let _ = unsafe { TerminateProcess(self.0.0, 1) };
    }
}

/// SYSTEM の補助プロセスと同じセッションにログオンしている利用者として `ruvnc.exe <arguments>` を起動する。
/// ハンドルは継承させず、SYSTEM の権限やログを利用者のプロセスへ渡さない。
pub(crate) fn launch_as_session_user(arguments: &str) -> io::Result<UserProcess> {
    use windows::Win32::System::{
        RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
        Threading::GetCurrentProcessId,
    };
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.map_err(other)?;
    let mut user = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut user) }.map_err(|error| {
        io::Error::other(format!(
            "no user is signed in to session {session} for file transfer: {error}"
        ))
    })?;
    let user = Handle(user);
    let exe = std::env::current_exe()?;
    let binary = wide(&exe);
    let mut command = wide(format!("\"{}\" {arguments}", exe.display()));
    // 利用者が読めるインストール先を作業フォルダーにする。
    let directory = wide(exe.parent().unwrap_or(&exe));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(w!(r"winsta0\default").0.cast_mut()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let mut environment = std::ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut environment, Some(user.0), false) }.map_err(other)?;
    let result = unsafe {
        CreateProcessAsUserW(
            Some(user.0),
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
    result.map_err(other)?;
    drop(Handle(info.hThread));
    Ok(UserProcess(Handle(info.hProcess)))
}
