mod borland;
mod index;
mod server;
mod transport;
mod workspace;

use anyhow::{Result, bail};
use server::Server;
use transport::{Peer, Transport};

fn main() -> Result<()> {
    let mut server = Server::new(Transport::start()?);
    loop {
        let (peer, message) = server.io.recv()?;
        match message {
            None if peer == Peer::Client => return Ok(()),
            None if server.stopping => continue,
            None => bail!("{peer:?} language server exited unexpectedly"),
            Some(message) if peer == Peer::Client && message["method"] == "exit" => {
                server.broadcast(&message)?;
                return Ok(());
            }
            Some(message) => server.dispatch(peer, message)?,
        }
    }
}
