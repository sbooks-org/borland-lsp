//! A clangd-only view. The DOS compiler, native index and editor all see the
//! original text. Never shift later tokens, including after a non-ASCII comment.
use super::{Decl, Token, casts, lex, pp};
use crate::index::{Site, Source};
use std::collections::HashMap;

pub(super) fn replace(lines: &mut [String], start: Site, end: Site, text: &str) {
    debug_assert_eq!(start.file, end.file);
    debug_assert!(text.is_ascii());
    for (row, line) in lines
        .iter_mut()
        .enumerate()
        .take(end.line + 1)
        .skip(start.line)
    {
        let col = if row == start.line { start.col } else { 0 };
        let stop = if row == end.line {
            end.col + end.len
        } else {
            line.trim_end_matches('\r').encode_utf16().count()
        };
        let value = if row == start.line { text } else { "" };
        let width = stop - col;
        assert!(value.len() <= width);
        let byte = |pos: usize| {
            if line.is_ascii() {
                return pos;
            }
            let mut n = 0;
            for (off, ch) in line.char_indices() {
                if n == pos {
                    return off;
                }
                n += ch.len_utf16();
            }
            line.len()
        };
        let range = byte(col)..byte(stop);
        line.replace_range(range, &format!("{value:width$}"));
    }
}

fn assembly(tokens: &[Token], lines: &mut [String]) {
    let mut i = 0;
    let mut register_return = false;
    while i < tokens.len() {
        let start = &tokens[i];
        i += 1;
        // A function using DX:AX as its return value is still an assembly
        // function to clang. Keep MS-compatible instruction lines intact.
        if start.text == "#"
            && let Some([pragma, warn, sign, code]) = tokens.get(i..i + 4)
            && pragma.text == "pragma"
            && warn.text == "warn"
            && code.text == "rvl"
        {
            register_return = sign.text == "-";
        }
        if !matches!(start.text.as_str(), "asm" | "_asm" | "__asm" | "__asm__") {
            continue;
        }
        // Borland uses ';' as an instruction separator; MS inline asm treats
        // it as a comment, consuming closing braces and even the next function.
        if tokens.get(i).is_some_and(|t| t.text == "{") {
            let Some((offset, last)) = tokens[i + 1..]
                .iter()
                .enumerate()
                .find(|(_, t)| matches!(t.text.as_str(), "{" | "}"))
            else {
                continue;
            };
            if last.text == "{" {
                continue;
            }
            let body = &tokens[i..i + offset + 2];
            if !register_return
                || body
                    .windows(2)
                    .any(|w| w[0].text == ";" && w[0].site.line == w[1].site.line)
            {
                replace(lines, start.site, last.site, "{}");
            }
            i += offset + 2;
        } else {
            while let Some(t) = tokens.get(i) {
                if t.site.line != start.site.line || t.text == "}" {
                    break;
                }
                i += 1;
                if t.text == ";" {
                    break;
                }
            }
            replace(lines, start.site, tokens[i - 1].site, ";");
        }
    }
}

// Use DOS layout in array bounds and object-like constant macros. Don't
// fold parameters in function-like macros or arbitrary runtime expressions.
fn sizes(tokens: &[Token], lines: &mut [String], constants: &HashMap<String, i64>) {
    let mut object_macro = None;
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        match t.text.as_str() {
            "#" => {
                if let Some([op, name, body]) = tokens.get(i + 1..i + 4)
                    && op.text == "define"
                    && body.site.line == t.site.line
                    && (body.text != "(" || body.site.col != name.site.col + name.site.len)
                {
                    object_macro = Some(t.site.line);
                }
            }
            "[" => depth += 1,
            "]" => depth = depth.saturating_sub(1),
            "sizeof" if depth > 0 || object_macro == Some(t.site.line) => {
                let Some([open, _, close]) = tokens.get(i + 1..i + 4) else {
                    continue;
                };
                if open.text == "("
                    && close.text == ")"
                    && let Some(n) = pp::eval(&tokens[i..i + 4], constants)
                    && (0..=65535).contains(&n)
                {
                    replace(lines, t.site, close.site, &n.to_string());
                }
            }
            _ => {}
        }
    }
}

pub(super) fn project(
    file: usize,
    files: &[Source],
    includes: &[(Site, usize)],
    decls: &[Decl],
    constants: &HashMap<String, i64>,
    conditions: &[(Site, Site, bool)],
) -> Option<String> {
    let source = &files[file];
    let mut lines = source.lines.clone();
    let tokens = lex(file, &lines);
    casts::project(&tokens, decls, &mut lines);
    sizes(&tokens, &mut lines, constants);
    assembly(&tokens, &mut lines);
    for &(start, end, active) in conditions {
        if start.file == file {
            replace(&mut lines, start, end, if active { "1" } else { "0" });
        }
    }
    // DOS file lookup is case-insensitive. Preserve delimiters and every
    // column; never rewrite macro includes or paths resolved by basename.
    for &(site, id) in includes {
        if site.file != file {
            continue;
        }
        let name = &files[id].name;
        let line = &lines[site.line];
        if !line.is_ascii()
            || site.len != name.len() + 2
            || !matches!(line.as_bytes()[site.col], b'<' | b'"')
        {
            continue;
        }
        let inner = site.col + 1..site.col + site.len - 1;
        let original = &line[inner.clone()];
        if original != name && original.eq_ignore_ascii_case(name) {
            lines[site.line].replace_range(inner, name);
        }
    }
    (lines != source.lines).then(|| lines.join("\n"))
}
