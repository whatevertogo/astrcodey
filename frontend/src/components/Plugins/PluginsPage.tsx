import { useCallback, useEffect, useMemo, useState } from 'react'
import { useAppStore } from '../../store/conversation'
import * as api from '../../services/api'
import type { ExtensionStateView } from '../../services/types'
import { cn, errorMessage as formatErrorMessage } from '../../lib/utils'
import { PageHeader } from '../layout/PageHeader'
import { Badge, Button, Drawer, Icon, IconButton, Switch } from '../ui'
import { resolveWorkbenchIcon } from '../Workbench/resolveWorkbenchIcon'

interface PluginsPageProps {
  isSidebarOpen: boolean
  onToggleSidebar: () => void
  onOpenSettings?: () => void
  onOpenExtensionView?: (extensionId: string, viewId: string) => void
}

type PluginFilter =
  | 'all'
  | 'enabled'
  | 'disabled'
  | 'builtin'
  | 'disk'
  | 'remote'
  | 'issue'

const FILTER_OPTIONS: ReadonlyArray<{ id: PluginFilter; label: string }> = [
  { id: 'all', label: '全部' },
  { id: 'enabled', label: '已启用' },
  { id: 'disabled', label: '已禁用' },
  { id: 'builtin', label: '内置' },
  { id: 'disk', label: '本地扩展' },
  { id: 'remote', label: '远程扩展' },
  { id: 'issue', label: '存在异常' },
]

function extensionSourceLabel(source: ExtensionStateView['source']): string {
  switch (source) {
    case 'builtin':
      return '内置插件'
    case 'disk':
      return '本地扩展'
    case 'remote':
      return '远程扩展'
    default:
      return '未知来源'
  }
}

function extensionHasIssue(extension: ExtensionStateView): boolean {
  const diag = extension.diagnostics
  const blocked = (extension.declaration?.blockedReasons?.length ?? 0) > 0
  if (blocked || Boolean(diag?.lastError)) return true
  if (extension.enabled && !extension.loaded) return true
  if (!diag) return false
  return (
    diag.load.status === 'failed' ||
    diag.register.status === 'failed' ||
    diag.start.status === 'failed'
  )
}

function formatBlockReason(
  reason: NonNullable<
    NonNullable<ExtensionStateView['declaration']>['blockedReasons']
  >[number]
): string {
  switch (reason.kind) {
    case 'missing_service':
      return `缺少必需服务：${reason.service}`
    case 'provider_conflict':
      return `服务提供者冲突（${reason.service}）：${reason.providers.join(', ')}`
    case 'dependency_cycle':
      return `依赖循环：${reason.members.join(' -> ')}`
    case 'dependency_blocked':
      return `上游依赖受阻：${reason.provider}`
  }
}

function stageBadgeVariant(
  status: 'unknown' | 'running' | 'succeeded' | 'failed' | 'skipped'
): 'neutral' | 'accent' | 'success' | 'danger' {
  switch (status) {
    case 'succeeded':
      return 'success'
    case 'failed':
      return 'danger'
    case 'running':
      return 'accent'
    default:
      return 'neutral'
  }
}

function stageStatusLabel(
  status: 'unknown' | 'running' | 'succeeded' | 'failed' | 'skipped'
): string {
  switch (status) {
    case 'succeeded':
      return '完成'
    case 'failed':
      return '失败'
    case 'running':
      return '执行中'
    case 'skipped':
      return '跳过'
    default:
      return '未知'
  }
}

export default function PluginsPage({
  isSidebarOpen,
  onToggleSidebar,
  onOpenSettings,
  onOpenExtensionView,
}: PluginsPageProps) {
  const extensions = useAppStore((s) => s.extensions)
  const refreshExtensionData = useAppStore((s) => s.refreshExtensionData)

  const [refreshing, setRefreshing] = useState(false)
  const [busyExtensionId, setBusyExtensionId] = useState<string | null>(null)
  const [selectedExtensionId, setSelectedExtensionId] = useState<string | null>(
    null
  )
  const [searchQuery, setSearchQuery] = useState('')
  const [activeFilter, setActiveFilter] = useState<PluginFilter>('all')
  const [errorMessage, setErrorMessage] = useState<string | null>(null)

  useEffect(() => {
    void refreshExtensionData()
  }, [refreshExtensionData])

  const handleRefresh = useCallback(async () => {
    setRefreshing(true)
    setErrorMessage(null)
    try {
      await refreshExtensionData({ rethrow: true })
    } catch (err) {
      setErrorMessage(`操作失败：${formatErrorMessage(err)}`)
    } finally {
      setRefreshing(false)
    }
  }, [refreshExtensionData])

  const handleToggleExtension = useCallback(
    async (extensionId: string, enabled: boolean) => {
      setBusyExtensionId(extensionId)
      setErrorMessage(null)
      try {
        const res = await api.setExtensionEnabled(extensionId, enabled)
        await refreshExtensionData({ rethrow: true })
        if (res.reloadErrors.length > 0) {
          setErrorMessage(
            `扩展状态已更新，但重载时出现错误：${res.reloadErrors.join('；')}`
          )
        }
      } catch (err) {
        setErrorMessage(`操作失败：${formatErrorMessage(err)}`)
      } finally {
        setBusyExtensionId(null)
      }
    },
    [refreshExtensionData]
  )

  const summary = useMemo(() => {
    let enabled = 0
    let loaded = 0
    let issues = 0
    for (const ext of extensions) {
      if (ext.enabled) enabled += 1
      if (ext.loaded) loaded += 1
      if (extensionHasIssue(ext)) issues += 1
    }
    return {
      total: extensions.length,
      enabled,
      loaded,
      issues,
    }
  }, [extensions])

  const filteredExtensions = useMemo(() => {
    const keyword = searchQuery.trim().toLowerCase()
    return extensions.filter((ext) => {
      if (activeFilter === 'enabled' && !ext.enabled) return false
      if (activeFilter === 'disabled' && ext.enabled) return false
      if (activeFilter === 'builtin' && ext.source !== 'builtin') return false
      if (activeFilter === 'disk' && ext.source !== 'disk') return false
      if (activeFilter === 'remote' && ext.source !== 'remote') return false
      if (activeFilter === 'issue' && !extensionHasIssue(ext)) return false

      if (!keyword) return true
      if (ext.extensionId.toLowerCase().includes(keyword)) return true
      const decl = ext.declaration
      if (!decl) return false
      if (decl.tools.some((t) => t.name.toLowerCase().includes(keyword))) {
        return true
      }
      if (decl.commands.some((c) => c.name.toLowerCase().includes(keyword))) {
        return true
      }
      if (
        decl.workbenchViews.some(
          (v) =>
            v.title.toLowerCase().includes(keyword) ||
            v.id.toLowerCase().includes(keyword)
        )
      ) {
        return true
      }
      if (decl.httpRoutes.some((r) => r.path.toLowerCase().includes(keyword))) {
        return true
      }
      if (decl.services.some((s) => s.toLowerCase().includes(keyword))) {
        return true
      }
      return false
    })
  }, [activeFilter, extensions, searchQuery])

  const selectedExtension = useMemo(
    () =>
      extensions.find((item) => item.extensionId === selectedExtensionId) ??
      null,
    [extensions, selectedExtensionId]
  )

  return (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-panel-bg">
      <PageHeader>
        <div className="flex min-w-0 items-center gap-2.5">
          {!isSidebarOpen && (
            <IconButton
              icon="sidebar"
              label="展开侧边栏"
              onClick={onToggleSidebar}
              className="-ml-1"
            />
          )}
          <Icon name="plug" size={18} className="text-accent" />
          <span className="truncate text-[14px] font-semibold text-text-primary">
            插件管理
          </span>
          <Badge variant="neutral">
            {summary.enabled} / {summary.total} 已启用
          </Badge>
        </div>

        <div className="ml-auto flex items-center gap-2">
          <Button
            variant="secondary"
            className="inline-flex h-9 items-center gap-1.5 px-3 text-[13px]"
            disabled={refreshing}
            onClick={() => void handleRefresh()}
          >
            <Icon
              name="refresh"
              size={14}
              className={refreshing ? 'animate-spin' : undefined}
            />
            <span>{refreshing ? '刷新中...' : '刷新'}</span>
          </Button>
          {onOpenSettings && (
            <Button
              variant="ghost"
              className="h-9 px-3 text-[13px]"
              onClick={onOpenSettings}
            >
              系统设置
            </Button>
          )}
        </div>
      </PageHeader>

      <main className="min-h-0 flex-1 overflow-y-auto px-[var(--layout-page-padding-x)] py-7">
        <div className="mx-auto w-full max-w-[1040px] space-y-5">
          {/* 顶部概览与检索筛选 */}
          <section className="rounded-xl border border-border bg-surface p-5 shadow-soft">
            <div className="flex flex-wrap items-start justify-between gap-4">
              <div>
                <h1 className="text-[20px] font-semibold tracking-tight text-text-primary">
                  插件与扩展工作台
                </h1>
                <p className="mt-1 text-[13px] leading-relaxed text-text-secondary">
                  管理内置与本地扩展的启停状态、工作台入口及工具/路由/服务声明；启停变更会同步生效。
                </p>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <Badge variant="neutral">总计 {summary.total}</Badge>
                <Badge variant="success" dot>
                  运行中 {summary.loaded}
                </Badge>
                {summary.issues > 0 && (
                  <Badge variant="danger" dot>
                    异常 {summary.issues}
                  </Badge>
                )}
              </div>
            </div>

            <div className="mt-4 flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
              <div className="relative min-w-0 flex-1 sm:max-w-[360px]">
                <Icon
                  name="search"
                  size={15}
                  className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-text-muted"
                />
                <input
                  type="search"
                  value={searchQuery}
                  onChange={(event) => setSearchQuery(event.target.value)}
                  placeholder="搜索插件 ID、工具、命令或路由..."
                  className="h-9 w-full rounded-lg border border-border bg-surface-soft pl-9 pr-3 text-[13px] text-text-primary placeholder:text-text-muted focus:border-accent focus:outline-none"
                />
              </div>

              <div className="flex flex-wrap items-center gap-1.5">
                {FILTER_OPTIONS.map((option) => {
                  const selected = activeFilter === option.id
                  return (
                    <button
                      key={option.id}
                      type="button"
                      onClick={() => setActiveFilter(option.id)}
                      className={cn(
                        'rounded-full border px-3 py-1 text-[12px] font-medium transition-colors',
                        selected
                          ? 'border-accent/35 bg-accent-soft text-accent'
                          : 'border-border bg-surface-soft text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                      )}
                    >
                      {option.label}
                    </button>
                  )
                })}
              </div>
            </div>
          </section>

          {errorMessage && (
            <div
              role="alert"
              className="rounded-xl border border-danger/25 bg-danger-soft px-4 py-3 text-[13px] text-danger"
            >
              {errorMessage}
            </div>
          )}

          {filteredExtensions.length === 0 ? (
            <div className="rounded-xl border border-border bg-surface px-6 py-12 text-center shadow-soft">
              <p className="text-[14px] font-medium text-text-primary">
                {extensions.length === 0
                  ? '当前没有发现已注册扩展'
                  : '没有符合当前搜索或筛选条件的插件'}
              </p>
              <p className="mt-1.5 text-[13px] text-text-muted">
                {extensions.length === 0
                  ? '可检查配置目录与扩展路径后点击右上角“刷新”。'
                  : '请调整关键词或切换上方的状态筛选标签。'}
              </p>
            </div>
          ) : (
            <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
              {filteredExtensions.map((extension) => {
                const decl = extension.declaration
                const diag = extension.diagnostics
                const hasIssue = extensionHasIssue(extension)
                const isBusy = busyExtensionId === extension.extensionId
                const workbenchViews = decl?.workbenchViews ?? []
                const blockedReasons = decl?.blockedReasons ?? []

                return (
                  <article
                    key={extension.extensionId}
                    className={cn(
                      'flex flex-col justify-between rounded-xl border bg-surface p-5 shadow-soft transition-colors',
                      hasIssue ? 'border-danger/35' : 'border-border'
                    )}
                  >
                    <div>
                      <div className="flex items-start justify-between gap-3">
                        <div className="min-w-0">
                          <div className="flex flex-wrap items-center gap-2">
                            <h2 className="truncate font-mono text-[15px] font-semibold text-text-primary">
                              {extension.extensionId}
                            </h2>
                            <Badge variant="neutral">
                              {extensionSourceLabel(extension.source)}
                            </Badge>
                            <Badge
                              variant={
                                extension.loaded
                                  ? 'success'
                                  : extension.enabled
                                    ? 'warning'
                                    : 'neutral'
                              }
                              dot
                            >
                              {extension.loaded
                                ? '运行中'
                                : extension.enabled
                                  ? '未加载'
                                  : '已禁用'}
                            </Badge>
                          </div>

                          {decl && (
                            <div className="mt-2.5 flex flex-wrap gap-1.5 text-[12px] text-text-secondary">
                              {workbenchViews.length > 0 && (
                                <span className="rounded-md bg-accent-soft px-2 py-0.5 font-medium text-accent">
                                  工作台 {workbenchViews.length}
                                </span>
                              )}
                              {decl.tools.length > 0 && (
                                <span className="rounded-md bg-surface-soft px-2 py-0.5">
                                  工具 {decl.tools.length}
                                </span>
                              )}
                              {decl.commands.length > 0 && (
                                <span className="rounded-md bg-surface-soft px-2 py-0.5">
                                  命令 {decl.commands.length}
                                </span>
                              )}
                              {decl.httpRoutes.length > 0 && (
                                <span className="rounded-md bg-surface-soft px-2 py-0.5">
                                  路由 {decl.httpRoutes.length}
                                </span>
                              )}
                              {decl.services.length > 0 && (
                                <span className="rounded-md bg-surface-soft px-2 py-0.5">
                                  服务 {decl.services.length}
                                </span>
                              )}
                            </div>
                          )}
                        </div>

                        <div className="flex shrink-0 items-center gap-2 pt-0.5">
                          <Switch
                            size="sm"
                            checked={extension.enabled}
                            disabled={isBusy}
                            ariaLabel={`切换 ${extension.extensionId} 启用状态`}
                            onChange={(checked) =>
                              void handleToggleExtension(
                                extension.extensionId,
                                checked
                              )
                            }
                          />
                        </div>
                      </div>

                      {(diag?.lastError || blockedReasons.length > 0) && (
                        <div className="mt-3 rounded-lg border border-danger/25 bg-danger-soft px-3 py-2 text-[12px] leading-relaxed text-danger">
                          {diag?.lastError && (
                            <p className="break-words">{diag.lastError}</p>
                          )}
                          {blockedReasons.map((reason, idx) => (
                            <p key={idx}>{formatBlockReason(reason)}</p>
                          ))}
                        </div>
                      )}
                    </div>

                    <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-border pt-3.5">
                      <div className="flex flex-wrap items-center gap-2">
                        {extension.enabled &&
                          extension.loaded &&
                          onOpenExtensionView &&
                          workbenchViews.map((view) => (
                            <Button
                              key={view.id}
                              variant="secondary"
                              className="inline-flex h-8 items-center gap-1.5 px-2.5 text-[12px]"
                              onClick={() =>
                                onOpenExtensionView(
                                  extension.extensionId,
                                  view.id
                                )
                              }
                            >
                              <Icon
                                name={resolveWorkbenchIcon(view.icon)}
                                size={13}
                              />
                              <span>打开「{view.title}」</span>
                            </Button>
                          ))}
                      </div>

                      <Button
                        variant="ghost"
                        className="ml-auto h-8 px-2.5 text-[12px]"
                        onClick={() =>
                          setSelectedExtensionId(extension.extensionId)
                        }
                      >
                        详情与诊断
                      </Button>
                    </div>
                  </article>
                )
              })}
            </div>
          )}
        </div>
      </main>

      <Drawer
        open={Boolean(selectedExtension)}
        title={selectedExtension?.extensionId ?? ''}
        subtitle={
          selectedExtension
            ? `${extensionSourceLabel(selectedExtension.source)} · ${selectedExtension.loaded ? '已加载' : selectedExtension.enabled ? '已启用但未加载' : '已禁用'}`
            : undefined
        }
        onClose={() => setSelectedExtensionId(null)}
        footer={
          selectedExtension ? (
            <div className="flex w-full items-center justify-between gap-3">
              <span className="text-[12px] text-text-muted">
                修改启用状态后工作台视图与扩展宿主将自动刷新
              </span>
              <Button
                variant="secondary"
                className="px-3 py-1.5 text-[13px]"
                onClick={() => setSelectedExtensionId(null)}
              >
                关闭
              </Button>
            </div>
          ) : undefined
        }
      >
        {selectedExtension && (
          <div className="space-y-5">
            <section className="rounded-xl border border-border bg-surface-soft p-4">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <h3 className="text-[14px] font-semibold text-text-primary">
                    扩展运行状态
                  </h3>
                  <p className="mt-0.5 text-[12px] text-text-secondary">
                    控制该插件是否在当前工作区加载与暴露能力
                  </p>
                </div>
                <Switch
                  checked={selectedExtension.enabled}
                  disabled={busyExtensionId === selectedExtension.extensionId}
                  ariaLabel={`切换 ${selectedExtension.extensionId} 启用状态`}
                  onChange={(checked) =>
                    void handleToggleExtension(
                      selectedExtension.extensionId,
                      checked
                    )
                  }
                />
              </div>
            </section>

            {selectedExtension.diagnostics && (
              <section className="space-y-2.5">
                <h3 className="text-[13px] font-semibold text-text-primary">
                  生命周期诊断
                </h3>
                <div className="grid grid-cols-3 gap-2.5">
                  {(
                    [
                      ['Load', selectedExtension.diagnostics.load],
                      ['Register', selectedExtension.diagnostics.register],
                      ['Start', selectedExtension.diagnostics.start],
                    ] as const
                  ).map(([label, stage]) => (
                    <div
                      key={label}
                      className="rounded-lg border border-border bg-surface-soft p-3"
                    >
                      <div className="text-[12px] text-text-muted">{label}</div>
                      <div className="mt-1.5 flex items-center justify-between gap-1">
                        <Badge variant={stageBadgeVariant(stage.status)}>
                          {stageStatusLabel(stage.status)}
                        </Badge>
                        {stage.durationMs !== undefined && (
                          <span className="font-mono text-[12px] text-text-muted">
                            {stage.durationMs}ms
                          </span>
                        )}
                      </div>
                      {stage.error && (
                        <p className="mt-1.5 break-words text-[12px] text-danger">
                          {stage.error}
                        </p>
                      )}
                    </div>
                  ))}
                </div>
                <div className="rounded-lg border border-border bg-surface-soft px-3.5 py-2.5 text-[12px] text-text-secondary">
                  <div className="flex flex-wrap gap-x-4 gap-y-1">
                    <span>
                      Hook 调用：{selectedExtension.diagnostics.hookCalls}
                    </span>
                    <span>
                      超时次数：{selectedExtension.diagnostics.hookTimeouts}
                    </span>
                    {selectedExtension.diagnostics.lastHook && (
                      <span>
                        最近 Hook：{selectedExtension.diagnostics.lastHook}
                      </span>
                    )}
                    {selectedExtension.diagnostics.lastDurationMs !==
                      undefined && (
                      <span>
                        耗时：{selectedExtension.diagnostics.lastDurationMs}ms
                      </span>
                    )}
                  </div>
                  {selectedExtension.diagnostics.lastError && (
                    <p className="mt-1.5 break-words text-danger">
                      最近错误：{selectedExtension.diagnostics.lastError}
                    </p>
                  )}
                </div>
              </section>
            )}

            {selectedExtension.declaration && (
              <>
                {selectedExtension.declaration.workbenchViews.length > 0 && (
                  <section className="space-y-2">
                    <h3 className="text-[13px] font-semibold text-text-primary">
                      工作台视图（
                      {selectedExtension.declaration.workbenchViews.length}）
                    </h3>
                    <div className="space-y-2">
                      {selectedExtension.declaration.workbenchViews.map(
                        (view) => (
                          <div
                            key={view.id}
                            className="flex items-center justify-between gap-3 rounded-lg border border-border bg-surface-soft px-3.5 py-2.5"
                          >
                            <div className="min-w-0">
                              <div className="flex items-center gap-2 text-[13px] font-medium text-text-primary">
                                <Icon
                                  name={resolveWorkbenchIcon(view.icon)}
                                  size={14}
                                  className="text-accent"
                                />
                                <span className="truncate">{view.title}</span>
                                <span className="font-mono text-[12px] text-text-muted">
                                  #{view.id}
                                </span>
                              </div>
                              <p className="mt-0.5 truncate font-mono text-[12px] text-text-muted">
                                {view.surface.kind === 'webview'
                                  ? `webview · ${view.surface.entry}`
                                  : `render_spec · ${view.surface.path}`}
                              </p>
                            </div>
                            {selectedExtension.enabled &&
                              selectedExtension.loaded &&
                              onOpenExtensionView && (
                                <Button
                                  variant="secondary"
                                  className="shrink-0 px-2.5 py-1 text-[12px]"
                                  onClick={() => {
                                    onOpenExtensionView(
                                      selectedExtension.extensionId,
                                      view.id
                                    )
                                    setSelectedExtensionId(null)
                                  }}
                                >
                                  打开视图
                                </Button>
                              )}
                          </div>
                        )
                      )}
                    </div>
                  </section>
                )}

                {selectedExtension.declaration.httpRoutes.length > 0 && (
                  <section className="space-y-2">
                    <h3 className="text-[13px] font-semibold text-text-primary">
                      HTTP 路由（
                      {selectedExtension.declaration.httpRoutes.length}）
                    </h3>
                    <div className="space-y-1.5">
                      {selectedExtension.declaration.httpRoutes.map(
                        (route, idx) => (
                          <div
                            key={`${route.method}:${route.path}:${idx}`}
                            className="rounded-lg border border-border bg-surface-soft px-3 py-2 text-[12px]"
                          >
                            <div className="flex items-center gap-2 font-mono text-text-primary">
                              <span className="rounded bg-surface px-1.5 py-0.5 font-semibold text-accent">
                                {route.method}
                              </span>
                              <span className="truncate">{route.path}</span>
                            </div>
                            {route.description && (
                              <p className="mt-1 text-text-secondary">
                                {route.description}
                              </p>
                            )}
                          </div>
                        )
                      )}
                    </div>
                  </section>
                )}

                {selectedExtension.declaration.tools.length > 0 && (
                  <section className="space-y-2">
                    <h3 className="text-[13px] font-semibold text-text-primary">
                      注册工具（{selectedExtension.declaration.tools.length}）
                    </h3>
                    <div className="space-y-1.5">
                      {selectedExtension.declaration.tools.map((tool) => (
                        <div
                          key={tool.name}
                          className="rounded-lg border border-border bg-surface-soft px-3 py-2 text-[12px]"
                        >
                          <div className="font-mono font-semibold text-text-primary">
                            {tool.name}
                          </div>
                          {tool.description && (
                            <p className="mt-0.5 text-text-secondary">
                              {tool.description}
                            </p>
                          )}
                        </div>
                      ))}
                    </div>
                  </section>
                )}

                {selectedExtension.declaration.commands.length > 0 && (
                  <section className="space-y-2">
                    <h3 className="text-[13px] font-semibold text-text-primary">
                      斜杠命令（{selectedExtension.declaration.commands.length}
                      ）
                    </h3>
                    <div className="space-y-1.5">
                      {selectedExtension.declaration.commands.map((cmd) => (
                        <div
                          key={cmd.name}
                          className="rounded-lg border border-border bg-surface-soft px-3 py-2 text-[12px]"
                        >
                          <div className="font-mono font-semibold text-text-primary">
                            /{cmd.name}
                          </div>
                          {cmd.description && (
                            <p className="mt-0.5 text-text-secondary">
                              {cmd.description}
                            </p>
                          )}
                        </div>
                      ))}
                    </div>
                  </section>
                )}

                {selectedExtension.declaration.services.length > 0 && (
                  <section className="space-y-2">
                    <h3 className="text-[13px] font-semibold text-text-primary">
                      声明服务（{selectedExtension.declaration.services.length}
                      ）
                    </h3>
                    <div className="flex flex-wrap gap-1.5">
                      {selectedExtension.declaration.services.map((service) => (
                        <Badge key={service} variant="neutral">
                          {service}
                        </Badge>
                      ))}
                    </div>
                  </section>
                )}
              </>
            )}
          </div>
        )}
      </Drawer>
    </div>
  )
}
