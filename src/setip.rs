//! SetIP: give a printer an address by its MAC, over UDP broadcast.
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ipv4Settings {
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub gateway: Ipv4Addr,
}

impl Ipv4Settings {
    pub fn parse(ip: &str, mask: &str, gateway: &str) -> Result<Self> {
        let address = |text: &str| {
            text.parse::<Ipv4Addr>()
                .with_context(|| format!("bad address: '{text}'"))
        };
        let (ip, gateway) = (address(ip)?, address(gateway)?);
        let bits = match mask.parse::<u32>() {
            Ok(prefix @ 0..=32) => u32::MAX.checked_shl(32 - prefix).unwrap_or(0),
            _ => address(mask)?.to_bits(),
        };
        if bits.leading_ones() + bits.trailing_zeros() < 32 {
            bail!("bad address: '{mask}' is not a network mask");
        }
        let (network, host) = (ip.to_bits() & bits, ip.to_bits() & !bits);
        if bits.leading_ones() < 31 && (host == 0 || host == !bits) {
            bail!("{ip} is not a usable host address");
        }
        if gateway.to_bits() & bits != network && !gateway.is_unspecified() {
            bail!(
                "gateway {gateway} is outside {}/{}",
                Ipv4Addr::from_bits(network),
                bits.leading_ones()
            );
        }
        let mask = Ipv4Addr::from_bits(bits);
        Ok(Self { ip, mask, gateway })
    }
}

pub type Packet = [u8; 19];

pub fn packet(mac: &str, to: &Ipv4Settings) -> Result<Packet> {
    let digits: String = mac
        .chars()
        .filter(|c| !matches!(c, ':' | '.' | '-'))
        .collect();
    if digits.len() != 12 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("'{mac}' is not a MAC address");
    }
    let mut out = [0; 19];
    out[0] = 1;
    out[1..5].copy_from_slice(&to.ip.octets());
    out[5..9].copy_from_slice(&to.mask.octets());
    out[9..13].copy_from_slice(&to.gateway.octets());
    out[13..].copy_from_slice(&u64::from_str_radix(&digits, 16)?.to_be_bytes()[2..]);
    Ok(out)
}

/// Send the assignment; true if the printer acknowledged it.
pub fn send(
    packet: &Packet,
    source: Ipv4Addr,
    target: SocketAddr,
    timeout: Duration,
) -> Result<bool> {
    let socket = UdpSocket::bind((source, 0))?;
    socket.set_broadcast(true)?;
    socket.send_to(packet, target)?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0; 2048];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        socket.set_read_timeout(Some(left))?;
        match socket.recv(&mut buf) {
            Ok(n) if n >= 19 && buf[0] == 2 && buf[13..19] == packet[13..] => return Ok(true),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_layout() {
        let to = Ipv4Settings::parse("192.168.1.60", "255.255.255.0", "192.168.1.1").unwrap();
        assert_eq!(
            packet("00:11:22:aa:BB:cc", &to).unwrap(),
            *b"\x01\xc0\xa8\x01\x3c\xff\xff\xff\x00\xc0\xa8\x01\x01\x00\x11\x22\xaa\xbb\xcc"
        );
        for mac in ["0011", "00:11:22:aa:bb:zz", "+0:11:22:aa:bb:cc", ""] {
            assert!(packet(mac, &to).is_err(), "{mac}");
        }
    }

    #[test]
    fn address_checks() {
        for (ip, mask, gateway) in [
            ("10.0.0.2", "255.255.255.0", "10.0.1.1"),
            ("10.0.0.0", "255.255.255.0", "10.0.0.1"),
            ("10.0.0.255", "255.255.255.0", "10.0.0.1"),
            ("10.0.0.256", "255.255.255.0", "10.0.0.1"),
            ("10.0.0.2", "255.0.255.0", "10.0.0.1"),
        ] {
            assert!(
                Ipv4Settings::parse(ip, mask, gateway).is_err(),
                "{ip} {mask} {gateway}"
            );
        }
        assert_eq!(
            Ipv4Settings::parse("10.0.0.2", "24", "0.0.0.0")
                .unwrap()
                .mask,
            Ipv4Addr::new(255, 255, 255, 0)
        );
    }

    #[test]
    fn acknowledgement_must_match_mac() {
        let to = Ipv4Settings::parse("10.0.0.2", "24", "10.0.0.1").unwrap();
        let sent = packet("001122334455", &to).unwrap();
        for (last, expected) in [(0x55, true), (0, false)] {
            let printer = UdpSocket::bind("127.0.0.1:0").unwrap();
            let target = printer.local_addr().unwrap();
            let thread = std::thread::spawn(move || {
                let mut buf = [0; 100];
                let (n, from) = printer.recv_from(&mut buf).unwrap();
                (buf[0], buf[18]) = (2, last);
                printer.send_to(&buf[..n], from).unwrap();
            });
            let acknowledged = send(
                &sent,
                Ipv4Addr::LOCALHOST,
                target,
                Duration::from_millis(500),
            );
            assert_eq!(acknowledged.unwrap(), expected);
            thread.join().unwrap();
        }
    }
}
