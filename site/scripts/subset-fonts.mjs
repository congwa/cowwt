// 中文标题字体只保留页面标题用到的字，避免加载几兆字节的完整字库。
import { readFile, writeFile, mkdir } from 'node:fs/promises'
import subsetFont from 'subset-font'

const root = new URL('..', import.meta.url)
const pkg = new URL('node_modules/@fontsource/noto-sans-sc/', root)
const out = new URL('src/generated/', root)

const content = await readFile(new URL('src/content.ts', root), 'utf8')
const titles = [...content.matchAll(/title: \[([^\]]*)\]/g)].map((m) => m[1]).join('')
const wanted = [...new Set(titles)].filter((c) => c.codePointAt(0) >= 0x3000).sort()

const css = await readFile(new URL('900.css', pkg), 'utf8')
const faces = [...css.matchAll(/url\(\.\/(files\/[^)]+\.woff2)\)[\s\S]*?unicode-range: ([^;]+);/g)].map(([, file, range]) => ({
  file,
  ranges: range.split(',').map((r) => r.trim().slice(2).split('-').map((h) => parseInt(h, 16))),
}))

const missing = new Set(wanted)
let result = '/* 由 scripts/subset-fonts.mjs 生成 */\n'
let bytes = 0
for (const { file, ranges } of faces) {
  const chars = [...missing].filter((c) => {
    const p = c.codePointAt(0)
    return ranges.some(([a, b = a]) => p >= a && p <= b)
  })
  if (!chars.length) continue
  chars.forEach((c) => missing.delete(c))
  const font = await subsetFont(await readFile(new URL(file, pkg)), chars.join(''), { targetFormat: 'woff2' })
  bytes += font.length
  const range = chars.map((c) => `U+${c.codePointAt(0).toString(16)}`).join(',')
  result += `@font-face{font-family:"Cow Heading SC";font-weight:900;font-display:swap;src:url(data:font/woff2;base64,${font.toString('base64')}) format("woff2");unicode-range:${range}}\n`
}
if (missing.size) throw new Error(`字体缺字：${[...missing].join('')}`)
await mkdir(out, { recursive: true })
await writeFile(new URL('heading-font.css', out), result)
console.log(`标题字体：${wanted.length} 个字，${(bytes / 1024).toFixed(1)} KB`)
