//! CAP2 owns a separate coherent arena. The only work on the VIEW reader
//! is publishing the next TSK1 descriptor with the existing FIELD words.
use super::*;
use std::sync::mpsc::{sync_channel,SyncSender};

const COUNT:u32=40960;
const GUARD:u32=4096;
const LENGTH:u32=COUNT*4+GUARD*2;

pub(super) struct Mark {
    pub generation:u64,
    pub version:u64,
    pub position:usize,
    pub job:u32,
    pub done:SyncSender<Option<(u32,u32)>>,
}

#[repr(C)]
#[derive(Default)]
struct Info {
    base:u64, full:u64, view:u64, length:u32, offset:u32, capacity:u32, last:u32
}

fn io<T>(fd:&File, op:u32, data:&mut T)->std::io::Result<()> {
    // All ioctl buffers match tools/obs-dma/obs_cap2.h, using fixed-width words.
    if unsafe {libc::ioctl(fd.as_raw_fd(), op as libc::c_ulong, data as *mut T)}==0 {
        Ok(())
    } else {Err(std::io::Error::last_os_error())}
}

fn run(shared:&Shared, req:&Value)->Result<Vec<u8>> {
    let generation=int(req,"generation",1,u64::MAX)?;
    let version=int(req,"map_version",1,u32::MAX as u64)?;
    let pos=int(req,"position",0,65535)? as usize;
    let fd=OpenOptions::new().read(true).write(true).open("/dev/obs_cap2")?;
    let mut info=Info::default();
    io(&fd,0x4f10,&mut info)?;
    ensure!(info.length==LENGTH && info.offset==GUARD && info.capacity==4*COUNT,"CAP2 arena mismatch");
    let job=info.last.checked_add(1).context("exhausted CAP2 job IDs")?;
    let (done,receive)=sync_channel(1);
    let (center,side)={
        let q=shared.inbox.lock().unwrap();
        let a=&q.actual;
        ensure!(q.pending.is_none() && q.next.is_none() && q.next_map_request.is_none()
            && a["boot"]==req["boot"] && a["generation"]==generation && a["map_version"]==version
            && a["running"]==true && a["hot_field"]==true && a["mode"]=="scan"
            && a["scan"]["iq_only"]!=true && a["field_watch"]["task_revision"].as_u64().is_some_and(|r|r<1792)
            && !shared.switch.load(Ordering::Acquire) && !shared.field_pending.load(Ordering::Acquire)
            && !crate::system_reader::IQ_STREAM.load(Ordering::Acquire),"stale or busy scan");
        let visit=&a["spectrum"]["positions"][pos];
        let center=int(visit,"rf_center_hz",1,18_000_000_000)?;
        let side=visit["side_sign"].as_i64().unwrap_or(0);
        ensure!(matches!(side,1|-1) && visit["rx_available"]==true && visit["transition_only"]!=true
            && !a["field_watch"]["assignments"].as_array().is_some_and(|rows|
                rows.iter().any(|r|r["position"]==pos as u64)), "position is reserved");
        let mut slot=shared.probe.lock().unwrap();
        ensure!(slot.is_none(),"probe busy");
        // An exclusive open and strictly advancing job IDs make stale tags inert.
        // On any early return the driver's close path cancels and drains this job.
        io(&fd,0x4f11,&mut [job,COUNT,187500,GUARD,COUNT/32,job])?;
        *slot=Some(Mark{generation,version,position:pos,job,done});
        shared.field_pending.store(true,Ordering::Release);
        (center,side)
    };
    let ack=receive.recv_timeout(Duration::from_millis(750));
    if ack.is_err(){
        let q=shared.inbox.lock().unwrap();
        let mut slot=shared.probe.lock().unwrap();
        if slot.as_ref().is_some_and(|v|v.job==job) {
            *slot=None;
            shared.field_pending.store(q.next_map_request.is_some(),Ordering::Release);
        }
    }
    let (rev,div)=ack?.context("TSK1 probe rejected")?;
    let mut receipt=[0u32;9];
    let start=Instant::now();
    loop {
        match io(&fd,0x4f14,&mut receipt) {
            Ok(())=>break,
            Err(e) if e.raw_os_error()==Some(libc::EAGAIN) => {},
            Err(e)=>return Err(e.into())
        }
        ensure!(start.elapsed()<Duration::from_secs(2) && !shared.switch.load(Ordering::Acquire)
            && shared.inbox.lock().unwrap().actual["generation"]==generation,"CAP2 visit missed");
        std::thread::sleep(Duration::from_millis(1));
    }
    ensure!(receipt[0]&0x3ff==5 && receipt[1]==job && receipt[2]==COUNT && receipt[4]==receipt[5],
        "CAP2 invalid terminal receipt");
    let epoch=u64::from(receipt[7])|(u64::from(receipt[8])<<32);
    ensure!(epoch!=0,"missing CAP2 epoch");
    let header=json!({"job":job,"epoch":epoch.to_string(),"task_revision":rev,"position":pos,
        "generation":generation,"map_version":version,"center":center,"side":side,
        "fs":FS/u64::from(div),"format":"ci16_le","samples":COUNT});
    let mut data=header.to_string().into_bytes();
    data.push(b'\n');
    let ptr=unsafe {libc::mmap(std::ptr::null_mut(),LENGTH as usize,libc::PROT_READ,libc::MAP_SHARED,fd.as_raw_fd(),0)};
    ensure!(ptr!=libc::MAP_FAILED,"CAP2 mmap failed");
    unsafe {
        data.extend_from_slice(std::slice::from_raw_parts(ptr.cast::<u8>().add(GUARD as usize),COUNT as usize*4));
        ensure!(libc::munmap(ptr,LENGTH as usize)==0,"CAP2 unmap failed");
    }
    io(&fd,0x4f15,&mut 0u32)?;
    Ok(data)
}

pub(super) async fn capture(shared:Arc<Shared>,req:Value)->Result<axum::body::Body,StatusCode>{
    tokio::task::spawn_blocking(move||run(&shared,&req)).await
        .map_err(|_|StatusCode::INTERNAL_SERVER_ERROR)?
        .map(axum::body::Body::from).map_err(|e|{
            eprintln!("CAP2: {e}");
            StatusCode::CONFLICT
        })
}
