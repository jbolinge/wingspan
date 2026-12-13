/**
 * The time-travel calendar: a month grid (Sunday first) and a "Time" picker
 * for the day's session. A day is selectable only when the market was open
 * on it, it is not after the present's New York date, and the history
 * provider reaches back to it. No dependency: the grid is `lib/timeTravel`.
 *
 * Esc and an outside mousedown close it (the opening button is excluded from
 * the latter so its own click toggles); the parent returns focus to that
 * button. It is a labelled, non-modal dialog.
 */

import { useEffect, useId, useMemo, useRef, useState } from 'react'
import type { IsoDate, TimeTravel, TimeTravelRequest } from '../api/types'
import { parseIsoDate } from '../lib/dates'
import {
  compareMonth,
  dayDisabledReason,
  monthGrid,
  monthName,
  newYorkTimeOf,
  presentDateOf,
  sessionSlots,
  shiftMonth,
  yearMonthOf,
} from '../lib/timeTravel'

const WEEKDAYS = [
  ['Su', 'Sunday'],
  ['Mo', 'Monday'],
  ['Tu', 'Tuesday'],
  ['We', 'Wednesday'],
  ['Th', 'Thursday'],
  ['Fr', 'Friday'],
  ['Sa', 'Saturday'],
] as const

const DAY_LABEL = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  weekday: 'long',
  year: 'numeric',
  month: 'long',
  day: 'numeric',
})

export function CalendarPopover({
  time,
  trigger,
  zone,
  onPick,
  onClose,
}: {
  time: TimeTravel
  /** The button that opens the dialog (see the outside-click note above). */
  trigger: React.RefObject<HTMLButtonElement | null>
  /** Display zone for the time labels; the machine's when omitted. */
  zone?: string
  onPick: (request: TimeTravelRequest) => void
  onClose: () => void
}) {
  const titleId = useId()
  const timeId = useId()
  const ref = useRef<HTMLDivElement>(null)
  const [view, setView] = useState(() => yearMonthOf(time.date))
  const presentDate = presentDateOf(time)
  const earliestMonth = time.earliest === null ? null : yearMonthOf(time.earliest)
  const presentMonth = presentDate === null ? null : yearMonthOf(presentDate)
  const weeks = useMemo(() => monthGrid(view), [view])
  const slots = useMemo(() => sessionSlots(time.session, zone), [time.session, zone])
  const current = newYorkTimeOf(time.at)
  const slotValue = slots.some((slot) => slot.value === current) ? current : ''

  const prev = shiftMonth(view, -1)
  const next = shiftMonth(view, 1)
  const prevDisabled = earliestMonth !== null && compareMonth(prev, earliestMonth) < 0
  const nextDisabled = presentMonth !== null && compareMonth(next, presentMonth) > 0

  // Focus the app's own day (or the first selectable one) on open.
  useEffect(() => {
    const root = ref.current
    if (!root) return
    const target =
      root.querySelector<HTMLElement>('button[data-day][aria-pressed="true"]:not(:disabled)') ??
      root.querySelector<HTMLElement>('button[data-day]:not(:disabled)') ??
      root.querySelector<HTMLElement>('button')
    target?.focus()
    // Only on open: a later month change keeps focus on its own button.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  useEffect(() => {
    const onMouseDown = (event: MouseEvent): void => {
      const target = event.target as Node
      if (trigger.current?.contains(target)) return
      if (ref.current && !ref.current.contains(target)) onClose()
    }
    document.addEventListener('mousedown', onMouseDown)
    return () => document.removeEventListener('mousedown', onMouseDown)
  }, [onClose, trigger])

  const pick = (day: IsoDate): void => {
    onPick({ date: day })
    onClose()
  }

  return (
    <div
      ref={ref}
      role="dialog"
      aria-labelledby={titleId}
      onKeyDown={(event) => {
        if (event.key === 'Escape') {
          event.preventDefault()
          event.stopPropagation()
          onClose()
        }
      }}
      className="absolute top-full left-1/2 z-50 mt-1 w-64 -translate-x-1/2 rounded border border-line bg-surface-3 p-2 text-[12px] font-normal text-fg shadow-lg"
      style={{ boxShadow: 'var(--ws-shadow)' }}
    >
      <div className="mb-1 flex items-center justify-between">
        <button
          type="button"
          className="ws-btn"
          aria-label="Previous month"
          disabled={prevDisabled}
          onClick={() => setView(prev)}
        >
          ‹
        </button>
        <h2 id={titleId} aria-live="polite" className="m-0 text-[12px] font-semibold text-fg-strong">
          {monthName(view.month)} {view.year}
        </h2>
        <button
          type="button"
          className="ws-btn"
          aria-label="Next month"
          disabled={nextDisabled}
          onClick={() => setView(next)}
        >
          ›
        </button>
      </div>

      <table className="w-full border-collapse text-center">
        <thead>
          <tr>
            {WEEKDAYS.map(([short, long]) => (
              <th key={long} scope="col" abbr={long} className="pb-0.5 text-[10px] font-normal text-muted">
                {short}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {weeks.map((week, row) => (
            <tr key={row}>
              {week.map((day, col) => {
                if (day === null) return <td key={col} />
                const why = dayDisabledReason(day, presentDate, time.earliest)
                const isApp = day === time.date
                const isPresent = day === presentDate
                const label = DAY_LABEL.format(parseIsoDate(day))
                return (
                  <td key={col} className="p-px">
                    <button
                      type="button"
                      data-day={day}
                      disabled={why !== null}
                      aria-pressed={isApp}
                      aria-current={isPresent ? 'date' : undefined}
                      aria-label={label}
                      title={why === null ? (isPresent ? `${label} (today)` : label) : `${label}: ${why}`}
                      onClick={() => pick(day)}
                      className={`num h-6 w-full rounded border text-[11px] ${
                        isApp
                          ? 'border-warn bg-warn/20 font-semibold text-fg-strong'
                          : isPresent
                            ? 'border-accent bg-transparent text-fg-strong'
                            : 'border-transparent bg-transparent text-fg hover:bg-surface-2'
                      } disabled:cursor-default disabled:text-faint disabled:opacity-40 disabled:hover:bg-transparent`}
                    >
                      {parseIsoDate(day).getUTCDate()}
                    </button>
                  </td>
                )
              })}
            </tr>
          ))}
        </tbody>
      </table>

      <div className="mt-2 flex items-center gap-2">
        <label htmlFor={timeId} className="ws-label">
          Time
        </label>
        <select
          id={timeId}
          className="ws-input min-w-0 flex-1"
          value={slotValue}
          disabled={slots.length === 0}
          onChange={(event) => {
            if (event.target.value === '') return
            onPick({ date: time.date, time: event.target.value })
            onClose()
          }}
        >
          {slotValue === '' ? (
            <option value="" disabled>
              {slots.length === 0 ? 'No session' : '—'}
            </option>
          ) : null}
          {slots.map((slot) => (
            <option key={slot.value} value={slot.value}>
              {slot.label}
            </option>
          ))}
        </select>
      </div>
    </div>
  )
}
