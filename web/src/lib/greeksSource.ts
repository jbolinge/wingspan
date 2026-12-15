/** Words for the greeks-source indicator.
 *
 *  The wire says, per displayed number, which of delta/gamma/theta/vega are
 *  Theta Data's and which Wingspan computed (`greeks_source`, additive since
 *  0.8.0). The chip is driven by that field, never by the setting alone: with
 *  `[thetadata] greeks = "thetadata"` a book quoted by a fallback rung is still
 *  all computed, and saying otherwise would over-promise. */

import type { GreekOrigin, GreeksMode, GreeksSource } from '../api/types'

export const ALL_COMPUTED: GreeksSource = {
  delta: 'computed',
  gamma: 'computed',
  theta: 'computed',
  vega: 'computed',
}

export interface GreeksSourceNote {
  label: string
  title: string
  tone: 'info' | 'muted'
}

const GRAPH_NOTE = 'The risk graph, T+n lines and what-ifs are always computed by Wingspan.'

function originWords(origin: GreekOrigin): string {
  switch (origin) {
    case 'thetadata':
      return 'Theta Data'
    case 'mixed':
      return 'some legs Theta Data'
    case 'computed':
      return 'computed by Wingspan'
    default:
      return String(origin)
  }
}

const isProvider = (origin: GreekOrigin) => origin === 'thetadata'

/** `null` when there is nothing to say (everything computed, setting off). */
export function describeGreeksSource(
  source: GreeksSource | null | undefined,
  mode: GreeksMode | undefined,
): GreeksSourceNote | null {
  const s = source ?? ALL_COMPUTED
  const origins = [s.delta, s.gamma, s.theta, s.vega]
  if (origins.every((o) => o === 'computed')) {
    if (mode !== 'thetadata') return null
    return {
      label: 'Greeks: computed',
      tone: 'muted',
      title:
        'Theta Data greeks are selected, but none of these came from Theta Data (its quotes were not used, or carried no greeks). Every greek here is computed by Wingspan.',
    }
  }
  const title = `Δ ${originWords(s.delta)} · Γ ${originWords(s.gamma)} · Θ ${originWords(s.theta)} · V ${originWords(s.vega)}. ${GRAPH_NOTE}`
  let label: string
  if (origins.every(isProvider)) label = 'Greeks: Theta Data'
  else if (
    isProvider(s.delta) &&
    isProvider(s.theta) &&
    isProvider(s.vega) &&
    s.gamma === 'computed'
  ) {
    label = 'Greeks: Theta Data (gamma computed)'
  } else label = 'Greeks: partly Theta Data'
  return { label, tone: 'info', title }
}

/** True when any displayed greek is not computed (drives the "marked" copy). */
export function hasProviderGreeks(source: GreeksSource | null | undefined): boolean {
  if (!source) return false
  return [source.delta, source.gamma, source.theta, source.vega].some((o) => o !== 'computed')
}

/** A short per-column origin sentence for table headers, or `undefined`. */
export function greekOriginTitle(
  source: GreeksSource | null | undefined,
  greek: keyof GreeksSource,
): string | undefined {
  if (!source || source[greek] === 'computed') return undefined
  return `${originWords(source[greek])}`.replace(/^./, (c) => c.toUpperCase())
}

/** Folds several sources into one: a greek that differs between them is `mixed`. */
export function mergeGreeksSources(
  sources: readonly (GreeksSource | null | undefined)[],
): GreeksSource {
  const out: GreeksSource = { ...ALL_COMPUTED }
  const present = sources.map((s) => s ?? ALL_COMPUTED)
  if (present.length === 0) return out
  for (const greek of ['delta', 'gamma', 'theta', 'vega'] as const) {
    const first = present[0][greek]
    out[greek] = present.every((s) => s[greek] === first) ? first : 'mixed'
  }
  return out
}
