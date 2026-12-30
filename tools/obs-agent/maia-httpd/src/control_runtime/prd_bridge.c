/* Boundary between the Linux PRD1 callback and the immutable HTTP reply.
 * No global buffers, file I/O, RF commands or pointers retained across calls. */
#include "prd.h"
#include <errno.h>
#include <string.h>

struct output { unsigned char *dst; size_t room, used; };

static int collect(void *opaque, const struct prd_page *page)
{
    struct output *o = opaque;
    for (size_t t = 0; t < page->count; ++t) {
        uint64_t word = page->hits[t], y = word & ((1ULL << 34) - 1);
        unsigned i = (word >> 34) & 127, j = (word >> 41) & 127;
        unsigned r = (word >> 48) & 511;
        if ((word >> 58) || r >= page->rule_count || i >= page->source_count ||
            (page->pair ? (j <= i || j >= page->source_count) : j != 0) ||
            y < page->geometry->first || y >= page->geometry->end)
            return -EIO;
        if (!y || y == page->sources[i].hz || (page->pair && y == page->sources[j].hz))
            continue;
        if (o->room - o->used < 16) return -ENOSPC;
        const struct prd_rule *rule = &page->rules[r];
        unsigned char *out = o->dst + o->used;
        for (int k = 0; k < 8; ++k) out[k] = (unsigned char)(y >> (8*k));
        out[8] = i;
        out[9] = j;
        out[10] = rule->path;
        out[11] = rule->basis;
        out[12] = rule->a;
        out[13] = page->pair ? rule->b : rule->r;
        out[14] = rule->basis ? rule->n : rule->k;
        out[15] = (word >> 57) & 1;
        o->used += 16;
    }
    return 0;
}

/* args: RX F G L first end generation position version M order sets inverted. */
int prd_collect(int fd, const uint64_t *args, const uint64_t *pairs, unsigned n,
                unsigned char *dst, size_t room)
{
    if (!n || n > 128) return -EINVAL;
    struct prd_geom g = {
        .rx=args[0], .pll=args[1], .tone=args[2], .lo=args[3],
        .first=args[4], .end=args[5], .generation=args[6], .position=args[7],
        .map_version=args[8], .multiplier=args[9], .tx_order=args[10],
        .sets=args[11], .side=args[12] ? -1 : 1
    };
    struct prd_plan p;
    int rc = prd_plan_init(&p, &g);
    if (rc) return rc;
    struct prd_source sources[128];
    for (unsigned i=0; i<n; ++i)
        sources[i] = (struct prd_source){.id=pairs[2*i], .hz=pairs[2*i+1]};
    struct output out = {dst, room, 0};
    rc = prd_run(fd, &p, sources, n, collect, &out);
    return rc ? rc : (int)out.used;
}
