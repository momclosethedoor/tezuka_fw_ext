use super::*;
use std::collections::BTreeSet;

pub(super) type Bank = BTreeMap<u64, (u64, [u8; 16])>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogAction {
    Load,
    Recalibrate,
}

#[derive(Clone, Default)]
pub(super) struct Cache {
    snapshot: Vec<String>,
    rx: Bank,
    tx: Bank,
    optimized: Option<generated::OptimizedCatalog>,
    lo_banks: BTreeMap<generated::LoBank,fastlock_defaults::BankFile>,
    selected_lo: Option<generated::LoBank>,
    core: Vec<generated::Tile>,
    grid: Vec<generated::Tile>,
    bands: Value,
    mixer: Value,
    keep_rx: BTreeSet<u64>,
    keep_tx: BTreeSet<u64>,
    compiled: Option<CompiledPlan>,
    fixed_profiles: bool,
    bank_ready: bool,
    session_bank: Option<fastlock_defaults::BankFile>,
    imported_base: Option<(String,fastlock_defaults::BankFile)>,
}

#[derive(Clone)]
struct CompiledPlan {
    key: Value,
    bytes: Vec<u8>,
    descriptor: Value,
    restore: [u64; 2],
}

fn snapshot() -> Result<Vec<String>> {
    ["in_voltage_sampling_frequency", "in_voltage_rf_bandwidth", "in_voltage0_rf_port_select",
        "out_voltage_rf_bandwidth", "out_voltage_sampling_frequency", "out_voltage0_rf_port_select"]
        .into_iter().map(attr).collect()
}

fn restore_frequencies() -> Result<[u64; 2]> {
    Ok([attr("out_altvoltage0_RX_LO_frequency")?.parse()?,
         attr("out_altvoltage1_TX_LO_frequency")?.parse()?])
}

fn calibrate(
    keys: &BTreeSet<u64>,
    cache: &Bank,
    prefix: &str,
    old: u64,
    stop: &AtomicBool,
    mut profile_ready: impl FnMut(),
) -> Result<(Bank, usize)> {
    let frequency = format!("{prefix}_frequency");
    complete_profiles(keys,cache,stop,|requested| {
        let hz = set_attr(&frequency, requested)?.parse::<u64>()?;
        ensure!(hz.abs_diff(requested) <= 10,"{prefix} frequency readback {hz} for {requested}");
        std::thread::sleep(Duration::from_millis(100));
        for suffix in ["store", "save"] {
            fs::write(Path::new(PHY).join(format!("{prefix}_fastlock_{suffix}")), "0")?;
        }
        let raw = attr(&format!("{prefix}_fastlock_save"))?;
        let mut fields = raw.split_whitespace();
        ensure!(fields.next() == Some("0"), "unexpected fastlock slot");
        let bytes = fields.next().context("missing fastlock data")?.split(',')
            .map(str::parse::<u8>).collect::<Result<Vec<_>, _>>()?;
        ensure!(fields.next().is_none(), "invalid fastlock data");
        let profile = (hz, bytes.try_into().map_err(|_| anyhow!("fastlock width"))?);
        profile_ready();
        Ok(profile)
    },||{
        let restored = set_attr(&frequency, old)?.parse::<u64>()?;
        ensure!(restored.abs_diff(old) <= 10, "{prefix} restore mismatch");
        Ok(())
    })
}

fn complete_profiles(keys: &BTreeSet<u64>, cache: &Bank, stop: &AtomicBool,
    mut tune: impl FnMut(u64) -> Result<(u64,[u8;16])>,
    restore: impl FnOnce() -> Result<()>) -> Result<(Bank,usize)>
{
    let mut result = Bank::new();
    let mut attempted = 0;
    let prepared = (|| -> Result<()> {
        for &requested in keys {
            ensure!(
                !stop.load(Ordering::Acquire) && !STOP_RUNTIME.load(Ordering::Acquire),
                "preparation cancelled"
            );
            let profile = if let Some(&hit) = cache.get(&requested) {
                hit
            } else {
                attempted += 1;
                tune(requested)?
            };
            result.insert(requested, profile);
        }
        Ok(())
    })();
    if attempted > 0 {
        restore()?;
    }
    prepared?;
    Ok((result, attempted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_missing_keys_are_calibrated_and_the_result_reuses_them() -> Result<()> {
        let mut requests = Vec::new();
        let keys = BTreeSet::from([70_000_000,80_000_000,90_000_000]);
        let cache = Bank::from([(70_000_000,(70_000_000,[1;16])),
            (90_000_000,(90_000_000,[3;16]))]);
        let (updated,count) = complete_profiles(&keys,&cache,&AtomicBool::new(false),
            |hz| { requests.push(hz); Ok((hz,[2;16])) },||Ok(()))?;
        assert_eq!(requests,[80_000_000]);
        assert_eq!(count,1);
        assert_eq!(updated[&70_000_000],cache[&70_000_000]);
        assert_eq!(complete_profiles(&keys,&updated,&AtomicBool::new(false),
            |_|panic!("cached profile was tuned"),||panic!("untouched radio was restored"))?.1,0);
        Ok(())
    }

    #[test]
    fn a_failed_calibration_restores_the_original_frequency() {
        let restored = std::cell::Cell::new(false);
        let result = complete_profiles(&BTreeSet::from([70_000_000]),&Bank::new(),&AtomicBool::new(false),
            |_|bail!("fixture tuning error"),||{restored.set(true);Ok(())});
        assert!(result.is_err() && restored.get());
    }
}

impl Cache {
    pub fn lo_status(&self) -> Value {
        let multiplier = generated::environment().map_or(2, |(_,multiplier)|multiplier);
        json!({"selected":self.selected_lo,"banks":self.lo_banks.iter().map(|(key,bank)|
            json!({"bank":key,"saved":false,"rx_profiles":bank.rx.len(),"tx_profiles":bank.tx.len(),
                "mixer_lo_hz":(key.pll_hz as i64+mixer_math::OFFSET)*multiplier}))
            .collect::<Vec<_>>()})
    }

    pub fn lo_candidates(&self, state: &Value, range: [u64;2]) -> Result<Value> {
        let catalog = self.optimized.as_ref().context("optimized catalog unavailable")?;
        let (_,multiplier) = generated::environment()?;
        let mut candidates = Vec::new();
        for pll_hz in catalog.candidate_plls(range,generated::mixer_if(state)?)? {
            let key = generated::LoBank {lo_hz:range[0],hi_hz:range[1],pll_hz}.validate()?;
            if let Ok(tiles) = catalog.compile(&key.focused(state),Some(key),&self.rx) {
                let (rx,tx) = profile_keys(&tiles);
                candidates.push(json!({"bank":key,
                    "mixer_lo_hz":(key.pll_hz as i64+mixer_math::OFFSET)*multiplier,
                    "rx_needed":rx.iter().filter(|key|!self.rx.contains_key(key)).count(),
                    "tx_needed":tx.iter().filter(|key|!self.tx.contains_key(key)).count()}));
            }
        }
        candidates.sort_by_key(|item| (item["tx_needed"].as_u64().unwrap(),item["rx_needed"].as_u64().unwrap()));
        Ok(json!({"rf_hz":range,"options":candidates}))
    }

    pub fn calibrate_lo(&mut self, state: &Value, shared: &Shared, key: generated::LoBank) -> Result<()> {
        let key = key.validate()?;
        ensure!(key.fits(generated::mixer_if(state)?)?, "mixer bank falls outside the useful IF range");
        let signature = snapshot()?;
        ensure!(self.bank_ready && self.snapshot == signature,
            "prepare the default fastlock bank from settings first");
        let catalog = self.optimized.as_ref().context("optimized catalog unavailable")?;
        let focused = key.focused(state);
        let tiles = catalog.compile(&focused,Some(key),&self.rx)?;
        let (rx,tx) = profile_keys(&tiles);
        ensure!(tx.len()==1 && tx.contains(&key.pll_hz),"mixer bank has no useful visits");
        if self.lo_banks.get(&key).is_some_and(|bank|
            rx.iter().all(|f|bank.rx.contains_key(f)) && tx.iter().all(|f|bank.tx.contains_key(f))) {
            return Ok(());
        }
        let mut work = self.clone();
        let (_,_) = work.prepare_tiles(&focused,shared,tiles,None,Instant::now(),cpu_ns()?,true)?;
        ensure!(signature == snapshot()? && !shared.switch.load(Ordering::Acquire),
            "radio changed during mixer bank preparation");
        let conditions = fastlock_defaults::Conditions::read(signature)?;
        let bank = fastlock_defaults::BankFile::new(conditions,
            rx.iter().map(|key|(*key,work.rx[key])).collect(),
            tx.iter().map(|key|(*key,work.tx[key])).collect())?;
        work.lo_banks.insert(key,bank);
        *self = work;
        Ok(())
    }

    pub fn select_lo(&mut self, key: Option<generated::LoBank>) -> Result<()> {
        if let Some(key) = key {
            let bank = self.lo_banks.get(&key).context("calibrate the mixer bank first")?;
            ensure!(bank.compatible(&fastlock_defaults::Conditions::read(snapshot()?)?),
                "mixer bank does not match the radio");
            self.rx.extend(bank.rx.clone());
            self.tx.extend(bank.tx.clone());
        }
        self.selected_lo = key;
        self.compiled = None;
        Ok(())
    }

    pub fn delete_lo(&mut self, key: generated::LoBank) {
        self.lo_banks.remove(&key);
        if self.selected_lo == Some(key) {
            self.selected_lo = None;
            self.compiled = None;
        }
    }

    pub fn session_status(&self) -> Value {
        self.session_bank.as_ref().map_or_else(||json!({"state":"none"}), |bank|
            json!({"state":"ready","rx_profiles":bank.rx.len(),"tx_profiles":bank.tx.len()}))
    }

    pub fn export(&self, scope: Option<generated::LoBank>) -> Result<fastlock_defaults::Transfer> {
        let bank = match scope {
            Some(key) => self.lo_banks.get(&key),
            None => self.session_bank.as_ref(),
        }.context("calibrate the requested bank first")?;
        bank.transfer(scope)
    }

    pub fn import(&mut self, state: &Value, config: &fastlock_defaults::Config,
                  transfer: &fastlock_defaults::Transfer) -> Result<Option<Value>> {
        let catalog = self.optimized.as_ref().context("optimized catalog unavailable")?;
        let (bank,current) = validate_bank(state,catalog,transfer)?;
        let digest = transfer.calibration.digest();
        if let Some(key) = transfer.scope {
            ensure!(self.bank_ready && snapshot()? == self.snapshot,
                "load the default calibration before applying a mixer bank");
            self.rx.extend(bank.rx.clone());
            self.tx.extend(bank.tx.clone());
            self.lo_banks.insert(key,bank.clone());
            self.selected_lo = Some(key);
            self.compiled = None;
            return Ok(None);
        }
        self.snapshot = snapshot()?;
        self.rx = bank.rx.clone();
        self.tx = bank.tx.clone();
        self.bank_ready = true;
        self.imported_base = Some((digest.into(),bank.clone()));
        self.selected_lo = None;
        self.session_bank = None;
        self.compiled = None;
        Ok(Some(user_status(bank,config,&current,digest)))
    }

    pub fn use_factory(&mut self) {
        self.imported_base = None;
        self.selected_lo = None;
        self.session_bank = None;
        self.bank_ready = false;
        self.rx.clear();
        self.tx.clear();
        self.compiled = None;
    }

    fn fixed_profiles_ready(&self) -> Result<bool> {
        Ok(self.fixed_profiles && snapshot()? == self.snapshot
            && self.keep_rx.iter().all(|key| self.rx.contains_key(key))
            && self.keep_tx.iter().all(|key| self.tx.contains_key(key)))
    }

    pub fn catalog(&self, state: &Value, shared: &Shared,
                   config: Option<&fastlock_defaults::Config>,
                   action: CatalogAction) -> Result<(Self, Value)> {
        let start = Instant::now();
        let cpu_start = cpu_ns()?;
        let bands = parse_antenna_bands(&state["scan"]["antenna_bands"])?;
        let [scan_min,scan_max] = generated::scan_rf_bounds()?;
        let mut intervals: Vec<_> = bands.values().flatten()
            .map(|r| [r[0].max(scan_min), r[1].min(scan_max)]).filter(|r| r[0]<r[1]).collect();
        intervals.sort_unstable();
        let mut union: Vec<[u64; 2]> = Vec::new();
        for r in intervals {
            if let Some(last) = union.last_mut() && last[1] >= r[0] {
                last[1] = last[1].max(r[1]);
            } else { union.push(r); }
        }
        ensure!(!union.is_empty(), "antenna catalog outside receiver limits");
        let fixed_profiles = state["grid_27"] == true && state["pl_timing_only"] != true;
        let mut full = state.clone();
        full["alternative"] = Value::Null;
        full["scan"].as_object_mut().unwrap().remove("recalibrate");
        let profile_ranges = if fixed_profiles { vec![[scan_min, scan_max]] } else { union.clone() };
        if config.is_none() && fixed_profiles && self.fixed_profiles {
            ensure!(self.fixed_profiles_ready()? && self.mixer == full["scan"]["mixer"],
                "antenna update requires the calibrated RF profile bank");
            let mut next = self.clone();
            next.bands = full["scan"]["antenna_bands"].clone();
            next.compiled = None;
            let mut info = state["catalog"].clone();
            info["rf_intervals_hz"] = json!(union);
            info["profile_bounds_hz"] = json!(profile_ranges);
            info["preparation"] = json!({"planner_version":2,"math_us":start.elapsed().as_micros() as u64,
                "prepare_us":0,"worker_cpu_ns":cpu_ns()?.saturating_sub(cpu_start),
                "rx_calibrated":0,"tx_calibrated":0,"rx_cached":next.keep_rx.len(),"tx_cached":next.keep_tx.len(),
                "rx_required":next.keep_rx.len(),"tx_required":next.keep_tx.len(),
                "rx_catalog_count":next.keep_rx.len(),"profile_bank_reused":true});
            return Ok((next,info));
        }
        full["scan"]["ranges"] = json!(profile_ranges.iter().map(|r|json!({"lo_hz":r[0],"hi_hz":r[1],"enabled":true})).collect::<Vec<_>>());
        if fixed_profiles {
            generated::fixed_profile_request(&mut full)?;
        }
        let optimized = if config.is_some() {
            ensure!(fixed_profiles && full["xtg1_wait_ticks"].is_number(),
                "default fastlock requires the managed optimized catalog");
            Some(generated::optimized_catalog()?)
        } else {
            None
        };
        let (core,grid,tiles) = if let Some(optimized) = &optimized {
            (Vec::new(),Vec::new(),optimized.profiles().to_vec())
        } else {
            let core = generated::core_tiles(&full)?;
            let grid = if full["grid_27"] == true {
                generated::working_grid(&full, &core)?
            } else {
                Vec::new()
            };
            let tiles = generated::catalog_profiles(&full, &core, &grid)?;
            (core,grid,tiles)
        };
        let primary_tiles = optimized.as_ref().map_or_else(||core.len(), |plan|plan.profiles().len());
        let mut cache = Self {
            snapshot: self.snapshot.clone(),
            rx: self.rx.clone(),
            tx: self.tx.clone(),
            fixed_profiles,
            optimized,
            ..Self::default()
        };
        let (preparation, default_status) = if let Some(config) = config {
            let (rx, tx) = profile_keys(tiles.iter());
            if action != CatalogAction::Load {
                cache.rx.clear();
                cache.tx.clear();
                let signature = snapshot()?;
                let (_, desc) = cache.prepare_tiles(&full,shared,tiles,None,start,cpu_start,true)?;
                ensure!(!shared.switch.load(Ordering::Acquire) && signature==snapshot()?,
                    "radio changed during fastlock calibration");
                let conditions = fastlock_defaults::Conditions::read(signature)?;
                let bank = fastlock_defaults::BankFile::new(conditions,cache.rx.clone(),cache.tx.clone())?;
                cache.session_bank = Some(bank);
                cache.bank_ready = true;
                let status = state["default_fastlock"].clone();
                (desc["preparation"].clone(),status)
            } else {
                cache.rx.clear();
                cache.tx.clear();
                let loaded = (|| -> Result<_> {
                    cache.snapshot = snapshot()?;
                    let current = fastlock_defaults::Conditions::read(cache.snapshot.clone())?;
                    let bank = config.load_factory();
                    Ok((current,bank))
                })();
                let status = match loaded {
                    Ok((current, fastlock_defaults::Loaded {bank,source,mut warnings})) => {
                        if let Some((digest,bank)) = &self.imported_base
                            && bank.compatible(&current) && has_profiles(bank,&rx,&tx)
                        {
                            cache.rx = bank.rx.clone();
                            cache.tx = bank.tx.clone();
                            cache.imported_base = self.imported_base.clone();
                            cache.bank_ready = true;
                            user_status(bank,config,&current,digest)
                        } else if let Some(bank) = bank {
                            let missing_rx = rx.iter().filter(|key| !bank.rx.contains_key(*key)).count();
                            let missing_tx = tx.iter().filter(|key| !bank.tx.contains_key(*key)).count();
                            if missing_rx+missing_tx>0 {
                                warnings.push(json!({"code":"profiles_missing","rx":missing_rx,"tx":missing_tx}));
                            }
                            cache.bank_ready = bank.compatible(&current);
                            let state = if !cache.bank_ready {"incompatible"}
                                else if missing_rx+missing_tx>0 {"partial"} else {"ready"};
                            let mut status = bank.status(config,&current,state,warnings);
                            status["source"] = json!(source);
                            if cache.bank_ready {
                                cache.rx = bank.rx;
                                cache.tx = bank.tx;
                            }
                            status
                        } else if warnings.is_empty() {
                            json!({"state":"missing","warnings":[{"code":"bank_missing"}]})
                        } else {
                            json!({"state":"unavailable","warnings":warnings})
                        }
                    }
                    Err(error) => json!({"state":"unavailable","warnings":[
                        {"code":"bank_unavailable","detail":format!("{error:#}")}]}),
                };
                if let Some(bank) = &self.session_bank
                    && has_profiles(bank,&rx,&tx)
                    && fastlock_defaults::Conditions::read(cache.snapshot.clone())
                        .is_ok_and(|current|bank.compatible(&current)) {
                    cache.bank_ready = true;
                    cache.rx = bank.rx.clone();
                    cache.tx = bank.tx.clone();
                    cache.session_bank = Some(bank.clone());
                }
                cache.rx.retain(|key,_|rx.contains(key));
                cache.tx.retain(|key,_|tx.contains(key));
                if self.bank_ready && cache.bank_ready && self.snapshot == cache.snapshot {
                    for (&key,&profile) in &self.rx { cache.rx.entry(key).or_insert(profile); }
                    for (&key,&profile) in &self.tx { cache.tx.entry(key).or_insert(profile); }
                }
                let preparation = json!({"planner_version":2,"math_us":start.elapsed().as_micros() as u64,
                    "prepare_us":0,"rx_calibrated":0,"tx_calibrated":0,
                    "rx_required":rx.len(),"tx_required":tx.len(),"rx_catalog_count":cache.rx.len(),
                    "rx_cached":rx.iter().filter(|key|cache.rx.contains_key(key)).count(),
                    "tx_cached":tx.iter().filter(|key|cache.tx.contains_key(key)).count(),
                    "profile_bank_reused":cache.bank_ready});
                (preparation,status)
            }
        } else {
            let (_, desc) = cache.prepare_tiles(&full,shared,tiles,None,start,cpu_start,true)?;
            (desc["preparation"].clone(),Value::Null)
        };
        if config.is_some() && let Ok(current) = fastlock_defaults::Conditions::read(cache.snapshot.clone()) {
            cache.lo_banks.extend(self.lo_banks.iter().filter(|(_,bank)| bank.compatible(&current))
                .map(|(key,value)|(*key,value.clone())));
            let limits = generated::mixer_if(state)?;
            if self.selected_lo.is_some_and(|key|cache.lo_banks.contains_key(&key)
                && key.fits(limits).unwrap_or(false)) {
                cache.select_lo(self.selected_lo)?;
            }
        }
        cache.core = core;
        cache.grid = grid;
        cache.bands = state["scan"]["antenna_bands"].clone();
        cache.mixer = full["scan"]["mixer"].clone();
        cache.keep_rx = cache.rx.keys().copied().collect();
        cache.keep_tx = cache.tx.keys().copied().collect();
        let info = json!({"rf_intervals_hz":union,"profile_bounds_hz":profile_ranges,"primary_tiles":primary_tiles,
            "preparation":preparation,"default_fastlock":default_status,
            "rx_bandwidth_hz":attr("in_voltage_rf_bandwidth")?.parse::<u64>()?,
            "tx_powerdown":attr("out_altvoltage1_TX_LO_powerdown")?.parse::<u32>()?});
        Ok((cache,info))
    }

    fn tiles(&self, pending: &Value) -> Result<Vec<generated::Tile>> {
        if let Some(optimized) = &self.optimized {
            // Opt-in RAM bench only. Translate a single direct scan grid by
            // moving its endpoints, keeping the channel and DDC target fixed.
            if std::env::var_os("GOOFY_FIELD_GRID_BENCH").is_some()
                && self.selected_lo.is_none() && pending["alternative"].is_null()
                && pending["scan"]["next_ranges"].is_null()
                && pending["scan"]["ranges"].as_array().is_some_and(|rs|
                    rs.len()==1 && rs[0]["path"]=="direct" && rs[0]["enabled"]==true
                    && rs[0]["tx_slot"].is_null() && rs[0]["hi_hz"].as_u64().is_some_and(|hi|
                        hi<=6_000_000_000 && rs[0]["lo_hz"].as_u64().is_some_and(|lo|
                            (300_000_000..=600_000_000).contains(&hi.saturating_sub(lo))))) {
                let rows=generated::tiles(pending)?;
                ensure!(rows.iter().all(|r|r.tx.is_none()),"FIELD grid experiment requires direct RX");
                return Ok(rows);
            }
            let mut visits = optimized.compile(pending,self.selected_lo,&self.rx)?;
            // NEXT shares a physical TX bank with the current page. Leave
            // paired pages and explicitly selected LO windows pinned.
            if self.selected_lo.is_none() && pending["scan"]["next_ranges"].is_null()
                && pending["pl_timing_only"] != true && std::env::var("GOOFY_SPUR_V2").as_deref()!=Ok("0")
            {
                generated::products::optimize(&mut visits,pending)?;
            }
            return Ok(visits);
        }
        if let Some(tiles) = generated::spur_tiles(pending)? {
            return Ok(tiles);
        }
        let scan = &pending["scan"];
        let ranges = scan["ranges"].as_array().ok_or_else(|| anyhow!("ranges"))?;
        ensure!(ranges.iter().filter(|r| r["enabled"]==true).all(|r| r["tx_slot"].is_null()),
                "v2 selects TX from RF");
        if self.fixed_profiles {
            let (threshold, _) = generated::environment()?;
            let fixed_routes = ranges.iter().filter(|r| r["enabled"] == true).all(|r| {
                match r["path"].as_str().unwrap_or("auto") {
                    "direct" => r["hi_hz"].as_u64().is_some_and(|hz| hz <= threshold),
                    "mixer" => r["lo_hz"].as_u64().is_some_and(|hz| hz >= threshold),
                    _ => true,
                }
            });
            if pending["alternative"].is_null() && self.mixer == scan["mixer"] && fixed_routes
                && scan["bench_overlap_hz"].is_null() && pending["grid_27"] == true {
                return generated::retarget_fixed_catalog(pending, &self.grid, &self.rx, &self.tx);
            }
            return generated::tiles(pending);
        }
        let same_routes = self.bands == scan["antenna_bands"] && self.mixer == scan["mixer"]
            && ranges.iter().all(|r| r["path"].is_null() || r["path"]=="auto");
        let catalog = !self.core.is_empty() && pending["alternative"].is_null();
        let warm = catalog && !self.grid.is_empty() && pending["grid_27"] == true
            && scan["bench_overlap_hz"].is_null() && scan["recalibrate"] != true
            && snapshot()? == self.snapshot;
        if warm && !same_routes {
            return generated::retarget_catalog(pending, &self.bands, &self.grid, &self.rx, &self.tx);
        }
        if catalog && same_routes {
            let mut subset = Vec::new();
            for (row,r) in ranges.iter().enumerate().filter(|(_,r)|r["enabled"]==true) {
                let lo = r["lo_hz"].as_u64().ok_or_else(||anyhow!("range start"))?;
                let hi = r["hi_hz"].as_u64().ok_or_else(||anyhow!("range end"))?;
                let mut cursor = lo;
                for t in &self.core {
                    let a = lo.max(t.rf[0]);
                    let b = hi.min(t.rf[1]);
                    if a >= b {continue}
                    ensure!(a == cursor,"uncovered RF [{cursor},{a})");
                    let mut clipped = t.clone();
                    clipped.rf = [a,b];
                    clipped.rf_row = row;
                    subset.push(clipped);
                    cursor = b;
                }
                ensure!(cursor == hi,"uncovered RF [{cursor},{hi})");
            }
            if warm {
                return generated::catalog_subset(pending, &subset, &self.grid, &self.rx, &self.tx);
            }
            generated::executable_tiles(pending,&subset)
        } else { generated::tiles(pending) }
    }

    pub fn prepare(&mut self, pending: &Value, shared: &Shared) -> Result<(Vec<u8>, Value)> {
        if self.optimized.is_some() {
            ensure!(self.bank_ready && snapshot()?==self.snapshot && pending["scan"]["recalibrate"] != true,
                "fastlock bank requires calibration from settings");
        }
        let refreshed;
        let pending = if self.optimized.is_none() && self.fixed_profiles
            && (pending["scan"]["recalibrate"] == true || !self.fixed_profiles_ready()?) {
            let (next, _) = Self::default().catalog(pending, shared,None,CatalogAction::Load)?;
            *self = next;
            refreshed = {
                let mut state = pending.clone();
                state["scan"].as_object_mut().unwrap().remove("recalibrate");
                state
            };
            &refreshed
        } else {
            pending
        };
        let start = Instant::now();
        let cpu_start = cpu_ns()?;
        let memoize = pending["alternative"].is_null() && pending["scan"]["recalibrate"] != true
            && pending["scan"].get("next_ranges").is_none();
        let mut plan_settings = pending["scan"].clone();
        // Only the immutable RF rows are cached. FIELD flags/NCO are applied
        // to a private copy later. Accumulation and VIEW belong to RunControl.
        for key in ["gain_db","field_targets","k","hold_k","roi","view_bins","view_delivery","detector_overview","single_view"] {
            plan_settings.as_object_mut().unwrap().remove(key);
        }
        let key = json!([plan_settings,pending["hardware_profile"]["mixer_if_range_hz"],
            pending["grid_27"],pending["pl_timing_only"],
            pending["xtg1_wait_ticks"],pending["catalog_policy"],pending["route"]["antenna"]]);
        if memoize && let Some(cached)=&self.compiled && cached.key==key && snapshot()?==self.snapshot
            && restore_frequencies()?==cached.restore && attr("out_altvoltage1_TX_LO_powerdown")? == "1" {
            ensure!(!shared.switch.load(Ordering::Acquire),"preparation cancelled");
            let mut bytes=cached.bytes.clone();
            let version=int(pending,"map_version",1,0x7fff_fffe)? as u32;
            put(&mut bytes,16,version);
            put(&mut bytes,20,version+1);
            let mut desc=cached.descriptor.clone();
            let p=&mut desc["preparation"];
            p["math_us"]=json!(0);
            p["prepare_us"]=json!(start.elapsed().as_micros() as u64);
            p["worker_cpu_ns"]=json!(cpu_ns()?.saturating_sub(cpu_start));
            p["rx_calibrated"]=json!(0);
            p["tx_calibrated"]=json!(0);
            p["rx_cached"]=p["rx_required"].clone();
            p["tx_cached"]=p["tx_required"].clone();
            p["cache_invalidation"]=Value::Null;
            p["compiled_cache_hit"]=json!(true);
            return Ok((bytes,desc));
        }
        let tiles = self.tiles(pending)?;
        let next = if let Some(ranges) = pending["scan"].get("next_ranges") {
            ensure!(pending["xtg1_wait_ticks"].is_number() && pending["grid_27"] == true
                && pending["pl_timing_only"] != true && pending["alternative"].is_null(),
                "NEXT requires managed 27/9 RF scan");
            let mut state = pending.clone();
            state["scan"]["ranges"] = ranges.clone();
            state["scan"].as_object_mut().unwrap().remove("next_ranges");
            state["map_version"] = json!(int(pending,"map_version",1,0x7fff_fffd)?+1);
            let mut following = if let Some(catalog) = &self.optimized {
                catalog.compile(&state,self.selected_lo,&self.rx)?
            } else {self.tiles(&state)?};
            generated::next_route(tiles.last().ok_or_else(||anyhow!("empty active map"))?,
                following.first_mut().ok_or_else(||anyhow!("empty NEXT map"))?);
            Some((state, following))
        } else {None};
        let (bytes,desc)=self.prepare_tiles(pending,shared,tiles,next,start,cpu_start,false)?;
        if memoize {
            self.compiled=Some(CompiledPlan{key,bytes:bytes.clone(),descriptor:desc.clone(),
                restore:restore_frequencies()?});
        }
        Ok((bytes,desc))
    }

    fn prepare_tiles(&mut self, pending: &Value, shared: &Shared, tiles: Vec<generated::Tile>,
                     next: Option<(Value, Vec<generated::Tile>)>,
                     start: Instant, cpu_start: u64, catalog_only: bool) -> Result<(Vec<u8>, Value)> {
        let stop = &shared.switch;
        if !catalog_only && pending["pl_timing_only"] != true && pending["xtg1_wait_ticks"].is_null()
            && tiles.iter().any(|t| t.tx.is_some()) && tiles.iter().any(|t| t.tx.is_none()) {
            let requested = pending["scan"]["ranges"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["enabled"] == true)
                .map(|r| [r["lo_hz"].clone(), r["hi_hz"].clone()])
                .collect::<Vec<_>>();
            bail!(
                "row99 cannot gate TX per visit within one active map; unapplied RF intervals {requested:?}"
            );
        }
        let (rx_keys,tx_keys) = profile_keys(tiles.iter().chain(next.iter().flat_map(|(_,tiles)| tiles)));
        ensure!(
            tiles.len() <= 65535 && rx_keys.len() <= 65535 && (catalog_only || tx_keys.len() <= 8),
            "row99 needs {} visits, {} RX and {} TX; capacities 65535/65535/8",
            tiles.len(),
            rx_keys.len(),
            tx_keys.len()
        );
        let math_us = start.elapsed().as_micros() as u64;
        let now = Instant::now();
        let snapshot = snapshot()?;
        let invalidation = if pending["scan"]["recalibrate"] == true {
            Some("requested")
        } else if !self.snapshot.is_empty() && snapshot != self.snapshot {
            Some("radio_configuration")
        } else {
            None
        };
        if self.snapshot.is_empty() || invalidation.is_some() {
            self.snapshot = snapshot;
            self.rx.clear();
            self.tx.clear();
            self.compiled=None;
        }
        let restore = restore_frequencies()?;
        ensure!(
            attr("out_altvoltage1_TX_LO_powerdown")? == "1",
            "TX active before preparation"
        );
        let rx_missing = rx_keys.iter().filter(|key| !self.rx.contains_key(*key)).count();
        let tx_missing = tx_keys.iter().filter(|key| !self.tx.contains_key(*key)).count();
        if rx_missing+tx_missing>0 {
            let mut inbox = shared.inbox.lock().unwrap();
            inbox.phase = "calibrating";
            inbox.operation = json!({"kind":"calibration","profiles_done":0,
                "profiles_total":rx_missing+tx_missing});
        }
        let mut profiles_done = 0;
        let mut profile_ready = || {
            profiles_done += 1;
            shared.inbox.lock().unwrap().operation["profiles_done"] = json!(profiles_done);
        };
        let (rx, rx_cold) = calibrate(
            &rx_keys,
            &self.rx,
            "out_altvoltage0_RX_LO",
            restore[0],
            stop,
            &mut profile_ready,
        )?;
        let (tx, tx_cold) = calibrate(
            &tx_keys,
            &self.tx,
            "out_altvoltage1_TX_LO",
            restore[1],
            stop,
            &mut profile_ready,
        )?;
        let prepare_us = now.elapsed().as_micros() as u64;
        let compile = Instant::now();
        let (mut bytes, mut desc) = if catalog_only {
            (Vec::new(),json!({}))
        } else {
            generated::encode(&tiles, &rx, &tx, restore, pending,
                next.as_ref().map_or(0,|(_,tiles)|tiles.len()))?
        };
        if let Some((state, following)) = next {
            ensure!(!tx.is_empty(), "managed NEXT requires a shared TX bank");
            let (staged, mut next_desc) = generated::encode(&following,&rx,&tx,restore,&state,tiles.len())?;
            if self.optimized.is_some() {
                ensure!(desc["sweep_wire_version"] == 1 && next_desc["sweep_wire_version"] == 1,
                    "NEXT requires both optimized sweep phases in each map");
            }
            let stride=(bytes.len()-200)/3;
            ensure!(bytes.len()==staged.len() && word(&staged,16)==word(&bytes,20)
                && bytes[40..40+stride]==staged[40..40+stride]
                && bytes[64+3*stride..192+3*stride]==staged[64+3*stride..192+3*stride],
                "incompatible NEXT catalog or TX bank");
            put(&mut bytes,12,word(&staged,8));
            bytes[40+2*stride..40+3*stride].copy_from_slice(&staged[40+stride..40+2*stride]);
            next_desc["version"] = state["map_version"].clone();
            desc["prepared_next"] = next_desc;
        }
        let rx_count = if catalog_only {rx.len() as u32} else {word(&bytes,4)};
        if self.optimized.is_none() {
            self.rx.retain(|key,_|self.keep_rx.contains(key));
            self.tx.retain(|key,_|self.keep_tx.contains(key));
        }
        self.rx.extend(rx);
        self.tx.extend(tx);
        desc["preparation"] = json!({"planner_version":2,"math_us":math_us+compile.elapsed().as_micros() as u64,
            "prepare_us":prepare_us,"worker_cpu_ns":cpu_ns()?.saturating_sub(cpu_start),
            "rss_kib":fs::read_to_string("/proc/self/status")?.lines().find_map(|l|
                l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok()),
            "rx_calibrated":rx_cold,"tx_calibrated":tx_cold,"rx_catalog_count":rx_count,
            "rx_required":rx_keys.len(),"rx_cached":rx_keys.len()-rx_cold,
            "tx_required":tx_keys.len(),"tx_cached":tx_keys.len()-tx_cold,
            "cache_invalidation":invalidation,"compiled_cache_hit":false});
        Ok((bytes, desc))
    }
}

fn has_profiles(bank: &fastlock_defaults::BankFile, rx: &BTreeSet<u64>, tx: &BTreeSet<u64>) -> bool {
    rx.iter().all(|key|bank.rx.contains_key(key)) && tx.iter().all(|key|bank.tx.contains_key(key))
}

fn user_status(bank: &fastlock_defaults::BankFile, config: &fastlock_defaults::Config,
               current: &fastlock_defaults::Conditions, digest: &str) -> Value {
    let mut status = bank.status(config,current,"ready",Vec::new());
    status["source"] = json!("host");
    status["sha256"] = json!(digest);
    status
}

fn validate_bank<'a>(state: &Value, catalog: &generated::OptimizedCatalog,
                     transfer: &'a fastlock_defaults::Transfer)
    -> Result<(&'a fastlock_defaults::BankFile,fastlock_defaults::Conditions)>
{
    let bank = transfer.calibration.verified()?;
    let current = fastlock_defaults::Conditions::read(snapshot()?)?;
    ensure!(bank.compatible(&current),"fastlock bank does not match the radio configuration");
    let (rx,tx) = if let Some(key) = transfer.scope {
        key.validate()?;
        ensure!(key.fits(generated::mixer_if(state)?)?,"mixer bank falls outside the useful IF range");
        let mut focused = key.focused(state);
        focused["scan"]["antenna_bands"] = state["catalog_antennas"].clone();
        let tiles = catalog.compile(&focused,Some(key),&bank.rx)?;
        let (rx,tx) = profile_keys(&tiles);
        ensure!(tx.len() == 1 && tx.contains(&key.pll_hz) && bank.tx.len() == 1,
            "mixer bank does not contain its selected PLL");
        (rx,tx)
    } else {
        profile_keys(catalog.profiles())
    };
    ensure!(has_profiles(bank,&rx,&tx),"fastlock bank is missing profiles for the current map");
    Ok((bank,current))
}

pub(super) fn check_transfer(state: &Value, transfer: &fastlock_defaults::Transfer) -> Result<Value> {
    let (bank,_) = validate_bank(state,&generated::optimized_catalog()?,transfer)?;
    Ok(json!({"valid":true,"rx_profiles":bank.rx.len(),"tx_profiles":bank.tx.len(),
        "sha256":transfer.calibration.digest()}))
}

fn profile_keys<'a>(tiles: impl IntoIterator<Item=&'a generated::Tile>) -> (BTreeSet<u64>,BTreeSet<u64>) {
    let mut rx = BTreeSet::new();
    let mut tx = BTreeSet::new();
    for tile in tiles {
        rx.insert(tile.rx);
        tx.extend(tile.recall_pll().map(|pll| pll as u64));
    }
    (rx,tx)
}

fn cpu_ns() -> Result<u64> {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    ensure!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) } == 0,
        "worker CPU clock"
    );
    Ok(t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64)
}
