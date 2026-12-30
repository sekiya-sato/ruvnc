use super::*;
use crate::{audio, rfb, transfer, update};
use std::{
    net::SocketAddr,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

pub struct ServerOptions {
    pub address: SocketAddr,
    pub audio_port: Option<u16>,
    pub files: TlsFiles,
    pub audio: bool,
    pub audio_controls: bool,
    pub file_transfer: bool,
    /// SYSTEM で動くとき、ファイル操作をセッションの利用者の子プロセスに任せる。
    pub file_transfer_as_user: bool,
    /// SYSTEM で動くとき、メディア操作をセッションの利用者の子プロセスに任せる。
    pub audio_controls_as_user: bool,
    pub password: rfb::Password,
    pub update: Option<update::Policy>,
}

struct Service<F> {
    desktop: F,
    audio: bool,
    file_transfer: bool,
    file_transfer_as_user: bool,
    audio_controls_as_user: bool,
    password: rfb::Password,
    active: Mutex<Vec<Arc<Active>>>,
    update: Option<update::Policy>,
    restart: watch::Sender<bool>,
}

struct Active {
    cert: CertificateDer<'static>,
    audio_ticket: [u8; 32],
    update_ticket: [u8; 32],
    ready: AtomicBool,
    audio_owned: AtomicBool,
    file_ticket: [u8; 32],
    file_owned: AtomicBool,
    close: watch::Sender<bool>,
}

struct Screen<'a>(&'a Mutex<Vec<Arc<Active>>>, Arc<Active>);
impl Drop for Screen<'_> {
    fn drop(&mut self) {
        self.1.close.send_replace(true);
        self.0
            .lock()
            .unwrap()
            .retain(|entry| !Arc::ptr_eq(entry, &self.1));
    }
}

pub fn serve(
    options: ServerOptions,
    desktop: impl Fn() -> io::Result<Box<dyn rfb::Desktop>> + Send + Sync + 'static,
) -> io::Result<()> {
    let mut main_config = options.files.server_config()?;
    let separate = options
        .audio_port
        .filter(|&port| port != options.address.port());
    main_config.alpn_protocols = vec![RFB_V2_ALPN.to_vec(), RFB_ALPN.to_vec()];
    let mut audio_protocols = vec![AUDIO_ALPN.to_vec()];
    if cfg!(windows) && options.audio_controls {
        audio_protocols.splice(
            0..0,
            [AUDIO_METADATA_ALPN.to_vec(), AUDIO_CONTROL_ALPN.to_vec()],
        );
    }
    if options.file_transfer {
        main_config.alpn_protocols.push(FILE_ALPN.to_vec());
    }
    if options.audio && separate.is_none() {
        main_config
            .alpn_protocols
            .extend(audio_protocols.iter().cloned());
    }
    if options.update.is_some() {
        main_config.alpn_protocols.push(UPDATE_ALPN.to_vec());
    }
    let mut audio_config = main_config.clone();
    audio_config.alpn_protocols = audio_protocols;
    let (restart, mut restarting) = watch::channel(false);
    let service = Arc::new(Service {
        desktop,
        audio: options.audio,
        file_transfer: options.file_transfer,
        file_transfer_as_user: options.file_transfer_as_user,
        audio_controls_as_user: options.audio_controls_as_user,
        password: options.password,
        active: Mutex::new(Vec::new()),
        update: options.update,
        restart,
    });
    runtime()?.block_on(async {
        let primary = TcpListener::bind(options.address).await?;
        let secondary = match separate {
            Some(port) => Some(TcpListener::bind(SocketAddr::new(options.address.ip(), port)).await?),
            None => None,
        };
        update::mark_ready()?;
        crate::log_info!("TLS RFB listening on {}", primary.local_addr()?);
        if let Some(listener) = &secondary { crate::log_info!("TLS audio listening on {}", listener.local_addr()?); }
        let slots = Arc::new(Semaphore::new(rfb::MAX_CONNECTIONS * 6));
        let main_acceptor = TlsAcceptor::from(Arc::new(main_config));
        let audio_acceptor = TlsAcceptor::from(Arc::new(audio_config));
        loop {
            let (socket, peer, acceptor) = tokio::select! {
                _ = restarting.wait_for(|value| *value) => break,
                incoming = primary.accept() => {
                    let (socket, peer) = incoming?;
                    (socket, peer, main_acceptor.clone())
                }
                incoming = async {
                    match &secondary { Some(listener) => listener.accept().await, None => std::future::pending().await }
                } => {
                    let (socket, peer) = incoming?;
                    (socket, peer, audio_acceptor.clone())
                }
            };
            let who = crate::log::endpoints(peer, socket.local_addr().ok());
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                crate::log_error!("{who}: rejected (too many connections)");
                continue;
            };
            crate::log_info!("{who}: TCP accepted; waiting for TLS");
            let service = service.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let started = std::time::Instant::now();
                let mut channel = "TLS";
                let result = service.handle(socket, acceptor, &who, &mut channel).await;
                crate::log::closed(&who, channel, started, &result);
            });
        }
        Ok(())
    })
}

impl<F> Service<F>
where
    F: Fn() -> io::Result<Box<dyn rfb::Desktop>> + Send + Sync + 'static,
{
    async fn handle(
        self: Arc<Self>,
        socket: TcpStream,
        acceptor: TlsAcceptor,
        who: &str,
        channel: &mut &'static str,
    ) -> io::Result<()> {
        socket.set_nodelay(true)?;
        rfb::enable_keepalive(&socket)?;
        let mut tls = tokio::time::timeout(TIMEOUT, acceptor.accept(socket))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
        let session = tls.get_ref().1;
        let alpn = session.alpn_protocol();
        *channel = match alpn {
            Some(RFB_ALPN | RFB_V2_ALPN) => "screen",
            Some(FILE_ALPN) => "file transfer",
            Some(AUDIO_ALPN | AUDIO_CONTROL_ALPN | AUDIO_METADATA_ALPN) => "audio",
            Some(UPDATE_ALPN) => "update",
            _ => "TLS",
        };
        let cert = session
            .peer_certificates()
            .and_then(|certs| certs.first())
            .cloned()
            .ok_or_else(denied)?;
        crate::log_info!(
            "{who}: {} connected ({}, {})",
            channel,
            session
                .protocol_version()
                .map_or_else(|| "TLS".into(), |v| format!("{v:?}")),
            alpn.map_or_else(
                || "no ALPN".into(),
                |p| String::from_utf8_lossy(p).into_owned()
            ),
        );
        match alpn {
            Some(RFB_ALPN | RFB_V2_ALPN) => self.screen(tls, cert, who.to_owned()).await,
            Some(FILE_ALPN) if self.file_transfer => {
                let ticket = read_ticket(&mut tls).await?;
                let Some(active) = self.authorized(&cert, &ticket, |a| &a.file_ticket) else {
                    return reject(&mut tls).await;
                };
                if active.file_owned.swap(true, Ordering::AcqRel) {
                    return reject(&mut tls).await;
                }
                let _release = Release(&active.file_owned);
                let mut close = active.close.subscribe();
                tokio::select! {
                    biased;
                    _ = close.wait_for(|value| *value) => Ok(()),
                    outcome = self.serve_files(&mut tls) => outcome,
                }
            }
            Some(AUDIO_ALPN | AUDIO_CONTROL_ALPN | AUDIO_METADATA_ALPN) if self.audio => {
                let protocol = tls.get_ref().1.alpn_protocol();
                let metadata = protocol == Some(AUDIO_METADATA_ALPN);
                let controls = metadata || protocol == Some(AUDIO_CONTROL_ALPN);
                let ticket = read_ticket(&mut tls).await?;
                let active = self.authorized(&cert, &ticket, |a| &a.audio_ticket);
                if let Some(active) = active
                    && !active.audio_owned.swap(true, Ordering::AcqRel)
                {
                    let _release = Release(&active.audio_owned);
                    return audio::transmit(
                        &mut tls,
                        active.close.subscribe(),
                        controls,
                        metadata,
                        self.audio_controls_as_user,
                    )
                    .await;
                }
                reject(&mut tls).await
            }
            Some(UPDATE_ALPN) => {
                let ticket = read_ticket(&mut tls).await?;
                let Some(active) = self.authorized(&cert, &ticket, |a| &a.update_ticket) else {
                    return reject(&mut tls).await;
                };
                if let Some(policy) = &self.update {
                    update::receive(
                        &mut tls,
                        policy,
                        &self.password,
                        &self.restart,
                        active.close.subscribe(),
                    )
                    .await
                } else {
                    reject(&mut tls).await
                }
            }
            _ => Err(denied()),
        }
    }

    fn authorized(
        &self,
        cert: &CertificateDer<'_>,
        ticket: &[u8; 32],
        expected: impl Fn(&Active) -> &[u8; 32],
    ) -> Option<Arc<Active>> {
        self.active
            .lock()
            .unwrap()
            .iter()
            .find(|active| {
                ticket != &EMPTY_TICKET
                    && active.ready.load(Ordering::Acquire)
                    && &active.cert == cert
                    && bool::from(ticket.ct_eq(expected(active)))
            })
            .cloned()
    }

    async fn serve_files(&self, tls: &mut TlsStream<TcpStream>) -> io::Result<()> {
        #[cfg(windows)]
        if self.file_transfer_as_user {
            return transfer::serve_as_session_user(tls).await;
        }
        transfer::serve(tls).await
    }

    async fn screen(
        self: Arc<Self>,
        mut tls: TlsStream<TcpStream>,
        cert: CertificateDer<'static>,
        who: String,
    ) -> io::Result<()> {
        let audio_ticket = new_ticket(self.audio)?;
        let update_ticket = new_ticket(self.update.as_ref().is_some_and(update::Policy::enabled))?;
        let v2 = tls.get_ref().1.alpn_protocol() == Some(RFB_V2_ALPN);
        let file_ticket = new_ticket(v2 && self.file_transfer)?;
        let (close, _) = watch::channel(false);
        let active = Arc::new(Active {
            cert,
            audio_ticket,
            update_ticket,
            ready: AtomicBool::new(false),
            audio_owned: AtomicBool::new(false),
            file_ticket,
            file_owned: AtomicBool::new(false),
            close,
        });
        {
            let mut current = self.active.lock().unwrap();
            if current.len() >= rfb::MAX_CONNECTIONS {
                return Err(io::Error::other("too many screen connections"));
            }
            current.push(active.clone());
        }
        let _screen = Screen(&self.active, active.clone());
        tokio::time::timeout(TIMEOUT, async {
            tls.write_all(&audio_ticket).await?;
            tls.write_all(&update_ticket).await?;
            if v2 {
                tls.write_all(&update::version_bytes()).await?;
                tls.write_all(&file_ticket).await?;
            }
            tls.flush().await
        })
        .await??;
        let (local, bridge) = local_pair()?;
        let mut bridge = async_local(bridge)?;
        let relay = async move {
            tokio::io::copy_bidirectional_with_sizes(
                &mut bridge,
                &mut tls,
                SCREEN_BUFFER,
                INPUT_BUFFER,
            )
            .await
            .map(|_| ())
        };
        tokio::pin!(relay);
        let service = self.clone();
        let mut rfb = tokio::task::spawn_blocking(move || {
            let mut sent = false;
            let result = rfb::serve_initialized(
                local,
                &service.password,
                || {
                    crate::log_info!("{who}: VNC authentication succeeded; opening the screen");
                    (service.desktop)()
                },
                || {
                    crate::log_info!("{who}: session started");
                    active.ready.store(true, Ordering::Release)
                },
                || {
                    if !std::mem::replace(&mut sent, true) {
                        crate::log_info!("{who}: sent first framebuffer");
                    }
                },
            );
            if !sent {
                crate::log_error!("{who}: ended before the first framebuffer was sent");
            }
            result
        });
        tokio::select! {
            result = &mut rfb => {
                // 最後に書いた分 (認証に失敗した理由など) を届けてから閉じる。
                let _ = tokio::time::timeout(CLOSING, &mut relay).await;
                result.map_err(io::Error::other)?
            }
            result = &mut relay => {
                result?;
                rfb.await.map_err(io::Error::other)?
            }
        }
    }
}

/// 画面の処理が終わった後、残りを相手へ送り終えるのを待つ時間。
const CLOSING: std::time::Duration = std::time::Duration::from_secs(1);

fn new_ticket(enabled: bool) -> io::Result<[u8; 32]> {
    let mut ticket = EMPTY_TICKET;
    if enabled {
        getrandom::fill(&mut ticket).map_err(io::Error::other)?;
    }
    Ok(ticket)
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "client is not authorized")
}

async fn read_ticket(tls: &mut TlsStream<TcpStream>) -> io::Result<[u8; 32]> {
    let mut ticket = EMPTY_TICKET;
    tokio::time::timeout(TIMEOUT, tls.read_exact(&mut ticket)).await??;
    Ok(ticket)
}

async fn reject(tls: &mut TlsStream<TcpStream>) -> io::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        tls.write_u8(1).await?;
        tls.flush().await
    })
    .await??;
    Err(denied())
}

struct Release<'a>(&'a AtomicBool);
impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
