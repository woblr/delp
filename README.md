# delp

Forward error correction for lossy networks, written in Rust.

The encoder keeps a sliding window of source packets and emits redundant "coded" packets that are linear combinations of recent symbols over a Galois field. When a source packet is lost, the receiver solves the resulting linear system to recover it without asking for a retransmission. The window adapts to the receiver's acknowledgments, so unlike block codes there is no fixed batch the receiver has to wait out before recovery becomes possible.

## What it is good for

Links where retransmission is too expensive to wait out: real-time video and audio, satellite, very long round-trips, multicast, IoT over noisy radio. delp sits between an application and UDP, recovers most of the channel loss in software, and stops adding redundancy when the channel is clean.

## Status

The library compiles, runs, and passes its full test suite (codec round trips, wire format, SIMD kernels, property tests, hostile-input tests, stress tests, async transport, long-session Cauchy, and CLI transfers). CI runs format, clippy with warnings denied, the tests on x86-64 and aarch64 Linux, `no_std` builds, builds on Rust 1.85 (the MSRV) and 1.90, `cargo audit`, a short run of each fuzz target, and a documentation build.

By default packets are neither encrypted nor authenticated. A malformed datagram is dropped, but someone who can forge valid ones can inject data or make the receiver skip ahead. If that matters, give both ends of a session a shared key (`SessionBuilder::key`, feature `secure`) or run delp inside an authenticated channel. `delp send` and `delp recv` encrypt with `--key-file`, and `delp tunnel` always does. The code has not been audited by anyone other than the author. The public API is not yet stable; expect breaking changes.

## Install

Library:

    [dependencies]
    delp = "1"

With the optional async UDP transport (`FecSender`, `FecReceiver`, `DelpSession`):

    delp = { version = "1", features = ["async"] }

Without the standard library (needs `alloc`; SIMD is then chosen by the compile-time target features):

    delp = { version = "1", default-features = false }

CLI:

    cargo install --path delp-cli

## CLI

The `delp` binary measures the codec on your hardware and exercises the protocol over a real socket without any Rust glue.

**Throughput.** Encodes and decodes a synthetic stream end-to-end, prints MB/s for each side.

    delp bench --symbol-size 1024 --window 64 --symbols 10000
    delp bench --symbol-size 1024 --window 32 --symbols 10000 --strategy cauchy

**File transfer over UDP.** Two terminals.

Receiver:

    delp recv --bind 0.0.0.0:9000 --output received.bin

Sender:

    delp send --file input.bin --dest 127.0.0.1:9000 --loss-rate 0.10

The sender keeps every symbol until the receiver has acknowledged it, and repairs what is missing, so the transfer completes as long as some packets get through both ways. Redundancy adapts to the measured loss unless `--fec` sets a fixed ratio. The sender paces itself to the bandwidth it measures. It takes a growing round-trip time, not loss, as the sign of a full link. Throughput is limited to `--window` symbols per round trip.

The sender drops a configurable fraction of source and coded packets before they hit the wire and announces the file's SHA-256 in a session-start frame. The receiver verifies the digest before writing the output, so a successful run is a byte-exact recovery, not a "looks fine" recovery.

To encrypt and authenticate a transfer, give both ends the same key:

    delp keygen delp.key      # then copy it to the other end over a channel you trust
    delp recv --bind 0.0.0.0:9000 --output out.bin --key-file delp.key
    delp send --file in.bin --dest 192.0.2.1:9000 --key-file delp.key

Most useful flags:

| Flag | Effect |
|---|---|
| `--symbol-size N` | Bytes per FEC symbol (default 1024). |
| `--window N` | Symbols in flight at most, up to 2040 (default 1024), or 128 with Cauchy. |
| `--fec N:D` | Fixed redundancy ratio, `1:1` = one coded packet per source packet (default: adapt to the loss). |
| `--strategy {vandermonde,cauchy}` | Coefficient strategy. |
| `--altc {none,recent,per-receiver}` | Adaptive subset coding (see below). |
| `--altc-recent N` | Under `--altc recent`, cover the last N symbols. |
| `--loss-rate F` | Drop a fraction of source and coded packets at the sender. |
| `--timeout-secs N` | Give up after N seconds without a sign of the receiver (default 10). |
| `--key-file FILE` | Encrypt with the key in this file; `delp recv` needs it too. |

**UDP tunnel.** Lets programs that know nothing of delp, such as games, calls or a VPN, use it over a lossy link. One end runs near the service, the other near the programs, which send to that end instead of to the service:

    delp keygen delp.key      # then copy it to the other end over a channel you trust
    delp tunnel serve --bind 0.0.0.0:9000 --forward 127.0.0.1:51820 --key-file delp.key
    delp tunnel connect --listen 127.0.0.1:51820 --peer 192.0.2.1:9000 --key-file delp.key

Datagrams keep their boundaries and arrive as soon as they are there, so not always in order. Several programs can use one tunnel; the service sees each at a port of its own. The serving end takes any number of other ends, from any address, as long as they have the key. All ends that share a key have to trust each other. Either end may be restarted. If the address of the connecting end changes, because a NAT has forgotten it or the machine has moved to another network, the session goes on with the next packet from there. If it has had no answers for a second, for example because the other end was restarted, it begins a new session; if the old one gets answers again first, that goes on. Datagrams sent in between are lost. An idle tunnel only notices when it sends its next sign of life, every fifth of `--timeout-secs` (default 10). If only the connection was lost for a while or the address has changed, the service still sees the programs at the same ports afterwards; after a restart of either end it does not.

A datagram of up to 1354 bytes takes one packet, longer ones several (`--symbol-size`, default 1360). Packets are usually up to 80 bytes longer than the symbols, and up to about 200 on a link that loses a quarter of them or more, so set the MTU of a VPN inside the tunnel accordingly. There is no congestion control: the programs have to take care of that, as they do without the tunnel. `--max-overhead` (default 0.5 repair packets per datagram) keeps the tunnel from flooding a full link with repair; raise it if the link loses more than a quarter of the packets even when it is not full.

While datagrams are more than 8 ms apart, as those of games and calls are, and the link loses at least 0.5 %, a repair packet follows each of them. Otherwise a loss would only be noticed when a later datagram arrives. At 60 datagrams of 100 bytes per second this takes about twice the bandwidth, and at 10 % loss in bursts of 3 packets the datagrams lost or later than 100 ms went from 10.5 % to 2.6 % (emulated link, 25 ms one-way delay). `--gap-kbps` limits these packets (default 128 kbit/s, plus what sharing packets saves; 0 turns them off). While nothing is missing, the other end acknowledges them about every 50 ms rather than one by one.

Datagrams that wait to be sent at the same time share a packet if they fit; none is held back for that. With 8 datagrams of 100 bytes every 1/60 s this takes less than a quarter of the packets and 30 % fewer bytes on a link without loss. On one that loses 10 % of the packets it takes as many bytes as without, and may delay more or fewer datagrams, depending on how the losses are spread. `--no-sharing` gives each a packet of its own.

With two links to the serving end, for example Wi-Fi and a mobile network, the tunnel goes on when either fails. The connecting end needs to know where the second one begins; the serving end needs no option:

    delp tunnel connect --listen 127.0.0.1:51820 --peer 192.0.2.1:9000 --second-link wwan0 --key-file delp.key

`--second-link` takes the name of the network interface (only on Linux, 5.7 or later without privileges) or its IP address. On Linux an address alone does not decide which interface packets leave by unless the routing is set up for that, so use the name there. The interface needs a route to the serving end. The system chooses the way of the first link, usually that of the default route. If the serving end has another address over the second link, give it with `--second-peer`. The second link may appear later or go away for a while: the tunnel tries to open it every few seconds and says when it works. If the first one is down when a session begins, the second one is used alone until the first works. Datagrams take one link until it loses something or falls silent, and repair packets mostly the other. `--balance` lets datagrams take the links in turn while both are good, and mostly the better one otherwise, so that a short failure takes only half of them. With two emulated links that each lose everything for 10 ms at a time, 10 % in all, 1.8 instead of 3.2 % of the datagrams came later than 100 ms, for about as many packets. If the links are not equally fast it prefers the faster one, which can take more repair. `--duplicate` sends everything over both, which loses the least, for twice the packets. Both can be set at either end, for what that end sends. With two emulated links that were each down for one second in five, in turn, 5.5 % of the datagrams came later than 100 ms, instead of 20 % with one of these links, and 0.2 % with `--duplicate`. This does not add up the bandwidths, and has not been tried on real networks yet.

`--stats-secs 5` prints what each session has done, every 5 seconds, at either end. This one is from an emulated link with a 25 ms one-way delay that lost 10 % of the packets each way, about 3 in a row:

    192.0.2.1:9000  sent 679 + 274 repair, 235 kbit/s, link loses 9.8 %, round trip 50 ms | received 547 + 64 recovered after 40 ms (99 % within 115 ms), 0 lost

The left half is about what this end sends, and the loss is the one before repair that the other end reported. The right half is about what it receives: packets that arrived by themselves, those that repair packets made up for and how long they were missing, on average and at most for 99 % of them (up to a quarter too high), and those lost for good. It counts packets with data, not datagrams, of which several may share one; signs of life are among them. The round trip is the shortest so far. The address is the one that the other end had when the session began.

With two links, a line for each follows. These are from a tunnel over two emulated links of which the first one lost 10 % of the packets there and 3 % of those back, and the second one 2 % and none:

    192.0.2.1:9000  sent 964 + 77 repair, 104 kbit/s, link loses 3.1 %, round trip 50 ms | received 951 + 4 recovered after 0 ms (99 % within 0 ms), 0 lost
    192.0.2.1:9000  first link: sent 224 packets, 27 kbit/s, 11.7 % lost, round trip 51 ms | received 119 packets, 14 kbit/s, 6.2 % lost
    192.0.2.1:9000  second link: sent 946 packets, 88 kbit/s, 0.7 % lost, round trip 51 ms | received 1069 packets, 101 kbit/s, 0.0 % lost

They count all packets, also acknowledgements and signs of life, and what is lost is measured, not estimated: the ends tell each other their counts at least twice a second. `?` stands for a link over which they could not, as it does not work or the other end is an earlier version; what a link loses while it does not work is counted when it works again. The round trip is that of the latest sign of life, and only shown at the connecting end. The serving end does not know which link the other one calls the first: there it is the one that the session began over, usually the same.

**Simulation.** Runs the codec over a simulated network with bursty loss (Gilbert-Elliott), delay and jitter, and reports residual loss, overhead and delivery latency. It uses virtual time and a seed, so results are reproducible.

    delp sim --loss 0.1 --burst 5 --fec 1:2 --window 64
    delp sim --loss 0.1 --burst 5 --hybrid 1.5 --feedback-every 32 --feedback-busy 4 --window 128
    delp sim --loss 0.1 --burst 5 --fec 1:4 --window 128 --max-wait-ms 125 --playout-ms 150

`--unordered` delivers each symbol as soon as it is there instead of in order.

`--interval-ms` sets the time between symbols. For symbols that are far apart, `--repair-at-once` sends repair when feedback asks for it instead of with the next symbol, and `--fill-gaps-ms 8` sends a coded packet once no symbol has followed for 8 ms; `delp tunnel` does both.

`--field gf16` simulates GF(2⁴) instead of GF(2⁸), and measures it with `delp bench`.

`--burst-ms 500` makes a link lose everything for 500 ms at a time on average, however many packets that are, instead of a number of packets in a row. `--spread` adds a second link with losses of its own (`--second-loss`, `--second-delay-ms`): `repair` sends coded packets over it, `alternate` every other packet, `duplicate` a copy of every packet, `switch` keeps symbols on one link until one is reported lost or nothing is heard of them, and `balance` lets them take turns while both links are good. The transport (`DelpSession::add_link`) and `delp tunnel` can do the last three; `delp send` and `delp recv` use one link.

`--receivers 16` sends the same packets to 16 receivers, each with losses of its own. `--others-loss 0.01` gives all but the first another loss rate. Residual loss, latency and feedback are then over all receivers, while the overhead counts each packet once. `--feedback-wait-ms 10` lets them gather their feedback for up to 10 ms. With `--join-after 1000` all but the first join after 1000 symbols.

`--symbol-size 1200 --data 60:200` fills each symbol with 60 to 200 bytes of data and reports the bytes sent; with `--trim`, the padding is left out of the packets.

`--playout-ms` also reports the symbols that were lost or came later than that, which is what a player with a fixed delay cares about.

**Demos.** Two subcommands prove the two delp-specific extensions on stdout, no network needed.

    delp demo altc

Generates a full-window coded packet and an ALTC-targeted coded packet from the same encoder state, then prints the wire sizes, the source-ID counts in the encoding vector, and the resulting decoder row weight. With Cauchy the wire size shrinks linearly with the cover; with Vandermonde the matrix-row weight drops by the same ratio.

    delp demo generation --coded 1200

Runs a Cauchy session through 1 200 coded packets — well past the per-cycle limit — and prints the generation counter rolling over while the decoder keeps accepting packets without an error.

## Features

Library:

- GF(2⁴) and GF(2⁸) finite-field arithmetic with compile-time log/exp tables (no `OnceLock` initialisation cost).
- SIMD multiply-accumulate kernels for the hot path: GFNI with AVX2 (32 B per instruction), AVX2 (64 B/iter, 2× unrolled), SSSE3 (16 B/iter), aarch64 NEON (16 B/iter via `vqtbl1q_u8`), WebAssembly `simd128` (16 B/iter), scalar fallback. On x86-64 with AVX2, sums over several symbols load and store the result only once. On aarch64, sums over several symbols use carry-less multiplication and are reduced only once: from 4 symbols on if they are shorter than 512 bytes, otherwise from 8 in GF(2⁸) and 16 in GF(2⁴). Where it is faster, symbols are first added up in groups whose coefficients have bits in common, which takes few multiplications however many symbols there are: in the scalar code, on WebAssembly from 96 symbols on, and for GF(2⁴) from 48 on with AVX2 or NEON. Runtime dispatch, except on WebAssembly, which has none.
- Two coefficient strategies switchable per encoder: Vandermonde and Cauchy. With GF(2⁴), Vandermonde coefficients are combined with a pseudorandom factor for every 15 symbols, as they would repeat otherwise. Versions before this change drop such coded packets and recover nothing from them, so update both ends if you use GF(2⁴).
- Pluggable strategy traits for window eviction, congestion control, FEC rate, and feedback scheduling.
- Late recovery: a symbol that has left the sender's window is given up only when the equations already received can no longer yield it. `DecoderConfig::late_recovery` turns this off for applications that prefer a gap over a delay.
- Deadline-aware delivery: `DecoderConfig::max_wait` limits how long a symbol that has arrived is held back by a missing one, for real-time media with a fixed playout delay. `FecReceiver` keeps the time by itself; a `Decoder` used directly is told the time by the caller.
- Unordered delivery: with `DecoderConfig::unordered` or `SessionBuilder::unordered`, each symbol or message is delivered as soon as it is there, so a lost one delays only itself. For datagrams, games and other data whose parts are useful on their own. The sender and the packets are the same as with ordered delivery, which is the default.
- Sending goes on when the network is down for a moment or a queue of the system is full: a packet that cannot be sent then is lost like any other, and repaired. `FecSender::unsent` counts them. It is an error only if nothing could ever be sent, or for a reason that will not pass; `delp::transport::is_temporary` tells which.
- `HybridFecRate`: redundancy sized by the measured loss, plus repair for what the receiver reports missing, with an allowance for repair packets that get lost too. Use it with a window that covers more than one round trip.
- `HybridFecRate::max_overhead` / `SessionBuilder::max_overhead`: a limit on that redundancy, for senders that may exceed what the link takes. Without one, and without pacing, they repair the losses that they cause and make them worse.
- Late packets are told from lost ones: where packets overtake each other, the decoder learns how late they come and only asks for repair of a symbol once it is probably lost. `FecReceiver` keeps the time by itself; a `Decoder` used directly has to be told it (`Decoder::set_time`).
- `LossAwareFeedbackPolicy`: feedback as soon as symbols go missing and often until they are recovered, rarely otherwise. `SessionBuilder::build_adaptive` sets up an async session with both.
- `FecSender::flush`: repairs the end of a stream, which no further packets would, until the receiver has acknowledged everything or a time limit passes. Closing a `SinkSender` does the same.
- `FecSender::answer_feedback`: sends repair as soon as the receiver asks for it, while the application waits for the next symbol to send. Otherwise repair goes along with that symbol. `Encoder::generate_repair` is the same without the transport.
- `FecReceiver::calm_feedback_interval`: one answer to several coded packets while nothing is missing, for senders that send them of their own accord, as `delp tunnel` does. Off by default.
- `DelpSession::monitor`: what a session has sent, received, recovered and lost, for how long recovered symbols were missing, and the loss and the round trip of the link; with two links, also what each of them has carried and lost in each direction (`LinkStats`). A handle that can be read from anywhere while the halves of the session are busy in tasks of their own. `Decoder::stats` has the part about receiving without the transport, and `delp_decoder_stats` in C and `decoder.stats()` in JavaScript have it, too. `RecoveryTimes` tells how long the slowest ones took: the time within which 99 % were recovered, or how many were within a given time.
- `FecSender::pacing`: congestion control for the async transport. Measures the link's bandwidth and round-trip time and sends no faster than it can take. Off by default. `delp::pace::PacedPath` does the same for applications with their own I/O, also without the standard library. It is told the time as a `Duration`, as `Decoder` is. With several receivers of the same packets, the way to each is measured by itself and the slowest one sets the pace; `PacedGroup` is the one for them. `FecSender::min_rate` leaves out receivers whose links take fewer packets per second than given, for as long as that is so, instead of slowing down all others.
- `SessionBuilder::connect`: a handshake in which each end announces its symbol size, field and window, so that the two need not be configured alike. Repeated until both ends know that it worked. Not authenticated without a key.
- `SessionBuilder::accept` (feature `secure`): the same for an end that does not know where the other one is, for example behind a NAT. Takes the first peer that has the key.
- `SessionBuilder::listen` (feature `secure`): the same for any number of peers over one socket. `Listener::accept` returns a session for each. A task in the background reads the socket and sorts the datagrams by the address they come from, or by whose key opens them if that is new. When it falls behind, each session decrypts its own in a task of its own, so that many busy peers use several cores. A peer that starts over from the same address gets a new session at once, and its old one ends.
- `SessionBuilder::key` (feature `secure`): encrypts and authenticates sessions set up with `connect`, using a 32-byte key both ends share. ChaCha20-Poly1305 with fresh keys for each session and direction (X25519 and HKDF-SHA256), and protection against repeated packets; 28 bytes per packet. The primitives come from the RustCrypto crates, the way they are combined is delp's own and has not been reviewed. Whoever gets the key can pose as either end from then on, but cannot decrypt sessions recorded earlier (forward secrecy).
- Sessions with a key, and `SecureSocket`, survive a change of address: they go on with wherever the latest genuine packet came from. Someone who can delay packets on the way can direct the answers to another address by that, but only until the next packet arrives, and cannot read them. No change to the wire format; only the end whose peer moves needs this version.
- Two links at once: with `DelpSession::add_link`, a session with a key also uses a second link, for example a mobile network next to Wi-Fi, and goes on when either fails. The other end needs no setup, only this version. By default symbols take one link until it loses something or falls silent, which takes hardly more packets than one link; `Spread::Balance` lets them take turns while both links are good, which leaves fewer of them late in most cases, and `Spread::Duplicate` sends everything over both. `DelpSession::second_link` adds or replaces the second link while the session is running, for interfaces that come and go. A link that has failed in one direction only is left out by both ends, if both have this version. Both ends send a small packet over each link every half second, and sooner after a loss. It does not add up the bandwidths. `delp::links::TwoLinks` makes the same choice for applications with their own I/O. Not tested on real networks yet.
- `SecureSocket` (feature `secure`): the same protection for applications with their own protocol, as datagrams between two ends of which one may wait to be called.
- `FecSender::send_message` / `FecReceiver::recv_message`: messages of any length (up to 16 MiB by default) on top of the fixed-size symbols, at a cost of two bytes per symbol plus padding, which `trim` keeps off the network. A symbol that is lost for good costs only the message it belongs to. `delp::message` offers the same without the transport.
- `FecSender::send_messages`: several short messages in one symbol, for those that are there at the same time. Saves packets and their headers, but a lost packet delays all messages in it. Versions before this one only see the first message in a symbol; `connect` finds out and then sends each in a symbol of its own. `delp_encoder_send_messages` in C and `sendMessages` in JavaScript do the same, but without a handshake it is up to you to know what the other end can read.
- Short packets for short data: with `EncoderConfig::trim` or `SessionBuilder::trim`, zeros at the end of a symbol are left out of its packets, so a short message takes little more bandwidth than its own length. A repair packet is as long as the longest symbol it covers. Off by default, for two reasons: versions before this one drop such packets (`connect` finds out and then sends full ones), and the length of a packet tells the length of the data in it, even if it is encrypted.
- One sender, several receivers of the same packets, as with multicast: `AllAckPolicy` keeps a symbol until all of them have it, and `HybridFecRate` sends as much as the one that needs most. A coded packet repairs a different loss at each of them. In simulation, 16 receivers that each lose 10 % independently took 24.5 % more packets than symbols, all of them together, against 18.7 % for one alone. The encoder tells them apart by the ID given to `Encoder::handle_feedback`; `FecSender` uses their addresses, so its destination may be a multicast group. Call `Encoder::expect_receivers` with their number before the first symbol: the encoder only knows of a receiver once it has heard from it, and otherwise drops symbols that one of them still lacks. Pacing, too, then waits with raising the rate until it has heard from all, or some do not seem to come. A receiver that stays silent while others report is forgotten after four windows of symbols. If the window can fill up (`BackpressureMode::Reject`), nothing more is sent then, so one that has left would hold up the others for good. `FecSender::forget_silent_after` removes one that has not answered for a given time while others have (`delp::silence::Silence` does this for applications with their own I/O); without it, the application has to call `Encoder::remove_receiver`. Every receiver sends feedback of its own. `DecoderConfigBuilder::gather_feedback` lets them wait for a random time and report only what is still missing then: with waits of up to 10 ms and `LossAwareFeedbackPolicy::new(32, 32)`, those 16 receivers sent 0.7 feedback packets per symbol in all instead of 2.1, while symbols later than 100 ms went from 0.008 % to 0.010 %. Not solved yet: the transport has no key for a group and has not been tried on a real multicast network, and `SessionBuilder` is for two ends only. A receiver that joins later, or is started again, should set `DecoderConfigBuilder::join_late`: it then begins with the first symbol that arrives. Otherwise all that was sent before counts as lost, and is repaired for everyone.
- Optional async UDP transport built on `tokio::net::UdpSocket`, with `Stream` and `Sink` impls.
- Backpressure flow control — the encoder can return `WindowFull` to the caller instead of evicting unacknowledged symbols.

Three extensions on top of the standard sliding-window construction:

- **Generation rotation.** Cauchy GF(2⁸) admits 128 distinct coded IDs per cycle because the y-point set has 128 disjoint values. delp adds a one-byte generation field to the encoding vector. The y-point assignment rotates by `(coded_id + gen·K) mod cycle` with `K` coprime to the cycle, so a coded ID that comes round again uses a different row than in the previous cycle and the session never has to be reset. The field has 128 distinct rows for any one position of the window, which is as many as a window of at most 128 symbols can use; a long session keeps getting useful rows because its window moves on. The wire change is backward compatible: when generation is zero the encoding vector is byte-identical to the base format.
- **Compact ID lists.** A coded packet lists the symbols it covers. Once some of them were acknowledged out of order the list has gaps, and with 16 bits for each it took up to 500 bytes. delp stores the lengths of runs and gaps in as few bits as each needs, which takes up to about 160. Receivers announce in their feedback that they know the format; others get the lists as before.
- **Adaptive Loss-Targeted Coding.** A coded packet does not have to cover the entire window. The encoder exposes three subset selectors: an explicit list of source IDs, the most-recent N symbols, or the IDs that a specific receiver has not yet acknowledged. Smaller covers translate directly into fewer GF multiplications at the encoder, sparser rows at the decoder, and (under Cauchy, where the coefficient list is sent explicitly) shorter packets on the wire. A reserved header bit marks packets that do not reach back to the start of the window, so the receiver does not mistake a small cover for a window that has moved on.

## C interface

`delp-capi` builds a static and a shared library with a C interface to the codec and to messages of any length. It does no I/O: your program sends and receives the packets and passes in the time. With `pacing` set in the configuration, the encoder holds packets back so that they do not overflow the queue of a slow link, and says when to ask for the next one. One encoder can serve several receivers: `delp_encoder_feedback_from` tells it whose feedback it gets, `forget_silent_after_us` and `min_rate` in the configuration keep one that has left or is too slow from holding up the others, and `delp_encoder_receiver_state` tells which ones that concerns. The transport with its handshake and encryption is not included.

    cargo build --release -p delp-capi
    cc -Idelp-capi/include delp-capi/examples/lossy.c target/release/libdelp_c.a -lm -lpthread -ldl -o lossy

[delp.h](delp-capi/include/delp.h) documents the functions, and [lossy.c](delp-capi/examples/lossy.c) shows a complete sender and receiver. The interface may still change.

## JavaScript

`delp-js` is the same for browsers and Node.js, compiled to WebAssembly: the codec, messages and pacing, without any I/O. Packets can go over whatever keeps their boundaries, such as WebRTC data channels that are neither ordered nor reliable, WebTransport datagrams, or UDP sockets in Node.js. It is not on npm yet. To build it (needs `rustup target add wasm32-unknown-unknown`):

    cd delp-js && ./build.sh

For a WebRTC data channel created with `{ ordered: false, maxRetransmits: 0 }`:

```js
import { load } from "./delp.mjs";

const { Encoder, Decoder } = await load(fetch("delp.wasm"));

channel.binaryType = "arraybuffer"; // at both ends

// Sender
const encoder = new Encoder({ symbolSize: 1100 });
function flush() {
  for (let packet; (packet = encoder.pollPacket(performance.now())); ) channel.send(packet);
}
encoder.sendMessage(new TextEncoder().encode("hello"));
flush();
channel.onmessage = ({ data }) => encoder.feedback(data, performance.now());
// Repairs the end, when nothing else follows.
setInterval(() => { encoder.repair(); flush(); }, 20);

// Receiver
const decoder = new Decoder({ symbolSize: 1100 });
let timer;
function answer() {
  for (let packet; (packet = decoder.pollFeedback()); ) channel.send(packet);
  for (let message; (message = decoder.pollMessage()); ) console.log(message);
  const at = decoder.nextTimeout();
  clearTimeout(timer);
  if (at !== null) timer = setTimeout(() => { decoder.timeout(performance.now()); answer(); }, at - performance.now());
}
channel.onmessage = ({ data }) => { decoder.receive(data, performance.now()); answer(); };
```

To serve several receivers with one encoder, send each packet to all of them, pass a number for the receiver as third argument to `feedback()`, call `expectReceivers()` before the first message and `removeReceiver()` when one leaves, or set `forgetSilentAfter` for those that leave without a word; `minRate` leaves out those that are too slow, and `receiverState()` tells which; those that come later set `joinLate`.

[delp.d.mts](delp-js/delp.d.mts) documents the interface. `delp.wasm` needs an engine with SIMD instructions; `delp-scalar.wasm` runs on others too, but encodes 1.3 to 1.8 times slower with symbols of 1024 bytes. Each has about 300 kB.

## Performance

Best of 15 runs of `delp bench --window 64` on an Apple M1 (NEON), 1024-byte symbols, one coded packet per source packet, no network. Decoding was measured while another program used the machine. Treat as orientation, not as benchmark results.

| Strategy    | Encode    | Decode, no loss | Decode, 10 % source loss |
|-------------|-----------|-----------------|--------------------------|
| Vandermonde | ~435 MB/s | ~1150 MB/s      | ~740 MB/s                |
| Cauchy      | ~400 MB/s | ~1050 MB/s      | ~960 MB/s                |

Encoding is dominated by the SIMD multiply-accumulate and scales with the window size. Decoding does work only for packets that cover a missing symbol. Use `--loss-rate` to see the effect of loss on your hardware.

## Tests

`cargo test --workspace --all-features` covers:

- Codec, wire format, and GF axioms (unit tests inside the library).
- Async UDP transport on loopback, including full-duplex sessions and backpressure.
- Property tests over random loss patterns and SIMD kernels (proptest).
- Hostile input: random and mutated datagrams, and loss combined with reordering and duplication.
- Trimmed packets against full ones, with the same losses, and a session with a peer that does not know them.
- Unordered delivery against ordered delivery of the same packets, and messages completed in every possible order.
- Regression tests for bugs fixed so far.
- Stress tests with random, bursty, and head-of-stream loss patterns.
- A 1 200-packet Cauchy session that crosses the per-cycle boundary.
- ALTC subset-coding integration tests.
- The end of a stream over a link that loses packets both ways.
- Async sessions over an emulated link that is slower than the sender.
- The numbers that sessions, decoders and tunnels report, against what a link has really lost.
- The session handshake: different parameters at either end, 40 % loss, strangers, and a peer that starts over.
- Messages of any length over lossy sessions, one by one and several in one symbol, with and without symbols that are lost for good.
- Sessions with a key against someone in between who drops, damages, repeats, reflects and forges packets, or replays a recorded session.
- Sessions whose ends change their addresses, swap them, or have recordings of theirs sent from elsewhere.
- One sender with several receivers that lose different packets, with some that leave, and with some that miss the beginning.
- Sessions over two emulated links, of which one after the other fails, or one in one direction only.
- File transfers and tunnels with the real `delp` binary, over links that lose packets.
- The JavaScript interface, in Node.js (`cd delp-js && ./build.sh && node --test`), including that the SIMD code computes the same as the portable code.
- The C interface, from C programs built with AddressSanitizer (needs a C and a C++ compiler).

Fuzz targets for the parsers, the decoder and the encoder live in `fuzz/` and need a nightly toolchain and [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz):

    cargo +nightly fuzz run decoder

## License

Apache-2.0.
