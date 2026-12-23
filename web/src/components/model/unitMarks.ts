/** Each modeled share / unit's price now, by product — `unitLevel`, the same
 *  function the underlying row's Last uses, so the ticket, the row and the
 *  Commit dialog cannot disagree. */

import type { MarketSnapshot, ModelUnit } from '../../api/types'
import { unitLevel } from '../../lib/model'

export function unitMarksOf(
  snapshot: MarketSnapshot | null | undefined,
  units: readonly ModelUnit[],
): Map<string, number | null> {
  return new Map(units.map((unit) => [unit.underlying, unitLevel(snapshot, unit.underlying)]))
}
