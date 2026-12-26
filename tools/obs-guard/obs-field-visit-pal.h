/* PAL/NTSC on a session-selected REAL8 clock. All coordinates are visit-relative. */
#ifndef OBS_VISIT_PAL_H
#define OBS_VISIT_PAL_H
#include "obs-field-pal-raster.h"
#include <stdbool.h>
#include <math.h>
static bool soft_marks;

enum { PAL_BINS=128 };
#define PAL_FIELD_BYTES ((unsigned)FIELD_SAMPLES(307200))
#define PAL_PICTURE_BYTES ((unsigned)FIELD_SAMPLES(306500))
#define pal_line_samples (983.04*FIELD_SCALE)
static const unsigned pal_depths[]={32,128,256,512};
enum { SHAPE_FIRST=32, SHAPE_DEEPEST=512, FIELD_TOLERANCE_LINES=2 };
#define phase_gate (15.36*FIELD_SCALE)
#define phase_slew (4.608*FIELD_SCALE)
struct pal_projection {
    int sum[PAL_BINS], count[PAL_BINS];
    double squares, previous;
    int polarity;
    unsigned first_row,votes;
    double sum_y,sum_xy,sum_yy,unwrapped;
    int fit_sign;
};
struct visit_pal {
    struct pal_projection windows[4];
    unsigned strong_seen, weak_seen, weak_used;
    unsigned rows, depth, inspected, next_half, offset, lock_row;
    double phase, tip, blank;
    /* Fold on a fixed grid. Change the raster only after acquisition so
     * independent integration windows never mix different sample clocks. */
    double fitted_period;
    int short_run, broad_run;
    unsigned broad_first;
    bool ready, anchored, rejected, release_requested;
    bool ntsc, from_marks;
    unsigned mark_run, last_mark, marked_through;
    double score;
    bool prior;
    double prior_tip,prior_blank;
    unsigned hint_row, hint_depth, sparse_mark, corrections, vertical_updates, last_vertical;
};

static double visit_line(const struct visit_pal *s)
{
    if(s->fitted_period>0) return s->fitted_period;
    return s->ntsc ? (double)FIELD_FS/15734.264 : pal_line_samples;
}

static unsigned picture_size(const struct visit_pal *s)
{
    return s->ntsc ? (unsigned)FIELD_SAMPLES(255600) : PAL_PICTURE_BYTES;
}

static int visit_sample(const struct pal_window *w, unsigned at)
{
    return pal_byte(*w,(int)at);
}

/* A projection measures phase at its midpoint. Accumulate consecutive
 * independent votes in unwrapped phase bins, separately at each depth.
 * No ADC/visit timestamps are extrapolated across a retune. */
static void visit_fit_vote(struct pal_projection *p,unsigned rows,unsigned depth,
                           int bin,int sign,double delta)
{
    if(!sign) {p->votes=0;return;}
    if(!p->votes || sign!=p->fit_sign || fabs(delta)>2) {
        p->first_row=rows-depth/2;
        p->sum_y=p->sum_xy=p->sum_yy=0;
        p->votes=0;
        p->unwrapped=bin-.5;
        p->fit_sign=sign;
    } else p->unwrapped+=delta;
    p->sum_y+=p->unwrapped;
    p->sum_xy+=p->unwrapped*p->votes;
    p->sum_yy+=p->unwrapped*p->unwrapped;
    p->votes++;
}

static void visit_fit_raster(struct visit_pal *s)
{
    if(!s->ready || !s->depth || s->fitted_period>0) return;
    double nominal=visit_line(s);
    /* One H pulse of drift over two longest windows, as in HoldAssist. */
    double limit=4.7e-6*FIELD_FS/(2*SHAPE_DEEPEST);
    unsigned best=0;
    double fitted_phase=0, fitted_period=0;
    for(unsigned d=0;d<4;d++) {
        struct pal_projection *p=&s->windows[d];
        unsigned n=p->votes,depth=pal_depths[d];
        if(n<2 || (s->blank-s->tip)*p->fit_sign<=0) continue;
        unsigned span=(n-1)*depth;
        if(span<pal_depths[1] || span<=best) continue;
        double mean_x=(n-1)*.5;
        double cov=p->sum_xy-mean_x*p->sum_y;
        double slope=cov*12./(n*((double)n*n-1));
        double residual=p->sum_yy-p->sum_y*p->sum_y/n-slope*cov;
        if(residual>n || fabs(slope)*(n-1)<.5) continue;
        double bin=nominal/PAL_BINS;
        double drift=slope*bin/depth;
        if(fabs(drift)>limit) continue;
        double mean_row=p->first_row+mean_x*depth;
        double phase=p->sum_y*bin/n-mean_row*drift;
        /* Require agreement at the last lock, not at sample zero. */
        if(fabs(remainder(phase+s->lock_row*drift-s->phase,nominal))>phase_gate) continue;
        best=span;
        fitted_period=nominal+drift;
        fitted_phase=remainder(phase,fitted_period);
    }
    if(best) {
        s->fitted_period=fitted_period;
        s->phase=fitted_phase;
    }
}

/* Fold alternating lines as in ShapeWindows. Reject a second comparable
 * pulse at another phase, and require independent, same-polarity votes. */
static void visit_vote(struct visit_pal *s, struct pal_projection *p, unsigned depth)
{
    double mean[PAL_BINS], scores[PAL_BINS], squares=p->squares;
    unsigned total=0;
    int best_bin=-1, sign=0;
    double best=depth>=128?1.5:2, tip=0, blank=0;
    for(unsigned i=0;i<PAL_BINS;i++) {
        if(p->count[i]*4 < (int)depth*3) goto reset;
        mean[i]=(double)p->sum[i]/p->count[i];
        squares-=mean[i]*p->sum[i];
        total+=p->count[i];
    }
    double noise2=fmax(0,squares)/(total-PAL_BINS)/(.75*depth);
    for(int pol=1;pol>=-1;pol-=2) {
        int peak=0;
        for(int i=0;i<PAL_BINS;i++) {
            double mid=0,left=0,right=0;
            for(int j=0;j<9;j++) mid+=mean[(i+j)&127];
            for(int j=0;j<3;j++) {
                left+=mean[(i-1-j)&127];
                right+=mean[(i+9+j)&127];
            }
            scores[i]=fmin(pol*left/3,pol*right/3)-pol*mid/9;
            if(scores[i]>scores[peak]) peak=i;
        }
        if(scores[peak]<=best || scores[peak]*scores[peak]<9*noise2) continue;
        bool unique=true;
        for(int d=9;d<=PAL_BINS-9;d++)
            if(scores[(peak+d)&127]>=.75*scores[peak]) unique=false;
        if(!unique) continue;
        best=scores[peak]; best_bin=peak; sign=pol;
        tip=(mean[(peak+3)&127]+mean[(peak+5)&127])/2;
        blank=(mean[(peak+12)&127]+mean[(peak+14)&127])/2;
    }
    if(best_bin>=0) {
        visit_fit_vote(p,s->rows,depth,best_bin,(blank-tip)*sign>=2?sign:0,
                       remainder(best_bin-p->previous,128.));
        s->hint_row=s->rows;
        s->hint_depth=depth;
        double delta=remainder(best_bin-p->previous,128.);
        bool repeated=sign==p->polarity && fabs(delta)<=2;
        /* A learned waveform may shorten acquisition. Its polarity alone
         * cannot qualify noise or an ambiguous multi-peak profile. */
        bool familiar=s->prior && best>=5*fmax(1,sqrt(noise2)) &&
            fabs(tip-s->prior_tip)+fabs(blank-s->prior_blank)<.5*fabs(blank-tip);
        bool stale=s->rows>=s->lock_row && s->rows-s->lock_row>s->depth;
        if((repeated || familiar) && (depth>=s->depth || stale) &&
           (blank-tip)*sign>=(depth>=128 && repeated ? 2 : 4)) {
            double period=visit_line(s), measured=(best_bin-.5)*period/128.;
            double residual=remainder(measured-s->phase,period);
            /* A familiar amplitude is only one vote. A distant edge needs
             * two consecutive, non-overlapping windows at this depth. */
            if((s->depth || s->prior) && fabs(residual)>phase_gate && !repeated) {
                p->previous=best_bin;
                goto reset;
            }
            s->phase=(s->depth || s->prior) && fabs(residual)<=phase_gate
                ? s->phase+fmax(-phase_slew,fmin(phase_slew,residual)) : measured;
            s->score=best/fmax(1,sqrt(noise2));
            s->from_marks=false;
            s->depth=depth; s->tip=tip; s->blank=blank; s->lock_row=s->rows;
        }
        p->previous=best_bin;
    }
reset:
    if(best_bin<0) p->votes=0;
    p->polarity=sign;
    memset(p->sum,0,sizeof p->sum);
    memset(p->count,0,sizeof p->count);
    p->squares=0;
}

/* After five equalizing half-lines a PAL broad pulse persists at both
 * 11.5 and 20 us and returns to blank before the next half-line. */
static void visit_vertical(struct visit_pal *s, const struct preview_history *h,
                           uint64_t first, unsigned end)
{
    double period=visit_line(s), half=period/2, mid=(s->tip+s->blank)/2;
    int sign=s->blank>s->tip ? 1 : -1;
    uint64_t oldest=h->consumed-h->retained;
    if(first<oldest && first+s->next_half*half+s->phase<oldest) {
        s->next_half=(unsigned)ceil(((double)(oldest-first)-s->phase)/half);
        s->short_run=s->broad_run=0;
    }
    while(true) {
        int at=(int)lround(s->phase+s->next_half*half);
        if(at+FIELD_SAMPLES(455)+16>(int)end) break;
        s->next_half++;
        if(at<0) continue;
        struct pal_window w={h->bytes,h->capacity,(size_t)((first+at)%h->capacity)};
        bool pulse=sign*(pal_level(w,FIELD_SAMPLES(16))-mid)<0;
        bool tail=sign*(pal_level(w,FIELD_SAMPLES(455))-mid)>0;
        double a=sign*(pal_level(w,FIELD_SAMPLES(177))-mid), b=sign*(pal_level(w,FIELD_SAMPLES(311))-mid);
        if(pulse && tail && a>0 && b>0) {
            if(s->broad_run) s->short_run=0;
            s->short_run++; s->broad_run=0;
        } else if(pulse && tail && a<0 && b<0 && (s->short_run>=3 || s->anchored)) {
            if(!s->broad_run) s->broad_first=(unsigned)at;
            double field=(s->ntsc?262.5:312.5)*period;
            bool near=s->anchored && s->broad_first>s->last_vertical+field/2 &&
                      fabs(remainder(s->broad_first-s->last_vertical,field))<=FIELD_TOLERANCE_LINES*period;
            if(++s->broad_run==(near?2:4) && (near || s->short_run>=3)) {
                /* Place the virtual opening 310 lines before the broad
                 * train. If outside this visit, predict the next field. */
                int first=(int)lround(s->broad_first-(s->ntsc?259.5:310)*period);
                if(!s->anchored) s->offset=(unsigned)(first<0 ? first+lround(field) : first);
                else if(near) {
                    int correction=(int)lround(remainder(s->broad_first-s->last_vertical,field));
                    int adjusted=(int)s->offset+correction;
                    s->offset=(unsigned)(adjusted<0 ? adjusted+lround(field) : adjusted);
                    s->vertical_updates++;
                }
                if(!s->anchored || near) s->last_vertical=s->broad_first;
                s->anchored=true;
            }
        } else s->short_run=s->broad_run=0;
    }
}

/* Look for the broad-pulse train between two equalizing trains in a
 * complete, H-aligned slice. A few erased pulses are allowed. The score
 * is measured in fractions of the observed sync-tip to blank excursion. */
static bool visit_broad_train(const int8_t *raw,unsigned size,const struct visit_pal *s,
                             int *opening)
{
    enum { MAX_HALVES=640, SKIRT=4 };
    struct half_pulse { float broad; bool long_ok,short_ok; } samples[MAX_HALVES];
    float scores[MAX_HALVES];
    double period=visit_line(s),half=period/2;
    double phase=fmod(s->phase-s->offset,period);
    if(phase<0) phase+=period;
    double scale=1/(16*(s->blank-s->tip));
    unsigned n=0,train=s->ntsc?6:5;
    for(;n<MAX_HALVES;n++) {
        unsigned at=(unsigned)lround(phase+n*half);
        if(at+FIELD_SAMPLES(455)+16>=size) break;
        int tip=0,mid=0,tail=0;
        for(unsigned j=0;j<16;j++) {
            tip+=raw[at+FIELD_SAMPLES(16)+j]; mid+=raw[at+FIELD_SAMPLES(177)+j]+raw[at+FIELD_SAMPLES(311)+j]; tail+=raw[at+FIELD_SAMPLES(455)+j];
        }
        double broad=(tail-.5*mid)*scale;
        bool pulse=(tail-tip)*scale>.2;
        samples[n]=(struct half_pulse){fmax(-1,fmin(1.5,broad)),pulse && broad>.4,pulse && broad<.4};
    }
    unsigned best=0;
    float peak=.50f;
    for(unsigned i=SKIRT;i+train+SKIRT<=n;i++) {
        float inner=0,outer=0;
        unsigned longs=0,shorts=0;
        for(unsigned j=i;j<i+train;j++) {inner+=samples[j].broad;longs+=samples[j].long_ok;}
        for(unsigned j=0;j<SKIRT;j++) {
            const struct half_pulse a=samples[i-SKIRT+j],b=samples[i+train+j];
            outer+=a.broad+b.broad; shorts+=a.short_ok+b.short_ok;
        }
        float score=longs>=train-2 && shorts>=SKIRT ? inner/train-fmaxf(0,outer/(2*SKIRT)) : -2;
        scores[i]=score;
        if(score>peak) {peak=score;best=i;}
    }
    if(!best) return false;
    for(unsigned i=SKIRT;i+train+SKIRT<=n;i++)
        if((i+2*train<best || best+2*train<i) && scores[i]>peak-.22f) return false;
    *opening=(int)lround(phase+best*half-(s->ntsc?259.5:310)*period);
    return true;
}

static void visit_pal_update(struct visit_pal *s,const struct preview_history *h,
                             uint64_t first,uint64_t through)
{
    if(s->rejected || through<=first || through>h->consumed) return;
    if(through-first>UINT32_MAX || first+s->inspected<h->consumed-h->retained) {
        s->rejected=true; return;
    }
    unsigned end=(unsigned)(through-first);
    if(end<=s->inspected) return;
    /* Reject an embedded segment word even if it straddles DMA blocks. */
    uint64_t cursor=first+s->inspected;
    unsigned revisit=s->inspected<115?s->inspected:115;
    cursor-=revisit;
    if(cursor<h->consumed-h->retained) { s->rejected=true; return; }
    while(cursor+2<through) {
        size_t at=(size_t)(cursor%h->capacity), n=h->capacity-at;
        if(n>through-cursor-2) n=(size_t)(through-cursor-2);
        const uint8_t *base=h->bytes+at;
        /* Bound rescans of the strong-marker suffix on candidate-only
         * lines to one PAL line rounded up to a power of two. */
        if(soft_marks && n>1024) n=1024;
        const uint8_t *m=memchr(base,128,n);
        /* A candidate may refine an existing phase only after independent
         * tip/blank checks below. It never seeds a run of trusted marks. */
        if(soft_marks) {
            const uint8_t *candidate=memchr(base,129,m?(size_t)(m-base):n);
            if(candidate) m=candidate;
        }
        if(!m) { cursor+=n; continue; }
        cursor+=(size_t)(m-(h->bytes+at));
        bool trusted=*m==128;
        if(trusted && h->bytes[(cursor+1)%h->capacity]==128 && h->bytes[(cursor+2)%h->capacity]==128) {
            s->rejected=true; return;
        }
        unsigned pos=(unsigned)(cursor-first);
        double period=visit_line(s);
        if(pos>=s->marked_through && pos+115<end) {
            if(trusted) {
                s->strong_seen++;
                double delta=pos-s->last_mark;
                s->mark_run=fabs(delta-period)<=2 ? s->mark_run+1 : 1;
                s->last_mark=pos;
            }
            if(!trusted) s->weak_seen++;
            s->marked_through=pos+1;
            if(trusted && s->mark_run>=24 && (!s->depth || s->from_marks)) {
                struct pal_window w={h->bytes,h->capacity,(size_t)(cursor%h->capacity)};
                double tip=pal_level(w,FIELD_SAMPLES(18)), blank=pal_level(w,FIELD_SAMPLES(96));
                if(fabs(blank-tip)>=4) {
                    s->phase=fmod(pos,period);
                    s->tip=tip; s->blank=blank; s->from_marks=true;
                    s->score=4; s->depth=24; s->lock_row=(unsigned)(pos/period);
                }
            } else if((s->depth || s->prior) && pos>=s->sparse_mark+period) {
                double residual=remainder(pos-s->phase,period);
                if(fabs(residual)<=phase_gate) {
                    struct pal_window w={h->bytes,h->capacity,(size_t)(cursor%h->capacity)};
                    double swing=pal_level(w,FIELD_SAMPLES(96))-pal_level(w,FIELD_SAMPLES(18));
                    if(swing*(s->blank-s->tip)>0 && fabs(swing)>=.5*fabs(s->blank-s->tip)) {
                        if(s->sparse_mark && pos-s->sparse_mark <= SHAPE_FIRST*period) {
                            s->phase+=fmax(-phase_slew,fmin(phase_slew,residual));
                            s->lock_row=(unsigned)(pos/period); s->corrections++;
                            if(!trusted) s->weak_used++;
                        }
                        s->sparse_mark=pos;
                    }
                }
            }
        }
        cursor++;
    }
    if(!s->ready) {
        double period=visit_line(s);
        while((s->rows+1)*period<=end) {
            double line=s->rows*period;
            if(first+(uint64_t)line<h->consumed-h->retained) { s->rejected=true; return; }
            struct pal_window w={h->bytes,h->capacity,(size_t)((first+(uint64_t)line)%h->capacity)};
            unsigned sample=(unsigned)(((line-(uint64_t)line)+.5)*65536.);
            unsigned bin_step=(unsigned)lround(period*65536./PAL_BINS);
            int squares=0;
            for(int i=0;i<PAL_BINS;i++,sample+=bin_step) {
                int v=visit_sample(&w,sample>>16);
                if(v==-128 || (soft_marks && v==-127)) {
                    // A dense train of actual edges may erase the same bin on
                    // every line. Use its immediate video neighbour for shape
                    // only. Never count that neighbour as a measured edge.
                    if(!soft_marks) continue;
                    v=visit_sample(&w,(sample>>16)+1);
                    if(v<=-127) continue;
                }
                s->windows[0].sum[i]+=v;
                s->windows[0].count[i]++;
                squares+=v*v;
            }
            s->windows[0].squares+=squares;
            s->rows++;
            if(s->rows%SHAPE_FIRST==0) {
                for(int d=1;d<4;d++) {
                    for(int i=0;i<PAL_BINS;i++) {
                        s->windows[d].sum[i]+=s->windows[0].sum[i];
                        s->windows[d].count[i]+=s->windows[0].count[i];
                    }
                    s->windows[d].squares+=s->windows[0].squares;
                }
                for(int d=0;d<4;d++) if(s->rows%pal_depths[d]==0)
                    visit_vote(s,&s->windows[d],pal_depths[d]);
            }
            if(s->depth && s->rows-s->lock_row<=s->depth && s->rows%32==0)
                visit_vertical(s,h,first,(unsigned)(line+period));
        }
        if(s->depth && s->rows-s->lock_row<=s->depth)
            visit_vertical(s,h,first,end);
    }
    s->inspected=end;
    /* The 512-line vote can outlive the raw ring. Select a whole retained
     * field; accumulated statistics never stand in for overwritten bytes. */
    uint64_t oldest=h->consumed-h->retained;
    if(s->depth && first+s->offset<oldest) {
        unsigned missing=(unsigned)(oldest-first-s->offset);
        unsigned field=(unsigned)lround((s->ntsc?262.5:312.5)*visit_line(s));
        s->offset+=s->anchored ? ((missing+field-1)/field)*field : missing;
    }
    if(s->depth && s->rows>=s->lock_row && s->rows-s->lock_row<=s->depth &&
       end>=s->offset+picture_size(s))
        s->ready=true;
}
#endif
