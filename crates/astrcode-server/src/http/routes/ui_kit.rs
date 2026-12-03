//! 宿主统一向沙箱插件 Webview 下发的主题样式表与通信桥接脚本。

use axum::{
    body::Body,
    http::{Response, StatusCode, header},
};

const ASTRCODE_UI_CSS: &str = r#"*,
*::before,
*::after {
  box-sizing: border-box;
}

:root {
  --app-bg: #f7f3ed;
  --panel-bg: #f8f4ee;
  --sidebar-bg: #f3efeb;
  --surface: #fbf8f4;
  --surface-muted: #eee9e7;
  --surface-soft: #f6f2ed;
  --border: rgba(92, 83, 119, 0.12);
  --border-strong: rgba(92, 83, 119, 0.24);
  --text-primary: #575174;
  --text-secondary: #77718f;
  --text-muted: #9b95aa;
  --accent: #655d8a;
  --accent-strong: #575079;
  --accent-soft: #ece8f1;
  --success-soft: #f0fdf4;
  --success: #15803d;
  --danger-soft: #fef2f2;
  --danger: #dc2626;
  --warning-soft: #fffbeb;
  --warning: #b45309;
  --link: #625a8a;
  --overlay-backdrop: rgba(0, 0, 0, 0.26);
  --btn-primary-bg: #5b547e;
  --btn-primary-fg: #ffffff;
  --shadow-soft: 0 1px 3px rgba(73, 62, 92, 0.06);
  --shadow-surface-lg: 0 12px 36px rgba(73, 62, 92, 0.14);
  --font-sans: 'Inter', -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'PingFang SC', 'Microsoft YaHei UI', 'Microsoft YaHei', sans-serif;
  --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}

[data-theme='dark'] {
  --app-bg: #121313;
  --panel-bg: #141414;
  --sidebar-bg: #202524;
  --surface: #2e2e2f;
  --surface-muted: rgba(255, 255, 255, 0.08);
  --surface-soft: #1d1d1e;
  --border: rgba(255, 255, 255, 0.09);
  --border-strong: rgba(255, 255, 255, 0.18);
  --text-primary: #f1f1f1;
  --text-secondary: #b7b7b7;
  --text-muted: #858585;
  --accent: #ff8a45;
  --accent-strong: #ff8a45;
  --accent-soft: rgba(255, 138, 69, 0.16);
  --success-soft: rgba(21, 128, 61, 0.14);
  --success: #4ade80;
  --danger-soft: rgba(220, 38, 38, 0.14);
  --danger: #f87171;
  --warning-soft: rgba(180, 83, 9, 0.14);
  --warning: #fbbf24;
  --link: #60a5fa;
  --overlay-backdrop: rgba(0, 0, 0, 0.6);
  --btn-primary-bg: #b7b7b7;
  --btn-primary-fg: #171717;
  --shadow-soft: 0 1px 3px rgba(0, 0, 0, 0.3);
  --shadow-surface-lg: 0 8px 32px rgba(0, 0, 0, 0.5);
}

html,
body {
  margin: 0;
  padding: 0;
  min-height: 100%;
  background: var(--panel-bg);
  color: var(--text-primary);
  font-family: var(--font-sans);
  font-size: 14px;
  line-height: 1.5;
  -webkit-font-smoothing: antialiased;
}

.astr-page {
  max-width: 1160px;
  margin: 0 auto;
  padding: 24px clamp(16px, 2.4vw, 32px) 40px;
  display: flex;
  flex-direction: column;
  gap: 20px;
}

.astr-page-narrow {
  max-width: 920px;
}

.astr-loading-card {
  text-align: center;
  padding: 48px 20px;
}

.astr-card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 20px;
  box-shadow: var(--shadow-soft);
  transition: border-color 150ms ease;
}

.astr-card:hover {
  border-color: var(--border-strong);
}

.astr-card-soft {
  background: var(--surface-soft);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 12px 14px;
}

.astr-row {
  display: flex;
  align-items: center;
  gap: 10px;
}

.astr-between {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}

.astr-wrap {
  flex-wrap: wrap;
}

.astr-grid-3 {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 16px;
}

@media (max-width: 1020px) {
  .astr-grid-3 {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
}

@media (max-width: 680px) {
  .astr-grid-3 {
    grid-template-columns: minmax(0, 1fr);
  }
}

.astr-kpi-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 12px;
}

@media (max-width: 640px) {
  .astr-kpi-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}

.astr-kpi {
  background: var(--surface-soft);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 12px 14px;
}

.astr-kpi-label {
  font-size: 12px;
  color: var(--text-muted);
  font-weight: 500;
}

.astr-kpi-value {
  margin-top: 4px;
  font-size: 20px;
  font-weight: 600;
  line-height: 1.2;
  font-variant-numeric: tabular-nums;
}

.astr-title {
  margin: 0;
  font-size: 20px;
  font-weight: 600;
  color: var(--text-primary);
  line-height: 1.3;
}

.astr-subtitle {
  margin: 6px 0 0;
  font-size: 14px;
  color: var(--text-secondary);
  line-height: 1.55;
}

.astr-card-title {
  margin: 0;
  font-size: 16px;
  font-weight: 600;
  color: var(--text-primary);
}

.astr-mono {
  font-family: var(--font-mono);
  font-size: 12px;
}

.astr-muted {
  color: var(--text-muted);
  font-size: 12px;
}

.astr-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface-muted);
  color: var(--text-secondary);
  padding: 2px 10px;
  font-size: 12px;
  font-weight: 500;
  line-height: 1.4;
  white-space: nowrap;
}

.astr-badge-accent {
  border-color: color-mix(in srgb, var(--accent) 26%, transparent);
  background: var(--accent-soft);
  color: var(--accent);
}

.astr-badge-success {
  border-color: color-mix(in srgb, var(--success) 26%, transparent);
  background: var(--success-soft);
  color: var(--success);
}

.astr-badge-warning {
  border-color: color-mix(in srgb, var(--warning) 26%, transparent);
  background: var(--warning-soft);
  color: var(--warning);
}

.astr-badge-danger {
  border-color: color-mix(in srgb, var(--danger) 26%, transparent);
  background: var(--danger-soft);
  color: var(--danger);
}

.astr-dot {
  width: 6px;
  height: 6px;
  border-radius: 999px;
  background: currentColor;
  flex-shrink: 0;
}

.astr-dot-pulse {
  animation: astrPulse 1.8s ease-in-out infinite;
}

@keyframes astrPulse {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.4; }
}

.astr-switch {
  position: relative;
  display: inline-flex;
  align-items: center;
  width: 40px;
  height: 22px;
  padding: 2px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface-muted);
  cursor: pointer;
  transition: background-color 150ms ease, border-color 150ms ease;
  flex-shrink: 0;
}

.astr-switch[data-checked='true'] {
  background: var(--btn-primary-bg);
  border-color: transparent;
}

.astr-switch:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}

.astr-switch-thumb {
  width: 16px;
  height: 16px;
  border-radius: 999px;
  background: var(--surface);
  box-shadow: var(--shadow-soft);
  transform: translateX(0);
  transition: transform 150ms ease;
}

.astr-switch[data-checked='true'] .astr-switch-thumb {
  transform: translateX(18px);
}

.astr-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text-primary);
  padding: 7px 13px;
  font-family: inherit;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: background-color 140ms ease, border-color 140ms ease, opacity 140ms ease;
}

.astr-btn:hover:not(:disabled) {
  background: var(--surface-muted);
  border-color: var(--border-strong);
}

.astr-btn:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}

.astr-btn-primary {
  border-color: transparent;
  background: var(--btn-primary-bg);
  color: var(--btn-primary-fg);
}

.astr-btn-primary:hover:not(:disabled) {
  background: var(--btn-primary-bg);
  border-color: transparent;
  opacity: 0.9;
}

.astr-btn-danger {
  border-color: color-mix(in srgb, var(--danger) 30%, transparent);
  background: var(--danger-soft);
  color: var(--danger);
}

.astr-btn-danger:hover:not(:disabled) {
  background: color-mix(in srgb, var(--danger) 18%, var(--danger-soft));
}

.astr-btn-ghost {
  border-color: transparent;
  background: transparent;
  color: var(--text-secondary);
}

.astr-btn-ghost:hover:not(:disabled) {
  background: var(--surface-muted);
  color: var(--text-primary);
}

.astr-btn-sm {
  padding: 5px 10px;
  font-size: 12px;
}

.astr-tabs {
  display: inline-flex;
  gap: 4px;
  padding: 4px;
  border-radius: 10px;
  border: 1px solid var(--border);
  background: var(--surface-soft);
}

.astr-tab {
  border: none;
  background: transparent;
  color: var(--text-secondary);
  border-radius: 7px;
  padding: 6px 14px;
  font-family: inherit;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: background-color 140ms ease, color 140ms ease;
}

.astr-tab[data-active='true'] {
  background: var(--surface);
  color: var(--text-primary);
  font-weight: 600;
  box-shadow: var(--shadow-soft);
}

.astr-input,
.astr-select {
  width: 100%;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text-primary);
  padding: 8px 11px;
  font-family: inherit;
  font-size: 13px;
  outline: none;
  transition: border-color 140ms ease;
}

.astr-input:focus,
.astr-select:focus {
  border-color: var(--border-strong);
}

.astr-field {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.astr-label {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-secondary);
}

.astr-alert {
  border-radius: 10px;
  border: 1px solid var(--border);
  padding: 10px 14px;
  font-size: 13px;
  line-height: 1.5;
  word-break: break-word;
}

.astr-alert-error {
  border-color: color-mix(in srgb, var(--danger) 30%, transparent);
  background: var(--danger-soft);
  color: var(--danger);
}

.astr-alert-warning {
  border-color: color-mix(in srgb, var(--warning) 30%, transparent);
  background: var(--warning-soft);
  color: var(--warning);
}

.astr-alert-success {
  border-color: color-mix(in srgb, var(--success) 30%, transparent);
  background: var(--success-soft);
  color: var(--success);
}

.astr-kv-list {
  display: flex;
  flex-direction: column;
  gap: 7px;
  background: var(--surface-soft);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 11px 13px;
  margin: 0;
}

.astr-kv-row {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  font-size: 13px;
}

.astr-kv-key {
  color: var(--text-muted);
  flex-shrink: 0;
}

.astr-kv-val {
  color: var(--text-primary);
  font-weight: 500;
  text-align: right;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.astr-tags {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.astr-tag {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text-primary);
  padding: 3px 8px;
  font-family: var(--font-mono);
  font-size: 12px;
}

.astr-tag-remove {
  border: none;
  background: transparent;
  color: var(--text-muted);
  cursor: pointer;
  padding: 0 2px;
  font-size: 13px;
  line-height: 1;
}

.astr-tag-remove:hover {
  color: var(--danger);
}

.astr-drawer-backdrop {
  position: fixed;
  inset: 0;
  z-index: 1000;
  background: var(--overlay-backdrop);
  backdrop-filter: blur(5px);
  display: flex;
  justify-content: flex-end;
}

.astr-drawer {
  width: min(560px, 100vw);
  height: 100%;
  background: var(--surface);
  border-left: 1px solid var(--border);
  box-shadow: var(--shadow-surface-lg);
  display: flex;
  flex-direction: column;
}

.astr-drawer-header {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
  padding: 16px 20px;
  border-bottom: 1px solid var(--border);
}

.astr-drawer-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 18px 20px;
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.astr-drawer-footer {
  padding: 14px 20px;
  border-top: 1px solid var(--border);
  background: var(--surface-soft);
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}

.astr-panel {
  overflow: hidden;
  border-radius: 12px;
  border: 1px solid var(--border);
  background: var(--surface);
  box-shadow: var(--shadow-soft);
}

.astr-panel-head {
  padding: 12px 18px;
  border-bottom: 1px solid var(--border);
  background: var(--surface-soft);
}

.astr-panel-head-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary);
}

.astr-panel-head-desc {
  margin-top: 2px;
  font-size: 12px;
  color: var(--text-muted);
}

.astr-panel-meta {
  min-width: 0;
  flex: 1;
}

.astr-panel-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--text-primary);
}

.astr-panel-hint {
  margin-top: 3px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-muted);
}

.astr-row-controls {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
}

.astr-input-narrow {
  width: 160px;
  max-width: 100%;
}

.astr-input-wide {
  width: 260px;
  max-width: 100%;
}

.astr-panel-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 14px 16px;
  border-top: 1px solid var(--border);
}

.astr-panel-row:first-child,
.astr-panel-head + .astr-panel-row {
  border-top: none;
}

.astr-option-row {
  cursor: pointer;
  transition: background-color 140ms ease;
}

.astr-option-row:hover {
  background: var(--surface-muted);
}

.astr-option-row[data-selected='true'] {
  background: color-mix(in srgb, var(--surface-muted) 65%, transparent);
}

.astr-panel-footer {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: 10px;
  padding: 12px 16px;
  border-top: 1px solid var(--border);
  background: var(--surface-soft);
}

@media (max-width: 640px) {
  .astr-panel-row {
    flex-direction: column;
    align-items: stretch;
  }
  .astr-row-controls,
  .astr-input-narrow,
  .astr-input-wide {
    width: 100%;
  }
}
"#;

const ASTRCODE_BRIDGE_JS: &str = r#"(function () {
  if (window.astrcode) return;

  var pending = new Map();
  var seq = 0;
  var currentTheme = { resolvedTheme: 'light', tokens: {} };
  var themeListeners = new Set();

  function applyTheme(themePayload) {
    if (!themePayload) return;
    currentTheme = {
      resolvedTheme: themePayload.resolvedTheme === 'dark' ? 'dark' : 'light',
      tokens: themePayload.tokens || {},
    };
    var root = document.documentElement;
    root.setAttribute('data-theme', currentTheme.resolvedTheme);
    var entries = Object.entries(currentTheme.tokens);
    for (var i = 0; i < entries.length; i += 1) {
      var key = entries[i][0];
      var val = entries[i][1];
      if (typeof key === 'string' && key.indexOf('--') === 0 && typeof val === 'string') {
        root.style.setProperty(key, val);
      }
    }
    themeListeners.forEach(function (fn) {
      try {
        fn(currentTheme);
      } catch (_err) {}
    });
  }

  window.addEventListener('message', function (event) {
    var data = event.data;
    if (!data || data.__astrcodeBridge !== 1) return;
    if (data.type === 'theme') {
      applyTheme(data);
      return;
    }
    if (data.type === 'response' && data.id != null) {
      var entry = pending.get(data.id);
      if (!entry) return;
      pending.delete(data.id);
      if (data.ok) {
        entry.resolve(data.data);
      } else {
        entry.reject(new Error(data.error || 'AstrCode bridge request failed'));
      }
    }
  });

  function callHost(action, payload) {
    return new Promise(function (resolve, reject) {
      var id = 'req-' + String(++seq);
      var timer = window.setTimeout(function () {
        if (pending.has(id)) {
          pending.delete(id);
          reject(new Error('AstrCode host bridge timed out'));
        }
      }, 30000);
      pending.set(id, {
        resolve: function (val) {
          window.clearTimeout(timer);
          resolve(val);
        },
        reject: function (err) {
          window.clearTimeout(timer);
          reject(err);
        },
      });
      window.parent.postMessage(
        { __astrcodeBridge: 1, type: 'request', id: id, action: action, payload: payload || {} },
        '*'
      );
    });
  }

  function appendChildSafe(parent, child) {
    if (child == null || child === false) return;
    if (typeof child === 'string' || typeof child === 'number') {
      parent.appendChild(document.createTextNode(String(child)));
    } else {
      parent.appendChild(child);
    }
  }

  function createEl(tag, attrs) {
    var node = document.createElement(tag);
    if (attrs) {
      var keys = Object.keys(attrs);
      for (var i = 0; i < keys.length; i += 1) {
        var key = keys[i];
        var val = attrs[key];
        if (val == null || val === false) continue;
        if (key === 'className') {
          node.className = val;
        } else if (key === 'text') {
          node.textContent = String(val);
        } else if (key === 'style' && typeof val === 'object') {
          Object.assign(node.style, val);
        } else if (key.indexOf('on') === 0 && typeof val === 'function') {
          node.addEventListener(key.slice(2).toLowerCase(), val);
        } else if (key === 'checked') {
          node.checked = Boolean(val);
        } else if (key === 'value') {
          node.value = String(val);
        } else if (key === 'disabled') {
          node.disabled = Boolean(val);
        } else if (key === 'title') {
          node.title = String(val);
        } else if (key === 'ariaLabel') {
          node.setAttribute('aria-label', String(val));
        } else if (
          key === 'type' ||
          key === 'name' ||
          key === 'placeholder' ||
          key === 'min' ||
          key === 'max' ||
          key === 'step' ||
          key === 'autocomplete' ||
          key === 'role' ||
          key.indexOf('aria-') === 0 ||
          key.indexOf('data-') === 0
        ) {
          node.setAttribute(key, String(val));
        }
      }
    }
    for (var j = 2; j < arguments.length; j += 1) {
      var child = arguments[j];
      if (child == null || child === false) continue;
      if (Array.isArray(child)) {
        for (var k = 0; k < child.length; k += 1) {
          appendChildSafe(node, child[k]);
        }
      } else {
        appendChildSafe(node, child);
      }
    }
    return node;
  }

  function createBadge(text, variant, dot, pulse) {
    var cls = 'astr-badge';
    if (variant && variant !== 'neutral') {
      cls += ' astr-badge-' + variant;
    }
    return createEl(
      'span',
      { className: cls },
      dot ? createEl('span', { className: 'astr-dot' + (pulse ? ' astr-dot-pulse' : '') }) : null,
      text
    );
  }

  function createSwitch(checked, onToggle, disabled, ariaLabel) {
    var isChecked = Boolean(checked);
    return createEl(
      'button',
      {
        type: 'button',
        role: 'switch',
        'aria-checked': isChecked ? 'true' : 'false',
        'data-checked': isChecked ? 'true' : 'false',
        className: 'astr-switch',
        disabled: Boolean(disabled),
        ariaLabel: ariaLabel || '开关',
        onClick: function () {
          if (!disabled && onToggle) onToggle(!isChecked);
        },
      },
      createEl('span', { className: 'astr-switch-thumb' })
    );
  }

  function createAlert(feedback) {
    if (!feedback || !feedback.message) return null;
    var variant =
      feedback.kind === 'error'
        ? 'astr-alert-error'
        : feedback.kind === 'warning'
          ? 'astr-alert-warning'
          : 'astr-alert-success';
    return createEl('div', {
      className: 'astr-alert ' + variant,
      text: feedback.message,
    });
  }

  function createLoadingCard(message) {
    return createEl(
      'div',
      { className: 'astr-card astr-loading-card' },
      createEl('span', { className: 'astr-muted', text: message || '正在加载...' })
    );
  }

  function formatError(err) {
    return err && err.message ? err.message : String(err);
  }

  window.astrcode = {
    api: function (method, path, body) {
      return callHost('api', { method: method, path: path, body: body });
    },
    config: {
      get: function () {
        return callHost('config.get', {});
      },
      update: function (patch) {
        return callHost('config.update', { body: patch });
      },
      reload: function () {
        return callHost('config.reload', {});
      },
    },
    host: {
      openSession: function (sessionId) {
        return callHost('host.openSession', { sessionId: sessionId });
      },
      openPlugins: function () {
        return callHost('host.openPlugins', {});
      },
      copyText: function (text) {
        return callHost('host.copyText', { text: String(text || '') });
      },
    },
    theme: {
      get: function () {
        return currentTheme;
      },
      onChange: function (fn) {
        themeListeners.add(fn);
        return function () {
          themeListeners.delete(fn);
        };
      },
    },
    ui: {
      el: createEl,
      badge: createBadge,
      switch: createSwitch,
      alert: createAlert,
      loadingCard: createLoadingCard,
      formatError: formatError,
    },
  };

  window.parent.postMessage({ __astrcodeBridge: 1, type: 'ready' }, '*');
})();
"#;

pub(in crate::http) async fn serve_css() -> Response<Body> {
    asset_response("text/css; charset=utf-8", ASTRCODE_UI_CSS.as_bytes())
}

pub(in crate::http) async fn serve_bridge_js() -> Response<Body> {
    asset_response(
        "application/javascript; charset=utf-8",
        ASTRCODE_BRIDGE_JS.as_bytes(),
    )
}

fn asset_response(content_type: &'static str, bytes: &'static [u8]) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
