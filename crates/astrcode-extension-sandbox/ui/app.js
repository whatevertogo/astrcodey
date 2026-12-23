(function () {
  'use strict';

  var astrcode = window.astrcode;
  var ui = astrcode.ui;
  var el = ui.el;

  var MODE_OPTIONS = [
    { value: 'workspace_write', label: '工作区可写 (workspace_write)' },
    { value: 'read_only', label: '只读审查 (read_only)' },
    { value: 'full_access', label: '完全访问 (full_access)' },
  ];

  var NETWORK_OPTIONS = [
    { value: 'disabled', label: '禁止出站网络 (disabled)' },
    { value: 'unrestricted', label: '允许出站网络 (unrestricted)' },
  ];

  var ESCALATION_OPTIONS = [
    { value: 'on_request', label: '按需请求提权 (on_request)' },
    { value: 'on_failure', label: '仅失败后提权 (on_failure)' },
    { value: 'never', label: '永不提权 (never)' },
  ];

  var APPROVAL_OPTIONS = [
    { value: 'manual', label: '手动确认 (manual)' },
    { value: 'yolo', label: '自动批准 (yolo)' },
  ];

  var BACKEND_OPTIONS = [
    { value: 'none', label: '仅宿主机 OS 沙箱 (none)' },
    { value: 'docker', label: '本地 Docker / Podman (docker)' },
    { value: 'shipyard', label: '远端 Shipyard Bay (shipyard)' },
  ];

  var PRESETS = [
    {
      id: 'workspace_sandbox',
      title: '工作区沙箱',
      tag: '推荐',
      tagVariant: 'success',
      description: '仅允许写入当前工作区并保护 .git 与宿主机凭据，默认断网，越界操作时按需请求确认。',
      values: {
        mode: 'workspace_write',
        network: 'disabled',
        escalation: 'on_request',
        approvalMode: 'manual',
      },
    },
    {
      id: 'read_only_audit',
      title: '只读审查',
      tag: '高安全',
      tagVariant: 'accent',
      description: '禁止所有文件系统写入和出站网络，且不触发提权，适合代码审计与只读问答。',
      values: {
        mode: 'read_only',
        network: 'disabled',
        escalation: 'never',
        approvalMode: 'manual',
      },
    },
    {
      id: 'classic_manual',
      title: '传统手动确认',
      tag: '默认兼容',
      tagVariant: 'neutral',
      description: '关闭 OS 级沙箱隔离，恢复传统工具调用前逐项人工审批模式。',
      values: {
        mode: 'full_access',
        network: 'disabled',
        escalation: 'on_request',
        approvalMode: 'manual',
      },
    },
    {
      id: 'full_yolo',
      title: '完全放行 (YOLO)',
      tag: '慎用',
      tagVariant: 'warning',
      description: '关闭 OS 沙箱并自动批准全部工具调用，仅建议在隔离测试机或受控环境使用。',
      values: {
        mode: 'full_access',
        network: 'unrestricted',
        escalation: 'never',
        approvalMode: 'yolo',
      },
    },
  ];

  var SLASH_COMMANDS = [
    { cmd: '/sandbox status', desc: '查看当前会话 OS 沙箱与容器运行态' },
    { cmd: '/sandbox mode workspace_write', desc: '切换当前会话为工作区沙箱隔离' },
    { cmd: '/sandbox mode read_only', desc: '切换当前会话为只读审查模式' },
    { cmd: '/sandbox network unrestricted', desc: '在当前会话允许出站网络访问' },
    { cmd: '/sandbox escalation on_failure', desc: '仅在沙箱拒绝失败后允许申请提权' },
    { cmd: '/sandbox reset', desc: '清除当前会话覆写，恢复继承全局配置' },
    { cmd: '/sandbox container status', desc: '检查容器后端连通性与活跃会话容器' },
    { cmd: '/sandbox container destroy', desc: '立即销毁当前会话的隔离容器' },
  ];

  var state = {
    tab: 'host',
    loading: true,
    busyAction: null,
    feedback: null,
    hostContext: null,
    hostStatus: null,
    containerPool: { backend: 'none', activeCount: 0, containers: [] },
    extConfig: null,
    healthResult: null,
    globalForm: {
      approvalMode: 'manual',
      mode: 'full_access',
      network: 'disabled',
      escalation: 'on_request',
      failClosed: true,
      writableRootsText: '',
      protectedSubpathsText: '',
      deniedReadPathsText: '',
    },
    sessionForm: {
      mode: 'full_access',
      network: 'disabled',
      escalation: 'on_request',
    },
    containerForm: {
      backend: 'none',
      dockerBinary: 'docker',
      dockerImage: 'python:3.12-slim',
      dockerMemoryMb: '512',
      dockerCpuCount: '1',
      dockerPidsLimit: '256',
      dockerNetworkDisabled: true,
      dockerMountWorkspace: false,
      dockerContainerWorkdir: '/workspace',
      dockerTtlSecs: '1800',
      dockerTimeoutSecs: '60',
      shipyardBaseUrl: '',
      shipyardBayProfile: 'python-default',
      shipyardTokenInput: '',
      shipyardClearToken: false,
      shipyardTokenEnv: '',
      shipyardTtlSecs: '1800',
      shipyardTimeoutSecs: '60',
    },
  };

  function createSelect(options, selectedValue, onChange, disabled, ariaLabel, className) {
    var select = el(
      'select',
      {
        className: className || 'astr-select sb-select-wide',
        disabled: Boolean(disabled),
        ariaLabel: ariaLabel,
        onChange: function (event) {
          onChange(event.target.value);
        },
      },
      options.map(function (opt) {
        return el('option', { value: opt.value, text: opt.label });
      })
    );
    select.value = selectedValue;
    return select;
  }

  function joinLines(items) {
    return Array.isArray(items) ? items.join('\n') : '';
  }

  function parseLines(text) {
    return String(text || '')
      .split(/\r?\n/)
      .map(function (line) {
        return line.trim();
      })
      .filter(function (line) {
        return line.length > 0;
      });
  }

  function modeLabel(mode) {
    if (mode === 'workspace_write') return '工作区沙箱';
    if (mode === 'read_only') return '只读审查';
    if (mode === 'full_access') return '完全访问';
    return String(mode || '未知');
  }

  function modeVariant(mode) {
    if (mode === 'workspace_write') return 'success';
    if (mode === 'read_only') return 'accent';
    return 'warning';
  }

  function approvalLabel(mode) {
    return mode === 'yolo' ? '自动批准 (YOLO)' : '手动确认';
  }

  function osBackendLabel(probe) {
    if (!probe || !probe.available) return '未检测到 OS 沙箱';
    if (probe.backend === 'linux_bwrap') return 'Linux bubblewrap';
    if (probe.backend === 'windows_restricted_token') return 'Windows Restricted Token';
    if (probe.backend === 'macos_seatbelt') return 'macOS seatbelt';
    return probe.backend || 'OS 沙箱已就绪';
  }

  function syncHostForms(hostStatus) {
    if (!hostStatus) return;
    if (hostStatus.globalConfig) {
      var g = hostStatus.globalConfig;
      state.globalForm = {
        approvalMode: g.approvalMode || 'manual',
        mode: g.mode || 'full_access',
        network: g.network || 'disabled',
        escalation: g.escalation || 'on_request',
        failClosed: g.failClosed !== false,
        writableRootsText: joinLines(g.writableRoots),
        protectedSubpathsText: joinLines(g.protectedSubpaths),
        deniedReadPathsText: joinLines(g.deniedReadPaths),
      };
    }
    if (hostStatus.policy) {
      state.sessionForm = {
        mode: hostStatus.policy.mode || 'full_access',
        network: hostStatus.policy.network || 'disabled',
        escalation: hostStatus.policy.escalation || 'on_request',
      };
    }
  }

  function syncContainerForm(cfg) {
    if (!cfg) return;
    var docker = cfg.docker || {};
    var shipyard = cfg.shipyard || {};
    state.containerForm = {
      backend: cfg.backend || 'none',
      dockerBinary: docker.binary || 'docker',
      dockerImage: docker.image || 'python:3.12-slim',
      dockerMemoryMb: String(docker.memoryMb != null ? docker.memoryMb : 512),
      dockerCpuCount: String(docker.cpuCount != null ? docker.cpuCount : 1),
      dockerPidsLimit: String(docker.pidsLimit != null ? docker.pidsLimit : 256),
      dockerNetworkDisabled: docker.networkDisabled !== false,
      dockerMountWorkspace: Boolean(docker.mountWorkspace),
      dockerContainerWorkdir: docker.containerWorkdir || '/workspace',
      dockerTtlSecs: String(docker.ttlSecs != null ? docker.ttlSecs : 1800),
      dockerTimeoutSecs: String(docker.timeoutSecs != null ? docker.timeoutSecs : 60),
      shipyardBaseUrl: shipyard.baseUrl || '',
      shipyardBayProfile: shipyard.bayProfile || 'python-default',
      shipyardTokenInput: '',
      shipyardClearToken: false,
      shipyardTokenEnv: shipyard.tokenEnv || '',
      shipyardTtlSecs: String(shipyard.ttlSecs != null ? shipyard.ttlSecs : 1800),
      shipyardTimeoutSecs: String(shipyard.timeoutSecs != null ? shipyard.timeoutSecs : 60),
    };
  }

  function isPresetActive(preset) {
    var f = state.globalForm;
    var v = preset.values;
    if (v.mode === 'full_access') {
      return f.mode === 'full_access' && f.approvalMode === v.approvalMode;
    }
    return (
      f.mode === v.mode &&
      f.network === v.network &&
      f.escalation === v.escalation &&
      f.approvalMode === v.approvalMode
    );
  }

  async function loadAll(silent) {
    if (!silent) {
      state.loading = true;
      state.feedback = null;
      render();
    } else {
      state.busyAction = 'refresh';
      render();
    }
    try {
      var results = await Promise.all([
        astrcode.api('GET', '/status'),
        astrcode.config.get(),
        astrcode.host.getContext().catch(function () {
          return null;
        }),
      ]);
      var statusPayload = results[0] || {};
      var extConfig = results[1] || {};
      var hostContext = results[2];

      state.hostStatus = statusPayload.hostStatus || null;
      state.containerPool = statusPayload.containerPool || {
        backend: extConfig.backend || 'none',
        activeCount: 0,
        containers: [],
      };
      state.extConfig = extConfig;
      state.hostContext = hostContext;
      syncHostForms(state.hostStatus);
      syncContainerForm(extConfig);
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '加载沙箱状态失败：' + ui.formatError(err),
      };
    } finally {
      state.loading = false;
      if (state.busyAction === 'refresh') {
        state.busyAction = null;
      }
      render();
    }
  }

  async function handleSaveGlobalConfig() {
    if (state.busyAction) return;
    state.busyAction = 'save-global';
    state.feedback = null;
    render();
    try {
      var f = state.globalForm;
      var payload = {
        approvalMode: f.approvalMode,
        mode: f.mode,
        network: f.network,
        escalation: f.escalation,
        failClosed: Boolean(f.failClosed),
        writableRoots: parseLines(f.writableRootsText),
        protectedSubpaths: parseLines(f.protectedSubpathsText),
        deniedReadPaths: parseLines(f.deniedReadPathsText),
      };
      var res = await astrcode.api('POST', '/global-config', payload);
      if (res && res.hostStatus) {
        state.hostStatus = res.hostStatus;
        syncHostForms(res.hostStatus);
      }
      if (res && res.containerPool) {
        state.containerPool = res.containerPool;
      }
      state.feedback = {
        kind: 'success',
        message: '已保存全局沙箱与权限配置至 config.toml 并即时生效。',
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '保存全局配置失败：' + ui.formatError(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  async function handleApplySessionPolicy(reset) {
    if (state.busyAction) return;
    state.busyAction = reset ? 'session-reset' : 'session-apply';
    state.feedback = null;
    render();
    try {
      var body = reset
        ? { reset: true }
        : {
            mode: state.sessionForm.mode,
            network: state.sessionForm.network,
            escalation: state.sessionForm.escalation,
          };
      var res = await astrcode.api('POST', '/session-policy', body);
      if (res && res.hostStatus) {
        state.hostStatus = res.hostStatus;
        syncHostForms(res.hostStatus);
      }
      state.feedback = {
        kind: 'success',
        message: reset
          ? '已清除当前会话覆写，恢复继承全局沙箱策略。'
          : '已将新策略即时应用到当前会话（不修改 config.toml）。',
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '更新当前会话策略失败：' + ui.formatError(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  function parsePositiveInt(raw, label, min, max) {
    var num = Number(String(raw || '').trim());
    if (!Number.isInteger(num) || num < min || num > max) {
      throw new Error(label + ' 必须是 ' + min + ' 到 ' + max + ' 之间的整数');
    }
    return num;
  }

  function parsePositiveFloat(raw, label, min, max) {
    var num = Number(String(raw || '').trim());
    if (!Number.isFinite(num) || num < min || num > max) {
      throw new Error(label + ' 必须是 ' + min + ' 到 ' + max + ' 之间的数值');
    }
    return num;
  }

  function buildContainerPatch() {
    var c = state.containerForm;
    var patch = {
      backend: c.backend,
    };

    if (c.backend === 'docker') {
      var binary = c.dockerBinary.trim();
      var image = c.dockerImage.trim();
      var workdir = c.dockerContainerWorkdir.trim();
      if (!binary) throw new Error('Docker 可执行文件不能为空');
      if (!image) throw new Error('Docker 镜像名不能为空');
      if (!workdir || workdir.charAt(0) !== '/') {
        throw new Error('容器工作目录必须为以 / 开头的绝对路径');
      }
      patch.docker = {
        binary: binary,
        image: image,
        memoryMb: parsePositiveInt(c.dockerMemoryMb, '内存上限 (MiB)', 64, 65536),
        cpuCount: parsePositiveFloat(c.dockerCpuCount, 'CPU 核数', 0.1, 64),
        pidsLimit: parsePositiveInt(c.dockerPidsLimit, '最大进程数', 16, 8192),
        networkDisabled: Boolean(c.dockerNetworkDisabled),
        mountWorkspace: Boolean(c.dockerMountWorkspace),
        containerWorkdir: workdir,
        ttlSecs: parsePositiveInt(c.dockerTtlSecs, '空闲回收秒数', 30, 86400),
        timeoutSecs: parsePositiveInt(c.dockerTimeoutSecs, '单次超时秒数', 1, 600),
      };
    } else if (c.backend === 'shipyard') {
      var baseUrl = c.shipyardBaseUrl.trim();
      var profile = c.shipyardBayProfile.trim();
      if (!baseUrl) throw new Error('选择 Shipyard 后端时必须填写 Bay HTTP 地址');
      if (!profile) throw new Error('Shipyard Bay Profile 不能为空');
      var shipyardPatch = {
        baseUrl: baseUrl,
        bayProfile: profile,
        tokenEnv: c.shipyardTokenEnv.trim(),
        ttlSecs: parsePositiveInt(c.shipyardTtlSecs, '空闲回收秒数', 30, 86400),
        timeoutSecs: parsePositiveInt(c.shipyardTimeoutSecs, '单次超时秒数', 1, 600),
      };
      if (c.shipyardClearToken) {
        shipyardPatch.clearToken = true;
      } else if (c.shipyardTokenInput.trim()) {
        shipyardPatch.token = c.shipyardTokenInput.trim();
      }
      patch.shipyard = shipyardPatch;
    }

    return patch;
  }

  async function handleSaveContainerConfig() {
    if (state.busyAction) return;
    var patch;
    try {
      patch = buildContainerPatch();
    } catch (err) {
      state.feedback = { kind: 'error', message: ui.formatError(err) };
      render();
      return;
    }

    state.busyAction = 'save-container';
    state.feedback = null;
    render();
    try {
      var res = await astrcode.config.update(patch);
      var nextCfg = res && res.config ? res.config : await astrcode.config.get();
      state.extConfig = nextCfg;
      syncContainerForm(nextCfg);
      state.healthResult = null;
      var statusPayload = await astrcode.api('GET', '/status').catch(function () {
        return null;
      });
      if (statusPayload && statusPayload.containerPool) {
        state.containerPool = statusPayload.containerPool;
      }
      state.feedback = {
        kind: res && res.warning ? 'warning' : 'success',
        message:
          res && res.warning
            ? '已保存容器沙箱配置；' + res.warning
            : '已保存容器沙箱配置并重新加载扩展。',
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '保存容器配置失败：' + ui.formatError(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  async function handleCheckHealth() {
    if (state.busyAction) return;
    state.busyAction = 'health';
    state.feedback = null;
    render();
    try {
      var health = await astrcode.api('GET', '/health');
      state.healthResult = health;
      state.feedback = {
        kind: health && health.available ? 'success' : 'warning',
        message:
          (health && health.available ? '容器后端可用：' : '容器后端不可用：') +
          ((health && health.detail) || '无详情'),
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '连通性检测失败：' + ui.formatError(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  async function handleDestroyContainers(targetSessionId, destroyAll) {
    if (state.busyAction) return;
    state.busyAction = destroyAll ? 'destroy-all' : 'destroy-' + targetSessionId;
    state.feedback = null;
    render();
    try {
      var body = destroyAll ? { all: true } : { sessionId: targetSessionId };
      var res = await astrcode.api('POST', '/containers/destroy', body);
      if (res && res.containerPool) {
        state.containerPool = res.containerPool;
      }
      state.feedback = {
        kind: 'success',
        message: destroyAll
          ? '已销毁全部 ' + (res && res.destroyed != null ? res.destroyed : 0) + ' 个会话容器。'
          : '已销毁会话 ' + targetSessionId + ' 的容器。',
      };
    } catch (err) {
      state.feedback = {
        kind: 'error',
        message: '销毁容器失败：' + ui.formatError(err),
      };
    } finally {
      state.busyAction = null;
      render();
    }
  }

  function renderHeader(busy) {
    var probe = state.hostStatus && state.hostStatus.probe;
    var globalCfg = state.hostStatus && state.hostStatus.globalConfig;
    var activeMode =
      (globalCfg && globalCfg.mode) ||
      (state.hostStatus && state.hostStatus.policy && state.hostStatus.policy.mode) ||
      'full_access';
    var activeApproval = (globalCfg && globalCfg.approvalMode) || 'manual';
    var backend = (state.extConfig && state.extConfig.backend) || state.containerPool.backend || 'none';

    var capabilities = probe
      ? [
          { label: '文件系统写隔离', ok: Boolean(probe.enforcesFilesystemWrites) },
          { label: '受保护子路径', ok: Boolean(probe.enforcesProtectedSubpaths) },
          { label: '敏感路径读拦截', ok: Boolean(probe.enforcesDeniedReads) },
          { label: '子进程断网', ok: Boolean(probe.enforcesNetworkIsolation) },
        ]
      : [];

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
            el('h1', { className: 'astr-title', text: '沙箱与权限' }),
            ui.badge(modeLabel(activeMode), modeVariant(activeMode), true),
            ui.badge(
              approvalLabel(activeApproval),
              activeApproval === 'yolo' ? 'warning' : 'accent'
            ),
            ui.badge(
              osBackendLabel(probe),
              probe && probe.available ? 'success' : 'warning',
              true
            ),
            ui.badge('容器: ' + backend, backend === 'none' ? 'neutral' : 'accent')
          ),
          el('p', {
            className: 'astr-subtitle',
            text: '统一管理宿主机 OS 进程沙箱、工具批准策略、单会话实时覆写与独立容器沙箱，取代旧版孤立权限开关。',
          })
        ),
        el(
          'div',
          { className: 'astr-row' },
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            disabled: busy,
            text: state.busyAction === 'refresh' ? '刷新中...' : '刷新',
            onClick: function () {
              void loadAll(true);
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '插件管理',
            onClick: function () {
              astrcode.host.openPlugins();
            },
          })
        )
      ),
      capabilities.length > 0
        ? el(
            'div',
            { className: 'sb-cap-row' },
            capabilities.map(function (cap) {
              return ui.badge(
                (cap.ok ? '✓ ' : '– ') + cap.label,
                cap.ok ? 'success' : 'neutral'
              );
            })
          )
        : null,
      probe && probe.detail
        ? el('div', { className: 'sb-probe-detail', text: '宿主机探针：' + probe.detail })
        : null
    );
  }

  function renderTabs() {
    var activeCount = (state.containerPool && state.containerPool.activeCount) || 0;
    return el(
      'div',
      { className: 'astr-between astr-wrap' },
      el(
        'div',
        { className: 'astr-tabs', role: 'tablist' },
        el('button', {
          type: 'button',
          role: 'tab',
          className: 'astr-tab',
          'data-active': state.tab === 'host' ? 'true' : 'false',
          text: '权限与 OS 沙箱',
          onClick: function () {
            state.tab = 'host';
            render();
          },
        }),
        el('button', {
          type: 'button',
          role: 'tab',
          className: 'astr-tab',
          'data-active': state.tab === 'container' ? 'true' : 'false',
          text: activeCount > 0 ? '容器沙箱与运维 (' + activeCount + ')' : '容器沙箱与运维',
          onClick: function () {
            state.tab = 'container';
            render();
          },
        })
      ),
      el('span', { className: 'astr-mono astr-muted', text: 'astrcode-sandbox' })
    );
  }

  function renderPresetsSection(busy, canPersist) {
    return el(
      'div',
      { className: 'sb-stack' },
      el(
        'div',
        { className: 'astr-between astr-wrap' },
        el(
          'div',
          null,
          el('div', { className: 'astr-card-title', text: '快捷安全预设' }),
          el('div', {
            className: 'astr-panel-hint',
            text: '一键填充常用沙箱与审批组合；点选后点击下方「保存全局配置」写入 config.toml。',
          })
        )
      ),
      el(
        'div',
        { className: 'sb-presets' },
        PRESETS.map(function (preset) {
          var active = isPresetActive(preset);
          return el(
            'button',
            {
              type: 'button',
              className: 'sb-preset-card',
              'data-active': active ? 'true' : 'false',
              disabled: busy || !canPersist,
              onClick: function () {
                state.globalForm.mode = preset.values.mode;
                state.globalForm.network = preset.values.network;
                state.globalForm.escalation = preset.values.escalation;
                state.globalForm.approvalMode = preset.values.approvalMode;
                state.feedback = {
                  kind: 'warning',
                  message: '已套用「' + preset.title + '」预设，请点击下方「保存全局配置」写入并生效。',
                };
                render();
              },
            },
            el(
              'div',
              { className: 'sb-preset-head' },
              el('span', { className: 'sb-preset-title', text: preset.title }),
              ui.badge(preset.tag, preset.tagVariant)
            ),
            el('div', { className: 'sb-preset-desc', text: preset.description }),
            el(
              'div',
              { className: 'sb-preset-meta' },
              ui.badge(preset.values.mode, 'neutral'),
              ui.badge('net:' + preset.values.network, 'neutral'),
              ui.badge('approval:' + preset.values.approvalMode, 'neutral')
            )
          );
        })
      )
    );
  }

  function renderGlobalConfigPanel(busy, canPersist) {
    var f = state.globalForm;
    var saving = state.busyAction === 'save-global';
    var controlsDisabled = busy || !canPersist;

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', { className: 'astr-panel-head-title', text: '全局默认策略（持久化至 config.toml）' }),
        el('div', {
          className: 'astr-panel-head-desc',
          text: canPersist
            ? '同时管理 [sandbox] 与 runtime.approvalMode，保存后热生效且不会销毁运行中的会话容器。'
            : '当前宿主运行环境未绑定全局配置持久化端口，以下策略仅以只读方式展示。',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '工具批准策略 (approvalMode)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: 'manual 在非沙箱模式或越界提权时请求确认；yolo 自动放行全部工具调用。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          createSelect(
            APPROVAL_OPTIONS,
            f.approvalMode,
            function (val) {
              state.globalForm.approvalMode = val;
              state.feedback = null;
              render();
            },
            controlsDisabled,
            '工具批准策略'
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '文件系统隔离级别 (mode)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: 'workspace_write 仅限工作区可写；read_only 禁止一切写入；full_access 关闭 OS 隔离。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          createSelect(
            MODE_OPTIONS,
            f.mode,
            function (val) {
              state.globalForm.mode = val;
              state.feedback = null;
              render();
            },
            controlsDisabled,
            '文件系统隔离级别'
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '出站网络策略 (network)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: '在非 full_access 模式下控制网络工具与支持断网的 OS 沙箱子进程是否允许外连。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          createSelect(
            NETWORK_OPTIONS,
            f.network,
            function (val) {
              state.globalForm.network = val;
              state.feedback = null;
              render();
            },
            controlsDisabled,
            '出站网络策略'
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '沙箱受阻提权策略 (escalation)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: '控制命令因沙箱权限被拒时是否允许通过交互式确认临时提权执行。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          createSelect(
            ESCALATION_OPTIONS,
            f.escalation,
            function (val) {
              state.globalForm.escalation = val;
              state.feedback = null;
              render();
            },
            controlsDisabled,
            '提权策略'
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '严格失败关闭 (failClosed)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: '开启后，当宿主机缺少可用 OS 沙箱后端时直接拒绝执行命令，而不是静默降级为无隔离。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          ui.switch(
            f.failClosed,
            function (next) {
              state.globalForm.failClosed = next;
              state.feedback = null;
              render();
            },
            controlsDisabled,
            '严格失败关闭'
          )
        )
      ),
      el(
        'div',
        { className: 'sb-panel-block' },
        el(
          'div',
          { className: 'astr-field' },
          el('label', { className: 'astr-label', text: '额外可写目录 (writableRoots，每行一条绝对路径或 ~ 路径)' }),
          el('textarea', {
            className: 'sb-textarea',
            value: f.writableRootsText,
            disabled: controlsDisabled,
            placeholder: '留空表示仅允许当前工作区可写，例如：\n~/build-cache',
            onInput: function (event) {
              state.globalForm.writableRootsText = event.target.value;
            },
          })
        ),
        el(
          'div',
          { className: 'sb-grid-2' },
          el(
            'div',
            { className: 'astr-field' },
            el('label', { className: 'astr-label', text: '工作区受保护只读子路径 (protectedSubpaths)' }),
            el('textarea', {
              className: 'sb-textarea',
              value: f.protectedSubpathsText,
              disabled: controlsDisabled,
              placeholder: '.git/hooks\n.git/config\n.astrcode',
              onInput: function (event) {
                state.globalForm.protectedSubpathsText = event.target.value;
              },
            })
          ),
          el(
            'div',
            { className: 'astr-field' },
            el('label', { className: 'astr-label', text: '禁止读取的宿主机敏感路径 (deniedReadPaths)' }),
            el('textarea', {
              className: 'sb-textarea',
              value: f.deniedReadPathsText,
              disabled: controlsDisabled,
              placeholder: '~/.ssh\n~/.aws\n~/.gnupg\n~/.kube\n~/.astrcode/config.toml',
              onInput: function (event) {
                state.globalForm.deniedReadPathsText = event.target.value;
              },
            })
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel-footer' },
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-ghost',
          disabled: controlsDisabled,
          text: '重置未保存修改',
          onClick: function () {
            syncHostForms(state.hostStatus);
            state.feedback = null;
            render();
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary',
          disabled: controlsDisabled,
          text: saving ? '保存中...' : '保存全局配置',
          onClick: function () {
            void handleSaveGlobalConfig();
          },
        })
      )
    );
  }

  function renderSessionOverridePanel(busy) {
    var activeSessionId = state.hostContext && state.hostContext.activeSessionId;
    var policy = state.hostStatus && state.hostStatus.policy;
    var overrideActive = Boolean(state.hostStatus && state.hostStatus.sessionOverrideActive);

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head astr-between astr-wrap' },
        el(
          'div',
          null,
          el('div', { className: 'astr-panel-head-title', text: '当前会话实时覆写（仅内存态）' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: activeSessionId
              ? '对当前活动会话临时调整策略，不影响其他会话和 config.toml。'
              : '当前未打开活动会话；进入对话后可在此临时覆写，或直接输入 /sandbox 命令。',
          })
        ),
        activeSessionId
          ? ui.badge(overrideActive ? '已启用会话覆写' : '继承全局配置', overrideActive ? 'accent' : 'neutral')
          : null
      ),
      activeSessionId
        ? el(
            'div',
            { className: 'sb-panel-block' },
            el(
              'div',
              { className: 'astr-kv-list' },
              el(
                'div',
                { className: 'astr-kv-row' },
                el('span', { className: 'astr-kv-key', text: '活动会话' }),
                el('span', { className: 'astr-kv-val astr-mono', text: activeSessionId })
              ),
              policy && policy.workingDir
                ? el(
                    'div',
                    { className: 'astr-kv-row' },
                    el('span', { className: 'astr-kv-key', text: '会话工作目录' }),
                    el('span', {
                      className: 'astr-kv-val astr-mono',
                      title: policy.workingDir,
                      text: policy.workingDir,
                    })
                  )
                : null,
              policy && policy.fingerprint
                ? el(
                    'div',
                    { className: 'astr-kv-row' },
                    el('span', { className: 'astr-kv-key', text: '生效策略指纹' }),
                    el('span', { className: 'astr-kv-val astr-mono', text: policy.fingerprint })
                  )
                : null
            ),
            el(
              'div',
              { className: 'sb-session-grid' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '会话隔离模式' }),
                createSelect(
                  MODE_OPTIONS,
                  state.sessionForm.mode,
                  function (val) {
                    state.sessionForm.mode = val;
                    render();
                  },
                  busy,
                  '会话隔离模式',
                  'astr-select'
                )
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '会话网络策略' }),
                createSelect(
                  NETWORK_OPTIONS,
                  state.sessionForm.network,
                  function (val) {
                    state.sessionForm.network = val;
                    render();
                  },
                  busy,
                  '会话网络策略',
                  'astr-select'
                )
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '会话提权策略' }),
                createSelect(
                  ESCALATION_OPTIONS,
                  state.sessionForm.escalation,
                  function (val) {
                    state.sessionForm.escalation = val;
                    render();
                  },
                  busy,
                  '会话提权策略',
                  'astr-select'
                )
              )
            )
          )
        : el('div', {
            className: 'sb-empty',
            text: '当前没有选中的活动会话。你可以先保存上方的全局默认策略，之后新建或打开会话时自动生效。',
          }),
      activeSessionId
        ? el(
            'div',
            { className: 'astr-panel-footer' },
            el('button', {
              type: 'button',
              className: 'astr-btn',
              disabled: busy || !overrideActive,
              text: state.busyAction === 'session-reset' ? '恢复中...' : '恢复继承全局',
              onClick: function () {
                void handleApplySessionPolicy(true);
              },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-primary',
              disabled: busy,
              text: state.busyAction === 'session-apply' ? '应用中...' : '仅应用到当前会话',
              onClick: function () {
                void handleApplySessionPolicy(false);
              },
            })
          )
        : null
    );
  }

  function renderContainerConfigPanel(busy) {
    var c = state.containerForm;
    var shipyardView = (state.extConfig && state.extConfig.shipyard) || {};
    var saving = state.busyAction === 'save-container';
    var checking = state.busyAction === 'health';

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', { className: 'astr-panel-head-title', text: '容器沙箱后端配置（[extensions.astrcode-sandbox]）' }),
        el('div', {
          className: 'astr-panel-head-desc',
          text: '为 sandbox_exec / sandbox_python / sandbox_files 提供独立隔离容器；选择 none 时仅使用宿主机 OS 沙箱。',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title', text: '容器后端类型 (backend)' }),
          el('div', {
            className: 'astr-panel-hint',
            text: '支持本地 Docker / Podman CLI 或远端 AstrBot Shipyard Bay HTTP API。',
          })
        ),
        el(
          'div',
          { className: 'astr-row-controls' },
          createSelect(
            BACKEND_OPTIONS,
            c.backend,
            function (val) {
              state.containerForm.backend = val;
              state.feedback = null;
              render();
            },
            busy,
            '容器后端类型'
          )
        )
      ),
      c.backend === 'docker'
        ? el(
            'div',
            { className: 'sb-panel-block' },
            el(
              'div',
              { className: 'sb-grid-2' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '可执行文件 (binary)' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.dockerBinary,
                  disabled: busy,
                  placeholder: 'docker',
                  onInput: function (e) {
                    state.containerForm.dockerBinary = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '基础镜像 (image)' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.dockerImage,
                  disabled: busy,
                  placeholder: 'python:3.12-slim',
                  onInput: function (e) {
                    state.containerForm.dockerImage = e.target.value;
                  },
                })
              )
            ),
            el(
              'div',
              { className: 'sb-grid-3' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '内存上限 MiB (64–65536)' }),
                el('input', {
                  type: 'number',
                  min: 64,
                  max: 65536,
                  className: 'astr-input',
                  value: c.dockerMemoryMb,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.dockerMemoryMb = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: 'CPU 核数 (0.1–64)' }),
                el('input', {
                  type: 'number',
                  min: 0.1,
                  max: 64,
                  step: 0.1,
                  className: 'astr-input',
                  value: c.dockerCpuCount,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.dockerCpuCount = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '最大进程数 (16–8192)' }),
                el('input', {
                  type: 'number',
                  min: 16,
                  max: 8192,
                  className: 'astr-input',
                  value: c.dockerPidsLimit,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.dockerPidsLimit = e.target.value;
                  },
                })
              )
            ),
            el(
              'div',
              { className: 'sb-grid-3' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '容器工作目录' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.dockerContainerWorkdir,
                  disabled: busy,
                  placeholder: '/workspace',
                  onInput: function (e) {
                    state.containerForm.dockerContainerWorkdir = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '空闲回收 TTL（秒）' }),
                el('input', {
                  type: 'number',
                  min: 30,
                  max: 86400,
                  className: 'astr-input',
                  value: c.dockerTtlSecs,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.dockerTtlSecs = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '默认执行超时（秒）' }),
                el('input', {
                  type: 'number',
                  min: 1,
                  max: 600,
                  className: 'astr-input',
                  value: c.dockerTimeoutSecs,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.dockerTimeoutSecs = e.target.value;
                  },
                })
              )
            )
          )
        : null,
      c.backend === 'docker'
        ? el(
            'div',
            { className: 'astr-panel-row' },
            el(
              'div',
              { className: 'astr-panel-meta' },
              el('div', { className: 'astr-panel-title', text: '容器断网 (--network=none)' }),
              el('div', {
                className: 'astr-panel-hint',
                text: '默认关闭容器出站网络，防止敏感代码在容器中外泄。',
              })
            ),
            ui.switch(
              c.dockerNetworkDisabled,
              function (next) {
                state.containerForm.dockerNetworkDisabled = next;
                render();
              },
              busy,
              '容器断网'
            )
          )
        : null,
      c.backend === 'docker'
        ? el(
            'div',
            { className: 'astr-panel-row' },
            el(
              'div',
              { className: 'astr-panel-meta' },
              el('div', { className: 'astr-panel-title', text: '挂载宿主机工作区 (mountWorkspace)' }),
              el('div', {
                className: 'astr-panel-hint',
                text: '将当前会话工作目录挂载进容器工作目录；关闭时容器拥有完全隔离的文件系统。',
              })
            ),
            ui.switch(
              c.dockerMountWorkspace,
              function (next) {
                state.containerForm.dockerMountWorkspace = next;
                render();
              },
              busy,
              '挂载宿主机工作区'
            )
          )
        : null,
      c.backend === 'shipyard'
        ? el(
            'div',
            { className: 'sb-panel-block' },
            el(
              'div',
              { className: 'sb-grid-2' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: 'Bay HTTP 地址 (baseUrl)' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.shipyardBaseUrl,
                  disabled: busy,
                  placeholder: 'http://127.0.0.1:8123',
                  onInput: function (e) {
                    state.containerForm.shipyardBaseUrl = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: 'Bay Profile (bayProfile)' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.shipyardBayProfile,
                  disabled: busy,
                  placeholder: 'python-default',
                  onInput: function (e) {
                    state.containerForm.shipyardBayProfile = e.target.value;
                  },
                })
              )
            ),
            el(
              'div',
              { className: 'sb-grid-2' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: 'Bearer Token（留空保持不变）' }),
                el('input', {
                  type: 'password',
                  className: 'astr-input astr-mono',
                  value: c.shipyardTokenInput,
                  disabled: busy || c.shipyardClearToken,
                  autocomplete: 'off',
                  placeholder: shipyardView.tokenPreview
                    ? '已配置: ' + shipyardView.tokenPreview
                    : '可选，建议优先使用环境变量',
                  onInput: function (e) {
                    state.containerForm.shipyardTokenInput = e.target.value;
                  },
                }),
                shipyardView.tokenConfigured
                  ? el(
                      'div',
                      { className: 'sb-token-bar' },
                      ui.badge(
                        shipyardView.tokenPreview
                          ? '已保存内联 Token (' + shipyardView.tokenPreview + ')'
                          : '已从环境变量解析 Token',
                        'success'
                      ),
                      shipyardView.tokenPreview
                        ? el('button', {
                            type: 'button',
                            className: 'astr-btn astr-btn-sm astr-btn-ghost',
                            disabled: busy,
                            text: c.shipyardClearToken ? '取消清除 Token' : '清除已保存 Token',
                            onClick: function () {
                              state.containerForm.shipyardClearToken =
                                !state.containerForm.shipyardClearToken;
                              if (state.containerForm.shipyardClearToken) {
                                state.containerForm.shipyardTokenInput = '';
                              }
                              render();
                            },
                          })
                        : null
                    )
                  : null
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: 'Token 环境变量名 (tokenEnv)' }),
                el('input', {
                  type: 'text',
                  className: 'astr-input astr-mono',
                  value: c.shipyardTokenEnv,
                  disabled: busy,
                  placeholder: '例如 SHIPYARD_TOKEN',
                  onInput: function (e) {
                    state.containerForm.shipyardTokenEnv = e.target.value;
                  },
                })
              )
            ),
            el(
              'div',
              { className: 'sb-grid-2' },
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '空闲回收 TTL（秒）' }),
                el('input', {
                  type: 'number',
                  min: 30,
                  max: 86400,
                  className: 'astr-input',
                  value: c.shipyardTtlSecs,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.shipyardTtlSecs = e.target.value;
                  },
                })
              ),
              el(
                'div',
                { className: 'astr-field' },
                el('label', { className: 'astr-label', text: '默认执行超时（秒）' }),
                el('input', {
                  type: 'number',
                  min: 1,
                  max: 600,
                  className: 'astr-input',
                  value: c.shipyardTimeoutSecs,
                  disabled: busy,
                  onInput: function (e) {
                    state.containerForm.shipyardTimeoutSecs = e.target.value;
                  },
                })
              )
            )
          )
        : null,
      el(
        'div',
        { className: 'astr-panel-footer' },
        el('button', {
          type: 'button',
          className: 'astr-btn',
          disabled: busy,
          text: checking ? '检测中...' : '检测当前后端连通性',
          onClick: function () {
            void handleCheckHealth();
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary',
          disabled: busy,
          text: saving ? '保存中...' : '保存容器配置',
          onClick: function () {
            void handleSaveContainerConfig();
          },
        })
      )
    );
  }

  function renderActiveContainersPanel(busy) {
    var containers = (state.containerPool && state.containerPool.containers) || [];

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head astr-between astr-wrap' },
        el(
          'div',
          null,
          el('div', {
            className: 'astr-panel-head-title',
            text: '活跃会话容器 (' + containers.length + ')',
          }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: '会话关闭、删除或空闲超过 TTL 时会自动清理；也可在此手动立即销毁。',
          })
        ),
        containers.length > 0
          ? el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm astr-btn-danger',
              disabled: busy,
              text: state.busyAction === 'destroy-all' ? '销毁中...' : '销毁全部容器',
              onClick: function () {
                void handleDestroyContainers(null, true);
              },
            })
          : null
      ),
      containers.length === 0
        ? el('div', {
            className: 'sb-empty',
            text: '当前没有活跃的会话容器。启用 Docker 或 Shipyard 后，在对话中调用 sandbox_exec / sandbox_python / sandbox_files 时会按需创建。',
          })
        : containers.map(function (item) {
            var destroying = state.busyAction === 'destroy-' + item.sessionId;
            return el(
              'div',
              { className: 'sb-container-item' },
              el(
                'div',
                { className: 'astr-panel-meta' },
                el(
                  'div',
                  { className: 'astr-row astr-wrap' },
                  el('span', { className: 'astr-mono', text: item.containerId }),
                  ui.badge(item.backend, 'accent'),
                  ui.badge('idle ' + item.idleSecs + 's / ' + item.ttlSecs + 's', 'neutral')
                ),
                el('div', {
                  className: 'astr-panel-hint astr-mono',
                  text: 'session: ' + item.sessionId + ' · workdir: ' + item.workdir,
                })
              ),
              el('button', {
                type: 'button',
                className: 'astr-btn astr-btn-sm astr-btn-danger',
                disabled: busy,
                text: destroying ? '销毁中...' : '销毁',
                onClick: function () {
                  void handleDestroyContainers(item.sessionId, false);
                },
              })
            );
          })
    );
  }

  function renderCommandsCard() {
    return el(
      'details',
      { className: 'astr-card-soft sb-details' },
      el('summary', { text: '/sandbox 对话快捷命令参考（点击展开）' }),
      el(
        'div',
        { className: 'sb-cmd-list' },
        SLASH_COMMANDS.map(function (entry) {
          return el(
            'div',
            { className: 'sb-cmd-row' },
            el(
              'div',
              { className: 'astr-panel-meta' },
              el('div', { className: 'astr-mono', text: entry.cmd }),
              el('div', { className: 'astr-muted', text: entry.desc })
            ),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm astr-btn-ghost',
              text: '复制',
              onClick: function () {
                void astrcode.host
                  .copyText(entry.cmd)
                  .then(function () {
                    state.feedback = {
                      kind: 'success',
                      message: '已复制命令：' + entry.cmd,
                    };
                    render();
                  })
                  .catch(function (err) {
                    state.feedback = {
                      kind: 'error',
                      message: '复制失败：' + ui.formatError(err),
                    };
                    render();
                  });
              },
            })
          );
        })
      )
    );
  }

  function render() {
    var root = document.getElementById('app');
    if (!root) return;
    root.textContent = '';

    if (state.loading) {
      root.appendChild(ui.loadingCard('正在加载沙箱与权限配置...'));
      return;
    }

    var busy = state.busyAction !== null;
    var canPersistGlobal = Boolean(state.hostStatus && state.hostStatus.globalConfig);

    root.appendChild(renderHeader(busy));
    root.appendChild(renderTabs());

    var feedbackNode = ui.alert(state.feedback);
    if (feedbackNode) root.appendChild(feedbackNode);

    if (state.tab === 'host') {
      root.appendChild(renderPresetsSection(busy, canPersistGlobal));
      root.appendChild(renderGlobalConfigPanel(busy, canPersistGlobal));
      root.appendChild(renderSessionOverridePanel(busy));
    } else {
      root.appendChild(renderContainerConfigPanel(busy));
      root.appendChild(renderActiveContainersPanel(busy));
      root.appendChild(renderCommandsCard());
    }
  }

  void loadAll(false);
})();
