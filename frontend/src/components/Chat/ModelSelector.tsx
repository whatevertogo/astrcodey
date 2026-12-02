import { useEffect, useState, useMemo, useRef } from 'react'
import type { AvailableModel, CurrentModelInfo } from '../../services/types'
import { providerWireFormatLabel } from '../../lib/providerLabels'
import { cn } from '../../lib/utils'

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
  const [currentModel, setCurrentModel] = useState<ModelSelectorValue | null>(
    null
  )
  const [options, setOptions] = useState<AvailableModel[]>([])
  const [loading, setLoading] = useState(true)
  const [open, setOpen] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')
  const searchInputRef = useRef<HTMLInputElement>(null)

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
        setCurrentModel(currentResult.value)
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

  useEffect(() => {
    if (!open) return
    const handlePointerDown = (e: PointerEvent) => {
      if (
        wrapperRef.current &&
        !wrapperRef.current.contains(e.target as Node)
      ) {
        setOpen(false)
        setSearchQuery('')
      }
    }
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setOpen(false)
        setSearchQuery('')
      }
    }
    document.addEventListener('pointerdown', handlePointerDown)
    window.addEventListener('keydown', handleKeyDown)
    requestAnimationFrame(() => searchInputRef.current?.focus())
    return () => {
      document.removeEventListener('pointerdown', handlePointerDown)
      window.removeEventListener('keydown', handleKeyDown)
    }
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
    setOpen(false)
    setSearchQuery('')
    try {
      const updated = await setModel(option.profileName, option.modelId)
      setCurrentModel(updated ?? option)
    } catch {
      /* error silently */
    }
  }

  const handleResetToGlobalDefault = async () => {
    if (!resetToGlobalDefault) return
    setOpen(false)
    setSearchQuery('')
    try {
      const updated = await resetToGlobalDefault()
      if (updated) {
        setCurrentModel(updated)
      } else {
        setCurrentModel(await getCurrentModel())
      }
    } catch {
      /* error silently */
    }
  }

  const isSessionOverride = Boolean(
    resetToGlobalDefault && currentModel?.isOverride
  )

  return (
    <div ref={wrapperRef} className="relative">
      <button
        type="button"
        className={cn(
          'flex h-9 items-center gap-1.5 rounded-full px-2.5 text-[13px] transition-colors duration-150 ease-out disabled:cursor-not-allowed disabled:opacity-60',
          open
            ? 'bg-surface-muted text-text-primary'
            : 'text-text-secondary hover:bg-surface-muted hover:text-text-primary'
        )}
        onClick={() => {
          if (!loading) {
            setOpen((v) => {
              if (v) setSearchQuery('')
              return !v
            })
          }
        }}
        disabled={loading}
        aria-label="选择模型"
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
        <svg
          className={`w-3.5 h-3.5 transition-transform duration-200 ${open ? 'rotate-180' : ''}`}
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <polyline points="6 9 12 15 18 9" />
        </svg>
      </button>

      {open && (
        <div className="absolute bottom-[calc(100%+8px)] left-0 z-[9999] flex w-[240px] origin-bottom-left flex-col rounded-2xl border border-border bg-surface shadow-soft animate-in fade-in zoom-in-95 duration-100">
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
                            <svg
                              className="w-4 h-4 text-accent-strong shrink-0"
                              viewBox="0 0 24 24"
                              fill="none"
                              stroke="currentColor"
                              strokeWidth="2.5"
                              strokeLinecap="round"
                              strokeLinejoin="round"
                            >
                              <polyline points="20 6 9 17 4 12" />
                            </svg>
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
