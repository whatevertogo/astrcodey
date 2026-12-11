import { useEffect, useState, useMemo, useRef } from 'react'
import type { AvailableModel, CurrentModelInfo } from '../../services/types'
import { useDismissOnOutsideClick } from '../../hooks/useDismissOnOutsideClick'
import { providerWireFormatLabel } from '../../lib/providerLabels'
import { cn, errorMessage } from '../../lib/utils'
import { Icon } from '../ui'

type ModelSelectorValue = CurrentModelInfo & { isOverride?: boolean }

interface ModelSelectorProps {
  scopeKey?: string | null
  refreshKey: number
  getCurrentModel: () => Promise<ModelSelectorValue>
  listAvailableModels: () => Promise<AvailableModel[]>
  setModel: (
    profileName: string,
    model: string
  ) => Promise<ModelSelectorValue | void>
  resetToGlobalDefault?: () => Promise<ModelSelectorValue | void>
}

export default function ModelSelector({
  scopeKey,
  refreshKey,
  getCurrentModel,
  listAvailableModels,
  setModel,
  resetToGlobalDefault,
}: ModelSelectorProps) {
  const wrapperRef = useRef<HTMLDivElement>(null)
  const triggerRef = useRef<HTMLButtonElement>(null)
  const [scopedState, setScopedState] = useState<{
    scopeKey: string | null | undefined
    currentModel: ModelSelectorValue | null
    actionError: string | null
  }>({
    scopeKey,
    currentModel: null,
    actionError: null,
  })
  const [options, setOptions] = useState<AvailableModel[]>([])
  const [loading, setLoading] = useState(true)
  const [open, setOpen] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')
  const searchInputRef = useRef<HTMLInputElement>(null)

  if (scopedState.scopeKey !== scopeKey) {
    setScopedState({
      scopeKey,
      currentModel: null,
      actionError: null,
    })
  }

  const currentModel =
    scopedState.scopeKey === scopeKey ? scopedState.currentModel : null
  const actionError =
    scopedState.scopeKey === scopeKey ? scopedState.actionError : null

  useEffect(() => {
    let cancelled = false
    const load = async () => {
      setLoading(true)
      const [optionsResult, currentResult] = await Promise.allSettled([
        listAvailableModels(),
        getCurrentModel(),
      ])
      if (cancelled) return

      if (optionsResult.status === 'fulfilled') {
        setOptions(optionsResult.value)
      } else {
        console.warn('Failed to load available models:', optionsResult.reason)
      }

      if (currentResult.status === 'fulfilled') {
        setScopedState((prev) =>
          prev.scopeKey === scopeKey
            ? { ...prev, currentModel: currentResult.value }
            : prev
        )
      } else {
        console.warn('Failed to load current model:', currentResult.reason)
      }

      setLoading(false)
    }
    void load()
    return () => {
      cancelled = true
    }
  }, [getCurrentModel, listAvailableModels, refreshKey, scopeKey])

  useDismissOnOutsideClick(
    wrapperRef,
    open,
    () => {
      setOpen(false)
      setSearchQuery('')
    },
    { event: 'pointerdown' }
  )

  useEffect(() => {
    if (!open) return
    requestAnimationFrame(() => searchInputRef.current?.focus())
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      event.preventDefault()
      event.stopPropagation()
      setOpen(false)
      setSearchQuery('')
      triggerRef.current?.focus()
    }
    document.addEventListener('keydown', handleKeyDown)
    return () => document.removeEventListener('keydown', handleKeyDown)
  }, [open])

  const groupedOptions = useMemo(() => {
    const q = searchQuery.toLowerCase()
    const groups = new Map<string, AvailableModel[]>()
    for (const opt of options) {
      if (
        q &&
        !opt.modelId.toLowerCase().includes(q) &&
        !opt.profileName.toLowerCase().includes(q)
      )
        continue
      const group = groups.get(opt.profileName) ?? []
      group.push(opt)
      groups.set(opt.profileName, group)
    }
    return Array.from(groups.entries())
  }, [options, searchQuery])

  const handleSelect = async (option: AvailableModel) => {
    const requestScopeKey = scopeKey
    setOpen(false)
    setSearchQuery('')
    setScopedState((prev) =>
      prev.scopeKey === requestScopeKey ? { ...prev, actionError: null } : prev
    )
    try {
      const updated = await setModel(option.profileName, option.modelId)
      setScopedState((prev) =>
        prev.scopeKey === requestScopeKey
          ? { ...prev, currentModel: updated ?? option }
          : prev
      )
    } catch (err) {
      console.error('Failed to update model selection:', err)
      setScopedState((prev) =>
        prev.scopeKey === requestScopeKey
          ? { ...prev, actionError: errorMessage(err) }
          : prev
      )
    }
  }

  const handleResetToGlobalDefault = async () => {
    if (!resetToGlobalDefault) return
    const requestScopeKey = scopeKey
    setOpen(false)
    setSearchQuery('')
    setScopedState((prev) =>
      prev.scopeKey === requestScopeKey ? { ...prev, actionError: null } : prev
    )
    try {
      const updated = await resetToGlobalDefault()
      if (updated) {
        setScopedState((prev) =>
          prev.scopeKey === requestScopeKey
            ? { ...prev, currentModel: updated }
            : prev
        )
      } else {
        const current = await getCurrentModel()
        setScopedState((prev) =>
          prev.scopeKey === requestScopeKey
            ? { ...prev, currentModel: current }
            : prev
        )
      }
    } catch (err) {
      console.error('Failed to reset model to global default:', err)
      setScopedState((prev) =>
        prev.scopeKey === requestScopeKey
          ? { ...prev, actionError: errorMessage(err) }
          : prev
      )
    }
  }

  const isSessionOverride = Boolean(
    resetToGlobalDefault && currentModel?.isOverride
  )

  return (
    <div
      ref={wrapperRef}
      className="relative flex min-w-0 items-center gap-1.5"
    >
      <button
        ref={triggerRef}
        type="button"
        className={cn(
          'flex h-9 items-center gap-1.5 rounded-full px-2.5 text-[13px] transition-colors duration-150 ease-out disabled:cursor-not-allowed disabled:opacity-60',
          open
            ? 'bg-surface-muted text-text-primary'
            : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
        )}
        onClick={() => {
          if (!loading) {
            setScopedState((prev) =>
              prev.scopeKey === scopeKey ? { ...prev, actionError: null } : prev
            )
            setOpen((v) => {
              if (v) setSearchQuery('')
              return !v
            })
          }
        }}
        disabled={loading}
        aria-label="选择模型"
        aria-expanded={open}
        aria-haspopup="listbox"
        title={
          isSessionOverride
            ? '当前会话已单独指定模型（点击可切换或恢复跟随全局默认）'
            : undefined
        }
      >
        <span className="max-w-[140px] truncate font-medium">
          {currentModel?.modelId || (loading ? '加载中...' : '未选择')}
        </span>
        {isSessionOverride && (
          <span className="shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] leading-none font-semibold text-accent-strong">
            本会话
          </span>
        )}
        <Icon
          name="chevron-down"
          size={14}
          className={cn(
            'transition-transform duration-200',
            open && 'rotate-180'
          )}
        />
      </button>

      {actionError && !open && (
        <span
          role="alert"
          className="max-w-[160px] truncate text-[11px] text-danger"
          title={actionError}
        >
          {actionError}
        </span>
      )}

      {open && (
        <div
          role="listbox"
          aria-label="模型列表"
          className="absolute bottom-[calc(100%+8px)] left-0 z-[9999] flex w-[240px] origin-bottom-left flex-col rounded-2xl border border-border bg-surface shadow-soft"
        >
          <div className="p-1.5 border-b border-border">
            <input
              ref={searchInputRef}
              type="text"
              placeholder="搜索模型..."
              className="w-full bg-transparent border-none py-1.5 pl-2 pr-2 text-[13px] text-text-primary focus:outline-none placeholder:text-text-muted"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
          </div>
          <div className="overflow-y-auto p-1.5 max-h-[240px]">
            {isSessionOverride && (
              <div className="mb-1.5 border-b border-border px-1.5 pb-1.5">
                <button
                  type="button"
                  className="flex h-[32px] w-full items-center justify-between rounded-lg px-3 text-left text-[12px] font-medium text-accent transition-colors hover:bg-accent-soft"
                  onClick={() => void handleResetToGlobalDefault()}
                >
                  <span>恢复跟随全局默认</span>
                </button>
              </div>
            )}
            {groupedOptions.length === 0 ? (
              <div className="px-3 py-6 text-center text-[12px] text-text-muted">
                {options.length === 0 ? '未配置模型' : '无结果'}
              </div>
            ) : (
              groupedOptions.map(([profileName, groupOpts], gi) => (
                <div key={profileName} className={gi > 0 ? 'mt-1.5' : ''}>
                  <div className="px-4 py-1.5 text-[11px] font-semibold text-text-muted tracking-wider uppercase select-none">
                    {profileName} ·{' '}
                    {providerWireFormatLabel(groupOpts[0].wireFormat)}
                  </div>
                  <div className="flex flex-col gap-0.5 px-1.5">
                    {groupOpts.map((opt) => {
                      const isActive =
                        currentModel?.profileName === opt.profileName &&
                        currentModel?.modelId === opt.modelId
                      return (
                        <button
                          key={`${opt.profileName}-${opt.modelId}`}
                          type="button"
                          className={cn(
                            'w-full flex items-center justify-between px-3 h-[34px] text-left rounded-lg text-[13px] font-medium transition-all duration-100 ease-out',
                            isActive
                              ? 'bg-accent-soft text-accent-strong border-l-[3px] border-l-accent-strong pl-[9px]'
                              : 'text-text-primary hover:bg-surface-muted'
                          )}
                          onClick={() => void handleSelect(opt)}
                        >
                          <span className="truncate">{opt.modelId}</span>
                          {isActive && (
                            <Icon
                              name="check"
                              size={16}
                              className="shrink-0 text-accent-strong"
                            />
                          )}
                        </button>
                      )
                    })}
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      )}
    </div>
  )
}
