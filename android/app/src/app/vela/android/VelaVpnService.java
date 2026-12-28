package app.vela.android;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Intent;
import android.net.VpnService;
import android.os.Build;

import org.json.JSONObject;

import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * VpnService 外壳：建立 TUN 接口并把 fd 交给 VelaCore（mihomo 内核），
 * 同时负责常驻通知（连接状态 / 节点 / 实时速率 / 断开按钮）。
 */
public class VelaVpnService extends VpnService implements VelaCore.Listener {

    public static final String ACTION_START = "app.vela.android.action.START";
    public static final String ACTION_STOP = "app.vela.android.action.STOP";
    private static final String CHANNEL_ID = "vela_vpn";
    private static final int NOTIF_ID = 1001;

    /** 当前活跃的服务实例（避免旧实例的 onDestroy 误杀新启动的内核） */
    private static volatile VelaVpnService current;

    private ExecutorService worker = Executors.newSingleThreadExecutor();
    private VelaCore core;
    private boolean foreground = false;
    private int tick = 0;

    /** 当前活跃的服务实例（连接中热重建 TUN 时由 VelaCore 取用）；服务不在时为 null */
    public static VelaVpnService active() {
        return current;
    }

    /** 给 VelaCore 创建 VPN 构建器（Builder 是 VpnService 的内部类，只能在子类里 new） */
    public Builder velaCreateBuilder() {
        return new Builder();
    }

    @Override
    public void onCreate() {
        super.onCreate();
        current = this;
        core = VelaCore.get(this);
        core.addListener(this);
        createChannel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        current = this;
        String action = intent == null ? null : intent.getAction();
        if (ACTION_STOP.equals(action)) {
            core.stopFromNotification();
            return START_NOT_STICKY;
        }
        if (worker == null || worker.isShutdown()) worker = Executors.newSingleThreadExecutor();
        startForegroundSafe();
        if (!core.isRunning()) {
            worker.execute(new Runnable() {
                @Override
                public void run() {
                    core.startInService(VelaVpnService.this);
                }
            });
        }
        return START_STICKY;
    }

    private void startForegroundSafe() {
        try {
            Notification n = buildNotification("Vela", core.isRunning() ? "已连接" : "正在连接…");
            startForeground(NOTIF_ID, n);
            foreground = true;
        } catch (Throwable ignored) {
        }
    }

    @Override
    public void onRevoke() {
        // 用户在系统设置或其他 VPN 应用抢占时断开：内核已无 TUN，直接硬停
        core.forceStop();
        stopSelf();
        super.onRevoke();
    }

    @Override
    public void onDestroy() {
        final boolean isCurrent = (current == this);
        if (isCurrent) current = null;
        if (core != null) {
            core.removeListener(this);
            if (isCurrent) core.onServiceStopped();
        }
        if (foreground) {
            try {
                stopForeground(STOP_FOREGROUND_REMOVE);
            } catch (Throwable ignored) {
            }
            foreground = false;
        }
        if (worker != null) worker.shutdown();
        super.onDestroy();
    }

    // ------------------------------------------------------------------ 通知

    private void createChannel() {
        NotificationChannel ch = new NotificationChannel(CHANNEL_ID, "Vela 连接状态", NotificationManager.IMPORTANCE_LOW);
        ch.setShowBadge(false);
        ch.setSound(null, null);
        ch.enableVibration(false);
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (nm != null) nm.createNotificationChannel(ch);
    }

    private Notification buildNotification(String title, String text) {
        Intent open = new Intent(this, MainActivity.class);
        open.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        int piFlags = PendingIntent.FLAG_UPDATE_CURRENT | (Build.VERSION.SDK_INT >= 23 ? PendingIntent.FLAG_IMMUTABLE : 0);
        PendingIntent content = PendingIntent.getActivity(this, 0, open, piFlags);
        PendingIntent stop = PendingIntent.getService(this, 1,
                new Intent(this, VelaVpnService.class).setAction(ACTION_STOP), piFlags);
        Notification.Builder b = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_notification)
                .setContentTitle(title)
                .setContentText(text)
                .setContentIntent(content)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .addAction(new Notification.Action.Builder(0, "断开", stop).build());
        return b.build();
    }

    private static String fmtRate(long bytesPerSec) {
        if (bytesPerSec < 1024) return bytesPerSec + " B/s";
        if (bytesPerSec < 1024 * 1024) return String.format(Locale.US, "%.1f KB/s", bytesPerSec / 1024.0);
        return String.format(Locale.US, "%.2f MB/s", bytesPerSec / 1048576.0);
    }

    private void notifyState(String title, String text) {
        if (!foreground) return;
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        if (nm != null) nm.notify(NOTIF_ID, buildNotification(title, text));
    }

    // ------------------------------------------------------------------ VelaCore.Listener

    @Override
    public void onTrayState(JSONObject snap) {
        if (snap == null || !snap.optBoolean("connected", false)) return;
        tick++;
        if (tick % 3 != 0) return;
        String node = snap.optString("node", "");
        String text = "↑ " + fmtRate(snap.optLong("up_rate", 0)) + "   ↓ " + fmtRate(snap.optLong("down_rate", 0));
        notifyState(node.isEmpty() ? "Vela 已连接" : ("Vela · " + node), text);
    }

    @Override
    public void onTrayStateChanged() {
        if (!foreground) return;
        if (core != null && core.isRunning()) {
            String node = core.getNodeName();
            notifyState(node.isEmpty() ? "Vela 已连接" : ("Vela · " + node), core.getMessage());
        } else if (core != null && core.isKeepAlive()) {
            notifyState("Vela · 未连接", "保留内核 · 直连模式");
        } else if (core != null && core.getMessage().startsWith("连接失败")) {
            notifyState("Vela", core.getMessage());
        }
    }
}