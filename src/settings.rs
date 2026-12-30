//! The printer's settings schema: lookup, validation, dependencies, display.
use std::net::Ipv4Addr;

use anyhow::{Context, Result, bail};

use crate::text::is_printable;
use crate::xml::Elem;

pub type Values = Vec<(String, String)>;

pub fn kind(e: &Elem) -> &str {
    e.attr("TYPE").unwrap_or_default()
}

pub fn is_choice(e: &Elem) -> bool {
    matches!(kind(e), "COMBOBOX" | "CHECKBOX")
}

pub fn is_editable(e: &Elem) -> bool {
    is_choice(e) || matches!(kind(e), "EDITBOX" | "PWEDITBOX" | "INTEGER" | "IPADDRESS")
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

pub struct Tab {
    pub tag: String,
    pub title: String,
    pub rows: Vec<Elem>,
}

impl Tab {
    pub fn is_called(&self, name: &str) -> bool {
        same(&self.tag, name) || same(&self.title, name)
    }
}

pub struct Settings {
    pub tabs: Vec<Tab>,
    dependencies: Elem,
}

impl Settings {
    pub fn new(root: Elem) -> Result<Self> {
        let info = root
            .child("IDSInfo")
            .context("printer returned no settings")?;
        let tabs = info
            .children
            .iter()
            .filter(|tab| tab.tag != "About")
            .map(|tab| {
                let mut rows = Vec::new();
                collect_rows(tab, &mut rows);
                Tab {
                    tag: tab.tag.clone(),
                    title: tab.attr("STRING").unwrap_or_default().to_string(),
                    rows,
                }
            })
            .collect();
        let dependencies = root.child("Dependencies").cloned().unwrap_or_default();
        Ok(Self { tabs, dependencies })
    }

    fn rows(&self) -> impl Iterator<Item = &Elem> {
        self.tabs.iter().flat_map(|t| &t.rows)
    }

    /// The setting with exactly this tag. The first one wins, as in the original.
    pub fn exact(&self, tag: &str) -> Option<&Elem> {
        self.rows().find(|e| is_editable(e) && e.tag == tag)
    }

    pub fn item(&self, name: &str) -> Result<&Elem> {
        self.rows()
            .find(|e| is_editable(e) && same(&e.tag, name))
            .with_context(|| format!("unknown setting '{name}'"))
    }

    pub fn button(&self, name: &str) -> Result<&Elem> {
        self.rows()
            .find(|e| kind(e) == "BUTTON" && same(&e.tag, name))
            .with_context(|| format!("unknown action '{name}'"))
    }

    /// Whether the setting has this value on the printer.
    pub fn holds(&self, name: &str, value: &str) -> bool {
        self.exact(name).and_then(|e| e.attr("CURRENT")) == Some(value)
    }

    /// Factory values of a tab's editable settings.
    pub fn factory(&self, tab: &Tab) -> Values {
        tab.rows
            .iter()
            .filter(|e| {
                self.exact(&e.tag)
                    .is_some_and(|first| std::ptr::eq(first, *e))
            })
            .filter_map(|e| Some((e.tag.clone(), e.attr("FACTORY")?.to_string())))
            .collect()
    }

    fn current<'a>(&'a self, name: &str, pending: &'a [(String, String)]) -> Option<&'a str> {
        match pending.iter().find(|(k, _)| k == name) {
            Some((_, value)) => Some(value),
            None => self.exact(name)?.attr("CURRENT"),
        }
    }

    /// Why a setting is inactive, given the current and pending values.
    pub fn blocked(&self, name: &str, pending: &[(String, String)]) -> Option<String> {
        let holds = |rule: &Elem| {
            rule.children_named("Condition").any(|condition| {
                condition
                    .children
                    .iter()
                    .all(|c| self.current(&c.tag, pending) == c.attr("CURRENT"))
            })
        };
        let describe = |rule: &Elem| {
            rule.children_named("Condition")
                .flat_map(|condition| &condition.children)
                .map(|c| format!("{}={}", c.tag, c.attr("CURRENT").unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(" or ")
        };
        for dependency in self.dependencies.children_named(name) {
            if let Some(rule) = dependency.children_named("Disable").find(|r| holds(r)) {
                return Some(format!("inactive while {}", describe(rule)));
            }
            if let Some(rule) = dependency.children_named("Enable").find(|r| !holds(r)) {
                return Some(format!("requires {}", describe(rule)));
            }
        }
        None
    }
}

fn collect_rows(node: &Elem, rows: &mut Vec<Elem>) {
    for e in &node.children {
        match kind(e) {
            "GROUP" => collect_rows(e, rows),
            "" => {}
            _ => rows.push(e.clone()),
        }
    }
}

/// Validate user input against the printer's schema; return the wire value.
pub fn convert(e: &Elem, text: &str) -> Result<String> {
    let tag = &e.tag;
    let number = |name: &str, default: i64| match e.attr(name) {
        Some(value) => value
            .trim()
            .parse::<i64>()
            .with_context(|| format!("{tag}: the printer sent a bad {name}")),
        None => Ok(default),
    };
    if is_choice(e) {
        let title = |c: &Elem| c.attr("STRING").unwrap_or_default().to_string();
        let hit = e.children.iter().find(|c| {
            let short = c.tag.rsplit('_').next().unwrap_or_default();
            same(text, &c.tag) || same(text, &title(c)) || same(text, short)
        });
        let Some(choice) = hit else {
            let all: Vec<_> = e
                .children
                .iter()
                .map(|c| format!("'{}'", title(c)))
                .collect();
            bail!("{tag}: choose one of {}", all.join(", "));
        };
        return Ok(choice.tag.clone());
    }
    match kind(e) {
        "INTEGER" => {
            let Ok(n) = text.trim().parse::<i64>() else {
                bail!("{tag}: '{text}' is not a whole number");
            };
            let (min, max, step) = (number("MIN", n)?, number("MAX", n)?, number("STEP", 1)?);
            if !(min..=max).contains(&n) || (step > 1 && (n - min) % step != 0) {
                let steps = if step > 1 {
                    format!(" in steps of {step}")
                } else {
                    String::new()
                };
                bail!("{tag}: must be {min}..{max}{steps}");
            }
            Ok(n.to_string())
        }
        "IPADDRESS" if text.is_empty() => Ok(String::new()),
        "IPADDRESS" => match text.parse::<Ipv4Addr>() {
            Ok(ip) => Ok(ip.to_string()),
            Err(_) => bail!("{tag}: '{text}' is not an IPv4 address"),
        },
        _ => {
            let (min, max) = (number("MIN", 0)?, number("MAX", 1_000_000)?);
            if !(min..=max).contains(&(text.chars().count() as i64)) {
                bail!("{tag}: length must be {min}..{max}");
            }
            let ascii_only = e
                .child("AllowedCharacters")
                .is_some_and(|a| a.attr("SymbolSet") == Some("ASCII"));
            if ascii_only && !text.is_ascii() {
                bail!("{tag}: only ASCII characters are allowed");
            }
            let refused = e
                .child("UnAllowedCharacters")
                .map_or("", |u| u.text.as_str());
            if text
                .chars()
                .any(|c| refused.contains(c) || !is_printable(c))
            {
                bail!("{tag}: contains characters the printer does not accept");
            }
            Ok(text.to_string())
        }
    }
}

pub fn display(e: &Elem, value: Option<&str>, secrets: bool) -> String {
    let value = value.unwrap_or_default();
    if is_choice(e) {
        let title = e.child(value).and_then(|c| c.attr("STRING"));
        return title.unwrap_or(value).to_string();
    }
    if kind(e) == "PWEDITBOX" && !value.is_empty() && !secrets {
        return "********".to_string();
    }
    let parts = [value, e.attr("UNIT").unwrap_or_default()];
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::new(Elem::parse(include_bytes!("../tests/ids.xml")).unwrap()).unwrap()
    }

    #[test]
    fn validation() {
        let s = settings();
        let long = "x".repeat(16);
        for (name, bad) in [
            ("PowerSave", "0"),
            ("PowerSave", "61"),
            ("PowerSave", "x"),
            ("AutoOff", "maybe"),
            ("HostName", &long),
            ("HostName", "å"),
            ("HostName", "a<b"),
            ("Location", "a\u{1b}[2J"),
            ("IPAddress", "1.2.3"),
        ] {
            assert!(convert(s.item(name).unwrap(), bad).is_err(), "{name}={bad}");
        }
        assert_eq!(
            convert(s.item("Assign").unwrap(), "manually").unwrap(),
            "Assign_Manually"
        );
        assert!(s.item("nope").is_err());
    }

    #[test]
    fn dependencies_see_pending_changes() {
        let s = settings();
        let with = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
        assert!(s.blocked("IPAddress", &[]).is_some());
        assert!(
            s.blocked("IPAddress", &with("Assign", "Assign_Manually"))
                .is_none()
        );
        assert!(s.blocked("Timeout", &[]).is_none());
        assert!(s.blocked("Timeout", &with("AutoOff", "Off")).is_some());
    }
}
