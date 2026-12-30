/* Compile only geometry-dependent constants. Source x rule work stays in PL. */
#include "prd.h"
#include <errno.h>
#include <stdlib.h>
#include <string.h>

/* Same build setting as control_runtime/generated.rs. A supplied
 * mixer_input_multiplier from the active map always wins. */
#ifndef GOOFY_MIXER_INPUT_MULTIPLIER
#define GOOFY_MIXER_INPUT_MULTIPLIER 2
#endif
_Static_assert(GOOFY_MIXER_INPUT_MULTIPLIER==1 || GOOFY_MIXER_INPUT_MULTIPLIER==2,
               "unsupported ARM mixer build configuration");

static struct prd_rule term(int path,int a,int b,int64_t c,int project) {
    uint64_t w = ((uint64_t)c & ((1ULL<<40)-1)) | ((uint64_t)a<<40)
               | ((uint64_t)abs(b)<<43) | ((uint64_t)(b<0)<<46)
               | ((uint64_t)project<<47) | ((uint64_t)(path==TX_IF)<<49);
    return (struct prd_rule){.word=w,.a=a,.b=b,.path=path};
}

static void tx_rule(struct prd_plan *p,int label,int64_t t,int m,int n) {
    if(!t) return;
    struct prd_rule rf=term(TX_RF,m,0,n*t,0);
    /* A path's identity before folding is (m,n*T). Preserve the first
     * reference label. The associated IF path is always installed with it. */
    for(unsigned i=0;i<p->ns;++i)
        if(p->single[i].path==TX_RF && p->single[i].word==rf.word) return;
    rf.basis=label; rf.n=n;
    p->single[p->ns++]=rf;
    if(p->g.lo) {
        struct prd_rule branch=term(TX_IF,m,0,n*t,1);
        branch.basis=label; branch.n=n;
        p->single[p->ns++]=branch;
    }
}

int prd_plan_init(struct prd_plan *p,const struct prd_geom *g) {
    if(!p || !g) return -EINVAL;
    memset(p,0,sizeof *p);
    p->g=*g;
    if(!p->g.multiplier) p->g.multiplier=GOOFY_MIXER_INPUT_MULTIPLIER;
    if(!p->g.tx_order) p->g.tx_order=5;
    if(!p->g.sets) p->g.sets=ALL;
    if(!p->g.end) p->g.end=13000000001ULL;
    if(!p->g.side) p->g.side=1;
    if(!p->g.tone && g->pll) p->g.tone=g->pll+960000;
    g=&p->g;
    /* 5*16*6.001 GHz fits the signed 40-bit offset, and 5*13 GHz
     * fits a 36-bit multiple. LO is supplied as calibrated, not guessed. */
    if(g->rx>6000000000ULL || g->pll>6000000000ULL || g->tone>6001000000ULL ||
       g->lo>13000000000ULL || g->multiplier>16 || g->tx_order<2 || g->tx_order>5 ||
       g->first>=g->end || g->end>13000000001ULL || (g->sets & ~ALL) ||
       (g->side!=1 && g->side!=-1) || (!g->lo && g->side<0)) return -EINVAL;
    const int mult=(int)g->multiplier;
    const int64_t f=g->pll, tone=g->tone, lo=g->lo, rx=g->rx;
    int ks[27],nk=0;
    for(int k=-80;k<=80;k++)
        if((tone || !k) && (abs(k)<=8 || (k%mult==0 && abs(k)<=5*mult))) ks[nk++]=k;
    if(g->sets & ONE) {
        int have_image=0;
        for(int a=1;a<=5;a++) {
            if(a>1 && lo) p->single[p->ns++]=term(HARMONIC,a,0,0,0);
            if(a==1 && rx) {
                for(int r=-16;r<0;r+=4) for(int k=-mult;k<=mult;k++) {
                    if((!tone && k) || (abs(k)>1 && abs(k)!=mult)) continue;
                    struct prd_rule v=term(SOURCE,a,0,r*rx+k*tone,1);
                    v.r=r; v.k=k;
                    p->single[p->ns++]=v;
                }
            }
            for(int j=0;j<nk;j++) {
                int k=ks[j];
                int mirror=lo && a==1 && k*tone==-lo;
                have_image |= mirror;
                /* An image is visible only on the opposite side of LO;
                 * the same-side solution is the parent itself. */
                int path=mirror?IMAGE:(!lo && !k && a>1?HARMONIC:SOURCE);
                struct prd_rule v=term(path,a,0,k*tone,1);
                v.k=k;
                p->single[p->ns++]=v;
            }
        }
        if(lo && !have_image) p->single[p->ns++]=term(IMAGE,1,0,-lo,1);
    }
    if(g->sets & TX) {
        const int64_t bases[]={0,f,tone,lo,mult*f,mult*tone};
        /* Keep TxCheck order exactly before extending with IM4/5. */
        static const int terms[][2]={{1,-1},{1,1},{2,-1},{2,1},{1,-2},{1,2}};
        for(int t=PLL;t<=M_TONE;t++)
            for(unsigned j=0;j<6;j++)
                if(terms[j][0]+abs(terms[j][1])<=(int)g->tx_order)
                    tx_rule(p,t,bases[t],terms[j][0],terms[j][1]);
        for(int t=PLL;t<=M_TONE;t++) for(int d=4;d<=(int)g->tx_order;d++)
            for(int a=1;a<d;a++) for(int s=-1;s<=1;s+=2)
                tx_rule(p,t,bases[t],a,s*(d-a));
    }
    if(g->sets & TWO) {
        for(int d=2;d<=5;d++) for(int a=1;a<d;a++) for(int s=-1;s<=1;s+=2) {
            int b=s*(d-a);
            p->pair[p->np++]=term(PAIR_RF,a,b,0,0);
            if(!lo) continue;
            p->intermediate[p->ni++]=term(PAIR_IF,a,b,0,1);
            /* Match scan_detector.intermods ordering by (abs(k), k). */
            for(int mag=0;mag<=5*mult || mag<=8;mag++)
                for(int sign=-1;sign<=1;sign+=2) {
                    if(!mag && sign>0) continue;
                    int k=sign*mag;
                    if((!tone && k) || (abs(k)>8 && (k%mult || abs(k)>5*mult))) continue;
                    struct prd_rule v=term(PAIR_CONVERSION,a,b,k*tone,1);
                    v.k=k; p->pair[p->np++]=v;
                }
        }
    }
    return 0;
}
