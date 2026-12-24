pub mod audio;
pub mod brynhildr;
pub mod log;
pub mod remote;
pub mod rfb;
pub mod session;

/// VNC 認証で使えるパスワードの長さ。
pub const MAX_VNC_PASSWORD: usize = 8;

/// クライアントのパスワード。`RUVNC_PASSWORD` がなければ、`limit` 文字までの入力を求める。
pub fn read_password(target: &str, kind: &str, limit: usize) -> std::io::Result<String> {
    match std::env::var("RUVNC_PASSWORD") {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => prompt(
            &format!("{target} の {kind} パスワードを入力してください。"),
            limit,
        ),
        Err(error) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
    }
}

/// VNC パスワードの入力を求める。Windows ではダイアログ、それ以外ではコンソールを使う。
pub fn prompt_password(label: &str) -> std::io::Result<String> {
    prompt(label, MAX_VNC_PASSWORD)
}

fn prompt(label: &str, limit: usize) -> std::io::Result<String> {
    #[cfg(windows)]
    {
        platform::windows::prompt_password(label, limit)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "パスワードの入力がキャンセルされました",
            )
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (label, limit);
        rpassword::prompt_password("Password: ")
    }
}
pub mod platform;
#[cfg(windows)]
pub mod service;
pub mod transfer;
#[cfg(windows)]
pub mod uac;
pub mod update;
pub mod web;
