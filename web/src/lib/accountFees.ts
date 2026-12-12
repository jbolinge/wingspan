/**
 * Fee entry for model accounts: dollars per contract per side, 0–100 with at
 * most two decimals (the server's rule, `docs/IPC.md` §create_account — it
 * re-checks, this only spares a round trip for an obvious typo).
 */

export type FeeParse = { ok: true; value: number } | { ok: false; error: string }

export function parseFee(text: string): FeeParse {
  const trimmed = text.trim()
  if (!/^\d+(\.\d{1,2})?$/.test(trimmed)) {
    return { ok: false, error: 'Enter dollars with at most 2 decimals, e.g. 1.26' }
  }
  const value = Number(trimmed)
  if (value > 100) return { ok: false, error: 'A fee is at most 100 dollars' }
  return { ok: true, value }
}

/** A fee as the field shows it: always two decimals. */
export function feeText(value: number): string {
  return value.toFixed(2)
}

/** The two fee inputs' text, as typed. */
export interface FeeDraft {
  spx: string
  xsp: string
}

export function parseFees(draft: FeeDraft): { spx: FeeParse; xsp: FeeParse } {
  return { spx: parseFee(draft.spx), xsp: parseFee(draft.xsp) }
}
