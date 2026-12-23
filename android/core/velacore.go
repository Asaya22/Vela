package velacore

import (
	"errors"
	"net/netip"
	"strconv"
	"strings"
	"sync"

	"github.com/metacubex/mihomo/component/process"
	"github.com/metacubex/mihomo/constant"
	"github.com/metacubex/mihomo/hub"
	"github.com/metacubex/mihomo/hub/executor"
	"github.com/metacubex/mihomo/hub/route"
	LC "github.com/metacubex/mihomo/listener/config"
	"github.com/metacubex/mihomo/listener/sing_tun"
	"github.com/metacubex/mihomo/log"
	"github.com/metacubex/mihomo/tunnel"
	"github.com/metacubex/mihomo/tunnel/statistic"
)

var (
	mu      sync.Mutex
	tun     *sing_tun.Listener
	running bool

	pkgMu   sync.RWMutex
	uidPkgs = map[uint32]string{}

	resolverMu  sync.RWMutex
	uidResolver UidResolver
)

// UidResolver is implemented on the Java side with ConnectivityManager.getConnectionOwnerUid.
// In cmfa mode mihomo never fills metadata.Uid, so the resolver must map the 5-tuple to a UID.
type UidResolver interface {
	ResolveUid(network string, srcIP string, srcPort int, dstIP string, dstPort int) int
}

// SetUidResolver registers the Java-side UID lookup callback.
func SetUidResolver(r UidResolver) {
	resolverMu.Lock()
	uidResolver = r
	resolverMu.Unlock()
}

// SetUidPackages registers a "uid:packageName" line map from Android PackageManager.
// The core is built with the cmfa tag (so sing-tun never reads /data/system/packages.xml);
// this map is used to resolve PROCESS-NAME rules on Android.
func SetUidPackages(data string) {
	m := make(map[uint32]string)
	for _, line := range strings.Split(data, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		i := strings.IndexByte(line, ':')
		if i <= 0 {
			continue
		}
		uid, err := strconv.ParseUint(strings.TrimSpace(line[:i]), 10, 32)
		if err != nil {
			continue
		}
		pkg := strings.TrimSpace(line[i+1:])
		if pkg != "" {
			m[uint32(uid)] = pkg
		}
	}
	pkgMu.Lock()
	uidPkgs = m
	pkgMu.Unlock()
}

// resolvePackageName resolves a connection's Android package name by UID.
func resolvePackageName(metadata *constant.Metadata) (string, error) {
	if metadata == nil {
		return "", errors.New("nil metadata")
	}
	uid := metadata.Uid
	if uid == 0 {
		resolverMu.RLock()
		r := uidResolver
		resolverMu.RUnlock()
		if r != nil && metadata.SrcIP.IsValid() {
			// fake-ip 模式下 DstIP 为空，原始连接目标是 fake-ip 的 InIP/InPort
			dstIP := metadata.DstIP
			if !dstIP.IsValid() {
				dstIP = metadata.InIP
			}
			dstPort := int(metadata.DstPort)
			if dstPort == 0 {
				dstPort = int(metadata.InPort)
			}
			if dstIP.IsValid() {
				if u := r.ResolveUid(metadata.NetWork.String(), metadata.SrcIP.String(), int(metadata.SrcPort), dstIP.String(), dstPort); u > 0 {
					uid = uint32(u)
				}
			}
		}
	}
	if uid == 0 {
		u, _, err := process.FindProcessName(metadata.NetWork.String(), metadata.SrcIP, int(metadata.SrcPort))
		if err == nil {
			uid = u
		}
	}
	if uid == 0 {
		return "", errors.New("package not found")
	}
	pkgMu.RLock()
	pkg, ok := uidPkgs[uid]
	pkgMu.RUnlock()
	if !ok {
		return "", errors.New("package not found")
	}
	return pkg, nil
}

func init() {
	process.DefaultPackageNameResolver = resolvePackageName
}

// Version returns the mihomo core version.
func Version() string {
	return constant.Version
}

// StartTun loads the config and hands the VpnService TUN fd to sing-tun.
func StartTun(configPath string, home string, fd int) error {
	mu.Lock()
	defer mu.Unlock()
	if running {
		return errors.New("内核已在运行")
	}
	constant.SetHomeDir(home)
	log.SetLevel(log.WARNING)
	cfg, err := executor.ParseWithPath(configPath)
	if err != nil {
		return err
	}
	// hub.ApplyConfig also starts the external controller (executor.ApplyConfig does not).
	hub.ApplyConfig(cfg)
	options := LC.Tun{
		Enable:              true,
		Device:              sing_tun.InterfaceName,
		Stack:               constant.StackTypeMapping["gvisor"],
		DNSHijack:           []string{"172.19.0.2:53"},
		AutoRoute:           false,
		AutoDetectInterface: false,
		Inet4Address:        []netip.Prefix{netip.MustParsePrefix("172.19.0.1/30")},
		MTU:                 1500,
		FileDescriptor:      fd,
	}
	l, err := sing_tun.New(options, tunnel.Tunnel)
	if err != nil {
		executor.Shutdown()
		return err
	}
	tun = l
	running = true
	return nil
}

// StartTest starts a controller-only core used for node delay tests while disconnected.
func StartTest(configPath string, home string) error {
	mu.Lock()
	defer mu.Unlock()
	if running {
		return errors.New("内核已在运行")
	}
	constant.SetHomeDir(home)
	log.SetLevel(log.WARNING)
	cfg, err := executor.ParseWithPath(configPath)
	if err != nil {
		return err
	}
	// hub.ApplyConfig also starts the external controller used for delay tests.
	hub.ApplyConfig(cfg)
	running = true
	return nil
}

// Stop closes the TUN listener and releases core resources.
func Stop() {
	mu.Lock()
	defer mu.Unlock()
	if !running {
		return
	}
	if tun != nil {
		_ = tun.Close()
		tun = nil
	}
	executor.Shutdown()
	// Close the external controller listener started by hub.ApplyConfig.
	route.ReCreateServer(&route.Config{})
	running = false
}

// SetMode switches the tunnel mode: "rule", "direct" or "global".
// The cmfa (embed) build disables PATCH /configs on the controller, so mode
// switches (keep-core soft disconnect / reconnect) are done in-process here.
func SetMode(mode string) {
	switch mode {
	case "direct":
		tunnel.SetMode(tunnel.Direct)
	case "global":
		tunnel.SetMode(tunnel.Global)
	default:
		tunnel.SetMode(tunnel.Rule)
	}
}

// Mode returns the current tunnel mode string ("rule", "direct" or "global").
func Mode() string {
	return tunnel.Mode().String()
}

func UpNow() int64 {
	up, _ := statistic.DefaultManager.Now()
	return up
}

func DownNow() int64 {
	_, down := statistic.DefaultManager.Now()
	return down
}

func UpTotal() int64 {
	up, _ := statistic.DefaultManager.Total()
	return up
}

func DownTotal() int64 {
	_, down := statistic.DefaultManager.Total()
	return down
}