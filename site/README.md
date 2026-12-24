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
- 产物在 `dist/`，使用相对路径，可以部署到任意静态托管或子目录。
  Output goes to `dist/` with relative paths, so it can be hosted anywhere, including a subdirectory.
