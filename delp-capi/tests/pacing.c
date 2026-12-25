/* Sends over a simulated link that is slower than the sender, with and without
 * pacing.  All in virtual time.  With an argument, it also measures large windows
 * without pacing, which takes long in a debug build. */
#include "delp.h"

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

enum { SYMBOL = 200, STEP_US = 1000, SLOTS = 4096, LONGEST = 2000 };
/* Any clock will do, so not one that starts at 0. */
static const uint64_t START = 123456789012ull;

struct scenario {
    unsigned rate; /* packets per second */
    unsigned rtt_ms;
    unsigned queue; /* packets */
    unsigned loss;  /* per cent, each way */
    size_t window;
};

struct result {
    double seconds;
    double dropped; /* by the queue, fraction of the packets sent */
    double latency; /* mean, in seconds */
};

struct link {
    struct { uint8_t data[LONGEST]; size_t len; uint64_t at; } slots[SLOTS];
    size_t head, tail;
};

static uint32_t rng, seed = 1;

static int lost(unsigned percent) {
    rng = rng * 1664525u + 1013904223u;
    return (rng >> 8) % 100 < percent;
}

static void put(struct link *link, const uint8_t *data, size_t len, uint64_t at) {
    size_t i = link->tail++ % SLOTS;
    CHECK(link->tail - link->head <= SLOTS && len <= LONGEST);
    memcpy(link->slots[i].data, data, len);
    link->slots[i].len = len;
    link->slots[i].at = at;
}

static const uint8_t *get(struct link *link, size_t *len, uint64_t now) {
    size_t i = link->head % SLOTS;
    if (link->head == link->tail || link->slots[i].at > now) return NULL;
    link->head++;
    *len = link->slots[i].len;
    return link->slots[i].data;
}

/* Sends `symbols` symbols, one every `every_us` at most. */
static struct result run(struct scenario s, int pacing, unsigned symbols, uint64_t every_us) {
    static struct link forward, back;
    delp_config config;
    delp_encoder *encoder;
    delp_decoder *decoder;
    memset(&forward, 0, sizeof forward);
    memset(&back, 0, sizeof back);
    rng = seed;
    delp_config_init(&config);
    config.symbol_size = SYMBOL;
    config.window = s.window;
    config.pacing = pacing;
    CHECK(delp_encoder_new(&config, &encoder) == DELP_OK);
    CHECK(delp_decoder_new(&config, &decoder) == DELP_OK);

    unsigned submitted = 0, received = 0, sent = 0, dropped = 0;
    /* `busy_until`: when the link has passed on everything it has now. */
    uint64_t now, last_send = START, busy_until = START, at;
    const uint64_t packet_us = 1000000 / s.rate, one_way = s.rtt_ms * 500u;
    double latency = 0;
    for (now = START; received < symbols; now += STEP_US) {
        const uint8_t *data;
        size_t len;
        uint32_t id;
        uint8_t symbol[SYMBOL] = {0};
        if (now - START > 120 * 1000000ull) {
            fprintf(stderr, "stuck after %u symbols\n", received);
            exit(1);
        }

        while ((data = get(&back, &len, now)) != NULL) {
            CHECK(delp_encoder_feedback(encoder, data, len, now) == DELP_OK);
        }
        while (submitted < symbols && now - START >= submitted * every_us) {
            memcpy(symbol, &now, sizeof now);
            int code = delp_encoder_send_symbol(encoder, symbol, sizeof symbol);
            if (code == DELP_ERR_WINDOW_FULL) break;
            CHECK(code == DELP_OK);
            submitted++;
        }
        if (now - last_send >= 20000) CHECK(delp_encoder_repair(encoder) == DELP_OK);
        while (delp_encoder_poll_packet(encoder, now, &data, &len)) {
            last_send = now;
            sent++;
            if (busy_until < now) busy_until = now;
            if (busy_until - now >= s.queue * packet_us) {
                dropped++;
                continue;
            }
            busy_until += packet_us;
            if (!lost(s.loss)) put(&forward, data, len, busy_until + one_way);
        }
        /* It tells when to go on whenever something is left. */
        if (delp_encoder_next_send(encoder, &at)) CHECK(at > now);

        while ((data = get(&forward, &len, now)) != NULL) {
            CHECK(delp_decoder_receive(decoder, data, len, now) == DELP_OK);
        }
        if (delp_decoder_next_timeout(decoder, &at) && at <= now) {
            CHECK(delp_decoder_timeout(decoder, now) == DELP_OK);
        }
        while (delp_decoder_poll_feedback(decoder, &data, &len)) {
            if (!lost(s.loss)) put(&back, data, len, now + one_way);
        }
        while (delp_decoder_poll_symbol(decoder, &id, &data, &len)) {
            uint64_t since;
            CHECK(id == received);
            memcpy(&since, data, sizeof since);
            latency += (double)(now - since) / 1e6;
            received++;
        }
    }
    CHECK(delp_decoder_symbols_lost(decoder) == 0);
    delp_encoder_free(encoder);
    delp_decoder_free(decoder);
    struct result r = {(double)(now - START) / 1e6, (double)dropped / sent, latency / symbols};
    return r;
}

int main(int argc, char **argv) {
    (void)argv;
    static const struct scenario scenarios[] = {
        {1200, 50, 64, 0, 128},  {1200, 50, 16, 0, 128},   {1200, 50, 16, 10, 128},
        {1200, 50, 64, 0, 1024}, {6000, 50, 300, 0, 1024}, {250, 50, 32, 0, 128},
    };
    for (size_t i = 0; i < sizeof scenarios / sizeof *scenarios; i++) {
        struct scenario s = scenarios[i];
        /* 3 s worth. */
        struct result with = run(s, 1, 3 * s.rate, 0);
        printf("%u/s, %u ms, queue %u, loss %u %%, window %u: %.1f s, %.0f %% dropped", s.rate,
               s.rtt_ms, s.queue, s.loss, (unsigned)s.window, with.seconds, 100 * with.dropped);
        CHECK(with.dropped < 0.1 && with.seconds < 4.5);
        if (s.window <= 128 || argc > 1) {
            struct result without = run(s, 0, 3 * s.rate, 0);
            printf("; without pacing %.1f s, %.0f %%", without.seconds, 100 * without.dropped);
            CHECK(with.dropped < without.dropped && with.seconds < without.seconds);
        }
        puts("");
        fflush(stdout);
    }
    /* Streams slower than the link, for which pacing must not cost anything. */
    static const unsigned streams[][2] = {{10, 0}, {10, 5}, {30, 5}, {30, 10}};
    for (size_t i = 0; i < sizeof streams / sizeof *streams; i++) {
        struct scenario s = {1200, 50, 64, streams[i][1], 128};
        double without = 0, with = 0;
        for (seed = 1; seed <= 5; seed++) {
            without += 200 * run(s, 0, 500, streams[i][0] * 1000).latency;
            with += 200 * run(s, 1, 500, streams[i][0] * 1000).latency;
        }
        seed = 1;
        printf("a symbol every %u ms, loss %u %%: %.1f ms -> %.1f ms\n", streams[i][0], s.loss,
               without, with);
        fflush(stdout);
        CHECK(with < 1.15 * without);
    }
    puts("ok");
    return 0;
}
