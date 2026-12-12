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
  openExternalLink: (link: ExternalLinkInfo) => Promise<void>
  copyLinkAddress: (link: ExternalLinkInfo) => Promise<void>
  copyMarkdownLink: (link: ExternalLinkInfo, label?: string) => Promise<void>
}

const SUCCESS_FEEDBACK_MS = 1800
const ERROR_FEEDBACK_MS = 3400

let latestActionSeq = 0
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
  (set) => {
    const showFeedback = (
      actionSeq: number,
      tone: 'success' | 'error',
      message: string,
      detail?: string
    ) => {
      if (actionSeq !== latestActionSeq) return
      clearFeedbackTimer()
      const id = nextFeedbackId++
      set({ feedback: { id, tone, message, detail } })
      const duration =
        tone === 'error' ? ERROR_FEEDBACK_MS : SUCCESS_FEEDBACK_MS
      const timer = globalThis.setTimeout(() => {
        feedbackTimer = null
        set((state) => (state.feedback?.id === id ? { feedback: null } : state))
      }, duration)
      ;(timer as { unref?: () => void }).unref?.()
      feedbackTimer = timer
    }

    const copyText = async (
      text: string,
      successMessage: string,
      detail: string
    ) => {
      const seq = ++latestActionSeq
      try {
        await navigator.clipboard.writeText(text)
        showFeedback(seq, 'success', successMessage, detail)
      } catch (error) {
        showFeedback(seq, 'error', '复制链接失败', errorDetail(error))
      }
    }

    return {
      hoveredLink: null,
      contextMenu: null,
      feedback: null,

      setHoveredLink(link) {
        set((state) =>
          state.hoveredLink?.href === link?.href ? state : { hoveredLink: link }
        )
      },

      clearHoveredLink(href) {
        set((state) =>
          state.hoveredLink?.href === href ? { hoveredLink: null } : state
        )
      },

      openContextMenu(menu) {
        set({ contextMenu: menu, hoveredLink: null })
      },

      closeContextMenu() {
        set((state) => (state.contextMenu ? { contextMenu: null } : state))
      },

      async openExternalLink(link) {
        const seq = ++latestActionSeq
        try {
          await getHostBridge().openExternalUrl(link.href)
          showFeedback(
            seq,
            'success',
            link.kind === 'mailto'
              ? '已打开邮件客户端'
              : '已在默认浏览器中打开',
            link.host
          )
        } catch (error) {
          showFeedback(seq, 'error', '打开外部链接失败', errorDetail(error))
        }
      },

      copyLinkAddress(link) {
        return copyText(link.href, '已复制链接地址', link.host)
      },

      copyMarkdownLink(link, label) {
        return copyText(
          formatMarkdownLink(label, link.href),
          '已复制 Markdown 链接',
          link.host
        )
      },
    }
  }
)
