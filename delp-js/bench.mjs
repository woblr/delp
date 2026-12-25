// Throughput with and without SIMD, for the same workload as `delp bench`: one
// repair packet per symbol, and a fraction of the symbols lost.
//
//     node bench.mjs [runs]

import { readFile } from "node:fs/promises";
import { load } from "./delp.mjs";

const SYMBOLS = 10_000;
const runs = Number(process.argv[2] ?? 5);

const builds = {};
for (const name of ["delp-scalar", "delp"]) {
  builds[name] = await load(readFile(new URL(`${name}.wasm`, import.meta.url)));
}

function xorshift(x) {
  return () => {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    return (x >>> 0) / 2 ** 32;
  };
}

/** MB/s for encoding and decoding. */
function run({ Encoder, Decoder }, symbolSize, window, loss) {
  const random = xorshift(1);
  const symbol = Uint8Array.from({ length: symbolSize }, () => random() * 256);
  const encoder = new Encoder({ symbolSize, window, fec: [1, 1], evictOldest: true });
  const decoder = new Decoder({ symbolSize, window });
  const packets = [];
  const start = performance.now();
  for (let i = 0; i < SYMBOLS; i++) {
    encoder.sendSymbol(symbol);
    for (let packet; (packet = encoder.pollPacket(0)); ) {
      packets.push(packet);
    }
  }
  const encoded = performance.now();
  // Byte 3 is the type of the packet, 0 for a symbol.
  const arrived = packets.filter((packet) => packet[3] !== 0 || random() >= loss);
  const decoding = performance.now();
  let delivered = 0;
  for (const packet of arrived) {
    decoder.receive(packet, 0);
    while (decoder.pollFeedback());
    while (decoder.pollSymbol()) {
      delivered++;
    }
  }
  const end = performance.now();
  encoder.free();
  decoder.free();
  if (delivered !== SYMBOLS) {
    throw new Error(`only ${delivered} symbols delivered`);
  }
  const speed = (ms) => (SYMBOLS * symbolSize) / 1000 / ms;
  return [speed(encoded - start), speed(end - decoding)];
}

console.log(`MB/s, best of ${runs} runs, without -> with SIMD`);
for (const [window, symbolSize, loss] of [
  [8, 1024, 0],
  [64, 1024, 0],
  [64, 1024, 0.1],
  [64, 1024, 0.3],
  [64, 64, 0],
]) {
  const best = { "delp-scalar": [0, 0], delp: [0, 0] };
  for (let i = 0; i < runs; i++) {
    for (const [name, build] of Object.entries(builds)) {
      const speeds = run(build, symbolSize, window, loss);
      best[name] = best[name].map((speed, j) => Math.max(speed, speeds[j]));
    }
  }
  const change = (j) => `${best["delp-scalar"][j].toFixed(0)} -> ${best.delp[j].toFixed(0)}`;
  console.log(
    `window ${window}, ${symbolSize} bytes, ${loss * 100} % loss: ` +
      `encode ${change(0)}, decode ${change(1)}`,
  );
}
