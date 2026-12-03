(function () {
  'use strict';

  var astrcode = window.astrcode;

  var PROVIDER_OPTIONS = [
    {
      value: 'duckduckgo',
      label: 'DuckDuckGo',
      badge: '默认 · 免密钥',
      hint: '无需 API Key，开箱即用',
    },
    {
      value: 'deepseek',
      label: 'DeepSeek 官方搜索',
      badge: 'API Key',
      hint: '独立搜索 API（默认读取 DEEPSEEK_API_KEY），可搭配任意聊天模型，成功返回非空结果的搜索按次计费',
    },
    {
      value: 'brave',
      label: 'Brave Search',
      badge: 'API Key',
      hint: '使用 Brave Web Search API，未配置密钥时回退到 DuckDuckGo',
    },
    {
      value: 'serper',
      label: 'Serper (Google)',
      badge: 'API Key',
      hint: '使用 Serper Google Search API，未配置密钥时回退到 DuckDuckGo',
    },
  ];

  var API_KEY_META = {
    deepseek: {
      providerLabel: 'DeepSeek',
      defaultEnvPlaceholder: 'DEEPSEEK_API_KEY（默认）',
      hasKeyField: 'hasDeepseekApiKey',
      apiKeyField: 'deepseekApiKey',
      clearField: 'clearDeepseekApiKey',
      envField: 'deepseekApiKeyEnv',
    },
    brave: {
      providerLabel: 'Brave Search',
      defaultEnvPlaceholder: '可选，例如 BRAVE_API_KEY',
      hasKeyField: 'hasBraveApiKey',
      apiKeyField: 'braveApiKey',
      clearField: 'clearBraveApiKey',
      envField: 'braveApiKeyEnv',
    },
    serper: {
      providerLabel: 'Serper',
      defaultEnvPlaceholder: '可选，例如 SERPER_API_KEY',
      hasKeyField: 'hasSerperApiKey',
      apiKeyField: 'serperApiKey',
      clearField: 'clearSerperApiKey',
      envField: 'serperApiKeyEnv',
    },
  };

  function defaultForm() {
    return {
      provider: 'duckduckgo',
      deepseekApiKey: '',
      clearDeepseekApiKey: false,
      deepseekApiKeyEnv: '',
      braveApiKey: '',
      clearBraveApiKey: false,
      braveApiKeyEnv: '',
      serperApiKey: '',
      clearSerperApiKey: false,
      serperApiKeyEnv: '',
      defaultMaxResults: '5',
      requestTimeoutSecs: '30',
    };
  }

  function formFromConfig(cfg) {
    if (!cfg || typeof cfg !== 'object') {
      return defaultForm();
    }
    return {
      provider: cfg.provider || 'duckduckgo',
      deepseekApiKey: '',
      clearDeepseekApiKey: false,
      deepseekApiKeyEnv: cfg.deepseekApiKeyEnv || '',
      braveApiKey: '',
      clearBraveApiKey: false,
      braveApiKeyEnv: cfg.braveApiKeyEnv || '',
      serperApiKey: '',
      clearSerperApiKey: false,
      serperApiKeyEnv: cfg.serperApiKeyEnv || '',
      defaultMaxResults: String(cfg.defaultMaxResults != null ? cfg.defaultMaxResults : 5),
      requestTimeoutSecs: String(cfg.requestTimeoutSecs != null ? cfg.requestTimeoutSecs : 30),
    };
  }

  function formToPatch(form) {
    var defaultMaxResults = Number(String(form.defaultMaxResults || '').trim());
    if (!Number.isInteger(defaultMaxResults) || defaultMaxResults < 1 || defaultMaxResults > 20) {
      throw new Error('默认返回条数必须是 1 到 20 之间的整数');
    }
    var requestTimeoutSecs = Number(String(form.requestTimeoutSecs || '').trim());
    if (!Number.isInteger(requestTimeoutSecs) || requestTimeoutSecs <= 0) {
      throw new Error('请求超时时间必须是正整数（秒）');
    }

    var payload = {
      provider: form.provider,
      deepseekApiKeyEnv: String(form.deepseekApiKeyEnv || '').trim(),
      braveApiKeyEnv: String(form.braveApiKeyEnv || '').trim(),
      serperApiKeyEnv: String(form.serperApiKeyEnv || '').trim(),
      defaultMaxResults: defaultMaxResults,
      requestTimeoutSecs: requestTimeoutSecs,
    };

    var deepseekKey = String(form.deepseekApiKey || '').trim();
    if (deepseekKey) payload.deepseekApiKey = deepseekKey;
    if (form.clearDeepseekApiKey) payload.clearDeepseekApiKey = true;

    var braveKey = String(form.braveApiKey || '').trim();
    if (braveKey) payload.braveApiKey = braveKey;
    if (form.clearBraveApiKey) payload.clearBraveApiKey = true;

    var serperKey = String(form.serperApiKey || '').trim();
    if (serperKey) payload.serperApiKey = serperKey;
    if (form.clearSerperApiKey) payload.clearSerperApiKey = true;

    return payload;
  }

  var state = {
    config: null,
    form: defaultForm(),
    loading: true,
    busyAction: null,
    feedback: null,
  };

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
        } else if (key === 'checked') {
          node.checked = Boolean(val);
        } else if (key === 'value') {
          node.value = String(val);
        } else if (key === 'disabled') {
          node.disabled = Boolean(val);
        } else if (
          key === 'type' ||
          key === 'name' ||
          key === 'placeholder' ||
          key === 'min' ||
          key === 'max' ||
          key === 'autocomplete'
        ) {
          node.setAttribute(key, String(val));
        } else if (key.indexOf('data-') === 0) {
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

  function updateForm(patch) {
    Object.assign(state.form, patch);
    state.feedback = null;
    render();
  }

  function activeProviderLabel(provider) {
    for (var i = 0; i < PROVIDER_OPTIONS.length; i += 1) {
      if (PROVIDER_OPTIONS[i].value === provider) return PROVIDER_OPTIONS[i].label;
    }
    return provider || 'DuckDuckGo';
  }

  async function loadConfig() {
    state.loading = true;
    state.feedback = null;
    render();
    try {
      var cfg = await astrcode.config.get();
      state.config = cfg;
      state.form = formFromConfig(cfg);
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '加载网络搜索配置失败：' + (err && err.message ? err.message : String(err)),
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
      patch = formToPatch(state.form);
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
      state.form = formFromConfig(nextConfig);
      state.feedback = {
        kind: res && res.warning ? 'warning' : 'success',
        message:
          res && res.warning
            ? '已保存网络搜索设置；' + res.warning
            : '已保存网络搜索设置',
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
      state.form = formFromConfig(cfg);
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
    var provider = (state.config && state.config.provider) || state.form.provider;
    var keyMeta = API_KEY_META[provider] || null;
    var keyReady = keyMeta ? Boolean(state.config && state.config[keyMeta.hasKeyField]) : true;
    var statusBadge = keyMeta
      ? el(
          'span',
          {
            className:
              'astr-badge ' + (keyReady ? 'astr-badge-success' : 'astr-badge-warning'),
          },
          el('span', { className: 'astr-dot' }),
          keyReady ? '密钥已就绪' : '未配置密钥'
        )
      : el(
          'span',
          { className: 'astr-badge astr-badge-success' },
          el('span', { className: 'astr-dot' }),
          '免密钥可用'
        );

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
            el('h1', { className: 'astr-title', text: '网络搜索' }),
            el('span', {
              className: 'astr-badge astr-badge-accent',
              text: activeProviderLabel(provider),
            }),
            statusBadge
          ),
          el('p', {
            className: 'astr-subtitle',
            text: '此界面由 astrcode-web-tools 插件独立托管，配置 web-search 工具的搜索引擎、API Key、返回条数与超时时间（保存时保留 fetch 配置）。',
          })
        ),
        el(
          'div',
          { className: 'astr-row' },
          el('span', { className: 'astr-mono astr-muted', text: 'astrcode-web-tools' }),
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

  function renderProviderPanel(busy) {
    var rows = PROVIDER_OPTIONS.map(function (option) {
      var checked = state.form.provider === option.value;
      return el(
        'label',
        {
          className: 'astr-panel-row astr-option-row',
          'data-selected': checked ? 'true' : 'false',
        },
        el(
          'div',
          { className: 'ws-meta' },
          el(
            'div',
            { className: 'astr-row astr-wrap' },
            el('span', { className: 'ws-row-title', text: option.label }),
            el('span', { className: 'astr-badge', text: option.badge })
          ),
          el('div', { className: 'ws-row-hint', text: option.hint })
        ),
        el('input', {
          type: 'radio',
          name: 'webSearchProvider',
          className: 'ws-radio',
          value: option.value,
          checked: checked,
          disabled: busy,
          onChange: function () {
            updateForm({ provider: option.value });
          },
        })
      );
    });
    return el('div', { className: 'astr-panel' }, rows);
  }

  function renderApiKeyPanel(busy) {
    var keyMeta = API_KEY_META[state.form.provider];
    if (!keyMeta) return null;

    var cleared = Boolean(state.form[keyMeta.clearField]);
    var hasSavedKey = Boolean(state.config && state.config[keyMeta.hasKeyField]) && !cleared;
    var badgeText = hasSavedKey ? '已就绪' : cleared ? '待清除' : '未配置';
    var badgeVariant = hasSavedKey
      ? 'astr-badge-success'
      : cleared
        ? 'astr-badge-warning'
        : '';

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'ws-meta' },
          el(
            'div',
            { className: 'astr-row astr-wrap' },
            el('span', {
              className: 'ws-row-title',
              text: keyMeta.providerLabel + ' API Key',
            }),
            el('span', {
              className: ('astr-badge ' + badgeVariant).trim(),
              text: badgeText,
            })
          ),
          el('div', {
            className: 'ws-row-hint',
            text: hasSavedKey
              ? '已配置（显式密钥优先于环境变量，已保存的密钥不会回显）'
              : '直接填写密钥，或留空使用下方的环境变量',
          })
        ),
        el(
          'div',
          { className: 'ws-key-controls' },
          el('input', {
            type: 'password',
            autocomplete: 'off',
            className: 'astr-input ws-input-key',
            value: state.form[keyMeta.apiKeyField],
            disabled: busy,
            placeholder: hasSavedKey ? '已配置，留空保留' : '输入 API Key',
            onInput: function (event) {
              var wasCleared = Boolean(state.form[keyMeta.clearField]);
              state.form[keyMeta.apiKeyField] = event.target.value;
              state.form[keyMeta.clearField] = false;
              state.feedback = null;
              if (wasCleared) {
                render();
              }
            },
          }),
          hasSavedKey
            ? el('button', {
                type: 'button',
                className: 'astr-btn astr-btn-danger',
                disabled: busy,
                text: '清除',
                onClick: function () {
                  var patch = {};
                  patch[keyMeta.apiKeyField] = '';
                  patch[keyMeta.clearField] = true;
                  updateForm(patch);
                },
              })
            : null
        )
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'ws-meta' },
          el('div', { className: 'ws-row-title', text: '环境变量名' }),
          el('div', {
            className: 'ws-row-hint',
            text: '当未设置内联 API Key 时，从该环境变量读取密钥',
          })
        ),
        el('input', {
          type: 'text',
          className: 'astr-input ws-input-key',
          value: state.form[keyMeta.envField],
          disabled: busy,
          placeholder: keyMeta.defaultEnvPlaceholder,
          onInput: function (event) {
            state.form[keyMeta.envField] = event.target.value;
            state.feedback = null;
          },
        })
      )
    );
  }

  function renderBehaviorPanel(busy) {
    var saving = state.busyAction === 'save';
    var reloading = state.busyAction === 'reload';

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'ws-meta' },
          el('div', { className: 'ws-row-title', text: '默认返回条数' }),
          el('div', {
            className: 'ws-row-hint',
            text: '单次搜索未显式指定 maxResults 时的默认结果数量（1–20）',
          })
        ),
        el('input', {
          type: 'number',
          min: 1,
          max: 20,
          className: 'astr-input ws-input-narrow',
          value: state.form.defaultMaxResults,
          disabled: busy,
          onInput: function (event) {
            state.form.defaultMaxResults = event.target.value;
            state.feedback = null;
          },
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'ws-meta' },
          el('div', { className: 'ws-row-title', text: '请求超时（秒）' }),
          el('div', {
            className: 'ws-row-hint',
            text: '网页搜索请求的超时时间',
          })
        ),
        el('input', {
          type: 'number',
          min: 1,
          className: 'astr-input ws-input-narrow',
          value: state.form.requestTimeoutSecs,
          disabled: busy,
          onInput: function (event) {
            state.form.requestTimeoutSecs = event.target.value;
            state.feedback = null;
          },
        })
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
          text: saving ? '保存中...' : '保存搜索设置',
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
          el('span', { className: 'astr-muted', text: '正在加载网络搜索配置...' })
        )
      );
      return;
    }

    var busy = state.busyAction !== null;
    root.appendChild(renderHeader());
    root.appendChild(renderProviderPanel(busy));
    var apiKeyPanel = renderApiKeyPanel(busy);
    if (apiKeyPanel) root.appendChild(apiKeyPanel);
    root.appendChild(renderBehaviorPanel(busy));
    var feedback = renderFeedback();
    if (feedback) root.appendChild(feedback);
  }

  void loadConfig();
})();
