import { useState } from 'react'
import { fieldInput } from '../../../lib/styles'
import type {
  ModelDto,
  UpdateModelOptionsRequest,
} from '../../../services/types'
import { Badge, Button, Drawer } from '../../ui'
import {
  deriveThinkingFormValue,
  effortOptions,
  isToggleOnlyThinking,
  modelLimitSourceTag,
  thinkingFormToRequest,
  type ThinkingFormValue,
} from '../settingsSupport'

interface ModelConfigDrawerProps {
  open: boolean
  profileName: string
  model: ModelDto | null
  busy: boolean
  onClose: () => void
  onSave: (request: UpdateModelOptionsRequest) => Promise<void>
}

const THINKING_MODE_OPTIONS: {
  value: ThinkingFormValue['mode']
  label: string
}[] = [
  { value: 'default', label: '使用模型默认值' },
  { value: 'enabled', label: '启用' },
  { value: 'disabled', label: '关闭' },
]

function ModelConfigDrawerBody({
  profileName,
  model,
  busy,
  onClose,
  onSave,
}: {
  profileName: string
  model: ModelDto
  busy: boolean
  onClose: () => void
  onSave: (request: UpdateModelOptionsRequest) => Promise<void>
}) {
  const [maxTokensInput, setMaxTokensInput] = useState(() =>
    model.maxTokens != null ? String(model.maxTokens) : ''
  )
  const [contextLimitInput, setContextLimitInput] = useState(() =>
    model.contextLimit != null ? String(model.contextLimit) : ''
  )
  const [thinkingForm, setThinkingForm] = useState<ThinkingFormValue>(() =>
    deriveThinkingFormValue(
      model.thinkingCapability,
      model.modelOptions?.thinking
    )
  )
  const [localError, setLocalError] = useState<string | null>(null)

  const capability = model.thinkingCapability
  const acceptsCustomEffort = capability?.allowedEffort == null
  const hasEffort = Boolean(
    capability &&
    (acceptsCustomEffort || (capability.allowedEffort?.length ?? 0) > 0)
  )
  const hasBudget = Boolean(
    capability && (capability.budgetMin != null || capability.budgetMax != null)
  )
  const toggleOnly = isToggleOnlyThinking(capability)
  const options =
    capability?.allowedEffort != null
      ? effortOptions(capability.allowedEffort)
      : []
  const modeOptions = THINKING_MODE_OPTIONS.filter(
    (option) => option.value !== 'disabled' || capability?.canDisable !== false
  )

  const budgetHint = [
    capability?.budgetMin != null ? `最小 ${capability.budgetMin}` : '',
    capability?.budgetMax != null ? `最大 ${capability.budgetMax}` : '',
  ]
    .filter(Boolean)
    .join('，')

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault()
    setLocalError(null)

    const trimmedMax = maxTokensInput.trim()
    let parsedMaxTokens: number | undefined
    if (trimmedMax) {
      const value = Number(trimmedMax)
      if (!Number.isInteger(value) || value <= 0) {
        setLocalError('最大输出 Token 必须是正整数')
        return
      }
      parsedMaxTokens = value
    }

    const trimmedContext = contextLimitInput.trim()
    let parsedContextLimit: number | undefined
    if (trimmedContext) {
      const value = Number(trimmedContext)
      if (!Number.isInteger(value) || value <= 0) {
        setLocalError('上下文窗口上限必须是正整数')
        return
      }
      parsedContextLimit = value
    }

    let thinkingReq: UpdateModelOptionsRequest = {
      profileName,
      modelId: model.id,
    }
    if (capability) {
      try {
        thinkingReq = thinkingFormToRequest(
          profileName,
          model.id,
          thinkingForm,
          capability
        )
      } catch (err) {
        setLocalError(err instanceof Error ? err.message : String(err))
        return
      }
    }

    const request: UpdateModelOptionsRequest = {
      profileName,
      modelId: model.id,
      maxTokens: parsedMaxTokens,
      contextLimit: parsedContextLimit,
      clearMaxTokens: model.maxTokens != null && !trimmedMax,
      clearContextLimit: model.contextLimit != null && !trimmedContext,
      clearThinking: capability ? thinkingForm.mode === 'default' : false,
      thinking: thinkingReq.thinking,
    }

    try {
      await onSave(request)
    } catch (err) {
      setLocalError(err instanceof Error ? err.message : String(err))
    }
  }

  const autoMaxTokensPlaceholder =
    model.maxTokensSource !== 'explicit'
      ? `自动：${model.effectiveMaxTokens.toLocaleString()}（${modelLimitSourceTag(model.maxTokensSource)}）`
      : '留空恢复自动读取'
  const autoContextLimitPlaceholder =
    model.contextLimitSource !== 'explicit'
      ? `自动：${model.effectiveContextLimit.toLocaleString()}（${modelLimitSourceTag(model.contextLimitSource)}）`
      : '留空恢复自动读取'

  return (
    <form
      id="model-config-drawer-form"
      className="space-y-5"
      onSubmit={(event) => void handleSubmit(event)}
    >
      <section className="space-y-3 rounded-xl border border-border bg-surface-soft p-4">
        <div className="flex items-center justify-between">
          <h3 className="text-[13px] font-semibold text-text-primary">
            上下文与输出限制
          </h3>
          <span className="text-[12px] text-text-muted">留空自动读取</span>
        </div>

        <div className="space-y-1.5">
          <label className="block text-[12px] font-medium text-text-secondary">
            最大输出 Token（maxTokens）
          </label>
          <input
            type="number"
            min={1}
            className={fieldInput}
            placeholder={autoMaxTokensPlaceholder}
            value={maxTokensInput}
            disabled={busy}
            onChange={(event) => setMaxTokensInput(event.target.value)}
          />
        </div>

        <div className="space-y-1.5">
          <label className="block text-[12px] font-medium text-text-secondary">
            上下文窗口上限（contextLimit）
          </label>
          <input
            type="number"
            min={1}
            className={fieldInput}
            placeholder={autoContextLimitPlaceholder}
            value={contextLimitInput}
            disabled={busy}
            onChange={(event) => setContextLimitInput(event.target.value)}
          />
        </div>
      </section>

      <section className="space-y-3 rounded-xl border border-border bg-surface-soft p-4">
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-[13px] font-semibold text-text-primary">
            Thinking 推理设置
          </h3>
          {capability ? (
            <Badge variant="accent">
              {toggleOnly ? '支持开关' : '支持强度调节'}
            </Badge>
          ) : (
            <Badge variant="neutral">未声明能力</Badge>
          )}
        </div>

        {capability ? (
          <div className="space-y-3">
            <div className="space-y-1.5">
              <label className="block text-[12px] font-medium text-text-secondary">
                Thinking 模式
              </label>
              <select
                className={fieldInput}
                value={thinkingForm.mode}
                disabled={busy}
                onChange={(event) => {
                  const nextMode = event.target
                    .value as ThinkingFormValue['mode']
                  setThinkingForm({
                    ...thinkingForm,
                    mode: nextMode,
                    effort: nextMode !== 'enabled' ? '' : thinkingForm.effort,
                    budgetTokens:
                      nextMode !== 'enabled' ? '' : thinkingForm.budgetTokens,
                  })
                }}
              >
                {modeOptions.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </div>

            {thinkingForm.mode === 'enabled' && hasEffort && (
              <div className="space-y-1.5">
                <label className="block text-[12px] font-medium text-text-secondary">
                  思考努力层级（effort）
                </label>
                {acceptsCustomEffort ? (
                  <input
                    type="text"
                    className={fieldInput}
                    placeholder="可选，例如 high"
                    value={thinkingForm.effort}
                    disabled={busy}
                    onChange={(event) =>
                      setThinkingForm({
                        ...thinkingForm,
                        effort: event.target.value,
                      })
                    }
                  />
                ) : (
                  <select
                    className={fieldInput}
                    value={thinkingForm.effort}
                    disabled={busy}
                    onChange={(event) =>
                      setThinkingForm({
                        ...thinkingForm,
                        effort: event.target.value,
                      })
                    }
                  >
                    <option value="">请选择</option>
                    {options.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                )}
              </div>
            )}

            {thinkingForm.mode === 'enabled' && hasBudget && (
              <div className="space-y-1.5">
                <label className="block text-[12px] font-medium text-text-secondary">
                  预算 Token（budgetTokens{budgetHint ? ` · ${budgetHint}` : ''}
                  ）
                </label>
                <input
                  type="number"
                  className={fieldInput}
                  placeholder={
                    capability.budgetMax != null
                      ? `最大 ${capability.budgetMax}`
                      : '输入正整数'
                  }
                  min={capability.budgetMin ?? undefined}
                  max={capability.budgetMax ?? undefined}
                  value={thinkingForm.budgetTokens}
                  disabled={busy}
                  onChange={(event) =>
                    setThinkingForm({
                      ...thinkingForm,
                      budgetTokens: event.target.value,
                    })
                  }
                />
              </div>
            )}
          </div>
        ) : (
          <p className="text-[12px] leading-relaxed text-text-muted">
            当前模型未匹配内置 Thinking
            能力目录。若该模型支持扩展思考，可在配置文件中为其显式添加{' '}
            <code className="font-mono">thinkingCapability</code> 覆盖字段。
          </p>
        )}
      </section>

      {localError && (
        <div className="rounded-lg border border-danger/25 bg-danger-soft px-3.5 py-2.5 text-[12px] text-danger">
          {localError}
        </div>
      )}

      <div className="flex justify-end gap-2 pt-1">
        <Button variant="secondary" disabled={busy} onClick={onClose}>
          取消
        </Button>
        <Button type="submit" variant="primary" disabled={busy}>
          {busy ? '保存中...' : '保存参数'}
        </Button>
      </div>
    </form>
  )
}

export function ModelConfigDrawer({
  open,
  profileName,
  model,
  busy,
  onClose,
  onSave,
}: ModelConfigDrawerProps) {
  return (
    <Drawer
      open={open && Boolean(model)}
      title={model?.id ?? ''}
      subtitle={profileName ? `Profile · ${profileName}` : undefined}
      onClose={() => {
        if (!busy) onClose()
      }}
      widthClassName="w-[460px]"
    >
      {model && (
        <ModelConfigDrawerBody
          key={`${profileName}:${model.id}:${model.maxTokens ?? ''}:${model.contextLimit ?? ''}:${JSON.stringify(model.modelOptions?.thinking ?? null)}`}
          profileName={profileName}
          model={model}
          busy={busy}
          onClose={onClose}
          onSave={onSave}
        />
      )}
    </Drawer>
  )
}
