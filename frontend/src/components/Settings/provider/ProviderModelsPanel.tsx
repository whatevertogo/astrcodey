import { useMemo, useState } from 'react'
import { fieldInput } from '../../../lib/styles'
import { cn } from '../../../lib/utils'
import type {
  ModelDto,
  ModelTestResult,
  ProfileModelInputDto,
  RemoteModelDto,
} from '../../../services/types'
import { Badge, Button, Icon } from '../../ui'
import { formatCompactTokens, modelLimitSourceTag } from '../settingsSupport'

interface ProviderModelsPanelProps {
  providerKey?: string
  savedProfileName?: string
  models: readonly ProfileModelInputDto[]
  savedModelsById: ReadonlyMap<string, ModelDto>
  availableModels: readonly RemoteModelDto[]
  activeProfile: string
  activeModel: string
  isDirty: boolean
  busy: boolean
  fetchingModels: boolean
  testingModelKey: string | null
  testResults: Readonly<Record<string, ModelTestResult>>
  onFetchModels: () => void
  onAddModel: (modelId: string) => void
  onRemoveModel: (modelId: string) => void
  onActivateMain: (modelId: string) => void
  onTestModel: (modelId: string) => void
  onConfigureModel: (model: ModelDto) => void
}

export function ProviderModelsPanel({
  providerKey,
  savedProfileName,
  models,
  savedModelsById,
  availableModels,
  activeProfile,
  activeModel,
  isDirty,
  busy,
  fetchingModels,
  testingModelKey,
  testResults,
  onFetchModels,
  onAddModel,
  onRemoveModel,
  onActivateMain,
  onTestModel,
  onConfigureModel,
}: ProviderModelsPanelProps) {
  const [search, setSearch] = useState('')
  const [showManualAdd, setShowManualAdd] = useState(false)
  const [manualModelId, setManualModelId] = useState('')
  const resetKey = providerKey ?? savedProfileName ?? ''
  const [prevResetKey, setPrevResetKey] = useState(resetKey)

  if (prevResetKey !== resetKey) {
    setPrevResetKey(resetKey)
    setSearch('')
    setShowManualAdd(false)
    setManualModelId('')
  }

  const configuredIds = useMemo(
    () => new Set(models.map((item) => item.id)),
    [models]
  )

  const filteredConfigured = useMemo(() => {
    const keyword = search.trim().toLowerCase()
    if (!keyword) return models
    return models.filter((item) => item.id.toLowerCase().includes(keyword))
  }, [models, search])

  const filteredAvailable = useMemo(() => {
    const keyword = search.trim().toLowerCase()
    return availableModels.filter((item) => {
      if (configuredIds.has(item.id)) return false
      if (!keyword) return true
      return `${item.id} ${item.displayName ?? ''} ${item.ownedBy ?? ''}`
        .toLowerCase()
        .includes(keyword)
    })
  }, [availableModels, configuredIds, search])

  const handleManualSubmit = (event: React.FormEvent) => {
    event.preventDefault()
    const clean = manualModelId.trim()
    if (!clean) return
    onAddModel(clean)
    setManualModelId('')
    setShowManualAdd(false)
  }

  return (
    <section className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <h3 className="text-[14px] font-semibold text-text-primary">
              模型管理
            </h3>
            <Badge variant="neutral">已配置 {models.length}</Badge>
            {availableModels.length > 0 && (
              <Badge variant="accent">远端共 {availableModels.length}</Badge>
            )}
          </div>
          <p className="mt-0.5 text-[12px] text-text-muted">
            可从一个提供商挂载多个模型，并直接指定全局默认模型、Thinking
            与连通性测试。
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="secondary"
            className="h-8 gap-1.5 px-2.5 text-[12px]"
            disabled={busy || fetchingModels}
            onClick={onFetchModels}
          >
            <Icon
              name="refresh"
              size={13}
              className={fetchingModels ? 'animate-spin' : undefined}
            />
            <span>
              {fetchingModels
                ? '获取中...'
                : isDirty || !savedProfileName
                  ? '保存并获取模型'
                  : '获取模型列表'}
            </span>
          </Button>
          <Button
            variant="secondary"
            className="h-8 gap-1.5 px-2.5 text-[12px]"
            disabled={busy}
            onClick={() => setShowManualAdd((prev) => !prev)}
          >
            <Icon name="plus" size={13} />
            <span>手动添加</span>
          </Button>
        </div>
      </div>

      <div className="flex flex-col gap-2.5 sm:flex-row sm:items-center">
        <div className="relative min-w-0 flex-1">
          <Icon
            name="search"
            size={14}
            className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-text-muted"
          />
          <input
            type="search"
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder="搜索已配置或远端模型 ID..."
            className={`${fieldInput} pl-9`}
          />
        </div>
      </div>

      {showManualAdd && (
        <form
          onSubmit={handleManualSubmit}
          className="flex flex-col gap-2 rounded-xl border border-border bg-surface-soft p-3 sm:flex-row sm:items-center"
        >
          <input
            value={manualModelId}
            onChange={(event) => setManualModelId(event.target.value)}
            placeholder="输入模型 ID，例如 deepseek-chat 或 claude-sonnet-4-6"
            className={`${fieldInput} flex-1 font-mono`}
            autoFocus
          />
          <div className="flex shrink-0 items-center gap-2">
            <Button
              type="submit"
              variant="primary"
              className="h-8 px-3 text-[12px]"
              disabled={!manualModelId.trim() || busy}
            >
              添加模型
            </Button>
            <Button
              type="button"
              variant="ghost"
              className="h-8 px-2.5 text-[12px]"
              onClick={() => {
                setManualModelId('')
                setShowManualAdd(false)
              }}
            >
              取消
            </Button>
          </div>
        </form>
      )}

      {/* 已配置模型 */}
      <div className="space-y-2">
        <div className="flex items-center justify-between text-[12px] font-medium text-text-secondary">
          <span>已配置模型</span>
          <span>{filteredConfigured.length}</span>
        </div>

        {filteredConfigured.length === 0 ? (
          <div className="rounded-xl border border-border bg-surface-soft px-4 py-8 text-center text-[13px] text-text-muted">
            {models.length === 0
              ? '当前提供商还没有配置模型，请点击上方「获取模型列表」或「手动添加」。'
              : '没有匹配搜索词的已配置模型。'}
          </div>
        ) : (
          <div className="divide-y divide-border overflow-hidden rounded-xl border border-border bg-surface-soft">
            {filteredConfigured.map((item) => {
              const savedModel = savedModelsById.get(item.id)
              const isSavedClean = Boolean(
                savedProfileName && savedModel && !isDirty
              )
              const isDefault = Boolean(
                savedProfileName &&
                savedProfileName === activeProfile &&
                activeModel === item.id
              )
              const testKey = `${savedProfileName ?? ''}:${item.id}`
              const testResult = testResults[testKey]
              const isTesting = testingModelKey === testKey
              const maxTokensText = formatCompactTokens(
                item.maxTokens ?? savedModel?.effectiveMaxTokens
              )
              const contextText = formatCompactTokens(
                item.contextLimit ?? savedModel?.effectiveContextLimit
              )
              const contextSourceTag =
                item.contextLimit == null && savedModel
                  ? modelLimitSourceTag(savedModel.contextLimitSource)
                  : ''
              const maxTokensSourceTag =
                item.maxTokens == null && savedModel
                  ? modelLimitSourceTag(savedModel.maxTokensSource)
                  : ''
              const cap = savedModel?.thinkingCapability
              const thinkingEnabled =
                savedModel?.modelOptions?.thinking?.enabled

              return (
                <div
                  key={item.id}
                  className="flex flex-col gap-2.5 px-3.5 py-3 sm:flex-row sm:items-center sm:justify-between"
                >
                  <div className="min-w-0 flex-1 space-y-1.5">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="truncate font-mono text-[13px] font-semibold text-text-primary">
                        {item.id}
                      </span>
                      {isDefault && (
                        <Badge variant="success" dot>
                          全局默认
                        </Badge>
                      )}
                      {!savedModel && (
                        <Badge variant="warning">待保存生效</Badge>
                      )}
                    </div>

                    <div className="flex flex-wrap items-center gap-1.5 text-[12px]">
                      {cap && (
                        <span
                          className={cn(
                            'rounded-md px-2 py-0.5 font-medium',
                            thinkingEnabled === true
                              ? 'bg-accent-soft text-accent'
                              : thinkingEnabled === false
                                ? 'bg-surface-muted text-text-muted'
                                : 'bg-surface text-text-secondary'
                          )}
                        >
                          {thinkingEnabled === true
                            ? 'Thinking 已开启'
                            : thinkingEnabled === false
                              ? 'Thinking 已关闭'
                              : '支持 Thinking'}
                        </span>
                      )}
                      {contextText && (
                        <span className="rounded-md bg-surface px-2 py-0.5 text-text-secondary">
                          上下文 {contextText}
                          {contextSourceTag ? (
                            <span className="ml-1 text-text-muted">
                              · {contextSourceTag}
                            </span>
                          ) : null}
                        </span>
                      )}
                      {maxTokensText && (
                        <span className="rounded-md bg-surface px-2 py-0.5 text-text-secondary">
                          输出 {maxTokensText}
                          {maxTokensSourceTag ? (
                            <span className="ml-1 text-text-muted">
                              · {maxTokensSourceTag}
                            </span>
                          ) : null}
                        </span>
                      )}
                      {testResult && (
                        <span
                          className={cn(
                            'max-w-full truncate rounded-md px-2 py-0.5',
                            testResult.success
                              ? 'bg-success-soft font-mono text-success'
                              : 'bg-danger-soft text-danger'
                          )}
                          title={testResult.message}
                        >
                          {testResult.success
                            ? testResult.message
                            : `测试失败：${testResult.message}`}
                        </span>
                      )}
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5 sm:justify-end">
                    {!isDefault && (
                      <Button
                        variant="secondary"
                        className="h-7 px-2.5 text-[12px]"
                        disabled={busy || !isSavedClean}
                        title={
                          isSavedClean
                            ? '设为全局默认模型（新会话或未覆盖会话使用）'
                            : '请先保存提供商配置'
                        }
                        onClick={() => onActivateMain(item.id)}
                      >
                        设为默认
                      </Button>
                    )}
                    <Button
                      variant="ghost"
                      className="h-7 px-2 text-[12px]"
                      disabled={busy || isTesting || !isSavedClean}
                      title={
                        isSavedClean
                          ? '向该模型发送测试请求'
                          : '请先保存提供商配置'
                      }
                      onClick={() => onTestModel(item.id)}
                    >
                      {isTesting ? '测试中...' : '测试'}
                    </Button>
                    {savedModel && (
                      <Button
                        variant="ghost"
                        className="h-7 px-2 text-[12px]"
                        disabled={busy || isDirty}
                        title={
                          isDirty
                            ? '请先保存提供商配置后再调整模型参数'
                            : '编辑 Token 上限与 Thinking 参数'
                        }
                        onClick={() => onConfigureModel(savedModel)}
                      >
                        参数
                      </Button>
                    )}
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => onRemoveModel(item.id)}
                      aria-label={`移除模型 ${item.id}`}
                      title={`移除模型 ${item.id}`}
                      className="inline-flex h-7 w-7 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-danger-soft hover:text-danger disabled:opacity-40"
                    >
                      <Icon name="trash" size={13} />
                    </button>
                  </div>
                </div>
              )
            })}
          </div>
        )}
      </div>

      {/* 远端可用模型 */}
      {availableModels.length > 0 && (
        <div className="space-y-2 pt-1">
          <div className="flex items-center justify-between text-[12px] font-medium text-text-secondary">
            <span>远端可用模型</span>
            <span>{filteredAvailable.length}</span>
          </div>

          {filteredAvailable.length === 0 ? (
            <div className="rounded-xl border border-border bg-surface-soft px-4 py-4 text-center text-[12px] text-text-muted">
              {configuredIds.size > 0 && !search.trim()
                ? '远端返回的模型均已加入当前提供商。'
                : '没有符合搜索条件的远端模型。'}
            </div>
          ) : (
            <div className="max-h-[280px] divide-y divide-border overflow-y-auto rounded-xl border border-border bg-surface-soft">
              {filteredAvailable.map((remote) => (
                <div
                  key={remote.id}
                  className="flex items-center justify-between gap-3 px-3.5 py-2.5"
                >
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="truncate font-mono text-[13px] font-medium text-text-primary">
                        {remote.id}
                      </span>
                      {remote.displayName && (
                        <span className="truncate text-[12px] text-text-muted">
                          {remote.displayName}
                        </span>
                      )}
                      {remote.thinkingCapability && (
                        <Badge variant="neutral">Thinking</Badge>
                      )}
                      {remote.contextLimit != null && (
                        <Badge variant="neutral">
                          上下文 {formatCompactTokens(remote.contextLimit)}
                        </Badge>
                      )}
                      {remote.maxTokens != null && (
                        <Badge variant="neutral">
                          输出 {formatCompactTokens(remote.maxTokens)}
                        </Badge>
                      )}
                    </div>
                    {remote.ownedBy && (
                      <div className="mt-0.5 truncate text-[12px] text-text-muted">
                        Owned by {remote.ownedBy}
                      </div>
                    )}
                  </div>
                  <Button
                    variant="secondary"
                    className="h-7 shrink-0 gap-1 px-2.5 text-[12px]"
                    disabled={busy}
                    onClick={() => onAddModel(remote.id)}
                  >
                    <Icon name="plus" size={12} />
                    <span>添加</span>
                  </Button>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </section>
  )
}
