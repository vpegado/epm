//! Runs the real binary against a mock printer, never a real one.
mod mock;

use std::process::{Command, Stdio};

use mock::{Auth, Mock};

fn run(mock: &Mock, password: Option<&str>, args: &[&str]) -> (i32, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_epm"));
    command
        .args(["--host", &format!("127.0.0.1:{}", mock.port)])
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

#[test]
fn set_matches_original_wire_format() {
    let mock = Mock::new(Auth::None, false);
    let (code, out) = run(&mock, None, &["set", "-y", "PowerSave=5", "location=Köket"]);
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
        let (code, out) = run(&mock, None, &["set", "-y", "PowerSave=5"]);
        assert!(code == 1 && out.contains("requires a login"), "{out}");
        let (code, out) = run(&mock, Some("bad"), &["set", "-y", "PowerSave=5"]);
        assert!(code == 1 && out.contains("wrong user name"), "{out}");
        assert!(mock.posts().is_empty());
        let (code, out) = run(&mock, Some("pw"), &["set", "-y", "PowerSave=5"]);
        assert_eq!(code, 0, "{out}");
    }
}

#[test]
fn ignored_write_is_reported() {
    let mock = Mock::new(Auth::None, true);
    let (code, out) = run(&mock, None, &["set", "-y", "PowerSave=5"]);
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
        let (code, out) = run(&mock, None, args);
        assert_eq!(code, expected, "{args:?}: {out}");
    }
    assert!(mock.posts().is_empty());
}

#[test]
fn press_and_defaults() {
    let mock = Mock::new(Auth::None, false);
    let (code, out) = run(&mock, None, &["press", "-y", "printconfig"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        mock.posts()[0]
            .1
            .contains("<PrintConfig CURRENT=\"PRESSED\" />")
    );
    let (code, out) = run(&mock, None, &["defaults", "-y", "system"]);
    assert_eq!(code, 0, "{out}");
    let body = &mock.posts()[1].1;
    assert!(body.contains("<Timeout CURRENT=\"120\" />"), "{body}");
    assert_eq!(body.matches(" CURRENT=").count(), 1, "{body}");
}

#[test]
fn list_hides_keys() {
    let mock = Mock::new(Auth::None, false);
    let (_, out) = run(&mock, None, &["list"]);
    assert!(
        out.contains("********") && !out.contains("hunter22"),
        "{out}"
    );
    assert!(out.contains("(requires Assign=Assign_Manually)"), "{out}");
    let (_, out) = run(&mock, None, &["list", "--show-secrets", "network"]);
    assert!(
        out.contains("hunter22") && !out.contains("PowerSave"),
        "{out}"
    );
    assert_eq!(run(&mock, None, &["list", "nope"]).0, 1);
}
