use crate::index::{Index, Site, Source, Symbol, identifier};
use crate::transport::{Peer, Transport};
use crate::workspace::{Workspace, is_asm, is_c, path, position};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

// Client request IDs are unique until a response. Backend-initiated requests use
// independent namespaces and must be mapped back to the originating server.
enum Pending {
    Init,
    Ignore,
    Symbols(Vec<Value>),
    References(Vec<Value>, String, bool),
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
                eprintln!("tasm-lsp: {err:#}");
            }
        }
        Ok(())
    }
    fn backend(&mut self, peer: Peer, mut msg: Value) -> Result<()> {
        if let Some(method) = msg["method"].as_str() {
            if peer == Peer::Asm && method == "textDocument/publishDiagnostics" {
                return Ok(());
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
                msg["result"] = json!({"capabilities":caps,"serverInfo":{"name":"tasm-lsp","version":env!("CARGO_PKG_VERSION")}});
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
            Some(Pending::References(mut items, name, include)) => {
                if let Some(other) = msg["result"].as_array_mut()
                    && !other.is_empty()
                {
                    items.append(other);
                } else if include && let Some(ws) = &mut self.workspace {
                    items.extend(ws.c_uses(&name)?);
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
                    json!({"compilationDatabasePath":ws.source});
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
        let Some(file) = path(uri).filter(|p| p.parent() == Some(ws.source.as_path())) else {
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
            if method == "textDocument/didOpen" && is_c(&file) {
                msg["params"]["textDocument"]["languageId"] = json!("c");
            }
            return self.io.send(Peer::Clang, &msg);
        }
        let (line, col) = position(&params["position"]);
        let include = params["context"]["includeDeclaration"] == true;
        if !assembly {
            if is_c(&file)
                && matches!(
                    method,
                    "textDocument/definition"
                        | "textDocument/implementation"
                        | "textDocument/references"
                        | "textDocument/rename"
                        | "textDocument/prepareRename"
                )
            {
                ws.refresh()?;
                if let Some(name) = ws.c_name(&file, line, col)? {
                    let index = ws.active();
                    let group = &index.links[&name];
                    match method {
                        "textDocument/rename" | "textDocument/prepareRename" => {
                            bail!("Cannot safely rename a C/TASM linkage symbol")
                        }
                        "textDocument/references" => {
                            let extra = locations(sites(index, group, include), &ws.files);
                            return self.forward(
                                Peer::Clang,
                                &msg,
                                Pending::References(extra, name, include),
                            );
                        }
                        _ => {
                            let defs = definitions(index, group, &ws.files);
                            if !defs.is_empty() {
                                return reply(&mut self.io, &msg["id"], Value::Array(defs));
                            }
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
                rename(ws, symbol, site, params["newName"].as_str())?
            }
            "textDocument/definition" | "textDocument/implementation" => {
                let defs = definitions(index, group, &ws.files);
                if defs.is_empty() {
                    let name = symbol.name.clone();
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
                    hits.extend(ws.c_uses(&name)?);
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
