// 尽早取回当前生效主题，减少启动时按默认深色闪现的时间
// （外置为独立脚本，以配合 CSP：页面内不允许内联脚本）
(function () {
  var core = window.__TAURI__ && window.__TAURI__.core;
  if (!core) return;
  core.invoke('get_theme').then(function (t) {
    document.documentElement.dataset.theme = t === 'light' ? 'light' : 'dark';
  }).catch(function () {});
})();