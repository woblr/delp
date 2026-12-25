//! The socket of a transfer, with or without encryption, and the key file.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{ensure, Context};
use delp::transport::{random_key, SecureSocket};
use tokio::net::UdpSocket;

pub enum Wire {
    Plain { socket: UdpSocket, peer: SocketAddr },
    Sealed(SecureSocket),
}

impl Wire {
    pub async fn send(&self, datagram: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain { socket, peer } => socket.send_to(datagram, peer).await.map(drop),
            Self::Sealed(socket) => socket.send(datagram).await,
        }
    }

    /// Receive the next datagram from the peer.  Can be cancelled.
    pub async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain { socket, peer } => loop {
                let (n, from) = socket.recv_from(buf).await?;
                if from == *peer {
                    return Ok(n);
                }
            },
            Self::Sealed(socket) => socket.recv(buf).await,
        }
    }

    /// Fails with `WouldBlock` if nothing has arrived.
    pub fn try_recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain { socket, peer } => loop {
                let (n, from) = socket.try_recv_from(buf)?;
                if from == *peer {
                    return Ok(n);
                }
            },
            Self::Sealed(socket) => socket.try_recv(buf),
        }
    }
}

/// Write a new key as 64 hexadecimal digits.  Never overwrites a file.
pub fn write_key(path: &Path) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    let hex: String = random_key().iter().map(|b| format!("{b:02x}")).collect();
    writeln!(file, "{hex}").with_context(|| format!("writing {}", path.display()))?;
    println!(
        "✓ key written to {} — copy it to the other end over a channel you trust",
        path.display()
    );
    Ok(())
}

pub fn read_key(path: &Path) -> anyhow::Result<[u8; 32]> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the key from {}", path.display()))?;
    let hex = text.trim();
    // Does not show the contents: it may be a key after all.
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "{} is not a key: expected 64 hexadecimal digits, as `delp keygen` writes",
        path.display()
    );
    let mut key = [0; 32];
    for (byte, digits) in key.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits)?, 16)?;
    }
    Ok(key)
}
