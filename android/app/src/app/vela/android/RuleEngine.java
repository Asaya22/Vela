package app.vela.android;

import android.util.Base64;

import org.json.JSONArray;
import org.json.JSONObject;

import java.net.DatagramSocket;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/**
 * 规则与配置生成（移植自桌面端 src-tauri/src/main.rs 的 build_rules / generate_config /
 * parse_subscription / norm_domains 等函数）。Android 端「进程」即应用包名。
 */
public final class RuleEngine {

    public static final int CONTROLLER_PORT = 19090;
    public static final String CONTROLLER = "127.0.0.1:" + CONTROLLER_PORT;
    /** mihomo mixed 入口基准端口（实际监听端口见 mixedPort()；仅监听 127.0.0.1，供 App 自身请求在连接时走代理） */
    public static final int MIXED_PORT = 7890;
    /** DNS 监听基准端口（实际监听端口见 dnsPort()） */
    public static final int DNS_PORT = 1053;
    /** 端口避让扫描范围：从基准端口起向上最多试 32 个 */
    private static final int PORT_SCAN = 32;
    private static int activeMixedPort = MIXED_PORT;
    private static int activeDnsPort = DNS_PORT;
    public static final String SECRET = "vela-local-9f3c2a71";
    public static final String DELAY_TEST_URL = "https://www.gstatic.com/generate_204";

    private RuleEngine() {
    }

    // ------------------------------------------------------------------ 动态端口（B6）

    /** 当前内核实际使用的 mixed 端口（冷启动探测后固定，内核存活期间不变） */
    public static synchronized int mixedPort() {
        return activeMixedPort;
    }

    /** 当前内核实际使用的 DNS 端口 */
    public static synchronized int dnsPort() {
        return activeDnsPort;
    }

    private static boolean tcpFree(int port) {
        ServerSocket s = null;
        try {
            s = new ServerSocket();
            s.setReuseAddress(false);
            s.bind(new InetSocketAddress("127.0.0.1", port));
            return true;
        } catch (Exception e) {
            return false;
        } finally {
            if (s != null) {
                try {
                    s.close();
                } catch (Exception ignored) {
                }
            }
        }
    }

    private static boolean udpFree(int port) {
        DatagramSocket d = null;
        try {
            d = new DatagramSocket(null);
            d.bind(new InetSocketAddress("127.0.0.1", port));
            return true;
        } catch (Exception e) {
            return false;
        } finally {
            if (d != null) d.close();
        }
    }

    private static int systemFreeTcpPort() {
        ServerSocket s = null;
        try {
            s = new ServerSocket(0);
            return s.getLocalPort();
        } catch (Exception e) {
            return -1;
        } finally {
            if (s != null) {
                try {
                    s.close();
                } catch (Exception ignored) {
                }
            }
        }
    }

    /** 从 7890 起向上最多试 32 个，选空闲的 mixed 端口；都不可用则让系统分配 */
    public static synchronized int pickMixedPort() {
        for (int p = MIXED_PORT; p < MIXED_PORT + PORT_SCAN; p++) {
            if (tcpFree(p)) {
                activeMixedPort = p;
                return p;
            }
        }
        int p = systemFreeTcpPort();
        if (p > 0) activeMixedPort = p;
        return activeMixedPort;
    }

    /** 从 1053 起向上最多试 32 个，同时探测 TCP 与 UDP（mihomo DNS 监听两种协议）；都不可用则让系统分配 */
    public static synchronized int pickDnsPort() {
        for (int p = DNS_PORT; p < DNS_PORT + PORT_SCAN; p++) {
            if (tcpFree(p) && udpFree(p)) {
                activeDnsPort = p;
                return p;
            }
        }
        for (int i = 0; i < PORT_SCAN; i++) {
            int p = systemFreeTcpPort();
            if (p > 0 && udpFree(p)) {
                activeDnsPort = p;
                return p;
            }
        }
        return activeDnsPort;
    }

    /** 冷启动选一次：重新探测 mixed / DNS 端口（保留内核模式不断开时不会调用） */
    public static synchronized void pickPorts() {
        pickMixedPort();
        pickDnsPort();
    }

    // ------------------------------------------------------------------ 节点

    public static class Node {
        public String name = "";
        public String server = "";
        public int port;
        public String cipher = "";
        public String password = "";
        public String protocol = "";
        public String protocolParam = "";
        public String obfs = "";
        public String obfsParam = "";

        public JSONObject toJson() throws Exception {
            JSONObject o = new JSONObject();
            o.put("name", name);
            o.put("server", server);
            o.put("port", port);
            o.put("cipher", cipher);
            o.put("password", password);
            o.put("protocol", protocol);
            o.put("protocol_param", protocolParam);
            o.put("obfs", obfs);
            o.put("obfs_param", obfsParam);
            return o;
        }

        public static Node fromJson(JSONObject o) {
            Node n = new Node();
            n.name = o.optString("name", "");
            n.server = o.optString("server", "");
            n.port = o.optInt("port", 0);
            n.cipher = o.optString("cipher", "");
            n.password = o.optString("password", "");
            n.protocol = o.optString("protocol", "");
            n.protocolParam = o.optString("protocol_param", "");
            n.obfs = o.optString("obfs", "");
            n.obfsParam = o.optString("obfs_param", "");
            return n;
        }
    }

    public static List<Node> nodesFromJson(JSONArray arr) {
        List<Node> out = new ArrayList<>();
        if (arr == null) return out;
        for (int i = 0; i < arr.length(); i++) {
            JSONObject o = arr.optJSONObject(i);
            if (o != null) out.add(Node.fromJson(o));
        }
        return out;
    }

    public static JSONArray nodesToJson(List<Node> nodes) {
        JSONArray arr = new JSONArray();
        for (Node n : nodes) {
            try {
                arr.put(n.toJson());
            } catch (Exception ignored) {
            }
        }
        return arr;
    }

    public static JSONArray nodeNames(List<Node> nodes) {
        JSONArray arr = new JSONArray();
        for (Node n : nodes) arr.put(n.name);
        return arr;
    }

    // ------------------------------------------------------------------ 清洗

    public static JSONArray normDomains(JSONArray raw) {
        JSONArray out = new JSONArray();
        if (raw == null) return out;
        List<String> list = new ArrayList<>();
        for (int i = 0; i < raw.length(); i++) {
            String s = raw.optString(i, "");
            for (String part : s.split("[,;\\s]+")) {
                String d = part.trim().toLowerCase();
                if (d.isEmpty()) continue;
                int p = d.indexOf("://");
                if (p >= 0) d = d.substring(p + 3);
                p = d.indexOf('/');
                if (p >= 0) d = d.substring(0, p);
                p = d.indexOf(':');
                if (p >= 0) d = d.substring(0, p);
                while (d.startsWith("*.")) d = d.substring(2);
                while (d.startsWith(".")) d = d.substring(1);
                while (d.endsWith(".")) d = d.substring(0, d.length() - 1);
                if (d.isEmpty()) continue;
                if (!list.contains(d)) list.add(d);
            }
        }
        for (String d : list) out.put(d);
        return out;
    }

    public static JSONArray normProcesses(JSONArray raw) {
        JSONArray out = new JSONArray();
        if (raw == null) return out;
        List<String> list = new ArrayList<>();
        for (int i = 0; i < raw.length(); i++) {
            String s = raw.optString(i, "");
            for (String part : s.split("[,;\\r\\n]+")) {
                String p = part.trim();
                int cut = Math.max(p.lastIndexOf('/'), p.lastIndexOf('\\'));
                if (cut >= 0) p = p.substring(cut + 1).trim();
                if (p.isEmpty()) continue;
                boolean dup = false;
                for (String x : list) {
                    if (x.equalsIgnoreCase(p)) {
                        dup = true;
                        break;
                    }
                }
                if (!dup) list.add(p);
            }
        }
        for (String p : list) out.put(p);
        return out;
    }

    /** 规范化两份应用名单：域名字段清洗、进程（包名）去空去重、丢弃没有进程的条目 */
    public static JSONArray normApps(JSONArray raw) {
        JSONArray out = new JSONArray();
        if (raw == null) return out;
        for (int i = 0; i < raw.length(); i++) {
            JSONObject a = raw.optJSONObject(i);
            if (a == null) continue;
            JSONArray procs = normProcesses(a.optJSONArray("processes"));
            if (procs.length() == 0) continue;
            try {
                JSONObject n = new JSONObject();
                n.put("id", a.optString("id", "app-" + i));
                n.put("name", a.optString("name", "").trim());
                n.put("exe", a.optString("exe", "").trim());
                n.put("processes", procs);
                n.put("direct_domains", normDomains(a.optJSONArray("direct_domains")));
                n.put("proxy_domains", normDomains(a.optJSONArray("proxy_domains")));
                out.put(n);
            } catch (Exception ignored) {
            }
        }
        return out;
    }

    // ------------------------------------------------------------------ 订阅解析（SSR）

    public static byte[] b64Loose(String s) {
        if (s == null) return null;
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (!Character.isWhitespace(c)) sb.append(c == '-' ? '+' : c == '_' ? '/' : c);
        }
        while (sb.length() % 4 != 0) sb.append('=');
        try {
            return Base64.decode(sb.toString(), Base64.DEFAULT);
        } catch (Exception e) {
            return null;
        }
    }

    private static String b64Text(String s) {
        byte[] b = b64Loose(s);
        return b == null ? null : new String(b, StandardCharsets.UTF_8);
    }

    public static Node parseSsrLink(String line) {
        if (line == null) return null;
        String t = line.trim();
        if (!t.startsWith("ssr://")) return null;
        String decoded = b64Text(t.substring(6));
        if (decoded == null) return null;
        String main = decoded;
        String query = "";
        int q = decoded.indexOf("/?");
        if (q >= 0) {
            main = decoded.substring(0, q);
            query = decoded.substring(q + 2);
        }
        String[] parts = main.split(":", 6);
        if (parts.length < 6) return null;
        Node n = new Node();
        n.server = parts[0].trim();
        try {
            n.port = Integer.parseInt(parts[1].trim());
        } catch (Exception e) {
            return null;
        }
        n.protocol = parts[2].trim();
        n.cipher = parts[3].trim();
        n.obfs = parts[4].trim();
        String pwd = b64Text(parts[5].trim());
        if (pwd == null) return null;
        n.password = pwd;
        // 公告占位节点
        if ("origin".equals(n.protocol) && "none".equals(n.cipher) && "plain".equals(n.obfs)) return null;

        String remarks = "";
        for (String kv : query.split("&")) {
            int eq = kv.indexOf('=');
            if (eq < 0) continue;
            String k = kv.substring(0, eq);
            String val = b64Text(kv.substring(eq + 1));
            if (val == null) val = "";
            if ("remarks".equals(k)) remarks = val;
            else if ("obfsparam".equals(k)) n.obfsParam = val;
            else if ("protoparam".equals(k)) n.protocolParam = val;
        }
        n.name = remarks.trim().isEmpty() ? (n.server + ":" + n.port) : remarks.trim();
        return n;
    }

    public static List<Node> parseSubscription(String raw) {
        if (raw == null) throw new IllegalArgumentException("订阅返回内容为空");
        String trimmed = raw.trim();
        if (trimmed.isEmpty()) throw new IllegalArgumentException("订阅返回内容为空");
        String text;
        if (trimmed.contains("://")) {
            text = trimmed;
        } else {
            text = b64Text(trimmed);
            if (text == null) throw new IllegalArgumentException("订阅内容无法解码");
        }
        List<Node> nodes = new ArrayList<>();
        for (String line : text.split("\\r?\\n")) {
            String l = line.trim();
            if (l.isEmpty() || l.startsWith("#")) continue;
            Node n = parseSsrLink(l);
            if (n == null) continue;
            String base = n.name;
            String name = base;
            int idx = 2;
            while (hasName(nodes, name)) {
                name = base + " (" + idx + ")";
                idx++;
            }
            n.name = name;
            nodes.add(n);
        }
        if (nodes.isEmpty()) throw new IllegalArgumentException("未在订阅中识别到 SSR 节点");
        return nodes;
    }

    private static boolean hasName(List<Node> nodes, String name) {
        for (Node n : nodes) if (n.name.equals(name)) return true;
        return false;
    }

    // ------------------------------------------------------------------ 配置生成

    public static String yq(String s) {
        if (s == null) s = "";
        String escaped = s.replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", " ").replace("\r", " ");
        return "\"" + escaped + "\"";
    }

    public static String urlEncode(String s) {
        try {
            return java.net.URLEncoder.encode(s, "UTF-8").replace("+", "%20");
        } catch (Exception e) {
            return s;
        }
    }

    private static class ProcRule {
        String process;
        List<String> direct = new ArrayList<>();
        List<String> proxy = new ArrayList<>();
    }

    private static void addUnique(List<String> list, String d) {
        if (!list.contains(d)) list.add(d);
    }

    private static List<String> strings(JSONArray arr) {
        List<String> out = new ArrayList<>();
        if (arr == null) return out;
        for (int i = 0; i < arr.length(); i++) out.add(arr.optString(i, ""));
        return out;
    }

    /**
     * 实际生效的模式（与桌面端 effective_mode 一致）：
     * "global" 全局应用忽略两份名单；settings.mode 只保存用户选择，白名单为空时按黑名单模式运行（空黑名单 = 不过滤，所有应用走 VPN）。
     */
    public static String effectiveMode(JSONObject s) {
        if (s == null) return "global";
        String mode = s.optString("mode", "global");
        if ("global".equals(mode)) return "global";
        JSONArray allow = s.optJSONArray("allow_apps");
        if ("blocklist".equals(mode) || allow == null || allow.length() == 0) {
            return "blocklist";
        }
        return "allowlist";
    }

    /**
     * 是否真的需要按进程反查（对齐 PC has_process_rules）：两份名单均为空、或全局应用模式下 buildRules 不会生成任何进程规则。
     */
    public static boolean hasProcessRules(JSONObject s) {
        if (s == null) return false;
        if ("global".equals(effectiveMode(s))) return false;
        return normApps(s.optJSONArray("allow_apps")).length() > 0
                || normApps(s.optJSONArray("block_apps")).length() > 0;
    }

    public static List<String> buildRules(JSONObject s) {
        List<String> rules = new ArrayList<>();
        rules.add("IP-CIDR,127.0.0.0/8,DIRECT,no-resolve");
        rules.add("IP-CIDR,10.0.0.0/8,DIRECT,no-resolve");
        rules.add("IP-CIDR,172.16.0.0/12,DIRECT,no-resolve");
        rules.add("IP-CIDR,192.168.0.0/16,DIRECT,no-resolve");
        rules.add("IP-CIDR,100.64.0.0/10,DIRECT,no-resolve");
        rules.add("IP-CIDR,169.254.0.0/16,DIRECT,no-resolve");
        rules.add("IP-CIDR,224.0.0.0/4,DIRECT,no-resolve");
        rules.add("IP-CIDR6,::1/128,DIRECT,no-resolve");
        rules.add("IP-CIDR6,fc00::/7,DIRECT,no-resolve");
        rules.add("IP-CIDR6,fe80::/10,DIRECT,no-resolve");
        rules.add("GEOSITE,private,DIRECT");

        String eff = effectiveMode(s);
        boolean global = "global".equals(eff);
        boolean block = "blocklist".equals(eff);
        // 全局应用忽略两份名单及应用内自定义规则，不生成任何进程规则
        JSONArray activeArr = global ? null : s.optJSONArray(block ? "block_apps" : "allow_apps");
        JSONArray inactiveArr = global ? null : s.optJSONArray(block ? "allow_apps" : "block_apps");
        JSONArray active = activeArr != null ? activeArr : new JSONArray();
        JSONArray inactive = inactiveArr != null ? inactiveArr : new JSONArray();

        List<ProcRule> procRules = new ArrayList<>();
        List<String> activeProcs = new ArrayList<>();
        for (int i = 0; i < active.length(); i++) {
            JSONObject a = active.optJSONObject(i);
            if (a == null) continue;
            for (String p : strings(a.optJSONArray("processes"))) {
                if (!containsIgnoreCase(activeProcs, p)) activeProcs.add(p);
            }
        }
        for (JSONArray list : new JSONArray[]{active, inactive}) {
            for (int i = 0; i < list.length(); i++) {
                JSONObject a = list.optJSONObject(i);
                if (a == null) continue;
                List<String> dd = strings(a.optJSONArray("direct_domains"));
                List<String> pd = strings(a.optJSONArray("proxy_domains"));
                for (String p : strings(a.optJSONArray("processes"))) {
                    ProcRule ex = null;
                    for (ProcRule r : procRules) {
                        if (r.process.equalsIgnoreCase(p)) {
                            ex = r;
                            break;
                        }
                    }
                    if (ex != null) {
                        for (String d : pd) addUnique(ex.proxy, d);
                        for (String d : dd) addUnique(ex.direct, d);
                    } else {
                        ProcRule r = new ProcRule();
                        r.process = p;
                        r.direct.addAll(dd);
                        r.proxy.addAll(pd);
                        procRules.add(r);
                    }
                }
            }
        }

        // 1) 应用内自定义规则（最高优先级）
        for (ProcRule pr : procRules) {
            for (String d : pr.proxy) {
                rules.add("AND,((PROCESS-NAME," + pr.process + "),(DOMAIN-SUFFIX," + d + ")),PROXY");
            }
            for (String d : pr.direct) {
                rules.add("AND,((PROCESS-NAME," + pr.process + "),(DOMAIN-SUFFIX," + d + ")),DIRECT");
            }
        }
        // 2) 黑名单内应用默认直连
        if (block) {
            for (String p : activeProcs) rules.add("PROCESS-NAME," + p + ",DIRECT");
        }
        // 3) 国内直连（全局规则）
        if (s.optBoolean("cn_direct", true)) {
            for (String d : strings(s.optJSONArray("global_direct_domains"))) {
                rules.add("DOMAIN-SUFFIX," + d + ",DIRECT");
            }
            rules.add("GEOSITE,cn,DIRECT");
            rules.add("GEOIP,CN,DIRECT,no-resolve");
        }
        // 4) 应用默认出口兜底（黑名单 / 全局应用均让所有应用走 VPN）
        if (block || global) {
            rules.add("MATCH,PROXY");
        } else {
            // Android 由 VpnService 的 addAllowedApplication 在系统层按 UID 过滤，进入 TUN 的只有白名单应用；
            // 兜底用 PROXY，避免进程名偶发解析失败时白名单流量漏成直连
            for (String p : activeProcs) rules.add("PROCESS-NAME," + p + ",PROXY");
            rules.add("MATCH,PROXY");
        }
        return rules;
    }

    private static boolean containsIgnoreCase(List<String> list, String v) {
        for (String x : list) if (x.equalsIgnoreCase(v)) return true;
        return false;
    }

    private static void appendProxies(StringBuilder out, List<Node> nodes) {
        out.append("proxies:\n");
        for (Node n : nodes) {
            out.append("  - name: ").append(yq(n.name)).append('\n')
                    .append("    type: ssr\n")
                    .append("    server: ").append(yq(n.server)).append('\n')
                    .append("    port: ").append(n.port).append('\n')
                    .append("    cipher: ").append(yq(n.cipher)).append('\n')
                    .append("    password: ").append(yq(n.password)).append('\n')
                    .append("    protocol: ").append(yq(n.protocol)).append('\n')
                    .append("    protocol-param: ").append(yq(n.protocolParam)).append('\n')
                    .append("    obfs: ").append(yq(n.obfs)).append('\n')
                    .append("    obfs-param: ").append(yq(n.obfsParam)).append('\n')
                    .append("    udp: false\n");
        }
        out.append('\n');
    }

    /** 完整运行配置（与桌面端 generate_config 对齐；TUN fd 由内核启动时注入） */
    public static String generateConfig(JSONObject s, List<Node> nodes) {
        StringBuilder out = new StringBuilder();
        String findProcessMode = hasProcessRules(s) ? "always" : "off";
        out.append("mixed-port: ").append(mixedPort()).append("\nallow-lan: false\nbind-address: 127.0.0.1\nmode: rule\nlog-level: warning\nipv6: false\nunified-delay: true\ntcp-concurrent: true\nfind-process-mode: ").append(findProcessMode).append("\ngeo-auto-update: false\nexternal-controller: ").append(CONTROLLER).append("\nsecret: ").append(yq(SECRET)).append("\n\n");
        out.append("profile:\n  store-selected: false\n  store-fake-ip: true\n\n");
        out.append("dns:\n  enable: true\n  listen: 127.0.0.1:").append(dnsPort()).append("\n  ipv6: false\n  enhanced-mode: fake-ip\n  fake-ip-range: 198.18.0.1/16\n  fake-ip-filter:\n    - \"*.lan\"\n    - \"*.local\"\n    - \"localhost.ptlogin2.qq.com\"\n    - \"+.msftconnecttest.com\"\n    - \"+.msftncsi.com\"\n    - \"time.*.com\"\n    - \"ntp.*.com\"\n    - \"+.pool.ntp.org\"\n  default-nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  proxy-server-nameserver:\n    - 223.5.5.5\n    - 119.29.29.29\n  nameserver-policy:\n    \"geosite:cn,private\":\n      - 223.5.5.5\n      - 119.29.29.29\n\n");
        out.append("sniffer:\n  enable: true\n  parse-pure-ip: false\n  override-destination: true\n  sniff:\n    HTTP:\n      ports: [80, 8080-8880]\n      override-destination: true\n    TLS:\n      ports: [443, 8443]\n    QUIC:\n      ports: [443, 8443]\n  skip-domain:\n    - \"Mijia Cloud\"\n\n");
        // Android：TUN 由 VpnService 建立后把 fd 交给内核，这里只写 mtu
        out.append("tun:\n  enable: false\n  auto-route: false\n  mtu: 1500\n\n");
        appendProxies(out, nodes);
        out.append("proxy-groups:\n  - name: \"PROXY\"\n    type: select\n    proxies:\n");
        String sel = s.optString("selected_node", "");
        for (Node n : nodes) {
            if (n.name.equals(sel)) out.append("      - ").append(yq(n.name)).append('\n');
        }
        for (Node n : nodes) {
            if (!n.name.equals(sel)) out.append("      - ").append(yq(n.name)).append('\n');
        }
        out.append('\n');
        out.append("rules:\n");
        for (String r : buildRules(s)) out.append("  - ").append(r).append('\n');
        return out.toString();
    }

    /** 测速用临时内核配置（不带 TUN，仅本地控制器） */
    public static String generateTestConfig(List<Node> nodes, int port) {
        StringBuilder out = new StringBuilder();
        out.append("mixed-port: 0\nallow-lan: false\nbind-address: 127.0.0.1\nmode: rule\nlog-level: silent\nipv6: false\nunified-delay: true\nexternal-controller: 127.0.0.1:").append(port).append("\nsecret: ").append(yq(SECRET)).append("\n\n");
        appendProxies(out, nodes);
        out.append("proxy-groups:\n  - name: \"PROXY\"\n    type: select\n    proxies:\n");
        for (Node n : nodes) out.append("      - ").append(yq(n.name)).append('\n');
        out.append("\nrules:\n  - MATCH,DIRECT\n");
        return out.toString();
    }
}