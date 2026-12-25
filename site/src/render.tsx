/** 构建时使用：生成各语言网页的 head 和正文。 */
import { StrictMode } from 'react'
import { renderToString } from 'react-dom/server'
import App from './App'
import { CONTENT, LANG_KEY, PATHS, type Lang } from './content'

const SITE = 'https://cowwt.com/'
const LOCALE = { zh: { html: 'zh-CN', og: 'zh_CN' }, en: { html: 'en', og: 'en_US' } }

/** 中文访客第一次打开首页时转到中文页；手动选过语言后以选择为准。 */
const CHOOSE = `try{var l=new URLSearchParams(location.search).get('lang')||localStorage.getItem('${LANG_KEY}')||navigator.language;if(/^zh/i.test(l))location.replace('${PATHS.zh}'+location.hash)}catch(e){}`

export const pages = (Object.keys(PATHS) as Lang[]).map((lang) => ({
  path: PATHS[lang],
  htmlLang: LOCALE[lang].html,
  head: renderToString(<Head lang={lang} />),
  body: renderToString(
    <StrictMode>
      <App lang={lang} />
    </StrictMode>,
  ),
}))

function Head({ lang }: { lang: Lang }) {
  const { title, description } = CONTENT[lang]
  const url = SITE + PATHS[lang]
  return (
    <>
      <title>{title}</title>
      {lang === 'en' && <script dangerouslySetInnerHTML={{ __html: CHOOSE }} />}
      <meta name="description" content={description} />
      <link rel="canonical" href={url} />
      <link rel="alternate" hrefLang="en" href={SITE + PATHS.en} />
      <link rel="alternate" hrefLang="zh" href={SITE + PATHS.zh} />
      <link rel="alternate" hrefLang="x-default" href={SITE} />
      <meta property="og:type" content="website" />
      <meta property="og:site_name" content="cowwt" />
      <meta property="og:locale" content={LOCALE[lang].og} />
      <meta property="og:url" content={url} />
      <meta property="og:title" content={title} />
      <meta property="og:description" content={description} />
      <meta property="og:image" content={`${SITE}og.png`} />
      <meta property="og:image:width" content="1280" />
      <meta property="og:image:height" content="640" />
      <meta property="og:image:alt" content="Stop git worktrees from eating your disk. 157 MB down to 8 MB per worktree." />
      <meta name="twitter:card" content="summary_large_image" />
      {/* 不运行脚本时没有随滚动变化的背景，统一用深底白字 */}
      <noscript>
        <style>{'main section[data-act]{height:auto;color:#fff}'}</style>
      </noscript>
    </>
  )
}
