//! Runs the real binary against a mock printer, never a real one.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq)]
enum Auth {
    None,
    Basic,
    Digest,
}

struct State {
    auth: Auth,
    ignore: bool,
    xml: String,
    posts: Vec<(String, String)>, // head, body
}

struct Mock {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl Mock {
    fn new(auth: Auth, ignore: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            auth,
            ignore,
            xml: include_str!("ids.xml").to_string(),
            posts: Vec::new(),
        }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap(), &mut shared.lock().unwrap());
            }
        });
        Mock { port, state }
    }

    fn run(&self, password: Option<&str>, args: &[&str]) -> (i32, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_epm"));
        command
            .args(["--host", &format!("127.0.0.1:{}", self.port)])
            .args(args)
            .env_remove("EPM_HOST")
            .env_remove("EPM_PASSWORD")
            .stdin(Stdio::null());
        if let Some(password) = password {
            command.env("EPM_PASSWORD", password);
        }
        let out = command.output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.code().unwrap(), String::from_utf8(text).unwrap())
    }

    fn posts(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().posts.clone()
    }
}

fn serve(stream: TcpStream, state: &mut State) {
    let mut input = BufReader::new(&stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if input.read_line(&mut head).unwrap() == 0 {
            return;
        }
    }
    let header = |name: &str| {
        head.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
            .unwrap_or_default()
    };
    let mut body = vec![0; header("Content-Length").parse().unwrap_or(0)];
    input.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    let reply = |status: &str, extra: &str, body: &str| {
        let length = body.len();
        write!(
            &stream,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {length}\r\n\r\n{body}"
        )
        .unwrap();
    };
    if head.starts_with("GET ") {
        return match head.starts_with("GET /ids/ids.xml ") {
            true => reply("200 OK", "", &state.xml),
            false => reply("404 Not Found", "", ""),
        };
    }
    let given = header("Authorization");
    let hash = |text: String| format!("{:x}", md5::compute(text));
    let (allowed, challenge) = match state.auth {
        Auth::None => (true, ""),
        Auth::Basic => (given == "Basic YWRtaW46cHc=", "Basic realm=\"SWS\""),
        Auth::Digest => {
            let field = |name: &str| {
                let (_, rest) = given.split_once(&format!("{name}=\"")).unwrap_or_default();
                rest.split('"').next().unwrap_or_default().to_string()
            };
            let expected = hash(format!(
                "{}:abc:00000001:{}:auth:{}",
                hash("admin:SWS:pw".into()),
                field("cnonce"),
                hash("POST:/IDS/StoreIDS.cgi".into())
            ));
            (
                field("response") == expected,
                "Digest realm=\"SWS\", nonce=\"abc\", qop=\"auth\"",
            )
        }
    };
    if !allowed {
        let header = format!("WWW-Authenticate: {challenge}\r\n");
        return reply("401 Unauthorized", &header, "");
    }
    if !state.ignore {
        let payload = body.split("\r\n\r\n").nth(1).unwrap();
        let payload = roxmltree::Document::parse(payload).unwrap();
        for change in payload.descendants().filter(|n| n.has_attribute("CURRENT")) {
            store(
                &mut state.xml,
                change.tag_name().name(),
                change.attribute("CURRENT").unwrap(),
            );
        }
    }
    state.posts.push((head.clone(), body.clone()));
    reply("200 OK", "", "");
}

fn store(xml: &mut String, tag: &str, value: &str) {
    let document = roxmltree::Document::parse(xml).unwrap();
    let range = document
        .descendants()
        .filter(|n| n.has_tag_name(tag))
        .filter(|n| !matches!(n.attribute("TYPE"), None | Some("BUTTON" | "STATICTEXT")))
        .find_map(|n| n.attribute_node("CURRENT"))
        .map(|a| a.range_value());
    if let Some(range) = range {
        xml.replace_range(range, value);
    }
}

#[test]
fn set_matches_original_wire_format() {
    let mock = Mock::new(Auth::None, false);
    let (code, out) = mock.run(None, &["set", "-y", "PowerSave=5", "location=Köket"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Saved and verified"), "{out}");
    let (head, body) = &mock.posts()[0];
    assert!(head.starts_with("POST /IDS/StoreIDS.cgi HTTP/1.1\r\n"));
    assert!(head.contains("\r\nContent-Type: multipart/form-data; boundary=-------------EPM\r\n"));
    assert_eq!(
        body,
        "---------------EPM\r\nContent-Disposition: form-data; name=\"EPM\";filename=\"\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n\
         <?xml version=\"1.0\" encoding=\"UTF-8\" ?><root>\r\n  <IDSInfo>\r\n    \
         <PowerSave CURRENT=\"5\" />\r\n    <Location CURRENT=\"Köket\" />\r\n  \
         </IDSInfo>\r\n</root>\r\n\r\n---------------EPM--"
    );
}

#[test]
fn login() {
    for auth in [Auth::Basic, Auth::Digest] {
        let mock = Mock::new(auth, false);
        let (code, out) = mock.run(None, &["set", "-y", "PowerSave=5"]);
        assert!(code == 1 && out.contains("requires a login"), "{out}");
        let (code, out) = mock.run(Some("bad"), &["set", "-y", "PowerSave=5"]);
        assert!(code == 1 && out.contains("wrong user name"), "{out}");
        assert!(mock.posts().is_empty());
        let (code, out) = mock.run(Some("pw"), &["set", "-y", "PowerSave=5"]);
        assert_eq!(code, 0, "{out}");
    }
}

#[test]
fn ignored_write_is_reported() {
    let mock = Mock::new(Auth::None, true);
    let (code, out) = mock.run(None, &["set", "-y", "PowerSave=5"]);
    assert!(
        code == 1 && out.contains("did not change: PowerSave"),
        "{out}"
    );
}

#[test]
fn nothing_sent_without_consent() {
    let mock = Mock::new(Auth::None, false);
    for (expected, args) in [
        (1, &["set", "PowerSave=5"][..]),
        (1, &["press", "PrintConfig"]),
        (1, &["defaults", "Setup"]),
        (1, &["set", "-y", "IPAddress=10.0.0.3"]),
        (0, &["set", "-n", "PowerSave=5"]),
        (0, &["press", "-n", "PrintConfig"]),
        (0, &["set", "-y", "PowerSave=1"]),
    ] {
        let (code, out) = mock.run(None, args);
        assert_eq!(code, expected, "{args:?}: {out}");
    }
    assert!(mock.posts().is_empty());
}

#[test]
fn press_and_defaults() {
    let mock = Mock::new(Auth::None, false);
    let (code, out) = mock.run(None, &["press", "-y", "printconfig"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        mock.posts()[0]
            .1
            .contains("<PrintConfig CURRENT=\"PRESSED\" />")
    );
    let (code, out) = mock.run(None, &["defaults", "-y", "system"]);
    assert_eq!(code, 0, "{out}");
    let body = &mock.posts()[1].1;
    assert!(body.contains("<Timeout CURRENT=\"120\" />"), "{body}");
    assert_eq!(body.matches(" CURRENT=").count(), 1, "{body}");
}

#[test]
fn list_hides_keys() {
    let mock = Mock::new(Auth::None, false);
    let (_, out) = mock.run(None, &["list"]);
    assert!(
        out.contains("********") && !out.contains("hunter22"),
        "{out}"
    );
    assert!(out.contains("(requires Assign=Assign_Manually)"), "{out}");
    let (_, out) = mock.run(None, &["list", "--show-secrets", "network"]);
    assert!(
        out.contains("hunter22") && !out.contains("PowerSave"),
        "{out}"
    );
    assert_eq!(mock.run(None, &["list", "nope"]).0, 1);
}
