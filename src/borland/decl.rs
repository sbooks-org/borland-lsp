//! C declarations in a preprocessed translation unit. Declarators are read
//! from the base type outwards, so `*a[3]` and `(*a)[3]` have different ABIs.
use super::{Analysis, Decl, Model, Token, pp};
use crate::index::identifier;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::ops::Range;

pub fn analyze(tokens: &[Token], model: Model, constants: &HashMap<String, i64>) -> Analysis {
    // Skip balanced expressions, initializers and bodies without token copies.
    let mut close = vec![tokens.len(); tokens.len()];
    let mut stack = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t.text.as_str() {
            "(" => stack.push((i, ")")),
            "[" => stack.push((i, "]")),
            "{" => stack.push((i, "}")),
            s if stack.last().is_some_and(|&(_, expected)| expected == s) => {
                close[stack.pop().unwrap().0] = i;
            }
            _ => {}
        }
    }
    let mut values = constants.clone();
    values.entry(model.define()).or_insert(1);
    let mut parser = Parser {
        tokens,
        close,
        model,
        values,
        scopes: vec![Scope::default()],
        tags: Vec::new(),
        ambiguous: HashSet::new(),
        out: Analysis::default(),
        depth: 0,
    };
    parser.block(0, tokens.len());
    parser.out
}

#[derive(Clone, Copy)]
struct Layout {
    bytes: usize,
    align: usize,
}

impl Layout {
    fn scalar(bytes: usize) -> Self {
        Self {
            bytes,
            align: bytes.min(2),
        }
    }
}

struct Record {
    union: bool,
    layout: Option<Layout>,
}

impl Record {
    fn place(&mut self, member: Option<Layout>) -> Option<usize> {
        let mut offset = self.union.then_some(0);
        self.layout = self.layout.zip(member).and_then(|(mut record, field)| {
            record.align = record.align.max(field.align);
            if self.union {
                record.bytes = record.bytes.max(field.bytes);
            } else {
                offset = record.bytes.checked_next_multiple_of(field.align);
                record.bytes = offset?.checked_add(field.bytes)?;
            }
            Some(record)
        });
        offset
    }

    fn finish(self) -> Option<Layout> {
        let mut layout = self.layout.filter(|l| l.bytes != 0)?;
        layout.bytes = layout.bytes.checked_next_multiple_of(layout.align)?;
        Some(layout)
    }
}

#[derive(Default)]
struct Tag {
    layout: Option<Layout>,
    // A typedef or extern object can name an incomplete record.
    pending: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
struct Qualifiers {
    distance: Option<&'static str>,
    call: Option<&'static str>,
}

impl Qualifiers {
    fn take(&mut self, word: &str) -> bool {
        match word {
            "near" | "_near" | "__near" => self.distance = Some("near"),
            "far" | "_far" | "__far" | "_FARCALL" => self.distance = Some("far"),
            "huge" | "_huge" | "__huge" => self.distance = Some("huge"),
            "_seg" | "__seg" => self.distance = Some("_seg"),
            "interrupt" | "_interrupt" | "__interrupt" => self.call = Some("interrupt"),
            "pascal" | "_pascal" | "__pascal" => self.call = Some("pascal"),
            "cdecl" | "_cdecl" | "__cdecl" | "_Cdecl" | "_CType" => self.call = Some("cdecl"),
            // In the Borland DOS runtime headers these expand to nothing.
            "_FAR" | "_FARFUNC" | "_export" | "__export" => {}
            _ => return false,
        }
        true
    }

    fn address(self, model: Model, function: bool) -> Address {
        let call = function.then_some(self.call.unwrap_or("cdecl"));
        let distance = if call == Some("interrupt") {
            "far"
        } else {
            self.distance.unwrap_or_else(|| {
                let bytes = if function {
                    model.code_bytes()
                } else {
                    model.data_bytes()
                };
                if bytes == 2 { "near" } else { "far" }
            })
        };
        Address { distance, call }
    }
}

#[derive(Clone, Copy)]
struct Address {
    distance: &'static str,
    call: Option<&'static str>,
}

impl Address {
    fn bytes(self) -> usize {
        if matches!(self.distance, "far" | "huge") {
            4
        } else {
            2
        }
    }
}

#[derive(Clone, Copy)]
enum Type {
    Object(Option<Layout>),
    Tagged(usize),
    Pointer(Address),
    Function(Qualifiers),
    Array(Option<Layout>, Option<Address>, Qualifiers),
}

impl Type {
    fn layout(self, tags: &[Tag]) -> Option<Layout> {
        match self {
            Self::Object(l) | Self::Array(l, ..) => l,
            Self::Tagged(i) => tags[i].layout,
            Self::Pointer(addr) => Some(Layout::scalar(addr.bytes())),
            Self::Function(_) => None,
        }
    }

    fn pointer(self) -> Option<Address> {
        match self {
            Self::Pointer(a) | Self::Array(_, Some(a), _) => Some(a),
            _ => None,
        }
    }

    fn describe(self, text: &mut String, model: Model) {
        if let Self::Function(q) = self {
            let addr = q.address(model, true);
            write!(text, " /* {} {} */", addr.distance, addr.call.unwrap()).unwrap();
        } else if let Some(addr) = self.pointer() {
            write!(text, " /* {} ", addr.distance).unwrap();
            if let Some(call) = addr.call {
                write!(text, "{call} function ").unwrap();
            } else if addr.distance == "_seg" {
                text.push_str("segment ");
            } else {
                text.push_str("data ");
            }
            text.push_str("pointer */");
        }
    }
}

struct Spec {
    ty: Type,
    end: usize,
    storage: &'static str,
    qualifiers: Qualifiers,
}

enum Op {
    Pointer(Qualifiers),
    Function(Qualifiers, Range<usize>),
    Array(Qualifiers, Range<usize>),
}

#[derive(Default)]
struct Scope<'a> {
    aliases: HashMap<&'a str, Option<Type>>,
    tags: HashMap<(&'a str, &'a str), usize>,
    restore: Vec<(String, Option<i64>)>,
}

enum Context<'a> {
    File,
    Local,
    Field(&'a mut Record),
    Param { definition: bool },
}

struct Parser<'a> {
    tokens: &'a [Token],
    close: Vec<usize>,
    model: Model,
    values: HashMap<String, i64>,
    scopes: Vec<Scope<'a>>,
    tags: Vec<Tag>,
    ambiguous: HashSet<String>,
    out: Analysis,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn word(&self, i: usize) -> &'a str {
        self.tokens.get(i).map_or("", |t| &t.text)
    }

    fn until(&self, mut i: usize, end: usize, stops: &[&str]) -> usize {
        while i < end && !stops.contains(&self.word(i)) {
            i = match self.word(i) {
                "(" | "[" | "{" => self.close[i].min(end) + 1,
                _ => i + 1,
            };
        }
        i.min(end)
    }

    fn expression(&self, range: Range<usize>) -> Option<i64> {
        pp::eval(&self.tokens[range], &self.values)
    }

    fn alias(&self, name: &str) -> Option<Type> {
        self.scopes
            .iter()
            .rev()
            .find_map(|s| s.aliases.get(name))
            .copied()
            .flatten()
    }

    // Keep the evaluator lexical. The preprocessor's second pass only has a
    // flat name lookup, so don't export a guess for conflicting member sizes.
    fn constant(&mut self, key: String, value: i64) {
        let field = key.starts_with("sizeof(.");
        if self.ambiguous.contains(&key) {
            return;
        }
        if field && self.out.constants.get(&key).is_some_and(|&n| n != value) {
            self.out.constants.remove(&key);
            self.values.remove(&key);
            self.ambiguous.insert(key);
            return;
        }
        let previous = self.values.insert(key.clone(), value);
        if self.scopes.len() > 1 && !field {
            self.scopes
                .last_mut()
                .unwrap()
                .restore
                .push((key.clone(), previous));
            self.out.constants.entry(key).or_insert(value);
        } else {
            self.out.constants.insert(key, value);
        }
    }

    fn pop_scope(&mut self) {
        for (key, old) in self.scopes.pop().unwrap().restore.into_iter().rev() {
            if let Some(value) = old {
                self.values.insert(key, value);
            } else {
                self.values.remove(&key);
            }
        }
    }

    fn block(&mut self, mut i: usize, end: usize) {
        if self.scopes.len() > 64 {
            return;
        }
        while i < end {
            match self.word(i) {
                ";" | ":" => i += 1,
                "{" => {
                    let close = self.close[i].min(end);
                    self.scopes.push(Scope::default());
                    self.block(i + 1, close);
                    self.pop_scope();
                    i = close + 1;
                }
                "for" if self.word(i + 1) == "(" => {
                    let head = self.close[i + 1].min(end);
                    let stop = self.until(head + 1, end, &[";", "{"]);
                    let after = if stop < end && self.word(stop) == "{" {
                        self.close[stop].min(end) + 1
                    } else {
                        stop + 1
                    };
                    self.scopes.push(Scope::default());
                    self.declaration(i + 2, head, after, Context::Local);
                    self.block(head + 1, after.min(end));
                    self.pop_scope();
                    i = after;
                }
                _ => {
                    let ctx = if self.scopes.len() == 1 {
                        Context::File
                    } else {
                        Context::Local
                    };
                    i = self
                        .declaration(i, end, end, ctx)
                        .unwrap_or_else(|| self.until(i, end, &[";", "{", ":"]));
                }
            }
        }
    }

    fn specifiers(
        &mut self,
        start: usize,
        end: usize,
        scope: usize,
        ctx: &Context<'_>,
    ) -> Option<Spec> {
        let mut i = start;
        let mut storage = "";
        let mut ty = None;
        let mut primitive = None;
        let mut long = false;
        let mut qualifiers = Qualifiers::default();
        while i < end {
            let word = self.word(i);
            let untyped = ty.is_none() && primitive.is_none();
            match word {
                "typedef" => storage = "typedef",
                "extern" => storage = "extern",
                "static" => storage = "static",
                "auto" | "register" | "const" | "volatile" | "inline" | "__inline" => {}
                "struct" | "union" | "enum" if untyped => {
                    let (base, next) = self.aggregate(i, end, scope);
                    ty = Some(base);
                    i = next;
                    continue;
                }
                "void" | "char" | "int" | "short" | "long" | "unsigned" | "signed" | "float"
                | "double"
                    if ty.is_none() =>
                {
                    long |= word == "long";
                    primitive = Some(match word {
                        "void" => 0,
                        "char" => 1,
                        "float" => 4,
                        "double" => 8,
                        _ => primitive.unwrap_or(2),
                    });
                }
                _ if untyped && qualifiers.take(word) => {}
                _ if untyped
                    && identifier(word)
                    && !matches!(
                        word,
                        "return"
                            | "goto"
                            | "case"
                            | "else"
                            | "do"
                            | "if"
                            | "while"
                            | "switch"
                            | "sizeof"
                    ) =>
                {
                    if let Some(alias) = self.alias(word) {
                        ty = Some(alias);
                    } else if matches!(ctx, Context::File)
                        && self.word(i + 1) == "("
                        && self.word(self.close[i + 1] + 1) == "{"
                    {
                        // C89 implicit int, e.g. main(void) { ... }.
                        primitive = Some(2);
                        break;
                    } else if identifier(self.word(i + 1))
                        || (!matches!(ctx, Context::Local) && self.word(i + 1) == "*")
                    {
                        // A header may be missing while editing. Keep the name,
                        // not a made-up size for the unresolved type.
                        ty = Some(Type::Object(None));
                    } else {
                        break;
                    }
                }
                _ => break,
            }
            i += 1;
        }
        let ty = if let Some(ty) = ty {
            ty
        } else {
            let bytes = match (primitive?, long) {
                (8, true) => 10,
                (2, true) => 4,
                (n, _) => n,
            };
            Type::Object((bytes != 0).then(|| Layout::scalar(bytes)))
        };
        Some(Spec {
            ty,
            end: i,
            storage,
            qualifiers,
        })
    }

    fn aggregate(&mut self, start: usize, end: usize, scope: usize) -> (Type, usize) {
        let keyword = self.word(start);
        let named = start + 1 < end && identifier(self.word(start + 1));
        let open = start + 1 + usize::from(named);
        let body = open < end && self.word(open) == "{";
        let mut tag = None;
        let mut site = None;
        if named {
            let name = self.word(start + 1);
            let key = (keyword, name);
            let found = if body || self.word(open) == ";" {
                self.scopes.last().unwrap().tags.get(&key)
            } else {
                self.scopes.iter().rev().find_map(|s| s.tags.get(&key))
            }
            .copied();
            let id = found.unwrap_or_else(|| {
                let id = self.tags.len();
                self.tags.push(Tag::default());
                self.scopes.last_mut().unwrap().tags.insert(key, id);
                id
            });
            if body || found.is_none() {
                site = Some(self.out.decls.len());
                self.out.decls.push(Decl {
                    site: self.tokens[start + 1].site,
                    name: name.into(),
                    detail: format!("{keyword} {name}"),
                    kind: if keyword == "enum" { 10 } else { 23 },
                    size: None,
                    scope: start + 1..scope,
                    external: false,
                    definition: body,
                });
            }
            tag = Some(id);
        }
        if !body {
            return (tag.map_or(Type::Object(None), Type::Tagged), open);
        }
        let close = self.close[open].min(end);
        let mut i = open + 1;
        let layout = if keyword == "enum" {
            self.enumerators(i, close, scope);
            Some(Layout::scalar(2))
        } else {
            let mut record = Record {
                union: keyword == "union",
                layout: Some(Layout { bytes: 0, align: 1 }),
            };
            while i < close {
                if let Some(next) = self.declaration(i, close, scope, Context::Field(&mut record)) {
                    i = next;
                } else {
                    record.layout = None;
                    i = self.until(i, close, &[";"]) + 1;
                }
            }
            record.finish()
        };
        let layout = if close == end { None } else { layout };
        if let (Some(id), Some(site)) = (tag, site) {
            self.tags[id].layout = layout;
            if let Some(l) = layout {
                self.out.decls[site].size = Some(l.bytes);
                self.constant(
                    format!("sizeof({})", self.out.decls[site].detail),
                    l.bytes as i64,
                );
                for idx in std::mem::take(&mut self.tags[id].pending) {
                    self.out.decls[idx].size = Some(l.bytes);
                    self.constant(
                        format!("sizeof({})", self.out.decls[idx].name),
                        l.bytes as i64,
                    );
                }
            }
        }
        (
            tag.map_or(Type::Object(layout), Type::Tagged),
            (close + 1).min(end),
        )
    }

    fn enumerators(&mut self, mut i: usize, end: usize, scope: usize) {
        let mut next = Some(0i64);
        while i < end {
            let comma = self.until(i, end, &[","]);
            let name = self.word(i);
            if identifier(name) {
                let value = if i + 1 == comma {
                    next
                } else if self.word(i + 1) == "=" {
                    self.expression(i + 2..comma)
                } else {
                    None
                };
                next = value.and_then(|n| n.checked_add(1));
                let mut detail = name.to_owned();
                if let Some(n) = value {
                    self.constant(name.into(), n);
                    write!(detail, " = {n}").unwrap();
                }
                self.out.decls.push(Decl {
                    site: self.tokens[i].site,
                    name: name.into(),
                    kind: 22,
                    detail,
                    size: Some(2),
                    scope: i..scope,
                    external: false,
                    definition: true,
                });
            }
            i = comma + 1;
        }
    }

    // Prefix pointers bind less tightly than postfix dimensions and parameter
    // lists. Enter a parenthesized declarator only after its outer suffixes.
    fn declarator(
        &self,
        mut i: usize,
        end: usize,
        mut q: Qualifiers,
        ops: &mut Vec<Op>,
        depth: usize,
    ) -> Option<(usize, usize)> {
        if depth > 64 {
            return None;
        }
        while i < end {
            match self.word(i) {
                "*" => ops.push(Op::Pointer(std::mem::take(&mut q))),
                "const" | "volatile" => {}
                word if q.take(word) => {}
                _ => break,
            }
            i += 1;
        }
        if i >= end {
            return None;
        }
        let direct = i;
        let group = self.word(i) == "(";
        if group {
            i = self.close[i].min(end) + 1;
        } else if identifier(self.word(i)) {
            i += 1;
        } else {
            return None;
        }
        let suffix = ops.len();
        while i < end && matches!(self.word(i), "(" | "[") {
            let close = self.close[i].min(end);
            let range = i + 1..close;
            ops.push(if self.word(i) == "(" {
                Op::Function(q, range)
            } else {
                Op::Array(q, range)
            });
            i = close + 1;
        }
        ops[suffix..].reverse();
        let name = if group {
            let close = self.close[direct].min(end);
            let (name, next) =
                self.declarator(direct + 1, close, Qualifiers::default(), ops, depth + 1)?;
            if next != close {
                return None;
            }
            name
        } else {
            direct
        };
        Some((name, i.min(end)))
    }

    fn derive(&self, mut ty: Type, ops: &[Op], init: Range<usize>, param: bool) -> Type {
        for (idx, op) in ops.iter().enumerate() {
            ty = match op {
                Op::Pointer(q) => {
                    let addr = if let Type::Function(f) = ty {
                        Qualifiers {
                            distance: q.distance.or(f.distance),
                            call: q.call.or(f.call),
                        }
                        .address(self.model, true)
                    } else {
                        q.address(self.model, false)
                    };
                    Type::Pointer(addr)
                }
                Op::Function(q, _) => Type::Function(*q),
                Op::Array(q, range) => {
                    let count = if self.word(range.end) != "]" {
                        None
                    } else if range.is_empty() && idx + 1 == ops.len() {
                        self.initializer_count(init.clone(), ty)
                    } else {
                        self.expression(range.clone())
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&n| n > 0)
                    };
                    let layout = ty.layout(&self.tags).and_then(|mut element| {
                        element.bytes = element.bytes.checked_mul(count?)?;
                        if element.bytes > u32::MAX as usize {
                            return None;
                        }
                        Some(element)
                    });
                    Type::Array(layout, ty.pointer(), *q)
                }
            };
        }
        if param {
            match ty {
                Type::Array(_, _, q) => return Type::Pointer(q.address(self.model, false)),
                Type::Function(q) => return Type::Pointer(q.address(self.model, true)),
                _ => {}
            }
        }
        ty
    }

    fn initializer_count(&self, range: Range<usize>, ty: Type) -> Option<usize> {
        let mut i = range.start;
        if range.is_empty() {
            return None;
        }
        if self.word(i) == "{" {
            let end = self.close[i];
            if end >= range.end {
                return None;
            }
            if self.word(i + 1).starts_with('"') && ty.layout(&self.tags)?.bytes == 1 {
                let last = end - usize::from(self.word(end - 1) == ",");
                return self.initializer_count(i + 1..last, ty);
            }
            let mut count = 0;
            i += 1;
            while i < end {
                // Without braces an initializer may span several subobjects.
                if matches!(ty, Type::Tagged(_) | Type::Array(..)) && self.word(i) != "{" {
                    return None;
                }
                let comma = self.until(i, end, &[","]);
                if comma == i {
                    return None;
                }
                i = comma + 1;
                count += 1;
            }
            return (count != 0).then_some(count);
        }
        if ty.layout(&self.tags)?.bytes != 1 {
            return None;
        }
        let mut bytes = 1; // one nul, also for adjacent literals
        for token in &self.tokens[range] {
            let mut chars = token
                .text
                .strip_prefix('"')?
                .strip_suffix('"')?
                .chars()
                .peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next()? {
                        'x' => while chars.next_if(char::is_ascii_hexdigit).is_some() {},
                        '0'..='7' => {
                            for _ in 0..2 {
                                chars.next_if(|c| matches!(c, '0'..='7'));
                            }
                        }
                        _ => {}
                    }
                }
                bytes += 1;
            }
        }
        Some(bytes)
    }

    fn render(&self, spec: Range<usize>, declarator: Range<usize>) -> String {
        let mut text = String::new();
        let mut prev = "";
        for range in [spec, declarator] {
            let mut i = range.start;
            while i < range.end {
                let mut word = self.word(i);
                if word == "{" {
                    word = "{ ... }";
                    i = self.close[i];
                }
                let attached = matches!(word, "]" | ")" | "[" | ",")
                    || matches!(prev, "(" | "[" | "*")
                    || (word == "(" && i > range.start && self.word(i + 1) != "*");
                if !text.is_empty() && !attached {
                    text.push(' ');
                }
                text.push_str(word);
                prev = word;
                i += 1;
            }
        }
        text
    }

    fn declaration(
        &mut self,
        start: usize,
        end: usize,
        scope: usize,
        mut ctx: Context<'_>,
    ) -> Option<usize> {
        if self.depth >= 64 {
            return None;
        }
        self.depth += 1;
        let spec = self.specifiers(start, end, scope, &ctx);
        self.depth -= 1;
        let spec = spec?;
        let mut i = spec.end;
        if i >= end || self.word(i) == ";" {
            return Some(i + 1);
        }
        let param = matches!(ctx, Context::Param { .. });
        let mut ops = Vec::new();
        while i < end {
            ops.clear();
            let Some((name, next)) = self.declarator(i, end, spec.qualifiers, &mut ops, 0) else {
                if let Context::Field(record) = &mut ctx {
                    record.layout = None;
                }
                return Some(self.until(i, end, &[";"]) + 1);
            };
            let initialized = next < end && self.word(next) == "=";
            let bitfield = next < end && self.word(next) == ":";
            let stop = if initialized || bitfield {
                self.until(next + 1, end, &[",", ";"])
            } else {
                next
            };
            let ty = self.derive(spec.ty, &ops, (next + 1).min(stop)..stop, param);
            let alias = spec.storage == "typedef";
            let function = !alias && matches!(ty, Type::Function(_));
            let body = function && next < end && self.word(next) == "{";
            let mut detail = self.render(start..spec.end, i..if bitfield { stop } else { next });
            ty.describe(&mut detail, self.model);
            let layout = if bitfield {
                None
            } else {
                ty.layout(&self.tags)
            };
            let field = matches!(ctx, Context::Field(_));
            let kind = if let Context::Field(record) = &mut ctx {
                if let Some(offset) = record.place(layout) {
                    write!(detail, " /* offset {offset} */").unwrap();
                }
                8
            } else if alias {
                26
            } else if function {
                12
            } else {
                13
            };
            let external = !field
                && !param
                && !alias
                && spec.storage != "static"
                && (function || matches!(ctx, Context::File) || spec.storage == "extern");
            let definition = if let Context::Param { definition } = ctx {
                definition
            } else if function {
                body
            } else {
                initialized || spec.storage != "extern"
            };
            let ident = self.word(name);
            let size = layout.map(|l| l.bytes);
            if !field && (alias || self.alias(ident).is_some()) {
                self.scopes
                    .last_mut()
                    .unwrap()
                    .aliases
                    .insert(ident, alias.then_some(ty));
            }
            if !matches!(ctx, Context::Param { definition: false }) {
                if let Some(bytes) = size {
                    let prefix = if field { "." } else { "" };
                    self.constant(format!("sizeof({prefix}{ident})"), bytes as i64);
                } else if let Type::Tagged(id) = ty
                    && !field
                {
                    self.tags[id].pending.push(self.out.decls.len());
                }
            }
            self.out.decls.push(Decl {
                site: self.tokens[name].site,
                name: ident.into(),
                detail,
                size,
                kind,
                scope: name..scope,
                external,
                definition,
            });
            for (idx, op) in ops.iter().enumerate() {
                let Op::Function(_, args) = op else { continue };
                let definition = body && idx + 1 == ops.len();
                if !definition
                    && (args.is_empty() || args.len() == 1 && self.word(args.start) == "void")
                {
                    continue;
                }
                let close = if definition {
                    self.close[next].min(end)
                } else {
                    args.end
                };
                self.parameters(args.clone(), close, definition);
                if definition {
                    self.block(next + 1, close);
                    self.pop_scope();
                    return Some(close + 1);
                }
            }
            if stop >= end || self.word(stop) != "," {
                return Some(stop + usize::from(self.word(stop) == ";"));
            }
            i = stop + 1;
        }
        Some(i)
    }

    fn parameters(&mut self, args: Range<usize>, scope: usize, definition: bool) {
        self.scopes.push(Scope::default());
        let mut i = args.start;
        self.depth += 1;
        while i < args.end {
            let comma = self.until(i, args.end, &[","]);
            self.declaration(i, comma, scope, Context::Param { definition });
            i = comma + 1;
        }
        self.depth -= 1;
        if !definition {
            self.pop_scope();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borland::lex;

    fn parse(source: &str, model: Model) -> Analysis {
        analyze(&lex(0, &[source.into()]), model, &HashMap::new())
    }

    fn named<'a>(analysis: &'a Analysis, name: &str) -> &'a Decl {
        analysis.decls.iter().find(|d| d.name == name).unwrap()
    }

    #[test]
    fn declarator_binding_and_code_vs_data_models() {
        let src = "int *rows[5], (*row)[5]; void (*hooks[3])(int); void (near *cb)(void); \
                   typedef void interrupt (*Vector)(void); Vector old; char huge *map; \
                   void _seg *page; int far *near *chain; int near pascal handler(void);";
        let medium = parse(src, Model::Medium);
        assert_eq!(named(&medium, "rows").size, Some(10));
        assert_eq!(named(&medium, "row").size, Some(2));
        assert_eq!(named(&medium, "hooks").size, Some(12));
        assert_eq!(named(&medium, "cb").size, Some(2));
        assert_eq!(named(&medium, "map").size, Some(4));
        assert!(named(&medium, "handler").detail.contains("near pascal"));
        let compact = parse(src, Model::Compact);
        assert_eq!(named(&compact, "rows").size, Some(20));
        assert_eq!(named(&compact, "hooks").size, Some(6));
        assert_eq!(named(&compact, "page").size, Some(2));
        assert_eq!(named(&compact, "chain").size, Some(2));
        assert_eq!(named(&compact, "old").size, Some(4));
        assert!(named(&compact, "old").detail.contains("far interrupt"));
    }

    #[test]
    fn records_preserve_element_alignment_and_forward_aliases() {
        let a = parse(
            "typedef struct Node Node; typedef char Pair[2]; \
            struct Node { char tag; Pair chars; union { long n; char raw[5]; } data; Node *next; }; \
            Node table[2]; struct Broken { int unknown[MISSING]; int after; } broken;",
            Model::Medium,
        );
        assert!(named(&a, "chars").detail.contains("offset 1"));
        assert!(named(&a, "raw").detail.contains("offset 0"));
        assert!(named(&a, "data").detail.contains("offset 4"));
        assert!(named(&a, "next").detail.contains("offset 10"));
        assert_eq!(a.constants["sizeof(.data)"], 6);
        assert_eq!(a.constants["sizeof(Node)"], 12);
        assert_eq!(a.constants["sizeof(table)"], 24);
        assert_eq!(named(&a, "broken").size, None);
        assert!(!named(&a, "after").detail.contains("offset"));
    }

    #[test]
    fn array_parameters_decay_in_their_address_space() {
        let a = parse(
            "typedef char near Line[80]; void copy(Line dst, char far src[]) { int widths[sizeof(int *)]; }",
            Model::Compact,
        );
        assert_eq!(named(&a, "dst").size, Some(2));
        assert_eq!(named(&a, "src").size, Some(4));
        assert_eq!(named(&a, "widths").size, Some(8));
    }

    #[test]
    fn dimensions_follow_enum_values_and_initializers() {
        let a = parse(
            r#"enum { A = 1 << 2, B, C = B + 1, X = UNKNOWN, Y, Z = 2 };
            typedef unsigned long U; U matrix[B][C]; char text[] = "A\n" "BC";
            int samples[] = { 1, (2 + 3), 4, }; extern int incomplete[];"#,
            Model::Small,
        );
        assert_eq!(a.constants["C"], 6);
        assert!(!a.constants.contains_key("Y"));
        assert_eq!(a.constants["Z"], 2);
        assert_eq!(a.constants["sizeof(matrix)"], 120);
        assert_eq!(a.constants["sizeof(text)"], 5);
        assert_eq!(a.constants["sizeof(samples)"], 6);
        assert_eq!(named(&a, "incomplete").size, None);
    }

    #[test]
    fn declarations_do_not_leak_from_prototypes_or_blocks() {
        let a = parse(
            "extern int api(char proto[]); static int local; \
            int api(char arg[]) { int x; { long x; x++; } return x; } int tail;",
            Model::Medium,
        );
        let mut functions = a.decls.iter().filter(|d| d.name == "api");
        let prototype = functions.next().unwrap();
        let definition = functions.next().unwrap();
        assert!(prototype.external && !prototype.definition);
        assert!(definition.external && definition.definition);
        assert!(!named(&a, "local").external);
        let param = named(&a, "arg");
        assert_eq!(param.size, Some(2));
        assert!(!named(&a, "proto").scope.contains(&param.scope.start));
        let mut locals = a.decls.iter().filter(|d| d.name == "x");
        let outer = locals.next().unwrap();
        let inner = locals.next().unwrap();
        assert!(outer.scope.contains(&inner.scope.end));
        assert!(param.scope.contains(&outer.scope.start));
        assert!(!param.scope.contains(&named(&a, "tail").scope.start));
    }
}
