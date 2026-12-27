//! Bind persistent FIELD targets to the already calibrated physical A/B map.
use super::{FS, Registers, put, put_hz, word};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    collector: PathBuf,
    timeout_ms: u32,
}

impl Config {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(self.collector.is_absolute() && self.collector.is_file()
            && (1..=1000).contains(&self.timeout_ms), "resident FIELD collector or timeout");
        Ok(())
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    target_id: u32,
    lo_hz: u64,
    hi_hz: u64,
    generation: u64,
    #[serde(default)]
    focus_ms: Option<u32>,
}

// obs-field-picture.h tracks one (generation, Hz) per target, shared by A/B.
pub(super) const TARGET_LIMIT:usize=128;
pub(super) fn targets(value: &Value) -> Result<Vec<Target>> {
    if value.is_null() { return Ok(Vec::new()); }
    let targets: Vec<Target> = serde_json::from_value(value.clone()).context("field_targets")?;
    let mut ids = BTreeSet::new();
    ensure!(targets.len() <= TARGET_LIMIT && targets.iter().all(|t| t.target_id > 0 && ids.insert(t.target_id)
        && t.generation > 0 && (70_000_000..=t.hi_hz).contains(&t.lo_hz)
        && t.focus_ms.is_none_or(|ms| (1..=90).contains(&ms))
        && t.hi_hz <= super::plan_math::MAX_RF), "resident FIELD targets, unique IDs and RF bounds");
    Ok(targets)
}

#[derive(Clone)]
pub(super) struct Plan {
    bytes: Vec<u8>,
    summary: Value,
}

// Use the same nominal 10 MHz viewing window as the watch preview.
const WATCH_HALF_HZ: u64 = 5_000_000;

#[derive(PartialEq)]
pub(super) struct Visit {
    index:usize, phase:&'static str, sign:i64, center:i64, ranges:Vec<(u64,u64)>,
}

// Snapshot only the immutable inputs used by the placement calculation.
// Compare them again before publishing, including physical indices.
pub(super) fn visits(positions:&[Value])->Vec<Visit>{
    positions.iter().enumerate().filter_map(|(index,row)|{
        if row["rx_available"]!=true || row["transition_only"]==true {return None;}
        let phase=match row["sweep_phase"].as_str()? {"A"=>"A","B"=>"B",_=>return None};
        let ranges=row.get("field_rf_ranges").unwrap_or(&row["rf_ranges"]).as_array()?.iter().filter_map(|s|Some((s[0].as_u64()?,s[1].as_u64()?))).collect();
        Some(Visit{index,phase,sign:row["side_sign"].as_i64()?,center:row["rf_center_hz"].as_i64()?,ranges})
    }).collect()
}

fn viewing_margin(row: &Visit, hz: u64) -> Option<(u64, u64)> {
    row.ranges.iter().filter_map(|&(lo,hi)| {
        let left = hz.checked_sub(lo)?;
        let right = hi.checked_sub(hz)?;
        Some((left.min(WATCH_HALF_HZ) + right.min(WATCH_HALF_HZ), left.min(right)))
    }).max()
}

pub(super) struct Placement {
    positions: Vec<Visit>,
    targets: Vec<Target>,
    choices: Vec<(usize,&'static str,usize,i64)>,
}

impl Placement {
    pub(super) fn prepare(positions: Vec<Visit>, targets: Vec<Target>) -> Self {
        let choices=Self::choose(&positions,&targets);
        Self {positions,targets,choices}
    }

    fn choose(positions: &[Visit], targets: &[Target]) -> Vec<(usize,&'static str,usize,i64)> {
        let mut choices=Vec::with_capacity(targets.len()*2);
        let mut occupied = BTreeSet::new();
        // Each sweep is independent. Give a target with just one usable
        // position priority over a neighbour in an overlapping pair.
        for phase in ["A","B"] {
            let mut jobs:Vec<_>=targets.iter().enumerate().map(|(i,target)|{
                let hz=target.lo_hz+(target.hi_hz-target.lo_hz)/2;
                let slots=positions.iter().filter(|r|r.phase==phase && viewing_margin(r,hz).is_some()).count();
                (slots,i,hz)
            }).collect();
            jobs.sort_unstable();
            for (_,i,hz) in jobs {
                let Some((_, _, _, index, offset)) = positions.iter().filter_map(|row| {
                    let index=row.index;
                    if row.phase!=phase || occupied.contains(&index) { return None; }
                    let (covered, clearance) = viewing_margin(row, hz)?;
                    let offset = row.sign * (hz as i64-row.center);
                    Some((Reverse(covered), Reverse(clearance), offset.unsigned_abs(), index, offset))
                }).min() else { continue; };
                occupied.insert(index);
                choices.push((i,phase,index,offset));
            }
        }
        choices.sort_by_key(|c|(c.0,c.1));
        choices
    }
}

impl Plan {
    pub(super) fn compile(rows: &mut [u8], desc: &Value, targets: &[Target], revision: u64,
        joint_rows: bool, staged: Option<Placement>) -> Result<Self> {
        let version = desc["version"].as_u64().ok_or_else(|| anyhow!("FIELD map version"))?;
        Self::compile_page(rows,desc,targets,revision,joint_rows,staged,version)
    }
    fn compile_page(rows: &mut [u8], desc: &Value, targets: &[Target], revision: u64,
        joint_rows: bool, staged: Option<Placement>, version:u64) -> Result<Self> {
        let positions = desc["positions"].as_array().ok_or_else(|| anyhow!("FIELD positions missing"))?;
        ensure!(rows.len() == 32 * positions.len() && (1..=65535).contains(&positions.len()), "FIELD map length");
        ensure!((1..=u32::MAX as u64).contains(&version), "FIELD map version bounds");
        let mut table = vec![0; 32 + rows.len()];
        for (offset, value) in [(0,0x31544157),(4,1),(8,version as u32),(12,positions.len() as u32),
            (24,(targets.len()*2) as u32),(28,32)] {
            put(&mut table, offset, value);
        }
        put_hz(&mut table, 16, revision);
        for index in 0..positions.len() { put(&mut table, 32+index*32+4, index as u32); }
        let mut assignments = Vec::with_capacity(targets.len()*2);
        let layout=if targets.is_empty(){Vec::new()}else{visits(positions)};
        let prepared=staged.filter(|p|p.positions==layout && p.targets.as_slice()==targets);
        let reused=prepared.is_some();
        let choices=prepared.map(|p|p.choices).unwrap_or_else(||Placement::choose(&layout,targets));
        for (i,phase,index,offset) in choices {
            let target=&targets[i];
            let hz = target.lo_hz + (target.hi_hz - target.lo_hz)/2;
                let nco = (offset * (1 << 28) / FS as i64) as u32 & 0x0fff_ffff;
                let at=32+index*32;
                put(&mut table,at,1);
                put_hz(&mut table,at+8,hz);
                put(&mut table,at+16,nco);
                put(&mut table,at+20,24);
                put_hz(&mut table,at+24,target.generation);
                let row=index*32;
                let flags=word(rows,row+4);
                put(rows,row+4,flags|32);
                if flags & 8 == 0 {
                    put(rows,row+12,nco);
                } else {
                    ensure!(joint_rows, "joint CAP2/FIELD row requires OBN5 r1 feature bit 8");
                    ensure!(word(rows,row+12) != 0, "zero CAP2 job ID");
                    let upper = word(rows,row+28);
                    ensure!(upper < 16 || flags & 32 != 0, "RF upper endpoint exceeds 36 bits");
                    put(rows,row+28,(upper & 15) | (nco << 4));
                }
                assignments.push(json!({"target_id":target.target_id,"lo_hz":target.lo_hz,
                    "hi_hz":target.hi_hz,"target_hz":hz,"position":index,"phase":phase,
                    "nco":nco,"generation":target.generation,"focus_ms":target.focus_ms,
                    "offset_hz":offset,"rx_lo_hz":positions[index]["rx_lo_hz"],
                    "view_margin_hz":layout.iter().find(|r|r.index==index)
                        .and_then(|r|viewing_margin(r,hz)).map(|(_,m)|m),
                    "view_width_hz":2 * WATCH_HALF_HZ}));
        }
        put(&mut table,24,assignments.len() as u32);
        Ok(Self{bytes:table,summary:json!({"version":version,"revision":revision,"prepared_during_scan":reused,
            "positions":positions.len(),"assignments":assignments})})
    }

    pub(super) fn save(&self, directory: &Path) -> Result<Value> {
        let version=self.summary["version"].as_u64().unwrap();
        fs::write(directory.join(format!("WAT1-{version}.bin")),&self.bytes)?;
        fs::write(directory.join(format!("WAT1-{version}.json")),serde_json::to_vec(&self.summary)?)?;
        Ok(self.summary.clone())
    }
}

pub(super) fn only_field_change(scan:&Value, cmd:&Value)->bool {
    if scan["field_targets"]==cmd["field_targets"] || cmd["recalibrate"]==true
        || !cmd["next_ranges"].is_null() {return false;}
    let mut next=cmd.clone();
    let Some(o)=next.as_object_mut() else{return false};
    o.remove("id");
    for k in ["antenna_bands","mixer","view_egress","tx_attenuation_mdb"] {
        if !o.contains_key(k) && let Some(v)=scan.get(k) {o.insert(k.into(),v.clone());}
    }
    if let Some(v)=scan.get("field_targets"){o.insert("field_targets".into(),v.clone());}
    else {o.remove("field_targets");}
    &next==scan
}

// Only a directory created by this invocation is owned. Keep it until
// the collector exits, even if preparation or streaming aborts.
#[derive(Default)]
pub(super) struct LegacyFiles(Option<PathBuf>);
impl LegacyFiles {
    pub(super) fn create(&mut self, dir:&Path) -> std::io::Result<()> {
        fs::create_dir(dir)?;
        self.0=Some(dir.to_owned());
        Ok(())
    }
}
fn retire_files(dir:&Path) -> std::io::Result<usize> {
    let mut count=0;
    for entry in fs::read_dir(dir)? {
        let entry=entry?;
        if !entry.file_type()?.is_file() { continue; }
        let name=entry.file_name();
        let Some(name)=name.to_str() else { continue };
        let table=name.strip_prefix("WAT1-").and_then(|s|s.split_once('.'))
            .is_some_and(|(v,ext)| {
                let (id,task)=v.strip_prefix("task-").map_or((v,false),|x|(x,true));
                id.bytes().all(|b|b.is_ascii_digit()) && id.parse::<u32>().is_ok()
                    && (matches!(ext,"bin"|"focus") || (!task && ext=="json"))
            });
        if table || matches!(name,"collector.log"|"receipts.jsonl") {
            fs::remove_file(entry.path())?;
            count+=1;
        }
    }
    if fs::read_dir(dir)?.next().is_none() { fs::remove_dir(dir)?; }
    Ok(count)
}

impl Drop for LegacyFiles {
    fn drop(&mut self) {
        if let Some(dir)=self.0.take() {
            if let Err(e)=retire_files(&dir) {
                eprintln!("FIELD scratch cleanup {}: {e}",dir.display());
            }
        }
    }
}

fn retire_sessions(root:&Path) -> std::io::Result<usize> {
    let mut count=0;
    for entry in fs::read_dir(root)? {
        let entry=entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name=entry.file_name();
        let Some(id)=name.to_str().and_then(|s|s.strip_prefix("field-")) else { continue };
        if !id.bytes().all(|b|b.is_ascii_digit()) || id.parse::<u64>().is_err() { continue; }
        match retire_files(&entry.path()) {
            Ok(n)=>count+=n,
            Err(e)=>eprintln!("FIELD stale session {}: {e}",entry.path().display()),
        }
    }
    Ok(count)
}

// Caller holds obs-scan-control.lock. An orphaned collector can outlive
// its controller. If it still owns the reader, leave every session alone.
pub(super) fn retire_idle(root:&Path) -> std::io::Result<usize> {
    use std::os::unix::fs::OpenOptionsExt;
    let owner=fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW).open("/run/obs-field1.lock")?;
    if unsafe {libc::flock(owner.as_raw_fd(),libc::LOCK_EX|libc::LOCK_NB)}!=0 {
        return Err(std::io::Error::last_os_error());
    }
    retire_sessions(root)
}

// TSK1 and CAP2 share one sparse memfd for the installed RF map.
// The first word is the reader's oldest live revision. Never reuse
// a slot still needed by a pending receipt, even on a stalled reader.
const TASK_BYTES:u64=20*1024*1024;
fn task_slots(stride:u64)->u32 {
    ((TASK_BYTES-4)/stride).min(2047) as u32
}
fn store_task(ring:&mut Option<File>, rev:u32, wat:&[u8], focus:&[u8]) -> Result<()> {
    use std::os::unix::fs::FileExt;
    use std::os::fd::FromRawFd;
    ensure!(wat.len()==32+32*focus.len() && !focus.is_empty(), "invalid task extent");
    let stride=(wat.len()+focus.len()) as u64;
    let slots=task_slots(stride);
    ensure!(slots>0,"task table exceeds memory budget");
    if ring.is_none() {
        let fd=unsafe{libc::syscall(libc::SYS_memfd_create,c"obs-wat".as_ptr(),1u32) as i32};
        if fd<0 { return Err(std::io::Error::last_os_error().into()); }
        let f=unsafe{File::from_raw_fd(fd)};
        f.set_len(4+stride*u64::from(slots))?;
        *ring=Some(f);
    }
    let file=ring.as_ref().unwrap();
    let at=4+u64::from((rev-1)%slots)*stride;
    let mut stamp=[0;4];
    file.read_exact_at(&mut stamp,at+8)?;
    let previous=u32::from_le_bytes(stamp);
    if previous!=0 {
        file.read_exact_at(&mut stamp,0)?;
        ensure!(previous<u32::from_le_bytes(stamp),"TSK1 reader has not drained revision {previous}");
    }
    file.write_all_at(focus,at+wat.len() as u64)?;
    file.write_all_at(wat,at)?;
    Ok(())
}

pub(super) struct HotPage {
    ring:Option<File>,
    clean:Vec<u8>, version:u32, joint:bool,
    staged:Option<(u32,Value,Instant)>,
    pub(super) tasks:bool, task_rev:u32, next_rev:u32,
    installed:Option<Plan>,
    stage_at:u64,
    published_at:u64,
}

impl HotPage {
    pub(super) fn task_file(&self)->Option<(&File,usize)> {
        self.ring.as_ref().map(|f|(f,self.clean.len()/32))
    }
    pub(super) fn new(rows:&[u8],version:u32,joint:bool,tasks:bool)->Self {
        Self {ring:None,clean:rows.to_vec(),version,joint,tasks,task_rev:0,next_rev:1,installed:None,staged:None,stage_at:0,published_at:0}
    }
    // Publish immutable metadata before the guard swaps the descriptor.
    // Revisions belong to this installed RF map; never reuse an orphan.
    pub(super) fn publish_tasks(&mut self,fd:&File,regs:&Registers,dir:&Path,
                                 plan:&Plan)->Result<Value> {
        let summary=self.publish_mark(fd,regs,dir,plan,None)?;
        self.installed=Some(plan.clone());
        Ok(summary)
    }
    fn publish_mark(&mut self,fd:&File,regs:&Registers,_dir:&Path,plan:&Plan,
                    mark:Option<(usize,u32)>)->Result<Value> {
        let rev=self.next_rev;
        ensure!(rev<=2047,"TSK1 revisions exhausted, stop and restart scan");
        let count=self.clean.len()/32;
        let mut dto=vec![0u8;16+8*count];
        for (i,w) in [0x314b5354,rev,count as u32,self.task_rev].into_iter().enumerate(){
            put(&mut dto,4*i,w);
        }
        let mut focus=vec![0u8;count];
        for i in 0..count {
            let at=16+8*i;
            if word(&self.clean,32*i+4)&8!=0 {put(&mut dto,at,word(&self.clean,32*i+12));}
            let row=32+32*i;
            if word(&plan.bytes,row)==1 {
                put(&mut dto,at+4,0x10000000|word(&plan.bytes,row+16));
            }
        }
        for r in plan.summary["assignments"].as_array().unwrap(){
            focus[r["position"].as_u64().unwrap() as usize]=r["focus_ms"].as_u64().unwrap_or(0) as u8;
        }
        if let Some((pos,job))=mark {
            ensure!(pos<count && job!=0 && word(&dto,16+8*pos)==0 && word(&dto,20+8*pos)==0,"CAP2 visit busy");
            put(&mut dto,16+8*pos,job);
        }
        let mut wat=plan.bytes.clone();
        put(&mut wat,8,rev);
        store_task(&mut self.ring,rev,&wat,&focus)?;
        self.next_rev+=1;
        let start=Instant::now();
        loop {
            let rc=unsafe{libc::ioctl(fd.as_raw_fd(),0x460d as libc::c_ulong,dto.as_ptr())};
            if rc==0 {break;}
            let e=std::io::Error::last_os_error();
            if e.raw_os_error()==Some(libc::EIO) && regs.read(0x3b8)>>10==rev {break;}
            ensure!(e.raw_os_error()==Some(libc::EAGAIN) && start.elapsed()<Duration::from_millis(5),
                "TSK1 publish {rev} rejected: {e}");
            std::thread::yield_now();
        }
        ensure!(regs.read(0x3b8)>>10==rev,"TSK1 readback changed");
        self.task_rev=rev;
        let mut summary=plan.summary.clone();
        summary["task_revision"]=json!(rev);
        summary["task_slots"]=json!(task_slots(32+33*count as u64));
        summary["version"]=json!(self.version);
        Ok(summary)
    }
    fn stage(&mut self,regs:&Registers,fd:&std::fs::File,dir:&Path,state:&Value,cmd:&Value,
             placement:Option<Placement>)->Result<(u32,Value,Instant)> {
        let version=if self.tasks {self.version} else {self.version+1};
        ensure!(version<=0x7fff_fffe,"FIELD version exhausted");
        let targets=targets(&cmd["field_targets"])?;
        let mut page=vec![0u8;16+self.clean.len()];
        for (i,w) in [0x314e4648,self.version,version,(self.clean.len()/32) as u32].into_iter().enumerate(){
            put(&mut page,i*4,w);
        }
        page[16..].copy_from_slice(&self.clean);
        let plan=Plan::compile_page(&mut page[16..],&state["spectrum"],&targets,super::clock_ns(),self.joint,placement,version.into())?;
        let rows=plan.summary["assignments"].as_array().unwrap();
        ensure!(targets.iter().all(|t|rows.iter().any(|r|r["target_id"]==t.target_id)),
            "no free FIELD visit for one or more targets");
        if self.tasks {
            let summary=self.publish_tasks(fd,regs,dir,&plan)?;
            return Ok((version,summary,Instant::now()));
        }
        let mut focus=vec![0u8;self.clean.len()/32];
        for r in rows {focus[r["position"].as_u64().unwrap() as usize]=r["focus_ms"].as_u64().unwrap_or(0) as u8;}
        fs::write(dir.join(format!("WAT1-{version}.focus")),focus)?;
        let summary=plan.save(dir)?;
        // All files must be closed before publishing NEXT to hardware.
        ensure!(unsafe {libc::ioctl(fd.as_raw_fd(),0x460d as libc::c_ulong,page.as_ptr())}==0,
            "FIELD NEXT rejected: {}",std::io::Error::last_os_error());
        Ok((version,summary,Instant::now()))
    }
    pub(super) fn poll(&mut self, shared:&super::Shared, fd:&std::fs::File, regs:&Registers,
                       dir:&Path, state:&mut Value)->Result<()> {
        if let Some((version,summary,since))=&mut self.staged {
            if self.tasks {
                // Publication is acknowledged by the descriptor. A previously
                // prefetched visit keeps its revision in the FFM1 receipt.
                ensure!(regs.read(0x3b8)>>10==self.task_rev,"TSK1 descriptor lost");
            } else {
            if regs.read(0x22c)!=*version || regs.read(0x228)&16!=0 {
                ensure!(since.elapsed()<Duration::from_secs(30),"FIELD NEXT did not apply");
                return Ok(());
            }
            let epoch=||u64::from(regs.read(0x238))|(u64::from(regs.read(0x23c))<<32);
            let anchor=epoch();
            if epoch()!=anchor || regs.read(0x22c)!=*version{return Ok(());}
            let base=state["spectrum"]["map_epoch"].as_u64().context("missing RF anchor")?;
            ensure!(anchor>base && (anchor-base)%(self.clean.len()/32) as u64==0,
                "FIELD NEXT not on a full RF wrap");
            summary["epoch"]=json!(anchor);
            }
            let mut q=shared.inbox.lock().unwrap();
            let (request,at)=q.next_map_request.take().context("missing FIELD request")?;
            shared.field_pending.store(false,std::sync::atomic::Ordering::Release);
            self.version=*version;
            // Keep individual A/B history when another target is added.
            if let (Some(old),Some(new))=(q.actual["field_watch"]["assignments"].as_array(),
                summary["assignments"].as_array_mut()) {
                for row in new {
                    if let Some(prev)=old.iter().find(|a|a["generation"]==row["generation"] &&
                        a["position"]==row["position"] && a["target_hz"]==row["target_hz"]) {
                        row["stats"]=prev["stats"].clone();
                    }
                }
            }
            state["field_watch"]=summary.take();
            state["spectrum"]["field_version"]=json!(self.version);
            state["scan"]["field_targets"]=request["field_targets"].clone();
            q.actual["scan"]=state["scan"].clone();
            q.actual["field_watch"]=state["field_watch"].clone();
            q.actual["spectrum"]["field_version"]=json!(self.version);
            q.applied_id=request["id"].clone();
            q.receipt_ns=super::clock_ns();
            q.command_timing=json!({"id":q.applied_id,"received_ns":at.to_string(),
                "field_stage_ns":self.stage_at.to_string(),"field_published_ns":self.published_at.to_string(),
                "completed_ns":q.receipt_ns.to_string(),"field_next":true,"task_revision":self.task_rev});
            q.error=Value::Null;
            self.staged=None;
            shared.field_done.send_replace(());
            return Ok(());
        }
        let (cmd,placement)={
            let mut q=shared.inbox.lock().unwrap();
            if let Some(mark)=shared.probe.lock().unwrap().take() {
                let div=regs.read(0x2c);
                let mut reply=None;
                if self.tasks && state["generation"]==mark.generation && mark.version==u64::from(self.version)
                    && q.next.is_none() && q.next_map_request.is_none() && matches!(div,2|4)
                    && regs.read(0x30)&0x0fff_ffff==0
                    && let Some(plan)=self.installed.clone() {
                    match self.publish_mark(fd,regs,dir,&plan,Some((mark.position,mark.job))) {
                        Ok(_) => {
                            state["field_watch"]["task_revision"]=json!(self.task_rev);
                            q.actual["field_watch"]["task_revision"]=json!(self.task_rev);
                            reply=Some((self.task_rev,div));
                        },
                        Err(e)=>eprintln!("CAP2 publication: {e}"),
                    }
                }
                shared.field_pending.store(q.next_map_request.is_some(),std::sync::atomic::Ordering::Release);
                let _=mark.done.send(reply);
                return Ok(());
            }
            let Some((cmd,_))=q.next_map_request.as_ref() else{return Ok(())};
            (cmd.clone(),q.placement.take())
        };
        self.stage_at=super::clock_ns();
        match self.stage(regs,fd,dir,state,&cmd,placement) {
            Ok(page)=>{self.published_at=super::clock_ns();self.staged=Some(page);},
            Err(error)=>{
                let mut q=shared.inbox.lock().unwrap();
                q.next_map_request=None;
                shared.field_pending.store(false,std::sync::atomic::Ordering::Release);
                q.failed_id=cmd["id"].clone();
                q.error=json!(error.to_string());
                shared.field_done.send_replace(());
            }
        }
        Ok(())
    }
}

// Only count terminal receipts matching this physical assignment. In
// particular, an empty visit is not a lost network packet.
fn count_visit(watch:&mut Value, r:Value) {
    if watch["task_revision"].is_number() && watch["task_revision"]!=r["task_revision"] {return;}
    if watch["version"]!=r["version"] || r["kind"]!="field" {return;}
    let Some(rows)=watch["assignments"].as_array_mut() else{return};
    let Some(row)=rows.iter_mut().find(|a| a["position"]==r["position"] &&
        a["generation"]==r["generation"] && a["target_hz"]==r["target_hz"]) else{return};
    let stats=&mut row["stats"];
    if stats.is_null(){*stats=json!({"visits":0,"native":0,"recovered":0,"empty":0,"errors":0,
        "focus_expired":0,"not_started":0,"rejected":0,"last":null});}
    if stats["last"]["epoch"].as_u64().is_some_and(|last|last>=r["epoch"].as_u64().unwrap_or(0)){return;}
    let outcome=if r["payload_status"]!=0 {"errors"}
        else if r["consumed_field_bytes"]==0 {"empty"}
        else if r["outcome"]==1 {"native"} else {"recovered"};
    for (name,yes) in [("visits",true),(outcome,true),("focus_expired",r["focus_expired"]==1),
        ("rejected",r["bad_marker"]==1),("not_started",r["started"]==0)] {
        if yes {stats[name]=json!(stats[name].as_u64().unwrap_or(0)+1);}
    }
    stats["last"]=r;
}

pub(super) struct Session {
    buffer:Vec<u8>,
    last_drain:Instant,
    child: Child,
    reported_exit: bool,
    reported_source_loss: bool,
}

const FFM1_SESSION: usize = 0x354;

impl Session {
    pub(super) fn start(config: &Config, directory: &Path, peer: SocketAddr, regs: &Registers,
        targets: &[Target], hot:bool, ring:Option<(&File,usize)>, settings:&Value, mut renew: impl FnMut() -> Result<()>) -> Result<Self> {
        let log=directory.join("collector.log");
        let mut command=Command::new(&config.collector);
        command.env("OBS_FIELD_PROFILE",settings["field_profile"].as_str().unwrap_or("color"));
        if let Some(v)=settings["field_fine_v"].as_bool() {command.env("OBS_FIELD_FINE_V",if v {"1"} else {"0"});}
        if let Some(v)=settings["field_candidates"].as_bool() {command.env("OBS_SYNC_CANDIDATES",if v {"1"} else {"0"});}
        if hot { command.env("OBS_HOT_FIELD","1"); }
        command.arg(directory).arg(config.timeout_ms.to_string())
            .env("OBS_FFM1_HOST",peer.ip().to_string()).env("OBS_FFM1_PORT",peer.port().to_string());
        for target in targets {
            if let Some(ms)=target.focus_ms {
                command.env(format!("OBS_FOCUS_{}",target.generation),ms.to_string());
            }
        }
        #[cfg(feature="scan-stream-bench")]
        if std::env::var_os("OBS_FFM1_TRACE").is_some() { command.env("OBS_FFM1_TRACE","1"); }
        let trace=cfg!(feature="scan-stream-bench") && std::env::var_os("OBS_FFM1_TRACE").is_some();
        if trace && ring.is_none() {
            command.stdout(File::create(directory.join("receipts.jsonl"))?);
        } else {
            command.env("OBS_RECEIPT_PIPE","1").stdout(Stdio::piped());
        }
        if let Some((file,rows))=ring {
            let stride=32+33*rows as u64;
            let slots=task_slots(stride);
            ensure!(slots>0 && file.metadata()?.len()==4+stride*u64::from(slots),"task file extent");
            command.env("OBS_TASK_ROWS",rows.to_string()).env("OBS_TASK_SLOTS",slots.to_string())
                .stdin(Stdio::from(file.try_clone()?)).stderr(Stdio::null());
        } else {
            command.env_remove("OBS_TASK_ROWS").stdin(Stdio::null()).stderr(File::create(&log)?);
        }
        let mut child=command.spawn()?;
        let ready=(|| {
            if let Some(pipe)=&child.stdout {
                let fd=pipe.as_raw_fd();
                let flags=unsafe{libc::fcntl(fd,libc::F_GETFL)};
                ensure!(flags>=0 && unsafe{libc::fcntl(fd,libc::F_SETFL,flags|libc::O_NONBLOCK)}>=0,
                    "FIELD nonblocking receipt pipe");
            }
            let start=Instant::now();
            loop {
                ensure!(child.try_wait()?.is_none(), "FFM1 collector exited before SESSION");
                if regs.read(FFM1_SESSION)==1 { return Ok(()); }
                ensure!(start.elapsed()<Duration::from_millis(1500), "FFM1 SESSION readiness timeout");
                renew()?;
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        if let Err(error)=ready {
            let _=terminate(&mut child,Duration::from_millis(1500));
            return Err(error);
        }
        Ok(Self{child,buffer:Vec::new(),last_drain:Instant::now(),reported_exit:false,reported_source_loss:false})
    }

    fn drain(&mut self,shared:&super::Shared) {
        let Some(pipe)=&mut self.child.stdout else{return};
        if self.last_drain.elapsed()<Duration::from_millis(25){return;}
        self.last_drain=Instant::now();
        let mut bytes=[0u8;8192];
        let Ok(n)=pipe.read(&mut bytes) else{return};
        if n==0 {return;}
        self.buffer.extend_from_slice(&bytes[..n]);
        let Some(last)=self.buffer.iter().rposition(|b|*b==b'\n') else{
            if self.buffer.len()>4096 {self.buffer.clear();}
            return;
        };
        for line in self.buffer[..last].split(|b|*b==b'\n') {
            if let Ok(r)=serde_json::from_slice::<Value>(line) {
                count_visit(&mut shared.inbox.lock().unwrap().actual["field_watch"],r);
            }
        }
        self.buffer.drain(..=last);
    }

    pub(super) fn health_note(&mut self, regs: &Registers, shared:&super::Shared) -> Option<String> {
        self.drain(shared);
        if self.reported_exit { return None; }
        let note=match self.child.try_wait() {
            Ok(None) if !self.reported_source_loss && regs.read(FFM1_SESSION)==0 => {
                self.reported_source_loss=true;
                return Some("real8 source stopped; collecting FFM1 outcomes until STOP".into());
            }
            Ok(None)=>return None,
            Ok(Some(status))=>format!("FFM1 collector exited: {status}"),
            Err(error)=>format!("FFM1 collector readback: {error}"),
        };
        self.reported_exit=true;
        Some(note)
    }

    pub(super) fn finish(mut self, regs: &Registers, renew: impl FnMut() -> Result<()>) -> Result<()> {
        let result=terminate_with(&mut self.child,Duration::from_millis(1600),renew);
        if result.is_err() {
            regs.write(FFM1_SESSION,0);
            regs.write(0x290,2);
            regs.write(0x284,0);
        }
        result?;
        ensure!(regs.read(FFM1_SESSION)==0 && regs.read(0x294)&0xc1==0 && regs.read(0x35c)&0x1ff==0,
            "FFM1 tail or session remains active");
        Ok(())
    }
}

fn terminate(child: &mut Child, budget: Duration) -> Result<()> {
    terminate_with(child,budget,||Ok(()))
}

fn terminate_with(child: &mut Child, budget: Duration, mut renew: impl FnMut() -> Result<()>) -> Result<()> {
    if child.try_wait()?.is_none() {
        unsafe { libc::kill(child.id() as i32,libc::SIGTERM); }
    }
    let start=Instant::now();
    loop {
        if let Some(status)=child.try_wait()? {
            ensure!(status.success(), "FFM1 collector exit {status}");
            return Ok(());
        }
        if start.elapsed()>=budget {
            child.kill()?;
            child.wait()?;
            return Err(anyhow!("FFM1 collector drain timeout"));
        }
        let _=renew();
        std::thread::sleep(Duration::from_millis(20));
    }
}
