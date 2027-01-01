/* global window, document */
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (s) => document.querySelector(s);
const $$ = (s) => Array.from(document.querySelectorAll(s));

let ST = null;
let currentPage = 'home';
let connecting = false;
let lastError = false;
let busySelect = false;

const delays = {}; // name -> {status:'ok'|'bad'|'testing', ms}
const PROC = { list: [], sel: new Set(), filter: '' };
let testingAll = false;

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------
const esc = (s) =>
  String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

let toastTimer = null;
function toast(msg, isErr = false) {
  const el = $('#toast');
  el.textContent = msg;
  el.className = 'toast show' + (isErr ? ' err' : '');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    el.className = 'toast' + (isErr ? ' err' : '');
  }, isErr ? 4200 : 2200);
}

// ---------------------------------------------------------------------------
// 外观主题（深色 / 浅色 / 跟随系统）
// ---------------------------------------------------------------------------
const mediaLight = window.matchMedia('(prefers-color-scheme: light)');
// Android WebView 的 prefers-color-scheme 跟随宿主主题（恒为浅色），不反映系统深浅色；
// 安卓端改由原生 get_system_theme 告知，缓存到 androidSystemTheme。
let androidSystemTheme = 'dark';
async function syncAndroidSystemTheme() {
  if (!window.__VELA_ANDROID__) return androidSystemTheme;
  try {
    const sys = await invoke('get_system_theme');
    if (sys === 'light' || sys === 'dark') androidSystemTheme = sys;
  } catch (_) {
    /* 旧后端无此命令：保持上一次值 */
  }
  return androidSystemTheme;
}
function resolveTheme(t) {
  if (t === 'light') return 'light';
  if (t === 'system') {
    if (window.__VELA_ANDROID__) return androidSystemTheme;
    return mediaLight.matches ? 'light' : 'dark';
  }
  return 'dark';
}
function applyTheme(resolved) {
  document.documentElement.dataset.theme = resolved === 'light' ? 'light' : 'dark';
}

function fmtRate(bytesPerSec) {
  if (!isFinite(bytesPerSec) || bytesPerSec <= 0) return '0 B/s';
  if (bytesPerSec < 1024) return `${Math.round(bytesPerSec)} B/s`;
  if (bytesPerSec < 1024 * 1024) return `${(bytesPerSec / 1024).toFixed(1)} KB/s`;
  return `${(bytesPerSec / 1048576).toFixed(2)} MB/s`;
}

function baseName(p) {
  const parts = String(p || '').split(/[\\/]/);
  return parts[parts.length - 1] || '';
}

// ---------------------------------------------------------------------------
// 渲染：状态 / 首页
// ---------------------------------------------------------------------------
function renderStatus() {
  if (!ST) return;
  const pill = $('#statusPill');
  pill.className = 'brand-badge';
  const txt = $('#statusPillText');
  const power = $('#btnPower');
  power.classList.remove('on', 'busy');

  if (connecting) {
    pill.classList.add('busy');
    txt.textContent = '处理中…';
    power.classList.add('busy');
  } else if (ST.connected) {
    pill.classList.add('on');
    txt.textContent = '已连接';
    power.classList.add('on');
  } else {
    if (lastError && ST.message && ST.message !== '未连接') pill.classList.add('err');
    txt.textContent = '未连接';
  }

  let title = '未连接';
  if (connecting) title = '请稍候…';
  else if (ST.connected) title = '已连接';
  $('#heroTitle').textContent = title;

  const on = ST.connected && !connecting;
  document.body.classList.toggle('connected', on);
  const node = ST.settings.selected_node || '未选择线路';
  // 首页胶囊显示实际生效模式：全局应用优先；白名单为空时自动按黑名单运行
  const eff = effectiveMode();
  const mode = eff === 'global' ? '全局应用' : eff === 'blocklist' ? '黑名单' : '白名单';
  const ruleOn = !!ST.settings.cn_direct;
  const chip = $('#ruleChip');
  if (chip) {
    chip.textContent = ruleOn ? '国内直连' : '全局代理';
    chip.classList.toggle('off', !ruleOn);
  }
  const ruleDesc = $('#ruleToggleDesc');
  if (ruleDesc) {
    ruleDesc.textContent = ruleOn ? '国内域名与 IP 不通过 VPN 流量' : '所有域名与 IP 均通过 VPN 流量';
  }
  const pillNode = $('#pillNode');
  const pillMode = $('#pillMode');
  const pillRule = $('#pillRule');
  pillNode.textContent = node;
  pillNode.title = node;
  pillMode.textContent = mode;
  pillRule.textContent = ruleOn ? '国内直连' : '全局代理';
  pillNode.className = 'h-pill white';
  pillMode.className = 'h-pill ' + (!on ? 'gray' : (eff === 'global' ? 'cyan' : eff === 'blocklist' ? 'blue' : 'green'));
  pillRule.className = 'h-pill ' + (ruleOn ? 'yellow' : 'purple');

  if (!ST.connected && !connecting) {
    $('#speedUp').textContent = '—';
    $('#speedDown').textContent = '—';
  }

  // 测速仅在未连接时开放：连接后禁用，避免与 TUN/规则冲突
  const testBtn = $('#btnTestAll');
  if (testBtn) {
    testBtn.disabled = ST.connected || connecting || testingAll;
    testBtn.title = ST.connected
      ? '已连接，请先断开连接后再测速'
      : connecting
      ? '正在切换连接状态'
      : '未连接时可测速';
  }
}

function delayInfo(name) {
  const d = delays[name];
  if (!d) return { cls: '', label: '测速' };
  if (d.status === 'testing') return { cls: 'testing', label: '测速中' };
  if (d.status === 'bad') return { cls: 'bad', label: '超时' };
  const ms = d.ms;
  const cls = ms < 150 ? 'good' : ms < 350 ? 'mid' : 'bad';
  return { cls, label: `${ms} ms` };
}

let activeRegion = null;

function regionOf(name) {
  const m = String(name || '').match(/^([^\d\s\-·|/]+)/);
  return m ? m[1] : '其他';
}

function groupedNodes() {
  const map = new Map();
  for (const n of ST.nodes || []) {
    const r = regionOf(n);
    if (!map.has(r)) map.set(r, []);
    map.get(r).push(n);
  }
  return map;
}

function renderNodes() {
  if (!ST) return;
  const list = ST.nodes || [];
  $('#nodeCount').textContent = list.length;
  const groups = groupedNodes();
  const regions = Array.from(groups.keys());
  const sel = ST.settings.selected_node;

  if (!list.length) {
    $('#regionList').innerHTML = '';
    $('#nodeList').innerHTML = '<div class="empty">暂无节点，请到「规则」页点击更新订阅</div>';
    return;
  }
  const selRegion = regionOf(sel);
  if (!regions.includes(activeRegion)) {
    activeRegion = groups.has(selRegion) ? selRegion : regions[0];
  }
  $('#regionList').innerHTML = regions
    .map((r) => `<div class="region-item${r === activeRegion ? ' active' : ''}" data-region="${esc(r)}">${esc(r)}<em>${groups.get(r).length}</em></div>`)
    .join('');
  $('#nodeList').innerHTML = (groups.get(activeRegion) || [])
    .map((name) => {
      const info = delayInfo(name);
      const on = name === sel;
      return `<div class="node-row${on ? ' sel' : ''}" data-node="${esc(name)}">
        <span class="node-dot"></span>
        <span class="node-name" title="${esc(name)}">${esc(name)}</span>
        <button class="delay-chip ${info.cls}" data-delay="${esc(name)}" title="点击单独测速">${info.label}</button>
      </div>`;
    })
    .join('');
}

function updateDelayChip(name) {
  const chip = $$('.delay-chip').find((el) => el.dataset.delay === name);
  if (!chip) return;
  const info = delayInfo(name);
  chip.className = `delay-chip ${info.cls}`;
  chip.textContent = info.label;
}

function hasSubscription() {
  const url = ST && ST.settings ? String(ST.settings.subscription_url || '').trim() : '';
  const nodes = ST && ST.nodes ? ST.nodes.length : 0;
  return !!url && nodes > 0;
}

// 无订阅信息时：展开面板 → 跳到「规则」页 → 高亮订阅卡片并聚焦输入框
async function guideToSubscription() {
  if (isCompact) await setCompact(false);
  switchPage('rules');
  const card = $('#subCard');
  if (card) {
    card.classList.add('guide');
    requestAnimationFrame(() => card.scrollIntoView({ block: 'nearest', behavior: 'smooth' }));
  }
  const input = $('#subUrl');
  if (input) setTimeout(() => input.focus({ preventScroll: true }), 50);
  toast('请先填写订阅地址，点「更新」获取节点');
}

async function togglePower() {
  if (connecting) return;
  if (ST && !ST.connected && !hasSubscription()) {
    await guideToSubscription();
    return;
  }
  connecting = true;
  lastError = false;
  renderStatus();
  try {
    if (ST.connected) {
      ST = await invoke('disconnect_vpn');
      if (!isCompact) toast('已断开连接');
    } else {
      ST = await invoke('connect_vpn');
      if (!isCompact) toast(`已连接 · ${ST.settings.selected_node}`);
      // 每次连上后后台查一次新版本；有更新才提示，失败静默
      if (ST.connected) checkUpdateOnConnect();
    }
  } catch (e) {
    lastError = true;
    toast(String(e), true);
    try {
      ST = await invoke('get_state');
    } catch (_) {
      /* ignore */
    }
  } finally {
    connecting = false;
    renderStatus();
    renderNodes();
  }
}

async function selectNode(name) {
  if (connecting || busySelect) return;
  if (name === ST.settings.selected_node && ST.connected) return;
  const wasConnected = ST.connected;
  const prev = ST.settings.selected_node;
  ST.settings.selected_node = name;
  renderNodes();
  renderStatus();
  busySelect = true;
  try {
    const st = await invoke('select_node', { name });
    ST = st;
    lastError = false;
    // 仅连接状态下切节点会重置连接，才需要提示；未连接时静默
    if (wasConnected) toast(`已切换节点：${name}`);
  } catch (e) {
    lastError = true;
    ST.settings.selected_node = prev;
    toast(String(e), true);
    try {
      ST = await invoke('get_state');
    } catch (_) {
      /* ignore */
    }
  } finally {
    busySelect = false;
    renderStatus();
    renderNodes();
    syncRuleInputs();
  }
}

async function doDelay(name) {
  if (ST.connected) {
    toast('已连接，请先断开连接后再测速');
    return;
  }
  if (delays[name] && delays[name].status === 'testing') return;
  delays[name] = { status: 'testing' };
  updateDelayChip(name);
  try {
    const ms = await invoke('test_delay', { name });
    delays[name] = { status: ms > 0 ? 'ok' : 'bad', ms };
  } catch (_) {
    delays[name] = { status: 'bad', ms: 0 };
  }
  updateDelayChip(name);
}

async function testAllNodes() {
  if (testingAll) return;
  if (ST.connected) {
    toast('已连接，请先断开连接后再测速');
    return;
  }
  testingAll = true;
  const btn = $('#btnTestAll');
  btn.disabled = true;
  btn.textContent = '测速中…';
  const names = ST.nodes.slice();
  names.forEach((n) => {
    delays[n] = { status: 'testing' };
    updateDelayChip(n);
  });
  try {
    // 一次请求交给内核并发测完所有节点（未连接时后端会临时拉起测速内核）
    const res = await invoke('test_all_delay');
    for (const n of names) {
      const ms = res && res[n] ? Number(res[n]) : 0;
      delays[n] = { status: ms > 0 ? 'ok' : 'bad', ms: ms || 0 };
      updateDelayChip(n);
    }
    const okCount = names.filter((n) => delays[n] && delays[n].status === 'ok').length;
    toast(`测速完成 · ${okCount} 个可用`);
  } catch (e) {
    for (const n of names) {
      if (delays[n] && delays[n].status === 'testing') {
        delays[n] = { status: 'bad', ms: 0 };
        updateDelayChip(n);
      }
    }
    toast(String(e), true);
  } finally {
    testingAll = false;
    btn.textContent = '全部测速';
    renderStatus();
  }
}

// ---------------------------------------------------------------------------
// 渲染：应用页
// ---------------------------------------------------------------------------
const isGlobal = () => !!ST && ST.settings.mode === 'global';
const isBlock = () => !!ST && ST.settings.mode === 'blocklist';
// 实际生效模式：全局应用忽略两份名单；白名单为空时自动按黑名单模式运行（settings.mode 仍保留用户选择的名单）
const effectiveMode = () => {
  if (!ST) return 'blocklist';
  if (ST.settings.mode === 'global') return 'global';
  if (ST.settings.mode === 'blocklist' || !((ST.settings.allow_apps || []).length)) return 'blocklist';
  return 'allowlist';
};
const activeApps = () => (isBlock() ? ST.settings.block_apps : ST.settings.allow_apps) || [];
const publicCount = () => (ST.settings.global_direct_domains || []).length;
const ruleModeLabel = () => (ST.settings.cn_direct ? '国内直连' : '全局代理');

function applyTrayState(s) {
  if (!s) return;
  const up = $('#speedUp');
  const down = $('#speedDown');
  if (!up || !down) return;
  if (!s.connected) {
    up.textContent = '—';
    down.textContent = '—';
    return;
  }
  up.textContent = fmtRate(s.up_rate || 0);
  down.textContent = fmtRate(s.down_rate || 0);
}

const modeTexts = () => {
  const android = !!window.__VELA_ANDROID__;
  // 手机面板窄：模式说明在手机端拆成两行，避免行尾只多出一个字
  const sep = android ? '<br>' : ' · ';
  if (isGlobal()) {
    return {
      banner: '所有应用均通过 VPN 流量' + sep + '已忽略白名单、黑名单与应用自定义规则',
      title: '全局应用',
      hint: '',
      empty: '',
      sheetSub: '',
    };
  }
  return isBlock()
    ? {
        banner: '仅名单内应用不通过 VPN 流量' + sep + '应用内自定义规则优先于代理规则',
        title: '黑名单',
        hint: '仅名单内应用不通过 VPN 流量',
        empty: '黑名单为空。当前所有应用都会走 VPN 流量；点击右上角「+ 添加应用」，勾选不希望通过 VPN 流量的程序。',
        sheetSub: '仅名单内应用不通过 VPN 流量',
      }
    : {
        banner: '仅名单内应用通过 VPN 流量' + sep + '应用内自定义规则优先于代理规则',
        title: '白名单',
        hint: '仅名单内应用通过 VPN 流量',
        empty: android
          ? '白名单为空，当前自动按黑名单模式运行（所有应用走 VPN 流量）。点击右上角「+ 添加应用」，从已安装的应用里勾选需要通过 VPN 流量的应用；加入后自动切换为白名单模式。'
          : '白名单为空，当前自动按黑名单模式运行（所有应用走 VPN 流量）。点击右上角「+ 添加应用」，把需要通过 VPN 流量的程序加入白名单；加入后自动切换为白名单模式。',
        sheetSub: '仅名单内应用通过 VPN 流量',
      };
};

function updateModeTexts() {
  if (!ST) return;
  const t = modeTexts();
  $('#appsBanner').innerHTML = t.banner;
  $('#appsTitle').textContent = t.title;
  $('#appsHint').textContent = t.hint;
  $('#addSheetSub').textContent = t.sheetSub;
  $$('.mode-opt').forEach((b) => {
    const m = b.dataset.mode;
    const active = m === 'global' ? isGlobal() : m === 'blocklist' ? isBlock() : (!isGlobal() && !isBlock());
    b.classList.toggle('active', active);
  });
}

function appCardHTML(a) {
  const initial = (a.name || '?').trim().charAt(0).toUpperCase() || '?';
  const block = isBlock();
  const directCount = (a.direct_domains || []).length;
  const proxyCount = (a.proxy_domains || []).length;
  const ruleCount = directCount + proxyCount;
  const pCount = publicCount();
  const cnDirect = !!ST.settings.cn_direct;
  // 状态胶囊第二行：应用自带规则优先，其次跟随全局「代理规则」的当前模式
  const ruleState = ruleCount ? '自定义' : (cnDirect ? '国内直连' : '全局代理');
  const ruleTitle = ruleCount
    ? `自定义规则 ${ruleCount} 条（直连 ${directCount} · 代理 ${proxyCount}），覆盖代理规则`
    : `无自定义规则，按代理规则分流（${ruleModeLabel()}${cnDirect ? `，国内直连清单 ${pCount} 条` : ''}）`;
  const directField = block
    ? ''
    : `<div class="mini-field">
        <div class="mini-label">强制直连域名 <span>此应用访问这些域名时直连</span></div>
        <textarea class="mini-input" data-field="direct_domains" rows="2" placeholder="每行一个域名，如 example.com" spellcheck="false">${esc((a.direct_domains || []).join('\n'))}</textarea>
      </div>`;
  const proxyLabel = block ? '强制代理域名 <span>此应用默认直连，访问这些域名时走 VPN 流量</span>' : '强制代理域名 <span>覆盖代理规则，强制走 VPN 流量</span>';
  const android = !!window.__VELA_ANDROID__;
  return `<div class="app-card" data-app="${esc(a.id)}">
    <div class="app-head">
      <div class="app-avatar" data-exe="${esc(a.exe || '')}">${esc(initial)}</div>
      <div class="app-info">
        <div class="app-name">${esc(a.name)}</div>
        <div class="app-path" title="${esc(a.exe)}">${esc(a.exe || (a.processes || []).join(', '))}</div>
      </div>
      <div class="app-side">
        <div class="app-status ${block ? 'direct' : 'vpn'}" title="${esc(ruleTitle)}">
          <span class="st-route">${block ? '排除' : 'VPN'}</span>
          <span class="st-rule${ruleCount ? ' custom' : ''}">${ruleState}</span>
        </div>
        <div class="app-acts">
          <button class="icon-btn edit${ruleCount ? ' has-rules' : ''}" data-act="edit" title="设置自定义规则" aria-label="设置自定义规则">
            <svg viewBox="0 0 24 24"><path d="M4 20h4l10.5-10.5a2.1 2.1 0 0 0-3-3L5 17v3z"/><path d="M13.5 6.5l4 4"/></svg>
          </button>
          <button class="icon-btn" data-act="del" title="移出名单" aria-label="移出名单">
            <svg viewBox="0 0 24 24"><path d="M6 6l12 12M18 6L6 18"/></svg>
          </button>
        </div>
      </div>
    </div>
    <div class="app-details" hidden>
      ${directField}
      <div class="mini-field">
        <div class="mini-label">${proxyLabel}</div>
        <textarea class="mini-input" data-field="proxy_domains" rows="2" placeholder="每行一个域名，如 github.com" spellcheck="false">${esc((a.proxy_domains || []).join('\n'))}</textarea>
      </div>
      <div class="mini-field">
        <div class="mini-label">${android ? '包名' : '进程名 <span>逗号分隔，通常无需修改</span>'}</div>
        <input class="mini-input" data-field="processes" value="${esc((a.processes || []).join(', '))}" spellcheck="false" autocomplete="off" />
      </div>
    </div>
  </div>`;
}

const ICONS = new Map(); // 路径（安卓端为包名）-> 图标 data URL（只缓存成功结果，取不到下次渲染会自动重试）
const ICON_PENDING = new Set(); // 正在请求中的路径，避免并发重复请求

function hydrateAppIcons() {
  $$('.app-avatar[data-exe]').forEach((el) => {
    const path = el.dataset.exe;
    if (!path) return;
    if (ICONS.has(path)) {
      applyAvatarIcon(path, ICONS.get(path));
      return;
    }
    if (ICON_PENDING.has(path)) return;
    ICON_PENDING.add(path);
    invoke('get_app_icon', { path })
      .then((url) => {
        ICON_PENDING.delete(path);
        if (url) {
          ICONS.set(path, url);
          applyAvatarIcon(path, url);
        }
      })
      .catch(() => {
        ICON_PENDING.delete(path);
      });
  });
}

function applyAvatarIcon(path, url) {
  if (!url) return;
  $$('.app-avatar[data-exe]').forEach((el) => {
    if (el.dataset.exe !== path) return;
    el.classList.add('has-icon');
    if (!el.querySelector('img')) el.innerHTML = `<img src="${esc(url)}" alt="" draggable="false" />`;
  });
}

function renderApps() {
  if (!ST) return;
  updateModeTexts();
  const global = isGlobal();
  $('#appsHead').hidden = global;
  $('#appList').hidden = global;
  $('#appsGlobalTip').hidden = !global;
  $('#appsHint').hidden = false;
  if (global) {
    const allow = (ST.settings.allow_apps || []).length;
    const block = (ST.settings.block_apps || []).length;
    // 数量摘要独立放在卡片外、页面最底部（沿用底部提示行样式）
    $('#appsHint').textContent = `白名单 ${allow} 项 · 黑名单 ${block} 项`;
    $('#appList').innerHTML = '';
    return;
  }
  const apps = activeApps();
  $('#appCount').textContent = apps.length;
  if (!apps.length) {
    $('#appList').innerHTML = `<div class="card empty">${modeTexts().empty}</div>`;
    return;
  }
  $('#appList').innerHTML = apps.map(appCardHTML).join('');
  hydrateAppIcons();
}

async function switchMode(mode) {
  if (!ST || ST.settings.mode === mode) return;
  // 白名单为空时：未连接允许点进去提前添加白名单应用；已连接时切换会重置连接，保持拦截
  if (mode === 'allowlist' && !(ST.settings.allow_apps || []).length && (ST.connected || connecting)) {
    toast('白名单为空：已连接时无法切换到白名单，请先断开连接再设置');
    return;
  }
  const prevMode = ST.settings.mode;
  ST.settings.mode = mode;
  renderApps();
  syncRuleInputs();
  renderStatus();
  const ok = await saveNow();
  if (!ok) {
    // 保存失败：回滚到切换前的模式，避免界面与后端不一致
    ST.settings.mode = prevMode;
    renderApps();
    syncRuleInputs();
    renderStatus();
    return;
  }
  if (ST.connected) {
    const names = { allowlist: '白名单', blocklist: '黑名单', global: '全局应用' };
    toast(`切换为「${names[mode] || mode}」 · 连接已刷新`);
  }
}

let saveChain = Promise.resolve();
function saveNow() {
  saveChain = saveChain.then(async () => {
    try {
      const sentMode = ST.settings.mode;
      ST = await invoke('save_settings', { settings: ST.settings });
      lastError = false;
      renderStatus();
      if (currentPage === 'home') renderNodes();
      // 白名单被删空时后端会强制回黑名单模式，界面同步切回
      if (ST.settings.mode !== sentMode) {
        renderApps();
        syncRuleInputs();
      }
      return true;
    } catch (e) {
      lastError = true;
      toast(String(e), true);
      renderStatus();
      return false;
    }
  });
  return saveChain;
}

async function removeApp(id) {
  const apps = activeApps();
  const app = apps.find((a) => a.id === id);
  if (!app) return;
  if (isBlock()) ST.settings.block_apps = apps.filter((a) => a.id !== id);
  else ST.settings.allow_apps = apps.filter((a) => a.id !== id);
  renderApps();
  const ok = await saveNow();
  if (ok && ST.connected) toast(`已移出名单：${app.name}，连接已刷新`);
}

function addApps(candidates) {
  const apps = activeApps();
  const android = !!window.__VELA_ANDROID__;
  const existing = new Set();
  for (const a of apps) for (const p of a.processes || []) existing.add(p.toLowerCase());
  let added = 0;
  for (const c of candidates) {
    const exeName = baseName(c.path);
    if (!exeName) continue;
    if (!android && !exeName.toLowerCase().endsWith('.exe')) continue;
    if (existing.has(exeName.toLowerCase())) continue;
    existing.add(exeName.toLowerCase());
    const nm = c.label || exeName.replace(/\.exe$/i, '');
    apps.push({
      id: 'app-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 6),
      name: nm,
      exe: c.path,
      processes: [exeName],
      direct_domains: [],
      proxy_domains: [],
    });
    added++;
  }
  return added;
}

// ---- 添加应用弹层 ----
function updateAddConfirm() {
  const btn = $('#btnAddConfirm');
  const n = PROC.sel.size;
  btn.disabled = n === 0;
  btn.textContent = n ? `添加所选 (${n})` : '添加所选';
}

function renderProcList() {
  const q = PROC.filter.trim().toLowerCase();
  const items = PROC.list
    .filter((p) => !q || p.name.toLowerCase().includes(q) || p.path.toLowerCase().includes(q))
    .slice(0, 200);
  if (!items.length) {
    $('#procList').innerHTML = `<div class="empty">${window.__VELA_ANDROID__ ? '没有匹配的应用' : '没有匹配的运行中进程'}</div>`;
    return;
  }
  $('#procList').innerHTML = items
    .map((p) => {
      const on = PROC.sel.has(p.name);
      return `<div class="proc-row${on ? ' checked' : ''}" data-proc="${esc(p.name)}">
        <span class="proc-check"><svg viewBox="0 0 24 24"><path d="M5 12.5l4.5 4.5L19 7"/></svg></span>
        <div class="proc-info">
          <div class="proc-name">${esc(p.name.replace(/\.exe$/i, ''))}</div>
          <div class="proc-path" title="${esc(p.path)}">${esc(p.path)}</div>
        </div>
      </div>`;
    })
    .join('');
}

async function openAddModal() {
  PROC.sel = new Set();
  PROC.filter = '';
  $('#procSearch').value = '';
  $('#modalAdd').hidden = false;
  $('#procList').innerHTML = `<div class="empty">${window.__VELA_ANDROID__ ? '正在读取已安装应用…' : '正在读取运行中的进程…'}</div>`;
  updateAddConfirm();
  try {
    PROC.list = await invoke('list_processes');
  } catch (e) {
    PROC.list = [];
    toast('读取进程列表失败：' + String(e), true);
  }
  renderProcList();
}

function closeAddModal() {
  $('#modalAdd').hidden = true;
}

async function confirmAddApps() {
  const picked = PROC.list.filter((p) => PROC.sel.has(p.name));
  if (!picked.length) return;
  const added = addApps(picked.map((p) => ({ path: p.path, label: p.name.replace(/\.exe$/i, '') })));
  closeAddModal();
  if (!added) {
    if (ST.connected) toast('所选应用已在名单中');
    return;
  }
  renderApps();
  const ok = await saveNow();
  if (ok && ST.connected) toast(`已添加 ${added} 个应用，连接已刷新`);
}

async function pickExeAndAdd() {
  let path = null;
  try {
    path = await invoke('pick_exe');
  } catch (e) {
    toast('打开文件选择框失败：' + String(e), true);
    return;
  }
  if (!path) return;
  const added = addApps([{ path }]);
  closeAddModal();
  if (!added) {
    if (ST.connected) toast('该程序已在名单中');
    return;
  }
  renderApps();
  const ok = await saveNow();
  if (ok && ST.connected) toast(`已添加：${baseName(path).replace(/\.exe$/i, '')}，连接已刷新`);
}

// ---------------------------------------------------------------------------
// 渲染：规则页
// ---------------------------------------------------------------------------
function syncRuleInputs() {
  if (!ST) return;
  if (document.activeElement !== $('#globalDirect')) $('#globalDirect').value = (ST.settings.global_direct_domains || []).join('\n');
  if (document.activeElement !== $('#subUrl')) $('#subUrl').value = ST.settings.subscription_url || '';
  const lan = $('#swLanDirect');
  if (lan) lan.checked = ST.settings.lan_direct !== false;
}

function linesOf(str) {
  return String(str || '').split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
}

async function applyGlobalRules() {
  ST.settings.global_direct_domains = linesOf($('#globalDirect').value);
  const ok = await saveNow();
  if (ok) {
    // 手动编辑直连域名：明确提示配置已保存；连接状态下会重置连接
    toast(ST.connected ? '配置已保存，连接已刷新' : '配置已保存');
    syncRuleInputs();
    if (currentPage === 'apps') renderApps();
  }
}

async function resetPublicDomains() {
  try {
    ST = await invoke('reset_public_domains');
    lastError = false;
    renderStatus();
    syncRuleInputs();
    if (currentPage === 'apps') renderApps();
    toast(ST.connected ? '配置已保存，连接已刷新' : '配置已保存');
  } catch (e) {
    toast(String(e), true);
  }
}

async function updateSubscription() {
  const btn = $('#btnUpdateSub');
  if (btn.disabled) return;
  btn.disabled = true;
  btn.textContent = '更新中…';
  const url = ($('#subUrl').value || '').trim();
  if (url !== ST.settings.subscription_url) {
    const prevUrl = ST.settings.subscription_url;
    ST.settings.subscription_url = url;
    const ok = await saveNow();
    if (!ok) {
      // 新地址保存失败：不继续用后端旧存档地址拉取，避免"看似更新了新地址"
      ST.settings.subscription_url = prevUrl;
      btn.disabled = false;
      btn.textContent = '更新';
      return;
    }
  }
  try {
    const st = await invoke('update_subscription');
    ST = st;
    lastError = false;
    renderStatus();
    renderNodes();
    syncRuleInputs();
    $('#subCard')?.classList.remove('guide');
    toast(`订阅已更新 · ${ST.nodes.length} 个节点`);
  } catch (e) {
    lastError = true;
    toast(String(e), true);
    try {
      ST = await invoke('get_state');
    } catch (_) {
      /* ignore */
    }
    renderStatus();
  } finally {
    btn.disabled = false;
    btn.textContent = '更新';
  }
}

// ---------------------------------------------------------------------------
// 渲染：设置页
// ---------------------------------------------------------------------------
function renderThemeSeg() {
  const cur = (ST && ST.settings && ST.settings.theme) || 'dark';
  $$('#themeSeg .theme-opt').forEach((b) => b.classList.toggle('active', b.dataset.theme === cur));
}

function renderTrayIconSeg() {
  const cur = (ST && ST.settings && ST.settings.tray_icon) || 'native';
  $$('#trayIconSeg .theme-opt').forEach((b) => b.classList.toggle('active', b.dataset.icon === cur));
}

function renderKeepOnDisconnectDesc() {
  const sw = $('#swKeepOnDisconnect');
  const d = $('#keepOnDisconnectDesc');
  if (!sw || !d) return;
  d.textContent = sw.checked ? '内核不随VPN退出，直播等直连连接不中断。' : '内核随VPN断开退出。';
}

function renderSettings() {
  if (!ST) return;
  $('#swAutoStart').checked = !!ST.settings.auto_start;
  $('#swStartMin').checked = !!ST.settings.start_minimized;
  const keep = $('#swKeepOnDisconnect');
  if (keep) keep.checked = ST.settings.keep_on_disconnect !== false;
  renderKeepOnDisconnectDesc();
  const lan = $('#swLanDirect');
  if (lan) lan.checked = ST.settings.lan_direct !== false;
  $('#verApp').textContent = `v${ST.version}`;
  renderThemeSeg();
  renderTrayIconSeg();
  renderUpdateCard();
}

async function onPickTrayIcon(e) {
  const b = e.target.closest('.theme-opt');
  if (!b || !ST) return;
  const val = b.dataset.icon;
  const prev = ST.settings.tray_icon;
  if (prev === val) return;
  ST.settings.tray_icon = val;
  renderTrayIconSeg();
  const ok = await saveNow();
  if (!ok) {
    ST.settings.tray_icon = prev;
    renderTrayIconSeg();
    return;
  }
  renderTrayIconSeg();
}

async function onPickTheme(e) {
  const b = e.target.closest('.theme-opt');
  if (!b || !ST) return;
  const val = b.dataset.theme;
  const prev = ST.settings.theme;
  if (prev === val) return;
  ST.settings.theme = val;
  renderThemeSeg();
  if (window.__VELA_ANDROID__ && val === 'system') await syncAndroidSystemTheme();
  applyTheme(resolveTheme(val));
  const ok = await saveNow();
  if (!ok) {
    ST.settings.theme = prev;
    if (window.__VELA_ANDROID__ && prev === 'system') await syncAndroidSystemTheme();
    applyTheme(resolveTheme(prev));
    renderThemeSeg();
    return;
  }
  applyTheme(resolveTheme(ST.settings.theme));
  renderThemeSeg();
}

async function toggleCnDirect() {
  if (!ST) return;
  const want = !ST.settings.cn_direct;
  ST.settings.cn_direct = want;
  const ok = await saveNow();
  if (ok) {
    // 未连接时只更新首页胶囊，不发提示；连接状态下切换会重载配置才提示
    if (ST.connected) toast(`切换为「${want ? '国内直连' : '全局代理'}」 · 连接已刷新`);
  } else {
    ST.settings.cn_direct = !want;
    renderStatus();
  }
}

async function onToggleLanDirect(e) {
  const want = e.target.checked;
  ST.settings.lan_direct = want;
  const ok = await saveNow();
  if (!ok) {
    ST.settings.lan_direct = !want;
    e.target.checked = !want;
  }
  // 内网局域网直连是独立开关：不设胶囊、不发通知
}

async function onToggleAutostart(e) {
  const want = e.target.checked;
  try {
    await invoke('set_autostart', { enabled: want });
    ST.settings.auto_start = want;
    const ok = await saveNow();
    if (!ok) e.target.checked = !want;
  } catch (err) {
    e.target.checked = !want;
    toast('设置开机自启失败：' + String(err), true);
  }
}

let updating = false;
let latestUpdate = null;

// 根据是否已知有新版本刷新「检查更新」按钮/最新版本行
function renderUpdateCard() {
  const btn = $('#btnCheckUpdate');
  const latest = $('#updateLatest');
  if (!btn) return;
  if (latestUpdate) {
    btn.classList.add('has-update');
    if (!updating) btn.textContent = '下载并安装更新';
    if (latest) {
      latest.textContent = `最新版本 v${latestUpdate.latest}`;
      latest.hidden = false;
    }
  } else {
    btn.classList.remove('has-update');
    if (!updating) btn.textContent = '检查更新';
    if (latest) latest.hidden = true;
  }
}

// 每次连接上 VPN 后自动查一次新版本：有新版本才 toast 并强调按钮，失败静默
async function checkUpdateOnConnect() {
  try {
    const info = await invoke('check_update');
    if (info) {
      latestUpdate = info;
      renderUpdateCard();
      toast(`有新版本发布 v${info.latest}`);
    }
  } catch (_) {
    /* 静默 */
  }
}

async function installUpdate(info) {
  if (updating) return;
  const btn = $('#btnCheckUpdate');
  updating = true;
  btn.disabled = true;
  btn.textContent = `正在下载 v${info.latest}…`;
  toast(`发现新版本 v${info.latest}，正在下载…`);
  try {
    // 两端统一：apply_update 只使用后端 check_update 暂存的结果，不接收前端 URL（PC v0.3.0 / Android v0.3.0）
    await invoke('apply_update');
    if (window.__VELA_ANDROID__) {
      // Android：apply_update 下载并校验完 APK 后拉起系统安装器
      btn.textContent = '正在打开安装程序…';
      toast('更新包已下载并校验完成，请在系统安装器中确认安装');
    } else {
      btn.textContent = '正在重启更新…';
      toast('更新包已就绪，正在重启完成安装…');
    }
  } catch (e) {
    toast(String(e), true);
  } finally {
    updating = false;
    btn.disabled = false;
    renderUpdateCard();
  }
}

async function checkUpdate() {
  if (updating) return;
  // 已知有新版本时直接下载安装，不再重复请求
  if (latestUpdate) {
    await installUpdate(latestUpdate);
    return;
  }
  const btn = $('#btnCheckUpdate');
  updating = true;
  btn.disabled = true;
  btn.textContent = '检查更新中…';
  let info = null;
  try {
    info = await invoke('check_update');
    if (!info) {
      toast(`当前已是最新版本 v${ST ? ST.version : ''}`);
      return;
    }
    latestUpdate = info;
  } catch (e) {
    toast(String(e), true);
    return;
  } finally {
    updating = false;
    btn.disabled = false;
    renderUpdateCard();
  }
  if (info) await installUpdate(info);
}

function showRulesModal() {
  invoke('get_rules_preview')
    .then((txt) => {
      $('#rulesPre').textContent = txt;
      $('#modalRules').hidden = false;
    })
    .catch((e) => toast(String(e), true));
}

// ---------------------------------------------------------------------------
// 页面切换 / 事件绑定
// ---------------------------------------------------------------------------
// Android 端没有迷你窗，进入即完整面板（由 bridge.js 注入 window.__VELA_ANDROID__）
let isCompact = !window.__VELA_ANDROID__;
let compactBusy = false;
const nextFrame = () => new Promise((r) => requestAnimationFrame(r));

async function setCompact(compact) {
  if (isCompact === compact || compactBusy) return;
  compactBusy = true;
  isCompact = compact;
  const btn = $('#btnExpand');
  btn.innerHTML = compact
    ? '<svg viewBox="0 0 24 24"><path d="M6 9l6 6 6-6" /></svg>'
    : '<svg viewBox="0 0 24 24"><path d="M6 15l6-6 6 6" /></svg>';
  btn.title = compact ? '展开面板' : '收起到极简面板';
  btn.setAttribute('aria-label', btn.title);
  try {
    if (!compact) {
      // 展开：先在迷你高度下把完整页面排好并合成（新增区域保持透明占位），
      // set_size 返回即窗口已改高，下一帧直接揭幕并做很短淡入，避免被 resize 事件拖慢
      document.body.classList.add('pre-expand');
      document.body.classList.remove('compact');
      await nextFrame();
      await invoke('set_window_compact', { compact: false });
      await nextFrame();
      document.body.classList.remove('pre-expand');
      // 展开时同步更新按钮状态（比如连接后自动检查到的新版本）
      renderUpdateCard();
    } else {
      // 收起：先隐藏下方区域（保持占位，hero 不动），再缩窗口，最后切紧凑布局
      document.body.classList.add('pre-expand');
      await new Promise((r) => requestAnimationFrame(r));
      await invoke('set_window_compact', { compact: true });
      await new Promise((r) => requestAnimationFrame(r));
      document.body.classList.add('compact');
      document.body.classList.remove('pre-expand');
      switchPage('home');
    }
  } catch (e) {
    toast(String(e), true);
  } finally {
    compactBusy = false;
  }
}

function openFromPill(page) {
  if (isCompact) setCompact(false);
  switchPage(page);
}

function switchPage(page) {
  currentPage = page;
  $$('.page').forEach((p) => {
    p.hidden = p.id !== `page-${page}`;
  });
  $$('.tab').forEach((t) => t.classList.toggle('active', t.dataset.page === page));
  if (page !== 'rules') $('#subCard')?.classList.remove('guide');
  $$('.tip-row.tip-open').forEach((r) => r.classList.remove('tip-open'));
  $('#content').scrollTop = 0;
  if (page === 'home') renderNodes();
  if (page === 'apps') renderApps();
  if (page === 'rules') {
    updateModeTexts();
    syncRuleInputs();
  }
  if (page === 'settings') renderSettings();
}

function bindEvents() {
  // 窗口按钮：隐藏/最小化到托盘前先移走按钮焦点，避免重新打开时焦点落在关闭键上
  const blurWinBtn = () => {
    const ae = document.activeElement;
    if (ae && ae.closest && ae.closest('.win-btns')) ae.blur();
  };
  $('#btnMin').addEventListener('click', () => {
    blurWinBtn();
    invoke('win_minimize');
  });
  $('#btnClose').addEventListener('click', () => {
    blurWinBtn();
    invoke('win_hide');
  });
  window.addEventListener('focus', () => {
    blurWinBtn();
    // 部分情况下 WebView 会在 focus 事件之后才恢复焦点，下一帧再清理一次
    setTimeout(blurWinBtn, 0);
    setTimeout(blurWinBtn, 60);
  });
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      const ae = document.activeElement;
      if (ae && ae.blur) ae.blur();
    } else {
      blurWinBtn();
    }
  });

  // 说明浮层：PC 点击标题旁的 ⓘ 展开，再点一次或点空白处收起（Android 由 bridge.js 接管整行点按）
  const closeTips = () => $$('.tip-row.tip-open').forEach((r) => r.classList.remove('tip-open'));
  if (!window.__VELA_ANDROID__) {
    document.addEventListener('click', (e) => {
      const info = e.target.closest && e.target.closest('.row-info');
      if (info) {
        const row = info.closest('.tip-row');
        if (row) {
          const wasOpen = row.classList.contains('tip-open');
          closeTips();
          if (!wasOpen) row.classList.add('tip-open');
        }
        e.stopPropagation();
        return;
      }
      closeTips();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') closeTips();
    });
  }
  $('#btnExpand').addEventListener('click', () => setCompact(!isCompact));
  $('#heroPills').addEventListener('click', (e) => {
    const pill = e.target.closest('.h-pill');
    if (pill) openFromPill(pill.dataset.page);
  });

  // 底部导航
  $$('.tab').forEach((t) => t.addEventListener('click', () => switchPage(t.dataset.page)));

  // 首页
  $('#btnPower').addEventListener('click', togglePower);
  $('#regionList').addEventListener('click', (e) => {
    const item = e.target.closest('.region-item');
    if (item) {
      activeRegion = item.dataset.region;
      renderNodes();
    }
  });
  $('#btnTestAll').addEventListener('click', testAllNodes);
  $('#nodeList').addEventListener('click', (e) => {
    const chip = e.target.closest('[data-delay]');
    if (chip) {
      const name = chip.dataset.delay;
      if (ST.connected) {
        toast('已连接，请先断开连接后再测速');
        return;
      }
      doDelay(name);
      return;
    }
    const row = e.target.closest('.node-row');
    if (row) selectNode(row.dataset.node);
  });

  // 应用页
  $('#modeSeg').addEventListener('click', (e) => {
    const b = e.target.closest('.mode-opt');
    if (b) switchMode(b.dataset.mode);
  });
  $('#btnAddApp').addEventListener('click', openAddModal);
  $('#appList').addEventListener('click', (e) => {
    const del = e.target.closest('[data-act="del"]');
    if (del) {
      const card = del.closest('.app-card');
      if (card) removeApp(card.dataset.app);
      return;
    }
    const edit = e.target.closest('[data-act="edit"]');
    if (edit) {
      const box = edit.closest('.app-card').querySelector('.app-details');
      const open = box.hidden;
      box.hidden = !open;
      edit.classList.toggle('open', open);
    }
  });
  $('#appList').addEventListener('change', async (e) => {
    const t = e.target;
    if (!t.matches('[data-field]')) return;
    const card = t.closest('.app-card');
    if (!card) return;
    const app = activeApps().find((a) => a.id === card.dataset.app);
    if (!app) return;
    const field = t.dataset.field;
    if (field === 'processes') {
      app.processes = t.value.split(/[,，;；\n]/).map((s) => s.trim()).filter(Boolean);
    } else {
      app[field] = linesOf(t.value);
    }
    const ok = await saveNow();
    if (ok) toast(ST.connected ? '配置已保存，连接已刷新' : '配置已保存');
  });

  // 添加应用弹层
  $('#btnAddCancel').addEventListener('click', closeAddModal);
  $('#modalAdd').addEventListener('click', (e) => {
    if (e.target.id === 'modalAdd') closeAddModal();
  });
  $('#procSearch').addEventListener('input', (e) => {
    PROC.filter = e.target.value;
    renderProcList();
  });
  $('#procList').addEventListener('click', (e) => {
    const row = e.target.closest('.proc-row');
    if (!row) return;
    const name = row.dataset.proc;
    if (PROC.sel.has(name)) PROC.sel.delete(name);
    else PROC.sel.add(name);
    row.classList.toggle('checked', PROC.sel.has(name));
    updateAddConfirm();
  });
  $('#btnPickExe').addEventListener('click', pickExeAndAdd);
  $('#btnAddConfirm').addEventListener('click', confirmAddApps);

  // 规则页
  $('#ruleChip').addEventListener('click', toggleCnDirect);
  $('#swLanDirect').addEventListener('change', onToggleLanDirect);
  $('#globalDirect').addEventListener('change', applyGlobalRules);
  $('#btnResetPublic').addEventListener('click', resetPublicDomains);
  $('#btnUpdateSub').addEventListener('click', updateSubscription);
  $('#subUrl').addEventListener('change', async () => {
    ST.settings.subscription_url = $('#subUrl').value.trim();
    await saveNow();
  });

  // 设置页
  $('#themeSeg').addEventListener('click', onPickTheme);
  $('#trayIconSeg').addEventListener('click', onPickTrayIcon);
  $('#swAutoStart').addEventListener('change', onToggleAutostart);
  $('#swStartMin').addEventListener('change', async (e) => {
    ST.settings.start_minimized = e.target.checked;
    const ok = await saveNow();
    if (!ok) e.target.checked = !e.target.checked;
  });
  $('#swKeepOnDisconnect').addEventListener('change', async (e) => {
    const want = e.target.checked;
    ST.settings.keep_on_disconnect = want;
    const ok = await saveNow();
    if (!ok) {
      ST.settings.keep_on_disconnect = !want;
      e.target.checked = !want;
    }
    renderKeepOnDisconnectDesc();
  });
  $('#btnRulesClose').addEventListener('click', () => {
    $('#modalRules').hidden = true;
  });
  $('#modalRules').addEventListener('click', (e) => {
    if (e.target.id === 'modalRules') $('#modalRules').hidden = true;
  });
  $('#btnOpenData').addEventListener('click', () => invoke('open_data_dir').catch((e) => toast(String(e), true)));
  $('#btnCheckUpdate').addEventListener('click', checkUpdate);
  $('#btnQuit').addEventListener('click', () => invoke('quit_app'));
}

// ---------------------------------------------------------------------------
// 状态轮询与流量
// ---------------------------------------------------------------------------
let polling = false;
let pollTimer = null;

function startPolling() {
  if (pollTimer == null) pollTimer = setInterval(poll, 1400);
}
function stopPolling() {
  if (pollTimer != null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

async function poll() {
  if (polling || !ST) return;
  polling = true;
  try {
    const st = await invoke('get_runtime_status');
    const was = ST.connected;
    ST.connected = st.connected;
    ST.message = st.message;
    if (was && !st.connected) lastError = true;
    if (st.connected) lastError = false;
    renderStatus();
  } catch (_) {
    /* 忽略瞬时轮询错误 */
  }
  polling = false;
}

// ---------------------------------------------------------------------------
// 启动
// ---------------------------------------------------------------------------
async function init() {
  // 外观主题：先取回当前生效值，再监听后端广播（切换设置 / 系统主题变化）
  if (window.__VELA_ANDROID__) await syncAndroidSystemTheme();
  try {
    applyTheme(await invoke('get_theme'));
  } catch (_) {
    /* 老后端或预览环境无此命令时按默认深色 */
  }
  listen('theme_changed', (e) => {
    applyTheme(e.payload);
    if (window.__VELA_ANDROID__) syncAndroidSystemTheme();
  });
  mediaLight.addEventListener('change', () => {
    if (ST && ST.settings && ST.settings.theme === 'system') applyTheme(resolveTheme('system'));
  });
  bindEvents();
  listen('open_settings', async () => {
    if (isCompact) await setCompact(false);
    switchPage('settings');
  });
  listen('open_rules', async () => {
    if (isCompact) await setCompact(false);
    showRulesModal();
  });
  // 启动时后台自动更新订阅：节点有变化才通知（窗口隐藏时等重新显示后再提示）
  let pendingSubToast = null;
  const showSubToast = (n) => {
    if (document.hidden) {
      pendingSubToast = n;
      return;
    }
    toast(`订阅已更新 · ${n} 个节点`);
  };
  document.addEventListener('visibilitychange', () => {
    if (document.hidden || pendingSubToast == null) return;
    const n = pendingSubToast;
    pendingSubToast = null;
    toast(`订阅已更新 · ${n} 个节点`);
  });
  listen('subscription_updated', async (e) => {
    const info = (e && e.payload) || {};
    try {
      ST = await invoke('get_state');
      lastError = false;
      renderStatus();
      renderNodes();
      syncRuleInputs();
      if (currentPage === 'apps') {
        updateModeTexts();
        renderApps();
      }
    } catch (_) {
      /* ignore */
    }
    const n = info.count != null ? info.count : ST ? (ST.nodes || []).length : 0;
    showSubToast(n);
  });
  // 后端后台线程每秒广播一次状态与实时速率，主窗口与托盘卡片共用；窗口隐藏时跳过渲染
  listen('tray_state', (e) => {
    if (!document.hidden) applyTrayState(e.payload);
  });
  // 主窗口隐藏到托盘时暂停状态轮询，重新显示后立即刷新一次再恢复
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      stopPolling();
    } else {
      poll();
      startPolling();
    }
  });
  listen('tray_state_changed', async () => {
    try {
      ST = await invoke('get_state');
      renderStatus();
      renderNodes();
      syncRuleInputs();
      if (currentPage === 'apps') {
        updateModeTexts();
        renderApps();
      }
    } catch (_) {
      /* ignore */
    }
  });
  try {
    ST = await invoke('get_state');
  } catch (e) {
    document.body.innerHTML = `<div style="padding:40px;color:#fca5a5;font:14px sans-serif">初始化失败：${esc(String(e))}</div>`;
    return;
  }
  renderStatus();
  renderNodes();
  renderApps();
  syncRuleInputs();
  renderSettings();
  // 主窗口隐藏销毁后重建：恢复之前的展开态，避免 700 高窗口仍按迷你布局显示
  try {
    if (await invoke('get_main_expanded')) {
      isCompact = false;
      document.body.classList.remove('compact');
      const btn = $('#btnExpand');
      if (btn) {
        btn.innerHTML = '<svg viewBox="0 0 24 24"><path d="M6 15l6-6 6 6" /></svg>';
        btn.title = '收起到极简面板';
        btn.setAttribute('aria-label', btn.title);
      }
    }
  } catch (_) {
    /* 老后端或预览环境无此命令时按默认迷你布局 */
  }
  // 托盘右键菜单的「设置 / 当前路由规则」在窗口重建后补执行
  try {
    const act = await invoke('take_main_action');
    if (act === 'open_settings') {
      if (isCompact) await setCompact(false);
      switchPage('settings');
    } else if (act === 'open_rules') {
      if (isCompact) await setCompact(false);
      showRulesModal();
    }
  } catch (_) {
    /* ignore */
  }
  if (!document.hidden) startPolling();
}

window.addEventListener('DOMContentLoaded', init);
