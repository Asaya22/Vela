package app.vela.android;

import android.app.PendingIntent;
import android.content.ComponentName;
import android.content.Intent;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.service.quicksettings.Tile;
import android.service.quicksettings.TileService;

import java.lang.ref.WeakReference;

/**
 * 快速设置磁贴：显示连接状态并一键开关 VPN。
 * 图标沿用桌面线条托盘图标的几何：未连接空心闪电 / 已连接实心闪电。
 */
public class VelaTileService extends TileService {

    private static WeakReference<VelaTileService> current = new WeakReference<>(null);
    private final Handler main = new Handler(Looper.getMainLooper());

    @Override
    public void onStartListening() {
        super.onStartListening();
        current = new WeakReference<>(this);
        refreshTile();
    }

    @Override
    public void onStopListening() {
        super.onStopListening();
        if (current.get() == this) current = new WeakReference<>(null);
    }

    @Override
    public void onDestroy() {
        if (current.get() == this) current = new WeakReference<>(null);
        super.onDestroy();
    }

    private void refreshTile() {
        Tile tile = getQsTile();
        if (tile == null) return;
        VelaCore core = VelaCore.get(this);
        boolean on = core.isRunning();
        tile.setState(on ? Tile.STATE_ACTIVE : Tile.STATE_INACTIVE);
        try {
            tile.setIcon(Icon.createWithResource(this, on ? R.drawable.ic_tile_on : R.drawable.ic_tile_off));
        } catch (Throwable ignored) {
        }
        tile.setLabel("Vela");
        if (Build.VERSION.SDK_INT >= 29) {
            String sub;
            if (on) {
                String node = core.getNodeName();
                sub = node == null || node.isEmpty() ? "已连接" : node;
            } else if ("正在连接…".equals(core.getMessage())) {
                sub = "连接中…";
            } else {
                sub = "未连接";
            }
            tile.setSubtitle(sub);
        }
        tile.updateTile();
    }

    /** VelaCore 状态变化时调用（主线程安全） */
    public static void requestRefresh(android.content.Context ctx) {
        try {
            TileService.requestListeningState(ctx, new ComponentName(ctx, VelaTileService.class));
        } catch (Throwable ignored) {
        }
        VelaTileService inst = current.get();
        if (inst != null) inst.refreshTile();
    }

    @Override
    public void onClick() {
        super.onClick();
        final VelaCore core = VelaCore.get(this);
        if (core.isRunning()) {
            core.disconnect();
            refreshTile();
            return;
        }
        final VelaTileService self = this;
        // connectVpn 可能访问本地控制器（保留内核直连时热切回代理），放到后台线程
        new Thread(new Runnable() {
            @Override
            public void run() {
                boolean needStart;
                try {
                    needStart = core.connectVpn();
                } catch (Exception e) {
                    // 没有节点等无法直接连接：打开 App 让用户处理
                    main.post(new Runnable() {
                        @Override
                        public void run() {
                            launchApp();
                        }
                    });
                    return;
                }
                if (!needStart) {
                    // 从「保留内核」直连状态热切回代理成功
                    main.post(new Runnable() {
                        @Override
                        public void run() {
                            refreshTile();
                        }
                    });
                    return;
                }
                if (android.net.VpnService.prepare(self) != null) {
                    // 还未授权 VPN：打开 App 触发系统授权弹窗并自动连接
                    main.post(new Runnable() {
                        @Override
                        public void run() {
                            launchApp();
                        }
                    });
                    return;
                }
                core.startVpnService(self);
                main.post(new Runnable() {
                    @Override
                    public void run() {
                        refreshTile();
                    }
                });
            }
        }).start();
    }

    private void launchApp() {
        Intent intent = new Intent(this, MainActivity.class);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        intent.putExtra("auto_connect", true);
        if (Build.VERSION.SDK_INT >= 34) {
            PendingIntent pi = PendingIntent.getActivity(this, 0, intent,
                    PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
            startActivityAndCollapse(pi);
        } else {
            startActivityAndCollapse(intent);
        }
    }
}