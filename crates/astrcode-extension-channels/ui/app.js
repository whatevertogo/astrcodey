(function () {
  'use strict';

  var STATUS_POLL_MS = 5000;
  var astrcode = window.astrcode;

  var state = {
    config: null,
    status: null,
    rejected: [],
    sessions: [],
    loading: true,
    refreshing: false,
    busyKey: null,
    testingChannel: null,
    testResults: {},
    activeTab: 'overview',
    copiedKey: null,
    feedback: null,
    drawer: null,
  };

  var pollTimer = null;
  var copyTimer = null;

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
        } else if (key === 'title') {
          node.title = String(val);
        } else if (key === 'type' || key === 'placeholder' || key === 'min' || key === 'max' || key === 'ariaLabel') {
          node.setAttribute(key === 'ariaLabel' ? 'aria-label' : key, String(val));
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

  function makeBadge(text, variant, dot, pulse) {
    var cls = 'astr-badge';
    if (variant && variant !== 'neutral') {
      cls += ' astr-badge-' + variant;
    }
    return el(
      'span',
      { className: cls },
      dot ? el('span', { className: 'astr-dot' + (pulse ? ' astr-dot-pulse' : '') }) : null,
      text
    );
  }

  function makeSwitch(checked, onToggle, disabled, ariaLabel) {
    return el(
      'button',
      {
        type: 'button',
        className: 'astr-switch',
        'data-checked': checked ? 'true' : 'false',
        disabled: Boolean(disabled),
        ariaLabel: ariaLabel || '开关',
        onClick: function () {
          if (!disabled && onToggle) onToggle(!checked);
        },
      },
      el('span', { className: 'astr-switch-thumb' })
    );
  }

  function formatHostPort(host, port) {
    var clean = String(host || '127.0.0.1').trim().replace(/^\[+/, '').replace(/\]+$/, '');
    if (clean.indexOf(':') !== -1) {
      return '[' + clean + ']:' + port;
    }
    return clean + ':' + port;
  }

  function deriveQqEndpoint(cfg, rt) {
    if (rt && rt.endpoint && rt.endpoint.trim()) return rt.endpoint.trim();
    if (cfg.mode === 'reverseWs') {
      var p = cfg.wsPath.indexOf('/') === 0 ? cfg.wsPath : '/' + cfg.wsPath;
      return 'ws://' + formatHostPort(cfg.listenHost, cfg.listenPort) + p;
    }
    return cfg.wsUrl && cfg.wsUrl.trim() ? cfg.wsUrl.trim() : null;
  }

  function deriveQqOfficialWebhook(cfg, rt) {
    if (cfg.mode !== 'webhook') return null;
    if (rt && rt.webhookEndpoint && rt.webhookEndpoint.trim()) return rt.webhookEndpoint.trim();
    var p = cfg.webhookPath.indexOf('/') === 0 ? cfg.webhookPath : '/' + cfg.webhookPath;
    return 'http://' + formatHostPort(cfg.listenHost, cfg.listenPort) + p;
  }

  function resolveHealthBadge(channelEnabled, extensionEnabled, runtimeState) {
    if (!channelEnabled) return { label: '未启用', variant: 'neutral', pulse: false };
    if (!extensionEnabled) return { label: '待开启总开关', variant: 'warning', pulse: false };
    switch (runtimeState) {
      case 'connected':
        return { label: '已连接', variant: 'success', pulse: true };
      case 'listening':
        return { label: '监听中', variant: 'success', pulse: true };
      case 'polling':
        return { label: '轮询中', variant: 'success', pulse: true };
      case 'reconnecting':
        return { label: '重连中', variant: 'warning', pulse: true };
      case 'error':
        return { label: '运行异常', variant: 'danger', pulse: false };
      default:
        return { label: '启动中', variant: 'warning', pulse: true };
    }
  }

  function formatTimeMs(ms) {
    if (!ms) return '—';
    try {
      return new Date(ms).toLocaleString();
    } catch (_e) {
      return String(ms);
    }
  }

  function summarizeTelegramAccess(cfg) {
    if (cfg.allowAllChats) return '允许所有会话';
    var count = (cfg.allowedChatIds || []).length + (cfg.allowedOrigins || []).length;
    return count > 0 ? '白名单（' + count + ' 项）' : '默认拒绝（未设白名单）';
  }

  function summarizeQqAccess(cfg) {
    if (cfg.allowAllPrivate && cfg.allowAllGroups) return '允许所有私聊与群聊';
    var parts = [];
    if (cfg.allowAllPrivate) parts.push('全私聊');
    else if ((cfg.allowedUserIds || []).length > 0) parts.push('私聊 ' + cfg.allowedUserIds.length + ' 人');
    if (cfg.allowAllGroups) parts.push('全群聊');
    else if ((cfg.allowedGroupIds || []).length > 0) parts.push('群聊 ' + cfg.allowedGroupIds.length + ' 群');
    if ((cfg.allowedOrigins || []).length > 0) parts.push('来源 ' + cfg.allowedOrigins.length + ' 项');
    return parts.length > 0 ? parts.join(' · ') : '默认拒绝（未设白名单）';
  }

  function summarizeQqOfficialAccess(cfg) {
    if (cfg.allowAllPrivate && cfg.allowAllGroups && cfg.allowAllGuilds) return '允许所有单聊 / 群 / 频道';
    var parts = [];
    if (cfg.allowAllPrivate) parts.push('全私聊');
    else if ((cfg.allowedUserIds || []).length > 0) parts.push('用户 ' + cfg.allowedUserIds.length);
    if (cfg.allowAllGroups) parts.push('全群聊');
    else if ((cfg.allowedGroupIds || []).length > 0) parts.push('群 ' + cfg.allowedGroupIds.length);
    if (cfg.allowAllGuilds) parts.push('全频道');
    else if ((cfg.allowedChannelIds || []).length > 0) parts.push('频道 ' + cfg.allowedChannelIds.length);
    if ((cfg.allowedOrigins || []).length > 0) parts.push('来源 ' + cfg.allowedOrigins.length);
    return parts.length > 0 ? parts.join(' · ') : '默认拒绝（未设白名单）';
  }

  function formatTestDetails(res) {
    if (!res || !res.details) return null;
    var d = res.details;
    var parts = [];
    if (d.botUsername) parts.push('Bot: @' + d.botUsername);
    if (d.appId) parts.push('AppID: ' + d.appId);
    if (d.gatewayUrl) parts.push('Gateway: ' + d.gatewayUrl);
    if (d.wsUrl) parts.push('WS: ' + d.wsUrl);
    if (Array.isArray(d.connectedSelfIds) && d.connectedSelfIds.length > 0) {
      parts.push('在线 QQ: ' + d.connectedSelfIds.join(', '));
    }
    return parts.length > 0 ? parts.join(' · ') : null;
  }

  async function refreshRuntimeData() {
    if (!state.config || !state.config.enabled) {
      state.status = null;
      state.rejected = [];
      state.sessions = [];
      return;
    }
    var results = await Promise.allSettled([
      astrcode.api('GET', '/status'),
      astrcode.api('GET', '/rejected'),
      astrcode.api('GET', '/sessions'),
    ]);
    if (results[0].status === 'fulfilled') {
      state.status = results[0].value;
    } else {
      state.status = null;
    }
    if (results[1].status === 'fulfilled' && results[1].value && Array.isArray(results[1].value.rejected)) {
      state.rejected = results[1].value.rejected;
    }
    if (results[2].status === 'fulfilled' && results[2].value && Array.isArray(results[2].value.sessions)) {
      state.sessions = results[2].value.sessions;
    }
  }

  async function loadAll(showSpinner) {
    if (showSpinner) state.loading = true;
    else state.refreshing = true;
    render();
    try {
      state.config = await astrcode.config.get();
      await refreshRuntimeData();
      state.feedback = null;
    } catch (err) {
      state.feedback = { kind: 'error', message: '加载消息平台配置失败：' + (err.message || err) };
    } finally {
      state.loading = false;
      state.refreshing = false;
      setupPolling();
      render();
    }
  }

  function setupPolling() {
    if (pollTimer) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
    if (state.config && state.config.enabled) {
      pollTimer = window.setInterval(function () {
        if (document.visibilityState === 'hidden') return;
        refreshRuntimeData().then(render).catch(function () {});
      }, STATUS_POLL_MS);
    }
  }

  async function handleCopy(key, text) {
    try {
      await astrcode.host.copyText(text);
      state.copiedKey = key;
      if (copyTimer) window.clearTimeout(copyTimer);
      copyTimer = window.setTimeout(function () {
        state.copiedKey = null;
        render();
      }, 1500);
      render();
    } catch (_e) {}
  }

  async function handleToggleExtension(next) {
    if (!state.config || state.busyKey) return;
    state.busyKey = 'extension';
    state.feedback = null;
    render();
    try {
      var res = await astrcode.config.update({ enabled: next });
      state.config = res.config;
      if (res.warning) state.feedback = { kind: 'warning', message: res.warning };
      if (!next) {
        state.status = null;
        state.rejected = [];
        state.sessions = [];
        state.testResults = {};
      } else {
        await refreshRuntimeData();
        window.setTimeout(function () {
          refreshRuntimeData().then(render).catch(function () {});
        }, 650);
      }
    } catch (err) {
      state.feedback = { kind: 'error', message: '更新总开关失败：' + (err.message || err) };
    } finally {
      state.busyKey = null;
      setupPolling();
      render();
    }
  }

  async function handleToggleChannel(channel, next) {
    if (!state.config || state.busyKey) return;
    state.busyKey = channel;
    state.feedback = null;
    render();
    var payload = {};
    payload[channel] = { enabled: next };
    try {
      var res = await astrcode.config.update(payload);
      state.config = res.config;
      if (res.warning) state.feedback = { kind: 'warning', message: res.warning };
      if (state.config.enabled) {
        await refreshRuntimeData();
        window.setTimeout(function () {
          refreshRuntimeData().then(render).catch(function () {});
        }, 650);
      }
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '切换通道失败：' + (err.message || err) + '（请点击卡片「配置」补全所需凭据）',
      };
    } finally {
      state.busyKey = null;
      render();
    }
  }

  async function handleTestCard(channel) {
    if (state.testingChannel) return;
    state.testingChannel = channel;
    state.feedback = null;
    render();
    try {
      var res = await astrcode.api('POST', '/test', { channel: channel });
      state.testResults[channel] = res;
      await refreshRuntimeData();
    } catch (err) {
      state.testResults[channel] = { ok: false, channel: channel, message: err.message || String(err) };
    } finally {
      state.testingChannel = null;
      render();
    }
  }

  async function handleClearRejected() {
    state.busyKey = 'clearRejected';
    render();
    try {
      await astrcode.api('DELETE', '/rejected');
      await refreshRuntimeData();
      state.feedback = { kind: 'success', message: '已清空未授权来源记录。' };
    } catch (err) {
      state.feedback = { kind: 'error', message: '清空记录失败：' + (err.message || err) };
    } finally {
      state.busyKey = null;
      render();
    }
  }

  async function handleAllowOrigin(entry) {
    if (!state.config || state.busyKey) return;
    var key = entry.platform;
    var section = state.config[key];
    if (!section) return;
    var list = (section.allowedOrigins || []).slice();
    if (list.indexOf(entry.umo) === -1) {
      list.push(entry.umo);
    }
    var payload = {};
    payload[key] = { allowedOrigins: list };
    state.busyKey = 'allow-' + entry.umo;
    state.feedback = null;
    render();
    try {
      var res = await astrcode.config.update(payload);
      state.config = res.config;
      await refreshRuntimeData();
      state.feedback = { kind: 'success', message: '已将 ' + entry.umo + ' 加入白名单并生效。' };
    } catch (err) {
      state.feedback = { kind: 'error', message: '加入白名单失败：' + (err.message || err) };
    } finally {
      state.busyKey = null;
      render();
    }
  }

  async function handleUnbindSession(session, disposeSession) {
    if (state.busyKey) return;
    state.busyKey = 'unbind-' + session.umo;
    state.feedback = null;
    render();
    try {
      await astrcode.api('POST', '/sessions/unbind', {
        accountScope: session.accountScope,
        umo: session.umo,
        disposeSession: Boolean(disposeSession),
      });
      await refreshRuntimeData();
      state.feedback = {
        kind: 'success',
        message: disposeSession ? '已解绑并销毁关联会话。' : '已解绑会话映射。',
      };
    } catch (err) {
      state.feedback = { kind: 'error', message: '解绑失败：' + (err.message || err) };
    } finally {
      state.busyKey = null;
      render();
    }
  }

  function openConfigDrawer(channel) {
    if (!state.config) return;
    var src = state.config[channel];
    var draft = JSON.parse(JSON.stringify(src));
    if (channel === 'qqOfficial') {
      draft.appId = draft.appId || '';
      draft.appIdEnv = draft.appIdEnv || '';
      draft.clientSecretInput = '';
      draft.clearClientSecret = false;
      draft.clientSecretEnv = draft.clientSecretEnv || '';
    } else if (channel === 'qq') {
      draft.wsUrl = draft.wsUrl || '';
      draft.accessTokenInput = '';
      draft.clearAccessToken = false;
      draft.accessTokenEnv = draft.accessTokenEnv || '';
    } else {
      draft.botTokenInput = '';
      draft.clearBotToken = false;
      draft.botTokenEnv = draft.botTokenEnv || '';
    }
    state.drawer = {
      channel: channel,
      draft: draft,
      saving: false,
      testing: false,
      testResult: null,
      error: null,
    };
    render();
  }

  function buildDrawerUpdatePayload(drawer) {
    var d = drawer.draft;
    if (drawer.channel === 'qqOfficial') {
      var official = {
        enabled: Boolean(d.enabled),
        instanceId: d.instanceId,
        mode: d.mode,
        appId: d.appId || '',
        appIdEnv: d.appIdEnv || '',
        clearClientSecret: Boolean(d.clearClientSecret),
        clientSecretEnv: d.clientSecretEnv || '',
        sandbox: Boolean(d.sandbox),
        listenHost: d.listenHost,
        listenPort: Number(d.listenPort),
        webhookPath: d.webhookPath,
        enableGroupC2c: Boolean(d.enableGroupC2c),
        enablePublicGuild: Boolean(d.enablePublicGuild),
        enablePrivateGuild: Boolean(d.enablePrivateGuild),
        enableGuildDm: Boolean(d.enableGuildDm),
        allowedUserIds: d.allowedUserIds || [],
        allowedGroupIds: d.allowedGroupIds || [],
        allowedChannelIds: d.allowedChannelIds || [],
        allowedOrigins: d.allowedOrigins || [],
        allowAllPrivate: Boolean(d.allowAllPrivate),
        allowAllGroups: Boolean(d.allowAllGroups),
        allowAllGuilds: Boolean(d.allowAllGuilds),
        groupRequireMention: Boolean(d.groupRequireMention),
        wakePrefixes: d.wakePrefixes || [],
        requestTimeoutSecs: Number(d.requestTimeoutSecs),
        reconnectIntervalSecs: Number(d.reconnectIntervalSecs),
        maxReplyChars: Number(d.maxReplyChars),
        chunkDelayMs: Number(d.chunkDelayMs),
      };
      if (d.clientSecretInput && d.clientSecretInput.trim()) {
        official.clientSecret = d.clientSecretInput.trim();
      }
      return { qqOfficial: official };
    }
    if (drawer.channel === 'qq') {
      var qq = {
        enabled: Boolean(d.enabled),
        instanceId: d.instanceId,
        mode: d.mode,
        listenHost: d.listenHost,
        listenPort: Number(d.listenPort),
        wsPath: d.wsPath,
        wsUrl: d.wsUrl || '',
        clearAccessToken: Boolean(d.clearAccessToken),
        accessTokenEnv: d.accessTokenEnv || '',
        allowedUserIds: d.allowedUserIds || [],
        allowedGroupIds: d.allowedGroupIds || [],
        allowedOrigins: d.allowedOrigins || [],
        allowAllPrivate: Boolean(d.allowAllPrivate),
        allowAllGroups: Boolean(d.allowAllGroups),
        groupRequireMention: Boolean(d.groupRequireMention),
        wakePrefixes: d.wakePrefixes || [],
        replyWithQuote: Boolean(d.replyWithQuote),
        replyWithAtInGroup: Boolean(d.replyWithAtInGroup),
        actionTimeoutSecs: Number(d.actionTimeoutSecs),
        reconnectIntervalSecs: Number(d.reconnectIntervalSecs),
        maxReplyChars: Number(d.maxReplyChars),
        chunkDelayMs: Number(d.chunkDelayMs),
      };
      if (d.accessTokenInput && d.accessTokenInput.trim()) {
        qq.accessToken = d.accessTokenInput.trim();
      }
      return { qq: qq };
    }
    var tg = {
      enabled: Boolean(d.enabled),
      clearBotToken: Boolean(d.clearBotToken),
      botTokenEnv: d.botTokenEnv || '',
      allowedChatIds: d.allowedChatIds || [],
      allowedOrigins: d.allowedOrigins || [],
      allowAllChats: Boolean(d.allowAllChats),
      groupRequireMention: Boolean(d.groupRequireMention),
      wakePrefixes: d.wakePrefixes || [],
      registerCommands: Boolean(d.registerCommands),
      streaming: Boolean(d.streaming),
      sendTyping: Boolean(d.sendTyping),
      requestTimeoutSecs: Number(d.requestTimeoutSecs),
      pollTimeoutSecs: Number(d.pollTimeoutSecs),
      maxReplyChars: Number(d.maxReplyChars),
    };
    if (d.botTokenInput && d.botTokenInput.trim()) {
      tg.botToken = d.botTokenInput.trim();
    }
    return { telegram: tg };
  }

  function buildDrawerTestPayload(drawer) {
    var d = drawer.draft;
    if (drawer.channel === 'qqOfficial') {
      return {
        channel: 'qqOfficial',
        mode: d.mode,
        sandbox: Boolean(d.sandbox),
        appId: d.appId && d.appId.trim() ? d.appId.trim() : undefined,
        appIdEnv: d.appIdEnv && d.appIdEnv.trim() ? d.appIdEnv.trim() : undefined,
        clientSecret: d.clientSecretInput && d.clientSecretInput.trim() ? d.clientSecretInput.trim() : undefined,
        clientSecretEnv: d.clientSecretEnv && d.clientSecretEnv.trim() ? d.clientSecretEnv.trim() : undefined,
      };
    }
    if (drawer.channel === 'qq') {
      return {
        channel: 'qq',
        mode: d.mode,
        wsUrl: d.wsUrl && d.wsUrl.trim() ? d.wsUrl.trim() : undefined,
        accessToken: d.accessTokenInput && d.accessTokenInput.trim() ? d.accessTokenInput.trim() : undefined,
        accessTokenEnv: d.accessTokenEnv && d.accessTokenEnv.trim() ? d.accessTokenEnv.trim() : undefined,
      };
    }
    return {
      channel: 'telegram',
      botToken: d.botTokenInput && d.botTokenInput.trim() ? d.botTokenInput.trim() : undefined,
      botTokenEnv: d.botTokenEnv && d.botTokenEnv.trim() ? d.botTokenEnv.trim() : undefined,
    };
  }

  async function handleSaveDrawer() {
    var drawer = state.drawer;
    if (!drawer || drawer.saving) return;
    drawer.saving = true;
    drawer.error = null;
    render();
    try {
      var res = await astrcode.config.update(buildDrawerUpdatePayload(drawer));
      state.config = res.config;
      state.drawer = null;
      state.feedback = res.warning
        ? { kind: 'warning', message: res.warning }
        : { kind: 'success', message: '配置已保存并热重载。' };
      if (state.config.enabled) {
        await refreshRuntimeData();
        window.setTimeout(function () {
          refreshRuntimeData().then(render).catch(function () {});
        }, 650);
      }
    } catch (err) {
      drawer.error = err.message || String(err);
    } finally {
      if (state.drawer) drawer.saving = false;
      render();
    }
  }

  async function handleTestDrawer() {
    var drawer = state.drawer;
    if (!drawer || drawer.testing) return;
    drawer.testing = true;
    drawer.testResult = null;
    drawer.error = null;
    render();
    try {
      drawer.testResult = await astrcode.api('POST', '/test', buildDrawerTestPayload(drawer));
    } catch (err) {
      drawer.testResult = { ok: false, channel: drawer.channel, message: err.message || String(err) };
    } finally {
      if (state.drawer) drawer.testing = false;
      render();
    }
  }

  function makeTextField(label, value, onInput, placeholder, type) {
    return el(
      'div',
      { className: 'astr-field' },
      el('label', { className: 'astr-label', text: label }),
      el('input', {
        type: type || 'text',
        className: 'astr-input',
        value: value == null ? '' : String(value),
        placeholder: placeholder || '',
        onInput: function (e) {
          onInput(e.target.value);
        },
      })
    );
  }

  function makeNumberField(label, value, onChange, min) {
    return el(
      'div',
      { className: 'astr-field' },
      el('label', { className: 'astr-label', text: label }),
      el('input', {
        type: 'number',
        className: 'astr-input',
        min: min != null ? String(min) : '0',
        value: value == null ? '0' : String(value),
        onInput: function (e) {
          var parsed = parseInt(e.target.value, 10);
          onChange(isNaN(parsed) ? 0 : parsed);
        },
      })
    );
  }

  function makeSelectField(label, value, options, onChange) {
    var selectEl = el(
      'select',
      {
        className: 'astr-select',
        onChange: function (e) {
          onChange(e.target.value);
        },
      },
      options.map(function (opt) {
        var o = el('option', { value: opt.value, text: opt.label });
        if (opt.value === value) o.selected = true;
        return o;
      })
    );
    return el('div', { className: 'astr-field' }, el('label', { className: 'astr-label', text: label }), selectEl);
  }

  function makeSwitchRow(label, hint, checked, onChange) {
    return el(
      'div',
      { className: 'ch-toggle-row' },
      el(
        'div',
        { style: { minWidth: '0' } },
        el('div', { style: { fontSize: '13px', fontWeight: '500' }, text: label }),
        hint ? el('div', { className: 'astr-muted', text: hint }) : null
      ),
      makeSwitch(checked, onChange, false, label)
    );
  }

  function makeTagEditor(label, items, onUpdate, placeholder) {
    var inputRef = null;
    var addTag = function () {
      if (!inputRef) return;
      var raw = inputRef.value.trim();
      if (!raw) return;
      var parts = raw.split(/[\n,，]+/).map(function (s) { return s.trim(); }).filter(Boolean);
      var next = (items || []).slice();
      for (var i = 0; i < parts.length; i += 1) {
        if (next.indexOf(parts[i]) === -1) next.push(parts[i]);
      }
      inputRef.value = '';
      onUpdate(next);
      render();
    };
    inputRef = el('input', {
      type: 'text',
      className: 'astr-input',
      placeholder: placeholder || '输入后按回车或点击添加...',
      onKeydown: function (e) {
        if (e.key === 'Enter') {
          e.preventDefault();
          addTag();
        }
      },
    });
    return el(
      'div',
      { className: 'astr-field' },
      el('label', { className: 'astr-label', text: label }),
      el(
        'div',
        { className: 'astr-tags' },
        (items || []).length === 0
          ? el('span', { className: 'astr-muted', text: '暂无配置项' })
          : (items || []).map(function (item, idx) {
              return el(
                'span',
                { className: 'astr-tag' },
                item,
                el('button', {
                  type: 'button',
                  className: 'astr-tag-remove',
                  title: '移除',
                  text: '×',
                  onClick: function () {
                    var next = items.slice();
                    next.splice(idx, 1);
                    onUpdate(next);
                    render();
                  },
                })
              );
            })
      ),
      el(
        'div',
        { className: 'astr-row' },
        inputRef,
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-sm',
          style: { flexShrink: '0' },
          text: '添加',
          onClick: addTag,
        })
      )
    );
  }

  function makeSecretEditor(label, hasSaved, clearFlag, onClearToggle, inputVal, onInput, envVal, onEnvInput) {
    return el(
      'div',
      { className: 'ch-section' },
      el(
        'div',
        { className: 'astr-between' },
        el('span', { className: 'astr-label', text: label }),
        makeBadge(hasSaved ? '后端已存密钥' : '未配置密钥', hasSaved ? 'success' : 'neutral')
      ),
      makeTextField(
        '新密钥（留空保留现有）',
        inputVal,
        onInput,
        hasSaved ? '已脱敏，输入新值可覆盖' : '输入密钥明文或 env:VAR',
        'password'
      ),
      makeTextField('环境变量名（可选）', envVal, onEnvInput, '例如 ASTRCODE_BOT_TOKEN'),
      hasSaved
        ? el(
            'label',
            { className: 'ch-checkbox-row' },
            el('input', {
              type: 'checkbox',
              checked: clearFlag,
              onChange: function (e) {
                onClearToggle(e.target.checked);
                render();
              },
            }),
            '清空已保存的明文密钥'
          )
        : null
    );
  }

  function renderDrawer() {
    var drawer = state.drawer;
    if (!drawer) return null;
    var d = drawer.draft;
    var titleMap = {
      qqOfficial: '配置 · QQ 官方机器人',
      qq: '配置 · QQ OneBot v11',
      telegram: '配置 · Telegram Bot',
    };

    var bodySections = [];

    if (drawer.channel === 'qqOfficial') {
      bodySections.push(
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '基础与接入方式' }),
          makeSwitchRow('启用 QQ 官方机器人', '关闭后停止接收或连接官机消息', d.enabled, function (v) {
            d.enabled = v;
            render();
          }),
          el(
            'div',
            { className: 'ch-grid-2' },
            makeSelectField(
              '接入模式',
              d.mode,
              [
                { value: 'webhook', label: 'Webhook 回调 (Ed25519)' },
                { value: 'websocket', label: 'WebSocket Gateway' },
              ],
              function (v) {
                d.mode = v;
                render();
              }
            ),
            el(
              'div',
              { className: 'astr-field' },
              el('label', { className: 'astr-label', text: '运行环境' }),
              makeSwitchRow('沙箱环境 (Sandbox)', null, d.sandbox, function (v) {
                d.sandbox = v;
                render();
              })
            )
          ),
          el(
            'div',
            { className: 'ch-grid-2' },
            makeTextField('AppID', d.appId, function (v) { d.appId = v; }, '输入开放平台 AppID'),
            makeTextField('AppID 环境变量', d.appIdEnv, function (v) { d.appIdEnv = v; }, '可选环境变量名')
          ),
          d.mode === 'webhook'
            ? el(
                'div',
                { className: 'ch-grid-2' },
                makeTextField('监听地址 (listenHost)', d.listenHost, function (v) { d.listenHost = v; }),
                makeNumberField('监听端口 (listenPort)', d.listenPort, function (v) { d.listenPort = v; }, 1),
                makeTextField('Webhook 路径', d.webhookPath, function (v) { d.webhookPath = v; }, '/qq/webhook')
              )
            : null
        ),
        makeSecretEditor(
          'ClientSecret（机器人密钥）',
          d.hasClientSecret,
          d.clearClientSecret,
          function (v) { d.clearClientSecret = v; },
          d.clientSecretInput,
          function (v) { d.clientSecretInput = v; },
          d.clientSecretEnv,
          function (v) { d.clientSecretEnv = v; }
        ),
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '场景开关与访问控制' }),
          makeSwitchRow('QQ 群 / 单聊 C2C', null, d.enableGroupC2c, function (v) { d.enableGroupC2c = v; render(); }),
          makeSwitchRow('公域频道 @ 提及', null, d.enablePublicGuild, function (v) { d.enablePublicGuild = v; render(); }),
          makeSwitchRow('私域频道消息', null, d.enablePrivateGuild, function (v) { d.enablePrivateGuild = v; render(); }),
          makeSwitchRow('频道私信', null, d.enableGuildDm, function (v) { d.enableGuildDm = v; render(); }),
          makeSwitchRow('允许所有单聊', null, d.allowAllPrivate, function (v) { d.allowAllPrivate = v; render(); }),
          makeSwitchRow('允许所有群聊', null, d.allowAllGroups, function (v) { d.allowAllGroups = v; render(); }),
          makeSwitchRow('允许所有频道', null, d.allowAllGuilds, function (v) { d.allowAllGuilds = v; render(); }),
          makeSwitchRow('群聊需 @ 或唤醒前缀触发', null, d.groupRequireMention, function (v) { d.groupRequireMention = v; render(); }),
          makeTagEditor('允许的用户 OpenID', d.allowedUserIds, function (v) { d.allowedUserIds = v; }),
          makeTagEditor('允许的群 OpenID', d.allowedGroupIds, function (v) { d.allowedGroupIds = v; }),
          makeTagEditor('允许的子频道 ID', d.allowedChannelIds, function (v) { d.allowedChannelIds = v; }),
          makeTagEditor('允许的完整 UMO 来源', d.allowedOrigins, function (v) { d.allowedOrigins = v; }),
          makeTagEditor('唤醒前缀', d.wakePrefixes, function (v) { d.wakePrefixes = v; }, '例如 /ai, #ask')
        ),
        el(
          'details',
          { className: 'ch-section ch-details' },
          el('summary', { text: '高级参数（超时、分片与实例标识）' }),
          el(
            'div',
            { className: 'ch-grid-2' },
            makeTextField('实例 ID', d.instanceId, function (v) { d.instanceId = v; }),
            makeNumberField('请求超时（秒）', d.requestTimeoutSecs, function (v) { d.requestTimeoutSecs = v; }, 1),
            makeNumberField('重连间隔（秒）', d.reconnectIntervalSecs, function (v) { d.reconnectIntervalSecs = v; }, 1),
            makeNumberField('单条最大字符数', d.maxReplyChars, function (v) { d.maxReplyChars = v; }, 1),
            makeNumberField('分片间隔（毫秒）', d.chunkDelayMs, function (v) { d.chunkDelayMs = v; }, 0)
          )
        )
      );
    } else if (drawer.channel === 'qq') {
      bodySections.push(
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '基础与连接模式' }),
          makeSwitchRow('启用 QQ OneBot v11', '支持 NapCat / Lagrange / LLOneBot', d.enabled, function (v) {
            d.enabled = v;
            render();
          }),
          makeSelectField(
            'WebSocket 方向',
            d.mode,
            [
              { value: 'reverseWs', label: '反向 WebSocket (ReverseWS 服务端监听)' },
              { value: 'forwardWs', label: '正向 WebSocket (ForwardWS 主动连接)' },
            ],
            function (v) {
              d.mode = v;
              render();
            }
          ),
          d.mode === 'reverseWs'
            ? el(
                'div',
                { className: 'ch-grid-2' },
                makeTextField('监听地址 (listenHost)', d.listenHost, function (v) { d.listenHost = v; }),
                makeNumberField('监听端口 (listenPort)', d.listenPort, function (v) { d.listenPort = v; }, 1),
                makeTextField('WebSocket 路径', d.wsPath, function (v) { d.wsPath = v; }, '/ws')
              )
            : makeTextField('目标 WebSocket URL (wsUrl)', d.wsUrl, function (v) { d.wsUrl = v; }, 'ws://127.0.0.1:3001')
        ),
        makeSecretEditor(
          'AccessToken（鉴权令牌，可选）',
          d.hasAccessToken,
          d.clearAccessToken,
          function (v) { d.clearAccessToken = v; },
          d.accessTokenInput,
          function (v) { d.accessTokenInput = v; },
          d.accessTokenEnv,
          function (v) { d.accessTokenEnv = v; }
        ),
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '访问控制与回复风格' }),
          makeSwitchRow('允许所有私聊', null, d.allowAllPrivate, function (v) { d.allowAllPrivate = v; render(); }),
          makeSwitchRow('允许所有群聊', null, d.allowAllGroups, function (v) { d.allowAllGroups = v; render(); }),
          makeSwitchRow('群聊需 @ 或唤醒前缀触发', null, d.groupRequireMention, function (v) { d.groupRequireMention = v; render(); }),
          makeSwitchRow('回复携带引用消息', null, d.replyWithQuote, function (v) { d.replyWithQuote = v; render(); }),
          makeSwitchRow('群聊回复 @ 提问者', null, d.replyWithAtInGroup, function (v) { d.replyWithAtInGroup = v; render(); }),
          makeTagEditor('允许的 QQ 号 (私聊)', d.allowedUserIds, function (v) { d.allowedUserIds = v; }),
          makeTagEditor('允许的 QQ 群号', d.allowedGroupIds, function (v) { d.allowedGroupIds = v; }),
          makeTagEditor('允许的完整 UMO 来源', d.allowedOrigins, function (v) { d.allowedOrigins = v; }),
          makeTagEditor('唤醒前缀', d.wakePrefixes, function (v) { d.wakePrefixes = v; })
        ),
        el(
          'details',
          { className: 'ch-section ch-details' },
          el('summary', { text: '高级参数（超时、重连与分片）' }),
          el(
            'div',
            { className: 'ch-grid-2' },
            makeTextField('实例 ID', d.instanceId, function (v) { d.instanceId = v; }),
            makeNumberField('动作超时（秒）', d.actionTimeoutSecs, function (v) { d.actionTimeoutSecs = v; }, 1),
            makeNumberField('重连间隔（秒）', d.reconnectIntervalSecs, function (v) { d.reconnectIntervalSecs = v; }, 1),
            makeNumberField('单条最大字符数', d.maxReplyChars, function (v) { d.maxReplyChars = v; }, 1),
            makeNumberField('分片间隔（毫秒）', d.chunkDelayMs, function (v) { d.chunkDelayMs = v; }, 0)
          )
        )
      );
    } else {
      bodySections.push(
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '基础开关与回复模式' }),
          makeSwitchRow('启用 Telegram Bot', '使用 Bot API Long Polling 轮询更新', d.enabled, function (v) {
            d.enabled = v;
            render();
          }),
          makeSwitchRow('启动时自动同步命令菜单', null, d.registerCommands, function (v) { d.registerCommands = v; render(); }),
          makeSwitchRow('流式编辑输出 (streaming)', null, d.streaming, function (v) { d.streaming = v; render(); }),
          makeSwitchRow('发送输入中状态 (sendTyping)', null, d.sendTyping, function (v) { d.sendTyping = v; render(); })
        ),
        makeSecretEditor(
          'BotToken（@BotFather 令牌）',
          d.hasBotToken,
          d.clearBotToken,
          function (v) { d.clearBotToken = v; },
          d.botTokenInput,
          function (v) { d.botTokenInput = v; },
          d.botTokenEnv,
          function (v) { d.botTokenEnv = v; }
        ),
        el(
          'div',
          { className: 'ch-section' },
          el('div', { className: 'ch-section-title', text: '访问控制与触发策略' }),
          makeSwitchRow('允许所有会话', '生产环境建议关闭并改用 Chat ID 白名单', d.allowAllChats, function (v) { d.allowAllChats = v; render(); }),
          makeSwitchRow('群组内需 @ Bot 或唤醒前缀', null, d.groupRequireMention, function (v) { d.groupRequireMention = v; render(); }),
          makeTagEditor('允许的 Chat ID', d.allowedChatIds, function (v) { d.allowedChatIds = v; }),
          makeTagEditor('允许的完整 UMO 来源', d.allowedOrigins, function (v) { d.allowedOrigins = v; }),
          makeTagEditor('唤醒前缀', d.wakePrefixes, function (v) { d.wakePrefixes = v; })
        ),
        el(
          'details',
          { className: 'ch-section ch-details' },
          el('summary', { text: '高级参数（轮询超时与字符上限）' }),
          el(
            'div',
            { className: 'ch-grid-2' },
            makeNumberField('请求超时（秒）', d.requestTimeoutSecs, function (v) { d.requestTimeoutSecs = v; }, 1),
            makeNumberField('长轮询超时（秒）', d.pollTimeoutSecs, function (v) { d.pollTimeoutSecs = v; }, 1),
            makeNumberField('单条最大字符数', d.maxReplyChars, function (v) { d.maxReplyChars = v; }, 1)
          )
        )
      );
    }

    if (drawer.error) {
      bodySections.push(el('div', { className: 'astr-alert astr-alert-error', text: drawer.error }));
    }
    if (drawer.testResult) {
      var details = formatTestDetails(drawer.testResult);
      bodySections.push(
        el(
          'div',
          { className: 'astr-alert ' + (drawer.testResult.ok ? 'astr-alert-success' : 'astr-alert-error') },
          el('div', { style: { fontWeight: '600' }, text: drawer.testResult.ok ? '草稿测试通过' : '草稿测试失败' }),
          el('div', { style: { marginTop: '4px' }, text: drawer.testResult.message }),
          details ? el('div', { className: 'astr-mono', style: { marginTop: '4px' }, text: details }) : null
        )
      );
    }

    return el(
      'div',
      {
        className: 'astr-drawer-backdrop',
        onClick: function (e) {
          if (e.target === e.currentTarget && !drawer.saving) {
            state.drawer = null;
            render();
          }
        },
      },
      el(
        'div',
        { className: 'astr-drawer' },
        el(
          'div',
          { className: 'astr-drawer-header' },
          el(
            'div',
            { style: { minWidth: '0' } },
            el('h2', { className: 'astr-card-title', text: titleMap[drawer.channel] }),
            el('div', { className: 'astr-muted', style: { marginTop: '4px' }, text: '保存后将自动写入 config.toml 并热重载通道扩展。' })
          ),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-ghost astr-btn-sm',
            text: '关闭',
            disabled: drawer.saving,
            onClick: function () {
              state.drawer = null;
              render();
            },
          })
        ),
        el('div', { className: 'astr-drawer-body' }, bodySections),
        el(
          'div',
          { className: 'astr-drawer-footer' },
          el('button', {
            type: 'button',
            className: 'astr-btn',
            text: drawer.testing ? '测试中...' : '测试当前配置',
            disabled: !(state.config && state.config.enabled) || drawer.testing || drawer.saving,
            title: state.config && state.config.enabled ? '' : '请先开启总开关再探测连通性',
            onClick: function () {
              void handleTestDrawer();
            },
          }),
          el(
            'div',
            { className: 'astr-row' },
            el('button', {
              type: 'button',
              className: 'astr-btn',
              text: '取消',
              disabled: drawer.saving,
              onClick: function () {
                state.drawer = null;
                render();
              },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-primary',
              text: drawer.saving ? '保存中...' : '保存配置',
              disabled: drawer.saving,
              onClick: function () {
                void handleSaveDrawer();
              },
            })
          )
        )
      )
    );
  }

  function renderChannelCard(spec) {
    var extEnabled = Boolean(state.config && state.config.enabled);
    var testDisabled = !extEnabled || !state.status;
    var testResult = state.testResults[spec.key];
    var testDetail = formatTestDetails(testResult);

    return el(
      'section',
      { className: 'astr-card ch-card' },
      el(
        'div',
        { className: 'ch-card-body' },
        el(
          'div',
          { className: 'astr-between', style: { alignItems: 'flex-start' } },
          el(
            'div',
            { style: { minWidth: '0' } },
            el('h2', { className: 'astr-card-title', text: spec.title }),
            el('div', { className: 'astr-mono astr-muted', style: { marginTop: '2px' }, text: spec.subtitle })
          ),
          el(
            'div',
            { className: 'astr-row', style: { flexShrink: '0' } },
            makeBadge(spec.health.label, spec.health.variant, true, spec.health.pulse),
            makeSwitch(spec.enabled, function (next) {
              void handleToggleChannel(spec.key, next);
            }, state.busyKey !== null, spec.title + ' 开关')
          )
        ),
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '6px' } },
          spec.pills.map(function (p) {
            return makeBadge(p.label, p.variant);
          })
        ),
        el(
          'dl',
          { className: 'astr-kv-list' },
          spec.rows.map(function (r) {
            return el(
              'div',
              { className: 'astr-kv-row' },
              el('dt', { className: 'astr-kv-key', text: r.label }),
              el('dd', {
                className: 'astr-kv-val' + (r.mono ? ' astr-mono' : ''),
                title: r.value,
                text: r.value,
                style: r.tone ? { color: 'var(--' + r.tone + ')' } : null,
              })
            );
          })
        ),
        spec.endpoint
          ? el(
              'div',
              { className: 'ch-endpoint' },
              el(
                'div',
                { className: 'astr-between' },
                el('span', { className: 'astr-muted', text: spec.endpoint.label }),
                el('button', {
                  type: 'button',
                  className: 'astr-btn astr-btn-ghost astr-btn-sm',
                  text: state.copiedKey === spec.key ? '已复制' : '复制',
                  onClick: function () {
                    void handleCopy(spec.key, spec.endpoint.value);
                  },
                })
              ),
              el('div', { className: 'ch-endpoint-val', title: spec.endpoint.value, text: spec.endpoint.value })
            )
          : null,
        el(
          'div',
          { className: 'ch-metrics' },
          el(
            'div',
            { className: 'ch-metric' },
            el('div', { className: 'ch-metric-label', text: '入站' }),
            el('div', { className: 'ch-metric-value', text: spec.metrics ? spec.metrics.inboundCount : '—' })
          ),
          el(
            'div',
            { className: 'ch-metric' },
            el('div', { className: 'ch-metric-label', text: '出站' }),
            el('div', { className: 'ch-metric-value', text: spec.metrics ? spec.metrics.outboundCount : '—' })
          ),
          el(
            'div',
            { className: 'ch-metric' },
            el('div', { className: 'ch-metric-label', text: '拦截' }),
            el('div', {
              className: 'ch-metric-value',
              style: spec.metrics && spec.metrics.rejectedCount > 0 ? { color: 'var(--warning)' } : null,
              text: spec.metrics ? spec.metrics.rejectedCount : '—',
            })
          )
        ),
        spec.lastError
          ? el(
              'div',
              { className: 'astr-alert astr-alert-error' },
              el('div', { style: { fontWeight: '600', fontSize: '12px' }, text: '运行错误' }),
              el('div', { style: { marginTop: '3px', fontSize: '12px' }, text: spec.lastError })
            )
          : null,
        testResult
          ? el(
              'div',
              { className: 'astr-alert ' + (testResult.ok ? 'astr-alert-success' : 'astr-alert-error') },
              el(
                'div',
                { className: 'astr-between', style: { alignItems: 'flex-start' } },
                el(
                  'div',
                  { style: { minWidth: '0', fontSize: '12px' } },
                  el('div', { style: { fontWeight: '600' }, text: testResult.ok ? '连通性验证通过' : '连通性验证失败' }),
                  el('div', { style: { marginTop: '3px' }, text: testResult.message }),
                  testDetail ? el('div', { className: 'astr-mono', style: { marginTop: '4px' }, text: testDetail }) : null
                ),
                el('button', {
                  type: 'button',
                  className: 'astr-btn astr-btn-ghost astr-btn-sm',
                  text: '×',
                  onClick: function () {
                    delete state.testResults[spec.key];
                    render();
                  },
                })
              )
            )
          : null
      ),
      el(
        'div',
        { className: 'ch-card-footer' },
        el('button', {
          type: 'button',
          className: 'astr-btn',
          text: state.testingChannel === spec.key ? '测试中...' : '测试连接',
          disabled: testDisabled || state.testingChannel !== null,
          title: testDisabled ? '请先开启总开关且扩展运行就绪' : '',
          onClick: function () {
            void handleTestCard(spec.key);
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn',
          text: '配置',
          disabled: state.busyKey !== null,
          onClick: function () {
            openConfigDrawer(spec.key);
          },
        })
      )
    );
  }

  function renderOverviewTab() {
    var cfg = state.config;
    var st = state.status;
    var extEnabled = cfg.enabled;

    var qqo = cfg.qqOfficial;
    var qqoRt = st ? st.qqOfficial : null;
    var officialSpec = {
      key: 'qqOfficial',
      title: 'QQ 官方机器人',
      subtitle: 'bot.q.qq.com · 官机开放平台',
      enabled: qqo.enabled,
      health: resolveHealthBadge(qqo.enabled, extEnabled, qqoRt && qqoRt.state),
      pills: [
        { label: qqo.mode === 'webhook' ? 'Webhook (Ed25519)' : 'WebSocket Gateway', variant: 'accent' },
        { label: qqo.sandbox ? '沙箱环境' : '正式环境', variant: qqo.sandbox ? 'warning' : 'neutral' },
      ],
      rows: [
        {
          label: 'AppID',
          value: qqo.appId ? qqo.appId : qqo.appIdEnv ? 'env:' + qqo.appIdEnv : '未配置',
          mono: true,
          tone: qqo.hasAppId ? null : 'warning',
        },
        {
          label: 'ClientSecret',
          value: qqo.hasClientSecret ? (qqo.clientSecretEnv ? '已配置 (' + qqo.clientSecretEnv + ')' : '已配置') : '未配置',
          tone: qqo.hasClientSecret ? 'success' : 'warning',
        },
        {
          label: 'Bot ID / 实例',
          value: qqoRt && qqoRt.botId ? qqoRt.botId + ' · ' + qqo.instanceId : qqo.instanceId,
          mono: true,
        },
        { label: '访问策略', value: summarizeQqOfficialAccess(qqo) },
      ],
      endpoint: (function () {
        var ep = deriveQqOfficialWebhook(qqo, qqoRt);
        return ep ? { label: 'Webhook 监听端点', value: ep } : null;
      })(),
      metrics: qqoRt,
      lastError: qqoRt && qqoRt.lastError,
    };

    var qq = cfg.qq;
    var qqRt = st ? st.qq : null;
    var qqPills = [{ label: qq.mode === 'reverseWs' ? '反向 WS (服务端)' : '正向 WS (客户端)', variant: 'accent' }];
    if (qqRt && qqRt.activeConnections > 0) {
      qqPills.push({ label: qqRt.activeConnections + ' 个连接在线', variant: 'success' });
    }
    var qqSpec = {
      key: 'qq',
      title: 'QQ OneBot v11',
      subtitle: 'NapCat / Lagrange / LLOneBot',
      enabled: qq.enabled,
      health: resolveHealthBadge(qq.enabled, extEnabled, qqRt && qqRt.state),
      pills: qqPills,
      rows: [
        {
          label: 'AccessToken',
          value: qq.hasAccessToken ? (qq.accessTokenEnv ? '已配置 (' + qq.accessTokenEnv + ')' : '已配置') : '未设置（可选）',
          tone: qq.hasAccessToken ? 'success' : null,
        },
        {
          label: '在线 QQ',
          value:
            qqRt && qqRt.connectedSelfIds.length > 0
              ? qqRt.connectedSelfIds.join(', ')
              : qq.enabled && extEnabled
                ? '等待客户端接入'
                : '—',
          mono: Boolean(qqRt && qqRt.connectedSelfIds.length > 0),
          tone: qqRt && qqRt.connectedSelfIds.length > 0 ? 'success' : null,
        },
        { label: '实例标识', value: qq.instanceId, mono: true },
        { label: '访问策略', value: summarizeQqAccess(qq) },
      ],
      endpoint: (function () {
        var ep = deriveQqEndpoint(qq, qqRt);
        return ep
          ? { label: qq.mode === 'reverseWs' ? 'ReverseWS 监听地址' : 'ForwardWS 目标地址', value: ep }
          : null;
      })(),
      metrics: qqRt,
      lastError: qqRt && qqRt.lastError,
    };

    var tg = cfg.telegram;
    var tgRt = st ? st.telegram : null;
    var tgPills = [{ label: 'Long Polling', variant: 'accent' }];
    if (tgRt && tgRt.commandsRegistered) tgPills.push({ label: '命令已同步', variant: 'success' });
    var tgSpec = {
      key: 'telegram',
      title: 'Telegram Bot',
      subtitle: 'api.telegram.org · Bot API',
      enabled: tg.enabled,
      health: resolveHealthBadge(tg.enabled, extEnabled, tgRt && tgRt.state),
      pills: tgPills,
      rows: [
        {
          label: 'BotToken',
          value: tg.hasBotToken ? (tg.botTokenEnv ? '已配置 (' + tg.botTokenEnv + ')' : '已配置') : '未配置',
          tone: tg.hasBotToken ? 'success' : 'warning',
        },
        {
          label: 'Bot 身份',
          value: tgRt && tgRt.botUsername ? '@' + tgRt.botUsername : tg.enabled && extEnabled ? '启动后自动获取' : '—',
          mono: Boolean(tgRt && tgRt.botUsername),
          tone: tgRt && tgRt.botUsername ? 'accent' : null,
        },
        {
          label: '回复交互',
          value: (tg.streaming ? '流式输出' : '完整回复') + ' · ' + (tg.sendTyping ? '输入态' : '无输入态'),
        },
        { label: '访问策略', value: summarizeTelegramAccess(tg) },
      ],
      endpoint: null,
      metrics: tgRt,
      lastError: tgRt && tgRt.lastError,
    };

    return el(
      'div',
      { className: 'astr-grid-3' },
      renderChannelCard(officialSpec),
      renderChannelCard(qqSpec),
      renderChannelCard(tgSpec)
    );
  }

  function renderRejectedTab() {
    if (!state.config || !state.config.enabled) {
      return el('div', { className: 'astr-card astr-muted', style: { textAlign: 'center', padding: '36px' }, text: '扩展未启用，请先开启上方总开关。' });
    }
    if (state.rejected.length === 0) {
      return el('div', { className: 'astr-card astr-muted', style: { textAlign: 'center', padding: '36px' }, text: '暂无未授权来源拦截记录。' });
    }
    return el(
      'div',
      { style: { display: 'flex', flexDirection: 'column', gap: '12px' } },
      el(
        'div',
        { className: 'astr-between' },
        el('span', { className: 'astr-muted', text: '最近记录的未授权消息来源（按 UMO 去重计数，点击可一键加入白名单）' }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-danger astr-btn-sm',
          text: '清空全部记录',
          disabled: state.busyKey !== null,
          onClick: function () { void handleClearRejected(); },
        })
      ),
      state.rejected.map(function (entry) {
        return el(
          'div',
          { className: 'ch-list-item' },
          el(
            'div',
            { style: { minWidth: '0', flex: '1' } },
            el(
              'div',
              { className: 'astr-row astr-wrap' },
              makeBadge(entry.platform, 'accent'),
              makeBadge(entry.chatKind, 'neutral'),
              makeBadge('拦截 ' + entry.count + ' 次', 'warning'),
              el('span', { className: 'astr-muted', text: formatTimeMs(entry.lastSeenAtMs) })
            ),
            el('div', { className: 'astr-mono', style: { marginTop: '8px', wordBreak: 'break-all' }, text: entry.umo }),
            el('div', { className: 'astr-muted', style: { marginTop: '4px' }, text: 'Chat: ' + entry.chatId + ' · Sender: ' + entry.senderId }),
            entry.preview ? el('div', { className: 'ch-preview-box', text: entry.preview }) : null
          ),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-primary astr-btn-sm',
            style: { flexShrink: '0' },
            text: '+ 加入白名单',
            disabled: state.busyKey !== null,
            onClick: function () { void handleAllowOrigin(entry); },
          })
        );
      })
    );
  }

  function renderSessionsTab() {
    if (!state.config || !state.config.enabled) {
      return el('div', { className: 'astr-card astr-muted', style: { textAlign: 'center', padding: '36px' }, text: '扩展未启用，请先开启上方总开关。' });
    }
    if (state.sessions.length === 0) {
      return el('div', { className: 'astr-card astr-muted', style: { textAlign: 'center', padding: '36px' }, text: '当前没有活跃的通道会话绑定。' });
    }
    return el(
      'div',
      { style: { display: 'flex', flexDirection: 'column', gap: '10px' } },
      state.sessions.map(function (s) {
        return el(
          'div',
          { className: 'ch-list-item' },
          el(
            'div',
            { style: { minWidth: '0', flex: '1' } },
            el(
              'div',
              { className: 'astr-row astr-wrap' },
              s.platform ? makeBadge(s.platform, 'accent') : null,
              s.chatKind ? makeBadge(s.chatKind, 'neutral') : null,
              s.instanceId ? makeBadge('实例: ' + s.instanceId, 'neutral') : null
            ),
            el('div', { className: 'astr-mono', style: { marginTop: '8px', wordBreak: 'break-all' }, text: 'UMO: ' + s.umo }),
            el('div', { className: 'astr-mono astr-muted', style: { marginTop: '4px', wordBreak: 'break-all' }, text: 'Session: ' + s.sessionId + ' · Scope: ' + s.accountScope })
          ),
          el(
            'div',
            { className: 'astr-row astr-wrap', style: { flexShrink: '0' } },
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              text: '打开对话',
              onClick: function () { void astrcode.host.openSession(s.sessionId); },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              text: '仅解绑',
              disabled: state.busyKey !== null,
              onClick: function () { void handleUnbindSession(s, false); },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-danger astr-btn-sm',
              text: '解绑并销毁',
              disabled: state.busyKey !== null,
              onClick: function () { void handleUnbindSession(s, true); },
            })
          )
        );
      })
    );
  }

  function render() {
    var root = document.getElementById('app');
    if (!root) return;
    while (root.firstChild) root.removeChild(root.firstChild);

    if (state.loading && !state.config) {
      root.appendChild(
        el('div', { className: 'astr-card', style: { textAlign: 'center', padding: '48px 20px' } }, el('span', { className: 'astr-muted', text: '正在加载消息平台配置与运行状态...' }))
      );
      return;
    }

    var cfg = state.config;
    var st = state.status;
    var enabledCount = cfg ? [cfg.qqOfficial.enabled, cfg.qq.enabled, cfg.telegram.enabled].filter(Boolean).length : 0;

    root.appendChild(
      el(
        'div',
        { className: 'astr-card' },
        el(
          'div',
          { className: 'astr-between astr-wrap' },
          el(
            'div',
            { style: { minWidth: '0', flex: '1' } },
            el(
              'div',
              { className: 'astr-row astr-wrap' },
              el('h1', { className: 'astr-title', text: '消息平台与机器人适配器' }),
              makeBadge('已启用 ' + enabledCount + ' / 3 通道', enabledCount > 0 ? 'accent' : 'neutral')
            ),
            el('p', {
              className: 'astr-subtitle',
              text: '此界面由 astrcode-channels 插件独立托管，统一管理 QQ 官方机器人、QQ OneBot v11 与 Telegram Bot 的凭据、白名单、连通性验证与会话绑定。',
            })
          ),
          el(
            'div',
            { className: 'astr-row astr-wrap' },
            el('button', {
              type: 'button',
              className: 'astr-btn',
              text: state.refreshing ? '刷新中...' : '刷新状态',
              disabled: state.refreshing,
              onClick: function () { void loadAll(false); },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-ghost',
              text: '扩展详情',
              onClick: function () { void astrcode.host.openPlugins(); },
            }),
            el(
              'div',
              { className: 'astr-card-soft astr-row' },
              el(
                'div',
                { style: { textAlign: 'right' } },
                el('div', { className: 'astr-mono', style: { fontWeight: '600' }, text: 'astrcode-channels' }),
                el('div', { className: 'astr-muted', text: state.busyKey === 'extension' ? '切换中...' : cfg && cfg.enabled ? '总开关已开启' : '总开关已关闭' })
              ),
              makeSwitch(Boolean(cfg && cfg.enabled), function (next) { void handleToggleExtension(next); }, !cfg || state.busyKey !== null, '扩展总开关')
            )
          )
        ),
        el(
          'div',
          { className: 'astr-kpi-grid', style: { marginTop: '16px' } },
          el(
            'div',
            { className: 'astr-kpi' },
            el('div', { className: 'astr-kpi-label', text: '已启用通道' }),
            el('div', { className: 'astr-kpi-value', text: cfg ? enabledCount + ' / 3' : '—' })
          ),
          el(
            'div',
            { className: 'astr-kpi' },
            el('div', { className: 'astr-kpi-label', text: '活跃会话绑定' }),
            el('div', { className: 'astr-kpi-value', text: st ? st.activeSessionBindings : '—' })
          ),
          el(
            'div',
            { className: 'astr-kpi' },
            el('div', { className: 'astr-kpi-label', text: '未授权拦截记录' }),
            el('div', {
              className: 'astr-kpi-value',
              style: st && st.rejectedCount > 0 ? { color: 'var(--warning)' } : null,
              text: st ? st.rejectedCount : '—',
            })
          )
        )
      )
    );

    if (state.feedback) {
      root.appendChild(
        el(
          'div',
          { className: 'astr-alert astr-alert-' + state.feedback.kind + ' astr-between' },
          el('span', { text: state.feedback.message }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-ghost astr-btn-sm',
            text: '×',
            onClick: function () {
              state.feedback = null;
              render();
            },
          })
        )
      );
    }

    if (cfg) {
      root.appendChild(
        el(
          'div',
          { className: 'astr-between astr-wrap' },
          el(
            'div',
            { className: 'astr-tabs' },
            el('button', {
              type: 'button',
              className: 'astr-tab',
              'data-active': state.activeTab === 'overview' ? 'true' : 'false',
              text: '平台概览',
              onClick: function () { state.activeTab = 'overview'; render(); },
            }),
            el('button', {
              type: 'button',
              className: 'astr-tab',
              'data-active': state.activeTab === 'rejected' ? 'true' : 'false',
              text: '未授权来源' + (state.rejected.length > 0 ? ' (' + state.rejected.length + ')' : ''),
              onClick: function () { state.activeTab = 'rejected'; render(); },
            }),
            el('button', {
              type: 'button',
              className: 'astr-tab',
              'data-active': state.activeTab === 'sessions' ? 'true' : 'false',
              text: '会话绑定' + (state.sessions.length > 0 ? ' (' + state.sessions.length + ')' : ''),
              onClick: function () { state.activeTab = 'sessions'; render(); },
            })
          )
        )
      );

      if (state.activeTab === 'overview') root.appendChild(renderOverviewTab());
      else if (state.activeTab === 'rejected') root.appendChild(renderRejectedTab());
      else root.appendChild(renderSessionsTab());
    }

    var drawerNode = renderDrawer();
    if (drawerNode) root.appendChild(drawerNode);
  }

  void loadAll(true);
})();
