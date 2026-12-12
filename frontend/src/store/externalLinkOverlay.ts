import { create } from 'zustand'
import { formatMarkdownLink, type ExternalLinkInfo } from '../lib/externalLinks'
import { getHostBridge } from '../lib/hostBridge'

export interface LinkContextMenuState {
  link: ExternalLinkInfo
  label?: string
  x: number
  y: number
}

export interface LinkFeedbackState {
  id: number
  tone: 'success' | 'error'
  message: string
  detail?: string
}

export interface ExternalLinkOverlayState {
  hoveredLink: ExternalLinkInfo | null
  contextMenu: LinkContextMenuState | null
  feedback: LinkFeedbackState | null

  setHoveredLink: (link: ExternalLinkInfo | null) => void
  clearHoveredLink: (href: string) => void
  openContextMenu: (menu: LinkContextMenuState) => void
  closeContextMenu: () => void
  showFeedback: (
    tone: 'success' | 'error',
    message: string,
    detail?: string
  ) => void
  clearFeedback: () => void
  openExternalLink: (link: ExternalLinkInfo) => Promise<void>
  copyLinkAddress: (link: ExternalLinkInfo) => Promise<void>
  copyMarkdownLink: (link: ExternalLinkInfo, label?: string) => Promise<void>
}

const SUCCESS_FEEDBACK_MS = 1800
const ERROR_FEEDBACK_MS = 3400

let nextFeedbackId = 1
let feedbackTimer: ReturnType<typeof setTimeout> | null = null

function clearFeedbackTimer(): void {
  if (feedbackTimer !== null) {
    globalThis.clearTimeout(feedbackTimer)
    feedbackTimer = null
  }
}

function errorDetail(error: unknown): string {
  if (error instanceof Error && error.message.trim()) {
    return error.message.trim()
  }
  if (typeof error === 'string' && error.trim()) {
    return error.trim()
  }
  return '请重试或复制链接手动打开'
}

export const useExternalLinkOverlayStore = create<ExternalLinkOverlayState>(
  (set, get) => ({
    hoveredLink: null,
    contextMenu: null,
    feedback: null,

    setHoveredLink(link) {
      set((state) => {
        if (state.hoveredLink?.href === link?.href) return state
        return { hoveredLink: link }
      })
    },

    clearHoveredLink(href) {
      set((state) => {
        if (state.hoveredLink?.href !== href) return state
        return { hoveredLink: null }
      })
    },

    openContextMenu(menu) {
      set({ contextMenu: menu, hoveredLink: null })
    },

    closeContextMenu() {
      set((state) => (state.contextMenu ? { contextMenu: null } : state))
    },

    showFeedback(tone, message, detail) {
      clearFeedbackTimer()
      const id = nextFeedbackId++
      set({ feedback: { id, tone, message, detail } })
      const duration =
        tone === 'error' ? ERROR_FEEDBACK_MS : SUCCESS_FEEDBACK_MS
      feedbackTimer = globalThis.setTimeout(() => {
        feedbackTimer = null
        set((state) => (state.feedback?.id === id ? { feedback: null } : state))
      }, duration)
    },

    clearFeedback() {
      clearFeedbackTimer()
      set({ feedback: null })
    },

    async openExternalLink(link) {
      try {
        await getHostBridge().openExternalUrl(link.href)
        get().showFeedback(
          'success',
          link.kind === 'mailto' ? '已打开邮件客户端' : '已在默认浏览器中打开',
          link.host
        )
      } catch (error) {
        get().showFeedback('error', '打开外部链接失败', errorDetail(error))
      }
    },

    async copyLinkAddress(link) {
      try {
        await navigator.clipboard.writeText(link.href)
        get().showFeedback('success', '已复制链接地址', link.host)
      } catch (error) {
        get().showFeedback('error', '复制链接失败', errorDetail(error))
      }
    },

    async copyMarkdownLink(link, label) {
      try {
        const formatted = formatMarkdownLink(label, link.href)
        await navigator.clipboard.writeText(formatted)
        get().showFeedback('success', '已复制 Markdown 链接', link.host)
      } catch (error) {
        get().showFeedback('error', '复制链接失败', errorDetail(error))
      }
    },
  })
)
