#![windows_subsystem = "windows"]

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

mod tray;

const CONTROLLER_PORT: u16 = 19090;
const SECRET: &str = "vela-local-9f3c2a71";
/// 当前实际使用的控制器端口：19090 被其他程序占用（如 scrcpy/adb 的端口转发）时自动改用其他空闲端口
static ACTIVE_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(CONTROLLER_PORT);
pub(crate) fn active_port() -> u16 {
    ACTIVE_PORT.load(std::sync::atomic::Ordering::Relaxed)
}
/// 内核内部请求专用本机代理端口：该监听固定出站 PROXY，不受应用分流规则影响
const INTERNAL_PORT_BASE: u16 = 17890;
static INTERNAL_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(INTERNAL_PORT_BASE);
fn internal_port() -> u16 {
    INTERNAL_PORT.load(std::sync::atomic::Ordering::Relaxed)
}
/// 混合代理与 DNS 监听端口：默认 7890 / 1053，被占用时同样顺延扫描
const MIXED_PORT_BASE: u16 = 7890;
static MIXED_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(MIXED_PORT_BASE);
fn mixed_port() -> u16 {
    MIXED_PORT.load(std::sync::atomic::Ordering::Relaxed)
}
const DNS_PORT_BASE: u16 = 1053;
static DNS_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(DNS_PORT_BASE);
fn dns_port() -> u16 {
    DNS_PORT.load(std::sync::atomic::Ordering::Relaxed)
}
/// 已连接时的内部请求代理地址（用于检查更新/下载/订阅的 curl）
fn internal_proxy_arg(connected: bool) -> Option<String> {
    if connected {
        Some(format!("http://127.0.0.1:{}", internal_port()))
    } else {
        None
    }
}
const DELAY_TEST_URL: &str = "https://www.gstatic.com/generate_204";
/// 空闲自动关闭内核：断开（保留内核）后连续多久没有「持续大流量」经过内核就关掉
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_CLOSE_AFTER: Duration = Duration::from_secs(300);
/// 保活判定阈值：单个 5 秒采样区间的平均速率达到该值才算活跃流量（直播/推流/网游远高于此，后台噪声实测 < 1 KB/s）
const IDLE_ACTIVE_RATE: u64 = 32 * 1024;

// ----------------------------------------------------------------------------
// 数据模型
// ----------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Node {
    name: String,
    server: String,
    port: u16,
    cipher: String,
    password: String,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    protocol_param: String,
    #[serde(default)]
    obfs: String,
    #[serde(default)]
    obfs_param: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct AppRule {
    id: String,
    name: String,
    #[serde(default)]
    exe: String,
    #[serde(default)]
    processes: Vec<String>,
    #[serde(default)]
    direct_domains: Vec<String>,
    #[serde(default)]
    proxy_domains: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_mode() -> String {
    "global".into()
}

fn default_theme() -> String {
    "dark".into()
}

fn default_tray_icon() -> String {
    "native".into()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Settings {
    #[serde(default)]
    subscription_url: String,
    #[serde(default)]
    selected_node: String,
    /// "allowlist" 按白名单走 VPN；"blocklist" 按黑名单排除直连；"global" 全局应用：忽略两份名单，所有应用都走 VPN
    #[serde(default = "default_mode")]
    mode: String,
    /// 白名单：允许走 VPN 的应用（用户目录保存，不进仓库）
    #[serde(default)]
    allow_apps: Vec<AppRule>,
    /// 黑名单：不走 VPN 的应用（用户目录保存，不进仓库）
    #[serde(default)]
    block_apps: Vec<AppRule>,
    /// 旧版单名单字段，仅用于首次加载时迁移，不再写出
    #[serde(rename = "apps", default, skip_serializing)]
    legacy_apps: Vec<AppRule>,
    #[serde(default = "default_true")]
    cn_direct: bool,
    /// 内网 / 局域网直连：私网地址始终直连，即使「全局代理」也不通过 VPN 流量（默认开启）
    #[serde(default = "default_true")]
    lan_direct: bool,
    /// 国内直连补充清单（默认来自项目 rules/domains_cn.txt）；cn_direct 关闭时整体忽略，视为全局代理
    #[serde(default)]
    global_direct_domains: Vec<String>,
    #[serde(default)]
    auto_start: bool,
    #[serde(default = "default_true")]
    start_minimized: bool,
    /// 断开 VPN 时保留内核常驻直通（切 direct 模式、TUN 不销毁，已建立的直连连接不断）；
    /// 关闭则断开即停内核（旧行为）
    #[serde(default = "default_true")]
    keep_on_disconnect: bool,
    /// 外观："dark" 深色 / "light" 浅色 / "system" 跟随系统（默认深色）
    #[serde(default = "default_theme")]
    theme: String,
    /// 托盘图标："native" 原生应用图标（静态，不随状态/任务栏深浅切换） /
    /// "line" 线条图标（运行时自绘，随连接状态与系统任务栏深浅切换）
    #[serde(default = "default_tray_icon")]
    tray_icon: String,
}

#[derive(Serialize)]
struct StateDto {
    settings: Settings,
    nodes: Vec<String>,
    connected: bool,
    message: String,
    version: String,
    data_dir: String,
}

// ----------------------------------------------------------------------------
// 路径
// ----------------------------------------------------------------------------

fn root_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("core").join("mihomo.exe").exists() {
                return dir.to_path_buf();
            }
            if let Some(p) = dir.ancestors().nth(3) {
                if p.join("core").join("mihomo.exe").exists() {
                    return p.to_path_buf();
                }
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn core_dir() -> PathBuf {
    root_dir().join("core")
}

/// System32 真实目录（GetSystemDirectoryW），不依赖可被改写的环境变量
#[cfg(windows)]
fn system32_dir() -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
    }
    let mut buf = vec![0u16; 260];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n > 0 && n < buf.len() {
        PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
    } else {
        PathBuf::from(r"C:\Windows\System32")
    }
}

/// 系统自带程序一律用 System32 下的绝对路径，避免按 PATH 解析被同名程序劫持
fn system32_tool(rel: &str) -> PathBuf {
    #[cfg(windows)]
    {
        system32_dir().join(rel)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(rel)
    }
}

/// 创建不弹出控制台窗口的子进程命令（Windows：CREATE_NO_WINDOW）
fn hidden_cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    c
}

/// 用户数据目录：订阅、节点、配置、日志只存这里，绝不落在项目目录（便于传仓库）。
/// 优先 %APPDATA%\Vela，降级到 %USERPROFILE%\.vela，最后才退回 exe 旁（极端情况）。
fn data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("Vela");
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".vela");
        }
    }
    root_dir().join("data")
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

fn nodes_path() -> PathBuf {
    data_dir().join("nodes.json")
}

// ----------------------------------------------------------------------------
// 设置与节点读写
// ----------------------------------------------------------------------------

/// 读取项目 rules/ 下的默认域名清单，可随仓库分发（不含用户隐私）
fn load_default_domain_file(file: &str) -> Vec<String> {
    let path = root_dir().join("rules").join(file);
    let txt = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return vec![],
    };
    let lines: Vec<String> = txt
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
        .map(|l| l.trim_start_matches("||").to_string())
        .collect();
    norm_domains(&lines)
}

/// 出厂默认设置：不含任何本机路径与预置名单（黑/白名单均为空）。
/// 两份名单均为空时默认进入「全局应用模式」：不按应用分流，所有应用都走 VPN。
fn default_settings() -> Settings {
    Settings {
        subscription_url: String::new(),
        selected_node: String::new(),
        mode: "global".into(),
        allow_apps: vec![],
        block_apps: vec![],
        legacy_apps: vec![],
        cn_direct: true,
        lan_direct: true,
        global_direct_domains: load_default_domain_file("domains_cn.txt"),
        auto_start: false,
        start_minimized: true,
        keep_on_disconnect: true,
        theme: "dark".into(),
        tray_icon: "native".into(),
    }
}

/// 原子写：先写同目录临时文件再 rename 覆盖，避免并发读取（每秒的监控线程）读到半截内容
fn write_text_atomic(path: &std::path::Path, txt: &str) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "无效的文件路径".to_string())?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
    let tmp = dir.join(format!(".{}.{}.tmp", file, std::process::id()));
    fs::write(&tmp, txt).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

/// 最近一次成功解析的设置：文件读坏时沿用上一次有效值，不静默回落到出厂默认
static LAST_GOOD_SETTINGS: OnceLock<Mutex<Option<Settings>>> = OnceLock::new();
/// 设置/节点文件缓存戳（修改时间 + 字节数）：文件未变时避免重复读盘与 JSON 解析
static SETTINGS_CACHE_STAMP: OnceLock<Mutex<Option<(SystemTime, u64)>>> = OnceLock::new();
static NODES_CACHE: OnceLock<Mutex<Option<(SystemTime, u64, Vec<Node>)>>> = OnceLock::new();
/// 主窗口是否处于展开态（隐藏销毁后重建时恢复高度与前端布局）
static MAIN_EXPANDED: AtomicBool = AtomicBool::new(false);
/// 主窗口生命周期代次：隐藏后延迟销毁与重新显示并发时，旧销毁任务自动失效
static MAIN_EPOCH: AtomicU64 = AtomicU64::new(0);
/// 主窗口上次关闭前的逻辑坐标（重建时回到原位置）
static MAIN_POS: OnceLock<Mutex<Option<(f64, f64)>>> = OnceLock::new();
/// 主窗口重建后待前端初始化完成再执行的动作（open_settings / open_rules）
static PENDING_MAIN_ACTION: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn file_stamp(path: PathBuf) -> Option<(SystemTime, u64)> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok().map(|t| (t, m.len())))
}

fn remember_settings(s: &Settings) {
    let cell = LAST_GOOD_SETTINGS.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = cell.lock() {
        *g = Some(s.clone());
    }
}

fn load_settings() -> Settings {
    let stamp = file_stamp(settings_path());
    if let Some(st) = stamp {
        let hit = SETTINGS_CACHE_STAMP
            .get()
            .and_then(|m| m.lock().ok().map(|g| *g == Some(st)))
            .unwrap_or(false);
        if hit {
            if let Some(last) = LAST_GOOD_SETTINGS.get().and_then(|m| m.lock().ok().and_then(|g| g.clone())) {
                return last;
            }
        }
    }
    let raw = fs::read_to_string(settings_path()).ok();
    let is_legacy = raw.as_deref().map(|t| {
        let v: serde_json::Value = serde_json::from_str(t).unwrap_or_default();
        v.get("apps").is_some() && v.get("allow_apps").is_none()
    }).unwrap_or(false);
    let mut s = match raw {
        Some(txt) => match serde_json::from_str::<Settings>(&txt) {
            Ok(v) => v,
            Err(_) => {
                if let Some(last) = LAST_GOOD_SETTINGS
                    .get()
                    .and_then(|m| m.lock().ok().and_then(|g| g.clone()))
                {
                    return last;
                }
                default_settings()
            }
        },
        None => default_settings(),
    };
    if is_legacy {
        // 一次性迁移旧版单名单：两份列表预置 Toline 原名单，并保留旧版自定义应用
        let def = default_settings();
        let mut allow = def.allow_apps.clone();
        for a in s.legacy_apps.drain(..) {
            let dup = allow.iter().any(|x| {
                x.processes.iter().any(|p| a.processes.iter().any(|q| p.eq_ignore_ascii_case(q)))
            });
            if !dup {
                allow.push(a);
            }
        }
        s.allow_apps = allow;
        s.block_apps = def.block_apps;
        if s.global_direct_domains.is_empty() {
            s.global_direct_domains = def.global_direct_domains;
        }
        let _ = save_settings_file(&s);
    }
    // 两份名单均为空时统一进入全局应用模式：
    // 旧版本默认 mode 为 blocklist（白名单为空时也按黑名单运行），升级后首次加载自动迁移一次
    if s.mode != "global" && s.allow_apps.is_empty() && s.block_apps.is_empty() {
        s.mode = "global".into();
        let _ = save_settings_file(&s);
    }
    // mode 保留用户选择的名单（白名单为空时也允许进入白名单编辑）；
    // 实际生效模式由 effective_mode() 计算：白名单为空自动按黑名单模式运行
    fix_selected(&mut s, &load_nodes());
    remember_settings(&s);
    if let Some(st) = stamp {
        let cell = SETTINGS_CACHE_STAMP.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = cell.lock() {
            *g = Some(st);
        }
    }
    s
}

/// 实际生效的名单模式：
/// - "global" 全局应用：忽略两份名单（及应用内自定义规则），所有应用都走 VPN；
/// - 白名单为空时自动按黑名单模式运行（空黑名单 = 不过滤，所有应用走 VPN）；
/// - `Settings::mode` 仍然保存用户选择的名单，便于非连接状态下先进白名单页添加应用。
fn effective_mode(s: &Settings) -> &'static str {
    if s.mode == "global" {
        "global"
    } else if s.mode == "blocklist" || s.allow_apps.is_empty() {
        "blocklist"
    } else {
        "allowlist"
    }
}

fn fix_selected(s: &mut Settings, nodes: &[Node]) {
    if nodes.is_empty() {
        return;
    }
    if s.selected_node.is_empty() || !nodes.iter().any(|n| n.name == s.selected_node) {
        s.selected_node = nodes[0].name.clone();
    }
}

fn save_settings_file(s: &Settings) -> Result<(), String> {
    let txt = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    write_text_atomic(&settings_path(), &txt)?;
    remember_settings(s);
    Ok(())
}

/// 解析当前应生效的外观（dark / light）。"system" 读取 Windows 应用模式（AppsUseLightTheme）。
fn resolve_theme(theme: &str) -> &'static str {
    match theme {
        "light" => "light",
        "system" => {
            if tray::is_light_app_theme() {
                "light"
            } else {
                "dark"
            }
        }
        _ => "dark",
    }
}

/// 把外观同步到主窗口底色（缩放/展开时不透出旧色），并广播给主窗口与托盘 WebView
fn apply_theme(app: &AppHandle) {
    let resolved = resolve_theme(&load_settings().theme);
    if let Some(w) = app.get_webview_window("main") {
        let bg = if resolved == "light" {
            tauri::window::Color(238, 242, 249, 255)
        } else {
            tauri::window::Color(11, 13, 18, 255)
        };
        let _ = w.set_background_color(Some(bg));
    }
    let _ = app.emit("theme_changed", resolved);
}

fn load_nodes() -> Vec<Node> {
    let stamp = file_stamp(nodes_path());
    if let Some(st) = stamp {
        if let Some(cell) = NODES_CACHE.get() {
            if let Ok(g) = cell.lock() {
                if let Some((ct, cl, v)) = g.as_ref() {
                    if *ct == st.0 && *cl == st.1 {
                        return v.clone();
                    }
                }
            }
        }
    }
    let txt = match fs::read_to_string(nodes_path()) {
        Ok(t) => t,
        Err(_) => return vec![],
    };
    let parsed = serde_json::from_str::<Vec<Node>>(&txt).unwrap_or_default();
    if let Some(st) = stamp {
        let cell = NODES_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = cell.lock() {
            *g = Some((st.0, st.1, parsed.clone()));
        }
    }
    parsed
}

fn save_nodes(nodes: &[Node]) -> Result<(), String> {
    let txt = serde_json::to_string_pretty(nodes).map_err(|e| e.to_string())?;
    write_text_atomic(&nodes_path(), &txt)
}

// ----------------------------------------------------------------------------
// 清洗工具
// ----------------------------------------------------------------------------

fn norm_domains(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        for part in raw.split(|c: char| c == ',' || c == ';' || c == '\n' || c == '\r' || c.is_whitespace()) {
            let mut d = part.trim().to_lowercase();
            if d.is_empty() {
                continue;
            }
            if let Some(pos) = d.find("://") {
                d = d[pos + 3..].to_string();
            }
            if let Some(pos) = d.find('/') {
                d = d[..pos].to_string();
            }
            if let Some(pos) = d.find(':') {
                d = d[..pos].to_string();
            }
            let d = d.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.').to_string();
            if d.is_empty() {
                continue;
            }
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

fn norm_processes(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        for part in raw.split(|c: char| c == ',' || c == ';' || c == '\n' || c == '\r') {
            let p = part.trim();
            let p = p.rsplit(|c| c == '\\' || c == '/').next().unwrap_or(p).trim();
            if p.is_empty() {
                continue;
            }
            let p = if p.to_lowercase().ends_with(".exe") { p.to_string() } else { format!("{}.exe", p) };
            if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&p)) {
                out.push(p);
            }
        }
    }
    out
}

fn clean_settings(mut s: Settings) -> Settings {
    s.subscription_url = s.subscription_url.trim().to_string();
    if !matches!(s.mode.as_str(), "allowlist" | "blocklist" | "global") {
        s.mode = "global".into();
    }
    // 白名单为空时不改写 mode（保留用户选择），由 effective_mode() 决定实际生效模式
    if !matches!(s.theme.as_str(), "dark" | "light" | "system") {
        s.theme = "dark".into();
    }
    if !matches!(s.tray_icon.as_str(), "native" | "line") {
        s.tray_icon = "native".into();
    }
    s.global_direct_domains = norm_domains(&s.global_direct_domains);
    for list in [&mut s.allow_apps, &mut s.block_apps] {
        for a in list.iter_mut() {
            a.name = a.name.trim().to_string();
            a.exe = a.exe.trim().to_string();
            a.processes = norm_processes(&a.processes);
            a.direct_domains = norm_domains(&a.direct_domains);
            a.proxy_domains = norm_domains(&a.proxy_domains);
        }
        list.retain(|a| !a.processes.is_empty());
    }
    s
}

fn yq(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ").replace('\r', " ");
    format!("\"{}\"", escaped)
}

// ----------------------------------------------------------------------------
// 规则生成
// ----------------------------------------------------------------------------

/// 卸载器 / 安装器 / 崩溃上报等与网络分流无关的辅助 exe，不加入应用进程规则
fn is_junk_proc_name(name: &str) -> bool {
    let n = name.to_lowercase();
    let stem = n.strip_suffix(".exe").unwrap_or(&n);
    const EXACT: &[&str] = &["rar", "winrar", "unrar", "unins000", "devcon", "openconsole", "elevate"];
    if EXACT.contains(&stem) {
        return true;
    }
    for p in [
        "unins", "uninstall", "卸载", "crashpad", "crashsender", "vcredist", "vc_redist",
        "dxsetup", "installer", "setup", "upgrade", "updater", "update", "repair", "writemini",
        "minidump",
    ] {
        if stem.contains(p) {
            return true;
        }
    }
    false
}

/// 扫描应用安装目录中的 exe 进程名。
/// 递归最多 4 层子目录，覆盖在深层目录里的实际联网进程（如迅雷的
/// `Program\resources\bin\SDK\DownloadSDKServer.exe` 下载内核——只扫一层子目录会漏掉，
/// 连接时迅雷还没启动的话规则里就没有它，该进程的流量会走 VPN）。
/// 设遍历条目与 exe 数量上限，避免大目录（Steam 等）扫描过慢。
fn scan_app_dir(exe: &str) -> Vec<String> {
    const MAX_DEPTH: usize = 4;
    const MAX_VISITED: usize = 4000;
    const MAX_EXE: usize = 60;
    let mut out: Vec<String> = Vec::new();
    let p = std::path::Path::new(exe);
    let Some(dir) = p.parent() else { return out };
    if dir.parent().is_none() {
        return out; // 盘符根目录，不扫描
    }
    let low = dir.to_string_lossy().to_lowercase();
    let leaf = dir.file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
    if low.starts_with("c:\\windows") || ["desktop", "downloads", "documents"].contains(&leaf.as_str()) {
        return out;
    }
    let mut visited = 0usize;
    // 广度优先（VecDeque），浅层 exe 优先入列，深层目录在数量上限内也能轮到
    let mut queue: std::collections::VecDeque<(std::path::PathBuf, usize)> =
        std::collections::VecDeque::new();
    queue.push_back((dir.to_path_buf(), 0));
    while let Some((d, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if visited >= MAX_VISITED || out.len() >= MAX_EXE {
                return out;
            }
            visited += 1;
            let Ok(ft) = e.file_type() else { continue };
            let name_os = e.file_name();
            let name = name_os.to_string_lossy();
            if ft.is_file() {
                let nl = name.to_lowercase();
                if nl.ends_with(".exe")
                    && !is_junk_proc_name(&name)
                    && !out.iter().any(|x| x.eq_ignore_ascii_case(&name))
                {
                    out.push(name.to_string());
                }
            } else if ft.is_dir() && depth < MAX_DEPTH {
                let dn = name.to_lowercase();
                // steamapps 下装着其他游戏，node_modules 等不是应用本体，整棵子树跳过
                if ["steamapps", "node_modules", "$recycle.bin", "__pycache__"].contains(&dn.as_str()) {
                    continue;
                }
                queue.push_back((e.path(), depth + 1));
            }
        }
    }
    out
}

static APP_DIR_CACHE: OnceLock<Mutex<std::collections::HashMap<String, (Instant, Vec<String>)>>> = OnceLock::new();
const APP_DIR_CACHE_TTL: Duration = Duration::from_secs(300);
static PROC_SNAP_CACHE: OnceLock<Mutex<(Instant, Vec<(String, String)>)>> = OnceLock::new();

fn proc_snapshot() -> Vec<(String, String)> {
    let cell = PROC_SNAP_CACHE.get_or_init(|| Mutex::new((Instant::now() - Duration::from_secs(60), Vec::new())));
    {
        let g = cell.lock().unwrap_or_else(|e| e.into_inner());
        if g.0.elapsed() < Duration::from_secs(3) && !g.1.is_empty() {
            return g.1.clone();
        }
    }
    // 只取进程 exe 路径：不刷新网络/磁盘/组件，也不刷新内存与 CPU
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(
        sysinfo::ProcessRefreshKind::new().with_exe(sysinfo::UpdateKind::Always),
    );
    let mut v: Vec<(String, String)> = Vec::new();
    for p in sys.processes().values() {
        let Some(exe) = p.exe() else { continue };
        let Some(name) = exe.file_name().and_then(|s| s.to_str()) else { continue };
        v.push((name.to_string(), exe.to_string_lossy().to_string()));
    }
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    *g = (Instant::now(), v);
    g.1.clone()
}

/// 迅雷系常驻辅助进程：下载内核 DownloadSDKServer.exe 与服务平台 XLServicePlatform.exe
/// 可能位于 ProgramData / Common Files 等服务目录，不在安装目录扫描范围内；即使当前未运行也要写进规则，
/// 否则连接后再启动迅雷（或下载内核由服务拉起）时，它的流量不会命中黑名单而走 VPN。
const THUNDER_EXTRA_PROCS: &[&str] = &["DownloadSDKServer.exe", "XLServicePlatform.exe"];

fn is_thunder_path(path_low: &str) -> bool {
    path_low.contains("\\thunder network\\") || path_low.contains("\\xunlei\\") || path_low.contains("\\thunder\\")
}

fn is_thunder_app(app: &AppRule) -> bool {
    if is_thunder_path(&app.exe.to_lowercase()) {
        return true;
    }
    app.processes.iter().any(|p| {
        let n = p.to_lowercase();
        n.starts_with("thunder") || n.starts_with("xunlei") || n == "downloadsdkserver.exe" || n == "xlserviceplatform.exe"
    })
}

/// 应用对应的实际进程名集合：配置的进程名 + 已知常驻辅助进程 + 安装目录内的子进程 + 正在运行且位于安装目录（或同品牌目录）下的进程。
/// 很多应用列表里只记录了启动器（如 FFXIVBootV3.exe、GameViewer.exe、迅雷 Thunder.exe），真正联网的是同目录/子目录里的
/// 其他 exe（ffxiv_dx11.exe、GameViewerServer.exe、DownloadSDKServer.exe），只按配置的进程名匹配会导致分流看似不生效。
fn expand_app_processes(app: &AppRule) -> Vec<String> {
    const MAX_APP_PROCS: usize = 96;
    let mut out: Vec<String> = Vec::new();
    let push = |out: &mut Vec<String>, name: &str| {
        let n = name.trim();
        // 逗号会破坏 mihomo 规则行（PROCESS-NAME,x,DIRECT）的字段分隔，来自磁盘/运行进程的名字要过滤
        if n.is_empty() || n.contains(',') || out.len() >= MAX_APP_PROCS {
            return;
        }
        if out.iter().any(|x| x.eq_ignore_ascii_case(n)) {
            return;
        }
        out.push(n.to_string());
    };
    for p in &app.processes {
        push(&mut out, p);
    }
    let thunder = is_thunder_app(app);
    if thunder {
        for n in THUNDER_EXTRA_PROCS {
            push(&mut out, n);
        }
    }
    let exe = app.exe.trim();
    if exe.is_empty() {
        return out;
    }
    // 1) 安装目录 + 深层子目录里的 exe（最多 4 层）
    let dir_names = {
        let cell = APP_DIR_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
        match g.get(exe).filter(|(at, _)| at.elapsed() < APP_DIR_CACHE_TTL).map(|(_, v)| v.clone()) {
            Some(v) => v,
            None => {
                let v = scan_app_dir(exe);
                g.insert(exe.to_string(), (Instant::now(), v.clone()));
                v
            }
        }
    };
    for n in &dir_names {
        push(&mut out, n);
    }
    // 2) 正在运行且路径位于应用安装目录内的进程（覆盖深层版本目录里的辅助进程，如 QQKit.exe）；
    //    迅雷系还会纳入运行在 Thunder Network 同名品牌目录（ProgramData / Common Files）下的进程
    let exe_low = exe.to_lowercase();
    if let Some(idx) = exe_low.rfind('\\') {
        let root = &exe_low[..idx + 1];
        for (name, path) in proc_snapshot() {
            let lp = path.to_lowercase();
            let in_root = lp.starts_with(root);
            let same_brand = thunder && is_thunder_path(&lp);
            if !in_root && !same_brand {
                continue;
            }
            if in_root && lp[root.len()..].contains("\\steamapps\\") {
                continue;
            }
            push(&mut out, &name);
        }
    }
    out
}

fn build_rules(s: &Settings) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();

    // 0) 内网 / 局域网直连：无论国内直连还是全局代理，私网地址都不通过 VPN 流量；可在规则页单独关闭
    if s.lan_direct {
        for r in [
            "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve",
            "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
            "IP-CIDR,172.16.0.0/12,DIRECT,no-resolve",
            "IP-CIDR,192.168.0.0/16,DIRECT,no-resolve",
            "IP-CIDR,100.64.0.0/10,DIRECT,no-resolve",
            "IP-CIDR,169.254.0.0/16,DIRECT,no-resolve",
            "IP-CIDR,224.0.0.0/4,DIRECT,no-resolve",
            "IP-CIDR6,::1/128,DIRECT,no-resolve",
            "IP-CIDR6,fc00::/7,DIRECT,no-resolve",
            "IP-CIDR6,fe80::/10,DIRECT,no-resolve",
            "GEOSITE,private,DIRECT",
        ] {
            rules.push(r.into());
        }
    }

    let mode = effective_mode(s);
    let global = mode == "global";
    let block = mode == "blocklist";
    // 全局应用忽略两份名单及应用内自定义规则，不生成任何进程规则
    let empty: Vec<AppRule> = Vec::new();
    // 当前生效名单决定应用默认出口；另一份名单的应用自定义规则同样保留
    let active = if global { &empty } else if block { &s.block_apps } else { &s.allow_apps };
    let inactive = if global { &empty } else if block { &s.allow_apps } else { &s.block_apps };

    // 去重后的进程级自定义规则（当前名单优先）
    struct ProcRule {
        process: String,
        direct: Vec<String>,
        proxy: Vec<String>,
    }
    let mut proc_rules: Vec<ProcRule> = Vec::new();
    let mut active_procs: Vec<String> = Vec::new();
    for (is_active, apps) in [(true, active), (false, inactive)] {
        for a in apps {
            let procs = expand_app_processes(a);
            for p in &procs {
                if is_active && !active_procs.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                    active_procs.push(p.clone());
                }
                if let Some(ex) = proc_rules.iter_mut().find(|x| x.process.eq_ignore_ascii_case(p)) {
                    for d in &a.proxy_domains {
                        if !ex.proxy.contains(d) { ex.proxy.push(d.clone()); }
                    }
                    for d in &a.direct_domains {
                        if !ex.direct.contains(d) { ex.direct.push(d.clone()); }
                    }
                } else {
                    proc_rules.push(ProcRule {
                        process: p.clone(),
                        direct: a.direct_domains.clone(),
                        proxy: a.proxy_domains.clone(),
                    });
                }
            }
        }
    }

    // 1) 应用内自定义规则（最高优先级，仅对本应用生效，覆盖公用清单与默认出口）
    for pr in &proc_rules {
        for d in &pr.proxy {
            rules.push(format!("AND,((PROCESS-NAME,{}),(DOMAIN-SUFFIX,{})),PROXY", pr.process, d));
        }
        for d in &pr.direct {
            rules.push(format!("AND,((PROCESS-NAME,{}),(DOMAIN-SUFFIX,{})),DIRECT", pr.process, d));
        }
    }

    // 2) 黑名单内应用默认直连（白名单模式下名单外应用最后会 MATCH,DIRECT，无需提前判断）
    if block {
        for p in &active_procs {
            rules.push(format!("PROCESS-NAME,{},DIRECT", p));
        }
    }

    // 3) 国内直连（全局规则，不按应用展开）：
    //    名单外应用最终本来就直连，所以国内域名/直连规则对所有应用全局生效与按应用包 AND 完全等价，
    //    规则数从「应用数 × 域名数」降为域名条数
    if s.cn_direct {
        for d in &s.global_direct_domains {
            rules.push(format!("DOMAIN-SUFFIX,{},DIRECT", d));
        }
        rules.push("GEOSITE,cn,DIRECT".into());
        rules.push("GEOIP,CN,DIRECT,no-resolve".into());
    }

    // 4) 应用默认出口兜底（黑名单 / 全局应用均让所有应用走 VPN）
    if block || global {
        rules.push("MATCH,PROXY".into());
    } else {
        for p in &active_procs {
            rules.push(format!("PROCESS-NAME,{},PROXY", p));
        }
        rules.push("MATCH,DIRECT".into());
    }
    rules
}

/// 是否真的需要按进程反查：两份名单均为空、或全局应用模式下 build_rules 不会生成任何 PROCESS-NAME 规则
fn has_process_rules(s: &Settings) -> bool {
    if effective_mode(s) == "global" {
        return false;
    }
    !s.allow_apps.is_empty() || !s.block_apps.is_empty()
}

fn generate_config(s: &Settings, nodes: &[Node]) -> String {
    let mut out = String::new();
    let find_process_mode = if has_process_rules(s) { "always" } else { "off" };
    out.push_str(&format!(
        "mixed-port: {}\nallow-lan: false\nbind-address: 127.0.0.1\nmode: rule\nlog-level: warning\nipv6: false\nunified-delay: true\ntcp-concurrent: true\nfind-process-mode: {}\ngeo-auto-update: false\nexternal-controller: 127.0.0.1:{}\nsecret: {}\n\n",
        mixed_port(),
        find_process_mode,
        active_port(),
        yq(SECRET)
    ));
    out.push_str("profile:\n  store-selected: false\n  store-fake-ip: true\n\n");
    out.push_str(&format!(
        "dns:\n  enable: true\n  listen: 127.0.0.1:{}\n  ipv6: false\n  enhanced-mode: fake-ip\n  fake-ip-range: 198.18.0.1/16\n  fake-ip-filter:\n    - \"*.lan\"\n    - \"*.local\"\n    - \"localhost.ptlogin2.qq.com\"\n    - \"+.msftconnecttest.com\"\n    - \"+.msftncsi.com\"\n    - \"time.*.com\"\n    - \"ntp.*.com\"\n    - \"+.pool.ntp.org\"\n  default-nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  proxy-server-nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  nameserver-policy:\n    \"geosite:cn,private\":\n      - 223.5.5.5\n      - 119.29.29.29\n\n",
        dns_port()
    ));
    out.push_str(
        "sniffer:\n  enable: true\n  parse-pure-ip: false\n  override-destination: true\n  sniff:\n    HTTP:\n      ports: [80, 8080-8880]\n      override-destination: true\n    TLS:\n      ports: [443, 8443]\n    QUIC:\n      ports: [443, 8443]\n  skip-domain:\n    - \"Mijia Cloud\"\n\n",
    );
    out.push_str(
        "tun:\n  enable: true\n  stack: gvisor\n  auto-route: true\n  auto-detect-interface: true\n  dns-hijack:\n    - any:53\n    - tcp://any:53\n  mtu: 1500\n\n",
    );

    // 代理节点
    out.push_str("proxies:\n");
    for n in nodes {
        out.push_str(&format!(
            "  - name: {}\n    type: ssr\n    server: {}\n    port: {}\n    cipher: {}\n    password: {}\n    protocol: {}\n    protocol-param: {}\n    obfs: {}\n    obfs-param: {}\n    udp: false\n",
            yq(&n.name),
            yq(&n.server),
            n.port,
            yq(&n.cipher),
            yq(&n.password),
            yq(&n.protocol),
            yq(&n.protocol_param),
            yq(&n.obfs),
            yq(&n.obfs_param)
        ));
    }
    out.push('\n');

    // 选择组：当前选中的节点排第一
    out.push_str("proxy-groups:\n  - name: \"PROXY\"\n    type: select\n    proxies:\n");
    let mut ordered: Vec<&Node> = Vec::new();
    if let Some(sel) = nodes.iter().find(|n| n.name == s.selected_node) {
        ordered.push(sel);
    }
    for n in nodes {
        if n.name != s.selected_node {
            ordered.push(n);
        }
    }
    for n in ordered {
        out.push_str(&format!("      - {}\n", yq(&n.name)));
    }
    out.push('\n');

    // 内部请求专用入口：固定出站 PROXY，不受白名单/黑名单等应用分流规则影响
    out.push_str(&format!(
        "listeners:\n  - name: vela-internal\n    type: mixed\n    listen: 127.0.0.1\n    port: {}\n    proxy: PROXY\n\n",
        internal_port()
    ));

    out.push_str("rules:\n");
    for r in build_rules(s) {
        out.push_str(&format!("  - {}\n", r));
    }
    out
}

// ----------------------------------------------------------------------------
// 测速：已连接时复用主内核；未连接时临时拉起一个不带 TUN 的测速内核
// ----------------------------------------------------------------------------

fn generate_test_config(nodes: &[Node], port: u16) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "mixed-port: 0\nallow-lan: false\nbind-address: 127.0.0.1\nmode: rule\nlog-level: silent\nipv6: false\nunified-delay: true\nexternal-controller: 127.0.0.1:{}\nsecret: {}\n\n",
        port,
        yq(SECRET)
    ));
    out.push_str("proxies:\n");
    for n in nodes {
        out.push_str(&format!(
            "  - name: {}\n    type: ssr\n    server: {}\n    port: {}\n    cipher: {}\n    password: {}\n    protocol: {}\n    protocol-param: {}\n    obfs: {}\n    obfs-param: {}\n    udp: false\n",
            yq(&n.name),
            yq(&n.server),
            n.port,
            yq(&n.cipher),
            yq(&n.password),
            yq(&n.protocol),
            yq(&n.protocol_param),
            yq(&n.obfs),
            yq(&n.obfs_param)
        ));
    }
    out.push('\n');
    out.push_str("proxy-groups:\n  - name: \"PROXY\"\n    type: select\n    proxies:\n");
    for n in nodes {
        out.push_str(&format!("      - {}\n", yq(&n.name)));
    }
    out.push_str("\nrules:\n  - MATCH,DIRECT\n");
    out
}

struct TempCore {
    child: Child,
    port: u16,
}

/// 测速内核全局互斥：并发调用会共用同一份 test_core.yaml / test_core.log 互相截断
static TEST_GATE: Mutex<()> = Mutex::new(());

impl TempCore {
    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(19091)
}

fn start_test_core(nodes: &[Node]) -> Result<TempCore, String> {
    if nodes.is_empty() {
        return Err("没有可用节点，请先更新订阅".into());
    }
    if !core_dir().join("mihomo.exe").exists() {
        return Err("找不到内核 core/mihomo.exe".into());
    }
    fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
    let port = free_port();
    let cfg_path = data_dir().join("test_core.yaml");
    fs::write(&cfg_path, generate_test_config(nodes, port)).map_err(|e| e.to_string())?;
    let log = fs::File::create(data_dir().join("test_core.log")).map_err(|e| e.to_string())?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(core_dir().join("mihomo.exe"));
    cmd.arg("-d").arg(core_dir()).arg("-f").arg(&cfg_path);
    cmd.current_dir(core_dir());
    cmd.stdout(Stdio::from(log)).stderr(Stdio::from(log2));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("测速内核启动失败: {}", e))?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return Err("测速内核提前退出".into());
        }
        if let Ok((200, _)) = api_at(port, "GET", "/version", None) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        return Err("测速内核启动超时".into());
    }
    Ok(TempCore { child, port })
}

fn delay_query() -> String {
    format!("timeout=4000&url={}", url_encode(DELAY_TEST_URL))
}

fn test_one_at(port: u16, name: &str) -> Result<u32, String> {
    let path = format!("/proxies/{}/delay?{}", url_encode(name), delay_query());
    match api_at(port, "GET", &path, None) {
        Ok((200, body)) => {
            let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
            Ok(v.get("delay").and_then(|d| d.as_u64()).unwrap_or(0) as u32)
        }
        Ok((code, _)) => Err(format!("测速失败({})", code)),
        Err(e) => Err(format!("测速失败: {}", e)),
    }
}

fn test_all_at(port: u16) -> Result<std::collections::HashMap<String, u32>, String> {
    let path = format!("/group/PROXY/delay?{}", delay_query());
    match api_at(port, "GET", &path, None) {
        Ok((200, body)) => {
            let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
            let mut map = std::collections::HashMap::new();
            if let Some(obj) = v.as_object() {
                for (k, val) in obj {
                    if let Some(d) = val.as_u64() {
                        map.insert(k.clone(), d as u32);
                    }
                }
            }
            Ok(map)
        }
        Ok((code, _)) => Err(format!("测速失败({})", code)),
        Err(e) => Err(format!("测速失败: {}", e)),
    }
}

// ----------------------------------------------------------------------------
// 订阅解析（SSR）
// ----------------------------------------------------------------------------

fn b64_loose(s: &str) -> Option<Vec<u8>> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut t = clean.replace('-', "+").replace('_', "/");
    while t.len() % 4 != 0 {
        t.push('=');
    }
    base64::engine::general_purpose::STANDARD.decode(t.as_bytes()).ok()
}

fn parse_ssr_link(line: &str) -> Option<Node> {
    let body = line.strip_prefix("ssr://")?.trim();
    let decoded = b64_loose(body)?;
    let text = String::from_utf8_lossy(&decoded).to_string();
    let (main, query) = match text.split_once("/?") {
        Some((m, q)) => (m, q),
        None => (text.as_str(), ""),
    };
    let parts: Vec<&str> = main.splitn(6, ':').collect();
    if parts.len() < 6 {
        return None;
    }
    let server = parts[0].trim().to_string();
    let port: u16 = parts[1].trim().parse().ok()?;
    let protocol = parts[2].trim().to_string();
    let method = parts[3].trim().to_string();
    let obfs = parts[4].trim().to_string();
    let password = String::from_utf8_lossy(&b64_loose(parts[5])?).to_string();
    // 公告占位节点
    if protocol == "origin" && method == "none" && obfs == "plain" {
        return None;
    }
    let mut remarks = String::new();
    let mut obfs_param = String::new();
    let mut protocol_param = String::new();
    for kv in query.split('&') {
        let Some((k, v)) = kv.split_once('=') else { continue };
        let val = b64_loose(v).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
        match k {
            "remarks" => remarks = val,
            "obfsparam" => obfs_param = val,
            "protoparam" => protocol_param = val,
            _ => {}
        }
    }
    let name = if remarks.trim().is_empty() {
        format!("{}:{}", server, port)
    } else {
        remarks.trim().to_string()
    };
    Some(Node {
        name,
        server,
        port,
        cipher: method,
        password,
        protocol,
        protocol_param,
        obfs,
        obfs_param,
    })
}

fn parse_subscription(raw: &str) -> Result<Vec<Node>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("订阅返回内容为空".into());
    }
    let text = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        b64_loose(trimmed)
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .ok_or_else(|| "订阅内容无法解码".to_string())?
    };
    let mut nodes: Vec<Node> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(n) = parse_ssr_link(l) {
            let mut name = n.name.clone();
            let mut idx = 2;
            while nodes.iter().any(|x| x.name == name) {
                name = format!("{} ({})", n.name, idx);
                idx += 1;
            }
            nodes.push(Node { name, ..n });
        }
    }
    if nodes.is_empty() {
        return Err("未在订阅中识别到 SSR 节点".into());
    }
    Ok(nodes)
}

// ----------------------------------------------------------------------------
// 本地控制器 HTTP（纯 TCP，仅 127.0.0.1）
// ----------------------------------------------------------------------------

fn http_local(port: u16, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let addr = format!("127.0.0.1:{}", port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\nAccept: application/json\r\n",
        method, path, addr, SECRET
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body_bytes.len()));
    let mut data = req.into_bytes();
    data.extend_from_slice(body_bytes);
    stream.write_all(&data).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    // 响应头与响应体在字节层面分离，避免多字节字符被截断
    let split_pos = buf.windows(4).position(|w| w == b"\r\n\r\n");
    let Some(split_pos) = split_pos else {
        return Err("控制器响应格式异常".into());
    };
    let head = String::from_utf8_lossy(&buf[..split_pos]).to_string();
    let rest = &buf[split_pos + 4..];
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body_bytes = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        dechunk_bytes(rest)
    } else {
        rest.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body_bytes).to_string()))
}

fn dechunk_bytes(data: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut rest = data;
    loop {
        let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let size_line = String::from_utf8_lossy(&rest[..pos]).to_string();
        let size = usize::from_str_radix(
            size_line.trim().split(';').next().unwrap_or("0").trim(),
            16,
        )
        .unwrap_or(0);
        if size == 0 {
            break;
        }
        let after = &rest[pos + 2..];
        if after.len() < size {
            out.extend_from_slice(after);
            break;
        }
        out.extend_from_slice(&after[..size]);
        let mut next = &after[size..];
        if next.starts_with(b"\r\n") {
            next = &next[2..];
        }
        rest = next;
    }
    out
}

fn api_at(port: u16, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), String> {
    http_local(port, method, path, body)
}

fn api(method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), String> {
    http_local(active_port(), method, path, body)
}

// ----------------------------------------------------------------------------
// 内核进程管理
// ----------------------------------------------------------------------------

struct CoreState {
    child: Option<Child>,
    connected: bool,
    message: String,
    /// 当前内核启动时加载的配置指纹，用于判断「断开后再连接」能否热切回规则模式
    cfg_hash: Option<u64>,
}

#[derive(Clone)]
struct AppState {
    inner: Arc<CoreInner>,
}

struct CoreInner {
    core: Mutex<CoreState>,
    /// 串行化连接/断开操作，避免保存设置、连接、断开并发触发多个 start() 互相踩踏
    gate: Mutex<()>,
}

/// 选择空闲本机端口：从 base 起顺延查找 32 个；check_udp 时同时检查 UDP（DNS 监听同时占 TCP+UDP）；都不可用则让系统分配
fn pick_free_port(base: u16, check_udp: bool) -> Option<u16> {
    for p in base..base.saturating_add(32) {
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_err() {
            continue;
        }
        if check_udp && std::net::UdpSocket::bind(("127.0.0.1", p)).is_err() {
            continue;
        }
        return Some(p);
    }
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
}

/// 选择空闲的控制器端口：优先 19090，被占则顺延查找；都不可用则让系统分配
fn pick_controller_port() -> Option<u16> {
    pick_free_port(CONTROLLER_PORT, false)
}

/// 选择内部请求专用本机代理端口（17890 起顺延，避开其他本地代理默认端口）
fn pick_internal_port() -> Option<u16> {
    pick_free_port(INTERNAL_PORT_BASE, false)
}

/// 清理残留的 Vela 内核：只杀命令行指向本安装目录 core/ 的 mihomo.exe，不误伤用户其他 mihomo 实例
fn kill_stale_kernels() {
    let core_low = core_dir().to_string_lossy().to_lowercase();
    for _ in 0..20 {
        let mut sys = sysinfo::System::new();
        sys.refresh_processes_specifics(
            sysinfo::ProcessRefreshKind::new()
                .with_exe(sysinfo::UpdateKind::Always)
                .with_cmd(sysinfo::UpdateKind::Always),
        );
        let mut any = false;
        for (pid, p) in sys.processes() {
            if pid.as_u32() == std::process::id() {
                continue;
            }
            if !p.name().eq_ignore_ascii_case("mihomo.exe") {
                continue;
            }
            if p.cmd()
                .iter()
                .any(|a| a.to_lowercase().contains(&core_low))
            {
                any = true;
                let _ = p.kill();
            }
        }
        if !any {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl CoreInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, CoreState> {
        match self.core.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn connected(&self) -> bool {
        self.lock().connected
    }

    /// 内核子进程是否仍存活（顺带清掉已退出子进程的状态）
    fn kernel_alive(&self) -> bool {
        let mut st = self.lock();
        match st.child.as_mut() {
            Some(ch) => match ch.try_wait() {
                Ok(None) => true,
                _ => {
                    st.child = None;
                    st.cfg_hash = None;
                    false
                }
            },
            None => false,
        }
    }

    fn message(&self) -> String {
        self.lock().message.clone()
    }

    fn set_message(&self, msg: impl Into<String>) {
        self.lock().message = msg.into();
    }

    fn hash_cfg(s: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        h.finish()
    }

    /// 切换内核运行模式（rule / direct / global），不重启内核、不重建 TUN
    fn set_mode(mode: &str) -> bool {
        let body = serde_json::json!({ "mode": mode }).to_string();
        matches!(api("PATCH", "/configs", Some(&body)), Ok((200, _)) | Ok((204, _)))
    }

    /// 立刻关闭仍在走代理节点的旧连接（断开后代理流量不再延续）；直连连接保留不动
    fn close_proxy_connections() {
        let Ok((200, body)) = api("GET", "/connections", None) else { return };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
        let Some(arr) = v.get("connections").and_then(|c| c.as_array()) else { return };
        for c in arr {
            let Some(id) = c.get("id").and_then(|s| s.as_str()) else { continue };
            let Some(chains) = c.get("chains").and_then(|a| a.as_array()) else { continue };
            let is_direct = chains.iter().any(|x| {
                x.as_str().map(|s| s.eq_ignore_ascii_case("DIRECT")).unwrap_or(false)
            });
            if !is_direct && !id.is_empty() {
                let _ = api("DELETE", &format!("/connections/{}", id), None);
            }
        }
    }

    /// 硬停止内核：取走子进程后立刻释放锁，杀进程/等待都在锁外完成（退出程序 / 重启内核时用）
    fn stop(&self) {
        let child = {
            let mut st = self.lock();
            let c = st.child.take();
            st.connected = false;
            st.cfg_hash = None;
            st.message = "未连接".into();
            c
        };
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// 断开连接（软断开）：不杀内核，把内核切到直连模式，TUN 网卡保留——
    /// 经 TUN 的已有连接（如黑名单排除应用的直播长连接）不会被拆断；
    /// 同时断开仍在走代理节点的旧连接，让代理流量立刻停止。
    /// 用户关闭「断开后保留直通」时按旧行为直接停内核；内核不在或切换失败时也退回硬停止。
    fn disconnect(&self) {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if !load_settings().keep_on_disconnect {
            self.stop();
            return;
        }
        let alive = {
            let mut st = self.lock();
            match st.child.as_mut() {
                Some(ch) => match ch.try_wait() {
                    Ok(None) => true,
                    _ => { st.child = None; st.cfg_hash = None; false }
                },
                None => false,
            }
        };
        if alive && Self::set_mode("direct") {
            Self::close_proxy_connections();
            let mut st = self.lock();
            st.connected = false;
            st.message = "未连接".into();
        } else {
            self.stop();
        }
    }

    /// 断开后再连接的热路径：内核仍在且配置未变时只切回规则模式，
    /// 不重启内核、不重建 TUN，正在进行的直连长连接不会被中断。
    fn hot_reconnect(&self, settings: &Settings, nodes: &[Node], cfg_hash: u64) -> bool {
        {
            let mut st = self.lock();
            let alive = match st.child.as_mut() {
                Some(ch) => match ch.try_wait() {
                    Ok(None) => true,
                    _ => { st.child = None; st.cfg_hash = None; false }
                },
                None => false,
            };
            if !alive || st.cfg_hash != Some(cfg_hash) {
                return false;
            }
        }
        if !Self::set_mode("rule") {
            return false;
        }
        let selected = nodes
            .iter()
            .find(|n| n.name == settings.selected_node)
            .map(|n| n.name.clone())
            .unwrap_or_else(|| nodes[0].name.clone());
        let body = serde_json::json!({ "name": selected }).to_string();
        let _ = api("PUT", "/proxies/PROXY", Some(&body));
        let mut st = self.lock();
        st.connected = true;
        st.message = "已连接".into();
        true
    }

    /// 配置有变化（切换黑白名单、改规则、换节点、更新订阅）但内核仍在时，用 `PUT /configs` 热重载。
    /// mihomo 的 ReCreateTun 在 TUN 配置相同（我们的 TUN 段固定）时会跳过重建网卡，只更新规则/节点，
    /// 所以已建立的直连连接（如 B 站直播）不会被断开。失败时返回 false 由调用方回退冷启动。
    fn hot_reload(&self, settings: &Settings, nodes: &[Node], cfg: &str, cfg_hash: u64) -> bool {
        let alive = {
            let mut st = self.lock();
            match st.child.as_mut() {
                Some(ch) => match ch.try_wait() {
                    Ok(None) => true,
                    _ => { st.child = None; st.cfg_hash = None; false }
                },
                None => false,
            }
        };
        if !alive {
            return false;
        }
        let cfg_path = data_dir().join("config.yaml");
        if fs::write(&cfg_path, cfg).is_err() {
            return false;
        }
        // mihomo 的 PUT /configs 要求 path 必须位于其 home 目录（-d 指定的 core/）内，
        // 所以这里写一份内核目录下的临时配置，热重载完成后删除
        let reload_path = core_dir().join("reload.yaml");
        if fs::write(&reload_path, cfg).is_err() {
            return false;
        }
        let body = serde_json::json!({ "path": reload_path.to_string_lossy() }).to_string();
        let ok = matches!(
            api("PUT", "/configs?force=true", Some(&body)),
            Ok((200, _)) | Ok((204, _))
        );
        let _ = fs::remove_file(&reload_path);
        if !ok {
            return false;
        }
        // 重载后重新选中节点，确保 PROXY 组指向当前线路（配置里选中的节点排第一，这里再显式确认一次）
        let selected = nodes
            .iter()
            .find(|n| n.name == settings.selected_node)
            .map(|n| n.name.clone())
            .unwrap_or_else(|| nodes[0].name.clone());
        let sel_body = serde_json::json!({ "name": selected }).to_string();
        let _ = api("PUT", "/proxies/PROXY", Some(&sel_body));
        let mut st = self.lock();
        st.cfg_hash = Some(cfg_hash);
        st.connected = true;
        st.message = "已连接".into();
        true
    }

    /// 启动内核：长时间等待控制器就绪期间不持有 core 锁，托盘弹窗/状态查询不会被卡住
    fn start(&self, settings: &Settings, nodes: &[Node]) -> Result<(), String> {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if nodes.is_empty() {
            let e = "没有可用节点，请先更新订阅".to_string();
            self.set_message(e.clone());
            return Err(e);
        }
        if !core_dir().join("mihomo.exe").exists() {
            let e = "找不到内核 core/mihomo.exe".to_string();
            self.set_message(e.clone());
            return Err(e);
        }
        fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
        // 内核存活时沿用当前控制器端口，算配置指纹后尝试热重连 / 热重载
        if self.kernel_alive() {
            let cfg = generate_config(settings, nodes);
            let cfg_hash = Self::hash_cfg(&cfg);
            if self.hot_reconnect(settings, nodes, cfg_hash) {
                return Ok(());
            }
            if self.hot_reload(settings, nodes, &cfg, cfg_hash) {
                return Ok(());
            }
        }
        self.stop();
        // 清理可能残留的内核进程（上次异常退出 / 旧版 Vela 被强杀遗留）；只杀命令行指向本安装目录 core/ 的
        kill_stale_kernels();
        // 控制器端口不写死：优先 19090，被其他程序占用（如 scrcpy/adb 的端口转发）就顺延选空闲端口，
        // 避免新内核 External controller listen error 启动失败
        let Some(port) = pick_controller_port() else {
            let e = "找不到可用的控制器端口".to_string();
            self.set_message(e.clone());
            return Err(e);
        };
        ACTIVE_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
        if let Some(iport) = pick_internal_port() {
            INTERNAL_PORT.store(iport, std::sync::atomic::Ordering::Relaxed);
        }
        // 数据面端口同样顺延扫描：7890（混合代理）与 1053（DNS，TCP+UDP）
        if let Some(mport) = pick_free_port(MIXED_PORT_BASE, false) {
            MIXED_PORT.store(mport, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(dport) = pick_free_port(DNS_PORT_BASE, true) {
            DNS_PORT.store(dport, std::sync::atomic::Ordering::Relaxed);
        }
        let cfg = generate_config(settings, nodes);
        let cfg_hash = Self::hash_cfg(&cfg);
        let cfg_path = data_dir().join("config.yaml");
        fs::write(&cfg_path, cfg).map_err(|e| e.to_string())?;
        self.set_message("连接中…");

        let log = fs::File::create(data_dir().join("core.log")).map_err(|e| e.to_string())?;
        let log2 = log.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(core_dir().join("mihomo.exe"));
        cmd.arg("-d").arg(core_dir()).arg("-f").arg(&cfg_path);
        cmd.current_dir(core_dir());
        cmd.stdout(Stdio::from(log)).stderr(Stdio::from(log2));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("内核启动失败: {}", e);
                self.set_message(msg.clone());
                return Err(msg);
            }
        };

        // 等待控制器就绪（锁外轮询）
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(Some(exit)) = child.try_wait() {
                let tail = tail_log(600);
                self.set_message("内核启动失败");
                return Err(format!("内核提前退出({}): {}", exit, tail));
            }
            if let Ok((200, _)) = api("GET", "/version", None) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            let tail = tail_log(600);
            self.set_message("内核启动超时");
            return Err(format!("内核启动超时: {}", tail));
        }

        // 确认选中的节点
        let selected = nodes
            .iter()
            .find(|n| n.name == settings.selected_node)
            .map(|n| n.name.clone())
            .unwrap_or_else(|| nodes[0].name.clone());
        let body = serde_json::json!({ "name": selected }).to_string();
        let _ = api("PUT", "/proxies/PROXY", Some(&body));

        {
            let mut st = self.lock();
            st.child = Some(child);
            st.connected = true;
            st.cfg_hash = Some(cfg_hash);
            st.message = "已连接".into();
        }
        Ok(())
    }
}

impl AppState {
    fn new() -> Self {
        AppState {
            inner: Arc::new(CoreInner {
                core: Mutex::new(CoreState { child: None, connected: false, message: "未连接".into(), cfg_hash: None }),
                gate: Mutex::new(()),
            }),
        }
    }
}

fn tail_log(max: usize) -> String {
    let txt = fs::read_to_string(data_dir().join("core.log")).unwrap_or_default();
    let lines: Vec<&str> = txt.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail: Vec<&str> = lines.iter().rev().take(6).rev().cloned().collect();
    let joined = tail.join(" | ");
    if joined.chars().count() > max {
        joined.chars().take(max).collect()
    } else {
        joined
    }
}

fn state_dto(inner: &CoreInner) -> StateDto {
    let settings = load_settings();
    let nodes = load_nodes();
    StateDto {
        settings,
        nodes: nodes.iter().map(|n| n.name.clone()).collect(),
        connected: inner.connected(),
        message: inner.message(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        data_dir: data_dir().to_string_lossy().to_string(),
    }
}

// ----------------------------------------------------------------------------
// 订阅更新
// ----------------------------------------------------------------------------

/// 拉取并解析订阅节点（不落盘，便于调用方先与本地节点比对）
fn fetch_subscription_nodes(url: &str, connected: bool) -> Result<Vec<Node>, String> {
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("订阅地址为空".into());
    }
    if !url.starts_with("https://") {
        return Err("订阅地址必须以 https:// 开头（http 会明文传输节点凭据）".into());
    }
    let mut cmd = hidden_cmd(system32_tool("curl.exe"));
    cmd.args([
        "-sL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        "35",
        "--retry",
        "1",
        "-A",
        "ShadowsocksR",
    ]);
    if let Some(px) = internal_proxy_arg(connected) {
        cmd.arg("-x").arg(&px);
    }
    let out = cmd
        .arg(&url)
        .output()
        .map_err(|e| format!("调用 curl 失败: {}", e))?;
    if !out.status.success() {
        return Err("订阅下载失败，请检查网络或订阅地址".into());
    }
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    parse_subscription(&raw)
}

fn fetch_and_update(settings: &mut Settings, connected: bool) -> Result<usize, String> {
    let nodes = fetch_subscription_nodes(&settings.subscription_url, connected)?;
    let count = nodes.len();
    save_nodes(&nodes)?;
    if !nodes.iter().any(|n| n.name == settings.selected_node) {
        settings.selected_node = nodes[0].name.clone();
    }
    Ok(count)
}

/// 启动时后台自动更新一次订阅：节点与本地完全一致则什么都不做；
/// 有变化才保存并通知前端（`subscription_updated`）弹出提示；失败静默。
fn spawn_auto_subscription_update(app: AppHandle) {
    std::thread::spawn(move || {
        let settings = load_settings();
        let url = settings.subscription_url.trim().to_string();
        if url.is_empty() {
            return;
        }
        let connected = app.try_state::<AppState>().map(|s| s.inner.connected()).unwrap_or(false);
        let Ok(nodes) = fetch_subscription_nodes(&url, connected) else {
            return;
        };
        if load_nodes() == nodes {
            return;
        }
        let count = nodes.len();
        if save_nodes(&nodes).is_err() {
            return;
        }
        // 网络请求最长几十秒，期间用户可能改过设置：写回前重新读取最新设置，只修正选中的节点
        let mut latest = load_settings();
        let before = latest.selected_node.clone();
        fix_selected(&mut latest, &nodes);
        if latest.selected_node != before {
            let _ = save_settings_file(&latest);
        }
        // 启动瞬间若用户已连上，按新节点重载内核
        if let Some(st) = app.try_state::<AppState>() {
            if st.inner.connected() {
                let _ = st.inner.start(&latest, &nodes);
            }
        }
        let _ = app.emit("tray_state_changed", ());
        let _ = app.emit(
            "subscription_updated",
            serde_json::json!({ "count": count, "auto": true }),
        );
        tray::wake_monitor(&app);
    });
}

/// 读取内核自启动以来的累计上下行字节数（判断空闲用）；失败返回 None
fn core_traffic_total() -> Option<u64> {
    let (code, body) = api("GET", "/connections", None).ok()?;
    if code != 200 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    let dl = v.get("downloadTotal").and_then(|x| x.as_u64()).unwrap_or(0);
    let ul = v.get("uploadTotal").and_then(|x| x.as_u64()).unwrap_or(0);
    Some(dl.saturating_add(ul))
}

/// 区间平均速率是否达到「活跃流量」阈值；total 回退（内核重启等）时按活跃处理，避免误判空闲
fn traffic_rate_active(prev_total: u64, prev_at: Instant, total: u64, now: Instant) -> bool {
    if total < prev_total {
        return true;
    }
    let dt = now.duration_since(prev_at).as_secs_f64().max(0.001);
    ((total - prev_total) as f64 / dt) >= IDLE_ACTIVE_RATE as f64
}

/// 空闲自动关闭内核：断开后（保留内核模式）若连续 IDLE_CLOSE_AFTER 秒没有「持续大流量」经过内核
/// （5 秒采样区间平均速率始终低于 IDLE_ACTIVE_RATE，即 32 KB/s），就停止内核、撤掉 TUN，避免内核与虚拟网卡长期常驻。
/// 直播/推流/网游的流量远高于阈值，会不断重置计时；后台心跳、遥测等零碎流量不阻止退出。
fn spawn_idle_monitor(app: AppHandle) {
    std::thread::spawn(move || {
        let mut last_sample: Option<(u64, Instant)> = None;
        let mut idle_since: Option<Instant> = None;
        loop {
            std::thread::sleep(IDLE_POLL_INTERVAL);
            let Some(state) = app.try_state::<AppState>() else { continue };
            let inner = state.inner.clone();
            // 只在「已断开 + 内核仍存活」时监控
            let (disconnected_alive, connected) = {
                let mut st = inner.lock();
                let alive = match st.child.as_mut() {
                    Some(ch) => match ch.try_wait() {
                        Ok(None) => true,
                        _ => { st.child = None; st.cfg_hash = None; false }
                    },
                    None => false,
                };
                (alive && !st.connected, st.connected)
            };
            if connected || !disconnected_alive {
                last_sample = None;
                idle_since = None;
                continue;
            }
            if !load_settings().keep_on_disconnect {
                // 用户已关闭保留内核模式：断开状态下的内核没有保留价值，直接退出
                inner.stop();
                last_sample = None;
                idle_since = None;
                let _ = app.emit("tray_state_changed", ());
                tray::wake_monitor(&app);
                continue;
            }
            let Some(total) = core_traffic_total() else {
                // 控制器暂时无响应，本轮不据此判断空闲
                continue;
            };
            let now = Instant::now();
            let prev = last_sample;
            last_sample = Some((total, now));
            let active = match prev {
                Some((pt, pa)) => traffic_rate_active(pt, pa, total, now),
                None => true, // 首个采样只建立基线
            };
            if active {
                idle_since = None;
                continue;
            }
            let since = *idle_since.get_or_insert(now);
            if now.duration_since(since) >= IDLE_CLOSE_AFTER {
                let _gate = inner.gate.lock().unwrap_or_else(|e| e.into_inner());
                let can_close = {
                    let mut st = inner.lock();
                    let alive = match st.child.as_mut() {
                        Some(ch) => matches!(ch.try_wait(), Ok(None)),
                        None => false,
                    };
                    alive && !st.connected
                };
                // 关闭前再采样一次：刚采样的瞬间若出现明显突增（增量达到阈值 1 秒的量），本轮不关
                if can_close
                    && core_traffic_total()
                        .map(|t| t.saturating_sub(total) < IDLE_ACTIVE_RATE)
                        .unwrap_or(false)
                {
                    inner.stop();
                    let _ = app.emit("tray_state_changed", ());
                    tray::wake_monitor(&app);
                }
                last_sample = None;
                idle_since = None;
            }
        }
    });
}

// ----------------------------------------------------------------------------
// Tauri 命令
// ----------------------------------------------------------------------------

#[tauri::command]
fn get_state(state: State<'_, AppState>) -> StateDto {
    {
        let mut c = state.inner.lock();
        let exited = match c.child.as_mut() {
            Some(ch) => matches!(ch.try_wait(), Ok(Some(_))),
            None => false,
        };
        if exited {
            c.child = None;
            c.connected = false;
            c.cfg_hash = None;
            c.message = format!("内核已退出：{}", tail_log(240));
        }
    }
    state_dto(&state.inner)
}

#[tauri::command]
async fn connect_vpn(app: AppHandle, state: State<'_, AppState>) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let settings = load_settings();
        let nodes = load_nodes();
        if settings.subscription_url.trim().is_empty() || nodes.is_empty() {
            return Err("还没有订阅信息：请先在「规则」页填写订阅地址并点「更新」".into());
        }
        inner.start(&settings, &nodes)
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    res?;
    Ok(state_dto(&state.inner))
}

#[tauri::command]
async fn disconnect_vpn(app: AppHandle, state: State<'_, AppState>) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    // 软断开：内核切直连、TUN 保留，已建立的直连连接（如黑名单排除应用的直播）不断
    let _ = tauri::async_runtime::spawn_blocking(move || inner.disconnect()).await;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    Ok(state_dto(&state.inner))
}

#[tauri::command]
async fn select_node(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    let res = tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let mut settings = load_settings();
        let nodes = load_nodes();
        if !nodes.iter().any(|n| n.name == name) {
            return Err("节点不存在".into());
        }
        settings.selected_node = name.clone();
        save_settings_file(&settings)?;
        if inner.connected() {
            // 标点与特殊字符可能影响 URL，直接重载内核配置最稳妥
            inner.start(&settings, &nodes)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    res?;
    Ok(state_dto(&state.inner))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[tauri::command]
async fn test_delay(name: String, state: State<'_, AppState>) -> Result<u32, String> {
    let connected = state.inner.connected();
    if connected {
        return Err("已连接，请先断开连接后再测速".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _gate = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let nodes = load_nodes();
        let core = start_test_core(&nodes)?;
        let r = test_one_at(core.port, &name);
        core.stop();
        r
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn test_all_delay(
    state: State<'_, AppState>,
) -> Result<std::collections::HashMap<String, u32>, String> {
    let connected = state.inner.connected();
    if connected {
        return Err("已连接，请先断开连接后再测速".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _gate = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let nodes = load_nodes();
        let core = start_test_core(&nodes)?;
        let r = test_all_at(core.port);
        core.stop();
        r
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn update_subscription(app: AppHandle, state: State<'_, AppState>) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    let res = tauri::async_runtime::spawn_blocking(move || -> Result<usize, String> {
        let mut settings = load_settings();
        let count = fetch_and_update(&mut settings, inner.connected())?;
        save_settings_file(&settings)?;
        inner.set_message(format!("订阅已更新 · {} 个节点", count));
        if inner.connected() {
            let nodes = load_nodes();
            inner.start(&settings, &nodes)?;
            inner.set_message(format!("订阅已更新 · {} 个节点", count));
        }
        Ok(count)
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    res?;
    Ok(state_dto(&state.inner))
}

fn apply_settings(new: Settings, inner: &CoreInner) -> Result<(), String> {
    let old = load_settings();
    let mut new = clean_settings(new);
    let nodes = load_nodes();
    fix_selected(&mut new, &nodes);
    let old_cfg = generate_config(&old, &nodes);
    let new_cfg = generate_config(&new, &nodes);
    save_settings_file(&new)?;
    if inner.connected() && old_cfg != new_cfg {
        inner.start(&new, &nodes)?;
    }
    Ok(())
}

#[tauri::command]
async fn save_settings(
    settings: Settings,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    let res = tauri::async_runtime::spawn_blocking(move || apply_settings(settings, &inner))
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    res?;
    apply_theme(&app);
    Ok(state_dto(&state.inner))
}

#[tauri::command]
async fn reset_public_domains(app: AppHandle, state: State<'_, AppState>) -> Result<StateDto, String> {
    let inner = state.inner.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let mut s = load_settings();
        s.global_direct_domains = load_default_domain_file("domains_cn.txt");
        apply_settings(s, &inner)
    })
    .await
    .map_err(|e| e.to_string())?;
    let _ = app.emit("tray_state_changed", ());
    tray::wake_monitor(&app);
    res?;
    Ok(state_dto(&state.inner))
}

// ----------------------------------------------------------------------------
// 检查更新 / 自动更新（GitHub Releases → 下载 → 覆盖安装目录 → 重启）
// ----------------------------------------------------------------------------

const UPDATE_REPO: &str = "Asaya22/Vela";

#[derive(Serialize, Clone, Debug)]
struct UpdateInfo {
    current: String,
    latest: String,
    tag: String,
    name: String,
    url: String,
    size: u64,
    /// GitHub Release 资产摘要（形如 "sha256:<hex>"；老资产可能为空）
    digest: String,
}

/// 最近一次 check_update 得到的可更新版本：apply_update 只接受这份后端结果，前端无法传入任意下载地址
static PENDING_UPDATE: OnceLock<Mutex<Option<UpdateInfo>>> = OnceLock::new();

fn set_pending_update(info: Option<UpdateInfo>) {
    let cell = PENDING_UPDATE.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = cell.lock() {
        *g = info;
    }
}

fn pending_update() -> Option<UpdateInfo> {
    PENDING_UPDATE.get().and_then(|m| m.lock().ok().and_then(|g| g.clone()))
}

/// 标准 SHA-256（纯 Rust 实现，仅用于校验更新包，避免引入新依赖）
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|x| format!("{:08x}", x)).collect()
}

fn parse_ver(s: &str) -> (u32, u32, u32) {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let mut it = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .map(|x| x.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

fn check_update_inner(connected: bool) -> Result<Option<UpdateInfo>, String> {
    let api = format!("https://api.github.com/repos/{}/releases/latest", UPDATE_REPO);
    let mut cmd = hidden_cmd(system32_tool("curl.exe"));
    cmd.args([
        "-sL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        "20",
        "-H",
        "User-Agent: Vela",
        "-H",
        "Accept: application/vnd.github+json",
    ]);
    if let Some(px) = internal_proxy_arg(connected) {
        cmd.arg("-x").arg(&px);
    }
    let out = cmd
        .arg(&api)
        .output()
        .map_err(|e| format!("调用 curl 失败: {}", e))?;
    if !out.status.success() {
        return Err("无法连接 GitHub，请检查网络或先连接 VPN 后重试".into());
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&txt)
        .map_err(|_| "检查更新失败：GitHub 返回内容无法解析（可能被限流）".to_string())?;
    if v.get("assets").is_none() {
        let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("未找到发布版本");
        return Err(format!("检查更新失败：{}", msg));
    }
    let tag = v.get("tag_name").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let latest = tag.trim_start_matches(['v', 'V']).to_string();
    let current = env!("CARGO_PKG_VERSION").to_string();
    if latest.is_empty() || parse_ver(&latest) <= parse_ver(&current) {
        return Ok(None);
    }
    let assets = v.get("assets").and_then(|a| a.as_array()).cloned().unwrap_or_default();
    let asset = assets.iter().find(|a| {
        let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
        n.starts_with("Vela-v") && n.ends_with(".zip")
    });
    let Some(asset) = asset else {
        return Ok(None);
    };
    let name = asset.get("name").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let url = asset.get("browser_download_url").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let size = asset.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
    let digest = asset.get("digest").and_then(|s| s.as_str()).unwrap_or("").to_string();
    if url.is_empty() || name.is_empty() {
        return Ok(None);
    }
    Ok(Some(UpdateInfo { current, latest, tag, name, url, size, digest }))
}

#[tauri::command]
async fn check_update(state: State<'_, AppState>) -> Result<Option<UpdateInfo>, String> {
    let connected = state.inner.connected();
    let r = tauri::async_runtime::spawn_blocking(move || check_update_inner(connected))
        .await
        .map_err(|e| e.to_string())?;
    // 暂存结果供 apply_update 使用（只接受后端检查出的地址，防前端注入任意 url）
    match &r {
        Ok(Some(info)) => set_pending_update(Some(info.clone())),
        _ => set_pending_update(None),
    }
    r
}

fn update_temp_dir() -> PathBuf {
    std::env::temp_dir().join("VelaUpdate")
}

/// 下载更新包并解压到临时目录、写好在主程序退出后执行覆盖安装的 PowerShell 脚本
fn prepare_update_inner(info: &UpdateInfo, connected: bool) -> Result<(), String> {
    let url = info.url.as_str();
    if !url.starts_with("https://github.com/") {
        return Err("更新地址不合法".into());
    }
    let tmp = update_temp_dir();
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let zip_path = tmp.join("Vela-update.zip");
    let mut cmd = hidden_cmd(system32_tool("curl.exe"));
    cmd.args([
        "-sL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        "300",
        "-o",
    ])
    .arg(&zip_path);
    if let Some(px) = internal_proxy_arg(connected) {
        cmd.arg("-x").arg(&px);
    }
    let out = cmd
        .arg(url)
        .output()
        .map_err(|e| format!("调用 curl 失败: {}", e))?;
    let zip_len = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
    if !out.status.success() || zip_len < 1024 * 1024 {
        return Err("更新包下载失败，请检查网络后重试".into());
    }
    // 完整性校验 1：大小必须与 GitHub Release 资产声明一致
    if info.size > 0 && zip_len != info.size {
        return Err(format!(
            "更新包大小校验失败（期望 {} 字节，实际 {} 字节），已中止安装，请重试",
            info.size, zip_len
        ));
    }
    // 完整性校验 2：资产带 digest（sha256:...）时逐字节校验 SHA-256
    if !info.digest.is_empty() {
        let lower = info.digest.to_lowercase();
        let Some(expected) = lower.strip_prefix("sha256:") else {
            return Err("更新包摘要算法不受支持，已中止安装".into());
        };
        let bytes = fs::read(&zip_path).map_err(|e| format!("读取更新包失败: {}", e))?;
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err("更新包完整性校验失败（SHA-256 不一致），已中止安装".into());
        }
    }

    let extract = tmp.join("extract");
    fs::create_dir_all(&extract).map_err(|e| e.to_string())?;
    // Windows 10 1803+ 自带 tar.exe（libarchive），无需额外依赖即可解压 zip
    let out = hidden_cmd(system32_tool("tar.exe"))
        .args(["-xf"])
        .arg(&zip_path)
        .arg("-C")
        .arg(&extract)
        .output()
        .map_err(|e| format!("解压失败: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "解压更新包失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    // 新包顶层目录固定为 Vela/（不带版本号）；兼容任意包含 Vela.exe 的子目录
    let mut src = extract.join("Vela");
    if !src.join("Vela.exe").exists() {
        let mut found = None;
        if let Ok(rd) = fs::read_dir(&extract) {
            for e in rd.flatten() {
                let p = e.path();
                if p.join("Vela.exe").exists() {
                    found = Some(p);
                    break;
                }
            }
        }
        match found {
            Some(p) => src = p,
            None => return Err("更新包结构异常：未找到 Vela.exe".into()),
        }
    }
    let dst = root_dir();
    let exe_path = dst.join("Vela.exe");
    if !exe_path.exists() {
        return Err("未找到当前安装目录的 Vela.exe".into());
    }

    let script_path = tmp.join("apply_update.ps1");
    let script = r#"param(
  [int]$OldPid,
  [string]$SrcDir,
  [string]$DstDir,
  [string]$ExePath
)
$ErrorActionPreference = 'SilentlyContinue'
try { Wait-Process -Id $OldPid -Timeout 40 } catch {}
Start-Sleep -Milliseconds 600
$ok = $false
for ($i = 0; $i -lt 15; $i++) {
  & "$env:SystemRoot\System32\robocopy.exe" $SrcDir $DstDir /E /IS /IT /NFL /NDL /NJH /NJS /NP /R:0 /W:0 | Out-Null
  if ($LASTEXITCODE -lt 8) { $ok = $true; break }
  Start-Sleep -Milliseconds 800
}
if (-not $ok) {
  Copy-Item -Path (Join-Path $SrcDir '*') -Destination $DstDir -Recurse -Force
}
Start-Sleep -Milliseconds 400
Start-Process -FilePath $ExePath -WorkingDirectory $DstDir
"#;
    // UTF-8 带 BOM，兼容 PowerShell 5.1
    fs::write(&script_path, format!("\u{feff}{}", script)).map_err(|e| e.to_string())?;

    let ps = if PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe").exists() {
        PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe")
    } else {
        system32_tool(r"WindowsPowerShell\v1.0\powershell.exe")
    };
    let mut cmd = Command::new(&ps);
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script_path)
        .arg("-OldPid")
        .arg(std::process::id().to_string())
        .arg("-SrcDir")
        .arg(&src)
        .arg("-DstDir")
        .arg(&dst)
        .arg("-ExePath")
        .arg(&exe_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.spawn().map_err(|e| format!("启动更新脚本失败: {}", e))?;
    Ok(())
}

#[tauri::command]
async fn apply_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    // 只接受后端最近一次 check_update 暂存的结果，前端无法传入任意下载地址
    let Some(info) = pending_update() else {
        return Err("请先点击「检查更新」，再下载安装".into());
    };
    let connected = state.inner.connected();
    let info_for_job = info.clone();
    let res = tauri::async_runtime::spawn_blocking(move || prepare_update_inner(&info_for_job, connected))
        .await
        .map_err(|e| e.to_string())?;
    if let Err(e) = res {
        // 下载/校验失败时保留暂存结果，允许用户直接重试
        set_pending_update(Some(info));
        return Err(e);
    }
    set_pending_update(None);
    // 更新脚本已挂在后台：停内核、主程序退出，脚本覆盖安装目录后重新拉起 Vela.exe
    let inner = state.inner.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || inner.stop()).await;
    let a = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        a.exit(0);
    });
    Ok(())
}

#[tauri::command]
fn get_rules_preview() -> String {
    let s = load_settings();
    build_rules(&s).join("\n")
}

#[derive(Serialize)]
struct ProcDto {
    name: String,
    path: String,
}

#[tauri::command]
fn list_processes() -> Vec<ProcDto> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(
        sysinfo::ProcessRefreshKind::new().with_exe(sysinfo::UpdateKind::Always),
    );
    let mut map: std::collections::BTreeMap<String, ProcDto> = std::collections::BTreeMap::new();
    for p in sys.processes().values() {
        let Some(exe) = p.exe() else { continue };
        let path = exe.to_string_lossy().to_string();
        let low = path.to_lowercase();
        if !low.ends_with(".exe") {
            continue;
        }
        // 过滤系统进程与 WebView 运行时，列表只保留用户应用
        if low.starts_with("c:\\windows\\")
            || low.starts_with("c:\\program files (x86)\\microsoft\\edgewebview\\")
            || low.starts_with("c:\\program files\\microsoft\\edgewebview\\")
            || low.contains("\\windowsapps\\")
        {
            continue;
        }
        let Some(fname) = exe.file_name().and_then(|s| s.to_str()) else { continue };
        let key = fname.to_lowercase();
        if key == "system" || key == "registry" || key == "mihomo.exe" || key == "vela.exe" {
            continue;
        }
        map.entry(key).or_insert_with(|| ProcDto { name: fname.to_string(), path });
    }
    map.into_values().collect()
}

// ----------------------------------------------------------------------------
// 应用图标：从本机 exe 读取 HICON → 32bpp BGRA → PNG data URL（供应用卡片显示）
// ----------------------------------------------------------------------------

#[cfg(windows)]
mod app_icon {
    use base64::Engine as _;
    use std::ffi::c_void;
    use std::io::Cursor;

    #[repr(C)]
    struct ShFileInfoW {
        h_icon: isize,
        i_icon: i32,
        dw_attributes: u32,
        sz_display_name: [u16; 260],
        sz_type_name: [u16; 80],
    }

    #[repr(C)]
    struct IconInfo {
        f_icon: i32,
        x_hotspot: u32,
        y_hotspot: u32,
        hbm_mask: isize,
        hbm_color: isize,
    }

    #[repr(C)]
    struct Bitmap {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
        /// BI_BITCOUNT=1 时 GetDIBits 需要 2 色调色板（BITMAPINFO 的 bmiColors）
        bi_colors: [u32; 2],
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetFileInfoW(
            psz_path: *const u16,
            dw_file_attributes: u32,
            psfi: *mut ShFileInfoW,
            cb_file_info: u32,
            u_flags: u32,
        ) -> usize;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetIconInfo(hicon: isize, piconinfo: *mut IconInfo) -> i32;
        fn DestroyIcon(hicon: isize) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetObjectW(h: isize, c: i32, pv: *mut c_void) -> i32;
        fn GetDIBits(
            hdc: isize,
            hbm: isize,
            start: u32,
            c_lines: u32,
            bits: *mut c_void,
            bmi: *mut BitmapInfoHeader,
            usage: u32,
        ) -> i32;
        fn DeleteObject(ho: isize) -> i32;
        fn CreateCompatibleDC(hdc: isize) -> isize;
        fn DeleteDC(hdc: isize) -> i32;
    }

    const SHGFI_ICON: u32 = 0x100;
    const SHGFI_LARGEICON: u32 = 0x0;
    const DIB_RGB_COLORS: u32 = 0;
    const BI_RGB: u32 = 0;

    static ICON_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub fn extract(path: &str) -> Option<String> {
        // 串行化图标提取：前端会同时请求多个应用图标，SHGetFileInfoW 并发调用
        // （共享 shell 图标缓存）会偶发失败返回空，导致部分应用退回字母头像。
        let _guard = ICON_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = path.trim();
        if path.is_empty() || !std::path::Path::new(path).is_file() {
            return None;
        }
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut shfi: ShFileInfoW = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            SHGetFileInfoW(
                wide.as_ptr(),
                0,
                &mut shfi,
                std::mem::size_of::<ShFileInfoW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            )
        };
        if ok == 0 || shfi.h_icon == 0 {
            return None;
        }
        let hicon = shfi.h_icon;
        let png = unsafe { hicon_to_png(hicon) };
        unsafe { DestroyIcon(hicon) };
        png
    }

    unsafe fn hicon_to_png(hicon: isize) -> Option<String> {
        let mut info: IconInfo = std::mem::zeroed();
        if GetIconInfo(hicon, &mut info) == 0 {
            return None;
        }
        let result = bitmap_to_png(info.hbm_color, info.hbm_mask);
        if info.hbm_color != 0 {
            DeleteObject(info.hbm_color);
        }
        if info.hbm_mask != 0 {
            DeleteObject(info.hbm_mask);
        }
        result
    }

    unsafe fn bitmap_to_png(hbm_color: isize, hbm_mask: isize) -> Option<String> {
        if hbm_color == 0 {
            return None;
        }
        let mut bmp: Bitmap = std::mem::zeroed();
        if GetObjectW(
            hbm_color,
            std::mem::size_of::<Bitmap>() as i32,
            &mut bmp as *mut _ as *mut c_void,
        ) == 0
        {
            return None;
        }
        let w = bmp.bm_width;
        let h = bmp.bm_height;
        if w <= 0 || h <= 0 || w > 512 || h > 512 {
            return None;
        }

        // 32bpp 自顶向下 BGRA
        let mut bmi: BitmapInfoHeader = std::mem::zeroed();
        bmi.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
        bmi.bi_width = w;
        bmi.bi_height = -h;
        bmi.bi_planes = 1;
        bmi.bi_bit_count = 32;
        bmi.bi_compression = BI_RGB;

        let hdc = CreateCompatibleDC(0);
        let mut bits = vec![0u8; (w * h * 4) as usize];
        let got = GetDIBits(
            hdc,
            hbm_color,
            0,
            h as u32,
            bits.as_mut_ptr() as *mut c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if got == 0 {
            if hdc != 0 {
                DeleteDC(hdc);
            }
            return None;
        }

        // alpha 全为 0 的老式图标：用遮罩位图还原透明度（mask bit 1 = 透明）
        let has_alpha = bits.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha && hbm_mask != 0 {
            let mut mbmi: BitmapInfoHeader = std::mem::zeroed();
            mbmi.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
            mbmi.bi_width = w;
            mbmi.bi_height = -h;
            mbmi.bi_planes = 1;
            mbmi.bi_bit_count = 1;
            mbmi.bi_compression = BI_RGB;
            let stride = (((w + 31) / 32) * 4) as usize;
            let mut mask = vec![0u8; stride * h as usize];
            if GetDIBits(
                hdc,
                hbm_mask,
                0,
                h as u32,
                mask.as_mut_ptr() as *mut c_void,
                &mut mbmi,
                DIB_RGB_COLORS,
            ) != 0
            {
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let on = (mask[y * stride + x / 8] >> (7 - (x % 8))) & 1;
                        bits[(y * w as usize + x) * 4 + 3] = if on == 1 { 0 } else { 255 };
                    }
                }
            }
        }
        if hdc != 0 {
            DeleteDC(hdc);
        }

        // BGRA -> RGBA
        let mut rgba = vec![0u8; bits.len()];
        for (i, px) in bits.chunks_exact(4).enumerate() {
            rgba[i * 4] = px[2];
            rgba[i * 4 + 1] = px[1];
            rgba[i * 4 + 2] = px[0];
            rgba[i * 4 + 3] = px[3];
        }
        let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba)?;
        let mut buf: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
            .ok()?;
        Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        ))
    }
}

#[tauri::command]
async fn get_app_icon(path: String) -> Option<String> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(move || app_icon::extract(&path))
            .await
            .ok()
            .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

#[tauri::command]
fn pick_exe() -> Option<String> {
    rfd::FileDialog::new()
        .add_filter("可执行文件", &["exe"])
        .set_title("选择要允许走 VPN 的程序")
        .pick_file()
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
fn set_autostart(enabled: bool) -> Result<(), String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let tr = format!("\"{}\" --autostart", exe.to_string_lossy());
        let out = hidden_cmd(system32_tool("schtasks.exe"))
            .args(["/Create", "/TN", "Vela", "/TR", &tr, "/SC", "ONLOGON", "/RL", "HIGHEST", "/F"])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).to_string());
        }
    } else {
        let out = hidden_cmd(system32_tool("schtasks.exe"))
            .args(["/Delete", "/TN", "Vela", "/F"])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
            if !msg.contains("找不到") && !msg.to_lowercase().contains("cannot find") {
                return Err(msg);
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn open_data_dir() -> Result<(), String> {
    // explorer.exe 在 Windows 根目录（System32 的上一级），不在 System32 下；仍用绝对路径避免按 PATH 解析
    #[cfg(windows)]
    let explorer = system32_dir()
        .parent()
        .map(|w| w.join("explorer.exe"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\explorer.exe"));
    #[cfg(not(windows))]
    let explorer = PathBuf::from("explorer.exe");
    Command::new(explorer)
        .arg(data_dir())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开数据目录失败：{}", e))
}

#[derive(Clone, Serialize)]
struct RuntimeStatus {
    connected: bool,
    message: String,
}

/// 极轻量运行状态：供主窗口定时轮询，不再反复返回完整设置与 473 条域名
#[tauri::command]
fn get_runtime_status(state: State<'_, AppState>) -> RuntimeStatus {
    RuntimeStatus { connected: state.inner.connected(), message: state.inner.message() }
}

#[tauri::command]
fn get_tray_state() -> tray::TraySnapshot {
    tray::current_snapshot()
}

#[tauri::command]
fn get_tray_mode() -> String {
    tray::current_view_mode()
}

/// 托盘页面初始化完成握手：按需创建的托盘 WebView 等它就绪后再显示，避免空白闪烁
#[tauri::command]
fn tray_ready() {
    tray::mark_ready();
}

#[tauri::command]
fn take_main_action() -> Option<String> {
    PENDING_MAIN_ACTION
        .get()
        .and_then(|m| m.lock().ok().and_then(|mut g| g.take()))
}

#[tauri::command]
fn get_main_expanded() -> bool {
    MAIN_EXPANDED.load(Ordering::Relaxed)
}

/// 当前生效的外观（dark / light），供主窗口与托盘 WebView 首次加载时读取
#[tauri::command]
fn get_theme() -> String {
    resolve_theme(&load_settings().theme).to_string()
}

/// 托盘悬停卡片 / 右键菜单里的动作入口
#[tauri::command]
fn tray_action(app: AppHandle, state: State<'_, AppState>, action: String) {
    tray::hide_panel(&app);
    match action.as_str() {
        "show_main" => request_show_main(&app, None),
        "show_rules" => request_show_main(&app, Some("open_rules")),
        "settings" => request_show_main(&app, Some("open_settings")),
        "toggle_vpn" => {
            let inner = state.inner.clone();
            let a = app.clone();
            std::thread::spawn(move || {
                if inner.connected() {
                    // 与主界面电源键一致走软断开（保留内核、TUN 与直连长连接），不能硬杀内核
                    inner.disconnect();
                } else {
                    let s = load_settings();
                    let n = load_nodes();
                    if let Err(e) = inner.start(&s, &n) {
                        inner.set_message(e);
                    }
                }
                let _ = a.emit("tray_state_changed", ());
                tray::wake_monitor(&a);
            });
        }
        "toggle_mode" => {
            let inner = state.inner.clone();
            let a = app.clone();
            std::thread::spawn(move || {
                let mut s = load_settings();
                // 按实际生效模式循环切换：白名单 → 黑名单 → 全局应用 → 白名单（白名单为空时跳过白名单）
                let next = match effective_mode(&s) {
                    "allowlist" => "blocklist",
                    "blocklist" => "global",
                    _ => if s.allow_apps.is_empty() { "blocklist" } else { "allowlist" },
                };
                s.mode = next.into();
                let _ = apply_settings(s, &inner);
                let _ = a.emit("tray_state_changed", ());
                tray::wake_monitor(&a);
            });
        }
        "quit" => {
            let inner = state.inner.clone();
            let a = app.clone();
            std::thread::spawn(move || {
                inner.stop();
                tray::hide_panel(&a);
                a.exit(0);
            });
        }
        _ => {}
    }
}

#[tauri::command]
fn win_minimize(app: AppHandle) {
    tray::hide_panel(&app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
}

#[tauri::command]
fn win_hide(app: AppHandle) {
    tray::hide_panel(&app);
    hide_and_destroy_main(&app);
}

#[tauri::command]
fn set_window_compact(app: AppHandle, compact: bool) -> Result<(), String> {
    MAIN_EXPANDED.store(!compact, Ordering::Relaxed);
    let w = app
        .get_webview_window("main")
        .ok_or_else(|| "main window missing".to_string())?;
    let height = if compact { 272.0 } else { 700.0 };
    // 一次 SetWindowPos 完成改尺寸，左上角保持不动，避免二次定位造成抖动
    w.set_size(tauri::Size::Logical(tauri::LogicalSize::new(430.0, height)))
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn quit_app(app: AppHandle, state: State<'_, AppState>) {
    state.inner.stop();
    tray::hide_panel(&app);
    app.exit(0);
}

fn set_pending_main_action(action: Option<&str>) {
    let cell = PENDING_MAIN_ACTION.get_or_init(|| Mutex::new(None));
    if let Ok(mut g) = cell.lock() {
        *g = action.map(|a| a.to_string());
    }
}

/// 托盘 WebView：按需创建、透明无边框、置顶不占任务栏；悬停卡片与右键菜单共用
fn build_tray_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, "tray", WebviewUrl::App("tray.html".into()))
        .title("Vela Tray")
        .inner_size(tray::MENU_W, tray::MENU_H)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .closable(false)
        .visible(false)
        .focused(false)
        .build()
}

/// 请求显示主窗口（必要时重建）。可从任意线程调用：真正的窗口创建/显示在主线程执行。
fn request_show_main(app: &AppHandle, action: Option<&'static str>) {
    // 取消可能尚未执行的延迟销毁任务，并记录待执行动作（若需重建，由新页面初始化后取走）
    MAIN_EPOCH.fetch_add(1, Ordering::SeqCst);
    if action.is_some() {
        set_pending_main_action(action);
    }
    let app_for_thread = app.clone();
    let app_main = app.clone();
    let _ = std::thread::spawn(move || {
        let _ = app_for_thread.run_on_main_thread(move || {
            show_main_now(&app_main, action);
        });
    });
}

fn show_main_now(app: &AppHandle, action: Option<&str>) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        if let Some(act) = action {
            // 窗口与页面仍在，直接派发原有事件；同时清掉待执行队列避免重建时重复
            let _ = app.emit(act, ());
            set_pending_main_action(None);
        }
        return;
    }
    let settings = load_settings();
    let resolved = resolve_theme(&settings.theme);
    let bg = if resolved == "light" {
        tauri::window::Color(238, 242, 249, 255)
    } else {
        tauri::window::Color(11, 13, 18, 255)
    };
    let expanded = MAIN_EXPANDED.load(Ordering::Relaxed);
    let height = if expanded { 700.0 } else { 272.0 };
    let mut b = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("VELA")
        .inner_size(430.0, height)
        .min_inner_size(430.0, 272.0)
        .max_inner_size(430.0, 700.0)
        .resizable(false)
        .decorations(false)
        .visible(false)
        .shadow(true)
        .focused(true)
        .background_color(bg);
    let saved_pos = MAIN_POS.get().and_then(|m| m.lock().ok().and_then(|g| *g));
    if let Some((x, y)) = saved_pos {
        b = b.position(x, y);
    } else {
        b = b.center();
    }
    match b.build() {
        Ok(w) => {
            let _ = w.set_background_color(Some(bg));
            let _ = w.show();
            let _ = w.set_focus();
        }
        Err(_) => {
            set_pending_main_action(None);
        }
    }
}

/// 隐藏到托盘后释放主窗口 WebView 与渲染进程内存；再次显示时按需重建
fn hide_and_destroy_main(app: &AppHandle) {
    let epoch = MAIN_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(w) = app.get_webview_window("main") {
        if let Ok(p) = w.outer_position() {
            if let Ok(scale) = w.scale_factor() {
                let cell = MAIN_POS.get_or_init(|| Mutex::new(None));
                if let Ok(mut g) = cell.lock() {
                    *g = Some((p.x as f64 / scale, p.y as f64 / scale));
                }
            }
        }
        let _ = w.hide();
        let app_late = app.clone();
        let _ = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(24));
            if MAIN_EPOCH.load(Ordering::SeqCst) == epoch {
                if let Some(w) = app_late.get_webview_window("main") {
                    let _ = w.destroy();
                }
            }
        });
    }
}

// ----------------------------------------------------------------------------
// 托盘锚点：捕捉托盘图标真实矩形（隐藏区域也跟随），供 WebView 弹窗定位
// ----------------------------------------------------------------------------

fn tray_anchor(
    app: &AppHandle,
    position: tauri::PhysicalPosition<f64>,
    rect: tauri::Rect,
) -> tray::TrayRect {
    let px = position.x;
    let py = position.y;
    let scale = app
        .available_monitors()
        .ok()
        .and_then(|ms| {
            ms.into_iter().find(|m| {
                let p = m.position();
                let s = m.size();
                px >= p.x as f64
                    && px < (p.x + s.width as i32) as f64
                    && py >= p.y as f64
                    && py < (p.y + s.height as i32) as f64
            })
        })
        .map(|m| m.scale_factor())
        .or_else(|| app.primary_monitor().ok().flatten().map(|m| m.scale_factor()))
        .unwrap_or(1.0);
    let (rx, ry) = match rect.position {
        tauri::Position::Physical(p) => (p.x as f64, p.y as f64),
        tauri::Position::Logical(p) => (p.x * scale, p.y * scale),
    };
    let (rw, rh) = match rect.size {
        tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
        tauri::Size::Logical(s) => (s.width * scale, s.height * scale),
    };
    let usable = rw > 0.0 && rh > 0.0 && ry > 0.0;
    if usable {
        tray::TrayRect { cx: rx + rw / 2.0, top: ry, x: rx, y: ry, w: rw, h: rh }
    } else {
        // 图标被折叠进隐藏区时拿不到 rect，用鼠标位置兜底
        tray::TrayRect { cx: px, top: py, x: px - 12.0, y: py - 12.0, w: 24.0, h: 24.0 }
    }
}

// ----------------------------------------------------------------------------
// 单实例：同一时间只允许一个客户端进程；重复启动时唤醒已有窗口
// ----------------------------------------------------------------------------
#[cfg(windows)]
mod single_instance {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attrs: *mut c_void, owner: i32, name: *const u16) -> *mut c_void;
        fn CreateEventW(attrs: *mut c_void, manual: i32, initial: i32, name: *const u16) -> *mut c_void;
        fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
        fn SetEvent(event: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// 返回 true 表示本进程是唯一实例；false 表示已有实例在运行，应退出
    pub fn acquire() -> bool {
        let name: Vec<u16> = "Local\\Vela_SingleInstance\0".encode_utf16().collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
            if h.is_null() {
                return true; // 互斥体创建失败时不阻拦启动
            }
            std::io::Error::last_os_error().raw_os_error() != Some(183) // ERROR_ALREADY_EXISTS
        }
    }

    /// 监听「再次启动」唤醒事件：主窗口已销毁释放内存时也能重新创建并显示
    pub fn listen_show_event(app: tauri::AppHandle) {
        unsafe {
            let name: Vec<u16> = "Local\\Vela_ShowMain\0".encode_utf16().collect();
            let h = CreateEventW(std::ptr::null_mut(), 0, 0, name.as_ptr());
            if h.is_null() {
                return;
            }
            let h_val = h as usize;
            std::thread::spawn(move || loop {
                let event = h_val as *mut c_void;
                let r = WaitForSingleObject(event, 0xFFFFFFFF);
                if r == 0 {
                    super::request_show_main(&app, None);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
        }
    }

    /// 唤醒并前置已有实例的主窗口（最小化或已隐藏释放时都走命名事件，由主实例重建/显示）
    pub fn activate_existing() {
        let name: Vec<u16> = "Local\\Vela_ShowMain\0".encode_utf16().collect();
        unsafe {
            for _ in 0..30 {
                let h = OpenEventW(0x0002, 0, name.as_ptr()); // EVENT_MODIFY_STATE
                if !h.is_null() {
                    SetEvent(h);
                    CloseHandle(h);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

// ----------------------------------------------------------------------------
// 入口
// ----------------------------------------------------------------------------

fn main() {
    // 诊断用：vela.exe --dump-rules 输出当前设置生成的规则到临时文件
    if std::env::args().any(|a| a == "--dump-rules") {
        let out = build_rules(&load_settings()).join("\n");
        let _ = std::fs::write(std::env::temp_dir().join("vela_rules_dump.txt"), out);
        return;
    }
    #[cfg(windows)]
    if !single_instance::acquire() {
        single_instance::activate_existing();
        return;
    }

    tauri::Builder::default()
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            get_state,
            connect_vpn,
            disconnect_vpn,
            select_node,
            test_delay,
            test_all_delay,
            update_subscription,
            save_settings,
            reset_public_domains,
            get_rules_preview,
            list_processes,
            get_app_icon,
            check_update,
            apply_update,
            pick_exe,
            set_autostart,
            open_data_dir,
            get_tray_state,
            get_tray_mode,
            tray_ready,
            get_runtime_status,
            take_main_action,
            get_main_expanded,
            get_theme,
            tray_action,
            win_minimize,
            win_hide,
            set_window_compact,
            quit_app
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            #[cfg(windows)]
            single_instance::listen_show_event(handle.clone());

            // 清理上次热重载可能残留的临时配置（含节点凭据，不能留在安装目录）
            let _ = fs::remove_file(core_dir().join("reload.yaml"));

            // 托盘 WebView 不再常驻：悬停/右键时按需创建，隐藏一段时间后销毁以释放 WebView2 内存
            tray::spawn(handle.clone());
            tray::spawn_monitor(handle.clone());

            // 托盘图标：默认用应用原生图标（静态）；选「线条」时为运行时自绘的
            // 箭头 / 闪电，深浅跟随系统任务栏（不跟随设置里的外观），由监控线程负责切换
            let boot_tray_icon = load_settings().tray_icon;
            let icon = if boot_tray_icon == "line" {
                tray::tray_icon_image(false, tray::is_dark_taskbar())
            } else {
                app.default_window_icon().cloned()
            }
            .or_else(|| app.default_window_icon().cloned())
            .ok_or_else(|| Box::<dyn std::error::Error>::from("missing icon"))?;
            TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .on_tray_icon_event(|tray, event| {
                    let app = tray.app_handle();
                    match event {
                        TrayIconEvent::Enter { position, rect, .. } => {
                            let r = tray_anchor(app, position, rect);
                            tray::notify_enter(r);
                        }
                        TrayIconEvent::Move { position, rect, .. } => {
                            let r = tray_anchor(app, position, rect);
                            tray::notify_move(r);
                        }
                        TrayIconEvent::Leave { .. } => tray::notify_leave(),
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } => {
                            tray::hide_panel(app);
                            tray::notify_show_main();
                        }
                        TrayIconEvent::Click {
                            button: MouseButton::Right,
                            button_state: MouseButtonState::Up,
                            position,
                            rect,
                            ..
                        } => {
                            let r = tray_anchor(app, position, rect);
                            tray::notify_menu(r);
                        }
                        _ => {}
                    }
                })
                .build(app)?;

            // 首次运行时写入默认设置
            if !settings_path().exists() {
                let mut s = default_settings();
                fix_selected(&mut s, &load_nodes());
                let _ = save_settings_file(&s);
            }

            // 窗口显示策略
            let args: Vec<String> = std::env::args().collect();
            let autostart = args.iter().any(|a| a == "--autostart");
            let s = load_settings();
            // 先按已保存外观设置主窗口底色并广播主题，再显示窗口，避免深浅错配闪一下
            apply_theme(&handle);
            if let Some(w) = app.get_webview_window("main") {
                if !(autostart && s.start_minimized) {
                    let _ = w.show();
                } else {
                    // 开机自启并最小化：不保留隐藏 WebView，直接销毁释放内存
                    let _ = w.destroy();
                }
            }
            // 每次启动后台自动更新一次订阅（无变化静默，有变化通知）
            spawn_auto_subscription_update(handle.clone());
            // 断开后内核持续无大流量（<32 KB/s）超过 300 秒自动退出
            spawn_idle_monitor(handle.clone());
            let _ = handle;
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                if window.label() == "main" {
                    hide_and_destroy_main(window.app_handle());
                }
            }
            // 「跟随系统」时，Windows 应用深浅色切换后立即重算并广播
            tauri::WindowEvent::ThemeChanged(_) => {
                if window.label() == "main" && load_settings().theme == "system" {
                    apply_theme(window.app_handle());
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while building application")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                // 主窗口隐藏销毁后没有存活窗口，Tauri 默认会退出整个进程；
                // 只拦截这种“所有窗口关闭”导致的退出（code 为 None），保留主动 quit_app 的 Some(code)。
                if code.is_none() {
                    api.prevent_exit();
                }
            }
            tauri::RunEvent::Exit => {
                if let Some(st) = app.try_state::<AppState>() {
                    st.inner.stop();
                }
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parse_ver_orders_versions() {
        assert!(parse_ver("v0.2.1") > parse_ver("0.2.0"));
        assert!(parse_ver("0.10.0") > parse_ver("0.9.9"));
        assert_eq!(parse_ver("v1.2.3"), (1, 2, 3));
        assert_eq!(parse_ver("bad"), (0, 0, 0));
    }

    #[test]
    #[ignore = "需要联网访问 GitHub Releases（且最新版本不能高于本地版本），离线或 CI 默认跳过"]
    fn check_update_latest_is_current() {
        let r = check_update_inner(false).expect("check_update request failed");
        assert!(r.is_none(), "local version should not be older than latest release");
    }

    #[cfg(windows)]
    #[test]
    fn icon_extract_returns_png_data_url() {
        let mut candidates = vec![r"C:\Windows\System32\notepad.exe".to_string()];
        if let Ok(exe) = std::env::current_exe() {
            candidates.push(exe.to_string_lossy().into_owned());
        }
        for path in candidates {
            match app_icon::extract(&path) {
                Some(url) => {
                    assert!(url.starts_with("data:image/png;base64,"), "{path}");
                    assert!(url.len() > 200, "{path}");
                }
                None => eprintln!("skip (not found): {path}"),
            }
        }
    }

    #[test]
    fn scan_app_dir_finds_deep_thunder_download_sdk() {
        // 模拟迅雷安装目录：Program\Thunder.exe 与 Program\resources\bin\SDK\DownloadSDKServer.exe
        let base = std::env::temp_dir().join(format!("vela_scan_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let program = base.join("Thunder").join("Program");
        let sdk = program.join("resources").join("bin").join("SDK");
        std::fs::create_dir_all(&sdk).unwrap();
        let thunder_exe = program.join("Thunder.exe");
        std::fs::write(&thunder_exe, b"").unwrap();
        std::fs::write(sdk.join("DownloadSDKServer.exe"), b"").unwrap();
        let names = scan_app_dir(thunder_exe.to_string_lossy().as_ref());
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("Thunder.exe")), "{names:?}");
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("DownloadSDKServer.exe")), "{names:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn expand_thunder_app_covers_download_kernel() {
        let app = AppRule {
            id: "thunder".into(),
            name: "迅雷".into(),
            exe: r"C:\Program Files (x86)\Thunder Network\Thunder\Program\Thunder.exe".into(),
            processes: vec!["Thunder.exe".into()],
            direct_domains: vec![],
            proxy_domains: vec![],
        };
        let procs = expand_app_processes(&app);
        assert!(procs.iter().any(|p| p.eq_ignore_ascii_case("Thunder.exe")), "{procs:?}");
        assert!(procs.iter().any(|p| p.eq_ignore_ascii_case("DownloadSDKServer.exe")), "{procs:?}");
        assert!(procs.iter().any(|p| p.eq_ignore_ascii_case("XLServicePlatform.exe")), "{procs:?}");
    }

    #[test]
    fn blocklist_thunder_rules_direct() {
        let mut s = default_settings();
        s.mode = "blocklist".into();
        s.block_apps.push(AppRule {
            id: "thunder".into(),
            name: "迅雷".into(),
            exe: r"C:\Program Files (x86)\Thunder Network\Thunder\Program\Thunder.exe".into(),
            processes: vec!["Thunder.exe".into()],
            direct_domains: vec![],
            proxy_domains: vec![],
        });
        let rules = build_rules(&s);
        assert!(rules.iter().any(|r| r == "PROCESS-NAME,Thunder.exe,DIRECT"), "{rules:?}");
        assert!(rules.iter().any(|r| r == "PROCESS-NAME,DownloadSDKServer.exe,DIRECT"), "{rules:?}");
        // 黑名单直连规则必须排在国内直连 / MATCH 兜底之前
        let pos = rules.iter().position(|r| r == "PROCESS-NAME,DownloadSDKServer.exe,DIRECT").unwrap();
        let last = rules.iter().position(|r| r == "MATCH,PROXY").unwrap();
        assert!(pos < last);
    }

    #[test]
    fn global_mode_ignores_app_lists_and_custom_rules() {
        let mut s = default_settings();
        s.mode = "allowlist".into();
        s.allow_apps.push(AppRule {
            id: "a".into(),
            name: "白名单应用".into(),
            exe: "C:\\A\\keep.exe".into(),
            processes: vec!["keep.exe".into()],
            direct_domains: vec!["direct.example.com".into()],
            proxy_domains: vec![],
        });
        s.block_apps.push(AppRule {
            id: "b".into(),
            name: "黑名单应用".into(),
            exe: "C:\\B\\skip.exe".into(),
            processes: vec!["skip.exe".into()],
            direct_domains: vec![],
            proxy_domains: vec!["proxy.example.com".into()],
        });
        // 全局应用：两份名单及自定义域名规则全部忽略，所有应用走 VPN
        s.mode = "global".into();
        assert_eq!(effective_mode(&s), "global");
        assert!(!has_process_rules(&s));
        let rules = build_rules(&s);
        assert!(!rules.iter().any(|r| r.contains("PROCESS-NAME")), "{rules:?}");
        assert!(!rules.iter().any(|r| r.contains("direct.example.com") || r.contains("proxy.example.com")), "{rules:?}");
        assert!(rules.iter().any(|r| r == "MATCH,PROXY"), "{rules:?}");
        assert!(generate_config(&s, &[]).contains("find-process-mode: off"));
    }
}
