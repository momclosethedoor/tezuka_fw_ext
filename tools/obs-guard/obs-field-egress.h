#ifndef OBS_FIELD_EGRESS_H
#define OBS_FIELD_EGRESS_H

#include <arpa/inet.h>
#include <fcntl.h>
#include <linux/sockios.h>
#include <sys/socket.h>
#include <sys/time.h>

enum { FIELD_QUEUE = 4, FIELD_META = 1024, FIELD_SEND_SLICE = 64*1024, FIELD_SEND_DEADLINE_S = 1 };

struct field_packet {
    uint8_t *bytes;
    size_t length, used;
    double ready, first_send, last_progress;
};

struct field_egress {
    struct field_packet packets[FIELD_QUEUE];
    unsigned head, count, peak;
    size_t bytes, peak_bytes;
    int fd, socket_peak, dial;
    struct sockaddr_in peer;
    double next_check, dial_end;
    uint64_t sent, rejected, abandoned, partial, accepted_bytes, sent_bytes, blocked;
    double max_send_s, max_queue_s, max_ready_s;
};

static int field_connect(struct field_egress *q, const char *host, const char *port, size_t max_payload)
{
    char *end;
    unsigned long number = strtoul(port, &end, 10);
    struct sockaddr_in addr = {.sin_family=AF_INET, .sin_port=htons(number)};
    struct timeval timeout = {.tv_sec=FIELD_SEND_DEADLINE_S};
    if (*end || !number || number > 65535 || inet_pton(AF_INET, host, &addr.sin_addr) != 1)
        return -1;
    for (unsigned i=0; i<FIELD_QUEUE; ++i) {
        q->packets[i].bytes=malloc(12+FIELD_META+max_payload);
        if (!q->packets[i].bytes) return -1;
    }
    q->peer=addr;
    q->fd=socket(AF_INET,SOCK_STREAM|SOCK_CLOEXEC,0);
    if (q->fd<0 || setsockopt(q->fd,SOL_SOCKET,SO_SNDTIMEO,&timeout,sizeof timeout) ||
        connect(q->fd,(struct sockaddr *)&addr,sizeof addr) || fcntl(q->fd,F_SETFL,O_NONBLOCK))
        return -1;
    return 0;
}

static int field_queue(struct field_egress *q, const char *meta,
    const uint8_t *payload, size_t length, double ready)
{
    size_t meta_len=strlen(meta);
    if (q->fd<0 || q->count==FIELD_QUEUE || meta_len>=FIELD_META || !length || length>FIELD_MAX) {
        ++q->rejected;
        return -1;
    }
    struct field_packet *p=&q->packets[(q->head+q->count)%FIELD_QUEUE];
    uint32_t header[3]={0x31503852, (uint32_t)meta_len, (uint32_t)length};
    memcpy(p->bytes,header,sizeof header);
    memcpy(p->bytes+sizeof header,meta,meta_len);
    if (length) memcpy(p->bytes+sizeof header+meta_len,payload,length);
    p->length=sizeof header+meta_len+length;
    p->used=0;
    p->ready=ready;
    p->first_send=0;
    p->last_progress=0;
    ++q->count;
    q->bytes+=p->length;
    if (q->count>q->peak) q->peak=q->count;
    if (q->bytes>q->peak_bytes) q->peak_bytes=q->bytes;
    return 0;
}

static void field_abandon(struct field_egress *q)
{
    if (q->fd>=0) close(q->fd);
    q->fd=-1;
    if (q->count && q->packets[q->head].used) ++q->partial;
    q->abandoned+=q->count;
    q->count=0;
    q->bytes=0;
}

/* A host restart must not strand the FIELD producer for the rest
 * of the RF session. Reconnect without waiting in the DMA reader.
 * Never replay a partial packet or a frame belonging to an old target. */
static void field_reconnect(struct field_egress *q)
{
    double now=monotonic();
    if(now<q->next_check) return;
    if(q->fd>=0) {
        q->next_check=now+0.1;
        struct pollfd p={.fd=q->fd,.events=POLLRDHUP};
        if(poll(&p,1,0)>0 && (p.revents&(POLLRDHUP|POLLERR|POLLHUP|POLLNVAL)))
            field_abandon(q);
        else return;
    }
    if(q->dial<0) {
        q->next_check=now+0.25;
        int fd=socket(AF_INET,SOCK_STREAM|SOCK_NONBLOCK|SOCK_CLOEXEC,0);
        if(fd<0) return;
        if(!connect(fd,(struct sockaddr *)&q->peer,sizeof q->peer)) {
            q->fd=fd;
            return;
        }
        if(errno!=EINPROGRESS) {close(fd);return;}
        q->dial=fd;
        q->dial_end=now+FIELD_SEND_DEADLINE_S;
    }
    struct pollfd p={.fd=q->dial,.events=POLLOUT};
    int ready=poll(&p,1,0);
    if(ready<=0 && now<q->dial_end) {
        q->next_check=now+0.01;
        return;
    }
    int error=0;
    socklen_t len=sizeof error;
    if(ready>0 && (p.revents&POLLOUT) && !(p.revents&(POLLERR|POLLHUP|POLLNVAL))
       && !getsockopt(q->dial,SOL_SOCKET,SO_ERROR,&error,&len) && !error) {
        q->fd=q->dial;
    } else close(q->dial);
    q->dial=-1;
    q->next_check=now+0.25;
}

static void field_pump(struct field_egress *q)
{
    if (!q->count) return;
    struct field_packet *p=&q->packets[q->head];
    double now=monotonic();
    if (p->last_progress && now-p->last_progress>FIELD_SEND_DEADLINE_S) { field_abandon(q);return; }
    if (!p->last_progress) p->last_progress=now;
    if (!p->first_send) p->first_send=now;
    size_t left=p->length-p->used;
    ssize_t n=send(q->fd,p->bytes+p->used,left>FIELD_SEND_SLICE ? FIELD_SEND_SLICE : left,MSG_NOSIGNAL);
    if (n<0 && (errno==EAGAIN || errno==EWOULDBLOCK || errno==EINTR ||
                errno==ENOBUFS || errno==ENOMEM)) { ++q->blocked;return; }
    if (n<=0) { field_abandon(q);return; }
    q->accepted_bytes+=(size_t)n;
    p->last_progress=now;
    p->used+=(size_t)n;
    q->bytes-=(size_t)n;
    int queued;
    if (!ioctl(q->fd,SIOCOUTQ,&queued) && queued>q->socket_peak) q->socket_peak=queued;
    if (p->used!=p->length) return;
    double complete=monotonic();
    double wait=p->first_send-p->ready, sending=complete-p->first_send, total=complete-p->ready;
    if (wait>q->max_queue_s) q->max_queue_s=wait;
    if (sending>q->max_send_s) q->max_send_s=sending;
    if (total>q->max_ready_s) q->max_ready_s=total;
    ++q->sent;
    q->sent_bytes+=p->length;
    q->head=(q->head+1)%FIELD_QUEUE;
    --q->count;
}

#endif
