use std::ops::Range;
use std::rc::Rc;

use windows_reactor::*;

use crate::temperature::{KELVIN_STEP, NEUTRAL_KELVIN, WARMEST_KELVIN};
use crate::{display, tray};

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

pub struct Panel {
    controller: Rc<display::Controller>,
    displays: Vec<DisplayState>,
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
            Message::ErrorHeightChanged(height) => {
                self.error_height = height;
            }
        }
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
        let warmth = SliderState::from_values(
            selected
                .iter()
                .filter(|display| display.info.warmth.is_some())
                .map(|display| display.warmth),
            NEUTRAL_KELVIN,
            "—",
            " K",
        );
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

        let warmth_control = StackPanel::new().spacing(4.0).children((
            label("Temperature", warmth_label),
            Slider::new()
                .automation_name("Temperature")
                .automation_id("warmth")
                .maximum(f64::from(NEUTRAL_KELVIN))
                .minimum(f64::from(WARMEST_KELVIN))
                .step_frequency(f64::from(KELVIN_STEP))
                .value(f64::from(warmth.value))
                .is_enabled(warmth.available && !loading)
                .on_value_changed(context.callback(Message::Warmth)),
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
            .padding(20.0)
            .background(ThemeBrush::SolidBackground)
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .row_spacing(20.0)
                    .children((display_controls, adjustments, footer)),
            )
    }
}
