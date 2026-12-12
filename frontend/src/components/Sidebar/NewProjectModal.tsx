import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import * as api from '../../services/api'
import type { ListDirectoriesResponse } from '../../services/types'
import { cn, errorMessage, projectNameFromDir } from '../../lib/utils'
import { Button, Icon, Input, Modal } from '../ui'

type ModalMode = 'local' | 'manual'

interface NewProjectModalProps {
  onConfirm: (workingDir: string) => Promise<void>
  onStartWithoutProject?: () => Promise<void>
  onCancel: () => void
  canBrowse: boolean
  onSelectDirectory: () => Promise<string | null>
}

export default function NewProjectModal({
  onConfirm,
  onStartWithoutProject,
  onCancel,
  canBrowse,
  onSelectDirectory,
}: NewProjectModalProps) {
  const [mode, setMode] = useState<ModalMode>('local')
  const [path, setPath] = useState('')
  const [submitting, setSubmitting] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const [browserOpen, setBrowserOpen] = useState(false)
  const [listing, setListing] = useState<ListDirectoriesResponse | null>(null)
  const [listingLoading, setListingLoading] = useState(false)
  const [listingError, setListingError] = useState<string | null>(null)
  const [showHidden, setShowHidden] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')

  const [creatingFolder, setCreatingFolder] = useState(false)
  const [newFolderName, setNewFolderName] = useState('')
  const [creatingLoading, setCreatingLoading] = useState(false)
  const mountedRef = useRef(true)
  const loadSeqRef = useRef(0)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      loadSeqRef.current += 1
    }
  }, [])

  const loadDirectory = useCallback(
    async (targetPath?: string, includeHidden?: boolean) => {
      const seq = ++loadSeqRef.current
      setListingLoading(true)
      setListingError(null)
      try {
        const res = await api.listDirectories(
          targetPath,
          includeHidden ?? showHidden
        )
        if (!mountedRef.current || loadSeqRef.current !== seq) return
        setListing(res)
        setSearchQuery('')
      } catch (err) {
        if (!mountedRef.current || loadSeqRef.current !== seq) return
        setListingError(errorMessage(err))
      } finally {
        if (mountedRef.current && loadSeqRef.current === seq) {
          setListingLoading(false)
        }
      }
    },
    [showHidden]
  )

  useEffect(() => {
    const seq = ++loadSeqRef.current
    const preload = async () => {
      try {
        const res = await api.listDirectories(undefined, false)
        if (mountedRef.current && loadSeqRef.current === seq) {
          setListing(res)
        }
      } catch (err) {
        if (mountedRef.current && loadSeqRef.current === seq) {
          setListingError(errorMessage(err))
        }
      }
    }
    void preload()
  }, [])

  const handleOpenBrowser = useCallback(() => {
    const next = !browserOpen
    setBrowserOpen(next)
    if (next && !listing && !listingLoading) {
      void loadDirectory(path.trim() || undefined, showHidden)
    }
  }, [browserOpen, listing, listingLoading, loadDirectory, path, showHidden])

  const handlePrimaryBrowse = useCallback(async () => {
    setError(null)
    if (canBrowse) {
      try {
        const dir = await onSelectDirectory()
        if (mountedRef.current && dir) {
          setPath(dir)
        }
      } catch (err) {
        if (mountedRef.current) {
          setError(errorMessage(err))
        }
      }
      return
    }
    handleOpenBrowser()
  }, [canBrowse, handleOpenBrowser, onSelectDirectory])

  const handleToggleHidden = useCallback(() => {
    const next = !showHidden
    setShowHidden(next)
    void loadDirectory(listing?.currentPath, next)
  }, [listing?.currentPath, loadDirectory, showHidden])

  const handleCreateFolder = useCallback(async () => {
    const parent = listing?.currentPath
    const trimmed = newFolderName.trim()
    if (!parent || !trimmed || creatingLoading) return
    setCreatingLoading(true)
    setListingError(null)
    try {
      const created = await api.createDirectory(parent, trimmed)
      if (!mountedRef.current) return
      setNewFolderName('')
      setCreatingFolder(false)
      setPath(created.path)
      await loadDirectory(created.path, showHidden)
    } catch (err) {
      if (mountedRef.current) {
        setListingError(errorMessage(err))
      }
    } finally {
      if (mountedRef.current) {
        setCreatingLoading(false)
      }
    }
  }, [
    creatingLoading,
    listing?.currentPath,
    loadDirectory,
    newFolderName,
    showHidden,
  ])

  const handleSubmit = useCallback(async () => {
    const trimmed = path.trim()
    if (!trimmed || submitting) return
    setSubmitting(true)
    setError(null)
    try {
      await onConfirm(trimmed)
    } catch (err) {
      if (mountedRef.current) {
        setError(errorMessage(err))
      }
    } finally {
      if (mountedRef.current) {
        setSubmitting(false)
      }
    }
  }, [onConfirm, path, submitting])

  const handleStartWithoutProject = useCallback(async () => {
    if (!onStartWithoutProject || submitting) return
    setSubmitting(true)
    setError(null)
    try {
      await onStartWithoutProject()
    } catch (err) {
      if (mountedRef.current) {
        setError(errorMessage(err))
      }
    } finally {
      if (mountedRef.current) {
        setSubmitting(false)
      }
    }
  }, [onStartWithoutProject, submitting])

  const filteredEntries = useMemo(() => {
    const entries = listing?.entries ?? []
    const q = searchQuery.trim().toLowerCase()
    if (!q) return entries
    return entries.filter((entry) => entry.name.toLowerCase().includes(q))
  }, [listing?.entries, searchQuery])

  const selectedTrimmed = path.trim()

  return (
    <Modal
      title="新建项目"
      className="w-[520px] max-w-[calc(100vw-32px)]"
      onClose={submitting ? () => {} : onCancel}
      closeOnOverlay={!submitting}
    >
      <div className="space-y-4">
        {/* Antigravity 风格分段模式切换栏 */}
        <div
          role="tablist"
          aria-label="项目目录选择方式"
          className="grid grid-cols-2 gap-1 rounded-xl border border-border bg-surface-soft p-1"
        >
          <button
            type="button"
            role="tab"
            aria-selected={mode === 'local'}
            className={cn(
              'inline-flex items-center justify-center gap-2 rounded-lg px-3 py-1.5 text-[13px] font-medium transition-colors',
              mode === 'local'
                ? 'bg-surface text-text-primary shadow-soft'
                : 'text-text-secondary hover:text-text-primary'
            )}
            onClick={() => setMode('local')}
          >
            <Icon name="monitor" size={14} />
            <span>本机目录</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={mode === 'manual'}
            className={cn(
              'inline-flex items-center justify-center gap-2 rounded-lg px-3 py-1.5 text-[13px] font-medium transition-colors',
              mode === 'manual'
                ? 'bg-surface text-text-primary shadow-soft'
                : 'text-text-secondary hover:text-text-primary'
            )}
            onClick={() => setMode('manual')}
          >
            <Icon name="edit" size={14} />
            <span>手动路径</span>
          </button>
        </div>

        {mode === 'local' ? (
          <div className="space-y-3">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[13px] font-medium text-text-secondary">
                选择工作目录
              </span>
              {canBrowse && (
                <button
                  type="button"
                  className="text-[12px] font-medium text-accent transition-opacity hover:opacity-80"
                  onClick={handleOpenBrowser}
                >
                  {browserOpen ? '收起应用内浏览' : '或在应用内浏览 / 新建目录'}
                </button>
              )}
            </div>

            {selectedTrimmed && (
              <div className="flex items-center justify-between gap-3 rounded-xl border border-accent/25 bg-accent-soft/60 px-3.5 py-2.5">
                <div className="flex min-w-0 items-center gap-2.5">
                  <Icon
                    name="folder"
                    size={16}
                    className="shrink-0 text-accent"
                  />
                  <div className="min-w-0">
                    <div className="truncate text-[13px] font-semibold text-text-primary">
                      {projectNameFromDir(selectedTrimmed)}
                    </div>
                    <div
                      className="truncate font-mono text-[12px] text-text-secondary"
                      title={selectedTrimmed}
                    >
                      {selectedTrimmed}
                    </div>
                  </div>
                </div>
                <button
                  type="button"
                  className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-text-muted transition-colors hover:bg-surface/70 hover:text-text-primary"
                  onClick={() => setPath('')}
                  disabled={submitting}
                  aria-label="清除已选目录"
                  title="清除"
                >
                  <Icon name="close" size={14} />
                </button>
              </div>
            )}

            <button
              type="button"
              className="flex w-full items-center justify-center gap-2 rounded-xl border border-border bg-surface-soft px-4 py-2.5 text-[13px] font-medium text-text-primary transition-colors hover:border-border-strong hover:bg-surface-muted disabled:cursor-not-allowed disabled:opacity-50"
              disabled={submitting}
              onClick={() => void handlePrimaryBrowse()}
            >
              <Icon
                name={browserOpen && !canBrowse ? 'chevron-down' : 'plus'}
                size={15}
                className="text-accent"
              />
              <span>
                {canBrowse
                  ? '选择文件夹'
                  : browserOpen
                    ? '收起目录浏览器'
                    : '选择文件夹'}
              </span>
            </button>

            {browserOpen && (
              <div className="space-y-2.5 rounded-xl border border-border bg-surface-soft p-3">
                {/* 快捷根目录跳转 */}
                {listing && listing.roots.length > 0 && (
                  <div className="flex flex-wrap gap-1.5">
                    {listing.roots.map((root) => {
                      const active = listing.currentPath === root.path
                      return (
                        <button
                          key={`${root.label}-${root.path}`}
                          type="button"
                          className={cn(
                            'rounded-md border px-2 py-0.5 text-[12px] font-medium transition-colors',
                            active
                              ? 'border-accent/30 bg-accent-soft text-accent'
                              : 'border-border bg-surface text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                          )}
                          title={root.path}
                          onClick={() => void loadDirectory(root.path)}
                        >
                          {root.label}
                        </button>
                      )
                    })}
                  </div>
                )}

                {/* 当前路径导航与新建文件夹操作 */}
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    className="inline-flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-border bg-surface text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-40"
                    disabled={!listing?.parentPath || listingLoading}
                    onClick={() => {
                      if (listing?.parentPath) {
                        void loadDirectory(listing.parentPath)
                      }
                    }}
                    aria-label="上级目录"
                    title="返回上级目录"
                  >
                    <Icon name="arrow-up" size={14} />
                  </button>
                  <div
                    className="min-w-0 flex-1 truncate rounded-lg border border-border bg-surface px-2.5 py-1.5 font-mono text-[12px] text-text-primary"
                    title={listing?.currentPath ?? ''}
                  >
                    {listing?.currentPath ?? '加载中...'}
                  </div>
                  <button
                    type="button"
                    className={cn(
                      'inline-flex h-8 shrink-0 items-center gap-1 rounded-lg border px-2.5 text-[12px] font-medium transition-colors',
                      creatingFolder
                        ? 'border-accent/30 bg-accent-soft text-accent'
                        : 'border-border bg-surface text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                    )}
                    disabled={!listing || listingLoading}
                    onClick={() => {
                      setCreatingFolder((prev) => !prev)
                      setListingError(null)
                    }}
                    title="在当前目录下新建文件夹"
                  >
                    <Icon name="folder-plus" size={14} />
                    <span>新建</span>
                  </button>
                </div>

                {/* 内联新建文件夹输入行 */}
                {creatingFolder && (
                  <div className="flex items-center gap-1.5 rounded-lg border border-border bg-surface p-1.5">
                    <Input
                      type="text"
                      value={newFolderName}
                      onChange={(e) => setNewFolderName(e.target.value)}
                      placeholder="输入新文件夹名称..."
                      disabled={creatingLoading}
                      className="py-1.5 text-[12px]"
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && !e.nativeEvent.isComposing) {
                          e.preventDefault()
                          void handleCreateFolder()
                        } else if (e.key === 'Escape') {
                          e.preventDefault()
                          e.stopPropagation()
                          e.nativeEvent.stopPropagation()
                          setCreatingFolder(false)
                        }
                      }}
                    />
                    <Button
                      variant="primary"
                      className="shrink-0 px-3 py-1.5 text-[12px]"
                      disabled={!newFolderName.trim() || creatingLoading}
                      onClick={() => void handleCreateFolder()}
                    >
                      {creatingLoading ? '创建中' : '创建'}
                    </Button>
                    <Button
                      variant="secondary"
                      className="shrink-0 px-2.5 py-1.5 text-[12px]"
                      disabled={creatingLoading}
                      onClick={() => {
                        setCreatingFolder(false)
                        setNewFolderName('')
                      }}
                    >
                      取消
                    </Button>
                  </div>
                )}

                {/* 搜索过滤与隐藏目录开关 */}
                <div className="flex items-center gap-2">
                  <div className="relative min-w-0 flex-1">
                    <Icon
                      name="search"
                      size={13}
                      className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-text-muted"
                    />
                    <Input
                      type="text"
                      value={searchQuery}
                      onChange={(e) => setSearchQuery(e.target.value)}
                      placeholder="过滤当前子目录..."
                      className="py-1.5 pl-8 text-[12px]"
                    />
                  </div>
                  <button
                    type="button"
                    className={cn(
                      'shrink-0 rounded-lg border px-2.5 py-1.5 text-[12px] transition-colors',
                      showHidden
                        ? 'border-accent/30 bg-accent-soft text-accent'
                        : 'border-border bg-surface text-text-muted hover:text-text-primary'
                    )}
                    onClick={handleToggleHidden}
                  >
                    隐藏目录
                  </button>
                </div>

                {listingError && (
                  <p className="rounded-lg border border-danger/20 bg-danger-soft px-3 py-2 text-[12px] text-danger">
                    {listingError}
                  </p>
                )}

                {/* 子目录列表 */}
                <div className="max-h-[220px] overflow-y-auto rounded-lg border border-border bg-surface">
                  {listingLoading ? (
                    <div className="flex items-center justify-center gap-2 py-8 text-[13px] text-text-muted">
                      <span className="h-3.5 w-3.5 animate-spin rounded-full border-2 border-border border-t-accent" />
                      <span>读取目录中...</span>
                    </div>
                  ) : filteredEntries.length === 0 ? (
                    <div className="py-8 text-center text-[12px] text-text-muted">
                      {searchQuery.trim()
                        ? '没有匹配的子目录'
                        : '当前目录下没有子文件夹，可直接选择当前目录或新建'}
                    </div>
                  ) : (
                    <div className="divide-y divide-border/60">
                      {filteredEntries.map((entry) => {
                        const isSelected = selectedTrimmed === entry.path
                        return (
                          <div
                            key={entry.path}
                            className={cn(
                              'flex items-center justify-between gap-2 px-2.5 py-1.5 text-[13px] transition-colors',
                              isSelected
                                ? 'bg-accent-soft text-accent'
                                : 'text-text-primary hover:bg-surface-muted'
                            )}
                          >
                            <button
                              type="button"
                              className="flex min-w-0 flex-1 items-center gap-2 py-0.5 text-left outline-none"
                              onClick={() => setPath(entry.path)}
                              onDoubleClick={() => {
                                setPath(entry.path)
                                void loadDirectory(entry.path)
                              }}
                              title={`单击选中，双击进入 ${entry.path}`}
                            >
                              <Icon
                                name="folder"
                                size={15}
                                className={cn(
                                  'shrink-0',
                                  isSelected ? 'text-accent' : 'text-text-muted'
                                )}
                              />
                              <span className="truncate font-medium">
                                {entry.name}
                              </span>
                            </button>
                            <button
                              type="button"
                              className="inline-flex h-6 shrink-0 items-center gap-0.5 rounded px-1.5 text-[12px] text-text-muted transition-colors hover:bg-surface hover:text-text-primary"
                              onClick={() => void loadDirectory(entry.path)}
                              title={`进入 ${entry.name}`}
                            >
                              <span>进入</span>
                              <Icon name="chevron-right" size={12} />
                            </button>
                          </div>
                        )
                      })}
                    </div>
                  )}
                </div>

                {/* 直接选择当前浏览目录 */}
                {listing && (
                  <div className="flex items-center justify-between gap-2 pt-0.5">
                    <span className="text-[12px] text-text-muted">
                      单击选中子文件夹，双击进入下级
                    </span>
                    <button
                      type="button"
                      className="rounded-lg border border-border bg-surface px-2.5 py-1 text-[12px] font-medium text-text-primary transition-colors hover:bg-surface-muted"
                      onClick={() => {
                        setPath(listing.currentPath)
                        setBrowserOpen(false)
                      }}
                    >
                      选择当前目录
                    </button>
                  </div>
                )}
              </div>
            )}
          </div>
        ) : (
          <div className="space-y-3">
            <div>
              <label className="mb-1.5 block text-[13px] font-medium text-text-secondary">
                目录路径
              </label>
              <Input
                type="text"
                value={path}
                onChange={(e) => setPath(e.target.value)}
                placeholder="输入或粘贴绝对路径，如 E:\projects\demo 或 ~/demo"
                disabled={submitting}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !e.nativeEvent.isComposing) {
                    void handleSubmit()
                  }
                }}
              />
            </div>
            {listing && listing.roots.length > 0 && (
              <div>
                <div className="mb-1.5 text-[12px] text-text-muted">
                  快速填充起始路径
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {listing.roots.map((root) => (
                    <button
                      key={`manual-${root.label}-${root.path}`}
                      type="button"
                      className="rounded-md border border-border bg-surface-soft px-2 py-1 text-[12px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
                      onClick={() => setPath(root.path)}
                    >
                      {root.label}
                    </button>
                  ))}
                </div>
              </div>
            )}
          </div>
        )}

        {error && (
          <p className="rounded-lg border border-danger/20 bg-danger-soft px-3 py-2 text-[12px] text-danger">
            {error}
          </p>
        )}

        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border pt-3">
          <div>
            {onStartWithoutProject && (
              <Button
                variant="ghost"
                className="gap-1.5 px-2.5 text-[12.5px] text-text-secondary hover:text-text-primary"
                onClick={() => void handleStartWithoutProject()}
                disabled={submitting}
              >
                <Icon name="chat" size={14} />
                <span>无需项目，直接开始</span>
              </Button>
            )}
          </div>
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              onClick={onCancel}
              disabled={submitting}
            >
              取消
            </Button>
            <Button
              variant="primary"
              onClick={() => void handleSubmit()}
              disabled={!selectedTrimmed || submitting}
            >
              {submitting ? '创建中...' : '创建项目'}
            </Button>
          </div>
        </div>
      </div>
    </Modal>
  )
}
