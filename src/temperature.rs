use std::collections::BTreeMap;

use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};
use windows::core::{BOOL, Interface, PCWSTR, s, w};

pub const WARMEST_KELVIN: u16 = 1900;
pub const NEUTRAL_KELVIN: u16 = 6500;
pub const KELVIN_STEP: u16 = 50;

pub type GammaRamp = [[u16; 256]; 3];
type Xy = [f64; 2];
type Xyz = [f64; 3];

const SRGB_PRIMARIES: [Xy; 3] = [[0.640, 0.330], [0.300, 0.600], [0.150, 0.060]];
const D65: Xy = [0.3127, 0.3290];
const SHADOW_KNEE: f64 = 56.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayColor {
    white: Xy,
    xyz_to_rgb: [Xyz; 3],
}

impl Default for DisplayColor {
    fn default() -> Self {
        Self::new(SRGB_PRIMARIES, D65).expect("valid sRGB chromaticities")
    }
}

impl DisplayColor {
    pub fn new(primaries: [Xy; 3], white: Xy) -> Option<Self> {
        if !primaries
            .into_iter()
            .chain([white])
            .all(|[x, y]| x > 0.0 && y > 0.0 && x + y <= 1.0 + f32::EPSILON as f64)
        {
            return None;
        }

        let [red, green, blue] = primaries.map(chromaticity_xyz);
        let rows = [cross(green, blue), cross(blue, red), cross(red, green)];
        let determinant = dot(rows[0], red);
        let white_xyz = chromaticity_xyz(white);
        let white_projections = rows.map(|row| dot(row, white_xyz));
        if determinant.abs() < 1e-4
            || white_projections
                .iter()
                .any(|value| value / determinant <= 1e-3)
        {
            return None;
        }

        // Divide each inverse-matrix row by its white response so white maps to [1, 1, 1].
        let xyz_to_rgb = std::array::from_fn(|i| rows[i].map(|value| value / white_projections[i]));
        Some(Self { white, xyz_to_rgb })
    }

    pub fn ramp(&self, original: &GammaRamp, kelvin: u16) -> GammaRamp {
        let kelvin = kelvin.clamp(WARMEST_KELVIN, NEUTRAL_KELVIN);
        if kelvin == NEUTRAL_KELVIN {
            return *original;
        }

        let gains = self.white_gains(kelvin);
        let exponent = shadow_exponent(kelvin);
        let tones: [f64; 256] = std::array::from_fn(|index| {
            let level = index as f64;
            if level < SHADOW_KNEE && exponent < 1.0 {
                SHADOW_KNEE * (level / SHADOW_KNEE).powf(exponent)
            } else {
                level
            }
        });

        std::array::from_fn(|channel| {
            // Compose the temperature adjustment with the display's existing calibration.
            std::array::from_fn(|index| {
                sample_channel(&original[channel], tones[index] * gains[channel])
            })
        })
    }

    fn white_gains(&self, kelvin: u16) -> [f64; 3] {
        let planckian = planckian_xy(kelvin);
        // Fade to the screen's native white near neutral, as in the measured f.lux SDR curves.
        let warmth = (f64::from(NEUTRAL_KELVIN - kelvin) / 1500.0).min(1.0);
        let target =
            std::array::from_fn(|i| self.white[i] + warmth * (planckian[i] - self.white[i]));
        let xyz = chromaticity_xyz(target);
        let linear = self.xyz_to_rgb.map(|row| dot(row, xyz));
        let peak = linear.into_iter().fold(0.0, f64::max);
        let headroom = 0.938 + 0.062 * (f64::from(kelvin - WARMEST_KELVIN) / 1400.0).min(1.0);

        linear.map(|level| (level / peak).clamp(0.0, 1.0).powf(1.0 / 2.2) * headroom)
    }
}

fn chromaticity_xyz([x, y]: Xy) -> Xyz {
    [x, y, 1.0 - x - y]
}

fn cross(a: Xyz, b: Xyz) -> Xyz {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: Xyz, b: Xyz) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn planckian_xy(kelvin: u16) -> Xy {
    let t = 1000.0 / f64::from(kelvin);
    let x = if kelvin <= 4000 {
        ((-0.2661239 * t - 0.2343589) * t + 0.8776956) * t + 0.179910
    } else {
        ((-3.0258469 * t + 2.1070379) * t + 0.2226347) * t + 0.240390
    };
    let y = match kelvin {
        ..=2222 => ((-1.1063814 * x - 1.34811020) * x + 2.18555832) * x - 0.20219683,
        2223..=4000 => ((-0.9549476 * x - 1.37418593) * x + 2.09137015) * x - 0.16748867,
        _ => ((3.0817580 * x - 5.8733867) * x + 3.75112997) * x - 0.37001483,
    };
    [x, y]
}

fn shadow_exponent(kelvin: u16) -> f64 {
    let shadow_lift = f64::from(3250u16.saturating_sub(kelvin)) * 0.000177;
    let warmest_lift = f64::from(2200u16.saturating_sub(kelvin)) / 300.0;
    1.0 - shadow_lift - 0.014 * warmest_lift.powi(2)
}

fn sample_channel(channel: &[u16; 256], position: f64) -> u16 {
    let lower = position as usize;
    let upper = (lower + 1).min(channel.len() - 1);
    let fraction = position - lower as f64;
    let start = f64::from(channel[lower]);
    let end = f64::from(channel[upper]);

    (start + (end - start) * fraction).round() as u16
}

pub fn display_colors() -> BTreeMap<usize, DisplayColor> {
    let mut colors = BTreeMap::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return colors;
    };

    for adapter_index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };

        for output_index in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };

            if let Ok(output) = output.cast::<IDXGIOutput6>()
                && let Ok(desc) = unsafe { output.GetDesc1() }
                && desc.AttachedToDesktop.as_bool()
                && let Some(color) = DisplayColor::new(
                    [desc.RedPrimary, desc.GreenPrimary, desc.BluePrimary]
                        .map(|xy| xy.map(f64::from)),
                    desc.WhitePoint.map(f64::from),
                )
            {
                colors.insert(desc.Monitor.0 as usize, color);
            }
        }
    }

    colors
}

type ReadRamp = unsafe extern "system" fn(HDC, *mut GammaRamp) -> BOOL;
type WriteRamp = unsafe extern "system" fn(HDC, *const GammaRamp, u32) -> BOOL;

struct ColorSystem {
    module: HMODULE,
    read: ReadRamp,
    write: WriteRamp,
}

impl ColorSystem {
    fn open(dc: HDC) -> Option<Self> {
        unsafe {
            let module =
                LoadLibraryExW(w!("mscms.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let (Some(read), Some(write)) = (
                GetProcAddress(module, s!("InternalGetAppliedGammaRamp")),
                GetProcAddress(module, s!("InternalSetDeviceGammaRamp")),
            ) else {
                let _ = FreeLibrary(module);
                return None;
            };

            let api = Self {
                module,
                read: std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadRamp>(read),
                write: std::mem::transmute::<unsafe extern "system" fn() -> isize, WriteRamp>(
                    write,
                ),
            };

            let mut probe = [[0; 256]; 3];
            (api.read)(dc, &mut probe).as_bool().then_some(api)
        }
    }
}

impl Drop for ColorSystem {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

pub struct DeviceContext {
    dc: HDC,
    color: Option<ColorSystem>,
}

impl DeviceContext {
    pub fn open(device: &str, previous: Option<&Self>) -> Option<Self> {
        let name: Vec<_> = device.encode_utf16().chain(Some(0)).collect();
        let device = PCWSTR(name.as_ptr());
        let dc = unsafe { CreateDCW(device, device, PCWSTR::null(), None) };
        if dc.is_invalid() {
            return None;
        }

        let mut context = Self { dc, color: None };
        if previous.is_none_or(|old| old.color.is_some()) {
            context.color = ColorSystem::open(dc);
            if previous.is_some() && context.color.is_none() {
                return None;
            }
        }

        Some(context)
    }

    pub fn gamma(&self) -> Option<GammaRamp> {
        let mut ramp = [[0; 256]; 3];
        let ok = unsafe {
            match &self.color {
                Some(api) => (api.read)(self.dc, &mut ramp),
                None => GetDeviceGammaRamp(self.dc, std::ptr::addr_of_mut!(ramp).cast()),
            }
        };

        ok.as_bool().then_some(ramp)
    }

    pub fn set_gamma(&self, ramp: &GammaRamp) -> bool {
        let ok = unsafe {
            match &self.color {
                Some(api) => (api.write)(self.dc, ramp, 0),
                None => SetDeviceGammaRamp(self.dc, std::ptr::from_ref(ramp).cast()),
            }
        };

        ok.as_bool()
            && self
                .gamma()
                .is_some_and(|current| gamma_matches(ramp, &current))
    }
}

impl Drop for DeviceContext {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
        }
    }
}

pub fn gamma_matches(expected: &GammaRamp, current: &GammaRamp) -> bool {
    expected
        .iter()
        .flatten()
        .zip(current.iter().flatten())
        .all(|(&expected, &current)| expected.abs_diff(current) <= 255)
}