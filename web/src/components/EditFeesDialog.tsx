/**
 * Edit a model account's default option fees. The registry changes only: the
 * new fees apply to later commits, never to rows already written.
 */

import { useId, useState } from 'react'
import { errorDetail } from '../api/client'
import { useUpdateAccount } from '../api/queries'
import type { Account } from '../api/types'
import { BUILTIN_FEES, feeText, parseFees, parseShareFee, shareFeeText } from '../lib/accountFees'
import { AccountFeeFields, type AccountFeeDraft } from './AccountFeeFields'
import { Modal } from './ui'

export function EditFeesDialog({ account, onClose }: { account: Account; onClose: () => void }) {
  const update = useUpdateAccount()
  const [draft, setDraft] = useState<AccountFeeDraft>({
    spx: feeText(account.fees?.fee_per_contract ?? BUILTIN_FEES.fee_per_contract),
    xsp: feeText(account.fees?.fee_per_contract_xsp ?? BUILTIN_FEES.fee_per_contract_xsp),
    other: feeText(account.fees?.fee_per_contract_other ?? BUILTIN_FEES.fee_per_contract_other),
    share: shareFeeText(account.fees?.fee_per_share ?? BUILTIN_FEES.fee_per_share),
  })
  const titleId = useId()
  const fees = parseFees(draft)
  const share = parseShareFee(draft.share)
  const busy = update.isPending

  const submit = (): void => {
    if (busy || !fees.spx.ok || !fees.xsp.ok || !fees.other.ok || !share.ok) return
    update.mutate(
      {
        id: account.id,
        fee_per_contract: fees.spx.value,
        fee_per_contract_xsp: fees.xsp.value,
        fee_per_contract_other: fees.other.value,
        fee_per_share: share.value,
      },
      { onSuccess: onClose },
    )
  }

  return (
    <Modal labelledBy={titleId} onClose={onClose} className="max-w-[28rem]">
      <div className="px-3 py-2.5">
        <h2 id={titleId} className="m-0 text-[13px] font-semibold text-fg-strong">
          Edit fees — {account.name}
        </h2>
        <p className="m-0 mt-1 text-[11px] text-muted">
          Applies to later commits; rows already in the account keep the fees they were written with.
        </p>
        <div className="mt-2">
          <AccountFeeFields draft={draft} onChange={setDraft} disabled={busy} onEnter={submit} />
        </div>
        {update.error !== null ? (
          <p role="alert" className="m-0 mt-1.5 text-[12px] text-neg">
            Could not save the fees: {errorDetail(update.error)}
          </p>
        ) : null}
        <div className="mt-2.5 flex justify-end gap-2">
          <button type="button" className="ws-btn" onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button
            type="button"
            className="ws-btn"
            data-autofocus
            disabled={busy || !fees.spx.ok || !fees.xsp.ok || !fees.other.ok || !share.ok}
            onClick={submit}
          >
            {busy ? 'Saving…' : 'Save'}
          </button>
        </div>
      </div>
    </Modal>
  )
}
