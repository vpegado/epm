//! A small owned XML tree, plus attribute escaping for the payloads we send.
use anyhow::{Context, Result};

#[derive(Debug, Clone, Default)]
pub struct Elem {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Elem>,
}

impl Elem {
    pub fn parse(data: &[u8]) -> Result<Elem> {
        let text = std::str::from_utf8(data).context("not UTF-8")?;
        let doc = roxmltree::Document::parse(text)?;
        Ok(Self::convert(doc.root_element()))
    }

    fn convert(node: roxmltree::Node) -> Elem {
        Elem {
            tag: node.tag_name().name().to_string(),
            attrs: node
                .attributes()
                .map(|a| (a.name().to_string(), a.value().to_string()))
                .collect(),
            text: node.text().unwrap_or_default().to_string(),
            children: node
                .children()
                .filter(|n| n.is_element())
                .map(Self::convert)
                .collect(),
        }
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn child(&self, tag: &str) -> Option<&Elem> {
        self.children.iter().find(|c| c.tag == tag)
    }

    pub fn children_named<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a Elem> {
        self.children.iter().filter(move |c| c.tag == tag)
    }
}

pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#09;"),
            c => out.push(c),
        }
    }
    out
}
