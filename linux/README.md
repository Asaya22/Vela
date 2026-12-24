# Vela Linux CLI

Linux 版只保留最核心的能力：**一条命令全局启动 VPN，一条命令全局关闭**，用来给命令行拉 GitHub 等资源。没有 GUI、没有托盘、没有内核保活、没有应用分流 / 国内直连、没有测速、没有自动更新。

## 文件

| 文件 | 说明 |
| --- | --- |
| `vela` | 命令行脚本（Python 3 标准库，无第三方依赖） |
| `mihomo` | 内核（mihomo Linux amd64，官方 release） |
| `install.sh` | 安装：给 `mihomo` 设 `setcap cap_net_admin,cap_net_raw`（TUN 权限），软链 `vela` 到 `/usr/local/bin` |

## 安装

```bash
tar -xzf Vela-linux-x64.tar.gz
cd Vela-linux
bash install.sh
```

`install.sh` 会要求 sudo（只为设置 `setcap` 和建软链）。之后日常使用**不需要 root**。

也可以不设 setcap，直接用 `sudo vela on` / `sudo vela off`（数据目录会变成 root 的 `~/.config/vela`，不推荐混用）。

## 使用

```bash
vela sub https://你的订阅地址   # 保存订阅并拉取节点（只接受 https://）
vela nodes                     # 查看节点列表（带 * 是当前选中）
vela on                        # 全局启动（默认用上次选中的节点）
vela on 12                     # 按序号选节点启动
vela on "节点名称"              # 按名称选节点启动
vela status                    # 查看是否已连接
vela off                       # 全局关闭：直接结束内核，TUN 随即撤掉
vela sub                       # 不带地址：重新拉取已保存的订阅
```

- 启动后是**全局 TUN**：全部流量（含 DNS）走代理，规则只有 `MATCH,PROXY`。
- 执行 `vela off` 就是结束 mihomo 进程，没有内核保活。
- 数据保存在 `~/.config/vela/`：`settings.json`（订阅地址、选中节点）、`nodes.json`、`config.yaml`、`core.log`、`state.json`。
- 可直接复用 Windows 版 `%APPDATA%\Vela\settings.json` 里的 `subscription_url` / `selected_node` 字段（拷过来即可）。

## 依赖

- Ubuntu（X11/Wayland 均可，仅命令行）、x86_64
- `python3`、`curl`（Ubuntu 默认自带）
- TUN：`mihomo` 有 `CAP_NET_ADMIN`（`install.sh` 已处理）；内核模块 `tun` 系统默认加载

## 排错

- `cat ~/.config/vela/core.log` 看内核日志。
- 日志含 `operation not permitted`：重新执行 `bash install.sh`，或临时 `sudo vela on`。
- 连接后某个域名不通：先 `vela off` 再 `vela on`（新订阅的节点需要重启内核生效）。
- 与其他 TUN 代理（Clash 等）冲突：同一时间只能开一个。