use super::*;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Profile {
    pub antenna_bands: Option<AntennaBands>,
    pub mixer_if_range_hz: Option<[i64;2]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_overrides_and_factory_restore_survive_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("zefir-profile-{}-{}",std::process::id(),clock_ns()));
        fs::create_dir(&dir)?;
        let legacy = dir.join("antennas.json");
        let old_bands = json!({"0":[[70_000_000,6_000_000_000u64]]});
        fs::write(&legacy,serde_json::to_vec(&old_bands)?)?;
        let config: fastlock_defaults::Config = serde_json::from_value(json!({
            "path":dir.join("fastlock-defaults.json"),"temperature_warning_milli_c":10_000
        }))?;
        let mut profile = Profile::load(&config,&legacy)?;
        profile.mixer_if_range_hz = Some([95_000_000,3_500_000_000]);
        profile.save(&config)?;
        let mut state = json!({"hardware_factory":{
            "antenna_bands":{"1":[[6_000_000_000u64,12_000_000_000u64]]},
            "mixer_if_range_hz":generated::factory_mixer_if()?
        }});
        Profile::load(&config,&legacy)?.apply(&mut state);
        assert_eq!(state["hardware_profile"]["antenna_bands"],old_bands);
        assert_eq!(generated::mixer_if(&state)?,[95_000_000,3_500_000_000]);
        Profile::default().save(&config)?;
        Profile::load(&config,&legacy)?.apply(&mut state);
        assert_eq!(state["hardware_profile"],state["hardware_factory"]);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

impl Profile {
    pub fn load(config: &fastlock_defaults::Config, legacy: &Path) -> Result<Self> {
        config.check_storage()?;
        let profile: Self = match fs::read(config.hardware_profile_path()) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let antenna_bands = match fs::read(legacy) {
                    Ok(data) => Some(parse_antenna_bands(&serde_json::from_slice(&data)?)?),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                let profile = Self { antenna_bands, ..Self::default() };
                if profile.antenna_bands.is_some() {
                    profile.save(config)?;
                }
                profile
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(bands) = &profile.antenna_bands {
            ensure!(!parse_antenna_bands(&json!(bands))?.is_empty(), "antenna table required");
        }
        if let Some(limits) = profile.mixer_if_range_hz {
            generated::validate_mixer_if(limits)?;
        }
        Ok(profile)
    }

    pub fn save(&self, config: &fastlock_defaults::Config) -> Result<()> {
        config.check_storage()?;
        fastlock_defaults::write_atomic(&config.hardware_profile_path(),&serde_json::to_vec(self)?)
    }

    pub fn apply(&self, state: &mut Value) {
        let factory = &state["hardware_factory"];
        let bands = self.antenna_bands.as_ref().map_or_else(||factory["antenna_bands"].clone(), |b|json!(b));
        let limits = self.mixer_if_range_hz.map_or_else(||factory["mixer_if_range_hz"].clone(), |if_|json!(if_));
        state["hardware_profile"] = json!({"antenna_bands":bands,"mixer_if_range_hz":limits});
        state["hardware_profile_overrides"] = json!(self);
    }
}
