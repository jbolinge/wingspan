/**
 * Delete a model account, behind a confirmation. Only a model account is ever
 * offered (the menu puts no Delete on a live sheet or an imported CSV — and
 * the server refuses those ids anyway): its CSV under the accounts folder,
 * the `.bak` beside it and its registry entry go, for good. Deleting the
 * active account leaves the app as Clear would — never on another account.
 *
 * Cancel holds the focus, so Enter on a dialog opened by accident deletes
 * nothing; while the delete is in flight the dialog cannot be dismissed, so
 * its outcome is always said.
 */

import { useId } from 'react'
import { errorDetail } from '../api/client'
import { useDeleteAccount, useTradeSource } from '../api/queries'
import type { Account } from '../api/types'
import { Modal } from './ui'

function plural(n: number, word: string): string {
  return `${n} ${word}${n === 1 ? '' : 's'}`
}

export function DeleteAccountDialog({ account, onClose }: { account: Account; onClose: () => void }) {
  const remove = useDeleteAccount()
  const source = useTradeSource()
  const titleId = useId()
  const descId = useId()
  const busy = remove.isPending

  // The counts are known only for the account the book is loaded from.
  const loaded = source.data?.account?.id === account.id ? source.data : null

  const confirm = (): void => {
    if (busy) return
    remove.mutate(account.id, { onSuccess: onClose })
  }

  return (
    <Modal
      labelledBy={titleId}
      describedBy={descId}
      onClose={onClose}
      dismissable={!busy}
      className="max-w-[28rem]"
    >
      <div className="px-3 py-2.5">
        <h2 id={titleId} className="m-0 text-[13px] font-semibold text-fg-strong">
          Delete account — {account.name}
        </h2>
        <p id={descId} className="m-0 mt-1 text-[12px] text-fg">
          Delete the model account <span className="font-semibold">{account.name}</span>? Its trades are
          deleted permanently, and this cannot be undone.
        </p>
        <p className="m-0 mt-1 text-[11px] text-muted">
          {loaded !== null
            ? `It holds ${plural(loaded.open_trades, 'open trade')} and ${plural(loaded.closed_trades, 'closed trade')}. `
            : ''}
          The file <span className="num">{account.label}</span> and its backup are removed.
          {account.active ? ' Wingspan then shows what Clear would: no account is switched to.' : ''}
        </p>
        {remove.error !== null ? (
          <p role="alert" className="m-0 mt-1.5 text-[12px] text-neg">
            Could not delete the account: {errorDetail(remove.error)}
          </p>
        ) : null}
        <div className="mt-2.5 flex justify-end gap-2">
          <button type="button" className="ws-btn" data-autofocus onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button
            type="button"
            className="ws-btn border-neg/60 text-neg hover:border-neg"
            disabled={busy}
            onClick={confirm}
          >
            {busy ? 'Deleting…' : 'Delete account'}
          </button>
        </div>
      </div>
    </Modal>
  )
}
