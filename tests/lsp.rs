use serde_json::{Value, json};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

struct Client {
    root: PathBuf,
    child: Child,
    replies: Receiver<Value>,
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

fn read_replies(mut out: impl BufRead, tx: mpsc::Sender<Value>) {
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
        if msg.get("method").is_none() && tx.send(msg).is_err() {
            return;
        }
    }
}

impl Client {
    fn start(files: &[(&str, &str)]) -> Self {
        let root = env::temp_dir().canonicalize().unwrap().join(format!(
            "tasm-lsp-{}-{:?}",
            process::id(),
            thread::current().id()
        ));
        fs::create_dir(&root).unwrap();
        let source = root.join("SOURCE");
        fs::create_dir(&source).unwrap();
        // Without this config asm-lsp uses the host architecture.
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/asm-lsp.toml"),
            root.join(".asm-lsp.toml"),
        )
        .unwrap();
        for &(name, text) in files {
            fs::write(source.join(name), text).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_tasm-lsp"))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || read_replies(out, tx));
        let mut client = Self {
            root,
            child,
            replies,
            id: 0,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        client.request(
            "initialize",
            json!({
                "rootUri": Url::from_file_path(&client.root).unwrap().as_str(),
                "capabilities": {},
                "initializationOptions": {"source": "SOURCE", "target": "ega"}
            }),
        );
        client.notify("initialized", json!({}));
        for &(name, text) in files {
            let language = if name.ends_with(".C") { "c" } else { "asm" };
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
