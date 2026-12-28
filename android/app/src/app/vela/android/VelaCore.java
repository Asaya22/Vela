package app.vela.android;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.net.ConnectivityManager;
import android.net.VpnService;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

/**
 * 核心管理：配置生成、VPN 服务衔接、mihomo 内核（velacore.Velacore）生命周期、
 * 实时速率快照与节点测速（本地控制器 127.0.0.1）。
 */
public class VelaCore {

    public interface Listener {
        void onTrayState(JSONObject snapshot);
        void onTrayStateChanged();
    }

    private static VelaCore instance;

    public static synchronized VelaCore get(Context ctx) {
        if (instance == null) instance = new VelaCore(ctx.getApplicationContext());
        return instance;
    }

    private final Context ctx;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final List<Listener> listeners = new CopyOnWriteArrayList<>();
    private final ExecutorService bg = Executors.newSingleThreadExecutor();
    private ScheduledExecutorService ticker;

    private static final long IDLE_CLOSE_MS = 300000L; // 保留内核直连时，连续 5 分钟无持续大流量自动关闭内核
    /** 保活阈值（对齐 PC IDLE_ACTIVE_RATE）：采样区间平均速率达到该值才算活跃流量，字节/秒 */
    private static final long IDLE_ACTIVE_RATE = 32 * 1024L;

    private volatile boolean connected = false;
    private volatile boolean keepAlive = false; // 保留内核模式：已断开但内核+TUN 仍在（直连模式）
    private volatile String message = "未连接";
    private volatile String nodeName = "";
    private volatile String mode = "global";
    private volatile boolean cnDirect = true;

    // 待启动信息（connect 时由 prepareStart 填充，服务启动时读取）
    private volatile String pendingConfigPath;
    private volatile String pendingHome;
    private volatile String[] pendingAllow = new String[0];
    private volatile String[] pendingBlock = new String[0];
    private volatile String pendingMode = "global";
    private volatile String pendingNode = "";
    private volatile String pendingHash = "";
    private volatile String runningHash = "";

    private volatile long idleSince = 0;
    private volatile long lastTotalTraffic = -1;
    private volatile long lastSampleAt = 0;

    /** 测速全局互斥（对齐 PC TEST_GATE）：单节点测速与全部测速串行，避免共用 test_core.yaml / 内核互相踩踏 */
    private final Object testLock = new Object();

    /** 设置缓存（P2）：settings.json 未变化时不再每次读盘解析；保存设置后由 VelaBridge 通知失效 */
    private final Object settingsCacheLock = new Object();
    private JSONObject settingsCache;
    private long settingsCacheMtime = -1;
    private long settingsCacheLen = -1;
    private boolean settingsCacheValid = false;

    private long totalUp = 0;
    private long totalDown = 0;

    private VelaCore(Context ctx) {
        this.ctx = ctx;
        try {
            velacore.Velacore.setUidResolver(uidResolver);
        } catch (Throwable t) {
            Log.e("VelaCore", "setUidResolver failed", t);
        }
    }

    /** cmfa 内核不做 /proc 进程查找，由 Java 侧用 getConnectionOwnerUid(五元组) 反查 UID */
    private final velacore.UidResolver uidResolver = new velacore.UidResolver() {
        @Override
        public long resolveUid(String network, String srcIP, long srcPort, String dstIP, long dstPort) {
            if (Build.VERSION.SDK_INT < 29) return -1;
            try {
                ConnectivityManager cm = (ConnectivityManager) ctx.getSystemService(Context.CONNECTIVITY_SERVICE);
                if (cm == null) return -1;
                int proto = "udp".equalsIgnoreCase(network) ? 17 : 6;
                InetSocketAddress local = new InetSocketAddress(InetAddress.getByName(srcIP), (int) srcPort);
                InetSocketAddress remote = new InetSocketAddress(InetAddress.getByName(dstIP), (int) dstPort);
                return cm.getConnectionOwnerUid(proto, local, remote);
            } catch (Throwable t) {
                return -1;
            }
        }
    };

    // ------------------------------------------------------------------ 状态

    public boolean isRunning() {
        return connected;
    }

    /** 保留内核模式：已断开但内核与 TUN 仍在（直连模式），可直接重连 */
    public boolean isKeepAlive() {
        return keepAlive && !connected;
    }

    public String getMessage() {
        return message;
    }

    public String getNodeName() {
        return nodeName;
    }

    public void addListener(Listener l) {
        if (l != null && !listeners.contains(l)) listeners.add(l);
    }

    public void removeListener(Listener l) {
        listeners.remove(l);
    }

    private void emitTrayChanged() {
        for (Listener l : listeners) {
            try {
                l.onTrayStateChanged();
            } catch (Exception ignored) {
            }
        }
    }

    private void emitTrayState(JSONObject snap) {
        for (Listener l : listeners) {
            try {
                l.onTrayState(snap);
            } catch (Exception ignored) {
            }
        }
    }

    public JSONObject snapshot() {
        return snapshot(0, 0);
    }

    private JSONObject snapshot(long upRate, long downRate) {
        JSONObject t = new JSONObject();
        try {
            t.put("connected", connected);
            t.put("mode", mode);
            t.put("cn_direct", cnDirect);
            t.put("node", nodeName);
            t.put("up_rate", upRate);
            t.put("down_rate", downRate);
            t.put("up_total", totalUp);
            t.put("down_total", totalDown);
        } catch (Exception ignored) {
        }
        return t;
    }

    // ------------------------------------------------------------------ 文件 / 配置

    /** 通知设置缓存失效（settings.json 刚被 VelaBridge 原子替换后调用） */
    public void invalidateSettingsCache() {
        synchronized (settingsCacheLock) {
            settingsCacheValid = false;
        }
    }

    private JSONObject loadSettings() {
        File f = new File(ctx.getFilesDir(), "settings.json");
        synchronized (settingsCacheLock) {
            boolean exists = f.exists();
            long mtime = exists ? f.lastModified() : 0;
            long len = exists ? f.length() : 0;
            if (settingsCacheValid && settingsCache != null && mtime == settingsCacheMtime && len == settingsCacheLen) {
                return settingsCache;
            }
            JSONObject loaded = null;
            if (exists) {
                try {
                    loaded = new JSONObject(FileStore.readText(f));
                } catch (Exception ignored) {
                    loaded = null;
                }
            }
            if (loaded == null) {
                // 解析失败：先回退 .bak，再沿用内存里上一次有效值，仍没有才返回空设置
                File bak = FileStore.bakOf(f);
                if (bak.exists()) {
                    try {
                        loaded = new JSONObject(FileStore.readText(bak));
                    } catch (Exception ignored) {
                        loaded = null;
                    }
                }
            }
            if (loaded == null) {
                if (settingsCache != null) return settingsCache;
                return new JSONObject();
            }
            settingsCache = loaded;
            settingsCacheMtime = mtime;
            settingsCacheLen = len;
            settingsCacheValid = true;
            return settingsCache;
        }
    }

    private List<RuleEngine.Node> loadNodes() {
        File f = new File(ctx.getFilesDir(), "nodes.json");
        List<RuleEngine.Node> loaded = parseNodes(f);
        if (loaded == null) loaded = parseNodes(FileStore.bakOf(f));
        return loaded == null ? new java.util.ArrayList<RuleEngine.Node>() : loaded;
    }

    private static List<RuleEngine.Node> parseNodes(File f) {
        if (!f.exists()) return null;
        try {
            return RuleEngine.nodesFromJson(new JSONArray(FileStore.readText(f)));
        } catch (Exception e) {
            return null;
        }
    }

    private static String[] packages(JSONArray apps) {
        if (apps == null) return new String[0];
        java.util.List<String> out = new java.util.ArrayList<>();
        for (int i = 0; i < apps.length(); i++) {
            JSONObject a = apps.optJSONObject(i);
            if (a == null) continue;
            JSONArray ps = a.optJSONArray("processes");
            if (ps == null) continue;
            for (int j = 0; j < ps.length(); j++) {
                String p = ps.optString(j, "").trim();
                if (!p.isEmpty() && !out.contains(p)) out.add(p);
            }
        }
        return out.toArray(new String[0]);
    }

    /** 把随包分发的 geosite.dat / geoip.metadb 释放到应用数据目录（mihomo 的 home） */
    private void ensureGeoAssets() {
        File dir = ctx.getFilesDir();
        copyAssetIfNeeded("rules/geosite.dat", new File(dir, "geosite.dat"));
        copyAssetIfNeeded("rules/geoip.metadb", new File(dir, "geoip.metadb"));
    }

    private void copyAssetIfNeeded(String asset, File target) {
        try {
            if (target.exists() && target.length() > 100000) return;
            try (InputStream in = ctx.getAssets().open(asset);
                 FileOutputStream out = new FileOutputStream(target)) {
                byte[] buf = new byte[32768];
                int n;
                while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
            }
        } catch (Exception ignored) {
        }
    }

    /**
     * 生成 config.yaml 并准备待启动参数。成功返回 null，失败返回错误文案。
     * 可在任意线程调用。
     */
    public String prepareStart() {
        return prepareStart(true);
    }

    /**
     * @param repickPorts 冷启动 / 手动重连传 true（重新探测 mixed / DNS 端口，端口被占则顺延）；
     *                    连接中热应用配置传 false（内核当前端口沿用，避免占位漂移）
     */
    public String prepareStart(boolean repickPorts) {
        try {
            // 复制一份再改：loadSettings() 返回的是缓存对象，不能就地修改
            JSONObject settings = new JSONObject(loadSettings().toString());
            List<RuleEngine.Node> nodes = loadNodes();
            if (nodes.isEmpty()) return "没有可用节点，请先更新订阅";
            String sel = settings.optString("selected_node", "");
            boolean found = false;
            for (RuleEngine.Node n : nodes) {
                if (n.name.equals(sel)) {
                    found = true;
                    break;
                }
            }
            if (!found) {
                sel = nodes.get(0).name;
                settings.put("selected_node", sel);
            }
            JSONArray allow = settings.optJSONArray("allow_apps");
            JSONArray block = settings.optJSONArray("block_apps");
            // 生效模式：全局应用 / 白名单为空时按黑名单模式运行；不覆盖用户选择的 settings.mode
            String effMode = RuleEngine.effectiveMode(settings);

            ensureGeoAssets();
            File dir = ctx.getFilesDir();
            File cfg = new File(dir, "config.yaml");
            // B6：冷启动时重新探测 mixed / DNS 监听端口（7890 / 1053 被占则顺延），内核存活期间保持不变
            if (repickPorts) RuleEngine.pickPorts();
            String cfgText = RuleEngine.generateConfig(settings, nodes);
            FileStore.writeText(cfg, cfgText);

            pendingConfigPath = cfg.getAbsolutePath();
            pendingHome = dir.getAbsolutePath();
            pendingAllow = packages(allow);
            // 全局应用忽略黑名单，不向系统排除任何名单内应用
            pendingBlock = "global".equals(effMode) ? new String[0] : packages(block);
            pendingMode = effMode;
            pendingNode = sel;
            pendingHash = sha256(cfgText);
            mode = effMode;
            cnDirect = settings.optBoolean("cn_direct", true);
            nodeName = sel;
            return null;
        } catch (Exception e) {
            String msg = e.getMessage();
            return msg == null || msg.isEmpty() ? e.toString() : msg;
        }
    }

    public void failConnect(String why) {
        connected = false;
        message = why == null || why.isEmpty() ? "连接失败" : ("连接失败：" + why);
        emitTrayChanged();
    }

    // ------------------------------------------------------------------ 连接流程

    /** MainActivity（UI 线程）在 prepareStart 成功后调用：处理 VPN 授权并启动服务 */
    public void beginConnectUi(Activity act) {
        try {
            message = "正在连接…";
            emitTrayChanged();
            Intent prep = VpnService.prepare(act);
            if (prep != null) {
                act.startActivityForResult(prep, MainActivity.REQ_VPN);
            } else {
                startVpnService(act);
            }
        } catch (Exception e) {
            failConnect(e.getMessage());
        }
    }

    public void startVpnService(Context c) {
        try {
            Intent i = new Intent(c, VelaVpnService.class).setAction(VelaVpnService.ACTION_START);
            c.startForegroundService(i);
        } catch (Exception e) {
            failConnect(e.getMessage());
        }
    }

    /** 快速设置磁贴等后台入口调用（需先 prepareStart 成功） */
    public void startAfterPrepareAsync() {
        bg.execute(new Runnable() {
            @Override
            public void run() {
                message = "正在连接…";
                emitTrayChanged();
                try {
                    if (VpnService.prepare(ctx) != null) {
                        Intent act = new Intent(ctx, MainActivity.class);
                        act.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                        act.putExtra("auto_connect", true);
                        ctx.startActivity(act);
                    } else {
                        startVpnService(ctx);
                    }
                } catch (Exception e) {
                    failConnect(e.getMessage());
                }
            }
        });
    }

    /** 由 VelaVpnService 在工作线程调用：建立 TUN 并把 fd 交给 mihomo */
    public void startInService(VelaVpnService svc) {
        try {
            if (pendingConfigPath == null) {
                String err = prepareStart();
                if (err != null) throw new IllegalStateException(err);
            }
            if (connected) return;
            ParcelFileDescriptor pfd = buildVpn(svc);
            if (pfd == null) throw new IllegalStateException("VPN 授权被拒绝");
            int fd = pfd.detachFd();
            try {
                pfd.close();
            } catch (Exception ignored) {
            }
            // 内核以 cmfa tag 构建，不读 /data/system/packages.xml；把 uid→包名 表交给 Go 侧解析 PROCESS-NAME
            pushPackageMap();
            velacore.Velacore.startTun(pendingConfigPath, pendingHome, fd);
            connected = true;
            keepAlive = false;
            runningHash = pendingHash;
            message = "已连接";
            totalUp = 0;
            totalDown = 0;
            idleSince = 0;
            lastTotalTraffic = -1;
            lastSampleAt = 0;
            startTicker();
            emitTrayChanged();
            emitTrayState(snapshot());
        } catch (Throwable t) {
            Log.e("VelaCore", "startInService failed", t);
            connected = false;
            keepAlive = false;
            String m = t.getMessage();
            message = "连接失败：" + (m == null || m.isEmpty() ? t.getClass().getSimpleName() : m);
            try {
                velacore.Velacore.stop();
            } catch (Throwable ignored) {
            }
            try {
                svc.stopSelf();
            } catch (Exception ignored) {
            }
            emitTrayChanged();
        }
    }

    /** 把已安装应用的 uid→包名 映射推给 Go 内核（每次启动 TUN 前刷新，覆盖新装/卸载的应用） */
    private void pushPackageMap() {
        try {
            PackageManager pm = ctx.getPackageManager();
            List<ApplicationInfo> apps = pm.getInstalledApplications(0);
            StringBuilder sb = new StringBuilder();
            for (ApplicationInfo ai : apps) {
                if (ai == null || ai.packageName == null) continue;
                sb.append(ai.uid).append(':').append(ai.packageName).append('\n');
            }
            velacore.Velacore.setUidPackages(sb.toString());
            Log.i("VelaCore", "pushPackageMap ok: " + apps.size() + " apps");
        } catch (Throwable t) {
            Log.e("VelaCore", "pushPackageMap failed", t);
        }
    }

    private ParcelFileDescriptor buildVpn(VelaVpnService svc) throws Exception {
        VpnService.Builder b = svc.velaCreateBuilder();
        b.setSession("Vela");
        b.setMtu(1500);
        b.addAddress("172.19.0.1", 30);
        b.addRoute("0.0.0.0", 0);
        b.addDnsServer("172.19.0.2");
        b.setBlocking(true);
        if ("allowlist".equals(pendingMode)) {
            // Android 不允许同时设置允许列表与禁止列表（会抛 UnsupportedOperationException），
            // 白名单模式只能调 addAllowedApplication；名单外应用由系统直接放行（不经过 VPN）。
            int added = 0;
            for (String pkg : pendingAllow) {
                if (pkg == null || pkg.isEmpty() || ctx.getPackageName().equals(pkg)) continue;
                try {
                    b.addAllowedApplication(pkg);
                    added++;
                } catch (Exception e) {
                    Log.e("VelaCore", "addAllowedApplication failed: " + pkg, e);
                }
            }
            if (added == 0) {
                // 名单内应用都不可用/已卸载：退化为全量 VPN（等价空黑名单），此时排除自身避免回环
                try {
                    b.addDisallowedApplication(ctx.getPackageName());
                } catch (Exception ignored) {
                }
            }
        } else {
            // 黑名单 / 全局应用：自身流量始终绕过 VPN，避免 mihomo 出站回环；也无需 VpnService.protect
            // 全局应用的 pendingBlock 为空，除自身外所有应用都进 VPN
            try {
                b.addDisallowedApplication(ctx.getPackageName());
            } catch (Exception ignored) {
            }
            for (String pkg : pendingBlock) {
                try {
                    if (pkg != null && !pkg.isEmpty()) b.addDisallowedApplication(pkg);
                } catch (Exception e) {
                    Log.e("VelaCore", "addDisallowedApplication failed: " + pkg, e);
                }
            }
        }
        return b.establish();
    }

    // ------------------------------------------------------------------ 连接 / 断开（含保留内核模式）

    private static String sha256(String s) {
        try {
            java.security.MessageDigest md = java.security.MessageDigest.getInstance("SHA-256");
            byte[] d = md.digest(s.getBytes(StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder();
            for (byte x : d) sb.append(String.format(java.util.Locale.US, "%02x", x));
            return sb.toString();
        } catch (Exception e) {
            return Integer.toHexString(s.hashCode());
        }
    }

    /** 最小 HTTP 调用本地控制器（GET / PUT / DELETE），返回响应体（204 等无正文时为空串）；非 2xx 抛异常 */
    private static String controllerCall(int port, String method, String path, String body) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + port + "/" + path).openConnection();
        conn.setRequestMethod(method);
        conn.setConnectTimeout(3000);
        conn.setReadTimeout(8000);
        conn.setRequestProperty("Authorization", "Bearer " + RuleEngine.SECRET);
        conn.setRequestProperty("Accept", "application/json");
        if (body != null) {
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/json");
            byte[] bytes = body.getBytes(StandardCharsets.UTF_8);
            try (java.io.OutputStream os = conn.getOutputStream()) {
                os.write(bytes);
            }
        }
        int code = conn.getResponseCode();
        InputStream in = code >= 400 ? conn.getErrorStream() : conn.getInputStream();
        StringBuilder sb = new StringBuilder();
        if (in != null) {
            try (InputStream is = in) {
                byte[] buf = new byte[4096];
                int n;
                while ((n = is.read(buf)) > 0) sb.append(new String(buf, 0, n, StandardCharsets.UTF_8));
            }
        }
        conn.disconnect();
        if (code < 200 || code >= 300) throw new IllegalStateException(method + " " + path + " -> HTTP " + code);
        return sb.toString();
    }

    /** 保留内核模式下软断开：内核切 direct 模式，删除仍走代理的旧连接，TUN 与内核保留 */
    private boolean softDisconnect() {
        try {
            // cmfa（embed）构建禁用了 PATCH /configs，模式切换直接调 Go 侧 tunnel.SetMode
            velacore.Velacore.setMode("direct");
        } catch (Throwable t) {
            Log.e("VelaCore", "softDisconnect: set mode failed", t);
            return false;
        }
        try {
            JSONObject full = new JSONObject(controllerCall(RuleEngine.CONTROLLER_PORT, "GET", "connections", null));
            JSONArray arr = full.optJSONArray("connections");
            if (arr != null) {
                for (int i = 0; i < arr.length(); i++) {
                    JSONObject c = arr.optJSONObject(i);
                    if (c == null) continue;
                    JSONArray chains = c.optJSONArray("chains");
                    boolean direct = chains == null || chains.length() == 0;
                    if (chains != null) {
                        for (int j = 0; j < chains.length(); j++) {
                            if ("DIRECT".equalsIgnoreCase(chains.optString(j, ""))) {
                                direct = true;
                                break;
                            }
                        }
                    }
                    if (!direct) {
                        try {
                            controllerCall(RuleEngine.CONTROLLER_PORT, "DELETE", "connections/" + c.optString("id", ""), null);
                        } catch (Throwable ignored) {
                        }
                    }
                }
            }
        } catch (Throwable t) {
            Log.e("VelaCore", "softDisconnect: drop connections failed", t);
        }
        connected = false;
        keepAlive = true;
        message = "未连接";
        idleSince = System.currentTimeMillis();
        lastTotalTraffic = -1;
        lastSampleAt = 0;
        emitTrayChanged();
        emitTrayState(snapshot());
        return true;
    }

    /** 保留内核直连状态下切回代理模式（配置指纹一致时）；失败返回 false 走冷启动 */
    private boolean resumeProxy(String selected) {
        try {
            velacore.Velacore.setMode("rule");
            controllerCall(RuleEngine.CONTROLLER_PORT, "PUT",
                    "proxies/" + RuleEngine.urlEncode("PROXY"),
                    "{\"name\":" + JSONObject.quote(selected) + "}");
            return true;
        } catch (Throwable t) {
            Log.e("VelaCore", "resumeProxy failed", t);
            return false;
        }
    }

    /**
     * 连接入口（UI 桥 / 磁贴 / 自动连接共用）。
     * 返回 true：已生成待启动配置，调用方需要拉起 VelaVpnService；
     * 返回 false：已从「保留内核」状态热切回代理（无需重启服务）；
     * 失败抛异常（message 可直接展示）。
     */
    public synchronized boolean connectVpn() throws Exception {
        // 复制一份再改：loadSettings() 返回的是缓存对象，不能就地修改
        JSONObject settings = new JSONObject(loadSettings().toString());
        List<RuleEngine.Node> nodes = loadNodes();
        if (nodes.isEmpty()) throw new IllegalStateException("没有可用节点，请先更新订阅");
        if (keepAlive) {
            String sel = settings.optString("selected_node", "");
            boolean found = false;
            for (RuleEngine.Node n : nodes) {
                if (n.name.equals(sel)) {
                    found = true;
                    break;
                }
            }
            if (!found) {
                sel = nodes.get(0).name;
                settings.put("selected_node", sel);
            }
            String cfgText = RuleEngine.generateConfig(settings, nodes);
            if (sha256(cfgText).equals(runningHash) && resumeProxy(sel)) {
                connected = true;
                keepAlive = false;
                message = "已连接";
                totalUp = 0;
                totalDown = 0;
                idleSince = 0;
                lastTotalTraffic = -1;
                lastSampleAt = 0;
                startTicker();
                emitTrayChanged();
                emitTrayState(snapshot());
                return false;
            }
            // 配置变了（换节点/改规则/订阅变化）或热切失败：停掉旧内核，走冷启动
            hardStopBlocking();
        }
        String err = prepareStart();
        if (err != null) throw new IllegalStateException(err);
        return true;
    }

    /**
     * 已连接状态下应用新设置（对齐 PC 的配置热刷新）：用新配置原地重建 TUN 与内核，
     * 全程保持「已连接」状态，不再软断开让用户手动重连。配置非法/生成失败时保留旧连接不动。
     */
    public void applySettingsLive() {
        bg.execute(new Runnable() {
            @Override
            public void run() {
                applySettingsLiveBlocking();
            }
        });
    }

    private synchronized void applySettingsLiveBlocking() {
        if (!connected) return; // 排队期间已断开：不重建
        VelaVpnService svc = VelaVpnService.active();
        if (svc == null) return;
        // 先按新设置生成配置（沿用当前端口，不重选）；失败则保留旧连接
        String err = prepareStart(false);
        if (err != null) {
            Log.e("VelaCore", "live apply: prepareStart failed: " + err);
            emitTrayChanged();
            return;
        }
        if (pendingHash.equals(runningHash)) {
            // 配置指纹未变（多次保存合并后已是当前内核配置）：不重建，仅刷新展示快照
            emitTrayChanged();
            emitTrayState(snapshot());
            return;
        }
        try {
            // 旧内核关闭（释放旧 TUN fd 与控制器）；紧接着按新名单重建 TUN 并重启内核
            try {
                velacore.Velacore.stop();
            } catch (Throwable t) {
                Log.e("VelaCore", "live apply: stop old core failed", t);
            }
            ParcelFileDescriptor pfd = buildVpn(svc);
            if (pfd == null) throw new IllegalStateException("VPN 授权被拒绝");
            int fd = pfd.detachFd();
            try {
                pfd.close();
            } catch (Exception ignored) {
            }
            pushPackageMap();
            velacore.Velacore.startTun(pendingConfigPath, pendingHome, fd);
            runningHash = pendingHash;
            keepAlive = false;
            connected = true;
            message = "已连接";
            totalUp = 0;
            totalDown = 0;
            idleSince = 0;
            lastTotalTraffic = -1;
            lastSampleAt = 0;
            startTicker();
            emitTrayChanged();
            emitTrayState(snapshot());
        } catch (Throwable t) {
            Log.e("VelaCore", "live apply failed, dropping connection", t);
            hardStopBlocking();
            String m = t.getMessage();
            message = "重连失败：" + (m == null || m.isEmpty() ? t.getClass().getSimpleName() : m);
            emitTrayChanged();
            emitTrayState(snapshot());
        }
    }

    /** 彻底停止内核与服务（阻塞版；只能在后台线程调用） */
    private void hardStopBlocking() {
        boolean wasActive = connected || keepAlive;
        connected = false;
        keepAlive = false;
        message = "未连接";
        stopTicker();
        idleSince = 0;
        lastTotalTraffic = -1;
        lastSampleAt = 0;
        if (wasActive) {
            emitTrayChanged();
            emitTrayState(snapshot());
        }
        try {
            velacore.Velacore.stop();
        } catch (Throwable ignored) {
        }
        try {
            ctx.stopService(new Intent(ctx, VelaVpnService.class));
        } catch (Exception ignored) {
        }
    }

    /** 彻底停止内核与服务（异步版，可在 UI 线程调用） */
    public void hardStop() {
        boolean wasActive = connected || keepAlive;
        connected = false;
        keepAlive = false;
        message = "未连接";
        stopTicker();
        idleSince = 0;
        lastTotalTraffic = -1;
        lastSampleAt = 0;
        if (wasActive) {
            emitTrayChanged();
            emitTrayState(snapshot());
        }
        try {
            ctx.stopService(new Intent(ctx, VelaVpnService.class));
        } catch (Exception ignored) {
        }
        bg.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    velacore.Velacore.stop();
                } catch (Throwable ignored) {
                }
            }
        });
    }

    /**
     * 用户断开连接：开启「保留内核模式」时软断开（内核切直连、TUN 保留，已建立的连接不断）；
     * 否则彻底停止内核与服务。
     */
    public void disconnect() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            // 主线程不能访问网络（软断开要调本地控制器）：切到后台线程
            bg.execute(new Runnable() {
                @Override
                public void run() {
                    disconnectInternal();
                }
            });
        } else {
            disconnectInternal();
        }
    }

    private void disconnectInternal() {
        boolean keep = loadSettings().optBoolean("keep_on_disconnect", true);
        if (connected && keep && softDisconnect()) return;
        if (!connected && keepAlive && keep) return; // 已是保留内核直连状态
        hardStop();
    }

    /** 通知栏「断开」动作：已断开且保留内核时再次点击 = 真正停内核 */
    public void stopFromNotification() {
        if (keepAlive && !connected) {
            hardStop();
            return;
        }
        disconnect();
    }

    /** 系统收回 VPN（其他 VPN 抢占等）：内核已无意义，直接硬停 */
    public void forceStop() {
        hardStop();
    }

    /** 设置变更后调用：用户关闭了「保留内核模式」时立即停掉保活的内核 */
    public void applyKeepSettingIfNeeded() {
        if (keepAlive && !connected && !loadSettings().optBoolean("keep_on_disconnect", true)) {
            Log.i("VelaCore", "keep_on_disconnect disabled, stopping kept kernel");
            hardStop();
        }
    }

    /** 服务被系统回收 / 用户在系统设置断开 / 服务 stopSelf 时调用 */
    public void onServiceStopped() {
        boolean wasActive = connected || keepAlive;
        connected = false;
        keepAlive = false;
        message = "未连接";
        stopTicker();
        idleSince = 0;
        lastTotalTraffic = -1;
        lastSampleAt = 0;
        bg.execute(new Runnable() {
            @Override
            public void run() {
                try {
                    velacore.Velacore.stop();
                } catch (Throwable ignored) {
                }
            }
        });
        if (wasActive) {
            emitTrayChanged();
            emitTrayState(snapshot());
        }
    }

    // ------------------------------------------------------------------ 速率

    private void startTicker() {
        stopTicker();
        ticker = Executors.newSingleThreadScheduledExecutor();
        ticker.scheduleAtFixedRate(new Runnable() {
            @Override
            public void run() {
                if (!connected && !keepAlive) return;
                long up = 0, down = 0, tu = totalUp, td = totalDown;
                try {
                    up = velacore.Velacore.upNow();
                    down = velacore.Velacore.downNow();
                    tu = velacore.Velacore.upTotal();
                    td = velacore.Velacore.downTotal();
                } catch (Throwable ignored) {
                }
                totalUp = tu;
                totalDown = td;
                if (connected) {
                    emitTrayState(snapshot(up, down));
                    return;
                }
                // 保留内核（未连接 / 直连模式）：连续 IDLE_CLOSE_MS 没有「持续大流量」才自动关闭内核、释放 TUN。
                // 对齐 PC v0.3.0（B4）：采样区间平均速率 >= IDLE_ACTIVE_RATE（32 KB/s）才算活跃，
                // 心跳 / 小包等零碎流量不再阻止退出；首次采样只建基线，计数器回退按活跃处理。
                if (!loadSettings().optBoolean("keep_on_disconnect", true)) {
                    Log.i("VelaCore", "keep_on_disconnect disabled, stopping kept kernel");
                    hardStop();
                    return;
                }
                long tot = tu + td;
                long now = System.currentTimeMillis();
                long prevTotal = lastTotalTraffic;
                long prevAt = lastSampleAt;
                lastTotalTraffic = tot;
                lastSampleAt = now;
                boolean active;
                if (prevTotal < 0 || prevAt <= 0) {
                    active = true; // 首个采样只建立基线
                } else if (tot < prevTotal) {
                    active = true; // 计数器回退（内核重启等）按活跃处理，已重置基线
                } else {
                    long dt = Math.max(now - prevAt, 1L);
                    active = (tot - prevTotal) * 1000L >= IDLE_ACTIVE_RATE * dt;
                }
                if (active) {
                    idleSince = 0;
                    return;
                }
                if (idleSince <= 0) {
                    idleSince = now;
                    return;
                }
                if (now - idleSince >= IDLE_CLOSE_MS) {
                    // 关闭前复查最近一次增量（与 PC 关闭前再采样一致）：刚出现明显突增则本轮不关，重新计时
                    boolean spike;
                    try {
                        long fresh = velacore.Velacore.upTotal() + velacore.Velacore.downTotal();
                        spike = fresh < tot || (fresh - tot) >= IDLE_ACTIVE_RATE;
                    } catch (Throwable t) {
                        spike = true; // 统计暂时读不到时本轮不关
                    }
                    idleSince = 0;
                    lastTotalTraffic = -1;
                    lastSampleAt = 0;
                    if (!spike) {
                        Log.i("VelaCore", "keep-alive idle timeout (no sustained traffic >= 32KB/s), stopping kernel");
                        hardStop();
                    }
                }
            }
        }, 1000, 1000, TimeUnit.MILLISECONDS);
    }

    private void stopTicker() {
        if (ticker != null) {
            try {
                ticker.shutdownNow();
            } catch (Exception ignored) {
            }
            ticker = null;
        }
    }

    // ------------------------------------------------------------------ 测速

    private static String delayQuery() {
        return "timeout=4000&url=" + RuleEngine.urlEncode(RuleEngine.DELAY_TEST_URL);
    }

    private static int freePort() {
        try {
            ServerSocket s = new ServerSocket(0);
            int p = s.getLocalPort();
            s.close();
            return p;
        } catch (Exception e) {
            return 19091;
        }
    }

    private static JSONObject controllerGet(int port, String path) throws Exception {
        HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + port + "/" + path).openConnection();
        conn.setConnectTimeout(3000);
        conn.setReadTimeout(20000);
        conn.setRequestProperty("Authorization", "Bearer " + RuleEngine.SECRET);
        conn.setRequestProperty("Accept", "application/json");
        int code = conn.getResponseCode();
        InputStream in = code >= 400 ? conn.getErrorStream() : conn.getInputStream();
        StringBuilder sb = new StringBuilder();
        if (in != null) {
            byte[] buf = new byte[4096];
            int n;
            while ((n = in.read(buf)) > 0) sb.append(new String(buf, 0, n, StandardCharsets.UTF_8));
            in.close();
        }
        conn.disconnect();
        if (code != 200) throw new IllegalStateException("测速失败(" + code + ")");
        return new JSONObject(sb.toString());
    }

    private static void waitController(int port, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        Exception last = null;
        while (System.currentTimeMillis() < deadline) {
            try {
                controllerGet(port, "version");
                return;
            } catch (Exception e) {
                last = e;
                Thread.sleep(120);
            }
        }
        throw new IllegalStateException("测速内核启动超时" + (last == null ? "" : "：" + last.getMessage()));
    }

    private static int queryDelay(int port, String name) throws Exception {
        JSONObject o = controllerGet(port, "proxies/" + RuleEngine.urlEncode(name) + "/delay?" + delayQuery());
        return o.optInt("delay", 0);
    }

    public int testDelay(String name) throws Exception {
        // 测速全局互斥（对齐 PC TEST_GATE）：与 testAllDelay 串行，避免共用 test_core.yaml / 内核互相踩踏
        synchronized (testLock) {
            if (connected) return queryDelay(RuleEngine.CONTROLLER_PORT, name);
            if (keepAlive) {
                // 保留内核直连状态下内核与控制器仍在：直接复用主内核测速（延迟测试走代理适配器，不受 Direct 模式影响），
                // 不再另起测速内核（内核为进程内单例，running 时会拒绝启动）
                try {
                    return queryDelay(RuleEngine.CONTROLLER_PORT, name);
                } catch (Throwable t) {
                    Log.e("VelaCore", "testDelay via keep-alive core failed", t);
                    hardStopBlocking();
                }
            }
            List<RuleEngine.Node> nodes = loadNodes();
            if (nodes.isEmpty()) throw new IllegalStateException("没有可用节点，请先更新订阅");
            int port = freePort();
            File cfg = new File(ctx.getFilesDir(), "test_core.yaml");
            FileStore.writeText(cfg, RuleEngine.generateTestConfig(nodes, port));
            ensureGeoAssets();
            boolean started = false;
            try {
                velacore.Velacore.startTest(cfg.getAbsolutePath(), ctx.getFilesDir().getAbsolutePath());
                started = true;
                waitController(port, 8000);
                return queryDelay(port, name);
            } finally {
                if (started) {
                    try {
                        velacore.Velacore.stop();
                    } catch (Throwable ignored) {
                    }
                }
            }
        }
    }

    public JSONObject testAllDelay() throws Exception {
        synchronized (testLock) {
            if (connected) return queryAll(RuleEngine.CONTROLLER_PORT);
            if (keepAlive) {
                // 同 testDelay：保活时复用主内核，失败再清掉残留状态走独立测速内核
                try {
                    return queryAll(RuleEngine.CONTROLLER_PORT);
                } catch (Throwable t) {
                    Log.e("VelaCore", "testAllDelay via keep-alive core failed", t);
                    hardStopBlocking();
                }
            }
            List<RuleEngine.Node> nodes = loadNodes();
            if (nodes.isEmpty()) throw new IllegalStateException("没有可用节点，请先更新订阅");
            int port = freePort();
            File cfg = new File(ctx.getFilesDir(), "test_core.yaml");
            FileStore.writeText(cfg, RuleEngine.generateTestConfig(nodes, port));
            ensureGeoAssets();
            boolean started = false;
            try {
                velacore.Velacore.startTest(cfg.getAbsolutePath(), ctx.getFilesDir().getAbsolutePath());
                started = true;
                waitController(port, 8000);
                return queryAll(port);
            } finally {
                if (started) {
                    try {
                        velacore.Velacore.stop();
                    } catch (Throwable ignored) {
                    }
                }
            }
        }
    }

    private static JSONObject queryAll(int port) throws Exception {
        JSONObject raw = controllerGet(port, "group/PROXY/delay?" + delayQuery());
        JSONObject out = new JSONObject();
        java.util.Iterator<String> it = raw.keys();
        while (it.hasNext()) {
            String k = it.next();
            out.put(k, raw.optInt(k, 0));
        }
        return out;
    }
}