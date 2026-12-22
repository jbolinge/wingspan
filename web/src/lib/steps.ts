/**
 * What depends on the size of the underlying's price: the arrow-key steps of
 * the price fields and the decimals a price on the graph's axis is written
 * with. At SPX's size (1000 and up) everything is as it always was.
 */

export interface PriceSteps {
  /** The graph's min/max price fields. */
  range: number
  /** The spot override. */
  spot: number
  /** The what-if price. */
  whatIf: number
}

/** `price` is the group's spot; unknown reads as index-sized. */
export function priceSteps(price: number | null | undefined): PriceSteps {
  if (price === null || price === undefined || !(price > 0) || price >= 1000) {
    return { range: 25, spot: 5, whatIf: 1 }
  }
  if (price >= 100) return { range: 1, spot: 1, whatIf: 0.5 }
  return { range: 0.5, spot: 0.25, whatIf: 0.1 }
}

/** Decimals for a price near `price`: 0 from 1000 up, 1 from 100, 2 below. */
export function priceDp(price: number): number {
  if (!(price > 0) || price >= 1000) return 0
  return price >= 100 ? 1 : 2
}
