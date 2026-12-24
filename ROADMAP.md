# Roadmap

Changes to recovery behaviour are judged with `delp sim`; changes to speed with `delp bench`.

## Next

1. **Measure CI against `delp sim`.** Fail when residual loss in a few fixed scenarios gets worse.
2. **Make `HybridFecRate` easy to pick.** It needs `Encoder::new` today; the transport and the CLI use a constant rate. Decide whether it should be the default, and size the proactive rate by burst length as well as loss.
3. **Feedback that survives bursts.** With bursty loss on the return path too, one report per 16 packets leaves the sender blind for a long time. Consider sending feedback at once when a gap appears.
4. **Deadline-aware delivery.** `late_recovery` is on or off; real-time media wants "wait at most N ms".
5. **Congestion control and pacing.** Only `NoCongestionControl` exists.
6. **Flow control for `delp send`.** It evicts unacknowledged symbols and so cannot guarantee a transfer.
7. **Session handshake, variable-length payloads.** Both ends must be configured identically today.
8. **Packet authentication**, using an established crate.
9. **AVX2 in CI, GFNI / AVX-512 kernels.**
10. **C and WebAssembly bindings.**

## Done

- Network simulator.
- Late recovery of evicted symbols. With 10 % loss in bursts of 5, FEC 1:2 and a window of 64, residual loss went from 0.28 % to 0.019 % with the same packets. The maximum delivery latency went from 111 to 182 ms.

## Tried or considered, not worth it for now

- **Random (RLNC) coefficients.** Cauchy guarantees recovery of a full block and Vandermonde does not, but in `delp sim` their residual loss is the same to within 0.002 percentage points across eight scenarios. What limits recovery is the window and the redundancy, not the coefficients.
