// LiteWall - tiny live wallpaper for Windows.
// Plays a video behind desktop icons using Windows' built-in Media Foundation
// (hardware decoding). Tray menu, auto-pause on fullscreen apps, start with Windows.
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice3;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_MFEVENT: u32 = WM_APP + 2;
/// Posted to ourselves: look whether the video is still where it belongs.
const WM_CHECK: u32 = WM_APP + 3;
/// Posted to ourselves (or by a second LiteWall.exe): open the menu.
const WM_SHOWMENU: u32 = WM_APP + 4;
const TIMER_FS: usize = 1;
/// Never rebuild the player more often than this (milliseconds).
const REBUILD_GAP: u64 = 2000;

const ID_PICK: usize = 1;
const ID_OPENDIR: usize = 2;
const ID_PAUSE: usize = 3;
const ID_STARTUP: usize = 4;
const ID_COMPAT: usize = 5;
const ID_QUIT: usize = 6;
const ID_FILE_BASE: usize = 1000;

const VIDEO_EXT: &[&str] = &["mp4", "m4v", "mov", "mkv", "wmv", "avi", "webm"];
const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "bmp"];

struct App {
    ctrl: HWND,
    video: HWND,
    engine: Option<IMFMediaEngine>,
    /// Kept between wallpapers, so a change does not build a new graphics device.
    gpu: Option<Gpu>,
    current: Option<PathBuf>,
    user_paused: bool,
    auto_paused: bool,
    compat: bool,
    files: Vec<PathBuf>,
    taskbar_msg: u32,
    /// A video should be on the desktop (false for pictures and unplayable files).
    wanted: bool,
    /// The current video already got its second chance.
    retried: bool,
    /// Counts players, so late events of an old one can be told apart.
    gen: u32,
    built_at: u64,
    /// The player is being built or torn down right now.
    busy: bool,
    menu_open: bool,
}

#[derive(Clone)]
struct Gpu {
    device: ID3D11Device,
    manager: IMFDXGIDeviceManager,
}

thread_local! {
    static APP: RefCell<App> = RefCell::new(App {
        ctrl: HWND::default(), video: HWND::default(), engine: None, gpu: None,
        current: None, user_paused: false, auto_paused: false, compat: true,
        files: vec![], taskbar_msg: 0,
        wanted: false, retried: false, gen: 0, built_at: 0, busy: false, menu_open: false,
    });
}

fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(&mut a.borrow_mut()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| PathBuf::from("."))
}
fn wall_dir() -> PathBuf { exe_dir().join("wallpapers") }
fn cfg_path() -> PathBuf { exe_dir().join("litewall.cfg") }

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

// ---------- config ----------
fn load_cfg() {
    let txt = fs::read_to_string(cfg_path()).unwrap_or_default();
    with(|a| {
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "last" if !v.is_empty() => a.current = Some(PathBuf::from(v)),
                    "compat" => a.compat = v != "0",
                    "paused" => a.user_paused = v == "1",
                    _ => {}
                }
            }
        }
    });
}
fn save_cfg() {
    let txt = with(|a| {
        format!(
            "last={}\ncompat={}\npaused={}\n",
            a.current.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            a.compat as u8,
            a.user_paused as u8
        )
    });
    let _ = fs::write(cfg_path(), txt);
}

// ---------- Media Foundation callback ----------
#[implement(IMFMediaEngineNotify)]
struct Notify {
    hwnd: isize,
    gen: u32,
}
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, param2: u32) -> Result<()> {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as _), WM_MFEVENT, WPARAM(event as usize | (self.gen as usize) << 32), LPARAM(param2 as isize));
        }
        Ok(())
    }
}

unsafe fn make_gpu() -> Result<Gpu> {
    let mut device: Option<ID3D11Device> = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        None,
    )?;
    let device = device.ok_or(Error::from(E_FAIL))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    }
    let mut token = 0u32;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.ok_or(Error::from(E_FAIL))?;
    manager.ResetDevice(&device, token)?;
    Ok(Gpu { device, manager })
}

/// The graphics device from last time, or a new one if there is none or it was lost.
unsafe fn gpu() -> Option<Gpu> {
    if let Some(g) = with(|a| a.gpu.clone()) {
        if g.device.GetDeviceRemovedReason().is_ok() {
            return Some(g);
        }
    }
    let new = make_gpu().ok();
    let old = with(|a| std::mem::replace(&mut a.gpu, new.clone()));
    drop(old);
    new
}

/// Give the memory of finished videos back to the graphics driver now, not some time later.
unsafe fn trim_gpu() {
    if let Some(g) = with(|a| a.gpu.clone()) {
        if let Ok(ctx) = g.device.GetImmediateContext() {
            ctx.ClearState();
            ctx.Flush();
        }
        if let Ok(d) = g.device.cast::<IDXGIDevice3>() {
            d.Trim();
        }
    }
}

unsafe fn make_engine(video: HWND, ctrl: HWND, gpu: Option<&Gpu>) -> Result<IMFMediaEngine> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 4)?;
    let attrs = attrs.ok_or(Error::from(E_FAIL))?;
    let gen = with(|a| {
        a.gen = a.gen.wrapping_add(1);
        a.gen
    });
    let notify: IMFMediaEngineNotify = Notify { hwnd: ctrl.0 as isize, gen }.into();
    attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
    attrs.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, video.0 as u64)?;
    attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
    if let Some(g) = gpu {
        attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &g.manager)?;
    }
    let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
    factory.CreateInstance(MF_MEDIA_ENGINE_FORCEMUTE.0 as u32, &attrs)
}

// ---------- desktop attach ----------
struct Desk {
    parent: HWND,
    raised: Option<(HWND, HWND)>, // (defview, workerw) on Win11 24H2+
}

unsafe extern "system" fn enum_find(hwnd: HWND, lp: LPARAM) -> BOOL {
    if let Ok(dv) = FindWindowExW(hwnd, None, w!("SHELLDLL_DefView"), None) {
        if !dv.is_invalid() {
            if let Ok(ww) = FindWindowExW(None, hwnd, w!("WorkerW"), None) {
                *(lp.0 as *mut HWND) = ww;
            }
            return FALSE;
        }
    }
    TRUE
}

/// `prepare` asks Explorer to make the layer behind the icons; without it we only look.
unsafe fn find_desktop(prepare: bool) -> Option<Desk> {
    let progman = FindWindowW(w!("Progman"), None).ok()?;
    if prepare {
        let mut res = 0usize;
        let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(1), SMTO_ABORTIFHUNG, 1000, Some(&mut res));
        let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, Some(&mut res));
    }

    // Windows 11 24H2+: icons (DefView) stay inside Progman, WorkerW is a child of Progman.
    if let Ok(dv) = FindWindowExW(progman, None, w!("SHELLDLL_DefView"), None) {
        if !dv.is_invalid() {
            let ww = FindWindowExW(progman, None, w!("WorkerW"), None).unwrap_or_default();
            return Some(Desk { parent: progman, raised: Some((dv, ww)) });
        }
    }
    // Classic: a top-level WorkerW sits right behind the one holding the icons.
    let mut ww = HWND::default();
    let _ = EnumWindows(Some(enum_find), LPARAM(&mut ww as *mut HWND as isize));
    if ww.is_invalid() {
        return Some(Desk { parent: progman, raised: None });
    }
    Some(Desk { parent: ww, raised: None })
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn primary_rect() -> RECT {
    let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(mon, &mut mi);
    mi.rcMonitor
}

/// Size the video window to "cover" the primary monitor (crop, no black bars).
unsafe fn layout() {
    let (video, engine) = with(|a| (a.video, a.engine.clone()));
    if video.is_invalid() {
        return;
    }
    let parent = GetParent(video).unwrap_or_default();
    let m = primary_rect();
    let (mw, mh) = (m.right - m.left, m.bottom - m.top);
    let (mut vw, mut vh) = (mw as u32, mh as u32);
    if let Some(e) = &engine {
        let (mut w, mut h) = (0u32, 0u32);
        if e.GetNativeVideoSize(Some(&mut w), Some(&mut h)).is_ok() && w > 0 && h > 0 {
            vw = w;
            vh = h;
        }
    }
    let scale = (mw as f64 / vw as f64).max(mh as f64 / vh as f64);
    let (sw, sh) = ((vw as f64 * scale).ceil() as i32, (vh as f64 * scale).ceil() as i32);
    let mut pt = POINT { x: m.left + (mw - sw) / 2, y: m.top + (mh - sh) / 2 };
    if !parent.is_invalid() {
        let _ = ScreenToClient(parent, &mut pt);
    }
    let _ = SetWindowPos(video, None, pt.x, pt.y, sw, sh, SWP_NOZORDER | SWP_NOACTIVATE);
    if let Some(e) = engine {
        if let Ok(ex) = e.cast::<IMFMediaEngineEx>() {
            let dst = RECT { left: 0, top: 0, right: sw, bottom: sh };
            let _ = ex.UpdateVideoStream(None, Some(&dst), None);
        }
    }
}

unsafe fn create_video_window() -> HWND {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("LiteWallVideo"),
        w!("LiteWall"),
        WS_POPUP,
        0, 0, 100, 100,
        None, None, hinst, None,
    )
    .unwrap_or_default()
}

unsafe fn attach(video: HWND) -> bool {
    let Some(desk) = find_desktop(true) else { return false };
    let compat = with(|a| a.compat);
    if SetParent(video, desk.parent).is_err() {
        return false;
    }
    SetWindowLongPtrW(video, GWL_STYLE, (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS).0 as isize);
    if desk.raised.is_some() && compat {
        let ex = GetWindowLongPtrW(video, GWL_EXSTYLE) | WS_EX_LAYERED.0 as isize;
        SetWindowLongPtrW(video, GWL_EXSTYLE, ex);
        let _ = SetLayeredWindowAttributes(video, COLORREF(0), 255, LWA_ALPHA);
    }
    restack(video, &desk);
    let _ = ShowWindow(video, SW_SHOWNA);
    true
}

/// Windows 11 24H2+: the video goes right below the icons, and the WorkerW below the video.
unsafe fn restack(video: HWND, desk: &Desk) {
    if let Some((defview, workerw)) = desk.raised {
        let _ = SetWindowPos(video, defview, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        if !workerw.is_invalid() {
            let _ = SetWindowPos(workerw, video, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

// ---------- playback ----------
unsafe fn stop_video() {
    let (engine, video) = with(|a| (a.engine.take(), std::mem::take(&mut a.video)));
    if let Some(e) = engine {
        let _ = e.Pause();
        let _ = e.Shutdown();
        drop(e);
        trim_gpu();
    }
    if !video.is_invalid() && IsWindow(video).as_bool() {
        let _ = DestroyWindow(video);
    }
}

unsafe fn refresh_wallpaper() {
    let mut buf = [0u16; 1024];
    let _ = SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(buf.as_mut_ptr() as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
}

/// The user picked a wallpaper.
unsafe fn play(path: PathBuf) {
    let ext = ext_of(&path);
    let ctrl = with(|a| a.ctrl);
    if ext == "gif" {
        msg(ctrl, "GIF is not supported yet.\nConvert it to MP4 first (for example on ezgif.com) and pick the MP4.");
        return;
    }
    if with(|a| a.busy) {
        return;
    }
    if IMAGE_EXT.contains(&ext.as_str()) {
        // Still image: just set the normal Windows wallpaper (zero CPU/GPU cost).
        with(|a| {
            a.wanted = false;
            a.current = Some(path.clone());
        });
        stop_video();
        // Nothing left to play, so let go of the graphics device too.
        let gpu = with(|a| a.gpu.take());
        drop(gpu);
        let mut w = wide(&path.to_string_lossy());
        let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(w.as_mut_ptr() as _), SPIF_UPDATEINIFILE | SPIF_SENDCHANGE);
        save_cfg();
        return;
    }
    let (engine, video) = with(|a| {
        a.wanted = true;
        a.retried = false;
        a.current = Some(path.clone());
        (a.engine.clone(), a.video)
    });
    save_cfg();
    // The player is still fine: hand it the new file instead of building everything again.
    if let Some(e) = engine {
        if IsWindow(video).as_bool() && e.SetSource(&BSTR::from(path.to_string_lossy().as_ref())).is_ok() {
            apply_pause();
            return;
        }
    }
    rebuild();
}

/// Throw the player away and build it again for the current video.
/// If the desktop is not there yet (Explorer is starting), `check_desktop` tries again later.
unsafe fn rebuild() {
    let Some(path) = with(|a| if a.busy || !a.wanted { None } else { a.current.clone() }) else { return };
    with(|a| {
        a.busy = true;
        a.built_at = GetTickCount64();
    });
    let res = build(&path);
    with(|a| a.busy = false);
    match res {
        Ok(()) => {
            layout();
            apply_pause();
        }
        Err(e) => {
            with(|a| a.wanted = false);
            stop_video();
            msg(with(|a| a.ctrl), &format!("Could not start the video player.\n{e}"));
        }
    }
}

unsafe fn build(path: &Path) -> Result<()> {
    stop_video();
    let ctrl = with(|a| a.ctrl);
    let video = create_video_window();
    if video.is_invalid() {
        return Err(Error::from_win32());
    }
    if !attach(video) {
        let _ = DestroyWindow(video);
        return Ok(());
    }
    with(|a| a.video = video);
    let gpu = gpu();
    let mut made = make_engine(video, ctrl, gpu.as_ref());
    if made.is_err() && gpu.is_some() {
        made = make_engine(video, ctrl, None);
    }
    let engine = made?;
    let _ = engine.SetLoop(true);
    let _ = engine.SetMuted(true);
    let _ = engine.SetSource(&BSTR::from(path.to_string_lossy().as_ref()));
    with(|a| a.engine = Some(engine));
    Ok(())
}

/// Explorer throws its desktop windows away or reorders them when the wallpaper or the
/// virtual desktop changes, and when it restarts. Put the video back where it belongs.
unsafe fn check_desktop() {
    let (wanted, busy, video, engine, built_at) = with(|a| (a.wanted, a.busy, a.video, a.engine.is_some(), a.built_at));
    if busy || !wanted {
        return;
    }
    if !engine || !IsWindow(video).as_bool() {
        // Our window died with Explorer's. Stop the orphaned player at once, it would keep using memory.
        if engine {
            stop_video();
        }
        if GetTickCount64().saturating_sub(built_at) >= REBUILD_GAP {
            rebuild();
        }
        return;
    }
    let Some(desk) = find_desktop(false) else { return };
    if GetParent(video).unwrap_or_default() != desk.parent {
        with(|a| a.busy = true);
        attach(video);
        with(|a| a.busy = false);
        layout();
    } else if let Some((defview, _)) = desk.raised {
        if GetWindow(video, GW_HWNDPREV).unwrap_or_default() != defview {
            restack(video, &desk);
        }
    }
}

unsafe fn on_media_error(ctrl: HWND, code: u32) {
    let (retried, built_at) = with(|a| (std::mem::replace(&mut a.retried, true), a.built_at));
    // Once more with a fresh player: the graphics driver may have restarted, or the PC slept.
    if !retried || GetTickCount64().saturating_sub(built_at) > 60_000 {
        rebuild();
        return;
    }
    with(|a| a.wanted = false);
    stop_video();
    msg(ctrl, &format!("Windows could not play this video (code 0x{code:08X}).\nTry an H.264 MP4 file."));
}

unsafe fn apply_pause() {
    let (engine, should) = with(|a| (a.engine.clone(), a.user_paused || a.auto_paused));
    if let Some(e) = engine {
        let paused = e.IsPaused().as_bool();
        if should && !paused {
            let _ = e.Pause();
        } else if !should && paused {
            let _ = e.Play();
        }
    }
}

/// Windows that cover the screen but are not a game or a video: the desktop, the taskbar
/// and what Windows shows while you switch desktops.
const NOT_FULLSCREEN: &[&str] = &[
    "Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "LiteWallCtrl",
    "XamlExplorerHostIslandWindow", "MultitaskingViewFrame", "ForegroundStaging", "TaskSwitcherWnd",
];

/// True for windows that are "open" but not on the desktop you are looking at.
unsafe fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut u32 as _, 4).is_ok() && v != 0
}

unsafe fn is_fullscreen(fg: HWND) -> bool {
    if fg.is_invalid() || NOT_FULLSCREEN.contains(&class_name(fg).as_str()) || cloaked(fg) {
        return false;
    }
    let mut r = RECT::default();
    if GetWindowRect(fg, &mut r).is_err() {
        return false;
    }
    let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(mon, &mut mi).as_bool() {
        return false;
    }
    let m = mi.rcMonitor;
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

unsafe fn check_fullscreen() {
    let fs = is_fullscreen(GetForegroundWindow());
    if with(|a| std::mem::replace(&mut a.auto_paused, fs)) != fs {
        apply_pause();
    }
}

/// Another window came to the front, which also happens on every desktop switch.
unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    post(WM_CHECK);
}

unsafe fn post(m: u32) {
    let _ = PostMessageW(with(|a| a.ctrl), m, WPARAM(0), LPARAM(0));
}

// ---------- startup (registry) ----------
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
unsafe fn startup_enabled() -> bool {
    RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LiteWall"), RRF_RT_REG_SZ, None, None, None).is_ok()
}
unsafe fn set_startup(on: bool) {
    let mut key = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key).is_err() {
        return;
    }
    if on {
        let exe = std::env::current_exe().unwrap_or_default();
        let val = wide(&format!("\"{}\"", exe.to_string_lossy()));
        let bytes = std::slice::from_raw_parts(val.as_ptr() as *const u8, val.len() * 2);
        let _ = RegSetValueExW(key, w!("LiteWall"), 0, REG_SZ, Some(bytes));
    } else {
        let _ = RegDeleteValueW(key, w!("LiteWall"));
    }
    let _ = RegCloseKey(key);
}

// ---------- UI ----------
unsafe fn msg(owner: HWND, text: &str) {
    let t = wide(text);
    MessageBoxW(owner, PCWSTR(t.as_ptr()), w!("LiteWall"), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
}

unsafe fn app_icon() -> HICON {
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let cx = GetSystemMetrics(SM_CXSMICON);
    match LoadImageW(hinst, PCWSTR(1 as _), IMAGE_ICON, cx, cx, LR_DEFAULTCOLOR) {
        Ok(h) if !h.is_invalid() => HICON(h.0),
        _ => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
    }
}

unsafe fn tray(ctrl: HWND, add: bool) {
    let icon = app_icon();
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: ctrl,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let tip = wide("LiteWall");
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_DELETE }, &nid);
    // The tray keeps its own copy.
    let _ = DestroyIcon(icon);
}

fn scan_files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(wall_dir())
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let e = ext_of(p);
                    VIDEO_EXT.contains(&e.as_str()) || IMAGE_EXT.contains(&e.as_str())
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

unsafe fn show_menu(ctrl: HWND) {
    // A double click, or a click while a dialog is open, must not open a second menu.
    if with(|a| std::mem::replace(&mut a.menu_open, true)) {
        return;
    }
    let cmd = run_menu(ctrl).unwrap_or(0);
    handle_cmd(ctrl, cmd);
    with(|a| a.menu_open = false);
}

unsafe fn run_menu(ctrl: HWND) -> Result<usize> {
    let files = scan_files();
    let (paused, compat, current) = with(|a| (a.user_paused, a.compat, a.current.clone()));
    let menu = CreatePopupMenu()?;
    let sub = CreatePopupMenu()?;
    if files.is_empty() {
        let t = wide("(empty - drop videos in the wallpapers folder)");
        let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, PCWSTR(t.as_ptr()));
    }
    for (i, f) in files.iter().enumerate() {
        let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let t = wide(&name);
        let checked = if current.as_ref() == Some(f) { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(sub, MF_STRING | checked, ID_FILE_BASE + i, PCWSTR(t.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("Wallpapers"));
    let _ = AppendMenuW(menu, MF_STRING, ID_PICK, w!("Pick a file..."));
    let _ = AppendMenuW(menu, MF_STRING, ID_OPENDIR, w!("Open wallpapers folder"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, ID_PAUSE, if paused { w!("Resume") } else { w!("Pause") });
    let _ = AppendMenuW(menu, MF_STRING | if startup_enabled() { MF_CHECKED } else { MF_UNCHECKED }, ID_STARTUP, w!("Start with Windows"));
    let _ = AppendMenuW(menu, MF_STRING | if compat { MF_CHECKED } else { MF_UNCHECKED }, ID_COMPAT, w!("Compatibility mode"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit"));
    with(|a| a.files = files);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(ctrl);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, ctrl, None);
    let _ = PostMessageW(ctrl, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    Ok(cmd.0 as usize)
}

unsafe fn pick_file(ctrl: HWND) -> Option<PathBuf> {
    let mut buf = vec![0u16; 4096];
    let filter: Vec<u16> = "Wallpapers (video, image)\0*.mp4;*.m4v;*.mov;*.mkv;*.wmv;*.avi;*.webm;*.jpg;*.jpeg;*.png;*.bmp\0All files\0*.*\0\0"
        .encode_utf16()
        .collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: ctrl,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut ofn).as_bool() {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        return Some(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
    }
    None
}

unsafe fn handle_cmd(ctrl: HWND, cmd: usize) {
    match cmd {
        0 => {}
        ID_PICK => {
            if let Some(p) = pick_file(ctrl) {
                play(p);
            }
        }
        ID_OPENDIR => {
            let d = wide(&wall_dir().to_string_lossy());
            ShellExecuteW(None, w!("open"), PCWSTR(d.as_ptr()), None, None, SW_SHOWNORMAL);
        }
        ID_PAUSE => {
            with(|a| a.user_paused = !a.user_paused);
            save_cfg();
            apply_pause();
        }
        ID_STARTUP => set_startup(!startup_enabled()),
        ID_COMPAT => {
            with(|a| a.compat = !a.compat);
            save_cfg();
            rebuild();
        }
        ID_QUIT => {
            let _ = DestroyWindow(ctrl);
        }
        n if n >= ID_FILE_BASE => {
            if let Some(p) = with(|a| a.files.get(n - ID_FILE_BASE).cloned()) {
                play(p);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn ctrl_proc(hwnd: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let taskbar = with(|a| a.taskbar_msg);
    match m {
        WM_TRAY => {
            let ev = lp.0 as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                // Answer the taskbar first and open the menu after that.
                post(WM_SHOWMENU);
            }
            LRESULT(0)
        }
        WM_SHOWMENU => {
            show_menu(hwnd);
            LRESULT(0)
        }
        WM_CHECK => {
            check_desktop();
            check_fullscreen();
            LRESULT(0)
        }
        WM_MFEVENT => {
            if (wp.0 >> 32) as u32 != with(|a| a.gen) {
                return LRESULT(0); // from a player that is already gone
            }
            let ev = wp.0 as u32 as i32;
            if ev == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 || ev == MF_MEDIA_ENGINE_EVENT_FORMATCHANGE.0 {
                layout();
                apply_pause();
            } else if ev == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 {
                apply_pause();
            } else if ev == MF_MEDIA_ENGINE_EVENT_ERROR.0 {
                on_media_error(hwnd, lp.0 as u32);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wp.0 == TIMER_FS {
                check_desktop();
                check_fullscreen();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            layout();
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // For example a new Windows wallpaper. Explorer is not finished yet, the timer looks again.
            post(WM_CHECK);
            DefWindowProcW(hwnd, m, wp, lp)
        }
        WM_DESTROY => {
            with(|a| a.wanted = false);
            tray(hwnd, false);
            stop_video();
            refresh_wallpaper();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ if taskbar != 0 && m == taskbar => {
            // A taskbar started: Explorer's, or another one like Smooth. Only the icon is new for
            // sure; the player stays unless its window is really gone.
            tray(hwnd, true);
            post(WM_CHECK);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, m, wp, lp),
    }
}

unsafe extern "system" fn video_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_DESTROY {
        post(WM_CHECK);
    }
    DefWindowProcW(h, m, wp, lp)
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mutex = CreateMutexW(None, true, w!("LiteWall.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Already running: open its menu instead of doing nothing.
            if let Ok(h) = FindWindowW(w!("LiteWallCtrl"), None) {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = PostMessageW(h, WM_SHOWMENU, WPARAM(0), LPARAM(0));
            }
            return;
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = MFStartup(0x0002_0070, MFSTARTUP_FULL);
        let _ = fs::create_dir_all(wall_dir());
        load_cfg();

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let ctrl_class = WNDCLASSW {
            lpfnWndProc: Some(ctrl_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("LiteWallCtrl"),
            hIcon: LoadIconW(hinst, PCWSTR(1 as _)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&ctrl_class);
        let video_class = WNDCLASSW {
            lpfnWndProc: Some(video_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("LiteWallVideo"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&video_class);

        let ctrl = CreateWindowExW(
            WS_EX_TOOLWINDOW, w!("LiteWallCtrl"), w!("LiteWall"), WS_OVERLAPPED,
            0, 0, 0, 0, None, None, hinst, None,
        )
        .unwrap();
        let tb = RegisterWindowMessageW(w!("TaskbarCreated"));
        with(|a| {
            a.ctrl = ctrl;
            a.taskbar_msg = tb;
        });
        tray(ctrl, true);
        SetTimer(ctrl, TIMER_FS, 1000, None);
        let hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);

        let last = with(|a| a.current.clone());
        match last {
            Some(p) if p.exists() && !IMAGE_EXT.contains(&ext_of(&p).as_str()) => play(p),
            _ => {
                if with(|a| a.current.is_none()) {
                    msg(ctrl, "LiteWall is running in the tray (near the clock).\n\nPut videos in the 'wallpapers' folder next to LiteWall.exe, or right-click the tray icon > Pick a file.");
                }
            }
        }

        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        let _ = UnhookWinEvent(hook);
        let gpu = with(|a| a.gpu.take());
        drop(gpu);
        MFShutdown().ok();
        CoUninitialize();
        if let Ok(h) = mutex {
            let _ = CloseHandle(h);
        }
    }
}
