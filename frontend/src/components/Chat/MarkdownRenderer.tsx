import React, { memo, useCallback, useEffect, useRef, useState } from 'react'
import ReactMarkdown, { type Components, type ExtraProps } from 'react-markdown'
import remarkGfm from 'remark-gfm'
import {
  codeBlockContent,
  codeBlockHeader,
  codeBlockShell,
  ghostIconButton,
} from '../../lib/styles'
import { cn } from '../../lib/utils'
import { classifyExternalLink, hasControlChars } from '../../lib/externalLinks'
import { getHostBridge } from '../../lib/hostBridge'
import { parseWorkspaceFileRef } from '../../lib/workspacePaths'
import { useAppStore } from '../../store/conversation'
import { useExternalLinkOverlayStore } from '../../store/externalLinkOverlay'
import { FileChip } from '../ui/FileChip'
import { Icon } from '../ui/Icon'

const BLOCKED_PROTOCOL_PATTERN = /^(?:javascript|vbscript|data):/i
const SAFE_LINK_PROTOCOL_PATTERN = /^(?:https?|mailto):/i
const SAFE_SRC_PROTOCOL_PATTERN = /^https?:/i
const WINDOWS_DRIVE_PATH_PATTERN = /^[A-Za-z]:[/\\]/
const WORKSPACE_FILE_LINE_REF_PATTERN = /^[^:?#]+:\d+(?:-\d+)?$/

function transformMarkdownUrl(url: string, key: string): string {
  const trimmed = url.trim()
  if (!trimmed || hasControlChars(trimmed)) return ''
  if (BLOCKED_PROTOCOL_PATTERN.test(trimmed)) return ''

  const colon = trimmed.indexOf(':')
  const slash = trimmed.indexOf('/')
  const backslash = trimmed.indexOf('\\')
  const questionMark = trimmed.indexOf('?')
  const numberSign = trimmed.indexOf('#')

  const colonAfterDelimiter =
    (slash !== -1 && colon > slash) ||
    (backslash !== -1 && colon > backslash) ||
    (questionMark !== -1 && colon > questionMark) ||
    (numberSign !== -1 && colon > numberSign)

  if (colon === -1 || colonAfterDelimiter) {
    return url
  }

  if (key !== 'href') {
    return SAFE_SRC_PROTOCOL_PATTERN.test(trimmed) ? url : ''
  }

  if (
    SAFE_LINK_PROTOCOL_PATTERN.test(trimmed) ||
    /^file:\/\//i.test(trimmed) ||
    WINDOWS_DRIVE_PATH_PATTERN.test(trimmed) ||
    WORKSPACE_FILE_LINE_REF_PATTERN.test(trimmed)
  ) {
    return url
  }

  return ''
}

const COPY_BUTTON_CLASS = cn(
  ghostIconButton,
  'h-7 gap-1.5 rounded px-2 text-[13px] opacity-0 translate-y-0.5 group-hover:translate-y-0 group-hover:opacity-100 focus-visible:translate-y-0 focus-visible:opacity-100'
)

function CopyButton({ code }: { code: string }) {
  const [copied, setCopied] = useState(false)
  const resetTimerRef = useRef<number | null>(null)

  useEffect(
    () => () => {
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current)
        resetTimerRef.current = null
      }
    },
    []
  )

  const handleCopy = useCallback(async () => {
    try {
      await navigator.clipboard.writeText(code)
      setCopied(true)
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current)
      }
      resetTimerRef.current = window.setTimeout(() => {
        resetTimerRef.current = null
        setCopied(false)
      }, 2000)
    } catch {
      // Clipboard API may be unavailable or denied in restricted contexts.
    }
  }, [code])

  return (
    <button
      type="button"
      className={COPY_BUTTON_CLASS}
      onClick={() => void handleCopy()}
      title="复制代码"
    >
      {copied ? (
        <>
          <Icon name="check" size={14} />
          <span>已复制</span>
        </>
      ) : (
        <>
          <Icon name="copy" size={14} />
          <span>复制</span>
        </>
      )}
    </button>
  )
}

function CodeBlockRenderer({
  node,
  className,
  children,
  ...props
}: React.ComponentPropsWithoutRef<'code'> & ExtraProps) {
  void node
  const match = /language-([^\s]+)/.exec(className || '')
  const language = match ? match[1] : ''
  const rawText = String(children ?? '')
  const isInline = !match && !rawText.includes('\n')

  if (isInline) {
    return (
      <code className={className} {...props}>
        {children}
      </code>
    )
  }

  const codeText = rawText.replace(/\n$/, '')
  return (
    <div className={codeBlockShell}>
      <div className={codeBlockHeader}>
        <span className="text-xs lowercase">{language || 'text'}</span>
        <CopyButton code={codeText} />
      </div>
      <pre className={codeBlockContent}>
        <code className={className} {...props}>
          {codeText}
        </code>
      </pre>
    </div>
  )
}

function WorkspaceFileLink({
  href,
  children,
  className,
  ...rest
}: React.ComponentPropsWithoutRef<'a'> & { href: string }) {
  const workingDir = useAppStore((s) => s.workingDir)
  const fileRef = parseWorkspaceFileRef(href, workingDir)
  if (fileRef) {
    const textLabel =
      typeof children === 'string' && children.trim()
        ? children.trim()
        : undefined
    return (
      <FileChip
        path={fileRef.relativePath}
        label={textLabel}
        lineStart={fileRef.lineStart}
        lineEnd={fileRef.lineEnd}
      />
    )
  }
  if (
    /^file:/i.test(href) ||
    WINDOWS_DRIVE_PATH_PATTERN.test(href) ||
    (href.includes(':') && !/^[^:]*[/\\?#]/.test(href))
  ) {
    return <span>{children}</span>
  }
  return (
    <a href={href} className={className} {...rest}>
      {children}
    </a>
  )
}

function ExternalLink({
  node,
  href,
  children,
  className,
  ...rest
}: React.ComponentPropsWithoutRef<'a'> & ExtraProps) {
  void node
  if (!href) return <span>{children}</span>

  const externalInfo = classifyExternalLink(href)
  if (externalInfo) {
    const childList = React.Children.toArray(children)
    const isImageOnly =
      childList.length === 1 &&
      React.isValidElement(childList[0]) &&
      childList[0].type === MarkdownImage

    const openInDesktopHost = () => {
      const overlay = useExternalLinkOverlayStore.getState()
      overlay.closeContextMenu()
      void overlay.openExternalLink(externalInfo)
    }

    const setHover = () => {
      if (getHostBridge().isDesktopHost) {
        useExternalLinkOverlayStore.getState().setHoveredLink(externalInfo)
      }
    }

    const clearHover = () => {
      if (getHostBridge().isDesktopHost) {
        useExternalLinkOverlayStore
          .getState()
          .clearHoveredLink(externalInfo.href)
      }
    }

    return (
      <a
        href={externalInfo.href}
        className={
          className ? cn('group/ext-link', className) : 'group/ext-link'
        }
        onClick={(event) => {
          if (!getHostBridge().isDesktopHost) return
          // Prevent default even when text is selected so `target="_blank"` never triggers `on_new_window`.
          event.preventDefault()
          const selection = window.getSelection()
          if (selection && !selection.isCollapsed) return
          openInDesktopHost()
        }}
        onMouseDown={(event) => {
          // Suppress WebView2 middle-click autoscroll so auxclick cleanly opens the link.
          if (getHostBridge().isDesktopHost && event.button === 1) {
            event.preventDefault()
          }
        }}
        onAuxClick={(event) => {
          if (!getHostBridge().isDesktopHost || event.button !== 1) return
          event.preventDefault()
          openInDesktopHost()
        }}
        onContextMenu={(event) => {
          if (!getHostBridge().isDesktopHost) return
          event.preventDefault()
          event.stopPropagation()
          useExternalLinkOverlayStore.getState().openContextMenu({
            link: externalInfo,
            label: event.currentTarget.textContent?.trim() || undefined,
            x: event.clientX,
            y: event.clientY,
          })
        }}
        onMouseEnter={setHover}
        onMouseLeave={clearHover}
        onFocus={setHover}
        onBlur={clearHover}
        {...rest}
        {...(externalInfo.kind === 'web'
          ? { target: '_blank', rel: 'noopener noreferrer' }
          : undefined)}
      >
        {children}
        {!isImageOnly && (
          <Icon
            name={externalInfo.kind === 'mailto' ? 'mail' : 'external-link'}
            size={11.5}
            className="ml-1 inline-block align-[-0.1em] opacity-55 transition-[opacity,transform] duration-150 group-hover/ext-link:translate-x-[1px] group-hover/ext-link:-translate-y-[1px] group-hover/ext-link:opacity-95"
          />
        )}
      </a>
    )
  }

  if (SAFE_LINK_PROTOCOL_PATTERN.test(href.trim())) {
    return <span>{children}</span>
  }

  return (
    <WorkspaceFileLink href={href} className={className} {...rest}>
      {children}
    </WorkspaceFileLink>
  )
}

function MarkdownImage({
  node,
  src,
  alt,
  ...rest
}: React.ComponentPropsWithoutRef<'img'> & ExtraProps) {
  void node
  if (!src) return null
  return (
    <img
      src={src}
      alt={alt}
      loading="lazy"
      referrerPolicy="no-referrer"
      {...rest}
    />
  )
}

const markdownComponents: Components = {
  pre: ({ children }) => <>{children}</>,
  code: CodeBlockRenderer,
  a: ExternalLink,
  img: MarkdownImage,
}

function MarkdownRenderer({ text }: { text: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm]}
      components={markdownComponents}
      urlTransform={transformMarkdownUrl}
    >
      {text}
    </ReactMarkdown>
  )
}

export default memo(MarkdownRenderer)
