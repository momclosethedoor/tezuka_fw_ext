/* Publish an immutable WAT1 snapshot before making its matching DMA rows visible. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>
#include "obs-task-map.h"

static unsigned number(const char *arg)
{
    char *end;
    errno=0;
    unsigned long v=strtoul(arg,&end,10);
    if(errno || end==arg || *end || v>INT_MAX) {
        fprintf(stderr,"bad argument %s\n",arg);
        exit(2);
    }
    return (unsigned)v;
}

static size_t read_file(const char *path,uint8_t *dst,size_t cap)
{
    FILE *f=fopen(path,"rb");
    if(!f) {perror(path); exit(1);}
    size_t n=fread(dst,1,cap,f);
    int bad=ferror(f) || n==cap;
    if(fclose(f) || bad) {fprintf(stderr,"bad file %s\n",path); exit(1);}
    return n;
}

static int publish_snapshot(const char *dir,unsigned rev,const uint8_t *wat,size_t n)
{
    char final[PATH_MAX],tmp[PATH_MAX];
    if(snprintf(final,sizeof final,"%s/WAT1-task-%u.bin",dir,rev)>=(int)sizeof final ||
       snprintf(tmp,sizeof tmp,"%s/.task-XXXXXX",dir)>=(int)sizeof tmp) {
        errno=ENAMETOOLONG; return -1;
    }
    int fd=mkstemp(tmp);
    if(fd<0) return -1;
    size_t filled=0;
    int rc=-1;
    while(filled<n) {
        ssize_t step=write(fd,wat+filled,n-filled);
        if(step<0 && errno==EINTR) continue;
        if(step<=0) goto done;
        filled+=step;
    }
    if(fsync(fd)) goto done;
    rc=link(tmp,final);
done:;
    int err=errno;
    close(fd);
    unlink(tmp);
    if(rc && err==EEXIST) {
        uint8_t *old=malloc(n+1);
        if(!old) return -1;
        if(read_file(final,old,n+1)==n && !memcmp(old,wat,n)) rc=0;
        free(old);
    }
    errno=err;
    return rc;
}

int main(int argc,char **argv)
{
    if(argc!=6 && argc!=7) {
        fprintf(stderr,"usage: %s DIRECTORY WAT1 JOBS-LE32|- PREVIOUS NEW [guard_fd]\n",argv[0]);
        return 2;
    }
    uint32_t previous=number(argv[4]), revision=number(argv[5]);
    const size_t cap=WATCH_HEADER+WATCH_RECORD*WATCH_RESIDENT_MAX+1;
    const size_t alloc=sizeof(struct task_upload)+8*WATCH_RESIDENT_MAX;
    uint8_t *wat=malloc(cap);
    uint8_t *jobs=strcmp(argv[3],"-")?malloc(4*WATCH_RESIDENT_MAX+1):NULL;
    struct task_upload *upload=malloc(alloc);
    if(!wat || !upload || (!jobs && strcmp(argv[3],"-"))) {perror("malloc"); return 1;}
    size_t len=read_file(argv[2],wat,cap);
    size_t size=jobs?read_file(argv[3],jobs,4*WATCH_RESIDENT_MAX+1):0;
    if(task_pack(upload,alloc,previous,revision,wat,len,jobs,size)) {
        fprintf(stderr,"invalid WAT1/jobs or revisions (0 <= previous < new <= 2047)\n");
        return 2;
    }
    int fd=argc==7?(int)number(argv[6]):open("/dev/obs_fl_guard",O_RDWR|O_CLOEXEC);
    if(fd<0) {perror("guard"); return 1;}
    if(publish_snapshot(argv[1],revision,wat,len)) {perror("WAT1 snapshot"); return 1;}
    if(ioctl(fd,TASK_IOCTL,upload)) {
        int busy=errno==EAGAIN;
        perror("OBS_TASK_PUBLISH");
        return busy?75:1;
    }
    printf("TSK1 revision=%u positions=%u\n",revision,upload->count);
    return 0;
}
