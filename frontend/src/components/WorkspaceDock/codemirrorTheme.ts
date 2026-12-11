import { HighlightStyle, syntaxHighlighting } from '@codemirror/language'
import type { Extension } from '@codemirror/state'
import { EditorView } from '@codemirror/view'
import { tags } from '@lezer/highlight'
import { rust } from '@codemirror/lang-rust'
import { javascript } from '@codemirror/lang-javascript'
import { markdown } from '@codemirror/lang-markdown'
import { json } from '@codemirror/lang-json'
import { css } from '@codemirror/lang-css'
import { html } from '@codemirror/lang-html'
import { python } from '@codemirror/lang-python'
import { yaml } from '@codemirror/lang-yaml'

export function languageExtensionForPath(path: string): Extension[] {
  const normalized = path.replace(/\\/g, '/')
  const base = normalized.split('/').pop() ?? normalized
  const dot = base.lastIndexOf('.')
  const ext = dot > 0 ? base.slice(dot + 1).toLowerCase() : ''

  switch (ext) {
    case 'rs':
      return [rust()]
    case 'ts':
    case 'mts':
    case 'cts':
      return [javascript({ typescript: true })]
    case 'tsx':
      return [javascript({ typescript: true, jsx: true })]
    case 'js':
    case 'mjs':
    case 'cjs':
      return [javascript()]
    case 'jsx':
      return [javascript({ jsx: true })]
    case 'md':
    case 'mdx':
      return [markdown()]
    case 'json':
    case 'jsonc':
      return [json()]
    case 'css':
    case 'scss':
      return [css()]
    case 'html':
    case 'htm':
    case 'svg':
      return [html()]
    case 'py':
      return [python()]
    case 'yaml':
    case 'yml':
      return [yaml()]
    default:
      return []
  }
}

export const astrcodeEditorTheme = EditorView.theme({
  '&': {
    height: '100%',
    backgroundColor: 'var(--editor-bg)',
    color: 'var(--code-text)',
    fontSize: '12.5px',
    fontFamily: "'Cascadia Code', 'Fira Code', 'Consolas', monospace",
  },
  '.cm-scroller': {
    overflow: 'auto',
    lineHeight: '1.6',
    fontFamily: 'inherit',
  },
  '.cm-content': {
    padding: '8px 0 32px',
    caretColor: 'var(--accent)',
  },
  '.cm-line': {
    padding: '0 14px 0 8px',
  },
  '.cm-gutters': {
    backgroundColor: 'var(--editor-bg)',
    color: 'var(--text-muted)',
    border: 'none',
    paddingLeft: '6px',
    userSelect: 'none',
  },
  '.cm-lineNumbers .cm-gutterElement': {
    minWidth: '34px',
    padding: '0 8px 0 4px',
    fontSize: '11.5px',
    opacity: '0.68',
  },
  '.cm-activeLine': {
    backgroundColor: 'var(--surface-muted)',
  },
  '.cm-activeLineGutter': {
    backgroundColor: 'transparent',
    color: 'var(--text-primary)',
  },
  '.cm-selectionBackground, ::selection': {
    backgroundColor: 'var(--editor-selection) !important',
  },
  '.cm-cursor': {
    borderLeftColor: 'var(--accent)',
  },
  '.cm-reveal-line': {
    backgroundColor: 'var(--accent-soft)',
  },
  '.cm-changedLine': {
    backgroundColor: 'var(--diff-added-bg)',
  },
  '.cm-deletedChunk': {
    backgroundColor: 'var(--diff-removed-bg)',
  },
})

const highlightStyle = HighlightStyle.define([
  {
    tag: [tags.keyword, tags.controlKeyword, tags.moduleKeyword],
    color: 'var(--syntax-keyword)',
  },
  {
    tag: [tags.typeName, tags.className, tags.namespace],
    color: 'var(--syntax-type)',
  },
  {
    tag: [tags.function(tags.variableName), tags.function(tags.propertyName)],
    color: 'var(--syntax-function)',
  },
  {
    tag: [tags.string, tags.special(tags.string)],
    color: 'var(--syntax-string)',
  },
  {
    tag: [tags.number, tags.bool, tags.null, tags.atom],
    color: 'var(--syntax-number)',
  },
  {
    tag: [tags.comment, tags.lineComment, tags.blockComment],
    color: 'var(--syntax-comment)',
    fontStyle: 'italic',
  },
  {
    tag: [tags.propertyName, tags.attributeName],
    color: 'var(--syntax-property)',
  },
  { tag: [tags.operator, tags.punctuation], color: 'var(--syntax-operator)' },
  { tag: [tags.meta, tags.macroName], color: 'var(--syntax-meta)' },
  { tag: [tags.heading], color: 'var(--syntax-heading)', fontWeight: '600' },
  {
    tag: [tags.link],
    color: 'var(--syntax-link)',
    textDecoration: 'underline',
  },
])

export const astrcodeSyntaxHighlighting = syntaxHighlighting(highlightStyle)
