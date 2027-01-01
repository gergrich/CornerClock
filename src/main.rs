#![windows_subsystem = "windows"]
#![allow(non_snake_case, non_upper_case_globals)]

//! CornerClock - per-monitor bottom-right clock overlay for Windows 11.
//! Stays visible over maximized windows and over borderless/windowed fullscreen
//! apps and video by re-asserting its topmost z-order. (Exclusive-fullscreen
//! Direct3D games bypass desktop composition and cannot be overlaid.)

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::*;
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
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------- helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

const TIMER_CURSOR: usize = 1; // taskbar-reveal check, every 500 ms
const TIMER_MINUTE: usize = 2; // clock text / pixel shift, once per minute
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
            cfg.ignore_exes.join(","),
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
    /// Per-monitor drift path (grid cells), built once when the clock is created.
    tour: Vec<(u8, u8)>,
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
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Controller window, readable from the WinEvent hook without borrowing APP.
static CTL: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn ctl_hwnd() -> HWND {
    CTL.load(std::sync::atomic::Ordering::Relaxed) as HWND
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| {
        let mut b = a.borrow_mut();
        b.as_mut().map(f)
    })
}

// ---------------------------------------------------------------- monitors

#[derive(Clone)]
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

// ---------------------------------------------------------------- keep on top

const WM_REASSERT_TOP: u32 = WM_APP + 2;
const WM_APPBAR: u32 = WM_APP + 3;

/// Set while a re-assert request is queued, so bursts of events cost one message.
static REASSERT_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn request_reassert() {
    let ctl = ctl_hwnd();
    if !ctl.is_null() && !REASSERT_PENDING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        unsafe { PostMessageW(ctl, WM_REASSERT_TOP, 0, 0) };
    }
}

/// True if hwnd is above other in the desktop Z-order.
fn is_above(hwnd: HWND, other: HWND) -> bool {
    unsafe {
        let mut h = GetWindow(hwnd, GW_HWNDPREV);
        let mut guard = 0;
        while !h.is_null() && guard < 4096 {
            if h == other {
                return false;
            }
            h = GetWindow(h, GW_HWNDPREV);
            guard += 1;
        }
    }
    true
}

/// Put visible clocks back on top, but only those the foreground window actually covers
/// in Z-order. Never activates anything.
fn reassert_topmost() {
    REASSERT_PENDING.store(false, std::sync::atomic::Ordering::Release);
    let fg = unsafe { GetForegroundWindow() };
    with_app(|a| {
        for c in &a.clocks {
            if !c.visible || c.hwnd == fg {
                continue;
            }
            unsafe {
                let shown = IsWindowVisible(c.hwnd) != 0;
                let topmost = GetWindowLongPtrW(c.hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
                if shown && topmost && (fg.is_null() || is_above(c.hwnd, fg)) {
                    continue;
                }
                let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
                if !shown {
                    flags |= SWP_SHOWWINDOW;
                }
                SetWindowPos(c.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
        }
    });
}

/// Foreground changes, the end of a window move/size, and restoring a minimized window
/// can leave another topmost window above the clocks. Queue one re-assert.
unsafe extern "system" fn winevent_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_null() || id_object != OBJID_WINDOW || id_child != 0 {
        return;
    }
    request_reassert();
}

/// Milliseconds from now until just after the next minute boundary.
fn ms_to_next_minute() -> u32 {
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };
    let into = st.wSecond as u32 * 1000 + st.wMilliseconds as u32;
    (60_000 - into.min(59_999)) + 50
}

fn arm_minute_timer(ctl: HWND) {
    unsafe { SetTimer(ctl, TIMER_MINUTE, ms_to_next_minute(), None) };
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

        // Near-opaque pill ARGB(235, 18, 18, 20) so bright content behind it doesn't wash out the text.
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
        GdipCreateSolidFill(0xEB121214, &mut bg);
        GdipFillPath(g, bg as *mut GpBrush, path);

        // Bright text ARGB(255, 250, 250, 250).
        let mut fg: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(0xFFFFFAFA, &mut fg);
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

// OLED drift: once a minute the pill moves to the next point of a slow path that
// visits every point of a grid across a ~40 x 24 px box (at 96 DPI, scaled per
// monitor) exactly once before repeating, so every offset is used equally often.
// Each monitor gets its own seeded path, so the clocks don't move in lockstep.
const DRIFT_BOX_W: i32 = 40;
const DRIFT_BOX_H: i32 = 24;
const DRIFT_STEP: i32 = 2; // grid spacing in px at 96 DPI
const DRIFT_GW: usize = (DRIFT_BOX_W / DRIFT_STEP + 1) as usize; // 21 columns
const DRIFT_GH: usize = (DRIFT_BOX_H / DRIFT_STEP + 1) as usize; // 13 rows
const DRIFT_N: usize = DRIFT_GW * DRIFT_GH; // 273 points, one full cycle = 4 h 33 min

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn cell_dist(a: (u8, u8), b: (u8, u8)) -> f64 {
    let dx = a.0 as f64 - b.0 as f64;
    let dy = a.1 as f64 - b.1 as f64;
    (dx * dx + dy * dy).sqrt()
}

/// Closed tour through every grid cell with short steps: randomized nearest-neighbour
/// construction followed by 2-opt improvement.
fn drift_tour(seed: u64) -> Vec<(u8, u8)> {
    let mut rng = Rng(seed ^ 0xD1B5_4A32_D192_ED03);
    let cells: Vec<(u8, u8)> = (0..DRIFT_GH)
        .flat_map(|y| (0..DRIFT_GW).map(move |x| (x as u8, y as u8)))
        .collect();
    let mut left = cells.clone();
    let start = rng.below(left.len());
    let mut path = vec![left.swap_remove(start)];
    while !left.is_empty() {
        let cur = path[path.len() - 1];
        let mut order: Vec<usize> = (0..left.len()).collect();
        order.sort_by(|&i, &j| {
            cell_dist(cur, left[i])
                .partial_cmp(&cell_dist(cur, left[j]))
                .unwrap()
                .then(i.cmp(&j))
        });
        let k = match rng.below(5) {
            0 => 2,
            1 => 3,
            _ => 1,
        }
        .min(order.len());
        path.push(left.swap_remove(order[k - 1]));
    }
    let n = path.len();
    for _ in 0..80 {
        let mut improved = false;
        for i in 0..n - 1 {
            let j_end = if i > 0 { n } else { n - 1 };
            for j in i + 2..j_end {
                let a = path[i];
                let b = path[i + 1];
                let c = path[j];
                let e = path[(j + 1) % n];
                if cell_dist(a, c) + cell_dist(b, e) + 1e-9 < cell_dist(a, b) + cell_dist(c, e) {
                    path[i + 1..=j].reverse();
                    improved = true;
                }
            }
        }
        if !improved {
            break;
        }
    }
    path
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Minute counter that keeps increasing across midnight.
fn minute_counter(st: &SYSTEMTIME) -> i64 {
    days_from_civil(st.wYear as i64, st.wMonth as i64, st.wDay as i64) * 1440
        + st.wHour as i64 * 60
        + st.wMinute as i64
}

/// Offset for this clock at this minute: zero or negative (up/left only).
fn drift_offset(c: &Clock, cfg: &Config, minute: i64) -> (i32, i32) {
    if !cfg.pixel_shift || c.tour.is_empty() {
        return (0, 0);
    }
    let idx = minute.rem_euclid(DRIFT_N as i64) as usize;
    let (gx, gy) = c.tour[idx];
    let bx = scale(DRIFT_BOX_W, c.dpi);
    let by = scale(DRIFT_BOX_H, c.dpi);
    let sx = -((gx as i32 * bx + (DRIFT_GW as i32 - 1) / 2) / (DRIFT_GW as i32 - 1));
    let sy = -((gy as i32 * by + (DRIFT_GH as i32 - 1) / 2) / (DRIFT_GH as i32 - 1));
    (sx, sy)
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
    // Seed from the monitor's desktop position so each screen follows its own path.
    let seed = ((mi.rc.left as u32 as u64) << 32) ^ (mi.rc.top as u32 as u64).wrapping_mul(0x9E37_79B1) ^ 0x5DEE_CE66;
    Clock {
        hwnd,
        monitor: mi.monitor,
        rc: mi.rc,
        dpi: mi.dpi,
        tour: drift_tour(seed),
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
        let minute = minute_counter(&st);


        let mut cur = POINT { x: 0, y: 0 };
        let have_cursor = unsafe { GetCursorPos(&mut cur) } != 0;

        for c in self.clocks.iter_mut() {
            // Cursor in bottom ~52 scaled px of this monitor => taskbar being revealed.
            let zone = scale(52, c.dpi);
            let cursor_bottom = have_cursor
                && cur.x >= c.rc.left
                && cur.x < c.rc.right
                && cur.y >= c.rc.bottom - zone
                && cur.y <= c.rc.bottom + 1;
            // Fullscreen apps no longer hide the clock; it is kept above them instead.
            let show = !self.hide_temp && !cursor_bottom;

            if !show {
                if c.visible {
                    unsafe { ShowWindow(c.hwnd, SW_HIDE) };
                    c.visible = false;
                }
                continue;
            }

            // Offsets are zero or negative, so the pill only moves up/left and never leaves the monitor.
            let (sx, sy) = drift_offset(c, &self.cfg, minute);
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
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                c.visible = true;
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
    if msg == WM_APPBAR && msg != 0 {
        // Appbar callback: wParam is the notification; lParam TRUE = fullscreen app opened.
        if wp as u32 == ABN_FULLSCREENAPP {
            request_reassert();
        }
        return 0;
    }
    match msg {
        WM_TIMER => {
            if wp == TIMER_MINUTE {
                arm_minute_timer(hwnd);
            }
            with_app(|a| a.update());
            0
        }
        WM_REASSERT_TOP => {
            reassert_topmost();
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

    CTL.store(ctl as isize, std::sync::atomic::Ordering::Relaxed);
    let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            cfg,
            hide_temp: false,
            clocks: Vec::new(),
            ctl,
            tray_icon: make_tray_icon(),
            taskbar_created,
        })
    });

    with_app(|a| {
        add_tray(a);
        a.rebuild_clocks();
        a.update();
    });
    // Cursor poll for the taskbar-reveal hide, plus a minute-aligned text update.
    unsafe { SetTimer(ctl, TIMER_CURSOR, 500, None) };
    arm_minute_timer(ctl);

    // Out-of-context hooks: callbacks are delivered on this thread through the message loop.
    let hook_flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let mut hooks: Vec<HWINEVENTHOOK> = Vec::new();
    for ev in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MINIMIZEEND] {
        let h = unsafe { SetWinEventHook(ev, ev, null_mut(), Some(winevent_proc), 0, 0, hook_flags) };
        if !h.is_null() {
            hooks.push(h);
        }
    }

    // Register as an appbar (without reserving any screen edge) to receive
    // ABN_FULLSCREENAPP when a fullscreen app opens or closes.
    let mut abd: APPBARDATA = unsafe { std::mem::zeroed() };
    abd.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    abd.hWnd = ctl;
    abd.uCallbackMessage = WM_APPBAR;
    let appbar_ok = unsafe { SHAppBarMessage(ABM_NEW, &mut abd) } != 0;

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for h in hooks {
            UnhookWinEvent(h);
        }
        if appbar_ok {
            SHAppBarMessage(ABM_REMOVE, &mut abd);
        }
        GdiplusShutdown(token);
    }
}
