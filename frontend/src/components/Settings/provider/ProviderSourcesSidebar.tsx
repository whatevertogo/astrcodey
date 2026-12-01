import { cn } from '../../../lib/utils'
import { Button, Icon } from '../../ui'
import { profileMonogram } from '../settingsSupport'

export interface ProviderSourceSummary {
  key: string
  savedName?: string
  name: string
  providerKind: string
  baseUrl: string
  modelCount: number
  isDraft: boolean
}

interface ProviderSourcesSidebarProps {
  sources: readonly ProviderSourceSummary[]
  selectedKey: string | null
  activeProfile: string
  activeSmallProfile?: string | null
  disabled: boolean
  onSelect: (key: string) => void
  onOpenAddModal: () => void
  onRequestDelete: (source: ProviderSourceSummary) => void
}

export function ProviderSourcesSidebar({
  sources,
  selectedKey,
  activeProfile,
  activeSmallProfile,
  disabled,
  onSelect,
  onOpenAddModal,
  onRequestDelete,
}: ProviderSourcesSidebarProps) {
  return (
    <aside className="flex min-w-0 flex-col border-b border-border bg-surface-soft/70 lg:border-b-0 lg:border-r">
      <div className="flex items-center justify-between gap-2 border-b border-border px-3.5 py-3">
        <div className="min-w-0">
          <h2 className="truncate text-[13px] font-semibold text-text-primary">
            提供商列表
          </h2>
          <p className="text-[12px] text-text-muted">
            {sources.length} 个已配置来源
          </p>
        </div>
        <Button
          variant="secondary"
          className="h-8 shrink-0 gap-1 px-2.5 text-[12px]"
          disabled={disabled}
          onClick={onOpenAddModal}
        >
          <Icon name="plus" size={13} />
          <span>添加</span>
        </Button>
      </div>

      {/* 移动端快捷切换下拉 */}
      {sources.length > 0 && (
        <div className="border-b border-border p-2.5 lg:hidden">
          <select
            className="h-9 w-full rounded-lg border border-border bg-surface px-2.5 text-[13px] text-text-primary"
            value={selectedKey ?? ''}
            onChange={(event) => onSelect(event.target.value)}
          >
            {sources.map((source) => (
              <option key={source.key} value={source.key}>
                {source.name || '未命名提供商'} ({source.modelCount})
              </option>
            ))}
          </select>
        </div>
      )}

      {sources.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center px-4 py-10 text-center">
          <p className="text-[13px] font-medium text-text-secondary">
            暂无已配置提供商
          </p>
          <p className="mt-1 text-[12px] text-text-muted">
            点击右上角「+ 添加」从模板快速创建
          </p>
        </div>
      ) : (
        <div className="hidden min-h-0 flex-1 flex-col gap-1 overflow-y-auto p-2 lg:flex">
          {sources.map((source) => {
            const selected = source.key === selectedKey
            const isMain = Boolean(
              source.savedName && source.savedName === activeProfile
            )
            const isSmall = Boolean(
              source.savedName && source.savedName === activeSmallProfile
            )

            return (
              <div
                key={source.key}
                className={cn(
                  'group flex items-center gap-2 rounded-xl px-2.5 py-2 transition-colors',
                  selected
                    ? 'bg-accent-soft text-accent'
                    : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                )}
              >
                <button
                  type="button"
                  onClick={() => onSelect(source.key)}
                  className="flex min-w-0 flex-1 items-center gap-2.5 text-left outline-none"
                >
                  <span
                    className={cn(
                      'inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg font-mono text-[12px] font-semibold',
                      selected
                        ? 'bg-surface text-accent'
                        : 'bg-surface text-text-secondary'
                    )}
                  >
                    {profileMonogram(source.providerKind, source.name)}
                  </span>
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <span
                        className={cn(
                          'truncate text-[13px]',
                          selected
                            ? 'font-semibold text-accent'
                            : 'font-medium text-text-primary'
                        )}
                      >
                        {source.name || '未命名提供商'}
                      </span>
                      {source.isDraft && (
                        <span className="shrink-0 rounded bg-warning-soft px-1.5 py-0.5 text-[12px] leading-none font-medium text-warning">
                          未保存
                        </span>
                      )}
                      {isMain && (
                        <span className="shrink-0 rounded bg-success-soft px-1.5 py-0.5 text-[12px] leading-none font-medium text-success">
                          主
                        </span>
                      )}
                      {isSmall && (
                        <span className="shrink-0 rounded bg-surface px-1.5 py-0.5 text-[12px] leading-none font-medium text-text-secondary">
                          小
                        </span>
                      )}
                    </div>
                    <div className="mt-0.5 truncate text-[12px] text-text-muted">
                      {source.baseUrl || '未填 Base URL'} · {source.modelCount}{' '}
                      模型
                    </div>
                  </div>
                </button>

                <button
                  type="button"
                  disabled={disabled}
                  onClick={() => onRequestDelete(source)}
                  aria-label={`删除 ${source.name || '提供商'}`}
                  title={`删除 ${source.name || '提供商'}`}
                  className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-text-muted opacity-0 transition-opacity hover:bg-danger-soft hover:text-danger focus:opacity-100 group-hover:opacity-100 disabled:pointer-events-none"
                >
                  <Icon name="trash" size={14} />
                </button>
              </div>
            )
          })}
        </div>
      )}
    </aside>
  )
}
