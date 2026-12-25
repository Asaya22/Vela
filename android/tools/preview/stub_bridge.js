/* 仅用于桌面 Edge 无头预览的 Android 桥模拟（不进入 APK） */
(function () {
  window.__VELA_ANDROID__ = true;
  var q = new URLSearchParams(location.search);
  var page = q.get('p') || 'home';
  var conn = q.get('conn') === '1';
  var themePref = q.get('theme') || 'dark';
  var sysTheme = q.get('sys') || 'dark';

  function pad(n) { return String(n).padStart(2, '0'); }
  var directDomains = [];
  for (var i = 0; i < 128; i++) directDomains.push('domain' + i + '.example.cn');

  var settings = {
    subscription_url: 'https://sub.example.com/vela?token=demo',
    selected_node: '日本 东京 01',
    mode: 'allowlist',
    allow_apps: [
      { id: 'a1', name: '微信', exe: 'com.tencent.mm', processes: [], direct_domains: ['weixin.qq.com', 'wx.qq.com'], proxy_domains: [] },
      { id: 'a2', name: 'Chrome', exe: 'com.android.chrome', processes: [], direct_domains: [], proxy_domains: ['google.com', 'youtube.com', 'github.com'] },
    ],
    block_apps: [],
    cn_direct: true,
    global_direct_domains: directDomains,
    auto_start: false,
    start_minimized: false,
    keep_on_disconnect: true,
    auto_update_subscription: true,
    theme: themePref,
    tray_icon: 'native',
  };
  var nodes = ['香港 01', '日本 东京 01', '新加坡 02', '美国 洛杉矶 03', '台湾 台北 01'];
  if (q.get('allow') === 'empty') {
    // 白名单为空：mode 仍保留 allowlist，实际按黑名单模式运行
    settings.mode = 'allowlist';
    settings.allow_apps = [];
  }
  var version = '0.3.2';

  var listeners = {};
  function emit(name, payload) {
    (listeners[name] || []).slice().forEach(function (cb) {
      try { cb({ payload: payload }); } catch (e) {}
    });
  }
  function resolveTheme(t) {
    if (t === 'light') return 'light';
    if (t === 'system') return sysTheme;
    return 'dark';
  }
  function state() {
    return {
      settings: JSON.parse(JSON.stringify(settings)),
      nodes: nodes.slice(),
      connected: conn,
      message: conn ? '已连接' : '未连接',
      version: version,
      data_dir: '/data/user/0/app.vela.android/files',
    };
  }
  var procs = [
    { name: '微信', path: 'com.tencent.mm' },
    { name: 'Chrome', path: 'com.android.chrome' },
    { name: '支付宝', path: 'com.eg.android.AlipayGphone' },
    { name: '高德地图', path: 'com.autonavi.minimap' },
    { name: '网易云音乐', path: 'com.netease.cloudmusic' },
    { name: '哔哩哔哩', path: 'tv.danmaku.bili' },
  ];
  function invoke(cmd, args) {
    args = args || {};
    return new Promise(function (resolve, reject) {
      setTimeout(function () {
        switch (cmd) {
          case 'get_theme': return resolve(resolveTheme(settings.theme));
          case 'get_system_theme': return resolve(sysTheme);
          case 'get_state': return resolve(state());
          case 'get_runtime_status': return resolve({ connected: conn, message: conn ? '已连接' : '未连接' });
          case 'get_main_expanded': return resolve(false);
          case 'take_main_action': return resolve(null);
          case 'tray_ready': return resolve(null);
          case 'save_settings':
            if (args.settings) {
              Object.assign(settings, JSON.parse(JSON.stringify(args.settings)));
              settings.auto_start = false; settings.start_minimized = false;
            }
            emit('theme_changed', resolveTheme(settings.theme));
            emit('tray_state_changed', {});
            return resolve(state());
          case 'select_node':
            settings.selected_node = args.name || '';
            return resolve(state());
          case 'list_processes': return resolve(procs.slice());
          case 'get_rules_preview':
            return resolve('# Vela 规则预览（Android · 数据取自设置）\n\n## 代理规则\n- 模式：国内直连\n- 公共直连域名：128 条\n\n## 应用规则（白名单）\n- 微信（com.tencent.mm）：直连 2 · 代理 0\n- Chrome（com.android.chrome）：直连 0 · 代理 3\n\n（真实分流配置将在内核接入后替换为完整规则）');
          case 'reset_public_domains': return resolve(state());
          case 'test_delay': return resolve(42);
          case 'test_all_delay': return resolve({ '香港 01': 88, '日本 东京 01': 45, '新加坡 02': 66, '美国 134': 0 });
          case 'connect_vpn': return reject(new Error('Android 内核尚未接入（下一阶段）'));
          case 'disconnect_vpn': return resolve(state());
          case 'check_update':
            if (q.get('update') === '1') {
              return resolve({
                current: version,
                latest: '0.3.3',
                tag: 'android-v0.3.3',
                name: 'Vela-Android-v0.3.3.apk',
                url: 'https://github.com/Asaya22/Vela/releases/download/android-v0.3.3/Vela-Android-v0.3.3.apk',
                size: 57000000,
                digest: '',
              });
            }
            return resolve(null);
          case 'apply_update': return resolve(null);
          default: return resolve(null);
        }
      }, 8);
    });
  }
  function listen(name, cb) {
    (listeners[name] = listeners[name] || []).push(cb);
    return Promise.resolve(function () {});
  }
  window.__TAURI__ = { core: { invoke: invoke }, event: { listen: listen } };
  window.__velaHandleBack = function () { return false; };

  // 说明浮层点按切换（与 android/web/bridge.js 的 setupTipRows 保持一致）
  function closeAllTips() {
    Array.prototype.forEach.call(document.querySelectorAll('.tip-row.tip-open'), function (r) {
      r.classList.remove('tip-open');
    });
  }
  function setupTipRows(root) {
    var rows = (root || document).querySelectorAll('.tip-row');
    Array.prototype.forEach.call(rows, function (row) {
      if (row.getAttribute('data-tip-bound') === '1') return;
      row.setAttribute('data-tip-bound', '1');
      var title = row.querySelector('.row-title');
      if (title && !title.querySelector('.row-info')) {
        var info = document.createElement('span');
        info.className = 'row-info';
        info.setAttribute('aria-hidden', 'true');
        info.textContent = 'ⓘ';
        title.appendChild(info);
      }
      row.addEventListener('click', function (ev) {
        var t = ev.target;
        if (t && t.closest && t.closest('.switch, input, label, button, .lock-chip')) return;
        var wasOpen = row.classList.contains('tip-open');
        closeAllTips();
        if (!wasOpen) row.classList.add('tip-open');
        ev.stopPropagation();
      });
    });
  }
  document.addEventListener('click', function (ev) {
    if (ev.target && ev.target.closest && ev.target.closest('.tip-row')) return;
    closeAllTips();
  });

  // 与 android/web/bridge.js 的 setupAndroidSettings 保持一致：右上角设置按钮 + Android 专属设置卡片
  function setupAndroidSettings() {
    var titlebar = document.querySelector('.titlebar');
    var tabSettings = document.querySelector('.tab[data-page="settings"]');
    if (titlebar && tabSettings) {
      var gear = document.createElement('button');
      gear.id = 'btnAndroidSettings';
      gear.type = 'button';
      gear.className = 'win-btn';
      gear.title = '设置';
      gear.setAttribute('aria-label', '设置');
      gear.innerHTML =
        '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3.2"/><path d="M19.4 15a1.7 1.7 0 0 0 .34 1.87l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.7 1.7 0 0 0-1.87-.34 1.7 1.7 0 0 0-1 1.55V21a2 2 0 1 1-4 0v-.09a1.7 1.7 0 0 0-1.1-1.55 1.7 1.7 0 0 0-1.88.34l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.7 1.7 0 0 0 .34-1.87 1.7 1.7 0 0 0-1.55-1H3a2 2 0 1 1 0-4h.09a1.7 1.7 0 0 0 1.55-1.1 1.7 1.7 0 0 0-.34-1.88l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.7 1.7 0 0 0 1.87.34H9a1.7 1.7 0 0 0 1-1.55V3a2 2 0 1 1 4 0v.09a1.7 1.7 0 0 0 1 1.55 1.7 1.7 0 0 0 1.88-.34l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.7 1.7 0 0 0-.34 1.87V9a1.7 1.7 0 0 0 1.55 1H21a2 2 0 1 1 0 4h-.09a1.7 1.7 0 0 0-1.51 1z"/></svg>';
      titlebar.appendChild(gear);
      gear.addEventListener('click', function () {
        // 设置页已打开时再点齿轮 = 收起设置回到首页；否则打开设置页
        if (tabSettings.classList.contains('active')) {
          var home = document.querySelector('.tab[data-page="home"]');
          if (home) home.click();
        } else {
          tabSettings.click();
        }
      });
      var sync = function () { gear.classList.toggle('active', tabSettings.classList.contains('active')); };
      try {
        new MutationObserver(sync).observe(tabSettings, { attributes: true, attributeFilter: ['class'] });
      } catch (e) {}
      sync();
    }
    var pageSettings = document.getElementById('page-settings');
    if (!pageSettings) return;
    var card = document.createElement('div');
    card.className = 'card form-card';
    card.id = 'androidExtraCard';
    card.innerHTML =
      '<div class="set-row tip-row" id="androidKeepRow">' +
        '<div class="row-main">' +
          '<div class="row-title">保留内核模式</div>' +
          '<div class="row-desc" id="androidKeepDesc">内核不随VPN退出，直播等直连连接不中断。</div>' +
        '</div>' +
        '<label class="switch"><input type="checkbox" id="swAndroidKeep" /><span></span></label>' +
        '<div class="row-tip" id="androidKeepTip">开启：断开后内核与 TUN 保留并转为直连，直播、下载等连接不中断；重连直接切回代理，不重启内核。空闲 5 分钟无持续大流量（≥32 KB/s）时内核自动退出。<br />关闭：断开即关闭内核，所有连接中断。</div>' +
      '</div>' +
      '<div class="set-divider"></div>' +
      '<div class="set-row">' +
        '<div class="row-main">' +
          '<div class="row-title">自动更新订阅</div>' +
          '<div class="row-desc" id="androidAutoUpdateDesc">启动 Vela 时后台更新订阅，有变化才提示。</div>' +
        '</div>' +
        '<label class="switch"><input type="checkbox" id="swAndroidAutoUpdate" /><span></span></label>' +
      '</div>';
    var updateBtn = pageSettings.querySelector('#btnCheckUpdate');
    if (updateBtn && updateBtn.parentNode === pageSettings) pageSettings.insertBefore(card, updateBtn);
    else pageSettings.appendChild(card);
    setupTipRows(pageSettings);
    var swKeep = document.getElementById('swAndroidKeep');
    var swAuto = document.getElementById('swAndroidAutoUpdate');
    var keepDesc = document.getElementById('androidKeepDesc');
    function paintKeepDesc() {
      if (keepDesc) keepDesc.textContent = swKeep.checked ? '内核不随VPN退出，直播等直连连接不中断。' : '内核随VPN断开退出。';
    }
    function refresh() {
      invoke('get_state').then(function (st) {
        if (!st || !st.settings) return;
        swKeep.checked = st.settings.keep_on_disconnect !== false;
        swAuto.checked = st.settings.auto_update_subscription !== false;
        paintKeepDesc();
      }).catch(function () {});
    }
    function saveSetting(key, value) {
      return invoke('get_state').then(function (st) {
        var s = (st && st.settings) || {};
        s[key] = value;
        return invoke('save_settings', { settings: s });
      });
    }
    swKeep.addEventListener('change', function () {
      var want = swKeep.checked;
      paintKeepDesc();
      saveSetting('keep_on_disconnect', want).catch(function () { swKeep.checked = !want; paintKeepDesc(); });
    });
    swAuto.addEventListener('change', function () {
      var want = swAuto.checked;
      saveSetting('auto_update_subscription', want).catch(function () { swAuto.checked = !want; });
    });
    listen('tray_state_changed', function () { refresh(); });
    refresh();
  }

  document.addEventListener('DOMContentLoaded', function () {
    document.body.classList.add('android');
    document.body.classList.remove('compact', 'pre-expand');
    var themeDesc = document.getElementById('themeDesc');
    if (themeDesc) themeDesc.textContent = '深色 / 浅色，或跟随系统自动切换';
    var aboutCore = document.getElementById('aboutCore');
    if (aboutCore) aboutCore.textContent = 'mihomo · VpnService TUN';
    var aboutPerm = document.getElementById('aboutPerm');
    if (aboutPerm) aboutPerm.textContent = '系统 VPN';
    var search = document.getElementById('procSearch');
    if (search) search.placeholder = '搜索应用名';
    setupAndroidSettings();
    setupTipRows(document);
    setTimeout(function () {
      if (page !== 'home') {
        var tab = document.querySelector('.tab[data-page="' + page + '"]');
        if (tab) tab.click();
      }
      if (q.get('modal') === 'add') {
        var add = document.getElementById('btnAddApp');
        if (add) add.click();
      }
      if (q.get('tip')) {
        setTimeout(function () {
          var row = document.getElementById(q.get('tip'));
          if (row) row.click();
        }, 500);
      }
      if (q.get('update') === '1') {
        setTimeout(function () {
          var b = document.getElementById('btnCheckUpdate');
          if (b) b.click();
        }, 500);
      }
    }, 260);
  });
})();