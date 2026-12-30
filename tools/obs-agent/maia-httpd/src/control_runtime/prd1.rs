//! HP0 products are independent of VIEW, TSK1 and the capture reservation.
use super::*;

const LIMIT: usize = 256 * 1024;
const MAX_HZ: u64 = 13_000_000_000;

#[cfg(all(target_arch = "arm", target_os = "linux"))]
unsafe extern "C" {
    fn prd_collect(fd:i32, args:*const u64, pairs:*const u64, count:u32,
                   dst:*mut u8, room:usize) -> i32;
}

fn collect(fd:&File, args:&[u64;13], pairs:&[u64], dst:&mut [u8]) -> Result<usize> {
    #[cfg(all(target_arch = "arm", target_os = "linux"))]
    {
        // C uses these slices synchronously and never retains a pointer.
        let rc = unsafe { prd_collect(fd.as_raw_fd(),args.as_ptr(),pairs.as_ptr(),
            (pairs.len()/2) as u32,dst.as_mut_ptr(),dst.len()) };
        ensure!(rc>=0 && rc as usize <= dst.len() && rc%16==0,"PRD1 status {rc}");
        Ok(rc as usize)
    }
    #[cfg(not(all(target_arch = "arm", target_os = "linux")))]
    {
        let _=(fd,args,pairs,dst);
        bail!("PRD1 needs ARM Linux")
    }
}

fn current(a:&Value, req:&Value) -> bool {
    a["running"]==true && a["mode"]=="scan" && a["scan"]["iq_only"]!=true
        && !a["boot"].is_null() && a["boot"]==req["boot"]
        && a["generation"]==req["generation"] && a["map_version"]==req["map_version"]
        && a["spectrum"]["version"]==req["map_version"]
}

fn sources(req:&Value) -> Result<Vec<u64>> {
    let list=req["sources"].as_array().context("missing sources")?;
    ensure!((1..=128).contains(&list.len()),"invalid source count");
    let mut ids=std::collections::BTreeSet::new();
    let mut pairs=Vec::with_capacity(2*list.len());
    for x in list {
        let id=int(x,"id",0,u64::MAX)?;
        ensure!(ids.insert(id),"duplicate parent");
        pairs.extend([id,int(x,"hz",1,MAX_HZ)?]);
    }
    Ok(pairs)
}

fn geometry(req:&Value, spec:&Value, w:&Value) -> Result<[u64;13]> {
    let position=int(w,"position",0,65535)?;
    let row=&spec["positions"][position as usize];
    let side=row["side_sign"].as_i64().unwrap_or(0);
    ensure!(matches!(side,1|-1) && row["rx_available"]==true && row["transition_only"]!=true,
            "unavailable position");
    let first=int(w,"first",0,MAX_HZ)?;
    let end=int(w,"end",1,MAX_HZ+1)?;
    ensure!(first<end && end-first<=64_000_000,"invalid product window");
    let ranges=row["rf_ranges"].as_array().context("no RF ranges")?;
    // One contiguous hardware window. The caller splits DC holes.
    ensure!(ranges.iter().any(|r| r[0].as_u64().is_some_and(|v|v<=first)
        && r[1].as_u64().is_some_and(|v|end<=v)),"outside visit");
    let pll=row["tx_recall_pll_hz"].as_u64().filter(|v|*v!=0)
        .or_else(||row["tx_pll_hz"].as_u64()).unwrap_or(0);
    Ok([int(row,"rx_lo_hz",1,6_000_000_000)?,pll,
        row["tx_tone_hz"].as_u64().unwrap_or(0),row["mixer_lo_hz"].as_u64().unwrap_or(0),
        first,end,int(req,"generation",1,u64::MAX)?,position,int(req,"map_version",1,u32::MAX as u64)?,
        int(spec,"mixer_input_multiplier",1,2)?,int(req,"tx_order",2,5)?,
        int(req,"sets",1,7)?,u64::from(side<0)])
}

fn run(shared:&Shared,req:&Value) -> Result<Vec<u8>> {
    let pairs=sources(req)?;
    let tag=int(req,"request",1,u64::MAX)?;
    let windows=req["windows"].as_array().context("no windows")?;
    ensure!((1..=12).contains(&windows.len()) && (pairs.len()/2).pow(2)*windows.len()<=16384,
            "product batch too large");
    let fd=OpenOptions::new().read(true).write(true).open("/dev/obs_prd1")?;
    let mut records=vec![0u8;LIMIT];
    let mut used=0;
    let mut counts=Vec::new();
    let start=Instant::now();
    for w in windows {
        let args={
            let q=shared.inbox.lock().unwrap();
            ensure!(current(&q.actual,req) && !shared.switch.load(Ordering::Acquire),"stale PRD1");
            geometry(req,&q.actual["spectrum"],w)?
        };
        let n=collect(&fd,&args,&pairs,&mut records[used..])?;
        counts.push(n/16);
        used+=n;
    }
    drop(fd);
    ensure!(current(&shared.inbox.lock().unwrap().actual,req)
        && !shared.switch.load(Ordering::Acquire),"retired PRD1 map");
    let header=json!({"format":"prd1-le16","boot":req["boot"],"generation":req["generation"],
        "map_version":req["map_version"],"request":tag,"sources":req["sources"],
        "windows":windows,"counts":counts,"arm_us":start.elapsed().as_micros() as u64});
    let mut out=serde_json::to_vec(&header)?;
    out.push(b'\n');
    out.extend_from_slice(&records[..used]);
    Ok(out)
}

pub(super) async fn products(State(shared):State<Arc<Shared>>,Json(req):Json<Value>)
    -> Result<axum::body::Body,StatusCode> {
    tokio::task::spawn_blocking(move||run(&shared,&req)).await
        .map_err(|_|StatusCode::INTERNAL_SERVER_ERROR)?
        .map(axum::body::Body::from).map_err(|_|StatusCode::CONFLICT)
}
