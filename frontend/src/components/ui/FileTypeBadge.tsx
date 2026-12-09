import { cn } from '../../lib/utils'

interface FileTypeSpec {
  glyph: string
  colorClass: string
}

const FILE_TYPE_SPECS: Record<string, FileTypeSpec> = {
  rs: { glyph: 'RS', colorClass: 'text-[#e07a47]' },
  ts: { glyph: 'TS', colorClass: 'text-[#4d9ef6]' },
  tsx: { glyph: 'TS', colorClass: 'text-[#4d9ef6]' },
  mts: { glyph: 'TS', colorClass: 'text-[#4d9ef6]' },
  cts: { glyph: 'TS', colorClass: 'text-[#4d9ef6]' },
  js: { glyph: 'JS', colorClass: 'text-[#e5c05b]' },
  jsx: { glyph: 'JS', colorClass: 'text-[#e5c05b]' },
  mjs: { glyph: 'JS', colorClass: 'text-[#e5c05b]' },
  cjs: { glyph: 'JS', colorClass: 'text-[#e5c05b]' },
  md: { glyph: 'M↓', colorClass: 'text-[#73b6f7]' },
  mdx: { glyph: 'M↓', colorClass: 'text-[#73b6f7]' },
  toml: { glyph: '⚙', colorClass: 'text-[#8b98a9]' },
  yaml: { glyph: '⚙', colorClass: 'text-[#8b98a9]' },
  yml: { glyph: '⚙', colorClass: 'text-[#8b98a9]' },
  json: { glyph: '{}', colorClass: 'text-[#d9b25f]' },
  jsonc: { glyph: '{}', colorClass: 'text-[#d9b25f]' },
  py: { glyph: 'PY', colorClass: 'text-[#61a8e8]' },
  css: { glyph: '#', colorClass: 'text-[#6ea8fe]' },
  scss: { glyph: '#', colorClass: 'text-[#d47ca6]' },
  html: { glyph: '<>', colorClass: 'text-[#e07a47]' },
  sql: { glyph: 'DB', colorClass: 'text-[#6dc9a1]' },
  sh: { glyph: '$_', colorClass: 'text-[#7cc97e]' },
  ps1: { glyph: '$_', colorClass: 'text-[#61a8e8]' },
  lock: { glyph: '⚙', colorClass: 'text-text-muted' },
}

function fileExtensionFromPath(path: string): string {
  const normalized = path.replace(/\\/g, '/')
  const base = normalized.split('/').pop() ?? normalized
  const dotIndex = base.lastIndexOf('.')
  if (dotIndex <= 0 || dotIndex === base.length - 1) return ''
  return base.slice(dotIndex + 1).toLowerCase()
}

export function FileTypeBadge({
  path,
  className,
}: {
  path: string
  className?: string
}) {
  const ext = fileExtensionFromPath(path)
  const spec = FILE_TYPE_SPECS[ext] ?? {
    glyph: '▫',
    colorClass: 'text-text-muted',
  }

  return (
    <span
      aria-hidden="true"
      className={cn(
        'inline-flex h-4 min-w-[16px] shrink-0 items-center justify-center font-mono text-[10px] font-bold leading-none tracking-tight select-none',
        spec.colorClass,
        className
      )}
    >
      {spec.glyph}
    </span>
  )
}
