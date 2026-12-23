use std::env;
use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, EnumDisplayMonitors, GetDC,
    GetDIBits, GetMonitorInfoW, GetObjectW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITORINFOEXW, MonitorFromWindow, ReleaseDC,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_INBOUND};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE, EnumWindows,
    GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetIconInfo, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, ICONINFO, IsWindowVisible, OBJID_WINDOW, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
    WINEVENT_OUTOFCONTEXT, WS_CAPTION, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_STATICEDGE,
    WS_EX_TOOLWINDOW, WS_EX_WINDOWEDGE, WS_THICKFRAME,
};
use windows::core::{BOOL, HSTRING, PWSTR};
use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

#[derive(Clone)]
pub struct Window {
    pub id: isize,
    pub title: String,
    pub path: PathBuf,
    pub display: String,
    pub borderless: bool,
}

#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub struct Display {
    pub name: String,
    pub rect: Rect,
    pub dpi: u32,
}

pub struct Icon {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

const FRAME: isize = (WS_CAPTION.0 | WS_THICKFRAME.0) as isize;
const EDGES: isize =
    (WS_EX_DLGMODALFRAME.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0 | WS_EX_WINDOWEDGE.0) as isize;
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

static CHANGED: AtomicBool = AtomicBool::new(false);
static WAKE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

pub struct Before {
    style: isize,
    extended: isize,
    rect: Rect,
}

fn handle(window: isize) -> HWND {
    HWND(window as *mut c_void)
}

unsafe extern "system" fn each_window(window: HWND, list: LPARAM) -> BOOL {
    // SAFETY: list points to the vector in windows()
    unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
    true.into()
}

unsafe extern "system" fn each_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    list: LPARAM,
) -> BOOL {
    // SAFETY: list points to the vector in displays()
    unsafe { (*(list.0 as *mut Vec<HMONITOR>)).push(monitor) };
    true.into()
}

pub fn windows() -> Vec<Window> {
    let mut handles: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(each_window), LPARAM(&raw mut handles as isize)) };
    handles.into_iter().filter_map(window).collect()
}

fn window(handle: HWND) -> Option<Window> {
    let mut cloaked = 0u32;
    let mut title = [0u16; 256];
    let mut process = 0;
    let (length, extended, style, monitor) = unsafe {
        let _ = DwmGetWindowAttribute(handle, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        let owner = GetWindow(handle, GW_OWNER);
        let dialog = owner.is_ok_and(|owner| IsWindowVisible(owner).as_bool());
        if dialog || !IsWindowVisible(handle).as_bool() {
            return None;
        }
        GetWindowThreadProcessId(handle, Some(&mut process));
        (
            GetWindowTextW(handle, &mut title) as usize,
            GetWindowLongPtrW(handle, GWL_EXSTYLE),
            GetWindowLongPtrW(handle, GWL_STYLE),
            MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST),
        )
    };
    let title = String::from_utf16_lossy(&title[..length]);
    // cloaked: on another desktop, or a store app in the background
    let hidden = cloaked != 0 || extended & WS_EX_TOOLWINDOW.0 as isize != 0;
    if hidden || title.is_empty() || title == "Program Manager" || process == std::process::id() {
        return None;
    }
    Some(Window {
        id: handle.0 as isize,
        title,
        path: path(process)?,
        display: display(monitor)?.name,
        borderless: style & FRAME == 0,
    })
}

fn path(process: u32) -> Option<PathBuf> {
    let mut name = [0u16; 1024];
    let mut length = name.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let found = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(name.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        found.ok()?;
    }
    Some(OsString::from_wide(&name[..length as usize]).into())
}

// windows 10 does not redraw a title bar that turns dark after the window shows until the focus
// changes, and 11 fades it
pub fn darken(window: &impl HasWindowHandle) {
    let Ok(RawWindowHandle::Win32(window)) = window.window_handle().map(|window| window.as_raw())
    else {
        return;
    };
    let dark = BOOL::from(true);
    let attribute = DWMWA_USE_IMMERSIVE_DARK_MODE;
    let window = handle(window.hwnd.get());
    let _ = unsafe { DwmSetWindowAttribute(window, attribute, (&raw const dark).cast(), 4) };
}

pub fn active() -> Option<isize> {
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then_some(window.0 as isize)
}

pub fn displays() -> Vec<Display> {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let list = LPARAM(&raw mut monitors as isize);
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(each_monitor), list) };
    let mut displays: Vec<Display> = monitors.into_iter().filter_map(display).collect();
    displays.sort_by(|a, b| (a.name.len(), &a.name).cmp(&(b.name.len(), &b.name)));
    displays
}

fn display(monitor: HMONITOR) -> Option<Display> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let (mut dpi, mut vertical) = (0, 0);
    let found = unsafe {
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical);
        GetMonitorInfoW(monitor, (&raw mut info).cast())
    };
    let RECT {
        left,
        top,
        right,
        bottom,
    } = info.monitorInfo.rcMonitor;
    let name = info.szDevice.split(|unit| *unit == 0).next()?;
    found.as_bool().then(|| Display {
        name: String::from_utf16_lossy(name),
        rect: Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        },
        dpi,
    })
}

// a console ignores a move that comes with a size over its limit
fn place(window: HWND, rect: Option<Rect>) -> windows::core::Result<()> {
    let flags = SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE;
    unsafe {
        match rect {
            Some(Rect {
                x,
                y,
                width,
                height,
            }) => {
                SetWindowPos(window, None, x, y, 0, 0, flags | SWP_NOSIZE)?;
                SetWindowPos(window, None, x, y, width, height, flags)
            }
            None => SetWindowPos(window, None, 0, 0, 0, 0, flags | SWP_NOMOVE | SWP_NOSIZE),
        }
    }
}

fn outside(window: HWND) -> windows::core::Result<Rect> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect)? };
    Ok(Rect {
        x: rect.left,
        y: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    })
}

pub fn strip(window: isize, display: Rect, fill: bool) -> Result<(Before, bool)> {
    let window = handle(window);
    let mut drawn = RECT::default();
    let before = unsafe {
        GetClientRect(window, &mut drawn)?;
        let before = Before {
            style: GetWindowLongPtrW(window, GWL_STYLE),
            extended: GetWindowLongPtrW(window, GWL_EXSTYLE),
            rect: outside(window)?,
        };
        SetWindowLongPtrW(window, GWL_STYLE, before.style & !FRAME);
        SetWindowLongPtrW(window, GWL_EXSTYLE, before.extended & !EDGES);
        before
    };
    let target = match fill {
        true => display,
        false => Rect {
            x: display.x + (display.width - drawn.right) / 2,
            y: display.y + (display.height - drawn.bottom) / 2,
            width: drawn.right,
            height: drawn.bottom,
        },
    };
    place(window, Some(target))?;
    let placed = outside(window)?;
    let fits = (placed.width, placed.height) == (target.width, target.height);
    Ok((before, fits))
}

pub fn restore(window: isize, before: Option<Before>) -> Result<()> {
    let window = handle(window);
    unsafe {
        match &before {
            Some(before) => {
                SetWindowLongPtrW(window, GWL_STYLE, before.style);
                SetWindowLongPtrW(window, GWL_EXSTYLE, before.extended);
            }
            None => {
                let style = GetWindowLongPtrW(window, GWL_STYLE);
                SetWindowLongPtrW(window, GWL_STYLE, style | FRAME);
            }
        }
    }
    Ok(place(window, before.map(|before| before.rect))?)
}

pub fn icon(path: &Path) -> Option<Icon> {
    let mut info = SHFILEINFOW::default();
    let mut parts = ICONINFO::default();
    let mut bitmap = BITMAP::default();
    let mut header = BITMAPINFO::default();
    let (mut rgba, lines) = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        let found = GetIconInfo(info.hIcon, &mut parts);
        let _ = DestroyIcon(info.hIcon);
        found.ok()?;
        GetObjectW(
            parts.hbmColor.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut bitmap).cast()),
        );
        header.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bitmap.bmWidth,
            // negative: top row first
            biHeight: -bitmap.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        let mut rgba = vec![0u8; (bitmap.bmWidth * bitmap.bmHeight * 4) as usize];
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            parts.hbmColor,
            0,
            bitmap.bmHeight as u32,
            Some(rgba.as_mut_ptr().cast()),
            &mut header,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        let _ = DeleteObject(parts.hbmColor.into());
        let _ = DeleteObject(parts.hbmMask.into());
        (rgba, lines)
    };
    if lines == 0 {
        return None;
    }
    // an old icon has no alpha
    let opaque = rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0);
    for pixel in rgba.as_chunks_mut::<4>().0 {
        // windows gives blue first
        pixel.swap(0, 2);
        if opaque {
            pixel[3] = 255;
        }
    }
    Some(Icon {
        size: [bitmap.bmWidth as usize, bitmap.bmHeight as usize],
        rgba,
    })
}

fn command() -> Option<String> {
    let app = env::current_exe().ok()?;
    Some(format!("\"{}\" --hidden", app.display()))
}

pub fn startup() -> bool {
    let run = CURRENT_USER.open(RUN);
    let saved = run.and_then(|run| run.get_string("ihateborders")).ok();
    saved
        .zip(command())
        .is_some_and(|(saved, now)| saved.eq_ignore_ascii_case(&now))
}

pub fn set_startup(enabled: bool) -> Result<()> {
    let run = CURRENT_USER.create(RUN)?;
    match command() {
        Some(command) if enabled => run.set_string("ihateborders", command)?,
        _ => run.remove_value("ihateborders")?,
    }
    Ok(())
}

pub fn version() -> String {
    let Ok(windows) = LOCAL_MACHINE.open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") else {
        return String::new();
    };
    let build = windows.get_string("CurrentBuild").unwrap_or_default();
    let patch = windows.get_u32("UBR").unwrap_or_default();
    format!("10.0.{build}.{patch}")
}

fn state(style: isize, extended: isize, rect: Rect) -> String {
    let Rect {
        x,
        y,
        width,
        height,
    } = rect;
    format!("style {style:#x}, extended {extended:#x}, {width}x{height} at {x},{y}")
}

impl Before {
    pub fn inspect(&self) -> String {
        state(self.style, self.extended, self.rect)
    }
}

pub fn inspect(window: isize) -> String {
    let window = handle(window);
    let mut class = [0u16; 256];
    let mut inside = RECT::default();
    let mut process = 0;
    let (length, style, extended, dpi) = unsafe {
        let _ = GetClientRect(window, &mut inside);
        GetWindowThreadProcessId(window, Some(&mut process));
        (
            GetClassNameW(window, &mut class) as usize,
            GetWindowLongPtrW(window, GWL_STYLE),
            GetWindowLongPtrW(window, GWL_EXSTYLE),
            GetDpiForWindow(window),
        )
    };
    format!(
        "class {}, {}, inside {}x{}, dpi {dpi}, administrator {}",
        String::from_utf16_lossy(&class[..length]),
        state(style, extended, outside(window).unwrap_or_default()),
        inside.right,
        inside.bottom,
        administrator(process)
    )
}

fn elevated(process: u32) -> Option<bool> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        read.ok()?;
    }
    Some(elevation.TokenIsElevated != 0)
}

// windows does not let an app read this from an app with more rights
pub fn administrator(process: u32) -> &'static str {
    match elevated(process) {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

fn pipe() -> String {
    let user = env::var("USERNAME").unwrap_or_default();
    format!(r"\\.\pipe\ihateborders-{user}")
}

fn serve() -> Option<File> {
    let name = HSTRING::from(pipe());
    let mode = PIPE_TYPE_BYTE | PIPE_WAIT;
    let pipe = unsafe {
        CreateNamedPipeW(
            &name,
            PIPE_ACCESS_INBOUND,
            mode,
            PIPE_UNLIMITED_INSTANCES,
            0,
            4096,
            0,
            None,
        )
    };
    (!pipe.is_invalid()).then(|| unsafe { File::from_raw_handle(pipe.0) })
}

// a second start sends its arguments to the app that runs, and tells if there is one
pub fn send(message: &str) -> bool {
    for _ in 0..20 {
        match OpenOptions::new().write(true).open(pipe()) {
            Ok(mut pipe) => return pipe.write_all(message.as_bytes()).is_ok(),
            Err(error) if error.kind() == ErrorKind::NotFound => return false,
            // all ends of the pipe are in use for a moment
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    false
}

pub fn listen(received: impl Fn(String) + Send + 'static) {
    let Some(mut pipe) = serve() else {
        return;
    };
    thread::spawn(move || {
        loop {
            let _ = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) };
            // the next end is there before this one closes, so a sender always finds the pipe
            let Some(next) = serve() else {
                return;
            };
            let mut message = String::new();
            let _ = pipe.read_to_string(&mut message);
            pipe = next;
            received(message);
        }
    });
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    // the buttons and the other parts of a window send events too
    let whole = object == OBJID_WINDOW.0 && child == 0;
    if whole && unsafe { GetAncestor(window, GA_ROOT) } == window {
        CHANGED.store(true, Ordering::Relaxed);
        if let Some(wake) = WAKE.get() {
            wake();
        }
    }
}

// windows tells when a window opens, closes or gets a new title
pub fn watch(wake: impl Fn() + Send + Sync + 'static) {
    let _ = WAKE.set(Box::new(wake));
    let events = [
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
    ];
    for (first, last) in events {
        unsafe {
            SetWinEventHook(
                first,
                last,
                None,
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
    }
}

pub fn changed() -> bool {
    CHANGED.swap(false, Ordering::Relaxed)
}
