import { useEffect, useState } from 'react'

export function Command({ text, copy, copied }: { text: string; copy: string; copied: string }) {
  const [done, setDone] = useState(false)
  useEffect(() => {
    if (!done) return
    const id = setTimeout(() => setDone(false), 1800)
    return () => clearTimeout(id)
  }, [done])

  return (
    <div className="flex items-center justify-between gap-3 rounded-[10px] bg-white/10 py-1.5 pr-1.5 pl-5 text-white">
      <code className="font-mono text-[15px] leading-6 [overflow-wrap:anywhere]">{text}</code>
      <button
        type="button"
        aria-label={`${copy}: ${text}`}
        onClick={() => navigator.clipboard.writeText(text).then(() => setDone(true), () => undefined)}
        className="min-h-11 min-w-18 shrink-0 cursor-pointer rounded-md bg-white px-3 text-[15px] font-bold text-ink hover:bg-mist"
      >
        <span aria-live="polite">{done ? copied : copy}</span>
      </button>
    </div>
  )
}
