use super::{Decl, Model, Token, Unit, compat, context, decl, inline, pp};
use crate::index::{Site, Source, identifier};
use serde_json::{Value, json};
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};

pub enum Query {
    Answer(Value),
    Instruction(String),
    Link(String, Option<Site>),
    Clang,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Binding {
    Declaration(usize),
    Label(Site),
    Macro(Site),
    Opcode,
    Register(usize),
    Unknown,
    Member,
}

struct Hit {
    site: Site,
    name: String,
    binding: Binding,
    assembly: bool,
}

struct Parsed {
    decls: Vec<Decl>,
    hits: Vec<Hit>,
    constants: HashMap<String, i64>,
    includes: Vec<(Site, usize)>,
    diagnostics: Vec<(Site, String)>,
    conditions: Vec<(Site, Site, bool)>,
}

fn contains(site: Site, line: usize, col: usize) -> bool {
    site.line == line && (site.col..site.col + site.len).contains(&col)
}

impl Parsed {
    fn parse(
        files: &[Source],
        root: usize,
        forced: Option<usize>,
        defines: &[String],
        model: Model,
    ) -> Self {
        let pass = |known: &HashMap<String, i64>| {
            let mut unit = pp::preprocess(files, root, forced, defines, model, known);
            let inline = inline::extract(&mut unit.tokens);
            let analysis = decl::analyze(&unit.tokens, model, &unit.constants);
            (unit, inline, analysis)
        };
        let mut parsed = pass(&HashMap::new());
        // BCC allows enum constants and sizeof in #if. The first declaration
        // pass supplies values that a conventional C preprocessor cannot see.
        if !parsed.2.constants.is_empty() {
            parsed = pass(&parsed.2.constants);
        }
        let (
            Unit {
                tokens,
                mut constants,
                macros,
                includes,
                diagnostics,
                conditions,
            },
            inline,
            analysis,
        ) = parsed;
        constants.extend(analysis.constants);
        let decls = analysis.decls;
        let mut by_name = HashMap::<&str, Vec<usize>>::new();
        for (i, d) in decls.iter().enumerate() {
            by_name.entry(&d.name).or_default().push(i);
        }
        let mut hits = Vec::new();
        let mut record = |token: Token, at: usize, assembly: bool, opcode: bool, member: bool| {
            let Token { site, text: name } = token;
            if site.file != root || !identifier(&name) {
                return;
            }
            let candidates = by_name
                .get(name.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let binding = if let Some(&label) = inline.labels.get(&site) {
                Binding::Label(label)
            } else if opcode {
                Binding::Opcode
            } else if let Some(n) = name
                .strip_prefix('_')
                .or_else(|| assembly.then_some(name.as_str()))
                .and_then(inline::register)
            {
                Binding::Register(n)
            } else if let Some(&id) = candidates.iter().find(|&&i| decls[i].site == site) {
                Binding::Declaration(id)
            } else if let Some(&target) = macros.get(&name) {
                Binding::Macro(target)
            } else if member {
                let mut fields = candidates.iter().filter(|&&id| decls[id].kind == 8);
                match (fields.next(), fields.next()) {
                    (Some(&id), None) => Binding::Declaration(id),
                    _ => Binding::Member,
                }
            } else if let Some(&id) = candidates
                .iter()
                .filter(|&&id| decls[id].kind != 8 && decls[id].scope.contains(&at))
                .max_by_key(|&&id| decls[id].scope.start)
            {
                Binding::Declaration(id)
            } else {
                Binding::Unknown
            };
            hits.push(Hit {
                site,
                name,
                binding,
                assembly,
            });
        };
        let mut member = false;
        for (i, t) in tokens.into_iter().enumerate() {
            let next = matches!(t.text.as_str(), "." | "->");
            record(t, i, false, false, member);
            member = next;
        }
        for op in inline.operands {
            record(op.token, op.at, true, op.opcode, false);
        }
        hits.sort_unstable_by_key(|h| h.site);
        Self {
            decls,
            hits,
            constants,
            includes,
            diagnostics,
            conditions,
        }
    }
    fn linked(&self, hit: &Hit) -> bool {
        match hit.binding {
            Binding::Unknown => true,
            Binding::Declaration(id) => self.decls[id].external,
            _ => false,
        }
    }
    fn target(&self, hit: &Hit) -> Option<Site> {
        match hit.binding {
            Binding::Label(s) | Binding::Macro(s) => Some(s),
            Binding::Declaration(id) => Some(self.decls[id].site),
            _ => None,
        }
    }
}

pub struct Project {
    pub files: Vec<Source>,
    roots: usize,
    units: Vec<OnceCell<Parsed>>,
    defines: Vec<String>,
    model: Model,
    options: Value,
    forced: HashMap<usize, usize>,
}

impl Project {
    pub fn new(defines: Vec<String>, model: Model, options: &Value) -> Self {
        Self {
            files: Vec::new(),
            roots: 0,
            units: Vec::new(),
            defines,
            model,
            options: options.clone(),
            forced: HashMap::new(),
        }
    }
    pub fn replace(&mut self, files: Vec<Source>, roots: usize) {
        self.files = files;
        self.forced = context::forced_includes(&self.files, &self.options);
        self.roots = roots;
        // A client can follow an include into an SDK header and query it
        // directly, but SDK declarations aren't workspace linkage candidates.
        self.units = (0..self.files.len()).map(|_| OnceCell::new()).collect();
    }
    pub fn invalidate(&mut self, id: usize) {
        for (root, unit) in self.units.iter_mut().enumerate() {
            if unit.get().is_some_and(|p| {
                self.forced.get(&root) == Some(&id)
                    || p.includes.iter().any(|(_, file)| *file == id)
            }) {
                unit.take();
            }
        }
        if let Some(unit) = self.units.get_mut(id) {
            unit.take();
        }
    }
    fn unit(&self, id: usize) -> &Parsed {
        self.units[id].get_or_init(|| {
            Parsed::parse(
                &self.files,
                id,
                self.forced.get(&id).copied(),
                &self.defines,
                self.model,
            )
        })
    }

    pub fn clang_view(&self, root: usize, file: usize) -> Option<String> {
        let parsed = self.unit(root);
        let source = &self.files[file];
        let view = compat::project(
            file,
            &self.files,
            &parsed.includes,
            &parsed.decls,
            &parsed.constants,
            &parsed.conditions,
        );
        if file == root
            && let Some(suffix) = self.options["clangdSuffixes"][&source.name].as_str()
        {
            let mut text = view.unwrap_or_else(|| source.lines.join("\n"));
            text.push_str(suffix);
            return Some(text);
        }
        view
    }

    pub fn clang_dependencies(&self, root: usize) -> BTreeSet<usize> {
        let parsed = self.unit(root);
        let mut dependencies = BTreeSet::new();
        for id in parsed
            .includes
            .iter()
            .map(|&(_, id)| id)
            .chain(self.forced.get(&root).copied())
        {
            if id == root || id >= self.roots {
                continue;
            }
            let file = &self.files[id];
            if file.name.to_ascii_uppercase().ends_with(".C")
                || parsed.conditions.iter().any(|c| c.0.file == id)
                || file.lines.iter().any(|s| s.contains("asm"))
            {
                dependencies.insert(id);
            }
        }
        dependencies
    }
    pub fn diagnostics(&self, id: usize) -> Vec<Value> {
        self.unit(id).diagnostics.iter().filter(|(s,_)|s.file==id).map(|(s,message)|json!({"range":s.range(),"message":message,"source":env!("CARGO_PKG_NAME"),"severity":1})).collect()
    }
    pub fn safe_rename(&self, name: &str, new: &str, hits: &[Value]) -> bool {
        // Do not silently leave a use in an inactive #if, a macro body, or a
        // declaration our parser could not classify. Refuse rather than guess.
        let reserved = matches!(
            new,
            "asm"
                | "near"
                | "far"
                | "huge"
                | "interrupt"
                | "pascal"
                | "cdecl"
                | "int"
                | "void"
                | "char"
                | "long"
                | "short"
                | "unsigned"
                | "signed"
                | "struct"
                | "union"
                | "enum"
                | "typedef"
                | "return"
                | "static"
                | "extern"
                | "auto"
                | "break"
                | "case"
                | "const"
                | "continue"
                | "default"
                | "do"
                | "double"
                | "else"
                | "float"
                | "for"
                | "goto"
                | "if"
                | "register"
                | "sizeof"
                | "switch"
                | "volatile"
                | "while"
        );
        if reserved || inline::register(new).is_some() {
            return false;
        }
        for (id, file) in self.files.iter().take(self.roots).enumerate() {
            if !file
                .lines
                .iter()
                .any(|line| line.contains(name) || line.contains(new))
            {
                continue;
            }
            for t in super::lex(id, &file.lines) {
                if t.text == new {
                    return false;
                }
                if t.text == name && !hits.contains(&t.site.location(&self.files)) {
                    return false;
                }
            }
        }
        true
    }
    pub fn locations(&self, name: &str, definitions: bool, include: bool) -> Vec<Value> {
        let mut result = BTreeSet::new();
        for id in 0..self.roots {
            if !self.files[id].lines.iter().any(|line| line.contains(name)) {
                continue;
            }
            let unit = self.unit(id);
            for hit in &unit.hits {
                if hit.name != name || !unit.linked(hit) {
                    continue;
                }
                let declaration = unit.target(hit) == Some(hit.site);
                if definitions {
                    if !declaration
                        || !matches!(hit.binding,Binding::Declaration(i) if unit.decls[i].definition)
                    {
                        continue;
                    }
                } else if declaration && !include {
                    continue;
                }
                result.insert(hit.site);
            }
        }
        result
            .into_iter()
            .map(|s| s.location(&self.files))
            .collect()
    }
    pub fn query(&self, id: usize, line: usize, col: usize, method: &str, include: bool) -> Query {
        let parsed = self.unit(id);
        if method == "textDocument/diagnostic" {
            return Query::Answer(json!({"kind":"full","items":self.diagnostics(id)}));
        }
        if method == "textDocument/definition"
            && let Some((_, file)) = parsed
                .includes
                .iter()
                .find(|(s, _)| s.file == id && contains(*s, line, col))
        {
            return Query::Answer(json!([Site {
                file: *file,
                line: 0,
                col: 0,
                len: 0
            }
            .location(&self.files)]));
        }
        let start = parsed.hits.partition_point(|hit| hit.site.line < line);
        let Some(hit) = parsed.hits[start..]
            .iter()
            .take_while(|h| h.site.line == line)
            .find(|h| contains(h.site, line, col))
        else {
            return Query::Clang;
        };
        if method == "textDocument/hover" {
            let mut detail = match hit.binding {
                Binding::Opcode => return Query::Instruction(hit.name.clone()),
                Binding::Register(bytes) => {
                    format!("`{}` · 16-bit x86 register · {} bits", hit.name, bytes * 8)
                }
                Binding::Declaration(i) => {
                    let d = &parsed.decls[i];
                    let mut text = format!("```c\n{}\n```", d.detail);
                    if let Some(size) = d.size {
                        text.push_str(&format!(
                            "\n\n{size} byte{}",
                            if size == 1 { "" } else { "s" }
                        ));
                    }
                    text
                }
                Binding::Label(_) => format!("`{}` · function-local label", hit.name),
                Binding::Macro(site) => format!(
                    "```c\n{}\n```",
                    self.files[site.file].lines[site.line].trim()
                ),
                _ => match hit.name.as_str() {
                    "int" | "short" | "unsigned" | "signed" => "16-bit integer · 2 bytes".into(),
                    "long" => "32-bit long · 4 bytes".into(),
                    "near" | "_near" | "__near" => "Near pointer · 2-byte offset".into(),
                    "far" | "_far" | "__far" => "Far pointer · 4-byte segment:offset".into(),
                    "huge" | "_huge" | "__huge" => {
                        "Huge pointer · normalized 4-byte segment:offset".into()
                    }
                    "_seg" | "__seg" => {
                        "Segment pointer · 2-byte segment, implicit zero offset".into()
                    }
                    "interrupt" | "_interrupt" | "__interrupt" => {
                        "Interrupt handler · far entry, IRET return".into()
                    }
                    "pascal" | "_pascal" | "__pascal" => {
                        "Pascal · arguments left to right, callee cleans the stack".into()
                    }
                    "cdecl" | "_cdecl" | "__cdecl" => {
                        "C · arguments right to left, caller cleans the stack".into()
                    }
                    _ => return Query::Clang,
                },
            };
            if let Some(value) = parsed.constants.get(&hit.name) {
                detail.push_str(&format!("\n\nValue: {value} ({value:#x})"));
            }
            detail.push_str(&format!("\n\nBorland C · {:?} model", self.model));
            return Query::Answer(
                json!({"contents":{"kind":"markdown","value":detail},"range":hit.site.range()}),
            );
        }
        if parsed.linked(hit) {
            let target = if hit.assembly {
                parsed.target(hit)
            } else {
                None
            };
            return Query::Link(hit.name.clone(), target);
        }
        let Some(target) = parsed.target(hit) else {
            return Query::Clang;
        };
        if matches!(
            method,
            "textDocument/definition" | "textDocument/declaration"
        ) {
            return Query::Answer(json!([target.location(&self.files)]));
        }
        if method == "textDocument/references"
            && (hit.assembly
                || parsed
                    .hits
                    .iter()
                    .any(|h| h.binding == hit.binding && h.assembly))
        {
            let mut found = BTreeSet::new();
            if include {
                found.insert(target);
            }
            for h in &parsed.hits {
                if h.binding == hit.binding && h.site != target {
                    found.insert(h.site);
                }
            }
            return Query::Answer(Value::Array(
                found.into_iter().map(|s| s.location(&self.files)).collect(),
            ));
        }
        Query::Clang
    }
}
