// 在 vite build 之后运行：把正文写进网页，并为每种语言各生成一个网页。
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { createServer } from 'vite'

const dist = new URL('../dist/', import.meta.url)
const vite = await createServer({ appType: 'custom', logLevel: 'warn', server: { middlewareMode: true, ws: false } })
try {
  const { pages } = await vite.ssrLoadModule('/src/render.tsx')
  const template = await readFile(new URL('index.html', dist), 'utf8')
  const fill = (html, mark, text) => {
    if (html.split(mark).length !== 2) throw new Error(`index.html 中应有且只有一处 ${mark}`)
    return html.replace(mark, () => text)
  }
  for (const { path, htmlLang, head, body } of pages) {
    let html = path ? template.replaceAll('"./', '"../') : template
    html = fill(html, '<html lang="en">', `<html lang="${htmlLang}">`)
    html = fill(html, '<title>cowwt</title>', head)
    html = fill(html, '<div id="root"></div>', `<div id="root">${body}</div>`)
    await mkdir(new URL(path, dist), { recursive: true })
    await writeFile(new URL(`${path}index.html`, dist), html)
    console.log(`dist/${path}index.html ${htmlLang}`)
  }
} finally {
  await vite.close()
}
