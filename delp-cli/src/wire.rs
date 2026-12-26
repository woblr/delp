//! The socket of a transfer, with or without encryption, and the key file.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{ensure, Context};
use delp::transport::{is_temporary, random_key, SecureSocket};
use tokio::net::UdpSocket;

pub enum Wire {
    Plain(PlainSocket),
    Sealed(SecureSocket),
}

pub struct PlainSocket {
    socket: UdpSocket,
    peer: SocketAddr,
    any_sent: AtomicBool,
}

impl PlainSocket {
    /// As [`SecureSocket`] does, takes what cannot be sent at the moment for lost,
    /// unless nothing ever could be sent.
    async fn send(&self, datagram: &[u8]) -> io::Result<()> {
        match self.socket.send_to(datagram, self.peer).await {
            Ok(_) => self.any_sent.store(true, Ordering::Relaxed),
            Err(e) if is_temporary(&e) && self.any_sent.load(Ordering::Relaxed) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

impl Wire {
    pub fn plain(socket: UdpSocket, peer: SocketAddr) -> Self {
        Self::Plain(PlainSocket {
            socket,
            peer,
            any_sent: AtomicBool::new(false),
        })
    }

    pub async fn send(&self, datagram: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(socket) => socket.send(datagram).await,
            Self::Sealed(socket) => socket.send(datagram).await,
        }
    }

    /// Receive the next datagram from the peer.  Can be cancelled.
    pub async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(PlainSocket { socket, peer, .. }) => loop {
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
            Self::Plain(PlainSocket { socket, peer, .. }) => loop {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_network_that_fails_later_is_no_error() {
        let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        // Refused by the system without `SO_BROADCAST`.
        let socket = PlainSocket {
            socket,
            peer: "255.255.255.255:9".parse().unwrap(),
            any_sent: AtomicBool::new(false),
        };
        assert!(socket.send(b"x").await.is_err());
        // As if it had worked before.
        socket.any_sent.store(true, Ordering::Relaxed);
        socket.send(b"x").await.unwrap();
        // Would never work.
        assert!(socket.send(&vec![0; 70_000]).await.is_err());
    }
}
