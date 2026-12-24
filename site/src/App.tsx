import { useEffect, useRef, useState } from 'react'
import { Command } from './components/Command'
import { CowStage } from './components/CowStage'
import { Numbers, Platforms } from './components/Numbers'
import { Clauses, Rich } from './components/Rich'
import { CONTENT, HEADLINE, INSTALL, REPO, type Lang } from './content'

const LANG_KEY = 'cowwt-lang'

function initialLang(): Lang {
  const asked = new URLSearchParams(location.search).get('lang') ?? localStorage.getItem(LANG_KEY) ?? navigator.language
  return asked.toLowerCase().startsWith('zh') ? 'zh' : 'en'
}

const bodyText = 'max-w-[25em] text-lg leading-[1.75] md:text-xl md:leading-[1.75] short:max-w-[24em] short:text-base'

export default function App() {
  const main = useRef<HTMLElement>(null)
  const [lang, setLang] = useState<Lang>(initialLang)
  const t = CONTENT[lang]

  useEffect(() => {
    document.documentElement.lang = lang === 'zh' ? 'zh-CN' : 'en'
    document.title = t.title
  }, [lang, t])

  const toggle = () => {
    const next = lang === 'zh' ? 'en' : 'zh'
    localStorage.setItem(LANG_KEY, next)
    setLang(next)
  }

  return (
    <>
      <CowStage root={main} />
      <header className="absolute inset-x-0 top-0 z-10 text-white">
        <div className="wrap-shell flex flex-wrap items-center justify-between gap-x-8 py-4 md:py-5">
          <a href="#top" className="display text-[28px] leading-11">
            cowwt
          </a>
          <nav aria-label={t.nav.label} className="flex items-center gap-5 font-medium md:gap-7">
            <a href="#how" className="leading-11 underline-offset-6 hover:underline max-sm:hidden">
              {t.nav.how}
            </a>
            <a href="#numbers" className="leading-11 underline-offset-6 hover:underline max-sm:hidden">
              {t.nav.numbers}
            </a>
            <a href="#platforms" className="leading-11 underline-offset-6 hover:underline max-sm:hidden">
              {t.nav.platforms}
            </a>
            <a href={REPO} className="leading-11 underline-offset-6 hover:underline">
              GitHub
            </a>
            <button
              type="button"
              onClick={toggle}
              aria-label={t.switchTo}
              className="size-11 cursor-pointer rounded-lg border-2 border-white text-[15px] font-bold hover:bg-white hover:text-ink"
            >
              {lang === 'zh' ? 'EN' : '中'}
            </button>
          </nav>
        </div>
      </header>

      <main ref={main} id="top">
        <section data-act={0} className="h-[170svh] text-white">
          <div className="sticky top-0 h-svh">
            <div data-copy className="wrap-shell flex h-full flex-col gap-6 pt-24 wide:justify-center wide:gap-8 wide:pt-16 short:gap-3">
              <h1 lang="en" className="display text-[clamp(2.5rem,12.4vw,3.5rem)] leading-none md:text-[clamp(3.5rem,6.2vw,6.25rem)] short:text-4xl [&>span]:block">
                <Clauses parts={HEADLINE} />
              </h1>
              <p className="max-w-[20em] text-2xl leading-snug font-bold md:text-[clamp(1.375rem,2vw,1.75rem)] short:text-lg">{t.hero.lead}</p>
              <p className={bodyText}>
                <Rich text={t.hero.body} />
              </p>
              <div className="flex flex-wrap items-center gap-x-7 gap-y-3">
                <a
                  href="#install"
                  className="inline-flex min-h-13 items-center rounded-[10px] bg-white px-7 text-lg font-bold text-ink hover:bg-mist"
                >
                  {t.hero.install}
                </a>
                <a href="#how" className="text-lg leading-11 font-bold underline decoration-2 underline-offset-6 hover:decoration-4">
                  {t.hero.how}
                </a>
              </div>
            </div>
          </div>
        </section>

        {t.acts.map((act, i) => (
          <section key={i} id={i === 0 ? 'how' : undefined} data-act={i + 1} className={`h-[200svh] ${i === 3 ? 'text-white' : ''}`}>
            <div className="sticky top-0 h-svh">
              <div data-copy className="wrap-shell flex h-full flex-col gap-5 pt-20 wide:justify-center wide:gap-6 wide:pt-0 short:gap-3">
                <h2 className="display max-w-[8.2em] lang-en:max-w-[10em] text-[clamp(2.75rem,5.6vw,5rem)] leading-[1.08] lang-en:text-[clamp(2.5rem,4.5vw,4.25rem)] short:text-4xl">
                  <Clauses parts={act.title} />
                </h2>
                <p className={bodyText}>
                  <Rich text={act.body} />
                </p>
              </div>
            </div>
          </section>
        ))}

        <div className="relative">
          <Numbers t={t} />
          <Platforms t={t} />
        </div>

        <section id="install" data-act={6} className="min-h-svh text-white">
          <div data-copy className="wrap-shell flex min-h-svh flex-col gap-7 py-20 tall:pb-[52svh] wide:justify-center">
            <h2 className="display text-[clamp(3rem,6.6vw,6rem)] leading-[1.04] lang-en:text-[clamp(2.5rem,4.9vw,4.75rem)] [&>span]:block">
              <Clauses parts={t.install.title} />
            </h2>
            <div className="flex max-w-[560px] flex-col gap-2.5 wide:max-w-[min(560px,47vw)]">
              {INSTALL.map((c) => (
                <Command key={c} text={c} copy={t.install.copy} copied={t.install.copied} />
              ))}
            </div>
            <ul className="flex max-w-[34em] flex-col gap-2.5 wide:max-w-[min(34em,47vw)] text-[17px] leading-7">
              {t.install.notes.map((n) => (
                <li key={n}>
                  <Rich text={n} />
                </li>
              ))}
            </ul>
          </div>
        </section>
      </main>

      <footer className="relative border-t border-white/20 bg-ink text-white">
        <div className="wrap-shell flex flex-wrap items-center justify-between gap-x-10 gap-y-2 py-10">
          <span>{t.license}</span>
          <a href={REPO} className="leading-11 underline underline-offset-4 hover:decoration-2">
            github.com/congwa/cowwt
          </a>
        </div>
      </footer>
    </>
  )
}
