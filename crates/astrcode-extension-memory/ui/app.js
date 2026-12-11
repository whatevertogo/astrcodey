(function () {
  'use strict';

  var astrcode = window.astrcode;
  var ui = astrcode.ui;
  var el = ui.el;

  var TABS = [
    { id: 'overview', label: '概览' },
    { id: 'records', label: '记忆管理' },
    { id: 'persona', label: '画像 · Soul · Memo' },
    { id: 'debug', label: '召回调试台' },
    { id: 'settings', label: '模型 · Embedding · 配置' },
    { id: 'export', label: '治理与导出' },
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
    profileBudgetChars: 2000,
    autoRecallMaxItems: 3,
    autoRecallMaxChars: 500,
    consolidationTurnThreshold: 6,
    consolidationIdleSecs: 60,
    includeChannelSessions: true,
    exportMarkdownView: false,
    consolidationProfileName: '',
    consolidationModelId: '',
    consolidationFallback: true,
    profileProfileName: '',
    profileModelId: '',
    profileFallback: true,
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
    var cm = cfg.consolidationModel || {};
    var pm = cfg.profileModel || {};
    var em = cfg.embedding || {};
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
      profileBudgetChars: String(
        cfg.profileBudgetChars != null ? cfg.profileBudgetChars : DEFAULTS.profileBudgetChars
      ),
      autoRecallMaxItems: String(
        cfg.autoRecallMaxItems != null ? cfg.autoRecallMaxItems : DEFAULTS.autoRecallMaxItems
      ),
      autoRecallMaxChars: String(
        cfg.autoRecallMaxChars != null ? cfg.autoRecallMaxChars : DEFAULTS.autoRecallMaxChars
      ),
      consolidationTurnThreshold: String(
        cfg.consolidationTurnThreshold != null
          ? cfg.consolidationTurnThreshold
          : DEFAULTS.consolidationTurnThreshold
      ),
      consolidationIdleSecs: String(
        cfg.consolidationIdleSecs != null
          ? cfg.consolidationIdleSecs
          : DEFAULTS.consolidationIdleSecs
      ),
      includeChannelSessions:
        cfg.includeChannelSessions !== undefined
          ? Boolean(cfg.includeChannelSessions)
          : DEFAULTS.includeChannelSessions,
      exportMarkdownView:
        cfg.exportMarkdownView !== undefined
          ? Boolean(cfg.exportMarkdownView)
          : DEFAULTS.exportMarkdownView,
      consolidationProfileName: cm.profileName || '',
      consolidationModelId: cm.modelId || '',
      consolidationFallback:
        cm.fallbackToSessionModel !== undefined ? Boolean(cm.fallbackToSessionModel) : true,
      profileProfileName: pm.profileName || '',
      profileModelId: pm.modelId || '',
      profileFallback:
        pm.fallbackToSessionModel !== undefined ? Boolean(pm.fallbackToSessionModel) : true,
      embeddingMode: em.mode || DEFAULTS.embeddingMode,
      embeddingApiBaseUrl: em.apiBaseUrl || '',
      embeddingApiKey: '',
      clearEmbeddingApiKey: false,
      embeddingApiKeyConfigured: Boolean(em.apiKeyConfigured),
      embeddingApiKeyPreview: em.apiKeyPreview || '',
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
    namespaces: [],
    activeNamespace: 'owner',
    records: [],
    recordFilterStatus: 'usable',
    recordFilterKind: '',
    newRecordContent: '',
    newRecordDomain: 'preference',
    newRecordKind: 'semantic',
    newRecordKey: '',
    newRecordImportance: '7',
    trashBatches: [],
    soulText: '',
    soulRevision: 0,
    profileCompiled: null,
    profileSnapshots: [],
    memos: [],
    newMemoTitle: '',
    newMemoDue: '',
    newMemoPriority: '6',
    debugQuery: '',
    debugMode: 'auto',
    debugResult: null,
    exportFormat: 'markdown',
    exportContent: '',
    embedTestResult: null,
    embeddingStatus: null,
    downloadPollTimer: null,
    downloadPollInFlight: false,
    tabRequestSeq: 0,
    localModelBusy: false,
  };

  function setFeedback(kind, message) {
    state.feedback = message ? { kind: kind, message: message } : null;
  }

  async function runAction(fn, errorPrefix) {
    try {
      await fn();
    } catch (err) {
      setFeedback('error', (errorPrefix ? errorPrefix + '：' : '') + ui.formatError(err));
      render();
    }
  }

  function isUserEditingInput() {
    var active = document.activeElement;
    if (!active || !active.tagName) return false;
    var tag = active.tagName.toUpperCase();
    return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
  }

  function patchFeedbackDom() {
    var slot = document.getElementById('memory-feedback-slot');
    if (!slot) return;
    slot.textContent = '';
    if (state.feedback) {
      var alertEl = ui.alert(state.feedback);
      if (alertEl) slot.appendChild(alertEl);
    }
  }

  function renderHeaderEmbedBadges() {
    var emb = state.embeddingStatus || (state.overview && state.overview.embedding);
    var cov = state.overview && state.overview.vectorCoverage;
    return el(
      'span',
      { id: 'memory-header-embed-badges', className: 'astr-row astr-wrap', style: { gap: '6px' } },
      emb
        ? ui.badge(
            'Embedding: ' + emb.activeKind + (emb.dims ? ' (' + emb.dims + 'd)' : ''),
            emb.activeKind === 'none' ? 'neutral' : 'success'
          )
        : null,
      emb && isDownloadRunning(emb.download)
        ? ui.badge(
            downloadStatusLabel(emb.download.status) +
              (emb.download.percent != null ? ' ' + emb.download.percent + '%' : ''),
            'accent',
            true,
            true
          )
        : null,
      cov && emb && emb.activeKind !== 'none'
        ? ui.badge('向量覆盖: ' + cov.indexed + '/' + cov.total)
        : null
    );
  }

  function renderLocalPotionStatusBadge(embStatus) {
    var dl = (embStatus && embStatus.download) || { status: 'idle', percent: null };
    var running = isDownloadRunning(dl);
    var weightsReady = Boolean(embStatus && embStatus.localWeightsReady);
    var tokReady = Boolean(embStatus && embStatus.localTokenizerReady);
    var bothReady = weightsReady && tokReady;
    var totalBytes = Number((embStatus && embStatus.localTotalBytes) || 0);
    var hasLocalFiles = weightsReady || tokReady || totalBytes > 0;
    var badge = running
      ? ui.badge(
          downloadStatusLabel(dl.status) + (dl.percent != null ? ' ' + dl.percent + '%' : ''),
          'accent',
          true,
          true
        )
      : bothReady
        ? ui.badge('已就绪 · ' + formatBytes(totalBytes), 'success', true)
        : hasLocalFiles
          ? ui.badge('缓存不完整 · ' + formatBytes(totalBytes), 'warning', true)
          : ui.badge('未下载', 'neutral');
    return el('span', { id: 'memory-local-potion-status-badge' }, badge);
  }

  function renderLocalPotionKv(embStatus) {
    var weightsReady = Boolean(embStatus && embStatus.localWeightsReady);
    var tokReady = Boolean(embStatus && embStatus.localTokenizerReady);
    var totalBytes = Number((embStatus && embStatus.localTotalBytes) || 0);
    return el(
      'div',
      { id: 'memory-local-potion-kv', className: 'astr-kv-list' },
      el(
        'div',
        { className: 'astr-kv-row' },
        el('span', { className: 'astr-kv-key', text: '权重缓存 (potion-i8.cache)' }),
        el('span', {
          className: 'astr-kv-val astr-mono',
          text: embStatus
            ? weightsReady
              ? '已就绪 · ' + formatBytes(embStatus.localWeightsBytes)
              : '未下载'
            : '扩展未启用',
        })
      ),
      el(
        'div',
        { className: 'astr-kv-row' },
        el('span', { className: 'astr-kv-key', text: '分词缓存 (potion-tok.cache)' }),
        el('span', {
          className: 'astr-kv-val astr-mono',
          text: embStatus
            ? tokReady
              ? '已就绪 · ' + formatBytes(embStatus.localTokenizerBytes)
              : '未下载'
            : '扩展未启用',
        })
      ),
      el(
        'div',
        { className: 'astr-kv-row' },
        el('span', { className: 'astr-kv-key', text: '本地缓存总占用' }),
        el('span', {
          className: 'astr-kv-val astr-mono',
          text: embStatus ? formatBytes(totalBytes) : '—',
        })
      ),
      el(
        'div',
        { className: 'astr-kv-row' },
        el('span', { className: 'astr-kv-key', text: '本地模型目录' }),
        el('span', {
          className: 'astr-kv-val astr-mono',
          title: (embStatus && embStatus.localDir) || '',
          text:
            (embStatus && embStatus.localDir) ||
            state.form.embeddingLocalModelDir ||
            '默认扩展数据目录/models/potion-multilingual-128m',
        })
      )
    );
  }

  function renderLocalPotionProgressBox(embStatus) {
    var dl = (embStatus && embStatus.download) || {
      status: 'idle',
      downloadedBytes: 0,
      totalBytes: null,
      percent: null,
      message: '',
    };
    var running = isDownloadRunning(dl);
    var pct = dl.percent != null ? Math.max(0, Math.min(100, Number(dl.percent))) : null;
    var showProgress =
      running || dl.status === 'completed' || dl.status === 'failed' || dl.status === 'cancelled';
    return el(
      'div',
      { id: 'memory-local-potion-progress' },
      showProgress
        ? el(
            'div',
            {
              className: 'astr-card-soft',
              style: { display: 'flex', flexDirection: 'column', gap: '8px' },
            },
            el(
              'div',
              { className: 'astr-between astr-wrap' },
              el(
                'div',
                { className: 'astr-row', style: { gap: '8px' } },
                ui.badge(
                  downloadStatusLabel(dl.status),
                  dl.status === 'completed'
                    ? 'success'
                    : dl.status === 'failed'
                      ? 'danger'
                      : dl.status === 'cancelled'
                        ? 'warning'
                        : 'accent',
                  running,
                  running
                ),
                el('span', { className: 'astr-muted', text: dl.message || '' })
              ),
              pct != null ? el('span', { className: 'astr-mono', text: pct + '%' }) : null
            ),
            running || dl.status === 'completed'
              ? el(
                  'div',
                  {
                    style: {
                      width: '100%',
                      height: '8px',
                      borderRadius: '999px',
                      background: 'var(--surface-muted)',
                      overflow: 'hidden',
                    },
                  },
                  el('div', {
                    style: {
                      width: (pct != null ? pct : 15) + '%',
                      height: '100%',
                      borderRadius: '999px',
                      background:
                        dl.status === 'completed' ? 'var(--success)' : 'var(--accent)',
                      transition: 'width 240ms ease',
                    },
                  })
                )
              : null
          )
        : null
    );
  }

  function replaceElementInPlace(id, nextNode) {
    var existing = document.getElementById(id);
    if (existing && existing.parentNode) {
      existing.parentNode.replaceChild(nextNode, existing);
    }
  }

  function patchDownloadProgressDom() {
    var embStatus = state.embeddingStatus || (state.overview && state.overview.embedding);
    replaceElementInPlace('memory-header-embed-badges', renderHeaderEmbedBadges());
    replaceElementInPlace(
      'memory-local-potion-status-badge',
      renderLocalPotionStatusBadge(embStatus)
    );
    replaceElementInPlace('memory-local-potion-kv', renderLocalPotionKv(embStatus));
    replaceElementInPlace(
      'memory-local-potion-progress',
      renderLocalPotionProgressBox(embStatus)
    );

    var enabled = Boolean(state.config && state.config.enabled);
    var dl = (embStatus && embStatus.download) || { status: 'idle' };
    var running = isDownloadRunning(dl);
    var weightsReady = Boolean(embStatus && embStatus.localWeightsReady);
    var tokReady = Boolean(embStatus && embStatus.localTokenizerReady);
    var bothReady = weightsReady && tokReady;
    var totalBytes = Number((embStatus && embStatus.localTotalBytes) || 0);
    var hasLocalFiles = weightsReady || tokReady || totalBytes > 0;

    var dlBtn = document.getElementById('memory-local-potion-download-btn');
    if (dlBtn) {
      dlBtn.disabled = !enabled || running || state.localModelBusy || state.busy;
      dlBtn.textContent = running
        ? '后台下载构建中...'
        : bothReady
          ? '重新下载本地模型'
          : '下载并构建本地缓存';
    }
    var delBtn = document.getElementById('memory-local-potion-delete-btn');
    if (delBtn) {
      delBtn.disabled = !enabled || state.localModelBusy || state.busy || (!hasLocalFiles && !running);
      delBtn.textContent = running ? '取消下载并清理' : '删除本地模型';
    }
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

  function downloadStatusLabel(status) {
    if (status === 'downloading_tokenizer') return '下载分词器';
    if (status === 'downloading_weights') return '下载权重';
    if (status === 'building_caches') return '流式量化与编译';
    if (status === 'completed') return '构建完成';
    if (status === 'failed') return '下载失败';
    if (status === 'cancelled') return '已取消';
    return '空闲';
  }

  function makeSelect(options, currentValue, onChange, extraAttrs) {
    var attrs = Object.assign({ className: 'astr-select' }, extraAttrs || {});
    attrs.onChange = onChange;
    var node = el(
      'select',
      attrs,
      options.map(function (opt) {
        return el('option', { value: opt.value, text: opt.label });
      })
    );
    node.value = currentValue != null ? String(currentValue) : '';
    return node;
  }

  function syncEmbeddingStatus(statusObj) {
    if (!statusObj) return;
    state.embeddingStatus = statusObj;
    if (state.overview) {
      state.overview.embedding = statusObj;
    }
    if (isDownloadRunning(statusObj.download)) {
      startDownloadPolling();
    } else {
      stopDownloadPolling();
    }
  }

  function stopDownloadPolling() {
    if (state.downloadPollTimer) {
      clearInterval(state.downloadPollTimer);
      state.downloadPollTimer = null;
    }
  }

  function startDownloadPolling() {
    if (state.downloadPollTimer) return;
    state.downloadPollTimer = setInterval(async function () {
      if (state.downloadPollInFlight) return;
      if (!state.config || !state.config.enabled) {
        stopDownloadPolling();
        return;
      }
      state.downloadPollInFlight = true;
      try {
        var res = await safeApi('GET', '/embedding/status');
        var st = res && res.status;
        if (!st) return;
        var prevRunning = isDownloadRunning(state.embeddingStatus && state.embeddingStatus.download);
        state.embeddingStatus = st;
        if (state.overview) {
          state.overview.embedding = st;
          if (typeof res.indexed === 'number' && typeof res.total === 'number') {
            state.overview.vectorCoverage = { indexed: res.indexed, total: res.total };
          }
        }
        if (!isDownloadRunning(st.download)) {
          stopDownloadPolling();
          if (prevRunning && st.download) {
            if (st.download.status === 'completed') {
              setFeedback('success', st.download.message || '本地 potion-multilingual-128M 已就绪');
            } else if (st.download.status === 'failed') {
              setFeedback('error', st.download.message || '本地模型下载失败');
            } else if (st.download.status === 'cancelled') {
              setFeedback('warning', st.download.message || '本地模型下载已取消');
            }
          }
          patchFeedbackDom();
          patchDownloadProgressDom();
          await refreshRuntimeData();
          if (isUserEditingInput()) {
            patchFeedbackDom();
            patchDownloadProgressDom();
          } else {
            render();
          }
        } else {
          // Patch only the progress/badge subtree so polling never destroys form focus or input.
          patchDownloadProgressDom();
        }
      } catch (_err) {
        stopDownloadPolling();
      } finally {
        state.downloadPollInFlight = false;
      }
    }, 1500);
  }

  function parseIntField(val, label, min) {
    var n = Number(String(val || '').trim());
    if (!Number.isInteger(n) || n < min) {
      throw new Error(label + ' 必须是 ≥ ' + min + ' 的整数');
    }
    return n;
  }

  function parseScore(val) {
    var n = Number(String(val || '').trim());
    if (!Number.isFinite(n) || n < 0 || n > 1) {
      throw new Error('最低相关性阈值必须在 0 到 1 之间');
    }
    return n;
  }

  async function safeApi(method, path, body) {
    return astrcode.api(method, path, body);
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
      var results = await Promise.all([
        safeApi('GET', '/overview'),
        safeApi('GET', '/namespaces'),
        safeApi('GET', '/models'),
      ]);
      state.overview = results[0];
      if (state.overview && state.overview.embedding) {
        syncEmbeddingStatus(state.overview.embedding);
      }
      state.namespaces = (results[1] && results[1].namespaces) || [];
      state.models = (results[2] && results[2].models) || [];
      if (
        state.namespaces.length > 0 &&
        !state.namespaces.some(function (n) {
          return n.namespace === state.activeNamespace;
        })
      ) {
        state.activeNamespace = state.namespaces[0].namespace;
      }
      await loadTabData(state.tab);
    } catch (err) {
      // Extension may be disabled; keep config tab usable.
      state.overview = null;
      state.embeddingStatus = null;
      stopDownloadPolling();
    }
  }

  async function loadTabData(tab, reqSeq) {
    if (!state.config || !state.config.enabled) return;
    var ns = encodeURIComponent(state.activeNamespace);
    try {
      if (tab === 'overview') {
        var ov = await safeApi('GET', '/overview');
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.overview = ov;
        if (state.overview && state.overview.embedding) {
          syncEmbeddingStatus(state.overview.embedding);
        }
      } else if (tab === 'settings') {
        var embRes = await safeApi('GET', '/embedding/status');
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        if (embRes && embRes.status) {
          syncEmbeddingStatus(embRes.status);
        }
      } else if (tab === 'records') {
        var q = '/records?namespace=' + ns + '&limit=200';
        if (state.recordFilterStatus) {
          q += '&status=' + encodeURIComponent(state.recordFilterStatus);
          if (state.recordFilterStatus === 'rejected' || state.recordFilterStatus === 'deleted') {
            q += '&includeInvalid=true';
          }
        }
        if (state.recordFilterKind) {
          q += '&kind=' + encodeURIComponent(state.recordFilterKind);
        }
        var recRes = await Promise.all([
          safeApi('GET', q),
          safeApi('GET', '/trash?namespace=' + ns),
        ]);
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        state.records = (recRes[0] && recRes[0].records) || [];
        state.trashBatches = (recRes[1] && recRes[1].batches) || [];
      } else if (tab === 'persona') {
        var pRes = await Promise.all([
          safeApi('GET', '/soul?namespace=' + ns),
          safeApi('GET', '/profile?namespace=' + ns),
          safeApi('GET', '/memos?namespace=' + ns),
        ]);
        if (reqSeq != null && reqSeq !== state.tabRequestSeq) return;
        var soulObj = pRes[0] && pRes[0].soul;
        state.soulText = soulObj ? soulObj.content : '';
        state.soulRevision = soulObj ? soulObj.revision : 0;
        state.profileCompiled = pRes[1] && pRes[1].compiled;
        state.profileSnapshots = (pRes[1] && pRes[1].snapshots) || [];
        state.memos = (pRes[2] && pRes[2].memos) || [];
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
    if (state.tabRequestSeq === seq && state.tab === tabId) {
      render();
    }
  }

  async function handleSaveConfig() {
    if (state.busy) return;
    var f = state.form;
    var patch;
    try {
      patch = {
        enabled: Boolean(f.enabled),
        autoExtract: Boolean(f.autoExtract),
        autoExtractAfterSave: Boolean(f.autoExtractAfterSave),
        maxContexts: parseIntField(f.maxContexts, '保留上限', 1),
        maxChangedSessions: parseIntField(f.maxChangedSessions, '单次最多处理会话数', 1),
        minConversationChars: parseIntField(f.minConversationChars, '最短提取对话长度', 0),
        maxContextAgeDays: parseIntField(f.maxContextAgeDays, '归档天数', 1),
        injectProjectMemoriesPerTurn: Boolean(f.injectProjectMemoriesPerTurn),
        maxInjectedProjectMemories: parseIntField(f.maxInjectedProjectMemories, '每轮最多注入条数', 1),
        minProjectMemoryScore: parseScore(f.minProjectMemoryScore),
        maxInjectedMemoryChars: parseIntField(f.maxInjectedMemoryChars, '单次注入最大字符数', 1),
        minRecallQueryChars: parseIntField(f.minRecallQueryChars, '最短召回长度', 0),
        profileBudgetChars: parseIntField(f.profileBudgetChars, '常驻画像预算', 200),
        autoRecallMaxItems: parseIntField(f.autoRecallMaxItems, '自动召回上限条数', 1),
        autoRecallMaxChars: parseIntField(f.autoRecallMaxChars, '自动召回字符上限', 80),
        consolidationTurnThreshold: parseIntField(f.consolidationTurnThreshold, '增量巩固轮次阈值', 1),
        consolidationIdleSecs: parseIntField(f.consolidationIdleSecs, '空闲巩固秒数', 0),
        includeChannelSessions: Boolean(f.includeChannelSessions),
        exportMarkdownView: Boolean(f.exportMarkdownView),
        consolidationModel: {
          profileName: f.consolidationProfileName,
          modelId: f.consolidationModelId,
          fallbackToSessionModel: Boolean(f.consolidationFallback),
        },
        profileModel: {
          profileName: f.profileProfileName,
          modelId: f.profileModelId,
          fallbackToSessionModel: Boolean(f.profileFallback),
        },
        embedding: {
          mode: f.embeddingMode,
          apiBaseUrl: f.embeddingApiBaseUrl,
          apiKeyEnv: f.embeddingApiKeyEnv,
          apiModel: f.embeddingApiModel,
          apiChunkChars: parseIntField(f.embeddingApiChunkChars, 'API 分块长度', 64),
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
    setFeedback(null, null);
    render();
    try {
      var res = await astrcode.config.update(patch);
      var next = res && res.config ? res.config : await astrcode.config.get();
      state.config = next;
      state.form = formFromConfig(next);
      setFeedback(
        res && res.warning ? 'warning' : 'success',
        res && res.warning ? '配置已保存；' + res.warning : '持久化记忆配置已保存并生效'
      );
      if (next && next.enabled) {
        await refreshRuntimeData();
      }
    } catch (err) {
      setFeedback('error', '保存配置失败：' + ui.formatError(err));
    } finally {
      state.busy = false;
      render();
    }
  }

  function renderHeader() {
    var enabled = Boolean(state.config && state.config.enabled);

    var nsOptions = (
      state.namespaces.length > 0
        ? state.namespaces
        : [{ namespace: 'owner', displayName: 'owner' }]
    ).map(function (ns) {
      return {
        value: ns.namespace,
        label: ns.namespace + (ns.trustLevel === 'untrusted' ? ' (untrusted)' : ''),
      };
    });
    var nsSelect = makeSelect(
      nsOptions,
      state.activeNamespace,
      function (ev) {
        void runAction(async function () {
          state.activeNamespace = ev.target.value;
          await loadTabData(state.tab);
          render();
        }, '切换作用域失败');
      },
      {
        disabled: !enabled || state.namespaces.length === 0,
        style: { width: 'auto', minWidth: '140px' },
      }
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
            el('h1', { className: 'astr-title', text: '持久化记忆控制台' }),
            ui.badge(enabled ? '运行中' : '已停用', enabled ? 'success' : 'warning', true),
            renderHeaderEmbedBadges()
          ),
          el('p', {
            className: 'astr-subtitle',
            text: '多用户可复用 Personal & Coding Agent 记忆底座（SQLite 权威存储 · 百微秒混合召回 · 双路线 Embedding · memory.*@1 服务）',
          })
        ),
        el(
          'div',
          { className: 'astr-row astr-wrap' },
          el('span', { className: 'astr-muted', text: '作用域:' }),
          nsSelect,
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '刷新',
            onClick: function () {
              void loadAllInitial();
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
      el(
        'div',
        { className: 'astr-tabs astr-wrap', style: { marginTop: '14px' } },
        TABS.map(function (t) {
          return el('button', {
            type: 'button',
            className: 'astr-tab',
            'data-active': state.tab === t.id ? 'true' : 'false',
            text: t.label,
            onClick: function () {
              void switchTab(t.id);
            },
          });
        })
      )
    );
  }

  function renderDisabledNotice() {
    return el(
      'div',
      { className: 'astr-card' },
      el(
        'div',
        { className: 'astr-between astr-wrap' },
        el('p', {
          className: 'astr-muted',
          style: { margin: '0' },
          text: 'astrcode.memory 当前处于停用状态。请先切到「模型 · Embedding · 配置」标签启用扩展并保存，即可使用实时记忆管理、本地 potion 模型下载/删除与召回调试功能。',
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary astr-btn-sm',
          text: '前往模型与配置',
          onClick: function () {
            void switchTab('settings');
          },
        })
      )
    );
  }

  function renderOverviewTab() {
    if (!state.config || !state.config.enabled) return renderDisabledNotice();
    var ov = state.overview;
    if (!ov) {
      return el('div', { className: 'astr-card' }, el('span', { className: 'astr-muted', text: '暂无运行态数据' }));
    }
    var stats = ov.stats || {};
    var nsMap = stats.namespaces || {};
    var emb = ov.embedding || {};
    var cov = ov.vectorCoverage || {};

    var nsRows = Object.keys(nsMap).map(function (ns) {
      var counts = nsMap[ns] || {};
      return el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el('div', { className: 'astr-panel-title astr-mono', text: ns }),
          el('div', {
            className: 'astr-panel-hint',
            text:
              '可用: ' +
              (counts.usable || 0) +
              ' · 待审软偏好: ' +
              (counts.pending || 0) +
              ' · 暂停: ' +
              (counts.paused || 0) +
              ' · 归档: ' +
              (counts.archived || 0) +
              ' · 回收站: ' +
              (counts.deleted || 0),
          })
        ),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-sm',
          text: '管理记录',
          onClick: function () {
            state.activeNamespace = ns;
            void switchTab('records');
          },
        })
      );
    });

    return el(
      'div',
      null,
      el(
        'div',
        { className: 'astr-panel' },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '引擎运行总览' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text:
              '图谱节点: ' +
              (stats.graphNodes || 0) +
              ' · 活跃边: ' +
              (stats.graphEdges || 0) +
              ' · 未完成 Memo: ' +
              (stats.openMemos || 0) +
              ' · Embedding: ' +
              (emb.activeModelId || '未启用（词法+CJK2+图谱）') +
              ' · 向量回填: ' +
              (cov.indexed || 0) +
              '/' +
              (cov.total || 0),
          })
        ),
        el(
          'div',
          { className: 'astr-panel-row' },
          el(
            'div',
            { className: 'astr-panel-meta' },
            el('div', { className: 'astr-panel-title', text: '快捷维护操作' }),
            el('div', {
              className: 'astr-panel-hint',
              text: '手动触发增量会话巩固或为缺失向量的活跃记录排队回填',
            })
          ),
          el(
            'div',
            { className: 'astr-row' },
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              text: '触发增量巩固',
              onClick: async function () {
                try {
                  var r = await safeApi('POST', '/consolidate', {});
                  setFeedback('success', (r && r.message) || '已排队增量巩固');
                } catch (e) {
                  setFeedback('error', ui.formatError(e));
                }
                render();
              },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              text: '触发向量回填',
              onClick: async function () {
                try {
                  var r = await safeApi('POST', '/embedding/reindex', {});
                  setFeedback('success', (r && r.message) || '已排队向量回填');
                } catch (e) {
                  setFeedback('error', ui.formatError(e));
                }
                render();
              },
            }),
            el('button', {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              text:
                emb.localWeightsReady && emb.localTokenizerReady
                  ? '本地 potion 已就绪 (' + formatBytes(emb.localTotalBytes) + ')'
                  : '管理本地 potion 模型',
              onClick: function () {
                void switchTab('settings');
              },
            })
          )
        )
      ),
      el(
        'div',
        { className: 'astr-panel', style: { marginTop: '12px' } },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '多用户与作用域分布' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: 'owner（个人私域）、project:*（代码项目）、group:*（群聊隔离）、custom:*（第三方插件）',
          })
        ),
        nsRows.length > 0
          ? nsRows
          : el('div', { className: 'astr-panel-row' }, el('span', { className: 'astr-muted', text: '尚未写入任何记忆记录' }))
      )
    );
  }

  function renderRecordsTab() {
    if (!state.config || !state.config.enabled) return renderDisabledNotice();

    var addPanel = el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', {
          className: 'astr-panel-head-title',
          text: '新增记忆至 `' + state.activeNamespace + '`',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row', style: { flexDirection: 'column', alignItems: 'stretch', gap: '8px' } },
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px' } },
          makeSelect(
            ['semantic', 'episodic', 'reflective'].map(function (k) {
              return { value: k, label: k };
            }),
            state.newRecordKind,
            function (e) {
              state.newRecordKind = e.target.value;
            },
            { style: { width: 'auto', minWidth: '120px' } }
          ),
          makeSelect(
            [
              'health',
              'constraint',
              'identity',
              'preference',
              'relationship',
              'project_ctx',
              'decision',
              'general',
            ].map(function (d) {
              return { value: d, label: d };
            }),
            state.newRecordDomain,
            function (e) {
              state.newRecordDomain = e.target.value;
            },
            { style: { width: 'auto', minWidth: '130px' } }
          ),
          el('input', {
            className: 'astr-input',
            style: { flex: '1', minWidth: '180px' },
            placeholder: '可选槽位键 (如 health.allergy / pref.coffee)',
            value: state.newRecordKey,
            onInput: function (e) {
              state.newRecordKey = e.target.value;
            },
          }),
          el('input', {
            type: 'number',
            min: 1,
            max: 10,
            className: 'astr-input astr-input-narrow',
            value: state.newRecordImportance,
            onInput: function (e) {
              state.newRecordImportance = e.target.value;
            },
          })
        ),
        el(
          'div',
          { className: 'astr-row', style: { gap: '8px' } },
          el('input', {
            className: 'astr-input',
            style: { flex: '1' },
            placeholder: '输入长期记忆内容...',
            value: state.newRecordContent,
            onInput: function (e) {
              state.newRecordContent = e.target.value;
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-primary astr-btn-sm',
            text: '保存记忆',
            onClick: async function () {
              if (!state.newRecordContent.trim()) return;
              try {
                await safeApi('POST', '/records', {
                  namespace: state.activeNamespace,
                  kind: state.newRecordKind,
                  domain: state.newRecordDomain,
                  memoryKey: state.newRecordKey.trim() || null,
                  content: state.newRecordContent.trim(),
                  importance: Number(state.newRecordImportance) || 7,
                });
                state.newRecordContent = '';
                state.newRecordKey = '';
                setFeedback('success', '已保存记忆');
                await loadTabData('records');
              } catch (err) {
                setFeedback('error', ui.formatError(err));
              }
              render();
            },
          })
        )
      )
    );

    var filterBar = el(
      'div',
      { className: 'astr-row astr-wrap', style: { margin: '12px 0', gap: '8px' } },
      ['usable', 'pending', 'paused', 'rejected', 'archived', 'deleted'].map(function (st) {
        return el('button', {
          type: 'button',
          className:
            state.recordFilterStatus === st
              ? 'astr-btn astr-btn-sm astr-btn-primary'
              : 'astr-btn astr-btn-sm',
          text:
            st === 'usable'
              ? '可用'
              : st === 'pending'
                ? '待审软偏好'
                : st === 'paused'
                  ? '已暂停'
                  : st === 'rejected'
                    ? '已驳回'
                    : st === 'archived'
                      ? '已归档'
                      : '回收站',
          onClick: function () {
            void runAction(async function () {
              state.recordFilterStatus = st;
              await loadTabData('records');
              render();
            }, '加载记录失败');
          },
        });
      })
    );

    var listItems = state.records.map(function (r) {
      var actions = [];
      if (r.status === 'pending') {
        actions.push(
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm astr-btn-primary',
            text: '确认升格',
            onClick: function () {
              void runAction(async function () {
                await safeApi('POST', '/records/status', {
                  namespace: r.namespace,
                  id: r.id,
                  status: 'usable',
                });
                setFeedback('success', '已确认并升格为可用记忆');
                await loadTabData('records');
                render();
              }, '确认升格失败');
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '驳回防复活',
            onClick: function () {
              void runAction(async function () {
                await safeApi('POST', '/records/status', {
                  namespace: r.namespace,
                  id: r.id,
                  status: 'rejected',
                });
                setFeedback('success', '已驳回该条软偏好并写入防复活标记');
                await loadTabData('records');
                render();
              }, '驳回记录失败');
            },
          })
        );
      } else if (r.status === 'usable') {
        actions.push(
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '暂停',
            onClick: function () {
              void runAction(async function () {
                await safeApi('POST', '/records/status', {
                  namespace: r.namespace,
                  id: r.id,
                  status: 'paused',
                });
                setFeedback('success', '已暂停该条记忆');
                await loadTabData('records');
                render();
              }, '暂停记录失败');
            },
          })
        );
      } else if (r.status === 'paused' || r.status === 'archived') {
        actions.push(
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '恢复启用',
            onClick: function () {
              void runAction(async function () {
                await safeApi('POST', '/records/status', {
                  namespace: r.namespace,
                  id: r.id,
                  status: 'usable',
                });
                setFeedback('success', '已恢复启用该条记忆');
                await loadTabData('records');
                render();
              }, '恢复启用失败');
            },
          })
        );
      }

      if (r.rawRef && r.rawRef.sessionId) {
        actions.push(
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '源会话',
            onClick: function () {
              void astrcode.host.openSession(r.rawRef.sessionId);
            },
          })
        );
      }

      if (r.status !== 'deleted') {
        actions.push(
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '软删除',
            onClick: function () {
              void runAction(async function () {
                var res = await safeApi('DELETE', '/records', {
                  namespace: r.namespace,
                  ids: [r.id],
                });
                setFeedback(
                  'success',
                  '已移入回收站（批次 ' + ((res && res.batchId) || '') + '，可随时撤销）'
                );
                await loadTabData('records');
                render();
              }, '删除记忆失败');
            },
          })
        );
      }

      return el(
        'div',
        { className: 'astr-panel-row' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el(
            'div',
            { className: 'astr-row astr-wrap', style: { gap: '6px' } },
            ui.badge(r.kind),
            ui.badge(
              r.domain,
              r.domain === 'health' || r.domain === 'constraint' ? 'warning' : 'default'
            ),
            r.memoryKey ? ui.badge('slot:' + r.memoryKey) : null,
            ui.badge('imp:' + r.importance + ' · ev:' + r.evidenceCount)
          ),
          el('div', { className: 'astr-panel-title', style: { marginTop: '4px' }, text: r.content }),
          el('div', {
            className: 'astr-panel-hint astr-mono',
            text:
              r.id +
              ' · source=' +
              r.source +
              (r.actorId ? ' · by=' + r.actorId : '') +
              ' · accesses=' +
              r.accessCount,
          })
        ),
        el('div', { className: 'astr-row astr-wrap', style: { gap: '4px' } }, actions)
      );
    });

    var trashPanel =
      state.trashBatches.length > 0
        ? el(
            'div',
            { className: 'astr-panel', style: { marginTop: '12px' } },
            el(
              'div',
              { className: 'astr-panel-head' },
              el('div', { className: 'astr-panel-head-title', text: '最近删除批次（支持一键撤销 Undo）' })
            ),
            state.trashBatches.map(function (b) {
              return el(
                'div',
                { className: 'astr-panel-row' },
                el(
                  'div',
                  { className: 'astr-panel-meta' },
                  el('div', { className: 'astr-panel-title', text: b.summary }),
                  el('div', { className: 'astr-panel-hint astr-mono', text: b.batchId + ' · ' + b.createdAt })
                ),
                el('button', {
                  type: 'button',
                  className: 'astr-btn astr-btn-sm',
                  text: '撤销删除',
                  onClick: function () {
                    void runAction(async function () {
                      await safeApi('POST', '/records/restore', {
                        namespace: b.namespace,
                        batchId: b.batchId,
                      });
                      setFeedback('success', '已恢复删除批次 ' + b.batchId);
                      await loadTabData('records');
                      render();
                    }, '撤销删除失败');
                  },
                })
              );
            })
          )
        : null;

    return el(
      'div',
      null,
      addPanel,
      filterBar,
      el(
        'div',
        { className: 'astr-panel' },
        listItems.length > 0
          ? listItems
          : el('div', { className: 'astr-panel-row' }, el('span', { className: 'astr-muted', text: '当前筛选下无记录' }))
      ),
      trashPanel
    );
  }

  function renderPersonaTab() {
    if (!state.config || !state.config.enabled) return renderDisabledNotice();

    var soulPanel = el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', {
          className: 'astr-panel-head-title',
          text: 'Soul 人格与称呼设定（rev ' + state.soulRevision + '）',
        }),
        el('div', {
          className: 'astr-panel-head-desc',
          text: '置顶注入 System Prompt 最高优先级，仅手动或显式指令修改，不会被闲聊覆写',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row', style: { flexDirection: 'column', alignItems: 'stretch', gap: '8px' } },
        el('textarea', {
          className: 'astr-input',
          style: { minHeight: '96px', resize: 'vertical' },
          placeholder: '例如：你是我的私人技术与生活助理，称呼我为主人，回答先给结论再给细节...',
          value: state.soulText,
          onInput: function (e) {
            state.soulText = e.target.value;
          },
        }),
        el(
          'div',
          { className: 'astr-row' },
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-primary astr-btn-sm',
            text: '保存 Soul',
            onClick: async function () {
              try {
                var r = await safeApi('PUT', '/soul', {
                  namespace: state.activeNamespace,
                  content: state.soulText,
                });
                state.soulRevision = (r && r.soul && r.soul.revision) || state.soulRevision;
                setFeedback('success', 'Soul 已保存（下次会话或压缩后生效以保护 Prefix Cache）');
              } catch (e) {
                setFeedback('error', ui.formatError(e));
              }
              render();
            },
          })
        )
      )
    );

    var profilePanel = el(
      'div',
      { className: 'astr-panel', style: { marginTop: '12px' } },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', { className: 'astr-panel-head-title', text: '常驻画像编译预览 & 快照回滚' }),
        el('div', {
          className: 'astr-panel-head-desc',
          text:
            '指纹: ' +
            ((state.profileCompiled && state.profileCompiled.fingerprint.slice(0, 16)) || '—') +
            '（排除 last_accessed_at 保 Prefix Cache）',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row', style: { flexDirection: 'column', alignItems: 'stretch', gap: '8px' } },
        el('pre', {
          className: 'astr-mono',
          style: { whiteSpace: 'pre-wrap', margin: '0', fontSize: '12px' },
          text:
            (state.profileCompiled && state.profileCompiled.promptText) ||
            '（当前作用域暂无常驻画像内容）',
        }),
        el(
          'div',
          { className: 'astr-row' },
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '用辅助模型深度重建并保存快照',
            onClick: async function () {
              try {
                await safeApi('POST', '/profile/rebuild', {
                  namespace: state.activeNamespace,
                  useLlm: true,
                });
                setFeedback('success', '已生成新版画像快照');
                await loadTabData('persona');
              } catch (e) {
                setFeedback('error', ui.formatError(e));
              }
              render();
            },
          })
        )
      ),
      state.profileSnapshots.map(function (s) {
        return el(
          'div',
          { className: 'astr-panel-row' },
          el(
            'div',
            { className: 'astr-panel-meta' },
            el('div', {
              className: 'astr-panel-title',
              text: 'v' + s.version + ' · ' + s.reason + ' (' + s.createdAt + ')',
            }),
            el('div', {
              className: 'astr-panel-hint',
              text: s.renderedPrompt.slice(0, 140),
            })
          ),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '回滚到此版',
            onClick: function () {
              void runAction(async function () {
                await safeApi('POST', '/profile/rollback', {
                  namespace: state.activeNamespace,
                  targetVersion: s.version,
                });
                setFeedback('success', '已回滚画像至 v' + s.version);
                await loadTabData('persona');
                render();
              }, '回滚画像失败');
            },
          })
        );
      })
    );

    var memoPanel = el(
      'div',
      { className: 'astr-panel', style: { marginTop: '12px' } },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', { className: 'astr-panel-head-title', text: '跨会话约定与备忘（Memo）' })
      ),
      el(
        'div',
        { className: 'astr-panel-row astr-wrap', style: { gap: '8px' } },
        el('input', {
          className: 'astr-input',
          style: { flex: '1' },
          placeholder: '备忘标题...',
          value: state.newMemoTitle,
          onInput: function (e) {
            state.newMemoTitle = e.target.value;
          },
        }),
        el('input', {
          className: 'astr-input astr-input-narrow',
          placeholder: 'YYYY-MM-DD',
          value: state.newMemoDue,
          onInput: function (e) {
            state.newMemoDue = e.target.value;
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary astr-btn-sm',
          text: '添加备忘',
          onClick: function () {
            if (!state.newMemoTitle.trim()) return;
            void runAction(async function () {
              await safeApi('POST', '/memos', {
                namespace: state.activeNamespace,
                title: state.newMemoTitle.trim(),
                dueAt: state.newMemoDue.trim() || null,
                priority: Number(state.newMemoPriority) || 6,
              });
              state.newMemoTitle = '';
              state.newMemoDue = '';
              setFeedback('success', '已添加备忘');
              await loadTabData('persona');
              render();
            }, '添加备忘失败');
          },
        })
      ),
      state.memos.map(function (m) {
        return el(
          'div',
          { className: 'astr-panel-row' },
          el(
            'div',
            { className: 'astr-panel-meta' },
            el('div', {
              className: 'astr-panel-title',
              text: '[p' + m.priority + '] ' + m.title + (m.dueAt ? ' (due ' + m.dueAt + ')' : ''),
            }),
            el('div', { className: 'astr-panel-hint', text: '状态: ' + m.status })
          ),
          el(
            'div',
            { className: 'astr-row', style: { gap: '4px' } },
            m.status === 'open'
              ? el('button', {
                  type: 'button',
                  className: 'astr-btn astr-btn-sm',
                  text: '标为完成',
                  onClick: function () {
                    void runAction(async function () {
                      await safeApi('PATCH', '/memos', {
                        namespace: m.namespace,
                        id: m.id,
                        status: 'done',
                      });
                      setFeedback('success', '已标记备忘为完成');
                      await loadTabData('persona');
                      render();
                    }, '更新备忘状态失败');
                  },
                })
              : null
          )
        );
      })
    );

    return el('div', null, soulPanel, profilePanel, memoPanel);
  }

  function renderDebugTab() {
    if (!state.config || !state.config.enabled) return renderDisabledNotice();
    var res = state.debugResult;

    return el(
      'div',
      { className: 'astr-panel' },
      el(
        'div',
        { className: 'astr-panel-head' },
        el('div', { className: 'astr-panel-head-title', text: '四信号召回调试台（Recall Debugger）' }),
        el('div', {
          className: 'astr-panel-head-desc',
          text: '模拟用户输入，逐条查看 BM25 / CJK2 / Vector / Graph PPR 得分以及被 6 道防误注入门控拦截的原因',
        })
      ),
      el(
        'div',
        { className: 'astr-panel-row astr-wrap', style: { gap: '8px' } },
        makeSelect(
          [
            { value: 'auto', label: 'auto（6道防误注入门控）' },
            { value: 'explicit', label: 'explicit（四路RRF高召回）' },
          ],
          state.debugMode,
          function (e) {
            state.debugMode = e.target.value;
          },
          { style: { width: 'auto', minWidth: '210px' } }
        ),
        el('input', {
          className: 'astr-input',
          style: { flex: '1' },
          placeholder: '输入模拟用户对话，例如：我朋友养的狗叫什么名字？',
          value: state.debugQuery,
          onInput: function (e) {
            state.debugQuery = e.target.value;
          },
        }),
        el('button', {
          type: 'button',
          className: 'astr-btn astr-btn-primary astr-btn-sm',
          text: '运行调试',
          onClick: async function () {
            if (!state.debugQuery.trim()) return;
            try {
              state.debugResult = await safeApi('POST', '/debug/recall', {
                namespaces: [state.activeNamespace],
                query: state.debugQuery,
                mode: state.debugMode,
              });
            } catch (e) {
              setFeedback('error', ui.formatError(e));
            }
            render();
          },
        })
      ),
      res
        ? el(
            'div',
            { style: { padding: '12px' } },
            el('div', {
              className: 'astr-muted astr-mono',
              text:
                '模式=' +
                res.mode +
                ' · 放行条数=' +
                (res.items ? res.items.length : 0) +
                ' · 背景相似度 bg_sim=' +
                Number(res.backgroundSimilarity || 0).toFixed(3) +
                (res.skippedReason ? ' · 跳过原因=' + res.skippedReason : ''),
            }),
            ((res && res.candidates) || []).map(function (c) {
              var s = c.signals || {};
              return el(
                'div',
                { className: 'astr-panel-row' },
                el(
                  'div',
                  { className: 'astr-panel-meta' },
                  el(
                    'div',
                    { className: 'astr-row astr-wrap', style: { gap: '6px' } },
                    ui.badge(c.admitted ? '放行' : '拦截: ' + (c.rejectedGate || ''), c.admitted ? 'success' : 'warning'),
                    ui.badge('score=' + Number(c.finalScore).toFixed(3)),
                    ui.badge(c.kind + '|' + c.domain)
                  ),
                  el('div', { className: 'astr-panel-title', style: { marginTop: '4px' }, text: c.contentPreview }),
                  el('div', {
                    className: 'astr-panel-hint astr-mono',
                    text:
                      'BM25=' +
                      Number(s.bm25 || 0).toFixed(2) +
                      ' · CJK2=' +
                      Number(s.cjk2 || 0).toFixed(2) +
                      ' · Vec=' +
                      Number(s.vector || 0).toFixed(2) +
                      ' (margin=' +
                      Number(s.vectorMargin || 0).toFixed(3) +
                      ') · Graph=' +
                      Number(s.graph || 0).toFixed(2) +
                      ' · IDFcov=' +
                      Number(s.idfCoverage || 0).toFixed(2),
                  })
                )
              );
            })
          )
        : null
    );
  }

  function renderModelSelectRow(title, hint, profileField, modelField) {
    var currentVal =
      state.form[profileField] && state.form[modelField]
        ? state.form[profileField] + '||' + state.form[modelField]
        : '';

    var options = [{ value: '', label: '默认：复用当前会话主模型' }];
    state.models.forEach(function (m) {
      options.push({
        value: m.profileName + '||' + m.modelId,
        label:
          m.profileName +
          ' / ' +
          m.modelId +
          (m.recommendedLightweight ? ' ★推荐轻量' : ''),
      });
    });

    return el(
      'div',
      { className: 'astr-panel-row' },
      el(
        'div',
        { className: 'astr-panel-meta' },
        el('div', { className: 'astr-panel-title', text: title }),
        el('div', { className: 'astr-panel-hint', text: hint })
      ),
      el(
        'div',
        { className: 'astr-row astr-wrap', style: { gap: '6px' } },
        makeSelect(
          options,
          currentVal,
          function (e) {
            var raw = e.target.value;
            if (!raw) {
              state.form[profileField] = '';
              state.form[modelField] = '';
            } else {
              var parts = raw.split('||');
              state.form[profileField] = parts[0] || '';
              state.form[modelField] = parts[1] || '';
            }
            render();
          },
          { style: { width: 'auto', minWidth: '210px' } }
        ),
        el('input', {
          className: 'astr-input astr-input-narrow',
          placeholder: '或手填 modelId',
          value: state.form[modelField],
          onInput: function (e) {
            var nextModel = e.target.value;
            state.form[modelField] = nextModel;
            var matchesProfile = state.models.some(function (m) {
              return m.profileName === state.form[profileField] && m.modelId === nextModel;
            });
            if (!matchesProfile) {
              state.form[profileField] = '';
            }
          },
        })
      )
    );
  }

  function renderSwitch(title, hint, field) {
    return el(
      'div',
      { className: 'astr-panel-row' },
      el(
        'div',
        { className: 'astr-panel-meta' },
        el('div', { className: 'astr-panel-title', text: title }),
        el('div', { className: 'astr-panel-hint', text: hint })
      ),
      ui.switch(
        Boolean(state.form[field]),
        function (next) {
          state.form[field] = next;
          render();
        },
        state.busy,
        title
      )
    );
  }

  function renderNumber(title, hint, field, opts) {
    return el(
      'div',
      { className: 'astr-panel-row' },
      el(
        'div',
        { className: 'astr-panel-meta' },
        el('div', { className: 'astr-panel-title', text: title }),
        el('div', { className: 'astr-panel-hint', text: hint })
      ),
      el('input', {
        type: 'number',
        min: opts.min,
        max: opts.max,
        step: opts.step,
        className: 'astr-input astr-input-narrow',
        value: state.form[field],
        onInput: function (e) {
          state.form[field] = e.target.value;
        },
      })
    );
  }

  function renderLocalPotionCard(embStatus) {
    var enabled = Boolean(state.config && state.config.enabled);
    var dl = (embStatus && embStatus.download) || {
      status: 'idle',
      downloadedBytes: 0,
      totalBytes: null,
      percent: null,
      message: '',
    };
    var running = isDownloadRunning(dl);
    var weightsReady = Boolean(embStatus && embStatus.localWeightsReady);
    var tokReady = Boolean(embStatus && embStatus.localTokenizerReady);
    var bothReady = weightsReady && tokReady;
    var totalBytes = Number((embStatus && embStatus.localTotalBytes) || 0);
    var hasLocalFiles = weightsReady || tokReady || totalBytes > 0;

    return el(
      'div',
      {
        className: 'astr-panel-row',
        style: { flexDirection: 'column', alignItems: 'stretch', gap: '12px' },
      },
      el(
        'div',
        { className: 'astr-between astr-wrap' },
        el(
          'div',
          { className: 'astr-panel-meta' },
          el(
            'div',
            { className: 'astr-row astr-wrap', style: { gap: '8px' } },
            el('div', {
              className: 'astr-panel-title',
              text: '本地静态模型：potion-multilingual-128M (int8 + CSR Radix Trie)',
            }),
            renderLocalPotionStatusBadge(embStatus)
          ),
          el('div', {
            className: 'astr-panel-hint',
            text: '纯 Rust 零外部运行时推理：下载 489 MB 源权重后流式 int8 量化压缩为 ~137 MB 只读缓存，并自动删除源大文件；支持随时一键删除释放磁盘。',
          })
        ),
        el(
          'div',
          { className: 'astr-row astr-wrap', style: { gap: '8px' } },
          el('button', {
            id: 'memory-local-potion-download-btn',
            type: 'button',
            className: 'astr-btn astr-btn-primary astr-btn-sm',
            disabled: !enabled || running || state.localModelBusy || state.busy,
            text: running
              ? '后台下载构建中...'
              : bothReady
                ? '重新下载本地模型'
                : '下载并构建本地缓存',
            onClick: async function () {
              state.localModelBusy = true;
              setFeedback('warning', '正在启动 potion-multilingual-128M 后台下载与流式量化任务...');
              render();
              try {
                var r = await safeApi('POST', '/embedding/download', {
                  baseUrl: state.form.embeddingLocalDownloadBaseUrl,
                });
                if (r && r.status) {
                  syncEmbeddingStatus(r.status);
                } else {
                  startDownloadPolling();
                }
                setFeedback(
                  r && r.ok ? 'success' : 'error',
                  (r && r.message) || '已启动本地模型下载'
                );
              } catch (e) {
                setFeedback('error', '启动下载失败：' + ui.formatError(e));
              } finally {
                state.localModelBusy = false;
                render();
              }
            },
          }),
          el('button', {
            id: 'memory-local-potion-delete-btn',
            type: 'button',
            className: 'astr-btn astr-btn-danger astr-btn-sm',
            disabled: !enabled || state.localModelBusy || state.busy || (!hasLocalFiles && !running),
            title:
              !enabled
                ? '请先启用持久化记忆扩展'
                : running
                  ? '中止当前下载并清理临时文件'
                  : hasLocalFiles
                    ? '删除本地缓存并释放 ' + formatBytes(totalBytes)
                    : '本地暂无已下载的 potion 模型缓存',
            text: running ? '取消下载并清理' : '删除本地模型',
            onClick: async function () {
              state.localModelBusy = true;
              setFeedback(
                'warning',
                running ? '正在取消下载并清理临时文件...' : '正在释放模型句柄并删除本地缓存...'
              );
              render();
              try {
                var r = await safeApi('DELETE', '/embedding/local');
                stopDownloadPolling();
                if (r && r.status) {
                  syncEmbeddingStatus(r.status);
                }
                setFeedback('success', (r && r.message) || '已删除本地 potion 模型缓存');
                await refreshRuntimeData();
              } catch (e) {
                setFeedback('error', '删除本地模型失败：' + ui.formatError(e));
              } finally {
                state.localModelBusy = false;
                render();
              }
            },
          }),
          enabled
            ? el('button', {
                type: 'button',
                className: 'astr-btn astr-btn-sm',
                disabled: state.localModelBusy,
                text: '刷新状态',
                onClick: async function () {
                  try {
                    var res = await safeApi('GET', '/embedding/status');
                    if (res && res.status) {
                      syncEmbeddingStatus(res.status);
                    }
                  } catch (e) {
                    setFeedback('error', ui.formatError(e));
                  }
                  render();
                },
              })
            : null
        )
      ),
      renderLocalPotionKv(embStatus),
      el(
        'div',
        { className: 'astr-row astr-wrap', style: { gap: '8px' } },
        el('input', {
          className: 'astr-input',
          style: { flex: '1', minWidth: '260px' },
          placeholder: '模型下载源 Base URL (支持 HuggingFace / HF-Mirror / 内网镜像)',
          value: state.form.embeddingLocalDownloadBaseUrl,
          disabled: running,
          onInput: function (e) {
            state.form.embeddingLocalDownloadBaseUrl = e.target.value;
          },
        }),
        POTION_MIRRORS.map(function (mirror) {
          var active = state.form.embeddingLocalDownloadBaseUrl === mirror.url;
          return el('button', {
            type: 'button',
            className: active ? 'astr-btn astr-btn-sm astr-btn-primary' : 'astr-btn astr-btn-sm',
            disabled: running,
            text: mirror.label,
            onClick: function () {
              state.form.embeddingLocalDownloadBaseUrl = mirror.url;
              render();
            },
          });
        })
      ),
      renderLocalPotionProgressBox(embStatus),
      !enabled
        ? el('div', {
            className: 'astr-muted',
            text: '提示：请先开启上方「启用持久化记忆扩展」并点击页面底部「保存设置」，即可在线下载或删除本地模型。',
          })
        : null
    );
  }

  function renderSettingsTab() {
    var embStatus = state.embeddingStatus || (state.overview && state.overview.embedding);
    return el(
      'div',
      null,
      el(
        'div',
        { className: 'astr-panel' },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '启停与后台辅助模型路由' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: '默认复用当前会话主模型；推荐指定轻量快速模型（flash / mini / 本地小模型）负责后台巩固与画像重塑',
          })
        ),
        renderSwitch('启用持久化记忆扩展', '停用后配置仍保留在 config.toml', 'enabled'),
        renderModelSelectRow(
          '后台巩固辅助模型',
          '留空则复用当前会话模型，强烈建议选择轻量快速模型降低成本',
          'consolidationProfileName',
          'consolidationModelId'
        ),
        renderModelSelectRow(
          '深度画像模型（可选）',
          '留空则自动跟随上方巩固模型',
          'profileProfileName',
          'profileModelId'
        ),
        renderSwitch(
          '巩固模型失败时回退到会话默认模型',
          '开启后当巩固辅助模型临时不可用时自动降级，避免漏抽记忆',
          'consolidationFallback'
        ),
        renderSwitch(
          '画像模型失败时回退到会话默认模型',
          '开启后当深度画像模型临时不可用时自动降级，避免重建失败',
          'profileFallback'
        )
      ),
      el(
        'div',
        { className: 'astr-panel', style: { marginTop: '12px' } },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '双路线 Embedding 引擎（API + 本地 potion-multilingual-128M）' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: '支持 OpenAI 兼容 / Ollama API、纯 Rust 本地静态量化模型与零向量无缝降级；向量表按 model_id 隔离',
          })
        ),
        el(
          'div',
          { className: 'astr-panel-row' },
          el(
            'div',
            { className: 'astr-panel-meta' },
            el('div', { className: 'astr-panel-title', text: 'Embedding 模式' }),
            el('div', { className: 'astr-panel-hint', text: 'auto：优先 API -> 本地 potion -> 词法+图谱降级' })
          ),
          makeSelect(
            [
              { value: 'auto', label: 'auto（优先 API → 本地 potion → 降级）' },
              { value: 'api', label: 'api（仅 OpenAI / Ollama 兼容 API）' },
              { value: 'local', label: 'local（仅本地 potion-multilingual-128M）' },
              { value: 'none', label: 'none（零向量 · 纯词法+CJK2+图谱）' },
            ],
            state.form.embeddingMode,
            function (e) {
              state.form.embeddingMode = e.target.value;
              render();
            },
            { style: { width: 'auto', minWidth: '240px' } }
          )
        ),
        el(
          'div',
          { className: 'astr-panel-row astr-wrap', style: { gap: '8px' } },
          el('input', {
            className: 'astr-input',
            style: { flex: '1', minWidth: '220px' },
            placeholder: 'API Base URL (如 https://api.siliconflow.cn/v1 或 http://127.0.0.1:11434/v1)',
            value: state.form.embeddingApiBaseUrl,
            onInput: function (e) {
              state.form.embeddingApiBaseUrl = e.target.value;
            },
          }),
          el('input', {
            className: 'astr-input astr-input-wide',
            placeholder: 'Model (如 BAAI/bge-m3)',
            value: state.form.embeddingApiModel,
            onInput: function (e) {
              state.form.embeddingApiModel = e.target.value;
            },
          })
        ),
        el(
          'div',
          { className: 'astr-panel-row astr-wrap', style: { gap: '8px' } },
          el('input', {
            type: 'password',
            className: 'astr-input',
            style: { flex: '1', minWidth: '200px' },
            placeholder: state.form.clearEmbeddingApiKey
              ? '将在保存设置后清除已存 Key'
              : state.form.embeddingApiKeyConfigured
                ? '已配置 Key (' + (state.form.embeddingApiKeyPreview || 'env') + ')，留空保持不变'
                : 'API Key（或右侧填环境变量名）',
            value: state.form.embeddingApiKey,
            onInput: function (e) {
              state.form.embeddingApiKey = e.target.value;
              if (e.target.value.trim()) {
                state.form.clearEmbeddingApiKey = false;
              }
            },
          }),
          state.form.embeddingApiKeyConfigured && !state.form.clearEmbeddingApiKey
            ? el('button', {
                type: 'button',
                className: 'astr-btn astr-btn-sm',
                text: '清除已存 Key',
                onClick: function () {
                  state.form.clearEmbeddingApiKey = true;
                  state.form.embeddingApiKey = '';
                  setFeedback('warning', '已标记清除 API Key，点击「保存设置」后生效');
                  render();
                },
              })
            : null,
          el('input', {
            className: 'astr-input astr-input-wide',
            placeholder: 'API Key 环境变量名 (如 SILICONFLOW_API_KEY)',
            value: state.form.embeddingApiKeyEnv,
            onInput: function (e) {
              state.form.embeddingApiKeyEnv = e.target.value;
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            disabled: !state.config || !state.config.enabled,
            text: '测试 API 连通',
            onClick: async function () {
              try {
                state.embedTestResult = await safeApi('POST', '/embedding/test', {
                  apiBaseUrl: state.form.embeddingApiBaseUrl,
                  apiKey: state.form.embeddingApiKey,
                  apiKeyEnv: state.form.embeddingApiKeyEnv,
                  apiModel: state.form.embeddingApiModel,
                });
                setFeedback(
                  state.embedTestResult.ok ? 'success' : 'error',
                  state.embedTestResult.message
                );
              } catch (e) {
                setFeedback('error', ui.formatError(e));
              }
              render();
            },
          })
        ),
        renderLocalPotionCard(embStatus)
      ),
      el(
        'div',
        { className: 'astr-panel', style: { marginTop: '12px' } },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '巩固、常驻预算与召回门控参数' })
        ),
        renderSwitch('启用自动增量巩固', 'SessionStart、轮次阈值与 PreCompact 压缩前自动提取', 'autoExtract'),
        renderSwitch('纳入渠道（QQ / Telegram）会话', '允许从 channels 产生的长会话按游标增量沉淀记忆', 'includeChannelSessions'),
        renderSwitch('memory_save 后触发同步', '主动保存记忆后同步巩固本会话增量', 'autoExtractAfterSave'),
        renderSwitch('每轮实时自动召回注入', '在当前轮请求前执行 6 道防误注入门控并注入', 'injectProjectMemoriesPerTurn'),
        renderSwitch('同步导出只读 MEMORY.md', '写事务提交后单向渲染人类可读的 Markdown 视图', 'exportMarkdownView'),
        renderNumber('常驻画像总字符预算', 'Soul + 安全红线 + 画像 + 备忘 + 可查询目录预算（≥200）', 'profileBudgetChars', { min: 200 }),
        renderNumber('单轮自动召回上限条数', '克制模式推荐 3 条', 'autoRecallMaxItems', { min: 1 }),
        renderNumber('单轮自动召回字符预算', '克制模式推荐 500 字', 'autoRecallMaxChars', { min: 80 }),
        renderNumber('最低相关性阈值（0–1）', '低于此阈值将被门控拦截', 'minProjectMemoryScore', { min: 0, max: 1, step: '0.05' }),
        renderNumber('增量巩固轮次阈值', '活跃会话累计达到该轮数自动增量归档', 'consolidationTurnThreshold', { min: 1 }),
        renderNumber('最短触发召回长度（字符）', '低于此长度的短句跳过自动召回', 'minRecallQueryChars', { min: 0 }),
        renderNumber('情景记忆冷归档天数', '超过天数且无访问的低重要度经历自动归档', 'maxContextAgeDays', { min: 1 }),
        el(
          'div',
          { className: 'astr-panel-footer' },
          el('button', {
            type: 'button',
            className: 'astr-btn',
            text: '恢复默认',
            onClick: function () {
              state.form = formFromConfig({ enabled: state.form.enabled });
              setFeedback('warning', '已填入默认值，点击「保存设置」生效');
              render();
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-primary',
            disabled: state.busy,
            text: state.busy ? '保存中...' : '保存设置',
            onClick: function () {
              void handleSaveConfig();
            },
          })
        )
      )
    );
  }

  function renderExportTab() {
    if (!state.config || !state.config.enabled) return renderDisabledNotice();
    var policy = (state.config && state.config.serviceAccessPolicy) || [];

    return el(
      'div',
      null,
      el(
        'div',
        { className: 'astr-panel' },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '数据导出（Markdown / JSONL）' }),
          el('div', { className: 'astr-panel-head-desc', text: '导出当前作用域或全库权威数据用于备份、迁移或离线评测' })
        ),
        el(
          'div',
          { className: 'astr-panel-row astr-wrap', style: { gap: '8px' } },
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '导出当前作用域 Markdown',
            onClick: function () {
              void runAction(async function () {
                var r = await safeApi(
                  'GET',
                  '/export?format=markdown&namespace=' + encodeURIComponent(state.activeNamespace)
                );
                state.exportContent = (r && r.content) || '';
                render();
              }, '导出 Markdown 失败');
            },
          }),
          el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: '导出全库 JSONL',
            onClick: function () {
              void runAction(async function () {
                var r = await safeApi('GET', '/export?format=jsonl&namespace=all');
                state.exportContent = (r && r.content) || '';
                render();
              }, '导出 JSONL 失败');
            },
          }),
          state.exportContent
            ? el('button', {
                type: 'button',
                className: 'astr-btn astr-btn-sm',
                text: '复制导出内容',
                onClick: function () {
                  void astrcode.host.copyText(state.exportContent);
                  setFeedback('success', '已复制到剪贴板');
                  render();
                },
              })
            : null
        ),
        state.exportContent
          ? el('pre', {
              className: 'astr-mono',
              style: { padding: '12px', maxHeight: '320px', overflow: 'auto', fontSize: '12px' },
              text: state.exportContent,
            })
          : null
      ),
      el(
        'div',
        { className: 'astr-panel', style: { marginTop: '12px' } },
        el(
          'div',
          { className: 'astr-panel-head' },
          el('div', { className: 'astr-panel-head-title', text: '跨插件服务授权策略（memory.*@1）' }),
          el('div', {
            className: 'astr-panel-head-desc',
            text: '任何扩展默认独占 custom:<ext_id>:*；访问 owner / group:* / person:* 需显式匹配下方策略',
          })
        ),
        policy.map(function (rule) {
          return el(
            'div',
            { className: 'astr-panel-row' },
            el('span', { className: 'astr-mono', text: rule.extensionId + ' → ' + rule.namespacePattern }),
            el(
              'div',
              { className: 'astr-row', style: { gap: '6px' } },
              ui.badge(rule.allowRead ? '读:允许' : '读:拒绝', rule.allowRead ? 'success' : 'default'),
              ui.badge(rule.allowWrite ? '写:允许' : '写:拒绝', rule.allowWrite ? 'success' : 'default')
            )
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
    var feedbackSlot = el('div', { id: 'memory-feedback-slot' });
    if (state.feedback) {
      var alertEl = ui.alert(state.feedback);
      if (alertEl) feedbackSlot.appendChild(alertEl);
    }
    root.appendChild(feedbackSlot);

    var body =
      state.tab === 'overview'
        ? renderOverviewTab()
        : state.tab === 'records'
          ? renderRecordsTab()
          : state.tab === 'persona'
            ? renderPersonaTab()
            : state.tab === 'debug'
              ? renderDebugTab()
              : state.tab === 'settings'
                ? renderSettingsTab()
                : renderExportTab();
    if (body) root.appendChild(body);
  }

  void loadAllInitial();
})();
