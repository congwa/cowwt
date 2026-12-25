// 生成 README 的对比动图与分享预览图。数据改变时先更新 demo.html 里的实测值。
// 用法：
//   npm install --prefix <临时目录> puppeteer-core gifenc pngjs
//   (cd site && npm run build)
//   node scripts/media/render.mjs <临时目录> [Chrome 程序路径]
import { createServer } from 'node:http';
import { readFile, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { extname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const [tools, chrome = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'] = process.argv.slice(2);
const load = createRequire(join(resolve(tools), 'package.json'));
const puppeteer = load('puppeteer-core');
const { PNG } = load('pngjs');
const { GIFEncoder } = load('gifenc');

const here = fileURLToPath(new URL('.', import.meta.url));
const root = join(here, '../..');
const fonts = join(root, 'site/node_modules/@fontsource-variable');
const face = async (name, file) =>
  `@font-face{font-family:${name};font-weight:200 800;src:url(data:font/woff2;base64,${(await readFile(join(fonts, file))).toString('base64')})}`;
const css =
  (await face('Display', 'bricolage-grotesque/files/bricolage-grotesque-latin-wght-normal.woff2')) +
  (await face('Mono', 'jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2'));

const browser = await puppeteer.launch({ executablePath: chrome, args: ['--use-angle=metal', '--hide-scrollbars'] });
try {
  for (const lang of ['en', 'zh']) await demo(lang);
  await social();
} finally {
  await browser.close();
}

async function demo(lang) {
  const page = await browser.newPage();
  await page.setViewport({ width: 1200, height: 660 });
  await page.setContent(await readFile(join(here, 'demo.html'), 'utf8'));
  await page.addStyleTag({ content: css });
  await page.evaluate((l) => setup(l), lang);
  await page.evaluate(() => (draw(0), document.fonts.ready));
  const duration = await page.evaluate(() => DURATION);

  // 画面只有黑白灰，用 32 级灰阶；最后一个颜色表示“与上一帧相同”，用来减小体积。
  const LEVELS = 32;
  const palette = Array.from({ length: LEVELS }, (_, i) => Array(3).fill(Math.round((i * 255) / (LEVELS - 1))));
  palette.push([0, 0, 0]);
  const gif = GIFEncoder();
  const STEP = 0.1;
  const frames = [[0, 1000]];
  for (let t = STEP; t < duration; t += STEP) frames.push([t, STEP * 1000]);
  frames.push([duration, 4500]);
  let last;
  for (const [time, delay] of frames) {
    await page.evaluate((t) => draw(t), time);
    const { data, width, height } = PNG.sync.read(Buffer.from(await page.screenshot()));
    const now = new Uint8Array(width * height);
    for (let i = 0; i < now.length; i++) now[i] = Math.round((data[i * 4] * (LEVELS - 1)) / 255);
    const shown = last ? now.map((v, i) => (v === last[i] ? LEVELS : v)) : now;
    gif.writeFrame(shown, width, height, {
      palette: last ? undefined : palette, delay, repeat: 0, dispose: 1, transparent: Boolean(last), transparentIndex: LEVELS,
    });
    last = now;
  }
  gif.finish();
  const file = join(root, `docs/media/demo.${lang}.gif`);
  await writeFile(file, gif.bytes());
  console.log(`${file} ${frames.length} 帧 ${(gif.bytes().length / 1024).toFixed(0)} KB`);
  await page.close();
}

/** 用网站首屏的奶牛模型，换上适合缩略图的大字。 */
async function social() {
  const dist = join(root, 'site/dist');
  const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml' };
  const server = createServer(async (req, res) => {
    const path = new URL(req.url, 'http://x').pathname;
    const file = join(dist, path === '/' ? 'index.html' : path);
    try {
      const body = await readFile(file);
      res.writeHead(200, { 'content-type': types[extname(file)] ?? 'application/octet-stream' }).end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((done) => server.listen(0, '127.0.0.1', done));
  const page = await browser.newPage();
  await page.setViewport({ width: 1280, height: 640 });
  await page.goto(`http://127.0.0.1:${server.address().port}/`, { waitUntil: 'networkidle0' });
  await page.addStyleTag({
    content: `${css}
      header, main { visibility: hidden }
      canvas { transform: translateX(120px) }
      #card { position: fixed; inset: 0; z-index: 99; padding: 64px 72px; color: #fff; display: flex; flex-direction: column; justify-content: space-between }
      #card b { font: 800 34px/1 Display; letter-spacing: -.03em }
      #card h1 { font: 800 76px/1.04 Display; letter-spacing: -.035em }
      #card p { font: 700 30px/1.4 system-ui, 'PingFang SC'; margin-top: 24px }
      #card code { font: 24px Mono; color: #cfcfd1 }`,
  });
  await page.evaluate(() => {
    const card = document.createElement('div');
    card.id = 'card';
    card.innerHTML = '<b>cowwt</b><div><h1>Stop git worktrees<br>from eating<br>your disk</h1><p>157 MB down to 8 MB per worktree</p></div><code>npm install -g cowwt</code>';
    document.body.append(card);
  });
  await page.evaluate(() => document.fonts.ready);
  await new Promise((done) => setTimeout(done, 2500));
  const file = join(root, 'site/public/og.png');
  await writeFile(file, await page.screenshot());
  console.log(file);
  await page.close();
  server.close();
}
