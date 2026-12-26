/* Standalone host test. Use the actual FIELD collector selection code. */
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include "obs-watch-policy.h"
enum {FIELD_MAX=337924,FIELD_META=1024};
struct observation {uint64_t epoch;uint32_t version,position,outcome,started,first,end;
    bool focus_expired,visit_offsets;uint32_t origin,limit,task_revision;};
struct field_egress {int unused;};
static double monotonic(void){return 0;}
static int field_queue(struct field_egress *q,const char *meta,const uint8_t *raw,size_t size,double now){
    (void)q;(void)meta;(void)raw;(void)size;(void)now;
    abort();
}
#include "obs-fsb1-stream.h"

int main(void)
{
    static struct field_picture p;
    uint32_t rows[16]={1,0,1569832704,1,0,24,1,0};
    memcpy(rows+8,rows,32);
    struct watch_table wat={(uint8_t*)rows,1,7,2,2};
    unsigned extended[2]={0},deep[2]={0},spent=0;
    for(unsigned i=0;i<64;i++) {
        unsigned lane=i%2;
        struct observation o={.epoch=i+1,.version=7,.position=lane};
        picture_begin(&p,&o,0);
        picture_target(&p,&wat);
        unsigned probe=picture_probe(&p);
        extended[lane]+=probe==128;
        deep[lane]+=probe==512;
        spent+=probe?2*probe:64;
        assert(p.lane->misses==i/2);
        picture_result(&p,0);
    }
    assert(extended[0]==6 && extended[1]==6 && deep[0]==1 && deep[1]==2 && spent==9280);
    for(unsigned i=0;i<64;i++) {
        struct observation o={.epoch=i+65,.version=7,.position=i%2};
        picture_begin(&p,&o,0);
        picture_target(&p,&wat);
        if(i%2) assert(p.lane->misses==32+i/2);
        else p.track->learned=true;
        picture_result(&p,i%2?0:306500);
    }
    assert(p.track->learned && p.track->row[0].misses==0 && p.track->row[1].misses==64);
    p.track=&p.tracks[0];
    for(unsigned rows=240;rows<=288;rows+=48) {
        int16_t lines[288]={0};
        for(unsigned i=0;i<rows;i++) p.track->lines[i]=(int16_t)((i*173u*i+79*i)%8191);
        for(int d=-2;d<=2;d++) {
            for(unsigned i=0;i<rows;i++) lines[(i+rows+d)%rows]=p.track->lines[i];
            p.fine_v=false;
            assert(fine_rotation(&p,lines,rows,0)==0);
            p.fine_v=true;
            assert(fine_rotation(&p,lines,rows,0)==(rows+d)%rows);
        }
        memset(lines,0,sizeof lines);
        assert(fine_rotation(&p,lines,rows,12)==12);
    }
    puts("Fine V off/on, signed wrap and flat fallback passed");
    puts("A/B independent probe schedule, preserved budget and one-sided loss passed");
}
