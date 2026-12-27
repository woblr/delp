/**
 * delp: a sliding-window erasure code for lossy networks.
 *
 * This is the codec without any I/O.  You send and receive the packets, over
 * anything that keeps their boundaries: WebRTC data channels that are neither
 * ordered nor reliable, WebTransport datagrams, UDP sockets in Node.js.  Times
 * are in milliseconds on any clock that does not go back, such as
 * `performance.now()`.  The two ends need not have the same time.
 *
 *     sender                                  receiver
 *     encoder.sendMessage()
 *     encoder.pollPacket()  -- your network -> decoder.receive()
 *                                             decoder.pollMessage()
 *     encoder.feedback()    <- your network -- decoder.pollFeedback()
 *
 * Packets may get lost, repeated or reordered on the way, but damaged ones must
 * be dropped.  They are neither encrypted nor authenticated.
 *
 * One encoder can serve several receivers: send every packet to all of them, and
 * tell `feedback()` which one an answer comes from.  A repair packet then makes up
 * for a different loss at each of them.
 */

export type DelpErrorCode =
  /** A setting that is out of range. */
  | "INVALID_ARGUMENT"
  /** The receiver has to acknowledge something first.  Nothing was sent. */
  | "WINDOW_FULL"
  /** A symbol of the wrong size, or a message that needs more symbols than the
   * window holds. */
  | "SIZE"
  /** Not a valid packet, or one that does not fit the configuration.  Drop it
   * and go on. */
  | "PACKET"
  /** All 2^32 - 1 symbols of a session have been sent. */
  | "EXHAUSTED"
  /** A bug in delp. */
  | "INTERNAL";

export class DelpError extends Error {
  readonly code: DelpErrorCode;
}

export interface CommonOptions {
  /** Bytes per symbol, 1 to 65535 (default: 1024).  Must be the same at both
   * ends.  Packets are up to about 40 bytes larger with "vandermonde" and a
   * window of up to 255 symbols whose IDs have no gaps, otherwise more.  Messages
   * need 3 to 16385. */
  symbolSize?: number;
  /** Must be the same at both ends (default: 8). */
  fieldBits?: 8 | 4;
}

export interface EncoderOptions extends CommonOptions {
  /** Symbols kept for repair (default: 128).  Should hold more than one round
   * trip's worth. */
  window?: number;
  /** "cauchy" allows windows of up to 128 symbols (default: "vandermonde"). */
  strategy?: "vandermonde" | "cauchy";
  /** Whether a full window drops its oldest symbol instead of refusing new ones
   * (default: false). */
  evictOldest?: boolean;
  /** Repair packets per symbols, for example `[1, 4]`.  By default their number
   * follows the loss that the receiver reports. */
  fec?: [repair: number, symbols: number];
  /** Whether to send no faster than the link can take, as measured from what the
   * receiver reports (default: false).  `pollPacket()` then holds packets back,
   * and `nextSend()` tells until when. */
  pacing?: boolean;
  /** Whether to leave zeros at the end of a symbol out of its packets, so that
   * messages that do not fill their symbols take less bandwidth (default: false).
   * The decoder needs no setting, but has to be of a version that knows this.
   * The length of a packet then tells the length of the data in it. */
  trim?: boolean;
  /** With `pacing` and several receivers: leave out those whose links take fewer packets
   * per second than this, repair included, instead of slowing down to them (default: 0,
   * for never).  One that is left out loses what its link cannot take, and nothing is
   * repaired for it or kept in the window for it.  It takes a few seconds to tell that a
   * link is too slow.  A receiver counts again once it has received nearly everything for
   * a second or more, but has missed symbols for good.  At least one that seems to be
   * faster has to be left.  `receiverState()` tells who is left out. */
  minRate?: number;
  /** With several receivers: forget one that has not answered repair packets for so many
   * milliseconds while others have, as `removeReceiver()` does (default: 0, for never).
   * Takes at least 16 answers of others.  Nobody is forgotten because all are silent, nor
   * one that was never heard from.  Should be several times the longest round trip, and
   * as long as the longest outage of a single receiver to get over: one that comes back
   * later may have missed symbols for good. */
  forgetSilentAfter?: number;
}

export interface DecoderOptions extends CommonOptions {
  /** Size of the encoder's window, if it is more than 512 symbols. */
  window?: number;
  /** Longest time in milliseconds to hold back what has arrived because
   * something before it is missing (default: no limit). */
  maxWait?: number;
  /** Longest message to accept, in bytes (default: 16 MiB). */
  maxMessageLength?: number;
  /** Whether to deliver each message or symbol as soon as it is there, even if
   * earlier ones are missing (default: false).  With `maxWait`, missing ones are
   * given up on that long after a later one has arrived. */
  unordered?: boolean;
  /** Whether to begin with the first symbol that arrives instead of the first one
   * sent (default: false).  For receivers that join a stream that others receive
   * already, or that are started again.  Otherwise all that was sent before counts as
   * lost, and is repaired for everyone.  If the first packets get lost, a receiver
   * with this setting does not get what was in them. */
  joinLate?: boolean;
  /** For many receivers of the same packets, to send less feedback: longest time in
   * milliseconds to wait before reporting that something is missing, as it may be
   * repaired by then (default: 0).  The wait is random.  Repair comes later by as
   * much, so this should be short, such as 10.  Repair packets are answered within
   * four times this, and at least 10 ms. */
  feedbackWait?: number;
}

export type ReceiverState =
  /** Never heard from, removed, or forgotten because it was silent. */
  | "unknown"
  /** Symbols are kept and repaired for it. */
  | "counts"
  /** Too slow: see `minRate`. */
  | "left-out";

export interface Encoder {
  /** Send a message of any length that fits in the window, at `symbolSize - 2`
   * bytes per symbol.  Do not mix this with `sendSymbol()`. */
  sendMessage(data: ArrayBuffer | ArrayBufferView): void;
  /** Send several messages that are there at the same time, in order.  As many as
   * fit into one symbol share it, at two bytes each on top of their length, which
   * takes fewer packets than `sendMessage()` for each.  Longer ones are split as
   * usual.  The receiver gets them one by one.
   *
   * Takes all of them or, if it throws, none.  Together they have to fit in the
   * window.  A symbol that is lost for good costs all messages in it, and one that
   * has to be repaired delays them all, which can make more of them late on links
   * that lose packets.  The decoder needs no setting, but has to be of a version
   * that knows this: earlier ones only see the first message in a symbol. */
  sendMessages(messages: Iterable<ArrayBuffer | ArrayBufferView>): void;
  /** Send one symbol of `symbolSize` bytes. */
  sendSymbol(data: ArrayBuffer | ArrayBufferView): void;
  /** Prepare one repair packet for all symbols that are not acknowledged yet, if
   * there are any.
   *
   * Repair packets otherwise only go out together with new data.  So when you
   * have nothing more to send, call this every now and then, such as every 20 ms,
   * until `unacknowledged` is 0. */
  repair(): void;
  /** Get the next packet to send to the receiver, or null if there is none to
   * send now.  Send it at once.  Call this until it returns null after every call
   * of the methods above, and with `pacing` also after `feedback()` and when
   * `nextSend()` says so. */
  pollPacket(now: number): Uint8Array | null;
  /** When to call `pollPacket()` again, or null if nothing waits to be sent.  The
   * time may have passed already.  It changes with every packet and all feedback.
   * Being more than 2 ms late makes sending slower. */
  nextSend(): number | null;
  /** Process a packet from the receiver.
   *
   * If several receivers get the packets, `receiver` is an integer from 0 to 2^32 - 1
   * that tells them apart (default: 0).  Symbols are kept until all receivers have
   * them, repair follows the one that needs most, and with `pacing` the slowest one
   * sets the pace.
   *
   * A receiver that stays silent while others report is forgotten once as many symbols
   * were sent as fit into four windows, and at least 256.  Without `evictOldest`, a full
   * window prevents that: see `forgetSilentAfter` and `removeReceiver()`. */
  feedback(packet: ArrayBuffer | ArrayBufferView, now: number, receiver?: number): void;
  /** Keep all symbols until so many receivers have been heard from, and with `pacing`
   * do not raise the rate much before.  Call this before sending anything, or one that
   * loses the first packets may never get them, as nothing is known of it yet.
   *
   * If some do not come after all, call this again with a lower number.  Until then the
   * window stays full without `evictOldest`. */
  expectReceivers(count: number): void;
  /** Do not wait for this receiver any more, because it has left.  Without `evictOldest`
   * you have to call this or set `forgetSilentAfter`, or the window fills up and nothing
   * more is sent to the others.  Its next feedback would bring it back.  Returns false if
   * nothing was heard from such a receiver. */
  removeReceiver(receiver: number): boolean;
  /** What the encoder makes of a receiver.  Only changes with feedback, of any receiver,
   * and with the methods above.  The receiver itself does not learn of it. */
  receiverState(receiver: number): ReceiverState;
  /** Symbols that the receiver has not acknowledged, or that not all of several have,
   * including those that wait to be sent. */
  readonly unacknowledged: number;
  /** The same for one of several receivers. */
  unacknowledgedBy(receiver: number): number;
  /** Fraction of packets lost, as last reported by the receiver, or the highest of
   * several. */
  readonly lossRate: number;
  /** Release the memory.  Not done by the garbage collector. */
  free(): void;
}

/** What a decoder has received so far and made of it.  Subtract earlier numbers to
 * get those of a period. */
export interface DecoderStats {
  /** Symbols that arrived by themselves. */
  received: number;
  /** Symbols obtained from repair packets, as they were lost on the way or late. */
  recovered: number;
  /** Symbols given up on. */
  lost: number;
  /** For how many milliseconds the recovered ones were missing, added up: from the
   * arrival of the first symbol after each of them to its recovery.  More than two
   * seconds may count as two. */
  recoveryTime: number;
  /** Valid packets with a symbol.  Those beyond `received` were repetitions, or came
   * when the symbol had been recovered or given up on. */
  sourcePackets: number;
  /** Valid repair packets. */
  codedPackets: number;
}

export interface Decoder {
  /** Process a packet from the sender. */
  receive(packet: ArrayBuffer | ArrayBufferView, now: number): void;
  /** When to call `timeout()`, or null if there is no need to.  Changes with
   * every packet. */
  nextTimeout(): number | null;
  timeout(now: number): void;
  /** Get the next packet to send back to the sender, or null.  Call this until it
   * returns null after `receive()` and `timeout()`. */
  pollFeedback(): Uint8Array | null;
  /** Get the next message, or null.  Messages come in order unless `unordered` is
   * set; those that could not be recovered or are too long are left out. */
  pollMessage(): Uint8Array | null;
  /** Get the next symbol, or null, if the sender uses `sendSymbol()`.  They are
   * numbered from 0; a jump means that those in between could not be recovered,
   * or with `unordered` that they may still come.  With `joinLate` the first one may
   * have any number. */
  pollSymbol(): { id: number; data: Uint8Array } | null;
  /** Symbols given up on so far. */
  readonly symbolsLost: number;
  stats(): DecoderStats;
  /** The time in milliseconds within which this fraction of the recovered symbols was
   * there, such as 0.99; up to a quarter too long.  Null if there are none. */
  recoveryQuantile(fraction: number): number | null;
  /** How many symbols were recovered within `limit` milliseconds.  Some that took more
   * than four fifths of it may be left out. */
  recoveredWithin(limit: number): number;
  /** Release the memory.  Not done by the garbage collector. */
  free(): void;
}

export interface Delp {
  Encoder: new (options?: EncoderOptions) => Encoder;
  Decoder: new (options?: DecoderOptions) => Decoder;
}

type Source = Response | BufferSource | WebAssembly.Module;

/** Load `delp.wasm`, for example with `load(fetch("delp.wasm"))`.
 *
 * It uses SIMD instructions, which browsers have had since 2021 to 2023.  Engines
 * without them refuse to compile it; `delp-scalar.wasm` runs there too, but is
 * several times slower. */
export function load(source: Source | Promise<Source>): Promise<Delp>;
