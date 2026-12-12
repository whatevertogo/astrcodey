import assert from 'node:assert/strict'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import {
  clampMenuPosition,
  classifyExternalLink,
  formatMarkdownLink,
} from '../src/lib/externalLinks.ts'
import MarkdownRenderer from '../src/components/Chat/MarkdownRenderer.tsx'
import { useExternalLinkOverlayStore } from '../src/store/externalLinkOverlay.ts'

// 1. classifyExternalLink: valid web & mailto links
const rustBlog = classifyExternalLink(
  '  https://matklad.github.io/2021/09/04/fast-rust-builds.html?ref=1#summary  '
)
assert.deepEqual(rustBlog, {
  kind: 'web',
  protocol: 'https',
  href: 'https://matklad.github.io/2021/09/04/fast-rust-builds.html?ref=1#summary',
  host: 'matklad.github.io',
  pathHint: '/2021/09/04/fast-rust-builds.html?ref=1#summary',
})

const rootLink = classifyExternalLink('https://rust-lang.org/')
assert.equal(rootLink?.host, 'rust-lang.org')
assert.equal(rootLink?.pathHint, '')

const localDev = classifyExternalLink('http://127.0.0.1:3000/preview')
assert.equal(localDev?.protocol, 'http')
assert.equal(localDev?.host, '127.0.0.1:3000')
assert.equal(localDev?.pathHint, '/preview')

const mailto = classifyExternalLink(
  'mailto:dev@astrcode.dev?subject=Bug%20Report'
)
assert.deepEqual(mailto, {
  kind: 'mailto',
  protocol: 'mailto',
  href: 'mailto:dev@astrcode.dev?subject=Bug%20Report',
  host: 'dev@astrcode.dev',
  pathHint: '主题: Bug Report',
})

const mailtoQueryOnly = classifyExternalLink('mailto:?subject=Hello')
assert.equal(mailtoQueryOnly?.host, '邮件')
assert.equal(mailtoQueryOnly?.pathHint, '主题: Hello')

// 2. classifyExternalLink: rejects internal, unsafe, malformed, and oversized URLs
for (const rejected of [
  '',
  '   ',
  'http://tauri.localhost/index.html',
  'http://tauri.localhost./index.html',
  'https://sub.TAURI.LOCALHOST/view',
  'tauri://localhost/index.html',
  'file:///C:/Windows/System32/calc.exe',
  'javascript:alert(1)',
  'data:text/html,<script>alert(1)</script>',
  'mailto:',
  'https://example.com/a\r\nb',
  'https://example.com/\tfoo',
  'https://example.com/\0',
  `https://example.com/${'a'.repeat(8192)}`,
]) {
  assert.equal(
    classifyExternalLink(rejected),
    null,
    `expected ${JSON.stringify(rejected)} to be rejected`
  )
}

// 3. formatMarkdownLink: escaping, fallback, and unbalanced parentheses handling
assert.equal(
  formatMarkdownLink(
    '  matklad — [Size]\nMatters  ',
    'https://matklad.github.io/size'
  ),
  '[matklad — \\[Size\\] Matters](https://matklad.github.io/size)'
)
assert.equal(
  formatMarkdownLink('   ', 'https://doc.rust-lang.org/book/'),
  '[doc.rust-lang.org](https://doc.rust-lang.org/book/)'
)
assert.equal(
  formatMarkdownLink(
    'Rust',
    'https://en.wikipedia.org/wiki/Rust_(programming_language)'
  ),
  '[Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))'
)
assert.equal(
  formatMarkdownLink('Broken Paren', 'https://example.com/path)extra'),
  '[Broken Paren](<https://example.com/path)extra>)'
)

// 4. clampMenuPosition: normal placement, flipping near edges, and small viewport clamp
assert.deepEqual(clampMenuPosition(120, 140, 260, 170, 1200, 800, 10), {
  left: 120,
  top: 140,
})
assert.deepEqual(clampMenuPosition(1120, 740, 260, 170, 1200, 800, 10), {
  left: 860,
  top: 570,
})
assert.deepEqual(clampMenuPosition(100, 100, 300, 220, 200, 180, 10), {
  left: 10,
  top: 10,
})

// 5. MarkdownRenderer SSR: web link, mailto link, unsafe scheme, and workspace file link
const markdownMarkup = renderToStaticMarkup(
  createElement(MarkdownRenderer, {
    text: [
      '- [Size Matters](https://matklad.github.io/2021/09/04/fast-rust-builds.html)',
      '- [Email](mailto:dev@astrcode.dev)',
      '- [Bad JS](javascript:alert(1))',
      '- [Internal Host](http://tauri.localhost/secret)',
      '- [Empty Mail](mailto:)',
      '- [Local File](crates/astrcode-core/src/lib.rs#L12)',
    ].join('\n'),
  })
)
assert.match(
  markdownMarkup,
  /<a href="https:\/\/matklad\.github\.io\/2021\/09\/04\/fast-rust-builds\.html"[^>]*target="_blank"[^>]*rel="noopener noreferrer"[^>]*>Size Matters<svg/
)
assert.match(markdownMarkup, /<a href="mailto:dev@astrcode\.dev"/)
assert.doesNotMatch(
  markdownMarkup,
  /<a href="mailto:dev@astrcode\.dev"[^>]*target="_blank"/
)
assert.doesNotMatch(markdownMarkup, /javascript:alert/)
assert.doesNotMatch(markdownMarkup, /tauri\.localhost/)
assert.match(markdownMarkup, /<span>Internal Host<\/span>/)
assert.match(markdownMarkup, /<span>Empty Mail<\/span>/)
assert.match(markdownMarkup, /lib\.rs/)

// 6. Overlay store transitions: non-flickering hover handoff and menu lifecycle
const store = useExternalLinkOverlayStore.getState()
assert.ok(rustBlog)
assert.ok(rootLink)

store.setHoveredLink(rustBlog)
assert.equal(
  useExternalLinkOverlayStore.getState().hoveredLink?.href,
  rustBlog.href
)

store.setHoveredLink(rootLink)
store.clearHoveredLink(rustBlog.href)
assert.equal(
  useExternalLinkOverlayStore.getState().hoveredLink?.href,
  rootLink.href,
  'stale mouseleave from previous link must not clear newly hovered link'
)

store.openContextMenu({
  link: rootLink,
  label: 'Rust',
  x: 320,
  y: 240,
})
assert.equal(useExternalLinkOverlayStore.getState().hoveredLink, null)
assert.equal(
  useExternalLinkOverlayStore.getState().contextMenu?.link.href,
  rootLink.href
)
store.closeContextMenu()
assert.equal(useExternalLinkOverlayStore.getState().contextMenu, null)

store.showFeedback('success', '已复制链接地址', rootLink.host)
assert.equal(
  useExternalLinkOverlayStore.getState().feedback?.message,
  '已复制链接地址'
)
store.clearFeedback()
assert.equal(useExternalLinkOverlayStore.getState().feedback, null)

console.log('external-links tests passed')
