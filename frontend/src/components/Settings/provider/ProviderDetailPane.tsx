import {
  providerAuthSchemeLabel,
  providerWireFormatLabel,
} from '../../../lib/providerLabels'
import { fieldInput } from '../../../lib/styles'
import { cn } from '../../../lib/utils'
import type {
  ModelDto,
  ModelTestResult,
  ProfileCapabilitiesDto,
  ProfileModelInputDto,
  PromptCacheRetention,
  ProviderAuthScheme,
  ProviderSpecView,
  ProviderWireFormat,
  RemoteModelDto,
} from '../../../services/types'
import { Badge, Button, Switch } from '../../ui'
import {
  matchProviderSpecForProfile,
  profileMonogram,
} from '../settingsSupport'
import { ProviderModelsPanel } from './ProviderModelsPanel'

export interface ProviderDraftForm {
  key: string
  originalName?: string
  name: string
  providerKind: string
  wireFormat: ProviderWireFormat
  authScheme: ProviderAuthScheme
  baseUrl: string
  apiKey: string
  clearApiKey: boolean
  hasSavedApiKey: boolean
  apiKeyHint?: string | null
  capabilities: ProfileCapabilitiesDto
  models: ProfileModelInputDto[]
}

const WIRE_FORMAT_OPTIONS: readonly ProviderWireFormat[] = [
  'openai_chat_completions',
  'openai_responses',
  'anthropic_messages',
]

const AUTH_SCHEME_OPTIONS: readonly ProviderAuthScheme[] = [
  'bearer',
  'x_api_key',
  'none',
]

const ANTHROPIC_CACHE_RETENTION_OPTIONS: readonly {
  value: '' | PromptCacheRetention
  label: string
}[] = [
  { value: '', label: '自动（官方 API 默认 1h，其他端点默认 5m）' },
  { value: '1h', label: '1h（1 小时扩展缓存）' },
  { value: '5m', label: '5m（5 分钟标准缓存）' },
]

const OPENAI_CACHE_RETENTION_OPTIONS: readonly {
  value: '' | PromptCacheRetention
  label: string
}[] = [
  { value: '', label: '默认（由服务端决定）' },
  { value: 'in_memory', label: 'in_memory（短期内存缓存）' },
  { value: '24h', label: '24h（24 小时扩展缓存）' },
]

function promptCacheRetentionOptionsForWireFormat(
  wireFormat: ProviderWireFormat
) {
  return wireFormat === 'anthropic_messages'
    ? ANTHROPIC_CACHE_RETENTION_OPTIONS
    : OPENAI_CACHE_RETENTION_OPTIONS
}

interface ProviderDetailPaneProps {
  draft: ProviderDraftForm | null
  providers: readonly ProviderSpecView[]
  savedModelsById: ReadonlyMap<string, ModelDto>
  availableModels: readonly RemoteModelDto[]
  activeProfile: string
  activeModel: string
  isDirty: boolean
  saving: boolean
  busy: boolean
  fetchingModels: boolean
  testingModelKey: string | null
  testResults: Readonly<Record<string, ModelTestResult>>
  onChange: (patch: Partial<ProviderDraftForm>) => void
  onSave: () => void
  onResetOrDiscard: () => void
  onRequestDelete: () => void
  onFetchModels: () => void
  onAddModel: (modelId: string) => void
  onRemoveModel: (modelId: string) => void
  onActivateMain: (modelId: string) => void
  onTestModel: (modelId: string) => void
  onConfigureModel: (model: ModelDto) => void
}

export function ProviderDetailPane({
  draft,
  providers,
  savedModelsById,
  availableModels,
  activeProfile,
  activeModel,
  isDirty,
  saving,
  busy,
  fetchingModels,
  testingModelKey,
  testResults,
  onChange,
  onSave,
  onResetOrDiscard,
  onRequestDelete,
  onFetchModels,
  onAddModel,
  onRemoveModel,
  onActivateMain,
  onTestModel,
  onConfigureModel,
}: ProviderDetailPaneProps) {
  if (!draft) {
    return (
      <div className="flex min-h-[360px] flex-col items-center justify-center p-8 text-center">
        <p className="text-[14px] font-medium text-text-primary">
          请选择或添加一个提供商
        </p>
        <p className="mt-1 text-[13px] text-text-muted">
          在左侧选择一个已配置的提供商，或点击「+ 添加」新建模型来源。
        </p>
      </div>
    )
  }

  const matchedSpec = matchProviderSpecForProfile(draft, providers)
  const canSave =
    !busy &&
    Boolean(draft.name.trim()) &&
    Boolean(draft.providerKind.trim()) &&
    Boolean(draft.baseUrl.trim()) &&
    (isDirty || !draft.originalName)

  const apiKeyPlaceholder = draft.clearApiKey
    ? '保存后将清空已存 API Key'
    : draft.apiKeyHint
      ? `当前使用 ${draft.apiKeyHint}（输入新值覆盖）`
      : draft.hasSavedApiKey
        ? '已配置（留空保持不变）'
        : matchedSpec?.apiKeyEnvVars[0]
          ? `输入 API Key 或 env:${matchedSpec.apiKeyEnvVars[0]}`
          : '输入 API Key 或 env:VAR_NAME'

  return (
    <div className="flex min-w-0 flex-col">
      {/* 头部标题栏 */}
      <header className="flex flex-wrap items-center justify-between gap-3 border-b border-border px-5 py-4">
        <div className="flex min-w-0 items-center gap-3">
          <span className="inline-flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-accent-soft font-mono text-[13px] font-semibold text-accent">
            {profileMonogram(draft.providerKind, draft.name)}
          </span>
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="truncate text-[16px] font-semibold text-text-primary">
                {draft.name.trim() || '未命名提供商'}
              </h2>
              {!draft.originalName && <Badge variant="warning">新草稿</Badge>}
              {draft.originalName && isDirty && (
                <Badge variant="warning">未保存修改</Badge>
              )}
            </div>
            <p className="mt-0.5 truncate text-[12px] text-text-muted">
              {draft.baseUrl.trim() ? (
                <span className="font-mono">{draft.baseUrl.trim()}</span>
              ) : (
                <span>尚未填写 Base URL</span>
              )}
              {' · '}
              {providerWireFormatLabel(draft.wireFormat)}
            </p>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {draft.originalName && isDirty && (
            <Button
              variant="ghost"
              className="h-8 px-2.5 text-[12px]"
              disabled={busy}
              onClick={onResetOrDiscard}
            >
              撤销更改
            </Button>
          )}
          <Button
            variant="danger"
            className="h-8 px-2.5 text-[12px]"
            disabled={busy}
            onClick={draft.originalName ? onRequestDelete : onResetOrDiscard}
          >
            {draft.originalName ? '删除' : '放弃草稿'}
          </Button>
          <Button
            variant="primary"
            className="h-8 px-3.5 text-[12px]"
            disabled={!canSave}
            onClick={onSave}
          >
            {saving ? '保存中...' : '保存配置'}
          </Button>
        </div>
      </header>

      <div className="space-y-6 p-5">
        {/* 基础连接设置 */}
        <section className="space-y-4">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <label className="block text-[12px] font-medium text-text-secondary">
                Profile 名称
              </label>
              <input
                className={fieldInput}
                value={draft.name}
                disabled={busy}
                placeholder="例如 openai 或 deepseek-work"
                onChange={(event) => onChange({ name: event.target.value })}
              />
            </div>

            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <label className="block text-[12px] font-medium text-text-secondary">
                  API Key（支持 <code className="font-mono">env:VAR</code>）
                </label>
                {draft.hasSavedApiKey && (
                  <label className="inline-flex cursor-pointer items-center gap-1.5 text-[12px] text-text-muted">
                    <input
                      type="checkbox"
                      checked={draft.clearApiKey}
                      disabled={busy}
                      onChange={(event) =>
                        onChange({
                          clearApiKey: event.target.checked,
                          apiKey: event.target.checked ? '' : draft.apiKey,
                        })
                      }
                      className="h-3.5 w-3.5 accent-accent-strong"
                    />
                    <span>清除已存密钥</span>
                  </label>
                )}
              </div>
              <input
                type="password"
                className={fieldInput}
                value={draft.apiKey}
                disabled={busy || draft.clearApiKey}
                placeholder={apiKeyPlaceholder}
                onChange={(event) =>
                  onChange({
                    apiKey: event.target.value,
                    clearApiKey: false,
                  })
                }
              />
            </div>
          </div>

          <div className="space-y-1.5">
            <label className="block text-[12px] font-medium text-text-secondary">
              API Base URL
            </label>
            <input
              className={`${fieldInput} font-mono`}
              value={draft.baseUrl}
              disabled={busy}
              placeholder="https://api.openai.com/v1"
              onChange={(event) => onChange({ baseUrl: event.target.value })}
            />
            {matchedSpec &&
              matchedSpec.endpoints.some((ep) => Boolean(ep.baseUrl)) && (
                <div className="flex flex-wrap items-center gap-1.5 pt-1">
                  <span className="text-[12px] text-text-muted">
                    常用端点：
                  </span>
                  {matchedSpec.endpoints
                    .filter((ep) => Boolean(ep.baseUrl))
                    .map((endpoint) => {
                      const active =
                        draft.baseUrl.trim().replace(/\/+$/, '') ===
                        (endpoint.baseUrl ?? '').replace(/\/+$/, '')
                      return (
                        <button
                          key={endpoint.id}
                          type="button"
                          disabled={busy}
                          onClick={() =>
                            onChange({ baseUrl: endpoint.baseUrl ?? '' })
                          }
                          className={cn(
                            'rounded-full border px-2.5 py-0.5 text-[12px] transition-colors',
                            active
                              ? 'border-accent/40 bg-accent-soft font-medium text-accent'
                              : 'border-border bg-surface-soft text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                          )}
                        >
                          {endpoint.label}
                        </button>
                      )
                    })}
                </div>
              )}
          </div>
        </section>

        {/* 高级协议与能力配置（默认折叠） */}
        <details className="rounded-xl border border-border bg-surface-soft/70 px-4 py-3">
          <summary className="cursor-pointer select-none text-[13px] font-semibold text-text-secondary hover:text-text-primary">
            高级协议与能力设置
          </summary>

          <div className="mt-4 space-y-4">
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
              <div className="space-y-1.5">
                <label className="block text-[12px] font-medium text-text-secondary">
                  Provider Kind
                </label>
                <input
                  className={fieldInput}
                  value={draft.providerKind}
                  disabled={busy}
                  onChange={(event) =>
                    onChange({ providerKind: event.target.value })
                  }
                />
              </div>

              <div className="space-y-1.5">
                <label className="block text-[12px] font-medium text-text-secondary">
                  协议格式（Wire Format）
                </label>
                <select
                  className={fieldInput}
                  value={draft.wireFormat}
                  disabled={busy}
                  onChange={(event) => {
                    const nextWireFormat = event.target
                      .value as ProviderWireFormat
                    const validValues = new Set(
                      promptCacheRetentionOptionsForWireFormat(
                        nextWireFormat
                      ).map((opt) => opt.value)
                    )
                    const currentRetention =
                      draft.capabilities.promptCacheRetention ?? ''
                    onChange({
                      wireFormat: nextWireFormat,
                      ...(currentRetention && !validValues.has(currentRetention)
                        ? {
                            capabilities: {
                              ...draft.capabilities,
                              promptCacheRetention: null,
                            },
                          }
                        : {}),
                    })
                  }}
                >
                  {WIRE_FORMAT_OPTIONS.map((format) => (
                    <option key={format} value={format}>
                      {providerWireFormatLabel(format)}
                    </option>
                  ))}
                </select>
              </div>

              <div className="space-y-1.5">
                <label className="block text-[12px] font-medium text-text-secondary">
                  鉴权方式（Auth Scheme）
                </label>
                <select
                  className={fieldInput}
                  value={draft.authScheme}
                  disabled={busy}
                  onChange={(event) =>
                    onChange({
                      authScheme: event.target.value as ProviderAuthScheme,
                    })
                  }
                >
                  {AUTH_SCHEME_OPTIONS.map((scheme) => (
                    <option key={scheme} value={scheme}>
                      {providerAuthSchemeLabel(scheme)}
                    </option>
                  ))}
                </select>
              </div>
            </div>

            <div className="grid grid-cols-1 gap-3 border-t border-border pt-3 sm:grid-cols-3">
              <label className="flex items-center justify-between gap-3 rounded-lg border border-border bg-surface px-3 py-2">
                <span className="text-[12px] font-medium text-text-primary">
                  Prompt Cache Key
                </span>
                <Switch
                  size="sm"
                  checked={draft.capabilities.promptCacheKey}
                  disabled={busy}
                  ariaLabel="Prompt Cache Key"
                  onChange={(checked) =>
                    onChange({
                      capabilities: {
                        ...draft.capabilities,
                        promptCacheKey: checked,
                      },
                    })
                  }
                />
              </label>

              <label className="flex items-center justify-between gap-3 rounded-lg border border-border bg-surface px-3 py-2">
                <span className="text-[12px] font-medium text-text-primary">
                  Stream Usage
                </span>
                <Switch
                  size="sm"
                  checked={draft.capabilities.streamUsage}
                  disabled={busy}
                  ariaLabel="Stream Usage"
                  onChange={(checked) =>
                    onChange({
                      capabilities: {
                        ...draft.capabilities,
                        streamUsage: checked,
                      },
                    })
                  }
                />
              </label>

              <label className="flex items-center justify-between gap-3 rounded-lg border border-border bg-surface px-3 py-2">
                <span className="text-[12px] font-medium text-text-primary">
                  Strict Tool Use
                </span>
                <Switch
                  size="sm"
                  checked={draft.capabilities.strictToolUse}
                  disabled={busy}
                  ariaLabel="Strict Tool Use"
                  onChange={(checked) =>
                    onChange({
                      capabilities: {
                        ...draft.capabilities,
                        strictToolUse: checked,
                      },
                    })
                  }
                />
              </label>
            </div>

            <div className="space-y-1.5">
              <label className="block text-[12px] font-medium text-text-secondary">
                Prompt Cache Retention
              </label>
              <select
                className={fieldInput}
                value={draft.capabilities.promptCacheRetention ?? ''}
                disabled={busy}
                onChange={(event) => {
                  const value = event.target.value
                  onChange({
                    capabilities: {
                      ...draft.capabilities,
                      promptCacheRetention: value
                        ? (value as PromptCacheRetention)
                        : null,
                    },
                  })
                }}
              >
                {promptCacheRetentionOptionsForWireFormat(draft.wireFormat).map(
                  (option) => (
                    <option key={option.value || 'auto'} value={option.value}>
                      {option.label}
                    </option>
                  )
                )}
              </select>
            </div>
          </div>
        </details>

        <div className="border-t border-border pt-5">
          <ProviderModelsPanel
            savedProfileName={draft.originalName}
            models={draft.models}
            savedModelsById={savedModelsById}
            availableModels={availableModels}
            activeProfile={activeProfile}
            activeModel={activeModel}
            isDirty={isDirty}
            busy={busy}
            fetchingModels={fetchingModels}
            testingModelKey={testingModelKey}
            testResults={testResults}
            onFetchModels={onFetchModels}
            onAddModel={onAddModel}
            onRemoveModel={onRemoveModel}
            onActivateMain={onActivateMain}
            onTestModel={onTestModel}
            onConfigureModel={onConfigureModel}
          />
        </div>
      </div>
    </div>
  )
}
