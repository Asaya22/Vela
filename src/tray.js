/* global window, document */
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (s) => document.querySelector(s);

let SNAP = null;
let MODE = 'hidden';

function applyTheme(resolved) {
  document.documentElement.dataset.theme = resolved === 'light' ? 'light' : 'dark';
}

function fmtRate(bytesPerSec) {
  if (!isFinite(bytesPerSec) || bytesPerSec <= 0) return '0 B/s';
  if (bytesPerSec < 1024) return `${Math.round(bytesPerSec)} B/s`;
  if (bytesPerSec < 1024 * 1024) return `${(bytesPerSec / 1024).toFixed(1)} KB/s`;
  return `${(bytesPerSec / 1048576).toFixed(2)} MB/s`;
}

function applyMode(mode) {
  // 隐藏时保持隐藏态：只缓存后端推来的最新快照，不碰 DOM
  MODE = mode === 'menu' || mode === 'hover' ? mode : 'hidden';
  document.body.dataset.mode = MODE;
  if (MODE !== 'hidden') render();
}

function render() {
  if (!SNAP || MODE === 'hidden') return;
  const on = !!SNAP.connected;
  const block = SNAP.mode === 'blocklist';
  const global = SNAP.mode === 'global';
  const dot = $('#hDot');
  dot.className = 'h-dot' + (on ? ' on' : '');
  $('#hState').textContent = on ? '已连接' : '未连接';
  $('#hNode').textContent = SNAP.node || '未选择线路';
  const ruleOn = !!SNAP.cn_direct;
  const pillMode = $('#hPillMode');
  pillMode.textContent = global ? '全局应用' : block ? '黑名单' : '白名单';
  pillMode.className = 'h-pill ' + (!on ? 'gray' : (global ? 'cyan' : (block ? 'blue' : 'green')));
  const pillRule = $('#hPillRule');
  pillRule.textContent = ruleOn ? '国内直连' : '全局代理';
  pillRule.className = 'h-pill ' + (ruleOn ? 'yellow' : 'purple');
  document.body.classList.toggle('connected', on);
  $('#hUp').textContent = on ? fmtRate(SNAP.up_rate || 0) : '—';
  $('#hDown').textContent = on ? fmtRate(SNAP.down_rate || 0) : '—';

  $('#mToggle').textContent = on ? '断开连接' : '连接 VPN';
  $('#mMode').textContent = global
    ? (SNAP.can_allowlist ? '切换为白名单' : '切换为黑名单')
    : (block ? '切换为全局应用' : '切换为黑名单');
}

function bind() {
  listen('theme_changed', (e) => applyTheme(e.payload));
  listen('tray_mode', (e) => applyMode(e.payload));
  listen('tray_state', (e) => {
    SNAP = e.payload;
    render();
  });
  document.addEventListener('click', (e) => {
    const el = e.target.closest('[data-action]');
    if (!el) return;
    const action = el.dataset.action;
    invoke('tray_action', { action }).catch(() => {});
  });
}

async function init() {
  bind();
  try {
    applyTheme(await invoke('get_theme'));
  } catch (_) {
    /* 首次加载失败时保持默认深色 */
  }
  try {
    SNAP = await invoke('get_tray_state');
    render();
  } catch (_) {
    /* 首次快照会由 tray_state 事件补齐 */
  }
  try {
    applyMode(await invoke('get_tray_mode'));
  } catch (_) {
    /* 事件会继续同步视图 */
  }
  try {
    await invoke('tray_ready');
  } catch (_) {
    /* 握手失败不影响显示 */
  }
}

window.addEventListener('DOMContentLoaded', init);