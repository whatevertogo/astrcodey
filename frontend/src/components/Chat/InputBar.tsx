import {
  useRef,
  useState,
  useCallback,
  useEffect,
  useMemo,
  type ClipboardEvent,
} from 'react'
import { useAppStore } from '../../store/conversation'
import {
  composerShell,
  composerSubmitButton,
  composerInterruptButton,
  ghostIconButton,
} from '../../lib/styles'
import { cn } from '../../lib/utils'
import ModelSelector from './ModelSelector'
import CommandSelector from './CommandSelector'
import ArgumentCompletionSelector from './ArgumentCompletionSelector'
import MentionSelector from './MentionSelector'
import PendingMessagesPanel from './PendingMessagesPanel'
import ComposerAttachments from './ComposerAttachments'
import type { WorkspaceSearchItemDto } from '../../services/generated'
import {
  MAX_ATTACHMENTS,
  readImageFiles,
  revokeAttachmentPreviews,
} from '../../lib/composerAttachments'
import type {
  CommandCompletionItem,
  ConfigView,
  PromptAttachment,
  SlashCommandInfo,
} from '../../services/types'
import { Icon } from '../ui'
import * as api from '../../services/api'
import {
  canInjectMidTurn,
  effectiveConversationPhase,
  isExecutionPhase,
} from '../../store/phaseHelpers'

interface InputBarProps {
  presentation?: 'docked' | 'hero'
}

interface LineTokenTrigger {
  triggerStart: number
  triggerEnd: number
  query: string
}

interface ArgTrigger {
  commandName: string
  argumentStart: number
  cursorPos: number
  argument: string
}

// Must stay in sync with textarea `max-h-44` (hero) / `max-h-60` (docked).
const HERO_TEXTAREA_MAX_HEIGHT_PX = 176
const DOCKED_TEXTAREA_MAX_HEIGHT_PX = 240

const IGNORED_CURSOR_ACTIVITY_KEYS = new Set([
  'Escape',
  'ArrowUp',
  'ArrowDown',
  'Enter',
  'Tab',
])

function resizeTextarea(
  textarea: HTMLTextAreaElement,
  maxHeightPx: number
): void {
  textarea.style.height = 'auto'
  textarea.style.height = `${Math.min(textarea.scrollHeight, maxHeightPx)}px`
}

function findLineTokenTrigger(
  currentValue: string,
  cursorPos: number,
  prefix: '@' | '/',
  precedingWhitespace: 'any' | 'space' = 'any'
): LineTokenTrigger | null {
  const lineStart = Math.max(
    0,
    currentValue.lastIndexOf('\n', cursorPos - 1) + 1
  )
  const segment = currentValue.slice(lineStart, cursorPos)
  const idx = segment.lastIndexOf(prefix)
  if (idx === -1) return null
  if (idx > 0) {
    const before = segment[idx - 1]
    const validBoundary =
      precedingWhitespace === 'space' ? before === ' ' : /\s/.test(before)
    if (!validBoundary) return null
  }
  const after = segment.slice(idx + 1)
  if (/\s/.test(after)) return null
  return {
    triggerStart: lineStart + idx,
    triggerEnd: cursorPos,
    query: after,
  }
}

type MentionCompletionScope =
  | { kind: 'session'; sessionId: string }
  | { kind: 'draft'; workingDir: string | null }

function fetchMentionCompletions(
  scope: MentionCompletionScope,
  trigger: LineTokenTrigger
) {
  if (scope.kind === 'session') {
    return api.searchWorkspaceFiles(scope.sessionId, trigger.query, 20)
  }
  return api.searchWorkspaceFilesByWorkingDir(
    scope.workingDir,
    trigger.query,
    20
  )
}

function fetchArgCompletions(sessionId: string, trigger: ArgTrigger) {
  return api.completeExtensionCommand(
    sessionId,
    trigger.commandName,
    trigger.argument,
    trigger.cursorPos - trigger.argumentStart
  )
}

function useDebouncedCompletion<TScope, TTrigger, TItem>(options: {
  scopeKey: string | null
  scope: TScope | null
  delayMs: number
  fetchItems: (
    scope: TScope,
    trigger: TTrigger
  ) => Promise<{ items: TItem[]; truncated: boolean }>
}) {
  const { scopeKey, scope, delayMs, fetchItems } = options
  const [trigger, setTrigger] = useState<TTrigger | null>(null)
  const [items, setItems] = useState<TItem[]>([])
  const [truncated, setTruncated] = useState(false)
  const [loading, setLoading] = useState(false)
  const seqRef = useRef(0)

  const [prevScopeKey, setPrevScopeKey] = useState(scopeKey)
  if (prevScopeKey !== scopeKey) {
    setPrevScopeKey(scopeKey)
    setTrigger(null)
    setItems([])
    setTruncated(false)
    setLoading(false)
  }

  useEffect(() => {
    seqRef.current += 1
  }, [scopeKey])

  const close = useCallback(() => {
    seqRef.current += 1
    setTrigger(null)
    setItems([])
    setTruncated(false)
    setLoading(false)
  }, [])

  // 防抖拉取补全候选；序号守卫丢弃过期响应。
  useEffect(() => {
    if (!trigger || !scope) return
    const seq = ++seqRef.current
    const timer = window.setTimeout(() => {
      setLoading(true)
      fetchItems(scope, trigger)
        .then((response) => {
          if (seqRef.current !== seq) return
          setItems(response.items)
          setTruncated(response.truncated)
        })
        .catch(() => {
          if (seqRef.current !== seq) return
          setItems([])
          setTruncated(false)
        })
        .finally(() => {
          if (seqRef.current === seq) setLoading(false)
        })
    }, delayMs)
    return () => window.clearTimeout(timer)
  }, [delayMs, fetchItems, scope, trigger])

  return { trigger, setTrigger, items, truncated, loading, close }
}

export default function InputBar({ presentation = 'docked' }: InputBarProps) {
  const submitPrompt = useAppStore((s) => s.submitPrompt)
  const abortCurrentTurn = useAppStore((s) => s.abortCurrentTurn)
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const draftSession = useAppStore((s) => s.draftSession)
  const composerKey = useAppStore((s) => s.composerKey)
  const setDraftModelOverride = useAppStore((s) => s.setDraftModelOverride)
  const modelRefreshKey = useAppStore((s) => s.modelRefreshKey)
  const bumpModelRefreshKey = useAppStore((s) => s.bumpModelRefreshKey)
  const isCompacting = useAppStore(
    (state) =>
      effectiveConversationPhase(state.control, state.compactSubmitting) ===
      'compacting'
  )
  const isBusy = useAppStore((state) =>
    isExecutionPhase(
      effectiveConversationPhase(state.control, state.compactSubmitting)
    )
  )
  const canInject = useAppStore((state) =>
    canInjectMidTurn(state.control, state.compactSubmitting)
  )
  const retryStatus = useAppStore((state) => state.control?.retryStatus)
  const slashCommands = useAppStore((s) => s.slashCommands)
  const refreshCommands = useAppStore((s) => s.refreshCommands)
  const restorePendingMessage = useAppStore((s) => s.restorePendingMessage)
  const composerDeliveryMode = useAppStore((s) => s.composerDeliveryMode)
  const toggleComposerDeliveryMode = useAppStore(
    (s) => s.toggleComposerDeliveryMode
  )
  const flushPendingQueued = useAppStore((s) => s.flushPendingQueued)

  const [value, setValue] = useState('')
  const [attachments, setAttachments] = useState<PromptAttachment[]>([])
  const [attachmentNotice, setAttachmentNotice] = useState<string | null>(null)
  const [configView, setConfigView] = useState<ConfigView | null>(null)
  const [approvalSaving, setApprovalSaving] = useState(false)
  const attachmentsRef = useRef(attachments)
  const sessionAttachmentsRef = useRef<{
    composerKey: string | null
    attachments: PromptAttachment[]
  }>({
    composerKey,
    attachments: [],
  })
  const [isComposing, setIsComposing] = useState(false)
  const textareaRef = useRef<HTMLTextAreaElement>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)
  const isHero = presentation === 'hero'
  const textareaMaxHeight = isHero
    ? HERO_TEXTAREA_MAX_HEIGHT_PX
    : DOCKED_TEXTAREA_MAX_HEIGHT_PX
  const hasTargetSession = Boolean(activeSessionId || draftSession)
  const canSubmit = hasTargetSession && !isCompacting
  const submitActionLabel = isBusy
    ? composerDeliveryMode === 'queued'
      ? '加入队列'
      : '注入当前 turn'
    : '发送消息'

  // 防止快速连按 Enter / 双击发送产生重复提交
  const submittingRef = useRef(false)
  // Abort 防抖：防止快速多次点击
  const abortDebounceRef = useRef<number | null>(null)
  const abortInProgressRef = useRef(false)

  // ── slash command panel state ──
  const [slashTriggerVisible, setSlashTriggerVisible] = useState(false)
  const [slashQuery, setSlashQuery] = useState('')
  const [slashLoading, setSlashLoading] = useState(false)
  const slashTriggerStartRef = useRef(0)
  const slashTriggerEndRef = useRef(0)

  // ── argument & @ file mention completion state ──
  const draftId = draftSession?.draftId ?? null
  const draftWorkingDir = draftSession?.workingDir ?? null
  const mentionScope = useMemo<MentionCompletionScope | null>(() => {
    if (activeSessionId) {
      return { kind: 'session', sessionId: activeSessionId }
    }
    if (draftId) {
      return { kind: 'draft', workingDir: draftWorkingDir }
    }
    return null
  }, [activeSessionId, draftId, draftWorkingDir])

  const {
    trigger: argTrigger,
    setTrigger: setArgTrigger,
    items: argItems,
    truncated: argTruncated,
    loading: argLoading,
    close: closeArgTrigger,
  } = useDebouncedCompletion<string, ArgTrigger, CommandCompletionItem>({
    scopeKey: activeSessionId,
    scope: activeSessionId,
    delayMs: 250,
    fetchItems: fetchArgCompletions,
  })
  const {
    trigger: mentionTrigger,
    setTrigger: setMentionTrigger,
    items: mentionItems,
    truncated: mentionTruncated,
    loading: mentionLoading,
    close: closeMentionTrigger,
  } = useDebouncedCompletion<
    MentionCompletionScope,
    LineTokenTrigger,
    WorkspaceSearchItemDto
  >({
    scopeKey: composerKey,
    scope: mentionScope,
    delayMs: 140,
    fetchItems: fetchMentionCompletions,
  })

  const [prevComposerKey, setPrevComposerKey] = useState(composerKey)
  if (prevComposerKey !== composerKey) {
    setPrevComposerKey(composerKey)
    setValue('')
    setAttachments([])
    setAttachmentNotice(null)
    setSlashTriggerVisible(false)
    setSlashQuery('')
    setSlashLoading(false)
  }

  useEffect(() => {
    const previous = sessionAttachmentsRef.current
    if (
      previous.composerKey !== composerKey &&
      previous.attachments.length > 0
    ) {
      revokeAttachmentPreviews(previous.attachments)
    }
    sessionAttachmentsRef.current = {
      composerKey,
      attachments,
    }
    attachmentsRef.current = attachments
  }, [composerKey, attachments])

  useEffect(() => {
    if (textareaRef.current) {
      textareaRef.current.style.height = 'auto'
    }
  }, [composerKey])

  useEffect(() => {
    if (!draftSession?.draftId) return
    requestAnimationFrame(() => {
      textareaRef.current?.focus()
    })
  }, [draftSession?.draftId])

  useEffect(() => {
    const textarea = textareaRef.current
    if (!textarea || !textarea.value) return
    resizeTextarea(textarea, textareaMaxHeight)
  }, [textareaMaxHeight])

  useEffect(() => {
    return () => {
      revokeAttachmentPreviews(attachmentsRef.current)
      if (abortDebounceRef.current !== null) {
        clearTimeout(abortDebounceRef.current)
        abortDebounceRef.current = null
      }
    }
  }, [])

  useEffect(() => {
    let cancelled = false
    api
      .getConfig()
      .then((config) => {
        if (!cancelled) setConfigView(config)
      })
      .catch(() => {
        if (!cancelled) setConfigView(null)
      })
    return () => {
      cancelled = true
    }
  }, [modelRefreshKey])

  const closeSlashTrigger = useCallback(() => {
    setSlashTriggerVisible(false)
    setSlashQuery('')
    setSlashLoading(false)
  }, [])

  const insertAtRange = useCallback(
    (
      start: number,
      end: number,
      inserted: string,
      afterInsert?: (nextValue: string, nextCursor: number) => void
    ) => {
      const nextValue = `${value.slice(0, start)}${inserted}${value.slice(end)}`
      const nextCursor = start + inserted.length
      setValue(nextValue)
      requestAnimationFrame(() => {
        const textarea = textareaRef.current
        if (!textarea) return
        textarea.focus()
        textarea.setSelectionRange(nextCursor, nextCursor)
        resizeTextarea(textarea, textareaMaxHeight)
        afterInsert?.(nextValue, nextCursor)
      })
    },
    [textareaMaxHeight, value]
  )

  const handleMentionSelect = useCallback(
    (item: WorkspaceSearchItemDto) => {
      if (!mentionTrigger) return
      closeMentionTrigger()
      insertAtRange(
        mentionTrigger.triggerStart,
        mentionTrigger.triggerEnd,
        `@${item.path} `
      )
    },
    [closeMentionTrigger, insertAtRange, mentionTrigger]
  )

  const updateArgTrigger = useCallback(
    (currentValue: string, cursorPos: number) => {
      if (!activeSessionId) {
        if (argTrigger) closeArgTrigger()
        return
      }
      // 在当前行找到光标前的 `/name args` 参数补全上下文。
      const lineStart = Math.max(
        0,
        currentValue.lastIndexOf('\n', cursorPos - 1) + 1
      )
      const segment = currentValue.slice(lineStart, cursorPos)
      const match = /^\/(\S+)\s+/.exec(segment)
      const command = match
        ? slashCommands.find(
            (c) => c.name.toLowerCase() === match[1].toLowerCase()
          )
        : undefined
      const trigger: ArgTrigger | null =
        match && command?.argumentCompletions
          ? {
              commandName: command.name,
              argumentStart: lineStart + match[0].length,
              cursorPos,
              argument: currentValue.slice(
                lineStart + match[0].length,
                cursorPos
              ),
            }
          : null
      if (
        trigger &&
        argTrigger &&
        trigger.commandName === argTrigger.commandName &&
        trigger.argumentStart === argTrigger.argumentStart &&
        trigger.cursorPos === argTrigger.cursorPos &&
        trigger.argument === argTrigger.argument
      ) {
        return
      }
      if (!trigger) {
        if (argTrigger) closeArgTrigger()
        return
      }
      setArgTrigger(trigger)
    },
    [activeSessionId, slashCommands, argTrigger, closeArgTrigger, setArgTrigger]
  )

  const handleArgSelect = useCallback(
    (item: CommandCompletionItem) => {
      if (!argTrigger) return
      closeArgTrigger()
      insertAtRange(
        argTrigger.argumentStart,
        argTrigger.cursorPos,
        item.insertText
      )
    },
    [argTrigger, closeArgTrigger, insertAtRange]
  )

  const updateSlashTrigger = useCallback(
    (currentValue: string, cursorPos: number) => {
      if (!hasTargetSession) return

      const trigger = findLineTokenTrigger(
        currentValue,
        cursorPos,
        '/',
        'space'
      )
      if (trigger) {
        if (argTrigger) closeArgTrigger()
        if (mentionTrigger) closeMentionTrigger()
        slashTriggerStartRef.current = trigger.triggerStart
        slashTriggerEndRef.current = trigger.triggerEnd
        setSlashQuery(trigger.query)
        if (!slashTriggerVisible) {
          setSlashLoading(true)
          setSlashTriggerVisible(true)
        }
        return
      }

      if (slashTriggerVisible) {
        closeSlashTrigger()
      }

      const mention = findLineTokenTrigger(currentValue, cursorPos, '@')
      if (mention) {
        if (argTrigger) closeArgTrigger()
        if (
          mentionTrigger &&
          mention.triggerStart === mentionTrigger.triggerStart &&
          mention.triggerEnd === mentionTrigger.triggerEnd &&
          mention.query === mentionTrigger.query
        ) {
          return
        }
        setMentionTrigger(mention)
        return
      }
      if (mentionTrigger) {
        closeMentionTrigger()
      }

      updateArgTrigger(currentValue, cursorPos)
    },
    [
      hasTargetSession,
      argTrigger,
      closeArgTrigger,
      closeMentionTrigger,
      closeSlashTrigger,
      mentionTrigger,
      setMentionTrigger,
      slashTriggerVisible,
      updateArgTrigger,
    ]
  )

  // ── fetch commands when panel opens ──
  useEffect(() => {
    if (!slashTriggerVisible || !hasTargetSession) return

    let active = true
    void refreshCommands().finally(() => {
      if (active) setSlashLoading(false)
    })

    return () => {
      active = false
    }
  }, [composerKey, hasTargetSession, refreshCommands, slashTriggerVisible])

  const handleSlashCommandSelect = useCallback(
    (option: SlashCommandInfo) => {
      closeSlashTrigger()
      // 选中命令后立即检测参数补全上下文（如 /goal、/reviewnow）。
      insertAtRange(
        slashTriggerStartRef.current,
        slashTriggerEndRef.current,
        `/${option.name} `,
        updateArgTrigger
      )
    },
    [closeSlashTrigger, insertAtRange, updateArgTrigger]
  )

  const handleInput = useCallback(
    (event: React.ChangeEvent<HTMLTextAreaElement>) => {
      const nextValue = event.target.value
      setValue(nextValue)
      const textarea = textareaRef.current
      if (!textarea) return
      resizeTextarea(textarea, textareaMaxHeight)
      updateSlashTrigger(nextValue, textarea.selectionStart)
    },
    [textareaMaxHeight, updateSlashTrigger]
  )

  const handleCursorActivity = useCallback(() => {
    const textarea = textareaRef.current
    if (!textarea) return
    updateSlashTrigger(value, textarea.selectionStart)
  }, [updateSlashTrigger, value])

  const handleKeyUp = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (IGNORED_CURSOR_ACTIVITY_KEYS.has(event.key)) return
      handleCursorActivity()
    },
    [handleCursorActivity]
  )

  const addAttachments = useCallback((incoming: PromptAttachment[]) => {
    if (incoming.length === 0) return
    setAttachments((current) => {
      const merged = [...current, ...incoming]
      if (merged.length <= MAX_ATTACHMENTS) return merged
      revokeAttachmentPreviews(merged.slice(MAX_ATTACHMENTS))
      return merged.slice(0, MAX_ATTACHMENTS)
    })
  }, [])

  const addImageFiles = useCallback(
    async (files: File[]) => {
      const { attachments: incoming, rejected } = await readImageFiles(
        files,
        Math.max(0, MAX_ATTACHMENTS - attachmentsRef.current.length)
      )
      addAttachments(incoming)
      setAttachmentNotice(rejected.length > 0 ? rejected.join('；') : null)
    },
    [addAttachments]
  )

  const removeAttachment = useCallback((id: string) => {
    setAttachments((current) => {
      const target = current.find((item) => item.id === id)
      if (target) URL.revokeObjectURL(target.previewUrl)
      return current.filter((item) => item.id !== id)
    })
  }, [])

  const handleAttachFromPicker = useCallback(
    (event: React.ChangeEvent<HTMLInputElement>) => {
      const files = Array.from(event.target.files ?? [])
      void addImageFiles(files)
      event.target.value = ''
    },
    [addImageFiles]
  )

  const toggleApprovalMode = useCallback(async () => {
    if (!configView || approvalSaving) return

    const nextApprovalMode =
      configView.approvalMode === 'yolo' ? 'manual' : 'yolo'
    setApprovalSaving(true)
    try {
      await api.updateActiveSelection(
        configView.activeProfile,
        configView.activeModel,
        nextApprovalMode
      )
      setConfigView({ ...configView, approvalMode: nextApprovalMode })
      bumpModelRefreshKey()
    } catch (err) {
      console.error('update approval mode failed:', err)
    } finally {
      setApprovalSaving(false)
    }
  }, [approvalSaving, bumpModelRefreshKey, configView])

  const getScopedCurrentModel = useCallback(async () => {
    const current = useAppStore.getState()
    if (current.activeSessionId) {
      return api.getSessionModel(current.activeSessionId)
    }
    const override = current.draftSession?.modelOverride
    if (override) {
      const models = await api.listModels().catch(() => [])
      const matched = models.find(
        (item) =>
          item.profileName === override.profileName &&
          item.modelId === override.modelId
      )
      if (matched) {
        return { ...matched, isOverride: true }
      }
      const fallback = await api.getCurrentModel()
      return {
        ...fallback,
        profileName: override.profileName,
        modelId: override.modelId,
        isOverride: true,
      }
    }
    return api.getCurrentModel()
  }, [])

  const setScopedModel = useCallback(
    async (profileName: string, model: string) => {
      const current = useAppStore.getState()
      if (current.activeSessionId) {
        return api.configureSessionModel(current.activeSessionId, {
          profileName,
          modelId: model,
        })
      }
      if (current.draftSession) {
        setDraftModelOverride({ profileName, modelId: model })
        const models = await api.listModels().catch(() => [])
        const matched = models.find(
          (item) => item.profileName === profileName && item.modelId === model
        )
        if (matched) {
          return { ...matched, isOverride: true }
        }
        const fallback = await api.getCurrentModel()
        return {
          ...fallback,
          profileName,
          modelId: model,
          isOverride: true,
        }
      }
      await api.updateActiveSelection(
        profileName,
        model,
        configView?.approvalMode ?? 'manual'
      )
      bumpModelRefreshKey()
    },
    [bumpModelRefreshKey, configView?.approvalMode, setDraftModelOverride]
  )

  const resetSessionModelToDefault = useCallback(async () => {
    const current = useAppStore.getState()
    if (current.activeSessionId) {
      return api.configureSessionModel(current.activeSessionId, {
        inheritDefault: true,
      })
    }
    if (current.draftSession) {
      setDraftModelOverride(null)
      return api.getCurrentModel()
    }
  }, [setDraftModelOverride])

  const handlePaste = useCallback(
    (event: ClipboardEvent<HTMLTextAreaElement>) => {
      const items = event.clipboardData?.items
      if (!items) return
      const files: File[] = []
      for (const item of items) {
        if (item.kind !== 'file') continue
        const file = item.getAsFile()
        if (file && (!file.type || file.type.startsWith('image/')))
          files.push(file)
      }
      if (files.length === 0) return
      event.preventDefault()
      void addImageFiles(files)
    },
    [addImageFiles]
  )

  const submit = useCallback(async () => {
    if (submittingRef.current) return
    const trimmed = value.trim()
    const submitComposerKey = composerKey
    const submittedAttachments = attachments
    if (
      (!trimmed && submittedAttachments.length === 0) ||
      !hasTargetSession ||
      !canSubmit
    ) {
      return
    }
    submittingRef.current = true
    closeSlashTrigger()
    closeArgTrigger()
    closeMentionTrigger()
    try {
      const delivery = await submitPrompt(trimmed, submittedAttachments)
      if (!delivery) return
      if (delivery !== 'queued') {
        revokeAttachmentPreviews(submittedAttachments)
      }
      if (useAppStore.getState().composerKey !== submitComposerKey) {
        return
      }
      const submittedIds = new Set(
        submittedAttachments.map((attachment) => attachment.id)
      )
      setAttachments((current) =>
        current.filter((attachment) => !submittedIds.has(attachment.id))
      )
      setAttachmentNotice(null)
      setValue((current) => (current.trim() === trimmed ? '' : current))
      if (textareaRef.current) {
        textareaRef.current.style.height = 'auto'
      }
    } finally {
      submittingRef.current = false
    }
  }, [
    value,
    attachments,
    composerKey,
    hasTargetSession,
    canSubmit,
    submitPrompt,
    closeSlashTrigger,
    closeArgTrigger,
    closeMentionTrigger,
  ])

  const handleKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // 当命令面板可见时，放行导航键给 CommandSelector 的全局监听
      if (slashTriggerVisible) {
        switch (event.key) {
          case 'Escape':
            event.preventDefault()
            closeSlashTrigger()
            return
          case 'ArrowUp':
          case 'ArrowDown':
            event.preventDefault()
            return
        }
      }

      // 参数补全面板可见时：Escape 关闭，导航键交给面板；Tab/Enter 由
      // ArgumentCompletionSelector 的 capture 监听插入候选。
      if (argTrigger) {
        if (event.key === 'Escape') {
          event.preventDefault()
          closeArgTrigger()
          return
        }
        if (
          argItems.length > 0 &&
          (event.key === 'ArrowUp' || event.key === 'ArrowDown')
        ) {
          event.preventDefault()
          return
        }
      }

      if (mentionTrigger) {
        if (event.key === 'Escape') {
          event.preventDefault()
          closeMentionTrigger()
          return
        }
        if (
          mentionItems.length > 0 &&
          (event.key === 'ArrowUp' ||
            event.key === 'ArrowDown' ||
            event.key === 'Enter' ||
            event.key === 'Tab')
        ) {
          event.preventDefault()
          return
        }
      }

      if (
        event.key === 'Enter' &&
        !event.shiftKey &&
        !isComposing &&
        // WebKit(macOS Tauri = WKWebView)会在 compositionend 之后补发一次
        // keydown(Enter, keyCode 229)，此时 React 状态已复位，必须靠原生标志/键码拦截
        !event.nativeEvent.isComposing &&
        event.keyCode !== 229
      ) {
        event.preventDefault()
        submit().catch((err) => console.error('submit failed:', err))
      }
    },
    [
      submit,
      isComposing,
      slashTriggerVisible,
      closeSlashTrigger,
      argTrigger,
      argItems.length,
      closeArgTrigger,
      mentionTrigger,
      mentionItems.length,
      closeMentionTrigger,
    ]
  )

  // Abort 防抖处理：500ms 内只允许一次 abort 调用
  const handleAbort = useCallback(() => {
    if (abortInProgressRef.current) return

    abortInProgressRef.current = true
    abortCurrentTurn().finally(() => {
      // 500ms 后重置，允许再次 abort
      if (abortDebounceRef.current) {
        clearTimeout(abortDebounceRef.current)
      }
      abortDebounceRef.current = window.setTimeout(() => {
        abortInProgressRef.current = false
        abortDebounceRef.current = null
      }, 500)
    })
  }, [abortCurrentTurn])

  useEffect(() => {
    if (isBusy) return
    void flushPendingQueued()
  }, [isBusy, flushPendingQueued])

  const approvalMode = configView?.approvalMode ?? null
  const approvalLabel =
    approvalMode === 'yolo'
      ? '自动批准 (YOLO)'
      : approvalMode === 'manual'
        ? '手动确认'
        : '审批模式'
  const isCompletionOpen = Boolean(
    hasTargetSession &&
    (slashTriggerVisible || (activeSessionId && argTrigger) || mentionTrigger)
  )

  return (
    <div
      className={cn(
        'shrink-0',
        isHero
          ? 'w-full'
          : 'bg-gradient-to-t from-panel-bg via-panel-bg to-panel-bg/0 px-[var(--layout-page-padding-x)] pb-3 pt-2'
      )}
    >
      <div
        className={cn(
          'mx-auto w-full',
          isHero
            ? 'max-w-[var(--layout-hero-composer-max-width)]'
            : 'max-w-[var(--layout-content-max-width)]'
        )}
      >
        <PendingMessagesPanel
          canInject={canInject}
          onEdit={(message) => {
            const remaining = MAX_ATTACHMENTS - attachmentsRef.current.length
            if (message.attachments.length > remaining) {
              setAttachmentNotice(
                `该排队消息包含 ${message.attachments.length} 张图片，composer 仅剩 ${Math.max(0, remaining)} 个附件位；先移除部分图片再编辑`
              )
              return
            }
            const restored = restorePendingMessage(message.id)
            if (!restored) return
            setValue(restored.text)
            if (restored.attachments.length > 0) {
              addAttachments(restored.attachments)
            }
            setAttachmentNotice(null)
            requestAnimationFrame(() => {
              const textarea = textareaRef.current
              if (!textarea) return
              textarea.focus()
              resizeTextarea(textarea, textareaMaxHeight)
            })
          }}
        />
        {retryStatus ? (
          <div
            className="mb-1.5 flex items-center gap-2 px-1 text-[12px] text-warning"
            role="status"
            aria-live="polite"
          >
            <Icon name="retry" size={14} />
            <span>
              {retryStatus.status == null
                ? '连接中断'
                : `远端 ${retryStatus.status}`}{' '}
              · 重试 {retryStatus.attempt}/{retryStatus.maxRetries} · 退避{' '}
              {(retryStatus.delayMs / 1000).toFixed(1)} 秒
            </span>
          </div>
        ) : null}
        <div className="relative w-full">
          <div className={cn(composerShell, 'relative z-10')}>
            <div
              className={cn(
                'relative',
                isHero ? 'px-4 pb-2.5 pt-3.5' : 'px-3.5 pb-2 pt-3'
              )}
            >
              <ComposerAttachments
                attachments={attachments}
                onRemove={removeAttachment}
              />
              {attachmentNotice ? (
                <p className="mb-2 text-[12px] text-warning">
                  {attachmentNotice}
                </p>
              ) : null}
              <textarea
                ref={textareaRef}
                className={cn(
                  'w-full resize-none overflow-y-auto border-0 bg-transparent p-0 text-text-primary placeholder:text-text-muted focus:outline-none disabled:cursor-not-allowed disabled:opacity-60',
                  isHero
                    ? 'mb-3.5 max-h-44 min-h-10 text-[15px] leading-[1.55]'
                    : 'mb-2 max-h-60 min-h-8 text-[14px] leading-[1.55]'
                )}
                placeholder={
                  isHero
                    ? '输入任务或问题，@ 引用文件，/ 执行命令…'
                    : '输入问题，@ 引用文件，/ 执行命令…'
                }
                value={value}
                rows={1}
                role="combobox"
                aria-haspopup="listbox"
                aria-autocomplete="list"
                aria-expanded={isCompletionOpen}
                onChange={handleInput}
                onClick={handleCursorActivity}
                onKeyDown={handleKeyDown}
                onKeyUp={handleKeyUp}
                onCompositionStart={() => setIsComposing(true)}
                onCompositionEnd={() => setIsComposing(false)}
                onPaste={handlePaste}
                disabled={!hasTargetSession}
              />
              <input
                ref={fileInputRef}
                type="file"
                accept="image/*"
                multiple
                className="hidden"
                onChange={handleAttachFromPicker}
              />
              <div className="flex min-h-8 items-center justify-between gap-2">
                <div className="flex min-w-0 shrink items-center gap-1.5">
                  <button
                    type="button"
                    className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
                    onClick={() => fileInputRef.current?.click()}
                    aria-label="添加图片"
                    title="添加图片"
                    disabled={!hasTargetSession}
                  >
                    <Icon name="plus" size={16} />
                  </button>
                  <ModelSelector
                    scopeKey={composerKey ?? 'global'}
                    refreshKey={modelRefreshKey}
                    getCurrentModel={getScopedCurrentModel}
                    listAvailableModels={api.listModels}
                    setModel={setScopedModel}
                    resetToGlobalDefault={
                      hasTargetSession ? resetSessionModelToDefault : undefined
                    }
                  />
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <button
                    type="button"
                    className={cn(
                      'inline-flex h-7 shrink-0 items-center gap-1 rounded-md px-2 text-[12px] font-medium transition-colors hover:bg-surface-muted disabled:cursor-not-allowed disabled:opacity-60',
                      approvalMode === 'yolo'
                        ? 'text-accent'
                        : 'text-text-secondary'
                    )}
                    onClick={() => void toggleApprovalMode()}
                    disabled={!configView || approvalSaving}
                    aria-label="切换工具审批模式"
                    title={
                      approvalMode === 'yolo'
                        ? '当前为自动批准 (YOLO)，点击切换为手动确认；完整沙箱隔离请在「沙箱与权限」配置'
                        : '当前为手动确认，点击切换为自动批准 (YOLO)；完整沙箱隔离请在「沙箱与权限」配置'
                    }
                  >
                    <Icon name="shield" size={13} />
                    {approvalLabel}
                  </button>
                  {isBusy && (
                    <button
                      type="button"
                      className={cn(
                        ghostIconButton,
                        'gap-1 px-2 py-1 text-[11.5px]',
                        composerDeliveryMode === 'inject' && 'text-accent',
                        composerDeliveryMode === 'inject' &&
                          !canInject &&
                          'opacity-50'
                      )}
                      onClick={toggleComposerDeliveryMode}
                      aria-label={
                        composerDeliveryMode === 'queued'
                          ? '切换为 inject'
                          : '切换为 queue'
                      }
                      title={
                        composerDeliveryMode === 'queued'
                          ? '下一条：Queue（默认）'
                          : canInject
                            ? '下一条：Inject 到当前 turn'
                            : 'Inject 需要 Agent 正在运行'
                      }
                    >
                      <Icon name="send" size={12} />
                      <span className="font-medium">
                        {composerDeliveryMode === 'queued' ? 'Queue' : 'Inject'}
                      </span>
                    </button>
                  )}
                  {isBusy && (
                    <button
                      className={composerInterruptButton}
                      type="button"
                      onClick={handleAbort}
                      disabled={isCompacting}
                    >
                      {isCompacting ? (
                        <span className="inline-flex items-center gap-1.5">
                          <span className="h-3 w-3 animate-spin rounded-full border-2 border-current border-t-transparent" />
                          压缩中
                        </span>
                      ) : (
                        'Stop'
                      )}
                    </button>
                  )}
                  <button
                    className={cn(composerSubmitButton)}
                    type="button"
                    onClick={() => void submit()}
                    disabled={
                      (!value.trim() && attachments.length === 0) ||
                      !hasTargetSession ||
                      !canSubmit
                    }
                    aria-label={submitActionLabel}
                    title={submitActionLabel}
                  >
                    <Icon name="send" size={13} />
                  </button>
                </div>
              </div>
            </div>
          </div>
          {hasTargetSession && slashTriggerVisible && (
            <CommandSelector
              key={composerKey ?? 'composer'}
              visible={slashTriggerVisible}
              options={slashCommands}
              loading={slashLoading}
              query={slashQuery}
              onSelect={handleSlashCommandSelect}
              onClose={closeSlashTrigger}
            />
          )}
          {activeSessionId && argTrigger && (
            <ArgumentCompletionSelector
              visible={true}
              items={argItems}
              loading={argLoading}
              truncated={argTruncated}
              onSelect={handleArgSelect}
              onClose={closeArgTrigger}
            />
          )}
          {hasTargetSession && mentionTrigger && (
            <MentionSelector
              visible={true}
              items={mentionItems}
              loading={mentionLoading}
              truncated={mentionTruncated}
              onSelect={handleMentionSelect}
              onClose={closeMentionTrigger}
            />
          )}
        </div>
      </div>
    </div>
  )
}
