/* Synchronous array API. Caller serializes access with other PRD1 clients. */
#define _GNU_SOURCE
#include "prd.h"
#include "obs_prd1.h"
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>

static int piece(int fd,struct obs_prd1_submit *h,struct prd_page page,
                 prd_sink sink,void *user) {
    for(;;) {
        if(ioctl(fd,OBS_PRD1_SUBMIT,h)) return -errno;
        if(h->count>OBS_PRD1_RECORDS || (h->more && h->count!=OBS_PRD1_RECORDS))
            return -EIO;
        if(h->count) {
            page.hits=(const uint64_t *)h->words;
            page.count=h->count;
            int rc=sink(user,&page);
            if(rc) return rc;
        }
        if(!h->more) return 0;
        unsigned next=h->more;
        memset(h,0,sizeof *h);
        h->previous=next;
    }
}

int prd_run(int fd,const struct prd_plan *p,const struct prd_source *sources,
            unsigned count,prd_sink sink,void *user) {
    if(!p || !sources || !count || count>128 || !sink || p->ns>512 || p->np>560 || p->ni>20)
        return -EINVAL;
    for(unsigned i=0;i<count;i++) {
        if(!sources[i].hz || sources[i].hz>OBS_PRD1_MAX_HZ) return -EINVAL;
        for(unsigned j=0;j<i;j++) if(sources[i].id==sources[j].id) return -EINVAL;
    }
    struct obs_prd1_submit *h=malloc(sizeof *h+OBS_PRD1_RECORDS*sizeof(*h->words));
    if(!h) return -ENOMEM;
    const struct prd_rule *set[]={p->single,p->pair,p->intermediate};
    unsigned size[]={p->ns,p->np,p->ni};
    int rc=0;
    for(unsigned s=0;s<(count==1?1u:3u) && !rc;s++) {
        for(unsigned k=0;k<size[s] && !rc;k+=512) {
            unsigned n=size[s]-k;
            if(n>512) n=512;
            *h=(struct obs_prd1_submit){.source_count=count,.rule_count=n,
                .flags=(s?OBS_PRD1_PAIRS:0)|(p->g.side<0?OBS_PRD1_INVERT:0),
                .lo=p->g.lo,.first=p->g.first,.end=p->g.end};
            for(unsigned i=0;i<count;i++) {
                uint64_t x=sources[i].hz,l=p->g.lo;
                h->words[i]=s==2?(x>l?x-l:l-x):x;
            }
            for(unsigned i=0;i<n;i++) h->words[count+i]=set[s][k+i].word;
            struct prd_page page={.geometry=&p->g,.sources=sources,.rules=set[s]+k,
                .source_count=count,.rule_count=n,.pair=s!=0};
            rc=piece(fd,h,page,sink,user);
        }
    }
    free(h);
    return rc;
}
