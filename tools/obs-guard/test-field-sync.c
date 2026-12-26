#include <assert.h>
#include <stdio.h>
#include "obs-field-visit-pal.h"

static void vote(struct visit_pal *s,unsigned bin)
{
    struct pal_projection *p=&s->windows[0];
    for(unsigned i=0;i<PAL_BINS;i++) {
        int level=(i+PAL_BINS-bin)%PAL_BINS<9?-30:0;
        p->sum[i]=level*32; p->count[i]=32; p->squares+=level*level*32;
    }
    s->rows+=32;
    visit_vote(s,p,32);
}

static void check_broad_train(struct visit_pal s,int polarity)
{
    static int8_t samples[PAL_PICTURE_BYTES];
    memset(samples,0,sizeof samples);
    unsigned size=picture_size(&s), train=s.ntsc?6:5;
    double period=visit_line(&s);
    int opening=0;
    s.tip=-32*polarity; s.blank=0;
    for(unsigned i=0;lround(i*period/2)+475<size;i++) {
        unsigned at=(unsigned)lround(i*period/2);
        memset(samples+at+16,(uint8_t)(int)s.tip,16);
    }
    assert(!visit_broad_train(samples,size,&s,&opening));
    for(unsigned which=0;which<2;which++) {
        unsigned first=100+100*which;
        for(unsigned j=0;j<train;j++) {
            if(j==1 || j==3) continue; /* two erased broad pulses */
            unsigned at=(unsigned)lround((first+j)*period/2);
            memset(samples+at+177,(uint8_t)(int)s.tip,16);
            memset(samples+at+311,(uint8_t)(int)s.tip,16);
        }
        bool found=visit_broad_train(samples,size,&s,&opening);
        assert(found==(which==0));
        if(found) assert(fabs(opening-(first/2.-(s.ntsc?259.5:310))*period)<=period);
    }
}

int main(void)
{
    for(unsigned ntsc=0;ntsc<2;ntsc++) {
        struct visit_pal s={.ntsc=ntsc,.prior=true,.prior_tip=-30,.prior_blank=0};
        /* Only a coherent drift may alter period. Include phase wrap. */
        for(int direction=-1;direction<=1;direction++) {
            struct visit_pal h={.ntsc=ntsc};
            double nominal=visit_line(&h);
            for(int j=0;j<9;j++) vote(&h,(unsigned)(128+direction*(j/4))%128);
            h.ready=true;
            visit_fit_raster(&h);
            double diff=visit_line(&h)-nominal;
            assert(direction ? diff*direction>.04 && diff*direction<.071 : diff==0);
        }
        check_broad_train(s,1);
        check_broad_train(s,-1);
        vote(&s,40);
        assert(!s.depth && s.phase==0);
        vote(&s,1);
        assert(s.depth==32 && fabs(s.phase)<=phase_slew);
        double near=s.phase;
        vote(&s,43);
        assert(s.phase==near);
        vote(&s,43);
        assert(fabs(s.phase-42.5*visit_line(&s)/128)<1e-6);
    }
    puts("PAL/NTSC H hold and reacquisition, incomplete V and ambiguous V passed");
}
