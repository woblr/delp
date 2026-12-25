# Roadmap

Changes to recovery behaviour are judged with `delp sim` (use `--runs 100` to compare residual loss below 0.1 %, ten runs are too few); changes to speed with `delp bench`.

## Next

1. **Pacing on shared links.** Up to four paced flows share the links in the tests evenly. On 960 random links (500–10 000 packets/s, 8–200 ms RTT, queues from 12 packets to 4 round trips, 1–8 flows, simulated) more than 20 % of the packets are dropped in 0 of 160 cases with one flow, 7 with two, 13 with three and 81 with eight: with several flows a queue that never empties hides what the round trip would be without it. Next to a modelled TCP flow a paced one gets only 1–12 % of a link with a long queue. Real networks and real TCP are untested. All of that has to come before turning pacing on by default.
2. **GF(2⁴) over long distances.** Its Vandermonde coefficients repeat every 15 IDs, so symbols that far apart cannot be told apart by packets that cover both. GF(2⁸) avoids this by choosing which symbols share a packet; with 15 per packet that costs too much. Seeded random coefficients may be the answer here.
3. **Forward secrecy.** Sessions with a key derive theirs from the shared key alone, so whoever gets it can decrypt what was recorded before. An established protocol such as Noise would replace delp's own handshake, but it needs the two ends to agree on who starts.
4. **AVX2 in CI, GFNI / AVX-512 kernels.**
5. **WebAssembly bindings, and the pacer in the C interface.**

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
- Encryption and authentication with a shared key (`SessionBuilder::key` and `SecureSocket`, feature `secure`; `--key-file` of `delp send` and `delp recv`).
- Messages of any length (`send_message` / `recv_message`). Each starts in a symbol of its own, which wastes the rest of the last symbol but keeps a lost symbol from damaging a second message. Packing several short messages into one symbol is not done.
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

## Tried or considered, not worth it for now

- **Random (RLNC) coefficients.** Cauchy guarantees recovery of a full block and Vandermonde does not, but in `delp sim` their residual loss is the same to within 0.002 percentage points across eight scenarios. What limits recovery is the window and the redundancy, not the coefficients.
- **Dropping the equations of symbols given up on by `max_wait`.** Coded packets still cover those symbols until the encoder hears about it. Without the old equations, the 0.37 % above becomes 1.87 %, and the 1.7 % becomes 3.9 %.
- **Evicting symbols from the encoder's window by age,** so that no repair is spent on symbols past their deadline. With `max_wait` the receiver reports them as done, which removes them already: windows of 128, 256 and 512 symbols, one symbol per ms, all lose or delay 0.39 % at the same overhead.
- **One probe per round trip with exponential back-off in `flush`,** as TCP does. A few answers lost in a row cost seconds: at 10 % loss in bursts of 5, the p99 latency of the last of 20 symbols was 1738 ms, against 400 ms for a coded packet every 20 ms.
- **A proactive rate that grows with the burst length.** Where it would be needed, proactive packets do little: at 10 % loss, a playout delay of 60 ms and a 25 ms one-way delay, which leave no time for repair, raising the margin from 1.25 to 2, for 7 points more overhead, took the symbols lost or late from 1.70 % to 0.31 % with independent losses, but only from 8.95 % to 7.92 % in bursts of 10. With 150 ms, sending repair faster gained as much in bursts of 10 as about 4 points more overhead would have. `margin` is there for those who want to pay for more.
- **Slowing down step by step at high loss, and returning to the old rate if that does not help,** so that many paced flows on one link find out together that they caused the loss. On the ten cases it was tuned with, overload with eight flows went from 6 to 1; on 60 other links only from 12 to 9, and a single flow over a link with 50 % random loss used 67 % of it instead of 94 %.
- **A minimum of one packet per round trip for pacing** instead of two. Overloads 166 of the 960 random links above instead of 190 (224 with four), but four flows on a 6000 packets/s link with a 20 ms RTT and a queue of 60 lose 35 % instead of 2 %.
