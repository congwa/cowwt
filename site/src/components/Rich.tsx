/** 渲染带反引号代码片段的一段文字。 */
export function Rich({ text }: { text: string }) {
  return text.split('`').map((part, i) =>
    i % 2 ? (
      <code key={i} className="font-mono text-[0.92em] font-bold">
        {part}
      </code>
    ) : (
      part
    ),
  )
}

/** 标题：只在短句之间换行。 */
export function Clauses({ parts }: { parts: string[] }) {
  return parts.map((part, i) => (
    <span key={i} className="inline-block">
      {part}
      {i < parts.length - 1 && '\u00a0'.repeat(/[\x20-\x7e]$/.test(part) ? 1 : 0)}
    </span>
  ))
}
