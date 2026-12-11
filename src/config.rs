use ruvnc::session::TlsFiles;
use serde::Deserialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub client: Option<ClientSection>,
    pub server: Option<ServerConfig>,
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

#[derive(Deserialize)]
#[serde(untagged)]
pub enum ClientSection {
    Multiple(ClientConnections),
    Single(Box<ClientConfig>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConnections {
    /// 全接続先で共通に使うクライアント証明書と CA。接続先ごとの `tls` の項目が優先される。
    #[serde(default)]
    pub tls: TlsConfig,
    pub connections: Vec<ClientConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    pub name: Option<String>,
    pub target: Option<String>,
    pub password: Option<String>,
    pub encoding: Option<String>,
    pub quality: Option<u8>,
    /// 回線に合わせて JPEG 画質を下げる。省略時は `quality` を書かないときだけ有効。
    pub adaptive_quality: Option<bool>,
    /// 回線に合わせて下げるときの下限 (0–9)。省略時は 1。
    pub min_quality: Option<u8>,
    pub lossless: bool,
    pub audio: bool,
    pub audio_port: Option<u16>,
    pub view_only: bool,
    /// クリップボード共有の初期状態。省略時は有効。メニューで切り替えられる。
    pub clipboard: Option<bool>,
    pub stats: bool,
    /// ログの追記先。相対パスは実行ファイルのフォルダーから。
    pub log_file: Option<PathBuf>,
    pub tls: TlsConfig,
    pub update_signature: Option<PathBuf>,
    /// 接続前に Wake-on-LAN のマジックパケットを送る接続先の MAC アドレス。
    pub wake_mac: Option<String>,
    /// マジックパケットの宛先。省略時は 255.255.255.255。
    pub wake_broadcast: Option<std::net::IpAddr>,
    /// 接続前に実行するコマンド (先頭がプログラム)。SSH 転送の先の LAN で起こす場合に使う。
    pub wake_command: Vec<String>,
    /// 起動を待つ秒数。省略時は 90。
    pub wake_wait: Option<u64>,
}

#[cfg(not(windows))]
type ServerConfig = serde::de::IgnoredAny;

#[cfg(windows)]
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: Option<std::net::IpAddr>,
    pub port: Option<u16>,
    pub password: Option<String>,
    pub display: Option<u32>,
    pub view_only: bool,
    pub test_pattern: bool,
    pub allow_sas: bool,
    /// 待ち受け中に PC のスリープを防ぐ。スリープ中は接続できないため。
    pub prevent_sleep: bool,
    pub tls: TlsConfig,
    // 既存の設定ファイルを読み込むために残す。
    pub allow_client: Vec<PathBuf>,
    pub enable_audio: bool,
    pub audio_port: Option<u16>,
    pub enable_file_transfer: bool,
    pub gpu_kbps: Option<u32>,
    pub update_key: Option<PathBuf>,
    /// 省略時は `--service` で登録するときだけ有効 (UltraVNC と同じく SYSTEM でワーカーを動かす)。
    pub uac: Option<bool>,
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
        let profiles = match &mut config.client {
            Some(ClientSection::Single(client)) => std::slice::from_mut(client.as_mut()),
            Some(ClientSection::Multiple(clients)) => {
                clients.tls.resolve_paths(directory);
                for client in &mut clients.connections {
                    client.tls.inherit(&clients.tls);
                }
                clients.connections.as_mut_slice()
            }
            None => &mut [],
        };
        for client in profiles {
            client.tls.resolve_paths(directory);
            for path in [&mut client.update_signature, &mut client.log_file]
                .into_iter()
                .flatten()
            {
                resolve(directory, path);
            }
        }
        #[cfg(windows)]
        if let Some(server) = &mut config.server {
            server.tls.resolve_paths(directory);
            if let Some(path) = &mut server.update_key {
                resolve(directory, path);
            }
        }
        Ok(config)
    }
}

impl TlsConfig {
    /// 未指定の項目を共通設定から補う。
    fn inherit(&mut self, shared: &Self) {
        for (own, common) in [
            (&mut self.ca, &shared.ca),
            (&mut self.cert, &shared.cert),
            (&mut self.key, &shared.key),
        ] {
            if own.is_none() {
                own.clone_from(common);
            }
        }
    }

    fn resolve_paths(&mut self, directory: &Path) {
        for path in [&mut self.ca, &mut self.cert, &mut self.key]
            .into_iter()
            .flatten()
        {
            resolve(directory, path);
        }
    }
}

fn resolve(directory: &Path, path: &mut PathBuf) {
    if path.is_relative() {
        *path = directory.join(&*path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_inherit_shared_tls_unless_overridden() {
        let json = r#"{
            "client": {
                "tls": { "ca": "ca.pem", "cert": "client.pem", "key": "client-key.pem" },
                "connections": [
                    { "name": "a", "target": "127.0.0.1::15901" },
                    { "name": "b", "target": "127.0.0.1::15902", "tls": { "cert": "other.pem" } }
                ]
            }
        }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        let Some(ClientSection::Multiple(mut clients)) = config.client else {
            panic!("expected connections");
        };
        for client in &mut clients.connections {
            client.tls.inherit(&clients.tls);
        }
        let [a, b] = clients.connections.as_slice() else {
            panic!("expected two connections");
        };
        assert_eq!(a.tls.cert.as_deref(), Some(Path::new("client.pem")));
        assert_eq!(a.tls.ca.as_deref(), Some(Path::new("ca.pem")));
        assert_eq!(b.tls.cert.as_deref(), Some(Path::new("other.pem")));
        assert_eq!(b.tls.key.as_deref(), Some(Path::new("client-key.pem")));
    }

    #[test]
    fn client_reads_log_and_quality_settings() {
        let json = r#"{ "client": {
            "target": "127.0.0.1::15901",
            "quality": 6,
            "adaptive_quality": true,
            "min_quality": 3,
            "stats": true,
            "log_file": "ruvnc-client.log"
        } }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        let Some(ClientSection::Single(client)) = config.client else {
            panic!("expected one client");
        };
        assert_eq!(client.quality, Some(6));
        assert_eq!(client.adaptive_quality, Some(true));
        assert_eq!(client.min_quality, Some(3));
        assert!(client.stats);
        assert_eq!(
            client.log_file.as_deref(),
            Some(Path::new("ruvnc-client.log"))
        );
    }
}
