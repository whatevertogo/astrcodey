(function () {
  'use strict';

  var astrcode = window.astrcode;
  var ui = astrcode.ui;
  var el = ui.el;

  var CRON_PRESETS = [
    { label: '每 30 分钟', value: '*/30 * * * *' },
    { label: '每小时', value: '0 * * * *' },
    { label: '每天 09:00', value: '0 9 * * *' },
    { label: '工作日 09:00', value: '0 9 * * 1-5' },
    { label: '每周一 09:00', value: '0 9 * * 1' },
  ];

  var state = {
    rules: [],
    runs: [],
    loading: true,
    busy: false,
    feedback: null,
    form: {
      name: '',
      cronExpr: '0 9 * * *',
      workingDir: '',
      prompt: '',
    },
  };

  async function loadOverview() {
    state.loading = true;
    render();
    try {
      var data = await astrcode.api('GET', '/overview');
      state.rules = Array.isArray(data && data.rules) ? data.rules : [];
      state.runs = Array.isArray(data && data.runs) ? data.runs : [];
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
    } finally {
      state.loading = false;
      render();
    }
  }

  async function handleCreate() {
    if (state.busy) return;
    state.busy = true;
    state.feedback = null;
    render();
    try {
      await astrcode.api('POST', '/rules', {
        name: state.form.name,
        cronExpr: state.form.cronExpr,
        workingDir: state.form.workingDir,
        prompt: state.form.prompt,
        enabled: true,
      });
      state.form.name = '';
      state.form.prompt = '';
      state.feedback = { kind: 'success', message: '已创建自动化规则' };
      await loadOverview();
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
    } finally {
      state.busy = false;
      render();
    }
  }

  async function handleToggle(rule) {
    try {
      await astrcode.api('PATCH', '/rules/' + encodeURIComponent(rule.id), {
        enabled: !rule.enabled,
      });
      await loadOverview();
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
      render();
    }
  }

  async function handleRunNow(rule) {
    try {
      await astrcode.api('POST', '/rules/' + encodeURIComponent(rule.id) + '/run', {});
      state.feedback = { kind: 'success', message: '已触发规则：' + rule.name };
      await loadOverview();
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
      render();
    }
  }

  async function handleDelete(rule) {
    try {
      await astrcode.api('DELETE', '/rules/' + encodeURIComponent(rule.id));
      await loadOverview();
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
      render();
    }
  }

  function renderCreateCard() {
    return el(
      'div',
      { className: 'astr-card' },
      el('h2', { className: 'astr-section-title', text: '新建自动化规则' }),
      el(
        'div',
        { className: 'auto-form-grid' },
        el(
          'label',
          { className: 'astr-field' },
          el('span', { className: 'astr-label', text: '名称' }),
          el('input', {
            className: 'astr-input',
            value: state.form.name,
            placeholder: '例如：每日依赖审计',
            oninput: function (e) {
              state.form.name = e.target.value;
            },
          })
        ),
        el(
          'label',
          { className: 'astr-field' },
          el('span', { className: 'astr-label', text: 'Cron 表达式（5 段）' }),
          el('input', {
            className: 'astr-input auto-mono',
            value: state.form.cronExpr,
            placeholder: '0 9 * * *',
            oninput: function (e) {
              state.form.cronExpr = e.target.value;
            },
          })
        ),
        el(
          'label',
          { className: 'astr-field' },
          el('span', { className: 'astr-label', text: '工作目录（绝对路径）' }),
          el('input', {
            className: 'astr-input auto-mono',
            value: state.form.workingDir,
            placeholder: 'E:\\my-project',
            oninput: function (e) {
              state.form.workingDir = e.target.value;
            },
          })
        )
      ),
      el(
        'div',
        { className: 'auto-presets' },
        CRON_PRESETS.map(function (preset) {
          return el('button', {
            type: 'button',
            className: 'auto-chip',
            text: preset.label + ' (' + preset.value + ')',
            onclick: function () {
              state.form.cronExpr = preset.value;
              render();
            },
          });
        })
      ),
      el(
        'label',
        { className: 'astr-field', style: 'margin-top: 10px;' },
        el('span', { className: 'astr-label', text: '执行 Prompt' }),
        el('textarea', {
          className: 'astr-input',
          rows: 3,
          value: state.form.prompt,
          placeholder: '到点后将自动创建会话并提交此 Prompt…',
          oninput: function (e) {
            state.form.prompt = e.target.value;
          },
        })
      ),
      el(
        'div',
        { className: 'astr-row', style: 'margin-top: 12px; justify-content: flex-end;' },
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary',
          disabled: state.busy,
          text: state.busy ? '创建中…' : '创建规则',
          onclick: handleCreate,
        })
      )
    );
  }

  function renderRulesCard() {
    return el(
      'div',
      { className: 'astr-card' },
      el(
        'div',
        { className: 'astr-between' },
        el('h2', { className: 'astr-section-title', text: '自动化规则 (' + state.rules.length + ')' }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-secondary',
          text: '刷新',
          onclick: loadOverview,
        })
      ),
      state.rules.length === 0
        ? el('p', { className: 'astr-muted', text: '暂无自动化规则，可在上方创建。' })
        : el(
            'div',
            { className: 'auto-grid', style: 'margin-top: 10px;' },
            state.rules.map(function (rule) {
              return el(
                'div',
                { className: 'auto-item' },
                el(
                  'div',
                  { style: 'min-width: 0; flex: 1;' },
                  el(
                    'div',
                    { className: 'astr-row astr-wrap' },
                    el('strong', { text: rule.name }),
                    ui.badge(rule.cronExpr, 'accent'),
                    ui.badge(rule.enabled ? '启用中' : '已暂停', rule.enabled ? 'success' : 'neutral')
                  ),
                  el('div', { className: 'astr-muted auto-mono', text: rule.workingDir, style: 'margin-top: 4px;' }),
                  el('div', { className: 'astr-muted', text: rule.prompt, style: 'margin-top: 4px;' }),
                  rule.nextRunAt
                    ? el('div', { className: 'astr-muted auto-mono', text: '下次触发: ' + rule.nextRunAt, style: 'margin-top: 4px;' })
                    : null
                ),
                el(
                  'div',
                  { className: 'astr-row' },
                  el('button', {
                    type: 'button',
                    className: 'astr-btn astr-btn-primary',
                    text: '立即运行',
                    onclick: function () { handleRunNow(rule); },
                  }),
                  el('button', {
                    type: 'button',
                    className: 'astr-btn astr-btn-secondary',
                    text: rule.enabled ? '暂停' : '启用',
                    onclick: function () { handleToggle(rule); },
                  }),
                  el('button', {
                    type: 'button',
                    className: 'astr-btn astr-btn-secondary',
                    text: '删除',
                    onclick: function () { handleDelete(rule); },
                  })
                )
              );
            })
          )
    );
  }

  function renderRunsCard() {
    return el(
      'div',
      { className: 'astr-card' },
      el('h2', { className: 'astr-section-title', text: '最近执行记录' }),
      state.runs.length === 0
        ? el('p', { className: 'astr-muted', text: '尚无执行记录。' })
        : el(
            'div',
            { className: 'auto-grid', style: 'margin-top: 10px;' },
            state.runs.map(function (run) {
              var tone =
                run.status === 'completed'
                  ? 'success'
                  : run.status === 'failed'
                    ? 'danger'
                    : 'accent';
              return el(
                'div',
                { className: 'auto-item' },
                el(
                  'div',
                  { style: 'min-width: 0; flex: 1;' },
                  el(
                    'div',
                    { className: 'astr-row astr-wrap' },
                    el('strong', { text: run.ruleName }),
                    ui.badge(run.status, tone),
                    ui.badge(run.trigger, 'neutral')
                  ),
                  el('div', {
                    className: 'astr-muted auto-mono',
                    text: run.startedAt + (run.finishedAt ? ' -> ' + run.finishedAt : ''),
                    style: 'margin-top: 4px;',
                  }),
                  run.error
                    ? el('div', { style: 'color: var(--danger); margin-top: 4px;', text: run.error })
                    : null
                ),
                run.sessionId
                  ? el('button', {
                      type: 'button',
                      className: 'astr-btn astr-btn-secondary',
                      text: '打开会话',
                      onclick: function () {
                        astrcode.host.openSession(run.sessionId);
                      },
                    })
                  : null
              );
            })
          )
    );
  }

  function render() {
    var root = document.getElementById('app');
    if (!root) return;
    root.innerHTML = '';
    if (state.feedback) {
      root.appendChild(
        el('div', {
          className: 'astr-card',
          style:
            state.feedback.kind === 'error'
              ? 'border-color: var(--danger); color: var(--danger);'
              : 'border-color: var(--success); color: var(--success);',
          text: state.feedback.message,
        })
      );
    }
    root.appendChild(renderCreateCard());
    root.appendChild(renderRulesCard());
    root.appendChild(renderRunsCard());
  }

  loadOverview();
})();
