use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
        },
        System::{
            Com::CoTaskMemFree,
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
            Services::*,
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetExitCodeProcess, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
                TerminateProcess, WaitForSingleObject,
            },
        },
        UI::Shell::{FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath},
    },
    core::{PCWSTR, PWSTR, w},
};

const NAME: PCWSTR = w!("ruVNC");
const PRIVATE: &str = "service-config";
const CONFIG: &str = "server-arguments";
const PIN: &str = "update-public.bin";
const LOG: &str = "service.log";
const MAX_LOG: u64 = 1024 * 1024;
const GET: u8 = 1;
const READY: u8 = 2;
const UPDATE: u8 = 3;
const MAX_CONFIG: usize = 65_536;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
static STOP: AtomicBool = AtomicBool::new(false);
static LINK: OnceLock<Link> = OnceLock::new();

struct ServiceHandle(SC_HANDLE);
impl Drop for ServiceHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Worker {
    process: Handle,
    session: u32,
    token: [u8; 32],
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            if WaitForSingleObject(self.process.0, 0) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(self.process.0, 0);
                let _ = WaitForSingleObject(self.process.0, 3000);
            }
        }
    }
}

struct Link {
    port: u16,
    token: [u8; 32],
}

fn other(error: windows::core::Error) -> io::Error {
    io::Error::other(error)
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn installed_path() -> io::Result<PathBuf> {
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None) }
        .map_err(other)?;
    let directory = unsafe { std::ffi::OsString::from_wide(path.as_wide()) };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(PathBuf::from(directory).join("ruVNC").join("ruvnc.exe"))
}

pub fn adjacent_file(path: &Path) -> io::Result<String> {
    let dir = installed_path()?.parent().unwrap().to_path_buf();
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::other("certificate or key must be next to ruvnc.exe"))?;
    let actual = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    };
    if fs::canonicalize(actual)? != fs::canonicalize(dir.join(name))?
        || fs::canonicalize(dir.join(name))?.parent() != Some(fs::canonicalize(&dir)?.as_path())
    {
        return Err(io::Error::other(
            "certificate or key must be next to ruvnc.exe",
        ));
    }
    Ok(name.to_owned())
}

pub fn uninstall() -> io::Result<()> {
    let manager = ServiceHandle(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(other)?,
    );
    let service = ServiceHandle(
        unsafe {
            OpenServiceW(
                manager.0,
                NAME,
                SERVICE_STOP | SERVICE_QUERY_STATUS | windows::Win32::Storage::FileSystem::DELETE.0,
            )
        }
        .map_err(other)?,
    );
    wait_stopped(&service)?;
    unsafe { DeleteService(service.0) }.map_err(other)?;
    let exe = installed_path()?;
    let directory = exe.parent().unwrap().join(PRIVATE);
    for file in [CONFIG, PIN, LOG] {
        if let Err(error) = fs::remove_file(directory.join(file))
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    if directory.is_dir() {
        fs::remove_dir(directory)?;
    }
    Ok(())
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (left, right) = (fs::metadata(a)?, fs::metadata(b)?);
    Ok(left.len() == right.len() && fs::read(a)? == fs::read(b)?)
}

fn copy_error(error: io::Error, destination: &Path) -> io::Error {
    match error.raw_os_error() {
        Some(5) => io::Error::new(
            error.kind(),
            format!(
                "{} に書き込めません。管理者として実行してください。",
                destination.display()
            ),
        ),
        Some(32) => io::Error::new(
            error.kind(),
            format!(
                "{} が使用中です。登録済みのサービスを ruvnc.exe server --service-uninstall で削除してから、再度実行してください。",
                destination.display()
            ),
        ),
        _ => io::Error::new(error.kind(), format!("{}: {error}", destination.display())),
    }
}

/// サービス登録の前に、実行中の EXE と参照するファイルを `%ProgramFiles%\ruVNC` へ配置する。
///
/// サービスは SYSTEM 権限で動くため、一般ユーザーが書き換えられる場所の EXE は登録しない。
/// 別のフォルダーから `--service` を実行したときは、ここで保護されたフォルダーへコピーする。
/// 既存のファイルと内容が異なる場合は、上書きしてよいか確認する。
/// 戻り値は配置後にインストール先で使うファイル名 (`sources` と同じ順)。
pub fn stage(sources: &[&Path]) -> io::Result<Vec<PathBuf>> {
    let exe = installed_path()?;
    let directory = exe.parent().unwrap().to_path_buf();
    let current = std::env::current_exe()?;
    let mut plan: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut names = Vec::new();
    let mut add = |source: PathBuf, name: &OsStr| -> io::Result<PathBuf> {
        let destination = directory.join(name);
        if let Some((existing, _)) = plan.iter().find(|(_, d)| *d == destination) {
            if fs::canonicalize(existing)? != fs::canonicalize(&source)?
                && !same_content(existing, &source)?
            {
                return Err(io::Error::other(format!(
                    "同じ名前の別のファイルがあります: {} と {}",
                    existing.display(),
                    source.display()
                )));
            }
        } else {
            plan.push((source, destination));
        }
        Ok(PathBuf::from(name))
    };
    add(current, OsStr::new("ruvnc.exe"))?;
    for source in sources {
        let name = source.file_name().ok_or_else(|| {
            io::Error::other(format!("ファイル名がありません: {}", source.display()))
        })?;
        if !source.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ファイルが見つかりません: {}", source.display()),
            ));
        }
        names.push(add(source.to_path_buf(), name)?);
    }

    // すでにインストール先にあるファイルは、そのまま使う。
    let pending: Vec<_> = plan
        .into_iter()
        .filter(|(source, destination)| {
            !matches!(
                (fs::canonicalize(source), fs::canonicalize(destination)),
                (Ok(a), Ok(b)) if a == b
            )
        })
        .collect();
    let mut replaced = Vec::new();
    let mut copies = Vec::new();
    for (source, destination) in pending {
        if destination.exists() {
            if same_content(&source, &destination)? {
                continue;
            }
            replaced.push(
                destination
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        copies.push((source, destination));
    }
    if copies.is_empty() {
        return Ok(names);
    }
    if !replaced.is_empty() {
        let message = format!(
            "{} にある次のファイルを上書きします。よろしいですか？

{}",
            directory.display(),
            replaced.join(
                "
"
            )
        );
        if !crate::platform::windows::confirm(&message) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "上書きを取り消したため、サービスを登録しませんでした",
            ));
        }
    }
    fs::create_dir_all(&directory).map_err(|error| copy_error(error, &directory))?;
    const REPARSE_POINT: u32 = 0x400;
    if fs::symlink_metadata(&directory)?.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::Error::other(format!(
            "{} がリンクのため配置できません",
            directory.display()
        )));
    }
    for (source, destination) in copies {
        fs::copy(&source, &destination).map_err(|error| copy_error(error, &destination))?;
        crate::log_info!("配置: {} -> {}", source.display(), destination.display());
    }
    Ok(names)
}

pub fn install(args: Vec<String>, update_key: Option<&Path>) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = installed_path()?;
    let parent = exe.parent().unwrap();
    const REPARSE_POINT: u32 = 0x400;
    if fs::symlink_metadata(parent)?.file_attributes() & REPARSE_POINT != 0
        || fs::symlink_metadata(&exe)?.file_attributes() & REPARSE_POINT != 0
        || !same_content(&std::env::current_exe()?, &exe)?
    {
        return Err(io::Error::other(format!(
            "install the executable at {} before registering the service",
            exe.display()
        )));
    }
    let manager = ServiceHandle(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE) }
            .map_err(other)?,
    );
    let directory = exe.parent().unwrap().join(PRIVATE);
    let cwd = exe.parent().unwrap();
    let cwd = cwd
        .to_str()
        .ok_or_else(|| io::Error::other("service work directory is not Unicode"))?;
    if std::iter::once(cwd)
        .chain(args.iter().map(String::as_str))
        .any(|part| part.is_empty() || part.contains(['\r', '\n', '\0']))
    {
        return Err(io::Error::other("invalid service arguments"));
    }
    let config = std::iter::once(cwd)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    if config.len() > MAX_CONFIG {
        return Err(io::Error::other("service arguments too long"));
    }
    let key = update_key
        .map(|path| fs::read(exe.parent().unwrap().join(adjacent_file(path)?)))
        .transpose()?;
    if let Some(bytes) = &key
        && bytes.len() != 32
    {
        return Err(io::Error::other("invalid update public key"));
    }
    fs::create_dir(&directory)?;
    let mut files_created = true;
    let result = (|| {
        let system = std::env::var_os("SystemRoot")
            .ok_or_else(|| io::Error::other("SystemRoot is missing"))?;
        let status = Command::new(PathBuf::from(system).join("System32").join("icacls.exe"))
            .arg(&directory)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
            ])
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(
                "could not protect the service configuration directory",
            ));
        }
        fs::write(directory.join(CONFIG), config)?;
        if let Some(key) = key {
            fs::write(directory.join(PIN), key)?;
        }
        let invocation = wide(format!("\"{}\" run-service", exe.display()));
        let service = ServiceHandle(
            unsafe {
                CreateServiceW(
                    manager.0,
                    NAME,
                    NAME,
                    SERVICE_START,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(invocation.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
            }
            .map_err(other)?,
        );
        files_created = false; // SCM now owns the persisted configuration.
        unsafe { StartServiceW(service.0, None) }.map_err(other)
    })();
    if files_created {
        for file in [CONFIG, PIN] {
            let _ = fs::remove_file(directory.join(file));
        }
        let _ = fs::remove_dir(directory);
    }
    result
}

pub fn dispatch() -> io::Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(NAME.0.cast_mut()),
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

unsafe extern "system" fn service_main(count: u32, values: *mut PWSTR) {
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerW(NAME, Some(control)) }) else {
        return;
    };
    let attempt = if count == 2 && !values.is_null() {
        let text = unsafe { (*values.add(1)).to_string() }.ok();
        text.filter(|name| valid_stage(name))
    } else {
        None
    };
    let result =
        set_status(status, SERVICE_RUNNING, 0).and_then(|()| supervise(attempt.as_deref()));
    let _ = set_status(status, SERVICE_STOPPED, u32::from(result.is_err()));
}

fn set_status(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    code: u32,
) -> io::Result<()> {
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
    unsafe { SetServiceStatus(handle, &status) }.map_err(other)
}

fn valid_stage(name: &str) -> bool {
    name.strip_prefix("ruvnc-update-")
        .is_some_and(|tail| tail.len() == 32 && tail.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) fn start(attempt: &str) -> io::Result<()> {
    if !valid_stage(attempt) {
        return Err(io::Error::other("invalid service update directory"));
    }
    let manager = ServiceHandle(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(other)?,
    );
    let service =
        ServiceHandle(unsafe { OpenServiceW(manager.0, NAME, SERVICE_START) }.map_err(other)?);
    let argument = wide(attempt);
    unsafe { StartServiceW(service.0, Some(&[PCWSTR(argument.as_ptr())])) }.map_err(other)
}

pub(crate) fn stop() -> io::Result<()> {
    let manager = ServiceHandle(
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map_err(other)?,
    );
    let service = ServiceHandle(
        unsafe { OpenServiceW(manager.0, NAME, SERVICE_STOP | SERVICE_QUERY_STATUS) }
            .map_err(other)?,
    );
    wait_stopped(&service)
}

fn wait_stopped(service: &ServiceHandle) -> io::Result<()> {
    let mut status = SERVICE_STATUS::default();
    let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        unsafe { QueryServiceStatus(service.0, &mut status) }.map_err(other)?;
        if status.dwCurrentState == SERVICE_STOPPED {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("the service did not stop"));
        }
        thread::sleep(Duration::from_millis(150));
    }
}

/// 保護されたサービス設定フォルダーのログ。SYSTEM と管理者だけが読める。
fn open_log(parent: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(parent.join(PRIVATE).join(LOG))
}

fn service_log(parent: &Path, message: &str) {
    if let Ok(mut file) = open_log(parent)
        && file.metadata().is_ok_and(|meta| meta.len() < MAX_LOG)
    {
        let _ = writeln!(
            file,
            "{} [service pid {}] {message}",
            crate::log::timestamp(),
            std::process::id()
        );
    }
}

fn supervise(attempt: Option<&str>) -> io::Result<()> {
    let exe = installed_path()?;
    let parent = exe.parent().unwrap();
    let log = parent.join(PRIVATE).join(LOG);
    if fs::metadata(&log).is_ok_and(|meta| meta.len() >= MAX_LOG) {
        let _ = fs::remove_file(&log);
    }
    service_log(
        parent,
        concat!("ruVNC ", env!("CARGO_PKG_VERSION"), " service started"),
    );
    let config = fs::read_to_string(parent.join(PRIVATE).join(CONFIG))?;
    let cwd = config
        .lines()
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::other("service configuration missing work directory"))?;
    let pin = parent.join(PRIVATE).join(PIN);
    let policy = pin
        .is_file()
        .then(|| crate::update::Policy::read(&pin))
        .transpose()?;
    // --uac 付きで登録したときだけ、ワーカーを SYSTEM トークンで起動し UAC 画面を扱わせる。
    let secure = config
        .lines()
        .skip(1)
        .any(|line| line == "--secure-desktop");
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let mut worker: Option<Worker> = None;
    let mut next_start = Instant::now();
    while !STOP.load(Ordering::Acquire) {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(w) = &worker {
            if unsafe { WaitForSingleObject(w.process.0, 0) } == WAIT_OBJECT_0 {
                let mut code = 0;
                let _ = unsafe { GetExitCodeProcess(w.process.0, &mut code) };
                service_log(parent, &format!("worker exited with code {code:#x}"));
                worker = None;
            } else if w.session != session {
                service_log(parent, &format!("console session changed to {session}"));
                worker = None;
            }
        }
        if worker.is_none() && session != u32::MAX && Instant::now() >= next_start {
            worker = match launch_worker(&exe, Path::new(cwd), session, port, secure) {
                Ok(started) => {
                    service_log(
                        parent,
                        &format!(
                            "worker started in session {session} as {}",
                            if secure {
                                "SYSTEM (--uac)"
                            } else {
                                "the console user"
                            }
                        ),
                    );
                    Some(started)
                }
                Err(error) => {
                    service_log(parent, &format!("could not start the worker: {error}"));
                    None
                }
            };
            next_start = Instant::now() + Duration::from_secs(2);
        }
        if let Some(worker) = &worker
            && let Ok((mut stream, _)) = listener.accept()
            && let Ok(true) = handle(
                &mut stream,
                worker,
                &config,
                parent,
                policy.as_ref(),
                attempt,
            )
        {
            // Let the worker acknowledge the request to its TLS peer before stopping.
            unsafe { WaitForSingleObject(worker.process.0, 8000) };
            return Ok(());
        }
        thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}

fn launch_worker(
    exe: &Path,
    cwd: &Path,
    session: u32,
    port: u16,
    secure: bool,
) -> io::Result<Worker> {
    let user = if secure {
        Handle(crate::uac::system_token(session)?)
    } else {
        let mut user = HANDLE::default();
        unsafe { WTSQueryUserToken(session, &mut user) }.map_err(other)?;
        Handle(user)
    };
    let mut token = [0u8; 32];
    getrandom::fill(&mut token).map_err(io::Error::other)?;
    let secret: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
    let binary = wide(exe);
    let directory = wide(cwd);
    let mut command = wide(format!(
        "\"{}\" service-worker {port} {secret}",
        exe.display()
    ));
    // ワーカーの標準出力とエラー出力をサービスのログへ渡す。
    let log = open_log(exe.parent().unwrap())?;
    let log_handle = HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(&log));
    unsafe { SetHandleInformation(log_handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        .map_err(other)?;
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
    unsafe { CreateEnvironmentBlock(&mut environment, Some(user.0), false) }.map_err(other)?;
    let result = unsafe {
        CreateProcessAsUserW(
            Some(user.0),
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
    Ok(Worker {
        process: Handle(info.hProcess),
        session,
        token,
    })
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

fn handle(
    stream: &mut TcpStream,
    worker: &Worker,
    config: &str,
    parent: &Path,
    policy: Option<&crate::update::Policy>,
    attempt: Option<&str>,
) -> io::Result<bool> {
    configure(stream)?;
    let mut hello = [0; 33];
    stream.read_exact(&mut hello)?;
    if !bool::from(hello[..32].ct_eq(&worker.token)) {
        return Ok(false);
    }
    match hello[32] {
        GET => {
            stream.write_all(&(config.len() as u32).to_be_bytes())?;
            stream.write_all(config.as_bytes())?;
        }
        READY => {
            if let Some(name) = attempt {
                let directory = parent.join(name);
                if directory.join("armed").is_file()
                    && let Ok(file) = fs::File::create_new(directory.join("ready"))
                {
                    drop(file);
                    thread::spawn(move || {
                        let deadline = Instant::now() + Duration::from_secs(40);
                        while !directory.join("finalized").exists() {
                            if Instant::now() >= deadline {
                                return;
                            }
                            thread::sleep(Duration::from_millis(200));
                        }
                        thread::sleep(Duration::from_secs(2));
                        for name in ["helper.exe", "armed", "ready", "new.exe", "finalized"] {
                            let _ = fs::remove_file(directory.join(name));
                        }
                        let _ = fs::remove_dir(directory);
                    });
                }
            }
            stream.write_all(&[0])?;
        }
        UPDATE => {
            let result = policy
                .ok_or_else(|| io::Error::other("service updates are disabled"))
                .and_then(|policy| crate::update::stage_service_bundle(&mut *stream, policy));
            let success = result.is_ok();
            let _ = stream.write_all(&[u8::from(!success)]);
            result?;
            return Ok(true);
        }
        _ => (),
    }
    Ok(false)
}

impl Link {
    fn connect(&self, action: u8) -> io::Result<TcpStream> {
        let mut stream =
            TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), IO_TIMEOUT)?;
        configure(&stream)?;
        stream.write_all(&self.token)?;
        stream.write_all(&[action])?;
        Ok(stream)
    }
}

pub fn worker_configuration(port: u16, secret: &str) -> io::Result<Vec<String>> {
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid service worker token"));
    }
    let mut token = [0; 32];
    for (index, byte) in token.iter_mut().enumerate() {
        *byte =
            u8::from_str_radix(&secret[index * 2..index * 2 + 2], 16).map_err(io::Error::other)?;
    }
    let link = Link { port, token };
    let mut stream = link.connect(GET)?;
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_CONFIG {
        return Err(io::Error::other("service configuration too large"));
    }
    let mut data = vec![0; length];
    stream.read_exact(&mut data)?;
    let config = String::from_utf8(data).map_err(io::Error::other)?;
    LINK.set(link)
        .map_err(|_| io::Error::other("service worker is already configured"))?;
    Ok(config.lines().skip(1).map(str::to_owned).collect())
}

pub(crate) fn mark_ready() -> io::Result<()> {
    if let Some(link) = LINK.get() {
        let mut stream = link.connect(READY)?;
        let mut status = [0];
        stream.read_exact(&mut status)?;
        if status != [0] {
            return Err(io::Error::other("service did not accept readiness"));
        }
    }
    Ok(())
}

pub(crate) fn submit_update(
    version: &[u8; 12],
    signature: &[u8; 64],
    exe: &[u8],
) -> Option<io::Result<()>> {
    let link = LINK.get()?;
    Some((|| {
        let mut stream = link.connect(UPDATE)?;
        stream.write_all(version)?;
        stream.write_all(signature)?;
        stream.write_all(&(exe.len() as u32).to_be_bytes())?;
        stream.write_all(exe)?;
        let mut status = [0];
        stream.read_exact(&mut status)?;
        if status == [0] {
            Ok(())
        } else {
            Err(io::Error::other("service refused to stage the update"))
        }
    })())
}
