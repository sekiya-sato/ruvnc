#[cfg(windows)]
mod windows;

use ring::{digest, signature};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};

const LIMIT: usize = 64 * 1024 * 1024;
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(45);
const DOMAIN: &[u8] = b"RUvnc Windows x64 update v1\0";

pub struct Policy([u8; 32]);

impl Policy {
    pub fn read(path: &Path) -> io::Result<Self> {
        fs::read(path)?
            .try_into()
            .map(Self)
            .map_err(|_| invalid("expected a raw 32-byte Ed25519 public key"))
    }
    pub(crate) fn enabled(&self) -> bool {
        cfg!(windows)
    }
}

struct Bundle {
    version: [u8; 12],
    signature: [u8; 64],
    exe: Vec<u8>,
}

pub(crate) fn version_bytes() -> [u8; 12] {
    let version = [
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    ];
    let mut bytes = [0; 12];
    for (value, dest) in version.into_iter().zip(bytes.as_chunks_mut::<4>().0) {
        dest.copy_from_slice(&value.parse::<u32>().unwrap().to_be_bytes());
    }
    bytes
}

fn manifest(version: &[u8; 12], exe: &[u8]) -> Vec<u8> {
    let mut manifest = DOMAIN.to_vec();
    manifest.extend_from_slice(version);
    manifest.extend_from_slice(digest::digest(&digest::SHA256, exe).as_ref());
    manifest
}

fn exe_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > LIMIT {
        return Err(invalid("invalid update executable size"));
    }
    Ok(bytes)
}

// Run from the release workspace. The private key remains on the signing machine.
pub fn keygen(directory: &Path) -> io::Result<()> {
    use ring::signature::KeyPair;
    use std::io::Write;
    fs::create_dir_all(directory)?;
    let private = directory.join("update-private.pk8");
    let key = match fs::File::options()
        .write(true)
        .create_new(true)
        .open(&private)
    {
        Ok(mut file) => {
            let key = signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| io::Error::other("key generation failed"))?;
            file.write_all(key.as_ref())?;
            file.sync_all()?;
            key.as_ref().to_vec()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fs::read(private)?,
        Err(error) => return Err(error),
    };
    let pair = signature::Ed25519KeyPair::from_pkcs8(&key)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let public = directory.join("update-public.bin");
    match fs::read(&public) {
        Ok(bytes) if bytes == pair.public_key().as_ref() => Ok(()),
        Ok(_) => Err(invalid(
            "existing public key does not match the private key",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::write(public, pair.public_key().as_ref())
        }
        Err(error) => Err(error),
    }
}

pub fn sign(key: &Path, output: &Path) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let key = signature::Ed25519KeyPair::from_pkcs8(&fs::read(key)?)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let version = version_bytes();
    let message = manifest(&version, &exe_bytes(&exe)?);
    let signed = key.sign(&message);
    let mut sidecar = version.to_vec();
    sidecar.extend_from_slice(signed.as_ref());
    fs::write(output, sidecar)
}

pub fn verify(key: &Path, sidecar: &Path) -> io::Result<()> {
    let signed: [u8; 76] = fs::read(sidecar)?
        .try_into()
        .map_err(|_| invalid("invalid release signature file"))?;
    let version = version_bytes();
    if signed[..12] != version {
        return Err(invalid("signature file is for a different version"));
    }
    let message = manifest(&version, &exe_bytes(&std::env::current_exe()?)?);
    if !valid_signature(&Policy::read(key)?, &message, &signed[12..]) {
        return Err(invalid("invalid release signature"));
    }
    Ok(())
}

fn valid_signature(policy: &Policy, message: &[u8], signed: &[u8]) -> bool {
    signature::UnparsedPublicKey::new(&signature::ED25519, policy.0)
        .verify(message, signed)
        .is_ok()
}

pub struct UpdatePeer {
    pub(crate) endpoint: super_peer::Endpoint,
    pub(crate) ticket: [u8; 32],
    pub(crate) signature: Option<PathBuf>,
}

use crate::session as super_peer;

impl UpdatePeer {
    pub fn set_signature(&mut self, path: Option<PathBuf>) {
        self.signature = path;
    }

    pub fn upload(&self) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let mut sidecar = exe.as_os_str().to_owned();
        sidecar.push(".sig");
        let path = self
            .signature
            .clone()
            .unwrap_or_else(|| PathBuf::from(sidecar));
        let signed: [u8; 76] = fs::read(path)?
            .try_into()
            .map_err(|_| invalid("invalid release signature file"))?;
        if signed[..12] != version_bytes() {
            return Err(invalid("signature file is for a different version"));
        }
        let exe = exe_bytes(&exe)?;
        super_peer::runtime()?.block_on(async {
            tokio::time::timeout(DEADLINE, async {
                let mut stream = self.endpoint.connect(super_peer::UPDATE_ALPN).await?;
                stream.write_all(&self.ticket).await?;
                stream.flush().await?;
                if stream.read_u8().await? != 0 {
                    return Err(invalid("server refused update"));
                }
                stream.write_all(&signed).await?;
                stream.write_u32(exe.len() as u32).await?;
                stream.write_all(&exe).await?;
                stream.flush().await?;
                match stream.read_u8().await? {
                    0 => Ok(()),
                    2 => Err(invalid("server requires a newer version")),
                    3 => Err(invalid("server rejected the signature")),
                    _ => Err(io::Error::other("server could not stage the update")),
                }
            })
            .await?
        })
    }
}

pub(crate) async fn receive(
    stream: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    policy: &Policy,
    password: &crate::rfb::Password,
    restart: &watch::Sender<bool>,
    mut closed: watch::Receiver<bool>,
) -> io::Result<()> {
    // At most one upload allocates a payload buffer or starts an installer.
    static UPLOAD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(_upload) = UPLOAD.try_acquire() else {
        return status(stream, 1).await;
    };
    if *restart.borrow() {
        return status(stream, 1).await;
    }
    status(stream, 0).await?;
    let bundle = tokio::select! {
        _ = closed.wait_for(|value| *value) => return Ok(()),
        result = tokio::time::timeout(DEADLINE, read_bundle(stream)) => result??,
    };
    if bundle.version <= version_bytes() {
        return status(stream, 2).await;
    }
    let message = manifest(&bundle.version, &bundle.exe);
    if !valid_signature(policy, &message, &bundle.signature) {
        return status(stream, 3).await;
    }
    #[cfg(windows)]
    {
        // ファイルの書き出しと補助プロセスの起動を待つ間も、ほかの接続の中継を止めない。
        let password = password.restart_value();
        let result = tokio::task::spawn_blocking(move || {
            crate::service::submit_update(&bundle.version, &bundle.signature, &bundle.exe)
                .unwrap_or_else(|| windows::stage(&bundle.exe, Some(&password)))
        })
        .await
        .map_err(io::Error::other)
        .flatten();
        if let Err(error) = result {
            crate::log_error!("Server update: {error}");
            return status(stream, 4).await;
        }
        // Once the helper is ready, restart even if the viewer drops the acknowledgment.
        let result = status(stream, 0).await;
        restart.send_replace(true);
        result
    }
    #[cfg(not(windows))]
    status(stream, 4).await
}

async fn read_bundle(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<Bundle> {
    let mut version = [0; 12];
    stream.read_exact(&mut version).await?;
    let mut signature = [0; 64];
    stream.read_exact(&mut signature).await?;
    let size = stream.read_u32().await? as usize;
    if !(1..=LIMIT).contains(&size) {
        return Err(invalid("invalid update executable size"));
    }
    let mut exe = vec![0; size];
    stream.read_exact(&mut exe).await?;
    Ok(Bundle {
        version,
        signature,
        exe,
    })
}

async fn status(stream: &mut (impl AsyncWriteExt + Unpin), code: u8) -> io::Result<()> {
    tokio::time::timeout(crate::session::TIMEOUT, async {
        stream.write_u8(code).await?;
        stream.flush().await
    })
    .await?
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Removes the update handoff variables from the environment. Call first in main.
pub fn take_environment() {
    #[cfg(windows)]
    windows::take_environment();
}

pub fn restart_password() -> Option<String> {
    #[cfg(windows)]
    return windows::restart_password();
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
pub(crate) fn stage_service_bundle(
    mut stream: impl std::io::Read,
    policy: &Policy,
) -> io::Result<()> {
    let mut version = [0; 12];
    let mut signature = [0; 64];
    let mut size = [0; 4];
    stream.read_exact(&mut version)?;
    stream.read_exact(&mut signature)?;
    stream.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if version <= version_bytes() || !(1..=LIMIT).contains(&size) {
        return Err(invalid("invalid service update metadata"));
    }
    let mut exe = vec![0; size];
    stream.read_exact(&mut exe)?;
    if !valid_signature(policy, &manifest(&version, &exe), &signature) {
        return Err(invalid("invalid service update signature"));
    }
    windows::stage(&exe, None)
}

pub fn mark_ready() -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::mark_ready()?;
        crate::service::mark_ready()?;
    }
    Ok(())
}

pub fn apply(args: impl Iterator<Item = std::ffi::OsString>) -> io::Result<()> {
    #[cfg(windows)]
    return windows::apply(args);
    #[cfg(not(windows))]
    {
        let _ = args;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "updates require Windows",
        ))
    }
}
