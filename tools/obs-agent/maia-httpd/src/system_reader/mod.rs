//! Explicit, bounded r3 board exerciser. No PL load, RF retune, flash or network.
mod continuous;
mod view;
mod discard;
mod view_batch;
mod view_pace;
mod view_send;
use view_send::send_view_packets;
mod sweep_delivery;
mod progress;
mod obn3;
mod roi;
mod roi_stream;
mod timing;
pub(crate) use roi_stream::Map as RoiMap;
pub(crate) const LEGACY_ROI_WIDTH_HZ:i64=56_000_000;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoiSource {
 Full,
 View,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoiRequest {
 pub range:[i64;2],
 pub view_bins:u16,
 pub generation:u64,
 pub legacy_full_record:bool,
 pub source:Option<RoiSource>,
}
impl RoiRequest {
 pub(crate) fn resolve_source(self, fft_bins:u16, view_bins:u16)->Option<RoiSource>{
  match self.source {
   Some(RoiSource::Full) | None if self.view_bins==fft_bins => Some(RoiSource::Full),
   Some(RoiSource::View) | None if self.view_bins==view_bins => Some(RoiSource::View),
   _ => None,
  }
 }
}
pub(crate) use progress::{Execution, LOST as PROGRESS_LOST};
pub(crate) use sweep_delivery::SweepSpec;
use view_batch::UdpBatch;
pub(crate) use continuous::Header;
use continuous::Snapshot;
use view::PairIo;
use std::{fs::{File,OpenOptions},io::Write,os::fd::AsRawFd,path::PathBuf,sync::atomic::{AtomicBool,Ordering,compiler_fence},time::{Duration,Instant}};
use serde::Deserialize;
use serde_json::{json,Value};
static STOP:AtomicBool=AtomicBool::new(false);
extern "C" fn signal(_:libc::c_int){STOP.store(true,Ordering::Relaxed);}
type R<T>=Result<T,String>;
impl SweepSpec {
 pub(crate) fn from_descriptor(desc:&Value,mode:&str)->R<Option<Self>>{
  if desc["sweep_wire_version"]!=1{return Ok(None);}
  let rows=desc["positions"].as_array().ok_or("sweep map positions")?;
  let positions=rows.iter().map(|row|{
   if row["transition_only"]==true{return Ok(None);}
   match row["sweep_phase"].as_str(){Some("A")=>Ok(Some(0)),Some("B")=>Ok(Some(1)),_=>Err("missing sweep phase")}
  }).collect::<Result<Vec<_>,_>>()?;
  Self::from_layout(positions,mode).map(Some)
 }
}
#[derive(Deserialize,Debug)]#[serde(deny_unknown_fields)]struct Config{
 boot_id:String,output:PathBuf,command:String,#[serde(default="kdefault")]k:u32,
 #[serde(default)]mode:u32,#[serde(default)]peak:bool,#[serde(default)]scan:bool,
 #[serde(default)]stream_config:Option<u32>,
 #[serde(default)]hold_k:Option<u32>,
 #[serde(default)]detector_view:bool,
 #[serde(default)]view_egress:Option<[u32;4]>,
 #[serde(default)]bench_obn3_layout:bool,
 #[serde(default)]bench_obn3_view_only:bool,
 #[serde(default="settledefault")]settling:u32,#[serde(default="secondsdefault")]seconds:f64,
 #[serde(default="warmdefault")]warmup:f64,#[serde(default)]shift544:bool,
 #[serde(default)]previous_mode:u32,#[serde(default)]discard_cold:bool,#[serde(default)]check:bool,
 #[serde(default)]save_ordinal:Option<u64>,
 #[serde(default)]save_ring:bool,
 #[serde(default="tracedefault")]trace_limit:usize,
 #[serde(default)]reuse_owned_cache:bool,
 #[serde(default)]owned_pipeline:bool,
 #[serde(default)]read_without_sum:bool,
 #[serde(default)]send_after_release:bool,
 #[serde(default)]diagnostic_sync:Option<String>,
 #[serde(default)]batch_sync:bool,#[serde(default)]direct:bool,#[serde(default)]release_only:bool,
 #[serde(default="batchdefault")]batch_limit:usize,
 #[serde(default)]tx_active:bool,#[serde(default)]managed_tx:bool,#[serde(default)]aligned:bool,#[serde(default)]hot:bool,#[serde(default)]udp:Option<String>,#[serde(default)]neon:bool,
}
fn batchdefault()->usize{32}
fn tracedefault()->usize{400000}
fn kdefault()->u32{2}fn settledefault()->u32{6250}fn secondsdefault()->f64{30.}fn warmdefault()->f64{5.}
#[derive(Default,Debug)]#[repr(C)]struct Info{full:u64,view:u64,full_len:u32,view_len:u32,cached:u32,cache_line:u32,abi:u32,reserved:u32}
#[repr(C)]struct Sync{region:u32,offset:u32,len:u32,for_cpu:u32}
struct Map{ptr:*mut u8,len:usize}
impl Map{fn new(fd:&File,len:usize,off:i64,write:bool)->R<Self>{let p=unsafe{libc::mmap(std::ptr::null_mut(),len,libc::PROT_READ|if write{libc::PROT_WRITE}else{0},libc::MAP_SHARED,fd.as_raw_fd(),off as libc::off_t)};if p==libc::MAP_FAILED{return Err(std::io::Error::last_os_error().to_string())}Ok(Self{ptr:p.cast(),len})}}
impl Drop for Map{fn drop(&mut self){unsafe{libc::munmap(self.ptr.cast(),self.len);}}}
struct Hardware{stream_format:Option<obn3::Format>,bench_obn3_layout:bool,previous_full_len:usize,managed_view_only:bool,phase_on:bool,snapshot_ns:u128,release_ns:u128,snapshots:u64,empty_snapshots:u64,release_commands:u64,idle_wait_us:u64,sync_bytes:u64,fast_snapshot_on:bool,pressure_on:bool,pressure_due:Instant,pressure:Vec<[u64;4]>,pressure_omitted:u64,_lease:File,device:File,regs:Map,full:Map,overview:Map,info:Info,valid:u32,active:bool,shift:bool,logical_tail:Option<u64>,physical_high_water:u64,previous_view:usize,ranges:Vec<(u32,u32,u32)>,copied_bytes:u64,view_bytes:u64,max_release_gap_us:u64,last_release:Instant,sync_ns:u128,copy_ns:u128,batch_sync:bool,direct:bool,release_only:bool,batch_limit:usize,covered:Vec<(u32,u32,u32)>,sync_calls:u64,process_ns:u128,actual_copy_bytes:u64,reuse_owned_cache:bool,retained_synced:Option<u64>,sync_reused_bytes:u64}
impl Hardware{
 fn open(c:&Config,managed_view_only:bool)->R<Self>{
  if c.bench_obn3_layout && !cfg!(feature="scan-stream-bench") {
   return Err("bench_obn3_layout requires the scan-stream-bench feature".into());
  }
  let read=|p:&str|std::fs::read_to_string(p).map_err(|e|e.to_string());
  if read("/proc/sys/kernel/random/boot_id")?.trim()!=c.boot_id{return Err("boot lease mismatch".into())}
  if read("/tmp/pl-uart-obs-session/phase")?.trim()!="OBS_READY"{return Err("UART loader prerequisite".into())}
  for p in std::fs::read_dir("/proc").map_err(|e|e.to_string())?{let p=p.map_err(|e|e.to_string())?.path();if p.file_name().and_then(|n|n.to_str()).and_then(|n|n.parse::<u32>().ok()).is_none_or(|pid|pid==std::process::id()){continue;}if std::fs::read_to_string(p.join("comm")).is_ok_and(|s|s.trim()=="maia-httpd"){return Err("legacy Maia owner active".into())}}
  if c.hot{
   let guard=OpenOptions::new().read(true).write(true).open("/dev/obs_fl_guard").map_err(|e|e.to_string())?;let mut status=[0u32;128];
   if unsafe{libc::ioctl(guard.as_raw_fd(),0x4605,status.as_mut_ptr())}!=0||status[0]!=2||status[1]!=2||status[2]!=0||
      (if c.managed_tx { status[9]!=31 || status[117]!=0x31475458 } else {!matches!(status[9],3|7)}){return Err("guard must own calibrated SPI lease".into())}
  }else{
   if read("/sys/bus/iio/devices/iio:device0/out_altvoltage1_TX_LO_powerdown")?.trim()!=if c.tx_active{"0"}else{"1"}{return Err("TX readback differs from declared test mode".into())}
   if read("/sys/bus/iio/devices/iio:device0/in_voltage_sampling_frequency")?.trim()!="61440000"{return Err("Fs prerequisite".into())}
  }
  let lease=OpenOptions::new().read(true).write(true).create(true).truncate(false).open("/run/maia-observation.lock").map_err(|e|e.to_string())?;
  if unsafe{libc::flock(lease.as_raw_fd(),libc::LOCK_EX|libc::LOCK_NB)}!=0{return Err("spectral owner busy".into())}
  let device=OpenOptions::new().read(true).write(true).open("/dev/obs_dma").map_err(|e|e.to_string())?;
  let mut info=Info::default();if unsafe{libc::ioctl(device.as_raw_fd(),0x4f01,&mut info)}!=0{return Err("DMA INFO ioctl".into())}
  if info.abi!=1{return Err("DMA ABI".into())}
  let mem=OpenOptions::new().read(true).write(true).open("/dev/mem").map_err(|e|e.to_string())?;let regs=Map::new(&mem,4096,0x7c460000,true)?;
  let id=unsafe{std::ptr::read_volatile(regs.ptr.add(0x50).cast::<u32>())};
  let stride=if id==obn3::OBN5_ID {obn3::OBN5_VIEW_STRIDE} else {view::VIEW_BYTES};
  view::ranges_for_stride(info.full,info.full_len as usize,info.view,info.view_len as usize,stride)?;
  // Explicitly exclude both installed reserves, even though DMA API owns CMA.
  for(a,n)in[(info.full,info.full_len),(info.view,info.view_len)]{for(lo,hi)in[(0x06000000,0x0e000000),(0x16000000,0x16040000)]{if a<hi&&a+n as u64>lo{return Err("DMA overlaps stock reserve".into())}}}
  let full=Map::new(&device,info.full_len as usize,0,false)?;let overview=Map::new(&device,info.view_len as usize,0x1000000,false)?;
  let mut h=Self{stream_format:None,bench_obn3_layout:c.bench_obn3_layout,previous_full_len:continuous::BYTES,managed_view_only,phase_on:std::env::var("OBS_PHASE_TIMING").as_deref()==Ok("1"),snapshot_ns:0,release_ns:0,snapshots:0,empty_snapshots:0,release_commands:0,idle_wait_us:0,sync_bytes:0,fast_snapshot_on:std::env::var("OBS_FAST_SNAPSHOT").as_deref()!=Ok("0"),pressure_on:std::env::var("OBS_PRESSURE_TRACE").as_deref()==Ok("1"),pressure_due:Instant::now(),pressure:Vec::with_capacity(if std::env::var("OBS_PRESSURE_TRACE").as_deref()==Ok("1"){65536}else{0}),pressure_omitted:0,_lease:lease,device,regs,full,overview,info,valid:0,active:false,shift:c.shift544||c.bench_obn3_layout,logical_tail:None,physical_high_water:0,previous_view:[0,512,1024,2048][c.previous_mode as usize],ranges:Vec::with_capacity(4),copied_bytes:0,view_bytes:0,max_release_gap_us:0,last_release:Instant::now(),sync_ns:0,copy_ns:0,batch_sync:c.batch_sync,direct:c.direct,release_only:c.release_only,batch_limit:c.batch_limit,covered:Vec::with_capacity(4),sync_calls:0,process_ns:0,actual_copy_bytes:0,reuse_owned_cache:c.reuse_owned_cache,retained_synced:None,sync_reused_bytes:0};
  if (h.r(0x1c0),h.r(0x1c4),h.r(0x1c8))!=(1024,32768,stride as u32) {
   return Err("DMA ring geometry mismatch".into());
  }
  if id!=obn3::OBN5_ID && (c.mode>3 || c.hold_k.is_some()) {
   return Err("VIEW mode 4 and hold_k require OBN5".into());
  }
  match (h.r(0x50),h.r(0xe4)) {
   (obn3::OBN5_ID,revision @ (1 | 2)) if h.r(0xe0)&0x1ff==0x1ff => {
    if c.shift544 || c.discard_cold || c.diagnostic_sync.is_some() || c.bench_obn3_layout || c.bench_obn3_view_only {
     return Err("OBN5 requires its native compact DMA layout".into());
    }
    h.stream_format=Some(obn3::Format::obn5_config(h.r(0x34c),revision)?);
   }
   (obn3::ID,4) if h.r(0xe0)&0x60==0x60 => {
    if c.shift544 || c.discard_cold || c.diagnostic_sync.is_some() {
     return Err("OBN3 requires separate full and VIEW slots".into());
    }
    h.stream_format=Some(obn3::Format::from_config(h.r(0x34c))?);
    if c.bench_obn3_view_only &&
        !(cfg!(feature="scan-stream-bench") && managed_view_only && c.scan && c.mode!=0 && c.stream_config==Some(0)) {
     return Err("OBN3 view-only bench configuration requires managed raw12 native scan with VIEW".into());
    }
    h.managed_view_only=c.bench_obn3_view_only;
   }
   (continuous::ABI,3) if c.stream_config.is_none() && !c.bench_obn3_layout && !c.bench_obn3_view_only && !(managed_view_only && c.mode==0) => {}
   _ => return Err("spectrum ABI/revision/configuration mismatch".into()),
  }
  Ok(h)
 }
 fn r(&self,o:usize)->u32{unsafe{std::ptr::read_volatile(self.regs.ptr.add(o).cast())}}
 fn w(&self,o:usize,v:u32){unsafe{std::ptr::write_volatile(self.regs.ptr.add(o).cast(),v)};compiler_fence(Ordering::SeqCst);}
 fn r64(&self,o:usize)->u64{self.r(o)as u64|((self.r(o+4)as u64)<<32)}
 fn live64(&self,o:usize)->u64{loop{let hi=self.r(o+4);let lo=self.r(o);if hi==self.r(o+4){return(hi as u64)<<32|lo as u64}}}
 fn sync(&mut self,region:u32,offset:u32,len:u32,cpu:bool)->R<()>{let t=Instant::now();let s=Sync{region,offset,len,for_cpu:cpu as u32};if unsafe{libc::ioctl(self.device.as_raw_fd(),0x4f02,&s)}!=0{return Err(format!("DMA sync: {}",std::io::Error::last_os_error()))}compiler_fence(Ordering::SeqCst);self.sync_ns+=t.elapsed().as_nanos();self.sync_calls+=1;self.sync_bytes+=u64::from(len);Ok(())}
 fn copy(&mut self,region:u32,off:usize,out:&mut[u8])->R<()>{self.ensure_sync(region,off as u32,out.len()as u32)?;let p=if region==0{self.full.ptr}else{self.overview.ptr};let t=Instant::now();
  #[cfg(target_arch="arm")] unsafe{obs_neon_copy(out.as_mut_ptr(),p.add(off),out.len())};
  #[cfg(not(target_arch="arm"))] unsafe{std::ptr::copy_nonoverlapping(p.add(off),out.as_mut_ptr(),out.len())};
  self.copy_ns+=t.elapsed().as_nanos();self.actual_copy_bytes+=out.len() as u64;self.ranges.push((region,off as u32,out.len()as u32));Ok(())}
 fn ensure_sync(&mut self,region:u32,off:u32,len:u32)->R<()>{
  if !self.covered.iter().any(|&(r,o,n)|r==region && off>=o && off+len<=o+n){self.sync(region,off,len,true)?;}Ok(())
 }
 fn sync_circular(&mut self,region:u32,off:u32,len:u32,total:u32)->R<()>{
  let first=len.min(total-off);if first>0{self.sync(region,off,first,true)?;self.covered.push((region,off,first));}
  if len>first{self.sync(region,0,len-first,true)?;self.covered.push((region,0,len-first));}Ok(())
 }
 fn give_back(&mut self)->R<()>{
  // DMA_FROM_DEVICE, read-only VMA with VM_MAYWRITE cleared. CPU never changes
  // DMA memory: no sync_for_device is required (Linux6.12 dma-api-howto,
  // receive-buffer example). Complete all reads before cumulative MMIO release.
  self.ranges.clear();
  #[cfg(target_arch="arm")] unsafe{std::arch::asm!("dmb sy",options(nostack,preserves_flags));}
  #[cfg(not(target_arch="arm"))] std::sync::atomic::fence(Ordering::SeqCst);
  Ok(())
 }
  fn visit_stream<F:FnMut(Header,&[&[u8]],&[u8])->R<()>>(&mut self,format:obn3::Format,slot:usize,
     full:&mut[u8],keep:Option<&mut dyn FnMut(Header)->bool>,sink:&mut F)->R<usize>{
   let offset=slot*continuous::BYTES;
   let length=format.active_bytes();
   let shifted=self.shift;
   let previous=slot.wrapping_sub(1)&(view::SLOTS-1);
   let prev_view=self.previous_view;
   let prefix=OBN3_RAM_SHIFT_BYTES-prev_view;
   let head=if shifted {previous*continuous::BYTES+self.previous_full_len-prefix} else {offset};
   let mut start=0;
   let mut copy_full=!self.managed_view_only;
   let checked=if self.managed_view_only || keep.is_some() {
    start=format.prefix_bytes();
    self.copy(0,head,&mut full[..start])?;
    let h=format.header(&full[..start])?;
    if keep.is_some_and(|accept| !accept(h)) {
     if !matches!(format,obn3::Format::Obn5(..)) {
      self.previous_view=view::view_len(h);
      self.previous_full_len=length;
      sink(h,&[],&[])?;
      return Ok(0);
     }
     copy_full=false;
    }
    Some(h)
   }else{None};
   if copy_full {
    if shifted {
     self.copy(0,head+start,&mut full[start..prefix])?;
     if prev_view!=0{self.copy(1,previous*format.view_stride(),&mut full[prefix..prefix+prev_view])?;}
     self.copy(0,offset,&mut full[prefix+prev_view..length])?;
    }else{self.copy(0,offset+start,&mut full[start..length])?;}
    self.copied_bytes+=length as u64;
   }
   let header=if let Some(h)=checked {h}else{format.header(&full[..length])?};
   let n=view::view_len(header);
   let (region,view_offset,base)=if shifted {(0,offset+length-OBN3_RAM_SHIFT_BYTES,self.full.ptr)}
      else {(1,slot*format.view_stride(),self.overview.ptr)};
   if n!=0{self.ensure_sync(region,view_offset as u32,n as u32)?;}
   let payload=unsafe{std::slice::from_raw_parts(base.add(view_offset),n)};
   self.previous_view=n;
   self.previous_full_len=length;
   self.view_bytes+=n as u64;
   sink(header,&[],payload)?;
   Ok(if copy_full {length} else {0})
  }
 fn prepare(&mut self,c:&Config)->R<()>{let s=self.snapshot()?;if s.running||s.dma_busy||!s.drained||s.committed!=s.released||s.reserved!=s.committed||s.fault{return Err("START needs STOP/DRAINED/released/nonfatal".into())}
  if let Some(format)=self.stream_format {
   let is_obn5=matches!(format,obn3::Format::Obn5(..));
   let config=c.stream_config.unwrap_or(if is_obn5 {0} else {2});
   if is_obn5 {
    obn3::Format::obn5_config(config,self.r(0xe4))?;
    let hold=c.hold_k.unwrap_or(1023);
    if !(1..=1023).contains(&hold){return Err("hold_k must be 1 through 1023".into());}
    self.w(0x398,hold);
    if self.r(0x398)!=hold{return Err("OBN5 hold_k readback".into());}
   }else{obn3::Format::from_config(config)?;}
   self.w(0x348,config);
   if self.r(0x348)!=config{return Err("OBN3 staged configuration readback".into());}
  }
  self.w(0x1b8,0);self.w(0x1a8,self.info.full as u32);self.w(0x1ac,self.info.view as u32);self.w(0x1b0,self.info.full_len);self.w(0x1b4,self.info.view_len);self.w(0x1a4,c.mode);
  self.w(0x164,c.scan as u32);self.w(0x168,c.settling);self.w(0x16c,0);self.w(0x178,0);self.w(0x18c,1);self.w(0x20,c.k*2|if c.peak{1<<15}else{0});self.w(0x58,100);self.w(0x5c,0);self.w(0x1b8,0x56494557);
  if self.r(0x1bc)!=1||self.r(0x1a8)!=self.info.full as u32||self.r(0x1ac)!=self.info.view as u32{return Err("staged memory validation".into())}Ok(())
 }
 fn start(&mut self)->R<()>{let before=self.snapshot()?.cookie;let staged=self.stream_format.map(|_|self.r(0x348));self.valid=1;self.active=true;self.w(0x54,3);let s=self.snapshot()?;if !s.running||s.cookie!=before+1{return Err("START rejected".into())}
  if let Some(staged)=staged {
   let effective=self.r(0x34c);
   if effective!=staged{return Err("OBN3 configuration was not latched at START".into());}
   self.stream_format=Some(if matches!(self.stream_format,Some(obn3::Format::Obn5(..))) {
    obn3::Format::obn5_config(effective,self.r(0xe4))?
   } else {obn3::Format::from_config(effective)?});
  }
  self.last_release=Instant::now();Ok(())}
 fn service_route(&mut self,q:&RunControl)->R<()>{
  if self.r(0x228)&8==0{return Ok(())}
  let id=self.r(0x240);
  let epoch=self.live64(0x24c);
  let version=self.r(0x22c);
  if (q.route)(id,epoch,version,self.r(0x234),self.r(0x244))?==Some(id)
     && self.r(0x240)==id && self.r(0x228)&8!=0 && self.r(0x22c)==version && self.live64(0x24c)==epoch{
   self.w(0x218,id);self.w(0x220,2);
   (q.route_released)(id,epoch,version);
  }
  Ok(())
 }
 fn cold_split(&mut self,control:Option<&RunControl>,c:&Config)->R<Value>{
  if self.bench_obn3_layout || matches!(self.stream_format,Some(obn3::Format::Obn5(..))) {
   return self.bind_stream_layout(control,c);
  }
  let initial=self.snapshot()?;
  if !self.shift||control.is_none()&&(initial.cookie!=1||initial.released!=0){return Ok(Value::Null)}
  let start=Instant::now();
  let mut sampled=start;
  let mut progress=progress::Progress::new(c.k,c.scan,c.settling,if c.managed_tx{self.r(0x330)}else{0});
  loop{
   if let Some(q)=control{
    if q.stop.load(Ordering::Acquire){return Err("scan cancelled during first visit".into())}
    if c.scan{self.service_route(q)?;(q.check)()?;}
   }
   let map=self.map_stamp();
   let s=self.snapshot()?;
   if !s.running||s.fault||s.cookie!=initial.cookie||s.released!=initial.released||s.reserved-s.released>=view::SLOTS as u64{
    return Err("cold split lost initial ownership".into())
   }
   if control.is_some() && s.committed>initial.released {
    if let Some((width,h))=self.start_view_prefix(c,initial.released)?{
     self.previous_view=width;
     return Ok(json!({"run":initial.cookie,"prefix_view_bytes":width,
                     "ordinal":h.ordinal,"epoch":h.epoch,"first_tick":h.first_tick}))
    }
    if s.committed-initial.released>=2 && (initial.cookie!=1||initial.released!=0) {
     return Err("split544 cannot identify the first ordinal in the committed START prefix".into())
    }
   }
   if initial.cookie==1 && initial.released==0 && s.committed>=2{break}
   if STOP.load(Ordering::Relaxed){return Err("cold split cancelled".into())}
   if let Some(q)=control.filter(|_|c.scan) {
    if sampled.elapsed()>=progress::POLL {self.check_progress(&mut progress,start,&s,q,None,Some(map))?;sampled=Instant::now();}
   }else if start.elapsed()>=Duration::from_secs(1){return Err("cold split header deadline".into())}
   std::thread::sleep(Duration::from_micros(40));
  }
  let mut prefix=[0u8;512];
  self.copy(0,(view::SLOTS-1)*32768+28416+self.previous_view,&mut prefix)?;
  if !prefix.iter().skip(7).step_by(8).all(|&byte|byte==0){
   self.give_back()?;
   return Ok(Value::Null)
  }
  self.copy(0,28416+self.previous_view,&mut prefix)?;
  let next=continuous::header_prefix(&prefix,3)?;
  let first_epoch=self.live64(0x198);
  if next.ordinal!=1||next.epoch<first_epoch{return Err("cold split successor identity".into())}
  // Advance the logical cursor while retaining physical slot 0 for ordinal 1.
  self.release(1,1)?;
  Ok(json!({"discarded":1,"run":1,"ordinal":0,"first_epoch":first_epoch,
            "next_epoch":next.epoch,"physical_released":self.r64(0x110)}))
 }
 fn bind_stream_layout(&mut self,control:Option<&RunControl>,c:&Config)->R<Value>{
  let initial=self.snapshot()?;
  let cold=initial.cookie==1 && initial.released==0;
  let format=self.stream_format.ok_or("compact layout without a stream ABI")?;
  let auto=matches!(format,obn3::Format::Obn5(..));
  let start=Instant::now();
  loop {
   if STOP.load(Ordering::Relaxed)||control.is_some_and(|q|q.stop.load(Ordering::Acquire)){
    return Err("spectrum layout binding cancelled".into());
   }
   if let Some(q)=control.filter(|_|c.scan){self.service_route(q)?;(q.check)()?;}
   let s=self.fast_snapshot()?;
   if !s.running||s.fault||s.cookie!=initial.cookie||s.released!=initial.released
      ||s.reserved-s.released>=view::SLOTS as u64 {return Err("spectrum layout prefix no longer owned".into());}
   let mut first=initial.released;
   let mut binding=None;
   if s.committed>first {
    if auto && let Some(h)=self.stream_header_at(format,first as usize & (view::SLOTS-1),0,first)? {
     return Ok(json!({"run":initial.cookie,"layout":"native","ordinal":first,"epoch":h.epoch}));
    }
    if !auto {binding=self.find_stream_prefix(format,first,c)?;}
   }
   if !auto && binding.is_none() && cold && s.committed>=2 {
    first=1;
    binding=self.find_stream_prefix(format,first,c)?;
   }
   if let Some((length,view_width,header))=binding {
    self.shift=true;
    self.previous_full_len=length;
    self.previous_view=view_width;
    if first!=initial.released {self.release(initial.cookie,first)?;}
    return Ok(json!({"run":initial.cookie,"layout":"split544","ordinal":first,"epoch":header.epoch,
        "previous_active_bytes":length,"previous_view_bytes":view_width,
        "unrecoverable_cold_records":first-initial.released}));
   }
   if s.committed-initial.released>=2 || start.elapsed()>STREAM_PREFIX_TIMEOUT{
    if auto {return Err("OBN5 native layout requires a valid header at the first committed ordinal".into());}
    return Err("could not bind the committed spectrum layout".into());
   }
   std::thread::sleep(STREAM_PREFIX_POLL);
  }
 }
 fn stream_header_at(&mut self,format:obn3::Format,slot:usize,offset:usize,ordinal:u64)->R<Option<Header>>{
  let offset=slot*continuous::BYTES+offset;
  let len=format.prefix_bytes();
  self.ensure_sync(0,offset as u32,len as u32)?;
  let prefix=unsafe{std::slice::from_raw_parts(self.full.ptr.add(offset),len)};
  Ok(format.header(prefix).ok().filter(|h|h.ordinal==ordinal))
 }
 fn find_stream_prefix(&mut self,format:obn3::Format,ordinal:u64,c:&Config)->R<Option<(usize,usize,Header)>>{
  let slot=ordinal.wrapping_sub(1) as usize&(view::SLOTS-1);
  let auto=matches!(format,obn3::Format::Obn5(..));
  let revision=self.r(0xe4);
  let shapes:&[obn3::Format]=if auto {&[obn3::Format::Obn5(4096,revision),obn3::Format::Obn5(2048,revision),obn3::Format::Obn5(1024,revision)]}
       else {&[obn3::Format::Compact,obn3::Format::Native]};
  for shape in shapes {
   let previous_active=shape.active_bytes();
   for mode in 0..=if auto {4} else {3} {
    let previous_view=view::mode_bins(shape.bins(),mode);
    let offset=previous_active-OBN3_RAM_SHIFT_BYTES+previous_view;
    if let Some(h)=self.stream_header_at(format,slot,offset,ordinal)? &&
       (auto || h.k==c.k && (h.flags>>3)&3==c.mode) {
     return Ok(Some((previous_active,previous_view,h)));
    }
   }
  }
  Ok(None)
 }
 fn start_view_prefix(&mut self,c:&Config,ordinal:u64)->R<Option<(usize,Header)>>{
  // START advances the cookie but keeps the cumulative ordinal and physical
  // write slot. Commit of the first record protects its split lookbehind.
  let prev=ordinal.wrapping_sub(1) as usize & (view::SLOTS-1);
  for width in [0,512,1024,2048]{
   let offset=prev*32768+28416+width;
   self.ensure_sync(0,offset as u32,512)?;
   let bytes=unsafe{std::slice::from_raw_parts(self.full.ptr.add(offset),512)};
   if let Ok(h)=continuous::header_prefix(bytes,3)
      && h.ordinal==ordinal && h.k==c.k && (h.flags>>3)&3==c.mode
   {return Ok(Some((width,h)))}
  }
  Ok(None)
 }
 fn map_stamp(&self)->(u32,u64){(self.r(0x22c),self.live64(0x238))}
 fn check_progress(&self,progress:&mut progress::Progress,start:Instant,s:&Snapshot,q:&RunControl,
   execution:Option<Execution>,map:Option<(u32,u64)>)->R<()>{
  let mux=self.r(0x228);
  let epoch=if map.is_some(){self.live64(0x180)}else{self.live64(0x198)};
  if map.is_some_and(|m| m!=self.map_stamp()) || s.cookie!=self.r(0x150){
   (q.progress)(Value::Null);
   return Ok(());
  }
  let observed=execution.filter(|e| e.matches(s.cookie,map,epoch));
  let injected=q.bench_stall || q.bench_stall_after_next && observed.is_some_and(|e|e.generation!=q.generation);
  let counts=if injected {[0;3]}else{[s.finished,s.committed,s.dropped]};
  let state=progress.observe(start.elapsed(),counts,s.running && !s.fault,
   mux&8!=0,s.reserved.saturating_sub(s.released)>=1023);
  let sample=json!({"state":state.as_str(),"generation":observed.map(|e|e.generation),"run":s.cookie,
   "arm_ns":crate::delivery_runtime::mono_ns().to_string(),
   "budget_us":progress.budget().as_micros() as u64,"input_seq":s.input_seq,"formed":s.finished,"committed":s.committed,
   "released":s.released,"dropped":s.dropped,"epoch":epoch,"version":map.map(|m|m.0).or(observed.map(|e|e.version)),
   "map_epoch":map.map(|m|m.1).or(observed.map(|e|e.anchor)),"mux_status":mux,"test_injected":injected});
  if state==progress::State::Stalled && !q.stop.load(Ordering::Acquire){
   (q.stalled)(sample);
   return Err(progress::LOST.into());
  }
  // Physical FIELD pages change without replacing the RF execution. Only the
  // runtime can validate the exact applied FIELD version/anchor pair.
  let possible_field=q.field_poll.is_some() && execution.is_some_and(|e|
    s.cookie==e.run && map.is_some_and(|(_,a)| a>e.anchor && epoch>=a));
  (q.progress)(if observed.is_some() || possible_field {sample}else{Value::Null});
  Ok(())
 }
 fn stop(&mut self){self.valid=0;self.w(0x54,4);self.active=false;}
 fn release_drained(&mut self,run:u32,tail:u64)->R<()> {
  let split=std::mem::replace(&mut self.shift,false);
  let result=self.release(run,tail);
  self.shift=split;
  result
 }
 fn read_snapshot(&mut self,details:bool)->R<Snapshot>{let phase=self.phase_on.then(Instant::now);self.w(0x54,self.valid|32);let status=self.r(0x154);if status&8!=0{return Err("sticky rejected command".into())}
  let physical=self.r64(0x110);let reserved=self.r64(0x108);
  if reserved<physical||reserved-physical>1024{return Err("physical ring ownership".into())}
  self.physical_high_water=self.physical_high_water.max(reserved-physical);
  if self.shift&&self.active&&self.logical_tail.is_none()&&reserved-physical==1024{return Err("first split record lost lookbehind before reader attached; no release".into())}
  let logical=self.logical_tail.unwrap_or(physical);
  if logical<physical||logical-physical>1{return Err("split release ownership".into())}
  if self.pressure_on && self.pressure_due.elapsed()>=Duration::from_millis(2){
   if self.pressure.len()<65536{self.pressure.push([(crate::delivery_runtime::mono()*1e9)as u64,reserved,self.r64(0x100),physical]);}else{self.pressure_omitted+=1;}
   self.pressure_due=Instant::now();
  }
  let value=Snapshot{committed:self.r64(0x100),reserved,released:logical,input_seq:if details{self.r64(0x118)}else{0},finished:if details{self.r64(0x128)}else{0},selected:if details{self.r64(0x130)}else{0},unselected:if details{self.r64(0x138)}else{0},dirty_drop:if details{self.r(0x148)}else{0},stop_drop:if details{self.r(0x14c)}else{0},stop_input_limit:if details{self.r64(0x158)}else{0},cookie:self.r(0x150),dropped:if details{self.r(0x140)as u64+self.r(0x144)as u64+self.r(0x160)as u64}else{0},running:status&1!=0,dma_busy:status&2!=0,drained:status&16!=0,fault:status&4!=0};self.snapshots+=1;if value.committed==value.released{self.empty_snapshots+=1;}if let Some(t)=phase{self.snapshot_ns+=t.elapsed().as_nanos();}Ok(value)}
 fn fld(&self)->Value{loop{let v=self.r(0x22c);let epoch=self.live64(0x238);let pass=self.r(0x268);let status=self.r(0x228);let loads=self.r(0x254);let late=self.r(0x258);let errors=self.r(0x25c);let current_pass=self.r(0x230);let position=self.r(0x234);if v==self.r(0x22c){return json!({"version":v,"map_epoch":epoch,"map_pass":pass,"status":status,"loads":loads,"late":late,"errors":errors,"pass":current_pass,"position":position,"tx_changes":self.r(0x260),"transactions":self.r(0x264)})}}}
 fn counters(&mut self)->R<Value>{let s=self.snapshot()?;Ok(json!({"fld":self.fld(),"committed":s.committed,"reserved":s.reserved,"released":self.r64(0x110),"logical_released":s.released,"input_seq":s.input_seq,"formed":s.finished,"selected":s.selected,"unselected":s.unselected,"bank_drop":self.r(0x140),"ring_drop":self.r(0x144),"dirty_drop":s.dirty_drop,"stop_drop":s.stop_drop,"dma_drop":self.r(0x160),"run":s.cookie,"status":self.r(0x154),"visit_epoch":self.live64(0x180),"visit_status":self.r(0x188),"first_epoch":self.live64(0x198)}))}
}
impl Drop for Hardware{fn drop(&mut self){if self.active{self.stop();}}}
impl PairIo for Hardware{
 fn batch_limit(&self)->usize{self.batch_limit}
 fn phase_timing(&self)->bool{self.phase_on}
 fn full_read(&self)->bool{!self.release_only&&!self.managed_view_only}
 fn owned_full_bytes(&self)->usize{
  if self.managed_view_only {0} else {self.stream_format.map_or(0,obn3::Format::active_bytes)}
 }
 fn prepare_prefix(&mut self,first:u64,end:u64)->R<()>{
  self.covered.clear();if !self.batch_sync||self.release_only||self.managed_view_only||self.stream_format.is_some()||first==end{return Ok(())}
  let count=(end-first) as u32;let slot=(first&1023)as u32;
  if self.reuse_owned_cache && self.shift && self.previous_view!=0 && first.checked_sub(1)==self.retained_synced {
   // The split lookbehind remains physically owned until this record is read.
   // The preceding batch synced its entire committed slot. The read-only VMA
   // cannot dirty it, and PL cannot reuse it before cumulative release.
   let prev=((slot+1023)&1023)as u32;
   self.covered.push((0,prev*32768,32768));
   self.covered.push((1,prev*2048,2048));
   self.sync_circular(0,slot*32768,count*32768,33554432)?;
   self.sync_circular(1,slot*2048,count*2048,2097152)?;
   self.retained_synced=Some(end-1);self.sync_reused_bytes+=32768+2048;
   return Ok(())
  }
  // Every range is a committed prefix plus its still-owned lookbehind. No
  // uncommitted record and no released previous pair may enter this batch.
  let (start,n)=if self.shift&&self.previous_view==0{(((slot+1023)&1023)*32768+28416,count*32768)}else if self.shift{(((slot+1023)&1023)*32768,(count+1)*32768)}else{(slot*32768,count*32768)};
  self.sync_circular(0,start,n,33554432)?;
  if self.previous_view!=0{let vstart=if self.shift{((slot+1023)&1023)*2048}else{slot*2048};self.sync_circular(1,vstart,(count+1)*2048,2097152)?;}
  self.retained_synced=Some(end-1);
  Ok(())
 }
 fn visit_pair<F:FnMut(Header,&[&[u8]],&[u8])->R<()>>(&mut self,slot:usize,full:&mut[u8],overview:&mut[u8],sink:&mut F)->R<()>{
  if let Some(format)=self.stream_format {
    return self.visit_stream(format,slot,full,None,sink).map(|_|());
  }
  if self.managed_view_only {
   let (header_offset,region,view_offset)=view::delivery_offsets(slot,self.shift,self.previous_view);
   self.ensure_sync(0,header_offset as u32,512)?;
   let prefix=unsafe{std::slice::from_raw_parts(self.full.ptr.add(header_offset),512)};
   let h=continuous::header_prefix(prefix,3)?;
   let n=view::view_len(h);
   if n!=0{self.ensure_sync(region,view_offset as u32,n as u32)?;}
   let base=if region==0{self.full.ptr}else{self.overview.ptr};
   let payload=unsafe{std::slice::from_raw_parts(base.add(view_offset),n)};
   let t=Instant::now();
   sink(h,&[],payload)?;
   self.process_ns+=t.elapsed().as_nanos();
   self.view_bytes+=n as u64;
   self.previous_view=n;
   return Ok(())
  }
  if self.direct||self.release_only{
   if !self.shift{return Err("direct/header-only requires shift544".into())}
   let pv=self.previous_view;let prev=(slot+1023)&1023;let a=prev*32768+28416+pv;let b=slot*32768;
   let prefix_len=if self.release_only{512}else{4352-pv};
   self.ensure_sync(0,a as u32,prefix_len as u32)?;
   let prefix=unsafe{std::slice::from_raw_parts(self.full.ptr.add(a),prefix_len)};
   let h=continuous::header_prefix(prefix,3)?;let n=view::view_len(h);
   if !self.release_only{self.ensure_sync(0,b as u32,28416)?;if pv!=0{self.ensure_sync(1,(prev*2048)as u32,pv as u32)?;}if n!=0{self.ensure_sync(0,(b+28416)as u32,n as u32)?;}}
   let t=Instant::now();
   if self.release_only{sink(h,&[],&[])?;}else{
    let suffix=unsafe{std::slice::from_raw_parts(self.full.ptr.add(b),28416)};
    let middle=unsafe{std::slice::from_raw_parts(self.overview.ptr.add(prev*2048),pv)};
    let v=unsafe{std::slice::from_raw_parts(self.full.ptr.add(b+28416),n)};
    sink(h,&[prefix,middle,suffix],v)?;self.copied_bytes+=32768;self.view_bytes+=n as u64;
   }
   self.previous_view=n;
   self.process_ns+=t.elapsed().as_nanos();return Ok(())
  }
  self.copy_full(slot,full)?;let h=continuous::header_revision(full,3)?;let n=view::view_len(h);
  if n!=0{self.copy_view(slot,&mut overview[..n])?;}
  let t=Instant::now();sink(h,&[full],&overview[..n])?;self.process_ns+=t.elapsed().as_nanos();Ok(())
 }
 fn visit_for_release<F:FnMut(Header,&[&[u8]],&[u8])->R<()>>(&mut self,slot:usize,full:&mut[u8],overview:&mut[u8],
    keep:Option<&mut dyn FnMut(Header)->bool>,sink:&mut F)->R<usize>{
  if let Some(format)=self.stream_format {return self.visit_stream(format,slot,full,keep,sink);}
  self.visit_pair(slot,full,overview,sink)?;
  Ok(0)
 }

 fn snapshot(&mut self)->R<Snapshot>{self.read_snapshot(true)}
 fn fast_snapshot(&mut self)->R<Snapshot>{self.read_snapshot(!self.fast_snapshot_on)}
 fn copy_full(&mut self,slot:usize,out:&mut[u8])->R<()>{if self.shift{
  let prev=(slot+1023)&1023;let pv=self.previous_view;let(a,rest)=out.split_at_mut(4352-pv);let(b,c)=rest.split_at_mut(pv);
  self.copy(0,prev*32768+28416+pv,a)?;
  if pv!=0{self.copy(1,prev*2048,b)?;}
  self.copy(0,slot*32768,c)?;
  self.previous_view=view::view_len(continuous::header_revision(out,3)?);
 }else{self.copy(0,slot*32768,out)?;}self.copied_bytes+=32768;Ok(())}
 fn copy_view(&mut self,slot:usize,out:&mut[u8])->R<()>{if self.shift{self.copy(0,slot*32768+28416,out)?;}else{self.copy(1,slot*2048,out)?;}self.view_bytes+=out.len()as u64;Ok(())}
 fn release(&mut self,run:u32,tail:u64)->R<()>{let phase=self.phase_on.then(Instant::now);self.give_back()?;
  // Split544 needs the preceding physical slot until the next full record has
  // been copied. A logical cursor may lead the hardware release by exactly one.
  // The network never participates. After STOP/DRAINED flush the held slot.
  let safe_tail=if self.shift{tail.saturating_sub(1)}else{tail};
  let physical=self.r64(0x110);if safe_tail<physical{return Err("backward physical release".into())}
  if safe_tail>physical{self.release_commands+=1;self.w(0xe8,safe_tail as u32);self.w(0xec,(safe_tail>>32)as u32);self.w(0xf0,run);self.w(0x54,self.valid|64);}
  self.logical_tail=Some(tail);self.max_release_gap_us=self.max_release_gap_us.max(self.last_release.elapsed().as_micros()as u64);self.last_release=Instant::now();if let Some(t)=phase{self.release_ns+=t.elapsed().as_nanos();}Ok(())}
}
fn cpu()->f64{let mut r=std::mem::MaybeUninit::<libc::rusage>::zeroed();unsafe{libc::getrusage(libc::RUSAGE_SELF,r.as_mut_ptr());let r=r.assume_init();(r.ru_utime.tv_sec+r.ru_stime.tv_sec)as f64+(r.ru_utime.tv_usec+r.ru_stime.tv_usec)as f64/1e6}}
fn memory()->String{std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines().filter(|s|s.starts_with("VmRSS:")||s.starts_with("VmHWM:")).collect::<Vec<_>>().join("\n")}
#[cfg(target_arch="arm")]unsafe extern "C"{fn obs_neon_copy(dst:*mut u8,src:*const u8,n:usize);fn obs_neon_read(p:*const u8,n:usize);}
fn full_read_without_sum(b:&[u8]){
 #[cfg(target_arch="arm")] unsafe{obs_neon_read(b.as_ptr(),b.len())};
 #[cfg(not(target_arch="arm"))] for x in b{unsafe{std::ptr::read_volatile(x);}}
}
fn save(c:&Config,name:&str,v:&Value)->R<()>{std::fs::write(c.output.join(name),serde_json::to_vec_pretty(v).unwrap()).map_err(|e|e.to_string())}
fn mark(io:&mut Hardware,reader:&view::PairReader,start:Instant)->R<Value>{let regs=io.counters()?;Ok(json!({"time":start.elapsed().as_secs_f64(),"cpu_seconds":cpu(),"memory":memory(),"regs":regs,"full_read":reader.read,"stream_config":io.stream_format.map(|_|io.r(0x34c)),"managed_view_only":io.managed_view_only,"full_read_ns":reader.full_read_ns.to_string(),"view_own_ns":reader.view_own_ns.to_string(),"after_release_ns":reader.after_release_ns.to_string(),"metadata_read":reader.visited,"sync_calls":io.sync_calls,"sync_bytes":io.sync_bytes,
"payload_read_bytes":io.copied_bytes,"payload_skipped":reader.payload_skipped,"metadata_span_bytes":if io.managed_view_only{reader.visited*io.stream_format.map_or(512,obn3::Format::prefix_bytes) as u64}else{reader.payload_skipped*obn3::COMPACT_PREFIX_BYTES as u64},"split544":io.shift,
"ring_peak_slots":io.physical_high_water,"ring_capacity_slots":view::SLOTS,"max_release_interval_us":io.max_release_gap_us,"empty_wait_us":io.idle_wait_us,
"owned_view_bytes":io.view_bytes,"snapshot_calls":io.snapshots,"empty_snapshots":io.empty_snapshots,"release_commands":io.release_commands,"managed_idle_wait_us":if io.managed_view_only{io.idle_wait_us}else{0},"process_ns":io.process_ns.to_string(),"phase_timing":io.phase_on,"snapshot_ns":io.snapshot_ns.to_string(),"release_ns":io.release_ns.to_string(),"actual_copy_bytes":io.actual_copy_bytes,"consumed":reader.consumed,"full_bytes":io.copied_bytes,"view_bytes":io.view_bytes,"sync_ns":io.sync_ns.to_string(),"copy_ns":io.copy_ns.to_string()}))}
fn interface_counters()->Value{json!({"monotonic_s":crate::delivery_runtime::mono(),"netdev":std::fs::read_to_string("/proc/net/dev").unwrap_or_default(),"snmp":std::fs::read_to_string("/proc/net/snmp").unwrap_or_default()})}
pub(crate) fn view_bins(header: Header) -> usize {
 view::view_len(header)
}

pub(crate) struct RunControl<'a>{
 pub generation:u64,
 pub version:u32,
 pub stop:&'a AtomicBool,
 pub finish_pass:&'a AtomicBool,
 pub field_poll:Option<(&'a AtomicBool,&'a dyn Fn()->R<()>)>,
 pub started:&'a dyn Fn(Header,Execution),
 pub trace:&'a dyn Fn(&'static str),
 pub route:&'a dyn Fn(u32,u64,u32,u32,u32)->R<Option<u32>>,
 pub route_released:&'a dyn Fn(u32,u64,u32),
 pub check:&'a dyn Fn()->R<()>,
 pub progress:&'a dyn Fn(Value),
 pub stalled:&'a dyn Fn(Value),
 pub bench_stall:bool,
 pub bench_stall_after_next:bool,
 pub sweep:Option<&'a SweepSpec>,
 pub next:Option<NextView<'a>>,
 pub roi:Option<RoiControl<'a>>,
}
pub(crate) struct RoiControl<'a>{
 pub peer:std::net::SocketAddr,
 pub full_scan:bool,pub production:bool,
 pub initial:RoiMap,
 pub next:Option<RoiMap>,
 pub request:&'a dyn Fn()->Option<RoiRequest>,
}
// RAM uses the observed 544-beat displacement. The ABI stride stays 32768 bytes.
const OBN3_RAM_SHIFT_BYTES:usize=544*8;
const STREAM_PREFIX_TIMEOUT:Duration=Duration::from_secs(8);
const STREAM_PREFIX_POLL:Duration=Duration::from_micros(50);
pub(crate) struct NextView<'a>{
 pub generation:u64,
 pub version:u32,
 pub sweep:&'a SweepSpec,
 pub anchor:&'a dyn Fn()->Option<u64>,
 pub started:&'a dyn Fn(Header,Execution),
}
fn view_idle_wait(k:u32,bins:usize)->Duration {
 // At 61.44 MS/s one group spans K*N samples. Check the ring
 // again after at most one eighth of a group (and at most 64 us).
 // This only applies after an empty snapshot, never to a ready prefix.
 Duration::from_micros((u64::from(k)*bins as u64*1_000_000/(8*61_440_000)).min(64))
}

fn send_view_datagrams(socket: &std::net::UdpSocket, bytes: &[u8], record_size: usize)
    -> std::io::Result<usize>
{
    let count = bytes.len() / record_size;
    debug_assert!((1..=view_batch::MAX_SENDMMSG).contains(&count));
    let mut packets = [&[][..]; view_batch::MAX_SENDMMSG];
    for (slot, packet) in packets.iter_mut().zip(bytes.chunks_exact(record_size)) { *slot = packet; }
    send_view_packets(socket, None, &packets[..count])
}

fn histogram(h:timing::Histogram)->Value {
 json!({"bins_upper_ns_pow2":h.bins,"max_ns":h.max_ns})
}

fn udp_socket_queue(socket:&std::net::UdpSocket)->Option<i32> {
 let mut value=0i32;
 (unsafe{libc::ioctl(socket.as_raw_fd(),libc::TIOCOUTQ,&mut value)}==0).then_some(value)
}

pub(crate) fn view_egress_numbers(value: &Value) -> R<[u32;4]> {
 let mut settings = [0;4];
 let keys = ["batch", "queue_mib", "packets_per_s", "payload_bytes_per_s"];
 let values = value.as_object().filter(|values| values.len() == keys.len())
     .ok_or("VIEW egress needs batch, queue_mib, packets_per_s and payload_bytes_per_s")?;
 for (out, key) in settings.iter_mut().zip(keys) {
  *out = values.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
      .ok_or_else(|| format!("VIEW egress {key} must be an unsigned integer"))?;
 }
 view_pace::Settings::from_numbers(settings)?;
 Ok(settings)
}

fn execute(c:&Config,control:Option<&RunControl<'_>>)->R<()>{
 if (c.trace_limit==0&&control.is_none())||c.trace_limit>400000||c.batch_limit==0||c.batch_limit>64||(c.direct||c.release_only)&&(!c.shift544||(c.release_only&&(c.mode!=0||c.check||c.save_ordinal.is_some()))) {return Err("strategy bounds: trace1..400000 (0 for managed control); header-only OFF without check/save; batch1..64".into())}
 if !(1..=1023).contains(&c.k)||c.mode>4||c.previous_mode>3||!c.seconds.is_finite()||c.seconds<=0.||c.seconds>120.||!c.warmup.is_finite()||c.warmup<0.||c.warmup>15.{return Err("bounded config".into())}
 if c.diagnostic_sync.is_some(){return discard::execute(c)}
 if c.owned_pipeline{return Err("full-copy experiment rejected; use immediate release reader".into())}
 if c.check||c.save_ordinal.is_some()||c.release_only{return Err("immediate release reader requires complete reads; offline checks use saved rings".into())}
 std::fs::create_dir_all(&c.output).map_err(|e|e.to_string())?;
 let mut io=Hardware::open(c,control.is_some())?;
 let obn5=matches!(io.stream_format,Some(obn3::Format::Obn5(..)));
 let view_power_revision=if obn5 {io.r(0xe4)} else {1};
 let fft_bins=if obn5 {obn3::Format::obn5_config(c.stream_config.unwrap_or(0),io.r(0xe4))?.bins()} else {continuous::BINS};
 let wire_view_bins=view::mode_bins(fft_bins,c.mode);
 let stream002=io.stream_format.is_some();
 let roi_control=control.and_then(|q|q.roi.as_ref());
 if obn5 && control.is_some() { io.managed_view_only=roi_control.is_none(); }
 let zoom=std::cell::RefCell::new(if let Some(config)=roi_control {
  if !c.scan || !stream002 || (config.full_scan && c.mode != 0 && !obn5) {
   return Err("ROI requires an active compact scan; parallel full TCP and VIEW require OBN5".into());
  }
  let mut stream=roi_stream::Stream::open(config.peer,config.initial.clone(),config.next.clone(),
   config.full_scan,wire_view_bins,fft_bins,obn5,config.production)?;
  stream.update((config.request)())?;
  Some(stream)
 }else{None});
 let managed_view_only=io.managed_view_only;
 let empty_wait=if control.is_some(){view_idle_wait(c.k.min(c.hold_k.unwrap_or(c.k)),fft_bins)}else{Duration::ZERO};
 io.idle_wait_us=empty_wait.as_micros() as u64;
 save(c,"memory.json",&json!({"full_dma":io.info.full,"view_dma":io.info.view,"full_len":io.info.full_len,"view_len":io.info.view_len,"cached":io.info.cached,"cache_line":io.info.cache_line,"mmap":"read-only MAP_SHARED, Linux DMA API","lifetime":"module pinned until reboot","shift544":c.shift544}))?;
 save(c,"before.json",&io.counters()?)?;
 if c.command=="capture"{
  io.prepare(c)?;io.start()?;std::thread::sleep(Duration::from_secs_f64(c.seconds));io.stop();let t=Instant::now();while {let s=io.snapshot()?;s.dma_busy||!s.drained||s.committed!=s.reserved}{if t.elapsed()>Duration::from_secs(3){return Err("capture STOP timeout".into())}std::thread::sleep(Duration::from_millis(1));}
  save(c,"unreleased.json",&io.counters()?)?;
  // Heavy whole-ring evidence is outside every rate window, before ANY release.
  for(r,n)in[(0,io.info.full_len),(1,io.info.view_len)]{let mut b=vec![0;n as usize];io.copy(r,0,&mut b)?;std::fs::write(c.output.join(if r==0{"full-ring.bin"}else{"view-ring.bin"}),b).map_err(|e|e.to_string())?;io.give_back()?;}
  // Diagnostic export owns both copied rings. Drain the descriptor tail
  // before handing the radio back, so another diagnostic can start safely.
  let drained=io.snapshot()?;
  io.release_drained(drained.cookie,drained.committed)?;
  return Ok(())
 }
 if c.command!="rate"&&c.command!="drain"{return Err("command must be capture, drain, rate".into())}
 let paced = (control.is_some() && c.udp.is_some()
     && std::env::var("OBS_VIEW_LEGACY_BATCH").as_deref() != Ok("1"))
     .then(|| c.view_egress.map_or_else(view_pace::Settings::from_env, view_pace::Settings::from_numbers))
     .transpose()?;
 let mut unconnected = None;
 let socket = if let Some(dest) = &c.udp {
  let socket = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
  socket.set_nonblocking(true).map_err(|e| e.to_string())?;
  if let Err(error) = socket.connect(dest) {
   if paced.is_none() || !view_pace::retryable(&error) { return Err(error.to_string()); }
   unconnected = Some(dest.parse::<std::net::SocketAddrV4>().map_err(|e| e.to_string())?);
  }
  Some(socket)
 } else { None };
 if c.detector_view && (!obn5 || fft_bins!=4096 || wire_view_bins<1024 || roi_control.is_none()
      || control.and_then(|q|q.sweep).is_none()) {return Err("detector VIEW requires OBN5 A/B and ROI".into())}
 let delivery_bins=if c.detector_view {1024} else {wire_view_bins};
 let record_bytes=(if control.is_some(){sweep_delivery::HEADER_BYTES}else{56})+delivery_bins;
 let network=std::cell::RefCell::new(UdpBatch::new(record_bytes));let mut status_due=Instant::now();let mut begin_link=Value::Null;let mut end_link=Value::Null;let mut begin_network=serde_json::Value::Null;let mut end_network=serde_json::Value::Null;
 if control.is_some() && let Some(sock)=&socket{
  let mut net=network.borrow_mut();
  net.coalesce_us=0;
  let mut mtu:libc::c_int=0;
  let mut len=std::mem::size_of_val(&mtu) as libc::socklen_t;
  let fd=sock.as_raw_fd();
  if unconnected.is_some() {
   mtu = 1500;
  } else if unsafe{libc::getsockopt(fd,libc::IPPROTO_IP,libc::IP_MTU,(&mut mtu as *mut libc::c_int).cast(),&mut len)}!=0 || mtu<=28{
   return Err("managed VIEW needs an IPv4 route MTU".into());
  }
  net.set_path_mtu(mtu as u32);
  if let Some(settings) = paced {
   net.configure_paced(settings, send_view_packets);
   net.unconnected = unconnected;
  } else if obn5 && matches!(delivery_bins,1024|2048) && net.max_records==1 &&
     control.and_then(|q|q.sweep).is_some_and(SweepSpec::streams) {
   net.enable_datagram_batch(send_view_datagrams);
  }
  if net.ip_fragmentation {
   let mode:libc::c_int=libc::IP_PMTUDISC_DONT;
   let len=std::mem::size_of_val(&mode) as libc::socklen_t;
   if unsafe{libc::setsockopt(fd,libc::IPPROTO_IP,libc::IP_MTU_DISCOVER,(&mode as *const libc::c_int).cast(),len)}!=0 {
    return Err(format!("VIEW IPv4 fragmentation option: {}",std::io::Error::last_os_error()));
   }
  }
 }
 if c.discard_cold{let s=io.snapshot()?;if s.running||s.dma_busy||s.released!=0||s.committed==0{return Err("cold discard only stopped retained ordinal0".into())}io.release(s.cookie,1)?;}
 let cold=if c.command=="rate"{io.prepare(c)?;io.start()?;io.cold_split(control,c)?}else{Value::Null};
 save(c,"cold-start.json",&cold)?;
 let initial=io.snapshot()?;
 let mut reader=view::PairReader::attach(initial)?;
 let start=Instant::now();let mut deadline=c.warmup+c.seconds;let mut begin=None;let mut end=None;let mut records=Vec::<[u64;7]>::with_capacity(c.trace_limit);let mut trace_omitted=0u64;let mut max_service_us=0u64;let mut max_poll_us=0u64;let mut last_poll=Instant::now();let mut route_failure=None;
 let initial_anchor=io.live64(0x238);
 let sweeps=std::cell::RefCell::new(control.and_then(|q|q.sweep.map(|spec|
   sweep_delivery::Delivery::new(spec,initial_anchor,q.generation,&mut network.borrow_mut()))).transpose()?);
 let execution=std::cell::Cell::<Option<Execution>>::new(None);
 let draining=std::cell::Cell::new(false);
 let next_announced=std::cell::Cell::new(false);
 let mut first_view_sent=false;
 let mut progress=progress::Progress::new(c.k,c.scan,c.settling,if c.managed_tx{io.r(0x330)}else{0});
 let mut sampled_execution=None;
  let next_for_record=||control.and_then(|q|q.next.as_ref()).and_then(|next|(next.anchor)());
  let roi_header_filter=obn5 || (cfg!(feature="scan-stream-bench")
    && std::env::var_os("OBS_ROI_HEADER_FILTER").is_some_and(|v|v=="1"));
  let filter_anchor=std::cell::Cell::new(None);
  let mut keep=|h:Header|{
   let next=next_for_record();
   filter_anchor.set(Some(next));
   zoom.borrow().as_ref().is_none_or(|stream|stream.keeps_record(h,initial_anchor,next))
  };
 let mut waiting_boundary=None;
 let mut last_field_poll=Instant::now();
 let mut detector_bins=[0u8;1024];
 let mut sink=|h:Header,overview:&[u8],_owned_full:&[u8]|->R<()>{
   let filtered=filter_anchor.take();
   let header_only=filtered.is_some() && _owned_full.is_empty();
   let next_at=filtered.unwrap_or_else(&next_for_record);
   if let Some(zoom)=zoom.borrow_mut().as_mut(){
    if !header_only || roi_control.is_some_and(|config|config.production) {
     zoom.prepare(h,_owned_full,overview,initial_anchor,next_at,view_power_revision)?;
    }
    zoom.pump();
   }
  if let Some(q)=control {
    let view_bytes=if header_only{view::view_len(h)}else{overview.len()};
    if view_bytes!=wire_view_bins{return Err("delivery VIEW geometry differs from active descriptor".into())}
   if execution.get().is_none(){
    let e=Execution{generation:q.generation,version:q.version,anchor:if c.scan{initial_anchor}else{h.epoch},run:initial.cookie};
    if h.epoch<e.anchor{network.borrow_mut().suppressed+=1;return Ok(())}
    if h.peak()!=c.peak{return Err("PL spectrum detector differs from requested AVG/PEAK".into())}
    execution.set(Some(e));
    (q.started)(h,e);
    // The receipt installs the embedded ROI. Select it before filtering
    // subsequent visits, without waiting for the progress watchdog poll.
    if let Some(config)=roi_control && config.production
       && let Some(stream)=zoom.borrow_mut().as_mut() {
        stream.update((config.request)())?;
        stream.pump();
    }
   }
  }
  if let Some(next)=control.and_then(|q|q.next.as_ref()) && !next_announced.get()
       && let Some(anchor)=next_at && h.epoch>=anchor {
    let mut net=network.borrow_mut();
    let mut delivery=sweeps.borrow_mut();
    if let (Some(old), Some(sock))=(delivery.as_mut(),socket.as_ref()){old.finish(&mut net,sock,true);}
    *delivery=Some(sweep_delivery::Delivery::new(next.sweep,anchor,next.generation,&mut net)?);
    next_announced.set(true);
    let e=Execution{generation:next.generation,version:next.version,anchor,run:initial.cookie};
    execution.set(Some(e));
    (next.started)(h,e);
   }
  let overview=if !obn5 && zoom.borrow().as_ref().is_some_and(roi_stream::Stream::filters_view){
    if view::view_len(h)!=0{network.borrow_mut().suppressed+=1;}
   &[][..]
  }else{overview};
  if let Some(sock)=&socket{
   if control.is_none() && !overview.is_empty() && overview.len()!=wire_view_bins{return Err("delivery VIEW geometry differs from active descriptor".into())}
   let mut net=network.borrow_mut();
   if execution.get().is_some_and(|e|h.epoch<e.anchor){net.suppressed+=1;return Ok(())}
   if let Some(sweep)=sweeps.borrow_mut().as_mut() {
    if c.detector_view {
     let mut reduced=h;
     reduced.flags=(h.flags & !0x98) | 16;
     sweep_delivery::peak_view(overview,&mut detector_bins)?;
     sweep.accept(reduced,&detector_bins,&mut net,sock);
    }else{
     sweep.accept(h,overview,&mut net,sock);
    }
   } else if !overview.is_empty() {
    if net.paced.is_some() && let Some(q) = control {
     net.enqueue_paced(&sweep_delivery::header(h,q.generation,0),overview);
    } else {
     net.start_record();
     if let Some(q)=control {
      net.bytes.extend_from_slice(&sweep_delivery::header(h,q.generation,0));
     }else{
      net.bytes.extend_from_slice(b"GVIEW3\0\0");
      for x in [h.ordinal,h.first_seq,h.epoch,h.first_tick,h.k as u64,h.flags as u64] {
       net.bytes.extend_from_slice(&x.to_le_bytes());
      }
     }
     net.bytes.extend_from_slice(overview);net.pending+=1;
     if net.pending==net.max_records as u64&&!c.send_after_release{net.flush(sock);}
    }
   }}
  if let Some(q)=control && q.finish_pass.load(Ordering::Acquire) && !q.stop.load(Ordering::Relaxed)
     && let Some(e)=execution.get() && let Some(delta)=h.epoch.checked_sub(e.anchor)
     && q.sweep.is_some_and(|s|s.ends_phase(delta)) {
    (q.trace)("switch_phase_end");
    q.stop.store(true,Ordering::Release);
  }
  if c.trace_limit!=0{if records.len()<c.trace_limit{records.push([h.ordinal,h.first_seq,h.epoch,h.first_tick,h.k as u64,h.flags as u64,start.elapsed().as_nanos()as u64]);}else{trace_omitted+=1;}}Ok(())
 };
  let mut service=|reader:&mut view::PairReader,io:&mut Hardware|{
    if roi_header_filter && (obn5 || io.stream_format==Some(obn3::Format::Compact))
       && zoom.borrow().as_ref().is_some_and(|stream|obn5||stream.filters_view()) {
    return reader.service_filtered(io,Some(&mut keep),full_read_without_sum,&mut sink);
   }
   reader.service_released(io,full_read_without_sum,&mut sink)
  };
 loop{
  if c.command=="rate"&&begin.is_none()&&start.elapsed().as_secs_f64()>=c.warmup{begin_link=interface_counters();begin_network=network.borrow().counts();begin=Some(mark(&mut io,&reader,start)?);deadline=begin.as_ref().unwrap()["time"].as_f64().unwrap()+c.seconds;reader.high_water=0;io.physical_high_water=0;max_service_us=0;max_poll_us=0;io.max_release_gap_us=0;io.last_release=Instant::now();}
  // Bound waiting even if the final VIEW record is missing or K is very high.
  if let Some(q)=control && q.finish_pass.load(Ordering::Acquire) && !q.stop.load(Ordering::Acquire)
     && (q.sweep.is_none() || waiting_boundary.get_or_insert_with(Instant::now).elapsed()>=Duration::from_millis(200)){
    (q.trace)("switch_boundary_timeout");
    q.stop.store(true,Ordering::Release);
  }
  if c.command=="rate"&&(control.map_or(start.elapsed().as_secs_f64()>=deadline||STOP.load(Ordering::Relaxed),|q|q.stop.load(Ordering::Acquire))){
   if let Some(q)=control{draining.set(true);io.stop();(q.trace)("admission_stop");}
   end_link=interface_counters();end_network=network.borrow().counts();end=Some(mark(&mut io,&reader,start)?);break
  }
  if let Some(q)=control.filter(|_|c.scan){if let Err(e)=io.service_route(q){route_failure=Some(e);break;}}
  if let Some((pending,poll))=control.and_then(|q|q.field_poll)
     && pending.load(Ordering::Acquire) && last_field_poll.elapsed()>=Duration::from_millis(1) {
   if let Err(e)=poll(){route_failure=Some(e);break;}
   last_field_poll=Instant::now();
  }
  if status_due.elapsed()>=progress::POLL{
    if let (Some(zoom),Some(config))=(zoom.borrow_mut().as_mut(),roi_control){
    #[cfg(feature="scan-stream-bench")]
    let filtering=zoom.filters_view();
    zoom.update((config.request)())?;
    #[cfg(feature="scan-stream-bench")]
    if !obn5 && !filtering && zoom.filters_view(){network.borrow_mut().suppress_pending();}
   }
   if let Some(q)=control{if let Err(e)=(q.check)(){route_failure=Some(e);break;}}
   if let Some(q)=control {
    let map=c.scan.then(||io.map_stamp());
    let s=io.snapshot()?;
    if sampled_execution!=execution.get(){progress.reset();sampled_execution=execution.get();}
    if let Err(e)=io.check_progress(&mut progress,start,&s,q,execution.get(),map){route_failure=Some(e);break;}
   }
   if let Ok(mut v)=mark(&mut io,&reader,start){
    v["network"]=network.borrow().counts();
    v["network"]["socket_pending_bytes"]=json!(socket.as_ref().and_then(udp_socket_queue));
    if io.phase_on {
     v["observed_to_payload"]=histogram(reader.observed_to_payload);
     v["release"]=histogram(reader.release);
    }
      {v["roi"]=zoom.borrow().as_ref().map_or(Value::Null,roi_stream::Stream::stats);}
    *STATUS.lock().unwrap()=v;
   }status_due=Instant::now();
  }
  let t=Instant::now();max_poll_us=max_poll_us.max(t.duration_since(last_poll).as_micros()as u64);last_poll=t;
  let s=service(&mut reader,&mut io)?;
  if let Some(zoom)=zoom.borrow_mut().as_mut(){zoom.pump();}
  if let Some(sock)=&socket {
   let mut net=network.borrow_mut();
   if let Some(sweep)=sweeps.borrow().as_ref(){sweep.poll(&mut net,sock);}else{net.flush_due(sock);}
   if let Some(q)=control && !first_view_sent && net.sent>0{first_view_sent=true;(q.trace)("first_view_sent");}
  }
  max_service_us=max_service_us.max(t.elapsed().as_micros()as u64);
  if c.command=="drain"&&s.committed==s.released{break}
  if s.committed==s.released {
   if empty_wait.is_zero(){std::hint::spin_loop();}
   else{std::thread::sleep(empty_wait);}
  }
 }
 let measured=json!({"high_water":io.physical_high_water,"logical_high_water":reader.high_water,"max_service_us":max_service_us,"max_service_interval_us":max_poll_us,"max_release_interval_us":io.max_release_gap_us});
 if !draining.get(){draining.set(control.is_some());io.stop();if let Some(q)=control{(q.trace)("admission_stop");}}
 let stop=Instant::now();loop{let s=service(&mut reader,&mut io)?;
  let drained=s.drained&&!s.running&&!s.dma_busy&&s.reserved==s.committed&&reader.next==s.committed;
  if drained{io.release_drained(s.cookie,s.committed)?;}
  if let Some(sock)=&socket {
   let mut net=network.borrow_mut();
   if let Some(sweep)=sweeps.borrow_mut().as_mut(){
    if drained{sweep.finish_drained(&mut net,sock,io.live64(0x180));}else{sweep.poll(&mut net,sock);}
   }else{net.flush(sock);}
  }
  if drained{break}if stop.elapsed()>Duration::from_secs(5){return Err("reader stop/drain timeout; allocation remains pinned".into())}}
 if let Some(zoom)=zoom.borrow_mut().as_mut(){
  let deadline=Instant::now()+Duration::from_secs(1);
  while zoom.pending() && Instant::now()<deadline {
   zoom.pump();
   std::thread::sleep(Duration::from_millis(1));
  }
  zoom.close();
 }
 if let Some(sock) = &socket { network.borrow_mut().finish_paced(sock); }
 if let Ok(mut v)=mark(&mut io,&reader,start){
  v["network"]=network.borrow().counts();
  v["network"]["socket_pending_bytes"]=json!(socket.as_ref().and_then(udp_socket_queue));
  if io.phase_on {
   v["observed_to_payload"]=histogram(reader.observed_to_payload);
   v["release"]=histogram(reader.release);
  }
  {v["roi"]=zoom.borrow().as_ref().map_or(Value::Null,roi_stream::Stream::stats);}
  *STATUS.lock().unwrap()=v;
 }
 if let Some(q)=control{(q.trace)("reader_drained");}
 if let Some(err)=route_failure{return Err(err);}
 drop(service);drop(sink);
 let after=io.counters()?;if c.trace_limit!=0{let mut f=File::create(c.output.join("records.u64le")).map_err(|e|e.to_string())?;for row in &records{for x in row{f.write_all(&x.to_le_bytes()).map_err(|e|e.to_string())?;}}}
 if c.save_ring{
  // Explicit diagnostic export after STOP/DRAINED; RF/SPI ownership remains
  // with this runtime until the immutable snapshot has been saved.
  for(region,size,name)in[(0,io.info.full_len as usize,"full-ring.bin"),(1,io.info.view_len as usize,"view-ring.bin")]{
   let mut bytes=vec![0u8;size];io.copy(region,0,&mut bytes)?;io.give_back()?;
   std::fs::write(c.output.join(name),bytes).map_err(|e|e.to_string())?;
  }
 }
 if io.pressure_on{save(c,"pressure.json",&json!({"columns":["board_monotonic_ns","reserved","committed","physical_released"],"period_min_ms":2,"omitted":io.pressure_omitted,"samples":io.pressure}))?;}
 let sweep_network=sweeps.borrow().as_ref().map(|s| {
  let net = network.borrow();
  json!({"completion_datagrams":net.notes_sent,"completion_send_drop":net.notes_lost,"peak_payload_bytes":s.peak_bytes})
 });
 let result=json!({"begin":begin,"end":end,"measured":measured,"after":after,"cold_start":cold,"full_read_total":reader.read,"consumed_total":reader.consumed,"trace_rows":records.len(),"trace_omitted":trace_omitted,"consumer":if managed_view_only{"owned metadata and VIEW, release, then VIEW send"}else{"ALL4096 volatile read, release, then VIEW send and trace; no full queue or checksum"},"network_spectrum":c.udp.is_some(),"udp_sent":network.borrow().sent,"udp_drop":network.borrow().dropped,"udp_datagrams":network.borrow().datagrams,"udp_batch_max":network.borrow().max_records,"sweep_network":sweep_network,"begin_interface":begin_link,"end_interface":end_link,"begin_network":begin_network,"end_network":end_network,"strategy":{"read_without_sum":c.read_without_sum,"send_after_release":c.send_after_release,"reuse_owned_cache":c.reuse_owned_cache,"batch_sync":c.batch_sync,"direct":c.direct,"release_only":c.release_only,"batch_limit":c.batch_limit,"aligned":c.aligned,"neon":c.neon},"memory_final":memory(),"seconds_total":start.elapsed().as_secs_f64()});save(c,"result.json",&result)?;println!("{}",result);Ok(())
}

static STATUS:std::sync::Mutex<Value>=std::sync::Mutex::new(Value::Null);
pub fn status()->Value{STATUS.lock().unwrap().clone()}
pub fn stop(){STOP.store(true,Ordering::Release);}
pub fn run_json(data:&[u8])->R<()>{STOP.store(false,Ordering::Release);let c:Config=serde_json::from_slice(data).map_err(|e|e.to_string())?;execute(&c,None)}
pub(crate) fn run_controlled(data:&[u8],q:&RunControl<'_>)->R<()>{let c:Config=serde_json::from_slice(data).map_err(|e|e.to_string())?;execute(&c,Some(q))}

impl UdpBatch {
 fn counts(&self)->Value{json!({"sent":self.sent,"sent_bytes":self.sent_bytes,"dropped":self.dropped,
  "datagrams":self.datagrams,"send_calls":self.send_calls,"path_mtu":self.mtu,"ip_fragmentation":self.ip_fragmentation,"pending":self.pending,"pending_bytes":self.paced.as_ref().map_or(self.bytes.len(),view_pace::Queue::bytes),"queue_high_records":self.high_records.max(self.pending),
  "send_errors":self.send_errors,"send_would_block":self.would_block,"last_socket_errno":self.last_errno,
  "admitted_records":self.sent+self.dropped+self.pending-self.rejected_before_queue,
  "rejected_before_queue":self.rejected_before_queue,"transition_records":self.transition,"suppressed_records":self.suppressed,
  "completion_sent":self.notes_sent,"completion_send_drop":self.notes_lost,
  "send_ns":self.send_ns.to_string(),"phase_timing":self.phase_on,"coalesce_us":self.coalesce_us,
  "max_records":self.max_records,"max_wait_ns":self.max_wait_ns.to_string(),"oldest_view_wait_ns_pow2":self.phase_on.then_some(self.oldest_wait_bins),
  "datagrams_per_call_limit":self.paced.as_ref().map_or(if self.datagram_batch.is_some(){view_batch::MAX_SENDMMSG}else{1},|q|q.batch),
  "sendmmsg_calls":self.paced_batch_calls+self.datagram_batch.as_ref().map_or(0,|batch|batch.calls),
  "datagram_batch_wait":self.datagram_batch.as_ref().map(|batch|histogram(batch.wait)),
  "pacing":self.paced.as_ref().map(|q|json!({"packets_per_s":q.rate.packets,"payload_bytes_per_s":q.rate.bytes,
    "queue_budget_bytes":q.budget,"queue_datagrams_per_call":q.batch,"queue_datagrams_per_call_high":self.paced_batch_high,
    "high_bytes":q.high_bytes,"cancelled_at_stop":q.cancelled})),
  "api_send_ns":self.phase_on.then(||histogram(self.api_send)),
  "batch_oldest_to_api_complete_ns":self.phase_on.then(||histogram(self.oldest_to_send)),})}
}
