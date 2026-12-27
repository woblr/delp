// delp for JavaScript: the C interface (../delp-capi/include/delp.h), compiled to
// WebAssembly by build.sh.  Documented in delp.d.mts.

const ERRORS = {
  [-1]: "INVALID_ARGUMENT",
  [-2]: "WINDOW_FULL",
  [-3]: "SIZE",
  [-4]: "PACKET",
  [-5]: "EXHAUSTED",
  [-6]: "INTERNAL",
};

const RECEIVER_STATES = ["unknown", "counts", "left-out"];

export class DelpError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "DelpError";
    this.code = code;
  }
}

async function instantiate(source) {
  source = await source;
  if (source instanceof WebAssembly.Module) {
    return WebAssembly.instantiate(source, {});
  }
  if (typeof Response !== "undefined" && source instanceof Response) {
    if (!source.ok) {
      throw new Error(`cannot load ${source.url}: ${source.status}`);
    }
    // Not instantiateStreaming, which insists on the right Content-Type.
    source = await source.arrayBuffer();
  }
  return (await WebAssembly.instantiate(source, {})).instance;
}

function integer(name, value) {
  if (!Number.isInteger(value) || value < 0 || value > 0xffffffff) {
    throw new RangeError(`${name} must be an integer from 0 to 2^32 - 1`);
  }
  return value;
}

/** From milliseconds, which may be fractional, to microseconds. */
function micros(name, ms) {
  if (typeof ms !== "number" || !(ms >= 0 && ms <= Number.MAX_SAFE_INTEGER / 1000)) {
    throw new RangeError(`${name} must be a time in milliseconds`);
  }
  return BigInt(Math.round(ms * 1000));
}

function choice(name, value, choices) {
  if (!Object.hasOwn(choices, value)) {
    throw new RangeError(`${name} must be one of ${Object.keys(choices).join(", ")}`);
  }
  return choices[value];
}

function bytesOf(data) {
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  if (data instanceof ArrayBuffer) {
    return new Uint8Array(data);
  }
  throw new TypeError("data must be an ArrayBuffer or a view of one");
}

export async function load(source) {
  const { exports: wasm } = await instantiate(source);

  function alloc(len) {
    const at = wasm.delp_alloc(len) >>> 0;
    if (at === 0) {
      throw new RangeError("out of memory");
    }
    return at;
  }

  // For a configuration, or for results: a pointer or a time at OUT, a length at
  // OUT + 8 and an ID at OUT + 12.
  const OUT = alloc(96);
  // For the address of a new encoder or decoder.
  const NEW = alloc(4);
  // For data passed in.
  let input = 0;
  let capacity = 0;

  // Memory that grows gets a new buffer, so do not keep any of these.
  const view = () => new DataView(wasm.memory.buffer);

  function check(code) {
    if (code < 0) {
      const memory = new Uint8Array(wasm.memory.buffer);
      const text = wasm.delp_strerror(code) >>> 0;
      const bytes = memory.slice(text, memory.indexOf(0, text));
      throw new DelpError(ERRORS[code] ?? "INTERNAL", new TextDecoder().decode(bytes));
    }
  }

  /** Make room for `len` bytes at `input`. */
  function reserve(len) {
    if (len > capacity) {
      const larger = Math.max(len, 2 * capacity, 2048);
      const at = alloc(larger);
      wasm.delp_dealloc(input, capacity);
      [input, capacity] = [at, larger];
    }
  }

  /** Copy `data` in.  Returns its address and length. */
  function give(data) {
    const bytes = bytesOf(data);
    reserve(bytes.length);
    new Uint8Array(wasm.memory.buffer).set(bytes, input);
    return [input, bytes.length];
  }

  /** Copy several in, behind a list of their addresses and lengths.  Returns the
   * address of the list and the length of it. */
  function giveAll(list) {
    const all = Array.from(list, bytesOf);
    let at = 8 * all.length;
    reserve(all.reduce((sum, bytes) => sum + bytes.length, at));
    const [memory, entries] = [new Uint8Array(wasm.memory.buffer), view()];
    all.forEach((bytes, i) => {
      entries.setUint32(input + 8 * i, input + at, true);
      entries.setUint32(input + 8 * i + 4, bytes.length, true);
      memory.set(bytes, input + at);
      at += bytes.length;
    });
    return [input, all.length];
  }

  /** Copy out the data that a `poll` function has left at OUT. */
  function take() {
    const at = view().getUint32(OUT, true);
    const len = view().getUint32(OUT + 8, true);
    return new Uint8Array(wasm.memory.buffer).slice(at, at + len);
  }

  const time = () => Number(view().getBigUint64(OUT, true)) / 1000;

  /** Create an encoder or a decoder. */
  function create(construct, options) {
    wasm.delp_config_init(OUT);
    const config = view();
    const int = (offset, name) => {
      if (options[name] !== undefined) {
        config.setUint32(OUT + offset, integer(name, options[name]), true);
      }
    };
    const flag = (offset, name) => {
      if (options[name] !== undefined) {
        config.setUint32(OUT + offset, options[name] ? 1 : 0, true);
      }
    };
    int(0, "symbolSize");
    int(4, "fieldBits");
    int(8, "window");
    if (options.strategy !== undefined) {
      const strategies = { vandermonde: 0, cauchy: 1 };
      config.setUint32(OUT + 12, choice("strategy", options.strategy, strategies), true);
    }
    flag(16, "evictOldest");
    if (options.fec !== undefined) {
      const [repair, symbols] = options.fec;
      if (integer("fec[1]", symbols) === 0) {
        throw new RangeError("fec[1] must not be 0");
      }
      config.setUint32(OUT + 20, integer("fec[0]", repair), true);
      config.setUint32(OUT + 24, symbols, true);
    }
    flag(28, "pacing");
    flag(32, "trim");
    if (options.minRate !== undefined) {
      const rate = options.minRate;
      if (typeof rate !== "number" || !(rate >= 0 && rate < Infinity)) {
        throw new RangeError("minRate must be a number of packets per second");
      }
      config.setFloat64(OUT + 40, rate, true);
    }
    if (options.forgetSilentAfter !== undefined) {
      const limit = micros("forgetSilentAfter", options.forgetSilentAfter);
      config.setBigUint64(OUT + 48, limit, true);
    }
    if (options.maxWait !== undefined) {
      config.setBigUint64(OUT + 56, micros("maxWait", options.maxWait), true);
    }
    int(64, "maxMessageLength");
    flag(68, "unordered");
    flag(72, "joinLate");
    if (options.feedbackWait !== undefined) {
      config.setBigUint64(OUT + 80, micros("feedbackWait", options.feedbackWait), true);
      // Has to be different for each receiver.
      config.setUint32(OUT + 88, Math.random() * 2 ** 32, true);
      config.setUint32(OUT + 92, Math.random() * 2 ** 32, true);
    }
    check(construct(OUT, NEW));
    return view().getUint32(NEW, true);
  }

  class Handle {
    #at;
    #destroy;

    constructor(at, destroy) {
      this.#at = at;
      this.#destroy = destroy;
    }

    get at() {
      if (this.#at === 0) {
        throw new Error("used after free()");
      }
      return this.#at;
    }

    free() {
      const at = this.#at;
      this.#at = 0;
      this.#destroy(at);
    }
  }

  class Encoder {
    #handle;

    constructor(options = {}) {
      this.#handle = new Handle(create(wasm.delp_encoder_new, options), wasm.delp_encoder_free);
    }

    sendMessage(data) {
      check(wasm.delp_encoder_send_message(this.#handle.at, ...give(data)));
    }

    sendMessages(messages) {
      check(wasm.delp_encoder_send_messages(this.#handle.at, ...giveAll(messages)));
    }

    sendSymbol(data) {
      check(wasm.delp_encoder_send_symbol(this.#handle.at, ...give(data)));
    }

    repair() {
      check(wasm.delp_encoder_repair(this.#handle.at));
    }

    pollPacket(now) {
      const at = this.#handle.at;
      return wasm.delp_encoder_poll_packet(at, micros("now", now), OUT, OUT + 8) ? take() : null;
    }

    nextSend() {
      return wasm.delp_encoder_next_send(this.#handle.at, OUT) ? time() : null;
    }

    feedback(packet, now, receiver = 0) {
      const time = micros("now", now);
      const from = BigInt(integer("receiver", receiver));
      check(wasm.delp_encoder_feedback_from(this.#handle.at, from, ...give(packet), time));
    }

    expectReceivers(count) {
      check(wasm.delp_encoder_expect_receivers(this.#handle.at, integer("count", count)));
    }

    removeReceiver(receiver) {
      const from = BigInt(integer("receiver", receiver));
      return wasm.delp_encoder_remove_receiver(this.#handle.at, from) === 1;
    }

    receiverState(receiver) {
      const from = BigInt(integer("receiver", receiver));
      return RECEIVER_STATES[wasm.delp_encoder_receiver_state(this.#handle.at, from)];
    }

    unacknowledgedBy(receiver) {
      const from = BigInt(integer("receiver", receiver));
      return wasm.delp_encoder_unacknowledged_by(this.#handle.at, from) >>> 0;
    }

    get unacknowledged() {
      return wasm.delp_encoder_unacknowledged(this.#handle.at) >>> 0;
    }

    get lossRate() {
      return wasm.delp_encoder_loss_rate(this.#handle.at);
    }

    free() {
      this.#handle.free();
    }
  }

  class Decoder {
    #handle;

    constructor(options = {}) {
      this.#handle = new Handle(create(wasm.delp_decoder_new, options), wasm.delp_decoder_free);
    }

    receive(packet, now) {
      const time = micros("now", now);
      check(wasm.delp_decoder_receive(this.#handle.at, ...give(packet), time));
    }

    nextTimeout() {
      return wasm.delp_decoder_next_timeout(this.#handle.at, OUT) ? time() : null;
    }

    timeout(now) {
      check(wasm.delp_decoder_timeout(this.#handle.at, micros("now", now)));
    }

    pollFeedback() {
      return wasm.delp_decoder_poll_feedback(this.#handle.at, OUT, OUT + 8) ? take() : null;
    }

    pollMessage() {
      return wasm.delp_decoder_poll_message(this.#handle.at, OUT, OUT + 8) ? take() : null;
    }

    pollSymbol() {
      if (!wasm.delp_decoder_poll_symbol(this.#handle.at, OUT + 12, OUT, OUT + 8)) {
        return null;
      }
      return { id: view().getUint32(OUT + 12, true), data: take() };
    }

    get symbolsLost() {
      return Number(wasm.delp_decoder_symbols_lost(this.#handle.at));
    }

    stats() {
      wasm.delp_decoder_stats(this.#handle.at, OUT);
      const stats = view();
      const field = (offset) => Number(stats.getBigUint64(OUT + offset, true));
      return {
        received: field(0),
        recovered: field(8),
        lost: field(16),
        recoveryTime: field(24) / 1000,
        sourcePackets: field(32),
        codedPackets: field(40),
      };
    }

    recoveryQuantile(fraction) {
      if (!(fraction >= 0 && fraction <= 1)) {
        throw new RangeError("fraction must be a number from 0 to 1");
      }
      return wasm.delp_decoder_recovery_quantile(this.#handle.at, fraction, OUT) ? time() : null;
    }

    recoveredWithin(limit) {
      return Number(wasm.delp_decoder_recovered_within(this.#handle.at, micros("limit", limit)));
    }

    free() {
      this.#handle.free();
    }
  }

  return { Encoder, Decoder };
}
