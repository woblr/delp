/* One sender and several receivers of the same packets, each behind a simulated
 * link of its own.  All in virtual time.  With an argument, it measures more. */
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

enum { SYMBOL = 200, LONGEST = 300, SLOTS = 4096, MOST = 16, SYMBOLS = 20000, WINDOW = 128 };
/* In microseconds. */
enum { STEP = 500, ONE_WAY = 25000, LATE = 100000, REPAIR_EVERY = 20000, REST = 1000000 };
/* Any clock will do, so not one that starts at 0. */
static const uint64_t START = 123456789012ull;
/* Like connection numbers: large and not consecutive. */
static const uint64_t FIRST_ID = 0xfedcba9876543210ull;

struct scenario {
    unsigned receivers;
    unsigned loss, first_loss; /* per cent, each way; the first receiver has its own */
    unsigned symbols;
    unsigned runs; /* 0 for one */
    /* Pass all feedback for that of one receiver, as if there was no other way. */
    int as_one;
    int expect; /* tell the encoder how many there are */
    uint64_t feedback_wait_us;
    /* Packets per second that the link of the first receiver takes, with a queue of
     * 64, or 0 for any number.  Then there is pacing, and no pause between symbols. */
    unsigned first_rate;
    /* The first receiver is gone from this symbol on, or (`joins`) only there from
     * then on.  0 for neither. */
    unsigned from;
    int joins, join_late;
    /* If it is gone, tell the encoder after so many microseconds. */
    uint64_t remove_after;
    /* Or let it notice by itself, after so many. */
    uint64_t forget_after;
    /* Leave out the first receiver if its link takes fewer packets per second. */
    double min_rate;
};

struct result {
    double seconds;       /* until everything was sent */
    double overhead;      /* coded packets per symbol */
    double feedback;      /* packets of all receivers per symbol */
    double missing, late; /* fraction of symbols, those missing are late too */
    double dropped;       /* by the first receiver's queue, fraction of packets */
    double first_missing; /* fraction of symbols that the first receiver did not get */
    double gap;           /* longest time in which no symbol was accepted, seconds */
    int first_state;      /* what the encoder made of the first receiver at the end */
};

struct link {
    struct { uint8_t data[LONGEST]; size_t len; uint64_t at; } slots[SLOTS];
    size_t head, tail;
};

static uint32_t rng;

static int lost(unsigned percent) {
    rng ^= rng << 13;
    rng ^= rng >> 17;
    rng ^= rng << 5;
    return rng % 100 < percent;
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

static struct result run(struct scenario s, uint32_t seed) {
    static struct link there[MOST], back[MOST];
    static uint8_t got[MOST][SYMBOLS];
    delp_decoder *decoders[MOST];
    delp_encoder *encoder;
    delp_config config;
    uint64_t now, at, busy_until = START, repair_at = START, gone_at = 0, end = 0;
    uint64_t accepted_at = START, gap = 0;
    unsigned submitted = 0, sent = 0, reports = 0, dropped = 0, missing = 0, late = 0;
    unsigned first_missing = 0;
    struct result r;
    const uint8_t *data;
    size_t len;

    CHECK(s.receivers <= MOST && s.symbols <= SYMBOLS);
    memset(there, 0, sizeof there);
    memset(back, 0, sizeof back);
    memset(got, 0, sizeof got);
    rng = seed * 2654435769u; /* spreads the bits */
    delp_config_init(&config);
    config.symbol_size = SYMBOL;
    config.window = WINDOW;
    config.unordered = 1;
    config.feedback_wait_us = s.feedback_wait_us;
    config.pacing = s.first_rate != 0;
    config.min_rate = s.min_rate;
    config.forget_silent_after_us = s.forget_after;
    CHECK(delp_encoder_new(&config, &encoder) == DELP_OK);
    if (s.expect) CHECK(delp_encoder_expect_receivers(encoder, s.receivers) == DELP_OK);
    for (unsigned i = 0; i < s.receivers; i++) {
        config.feedback_seed = i;
        config.join_late = s.join_late && i == 0;
        CHECK(delp_decoder_new(&config, &decoders[i]) == DELP_OK);
    }

    for (now = START; !end || now < end + REST; now += STEP) {
        int there_now = s.from == 0 || (s.joins ? submitted > s.from : submitted < s.from);
        if (!there_now && !s.joins && !gone_at) gone_at = now;
        if (gone_at && s.remove_after && now == gone_at + s.remove_after) {
            CHECK(delp_encoder_remove_receiver(encoder, FIRST_ID) == 1);
            CHECK(delp_encoder_remove_receiver(encoder, FIRST_ID) == 0);
        }
        for (unsigned i = 0; i < s.receivers; i++) {
            while ((data = get(&back[i], &len, now)) != NULL) {
                CHECK((s.as_one ? delp_encoder_feedback(encoder, data, len, now)
                                : delp_encoder_feedback_from(encoder, FIRST_ID + i, data, len,
                                                             now)) == DELP_OK);
            }
        }
        while (submitted < s.symbols && (s.first_rate || now - START >= submitted * 1000ull)) {
            uint8_t symbol[SYMBOL] = {0};
            memcpy(symbol, &now, sizeof now);
            int code = delp_encoder_send_symbol(encoder, symbol, sizeof symbol);
            if (code == DELP_ERR_WINDOW_FULL) break;
            CHECK(code == DELP_OK);
            submitted++;
            if (now - accepted_at > gap) gap = now - accepted_at;
            accepted_at = now;
            repair_at = now + REPAIR_EVERY;
        }
        if (now >= repair_at) {
            CHECK(delp_encoder_repair(encoder) == DELP_OK);
            repair_at = now + REPAIR_EVERY;
        }
        while (delp_encoder_poll_packet(encoder, now, &data, &len)) {
            sent++;
            for (unsigned i = 0; i < s.receivers; i++) {
                uint64_t leaves = now;
                if (i == 0 && s.first_rate) {
                    const uint64_t packet_us = 1000000 / s.first_rate;
                    if (busy_until < now) busy_until = now;
                    if (busy_until - now >= 64 * packet_us) {
                        dropped++;
                        continue;
                    }
                    leaves = busy_until += packet_us;
                }
                if (i == 0 && !there_now) continue;
                if (!lost(i ? s.loss : s.first_loss)) put(&there[i], data, len, leaves + ONE_WAY);
            }
        }
        if (!end && submitted == s.symbols && delp_encoder_unacknowledged(encoder) == 0) {
            end = now;
        }
        for (unsigned i = 0; i < s.receivers; i++) {
            uint32_t id;
            while ((data = get(&there[i], &len, now)) != NULL) {
                CHECK(delp_decoder_receive(decoders[i], data, len, now) == DELP_OK);
            }
            if (delp_decoder_next_timeout(decoders[i], &at) && at <= now) {
                CHECK(delp_decoder_timeout(decoders[i], now) == DELP_OK);
            }
            while (delp_decoder_poll_feedback(decoders[i], &data, &len)) {
                reports++;
                if (i == 0 && !there_now) continue;
                if (!lost(i ? s.loss : s.first_loss)) put(&back[i], data, len, now + ONE_WAY);
            }
            while (delp_decoder_poll_symbol(decoders[i], &id, &data, &len)) {
                uint64_t since;
                memcpy(&since, data, sizeof since);
                CHECK(id < s.symbols && !got[i][id]);
                got[i][id] = now - since > LATE ? 2 : 1;
            }
        }
        /* Stuck, as when a receiver has left and nobody has noticed. */
        if (!end && now - START > 30 * 1000000ull) {
            end = now;
            break;
        }
    }

    /* The first receiver only counts if it was there all the time, and not left out. */
    for (unsigned id = 0; id < s.symbols; id++) first_missing += got[0][id] == 0;
    const int skip = s.from != 0 || s.min_rate > 0;
    for (unsigned i = skip; i < s.receivers; i++) {
        for (unsigned id = 0; id < s.symbols; id++) {
            missing += got[i][id] == 0;
            late += got[i][id] != 1;
        }
    }
    const double total = (double)s.symbols * (s.receivers - skip);
    r.seconds = (double)(end - START) / 1e6;
    r.overhead = (double)sent / submitted - 1;
    r.feedback = (double)reports / s.symbols;
    r.missing = missing / total;
    r.late = late / total;
    r.dropped = (double)dropped / sent;
    r.first_missing = (double)first_missing / s.symbols;
    if (submitted < s.symbols && now - accepted_at > gap) gap = now - accepted_at;
    r.gap = (double)gap / 1e6;
    r.first_state = delp_encoder_receiver_state(encoder, FIRST_ID);
    if (r.first_state == DELP_RECEIVER_LEFT_OUT) {
        /* It can still leave. */
        CHECK(delp_encoder_unacknowledged_by(encoder, FIRST_ID) == 0);
        CHECK(delp_encoder_remove_receiver(encoder, FIRST_ID) == 1);
        CHECK(delp_encoder_receiver_state(encoder, FIRST_ID) == DELP_RECEIVER_UNKNOWN);
        CHECK(delp_encoder_remove_receiver(encoder, FIRST_ID) == 0);
    }
    delp_encoder_free(encoder);
    for (unsigned i = 0; i < s.receivers; i++) delp_decoder_free(decoders[i]);
    return r;
}

static struct result show(const char *name, struct scenario s) {
    const unsigned runs = s.runs ? s.runs : 1;
    struct result r = {0};
    for (unsigned i = 1; i <= runs; i++) {
        struct result one = run(s, i);
        r.seconds += one.seconds / runs;
        r.overhead += one.overhead / runs;
        r.feedback += one.feedback / runs;
        r.missing += one.missing / runs;
        r.late += one.late / runs;
        r.dropped += one.dropped / runs;
        r.first_missing += one.first_missing / runs;
        if (one.gap > r.gap) r.gap = one.gap;
        r.first_state = one.first_state;
    }
    printf("%s: %.1f s, %.1f %% overhead, %.2f feedback per symbol, %.3f %% missing, "
           "%.3f %% late or missing, %.1f %% dropped, the first misses %.1f %%, longest gap %.2f s\n",
           name, r.seconds, 100 * r.overhead, r.feedback, 100 * r.missing, 100 * r.late,
           100 * r.dropped, 100 * r.first_missing, r.gap);
    fflush(stdout);
    return r;
}

/* Everybody gets everything, which takes telling them apart. */
static void losses(unsigned receivers, unsigned loss, unsigned first_loss, unsigned symbols,
                   unsigned runs) {
    struct scenario s = {0};
    printf("%u receivers, %u %% loss, the first %u %%, %u times %u symbols\n", receivers, loss,
           first_loss, runs, symbols);
    s.receivers = receivers;
    s.loss = loss;
    s.first_loss = first_loss;
    s.symbols = symbols;
    s.runs = runs;
    s.as_one = 1;
    struct result one = show("  as one", s);
    s.as_one = 0;
    s.expect = 1;
    struct result apart = show("  told apart", s);
    s.feedback_wait_us = 10000;
    struct result gathered = show("  and gathering feedback", s);
    CHECK(apart.missing == 0 && gathered.missing == 0);
    if (receivers > 1) {
        CHECK(one.missing > 0 && apart.late < one.late);
        CHECK(gathered.feedback < 0.6 * apart.feedback);
    }
}

int main(int argc, char **argv) {
    (void)argv;
    /* The end of a stream, and one receiver that loses more than the others. */
    losses(4, 10, 10, 100, 10);
    losses(4, 1, 20, 3000, 1);
    const unsigned runs = argc > 1 ? 10 : 1;
    if (argc > 1) {
        static const unsigned all[][3] = {
            {1, 10, 10}, {4, 10, 10}, {16, 10, 10}, {4, 1, 20}, {16, 1, 20}};
        for (size_t i = 0; i < sizeof all / sizeof *all; i++) {
            losses(all[i][0], all[i][1], all[i][2], SYMBOLS, 10);
            losses(all[i][0], all[i][1], all[i][2], 100, 200);
        }
    }

    /* The first link is much slower than the other, which has no limit. */
    puts("2 receivers, as fast as possible, the first behind 1200 packets/s");
    struct scenario slow = {0};
    slow.receivers = 2;
    slow.symbols = 3000;
    slow.first_rate = 1200;
    slow.as_one = 1;
    struct result one = show("  as one", slow);
    slow.as_one = 0;
    slow.expect = 1;
    struct result apart = show("  told apart", slow);
    CHECK(apart.missing == 0 && apart.dropped < 0.05 && apart.seconds < 3.5);
    CHECK(one.dropped > 2 * apart.dropped);

    /* One of them must not slow down the others to a rate below the minimum. */
    puts("3 receivers, as fast as possible, the first behind 500 packets/s");
    struct scenario slowest = {0};
    slowest.receivers = 3;
    slowest.symbols = 6000;
    slowest.first_rate = 500;
    slowest.expect = 1;
    struct result all = show("  no minimum", slowest);
    CHECK(all.missing == 0 && all.seconds > 11 && all.first_state == DELP_RECEIVER_COUNTS);
    slowest.min_rate = 400;
    struct result enough = show("  at least 400 packets/s", slowest);
    CHECK(enough.seconds == all.seconds && enough.first_missing == 0);
    slowest.min_rate = 1000;
    struct result without = show("  at least 1000 packets/s", slowest);
    CHECK(without.missing == 0 && without.seconds < 0.7 * all.seconds);
    CHECK(without.first_state == DELP_RECEIVER_LEFT_OUT && without.first_missing > 0);
    if (argc > 1) {
        slowest.runs = runs;
        slowest.loss = slowest.first_loss = 5;
        slowest.min_rate = 0;
        show("  no minimum, 5 % loss", slowest);
        slowest.min_rate = 1000;
        show("  at least 1000 packets/s, 5 % loss", slowest);
    }

    /* Without evict_oldest, one that has left holds up the other two. */
    puts("3 receivers, 5 % loss, the first leaves after 1000 symbols");
    struct scenario leaves = {0};
    leaves.receivers = 3;
    leaves.loss = leaves.first_loss = 5;
    leaves.symbols = 3000;
    leaves.expect = 1;
    leaves.from = 1000;
    leaves.runs = runs;
    struct result stuck = show("  not told", leaves);
    CHECK(stuck.seconds > 25 && stuck.missing > 0.5);
    leaves.remove_after = 500000;
    struct result removed = show("  told after 0.5 s", leaves);
    CHECK(removed.missing == 0 && removed.seconds < 4);
    CHECK(removed.first_state == DELP_RECEIVER_UNKNOWN);
    leaves.remove_after = 0;
    leaves.forget_after = 500000;
    struct result forgotten = show("  forgotten after 0.5 s", leaves);
    CHECK(forgotten.missing == 0 && forgotten.seconds < 4);
    CHECK(forgotten.first_state == DELP_RECEIVER_UNKNOWN);
    /* Nobody else is, however much gets lost. */
    leaves.from = 0;
    leaves.loss = leaves.first_loss = 30;
    struct result stay = show("  all stay, 30 % loss", leaves);
    CHECK(stay.missing == 0 && stay.first_state == DELP_RECEIVER_COUNTS);
    leaves.from = 1000;
    leaves.loss = leaves.first_loss = 5;
    leaves.forget_after = 0;

    /* What was sent before must not be repaired for one that comes later. */
    puts("3 receivers, 5 % loss, the first joins after 1000 symbols");
    struct scenario joins = leaves;
    joins.expect = 0;
    joins.remove_after = 0;
    joins.joins = 1;
    struct result from_start = show("  without join_late", joins);
    joins.join_late = 1;
    struct result late = show("  with join_late", joins);
    CHECK(late.overhead < 0.7 * from_start.overhead);
    puts("ok");
    return 0;
}
