/* PRD1 userspace API. One immutable call, multiple whole arrays if needed. */
#ifndef PRD_H
#define PRD_H
#include <stdint.h>
#include <stddef.h>

enum prd_path {
    SOURCE, HARMONIC, IMAGE, TX_RF, TX_IF, PAIR_RF, PAIR_CONVERSION, PAIR_IF
};
enum prd_basis { NONE, PLL, TONE, LO, M_PLL, M_TONE };
enum prd_sets { ONE=1, TX=2, TWO=4, ALL=7 };
struct prd_geom {
    uint64_t rx, pll, tone, lo, first, end, generation;
    uint32_t position, map_version, multiplier, tx_order, sets;
    int32_t side;
};
struct prd_source { uint64_t hz, id; };
struct prd_rule {
    uint64_t word;
    int32_t path, basis, a, b, r, k, n, reserved;
};
struct prd_plan {
    struct prd_geom g;
    struct prd_rule single[512], pair[560], intermediate[20];
    uint32_t ns, np, ni;
};
/* The result array stays valid only until the callback returns.
 * Hit = y[33:0], i[40:34], j[47:41], local_rule[56:48], negative_z[57].
 * The two original source IDs are sources[i].id and sources[j].id.
 * Only pair batches have a second parent. */
struct prd_page {
    const struct prd_geom *geometry;
    const struct prd_source *sources;
    const struct prd_rule *rules;
    const uint64_t *hits;
    size_t count;
    unsigned source_count, rule_count, pair;
};
typedef int (*prd_sink)(void *user, const struct prd_page *page);
int prd_plan_init(struct prd_plan *,const struct prd_geom *);
int prd_run(int fd,const struct prd_plan *,const struct prd_source *,unsigned,prd_sink,void *);
#endif
