//! A mock printer for tests.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq)]
pub enum Auth {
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

pub struct Mock {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl Mock {
    pub fn new(auth: Auth, ignore: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            auth,
            ignore,
            xml: include_str!("../ids.xml").to_string(),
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

    pub fn posts(&self) -> Vec<(String, String)> {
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
