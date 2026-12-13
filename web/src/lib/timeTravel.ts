/**
 * Pure helpers for the time-travel bar and its calendar: formatting an app
 * instant, the month grid, the session's 15-minute slots, and the New York
 * <-> local conversions.
 *
 * The server speaks UTC instants and New York wall-clock `HH:MM`; the screen
 * shows the machine's zone. Every conversion goes through `Intl` with an
 * explicit `timeZone` — never arithmetic on offsets, which a DST week would
 * get wrong — and every function takes the display zone as an argument
 * (`undefined` = the machine's) so a test never depends on where it runs.
 */

import type { Instant, IsoDate, TimeStep, TimeSteps, TimeTravel } from '../api/types'
import { addDays, newYorkDateOf, parseIsoDate, toIsoDate } from './dates'
import { isTradingDay } from './tradingDays'

export const NEW_YORK = 'America/New_York'

/** The step buttons, left to right, with the field of `TimeSteps` each reads. */
export const STEP_BUTTONS: readonly {
  step: TimeStep
  key: keyof TimeSteps
  text: string
  label: string
}[] = [
  { step: '-1d', key: 'minus_1d', text: '−1d', label: 'Back one day' },
  { step: '-1h', key: 'minus_1h', text: '−1h', label: 'Back one hour' },
  { step: '-15m', key: 'minus_15m', text: '−15m', label: 'Back 15 minutes' },
  { step: '+15m', key: 'plus_15m', text: '+15m', label: 'Forward 15 minutes' },
  { step: '+1h', key: 'plus_1h', text: '+1h', label: 'Forward one hour' },
  { step: '+1d', key: 'plus_1d', text: '+1d', label: 'Forward one day' },
]

/** How often the `time_travel` answer is re-read while travelling: nothing
 *  moves on its own then, so this only catches a change made elsewhere. */
export const TRAVELLING_REFETCH_MS = 30_000

/** How far past a minute boundary a live re-read lands, so the server's
 *  present has certainly crossed it. */
const MINUTE_SLACK_MS = 250

/**
 * When to re-read `time_travel` next. Live, the calendar button names the
 * server's present to the minute, so the re-read is aligned to the next
 * wall-clock minute boundary (plus a little slack): the label turns over
 * within a moment of the real minute, never up to a minute late as a fixed
 * 30 s poll could leave it. It is the server's present, not a browser-side
 * ticker, because the server's present can be pinned (the demo's always
 * is). Travelling (or not answered yet as travelling), every 30 s.
 *
 * Epoch-millisecond minute boundaries are minute boundaries in every real
 * zone (all offsets are whole minutes).
 */
export function timeRefetchInterval(time: Pick<TimeTravel, 'live'> | undefined, nowMs: number): number {
  if (time !== undefined && !time.live) return TRAVELLING_REFETCH_MS
  const intoMinute = ((nowMs % 60_000) + 60_000) % 60_000
  return 60_000 - intoMinute + MINUTE_SLACK_MS
}

function parts(date: Date, options: Intl.DateTimeFormatOptions): Record<string, string> {
  const out: Record<string, string> = {}
  for (const part of new Intl.DateTimeFormat('en-US', options).formatToParts(date)) {
    out[part.type] = part.value
  }
  return out
}

/** `Mon Aug 31, 2026 · 11:00 AM CDT` — the instant on the `zone` clock. */
export function formatAppTime(instant: Instant | Date, zone?: string): string {
  const date = typeof instant === 'string' ? new Date(instant) : instant
  if (Number.isNaN(date.getTime())) return '—'
  const p = parts(date, {
    timeZone: zone,
    weekday: 'short',
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
    hour12: true,
    timeZoneName: 'short',
  })
  return `${p.weekday} ${p.month} ${p.day}, ${p.year} · ${p.hour}:${p.minute} ${p.dayPeriod} ${p.timeZoneName}`
}

/** The same instant on the New York clock, for the tooltip. */
export function formatNewYork(instant: Instant | Date): string {
  return formatAppTime(instant, NEW_YORK)
}

/** `h:mm AM TZ` — a session slot's label on the display clock. */
export function formatSlotTime(instant: Instant | Date, zone?: string): string {
  const date = typeof instant === 'string' ? new Date(instant) : instant
  const p = parts(date, {
    timeZone: zone,
    hour: 'numeric',
    minute: '2-digit',
    hour12: true,
    timeZoneName: 'short',
  })
  return `${p.hour}:${p.minute} ${p.dayPeriod} ${p.timeZoneName}`
}

/** `HH:MM` on the New York clock (24 h) — what `set_time_travel` takes. */
export function newYorkTimeOf(instant: Instant | Date): string {
  const date = typeof instant === 'string' ? new Date(instant) : instant
  const p = parts(date, { timeZone: NEW_YORK, hour: '2-digit', minute: '2-digit', hourCycle: 'h23' })
  return `${p.hour}:${p.minute}`
}

/** `Aug 31, 2026 11:00 AM CDT` for a status line ("as of …"), no weekday. */
export function formatAsOf(instant: Instant | Date, zone?: string): string {
  const date = typeof instant === 'string' ? new Date(instant) : instant
  if (Number.isNaN(date.getTime())) return '—'
  const p = parts(date, {
    timeZone: zone,
    month: 'short',
    day: 'numeric',
    year: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
    hour12: true,
    timeZoneName: 'short',
  })
  return `${p.month} ${p.day}, ${p.year} ${p.hour}:${p.minute} ${p.dayPeriod} ${p.timeZoneName}`
}

const MONTH_NAMES = [
  'January',
  'February',
  'March',
  'April',
  'May',
  'June',
  'July',
  'August',
  'September',
  'October',
  'November',
  'December',
] as const

export function monthName(month: number): string {
  return MONTH_NAMES[month - 1] ?? '???'
}

/** A month shown by the calendar: `month` is 1-12. */
export interface YearMonth {
  year: number
  month: number
}

export function yearMonthOf(date: IsoDate): YearMonth {
  const d = parseIsoDate(date)
  return { year: d.getUTCFullYear(), month: d.getUTCMonth() + 1 }
}

export function shiftMonth(at: YearMonth, delta: number): YearMonth {
  const index = at.year * 12 + (at.month - 1) + delta
  return { year: Math.floor(index / 12), month: (index % 12) + 1 }
}

export function compareMonth(a: YearMonth, b: YearMonth): number {
  return a.year * 12 + a.month - (b.year * 12 + b.month)
}

/**
 * The month as weeks of seven cells, Sunday first. A cell outside the month
 * is `null` (padding), so a click can never land on a neighbouring month.
 */
export function monthGrid({ year, month }: YearMonth): (IsoDate | null)[][] {
  const first = toIsoDate(new Date(Date.UTC(year, month - 1, 1)))
  const lead = parseIsoDate(first).getUTCDay()
  const length = new Date(Date.UTC(year, month, 0)).getUTCDate()
  const cells: (IsoDate | null)[] = Array.from({ length: lead }, () => null)
  for (let day = 0; day < length; day += 1) cells.push(addDays(first, day))
  while (cells.length % 7 !== 0) cells.push(null)
  const weeks: (IsoDate | null)[][] = []
  for (let i = 0; i < cells.length; i += 7) weeks.push(cells.slice(i, i + 7))
  return weeks
}

/**
 * Why a calendar day cannot be picked, or `null` when it can: not a trading
 * day, after the present's New York date (never the future), or before the
 * provider's first date.
 */
export function dayDisabledReason(
  day: IsoDate,
  presentDate: IsoDate | null,
  earliest: IsoDate | null,
): string | null {
  if (!isTradingDay(day)) return 'the market was closed'
  if (presentDate !== null && day > presentDate) return 'in the future'
  if (earliest !== null && day < earliest) return 'before the first available date'
  return null
}

/** One selectable time of the session. */
export interface SessionSlot {
  /** `HH:MM` New York — the request's `time`. */
  value: string
  instant: Instant
  /** The display-zone label. */
  label: string
}

/** Every 15 minutes from the open to the close, both ends included. */
export function sessionSlots(
  session: { open: Instant; close: Instant } | null,
  zone?: string,
): SessionSlot[] {
  if (session === null) return []
  const open = new Date(session.open).getTime()
  const close = new Date(session.close).getTime()
  if (!Number.isFinite(open) || !Number.isFinite(close) || close < open) return []
  const slots: SessionSlot[] = []
  for (let t = open; t <= close; t += 15 * 60_000) {
    const at = new Date(t)
    slots.push({ value: newYorkTimeOf(at), instant: at.toISOString(), label: formatSlotTime(at, zone) })
  }
  return slots
}

/** The present's New York date. */
export function presentDateOf(time: Pick<TimeTravel, 'present'>): IsoDate | null {
  return newYorkDateOf(time.present)
}
