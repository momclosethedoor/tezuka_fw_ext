#ifndef OBS_FSB1_STREAM_H
#define OBS_FSB1_STREAM_H
#include "obs-field-pal-raster.h"
#include "obs-field-visit-pal.h"

enum {
    FSB_ID=0x388, FSB_LIVE=0x38c, FSB_DIAG=0x390, FSB_CAUSES=0x394,
    FSB_CAUSE_MASK=7, FSB_DIAG_READY=1u<<5, FSB_MAX_READS=3,
    FIELD_EPOCH_LO=0x29c, FIELD_EPOCH_HI=0x2a0, FIELD_FIRST=0x2a8, FIELD_END_BYTE=0x2ac,
    MAP_VERSION=0x22c, MAP_POSITION=0x234, REAL8_BYTES_PER_S=15360000,
    RFV_ID=0x3a0, RFV_ACTIVE=0x3a4, RFV_ORIGIN=0x3a8, RFV_HEAD_ORIGIN=0x3ac,
    RFV_HEAD_LIMIT=0x3b0, RFV_SEARCH=3, REAL8_SEGMENT_BYTES=4, WATCH_REAL8_CODE=24,
    TASK_ID=0x3b4, TASK_STATUS=0x3bc, SYNC_CANDIDATES=0x3c0, SOFT_SEGMENT=64
};
/* Set once before the capture thread starts. Older FSB1 images use field-relative frames. */
static bool visit_offsets;
static bool task_supported;
static uint32_t task_revision(volatile uint32_t *reg)
{
    return task_supported ? reg[TASK_STATUS/4] & 2047u : 0;
}

static bool table_matches(const struct watch_table *wat,uint32_t version,uint32_t revision)
{
    return wat->rows && wat->task_revision==revision && (revision || wat->version==version);
}

static uint32_t stream_origin(const struct observation *o)
{
    return o->visit_offsets ? o->origin+REAL8_SEGMENT_BYTES : o->first;
}

static enum preview_result terminal_bounds(const struct preview_history *h,
    const struct observation *o,uint64_t *first,uint64_t *end)
{
    uint64_t field_first=0;
    if(o->outcome==1 && (preview_bounds(h,o->first,o->end,&field_first,end)!=PREVIEW_READY ||
                          *end-field_first>FIELD_MAX)) return PREVIEW_INVALID;
    *first=field_first;
    if(!o->visit_offsets) return PREVIEW_READY;
    if(preview_position(h,stream_origin(o),first)) return PREVIEW_INVALID;
    uint32_t visit_bytes=o->limit-o->origin;
    if(visit_bytes>=UINT32_C(0x80000000) || (visit_bytes%REAL8_SEGMENT_BYTES))
        return PREVIEW_INVALID;
    uint32_t samples=visit_bytes ? visit_bytes-REAL8_SEGMENT_BYTES : 0;
    if(*first>UINT64_MAX-samples) return PREVIEW_INVALID;
    uint64_t limit=*first+samples;
    if(o->outcome==1)
        return field_first>=*first && *end<=limit ? PREVIEW_READY : PREVIEW_INVALID;
    *end=limit;
    return PREVIEW_READY;
}

struct field_live {
    struct observation identity;
    uint32_t phase;
    uint64_t iio_through;
};

static bool same_visit(const struct observation *a, const struct observation *b)
{
    return a->epoch==b->epoch && a->version==b->version && a->position==b->position &&
           a->task_revision==b->task_revision;
}

static struct field_live sample_live(volatile uint32_t *reg, uint64_t consumed)
{
    struct field_live s = {.phase=reg[FSB_LIVE/4],.iio_through=consumed};
    if(visit_offsets) {
        if(!reg[RFV_ACTIVE/4]) return (struct field_live){0};
        s.identity.visit_offsets=true;
        s.identity.origin=reg[RFV_ORIGIN/4];
        if(!s.phase) s.phase=RFV_SEARCH;
    }
    if(s.phase==1 || s.phase==2 || s.phase==RFV_SEARCH) {
        uint64_t hi=reg[FIELD_EPOCH_HI/4];
        s.identity.epoch=(hi<<32)|reg[FIELD_EPOCH_LO/4];
        s.identity.version=reg[MAP_VERSION/4];
        s.identity.position=reg[MAP_POSITION/4];
        s.identity.task_revision=task_revision(reg);
        if(s.phase!=RFV_SEARCH) s.identity.first=reg[FIELD_FIRST/4];
        if(s.phase==2) s.identity.end=reg[FIELD_END_BYTE/4];
    } else s.phase=0;
    __sync_synchronize();
    return s;
}

static struct field_live stable_live(volatile uint32_t *reg, uint64_t consumed)
{
    struct field_live a=sample_live(reg,consumed);
    for(unsigned n=0;n<FSB_MAX_READS;++n) {
        struct field_live b=sample_live(reg,consumed);
        if(a.phase==b.phase && same_visit(&a.identity,&b.identity)
            && a.identity.first==b.identity.first && a.identity.end==b.identity.end
            && a.identity.origin==b.identity.origin)
            return b;
        a=b;
    }
    return (struct field_live){0};
}

#include "obs-field-picture.h"
#endif
