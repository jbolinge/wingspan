/** Derives the status-bar provider pill from `/market/snapshot`.
 *
 *  The pill must never over-promise: the snapshot carries the sources actually
 *  used plus the reasons the preferred ones were skipped, and the worst source
 *  in play decides the state. */

import type { MarketSnapshot, QuoteSource } from '../api/types'
import { fmtAge } from './format'

export const PROVIDER_STATES = ['LIVE', 'DELAYED', 'STALE', 'OFFLINE', 'DEMO', 'HISTORY', 'UNKNOWN'] as const
export type ProviderState = (typeof PROVIDER_STATES)[number]

export type ProviderTone = 'pos' | 'info' | 'warn' | 'neg' | 'muted'

export interface ProviderPill {
  state: ProviderState
  /** Short source name, e.g. `Schwab`. */
  source: string
  /** Full pill text, e.g. `DELAYED · yfinance`. */
  label: string
  /** Parenthetical shown next to the pill, e.g. `Schwab: token file missing`. */
  detail: string | null
  /** Every degraded reason, for the tooltip. */
  reasons: string[]
  tone: ProviderTone
}

const SOURCE_LABEL: Record<QuoteSource, string> = {
  thetadata: 'Theta Data',
  schwab: 'Schwab',
  tastytrade: 'tastytrade',
  yfinance: 'yfinance',
  cache: 'cache',
  statement: 'statement marks',
  fixture: 'fixture',
}

export function sourceLabel(source: QuoteSource | null | undefined): string {
  return source ? SOURCE_LABEL[source] : 'unknown'
}

/** Worst source wins: statement > cache > fixture > yfinance > live.
 *
 *  Theta Data is a live feed too (a local terminal streaming real-time
 *  quotes), so it ranks level with Schwab and tastytrade.
 *
 *  tastytrade ranks level with Schwab: both are real-time REST feeds, and
 *  `worstSource` breaks the tie towards `option_source`, the conservative
 *  side. An account that is not entitled to real-time data says so through
 *  `[tastytrade] delayed`, which puts a reason on the snapshot — there is no
 *  marker on the wire for the pill to read instead. */
const RANK: Record<QuoteSource, number> = {
  statement: 4,
  cache: 3,
  fixture: 2,
  yfinance: 1,
  tastytrade: 0,
  schwab: 0,
  thetadata: 0,
}

function worstSource(snapshot: MarketSnapshot): QuoteSource {
  return RANK[snapshot.option_source] >= RANK[snapshot.spot_source]
    ? snapshot.option_source
    : snapshot.spot_source
}

/** How long ago the snapshot was *taken*. This is a refresh time, not a data
 *  age: the fallback chain stamps `as_of = now` on every snapshot it emits,
 *  a wholly cache-sourced one included. */
export function snapshotAgeSeconds(
  snapshot: MarketSnapshot | undefined,
  now: Date = new Date(),
): number | null {
  if (!snapshot) return null
  const ms = now.getTime() - new Date(snapshot.as_of).getTime()
  return Number.isFinite(ms) ? Math.max(0, ms / 1000) : null
}

/** The oldest timestamp on the data behind the snapshot — what a STALE or
 *  OFFLINE pill must report, since `as_of` would say "cached 3s" for a
 *  three-day-old book. Falls back to the header for a snapshot that predates
 *  the field. */
function dataAsOf(snapshot: MarketSnapshot): string {
  return snapshot.data_as_of ?? snapshot.as_of
}

/** How old the data behind the snapshot is, as opposed to the refresh. */
export function dataAgeSeconds(
  snapshot: MarketSnapshot | undefined,
  now: Date = new Date(),
): number | null {
  if (!snapshot) return null
  const ms = now.getTime() - new Date(dataAsOf(snapshot)).getTime()
  return Number.isFinite(ms) ? Math.max(0, ms / 1000) : null
}

export function providerPill(
  snapshot: MarketSnapshot | undefined,
  now: Date = new Date(),
  /** The app is looking at a past instant even if the snapshot has not said
   *  so yet (the `time_travel` answer lands first). */
  travelling = false,
): ProviderPill {
  if (!snapshot) {
    return {
      state: 'UNKNOWN',
      source: 'unknown',
      label: 'CONNECTING…',
      detail: null,
      reasons: [],
      tone: 'muted',
    }
  }
  const reasons = snapshot.degraded ?? []
  const detail = reasons[0] ?? null
  const worst = worstSource(snapshot)
  const source = sourceLabel(worst)
  const age = dataAgeSeconds(snapshot, now)

  // Time travel: the data is the provider's history at the chosen instant,
  // so its age against the wall clock means nothing — never STALE, DELAYED
  // or OFFLINE on that account. The reasons (missing quotes…) still show.
  if (travelling || snapshot.historical === true) {
    return { state: 'HISTORY', source, label: `HISTORY · ${source}`, detail, reasons, tone: 'info' }
  }

  switch (worst) {
    case 'statement':
      return {
        state: 'OFFLINE',
        source,
        label: `OFFLINE · statement marks ${dataAsOf(snapshot).slice(0, 10)}`,
        detail,
        reasons,
        tone: 'neg',
      }
    case 'cache':
      return {
        state: 'STALE',
        source,
        label: `STALE · cached ${fmtAge(age)}`,
        detail,
        reasons,
        tone: 'warn',
      }
    case 'fixture':
      return { state: 'DEMO', source, label: 'DEMO · fixture', detail, reasons, tone: 'info' }
    case 'yfinance':
      return {
        state: 'DELAYED',
        source,
        label: 'DELAYED · yfinance',
        detail,
        reasons,
        tone: 'warn',
      }
    // The live REST feeds. `default` catches them rather than each case
    // returning its own copy — but the label is built from `source`, never
    // from a hardcoded name, so the next provider added to `SPOT_SOURCES`
    // cannot silently render as somebody else's. (`sourceLabel('schwab')` is
    // `'Schwab'`, so every existing pill is byte-identical.)
    case 'thetadata':
    case 'tastytrade':
    case 'schwab':
    default: {
      const live = reasons.length === 0
      return {
        state: live ? 'LIVE' : 'DELAYED',
        source,
        label: `${live ? 'LIVE' : 'DELAYED'} · ${source}`,
        detail,
        reasons,
        tone: live ? 'pos' : 'warn',
      }
    }
  }
}

export const TONE_CLASS: Record<ProviderTone, string> = {
  pos: 'text-pos border-pos/50 bg-pos/10',
  info: 'text-info border-info/50 bg-info/10',
  warn: 'text-warn border-warn/50 bg-warn/10',
  neg: 'text-neg border-neg/50 bg-neg/10',
  muted: 'text-muted border-line bg-surface-2',
}
