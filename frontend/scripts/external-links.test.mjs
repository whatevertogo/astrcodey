import assert from 'node:assert/strict'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import {
  clampMenuPosition,
  classifyExternalLink,
  formatMarkdownLink,
} from '../src/lib/externalLinks.ts'
import MarkdownRenderer from '../src/components/Chat/MarkdownRenderer.tsx'

// 1. URL classification: display metadata, UTF-8 byte cap parity with Rust, and boundary rejections
assert.deepEqual(
  classifyExternalLink('  https://matklad.github.io/2021/09/04/builds.html#s '),
  {
    kind: 'web',
    protocol: 'https',
    href: 'https://matklad.github.io/2021/09/04/builds.html#s',
    host: 'matklad.github.io',
    pathHint: '/2021/09/04/builds.html#s',
  }
)
assert.equal(classifyExternalLink('https://rust-lang.org/')?.pathHint, '')
assert.deepEqual(
  classifyExternalLink('mailto:dev@astrcode.dev?subject=Bug%20Report'),
  {
    kind: 'mailto',
    protocol: 'mailto',
    href: 'mailto:dev@astrcode.dev?subject=Bug%20Report',
    host: 'dev@astrcode.dev',
    pathHint: '主题: Bug Report',
  }
)

// Multibyte Unicode URL: fewer than 8192 UTF-16 code units, but exceeds 8192 UTF-8 bytes.
const oversizedUtf8 = `https://example.com/${'中'.repeat(3000)}`
assert.ok(oversizedUtf8.length < 8192)
for (const rejected of [
  'http://tauri.localhost./index.html',
  'https://sub.TAURI.LOCALHOST/view',
  'mailto:',
  'https://example.com/a\r\nb',
  oversizedUtf8,
]) {
  assert.equal(classifyExternalLink(rejected), null, `must reject ${rejected}`)
}

// 2. Markdown link formatting: backslash+bracket escaping and injection-safe destinations
assert.equal(
  formatMarkdownLink(
    'a\\ [b]\\',
    'https://en.wikipedia.org/wiki/Rust_(programming_language)'
  ),
  '[a\\\\ \\[b\\]\\\\](https://en.wikipedia.org/wiki/Rust_(programming_language))'
)
assert.equal(
  formatMarkdownLink(
    'Attacker',
    'https://example.com/>)![x](https://evil.example/img'
  ),
  '[Attacker](<https://example.com/%3E)![x](https://evil.example/img>)'
)
assert.equal(
  formatMarkdownLink('   ', 'https://doc.rust-lang.org/book/'),
  '[doc.rust-lang.org](https://doc.rust-lang.org/book/)'
)

// 3. Viewport-aware menu clamping & flipping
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

// 4. MarkdownRenderer SSR: web/mailto links, ExternalLink rejections (bypassing transformMarkdownUrl),
//    and FileChip rendering for workspace file references
const markup = renderToStaticMarkup(
  createElement(MarkdownRenderer, {
    text: [
      '- [Size Matters](https://matklad.github.io/size.html)',
      '- [Email](mailto:dev@astrcode.dev)',
      '- [Internal Host](http://tauri.localhost/secret)',
      '- [Empty Mail](mailto:)',
      '- [Outside File](file:///etc/passwd)',
      '- [Local File](crates/astrcode-core/src/lib.rs#L12)',
    ].join('\n'),
  })
)
assert.match(
  markup,
  /<a href="https:\/\/matklad\.github\.io\/size\.html"[^>]*target="_blank"[^>]*rel="noopener noreferrer"[^>]*>Size Matters<svg/
)
assert.match(markup, /<a href="mailto:dev@astrcode\.dev"/)
assert.doesNotMatch(
  markup,
  /<a href="mailto:dev@astrcode\.dev"[^>]*target="_blank"/
)
assert.doesNotMatch(markup, /tauri\.localhost/)
assert.doesNotMatch(markup, /file:\/\/\/etc\/passwd/)
assert.match(markup, /<span>Internal Host<\/span>/)
assert.match(markup, /<span>Empty Mail<\/span>/)
assert.match(markup, /<span>Outside File<\/span>/)
assert.match(
  markup,
  /<button type="button"[^>]*title="crates\/astrcode-core\/src\/lib\.rs"[^>]*>.*#L12<\/span><\/button>/
)
assert.doesNotMatch(markup, /<a[^>]*crates\/astrcode-core\/src\/lib\.rs/)

console.log('external-links tests passed')
