pub mod audio;
pub mod log;
pub mod rfb;
pub mod session;

/// クライアントの VNC パスワード。`RUVNC_PASSWORD` がなければ入力を求める。
pub fn read_password(target: &str) -> std::io::Result<rfb::Password> {
    let value = match std::env::var("RUVNC_PASSWORD") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => {
            prompt_password(&format!("{target} の VNC パスワードを入力してください。"))?
        }
        Err(error) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
    };
    rfb::Password::new(value.as_bytes())
}

/// VNC パスワードの入力を求める。Windows ではダイアログ、それ以外ではコンソールを使う。
pub fn prompt_password(label: &str) -> std::io::Result<String> {
    #[cfg(windows)]
    {
        platform::windows::prompt_password(label)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "パスワードの入力がキャンセルされました",
            )
        })
    }
    #[cfg(not(windows))]
    {
        let _ = label;
        rpassword::prompt_password("VNC password: ")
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
