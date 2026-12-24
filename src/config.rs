use ruvnc::session::TlsFiles;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// 定義されていない項目。読み込みでは無視し、項目名だけをログに残す。
pub(crate) type Unknown = BTreeMap<String, serde::de::IgnoredAny>;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client: Option<ClientSection>,
    pub server: Option<ServerConfig>,
    #[serde(flatten)]
    pub(crate) unknown: Unknown,
    /// 無視した項目の場所 (`client.connections[0].foo` など)。
    #[serde(skip)]
    pub ignored: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TlsConfig {
    pub ca: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    #[serde(flatten)]
    pub(crate) unknown: Unknown,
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

/// 接続先を書かないときの接続先。
pub const DEFAULT_TARGET: &str = "127.0.0.1";

#[derive(Deserialize)]
#[serde(untagged)]
pub enum ClientSection {
    Multiple(ClientConnections),
    Single(Box<ClientConfig>),
}

#[derive(Deserialize)]
pub struct ClientConnections {
    /// 全接続先で共通に使うクライアント証明書と CA。接続先ごとの `tls` の項目が優先される。
    #[serde(default)]
    pub tls: TlsConfig,
    pub connections: Vec<ClientConfig>,
    #[serde(flatten)]
    pub(crate) unknown: Unknown,
}

/// 接続先との通信方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// ruVNC と UltraVNC などの VNC サーバー。
    #[default]
    Ruvnc,
    /// Brynhildr 2 のパブリックモード。
    Brynhildr,
}

impl std::str::FromStr for Protocol {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "ruvnc" => Ok(Self::Ruvnc),
            "brynhildr" => Ok(Self::Brynhildr),
            _ => Err("unsupported protocol; use ruvnc or brynhildr".into()),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub name: Option<String>,
    /// 通信方式。省略時は `"ruvnc"`。
    pub protocol: Protocol,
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
    /// 音声に合わせて映像の表示を遅らせる。"off"、"auto"、または 0–1000 (ms)。省略時はオフ。
    pub video_delay: Option<VideoDelaySetting>,
    /// 接続先でメディアを再生している間だけ映像を遅らせる。省略時は `false`。
    pub video_delay_media_only: bool,
    pub view_only: bool,
    /// クリップボード共有の初期状態。省略時は有効。メニューで切り替えられる。
    pub clipboard: Option<bool>,
    pub stats: bool,
    /// AI 操作 (`ruvnc mcp`) を許可して接続する。省略時は `false`。Windows ではメニューで切り替えられる。
    pub mcp: bool,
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
    /// この大きさ (MiB) 以上のファイル転送は、始める前に確かめる。省略時は 1024。
    pub transfer_warn_mb: Option<u64>,
    #[serde(flatten)]
    pub(crate) unknown: Unknown,
}

/// `video_delay` は文字列 ("off" / "auto") でも数値 (ms) でも書ける。
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum VideoDelaySetting {
    Milliseconds(u32),
    Text(String),
}

impl VideoDelaySetting {
    pub fn choice(&self) -> Result<ruvnc::audio::DelayChoice, String> {
        match self {
            Self::Milliseconds(ms) => ms.to_string().parse(),
            Self::Text(text) => text.parse(),
        }
    }
}

#[cfg(not(windows))]
type ServerConfig = serde::de::IgnoredAny;

#[cfg(windows)]
#[derive(Default, Deserialize)]
#[serde(default)]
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
    /// Web クライアント (PWA) 用の待ち受けポート。127.0.0.1 だけで待ち受ける。省略時は無効。
    pub web_port: Option<u16>,
    /// PWA のファイルを置いたフォルダー。省略時は EXE と同じ場所の `web`。
    pub web_root: Option<PathBuf>,
    #[serde(flatten)]
    pub(crate) unknown: Unknown,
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
        let mut config = Self::parse(json).map_err(|error| {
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
                    // Brynhildr は TLS を使わないので、共通の設定は当てはめない。
                    if client.protocol == Protocol::Ruvnc {
                        client.tls.inherit(&clients.tls);
                    }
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

    /// JSON を読み、定義されていない項目の場所を `ignored` に集める。
    fn parse(json: &[u8]) -> serde_json::Result<Self> {
        let mut config: Self = serde_json::from_slice(json)?;
        let mut ignored = Vec::new();
        note(&mut ignored, "", &config.unknown);
        match &config.client {
            Some(ClientSection::Single(client)) => client.note(&mut ignored, "client."),
            Some(ClientSection::Multiple(clients)) => {
                note(&mut ignored, "client.", &clients.unknown);
                note(&mut ignored, "client.tls.", &clients.tls.unknown);
                for (index, client) in clients.connections.iter().enumerate() {
                    client.note(&mut ignored, &format!("client.connections[{index}]."));
                }
            }
            None => (),
        }
        #[cfg(windows)]
        if let Some(server) = &config.server {
            note(&mut ignored, "server.", &server.unknown);
            note(&mut ignored, "server.tls.", &server.tls.unknown);
        }
        config.ignored = ignored;
        Ok(config)
    }

    /// 無視した項目をログに残す。値はパスワードの可能性があるため書かない。
    pub fn log_ignored(ignored: &[String]) {
        for name in ignored {
            ruvnc::log_info!("ruvnc.json: ignored unknown setting {name}");
        }
    }
}

impl ClientSection {
    pub fn connections(&self) -> &[ClientConfig] {
        match self {
            Self::Multiple(clients) => &clients.connections,
            Self::Single(client) => std::slice::from_ref(client),
        }
    }
}

impl ClientConfig {
    /// 選択画面、ウィンドウのタイトル、AI 操作で使う接続名。`name` がなければ `target`。
    pub fn label(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or(self.target.as_deref())
            .unwrap_or(DEFAULT_TARGET)
    }

    fn note(&self, ignored: &mut Vec<String>, prefix: &str) {
        note(ignored, prefix, &self.unknown);
        note(ignored, &format!("{prefix}tls."), &self.tls.unknown);
    }
}

fn note(ignored: &mut Vec<String>, prefix: &str, unknown: &Unknown) {
    ignored.extend(unknown.keys().map(|key| format!("{prefix}{key}")));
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
    fn unknown_settings_are_ignored_and_reported() {
        let json = r#"{
            "comment": "memo",
            "client": {
                "tls": { "ca": "ca.pem", "pin": "x" },
                "future": 1,
                "connections": [
                    { "target": "127.0.0.1::15901", "quality": 5, "new_option": { "a": [1, 2] } },
                    { "target": "127.0.0.1::15902", "tls": { "cert": "c.pem", "extra": true } }
                ]
            }
        }"#;
        let config = Config::parse(json.as_bytes()).unwrap();
        assert_eq!(
            config.ignored,
            [
                "comment",
                "client.future",
                "client.tls.pin",
                "client.connections[0].new_option",
                "client.connections[1].tls.extra",
            ]
        );
        let Some(ClientSection::Multiple(clients)) = config.client else {
            panic!("expected connections");
        };
        assert_eq!(clients.connections[0].quality, Some(5));
        assert_eq!(clients.tls.ca.as_deref(), Some(Path::new("ca.pem")));

        let single = Config::parse(br#"{ "client": { "target": "a", "later": 1 } }"#).unwrap();
        assert_eq!(single.ignored, ["client.later"]);
        assert!(matches!(single.client, Some(ClientSection::Single(_))));
        // A known setting with the wrong type still stops loading.
        assert!(Config::parse(br#"{ "client": { "target": "a", "quality": "high" } }"#).is_err());
    }

    #[test]
    fn protocol_defaults_to_ruvnc() {
        let protocol = |json: &str| {
            Config::parse(json.as_bytes())
                .map(|config| config.client.unwrap().connections()[0].protocol)
        };
        assert_eq!(
            protocol(r#"{ "client": { "target": "a" } }"#).unwrap(),
            Protocol::Ruvnc
        );
        assert_eq!(
            protocol(r#"{ "client": { "target": "a", "protocol": "brynhildr" } }"#).unwrap(),
            Protocol::Brynhildr
        );
        assert!(protocol(r#"{ "client": { "target": "a", "protocol": "rdp" } }"#).is_err());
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
        let config = Config::parse(json.as_bytes()).unwrap();
        assert!(config.ignored.is_empty());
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
