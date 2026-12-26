//! Arithmetic on half-open RF intervals. Risks are geometric, never measured dB.
use super::*;
use std::collections::BTreeSet;

const MHZ: i64 = 1_000_000;
const MIN_SEPARATION: i64 = 10 * MHZ; // external LO, 20 MHz mirror displacement
const PILOT: i64 = 35_520_000;
type Span = [i64;2];

fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_unstable();
    let mut out: Vec<Span> = Vec::new();
    for [a,b] in spans {
        if a >= b { continue; }
        if let Some(last) = out.last_mut() && a <= last[1] {
            last[1] = last[1].max(b);
        } else {
            out.push([a,b]);
        }
    }
    out
}

fn width(spans: &[Span]) -> i64 {
    spans.iter().map(|[a,b]| b-a).sum()
}

fn overlap([a,b]: Span, [c,d]: Span) -> i64 {
    (b.min(d)-a.max(c)).max(0)
}

// L = mult * (PLL + OFFSET). Collapse duplicate oscillator combinations
// algebraically before evaluating the fifth-order polynomial on each visit.
fn coefficients(mult: i64) -> Vec<[i64;3]> {
    let mut set = BTreeSet::new();
    for r in 0i64..=5 {
        for p in -5i64..=5 {
            for g in -5i64..=5 {
                for l in -5i64..=5 {
                    if r+p.abs()+g.abs()+l.abs() > 5 { continue; }
                    let tone = g+mult*l;
                    set.insert([r,p+tone,tone]);
                }
            }
        }
    }
    set.into_iter().collect()
}

#[derive(Clone,Copy)]
struct Route {
    rx: i64,
    pll: i64,
    lo: i64,
    side: i64,
}

impl Route {
    fn project(self, a:i64, b:i64) -> Span {
        if self.side > 0 { [self.lo+a,self.lo+b] } else { [self.lo-b,self.lo-a] }
    }

    fn own(self, coeff: &[[i64;3]], spans: &[Span], guard: i64) -> Vec<Span> {
        let mut hits = Vec::new();
        let mut mark = |f:i64, radius:i64| {
            if f <= 0 || (f-self.rx).abs() > 27*MHZ + radius { return; }
            let [l,h] = self.project(f-radius,f+radius);
            for &[a,b] in spans {
                if a < h && l < b { hits.push([a.max(l),b.min(h)]); }
            }
        };
        if self.pll != 0 { mark(self.pll+OFFSET,PILOT+guard); }
        for &[r,p,g] in coeff {
            if self.pll==0 && (p!=0 || g!=0) { continue; }
            let f = (r*self.rx+p*self.pll+g*OFFSET).abs();
            mark(f,guard);
            mark(2*self.rx-f,guard);
        }
        merge(hits)
    }

    // Map the complete input band into the useful IF. A crossing of zero
    // folds the two difference branches, never the desired 1x1 response.
    fn external(self, spans:&[Span], bands:&[[u64;2]], mult:i64) -> (i64,i64) {
        let mut image = 0;
        let mut risk = 0;
        for &[a,b] in bands {
            let (a,b) = (a as i64,b as i64);
            for &rf in spans {
                image += overlap(rf,[2*self.lo-b,2*self.lo-a]);
            }
            // n*L and k*G share lines. Include direct leakage, m=1..5,
            // n=1..5 and generator harmonics 1..8 once at each frequency.
            for k in 0..=8.max(5*mult) {
                if k > 8 && k%mult != 0 { continue; }
                let osc = k*(self.pll+OFFSET);
                let degree = if k%mult==0 { k/mult } else { k };
                for m in 1..=5 {
                    let weight = 128 / (m+degree).pow(2);
                    let x = m*a-osc;
                    let y = m*b-osc;
                    let low = if x<=0 && y>=0 { 0 } else { x.abs().min(y.abs()) };
                    let diff = self.project(low,x.abs().max(y.abs()));
                    let sum = self.project(m*a+osc,m*b+osc);
                    for &rf in spans {
                        if !(m==1 && k==mult) { risk += weight*overlap(rf,diff); }
                        if k>0 { risk += weight*overlap(rf,sum); }
                    }
                }
            }
        }
        (image,risk)
    }
}

fn spans(tile:&Tile) -> Vec<Span> {
    let Some((_,bounds)) = tile.grid else {return Vec::new()};
    let (lo,side,tone) = tile.tx.map_or((0,1,None),|t|(t.mixer_lo,t.side,Some(t.pll+OFFSET)));
    grid_bench::lobes_in_if(bounds,lo+side*tile.rx as i64,lo,side,tone,tile.recipe_if_range)
        .into_iter().map(|s|s.map(|x|x as i64)).collect()
}

fn retune(tile:&Tile, rf:&[Span], pll:i64, mult:i64) -> Option<Route> {
    let tx=tile.tx?;
    let center=tx.mixer_lo+tx.side*tile.rx as i64;
    let lo=mult*(pll+OFFSET);
    let side=if center>lo {1} else {-1};
    let rx=(center-lo).abs();
    let [min,max]=tile.recipe_if_range?;
    let margin=mixer_math::READBACK_MARGIN;
    let valid=|f| (min+margin..=max-margin).contains(&f);
    if !valid(rx) {return None;}
    for [a,b] in rf.iter().copied().chain([tile.rf.map(|f| f as i64)]) {
        let (x,y)=(side*(a-lo),side*(b-lo));
        if !valid(x) || !valid(y) || (x.min(y)<=pll+OFFSET+PILOT+margin
            && x.max(y)>=pll+OFFSET-PILOT-margin) {return None;}
    }
    Some(Route{rx,pll,lo,side})
}

#[derive(Clone,Copy)]
struct Choice {
    route: Route,
    cost: i64,
}

pub(in super::super) fn optimize(tiles:&mut [Tile], state:&Value) -> Result<()> {
    if tiles.iter().all(|v|v.tx.is_none()) || !state["alternative"].is_null() {return Ok(());}
    let mult=environment()?.1;
    let bands=parse_antenna_bands(&state["scan"]["antenna_bands"])?;
    let mut bank=tiles.iter().filter_map(Tile::recall_pll).collect::<BTreeSet<_>>();
    let mut pool=bank.clone();
    let [low,high]=mixer_limits(&state["scan"])?;
    // Bound the search even when the requested PLL range is very large.
    pool.extend((low..=high).step_by(25_000_000));
    pool.insert(high);
    let coeff=coefficients(mult);
    let windows=tiles.iter().map(spans).collect::<Vec<_>>();
    let mut options=Vec::new();
    for (i,tile) in tiles.iter().enumerate() {
        let mut choices=Vec::new();
        if tile.tx.is_some() && let Some(input) = bands.get(&tile.antenna) {
            for &pll in &pool {
                let Some(route)=retune(tile,&windows[i],pll,mult) else {continue};
                let (image,ext)=route.external(&windows[i],input,mult);
                let own=width(&route.own(&coeff,&windows[i],60_000));
                // Geometry weights, not attenuation estimates. Independent
                // coverage is ranked separately from this per-visit score.
                let cost=own*1024+image*16+ext/16;
                choices.push(Choice{route,cost});
            }
        }
        options.push(choices);
    }
    // A slot earns credit for improving the best available route and for
    // supplying a separated second route where the first is ambiguous.
    let pool=pool.into_iter().collect::<Vec<_>>();
    while bank.len()<8 {
        let mut gain=vec![0i64;pool.len()];
        for (i,choices) in options.iter().enumerate() {
            let mut active=choices.iter().filter(|c|bank.contains(&c.route.pll));
            let Some(best)=active.clone().min_by_key(|c|c.cost) else {continue};
            let independent=active.any(|c|(c.route.lo-best.route.lo).abs()>=MIN_SEPARATION);
            for c in choices {
                if bank.contains(&c.route.pll) {continue;}
                let j=pool.binary_search(&c.route.pll).unwrap();
                gain[j]+=(best.cost-c.cost).max(0);
                if !independent && (c.route.lo-best.route.lo).abs()>=MIN_SEPARATION {
                    gain[j]+=width(&windows[i])*128;
                }
            }
        }
        let Some((idx,_))=gain.iter().enumerate().filter(|(_,g)|**g>0).max_by_key(|(_,g)|**g) else {break};
        bank.insert(pool[idx]);
    }
    let mut previous=None;
    for i in 0..tiles.len() {
        if tiles[i].tx.is_none() {continue;}
        let offset=tiles[i].grid.is_some_and(|(phase,_)|phase=="offset");
        let mut peers=Vec::new();
        if offset {
            for (j,other) in tiles[..i].iter().enumerate() {
                if !other.grid.is_some_and(|(phase,_)|phase=="main") {continue;}
                if let Some(t)=other.tx {
                    let shared=windows[i].iter().flat_map(|&f| windows[j].iter().map(move |&s|overlap(f,s))).sum::<i64>();
                    if shared>0 {peers.push((t.mixer_lo,shared));}
                }
            }
        }
        let best=options[i].iter().filter(|c|bank.contains(&c.route.pll)).min_by_key(|c|{
            let duplicate=peers.iter().filter(|(l,_)|(*l-c.route.lo).abs()<MIN_SEPARATION)
                .map(|&(_,w)|w).sum::<i64>();
            (duplicate,c.cost+if previous==Some(c.route.pll) {0} else {MHZ},c.route.pll!=tiles[i].tx.unwrap().pll)
        });
        if let Some(c)=best {
            let Route{rx,pll,lo,side}=c.route;
            let mut if_edges=tiles[i].rf.map(|f|side*(f as i64-lo));
            if_edges.sort_unstable();
            tiles[i].rx=rx as u64;
            tiles[i].tx=Some(Tuning{pll,mixer_lo:lo,side,if_edges});
            previous=Some(pll);
        }
    }
    Ok(())
}

// Static analysis uses the same fifth-order model as a scan visit, but no
// slot budget. Score the actual displayed interval and the selected antenna.
pub(in super::super) fn analysis(state:&Value) -> Result<Value> {
    let (threshold,mult)=environment()?;
    let [bottom,top]=scan_rf_bounds()?;
    let center=int(&state["analysis"],"center_hz",bottom,top)?;
    let span=int(&state["analysis"],"width_hz",120_000,56_000_000)?;
    let a=(center-span/2).max(bottom);
    let b=(center+span.div_ceil(2)).min(top);
    let bands=parse_antenna_bands(&state["scan"]["antenna_bands"])?;
    if b<=threshold && b<=6_000_000_000
        && let Some((&antenna,_))=bands.iter().find(|(_,v)|v.iter().any(|r|r[0]<=a && b<=r[1])) {
        return Ok(json!({"kind":"direct","antenna":antenna,"side":1,"multiplier":1}));
    }
    let [low,high]=mixer_limits(&state["scan"])?;
    let [min,max]=mixer_if(state)?;
    let windows=[[a as i64,b as i64]];
    let coeff=coefficients(mult);
    let mut best=None;
    let mut found=0u32;
    for (&antenna,input) in &bands {
        if !input.iter().any(|r|r[0]<=a && b<=r[1]) {continue;}
        for side in [1i64,-1] {
            let (left,right)=if side>0 {(b as i64-max,a as i64-min)}else{(b as i64+min,a as i64+max)};
            let lo=low.max((left+mixer_math::READBACK_MARGIN+mult-1).div_euclid(mult)-OFFSET);
            let hi=high.min((right-mixer_math::READBACK_MARGIN).div_euclid(mult)-OFFSET);
            if lo>hi {continue;}
            for pll in (lo..hi).step_by(2_000_000).chain(std::iter::once(hi)) {
                let tone=pll+OFFSET;
                let l=mult*tone;
                let x=(a as i64-l)*side;
                let y=(b as i64-l)*side;
                if x.min(y)<=tone+PILOT && x.max(y)>=tone-PILOT {continue;}
                let rx=(center as i64-l)*side;
                let route=Route{rx,pll,lo:l,side};
                let (image,external)=route.external(&windows,input,mult);
                let own=width(&route.own(&coeff,&windows,60_000));
                let cost=own*1024+image*16+external/16;
                let candidate=(cost,own,image,antenna,pll,side);
                found+=1;
                if best.is_none_or(|old|candidate<old){best=Some(candidate);}
            }
        }
    }
    let (_,own,image,antenna,pll,side)=best.context("No analysis LO covers the selected antenna, IF and PLL limits")?;
    Ok(json!({"kind":"mixer","antenna":antenna,"side":side,"multiplier":mult,
        "pll_hz":pll,"lo_hz":mult*(pll+OFFSET),"candidates":found,"image_hz":image,"mask_hz":own}))
}

pub(in super::super) fn annotate(desc:&mut Value, mult:i64) -> Result<()> {
    let coeff=coefficients(mult);
    let positions=desc["positions"].as_array_mut().context("missing map positions")?;
    let plls:Vec<_>=positions.iter().map(|p|p["tx_recall_pll_hz"].as_i64().unwrap_or(0)).collect();
    let mut total=0;
    for (i,row) in positions.iter_mut().enumerate() {
        let route=Route{rx:row["rx_lo_hz"].as_i64().context("missing RX")?,pll:plls[i],
            lo:row["mixer_lo_hz"].as_i64().unwrap_or(0),side:row["side_sign"].as_i64().unwrap_or(1)};
        let windows:Vec<Span>=serde_json::from_value(row["rf_ranges"].clone())?;
        let mut mask=route.own(&coeff,&windows,60_000);
        for lag in 0..2 {
            let j=(i+plls.len()-lag)%plls.len();
            let old=plls[(j+plls.len()-1)%plls.len()];
            if old!=0 && old!=plls[j] {
                mask.extend(Route{pll:old,..route}.own(&coeff,&windows,60_000));
            }
        }
        let mask=merge(mask);
        total+=width(&mask);
        if !mask.is_empty() {row["spur_mask_hz"]=json!(mask);}
    }
    desc["spur_model"]=json!({"revision":2,"order":5,"guard_hz":60000,"visit_mask_hz":total});
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_analysis_uses_full_if_and_current_antenna() -> Result<()> {
        let mut state=json!({"analysis":{"center_hz":2510000000u64,"width_hz":48000000},
            "hardware_profile":{"mixer_if_range_hz":[70000000,4000000000u64]},
            "scan":{"antenna_bands":{"0":[[70000000,6000000000u64]],"1":[[5000000000u64,12000000000u64]]},
                "mixer":{"pll_range_hz":[2250000000u64,4500000000u64]}}});
        assert_eq!(analysis(&state)?["kind"],"direct");
        for rf in [6000000000i64,7500000000,9900000000,12000000000] {
            state["analysis"]["center_hz"]=json!(rf);
            let plan=analysis(&state)?;
            assert_eq!(plan["antenna"],1);
            let lo=plan["lo_hz"].as_i64().unwrap();
            let side=plan["side"].as_i64().unwrap();
            for f in [rf-24000000,(rf+24000000).min(12000000000)] {
                assert!((70000000..=4000000000i64).contains(&((f-lo)*side)));
            }
        }
        Ok(())
    }

    #[test]
    fn products_full_grid() -> Result<()> {
        let state=json!({"grid_27":true,"catalog_policy":true,"xtg1_wait_ticks":256,"map_version":1,
            "route":{"antenna":0},"scan":{"ranges":[{"lo_hz":70_000_000,"hi_hz":12_000_000_000u64,"enabled":true}],
            "antenna_bands":{"0":[[70_000_000,6_000_000_000u64]],"1":[[5_000_000_000u64,12_000_000_000u64]]},
            "mixer":{"pll_range_hz":[2_250_000_000u64,4_500_000_000u64]}}});
        let mut tiles=optimized_catalog()?.route(&state)?;
        let calibrated:Vec<_>=tiles.iter().map(|t|(t.rx,t.recall_pll())).collect();
        let original=tiles.iter().map(spans).collect::<Vec<_>>();
        for name in ["baseline","planned"] {
            let start=std::time::Instant::now();
            if name=="planned" {optimize(&mut tiles,&state)?;}
            assert_eq!(calibrated,tiles.iter().map(|t|(t.rx,t.recall_pll())).collect::<Vec<_>>(),
                "regenerate the factory map and calibration together when the optimizer changes");
            let planning=start.elapsed();
            let rx:BTreeMap<_,_>=tiles.iter().map(|t|(t.rx,(t.rx,[0;16]))).collect();
            let tx:BTreeMap<_,_>=tiles.iter().filter_map(Tile::recall_pll)
                .map(|p|(p as u64,(p as u64,[0;16]))).collect();
            let (_,desc)=encode(&tiles,&rx,&tx,[2_400_000_000,2_450_000_000],&state,0)?;
            assert_eq!(desc["unapplied_rf_ranges"],json!([]));
            assert!(tx.len()<=8);
            if name=="planned" {
                assert!(tx.len()>2);
                let mut probe=state.clone();
                let target=11_038_840_000u64;
                let forced=4_500_000_000i64;
                probe["scan"]["ranges"]=json!([{"lo_hz":target-500_000,"hi_hz":target+500_000,"enabled":true}]);
                probe["alternative"]=json!({"excluded_tx_pll_hz":4_225_000_000i64,"check_pll_hz":forced});
                let check=optimized_catalog()?.route(&probe)?;
                assert!(check.iter().all(|v|v.recall_pll()==Some(forced)));
            }
            for (t,before) in tiles.iter().zip(&original) {
                for &w in before {
                    assert!(spans(t).iter().any(|&r|overlap(w,r)==w[1]-w[0]));
                }
            }
            println!("{name}: plan {planning:?}, with encode {:?}, RX {}, TX {:?}, {}",
                start.elapsed(),rx.len(),tx.keys(),desc["spur_model"]);
            if let Some(dir)=std::env::var_os("SPUR_OUT") {
                fs::write(std::path::Path::new(&dir).join(format!("{name}.json")),serde_json::to_vec(&desc)?)?;
            }
        }
        Ok(())
    }
}
