//! Board-local default bank. Persist only on an explicit settings command.
use super::{attr, calibration::Bank};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FORMAT: u32 = 1;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const PLL_MODULUS: u64 = 8_388_593;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    path: PathBuf,
    temperature_warning_milli_c: u32,
    #[serde(default)]
    factory_seed_path: Option<PathBuf>,
}

pub(super) struct Loaded {
    pub bank: Option<BankFile>,
    pub source: Option<&'static str>,
    pub warnings: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Radio {
    board_id: String,
    kernel: String,
    driver: PathBuf,
    iio: Vec<String>,
    refclk_hz: [u64; 2],
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Conditions {
    radio: Radio,
    temperature_milli_c: Option<i32>,
}

impl Conditions {
    pub(super) fn read(iio: Vec<String>) -> Result<Self> {
        let board_id = fs::read_to_string("/mnt/jffs2/serial.txt").unwrap_or_default().trim().to_owned();
        let clocks = fs::read_to_string("/sys/kernel/debug/clk/clk_summary")?;
        let rate = |name| -> Result<u64> {
            let word = clocks.lines().find_map(|line| {
                let mut fields = line.split_whitespace();
                (fields.next()? == name).then(|| fields.nth(3)).flatten()
            }).context("missing synthesizer reference clock")?;
            Ok(word.parse()?)
        };
        let refclk_hz = [rate("spi0.0-rx_refclk")?, rate("spi0.0-tx_refclk")?];
        ensure!(refclk_hz.iter().all(|hz| (1_000_000..=100_000_000).contains(hz)), "invalid reference clock");
        Ok(Self {
            radio: Radio {
                board_id,
                kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?.trim().to_owned(),
                driver: fs::read_link("/sys/bus/spi/devices/spi0.0/driver")?,
                iio,
                refclk_hz,
            },
            temperature_milli_c: attr("in_temp0_input").ok().and_then(|value| value.parse().ok()),
        })
    }

    fn warnings(&self, current: &Self, threshold: u32) -> Vec<Value> {
        let mut warnings = Vec::new();
        if !self.matches_radio(current) {
            warnings.push(json!({"code":"radio_configuration_changed",
                "driver_changed":self.radio.driver!=current.radio.driver || self.radio.kernel!=current.radio.kernel,
                "iio_changed":self.radio.iio!=current.radio.iio,
                "reference_clock_changed":self.radio.refclk_hz!=current.radio.refclk_hz}));
        }
        match (self.temperature_milli_c, current.temperature_milli_c) {
            (Some(saved), Some(now)) if saved.abs_diff(now) >= threshold => warnings.push(json!({
                "code":"temperature_deviation","delta_milli_c":saved.abs_diff(now),"limit_milli_c":threshold
            })),
            (None, _) | (_, None) => warnings.push(json!({"code":"temperature_unavailable"})),
            _ => {}
        }
        warnings
    }

    fn matches_radio(&self, current: &Self) -> bool {
        let a = &self.radio;
        let b = &current.radio;
        a.kernel == b.kernel && a.driver == b.driver && a.iio == b.iio && a.refclk_hz == b.refclk_hz
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct BankFile {
    format: u32,
    saved_unix_s: u64,
    conditions: Conditions,
    pub rx: Bank,
    pub tx: Bank,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    bank: BankFile,
    sha256: String,
}

fn checksum(data: &BankFile) -> Result<String> {
    let bytes = serde_json::to_vec(data)?;
    Ok(digest(&SHA256, &bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn validate_profiles(bank: &Bank, reference: u64) -> Result<()> {
    for (&requested, &(actual, bytes)) in bank {
        let integer = u64::from(bytes[0]) | (u64::from(bytes[1] & 7) << 8);
        let fraction = u64::from(bytes[2]) | (u64::from(bytes[3]) << 8) | (u64::from(bytes[4] & 127) << 16);
        let rate = (reference * integer + reference * fraction / PLL_MODULUS) >> ((bytes[12] & 15) + 1);
        ensure!((70_000_000..=6_000_000_000).contains(&requested)
            && actual.abs_diff(requested) <= 10 && rate.abs_diff(actual) <= 2,
            "invalid fastlock frequency words for {requested} Hz");
    }
    Ok(())
}

impl BankFile {
    pub(super) fn new(conditions: Conditions, rx: Bank, tx: Bank) -> Result<Self> {
        let bank = Self { format: FORMAT, saved_unix_s: 0, conditions, rx, tx };
        bank.validate()?;
        Ok(bank)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.format==FORMAT && !self.rx.is_empty(), "unsupported or empty fastlock bank");
        let [rx_ref,tx_ref] = self.conditions.radio.refclk_hz;
        ensure!([rx_ref,tx_ref].into_iter().all(|hz| (1_000_000..=100_000_000).contains(&hz)),
            "invalid saved reference clock");
        validate_profiles(&self.rx,rx_ref)?;
        validate_profiles(&self.tx,tx_ref)?;
        Ok(())
    }

    pub(super) fn compatible(&self, current: &Conditions) -> bool {
        self.conditions.matches_radio(current)
    }

    pub(super) fn status(&self, config: &Config, current: &Conditions, status: &str,
                         mut warnings: Vec<Value>) -> Value {
        warnings.extend(self.conditions.warnings(current, config.temperature_warning_milli_c));
        json!({"state":status,"warnings":warnings,"saved_unix_s":self.saved_unix_s,
            "baseline_temperature_milli_c":self.conditions.temperature_milli_c,
            "current_temperature_milli_c":current.temperature_milli_c,
            "temperature_warning_milli_c":config.temperature_warning_milli_c,
            "rx_profiles":self.rx.len(),"tx_profiles":self.tx.len()})
    }
}

impl Config {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(self.path.is_absolute() && self.path.file_name().is_some()
            && self.factory_seed_path.as_ref().is_none_or(|path| path.is_absolute()
                && path != &self.path && path != &self.recovery_path())
            && (1..=100_000).contains(&self.temperature_warning_milli_c), "invalid default fastlock settings");
        Ok(())
    }

    pub(super) fn check_storage(&self) -> Result<()> {
        if self.path.starts_with("/mnt/jffs2") {
            let mounts = fs::read_to_string("/proc/mounts")?;
            ensure!(mounts.lines().any(|line| {
                let mut fields = line.split_whitespace();
                fields.nth(1)==Some("/mnt/jffs2") && fields.next()==Some("jffs2")
            }), "persistent fastlock storage is not mounted");
        }
        Ok(())
    }

    fn recovery_path(&self) -> PathBuf {
        self.path.with_extension("recovery.json")
    }

    pub(super) fn load_for(&self, current: &Conditions, rx: &std::collections::BTreeSet<u64>,
                           tx: &std::collections::BTreeSet<u64>) -> Loaded {
        let score = |bank: &BankFile| (
            bank.compatible(current),
            rx.iter().filter(|key|bank.rx.contains_key(*key)).count()
                + tx.iter().filter(|key|bank.tx.contains_key(*key)).count(),
        );
        let complete = (true,rx.len() + tx.len());
        let storage = self.check_storage();
        let mut warnings = Vec::new();
        if let Err(error) = &storage {
            warnings.push(json!({"code":"bank_unavailable","source":"flash","detail":error.to_string()}));
        }
        let recovery = self.recovery_path();
        let mut selected = None;
        let mut primary_valid = false;
        let mut recovery_sha = None;
        for (source,path) in [
            ("flash",storage.is_ok().then_some(self.path.as_path())),
            ("recovery",storage.is_ok().then_some(recovery.as_path())),
            ("factory",self.factory_seed_path.as_deref()),
        ] {
            let Some(path) = path else { continue };
            match Self::read_bank(path) {
                Ok(Some(bank)) => {
                    if source == "flash" { primary_valid = true; }
                    if source == "recovery" { recovery_sha = checksum(&bank).ok(); }
                    if selected.as_ref().is_none_or(|(_, old)| score(&bank) > score(old)) {
                        selected = Some((source,bank));
                    }
                }
                Ok(None) => {}
                Err(error) => warnings.push(json!({"code":"bank_unavailable","source":source,
                    "detail":format!("{error:#}")})),
            }
        }
        let (source,bank) = selected.unzip();
        if let (Some(source),Some(bank)) = (source,&bank) && score(bank) == complete && storage.is_ok() {
            let repair = if source != "flash" && !primary_valid {
                self.write_default(bank)
            } else if source == "flash" && checksum(bank).ok() != recovery_sha {
                Self::write_checked(&recovery,bank)
            } else {
                Ok(())
            };
            if let Err(error) = repair {
                warnings.push(json!({"code":"bank_recovery_write_failed","detail":format!("{error:#}")}));
            }
        }
        Loaded {bank,source,warnings}
    }

    fn read_bank(path: &Path) -> Result<Option<BankFile>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind()==ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut data = Vec::new();
        file.take(MAX_FILE_BYTES+1).read_to_end(&mut data)?;
        ensure!(data.len() as u64<=MAX_FILE_BYTES,"fastlock bank too large");
        let envelope: Envelope = serde_json::from_slice(&data)?;
        ensure!(checksum(&envelope.bank)?==envelope.sha256,"default fastlock checksum mismatch");
        envelope.bank.validate()?;
        Ok(Some(envelope.bank))
    }

    pub(super) fn save(&self, mut bank: BankFile) -> Result<BankFile> {
        self.check_storage()?;
        bank.saved_unix_s = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        self.write_default(&bank)?;
        Ok(bank)
    }

    fn write_default(&self, bank: &BankFile) -> Result<()> {
        // Write and verify a recovery copy before replacing the primary file.
        Self::write_checked(&self.recovery_path(),bank)?;
        Self::write_checked(&self.path,bank)
    }

    pub(super) fn collect_stale(&self) -> Result<usize> {
        self.check_storage()?;
        let mut removed = 0;
        for dir in [self.path.parent().context("settings directory")?.to_owned(),self.lo_directory()] {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let mut changed = false;
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                if name.to_str().is_some_and(is_temporary_settings_file) && entry.file_type()?.is_file() {
                    fs::remove_file(entry.path())?;
                    changed = true;
                    removed += 1;
                }
            }
            if changed {
                #[cfg(unix)]
                File::open(dir)?.sync_all()?;
            }
        }
        Ok(removed)
    }

    fn lo_directory(&self) -> PathBuf {
        self.path.with_file_name("fastlock-banks")
    }

    pub(super) fn hardware_profile_path(&self) -> PathBuf {
        self.path.with_file_name("hardware-profile.json")
    }

    fn lo_path(&self, key: super::generated::LoBank) -> PathBuf {
        self.lo_directory().join(format!("{}-{}-{}.json",key.lo_hz,key.hi_hz,key.pll_hz))
    }

    pub(super) fn save_lo(&self, key: super::generated::LoBank, bank: BankFile) -> Result<BankFile> {
        self.check_storage()?;
        key.validate()?;
        ensure!(bank.tx.contains_key(&key.pll_hz), "missing mixer bank PLL profile");
        Self::write_bank(&self.lo_path(key), bank)
    }

    pub(super) fn delete_lo(&self, key: super::generated::LoBank) -> Result<()> {
        self.check_storage()?;
        key.validate()?;
        let path = self.lo_path(key);
        match fs::remove_file(&path) {
            Ok(()) => {
                #[cfg(unix)]
                File::open(self.lo_directory())?.sync_all()?;
                Ok(())
            }
            Err(error) if error.kind()==ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn lo_banks(&self, current: &Conditions)
        -> std::collections::BTreeMap<super::generated::LoBank, BankFile>
    {
        let mut banks = std::collections::BTreeMap::new();
        if self.check_storage().is_err() { return banks; }
        let Ok(entries) = fs::read_dir(self.lo_directory()) else { return banks };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name|name.to_str())
                .and_then(|name|name.strip_suffix(".json")) else { continue };
            let mut fields = name.split('-').map(str::parse::<u64>);
            let (Some(Ok(lo_hz)),Some(Ok(hi_hz)),Some(Ok(pll_hz)),None) =
                (fields.next(),fields.next(),fields.next(),fields.next()) else { continue };
            let key = super::generated::LoBank {lo_hz,hi_hz,pll_hz};
            if key.validate().is_ok() && let Ok(Some(bank)) = Self::read_bank(&path)
                && bank.compatible(current) && bank.tx.contains_key(&key.pll_hz)
            {
                banks.insert(key,bank);
            }
        }
        banks
    }

    fn write_bank(path: &Path, mut bank: BankFile) -> Result<BankFile> {
        bank.saved_unix_s = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        Self::write_checked(path,&bank)?;
        Ok(bank)
    }

    fn write_checked(path: &Path, bank: &BankFile) -> Result<()> {
        bank.validate()?;
        let envelope = Envelope { sha256: checksum(bank)?, bank:bank.clone() };
        write_atomic(path,&serde_json::to_vec(&envelope)?)?;
        let readback = Self::read_bank(path)?.context("saved bank was not found on readback")?;
        ensure!(checksum(&readback)? == envelope.sha256, "fastlock readback checksum mismatch");
        Ok(())
    }
}

fn is_temporary_settings_file(name: &str) -> bool {
    if let Some(suffix) = name.strip_prefix(".fastlock-seed.") {
        return suffix.len() == 6 && suffix.bytes().all(|b|b.is_ascii_alphanumeric());
    }
    let Some((pid,clock)) = name.strip_prefix(".settings-").or_else(||name.strip_prefix(".fastlock-"))
        .and_then(|suffix|suffix.strip_suffix(".tmp")).and_then(|suffix|suffix.split_once('-'))
    else { return false };
    pid.parse::<u32>().is_ok() && clock.parse::<u128>().is_ok()
}

pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("settings directory")?;
    fs::create_dir_all(parent)?;
    let scratch = parent.join(format!(".settings-{}-{}.tmp",std::process::id(),super::clock_ns()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&scratch)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&scratch,path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&scratch); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conditions(temp: i32) -> Conditions {
        Conditions {
            radio: Radio {
                board_id: "pluto-fixture".into(), kernel: "6.12.77".into(),
                driver: "ad9361-obs006d".into(), iio: vec!["61440000".into()],
                refclk_hz: [80_000_000;2],
            },
            temperature_milli_c: Some(temp),
        }
    }

    fn bank() -> BankFile {
        let words = [150,0,0,0,0,65,135,7,238,85,111,221,112,252,11,160];
        BankFile::new(conditions(20_000),Bank::from([(6_000_000_000,(6_000_000_000,words))]),
                      Bank::new()).unwrap()
    }

    #[test]
    fn environmental_warning_does_not_invalidate_matching_hardware() {
        let bank = bank();
        assert!(bank.compatible(&conditions(29_999)));
        assert!(bank.conditions.warnings(&conditions(29_999),10_000).is_empty());
        assert_eq!(bank.conditions.warnings(&conditions(30_000),10_000)[0]["code"],
                   "temperature_deviation");
        let mut changed = conditions(20_000);
        changed.radio.refclk_hz[1] = 40_000_000;
        assert!(!bank.compatible(&changed));
        assert_eq!(bank.conditions.warnings(&changed,10_000)[0]["reference_clock_changed"],true);
    }

    #[test]
    fn mixer_banks_round_trip_separately_and_require_the_same_radio() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "zefir-lo-test-{}-{}",std::process::id(),super::super::clock_ns()));
        let config = Config { path:directory.join("defaults.json"),temperature_warning_milli_c:10_000,
            factory_seed_path:None };
        let key = super::super::generated::LoBank {lo_hz:9_050_000_000,hi_hz:9_095_000_000,
            pll_hz:4_480_000_000};
        let mut prepared = bank();
        let mut words = prepared.rx[&6_000_000_000].1;
        words[0]=112;
        prepared.tx.insert(key.pll_hz,(key.pll_hz,words));
        let stored=config.save_lo(key,prepared)?;
        assert!(Config::read_bank(&config.path)?.is_none());
        assert_eq!(config.lo_banks(&conditions(30_000))[&key].tx,stored.tx);
        let mut other=conditions(20_000);
        other.radio.board_id="another-board".into();
        assert_eq!(config.lo_banks(&other)[&key].tx,stored.tx);
        assert!(stored.conditions.warnings(&other,10_000).is_empty());
        config.delete_lo(key)?;
        config.delete_lo(key)?;
        assert!(config.lo_banks(&other).is_empty());
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn corrupted_primary_recovers_from_flash_and_then_factory() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "zefir-fastlock-test-{}-{}",std::process::id(),super::super::clock_ns()));
        let factory = directory.join("factory.json");
        let config = Config { path: directory.join("bank.json"), temperature_warning_milli_c:10_000,
            factory_seed_path:Some(factory.clone()) };
        let rx = std::collections::BTreeSet::from([6_000_000_000]);
        let tx = std::collections::BTreeSet::new();
        let current = conditions(20_000);
        assert!(config.load_for(&current,&rx,&tx).bank.is_none());
        let good = config.save(bank())?;
        let mut invalid = bank();
        invalid.rx.get_mut(&6_000_000_000).unwrap().1[0] = 149;
        assert!(config.save(invalid).is_err());
        assert_eq!(config.load_for(&current,&rx,&tx).bank.unwrap().rx,good.rx);
        fs::write(&config.path,b"{\"bank\":\"bad\0data\"}")?;
        let recovered = config.load_for(&current,&rx,&tx);
        assert_eq!(recovered.source,Some("recovery"));
        assert_eq!(recovered.warnings[0]["source"],"flash");
        assert_eq!(Config::read_bank(&config.path)?.unwrap().rx,good.rx);
        assert_eq!(config.load_for(&current,&rx,&tx).source,Some("flash"));
        fs::write(&config.path,b"bad")?;
        fs::write(&config.recovery_path(),b"bad")?;
        Config::write_checked(&factory,&good)?;
        let mut incompatible = current.clone();
        incompatible.radio.refclk_hz[1] = 40_000_000;
        assert!(!config.load_for(&incompatible,&rx,&tx).bank.unwrap().compatible(&incompatible));
        assert_eq!(fs::read(&config.path)?,b"bad");
        assert_eq!(config.load_for(&current,&rx,&tx).source,Some("factory"));
        assert_eq!(config.load_for(&current,&rx,&tx).source,Some("flash"));
        fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn startup_collection_removes_only_known_temporary_files() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "zefir-cleanup-test-{}-{}",std::process::id(),super::super::clock_ns()));
        let config = Config {path:directory.join("bank.json"),temperature_warning_milli_c:10_000,
            factory_seed_path:None};
        config.save(bank())?;
        fs::create_dir(config.lo_directory())?;
        fs::write(directory.join(".settings-6-88.tmp"),b"interrupted")?;
        fs::write(directory.join(".fastlock-seed.aB1234"),b"interrupted")?;
        fs::write(config.lo_directory().join(".fastlock-9-27.tmp"),b"interrupted")?;
        fs::write(directory.join(".settings-not-ours.tmp"),b"other")?;
        fs::write(config.lo_directory().join("9050000000-9095000000-4480000000.json"),b"saved")?;
        assert_eq!(config.collect_stale()?,3);
        assert_eq!(config.collect_stale()?,0);
        assert!(config.recovery_path().is_file() && config.path.is_file());
        assert!(directory.join(".settings-not-ours.tmp").is_file());
        assert!(config.lo_directory().join("9050000000-9095000000-4480000000.json").is_file());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}
