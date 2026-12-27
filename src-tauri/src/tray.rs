//! 托盘弹窗：按需创建的 Tauri WebView 窗口（tray.html），
//! 同时承载「悬停卡片」和「右键菜单」两种视图；本模块只负责状态机、定位与显示/隐藏。
//!
//! 设计要点：
//! - 所有托盘事件、鼠标轮询都在独立线程处理，不碰 core 锁，也不做网络/磁盘等待；
//! - 悬停卡片延迟显示，菜单优先级最高，菜单打开期间忽略悬停事件；
//! - 显示使用 ShowWindow(SW_SHOWNOACTIVATE)，不抢主窗口焦点；
//! - 托盘 WebView 首次悬停/右键才创建，隐藏 20 秒后销毁以释放 WebView2 内存；
//! - 每秒快照（连接状态 / 模式 / 节点 / 速率）由监控线程产出并广播，流量来自 /traffic 流。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::image::Image;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use super::{active_port, effective_mode, load_settings, AppState, SECRET};

/// 弹窗逻辑尺寸（CSS 像素）：悬停卡片与右键菜单分别使用更紧凑的宽度
pub const HOVER_W: f64 = 156.0;
pub const HOVER_H: f64 = 124.0;
/// 右键菜单更窄，只包住居中文字
pub const MENU_W: f64 = 112.0;
pub const MENU_H: f64 = 184.0;

const HOVER_DELAY: Duration = Duration::from_millis(220);
const HOVER_OUT_GRACE: Duration = Duration::from_millis(280);
const MENU_ARM_DELAY: Duration = Duration::from_millis(120);
const TICK_MS: u64 = 1000;
/// 托盘卡片隐藏后保留 WebView 的宽限时间：短时间内再次悬停仍即时显示，超时销毁释放内存
const TRAY_KEEP_GRACE: Duration = Duration::from_secs(20);

/// 托盘图标在屏幕上的物理矩形（含中心 x 与顶部 y）
#[derive(Clone, Copy, Debug)]
pub struct TrayRect {
    pub cx: f64,
    pub top: f64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl TrayRect {
    fn contains(&self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad && px <= self.x + self.w + pad && py >= self.y - pad && py <= self.y + self.h + pad
    }
}

#[derive(Clone, Serialize)]
pub struct TraySnapshot {
    pub connected: bool,
    pub mode: String,
    /// 白名单非空时才允许从全局应用直接切回白名单（托盘菜单文案用）
    pub can_allowlist: bool,
    pub cn_direct: bool,
    pub node: String,
    pub up_rate: f64,
    pub down_rate: f64,
    pub up_total: u64,
    pub down_total: u64,
}

fn default_snapshot() -> TraySnapshot {
    TraySnapshot {
        connected: false,
        mode: "global".into(),
        can_allowlist: false,
        cn_direct: true,
        node: String::new(),
        up_rate: 0.0,
        down_rate: 0.0,
        up_total: 0,
        down_total: 0,
    }
}

enum Msg {
    Enter(TrayRect),
    Move(TrayRect),
    Leave,
    Menu(TrayRect),
    Hide,
    ShowMain,
}

static TX: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();
static WAKE: OnceLock<Mutex<Sender<()>>> = OnceLock::new();
static SNAP: OnceLock<Mutex<TraySnapshot>> = OnceLock::new();
static VIEW_MODE: OnceLock<Mutex<String>> = OnceLock::new();
/// tray.html 初始化完成握手（新建窗口时等待页面 JS 就绪再显示，避免空白闪一下）
static READY: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

#[derive(Clone, Copy)]
struct TrafficSample {
    up_rate: f64,
    down_rate: f64,
    up_total: u64,
    down_total: u64,
    updated: Option<Instant>,
}

impl Default for TrafficSample {
    fn default() -> Self {
        Self { up_rate: 0.0, down_rate: 0.0, up_total: 0, down_total: 0, updated: None }
    }
}

/// /traffic 流式采集线程写入的最新样本；监控线程每秒读取生成快照
static TRAFFIC: OnceLock<Mutex<TrafficSample>> = OnceLock::new();

fn ready_pair() -> &'static (Mutex<bool>, Condvar) {
    READY.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

pub fn mark_ready() {
    let (m, cv) = ready_pair();
    if let Ok(mut g) = m.lock() {
        *g = true;
        cv.notify_all();
    }
}

fn reset_ready() {
    let (m, _) = ready_pair();
    if let Ok(mut g) = m.lock() {
        *g = false;
    }
}

fn wait_ready(timeout: Duration) {
    let (m, cv) = ready_pair();
    if let Ok(g) = m.lock() {
        let _ = cv.wait_timeout_while(g, timeout, |ready| !*ready);
    }
}

/// 当前弹窗视图（hover / menu），供 WebView 刚加载完时主动拉取，避免错过 tray_mode 事件
pub fn current_view_mode() -> String {
    VIEW_MODE
        .get()
        .and_then(|m| m.lock().ok().map(|g| g.clone()))
        .unwrap_or_else(|| "hover".to_string())
}

/// 托盘图标：运行时按 Toline TraySkin/IconFactory.cs 规范直接绘制 RGBA，不再依赖任何 PNG 图片
/// - 32×32 网格：圆角框 (1,1,30,30)、半径 8；8×8 子采样抗锯齿
/// - 未连接：空心箭头；已连接：实心闪电（中心纯黑填充，轮廓保持主题色）
/// - dark 表示深色任务栏 → 白色；light 表示浅色任务栏 → 近黑
const PLANE_POINTS: [(f32, f32); 4] = [(16.0, 4.5), (27.5, 27.0), (16.0, 19.6), (4.5, 27.0)];
const BOLT_POINTS: [(f32, f32); 6] = [
    (19.0, 5.2),
    (8.0, 16.7),
    (14.4, 16.7),
    (13.0, 26.8),
    (24.0, 15.3),
    (17.6, 15.3),
];

fn rounded_rect_sdf(x: f32, y: f32) -> f32 {
    let qx = (x - 16.0).abs() - 7.0;
    let qy = (y - 16.0).abs() - 7.0;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - 8.0
}

fn dist_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

fn dist_polyline(px: f32, py: f32, pts: &[(f32, f32)]) -> f32 {
    let n = pts.len();
    let mut best = f32::MAX;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        best = best.min(dist_segment(px, py, a.0, a.1, b.0, b.1));
    }
    best
}

fn point_in_poly(px: f32, py: f32, pts: &[(f32, f32)]) -> bool {
    let n = pts.len();
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn draw_tray_icon(size: u32, connected: bool, dark: bool) -> Vec<u8> {
    let n = size as usize;
    let mut rgba = vec![0u8; n * n * 4];
    let ink: [u8; 3] = if dark { [255, 255, 255] } else { [31, 31, 31] };

    // 线宽（显示像素）：Toline IconFactory 公式 + 外框整体略加粗 0.25px
    let base_px = 0.8f32.max(size as f32 * 0.05);
    let (frame_px, inner_px) = if dark {
        let boost = if size <= 16 { 0.7 } else { 0.5 };
        (base_px + boost + 0.25, base_px * 1.25 + boost)
    } else {
        (base_px + 0.25, base_px)
    };
    let grid_per_px = 32.0 / size as f32;
    let frame_half = frame_px * 0.5 * grid_per_px;
    let inner_half = inner_px * 0.5 * grid_per_px;

    let mut pts = [(0f32, 0f32); 6];
    let count;
    if connected {
        pts = BOLT_POINTS;
        count = BOLT_POINTS.len();
    } else {
        for (i, (x, y)) in PLANE_POINTS.iter().enumerate() {
            pts[i] = (16.0 + (x - 16.0) * 0.84, 16.0 + (y - 16.0) * 0.84);
        }
        count = PLANE_POINTS.len();
    }

    const SS: u32 = 8;
    let total = (SS * SS) as f32;
    let step = 32.0 / size as f32;
    for py in 0..n {
        for px in 0..n {
            let mut sum = [0u32; 3];
            let mut cov = 0u32;
            for sy in 0..SS {
                let gy = (py as f32 + (sy as f32 + 0.5) / SS as f32) * step;
                for sx in 0..SS {
                    let gx = (px as f32 + (sx as f32 + 0.5) / SS as f32) * step;
                    let mut c: Option<[u8; 3]> = None;
                    if rounded_rect_sdf(gx, gy).abs() <= frame_half {
                        c = Some(ink);
                    }
                    if connected {
                        if point_in_poly(gx, gy, &pts[..count]) {
                            c = Some([0, 0, 0]);
                        }
                        if dist_polyline(gx, gy, &pts[..count]) <= inner_half {
                            c = Some(ink);
                        }
                    } else if dist_polyline(gx, gy, &pts[..count]) <= inner_half {
                        c = Some(ink);
                    }
                    if let Some([r, g, b]) = c {
                        sum[0] += r as u32;
                        sum[1] += g as u32;
                        sum[2] += b as u32;
                        cov += 1;
                    }
                }
            }
            if cov > 0 {
                let idx = (py * n + px) * 4;
                rgba[idx] = (sum[0] / cov) as u8;
                rgba[idx + 1] = (sum[1] / cov) as u8;
                rgba[idx + 2] = (sum[2] / cov) as u8;
                rgba[idx + 3] = ((cov as f32 / total) * 255.0).round() as u8;
            }
        }
    }
    rgba
}

pub fn tray_icon_image(connected: bool, dark: bool) -> Option<Image<'static>> {
    let size = tray_icon_size().clamp(16, 64);
    let rgba = draw_tray_icon(size, connected, dark);
    Some(Image::new_owned(rgba, size, size))
}

/// 系统托盘小图标尺寸（与 Toline TraySkin 一致取 SM_CXSMICON）
pub fn tray_icon_size() -> u32 {
    #[cfg(windows)]
    {
        sys::tray_icon_size()
    }
    #[cfg(not(windows))]
    {
        32
    }
}

/// 当前任务栏是否为深色（跟随 Windows 模式；读取失败时按浅色处理）
pub fn is_dark_taskbar() -> bool {
    #[cfg(windows)]
    {
        sys::is_dark_taskbar()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Windows「应用模式」是否为浅色（AppsUseLightTheme=1），供「外观：跟随系统」解析主题
pub fn is_light_app_theme() -> bool {
    #[cfg(windows)]
    {
        sys::is_light_app_theme()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn set_view_mode(mode: &str) {
    if let Some(m) = VIEW_MODE.get() {
        if let Ok(mut g) = m.lock() {
            *g = mode.to_string();
        }
    }
}

fn send(msg: Msg) {
    if let Some(tx) = TX.get() {
        if let Ok(g) = tx.lock() {
            let _ = g.send(msg);
        }
    }
}

pub fn notify_enter(r: TrayRect) {
    send(Msg::Enter(r));
}

pub fn notify_move(r: TrayRect) {
    send(Msg::Move(r));
}

pub fn notify_leave() {
    send(Msg::Leave);
}

pub fn notify_menu(r: TrayRect) {
    send(Msg::Menu(r));
}

/// 托盘左键点击：由管理线程转到主线程创建/显示主窗口，避免在托盘回调里同步操作 WebView
pub fn notify_show_main() {
    send(Msg::ShowMain);
}

pub fn hide_panel(_app: &AppHandle) {
    send(Msg::Hide);
}

pub fn current_snapshot() -> TraySnapshot {
    SNAP.get()
        .and_then(|m| m.lock().ok().map(|g| g.clone()))
        .unwrap_or_else(default_snapshot)
}


/// 通知监控线程立即刷新快照（连接/断开/切节点/保存设置后调用）
pub fn wake_monitor(_app: &AppHandle) {
    if let Some(w) = WAKE.get() {
        if let Ok(g) = w.lock() {
            let _ = g.send(());
        }
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
        pub fn GetCursorPos(p: *mut Point) -> i32;
        pub fn GetAsyncKeyState(vkey: i32) -> i16;
        pub fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        pub fn GetSystemMetrics(n_index: i32) -> i32;
        pub fn SetWindowPos(
            hwnd: *mut c_void,
            insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }

    const SM_CXSMICON: i32 = 49;
    const HWND_TOPMOST: *mut c_void = -1isize as *mut c_void;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_NOOWNERZORDER: u32 = 0x0200;

    /// 把窗口提到 topmost 层最前方且不抢焦点。全屏 / 后激活的置顶应用会把普通的
    /// always-on-top 窗口压到下层，显示时与可见期间都需要重新声明置顶。
    pub fn raise_topmost(hwnd: isize, show: bool) {
        if hwnd == 0 {
            return;
        }
        let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        if show {
            flags |= SWP_SHOWWINDOW;
        }
        unsafe {
            SetWindowPos(hwnd as *mut c_void, HWND_TOPMOST, 0, 0, 0, 0, flags);
        }
    }

    pub fn tray_icon_size() -> u32 {
        let s = unsafe { GetSystemMetrics(SM_CXSMICON) };
        if !(16..=64).contains(&s) {
            32
        } else {
            s as u32
        }
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: *mut c_void,
            subkey: *const u16,
            value: *const u16,
            rflags: u32,
            pdwtype: *mut u32,
            pvdata: *mut c_void,
            pcbdata: *mut u32,
        ) -> i32;
    }

    const HKEY_CURRENT_USER: usize = 0x8000_0001;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const PERSONALIZE: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";

    fn reg_dword(name: &str) -> Option<u32> {
        let sub: Vec<u16> = PERSONALIZE.encode_utf16().chain(std::iter::once(0)).collect();
        let val: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut data: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let mut ty: u32 = 0;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER as *mut c_void,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_DWORD,
                &mut ty,
                &mut data as *mut u32 as *mut c_void,
                &mut size,
            )
        };
        if rc == 0 {
            Some(data)
        } else {
            None
        }
    }

    /// Windows 任务栏颜色跟随「Windows 模式」SystemUsesLightTheme（0=深色任务栏），
    /// 读不到时退回「应用模式」AppsUseLightTheme，再失败按浅色任务栏处理。
    pub fn is_dark_taskbar() -> bool {
        let light = reg_dword("SystemUsesLightTheme")
            .or_else(|| reg_dword("AppsUseLightTheme"))
            .unwrap_or(1);
        light == 0
    }

    /// Windows「应用模式」深浅色：AppsUseLightTheme（1=浅色，0=深色）
    pub fn is_light_app_theme() -> bool {
        reg_dword("AppsUseLightTheme").map(|v| v != 0).unwrap_or(false)
    }

    pub const SW_HIDE: i32 = 0;
    pub const SW_SHOWNOACTIVATE: i32 = 4;

    pub fn cursor() -> (f64, f64) {
        let mut p = Point { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut p);
        }
        (p.x as f64, p.y as f64)
    }

    pub fn button_down(vk: i32) -> bool {
        unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
    }

    /// 返回窗口外框 (x, y, w, h)，用于判断光标是否在面板内
    pub fn window_rect(hwnd: isize) -> Option<(f64, f64, f64, f64)> {
        if hwnd == 0 {
            return None;
        }
        let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
        let ok = unsafe { GetWindowRect(hwnd as *mut c_void, &mut r) };
        if ok == 0 {
            None
        } else {
            Some((r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64))
        }
    }

    pub fn show(hwnd: isize, cmd: i32) {
        if hwnd != 0 {
            unsafe {
                ShowWindow(hwnd as *mut c_void, cmd);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Hidden,
    Hover,
    Menu,
}

/// 找到锚点所在显示器的边界与缩放比：返回 (left, top, right, bottom, scale)
fn monitor_bounds(app: &AppHandle, x: f64, y: f64) -> (f64, f64, f64, f64, f64) {
    if let Ok(ms) = app.available_monitors() {
        for m in ms {
            let p = m.position();
            let s = m.size();
            let (l, t) = (p.x as f64, p.y as f64);
            let (r, b) = ((p.x + s.width as i32) as f64, (p.y + s.height as i32) as f64);
            if x >= l && x < r && y >= t && y < b {
                return (l, t, r, b, m.scale_factor());
            }
        }
    }
    if let Some(m) = app.primary_monitor().ok().flatten() {
        let p = m.position();
        let s = m.size();
        return (
            p.x as f64,
            p.y as f64,
            (p.x + s.width as i32) as f64,
            (p.y + s.height as i32) as f64,
            m.scale_factor(),
        );
    }
    (0.0, 0.0, 1920.0, 1080.0, 1.0)
}

/// 面板底边贴齐图标上方 10px，水平对齐图标中心，并夹在显示器安全边距内
fn place_panel(app: &AppHandle, anchor: TrayRect, width: f64, height: f64) -> tauri::PhysicalPosition<i32> {
    let (l, t, r, _b, scale) = monitor_bounds(app, anchor.cx, anchor.top);
    let w = width * scale;
    let h = height * scale;
    let gap = 10.0 * scale;
    let margin = 8.0 * scale;
    let mut x = anchor.cx - w / 2.0;
    let min_x = l + margin;
    let max_x = (r - margin - w).max(min_x);
    if x < min_x {
        x = min_x;
    }
    if x > max_x {
        x = max_x;
    }
    let mut y = anchor.top - gap - h;
    if y < t + margin {
        // 上方放不下时退到图标下方（一般托盘在屏幕底部不会走到这里）
        y = anchor.top + anchor.h + gap;
    }
    tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32)
}

fn show_panel(
    app: &AppHandle,
    window: &WebviewWindow,
    hwnd: isize,
    anchor: TrayRect,
    mode: &str,
    snapshot: &TraySnapshot,
) {
    let (w, height) = if mode == "menu" { (MENU_W, MENU_H) } else { (HOVER_W, HOVER_H) };
    set_view_mode(mode);
    let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize::new(w, height)));
    let _ = window.set_position(tauri::Position::Physical(place_panel(app, anchor, w, height)));
    let _ = window.emit("tray_mode", mode);
    let _ = window.emit("tray_state", snapshot);
    // 给 WebView 一点时间把新视图提交到合成器，再显示窗口，避免旧画面闪一下
    std::thread::sleep(Duration::from_millis(18));
    #[cfg(windows)]
    {
        sys::show(hwnd, sys::SW_SHOWNOACTIVATE);
        // 显式重新置顶：仅靠 always_on_top 时，全屏应用或后激活的置顶窗口会压在弹窗上面
        sys::raise_topmost(hwnd, true);
    }
}

fn hide_now(window: &WebviewWindow, hwnd: isize) {
    set_view_mode("hidden");
    let _ = window.emit("tray_mode", "hidden");
    #[cfg(windows)]
    sys::show(hwnd, sys::SW_HIDE);
}

/// 按需创建托盘 WebView（在主线程执行），并等待页面 JS 初始化握手后再返回
fn ensure_window(app: &AppHandle, slot: &mut Option<WebviewWindow>, hwnd: &mut isize) -> bool {
    if slot.is_some() {
        return true;
    }
    reset_ready();
    let (tx, rx) = mpsc::channel::<tauri::Result<WebviewWindow>>();
    let app_main = app.clone();
    let req = app.run_on_main_thread(move || {
        let res = if let Some(existing) = app_main.get_webview_window("tray") {
            Ok(existing)
        } else {
            super::build_tray_window(&app_main)
        };
        let _ = tx.send(res);
    });
    if req.is_err() {
        return false;
    }
    let built = match rx.recv_timeout(Duration::from_millis(1500)) {
        Ok(Ok(w)) => w,
        _ => return false,
    };
    wait_ready(Duration::from_millis(900));
    #[cfg(windows)]
    {
        *hwnd = built.hwnd().map(|h| h.0 as isize).unwrap_or(0);
    }
    *slot = Some(built);
    true
}

/// 启动弹窗管理线程（单实例，由 setup 调用一次）；托盘 WebView 改为首次交互时按需创建
pub fn spawn(app: AppHandle) {
    let (tx, rx) = mpsc::channel::<Msg>();
    let _ = TX.set(Mutex::new(tx));
    let _ = SNAP.set(Mutex::new(default_snapshot()));
    let _ = VIEW_MODE.set(Mutex::new("hidden".to_string()));
    let _ = ready_pair();

    std::thread::spawn(move || {
        let mut mode = Mode::Hidden;
        let mut pending: Option<(Instant, TrayRect)> = None;
        let mut anchor = TrayRect { cx: 0.0, top: 0.0, x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
        let mut last_inside = Instant::now();
        let mut menu_opened = Instant::now();
        let mut prev_buttons = false;
        let mut last_raised = Instant::now();
        let mut window: Option<WebviewWindow> = None;
        let mut hwnd: isize = 0;
        let mut destroy_at: Option<Instant> = None;

        loop {
            // 隐藏且无待显示的悬停卡片时不必 40 次/秒空转：拉长等待；新消息到达会立即唤醒 recv_timeout
            let wait = match (mode, pending) {
                (Mode::Hidden, None) => {
                    if let Some(d) = destroy_at {
                        d.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(5), Duration::from_millis(500))
                    } else {
                        Duration::from_millis(500)
                    }
                }
                (Mode::Hidden, Some((dl, _))) => dl
                    .saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(5), Duration::from_millis(250)),
                _ => Duration::from_millis(25),
            };
            match rx.recv_timeout(wait) {
                Ok(Msg::Enter(r)) => {
                    anchor = r;
                    if mode == Mode::Hidden && pending.is_none() {
                        // 悬停计时从收到 Enter 起算；同时提前创建 WebView，尽量在 220ms 内完成就绪
                        let entered_at = Instant::now();
                        if window.is_none() && ensure_window(&app, &mut window, &mut hwnd) {
                            destroy_at = None;
                        }
                        pending = Some((entered_at + HOVER_DELAY, r));
                    }
                }
                Ok(Msg::Move(r)) => {
                    anchor = r;
                    if let Some((dl, _)) = pending {
                        pending = Some((dl, r));
                    }
                }
                Ok(Msg::Leave) => {
                    pending = None;
                    // 快速划过托盘图标：WebView 可能已在 Enter 时预先创建但没真正显示，
                    // 仍要启动保留期定时销毁，避免隐藏 WebView 常驻。
                    if mode == Mode::Hidden && window.is_some() && destroy_at.is_none() {
                        destroy_at = Some(Instant::now() + TRAY_KEEP_GRACE);
                    }
                }
                Ok(Msg::Menu(r)) => {
                    anchor = r;
                    pending = None;
                    if window.is_none() && !ensure_window(&app, &mut window, &mut hwnd) {
                        continue;
                    }
                    destroy_at = None;
                    // 从悬停卡片切到菜单时先藏起来再改尺寸/位置，避免窗口可见时高度跳动
                    if mode != Mode::Hidden {
                        if let Some(w) = window.as_ref() {
                            hide_now(w, hwnd);
                        }
                    }
                    let snap = current_snapshot();
                    if let Some(w) = window.as_ref() {
                        show_panel(&app, w, hwnd, anchor, "menu", &snap);
                        mode = Mode::Menu;
                        menu_opened = Instant::now();
                        last_raised = menu_opened;
                    }
                }
                Ok(Msg::Hide) => {
                    pending = None;
                    if mode != Mode::Hidden {
                        if let Some(w) = window.as_ref() {
                            hide_now(w, hwnd);
                        }
                        mode = Mode::Hidden;
                        destroy_at = Some(Instant::now() + TRAY_KEEP_GRACE);
                    }
                }
                Ok(Msg::ShowMain) => {
                    pending = None;
                    if mode != Mode::Hidden {
                        if let Some(w) = window.as_ref() {
                            hide_now(w, hwnd);
                        }
                        mode = Mode::Hidden;
                        destroy_at = Some(Instant::now() + TRAY_KEEP_GRACE);
                    }
                    super::request_show_main(&app, None);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            let now = Instant::now();
            #[cfg(windows)]
            let (cx, cy) = sys::cursor();
            #[cfg(not(windows))]
            let (cx, cy) = (0.0, 0.0);
            #[cfg(windows)]
            let buttons = sys::button_down(0x01) || sys::button_down(0x02);
            #[cfg(not(windows))]
            let buttons = false;

            match mode {
                Mode::Hidden => {
                    if let Some((deadline, _)) = pending {
                        if now >= deadline {
                            pending = None;
                            // 只有光标仍在托盘图标上才显示悬停卡片
                            if anchor.contains(cx, cy, 4.0) {
                                if window.is_none() && !ensure_window(&app, &mut window, &mut hwnd) {
                                    // 创建失败：下次进入再试
                                } else if let Some(w) = window.as_ref() {
                                    destroy_at = None;
                                    let snap = current_snapshot();
                                    show_panel(&app, w, hwnd, anchor, "hover", &snap);
                                    mode = Mode::Hover;
                                    last_inside = now;
                                    last_raised = now;
                                }
                            } else if window.is_some() && destroy_at.is_none() {
                                // 悬停延迟结束时光标已离开（例如快速划过）：已创建的 WebView 进入保留期定时销毁
                                destroy_at = Some(now + TRAY_KEEP_GRACE);
                            }
                        }
                    }
                    // 隐藏超时后销毁托盘 WebView，释放 WebView2 渲染/合成进程内存
                    if mode == Mode::Hidden {
                        if let Some(d) = destroy_at {
                            if now >= d {
                                destroy_at = None;
                                if let Some(w) = window.take() {
                                    set_view_mode("hidden");
                                    let _ = w.destroy();
                                    hwnd = 0;
                                    // 给主循环一点时间移除窗口 label，避免下次立即创建时命中旧窗口
                                    std::thread::sleep(Duration::from_millis(60));
                                }
                            }
                        }
                    }
                }
                Mode::Hover => {
                    let inside_panel = if window.is_some() {
                        #[cfg(windows)]
                        {
                            sys::window_rect(hwnd)
                                .map(|(x, y, w, h)| cx >= x && cx <= x + w && cy >= y && cy <= y + h)
                                .unwrap_or(false)
                        }
                        #[cfg(not(windows))]
                        {
                            false
                        }
                    } else {
                        false
                    };
                    if inside_panel || anchor.contains(cx, cy, 4.0) {
                        last_inside = now;
                    } else if now.duration_since(last_inside) > HOVER_OUT_GRACE {
                        if let Some(w) = window.as_ref() {
                            hide_now(w, hwnd);
                        }
                        mode = Mode::Hidden;
                        destroy_at = Some(now + TRAY_KEEP_GRACE);
                    }
                }
                Mode::Menu => {
                    if now.duration_since(menu_opened) > MENU_ARM_DELAY {
                        let inside_panel = if window.is_some() {
                            #[cfg(windows)]
                            {
                                sys::window_rect(hwnd)
                                    .map(|(x, y, w, h)| cx >= x && cx <= x + w && cy >= y && cy <= y + h)
                                    .unwrap_or(false)
                            }
                            #[cfg(not(windows))]
                            {
                                false
                            }
                        } else {
                            false
                        };
                        let pressed = buttons && !prev_buttons;
                        if pressed && !inside_panel {
                            if let Some(w) = window.as_ref() {
                                hide_now(w, hwnd);
                            }
                            mode = Mode::Hidden;
                            destroy_at = Some(now + TRAY_KEEP_GRACE);
                        }
                    }
                }
            }
            prev_buttons = buttons;

            // 可见期间周期性地重新声明置顶：全屏应用或其它置顶窗口获得焦点后会排到上面
            #[cfg(windows)]
            if mode != Mode::Hidden && window.is_some() && now.duration_since(last_raised) >= Duration::from_millis(200) {
                sys::raise_topmost(hwnd, false);
                last_raised = now;
            }
            #[cfg(not(windows))]
            let _ = last_raised;
        }
    });
}

/// /traffic 流式读取线程：一条长连接持续接收 mihomo 每秒推送的速率与累计流量，
/// 不再每秒新建 TCP 并让内核序列化全部连接明细（消除每秒几十 KB 无谓传输和 TIME_WAIT）
fn spawn_traffic_reader() {
    let cell = TRAFFIC.get_or_init(|| Mutex::new(TrafficSample::default()));
    std::thread::spawn(move || loop {
        let addr = format!("127.0.0.1:{}", active_port());
        let socket_addr = match addr.parse() {
            Ok(a) => a,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(800));
                continue;
            }
        };
        if let Ok(mut stream) = TcpStream::connect_timeout(&socket_addr, Duration::from_millis(300)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let req = format!(
                "GET /traffic HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\n\r\n",
                addr, SECRET
            );
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&chunk[..n]);
                            // 忽略 chunked 分块头，直接抽取流里的完整扁平 JSON 对象
                            loop {
                                let Some(start) = raw.iter().position(|&b| b == b'{') else {
                                    raw.clear();
                                    break;
                                };
                                let Some(end_rel) = raw[start..].iter().position(|&b| b == b'}') else {
                                    if start > 0 {
                                        raw.drain(..start);
                                    }
                                    break;
                                };
                                let end = start + end_rel;
                                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw[start..=end]) {
                                    let sample = TrafficSample {
                                        up_rate: v.get("up").and_then(|x| x.as_f64()).unwrap_or(0.0),
                                        down_rate: v.get("down").and_then(|x| x.as_f64()).unwrap_or(0.0),
                                        up_total: v.get("upTotal").and_then(|x| x.as_u64()).unwrap_or(0),
                                        down_total: v.get("downTotal").and_then(|x| x.as_u64()).unwrap_or(0),
                                        updated: Some(Instant::now()),
                                    };
                                    if let Ok(mut g) = cell.lock() {
                                        *g = sample;
                                    }
                                }
                                raw.drain(..=end);
                            }
                            if raw.len() > 65536 {
                                raw.clear();
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        // 内核未启动或流断开时低频重试，不空转
        std::thread::sleep(Duration::from_millis(800));
    });
}

/// settings.json 的修改时间：监控线程据此判断是否需要重新读盘解析
fn settings_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(super::settings_path())
        .ok()
        .and_then(|m| m.modified().ok())
}

/// 状态与流量监控线程：每秒（或收到唤醒时）生成快照并广播 `tray_state`
pub fn spawn_monitor(app: AppHandle) {
    let (wtx, wrx) = mpsc::channel::<()>();
    let _ = WAKE.set(Mutex::new(wtx));
    spawn_traffic_reader();

    std::thread::spawn(move || {
        // (是否线条图标, 连接状态, 任务栏是否深色)：原生图标静态不切换，固定 (false, false, false)
        let mut last_icon: Option<(bool, bool, bool)> = None;
        let mut last_app_light = is_light_app_theme();
        let mut dark_taskbar = is_dark_taskbar();
        // 注册表（应用深浅色 / 任务栏深浅色）降频：每 5 秒或被唤醒时读一次
        let mut reg_countdown: u32 = 0;
        // settings 缓存：按文件 mtime 失效，不必每秒读盘+JSON 解析
        let mut cached_mtime: Option<std::time::SystemTime> = None;
        let mut cached_settings: Option<super::Settings> = None;
        let mut first = true;
        loop {
            let mut woken = false;
            if !first {
                let deadline = Instant::now() + Duration::from_millis(TICK_MS);
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match wrx.recv_timeout(left) {
                        Ok(_) => {
                            woken = true;
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
            first = false;

            let connected = app
                .try_state::<AppState>()
                .map(|s| s.inner.connected())
                .unwrap_or(false);
            let mtime = settings_mtime();
            let settings = if mtime.is_some() && mtime == cached_mtime && cached_settings.is_some() {
                cached_settings.clone().unwrap()
            } else {
                let s = load_settings();
                cached_mtime = mtime;
                cached_settings = Some(s.clone());
                s
            };

            // 「跟随系统」时兜底检测 Windows 应用深浅色变化（ThemeChanged 之外定期核对）
            if woken || reg_countdown == 0 {
                reg_countdown = 5;
                let app_light = is_light_app_theme();
                if app_light != last_app_light {
                    last_app_light = app_light;
                    if settings.theme == "system" {
                        super::apply_theme(&app);
                    }
                }
                dark_taskbar = is_dark_taskbar();
            }
            reg_countdown = reg_countdown.saturating_sub(1);

            // 托盘图标：「原生」固定为应用图标，不随连接状态/任务栏深浅切换；
            // 「线条」为运行时自绘（未连接空心箭头 / 已连接实心闪电），深浅跟随系统任务栏
            let line = settings.tray_icon == "line";
            let dark = dark_taskbar;
            let icon_key = (line, line && connected, line && dark);
            if last_icon != Some(icon_key) {
                let img = if line {
                    tray_icon_image(connected, dark)
                } else {
                    app.default_window_icon().cloned()
                };
                if let Some(tray) = app.tray_by_id("main-tray") {
                    if let Some(img) = img {
                        if tray.set_icon(Some(img)).is_ok() {
                            last_icon = Some(icon_key);
                        }
                    }
                }
            }

            let (mut up_total, mut down_total) = (0u64, 0u64);
            let (mut up_rate, mut down_rate) = (0.0f64, 0.0f64);
            if connected {
                if let Some(t) = TRAFFIC.get().and_then(|m| m.lock().ok().map(|g| *g)) {
                    // 只采用 3 秒内的新鲜样本：重连瞬间不展示旧速率
                    if t.updated.map(|u| u.elapsed() < Duration::from_secs(3)).unwrap_or(false) {
                        up_rate = t.up_rate;
                        down_rate = t.down_rate;
                        up_total = t.up_total;
                        down_total = t.down_total;
                    }
                }
            }

            let snap = TraySnapshot {
                connected,
                // 展示实际生效模式：全局应用 / 白名单为空时按黑名单运行
                mode: effective_mode(&settings).to_string(),
                can_allowlist: !settings.allow_apps.is_empty(),
                cn_direct: settings.cn_direct,
                node: settings.selected_node.clone(),
                up_rate,
                down_rate,
                up_total,
                down_total,
            };
            if let Some(m) = SNAP.get() {
                if let Ok(mut g) = m.lock() {
                    *g = snap.clone();
                }
            }
            let _ = app.emit("tray_state", &snap);
        }
    });
}