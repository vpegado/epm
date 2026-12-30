//! The printer's web server: a minimal HTTP client, login, and saving settings.
//!
//! Hand-written because the firmware is old and picky: this sends the header
//! spelling and order that is known to work on the M2020.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;

use crate::settings::Settings;
use crate::snmp;
use crate::xml::{Elem, escape};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY: u64 = 16 << 20;
const STORE: &str = "/IDS/StoreIDS.cgi";
const BOUNDARY: &str = "-------------EPM";

#[derive(Clone)]
pub struct Printer {
    pub host: String,
    pub community: String,
    pub user: String,
    pub password: Option<String>,
}

/// The printer wants a login and `Printer::password` is not set.
#[derive(Debug)]
pub struct LoginRequired;

/// The printer refused the user name or password.
#[derive(Debug)]
pub struct WrongPassword;

impl std::fmt::Display for LoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("printer requires a login; set EPM_PASSWORD")
    }
}

impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("wrong user name or password")
    }
}

impl std::error::Error for LoginRequired {}
impl std::error::Error for WrongPassword {}

/// What is known after the printer accepted a change.
pub enum Saved {
    Verified(Settings),
    /// The settings could not be read back.
    Unchecked(anyhow::Error),
}

struct Response {
    status: u16,
    challenges: Vec<String>,
    body: Vec<u8>,
}

impl Printer {
    /// Host as it appears in a URL.
    fn netloc(&self) -> String {
        match self.host.parse::<IpAddr>() {
            Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
            _ => self.host.clone(),
        }
    }

    pub fn base(&self) -> String {
        format!("http://{}", self.netloc())
    }

    fn connect(&self) -> std::io::Result<TcpStream> {
        let netloc = self.netloc();
        let has_port = netloc
            .rsplit_once(':')
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
        let target = if has_port {
            netloc
        } else {
            format!("{netloc}:80")
        };
        let mut error = std::io::Error::other("address not found");
        for addr in target.to_socket_addrs()? {
            match TcpStream::connect_timeout(&addr, TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    fn request(&self, path: &str, body: Option<&[u8]>, auth: Option<&str>) -> Result<Response> {
        self.exchange(path, body, auth)
            .with_context(|| format!("cannot talk to {}", self.host))
    }

    fn exchange(&self, path: &str, body: Option<&[u8]>, auth: Option<&str>) -> Result<Response> {
        let stream = self.connect()?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut head = format!("{method} {path} HTTP/1.1\r\nAccept-Encoding: identity\r\n");
        if let Some(body) = body {
            head += &format!("Content-Length: {}\r\n", body.len());
        }
        head += &format!("Host: {}\r\nUser-Agent: epm\r\n", self.netloc());
        if body.is_some() {
            head += &format!(
                "Content-Type: multipart/form-data; boundary={BOUNDARY}\r\nAccept: */*\r\n"
            );
        }
        if let Some(auth) = auth {
            head += &format!("Authorization: {auth}\r\n");
        }
        head += "Connection: close\r\n\r\n";
        // A server may refuse and stop reading before it has the whole body, so
        // a failed write only matters if there is no response either.
        let mut message = head.into_bytes();
        message.extend_from_slice(body.unwrap_or_default());
        let written = (&stream).write_all(&message);
        match read_response(&mut BufReader::new(&stream)) {
            Err(_) if written.is_err() => Err(written.unwrap_err().into()),
            result => result,
        }
    }

    pub fn get(&self, path: &str) -> Result<Vec<u8>> {
        let response = self.request(path, None, None)?;
        if response.status != 200 {
            bail!("GET {path}: HTTP {}", response.status);
        }
        Ok(response.body)
    }

    pub fn get_xml(&self, path: &str) -> Result<Elem> {
        Elem::parse(&self.get(path)?).with_context(|| format!("{path} is not valid XML"))
    }

    pub fn settings(&self) -> Result<Settings> {
        Settings::new(self.get_xml("/ids/ids.xml")?)
    }

    pub fn snmp(&self, oid: &str) -> Result<Option<snmp::Value>> {
        snmp::get(&self.host, oid, &self.community, Duration::from_secs(2), 3)
    }

    /// Save settings and check that they changed.
    pub fn save(&self, values: &[(String, String)]) -> Result<Saved> {
        self.store(values)?;
        let now = match self.settings() {
            Ok(now) => now,
            Err(e) => return Ok(Saved::Unchecked(e)),
        };
        let failed: Vec<_> = values
            .iter()
            .filter(|(name, value)| !now.holds(name, value))
            .map(|(name, _)| name.as_str())
            .collect();
        if !failed.is_empty() {
            bail!(
                "printer accepted the request but did not change: {}",
                failed.join(", ")
            );
        }
        Ok(Saved::Verified(now))
    }

    /// Send values to the printer. Fails with `LoginRequired` or `WrongPassword`
    /// if it wants a (different) password.
    pub fn store(&self, values: &[(String, String)]) -> Result<()> {
        let body = multipart(&build_payload(values));
        let mut response = self.request(STORE, Some(&body), None)?;
        if response.status == 401 {
            let password = self.password.as_deref().ok_or(LoginRequired)?;
            let auth = authorize(&response.challenges, &self.user, password, &cnonce()?)?;
            response = self.request(STORE, Some(&body), Some(&auth))?;
        }
        match response.status {
            200..=299 => Ok(()),
            401 => Err(WrongPassword.into()),
            code => bail!("printer rejected the change: HTTP {code}"),
        }
    }
}

fn read_line(input: &mut impl BufRead) -> Result<String> {
    let mut line = Vec::new();
    input.take(64 << 10).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        bail!("connection closed early");
    }
    Ok(String::from_utf8_lossy(&line).trim_end().to_string())
}

fn read_response(input: &mut impl BufRead) -> Result<Response> {
    loop {
        let line = read_line(input)?;
        let status = line
            .strip_prefix("HTTP/")
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .context("not an HTTP response")?;
        let (mut length, mut chunked, mut challenges) = (None, false, Vec::new());
        loop {
            let line = read_line(input)?;
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = Some(value.parse().context("bad Content-Length")?),
                "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
                "www-authenticate" => challenges.push(value.to_string()),
                _ => {}
            }
        }
        if (100..200).contains(&status) {
            continue;
        }
        let mut body = Vec::new();
        if chunked {
            read_chunks(input, &mut body)?;
        } else if let Some(length) = length {
            read_exactly(input, length, &mut body)?;
        } else {
            input.take(MAX_BODY).read_to_end(&mut body)?;
        }
        return Ok(Response {
            status,
            challenges,
            body,
        });
    }
}

fn read_exactly(input: &mut impl Read, length: u64, body: &mut Vec<u8>) -> Result<()> {
    if body.len() as u64 + length > MAX_BODY {
        bail!("response is too large");
    }
    if (input.take(length).read_to_end(body)? as u64) < length {
        bail!("connection closed early");
    }
    Ok(())
}

fn read_chunks(input: &mut impl BufRead, body: &mut Vec<u8>) -> Result<()> {
    loop {
        let line = read_line(input)?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = u64::from_str_radix(size, 16).context("bad chunk size")?;
        if size == 0 {
            return Ok(());
        }
        read_exactly(input, size, body)?;
        read_line(input)?;
    }
}

fn cnonce() -> Result<String> {
    let mut raw = [0; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// `name=value` pairs of an authentication challenge; values may be quoted.
fn parameters(mut text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Some((name, rest)) = text.split_once('=') {
        let rest = rest.trim_start();
        let (value, rest) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_at(rest.find(',').unwrap_or(rest.len())),
        };
        let name = name.trim_matches([' ', ',', '\t']).to_ascii_lowercase();
        out.push((name, value.trim().to_string()));
        text = rest;
    }
    out
}

/// Answer the printer's login challenge, preferring Digest over Basic.
fn authorize(challenges: &[String], user: &str, password: &str, cnonce: &str) -> Result<String> {
    let find = |scheme: &str| {
        challenges.iter().find_map(|c| {
            let (name, rest) = c.split_once(' ').unwrap_or((c, ""));
            name.eq_ignore_ascii_case(scheme).then_some(rest)
        })
    };
    if let Some(digest) = find("Digest") {
        let params = parameters(digest);
        let get = |name: &str| {
            params
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let (realm, nonce) = (
            get("realm").unwrap_or_default(),
            get("nonce").unwrap_or_default(),
        );
        let algorithm = get("algorithm").unwrap_or("MD5");
        if !algorithm.eq_ignore_ascii_case("MD5") {
            bail!("the printer wants an unsupported login method ({algorithm})");
        }
        let hash = |text: String| format!("{:x}", md5::compute(text));
        let secret = hash(format!("{user}:{realm}:{password}"));
        let action = hash(format!("POST:{STORE}"));
        let qop = get("qop").is_some_and(|q| q.split(',').any(|q| q.trim() == "auth"));
        let response = if qop {
            hash(format!("{secret}:{nonce}:00000001:{cnonce}:auth:{action}"))
        } else {
            hash(format!("{secret}:{nonce}:{action}"))
        };
        let mut out = format!(
            r#"Digest username="{user}", realm="{realm}", nonce="{nonce}", uri="{STORE}", response="{response}""#
        );
        if let Some(opaque) = get("opaque") {
            out += &format!(r#", opaque="{opaque}""#);
        }
        out += r#", algorithm="MD5""#;
        if qop {
            out += &format!(r#", qop=auth, nc=00000001, cnonce="{cnonce}""#);
        }
        return Ok(out);
    }
    if find("Basic").is_some() {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        return Ok(format!("Basic {token}"));
    }
    bail!("the printer wants an unsupported login method");
}

pub fn build_payload(values: &[(String, String)]) -> String {
    let mut out =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" ?><root>\r\n  <IDSInfo>\r\n");
    for (name, value) in values {
        out += &format!("    <{name} CURRENT=\"{}\" />\r\n", escape(value));
    }
    out + "  </IDSInfo>\r\n</root>"
}

fn multipart(payload: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"EPM\";filename=\"\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n{payload}\r\n\r\n--{BOUNDARY}--"
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_has_the_right_shape() {
        let offered = [
            "Basic realm=\"x\"".to_string(),
            r#"Digest realm="a, b", qop="auth,auth-int", nonce="abc", opaque="o""#.to_string(),
        ];
        let secret = format!("{:x}", md5::compute("admin:a, b:pw"));
        let action = format!("{:x}", md5::compute("POST:/IDS/StoreIDS.cgi"));
        let expected = md5::compute(format!("{secret}:abc:00000001:cn:auth:{action}"));
        assert_eq!(
            authorize(&offered, "admin", "pw", "cn").unwrap(),
            format!(
                "Digest username=\"admin\", realm=\"a, b\", nonce=\"abc\", uri=\"/IDS/StoreIDS.cgi\", \
                 response=\"{expected:x}\", opaque=\"o\", algorithm=\"MD5\", qop=auth, nc=00000001, cnonce=\"cn\""
            )
        );
        let sha = ["Digest realm=\"x\", nonce=\"y\", algorithm=SHA-256".to_string()];
        assert!(authorize(&sha, "admin", "pw", "cn").is_err());
        assert!(authorize(&[], "admin", "pw", "cn").is_err());
    }

    #[test]
    fn reads_responses() {
        let read = |text: &str| read_response(&mut text.as_bytes());
        let ok =
            read("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhiX");
        assert_eq!(ok.unwrap().body, b"hi");
        let chunked = read(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n1;x\r\nc\r\n0\r\n\r\n",
        );
        assert_eq!(chunked.unwrap().body, b"abc");
        assert_eq!(read("HTTP/1.0 200 OK\n\nrest").unwrap().body, b"rest");
        for bad in [
            "",
            "junk\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }
}
