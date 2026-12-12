use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrightnessSource {
    #[default]
    Ddc,
    Wmi,
}

impl BrightnessSource {
    fn is_ddc(&self) -> bool {
        *self == Self::Ddc
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct BrightnessSettings {
    pub percent: u8,
    pub original_raw: Option<u16>,
    #[serde(default, skip_serializing_if = "BrightnessSource::is_ddc")]
    pub source: BrightnessSource,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct DisplaySettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness: Option<BrightnessSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warmth_kelvin: Option<u16>,
}

#[derive(Default, Deserialize, Serialize)]
struct Settings {
    #[serde(alias = "monitors")]
    displays: BTreeMap<String, DisplaySettings>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    temperature_markers: Vec<u16>,
}

pub struct SettingsStore {
    path: PathBuf,
    settings: Settings,
    dirty: bool,
}

impl SettingsStore {
    pub fn load() -> io::Result<(Self, Vec<u16>)> {
        let directory = dirs::data_local_dir()
            .ok_or_else(|| io::Error::other("Local AppData is unavailable"))?;
        let path = directory.join("Warmi").join("settings.json");

        let settings = match File::open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(error) => return Err(error),
        };

        let temperature_markers = settings.temperature_markers.clone();
        let store = Self {
            path,
            settings,
            dirty: false,
        };

        Ok((store, temperature_markers))
    }

    pub fn get(&self, id: &str) -> Option<DisplaySettings> {
        self.settings.displays.get(id).copied()
    }

    pub fn update(&mut self, id: &str, reset: bool, applied: DisplaySettings) {
        let previous = self.get(id).unwrap_or_default();
        let mut current = if reset {
            DisplaySettings::default()
        } else {
            previous
        };

        current.brightness = applied.brightness.or(current.brightness);
        current.warmth_kelvin = applied.warmth_kelvin.or(current.warmth_kelvin);

        if current == previous {
            return;
        }

        if current == DisplaySettings::default() {
            self.settings.displays.remove(id);
        } else {
            self.settings.displays.insert(id.to_owned(), current);
        }

        self.dirty = true;
    }

    pub fn save(&mut self, temperature_markers: Option<Vec<u16>>) -> io::Result<()> {
        if let Some(markers) = temperature_markers {
            self.settings.temperature_markers = markers;
            self.dirty = true;
        }

        if !self.dirty {
            return Ok(());
        }

        let directory = self.path.parent().expect("settings path has a parent");
        fs::create_dir_all(directory)?;

        let json = serde_json::to_vec_pretty(&self.settings)?;
        let mut file = NamedTempFile::new_in(directory)?;

        file.write_all(&json)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;

        self.dirty = false;

        Ok(())
    }
}
