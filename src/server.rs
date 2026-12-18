use crate::borland::Query;
use crate::index::{Index, Site, Source, Symbol, identifier};
use crate::transport::{Peer, Transport};
use crate::workspace::{Workspace, is_asm, is_c, path, position};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

// Client request IDs are unique until a response. Backend-initiated requests use
// independent namespaces and must be mapped back to the originating server.
enum Pending {
    Init,
    Ignore,
    Symbols(Vec<Value>),
    External(String),
    Complete(Vec<Value>),
}

pub struct Server {
    pub io: Transport,
    pub stopping: bool,
    workspace: Option<Workspace>,
    pending: HashMap<(Peer, Value), Pending>,
    requests: HashMap<Value, (Peer, Value)>,
    sequence: u64,
    caps: HashMap<Peer, Value>,
    // Projected includes not opened by the client, keyed by their disk path.
    shadows: HashMap<std::path::PathBuf, String>,
}

fn reply(io: &mut Transport, id: &Value, result: Value) -> Result<()> {
    io.send(
        Peer::Client,
        &json!({"jsonrpc":"2.0","id":id,"result":result}),
    )
}

impl Server {
    pub fn new(io: Transport) -> Self {
        Self {
            io,
            stopping: false,
            workspace: None,
            pending: HashMap::new(),
            requests: HashMap::new(),
            sequence: 0,
            caps: HashMap::new(),
            shadows: HashMap::new(),
        }
    }
    pub fn broadcast(&mut self, msg: &Value) -> Result<()> {
        self.io.send(Peer::Clang, msg)?;
        self.io.send(Peer::Asm, msg)
    }
    fn forward(&mut self, peer: Peer, msg: &Value, action: Pending) -> Result<()> {
        self.pending.insert((peer, msg["id"].clone()), action);
        self.io.send(peer, msg)
    }
    pub fn dispatch(&mut self, peer: Peer, msg: Value) -> Result<()> {
        if peer != Peer::Client {
            return self.backend(peer, msg);
        }
        let id = msg.get("id").cloned();
        if let Err(err) = self.client(msg) {
            if let Some(id) = id {
                self.io.send(Peer::Client,&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":err.to_string()}}))?;
            } else {
                eprintln!("{}: {err:#}", env!("CARGO_PKG_NAME"));
            }
        }
        Ok(())
    }
    fn backend(&mut self, peer: Peer, mut msg: Value) -> Result<()> {
        if let Some(method) = msg["method"].as_str() {
            if peer == Peer::Asm && method == "textDocument/publishDiagnostics" {
                return Ok(());
            }
            if method == "textDocument/publishDiagnostics"
                && let Some(file) = msg["params"]["uri"].as_str().and_then(path)
                && self.shadows.contains_key(&file)
            {
                return Ok(());
            }
            if method == "textDocument/publishDiagnostics"
                && let Some(ws) = self.workspace.as_ref()
                && let Some(file) = msg["params"]["uri"].as_str().and_then(path)
                && is_c(&file)
                && ws.is_open(&file)
                && let Ok(root) = ws.c_id(&file)
                && let Some(items) = msg["params"]["diagnostics"].as_array_mut()
            {
                for native in ws.c.diagnostics(root) {
                    if !items.iter().any(|item| {
                        item["range"]["start"]["line"] == native["range"]["start"]["line"]
                            && matches!(
                                item["code"].as_str(),
                                Some("pp_hash_error" | "pp_file_not_found")
                            )
                    }) {
                        items.push(native);
                    }
                }
            }
            if msg.get("id").is_some() {
                self.sequence += 1;
                let key = json!(format!("tasm:{}", self.sequence));
                self.requests.insert(key.clone(), (peer, msg["id"].take()));
                msg["id"] = key;
            }
            return self.io.send(Peer::Client, &msg);
        }
        let action = self.pending.remove(&(peer, msg["id"].clone()));
        if matches!(action, Some(Pending::Ignore)) {
            return Ok(());
        }
        if peer == Peer::Asm && msg["error"]["code"] == -32803 {
            // asm-lsp uses RequestFailed for empty lookups, including completion.
            msg = json!({"jsonrpc":"2.0","id":msg["id"],"result":null});
        }
        if msg.get("error").is_some() {
            return self.io.send(Peer::Client, &msg);
        }
        match action {
            Some(Pending::Init) => {
                self.caps.insert(peer, msg["result"]["capabilities"].take());
                if self.caps.len() < 2 {
                    return Ok(());
                }
                let mut caps = self.caps.remove(&Peer::Clang).unwrap();
                caps["positionEncoding"] = json!("utf-16");
                caps["textDocumentSync"] = json!({"openClose":true,"change":2,"save":true});
                caps["implementationProvider"] = json!(true);
                caps["documentHighlightProvider"] = json!(true);
                caps["renameProvider"] = json!({"prepareProvider":true});
                if let Some(chars) = caps["completionProvider"]["triggerCharacters"].as_array_mut()
                {
                    for c in ["@", "%", ".", "$"] {
                        if !chars.iter().any(|s| s == c) {
                            chars.push(json!(c));
                        }
                    }
                }
                msg["result"] = json!({"capabilities":caps,"serverInfo":{"name":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION")}});
            }
            Some(Pending::External(name)) => {
                let mut locations = Vec::new();
                if let Some(items) = msg["result"].as_array_mut() {
                    for item in items {
                        if item["name"] == name
                            && item["containerName"].as_str().is_none_or(str::is_empty)
                        {
                            locations.push(item["location"].take());
                        }
                    }
                }
                msg["result"] = Value::Array(locations);
            }
            Some(Pending::Symbols(mut items)) => {
                if let Some(other) = msg["result"].as_array_mut() {
                    items.append(other);
                }
                msg["result"] = Value::Array(items);
            }
            Some(Pending::Complete(mut items)) => {
                let result = &mut msg["result"];
                let incomplete = result["isIncomplete"].as_bool().unwrap_or(false);
                let extra = if result.is_array() {
                    result.as_array_mut()
                } else {
                    result.get_mut("items").and_then(Value::as_array_mut)
                };
                if let Some(extra) = extra {
                    items.append(extra);
                }
                *result = json!({"isIncomplete":incomplete,"items":items});
            }
            _ => {}
        }
        self.io.send(Peer::Client, &msg)
    }

    fn client(&mut self, mut msg: Value) -> Result<()> {
        let Some(method) = msg["method"].as_str() else {
            let (peer, id) = self
                .requests
                .remove(&msg["id"])
                .context("unknown backend request")?;
            msg["id"] = id;
            return self.io.send(peer, &msg);
        };
        match method {
            "initialize" => {
                let params = &mut msg["params"];
                let root = params["rootUri"]
                    .as_str()
                    .and_then(path)
                    .unwrap_or(std::env::current_dir()?);
                let ws = Workspace::new(root, &params["initializationOptions"])?;
                params["capabilities"]["general"]["positionEncodings"] = json!(["utf-16"]);
                params["capabilities"]["offsetEncoding"] = json!(["utf-16"]);
                params["initializationOptions"] = json!({});
                self.forward(Peer::Asm, &msg, Pending::Init)?;
                msg["params"]["initializationOptions"] =
                    json!({"compilationDatabasePath":ws.source,"fallbackFlags":ws.clang_flags()});
                self.workspace = Some(ws);
                return self.forward(Peer::Clang, &msg, Pending::Init);
            }
            "shutdown" => {
                self.stopping = true;
                self.forward(Peer::Asm, &msg, Pending::Ignore)?;
                return self.io.send(Peer::Clang, &msg);
            }
            "initialized" | "$/cancelRequest" => return self.broadcast(&msg),
            _ => {}
        }
        let ws = self.workspace.as_mut().context("server not initialized")?;
        let params = &msg["params"];
        if method == "workspace/symbol" {
            ws.refresh()?;
            let query = params["query"].as_str().unwrap_or("").to_ascii_lowercase();
            let items = symbols(ws.active(), &ws.files, |s| {
                s.name.to_ascii_lowercase().contains(&query)
            });
            return self.forward(Peer::Clang, &msg, Pending::Symbols(items));
        }
        let Some(uri) = params["textDocument"]["uri"].as_str() else {
            return self.io.send(Peer::Clang, &msg);
        };
        let Some(file) = path(uri).filter(|p| {
            p.parent() == Some(ws.source.as_path())
                || (is_c(p) && ws.include_paths.iter().any(|dir| p.starts_with(dir)))
        }) else {
            return self.io.send(Peer::Clang, &msg);
        };
        let assembly = is_asm(&file);
        if matches!(
            method,
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose"
        ) {
            ws.sync(&file, method, params)?;
            if assembly {
                return sync_asm(&mut self.io, ws, &file, method, &msg);
            }
            if is_c(&file) {
                ws.refresh_c()?;
                if let Ok(root) = ws.c_id(&file) {
                    return sync_c(&mut self.io, &mut self.shadows, ws, root, msg);
                }
            }
            return self.io.send(Peer::Clang, &msg);
        }
        let (line, col) = position(&params["position"]);
        let include = params["context"]["includeDeclaration"] == true;
        if !assembly {
            if !is_c(&file)
                || !matches!(
                    method,
                    "textDocument/hover"
                        | "textDocument/definition"
                        | "textDocument/implementation"
                        | "textDocument/declaration"
                        | "textDocument/references"
                        | "textDocument/rename"
                        | "textDocument/prepareRename"
                        | "textDocument/diagnostic"
                )
            {
                return self.io.send(Peer::Clang, &msg);
            }
            ws.refresh_c()?;
            let Ok(root) = ws.c_id(&file) else {
                return self.io.send(Peer::Clang, &msg);
            };
            let id = &msg["id"];
            match ws.c.query(root, line, col, method, include) {
                Query::Answer(value) => return reply(&mut self.io, id, value),
                Query::Instruction(opcode) => return inline_help(&mut self.io, uri, id, &opcode),
                Query::Clang => {}
                Query::Link(name, inline_target) => {
                    ws.refresh()?;
                    let index = ws.active();
                    if let Some(group) = index.links.get(&name) {
                        match method {
                            "textDocument/rename" | "textDocument/prepareRename" => {
                                return reply(
                                    &mut self.io,
                                    id,
                                    linked_rename(
                                        ws,
                                        &name,
                                        uri,
                                        line,
                                        col,
                                        params["newName"].as_str(),
                                    )?,
                                );
                            }
                            "textDocument/references" => {
                                let mut result = locations(sites(index, group, include), &ws.files);
                                result.extend(ws.c.locations(&name, false, include));
                                return reply(&mut self.io, id, Value::Array(result));
                            }
                            "textDocument/definition" | "textDocument/implementation" => {
                                let mut defs = definitions(index, group, &ws.files);
                                if defs.is_empty() {
                                    defs = ws.c.locations(&name, true, true);
                                }
                                if !defs.is_empty() {
                                    return reply(&mut self.io, id, Value::Array(defs));
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(target) = inline_target {
                        match method {
                            "textDocument/definition" | "textDocument/declaration" => {
                                return reply(
                                    &mut self.io,
                                    id,
                                    json!([target.location(&ws.c.files)]),
                                );
                            }
                            "textDocument/references" => {
                                return reply(
                                    &mut self.io,
                                    id,
                                    Value::Array(ws.c.locations(&name, false, include)),
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
            return self.io.send(Peer::Clang, &msg);
        }
        if msg.get("id").is_none() {
            return self.io.send(Peer::Asm, &msg);
        }
        ws.refresh()?;
        let (file, index) = ws.assembly(uri, params.get("position").map(|_| line))?;
        let id = &msg["id"];
        match method {
            "textDocument/documentSymbol" => {
                return reply(
                    &mut self.io,
                    id,
                    Value::Array(symbols(index, &ws.files, |s| s.site.file == file)),
                );
            }
            "textDocument/diagnostic" => {
                return reply(
                    &mut self.io,
                    id,
                    json!({"kind":"full","items":diagnostics(index,file)}),
                );
            }
            "textDocument/completion" => {
                let items=index.visible(file,line).values().map(|&i|{
                    let s=&index.symbols[i];
                    json!({"label":s.name,"detail":s.kind,"kind":match s.kind {"PROC"|"MACRO"=>3,"EQU"=>21,_=>6}})
                }).collect();
                return self.forward(Peer::Asm, &msg, Pending::Complete(items));
            }
            "textDocument/signatureHelp" => return self.io.send(Peer::Asm, &msg),
            _ => {}
        }
        let Some((site, sid)) = index.lookup(file, line, col) else {
            if method == "textDocument/hover" {
                return self.io.send(Peer::Asm, &msg);
            }
            return reply(&mut self.io, id, Value::Null);
        };
        let symbol = &index.symbols[sid];
        let group = index
            .links
            .get(&symbol.name)
            .filter(|_| symbol.linked)
            .map_or(std::slice::from_ref(&sid), Vec::as_slice);
        let result = match method {
            "textDocument/hover" => hover(index, symbol, &ws.files),
            "textDocument/prepareRename" | "textDocument/rename" => {
                if symbol.linked {
                    let name = symbol.name.clone();
                    ws.refresh_c()?;
                    return reply(
                        &mut self.io,
                        id,
                        linked_rename(ws, &name, uri, line, col, params["newName"].as_str())?,
                    );
                }
                rename(ws, symbol, site, params["newName"].as_str())?
            }
            "textDocument/definition" | "textDocument/implementation" => {
                let defs = definitions(index, group, &ws.files);
                if defs.is_empty() {
                    let name = symbol.name.clone();
                    ws.refresh_c()?;
                    let native = ws.c.locations(&name, true, true);
                    if !native.is_empty() {
                        return reply(&mut self.io, id, Value::Array(native));
                    }
                    let query = json!({"jsonrpc":"2.0","id":id,"method":"workspace/symbol","params":{"query":name}});
                    return self.forward(Peer::Clang, &query, Pending::External(name));
                }
                Value::Array(defs)
            }
            "textDocument/declaration" => json!([symbol.site.location(&ws.files)]),
            "textDocument/references" => {
                let mut hits = locations(sites(index, group, include), &ws.files);
                if symbol.linked {
                    let name = symbol.name.clone();
                    ws.refresh_c()?;
                    hits.extend(ws.c.locations(&name, false, include));
                }
                Value::Array(hits)
            }
            "textDocument/documentHighlight" => Value::Array(
                sites(index, group, true)
                    .into_iter()
                    .filter(|s| s.file == file)
                    .map(|s| json!({"range":s.range()}))
                    .collect(),
            ),
            _ => Value::Null,
        };
        reply(&mut self.io, id, result)
    }
}

// clangd reads includes from disk unless --use-dirty-headers is enabled.
// Open translated includes first so the initial preamble sees the DOS view.
fn sync_c(
    io: &mut Transport,
    shadows: &mut HashMap<std::path::PathBuf, String>,
    ws: &Workspace,
    root: usize,
    mut msg: Value,
) -> Result<()> {
    let file = &ws.c.files[root];
    let disk = path(&file.uri).context("invalid source URI")?;
    if msg["method"] == "textDocument/didClose" {
        io.send(Peer::Clang, &msg)?;
        if let Some((owner, _)) = ws.c.files.iter().enumerate().find(|&(id, src)| {
            id != root
                && path(&src.uri).is_some_and(|p| ws.is_open(&p))
                && ws.c.clang_dependencies(id).contains(&root)
        }) {
            shadow(io, shadows, ws, owner, root)?;
        }
        return Ok(());
    }
    for dep in ws.c.clang_dependencies(root) {
        shadow(io, shadows, ws, root, dep)?;
    }
    let opening = msg["method"] == "textDocument/didOpen";
    let params = &mut msg["params"];
    let view = ws.c.clang_view(root, root);
    if opening {
        if shadows.remove(&disk).is_some() {
            close_shadow(io, &file.uri)?;
        }
        params["textDocument"]["languageId"] = json!("c");
        if let Some(text) = view {
            params["textDocument"]["text"] = Value::String(text);
        }
    } else {
        // A single edit can change the projected branch or asm span elsewhere.
        let text = view.unwrap_or_else(|| ws.buffer(&disk).to_owned());
        params["contentChanges"] = json!([{"text":text}]);
    }
    io.send(Peer::Clang, &msg)
}

fn close_shadow(io: &mut Transport, uri: &str) -> Result<()> {
    io.send(Peer::Clang,&json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}}))
}

fn shadow(
    io: &mut Transport,
    shadows: &mut HashMap<std::path::PathBuf, String>,
    ws: &Workspace,
    root: usize,
    id: usize,
) -> Result<()> {
    let uri = &ws.c.files[id].uri;
    let disk = path(uri).context("invalid include URI")?;
    if ws.is_open(&disk) {
        return Ok(());
    }
    let view = ws.c.clang_view(root, id);
    if shadows.get(&disk) == view.as_ref() {
        return Ok(());
    }
    if shadows.remove(&disk).is_some() {
        close_shadow(io, uri)?;
    }
    if let Some(text) = view {
        io.send(
            Peer::Clang,
            &json!({"jsonrpc":"2.0","method":"textDocument/didOpen",
            "params":{"textDocument":{"uri":uri,"version":0,"languageId":"c","text":text}}}),
        )?;
        shadows.insert(disk, text);
    }
    Ok(())
}

// Keep the C buffer exclusively in clangd. A short-lived assembly document
// supplies the backend's actual x86 instruction documentation.
fn inline_help(io: &mut Transport, uri: &str, id: &Value, opcode: &str) -> Result<()> {
    let scratch = format!("{uri}.inline.asm");
    io.send(
        Peer::Asm,
        &json!({"jsonrpc":"2.0","method":"textDocument/didOpen",
        "params":{"textDocument":{"uri":scratch,"version":1,"languageId":"asm","text":opcode}}}),
    )?;
    io.send(
        Peer::Asm,
        &json!({"jsonrpc":"2.0","id":id,"method":"textDocument/hover",
        "params":{"textDocument":{"uri":scratch},"position":{"line":0,"character":0}}}),
    )?;
    io.send(
        Peer::Asm,
        &json!({"jsonrpc":"2.0","method":"textDocument/didClose",
        "params":{"textDocument":{"uri":scratch}}}),
    )
}

fn linked_rename(
    ws: &Workspace,
    name: &str,
    uri: &str,
    line: usize,
    col: usize,
    new: Option<&str>,
) -> Result<Value> {
    let mut hits = ws.c.locations(name, false, true);
    let mut asm = BTreeSet::new();
    for index in ws.indexes() {
        if let Some(group) = index.links.get(name) {
            asm.extend(sites(index, group, true));
        }
    }
    hits.extend(locations(asm, &ws.files));
    if let Some(new) = new {
        ensure!(
            identifier(new) && !new.contains(['@', '$', '?']),
            "Invalid shared C identifier"
        );
        ensure!(
            !ws.indexes().any(|index| index
                .symbols
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(new) && s.name != name)),
            "TASM identifier already exists"
        );
        ensure!(
            ws.c.safe_rename(name, new, &hits),
            "C name collision or unverified conditional references"
        );
        let mut edits = BTreeMap::<String, Vec<Value>>::new();
        for hit in hits {
            edits
                .entry(
                    hit["uri"]
                        .as_str()
                        .context("missing source URI")?
                        .to_string(),
                )
                .or_default()
                .push(json!({"range":hit["range"],"newText":new}));
        }
        return Ok(json!({"changes":edits}));
    }
    hits.into_iter()
        .find(|hit| {
            let (row, start) = position(&hit["range"]["start"]);
            hit["uri"] == uri && row == line && (start..start + name.len()).contains(&col)
        })
        .map(|mut hit| hit["range"].take())
        .context("Unresolved linkage symbol")
}

fn diagnostics(index: &Index, file: usize) -> &[Value] {
    index.diagnostics.get(&file).map_or(&[], Vec::as_slice)
}

fn sync_asm(
    io: &mut Transport,
    ws: &mut Workspace,
    file: &Path,
    method: &str,
    msg: &Value,
) -> Result<()> {
    let doc = &msg["params"]["textDocument"];
    let uri = doc["uri"].as_str().context("missing uri")?;
    let mut report = json!({"uri":uri,"diagnostics":[]});
    if method != "textDocument/didOpen" {
        // asm-lsp 0.10 aborts on range-less changes. Reopen its tree with the
        // normalized snapshot, never pass it the client's raw edit sequence.
        io.send(Peer::Asm,&json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}}))?;
    }
    if method != "textDocument/didClose" {
        io.send(Peer::Asm,&json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"version":doc["version"],"languageId":"asm","text":ws.buffer(file)}}}))?;
        ws.refresh()?;
        let (file, index) = ws.assembly(uri, None)?;
        report["diagnostics"] = json!(diagnostics(index, file));
        report["version"] = doc["version"].clone();
    }
    io.send(
        Peer::Client,
        &json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":report}),
    )
}

fn symbols(index: &Index, files: &[Source], filter: impl Fn(&Symbol) -> bool) -> Vec<Value> {
    index.symbols.iter().filter(|s|s.kind!="INCLUDE" && filter(s)).map(|s|{
        let kind=match s.kind {"PROC"|"MACRO"=>12,"STRUC"=>23,"LABEL"=>20,"EQU"=>14,_=>13};
        json!({"name":s.name,"kind":kind,"location":s.site.location(files),"containerName":s.owner.map_or("",|i|index.symbols[i].name.as_str())})
    }).collect()
}

fn sites(index: &Index, group: &[usize], include: bool) -> BTreeSet<Site> {
    let mut sites = BTreeSet::new();
    for &i in group {
        let s = &index.symbols[i];
        sites.extend(&s.uses);
        if include {
            sites.insert(s.site);
        }
    }
    sites
}
fn locations(sites: BTreeSet<Site>, files: &[Source]) -> Vec<Value> {
    sites.into_iter().map(|s| s.location(files)).collect()
}
fn definitions(index: &Index, group: &[usize], files: &[Source]) -> Vec<Value> {
    group
        .iter()
        .map(|&i| &index.symbols[i])
        .filter(|s| s.kind != "EXTRN")
        .map(|s| s.site.location(files))
        .collect()
}
fn hover(index: &Index, s: &Symbol, files: &[Source]) -> Value {
    let file = &files[s.site.file];
    if s.kind == "INCLUDE" {
        return json!({"contents":file.name});
    }
    let mut detail = format!(
        "```asm\n{}\n```\n\n{}:{}",
        file.lines[s.site.line].trim(),
        file.name,
        s.site.line + 1
    );
    if let Some(id) = s.owner {
        detail.push_str(&format!(" · {}", index.symbols[id].name));
    }
    if let Some(value) = s.value {
        detail.push_str(&format!(" · {value} ({value:#x})"));
    }
    json!({"contents":{"kind":"markdown","value":detail}})
}

fn rename(ws: &Workspace, symbol: &Symbol, cursor: Site, new: Option<&str>) -> Result<Value> {
    ensure!(
        symbol.owner.is_some() && matches!(symbol.kind, "LABEL" | "PARAM" | "LOCAL"),
        "Only scoped TASM labels and parameters can be renamed"
    );
    let Some(new) = new else {
        return Ok(cursor.range());
    };
    ensure!(
        identifier(new) && new != "@@" && new.starts_with("@@") == symbol.name.starts_with("@@"),
        "Invalid identifier or change of scope"
    );
    let mut edits = BTreeMap::<&str, Vec<Value>>::new();
    let mut affected = BTreeSet::from([symbol.site]);
    // Shared jumps may refer to different labels on opposite sides of an IF.
    for index in ws.indexes() {
        let site = symbol.site;
        if let Some((_, id)) = index.lookup(site.file, site.line, site.col) {
            affected.extend(&index.symbols[id].uses);
        }
    }
    let key = new.to_ascii_uppercase();
    for site in affected {
        for index in ws.indexes() {
            if let Some((_, id)) = index.lookup(site.file, site.line, site.col) {
                ensure!(
                    index.symbols[id].site == symbol.site,
                    "Different binding in another target"
                );
                ensure!(
                    index
                        .visible(site.file, site.line)
                        .get(key.as_str())
                        .is_none_or(|&other| other == id),
                    "Identifier already in scope"
                );
            }
        }
        edits
            .entry(&ws.files[site.file].uri)
            .or_default()
            .push(json!({"range":site.range(),"newText":new}));
    }
    Ok(json!({"changes":edits}))
}
