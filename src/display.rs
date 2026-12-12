use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ddc_winapi::Monitor;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_SWAPBUTTON,
};

use crate::brightness::{BrightnessControl, WmiMonitors};
use crate::settings::{BrightnessSettings, BrightnessSource, DisplaySettings, SettingsStore};
use crate::temperature::{
    DeviceContext, DisplayColor, GammaRamp, KELVIN_STEP, NEUTRAL_KELVIN, WARMEST_KELVIN,
    display_colors, gamma_matches,
};

const SETTINGS_SAVE_DELAY: Duration = Duration::from_millis(250);
const MOUSE_RELEASE_CHECK_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub brightness: Option<u8>,
    pub reset_brightness: Option<u8>,
    pub warmth: Option<AppliedWarmth>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppliedWarmth {
    pub requested: u16,
    pub effective: u16,
}

#[derive(Default)]
struct DisplayTarget {
    name: String,
    path: String,
}

#[derive(Clone, Copy)]
struct OriginalBrightness {
    source: BrightnessSource,
    raw: u16,
}

#[derive(Debug)]
pub enum Event {
    TemperatureMarkersLoaded(Vec<u16>),
    Refreshed(Result<Vec<DisplayInfo>, String>),
    Applied {
        index: usize,
        result: Result<(), String>,
        warmth: Option<AppliedWarmth>,
    },
    WarmthRestored {
        index: usize,
        warmth: AppliedWarmth,
    },
}

#[derive(Default, Debug)]
struct Change {
    brightness: Option<u8>,
    warmth_kelvin: Option<u16>,
    reset: bool,
}

#[derive(Default)]
struct Pending {
    temperature_markers: Option<Vec<u16>>,
    changes: BTreeMap<usize, Change>,
    last_change_at: Option<Instant>,
    refresh: bool,
    restore_warmth: bool,
    stop: bool,
}

impl Pending {
    fn has_work(&self) -> bool {
        self.stop
            || self.refresh
            || self.restore_warmth
            || self.temperature_markers.is_some()
            || !self.changes.is_empty()
    }
}

#[derive(Default)]
struct EventQueue {
    events: Vec<Event>,
    wake: Option<Box<dyn Fn() + Send>>,
}

impl EventQueue {
    fn push(&mut self, event: Event) {
        let was_empty = self.events.is_empty();
        self.events.push(event);

        if was_empty && let Some(wake) = &self.wake {
            wake();
        }
    }
}

pub struct Controller {
    pending: Arc<(Mutex<Pending>, Condvar)>,
    events: Arc<Mutex<EventQueue>>,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start() -> Self {
        let pending = Arc::new((
            Mutex::new(Pending {
                refresh: true,
                ..Pending::default()
            }),
            Condvar::new(),
        ));
        let events = Arc::new(Mutex::new(EventQueue::default()));
        let worker_events = Arc::clone(&events);
        let worker_pending = Arc::clone(&pending);
        let ui_thread = unsafe { GetCurrentThreadId() };

        // DDC, WMI and HDC handles stay on the thread that creates them.
        let thread = thread::spawn(move || Self::worker(worker_pending, worker_events, ui_thread));

        Self {
            pending,
            events,
            thread: Some(thread),
        }
    }

    pub fn refresh(&self) {
        let (lock, wake) = &*self.pending;

        lock.lock().unwrap().refresh = true;
        wake.notify_one();
    }

    pub fn restore_warmth(&self) {
        let (lock, wake) = &*self.pending;

        lock.lock().unwrap().restore_warmth = true;
        wake.notify_one();
    }

    pub fn reset(&self, index: usize) {
        self.change(index, |change| {
            *change = Change {
                reset: true,
                ..Change::default()
            }
        });
    }

    fn change(&self, index: usize, update: impl FnOnce(&mut Change)) {
        let (lock, wake) = &*self.pending;

        let mut state = lock.lock().unwrap();
        update(state.changes.entry(index).or_default());
        state.last_change_at = Some(Instant::now());
        drop(state);

        wake.notify_one();
    }

    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut self.events.lock().unwrap().events)
    }

    pub fn set_event_waker(&self, wake: Option<Box<dyn Fn() + Send>>) {
        let mut queue = self.events.lock().unwrap();
        queue.wake = wake;

        // The initial refresh can finish before the panel installs its waker.
        if !queue.events.is_empty()
            && let Some(wake) = &queue.wake
        {
            wake();
        }
    }

    pub fn brightness(&self, index: usize, value: u8) {
        self.change(index, |change| change.brightness = Some(value.min(100)));
    }

    pub fn warmth(&self, index: usize, kelvin: u16) {
        self.change(index, |change| change.warmth_kelvin = Some(kelvin));
    }

    pub fn set_temperature_markers(&self, markers: Vec<u16>) {
        let (lock, wake) = &*self.pending;

        lock.lock().unwrap().temperature_markers = Some(markers);
        wake.notify_one();
    }

    fn worker(
        pending: Arc<(Mutex<Pending>, Condvar)>,
        events: Arc<Mutex<EventQueue>>,
        ui_thread: u32,
    ) {
        let mut displays: Vec<DisplayControl> = Vec::new();
        let mut settings = match SettingsStore::load() {
            Ok((settings, markers)) => {
                events
                    .lock()
                    .unwrap()
                    .push(Event::TemperatureMarkersLoaded(markers));

                Some(settings)
            }
            Err(error) => {
                eprintln!("Failed to load display settings: {error}");
                None
            }
        };

        let (lock, wake) = &*pending;
        let mut save_at: Option<Instant> = None;

        loop {
            let mut state = lock.lock().unwrap();
            let mut save_settings = false;

            while !state.has_work() {
                let Some(deadline) = save_at else {
                    state = wake.wait(state).unwrap();
                    continue;
                };

                let mut wait = deadline.saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    if !primary_mouse_button_down(ui_thread) {
                        save_settings = true;
                        break;
                    }

                    wait = MOUSE_RELEASE_CHECK_INTERVAL;
                }

                state = wake.wait_timeout(state, wait).unwrap().0;
            }

            let Pending {
                temperature_markers,
                changes,
                last_change_at,
                refresh,
                restore_warmth,
                stop,
            } = std::mem::take(&mut *state);
            drop(state);

            if let Some(changed_at) = last_change_at {
                save_at = Some(changed_at + SETTINGS_SAVE_DELAY);
            }

            for (index, change) in changes {
                if let Some(display) = displays.get_mut(index) {
                    let reset = change.reset;
                    let (applied, result) = display.apply(change);

                    if display.has_persistent_id
                        && let Some(settings) = &mut settings
                    {
                        settings.update(&display.info.id, reset, applied);
                        save_settings |= reset;
                    }

                    if let Err(error) = &result {
                        eprintln!("{}: {error}", display.info.name);
                    }

                    events.lock().unwrap().push(Event::Applied {
                        index,
                        result,
                        warmth: display.info.warmth,
                    });
                }
            }

            if save_settings || stop || temperature_markers.is_some() {
                save_at = None;

                if let Some(settings) = &mut settings
                    && let Err(error) = settings.save(temperature_markers)
                {
                    eprintln!("Failed to save display settings: {error}");
                }
            }

            if stop {
                break;
            }

            if restore_warmth {
                let targets = Self::display_targets();

                for (index, display) in displays.iter_mut().enumerate() {
                    let previous = display.info.warmth;
                    display.restore_after_wake(&targets);
                    if let Some(warmth) = display.info.warmth
                        && Some(warmth) != previous
                    {
                        events
                            .lock()
                            .unwrap()
                            .push(Event::WarmthRestored { index, warmth });
                    }
                }
            }

            // Apply queued changes before replacing the display indices.
            if refresh {
                let result = Self::enumerate(&mut displays).map(|mut refreshed| {
                    for display in &mut refreshed {
                        let already_connected = displays
                            .iter()
                            .any(|previous| previous.info.id == display.info.id);

                        if already_connected
                            && let Some(warmth) = display.requested_warmth
                            && !display
                                .info
                                .warmth
                                .is_some_and(|applied| applied.requested == warmth)
                        {
                            display.reapply_warmth();
                        }

                        if !already_connected
                            && display.has_persistent_id
                            && let Some(saved) = settings
                                .as_ref()
                                .and_then(|store| store.get(&display.info.id))
                        {
                            display.restore_settings(saved);
                        }
                    }

                    let info = refreshed
                        .iter()
                        .map(|display| display.info.clone())
                        .collect();
                    displays = refreshed;
                    info
                });

                events.lock().unwrap().push(Event::Refreshed(result));
            }
        }
    }

    fn enumerate(previous_displays: &mut [DisplayControl]) -> Result<Vec<DisplayControl>, String> {
        let logical = ddc_winapi::enumerate_monitors().map_err(|error| error.to_string())?;
        let targets = Self::display_targets();
        let colors = display_colors();
        let wmi_monitors = LazyCell::new(WmiMonitors::discover);
        let mut displays = Vec::new();

        for (index, handle) in logical.into_iter().enumerate() {
            let mut native_info = MONITORINFOEXW::default();
            native_info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !unsafe {
                GetMonitorInfoW(
                    HMONITOR(handle.cast()),
                    std::ptr::addr_of_mut!(native_info).cast::<MONITORINFO>(),
                )
            }
            .as_bool()
            {
                continue;
            }

            let device = wide_string(&native_info.szDevice);
            let target = targets.get(&device);
            let persistent_id = target
                .map(|target| target.path.as_str())
                .filter(|path| !path.is_empty());
            let id = persistent_id.unwrap_or(&device).to_owned();
            let mut previous = previous_displays
                .iter_mut()
                .find(|display| display.info.id == id);

            let physical = ddc_winapi::get_physical_monitors_from_hmonitor(handle).map(|handles| {
                handles
                    .into_iter()
                    .map(|handle| unsafe { Monitor::new(handle) })
                    .collect::<Vec<_>>()
            });
            let physical = physical
                .ok()
                .and_then(|physical_displays| physical_displays.into_iter().next());

            let name = target
                .filter(|target| !target.name.is_empty())
                .map(|target| target.name.clone())
                .or_else(|| {
                    physical
                        .as_ref()
                        .map(Monitor::description)
                        .filter(|name| !name.trim().is_empty())
                })
                .unwrap_or_else(|| format!("Display {}", index + 1));

            let brightness = physical.and_then(BrightnessControl::from_ddc).or_else(|| {
                let path = persistent_id?;
                wmi_monitors.as_ref()?.brightness(path)
            });
            let mut original_brightness = previous
                .as_ref()
                .and_then(|display| display.original_brightness);
            if let Some((control, current)) = &brightness
                && !original_brightness.is_some_and(|original| original.source == control.source())
            {
                original_brightness = Some(OriginalBrightness {
                    source: control.source(),
                    raw: *current,
                });
            }

            let color = colors.get(&(handle as usize)).copied().unwrap_or_default();
            let dc =
                DeviceContext::open(&device, previous.as_ref().and_then(|old| old.dc.as_ref()))
                    .or_else(|| previous.as_mut().and_then(|old| old.dc.take()));
            let current_gamma = dc.as_ref().and_then(DeviceContext::gamma);

            let original_gamma = previous
                .as_ref()
                .filter(|display| display.gamma_changed)
                .and_then(|display| display.original_gamma)
                .or(current_gamma);
            let requested_warmth = previous
                .as_ref()
                .and_then(|display| display.requested_warmth);
            let warmth = current_gamma.as_ref().map(|current| {
                previous
                    .as_ref()
                    .and_then(|display| display.info.warmth)
                    .zip(original_gamma.as_ref())
                    .filter(|&(applied, original)| {
                        gamma_matches(&color.ramp(original, applied.effective), current)
                    })
                    .map_or(neutral_warmth(), |(applied, _)| applied)
            });

            displays.push(DisplayControl {
                color,
                info: DisplayInfo {
                    id,
                    name: name.trim().to_owned(),
                    brightness: brightness
                        .as_ref()
                        .map(|(control, current)| control.percent(*current)),
                    reset_brightness: brightness
                        .as_ref()
                        .zip(original_brightness)
                        .map(|((control, _), original)| control.percent(original.raw)),
                    warmth,
                },
                has_persistent_id: persistent_id.is_some(),
                brightness: brightness.map(|(control, _)| control),
                original_brightness,
                dc,
                original_gamma,
                requested_warmth,
                gamma_changed: previous
                    .is_some_and(|display| std::mem::take(&mut display.gamma_changed)),
            });
        }

        // Releasing the old handles during a refresh must not write to the displays.
        for display in previous_displays {
            display.gamma_changed = false;
        }

        Ok(displays)
    }

    fn display_targets() -> BTreeMap<String, DisplayTarget> {
        let mut targets: BTreeMap<String, DisplayTarget> = BTreeMap::new();

        for _ in 0..3 {
            let mut path_count = 0;
            let mut mode_count = 0;

            if unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            }
            .is_err()
            {
                return targets;
            }

            let mut paths = vec![Default::default(); path_count as usize];
            let mut modes = vec![Default::default(); mode_count as usize];
            let result = unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    None,
                )
            };

            if result == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }

            if result.is_err() {
                return targets;
            }

            for path in &paths[..path_count as usize] {
                let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                        adapterId: path.sourceInfo.adapterId,
                        id: path.sourceInfo.id,
                    },
                    ..Default::default()
                };
                let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                        size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                        adapterId: path.targetInfo.adapterId,
                        id: path.targetInfo.id,
                    },
                    ..Default::default()
                };

                if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
                    continue;
                }

                if unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } != 0 {
                    continue;
                }

                let device = wide_string(&source.viewGdiDeviceName);
                let display = targets.entry(device).or_default();

                if display.name.is_empty() {
                    display.name = wide_string(&target.monitorFriendlyDeviceName)
                        .trim()
                        .to_owned();
                }
                if display.path.is_empty() {
                    display.path = wide_string(&target.monitorDevicePath);
                }
            }

            return targets;
        }

        targets
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let (lock, wake) = &*self.pending;
        lock.lock().unwrap().stop = true;
        wake.notify_one();

        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// NOTE: Зачем нужен crate?
pub fn primary_mouse_button_down(ui_thread: u32) -> bool {
    let button = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } == 0 {
        VK_LBUTTON
    } else {
        VK_RBUTTON
    };

    unsafe {
        GetAsyncKeyState(i32::from(button.0)) < 0
            && GetWindowThreadProcessId(GetForegroundWindow(), None) == ui_thread
    }
}

struct DisplayControl {
    color: DisplayColor,
    info: DisplayInfo,
    has_persistent_id: bool,
    brightness: Option<BrightnessControl>,
    original_brightness: Option<OriginalBrightness>,
    original_gamma: Option<GammaRamp>,
    dc: Option<DeviceContext>,
    requested_warmth: Option<u16>,
    gamma_changed: bool,
}

impl DisplayControl {
    fn restore_settings(&mut self, settings: DisplaySettings) {
        if let (Some(control), Some(saved)) = (&self.brightness, settings.brightness)
            && saved.source == control.source()
            && let Some(raw) = saved.original_raw
        {
            self.original_brightness = Some(OriginalBrightness {
                source: saved.source,
                raw,
            });
            self.info.reset_brightness = Some(control.percent(raw));
        }

        let change = Change {
            brightness: settings.brightness.map(|saved| saved.percent),
            warmth_kelvin: settings.warmth_kelvin,
            reset: false,
        };

        let (_, result) = self.apply(change);
        if let Err(error) = result {
            eprintln!(
                "Failed to restore saved settings for {}: {error}",
                self.info.name
            );
        }
    }

    fn apply(&mut self, change: Change) -> (DisplaySettings, Result<(), String>) {
        let mut applied = DisplaySettings::default();
        let mut errors = Vec::new();

        if change.reset {
            self.requested_warmth = None;

            if let (Some(brightness), Some(original)) =
                (&mut self.brightness, self.original_brightness)
            {
                match brightness.set_raw(original.raw) {
                    Ok(percent) => self.info.brightness = Some(percent),
                    Err(error) => errors.push(format!("Failed to restore brightness: {error}")),
                }
            }

            if self.gamma_changed
                && let Err(error) = self.restore_gamma()
            {
                errors.push(error);
            }
        }

        if let Some(value) = change.brightness {
            match self.apply_brightness(value) {
                Ok(brightness) => applied.brightness = Some(brightness),
                Err(error) => errors.push(error),
            }
        }

        if let Some(kelvin) = change.warmth_kelvin {
            match self.apply_warmth(kelvin) {
                Ok(kelvin) => applied.warmth_kelvin = Some(kelvin),
                Err(error) => errors.push(error),
            }
        }

        let result = if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        };

        (applied, result)
    }

    fn apply_brightness(&mut self, percent: u8) -> Result<BrightnessSettings, String> {
        let Some(brightness) = &mut self.brightness else {
            return Err("Brightness control is unavailable".to_string());
        };

        let percent = percent.min(100);
        let actual = brightness
            .set_percent(percent)
            .map_err(|error| format!("Failed to apply display brightness: {error}"))?;
        self.info.brightness = Some(actual);

        Ok(BrightnessSettings {
            percent,
            source: brightness.source(),
            original_raw: self.original_brightness.map(|original| original.raw),
        })
    }

    fn apply_warmth(&mut self, kelvin: u16) -> Result<u16, String> {
        let kelvin = kelvin.clamp(WARMEST_KELVIN, NEUTRAL_KELVIN);

        if kelvin == NEUTRAL_KELVIN {
            if self.gamma_changed {
                self.restore_gamma()?;
            }

            self.requested_warmth = None;
        } else {
            self.set_warmth_ramp(kelvin)?;
            self.requested_warmth = Some(kelvin);
        }

        Ok(kelvin)
    }

    fn reapply_warmth(&mut self) {
        if let Some(kelvin) = self.requested_warmth
            && let Err(error) = self.set_warmth_ramp(kelvin)
        {
            eprintln!("Failed to restore warmth for {}: {error}", self.info.name);
        }
    }

    fn restore_after_wake(&mut self, targets: &BTreeMap<String, DisplayTarget>) {
        if self.requested_warmth.is_none() {
            return;
        }

        let device = if self.has_persistent_id {
            targets
                .iter()
                .find_map(|(device, target)| (target.path == self.info.id).then_some(device))
        } else {
            Some(&self.info.id)
        };

        if let Some(dc) = device.and_then(|device| DeviceContext::open(device, self.dc.as_ref())) {
            self.dc = Some(dc);
            self.reapply_warmth();
        }
    }

    fn set_warmth_ramp(&mut self, kelvin: u16) -> Result<(), String> {
        let (Some(dc), Some(original)) = (&self.dc, &self.original_gamma) else {
            return Err("Warmth adjustment is unavailable for this display".to_string());
        };

        let ramp = self.color.ramp(original, kelvin);

        self.gamma_changed = true;
        let effective = if dc.set_gamma(&ramp) {
            kelvin
        } else {
            let limited = warmth_within_default_gamma_range(&self.color, original, kelvin);
            if limited == kelvin
                || limited == NEUTRAL_KELVIN
                || !dc.set_gamma(&self.color.ramp(original, limited))
            {
                return Err(
                    "Driver rejected warmth adjustment. Check HDR and Windows Night light."
                        .to_string(),
                );
            }
            limited
        };

        self.info.warmth = Some(AppliedWarmth {
            requested: kelvin,
            effective,
        });

        Ok(())
    }

    fn restore_gamma(&mut self) -> Result<(), String> {
        let (Some(dc), Some(original)) = (&self.dc, &self.original_gamma) else {
            return Err("Failed to restore the original gamma ramp".to_string());
        };

        if !dc.set_gamma(original) {
            return Err("Failed to restore the original gamma ramp".to_string());
        }

        self.gamma_changed = false;
        self.info.warmth = Some(neutral_warmth());

        Ok(())
    }
}

impl Drop for DisplayControl {
    fn drop(&mut self) {
        if self.gamma_changed
            && let Err(error) = self.restore_gamma()
        {
            eprintln!("{}: {error}", self.info.name);
        }
    }
}

fn wide_string(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|&character| character == 0)
        .unwrap_or(value.len());

    String::from_utf16_lossy(&value[..end])
}

fn neutral_warmth() -> AppliedWarmth {
    AppliedWarmth {
        requested: NEUTRAL_KELVIN,
        effective: NEUTRAL_KELVIN,
    }
}

fn warmth_within_default_gamma_range(
    color: &DisplayColor,
    original: &GammaRamp,
    kelvin: u16,
) -> u16 {
    let mut warmest = kelvin;
    let mut coolest = NEUTRAL_KELVIN;
    while warmest < coolest {
        let candidate = warmest + ((coolest - warmest) / KELVIN_STEP / 2) * KELVIN_STEP;
        if fits_default_gamma_range(original, &color.ramp(original, candidate)) {
            coolest = candidate;
        } else {
            warmest = (candidate + KELVIN_STEP).min(coolest);
        }
    }
    warmest
}

fn fits_default_gamma_range(original: &GammaRamp, ramp: &GammaRamp) -> bool {
    ramp.iter().zip(original).all(|(channel, baseline)| {
        channel
            .iter()
            .zip(baseline)
            .enumerate()
            .all(|(index, (&value, &baseline))| {
                let identity = index as u16 * 257;
                let minimum = identity.saturating_sub(u16::MAX / 2).min(baseline);
                let maximum = identity.saturating_add(u16::MAX / 2).max(baseline);
                (minimum..=maximum).contains(&value)
            })
    })
}
