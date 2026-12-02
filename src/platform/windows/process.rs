//! サービス、UAC 補助プロセス、更新処理で共通に使う Win32 の小さな部品。

use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation},
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            Services::{
                CloseServiceHandle, SC_HANDLE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
                SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
                SERVICE_STATUS_HANDLE, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
            },
        },
    },
    core::{PCWSTR, PWSTR, w},
};

/// 破棄時に `CloseHandle` するカーネルオブジェクトのハンドル。
pub(crate) struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// 破棄時に `CloseServiceHandle` するサービス制御マネージャーのハンドル。
pub(crate) struct ServiceHandle(pub SC_HANDLE);

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

pub(crate) fn win_error(error: windows::core::Error) -> io::Error {
    io::Error::other(error)
}

/// NUL 終端の UTF-16 文字列。
pub(crate) fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

/// 自プロセスのサービス状態を報告する。実行中だけ停止とシャットダウンを受け付ける。
pub(crate) fn set_service_status(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    exit_code: u32,
) -> io::Result<()> {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: exit_code,
        ..Default::default()
    };
    unsafe { SetServiceStatus(handle, &status) }.map_err(win_error)
}

/// `token` の利用者として `exe` を `winsta0\default` に起動し、プロセスハンドルを返す。
///
/// `arguments` は実行ファイル名の後に続けるコマンドライン。`log` を渡すと、標準出力と
/// 標準エラーをそのファイルへ継承させる。渡さない場合はハンドルを一切継承させない。
pub(crate) fn spawn_as(
    token: HANDLE,
    exe: &Path,
    arguments: &str,
    directory: &Path,
    log: Option<&File>,
) -> io::Result<Handle> {
    let binary = wide(exe);
    let mut command = wide(format!("\"{}\" {arguments}", exe.display()));
    let directory = wide(directory);
    let mut startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(w!("winsta0\\default").0.cast_mut()),
        ..Default::default()
    };
    if let Some(log) = log {
        let handle = HANDLE(log.as_raw_handle());
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .map_err(win_error)?;
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdOutput = handle;
        startup.hStdError = handle;
    }
    let mut info = PROCESS_INFORMATION::default();
    let mut environment = std::ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut environment, Some(token), false) }.map_err(win_error)?;
    let result = unsafe {
        CreateProcessAsUserW(
            Some(token),
            PCWSTR(binary.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            log.is_some(),
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(environment),
            PCWSTR(directory.as_ptr()),
            &startup,
            &mut info,
        )
    };
    let _ = unsafe { DestroyEnvironmentBlock(environment) };
    result.map_err(win_error)?;
    drop(Handle(info.hThread));
    Ok(Handle(info.hProcess))
}
