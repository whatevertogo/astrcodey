import type { SVGProps } from 'react'

export type IconName =
  | 'sidebar'
  | 'send'
  | 'close'
  | 'chevron-right'
  | 'plug'
  | 'folder'
  | 'project'
  | 'edit'
  | 'settings'
  | 'users'
  | 'copy'
  | 'retry'
  | 'recap'
  | 'chevron-down'
  | 'trash'
  | 'plus'
  | 'shield'
  | 'monitor'
  | 'branch'
  | 'spark'
  | 'globe'
  | 'chat'
  | 'radio'
  | 'sun'
  | 'moon'
  | 'check'
  | 'refresh'
  | 'search'
  | 'key'
  | 'arrow-up'
  | 'arrow-left'
  | 'arrow-right'
  | 'folder-plus'
  | 'panel-right'
  | 'maximize'
  | 'minimize'
  | 'code'
  | 'diff'
  | 'file-text'
  | 'clock'
  | 'compact'
  | 'external-link'
  | 'link'
  | 'mail'

type IconProps = SVGProps<SVGSVGElement> & {
  name: IconName
  size?: number
}

const icons: Record<
  IconName,
  (props: SVGProps<SVGSVGElement>) => React.ReactElement
> = {
  sidebar: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="3" y="3" width="18" height="18" rx="2" ry="2" strokeWidth="2" />
      <line x1="9" y1="3" x2="9" y2="21" strokeWidth="2" />
    </svg>
  ),
  send: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <line x1="12" y1="19" x2="12" y2="5" strokeWidth="2.5" />
      <polyline points="5 12 12 5 19 12" strokeWidth="2.5" />
    </svg>
  ),
  close: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <line x1="18" y1="6" x2="6" y2="18" strokeWidth="2" />
      <line x1="6" y1="6" x2="18" y2="18" strokeWidth="2" />
    </svg>
  ),
  'chevron-right': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="9 18 15 12 9 6" strokeWidth="2" />
    </svg>
  ),
  plug: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M12 22v-5" strokeWidth="2" />
      <path d="M9 8V2" strokeWidth="2" />
      <path d="M15 8V2" strokeWidth="2" />
      <path d="M6 8h12v3a6 6 0 0 1-12 0V8Z" strokeWidth="2" />
    </svg>
  ),
  folder: (props) => (
    <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" {...props}>
      <path
        d="M2.5 5.75A1.75 1.75 0 0 1 4.25 4h4.03c.46 0 .9.18 1.23.5l1.02 1c.32.3.74.47 1.18.47h4.04A1.75 1.75 0 0 1 17.5 7.72v6.53A1.75 1.75 0 0 1 15.75 16H4.25A1.75 1.75 0 0 1 2.5 14.25V5.75Z"
        strokeLinejoin="round"
        strokeWidth="1.4"
      />
    </svg>
  ),
  project: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="5" y="4" width="14" height="16" rx="2" strokeWidth="2" />
      <path d="M9 8h6" strokeWidth="2" />
      <path d="M9 12h6" strokeWidth="2" />
      <path d="M9 16h4" strokeWidth="2" />
    </svg>
  ),
  edit: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"
        strokeWidth="1.5"
      />
      <path
        d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z"
        strokeWidth="1.5"
      />
    </svg>
  ),
  settings: (props) => (
    <svg viewBox="0 0 24 24" fill="currentColor" {...props}>
      <path d="M10.4 2h3.2l.5 2.6c.6.2 1.1.5 1.6.9l2.5-.9 1.6 2.8-2 1.7c.1.3.1.6.1.9s0 .6-.1.9l2 1.7-1.6 2.8-2.5-.9c-.5.4-1 .7-1.6.9l-.5 2.6h-3.2l-.5-2.6c-.6-.2-1.1-.5-1.6-.9l-2.5.9-1.6-2.8 2-1.7c-.1-.3-.1-.6-.1-.9s0-.6.1-.9l-2-1.7 1.6-2.8 2.5.9c.5-.4 1-.7 1.6-.9L10.4 2Zm1.6 6.5A3.5 3.5 0 1 0 12 15.5 3.5 3.5 0 0 0 12 8.5Z" />
    </svg>
  ),
  users: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" strokeWidth="2" />
      <circle cx="9" cy="7" r="4" strokeWidth="2" />
      <path d="M22 21v-2a4 4 0 0 0-3-3.87" strokeWidth="2" />
      <path d="M16 3.13a4 4 0 0 1 0 7.75" strokeWidth="2" />
    </svg>
  ),
  copy: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="9" y="9" width="13" height="13" rx="2" strokeWidth="2" />
      <path
        d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"
        strokeWidth="2"
      />
    </svg>
  ),
  retry: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M1 4v6h6" strokeWidth="2" />
      <path d="M3.51 15a9 9 0 1 0 2.13-9.36L1 10" strokeWidth="2" />
    </svg>
  ),
  'chevron-down': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="6 9 12 15 18 9" strokeWidth="2" />
    </svg>
  ),
  trash: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="3 6 5 6 21 6" strokeWidth="2" />
      <path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" strokeWidth="2" />
      <path d="M10 11v6" strokeWidth="2" />
      <path d="M14 11v6" strokeWidth="2" />
      <path d="M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2" strokeWidth="2" />
    </svg>
  ),
  plus: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M12 5v14" strokeWidth="2" />
      <path d="M5 12h14" strokeWidth="2" />
    </svg>
  ),
  recap: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8l-6-6Z"
        strokeWidth="2"
        strokeLinejoin="round"
      />
      <path d="M14 2v6h6" strokeWidth="2" strokeLinejoin="round" />
      <path d="M9 13h6" strokeWidth="2" strokeLinecap="round" />
      <path d="M9 17h6" strokeWidth="2" strokeLinecap="round" />
    </svg>
  ),
  shield: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M12 3 19 6v5c0 4.5-2.8 8.4-7 10-4.2-1.6-7-5.5-7-10V6l7-3Z"
        strokeWidth="2"
      />
      <path d="m9 12 2 2 4-4" strokeWidth="2" />
    </svg>
  ),
  monitor: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="3" y="4" width="18" height="13" rx="2" strokeWidth="2" />
      <path d="M8 21h8" strokeWidth="2" />
      <path d="M12 17v4" strokeWidth="2" />
    </svg>
  ),
  branch: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="6" cy="18" r="3" strokeWidth="2" />
      <circle cx="18" cy="6" r="3" strokeWidth="2" />
      <path d="M6 15V5" strokeWidth="2" />
      <path d="M6 5h6a6 6 0 0 1 6 6v-2" strokeWidth="2" />
    </svg>
  ),
  spark: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M12 3.5c1.7 0 2.6 1.1 3.1 2.3 1.3-.1 2.7.4 3.6 1.6.9 1.2.9 2.7.4 3.9.9.9 1.4 2.3.9 3.7-.5 1.4-1.6 2.3-2.9 2.6-.4 1.2-1.4 2.3-2.9 2.5-1.5.2-2.8-.5-3.5-1.5-1.2.4-2.7.2-3.7-.9-1-1-1.3-2.5-.9-3.7-1.1-.7-1.8-1.9-1.7-3.4.1-1.5 1-2.6 2.1-3.2.2-1.3 1.1-2.5 2.5-3 1.4-.5 2.8 0 3.7.8.4-1 1.5-1.7 2.8-1.7Z"
        strokeWidth="1.8"
      />
      <path d="m9 9 2.8 3L9 15" strokeWidth="1.8" />
      <path d="M13.5 15H16" strokeWidth="1.8" />
    </svg>
  ),
  globe: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="12" cy="12" r="9" strokeWidth="2" />
      <path d="M3.6 9h16.8" strokeWidth="2" />
      <path d="M3.6 15h16.8" strokeWidth="2" />
      <path d="M12 3a14 14 0 0 1 0 18 14 14 0 0 1 0-18Z" strokeWidth="2" />
    </svg>
  ),
  chat: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8v.5Z"
        strokeWidth="2"
      />
    </svg>
  ),
  radio: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="12" cy="12" r="2" strokeWidth="2" />
      <path d="M16.24 7.76a6 6 0 0 1 0 8.49" strokeWidth="2" />
      <path d="M7.76 16.24a6 6 0 0 1 0-8.49" strokeWidth="2" />
      <path d="M19.07 4.93a10 10 0 0 1 0 14.14" strokeWidth="2" />
      <path d="M4.93 19.07a10 10 0 0 1 0-14.14" strokeWidth="2" />
    </svg>
  ),
  sun: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="12" cy="12" r="4" strokeWidth="2" />
      <path d="M12 2v2" strokeWidth="2" />
      <path d="M12 20v2" strokeWidth="2" />
      <path d="m4.93 4.93 1.41 1.41" strokeWidth="2" />
      <path d="m17.66 17.66 1.41 1.41" strokeWidth="2" />
      <path d="M2 12h2" strokeWidth="2" />
      <path d="M20 12h2" strokeWidth="2" />
      <path d="m6.34 17.66-1.41 1.41" strokeWidth="2" />
      <path d="m19.07 4.93-1.41 1.41" strokeWidth="2" />
    </svg>
  ),
  moon: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" strokeWidth="2" />
    </svg>
  ),
  check: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="20 6 9 17 4 12" strokeWidth="2" />
    </svg>
  ),
  refresh: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M3 12a9 9 0 0 1 15-6.7L21 8" strokeWidth="2" />
      <path d="M21 3v5h-5" strokeWidth="2" />
      <path d="M21 12a9 9 0 0 1-15 6.7L3 16" strokeWidth="2" />
      <path d="M8 16H3v5" strokeWidth="2" />
    </svg>
  ),
  search: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="11" cy="11" r="7" strokeWidth="2" />
      <path d="m21 21-4.35-4.35" strokeWidth="2" />
    </svg>
  ),
  key: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="7.5" cy="15.5" r="4.5" strokeWidth="2" />
      <path d="m21 2-9.6 9.6" strokeWidth="2" />
      <path d="m15.5 7.5 3 3L22 7l-3-3" strokeWidth="2" />
    </svg>
  ),
  'arrow-up': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M12 19V5" strokeWidth="2" />
      <polyline points="5 12 12 5 19 12" strokeWidth="2" />
    </svg>
  ),
  'arrow-left': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M19 12H5" strokeWidth="2" />
      <polyline points="12 19 5 12 12 5" strokeWidth="2" />
    </svg>
  ),
  'arrow-right': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M5 12h14" strokeWidth="2" />
      <polyline points="12 5 19 12 12 19" strokeWidth="2" />
    </svg>
  ),
  'folder-plus': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.93a2 2 0 0 1-1.66-.9l-.82-1.2A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z"
        strokeWidth="1.8"
      />
      <line x1="12" y1="10" x2="12" y2="16" strokeWidth="1.8" />
      <line x1="9" y1="13" x2="15" y2="13" strokeWidth="1.8" />
    </svg>
  ),
  'panel-right': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="3" y="3" width="18" height="18" rx="2" ry="2" strokeWidth="2" />
      <line x1="15" y1="3" x2="15" y2="21" strokeWidth="2" />
    </svg>
  ),
  maximize: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="15 3 21 3 21 9" strokeWidth="2" />
      <polyline points="9 21 3 21 3 15" strokeWidth="2" />
      <line x1="21" y1="3" x2="14" y2="10" strokeWidth="2" />
      <line x1="3" y1="21" x2="10" y2="14" strokeWidth="2" />
    </svg>
  ),
  minimize: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="4 14 10 14 10 20" strokeWidth="2" />
      <polyline points="20 10 14 10 14 4" strokeWidth="2" />
      <line x1="14" y1="10" x2="21" y2="3" strokeWidth="2" />
      <line x1="3" y1="21" x2="10" y2="14" strokeWidth="2" />
    </svg>
  ),
  code: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="16 18 22 12 16 6" strokeWidth="2" />
      <polyline points="8 6 2 12 8 18" strokeWidth="2" />
    </svg>
  ),
  diff: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path d="M12 3v14" strokeWidth="2" />
      <path d="M5 10h14" strokeWidth="2" />
      <path d="M5 21h14" strokeWidth="2" />
    </svg>
  ),
  'file-text': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z"
        strokeWidth="1.8"
      />
      <polyline points="14 2 14 8 20 8" strokeWidth="1.8" />
      <line x1="9" y1="13" x2="15" y2="13" strokeWidth="1.8" />
      <line x1="9" y1="17" x2="13" y2="17" strokeWidth="1.8" />
    </svg>
  ),
  clock: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <circle cx="12" cy="12" r="9" strokeWidth="2" />
      <polyline points="12 7 12 12 15.5 14" strokeWidth="2" />
    </svg>
  ),
  compact: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <polyline points="7 4 12 9 17 4" strokeWidth="1.85" />
      <polyline points="7 20 12 15 17 20" strokeWidth="1.85" />
    </svg>
  ),
  'external-link': (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"
        strokeWidth="2"
      />
      <polyline points="15 3 21 3 21 9" strokeWidth="2" />
      <line x1="10" y1="14" x2="21" y2="3" strokeWidth="2" />
    </svg>
  ),
  link: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <path
        d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"
        strokeWidth="2"
      />
      <path
        d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"
        strokeWidth="2"
      />
    </svg>
  ),
  mail: (props) => (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" {...props}>
      <rect x="2" y="4" width="20" height="16" rx="2" strokeWidth="2" />
      <path d="m22 7-10 6L2 7" strokeWidth="2" />
    </svg>
  ),
}

export function Icon({ name, size = 16, className, ...props }: IconProps) {
  const Component = icons[name]
  return (
    <Component
      width={size}
      height={size}
      className={className}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      {...props}
    />
  )
}
