//! Wake-on-LAN: wakes the server before connecting, then retries until it answers.
//!
//! `wake_mac` sends the magic packet from this PC, which reaches only the local network.
//! Through an SSH port forward, `wake_command` asks a host on the server's network to send it.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const PORT: u16 = 9;
pub(super) const DEFAULT_WAIT: u64 = 90;
pub(super) const MAX_WAIT: u64 = 600;
const RETRY: Duration = Duration::from_secs(3);
/// The magic packet is cheap, so it is repeated in case the first one was lost.
const RESEND: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Wake {
    pub(super) mac: Option<[u8; 6]>,
    pub(super) broadcast: IpAddr,
    pub(super) command: Vec<String>,
    pub(super) wait: Duration,
}

/// Accepts `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF` or `AABBCCDDEEFF`.
pub(super) fn parse_mac(text: &str) -> Result<[u8; 6], String> {
    let hex: String = text.chars().filter(|c| !matches!(c, ':' | '-')).collect();
    let invalid = || format!("invalid MAC address: {text}");
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut mac = [0; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
    }
    Ok(mac)
}

/// Six 0xFF bytes followed by the MAC address 16 times.
fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        *chunk = mac;
    }
    packet
}

fn format_mac(mac: [u8; 6]) -> String {
    mac.map(|byte| format!("{byte:02X}")).join(":")
}

/// Errors seen while the server is asleep, booting, or not yet listening. Through an SSH
/// forward the local port accepts and then closes, which shows up as a reset or EOF.
fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NotConnected
    )
}

impl Wake {
    pub(super) fn enabled(&self) -> bool {
        self.mac.is_some() || !self.command.is_empty()
    }

    fn send_packet(&self, mac: [u8; 6]) -> io::Result<()> {
        let local: SocketAddr = match self.broadcast {
            IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(local)?;
        socket.set_broadcast(true)?;
        socket.send_to(&magic_packet(mac), (self.broadcast, PORT))?;
        Ok(())
    }

    fn run_command(&self) -> io::Result<()> {
        let (program, arguments) = self
            .command
            .split_first()
            .ok_or_else(|| io::Error::other("empty wake command"))?;
        let mut command = Command::new(program);
        command
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // ruvnc.exe is a GUI program: do not flash a console window for ssh.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn()?;
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "wake command exited with {status}"
                    )))
                };
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wake command did not finish",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn send(&self) {
        if let Some(mac) = self.mac {
            match self.send_packet(mac) {
                Ok(()) => ruvnc::log_info!(
                    "Wake-on-LAN: sent to {} via {}",
                    format_mac(mac),
                    self.broadcast
                ),
                Err(error) => ruvnc::log_error!("Wake-on-LAN: {error}"),
            }
        }
    }

    /// Wakes the server, then calls `attempt` until it succeeds, fails for another reason,
    /// or the wait ends.
    pub(super) fn connect<T>(&self, mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        if !self.enabled() {
            return attempt();
        }
        let started = Instant::now();
        self.send();
        if !self.command.is_empty() {
            match self.run_command() {
                Ok(()) => ruvnc::log_info!("Wake-on-LAN: wake command finished"),
                // The server may be awake already; connecting tells.
                Err(error) => ruvnc::log_error!("Wake-on-LAN: {error}"),
            }
        }
        let deadline = started + self.wait;
        let mut next_send = started + RESEND;
        let mut waiting = false;
        loop {
            let tried = Instant::now();
            match attempt() {
                Ok(value) => return Ok(value),
                Err(error) if retryable(&error) && Instant::now() + RETRY < deadline => {
                    if !waiting {
                        ruvnc::log_info!(
                            "Wake-on-LAN: waiting up to {} s for the server ({error})",
                            self.wait.as_secs()
                        );
                        waiting = true;
                    }
                    let now = Instant::now();
                    if now >= next_send {
                        self.send();
                        next_send = now + RESEND;
                    }
                    std::thread::sleep((tried + RETRY).saturating_duration_since(now));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wake(wait: Duration) -> Wake {
        Wake {
            mac: Some([1, 2, 3, 4, 5, 6]),
            broadcast: IpAddr::V4(Ipv4Addr::LOCALHOST),
            command: Vec::new(),
            wait,
        }
    }

    #[test]
    fn mac_addresses_accept_common_separators() {
        let mac = [0xaa, 0xbb, 0xcc, 0x01, 0x02, 0x0f];
        assert_eq!(parse_mac("AA:BB:CC:01:02:0F"), Ok(mac));
        assert_eq!(parse_mac("aa-bb-cc-01-02-0f"), Ok(mac));
        assert_eq!(parse_mac("aabbcc01020f"), Ok(mac));
        assert!(parse_mac("aa:bb:cc:01:02").is_err());
        assert!(parse_mac("aa:bb:cc:01:02:0g").is_err());
        assert_eq!(format_mac(mac), "AA:BB:CC:01:02:0F");
    }

    #[test]
    fn magic_packet_repeats_the_mac_sixteen_times() {
        let mac = [1, 2, 3, 4, 5, 6];
        let packet = magic_packet(mac);
        assert_eq!(packet[..6], [0xff; 6]);
        assert!(packet[6..].chunks(6).all(|chunk| chunk == mac));
    }

    #[test]
    fn packet_reaches_the_broadcast_address() {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender
            .send_to(&magic_packet([9; 6]), receiver.local_addr().unwrap())
            .unwrap();
        let mut buffer = [0; 128];
        let (len, _) = receiver.recv_from(&mut buffer).unwrap();
        assert_eq!(len, 102);
        // The real sender targets port 9 and needs no privileges to do so.
        wake(Duration::ZERO).send_packet([9; 6]).unwrap();
    }

    #[test]
    fn connect_retries_until_the_server_answers() {
        let mut calls = 0;
        let result = wake(Duration::from_secs(30)).connect(|| {
            calls += 1;
            if calls < 2 {
                Err(io::ErrorKind::ConnectionRefused.into())
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 2);
    }

    #[test]
    fn connect_stops_on_other_errors_and_after_the_wait() {
        let mut calls = 0;
        let result: io::Result<()> = wake(Duration::from_secs(30)).connect(|| {
            calls += 1;
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);

        let result: io::Result<()> =
            wake(Duration::ZERO).connect(|| Err(io::ErrorKind::TimedOut.into()));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn disabled_wake_connects_once() {
        let disabled = Wake {
            mac: None,
            command: Vec::new(),
            ..wake(Duration::from_secs(30))
        };
        let mut calls = 0;
        let result: io::Result<()> = disabled.connect(|| {
            calls += 1;
            Err(io::ErrorKind::ConnectionRefused.into())
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[cfg(windows)]
    #[test]
    fn wake_command_reports_its_exit_status() {
        let mut wake = wake(Duration::ZERO);
        wake.command = ["cmd", "/C", "exit 0"].map(String::from).to_vec();
        assert!(wake.run_command().is_ok());
        wake.command = ["cmd", "/C", "exit 3"].map(String::from).to_vec();
        assert!(wake.run_command().is_err());
    }
}
