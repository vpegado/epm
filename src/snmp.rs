//! SNMP v1 GET, and finding printers on the local network.
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::text::clean;

pub const OID_MODEL: &str = "1.3.6.1.4.1.236.11.5.1.1.1.1.0";
pub const OID_FIRMWARE: &str = "1.3.6.1.4.1.236.11.5.1.1.1.2.0";
pub const OID_SERIAL: &str = "1.3.6.1.4.1.236.11.5.1.1.1.4.0";
pub const OID_STATUS: &str = "1.3.6.1.4.1.236.11.5.1.1.9.15.0";
pub const OID_PAGES: &str = "1.3.6.1.2.1.43.10.2.1.4.1.1";

#[derive(Debug, PartialEq)]
pub enum Value {
    Bytes(Vec<u8>),
    Int(i64),
}

impl Value {
    pub fn text(&self) -> String {
        match self {
            Value::Bytes(b) => clean(&String::from_utf8_lossy(b)),
            Value::Int(n) => n.to_string(),
        }
    }
}

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let n = body.len();
    let mut out = vec![tag];
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let raw = n.to_be_bytes();
        let raw = &raw[n.leading_zeros() as usize / 8..];
        out.push(0x80 | raw.len() as u8);
        out.extend_from_slice(raw);
    }
    out.extend_from_slice(body);
    out
}

fn oid(text: &str) -> Vec<u8> {
    let parts: Vec<u32> = text
        .split('.')
        .map(|p| p.parse().expect("OIDs are constants"))
        .collect();
    let mut out = vec![(parts[0] * 40 + parts[1]) as u8];
    for &part in &parts[2..] {
        let mut chunk = vec![(part & 0x7f) as u8];
        let mut rest = part >> 7;
        while rest > 0 {
            chunk.push(0x80 | (rest & 0x7f) as u8);
            rest >>= 7;
        }
        out.extend(chunk.iter().rev());
    }
    tlv(6, &out)
}

fn request(name: &str, community: &str) -> Vec<u8> {
    let bind = tlv(0x30, &[oid(name), tlv(5, &[])].concat());
    let (zero, one) = (tlv(2, &[0]), tlv(2, &[1]));
    let pdu = tlv(
        0xa0,
        &[one, zero.clone(), zero.clone(), tlv(0x30, &bind)].concat(),
    );
    tlv(0x30, &[zero, tlv(4, community.as_bytes()), pdu].concat())
}

/// Take one element off the front of `buf`.
fn read_tlv<'a>(buf: &mut &'a [u8]) -> Result<(u8, &'a [u8])> {
    const BAD: &str = "malformed SNMP reply";
    let tag = *buf.first().context(BAD)?;
    let first = *buf.get(1).context(BAD)? as usize;
    let mut pos = 2;
    let mut len = first;
    if first & 0x80 != 0 {
        let count = first & 0x7f;
        if count > 4 {
            bail!(BAD);
        }
        len = buf
            .get(2..2 + count)
            .context(BAD)?
            .iter()
            .fold(0, |n, &b| n << 8 | b as usize);
        pos += count;
    }
    let body = buf.get(pos..pos + len).context("truncated SNMP reply")?;
    *buf = &buf[pos + len..];
    Ok((tag, body))
}

/// The first value of a GET response, or None if the printer has none.
fn parse(mut data: &[u8]) -> Result<Option<Value>> {
    let (_, mut msg) = read_tlv(&mut data)?;
    read_tlv(&mut msg)?; // version
    read_tlv(&mut msg)?; // community
    let (_, mut pdu) = read_tlv(&mut msg)?;
    read_tlv(&mut pdu)?; // request id
    let (_, error) = read_tlv(&mut pdu)?;
    read_tlv(&mut pdu)?; // error index
    let (_, mut binds) = read_tlv(&mut pdu)?;
    let (_, mut bind) = read_tlv(&mut binds)?;
    read_tlv(&mut bind)?; // name
    let (tag, value) = read_tlv(&mut bind)?;
    if error.iter().any(|&b| b != 0) {
        return Ok(None);
    }
    Ok(match tag {
        4 => Some(Value::Bytes(value.to_vec())),
        2 | 0x41..=0x43 if value.len() <= 8 => {
            let negative = tag == 2 && value.first().is_some_and(|b| b & 0x80 != 0);
            let start = if negative { -1 } else { 0 };
            Some(Value::Int(
                value.iter().fold(start, |n, &b| n << 8 | b as i64),
            ))
        }
        _ => None,
    })
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

pub fn get(
    host: &str,
    name: &str,
    community: &str,
    timeout: Duration,
    tries: u32,
) -> Result<Option<Value>> {
    let addr = (host, 161)
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {host}"))?
        .next()
        .with_context(|| format!("cannot resolve {host}"))?;
    let local = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(local)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.connect(addr)?;
    let packet = request(name, community);
    let mut buf = [0; 65535];
    for _ in 0..tries {
        match socket.send(&packet).and_then(|_| socket.recv(&mut buf)) {
            Ok(n) => return parse(&buf[..n]),
            Err(e) if is_timeout(&e) || e.kind() == ErrorKind::ConnectionRefused => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Ask Avahi. Unlike SNMP broadcast, this works behind a stateful firewall.
fn discover_mdns() -> BTreeMap<Ipv4Addr, String> {
    let Ok(mut child) = Command::new("avahi-browse")
        .args(["-prt", "_pdl-datastream._tcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return BTreeMap::new();
    };
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = send.send(out);
    });
    let out = receive
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    parse_avahi(&String::from_utf8_lossy(&out))
}

fn parse_avahi(out: &str) -> BTreeMap<Ipv4Addr, String> {
    let mut found = BTreeMap::new();
    for line in out.lines() {
        let f: Vec<&str> = line.splitn(10, ';').collect();
        if f.len() < 10 || f[0] != "=" || !f[9].to_lowercase().contains("samsung") {
            continue;
        }
        let Ok(ip) = f[7].parse() else { continue };
        let model = f[9]
            .split_once("\"ty=")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map_or("Samsung printer", |(model, _)| model);
        found.insert(ip, clean(model));
    }
    found
}

pub fn discover(community: &str) -> Result<BTreeMap<Ipv4Addr, String>> {
    let mut found = discover_mdns();
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.send_to(&request(OID_MODEL, community), "255.255.255.255:161")?;
    let mut buf = [0; 65535];
    loop {
        match socket.recv_from(&mut buf) {
            Ok((n, SocketAddr::V4(from))) => {
                if let Ok(Some(value @ Value::Bytes(_))) = parse(&buf[..n]) {
                    found.entry(*from.ip()).or_insert_with(|| value.text());
                }
            }
            Ok(_) => {}
            Err(e) if is_timeout(&e) => return Ok(found),
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(tag: u8, value: &[u8], error: u8) -> Vec<u8> {
        let bind = tlv(0x30, &[oid(OID_STATUS), tlv(tag, value)].concat());
        let pdu = [
            tlv(2, &[1]),
            tlv(2, &[error]),
            tlv(2, &[0]),
            tlv(0x30, &bind),
        ]
        .concat();
        tlv(
            0x30,
            &[tlv(2, &[0]), tlv(4, b"public"), tlv(0xa2, &pdu)].concat(),
        )
    }

    #[test]
    fn encodes_and_parses() {
        assert_eq!(
            oid("1.3.6.1.4.1.236"),
            b"\x06\x07\x2b\x06\x01\x04\x01\x81\x6c"
        );
        let long = vec![b'x'; 300];
        assert_eq!(
            parse(&response(4, &long, 0)).unwrap(),
            Some(Value::Bytes(long))
        );
        assert_eq!(
            parse(&response(0x41, b"\x06\x24", 0)).unwrap(),
            Some(Value::Int(1572))
        );
        assert_eq!(
            parse(&response(2, b"\xff", 0)).unwrap(),
            Some(Value::Int(-1))
        );
        assert_eq!(parse(&response(5, b"", 2)).unwrap(), None);
    }

    #[test]
    fn every_truncation_is_an_error() {
        let full = response(4, b"abc", 0);
        for n in 0..full.len() {
            assert!(parse(&full[..n]).is_err(), "{n}");
        }
    }

    #[test]
    fn reads_avahi_output() {
        let out = "+;wlan0;IPv4;x;y;local\n\
            =;wlan0;IPv4;x;y;local;printer.local;10.0.0.9;9100;\"ty=Samsung M2020 Series\" \"a=b\"\n\
            =;wlan0;IPv4;x;y;local;other.local;10.0.0.8;9100;\"ty=Other\"\n";
        let found = parse_avahi(out);
        assert_eq!(found.len(), 1);
        assert_eq!(found[&Ipv4Addr::new(10, 0, 0, 9)], "Samsung M2020 Series");
    }
}
