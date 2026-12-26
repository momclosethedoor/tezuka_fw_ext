/* Native FIELD profile (Full, Color or Luma). Coordinates are relative to
 * THIS latched FSB opening. The caller owns source/visit and continuity checks. */
#ifndef OBS_PAL_RASTER_H
#define OBS_PAL_RASTER_H
#include "obs-field-preview.h"
/* Units are quarters of the Full output rate. Set once before IIO starts. */
static int field_quarters=4;
#define FIELD_SAMPLES(n) (((n)*field_quarters+2)/4)
#define FIELD_FS (3840000*field_quarters)
#define FIELD_SCALE (0.25*field_quarters)
#define FIELD_CODE (field_quarters==4 ? 24 : field_quarters==3 ? 28 : 20)

struct pal_raster {
    double edge, period, tip, blank;
    int lines, vertical;
};

struct pal_window {
    const uint8_t *base;
    size_t size, offset;
};

static inline int pal_byte(struct pal_window w, int i)
{
    size_t at=w.offset+(size_t)i;
    return (int8_t)w.base[at<w.size?at:at-w.size];
}

static double pal_level(struct pal_window w, int pos)
{
    int sum=0;
    for(int i=0;i<16;++i) sum+=pal_byte(w,pos+i);
    return sum/16.0;
}

/* Find ordinary H edges in four independent parts of the picture. Half-line
 * sync and vertical blanking are excluded from the horizontal estimator. */
static int pal_raster_fit(const struct preview_history *h, uint64_t first, size_t length,
                          double learned_edge, struct pal_raster *out)
{
    enum { BINS=64, MAX_MARKS=1100 };
    const double nominal=983.04*FIELD_SCALE; /* 64 us */
    if(length<(size_t)FIELD_SAMPLES(300000) || length>(size_t)FIELD_SAMPLES(308736) || first<h->consumed-h->retained ||
       first>h->consumed || length>h->consumed-first || !h->capacity) return 0;
    struct pal_window w={h->bytes,h->capacity,(size_t)(first%h->capacity)};
    int marks[MAX_MARKS], histogram[BINS]={0}, n=0;
    for(size_t pos=0;pos<length;) {
        size_t at=w.offset+pos;
        if(at>=w.size) at-=w.size;
        size_t span=w.size-at;
        if(span>length-pos) span=length-pos;
        const uint8_t *mark=memchr(w.base+at,0x80,span);
        if(!mark) { pos+=span; continue; }
        pos+=(size_t)(mark-(w.base+at));
        if(n==MAX_MARKS || (n>=2 && (int)pos-marks[n-2]==2)) return 0;
        marks[n++]=(int)pos;
        if(pos>=(size_t)FIELD_SAMPLES(20000) && pos<(size_t)FIELD_SAMPLES(300000)) histogram[(pos*25%FIELD_SAMPLES(24576))/FIELD_SAMPLES(384)]++;
        pos++;
    }
    int peak=0, best=0;
    for(int i=0;i<BINS;++i) {
        int votes=histogram[(i+63)%BINS]+histogram[i]+histogram[(i+1)%BINS];
        if(votes>best) { best=votes; peak=i; }
    }
    if(best<48) return 0;
    double phase=(peak+.5)*nominal/BINS;
    double sx=0, sy=0, sxx=0, sxy=0, tip=0, blank=0;
    int counts[4]={0}, used=0, previous=-1, positive=0, negative=0;
    for(int i=0;i<n;++i) {
        int m=marks[i];
        if(m<FIELD_SAMPLES(20000) || m>=FIELD_SAMPLES(300000) || m+128>=(int)length) continue;
        int k=(int)((m-phase)/nominal+.5);
        double residual=m-phase-k*nominal;
        if(k==previous || residual < -23*FIELD_SCALE || residual > 23*FIELD_SCALE) continue;
        double a=pal_level(w,m+FIELD_SAMPLES(18)), b=pal_level(w,m+FIELD_SAMPLES(95));
        previous=k;
        counts[(m-FIELD_SAMPLES(20000))/FIELD_SAMPLES(70000)]++;
        positive+=b-a>3; negative+=a-b>3;
        tip+=a; blank+=b; used++;
        sx+=k; sy+=m; sxx+=(double)k*k; sxy+=(double)k*m;
    }
    for(int q=0;q<4;++q) if(counts[q]<12) return 0;
    if(positive*4<used*3 && negative*4<used*3) return 0;
    double period=(used*sxy-sx*sy)/(used*sxx-sx*sx);
    if(period<982.9*FIELD_SCALE || period>983.18*FIELD_SCALE) return 0;
    phase=(sy-period*sx)/used;
    tip/=used; blank/=used;
    if((tip-blank)*(tip-blank)<16) return 0;

    /* A train of half-lines at the end must contain both equalizing
     * pulses and broad pulses, distinguished by actual sync-tip levels. */
    int boundary=n-1;
    while(boundary>0) {
        int d=marks[boundary]-marks[boundary-1];
        if(d<FIELD_SAMPLES(455) || d>FIELD_SAMPLES(529)) break;
        --boundary;
    }
    int vertical=0;
    double edge=learned_edge;
    if(n-boundary>=8 && n-boundary<=13 && marks[boundary]>FIELD_SAMPLES(300000) &&
       marks[n-1]+FIELD_SAMPLES(345)<(int)length && (int)length-marks[n-1]<FIELD_SAMPLES(1000)) {
        int broad=0, short_pulses=0;
        double mid=(tip+blank)/2;
        for(int i=boundary;i<n;++i) {
            double a=pal_level(w,marks[i]+FIELD_SAMPLES(177)), b=pal_level(w,marks[i]+FIELD_SAMPLES(311));
            if((a-mid)*(tip-blank)>0 && (b-mid)*(tip-blank)>0) broad++;
            else if(!broad) short_pulses++;
            else { broad=0; break; }
        }
        if(short_pulses>=3 && broad>=3) {
            edge=marks[boundary]-288*period;
            vertical=1;
        }
    }
    if(edge<17*nominal || edge>21*nominal) return 0;
    edge=phase+(int)((edge-phase)/period+.5)*period;
    if(edge+287*period+FIELD_SAMPLES(975)>=length) return 0;
    *out=(struct pal_raster){edge,period,tip,blank,used,vertical};
    return 1;
}
#endif
