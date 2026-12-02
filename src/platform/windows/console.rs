//! GUI サブシステムの EXE でのコンソールの扱い。
//!
//! ruvnc.exe はダブルクリックでコンソールを開かないよう GUI サブシステムでビルドする。
//! - コマンドラインから起動したときは呼び出し元のコンソールに接続し、出力をそこへ書く。
//! - サービスのワーカーなど標準ハンドルがリダイレクト済みのときは、そのまま使う。
//! - 前面で動くサーバーをダブルクリックしたときは、新しいコンソールを開いてログを表示する。

use std::sync::atomic::{AtomicBool, Ordering};

use windows::{
    Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
        System::Console::{
            ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
            STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        },
    },
    core::w,
};

static CONSOLE: AtomicBool = AtomicBool::new(false);

fn valid(kind: STD_HANDLE) -> bool {
    unsafe { GetStdHandle(kind) }.is_ok_and(|handle| !handle.is_invalid() && !handle.0.is_null())
}

/// 標準出力か標準エラーが使えるか (コンソールまたはリダイレクト)。
pub fn has_output() -> bool {
    CONSOLE.load(Ordering::Acquire) || valid(STD_OUTPUT_HANDLE) || valid(STD_ERROR_HANDLE)
}

/// 使えない標準ハンドルだけを、接続したコンソールに向ける。
fn bind_console_handles() {
    let open = |name: windows::core::PCWSTR, access: u32| -> Option<HANDLE> {
        unsafe {
            CreateFileW(
                name,
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .ok()
    };
    for kind in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if !valid(kind)
            && let Some(handle) = open(w!("CONOUT$"), GENERIC_READ.0 | GENERIC_WRITE.0)
        {
            let _ = unsafe { SetStdHandle(kind, handle) };
        }
    }
    if !valid(STD_INPUT_HANDLE)
        && let Some(handle) = open(w!("CONIN$"), GENERIC_READ.0 | GENERIC_WRITE.0)
    {
        let _ = unsafe { SetStdHandle(STD_INPUT_HANDLE, handle) };
    }
    CONSOLE.store(true, Ordering::Release);
}

/// 起動直後に呼ぶ。コマンドラインからの起動なら呼び出し元のコンソールに接続する。
pub fn attach_parent() {
    if valid(STD_OUTPUT_HANDLE) && valid(STD_ERROR_HANDLE) {
        return;
    }
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok() {
        bind_console_handles();
    }
}

/// 出力先がなければ新しいコンソールを開く (前面サーバーをダブルクリックしたとき)。
pub fn ensure_console() {
    if has_output() {
        return;
    }
    if unsafe { AllocConsole() }.is_ok() {
        bind_console_handles();
    }
}
