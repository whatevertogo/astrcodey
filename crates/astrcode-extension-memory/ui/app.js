(function () {
  'use strict';

  var astrcode = window.astrcode;

  var DEFAULTS = {
    maxContexts: 10,
    autoExtract: true,
    autoExtractAfterSave: true,
    maxChangedSessions: 5,
    minConversationChars: 200,
    maxContextAgeDays: 90,
    injectProjectMemoriesPerTurn: true,
    maxInjectedProjectMemories: 5,
    minProjectMemoryScore: 0.35,
    maxInjectedMemoryChars: 1500,
    minRecallQueryChars: 12,
  };

  function defaultForm(enabled) {
    return {
      enabled: Boolean(enabled),
      autoExtract: DEFAULTS.autoExtract,
      autoExtractAfterSave: DEFAULTS.autoExtractAfterSave,
      maxContexts: String(DEFAULTS.maxContexts),
      maxChangedSessions: String(DEFAULTS.maxChangedSessions),
      minConversationChars: String(DEFAULTS.minConversationChars),
      maxContextAgeDays: String(DEFAULTS.maxContextAgeDays),
      injectProjectMemoriesPerTurn: DEFAULTS.injectProjectMemoriesPerTurn,
      maxInjectedProjectMemories: String(DEFAULTS.maxInjectedProjectMemories),
      minProjectMemoryScore: String(DEFAULTS.minProjectMemoryScore),
      maxInjectedMemoryChars: String(DEFAULTS.maxInjectedMemoryChars),
      minRecallQueryChars: String(DEFAULTS.minRecallQueryChars),
    };
  }

  function formFromConfig(cfg) {
    if (!cfg || typeof cfg !== 'object') {
      return defaultForm(false);
    }
    return {
      enabled: Boolean(cfg.enabled),
      autoExtract: cfg.autoExtract !== undefined ? Boolean(cfg.autoExtract) : DEFAULTS.autoExtract,
      autoExtractAfterSave:
        cfg.autoExtractAfterSave !== undefined
          ? Boolean(cfg.autoExtractAfterSave)
          : DEFAULTS.autoExtractAfterSave,
      maxContexts: String(cfg.maxContexts != null ? cfg.maxContexts : DEFAULTS.maxContexts),
      maxChangedSessions: String(
        cfg.maxChangedSessions != null ? cfg.maxChangedSessions : DEFAULTS.maxChangedSessions
      ),
      minConversationChars: String(
        cfg.minConversationChars != null ? cfg.minConversationChars : DEFAULTS.minConversationChars
      ),
      maxContextAgeDays: String(
        cfg.maxContextAgeDays != null ? cfg.maxContextAgeDays : DEFAULTS.maxContextAgeDays
      ),
      injectProjectMemoriesPerTurn:
        cfg.injectProjectMemoriesPerTurn !== undefined
          ? Boolean(cfg.injectProjectMemoriesPerTurn)
          : DEFAULTS.injectProjectMemoriesPerTurn,
      maxInjectedProjectMemories: String(
        cfg.maxInjectedProjectMemories != null
          ? cfg.maxInjectedProjectMemories
          : DEFAULTS.maxInjectedProjectMemories
      ),
      minProjectMemoryScore: String(
        cfg.minProjectMemoryScore != null
          ? cfg.minProjectMemoryScore
          : DEFAULTS.minProjectMemoryScore
      ),
      maxInjectedMemoryChars: String(
        cfg.maxInjectedMemoryChars != null
          ? cfg.maxInjectedMemoryChars
          : DEFAULTS.maxInjectedMemoryChars
      ),
      minRecallQueryChars: String(
        cfg.minRecallQueryChars != null ? cfg.minRecallQueryChars : DEFAULTS.minRecallQueryChars
      ),
    };
  }

  function parseInteger(raw, label, min) {
    var text = String(raw || '').trim();
    if (!text) {
      throw new Error(label + ' 不能为空');
    }
    var value = Number(text);
    if (!Number.isInteger(value) || value < min) {
      throw new Error(label + ' 必须是大于等于 ' + min + ' 的整数');
    }
    return value;
  }

  function parseScore(raw) {
    var text = String(raw || '').trim();
    if (!text) {
      throw new Error('最低相关性阈值不能为空');
    }
    var value = Number(text);
    if (!Number.isFinite(value) || value < 0 || value > 1) {
      throw new Error('最低相关性阈值必须是 0 到 1 之间的数值');
    }
    return value;
  }

  function formToPatch(form) {
    return {
      enabled: Boolean(form.enabled),
      autoExtract: Boolean(form.autoExtract),
      autoExtractAfterSave: Boolean(form.autoExtractAfterSave),
      maxContexts: parseInteger(form.maxContexts, '每作用域保留上下文上限', 1),
      maxChangedSessions: parseInteger(form.maxChangedSessions, '单次最多处理会话数', 1),
      minConversationChars: parseInteger(form.minConversationChars, '最短提取对话长度', 0),
      maxContextAgeDays: parseInteger(form.maxContextAgeDays, '上下文保留天数', 1),
      injectProjectMemoriesPerTurn: Boolean(form.injectProjectMemoriesPerTurn),
      maxInjectedProjectMemories: parseInteger(
        form.maxInjectedProjectMemories,
        '每轮最多注入条数',
        1
      ),
      minProjectMemoryScore: parseScore(form.minProjectMemoryScore),
      maxInjectedMemoryChars: parseInteger(form.maxInjectedMemoryChars, '单次注入最大字符数', 1),
      minRecallQueryChars: parseInteger(form.minRecallQueryChars, '触发召回的最短对话长度', 0),
    };
  }

  var state = {
    config: null,
    form: defaultForm(false),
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
        } else if (key === 'value') {
          node.value = String(val);
        } else if (key === 'disabled') {
          node.disabled = Boolean(val);
        } else if (
          key === 'type' ||
          key === 'role' ||
          key === 'aria-checked' ||
          key === 'min' ||
          key === 'max' ||
          key === 'step' ||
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

  function renderSwitch(checked, disabled, onToggle) {
    return el(
      'button',
      {
        type: 'button',
        role: 'switch',
        'aria-checked': checked ? 'true' : 'false',
        'data-checked': checked ? 'true' : 'false',
        className: 'astr-switch',
        disabled: disabled,
        onClick: onToggle,
      },
      el('span', { className: 'astr-switch-thumb' })
    );
  }

  function renderSwitchRow(title, hint, field, busy) {
    var checked = Boolean(state.form[field]);
    return el(
      'div',
      { className: 'astr-panel-row' },
      el(
        'div',
        { className: 'mem-meta' },
        el('div', { className: 'mem-row-title', text: title }),
        el('div', { className: 'mem-row-hint', text: hint })
      ),
      renderSwitch(checked, busy, function () {
        state.form[field] = !state.form[field];
        state.feedback = null;
        render();
      })
    );
  }

  function renderNumberRow(title, hint, field, opts, busy) {
    return el(
      'div',
      { className: 'astr-panel-row' },
      el(
        'div',
        { className: 'mem-meta' },
        el('div', { className: 'mem-row-title', text: title }),
        el('div', { className: 'mem-row-hint', text: hint })
      ),
      el('input', {
        type: 'number',
        min: opts.min,
        max: opts.max,
        step: opts.step,
        className: 'astr-input mem-input-narrow',
        value: state.form[field],
        disabled: busy,
        onInput: function (event) {
          state.form[field] = event.target.value;
          state.feedback = null;
        },
      })
    );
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
        message: '加载持久化记忆配置失败：' + (err && err.message ? err.message : String(err)),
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
            ? '已保存持久化记忆设置；' + res.warning
            : '已保存持久化记忆设置',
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

  function handleResetDefaults() {
    if (state.busyAction) return;
    state.form = defaultForm(state.form.enabled);
    state.feedback = {
      kind: 'warning',
      message: '已填入推荐默认值，点击「保存记忆设置」后生效',
    };
    render();
  }

  function renderHeader() {
    var enabled = Boolean(state.config && state.config.enabled);
    var autoExtract = state.config ? state.config.autoExtract !== false : true;
    var perTurn = state.config ? state.config.injectProjectMemoriesPerTurn !== false : true;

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
            el('h1', { className: 'astr-title', text: '持久化记忆' }),
            el(
              'span',
              {
                className:
                  'astr-badge ' + (enabled ? 'astr-badge-success' : 'astr-badge-warning'),
              },
              el('span', { className: 'astr-dot' }),
              enabled ? '已启用' : '已停用'
            ),
            el('span', {
              className: 'astr-badge',
              text: autoExtract ? '自动提取：开' : '自动提取：关',
            }),
            el('span', {
              className: 'astr-badge',
              text: perTurn ? '每轮注入：开' : '每轮注入：关',
            })
          ),
          el('p', {
            className: 'astr-subtitle',
            text: '此界面由 astrcode.memory 插件独立托管，管理跨项目用户偏好与项目级记忆的自动提取、保留周期与每轮召回注入策略。',
          })
        ),
        el(
          'div',
          { className: 'astr-row' },
          el('span', { className: 'astr-mono astr-muted', text: 'astrcode.memory' }),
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

  function renderExtractionPanel(busy) {
    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'mem-section-head' },
        el('div', { className: 'mem-section-title', text: '启用状态与自动提取' }),
        el('div', {
          className: 'mem-section-desc',
          text: '控制记忆插件开关及从历史会话中自动整理记忆的频率与保留上限',
        })
      ),
      renderSwitchRow(
        '启用持久化记忆扩展',
        '控制 astrcode.memory 扩展是否随宿主运行；停用后配置仍会保留在 config.toml',
        'enabled',
        busy
      ),
      renderSwitchRow(
        '会话启动时自动提取',
        '在 SessionStart 时后台扫描发生变化的会话记录并更新记忆索引',
        'autoExtract',
        busy
      ),
      renderSwitchRow(
        'memory_save 后后台同步',
        '主动保存记忆后触发一次变更会话的增量提取同步',
        'autoExtractAfterSave',
        busy
      ),
      renderNumberRow(
        '每作用域保留上下文上限',
        '用户级与项目级记忆各自最多保留的上下文索引条目数（≥ 1）',
        'maxContexts',
        { min: 1 },
        busy
      ),
      renderNumberRow(
        '单次最多处理会话数',
        '每轮提取管线最多扫描的变更会话数量（≥ 1）',
        'maxChangedSessions',
        { min: 1 },
        busy
      ),
      renderNumberRow(
        '最短提取对话长度（字符）',
        '对话总字符数低于此值时跳过自动提取（0 表示不跳过）',
        'minConversationChars',
        { min: 0 },
        busy
      ),
      renderNumberRow(
        '上下文保留天数',
        '自动清理超过该天数的历史 contexts/ 文件（≥ 1）',
        'maxContextAgeDays',
        { min: 1 },
        busy
      )
    );
  }

  function renderRecallPanel(busy) {
    var saving = state.busyAction === 'save';
    var reloading = state.busyAction === 'reload';

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'mem-section-head' },
        el('div', { className: 'mem-section-title', text: '每轮项目记忆召回与注入' }),
        el('div', {
          className: 'mem-section-desc',
          text: '在 TurnEnd 对当前对话做相关性排序，并在下一轮首次模型请求时注入最相关的项目记忆',
        })
      ),
      renderSwitchRow(
        '每轮自动注入项目记忆',
        '根据上一轮对话召回高相关项目事实并注入到下一次模型上下文',
        'injectProjectMemoriesPerTurn',
        busy
      ),
      renderNumberRow(
        '每轮最多注入条数',
        '单轮最多注入的项目记忆数量（≥ 1）',
        'maxInjectedProjectMemories',
        { min: 1 },
        busy
      ),
      renderNumberRow(
        '最低相关性阈值（0–1）',
        '相关性得分低于此阈值的项目记忆不会被注入',
        'minProjectMemoryScore',
        { min: 0, max: 1, step: '0.05' },
        busy
      ),
      renderNumberRow(
        '单次注入最大字符数',
        '单轮注入项目记忆块的总字符数预算（≥ 1）',
        'maxInjectedMemoryChars',
        { min: 1 },
        busy
      ),
      renderNumberRow(
        '触发召回的最短对话长度（字符）',
        '当轮交互文本短于此值时跳过项目记忆召回（0 表示始终尝试）',
        'minRecallQueryChars',
        { min: 0 },
        busy
      ),
      el(
        'div',
        { className: 'astr-panel-footer' },
        el('button', {
          type: 'button',
          className: 'astr-btn',
          disabled: busy,
          text: '恢复默认值',
          onClick: handleResetDefaults,
        }),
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
          text: saving ? '保存中...' : '保存记忆设置',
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
          el('span', { className: 'astr-muted', text: '正在加载持久化记忆配置...' })
        )
      );
      return;
    }

    var busy = state.busyAction !== null;
    root.appendChild(renderHeader());
    root.appendChild(renderExtractionPanel(busy));
    root.appendChild(renderRecallPanel(busy));
    var feedback = renderFeedback();
    if (feedback) root.appendChild(feedback);
  }

  void loadConfig();
})();
