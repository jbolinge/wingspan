/** Which underlying's trades Positions and Closed show: every group in the
 *  book, and any that has only modeled legs. */

import { errorDetail } from '../api/client'
import { useSetUnderlying, useUnderlyings } from '../api/queries'
import { parkedModelGroups, useAppStore } from '../store/appStore'
import { Spinner } from './ui'

export function GroupSelect() {
  const data = useUnderlyings().data
  const group = useAppStore((s) => s.group)
  const parked = useAppStore((s) => s.parked)
  const activeLegs = useAppStore((s) => s.model.legs.length + s.model.units.length)
  const set = useSetUnderlying()

  const modeled = new Set([...parkedModelGroups(parked), ...(activeLegs > 0 ? [group] : [])])
  const entries = new Map<string, string>()
  for (const { symbol, open_trades: open, closed_trades: closed } of data?.underlyings ?? []) {
    entries.set(symbol, open === 0 && closed === 0 && modeled.has(symbol) ? 'model' : String(open))
  }
  for (const symbol of modeled) if (!entries.has(symbol)) entries.set(symbol, 'model')
  // Before `underlyings` answers the control still names what is on screen.
  const shown = entries.has(group) ? [...entries] : [[group, ''] as const, ...entries]

  return (
    <span className="flex items-center gap-1.5">
      {set.error ? (
        <span role="alert" className="max-w-[24rem] truncate text-[11px] text-neg" title={errorDetail(set.error)}>
          {errorDetail(set.error)}
        </span>
      ) : null}
      {set.isPending ? <Spinner label="" /> : null}
      <label className="flex items-center gap-1">
        <span className="ws-label">Underlying</span>
        <select
          className="ws-input"
          value={set.isPending && set.symbol !== undefined && entries.has(set.symbol) ? set.symbol : group}
          disabled={set.isPending}
          onChange={(event) => void set.mutateAsync(event.target.value).catch(() => {})}
        >
          {shown.map(([symbol, meta]) => (
            <option key={symbol} value={symbol}>
              {meta === '' ? symbol : `${symbol} (${meta})`}
            </option>
          ))}
        </select>
      </label>
    </span>
  )
}

/** "No open ACME trades. 3 open on SPX." with a way there; null while the
 *  trades are elsewhere nowhere. A refusal shows in the `GroupSelect` of the
 *  same card. */
export function TradesElsewhere({ kind }: { kind: 'open' | 'closed' }) {
  const data = useUnderlyings().data
  const group = useAppStore((s) => s.group)
  const set = useSetUnderlying()
  const others = (data?.underlyings ?? []).filter(
    (u) => u.symbol !== group && (kind === 'open' ? u.open_trades : u.closed_trades) > 0,
  )
  // `underlyings` lists SPX first.
  const other = others[0]
  if (!other) return null
  const count = kind === 'open' ? other.open_trades : other.closed_trades
  return (
    <div className="px-3 py-6 text-center text-muted">
      <p className="m-0">
        No {kind} {group} trades. {count} {kind} on {other.symbol}.
      </p>
      <button
        type="button"
        className="ws-btn mt-2"
        disabled={set.isPending}
        onClick={() => void set.mutateAsync(other.symbol).catch(() => {})}
      >
        Show {other.symbol}
      </button>
    </div>
  )
}
