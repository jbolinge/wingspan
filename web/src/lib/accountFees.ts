/**
 * Fee entry for model accounts: dollars per contract per side, 0–100 with at
 * most two decimals (the server's rule, `docs/IPC.md` §create_account — it
 * re-checks, this only spares a round trip for an obvious typo).
 */

import type { AccountFees } from '../api/types'

/**
 * The built-in fees, what a fresh `accounts` answers as `default_fees`: the
 * dialogs' fallback while that list loads (or fails), and the mock's
 * default. XSP has defaulted to the SPX fee since 0.6.1 (it was 0.70); an
 * account keeps whatever fees it was created or edited with.
 */
export const BUILTIN_FEES: Readonly<Required<AccountFees>> = {
  fee_per_contract: 1.26,
  fee_per_contract_xsp: 1.26,
  fee_per_contract_other: 0.65,
}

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

/** The three fee inputs' text, as typed. */
export interface FeeDraft {
  spx: string
  xsp: string
  /** Stocks, NDX and RUT. */
  other: string
}

export function parseFees(draft: FeeDraft): { spx: FeeParse; xsp: FeeParse; other: FeeParse } {
  return { spx: parseFee(draft.spx), xsp: parseFee(draft.xsp), other: parseFee(draft.other) }
}
