//! A translation unit owns its includes. Procedures and macros add lexical scopes;
//! only PUBLIC and EXTRN names are joined across translation units.
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(?:[^"]|"")*"|'(?:[^']|'')*'|;.*|[a-zA-Z_@?$][\w@?$]*|\d\w*|\S"#).unwrap()
});
static INCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)^\s*include\s+["'<]?([^\s"'>;]+)"#).unwrap());

pub struct Source {
    pub name: String,
    pub uri: String,
    pub lines: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Site {
    pub file: usize,
    pub line: usize,
    pub col: usize,
    pub len: usize,
}

impl Site {
    pub fn range(self) -> Value {
        json!({"start":{"line":self.line,"character":self.col},"end":{"line":self.line,"character":self.col+self.len}})
    }
    pub fn location(self, files: &[Source]) -> Value {
        json!({"uri": files[self.file].uri, "range":self.range()})
    }
}

pub struct Symbol {
    pub site: Site,
    pub name: String,
    pub kind: &'static str,
    pub owner: Option<usize>,
    pub value: Option<i64>,
    pub uses: BTreeSet<Site>,
    pub linked: bool,
}

#[derive(Default)]
struct Scope {
    parent: Option<usize>,
    owner: Option<usize>,
    names: BTreeMap<String, usize>,
}

#[derive(Default)]
pub struct Index {
    pub symbols: Vec<Symbol>,
    pub links: HashMap<String, Vec<usize>>,
    pub diagnostics: HashMap<usize, Vec<Value>>,
    scopes: Vec<Scope>,
    contexts: BTreeMap<(usize, usize), usize>,
    bindings: HashMap<(usize, usize), Vec<(Site, usize)>>,
    definitions: HashMap<Site, usize>,
}

impl Index {
    pub fn build(files: &[Source], defines: &[String]) -> Self {
        let mut index = Self::default();
        let names: HashMap<_, _> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.to_ascii_uppercase(), i))
            .collect();
        // Consider includes in inactive branches too: don't parse the CGA backend as
        // another standalone module when the active build selects EGA.
        let edges: Vec<Vec<_>> = files
            .iter()
            .map(|f| {
                f.lines
                    .iter()
                    .filter_map(|line| {
                        let name = INCLUDE.captures(line)?[1].to_ascii_uppercase();
                        names.get(&name).copied()
                    })
                    .collect()
            })
            .collect();
        let includes: HashSet<_> = edges.iter().flatten().copied().collect();
        let mut visited = HashSet::new();
        for root in (0..files.len())
            .filter(|i| !includes.contains(i))
            .chain(0..files.len())
        {
            if visited.contains(&root) {
                continue;
            }
            let mut stack = vec![root];
            while let Some(i) = stack.pop() {
                if visited.insert(i) {
                    stack.extend(&edges[i]);
                }
            }
            let global = index.scopes.len();
            index.scopes.push(Scope::default());
            let mut module = Module {
                index: &mut index,
                files,
                names: &names,
                global,
                scope: global,
                blocks: Vec::new(),
                parents: HashSet::new(),
                public: HashSet::new(),
                pending: Vec::new(),
                values: defines
                    .iter()
                    .map(|define| {
                        let (name, value) = define.split_once('=').unwrap_or((define, "1"));
                        (name.to_ascii_uppercase(), value.parse().ok())
                    })
                    .collect(),
            };
            module.expand(root);
            module.resolve();
        }
        index
    }

    pub fn contains(&self, file: usize, line: Option<usize>) -> bool {
        match line {
            Some(n) => {
                self.contexts.contains_key(&(file, n)) || self.bindings.contains_key(&(file, n))
            }
            None => self
                .contexts
                .range((file, 0)..=(file, usize::MAX))
                .next()
                .is_some(),
        }
    }

    pub fn lookup(&self, file: usize, line: usize, col: usize) -> Option<(Site, usize)> {
        self.bindings
            .get(&(file, line))?
            .iter()
            .find(|(s, _)| (s.col..s.col + s.len).contains(&col))
            .copied()
    }

    pub fn visible(&self, file: usize, line: usize) -> BTreeMap<&str, usize> {
        let mut result = BTreeMap::new();
        let mut scope = self
            .contexts
            .range((file, 0)..=(file, line))
            .next_back()
            .map(|(_, s)| *s);
        while let Some(id) = scope {
            for (key, symbol) in &self.scopes[id].names {
                result.entry(key.as_str()).or_insert(*symbol);
            }
            scope = self.scopes[id].parent;
        }
        result
    }

    fn find(&self, mut scope: usize, key: &str) -> Option<usize> {
        loop {
            if let Some(id) = self.scopes[scope].names.get(key) {
                return Some(*id);
            }
            scope = self.scopes[scope].parent?;
        }
    }

    fn warn(&mut self, site: Site, message: &str) {
        self.diagnostics
            .entry(site.file)
            .or_default()
            .push(json!({"range":site.range(),"severity":2,"source":env!("CARGO_PKG_NAME"),"message":message}));
    }

    fn bind(&mut self, site: Site, id: usize) {
        let line = self.bindings.entry((site.file, site.line)).or_default();
        if !line.contains(&(site, id)) {
            line.push((site, id));
        }
        if self.symbols[id].site != site {
            self.symbols[id].uses.insert(site);
        }
    }

    fn link(&mut self, id: usize) {
        let symbol = &mut self.symbols[id];
        if !symbol.linked {
            symbol.linked = true;
            self.links.entry(symbol.name.clone()).or_default().push(id);
        }
    }

    fn symbol(&mut self, token: &Token, kind: &'static str, owner: Option<usize>) -> usize {
        if let Some(id) = self.definitions.get(&token.site) {
            return *id;
        }
        let id = self.symbols.len();
        self.symbols.push(Symbol {
            site: token.site,
            name: token.text.to_owned(),
            kind,
            owner,
            value: None,
            uses: BTreeSet::new(),
            linked: false,
        });
        self.definitions.insert(token.site, id);
        self.bind(token.site, id);
        id
    }
}

struct Token<'a> {
    site: Site,
    text: &'a str,
    key: String,
}
impl<'a> Token<'a> {
    fn new(file: usize, line: usize, source: &str, m: regex::Match<'a>) -> Self {
        let text = m.as_str();
        let col = if source.is_ascii() {
            m.start()
        } else {
            source[..m.start()].encode_utf16().count()
        };
        Self {
            site: Site {
                file,
                line,
                col,
                len: text.encode_utf16().count(),
            },
            text,
            key: text.to_ascii_uppercase(),
        }
    }
}

pub fn identifier(text: &str) -> bool {
    !text.is_empty()
        && !text.as_bytes()[0].is_ascii_digit()
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_@?$".contains(&c))
}

type Constants = HashMap<String, Option<i64>>;

// Fold integer EQU/IF expressions without evaluating arbitrary assembler text.
fn evaluate(tokens: &[Token], values: &Constants) -> Option<i64> {
    fn expr(tokens: &[Token], pos: &mut usize, values: &Constants, min: u8) -> Option<i64> {
        let first = tokens.get(*pos)?.key.as_str();
        *pos += 1;
        let mut n = match first {
            "(" => {
                let v = expr(tokens, pos, values, 1)?;
                if tokens.get(*pos)?.key != ")" {
                    return None;
                }
                *pos += 1;
                v
            }
            "-" => expr(tokens, pos, values, 6)?.checked_neg()?,
            "+" => expr(tokens, pos, values, 6)?,
            "NOT" => !expr(tokens, pos, values, 6)?,
            s if s.as_bytes()[0].is_ascii_digit() => {
                let radix = match s.as_bytes().last()? {
                    b'H' => 16,
                    b'B' => 2,
                    b'O' | b'Q' => 8,
                    b'D' => 10,
                    _ => 0,
                };
                if radix == 0 {
                    s.parse().ok()?
                } else {
                    i64::from_str_radix(&s[..s.len() - 1], radix).ok()?
                }
            }
            name => (*values.get(name)?)?,
        };
        while let Some(t) = tokens.get(*pos) {
            let op = t.key.as_str();
            let prec = match op {
                "EQ" | "NE" | "LT" | "GT" | "LE" | "GE" => 1,
                "OR" | "XOR" => 2,
                "AND" => 3,
                "+" | "-" => 4,
                "*" | "/" | "MOD" | "SHL" | "SHR" => 5,
                _ => break,
            };
            if prec < min {
                break;
            }
            *pos += 1;
            let rhs = expr(tokens, pos, values, prec + 1)?;
            n = match op {
                "+" => n.checked_add(rhs)?,
                "-" => n.checked_sub(rhs)?,
                "*" => n.checked_mul(rhs)?,
                "/" => n.checked_div(rhs)?,
                "MOD" => n.checked_rem(rhs)?,
                "SHL" => n.checked_shl(rhs.try_into().ok()?)?,
                "SHR" => n.checked_shr(rhs.try_into().ok()?)?,
                "OR" => n | rhs,
                "AND" => n & rhs,
                "XOR" => n ^ rhs,
                "EQ" => i64::from(n == rhs),
                "NE" => i64::from(n != rhs),
                "GT" => i64::from(n > rhs),
                "LT" => i64::from(n < rhs),
                "GE" => i64::from(n >= rhs),
                "LE" => i64::from(n <= rhs),
                _ => return None,
            };
        }
        Some(n)
    }
    if tokens.len() > 256 {
        return None;
    }
    let mut pos = 0;
    let n = expr(tokens, &mut pos, values, 1)?;
    (pos == tokens.len()).then_some(n)
}

struct Module<'a> {
    index: &'a mut Index,
    files: &'a [Source],
    names: &'a HashMap<String, usize>,
    global: usize,
    scope: usize,
    blocks: Vec<usize>,
    parents: HashSet<usize>,
    public: HashSet<String>,
    pending: Vec<(Site, usize, String)>,
    values: Constants,
}

impl Module<'_> {
    fn resolve(self) {
        for name in self.public {
            if let Some(id) = self.index.find(self.global, &name) {
                self.index.link(id);
            }
        }
        for (site, scope, key) in self.pending {
            if let Some(id) = self.index.find(scope, &key) {
                self.index.bind(site, id);
            } else if key.starts_with("@@") && key.len() > 2 {
                self.index.warn(site, "Unresolved procedure-local label");
            }
        }
    }

    fn references(&mut self, tokens: &[Token]) {
        for t in tokens.iter().filter(|t| identifier(t.text)) {
            if let Some(id) = self.index.find(self.scope, &t.key)
                && self.index.symbols[id].kind == "EQU"
            {
                self.index.bind(t.site, id);
            } else {
                self.pending.push((t.site, self.scope, t.key.clone()));
            }
        }
    }

    fn define(&mut self, t: &Token, kind: &'static str, scope: usize) -> usize {
        let owner = self.index.scopes[scope].owner;
        let id = self.index.symbol(t, kind, owner);
        if let Some(previous) = self.index.scopes[scope].names.insert(t.key.clone(), id)
            && previous != id
            && t.key.starts_with("@@")
        {
            self.index.warn(t.site, "Duplicate procedure-local label");
        }
        if scope == self.global {
            self.values.entry(t.key.clone()).or_insert(None);
        }
        if kind == "EXTRN" {
            self.index.link(id);
        }
        id
    }

    fn expand(&mut self, file: usize) {
        self.parents.insert(file);
        let mut conditions = Vec::new();
        let mut enabled = true;
        let source = &self.files[file];
        for (line, text) in source.lines.iter().enumerate() {
            let tokens: Vec<_> = TOKEN
                .find_iter(text)
                .take_while(|m| !m.as_str().starts_with(';'))
                .map(|m| Token::new(file, line, text, m))
                .collect();
            let Some(first) = tokens.first() else {
                continue;
            };
            match first.key.as_str() {
                op @ ("IF" | "IFE" | "IFDEF" | "IFNDEF" | "IFNB" | "IFB" | "IFIDN" | "IFDIF") => {
                    let mut test = None;
                    if enabled && tokens.len() > 1 {
                        self.references(&tokens[1..]);
                        test = match op {
                            "IFDEF" | "IFNDEF" => {
                                Some(self.values.contains_key(&tokens[1].key) == (op == "IFDEF"))
                            }
                            "IF" | "IFE" => evaluate(&tokens[1..], &self.values)
                                .map(|n| (n != 0) == (op == "IF")),
                            _ => None,
                        };
                    }
                    conditions.push((enabled, test, first.site));
                    enabled &= test != Some(false);
                }
                "ELSE" => {
                    if let Some((parent, test, _)) = conditions.last() {
                        enabled = *parent && *test != Some(true)
                    } else {
                        self.index.warn(first.site, "Unexpected ELSE")
                    }
                }
                "ENDIF" => {
                    if let Some((parent, _, _)) = conditions.pop() {
                        enabled = parent
                    } else {
                        self.index.warn(first.site, "Unexpected ENDIF")
                    }
                }
                _ if !enabled => continue,
                "INCLUDE" => {
                    self.index.contexts.insert((file, line), self.scope);
                    let Some(m) = INCLUDE.captures(text).and_then(|c| c.get(1)) else {
                        continue;
                    };
                    let include = Token::new(file, line, text, m);
                    let Some(&target) = self.names.get(&include.key) else {
                        self.index.warn(include.site, "Include file not found");
                        continue;
                    };
                    if self.parents.contains(&target) {
                        self.index.warn(include.site, "Recursive INCLUDE");
                        continue;
                    }
                    let start = Token {
                        site: Site {
                            file: target,
                            line: 0,
                            col: 0,
                            len: 0,
                        },
                        text: include.text,
                        key: include.key,
                    };
                    let id = self.index.symbol(&start, "INCLUDE", None);
                    self.index.bind(include.site, id);
                    self.expand(target);
                }
                _ => {
                    self.statement(&tokens);
                    self.index.contexts.insert((file, line), self.scope);
                }
            }
        }
        for (_, _, site) in conditions {
            self.index.warn(site, "Missing ENDIF");
        }
        self.parents.remove(&file);
    }

    fn parameters(&mut self, tokens: &[Token], kind: &'static str) {
        for field in tokens.split(|t| t.key == ",") {
            if let Some(t) = field.first()
                && identifier(t.text)
                && !matches!(
                    t.key.as_str(),
                    "FAR" | "NEAR" | "DIST" | "C" | "PASCAL" | "USES"
                )
            {
                self.define(t, kind, self.scope);
            }
        }
    }

    fn statement(&mut self, tokens: &[Token]) {
        let first = &tokens[0];
        let op = first.key.as_str();
        let next = tokens.get(1).map_or("", |t| t.key.as_str());
        match (op, next) {
            ("ENDP", _) | (_, "ENDP") => {
                if next == "ENDP" {
                    self.references(&tokens[..1]);
                }
                self.scope = self.global;
            }
            ("REPT" | "IRP" | "IRPC", _) => {
                self.blocks.push(self.scope);
                self.references(&tokens[1..]);
            }
            ("ENDM", _) => {
                if let Some(scope) = self.blocks.pop() {
                    self.scope = scope;
                }
            }
            ("LOCAL" | "ARG", _) => self.parameters(&tokens[1..], "LOCAL"),
            ("PUBLIC" | "GLOBAL" | "EXTRN" | "EXTERN", _) => {
                for field in tokens[1..].split(|t| t.key == ",") {
                    let Some(t) = field.first() else { continue };
                    if matches!(op, "PUBLIC" | "GLOBAL") {
                        self.public.insert(t.key.clone());
                        self.pending.push((t.site, self.global, t.key.clone()));
                    } else {
                        self.define(t, "EXTRN", self.global);
                    }
                }
            }
            (_, "=" | "EQU") => {
                let value = evaluate(&tokens[2..], &self.values);
                self.references(&tokens[2..]);
                let id = self.define(first, "EQU", self.global);
                self.index.symbols[id].value = value;
                self.values.insert(first.key.clone(), value);
            }
            (_, ":") => {
                let local = first.key.starts_with("@@")
                    || self.index.scopes[self.scope].names.contains_key(op);
                self.define(first, "LABEL", if local { self.scope } else { self.global });
                self.references(&tokens[2..]);
            }
            (_, "DB" | "DW" | "DD" | "DQ" | "DT") => {
                self.define(first, "DATA", self.global);
                self.references(&tokens[2..]);
            }
            _ => {
                let directive = |word: &str| match word {
                    "PROC" => Some("PROC"),
                    "MACRO" => Some("MACRO"),
                    "LABEL" => Some("LABEL"),
                    "STRUC" => Some("STRUC"),
                    _ => None,
                };
                let Some(kind) = directive(op).or_else(|| directive(next)) else {
                    self.references(tokens);
                    return;
                };
                if tokens.len() < 2 {
                    return;
                }
                let name = &tokens[usize::from(op == kind)];
                let id = self.define(name, kind, self.global);
                if kind == "PROC" || kind == "MACRO" {
                    if kind == "MACRO" {
                        self.blocks.push(self.scope);
                    }
                    let parent = if kind == "PROC" {
                        self.global
                    } else {
                        self.scope
                    };
                    self.scope = self.index.scopes.len();
                    self.index.scopes.push(Scope {
                        parent: Some(parent),
                        owner: Some(id),
                        ..Scope::default()
                    });
                    self.parameters(&tokens[2..], "PARAM");
                }
            }
        }
    }
}
