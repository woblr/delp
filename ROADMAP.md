# Roadmap

Changes to recovery behaviour are judged with `delp sim` (use `--runs 100` to compare residual loss below 0.1 %, ten runs are too few); changes to speed with `delp bench`.

## Next

1. **Measure CI against `delp sim`.** Fail when residual loss in a few fixed scenarios gets worse. CI already sends a file through an emulated 10 Mbit/s bottleneck (`slow_link_is_not_flooded`).
2. **Make `HybridFecRate` easy to pick in `SessionBuilder`.** The CLI uses it, but library users need `Encoder::new`, and `Decoder::new` for `LossAwareFeedbackPolicy`. Decide whether it should be the default, and size the proactive rate by burst length as well as loss.
3. **Tell the encoder about deadlines.** `max_wait` works at the receiver only. The encoder still spends repair packets on symbols that will come too late, and `EvictOldest` goes by window size, not age.
4. **Congestion control for library users.** `delp send` has it (`delp-cli/src/pace.rs`), but the `CongestionControl` trait has no notion of time, so the async transport cannot use it. It also has not been tested for fairness against TCP or other flows, or on a real network.
5. **GF(2⁴) over long distances.** Its Vandermonde coefficients repeat every 15 IDs, so symbols that far apart cannot be told apart by packets that cover both. GF(2⁸) avoids this by choosing which symbols share a packet; with 15 per packet that costs too much. Seeded random coefficients may be the answer here.
6. **Session handshake, variable-length payloads.** Both ends must be configured identically today.
7. **Packet authentication**, using an established crate.
8. **AVX2 in CI, GFNI / AVX-512 kernels.**
9. **C and WebAssembly bindings.**

## Done

- Network simulator.
- Late recovery of evicted symbols. With 10 % loss in bursts of 5, FEC 1:2 and a window of 64, residual loss went from 0.28 % to 0.019 % with the same packets. The maximum delivery latency went from 111 to 182 ms.
- `HybridFecRate` and `LossAwareFeedbackPolicy`. Over a million symbols with 10 % loss in bursts of 5 and a window of 128: 0.005 % residual loss and a p99 latency of 153 ms at 22 % overhead, against 0.35 % and 626 ms for a fixed 1:5 at 20 %.
- Flow control and repair in `delp send`. A transfer completes at any loss rate as long as some packets get through both ways. A 5 MB file at 40 % loss used to fail every time.
- Windows of up to 2040 symbols, with no change to the wire format. A 5 MB file over a 200 ms round trip with 2 % loss takes 1.4 s instead of 8.7 s with `--window 1024`.
- Congestion control in `delp send`. On an emulated 10 Mbit/s link with a 16-packet queue, packets dropped by the queue went from 55 % to 14 %, and a 3 MB file takes 3.1 s instead of 4.8 s. On 50 Mbit/s with a 50 ms round trip, link use went from 32 % to 78 %.
- Deadline-aware delivery (`max_wait`). With 10 % loss in bursts of 5, a 25 ms one-way delay, a window of 128 and FEC 1:4, 5.3 % of the symbols were lost or came later than 150 ms after being sent; with a `max_wait` of 125 ms it is 1.7 %, with the same packets. With `HybridFecRate` it went from 0.91 % to 0.37 %. The limit should be about the playout delay minus the one-way delay: at 100 ms the gain is smaller, and at 5 % loss there is none.

## Tried or considered, not worth it for now

- **Random (RLNC) coefficients.** Cauchy guarantees recovery of a full block and Vandermonde does not, but in `delp sim` their residual loss is the same to within 0.002 percentage points across eight scenarios. What limits recovery is the window and the redundancy, not the coefficients.
- **Dropping the equations of symbols given up on by `max_wait`.** Coded packets still cover those symbols until the encoder hears about it. Without the old equations, the 0.37 % above becomes 1.87 %, and the 1.7 % becomes 3.9 %.
