import { useEffect, useRef, type RefObject } from 'react'
import type { Stage } from '../scene/Stage'

/** 每一幕的背景色，顺序与 ACTS 一致 */
const GROUND = ['ink', 'mist', 'mist', 'ash', 'ink', 'mist', 'ink'] as const
/** 减少动态效果时，每一幕只显示一个静止姿态 */
const STILLS = [0, 1, 2.1, 3.3, 4.1, 5.65, 6]
const LAST = GROUND.length - 1

const clamp01 = (v: number) => Math.min(1, Math.max(0, v))

/**
 * 固定在视口上的 3D 舞台。每个带 data-act 的区块对应一幕：
 * 区块顶端到达视口顶端时进入该幕，区块内的进度推动动作。
 */
export function CowStage({ root }: { root: RefObject<HTMLElement | null> }) {
  const canvas = useRef<HTMLCanvasElement>(null)
  const ground = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const sections = [...root.current!.querySelectorAll<HTMLElement>('[data-act]')]
    const reduced = matchMedia('(prefers-reduced-motion: reduce)')
    let stage: Stage | undefined
    let disposed = false
    let last = -1

    const measure = () => {
      const vh = window.innerHeight
      let p = 0
      for (const el of sections) {
        const act = Number(el.dataset.act)
        const box = el.getBoundingClientRect()
        if (act === LAST) {
          // 前面的不透明区块盖住舞台时直接换到最后一幕
          if (box.top < vh) p = LAST
          // 竖屏时文字较长，让奶牛跟在文字下方一起滚动
          const end = el.querySelector('[data-copy]')!.lastElementChild!.getBoundingClientRect().bottom
          const below = p === LAST && stage?.isPortrait() ? Math.max(0, end - vh * 0.46) : 0
          // 页脚出现后，画面随区块底边一起上移，不被页脚盖住
          const above = p === LAST ? Math.min(0, box.bottom - vh) : 0
          canvas.current!.style.transform = below + above ? `translateY(${below + above}px)` : ''
        } else if (box.top <= 0) p = act + clamp01(-box.top / box.height)

        const copy = el.querySelector<HTMLElement>('[data-copy]')
        if (copy && act !== LAST) {
          const top = copy.parentElement!.getBoundingClientRect().top
          const shown = clamp01(1.35 - Math.abs(top) / (vh * 0.4))
          copy.style.opacity = reduced.matches ? '' : String(shown)
          copy.style.visibility = shown > 0 || reduced.matches ? '' : 'hidden'
        }
      }
      const act = Math.min(LAST, Math.floor(p + 0.25))
      ground.current!.style.backgroundColor = `var(--color-${GROUND[act]})`
      const jump = last < 0 || (p === LAST) !== (last === LAST)
      stage?.scrollTo(reduced.matches ? STILLS[act] : p, jump)
      last = p
    }

    const start = async () => {
      const { Stage } = await import('../scene/Stage')
      await document.fonts.load('700 40px "JetBrains Mono Variable"').catch(() => undefined)
      if (disposed || !canvas.current) return
      stage?.dispose()
      try {
        stage = new Stage(canvas.current, reduced.matches)
      } catch {
        return // 没有 WebGL 时只显示文字，内容依然完整
      }
      last = -1
      measure()
      canvas.current.style.opacity = '1'
    }

    measure()
    void start()
    window.addEventListener('scroll', measure, { passive: true })
    window.addEventListener('resize', measure)
    const onReduced = () => {
      stage?.setStill(reduced.matches)
      measure()
    }
    reduced.addEventListener('change', onReduced)
    return () => {
      disposed = true
      window.removeEventListener('scroll', measure)
      window.removeEventListener('resize', measure)
      reduced.removeEventListener('change', onReduced)
      stage?.dispose()
    }
  }, [root])

  return (
    <div ref={ground} aria-hidden="true" className="fixed inset-0 -z-10 h-lvh overflow-hidden bg-ink transition-colors duration-500 motion-reduce:transition-none">
      <canvas ref={canvas} className="size-full opacity-0 transition-opacity duration-500" />
    </div>
  )
}
