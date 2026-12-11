mod server;

pub use server::{ServerOptions, serve};

use rustls::client::{
    danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    verify_server_cert_signed_by_trust_anchor,
};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, ServerConfig,
    SignatureScheme,
};
use std::fs::File;
use std::io::{self, BufReader};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::rfb::{Client, ClientOptions, Password};

const RFB_ALPN: &[u8] = b"ruvnc-rfb/1";
const RFB_V2_ALPN: &[u8] = b"ruvnc-rfb/2";
pub(crate) const FILE_ALPN: &[u8] = b"ruvnc-file/1";
const AUDIO_ALPN: &[u8] = b"ruvnc-audio/1";
const AUDIO_CONTROL_ALPN: &[u8] = b"ruvnc-audio/2";
/// `ruvnc-audio/2` with each frame tagged, so track information can travel between packets.
const AUDIO_METADATA_ALPN: &[u8] = b"ruvnc-audio/3";
pub(crate) const TIMEOUT: Duration = Duration::from_secs(6);
const EMPTY_TICKET: [u8; 32] = [0; 32];
/// Buffer for the screen direction of the TLS tunnel (server to viewer). tokio's default
/// of 8 KiB splits each framebuffer update into many reads, writes and TLS records.
const SCREEN_BUFFER: usize = 256 * 1024;
/// Buffer for the input direction (viewer to server): requests, keys and pointer events.
const INPUT_BUFFER: usize = 16 * 1024;

#[derive(Debug)]
struct CaServerVerifier {
    roots: RootCertStore,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for CaServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        // ruVNC trusts the configured CA independently of the TCP destination.
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(end_entity)?,
            &self.roots,
            intermediates,
            now,
            self.algorithms.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[derive(Default)]
pub struct TlsFiles {
    pub ca: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl TlsFiles {
    pub fn configured(&self) -> bool {
        self.ca.is_some() || self.cert.is_some() || self.key.is_some()
    }

    fn material(
        &self,
    ) -> io::Result<(
        RootCertStore,
        Vec<CertificateDer<'static>>,
        PrivateKeyDer<'static>,
    )> {
        let (Some(ca), Some(cert), Some(key)) = (&self.ca, &self.cert, &self.key) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS requires --tls-ca, --tls-cert and --tls-key",
            ));
        };
        let mut roots = RootCertStore::empty();
        for issuer in load_certs(ca)? {
            roots.add(issuer).map_err(io::Error::other)?;
        }
        let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(key)?))?.ok_or_else(
            || io::Error::new(io::ErrorKind::InvalidData, "PEM contains no private key"),
        )?;
        Ok((roots, load_certs(cert)?, key))
    }

    fn client_config(&self) -> io::Result<ClientConfig> {
        let (roots, certificates, key) = self.material()?;
        let provider = rustls::crypto::ring::default_provider();
        let verifier = CaServerVerifier {
            roots,
            algorithms: provider.signature_verification_algorithms,
        };
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(certificates, key)
            .map_err(io::Error::other)?;
        config.enable_sni = false;
        Ok(config)
    }

    fn server_config(&self) -> io::Result<ServerConfig> {
        let (roots, certificates, key) = self.material()?;
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(io::Error::other)?;
        ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_client_cert_verifier(verifier)
            .with_single_cert(certificates, key)
            .map_err(io::Error::other)
    }
}

fn load_certs(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(path)?))
        .collect::<io::Result<Vec<_>>>()?;
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no certificates in {}", path.display()),
        ));
    }
    Ok(certs)
}

pub(crate) fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

// Keep the existing blocking RFB codec isolated from TLS. Only the exact TCP endpoint
// we created can become the local side of the tunnel; nothing is bound outside loopback.
pub(crate) fn local_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let endpoint = TcpStream::connect(listener.local_addr()?)?;
    let expected = endpoint.local_addr()?;
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match listener.accept() {
            Ok((peer, source)) if source == expected => {
                endpoint.set_nodelay(true)?;
                peer.set_nodelay(true)?;
                return Ok((endpoint, peer));
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "internal RFB tunnel failed to connect",
            ));
        }
    }
}

fn async_local(stream: TcpStream) -> io::Result<tokio::net::TcpStream> {
    stream.set_nonblocking(true)?;
    tokio::net::TcpStream::from_std(stream)
}

pub(crate) const UPDATE_ALPN: &[u8] = b"ruvnc-update/1";

pub(crate) struct Endpoint {
    host: String,
    port: u16,
    config: Arc<ClientConfig>,
}

impl Endpoint {
    pub(crate) async fn connect(
        &self,
        alpn: &[u8],
    ) -> io::Result<TlsStream<tokio::net::TcpStream>> {
        connect(&self.host, self.port, self.config.clone(), alpn).await
    }
}

pub struct AudioPeer {
    endpoint: Endpoint,
    /// The screen port, tried when a separate audio port (for example its own SSH tunnel)
    /// cannot be reached, so audio falls back to sharing the screen connection's port.
    fallback: Option<Endpoint>,
    pub(crate) ticket: [u8; 32],
}
impl AudioPeer {
    pub(crate) async fn connect(
        &self,
        controls: bool,
    ) -> io::Result<(TlsStream<tokio::net::TcpStream>, bool, bool)> {
        let error = match Self::connect_to(&self.endpoint, controls).await {
            Ok(connection) => return Ok(connection),
            Err(error) => error,
        };
        let Some(fallback) = &self.fallback else {
            return Err(error);
        };
        crate::log_info!(
            "Audio port {} failed ({error}); using screen port {}",
            self.endpoint.port,
            fallback.port
        );
        Self::connect_to(fallback, controls).await
    }

    async fn connect_to(
        endpoint: &Endpoint,
        controls: bool,
    ) -> io::Result<(TlsStream<tokio::net::TcpStream>, bool, bool)> {
        let mut config = endpoint.config.clone();
        if controls {
            Arc::make_mut(&mut config).alpn_protocols.splice(
                0..0,
                [AUDIO_METADATA_ALPN.to_vec(), AUDIO_CONTROL_ALPN.to_vec()],
            );
        }
        let stream = connect_tls(&endpoint.host, endpoint.port, config).await?;
        match stream.get_ref().1.alpn_protocol() {
            Some(AUDIO_METADATA_ALPN) if controls => Ok((stream, true, true)),
            Some(AUDIO_CONTROL_ALPN) if controls => Ok((stream, true, false)),
            Some(AUDIO_ALPN) => Ok((stream, false, false)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected audio protocol",
            )),
        }
    }
}

pub struct ScreenConnection {
    pub client: Client,
    pub audio: Option<AudioPeer>,
    pub update: Option<crate::update::UpdatePeer>,
    pub transfer: Option<crate::transfer::FilePeer>,
    pub server_version: Option<String>,
}

pub fn connect_screen(
    host: &str,
    port: u16,
    audio_port: Option<u16>,
    files: &TlsFiles,
    options: ClientOptions,
    password: &Password,
) -> io::Result<ScreenConnection> {
    let mut config = files.client_config()?;
    config.alpn_protocols = vec![RFB_V2_ALPN.to_vec(), RFB_ALPN.to_vec()];
    let endpoint = |port: u16, alpn: &[u8]| {
        let mut config = config.clone();
        config.alpn_protocols = vec![alpn.to_vec()];
        Endpoint {
            host: host.to_owned(),
            port,
            config: Arc::new(config),
        }
    };
    let audio = endpoint(audio_port.unwrap_or(port), AUDIO_ALPN);
    let audio_fallback = audio_port
        .filter(|&audio_port| audio_port != port)
        .map(|_| endpoint(port, AUDIO_ALPN));
    let update = endpoint(port, UPDATE_ALPN);
    let transfer = endpoint(port, FILE_ALPN);
    let (local, bridge) = local_pair()?;
    let (notify, accepted) = std::sync::mpsc::sync_channel(1);
    let remote_host = host.to_owned();
    std::thread::Builder::new()
        .name("ruvnc-screen-tls".to_owned())
        .spawn(move || {
            let result = runtime().and_then(|runtime| {
                runtime.block_on(async {
                    let mut tunnel = connect_tls(&remote_host, port, Arc::new(config)).await?;
                    let mut ticket = EMPTY_TICKET;
                    tokio::time::timeout(TIMEOUT, tunnel.read_exact(&mut ticket)).await??;
                    let mut update_ticket = EMPTY_TICKET;
                    tokio::time::timeout(TIMEOUT, tunnel.read_exact(&mut update_ticket)).await??;
                    let mut file_ticket = EMPTY_TICKET;
                    let version = match tunnel.get_ref().1.alpn_protocol() {
                        Some(RFB_V2_ALPN) => {
                            let mut metadata = [0u8; 44];
                            tokio::time::timeout(TIMEOUT, tunnel.read_exact(&mut metadata))
                                .await??;
                            file_ticket.copy_from_slice(&metadata[12..]);
                            let version: Vec<_> = metadata[..12]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|n| u32::from_be_bytes(*n).to_string())
                                .collect();
                            Some(version.join("."))
                        }
                        Some(RFB_ALPN) => None,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "unexpected screen protocol",
                            ));
                        }
                    };
                    let _ = notify.send(Ok((ticket, update_ticket, file_ticket, version)));
                    tokio::io::copy_bidirectional_with_sizes(
                        &mut async_local(bridge)?,
                        &mut tunnel,
                        INPUT_BUFFER,
                        SCREEN_BUFFER,
                    )
                    .await?;
                    Ok::<(), io::Error>(())
                })
            });
            if let Err(error) = result {
                let _ = notify.try_send(Err(error));
            }
        })?;
    let (ticket, update_ticket, file_ticket, server_version) = accepted
        .recv_timeout(TIMEOUT * 3)
        .map_err(io::Error::other)??;
    let client = Client::with_options(local, password, options)?;
    let audio = (ticket != EMPTY_TICKET).then(|| AudioPeer {
        endpoint: audio,
        fallback: audio_fallback,
        ticket,
    });
    let transfer = (file_ticket != EMPTY_TICKET).then(|| {
        crate::transfer::FilePeer::new(
            transfer,
            file_ticket,
            crate::transfer::supports_extended(server_version.as_deref()),
        )
    });
    let update = (update_ticket != EMPTY_TICKET).then(|| crate::update::UpdatePeer {
        endpoint: update,
        ticket: update_ticket,
        signature: None,
    });
    Ok(ScreenConnection {
        client,
        audio,
        update,
        transfer,
        server_version,
    })
}

async fn connect(
    host: &str,
    port: u16,
    config: Arc<ClientConfig>,
    alpn: &[u8],
) -> io::Result<TlsStream<tokio::net::TcpStream>> {
    let stream = connect_tls(host, port, config).await?;
    if stream.get_ref().1.alpn_protocol() != Some(alpn) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected TLS protocol",
        ));
    }
    Ok(stream)
}

async fn connect_tls(
    host: &str,
    port: u16,
    config: Arc<ClientConfig>,
) -> io::Result<TlsStream<tokio::net::TcpStream>> {
    let tcp = tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect((host, port))).await??;
    tcp.set_nodelay(true)?;
    crate::rfb::enable_keepalive(&tcp)?;
    // rustls requires a name for its client API even with SNI disabled.
    let name = ServerName::try_from("ruvnc").expect("valid static DNS name");
    tokio::time::timeout(TIMEOUT, TlsConnector::from(config).connect(name, tcp)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(port: u16) -> Endpoint {
        let provider = rustls::crypto::ring::default_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        Endpoint {
            host: "127.0.0.1".to_owned(),
            port,
            config: Arc::new(config),
        }
    }

    #[test]
    fn audio_falls_back_to_screen_port() {
        runtime().unwrap().block_on(async {
            // A port with nothing listening stands in for a broken audio tunnel.
            let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let closed_port = closed.local_addr().unwrap().port();
            drop(closed);
            let screen = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let peer = AudioPeer {
                endpoint: endpoint(closed_port),
                fallback: Some(endpoint(screen.local_addr().unwrap().port())),
                ticket: EMPTY_TICKET,
            };
            let (connect, ()) = tokio::join!(peer.connect(false), async {
                let (stream, _) = screen.accept().await.unwrap();
                drop(stream);
            });
            // The listener is not a TLS server, so only the reached port matters here.
            assert!(connect.is_err());
        });
    }
}
