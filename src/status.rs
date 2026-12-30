//! Decoding the printer's status bytes and its supplies page.
use anyhow::Result;

use crate::http::Printer;
use crate::snmp;
use crate::text::clean;
use crate::xml::Elem;

/// Everything the status page shows, as labels and values.
pub fn read(p: &Printer) -> Result<Vec<(&'static str, String)>> {
    let state = match p.snmp(snmp::OID_STATUS)? {
        Some(snmp::Value::Bytes(code)) if code.len() >= 5 => {
            message(&p.get_xml("/SmartPanel/sm.xml")?, &code)
        }
        _ => "unknown (no SNMP answer)".to_string(),
    };
    let supplies = p.get("/sws/app/information/supplies/supplies.json")?;
    let supplies = String::from_utf8_lossy(&supplies);
    let toner = |name| js_value(&supplies, "toner_black", name).unwrap_or("?");
    let snmp = |oid| -> Result<String> {
        Ok(p.snmp(oid)?
            .map_or_else(|| "unknown".to_string(), |v| v.text()))
    };
    let toner = format!(
        "{}% ({}, {} pages printed, rated {})",
        toner("remaining"),
        toner("id"),
        toner("cnt"),
        toner("capa")
    );
    Ok(vec![
        ("Model", snmp(snmp::OID_MODEL)?),
        ("Status", clean(&state)),
        ("Toner", clean(&toner)),
        ("Total pages", snmp(snmp::OID_PAGES)?),
        ("Serial", snmp(snmp::OID_SERIAL)?),
        ("Firmware", snmp(snmp::OID_FIRMWARE)?),
        ("Address", clean(&p.host)),
        ("Web page", clean(&p.base())),
    ])
}

/// Parse `[01][FF]` notation.
fn hex_list(text: &str) -> Vec<u8> {
    text.split('[')
        .filter_map(|part| part.split_once(']'))
        .filter(|(digits, _)| digits.len() == 2)
        .filter_map(|(digits, _)| u8::from_str_radix(digits, 16).ok())
        .collect()
}

/// Bytes 1-3 identify the state; entries masked to two bytes match on 1-2.
pub fn message(sm: &Elem, code: &[u8]) -> String {
    let lookup = |wanted: &[u8]| {
        sm.children_named("Status")
            .flat_map(|s| &s.children)
            .find(|e| {
                let list = |name| e.child(name).map_or(Vec::new(), |c| hex_list(&c.text));
                let (raw, mask) = (list("Status"), list("Mask"));
                let size = if mask.is_empty() {
                    3
                } else {
                    mask.iter().filter(|&&b| b == 0xff).count()
                };
                raw.iter().skip(1).take(size).eq(wanted)
            })
            .and_then(|e| e.attr("STRING"))
            .filter(|s| !s.is_empty())
    };
    match lookup(&code[1..4]).or_else(|| lookup(&code[1..3])) {
        Some(text) => text.to_string(),
        None => {
            let hex: Vec<_> = code.iter().map(|b| format!("{b:02x}")).collect();
            format!("unknown state {}", hex.join(" "))
        }
    }
}

/// One value from `block: { name: "value", ... }` in the printer's JavaScript-like data.
pub fn js_value<'a>(text: &'a str, block: &str, name: &str) -> Option<&'a str> {
    let inner = text.match_indices(block).find_map(|(at, _)| {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
        let rest = text[at + block.len()..].strip_prefix(':')?;
        let (inner, _) = rest.trim_start().strip_prefix('{')?.split_once('}')?;
        Some(inner)
    })?;
    inner
        .split([',', '\n'])
        .filter_map(|pair| pair.split_once(':'))
        .find(|(key, _)| key.trim() == name)
        .map(|(_, value)| value.trim().trim_matches('"'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_three_byte_match() {
        let sm = Elem::parse(
            br#"<r><Status>
            <A STRING="Sleeping"><Mask>[00][FF][FF][00]</Mask><Status>[01][01][03][FF]</Status></A>
            <B STRING="Jam"><Status>[04][03][01][0C]</Status></B></Status></r>"#,
        )
        .unwrap();
        assert_eq!(message(&sm, b"\x01\x01\x03\xff\x58"), "Sleeping");
        assert_eq!(message(&sm, b"\x04\x03\x01\x0c\x58"), "Jam");
        assert!(message(&sm, b"\x04\x03\x01\x0d\x58").contains("unknown"));
    }

    #[test]
    fn reads_supplies() {
        let text = "{ x_toner_black: {remaining: 1},\n toner_black: {\n opt : 1,\n remaining: 88,\n id:\"MLT\" },";
        assert_eq!(js_value(text, "toner_black", "remaining"), Some("88"));
        assert_eq!(js_value(text, "toner_black", "id"), Some("MLT"));
        assert_eq!(js_value(text, "toner_black", "none"), None);
        assert_eq!(js_value("", "toner_black", "id"), None);
    }
}
