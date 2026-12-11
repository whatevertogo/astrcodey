(function () {
  if (window.astrcode) return;

  var pending = new Map();
  var seq = 0;
  var currentTheme = { resolvedTheme: 'light', tokens: {} };
  var themeListeners = new Set();
  var LOOPBACK_ORIGIN_RE = /^https?:\/\/(?:localhost|127\.0\.0\.1|\[::1\])(?::\d{1,5})?$/i;
  var TAURI_ORIGINS = {
    'tauri://localhost': true,
    'http://tauri.localhost': true,
    'https://tauri.localhost': true,
  };

  function resolveInitialExpectedOrigin() {
    if (document.referrer) {
      try {
        var refOrigin = new URL(document.referrer).origin;
        if (refOrigin && refOrigin !== 'null') {
          return refOrigin;
        }
      } catch (_err) {}
    }
    return null;
  }

  var expectedOrigin = resolveInitialExpectedOrigin();

  function isAllowedHostOrigin(origin) {
    if (typeof origin !== 'string' || !origin || origin === 'null') {
      return false;
    }
    if (expectedOrigin) {
      return origin === expectedOrigin;
    }
    if (TAURI_ORIGINS[origin] || LOOPBACK_ORIGIN_RE.test(origin)) {
      return true;
    }
    if (window.location && window.location.origin && window.location.origin !== 'null') {
      return origin === window.location.origin;
    }
    return false;
  }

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
    if (!window.parent || window.parent === window || event.source !== window.parent) {
      return;
    }
    if (!isAllowedHostOrigin(event.origin)) {
      return;
    }
    if (!expectedOrigin) {
      expectedOrigin = event.origin;
    }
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

  function postToParent(message) {
    if (!window.parent || window.parent === window) {
      return false;
    }
    var targetOrigin = expectedOrigin || '*';
    window.parent.postMessage(message, targetOrigin);
    return true;
  }

  function callHost(action, payload) {
    return new Promise(function (resolve, reject) {
      if (!window.parent || window.parent === window) {
        reject(new Error('AstrCode host bridge requires an embedded parent window'));
        return;
      }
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
      postToParent({
        __astrcodeBridge: 1,
        type: 'request',
        id: id,
        action: action,
        payload: payload || {},
      });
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
      getContext: function () {
        return callHost('host.getContext', {});
      },
      openSession: function (sessionId) {
        return callHost('host.openSession', { sessionId: sessionId });
      },
      openFile: function (path, lineStart, lineEnd) {
        return callHost('host.openFile', {
          path: path,
          lineStart: lineStart,
          lineEnd: lineEnd,
        });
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

  postToParent({ __astrcodeBridge: 1, type: 'ready' });
})();
