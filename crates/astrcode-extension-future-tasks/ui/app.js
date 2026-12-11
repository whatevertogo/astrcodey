(function () {
  var astrcode = window.astrcode;
  var ui = astrcode.ui;
  var root = document.getElementById('app');

  var SCHEDULE_MODES = [
    { value: 'once', label: '一次性' },
    { value: 'interval', label: '按间隔重复' },
    { value: 'daily', label: '每天' },
    { value: 'weekly', label: '每周' },
    { value: 'monthly', label: '每月' },
    { value: 'cron', label: '自定义 Cron' },
  ];

  var INTERVAL_UNITS = [
    { value: 'minutes', label: '分钟' },
    { value: 'hours', label: '小时' },
    { value: 'days', label: '天' },
  ];

  var WEEKDAYS = [
    { value: 0, label: '周日' },
    { value: 1, label: '周一' },
    { value: 2, label: '周二' },
    { value: 3, label: '周三' },
    { value: 4, label: '周四' },
    { value: 5, label: '周五' },
    { value: 6, label: '周六' },
  ];

  var WEEKDAY_NAME_MAP = {
    sun: 0,
    mon: 1,
    tue: 2,
    wed: 3,
    thu: 4,
    fri: 5,
    sat: 6,
  };

  var CRON_PRESETS = [
    { label: '每 30 分钟', expr: '*/30 * * * *' },
    { label: '每小时', expr: '0 * * * *' },
    { label: '每天 09:00', expr: '0 9 * * *' },
    { label: '工作日 09:00', expr: '0 9 * * mon-fri' },
    { label: '每周一 09:00', expr: '0 9 * * mon' },
  ];

  var state = {
    loading: true,
    refreshing: false,
    activeTab: 'tasks',
    tasks: [],
    runs: [],
    systemTimezone: 'local',
    hostContext: { activeSessionId: null, workingDir: null, recentWorkingDirs: [] },
    search: '',
    workspaceFilter: '',
    statusFilter: 'all',
    openMenuTaskId: null,
    runningTaskIds: new Set(),
    togglingTaskIds: new Set(),
    modal: null, // null | { mode: 'create' | 'edit', taskId: string | null, saving: boolean, error: string | null, form: {...} }
    confirmDelete: null, // null | { task: Task, deleting: boolean }
    toast: null, // null | { kind: 'success' | 'error', message: string, actionLabel?: string, onAction?: fn }
  };

  var toastTimer = null;
  var pollTimer = null;
  var refreshInFlight = false;
  var POLL_INTERVAL_MS = 15000;
  var taskListContainer = null;

  function showToast(kind, message, actionLabel, onAction) {
    if (toastTimer) {
      window.clearTimeout(toastTimer);
      toastTimer = null;
    }
    state.toast = { kind: kind, message: message, actionLabel: actionLabel, onAction: onAction };
    renderToastOnly();
    toastTimer = window.setTimeout(function () {
      state.toast = null;
      renderToastOnly();
    }, 3400);
  }

  function svgIcon(pathD, size) {
    var ns = 'http://www.w3.org/2000/svg';
    var svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('width', String(size || 15));
    svg.setAttribute('height', String(size || 15));
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '2');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    var paths = Array.isArray(pathD) ? pathD : [pathD];
    for (var i = 0; i < paths.length; i += 1) {
      var p = document.createElementNS(ns, 'path');
      p.setAttribute('d', paths[i]);
      svg.appendChild(p);
    }
    return svg;
  }

  var ICONS = {
    clock: ['M12 6v6l4 2', 'M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0z'],
    folder: ['M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z'],
    search: ['M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16z', 'm21 21-4.3-4.3'],
    more: ['M12 12h.01', 'M19 12h.01', 'M5 12h.01'],
    plus: ['M5 12h14', 'M12 5v14'],
    refresh: ['M21 12a9 9 0 1 1-2.64-6.36', 'M21 3v6h-6'],
    edit: ['M12 20h9', 'M16.5 3.5a2.12 2.12 0 1 1 3 3L7 19l-4 1 1-4Z'],
    play: ['M6 4l14 8-14 8V4z'],
    trash: ['M3 6h18', 'M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6', 'M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2'],
    close: ['M18 6 6 18', 'm6 6 12 12'],
    external: ['M15 3h6v6', 'M10 14 21 3', 'M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6'],
  };

  function pad2(n) {
    return String(n).padStart(2, '0');
  }

  function effectiveTimezone(timezone) {
    var explicit = String(timezone || '').trim();
    if (explicit) return explicit;
    var hostTz = String(state.systemTimezone || '').trim();
    return hostTz && hostTz !== 'local' ? hostTz : '';
  }

  function formatDatetimeLocalInZone(date, timezone) {
    if (!(date instanceof Date) || Number.isNaN(date.getTime())) return '';
    var tz = effectiveTimezone(timezone);
    if (tz) {
      try {
        var parts = new Intl.DateTimeFormat('en-US', {
          timeZone: tz,
          year: 'numeric',
          month: '2-digit',
          day: '2-digit',
          hour: '2-digit',
          minute: '2-digit',
          hourCycle: 'h23',
        }).formatToParts(date);
        var map = {};
        for (var i = 0; i < parts.length; i += 1) {
          map[parts[i].type] = parts[i].value;
        }
        if (map.year && map.month && map.day && map.hour && map.minute) {
          var hour = map.hour === '24' ? '00' : map.hour;
          return map.year + '-' + map.month + '-' + map.day + 'T' + hour + ':' + map.minute;
        }
      } catch (_err) {
        // Fall back to browser local wall-clock when timezone is invalid or mid-edit.
      }
    }
    return (
      date.getFullYear() +
      '-' +
      pad2(date.getMonth() + 1) +
      '-' +
      pad2(date.getDate()) +
      'T' +
      pad2(date.getHours()) +
      ':' +
      pad2(date.getMinutes())
    );
  }

  function defaultOneTimeLocal(timezone) {
    var d = new Date(Date.now() + 60 * 60 * 1000);
    d.setMinutes(Math.ceil(d.getMinutes() / 5) * 5, 0, 0);
    return formatDatetimeLocalInZone(d, timezone);
  }

  function toDatetimeLocalValue(iso, timezone) {
    if (!iso) return '';
    return formatDatetimeLocalInZone(new Date(iso), timezone);
  }

  function formatTimestamp(iso, timezone) {
    if (!iso) return '—';
    var d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    var formatted = formatDatetimeLocalInZone(d, timezone);
    return formatted ? formatted.replace('T', ' ') : iso;
  }

  function formatShortTime(iso, timezone) {
    if (!iso) return '';
    var d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    var formatted = formatDatetimeLocalInZone(d, timezone);
    if (formatted && formatted.length >= 16) {
      return formatted.slice(5, 10) + ' ' + formatted.slice(11, 16);
    }
    return pad2(d.getMonth() + 1) + '-' + pad2(d.getDate()) + ' ' + pad2(d.getHours()) + ':' + pad2(d.getMinutes());
  }

  function parseTimeParts(value) {
    var match = /^(\d{2}):(\d{2})(?::\d{2})?$/.exec(value || '');
    if (!match) return null;
    var hour = Number(match[1]);
    var minute = Number(match[2]);
    if (hour < 0 || hour > 23 || minute < 0 || minute > 59) return null;
    return { hour: hour, minute: minute };
  }

  function parseSingleWeekday(raw) {
    var lower = String(raw || '').toLowerCase();
    if (Object.prototype.hasOwnProperty.call(WEEKDAY_NAME_MAP, lower)) {
      return WEEKDAY_NAME_MAP[lower];
    }
    if (/^[0-7]$/.test(lower)) {
      var n = Number(lower);
      return n === 7 ? 0 : n;
    }
    return null;
  }

  function weekdayLabel(n) {
    for (var i = 0; i < WEEKDAYS.length; i += 1) {
      if (WEEKDAYS[i].value === n) return WEEKDAYS[i].label;
    }
    return '周' + String(n);
  }

  function parseCronToVisual(cron) {
    var fallback = {
      mode: 'cron',
      cronExpr: cron || '0 9 * * *',
      intervalValue: 30,
      intervalUnit: 'minutes',
      dailyTime: '09:00',
      weeklyDay: 1,
      weeklyTime: '09:00',
      monthlyDay: 1,
      monthlyTime: '09:00',
    };
    var parts = String(cron || '').trim().split(/\s+/);
    if (parts.length !== 5) return fallback;

    var min = parts[0];
    var hour = parts[1];
    var dom = parts[2];
    var mon = parts[3];
    var dow = parts[4];

    var minStep = /^\*\/(\d+)$/.exec(min);
    if (minStep && hour === '*' && dom === '*' && mon === '*' && dow === '*') {
      return Object.assign({}, fallback, {
        mode: 'interval',
        intervalValue: Math.max(1, Number(minStep[1])),
        intervalUnit: 'minutes',
      });
    }

    var hourStep = /^\*\/(\d+)$/.exec(hour);
    if (min === '0' && hourStep && dom === '*' && mon === '*' && dow === '*') {
      return Object.assign({}, fallback, {
        mode: 'interval',
        intervalValue: Math.max(1, Number(hourStep[1])),
        intervalUnit: 'hours',
      });
    }
    if (min === '0' && hour === '*' && dom === '*' && mon === '*' && dow === '*') {
      return Object.assign({}, fallback, {
        mode: 'interval',
        intervalValue: 1,
        intervalUnit: 'hours',
      });
    }

    var dayStep = /^\*\/(\d+)$/.exec(dom);
    if (min === '0' && hour === '0' && dayStep && mon === '*' && dow === '*') {
      return Object.assign({}, fallback, {
        mode: 'interval',
        intervalValue: Math.max(1, Number(dayStep[1])),
        intervalUnit: 'days',
      });
    }

    if (/^\d{1,2}$/.test(min) && /^\d{1,2}$/.test(hour)) {
      var minNum = Number(min);
      var hourNum = Number(hour);
      if (minNum >= 0 && minNum <= 59 && hourNum >= 0 && hourNum <= 23) {
        var hhmm = pad2(hourNum) + ':' + pad2(minNum);
        if (dom === '*' && mon === '*' && dow === '*') {
          return Object.assign({}, fallback, { mode: 'daily', dailyTime: hhmm });
        }
        var parsedDow = parseSingleWeekday(dow);
        if (dom === '*' && mon === '*' && parsedDow !== null) {
          return Object.assign({}, fallback, {
            mode: 'weekly',
            weeklyDay: parsedDow,
            weeklyTime: hhmm,
          });
        }
        if (/^\d{1,2}$/.test(dom) && mon === '*' && dow === '*') {
          var domNum = Number(dom);
          if (domNum >= 1 && domNum <= 31) {
            return Object.assign({}, fallback, {
              mode: 'monthly',
              monthlyDay: domNum,
              monthlyTime: hhmm,
            });
          }
        }
      }
    }

    return fallback;
  }

  function offsetMinutesInZone(mins, timezone) {
    var d = new Date(Date.now() + mins * 60 * 1000);
    d.setSeconds(0, 0);
    return formatDatetimeLocalInZone(d, timezone);
  }

  function tomorrowNineInZone(timezone) {
    var today = formatDatetimeLocalInZone(new Date(), timezone);
    var match = /^(\d{4})-(\d{2})-(\d{2})/.exec(today);
    if (!match) {
      var fallback = new Date();
      fallback.setDate(fallback.getDate() + 1);
      fallback.setHours(9, 0, 0, 0);
      return formatDatetimeLocalInZone(fallback, '');
    }
    var nextDay = new Date(Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3]) + 1));
    return (
      nextDay.getUTCFullYear() +
      '-' +
      pad2(nextDay.getUTCMonth() + 1) +
      '-' +
      pad2(nextDay.getUTCDate()) +
      'T09:00'
    );
  }

  function describeCronHuman(cron) {
    var trimmed = String(cron || '').trim();
    if (!trimmed) return '未设置调度';
    var parts = trimmed.split(/\s+/);
    if (parts.length === 5 && /^\d{1,2}$/.test(parts[0]) && /^\d{1,2}$/.test(parts[1]) && parts[2] === '*' && parts[3] === '*') {
      var minNum = Number(parts[0]);
      var hourNum = Number(parts[1]);
      var dowLower = parts[4].toLowerCase();
      if (minNum >= 0 && minNum <= 59 && hourNum >= 0 && hourNum <= 23) {
        var hhmm = pad2(hourNum) + ':' + pad2(minNum);
        if (dowLower === '1-5' || dowLower === 'mon-fri') return '工作日 ' + hhmm;
        if (dowLower === '0,6' || dowLower === '6,0' || dowLower === 'sat,sun' || dowLower === 'sun,sat') {
          return '周末 ' + hhmm;
        }
      }
    }
    var parsed = parseCronToVisual(trimmed);
    if (parsed.mode === 'interval') {
      if (parsed.intervalUnit === 'minutes') return '每 ' + parsed.intervalValue + ' 分钟';
      if (parsed.intervalUnit === 'hours') {
        return parsed.intervalValue === 1 ? '每小时' : '每 ' + parsed.intervalValue + ' 小时';
      }
      return '每 ' + parsed.intervalValue + ' 天';
    }
    if (parsed.mode === 'daily') return '每天 ' + parsed.dailyTime;
    if (parsed.mode === 'weekly') return '每' + weekdayLabel(parsed.weeklyDay) + ' ' + parsed.weeklyTime;
    if (parsed.mode === 'monthly') return '每月 ' + parsed.monthlyDay + ' 日 ' + parsed.monthlyTime;
    return 'Cron · ' + trimmed;
  }

  function scheduleChipText(task) {
    if (task.runOnce) {
      var shortAt = formatShortTime(task.runAt, task.timezone);
      return shortAt ? '一次性 · ' + shortAt : '一次性任务';
    }
    return describeCronHuman(task.cronExpr);
  }

  function buildFormSchedule(form) {
    if (form.scheduleMode === 'once') {
      if (!form.runAt) {
        return { error: '请选择一次性任务的执行时间。' };
      }
      // Send naive civil wall-clock digits directly so the backend resolves them against
      // `form.timezone` (or the host `systemTimezone` when omitted) instead of browser local time.
      var tzLabel = effectiveTimezone(form.timezone) || state.systemTimezone || '系统时区';
      return {
        runOnce: true,
        runAt: form.runAt,
        cronExpr: null,
        preview: '一次性执行 · ' + form.runAt.replace('T', ' ') + ' (' + tzLabel + ')',
      };
    }

    var expr = '';
    if (form.scheduleMode === 'interval') {
      var rawInterval = String(form.intervalValue == null ? '' : form.intervalValue).trim();
      var maxVal = form.intervalUnit === 'minutes' ? 59 : form.intervalUnit === 'hours' ? 23 : 31;
      var unitLabel = form.intervalUnit === 'minutes' ? '分钟' : form.intervalUnit === 'hours' ? '小时' : '天';
      if (!/^\d+$/.test(rawInterval)) {
        return { error: '请输入有效的正整数间隔（1-' + maxVal + ' ' + unitLabel + '）。' };
      }
      var val = Number(rawInterval);
      if (val < 1 || val > maxVal) {
        return { error: '间隔' + unitLabel + '数必须在 1 到 ' + maxVal + ' 之间。' };
      }
      if (form.intervalUnit === 'minutes') {
        expr = '*/' + val + ' * * * *';
      } else if (form.intervalUnit === 'hours') {
        expr = val === 1 ? '0 * * * *' : '0 */' + val + ' * * *';
      } else {
        expr = '0 0 */' + val + ' * *';
      }
    } else if (form.scheduleMode === 'daily') {
      var dt = parseTimeParts(form.dailyTime);
      if (!dt) return { error: '请输入有效的每日执行时间 (HH:MM)。' };
      expr = dt.minute + ' ' + dt.hour + ' * * *';
    } else if (form.scheduleMode === 'weekly') {
      var wt = parseTimeParts(form.weeklyTime);
      if (!wt) return { error: '请输入有效的每周执行时间 (HH:MM)。' };
      var wd = Number(form.weeklyDay);
      if (!Number.isInteger(wd) || wd < 0 || wd > 6) {
        return { error: '请选择有效的星期（周日到周六）。' };
      }
      expr = wt.minute + ' ' + wt.hour + ' * * ' + wd;
    } else if (form.scheduleMode === 'monthly') {
      var mt = parseTimeParts(form.monthlyTime);
      if (!mt) return { error: '请输入有效的每月执行时间 (HH:MM)。' };
      var rawDay = String(form.monthlyDay == null ? '' : form.monthlyDay).trim();
      if (!/^\d+$/.test(rawDay)) {
        return { error: '请输入有效的每月执行日（1 到 31 之间的整数）。' };
      }
      var md = Number(rawDay);
      if (md < 1 || md > 31) {
        return { error: '每月执行日必须在 1 到 31 之间。' };
      }
      expr = mt.minute + ' ' + mt.hour + ' ' + md + ' * *';
    } else {
      expr = String(form.cronExpr || '').trim();
      if (!expr) return { error: '请输入 5 段 Cron 表达式，例如 0 9 * * mon-fri。' };
    }

    return {
      runOnce: false,
      runAt: null,
      cronExpr: expr,
      preview: describeCronHuman(expr),
    };
  }

  function workspaceBasename(dir) {
    if (!dir) return '未设置目录';
    var cleaned = String(dir).replace(/[\\/]+$/, '');
    var parts = cleaned.split(/[\\/]/);
    return parts[parts.length - 1] || cleaned;
  }

  function allKnownWorkspaces() {
    var set = new Set();
    var list = [];
    function add(dir) {
      var v = String(dir || '').trim();
      if (v && !set.has(v)) {
        set.add(v);
        list.push(v);
      }
    }
    if (state.hostContext) {
      add(state.hostContext.workingDir);
      var recent = state.hostContext.recentWorkingDirs || [];
      for (var i = 0; i < recent.length; i += 1) add(recent[i]);
    }
    for (var j = 0; j < state.tasks.length; j += 1) {
      add(state.tasks[j].workingDir);
    }
    return list;
  }

  function filteredTasks() {
    var query = state.search.trim().toLowerCase();
    return state.tasks.filter(function (task) {
      if (state.workspaceFilter && task.workingDir !== state.workspaceFilter) {
        return false;
      }
      if (state.statusFilter === 'enabled' && !task.enabled) return false;
      if (state.statusFilter === 'paused' && task.enabled) return false;
      if (state.statusFilter === 'once' && !task.runOnce) return false;
      if (state.statusFilter === 'recurring' && task.runOnce) return false;
      if (!query) return true;
      var haystack = [task.name, task.prompt, task.workingDir, task.cronExpr || '', task.id]
        .join(' ')
        .toLowerCase();
      return haystack.indexOf(query) !== -1;
    });
  }

  function nextRunSummary(task) {
    if (task.enabled && task.nextRunAt) {
      return (task.runOnce ? '将于 ' : '下次执行：') + formatTimestamp(task.nextRunAt, task.timezone);
    }
    if (task.runOnce && task.lastRunAt && !task.enabled) {
      return '已于 ' + formatTimestamp(task.lastRunAt, task.timezone) + ' 触发';
    }
    if (!task.enabled) {
      return '已暂停';
    }
    return '待调度';
  }

  function runStatusLabel(status) {
    if (status === 'completed') return '已完成';
    if (status === 'failed') return '失败';
    if (status === 'running') return '运行中';
    if (status === 'cancelled') return '已取消';
    return status || '';
  }

  function runStatusBadgeVariant(status) {
    if (status === 'completed') return 'success';
    if (status === 'failed') return 'danger';
    if (status === 'cancelled') return 'warning';
    return 'accent';
  }

  function lastRunTooltip(task) {
    var parts = [];
    if (task.lastRunAt) {
      var statusText =
        task.lastStatus === 'completed'
          ? '成功'
          : task.lastStatus === 'failed'
            ? '失败'
            : task.lastStatus === 'running'
              ? '运行中'
              : task.lastStatus === 'cancelled'
                ? '已取消'
                : task.lastStatus || '';
      parts.push('上次执行：' + formatTimestamp(task.lastRunAt, task.timezone) + (statusText ? '（' + statusText + '）' : ''));
    } else {
      parts.push('尚未执行过');
    }
    if (task.lastError) {
      parts.push('最近错误：' + task.lastError);
    }
    if (task.timezone) {
      parts.push('时区：' + task.timezone);
    }
    return parts.join('\n');
  }

  async function loadHostContext() {
    if (!astrcode.host || typeof astrcode.host.getContext !== 'function') return;
    try {
      var ctx = await astrcode.host.getContext();
      if (ctx && typeof ctx === 'object') {
        state.hostContext = {
          activeSessionId: ctx.activeSessionId || null,
          workingDir: ctx.workingDir || null,
          recentWorkingDirs: Array.isArray(ctx.recentWorkingDirs) ? ctx.recentWorkingDirs : [],
        };
      }
    } catch (_err) {
      // Host bridge context is optional; manual workspace entry always works.
    }
  }

  async function refresh(silent, options) {
    if (refreshInFlight && silent) return;
    refreshInFlight = true;
    var quietOnError = Boolean(options && options.quietOnError);
    if (!silent) state.refreshing = true;
    try {
      var data = await astrcode.api('GET', '/overview');
      state.tasks = Array.isArray(data && data.tasks) ? data.tasks : [];
      state.runs = Array.isArray(data && data.runs) ? data.runs : [];
      if (data && data.systemTimezone) {
        state.systemTimezone = data.systemTimezone;
      }
    } catch (err) {
      if (!quietOnError) {
        showToast('error', '加载失败：' + ui.formatError(err));
      }
    } finally {
      refreshInFlight = false;
      state.loading = false;
      state.refreshing = false;
      var activeEl = document.activeElement;
      var isEditingFilter = Boolean(
        activeEl && activeEl.classList && activeEl.classList.contains('ft-search-input')
      );
      if ((state.modal || state.confirmDelete || state.openMenuTaskId || isEditingFilter) && silent) {
        renderTaskListOnly();
      } else {
        render();
      }
    }
  }

  function openCreateModal() {
    var knownDirs = allKnownWorkspaces();
    state.openMenuTaskId = null;
    state.modal = {
      mode: 'create',
      taskId: null,
      saving: false,
      error: null,
      form: {
        name: '',
        prompt: '',
        scheduleMode: 'daily',
        runAt: defaultOneTimeLocal(),
        intervalValue: 30,
        intervalUnit: 'minutes',
        dailyTime: '09:00',
        weeklyDay: 1,
        weeklyTime: '09:00',
        monthlyDay: 1,
        monthlyTime: '09:00',
        cronExpr: '0 9 * * mon-fri',
        workingDir: (state.hostContext && state.hostContext.workingDir) || knownDirs[0] || '',
        timezone: '',
        modelPreference: '',
        enabled: true,
      },
    };
    render();
  }

  function openEditModal(task) {
    var visual = task.runOnce
      ? {
          mode: 'once',
          cronExpr: '0 9 * * *',
          intervalValue: 30,
          intervalUnit: 'minutes',
          dailyTime: '09:00',
          weeklyDay: 1,
          weeklyTime: '09:00',
          monthlyDay: 1,
          monthlyTime: '09:00',
        }
      : parseCronToVisual(task.cronExpr || '');

    state.openMenuTaskId = null;
    state.modal = {
      mode: 'edit',
      taskId: task.id,
      saving: false,
      error: null,
      form: {
        name: task.name || '',
        prompt: task.prompt || '',
        scheduleMode: visual.mode,
        runAt: toDatetimeLocalValue(task.runAt, task.timezone) || defaultOneTimeLocal(task.timezone),
        intervalValue: visual.intervalValue,
        intervalUnit: visual.intervalUnit,
        dailyTime: visual.dailyTime,
        weeklyDay: visual.weeklyDay,
        weeklyTime: visual.weeklyTime,
        monthlyDay: visual.monthlyDay,
        monthlyTime: visual.monthlyTime,
        cronExpr: visual.cronExpr,
        workingDir: task.workingDir || '',
        timezone: task.timezone || '',
        modelPreference: task.modelPreference || '',
        enabled: Boolean(task.enabled),
      },
    };
    render();
  }

  async function submitModal() {
    if (!state.modal || state.modal.saving) return;
    var form = state.modal.form;
    var name = String(form.name || '').trim();
    var prompt = String(form.prompt || '').trim();
    var workingDir = String(form.workingDir || '').trim();
    if (!name) {
      state.modal.error = '请填写任务名称。';
      render();
      return;
    }
    if (!prompt) {
      state.modal.error = '请填写执行指令（Prompt）。';
      render();
      return;
    }
    if (!workingDir) {
      state.modal.error = '请填写或选择项目工作区目录。';
      render();
      return;
    }

    var built = buildFormSchedule(form);
    if (built.error) {
      state.modal.error = built.error;
      render();
      return;
    }

    var payload = {
      name: name,
      prompt: prompt,
      workingDir: workingDir,
      runOnce: built.runOnce,
      cronExpr: built.cronExpr,
      runAt: built.runAt,
      timezone: String(form.timezone || '').trim() || null,
      modelPreference: String(form.modelPreference || '').trim() || null,
      enabled: Boolean(form.enabled),
    };

    state.modal.saving = true;
    state.modal.error = null;
    render();

    try {
      if (state.modal.mode === 'edit' && state.modal.taskId) {
        await astrcode.api('PATCH', '/tasks/' + encodeURIComponent(state.modal.taskId), payload);
        state.modal = null;
        showToast('success', '已保存未来任务修改');
      } else {
        await astrcode.api('POST', '/tasks', payload);
        state.modal = null;
        showToast('success', '已创建未来任务');
      }
      await refresh(true);
    } catch (err) {
      if (state.modal) {
        state.modal.saving = false;
        state.modal.error = ui.formatError(err);
      }
      render();
    }
  }

  async function toggleTask(task, nextEnabled) {
    if (state.togglingTaskIds.has(task.id)) return;
    state.togglingTaskIds.add(task.id);
    renderTaskListOnly();
    try {
      await astrcode.api('PATCH', '/tasks/' + encodeURIComponent(task.id), {
        enabled: nextEnabled,
      });
      showToast('success', nextEnabled ? '已启用「' + task.name + '」' : '已暂停「' + task.name + '」');
    } catch (err) {
      showToast('error', '切换状态失败：' + ui.formatError(err));
    } finally {
      state.togglingTaskIds.delete(task.id);
      await refresh(true);
    }
  }

  async function runTaskNow(task) {
    if (state.runningTaskIds.has(task.id)) return;
    state.openMenuTaskId = null;
    state.runningTaskIds.add(task.id);
    renderTaskListOnly();
    try {
      await astrcode.api('POST', '/tasks/' + encodeURIComponent(task.id) + '/run');
      showToast('success', '已触发「' + task.name + '」', '查看记录', function () {
        state.activeTab = 'runs';
        render();
      });
      await refresh(true);
      window.setTimeout(function () {
        refresh(true);
      }, 2200);
    } catch (err) {
      showToast('error', '触发执行失败：' + ui.formatError(err));
    } finally {
      state.runningTaskIds.delete(task.id);
      renderTaskListOnly();
    }
  }

  async function confirmDeleteTask() {
    if (!state.confirmDelete || state.confirmDelete.deleting) return;
    var task = state.confirmDelete.task;
    state.confirmDelete.deleting = true;
    render();
    try {
      await astrcode.api('DELETE', '/tasks/' + encodeURIComponent(task.id));
      state.confirmDelete = null;
      showToast('success', '已删除「' + task.name + '」');
      await refresh(true);
    } catch (err) {
      state.confirmDelete = null;
      showToast('error', '删除失败：' + ui.formatError(err));
      render();
    }
  }

  function renderTaskCard(task) {
    var isRunning = state.runningTaskIds.has(task.id) || task.lastStatus === 'running';
    var isToggling = state.togglingTaskIds.has(task.id);
    var isMenuOpen = state.openMenuTaskId === task.id;

    var scheduleBadge = ui.badge(scheduleChipText(task), task.runOnce ? 'warning' : 'accent');
    var statusBadge = null;
    if (isRunning) {
      statusBadge = ui.badge('执行中', 'accent', true, true);
    } else if (task.lastStatus === 'failed') {
      statusBadge = ui.badge('上次失败', 'danger');
    } else if (task.lastStatus === 'cancelled') {
      statusBadge = ui.badge('上次取消', 'warning');
    }

    var menuBtn = ui.el(
      'button',
      {
        type: 'button',
        className: 'ft-icon-btn',
        title: '更多操作',
        ariaLabel: '更多操作',
        onClick: function (ev) {
          ev.stopPropagation();
          state.openMenuTaskId = isMenuOpen ? null : task.id;
          renderTaskListOnly();
        },
      },
      svgIcon(ICONS.more, 16)
    );

    var popover = isMenuOpen
      ? ui.el(
          'div',
          {
            className: 'ft-popover',
            onClick: function (ev) {
              ev.stopPropagation();
            },
          },
          ui.el(
            'button',
            {
              type: 'button',
              className: 'ft-popover-item',
              onClick: function () {
                openEditModal(task);
              },
            },
            svgIcon(ICONS.edit, 14),
            '编辑任务'
          ),
          ui.el(
            'button',
            {
              type: 'button',
              className: 'ft-popover-item',
              disabled: state.runningTaskIds.has(task.id),
              onClick: function () {
                runTaskNow(task);
              },
            },
            svgIcon(ICONS.play, 14),
            state.runningTaskIds.has(task.id) ? '正在触发…' : '立即执行'
          ),
          ui.el(
            'button',
            {
              type: 'button',
              className: 'ft-popover-item ft-popover-item-danger',
              onClick: function () {
                state.openMenuTaskId = null;
                state.confirmDelete = { task: task, deleting: false };
                render();
              },
            },
            svgIcon(ICONS.trash, 14),
            '删除任务'
          )
        )
      : null;

    var toggleSwitch = ui.switch(
      task.enabled,
      function (checked) {
        toggleTask(task, checked);
      },
      isToggling,
      task.enabled ? '暂停任务' : '启用任务'
    );
    toggleSwitch.addEventListener('click', function (ev) {
      ev.stopPropagation();
    });

    var metaItems = [
      ui.el(
        'span',
        { className: 'ft-meta-item', title: task.workingDir },
        svgIcon(ICONS.folder, 13),
        ui.el('span', { className: 'ft-meta-text', text: workspaceBasename(task.workingDir) })
      ),
      ui.el(
        'span',
        { className: 'ft-meta-item', title: lastRunTooltip(task) },
        svgIcon(ICONS.clock, 13),
        ui.el('span', { className: 'ft-meta-text', text: nextRunSummary(task) })
      ),
    ];
    if (task.modelPreference) {
      metaItems.push(ui.badge(task.modelPreference, 'neutral'));
    }

    return ui.el(
      'div',
      {
        className: 'ft-task-card',
        'data-enabled': task.enabled ? 'true' : 'false',
        onClick: function () {
          openEditModal(task);
        },
      },
      ui.el(
        'div',
        { className: 'ft-task-body' },
        ui.el(
          'div',
          { className: 'ft-task-title-row' },
          ui.el('span', { className: 'ft-task-title', text: task.name }),
          scheduleBadge,
          statusBadge
        ),
        ui.el('div', { className: 'ft-task-desc', text: task.prompt }),
        ui.el('div', { className: 'ft-task-meta' }, metaItems)
      ),
      ui.el(
        'div',
        {
          className: 'ft-task-controls',
          onClick: function (ev) {
            ev.stopPropagation();
          },
        },
        ui.el('div', { className: 'ft-menu-wrap' }, menuBtn, popover),
        toggleSwitch
      )
    );
  }

  function buildTaskListNode() {
    if (!state.tasks.length) {
      return ui.el(
        'div',
        { className: 'ft-empty' },
        ui.el('div', { className: 'ft-empty-icon' }, svgIcon(ICONS.clock, 22)),
        ui.el('h3', { className: 'ft-empty-title', text: '还没有未来任务' }),
        ui.el('p', {
          className: 'ft-empty-desc',
          text: '创建定时或一次性任务后，AstrCode 会在指定时间自动拉起新会话执行指令；也可以直接在对话里让 Agent 帮你安排任务。',
        }),
        ui.el(
          'button',
          {
            type: 'button',
            className: 'astr-btn astr-btn-primary',
            onClick: openCreateModal,
          },
          svgIcon(ICONS.plus, 14),
          '新建任务'
        )
      );
    }

    var items = filteredTasks();
    if (!items.length) {
      return ui.el(
        'div',
        { className: 'ft-empty' },
        ui.el('div', { className: 'ft-empty-icon' }, svgIcon(ICONS.search, 22)),
        ui.el('h3', { className: 'ft-empty-title', text: '没有匹配的任务' }),
        ui.el('p', { className: 'ft-empty-desc', text: '尝试调整搜索关键词或筛选条件。' }),
        ui.el(
          'button',
          {
            type: 'button',
            className: 'astr-btn',
            onClick: function () {
              state.search = '';
              state.workspaceFilter = '';
              state.statusFilter = 'all';
              render();
            },
          },
          '清除筛选'
        )
      );
    }

    return ui.el('div', { className: 'ft-task-list' }, items.map(renderTaskCard));
  }

  function renderTaskListOnly() {
    if (!taskListContainer) return;
    taskListContainer.innerHTML = '';
    taskListContainer.appendChild(buildTaskListNode());
  }

  function renderTasksTab() {
    var knownDirs = allKnownWorkspaces();

    var searchInput = ui.el('input', {
      className: 'astr-input ft-search-input',
      type: 'text',
      value: state.search,
      placeholder: '搜索任务名称、指令或工作区目录…',
      onInput: function (ev) {
        state.search = ev.target.value;
        clearBtn.style.display = state.search ? 'inline-flex' : 'none';
        renderTaskListOnly();
      },
    });

    var clearBtn = ui.el(
      'button',
      {
        type: 'button',
        className: 'ft-search-clear',
        title: '清除搜索',
        ariaLabel: '清除搜索',
        style: { display: state.search ? 'inline-flex' : 'none' },
        onClick: function () {
          state.search = '';
          searchInput.value = '';
          clearBtn.style.display = 'none';
          renderTaskListOnly();
          searchInput.focus();
        },
      },
      '×'
    );

    var workspaceSelect = document.createElement('select');
    workspaceSelect.className = 'astr-select';
    var allOpt = document.createElement('option');
    allOpt.value = '';
    allOpt.textContent = '全部工作区';
    workspaceSelect.appendChild(allOpt);
    for (var i = 0; i < knownDirs.length; i += 1) {
      var opt = document.createElement('option');
      opt.value = knownDirs[i];
      opt.textContent = workspaceBasename(knownDirs[i]) + ' (' + knownDirs[i] + ')';
      workspaceSelect.appendChild(opt);
    }
    workspaceSelect.value = state.workspaceFilter;
    workspaceSelect.addEventListener('change', function (ev) {
      state.workspaceFilter = ev.target.value;
      renderTaskListOnly();
    });

    var statusSelect = document.createElement('select');
    statusSelect.className = 'astr-select';
    var statusOpts = [
      { value: 'all', label: '全部状态' },
      { value: 'enabled', label: '仅启用' },
      { value: 'paused', label: '已暂停' },
      { value: 'once', label: '一次性任务' },
      { value: 'recurring', label: '周期任务' },
    ];
    for (var j = 0; j < statusOpts.length; j += 1) {
      var sOpt = document.createElement('option');
      sOpt.value = statusOpts[j].value;
      sOpt.textContent = statusOpts[j].label;
      statusSelect.appendChild(sOpt);
    }
    statusSelect.value = state.statusFilter;
    statusSelect.addEventListener('change', function (ev) {
      state.statusFilter = ev.target.value;
      renderTaskListOnly();
    });

    var filterBar = state.tasks.length
      ? ui.el(
          'div',
          { className: 'ft-filter-bar' },
          ui.el(
            'div',
            { className: 'ft-search-wrap' },
            ui.el('span', { className: 'ft-search-icon' }, svgIcon(ICONS.search, 15)),
            searchInput,
            clearBtn
          ),
          workspaceSelect,
          statusSelect
        )
      : null;

    taskListContainer = ui.el('div', null, buildTaskListNode());

    return ui.el('section', { className: 'ft-surface' }, filterBar, taskListContainer);
  }

  function renderRunsTab() {
    taskListContainer = null;
    if (!state.runs.length) {
      return ui.el(
        'section',
        { className: 'ft-surface' },
        ui.el(
          'div',
          { className: 'ft-empty' },
          ui.el('div', { className: 'ft-empty-icon' }, svgIcon(ICONS.clock, 22)),
          ui.el('h3', { className: 'ft-empty-title', text: '暂无执行记录' }),
          ui.el('p', {
            className: 'ft-empty-desc',
            text: '任务到期触发或点击「立即执行」后，执行状态与对应会话将显示在这里。',
          })
        )
      );
    }

    var cards = state.runs.map(function (run) {
      var badgeVariant = runStatusBadgeVariant(run.status);
      var statusLabel = runStatusLabel(run.status);
      var triggerLabel = run.trigger === 'manual' ? '手动触发' : '定时触发';

      var openBtn = run.sessionId
        ? ui.el(
            'button',
            {
              type: 'button',
              className: 'astr-btn astr-btn-sm',
              onClick: function () {
                astrcode.host.openSession(run.sessionId);
              },
            },
            svgIcon(ICONS.external, 13),
            '打开会话'
          )
        : ui.el('span', {
            className: 'astr-muted',
            text: run.status === 'running' ? '正在创建会话…' : '无关联会话',
          });

      return ui.el(
        'div',
        { className: 'ft-run-card' },
        ui.el(
          'div',
          { className: 'ft-run-body' },
          ui.el(
            'div',
            { className: 'ft-task-title-row' },
            ui.el('span', { className: 'ft-task-title', text: run.taskName }),
            ui.badge(statusLabel, badgeVariant, run.status === 'running', run.status === 'running'),
            ui.badge(triggerLabel, 'neutral')
          ),
          ui.el(
            'div',
            { className: 'ft-task-meta' },
            ui.el('span', { text: '开始：' + formatTimestamp(run.startedAt) }),
            run.finishedAt ? ui.el('span', { text: '结束：' + formatTimestamp(run.finishedAt) }) : null
          ),
          run.error ? ui.el('div', { className: 'ft-run-error', text: run.error }) : null
        ),
        ui.el('div', { className: 'ft-task-controls' }, openBtn)
      );
    });

    return ui.el('section', { className: 'ft-surface' }, ui.el('div', { className: 'ft-task-list' }, cards));
  }

  function updateSchedulePreview(form, previewEl) {
    var built = buildFormSchedule(form);
    previewEl.innerHTML = '';
    if (built.error) {
      previewEl.appendChild(ui.el('span', { style: { color: 'var(--danger)' }, text: built.error }));
    } else {
      previewEl.appendChild(ui.el('span', { text: built.preview }));
      if (built.cronExpr) {
        previewEl.appendChild(ui.el('span', { className: 'astr-mono astr-muted', text: built.cronExpr }));
      }
    }
  }

  function renderScheduleEditor(form, updatePreview) {

    var modeSelect = document.createElement('select');
    modeSelect.className = 'astr-select';
    for (var i = 0; i < SCHEDULE_MODES.length; i += 1) {
      var opt = document.createElement('option');
      opt.value = SCHEDULE_MODES[i].value;
      opt.textContent = SCHEDULE_MODES[i].label;
      modeSelect.appendChild(opt);
    }
    modeSelect.value = form.scheduleMode;
    modeSelect.addEventListener('change', function (ev) {
      form.scheduleMode = ev.target.value;
      render();
    });

    var detailNode = null;
    if (form.scheduleMode === 'once') {
      var dtInput = ui.el('input', {
        className: 'astr-input',
        type: 'datetime-local',
        value: form.runAt,
        onInput: function (ev) {
          form.runAt = ev.target.value;
          updatePreview();
        },
      });
      var quickChips = ui.el(
        'div',
        { className: 'ft-chips', style: { marginTop: '6px' } },
        [
          { label: '10 分钟后', get: function () { return offsetMinutesInZone(10, form.timezone); } },
          { label: '1 小时后', get: function () { return offsetMinutesInZone(60, form.timezone); } },
          { label: '明天 09:00', get: function () { return tomorrowNineInZone(form.timezone); } },
        ].map(function (quick) {
          return ui.el('button', {
            type: 'button',
            className: 'ft-chip',
            text: quick.label,
            onClick: function () {
              form.runAt = quick.get();
              dtInput.value = form.runAt;
              updatePreview();
            },
          });
        })
      );
      detailNode = ui.el('div', null, dtInput, quickChips);
    } else if (form.scheduleMode === 'interval') {
      var maxForUnit = function (unit) {
        return unit === 'minutes' ? 59 : unit === 'hours' ? 23 : 31;
      };
      var numInput = ui.el('input', {
        className: 'astr-input',
        type: 'number',
        min: '1',
        max: String(maxForUnit(form.intervalUnit)),
        value: String(form.intervalValue),
        onInput: function (ev) {
          form.intervalValue = ev.target.value;
          updatePreview();
        },
      });
      var unitSelect = document.createElement('select');
      unitSelect.className = 'astr-select';
      for (var u = 0; u < INTERVAL_UNITS.length; u += 1) {
        var uOpt = document.createElement('option');
        uOpt.value = INTERVAL_UNITS[u].value;
        uOpt.textContent = INTERVAL_UNITS[u].label;
        unitSelect.appendChild(uOpt);
      }
      unitSelect.value = form.intervalUnit;
      unitSelect.addEventListener('change', function (ev) {
        form.intervalUnit = ev.target.value;
        numInput.max = String(maxForUnit(form.intervalUnit));
        updatePreview();
      });
      detailNode = ui.el('div', { className: 'ft-inline-2' }, numInput, unitSelect);
    } else if (form.scheduleMode === 'daily') {
      detailNode = ui.el('input', {
        className: 'astr-input',
        type: 'time',
        value: form.dailyTime,
        onInput: function (ev) {
          form.dailyTime = ev.target.value;
          updatePreview();
        },
      });
    } else if (form.scheduleMode === 'weekly') {
      var wdSelect = document.createElement('select');
      wdSelect.className = 'astr-select';
      for (var w = 0; w < WEEKDAYS.length; w += 1) {
        var wOpt = document.createElement('option');
        wOpt.value = String(WEEKDAYS[w].value);
        wOpt.textContent = WEEKDAYS[w].label;
        wdSelect.appendChild(wOpt);
      }
      wdSelect.value = String(form.weeklyDay);
      wdSelect.addEventListener('change', function (ev) {
        form.weeklyDay = Number(ev.target.value);
        updatePreview();
      });
      var wtInput = ui.el('input', {
        className: 'astr-input',
        type: 'time',
        value: form.weeklyTime,
        onInput: function (ev) {
          form.weeklyTime = ev.target.value;
          updatePreview();
        },
      });
      detailNode = ui.el('div', { className: 'ft-inline-2' }, wdSelect, wtInput);
    } else if (form.scheduleMode === 'monthly') {
      var mdInput = ui.el('input', {
        className: 'astr-input',
        type: 'number',
        min: '1',
        max: '31',
        value: String(form.monthlyDay),
        placeholder: '每月几号 (1-31)',
        onInput: function (ev) {
          form.monthlyDay = ev.target.value;
          updatePreview();
        },
      });
      var mtInput = ui.el('input', {
        className: 'astr-input',
        type: 'time',
        value: form.monthlyTime,
        onInput: function (ev) {
          form.monthlyTime = ev.target.value;
          updatePreview();
        },
      });
      detailNode = ui.el('div', { className: 'ft-inline-2' }, mdInput, mtInput);
    } else {
      var cronInput = ui.el('input', {
        className: 'astr-input astr-mono',
        type: 'text',
        value: form.cronExpr,
        placeholder: '分 时 日 月 周，例如 0 9 * * mon-fri',
        onInput: function (ev) {
          form.cronExpr = ev.target.value;
          updatePreview();
        },
      });
      var presetChips = ui.el(
        'div',
        { className: 'ft-chips', style: { marginTop: '6px' } },
        CRON_PRESETS.map(function (preset) {
          return ui.el('button', {
            type: 'button',
            className: 'ft-chip',
            text: preset.label,
            onClick: function () {
              form.cronExpr = preset.expr;
              cronInput.value = preset.expr;
              updatePreview();
            },
          });
        })
      );
      detailNode = ui.el('div', null, cronInput, presetChips);
    }

    updatePreview();
    return ui.el('div', { className: 'ft-schedule-grid' }, modeSelect, detailNode);
  }

  function renderModal() {
    if (!state.modal) return null;
    var modal = state.modal;
    var form = modal.form;
    var knownDirs = allKnownWorkspaces();
    var previewEl = ui.el('div', { className: 'ft-schedule-preview' });
    var updatePreview = function () {
      updateSchedulePreview(form, previewEl);
    };

    var nameInput = ui.el('input', {
      className: 'astr-input',
      type: 'text',
      value: form.name,
      placeholder: '例如：每日依赖与 CI 巡检',
      onInput: function (ev) {
        form.name = ev.target.value;
      },
    });

    var promptTextarea = document.createElement('textarea');
    promptTextarea.className = 'ft-textarea';
    promptTextarea.rows = 4;
    promptTextarea.value = form.prompt;
    promptTextarea.placeholder = '到点后将自动创建会话并提交此指令给 Agent 执行…';
    promptTextarea.addEventListener('input', function (ev) {
      form.prompt = ev.target.value;
    });

    var workingDirInput = ui.el('input', {
      className: 'astr-input astr-mono',
      type: 'text',
      value: form.workingDir,
      placeholder: '例如：E:\\my-project 或 /workspace/repo',
      onInput: function (ev) {
        form.workingDir = ev.target.value;
      },
    });
    workingDirInput.setAttribute('list', 'ft-workspace-datalist');

    var datalist = document.createElement('datalist');
    datalist.id = 'ft-workspace-datalist';
    for (var i = 0; i < knownDirs.length; i += 1) {
      var dlOpt = document.createElement('option');
      dlOpt.value = knownDirs[i];
      datalist.appendChild(dlOpt);
    }

    var workspaceChips = knownDirs.length
      ? ui.el(
          'div',
          { className: 'ft-chips' },
          knownDirs.slice(0, 6).map(function (dir) {
            return ui.el('button', {
              type: 'button',
              className: 'ft-chip',
              title: dir,
              text: workspaceBasename(dir),
              onClick: function () {
                form.workingDir = dir;
                workingDirInput.value = dir;
              },
            });
          })
        )
      : null;

    var tzInput = ui.el('input', {
      className: 'astr-input',
      type: 'text',
      value: form.timezone,
      placeholder: '默认：' + state.systemTimezone,
      onInput: function (ev) {
        form.timezone = ev.target.value;
        if (form.scheduleMode === 'once') {
          updatePreview();
        }
      },
    });

    var modelInput = ui.el('input', {
      className: 'astr-input',
      type: 'text',
      value: form.modelPreference,
      placeholder: '留空使用默认模型',
      onInput: function (ev) {
        form.modelPreference = ev.target.value;
      },
    });

    var enabledSwitch = ui.switch(
      form.enabled,
      function (checked) {
        form.enabled = checked;
        render();
      },
      false,
      '启用此任务'
    );

    return ui.el(
      'div',
      {
        className: 'ft-modal-backdrop',
        onClick: function (ev) {
          if (ev.target === ev.currentTarget && !modal.saving) {
            state.modal = null;
            render();
          }
        },
      },
      ui.el(
        'div',
        { className: 'ft-modal', role: 'dialog', 'aria-modal': 'true' },
        ui.el(
          'div',
          { className: 'ft-modal-header' },
          ui.el('h2', {
            className: 'ft-modal-title',
            text: modal.mode === 'edit' ? '编辑未来任务' : '新建未来任务',
          }),
          ui.el(
            'button',
            {
              type: 'button',
              className: 'ft-icon-btn',
              disabled: modal.saving,
              ariaLabel: '关闭',
              onClick: function () {
                state.modal = null;
                render();
              },
            },
            svgIcon(ICONS.close, 16)
          )
        ),
        ui.el(
          'div',
          { className: 'ft-modal-body' },
          modal.error ? ui.alert({ kind: 'error', message: modal.error }) : null,
          ui.el(
            'div',
            { className: 'astr-field' },
            ui.el('label', { className: 'astr-label', text: '任务名称 *' }),
            nameInput
          ),
          ui.el(
            'div',
            { className: 'astr-field' },
            ui.el('label', { className: 'astr-label', text: '执行指令 (Prompt) *' }),
            promptTextarea
          ),
          ui.el(
            'div',
            { className: 'astr-field' },
            ui.el('label', { className: 'astr-label', text: '执行频率 *' }),
            renderScheduleEditor(form, updatePreview),
            previewEl
          ),
          ui.el(
            'div',
            { className: 'astr-field' },
            ui.el('label', { className: 'astr-label', text: '工作区目录 *' }),
            workingDirInput,
            datalist,
            workspaceChips
          ),
          ui.el(
            'div',
            { className: 'ft-inline-2' },
            ui.el(
              'div',
              { className: 'astr-field' },
              ui.el('label', { className: 'astr-label', text: '时区（可选，IANA）' }),
              tzInput
            ),
            ui.el(
              'div',
              { className: 'astr-field' },
              ui.el('label', { className: 'astr-label', text: '模型偏好（可选）' }),
              modelInput
            )
          ),
          ui.el(
            'div',
            { className: 'ft-switch-row' },
            ui.el(
              'div',
              null,
              ui.el('div', { className: 'astr-panel-title', text: '启用任务' }),
              ui.el('div', {
                className: 'astr-muted',
                text: '关闭后将暂不自动调度，但保留配置且仍可手动立即执行。',
              })
            ),
            enabledSwitch
          )
        ),
        ui.el(
          'div',
          { className: 'ft-modal-footer' },
          ui.el(
            'button',
            {
              type: 'button',
              className: 'astr-btn astr-btn-ghost',
              disabled: modal.saving,
              onClick: function () {
                state.modal = null;
                render();
              },
            },
            '取消'
          ),
          ui.el(
            'button',
            {
              type: 'button',
              className: 'astr-btn astr-btn-primary',
              disabled: modal.saving,
              onClick: submitModal,
            },
            modal.saving ? '保存中…' : modal.mode === 'edit' ? '保存修改' : '创建任务'
          )
        )
      )
    );
  }

  function renderDeleteConfirm() {
    if (!state.confirmDelete) return null;
    var dlg = state.confirmDelete;
    return ui.el(
      'div',
      {
        className: 'ft-modal-backdrop',
        onClick: function (ev) {
          if (ev.target === ev.currentTarget && !dlg.deleting) {
            state.confirmDelete = null;
            render();
          }
        },
      },
      ui.el(
        'div',
        { className: 'ft-modal ft-modal-sm', role: 'dialog', 'aria-modal': 'true' },
        ui.el(
          'div',
          { className: 'ft-modal-header' },
          ui.el('h2', { className: 'ft-modal-title', text: '删除未来任务' })
        ),
        ui.el(
          'div',
          { className: 'ft-modal-body' },
          ui.el('p', {
            style: { margin: '0', fontSize: '13.5px', color: 'var(--text-secondary)' },
            text: '确定要删除「' + dlg.task.name + '」吗？删除后该任务将不再触发，历史执行记录与会话仍会保留。',
          })
        ),
        ui.el(
          'div',
          { className: 'ft-modal-footer' },
          ui.el(
            'button',
            {
              type: 'button',
              className: 'astr-btn astr-btn-ghost',
              disabled: dlg.deleting,
              onClick: function () {
                state.confirmDelete = null;
                render();
              },
            },
            '取消'
          ),
          ui.el(
            'button',
            {
              type: 'button',
              className: 'astr-btn astr-btn-danger',
              disabled: dlg.deleting,
              onClick: confirmDeleteTask,
            },
            dlg.deleting ? '删除中…' : '确认删除'
          )
        )
      )
    );
  }

  function renderToastOnly() {
    var existing = document.getElementById('ft-toast-node');
    if (existing && existing.parentNode) {
      existing.parentNode.removeChild(existing);
    }
    if (!state.toast) return;
    var t = state.toast;
    var cls = 'ft-toast ' + (t.kind === 'error' ? 'ft-toast-error' : 'ft-toast-success');
    var node = ui.el(
      'div',
      { className: cls },
      ui.el('span', { style: { flex: '1' }, text: t.message }),
      t.actionLabel && t.onAction
        ? ui.el('button', {
            type: 'button',
            className: 'astr-btn astr-btn-sm',
            text: t.actionLabel,
            onClick: function () {
              state.toast = null;
              renderToastOnly();
              t.onAction();
            },
          })
        : null
    );
    node.id = 'ft-toast-node';
    document.body.appendChild(node);
  }

  function render() {
    root.innerHTML = '';

    if (state.loading) {
      root.appendChild(ui.loadingCard('正在加载 Future Tasks…'));
      return;
    }

    var enabledCount = state.tasks.filter(function (t) {
      return t.enabled;
    }).length;

    var header = ui.el(
      'header',
      { className: 'ft-header' },
      ui.el(
        'div',
        { className: 'ft-header-copy' },
        ui.el('h1', { className: 'astr-title', text: '未来任务' }),
        ui.el('p', {
          className: 'astr-subtitle',
          text:
            '定时或一次性自动唤醒 Agent 执行任务（当前 ' +
            enabledCount +
            ' / ' +
            state.tasks.length +
            ' 个启用中）；也可在聊天中直接通过 future_task 工具管理。',
        })
      ),
      ui.el(
        'div',
        { className: 'ft-header-actions' },
        ui.el(
          'button',
          {
            type: 'button',
            className: 'astr-btn',
            disabled: state.refreshing,
            onClick: function () {
              refresh(false);
            },
          },
          svgIcon(ICONS.refresh, 14),
          state.refreshing ? '刷新中…' : '刷新'
        ),
        ui.el(
          'button',
          {
            type: 'button',
            className: 'astr-btn astr-btn-primary',
            onClick: openCreateModal,
          },
          svgIcon(ICONS.plus, 14),
          '新建任务'
        )
      )
    );

    var tabs = ui.el(
      'div',
      { className: 'ft-toolbar' },
      ui.el(
        'div',
        { className: 'astr-tabs', role: 'tablist' },
        ui.el('button', {
          type: 'button',
          role: 'tab',
          className: 'astr-tab',
          'data-active': state.activeTab === 'tasks' ? 'true' : 'false',
          text: '任务列表 (' + state.tasks.length + ')',
          onClick: function () {
            state.activeTab = 'tasks';
            state.openMenuTaskId = null;
            render();
          },
        }),
        ui.el('button', {
          type: 'button',
          role: 'tab',
          className: 'astr-tab',
          'data-active': state.activeTab === 'runs' ? 'true' : 'false',
          text: '执行记录 (' + state.runs.length + ')',
          onClick: function () {
            state.activeTab = 'runs';
            state.openMenuTaskId = null;
            render();
          },
        })
      )
    );

    root.appendChild(header);
    root.appendChild(tabs);
    root.appendChild(state.activeTab === 'tasks' ? renderTasksTab() : renderRunsTab());

    var modalNode = renderModal();
    if (modalNode) root.appendChild(modalNode);
    var confirmNode = renderDeleteConfirm();
    if (confirmNode) root.appendChild(confirmNode);
    renderToastOnly();
  }

  document.addEventListener('click', function () {
    if (state.openMenuTaskId) {
      state.openMenuTaskId = null;
      renderTaskListOnly();
    }
  });

  document.addEventListener('keydown', function (ev) {
    if (ev.key !== 'Escape') return;
    if (state.confirmDelete && !state.confirmDelete.deleting) {
      state.confirmDelete = null;
      render();
      return;
    }
    if (state.modal && !state.modal.saving) {
      state.modal = null;
      render();
      return;
    }
    if (state.openMenuTaskId) {
      state.openMenuTaskId = null;
      renderTaskListOnly();
    }
  });

  function maybeBackgroundPoll() {
    if (
      document.hidden ||
      state.loading ||
      state.refreshing ||
      state.modal ||
      state.confirmDelete ||
      state.openMenuTaskId
    ) {
      return;
    }
    refresh(true, { quietOnError: true });
  }

  pollTimer = window.setInterval(maybeBackgroundPoll, POLL_INTERVAL_MS);

  document.addEventListener('visibilitychange', function () {
    if (!document.hidden) {
      maybeBackgroundPoll();
    }
  });

  window.addEventListener('beforeunload', function () {
    if (pollTimer) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
    if (toastTimer) {
      window.clearTimeout(toastTimer);
      toastTimer = null;
    }
  });

  Promise.all([loadHostContext(), refresh(true)]);
})();
