#![windows_subsystem = "windows"]

mod brightness;
mod display;
mod settings;
mod temperature;
mod tray;
mod ui;
mod winui;

use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::{HSTRING, w};
use windows_reactor::App;

fn main() {
    let instance = match tray::Instance::acquire() {
        Ok(Some(instance)) => instance,
        Ok(None) => return,
        Err(error) => {
            show_error(&error.to_string());
            return;
        }
    };

    let input = ui::PanelInput::start();
    let _ = tray::StartupHook::install().inspect_err(|error| {
        show_error(format!("Failed to prepare the panel for startup: {error}").as_str())
    });

    if let Err(error) = App::run_component::<ui::Panel>(input) {
        show_error(&format!("Failed to start WinUI:\n{error}"));
    }

    drop(instance);
}

fn show_error(message: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            w!("Warmi"),
            MB_OK | MB_ICONERROR,
        );
    }
}
