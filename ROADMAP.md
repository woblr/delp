# Roadmap

Changes to recovery behaviour are judged with `delp sim` (use `--runs 100` to compare residual loss below 0.1 %, ten runs are too few); changes to speed with `delp bench`.

## Next

1. **Pacing on shared links.** Up to four paced flows share the links in the tests evenly. On 960 random links (500–10 000 packets/s, 8–200 ms RTT, queues from 12 packets to 4 round trips, 1–8 flows, simulated) more than 20 % of the packets are dropped in 0 of 160 cases with one flow, 7 with two, 13 with three and 81 with eight: with several flows a queue that never empties hides what the round trip would be without it. Next to a modelled TCP flow a paced one gets only 1–12 % of a link with a long queue. Real networks and real TCP are untested. On a machine so busy that programs get to run up to 50 ms late, a paced sender still uses only a quarter to half of a link (simulated, below), and on links with a queue of 16 packets it loses 5 to 7 % while catching up. Only the lateness of the sender is noticed, not that of the receiver. All of that has to come before turning pacing on by default.
2. **An independent review of the encryption.** The primitives are established ones, the handshake around them is delp's own. An established protocol such as Noise would replace it, but it needs the two ends to agree on who starts.
3. **AVX-512, and faster code for other architectures.** The GFNI kernel uses 32-byte vectors; 64-byte ones need Rust 1.89 for the target feature. On aarch64 the limits between the kernels are a compromise between two CPUs (below). 32-bit ARM, RISC-V and others look up every byte in tables: the faster portable code reads 64 bits at any address, which some of them cannot do in one step, and was not measured there. CI has no guaranteed GFNI: some of its x86-64 runners have it and some do not, and the kernel is only tested on those that do.
4. **JavaScript in real browsers.** `delp-js` is only tested in Node.js, over a simulated link. Missing are a run in browsers over WebRTC or WebTransport, where timers are coarser than pacing would like, and a package on npm. Rust's own tests do not run on WebAssembly either; a test compares the SIMD code with the portable one instead.
5. **More for `delp tunnel`.** One task still reads the datagrams of all other ends, one system call each; Linux could hand over several at once (`recvmmsg`, GRO). How many a serving end takes on Linux was not measured. With 48 or more busy ends on one Mac, a sending socket sometimes failed with `EPIPE`, which ended its session; the cause is not known. It did not happen again in three runs of 8 s on macOS 13.0 with 48 to 80 tunnels and 14 000 to 38 000 datagrams per second, nor with plain sockets that several threads share, so nothing was changed. With 10 datagrams per second, filling gaps between them made no clear difference, and each takes about 3.7 packets. Real VPNs, games and links are untested; `--stats-secs` now shows how the tunnel does on them.
6. **Two links in real networks.** Sessions and `delp tunnel` can use two links (below), but only emulated ones were tried; `--stats-secs` shows what each link loses. It still takes about half a second to notice that a link has failed in one direction only: a symbol has to be missed first, then an answer, and then two more. After an outage, `--max-overhead` also slows down the repair of what it cost: with 2 instead of 0.5, the p99 latency went from 601 to 376 ms where the links failed in turn (one run). Pacing measures two links as if they were one. `Spread::Balance` left fewer symbols late than the default in most simulations and all emulated links (below); before it becomes the default it should be tried on real links, whose delays vary more. Next to a much slower link it sends twice as many repair packets as `Switch`, mostly because it prefers the faster one even where that loses more (below). If a session of the tunnel began over the second link, that one's socket is not opened anew when its address changes. On macOS and Windows a link has to be given by its address, not by the name of its interface.
7. **Many receivers.** The codec serves them (below), the rest does not yet. With `gather_feedback` 16 receivers that lose 10 % still send 0.7 feedback packets per symbol in all, and 64 that lose 5 % send 1.8; it is off by default. What `FecReceiver` answers to a coded packet still comes after a fixed time and not a random one. With `expect_receivers` nothing is lost at the beginning, but the sender has to know how many there are. Pacing follows the slowest receiver (below) unless there is a minimum rate; nothing tells a receiver that it is left out, but the sending application can find out and do so. In JavaScript several receivers were only tried in a small simulation. `forget_silent_after` (below) is off by default and does not count receivers that were expected but never heard from. Real multicast networks are untested. There is no encryption for groups.

## Done

- Network simulator, and CI checks against it: `recovery_does_not_regress` fails when a few fixed scenarios lose more symbols or take longer, `slow_link_is_not_flooded` when a file transfer floods a 10 Mbit/s bottleneck.
- Late recovery of evicted symbols. With 10 % loss in bursts of 5, FEC 1:2 and a window of 64, residual loss went from 0.28 % to 0.019 % with the same packets. The maximum delivery latency went from 111 to 182 ms.
- `HybridFecRate` and `LossAwareFeedbackPolicy`. Over a million symbols with 10 % loss in bursts of 5 and a window of 128: 0.005 % residual loss and a p99 latency of 153 ms at 22 % overhead, against 0.35 % and 626 ms for a fixed 1:5 at 20 %.
- Flow control and repair in `delp send`. A transfer completes at any loss rate as long as some packets get through both ways. A 5 MB file at 40 % loss used to fail every time.
- Windows of up to 2040 symbols, with no change to the wire format. A 5 MB file over a 200 ms round trip with 2 % loss takes 1.4 s instead of 8.7 s with `--window 1024`.
- Congestion control in `delp send`. On an emulated 10 Mbit/s link with a 16-packet queue, packets dropped by the queue went from 55 % to 14 %, and a 3 MB file takes 3.1 s instead of 4.8 s. On 50 Mbit/s with a 50 ms round trip, link use went from 32 % to 78 %.
- Deadline-aware delivery (`max_wait`). With 10 % loss in bursts of 5, a 25 ms one-way delay, a window of 128 and FEC 1:4, 5.3 % of the symbols were lost or came later than 150 ms after being sent; with a `max_wait` of 125 ms it is 1.7 %, with the same packets. With `HybridFecRate` it went from 0.91 % to 0.37 %. The limit should be about the playout delay minus the one-way delay: at 100 ms the gain is smaller, and at 5 % loss there is none.
- `HybridFecRate` allows for the loss of its own repair packets. A 25 ms one-way delay, bursts of 5, a window of 128 and a `max_wait` of 125 ms, a million symbols each; symbols lost or later than 150 ms, and overhead:

  | Loss | Before, margin 1.5 | Before, margin 2 | Now, margin 1.25 (default) | Now, margin 1.5 |
  |---|---|---|---|---|
  | 2 % | 0.029 %, 5.1 % | 0.022 %, 5.9 % | 0.017 %, 5.2 % | 0.015 %, 5.6 % |
  | 5 % | 0.13 %, 11.8 % | 0.083 %, 14.1 % | 0.086 %, 12.0 % | 0.063 %, 13.2 % |
  | 10 % | 0.37 %, 22.1 % | 0.15 %, 26.5 % | 0.20 %, 23.0 % | 0.14 %, 25.1 % |
  | 20 % | 1.18 %, 40.9 % | 0.36 %, 49.4 % | 0.57 %, 43.1 % | 0.31 %, 47.1 % |

  Without a deadline there is nothing to gain in residual loss. `delp send` does without the allowance: at 30 % loss it cost 43 % more coded packets and made a 20 MB file no faster.
- `SessionBuilder::build_adaptive`, for `HybridFecRate` and `LossAwareFeedbackPolicy` without assembling the encoder and decoder by hand. `build` keeps its constant rate: the adaptive one depends on the application processing feedback while it sends.
- `FecSender::pacing`: the congestion control of `delp send` for the async transport. 3 s worth of 1000-byte symbols through a `SinkSender` with `HybridFecRate`; time, and packets dropped by the link's queue:

  | Link, window | Without | With pacing |
  |---|---|---|
  | 1200 packets/s, 50 ms RTT, queue 64, window 128 | 3.4 s, 22 % | 3.2 s, 0 % |
  | same, queue 16 | 5.4 s, 50 % | 3.6 s, 9 % |
  | same, queue 16, 10 % loss each way | 9.1 s, 50 % | 4.2 s, 9 % |
  | same, queue 64, window 1024 | stalls | 3.2 s, 2 % |
  | 6000 packets/s, 50 ms RTT, queue 300, window 1024 | stalls | 3.4 s, 1 % |
  | 250 packets/s, 50 ms RTT, queue 32, window 128 | 3.5 s, 71 % | 3.5 s, 9 % |
- Pacing that tells congestion from other loss by sending at half the speed for a moment. Before, a sender alone on a link with a short queue (6000 packets/s, 20 ms RTT, queue 60) lost half its packets for good once it had forgotten the round-trip time without a queue. Simulated for 60 s, packets dropped by the queue:

  | Link | 1 flow | 2 flows | 4 flows |
  |---|---|---|---|
  | 6000/s, 20 ms, queue 60 | 50 % → 0 % | 51 % → 1 % | 72 % → 2 % |
  | 1200/s, 50 ms, queue 16 | 1 % → 1 % | 2 % → 2 % | 58 % → 4 % |

  Over a link with random loss a 3 s transfer takes 4–8 % longer.
- Encryption and authentication with a shared key (`SessionBuilder::key` and `SecureSocket`, feature `secure`; `--key-file` of `delp send` and `delp recv`), with forward secrecy (X25519).
- Messages of any length (`send_message` / `recv_message`). Each starts in a symbol of its own, which wastes the rest of the last symbol but keeps a lost symbol from damaging a second message.
- Session handshake (`SessionBuilder::connect`). Each end announces what it sends and the decoder at the other end follows, so there is nothing to negotiate. A new session does not connect to an old one at the other end, whose decoder would take its symbols for repetitions.
- `FecSender::flush` repairs the end of a stream, and `FecReceiver` answers a coded packet within 10 ms even if the feedback policy stays silent. 1500 streams each with `build_adaptive`, one symbol per ms, over an emulated 25 ms one-way delay with the loss below in both directions (500 streams for "no repair"). "Loop" is `send_coded` every 20 ms until the window is empty, which was the only way before. Latency is from the last `send_source` to the delivery of the last symbol:

  | Loss, burst, symbols | Incomplete, no repair | p99, loop | p99, `flush` | Packets, loop | Packets, `flush` |
  |---|---|---|---|---|---|
  | 0 %, –, 20 | 0 % | 28 ms | 26 ms | 24.1 | 22.3 |
  | 2 %, 2, 20 | 17 % | 90 ms | 82 ms | 24.3 | 24.2 |
  | 10 %, 1, 20 | 92 % | 91 ms | 78 ms | 26.5 | 27.1 |
  | 10 %, 5, 20 | 34 % | 383 ms | 485 ms | 26.6 | 27.5 |
  | 30 %, 3, 20 | 95 % | 514 ms | 373 ms | 33.4 | 40.1 |
  | 2 %, 2, 200 | 18 % | 91 ms | 76 ms | 225.9 | 223.4 |
  | 10 %, 1, 200 | 44 % | 58 ms | 70 ms | 251.1 | 249.7 |
  | 10 %, 5, 200 | 37 % | 371 ms | 218 ms | 258.5 | 260.2 |
  | 30 %, 3, 200 | 67 % | 436 ms | 260 ms | 335.9 | 337.2 |

  Both completed every stream. A `flush` only starts sending at intervals after a round trip if no loss was reported, which saves packets on a clean link. That is probably also why it is slower for short streams with bursts of 5, but this was not tested separately.
- `HybridFecRate` sends half of the repair packets that are still needed with each symbol, 2 to 8, instead of 2. In 18 simulated scenarios (2–30 % loss, bursts of 1–20, windows of 64–512) 24 % fewer symbols were lost or late (geometric mean), at 0.5 points more overhead. Up to 32 at a time was no better.
- C interface to the codec and to messages (`delp-capi`).
- Pacing in the C interface, and `PacedPath` for Rust programs with their own I/O. 3 s worth of 200-byte symbols over a simulated link (`delp-capi/tests/pacing.c`); time, and packets dropped by the link's queue:

  | Link, window | Without | With pacing |
  |---|---|---|
  | 1200 packets/s, 50 ms RTT, queue 64, window 128 | 3.4 s, 25 % | 3.2 s, 0 % |
  | same, queue 16 | 5.3 s, 62 % | 3.6 s, 7 % |
  | same, queue 16, 10 % loss each way | 6.5 s, 58 % | 4.1 s, 5 % |
  | same, queue 64, window 1024 | 33.0 s, 74 % | 3.3 s, 1 % |
  | 6000 packets/s, 50 ms RTT, queue 300, window 1024 | 26.5 s, 62 % | 3.4 s, 0 % |
  | 250 packets/s, 50 ms RTT, queue 32, window 128 | 4.5 s, 67 % | 3.5 s, 7 % |
- Pacing no longer slows down streams that need little of the link. The receiver often reports a packet only when later ones arrive; with few packets that passed for a queue, and slowing down made it worse. A sender that had nothing to send within the last second may now send 10 packets per round trip whatever was measured. Mean latency of 1000 symbols over a 1200 packets/s link with a 25 ms one-way delay, 20 runs each:

  | Symbol every, loss each way | Without pacing | Pacing before | Pacing now |
  |---|---|---|---|
  | 10 ms, 5 % | 34.8 ms | 141.5 ms | 34.7 ms |
  | 10 ms, 20 % | 42.8 ms | 169.8 ms | 43.0 ms |
  | 30 ms, 5 % | 27.0 ms | 75.8 ms | 27.0 ms |
  | 30 ms, 10 % | 28.2 ms | 3252 ms | 28.2 ms |
  | 2 ms, 10 % | 36.8 ms | 56.0 ms | 56.2 ms |

  The last one needs close to half of the link or more, and is not better yet. Senders that always have data are not affected: on 40 random links with one, two, three or eight of them, use and drops are exactly the same as before.
- GF(2⁴) with windows of more than a few symbols. Its Vandermonde coefficients repeat every 15 IDs, so a burst of 15 or more could not be repaired by any number of packets. Each group of 15 symbols now also has a pseudorandom factor per packet, which both ends compute, so packets are as long as before. A million symbols each, 25 ms one-way delay; residual loss and p99 latency:

  | Loss, burst, FEC, window | Before | Now | GF(2⁸) |
  |---|---|---|---|
  | 2 %, 1, 1:10, 32 | 0.0052 %, 40 ms | 0.0055 %, 41 ms | 0.0035 %, 40 ms |
  | 10 %, 3, 1:2, 12 | 1.93 %, 38 ms | 1.94 %, 38 ms | 1.84 %, 38 ms |
  | 10 %, 5, 1:2, 64 | 0.032 %, 91 ms | 0.021 %, 79 ms | 0.021 %, 78 ms |
  | 10 %, 5, 1:4, 128 | 3.5 %, 2078 ms | 0.018 %, 303 ms | 0.017 %, 300 ms |
  | 20 %, 20, 1:2, 128 | 8.8 %, 1552 ms | 1.96 %, 503 ms | 1.96 %, 499 ms |
  | 10 %, 5, `HybridFecRate`, 128 | 6.4 %, 2154 ms | 0.005 %, 130 ms | 0.007 %, 129 ms |

  GF(2⁸) remains the default. Packets are as long with it, and encoding one over eight 64-byte symbols takes 0.85 µs instead of 0.79 µs.
- Faster sums over many symbols on aarch64. Products over GF(2⁸) are computed with carry-less multiplication and added up unreduced, with `eor3` where the CPU has it, and reduced once at the end. `delp bench` on an Apple M1, best of 15 interleaved runs, MB/s:

  | Window, symbol size, loss | Encode | Decode |
  |---|---|---|
  | 8, 1024, 0 % | 1153 → 1167 | 1586 → 1603 |
  | 64, 1024, 0 % | 343 → 437 | 608 → 615 |
  | 64, 1024, 10 % | 336 → 435 | 502 → 535 |
  | 64, 1024, 30 % | 340 → 431 | 376 → 418 |
  | 256, 1024, 10 % | 78 → 111 | 127 → 136 |
  | 64, 64, 0 % | 54 → 67 | 36 → 35 |

  On a Neoverse N2 the sum alone is as fast as before with 8 symbols of 1200 bytes and 12 % faster with 64 (16.0 instead of 14.2 GiB/s). With fewer than 8 the table lookups are kept, which are faster there on the M1.
- Faster sums over many symbols on x86-64, for both fields: the result is loaded and stored once per 32 symbols instead of once per symbol, and with GFNI one instruction multiplies 32 bytes. And a faster decoder everywhere: it looked up every symbol a coded packet covers in a tree, twice, even when nothing was missing; now it walks along the tree. `delp bench`, 1024-byte symbols unless noted, best of 15 interleaved runs, MB/s (one CI runner each for x86-64):

  | Window, loss | GFNI, encode | GFNI, decode | AVX2, encode | AVX2, decode | M1, decode |
  |---|---|---|---|---|---|
  | 8, 0 % | 991 → 1143 | 1709 → 2227 | 595 → 621 | 1210 → 1446 | 1213 → 1563 |
  | 64, 0 % | 328 → 512 | 593 → 1628 | 248 → 272 | 500 → 1075 | 467 → 1153 |
  | 64, 10 % | 328 → 510 | 500 → 1281 | 251 → 270 | 424 → 807 | 354 → 740 |
  | 64, 30 % | 332 → 510 | 387 → 940 | 242 → 272 | 325 → 583 | 301 → 587 |
  | 256, 10 % | 108 → 189 | 139 → 578 | 69 → 84 | 122 → 347 | 117 → 414 |
  | 64, 0 %, 64 bytes | 71 → 87 | 40 → 123 | 49 → 58 | 36 → 88 | 26 → 67 |

  Another program was using the M1 at the time. A single symbol keeps the old AVX2 kernel, which is 13 % faster for that.
- JavaScript interface (`delp-js`): the C interface compiled to WebAssembly, with no dependencies in the module. `Pacer` and `PacedPath` take the time as a `Duration` instead of an `Instant`, which cannot be had there, so pacing also works without the standard library now; what the simulations in their tests print is exactly the same as before. A kernel for WebAssembly's SIMD instructions makes the codec faster than the portable code. Node.js 22 on an Apple M1, `node bench.mjs`, best of 5 interleaved runs, one coded packet per symbol, MB/s without and with it:

  | Window, symbol size, loss | Encode | Decode |
  |---|---|---|
  | 8, 1024, 0 % | 141 → 475 | 548 → 560 |
  | 64, 1024, 0 % | 22 → 204 | 462 → 495 |
  | 64, 1024, 10 % | 22 → 211 | 154 → 401 |
  | 64, 1024, 30 % | 22 → 209 | 66 → 290 |
  | 64, 64, 0 % | 14 → 32 | 36 → 37 |

  Three later runs, with other programs using the machine, were slower overall, but encoding with a window of 64 and 1024-byte symbols always gained about a factor of 9.
- Unordered delivery (`unordered`), for symbols, messages, C and JavaScript. A lost symbol no longer holds up those after it. `HybridFecRate` with a margin of 1.25 unless noted, a window of 128, a 25 ms one-way delay, one symbol per ms, a million symbols each. The packets sent and the residual loss are exactly the same in both cases:

  | Loss, burst | Mean latency | p99 latency | Later than 60 ms or lost |
  |---|---|---|---|
  | 1 %, 1 | 29.1 → 25.3 ms | 71 → 25 ms | 3.24 % → 0.35 % |
  | 5 %, 3 | 36.3 → 27.3 ms | 109 → 83 ms | 13.3 % → 3.4 % |
  | 10 %, 5 | 40.5 → 29.9 ms | 129 → 106 ms | 18.3 % → 6.8 % |
  | 20 %, 5 | 45.8 → 33.7 ms | 148 → 129 ms | 23.5 % → 10.7 % |
  | 5 %, 3, FEC 1:4, one symbol per 5 ms | 41.2 → 30.7 ms | 290 → 205 ms | 11.8 % → 3.8 % |

  The longest latency stays the same: it is that of the last symbol to be recovered.
- Packets without padding (`trim`), for symbols, messages, sessions, C and JavaScript. Zeros at the end of a symbol are left out and the decoder adds them again. Symbols of 1200 bytes with uniformly distributed amounts of data, `HybridFecRate`, a window of 128, bursts of 2 and 5, 50 000 symbols each; bytes sent per symbol, delp's headers and repair included:

  | Data, loss | Full packets | Trimmed |
  |---|---|---|
  | 60–200 bytes, 2 % | 1271 | 149 |
  | 60–200 bytes, 10 % | 1485 | 188 |
  | 20–1200 bytes, 2 % | 1271 | 677 |
  | 20–1200 bytes, 10 % | 1485 | 889 |

  Packet counts, losses and latencies are the same. Symbols of 200 bytes, just large enough for the first kind of data, take 258 bytes in full packets at 10 % loss and 187 trimmed. Off by default, as earlier versions drop such packets and their length gives away that of the data.

  Encoding also stops where the data of all covered symbols ends, with or without `trim`. A symbol of 1200 bytes and a coded packet over a window of 64, on an Apple M1 that was also used by other programs, best of 25 interleaved runs: 2.81 → 1.26 µs with 100 bytes of data, 2.93 → 1.99 µs with 600, and 2.85 → 2.86 µs with 1200. Decoding is as fast as before; adding the zeros again costs up to 0.1 µs per symbol.
- A UDP tunnel in the CLI (`delp tunnel`), with `SessionBuilder::accept` for an end that does not know the other's address. Through an emulated link with a 25 ms one-way delay, 40 s each, both directions lossy; datagrams lost, those lost or later than 100 ms, p99 latency, and packets sent per datagram (acknowledgements included, IP and UDP headers and encryption in the bytes):

  | Datagrams, loss, burst | Lost, direct | Lost, tunnel | Late or lost, tunnel | p99, tunnel | Packets | Bytes per datagram |
  |---|---|---|---|---|---|---|
  | 400/s of 1200 bytes, 2 %, 2 | 1.94 % | 0 % | 0.16 % | 83 ms | 1.05 | 1228 → 1334 |
  | 400/s of 1200 bytes, 10 %, 3 | 10.05 % | 0 % | 1.62 % | 110 ms | 1.27 | 1228 → 1609 |
  | 400/s of 1200 bytes, 20 %, 3 | 20.13 % | 0 % | 3.82 % | 146 ms | 1.47 | 1228 → 1862 |
  | 60/s of 100 bytes, 10 %, 3 | 10.17 % | 0 % | 9.12 % | 326 ms | 1.32 | 128 → 226 |
  | 10/s of 100 bytes, 10 %, 3 | 14.00 % (of 450) | 0 % | 6.00 % | 277 ms | 4.92 | 128 → 857 |

  The median latency is that of the link. With 10 datagrams per second each one is a stream of its own, whose end is repaired until it is acknowledged.

  These were measured with a window of 256. The default is 1024, with the same results within the variation between runs, because of busy machines: with 6 other busy processes on 8 cores, 4 of 12 test runs at 20 % loss lost datagrams for good with 256, up to a quarter of them, as symbols left the window before the feedback on them was read. With 1024 none of 12 did.
- `HybridFecRate::max_overhead`, which the tunnel sets to 0.5. 400 datagrams per second over a link that takes 300 packets per second, with a queue of 50; the link alone drops 25 %. Without the limit the tunnel took the losses for noise and sent 4.7 packets per datagram, or 8.2 with a window of 512, most of which were dropped, along with those of anyone else on the link. With it, it is 1.5, and 25–27 % of the datagrams are lost (three runs). Up to 20 % loss, limits of 0.5 and 1 made no measurable difference. Off by default elsewhere.
- Repair between symbols that are far apart (`FecSender::answer_feedback`, `Encoder::generate_repair`), and gaps between datagrams filled with repair packets in `delp tunnel`. Before, repair waited for the next datagram, and a loss was only noticed when a later one arrived. Real tunnels through an emulated link with a 25 ms one-way delay, 60 datagrams of 100 bytes per second, 40 s each, both directions lossy; datagrams lost or later than 100 ms, p99 latency, and bytes per datagram (acknowledgements and all headers included):

  | Loss, burst | Before | Repair at once only | Gaps filled, too |
  |---|---|---|---|
  | 2 %, 2 | 2.46 %, 141 ms, 191 | 1.71 %, 125 ms, 191 | 0.29 %, 54 ms, 437 |
  | 10 %, 3 | 10.50 %, 291 ms, 256 | 8.92 %, 309 ms, 262 | 2.62 %, 127 ms, 469 |
  | 20 %, 3 | 18.17 %, 878 ms, 302 | 17.08 %, 728 ms, 301 | 3.87 %, 142 ms, 501 |

  None were lost for good. One run each, so differences of a point or so mean little. 400 datagrams per second of 1200 bytes at 10 % loss leave no gaps: 1.69 %, 1.50 % and 1.64 %, with the same packets. In simulations with 10 % loss, 5 ms of jitter and 10 to 25 ms between symbols, repair at once alone changed the share of late symbols by between +4 and −48 %, and with gaps filled it was 59 to more than 99 % lower. The packets that fill gaps are limited to 128 kbit/s, as they could fill a slow link otherwise, and are only sent once 0.5 % loss was measured.
- Compact ID lists. Every gap in the list of symbols that a coded packet covers took 16 bits or more, so packets grew with the number of losses still to be repaired. `HybridFecRate`, a 25 ms one-way delay, 2 ms of jitter, 100 000 symbols each; bytes in front of the payload of coded packets, mean and longest. Losses, latencies and packet counts are exactly the same:

  | Loss, burst, window, symbols per ms | Before | Now |
  |---|---|---|
  | 2 %, 2, 128, 1 | 25, 44 | 20, 24 |
  | 10 %, 3, 128, 1 | 27, 76 | 21, 32 |
  | 10 %, 3, 1024, 5 | 35, 236 | 22, 76 |
  | 25 %, 1.4, 1024, 5 | 88, 524 | 29, 128 |
  | 30 %, 1.5, 1024, 5 | 124, 524 | 35, 136 |

  Real tunnels with 400 datagrams of 1200 bytes per second over an emulated link that takes 300 packets per second, with a queue of 50, one run of 20 s each: the longest packet went from 1758 to 1410 bytes, and those too long for an Ethernet frame from 26 % to none. It does not change how many datagrams such a link loses. With datagrams that fill a symbol of 1360 bytes, the longest packets on such a link still do not fit.
- Any number of sessions over one socket (`SessionBuilder::listen`), and of other ends for one `delp tunnel serve`. Release builds on an Apple M1 that other programs were using, over the loopback interface, before and after:

  | | Before | After |
  |---|---|---|
  | Ends that get answers, of 8 that connect at once | 1 | 8 |
  | From a restart of the connecting end to the first answer | 10.7 s (3 runs) | 0.06–0.07 s (6 runs) |
  | One end, 4000 datagrams of 1200 bytes per second: serving end's CPU time for each | 39–45 µs | 35–38 µs |
  | Same, as fast as the sender managed (10 000–13 000 per second): delivered | 68–83 % | 77–90 % |

  The last two are ranges of 4 interleaved runs of 2 s. The datagrams of a tunnel with one end are delivered as before otherwise. Flows stay with their ports at the service when an end connects anew; two ends whose random flow numbers are the same are only told apart by their IP addresses.
- The connecting end of `delp tunnel` does not wait for `--timeout-secs` any more when its session is dead. After a second without feedback on a coded packet (`FecSender::contact`) it tries to begin a new one while the old one goes on, and keeps whichever gets an answer first. Data from the other end is no answer: it may still come through when the way there is broken. Its flows stay with their ports at the service even if its IP address has changed: the serving end hands over a flow of the same number if its old owner has not been heard for half a second. No change to the wire format, and the serving end still does not answer packets it cannot authenticate. A program that sends datagrams to an echo service through real tunnels and a relay with a 25 ms one-way delay; time from the event to the first answer to a datagram sent after it, median and range of 4 runs:

  | Event, time between datagrams | Before | After |
  |---|---|---|
  | Serving end restarted, 20 ms | 11.15 s (11.14–11.17) | 1.36 s (1.26–1.64) |
  | Serving end restarted, 1 s | 11.70 s (11.20–12.00) | 2.70 s (2.19–2.99) |
  | NAT forgets the connecting end, 20 ms | 11.13 s (11.11–11.14) | 1.37 s (1.26–1.64) |
  | Link down for 0.5 s, 20 ms | 0.56 s | 0.56 s |
  | Link down for 3 s, 20 ms | 3.06 s | 3.06 s |

  No session was replaced without need in one run of 30 s each at 0, 20, 40 and 60 % independent loss each way and with an 800 ms one-way delay, with at most 2 % more packets, except for 7 % without loss and with a datagram every 45 ms: when no feedback comes by itself, the tunnel now asks for some. Links with long bursts of loss or changing delays were not tried.
- Fewer acknowledgements in `delp tunnel` (`FecReceiver::calm_feedback_interval`). Every repair packet that filled a gap was acknowledged by itself, even if nothing was missing. Now one acknowledgement in 50 ms does unless a symbol is missing or two coded packets arrive in a row, as they do when the sender has nothing else to send and may be waiting. No change to the wire format; only the receiving end needs it. Real tunnels over an emulated link with a 25 ms one-way delay, 100-byte datagrams one way, both directions lossy, six runs of 45 s each before and after, all at the same time (one run after the change at 20 % loss is missing: its tunnel did not connect, probably because the test program had not reserved its ports; with reserved ones 24 of 24 did); headers included:

  | Datagrams, loss, burst | Acknowledgements per datagram | Bytes per datagram, both ways | Lost or later than 100 ms |
  |---|---|---|---|
  | 60/s, 2 %, 2 | 1.00 → 0.41 | 434 → 388 | 0.12 % → 0.12 % |
  | 60/s, 10 %, 3 | 0.95 → 0.50 | 465 → 428 | 2.38 % → 2.20 % |
  | 60/s, 20 %, 3 | 0.89 → 0.60 | 499 → 478 | 4.29 % → 4.61 % |
  | 10/s, 10 %, 3 | 2.46 → 2.40 | 834 → 839 | 3.07 % → 3.00 % |

  The last column varies by a point or more between runs, so none of its differences mean anything. The machine was busy with other programs.
- Several short messages in one symbol (`FecSender::send_messages`), which `delp tunnel` uses for datagrams that wait at the same time. None is held back for it. The handshake tells whether the other end can read such symbols. Real tunnels over an emulated link with a 25 ms one-way delay, before and after at the same time; packets on the way there and bytes both ways, headers included, per datagram:

  | Datagrams, link | Packets | Bytes | Lost or later than 100 ms |
  |---|---|---|---|
  | 8 of 100 bytes every 1/60 s, no loss (2 runs) | 1.02 → 0.22–0.24 | 178 → 125–127 | 0 → 0 |
  | same, link takes 300 packets/s, queue of 50 (2 runs) | 1.62 → 0.23 | 392–394 → 125–126 | 99.5 % → 0 |
  | same, 2 % loss, 3 packets in a row (2 runs) | 1.17 → 0.34 | 207 → 215 | 0.09 % → 0.41 % |
  | same, 10 % loss, 3 packets in a row (3 runs) | 1.34 → 0.38 | 245 → 257 | 0.64 % → 2.4 % |
  | same, 10 % loss, for 10 ms at a time (2 runs) | 1.36 → 0.38 | 247 → 260 | 4.2 % → 2.2 % |
  | 4 of 600 bytes every 1/60 s, 10 % loss, 3 packets in a row (3 runs) | 1.34 → 0.82 | 912 → 939 | 2.0 % → 3.3 % |
  | same, 10 % loss, for 10 ms at a time (2 runs) | 1.36 → 0.80 | 927 → 932 | 4.7 % → 3.6 % |
  | 100 bytes, as fast as the sender managed (8 runs of 2 s) | – | – | 84–94 % → 0.2–84 % |

  So it is worse where a certain number of packets is lost in a row, as those then stand for a longer time, and better where the link is down for a certain time; `--no-sharing` turns it off. In the last row, 31–38 % of the datagrams arrived at all before and 74–100 % after. The bytes that sharing saves may be used for repair packets that fill gaps, which are longer now. Without that, 4.5 % instead of 2.5 % came late in the fourth row and 3.4 % instead of 2.6 % in the fifth (3 runs each). The machine was busy with other programs.
- A datagram that the system cannot send at the moment counts as lost (`is_temporary`, `FecSender::unsent`), in sessions, `SecureSocket`, `delp send` and `delp tunnel`. Before, one "network is unreachable" or a full queue of the network interface ended a session. It still is an error if nothing could ever be sent, as the address is probably wrong then, and during a handshake. Real tunnels over a relay with a 25 ms one-way delay, 50 datagrams of 100 bytes per second to an echo service; sending fails with ENETUNREACH for a while (an interposed `sendto` on macOS, not a real interface that goes down). Time from its end to the first answer to a datagram sent after it, and datagrams without an answer, of those sent from 1 s before to 3 s after:

  | Sending fails for, at | Before | After |
  |---|---|---|
  | 20 ms, both ends (4 runs) | 1.10 s, 55 of 201 | 0.06 s, 0 |
  | 0.5 s, both ends (4 runs) | 0.62 s, 55 of 225 | 0.06 s, 0 |
  | 3 s, both ends (4 runs) | 0.12 s, 155 of 350 | 0.06 s, 0 |
  | 20 ms, connecting end (5 runs) | 1.10 s, 55 of 201 | 0.06 s, 0 |
  | 20 ms, serving end (5 runs) | 1.32–1.36 s, 65–67 of 201; once more than 5 s, 152 | 0.06 s, 0 |
  | 0.5 s, serving end (5 runs) | 0.84–0.87 s, 65–66 of 225; once more than 5 s, 176 | 0.06 s, 0 |

  Those sent meanwhile come late, but they come: the window still holds them. The machine was busy with other programs.
- Late symbols are told from lost ones. Every symbol that a later one overtook used to be reported as missing at once and was repaired, also on links that lose nothing. Now the decoder measures how late overtaken symbols come, and takes one for lost once it is no longer 16 times more likely that it still comes. No change to the wire format; only the receiving end needs it, and it has to know the time. `delp sim`, `HybridFecRate`, `LossAwareFeedbackPolicy`, unordered, repair at once, a window of 256, a 25 ms one-way delay plus up to the jitter given, 200 000 symbols each, one per ms unless noted:

  | Loss, burst, jitter | Overhead | Feedback per symbol | p99 latency | Lost or later than 100 ms |
  |---|---|---|---|---|
  | 0 %, –, 5 ms | 6.7 % → 2.9 % | 27 % → 4 % | 30 → 30 ms | 0 → 0 |
  | 0 %, –, 20 ms | 16.6 % → 2.9 % | 37 % → 4 % | 45 → 45 ms | 0 → 0 |
  | 0 %, –, 30 ms, one per 16 ms, gaps filled | 10.4 % → 4.5 % | 11 % → 4 % | 55 → 55 ms | 0 → 0 |
  | 0.1 %, 1.1, 20 ms | 16.8 % → 3.8 % | 37 % → 6 % | 45 → 45 ms | 0 → 0.011 % |
  | 0.5 %, 1.5, 10 ms | 11.5 % → 5.5 % | 34 % → 10 % | 35 → 35 ms | 0 → 0.013 % |
  | 2 %, 2, 10 ms | 12.9 % → 10.0 % | 34 % → 25 % | 53 → 61 ms | 0.014 % → 0.076 % |
  | 5 %, 3, 10 ms | 19.0 % → 18.9 % | 34 % → 34 % | 89 → 90 ms | 0.27 % → 0.31 % |

  So at 2 % loss it costs some latency: the repair nobody needed also made up for real losses. Those who want that can raise `margin`. With ordered delivery, where a lost symbol holds up others, it shows sooner: at 0.5 % loss in bursts of 1.5, 10 ms of jitter, a 20 ms delay and a window of 128, the p99 latency went from 41–45 to 58–67 ms (four sets of seeds), against 55–58 ms on the same link without jitter, while the overhead went from 12.7 % to 6.1 %. Without jitter the results are exactly the same as before. Real tunnels over a relay with a 25 ms one-way delay plus jitter, before and after at the same time, two runs of 15 s each; the datagrams that came later than 100 ms (0.3 to 1.2 %) do not differ by more than between runs, and none were lost:

  | Datagrams, loss, jitter | Packets there | Acknowledgements | Bytes both ways, headers included, per datagram |
  |---|---|---|---|
  | 400/s of 1200 bytes, 0 %, 10 ms | 1.13–1.18 → 1.04 | 0.28–0.29 → 0.06 | 1459–1514 → 1326–1328 |
  | same, 0.5 % | 1.16–1.20 → 1.10 | 0.28–0.29 → 0.12–0.13 | 1501–1542 → 1403–1408 |
  | same, 5 % | 1.23–1.26 → 1.23–1.27 | 0.30–0.31 → 0.31–0.32 | 1579–1625 → 1586–1635 |
  | 60/s of 100 bytes, 0 %, 40 ms | 1.14–1.15 → 1.05–1.07 | 0.29–0.31 → 0.12–0.15 | 222–230 → 189–200 |

  `delp send` gets about half as many acknowledgements over such a link without loss; its transfer times vary too much to tell a difference.
- Several short messages in one symbol from C and JavaScript, too (`delp_encoder_send_messages`, `sendMessages`). It takes all of them or none. There is no handshake, so the application has to know that the other end can read them, as with `trim`. The JavaScript interface over a simulated link, symbols of 1200 bytes, `trim`, unordered delivery, a window of 256, a 25 ms one-way delay, 8 messages of 100 bytes every 1/60 s for 10 minutes (288 000 messages, one run each), losses in both directions; one `sendMessage` for each against one `sendMessages`, per message, bytes both ways and with IP and UDP headers:

  | Link | Packets there | Bytes | Later than 100 ms | p99 latency |
  |---|---|---|---|---|
  | No loss | 1.02 → 0.13 | 143 → 109 | 0 → 0 | 25 → 25 ms |
  | 2 % loss, 2 packets in a row | 1.05 → 0.13 | 151 → 113 | 0.12 % → 1.15 % | 75 → 109 ms |
  | 10 % loss, 3 packets in a row | 1.24 → 0.16 | 185 → 139 | 1.2 % → 7.3 % | 109 → 242 ms |
  | 10 % loss, for 10 ms at a time | 1.26 → 0.17 | 186 → 145 | 4.4 % → 3.5 % | 159 → 158 ms |

  None were lost for good. As in `delp tunnel`, it is worse where a certain number of packets is lost in a row and better where the link is down for a certain time. On a link that takes 300 packets per second, with a queue of 50, all messages came within 29 ms; one by one, they need more packets than that, and 45 % were refused as the window was full. Without `trim`, 1263 → 158 bytes per message without loss.
- Sums over many symbols with few multiplications (`src/gf/grouped.rs`). Symbols whose coefficients have bits in common are added up first, and only those sums are multiplied. It replaces the table lookups in the portable code, and other kernels where it is faster. The JavaScript interface in Node.js, one coded packet per symbol, best of 8 interleaved runs, MB/s before and after; the lowest and highest of 6 CI runners with x86-64 (AMD EPYC 9V74 and 9V45, Intel Xeon 8573C) for each, and one of two with a Neoverse N2, which hardly differ:

  | Module, window, symbol size, loss | Encode, x86-64 | Decode, x86-64 | Encode, N2 | Decode, N2 |
  |---|---|---|---|---|
  | `delp-scalar`, 8, 1024, 0 % | 93–142 → 196–305 | 357–479 → 357–523 | 93 → 199 | 316 → 316 |
  | `delp-scalar`, 64, 1024, 0 % | 14–23 → 83–137 | 284–417 → 302–448 | 15 → 77 | 271 → 269 |
  | `delp-scalar`, 64, 1024, 10 % | 14–23 → 84–136 | 95–144 → 220–332 | 15 → 77 | 92 → 195 |
  | `delp-scalar`, 64, 1024, 30 % | 14–23 → 83–136 | 41–65 → 153–233 | 15 → 77 | 42 → 133 |
  | `delp-scalar`, 255, 1024, 10 % | 4–6 → 32–54 | 30–48 → 121–191 | 4 → 30 | 30 → 102 |
  | `delp-scalar`, 64, 64, 0 % | 9–14 → 15–23 | 23–34 → 23–38 | 8 → 14 | 19 → 22 |
  | `delp`, 64, 1024, 10 % | 113–198 → 115–196 | 242–379 → 242–371 | 134 → 134 | 220 → 221 |
  | `delp`, 128, 1024, 10 % | 65–118 → 89–146 | 170–292 → 208–301 | 81 → 80 | 175 → 173 |
  | `delp`, 255, 1024, 10 % | 37–68 → 54–88 | 131–210 → 145–227 | 48 → 47 | 119 → 119 |

  The modules are 18 to 28 kB larger. Sums over GF(2⁴) alone, 1200-byte symbols, on the Neoverse N2: 18.0 → 33.4 GB/s with 48 symbols, 17.8 → 35.8 with 64 and 16.8 → 36.2 with 128. With AVX2 and no GFNI, 41 → 54 GB/s with 64 and 39 → 54 with 128, on an AMD EPYC 7763, measured with an earlier version of the same code. On an Apple M1 that was busy with other programs it was about 24 → 30 with 64. All other native kernels are as fast as before.
- Sessions with a key go on when the address of an end changes. Each end answers to where the latest genuine packet came from. A listener finds the session of a packet from an unknown address by its counter, which is not encrypted, and by trying the keys of the likely ones, for a limited part of its time. No change to the wire format; only the end whose peer moves needs it. Real tunnels over a relay with a 25 ms one-way delay, datagrams of 100 bytes to an echo service, 4 runs each, before and after at the same time; a NAT gives the connecting end another port and drops what comes to the old one. Time from that to the first answer to a datagram sent after it, and datagrams without an answer, of those sent from 1 s before to 3 s after:

  | Time between datagrams, loss each way | Before | After |
  |---|---|---|
  | 20 ms, 0 % | 1.64–1.66 s, 60–61 of about 152; once more than 3 s, 115 | 0.05–0.06 s, 0 |
  | 20 ms, 5 % | 1.12 and 1.20 s, 41 and 44 of about 151; twice more than 3 s, 114 | 0.05–0.06 s, 0 |
  | 500 ms, 0 % | 1.58–1.59 s, 3 of 7 | 0.06 s, 0 |

  The connecting end did not send anything special. A real change from one network to another was not tried.
- Two links in `delp sim` (`--spread`), and losses that last for a time instead of a number of packets (`--burst-ms`), as the latter would last longer on a link that gets fewer packets. A million symbols each, one per ms, `HybridFecRate`, `LossAwareFeedbackPolicy`, unordered, repair at once, a window of 256, a 25 ms one-way delay; both links lose the same share, independently of each other, unless noted, and acknowledgements take both. Symbols lost or later than 100 ms, and packets sent beyond one per symbol:

  | Loss, burst | One link | `repair` | `alternate` | `switch` | `duplicate` |
  |---|---|---|---|---|---|
  | 2 %, independent | 0.017 %, 5 % | 0.015 %, 5 % | 0.02 %, 5 % | 0.015 %, 5 % | 0 %, 104 % |
  | 2 %, 10 ms | 0.29 %, 5 % | 0.29 %, 5 % | 0.22 %, 5 % | 0.3 %, 5 % | 0 %, 104 % |
  | 10 %, 10 ms | 2.7 %, 26 % | 2.5 %, 24 % | 1.6 %, 24 % | 2.3 %, 24 % | 0.049 %, 107 % |
  | 5 %, 50 ms | 3.5 %, 13 % | 3.4 %, 12 % | 2.6 %, 13 % | 2.5 %, 12 % | 0.079 %, 105 % |
  | 5 %, 500 ms | 4.5 %, 8 % | 4.4 %, 10 % | 4.6 %, 19 % | 0.98 %, 12 % | 0.17 %, 105 % |
  | 2 %, 2 s | 1.7 %, 4 % | 1.4 %, 3 % | 2.3 %, 10 % | 0.23 %, 6 % | 0.066 %, 104 % |
  | 30 %, 10 ms; second link 1 % | 10.9 %, 82 % | 2.8 %, 61 % | 2.2 %, 34 % | 1.4 %, 9 % | 0.022 %, 105 % |
  | 10 %, 10 ms; second link 2 %, 60 ms delay | 2.7 %, 26 % | 6.5 %, 36 % | 1.7 %, 43 % | 2.2 %, 16 % | 0.16 %, 115 % |

  Sending only the repair over the second link gains nothing unless that link is much better, and next to a slow one it is worse. Alternating helps with short bursts, but an outage of one link takes half of the packets for as long as it lasts. Changing the link is good for outages and for links of unequal quality, for at most 4 points more packets. The run with bursts of 2 s has only about ten of them on each link, so its numbers are rough. Nothing was limited in capacity, and real networks were not tried.
- Sessions over two links (`DelpSession::add_link`, `delp::links::TwoLinks`). The end that has two sockets tells the other one over each which link it is, so the other needs no setup. A link is left out while nothing comes over it for 2 s, or for 100 ms while three packets that take both came over the other one. The handshake tells whether the other end knows this; `HelloPacket` has a new field for it. Symbols of 200 bytes, one per 5 ms for 3.5 s, over two emulated links with a 25 ms one-way delay, of which first one and then the other is down for a second; a test in a debug build on a busy machine, 24 runs, none lost for good. Without optimisation, rebuilding what a single link loses takes part of its delay; the outage alone makes 1 s of it:

  | | Longest delay | Later than 400 ms, of 700 |
  |---|---|---|
  | One link, down for a second once | 1.76–2.40 s | 201–254 |
  | Two links, from the end that added the second | 0.18–0.39 s | 0 |
  | Two links, from the other end | 0.12–0.40 s | 0–1 |

  `delp sim --spread switch` now uses the same code as the transport. It no longer has to know the time between symbols and the delays, and while a link is silent, repair does not take it either. As in the table above, a million symbols each; symbols lost or later than 100 ms, packets beyond one per symbol, and the longest delay:

  | Loss, burst | Before | Now |
  |---|---|---|
  | 2 %, independent | 0.017 %, 5 %, 160 ms | 0.015 %, 5 %, 145 ms |
  | 2 %, 10 ms | 0.28 %, 5 %, 226 ms | 0.28 %, 5 %, 228 ms |
  | 10 %, 10 ms | 2.2 %, 24 %, 324 ms | 2.3 %, 25 %, 324 ms |
  | 5 %, 50 ms | 2.4 %, 11 %, 433 ms | 3.0 %, 12 %, 338 ms |
  | 5 %, 500 ms | 0.99 %, 12 %, 2098 ms | 0.80 %, 4 %, 363 ms |
  | 2 %, 2 s | 0.17 %, 5 %, 1920 ms | 0.073 %, 2 %, 173 ms |
  | 30 %, 10 ms; second link 1 % | 1.4 %, 9 %, 543 ms | 1.4 %, 9 %, 370 ms |
  | 10 %, 10 ms; second link 2 %, 60 ms delay | 2.2 %, 16 %, 341 ms | 2.3 %, 16 %, 367 ms |

  So it is better for outages and a bit worse for bursts of 50 ms. The rows with long bursts have few of them, so they are rough.
- Two links in `delp tunnel` (`--second-link`, `--second-peer`, `--duplicate`), and `DelpSession::second_link`, which adds or replaces a second link while a session is running. A session also begins over the second link if the first does not answer within half a second. Real tunnels over two emulated links with a 25 ms one-way delay, 200 datagrams of 200 bytes per second one way, 40 s for each run, all three at the same time; datagrams later than 100 ms, and packets there and bytes both ways per datagram, headers included. None were lost for good:

  | Losses | One link | Two links | `--duplicate` |
  |---|---|---|---|
  | None (2 runs) | 0.1–0.2 %, 1.0, 281 | 0.2–0.5 %, 1.0, 289 | 0.2–0.5 %, 2.0, 566 |
  | Each link down for 1 s in 5, in turn (2 runs) | 20 %, 1.3, 452 | 5.4–5.7 %, 1.1, 333 | 0.1–0.3 %, 1.6, 457 |
  | 10 % on each, for 500 ms at a time (4 runs) | 5.2–9.8 %, 1.1, 333 | 2.8–5.6 %, 1.1, 318 | 0.4–2.7 %, 1.9, 551 |
  | 5 % on each in each direction by itself, for 500 ms at a time (4 runs) | 1.2–7.9 %, 1.0, 324 | 0.4–3.0 %, 1.0, 298 | 0.3–1.8 %, 1.8, 523 |
  | 10 % on each, for 10 ms at a time (3 runs) | 3.7–4.6 %, 1.3, 377 | 2.9–3.9 %, 1.3, 385 | 0.2–0.8 %, 2.0, 581 |
  | First link 30 %, for 10 ms at a time, second 1 % (2 runs) | 22–28 %, 1.5, 525 | 1.2–2.2 %, 1.1, 312 | 0.2–0.5 %, 2.0, 561 |

  While neither link worked, everything took the first one only. If the second came back first, a new session could begin before the old one got an answer, and what was sent meanwhile was gone: in 3 of 8 runs with outages of 2.1 to 2.6 s. Now everything takes both then, and the old session goes on if it gets an answer at the same time: none of 8, and the first answer came 20 to 80 ms after the link was back (270 ms once) instead of 70 to 410 ms. The machine was busy with other programs.
- Links that fail in one direction only. The signs of life are numbered and their answers repeat the number, so the end that added the link notices when three in a row are overdue, and after the first one it asks every 50 ms. If a link is broken it says so in the signs of life, as the other end may still get everything over it: that one went on using such a link for as long as it was broken, as each sign of life showed it to be fine. `LinkPacket` has a new flag and a number for this, which earlier versions ignore, and nothing changes in a session with one of them. Symbols of 200 bytes, one per 5 ms for 8 s, over two emulated links with a 25 ms one-way delay, of which the first one fails after 0.7 s in the direction of the symbols and stays that way; both also lose some at random. Mean of 3 runs in a release build, all at the same time; symbols later than 100 ms, later than 200 ms, and packets sent over the first link in vain (including signs of life):

  | From | Random loss | Before | Now |
  |---|---|---|---|
  | The end that added the second link | 0 | 6.2 %, 3.9 %, 154 | 3.4 %, 2.1 %, 87 |
  | same | 2 % | 8.5 %, 4.8 %, 205 | 4.4 %, 2.4 %, 105 |
  | same | 5 % | 8.7 %, 5.2 %, 210 | 4.7 %, 1.7 %, 108 |
  | The other end | 0 | 2.9 %, 1.8 %, 146 | 2.9 %, 1.8 %, 87 |
  | same | 2 % | 17.5 %, 7.9 %, 378 | 3.2 %, 2.0 %, 81 |
  | same | 5 % | 22.4 %, 9.8 %, 495 | 4.5 %, 2.1 %, 105 |

  In 5 other runs before the change, the fourth row was 17.5 %, 7.9 %, 381: without loss it depends on whether symbols ever go back to the broken link. If neither link fails, there was no clear difference at 0, 10 and 20 % loss, except for up to 6 % more packets at 20 %, most of them signs of life.
- Symbols take two links in turn while both are good (`Spread::Balance`, `delp tunnel --balance`, `delp sim --spread balance`), so that a burst of losses takes only half of them. A link that has lost something, is much slower or loses much more is left out, except for a symbol now and then that shows when it is good again. No change to the wire format, and each end decides for itself. Real tunnels over two emulated links with a 25 ms one-way delay, 200 datagrams of 200 bytes per second one way, 4 runs of 25 s each, all three at the same time with the same losses; mean and range of the datagrams later than 100 ms, and packets there per datagram. None were lost for good:

  | Losses | Default | `--balance` | `--duplicate` |
  |---|---|---|---|
  | None | 0.07 % (0–0.2), 1.00 | 0.07 % (0–0.2), 1.00 | 0.07 % (0–0.2), 1.98 |
  | 10 % on each, for 10 ms at a time | 3.2 % (2.4–3.9), 1.28 | 1.8 % (1.4–2.1), 1.31 | 0.4 % (0.2–0.5), 2.05 |
  | 5 % on each, for 50 ms at a time | 4.9 % (4.2–5.6), 1.16 | 2.7 % (2.3–3.3), 1.15 | 0.2 % (0.1–0.6), 1.97 |
  | 10 % on each, for 500 ms at a time | 7.2 % (3.7–13.3), 1.17 | 4.3 % (1.0–10.5), 1.15 | 2.9 % (0.4–8.8), 1.92 |
  | First link 30 %, for 10 ms at a time, second 1 % | 1.8 % (1.7–2.0), 1.14 | 0.6 % (0.3–1.0), 1.19 | 0.1 % (0–0.3), 1.98 |

  `delp sim`, a million symbols each, one per ms unless noted, set up as for the tables above; symbols lost or later than 100 ms, packets beyond one per symbol, and mean latency:

  | Loss, burst | `switch` | `balance` |
  |---|---|---|
  | 2 %, independent | 0.014 %, 5 %, 26 ms | 0.013 %, 5 %, 26 ms |
  | 10 %, 10 ms | 2.2 %, 24 %, 31 ms | 1.5 %, 24 %, 30 ms |
  | 20 %, 10 ms | 5.2 %, 48 %, 37 ms | 3.7 %, 48 %, 35 ms |
  | 5 %, 50 ms | 2.9 %, 12 %, 29 ms | 1.5 %, 10 %, 28 ms |
  | 5 %, 500 ms | 1.4 %, 5 %, 27 ms | 0.56 %, 4 %, 26 ms |
  | 30 %, 10 ms; second link 1 % | 1.3 %, 9 %, 28 ms | 0.45 %, 8 %, 26 ms |
  | 10 %, 10 ms; second link 2 %, 60 ms delay | 2.3 %, 16 %, 55 ms | 2.5 %, 34 %, 32 ms |
  | 5 %, 10 ms; 10 ms of jitter | 1.9 %, 21 %, 33 ms | 1 %, 20 %, 32 ms |
  | 10 %, 10 ms; one per 16 ms, gaps filled | 0.028 %, 115 %, 26 ms | 0.062 %, 115 %, 26 ms |
  | 5 %, 500 ms; one per 16 ms, gaps filled | 0.55 %, 102 %, 29 ms | 0.27 %, 102 %, 26 ms |

  With a second link that is much slower, it trades packets for latency: symbols return to the faster one as soon as it works. Where symbols are 16 ms apart and gaps are filled it is a bit worse with short bursts. Outages of several seconds make no clear difference, as only the few moments count in which both links are down. The machine was busy with other programs.
- Signs of life as soon as something is lost. When symbols leave a link because one was lost or nothing was heard of them, the end that added the second link sends signs of life at once instead of within half a second, and the other end asks for them with one of its own over each link; at most every 100 ms. If they are not answered, more follow every 50 ms as before. No new packet or field: earlier versions just answer the questions. Symbols of 200 bytes, one per 5 ms for 8 s, over two emulated links with a 25 ms one-way delay, of which the first one fails after 0.7 to 1.2 s in the direction of the symbols and stays that way; both also lose some at random. Mean of 24 runs in a release build, before and after at the same time; time until the end that added the link leaves it out, symbols later than 100 ms and later than 200 ms, and packets sent over the first link in vain:

  | From | Random loss | Before | Now |
  |---|---|---|---|
  | The end that added the second link | 0 | 681 ms, 2.5 %, 1.4 %, 70 | 574 ms, 2.4 %, 1.5 %, 66 |
  | same | 2 % | 671 ms, 3.6 %, 2.1 %, 83 | 511 ms, 2.8 %, 1.8 %, 73 |
  | same | 5 % | 677 ms, 5.0 %, 2.8 %, 111 | 515 ms, 3.7 %, 2.3 %, 83 |
  | same | 5 %, for 10 ms at a time | 700 ms, 5.8 %, 2.4 %, 104 | 539 ms, 5.5 %, 2.3 %, 83 |
  | The other end | 0 | 618 ms, 2.9 %, 1.8 %, 72 | 567 ms, 2.8 %, 1.7 %, 71 |
  | same | 2 % | 588 ms, 4.4 %, 3.4 %, 101 | 549 ms, 3.7 %, 2.7 %, 84 |
  | same | 5 % | 609 ms, 5.1 %, 4.0 %, 103 | 464 ms, 4.1 %, 2.7 %, 88 |
  | same | 5 %, for 10 ms at a time | 681 ms, 7.0 %, 4.1 %, 107 | 540 ms, 6.1 %, 3.3 %, 91 |

  Two runs of the same code differed by up to about 0.7 points. Without random loss, or with losses of 500 ms at a time, there was no clear difference in what came late. If neither link fails, it takes up to 4 % more packets at 2 and 5 % loss, about 1 % more bytes, and nothing without loss. Three signs of life at once instead of one, or repeating them sooner, made no clear difference to what came late (12 runs).
- Pacing on busy machines. A sender whose timers fired more than 2 ms late forfeited what it could have sent meanwhile, took the lower rate for the link's, and needed seconds to find back. Now it catches up on up to 20 ms, or half a round trip if that is shorter, and for a second after a late timer does not take a rate far below the estimate for that of the link. It only applies if a packet was waiting (`Pacer::on_wait`, which `PacedPath` and all of delp's senders call): without late timers, the simulations of all tests print exactly the same as before. Simulated, both ends busy for 4 s, mean of 20 runs; fraction of the link used from the second to the fourth second and in the two seconds after that, and packets dropped by the queue:

  | Link | Late, by up to | While busy | After | Dropped |
  |---|---|---|---|---|
  | 1200/s, 50 ms RTT, queue 16 | 50 % of the time, 10 ms | 57 % → 93 % | 93 % → 98 % | 0.7 % → 5.9 % |
  | 1200/s, 50 ms, queue 64 | 10 %, 20 ms | 49 % → 97 % | 91 % → 99 % | 0 → 1.3 % |
  | same | 50 %, 20 ms | 28 % → 96 % | 62 % → 100 % | 0 → 1.6 % |
  | same | 30 %, 50 ms | 13 % → 45 % | 34 % → 85 % | 0 → 0.9 % |
  | 6000/s, 50 ms, queue 300 | 10 %, 20 ms | 10 % → 85 % | 23 % → 99 % | 0 → 0.6 % |
  | same | 30 %, 50 ms | 3 % → 24 % | 6 % → 51 % | 0 → 0 |
  | 6000/s, 20 ms, queue 60 | 50 %, 20 ms | 6 % → 43 % | 41 % → 77 % | 0 → 3.1 % |

  With several such flows on seven links, stalled for up to 20 or 50 ms 5 to 50 times per second, two flows used 92 % instead of 74 % of the link and four 96 % instead of 86 %; 3.5 % instead of 1.2 % of the packets were dropped with two, and 5.1 % instead of 7.2 % with four. Over real sockets (9000 symbols, a window of 1024, 6000 packets/s, 50 ms RTT, a release build, both ends in one thread that something else keeps for up to 20 ms every 20 ms, 12 interleaved runs each), the median went from 4.5 to 2.1 s and the longest from 20.6 to 2.6 s; 1.5 s would be the best. Six copies of `slow_link_is_filled_but_not_flooded` at once, 120 runs each, are hardly any different: 9 took more than 2.5 s before and after, the longest 5.9 and 3.2 s. The machine was busy with other programs.
- Less bookkeeping while symbols are missing from a large window. The sender kept the acknowledged IDs in a tree, into which each feedback packet put up to 2040 of them again, and built another one to remove symbols from its window; now it keeps bits, as the packet has them. The receiver counted all symbols that it held for every packet. A sender with `HybridFecRate` and a receiver with `LossAwareFeedbackPolicy(4, 32)` in one program, symbols of 1200 bytes, 30 000 symbols each, on an Apple M1 that was busy with other programs, best of 14 interleaved runs; time for each feedback packet at the sender, and for each packet at the receiver:

  | Window, round trip in symbols, loss | Feedback, sender | Packet, receiver |
  |---|---|---|
  | 128, 50, 2 % | 1.9 → 1.0 µs | 0.68 → 0.70 µs |
  | 512, 200, 2 % | 5.4 → 2.1 µs | 0.98 → 0.90 µs |
  | 1024, 500, 0 % | 9.3 → 5.0 µs | 0.58 → 0.54 µs |
  | 1024, 500, 2 % | 15.3 → 4.7 µs | 1.58 → 1.35 µs |
  | 1024, 500, 10 % | 15.9 → 5.0 µs | 3.25 → 3.05 µs |
  | 2040, 1000, 2 % | 36.6 → 9.1 µs | 2.64 → 1.95 µs |

  Nothing else changes: five simulations print exactly the same as before. `cargo bench --bench codec_bench handle_feedback` measures the sender's part.
- A listener decrypts in several tasks when it falls behind. One task read the socket and decrypted for all sessions; beyond what it could take, more load even meant that less arrived. Now each session gets a task for its own datagrams while others already wait in the socket; otherwise nothing changes. The order is kept, and a datagram that belongs to another session finds it as before. 32 peers with symbols of 1200 bytes, all on one Apple M1 (`examples/many_peers.rs`), symbols per second that arrived:

  | Sent per second | Before | Now | Before, machine busy | Now, machine busy |
  |---|---|---|---|---|
  | 128 000 | 128 000 | 128 000 | 42 900 | 103 500 |
  | 160 000 | 156 700 | 160 000 | 38 700 | 90 900 |
  | 192 000 | 131 400 | 192 100 | 40 100 | 91 400 |
  | 256 000 | 100 400 | 154 100 | 34 300 | 83 300 |

  The first two columns are one run each, the others the median of three interleaved ones while another program used most of the CPU. It takes more CPU time where it steps in: 42 % more at 128 000 per second, where the old way was still enough. At 32 000 per second everything arrived either way. A `current_thread` runtime works as before.
- Faster sums over up to 47 symbols in GF(2⁴) on aarch64, and over 4 to 7 short ones in both fields. GF(2⁴) went through them one by one with table lookups. Now it uses carry-less multiplication like GF(2⁸) does: the products of the two halves of a byte overlap, but with a second product of the upper half alone the sums can be told apart and are reduced once. The kernels alone, best of 15, GB/s:

  | Symbols, bytes | GF(2⁴), Apple M1 | GF(2⁴), Neoverse N2 | GF(2⁸), Apple M1 | GF(2⁸), Neoverse N2 |
  |---|---|---|---|---|
  | 4, 64 | 7.3 → 20.5 | 11.5 → 10.9 | 7.3 → 22.8 | 11.8 → 11.1 |
  | 4, 128 | 9.2 → 24.7 | 14.0 → 11.1 | 9.2 → 28.0 | 14.0 → 12.2 |
  | 4, 200 | 18.9 → 24.9 | 10.8 → 10.8 | 18.9 → 28.3 | 11.0 → 12.0 |
  | 7, 64 | 7.4 → 26.5 | 12.6 → 12.9 | 7.4 → 30.8 | 13.1 → 13.2 |
  | 16, 64 | 7.6 → 35.7 | 13.6 → 15.3 | as before | as before |
  | 32, 200 | 19.9 → 40.3 | 11.5 → 16.1 | as before | as before |
  | 32, 1200 | 38.6 → 43.2 | 15.4 → 16.9 | as before | as before |

  So a Neoverse N2 is up to a fifth slower with 4 to 6 symbols of about 128 bytes. The whole encoder gains less, `delp bench` on the M1, best of 15 interleaved runs, MB/s:

  | Field, symbol size, window, loss | Encode | Decode |
  |---|---|---|
  | GF(2⁴), 64, 8, 0 % | 148 → 162 | 127 → 129 |
  | GF(2⁴), 64, 32, 10 % | 82 → 107 | 98 → 101 |
  | GF(2⁴), 64, 64, 10 % | 53 → 76 | 78 → 81 |
  | GF(2⁴), 200, 64, 10 % | 140 → 179 | 244 → 253 |
  | GF(2⁴), 1200, 8, 0 % | 1332 → 1280 | 2264 → 2276 |
  | GF(2⁴), 1200, 32, 10 % | 671 → 714 | 1489 → 1512 |
  | GF(2⁴), 1200, 64, 10 % | 432 → 432 | 1178 → 1175 |
  | GF(2⁸), 64, 6, 0 % | 148 → 160 | 132 → 132 |
  | GF(2⁸), 200, 6, 0 % | 397 → 422 | 411 → 410 |

  GF(2⁸) with windows of 8 or more is as fast as before. The fifth row is slower although it uses the same kernel as before, for a reason that is not known: in 40 more runs the median was 1 % and the best run 5 % lower. `delp bench --field gf16` is new.

- Statistics of sessions (`DelpSession::monitor`, `Decoder::stats`, `delp tunnel --stats-secs`), to find out how delp does on real links: what was sent, received, recovered and lost, for how long recovered symbols were missing, and the link's loss and round trip. No change to the wire format. A real tunnel carried 100-byte datagrams both ways for 21 s over an emulated link with a 25 ms one-way delay that dropped 9.4 % of the packets one way and 8.7 % the other, about 3 in a row: the tunnel reported 7.0 to 10.2 % for periods of 5 s, a round trip of 50 to 51 ms, recovery after 37 to 56 ms on average and nothing lost for good. `delp bench` decodes as fast as before, best of 15 interleaved runs, MB/s: 1506 → 1489 with a window of 64, 1130 → 1139 with 10 % loss, 2037 → 2028 with a window of 8, and 94.8 → 94.8 with 64-byte symbols. The machine was busy with other programs.
- How long the slowest recoveries take (`RecoveryTimes` in `Decoder::stats`), and the statistics of a decoder in C and JavaScript (`delp_decoder_stats`, `decoder.stats()`). The mean says little about what comes late. A real tunnel with 140 datagrams of 100 bytes per second to an echo service, over an emulated link with a 25 ms one-way delay that dropped 10 % of the packets each way, about 3 in a row, in six periods of 5 s: recovery took 26 to 43 ms on average, but 57 to 115 ms for the slowest of 99 %. The period with the slowest ones had a mean of 40 ms, one with 66 ms had 41. Times are counted in 88 ranges, so they are up to a quarter too high; that takes 356 bytes per decoder. Decoding is as fast as before within what can be measured: with 10 % loss, the median ratio of 117 pairs of `delp bench` runs was 1.003, with a standard error of 0.02, on a machine busy with other programs.
- What each of two links carries and loses (`SessionStats::links`, a line for each with `delp tunnel --stats-secs`), to find out how they do in real networks. Signs of life and their answers now carry three counts, 24 bytes: how many datagrams their sender has sent over the link, and how many of the other end's had arrived when its latest sign of life did. So both ends know the loss of each direction exactly, for all kinds of packets, and lost reports do not matter. Earlier versions ignore the counts, and there is no loss for a session with one (tried both ways). Real tunnels over two emulated links with a 25 ms one-way delay, 200 datagrams of 200 bytes per second to an echo service for 26 s, losses about 3 in a row; loss that the relay counted, and that the connecting end reported in its first five periods of 5 s (mean):

  | Direction | Default | `--duplicate` | `--balance` |
  |---|---|---|---|
  | First link, there | 12.3 %, 12.6 % | 9.6 %, 8.9 % | 10.2 %, 10.4 % |
  | First link, back | 3.0 %, 3.1 % | 2.3 %, 2.3 % | 2.5 %, 2.5 % |
  | Second link, there | 1.3 %, 1.4 % | 2.0 %, 1.9 % | 1.6 %, 1.6 % |
  | Second link, back | 0 %, 0 % | 0 %, 0 % | 0 %, 0 % |

  The relay counted the whole time, so they need not be the same. The serving end's numbers differ from these by at most 0.1 points. A listener with 32 peers that sent 80 000 symbols of 1200 bytes per second in all took as many as before: 75 100 to 78 100 before and 75 300 to 77 700 now, three interleaved runs each on a machine busy with other programs.
- Several receivers of the same packets (`HybridFecRate`, `Encoder::remove_receiver`, `delp sim --receivers`). `HybridFecRate` took the latest report for that of all receivers, so one that missed nothing cancelled the repair for one that did. Now it follows each of them and sends what the neediest one needs. The encoder forgets receivers that stay silent for four windows; before, one that had left kept its symbols in the window for good. A window of 128, a 25 ms one-way delay, one symbol per ms, a margin of 1.25, unordered, 400 000 symbols or more for each line, counted at each receiver; symbols lost or later than 100 ms, and overhead:

  | Receivers | Loss | Before | Now |
  |---|---|---|---|
  | 1 | 10 % | 0.081 %, 18.7 % | the same packets |
  | 4 | 10 % | 0.051 %, 20.8 % | 0.027 %, 21.9 % |
  | 16 | 10 % | 0.057 %, 21.9 % | 0.007 %, 24.5 % |
  | 16 | 10 % in bursts of 5 | 0.71 %, 39.2 % | 0.25 %, 46.6 % |
  | 64 | 5 % | 0.035 %, 13.4 % | 0.001 %, 17.0 % |
  | 16 | one 10 %, the others 1 % | 0.23 %, 12.8 % | 0.004 %, 18.8 % |
  | 16 | one 20 %, the others 1 % | 0.81 %, 25.9 % | 0.034 %, 35.1 % |

  Part of that is bought with more packets. Where all lose alike, a higher margin did nearly as well before for the same overhead (16 receivers, 10 % in bursts of 5: 0.34 % at 45.1 % and 0.21 % at 49.2 %). Where one loses more than the others it did not: 0.10 % at 34.7 % for the last line, with a margin of 7, and 0.026 % at 18.4 % for the one above, with 5. With a session for each of 16 receivers that lose 10 %, the sender would send 19 packets per symbol instead of 1.25.
- Less feedback from many receivers (`DecoderConfigBuilder::gather_feedback`, `delp sim --feedback-wait-ms`). A receiver waits for a random time of up to a given one, divided by the number of coded packets it needs, and then reports what is still missing. If nothing is, the report is put off, but not for more than eight times as long. Conditions as for several receivers above, with repair sent at once; feedback packets of all receivers per symbol, symbols lost or later than 100 ms, and overhead, ten runs with 1.1 to 1.3 million symbols in all. The first column is the default policy, the second one repeats reports every 32 packets instead of every 4, the third also waits for up to 10 ms:

  | Receivers | Loss | Default | `new(32, 32)` | and `gather_feedback` |
  |---|---|---|---|---|
  | 4 | 10 % | 0.58, 0.026 %, 21.8 % | 0.36, 0.028 %, 21.8 % | 0.19, 0.044 %, 21.2 % |
  | 16 | 10 % | 2.13, 0.008 %, 24.6 % | 1.41, 0.007 %, 24.7 % | 0.69, 0.010 %, 24.1 % |
  | 16 | 10 % in bursts of 5 | 1.77, 0.22 %, 47.6 % | 0.86, 0.26 %, 47.6 % | 0.41, 0.26 %, 47.2 % |
  | 64 | 5 % | 6.04, 0.0005 %, 17.8 % | 3.84, 0.0005 %, 18.2 % | 1.76, 0.0012 %, 18.0 % |
  | 16 | one 20 %, the others 1 % | 0.91, 0.022 %, 35.5 % | 0.83, 0.024 %, 35.6 % | 0.32, 0.030 %, 34.6 % |

  Over UDP sockets on one machine, three receivers that lose every fifth packet sent 66 instead of 249 feedback packets for 300 symbols (one run). There `FecReceiver` also waits four times as long before it answers a coded packet; with its usual 10 ms the number only went down to about 170. The first report does not wait: when it did, the sender dropped symbols that a receiver it did not know of was still missing. For a single receiver it is not worth it: feedback went from 9 to 6 % of the symbols, and late ones from 0.08 to 0.12 %.
- The beginning and the end of a stream to several receivers (`Encoder::expect_receivers`, `FecSender::flush`). The encoder only knew of receivers that it had heard from, and dropped symbols that those had: with default feedback, a receiver that lost a packet before its first report could miss it for good while `flush` reported success. Told their number, it keeps everything until it has heard from all. `flush` took every symbol that some receiver lacked for missing at the one that had reported last; now it follows what each needs, and sends as much as the neediest one does. 100 symbols over emulated links with a 25 ms one-way delay, one per ms, all repair left to `flush`, feedback not lost, on an Apple M1 busy with other programs. Coded packets that `flush` sent and median time it took, mean of two times 20 runs with all receivers known from the start; and runs of 20 in which a receiver did not get everything, with receivers unknown at the start:

  | Receivers | Loss | Packets, before | Packets, now | Time, before | Time, now | Incomplete, not told | Incomplete, told |
  |---|---|---|---|---|---|---|---|
  | 1 | 10 % | 20.1 | 20.2 | 73 ms | 72 ms | 0 | 0 |
  | 2 | 10 % | 41.9 | 21.1 | 68 ms | 68 ms | 9 | 0 |
  | 4 | 10 % | 74.3 | 24.4 | 67 ms | 68 ms | 14 | 0 |
  | 4 | 30 % | 214.3 | 85.4 | 62 ms | 71 ms | 14 | 0 |
  | 16 | 2 % | 74.6 | 11.4 | 68 ms | 69 ms | 7 | 0 |
  | 16 | 10 % | 219.3 | 60.4 | 96 ms | 111 ms | 15 | 0 |

  Where much is lost, the extra packets saved some time. `cargo test --release --test many_receivers measure -- --ignored --nocapture` repeats this.
- Receivers that join a stream later (`DecoderConfigBuilder::join_late`, `delp sim --join-after`). Everything sent before counted as missing, so a receiver that came later, or was started again, reported a loss of nearly 100 % and up to 65 535 missing symbols. The sender then sent about 1000 coded packets to all receivers, and with ordered delivery the new one waited for them. Now it can begin with the first symbol that arrives, which it reports at once. 2000 symbols, one per ms, the first receiver there from the start and the others from symbol 1000 on, a window of 128, a 25 ms one-way delay, `HybridFecRate` with a margin of 1.25, ordered, repair sent at once, 50 runs (20 with 16 receivers). Overhead, and symbols lost or later than 100 ms, of those since each receiver joined:

  | Receivers | Loss | All from the start | Joining, before | Joining, now |
  |---|---|---|---|---|
  | 2 | 0 % | 2.0 %, 0 % | 46.1 %, 0 % | 2.0 %, 0 % |
  | 2 | 1 % | 4.3 %, 0.003 % | 45.6 %, 0.27 % | 4.0 %, 0.020 % |
  | 2 | 10 % | 20.7 %, 0.20 % | 55.2 %, 1.00 % | 20.3 %, 0.45 % |
  | 16 | 2 % | 8.8 %, 0.026 % | 50.3 %, 1.23 % | 7.6 %, 0.050 % |
  | 16 | 10 % | 25.3 %, 0.043 % | 60.9 %, 2.11 % | 23.3 %, 0.10 % |

  More come late than with all there from the start, probably because what is lost right after joining can only be repaired once the window has moved past the symbols from before, which the new receiver does not have; this was not tested separately. The packets that took the loss for real had a use: unordered, at 10 % loss and with two receivers, 0.022 % came late before and 0.082 % do now. The option is off by default, as a receiver that is there from the beginning and loses the first packets would skip them.

- Pacing for several receivers (`PacedGroup`, and `FecSender::pacing` with several receivers). The reports of all receivers passed for those of one, so a slow link was flooded as soon as a faster one reported. Now each has a pacer of its own, and the slowest sets the pace. As much as possible sent to all, a window of 1024, `HybridFecRate`, links of 1200 packets/s with a 25 ms one-way delay and a queue of 64 unless noted, all receivers expected from the start, 3 simulated runs of 15 s each; symbols sent as a share of what the slowest link carries, repair not counted, and packets dropped by the queue of the link that drops most:

  | Receivers | Before | Now |
  |---|---|---|
  | 1 | 98 %, 0.3 % | 98 %, 0.3 % |
  | 16 | 98 %, 0.3 % | 98 %, 0.3 % |
  | 16, 5 % loss | 78 %, 38 % | 78 %, 0 % |
  | 2, one at 6000 packets/s and 10 ms | 82 %, 86 % | 98 %, 0.3 % |
  | 4, delays of 5, 20, 50 and 100 ms, 2 % loss | 50 %, 79 % | 92 %, 0 % |
  | 8 behind one such link, 2 % loss each | 85 %, 26 % | 92 %, 0 % |
  | 4, one at 250 packets/s with a queue of 32 | 419 %, 97 % | 88 %, 12 % |

  The simulated application sends at most 10 000 packets/s, which is all that limited the old code in some cases; in the last one most of the symbols were lost. There, 12 % is the share of the first 15 s: nearly all of it is dropped in the first two, where one such receiver alone loses fewer (2 % of the same 15 s). The first packets already fill a queue that short, so its round trip is taken for longer than it is. 1800 symbols over emulated links to two receivers, one with 20 000 and one with 1200 packets/s, on an Apple M1 busy with other programs: 1.9 to 2.3 s and 0.2 to 6 % dropped (4 runs), instead of 11.6 to 11.7 s and 64 to 73 % (3 runs). It takes `expect_receivers`: without it, 68 % instead of 15 % of the packets were dropped in the first second of a simulation in which the slow receiver was farther away. One that stops answering is left out after two waits without an answer; in a simulation with a 50 ms round trip the other one got 734 instead of about 1180 symbols in the second in which that happened.

  `flush` also took the shortest round trip for that of all, and symbols still on their way to a receiver far away for missing. With one-way delays of 2 and 100 ms and no loss, it sent 1 to 5 packets after 200 symbols, instead of 19 to 66.
- Receivers that leave without a word (`FecSender::forget_silent_after`). With `AllAckPolicy` and `BackpressureMode::Reject` one of them held up all others for good: the encoder forgets a silent receiver after four windows of symbols, but with a full window none are sent. Now the sender can remove one that has not answered coded packets for a given time. Only time in which others answer counts, so an outage of the sender itself removes nobody. Four receivers over UDP sockets with an emulated 25 ms one-way delay, losses in both directions, a window of 128, 2000 symbols, about one every 2 ms; one receiver leaves after 500 packets. Longest gap between two symbols, median and maximum of 10 runs, on an Apple M1 busy with other programs:

  | Loss | Without | 250 ms | 500 ms | 1 s |
  |---|---|---|---|---|
  | 0 % | for good (10 of 10) | 396, 431 ms | 600, 618 ms | 1063, 1064 ms |
  | 10 % | not measured | 67, 68 ms | 220, 264 ms | 607, 629 ms |
  | 30 % | not measured | 67, 67 ms | 142, 160 ms | 591, 657 ms |
  | 50 % | not measured | 129, 137 ms | 216, 246 ms | 735, 812 ms |

  With losses there are coded packets before the window is full, so the time starts sooner. The receivers that stayed got everything in all 120 runs with a limit. `cargo test --release --test many_receivers measure_leaving -- --ignored --nocapture` repeats this in a minute.

- A minimum rate for several receivers (`PacedGroup::set_min_rate`, `FecSender::min_rate`). One receiver on a very slow link slowed down all others to its speed. Now one that takes less than the minimum is left out: the sender neither slows down nor repairs for it, nor keeps symbols for it. It counts again once it receives nearly everything for a second. Conditions as for pacing several receivers above, a queue of 32 on the links with 250 packets/s, 20 s, mean of 10 simulated runs. Symbols that the first and the last receiver got, without and with a minimum of 600 packets/s:

  | Receivers | Without | With | Left out |
  |---|---|---|---|
  | 4, the last at 250 packets/s | 4489, 4488 | 19 675, 4690 | 1 time |
  | the same, 5 % loss | 3895, 3890 | 17 471, 4179 | 1 time |
  | 4, the last at 250 packets/s until 8 s | 10 788, 10 788 | 19 652, 15 675 | 1 time |
  | 4, the last at 250 packets/s from 5 s on | 9324, 9315 | 19 012, 9334 | 1 time |
  | 4, the last at 550 packets/s | 10 720, 10 718 | 21 062, 10 670 | 1 time |
  | 4, the last at 650 packets/s, or with 30 % loss; 8 at 1200, 2 % loss | | the same | never |
  | 4 at 250 packets/s | 4728, 4728 | 4728, 4728 | 1 time |
  | 8 behind one link of 250 packets/s, 2 % loss each | 3954, 3954 | 3907, 3907 | 2.4 times |

  The one that is left out gets about as many symbols as before, but with gaps. A link has to be full for a second first, and in these runs it took 2 to 5 s until the slow one was left out. In the last two rows, leaving one out cannot help. At first the sender did not notice that, and in one run left out one after the other, 17 times in 20 s; now another receiver must have had no queue for a second, and if one that was left out keeps up while the rate is still below the minimum, nobody is left out for the next 8 s, then 16 and so on. On a busy machine a fast link may look slow for a moment, and cannot show that it is not while a slow one holds up the sender: with eight copies of `a_minimum_rate_leaves_out_a_slow_receiver` at once on an Apple M1, the slow receiver was not left out in time in 6 of 8. Now that is forgotten after a second in which that link neither held up the sender nor queued anything, which gave 8 of 8, but leaves out 2.4 instead of 0.6 receivers in the last row. It is off by default. `cargo test --release --test paced_group measure_min_rate -- --ignored --nocapture` repeats this.
- Several receivers in C and JavaScript (`delp_encoder_feedback_from`, `delp_encoder_expect_receivers`, `delp_encoder_remove_receiver`, `join_late`, `feedback_wait_us`). All feedback passed for that of one receiver, so a symbol that one had was dropped for all. Conditions: a window of 128, a 25 ms one-way delay, one symbol per ms, unordered, a repair packet every 20 ms after the last symbol until everything is acknowledged, the losses in both directions. Symbols that never arrived, those lost or later than 100 ms, and overhead, 200 000 symbols in ten streams, or 200 streams of 100; the last column waits up to 10 ms before it reports:

  | Receivers, loss, symbols | As one | Told apart | and `feedback_wait_us` |
  |---|---|---|---|
  | 4, 10 %, 20 000 | 0.005 %, 0.057 %, 20.6 % | 0 %, 0.026 %, 21.6 % | 0 %, 0.043 %, 21.1 % |
  | 16, 10 %, 20 000 | 0.004 %, 0.058 %, 21.8 % | 0 %, 0.011 %, 24.2 % | 0 %, 0.056 %, 24.0 % |
  | 16, one 20 %, the others 1 %, 20 000 | 0.62 %, 0.87 %, 24.5 % | 0 %, 0.023 %, 35.4 % | 0 %, 0.037 %, 34.5 % |
  | 4, 10 %, 100 | 0.40 %, 0.46 %, 21.8 % | 0 %, 0.13 %, 27.1 % | 0 %, 0.031 %, 32.5 % |
  | 4, one 20 %, the others 1 %, 100 | 1.9 %, 2.3 %, 26.7 % | 0 %, 1.0 %, 33.9 % | 0 %, 1.2 %, 36.5 % |

  Waiting takes the feedback of 16 receivers that lose 10 % from 2.67 to 0.71 packets per symbol. Two receivers with pacing, one of them behind 1200 packets/s: 47 % of its packets were dropped by the queue and 23 % of the symbols never arrived (mean of both receivers), now it is 0.2 % and 0 %, and 3000 symbols take 2.8 instead of 1.5 s. One of three that joins after 1000 of 3000 symbols, with 5 % loss: 43.5 % overhead without `join_late` and 12.1 % with it. With one receiver, `delp-capi/tests/pacing.c` prints exactly the same as before. `delp-capi/tests/receivers.c` repeats all this in half a minute if it gets an argument. The figures for pacing and for joining are one run each.
- Slow receivers and those that leave, in C, JavaScript and Rust programs with their own I/O (`min_rate`, `forget_silent_after_us`, `delp_encoder_receiver_state`, `delp::silence::Silence`). Only the async transport could leave out or forget one by itself; elsewhere one slow receiver slowed down all, and one that left held them up for good unless the application noticed. Three receivers in virtual time with a 25 ms one-way delay and a window of 128, one run without losses and the mean of ten with 5 % (from `delp-capi/tests/receivers.c` with an argument, which takes half a minute). 6000 symbols as fast as possible, the first receiver behind 500 packets/s with a queue of 64; time until the others have everything:

  | Loss | No minimum (before) | At least 400 packets/s | At least 1000 packets/s | Symbols that the first one misses then |
  |---|---|---|---|---|
  | 0 % | 13.1 s | 13.1 s | 4.1 s | 67 % |
  | 5 % | 14.8 s | not measured | 4.8 s | 66 % |

  3000 symbols, one per ms, 5 % loss, the first receiver leaves after 1000; ten runs:

  | | Time | Symbols that the others miss | Longest gap between two symbols |
  |---|---|---|---|
  | Nobody notices (before) | never done, stopped after 30 s | 63 % | 28.9 s |
  | The application removes it after 0.5 s | 3.1 s | 0 % | 0.41 s |
  | `forget_silent_after_us` of 0.5 s | 3.1 s | 0 % | 0.44 s |

  With 30 % loss and nobody leaving, the first receiver was still counted at the end of the last run, and nobody missed anything in any. Both are off by default.

## Tried or considered, not worth it for now

- **Adding up symbols by the bits of their coefficients for fewer than 48 symbols in GF(2⁴) with NEON,** as the portable code does. Sorting them takes 0.2 to 0.4 µs for each coded packet: 16 symbols of 64 bytes 8.1 GB/s, against 7.6 one by one and 35.7 as above, and with 1200 bytes 34.1, 38.3 and 40.2 (Apple M1). An instruction that adds three vectors did not help.

- **Not repairing symbols that are only still on their way over the slower of two links.** When symbols return to the faster link they overtake those, which then count as missing. With a second link of 60 ms instead of 25 ms, 2 % instead of 10 % loss and bursts of 10 ms, `Spread::Balance` sends 34.5 % more packets than symbols, against 16 % with `Switch`. But 93 % of its symbols take the link that loses 10 %, which alone needs 25 %. A sender that knew the exact delays of both links and left out what was not due yet still sent 31.6 to 32.4 %, and a receiver that knew which link each packet took 33.5 %. More symbols came late in several other cases, and with bursts of 200 ms to 2 s (150 runs) there was no clear gain.
- **Holding back the repair packets that are only sent in case others are lost,** so that one burst does not take all of them. In 16 simulated scenarios (2 to 30 % loss, independent or in bursts of up to 50 ms) one of them per symbol made 11 % more symbols late (geometric mean), one per two symbols 18 % and one per eight 55 %, for up to 9 points less overhead. Sooner is better than apart.
- **Copying only repair packets, or everything for a moment after a loss, to both of two links.** A higher `margin` does more with fewer packets. Simulated, `Switch`, losses for 10 ms at a time, symbols lost or later than 100 ms and packets beyond one per symbol: at 20 % loss, 3.0 % and 89 % with all repair copied, 3.2 % and 84 % if only copied for 100 ms after a loss, and 2.1 % and 74 % with a margin of 3 instead of 1.25; at 10 %, 1.7 % and 48 %, 1.7 % and 42 %, and 1.5 % and 40 %.
- **Telling a slower link by how long acknowledgements take alone** in `Spread::Balance`. The receiver holds some back, often those of the same link time and again. In a real tunnel over two links with a 10 ms one-way delay, one then got only a fifth of the packets in 7 of 10 runs, and never showed that it was as fast. It now also takes symbols that others have overtaken: none of 10.
- **Keeping repair off a link after every loss, not only after silence.** Good for outages, but where symbols are 20 ms apart and gaps are filled, 2.1 % instead of 0.4 % came late (simulated, 5 % loss, 500 ms at a time): there a coded packet over the other link replaces a lost symbol at once. For the same reason repair does not avoid a silent link if symbols are more than 8 ms apart.
- **Adding up symbols in groups before multiplying, with AVX2, GFNI or NEON over GF(2⁸).** It reads every symbol twice, and the multiplication it saves is fast there. 64 symbols of 1200 bytes: 42 → 31 GB/s with AVX2 on an EPYC 7763, and 30 → 17 on an Apple M1. On a Neoverse N2 it was 17 → 20, and 17 → 24 with 128. On WebAssembly with 64 symbols, encoding was 11 % faster on x86-64 and 14 % slower on the Neoverse N2.

- **Waiting for an overtaken symbol until it is more likely lost than late.** With odds of 1 instead of 16, 0.54 % instead of 0.076 % came late at 2 % loss and 10 ms of jitter, for 5.7 % instead of 10.0 % overhead. A higher `margin` that brings the overhead back up to 12.0 % still left 0.086 % late. Odds of 32 save less: 3.4 % overhead instead of 2.9 % without loss and with 20 ms of jitter.
- **One acknowledgement in 50 ms also when coded packets arrive in a row.** With 10 datagrams per second the sender then kept probing while it waited: 13 % more bytes on the way there and 6 % more in all (one run). If such an answer only started the next 50 ms, it was still 5 % in all (six runs).
- **One acknowledgement in 100 ms instead of 50.** Saves another 1 to 4 % of the bytes at 60 datagrams per second; the sender hears of changes in the loss later, and at 10 per second it took 4 % more bytes than 50 ms did.
- **Filling gaps between datagrams out of `max_overhead`.** With a limit of 0.5 it takes the packets away from repair that was asked for: 60 symbols per second, 10 % loss in bursts of 3, simulated, p99 latency 393 ms instead of 217 ms without filling gaps.
- **Sending the packets that fill gaps along with the datagrams instead.** One coded packet with each symbol makes 2.00 % late instead of 1.60 % in the same simulation, and 4.77 % instead of 3.16 % at 20 % loss, for 9 to 15 % fewer coded packets. It would also not stop by itself when there is more to send.
- **Pacing in `delp tunnel`.** On the full link above nothing was dropped by its queue any more, but the datagrams waited 3.1 s in front of the tunnel instead; and at 400 datagrams per second on a link that takes 450, with 2 % loss, 21 % came later than 100 ms instead of 0.4 %. It would have to drop what has waited for too long, and to find a link's capacity from a sender that does not fill it.
- **Random (RLNC) coefficients.** Cauchy guarantees recovery of a full block and Vandermonde does not, but in `delp sim` their residual loss is the same to within 0.002 percentage points across eight scenarios. What limits recovery is the window and the redundancy, not the coefficients.
- **Fully random coefficients for GF(2⁴),** without the Vandermonde structure within 15 symbols. The same for large windows, but worse for small ones: over five million symbols, 0.0070 % residual loss instead of 0.0055 % (2 % loss, FEC 1:10, window 32) and 0.0090 % instead of 0.0075 % (5 %, 1:4, window 15).
- **Dropping the equations of symbols given up on by `max_wait`.** Coded packets still cover those symbols until the encoder hears about it. Without the old equations, the 0.37 % above becomes 1.87 %, and the 1.7 % becomes 3.9 %.
- **Evicting symbols from the encoder's window by age,** so that no repair is spent on symbols past their deadline. With `max_wait` the receiver reports them as done, which removes them already: windows of 128, 256 and 512 symbols, one symbol per ms, all lose or delay 0.39 % at the same overhead.
- **One probe per round trip with exponential back-off in `flush`,** as TCP does. A few answers lost in a row cost seconds: at 10 % loss in bursts of 5, the p99 latency of the last of 20 symbols was 1738 ms, against 400 ms for a coded packet every 20 ms.
- **A proactive rate that grows with the burst length.** Where it would be needed, proactive packets do little: at 10 % loss, a playout delay of 60 ms and a 25 ms one-way delay, which leave no time for repair, raising the margin from 1.25 to 2, for 7 points more overhead, took the symbols lost or late from 1.70 % to 0.31 % with independent losses, but only from 8.95 % to 7.92 % in bursts of 10. With 150 ms, sending repair faster gained as much in bursts of 10 as about 4 points more overhead would have. `margin` is there for those who want to pay for more.
- **Averaging the rate at which packets arrive before looking for congestion by slowing down.** If the machine stalled just then, the rate may be far too low, and it takes seconds to grow again. But flows that share a short queue need such low rates to give way: with an average over 16 reports, four flows on a 1200 packets/s link with a queue of 16 dropped 47 % instead of 4 %. Only after late timers, and as a lower limit, it gained 1 point of use and took the worst case of four flows from 26 % to 57 % dropped.
- **Allowing for how late the sender's own timers were when looking for a queue.** It hides real queues: with a queue of 16 packets, 8 to 12 % of the packets were dropped instead of 5 to 7 %.
- **Slowing down step by step at high loss, and returning to the old rate if that does not help,** so that many paced flows on one link find out together that they caused the loss. On the ten cases it was tuned with, overload with eight flows went from 6 to 1; on 60 other links only from 12 to 9, and a single flow over a link with 50 % random loss used 67 % of it instead of 94 %.
- **Allowing for the time between packets when looking for a queue,** at 2 or 4 packets' worth. It ends the vicious circle of late reports and slowing down, but the 3252 ms above only became 212 and 236 ms; together with the 10 packets per round trip it adds nothing.
- **A minimum of one packet per round trip for pacing** instead of two. Overloads 166 of the 960 random links above instead of 190 (224 with four), but four flows on a 6000 packets/s link with a 20 ms RTT and a queue of 60 lose 35 % instead of 2 %.
- **Receivers that hear each other's feedback** and do not repeat what another one has asked for, as in NORM. Compared with only waiting as long (up to 10 ms), it left out another 26 to 52 % of the feedback of 16 to 128 receivers if they were 1 ms apart, and 10 to 40 % with 5 ms, the most if long waits were more likely than short ones. With 25 ms between them and evenly distributed waits it left out nothing. All feedback would have to go to all receivers for that, which is more packets in all than it saves.
