import type { Content } from '../content'
import { Clauses } from './Rich'

const TIME = { unit: 's', values: [1.6, 0.49, 1.38], digits: 2 }
const DISK = { unit: 'MB', values: [157, 8, 30], digits: 0 }

function Bars({ title, rows, data }: { title: string; rows: string[]; data: typeof TIME }) {
  const max = Math.max(...data.values)
  return (
    <div className="flex flex-col gap-6">
      <h3 className="text-xl font-bold">{title}</h3>
      <ul className="flex flex-col gap-6">
        {rows.map((row, i) => (
          <li key={i} className="flex flex-col gap-2">
            <div className="flex items-baseline justify-between gap-4">
              <span>{row}</span>
              <span className="shrink-0 font-mono font-bold">
                {data.values[i].toFixed(data.digits)} {data.unit}
              </span>
            </div>
            <div
              aria-hidden="true"
              className={`h-5 rounded-r ${i ? 'bg-ink' : 'bg-stone'}`}
              style={{ width: `${(data.values[i] / max) * 100}%` }}
            />
          </li>
        ))}
      </ul>
    </div>
  )
}

export function Numbers({ t }: { t: Content }) {
  return (
    <section id="numbers" className="bg-paper">
      <div className="wrap-shell flex flex-col gap-14 py-24 md:py-30">
        <h2 className="display text-[clamp(2.75rem,5.6vw,5rem)] leading-[1.08]">
          <Clauses parts={t.numbers.title} />
        </h2>
        <div className="grid gap-x-18 gap-y-14 lg:grid-cols-2">
          <Bars title={t.numbers.time} rows={t.numbers.rows} data={TIME} />
          <Bars title={t.numbers.disk} rows={t.numbers.rows} data={DISK} />
        </div>
        <p className="max-w-[44em] leading-7 text-slate">{t.numbers.note}</p>
      </div>
    </section>
  )
}

export function Platforms({ t }: { t: Content }) {
  const { title, head, rows } = t.platforms
  return (
    <section id="platforms" className="bg-paper">
      <div className="wrap-shell flex flex-col gap-10 pb-24 md:pb-30">
        <h2 className="display text-[clamp(2.25rem,4vw,3.5rem)] leading-[1.12]">
          <Clauses parts={title} />
        </h2>
        {/* 窄屏把每一行改排成一组，不需要横向滚动 */}
        <table className="w-full text-left text-[17px] leading-7 max-md:block">
          <thead className="border-b-2 border-ink text-base max-md:sr-only">
            <tr>
              {head.map((h) => (
                <th key={h} scope="col" className="py-4 pr-5 font-bold first:w-[24%]">
                  {h}
                </th>
              ))}
            </tr>
          </thead>
          <tbody className="max-md:block">
            {rows.map(([name, yes, no]) => (
              <tr key={name} className="border-b border-line max-md:block max-md:py-5">
                <th scope="row" className="py-5 pr-5 align-top font-bold max-md:block max-md:p-0 max-md:text-xl">
                  {name}
                </th>
                <td className="py-5 pr-5 align-top max-md:block max-md:px-0 max-md:pt-2 max-md:pb-0">
                  <span className="block text-sm text-slate md:hidden">{head[1]}</span>
                  {yes}
                </td>
                <td className="py-5 align-top max-md:block max-md:px-0 max-md:pt-2 max-md:pb-0">
                  <span className="block text-sm text-slate md:hidden">{head[2]}</span>
                  {no}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  )
}
