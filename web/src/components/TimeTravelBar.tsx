/**
 * The time-travel control, centred in the tab row: step back/forward by a
 * day, an hour or 15 minutes, a calendar button that names the app's clock,
 * and Live. Looking at the past is amber (unmistakable); Live is the way
 * back. With no history provider the whole group is inert and the reason is
 * written out beside it.
 *
 * Every refusal (no data at that time, the future…) is shown inline in the
 * server's own words — a move never fails silently, and a refused move
 * leaves the app where it was.
 */

import { useId, useRef, useState } from 'react'
import { errorDetail } from '../api/client'
import { useSetTimeTravel, useTimeTravel } from '../api/queries'
import { formatAppTime, formatNewYork, STEP_BUTTONS } from '../lib/timeTravel'
import { CalendarPopover } from './CalendarPopover'

export function TimeTravelBar({ zone }: { zone?: string }) {
  const query = useTimeTravel()
  const set = useSetTimeTravel()
  const time = query.data
  const [open, setOpen] = useState(false)
  const calendar = useRef<HTMLButtonElement>(null)
  const reasonId = useId()

  const available = time?.available === true
  const pending = set.isPending
  const live = time?.live ?? true
  // While a move is pending the controls refuse clicks via `aria-disabled`,
  // never the `disabled` attribute: a disabled element drops keyboard focus,
  // so a keyboard user would have to Tab back after every press (and the
  // calendar's focus-return would be undone by the very next render).
  // `disabled` is kept for what cannot be pressed at all: no history
  // provider, or a step with nowhere to land.
  const unavailable = !available
  const busy = pending ? BUSY : ''

  const close = (): void => {
    setOpen(false)
    calendar.current?.focus()
  }

  return (
    <>
      {/* Spacer: tabs | flex-1 | bar | flex-1 centres the bar in the rest. */}
      <div className="min-w-0 flex-1" aria-hidden="true" />
      <div
        role="group"
        aria-label="Time travel"
        aria-describedby={time && !available ? reasonId : undefined}
        title={time && !available ? (time.reason ?? undefined) : undefined}
        className="relative flex items-center gap-1"
      >
        {STEP_BUTTONS.slice(0, 3).map((b) => (
          <StepButton
            key={b.step}
            def={b}
            target={time?.steps[b.key] ?? null}
            unavailable={unavailable}
            pending={pending}
            onStep={(step) => set.mutate({ step })}
          />
        ))}

        <button
          ref={calendar}
          type="button"
          className={`ws-btn num min-w-[14.5rem] justify-center ${busy} ${
            live ? '' : 'border-warn bg-warn/10 font-semibold text-warn'
          }`}
          aria-haspopup="dialog"
          aria-expanded={open}
          aria-label={time ? `Choose the date and time. Now ${formatAppTime(time.at, zone)}` : 'Choose the date and time'}
          title={time ? `${formatNewYork(time.at)} (New York)` : undefined}
          disabled={unavailable}
          aria-disabled={pending || undefined}
          onClick={() => {
            if (!pending) setOpen((v) => !v)
          }}
        >
          <span aria-hidden="true">▦</span>
          {time ? formatAppTime(time.at, zone) : '…'}
        </button>
        {open && time ? (
          <CalendarPopover
            time={time}
            trigger={calendar}
            zone={zone}
            onPick={(request) => set.mutate(request)}
            onClose={close}
          />
        ) : null}

        {STEP_BUTTONS.slice(3).map((b) => (
          <StepButton
            key={b.step}
            def={b}
            target={time?.steps[b.key] ?? null}
            unavailable={unavailable}
            pending={pending}
            onStep={(step) => set.mutate({ step })}
          />
        ))}

        <button
          type="button"
          className={`ws-btn ${busy}`}
          aria-pressed={live}
          aria-disabled={pending || undefined}
          title={live ? 'Showing the present' : 'Back to the present'}
          onClick={() => {
            if (!live && !pending) set.mutate({ live: true })
          }}
        >
          <span
            aria-hidden="true"
            className="inline-block h-1.5 w-1.5 rounded-full"
            style={{ background: live ? 'var(--ws-pos)' : 'var(--ws-faint)' }}
          />
          Live
        </button>

        <span className="inline-flex w-3 justify-center" aria-live="polite">
          {pending ? (
            <span
              role="status"
              aria-label="Moving in time"
              className="inline-block h-3 w-3 animate-spin rounded-full border-2 border-line border-t-accent"
            />
          ) : null}
        </span>
      </div>
      {/* No history provider: say so on screen, not only in a tooltip — a
          greyed-out control with no explanation reads as a bug. The short
          form is what fits beside the bar at 1280 px (the cell takes more of
          the spare width for it); the provider's full sentence is the
          tooltip and what a screen reader is given. */}
      <div className={`min-w-0 ${time && !available ? 'flex-[3]' : 'flex-1'}`}>
        {time && !available ? (
          <span
            id={reasonId}
            data-time-unavailable
            className="ml-2 block truncate text-[11px] text-muted"
            title={time.reason ?? undefined}
          >
            {UNAVAILABLE}
            <span className="sr-only">. {time.reason}</span>
          </span>
        ) : (
          <TimeError error={set.isError ? set.error : null} />
        )}
      </div>
    </>
  )
}

/** What the bar says beside itself when no provider can serve the past. */
const UNAVAILABLE = 'Option data not available for past times'

/** The dimmed look of a control refusing clicks while a move is pending. */
const BUSY = 'aria-disabled:cursor-default aria-disabled:opacity-50'

function StepButton({
  def,
  target,
  unavailable,
  pending,
  onStep,
}: {
  def: (typeof STEP_BUTTONS)[number]
  target: string | null
  unavailable: boolean
  /** A move is on its way: refuse the click but keep focus (see the bar). */
  pending: boolean
  onStep: (step: (typeof STEP_BUTTONS)[number]['step']) => void
}) {
  return (
    <button
      type="button"
      className={`ws-btn num ${pending ? BUSY : ''}`}
      aria-label={def.label}
      title={target === null ? undefined : `${def.label}: ${formatNewYork(target)} (New York)`}
      disabled={unavailable || target === null}
      aria-disabled={pending || undefined}
      onClick={() => {
        if (!pending) onStep(def.step)
      }}
    >
      {def.text}
    </button>
  )
}

/** The refusal sentence, in the nav row's right-hand cell: it uses the spare
 *  width and never makes the row taller. */
function TimeError({ error }: { error: unknown }) {
  if (error === null) return null
  const detail = errorDetail(error)
  return (
    <span
      role="alert"
      data-time-error
      className="ml-2 block truncate text-[11px] text-neg"
      title={detail}
    >
      {detail}
    </span>
  )
}
