use std::cell::{Cell, RefCell};
use std::mem::size_of;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT,
    WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    NOTIFYICONIDENTIFIER, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Error, Result, w};

use crate::display::primary_mouse_button_down;
use crate::winui::RenderedSubscription;

const SUBCLASS_ID: usize = 0xB817;

const DISPLAY_WAKE_TIMER_ID: usize = 0xB819;
const DISPLAY_WAKE_RETRY_MS: u32 = 500;
const DISPLAY_WAKE_RETRIES: u8 = 10;

const STARTUP_TIMER_ID: usize = 0xB81A;
const STARTUP_TIMEOUT_MS: u32 = 2000;

const ADJUSTMENT_TIMER_ID: usize = 0xB81B;
const ADJUSTMENT_IDLE_MS: u32 = 150;

const THUMB_ANIMATION_TIMER_ID: usize = 0xB81C;
const THUMB_ANIMATION_INTERVAL_MS: u32 = 16;

const ICON_ID: u32 = 1;

const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_PANEL: u32 = WM_APP + 2;
const WM_FIRST_FRAME: u32 = WM_APP + 3;
const WM_DISPLAYS_CHANGED: u32 = WM_APP + 4;
const WM_INITIAL_VIEW_READY: u32 = WM_APP + 5;

const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

pub const PANEL_TITLE: &str = "Warmi";
pub const PANEL_WIDTH: f64 = 360.0;
pub const PANEL_HEIGHT: f64 = 286.0;

thread_local! {
    static STARTUP_HOOKS: Cell<Option<StartupHooks>> = const { Cell::new(None) };
}

struct StartupHooks {
    title: HHOOK,
    activation: Option<HHOOK>,
}

pub fn prepare_startup() -> Result<()> {
    let thread = unsafe { GetCurrentThreadId() };
    let title =
        unsafe { SetWindowsHookExW(WH_CALLWNDPROCRET, Some(on_panel_title), None, thread)? };
    let mut hooks = StartupHooks {
        title,
        activation: None,
    };

    if is_autostart() {
        hooks.activation =
            Some(unsafe { SetWindowsHookExW(WH_CBT, Some(block_panel_activation), None, thread)? });
    }

    STARTUP_HOOKS.set(Some(hooks));
    Ok(())
}

unsafe extern "system" fn on_panel_title(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = unsafe { CallNextHookEx(None, code, wparam, lparam) };
    if code < 0 {
        return result;
    }

    let message = unsafe { &*(lparam.0 as *const CWPRETSTRUCT) };
    if message.message == WM_SETTEXT && is_panel(message.hwnd) {
        set_panel_cloaked(message.hwnd, true);
    }

    result
}

unsafe extern "system" fn block_panel_activation(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Reactor activates its window before running the tray effect, even when cloaked.
    if code as u32 == HCBT_ACTIVATE && is_panel(HWND(wparam.0 as *mut _)) {
        return LRESULT(1);
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

impl Drop for StartupHooks {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWindowsHookEx(self.title);
            if let Some(activation) = self.activation {
                let _ = UnhookWindowsHookEx(activation);
            }
        }
    }
}

pub struct Instance(HANDLE);

impl Instance {
    pub fn acquire() -> Result<Option<Self>> {
        let handle = unsafe { CreateMutexW(None, false, w!("Local\\Warmi.Tray"))? };

        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            if !is_autostart()
                && let Ok(hwnd) = unsafe { FindWindowW(None, w!("Warmi")) }
            {
                let _ = unsafe { PostMessageW(Some(hwnd), WM_SHOW_PANEL, WPARAM(0), LPARAM(0)) };
            }

            unsafe {
                let _ = CloseHandle(handle);
            }

            return Ok(None);
        }

        Ok(Some(Self(handle)))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy)]
pub enum Event {
    DisplaysChanged,
    DisplayConfigurationChanged,
    DisplayWake,
    AdjustmentFinished,
    ThumbAnimationFrame,
    Reset,
    Exit,
}

enum Startup {
    WaitingForDisplays,
    WaitingForFrame { _subscription: RenderedSubscription },
    Complete,
}

struct State {
    icon: HICON,
    taskbar_created: u32,
    wake_retries_left: Cell<u8>,
    startup: RefCell<Startup>,
    callback: Box<dyn Fn(Event)>,
}

pub struct Shell {
    hwnd: HWND,
    state: Box<State>,
    display_power: Option<HPOWERNOTIFY>,
    session_notifications: bool,
}

impl Shell {
    pub fn attach(callback: impl Fn(Event) + 'static) -> Result<Self> {
        let _hooks = STARTUP_HOOKS.take();
        let hwnd = find_panel()?;
        let shell = match Self::attach_to_window(hwnd, callback) {
            Ok(shell) => shell,
            Err(error) => {
                set_panel_cloaked(hwnd, false);
                return Err(error);
            }
        };

        let _ = position_panel(hwnd, Some(PANEL_HEIGHT));

        if is_autostart() {
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            set_panel_cloaked(hwnd, false);
            shell.state.startup.replace(Startup::Complete);
        }

        Ok(shell)
    }

    pub fn display_event_waker(&self) -> impl Fn() + Send + use<> {
        let window = self.hwnd.0 as usize;

        move || unsafe {
            let hwnd = HWND(window as *mut _);
            let _ = PostMessageW(Some(hwnd), WM_DISPLAYS_CHANGED, WPARAM(0), LPARAM(0));
        }
    }

    fn attach_to_window(hwnd: HWND, callback: impl Fn(Event) + 'static) -> Result<Self> {
        let state = Box::new(State {
            icon: load_icon()?,
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            wake_retries_left: Cell::new(0),
            startup: RefCell::new(Startup::WaitingForDisplays),
            callback: Box::new(callback),
        });
        let mut shell = Self {
            hwnd,
            state,
            display_power: None,
            session_notifications: false,
        };

        unsafe {
            SetWindowSubclass(
                hwnd,
                Some(window_proc),
                SUBCLASS_ID,
                std::ptr::addr_of!(*shell.state) as usize,
            )
            .ok()?;

            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let style = (style
                & !(WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX).0)
                | WS_POPUP.0;
            SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);

            let extended = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            SetWindowLongPtrW(
                hwnd,
                GWL_EXSTYLE,
                ((extended & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0) as isize,
            );

            let round = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::addr_of!(round).cast(),
                size_of_val(&round) as u32,
            );

            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )?;

            add_icon(hwnd, shell.state.icon)?;

            match RegisterPowerSettingNotification(
                hwnd.into(),
                &GUID_SESSION_DISPLAY_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            ) {
                Ok(handle) => shell.display_power = Some(handle),
                Err(error) => eprintln!("Failed to register display power notifications: {error}"),
            }

            match WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
                Ok(()) => shell.session_notifications = true,
                Err(error) => eprintln!("Failed to register session notifications: {error}"),
            }
        }

        Ok(shell)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        unsafe {
            if self.session_notifications {
                let _ = WTSUnRegisterSessionNotification(self.hwnd);
            }
            if let Some(handle) = self.display_power {
                let _ = UnregisterPowerSettingNotification(handle);
            }

            let _ = KillTimer(Some(self.hwnd), DISPLAY_WAKE_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), STARTUP_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), ADJUSTMENT_TIMER_ID);
            let _ = KillTimer(Some(self.hwnd), THUMB_ANIMATION_TIMER_ID);
            let _ = RemoveWindowSubclass(self.hwnd, Some(window_proc), SUBCLASS_ID);
            let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(self.hwnd, self.state.icon));
            let _ = DestroyIcon(self.state.icon);
        }
    }
}

fn is_panel(hwnd: HWND) -> bool {
    let mut title = [0u16; 64];
    let count = unsafe { GetWindowTextW(hwnd, &mut title) };
    title[..count as usize]
        .iter()
        .copied()
        .eq(PANEL_TITLE.encode_utf16())
}

fn find_panel() -> Result<HWND> {
    unsafe extern "system" fn find(hwnd: HWND, data: LPARAM) -> BOOL {
        if is_panel(hwnd) {
            unsafe {
                *(data.0 as *mut HWND) = hwnd;
            }

            return BOOL(0);
        }

        BOOL(1)
    }

    let mut hwnd = HWND::default();
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(find),
            LPARAM(std::ptr::addr_of_mut!(hwnd) as isize),
        );
    }

    if hwnd.is_invalid() {
        Err(windows::core::Error::new(
            windows::core::HRESULT(0x80004005u32 as i32),
            "WinUI window not found",
        ))
    } else {
        Ok(hwnd)
    }
}

fn icon_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };

    for (slot, character) in data.szTip.iter_mut().zip(PANEL_TITLE.encode_utf16()) {
        *slot = character;
    }

    data
}

fn add_icon(hwnd: HWND, icon: HICON) -> Result<()> {
    let mut data = icon_data(hwnd, icon);
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &data).ok()?;
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data).ok()?;
    }

    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    reference: usize,
) -> LRESULT {
    let state = unsafe { &*(reference as *const State) };

    match message {
        WM_TRAY => {
            match lparam.0 as u32 & 0xffff {
                NIN_SELECT | NIN_KEYSELECT => {
                    show_panel(hwnd, state);
                }
                WM_CONTEXTMENU => {
                    show_menu(hwnd, state);
                }
                _ => {}
            }

            return LRESULT(0);
        }
        WM_SHOW_PANEL => {
            show_panel(hwnd, state);
            return LRESULT(0);
        }
        WM_DISPLAYS_CHANGED => {
            (state.callback)(Event::DisplaysChanged);
            return LRESULT(0);
        }
        WM_INITIAL_VIEW_READY => {
            start_reveal(hwnd, state);
            return LRESULT(0);
        }
        WM_FIRST_FRAME => {
            finish_startup(hwnd, state);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == STARTUP_TIMER_ID => {
            finish_startup(hwnd, state);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == ADJUSTMENT_TIMER_ID => {
            if !primary_mouse_button_down(unsafe { GetCurrentThreadId() }) {
                let _ = unsafe { KillTimer(Some(hwnd), ADJUSTMENT_TIMER_ID) };
                (state.callback)(Event::AdjustmentFinished);
            }

            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == THUMB_ANIMATION_TIMER_ID => {
            (state.callback)(Event::ThumbAnimationFrame);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == DISPLAY_WAKE_TIMER_ID => {
            let remaining = state.wake_retries_left.get();
            if remaining > 0 {
                state.wake_retries_left.set(remaining - 1);
                if remaining == 1 {
                    let _ = unsafe { KillTimer(Some(hwnd), DISPLAY_WAKE_TIMER_ID) };
                }
                (state.callback)(Event::DisplayWake);
            }
            return LRESULT(0);
        }
        WM_POWERBROADCAST => {
            let waking = match wparam.0 as u32 {
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => true,
                PBT_POWERSETTINGCHANGE => unsafe { session_display_is_on(lparam) },
                _ => false,
            };

            if waking {
                restore_after_wake(hwnd, state);
                return LRESULT(1);
            }
        }
        WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_UNLOCK => {
            restore_after_wake(hwnd, state);
        }
        WM_DISPLAYCHANGE => {
            (state.callback)(Event::DisplayConfigurationChanged);
            restore_after_wake(hwnd, state);
        }
        WM_ACTIVATE
            if wparam.0 & 0xffff == WA_INACTIVE as usize
                && matches!(*state.startup.borrow(), Startup::Complete) =>
        unsafe {
            let next = HWND(lparam.0 as *mut _);
            if next.is_invalid() || GetWindowThreadProcessId(next, None) != GetCurrentThreadId() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        },
        WM_KEYDOWN if wparam.0 == 0x1b && matches!(*state.startup.borrow(), Startup::Complete) => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => unsafe {
            let _ = KillTimer(Some(hwnd), DISPLAY_WAKE_TIMER_ID);
            let _ = KillTimer(Some(hwnd), STARTUP_TIMER_ID);
            let _ = KillTimer(Some(hwnd), ADJUSTMENT_TIMER_ID);
            let _ = KillTimer(Some(hwnd), THUMB_ANIMATION_TIMER_ID);
            let _ = RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID);
        },
        _ if state.taskbar_created != 0 && message == state.taskbar_created => {
            let _ = add_icon(hwnd, state.icon);
        }
        _ => {}
    }

    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn restore_after_wake(hwnd: HWND, state: &State) {
    state.wake_retries_left.set(DISPLAY_WAKE_RETRIES);
    unsafe {
        SetTimer(
            Some(hwnd),
            DISPLAY_WAKE_TIMER_ID,
            DISPLAY_WAKE_RETRY_MS,
            None,
        );
    }

    (state.callback)(Event::DisplayWake);
}

unsafe fn session_display_is_on(lparam: LPARAM) -> bool {
    let setting = lparam.0 as *const POWERBROADCAST_SETTING;
    if setting.is_null() {
        return false;
    }

    unsafe {
        if (*setting).PowerSetting != GUID_SESSION_DISPLAY_STATUS
            || (*setting).DataLength != size_of::<u32>() as u32
        {
            return false;
        }

        // The variable-length payload contains a DWORD; 1 means the display is on.
        std::ptr::addr_of!((*setting).Data)
            .cast::<u32>()
            .read_unaligned()
            == 1
    }
}

pub fn show_initial_panel() -> Result<()> {
    let hwnd = find_panel()?;
    unsafe { PostMessageW(Some(hwnd), WM_INITIAL_VIEW_READY, WPARAM(0), LPARAM(0)) }
}

pub fn wait_for_adjustment_to_finish() -> Result<()> {
    let hwnd = find_panel()?;
    let timer = unsafe { SetTimer(Some(hwnd), ADJUSTMENT_TIMER_ID, ADJUSTMENT_IDLE_MS, None) };
    if timer == 0 {
        return Err(Error::from_thread());
    }

    Ok(())
}

pub fn start_thumb_animation() -> Result<()> {
    let hwnd = find_panel()?;
    let timer = unsafe {
        SetTimer(
            Some(hwnd),
            THUMB_ANIMATION_TIMER_ID,
            THUMB_ANIMATION_INTERVAL_MS,
            None,
        )
    };
    if timer == 0 {
        return Err(Error::from_thread());
    }

    Ok(())
}

pub fn stop_thumb_animation() {
    if let Ok(hwnd) = find_panel() {
        let _ = unsafe { KillTimer(Some(hwnd), THUMB_ANIMATION_TIMER_ID) };
    }
}

pub fn resize_panel(height: f64) -> Result<()> {
    position_panel(find_panel()?, Some(height))
}

fn start_reveal(hwnd: HWND, state: &State) {
    if !matches!(*state.startup.borrow(), Startup::WaitingForDisplays) {
        return;
    }

    match wait_for_first_frame(hwnd) {
        Ok(subscription) => {
            state.startup.replace(Startup::WaitingForFrame {
                _subscription: subscription,
            });
        }
        Err(error) => {
            eprintln!("Failed to wait for the first WinUI frame: {error}");
            state.startup.replace(Startup::Complete);
            reveal_panel(hwnd);
        }
    }
}

fn wait_for_first_frame(hwnd: HWND) -> Result<RenderedSubscription> {
    let window = hwnd.0 as usize;
    let subscription = RenderedSubscription::subscribe(move || unsafe {
        // Finish after WinUI returns from its rendering callback.
        PostMessageW(
            Some(HWND(window as *mut _)),
            WM_FIRST_FRAME,
            WPARAM(0),
            LPARAM(0),
        )
    })?;

    if unsafe { SetTimer(Some(hwnd), STARTUP_TIMER_ID, STARTUP_TIMEOUT_MS, None) } == 0 {
        return Err(windows::core::Error::from_thread());
    }

    Ok(subscription)
}

fn finish_startup(hwnd: HWND, state: &State) {
    if !matches!(*state.startup.borrow(), Startup::WaitingForFrame { .. }) {
        return;
    }

    state.startup.replace(Startup::Complete);
    let _ = unsafe { KillTimer(Some(hwnd), STARTUP_TIMER_ID) };
    reveal_panel(hwnd);
}

fn reveal_panel(hwnd: HWND) {
    set_panel_cloaked(hwnd, false);
    activate_panel(hwnd);

    unsafe {
        // Move initial focus from the WinUI controls to the panel itself.
        if IsChild(hwnd, GetFocus()).as_bool() {
            let _ = SetFocus(Some(hwnd));
        }
    }
}

fn set_panel_cloaked(hwnd: HWND, cloaked: bool) {
    let cloaked = BOOL::from(cloaked);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            std::ptr::addr_of!(cloaked).cast(),
            size_of_val(&cloaked) as u32,
        );
    }
}

fn show_panel(hwnd: HWND, state: &State) {
    if matches!(*state.startup.borrow(), Startup::Complete) {
        let _ = position_panel(hwnd, None);
        activate_panel(hwnd);
    }
}

fn position_panel(hwnd: HWND, height: Option<f64>) -> Result<()> {
    unsafe {
        let identity = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        };
        let mut point = POINT::default();
        if let Ok(rect) = Shell_NotifyIconGetRect(&identity) {
            point = POINT {
                x: rect.right,
                y: rect.bottom,
            };
        } else {
            let _ = GetCursorPos(&mut point);
        }

        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return Err(Error::from_thread());
        }

        let scale = f64::from(GetDpiForWindow(hwnd).max(96)) / 96.0;
        let pixels = |dips: f64| (dips * scale).round() as i32;
        let (width, height, flags) = if let Some(height) = height {
            (pixels(PANEL_WIDTH), pixels(height), SWP_NOACTIVATE)
        } else {
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect)?;
            (
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOSIZE,
            )
        };

        let margin = pixels(12.0);
        let x = (info.rcWork.right - width - margin).max(info.rcWork.left);
        let y = (info.rcWork.bottom - height - margin).max(info.rcWork.top);

        SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, width, height, flags)
    }
}

fn is_autostart() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == "--autostart")
}

fn activate_panel(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn show_menu(hwnd: HWND, state: &State) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };

        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Open Warmi"));
        let _ = AppendMenuW(menu, MF_STRING, 2, w!("Reset display settings"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 3, w!("Exit"));

        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        )
        .0;

        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));

        match command {
            1 => {
                show_panel(hwnd, state);
            }
            2 => {
                (state.callback)(Event::Reset);
            }
            3 => {
                (state.callback)(Event::Exit);
            }
            _ => {}
        }
    }
}

fn load_icon() -> Result<HICON> {
    unsafe {
        let module = GetModuleHandleW(None)?;

        let scale = f64::from(GetDpiForSystem()) / 96.0;
        let size = (16.0 * scale).round() as i32;

        let icon = LoadImageW(
            Some(module.into()),
            w!("WARMI_ICON"),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )?;

        Ok(HICON(icon.0))
    }
}
