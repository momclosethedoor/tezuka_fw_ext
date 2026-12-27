/* RAM acceptance reader for an existing WAT1-marked map. One libiio buffer
 * for the complete session. This process cannot program a visit or RF map. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <glob.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <sys/resource.h>
#include <pthread.h>
#include <sys/eventfd.h>
#include <stdatomic.h>
#include "obs-field-preview.h"
#include "obs-stream-002.h"
#include "obs-watch-policy.h"

enum { FFM_ID=OBS_FFM1_ID_REG, SESSION=OBS_FFM1_SESSION, POP=OBS_FFM1_POP, LEVEL=OBS_FFM1_LEVEL,
       LOST=OBS_FFM1_LOST, HEAD=OBS_FFM1_HEAD, RUN=0x284, COMMAND=0x290, STATUS=0x294,
       FIELD_CANCEL=1u<<1, FIELD_SOURCE_FAULT=1u<<4, FIELD_SOURCE_READY=1u<<5,
       FIELD_ACTIVE=(1u<<0)|(1u<<6)|(1u<<7),
       FFM_LEVEL_COUNT=0x1ffu, FFM_HEAD_AVAILABLE=1u<<16,
       BLOCK=65536, FIELD_MAX=337924, IIO_BLOCKS=16,
       HISTORY_BLOCKS=12, RETAIN=HISTORY_BLOCKS*BLOCK };
_Static_assert(ATOMIC_INT_LOCK_FREE==2,"signal flag requires a lock-free atomic");
static _Atomic sig_atomic_t stopping;
static void stop_session(int sig) { (void)sig; stopping=1; }
static double monotonic(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC,&t);
    return t.tv_sec+t.tv_nsec*1e-9;
}
#include "obs-field-egress.h"
static int iio_in_use(void)
{
    glob_t paths={0};
    int status=glob("/sys/bus/iio/devices/iio:device*/name",0,NULL,&paths);
    int busy=-1;
    if(status) return -1;
    for(size_t i=0;i<paths.gl_pathc && busy<0;++i) {
        char name[128],pattern[1024];
        FILE *file=fopen(paths.gl_pathv[i],"r");
        if(!file) continue;
        int found=0;
        if(fgets(name,sizeof name,file)) {
            name[strcspn(name,"\r\n")]=0;
            found=!strcmp(name,"cf-ad9361-lpc");
        }
        fclose(file);
        if(!found) continue;
        size_t prefix=strlen(paths.gl_pathv[i])-strlen("name");
        if(prefix+sizeof("buffer*/enable")>sizeof pattern) break;
        memcpy(pattern,paths.gl_pathv[i],prefix);
        strcpy(pattern+prefix,"buffer*/enable");
        glob_t buffers={0};
        if(glob(pattern,0,NULL,&buffers)) break;
        busy=0;
        for(size_t j=0;j<buffers.gl_pathc;++j) {
            file=fopen(buffers.gl_pathv[j],"r");
            int state=file?fgetc(file):EOF;
            if(file) fclose(file);
            if(state!='0') {busy=1;break;}
        }
        globfree(&buffers);
    }
    globfree(&paths);
    return busy;
}
static void write_reg(volatile uint32_t *reg, unsigned offset, uint32_t value)
{
    reg[offset/4]=value;
    __sync_synchronize();
}
static void report_error(volatile uint32_t *reg, const char *reason, ssize_t iio_result)
{
    fprintf(stderr,"FFM1_ERROR stage=%s iio=%zd status=%08x session=%u level=%08x\n",
        reason,iio_result,reg==MAP_FAILED?0:reg[STATUS/4],
        reg==MAP_FAILED?0:reg[SESSION/4],reg==MAP_FAILED?0:reg[LEVEL/4]);
}
struct iio_api {
    void *(*create_local_context)(void);
    void (*context_destroy)(void *);
    void *(*context_find_device)(void *,const char *);
    int (*context_set_timeout)(void *,unsigned);
    void *(*device_find_channel)(void *,const char *,bool);
    void (*channel_enable)(void *);
    int (*device_set_kernel_buffers_count)(void *,unsigned);
    void *(*device_create_buffer)(void *,size_t,bool);
    void (*buffer_destroy)(void *);
    int (*buffer_set_blocking_mode)(void *,bool);
    int (*buffer_get_poll_fd)(void *);
};
static int load_api(void *lib,struct iio_api *api)
{
#define LOAD(name) do { api->name=dlsym(lib,"iio_" #name); if (!api->name) return -1; } while(0)
    LOAD(create_local_context); LOAD(context_destroy); LOAD(context_find_device);
    LOAD(context_set_timeout); LOAD(device_find_channel); LOAD(channel_enable);
    LOAD(device_set_kernel_buffers_count); LOAD(device_create_buffer); LOAD(buffer_destroy);
    LOAD(buffer_set_blocking_mode); LOAD(buffer_get_poll_fd);
#undef LOAD
    return 0;
}

/* ADI's legacy mmap block ABI, also used by libiio 0.26 local.c. Let libiio
 * configure and tear down the session. Use its fd for explicit dequeue/enqueue
 * so receipt handling and send never run with a block checked out. Do not
 * mix this with iio_buffer_refill(), which maintains its own dequeued ID. */
struct iio_block {
    uint32_t id, size, bytes_used, type, flags, offset;
    uint64_t timestamp;
};
_Static_assert(sizeof(struct iio_block)==32,"legacy IIO block ABI");
#define IIO_QUERY_BLOCK _IOWR('i',0xa2,struct iio_block)
#define IIO_ENQUEUE_BLOCK _IOWR('i',0xa3,struct iio_block)
#define IIO_DEQUEUE_BLOCK _IOWR('i',0xa4,struct iio_block)

#ifdef OBS_SCAN_STREAM_BENCH
enum { IIO_BENCH_BLOCKS=8, IIO_MAX_BLOCKS=IIO_BLOCKS };
#else
enum { IIO_MAX_BLOCKS=IIO_BLOCKS };
#endif
struct iio_blocks {
    void *maps[IIO_MAX_BLOCKS];
    unsigned count;
#ifdef OBS_SCAN_STREAM_BENCH
    uint64_t dequeued, returned;
    double max_checkout, last_dequeue, last_return_begin, last_return_end;
    double copy_cpu;
    long copy_voluntary, copy_involuntary;
    unsigned last_id;
    bool measure_cpu;
#endif
};

static double thread_cpu(void)
{
    struct timespec t;
    if(clock_gettime(CLOCK_THREAD_CPUTIME_ID,&t)) return -1;
    return t.tv_sec+t.tv_nsec*1e-9;
}

static int block_ioctl(int fd, unsigned long request, struct iio_block *block)
{
    int result;
    do { result=ioctl(fd,request,block); } while(result<0 && errno==EINTR && !stopping);
    return result<0 ? -errno : result;
}

static int map_blocks(int fd, struct iio_blocks *blocks)
{
    for(unsigned i=0;i<blocks->count;++i) {
        struct iio_block block={.id=i};
        int result=block_ioctl(fd,IIO_QUERY_BLOCK,&block);
        if(result<0) return result;
        if(block.id!=i || block.size!=BLOCK) return -EINVAL;
        void *map=mmap(NULL,BLOCK,PROT_READ,MAP_SHARED,fd,block.offset);
        if(map==MAP_FAILED) return -errno;
        blocks->maps[i]=map;
    }
    return 0;
}

static ssize_t read_iio_block(int fd, struct iio_blocks *blocks,
                              struct preview_history *history, const char **problem)
{
    struct iio_block block={0};
    int result=block_ioctl(fd,IIO_DEQUEUE_BLOCK,&block);
    if(result<0) {
        if(result!=-EAGAIN && result!=-EINTR) *problem="IIO block dequeue failed";
        return result;
    }
#ifdef OBS_SCAN_STREAM_BENCH
    ++blocks->dequeued;
    double start=monotonic();
    struct rusage usage_before;
    bool usage_ok=blocks->measure_cpu && !getrusage(RUSAGE_THREAD,&usage_before);
    double cpu_before=blocks->measure_cpu ? thread_cpu() : -1;
#endif
    if(block.id>=blocks->count || block.size!=BLOCK) {
        *problem="IIO block identity invalid";
        return -EINVAL;
    }
    size_t bytes=block.bytes_used;
    bool bad=bytes>BLOCK || preview_append(history,blocks->maps[block.id],bytes);
    block.bytes_used=block.size;
#ifdef OBS_SCAN_STREAM_BENCH
    if(blocks->measure_cpu) {
        double cpu_after=thread_cpu();
        struct rusage usage_after;
        blocks->copy_cpu=cpu_before>=0 && cpu_after>=0 ? cpu_after-cpu_before : -1;
        blocks->copy_voluntary=blocks->copy_involuntary=-1;
        if(usage_ok && !getrusage(RUSAGE_THREAD,&usage_after)) {
            blocks->copy_voluntary=usage_after.ru_nvcsw-usage_before.ru_nvcsw;
            blocks->copy_involuntary=usage_after.ru_nivcsw-usage_before.ru_nivcsw;
        }
    }
    blocks->last_return_begin=monotonic();
#endif
    result=block_ioctl(fd,IIO_ENQUEUE_BLOCK,&block);
    if(result<0) {
        history->retained=0;
        *problem="IIO block return failed";
        return result;
    }
#ifdef OBS_SCAN_STREAM_BENCH
    ++blocks->returned;
    blocks->last_id=block.id;
    blocks->last_dequeue=start;
    blocks->last_return_end=monotonic();
    double elapsed=blocks->last_return_end-start;
    if(elapsed>blocks->max_checkout) blocks->max_checkout=elapsed;
#endif
    if(bad) {
        *problem="IIO block length invalid";
        return -EINVAL;
    }
    return (ssize_t)bytes;
}
struct observation {
    uint64_t epoch;
    uint32_t version,position,outcome,started,first,end;
    bool focus_expired;
    bool visit_offsets;
    uint32_t origin, limit, task_revision;
};
#include "obs-fsb1-stream.h"

#ifdef OBS_SCAN_STREAM_BENCH
enum {
    DMAC_BASE=0x7c400000, DMAC_PAGE=4096, DMAC_HISTORY=8,
    DMAC_CONTROL=0x400, DMAC_NEXT_ID=0x404, DMAC_SUBMIT=0x408,
    DMAC_DONE=0x428, DMAC_EOT_ID=0x42c, DMAC_PROGRESS=0x448
};
struct dmac_sample {
    double begin, end, dequeue, enqueue_begin, enqueue_end;
    double copy_cpu;
    long copy_voluntary, copy_involuntary;
    uint32_t cause, status, control, next_id, submit, done, eot_id, progress;
    uint64_t returned;
    unsigned block;
};
struct dmac_trace {
    volatile const uint32_t *reg;
    struct dmac_sample history[DMAC_HISTORY];
    struct dmac_sample worst_checkout;
    unsigned next, count;
};
static struct dmac_trace dmac;

static struct dmac_sample dmac_read(const struct dmac_trace *trace, volatile const uint32_t *field,
                                    const struct iio_blocks *blocks)
{
    volatile const uint32_t *reg=trace->reg;
    struct dmac_sample sample={.begin=monotonic(),.returned=blocks->returned,.block=blocks->last_id,
        .dequeue=blocks->last_dequeue,.enqueue_begin=blocks->last_return_begin,.enqueue_end=blocks->last_return_end,
        .copy_cpu=blocks->copy_cpu,.copy_voluntary=blocks->copy_voluntary,.copy_involuntary=blocks->copy_involuntary};
    sample.cause=field[FSB_CAUSES/4];
    sample.status=field[STATUS/4];
    sample.control=reg[DMAC_CONTROL/4];
    sample.submit=reg[DMAC_SUBMIT/4];
    sample.next_id=reg[DMAC_NEXT_ID/4];
    sample.eot_id=reg[DMAC_EOT_ID/4];
    sample.done=reg[DMAC_DONE/4];
    sample.progress=reg[DMAC_PROGRESS/4];
    sample.end=monotonic();
    return sample;
}

static void dmac_remember(struct dmac_trace *trace, volatile const uint32_t *field,
                          const struct iio_blocks *blocks)
{
    struct dmac_sample sample=dmac_read(trace,field,blocks);
    trace->history[trace->next]=sample;
    if(sample.enqueue_end-sample.dequeue > trace->worst_checkout.enqueue_end-trace->worst_checkout.dequeue)
        trace->worst_checkout=sample;
    trace->next=(trace->next+1)%DMAC_HISTORY;
    if(trace->count<DMAC_HISTORY) ++trace->count;
}

static void dmac_print(const struct dmac_sample *s, const char *stage)
{
    fprintf(stderr,"FSB1_DMAC stage=%s t0=%.9f t1=%.9f cause=%02x fld=%08x "
        "ctrl=%08x submit=%u next=%u eot=%u done=%08x progress=%u returned=%llu iio_id=%u "
        "dequeue=%.9f enqueue0=%.9f enqueue1=%.9f copy_cpu=%.9f nvcsw=%ld nivcsw=%ld\n",
        stage,s->begin,s->end,s->cause,s->status,s->control,s->submit,s->next_id,
        s->eot_id,s->done,s->progress,(unsigned long long)s->returned,s->block,
        s->dequeue,s->enqueue_begin,s->enqueue_end,s->copy_cpu,s->copy_voluntary,s->copy_involuntary);
}

static void dmac_dump(const struct dmac_trace *trace, const struct dmac_sample *fault)
{
    unsigned first=(trace->next+DMAC_HISTORY-trace->count)%DMAC_HISTORY;
    for(unsigned n=0;n<trace->count;++n) dmac_print(&trace->history[(first+n)%DMAC_HISTORY],"after_return");
    if(trace->worst_checkout.returned) dmac_print(&trace->worst_checkout,"max_checkout");
    if(fault) dmac_print(fault,"before_stop");
}
#endif

static int wait_register(volatile uint32_t *reg, unsigned offset, uint32_t mask, uint32_t value)
{
    double deadline=monotonic()+0.1;
    while ((reg[offset/4]&mask)!=value) {
        if(monotonic()>=deadline) return -1;
        usleep(1000);
    }
    return 0;
}

static void quiesce_source(volatile uint32_t *reg, const char *reason, ssize_t iio_result,
                           uint64_t consumed, double refill_gap, const struct iio_blocks *blocks)
{
#ifdef OBS_SCAN_STREAM_BENCH
    struct dmac_sample fault={0};
    if(dmac.reg) fault=dmac_read(&dmac,reg,blocks);
#else
    (void)blocks;
#endif
    uint32_t status=reg[STATUS/4], session=reg[SESSION/4], before=reg[FSB_CAUSES/4];
    write_reg(reg,SESSION,0);
    write_reg(reg,COMMAND,FIELD_CANCEL);
    write_reg(reg,RUN,0);
    int settled=wait_register(reg,STATUS,FIELD_ACTIVE|FIELD_SOURCE_READY,0)==0;
    uint32_t after=reg[FSB_CAUSES/4];
    /* Allow sticky sampling-domain bits to settle while IIO remains open. */
    for(unsigned n=0;n<FSB_MAX_READS;++n) {
        usleep(1000);
        uint32_t next=reg[FSB_CAUSES/4];
        if(next==after) break;
        after=next;
    }
    fprintf(stderr,"FSB1_FAULT before=%02x after=%02x mask_before=%u mask_after=%u "
        "status=%08x session=%u iio=%zd consumed=%llu refill_gap_s=%.9f settled=%d stage=%s\n",
        before,after,before&FSB_CAUSE_MASK,after&FSB_CAUSE_MASK,status,session,iio_result,
        (unsigned long long)consumed,refill_gap,settled,reason);
#ifdef OBS_SCAN_STREAM_BENCH
    if(dmac.reg) dmac_dump(&dmac,&fault);
#endif
}

#include "obs-field-capture.h"

static struct observation get_head(volatile uint32_t *reg)
{
    uint32_t words[6];
    for(unsigned i=0;i<6;++i) words[i]=reg[HEAD/4+i];
    __sync_synchronize();
    struct observation o={.epoch=words[0]|((uint64_t)words[1]<<32),.version=words[2],
        .position=words[3]&65535,.outcome=(words[3]>>16)&15,.started=(words[3]>>20)&1,
        .first=words[4],.end=words[5],.task_revision=task_supported ? words[3]>>21 : 0};
    if(visit_offsets && o.started) {
        o.visit_offsets=true;
        o.origin=reg[RFV_HEAD_ORIGIN/4];
        o.limit=reg[RFV_HEAD_LIMIT/4];
    }
    return o;
}
/* Rust passes a session-private memfd via stdin. Never create a path
 * for TSK1. Slots are reclaimed only after the old FIELD visit and all
 * of its receipts have drained. A pending receipt blocks acknowledgement. */
static uint32_t task_rows,task_slots;
static off_t task_offset(uint32_t rev)
{
    return 4 + (off_t)((rev-1u)%task_slots)*(WATCH_HEADER+(WATCH_RECORD+1u)*task_rows);
}
static int task_ack(volatile uint32_t *reg, uint32_t *ack)
{
    uint32_t descriptor=reg[0x3b8/4], published=descriptor>>10;
    if(published<=*ack+1 || published>2047u ||
       (reg[TASK_STATUS/4]&(1u<<11)) ||
       (reg[STATUS/4]&FIELD_ACTIVE) ||
       (reg[LEVEL/4]&(FFM_HEAD_AVAILABLE|FFM_LEVEL_COUNT)) ||
       descriptor!=reg[0x3b8/4]) return 0;
    /* Keep a predecessor for the hand-off across a latched visit. */
    uint32_t floor=published-1;
    /* Reclaim drained pages before releasing their slots to the writer.
     * Hole punching is optional. Even without it the memfd is bounded
     * and released by the kernel on close. */
    uint32_t start=*ack?*ack:1;
    while(start<floor) {
        uint32_t span=task_slots-(start-1u)%task_slots;
        if(span>floor-start) span=floor-start;
        off_t bytes=(off_t)span*(WATCH_HEADER+(WATCH_RECORD+1u)*task_rows);
        int reclaimed=fallocate(STDIN_FILENO,3 /* KEEP_SIZE | PUNCH_HOLE */,task_offset(start),bytes);
        (void)reclaimed;
        start+=span;
    }
    if(pwrite(STDIN_FILENO,&floor,sizeof floor,0)!=sizeof floor) return -1;
    *ack=floor;
    return 0;
}

static int load_version(const char *directory,uint32_t version,uint32_t revision,
                        struct watch_table *wat,uint8_t *data)
{
    if(table_matches(wat,version,revision)) return 0;
    *wat=(struct watch_table){0};
    if(task_rows) {
        size_t bytes=WATCH_HEADER+task_rows*WATCH_RECORD;
        if(!revision || pread(STDIN_FILENO,data,bytes,task_offset(revision))!=(ssize_t)bytes ||
           watch_table_read(wat,data,bytes,WATCH_RESIDENT_MAX,13000000000ull) ||
           wat->version!=revision || wat->count!=task_rows) {
            *wat=(struct watch_table){0};
            return -1;
        }
        wat->task_revision=revision;
        return 0;
    }
    char path[1024];
    int n=revision ? snprintf(path,sizeof path,"%s/WAT1-task-%u.bin",directory,revision) :
                     snprintf(path,sizeof path,"%s/WAT1-%u.bin",directory,version);
    if(n<0 || (size_t)n>=sizeof path) return -1;
    FILE *f=fopen(path,"rb");
    if(!f) return -1;
    size_t limit=WATCH_HEADER+WATCH_RECORD*WATCH_RESIDENT_MAX+1;
    size_t len=fread(data,1,limit,f);
    int bad=ferror(f) || len==limit;
    if(fclose(f) || bad || watch_table_read(wat,data,len,WATCH_RESIDENT_MAX,13000000000ull)) return -1;
    if(wat->version!=(revision?revision:version)) {
        *wat=(struct watch_table){0};
        return -1;
    }
    wat->task_revision=revision;
    return 0;
}
/* The hardware deadline covers acquisition, capture and DMA. Only shorten the
 * opening-boundary search. FSB live phases 1 and 2 have an acquired field. */
struct focus_search {
    uint32_t version, position, budget_ticks, task_revision;
    uint64_t generation, expired[OBS_FFM1_RECEIPTS];
    bool configured;
};
enum { TIMING_HINT, TIMING_STANDARD, TIMING_PICTURE, TIMING_EMPTY, TIMING_STAGES };
struct acquisition_timing {
    uint64_t epoch;
    unsigned seen;
    unsigned hist[TIMING_STAGES][91];
};
static void observe_acquisition(struct acquisition_timing *t,const struct field_picture *p,
                                volatile uint32_t *reg,unsigned hard_ticks) {
    unsigned signals=(p->sync.hint_depth || p->alternate.hint_depth ||
                      p->sync.mark_run>=8 || p->alternate.mark_run>=8) ? 1u<<TIMING_HINT : 0;
    if((p->sync.depth>0)!=(p->alternate.depth>0)) signals|=1u<<TIMING_STANDARD;
    if(p->saved) signals|=1u<<TIMING_PICTURE;
    if(picture_empty_probe(p)) signals|=1u<<TIMING_EMPTY;
    if(p->visit.epoch!=t->epoch) {t->seen=0;t->epoch=p->visit.epoch;}
    signals&=~t->seen;
    if(!signals) return;
    unsigned left=reg[0x2b0/4];
    if(left>hard_ticks || reg[FIELD_EPOCH_LO/4]!=(uint32_t)t->epoch ||
       reg[FIELD_EPOCH_HI/4]!=(uint32_t)(t->epoch>>32) || !(reg[STATUS/4]&FIELD_ACTIVE)) return;
    unsigned ms=(hard_ticks-left)/62500;
    if(ms>90) ms=90;
    for(unsigned i=0;i<TIMING_STAGES;i++) if(signals&(1u<<i)) ++t->hist[i][ms];
    t->seen|=signals;
}
static void print_acquisition(const struct acquisition_timing *t) {
    const char *names[]={"hint","single_standard","picture","empty"};
    for(unsigned i=0;i<TIMING_STAGES;i++) {
        unsigned total=0,sum=0;
        for(unsigned j=0;j<=90;j++) total+=t->hist[i][j];
        unsigned median=0,p95=0;
        for(unsigned j=0;j<=90 && total;j++) {
            unsigned prev=sum; sum+=t->hist[i][j];
            if(prev*2<total && sum*2>=total) median=j;
            if(prev*100<total*95 && sum*100>=total*95) p95=j;
        }
        fprintf(stderr,"FIELD_TIMING stage=%s visits=%u median_ms=%u p95_ms=%u\n",names[i],total,median,p95);
    }
}
static int search_window(struct focus_search *s, volatile uint32_t *reg, const char *directory,
                         struct watch_table *wat, uint8_t *data, uint32_t hard_ticks,
                         const struct field_picture *picture) {
    if (!(reg[STATUS/4]&1) || reg[FSB_LIVE/4]!=0) return 20;
    uint32_t seq=reg[OBS_FFM1_STARTED/4], version=reg[MAP_VERSION/4], position=reg[MAP_POSITION/4];
    uint32_t revision=task_revision(reg);
    if (load_version(directory,version,revision,wat,data)) {
        *wat=(struct watch_table){0};
        return 20;
    }
    if (position>=wat->count) return 20;
    struct watch_target t=watch_row(wat,position);
    if (!t.enabled) return 20;
    if (!s->configured || s->version!=version || s->task_revision!=revision ||
        s->position!=position || s->generation!=t.generation) {
        s->task_revision=revision;
        char key[64];snprintf(key,sizeof key,"OBS_FOCUS_%llu",(unsigned long long)t.generation);
        const char *value=getenv(key);
        unsigned long ms=value?strtoul(value,NULL,10):0;
        /* A hot target did not exist in this process's launch environment. */
        char path[1024];
        int n=revision ? snprintf(path,sizeof path,"%s/WAT1-task-%u.focus",directory,revision) :
                         snprintf(path,sizeof path,"%s/WAT1-%u.focus",directory,version);
        if(task_rows) {
            unsigned char v;
            off_t at=task_offset(revision)+WATCH_HEADER+WATCH_RECORD*task_rows+position;
            if(revision && position<task_rows && pread(STDIN_FILENO,&v,1,at)==1 && v<=90) ms=v;
        } else if(n>0 && (size_t)n<sizeof path){
            FILE *file=fopen(path,"rb");
            if(file){
                if(!fseek(file,(long)position,SEEK_SET)){
                    int v=fgetc(file);
                    if(v>=0 && v<=90) ms=(unsigned long)v;
                }
                fclose(file);
            }
        }
        s->budget_ticks=ms>=1 && ms<=90 ? (uint32_t)ms*62500 : 0;
        s->version=version;s->position=position;s->generation=t.generation;s->configured=true;
    }
    uint32_t left=reg[0x2b0/4];
    if(left>hard_ticks || left<=62500) return 20;
    uint32_t elapsed=hard_ticks-left;
    uint64_t epoch=((uint64_t)reg[FIELD_EPOCH_HI/4]<<32)|reg[FIELD_EPOCH_LO/4];
    uint32_t budget=s->budget_ticks?s->budget_ticks:hard_ticks;
    if(visit_offsets) {
        bool same=picture->active && picture->visit.epoch==epoch && picture->visit.version==version &&
                  picture->visit.position==position && picture->visit.task_revision==revision;
        unsigned limit=same?picture_search_samples(picture):PAL_FIELD_BYTES;
        bool blind=same && !picture->sync.prior && !picture->alternate.prior && !picture_probe(picture) &&
                   !picture->sync.depth && !picture->alternate.depth &&
                   !picture->sync.hint_depth && !picture->alternate.hint_depth &&
                   picture->sync.mark_run<8 && picture->alternate.mark_run<8;
        /* One DMA block accounts for quantisation at a visit boundary.
         * The sample-domain decision normally ends the visit first. */
        uint32_t watchdog=(uint32_t)ceil((limit+BLOCK)*(62500000./FIELD_FS));
        if(!blind || watchdog<budget) budget=watchdog;
        if(budget>hard_ticks) budget=hard_ticks;
    }
    if(elapsed<budget) return (int)((budget-elapsed+62499)/62500);
    unsigned slot=(unsigned)(epoch%OBS_FFM1_RECEIPTS);
    if (s->expired[slot]!=epoch+1 && seq==reg[OBS_FFM1_STARTED/4] &&
        reg[MAP_VERSION/4]==version && reg[MAP_POSITION/4]==position && task_revision(reg)==revision &&
        (reg[STATUS/4]&1) && reg[FSB_LIVE/4]==0) {
        write_reg(reg,COMMAND,FIELD_CANCEL);
        s->expired[slot]=epoch+1;
    }
    return 20;
}
/* The existing receipt pipe is best effort. Never stall IIO on telemetry. */
static bool receipt_pipe;
static unsigned receipt_drops;
static int report(const struct field_picture *p,const struct observation *o, const struct watch_table *wat,
                  enum preview_result status, size_t bytes, bool send_enabled, double receipt_time)
{
    struct watch_target task={0};
    if(table_matches(wat,o->version,o->task_revision) && o->position<wat->count) task=watch_row(wat,o->position);
    bool known=task.enabled;
    char metadata[FIELD_META];
    double ready=monotonic();
    int count=snprintf(metadata,sizeof metadata,
        "{\"kind\":\"field\",\"version\":%u,\"position\":%u,\"epoch\":%llu,\"started\":%u,"
        "\"outcome\":%u,\"revision\":%llu,\"generation\":%llu,\"target_hz\":%llu,"
        "\"first\":%u,\"end\":%u,\"payload_status\":%u,\"consumed_field_bytes\":%zu,"
        "\"receipt_arm_s\":%.9f,\"payload_ready_arm_s\":%.9f,\"task_revision\":%u,\"weak_sync_marks\":%s}",
        o->version,o->position,(unsigned long long)o->epoch,o->started,o->outcome,
        (unsigned long long)(known?wat->revision:0),
        (unsigned long long)task.generation,(unsigned long long)task.hz,
        o->first,o->end,(unsigned)status,bytes,receipt_time,ready,o->task_revision,soft_marks?"true":"false");
    if(count<0 || (size_t)count>=sizeof metadata) return -1;
    if(receipt_pipe) {
        bool seen=picture_matches(p,o);
        const struct visit_pal *s=p->selected_ntsc?&p->alternate:&p->sync;
        int n=snprintf(metadata+count-1,sizeof metadata-count+1,
            ",\"focus_expired\":%u,\"bad_marker\":%u,\"rows\":[%u,%u],\"depth\":[%u,%u],"
            "\"hint\":[%u,%u],\"marks\":[%u,%u],\"anchored\":%u,\"profile\":%u,\"drops\":%u,"
            "\"probe_depth\":%u,\"row_misses\":%u,\"fit_samples\":%.5f,\"fine_v\":%u,\"fine_delta\":%d,\"fs\":%d,\"strong_seen\":%u,\"weak_seen\":%u,\"weak_used\":%u}\n",
            (unsigned)o->focus_expired,(unsigned)(seen && p->sync.rejected),
            seen?p->sync.rows:0, seen?p->alternate.rows:0,
            seen?p->sync.depth:0, seen?p->alternate.depth:0,
            seen?p->sync.hint_depth:0, seen?p->alternate.hint_depth:0,
            seen?p->sync.mark_run:0, seen?p->alternate.mark_run:0,
            (unsigned)(seen && s->anchored),(unsigned)(seen && p->profile_only),receipt_drops,
            seen && !p->sync.prior && !p->alternate.prior ? picture_probe(p):0,
            seen && p->lane?p->lane->misses:0, seen && o->outcome!=1?s->fitted_period:0.0,
            (unsigned)p->fine_v,seen?p->fine_delta:0,FIELD_FS,
            seen?s->strong_seen:0,seen?s->weak_seen:0,seen?s->weak_used:0);
        if(n<=0 || (size_t)n>=sizeof metadata-count+1 ||
           write(STDOUT_FILENO,metadata,(size_t)(count-1+n))!=(ssize_t)(count-1+n)) ++receipt_drops;
        return !known;
    }
#ifdef OBS_SCAN_STREAM_BENCH
    if (!send_enabled || getenv("OBS_FFM1_TRACE")) {
        if (puts(metadata)<0) return -1;
    }
#endif
    (void)send_enabled;
    return !known;
}

int main(int argc,char **argv)
{
    if(getenv("OBS_RECEIPT_PIPE")) {
        int flags=fcntl(STDOUT_FILENO,F_GETFL);
        receipt_pipe=flags>=0 && fcntl(STDOUT_FILENO,F_SETFL,flags|O_NONBLOCK)==0;
        signal(SIGPIPE,SIG_IGN);
    }
    if(argc!=3) { fprintf(stderr,"usage: obs-ffm1-iio WAT1-version-directory timeout-ms\n");return 2; }
    char *endptr;
    const char *rows=getenv("OBS_TASK_ROWS");
    if(rows) {
        unsigned long n=strtoul(rows,&endptr,10);
        if(*endptr || !n || n>WATCH_RESIDENT_MAX) return 2;
        task_rows=(uint32_t)n;
        const char *slots=getenv("OBS_TASK_SLOTS");
        if(!slots) return 2;
        n=strtoul(slots,&endptr,10);
        if(*endptr || !n || n>2047u ||
           4ull+n*(WATCH_HEADER+(WATCH_RECORD+1ull)*task_rows)>20ull*1024*1024) return 2;
        task_slots=(uint32_t)n;
    }
    unsigned long ms=strtoul(argv[2],&endptr,10);
    if(*endptr || !ms || ms>1000) return 2;
    int rc=1,owner=-1,guard=-1,mem=-1,stream_owned=0,pollfd=-1;
    const char *problem="allocate history and connect FIELD transport";
    const char *source_failure=NULL;
    ssize_t iio_result=0;
    uint32_t oldmode=0,oldcode=0,oldtimeout=0,oldrun=0,oldsoft=0;
    void *lib=NULL,*context=NULL,*buffer=NULL;
    struct iio_api io={0};
    struct iio_blocks blocks={.count=IIO_BLOCKS};
    struct field_capture capture={.wake=-1};
#ifdef OBS_SCAN_STREAM_BENCH
    const char *capture_mode=getenv("OBS_FSB1_CAPTURE_WORKER");
#else
    const char *capture_mode="priority";
#endif
    size_t storage_bytes=capture_mode ? FIELD_CAPTURE_BYTES : RETAIN;
    volatile uint32_t *reg=MAP_FAILED;
    struct watch_table wat={0};
    uint8_t *watch_bytes=malloc(WATCH_HEADER+WATCH_RECORD*WATCH_RESIDENT_MAX+1);
    uint8_t *storage=malloc(storage_bytes);
    struct field_egress egress={.fd=-1,.dial=-1};
    const char *host=getenv("OBS_FFM1_HOST"), *port=getenv("OBS_FFM1_PORT");
    bool send_enabled=host && port;
    struct preview_history history;
    if(!watch_bytes || preview_init(&history,storage,storage_bytes) ||
       (!!host!=!!port) || (send_enabled && field_connect(&egress,host,port,FIELD_MAX))) goto done;
    problem="load libiio";
    lib=dlopen("libiio.so.0",RTLD_NOW);
    if(!lib || load_api(lib,&io)) goto done;
    problem="acquire exclusive IIO ownership";
    owner=open("/run/obs-field1.lock",O_RDWR|O_CREAT|O_CLOEXEC,0600);
    if(owner<0 || flock(owner,LOCK_EX|LOCK_NB)) goto done;
    if(iio_in_use()!=0) goto done;
    guard=open("/dev/obs_fl_guard",O_RDONLY|O_CLOEXEC);
    uint32_t guard_status[128]={0};
    const char *authorization=getenv("OBS_FIELD1_TX_AUTHORIZED");
    unsigned expected_powerdown=!(authorization && !strcmp(authorization,"1"));
    /* Keep the accepted collector's per-series readback/ownership check. */
    problem="verify RF guard ownership and TX readback";
    if(guard<0 || ioctl(guard,0x4605,guard_status) || guard_status[0]!=2 ||
       guard_status[1]!=2 || guard_status[2] || guard_status[112]!=expected_powerdown) goto done;
    mem=open("/dev/mem",O_RDWR|O_SYNC|O_CLOEXEC);
    if(mem<0) goto done;
    problem="check FLD2/FFM1 ABI and idle session";
    reg=mmap(NULL,4096,PROT_READ|PROT_WRITE,MAP_SHARED,mem,0x7c460000);
    if(reg==MAP_FAILED || reg[FFM_ID/4]!=OBS_FFM1 || reg[0x280/4]!=OBS_FLD2 ||
       reg[FSB_ID/4]!=UINT32_C(0x31425346) || reg[SESSION/4] ||
       reg[STATUS/4]&FIELD_ACTIVE || reg[LEVEL/4]&FFM_LEVEL_COUNT) goto done;
    visit_offsets=reg[RFV_ID/4]==UINT32_C(0x31564652);
    task_supported=reg[TASK_ID/4]==UINT32_C(0x314b5354);
    const char *soft=getenv("OBS_SYNC_CANDIDATES");
    soft_marks=task_supported && visit_offsets && (!soft || strcmp(soft,"0"));
#ifdef OBS_SCAN_STREAM_BENCH
    if(getenv("OBS_FSB1_DMAC_TRACE")) {
        problem="map ADI DMAC read-only for bench diagnostics";
        void *mapping=mmap(NULL,DMAC_PAGE,PROT_READ,MAP_SHARED,mem,DMAC_BASE);
        if(mapping==MAP_FAILED) goto done;
        dmac.reg=mapping;
        blocks.measure_cpu=true;
        const char *depth=getenv("OBS_FSB1_IIO_BUFFERS");
        if(depth) {
            problem="invalid bench IIO buffer count";
            if(strcmp(depth,"8")) goto done;
            blocks.count=IIO_BENCH_BLOCKS;
        }
    }
#endif
    oldmode=reg[0x38/4];oldcode=reg[0x40/4];oldtimeout=reg[0x28c/4];
    oldrun=reg[RUN/4];stream_owned=1;
    const char *profile=getenv("OBS_FIELD_PROFILE");
    if(visit_offsets && profile) {
        if(!strcmp(profile,"color")) field_quarters=3;
        else if(!strcmp(profile,"luma")) field_quarters=2;
        else if(strcmp(profile,"full")) goto done;
    }
    write_reg(reg,RUN,0);write_reg(reg,0x38,1);write_reg(reg,0x40,FIELD_CODE);
    if(task_supported) {
        oldsoft=reg[SYNC_CANDIDATES/4];
        write_reg(reg,SYNC_CANDIDATES,soft_marks);
        if(reg[SYNC_CANDIDATES/4]!=(uint32_t)soft_marks) goto done;
    }
    write_reg(reg,0x28c,(uint32_t)ms*62500);
    problem="arm FSB1 sticky causes";
    write_reg(reg,FSB_DIAG,0);
    if(wait_register(reg,FSB_CAUSES,FSB_DIAG_READY|FSB_CAUSE_MASK,0)) goto done;
    write_reg(reg,FSB_DIAG,1);
    if(wait_register(reg,FSB_CAUSES,FSB_DIAG_READY,FSB_DIAG_READY)) goto done;
    problem="configure the IIO device and channels";
    context=io.create_local_context();
    void *dev=context?io.context_find_device(context,"cf-ad9361-lpc"):NULL;
    if(!dev || io.context_set_timeout(context,250) || io.device_set_kernel_buffers_count(dev,blocks.count)) goto done;
    void *i=io.device_find_channel(dev,"voltage0",false),*q=io.device_find_channel(dev,"voltage1",false);
    if(!i || !q) goto done;
    io.channel_enable(i);io.channel_enable(q);
    problem="create the nonblocking IIO buffer";
    buffer=io.device_create_buffer(dev,BLOCK/4,false);
    if(!buffer || io.buffer_set_blocking_mode(buffer,false)) goto done;
    if((pollfd=io.buffer_get_poll_fd(buffer))<0) goto done;
    problem="map legacy ADI IIO blocks for explicit return";
    iio_result=map_blocks(pollfd,&blocks);
    if(iio_result<0) goto done;
    problem="verify IIO is empty before real8 RUN";
    const char *probe_error=NULL;
    iio_result=read_iio_block(pollfd,&blocks,&history,&probe_error);
    if(iio_result!=-EAGAIN) goto done;
    signal(SIGINT,stop_session);signal(SIGTERM,stop_session);
    problem="real8 source failed to become ready";
    write_reg(reg,RUN,1);
    double deadline=monotonic()+0.25;
    for(;;) {
        uint32_t state=reg[STATUS/4];
        if(stopping || monotonic()>=deadline || state&FIELD_SOURCE_FAULT) goto done;
        if(state&FIELD_SOURCE_READY) break;
    }
    uint32_t lost_start=reg[LOST/4];
    if(capture_mode) {
        problem="start dedicated FIELD capture";
        if(capture_start(&capture,pollfd,reg,&blocks,&history,capture_mode)) goto done;
    }
    write_reg(reg,SESSION,1);
    if(capture.started) atomic_store_explicit(&capture.armed,true,memory_order_release);
    fprintf(stderr,"FFM1_READY block=%d history=%d dma_blocks=%u explicit_return=1 visit_stream=%s\n",
            BLOCK,RETAIN,blocks.count,visit_offsets?"RFV1":"FSB1");
    struct observation obs={0};
    struct field_live live={0};
    struct field_picture picture={0};
    const char *fine=getenv("OBS_FIELD_FINE_V");
    picture.fine_v=fine ? strcmp(fine,"1")==0 : access("/run/zefir/field-fine-v",F_OK)==0;
    uint64_t first64=0,end64=0;
    uint64_t last_terminal=0, skipped=0, picture_bytes=0;
    double last_refill=0, refill_gap=0, max_refill_gap=0;
    enum preview_result terminal_status=PREVIEW_READY;
    double receipt_time=0;
    int pending=0,draining=0,failed=0;
    struct focus_search focus={0};
    uint32_t previous_page=0, task_floor=0;
    struct acquisition_timing timing={0};
    rc=0;
    problem=NULL;
    for(;;) {
        if(stopping && !draining) {
            /* The map owner has stopped admission before signalling shutdown.
             * Keep IIO RUN asserted during the bounded suffix drain. */
            write_reg(reg,COMMAND,FIELD_CANCEL);
            draining=1;
            deadline=monotonic()+1.25;
        }
        if(send_enabled && !draining && !source_failure) field_reconnect(&egress);
        ssize_t got=-EAGAIN;
        if(capture.started) {
            got=capture_take(&capture,&history,&live);
            if(got<=0 && !source_failure) {
                source_failure=atomic_load_explicit(&capture.failure,memory_order_acquire);
                if(source_failure) rc=4;
            }
        } else
        if(!source_failure) {
#ifdef OBS_SCAN_STREAM_BENCH
            if(dmac.reg && (reg[STATUS/4]&FIELD_SOURCE_FAULT))
                source_failure="real8 hardware reported a source fault";
#endif
            if(!source_failure) {
                got=read_iio_block(pollfd,&blocks,&history,&source_failure);
                iio_result=got;
            }
            if(got>0) {
                double now=monotonic();
                if(last_refill) {
                    refill_gap=now-last_refill;
                    if(refill_gap>max_refill_gap) max_refill_gap=refill_gap;
                }
                last_refill=now;
#ifdef OBS_SCAN_STREAM_BENCH
                if(dmac.reg) dmac_remember(&dmac,reg,&blocks);
#endif
                live=stable_live(reg,history.consumed);
            }
            if(!source_failure && reg[STATUS/4]&FIELD_SOURCE_FAULT)
                source_failure="real8 hardware reported a source fault";
            if(source_failure) {
                /* Stop this generation of real8 before any new data can enter history.
                 * FFM1 still reports the marked visits; this remains its sole reader. */
                quiesce_source(reg,source_failure,iio_result,history.consumed,refill_gap,&blocks);
                rc=4;
            }
        }
        int expired=draining && monotonic()>=deadline;
        while(pending || reg[LEVEL/4]&FFM_HEAD_AVAILABLE) {
            if(!pending) {
                obs=get_head(reg);
                obs.focus_expired=obs.outcome==4 && focus.expired[obs.epoch%OBS_FFM1_RECEIPTS]==obs.epoch+1;
                receipt_time=monotonic();
                if(load_version(argv[1],obs.version,obs.task_revision,&wat,watch_bytes)) {
                    wat=(struct watch_table){0};
                    failed=1;
                }
                terminal_status=PREVIEW_READY;
                first64=end64=0;
                if(!obs.outcome || obs.outcome>7 || (obs.outcome!=1 && (obs.first||obs.end)))
                    terminal_status=PREVIEW_INVALID;
                else terminal_status=terminal_bounds(&history,&obs,&first64,&end64);
                write_reg(reg,POP,1);
                pending=1;
            }
            size_t extent=0;
            /* Report a disconnected host for this visit. A restored socket
             * must not turn a later orderly STOP into a DMA failure. */
            int offline=terminal_status==PREVIEW_READY && send_enabled && !source_failure && egress.fd<0;
            if(terminal_status==PREVIEW_READY && send_enabled) {
                if(source_failure || egress.fd<0) terminal_status=PREVIEW_LOST;
                else terminal_status=picture_publish(&picture,&obs,&wat,&history,first64,end64,&egress,&extent);
            } else if(terminal_status==PREVIEW_READY && obs.outcome==1) {
                extent=(uint32_t)(obs.end-obs.first);
                if(end64-extent<history.consumed-history.retained) terminal_status=PREVIEW_LOST;
                else if(end64>history.consumed) terminal_status=PREVIEW_WAIT;
            }
            if(terminal_status==PREVIEW_WAIT) {
                if(!expired && !source_failure) { terminal_status=PREVIEW_READY; break; }
                terminal_status=PREVIEW_LOST;
            }
            if(send_enabled && !extent) ++skipped;
            picture_bytes+=extent;
            if(report(&picture,&obs,&wat,terminal_status,extent,send_enabled,receipt_time) ||
               (!offline && terminal_status!=PREVIEW_READY)) failed=1;
            if(picture_matches(&picture,&obs)) {
                if(terminal_status==PREVIEW_READY) picture_result(&picture,extent);
                picture.active=false;
            }
            last_terminal=obs.epoch;
            pending=0;
        }
        if(got>0 && !pending && !source_failure && live.phase && live.identity.epoch>last_terminal &&
           egress.fd>=0 && !draining) {
            uint64_t first;
            if(!preview_position(&history,stream_origin(&live.identity),&first) && first<=live.iio_through) {
                if(live.identity.task_revision)
                    load_version(argv[1],live.identity.version,live.identity.task_revision,&wat,watch_bytes);
                picture_begin(&picture,&live.identity,first);
                picture_target(&picture,&wat);
                if(live.identity.visit_offsets)
                    picture_inspect(&picture,&history,live.iio_through);
                else if(live.iio_through-first<=UINT32_MAX)
                    picture.sync.inspected=(uint32_t)(live.iio_through-first);
                if(live.identity.visit_offsets) observe_acquisition(&timing,&picture,reg,(unsigned)ms*62500);
                if(live.phase==RFV_SEARCH && (picture.saved || picture_empty_probe(&picture)) && !picture.sync.rejected &&
                   !picture.sync.release_requested) {
                    struct field_live now=stable_live(reg,history.consumed);
                    if(now.phase==RFV_SEARCH && picture_matches(&picture,&now.identity) &&
                       reg[0x2b0/4]>62500 && !(reg[LEVEL/4]&FFM_HEAD_AVAILABLE)) {
                        write_reg(reg,COMMAND,FIELD_CANCEL);
                        picture.sync.release_requested=true;
                    }
                }
            }
        }
        field_pump(&egress);
        if(expired || (draining && !pending && !egress.count && !(reg[STATUS/4]&FIELD_ACTIVE) &&
           !(reg[LEVEL/4]&FFM_LEVEL_COUNT))) break;
        /* Retire only our own WAT files, after both the old visit and
         * all receipts for it have drained. Never infer drain from age. */
        if(task_rows && !pending && !draining && !source_failure &&
           task_ack(reg,&task_floor)<0) { rc=4; problem="TSK1 reader acknowledgement"; break; }
        uint32_t active_page=reg[MAP_VERSION/4];
        if(!previous_page) previous_page=active_page;
        if(!task_rows && previous_page && active_page!=previous_page && !pending &&
           !(reg[STATUS/4]&FIELD_ACTIVE) && !(reg[LEVEL/4]&(FFM_HEAD_AVAILABLE|FFM_LEVEL_COUNT)) &&
           active_page==reg[MAP_VERSION/4] && active_page &&
           getenv("OBS_HOT_FIELD")){
            const char *suffix[]={"bin","json","focus"};
            for(unsigned i=0;i<3;i++){
                char path[1024];
                int n=snprintf(path,sizeof path,"%s/WAT1-%u.%s",argv[1],previous_page,suffix[i]);
                if(n>0 && (size_t)n<sizeof path) (void)unlink(path);
            }
            previous_page=active_page;
        }
        int search_ms=20;
        if(!draining && !source_failure && !pending)
            search_ms=search_window(&focus,reg,argv[1],&wat,watch_bytes,(uint32_t)ms*62500,&picture);
        if(got>0) continue;
        int wake_fd=pollfd;
        if(capture.started) wake_fd=capture.wake;
        struct pollfd p[2]={{.fd=source_failure?-1:wake_fd,.events=POLLIN},
                            {.fd=egress.count?egress.fd:-1,.events=POLLOUT}};
        /* The accepted FIELD timeout bounds receipt observation if the IIO
         * source goes quiet; admission itself is exclusively in hardware. */
        int wait_ms=draining?(int)((deadline-monotonic())*1000)+1:(int)ms;
        if(wait_ms<0) wait_ms=0;
        if(wait_ms>20) wait_ms=20;
        if(search_ms<wait_ms)wait_ms=search_ms;
        if(poll(p,2,wait_ms)<0 && errno!=EINTR) {
            if(source_failure) break;
            source_failure="IIO poll failed";
        } else if(p[0].revents&(POLLHUP|POLLERR|POLLNVAL)) {
            source_failure="IIO poll reported a source fault";
        }
        if(source_failure && p[0].fd>=0) {
            if(capture.started) {
                capture_stop(&capture);
                if(atomic_load_explicit(&capture.failure,memory_order_acquire)) {
                    rc=4;
                    continue;
                }
            }
            quiesce_source(reg,source_failure,iio_result,history.consumed,refill_gap,&blocks);
            rc=4;
        }
    }
    if(capture.started) {
        capture_stop(&capture);
        if(atomic_load_explicit(&capture.failure,memory_order_acquire)) rc=4;
        max_refill_gap=capture.max_gap;
        fprintf(stderr,"FSB1_CAPTURE blocks=%u peak_pending=%u rejects=%u nice=%d cpu_s=%.9f\n",
            capture.produced,capture.peak,capture.rejected,capture.nice,capture.cpu);
    }
    int unsent=egress.count || (egress.abandoned && egress.fd<0);
    field_abandon(&egress);
    if(reg[LOST/4]!=lost_start || pending || failed || unsent || reg[LEVEL/4]&FFM_LEVEL_COUNT) rc=4;
    fprintf(stderr,"FFM1_STOP bytes=%llu receipt_lost=%u error=%d\n",
        (unsigned long long)history.consumed,reg[LOST/4]-lost_start,rc);
    fprintf(stderr,"FFM1_EGRESS sent=%llu sent_bytes=%llu accepted_bytes=%llu rejected=%llu abandoned=%llu "
        "partial=%llu blocked=%llu high=%u high_bytes=%zu socket_peak=%d "
        "max_wait_s=%.9f max_send_s=%.9f max_total_s=%.9f\n",
        (unsigned long long)egress.sent,(unsigned long long)egress.sent_bytes,
        (unsigned long long)egress.accepted_bytes,(unsigned long long)egress.rejected,
        (unsigned long long)egress.abandoned,(unsigned long long)egress.partial,
        (unsigned long long)egress.blocked,egress.peak,egress.peak_bytes,egress.socket_peak,
        egress.max_queue_s,egress.max_send_s,egress.max_ready_s);
    print_acquisition(&timing);
    fprintf(stderr,"FIELD_PICTURES sent=%llu skipped=%llu payload_bytes=%llu max_refill_gap_s=%.9f causes=%02x\n",
            (unsigned long long)egress.sent,(unsigned long long)skipped,
            (unsigned long long)picture_bytes,max_refill_gap,reg[FSB_CAUSES/4]);
#ifdef OBS_SCAN_STREAM_BENCH
    fprintf(stderr,"FSB1_IIO dequeued=%llu returned=%llu max_checkout_s=%.9f\n",
        (unsigned long long)blocks.dequeued,(unsigned long long)blocks.returned,blocks.max_checkout);
    if(dmac.reg && !source_failure) dmac_dump(&dmac,NULL);
#endif
done:
    capture_stop(&capture);
    if(rc && !source_failure) report_error(reg,problem?problem:"receipt, history or drain fault",iio_result);
    if(stream_owned) {write_reg(reg,SESSION,0);write_reg(reg,COMMAND,FIELD_CANCEL);write_reg(reg,RUN,0);}
    for(unsigned i=0;i<blocks.count;++i) if(blocks.maps[i]) munmap(blocks.maps[i],BLOCK);
    if(buffer) io.buffer_destroy(buffer);
    if(context) io.context_destroy(context);
    if(stream_owned) {
        write_reg(reg,0x28c,oldtimeout);
        if(task_supported) write_reg(reg,SYNC_CANDIDATES,oldsoft);
        write_reg(reg,0x40,oldcode);write_reg(reg,0x38,oldmode);
        if(!source_failure) write_reg(reg,RUN,oldrun);
    }
    if(reg!=MAP_FAILED) munmap((void*)reg,4096);
#ifdef OBS_SCAN_STREAM_BENCH
    if(dmac.reg) munmap((void*)dmac.reg,DMAC_PAGE);
#endif
    if(mem>=0) close(mem);
    if(guard>=0) close(guard);
    if(owner>=0) close(owner);
    if(lib) dlclose(lib);
    if(egress.dial>=0) close(egress.dial);
    if(egress.fd>=0) close(egress.fd);
    for(unsigned i=0;i<FIELD_QUEUE;++i) free(egress.packets[i].bytes);
    free(watch_bytes);free(storage);
    return rc;
}
