package app.vela.android;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.webkit.ValueCallback;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import org.json.JSONObject;

/**
 * 单 Activity 外壳：全屏 WebView 承载 Vela 前端（src/index.html + style.css + app.js
 * 叠加 android/web/mobile.css 与 bridge.js），VelaBridge 提供 __TAURI__ 兼容层；
 * 同时负责 VPN 授权弹窗、通知权限与「自动连接」Intent。
 */
public class MainActivity extends Activity implements VelaBridge.Host {

    public static final int REQ_VPN = 1001;
    private static final int REQ_NOTIF = 1002;

    private static final int BG_DARK = Color.rgb(0x0B, 0x0D, 0x12);
    private static final int BG_LIGHT = Color.rgb(0xEE, 0xF1, 0xF8);

    private WebView webView;
    private VelaBridge bridge;
    private VelaCore core;
    private int statusBarInset = 0;

    @SuppressLint("SetJavaScriptEnabled")
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);

        core = VelaCore.get(this);
        bridge = new VelaBridge(this, this);
        String theme = bridge.currentResolvedTheme();

        webView = new WebView(this);
        webView.setLayoutParams(new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        webView.setBackgroundColor(colorForTheme(theme));
        webView.setOverScrollMode(View.OVER_SCROLL_NEVER);
        webView.setLongClickable(false);
        webView.setOnLongClickListener(new View.OnLongClickListener() {
            @Override
            public boolean onLongClick(View v) {
                return true;
            }
        });

        WebSettings ws = webView.getSettings();
        ws.setJavaScriptEnabled(true);
        ws.setDomStorageEnabled(true);
        ws.setAllowFileAccess(true);
        ws.setAllowContentAccess(false);
        ws.setSupportZoom(false);
        ws.setBuiltInZoomControls(false);
        ws.setDisplayZoomControls(false);
        ws.setTextZoom(100);
        ws.setMediaPlaybackRequiresUserGesture(true);
        ws.setLoadWithOverviewMode(false);
        ws.setUseWideViewPort(true);

        WebView.setWebContentsDebuggingEnabled(true);
        webView.addJavascriptInterface(bridge, "AndroidNative");
        webView.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri uri = request.getUrl();
                String scheme = uri.getScheme();
                if ("file".equals(scheme)) return false;
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, uri));
                } catch (ActivityNotFoundException ignored) {
                }
                return true;
            }

            @Override
            public void onPageStarted(WebView view, String url, android.graphics.Bitmap favicon) {
                pushStatusInset();
            }

            @Override
            public void onPageFinished(WebView view, String url) {
                pushStatusInset();
            }
        });

        setContentView(webView);
        // 页面铺到状态栏下方：用页面自身的底色（含浅色模式的渐变）连续覆盖顶部，标题栏由 CSS 的 --sat 顶下去
        webView.setOnApplyWindowInsetsListener(new View.OnApplyWindowInsetsListener() {
            @Override
            public WindowInsets onApplyWindowInsets(View v, WindowInsets insets) {
                int top = insets.getSystemWindowInsetTop();
                if (top != statusBarInset) {
                    statusBarInset = top;
                    pushStatusInset();
                }
                return insets;
            }
        });
        applySystemBars(theme);
        webView.loadUrl("file:///android_asset/web/index.html");

        requestNotificationPermissionIfNeeded();
        handleAutoConnect(getIntent());
    }

    private void requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, REQ_NOTIF);
        }
    }

    private void handleAutoConnect(Intent intent) {
        if (intent == null || !intent.getBooleanExtra("auto_connect", false)) return;
        intent.removeExtra("auto_connect");
        final MainActivity self = this;
        new Thread(new Runnable() {
            @Override
            public void run() {
                boolean needStart;
                try {
                    needStart = VelaCore.get(self).connectVpn();
                } catch (Exception e) {
                    final String msg = e.getMessage() == null || e.getMessage().isEmpty() ? e.toString() : e.getMessage();
                    runOnUiThread(new Runnable() {
                        @Override
                        public void run() {
                            VelaCore.get(self).failConnect(msg);
                        }
                    });
                    return;
                }
                if (!needStart) return; // 已从保留内核状态热切回代理
                runOnUiThread(new Runnable() {
                    @Override
                    public void run() {
                        VelaCore.get(self).beginConnectUi(self);
                    }
                });
            }
        }).start();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleAutoConnect(intent);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_VPN) {
            if (resultCode == RESULT_OK) {
                core.startVpnService(this);
            } else {
                core.failConnect("未授权 VPN");
            }
        }
    }

    private static int colorForTheme(String theme) {
        return "light".equals(theme) ? BG_LIGHT : BG_DARK;
    }

    private void applySystemBars(String theme) {
        boolean light = "light".equals(theme);
        int bg = colorForTheme(theme);
        // 状态栏透明 + 内容延伸到状态栏下方：页面底色（浅色模式的淡蓝紫渐变）一直铺到屏幕顶部，
        // 不再出现「状态栏纯色 vs 页面渐变」的分缝；底部导航栏保持底色。
        getWindow().setStatusBarColor(Color.TRANSPARENT);
        getWindow().setNavigationBarColor(bg);
        View decor = getWindow().getDecorView();
        int flags = decor.getSystemUiVisibility();
        flags |= View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN;
        int lightFlags = View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
        if (light) flags |= lightFlags;
        else flags &= ~lightFlags;
        decor.setSystemUiVisibility(flags);
        if (webView != null) webView.setBackgroundColor(bg);
        pushStatusInset();
    }

    /** 把状态栏高度下发给页面（CSS 变量 --sat），由 mobile.css 给 #app 加 padding-top */
    private void pushStatusInset() {
        if (webView == null) return;
        int px = statusBarInset;
        if (px <= 0) {
            int resId = getResources().getIdentifier("status_bar_height", "dimen", "android");
            if (resId > 0) px = getResources().getDimensionPixelSize(resId);
        }
        // 页面里的 px 是 CSS px（= dp），原生拿到的是物理像素，要除以屏幕密度再传
        float density = getResources().getDisplayMetrics().density;
        if (density <= 0) density = 1f;
        final String sat = String.format(java.util.Locale.US, "%.2fpx", px / density);
        webView.evaluateJavascript(
                "(function(){var d=document.documentElement;if(d)d.style.setProperty('--sat','" + sat + "');})()",
                null);
    }

    // ------------------------------------------------------------------ Host 回调

    @Override
    public void resolve(final String id, final String json) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (webView == null) return;
                String script = "window.__velaResolve && window.__velaResolve("
                        + JSONObject.quote(id) + "," + JSONObject.quote(json) + ")";
                webView.evaluateJavascript(script, null);
            }
        });
    }

    @Override
    public void emit(final String name, final String payloadJson) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (webView == null) return;
                String script = "window.__velaEmit && window.__velaEmit("
                        + JSONObject.quote(name) + "," + JSONObject.quote(payloadJson) + ")";
                webView.evaluateJavascript(script, null);
            }
        });
    }

    @Override
    public void onResolvedTheme(final String theme) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                applySystemBars(theme);
            }
        });
    }

    @Override
    public void onStateChanged() {
        VelaTileService.requestRefresh(this);
    }

    @Override
    public void requestConnect() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                VelaCore.get(MainActivity.this).beginConnectUi(MainActivity.this);
            }
        });
    }

    @Override
    public void requestDisconnect() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                VelaCore.get(MainActivity.this).disconnect();
            }
        });
    }

    // ------------------------------------------------------------------ 生命周期

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        // 系统深浅色切换时通知前端（仅「跟随系统」会生效），直接传新配置避免读到旧 resources 配置
        bridge.onSystemUiModeChanged(newConfig);
    }

    @Override
    public void onBackPressed() {
        if (webView == null) {
            super.onBackPressed();
            return;
        }
        webView.evaluateJavascript(
                "(window.__velaHandleBack && window.__velaHandleBack()) ? 1 : 0",
                new ValueCallback<String>() {
                    @Override
                    public void onReceiveValue(String value) {
                        if (!"1".equals(value)) {
                            // 已在首页且无弹层：退到后台，不销毁进程（VPN 服务保持连接）
                            moveTaskToBack(true);
                        }
                    }
                });
    }

    @Override
    protected void onDestroy() {
        if (webView != null) {
            webView.removeJavascriptInterface("AndroidNative");
            webView.destroy();
            webView = null;
        }
        super.onDestroy();
    }
}