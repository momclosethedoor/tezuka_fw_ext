/* TSK1 on little-endian ARM. Index is the physical RF map position. */
#ifndef OBS_TASK_MAP_H
#define OBS_TASK_MAP_H
#include "obs-watch-policy.h"
#define TASK_IOCTL 0x460d
struct task_upload {
    uint32_t magic, revision, count, previous;
    struct {uint32_t capture, field;} rows[];
};
_Static_assert(sizeof(struct task_upload)==16 && sizeof(((struct task_upload*)0)->rows[0])==8,
               "TSK1 wire layout");
static inline int task_pack(struct task_upload *dst, size_t capacity,
                            uint32_t previous, uint32_t revision,
                            uint8_t *wat, size_t len, const uint8_t *jobs, size_t bytes)
{
    struct watch_table t;
    if(previous>=revision || revision>2047 ||
       watch_table_read(&t,wat,len,WATCH_RESIDENT_MAX,13000000000ull) ||
       capacity<sizeof(*dst)+8*t.count || bytes!=(jobs?4*t.count:0)) return -1;
    dst->magic=0x314b5354u;
    dst->revision=revision;
    dst->count=t.count;
    dst->previous=previous;
    for(uint32_t i=0;i<t.count;++i) {
        struct watch_target row=watch_row(&t,i);
        dst->rows[i].capture=jobs?watch_u32(jobs+4*i):0;
        dst->rows[i].field=row.enabled?(1u<<28)|row.nco:0;
    }
    memcpy(wat+8,&revision,sizeof revision);
    return 0;
}
#endif
