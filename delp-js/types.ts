// Checked by CI with the TypeScript compiler, not run: uses everything that
// delp.d.mts declares.

import { DelpError, load } from "./delp.mjs";
import type { Decoder, DecoderOptions, DecoderStats, Delp, Encoder, EncoderOptions, ReceiverState } from "./delp.mjs";

export async function use(channel: { send(data: Uint8Array): void }): Promise<void> {
  const delp: Delp = await load(fetch("delp.wasm"));
  await load(new Uint8Array(0));
  const sending: EncoderOptions = { symbolSize: 1200, fec: [1, 4], strategy: "cauchy", pacing: true, trim: true, minRate: 500, forgetSilentAfter: 2000 };
  const receiving: DecoderOptions = { symbolSize: 1200, fieldBits: 8, maxWait: 100, unordered: true, joinLate: true, feedbackWait: 10 };
  const encoder: Encoder = new delp.Encoder(sending);
  const decoder: Decoder = new delp.Decoder(receiving);
  try {
    encoder.sendMessage(new TextEncoder().encode("hello"));
    encoder.sendMessages([new Uint8Array(3), new ArrayBuffer(4)]);
    encoder.repair();
  } catch (error) {
    if (!(error instanceof DelpError) || error.code !== "WINDOW_FULL") throw error;
  }
  const packet: Uint8Array | null = encoder.pollPacket(performance.now());
  if (packet) {
    channel.send(packet);
    decoder.receive(packet, performance.now());
  }
  encoder.expectReceivers(2);
  encoder.feedback(new Uint8Array(9), performance.now(), 1);
  const state: ReceiverState = encoder.receiverState(1);
  const left: boolean = encoder.removeReceiver(1);
  console.log(state, left, encoder.unacknowledgedBy(0));
  const times: (number | null)[] = [encoder.nextSend(), decoder.nextTimeout()];
  const id: number | undefined = decoder.pollSymbol()?.id;
  const rest: number = encoder.unacknowledged + encoder.lossRate + decoder.symbolsLost;
  console.log(times, id, rest, decoder.pollMessage(), decoder.pollFeedback());
  const stats: DecoderStats = decoder.stats();
  const slowest: number | null = decoder.recoveryQuantile(0.99);
  console.log(stats.recovered - decoder.recoveredWithin(50), stats.recoveryTime, slowest);
  // @ts-expect-error: no such strategy.
  new delp.Encoder({ strategy: "random" });
  encoder.free();
  decoder.free();
}
