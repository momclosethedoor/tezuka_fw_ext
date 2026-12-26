/* Collect locally. Only a terminal receipt can publish one complete R8P1. */
#ifndef OBS_FIELD_PICTURE_H
#define OBS_FIELD_PICTURE_H
enum { PROFILE_ROWS=48, TRACK_SLOTS=128 };
/* A target shares the video standard and luminance template. Retuning
 * breaks the sample clock, so keep probe cadence and H priors per RX row. */
struct row_tracking {
    uint32_t key, misses;
    uint64_t epoch;
    bool learned,ntsc;
    double phase,tip,blank;
};
struct target_tracking {
    struct row_tracking row[2];
    uint64_t generation,hz,epoch;
    unsigned misses;
    bool learned,ntsc;
    uint16_t last_rotation;
    double phase,tip,blank;
    float profile[PROFILE_ROWS];
    int16_t lines[288]; /* sums over the same 256 samples as the coarse profile */
};
struct field_picture {
    struct observation visit;
    struct visit_pal sync;
    struct visit_pal alternate;
    struct target_tracking tracks[TRACK_SLOTS], *track;
    struct row_tracking *lane;
    unsigned rotation, saved_size, profile_through;
    bool selected_ntsc, matched, profile_only, fine_v;
    int fine_delta;
    uint64_t first;
    bool active, marker_checked, saved;
    uint8_t bytes[FIELD_MAX];
    struct raster_anchor {
        uint64_t epoch, generation, hz, revision;
        uint32_t version, position;
        double edge;
    } anchors[16];
};

static bool picture_matches(const struct field_picture *p,const struct observation *o)
{
    return p->active && same_visit(&p->visit,o) && p->visit.origin==o->origin;
}

static void picture_begin(struct field_picture *p,const struct observation *o,uint64_t first)
{
    if(picture_matches(p,o)) return;
    p->visit=*o;
    p->first=first;
    p->active=true;
    p->saved=false;
    p->marker_checked=false;
    memset(&p->sync,0,sizeof p->sync);
    memset(&p->alternate,0,sizeof p->alternate);
    p->alternate.ntsc=true;
    p->track=NULL;
    p->lane=NULL; p->selected_ntsc=false;
    p->matched=false;
    p->fine_delta=0;
    p->rotation=0;
    p->saved_size=0;
    p->profile_through=0;
    p->profile_only=false;
}

static void picture_lane(struct field_picture *p)
{
    struct target_tracking *t=p->track;
    uint32_t key=p->visit.position+1;
    struct row_tracking *a=t->row,*b=a+1;
    struct row_tracking *r=a->key==key?a:b->key==key?b:
        !a->key?a:!b->key?b:a->epoch<=b->epoch?a:b;
    if(r->key!=key) *r=(struct row_tracking){.key=key};
    p->lane=r;
    r->epoch=p->visit.epoch;
    if(!t->learned || r->misses>=3) return;
    struct visit_pal *s=t->ntsc?&p->alternate:&p->sync;
    bool own=r->learned && r->ntsc==t->ntsc;
    s->prior=true;
    s->phase=own?r->phase:t->phase;
    s->tip=s->prior_tip=own?r->tip:t->tip;
    s->blank=s->prior_blank=own?r->blank:t->blank;
}

static void picture_target(struct field_picture *p,const struct watch_table *wat)
{
    if(p->track || !table_matches(wat,p->visit.version,p->visit.task_revision) ||
       p->visit.position>=wat->count) return;
    struct watch_target t=watch_row(wat,p->visit.position);
    if(!t.enabled || !t.generation) return;
    struct target_tracking *slot=p->tracks;
    for(unsigned i=0;i<TRACK_SLOTS;i++) {
        struct target_tracking *entry=&p->tracks[i];
        if(entry->generation==t.generation && entry->hz==t.hz) {
            p->track=entry;
            picture_lane(p);
            return;
        }
        if(entry->epoch<slot->epoch) slot=entry;
    }
    *slot=(struct target_tracking){.generation=t.generation,.hz=t.hz,.epoch=p->visit.epoch};
    p->track=slot;
    picture_lane(p);
}

static void picture_result(struct field_picture *p,size_t extent)
{
    struct target_tracking *t=p->track;
    if(!t) return;
    t->epoch=p->visit.epoch;
    struct row_tracking *r=p->lane;
    if(r) {
        if(extent) {
            r->misses=0;
            if(t->learned && !p->profile_only) {
                r->learned=true; r->ntsc=t->ntsc;
                r->phase=t->phase; r->tip=t->tip; r->blank=t->blank;
            }
        } else {
            /* Preserve modulo 16 when the counter wraps. */
            r->misses=r->misses<1024?r->misses+1:17;
            if(r->misses>=3) r->learned=false;
        }
    }
    if(extent) t->misses=0;
    else {
        t->misses=t->misses<1024?t->misses+1:5;
        if(t->misses>=3) {
            t->learned=false;
            t->row[0].learned=t->row[1].learned=false;
        }
    }
}

static unsigned picture_probe(const struct field_picture *p)
{
    if(!p->lane || !p->lane->misses) return 0;
    /* Stagger extended probes by two local misses. Each row gets its own
     * fourth/sixteenth opportunities even when its neighbour succeeds. */
    unsigned turn=p->lane->misses+2u*(p->lane==&p->track->row[1]);
    return turn%4 ? 0 : turn%16 ? pal_depths[1] : SHAPE_DEEPEST;
}

static unsigned picture_search_samples(const struct field_picture *p)
{
    /* Each stage must fund its next independent observation. The slower
     * PAL hypothesis sets the ceiling while the standard is uncertain. */
    unsigned rows=2*SHAPE_FIRST;
    unsigned probe_depth=picture_probe(p);
    if(probe_depth) rows=2*probe_depth;
    if(p->sync.prior || p->alternate.prior) rows=(unsigned)ceil(PAL_FIELD_BYTES/pal_line_samples);
    const struct visit_pal *hypotheses[]={&p->sync,&p->alternate};
    for(unsigned i=0;i<2;i++) {
        const struct visit_pal *s=hypotheses[i];
        unsigned target=0;
        if(s->depth) target=s->lock_row+(unsigned)ceil(picture_size(s)/visit_line(s))+1;
        if(s->hint_depth) {
            unsigned next=SHAPE_DEEPEST;
            for(unsigned k=1;k<4;k++) if(s->hint_depth<pal_depths[k]) {next=pal_depths[k];break;}
            unsigned probe=s->hint_row+next;
            if(probe>target) target=probe;
        }
        if(s->mark_run>=8 && !s->depth) {
            unsigned probe=(unsigned)(s->last_mark/visit_line(s))+24;
            if(probe>target) target=probe;
        }
        if(target>rows) rows=target;
    }
    if(rows>2*SHAPE_DEEPEST) rows=2*SHAPE_DEEPEST;
    return (unsigned)ceil(rows*pal_line_samples);
}

static bool picture_empty_probe(const struct field_picture *p)
{
    return !p->saved && p->sync.inspected>=picture_search_samples(p);
}

/* A retune breaks the sample clock. Reacquire vertical displacement from
 * the current luminance profile rather than advancing old DMA offsets. */
static void line_profile(const struct field_picture *p,double edge,double period,
                         unsigned rows,float profile[PROFILE_ROWS],int16_t *lines)
{
    for(unsigned i=0;i<PROFILE_ROWS;i++) {
        unsigned begin=i*rows/PROFILE_ROWS,end=(i+1)*rows/PROFILE_ROWS;
        int sum=0;
        for(unsigned row=begin;row<end;row++) {
            unsigned x=(unsigned)(edge+row*period);
            int line=0;
            for(unsigned k=0;k<256;k++) line+=(int8_t)p->bytes[x+FIELD_SAMPLES(170+3*k)];
            if(lines) lines[row]=(int16_t)line;
            sum+=line;
        }
        profile[i]=(float)sum/(256*(end-begin));
    }
}

static int profile_shift(const float *old,const float *now,unsigned last)
{
    double mean=0,avg=0,a=0,b=0,scores[PROFILE_ROWS];
    for(unsigned i=0;i<PROFILE_ROWS;i++) {mean+=old[i];avg+=now[i];}
    mean/=PROFILE_ROWS; avg/=PROFILE_ROWS;
    for(unsigned i=0;i<PROFILE_ROWS;i++) {
        double x=old[i]-mean,y=now[i]-avg;
        a+=x*x; b+=y*y;
    }
    if(a<.16*PROFILE_ROWS || b<.04*PROFILE_ROWS) return -1;
    double scale=1/sqrt(a*b);
    unsigned best=0;
    for(unsigned k=0;k<PROFILE_ROWS;k++) {
        double sum=0;
        for(unsigned i=0;i<PROFILE_ROWS;i++) sum+=(old[i]-mean)*(now[(i+k)%PROFILE_ROWS]-avg);
        scores[k]=sum*scale;
        if(scores[k]>scores[best]) best=k;
    }
    if(scores[best]<.80) return -1;
    for(unsigned d=3;d<PROFILE_ROWS-2;d++)
        if(scores[(best+d)%PROFILE_ROWS]>scores[best]-.08) return -1;
    /* A large roll must also fit both halves separately. A bright feature
     * in one half can dominate the full-field correlation on a weak visit. */
    unsigned delta=(best+PROFILE_ROWS-last)%PROFILE_ROWS;
    if(delta>1 && delta<PROFILE_ROWS-1) {
        for(unsigned start=0;start<PROFILE_ROWS;start+=PROFILE_ROWS/2) {
            double sx=0,sy=0,xx=0,yy=0,xy=0;
            const unsigned n=PROFILE_ROWS/2;
            for(unsigned i=start;i<start+n;i++) {
                double x=old[i],y=now[(i+best)%PROFILE_ROWS];
                sx+=x; sy+=y; xx+=x*x; yy+=y*y; xy+=x*y;
            }
            double cov=xy-sx*sy/n, vx=xx-sx*sx/n, vy=yy-sy*sy/n;
            if(vx<.16*n || vy<.04*n || cov<=0 || cov*cov<.80*.80*vx*vy) return -1;
        }
    }
    return (int)best;
}

/* Only refine a displacement already accepted by profile_shift. Neither
 * missing contrast nor an ambiguous best line may reject a field. */
static unsigned fine_rotation(struct field_picture *p,const int16_t *lines,
                              unsigned rows,unsigned coarse)
{
    if(!p->fine_v) return coarse;
    const int16_t *reference=p->track->lines;
    double x=0,y=0,xx=0,yy=0;
    for(unsigned i=0;i<rows;i++){
        double a=reference[i],b=lines[i];
        x+=a; y+=b; xx+=a*a; yy+=b*b;
    }
    double vx=xx-x*x/rows,vy=yy-y*y/rows;
    if(vx<=0 || vy<=0) return coarse;
    double scale=1/sqrt(vx*vy),best=-2,next=-2;
    int delta=0, radius=(int)(rows/PROFILE_ROWS)/2;
    for(int k=-radius;k<=radius;k++){
        unsigned j=(unsigned)((int)(coarse+rows)+k)%rows;
        double xy=0;
        for(unsigned i=0;i<rows;i++){
            xy+=(double)reference[i]*lines[j];
            if(++j==rows) j=0;
        }
        double score=(xy-x*y/rows)*scale;
        if(score>best){ next=best; best=score; delta=k; }
        else if(score>next) next=score;
    }
    /* Preserve the coarse result on repeated stripes or a near tie. */
    if(best<.80 || best-next<.01) return coarse;
    p->fine_delta=delta;
    return (unsigned)((int)(coarse+rows)+delta)%rows;
}

static double picture_edge(const struct visit_pal *s,unsigned offset)
{
    double phase=s->phase-offset,period=visit_line(s);
    return phase+round(((s->ntsc?16:19)*period-phase)/period)*period;
}

static enum preview_result picture_copy(struct field_picture *p,const struct preview_history *h,
                                        uint64_t first,size_t length)
{
    if(!length || length>sizeof p->bytes || length>h->capacity) return PREVIEW_INVALID;
    if(first<h->consumed-h->retained) return PREVIEW_LOST;
    if(first>h->consumed || length>h->consumed-first) return PREVIEW_WAIT;
    size_t i=(size_t)(first%h->capacity), n=h->capacity-i;
    if(n>length) n=length;
    memcpy(p->bytes,h->bytes+i,n);
    memcpy(p->bytes+n,h->bytes,length-n);
    return PREVIEW_READY;
}

static void picture_from_history(struct field_picture *p,const struct preview_history *h,uint64_t through)
{
    struct target_tracking *t=p->track;
    if(!t || !t->learned || (p->lane && p->lane->misses>=3)) return;
    struct visit_pal *s=t->ntsc?&p->alternate:&p->sync;
    if(s->anchored) return;
    unsigned size=picture_size(s),rows=t->ntsc?240:288;
    if(through-p->first < (uint64_t)p->profile_through+size) return;
    unsigned offset=p->profile_through;
    p->profile_through=(unsigned)(through-p->first);
    if(picture_copy(p,h,p->first+offset,size)!=PREVIEW_READY) return;
    /* Row luminance identifies vertical displacement. It cannot resolve
     * quarter-line horizontal aliases. Use the independent H tracker. */
    float current[PROFILE_ROWS];
    int16_t lines[288];
    line_profile(p,picture_edge(s,offset),visit_line(s),rows,current,p->fine_v?lines:NULL);
    int rotation=profile_shift(t->profile,current,t->last_rotation*PROFILE_ROWS/rows);
    if(rotation<0) return;
    s->offset=offset;
    s->tip=t->tip; s->blank=t->blank; s->depth=0; s->anchored=false;
    p->rotation=fine_rotation(p,lines,rows,(unsigned)rotation*rows/PROFILE_ROWS);
    p->matched=true; p->profile_only=true;
    p->selected_ntsc=t->ntsc; p->saved_size=size; p->saved=true;
}

static void picture_inspect(struct field_picture *p,const struct preview_history *h,uint64_t through)
{
    if(!p->visit.visit_offsets || p->sync.rejected || through<=p->first) return;
    if(!p->marker_checked) {
        const uint8_t header[]={128,128,128,FIELD_CODE | (soft_marks?SOFT_SEGMENT:0)};
        if(p->first<sizeof header || p->first-sizeof header<h->consumed-h->retained) {
            p->sync.rejected=true; return;
        }
        for(size_t i=0;i<sizeof header;i++)
            if(h->bytes[(p->first-sizeof header+i)%h->capacity]!=header[i]) {
                p->sync.rejected=true; return;
            }
        p->marker_checked=true;
    }
    if(p->saved) return;
    visit_pal_update(&p->sync,h,p->first,through);
    visit_pal_update(&p->alternate,h,p->first,through);
    if(p->sync.rejected || p->alternate.rejected) {p->sync.rejected=true;return;}
    struct visit_pal *s=&p->sync,*other=&p->alternate;
    double pal=s->score+8*s->anchored,ntsc=other->score+8*other->anchored;
    if(p->track && p->track->learned) {
        if(p->track->ntsc) ntsc+=1; else pal+=1;
    }
    if(s->ready && other->ready && !s->anchored && !other->anchored && fabs(ntsc-pal)<.5) return;
    if(ntsc>pal) s=other;
    if(!s->ready) {picture_from_history(p,h,through);return;}
    visit_fit_raster(s);
    p->saved_size=picture_size(s);
    p->saved=picture_copy(p,h,p->first+s->offset,p->saved_size)==PREVIEW_READY;
    if(!p->saved) {p->sync.rejected=true;return;}
    p->selected_ntsc=s->ntsc;
}

static enum preview_result picture_publish(struct field_picture *p,const struct observation *o,
    const struct watch_table *wat,const struct preview_history *h,uint64_t origin,uint64_t through,
    struct field_egress *q,size_t *published)
{
    *published=0;
    if(!o->started || (o->outcome!=1 && o->outcome!=2 && o->outcome!=4)) return PREVIEW_READY;
    if(!table_matches(wat,o->version,o->task_revision) || o->position>=wat->count) return PREVIEW_INVALID;
    struct watch_target t=watch_row(wat,o->position);
    if(!t.enabled || t.code!=WATCH_REAL8_CODE) return PREVIEW_INVALID;
    bool native=o->outcome==1;
    size_t length=0;
    uint64_t start=0;
    char geometry[256]="";
    struct raster_anchor *a=&p->anchors[o->position%16];
    bool recent=a->generation==t.generation && a->revision==wat->revision && a->hz==t.hz &&
                a->position==o->position && a->version==o->version && a->epoch<o->epoch &&
                o->epoch-a->epoch<=(uint64_t)8*wat->count;
    if(!native && o->visit_offsets) {
        picture_begin(p,o,origin);
        picture_target(p,wat);
        if(o->outcome==4 && !p->sync.release_requested && !o->focus_expired) return PREVIEW_READY;
        picture_inspect(p,h,through<h->consumed?through:h->consumed);
        if(p->sync.rejected) return PREVIEW_READY;
        if(!p->saved) return through>h->consumed ? PREVIEW_WAIT : PREVIEW_READY;
        struct visit_pal *s=p->selected_ntsc?&p->alternate:&p->sync;
        start=origin+s->offset;
        length=p->saved_size;
        if(start>through || length>through-start) return PREVIEW_INVALID;
        double period=visit_line(s);
        unsigned rows=s->ntsc?240:288;
        int opening=0;
        bool partial_v=!s->anchored && !p->profile_only &&
            visit_broad_train((const int8_t *)p->bytes,(unsigned)length,s,&opening);
        if(partial_v) {
            double field=(s->ntsc?262.5:312.5)*period;
            int offset=(int)s->offset+opening;
            uint64_t oldest=h->consumed-h->retained;
            int minimum=oldest>origin?(int)(oldest-origin):0;
            if(offset<minimum) offset+=(int)lround(ceil((minimum-offset)/field)*field);
            if(offset>=minimum && origin+(unsigned)offset+length<=through &&
               picture_copy(p,h,origin+(unsigned)offset,length)==PREVIEW_READY) {
                s->offset=(unsigned)offset; start=origin+s->offset; s->anchored=true;
            } else {
                /* The terminal receipt ended early. Align the longest
                 * visible part of this real slice; its VBI stays in it. */
                int shift=(int)lround(remainder(opening,field)/period);
                p->rotation=(unsigned)(shift+(int)rows)%rows;
            }
        }
        double edge=picture_edge(s,s->offset);
        float current[PROFILE_ROWS];
        if(p->track && !p->profile_only) {
            struct target_tracking *t=p->track;
            int16_t lines[288];
            if(!partial_v || s->anchored) line_profile(p,edge,period,rows,current,p->fine_v?lines:NULL);
            if(!s->anchored && !partial_v && t->learned && t->ntsc==s->ntsc) {
                p->rotation=t->last_rotation;
                int shift=profile_shift(t->profile,current,t->last_rotation*PROFILE_ROWS/rows);
                if(shift>=0) {
                    p->rotation=fine_rotation(p,lines,rows,(unsigned)shift*rows/PROFILE_ROWS);
                    p->matched=true;
                }
            }
            if(s->anchored || ((!t->learned || t->ntsc!=s->ntsc) && !partial_v)) {
                memcpy(t->profile,current,sizeof current);
                if(p->fine_v) memcpy(t->lines,lines,rows*sizeof(*lines));
                t->learned=true; t->ntsc=s->ntsc;
            }
            t->epoch=o->epoch; t->misses=0;
            if(t->learned && t->ntsc==s->ntsc) {
                t->phase=remainder(s->phase,period); t->tip=s->tip; t->blank=s->blank;
            }
        }
        if(p->track && p->track->learned && p->track->ntsc==s->ntsc)
            p->track->last_rotation=(uint16_t)p->rotation;
        snprintf(geometry,sizeof geometry,",\"arm_raster\":{\"offset\":0,\"bytes\":%zu,"
            "\"edge\":%.3f,\"period\":%.5f,\"tip\":%.2f,\"blank\":%.2f,\"depth\":%u,"
            "\"v\":%d,\"partial_v\":%s,\"method\":\"visit_shape\",\"std\":\"%s\",\"rotation\":%u,\"matched\":%s}",
            length,edge,period,s->tip,s->blank,s->depth,s->anchored,partial_v?"true":"false",s->ntsc?"ntsc":"pal",
            p->rotation,p->matched?"true":"false");
    } else {
        if(native) {
            length=(uint32_t)(o->end-o->first);
            start=through-length;
        } else {
            if(o->outcome!=2 || !picture_matches(p,o) || h->consumed<=p->first) return PREVIEW_READY;
            /* Legacy FSB1 gives only a live opening on NO_SYNC. Never read
             * past the last same-visit observed DMA boundary. */
            start=p->first;
            length=p->sync.inspected>PAL_FIELD_BYTES?PAL_FIELD_BYTES:p->sync.inspected;
            if(length<(size_t)FIELD_SAMPLES(300000)) return PREVIEW_READY;
        }
        enum preview_result copy=picture_copy(p,h,start,length);
        if(copy!=PREVIEW_READY) return copy;
        struct pal_raster r;
        if(pal_raster_fit(h,start,length,recent?a->edge:0,&r)) {
            snprintf(geometry,sizeof geometry,",\"arm_raster\":{\"bytes\":%zu,\"edge\":%.3f,"
                "\"period\":%.5f,\"tip\":%.2f,\"blank\":%.2f,\"h\":%d,\"v\":%d}",
                length,r.edge,r.period,r.tip,r.blank,r.lines,r.vertical);
            if(native && r.vertical)
                *a=(struct raster_anchor){o->epoch,t.generation,t.hz,wat->revision,o->version,o->position,r.edge};
            if(native && o->visit_offsets && r.edge>0 && r.edge+287*r.period+FIELD_SAMPLES(936)<length) {
                picture_begin(p,o,origin);
                picture_target(p,wat);
                if(p->track) {
                    if(r.vertical || !p->track->learned || p->track->ntsc) {
                        line_profile(p,r.edge,r.period,288,p->track->profile,p->fine_v?p->track->lines:NULL);
                        p->track->last_rotation=0;
                    }
                    p->track->learned=true; p->track->ntsc=false;
                    p->track->tip=r.tip; p->track->blank=r.blank;
                    p->track->phase=remainder((double)(start-origin)+r.edge,r.period);
                }
            }
        } else if(!native) return PREVIEW_READY;
    }
    char meta[FIELD_META];
    const char *qualified=native?"true":"false";
    char visit_bounds[100]="";
    if(o->visit_offsets)
        snprintf(visit_bounds,sizeof visit_bounds,",\"visit_stream\":\"RFV1\",\"visit_first_byte\":%u,"
                 "\"visit_end_byte\":%u",stream_origin(o),o->limit);
    int n=snprintf(meta,sizeof meta,"{\"kind\":\"field\",\"epoch\":%llu,\"map_version\":%u,"
        "\"target_position\":%u,\"target_hz\":%llu,\"watch_revision\":%llu,\"watch_generation\":%llu,"
        "\"source_first\":%u,\"source_end\":%u,\"pl_outcome\":%u,\"code\":%d,\"g\":0,\"fs\":%d,"
        "\"delivery\":\"selected\",\"started\":1,\"error\":0,\"first\":0,\"end\":%zu,"
        "\"fm_triggered\":true,\"active_rows\":%u,\"field_first_byte\":0,\"finite_field\":%s,"
        "\"qualified_field\":%s,\"estimated_field\":%s,\"epoch_proven\":%s,\"focus_expired\":%s,"
        "\"arm_released\":%s,\"task_revision\":%u,\"weak_sync_marks\":%s%s%s}",
        (unsigned long long)o->epoch,o->version,o->position,(unsigned long long)t.hz,
        (unsigned long long)wat->revision,(unsigned long long)t.generation,(uint32_t)start,
        (uint32_t)(start+length),o->outcome,FIELD_CODE,FIELD_FS,native?length:0,
        ((native && length>=(size_t)FIELD_SAMPLES(254000) && length<=(size_t)FIELD_SAMPLES(258000)) || (!native && o->visit_offsets && p->selected_ntsc))?240u:288u,
        qualified,qualified,native?"false":"true",qualified,
        o->focus_expired?"true":"false",!native && o->visit_offsets && p->sync.release_requested?"true":"false",
        o->task_revision,soft_marks?"true":"false",visit_bounds,geometry);
    if(n<0 || (size_t)n>=sizeof meta) return PREVIEW_INVALID;
    if(field_queue(q,meta,p->bytes,length,monotonic())) return PREVIEW_LOST;
    *published=length;
    return PREVIEW_READY;
}
#endif
