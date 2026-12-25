/* Sends messages over a simulated link that loses 20 % of the packets each way
 * and takes 20 ms.
 *
 *     cargo build --release -p delp-capi
 *     cc -Idelp-capi/include delp-capi/examples/lossy.c \
 *         target/release/libdelp_c.a -lm -lpthread -ldl -o lossy && ./lossy
 */
#include "delp.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { MESSAGES = 1000, DELAY_US = 20000, QUEUE = 4096 };

/* One direction of the link.  Replace this with your sockets. */
struct link {
    struct { uint8_t *data; size_t len; uint64_t at; } queue[QUEUE];
    size_t head, tail;
};

static void put(struct link *link, const uint8_t *data, size_t len, uint64_t now) {
    static uint32_t rng = 1;
    rng = rng * 1664525u + 1013904223u;
    if ((rng >> 8) % 100 < 20 || link->tail - link->head == QUEUE) return;
    size_t i = link->tail++ % QUEUE;
    link->queue[i].data = malloc(len);
    if (!link->queue[i].data) abort();
    memcpy(link->queue[i].data, data, len);
    link->queue[i].len = len;
    link->queue[i].at = now + DELAY_US;
}

/* The caller has to free what this returns. */
static uint8_t *get(struct link *link, size_t *len, uint64_t now) {
    size_t i = link->head % QUEUE;
    if (link->head == link->tail || link->queue[i].at > now) return NULL;
    link->head++;
    *len = link->queue[i].len;
    return link->queue[i].data;
}

static void check(int code) {
    if (code != DELP_OK) {
        fprintf(stderr, "delp: %s\n", delp_strerror(code));
        exit(1);
    }
}

int main(void) {
    static struct link forward, back;
    delp_config config;
    delp_encoder *encoder;
    delp_decoder *decoder;

    delp_config_init(&config);
    config.symbol_size = 200;
    check(delp_encoder_new(&config, &encoder));
    check(delp_decoder_new(&config, &decoder));

    unsigned sent = 0, received = 0, packets = 0;
    uint64_t now, last_send = 0;
    /* One step per millisecond. */
    for (now = 0; received < MESSAGES || delp_encoder_unacknowledged(encoder) > 0; now += 1000) {
        const uint8_t *data;
        uint8_t *packet;
        size_t len;
        uint64_t at;

        /* The sender. */
        while ((packet = get(&back, &len, now)) != NULL) {
            check(delp_encoder_feedback(encoder, packet, len, now));
            free(packet);
        }
        if (sent < MESSAGES) {
            char message[1000];
            int n = snprintf(message, sizeof message, "message %u %*s", sent, (int)(sent % 900), "");
            int code = delp_encoder_send_message(encoder, message, (size_t)n);
            /* If the window is full, try again after the next feedback. */
            if (code != DELP_ERR_WINDOW_FULL) {
                check(code);
                sent++;
            }
        }
        /* Nothing sent for a while, but not all of it has arrived. */
        if (now - last_send >= 20000) check(delp_encoder_repair(encoder));
        while (delp_encoder_poll_packet(encoder, now, &data, &len)) {
            put(&forward, data, len, now);
            last_send = now;
            packets++;
        }

        /* The receiver. */
        while ((packet = get(&forward, &len, now)) != NULL) {
            check(delp_decoder_receive(decoder, packet, len, now));
            free(packet);
        }
        if (delp_decoder_next_timeout(decoder, &at) && at <= now) {
            check(delp_decoder_timeout(decoder, now));
        }
        while (delp_decoder_poll_feedback(decoder, &data, &len)) {
            put(&back, data, len, now);
        }
        while (delp_decoder_poll_message(decoder, &data, &len)) {
            char expected[1000];
            int n = snprintf(expected, sizeof expected, "message %u %*s", received,
                             (int)(received % 900), "");
            if (len != (size_t)n || memcmp(data, expected, len) != 0) {
                fprintf(stderr, "message %u is wrong\n", received);
                return 1;
            }
            received++;
        }
        if (now > 60 * 1000000ull) {
            fprintf(stderr, "stuck after %u messages\n", received);
            return 1;
        }
    }
    printf("%u messages received in %.1f s, %u packets sent\n", received, (double)now / 1e6,
           packets);

    size_t len;
    uint8_t *left;
    while ((left = get(&forward, &len, UINT64_MAX)) != NULL) free(left);
    while ((left = get(&back, &len, UINT64_MAX)) != NULL) free(left);
    delp_encoder_free(encoder);
    delp_decoder_free(decoder);
    return 0;
}
