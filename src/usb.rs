//! Wi-Fi setup over USB: the Easy Wireless Setup protocol, spoken through the
//! kernel's usblp device.
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::setip::Ipv4Settings;
use crate::xml::{Elem, escape};

const INIT: u8 = 0xf0;
const SCAN: u8 = 0xf1;
const SET: u8 = 0xf2;
const LINK: u8 = 0xf3;

const SIZE: u8 = 0;
const DATA: u8 = 1;
const SIZE_AFTER_SCAN: u8 = 2;

const TIMEOUT: Duration = Duration::from_secs(30);

pub struct UsbPrinter {
    file: File,
    pause: Duration,
}

/// A network the printer can see.
#[derive(Clone)]
pub struct Network {
    /// This entry is the printer's own ad-hoc network.
    pub is_self: bool,
    info: Elem,
}

impl Network {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.info.child(name)?.attr("current")
    }

    pub fn ssid(&self) -> &str {
        self.get("SSID").unwrap_or_default()
    }

    pub fn security(&self) -> &str {
        self.get("SECURITY")
            .filter(|s| !s.is_empty())
            .unwrap_or("NONE")
    }

    pub fn needs_key(&self) -> bool {
        self.security().starts_with("WPA")
    }
}

impl UsbPrinter {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let paths = match path {
            Some(path) => vec![path.to_path_buf()],
            None => device_paths(),
        };
        for path in &paths {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .map_err(|e| match e.kind() {
                    ErrorKind::PermissionDenied => anyhow::anyhow!(
                        "no permission to open {}; run with sudo or join its group",
                        path.display()
                    ),
                    _ => anyhow::anyhow!("cannot open {}: {e}", path.display()),
                })?;
            if device_id(&file)?.to_lowercase().contains("samsung") {
                return Ok(Self {
                    file,
                    pause: Duration::from_secs(1),
                });
            }
        }
        if paths.is_empty() {
            bail!(
                "no Samsung USB printer found; connect it, and if /dev/usb/lp0 is missing run: \
                 sudo modprobe usblp"
            );
        }
        bail!("no Samsung USB printer found");
    }

    fn wait(&self, events: libc::c_short, deadline: Instant) -> Result<()> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("USB printer did not answer in time");
            }
            let mut poll = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events,
                revents: 0,
            };
            // SAFETY: `poll` is one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis() as i32 + 1) };
            if ready > 0 {
                return Ok(());
            }
            if ready < 0 {
                let e = Error::last_os_error();
                if e.kind() != ErrorKind::Interrupted {
                    return Err(e.into());
                }
            }
        }
    }

    fn write(&self, mut data: &[u8]) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !data.is_empty() {
            self.wait(libc::POLLOUT, deadline)?;
            match (&self.file).write(data) {
                Ok(n) => data = &data[n..],
                Err(e) if is_retry(&e) => {}
                Err(e) => return Err(e).context("writing to the USB printer"),
            }
        }
        Ok(())
    }

    fn read(&self, size: usize) -> Result<Vec<u8>> {
        let deadline = Instant::now() + TIMEOUT;
        let mut out = vec![0; size];
        let mut done = 0;
        while done < size {
            self.wait(libc::POLLIN, deadline)?;
            match (&self.file).read(&mut out[done..]) {
                Ok(0) => sleep(Duration::from_millis(50)),
                Ok(n) => done += n,
                Err(e) if is_retry(&e) => {}
                Err(e) => return Err(e).context("reading from the USB printer"),
            }
        }
        Ok(out)
    }

    /// Ask how large the reply to `command` is. For SCAN this starts the scan.
    fn size(&self, command: u8, sub: u8) -> Result<usize> {
        self.write(&[0x1b, 0x24, command, sub, 0, 0, 0, 0])?;
        let reply = self.read(8)?;
        let size = u32::from_be_bytes([reply[4], reply[5], reply[6], reply[7]]) as usize;
        if reply[..3] != [0x1b, 0x24, command] || size == 0 || size > 1 << 20 {
            bail!("unexpected USB reply {}", hex(&reply));
        }
        Ok(size)
    }

    fn data(&self, command: u8, size: usize) -> Result<Elem> {
        self.write(&[0x1b, 0x24, command, DATA, 0, 0, 0, 0])?;
        let reply = self.read(size)?;
        let end = reply.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        Elem::parse(&reply[..end]).context("printer sent invalid XML over USB")
    }

    fn query(&self, command: u8) -> Result<Elem> {
        self.data(command, self.size(command, SIZE)?)
    }

    fn has(&self, capability: &str) -> Result<bool> {
        let status = self.query(INIT)?;
        Ok(current(&status, "CAPABILITIES")
            .to_lowercase()
            .contains(capability))
    }

    fn wait_scanned(&self) -> Result<()> {
        for _ in 0..30 {
            let state = self.query(LINK)?;
            if matches!(
                current(&state, "LINK_STATUS"),
                "Connected" | "Disconnected" | "Scanned"
            ) {
                break;
            }
            sleep(self.pause);
        }
        Ok(())
    }

    pub fn scan(&self) -> Result<Vec<Network>> {
        let quick = self.has("quickscan")?;
        let size = self.size(SCAN, SIZE)?; // starts the scan
        if !quick {
            self.data(SCAN, size)?;
            self.wait_scanned()?;
            return Ok(networks(&self.query(SCAN)?));
        }
        self.wait_scanned()?;
        // The M2020 can report "Scanned" while its list still holds only itself.
        let mut best = Vec::new();
        for _ in 0..10 {
            let list = networks(&self.data(SCAN, self.size(SCAN, SIZE_AFTER_SCAN)?)?);
            if list.len() > best.len() {
                best = list;
            } else if best.len() > 1 {
                break;
            }
            sleep(self.pause * 2);
        }
        Ok(best)
    }

    pub fn configure(&self, payload: &str) -> Result<()> {
        let length = (payload.len() as u32).to_be_bytes();
        let mut message = vec![0x1b, 0x24, SET, length[1], length[2], length[3]];
        message.extend_from_slice(payload.as_bytes());
        self.write(&message)?;
        sleep(self.pause);
        let reply = self.read(8)?;
        if reply[5] < 2 || reply[7] != 0 {
            bail!("printer rejected the Wi-Fi settings ({})", hex(&reply));
        }
        Ok(())
    }

    /// Wait until the printer has joined `ssid`; the error says why it did not.
    pub fn wait_connected(&self, ssid: &str) -> Result<()> {
        const NOT_FOUND: &str = "the printer cannot find that network";
        let has_errors = self.has("errorcode")?;
        for attempt in 0..20 {
            sleep(self.pause * 3);
            let link = self.query(LINK)?;
            if !has_errors {
                match current(&link, "LINK_STATUS") {
                    "Connected" => return Ok(()),
                    "SSID Not Found" => bail!(NOT_FOUND),
                    _ => continue,
                }
            }
            match current(&link, "ERROR_CODE") {
                "SSID_NOT_FOUND" => bail!(NOT_FOUND),
                "INVALID_SECURITY" => bail!("wrong password or unsupported security"),
                "IP_NOT_ALLOCATED" => bail!("joined, but got no IP address"),
                "WIRED_CONNECTED" => bail!("a network cable is connected; unplug it and retry"),
                "NO_ERROR" if current(&link, "LINK_STATUS_ADV") == "Connected" => return Ok(()),
                // A connected M2020 may report "Unknown". Trust its status page then, but
                // not at once: it could still describe the previous connection.
                "Unknown" if attempt >= 5 => {
                    let status = self.query(INIT)?;
                    if current(&status, "LINK_STATUS") == "Connected"
                        && current(&status, "SSID") == ssid
                    {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        bail!("timed out waiting for the printer to connect")
    }
}

fn is_retry(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn hex(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn device_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/usb")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("lp"))
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

fn device_id(file: &File) -> Result<String> {
    let mut raw = [0u8; 1024];
    // LPIOC_GET_DEVICE_ID: _IOC(_IOC_READ, 'P', 1, size)
    let request = (2 << 30) | (raw.len() << 16) | ((b'P' as usize) << 8) | 1;
    // SAFETY: the request encodes the buffer's size, so the kernel writes at most that much.
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, raw.as_mut_ptr()) } < 0 {
        return Err(Error::last_os_error()).context("cannot identify the USB printer");
    }
    let end = (u16::from_be_bytes([raw[0], raw[1]]) as usize).clamp(2, raw.len());
    Ok(String::from_utf8_lossy(&raw[2..end]).into_owned())
}

fn current<'a>(root: &'a Elem, name: &str) -> &'a str {
    root.child("PRINTERSETTINGSINFO")
        .and_then(|e| e.child("INFORMATION"))
        .and_then(|e| e.child(name))
        .and_then(|e| e.attr("current"))
        .unwrap_or_default()
}

fn networks(root: &Elem) -> Vec<Network> {
    root.child("PRINTERSETTINGSINFO")
        .into_iter()
        .flat_map(|e| e.children_named("INFORMATION"))
        .filter(|info| info.child("SSID").is_some())
        .enumerate()
        .map(|(i, info)| Network {
            is_self: i == 0,
            info: info.clone(),
        })
        .collect()
}

/// Build the settings message: echo what the printer reported for the network,
/// in the original program's order.
pub fn join_payload(
    network: &Network,
    key: Option<&str>,
    fixed: Option<&Ipv4Settings>,
) -> Result<String> {
    let security = network.security();
    let upper = security.to_uppercase();
    if upper == "WEP" || upper.contains("ENTERPRISE") {
        bail!("{security} networks are not supported");
    }
    let mut fields: Vec<(&str, String)> = Vec::new();
    for name in ["SSID", "SELF", "OPMODE", "CHANNEL"] {
        if name == "SELF" && network.is_self {
            fields.push((name, "ON".into()));
        } else if let Some(value) = network.get(name) {
            fields.push((name, value.into()));
        }
    }
    let encryption = network.get("ENCRYPTION").filter(|e| !e.is_empty());
    fields.push(("ENCRYPTION", encryption.unwrap_or("NONE").into()));
    fields.push(("SECURITY", security.into()));
    if network.needs_key() {
        let key = key.unwrap_or_default();
        let passphrase =
            (8..=63).contains(&key.len()) && key.bytes().all(|b| (0x20..0x7f).contains(&b));
        let raw = key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit());
        if !passphrase && !raw {
            bail!("the Wi-Fi password must be 8-63 ASCII characters");
        }
        fields.push(("WPA_KEY", key.into()));
    } else {
        fields.push(("AUTH", "Open System".into()));
    }
    match fixed {
        None => fields.push(("IPSETTINGTYPE", "DHCP".into())),
        Some(fixed) => fields.extend([
            ("IPSETTINGTYPE", "Static".into()),
            ("IPADDRESS", fixed.ip.to_string()),
            ("SUBNET", fixed.mask.to_string()),
            ("GATEWAY", fixed.gateway.to_string()),
        ]),
    }
    let body: String = fields
        .iter()
        .map(|(name, value)| format!("<{name} current=\"{}\" />", escape(value)))
        .collect();
    Ok(format!(
        "<ROOT><PRINTERSETTINGSINFO><INFORMATION>{body}</INFORMATION></PRINTERSETTINGSINFO></ROOT>"
    ))
}

#[cfg(test)]
pub fn test_networks(xml: &str) -> Vec<Network> {
    networks(&Elem::parse(xml.as_bytes()).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    fn info(fields: &[(&str, &str)]) -> String {
        let body: String = fields
            .iter()
            .map(|(k, v)| format!("<{k} current=\"{v}\" />"))
            .collect();
        format!("<INFORMATION>{body}</INFORMATION>")
    }

    fn doc(infos: &[String]) -> String {
        format!(
            "<ROOT><PRINTERSETTINGSINFO>{}</PRINTERSETTINGSINFO></ROOT>",
            infos.concat()
        )
    }

    #[derive(Clone, Copy)]
    struct Fake {
        capabilities: &'static str,
        link: [&'static str; 3],
        accept: bool,
        /// How many lists hold only the printer itself, like on the M2020.
        late: u32,
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake {
                capabilities: "quickscan, errorcode",
                link: ["Scanned", "Connected", "NO_ERROR"],
                accept: true,
                late: 2,
            }
        }
    }

    #[derive(Default)]
    struct Seen {
        reads: Vec<(u8, u8)>,
        written: String,
    }

    impl Fake {
        /// Printer end of the USB pipe.
        fn start(mut self) -> (UsbPrinter, Arc<Mutex<Seen>>) {
            let (host, mut device) = UnixStream::pair().unwrap();
            host.set_nonblocking(true).unwrap();
            let seen = Arc::new(Mutex::new(Seen::default()));
            let log = seen.clone();
            std::thread::spawn(move || {
                let mut head = [0; 3];
                while device.read_exact(&mut head).is_ok() {
                    assert_eq!(head[..2], [0x1b, 0x24]);
                    if head[2] == SET {
                        let mut size = [0; 4];
                        device.read_exact(&mut size[1..]).unwrap();
                        let mut body = vec![0; u32::from_be_bytes(size) as usize];
                        device.read_exact(&mut body).unwrap();
                        log.lock().unwrap().written = String::from_utf8(body).unwrap();
                        let result = !self.accept as u8;
                        device
                            .write_all(&[0x1b, 0x24, SET, 0, 0, 2, 0, result])
                            .unwrap();
                        continue;
                    }
                    let mut rest = [0; 5];
                    device.read_exact(&mut rest).unwrap();
                    log.lock().unwrap().reads.push((head[2], rest[0]));
                    let body = self.document(head[2], rest[0]);
                    if rest[0] == DATA {
                        device.write_all(body.as_bytes()).unwrap();
                    } else {
                        let size = (body.len() as u32).to_be_bytes();
                        device
                            .write_all(&[&head[..], &[0], &size].concat())
                            .unwrap();
                    }
                }
            });
            let usb = UsbPrinter {
                file: File::from(OwnedFd::from(host)),
                pause: Duration::ZERO,
            };
            (usb, seen)
        }

        fn document(&mut self, command: u8, sub: u8) -> String {
            let own = info(&[
                ("SSID", "portthru"),
                ("OPMODE", "Ad-hoc"),
                ("SECURITY", "None"),
            ]);
            match command {
                INIT => doc(&[info(&[
                    ("LINK_STATUS", "Connected"),
                    ("SSID", "Home &amp; Co"),
                    ("CAPABILITIES", self.capabilities),
                ])]),
                LINK => doc(&[info(&[
                    ("LINK_STATUS", self.link[0]),
                    ("LINK_STATUS_ADV", self.link[1]),
                    ("ERROR_CODE", self.link[2]),
                ])]),
                SCAN if self.late > 0 => {
                    self.late -= (sub == DATA) as u32;
                    doc(&[info(&[("SCANED_LIST_NUM", "1")]), own])
                }
                SCAN => doc(&[
                    info(&[("SCANED_LIST_NUM", "3")]),
                    own,
                    info(&[
                        ("SSID", "Home &amp; Co"),
                        ("OPMODE", "Infrastructure"),
                        ("CHANNEL", "6"),
                        ("SECURITY", "WPA2"),
                        ("ENCRYPTION", "AES"),
                    ]),
                    info(&[("SSID", "Cafe"), ("CHANNEL", "1"), ("SECURITY", "None")]),
                ]),
                _ => panic!("unknown command {command:x}"),
            }
        }
    }

    fn join(usb: &UsbPrinter, ssid: &str, key: &str, fixed: Option<&Ipv4Settings>) -> Result<()> {
        let list = usb.scan()?;
        let network = list.iter().find(|n| n.ssid() == ssid).unwrap();
        usb.configure(&join_payload(network, Some(key), fixed)?)?;
        usb.wait_connected(ssid)
    }

    #[test]
    fn scan_modes() {
        for (capabilities, late, quick) in [("quickscan", 2, true), ("", 1, false)] {
            let (usb, seen) = Fake {
                capabilities,
                late,
                ..Fake::default()
            }
            .start();
            let list = usb.scan().unwrap();
            let names: Vec<_> = list.iter().map(|n| (n.is_self, n.ssid())).collect();
            assert_eq!(
                names,
                [(true, "portthru"), (false, "Home & Co"), (false, "Cafe")]
            );
            let used = seen
                .lock()
                .unwrap()
                .reads
                .contains(&(SCAN, SIZE_AFTER_SCAN));
            assert_eq!(used, quick);
        }
    }

    #[test]
    fn join_wpa2_with_dhcp() {
        let (usb, seen) = Fake::default().start();
        join(&usb, "Home & Co", "secret&123", None).unwrap();
        assert_eq!(
            seen.lock().unwrap().written,
            doc(&[info(&[
                ("SSID", "Home &amp; Co"),
                ("OPMODE", "Infrastructure"),
                ("CHANNEL", "6"),
                ("ENCRYPTION", "AES"),
                ("SECURITY", "WPA2"),
                ("WPA_KEY", "secret&amp;123"),
                ("IPSETTINGTYPE", "DHCP"),
            ])])
        );
    }

    #[test]
    fn join_open_with_static_address() {
        let (usb, seen) = Fake::default().start();
        let fixed = Ipv4Settings::parse("10.0.0.9", "255.255.255.0", "10.0.0.1").unwrap();
        join(&usb, "Cafe", "", Some(&fixed)).unwrap();
        assert_eq!(
            seen.lock().unwrap().written,
            doc(&[info(&[
                ("SSID", "Cafe"),
                ("CHANNEL", "1"),
                ("ENCRYPTION", "NONE"),
                ("SECURITY", "None"),
                ("AUTH", "Open System"),
                ("IPSETTINGTYPE", "Static"),
                ("IPADDRESS", "10.0.0.9"),
                ("SUBNET", "255.255.255.0"),
                ("GATEWAY", "10.0.0.1"),
            ])])
        );
    }

    #[test]
    fn join_failures() {
        let refused = Fake {
            accept: false,
            ..Fake::default()
        };
        let bad_key = Fake {
            link: ["Scanned", "Disconnected", "INVALID_SECURITY"],
            ..Fake::default()
        };
        for (fake, key, expected) in [
            (Fake::default(), "short", "8-63"),
            (refused, "longenough", "rejected"),
            (bad_key, "longenough", "wrong password"),
        ] {
            let (usb, _) = fake.start();
            let error = join(&usb, "Home & Co", key, None).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn unknown_error_code_checks_the_network_name() {
        let fake = Fake {
            link: ["Connected", "Connected", "Unknown"],
            ..Fake::default()
        };
        let (usb, _) = fake.start();
        usb.wait_connected("Home & Co").unwrap();
        let error = usb.wait_connected("Cafe").unwrap_err().to_string();
        assert!(error.contains("timed out"), "{error}");
    }

    #[test]
    fn enterprise_and_wep_are_refused() {
        for security in ["WEP", "WPA2_ENTERPRISE"] {
            let list = doc(&[info(&[("SSID", "x"), ("SECURITY", security)])]);
            let list = networks(&Elem::parse(list.as_bytes()).unwrap());
            assert!(join_payload(&list[0], Some("longenough"), None).is_err());
        }
    }
}
