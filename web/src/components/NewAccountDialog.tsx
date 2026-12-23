/**
 * "New account…": names a model account and sets its per-contract fees. The
 * name is all Rust needs to derive the file — no path is ever typed or sent.
 * The new account is selected at once (the server's default), which is what
 * the user asked for: a fresh, empty book to model into.
 */

import { useId, useState } from 'react'
import { errorDetail } from '../api/client'
import { useAccounts, useCreateAccount } from '../api/queries'
import { BUILTIN_FEES, feeText, parseFees, parseShareFee, shareFeeText } from '../lib/accountFees'
import { AccountFeeFields, type AccountFeeDraft } from './AccountFeeFields'
import { Modal } from './ui'

export function NewAccountDialog({ onClose }: { onClose: () => void }) {
  const accounts = useAccounts()
  const create = useCreateAccount()
  const defaults = accounts.data?.default_fees ?? BUILTIN_FEES
  const [name, setName] = useState('')
  // `null` until edited: the fields then follow the defaults as they load.
  const [edited, setEdited] = useState<AccountFeeDraft | null>(null)
  const draft: AccountFeeDraft = edited ?? {
    spx: feeText(defaults.fee_per_contract),
    xsp: feeText(defaults.fee_per_contract_xsp),
    other: feeText(defaults.fee_per_contract_other ?? BUILTIN_FEES.fee_per_contract_other),
    share: shareFeeText(defaults.fee_per_share ?? BUILTIN_FEES.fee_per_share),
  }
  const titleId = useId()
  const descId = useId()

  const fees = parseFees(draft)
  const share = parseShareFee(draft.share)
  const trimmed = name.trim()
  const valid = trimmed.length > 0 && trimmed.length <= 64 && fees.spx.ok && fees.xsp.ok && fees.other.ok && share.ok
  const busy = create.isPending

  const submit = (): void => {
    if (!valid || busy || !fees.spx.ok || !fees.xsp.ok || !fees.other.ok || !share.ok) return
    create.mutate(
      {
        name: trimmed,
        fee_per_contract: fees.spx.value,
        fee_per_contract_xsp: fees.xsp.value,
        fee_per_contract_other: fees.other.value,
        fee_per_share: share.value,
        select: true,
      },
      { onSuccess: onClose },
    )
  }

  return (
    <Modal labelledBy={titleId} describedBy={descId} onClose={onClose} className="max-w-[30rem]">
      <div className="px-3 py-2.5">
        <h2 id={titleId} className="m-0 text-[13px] font-semibold text-fg-strong">
          New account
        </h2>
        <p id={descId} className="m-0 mt-1 text-[11px] text-muted">
          A model account is a CSV Wingspan creates and keeps for you, to model trades and track them
          over time without touching the live brokerage account. Fees apply to each contract, each
          side, when you commit.
        </p>
        <label className="mt-2 flex flex-col gap-0.5">
          <span className="ws-label">Account name</span>
          <input
            aria-label="Account name"
            type="text"
            data-autofocus
            className="ws-input"
            maxLength={64}
            placeholder="e.g. Iron fly lab"
            disabled={busy}
            value={name}
            onChange={(event) => setName(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Enter') {
                event.preventDefault()
                submit()
              }
            }}
          />
        </label>
        <div className="mt-2">
          <AccountFeeFields draft={draft} onChange={setEdited} disabled={busy} onEnter={submit} />
        </div>
        {create.error !== null ? (
          <p role="alert" className="m-0 mt-1.5 text-[12px] text-neg">
            Could not create the account: {errorDetail(create.error)}
          </p>
        ) : null}
        <div className="mt-2.5 flex justify-end gap-2">
          <button type="button" className="ws-btn" onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button type="button" className="ws-btn" disabled={!valid || busy} onClick={submit}>
            {busy ? 'Creating…' : 'Create'}
          </button>
        </div>
      </div>
    </Modal>
  )
}
