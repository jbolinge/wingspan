/** The three per-contract fee inputs, and the per-share one, shared by New
 *  account and Edit fees. */

import { parseFees, parseShareFee, type FeeDraft, type FeeParse } from '../lib/accountFees'

/** The fee inputs' text, per share included. */
export type AccountFeeDraft = FeeDraft & { share: string }

export function AccountFeeFields({
  draft,
  onChange,
  disabled = false,
  onEnter,
}: {
  draft: AccountFeeDraft
  onChange: (draft: AccountFeeDraft) => void
  disabled?: boolean
  onEnter?: () => void
}) {
  const parsed = parseFees(draft)
  const field = (
    label: string,
    hint: string,
    key: keyof AccountFeeDraft,
    result: FeeParse,
  ) => (
    <label className="flex flex-col gap-0.5">
      <span className="ws-label">{label}</span>
      <input
        aria-label={label}
        aria-invalid={!result.ok}
        inputMode="decimal"
        type="text"
        className="ws-input num w-28"
        disabled={disabled}
        value={draft[key]}
        onChange={(event) => onChange({ ...draft, [key]: event.target.value })}
        onKeyDown={(event) => {
          if (event.key === 'Enter' && onEnter) {
            event.preventDefault()
            onEnter()
          }
        }}
      />
      <span className={`text-[11px] ${result.ok ? 'text-muted' : 'text-neg'}`}>
        {result.ok ? hint : result.error}
      </span>
    </label>
  )
  return (
    <div className="flex flex-wrap gap-4">
      {field('Fee per contract', 'SPX / SPXW, per side', 'spx', parsed.spx)}
      {field('Fee per contract (XSP)', 'XSP, per side', 'xsp', parsed.xsp)}
      {field('Fee per contract (other)', 'Stocks, NDX, RUT', 'other', parsed.other)}
      {field('Fee per share', 'Stock shares, per side', 'share', parseShareFee(draft.share))}
    </div>
  )
}
