/**
 * Symbols and underlying groups: the SPA's twin of `wingspan-core`'s symbol
 * rules (`normalize_symbol`, `group_of`, `products_of`, `underlying_of_root`).
 *
 * A *group* is a base underlying plus the products quoted as a fraction of
 * it: `SPX` = {SPX, XSP}; `ACME` = {ACME}. One group is active at a time.
 */

export const DEFAULT_GROUP = 'SPX'

const PRODUCT_GROUPS: Readonly<Record<string, string>> = { XSP: 'SPX' }
const ROOT_UNDERLYINGS: Readonly<Record<string, string>> = { SPXW: 'SPX', NDXP: 'NDX', RUTW: 'RUT' }
const INDEXES: ReadonlySet<string> = new Set(['SPX', 'XSP', 'NDX', 'RUT'])
const UNSUPPORTED: ReadonlySet<string> = new Set(
  'VIX VIXW OEX XEO DJX MRUT XND XSPW XSPA XSPAM SPXPM SPXQ NDXA RUTQ'.split(' '),
)
const FUTURES: ReadonlySet<string> = new Set(['MES', 'MNQ', 'MYM', 'M2K'])

/** The group an underlying belongs to: XSP → SPX, ACME → ACME. */
export function groupOf(underlying: string): string {
  return PRODUCT_GROUPS[underlying] ?? underlying
}

/** The products of a group, base first. */
export function productsOf(group: string): string[] {
  return group === 'SPX' ? ['SPX', 'XSP'] : [group]
}

/** How many of a product's units make one point of its group's axis: 10 for
 *  XSP (SPX ÷ 10), else 1. */
export function unitRatio(product: string): number {
  return product === 'XSP' ? 10 : 1
}

/** `share`/`shares` for a stock, `unit`/`units` for an index. */
export function unitNoun(underlying: string, qty: number): string {
  const noun = isIndexSymbol(underlying) ? 'unit' : 'share'
  return Math.abs(qty) === 1 ? noun : `${noun}s`
}

/** SPX, XSP, NDX and RUT are indexes (priced in points); the rest stocks. */
export function isIndexSymbol(underlying: string): boolean {
  return INDEXES.has(underlying)
}

/** The underlying an OPRA root is on: SPXW → SPX, else the root itself. */
export function underlyingOfRoot(root: string): string {
  return ROOT_UNDERLYINGS[root] ?? root
}

export type NormalizedSymbol = { ok: true; symbol: string; group: string } | { ok: false; error: string }

/** What the trader typed, as the underlying it names — or the server's own
 *  refusal sentence. */
export function normalizeSymbol(raw: string): NormalizedSymbol {
  const typed = raw.trim().toUpperCase()
  let text = typed.replace(/^[$^]/, '')
  const futures = (name: string): NormalizedSymbol => ({
    ok: false,
    error: `${name} is a futures symbol; Wingspan models stock and index options`,
  })
  if (text.startsWith('/')) return futures(text.slice(1))
  text = text.replace(/[./-](?=[A-Z]$)/, '')
  if (FUTURES.has(text)) return futures(text)
  if (UNSUPPORTED.has(text)) {
    return {
      ok: false,
      error: `${text} options are not supported: their settlement rules differ from what Wingspan models`,
    }
  }
  if (!/^[A-Z]{1,6}$/.test(text)) {
    return { ok: false, error: `"${typed}" is not a symbol: use 1 to 6 letters, like AAPL` }
  }
  const symbol = underlyingOfRoot(text)
  return { ok: true, symbol, group: groupOf(symbol) }
}
