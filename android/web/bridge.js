/* ============================================================
   Vela Android JS 桥：在 WebView 里模拟桌面版的 window.__TAURI__
   - invoke(cmd, args) -> Promise（经 AndroidNative.invoke 异步回调）
   - listen(name, cb)  <- AndroidNative 通过 window.__velaEmit 派发
   - 同时处理 Android 专属的 UI 文案与返回键逻辑
   ============================================================ */
(function () {
  window.__VELA_ANDROID__ = true;

  var pending = {};
  var seq = 0;
  var listeners = {};

  function invoke(cmd, args) {
    return new Promise(function (resolve, reject) {
      var id = String(++seq);
      pending[id] = { resolve: resolve, reject: reject };
      try {
        var payload = JSON.stringify(args == null ? {} : args);
        AndroidNative.invoke(id, String(cmd), payload);
      } catch (e) {
        delete pending[id];
        reject(e);
      }
    });
  }

  window.__velaResolve = function (id, payloadJson) {
    var p = pending[String(id)];
    if (!p) return;
    delete pending[String(id)];
    var data;
    try {
      data = JSON.parse(payloadJson);
    } catch (e) {
      p.reject(new Error('返回数据解析失败'));
      return;
    }
    if (data && data.__error != null) p.reject(new Error(String(data.__error)));
    else p.resolve(data);
  };

  function listen(name, cb) {
    (listeners[name] = listeners[name] || []).push(cb);
    return Promise.resolve(function () {
      var arr = listeners[name] || [];
      var i = arr.indexOf(cb);
      if (i >= 0) arr.splice(i, 1);
    });
  }

  window.__velaEmit = function (name, payloadJson) {
    var payload;
    try { payload = JSON.parse(payloadJson); } catch (e) { payload = payloadJson; }
    (listeners[name] || []).slice().forEach(function (cb) {
      try { cb({ payload: payload }); } catch (e) { /* 单个监听出错不影响其他 */ }
    });
  };

  window.__TAURI__ = {
    core: { invoke: invoke },
    event: { listen: listen },
  };

  // 返回键：先关弹层，再回「连接」页；返回 false 时由原生交给系统
  window.__velaHandleBack = function () {
    var add = document.getElementById('modalAdd');
    if (add && !add.hidden) {
      var cancel = document.getElementById('btnAddCancel');
      if (cancel) cancel.click();
      return true;
    }
    var rules = document.getElementById('modalRules');
    if (rules && !rules.hidden) {
      var close = document.getElementById('btnRulesClose');
      if (close) close.click();
      return true;
    }
    var home = document.querySelector('.tab[data-page="home"]');
    if (home && !home.classList.contains('active')) {
      home.click();
      return true;
    }
    return false;
  };

  // Android 文案与桌面专属细节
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
  });

  // 说明浮层（.tip-row + .row-tip）：手机端没有 hover，改为点按该行或标题后的 ⓘ 切换显示，
  // 再点一次或点空白处收起（对应桌面版 .tip-row:hover）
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

  // 右上角设置按钮（底栏只保留 连接/应用/规则）+ Android 专属设置卡片（保留内核模式 / 自动更新订阅）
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
      var sync = function () {
        gear.classList.toggle('active', tabSettings.classList.contains('active'));
      };
      try {
        new MutationObserver(sync).observe(tabSettings, { attributes: true, attributeFilter: ['class'] });
      } catch (e) { /* 老 WebView 无 MutationObserver：忽略高亮同步 */ }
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
    // 放在 PC 版「检查更新」按钮之前，保证设置页底部顺序与 PC 一致：卡片 → 检查更新 → 最新版本 → 版本信息
    var updateBtn = pageSettings.querySelector('#btnCheckUpdate');
    if (updateBtn && updateBtn.parentNode === pageSettings) pageSettings.insertBefore(card, updateBtn);
    else pageSettings.appendChild(card);
    setupTipRows(pageSettings);

    var swKeep = document.getElementById('swAndroidKeep');
    var swAuto = document.getElementById('swAndroidAutoUpdate');
    var keepDesc = document.getElementById('androidKeepDesc');

    function paintKeepDesc() {
      if (keepDesc) {
        keepDesc.textContent = swKeep.checked ? '内核不随VPN退出，直播等直连连接不中断。' : '内核随VPN断开退出。';
      }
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
      saveSetting('keep_on_disconnect', want).catch(function () {
        swKeep.checked = !want;
        paintKeepDesc();
      });
    });
    swAuto.addEventListener('change', function () {
      var want = swAuto.checked;
      saveSetting('auto_update_subscription', want).catch(function () {
        swAuto.checked = !want;
      });
    });

    listen('tray_state_changed', function () { refresh(); });
    refresh();
  }
})();