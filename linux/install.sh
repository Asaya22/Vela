#!/usr/bin/env bash
# Vela Linux CLI 安装脚本：给 mihomo 设置 TUN 所需权限，并把 vela 链接到 /usr/local/bin
# 用法：bash install.sh            （需要 sudo，会为 mihomo 设置 setcap 并建软链）
#       bash install.sh --no-link  （只设权限，不建软链）
set -euo pipefail

DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
MIHOMO="$DIR/mihomo"
VELA="$DIR/vela"

if [ ! -f "$MIHOMO" ]; then
    echo "找不到 $MIHOMO" >&2
    exit 1
fi

chmod +x "$VELA" "$MIHOMO"

SUDO=""
if [ "$(id -u)" -ne 0 ]; then
    SUDO="sudo"
fi

# TUN 需要 CAP_NET_ADMIN；CAP_NET_RAW 供内核内部探测使用
if $SUDO setcap cap_net_admin,cap_net_raw+ep "$MIHOMO"; then
    echo "已为 mihomo 设置 setcap（cap_net_admin,cap_net_raw）"
else
    echo "警告：setcap 失败（文件系统不支持 capabilities 或缺少 libcap2-bin）。" >&2
    echo "      可改用：sudo vela on / sudo vela off" >&2
fi

if [ "${1:-}" != "--no-link" ]; then
    $SUDO ln -sf "$VELA" /usr/local/bin/vela
    echo "已链接 /usr/local/bin/vela -> $VELA"
fi

echo
echo "接下来："
echo "  vela sub <https://订阅地址>   # 拉取节点"
echo "  vela on                      # 全局启动"
echo "  vela off                     # 全局关闭"