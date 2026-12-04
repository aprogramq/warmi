use ddc::Ddc;
use ddc_winapi::Monitor;
use serde::Deserialize;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_PropertyW, CR_SUCCESS, MAX_DEVICE_ID_LEN,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_InstanceId, DEVPROP_TYPE_STRING};
use windows::core::HSTRING;
use wmi::WMIConnection;

use crate::settings::BrightnessSource;

const BRIGHTNESS_CODE: u8 = 0x10;
const WMI_BRIGHTNESS_METHOD: &str = "WmiSetBrightness";

enum Backend {
    Ddc(Monitor),
    Wmi {
        connection: WMIConnection,
        methods_path: String,
        levels: Vec<u8>,
    },
}

pub struct BrightnessControl {
    backend: Backend,
    maximum: u16,
}

impl BrightnessControl {
    pub fn from_ddc(mut monitor: Monitor) -> Option<(Self, u16)> {
        let brightness = monitor.get_vcp_feature(BRIGHTNESS_CODE).ok()?;
        let maximum = brightness.maximum();
        if maximum == 0 {
            return None;
        }

        let current = brightness.value();
        let control = Self {
            backend: Backend::Ddc(monitor),
            maximum,
        };

        Some((control, current))
    }

    pub fn source(&self) -> BrightnessSource {
        match self.backend {
            Backend::Ddc(_) => BrightnessSource::Ddc,
            Backend::Wmi { .. } => BrightnessSource::Wmi,
        }
    }

    pub fn percent(&self, raw: u16) -> u8 {
        let maximum = u32::from(self.maximum);
        ((u32::from(raw) * 100 + maximum / 2) / maximum).min(100) as u8
    }

    pub fn set_percent(&mut self, percent: u8) -> Result<u8, String> {
        let raw = ((u32::from(percent.min(100)) * u32::from(self.maximum) + 50) / 100) as u16;
        self.set_raw(raw)
    }

    pub fn set_raw(&mut self, raw: u16) -> Result<u8, String> {
        let raw = raw.min(self.maximum);

        match &mut self.backend {
            Backend::Ddc(monitor) => {
                monitor
                    .set_vcp_feature(BRIGHTNESS_CODE, raw)
                    .map_err(|error| error.to_string())?;

                Ok(self.percent(raw))
            }
            Backend::Wmi {
                connection,
                methods_path,
                levels,
            } => {
                let requested = raw as u8;
                let brightness = levels
                    .iter()
                    .copied()
                    .filter(|&level| level <= 100)
                    .min_by_key(|&level| (level.abs_diff(requested), level))
                    .unwrap_or(requested);
                let params = connection
                    .get_object("WmiMonitorBrightnessMethods")
                    .and_then(|class| class.get_method(WMI_BRIGHTNESS_METHOD))
                    .map_err(|error| error.to_string())?
                    .ok_or("WmiSetBrightness input parameters are unavailable")?;
                let params = params.spawn_instance().map_err(|error| error.to_string())?;
                params
                    .put_property("Timeout", 0u32)
                    .and_then(|()| params.put_property("Brightness", brightness))
                    .map_err(|error| error.to_string())?;

                let result = connection
                    .exec_method(methods_path.as_str(), WMI_BRIGHTNESS_METHOD, Some(&params))
                    .map_err(|error| error.to_string())?;

                if let Some(output) = result {
                    let result: SetBrightnessResult =
                        output.into_desr().map_err(|error| error.to_string())?;
                    if result.return_value != 0 {
                        return Err(format!(
                            "WmiSetBrightness returned 0x{:08X}",
                            result.return_value
                        ));
                    }
                }

                Ok(brightness)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MonitorBrightness {
    instance_name: String,
    current_brightness: u8,
    level: Option<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(rename = "WmiMonitorBrightnessMethods")]
struct BrightnessMethods {
    #[serde(rename = "InstanceName")]
    instance_name: String,
    #[serde(rename = "__Path")]
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SetBrightnessResult {
    return_value: u32,
}

pub struct WmiMonitors {
    connection: WMIConnection,
    readings: Vec<MonitorBrightness>,
    methods: Vec<BrightnessMethods>,
}

impl WmiMonitors {
    pub fn discover() -> Option<Self> {
        let connection = WMIConnection::with_namespace_path(r"ROOT\WMI").ok()?;
        let readings: Vec<MonitorBrightness> = connection
            .raw_query("SELECT * FROM WmiMonitorBrightness WHERE Active = TRUE")
            .ok()?;
        if readings.is_empty() {
            return None;
        }

        let methods = connection
            .raw_query("SELECT * FROM WmiMonitorBrightnessMethods WHERE Active = TRUE")
            .ok()?;

        Some(Self {
            connection,
            readings,
            methods,
        })
    }

    pub fn brightness(&self, monitor_path: &str) -> Option<(BrightnessControl, u16)> {
        let device_id = device_instance_id(monitor_path)?;
        let methods = self
            .methods
            .iter()
            .find(|methods| matches_device(&methods.instance_name, &device_id))?;
        let reading = self.readings.iter().find(|reading| {
            reading
                .instance_name
                .eq_ignore_ascii_case(&methods.instance_name)
        })?;

        let current = u16::from(reading.current_brightness.min(100));
        let control = BrightnessControl {
            backend: Backend::Wmi {
                connection: self.connection.clone(),
                methods_path: methods.path.clone(),
                levels: reading.level.clone().unwrap_or_default(),
            },
            maximum: 100,
        };

        Some((control, current))
    }
}

fn device_instance_id(monitor_path: &str) -> Option<String> {
    let path = HSTRING::from(monitor_path);
    let mut buffer = [0u16; MAX_DEVICE_ID_LEN as usize];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    let mut property_type = Default::default();

    let result = unsafe {
        CM_Get_Device_Interface_PropertyW(
            &path,
            &DEVPKEY_Device_InstanceId,
            &mut property_type,
            Some(buffer.as_mut_ptr().cast()),
            &mut size,
            0,
        )
    };

    if result != CR_SUCCESS || property_type != DEVPROP_TYPE_STRING {
        return None;
    }

    let end = buffer.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&buffer[..end]).ok()
}

fn matches_device(instance_name: &str, device_id: &str) -> bool {
    if instance_name.eq_ignore_ascii_case(device_id) {
        return true;
    }

    // WMI can append an instance number, such as `_0`, to the PnP device ID.
    let Some((id, suffix)) = instance_name.rsplit_once('_') else {
        return false;
    };

    !suffix.is_empty()
        && suffix.bytes().all(|byte| byte.is_ascii_digit())
        && id.eq_ignore_ascii_case(device_id)
}
