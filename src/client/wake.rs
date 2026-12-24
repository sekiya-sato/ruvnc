//! Wake-on-LAN: 接続先の選択画面のボタンから、マジックパケットを送る。

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
};

const PORT: u16 = 9;

/// `mac` の PC を起こすマジックパケットを `broadcast` (省略時は 255.255.255.255) へ送る。
pub(super) fn send(mac: &str, broadcast: Option<IpAddr>) -> io::Result<()> {
    let mac =
        parse_mac(mac).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let broadcast = broadcast.unwrap_or(Ipv4Addr::BROADCAST.into());
    send_packet(mac, (broadcast, PORT).into())
}

fn send_packet(mac: [u8; 6], destination: SocketAddr) -> io::Result<()> {
    let local: SocketAddr = match destination {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(local)?;
    socket.set_broadcast(true)?;
    socket.send_to(&magic_packet(mac), destination)?;
    Ok(())
}

/// `AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABBCCDDEEFF` を受け付ける。
fn parse_mac(text: &str) -> Result<[u8; 6], String> {
    let hex: String = text.chars().filter(|c| !matches!(c, ':' | '-')).collect();
    let invalid = || format!("wake_mac の MAC アドレスが正しくありません: {text}");
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut mac = [0; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
    }
    Ok(mac)
}

/// 0xFF を 6 バイト、続けて MAC アドレスを 16 回。
fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        *chunk = mac;
    }
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn mac_addresses_accept_common_separators() {
        let mac = [0xaa, 0xbb, 0xcc, 0x01, 0x02, 0x0f];
        assert_eq!(parse_mac("AA:BB:CC:01:02:0F"), Ok(mac));
        assert_eq!(parse_mac("aa-bb-cc-01-02-0f"), Ok(mac));
        assert_eq!(parse_mac("aabbcc01020f"), Ok(mac));
        assert!(parse_mac("aa:bb:cc:01:02").is_err());
        assert!(parse_mac("aa:bb:cc:01:02:0g").is_err());
    }

    #[test]
    fn the_packet_repeats_the_mac_sixteen_times() {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mac = [1, 2, 3, 4, 5, 6];
        send_packet(mac, receiver.local_addr().unwrap()).unwrap();
        let mut buffer = [0; 128];
        let (len, _) = receiver.recv_from(&mut buffer).unwrap();
        assert_eq!(len, 102);
        assert_eq!(buffer[..6], [0xff; 6]);
        assert!(buffer[6..len].chunks(6).all(|chunk| chunk == mac));
    }
}
