//! Follow includes and evaluate directives in translation order. Expand macros only
//! for expression evaluation: ordinary C tokens retain their original source sites.
use super::{Model, Token, Unit, lex};
use crate::index::{Site, Source};
use std::collections::HashMap;

type Constants = HashMap<String, i64>;

struct Macro {
    params: Option<Vec<String>>,
    body: Vec<String>,
}

impl Macro {
    // Declaration-generating macros use ## to create enum members that can
    // subsequently appear in BCC #if expressions. Anchor them at the invocation.
    fn pasted(&self, site: Site, tail: &[Token]) -> Option<(usize, Vec<Token>)> {
        let params = self.params.as_ref()?;
        if tail.first()?.text != "(" || !self.body.iter().any(|w| w == "##") {
            return None;
        }
        let mut args = Vec::new();
        let mut depth = 0;
        let mut start = 1;
        let mut end = 1;
        loop {
            match tail.get(end)?.text.as_str() {
                ")" if depth == 0 => {
                    args.push(&tail[start..end]);
                    break;
                }
                "," if depth == 0 => {
                    args.push(&tail[start..end]);
                    start = end + 1;
                }
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        if params.len() != args.len() {
            return None;
        }
        let mut out = Vec::<Token>::new();
        let mut paste = false;
        for part in &self.body {
            if part == "##" {
                paste = true;
                continue;
            }
            let mut emit = |text: &str| {
                if paste && let Some(last) = out.last_mut() {
                    last.text.push_str(text);
                } else {
                    out.push(Token {
                        text: text.to_owned(),
                        site,
                    });
                }
                paste = false;
            };
            if let Some(i) = params.iter().position(|p| p == part) {
                for token in args[i] {
                    emit(&token.text);
                }
            } else {
                emit(part);
            }
        }
        Some((end + 1, out))
    }
}

struct Preprocessor<'a> {
    files: &'a [Source],
    known: &'a Constants,
    model: Model,
    definitions: HashMap<String, Macro>,
    including: Vec<usize>,
    unit: Unit,
}

pub fn preprocess(
    files: &[Source],
    root: usize,
    forced: Option<usize>,
    defines: &[String],
    model: Model,
    known: &Constants,
) -> Unit {
    let mut pp = Preprocessor {
        files,
        known,
        model,
        definitions: HashMap::new(),
        including: Vec::new(),
        unit: Unit::default(),
    };
    for def in [model.define(), "__MSDOS__".into()].iter().chain(defines) {
        let (name, value) = def.split_once('=').unwrap_or((def, "1"));
        let body = lex(root, &[value.into()])
            .into_iter()
            .map(|t| t.text)
            .collect();
        pp.definitions
            .insert(name.trim().into(), Macro { params: None, body });
    }
    if let Some(header) = forced {
        pp.file(header);
    }
    // An umbrella can itself include the file being edited.
    if !pp.unit.includes.iter().any(|(_, id)| *id == root) {
        pp.file(root);
    }

    // A replacement may mention a name defined later, or one since redefined.
    let mut words = Vec::new();
    for (name, mac) in &pp.definitions {
        if mac.params.is_some() || mac.body.is_empty() {
            continue;
        }
        words.clear();
        words.extend(mac.body.iter().map(String::as_str));
        if expand(&mut words, &pp.definitions).is_some()
            && let Some(value) = expression(&words, known, Some(model), false)
        {
            pp.unit.constants.insert(name.clone(), value);
        }
    }
    pp.unit
}

struct Branch {
    site: Site,
    parent: bool,
    taken: bool,
    seen_else: bool,
}

impl Preprocessor<'_> {
    fn condition(&mut self, args: &[Token]) -> bool {
        let mut words: Vec<_> = args.iter().map(|t| t.text.as_str()).collect();
        if expand(&mut words, &self.definitions).is_none() {
            return false;
        }
        let Some(n) = expression(&words, self.known, Some(self.model), true) else {
            return false;
        };
        // Only substitute conditions that require BCC semantics. Leave
        // ordinary directives and malformed expressions for clangd to check.
        if words.iter().any(|&w| {
            matches!(
                w,
                "sizeof" | "signed" | "unsigned" | "short" | "int" | "long" | "char"
            ) || self.known.contains_key(w)
        }) && let [first, ..] = args
        {
            self.unit
                .conditions
                .push((first.site, args.last().unwrap().site, n != 0));
        }
        n != 0
    }

    fn file(&mut self, file: usize) {
        // A file may legitimately be included repeatedly with different macros.
        if self.including.contains(&file) {
            return;
        }
        self.including.push(file);
        let lines = &self.files[file].lines;
        let mut tokens = lex(file, lines).into_iter();
        let mut branches = Vec::<Branch>::new();
        let mut active = true;
        let mut directive = Vec::new();
        let mut previous = None;
        while let Some(token) = tokens.next() {
            let mut line = token.site.line;
            let first = previous != Some(line);
            previous = Some(line);
            if !first || token.text != "#" {
                if active {
                    if let Some((consumed, expanded)) = self
                        .definitions
                        .get(&token.text)
                        .and_then(|m| m.pasted(token.site, tokens.as_slice()))
                    {
                        tokens.nth(consumed - 1);
                        self.unit.tokens.extend(expanded);
                    } else {
                        self.unit.tokens.push(token);
                    }
                }
                continue;
            }
            directive.clear();
            loop {
                while tokens
                    .as_slice()
                    .first()
                    .is_some_and(|t| t.site.line == line)
                {
                    directive.push(tokens.next().unwrap());
                }
                if !directive
                    .last()
                    .is_some_and(|t| t.text == "\\" && t.site.line == line)
                    || !lines[line].trim_end().ends_with('\\')
                {
                    break;
                }
                directive.pop();
                line += 1;
            }
            let [command, args @ ..] = directive.as_slice() else {
                continue;
            };
            let site = command.site;
            let op = command.text.as_str();
            match op {
                "if" | "ifdef" | "ifndef" => {
                    let parent = active;
                    active = parent
                        && if op == "if" {
                            self.condition(args)
                        } else {
                            args.first().is_some_and(|t| {
                                self.definitions.contains_key(&t.text) == (op == "ifdef")
                            })
                        };
                    branches.push(Branch {
                        site,
                        parent,
                        taken: active,
                        seen_else: false,
                    });
                }
                "else" | "elif" => {
                    if let Some(b) = branches.last_mut().filter(|b| !b.seen_else) {
                        b.seen_else = op == "else";
                        active = b.parent && !b.taken && (b.seen_else || self.condition(args));
                        b.taken |= active;
                    } else {
                        self.unit
                            .diagnostics
                            .push((site, format!("unexpected #{op}")));
                    }
                }
                "endif" => {
                    if let Some(b) = branches.pop() {
                        active = b.parent;
                    } else {
                        self.unit
                            .diagnostics
                            .push((site, "unexpected #endif".into()));
                    }
                }
                _ if !active => {}
                "include" => self.include(file, args),
                "define" if !args.is_empty() => {
                    let mut body = directive.drain(1..);
                    let name = body.next().unwrap();
                    let params = if body.as_slice().first().is_some_and(|t| {
                        t.text == "("
                            && t.site.line == name.site.line
                            && t.site.col == name.site.col + name.site.len
                    }) {
                        body.next();
                        Some(
                            body.by_ref()
                                .take_while(|t| t.text != ")")
                                .filter(|t| t.text != ",")
                                .map(|t| t.text)
                                .collect(),
                        )
                    } else {
                        None
                    };
                    self.unit.macros.insert(name.text.clone(), name.site);
                    self.definitions.insert(
                        name.text,
                        Macro {
                            params,
                            body: body.map(|t| t.text).collect(),
                        },
                    );
                }
                "undef" => {
                    if let Some(name) = args.first() {
                        self.definitions.remove(&name.text);
                        self.unit.macros.remove(&name.text);
                    }
                }
                "error" => {
                    let mut message = String::from("#error");
                    let mut prev = site;
                    for t in args {
                        if t.site.line != prev.line || t.site.col > prev.col + prev.len {
                            message.push(' ');
                        }
                        message.push_str(&t.text);
                        prev = t.site;
                    }
                    self.unit.diagnostics.push((site, message));
                }
                _ => {}
            }
        }
        for b in branches {
            self.unit
                .diagnostics
                .push((b.site, "missing #endif".into()));
        }
        self.including.pop();
    }

    fn include(&mut self, file: usize, args: &[Token]) {
        let Some(first) = args.first() else { return };
        let mut site = first.site;
        let mut words: Vec<_> = args.iter().map(|t| t.text.as_str()).collect();
        if !matches!(words.first(), Some(&"<")) && !first.text.starts_with('"') {
            if expand(&mut words, &self.definitions).is_none() {
                return;
            }
        } else if let Some(end) = args
            .iter()
            .find(|t| t.text == ">" && t.site.line == site.line)
        {
            site.len = end.site.col + end.site.len - site.col;
        }
        let (name, local) = match words.as_slice() {
            ["<", path @ .., ">"] => (path.concat(), false),
            [quoted] => {
                let Some(path) = quoted.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
                    return;
                };
                (path.to_string(), true)
            }
            _ => return,
        };
        let path = name.replace('\\', "/");
        let find = |path: &str| {
            self.files.iter().position(|f| {
                f.name.eq_ignore_ascii_case(path)
                    || (f.name.contains('\\')
                        && f.name.replace('\\', "/").eq_ignore_ascii_case(path))
            })
        };
        let relative = self.files[file]
            .name
            .rsplit_once(['/', '\\'])
            .filter(|_| local)
            .and_then(|(dir, _)| find(&format!("{dir}/{path}")));
        let target = relative
            .or_else(|| find(&path))
            .or_else(|| path.rsplit_once('/').and_then(|(_, base)| find(base)));
        if let Some(index) = target {
            self.unit.includes.push((site, index));
            self.file(index);
        } else if local {
            // System headers may be installed only in the DOS compiler environment.
            self.unit
                .diagnostics
                .push((site, format!("include file not found: {name}")));
        }
    }
}

// Substitute tokens, not evaluated values: #define N 1+2 makes 3*N equal 5.
// Bound both recursive replacements and output on incomplete or cyclic definitions.
fn expand<'a>(words: &mut Vec<&'a str>, defs: &'a HashMap<String, Macro>) -> Option<()> {
    let mut i = 0;
    let mut remaining = 512usize;
    while let Some(&word) = words.get(i) {
        if word == "defined" {
            let paren = words.get(i + 1) == Some(&"(");
            let name = *words.get(i + 1 + usize::from(paren))?;
            if paren && words.get(i + 3) != Some(&")") {
                return None;
            }
            let result = if defs.contains_key(name) { "1" } else { "0" };
            words.splice(i..i + if paren { 4 } else { 2 }, [result]);
            i += 1;
            continue;
        }
        let Some(mac) = defs.get(word) else {
            i += 1;
            continue;
        };
        remaining = remaining.checked_sub(1)?;
        if let Some(params) = &mac.params {
            if words.get(i + 1) != Some(&"(") {
                i += 1;
                continue;
            }
            let mut args = Vec::new();
            let mut start = i + 2;
            let mut end = start;
            let mut depth = 0;
            loop {
                match *words.get(end)? {
                    ")" if depth == 0 => {
                        if start != end || !params.is_empty() {
                            args.push(start..end);
                        }
                        break;
                    }
                    "," if depth == 0 => {
                        args.push(start..end);
                        start = end + 1;
                    }
                    "(" => depth += 1,
                    ")" => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if args.len() != params.len() {
                return None;
            }
            let mut out = Vec::new();
            for part in &mac.body {
                if let Some(p) = params.iter().position(|s| s == part) {
                    out.extend_from_slice(&words[args[p].clone()]);
                } else {
                    out.push(part.as_str());
                }
                if out.len() > 4096 {
                    return None;
                }
            }
            words.splice(i..=end, out);
        } else {
            words.splice(i..=i, mac.body.iter().map(String::as_str));
        }
        if words.len() > 4096 {
            return None;
        }
    }
    Some(())
}

// In DOS C a signed long can represent every unsigned int. This ordering thus
// gives the usual arithmetic conversion for pairs of promoted integer operands.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Int,
    Unsigned,
    Long,
    ULong,
}

#[derive(Clone, Copy)]
struct Number(i64, Kind);

impl Kind {
    fn convert(self, n: i64) -> Number {
        Number(
            match self {
                Self::Int => n as i16 as i64,
                Self::Unsigned => n as u16 as i64,
                Self::Long => n as i32 as i64,
                Self::ULong => n as u32 as i64,
            },
            self,
        )
    }
}

fn literal(text: &str) -> Option<Number> {
    if let Some(c) = text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        let n = match c {
            "\\n" => 10,
            "\\r" => 13,
            "\\t" => 9,
            "\\a" => 7,
            "\\b" => 8,
            "\\v" => 11,
            "\\f" => 12,
            "\\\\" | "\\'" | "\\\"" | "\\?" => c.as_bytes()[1] as i64,
            _ if c.starts_with("\\x") => i64::from_str_radix(&c[2..], 16).ok()?,
            _ if c.starts_with('\\') => i64::from_str_radix(&c[1..], 8).ok()?,
            _ if c.len() == 1 => c.as_bytes()[0] as i64,
            _ => return None,
        };
        return Some(Number(n, Kind::Int));
    }
    let digits = text.trim_end_matches(['U', 'u', 'L', 'l']);
    let suffix = &text[digits.len()..];
    let (radix, digits) = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (16, hex)
    } else if digits.starts_with('0') {
        (8, digits)
    } else {
        (10, digits)
    };
    let n = u32::from_str_radix(digits, radix).ok()?;
    let unsigned = suffix.contains(['u', 'U']);
    let kind = if n > i32::MAX as u32 {
        Kind::ULong
    } else if suffix.contains(['l', 'L']) || n > u16::MAX as u32 {
        if unsigned { Kind::ULong } else { Kind::Long }
    } else if unsigned || (radix != 10 && n > i16::MAX as u32) {
        Kind::Unsigned
    } else if n > i16::MAX as u32 {
        Kind::Long
    } else {
        Kind::Int
    };
    Some(Number(n as i64, kind))
}

fn size_of(words: &[&str], model: Option<Model>, known: &Constants) -> Option<i64> {
    if let Some(star) = words.iter().rposition(|&w| w == "*") {
        let prefix = &words[..star];
        if let Some(&qual) = prefix
            .iter()
            .rev()
            .find(|w| matches!(w.trim_start_matches('_'), "near" | "far" | "huge" | "seg"))
        {
            return Some(if matches!(qual.trim_start_matches('_'), "near" | "seg") {
                2
            } else {
                4
            });
        }
        // Declaration expressions receive the translation unit's predefined
        // macros, while #if can use the selected model directly.
        let model = model.or_else(|| {
            [
                ("__TINY__", Model::Tiny),
                ("__SMALL__", Model::Small),
                ("__MEDIUM__", Model::Medium),
                ("__COMPACT__", Model::Compact),
                ("__LARGE__", Model::Large),
                ("__HUGE__", Model::Huge),
            ]
            .into_iter()
            .find_map(|(name, model)| known.contains_key(name).then_some(model))
        })?;
        let function = words[star + 1..].starts_with(&[")", "("]);
        return Some(if function {
            model.code_bytes()
        } else {
            model.data_bytes()
        } as i64);
    }
    let last = *words.last()?;
    if words.len() >= 2 && matches!(words[words.len() - 2], "." | "->") {
        return known.get(&format!("sizeof(.{last})")).copied();
    }
    if let [.., tag @ ("struct" | "enum" | "union"), name] = words {
        return known.get(&format!("sizeof({tag} {name})")).copied();
    }
    if words.contains(&"double") {
        return Some(if words.contains(&"long") { 10 } else { 8 });
    }
    if words.contains(&"long") || words.contains(&"float") {
        return Some(4);
    }
    if words.contains(&"char") {
        return Some(1);
    }
    if matches!(
        last,
        "int" | "short" | "signed" | "unsigned" | "_seg" | "__segment"
    ) {
        return Some(2);
    }
    known.get(&format!("sizeof({last})")).copied()
}

struct Expr<'a> {
    words: &'a [&'a str],
    known: &'a Constants,
    model: Option<Model>,
    directive: bool,
}

impl<'a> Expr<'a> {
    fn next(&mut self) -> Option<&'a str> {
        let (&word, rest) = self.words.split_first()?;
        self.words = rest;
        Some(word)
    }

    fn operand(&mut self) -> Option<&'a [&'a str]> {
        if self.words.first() != Some(&"(") {
            let one = self.words.get(..1)?;
            self.words = &self.words[1..];
            return Some(one);
        }
        self.next();
        let words = self.words;
        let mut nesting = 0;
        loop {
            match self.next()? {
                "(" => nesting += 1,
                ")" if nesting == 0 => return Some(&words[..words.len() - self.words.len() - 1]),
                ")" => nesting -= 1,
                _ => {}
            }
        }
    }

    fn parse(&mut self, min: u8, depth: u8, live: bool) -> Option<Number> {
        if depth >= 64 {
            return None;
        }
        let depth = depth + 1;
        let first = self.next()?;
        let mut lhs = match first {
            "(" if matches!(
                self.words.first(),
                Some(&("signed" | "unsigned" | "short" | "long" | "int" | "char"))
            ) =>
            {
                let mut unsigned = false;
                let mut long = false;
                let mut byte = false;
                loop {
                    match self.next()? {
                        "unsigned" => unsigned = true,
                        "long" => long = true,
                        "char" => byte = true,
                        "signed" | "short" | "int" => (),
                        ")" => break,
                        _ => return None,
                    }
                }
                let n = self.parse(12, depth, live)?.0;
                if byte {
                    Number(
                        if unsigned {
                            n as u8 as i64
                        } else {
                            n as i8 as i64
                        },
                        Kind::Int,
                    )
                } else {
                    match (long, unsigned) {
                        (false, false) => Kind::Int,
                        (false, true) => Kind::Unsigned,
                        (true, false) => Kind::Long,
                        (true, true) => Kind::ULong,
                    }
                    .convert(n)
                }
            }
            "(" => {
                let n = self.parse(1, depth, live)?;
                if self.next()? != ")" {
                    return None;
                }
                n
            }
            "sizeof" => {
                let operand = self.operand()?;
                Number(
                    if live {
                        size_of(operand, self.model, self.known)?
                    } else {
                        0
                    },
                    Kind::Unsigned,
                )
            }
            "-" | "+" | "!" | "~" => {
                let Number(n, kind) = self.parse(12, depth, live)?;
                match first {
                    "-" => kind.convert(n.wrapping_neg()),
                    "!" => Number((n == 0) as i64, Kind::Int),
                    "~" => kind.convert(!n),
                    _ => Number(n, kind),
                }
            }
            name if name.starts_with('\'') || name.as_bytes().first()?.is_ascii_digit() => {
                literal(name)?
            }
            name if name.starts_with(['_', '$', '@'])
                || name.as_bytes().first()?.is_ascii_alphabetic() =>
            {
                let value = self
                    .known
                    .get(name)
                    .copied()
                    .or_else(|| (self.directive || !live).then_some(0))?;
                Number(
                    value,
                    if i16::try_from(value).is_ok() {
                        Kind::Int
                    } else {
                        Kind::Long
                    },
                )
            }
            _ => return None,
        };
        while let Some(&op) = self.words.first() {
            let prec = match op {
                "?" => 1,
                "||" => 2,
                "&&" => 3,
                "|" => 4,
                "^" => 5,
                "&" => 6,
                "==" | "!=" => 7,
                "<" | ">" | "<=" | ">=" => 8,
                "<<" | ">>" => 9,
                "+" | "-" => 10,
                "*" | "/" | "%" => 11,
                _ => break,
            };
            if prec < min {
                break;
            }
            self.next();
            let truth = lhs.0 != 0;
            if op == "?" {
                let yes = self.parse(1, depth, live && truth)?;
                if self.next()? != ":" {
                    return None;
                }
                let no = self.parse(1, depth, live && !truth)?;
                lhs = if truth { yes } else { no };
                continue;
            }
            let rhs = self.parse(
                prec + 1,
                depth,
                live && !(op == "&&" && !truth || op == "||" && truth),
            )?;
            if !live {
                continue;
            }
            let kind = lhs.1.max(rhs.1);
            let a = kind.convert(lhs.0).0;
            let b = kind.convert(rhs.0).0;
            let boolean = |v: bool| Number(v as i64, Kind::Int);
            lhs = match op {
                "+" => kind.convert(a + b),
                "-" => kind.convert(a - b),
                "*" => kind.convert(a.wrapping_mul(b)),
                "/" => kind.convert(a.checked_div(b)?),
                "%" => kind.convert(a.checked_rem(b)?),
                "<<" => lhs.1.convert(lhs.0.checked_shl(rhs.0.try_into().ok()?)?),
                ">>" => lhs.1.convert(lhs.0.checked_shr(rhs.0.try_into().ok()?)?),
                "&" => kind.convert(a & b),
                "|" => kind.convert(a | b),
                "^" => kind.convert(a ^ b),
                "==" => boolean(a == b),
                "!=" => boolean(a != b),
                "<" => boolean(a < b),
                ">" => boolean(a > b),
                "<=" => boolean(a <= b),
                ">=" => boolean(a >= b),
                "&&" => boolean(truth && b != 0),
                "||" => boolean(truth || b != 0),
                _ => return None,
            };
        }
        Some(lhs)
    }
}

fn expression(
    words: &[&str],
    known: &Constants,
    model: Option<Model>,
    directive: bool,
) -> Option<i64> {
    let mut expr = Expr {
        words,
        known,
        model,
        directive,
    };
    let value = expr.parse(1, 0, true)?;
    expr.words.is_empty().then_some(value.0)
}

pub fn eval(tokens: &[Token], constants: &Constants) -> Option<i64> {
    if let [t] = tokens {
        return constants
            .get(&t.text)
            .copied()
            .or_else(|| literal(&t.text).map(|n| n.0));
    }
    let words: Vec<_> = tokens.iter().map(|t| t.text.as_str()).collect();
    expression(&words, constants, None, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, text: &str) -> Source {
        Source {
            name: name.into(),
            uri: format!("file:///{name}"),
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    #[test]
    fn includes_keep_sites_guards_and_translation_order() {
        let files = [
            source(
                "game.c",
                "#include \"INC\\Mode.H\"\n#include <inc\\mode.h>\n#if defined GR && GR == 2\nint pixels[WIDTH];\n#endif",
            ),
            source(
                "inc/mode.h",
                "#ifndef GUARD\n#define GUARD\n#include \"game.c\"\n#define WIDTH (GR * \\\n 160)\nint mode;\n#endif",
            ),
        ];
        let unit = preprocess(
            &files,
            0,
            None,
            &["GR=2".into()],
            Model::Medium,
            &Constants::new(),
        );
        assert!(unit.diagnostics.is_empty());
        assert_eq!(
            unit.includes.iter().map(|i| i.1).collect::<Vec<_>>(),
            [1, 0, 1]
        );
        assert_eq!(unit.constants["WIDTH"], 320);
        assert_eq!(unit.macros["WIDTH"].file, 1);
        assert_eq!(
            unit.tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>(),
            ["int", "mode", ";", "int", "pixels", "[", "WIDTH", "]", ";"]
        );
        assert_eq!(unit.tokens[6].site.line, 3);
    }

    #[test]
    fn declaration_sizes_keep_tags_separate_and_use_the_model() {
        let known = Constants::from([
            ("__COMPACT__".into(), 1),
            ("sizeof(S)".into(), 1),
            ("sizeof(struct S)".into(), 6),
            ("sizeof(union S)".into(), 4),
        ]);
        let calc = |s: &str| eval(&lex(0, &[s.into()]), &known);
        assert_eq!(calc("sizeof(struct S) - sizeof(S)"), Some(5));
        assert_eq!(calc("sizeof(union S)"), Some(4));
        assert_eq!(calc("sizeof(enum S)"), None);
        assert_eq!(calc("sizeof(int *)"), Some(4));
        assert_eq!(calc("sizeof(void (*)(void))"), Some(2));
    }

    #[test]
    fn branches_consult_dos_sizes_enums_and_current_defines() {
        let files = [source(
            "test.c",
            r#"#define N 1+2
#define BIT(i) (1U << (i))
#define MASK BIT(3)
#if MISSING
#define BAD
#if 1
#error nested inactive
#endif
#elif defined(ON) && defined(__MEDIUM__) && !defined BAD && 3*N == 5
#if sizeof(ob->temp4) == 2 && sizeof(tiles) == 20 && sizeof(int *) == 2 && sizeof(void (*)(void)) == 4
#if MASK == 8 && UP == 1 && sizeof(char far *) == 4
int enabled;
#endif
#endif
#else
#error skipped
#endif
#undef ON
#ifndef ON
#error check failed!
#endif"#,
        )];
        let known = Constants::from([
            ("sizeof(.temp4)".into(), 2),
            ("sizeof(tiles)".into(), 20),
            ("UP".into(), 1),
        ]);
        let unit = preprocess(&files, 0, None, &["ON".into()], Model::Medium, &known);
        assert_eq!(unit.tokens[1].text, "enabled");
        assert_eq!(unit.constants["MASK"], 8);
        assert!(!unit.constants.contains_key("ON"));
        assert!(!unit.macros.contains_key("BAD"));
        assert_eq!(unit.diagnostics.len(), 1);
        assert_eq!(unit.diagnostics[0].1, "#error check failed!");
    }

    #[test]
    fn integer_conversions_precedence_and_incomplete_expressions() {
        let calc = |s: &str| eval(&lex(0, &[s.into()]), &Constants::new());
        assert_eq!(calc("(signed int)0xffff"), Some(-1));
        assert_eq!(calc("~0u"), Some(65535));
        assert_eq!(calc("1UL << 16 | 03 * 2"), Some(65542));
        assert_eq!(calc("1 ? 'A' - '\\x40' : 1/0"), Some(1));
        assert_eq!(calc("0 && (1/0)"), Some(0));
        assert_eq!(calc("unknown + 1"), None);
        assert_eq!(calc("sizeof("), None);
        assert_eq!(calc("1 << -1"), None);
    }
}
