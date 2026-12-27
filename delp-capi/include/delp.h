/* delp: a sliding-window erasure code for lossy networks.
 *
 * This is the codec without any I/O.  You send and receive the packets, and
 * pass in the time in microseconds, on any clock that does not go back.  The two
 * ends need not have the same time.
 *
 *     sender                                          receiver
 *     delp_encoder_send_message()
 *     delp_encoder_poll_packet()    -- your network ->  delp_decoder_receive()
 *                                                     delp_decoder_poll_message()
 *     delp_encoder_feedback()       <- your network --  delp_decoder_poll_feedback()
 *
 * Packets may get lost, repeated or reordered on the way, but damaged ones must
 * be dropped, as UDP does.  They are neither encrypted nor authenticated.
 *
 * One encoder can serve several receivers: send every packet to all of them, and
 * pass their feedback to delp_encoder_feedback_from().  A repair packet then makes
 * up for a different loss at each of them.
 *
 * An encoder or a decoder may be used by any thread, but only by one at a time.
 * Pointers to data returned by a `poll` function are valid until the next call
 * with the same encoder or decoder.
 *
 * The interface may still change between versions: build against the header of
 * the library you link.
 */
#ifndef DELP_H
#define DELP_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* What the functions that return `int` return, unless noted otherwise. */
enum {
    DELP_OK = 0,
    /* A NULL pointer, or a setting that is out of range. */
    DELP_ERR_INVALID_ARGUMENT = -1,
    /* The receiver has to acknowledge something first.  Nothing was sent. */
    DELP_ERR_WINDOW_FULL = -2,
    /* A symbol of the wrong size, or a message that needs more symbols than the
     * window holds. */
    DELP_ERR_SIZE = -3,
    /* Not a valid packet, or one that does not fit the configuration.  Drop it
     * and go on. */
    DELP_ERR_PACKET = -4,
    /* All 2^32 - 1 symbols of a session have been sent. */
    DELP_ERR_EXHAUSTED = -5,
    /* A bug in delp.  Free the encoder or decoder. */
    DELP_ERR_INTERNAL = -6
};

/* Describes a return value in English.  Never NULL. */
const char *delp_strerror(int code);

enum { DELP_VANDERMONDE = 0, DELP_CAUCHY = 1 };

/* Call delp_config_init() first, then change what you need. */
typedef struct delp_config {
    /* Bytes per symbol, 1 to 65535 (default: 1024).  Must be the same at both
     * ends.  Packets are up to about 40 bytes larger with DELP_VANDERMONDE and
     * a window of up to 255 symbols whose IDs have no gaps, otherwise more.
     * Messages need 3 to 16385. */
    size_t symbol_size;
    /* 8 or 4 (default: 8).  Must be the same at both ends. */
    int field_bits;

    /* For the encoder: */

    /* Symbols kept for repair (default: 128).  Should hold more than one round
     * trip's worth. */
    size_t window;
    /* DELP_VANDERMONDE (default) or DELP_CAUCHY, which allows windows of up to
     * 128 symbols. */
    int strategy;
    /* If not 0, a full window drops its oldest symbol instead of refusing new
     * ones (default: 0).  With `pacing`, new ones are still refused while a
     * windowful of them waits to be sent. */
    int evict_oldest;
    /* Repair packets per symbols, for example 1 and 4.  If fec_denom is 0, their
     * number follows the loss that the receiver reports (default). */
    size_t fec_numer;
    size_t fec_denom;
    /* If not 0, send no faster than the link can take, as measured from what the
     * receiver reports (default: 0).  delp_encoder_poll_packet() then holds
     * packets back, and delp_encoder_next_send() tells until when.  Without this,
     * you have to know the speed of the link, or its queues overflow. */
    int pacing;
    /* If not 0, leave zeros at the end of a symbol out of its packets, so that
     * messages that do not fill their symbols take less bandwidth (default: 0).
     * The decoder needs no setting, but has to be of a version that knows this.
     * The length of a packet then tells the length of the data in it. */
    int trim;
    /* With `pacing` and several receivers: leave out those whose links take fewer
     * packets per second than this, repair included, instead of slowing down to them
     * (default: 0, for never).  One that is left out loses what its link cannot take,
     * and nothing is repaired for it or kept in the window for it.  It takes a few
     * seconds to tell that a link is too slow.  A receiver counts again once it has
     * received nearly everything for a second or more, but has missed symbols for
     * good.  At least one that seems to be faster has to be left.
     * delp_encoder_receiver_state() tells who is left out. */
    double min_rate;
    /* With several receivers: forget one that has not answered repair packets for so
     * many microseconds while others have, as delp_encoder_remove_receiver() does
     * (default: 0, for never).  Takes at least 16 answers of others.  Nobody is
     * forgotten because all are silent, nor one that was never heard from.  Should be
     * several times the longest round trip, and as long as the longest outage of a
     * single receiver to get over: one that comes back later may have missed symbols
     * for good. */
    uint64_t forget_silent_after_us;

    /* For the decoder: */

    /* Longest time in microseconds to hold back what has arrived because
     * something before it is missing.  0 means no limit (default). */
    uint64_t max_wait_us;
    /* Longest message to accept, in bytes (default: 16 MiB). */
    size_t max_message_len;
    /* If not 0, deliver each message or symbol as soon as it is there, even if
     * earlier ones are missing (default: 0).  With `max_wait_us`, missing ones
     * are given up on that long after a later one has arrived. */
    int unordered;
    /* If not 0, begin with the first symbol that arrives (default: 0, for the first
     * one sent).  For receivers that join a stream that others receive already, or
     * that are started again.  Otherwise all that was sent before counts as lost,
     * and is repaired for everyone.  If the first packets get lost, a receiver with
     * this setting does not get what was in them. */
    int join_late;
    /* For many receivers of the same packets, to send less feedback: longest time in
     * microseconds to wait before reporting that something is missing, as it may be
     * repaired by then (default: 0).  The wait is random.  Repair comes later by as
     * much, so this should be short, such as 10 ms.  Repair packets are answered
     * within four times this, and at least 10 ms. */
    uint64_t feedback_wait_us;
    /* Makes the waits random: any number that is different for each receiver
     * (default: 0). */
    uint64_t feedback_seed;
} delp_config;

void delp_config_init(delp_config *config);

/* ---- Encoder ---------------------------------------------------------- */

typedef struct delp_encoder delp_encoder;

/* On success, *encoder must be freed with delp_encoder_free(). */
int delp_encoder_new(const delp_config *config, delp_encoder **encoder);
/* Does nothing if `encoder` is NULL. */
void delp_encoder_free(delp_encoder *encoder);

/* Send a message of any length that fits in the window, at symbol_size - 2 bytes
 * per symbol.  Do not mix this with delp_encoder_send_symbol(). */
int delp_encoder_send_message(delp_encoder *encoder, const void *data, size_t len);

typedef struct delp_message {
    const void *data;
    size_t len;
} delp_message;

/* Send several messages that are there at the same time, in order.  As many as
 * fit into one symbol share it, at two bytes each on top of their length, which
 * takes fewer packets than delp_encoder_send_message() for each.  Longer ones are
 * split as usual.  The receiver gets them one by one.
 *
 * Takes all of them or, if it fails, none.  Together they have to fit in the
 * window, or this returns DELP_ERR_SIZE.  A symbol that is lost for good costs
 * all messages in it, and one that has to be repaired delays them all, which can
 * make more of them late on links that lose packets.  The decoder needs no
 * setting, but has to be of a version that knows this: earlier ones only see the
 * first message in a symbol. */
int delp_encoder_send_messages(delp_encoder *encoder, const delp_message *messages,
                               size_t count);
/* Send one symbol; `len` must be symbol_size. */
int delp_encoder_send_symbol(delp_encoder *encoder, const void *data, size_t len);

/* Prepare one repair packet for all symbols that are not acknowledged yet, if
 * there are any.
 *
 * Repair packets otherwise only go out together with new data.  So when you have
 * nothing more to send, call this every now and then, such as every 20 ms, until
 * delp_encoder_unacknowledged() returns 0. */
int delp_encoder_repair(delp_encoder *encoder);

/* Get the next packet to send to the receiver.  Returns 1, or 0 if there is none
 * to send now.  Send it at once.  Call this until it returns 0 after every call
 * of the functions above, and with `pacing` also after delp_encoder_feedback()
 * and when delp_encoder_next_send() says so. */
int delp_encoder_poll_packet(delp_encoder *encoder, uint64_t now_us, const uint8_t **packet,
                             size_t *len);
/* When to call delp_encoder_poll_packet() again.  Returns 1, or 0 if nothing
 * waits to be sent.  The time may have passed already.  It changes with every
 * packet and all feedback.  Being more than 2 ms late makes sending slower. */
int delp_encoder_next_send(const delp_encoder *encoder, uint64_t *at_us);

/* Process a packet from the receiver. */
int delp_encoder_feedback(delp_encoder *encoder, const void *packet, size_t len,
                          uint64_t now_us);

/* The same if several receivers get the packets.  `receiver` is any number that
 * tells them apart; delp_encoder_feedback() uses 0.  Symbols are kept until all
 * receivers have them, repair follows the one that needs most, and with `pacing`
 * the slowest one sets the pace.
 *
 * A receiver that stays silent while others report is forgotten once as many
 * symbols were sent as fit into four windows, and at least 256.  Without
 * `evict_oldest`, a full window prevents that: see `forget_silent_after_us` and
 * delp_encoder_remove_receiver(). */
int delp_encoder_feedback_from(delp_encoder *encoder, uint64_t receiver, const void *packet,
                               size_t len, uint64_t now_us);
/* Keep all symbols until so many receivers have been heard from, and with `pacing`
 * do not raise the rate much before.  Call this before sending anything, or one that
 * loses the first packets may never get them, as nothing is known of it yet.
 *
 * If some do not come after all, call this again with a lower number.  Until then
 * the window stays full without `evict_oldest`. */
int delp_encoder_expect_receivers(delp_encoder *encoder, size_t count);
/* Do not wait for this receiver any more, because it has left.  Without
 * `evict_oldest` you have to call this or set `forget_silent_after_us`, or the window
 * fills up and nothing more is sent to the others.  Its next feedback would bring it
 * back.  Returns 1, or 0 if nothing was heard from such a receiver. */
int delp_encoder_remove_receiver(delp_encoder *encoder, uint64_t receiver);

enum {
    /* Never heard from, removed, or forgotten because it was silent. */
    DELP_RECEIVER_UNKNOWN = 0,
    /* Symbols are kept and repaired for it. */
    DELP_RECEIVER_COUNTS = 1,
    /* Too slow: see `min_rate`. */
    DELP_RECEIVER_LEFT_OUT = 2
};
/* What the encoder makes of a receiver.  Only changes with feedback, of any receiver,
 * and with the functions above.  The receiver itself does not learn of it. */
int delp_encoder_receiver_state(const delp_encoder *encoder, uint64_t receiver);

/* Symbols that the receiver has not acknowledged, or that not all of several have,
 * including those that wait to be sent. */
size_t delp_encoder_unacknowledged(const delp_encoder *encoder);
/* The same for one of several receivers. */
size_t delp_encoder_unacknowledged_by(const delp_encoder *encoder, uint64_t receiver);
/* Fraction of packets lost, as last reported by the receiver, or the highest of
 * several. */
double delp_encoder_loss_rate(const delp_encoder *encoder);

/* ---- Decoder ---------------------------------------------------------- */

typedef struct delp_decoder delp_decoder;

/* On success, *decoder must be freed with delp_decoder_free(). */
int delp_decoder_new(const delp_config *config, delp_decoder **decoder);
/* Does nothing if `decoder` is NULL. */
void delp_decoder_free(delp_decoder *decoder);

/* Process a packet from the sender. */
int delp_decoder_receive(delp_decoder *decoder, const void *packet, size_t len,
                         uint64_t now_us);

/* When to call delp_decoder_timeout().  Returns 1, or 0 if
 * there is no need to.  Changes with every packet. */
int delp_decoder_next_timeout(const delp_decoder *decoder, uint64_t *at_us);
int delp_decoder_timeout(delp_decoder *decoder, uint64_t now_us);

/* Get the next packet to send back to the sender.  Returns 1, or 0 if there is
 * none.  Call this until it returns 0 after delp_decoder_receive() and
 * delp_decoder_timeout(). */
int delp_decoder_poll_feedback(delp_decoder *decoder, const uint8_t **packet, size_t *len);

/* Get the next message.  Returns 1, or 0 if there is none.  Messages come in
 * order unless `unordered` is set; those that could not be recovered or are too
 * long are left out. */
int delp_decoder_poll_message(delp_decoder *decoder, const uint8_t **data, size_t *len);
/* Get the next symbol, if the sender uses delp_encoder_send_symbol().  They are
 * numbered from 0; a jump means that those in between could not be recovered,
 * or with `unordered` that they may still come.  With `join_late` the first one
 * may have any number. */
int delp_decoder_poll_symbol(delp_decoder *decoder, uint32_t *id, const uint8_t **data,
                             size_t *len);

/* Symbols given up on so far. */
uint64_t delp_decoder_symbols_lost(const delp_decoder *decoder);

/* What a decoder has received so far and made of it.  Subtract earlier numbers to
 * get those of a period. */
typedef struct delp_stats {
    /* Symbols that arrived by themselves. */
    uint64_t received;
    /* Symbols obtained from repair packets, as they were lost on the way or late. */
    uint64_t recovered;
    /* Symbols given up on, as delp_decoder_symbols_lost() returns them. */
    uint64_t lost;
    /* How long the recovered ones were missing, added up: from the arrival of the
     * first symbol after each of them to its recovery.  More than two seconds may
     * count as two. */
    uint64_t recovery_time_us;
    /* Valid packets with a symbol.  Those beyond `received` were repetitions, or
     * came when the symbol had been recovered or given up on. */
    uint64_t source_packets;
    /* Valid repair packets. */
    uint64_t coded_packets;
} delp_stats;

/* Sets everything to 0 if `decoder` is NULL. */
void delp_decoder_stats(const delp_decoder *decoder, delp_stats *stats);
/* The time within which this fraction of the recovered symbols was there, such as
 * 0.99; up to a quarter too long.  Returns 1, or 0 if there are none. */
int delp_decoder_recovery_quantile(const delp_decoder *decoder, double fraction,
                                   uint64_t *time_us);
/* How many symbols were recovered within a time.  Some that took more than four
 * fifths of it may be left out. */
uint64_t delp_decoder_recovered_within(const delp_decoder *decoder, uint64_t limit_us);

#ifdef __cplusplus
}
#endif

#endif
