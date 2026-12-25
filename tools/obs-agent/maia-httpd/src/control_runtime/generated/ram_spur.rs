//! Derive scan routes from the preoptimized A/B visits without retuning them.
use super::*;
use serde::{Deserialize, Serialize};

const RECIPE_IF: [i64;2] = [70_000_000,4_000_000_000];
const PLL_LIMIT: [i64;2] = [70_000_000,6_000_000_000-OFFSET];

pub(in super::super) fn validate_mixer_if(limits: [i64;2]) -> Result<[i64;2]> {
    let [lo,hi] = limits;
    ensure!(mixer_math::IF_MIN <= lo && lo < hi && hi <= mixer_math::IF_MAX,
        "mixer IF range must lie within 70–6000 MHz");
    Ok(limits)
}

pub(in super::super) fn factory_mixer_if() -> Result<[i64;2]> {
    let lo = option_env!("GOOFY_MIXER_IF_MIN_HZ").map(str::parse).transpose()?;
    let hi = option_env!("GOOFY_MIXER_IF_MAX_HZ").map(str::parse).transpose()?;
    validate_mixer_if([lo.unwrap_or(RECIPE_IF[0]),hi.unwrap_or(RECIPE_IF[1])])
}

pub(in super::super) fn mixer_if(state: &Value) -> Result<[i64;2]> {
    if state["hardware_profile"]["mixer_if_range_hz"].is_null() {
        return factory_mixer_if();
    }
    validate_mixer_if(serde_json::from_value(state["hardware_profile"]["mixer_if_range_hz"].clone())?)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct LoBank {
    pub lo_hz: u64,
    pub hi_hz: u64,
    pub pll_hz: u64,
}

impl LoBank {
    pub(in super::super) fn fits(self, limits: [i64;2]) -> Result<bool> {
        let (_, mult) = environment()?;
        let pll = self.pll_hz as i64;
        Ok(mixer_math::choose_with_if([self.lo_hz as i64,self.hi_hz as i64],mult,[pll;2],
            Some(pll),None,limits).is_some())
    }

    pub(in super::super) fn validate(self) -> Result<Self> {
        let [_, max] = scan_rf_bounds()?;
        let (threshold, _) = environment()?;
        ensure!(threshold <= self.lo_hz && self.lo_hz < self.hi_hz && self.hi_hz <= max
            && (PLL_LIMIT[0] as u64..=PLL_LIMIT[1] as u64).contains(&self.pll_hz),
            "invalid mixer bank interval or PLL");
        Ok(self)
    }

    pub(in super::super) fn focused(self, state: &Value) -> Value {
        let mut focused = state.clone();
        focused["alternative"] = Value::Null;
        focused["scan"]["ranges"] = json!([{"lo_hz":self.lo_hz,"hi_hz":self.hi_hz,
            "enabled":true,"path":"mixer"}]);
        focused
    }
}

#[derive(Deserialize)]
struct Plan {
    mixer_if_range_hz: Option<[i64; 2]>,
    ranges: Value,
    antennas: Value,
    slots: Vec<i64>,
    visits: Vec<Visit>,
}

#[derive(Deserialize)]
struct Visit {
    rf: [u64; 2],
    antenna: u64,
    rx: u64,
    pll: i64,
    tx_gate_on: Option<bool>,
    side: i64,
    phase: String,
    segment: [u64; 2],
    row: usize,
    bridge: bool,
}

#[derive(Clone)]
pub(in super::super) struct Catalog {
    bands: BTreeMap<u64, Vec<[u64; 2]>>,
    ranges: Value,
    tiles: Vec<Tile>,
    recipe_if: [i64;2],
}

pub(in super::super) fn catalog() -> Result<Catalog> {
    let plan: Plan = match std::env::var_os("GOOFY_SPUR_RAM_PLAN") {
        Some(path) => serde_json::from_slice(&fs::read(path)?)?,
        None => serde_json::from_slice(include_bytes!("full_grid_recipe.json"))?,
    };
    let (threshold, mult) = environment()?;
    let limits = validate_mixer_if(plan.mixer_if_range_hz.unwrap_or(RECIPE_IF))?;
    let slots = plan.visits.iter().filter_map(|v| (v.pll != 0).then_some(v.pll))
        .collect::<std::collections::BTreeSet<_>>();
    ensure!(slots.len() <= 8 && slots.iter().copied().eq(plan.slots),
        "invalid spur RAM TX bank");
    ensure!(!plan.visits.is_empty(), "empty spur RAM plan");
    let bands = parse_antenna_bands(&plan.antennas)?;
    let mut offset_phase = false;
    let mut tiles = Vec::with_capacity(plan.visits.len());
    for v in plan.visits {
        let phase = match v.phase.as_str() {
            "A" if !offset_phase => "main",
            "B" => { offset_phase = true; "offset" }
            _ => bail!("invalid spur RAM phase order"),
        };
        let [a,b] = v.rf;
        let [lo,hi] = v.segment;
        let row = &plan.ranges[v.row];
        ensure!(lo <= a && a < b && b <= hi && row["enabled"] == true
            && row["lo_hz"].as_u64().is_some_and(|f| f <= lo)
            && row["hi_hz"].as_u64().is_some_and(|f| hi <= f)
            && bands.get(&v.antenna).is_some_and(|rs| rs.iter().any(|r| r[0] <= lo && hi <= r[1])),
            "invalid spur RAM RF interval");
        ensure!((70_000_000..=6_000_000_000).contains(&v.rx), "invalid spur RAM RX");
        let gate_on = v.tx_gate_on.unwrap_or(v.pll != 0);
        let tx = if !gate_on {
            ensure!(v.side == 1 && b <= threshold, "invalid spur RAM direct route");
            None
        } else {
            ensure!((70_000_000..=6_000_000_000-OFFSET).contains(&v.pll) && matches!(v.side,-1 | 1)
                && a >= threshold, "invalid spur RAM mixer route");
            let mixer_lo = (v.pll + OFFSET) * mult;
            let mut if_edges = [a as i64,b as i64].map(|f| v.side*(f-mixer_lo));
            if_edges.sort_unstable();
            Some(Tuning { pll:v.pll, mixer_lo, side:v.side, if_edges })
        };
        let center = tx.map_or(v.rx as i64, |t| t.mixer_lo+t.side*v.rx as i64);
        let tone = tx.map(|t| t.pll+OFFSET);
        let recipe_if_range = tx.map(|_| limits);
        if let Some([lo,hi]) = recipe_if_range {
            ensure!((lo..=hi).contains(&(v.rx as i64)), "recipe RX tuning outside mixer IF range");
        }
        let clean = grid_bench::lobes_in_if(v.segment,center,tx.map_or(0,|t| t.mixer_lo),v.side,tone,recipe_if_range);
        ensure!(clean.iter().any(|r| r[0] <= a && b <= r[1]), "spur RAM witness is outside capture");
        let muted_tx_pll = (!gate_on && v.pll != 0).then_some(v.pll);
        tiles.push(Tile { rf:v.rf, antenna:v.antenna, tx, muted_tx_pll, recipe_if_range, optimized:true,
            rx:v.rx, notify:None, hold:false,
            transition_only:false, handover:"none", grid:Some((phase,v.segment)),
            marker_path:None, rf_row:v.row, channel_bridge:v.bridge });
    }
    ensure!(offset_phase && tiles[0].grid.is_some_and(|(phase,_)| phase=="main"),
        "spur RAM plan requires both phases");
    Ok(Catalog { bands, ranges: plan.ranges, tiles, recipe_if:limits })
}

fn ranges(value: &Value) -> Option<Vec<(usize, Option<u64>, Option<u64>, &str, bool)>> {
    Some(value.as_array()?.iter().enumerate().filter(|(_, row)| row["enabled"] == true).map(|(i, row)| (
        i, row["lo_hz"].as_u64(), row["hi_hz"].as_u64(),
        row["path"].as_str().unwrap_or("auto"), row["tx_slot"].is_null(),
    )).collect())
}

impl Catalog {
    pub(in super::super) fn profiles(&self) -> &[Tile] {
        &self.tiles
    }

    fn matches(&self, scan: &Value, bands: &BTreeMap<u64, Vec<[u64; 2]>>) -> bool {
        &self.bands == bands && ranges(&self.ranges) == ranges(&scan["ranges"])
    }

    #[cfg(test)]
    pub(in super::super) fn route(&self, state: &Value) -> Result<Vec<Tile>> {
        self.compile(state, None, &Bank::new())
    }

    pub(in super::super) fn compile(&self, state: &Value, selected: Option<LoBank>, rx: &Bank)
        -> Result<Vec<Tile>>
    {
        ensure!(state["xtg1_wait_ticks"].is_number() && state["grid_27"] == true
            && state["scan"]["bench_overlap_hz"].is_null(),
            "optimized scan requires managed 27/9 grid");
        let scan = &state["scan"];
        let bands = parse_antenna_bands(&scan["antenna_bands"])?;
        let alternative = &state["alternative"];
        let (threshold, mult) = environment()?;
        let limits = mixer_if(state)?;
        if selected.is_none() && alternative.is_null() && limits == self.recipe_if && self.matches(scan, &bands)
        {
            return Ok(route_boundaries(state, self.tiles.clone()));
        }

        let [min, max] = scan_rf_bounds()?;
        let mut phases = [Vec::new(), Vec::new()];
        let mut plls = self.tiles.iter().filter_map(Tile::recall_pll)
            .collect::<std::collections::BTreeSet<_>>();
        let exclude = alternative["excluded_tx_pll_hz"].as_i64();
        let exclude_rx = alternative["excluded_rx_lo_hz"].as_i64();
        for (row, range) in scan["ranges"].as_array().context("optimized scan ranges")?.iter()
            .enumerate().filter(|(_, range)| range["enabled"] == true)
        {
            let lo = int(range, "lo_hz", min, max - 1)?;
            let hi = int(range, "hi_hz", lo + 1, max)?;
            let path = range["path"].as_str().unwrap_or("auto");
            ensure!(range["tx_slot"].is_null(), "optimized scan selects TX slots from the recipe");
            ensure!(match path { "auto" => true, "direct" => hi <= threshold,
                "mixer" => lo >= threshold, _ => false },
                "optimized scan cannot use path {path} for [{lo},{hi}) Hz");
            let mut pieces = vec![([lo,hi], alternative["check_pll_hz"].as_i64())];
            if let Some(bank) = selected.filter(|_| alternative.is_null())
                && let Some([a,b]) = grid_bench::intersection([lo,hi],[bank.lo_hz,bank.hi_hz])
            {
                pieces = vec![([lo,a],None),([a,b],Some(bank.pll_hz as i64)),([b,hi],None)];
            }
            for ([lo,hi], forced_pll) in pieces.into_iter().filter(|([a,b],_)| a < b) {
            let mut covered = Vec::new();
            for tile in &self.tiles {
                let Some((phase, segment)) = tile.grid else { continue };
                let route = if tile.tx.is_some() { [lo.max(threshold),hi] } else { [lo,hi.min(threshold)] };
                let Some(bounds) = grid_bench::intersection(route, segment) else { continue };
                if exclude_rx.is_some_and(|hz| hz.abs_diff(tile.rx as i64) < 15_000)
                {
                    continue;
                }
                if let Some(tx) = tile.tx {
                    if forced_pll.is_some_and(|pll| pll != tx.pll) || exclude.is_some_and(|hz|
                        tx.pll.abs_diff(hz).saturating_mul(2 * mult as u64) <= hi - lo + 40)
                    {
                        continue;
                    }
                }
                let tone = tile.tx.map(|tx| tx.pll + OFFSET);
                let offset = tone.map_or(0, |tone| tone * mult);
                let side = tile.tx.map_or(1, |tx| tx.side);
                let center = offset + side * tile.rx as i64;
                let mixer_limits = tile.tx.map(|_| limits);
                let changed_if = mixer_limits != tile.recipe_if_range;
                let margin = mixer_math::READBACK_MARGIN;
                let guarded_if = mixer_limits.map(|[a,b]|[a+margin,b-margin]);
                if changed_if && guarded_if.is_some_and(|[a,b]| !(a..=b).contains(&(tile.rx as i64))) {
                    continue;
                }
                let clean = |clip| grid_bench::lobes_in_if(clip, center, offset, side,
                    tone, if changed_if {guarded_if} else {mixer_limits});
                let mut candidates = Vec::new();
                for (&antenna, spans) in &bands {
                    if self.bands == bands && antenna != tile.antenna { continue; }
                    for &span in spans {
                        let Some(clip) = grid_bench::intersection(bounds, span) else { continue };
                        let useful = clean(clip);
                        if useful.is_empty() { continue; }
                        let witness = if changed_if {
                            useful.iter().find_map(|&lobe| grid_bench::intersection(tile.rf,lobe))
                        } else {
                            Some(grid_bench::intersection(tile.rf,clip).unwrap_or(tile.rf))
                        };
                        let Some(witness) = witness else { continue };
                        let image_hits = |[a,b]: [u64;2]| tile.tx.is_some() && spans.iter().any(|&[l,h]|
                            (l as i64) < 2*offset-a as i64 + mixer_math::READBACK_MARGIN
                            && (h as i64) > 2*offset-b as i64 - mixer_math::READBACK_MARGIN);
                        let image = useful.iter().copied().any(image_hits);
                        let width = useful.iter().map(|[a,b]| b-a).sum::<u64>();
                        candidates.push(((image, antenna != tile.antenna, std::cmp::Reverse(width), antenna),
                            clip, useful, witness));
                    }
                }
                candidates.sort_unstable_by_key(|(rank, _, _, _)| *rank);
                let mut used = Vec::new();
                for ((_, _, _, antenna), clip, useful, witness) in candidates {
                    if useful.iter().all(|&span| grid_bench::covers(span, used.iter().copied())) {
                        continue;
                    }
                    let mut visit = tile.clone();
                    visit.antenna = antenna;
                    visit.rf_row = row;
                    visit.grid = Some((phase, clip));
                    visit.rf = witness;
                    visit.recipe_if_range = mixer_limits;
                    covered.extend(useful.iter().copied());
                    used.extend(useful);
                    phases[usize::from(phase == "offset")].push(visit);
                }
            }
            for gap in grid_bench::gaps([lo,hi], covered) {
                fill_gap(gap, row, &bands, rx, &mut plls, &mut phases,
                    forced_pll, exclude, exclude_rx, threshold, mult, limits);
            }
            }
        }
        let mut tiles = Vec::new();
        for phase in phases { tiles.extend(phase); }
        ensure!(!tiles.is_empty(), "empty optimized scan map");
        if tiles.iter().all(|tile| tile.tx.is_none()) {
            for tile in &mut tiles { tile.muted_tx_pll = None; }
        }
        Ok(route_boundaries(state, tiles))
    }

    pub(in super::super) fn candidate_plls(&self, [lo,hi]: [u64;2], limits: [i64;2]) -> Result<Vec<u64>> {
        let (_, mult) = environment()?;
        let rf = [lo as i64,hi as i64];
        let mut plls = self.tiles.iter().filter_map(Tile::recall_pll)
            .filter(|&p| mixer_math::choose_with_if(rf,mult,[p;2],Some(p),None,limits).is_some())
            .collect::<std::collections::BTreeSet<_>>();
        for preferred in [2_450_000_000,3_250_000_000,4_000_000_000,4_750_000_000,5_500_000_000] {
            if let Some(tuning) = mixer_math::choose_with_if(rf,mult,PLL_LIMIT,Some(preferred),None,limits)
                && plls.iter().all(|pll| tuning.pll.abs_diff(*pll) >= 1_000_000)
            {
                plls.insert(tuning.pll);
            }
        }
        Ok(plls.into_iter().map(|pll|pll as u64).collect())
    }
}

type Bands = BTreeMap<u64, Vec<[u64;2]>>;
type Bank = calibration::Bank;

fn fill_gap([mut lo,hi]: [u64;2], row: usize, bands: &Bands, rx: &Bank,
    plls: &mut std::collections::BTreeSet<i64>, phases: &mut [Vec<Tile>;2],
    forced_pll: Option<i64>, exclude: Option<i64>, exclude_rx: Option<i64>, threshold: u64, mult: i64,
    limits: [i64;2])
{
    while lo < hi {
        let Some((antenna, edge)) = bands.iter()
            .flat_map(|(&antenna, spans)| spans.iter().map(move |span| (antenna, *span)))
            .filter(|(_, span)| span[0] <= lo && lo < span[1])
            .map(|(antenna, span)| (antenna, span[1].min(hi)))
            .max_by_key(|&(antenna, edge)| (edge,std::cmp::Reverse(antenna)))
        else {
            lo = bands.values().flatten().map(|span|span[0]).filter(|&start|start > lo).min().unwrap_or(hi);
            continue;
        };
        let mixer = lo >= threshold;
        let end = (lo + mixer_math::TILE_WIDTH as u64).min(edge)
            .min(if mixer {hi} else {threshold});
        let rf = [lo,end];
        lo = end;
        let tx = if mixer {
            let tune = |pll| mixer_math::choose_with_if(rf.map(|f| f as i64),mult,[pll;2],
                Some(pll),exclude,limits);
            let chosen = if let Some(pll) = forced_pll {
                tune(pll)
            } else {
                plls.iter().copied().filter_map(tune).min_by_key(|t| {
                    let [a,b] = rf.map(|f| 2*t.mixer_lo-f as i64);
                    let image = bands[&antenna].iter().any(|&[x,y]| (x as i64) < a && (y as i64) > b);
                    let preferred = plls.first().copied().unwrap_or(t.pll);
                    (image,t.pll.abs_diff(preferred))
                }).or_else(||mixer_math::choose_with_if(rf.map(|f|f as i64),mult,
                    PLL_LIMIT,plls.first().copied(),exclude,limits))
            };
            let Some(chosen) = chosen else { continue };
            if plls.len() >= 8 && !plls.contains(&chosen.pll) { continue; }
            Some(chosen)
        } else { None };
        let [a,b] = tx.map_or(rf.map(|f|f as i64), |t|t.if_edges);
        let mut choices = [None,None];
        let margin = mixer_math::READBACK_MARGIN;
        let dc = mixer_math::DC_CLEARANCE + margin;
        let reach = mixer_math::HALF_PASS - margin;
        let [min,max] = if mixer { [limits[0]+margin,limits[1]-margin] }
            else {[mixer_math::IF_MIN,mixer_math::IF_MAX]};
        if a < min || b > max { continue; }
        for (&freq, _) in rx.range(a.saturating_sub(reach).max(min) as u64
            ..=(b + reach).min(max) as u64)
        {
            let f = freq as i64;
            if exclude_rx.is_some_and(|hz| hz.abs_diff(f) < 15_000) { continue; }
            if f <= a-dc && f+reach >= b { choices[0] = Some(f); }
            if f >= b+dc && f-reach <= a && choices[1].is_none() { choices[1] = Some(f); }
        }
        for f in mixer_math::rx_choices([a,b],[min,max],exclude_rx) {
            let phase = usize::from(f > b);
            choices[phase].get_or_insert(f);
        }
        if choices.iter().all(Option::is_none) { continue; }
        if let Some(t) = tx { plls.insert(t.pll); }
        for (i,f) in choices.into_iter().enumerate() {
            let Some(f) = f else { continue };
            phases[i].push(Tile { rf, antenna, tx, muted_tx_pll:None,
                recipe_if_range:tx.map(|_|limits), optimized:true, rx:f as u64,
                notify:None, hold:false, transition_only:false, handover:"none",
                grid:Some((if i==0 {"main"} else {"offset"},rf)), marker_path:None,
                rf_row:row, channel_bridge:false });
        }
    }
}

fn route_boundaries(state: &Value, mut tiles: Vec<Tile>) -> Vec<Tile> {
    let mut previous = tiles.last().unwrap().clone();
    for tile in &mut tiles {
        next_route(&previous, tile);
        previous = tile.clone();
    }
    if Some(tiles[0].antenna) != state["route"]["antenna"].as_u64() {
        tiles[0].notify = Some(tiles[0].antenna);
        tiles[0].hold = true;
    }
    tiles
}

pub(super) fn load(state: &Value) -> Result<Option<Vec<Tile>>> {
    if state["grid_27"] != true || !state["alternative"].is_null()
        || !state["scan"]["bench_overlap_hz"].is_null() || !state["scan"]["next_ranges"].is_null()
        || !state["xtg1_wait_ticks"].is_number()
    {
        return Ok(None);
    }
    let catalog = catalog()?;
    let scan = &state["scan"];
    let [low, high] = mixer_limits(scan)?;
    if !catalog.matches(scan, &parse_antenna_bands(&scan["antenna_bands"])?)
        || catalog.tiles.iter().filter_map(Tile::recall_pll).any(|pll| !(low..=high).contains(&pll))
    {
        return Ok(None);
    }
    Ok(Some(route_boundaries(state, catalog.tiles)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(ranges: Value) -> Value {
        json!({
            "grid_27":true,"catalog_policy":true,"xtg1_wait_ticks":256,"map_version":1,
            "route":{"antenna":0},
            "scan":{
                "ranges":ranges,
                "antenna_bands":{"0":[[70_000_000,6_000_000_000u64]],"1":[[5_000_000_000u64,12_000_000_000u64]]},
                "mixer":{"pll_range_hz":[2_250_000_000u64,4_500_000_000u64]}
            }
        })
    }

    fn interval(lo: u64, hi: u64) -> Value {
        json!({"lo_hz":lo,"hi_hz":hi,"enabled":true,"path":"auto"})
    }

    fn descriptor(catalog: &Catalog, state: &Value) -> Result<Value> {
        let tiles = catalog.route(state)?;
        let rx = tiles.iter().map(|t|(t.rx,(t.rx,[0;16]))).collect();
        let tx = tiles.iter().filter_map(Tile::recall_pll)
            .map(|pll| (pll as u64,(pll as u64,[0;16]))).collect();
        let (_, info) = encode(&tiles,&rx,&tx,[2_400_000_000,2_450_000_000],state,0)?;
        assert_eq!(info["planner_source"], "optimized_catalog");
        let limits = mixer_if(state)?;
        for tile in info["positions"].as_array().unwrap() {
            if tile["mixer"] == true {
                assert_eq!(tile["mixer_if_range_hz"], json!(limits));
                for interval in tile["useful_if_ranges_hz"].as_array().unwrap() {
                    assert!(interval[0].as_i64().unwrap() >= limits[0]);
                    assert!(interval[1].as_i64().unwrap() <= limits[1]);
                }
            }
        }
        Ok(info)
    }

    #[test]
    fn user_if_is_applied_to_the_full_map_and_lo_candidates() -> Result<()> {
        let catalog = catalog()?;
        let mut state = scan(json!([interval(70_000_000,12_000_000_000)]));
        let limits = [100_000_000,3_500_000_000];
        state["hardware_profile"] = json!({"mixer_if_range_hz":limits});
        let info = descriptor(&catalog,&state)?;
        assert_eq!(info["unapplied_rf_ranges"],json!([]));
        let range = [9_050_000_000,9_095_000_000];
        let candidates = catalog.candidate_plls(range,limits)?;
        assert!(!candidates.is_empty());
        for pll_hz in candidates {
            let bank = LoBank {lo_hz:range[0],hi_hz:range[1],pll_hz};
            assert!(bank.fits(limits)?);
            assert!(!bank.fits([100_000_000,101_000_000])?);
        }
        Ok(())
    }

    #[test]
    fn full_and_cropped_requests_use_the_same_certified_tunings() -> Result<()> {
        let catalog = catalog()?;
        let full = catalog.route(&scan(json!([interval(70_000_000,12_000_000_000)])))?;
        let rx: std::collections::BTreeSet<_> = full.iter().map(|t|t.rx).collect();
        let tx: std::collections::BTreeSet<_> = full.iter().filter_map(Tile::recall_pll).collect();
        assert_eq!((full.len(),rx.len(),tx.len()), (544,543,2));
        for request in [
            json!([interval(70_000_000,70_125_000)]),
            json!([interval(2_501_000_000,2_890_000_000)]),
            json!([interval(5_940_000_000,6_180_000_000)]),
            json!([interval(11_999_875_000,12_000_000_000),interval(110_000_000,180_000_000)]),
        ] {
            let state = scan(request);
            assert!(catalog.route(&state)?.iter().all(|t|
                rx.contains(&t.rx) && t.recall_pll().is_none_or(|pll|tx.contains(&pll))));
            descriptor(&catalog,&state)?;
        }
        let disabled = json!({"lo_hz":100_000_000,"hi_hz":200_000_000,"enabled":false});
        let info = descriptor(&catalog,&scan(json!([
            disabled,interval(70_000_000,12_000_000_000)
        ])))?;
        assert!(info["positions"].as_array().unwrap().iter().all(|tile|tile["rf_row"] == 1));
        Ok(())
    }

    #[test]
    fn updated_antennas_and_next_keep_the_optimized_if() -> Result<()> {
        let catalog = catalog()?;
        let mut state = scan(json!([interval(5_900_000_000,6_250_000_000)]));
        state["scan"]["antenna_bands"] = json!({"2":[[70_000_000,6_010_000_000u64]],
            "3":[[5_000_000_000u64,12_000_000_000u64]]});
        state["scan"]["next_ranges"] = json!([interval(9_000_000_000,9_500_000_000)]);
        let info = descriptor(&catalog,&state)?;
        assert!(info["positions"].as_array().unwrap().iter().all(|visit|
            matches!(visit["antenna"].as_u64(), Some(2 | 3))));
        assert!(info["positions"].as_array().unwrap().iter().any(|visit|
            visit["hold_boundary"] == true && visit["marker_path"] == "mixer"));
        state["scan"]["ranges"] = state["scan"].as_object_mut().unwrap().remove("next_ranges").unwrap();
        let expected = descriptor(&catalog,&state)?;
        assert_eq!(expected["sweep_wire_version"], 1);
        state["scan"]["mixer"]["pll_range_hz"] = json!([2_250_000_000u64,2_490_000_000u64]);
        assert_eq!(descriptor(&catalog,&state)?,expected);
        Ok(())
    }

    #[test]
    fn antenna_gap_preserves_the_usable_ends() -> Result<()> {
        let catalog = catalog()?;
        let mut state = scan(json!([interval(5_900_000_000,6_200_000_000)]));
        state["scan"]["antenna_bands"] = json!({"0":[[70_000_000,5_950_000_000u64]],
            "1":[[6_050_000_000u64,12_000_000_000u64]]});
        let info = descriptor(&catalog,&state)?;
        assert_eq!(info["unapplied_rf_ranges"],json!([[5_950_000_000u64,6_050_000_000u64]]));
        assert!(info["positions"].as_array().unwrap().iter().any(|tile|tile["antenna"]==0));
        assert!(info["positions"].as_array().unwrap().iter().any(|tile|tile["antenna"]==1));
        Ok(())
    }

    #[test]
    fn another_heterodyne_produces_calibratable_profiles() -> Result<()> {
        let catalog = catalog()?;
        let range=[9_050_000_000,9_095_000_000];
        let mut state=scan(json!([interval(range[0],range[1])]));
        let old=catalog.route(&state)?;
        let current=old.iter().find_map(|tile|tile.tx.map(|t|t.pll)).unwrap();
        state["alternative"]=json!({"excluded_tx_pll_hz":current,"excluded_rx_lo_hz":old[0].rx});
        let alternative=catalog.route(&state)?;
        assert!(alternative.iter().all(|tile|tile.recall_pll()!=Some(current)));
        assert_eq!(descriptor(&catalog,&state)?["unapplied_rf_ranges"],json!([]));
        let pll=catalog.candidate_plls(range,RECIPE_IF)?.into_iter().find(|&pll|pll as i64!=current).unwrap();
        let bank=LoBank {lo_hz:range[0],hi_hz:range[1],pll_hz:pll}.validate()?;
        let focused=bank.focused(&state);
        assert!(catalog.compile(&focused,Some(bank),&Bank::new())?.iter()
            .all(|tile|tile.recall_pll()==Some(pll as i64)));
        state=scan(json!([interval(70_000_000,12_000_000_000)]));
        let selected=catalog.compile(&state,Some(bank),&Bank::new())?;
        let rx=selected.iter().map(|t|(t.rx,(t.rx,[0;16]))).collect();
        let tx=selected.iter().filter_map(Tile::recall_pll)
            .map(|p|(p as u64,(p as u64,[0;16]))).collect();
        let (_,info)=encode(&selected,&rx,&tx,[2_400_000_000,2_450_000_000],&state,0)?;
        assert_eq!(info["unapplied_rf_ranges"],json!([]));
        let mut affected=0;
        for tile in info["positions"].as_array().unwrap() {
            if tile["rf_ranges"].as_array().unwrap().iter().any(|entry|
                entry[0].as_u64().unwrap() < range[1] && entry[1].as_u64().unwrap() > range[0]) {
                assert_eq!(tile["tx_pll_hz"],pll);
                affected+=1;
            }
        }
        assert!(affected>0);
        Ok(())
    }
}
