(function () {
  'use strict';

  var astrcode = window.astrcode;
  var ui = astrcode.ui;
  var el = ui.el;

  var TABS = [
    { id: 'overview', label: '概览与统计' },
    { id: 'records', label: '记忆与待确认' },
    { id: 'timeline', label: '时间线' },
    { id: 'profiles', label: '画像与手写区' },
    { id: 'debug', label: '召回调试台' },
    { id: 'settings', label: '配置与 Embedding' },
    { id: 'audit', label: '审计与导入导出' },
  ];

  var POTION_MIRRORS = [
    {
      label: 'HuggingFace 官方',
      url: 'https://huggingface.co/minishlab/potion-multilingual-128M/resolve/main',
    },
    {
      label: 'HF-Mirror 国内镜像',
      url: 'https://hf-mirror.com/minishlab/potion-multilingual-128M/resolve/main',
    },
  ];

  var DEFAULTS = {
    extractionModel: 'session',
    extractionGuidance: '',
    autoExtract: true,
    extractMode: 'daily',
    extractIntervalHours: 24,
    extractPreferredHourLocal: '',
    idleExtractSecs: 180,
    prefixCacheTtlSecs: 240,
    l2AutoRecall: false,
    l2TokenBudget: 400,
    l1OwnerTokenBudget: 1500,
    l1ProjectTokenBudget: 1000,
    l1EntityTokenBudget: 300,
    l15ProjectTokenBudget: 400,
    l15EntityTokenBudget: 200,
    dreamIdleSecs: 600,
    dreamMinWrites: 10,
    projectStaleDays: 28,
    ephemeralStaleDays: 30,
    vecThresholdOverride: '',
    covThreshold: 0.28,
    idfFloor: 1.1,
    enableTimelineOrdering: true,
    enableEpisodes: true,
    embeddingMode: 'auto',
    embeddingApiBaseUrl: '',
    embeddingApiKey: '',
    embeddingApiKeyEnv: '',
    embeddingApiModel: '',
    embeddingApiChunkChars: 1200,
    embeddingLocalModelDir: '',
    embeddingLocalDownloadBaseUrl:
      'https://huggingface.co/minishlab/potion-multilingual-128M/resolve/main',
  };

  function formFromConfig(cfg) {
    cfg = cfg && typeof cfg === 'object' ? cfg : {};
    var em = cfg.embedding || {};
    return {
      enabled: Boolean(cfg.enabled),
      extractionModel: cfg.extractionModel || DEFAULTS.extractionModel,
      extractionGuidance: cfg.extractionGuidance || '',
      autoExtract: cfg.autoExtract !== undefined ? Boolean(cfg.autoExtract) : DEFAULTS.autoExtract,
      extractMode: cfg.extractMode || DEFAULTS.extractMode,
      extractIntervalHours: String(
        cfg.extractIntervalHours != null
          ? cfg.extractIntervalHours
          : DEFAULTS.extractIntervalHours
      ),
      extractPreferredHourLocal:
        cfg.extractPreferredHourLocal != null ? String(cfg.extractPreferredHourLocal) : '',
      idleExtractSecs: String(
        cfg.idleExtractSecs != null ? cfg.idleExtractSecs : DEFAULTS.idleExtractSecs
      ),
      prefixCacheTtlSecs: String(
        cfg.prefixCacheTtlSecs != null ? cfg.prefixCacheTtlSecs : DEFAULTS.prefixCacheTtlSecs
      ),
      l2AutoRecall:
        cfg.l2AutoRecall !== undefined ? Boolean(cfg.l2AutoRecall) : DEFAULTS.l2AutoRecall,
      l2TokenBudget: String(cfg.l2TokenBudget != null ? cfg.l2TokenBudget : DEFAULTS.l2TokenBudget),
      l1OwnerTokenBudget: String(
        cfg.l1OwnerTokenBudget != null ? cfg.l1OwnerTokenBudget : DEFAULTS.l1OwnerTokenBudget
      ),
      l1ProjectTokenBudget: String(
        cfg.l1ProjectTokenBudget != null ? cfg.l1ProjectTokenBudget : DEFAULTS.l1ProjectTokenBudget
      ),
      l1EntityTokenBudget: String(
        cfg.l1EntityTokenBudget != null ? cfg.l1EntityTokenBudget : DEFAULTS.l1EntityTokenBudget
      ),
      l15ProjectTokenBudget: String(
        cfg.l15ProjectTokenBudget != null
          ? cfg.l15ProjectTokenBudget
          : DEFAULTS.l15ProjectTokenBudget
      ),
      l15EntityTokenBudget: String(
        cfg.l15EntityTokenBudget != null ? cfg.l15EntityTokenBudget : DEFAULTS.l15EntityTokenBudget
      ),
      dreamIdleSecs: String(cfg.dreamIdleSecs != null ? cfg.dreamIdleSecs : DEFAULTS.dreamIdleSecs),
      dreamMinWrites: String(
        cfg.dreamMinWrites != null ? cfg.dreamMinWrites : DEFAULTS.dreamMinWrites
      ),
      projectStaleDays: String(
        cfg.projectStaleDays != null ? cfg.projectStaleDays : DEFAULTS.projectStaleDays
      ),
      ephemeralStaleDays: String(
        cfg.ephemeralStaleDays != null ? cfg.ephemeralStaleDays : DEFAULTS.ephemeralStaleDays
      ),
      vecThresholdOverride:
        cfg.vecThresholdOverride != null ? String(cfg.vecThresholdOverride) : '',
      covThreshold: String(cfg.covThreshold != null ? cfg.covThreshold : DEFAULTS.covThreshold),
      idfFloor: String(cfg.idfFloor != null ? cfg.idfFloor : DEFAULTS.idfFloor),
      enableTimelineOrdering:
        cfg.enableTimelineOrdering !== undefined
          ? Boolean(cfg.enableTimelineOrdering)
          : DEFAULTS.enableTimelineOrdering,
      enableEpisodes:
        cfg.enableEpisodes !== undefined ? Boolean(cfg.enableEpisodes) : DEFAULTS.enableEpisodes,
      embeddingMode: em.mode || DEFAULTS.embeddingMode,
      embeddingApiBaseUrl: em.apiBaseUrl || '',
      embeddingApiKey: '',
      clearEmbeddingApiKey: false,
      embeddingApiKeyEnv: em.apiKeyEnv || '',
      embeddingApiModel: em.apiModel || '',
      embeddingApiChunkChars: String(
        em.apiChunkChars != null ? em.apiChunkChars : DEFAULTS.embeddingApiChunkChars
      ),
      embeddingLocalModelDir: em.localModelDir || '',
      embeddingLocalDownloadBaseUrl:
        em.localDownloadBaseUrl || DEFAULTS.embeddingLocalDownloadBaseUrl,
    };
  }

  var state = {
    tab: 'overview',
    loading: true,
    busy: false,
    feedback: null,
    config: null,
    form: formFromConfig(null),
    overview: null,
    models: [],
    activeScope: 'owner',
    records: [],
    promotions: [],
    recordFilterScope: 'all',
    recordFilterStatus: 'active',
    newScope: 'owner',
    newKind: 'fact',
    newTopic: '',
    newContent: '',
    newSensitive: false,
    newOccurredAt: '',
    profileData: null,
    manualDraft: '',
    timelineScope: 'owner',
    timelineFrom: '',
    timelineTo: '',
    timelineIncludeHistory: true,
    timelineData: null,
    debugScopes: 'owner',
    debugQuery: '',
    debugTimeFrom: '',
    debugTimeTo: '',
    debugIncludeHistory: false,
    debugResult: null,
    auditEntries: [],
    auditScopeFilter: 'all',
    auditRecordIdFilter: '',
    exportScope: 'owner',
    exportContent: '',
    importContent: '',
    embeddingStatus: null,
    downloadPollTimer: null,
    downloadPollInFlight: false,
    tabRequestSeq: 0,
  };

  function setFeedback(kind, message) {
    state.feedback = message ? { kind: kind, message: message } : null;
  }

  function formatBytes(bytes) {
    var n = Number(bytes || 0);
    if (!Number.isFinite(n) || n <= 0) return '0 B';
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(2) + ' MB';
    return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  }

  function isDownloadRunning(dl) {
    if (!dl || !dl.status) return false;
    return (
      dl.status === 'downloading_tokenizer' ||
      dl.status === 'downloading_weights' ||
      dl.status === 'building_caches'
    );
  }

  function stopDownloadPolling() {
    if (state.downloadPollTimer) {
      clearInterval(state.downloadPollTimer);
      state.downloadPollTimer = null;
    }
  }

  function syncEmbeddingStatus(st) {
    if (!st) return;
    state.embeddingStatus = st;
    if (state.overview) state.overview.embedding = st;
    if (isDownloadRunning(st.download)) {
      if (!state.downloadPollTimer) {
        state.downloadPollTimer = setInterval(async function () {
          if (state.downloadPollInFlight) return;
          state.downloadPollInFlight = true;
          try {
            var next = await astrcode.api('GET', '/embedding/status');
            if (next) {
              state.embeddingStatus = next;
              if (state.overview) state.overview.embedding = next;
              if (!isDownloadRunning(next.download)) {
                stopDownloadPolling();
                setFeedback(
                  next.download && next.download.status === 'completed' ? 'success' : 'warning',
                  (next.download && next.download.message) || '本地模型状态已更新'
                );
              }
              render();
            }
          } catch (_e) {
            stopDownloadPolling();
          } finally {
            state.downloadPollInFlight = false;
          }
        }, 1500);
      }
    } else {
      stopDownloadPolling();
    }
  }

  function knownScopes() {
    var set = { owner: true };
    if (state.overview && Array.isArray(state.overview.scopes)) {
      state.overview.scopes.forEach(function (s) {
        set[s.scope] = true;
      });
    }
    if (state.overview && Array.isArray(state.overview.projects)) {
      state.overview.projects.forEach(function (p) {
        set['project:' + p] = true;
      });
    }
    return Object.keys(set);
  }

  async function runAction(fn, prefix) {
    try {
      await fn();
    } catch (err) {
      setFeedback('error', (prefix ? prefix + '：' : '') + ui.formatError(err));
      render();
    }
  }

  async function loadAllInitial() {
    state.loading = true;
    setFeedback(null, null);
    render();
    try {
      var cfg = await astrcode.config.get();
      state.config = cfg;
      state.form = formFromConfig(cfg);
      if (cfg && cfg.enabled) {
        await refreshRuntimeData();
      }
    } catch (err) {
      setFeedback('error', '加载记忆控制台失败：' + ui.formatError(err));
    } finally {
      state.loading = false;
      render();
    }
  }

  async function refreshRuntimeData() {
    try {
      var res = await Promise.all([
        astrcode.api('GET', '/overview'),
        astrcode.api('GET', '/models'),
      ]);
      state.overview = res[0];
      if (state.overview && state.overview.embedding) {
        syncEmbeddingStatus(state.overview.embedding);
      }
      state.models = (res[1] && res[1].models) || [];
      await loadTabData(state.tab);
    } catch (_err) {
      state.overview = null;
      state.embeddingStatus = null;
      stopDownloadPolling();
    }
  }

  async function loadTabData(tab, reqSeq) {
    if (!state.config || !state.config.enabled) return;
    try {
      if (tab === 'overview') {
        var ov = await astrcode.api('GET', '/overview');
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.overview = ov;
        if (ov && ov.embedding) syncEmbeddingStatus(ov.embedding);
      } else if (tab === 'records') {
        var qs =
          '/records?scope=' +
          encodeURIComponent(state.recordFilterScope) +
          '&status=' +
          encodeURIComponent(state.recordFilterStatus) +
          '&limit=200';
        var pair = await Promise.all([
          astrcode.api('GET', qs),
          astrcode.api('GET', '/promotions'),
        ]);
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.records = (pair[0] && pair[0].records) || [];
        state.promotions = (pair[1] && pair[1].promotions) || [];
      } else if (tab === 'timeline') {
        var tqs =
          '/timeline?scope=' +
          encodeURIComponent(state.timelineScope) +
          '&includeHistory=' +
          (state.timelineIncludeHistory ? 'true' : 'false') +
          '&limit=150';
        if (state.timelineFrom.trim()) {
          tqs += '&from=' + encodeURIComponent(state.timelineFrom.trim());
        }
        if (state.timelineTo.trim()) {
          tqs += '&to=' + encodeURIComponent(state.timelineTo.trim());
        }
        var tl = await astrcode.api('GET', tqs);
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.timelineData = tl;
      } else if (tab === 'profiles') {
        var prof = await astrcode.api(
          'GET',
          '/profiles?scope=' + encodeURIComponent(state.activeScope)
        );
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.profileData = prof;
        state.manualDraft = (prof && prof.manual) || '';
      } else if (tab === 'settings') {
        var emb = await astrcode.api('GET', '/embedding/status');
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        syncEmbeddingStatus(emb);
      } else if (tab === 'audit') {
        var aqs = '/audit?limit=100';
        if (state.auditScopeFilter && state.auditScopeFilter !== 'all') {
          aqs += '&scope=' + encodeURIComponent(state.auditScopeFilter);
        }
        if (state.auditRecordIdFilter && state.auditRecordIdFilter.trim()) {
          aqs += '&recordId=' + encodeURIComponent(state.auditRecordIdFilter.trim());
        }
        var au = await astrcode.api('GET', aqs);
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.auditEntries = (au && au.entries) || [];
      }
    } catch (err) {
      if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
      setFeedback('error', '读取数据失败：' + ui.formatError(err));
    }
  }

  async function switchTab(tabId) {
    var seq = ++state.tabRequestSeq;
    state.tab = tabId;
    setFeedback(null, null);
    render();
    await loadTabData(tabId, seq);
    if (state.tabRequestSeq === seq && state.tab === tabId) render();
  }

  function parseIntMin(val, label, min) {
    var n = Number(String(val || '').trim());
    if (!Number.isInteger(n) || n < min) {
      throw new Error(label + ' 必须是不少于 ' + min + ' 的整数');
    }
    return n;
  }

  function parseIntRange(val, label, min, max) {
    var n = Number(String(val || '').trim());
    if (!Number.isInteger(n) || n < min || n > max) {
      throw new Error(label + ' 必须是 ' + min + ' 到 ' + max + ' 之间的整数');
    }
    return n;
  }

  function parseFloatRange(val, label, min, max) {
    var n = Number(String(val || '').trim());
    if (!Number.isFinite(n) || n < min || n > max) {
      throw new Error(label + ' 必须在 ' + min + ' 到 ' + max + ' 之间');
    }
    return n;
  }

  async function handleSaveConfig() {
    if (state.busy) return;
    var f = state.form;
    var patch;
    try {
      patch = {
        enabled: Boolean(f.enabled),
        extractionModel: (f.extractionModel || 'session').trim() || 'session',
        extractionGuidance:
          String(f.extractionGuidance || '').trim() === ''
            ? null
            : String(f.extractionGuidance).trim(),
        autoExtract: Boolean(f.autoExtract),
        extractMode: f.extractMode || 'daily',
        extractIntervalHours: parseIntMin(f.extractIntervalHours, '每日整理间隔（小时）', 1),
        extractPreferredHourLocal:
          String(f.extractPreferredHourLocal || '').trim() === ''
            ? null
            : parseIntRange(f.extractPreferredHourLocal, '每日整理优先本地整点', 0, 23),
        idleExtractSecs: parseIntMin(f.idleExtractSecs, '空闲抽取秒数', 5),
        prefixCacheTtlSecs: parseIntMin(f.prefixCacheTtlSecs, '前缀缓存有效期', 0),
        l2AutoRecall: Boolean(f.l2AutoRecall),
        l2TokenBudget: parseIntMin(f.l2TokenBudget, 'L2 Token 预算', 64),
        l1OwnerTokenBudget: parseIntMin(f.l1OwnerTokenBudget, 'L1 Owner 预算', 100),
        l1ProjectTokenBudget: parseIntMin(f.l1ProjectTokenBudget, 'L1 Project 预算', 100),
        l1EntityTokenBudget: parseIntMin(f.l1EntityTokenBudget, 'L1 Person/Group 预算', 64),
        l15ProjectTokenBudget: parseIntMin(f.l15ProjectTokenBudget, 'L1.5 Project 预算', 0),
        l15EntityTokenBudget: parseIntMin(f.l15EntityTokenBudget, 'L1.5 Entity 预算', 0),
        dreamIdleSecs: parseIntMin(f.dreamIdleSecs, 'Dream 空闲秒数', 30),
        dreamMinWrites: parseIntMin(f.dreamMinWrites, 'Dream 触发写入次数', 1),
        projectStaleDays: parseIntMin(f.projectStaleDays, '项目记忆未使用过期天数', 0),
        ephemeralStaleDays: parseIntMin(f.ephemeralStaleDays, '事件/群聊推断过期天数', 0),
        vecThresholdOverride:
          String(f.vecThresholdOverride || '').trim() === ''
            ? null
            : parseFloatRange(f.vecThresholdOverride, '向量余弦阈值覆写', 0, 1),
        covThreshold: parseFloatRange(f.covThreshold, 'IDF 覆盖率阈值', 0, 1),
        idfFloor: parseFloatRange(f.idfFloor, 'IDF 下限', 0, 20),
        enableTimelineOrdering: Boolean(f.enableTimelineOrdering),
        enableEpisodes: Boolean(f.enableEpisodes),
        embedding: {
          mode: f.embeddingMode,
          apiBaseUrl: f.embeddingApiBaseUrl,
          apiKeyEnv: f.embeddingApiKeyEnv,
          apiModel: f.embeddingApiModel,
          apiChunkChars: parseIntMin(f.embeddingApiChunkChars, 'API 分块长度', 64),
          localModelDir: f.embeddingLocalModelDir,
          localDownloadBaseUrl: f.embeddingLocalDownloadBaseUrl,
        },
      };
      if (f.clearEmbeddingApiKey) {
        patch.embedding.clearApiKey = true;
      } else if (f.embeddingApiKey && f.embeddingApiKey.trim()) {
        patch.embedding.apiKey = f.embeddingApiKey.trim();
      }
    } catch (err) {
      setFeedback('error', ui.formatError(err));
      render();
      return;
    }

    state.busy = true;
    render();
    try {
      var res = await astrcode.config.update(patch);
      var next = (res && res.config) || (await astrcode.config.get());
      state.config = next;
      state.form = formFromConfig(next);
      setFeedback(
        res && res.warning ? 'warning' : 'success',
        res && res.warning ? '配置已保存；' + res.warning : '记忆 v2 配置已保存'
      );
      if (next && next.enabled) await refreshRuntimeData();
    } catch (err) {
      setFeedback('error', '保存配置失败：' + ui.formatError(err));
    } finally {
      state.busy = false;
      render();
    }
  }

  function makeSelect(options, value, onChange) {
    var node = el(
      'select',
      { className: 'astr-select', onChange: onChange },
      options.map(function (o) {
        return el('option', { value: o.value, text: o.label });
      })
    );
    node.value = value != null ? String(value) : '';
    return node;
  }

  function renderHeader() {
    var enabled = Boolean(state.config && state.config.enabled);
    var emb = state.embeddingStatus || (state.overview && state.overview.embedding);
    return el(
      'div',
      { className: 'astr-page-header' },
      el(
        'div',
        null,
        el('h1', { className: 'astr-page-title', text: '持久化记忆 v2' }),
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px', marginTop: '6px' } },
          ui.badge(enabled ? '已启用' : '未启用', enabled ? 'success' : 'neutral', true),
          emb
            ? ui.badge(
                'Embedding: ' + emb.activeKind + (emb.dims ? ' (' + emb.dims + 'd)' : ''),
                emb.activeKind === 'none' ? 'neutral' : 'success'
              )
            : null,
          state.overview && state.overview.ftsRebuilding
            ? ui.badge('FTS5 重建中（检索暂走向量）', 'warning', true)
            : null
        )
      ),
      el(
        'div',
        { className: 'astr-row', style: { gap: '8px' } },
        el('button', {
          className: 'astr-btn astr-btn-secondary',
          text: '刷新',
          onClick: function () {
            runAction(async function () {
              await refreshRuntimeData();
              render();
            });
          },
        })
      )
    );
  }

  function renderTabs() {
    return el(
      'div',
      { className: 'astr-tabs' },
      TABS.map(function (t) {
        return el('button', {
          className: 'astr-tab' + (state.tab === t.id ? ' is-active' : ''),
          text: t.label,
          onClick: function () {
            switchTab(t.id);
          },
        });
      })
    );
  }

  function renderOverview() {
    var ov = state.overview;
    if (!ov) {
      return el(
        'div',
        { className: 'astr-card' },
        el('p', {
          className: 'astr-muted',
          text: '记忆扩展未启用。请切换到「配置与 Embedding」开启扩展。',
        })
      );
    }
    var ex = ov.extraction7d || {};
    var hitPct = ((Number(ex.cacheHitRate || 0) * 100).toFixed(1)) + '%';

    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-grid astr-grid-4', style: { gap: '10px' } },
        statCard('生效记录 (Active)', String(ov.activeTotal || 0)),
        statCard('待确认 (Pending)', String(ov.pendingTotal || 0)),
        statCard('代码引用失效 (Stale)', String(ov.staleTotal || 0)),
        statCard('升级建议 (Promotions)', String(ov.pendingPromotions || 0))
      ),
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '近 7 天抽取与缓存统计' }),
        el(
          'div',
          { className: 'astr-kv-list' },
          kvRow('抽取模式', String(ov.extractMode || 'daily')),
          kvRow('上次每日整理', ov.lastDailyExtractAt || '尚未执行'),
          kvRow('待整理会话数', String(ov.pendingDailySessions || 0)),
          kvRow('抽取次数', String(ex.runCount || 0)),
          kvRow('输入 Token', String(ex.inputTokens || 0)),
          kvRow('缓存命中 Token', String(ex.cachedTokens || 0) + ' (' + hitPct + ')'),
          kvRow('输出 Token', String(ex.outputTokens || 0))
        ),
        el(
          'div',
          { className: 'astr-row', style: { gap: '8px', marginTop: '12px' } },
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '立即执行今日整理（批抽 + Dream）',
            onClick: function () {
              runAction(async function () {
                var r = await astrcode.api('POST', '/extract/run', { runDream: true });
                setFeedback(
                  'success',
                  '今日整理完成：扫描 ' +
                    (r.sessionsScanned || 0) +
                    ' 个会话，抽取 ' +
                    (r.sessionsExtracted || 0) +
                    ' 个，写入 ' +
                    (r.opsApplied || 0) +
                    ' 条，Dream 作用域 ' +
                    (r.dreamScopesRun || 0) +
                    ' 个'
                );
                await refreshRuntimeData();
                render();
              }, '今日整理失败');
            },
          }),
          el('button', {
            className: 'astr-btn astr-btn-secondary',
            text: '仅运行 Dream 整理',
            onClick: function () {
              runAction(async function () {
                var r = await astrcode.api('POST', '/dream/run', {});
                setFeedback(
                  'success',
                  'Dream 完成：处理 ' +
                    r.scopesProcessed +
                    ' 个作用域，重建画像 ' +
                    r.profilesRebuilt +
                    ' 份，归档过期/闲置 ' +
                    ((r.expiredArchived || 0) +
                      (r.unusedProjectArchived || 0) +
                      (r.ephemeralArchived || 0)) +
                    ' 条'
                );
                await refreshRuntimeData();
                render();
              }, 'Dream 失败');
            },
          })
        )
      ),
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '各作用域记录统计' }),
        ov.scopes && ov.scopes.length
          ? el(
              'table',
              { className: 'astr-table' },
              el(
                'thead',
                null,
                el(
                  'tr',
                  null,
                  ['作用域', 'Active', 'Pending', 'Stale', 'Superseded', 'Archived'].map(function (h) {
                    return el('th', { text: h });
                  })
                )
              ),
              el(
                'tbody',
                null,
                ov.scopes.map(function (s) {
                  return el(
                    'tr',
                    null,
                    el('td', { className: 'astr-mono', text: s.scope }),
                    el('td', { text: String(s.active) }),
                    el('td', { text: String(s.pending) }),
                    el('td', { text: String(s.stale) }),
                    el('td', { text: String(s.superseded) }),
                    el('td', { text: String(s.archived) })
                  );
                })
              )
            )
          : el('p', { className: 'astr-muted', text: '暂无记录' })
      ),
      ov.projects && ov.projects.length
        ? el(
            'div',
            { className: 'astr-card' },
            el('h3', { className: 'astr-card-title', text: '项目记忆库管理' }),
            el(
              'div',
              { className: 'astr-stack', style: { gap: '6px' } },
              ov.projects.map(function (pk) {
                return el(
                  'div',
                  { className: 'astr-row astr-between' },
                  el('span', { className: 'astr-mono', text: 'project:' + pk }),
                  el('button', {
                    className: 'astr-btn astr-btn-danger astr-btn-sm',
                    text: '删除该项目记忆',
                    onClick: function () {
                      if (!window.confirm('确定彻底删除项目 ' + pk + ' 的记忆库？此操作不可恢复。')) {
                        return;
                      }
                      runAction(async function () {
                        await astrcode.api('DELETE', '/projects/' + encodeURIComponent(pk));
                        setFeedback('success', '已删除项目记忆库：' + pk);
                        await refreshRuntimeData();
                        render();
                      }, '删除项目记忆失败');
                    },
                  })
                );
              })
            )
          )
        : null
    );
  }

  function renderRecords() {
    var scopeOpts = [{ value: 'all', label: '全部作用域' }].concat(
      knownScopes().map(function (s) {
        return { value: s, label: s };
      })
    );
    var statusOpts = [
      { value: 'active', label: 'Active（生效）' },
      { value: 'pending', label: 'Pending（待确认）' },
      { value: 'stale', label: 'Stale（引用失效）' },
      { value: 'superseded', label: 'Superseded（已替换）' },
      { value: 'archived', label: 'Archived（已归档）' },
      { value: 'all', label: '全部状态' },
    ];

    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '手动新增记忆' }),
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px', marginBottom: '8px' } },
          makeSelect(
            knownScopes().map(function (s) {
              return { value: s, label: s };
            }),
            state.newScope,
            function (e) {
              state.newScope = e.target.value;
            }
          ),
          makeSelect(
            ['fact', 'preference', 'feedback', 'decision', 'reference', 'event'].map(function (k) {
              return { value: k, label: k };
            }),
            state.newKind,
            function (e) {
              state.newKind = e.target.value;
              render();
            }
          ),
          el('input', {
            className: 'astr-input',
            placeholder: 'topic（可选）',
            value: state.newTopic,
            onInput: function (e) {
              state.newTopic = e.target.value;
            },
          }),
          state.newKind === 'event'
            ? el('input', {
                className: 'astr-input',
                placeholder: 'occurredAt (RFC3339 UTC，必填)',
                value: state.newOccurredAt,
                onInput: function (e) {
                  state.newOccurredAt = e.target.value;
                },
              })
            : null
        ),
        el('textarea', {
          className: 'astr-textarea',
          rows: 2,
          placeholder: '输入记忆内容...',
          value: state.newContent,
          onInput: function (e) {
            state.newContent = e.target.value;
          },
        }),
        el(
          'div',
          { className: 'astr-row astr-between', style: { marginTop: '8px' } },
          el(
            'label',
            { className: 'astr-row', style: { gap: '6px' } },
            el('input', {
              type: 'checkbox',
              checked: state.newSensitive,
              onChange: function (e) {
                state.newSensitive = e.target.checked;
              },
            }),
            el('span', { text: '标记为敏感/硬约束' })
          ),
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '保存记忆',
            onClick: function () {
              runAction(async function () {
                await astrcode.api('POST', '/records', {
                  scope: state.newScope,
                  kind: state.newKind,
                  topic: state.newTopic.trim() || null,
                  content: state.newContent,
                  sensitive: state.newSensitive,
                  occurredAt: state.newKind === 'event' ? state.newOccurredAt.trim() : null,
                });
                state.newContent = '';
                state.newTopic = '';
                setFeedback('success', '已写入新记忆');
                await loadTabData('records');
                render();
              }, '保存失败');
            },
          })
        )
      ),
      state.promotions.length > 0
        ? el(
            'div',
            { className: 'astr-card' },
            el('h3', { className: 'astr-card-title', text: '待确认升级建议（跨项目 / AGENTS.md）' }),
            el(
              'div',
              { className: 'astr-stack', style: { gap: '8px' } },
              state.promotions.map(function (p) {
                return el(
                  'div',
                  { className: 'astr-row astr-between', style: { gap: '8px' } },
                  el(
                    'div',
                    null,
                    ui.badge(p.target, 'accent'),
                    ' ',
                    el('span', { text: p.suggestedText })
                  ),
                  el(
                    'div',
                    { className: 'astr-row', style: { gap: '6px' } },
                    el('button', {
                      className: 'astr-btn astr-btn-primary astr-btn-sm',
                      text: '采纳',
                      onClick: function () {
                        runAction(async function () {
                          await astrcode.api(
                            'POST',
                            '/promotions/' + encodeURIComponent(p.id) + '/resolve',
                            { action: 'accept' }
                          );
                          setFeedback('success', '已采纳建议');
                          await loadTabData('records');
                          render();
                        });
                      },
                    }),
                    el('button', {
                      className: 'astr-btn astr-btn-secondary astr-btn-sm',
                      text: '忽略',
                      onClick: function () {
                        runAction(async function () {
                          await astrcode.api(
                            'POST',
                            '/promotions/' + encodeURIComponent(p.id) + '/resolve',
                            { action: 'dismiss' }
                          );
                          await loadTabData('records');
                          render();
                        });
                      },
                    })
                  )
                );
              })
            )
          )
        : null,
      el(
        'div',
        { className: 'astr-card' },
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px', marginBottom: '10px' } },
          makeSelect(scopeOpts, state.recordFilterScope, function (e) {
            state.recordFilterScope = e.target.value;
            runAction(async function () {
              await loadTabData('records');
              render();
            });
          }),
          makeSelect(statusOpts, state.recordFilterStatus, function (e) {
            state.recordFilterStatus = e.target.value;
            runAction(async function () {
              await loadTabData('records');
              render();
            });
          })
        ),
        state.records.length
          ? el(
              'div',
              { className: 'astr-stack', style: { gap: '8px' } },
              state.records.map(renderRecordRow)
            )
          : el('p', { className: 'astr-muted', text: '当前筛选条件下无记录' })
      )
    );
  }

  function renderRecordRow(r) {
    var actions = [];
    if (r.status === 'pending') {
      actions.push(
        el('button', {
          className: 'astr-btn astr-btn-primary astr-btn-sm',
          text: '确认生效',
          onClick: function () {
            recordPostAction(r.id, 'confirm', '已确认生效');
          },
        }),
        el('button', {
          className: 'astr-btn astr-btn-secondary astr-btn-sm',
          text: '拒绝',
          onClick: function () {
            recordPostAction(r.id, 'reject', '已拒绝并归档');
          },
        })
      );
    } else if (r.status === 'active') {
      actions.push(
        el('button', {
          className: 'astr-btn astr-btn-secondary astr-btn-sm',
          text: '归档',
          onClick: function () {
            recordPostAction(r.id, 'archive', '已归档（可撤销）');
          },
        })
      );
    } else {
      actions.push(
        el('button', {
          className: 'astr-btn astr-btn-secondary astr-btn-sm',
          text: '恢复',
          onClick: function () {
            recordPostAction(r.id, 'restore', '已恢复为生效');
          },
        })
      );
    }
    actions.push(
      el('button', {
        className: 'astr-btn astr-btn-danger astr-btn-sm',
        text: '彻底遗忘',
        onClick: function () {
          if (!window.confirm('彻底遗忘将物理删除该记录、抹除审计日志原文并重建画像，不可撤销。确认继续？')) {
            return;
          }
          runAction(async function () {
            await astrcode.api('DELETE', '/records/' + encodeURIComponent(r.id) + '/forget');
            setFeedback('success', '已彻底遗忘并同步重建画像');
            await loadTabData('records');
            render();
          }, '彻底遗忘失败');
        },
      })
    );

    return el(
      'div',
      {
        className: 'astr-card',
        style: { padding: '10px', border: '1px solid var(--astr-border)' },
      },
      el(
        'div',
        { className: 'astr-row astr-between astr-wrap', style: { gap: '6px' } },
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '6px' } },
          ui.badge(r.scope, 'neutral'),
          ui.badge(r.kind, 'accent'),
          ui.badge(r.status, r.status === 'active' ? 'success' : 'warning'),
          r.sensitive ? ui.badge('sensitive', 'danger') : null,
          r.topic ? ui.badge('#' + r.topic, 'neutral') : null
        ),
        el('div', { className: 'astr-row', style: { gap: '6px' } }, actions)
      ),
      el('p', { style: { margin: '8px 0 4px 0' }, text: r.content }),
      el('div', {
        className: 'astr-muted astr-mono',
        style: { fontSize: '12px' },
        text: 'id=' + r.id + ' · origin=' + r.origin + ' · rev=' + r.revision + ' · validFrom=' + r.validFrom,
      })
    );
  }

  function recordPostAction(id, action, msg) {
    runAction(async function () {
      await astrcode.api('POST', '/records/' + encodeURIComponent(id) + '/' + action, {});
      setFeedback('success', msg);
      await loadTabData('records');
      render();
    }, '操作失败');
  }

  function renderProfiles() {
    var p = state.profileData;
    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el(
          'div',
          { className: 'astr-row astr-between', style: { marginBottom: '10px' } },
          makeSelect(
            knownScopes().map(function (s) {
              return { value: s, label: s };
            }),
            state.activeScope,
            function (e) {
              state.activeScope = e.target.value;
              runAction(async function () {
                await loadTabData('profiles');
                render();
              });
            }
          ),
          p
            ? ui.badge(
                'rev ' + (p.revision || 0) + ' · ' + (p.renderer || 'none'),
                'neutral'
              )
            : null
        ),
        el('h3', { className: 'astr-card-title', text: '用户手写区（对模型只读，永不被覆盖）' }),
        el('textarea', {
          className: 'astr-textarea',
          rows: 5,
          placeholder: '在这里填写硬约束或背景信息，抽取与 Dream 都不会修改此区域...',
          value: state.manualDraft,
          onInput: function (e) {
            state.manualDraft = e.target.value;
          },
        }),
        el(
          'div',
          { style: { marginTop: '8px' } },
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '保存手写区',
            onClick: function () {
              runAction(async function () {
                await astrcode.api('PUT', '/profiles/manual', {
                  scope: state.activeScope,
                  manual: state.manualDraft,
                });
                setFeedback('success', '手写区已保存');
                await loadTabData('profiles');
                render();
              }, '保存手写区失败');
            },
          })
        )
      ),
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '系统生成画像（Generated）' }),
        el('pre', {
          className: 'astr-pre',
          text: (p && p.generated) || '（尚未生成画像）',
        })
      ),
      p && p.digests && p.digests.length
        ? el(
            'div',
            { className: 'astr-card' },
            el('h3', { className: 'astr-card-title', text: 'L1.5 最近会话摘要' }),
            el(
              'ul',
              null,
              p.digests.map(function (d) {
                return el('li', { text: '[' + d.endedAt.slice(0, 10) + '] ' + d.title + '：' + d.summary });
              })
            )
          )
        : null
    );
  }

  function jumpToAudit(recordId, scope) {
    state.auditRecordIdFilter = recordId || '';
    state.auditScopeFilter = scope || 'all';
    switchTab('audit');
  }

  function renderTimeline() {
    var tl = state.timelineData;
    var items = (tl && tl.items) || [];
    var groups = [];
    var groupIndex = {};
    items.forEach(function (item) {
      var d = item.date || 'unknown';
      if (groupIndex[d] == null) {
        groupIndex[d] = groups.length;
        groups.push({ date: d, entries: [] });
      }
      groups[groupIndex[d]].entries.push(item);
    });

    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '时间线浏览（Episodes + 原子记忆 + 演进链路）' }),
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px' } },
          makeSelect(
            knownScopes().map(function (s) {
              return { value: s, label: s };
            }),
            state.timelineScope,
            function (e) {
              state.timelineScope = e.target.value;
              runAction(async function () {
                await loadTabData('timeline');
                render();
              });
            }
          ),
          el('input', {
            className: 'astr-input',
            placeholder: 'from (YYYY-MM-DD / RFC3339)',
            value: state.timelineFrom,
            onInput: function (e) {
              state.timelineFrom = e.target.value;
            },
          }),
          el('input', {
            className: 'astr-input',
            placeholder: 'to (YYYY-MM-DD / RFC3339)',
            value: state.timelineTo,
            onInput: function (e) {
              state.timelineTo = e.target.value;
            },
          }),
          checkboxRow('包含历史/归档/已替换', state.timelineIncludeHistory, function (v) {
            state.timelineIncludeHistory = v;
            runAction(async function () {
              await loadTabData('timeline');
              render();
            });
          }),
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '查询时间线',
            onClick: function () {
              runAction(async function () {
                await loadTabData('timeline');
                render();
              });
            },
          })
        )
      ),
      groups.length
        ? el(
            'div',
            { className: 'astr-stack', style: { gap: '12px' } },
            groups.map(function (g) {
              return el(
                'div',
                { className: 'astr-card' },
                el('h3', { className: 'astr-card-title astr-mono', text: g.date }),
                el(
                  'div',
                  { className: 'astr-stack', style: { gap: '8px' } },
                  g.entries.map(function (item) {
                    if (item.itemType === 'episode' && item.episode) {
                      var ep = item.episode;
                      return el(
                        'div',
                        {
                          className: 'astr-card',
                          style: { padding: '10px', border: '1px solid var(--astr-border)' },
                        },
                        el(
                          'div',
                          { className: 'astr-row astr-wrap', style: { gap: '6px' } },
                          ui.badge('episode', 'accent'),
                          ui.badge(ep.trigger, 'neutral'),
                          el('strong', { text: ep.title || '阶段叙事' }),
                          el('span', {
                            className: 'astr-muted astr-mono',
                            style: { fontSize: '12px' },
                            text: 'session=' + ep.sessionId + ' · seq ' + ep.seqFrom + '..' + ep.seqTo,
                          })
                        ),
                        el('p', { style: { margin: '6px 0 0 0' }, text: ep.summary })
                      );
                    }
                    var r = item.record;
                    if (!r) return null;
                    var hist = item.supersededHistory || [];
                    return el(
                      'div',
                      {
                        className: 'astr-card',
                        style: { padding: '10px', border: '1px solid var(--astr-border)' },
                      },
                      el(
                        'div',
                        { className: 'astr-row astr-between astr-wrap', style: { gap: '6px' } },
                        el(
                          'div',
                          { className: 'astr-row astr-wrap', style: { gap: '6px' } },
                          ui.badge(r.kind, 'accent'),
                          ui.badge(r.status, r.status === 'active' ? 'success' : 'warning'),
                          r.topic ? ui.badge('#' + r.topic, 'neutral') : null,
                          el('span', {
                            className: 'astr-muted astr-mono',
                            style: { fontSize: '12px' },
                            text: item.timestamp,
                          })
                        ),
                        el('button', {
                          className: 'astr-btn astr-btn-secondary astr-btn-sm',
                          text: '查看审计',
                          onClick: function () {
                            jumpToAudit(r.id, r.scope);
                          },
                        })
                      ),
                      el('p', { style: { margin: '6px 0 4px 0' }, text: r.content }),
                      hist.length
                        ? el(
                            'details',
                            { style: { marginTop: '6px' } },
                            el('summary', {
                              className: 'astr-muted',
                              style: { cursor: 'pointer', fontSize: '12px' },
                              text: '查看已替换的 ' + hist.length + ' 条旧版本演进',
                            }),
                            el(
                              'div',
                              { className: 'astr-stack', style: { gap: '4px', marginTop: '6px' } },
                              hist.map(function (old) {
                                return el(
                                  'div',
                                  {
                                    className: 'astr-muted',
                                    style: { fontSize: '12px', paddingLeft: '10px' },
                                  },
                                  el('span', {
                                    className: 'astr-mono',
                                    text:
                                      '[' +
                                      (old.validFrom || '').slice(0, 10) +
                                      ' → ' +
                                      (old.validUntil ? old.validUntil.slice(0, 10) : '?') +
                                      '] ',
                                  }),
                                  el('span', { text: old.content })
                                );
                              })
                            )
                          )
                        : null
                    );
                  })
                )
              );
            })
          )
        : el(
            'div',
            { className: 'astr-card' },
            el('p', { className: 'astr-muted', text: '当前作用域与时间范围内暂无时间线条目' })
          )
    );
  }

  function renderDebug() {
    var res = state.debugResult;
    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '混合检索与把关调试（BM25 + IDF 覆盖 + 向量 + RRF）' }),
        el(
          'div',
          { className: 'astr-stack', style: { gap: '8px' } },
          el('input', {
            className: 'astr-input',
            placeholder: '作用域列表（逗号分隔，如 owner,project:xxx）',
            value: state.debugScopes,
            onInput: function (e) {
              state.debugScopes = e.target.value;
            },
          }),
          el('input', {
            className: 'astr-input',
            placeholder: '输入检索查询...',
            value: state.debugQuery,
            onInput: function (e) {
              state.debugQuery = e.target.value;
            },
          }),
          el(
            'div',
            { className: 'astr-row astr-wrap', style: { gap: '8px' } },
            el('input', {
              className: 'astr-input',
              placeholder: 'timeFrom (RFC3339 可选)',
              value: state.debugTimeFrom,
              onInput: function (e) {
                state.debugTimeFrom = e.target.value;
              },
            }),
            el('input', {
              className: 'astr-input',
              placeholder: 'timeTo (RFC3339 可选)',
              value: state.debugTimeTo,
              onInput: function (e) {
                state.debugTimeTo = e.target.value;
              },
            }),
            el(
              'label',
              { className: 'astr-row', style: { gap: '6px' } },
              el('input', {
                type: 'checkbox',
                checked: state.debugIncludeHistory,
                onChange: function (e) {
                  state.debugIncludeHistory = e.target.checked;
                },
              }),
              el('span', { text: '包含已替换历史版本 (includeHistory)' })
            )
          ),
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '运行召回调试',
            onClick: function () {
              runAction(async function () {
                var scopes = state.debugScopes
                  .split(',')
                  .map(function (s) {
                    return s.trim();
                  })
                  .filter(Boolean);
                state.debugResult = await astrcode.api('POST', '/recall/debug', {
                  scopes: scopes.length ? scopes : ['owner'],
                  query: state.debugQuery,
                  timeFrom: state.debugTimeFrom.trim() || null,
                  timeTo: state.debugTimeTo.trim() || null,
                  includeHistory: state.debugIncludeHistory,
                  limit: 10,
                });
                render();
              }, '调试失败');
            },
          })
        )
      ),
      res
        ? el(
            'div',
            { className: 'astr-card' },
            el('h3', {
              className: 'astr-card-title',
              text: '候选把关明细（命中 ' + (res.hits ? res.hits.length : 0) + ' 条）',
            }),
            res.candidates && res.candidates.length
              ? el(
                  'table',
                  { className: 'astr-table' },
                  el(
                    'thead',
                    null,
                    el(
                      'tr',
                      null,
                      [
                        '状态',
                        '作用域',
                        '内容预览',
                        'BM25#',
                        'Cosine',
                        'IDF Cov',
                        'Max IDF',
                        'RRF',
                        '原因',
                      ].map(
                        function (h) {
                          return el('th', { text: h });
                        }
                      )
                    )
                  ),
                  el(
                    'tbody',
                    null,
                    res.candidates.map(function (c) {
                      return el(
                        'tr',
                        null,
                        el('td', null, ui.badge(c.selected ? '入选' : '拦截', c.selected ? 'success' : 'neutral')),
                        el('td', { className: 'astr-mono', text: c.scope }),
                        el('td', { text: c.contentPreview }),
                        el('td', { text: c.bm25Rank != null ? String(c.bm25Rank) : '-' }),
                        el('td', { text: c.vecCosine != null ? c.vecCosine.toFixed(3) : '-' }),
                        el('td', { text: Number(c.lexicalCoverage || 0).toFixed(2) }),
                        el('td', { text: Number(c.maxMatchedIdf || 0).toFixed(2) }),
                        el('td', { text: Number(c.rrfScore || 0).toFixed(4) }),
                        el('td', { className: 'astr-muted', text: c.dropReason || '-' })
                      );
                    })
                  )
                )
              : el('p', { className: 'astr-muted', text: '无候选记录' })
          )
        : null,
      res && res.expandedEpisodes && res.expandedEpisodes.length
        ? el(
            'div',
            { className: 'astr-card' },
            el('h3', {
              className: 'astr-card-title',
              text: '±1 时间邻域扩展 Episodes（' + res.expandedEpisodes.length + ' 段）',
            }),
            el(
              'ul',
              null,
              res.expandedEpisodes.map(function (ep) {
                return el('li', {
                  text:
                    '[' +
                    (ep.endedAt || '').slice(0, 10) +
                    ' · ' +
                    ep.scope +
                    '] ' +
                    (ep.title || '阶段叙事') +
                    '：' +
                    ep.summary,
                });
              })
            )
          )
        : null
    );
  }

  function renderSettings() {
    var f = state.form;
    var emb = state.embeddingStatus;
    var modelOptions = [{ value: 'session', label: 'session（默认，复用会话模型与前缀缓存）' }].concat(
      (state.models || []).map(function (m) {
        var val = m.profile_name + '/' + m.model_id;
        return { value: val, label: val };
      })
    );
    if (
      f.extractionModel &&
      !modelOptions.some(function (o) {
        return o.value === f.extractionModel;
      })
    ) {
      modelOptions.push({ value: f.extractionModel, label: f.extractionModel });
    }

    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: '核心运行配置' }),
        el(
          'div',
          { className: 'astr-stack', style: { gap: '10px' } },
          checkboxRow('启用持久化记忆 v2', f.enabled, function (v) {
            f.enabled = v;
          }),
          checkboxRow('启用后台自动抽取与 Dream 整理', f.autoExtract, function (v) {
            f.autoExtract = v;
          }),
          fieldRow(
            '抽取节律模式 (extractMode)',
            makeSelect(
              [
                { value: 'daily', label: 'daily（推荐：每日空闲批量整理 + Dream，保护主对话缓存）' },
                { value: 'idle', label: 'idle（旧模式：会话空闲/压缩/结束立即后台抽取）' },
                { value: 'manual', label: 'manual（仅显式 memory_save 或手动触发整理）' },
              ],
              f.extractMode,
              function (e) {
                f.extractMode = e.target.value;
              }
            )
          ),
          textInputRow('每日整理间隔（小时，1–168）', f.extractIntervalHours, function (v) {
            f.extractIntervalHours = v;
          }),
          textInputRow('优先触发本地整点（0–23，留空为满间隔空闲即触发）', f.extractPreferredHourLocal, function (v) {
            f.extractPreferredHourLocal = v;
          }),
          checkboxRow(
            '启用 L2 每轮自动临时召回（默认关闭，推荐依赖 L1 + Topic Index + 按需工具保护缓存）',
            f.l2AutoRecall,
            function (v) {
              f.l2AutoRecall = v;
            }
          ),
          fieldRow(
            '抽取模型 (extractionModel)',
            makeSelect(modelOptions, f.extractionModel, function (e) {
              f.extractionModel = e.target.value;
            })
          ),
          fieldRow(
            '自定义抽取指导 (extractionGuidance，可选)',
            el('textarea', {
              className: 'astr-textarea',
              rows: 3,
              placeholder: '可选：补充希望重点保留或忽略的记忆类型（放在动态输入区，不破坏静态前缀缓存）',
              value: f.extractionGuidance,
              onInput: function (e) {
                f.extractionGuidance = e.target.value;
              },
            })
          ),
          textInputRow('空闲抽取延迟（秒）', f.idleExtractSecs, function (v) {
            f.idleExtractSecs = v;
          }),
          textInputRow('H1 前缀缓存窗口（秒）', f.prefixCacheTtlSecs, function (v) {
            f.prefixCacheTtlSecs = v;
          }),
          textInputRow('L1 Owner / Project / Entity Token 预算', f.l1OwnerTokenBudget, function (v) {
            f.l1OwnerTokenBudget = v;
          }),
          textInputRow('L2 每轮召回 Token 预算', f.l2TokenBudget, function (v) {
            f.l2TokenBudget = v;
          }),
          textInputRow('IDF 覆盖阈值 (covThreshold)', f.covThreshold, function (v) {
            f.covThreshold = v;
          }),
          textInputRow('IDF 下限 (idfFloor)', f.idfFloor, function (v) {
            f.idfFloor = v;
          }),
          textInputRow('向量余弦阈值覆写（留空用模型默认）', f.vecThresholdOverride, function (v) {
            f.vecThresholdOverride = v;
          }),
          textInputRow('项目推断记忆未使用过期天数', f.projectStaleDays, function (v) {
            f.projectStaleDays = v;
          }),
          textInputRow('事件/群聊/他人推断记忆未使用软归档天数 (ephemeralStaleDays)', f.ephemeralStaleDays, function (v) {
            f.ephemeralStaleDays = v;
          })
        )
      ),
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: 'Memory v2.1 时间线与 Episodes 配置' }),
        el(
          'div',
          { className: 'astr-stack', style: { gap: '10px' } },
          checkboxRow('启用 L2 时间锚点与正序重排 (enableTimelineOrdering)', f.enableTimelineOrdering, function (v) {
            f.enableTimelineOrdering = v;
          }),
          checkboxRow('启用多段 Episodes 与 ±1 时间邻域扩展 (enableEpisodes)', f.enableEpisodes, function (v) {
            f.enableEpisodes = v;
          })
        )
      ),
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: 'Embedding 后端与本地 Potion 模型' }),
        el(
          'div',
          { className: 'astr-stack', style: { gap: '10px' } },
          fieldRow(
            '模式',
            makeSelect(
              [
                { value: 'auto', label: 'auto（优先 API，否则本地 potion）' },
                { value: 'local', label: 'local（离线 potion-multilingual-128M）' },
                { value: 'api', label: 'api（OpenAI 兼容 / Ollama）' },
                { value: 'none', label: 'none（仅 BM25 + IDF）' },
              ],
              f.embeddingMode,
              function (e) {
                f.embeddingMode = e.target.value;
              }
            )
          ),
          textInputRow('API Base URL', f.embeddingApiBaseUrl, function (v) {
            f.embeddingApiBaseUrl = v;
          }),
          textInputRow('API Model', f.embeddingApiModel, function (v) {
            f.embeddingApiModel = v;
          }),
          textInputRow('API Key 环境变量名', f.embeddingApiKeyEnv, function (v) {
            f.embeddingApiKeyEnv = v;
          }),
          fieldRow(
            '本地模型下载源',
            makeSelect(
              POTION_MIRRORS.map(function (m) {
                return { value: m.url, label: m.label };
              }),
              f.embeddingLocalDownloadBaseUrl,
              function (e) {
                f.embeddingLocalDownloadBaseUrl = e.target.value;
              }
            )
          ),
          emb
            ? el(
                'div',
                { className: 'astr-kv-list' },
                kvRow('本地目录', emb.localDir || '-'),
                kvRow(
                  '本地缓存状态',
                  emb.localWeightsReady && emb.localTokenizerReady
                    ? '已就绪 · ' + formatBytes(emb.localTotalBytes)
                    : '未就绪'
                ),
                kvRow(
                  '下载状态',
                  emb.download ? emb.download.status + ' ' + (emb.download.message || '') : 'idle'
                )
              )
            : null,
          el(
            'div',
            { className: 'astr-row astr-wrap', style: { gap: '8px' } },
            el('button', {
              className: 'astr-btn astr-btn-primary',
              text: state.busy ? '保存中...' : '保存配置',
              disabled: state.busy,
              onClick: handleSaveConfig,
            }),
            el('button', {
              className: 'astr-btn astr-btn-secondary',
              text: '下载本地 Potion',
              onClick: function () {
                runAction(async function () {
                  var r = await astrcode.api('POST', '/embedding/download', {});
                  if (r && r.status) syncEmbeddingStatus(r.status);
                  setFeedback('success', '已启动本地 potion-multilingual-128M 下载任务');
                  render();
                }, '启动下载失败');
              },
            }),
            el('button', {
              className: 'astr-btn astr-btn-secondary',
              text: '取消下载',
              onClick: function () {
                runAction(async function () {
                  await astrcode.api('POST', '/embedding/download/cancel', {});
                  setFeedback('warning', '已发送取消信号');
                  render();
                });
              },
            }),
            el('button', {
              className: 'astr-btn astr-btn-danger',
              text: '删除本地缓存',
              onClick: function () {
                runAction(async function () {
                  var r = await astrcode.api('DELETE', '/embedding/local');
                  if (r && r.status) syncEmbeddingStatus(r.status);
                  setFeedback('success', '已释放 ' + formatBytes(r.freedBytes));
                  render();
                }, '删除失败');
              },
            }),
            el('button', {
              className: 'astr-btn astr-btn-secondary',
              text: '触发向量回填',
              onClick: function () {
                runAction(async function () {
                  await astrcode.api('POST', '/embedding/reindex', {});
                  setFeedback('success', '已通知后台向量回填任务');
                  render();
                });
              },
            })
          )
        )
      )
    );
  }

  function renderAudit() {
    return el(
      'div',
      { className: 'astr-stack', style: { gap: '12px' } },
      el(
        'div',
        { className: 'astr-card' },
        el('h3', { className: 'astr-card-title', text: 'JSONL 导出与幂等导入' }),
        el(
          'div',
          { className: 'astr-row', style: { gap: '8px', marginBottom: '8px' } },
          makeSelect(
            knownScopes().map(function (s) {
              return { value: s, label: s };
            }),
            state.exportScope,
            function (e) {
              state.exportScope = e.target.value;
            }
          ),
          el('button', {
            className: 'astr-btn astr-btn-primary',
            text: '导出 JSONL',
            onClick: function () {
              runAction(async function () {
                var r = await astrcode.api(
                  'GET',
                  '/export?scope=' + encodeURIComponent(state.exportScope)
                );
                state.exportContent = (r && r.content) || '';
                render();
              }, '导出失败');
            },
          })
        ),
        state.exportContent
          ? el('textarea', {
              className: 'astr-textarea astr-mono',
              rows: 6,
              readOnly: true,
              value: state.exportContent,
            })
          : null,
        el('textarea', {
          className: 'astr-textarea astr-mono',
          style: { marginTop: '8px' },
          rows: 4,
          placeholder: '粘贴导出的 JSONL 内容以幂等导入...',
          value: state.importContent,
          onInput: function (e) {
            state.importContent = e.target.value;
          },
        }),
        el(
          'div',
          { style: { marginTop: '8px' } },
          el('button', {
            className: 'astr-btn astr-btn-secondary',
            text: '导入 JSONL',
            onClick: function () {
              runAction(async function () {
                var r = await astrcode.api('POST', '/import', { jsonl: state.importContent });
                setFeedback('success', '成功导入 ' + (r.recordsImported || 0) + ' 条新记录');
                await refreshRuntimeData();
                render();
              }, '导入失败');
            },
          })
        )
      ),
      el(
        'div',
        { className: 'astr-card' },
        el(
          'div',
          { className: 'astr-row astr-between astr-wrap', style: { gap: '8px', marginBottom: '8px' } },
          el('h3', { className: 'astr-card-title', text: '追加式审计日志（最近 100 条）' }),
          state.auditRecordIdFilter
            ? el(
                'div',
                { className: 'astr-row', style: { gap: '6px' } },
                ui.badge('recordId=' + state.auditRecordIdFilter, 'accent'),
                el('button', {
                  className: 'astr-btn astr-btn-secondary astr-btn-sm',
                  text: '清除筛选',
                  onClick: function () {
                    state.auditRecordIdFilter = '';
                    state.auditScopeFilter = 'all';
                    runAction(async function () {
                      await loadTabData('audit');
                      render();
                    });
                  },
                })
              )
            : null
        ),
        state.auditEntries.length
          ? el(
              'table',
              { className: 'astr-table' },
              el(
                'thead',
                null,
                el(
                  'tr',
                  null,
                  ['#', '时间', '操作方', '操作', '记录 ID', '原因'].map(function (h) {
                    return el('th', { text: h });
                  })
                )
              ),
              el(
                'tbody',
                null,
                state.auditEntries.map(function (a) {
                  return el(
                    'tr',
                    null,
                    el('td', { text: String(a.seq) }),
                    el('td', { className: 'astr-mono', text: a.at }),
                    el('td', { text: a.actor }),
                    el('td', null, ui.badge(a.op, a.op === 'forget' ? 'danger' : 'neutral')),
                    el('td', { className: 'astr-mono', text: a.recordId || '-' }),
                    el('td', { className: 'astr-muted', text: a.reason || '-' })
                  );
                })
              )
            )
          : el('p', { className: 'astr-muted', text: '暂无审计记录' })
      )
    );
  }

  function statCard(label, value) {
    return el(
      'div',
      { className: 'astr-card', style: { padding: '12px' } },
      el('div', { className: 'astr-muted', style: { fontSize: '12px' }, text: label }),
      el('div', { style: { fontSize: '22px', fontWeight: '600', marginTop: '4px' }, text: value })
    );
  }

  function kvRow(key, val) {
    return el(
      'div',
      { className: 'astr-kv-row' },
      el('span', { className: 'astr-kv-key', text: key }),
      el('span', { className: 'astr-kv-val astr-mono', text: val })
    );
  }

  function fieldRow(label, control) {
    return el(
      'div',
      { className: 'astr-field' },
      el('label', { className: 'astr-label', text: label }),
      control
    );
  }

  function textInputRow(label, value, onInput) {
    return fieldRow(
      label,
      el('input', {
        className: 'astr-input',
        value: value || '',
        onInput: function (e) {
          onInput(e.target.value);
        },
      })
    );
  }

  function checkboxRow(label, checked, onChange) {
    return el(
      'label',
      { className: 'astr-row', style: { gap: '8px' } },
      el('input', {
        type: 'checkbox',
        checked: Boolean(checked),
        onChange: function (e) {
          onChange(e.target.checked);
        },
      }),
      el('span', { text: label })
    );
  }

  function render() {
    var root = document.getElementById('app');
    if (!root) return;
    root.textContent = '';

    if (state.loading) {
      root.appendChild(
        el(
          'div',
          { className: 'astr-card astr-loading-card' },
          el('span', { className: 'astr-muted', text: '正在加载持久化记忆控制台...' })
        )
      );
      return;
    }

    root.appendChild(renderHeader());
    if (state.feedback) {
      root.appendChild(
        el(
          'div',
          {
            className: 'astr-alert astr-alert-' + state.feedback.kind,
            style: { marginBottom: '12px' },
            text: state.feedback.message,
          }
        )
      );
    }
    root.appendChild(renderTabs());

    var content;
    if (state.tab === 'overview') content = renderOverview();
    else if (state.tab === 'records') content = renderRecords();
    else if (state.tab === 'timeline') content = renderTimeline();
    else if (state.tab === 'profiles') content = renderProfiles();
    else if (state.tab === 'debug') content = renderDebug();
    else if (state.tab === 'settings') content = renderSettings();
    else content = renderAudit();

    root.appendChild(content);
  }

  loadAllInitial();
})();
