(function () {
  'use strict';

  var astrcode = window.astrcode;

  var PRESETS = [
    { label: '不限制', value: '' },
    { label: '30 秒', value: '30' },
    { label: '120 秒', value: '120' },
    { label: '300 秒', value: '300' },
    { label: '600 秒', value: '600' },
  ];

  var state = {
    config: null,
    shellTimeoutSecs: '',
    loading: true,
    busyAction: null,
    feedback: null,
  };

  function maxTimeoutSecs() {
    var limit = state.config && Number(state.config.maxShellTimeoutSecs);
    return Number.isInteger(limit) && limit > 0 ? limit : 600;
  }

  function syncFormFromConfig(cfg) {
    if (!cfg || cfg.shellTimeoutSecs == null) {
      state.shellTimeoutSecs = '';
    } else {
      state.shellTimeoutSecs = String(cfg.shellTimeoutSecs);
    }
  }

  function buildPatch() {
    var raw = String(state.shellTimeoutSecs || '').trim();
    if (!raw) {
      return { clearShellTimeoutSecs: true };
    }
    var value = Number(raw);
    var max = maxTimeoutSecs();
    if (!Number.isInteger(value) || value < 1 || value > max) {
      throw new Error('默认 Shell 超时必须是 1 到 ' + max + ' 之间的整数（秒），或留空表示不限制');
    }
    return { shellTimeoutSecs: value };
  }

  function el(tag, attrs) {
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
        } else if (key === 'value') {
          node.value = String(val);
        } else if (key === 'disabled') {
          node.disabled = Boolean(val);
        } else if (
          key === 'type' ||
          key === 'placeholder' ||
          key === 'min' ||
          key === 'max' ||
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

  function appendChildSafe(parent, child) {
    if (child == null || child === false) return;
    if (typeof child === 'string' || typeof child === 'number') {
      parent.appendChild(document.createTextNode(String(child)));
    } else {
      parent.appendChild(child);
    }
  }

  async function loadConfig() {
    state.loading = true;
    state.feedback = null;
    render();
    try {
      var cfg = await astrcode.config.get();
      state.config = cfg;
      syncFormFromConfig(cfg);
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '加载编码工具配置失败：' + (err && err.message ? err.message : String(err)),
      };
    } finally {
      state.loading = false;
      render();
    }
  }

  async function handleSave() {
    if (state.busyAction) return;
    var patch;
    try {
      patch = buildPatch();
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: err && err.message ? err.message : String(err),
      };
      render();
      return;
    }

    state.busyAction = 'save';
    state.feedback = null;
    render();
    try {
      var res = await astrcode.config.update(patch);
      var nextConfig = res && res.config ? res.config : await astrcode.config.get();
      state.config = nextConfig;
      syncFormFromConfig(nextConfig);
      state.feedback = {
        kind: res && res.warning ? 'warning' : 'success',
        message:
          res && res.warning
            ? '已保存编码工具设置；' + res.warning
            : '已保存编码工具设置',
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: err && err.message ? err.message : String(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  async function handleReload() {
    if (state.busyAction) return;
    state.busyAction = 'reload';
    state.feedback = null;
    render();
    try {
      var cfg = await astrcode.config.reload();
      state.config = cfg;
      syncFormFromConfig(cfg);
      state.feedback = { kind: 'success', message: '已从磁盘重载配置' };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: err && err.message ? err.message : String(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  function renderHeader() {
    var enabled = state.config ? state.config.enabled !== false : true;
    var savedTimeout = state.config && state.config.shellTimeoutSecs;
    var timeoutLabel = savedTimeout != null ? '默认超时 ' + savedTimeout + ' 秒' : '不设默认超时';

    return el(
      'div',
      { className: 'astr-card' },
      el(
        'div',
        { className: 'astr-between astr-wrap' },
        el(
          'div',
          null,
          el(
            'div',
            { className: 'astr-row astr-wrap' },
            el('h1', { className: 'astr-title', text: '编码工具' }),
            el('span', { className: 'astr-badge astr-badge-accent', text: timeoutLabel }),
            el(
              'span',
              {
                className:
                  'astr-badge ' + (enabled ? 'astr-badge-success' : 'astr-badge-warning'),
              },
              el('span', { className: 'astr-dot' }),
              enabled ? '已启用' : '已停用'
            )
          ),
          el('p', {
            className: 'astr-subtitle',
            text: '此界面由 astrcode-coding 插件独立托管，配置内置文件与终端编码工具（read / write / edit / patch / glob / grep / shell）的运行参数。',
          })
        ),
        el(
          'div',
          { className: 'astr-row' },
          el('span', { className: 'astr-mono astr-muted', text: 'astrcode-coding' }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '插件管理',
            onClick: function () {
              astrcode.host.openPlugins();
            },
          })
        )
      )
    );
  }

  function renderPanel(busy) {
    var max = maxTimeoutSecs();
    var saving = state.busyAction === 'save';
    var reloading = state.busyAction === 'reload';
    var currentTrimmed = String(state.shellTimeoutSecs || '').trim();

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'cd-meta' },
          el('div', { className: 'cd-row-title', text: '默认 Shell 命令超时（秒）' }),
          el('div', {
            className: 'cd-row-hint',
            text:
              '当 shell 工具调用未显式指定超时时间时使用的默认截止时间（1–' +
              max +
              ' 秒）；留空表示不设默认超时。',
          }),
          el(
            'div',
            { className: 'cd-presets' },
            PRESETS.map(function (preset) {
              return el('button', {
                type: 'button',
                className: 'cd-preset',
                'data-active': currentTrimmed === preset.value ? 'true' : 'false',
                disabled: busy,
                text: preset.label,
                onClick: function () {
                  state.shellTimeoutSecs = preset.value;
                  state.feedback = null;
                  render();
                },
              });
            })
          )
        ),
        el(
          'div',
          { className: 'cd-controls' },
          el('input', {
            type: 'number',
            min: 1,
            max: max,
            className: 'astr-input cd-input-narrow',
            value: state.shellTimeoutSecs,
            disabled: busy,
            placeholder: '留空表示不限制',
            onInput: function (event) {
              state.shellTimeoutSecs = event.target.value;
              state.feedback = null;
            },
          })
        )
      ),
      el(
        'div',
        { className: 'astr-panel-footer' },
        el('button', {
          type: 'button',
          className: 'astr-btn',
          disabled: busy,
          text: reloading ? '重载中...' : '从磁盘重载',
          onClick: function () {
            void handleReload();
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary',
          disabled: busy,
          text: saving ? '保存中...' : '保存编码工具设置',
          onClick: function () {
            void handleSave();
          },
        })
      )
    );
  }

  function renderFeedback() {
    if (!state.feedback) return null;
    var variant =
      state.feedback.kind === 'error'
        ? 'astr-alert-error'
        : state.feedback.kind === 'warning'
          ? 'astr-alert-warning'
          : 'astr-alert-success';
    return el('div', {
      className: 'astr-alert ' + variant,
      text: state.feedback.message,
    });
  }

  function render() {
    var root = document.getElementById('app');
    if (!root) return;
    root.textContent = '';

    if (state.loading) {
      root.appendChild(
        el(
          'div',
          { className: 'astr-card', style: { textAlign: 'center', padding: '48px 20px' } },
          el('span', { className: 'astr-muted', text: '正在加载编码工具配置...' })
        )
      );
      return;
    }

    var busy = state.busyAction !== null;
    root.appendChild(renderHeader());
    root.appendChild(renderPanel(busy));
    var feedback = renderFeedback();
    if (feedback) root.appendChild(feedback);
  }

  void loadConfig();
})();
