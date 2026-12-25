//! Integration tests for the async UDP transport layer.
//!
//! These tests use real loopback UDP sockets to verify the full pipeline:
//! encode → transmit → receive → decode → feedback → window update.
//!
//! Run with:
//!   cargo test --features async --test async_transport

#[cfg(feature = "async")]
mod common;

#[cfg(feature = "async")]
mod tests {
    use super::common::free_addr;
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use tokio::net::UdpSocket;
    use tokio::time::timeout;

    use delp::codec::decoder::Decoder;
    use delp::codec::encoder::Encoder;
    use delp::config::{DecoderConfig, EncoderConfig, MatrixStrategy};
    use delp::policy::defaults::{
        AnyAckPolicy, ConstantFecRate, ConstantFeedbackPolicy, ImmediateFeedbackPolicy,
        NoCongestionControl,
    };
    use delp::transport::{FecReceiver, FecSender};

    // ── helpers ──────────────────────────────────────────────────────────

    async fn loopback_pair() -> (
        Arc<UdpSocket>,
        Arc<UdpSocket>,
        std::net::SocketAddr,
        std::net::SocketAddr,
    ) {
        let tx_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rx_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx_addr = tx_sock.local_addr().unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        (Arc::new(tx_sock), Arc::new(rx_sock), tx_addr, rx_addr)
    }

    /// Build an encoder with the given FEC rate.
    fn make_encoder(
        sym_size: usize,
        window: usize,
        fec_numer: usize,
        fec_denom: usize,
    ) -> Encoder<AnyAckPolicy, NoCongestionControl, ConstantFecRate> {
        let cfg = EncoderConfig::builder(sym_size)
            .window_capacity(window)
            .matrix_strategy(MatrixStrategy::Vandermonde)
            .build()
            .unwrap();
        Encoder::new(
            cfg,
            AnyAckPolicy,
            NoCongestionControl,
            ConstantFecRate::new(fec_numer, fec_denom),
        )
    }

    /// Decoder with periodic feedback (default period = 4 packets).
    fn make_decoder(sym_size: usize) -> Decoder<ConstantFeedbackPolicy> {
        let cfg = DecoderConfig::builder(sym_size).build().unwrap();
        Decoder::new(cfg, ConstantFeedbackPolicy::new(4))
    }

    /// Decoder that emits feedback after every single packet — needed when
    /// the test sends fewer packets than the default feedback period.
    fn make_decoder_immediate(sym_size: usize) -> Decoder<ImmediateFeedbackPolicy> {
        let cfg = DecoderConfig::builder(sym_size).build().unwrap();
        Decoder::new(cfg, ImmediateFeedbackPolicy)
    }

    fn payload(sym_size: usize, seed: u8) -> Bytes {
        Bytes::from(vec![seed; sym_size])
    }

    // ── tests ─────────────────────────────────────────────────────────────

    /// No packet loss — all symbols delivered in order.
    #[tokio::test]
    async fn round_trip_no_loss() {
        const SYM: usize = 256;
        const N: usize = 8;

        let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;

        let encoder = make_encoder(SYM, N, 1, 2); // 50% FEC
        let decoder = make_decoder(SYM);

        let mut sender = FecSender::new(encoder, tx_sock, rx_addr);
        let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr);

        // Send N symbols.
        for i in 0..N as u8 {
            sender.send_source(payload(SYM, i)).await.unwrap();
        }

        // Receive all N symbols with a timeout.
        for i in 0..N as u8 {
            let (id, data) = timeout(Duration::from_secs(2), receiver.recv_source())
                .await
                .expect("timed out waiting for symbol")
                .unwrap();
            assert_eq!(id, i as u32);
            assert_eq!(data.as_ref(), &vec![i; SYM]);
        }
    }

    /// Source packets are all dropped; FEC coded packets carry recovery.
    #[tokio::test]
    async fn round_trip_with_source_packet_loss() {
        const SYM: usize = 512;
        const N: usize = 6;
        // 1:1 FEC → N source + N coded = 2N datagrams hit the proxy.
        const TOTAL: usize = N * 2;

        let tx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let rx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let prx_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());

        let tx_addr = tx_sock.local_addr().unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let prx_addr = prx_sock.local_addr().unwrap();

        let encoder = make_encoder(SYM, N, 1, 1);
        let decoder = make_decoder(SYM);

        let mut sender = FecSender::new(encoder, tx_sock, prx_addr);
        let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr);

        // Async proxy: receive TOTAL packets, drop source, forward coded.
        let proxy_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut fwd = 0usize;
            for _ in 0..TOTAL {
                let (n, _) = prx_sock.recv_from(&mut buf).await.unwrap();
                let raw = buf[..n].to_vec();
                if raw.len() >= 4 && raw[3] == 0x01 {
                    prx_sock.send_to(&raw, rx_addr).await.unwrap();
                    fwd += 1;
                }
                // source packets (0x00) silently dropped
            }
            fwd
        });

        // Send N symbols — 1:1 FEC emits 1 source + 1 coded per symbol.
        for i in 0..N as u8 {
            sender.send_source(payload(SYM, i)).await.unwrap();
        }

        let fwd = timeout(Duration::from_secs(5), proxy_task)
            .await
            .expect("proxy task timed out")
            .unwrap();
        assert_eq!(fwd, N, "expected {N} coded pkts forwarded, got {fwd}");

        // All N symbols must be recoverable from coded packets alone.
        for _ in 0..N {
            timeout(Duration::from_secs(5), receiver.recv_source())
                .await
                .expect("timed out — FEC recovery failed")
                .unwrap();
        }
    }

    /// Verify feedback flows from receiver back to sender.
    #[tokio::test]
    async fn feedback_reaches_sender() {
        const SYM: usize = 64;
        const N: usize = 4;

        let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;

        let encoder = make_encoder(SYM, N, 1, 1);
        // ImmediateFeedbackPolicy: emit feedback after every packet so the
        // sender receives at least one within the small N=4 test window.
        let decoder = make_decoder_immediate(SYM);

        let mut sender = FecSender::new(encoder, tx_sock, rx_addr);
        let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr);

        for i in 0..N as u8 {
            sender.send_source(payload(SYM, i)).await.unwrap();
        }

        // Drain all received symbols (this also sends feedback).
        for _ in 0..N {
            timeout(Duration::from_secs(2), receiver.recv_source())
                .await
                .unwrap()
                .unwrap();
        }

        // Sender should receive at least one feedback packet.
        // Use wait_feedback (blocking recv) so we don't miss it.
        timeout(Duration::from_secs(2), sender.wait_feedback())
            .await
            .expect("no feedback received by sender")
            .unwrap();
    }

    /// Stream trait: collect symbols via `futures_util::StreamExt::next`.
    #[tokio::test]
    async fn stream_trait_delivers_symbols() {
        use futures_util::StreamExt;

        const SYM: usize = 128;
        const N: usize = 4;

        let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;

        let encoder = make_encoder(SYM, N, 0, 1); // no FEC, source only
        let decoder = make_decoder(SYM);

        let mut sender = FecSender::new(encoder, tx_sock, rx_addr);
        let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr);

        for i in 0..N as u8 {
            sender.send_source(payload(SYM, i)).await.unwrap();
        }

        let mut received = 0usize;
        while received < N {
            let sym = timeout(Duration::from_secs(2), receiver.next())
                .await
                .expect("stream timed out")
                .expect("stream ended unexpectedly")
                .unwrap();
            assert_eq!(sym.0 as usize, received);
            received += 1;
        }
        assert_eq!(received, N);
    }

    /// DelpSession builder: verify construction succeeds.
    #[tokio::test]
    async fn session_builder_constructs() {
        use delp::transport::session::SessionBuilder;

        let (addr_a, addr_b) = (free_addr(), free_addr());

        let session = SessionBuilder::new()
            .symbol_size(256)
            .window_capacity(8)
            .fec_rate(1, 2)
            .build(addr_a, addr_b)
            .await
            .unwrap();

        let (_tx, _rx) = session.split();
    }

    /// Both peers send and receive over one socket each.  Every half sees
    /// datagrams meant for the other; none may be lost, or the `Reject`
    /// windows fill up and the session stalls.
    #[tokio::test]
    async fn session_is_full_duplex() {
        use delp::transport::session::SessionBuilder;
        use delp::transport::TransportError;
        use delp::DelpError;

        const SYM: usize = 64;
        const N: u32 = 300;

        let (addr_a, addr_b) = (free_addr(), free_addr());

        let mut tasks = Vec::new();
        for (local, remote) in [(addr_a, addr_b), (addr_b, addr_a)] {
            let session = SessionBuilder::new()
                .symbol_size(SYM)
                .window_capacity(16)
                .feedback_every(4)
                .build(local, remote)
                .await
                .unwrap();
            let (mut tx, mut rx) = session.split();
            tasks.push(tokio::spawn(async move {
                for i in 0..N {
                    loop {
                        tx.recv_feedback().await.unwrap();
                        match tx.send_source(payload(SYM, i as u8)).await {
                            Ok(()) => break,
                            Err(TransportError::Codec(DelpError::WindowFull { .. })) => {
                                // Covers a peer whose socket was not up yet.
                                if timeout(Duration::from_millis(20), tx.wait_feedback())
                                    .await
                                    .is_err()
                                {
                                    tx.send_coded().await.unwrap();
                                }
                            }
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
                // Stay around until the peer has everything.
                while tx.encoder().window_size() > 0 {
                    tx.send_coded().await.unwrap();
                    let _ = timeout(Duration::from_millis(20), tx.wait_feedback()).await;
                }
            }));
            tasks.push(tokio::spawn(async move {
                for i in 0..N {
                    let (id, data) = rx.recv_source().await.unwrap();
                    assert_eq!((id, data), (i, payload(SYM, i as u8)));
                }
                // Keep acknowledging for the peer's tail.
                let _ = timeout(Duration::from_millis(500), rx.recv_source()).await;
            }));
        }
        for t in tasks {
            timeout(Duration::from_secs(20), t)
                .await
                .expect("session stalled")
                .unwrap();
        }
    }

    /// An adaptive session adds little on a clean link, and recovers what a
    /// lossy one drops although nobody told it the loss rate.
    #[tokio::test]
    async fn adaptive_session_follows_the_loss() {
        use delp::transport::session::SessionBuilder;
        use delp::BackpressureMode;

        const SYM: usize = 64;
        const N: u32 = 1500;
        const TAIL: u32 = 100;

        // Returns the packets sent and the symbols the receiver gave up on.
        async fn run(drop_burst: usize) -> (usize, u64) {
            let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let relay_addr = relay.local_addr().unwrap();
            let any = "127.0.0.1:0".parse().unwrap();
            let build = || {
                SessionBuilder::new()
                    .symbol_size(SYM)
                    .backpressure(BackpressureMode::EvictOldest)
                    .build_adaptive(any, relay_addr)
            };
            let (mut tx, _unused) = build().await.unwrap().split();
            let (_unused, mut rx) = build().await.unwrap().split();
            let tx_addr = tx.socket().local_addr().unwrap();
            let rx_addr = rx.socket().local_addr().unwrap();

            let receiving = tokio::spawn(async move {
                loop {
                    let (id, data) = rx.recv_source().await.unwrap();
                    assert_eq!(data, payload(SYM, id as u8));
                    if id >= N {
                        return rx.symbols_lost();
                    }
                }
            });
            // Loses `drop_burst` of every 40 data packets in a row.
            let relaying = tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut seen = 0usize;
                let idle = Duration::from_millis(300);
                while let Ok(got) = timeout(idle, relay.recv_from(&mut buf)).await {
                    let (n, from) = got.unwrap();
                    if from == rx_addr {
                        relay.send_to(&buf[..n], tx_addr).await.unwrap();
                        continue;
                    }
                    seen += 1;
                    if seen % 40 >= drop_burst {
                        relay.send_to(&buf[..n], rx_addr).await.unwrap();
                    }
                }
                seen
            });

            for i in 0..N + TAIL {
                tx.recv_feedback().await.unwrap();
                tx.send_source(payload(SYM, i as u8)).await.unwrap();
                if i % 8 == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            let lost = timeout(Duration::from_secs(10), receiving)
                .await
                .expect("stalled")
                .unwrap();
            (relaying.await.unwrap(), lost)
        }

        let ((clean, clean_lost), (lossy, lossy_lost)) = tokio::join!(run(0), run(4));
        let sources = (N + TAIL) as usize;
        assert_eq!(clean_lost, 0);
        assert_eq!(lossy_lost, 0);
        assert!(clean < sources * 105 / 100, "{clean} packets");
        assert!(lossy > sources * 110 / 100, "{lossy} packets");
    }

    /// The sink waits for feedback instead of failing with `WindowFull`.
    #[tokio::test]
    async fn sink_applies_backpressure() {
        use delp::transport::SinkSender;
        use futures_util::SinkExt;

        const SYM: usize = 64;
        const N: u32 = 200;

        let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;
        let mut sink = SinkSender::new(make_encoder(SYM, 8, 1, 4), tx_sock, rx_addr);
        let mut receiver = FecReceiver::new(make_decoder(SYM), rx_sock, tx_addr);

        let tx = tokio::spawn(async move {
            for i in 0..N {
                sink.send(payload(SYM, i as u8)).await.unwrap();
            }
        });
        for i in 0..N {
            let (id, data) = timeout(Duration::from_secs(10), receiver.recv_source())
                .await
                .expect("sink stalled")
                .unwrap();
            assert_eq!((id, data), (i, payload(SYM, i as u8)));
        }
        tx.await.unwrap();
    }

    /// Symbol 1 is lost and nothing more is sent: only the clock can release 2.
    #[tokio::test]
    async fn max_wait_delivers_without_further_packets() {
        use delp::wire::SourcePacket;
        use futures_util::StreamExt;

        const SYM: usize = 64;
        const WAIT: Duration = Duration::from_millis(100);

        for as_stream in [false, true] {
            let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;
            let cfg = DecoderConfig::builder(SYM).max_wait(WAIT).build().unwrap();
            let decoder = Decoder::new(cfg, ConstantFeedbackPolicy::new(4));
            let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr);
            let start = std::time::Instant::now();
            for id in [0u8, 2, 3] {
                let raw = SourcePacket::serialise(id.into(), &[id; SYM], &[], None);
                tx_sock.send_to(&raw, rx_addr).await.unwrap();
            }

            for id in [0u8, 2, 3] {
                let next = async {
                    if as_stream {
                        receiver.next().await.unwrap()
                    } else {
                        receiver.recv_source().await
                    }
                };
                let got = timeout(Duration::from_secs(5), next)
                    .await
                    .expect("held back forever")
                    .unwrap();
                assert_eq!(got, (id.into(), payload(SYM, id)));
                assert!(id == 0 || start.elapsed() >= WAIT, "given up too early");
            }
            assert_eq!(receiver.symbols_lost(), 1);
        }
    }

    /// Without order, what has arrived does not wait for symbol 1: not as symbols
    /// and not as messages, of which one needs symbols 3 and 4.
    #[tokio::test]
    async fn unordered_does_not_wait_for_a_lost_symbol() {
        use delp::message;
        use delp::wire::SourcePacket;

        const SYM: usize = 64;
        let long = [7u8; 100];
        let mut symbols = Vec::new();
        for text in [&b"zero"[..], b"one", b"two", &long] {
            symbols.extend(message::split(text, SYM).unwrap());
        }
        assert_eq!(symbols.len(), 5);

        for as_messages in [false, true] {
            let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;
            let cfg = DecoderConfig::builder(SYM).unordered(true).build().unwrap();
            let decoder = Decoder::new(cfg, ConstantFeedbackPolicy::new(4));
            let mut receiver = FecReceiver::new(decoder, rx_sock, tx_addr).max_message_len(100);
            for id in [0, 2, 3, 4, 1] {
                let raw = SourcePacket::serialise(id, &symbols[id as usize], &[], None);
                if id == 1 {
                    // Only once the others have been delivered.
                    assert_eq!(receiver.decoder().next_delivery_id(), 1);
                }
                tx_sock.send_to(&raw, rx_addr).await.unwrap();
                let limit = Duration::from_secs(5);
                if !as_messages {
                    let got = timeout(limit, receiver.recv_source()).await;
                    assert_eq!(got.unwrap().unwrap(), (id, symbols[id as usize].clone()));
                } else if id != 3 {
                    let expected = [&b"zero"[..], b"one", b"two", b"", &long][id as usize];
                    let got = timeout(limit, receiver.recv_message()).await;
                    assert_eq!(got.unwrap().unwrap(), expected);
                }
            }
            assert_eq!(receiver.decoder().next_delivery_id(), 5);
        }
    }

    /// Junk and wrongly sized packets are counted, not returned as errors.
    #[tokio::test]
    async fn bad_datagrams_do_not_end_the_session() {
        use delp::wire::SourcePacket;

        const SYM: usize = 64;
        let (tx_sock, rx_sock, tx_addr, rx_addr) = loopback_pair().await;
        for junk in [
            vec![0xFF; 40],
            vec![0x1c, 0, 1, 1],
            SourcePacket::serialise(0, &[0u8; SYM + 1], &[], None),
        ] {
            tx_sock.send_to(&junk, rx_addr).await.unwrap();
        }
        let mut sender = FecSender::new(make_encoder(SYM, 4, 0, 1), tx_sock, rx_addr);
        let mut receiver = FecReceiver::new(make_decoder(SYM), rx_sock, tx_addr);
        sender.send_source(payload(SYM, 7)).await.unwrap();

        let (id, data) = timeout(Duration::from_secs(2), receiver.recv_source())
            .await
            .expect("timed out")
            .unwrap();
        assert_eq!((id, data), (0, payload(SYM, 7)));
        assert_eq!(receiver.datagrams_rejected(), 3);
    }
}
