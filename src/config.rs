use ruvnc::session::TlsFiles;
use serde::Deserialize;
use std::{
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub client: ClientConfig,
    pub server: ServerConfig,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsConfig {
    pub ca: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl From<TlsConfig> for TlsFiles {
    fn from(tls: TlsConfig) -> Self {
        Self {
            ca: tls.ca,
            cert: tls.cert,
            key: tls.key,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    pub target: Option<String>,
    pub password: Option<String>,
    pub encoding: Option<String>,
    pub quality: Option<u8>,
    pub lossless: bool,
    pub audio: bool,
    pub audio_port: Option<u16>,
    pub view_only: bool,
    pub stats: bool,
    pub tls: TlsConfig,
    pub update_signature: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: Option<IpAddr>,
    pub port: Option<u16>,
    pub password: Option<String>,
    pub display: Option<u32>,
    pub view_only: bool,
    pub test_pattern: bool,
    pub allow_sas: bool,
    pub tls: TlsConfig,
    pub allow_client: Vec<PathBuf>,
    pub enable_audio: bool,
    pub audio_port: Option<u16>,
    pub enable_file_transfer: bool,
    pub update_key: Option<PathBuf>,
}

impl Config {
    pub fn load() -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let directory = executable
            .parent()
            .ok_or_else(|| io::Error::other("missing executable directory"))?;
        let path = directory.join("ruvnc.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{}: {error}", path.display()),
                ));
            }
        };
        let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        let mut config: Self = serde_json::from_slice(json).map_err(|error| {
            // A JSON parser error can quote an invalid value; do not log settings such as passwords.
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: invalid setting (line {}, column {})",
                    path.display(),
                    error.line(),
                    error.column()
                ),
            )
        })?;
        for tls in [&mut config.client.tls, &mut config.server.tls] {
            for path in [&mut tls.ca, &mut tls.cert, &mut tls.key]
                .into_iter()
                .flatten()
            {
                resolve(directory, path);
            }
        }
        for path in &mut config.server.allow_client {
            resolve(directory, path);
        }
        for path in [
            &mut config.client.update_signature,
            &mut config.server.update_key,
        ]
        .into_iter()
        .flatten()
        {
            resolve(directory, path);
        }
        Ok(config)
    }
}

fn resolve(directory: &Path, path: &mut PathBuf) {
    if path.is_relative() {
        *path = directory.join(&*path);
    }
}
