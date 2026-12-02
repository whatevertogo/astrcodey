import { useMemo, useState } from 'react'
import { providerWireFormatLabel } from '../../../lib/providerLabels'
import { fieldInput } from '../../../lib/styles'
import type { ProviderSpecView } from '../../../services/types'
import { Badge, Button, Icon, Modal } from '../../ui'
import { profileMonogram } from '../settingsSupport'

interface AddProviderModalProps {
  open: boolean
  providers: readonly ProviderSpecView[]
  onSelectPreset: (provider: ProviderSpecView) => void
  onSelectCustom: () => void
  onClose: () => void
}

export function AddProviderModal({
  open,
  providers,
  onSelectPreset,
  onSelectCustom,
  onClose,
}: AddProviderModalProps) {
  const [search, setSearch] = useState('')

  const filteredProviders = useMemo(() => {
    const keyword = search.trim().toLowerCase()
    if (!keyword) return providers
    return providers.filter((provider) => {
      const haystack = [
        provider.id,
        provider.displayName,
        provider.providerKind,
        provider.defaultModel,
        ...provider.apiKeyEnvVars,
        ...provider.endpoints.map((ep) => ep.baseUrl ?? ep.label),
      ]
        .join(' ')
        .toLowerCase()
      return haystack.includes(keyword)
    })
  }, [providers, search])

  if (!open) return null

  return (
    <Modal
      title="添加模型提供商"
      onClose={() => {
        setSearch('')
        onClose()
      }}
      className="w-[740px] max-w-[94vw]"
    >
      <div className="space-y-4">
        <div className="relative">
          <Icon
            name="search"
            size={15}
            className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-text-muted"
          />
          <input
            type="search"
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            placeholder="搜索提供商（如 OpenAI、Anthropic、DeepSeek、Qwen）..."
            className={`${fieldInput} pl-9`}
            autoFocus
          />
        </div>

        <div className="max-h-[420px] space-y-4 overflow-y-auto pr-1">
          {filteredProviders.length > 0 && (
            <section className="space-y-2">
              <div className="flex items-center justify-between text-[12px] font-medium text-text-muted">
                <span>内置提供商预设</span>
                <span>{filteredProviders.length}</span>
              </div>
              <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
                {filteredProviders.map((provider) => {
                  const defaultEndpoint =
                    provider.endpoints.find((ep) => ep.isDefault) ??
                    provider.endpoints[0]
                  return (
                    <button
                      key={provider.id}
                      type="button"
                      onClick={() => {
                        setSearch('')
                        onSelectPreset(provider)
                      }}
                      className="flex flex-col items-start gap-2 rounded-xl border border-border bg-surface-soft p-3.5 text-left transition-colors hover:border-accent/40 hover:bg-surface-muted"
                    >
                      <div className="flex w-full items-center gap-2.5">
                        <span className="inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-accent-soft font-mono text-[12px] font-semibold text-accent">
                          {profileMonogram(
                            provider.providerKind,
                            provider.displayName
                          )}
                        </span>
                        <div className="min-w-0 flex-1">
                          <div className="truncate text-[13px] font-semibold text-text-primary">
                            {provider.displayName}
                          </div>
                          <div className="truncate text-[12px] text-text-muted">
                            {providerWireFormatLabel(provider.wireFormat)}
                          </div>
                        </div>
                      </div>
                      <div
                        className={
                          defaultEndpoint?.baseUrl
                            ? 'w-full truncate font-mono text-[12px] text-text-secondary'
                            : 'w-full truncate text-[12px] text-text-muted'
                        }
                      >
                        {defaultEndpoint?.baseUrl ?? '自定义 Base URL'}
                      </div>
                      <div className="flex flex-wrap gap-1.5">
                        <Badge variant="neutral">{provider.defaultModel}</Badge>
                        {provider.apiKeyEnvVars[0] && (
                          <Badge variant="neutral">
                            {provider.apiKeyEnvVars[0]}
                          </Badge>
                        )}
                      </div>
                    </button>
                  )
                })}
              </div>
            </section>
          )}

          <section className="space-y-2">
            <div className="text-[12px] font-medium text-text-muted">
              自定义接入
            </div>
            <button
              type="button"
              onClick={() => {
                setSearch('')
                onSelectCustom()
              }}
              className="flex w-full items-center justify-between gap-3 rounded-xl border border-dashed border-border-strong bg-surface-soft px-4 py-3 text-left transition-colors hover:border-accent/50 hover:bg-surface-muted"
            >
              <div className="flex min-w-0 items-center gap-3">
                <span className="inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-surface text-text-secondary">
                  <Icon name="plus" size={16} />
                </span>
                <div className="min-w-0">
                  <div className="text-[13px] font-semibold text-text-primary">
                    自定义兼容提供商
                  </div>
                  <div className="text-[12px] text-text-muted">
                    自由指定 Profile 名称、Base URL、协议格式（OpenAI /
                    Anthropic）与鉴权头
                  </div>
                </div>
              </div>
              <Badge variant="neutral">自定义</Badge>
            </button>
          </section>
        </div>

        <div className="flex justify-end border-t border-border pt-3">
          <Button
            variant="secondary"
            onClick={() => {
              setSearch('')
              onClose()
            }}
          >
            关闭
          </Button>
        </div>
      </div>
    </Modal>
  )
}
