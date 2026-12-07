//! Factory fastlock and validation of calibration transfers from the host.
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Envelope {
    bank: BankFile,
    sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Transfer {
    pub scope: Option<super::generated::LoBank>,
    pub calibration: Envelope,
}

impl Envelope {
    pub(super) fn verified(&self) -> Result<&BankFile> {
        ensure!(checksum(&self.bank)? == self.sha256,"fastlock checksum mismatch");
        self.bank.validate()?;
        Ok(&self.bank)
    }

    pub(super) fn digest(&self) -> &str { &self.sha256 }

    fn new(bank: BankFile) -> Result<Self> {
        bank.validate()?;
        Ok(Self {sha256:checksum(&bank)?,bank})
    }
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
        let saved_unix_s = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let bank = Self { format: FORMAT, saved_unix_s, conditions, rx, tx };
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

    pub(super) fn transfer(&self, scope: Option<super::generated::LoBank>) -> Result<Transfer> {
        let mut bank = self.clone();
        bank.conditions.radio.board_id.clear();
        Ok(Transfer {scope,calibration:Envelope::new(bank)?})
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
                && path != &self.path)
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

    pub(super) fn load_factory(&self) -> Loaded {
        let result = self.factory_seed_path.as_deref().map_or(Ok(None),Self::read_bank);
        match result {
            Ok(bank) => Loaded {source:bank.as_ref().map(|_|"factory"),bank,warnings:Vec::new()},
            Err(error) => Loaded {bank:None,source:None,warnings:vec![
                json!({"code":"bank_unavailable","source":"factory","detail":format!("{error:#}")})]},
        }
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
        envelope.verified()?;
        Ok(Some(envelope.bank))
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
    fn mixer_bank_transfer_preserves_scope_and_checks_integrity() -> Result<()> {
        let key = super::super::generated::LoBank {lo_hz:9_050_000_000,hi_hz:9_095_000_000,
            pll_hz:4_480_000_000};
        let mut prepared = bank();
        let mut words = prepared.rx[&6_000_000_000].1;
        words[0]=112;
        prepared.tx.insert(key.pll_hz,(key.pll_hz,words));
        let stored = prepared.transfer(Some(key))?;
        let mut read: Transfer = serde_json::from_slice(&serde_json::to_vec(&stored)?)?;
        assert_eq!(read.scope,Some(key));
        assert_eq!(read.calibration.verified()?.tx,prepared.tx);
        let mut other=conditions(20_000);
        other.radio.board_id="another-board".into();
        assert!(read.calibration.verified()?.compatible(&other));
        read.calibration.bank.tx.clear();
        assert!(read.calibration.verified().is_err());
        Ok(())
    }

    #[test]
    fn startup_loads_only_the_factory_bank_and_does_not_touch_legacy_user_files() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "zefir-fastlock-test-{}-{}",std::process::id(),super::super::clock_ns()));
        let factory = directory.join("factory.json");
        let config = Config { path: directory.join("bank.json"), temperature_warning_milli_c:10_000,
            factory_seed_path:Some(factory.clone()) };
        let good = bank();
        write_atomic(&config.path,&serde_json::to_vec(&Envelope::new(good.clone())?)?)?;
        assert!(config.load_factory().bank.is_none());
        write_atomic(&factory,&serde_json::to_vec(&Envelope::new(good.clone())?)?)?;
        assert_eq!(config.load_factory().bank.unwrap().rx,good.rx);
        fs::write(&config.path,b"{\"bank\":\"bad\0data\"}")?;
        let recovered = config.load_factory();
        assert_eq!(recovered.source,Some("factory"));
        assert!(recovered.warnings.is_empty());
        assert_eq!(fs::read(&config.path)?,b"{\"bank\":\"bad\0data\"}");
        fs::remove_file(&config.path)?;
        assert_eq!(config.load_factory().source,Some("factory"));
        assert!(!config.path.exists());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[test]
    fn startup_collection_removes_only_known_temporary_files() -> Result<()> {
        let directory = std::env::temp_dir().join(format!(
            "zefir-cleanup-test-{}-{}",std::process::id(),super::super::clock_ns()));
        let config = Config {path:directory.join("bank.json"),temperature_warning_milli_c:10_000,
            factory_seed_path:None};
        write_atomic(&config.path,b"existing profile")?;
        fs::create_dir(config.lo_directory())?;
        fs::write(directory.join(".settings-6-88.tmp"),b"interrupted")?;
        fs::write(directory.join(".fastlock-seed.aB1234"),b"interrupted")?;
        fs::write(config.lo_directory().join(".fastlock-9-27.tmp"),b"interrupted")?;
        fs::write(directory.join(".settings-not-ours.tmp"),b"other")?;
        fs::write(config.lo_directory().join("9050000000-9095000000-4480000000.json"),b"saved")?;
        assert_eq!(config.collect_stale()?,3);
        assert_eq!(config.collect_stale()?,0);
        assert!(config.path.is_file());
        assert!(directory.join(".settings-not-ours.tmp").is_file());
        assert!(config.lo_directory().join("9050000000-9095000000-4480000000.json").is_file());
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}
