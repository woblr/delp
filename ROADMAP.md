# Roadmap

Changes to recovery behaviour are judged with `delp sim` (use `--runs 100` to compare residual loss below 0.1 %, ten runs are too few); changes to speed with `delp bench`.

## Next

1. **Measure CI against `delp sim`.** Fail when residual loss in a few fixed scenarios gets worse. CI already sends a file through an emulated 10 Mbit/s bottleneck (`slow_link_is_not_flooded`).
2. **Size the proactive rate by burst length as well as loss.** The receiver knows the burst lengths but feedback does not carry them, so this needs a place in the wire format or an estimate from the selective acknowledgments.
3. **Repair the end of a stream in the async transport.** `HybridFecRate` sends repair along with source packets only. When the application stops sending, a lost tail stays lost unless it calls `send_coded`.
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
- `HybridFecRate` allows for the loss of its own repair packets. A 25 ms one-way delay, bursts of 5, a window of 128 and a `max_wait` of 125 ms, a million symbols each; symbols lost or later than 150 ms, and overhead:

  | Loss | Before, margin 1.5 | Before, margin 2 | Now, margin 1.25 (default) | Now, margin 1.5 |
  |---|---|---|---|---|
  | 2 % | 0.029 %, 5.1 % | 0.022 %, 5.9 % | 0.017 %, 5.2 % | 0.015 %, 5.6 % |
  | 5 % | 0.13 %, 11.8 % | 0.083 %, 14.1 % | 0.086 %, 12.0 % | 0.063 %, 13.2 % |
  | 10 % | 0.37 %, 22.1 % | 0.15 %, 26.5 % | 0.20 %, 23.0 % | 0.14 %, 25.1 % |
  | 20 % | 1.18 %, 40.9 % | 0.36 %, 49.4 % | 0.57 %, 43.1 % | 0.31 %, 47.1 % |

  Without a deadline there is nothing to gain in residual loss. `delp send` does without the allowance: at 30 % loss it cost 43 % more coded packets and made a 20 MB file no faster.
- `SessionBuilder::build_adaptive`, for `HybridFecRate` and `LossAwareFeedbackPolicy` without assembling the encoder and decoder by hand. `build` keeps its constant rate: the adaptive one depends on the application processing feedback while it sends.

## Tried or considered, not worth it for now

- **Random (RLNC) coefficients.** Cauchy guarantees recovery of a full block and Vandermonde does not, but in `delp sim` their residual loss is the same to within 0.002 percentage points across eight scenarios. What limits recovery is the window and the redundancy, not the coefficients.
- **Dropping the equations of symbols given up on by `max_wait`.** Coded packets still cover those symbols until the encoder hears about it. Without the old equations, the 0.37 % above becomes 1.87 %, and the 1.7 % becomes 3.9 %.
- **Evicting symbols from the encoder's window by age,** so that no repair is spent on symbols past their deadline. With `max_wait` the receiver reports them as done, which removes them already: windows of 128, 256 and 512 symbols, one symbol per ms, all lose or delay 0.39 % at the same overhead.
