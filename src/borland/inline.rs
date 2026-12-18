use super::Token;
use crate::index::{Site, identifier};
use std::collections::HashMap;

pub struct Operand {
    pub token: Token,
    pub at: usize,
    pub opcode: bool,
}

#[derive(Default)]
pub struct Inline {
    pub operands: Vec<Operand>,
    pub labels: HashMap<Site, Site>,
}

pub fn register(word: &str) -> Option<usize> {
    match word.to_ascii_uppercase().as_str() {
        "AL" | "AH" | "BL" | "BH" | "CL" | "CH" | "DL" | "DH" => Some(1),
        "AX" | "BX" | "CX" | "DX" | "SI" | "DI" | "BP" | "SP" | "DS" | "ES" | "CS" | "SS"
        | "IP" | "FLAGS" => Some(2),
        _ => None,
    }
}

// The C parser sees one empty statement per asm fragment. Keep its token
// index so every assembly operand uses the enclosing C declaration scope.
pub fn extract(tokens: &mut Vec<Token>) -> Inline {
    let starts = |t: &Token| matches!(t.text.as_str(), "asm" | "_asm" | "__asm" | "__asm__");
    if !tokens.iter().any(starts) {
        return Inline::default();
    }
    let output = Vec::with_capacity(tokens.len());
    let mut src = std::mem::replace(tokens, output).into_iter().peekable();
    let mut inline = Inline::default();
    let mut labels = HashMap::new();
    let mut jumps = Vec::new();
    let mut function = 0;
    let mut depth = 0usize;
    let mut last: Option<Site> = None;
    while let Some(mut t) = src.next() {
        let site = t.site;
        if !starts(&t) {
            match t.text.as_str() {
                "{" => {
                    if depth == 0 {
                        function += 1;
                    }
                    depth += 1;
                }
                "}" => depth = depth.saturating_sub(1),
                _ if depth > 0
                    && identifier(&t.text)
                    && src.peek().is_some_and(|n| n.text == ":")
                    && (last.is_none_or(|s| s.line != site.line)
                        || tokens
                            .last()
                            .is_some_and(|p| matches!(p.text.as_str(), ";" | "{" | "}"))) =>
                {
                    labels.insert((function, t.text.clone()), site);
                }
                _ => {}
            }
            last = Some(site);
            tokens.push(t);
            continue;
        }
        let at = tokens.len();
        t.text = ";".into();
        tokens.push(t);
        let block = src.next_if(|n| n.text == "{").is_some();
        let mut line = site.line;
        let mut opcode = true;
        while let Some(next) = src.peek() {
            if next.site.file != site.file
                || (!block && (next.site.line != site.line || next.text == "}"))
            {
                break;
            }
            let word = src.next().unwrap();
            if word.text == "}" {
                break;
            }
            if word.text == ";" {
                if !block {
                    break;
                }
                opcode = true;
                continue;
            }
            if word.site.line != line {
                line = word.site.line;
                opcode = true;
            }
            if !identifier(&word.text) {
                continue;
            }
            if opcode
                && src
                    .peek()
                    .is_some_and(|n| n.text == ":" && n.site.line == line)
            {
                labels.insert((function, word.text.clone()), word.site);
                inline.labels.insert(word.site, word.site);
                inline.operands.push(Operand {
                    token: word,
                    at,
                    opcode: false,
                });
                continue;
            }
            if !opcode {
                jumps.push((function, inline.operands.len()));
            }
            let prefix = matches!(
                word.text.to_ascii_lowercase().as_str(),
                "rep" | "repe" | "repne" | "repz" | "repnz" | "lock"
            );
            inline.operands.push(Operand {
                token: word,
                at,
                opcode,
            });
            opcode = prefix;
        }
        last = Some(site);
    }
    for (function, i) in jumps {
        let operand = &inline.operands[i];
        if let Some(&target) = labels.get(&(function, operand.token.text.clone())) {
            inline.labels.insert(target, target);
            inline.labels.insert(operand.token.site, target);
        }
    }
    inline
}
