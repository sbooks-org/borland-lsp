use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Peer {
    Client,
    Clang,
    Asm,
}

type Event = (Peer, Option<Value>);

fn read_frame(reader: &mut impl BufRead, buffer: &mut Vec<u8>) -> Result<Option<Value>> {
    const MAX_HEADERS: u64 = 8192;
    let mut headers = reader.by_ref().take(MAX_HEADERS);
    let mut length = None;
    loop {
        buffer.clear();
        if headers.read_until(b'\n', buffer)? == 0 && headers.limit() == MAX_HEADERS {
            return Ok(None);
        }
        if buffer == b"\r\n" || buffer == b"\n" {
            break;
        }
        ensure!(
            buffer.ends_with(b"\n"),
            "truncated or oversized LSP headers"
        );
        let (name, value) = std::str::from_utf8(buffer)?
            .split_once(':')
            .context("invalid LSP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            ensure!(length.is_none(), "duplicate Content-Length");
            length = Some(
                value
                    .trim()
                    .parse::<u64>()
                    .context("invalid Content-Length")?,
            );
        }
    }

    let length = length.context("missing Content-Length")?;
    // Grow only as bytes arrive, not based on an untrusted length header.
    buffer.clear();
    reader.take(length).read_to_end(buffer)?;
    ensure!(buffer.len() as u64 == length, "truncated LSP body");
    Ok(Some(serde_json::from_slice(buffer)?))
}

fn write_frame(mut writer: impl Write, body: &[u8]) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body)?;
    writer.flush()
}

fn pump(peer: Peer, mut reader: impl BufRead, events: Sender<Result<Event>>) {
    let mut buffer = Vec::new();
    loop {
        let event = read_frame(&mut reader, &mut buffer)
            .with_context(|| format!("reading from {peer:?}"))
            .map(|message| (peer, message));
        let finished = !matches!(event, Ok((_, Some(_))));
        if events.send(event).is_err() || finished {
            break;
        }
    }
}

// Guard each child independently, including during partial startup.
struct Backend(Child);

impl Backend {
    fn start(program: &str, peer: Peer, events: Sender<Result<Event>>) -> Result<Self> {
        let mut child = Self(
            Command::new(program)
                .args((peer == Peer::Clang).then_some("--use-dirty-headers"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .with_context(|| format!("starting {program}"))?,
        );
        let output = child.0.stdout.take().context("missing child stdout")?;
        thread::Builder::new().spawn(move || pump(peer, BufReader::new(output), events))?;
        Ok(child)
    }

    fn input(&mut self) -> Result<&mut ChildStdin> {
        self.0.stdin.as_mut().context("missing child stdin")
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Transport {
    clang: Backend,
    asm: Backend,
    events: Receiver<Result<Event>>,
    body: Vec<u8>,
}

impl Transport {
    pub fn start() -> Result<Self> {
        let (tx, events) = mpsc::channel();
        let clang = Backend::start("clangd", Peer::Clang, tx.clone())?;
        let asm = Backend::start("asm-lsp", Peer::Asm, tx.clone())?;
        // Never join this reader: the client can keep stdin open after sending exit.
        thread::Builder::new().spawn(move || pump(Peer::Client, io::stdin().lock(), tx))?;
        Ok(Self {
            clang,
            asm,
            events,
            body: Vec::new(),
        })
    }

    pub fn send(&mut self, peer: Peer, message: &Value) -> Result<()> {
        self.body.clear();
        serde_json::to_writer(&mut self.body, message)?;
        match peer {
            Peer::Client => write_frame(io::stdout().lock(), &self.body),
            Peer::Clang => write_frame(self.clang.input()?, &self.body),
            Peer::Asm => write_frame(self.asm.input()?, &self.body),
        }
        .with_context(|| format!("writing to {peer:?}"))
    }

    pub fn recv(&self) -> Result<(Peer, Option<Value>)> {
        self.events.recv().context("all LSP readers stopped")?
    }
}
