//! [`SecureSocket`] — encrypted datagrams between two ends that share a key.

use std::collections::VecDeque;
use std::io::Result;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::config::EncoderConfig;
use crate::links::Via;

use super::channel::Channel;
use super::demux::Datagram;
use super::handshake::{self, Envelope};
use super::secure::{SharedKey, OVERHEAD};
use super::TransportResult;

/// A UDP socket connected to one peer that has the same key.  Datagrams are
/// encrypted and authenticated, but may get lost or reordered as usual.
///
/// This is for applications with their own protocol.  For a session of a
/// [`FecSender`](super::FecSender) and a [`FecReceiver`](super::FecReceiver) use
/// [`SessionBuilder::key`](super::session::SessionBuilder::key), which has the
/// same properties.  The two do not work with each other.
pub struct SecureSocket {
    channel: Channel,
    /// What arrived during the handshake.
    early: VecDeque<Datagram>,
    /// Not the caller's, which may be too short for a late handshake packet.
    rx_buf: Vec<u8>,
}

impl SecureSocket {
    /// Bytes by which each datagram grows.
    pub const OVERHEAD: usize = OVERHEAD;

    /// Agree on fresh keys with `remote`, which has to call [`Self::accept`] or
    /// this function, for at most `limit`.
    ///
    /// The last packet of the handshake may get lost, so `remote` may still be
    /// waiting when this returns.  It learns of it as soon as something is sent,
    /// or while this end is receiving.
    pub async fn connect(
        socket: UdpSocket,
        remote: SocketAddr,
        key: &[u8; 32],
        limit: Duration,
    ) -> TransportResult<Self> {
        let envelope = Envelope::Sealed(SharedKey::new(key));
        let established =
            handshake::shake_hands(socket, remote, &no_parameters()?, limit, envelope).await?;
        Ok(Self::new(established.channel, established.early))
    }

    /// Wait for the first peer that calls [`Self::connect`] with the same key, for
    /// at most `limit`.
    pub async fn accept(
        socket: UdpSocket,
        key: &[u8; 32],
        limit: Duration,
    ) -> TransportResult<Self> {
        let key = SharedKey::new(key);
        let (established, _) = handshake::accept(socket, &no_parameters()?, limit, key).await?;
        Ok(Self::new(established.channel, established.early))
    }

    fn new(channel: Channel, early: Vec<Datagram>) -> Self {
        Self {
            channel,
            early: early.into(),
            rx_buf: vec![0; 65536],
        }
    }

    /// The address of the peer.  Follows it if it changes: it is where the latest
    /// genuine datagram came from that [`Self::recv`] has read.
    pub fn remote(&self) -> SocketAddr {
        self.channel.remote()
    }

    /// Datagrams dropped so far because they were forged, damaged or repeated.
    pub fn rejected(&self) -> u64 {
        self.channel.rejected()
    }

    /// What the system cannot send at the moment, for example because the network is
    /// down, is lost without an error: see [`is_temporary`](super::is_temporary).
    pub async fn send(&self, datagram: &[u8]) -> Result<()> {
        self.channel.send(datagram, Via::First).await?;
        Ok(())
    }

    /// Receive the next datagram from the peer and return its length.  What does
    /// not fit into `buf` is cut off.  Can be cancelled at any time without losing
    /// anything.
    pub async fn recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some((raw, _)) = self.early.pop_front() {
            return Ok(copy(&raw, buf));
        }
        loop {
            let (n, from) = self.channel.recv_from(&mut self.rx_buf).await?;
            if let Some(raw) = self.open(n, from) {
                return Ok(copy(raw, buf));
            }
        }
    }

    /// Like [`Self::recv`], but fails with
    /// [`WouldBlock`](std::io::ErrorKind::WouldBlock) if nothing has arrived.
    pub fn try_recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some((raw, _)) = self.early.pop_front() {
            return Ok(copy(&raw, buf));
        }
        loop {
            let (n, from) = self.channel.try_recv_from(&mut self.rx_buf)?;
            if let Some(raw) = self.open(n, from) {
                return Ok(copy(raw, buf));
            }
        }
    }

    /// Decrypt the first `n` bytes of `rx_buf`.
    fn open(&mut self, n: usize, from: SocketAddr) -> Option<&[u8]> {
        self.channel.open(&mut self.rx_buf[..n], from)
    }
}

fn copy(raw: &[u8], buf: &mut [u8]) -> usize {
    let n = raw.len().min(buf.len());
    buf[..n].copy_from_slice(&raw[..n]);
    n
}

/// The handshake announces parameters of an encoder.  Here there is none, and
/// the peer ignores them.
fn no_parameters() -> TransportResult<EncoderConfig> {
    Ok(EncoderConfig::builder(1).build()?)
}

/// A key for [`SecureSocket`] or
/// [`SessionBuilder::key`](super::session::SessionBuilder::key) from the random
/// number generator of the operating system.
pub fn random_key() -> [u8; 32] {
    super::secure::random()
}
