pub mod audio;
pub mod log;
pub mod rfb;
pub mod session;

pub fn read_password() -> std::io::Result<rfb::Password> {
    let value = match std::env::var("RUVNC_PASSWORD") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => rpassword::prompt_password("VNC password: ")?,
        Err(error) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
    };
    rfb::Password::new(value.as_bytes())
}
pub mod platform;
#[cfg(windows)]
pub mod service;
pub mod transfer;
#[cfg(windows)]
pub mod uac;
pub mod update;
