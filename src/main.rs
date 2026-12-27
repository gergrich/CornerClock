#![windows_subsystem = "windows"]
#![allow(non_snake_case, non_upper_case_globals)]

//! CornerClock - per-monitor bottom-right clock overlay for Windows 11.
//! Keeps the clock visible over maximized windows (which keep WS_CAPTION) and
//! hides it only on a monitor covered by a real borderless/exclusive fullscreen
//! video or game.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------- helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

const TIMER_ID: usize = 1;
const WM_TRAY: u32 = WM_APP + 1;
const ID_SHOW_DATE: usize = 101;
const ID_HOUR24: usize = 102;
const ID_SHIFT: usize = 103;
const ID_STARTUP: usize = 104;
const ID_HIDE_TEMP: usize = 105;
const ID_EXIT: usize = 106;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "CornerClock";

// ---------------------------------------------------------------- config

#[derive(Clone)]
struct Config {
    show_date: bool,
    hour24: bool,
    pixel_shift: bool,
    /// Lowercase executable basenames that are never treated as fullscreen.
    ignore_exes: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            show_date: false,
            hour24: false,
            pixel_shift: true,
            ignore_exes: vec!["bambu-studio.exe".to_string()],
        }
    }
}

fn appdata_dir() -> Option<String> {
    let name = wide("APPDATA");
    let mut buf = [0u16; 1024];
    let n = unsafe { GetEnvironmentVariableW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    let base = String::from_utf16_lossy(&buf[..n as usize]);
    Some(format!("{}\\CornerClock", base))
}

fn config_path() -> Option<String> {
    appdata_dir().map(|d| format!("{}\\config.ini", d))
}

fn parse_exe_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|e| {
            let e = e.trim().trim_matches('"').replace('/', "\\");
            e.rsplit('\\').next().unwrap_or("").trim().to_ascii_lowercase()
        })
        .filter(|e| !e.is_empty())
        .collect()
}

fn load_config() -> Config {
    let mut cfg = Config::default();
    let mut saw_ignore = false;
    if let Some(p) = config_path() {
        if let std::result::Result::Ok(text) = std::fs::read_to_string(&p) {
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') || line.starts_with(';') || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let on = matches!(v.trim(), "1" | "true" | "True" | "yes" | "on");
                    match k.trim().to_ascii_lowercase().as_str() {
                        "showdate" => cfg.show_date = on,
                        "hour24" | "24hour" => cfg.hour24 = on,
                        "pixelshift" | "oledpixelshift" => cfg.pixel_shift = on,
                        "ignore_exes" | "ignoreexes" => {
                            saw_ignore = true;
                            cfg.ignore_exes = parse_exe_list(v);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if !saw_ignore {
        // Persist the default so Greg can see and extend the list.
        save_config(&cfg);
    }
    cfg
}

fn save_config(cfg: &Config) {
    if let Some(dir) = appdata_dir() {
        let d = wide(&dir);
        unsafe { CreateDirectoryW(d.as_ptr(), null()) };
        let text = format!(
            "; CornerClock settings\r\n[CornerClock]\r\nShowDate={}\r\nHour24={}\r\nPixelShift={}\r\n; Executables (comma-separated) whose borderless windows are never treated as fullscreen\r\nignore_exes={}\r\n",
            cfg.show_date as u8,
            cfg.hour24 as u8,
            cfg.pixel_shift as u8,
            cfg.ignore_exes.join(",")
        );
        let _ = std::fs::write(format!("{}\\config.ini", dir), text);
    }
}

// ---------------------------------------------------------------- startup registry

fn exe_path() -> String {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    String::from_utf16_lossy(&buf[..n as usize])
}

fn startup_enabled() -> bool {
    let key = wide(RUN_KEY);
    let val = wide(RUN_VALUE);
    let mut hkey: HKEY = null_mut();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) != 0 {
            return false;
        }
        let mut ty = 0u32;
        let mut size = 0u32;
        let r = RegQueryValueExW(hkey, val.as_ptr(), null(), &mut ty, null_mut(), &mut size);
        RegCloseKey(hkey);
        r == 0
    }
}

fn set_startup(enable: bool) {
    let key = wide(RUN_KEY);
    let val = wide(RUN_VALUE);
    unsafe {
        if enable {
            let mut hkey: HKEY = null_mut();
            if RegCreateKeyExW(
                HKEY_CURRENT_USER, key.as_ptr(), 0, null(), 0, KEY_SET_VALUE, null(), &mut hkey, null_mut(),
            ) == 0
            {
                let data = wide(&format!("\"{}\"", exe_path()));
                let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
                RegSetValueExW(hkey, val.as_ptr(), 0, REG_SZ, bytes.as_ptr(), bytes.len() as u32);
                RegCloseKey(hkey);
            }
        } else {
            let mut hkey: HKEY = null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) == 0 {
                RegDeleteValueW(hkey, val.as_ptr());
                RegCloseKey(hkey);
            }
        }
    }
}

// ---------------------------------------------------------------- state

struct Clock {
    hwnd: HWND,
    monitor: HMONITOR,
    rc: RECT,
    dpi: u32,
    visible: bool,
    last_key: String,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
}

struct App {
    cfg: Config,
    hide_temp: bool,
    clocks: Vec<Clock>,
    ctl: HWND,
    tray_icon: HICON,
    taskbar_created: u32,
    tick: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| {
        let mut b = a.borrow_mut();
        b.as_mut().map(f)
    })
}

// ---------------------------------------------------------------- monitors

#[derive(Clone, Copy)]
struct MonInfo {
    monitor: HMONITOR,
    rc: RECT,
    dpi: u32,
}

unsafe extern "system" fn mon_enum(hmon: HMONITOR, _hdc: HDC, _rc: *mut RECT, data: LPARAM) -> BOOL {
    let list = &mut *(data as *mut Vec<MonInfo>);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) != 0 {
        let mut dx = 96u32;
        let mut dy = 96u32;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) != 0 || dx == 0 {
            dx = 96;
        }
        list.push(MonInfo { monitor: hmon, rc: mi.rcMonitor, dpi: dx });
    }
    1
}

fn enum_monitors() -> Vec<MonInfo> {
    let mut list: Vec<MonInfo> = Vec::new();
    unsafe {
        EnumDisplayMonitors(null_mut(), null(), Some(mon_enum), &mut list as *mut _ as LPARAM);
    }
    list
}

// ---------------------------------------------------------------- fullscreen detection

struct SeenWin {
    rect: RECT,
    pid: u32,
    /// Borderless (no WS_CAPTION) window: a fullscreen candidate unless ignored.
    borderless: bool,
    /// Opaque enough to hide whatever is underneath it.
    opaque: bool,
}

struct FsScan {
    pid: u32,
    wins: Vec<SeenWin>,
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut c_void, 4)
    };
    hr == 0 && cloaked != 0
}

fn frame_bounds(hwnd: HWND) -> RECT {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if hr != 0 || r.right <= r.left || r.bottom <= r.top {
        unsafe { GetWindowRect(hwnd, &mut r) };
    }
    r
}

fn process_basename(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase()
    }
}

fn is_ignored_pid(pid: u32, ignore: &[String], cache: &mut Vec<(u32, String)>) -> bool {
    if ignore.is_empty() {
        return false;
    }
    let name = if let Some((_, n)) = cache.iter().find(|(p, _)| *p == pid) {
        n.clone()
    } else {
        let n = process_basename(pid);
        cache.push((pid, n.clone()));
        n
    };
    !name.is_empty() && ignore.iter().any(|e| *e == name)
}

fn is_opaque(hwnd: HWND, ex: u32) -> bool {
    if ex & WS_EX_TRANSPARENT != 0 {
        return false;
    }
    if ex & WS_EX_LAYERED != 0 {
        let mut alpha: u8 = 255;
        let mut flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS = 0;
        let ok = unsafe { GetLayeredWindowAttributes(hwnd, null_mut(), &mut alpha, &mut flags) };
        if ok != 0 && flags & LWA_ALPHA != 0 && alpha < 250 {
            return false;
        }
    }
    true
}

unsafe extern "system" fn win_enum(hwnd: HWND, data: LPARAM) -> BOOL {
    let scan = &mut *(data as *mut FsScan);
    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return 1;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == scan.pid {
        return 1;
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0 {
        return 1;
    }
    let cls = class_name(hwnd);
    let skip = matches!(
        cls.as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) || cls.to_ascii_lowercase().starts_with("topbar");
    if skip {
        return 1;
    }
    if is_cloaked(hwnd) {
        return 1;
    }
    let r = frame_bounds(hwnd);
    if r.right - r.left <= 0 || r.bottom - r.top <= 0 {
        return 1;
    }
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    // Normal (incl. maximized) windows keep WS_CAPTION; real fullscreen strips it.
    let borderless = style & WS_CAPTION != WS_CAPTION;
    scan.wins.push(SeenWin { rect: r, pid, borderless, opaque: is_opaque(hwnd, ex) });
    1
}

fn covers(w: &RECT, m: &RECT) -> bool {
    const T: i32 = 2;
    w.left <= m.left + T && w.top <= m.top + T && w.right >= m.right - T && w.bottom >= m.bottom - T
}

fn contains_pt(w: &RECT, x: i32, y: i32) -> bool {
    x >= w.left && x < w.right && y >= w.top && y < w.bottom
}

/// EnumWindows walks top-level windows top-to-bottom in Z-order, so the first
/// opaque window that covers a monitor (or its bottom-right clock corner)
/// decides: borderless => fullscreen (hide), anything else => not fullscreen.
/// Windows buried underneath that one are never considered for that monitor.
fn scan_fullscreen(monitors: &[MonInfo], ignore: &[String]) -> Vec<bool> {
    let mut scan = FsScan { pid: unsafe { GetCurrentProcessId() }, wins: Vec::new() };
    unsafe { EnumWindows(Some(win_enum), &mut scan as *mut _ as LPARAM) };
    let mut cache: Vec<(u32, String)> = Vec::new();

    let mut fs: Vec<bool> = monitors
        .iter()
        .map(|m| {
            let corner_x = m.rc.right - 1 - scale(16, m.dpi);
            let corner_y = m.rc.bottom - 1 - scale(16, m.dpi);
            for w in &scan.wins {
                let full = covers(&w.rect, &m.rc);
                let ignored = is_ignored_pid(w.pid, ignore, &mut cache);
                if w.borderless && !ignored {
                    if full {
                        return true;
                    }
                    // Borderless but not covering the monitor: not fullscreen.
                    if w.opaque && contains_pt(&w.rect, corner_x, corner_y) {
                        return false;
                    }
                    continue;
                }
                // Normal captioned window, or an ignored app such as Bambu Studio.
                if w.opaque && (full || contains_pt(&w.rect, corner_x, corner_y)) {
                    return false;
                }
            }
            false
        })
        .collect();

    // Exclusive D3D fullscreen: hide on the monitor holding the foreground window,
    // unless that window belongs to an ignored executable.
    let mut quns: QUERY_USER_NOTIFICATION_STATE = 0;
    if unsafe { SHQueryUserNotificationState(&mut quns) } == 0 && quns == QUNS_RUNNING_D3D_FULL_SCREEN {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(fg, &mut pid) };
            if !is_ignored_pid(pid, ignore, &mut cache) {
                let hm = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
                if let Some(i) = monitors.iter().position(|m| m.monitor == hm) {
                    fs[i] = true;
                }
            }
        }
    }
    fs
}

// ---------------------------------------------------------------- rendering

struct Rendered {
    w: i32,
    h: i32,
}

fn render_pill(hwnd: HWND, text: &str, dpi: u32, place: &dyn Fn(i32, i32) -> (i32, i32)) -> Option<(Rendered, i32, i32)> {
    unsafe {
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);

        // Measure text.
        let font_px = 15.0f32 * dpi as f32 / 96.0;
        let fam_name = wide("Segoe UI");
        let mut family: *mut GpFontFamily = null_mut();
        if GdipCreateFontFamilyFromName(fam_name.as_ptr(), null_mut(), &mut family) != 0 {
            let fallback = wide("Arial");
            GdipCreateFontFamilyFromName(fallback.as_ptr(), null_mut(), &mut family);
        }
        let mut font: *mut GpFont = null_mut();
        GdipCreateFont(family, font_px, FontStyleRegular, UnitPixel, &mut font);
        let mut fmt: *mut GpStringFormat = null_mut();
        GdipCreateStringFormat(0, 0, &mut fmt);
        GdipSetStringFormatAlign(fmt, StringAlignmentCenter);
        GdipSetStringFormatLineAlign(fmt, StringAlignmentCenter);
        GdipSetStringFormatFlags(
            fmt,
            (StringFormatFlagsNoWrap | StringFormatFlagsMeasureTrailingSpaces) as i32,
        );

        let mut mg: *mut GpGraphics = null_mut();
        GdipCreateFromHDC(mem, &mut mg);
        let wtext = wide(text);
        let layout = RectF { X: 0.0, Y: 0.0, Width: 4000.0, Height: 1000.0 };
        let mut bounds = RectF { X: 0.0, Y: 0.0, Width: 0.0, Height: 0.0 };
        GdipMeasureString(mg, wtext.as_ptr(), -1, font, &layout, fmt, &mut bounds, null_mut(), null_mut());
        GdipDeleteGraphics(mg);

        let pad_x = scale(12, dpi) as f32;
        let pad_y = scale(5, dpi) as f32;
        let margin_aa = 2; // room for anti-aliased edges
        let pill_w = (bounds.Width + pad_x * 2.0).ceil() as i32;
        let pill_h = (font_px * 1.35 + pad_y * 2.0).ceil() as i32;
        let w = pill_w + margin_aa * 2;
        let h = pill_h + margin_aa * 2;

        // 32bpp top-down DIB.
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if dib.is_null() {
            DeleteDC(mem);
            ReleaseDC(null_mut(), screen);
            GdipDeleteFont(font);
            GdipDeleteFontFamily(family);
            GdipDeleteStringFormat(fmt);
            return None;
        }
        let old = SelectObject(mem, dib);
        std::ptr::write_bytes(bits as *mut u8, 0, (w * h * 4) as usize);

        let mut g: *mut GpGraphics = null_mut();
        GdipCreateFromHDC(mem, &mut g);
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        GdipSetTextRenderingHint(g, TextRenderingHintAntiAlias);
        GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);

        // Rounded pill background ARGB(150, 18, 18, 20).
        let px = margin_aa as f32 + 0.5;
        let py = margin_aa as f32 + 0.5;
        let pw = pill_w as f32 - 1.0;
        let ph = pill_h as f32 - 1.0;
        let d = ph; // fully rounded ends
        let mut path: *mut GpPath = null_mut();
        GdipCreatePath(FillModeAlternate, &mut path);
        GdipAddPathArc(path, px, py, d, d, 90.0, 180.0);
        GdipAddPathArc(path, px + pw - d, py, d, d, 270.0, 180.0);
        GdipClosePathFigure(path);
        let mut bg: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(0x96121214, &mut bg);
        GdipFillPath(g, bg as *mut GpBrush, path);

        // Soft off-white text ARGB(220, 235, 235, 235).
        let mut fg: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(0xDCEBEBEB, &mut fg);
        let tr = RectF { X: px, Y: py, Width: pw, Height: ph };
        GdipDrawString(g, wtext.as_ptr(), -1, font, &tr, fmt, fg as *mut GpBrush);

        GdipDeleteBrush(bg as *mut GpBrush);
        GdipDeleteBrush(fg as *mut GpBrush);
        GdipDeletePath(path);
        GdipDeleteGraphics(g);
        GdipDeleteFont(font);
        GdipDeleteFontFamily(family);
        GdipDeleteStringFormat(fmt);

        let (x, y) = place(w, h);
        let dst = POINT { x, y };
        let size = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(hwnd, screen, &dst, &size, mem, &src, 0, &blend, ULW_ALPHA);

        SelectObject(mem, old);
        DeleteObject(dib);
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        Some((Rendered { w, h }, x, y))
    }
}

fn move_pill(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        SetWindowPos(hwnd, null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

// ---------------------------------------------------------------- text

fn time_text(cfg: &Config, st: &SYSTEMTIME) -> String {
    let time = if cfg.hour24 {
        format!("{:02}:{:02}", st.wHour, st.wMinute)
    } else {
        let mut h = st.wHour % 12;
        if h == 0 {
            h = 12;
        }
        format!("{}:{:02} {}", h, st.wMinute, if st.wHour < 12 { "AM" } else { "PM" })
    };
    if cfg.show_date {
        const DOW: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let dow = DOW[(st.wDayOfWeek as usize) % 7];
        let mon = MON[((st.wMonth.max(1) - 1) as usize) % 12];
        format!("{} {} {}   {}", dow, mon, st.wDay, time)
    } else {
        time
    }
}

// OLED pixel shift: deterministic subtle offsets, changes every 3 minutes.
const SHIFT_OFFSETS: [(i32, i32); 9] = [
    (0, 0), (3, 0), (3, -3), (0, -3), (-3, -3), (-3, 0), (-3, -1), (0, -2), (3, -2),
];

fn shift_offset(cfg: &Config, st: &SYSTEMTIME) -> (i32, i32) {
    if !cfg.pixel_shift {
        return (0, 0);
    }
    let minutes = st.wHour as u32 * 60 + st.wMinute as u32;
    let slot = (minutes / 3) as usize % SHIFT_OFFSETS.len();
    SHIFT_OFFSETS[slot]
}

// ---------------------------------------------------------------- clock windows

unsafe extern "system" fn clock_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            if let Some(ctl) = with_app(|a| a.ctl).flatten_hwnd() {
                PostMessageW(ctl, WM_DISPLAYCHANGE, 0, 0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

trait FlattenHwnd {
    fn flatten_hwnd(self) -> Option<HWND>;
}
impl FlattenHwnd for Option<HWND> {
    fn flatten_hwnd(self) -> Option<HWND> {
        self
    }
}

fn create_clock(mi: &MonInfo) -> Clock {
    let cls = wide("CornerClockOverlay");
    let title = wide("CornerClock");
    let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
    let hwnd = unsafe {
        CreateWindowExW(
            ex,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            mi.rc.right - 100,
            mi.rc.bottom - 40,
            10,
            10,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    };
    Clock {
        hwnd,
        monitor: mi.monitor,
        rc: mi.rc,
        dpi: mi.dpi,
        visible: false,
        last_key: String::new(),
        w: 0,
        h: 0,
        x: i32::MIN,
        y: i32::MIN,
    }
}

impl App {
    fn rebuild_clocks(&mut self) {
        for c in &self.clocks {
            unsafe { DestroyWindow(c.hwnd) };
        }
        self.clocks.clear();
        for m in enum_monitors() {
            self.clocks.push(create_clock(&m));
        }
    }

    fn update(&mut self) {
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        let text = time_text(&self.cfg, &st);
        let (sx, sy) = shift_offset(&self.cfg, &st);

        let mons: Vec<MonInfo> = self
            .clocks
            .iter()
            .map(|c| MonInfo { monitor: c.monitor, rc: c.rc, dpi: c.dpi })
            .collect();
        let fs = scan_fullscreen(&mons, &self.cfg.ignore_exes);

        let mut cur = POINT { x: 0, y: 0 };
        let have_cursor = unsafe { GetCursorPos(&mut cur) } != 0;

        self.tick = self.tick.wrapping_add(1);
        let reassert = self.tick % 4 == 0; // every ~2 s

        for (i, c) in self.clocks.iter_mut().enumerate() {
            // Cursor in bottom ~52 scaled px of this monitor => taskbar being revealed.
            let zone = scale(52, c.dpi);
            let cursor_bottom = have_cursor
                && cur.x >= c.rc.left
                && cur.x < c.rc.right
                && cur.y >= c.rc.bottom - zone
                && cur.y <= c.rc.bottom + 1;
            let show = !self.hide_temp && !fs[i] && !cursor_bottom;

            if !show {
                if c.visible {
                    unsafe { ShowWindow(c.hwnd, SW_HIDE) };
                    c.visible = false;
                }
                continue;
            }

            // Shifts are kept upward/leftward so the pill never leaves the monitor.
            let margin = scale(8, c.dpi);
            let key = format!("{}|{}|{}|{}", text, c.dpi, sx, sy);
            if key != c.last_key || c.w == 0 {
                // Size is only known after layout, so compute the final position inside
                // the renderer; the pill is painted once, directly at its final spot.
                let rc = c.rc;
                let place = |w: i32, h: i32| (rc.right - w - margin + sx, rc.bottom - h - margin + sy);
                if let Some((r, x, y)) = render_pill(c.hwnd, &text, c.dpi, &place) {
                    c.w = r.w;
                    c.h = r.h;
                    c.last_key = key;
                    c.x = x;
                    c.y = y;
                }
            } else {
                let x = c.rc.right - c.w - margin + sx;
                let y = c.rc.bottom - c.h - margin + sy;
                if x != c.x || y != c.y {
                    move_pill(c.hwnd, x, y);
                    c.x = x;
                    c.y = y;
                }
            }
            if !c.visible {
                unsafe {
                    ShowWindow(c.hwnd, SW_SHOWNOACTIVATE);
                    SetWindowPos(
                        c.hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                c.visible = true;
            } else if reassert {
                unsafe {
                    SetWindowPos(
                        c.hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------- tray

fn make_tray_icon() -> HICON {
    unsafe {
        let s = 32i32;
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = s;
        bmi.bmiHeader.biHeight = -s;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let color = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let old = SelectObject(mem, color);
        std::ptr::write_bytes(bits as *mut u8, 0, (s * s * 4) as usize);
        let mut g: *mut GpGraphics = null_mut();
        GdipCreateFromHDC(mem, &mut g);
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        let mut face: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(0xF0202024, &mut face);
        GdipFillEllipse(g, face as *mut GpBrush, 1.0, 1.0, 30.0, 30.0);
        let mut pen: *mut GpPen = null_mut();
        GdipCreatePen1(0xFFEBEBEB, 2.5, UnitPixel, &mut pen);
        GdipDrawEllipse(g, pen, 2.0, 2.0, 28.0, 28.0);
        // hands
        GdipDrawLine(g, pen, 16.0, 16.0, 16.0, 7.5);
        GdipDrawLine(g, pen, 16.0, 16.0, 23.0, 19.0);
        GdipDeletePen(pen);
        GdipDeleteBrush(face as *mut GpBrush);
        GdipDeleteGraphics(g);
        SelectObject(mem, old);
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);

        let mask = CreateBitmap(s, s, 1, 1, null());
        let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(mask);
        DeleteObject(color);
        if icon.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            icon
        }
    }
}

fn tray_data(app: &App) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = app.ctl;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app.tray_icon;
    let tip = wide("CornerClock");
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

fn add_tray(app: &App) {
    let nid = tray_data(app);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
}

fn remove_tray(app: &App) {
    let nid = tray_data(app);
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn show_menu(ctl: HWND) {
    let (cfg, hide_temp) = match with_app(|a| (a.cfg.clone(), a.hide_temp)) {
        Some(v) => v,
        None => return,
    };
    let startup = startup_enabled();
    unsafe {
        let menu = CreatePopupMenu();
        let chk = |b: bool| if b { MF_CHECKED } else { 0 };
        AppendMenuW(menu, MF_STRING | chk(cfg.show_date), ID_SHOW_DATE, wide("Show Date").as_ptr());
        AppendMenuW(menu, MF_STRING | chk(cfg.hour24), ID_HOUR24, wide("24-Hour Clock").as_ptr());
        AppendMenuW(menu, MF_STRING | chk(cfg.pixel_shift), ID_SHIFT, wide("OLED Pixel Shift").as_ptr());
        AppendMenuW(menu, MF_STRING | chk(startup), ID_STARTUP, wide("Start with Windows").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING | chk(hide_temp), ID_HIDE_TEMP, wide("Hide Temporarily").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, ID_EXIT, wide("Exit").as_ptr());
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(ctl);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            ctl,
            null(),
        );
        PostMessageW(ctl, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if cmd != 0 {
            PostMessageW(ctl, WM_COMMAND, cmd as usize, 0);
        }
    }
}

fn handle_command(cmd: usize) {
    match cmd {
        ID_SHOW_DATE | ID_HOUR24 | ID_SHIFT => {
            with_app(|a| {
                match cmd {
                    ID_SHOW_DATE => a.cfg.show_date = !a.cfg.show_date,
                    ID_HOUR24 => a.cfg.hour24 = !a.cfg.hour24,
                    _ => a.cfg.pixel_shift = !a.cfg.pixel_shift,
                }
                save_config(&a.cfg);
                for c in &mut a.clocks {
                    c.last_key.clear();
                }
                a.update();
            });
        }
        ID_STARTUP => set_startup(!startup_enabled()),
        ID_HIDE_TEMP => {
            with_app(|a| {
                a.hide_temp = !a.hide_temp;
                a.update();
            });
        }
        ID_EXIT => {
            with_app(|a| {
                remove_tray(a);
                unsafe { DestroyWindow(a.ctl) };
            });
        }
        _ => {}
    }
}

unsafe extern "system" fn ctl_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let tbc = with_app(|a| a.taskbar_created).unwrap_or(0);
    if msg == tbc && tbc != 0 {
        with_app(|a| add_tray(a));
        return 0;
    }
    match msg {
        WM_TIMER => {
            with_app(|a| a.update());
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            with_app(|a| {
                a.rebuild_clocks();
                a.update();
            });
            0
        }
        WM_TRAY => {
            let ev = (lp as u32) & 0xFFFF;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                show_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            handle_command(wp & 0xFFFF);
            0
        }
        WM_DESTROY => {
            with_app(|a| {
                for c in &a.clocks {
                    DestroyWindow(c.hwnd);
                }
                a.clocks.clear();
            });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- main

fn enable_per_monitor_v2() {
    unsafe {
        let user32 = GetModuleHandleW(wide("user32.dll").as_ptr());
        if !user32.is_null() {
            let p = GetProcAddress(user32, b"SetProcessDpiAwarenessContext\0".as_ptr());
            if let Some(f) = p {
                let f: unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> BOOL = std::mem::transmute(f);
                if f(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
                    return;
                }
            }
            let p2 = GetProcAddress(user32, b"SetProcessDPIAware\0".as_ptr());
            if let Some(f) = p2 {
                let f: unsafe extern "system" fn() -> BOOL = std::mem::transmute(f);
                f();
            }
        }
    }
}

fn main() {
    unsafe {
        let mutex = CreateMutexW(null(), 0, wide("Local\\CornerClock_SingleInstance").as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
    }
    enable_per_monitor_v2();

    let mut token: usize = 0;
    let input = GdiplusStartupInput {
        GdiplusVersion: 1,
        DebugEventCallback: 0,
        SuppressBackgroundThread: 0,
        SuppressExternalCodecs: 0,
    };
    unsafe { GdiplusStartup(&mut token, &input, null_mut()) };

    let cfg = load_config();
    let hinst = unsafe { GetModuleHandleW(null()) };

    unsafe {
        let c1 = wide("CornerClockOverlay");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(clock_proc),
            hInstance: hinst,
            lpszClassName: c1.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let c2 = wide("CornerClockController");
        let wc2 = WNDCLASSW {
            lpfnWndProc: Some(ctl_proc),
            hInstance: hinst,
            lpszClassName: c2.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc2);
    }

    let ctl_cls = wide("CornerClockController");
    let ctl = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            ctl_cls.as_ptr(),
            wide("CornerClockCtl").as_ptr(),
            WS_POPUP,
            0, 0, 0, 0,
            null_mut(), null_mut(), hinst, null(),
        )
    };

    let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            cfg,
            hide_temp: false,
            clocks: Vec::new(),
            ctl,
            tray_icon: make_tray_icon(),
            taskbar_created,
            tick: 0,
        })
    });

    with_app(|a| {
        add_tray(a);
        a.rebuild_clocks();
        a.update();
    });
    unsafe { SetTimer(ctl, TIMER_ID, 500, None) };

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        GdiplusShutdown(token);
    }
}
