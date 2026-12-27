/* OBN5 RFV1. Stopped direct RX or passive tap of a guarded sweep. Only the stopped RX may be tuned, under both radio locks. */
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <time.h>
#include <signal.h>
#include <errno.h>
#include <inttypes.h>
#include <string.h>
#define PHY "/sys/bus/iio/devices/iio:device0/"
#define SYS "/sys/devices/soc0/maia-sdr-recording/"
#define CHECK(ok,msg) do { if(!(ok)){fprintf(stderr,"%s\n",msg);return 1;} }while(0)
static uint64_t num(const char *p){
    FILE *f=fopen(p,"r"); char b[80],*end;
    if(!f || !fgets(b,sizeof b,f)) { perror(p); exit(2); }
    fclose(f);
    uint64_t v=strtoull(b,&end,0);
    if(end==b || (*end && *end!='\n')) exit(2);
    return v;
}
#define RX_LO PHY "out_altvoltage0_RX_LO_frequency"
static uint64_t restore_hz;
static int tune_rx(uint64_t hz){
    FILE *f=fopen(RX_LO,"w");
    if(!f) return 0;
    int ok=fprintf(f,"%" PRIu64 "\n",hz)>0;
    return fclose(f)==0 && ok;
}
static void restore_rx(void){
    if(restore_hz && !tune_rx(restore_hz)) perror("restore RX");
}
static uint64_t tick(void){
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC,&t);
    return (uint64_t)t.tv_sec*1000000000+t.tv_nsec;
}
static int lease(const char *path){
    int f=open(path,O_CREAT|O_RDWR|O_CLOEXEC,0600);
    if(f<0) {perror(path);exit(3);}
    uint64_t deadline=tick()+1000000000;
    while(flock(f,LOCK_EX|LOCK_NB)) {
        if(errno!=EWOULDBLOCK || tick()>=deadline) {perror(path);exit(3);}
        usleep(10000);
    }
    return f;
}
static uint64_t epoch(volatile uint32_t *r){
    uint32_t hi,lo;
    do { hi=r[0x184/4];lo=r[0x180/4]; }while(hi!=r[0x184/4]);
    return ((uint64_t)hi<<32)|lo;
}
int main(int argc,char **argv){
    int mix=argc==6 && strcmp(argv[3],"mix")==0;
    uint64_t pll=mix?strtoull(argv[5],NULL,10):0;
    int tuned=mix || (argc==5 && strcmp(argv[3],"rx")==0);
    CHECK(argc==3||argc==4||tuned,"usage: iq-burst ms bits [active RF map version | rx Hz | mix Hz PLL]");
    int ms=atoi(argv[1]),bits=atoi(argv[2]);
    uint32_t version=argc==4?strtoul(argv[3],NULL,10):0;
    /* Only the four-argument sweep form carries a map version. */
    CHECK(argc!=4||version,"invalid version");
    CHECK((bits==8||bits==12||bits==16)&&ms>=0&&ms<=(bits==8?1000:bits==12?700:500),"duration/bits");
    lease("/run/obs-recording.lock");
    int radio=-1,obs=-1;
    uint32_t sweep_control=0;
    if(version) {
        uint32_t s[128]={0};
        int guard=open("/dev/obs_fl_guard",O_RDONLY);
        CHECK(guard>=0 && ioctl(guard,0x4605,s)==0 && s[0]==2 && s[1]==2 && !s[2] &&
              s[127]==0x314b5354 && s[18]==version,"expected active TSK1 scan");
        close(guard);
        /* GET_STATUS word 9 is FLD_CONTROL. Match obs_take's three running
         * modes exactly. In particular 0x0f means RF grant revoked. */
        sweep_control=s[9];
        CHECK(sweep_control==3 || sweep_control==7 || sweep_control==31,
              "expected running FLD control");
    }else{
        /* During a mixer point the ARM parent owns this lock and TX lease. */
        if(!mix) radio=lease("/run/goofy/radio.lock");
        obs=lease("/run/maia-observation.lock");
    }
    uint32_t base=num(SYS "recording_base_address"),size=num(SYS "recording_size");
    CHECK(base==0x06000000 && size==0x08000000,"unexpected recording reservation");
    if(mix) {
        uint64_t actual=num(PHY "out_altvoltage1_TX_LO_frequency");
        CHECK(pll>=70000000 && pll<=6000000000ULL && actual+10>=pll && actual<=pll+10,"unexpected mixer PLL");
    }
    if(!version) CHECK(num(PHY "out_altvoltage1_TX_LO_powerdown")== (mix?0u:1u) && num(PHY "in_voltage_sampling_frequency")==61440000 &&
          num("/sys/bus/iio/devices/iio:device1/buffer/enable")==0,"expected stopped, TX off, 61.44 MS/s");
    uint64_t lo=version?0:num(PHY "out_altvoltage0_RX_LO_frequency");
    uint64_t bw=version?0:num(PHY "in_voltage_rf_bandwidth");
    int fd=open("/dev/mem",O_RDWR|O_SYNC);
    volatile uint32_t *r=mmap(NULL,4096,PROT_READ|PROT_WRITE,MAP_SHARED,fd,0x7c460000);
    CHECK(r!=MAP_FAILED,"map CSR");
    #define R(x) r[(x)/4]
    if(!ms) fprintf(stderr,"OBN=%08x rev=%u state=%x video=%x spectrum=%x recorder=%x mode=%x LO=%"PRIu64" bw=%"PRIu64"\n",
        R(0x50),R(0xe4),R(0x1e0),R(0x284),R(0x20),R(0x10),R(0x34c),lo,bw);
    CHECK(R(0x50)==0x354e424f && (R(0xe4)==1 || R(0xe4)==2) && (version?(R(0x1e0)==sweep_control && R(0x22c)==version && R(0x284)==0 &&
          num("/sys/bus/iio/devices/iio:device1/buffer/enable")==0):(R(0x1e0)==0 && R(0x284)==0)) && !(R(0x20)&1) && !(R(0x34c)&1),"expected raw12 OBN5 idle");
    if(!ms)return 0;
    int rec=open("/dev/maia-sdr-recording",O_RDONLY);
    CHECK(rec>=0,"recording device");
    signal(SIGHUP,SIG_IGN);
    uint32_t old=R(0x10)&12,mode=bits==8?8:bits==12?4:0;
    (void)R(0xc);
    if(tuned){
        uint64_t hz=strtoull(argv[4],NULL,10);
        CHECK(hz>=70000000 && hz<=6000000000ULL && lo && atexit(restore_rx)==0,"RX bounds");
        restore_hz=lo;
        CHECK(tune_rx(hz),"RX tune");
        lo=num(RX_LO);
        CHECK(lo+10>=hz && lo<=hz+10,"RX tune readback");
        usleep(2000);
    }
    R(0x10)=mode; __sync_synchronize();
    uint64_t start=tick(),e0=epoch(r);
    R(0x10)=mode|1; __sync_synchronize();
    uint64_t e1=epoch(r);
    struct timespec delay={ms/1000,(ms%1000)*1000000L};
    while(nanosleep(&delay,&delay) && errno==EINTR){}
    uint64_t e2=epoch(r);
    R(0x10)=mode|2; __sync_synchronize();
    uint64_t e3=epoch(r);
    unsigned irq=0;
    while(tick()-start<2000000000ULL){
        irq=R(0xc); if(irq&2) break; usleep(100);
    }
    uint32_t end=R(0x14),status=R(0x10);
    uint64_t finish=tick();
    R(0x10)=old; __sync_synchronize();
    CHECK(irq&2,"FINISHED timeout");
    CHECK(end>base && end<base+size && !(status&16) && !(end&3) &&
          (version?(R(0x22c)==version && R(0x1e0)==sweep_control && e2>=e1):lo==num(PHY "out_altvoltage0_RX_LO_frequency")),"invalid capture, overrun or retune");
    size_t n=end-base;
    n-=n%(bits/4); /* Pack12 may finish midway through an IQ pair. */
    CHECK(n>=(size_t)ms*61440*(bits/4)*95/100,"short capture");
    if(tuned){
        CHECK(tune_rx(restore_hz),"restore RX");
        uint64_t restored=num(RX_LO);
        CHECK(restored+10>=restore_hz && restored<=restore_hz+10,"restore RX readback");
        restore_hz=0;
    }
    if(mix) {
        uint64_t actual=num(PHY "out_altvoltage1_TX_LO_frequency");
        CHECK(actual+10>=pll && actual<=pll+10 && !num(PHY "out_altvoltage1_TX_LO_powerdown"),"lost mixer PLL");
    }
    if(!version){close(obs);if(radio>=0)close(radio);}
    void *data=mmap(NULL,(n+4095)&~4095u,PROT_READ,MAP_SHARED,rec,0);
    CHECK(data!=MAP_FAILED,"recording mmap");
    dprintf(1,"{\"bytes\":%zu,\"bits\":%d,\"fs\":61440000,\"center\":%"PRIu64",\"bandwidth\":%"PRIu64",\"start_command_ns\":%"PRIu64",\"finished_ns\":%"PRIu64",\"status\":%u,\"map_version\":%u,\"epochs\":[%llu,%llu,%llu,%llu]}\n",
            n,bits,lo,bw,start,finish,status,version,(unsigned long long)e0,(unsigned long long)e1,(unsigned long long)e2,(unsigned long long)e3);
    size_t pos=0;
    while(pos<n){
        ssize_t sent=write(1,(char*)data+pos,n-pos);
        if(sent<0 && errno==EINTR)continue;
        CHECK(sent>0,"send IQ");
        pos+=(size_t)sent;
    }
    return 0;
}
