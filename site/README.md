# cowwt 门户网站 / Website

Vite、React、Tailwind CSS 与 three.js。Built with Vite, React, Tailwind CSS and three.js.

```bash
npm install
```

```bash
npm run dev
```

```bash
npm run build
```

- `src/content.ts`：中英文文案。改动标题后，`dev` 与 `build` 会自动重新生成标题字体子集。
  Copy in Chinese and English. The heading font subset is regenerated automatically by `dev` and `build`.
- `src/scene/cowShape.ts`：奶牛的方块造型。The block model of the cow.
- `src/scene/Stage.ts`：随滚动推进的动作时间线。The scroll-driven timeline.
- `src/render.tsx`、`scripts/prerender.mjs`：构建时把正文写进网页，英文在 `/`，中文在 `/zh/`。
  At build time the text is written into the pages: English at `/`, Chinese at `/zh/`.
- `public/sitemap.xml`、`public/robots.txt`：供搜索引擎使用；增加语言时同步修改。
  For search engines. Update them when adding a language.
- 产物在 `dist/`，部署时上传整个目录（包括 `zh/`）。
  Output goes to `dist/`. Deploy the whole directory, including `zh/`.
