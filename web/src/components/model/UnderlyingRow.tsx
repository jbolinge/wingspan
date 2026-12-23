/**
 * The underlying's own row, above the expiry strip in both Model views: its
 * last price, change, day range and 30-day IV, a Model cell for shares (a
 * stock) or units (an index, one delta each), and what the trades the graph
 * draws already hold.
 *
 * Last is not click-to-trade: one click for ±1 share is of no use, and an
 * index has no ask or bid.
 */

import { useSnapshot, useUnderlyingStats } from '../../api/queries'
import type { ChainUnderlying, IsoDate, Trade, UnderlyingStats } from '../../api/types'
import { parseIsoDate } from '../../lib/dates'
import { fmtNumber, fmtRatioPct, pnlColorClass } from '../../lib/format'
import { MINUS, effectiveTradeIds, fmtSignedQty, positionUnits, unitNoun, unitQuote } from '../../lib/model'
import { MAX_MODEL_UNITS, useAppStore } from '../../store/appStore'
import { QtyInput } from './QtyInput'

const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec']

function dayMonth(date: IsoDate): string {
  const d = parseIsoDate(date)
  return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()] ?? '???'}`
}

function ivTitle(stats: UnderlyingStats | undefined): string {
  const base = '30-day at-the-money implied volatility'
  const [first, second] = stats?.iv_expiries ?? []
  if (stats?.iv === null || stats?.iv === undefined || first === undefined) return `${base}.`
  return second === undefined
    ? `${base}, taken from the ${dayMonth(first)} options.`
    : `${base}, interpolated from the ${dayMonth(first)} and ${dayMonth(second)} options.`
}

function fmtChange(change: number | null): string {
  if (change === null || !Number.isFinite(change)) return '—'
  const text = fmtNumber(Math.abs(change), 2)
  if (change > 0) return `+${text}`
  return change < 0 && text !== '0.00' ? `${MINUS}${text}` : text
}

const HEAD = 'px-2 pt-1 text-[10px] font-medium tracking-wide whitespace-nowrap text-muted uppercase'
const BODY = 'num px-2 py-1 whitespace-nowrap'

export function UnderlyingRow({
  underlying,
  trades,
}: {
  underlying: ChainUnderlying
  /** The open trades; Position counts the ones the chain's Pos column does. */
  trades: readonly Trade[]
}) {
  const selected = useAppStore((s) => s.selected)
  const held = positionUnits(trades, effectiveTradeIds(selected, trades)).get(underlying) ?? 0
  const snapshot = useSnapshot().data
  // Mounted only while the Model tab is shown, which is when it is asked.
  const stats = useUnderlyingStats(underlying).data
  const qty = useAppStore((s) => s.model.units.find((u) => u.underlying === underlying)?.qty ?? 0)
  const setModelUnits = useAppStore((s) => s.setModelUnits)
  const quote = unitQuote(snapshot, underlying)
  const noun = unitNoun(underlying, 2)
  const positionTitle = `Position — the ${noun} held across the trades the risk graph draws (the selection, or every open trade when nothing is selected). Read-only.`
  const tint = held > 0 ? 'bg-accent-soft text-pos' : held < 0 ? 'bg-accent-soft text-neg' : ''
  const day = (value: number | null | undefined): string => fmtNumber(value ?? null, 2)

  return (
    <section aria-label="Underlying" className="ws-card shrink-0 overflow-x-auto">
      <table className="w-full border-collapse text-[11px]">
        <caption className="sr-only">
          {underlying}: price, day range, implied volatility and modeled {noun}
        </caption>
        <thead>
          <tr>
            <th scope="col" className={`${HEAD} text-left`}>
              Symbol
            </th>
            <th scope="col" className={`${HEAD} text-right`}>
              Last
            </th>
            <th scope="col" className={`${HEAD} text-right`}>
              Change
            </th>
            <th scope="col" className={`${HEAD} text-right`}>
              Open
            </th>
            <th scope="col" className={`${HEAD} text-right`}>
              High
            </th>
            <th scope="col" className={`${HEAD} text-right`}>
              Low
            </th>
            <th scope="col" className={`${HEAD} cursor-help text-right`} title={ivTitle(stats)}>
              IV 30d
            </th>
            <th
              scope="col"
              className={`${HEAD} cursor-help text-center`}
              title={`Modeled ${noun}: + buys, ${MINUS} sells. Each is one delta of ${underlying}.`}
            >
              Model
            </th>
            <th scope="col" className={`${HEAD} cursor-help text-center`} title={positionTitle}>
              Position
            </th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <th scope="row" className={`${BODY} text-left text-[12px] font-bold text-fg-strong`}>
              {underlying}
            </th>
            <td className={`${BODY} text-right font-semibold text-fg-strong`} data-col="last">
              {fmtNumber(quote?.last ?? null, 2)}
            </td>
            <td className={`${BODY} text-right ${pnlColorClass(quote?.change ?? null)}`} data-col="change">
              {fmtChange(quote?.change ?? null)}
            </td>
            <td className={`${BODY} text-right text-fg`} data-col="open">
              {day(stats?.open)}
            </td>
            <td className={`${BODY} text-right text-fg`} data-col="high">
              {day(stats?.high)}
            </td>
            <td className={`${BODY} text-right text-fg`} data-col="low">
              {day(stats?.low)}
            </td>
            <td className={`${BODY} text-right text-fg`} data-col="iv" title={ivTitle(stats)}>
              {fmtRatioPct(stats?.iv ?? null, 1)}
            </td>
            <td className="px-1 py-1" data-col="model">
              <QtyInput
                value={qty}
                max={MAX_MODEL_UNITS}
                label={`Model quantity, ${underlying} ${noun}`}
                onCommit={(next) => setModelUnits(underlying, next)}
              />
            </td>
            <td
              className={`${BODY} text-center font-semibold ${tint}`}
              data-col="pos"
              title={positionTitle}
            >
              {fmtSignedQty(held)}
            </td>
          </tr>
        </tbody>
      </table>
    </section>
  )
}
