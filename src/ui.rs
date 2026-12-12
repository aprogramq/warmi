use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::BOOL;
use windows_reactor::*;

use crate::temperature::{KELVIN_STEP, NEUTRAL_KELVIN, WARMEST_KELVIN};
use crate::{display, tray};

const PANEL_PADDING: f64 = 20.0;
const SLIDER_HEIGHT: f64 = 32.0;

const THUMB_RADIUS: f64 = 10.0;
const THUMB_RIGHT_CLICK_RADIUS: f64 = THUMB_RADIUS + 30.0;

const MARKER_RADIUS: f64 = 5.5;
const SNAP_RADIUS_KELVIN: u16 = 300;

const TRACK_LENGTH: f64 = tray::PANEL_WIDTH - 2.0 * (PANEL_PADDING + THUMB_RADIUS);

const TEMPERATURE_RANGE: u16 = NEUTRAL_KELVIN - WARMEST_KELVIN;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ThumbState {
    #[default]
    Normal,
    Hovered,
    Pressed,
    Disabled,
}

impl ThumbState {
    fn diameter(self) -> f64 {
        let scale = match self {
            Self::Normal => 0.86,
            Self::Hovered | Self::Disabled => 1.167,
            Self::Pressed => 0.71,
        };

        12.0 * scale
    }

    fn duration(self) -> Duration {
        match self {
            Self::Normal | Self::Disabled => Duration::from_millis(167),
            Self::Hovered | Self::Pressed => Duration::from_millis(250),
        }
    }

    fn opacity(self) -> f64 {
        match self {
            Self::Normal | Self::Disabled => 1.0,
            Self::Hovered => 0.9,
            Self::Pressed => 0.8,
        }
    }
}

struct ThumbTransition {
    from: f64,
    started: Instant,
}

impl ThumbTransition {
    fn diameter(&self, target: ThumbState, now: Instant) -> f64 {
        let progress = now
            .duration_since(self.started)
            .div_duration_f64(target.duration());

        let t = progress.min(1.0).cbrt();
        let eased = t * t * (3.0 - 2.0 * t);

        self.from + (target.diameter() - self.from) * eased
    }
}

struct DisplayState {
    info: display::DisplayInfo,
    brightness: u8,
    warmth: u16,
    apply_error: Option<String>,
}

enum Selection {
    Display(usize),
    All,
}

#[derive(PartialEq, Eq)]
enum LoadState {
    Starting,
    Refreshing,
    Ready,
}

#[derive(Clone)]
pub enum Message {
    Shell(tray::Event),
    Select(Option<usize>),
    Brightness(f64),
    Warmth(f64),
    TemperaturePressed(PointerEventInfo, u16),
    TemperatureEntered(PointerEventInfo),
    TemperatureMoved(PointerEventInfo),
    TemperatureReleased(PointerEventInfo),
    TemperatureExited,
    TemperatureDragCanceled,
    ErrorHeightChanged(f64),
    Refresh,
    Reset,
    Exit,
}

#[derive(Clone)]
pub struct PanelInput(Rc<display::Controller>);

impl PanelInput {
    pub fn start() -> Self {
        Self(Rc::new(display::Controller::start()))
    }
}

impl PartialEq for PanelInput {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

struct TemperatureDrag {
    offset: f64,
    ignored_marker: Option<u16>,
}

pub struct Panel {
    controller: Rc<display::Controller>,
    displays: Vec<DisplayState>,
    temperature_markers: Vec<u16>,
    temperature_slider: ElementRef<Slider>,
    temperature_drag: Option<TemperatureDrag>,
    temperature_pointer: Option<PointerEventInfo>,
    thumb_state: ThumbState,
    thumb_transition: Option<ThumbTransition>,
    selection: Selection,
    load_state: LoadState,
    refresh_error: Option<String>,
    adjusting: bool,
    error_height: f64,
    error_container: ElementRef<Grid>,
    _error_layout: ElementObservation,
}

impl Panel {
    fn is_loading(&self) -> bool {
        self.load_state != LoadState::Ready
    }

    fn error_message(&self, selected: &[DisplayState]) -> String {
        if self.adjusting || self.is_loading() {
            return String::new();
        }

        let mut messages = Vec::new();

        if let Some(error) = &self.refresh_error {
            messages.push(format!("Failed to refresh displays: {error}"));
        }

        for display in selected {
            if let Some(error) = &display.apply_error {
                messages.push(format!("{}: {error}", display.info.name));
            }
        }

        messages.join("\n")
    }

    fn select(&mut self, index: usize) {
        if self.is_loading() {
            return;
        }

        let display_count = self.displays.len();

        if index < display_count {
            self.selection = Selection::Display(index);
        } else if index == display_count && display_count > 1 {
            self.selection = Selection::All;
        }
    }

    fn selected_indices(&self) -> Range<usize> {
        match self.selection {
            Selection::Display(index) if index < self.displays.len() => index..index + 1,
            Selection::Display(_) => 0..0,
            Selection::All => 0..self.displays.len(),
        }
    }

    fn receive_display_events(&mut self) {
        for event in self.controller.take_events() {
            match event {
                display::Event::TemperatureMarkersLoaded(mut markers) => {
                    markers.retain(|value| {
                        (WARMEST_KELVIN..=NEUTRAL_KELVIN).contains(value)
                            && value.is_multiple_of(KELVIN_STEP)
                    });
                    markers.sort_unstable();
                    markers.dedup();

                    self.temperature_markers = markers;
                }
                display::Event::Refreshed(result) => {
                    self.load_state = LoadState::Ready;

                    match result {
                        Ok(displays) => {
                            self.refresh_error = None;
                            self.update_displays(displays);
                        }
                        Err(error) => {
                            eprintln!("Failed to refresh displays: {error}");
                            self.refresh_error = Some(error);
                        }
                    }
                }
                display::Event::Applied {
                    index,
                    result,
                    warmth,
                } => {
                    if let Some(display) = self.displays.get_mut(index) {
                        display.apply_error = result.err();
                        display.info.warmth = warmth;
                    }
                }
                display::Event::WarmthRestored { index, warmth } => {
                    if let Some(display) = self.displays.get_mut(index) {
                        display.info.warmth = Some(warmth);
                    }
                }
            }
        }
    }

    fn update_displays(&mut self, displays: Vec<display::DisplayInfo>) {
        self.selection = match self.selection {
            _ if self.displays.is_empty() && displays.len() > 1 => Selection::All,
            Selection::Display(index) => {
                let index = self.displays.get(index).and_then(|selected| {
                    displays.iter().position(|info| info.id == selected.info.id)
                });

                Selection::Display(index.unwrap_or(0))
            }
            Selection::All if displays.len() > 1 => Selection::All,
            Selection::All => Selection::Display(0),
        };

        self.displays = displays
            .into_iter()
            .map(|info| DisplayState {
                brightness: info.brightness.unwrap_or(100),
                warmth: info
                    .warmth
                    .map_or(NEUTRAL_KELVIN, |warmth| warmth.requested),
                info,
                apply_error: None,
            })
            .collect();
    }

    fn refresh(&mut self) {
        if self.is_loading() {
            return;
        }

        self.load_state = LoadState::Refreshing;
        self.refresh_error = None;
        self.controller.refresh();
    }

    fn begin_adjustment(&mut self) {
        self.refresh_error = None;
        self.adjusting = tray::wait_for_adjustment_to_finish()
            .inspect_err(|error| eprintln!("Failed to start the adjustment timer: {error}"))
            .is_ok();
    }

    fn set_brightness(&mut self, value: u8) {
        if self.is_loading() {
            return;
        }

        self.begin_adjustment();

        for index in self.selected_indices() {
            let display = &mut self.displays[index];

            if display.info.brightness.is_none()
                || (display.brightness == value && display.apply_error.is_none())
            {
                continue;
            }

            display.brightness = value;
            display.apply_error = None;

            self.controller.brightness(index, value);
        }
    }

    fn set_warmth(&mut self, value: u16) {
        if self.is_loading() {
            return;
        }

        self.begin_adjustment();

        for index in self.selected_indices() {
            let display = &mut self.displays[index];

            if display.info.warmth.is_none()
                || (display.warmth == value && display.apply_error.is_none())
            {
                continue;
            }

            display.warmth = value;
            display.apply_error = None;

            self.controller.warmth(index, value);
        }
    }

    fn nearest_marker(&self, kelvin: u16) -> Option<u16> {
        self.temperature_markers
            .iter()
            .copied()
            .min_by_key(|marker| marker.abs_diff(kelvin))
            .filter(|&marker| within_snap_range(kelvin, marker))
    }

    fn drag_temperature(&mut self, x: f64) {
        let Some(drag) = &mut self.temperature_drag else {
            return;
        };

        let kelvin = temperature_at(x - drag.offset);
        if let Some(marker) = drag.ignored_marker
            && !within_snap_range(kelvin, marker)
        {
            drag.ignored_marker = None;
        }

        let ignored_marker = drag.ignored_marker;
        let snapped = self
            .nearest_marker(kelvin)
            .filter(|&marker| Some(marker) != ignored_marker)
            .unwrap_or(kelvin);

        self.set_warmth(snapped);
    }

    fn temperature_state(&self) -> SliderState {
        SliderState::from_values(
            self.displays[self.selected_indices()]
                .iter()
                .filter(|display| display.info.warmth.is_some())
                .map(|display| display.warmth),
            NEUTRAL_KELVIN,
            "—",
            " K",
        )
    }

    fn update_thumb_animation(&mut self) {
        if self.temperature_markers.is_empty() {
            if self.thumb_transition.take().is_some() {
                tray::stop_thumb_animation();
            }

            self.thumb_state = ThumbState::Normal;
            return;
        }

        let warmth = self.temperature_state();
        let target = if self.is_loading() || !warmth.available {
            ThumbState::Disabled
        } else if self.temperature_drag.is_some() {
            ThumbState::Pressed
        } else if self.temperature_pointer.is_some_and(|pointer| {
            (pointer.x - temperature_x(warmth.stepped_temperature()))
                .hypot(pointer.y - SLIDER_HEIGHT / 2.0)
                <= THUMB_RADIUS
        }) {
            ThumbState::Hovered
        } else {
            ThumbState::Normal
        };

        let now = Instant::now();
        if target != self.thumb_state {
            let from = self.thumb_diameter(now);
            self.thumb_state = target;

            if animations_enabled()
                && (self.thumb_transition.is_some() || tray::start_thumb_animation().is_ok())
            {
                self.thumb_transition = Some(ThumbTransition { from, started: now });
            } else if self.thumb_transition.take().is_some() {
                tray::stop_thumb_animation();
            }
        } else if self
            .thumb_transition
            .as_ref()
            .is_some_and(|transition| now.duration_since(transition.started) >= target.duration())
        {
            self.thumb_transition = None;
            tray::stop_thumb_animation();
        }
    }

    fn thumb_diameter(&self, now: Instant) -> f64 {
        self.thumb_transition
            .as_ref()
            .map_or(self.thumb_state.diameter(), |transition| {
                transition.diameter(self.thumb_state, now)
            })
    }

    fn temperature_pressed(&mut self, pointer: PointerEventInfo, current: u16) {
        if self.is_loading() {
            return;
        }

        let distance =
            |kelvin| (pointer.x - temperature_x(kelvin)).hypot(pointer.y - SLIDER_HEIGHT / 2.0);

        if pointer.is_left_button_pressed && !self.temperature_markers.is_empty() {
            let _ = self.temperature_slider.request_focus();

            let drag = if distance(current) <= THUMB_RADIUS {
                TemperatureDrag {
                    offset: pointer.x - temperature_x(current),
                    ignored_marker: self.nearest_marker(current),
                }
            } else {
                TemperatureDrag {
                    offset: 0.0,
                    ignored_marker: None,
                }
            };

            self.temperature_drag = Some(drag);
            self.drag_temperature(pointer.x);

            if !pointer.capture_succeeded {
                self.temperature_drag = None;
            }

            return;
        }

        if !pointer.is_right_button_pressed {
            return;
        }

        let clicked_marker = self
            .temperature_markers
            .iter()
            .copied()
            .find(|&marker| distance(marker) <= MARKER_RADIUS + 1.0);

        let target = if distance(current) <= THUMB_RADIUS {
            current
        } else if let Some(marker) = clicked_marker {
            marker
        } else if distance(current) <= THUMB_RIGHT_CLICK_RADIUS {
            current
        } else {
            return;
        };

        if self.temperature_markers.contains(&target) {
            self.temperature_markers.retain(|&marker| marker != target);
        } else {
            self.temperature_markers.push(current);
        }

        self.controller
            .set_temperature_markers(self.temperature_markers.clone());
    }

    fn reset(&mut self) {
        if self.is_loading() {
            return;
        }

        self.refresh_error = None;

        for index in self.selected_indices() {
            let display = &mut self.displays[index];

            display.brightness = display.info.reset_brightness.unwrap_or(100);
            display.warmth = NEUTRAL_KELVIN;
            display.apply_error = None;

            self.controller.reset(index);
        }
    }
}
struct SliderState {
    value: u16,
    label: String,
    available: bool,
}

impl SliderState {
    fn stepped_temperature(&self) -> u16 {
        (self.value + KELVIN_STEP / 2) / KELVIN_STEP * KELVIN_STEP
    }

    fn from_values(
        mut values: impl Iterator<Item = u16>,
        unavailable_value: u16,
        unavailable_label: &str,
        unit: &str,
    ) -> Self {
        let Some(first) = values.next() else {
            return Self {
                value: unavailable_value,
                label: unavailable_label.to_string(),
                available: false,
            };
        };

        let mut total = u32::from(first);
        let mut count = 1;
        let mut mixed = false;

        for value in values {
            total += u32::from(value);
            count += 1;

            if value != first {
                mixed = true;
            }
        }

        let value = ((total + count / 2) / count) as u16;
        let label = if mixed {
            "Mixed".to_string()
        } else {
            format!("{value}{unit}")
        };

        Self {
            value,
            label,
            available: true,
        }
    }
}

impl Component for Panel {
    type Input = PanelInput;
    type Message = Message;

    fn create(input: &PanelInput, context: &ComponentContext<Self>) -> Self {
        let sender = context.sender();

        let error_container = ElementRef::<Grid>::new();
        let error_layout = error_container.observe_composition_host(move |event| {
            let height = match event {
                CompositionHostEvent::Ready { height, .. }
                | CompositionHostEvent::Metrics { height, .. } => height,
            };

            let _ = sender.send(Message::ErrorHeightChanged(height.ceil()));
        });

        let mut panel = Self {
            controller: Rc::clone(&input.0),
            displays: Vec::new(),
            temperature_markers: Vec::new(),
            temperature_slider: ElementRef::new(),
            temperature_drag: None,
            temperature_pointer: None,
            thumb_state: ThumbState::Normal,
            thumb_transition: None,
            selection: Selection::Display(0),
            load_state: LoadState::Starting,
            refresh_error: None,
            adjusting: false,
            error_height: 0.0,
            error_container,
            _error_layout: error_layout,
        };

        panel.receive_display_events();

        panel
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Shell(tray::Event::DisplaysChanged) => {
                self.receive_display_events();
            }
            Message::Shell(tray::Event::DisplayWake) => {
                self.controller.restore_warmth();
            }
            Message::Shell(tray::Event::AdjustmentFinished) => {
                self.adjusting = false;
            }
            Message::Shell(tray::Event::ThumbAnimationFrame) => {}
            Message::Shell(tray::Event::Reset) | Message::Reset => {
                self.reset();
            }
            Message::Shell(tray::Event::Exit) | Message::Exit => {
                let _ = context.window().request_close();
            }
            Message::Shell(tray::Event::DisplayConfigurationChanged) | Message::Refresh => {
                self.refresh();
            }
            Message::Select(Some(index)) => {
                self.select(index);
            }
            Message::Select(None) => {}
            Message::Brightness(value) => {
                self.set_brightness(value.round().clamp(0.0, 100.0) as u8);
            }
            Message::Warmth(value) => {
                let kelvin = (value.round() as u16).clamp(WARMEST_KELVIN, NEUTRAL_KELVIN);
                self.set_warmth(kelvin);
            }
            Message::TemperaturePressed(pointer, current) => {
                self.temperature_pointer = Some(pointer);
                self.temperature_pressed(pointer, current);
            }
            Message::TemperatureEntered(pointer) => {
                self.temperature_pointer = Some(pointer);
            }
            Message::TemperatureMoved(pointer) => {
                self.temperature_pointer = Some(pointer);
                if pointer.is_left_button_pressed {
                    self.drag_temperature(pointer.x);
                }
            }
            Message::TemperatureReleased(pointer) => {
                self.temperature_drag = None;
                self.temperature_pointer = Some(pointer);
            }
            Message::TemperatureExited => {
                self.temperature_pointer = None;
            }
            Message::TemperatureDragCanceled => {
                if self.temperature_drag.take().is_some() {
                    self.temperature_pointer = None;
                }
            }
            Message::ErrorHeightChanged(height) => {
                self.error_height = height;
            }
        }

        self.update_thumb_animation();
    }

    fn view(&self, _: &PanelInput, context: &mut ViewContext<Self>) -> View {
        context.window_title(tray::PANEL_TITLE);
        context.window_visuals(
            WindowVisuals::new()
                .client_size(tray::PANEL_WIDTH, tray::PANEL_HEIGHT)
                .backdrop(WindowBackdrop::Acrylic),
        );

        let sender = context.sender();
        let controller = Rc::clone(&self.controller);

        context.use_effect("tray", true, move || {
            match tray::Shell::attach(move |event| {
                let _ = sender.send(Message::Shell(event));
            }) {
                Ok(shell) => {
                    controller.set_event_waker(Some(Box::new(shell.display_event_waker())));
                    Some(Box::new(move || {
                        controller.set_event_waker(None);
                        drop(shell);
                    }))
                }
                Err(error) => {
                    eprintln!("Failed to create tray icon: {error}");
                    None
                }
            }
        });

        let loading = self.is_loading();

        let selected = &self.displays[self.selected_indices()];
        let mut panel_height = tray::PANEL_HEIGHT;

        let error_message = self.error_message(selected);
        if !error_message.is_empty() {
            panel_height += self.error_height;
        }

        context.use_effect("panel height", panel_height, move || {
            if let Err(error) = tray::resize_panel(panel_height) {
                eprintln!("Failed to resize the panel: {error}");
            }

            None
        });

        if self.load_state != LoadState::Starting {
            context.use_effect("show panel", true, || {
                if let Err(error) = tray::show_initial_panel() {
                    eprintln!("Failed to show the panel: {error}");
                }

                None
            });
        }

        let brightness = SliderState::from_values(
            selected
                .iter()
                .filter(|display| display.info.brightness.is_some())
                .map(|display| u16::from(display.brightness)),
            selected
                .first()
                .map_or(100, |display| u16::from(display.brightness)),
            "—",
            "%",
        );
        let warmth = self.temperature_state();
        let current = warmth.stepped_temperature();
        let warmth_limit = selected
            .iter()
            .filter_map(|display| {
                display.info.warmth.filter(|applied| {
                    applied.requested == display.warmth && applied.effective != applied.requested
                })
            })
            .map(|applied| applied.effective)
            .max();
        let warmth_label =
            warmth_limit.map_or(warmth.label, |limit| format!("{limit} K (Windows limit)"));

        let brightness_control = StackPanel::new().spacing(4.0).children((
            label("Brightness", brightness.label),
            Slider::new()
                .automation_name("Brightness")
                .automation_id("brightness")
                .minimum(0.0)
                .maximum(100.0)
                .step_frequency(1.0)
                .value(f64::from(brightness.value))
                .is_enabled(brightness.available && !loading)
                .on_value_changed(context.callback(Message::Brightness)),
        ));

        let has_markers = !self.temperature_markers.is_empty();
        let temperature_slider = Slider::new()
            .element_ref(&self.temperature_slider)
            .opacity(if has_markers { 0.0 } else { 1.0 })
            .height(SLIDER_HEIGHT)
            .automation_name("Temperature")
            .automation_id("warmth")
            .maximum(f64::from(NEUTRAL_KELVIN))
            .minimum(f64::from(WARMEST_KELVIN))
            .step_frequency(f64::from(KELVIN_STEP))
            .value(f64::from(current))
            .is_enabled(warmth.available && !loading)
            .on_value_changed(context.callback(Message::Warmth));

        let magnetic = has_markers && warmth.available && !loading;
        let (rail, thumb) = if has_markers {
            (
                temperature_rail(current, magnetic),
                temperature_thumb(
                    current,
                    self.thumb_state,
                    self.thumb_diameter(Instant::now()),
                ),
            )
        } else {
            (View::empty(), View::empty())
        };

        let pointer_layer = if magnetic {
            Border::new()
                .background(Color::transparent())
                .content(View::empty())
        } else {
            View::empty()
        };
        let tooltip = if magnetic && self.temperature_drag.is_some() {
            temperature_tooltip(current)
        } else {
            View::empty()
        };

        let track = Border::new()
            .background(Color::transparent())
            .capture_pointer_on_press(magnetic)
            .on_pointer_pressed(
                context.callback(move |pointer| Message::TemperaturePressed(pointer, current)),
            )
            .on_pointer_entered(context.callback(Message::TemperatureEntered))
            .on_pointer_moved(context.callback(Message::TemperatureMoved))
            .on_pointer_exited(context.callback(|_| Message::TemperatureExited))
            .on_pointer_released(context.callback(Message::TemperatureReleased))
            .on_pointer_capture_lost(context.message(Message::TemperatureDragCanceled))
            .on_pointer_canceled(context.message(Message::TemperatureDragCanceled))
            .content(Grid::new().children((
                temperature_slider,
                rail,
                marker_layer(&self.temperature_markers),
                thumb,
                pointer_layer,
                tooltip,
            )));

        let warmth_control = StackPanel::new().spacing(4.0).children((
            label("Temperature", warmth_label),
            track,
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .children((
                    TextBlock::new()
                        .text("Warmer")
                        .font_size(12.0)
                        .opacity(0.65),
                    TextBlock::new()
                        .text("Neutral")
                        .font_size(12.0)
                        .opacity(0.65)
                        .grid_column(1),
                )),
        ));

        let error_block = if error_message.is_empty() {
            View::empty()
        } else {
            Border::new()
                .margin(Thickness::new(0.0, 12.0, 0.0, 0.0))
                .padding(4.0)
                .corner_radius(4.0)
                .background(ThemeBrush::SystemCriticalBackground)
                .content(
                    ScrollViewer::new()
                        .max_height(36.0)
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .content(
                            TextBlock::new()
                                .text(error_message)
                                .text_wrapping(TextWrapping::Wrap),
                        ),
                )
        };

        let sliders = StackPanel::new()
            .spacing(12.0)
            .children((brightness_control, warmth_control));

        let error_container = Grid::new()
            .element_ref(&self.error_container)
            .children((error_block,));

        let adjustments = StackPanel::new()
            .grid_row(1)
            .children((sliders, error_container));

        let footer = Grid::new()
            .grid_row(2)
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .children((
                Button::new()
                    .is_enabled(!selected.is_empty() && !loading)
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .on_click(context.message(Message::Reset))
                    .content("Reset"),
                Button::new()
                    .grid_column(1)
                    .on_click(context.message(Message::Exit))
                    .content("Exit"),
            ));

        let display_count = self.displays.len();
        let mut display_names: Vec<String> = self
            .displays
            .iter()
            .map(|display| display.info.name.clone())
            .collect();

        if display_count > 1 {
            display_names.push("All displays".to_string());
        }

        let selected_index = match self.selection {
            Selection::Display(index) => index,
            Selection::All => display_count,
        };

        let display_controls = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(8.0)
            .children((
                ComboBox::new()
                    .automation_name("Display")
                    .items_source(display_names)
                    .selected_index((!selected.is_empty()).then_some(selected_index))
                    .placeholder_text(if loading {
                        "Searching for displays…"
                    } else if self.refresh_error.is_some() {
                        "Displays unavailable"
                    } else {
                        "No displays found"
                    })
                    .is_enabled(display_count > 1 && !loading)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .on_selection_changed(context.callback(Message::Select)),
                Button::new()
                    .grid_column(1)
                    .height(32.0)
                    .automation_name("Refresh")
                    .is_enabled(!loading)
                    .on_click(context.message(Message::Refresh))
                    .content(Viewbox::new().width(14.0).height(14.0).slot(
                        ViewboxSlot::Child,
                        SymbolIcon::new().symbol(Symbol::Refresh),
                    ))
                    .tooltip("Refresh"),
            ));

        Border::new()
            .padding(PANEL_PADDING)
            .background(ThemeBrush::SolidBackground)
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .row_spacing(20.0)
                    .children((display_controls, adjustments, footer)),
            )
    }
}

fn temperature_x(kelvin: u16) -> f64 {
    let position = f64::from(kelvin - WARMEST_KELVIN) / f64::from(TEMPERATURE_RANGE);
    THUMB_RADIUS + position * TRACK_LENGTH
}

fn temperature_at(x: f64) -> u16 {
    let position = ((x - THUMB_RADIUS) / TRACK_LENGTH).clamp(0.0, 1.0);
    let steps = position * f64::from(TEMPERATURE_RANGE) / f64::from(KELVIN_STEP);

    WARMEST_KELVIN + steps.round() as u16 * KELVIN_STEP
}

fn temperature_tooltip(current: u16) -> View {
    let track_center = THUMB_RADIUS + TRACK_LENGTH / 2.0;
    let offset = temperature_x(current) - track_center;

    Border::new()
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Top)
        .margin(Thickness::new(offset, -44.0, -offset, 0.0))
        .background(ThemeBrush::SolidBackground)
        .border_brush(ThemeBrush::CardStroke)
        .border_thickness(1.0)
        .corner_radius(4.0)
        .content(
            Border::new()
                .background(ThemeBrush::CardBackground)
                .corner_radius(3.0)
                .padding(Thickness::new(8.0, 3.0, 8.0, 5.0))
                .content(
                    TextBlock::new()
                        .text(current.to_string())
                        .font_size(15.0)
                        .font_weight(FontWeight::NORMAL)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                ),
        )
}

fn within_snap_range(current: u16, marker: u16) -> bool {
    current.abs_diff(marker) <= SNAP_RADIUS_KELVIN
}

fn temperature_rail(current: u16, enabled: bool) -> View {
    let rail = Border::new()
        .corner_radius(2.0)
        .background(ThemeBrush::PrimaryText)
        .opacity(0.55)
        .content(View::empty());
    let fill = Border::new()
        .width(temperature_x(current))
        .horizontal_alignment(HorizontalAlignment::Left)
        .corner_radius(2.0)
        .background(ThemeBrush::Accent)
        .content(View::empty());

    Grid::new()
        .height(4.0)
        .vertical_alignment(VerticalAlignment::Center)
        .opacity(if enabled { 1.0 } else { 0.4 })
        .children((rail, fill))
}

fn animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::addr_of_mut!(enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS::default(),
        )
    };

    result.is_err() || enabled.as_bool()
}

fn temperature_thumb(current: u16, state: ThumbState, diameter: f64) -> View {
    let left = temperature_x(current) - THUMB_RADIUS;
    let normal_diameter = ThumbState::Normal.diameter();
    let center_brush = if state == ThumbState::Disabled {
        ThemeBrush::CardStroke
    } else {
        ThemeBrush::Accent
    };

    Border::new()
        .width(2.0 * THUMB_RADIUS)
        .height(2.0 * THUMB_RADIUS)
        .corner_radius(THUMB_RADIUS)
        .background(Color::rgb(69, 69, 69))
        .horizontal_alignment(HorizontalAlignment::Left)
        .vertical_alignment(VerticalAlignment::Center)
        .margin(Thickness::new(left, 0.0, 0.0, 0.0))
        .content(
            Border::new()
                .width(normal_diameter)
                .height(normal_diameter)
                .corner_radius(normal_diameter / 2.0)
                .scale(diameter / normal_diameter)
                .background(center_brush)
                .opacity(state.opacity())
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .content(View::empty()),
        )
}

fn marker_layer(markers: &[u16]) -> View {
    let dots = markers.iter().map(|&kelvin| {
        let left = temperature_x(kelvin) - MARKER_RADIUS;

        let dot = Border::new()
            .width(2.0 * MARKER_RADIUS)
            .height(2.0 * MARKER_RADIUS)
            .corner_radius(MARKER_RADIUS)
            .border_thickness(2.0)
            .border_brush(Color::rgb(96, 96, 96))
            .background(Color::rgb(76, 194, 255))
            .horizontal_alignment(HorizontalAlignment::Left)
            .margin(Thickness::new(left, 0.0, 0.0, 0.0))
            .content(View::empty());

        (u32::from(kelvin), dot)
    });

    Grid::new()
        .vertical_alignment(VerticalAlignment::Center)
        .keyed_children(dots)
}

fn label(title: &str, value: String) -> View {
    Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .children((
            TextBlock::new()
                .text(title)
                .font_weight(FontWeight::SEMI_BOLD),
            TextBlock::new().text(value).grid_column(1).opacity(0.7),
        ))
}
