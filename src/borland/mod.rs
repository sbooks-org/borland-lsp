//! Borland's DOS ABI is independent of the host CPU and clangd target.
mod casts;
mod compat;
mod context;
mod decl;
mod inline;
mod pp;
mod project;

use crate::index::Site;
use anyhow::{Result, bail};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

pub use project::{Project, Query};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Tiny,
    Small,
    Medium,
    Compact,
    Large,
    Huge,
}

impl Model {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "tiny" => Self::Tiny,
            "small" => Self::Small,
            "medium" => Self::Medium,
            "compact" => Self::Compact,
            "large" => Self::Large,
            "huge" => Self::Huge,
            _ => bail!("unknown Borland memory model: {name}"),
        })
    }
    pub fn define(self) -> String {
        format!("__{self:?}__").to_ascii_uppercase()
    }
    pub fn data_bytes(self) -> usize {
        match self {
            Self::Compact | Self::Large | Self::Huge => 4,
            _ => 2,
        }
    }
    pub fn code_bytes(self) -> usize {
        match self {
            Self::Medium | Self::Large | Self::Huge => 4,
            _ => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Token {
    pub text: String,
    pub site: Site,
}

pub struct Decl {
    pub site: Site,
    pub name: String,
    pub detail: String,
    pub size: Option<usize>,
    pub kind: u32,
    pub scope: std::ops::Range<usize>,
    pub external: bool,
    pub definition: bool,
}

#[derive(Default)]
pub struct Unit {
    pub tokens: Vec<Token>,
    pub constants: HashMap<String, i64>,
    pub macros: HashMap<String, Site>,
    pub includes: Vec<(Site, usize)>,
    pub diagnostics: Vec<(Site, String)>,
    pub conditions: Vec<(Site, Site, bool)>,
}

#[derive(Default)]
pub struct Analysis {
    pub decls: Vec<Decl>,
    pub constants: HashMap<String, i64>,
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"//.*|/\*|"(?:\\.|[^"\\])*"?|'(?:\\.|[^'\\])*'?|[a-zA-Z_@$][a-zA-Z_0-9@$]*|[0-9][a-zA-Z_0-9]*|\.\.\.|>>=|<<=|->|##|&&|\|\||<<|>>|\+\+|--|[+*/%<>=!&|^-]=|\S"#
).unwrap()
});

pub fn lex(file: usize, lines: &[String]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut comment = false;
    for (line, text) in lines.iter().enumerate() {
        let mut start = 0;
        let ascii = text.is_ascii();
        while start < text.len() {
            if comment {
                let Some(end) = text[start..].find("*/") else {
                    break;
                };
                start += end + 2;
                comment = false;
            }
            let Some(m) = TOKEN.find_at(text, start) else {
                break;
            };
            start = m.end();
            if m.as_str().starts_with("//") {
                break;
            }
            if m.as_str() == "/*" {
                comment = true;
                continue;
            }
            let col = if ascii {
                m.start()
            } else {
                text[..m.start()].encode_utf16().count()
            };
            let len = if ascii {
                m.len()
            } else {
                m.as_str().encode_utf16().count()
            };
            out.push(Token {
                text: m.as_str().to_owned(),
                site: Site {
                    file,
                    line,
                    col,
                    len,
                },
            });
        }
    }
    out
}
