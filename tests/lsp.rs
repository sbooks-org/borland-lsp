use serde_json::{Value, json};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

struct Client {
    root: PathBuf,
    child: Child,
    replies: Receiver<Value>,
    diagnostics: Receiver<Value>,
    deadline: Instant,
    id: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn read_replies(mut out: impl BufRead, tx: mpsc::Sender<Value>, diagnostics: mpsc::Sender<Value>) {
    let mut header = String::new();
    loop {
        let mut length = None;
        loop {
            header.clear();
            if out.read_line(&mut header).unwrap() == 0 {
                return;
            }
            if header.trim().is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("Content-Length") {
                length = Some(value.trim().parse::<u64>().unwrap());
            }
        }
        let body = out.by_ref().take(length.expect("missing Content-Length"));
        let msg: Value = serde_json::from_reader(body).unwrap();
        if msg["method"] == "textDocument/publishDiagnostics" {
            if diagnostics.send(msg).is_err() {
                return;
            }
        } else if msg.get("method").is_none() && tx.send(msg).is_err() {
            return;
        }
    }
}

impl Client {
    fn start(files: &[(&str, &str)]) -> Self {
        Self::configured(files, json!({"source":"SOURCE","target":"ega"}))
    }

    fn configured(files: &[(&str, &str)], options: Value) -> Self {
        let root = env::temp_dir().canonicalize().unwrap().join(format!(
            "borland-lsp-{}-{:?}",
            process::id(),
            thread::current().id()
        ));
        fs::create_dir(&root).unwrap();
        let source = root.join("SOURCE");
        fs::create_dir(&source).unwrap();
        // Without this config asm-lsp uses the host architecture.
        fs::write(
            root.join(".asm-lsp.toml"),
            r#"[default_config]
assembler = "masm"
instruction_set = "x86"

[default_config.opts]
diagnostics = false
default_diagnostics = false
"#,
        )
        .unwrap();
        for &(name, text) in files {
            let file = source.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_borland-lsp"))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = mpsc::channel();
        let (publish, diagnostics) = mpsc::channel();
        thread::spawn(move || read_replies(out, tx, publish));
        let mut client = Self {
            root,
            child,
            replies,
            diagnostics,
            id: 0,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        client.request(
            "initialize",
            json!({
                "rootUri": Url::from_file_path(&client.root).unwrap().as_str(),
                "capabilities": {},
                "initializationOptions": options
            }),
        );
        client.notify("initialized", json!({}));
        for &(name, text) in files {
            if name.starts_with("../") {
                continue; // Installed headers are initially closed.
            }
            let language = if name.ends_with(".C") || name.ends_with(".H") {
                "c"
            } else {
                "asm"
            };
            client.notify(
                "textDocument/didOpen",
                json!({"textDocument": {
                    "uri": client.uri(name), "version": 1, "languageId": language, "text": text
                }}),
            );
        }
        client
    }

    fn uri(&self, name: &str) -> String {
        Url::from_file_path(self.root.join("SOURCE").join(name))
            .unwrap()
            .into()
    }

    fn send(&mut self, message: Value) {
        let bytes = serde_json::to_vec(&message).unwrap();
        let input = self.child.stdin.as_mut().unwrap();
        write!(input, "Content-Length: {}\r\n\r\n", bytes.len()).unwrap();
        input.write_all(&bytes).unwrap();
        input.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn errors(&self, name: &str) -> Vec<Value> {
        let path = self.root.join("SOURCE").join(name);
        loop {
            let mut msg = self
                .diagnostics
                .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
                .expect("missing diagnostics");
            let params = &mut msg["params"];
            if Url::parse(params["uri"].as_str().unwrap())
                .unwrap()
                .to_file_path()
                .unwrap()
                == path
            {
                return params["diagnostics"]
                    .as_array_mut()
                    .unwrap()
                    .drain(..)
                    .filter(|d| d["severity"] == 1)
                    .collect();
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}));
        let mut reply = self
            .replies
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|err| panic!("waiting for {method}: {err}"));
        assert_eq!(reply["id"], self.id, "{method}: {reply}");
        assert!(reply.get("result").is_some(), "{method}: {reply}");
        reply["result"].take()
    }

    fn expect_definition(&mut self, params: Value, uri: &str, line: u32, character: u32) {
        let result = self.request("textDocument/definition", params);
        assert_eq!(result.as_array().unwrap().len(), 1, "{result}");
        assert_eq!(result[0]["uri"], uri);
        assert_eq!(result[0]["range"]["start"], pos(line, character));
    }

    fn shutdown(mut self) {
        assert!(self.request("shutdown", Value::Null).is_null());
        self.notify("exit", json!({}));
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < self.deadline, "server did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn pos(line: u32, character: u32) -> Value {
    json!({"line": line, "character": character})
}

fn at(uri: &str, line: u32, character: u32) -> Value {
    json!({"textDocument": {"uri": uri}, "position": pos(line, character)})
}

#[test]
fn live_navigation_rename_and_buffer_changes() {
    let mut client = Client::start(&[
        (
            "DRAW.ASM",
            "PROC Draw\nPUBLIC Draw\njmp @@done\n@@done:\nret\nENDP\n\
                      PROC Other\njmp @@done\n@@done:\nmov ax, bx\nENDP\n",
        ),
        (
            "GAME.C",
            "void Draw(void);\nvoid Run(void) { Draw(); } // Draw\n",
        ),
    ]);
    let asm = client.uri("DRAW.ASM");
    let c = client.uri("GAME.C");
    client.expect_definition(at(&asm, 2, 5), &asm, 3, 0);
    client.expect_definition(at(&asm, 7, 5), &asm, 8, 0);
    let mut rename = at(&asm, 7, 5);
    rename["newName"] = json!("@@exit");
    let changes = client.request("textDocument/rename", rename);
    let edits = changes["changes"][&asm].as_array().unwrap();
    assert_eq!(edits.len(), 2);
    for (line, col) in [(7, 4), (8, 0)] {
        assert!(
            edits.contains(&json!({
                "range": {"start": pos(line, col), "end": pos(line, col + 6)}, "newText": "@@exit"
            })),
            "{changes}"
        );
    }

    client.expect_definition(at(&c, 1, 17), &asm, 0, 5);
    for mut params in [at(&asm, 0, 5), at(&c, 1, 17)] {
        params["context"] = json!({"includeDeclaration": true});
        let result = client.request("textDocument/references", params);
        // clangd percent-escapes parentheses in the temporary directory name.
        let c_path = Url::parse(&c).unwrap().to_file_path().unwrap();
        let refs = result.as_array().unwrap();
        let c_refs: Vec<_> = refs
            .iter()
            .filter(|r| {
                Url::parse(r["uri"].as_str().unwrap())
                    .unwrap()
                    .to_file_path()
                    .unwrap()
                    == c_path
            })
            .map(|r| &r["range"]["start"])
            .collect();
        assert_eq!(c_refs.len(), 2, "{result}");
        assert!(
            c_refs.contains(&&pos(0, 5)) && c_refs.contains(&&pos(1, 17)),
            "{result}"
        );
        assert!(
            refs.iter()
                .any(|r| r["uri"] == asm && r["range"]["start"] == pos(0, 5)),
            "{result}"
        );
    }

    client.notify("textDocument/didChange", json!({
        "textDocument": {"uri": asm, "version": 2},
        "contentChanges": [{"range": {"start": pos(8, 0), "end": pos(8, 0)}, "text": "; moved\n"}]
    }));
    client.expect_definition(at(&asm, 7, 5), &asm, 9, 0);
    let hover = client.request("textDocument/hover", at(&asm, 10, 1));
    assert!(
        hover["contents"].to_string().contains("mov [x86]"),
        "{hover}"
    );
    let completion = client.request("textDocument/completion", at(&asm, 7, 5));
    assert!(
        completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "@@done")
    );

    // Forwarding this range-less change verbatim terminates stock asm-lsp.
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": asm, "version": 3},
            "contentChanges": [{"text": "PROC Clear\nxor ax, ax\nENDP\n"}]
        }),
    );
    let hover = client.request("textDocument/hover", at(&asm, 1, 1));
    assert!(
        hover["contents"].to_string().contains("xor [x86]"),
        "{hover}"
    );
    client.shutdown();
}

#[test]
fn active_includes_and_inactive_backend_scopes() {
    let mut client = Client::start(&[
        (
            "VIEW.ASM",
            "include \"mode.equ\"\nIFE MODE-2\ninclude EGA.ASM\nELSE\ninclude CGA.ASM\nENDIF\ncall Draw\n",
        ),
        (
            "MODE.EQU",
            "IFDEF FITFCGA\nMODE = 1\nELSE\nMODE EQU 1+1\nENDIF\n",
        ),
        ("EGA.ASM", "Draw PROC near\nPUBLIC Draw\nDraw ENDP\n"),
        (
            "CGA.ASM",
            "MACRO Jump dest\nLOCAL bank\njnz bank\nbank:\njmp dest\nENDM\n\
                     PROC Draw wide:WORD\nPUBLIC Draw\nmov ax,[wide]\nJump @@done\n@@done:\nmov ax,MODE\nENDP\n",
        ),
    ]);
    let view = client.uri("VIEW.ASM");
    let mode = client.uri("MODE.EQU");
    let cga = client.uri("CGA.ASM");
    client.expect_definition(at(&view, 6, 5), &client.uri("EGA.ASM"), 0, 0);
    client.expect_definition(at(&view, 1, 4), &mode, 3, 0);
    let hover = client.request("textDocument/hover", at(&view, 1, 4));
    assert!(hover["contents"].to_string().contains("2 (0x2)"), "{hover}");

    // Editing the excluded backend must use the FITFCGA include context.
    client.expect_definition(at(&cga, 11, 7), &mode, 1, 0);
    client.expect_definition(at(&cga, 2, 4), &cga, 3, 0); // macro-local bank
    client.expect_definition(at(&cga, 4, 4), &cga, 0, 11); // dest
    client.expect_definition(at(&cga, 8, 8), &cga, 6, 10); // wide
    client.expect_definition(at(&cga, 9, 0), &cga, 0, 6); // Jump
    client.expect_definition(at(&cga, 9, 5), &cga, 10, 0); // @@done
    client.shutdown();
}

#[test]
fn native_borland_layout_and_inline_assembly() {
    let mut client = Client::start(&[
        (
            "TYPES.H",
            "typedef unsigned int word;\ntypedef struct { char tag; word n; char far *data; } Record;\n",
        ),
        (
            "DRAW.C",
            "#include \"TYPES.H\"\nRecord item;\nchar *ptr;\nvoid draw(word count) {\n    word left;\n    asm mov ax, count\nagain:\n    asm { mov left, ax; jnz again; }\n}\nvoid other(void) {\nagain:\n    asm jmp again\n}\n",
        ),
    ]);
    let c = client.uri("DRAW.C");
    let h = client.uri("TYPES.H");
    let hover = |client: &mut Client, line, col| {
        client.request("textDocument/hover", at(&c, line, col))["contents"].to_string()
    };
    assert!(hover(&mut client, 1, 8).contains("8 bytes"));
    assert!(hover(&mut client, 2, 7).contains("2 bytes"));
    assert!(hover(&mut client, 5, 9).contains("mov [x86]"));
    client.expect_definition(at(&c, 4, 6), &h, 0, 21);
    client.expect_definition(at(&c, 5, 17), &c, 3, 15);
    client.expect_definition(at(&c, 7, 15), &c, 4, 9);
    client.expect_definition(at(&c, 7, 28), &c, 6, 0);
    client.expect_definition(at(&c, 11, 13), &c, 10, 0);
    client.notify("textDocument/didChange",json!({"textDocument":{"uri":h,"version":2},"contentChanges":[{"text":"typedef unsigned int word;\ntypedef struct { char tag; word n; char near *data; } Record;\n"}]}));
    assert!(hover(&mut client, 1, 8).contains("6 bytes"));
    client.shutdown();
}

#[test]
fn shared_target_and_linkage_respect_shadowing() {
    let mut client = Client::configured(
        &[
            (
                "DATA.C",
                "#ifdef FITFCGA\nint *screen;\n#else\nlong screen;\n#endif\nvoid test(void) {\n  int screen;\n  asm mov ax, screen\n}\n",
            ),
            ("DRAW.ASM", "EXTRN screen:WORD\nmov ax, [screen]\n"),
        ],
        json!({"target":"cga","memoryModel":"large"}),
    );
    let c = client.uri("DATA.C");
    let asm = client.uri("DRAW.ASM");
    client.expect_definition(at(&asm, 1, 10), &c, 1, 5);
    client.expect_definition(at(&c, 7, 16), &c, 6, 6);
    let value = client.request("textDocument/hover", at(&c, 1, 6));
    assert!(value.to_string().contains("4 bytes"), "{value}");
    let mut refs = at(&asm, 1, 10);
    refs["context"] = json!({"includeDeclaration":true});
    let hits = client.request("textDocument/references", refs);
    let c_lines: Vec<_> = hits
        .as_array()
        .unwrap()
        .iter()
        .filter(|hit| hit["uri"] == c)
        .map(|hit| hit["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(c_lines, [1]);
    client.shutdown();
}

#[test]
fn rename_shared_procedure_in_both_languages() {
    let mut client = Client::start(&[
        ("DRAW.ASM", "PROC Draw\nPUBLIC Draw\nENDP\n"),
        ("GAME.C", "void Draw(void);\nvoid run(void) { Draw(); }\n"),
    ]);
    let mut request = at(&client.uri("GAME.C"), 1, 18);
    request["newName"] = json!("Blit");
    let result = client.request("textDocument/rename", request);
    for file in ["GAME.C", "DRAW.ASM"] {
        let edits = result["changes"][client.uri(file)].as_array().unwrap();
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|edit| edit["newText"] == "Blit"));
    }
    client.shutdown();
}

#[test]
fn borland_preprocessor_uses_enum_and_layout_values() {
    let mut client = Client::start(&[(
        "SIZE.C",
        concat!(
            "#define ENTRY(id) id ## _START, id ## _NEXT,\n",
            "enum { ENTRY(ART) END };\n",
            "typedef struct { int x; void far *p; } Record;\n",
            "#if END != 2 || sizeof(Record) != 6\n#error invalid layout\n#endif\n",
            "#if ART_NEXT == 1\n#error active marker\n#endif\n"
        ),
    )]);
    let uri = client.uri("SIZE.C");
    let diag = client.request(
        "textDocument/diagnostic",
        json!({"textDocument":{"uri":uri}}),
    );
    assert_eq!(diag["items"].as_array().unwrap().len(), 1, "{diag}");
    assert_eq!(diag["items"][0]["message"], "#error active marker");
    client.shutdown();
}

#[test]
fn nested_include_sites_do_not_override_c_operands() {
    let mut client = Client::configured(
        &[
            (
                "MAIN.C",
                "#include <LIB.H>\nint number;\nvoid f(void) {\n  asm mov ax, number\n}\n",
            ),
            (
                "../INCLUDE/LIB.H",
                "typedef int Size;\n\n\n#include \"OTHER.H\"\n",
            ),
            ("../INCLUDE/OTHER.H", "int far *other;\n"),
        ],
        json!({"includePaths":["INCLUDE"]}),
    );
    let dir = client.root.join("INCLUDE");
    let c = client.uri("MAIN.C");
    let lib = Url::from_file_path(dir.join("LIB.H")).unwrap();
    client.expect_definition(at(&c, 0, 11), lib.as_str(), 0, 0);
    client.expect_definition(at(&c, 3, 15), &c, 1, 4);
    let hover = client.request("textDocument/hover", at(lib.as_str(), 0, 13));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("2 bytes")
    );
    client.shutdown();
}

#[test]
fn clangd_checks_c_after_borland_expressions_and_inline_assembly() {
    let mut client = Client::start(&[]);
    let header = concat!(
        "enum { START=5, END };\n",
        "#if END != 6\n#error bad enum\n#endif\n",
        "#define WRITE(x) asm{cli;mov ax,x;sti;}\n",
    );
    let source = concat!(
        "#include \"CHECK.H\"\n",
        "typedef struct { int x,y; } Pair;\n",
        "typedef char Check[sizeof(Pair) == 4 ? 1 : -1];\n",
        "#if sizeof(int) == 2\n",
        "void f(void) { WRITE(1); asm { mov ax, 2; int 10h; } broken = 3; }\n",
        "#else\n#error wrong model\n#endif\n",
    );
    fs::write(client.root.join("SOURCE/CHECK.H"), header).unwrap();
    let uri = client.uri("EDIT.C");
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument":{"uri":uri,"languageId":"c","version":1,"text":source}}),
    );
    let errors = client.errors("EDIT.C");
    assert_eq!(errors.len(), 1, "{errors:?}");
    let col = source.lines().nth(4).unwrap().find("broken").unwrap() as u32;
    assert_eq!(errors[0]["range"]["start"], pos(4, col), "{errors:?}");
    assert!(errors[0]["message"].as_str().unwrap().contains("broken"));
    client.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":2},"contentChanges":[
            {"range":{"start":pos(4,col),"end":pos(4,col+6)},"text":"int ok"},
            {"range":{"start":pos(3,19),"end":pos(3,20)},"text":"4"}
        ]}),
    );
    let errors = client.errors("EDIT.C");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["range"]["start"]["line"], 6);
    assert!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("wrong model"),
        "{errors:?}"
    );
    client.shutdown();
}

#[test]
fn standalone_header_uses_its_owning_translation_unit() {
    let mut client = Client::configured(
        &[
            ("DEVICE.H", "Port far *device;\r\n"),
            (
                "SYSTEM.H",
                "typedef unsigned int Port;\r\n#include \"DEVICE.H\"\r\n",
            ),
        ],
        json!({"forcedIncludes":{"DEVICE.H":"SYSTEM.H"}}),
    );
    let device = client.uri("DEVICE.H");
    client.expect_definition(at(&device, 0, 1), &client.uri("SYSTEM.H"), 0, 21);
    let hover = client.request("textDocument/hover", at(&device, 0, 11));
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("4 bytes"),
        "{hover}"
    );
    client.shutdown();
}
