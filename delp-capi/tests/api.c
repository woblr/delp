/* Calls every function of the C interface, also in ways it must survive. */
#include "delp.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(cond)                                                    \
    do {                                                               \
        if (!(cond)) {                                                 \
            fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #cond); \
            exit(1);                                                   \
        }                                                              \
    } while (0)

static const uint8_t *data;
static size_t len;

static delp_encoder *encoder(const delp_config *config) {
    delp_encoder *e;
    CHECK(delp_encoder_new(config, &e) == DELP_OK && e);
    return e;
}

static delp_decoder *decoder(const delp_config *config) {
    delp_decoder *d;
    CHECK(delp_decoder_new(config, &d) == DELP_OK && d);
    return d;
}

static unsigned count_packets(delp_encoder *e) {
    unsigned n = 0;
    while (delp_encoder_poll_packet(e, 0, &data, &len)) n++;
    return n;
}

static void null_pointers(const delp_config *config) {
    delp_encoder *e = encoder(config);
    delp_decoder *d = decoder(config);

    delp_config_init(NULL);
    CHECK(delp_encoder_new(NULL, &e) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_new(config, NULL) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_decoder_new(NULL, &d) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_decoder_new(config, NULL) == DELP_ERR_INVALID_ARGUMENT);
    delp_encoder_free(NULL);
    delp_decoder_free(NULL);

    CHECK(delp_encoder_send_message(NULL, "x", 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_send_message(e, NULL, 1) == DELP_ERR_INVALID_ARGUMENT);
    const delp_message message = {"x", 1};
    CHECK(delp_encoder_send_messages(NULL, &message, 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_send_messages(e, NULL, 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_send_symbol(NULL, "x", 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_send_symbol(e, NULL, 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_repair(NULL) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_feedback(NULL, "x", 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_feedback(e, NULL, 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_feedback_from(NULL, 1, "x", 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_feedback_from(e, 1, NULL, 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_expect_receivers(NULL, 1) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_encoder_remove_receiver(NULL, 0) == 0);
    CHECK(delp_encoder_receiver_state(NULL, 0) == DELP_RECEIVER_UNKNOWN);
    CHECK(delp_encoder_unacknowledged_by(NULL, 0) == 0);
    CHECK(delp_encoder_poll_packet(NULL, 0, &data, &len) == 0);
    CHECK(delp_encoder_next_send(NULL, NULL) == 0);
    CHECK(delp_encoder_unacknowledged(NULL) == 0);
    CHECK(delp_encoder_loss_rate(NULL) == 0.0);

    CHECK(delp_decoder_receive(NULL, "x", 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_decoder_receive(d, NULL, 1, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_decoder_timeout(NULL, 0) == DELP_ERR_INVALID_ARGUMENT);
    CHECK(delp_decoder_next_timeout(NULL, NULL) == 0);
    CHECK(delp_decoder_poll_feedback(NULL, &data, &len) == 0);
    CHECK(delp_decoder_poll_message(NULL, &data, &len) == 0);
    CHECK(delp_decoder_poll_symbol(NULL, NULL, &data, &len) == 0);
    CHECK(delp_decoder_symbols_lost(NULL) == 0);
    delp_stats stats = {1, 1, 1, 1, 1, 1};
    delp_decoder_stats(NULL, &stats);
    CHECK(stats.received == 0 && stats.coded_packets == 0);
    delp_decoder_stats(d, NULL);
    CHECK(delp_decoder_recovery_quantile(NULL, 0.5, NULL) == 0);
    CHECK(delp_decoder_recovery_quantile(d, 0.5, NULL) == 0);
    CHECK(delp_decoder_recovered_within(NULL, 1) == 0);

    /* Results that nobody wants. */
    CHECK(delp_encoder_send_message(e, NULL, 0) == DELP_OK);
    CHECK(delp_encoder_poll_packet(e, 0, NULL, NULL) == 1);

    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* Each field is set to something that only this field can refuse, so a struct
 * laid out differently in the library would show. */
static void settings(void) {
    delp_config c;
    void *p = &c;
#define REFUSES(new, field, value)                             \
    do {                                                       \
        delp_config_init(&c);                                  \
        c.field = value;                                       \
        p = &c;                                                \
        CHECK(new(&c, (void *)&p) == DELP_ERR_INVALID_ARGUMENT); \
        CHECK(p == NULL);                                      \
    } while (0)
    REFUSES(delp_encoder_new, symbol_size, 0);
    REFUSES(delp_encoder_new, symbol_size, 65536);
    REFUSES(delp_encoder_new, field_bits, 5);
    REFUSES(delp_encoder_new, window, 0);
    REFUSES(delp_encoder_new, window, 100000);
    REFUSES(delp_encoder_new, strategy, 2);
    REFUSES(delp_encoder_new, min_rate, -1);
    REFUSES(delp_encoder_new, min_rate, HUGE_VAL);
    REFUSES(delp_encoder_new, min_rate, NAN);
    REFUSES(delp_decoder_new, symbol_size, 0);
    REFUSES(delp_decoder_new, field_bits, 5);

    delp_config_init(&c);
    CHECK(c.symbol_size == 1024 && c.field_bits == 8 && c.window == 128);
    CHECK(c.strategy == DELP_VANDERMONDE && c.evict_oldest == 0);
    CHECK(c.fec_numer == 0 && c.fec_denom == 0 && c.pacing == 0);
    CHECK(c.min_rate == 0 && c.forget_silent_after_us == 0);
    CHECK(c.max_wait_us == 0 && c.max_message_len == 16 << 20);
    CHECK(c.unordered == 0 && c.trim == 0 && c.join_late == 0);
    CHECK(c.feedback_wait_us == 0 && c.feedback_seed == 0);
}

static void window_and_rate(delp_config c) {
    char big[1000] = {0};
    c.symbol_size = 100;
    c.window = 4;
    c.fec_numer = 1;
    c.fec_denom = 2;
    delp_encoder *e = encoder(&c);
    CHECK(delp_encoder_repair(e) == DELP_OK && count_packets(e) == 0);
    CHECK(delp_encoder_send_message(e, big, 98 * 4 + 1) == DELP_ERR_SIZE);
    CHECK(delp_encoder_send_message(e, big, 98 * 3) == DELP_OK);
    CHECK(delp_encoder_unacknowledged(e) == 3);
    /* All or nothing. */
    CHECK(delp_encoder_send_message(e, big, 98 + 1) == DELP_ERR_WINDOW_FULL);
    CHECK(delp_encoder_unacknowledged(e) == 3);
    CHECK(count_packets(e) == 3 + 1);
    CHECK(delp_encoder_send_symbol(e, big, 99) == DELP_ERR_SIZE);
    CHECK(delp_encoder_send_symbol(e, big, 100) == DELP_OK);
    CHECK(delp_encoder_send_symbol(e, big, 100) == DELP_ERR_WINDOW_FULL);
    CHECK(count_packets(e) == 1 + 1);
    CHECK(delp_encoder_repair(e) == DELP_OK && count_packets(e) == 1);
    delp_encoder_free(e);

    c.evict_oldest = 1;
    e = encoder(&c);
    for (int i = 0; i < 9; i++) CHECK(delp_encoder_send_message(e, big, 98 * 3) == DELP_OK);
    CHECK(delp_encoder_unacknowledged(e) == 4);
    delp_encoder_free(e);
}

/* Symbols 0 to 9, of which 3 gets lost. */
static void lose_one(delp_config c, uint64_t max_wait_us, int repair) {
    uint8_t symbol[50];
    c.symbol_size = sizeof symbol;
    c.fec_numer = 0;
    c.fec_denom = 1;
    c.max_wait_us = max_wait_us;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    uint32_t id, next = 0;
    uint64_t now = 1000000, at;
    CHECK(delp_decoder_next_timeout(d, &at) == 0);
    for (int i = 0; i < 10; i++, now += 1000) {
        memset(symbol, i, sizeof symbol);
        CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
        CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
        CHECK(len >= sizeof symbol && len <= sizeof symbol + 40);
        if (i != 3) CHECK(delp_decoder_receive(d, data, len, now) == DELP_OK);
        /* Repeated and damaged packets do no harm. */
        if (i == 5) CHECK(delp_decoder_receive(d, data, len, now) == DELP_OK);
        CHECK(delp_decoder_receive(d, data, len - 1, now) == DELP_ERR_PACKET);
        CHECK(delp_encoder_feedback(e, data, len, 0) == DELP_ERR_PACKET);
    }
    CHECK(delp_decoder_receive(d, "nonsense", 8, now) == DELP_ERR_PACKET);
    CHECK(delp_decoder_receive(d, NULL, 0, now) == DELP_ERR_PACKET);
    while (delp_decoder_poll_symbol(d, &id, &data, &len)) CHECK(id == next++);
    CHECK(next == 3);

    if (repair) {
        CHECK(delp_encoder_repair(e) == DELP_OK);
        CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
        CHECK(len <= sizeof symbol + 40);
        while (delp_decoder_poll_feedback(d, &(const uint8_t *){0}, NULL)) {}
        CHECK(delp_decoder_receive(d, data, len, now) == DELP_OK);
        /* The report on it, if it was not due at once. */
        if (delp_decoder_next_timeout(d, &at)) {
            CHECK(at == now + 10000);
            CHECK(delp_decoder_timeout(d, at) == DELP_OK);
        }
    } else {
        CHECK(max_wait_us > 0);
        CHECK(delp_decoder_next_timeout(d, &at) == 1);
        /* Symbol 4 has been waiting since it arrived. */
        CHECK(at == 1004000 + max_wait_us);
        CHECK(delp_decoder_timeout(d, at - 1) == DELP_OK);
        CHECK(delp_decoder_poll_symbol(d, &id, &data, &len) == 0);
        CHECK(delp_decoder_timeout(d, at) == DELP_OK);
        next = 4;
    }
    CHECK(delp_decoder_symbols_lost(d) == (repair ? 0u : 1u));
    /* Symbol 3 was missing from the arrival of symbol 4 on, for 6 ms. */
    delp_stats stats;
    delp_decoder_stats(d, &stats);
    CHECK(stats.received == 9 && stats.source_packets == 10);
    CHECK(stats.recovered == (repair ? 1u : 0u) && stats.coded_packets == stats.recovered);
    CHECK(stats.lost == 1 - stats.recovered);
    CHECK(stats.recovery_time_us == 6000 * stats.recovered);
    CHECK(delp_decoder_recovery_quantile(d, 0.99, &at) == repair);
    if (repair) CHECK(at >= 6000 && at <= 7500);
    CHECK(delp_decoder_recovered_within(d, 5999) == 0);
    CHECK(delp_decoder_recovered_within(d, 7500) == stats.recovered);
    while (delp_decoder_poll_symbol(d, &id, &data, &len)) {
        CHECK(id == next && len == sizeof symbol && data[0] == next && data[49] == next);
        next++;
        /* With a limit, later symbols may still be waiting for theirs. */
    }
    CHECK(next == 10);

    if (repair) {
        int n = 0;
        while (delp_decoder_poll_feedback(d, &data, &len)) {
            CHECK(delp_encoder_feedback(e, data, len, 0) == DELP_OK);
            n++;
        }
        CHECK(n > 0 && delp_encoder_unacknowledged(e) == 0);
        CHECK(delp_encoder_loss_rate(e) >= 0.0 && delp_encoder_loss_rate(e) < 1.0);
    }
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* The first packet of a message of three symbols arrives last, after one of a
 * single symbol. */
static void unordered(delp_config c) {
    static const int order[] = {1, 3, 2, 0};
    uint8_t message[120], packets[4][100];
    size_t lens[4];
    uint32_t id;
    for (size_t i = 0; i < sizeof message; i++) message[i] = (uint8_t)i;
    c.symbol_size = 50;
    c.fec_numer = 0;
    c.fec_denom = 1;
    c.unordered = 1;
    delp_encoder *e = encoder(&c);
    CHECK(delp_encoder_send_message(e, message, sizeof message) == DELP_OK);
    CHECK(delp_encoder_send_message(e, "short", 5) == DELP_OK);
    for (int i = 0; i < 4; i++) {
        CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1 && len <= 100);
        memcpy(packets[i], data, len);
        lens[i] = len;
    }
    delp_decoder *d = decoder(&c);
    for (int i = 0; i < 4; i++) {
        CHECK(delp_decoder_receive(d, packets[order[i]], lens[order[i]], 0) == DELP_OK);
        CHECK(delp_decoder_poll_message(d, &data, &len) == (i == 1 || i == 3));
        if (i == 1) CHECK(len == 5 && memcmp(data, "short", 5) == 0);
        if (i == 3) CHECK(len == sizeof message && memcmp(data, message, len) == 0);
    }
    CHECK(delp_decoder_poll_message(d, &data, &len) == 0);
    delp_decoder_free(d);

    d = decoder(&c);
    for (int i = 0; i < 4; i++) {
        CHECK(delp_decoder_receive(d, packets[order[i]], lens[order[i]], 0) == DELP_OK);
        CHECK(delp_decoder_poll_symbol(d, &id, &data, &len) == 1);
        CHECK(id == (uint32_t)order[i] && len == 50);
        CHECK(delp_decoder_poll_symbol(d, &id, &data, &len) == 0);
    }
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* Packets are only as long as the messages in them, and one that gets lost can be
 * recovered all the same. */
static void trimmed(delp_config c) {
    char message[90];
    size_t total[2] = {0, 0};
    memset(message, 'x', sizeof message);
    c.symbol_size = 1000;
    c.fec_numer = 0;
    c.fec_denom = 1;
    for (int trim = 0; trim <= 1; trim++) {
        c.trim = trim;
        delp_encoder *e = encoder(&c);
        delp_decoder *d = decoder(&c);
        for (size_t n = 60; n <= 90; n += 10) {
            CHECK(delp_encoder_send_message(e, message, n) == DELP_OK);
        }
        CHECK(delp_encoder_repair(e) == DELP_OK);
        for (int i = 0; delp_encoder_poll_packet(e, 0, &data, &len); i++) {
            total[trim] += len;
            if (i != 1) CHECK(delp_decoder_receive(d, data, len, 0) == DELP_OK);
        }
        for (size_t n = 60; n <= 90; n += 10) {
            CHECK(delp_decoder_poll_message(d, &data, &len) == 1 && len == n);
            CHECK(memcmp(data, message, len) == 0);
        }
        delp_encoder_free(e);
        delp_decoder_free(d);
    }
    CHECK(total[0] - total[1] == 5 * 998 - (60 + 70 + 80 + 90 + 90));
}

static void long_messages(delp_config c) {
    static uint8_t message[50000];
    for (size_t i = 0; i < sizeof message; i++) message[i] = (uint8_t)(i * 31 % 251);
    c.max_message_len = 40000;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    CHECK(delp_encoder_send_message(e, message, 0) == DELP_OK);
    CHECK(delp_encoder_send_message(e, message, 40000) == DELP_OK);
    CHECK(delp_encoder_send_message(e, message, 40001) == DELP_OK);
    CHECK(delp_encoder_send_message(e, message, 7) == DELP_OK);
    while (delp_encoder_poll_packet(e, 0, &data, &len)) {
        CHECK(delp_decoder_receive(d, data, len, 0) == DELP_OK);
    }
    CHECK(delp_decoder_poll_message(d, &data, &len) == 1 && len == 0);
    CHECK(delp_decoder_poll_message(d, &data, &len) == 1 && len == 40000);
    CHECK(memcmp(data, message, len) == 0);
    /* The one that is too long is left out. */
    CHECK(delp_decoder_poll_message(d, &data, &len) == 1 && len == 7);
    CHECK(delp_decoder_poll_message(d, &data, &len) == 0);
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* As `FecSender::send_messages` of the Rust library makes them. */
static void shared_symbol(delp_config c) {
    static const uint8_t symbol[12] = {0xc0, 2, 'h', 'i', 0xc0, 0, 0xc0, 3, 'y', 'o', 'u'};
    static const char *const expected[] = {"hi", "", "you"};
    c.symbol_size = sizeof symbol;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
    CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
    CHECK(delp_decoder_receive(d, data, len, 0) == DELP_OK);
    for (int i = 0; i < 3; i++) {
        CHECK(delp_decoder_poll_message(d, &data, &len) == 1);
        CHECK(len == strlen(expected[i]) && memcmp(data, expected[i], len) == 0);
    }
    CHECK(delp_decoder_poll_message(d, &data, &len) == 0);
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* Messages that fit share symbols, others are split, and all or none are taken. */
static void several_messages(delp_config c, int pacing) {
    static uint8_t bytes[300];
    /* In symbols of 100 bytes: 10 + 0 + 82 (98 with their lengths), 1 (as there
     * is no room left for it), 250 (three symbols), 98 (all of one), 5 + 6. */
    static const size_t lens[] = {10, 0, 82, 1, 250, 98, 5, 6};
    enum { COUNT = sizeof lens / sizeof *lens, SYMBOLS = 7 };
    delp_message messages[COUNT];
    for (size_t i = 0; i < sizeof bytes; i++) bytes[i] = (uint8_t)(i * 31 % 251);
    for (size_t i = 0; i < COUNT; i++) {
        messages[i].data = lens[i] ? bytes + i : NULL;
        messages[i].len = lens[i];
    }
    c.symbol_size = 100;
    c.window = SYMBOLS;
    c.pacing = pacing;
    c.fec_numer = 0;
    c.fec_denom = 1;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    CHECK(delp_encoder_send_messages(e, NULL, 0) == DELP_OK);
    messages[7].data = NULL;
    CHECK(delp_encoder_send_messages(e, messages, COUNT) == DELP_ERR_INVALID_ARGUMENT);
    messages[7].data = bytes + 7;
    messages[7].len = 98;
    CHECK(delp_encoder_send_messages(e, messages, COUNT) == DELP_ERR_SIZE);
    messages[7].len = lens[7];
    CHECK(delp_encoder_unacknowledged(e) == 0);
    CHECK(delp_encoder_next_send(e, NULL) == 0);

    CHECK(delp_encoder_send_messages(e, messages, COUNT) == DELP_OK);
    CHECK(delp_encoder_unacknowledged(e) == SYMBOLS);
    CHECK(delp_encoder_send_messages(e, messages, 1) == DELP_ERR_WINDOW_FULL);
    CHECK(delp_encoder_unacknowledged(e) == SYMBOLS);
    unsigned packets = 0;
    uint64_t at;
    while (delp_encoder_next_send(e, &at)) {
        CHECK(delp_encoder_poll_packet(e, at, &data, &len) == 1);
        CHECK(delp_decoder_receive(d, data, len, at) == DELP_OK);
        packets++;
    }
    CHECK(packets == SYMBOLS);
    for (size_t i = 0; i < COUNT; i++) {
        CHECK(delp_decoder_poll_message(d, &data, &len) == 1 && len == lens[i]);
        CHECK(memcmp(data, bytes + i, len) == 0);
    }
    CHECK(delp_decoder_poll_message(d, &data, &len) == 0);
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* More symbols than may be sent at once: the rest waits, and nothing gets lost or
 * reordered.  The receiver stays silent. */
static void paced(delp_config c, int evict) {
    char symbol[50] = {0};
    uint64_t now = UINT64_MAX / 2, at;
    uint32_t id, next = 0;
    unsigned sent = 0;
    c.symbol_size = sizeof symbol;
    c.window = 100;
    c.pacing = 1;
    c.evict_oldest = evict;
    c.fec_numer = 0;
    c.fec_denom = 1;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    CHECK(delp_encoder_next_send(e, &at) == 0);
    CHECK(delp_encoder_repair(e) == DELP_OK && delp_encoder_next_send(e, &at) == 0);
    for (int i = 0; i < 100; i++) {
        CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
    }
    CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_ERR_WINDOW_FULL);
    CHECK(delp_encoder_send_symbol(e, symbol, 1) == DELP_ERR_SIZE);
    CHECK(delp_encoder_unacknowledged(e) == 100);
    CHECK(delp_encoder_next_send(e, &at) == 1 && at <= now);
    while (delp_encoder_next_send(e, &at)) {
        if (at > now) {
            CHECK(sent > 0 && at < now + 1100000);
            CHECK(delp_encoder_poll_packet(e, at - 1, &data, &len) == 0);
            now = at;
        }
        CHECK(delp_encoder_poll_packet(e, now, &data, &len) == 1);
        CHECK(delp_decoder_receive(d, data, len, now) == DELP_OK);
        sent++;
        if (sent == 1) CHECK(delp_encoder_unacknowledged(e) == 100);
    }
    CHECK(sent == 100 && now > UINT64_MAX / 2);
    CHECK(delp_encoder_poll_packet(e, now, &data, &len) == 0);
    while (delp_decoder_poll_symbol(d, &id, &data, &len)) CHECK(id == next++);
    CHECK(next == 100);
    while (delp_decoder_poll_feedback(d, &data, &len)) {
        CHECK(delp_encoder_feedback(e, data, len, now) == DELP_OK);
    }
    /* A repair packet, once, however often it is asked for. */
    if (delp_encoder_unacknowledged(e) > 0) {
        for (int i = 0; i < 9; i++) CHECK(delp_encoder_repair(e) == DELP_OK);
        CHECK(delp_encoder_next_send(e, &at) == 1);
        now = at > now ? at : now;
        CHECK(delp_encoder_poll_packet(e, now, &data, &len) == 1);
        CHECK(delp_encoder_next_send(e, &at) == 0);
    }
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* Get a packet from the encoder to a decoder, and its feedback back, which comes at
 * once here. */
static void pass(delp_encoder *e, delp_decoder *d, uint64_t receiver, const uint8_t *packet,
                 size_t packet_len) {
    CHECK(delp_decoder_receive(d, packet, packet_len, 0) == DELP_OK);
    CHECK(delp_decoder_timeout(d, 1000000) == DELP_OK);
    while (delp_decoder_poll_feedback(d, &data, &len)) {
        CHECK(delp_encoder_feedback_from(e, receiver, data, len, 1000000) == DELP_OK);
    }
}

/* A symbol stays until everyone has it who is expected and has not left. */
static void several_receivers(delp_config c, int pacing) {
    static const uint8_t symbol[50] = {1};
    uint8_t packet[100];
    size_t packet_len;
    uint64_t at;
    c.symbol_size = sizeof symbol;
    c.pacing = pacing;
    c.fec_numer = 0;
    c.fec_denom = 1;
    delp_encoder *e = encoder(&c);
    CHECK(delp_encoder_expect_receivers(e, 3) == DELP_OK);
    CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
    CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
    /* The repair packet, as decoders always answer one. */
    CHECK(delp_encoder_repair(e) == DELP_OK);
    CHECK(delp_encoder_next_send(e, &at) == 1);
    CHECK(delp_encoder_poll_packet(e, at, &data, &len) == 1 && len <= sizeof packet);
    memcpy(packet, data, packet_len = len);
    delp_decoder *near = decoder(&c), *far = decoder(&c);
    pass(e, near, 7, packet, packet_len);
    CHECK(delp_encoder_unacknowledged(e) == 1);
    CHECK(delp_encoder_unacknowledged_by(e, 7) == 0);
    CHECK(delp_encoder_unacknowledged_by(e, UINT64_MAX) == 1);
    CHECK(delp_encoder_receiver_state(e, 7) == DELP_RECEIVER_COUNTS);
    CHECK(delp_encoder_receiver_state(e, UINT64_MAX) == DELP_RECEIVER_UNKNOWN);
    pass(e, far, UINT64_MAX, packet, packet_len);
    CHECK(delp_encoder_unacknowledged_by(e, UINT64_MAX) == 0);
    /* The third one does not come. */
    CHECK(delp_encoder_unacknowledged(e) == 1);
    CHECK(delp_encoder_expect_receivers(e, 2) == DELP_OK);
    CHECK(delp_encoder_unacknowledged(e) == 0);

    CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
    CHECK(delp_encoder_next_send(e, &at) == 1);
    CHECK(delp_encoder_poll_packet(e, at > 2000000 ? at : 2000000, &data, &len) == 1);
    CHECK(delp_encoder_repair(e) == DELP_OK);
    CHECK(delp_encoder_next_send(e, &at) == 1);
    CHECK(delp_encoder_poll_packet(e, at > 2000000 ? at : 2000000, &data, &len) == 1);
    CHECK(len <= sizeof packet);
    memcpy(packet, data, packet_len = len);
    pass(e, near, 7, packet, packet_len);
    CHECK(delp_encoder_unacknowledged_by(e, 7) == 0);
    CHECK(delp_encoder_unacknowledged(e) == 1);
    CHECK(delp_encoder_remove_receiver(e, 8) == 0);
    CHECK(delp_encoder_remove_receiver(e, UINT64_MAX) == 1);
    CHECK(delp_encoder_remove_receiver(e, UINT64_MAX) == 0);
    CHECK(delp_encoder_receiver_state(e, UINT64_MAX) == DELP_RECEIVER_UNKNOWN);
    CHECK(delp_encoder_unacknowledged(e) == 0);
    delp_encoder_free(e);
    delp_decoder_free(near);
    delp_decoder_free(far);
}

/* A decoder that comes to a stream after its third symbol. */
static void joining(delp_config c, int join_late) {
    uint8_t symbol[50] = {0};
    uint32_t id;
    c.symbol_size = sizeof symbol;
    c.fec_numer = 0;
    c.fec_denom = 1;
    c.join_late = join_late;
    delp_encoder *e = encoder(&c);
    delp_decoder *d = decoder(&c);
    for (int i = 0; i < 3; i++) {
        CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
        CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
    }
    /* Nothing is known yet about where to begin, so there is nothing to report. */
    CHECK(delp_encoder_repair(e) == DELP_OK);
    CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
    CHECK(delp_decoder_receive(d, data, len, 0) == DELP_OK);
    if (join_late) {
        CHECK(delp_decoder_next_timeout(d, NULL) == 0);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 0);
    }
    CHECK(delp_encoder_send_symbol(e, symbol, sizeof symbol) == DELP_OK);
    CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1);
    CHECK(delp_decoder_receive(d, data, len, 0) == DELP_OK);
    CHECK(delp_decoder_poll_symbol(d, &id, &data, &len) == join_late);
    if (join_late) CHECK(id == 3);
    delp_encoder_free(e);
    delp_decoder_free(d);
}

/* The first report comes at once, later ones after a random time, unless a repair
 * packet has been answered by then. */
static void gathering(delp_config c) {
    enum { COUNT = 6 };
    uint8_t symbol[50] = {0}, packets[COUNT][100];
    size_t lens[COUNT];
    uint64_t at, first = 0;
    int differ = 0;
    c.symbol_size = sizeof symbol;
    c.fec_numer = 0;
    c.fec_denom = 1;
    delp_encoder *e = encoder(&c);
    for (int i = 0; i < COUNT; i++) {
        CHECK((i < COUNT - 1 ? delp_encoder_send_symbol(e, symbol, sizeof symbol)
                             : delp_encoder_repair(e)) == DELP_OK);
        CHECK(delp_encoder_poll_packet(e, 0, &data, &len) == 1 && len <= 100);
        memcpy(packets[i], data, len);
        lens[i] = len;
    }
    for (int seed = 0; seed < 9; seed++) {
        c.feedback_wait_us = 40000;
        c.feedback_seed = seed;
        delp_decoder *d = decoder(&c);
        /* Symbols 1 and 3 get lost. */
        CHECK(delp_decoder_receive(d, packets[0], lens[0], 0) == DELP_OK);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 0);
        CHECK(delp_decoder_receive(d, packets[2], lens[2], 0) == DELP_OK);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 1);
        CHECK(delp_decoder_receive(d, packets[4], lens[4], 1000000) == DELP_OK);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 0);
        CHECK(delp_decoder_next_timeout(d, &at) == 1);
        CHECK(at >= 1000000 && at <= 1020000);
        CHECK(delp_decoder_timeout(d, at) == DELP_OK);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 1);
        CHECK(delp_decoder_poll_feedback(d, &data, &len) == 0);
        if (first == 0) first = at;
        differ += at != first;

        /* The answer comes after four times the wait, and says everything. */
        CHECK(delp_decoder_receive(d, packets[5], lens[5], 2000000) == DELP_OK);
        unsigned reports = 0;
        while (delp_decoder_next_timeout(d, &at)) {
            CHECK(at >= 2000000 && at <= 2160000);
            CHECK(delp_decoder_timeout(d, at) == DELP_OK);
            while (delp_decoder_poll_feedback(d, &data, &len)) reports++;
        }
        CHECK(reports == 1);
        delp_decoder_free(d);
    }
    CHECK(differ > 5);
    delp_encoder_free(e);
}

int main(void) {
    delp_config config;
    delp_config_init(&config);
    null_pointers(&config);
    settings();
    window_and_rate(config);
    paced(config, 0);
    paced(config, 1);
    for (int bits = 4; bits <= 8; bits += 4) {
        config.field_bits = bits;
        config.strategy = DELP_VANDERMONDE;
        lose_one(config, 0, 1);
        lose_one(config, 50000, 0);
        config.strategy = DELP_CAUCHY;
        config.window = bits == 4 ? 7 : 128;
        if (bits == 8) lose_one(config, 0, 1);
        config.window = 128;
        config.strategy = DELP_VANDERMONDE;
        long_messages(config);
        shared_symbol(config);
        several_messages(config, 0);
        several_messages(config, 1);
        unordered(config);
        trimmed(config);
        several_receivers(config, 0);
        several_receivers(config, 1);
        joining(config, 0);
        joining(config, 1);
        gathering(config);
    }
    for (int code = -10; code <= 1; code++) CHECK(strlen(delp_strerror(code)) > 5);
    CHECK(strcmp(delp_strerror(DELP_ERR_WINDOW_FULL), delp_strerror(DELP_ERR_SIZE)) != 0);
    puts("ok");
    return 0;
}
