/** The units the server publishes for every number the table shows.
 *  Surfaced as column tooltips so a greek is never ambiguous. */

import type { ChainUnderlying } from '../api/types'
import { isIndexSymbol } from '../lib/symbols'

/** What one step of the underlying is called: an index moves in points, a
 *  stock in dollars. */
function moveOf(symbol: string): { one: string; in: string } {
  return isIndexSymbol(symbol)
    ? { one: '1-point', in: `1-point move in ${symbol}` }
    : { one: '$1', in: `$1 move in ${symbol}` }
}

/** The position (dollar) greek texts for the group `symbol`. */
export function greekUnits(symbol: string) {
  const index = isIndexSymbol(symbol)
  return {
    delta: `Delta — position P&L change in dollars per ${index ? '1 index point' : '$1'} move in ${symbol}. Σ qty × 100 × leg delta.`,
    gamma: `Gamma — change in position delta per ${index ? '1 index point move' : `$1 move in ${symbol}`}.`,
    theta:
      'Theta — ONE-style: the position repriced one calendar day forward, in dollars. Negative means time costs you.',
    vega: 'Vega — position P&L change in dollars per 1.00 vol point (0.01 of decimal vol).',
    weightedVega:
      'Weighted vega — Σ leg vega × (REF_DTE / DTE_leg)^0.5, so near-dated vega counts for more than far-dated vega. REF_DTE is 30 days by default (configurable: another number of days, or the front expiry of the set).',
  }
}

export const GREEK_UNITS = greekUnits('SPX')

export const COLUMN_UNITS = {
  dit: 'Days in trade — calendar days from the trade file name date (your designation of the open date) to today, or to the close date.',
  dte: 'Days to expiry — calendar days to the front expiry among open legs.',
  cost: 'Cost basis — |net premium|. A debit shows as a positive cost; a credit trade shows the credit received.',
  value: 'Value — Σ mark × qty × multiplier over open legs.',
  pnlOpen: 'Open P&L — Σ (mark − average cost) × qty × multiplier. Excludes realised P&L and fees.',
  pnlTotal: 'Total P&L — open P&L plus realised P&L minus fees. This is what the T+0 curve equals at spot.',
  pnlPct: '% of cost basis. "—" when the basis is zero.',
  structure:
    'Netted structure across every matched order in the trade file. Quarantined orders are excluded.',
  staleness: 'Age of the oldest quote behind this row. Green < 1 min, amber < 15 min, red < 2 h.',
  iv: 'Implied volatility solved by Wingspan from the mark — never the provider hint — so the table and the graph always agree.',
} as const

/**
 * One contract's greeks, per share — the leg rows and the chain. Not the
 * position texts above with "per contract" stuck on: those are dollars
 * summed over qty × 100, these are one option's own sensitivities in option
 * points (a position counts qty × 100 of each). `option points` for an index,
 * dollars for a stock.
 */
function chainGreekUnits(symbol: string) {
  const move = moveOf(symbol)
  const unit = isIndexSymbol(symbol) ? 'option points' : 'dollars'
  return {
    delta: `Per contract, per share: the option’s price change, in ${unit}, per ${move.in}.`,
    gamma: `Per contract, per share: the change in the option’s delta per ${move.in}.`,
    theta: `Per contract, per share: the option repriced one calendar day forward, in ${unit}. Negative means time costs you.`,
    vega: `Per contract, per share: the option’s price change, in ${unit}, per 1.00 vol point (0.01 of decimal vol).`,
  }
}

/** The leg rows' greek texts for the group `symbol`. */
export function legGreekUnits(symbol: string) {
  const greeks = chainGreekUnits(symbol)
  const xsp = symbol === 'SPX' ? ' An XSP leg is in SPX points: 0.1 of an SPX contract, per 1-point move in SPX.' : ''
  const scope = ` One contract’s own sensitivity, not the position’s: the trade row above counts qty × 100 of it, in dollars.${xsp}`
  return {
    delta: `${greeks.delta}${scope}`,
    gamma: `${greeks.gamma}${scope}`,
    theta: `${greeks.theta}${scope}`,
    vega: `${greeks.vega}${scope}`,
  }
}

export const LEG_GREEK_UNITS = legGreekUnits('SPX')

/** The option chain's columns (Model tab) on `symbol` (not XSP — see
 *  `chainUnits`). Greeks are per contract, per share, in the same units as
 *  the positions table's leg rows. */
function baseChainUnits(symbol: string) {
  const unit = isIndexSymbol(symbol) ? 'option points' : 'dollars'
  return {
    ...chainGreekUnits(symbol),
    iv: COLUMN_UNITS.iv as string,
    bid: `Bid — the provider’s quote, in ${unit}. Click it to sell one: −1 to the Model quantity.`,
    ask: `Ask — the provider’s quote, in ${unit}. Click it to buy one: +1 to the Model quantity.`,
    mark: `Mark — the price Wingspan values this contract at, in ${unit}. A modeled leg is entered at this mark, so it adds nothing to T+0 at spot.`,
    model:
      'Model — a quantity to add to the risk graph: +1 buys one, −1 sells one. Enter commits and moves down the column; Esc reverts; ↑/↓ step by one. Clicking the Ask buys one, the Bid sells one.',
    pos: 'Position — the quantity held across the trades the risk graph draws (the selection, or every open trade when nothing is selected). Read-only.',
    strike: 'Strike. The forward below it is the one this expiration’s IVs were solved against.',
  }
}

export const CHAIN_UNITS = baseChainUnits('SPX')

/** What an XSP leg's numbers mean on the Positions leg rows and the ticket,
 *  for a leg priced from the proxy (`priced_from`): SPX-point exposure is
 *  0.1 × the SPXW proxy's greeks, which against the XSP option's own (chain)
 *  greeks is Δ × 0.1, Γ × 0.01, Θ and V unchanged. */
export const XSP_EXPOSURE_NOTE =
  'SPX-point exposure, as every position greek: 0.1 × the greeks of the SPXW proxy (the SPX option at 10× the strike). Against the XSP option’s own chain greeks that is Δ × 0.1 (× 10 for XSP points), Γ × 0.01 (× 100 for XSP points), Θ and V unchanged.'

/** The same for a leg priced from its own XSP quote. */
export const XSP_OWN_EXPOSURE_NOTE =
  'SPX-point exposure, as every position greek, from XSP’s own quote. Against the XSP option’s own chain greeks that is Δ × 0.1 (× 10 for XSP points), Γ × 0.01 (× 100 for XSP points), Θ and V unchanged.'

export function xspExposureNote(pricedFrom?: string | null): string {
  return pricedFrom ? XSP_EXPOSURE_NOTE : XSP_OWN_EXPOSURE_NOTE
}

/** The unit every price on the group's risk graph is in — its x-axis:
 *  `SPX pts` for an index, `$` for a stock. */
export function priceUnit(symbol: string): string {
  return isIndexSymbol(symbol) ? `${symbol} pts` : '$'
}

export const SPX_POINTS = priceUnit('SPX')

/** Shown with the graph's price controls when the drawn position holds XSP
 *  legs: the axis is SPX points by design, so an XSP strike typed into a
 *  price field would be read as an SPX price ten times too low. */
export const XSP_AXIS_NOTE =
  'XSP legs are drawn in SPX points: the price axis, range, spot override, what-if price and breakevens are all SPX prices — XSP 650 is SPX 6500.'

const XSP_GREEK_NOTE =
  'Per XSP contract, in XSP points, per share — against the SPXW contract at 10× the strike: the same Δ, Γ × 10, Θ and V ÷ 10. Positions and the ticket count an XSP leg in SPX points instead, as 0.1 × the SPXW proxy’s greeks.'

const XSP_OWN_GREEK_NOTE =
  'Per XSP contract, in XSP points, per share, from XSP’s own quote. Positions and the ticket count an XSP leg in SPX points instead: Δ × 0.1, Γ × 0.01, Θ and V unchanged.'

function xspChainGreeks(note: string) {
  return {
    delta: `${note} Delta — option price change per 1-point move in XSP.`,
    gamma: `${note} Gamma — change in delta per 1-point move in XSP.`,
    theta: `${note} Theta — the option repriced one calendar day forward, in XSP option points.`,
    vega: `${note} Vega — option price change per 1.00 vol point.`,
  }
}

/** The XSP chain's columns when it is built from the proxy (`priced_from`):
 *  prices the SPXW quote ÷ 10, greeks in the XSP option's own points. */
export const XSP_CHAIN_UNITS = {
  ...CHAIN_UNITS,
  ...xspChainGreeks(XSP_GREEK_NOTE),
  bid: 'Bid — the SPXW quote at 10× the strike, ÷ 10. No XSP quote was available.',
  ask: 'Ask — the SPXW quote at 10× the strike, ÷ 10. No XSP quote was available.',
  mark: 'Mark — the SPXW mark at 10× the strike, ÷ 10, in XSP option points. A modeled leg is entered at this mark, so it adds nothing to T+0 at spot.',
  strike:
    'Strike, in XSP points (the SPXW strike ÷ 10; whole dollars only, as XSP lists them). The forward below it is SPX’s ÷ 10.',
}

/** The XSP chain's columns on XSP's own quotes. */
export const XSP_OWN_CHAIN_UNITS = {
  ...CHAIN_UNITS,
  ...xspChainGreeks(XSP_OWN_GREEK_NOTE),
  bid: 'Bid — XSP’s own quote, in XSP option points. Click it to sell one: −1 to the Model quantity.',
  ask: 'Ask — XSP’s own quote, in XSP option points. Click it to buy one: +1 to the Model quantity.',
  mark: 'Mark — the price Wingspan values this contract at, from XSP’s own quote. A modeled leg is entered at this mark, so it adds nothing to T+0 at spot.',
  strike: 'Strike, in XSP points. The forward below it is the one this expiration’s IVs were solved against.',
}

/** The column tooltips for a chain on `underlying`; `pricedFrom` is the
 *  chain's `priced_from`. */
export function chainUnits(
  underlying: ChainUnderlying,
  pricedFrom?: string | null,
): Readonly<Record<keyof typeof CHAIN_UNITS, string>> {
  if (underlying === 'XSP') return pricedFrom ? XSP_CHAIN_UNITS : XSP_OWN_CHAIN_UNITS
  return underlying === 'SPX' ? CHAIN_UNITS : baseChainUnits(underlying)
}
