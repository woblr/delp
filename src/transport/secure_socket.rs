//! [`SecureSocket`] — encrypted datagrams between two ends that share a key.

use std::collections::VecDeque;
use std::io::Result;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::config::EncoderConfig;

use super::channel::Channel;
use super::demux::Datagram;
use super::handshake::{self, Envelope};
use super::secure::{SharedKey, DATA_HEADER, OVERHEAD};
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
    remote: SocketAddr,
    /// What arrived during the handshake.
    early: VecDeque<Datagram>,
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
        Ok(Self::new(established.channel, remote, established.early))
    }

    /// Wait for the first peer that calls [`Self::connect`] with the same key, for
    /// at most `limit`.
    pub async fn accept(
        socket: UdpSocket,
        key: &[u8; 32],
        limit: Duration,
    ) -> TransportResult<Self> {
        let key = SharedKey::new(key);
        let (channel, remote, early) =
            handshake::accept(socket, &no_parameters()?, limit, key).await?;
        Ok(Self::new(channel, remote, early))
    }

    fn new(channel: Channel, remote: SocketAddr, early: Vec<Datagram>) -> Self {
        Self {
            channel,
            remote,
            early: early.into(),
        }
    }

    pub fn remote(&self) -> SocketAddr {
        self.remote
    }

    /// Datagrams dropped so far because they were forged, damaged or repeated.
    pub fn rejected(&self) -> u64 {
        self.channel.rejected()
    }

    pub async fn send(&self, datagram: &[u8]) -> Result<()> {
        self.channel.send_to(datagram, self.remote).await?;
        Ok(())
    }

    /// Receive the next datagram from the peer and return its length.  Can be
    /// cancelled at any time without losing anything.
    ///
    /// `buf` has to have room for [`Self::OVERHEAD`] bytes more than the datagram.
    pub async fn recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some(n) = self.recv_early(buf) {
            return Ok(n);
        }
        loop {
            let (n, from) = self.channel.socket.recv_from(buf).await?;
            if let Some(n) = self.open(buf, n, from) {
                return Ok(n);
            }
        }
    }

    /// Like [`Self::recv`], but fails with [`WouldBlock`](std::io::ErrorKind::WouldBlock) if nothing has
    /// arrived.
    pub fn try_recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some(n) = self.recv_early(buf) {
            return Ok(n);
        }
        loop {
            let (n, from) = self.channel.socket.try_recv_from(buf)?;
            if let Some(n) = self.open(buf, n, from) {
                return Ok(n);
            }
        }
    }

    fn recv_early(&mut self, buf: &mut [u8]) -> Option<usize> {
        let (raw, _) = self.early.pop_front()?;
        // A longer one would be cut off by a socket as well.
        let n = raw.len().min(buf.len());
        buf[..n].copy_from_slice(&raw[..n]);
        Some(n)
    }

    /// Decrypt the first `n` bytes of `buf` in place.
    fn open(&self, buf: &mut [u8], n: usize, from: SocketAddr) -> Option<usize> {
        if from != self.remote {
            return None;
        }
        let len = self.channel.open(&mut buf[..n], from)?.len();
        buf.copy_within(DATA_HEADER..DATA_HEADER + len, 0);
        Some(len)
    }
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
