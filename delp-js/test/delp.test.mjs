import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { DelpError, load } from "../delp.mjs";

const file = (name) => readFile(new URL(`../${name}`, import.meta.url));
const simd = await load(file("delp.wasm"));
const scalar = await load(file("delp-scalar.wasm"));

function generator(seed) {
  let x = seed;
  return () => {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    return (x >>> 0) / 2 ** 32;
  };
}

const bytes = (random, length) => Uint8Array.from({ length }, () => random() * 256);

function* drain(poll) {
  for (let item; (item = poll()) !== null; ) {
    yield item;
  }
}

const code = (code) => (error) => error instanceof DelpError && error.code === code;

/** Send `messages` over a link in virtual time, one every `every` ms.  Its queue
 * holds `queue` packets and lets `rate` of them through per ms.  Returns what
 * arrives, how long it takes and the fraction of packets the queue dropped. */
function transfer(messages, encoderOptions, decoderOptions, { every, loss, rate, queue }) {
  const { Encoder, Decoder } = simd;
  const encoder = new Encoder(encoderOptions);
  const decoder = new Decoder(decoderOptions);
  const random = generator(7);
  // Not 0, as with any real clock.
  const start = 1e9;
  const [forward, back, received] = [[], [], []];
  let [sent, dropped, next, freeAt, repairAt] = [0, 0, 0, start, start];
  let now = start;
  for (; received.length < messages.length; now += 0.5) {
    assert(now - start < 60_000, `stuck after ${received.length} messages`);
    while (back[0]?.at <= now) {
      encoder.feedback(back.shift().packet, now);
    }
    if (next < messages.length && now >= start + next * every) {
      try {
        encoder.sendMessage(messages[next]);
        next++;
      } catch (error) {
        if (error.code !== "WINDOW_FULL") throw error;
      }
    }
    if (now >= repairAt && next === messages.length) {
      encoder.repair();
      repairAt = now + 20;
    }
    for (const packet of drain(() => encoder.pollPacket(now))) {
      sent++;
      freeAt = Math.max(freeAt, now);
      if ((freeAt - now) * rate >= queue) {
        dropped++;
        continue;
      }
      freeAt += 1 / rate;
      if (random() >= loss) {
        forward.push({ at: freeAt + 25, packet });
      }
    }
    while (forward[0]?.at <= now) {
      decoder.receive(forward.shift().packet, now);
    }
    if (decoder.nextTimeout() !== null && decoder.nextTimeout() <= now) {
      decoder.timeout(now);
    }
    for (const packet of drain(() => decoder.pollFeedback())) {
      if (random() >= loss) {
        back.push({ at: now + 25, packet });
      }
    }
    received.push(...drain(() => decoder.pollMessage()));
  }
  assert.equal(decoder.symbolsLost, 0);
  encoder.free();
  decoder.free();
  return { received, took: now - start, dropped: dropped / sent };
}

test("messages arrive over a lossy link", () => {
  const random = generator(1);
  const messages = Array.from({ length: 500 }, () => bytes(random, Math.floor(random() * 3000)));
  for (const options of [{}, { fieldBits: 4 }, { strategy: "cauchy" }, { fec: [1, 2] }]) {
    const link = { every: 2, loss: 0.1, rate: 20, queue: 1000 };
    const { received } = transfer(messages, options, { fieldBits: options.fieldBits }, link);
    assert.deepEqual(received, messages);
  }
});

test("pacing does not flood a slow link", () => {
  const random = generator(2);
  const messages = Array.from({ length: 3000 }, () => bytes(random, 100));
  const link = { every: 0, loss: 0, rate: 1.2, queue: 16 };
  const run = (pacing) => transfer(messages, { symbolSize: 128, pacing }, { symbolSize: 128 }, link);
  const [without, paced] = [run(false), run(true)];
  assert(without.dropped > 0.3, `${without.dropped}`);
  assert(paced.dropped < 0.15, `${paced.dropped}`);
  // At least 2500 ms.
  assert(paced.took < 3200, `${paced.took}`);
  assert.deepEqual(paced.received, messages);
});

// The portable code is tested against a reference in Rust.  The kernels for
// WebAssembly are not, as those tests do not run there.
test("SIMD computes the same as portable code", () => {
  const random = generator(3);
  const sizes = [...Array(70).keys()].map((i) => i + 1).concat(128, 1000, 1200, 1455);
  for (const symbolSize of sizes) {
    for (const fieldBits of [8, 4]) {
      for (const strategy of ["vandermonde", "cauchy"]) {
        // Cauchy coefficients for GF(2^4) allow no more.
        const window = 1 + Math.floor(random() * 7);
        const options = { symbolSize, fieldBits, strategy, window, fec: [1, 1], evictOldest: true };
        const encoders = [new simd.Encoder(options), new scalar.Encoder(options)];
        const decoders = [simd, scalar].map((delp) => new delp.Decoder({ symbolSize, fieldBits }));
        const symbols = Array.from({ length: 40 }, () => bytes(random, symbolSize));
        const delivered = [[], []];
        for (const symbol of symbols) {
          const [packets, expected] = encoders.map((encoder) => {
            encoder.sendSymbol(symbol);
            return [...drain(() => encoder.pollPacket(0))];
          });
          assert.deepEqual(packets, expected, `${JSON.stringify(options)}`);
          for (const packet of packets) {
            if (random() < 0.25) continue;
            decoders.forEach((decoder, i) => {
              decoder.receive(packet, 0);
              delivered[i].push(...drain(() => decoder.pollSymbol()));
            });
          }
        }
        assert.deepEqual(delivered[0], delivered[1]);
        for (const { id, data } of delivered[0]) {
          assert.deepEqual(data, symbols[id]);
        }
        [...encoders, ...decoders].forEach((it) => it.free());
      }
    }
  }
});

test("SIMD and portable code send the same with large windows", () => {
  // Coded packets over many symbols are computed in other ways than those over
  // a few.  The window fills up, so that every number of symbols occurs.
  const random = generator(5);
  for (const fieldBits of [4, 8]) {
    for (const symbolSize of [40, 255, 256, 1213]) {
      const options = { symbolSize, fieldBits, window: 255, fec: [1, 1], evictOldest: true };
      const encoders = [new simd.Encoder(options), new scalar.Encoder(options)];
      const decoder = new simd.Decoder({ symbolSize, fieldBits });
      const symbols = Array.from({ length: 260 }, () => bytes(random, symbolSize));
      const delivered = [];
      for (const symbol of symbols) {
        const [packets, expected] = encoders.map((encoder) => {
          encoder.sendSymbol(symbol);
          return [...drain(() => encoder.pollPacket(0))];
        });
        assert.deepEqual(packets, expected, `${JSON.stringify(options)}`);
        for (const packet of packets) {
          if (random() < 0.25) continue;
          decoder.receive(packet, 0);
          delivered.push(...drain(() => decoder.pollSymbol()));
        }
      }
      assert(delivered.length > 200, `only ${delivered.length} symbols`);
      for (const { id, data } of delivered) {
        assert.deepEqual(data, symbols[id]);
      }
      [...encoders, decoder].forEach((it) => it.free());
    }
  }
});

test("memory may grow and is released", () => {
  const random = generator(4);
  const message = bytes(random, 20_000_000);
  const options = { symbolSize: 16_385, window: 1300, maxMessageLength: message.length };
  const encoder = new simd.Encoder(options);
  const decoder = new simd.Decoder(options);
  encoder.sendMessage(message);
  for (const packet of drain(() => encoder.pollPacket(0))) {
    decoder.receive(packet, 0);
  }
  const received = decoder.pollMessage();
  assert.equal(Buffer.compare(received, message), 0);
  encoder.free();
  decoder.free();
  // 6 GB if nothing was released, more than there can be.
  for (let i = 0; i < 300; i++) {
    const encoder = new simd.Encoder(options);
    encoder.sendMessage(message);
    encoder.free();
  }
});

test("deadlines", () => {
  const encoder = new simd.Encoder({ symbolSize: 4, fec: [0, 1] });
  const decoder = new simd.Decoder({ symbolSize: 4, maxWait: 100.5 });
  const packets = [1, 2, 3].map((i) => {
    encoder.sendSymbol(Uint8Array.of(i, i, i, i));
    return encoder.pollPacket(0);
  });
  assert.equal(encoder.nextSend(), null);
  decoder.receive(packets[0], 1000);
  decoder.receive(packets[2], 1001);
  assert.equal(decoder.pollSymbol().id, 0);
  assert.equal(decoder.pollSymbol(), null);
  assert.equal(decoder.nextTimeout(), 1101.5);
  decoder.timeout(1101.4);
  assert.equal(decoder.pollSymbol(), null);
  decoder.timeout(1101.5);
  assert.deepEqual(decoder.pollSymbol(), { id: 2, data: Uint8Array.of(3, 3, 3, 3) });
  assert.equal(decoder.symbolsLost, 1);
});

test("statistics", () => {
  const encoder = new simd.Encoder({ symbolSize: 4, fec: [0, 1] });
  const decoder = new simd.Decoder({ symbolSize: 4 });
  const nothing = {
    received: 0,
    recovered: 0,
    lost: 0,
    recoveryTime: 0,
    sourcePackets: 0,
    codedPackets: 0,
  };
  assert.deepEqual(decoder.stats(), nothing);
  assert.equal(decoder.recoveryQuantile(0.99), null);
  const packets = [1, 2, 3].map((i) => {
    encoder.sendSymbol(Uint8Array.of(i, i, i, i));
    return encoder.pollPacket(0);
  });
  encoder.repair();
  decoder.receive(packets[0], 1000);
  decoder.receive(packets[2], 1010);
  decoder.receive(packets[2], 1011);
  decoder.receive(encoder.pollPacket(0), 1030.5);
  assert.deepEqual(decoder.stats(), {
    received: 2,
    recovered: 1,
    lost: 0,
    recoveryTime: 20.5,
    sourcePackets: 3,
    codedPackets: 1,
  });
  const longest = decoder.recoveryQuantile(1);
  assert.ok(longest >= 20.5 && longest <= 25.625, `${longest}`);
  assert.deepEqual([10, 20, longest].map((ms) => decoder.recoveredWithin(ms)), [0, 0, 1]);
  assert.throws(() => decoder.recoveryQuantile(99), RangeError);
});

test("acknowledgments empty the window", () => {
  const encoder = new simd.Encoder({ window: 2 });
  const decoder = new simd.Decoder();
  encoder.sendMessage(new ArrayBuffer(5));
  encoder.sendMessage(new DataView(new ArrayBuffer(9), 2, 3));
  assert.throws(() => encoder.sendMessage(new Uint8Array(1)), code("WINDOW_FULL"));
  assert.equal(encoder.unacknowledged, 2);
  encoder.repair();
  for (const packet of drain(() => encoder.pollPacket(0))) {
    decoder.receive(packet, 0);
  }
  assert.deepEqual([...drain(() => decoder.pollMessage())].map((m) => m.length), [5, 3]);
  // A repair packet is answered within 10 ms.
  assert.equal(decoder.nextTimeout(), 10);
  decoder.timeout(10);
  const feedback = [...drain(() => decoder.pollFeedback())];
  assert(feedback.length > 0);
  feedback.forEach((packet) => encoder.feedback(packet, 10));
  assert.equal(encoder.unacknowledged, 0);
  assert.equal(encoder.lossRate, 0);
});

test("unordered messages do not wait for a lost one", () => {
  const { Encoder, Decoder } = simd;
  const encoder = new Encoder({ symbolSize: 50, fec: [0, 1] });
  for (const length of [1, 120, 2]) {
    encoder.sendMessage(new Uint8Array(length));
  }
  const packets = [...drain(() => encoder.pollPacket(0))];
  assert.equal(packets.length, 5);
  for (const [unordered, expected] of [
    [true, [[], [2], [], [120], [1]]],
    [false, [[], [], [], [], [1, 120, 2]]],
  ]) {
    const decoder = new Decoder({ symbolSize: 50, unordered });
    const got = [1, 4, 3, 2, 0].map((i) => {
      decoder.receive(packets[i], 0);
      return [...drain(() => decoder.pollMessage())].map((m) => m.length);
    });
    assert.deepEqual(got, expected);
    decoder.free();
  }
  encoder.free();
});

test("several messages share symbols", () => {
  const { Encoder, Decoder } = simd;
  const random = generator(5);
  // The second list needs more memory for its arguments than the first.
  for (const lengths of [[], [10, 0, 82, 1, 250, 98, 5, 6], Array(3000).fill(8)]) {
    const messages = lengths.map((length) => bytes(random, length));
    const encoder = new Encoder({ symbolSize: 100, window: 300, fec: [0, 1] });
    const decoder = new Decoder({ symbolSize: 100 });
    encoder.sendMessages(messages.values());
    const packets = [...drain(() => encoder.pollPacket(0))];
    assert.equal(packets.length, { 0: 0, 8: 7, 3000: 300 }[lengths.length]);
    for (const packet of packets) {
      decoder.receive(packet, 0);
    }
    assert.deepEqual([...drain(() => decoder.pollMessage())], messages);
    encoder.free();
    decoder.free();
  }
  const encoder = new Encoder({ symbolSize: 100, window: 1, fec: [0, 1] });
  const [one, long] = [new Uint8Array(1), new Uint8Array(98)];
  assert.throws(() => encoder.sendMessages([one, long]), code("SIZE"));
  assert.throws(() => encoder.sendMessages([one, "text"]), TypeError);
  assert.throws(() => encoder.sendMessages(one), TypeError);
  assert.equal(encoder.unacknowledged, 0);
  encoder.sendMessages([one, one]);
  assert.throws(() => encoder.sendMessages([one]), code("WINDOW_FULL"));
  assert.equal(encoder.unacknowledged, 1);
  encoder.free();
});

test("trimmed packets are as long as their messages", () => {
  const { Encoder, Decoder } = simd;
  const lengths = [1, 700, 40];
  const sizes = (trim) => {
    const encoder = new Encoder({ symbolSize: 1000, fec: [0, 1], trim });
    // A setting next to `trim` in memory, and the two after it.
    const decoder = new Decoder({ symbolSize: 1000, maxWait: 50, maxMessageLength: 700, unordered: true });
    for (const length of lengths) {
      encoder.sendMessage(new Uint8Array(length).fill(7));
    }
    encoder.repair();
    const packets = [...drain(() => encoder.pollPacket(0))];
    // The second one gets lost.
    for (const i of [0, 2, 3]) {
      decoder.receive(packets[i], 0);
    }
    const got = [...drain(() => decoder.pollMessage())];
    assert.deepEqual(got.map((m) => m.length), [1, 40, 700]);
    assert(got.every((m) => m.every((byte) => byte === 7)));
    encoder.free();
    decoder.free();
    return packets.map((packet) => packet.length);
  };
  const [full, trimmed] = [sizes(false), sizes(true)];
  assert.deepEqual(full.map((size, i) => size - trimmed[i]), [997, 298, 958, 298]);
});

test("several receivers", () => {
  const { Encoder, Decoder } = simd;
  // Each packet reaches only some of the receivers, and one of them comes later.
  // Numbers that a signed integer cannot hold.
  const ids = [1, 2 ** 32 - 1, 2 ** 31];
  for (const [pacing, feedbackWait] of [[false, 0], [true, 0], [false, 10], [true, 10]]) {
    const random = generator(8);
    const encoder = new Encoder({ symbolSize: 100, pacing });
    encoder.expectReceivers(2);
    const receivers = ids.map((id, i) => ({
      id,
      decoder: new Decoder({ symbolSize: 100, feedbackWait, joinLate: i === 2 }),
      joins: i === 2 ? 500 : 0,
      got: [],
    }));
    const back = [];
    let [now, next] = [1000, 0];
    for (; next < 1000 || encoder.unacknowledged > 0; now++) {
      assert(now < 60_000, "stuck");
      if (next < 1000) {
        try {
          encoder.sendMessage(Uint8Array.of(next >> 8, next));
          next++;
        } catch (error) {
          if (error.code !== "WINDOW_FULL") throw error;
        }
      } else if (now % 20 === 0) {
        encoder.repair();
      }
      while (back[0]?.at <= now) {
        const { packet, id } = back.shift();
        encoder.feedback(packet, now, id);
      }
      const packets = [...drain(() => encoder.pollPacket(now))];
      for (const { id, decoder, got } of receivers.filter((r) => next > r.joins)) {
        for (const packet of packets) {
          if (random() >= 0.1) decoder.receive(packet, now);
        }
        if (decoder.nextTimeout() !== null && decoder.nextTimeout() <= now) {
          decoder.timeout(now);
        }
        for (const packet of drain(() => decoder.pollFeedback())) {
          back.push({ at: now + 20, packet, id });
        }
        got.push(...[...drain(() => decoder.pollMessage())].map(([a, b]) => a * 256 + b));
      }
    }
    for (const { id, decoder, joins, got } of receivers) {
      // Everything, from the first one that arrived on.  With pacing, up to a window
      // of earlier ones was still waiting to be sent.
      const first = got[0];
      const earliest = pacing ? joins - 128 : joins;
      assert(joins ? first >= earliest && first < joins + 20 : first === 0, `${first}`);
      assert.deepEqual(got, Array.from({ length: 1000 - first }, (_, i) => first + i));
      assert.equal(encoder.unacknowledgedBy(id), 0);
      decoder.free();
    }

    // One leaves.
    encoder.sendMessage(new Uint8Array(1));
    assert.equal(encoder.unacknowledgedBy(ids[1]), 1);
    assert.equal(encoder.removeReceiver(5), false);
    assert.equal(encoder.removeReceiver(ids[1]), true);
    assert.equal(encoder.removeReceiver(ids[1]), false);
    assert.equal(encoder.unacknowledged, 1);
    encoder.free();
  }
});

/** 6000 symbols as fast as possible to three receivers with a 25 ms one-way delay.  The
 * link of the first one takes `rate` packets per ms with a queue of 64, and it is gone
 * from `leaves` symbols on.  Returns how long it takes, how much of it arrives where, and
 * what the encoder makes of the first receiver at the end. */
function toThree(options, { rate = Infinity, leaves = Infinity }) {
  const { Encoder, Decoder } = simd;
  const count = 6000;
  const encoder = new Encoder({ symbolSize: 100, ...options });
  encoder.expectReceivers(3);
  const receivers = [0, 1, 2].map((id) => ({
    id,
    decoder: new Decoder({ symbolSize: 100, unordered: true }),
    there: [],
    back: [],
    got: 0,
  }));
  const start = 1000;
  let [now, sent, freeAt, repairAt] = [start, 0, start, start];
  for (; (sent < count || encoder.unacknowledged > 0) && now < 21_000; now += 0.5) {
    for (const { id, back } of receivers) {
      while (back[0]?.at <= now) encoder.feedback(back.shift().packet, now, id);
    }
    try {
      for (; sent < count; sent++) {
        encoder.sendSymbol(new Uint8Array(100));
        repairAt = now + 20;
      }
    } catch (error) {
      if (error.code !== "WINDOW_FULL") throw error;
    }
    if (now >= repairAt) {
      encoder.repair();
      repairAt = now + 20;
    }
    for (const packet of drain(() => encoder.pollPacket(now))) {
      for (const { id, there } of receivers) {
        let at = now + 25;
        if (id === 0) {
          freeAt = Math.max(freeAt, now);
          if (sent >= leaves || (freeAt - now) * rate >= 64) continue;
          freeAt += 1 / rate;
          at = freeAt + 25;
        }
        there.push({ at, packet });
      }
    }
    for (const receiver of receivers) {
      const { id, decoder, there, back } = receiver;
      while (there[0]?.at <= now) decoder.receive(there.shift().packet, now);
      if (decoder.nextTimeout() !== null && decoder.nextTimeout() <= now) decoder.timeout(now);
      for (const packet of drain(() => decoder.pollFeedback())) {
        if (id !== 0 || sent < leaves) back.push({ at: now + 25, packet });
      }
      receiver.got += [...drain(() => decoder.pollSymbol())].length;
    }
  }
  const result = {
    took: now - start,
    got: receivers.map(({ got }) => got),
    state: encoder.receiverState(0),
  };
  encoder.free();
  receivers.forEach(({ decoder }) => decoder.free());
  return result;
}

test("a slow receiver does not hold up the others", () => {
  const all = toThree({ pacing: true }, { rate: 0.5 });
  assert.deepEqual([all.got, all.state], [[6000, 6000, 6000], "counts"]);
  assert(all.took > 11_000, `${all.took}`);
  const fast = toThree({ pacing: true, minRate: 1000 }, { rate: 0.5 });
  assert.deepEqual([fast.got.slice(1), fast.state], [[6000, 6000], "left-out"]);
  assert(fast.got[0] < 6000 && fast.took < 0.7 * all.took, `${fast.got[0]}, ${fast.took}`);
});

test("a receiver that has left does not hold up the others", () => {
  for (const pacing of [false, true]) {
    const stuck = toThree({ pacing }, { leaves: 1000 });
    assert(stuck.took === 20_000 && stuck.got[1] < 2000, `${stuck.took}, ${stuck.got}`);
    assert.equal(stuck.state, "counts");
    const goesOn = toThree({ pacing, forgetSilentAfter: 500 }, { leaves: 1000 });
    assert.deepEqual([goesOn.got.slice(1), goesOn.state], [[6000, 6000], "unknown"]);
    assert(goesOn.took < 5000, `${goesOn.took}`);
  }
});

test("wrong arguments", () => {
  const { Encoder, Decoder } = simd;
  assert.throws(() => new Encoder({ symbolSize: 0 }), code("INVALID_ARGUMENT"));
  assert.throws(() => new Encoder({ fieldBits: 5 }), code("INVALID_ARGUMENT"));
  assert.throws(() => new Encoder({ strategy: "cauchy", window: 129 }), code("INVALID_ARGUMENT"));
  for (const options of [
    { symbolSize: -1 },
    { symbolSize: 1.5 },
    { window: "8" },
    { window: 2 ** 32 },
    { strategy: "toString" },
    { fec: [1, 0] },
    { minRate: -1 },
    { minRate: Infinity },
    { forgetSilentAfter: NaN },
  ]) {
    assert.throws(() => new Encoder(options), RangeError);
  }
  assert.throws(() => new Decoder({ maxWait: -1 }), RangeError);
  assert.throws(() => new Decoder({ feedbackWait: -1 }), RangeError);

  const large = new Encoder({ symbolSize: 16_386 });
  assert.throws(() => large.sendMessage(new Uint8Array(1)), code("SIZE"));

  const encoder = new Encoder({ symbolSize: 10, window: 4 });
  assert.throws(() => encoder.sendSymbol(new Uint8Array(9)), code("SIZE"));
  assert.throws(() => encoder.sendMessage(new Uint8Array(33)), code("SIZE"));
  assert.throws(() => encoder.sendMessage("text"), TypeError);
  assert.throws(() => encoder.feedback(new Uint8Array(50), 0), code("PACKET"));
  assert.throws(() => encoder.feedback(new Uint8Array(50), 0, -1), RangeError);
  assert.throws(() => encoder.expectReceivers(1.5), RangeError);
  assert.throws(() => encoder.removeReceiver(), RangeError);
  assert.throws(() => encoder.receiverState(-1), RangeError);
  assert.throws(() => encoder.pollPacket(), RangeError);
  assert.throws(() => encoder.pollPacket(NaN), RangeError);
  const decoder = new Decoder({ symbolSize: 10 });
  assert.throws(() => decoder.receive(new Uint8Array(0), 0), code("PACKET"));

  // None of that has done any harm.
  encoder.sendMessage(new Uint8Array(32));
  for (const packet of drain(() => encoder.pollPacket(0))) {
    decoder.receive(packet, 0);
  }
  assert.equal(decoder.pollMessage().length, 32);

  encoder.free();
  encoder.free();
  assert.throws(() => encoder.repair(), /free/);
});
