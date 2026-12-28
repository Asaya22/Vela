package app.vela.android;

import android.content.ClipData;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.content.pm.Signature;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.drawable.Drawable;
import android.net.Uri;
import android.os.Build;
import android.provider.Settings;
import android.util.Base64;
import android.webkit.JavascriptInterface;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * WebView 与原生层之间的桥 + 数据层（设置、订阅、节点、规则）。
 * JS 侧调用 AndroidNative.invoke(id, cmd, argsJson)，本类在后台线程处理完后
 * 通过 Host 回调 MainActivity，由主线程 evaluateJavascript 回传 window.__velaResolve。
 */
public class VelaBridge {

    public interface Host {
        void resolve(String id, String json);
        void emit(String name, String payloadJson);
        void onResolvedTheme(String theme);
        void onStateChanged();
        void requestConnect();
        void requestDisconnect();
    }

    private final Context ctx;
    private final Host host;
    private final VelaCore core;
    private final String appVersion;
    private final ExecutorService exec = Executors.newSingleThreadExecutor();
    /** 检查更新/下载 APK 可能耗时较长（或 GitHub 不可达），单独线程处理，避免阻塞 get_state 等常规调用 */
    private final ExecutorService netExec = Executors.newSingleThreadExecutor();
    /** 启动自动更新订阅等后台任务专用线程：不能占用 exec，否则会阻塞 get_state（节点列表 ~1.5s 才显示） */
    private final ExecutorService bgExec = Executors.newSingleThreadExecutor();
    private final Object lock = new Object();

    private JSONObject settings;
    private List<RuleEngine.Node> nodes = new ArrayList<>();

    private File settingsFile;
    private File nodesFile;

    private static String readVersionName(Context c) {
        try {
            String v = c.getPackageManager().getPackageInfo(c.getPackageName(), 0).versionName;
            return v == null || v.isEmpty() ? "0.0.0" : v;
        } catch (Throwable t) {
            return "0.0.0";
        }
    }

    public VelaBridge(Context ctx, Host host) {
        this.ctx = ctx.getApplicationContext();
        this.host = host;
        this.appVersion = readVersionName(this.ctx);
        this.core = VelaCore.get(this.ctx);
        load();
        bgExec.execute(new Runnable() {
            @Override
            public void run() {
                cleanupStaleUpdateCache();
            }
        });
        core.addListener(new VelaCore.Listener() {
            @Override
            public void onTrayState(JSONObject snapshot) {
                host.emit("tray_state", snapshot.toString());
            }

            @Override
            public void onTrayStateChanged() {
                host.emit("tray_state_changed", new JSONObject().toString());
                host.onStateChanged();
                VelaTileService.requestRefresh(VelaBridge.this.ctx);
            }
        });
        autoUpdateSubscription();
    }

    /**
     * 清理缓存目录里下载过的更新包：版本不高于当前已安装版本（已装上或已过期）或无法解析的残缺包直接删除；
     * 比当前版本新的（下载了更新但用户取消安装）保留，方便下次直接安装。
     * 只动 cache/update，订阅与设置所在的 filesDir 完全不碰。
     */
    private void cleanupStaleUpdateCache() {
        try {
            File dir = new File(ctx.getCacheDir(), "update");
            if (!dir.isDirectory()) return;
            File apk = new File(dir, UpdateProvider.APK_NAME);
            if (apk.exists()) {
                String cachedVer = null;
                try {
                    PackageInfo ai = ctx.getPackageManager().getPackageArchiveInfo(apk.getAbsolutePath(), 0);
                    if (ai != null) cachedVer = ai.versionName;
                } catch (Throwable ignored) {
                }
                int[] cur = parseVer(appVersion);
                int[] cv = parseVer(cachedVer);
                if (cv == null || cur == null || cmpVer(cv, cur) <= 0) {
                    //noinspection ResultOfMethodCallIgnored
                    apk.delete();
                }
            }
            File[] leftovers = dir.listFiles();
            if (leftovers != null) {
                for (File f : leftovers) {
                    if (f.getName().endsWith(".part")) {
                        //noinspection ResultOfMethodCallIgnored
                        f.delete();
                    }
                }
            }
        } catch (Throwable ignored) {
        }
    }

    /** 参与内核配置（热重载/冷启动判断）的设置字段 */
    private static final String[] CORE_SETTING_KEYS = {
            "mode", "allow_apps", "block_apps", "cn_direct", "global_direct_domains", "selected_node"
    };

    private static boolean sameValue(JSONObject a, JSONObject b, String key) {
        String x = String.valueOf(a == null ? null : a.opt(key));
        String y = String.valueOf(b == null ? null : b.opt(key));
        return x.equals(y);
    }

    private static boolean sameNodes(List<RuleEngine.Node> a, List<RuleEngine.Node> b) {
        if (a.size() != b.size()) return false;
        for (int i = 0; i < a.size(); i++) {
            RuleEngine.Node x = a.get(i), y = b.get(i);
            if (!eq(x.name, y.name) || !eq(x.server, y.server) || x.port != y.port
                    || !eq(x.cipher, y.cipher) || !eq(x.password, y.password)
                    || !eq(x.protocol, y.protocol) || !eq(x.protocolParam, y.protocolParam)
                    || !eq(x.obfs, y.obfs) || !eq(x.obfsParam, y.obfsParam)) return false;
        }
        return true;
    }

    private static boolean eq(String a, String b) {
        return a == null ? b == null : a.equals(b);
    }

    /**
     * 启动时后台自动更新订阅（对齐 PC spawn_auto_subscription_update）：
     * 开启「自动更新订阅」时拉取订阅与本地节点比对，有变化才保存并通知前端 toast；
     * 无变化/失败静默；连接中或保留内核直连时不打断。
     */
    private void autoUpdateSubscription() {
        final String url;
        synchronized (lock) {
            if (!settings.optBoolean("auto_update_subscription", true)) return;
            url = settings.optString("subscription_url", "").trim();
        }
        if (url.isEmpty()) return;
        // 非 https 订阅直接静默跳过（与 httpGet 内的统一校验一致，避免启动时每次都发一次注定失败的请求）
        if (!isHttpsUrl(url)) return;
        bgExec.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    // 等 WebView 页面与事件监听注册完成，避免「订阅已更新」提示丢失
                    // （在独立 bgExec 上等待，不占用 exec，首页 get_state 可立即返回节点列表）
                    Thread.sleep(1500);
                    if (core.isRunning() || core.isKeepAlive()) return;
                    String raw = httpGet(url);
                    List<RuleEngine.Node> parsed = RuleEngine.parseSubscription(raw);
                    synchronized (lock) {
                        if (sameNodes(nodes, parsed)) return;
                        nodes = parsed;
                        saveNodes();
                        fixSelected();
                        saveSettings();
                    }
                    JSONObject payload = new JSONObject();
                    payload.put("count", parsed.size());
                    payload.put("auto", true);
                    host.emit("subscription_updated", payload.toString());
                    host.emit("tray_state_changed", new JSONObject().toString());
                    host.onStateChanged();
                } catch (Throwable ignored) {
                    // 自动更新失败静默（与桌面端一致）
                }
            }
        });
    }

    // ------------------------------------------------------------------ 存储

    private static JSONObject parseSettingsFile(File f) {
        if (f == null || !f.exists()) return null;
        try {
            return new JSONObject(FileStore.readText(f));
        } catch (Exception ignored) {
            return null;
        }
    }

    private static List<RuleEngine.Node> parseNodesFile(File f) {
        if (f == null || !f.exists()) return null;
        try {
            return RuleEngine.nodesFromJson(new JSONArray(FileStore.readText(f)));
        } catch (Exception ignored) {
            return null;
        }
    }

    private void load() {
        File dir = ctx.getFilesDir();
        settingsFile = new File(dir, "settings.json");
        nodesFile = new File(dir, "nodes.json");
        // 解析失败时优先回退到上一次有效内容（.bak），不要立刻回落默认设置再被下次保存覆盖
        JSONObject loaded = parseSettingsFile(settingsFile);
        if (loaded == null) loaded = parseSettingsFile(FileStore.bakOf(settingsFile));
        settings = cleanSettings(loaded == null ? new JSONObject() : loaded);
        // 两份名单均为空时统一进入全局应用模式（与桌面端 load_settings 迁移一致）
        if (!"global".equals(settings.optString("mode", "global"))
                && RuleEngine.normApps(settings.optJSONArray("allow_apps")).length() == 0
                && RuleEngine.normApps(settings.optJSONArray("block_apps")).length() == 0) {
            try {
                settings.put("mode", "global");
                saveSettings();
            } catch (Exception ignored) {
            }
        }
        List<RuleEngine.Node> loadedNodes = parseNodesFile(nodesFile);
        if (loadedNodes == null) loadedNodes = parseNodesFile(FileStore.bakOf(nodesFile));
        nodes = loadedNodes == null ? new ArrayList<RuleEngine.Node>() : loadedNodes;
        fixSelected();
    }

    private JSONObject defaultSettings() {
        JSONObject s = new JSONObject();
        try {
            s.put("subscription_url", "");
            s.put("selected_node", "");
            s.put("mode", "global");
            s.put("allow_apps", new JSONArray());
            s.put("block_apps", new JSONArray());
            s.put("cn_direct", true);
            s.put("global_direct_domains", new JSONArray(readAssetLines("rules/domains_cn.txt")));
            s.put("auto_start", false);
            s.put("start_minimized", false);
            s.put("keep_on_disconnect", true);
            s.put("auto_update_subscription", true);
            s.put("theme", "dark");
            s.put("tray_icon", "native");
        } catch (Exception ignored) {
        }
        return s;
    }

    private JSONObject cleanSettings(JSONObject in) {
        JSONObject d = defaultSettings();
        JSONObject s = new JSONObject();
        try {
            s.put("subscription_url", in.optString("subscription_url", "").trim());
            s.put("selected_node", in.optString("selected_node", ""));
            JSONArray allow = RuleEngine.normApps(in.optJSONArray("allow_apps"));
            JSONArray block = RuleEngine.normApps(in.optJSONArray("block_apps"));
            String mode = in.optString("mode", "global");
            if (!"allowlist".equals(mode) && !"blocklist".equals(mode) && !"global".equals(mode)) mode = "global";
            // mode 只保留用户选择的模式；白名单为空时实际按黑名单模式运行（RuleEngine.effectiveMode）
            s.put("mode", mode);
            s.put("allow_apps", allow);
            s.put("block_apps", block);
            s.put("cn_direct", in.optBoolean("cn_direct", true));
            JSONArray domains = in.optJSONArray("global_direct_domains");
            s.put("global_direct_domains", domains != null
                    ? RuleEngine.normDomains(domains)
                    : d.optJSONArray("global_direct_domains"));
            // 手机端不做开机自启与最小化到托盘
            s.put("auto_start", false);
            s.put("start_minimized", false);
            s.put("keep_on_disconnect", in.optBoolean("keep_on_disconnect", true));
            s.put("auto_update_subscription", in.optBoolean("auto_update_subscription", true));
            String theme = in.optString("theme", "dark");
            if (!"light".equals(theme) && !"system".equals(theme)) theme = "dark";
            s.put("theme", theme);
            s.put("tray_icon", "line".equals(in.optString("tray_icon", "native")) ? "line" : "native");
        } catch (Exception ignored) {
        }
        return s;
    }

    private void fixSelected() {
        try {
            String sel = settings.optString("selected_node", "");
            boolean found = false;
            for (RuleEngine.Node n : nodes) {
                if (n.name.equals(sel)) {
                    found = true;
                    break;
                }
            }
            if (nodes.isEmpty()) {
                if (!sel.isEmpty()) settings.put("selected_node", "");
            } else if (!found) {
                settings.put("selected_node", nodes.get(0).name);
            }
        } catch (Exception ignored) {
        }
    }

    private void saveSettings() {
        try {
            FileStore.writeText(settingsFile, settings.toString(2));
        } catch (Exception ignored) {
        }
        // 通知内核侧设置缓存失效（P2：ticker / applyKeepSettingIfNeeded 不再每次读盘解析）
        core.invalidateSettingsCache();
    }

    private void saveNodes() {
        try {
            FileStore.writeText(nodesFile, RuleEngine.nodesToJson(nodes).toString(2));
        } catch (Exception ignored) {
        }
    }

    private List<String> readAssetLines(String path) {
        List<String> lines = new ArrayList<>();
        try (InputStream in = ctx.getAssets().open(path)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buf = new byte[8192];
            int n;
            while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
            for (String line : new String(out.toByteArray(), StandardCharsets.UTF_8).split("\\r?\\n")) {
                String t = line.trim();
                if (!t.isEmpty() && !t.startsWith("#")) lines.add(t);
            }
        } catch (Exception ignored) {
        }
        return lines;
    }

    // ------------------------------------------------------------------ 网络

    /**
     * 连接状态下让 App 自身发起的 HTTP 请求走本地 mihomo mixed 入口（对齐 PC v0.2.4 的内部请求通道）。
     * 原因：VelaCore 用 addDisallowedApplication 把 Vela 自己排除在 VPN 外，App 内请求始终直连；
     * 连接时经本地 mixed 入口即可按当前节点/规则出站访问 GitHub 与订阅地址，断开时保持直连。
     * 端口用内核实际监听的动态端口（RuleEngine.mixedPort()，7890 被占时顺延），不要写死。
     */
    private HttpURLConnection openNet(String urlStr) throws Exception {
        URL u = new URL(urlStr);
        if (core != null && core.isRunning()) {
            java.net.Proxy p = new java.net.Proxy(java.net.Proxy.Type.HTTP,
                    new java.net.InetSocketAddress("127.0.0.1", RuleEngine.mixedPort()));
            return (HttpURLConnection) u.openConnection(p);
        }
        return (HttpURLConnection) u.openConnection();
    }

    /** 订阅安全（S7）：只允许 https，http 会明文传输节点凭据 */
    private static boolean isHttpsUrl(String url) {
        if (url == null) return false;
        try {
            java.net.URI u = new java.net.URI(url.trim());
            return "https".equalsIgnoreCase(u.getScheme()) && u.getHost() != null && !u.getHost().isEmpty();
        } catch (Exception e) {
            return false;
        }
    }

    private static final String SUBSCRIPTION_HTTPS_ERR = "订阅地址必须以 https:// 开头（http 会明文传输节点凭据）";

    private String httpGet(String urlStr) throws Exception {
        if (!isHttpsUrl(urlStr)) throw new IllegalArgumentException(SUBSCRIPTION_HTTPS_ERR);
        String current = urlStr;
        for (int hop = 0; hop < 6; hop++) {
            HttpURLConnection conn = openNet(current);
            conn.setInstanceFollowRedirects(false);
            conn.setConnectTimeout(15000);
            conn.setReadTimeout(25000);
            conn.setRequestProperty("User-Agent", "Vela/" + appVersion + " (Android)");
            conn.setRequestProperty("Accept", "*/*");
            conn.setRequestProperty("Accept-Encoding", "identity");
            int code = conn.getResponseCode();
            if (code == 301 || code == 302 || code == 303 || code == 307 || code == 308) {
                String loc = conn.getHeaderField("Location");
                conn.disconnect();
                if (loc == null || loc.isEmpty()) throw new IllegalStateException("订阅地址重定向缺少目标");
                String next = new URL(new URL(current), loc).toString();
                // 重定向每一跳也必须是 https（等价 PC curl 的 --proto "=https" --proto-redir "=https"）
                if (!isHttpsUrl(next)) throw new IllegalStateException(SUBSCRIPTION_HTTPS_ERR);
                current = next;
                continue;
            }
            InputStream stream = code >= 400 ? conn.getErrorStream() : conn.getInputStream();
            if (stream == null) {
                conn.disconnect();
                throw new IllegalStateException("订阅请求失败（HTTP " + code + "）");
            }
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            try (InputStream in = stream) {
                byte[] buf = new byte[8192];
                int n;
                while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
            }
            conn.disconnect();
            String body = new String(out.toByteArray(), StandardCharsets.UTF_8);
            if (code >= 400) throw new IllegalStateException("订阅请求失败（HTTP " + code + "）");
            return body;
        }
        throw new IllegalStateException("订阅地址重定向次数过多");
    }

    // ------------------------------------------------------------------ 主题

    private static String systemThemeOf(Configuration config) {
        int mode = config.uiMode & Configuration.UI_MODE_NIGHT_MASK;
        return mode == Configuration.UI_MODE_NIGHT_NO ? "light" : "dark";
    }

    public String resolveTheme(String pref) {
        if ("light".equals(pref)) return "light";
        if ("system".equals(pref)) return systemThemeOf(ctx.getResources().getConfiguration());
        return "dark";
    }

    public String currentResolvedTheme() {
        synchronized (lock) {
            return resolveTheme(settings.optString("theme", "dark"));
        }
    }

    /** 系统深浅色变化（Activity.onConfigurationChanged 传入新配置；仅「跟随系统」会生效） */
    public void onSystemUiModeChanged(Configuration newConfig) {
        final String resolved;
        synchronized (lock) {
            String pref = settings.optString("theme", "dark");
            if ("system".equals(pref)) {
                resolved = systemThemeOf(newConfig != null ? newConfig : ctx.getResources().getConfiguration());
            } else {
                resolved = resolveTheme(pref);
            }
        }
        exec.execute(new Runnable() {
            @Override
            public void run() {
                host.onResolvedTheme(resolved);
                host.emit("theme_changed", JSONObject.quote(resolved));
            }
        });
    }

    // ------------------------------------------------------------------ JS 入口

    @JavascriptInterface
    public void invoke(final String id, final String cmd, final String argsJson) {
        ExecutorService target = ("check_update".equals(cmd) || "apply_update".equals(cmd)) ? netExec : exec;
        target.execute(new Runnable() {
            @Override
            public void run() {
                String out;
                try {
                    JSONObject args = new JSONObject(argsJson == null || argsJson.isEmpty() ? "{}" : argsJson);
                    Object res = handle(cmd, args);
                    if (res == null) out = "null";
                    else if (res instanceof String) out = JSONObject.quote((String) res);
                    else out = res.toString();
                } catch (Throwable t) {
                    String msg = t.getMessage();
                    if (msg == null || msg.isEmpty()) msg = t.getClass().getSimpleName();
                    try {
                        JSONObject err = new JSONObject();
                        err.put("__error", msg);
                        out = err.toString();
                    } catch (Exception e) {
                        out = "{\"__error\":\"internal error\"}";
                    }
                }
                host.resolve(id, out);
            }
        });
    }

    private Object handle(String cmd, JSONObject args) throws Exception {
        switch (cmd) {
            case "get_theme":
                return currentResolvedTheme();

            case "get_system_theme":
                // 系统当前深浅色（与外观设置无关）：Android WebView 的 prefers-color-scheme 不反映系统深浅色
                return resolveTheme("system");

            case "get_state":
                return stateDto();

            case "get_runtime_status": {
                // 轻量状态轮询（对齐 PC v0.3.2）：只回连接态与提示，不携带 settings / nodes
                JSONObject o = new JSONObject();
                synchronized (lock) {
                    o.put("connected", core.isRunning());
                    o.put("message", core.getMessage());
                }
                return o;
            }

            case "save_settings": {
                JSONObject incoming = args.optJSONObject("settings");
                if (incoming == null) incoming = args;
                JSONObject st;
                boolean coreChanged = false;
                boolean running;
                synchronized (lock) {
                    JSONObject before = settings;
                    JSONObject next = cleanSettings(incoming);
                    for (String key : CORE_SETTING_KEYS) {
                        if (!sameValue(before, next, key)) {
                            coreChanged = true;
                            break;
                        }
                    }
                    settings = next;
                    fixSelected();
                    saveSettings();
                    String resolved = resolveTheme(settings.optString("theme", "dark"));
                    host.onResolvedTheme(resolved);
                    host.emit("theme_changed", JSONObject.quote(resolved));
                    st = stateDto();
                    running = core.isRunning();
                }
                if (coreChanged && running) {
                    // 规则/名单/模式/节点设置变更：已连接时不打断连接，原地按新配置重建 TUN 与内核（对齐 PC 热刷新）；
                    // 外观、保留内核、自动更新等不涉及内核配置的项不触发
                    core.applySettingsLive();
                }
                core.applyKeepSettingIfNeeded();
                host.emit("tray_state_changed", new JSONObject().toString());
                host.onStateChanged();
                return st;
            }

            case "select_node": {
                String name = args.optString("name", "");
                JSONObject st;
                synchronized (lock) {
                    boolean exists = false;
                    for (RuleEngine.Node n : nodes) {
                        if (n.name.equals(name)) {
                            exists = true;
                            break;
                        }
                    }
                    if (!exists) throw new IllegalArgumentException("节点不存在：" + name);
                    settings.put("selected_node", name);
                    saveSettings();
                    st = stateDto();
                }
                if (core.isRunning()) {
                    core.applySettingsLive();
                }
                host.emit("tray_state_changed", new JSONObject().toString());
                host.onStateChanged();
                return st;
            }

            case "list_processes":
                return installedApps();

            case "get_app_icon":
                // 应用页卡片头像：传入包名，返回 PNG data URL（取不到返回 null，前端保留首字母）
                return appIcon(args.optString("path", ""));

            case "reset_public_domains": {
                JSONObject st;
                synchronized (lock) {
                    settings.put("global_direct_domains", new JSONArray(readAssetLines("rules/domains_cn.txt")));
                    saveSettings();
                    st = stateDto();
                }
                if (core.isRunning()) {
                    core.applySettingsLive();
                }
                host.emit("tray_state_changed", new JSONObject().toString());
                return st;
            }

            case "update_subscription": {
                if (core.isRunning()) {
                    throw new IllegalStateException("已连接，请先断开连接后再更新订阅");
                }
                String url;
                synchronized (lock) {
                    url = settings.optString("subscription_url", "").trim();
                }
                if (url.isEmpty()) throw new IllegalArgumentException("请先填写订阅地址");
                if (!isHttpsUrl(url)) throw new IllegalArgumentException(SUBSCRIPTION_HTTPS_ERR);
                String raw = httpGet(url);
                List<RuleEngine.Node> parsed = RuleEngine.parseSubscription(raw);
                JSONObject st;
                synchronized (lock) {
                    nodes = parsed;
                    saveNodes();
                    fixSelected();
                    saveSettings();
                    st = stateDto();
                }
                host.emit("tray_state_changed", new JSONObject().toString());
                host.onStateChanged();
                return st;
            }

            case "get_rules_preview": {
                synchronized (lock) {
                    StringBuilder sb = new StringBuilder();
                    List<String> rules = RuleEngine.buildRules(settings);
                    for (int i = 0; i < rules.size(); i++) {
                        if (i > 0) sb.append('\n');
                        sb.append(rules.get(i));
                    }
                    return sb.toString();
                }
            }

            case "get_tray_state":
                return core.snapshot();

            case "get_tray_mode":
                return "hover";

            case "connect_vpn": {
                boolean needStart = core.connectVpn();
                if (needStart) host.requestConnect();
                return stateDto();
            }

            case "disconnect_vpn":
                host.requestDisconnect();
                return stateDto();

            case "test_delay":
                return core.testDelay(args.optString("name", ""));

            case "test_all_delay":
                return core.testAllDelay();

            case "check_update":
                return checkUpdate();

            case "apply_update":
                return applyUpdate(args.optString("url", ""));

            // 桌面专属命令：手机端静默忽略
            case "get_main_expanded":
                return false;
            case "take_main_action":
            case "tray_ready":
            case "set_window_compact":
            case "win_minimize":
            case "win_hide":
            case "open_data_dir":
            case "quit_app":
            case "pick_exe":
            case "set_autostart":
            case "tray_action":
                return null;

            default:
                throw new IllegalArgumentException("未知命令: " + cmd);
        }
    }

    // ------------------------------------------------------------------ App 内更新（对齐桌面端 check_update / apply_update）
    // 桌面端查 /releases/latest 匹配 Vela-v*.zip；Android 发布使用 android-vX.Y.Z 标签（pre-release，
    // 不占用 latest），因此这里列出 releases 过滤 android-v* 标签，取版本最高且大于当前版本的一个。

    private static final String UPDATE_REPO = "Asaya22/Vela";
    private static final String UPDATE_TAG_PREFIX = "android-v";
    private static final long UPDATE_MIN_APK_BYTES = 5L * 1024 * 1024;

    /** 最近一次 check_update 的结果（apply_update 用它校验 digest/大小，并在已下载时复用） */
    private volatile JSONObject pendingUpdate;

    private static int[] parseVer(String v) {
        if (v == null) return null;
        String s = v.trim();
        if (!s.matches("\\d+(\\.\\d+){1,3}")) return null;
        String[] parts = s.split("\\.");
        int[] out = new int[4];
        for (int i = 0; i < parts.length; i++) {
            try {
                out[i] = Integer.parseInt(parts[i]);
            } catch (Exception e) {
                return null;
            }
        }
        return out;
    }

    private static int cmpVer(int[] a, int[] b) {
        for (int i = 0; i < 4; i++) {
            int x = i < a.length ? a[i] : 0;
            int y = i < b.length ? b[i] : 0;
            if (x != y) return x < y ? -1 : 1;
        }
        return 0;
    }

    /** 访问 GitHub API（手动跟随 3xx，支持用户连接 VPN 或直连） */
    private String githubGet(String urlStr) throws Exception {
        String current = urlStr;
        for (int hop = 0; hop < 6; hop++) {
            HttpURLConnection conn = openNet(current);
            conn.setInstanceFollowRedirects(false);
            conn.setConnectTimeout(15000);
            conn.setReadTimeout(25000);
            conn.setRequestProperty("User-Agent", "Vela/" + appVersion + " (Android)");
            conn.setRequestProperty("Accept", "application/vnd.github+json");
            conn.setRequestProperty("Accept-Encoding", "identity");
            int code = conn.getResponseCode();
            if (code == 301 || code == 302 || code == 303 || code == 307 || code == 308) {
                String loc = conn.getHeaderField("Location");
                conn.disconnect();
                if (loc == null || loc.isEmpty()) {
                    throw new IllegalStateException("无法连接 GitHub，请检查网络或先连接 VPN 后重试");
                }
                current = new URL(new URL(current), loc).toString();
                continue;
            }
            InputStream stream = code >= 400 ? conn.getErrorStream() : conn.getInputStream();
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            if (stream != null) {
                try (InputStream in = stream) {
                    byte[] buf = new byte[8192];
                    int n;
                    while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
                }
            }
            conn.disconnect();
            if (code == 403 || code == 429) {
                throw new IllegalStateException("检查更新失败：GitHub 接口访问受限（可能被限流），请稍后重试");
            }
            if (code >= 400) throw new IllegalStateException("检查更新失败：GitHub 返回 HTTP " + code);
            return new String(out.toByteArray(), StandardCharsets.UTF_8);
        }
        throw new IllegalStateException("无法连接 GitHub，请检查网络或先连接 VPN 后重试");
    }

    private JSONObject checkUpdate() throws Exception {
        String txt;
        try {
            txt = githubGet("https://api.github.com/repos/" + UPDATE_REPO + "/releases?per_page=50");
        } catch (IllegalStateException e) {
            throw e;
        } catch (Throwable t) {
            throw new IllegalStateException("无法连接 GitHub，请检查网络或先连接 VPN 后重试");
        }
        JSONArray releases;
        try {
            releases = new JSONArray(txt);
        } catch (Exception e) {
            throw new IllegalStateException("检查更新失败：GitHub 返回内容无法解析（可能被限流）");
        }
        int[] cur = parseVer(appVersion);
        if (cur == null) cur = new int[]{0, 0, 0, 0};
        JSONObject best = null;
        int[] bestVer = null;
        for (int i = 0; i < releases.length(); i++) {
            JSONObject r = releases.optJSONObject(i);
            if (r == null || r.optBoolean("draft", false)) continue;
            String tag = r.optString("tag_name", "");
            if (!tag.startsWith(UPDATE_TAG_PREFIX)) continue;
            String ver = tag.substring(UPDATE_TAG_PREFIX.length());
            int[] pv = parseVer(ver);
            if (pv == null || cmpVer(pv, cur) <= 0) continue;
            if (bestVer != null && cmpVer(pv, bestVer) <= 0) continue;
            JSONArray assets = r.optJSONArray("assets");
            if (assets == null) continue;
            JSONObject asset = null;
            for (int j = 0; j < assets.length(); j++) {
                JSONObject a = assets.optJSONObject(j);
                if (a == null) continue;
                String name = a.optString("name", "");
                if (name.startsWith("Vela-Android-") && name.endsWith(".apk")) {
                    asset = a;
                    break;
                }
            }
            if (asset == null) continue;
            String url = asset.optString("browser_download_url", "");
            if (url.isEmpty()) continue;
            JSONObject info = new JSONObject();
            info.put("current", appVersion);
            info.put("latest", ver);
            info.put("tag", tag);
            info.put("name", asset.optString("name", ""));
            info.put("url", url);
            info.put("size", asset.optLong("size", 0));
            info.put("digest", asset.optString("digest", ""));
            best = info;
            bestVer = pv;
        }
        pendingUpdate = best;
        return best;
    }

    private Object applyUpdate(String urlArg) throws Exception {
        // 对齐 PC v0.3.0（S3）：只接受后端最近一次 check_update 暂存的结果，下载地址一律取自 pendingUpdate。
        // 前端不再传 url（PC 与 Android 统一为无参 invoke('apply_update')）；旧调用若仍带 url，只允许与暂存值完全一致。
        JSONObject info = pendingUpdate;
        if (info == null) throw new IllegalStateException("请先点击「检查更新」，再下载安装");
        String url = info.optString("url", "");
        if (url.isEmpty() || !url.startsWith("https://github.com/")) {
            throw new IllegalStateException("更新地址不合法");
        }
        if (urlArg != null && !urlArg.isEmpty() && !urlArg.equals(url)) {
            throw new IllegalArgumentException("更新地址不合法");
        }
        // 首次安装需要用户允许「安装未知应用」：先去系统设置授权，返回后再点一次按钮继续
        if (!ctx.getPackageManager().canRequestPackageInstalls()) {
            Intent set = new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:" + ctx.getPackageName()));
            set.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            ctx.startActivity(set);
            throw new IllegalStateException("请先允许「Vela」安装未知应用，返回后再点一次「下载并安装更新」");
        }
        File dir = new File(ctx.getCacheDir(), "update");
        if (!dir.exists() && !dir.mkdirs()) throw new IllegalStateException("无法创建更新缓存目录");
        File apk = new File(dir, UpdateProvider.APK_NAME);
        boolean ready = false;
        // 已下载过同一个更新包（例如刚授权完返回）就直接复用，不重复下载
        if (apk.exists() && verifyApk(apk, info) == null) {
            ready = true;
        }
        if (!ready) {
            downloadUpdate(url, apk, info);
            String err = verifyApk(apk, info);
            if (err != null) {
                apk.delete();
                throw new IllegalStateException(err);
            }
        }
        Uri uri = Uri.parse("content://" + ctx.getPackageName() + ".updatefile/" + UpdateProvider.APK_NAME);
        Intent i = new Intent(Intent.ACTION_VIEW);
        i.setDataAndType(uri, "application/vnd.android.package-archive");
        i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            i.setClipData(ClipData.newRawUri(UpdateProvider.APK_NAME, uri));
        } catch (Throwable ignored) {
        }
        ctx.startActivity(i);
        return null;
    }

    private void downloadUpdate(String urlStr, File dst, JSONObject info) throws Exception {
        File part = new File(dst.getParentFile(), UpdateProvider.APK_NAME + ".part");
        if (part.exists()) part.delete();
        if (dst.exists()) dst.delete();
        long expectSize = info != null ? info.optLong("size", 0) : 0;
        String current = urlStr;
        for (int hop = 0; hop < 8; hop++) {
            HttpURLConnection conn;
            try {
                conn = openNet(current);
            } catch (Exception e) {
                throw new IllegalStateException("更新包下载失败，请检查网络后重试");
            }
            conn.setInstanceFollowRedirects(false);
            conn.setConnectTimeout(15000);
            conn.setReadTimeout(30000);
            conn.setRequestProperty("User-Agent", "Vela/" + appVersion + " (Android)");
            conn.setRequestProperty("Accept", "*/*");
            conn.setRequestProperty("Accept-Encoding", "identity");
            int code;
            try {
                code = conn.getResponseCode();
            } catch (Exception e) {
                conn.disconnect();
                throw new IllegalStateException("更新包下载失败，请检查网络后重试");
            }
            if (code == 301 || code == 302 || code == 303 || code == 307 || code == 308) {
                String loc = conn.getHeaderField("Location");
                conn.disconnect();
                if (loc == null || loc.isEmpty()) throw new IllegalStateException("更新包下载失败，请检查网络后重试");
                current = new URL(new URL(current), loc).toString();
                continue;
            }
            if (code != 200) {
                conn.disconnect();
                throw new IllegalStateException("更新包下载失败（HTTP " + code + "），请检查网络后重试");
            }
            long total = 0;
            try (InputStream in = conn.getInputStream(); FileOutputStream out = new FileOutputStream(part)) {
                byte[] buf = new byte[16384];
                int n;
                while ((n = in.read(buf)) > 0) {
                    out.write(buf, 0, n);
                    total += n;
                }
            } catch (Exception e) {
                conn.disconnect();
                part.delete();
                throw new IllegalStateException("更新包下载失败，请检查网络后重试");
            }
            conn.disconnect();
            if (total < UPDATE_MIN_APK_BYTES) {
                part.delete();
                throw new IllegalStateException("更新包下载失败，请检查网络后重试");
            }
            if (expectSize > 0 && total != expectSize) {
                part.delete();
                throw new IllegalStateException("更新包大小不一致，请重试");
            }
            if (!part.renameTo(dst)) {
                part.delete();
                throw new IllegalStateException("更新包保存失败，请重试");
            }
            return;
        }
        part.delete();
        throw new IllegalStateException("更新包下载失败，请检查网络后重试");
    }

    /** 校验更新包：SHA-256（若 Release 提供 digest）、包名、版本号、签名与当前应用一致；通过返回 null */
    private String verifyApk(File apk, JSONObject info) {
        try {
            if (info != null) {
                String digest = info.optString("digest", "");
                if (digest.startsWith("sha256:")) {
                    String want = digest.substring(7).trim().toLowerCase();
                    String got = sha256Hex(apk);
                    if (!want.equals(got)) return "更新包校验失败（SHA-256 不一致）";
                }
            }
            PackageManager pm = ctx.getPackageManager();
            int flags = Build.VERSION.SDK_INT >= 28
                    ? PackageManager.GET_SIGNING_CERTIFICATES
                    : PackageManager.GET_SIGNATURES;
            PackageInfo arc = pm.getPackageArchiveInfo(apk.getAbsolutePath(), flags);
            if (arc == null) return "更新包无效（无法解析 APK）";
            if (!ctx.getPackageName().equals(arc.packageName)) return "更新包不匹配（包名不一致）";
            PackageInfo cur = pm.getPackageInfo(ctx.getPackageName(), flags);
            long curCode = Build.VERSION.SDK_INT >= 28 ? cur.getLongVersionCode() : (long) cur.versionCode;
            long arcCode = Build.VERSION.SDK_INT >= 28 ? arc.getLongVersionCode() : (long) arc.versionCode;
            if (arcCode <= curCode) return "更新包版本不高于当前版本，无需安装";
            byte[] curSig = signerBytes(cur);
            byte[] arcSig = signerBytes(arc);
            if (curSig == null || arcSig == null || !Arrays.equals(curSig, arcSig)) {
                return "更新包签名校验失败";
            }
            return null;
        } catch (Throwable t) {
            return "更新包校验失败";
        }
    }

    private static byte[] signerBytes(PackageInfo pi) {
        if (pi == null) return null;
        if (Build.VERSION.SDK_INT >= 28 && pi.signingInfo != null) {
            try {
                Signature[] sigs = pi.signingInfo.hasMultipleSigners()
                        ? pi.signingInfo.getApkContentsSigners()
                        : pi.signingInfo.getSigningCertificateHistory();
                if (sigs != null && sigs.length > 0) return sigs[0].toByteArray();
            } catch (Throwable ignored) {
            }
        }
        if (pi.signatures != null && pi.signatures.length > 0) return pi.signatures[0].toByteArray();
        return null;
    }

    private static String sha256Hex(File f) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        try (FileInputStream in = new FileInputStream(f)) {
            byte[] buf = new byte[16384];
            int n;
            while ((n = in.read(buf)) > 0) md.update(buf, 0, n);
        }
        byte[] d = md.digest();
        StringBuilder sb = new StringBuilder(d.length * 2);
        for (byte b : d) {
            String h = Integer.toHexString(b & 0xff);
            if (h.length() == 1) sb.append('0');
            sb.append(h);
        }
        return sb.toString();
    }

    // ------------------------------------------------------------------ 数据

    private JSONObject stateDto() throws Exception {
        synchronized (lock) {
            JSONObject o = new JSONObject();
            o.put("settings", settings);
            o.put("nodes", RuleEngine.nodeNames(nodes));
            o.put("connected", core.isRunning());
            o.put("message", core.getMessage());
            o.put("version", appVersion);
            o.put("data_dir", ctx.getFilesDir().getAbsolutePath());
            return o;
        }
    }

    /** 读取应用图标并转为 PNG data URL（包名无效/已卸载/解析失败返回 null） */
    private String appIcon(String pkg) {
        if (pkg == null || pkg.isEmpty()) return null;
        try {
            PackageManager pm = ctx.getPackageManager();
            Drawable d = pm.getApplicationIcon(pkg);
            if (d == null) return null;
            int size = 96;
            Bitmap bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            Canvas canvas = new Canvas(bmp);
            d.setBounds(0, 0, size, size);
            d.draw(canvas);
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            bmp.compress(Bitmap.CompressFormat.PNG, 100, out);
            bmp.recycle();
            return "data:image/png;base64," + Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP);
        } catch (Throwable t) {
            return null;
        }
    }

    private JSONArray installedApps() {
        PackageManager pm = ctx.getPackageManager();
        Intent main = new Intent(Intent.ACTION_MAIN, null);
        main.addCategory(Intent.CATEGORY_LAUNCHER);
        List<ResolveInfo> list = pm.queryIntentActivities(main, 0);
        String self = ctx.getPackageName();
        Set<String> seen = new HashSet<>();
        List<String[]> rows = new ArrayList<>();
        for (ResolveInfo ri : list) {
            if (ri.activityInfo == null) continue;
            String pkg = ri.activityInfo.packageName;
            if (self.equals(pkg) || seen.contains(pkg)) continue;
            String label;
            try {
                label = String.valueOf(ri.loadLabel(pm));
            } catch (Exception e) {
                label = pkg;
            }
            seen.add(pkg);
            rows.add(new String[]{label, pkg});
        }
        Collections.sort(rows, new Comparator<String[]>() {
            @Override
            public int compare(String[] a, String[] b) {
                return a[0].compareToIgnoreCase(b[0]);
            }
        });
        JSONArray arr = new JSONArray();
        for (String[] r : rows) {
            try {
                JSONObject o = new JSONObject();
                o.put("name", r[0]);
                o.put("path", r[1]);
                arr.put(o);
            } catch (Exception ignored) {
            }
        }
        return arr;
    }

    public void shutdown() {
        exec.shutdownNow();
        netExec.shutdownNow();
        bgExec.shutdownNow();
    }
}