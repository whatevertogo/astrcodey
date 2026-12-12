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
import { classifyExternalLink } from '../../lib/externalLinks'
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

function hasControlChars(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i)
    if (code <= 0x1f || code === 0x7f) return true
  }
  return false
}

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
      className={cn(
        ghostIconButton,
        'h-7 gap-1.5 rounded px-2 text-[13px] opacity-0 translate-y-0.5 group-hover:translate-y-0 group-hover:opacity-100 focus-visible:translate-y-0 focus-visible:opacity-100'
      )}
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

function ExternalLink({
  node,
  href,
  children,
  className,
  onClick,
  onMouseDown,
  onAuxClick,
  onContextMenu,
  onMouseEnter,
  onMouseLeave,
  onFocus,
  onBlur,
  ...rest
}: React.ComponentPropsWithoutRef<'a'> & ExtraProps) {
  void node
  const workingDir = useAppStore((s) => s.workingDir)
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

    const handleClick: React.MouseEventHandler<HTMLAnchorElement> = (event) => {
      onClick?.(event)
      if (event.defaultPrevented || !getHostBridge().isDesktopHost) return
      const selection = window.getSelection()
      if (selection && !selection.isCollapsed) return
      event.preventDefault()
      openInDesktopHost()
    }

    const handleMouseDown: React.MouseEventHandler<HTMLAnchorElement> = (
      event
    ) => {
      onMouseDown?.(event)
      // Suppress WebView2 middle-click autoscroll so auxclick cleanly opens the link.
      if (
        !event.defaultPrevented &&
        getHostBridge().isDesktopHost &&
        event.button === 1
      ) {
        event.preventDefault()
      }
    }

    const handleAuxClick: React.MouseEventHandler<HTMLAnchorElement> = (
      event
    ) => {
      onAuxClick?.(event)
      if (
        event.defaultPrevented ||
        !getHostBridge().isDesktopHost ||
        event.button !== 1
      ) {
        return
      }
      event.preventDefault()
      openInDesktopHost()
    }

    const handleContextMenu: React.MouseEventHandler<HTMLAnchorElement> = (
      event
    ) => {
      onContextMenu?.(event)
      if (event.defaultPrevented || !getHostBridge().isDesktopHost) return
      event.preventDefault()
      event.stopPropagation()
      const label = event.currentTarget.textContent?.trim() || undefined
      useExternalLinkOverlayStore.getState().openContextMenu({
        link: externalInfo,
        label,
        x: event.clientX,
        y: event.clientY,
      })
    }

    const handleMouseEnter: React.MouseEventHandler<HTMLAnchorElement> = (
      event
    ) => {
      onMouseEnter?.(event)
      if (!getHostBridge().isDesktopHost) return
      useExternalLinkOverlayStore.getState().setHoveredLink(externalInfo)
    }

    const handleMouseLeave: React.MouseEventHandler<HTMLAnchorElement> = (
      event
    ) => {
      onMouseLeave?.(event)
      if (!getHostBridge().isDesktopHost) return
      useExternalLinkOverlayStore.getState().clearHoveredLink(externalInfo.href)
    }

    const handleFocus: React.FocusEventHandler<HTMLAnchorElement> = (event) => {
      onFocus?.(event)
      if (!getHostBridge().isDesktopHost) return
      useExternalLinkOverlayStore.getState().setHoveredLink(externalInfo)
    }

    const handleBlur: React.FocusEventHandler<HTMLAnchorElement> = (event) => {
      onBlur?.(event)
      if (!getHostBridge().isDesktopHost) return
      useExternalLinkOverlayStore.getState().clearHoveredLink(externalInfo.href)
    }

    return (
      <a
        href={externalInfo.href}
        className={cn('group/ext-link', className)}
        onClick={handleClick}
        onMouseDown={handleMouseDown}
        onAuxClick={handleAuxClick}
        onContextMenu={handleContextMenu}
        onMouseEnter={handleMouseEnter}
        onMouseLeave={handleMouseLeave}
        onFocus={handleFocus}
        onBlur={handleBlur}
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
    (href.includes(':') &&
      !SAFE_LINK_PROTOCOL_PATTERN.test(href) &&
      !/^[^:]*[/\\?#]/.test(href))
  ) {
    return <span>{children}</span>
  }
  return (
    <a
      href={href}
      className={className}
      onClick={onClick}
      onMouseDown={onMouseDown}
      onAuxClick={onAuxClick}
      onContextMenu={onContextMenu}
      onMouseEnter={onMouseEnter}
      onMouseLeave={onMouseLeave}
      onFocus={onFocus}
      onBlur={onBlur}
      {...rest}
    >
      {children}
    </a>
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
