/**
 * Status-bar control naming the account being analysed, and the doorway to
 * switching it.
 *
 * An account is where the book comes from: the live Google Sheet (the real
 * brokerage account, tagged "live trades"), a model account (a CSV Wingspan
 * created and owns, for modeling and tracking trades), or an imported CSV
 * (read in place, never written). Clicking the button opens a menu of the
 * accounts with the active one checked — a model account's row carries
 * "Edit fees" and "Delete" (behind a confirmation) — and below the list sit
 * "New account…" and "Import sheet or CSV…" (`TradeSourceDialog`). The sheet is
 * fetched over HTTPS by Rust — the webview never talks to Google, and a share
 * link never reaches JS: switching back to it is `select_account` by id.
 *
 * The button shows the account's name; the full detail — the source, the
 * counts, whether it is stale — lives in the tooltip, mirrored into `title`
 * so it survives touch and screen readers.
 */

import { useEffect, useId, useRef, useState } from 'react'
import { ApiError, errorDetail } from '../api/client'
import { useAccounts, useSelectAccount, useTradeSource } from '../api/queries'
import type { Account, AccountKind, TradeSourceKind } from '../api/types'
import { claimFirstRunPrompt } from '../lib/firstRun'
import { fmtAge } from '../lib/format'
import { usePickedFile } from '../lib/pickedFile'
import { useUiSignals } from '../lib/uiSignals'
import { DeleteAccountDialog } from './DeleteAccountDialog'
import { EditFeesDialog } from './EditFeesDialog'
import { NewAccountDialog } from './NewAccountDialog'
import { TradeSourceDialog } from './TradeSourceDialog'

const SOURCE_LABEL: Record<TradeSourceKind, string> = {
  sheet: 'Google Sheet',
  csv: 'CSV file on this computer',
  config: 'set in the config file',
  demo: 'demo book',
  empty: 'nothing imported',
  manual: 'manual entry',
}

/**
 * Sheet or file is decided by `path`, never by `kind`: a deployer's `[trades]
 * sheet_url` and a deployer's `[trades] csv_path` are *both* `kind: 'config'`
 * (`docs/IPC.md`), and only `path` tells them apart — it is non-null exactly
 * when the book came off a file. Reading `kind === 'sheet'` here is what used
 * to chop a masked sheet label (`docs.google.com/…/1AbCdE…abcd · Legs`) at its
 * last slash for a configured sheet.
 */
function isFile(data: { path: string | null }): boolean {
  return data.path !== null && data.path !== ''
}

/** What `kind` means in a sentence, with `config` resolved to what it is. */
function kindLabel(data: { kind: TradeSourceKind; path: string | null }): string {
  if (data.kind !== 'config') return SOURCE_LABEL[data.kind]
  return isFile(data) ? 'CSV file set in the config file' : 'Google Sheet set in the config file'
}

/**
 * Splits on either `/` or `\`. Only `/` is a real separator on Linux — a
 * backslash is a legal character in a directory name there — but treating
 * both this way is the safe default: a path that arrived with backslashes as
 * its only separators (pasted from elsewhere) would otherwise never match
 * `/`, and the *entire* string would become `label`, which the button's
 * `truncate` class then chops visually instead of showing a clean basename.
 */
function basename(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, '')
  const cut = trimmed.search(/[\\/][^\\/]*$/)
  return cut < 0 ? trimmed : (trimmed.slice(cut + 1) || '/')
}

/** The small tag beside an account's name. */
const ACCOUNT_TAG: Record<AccountKind, string> = {
  live: 'live trades',
  model: 'model',
  import: 'csv',
}

const TAG_TONE: Record<AccountKind, string> = {
  live: 'border-pos/50 text-pos',
  model: 'border-info/50 text-info',
  import: 'border-line text-muted',
}

function Tag({ kind }: { kind: AccountKind }) {
  return (
    <span
      className={`rounded border px-1 text-[10px] leading-4 font-normal whitespace-nowrap ${TAG_TONE[kind]}`}
    >
      {ACCOUNT_TAG[kind]}
    </span>
  )
}

/**
 * The account menu: one row per account (a radio group), the active one
 * checked, then the two doors to something new. Arrow keys move between
 * items, Escape and an outside click close it.
 */
function AccountMenu({
  trigger,
  onClose,
  onNew,
  onImport,
  onEditFees,
  onDelete,
}: {
  /** The button that opens the menu: its own click toggles it, so an
   *  outside mousedown on it must not close it first (the click would then
   *  reopen it). */
  trigger: React.RefObject<HTMLButtonElement | null>
  onClose: () => void
  onNew: () => void
  onImport: () => void
  onEditFees: (account: Account) => void
  /** Model rows only: a live sheet or an imported CSV is never Wingspan's
   *  to delete. */
  onDelete: (account: Account) => void
}) {
  const accounts = useAccounts()
  const select = useSelectAccount()
  const ref = useRef<HTMLDivElement>(null)
  const [pendingId, setPendingId] = useState<string | null>(null)

  const items = (): HTMLElement[] =>
    Array.from(ref.current?.querySelectorAll<HTMLElement>('[role^="menuitem"]') ?? [])

  // Focus the checked row (or the first item) once there is something to focus.
  const loaded = accounts.isSuccess
  useEffect(() => {
    const all = items()
    const checked = all.find((el) => el.getAttribute('aria-checked') === 'true')
    ;(checked ?? all[0])?.focus()
  }, [loaded])

  useEffect(() => {
    const onMouseDown = (event: MouseEvent): void => {
      const target = event.target as Node
      if (trigger.current?.contains(target)) return
      if (ref.current && !ref.current.contains(target)) onClose()
    }
    document.addEventListener('mousedown', onMouseDown)
    return () => document.removeEventListener('mousedown', onMouseDown)
  }, [onClose, trigger])

  const onKeyDown = (event: React.KeyboardEvent): void => {
    if (event.key === 'Escape') {
      event.preventDefault()
      event.stopPropagation()
      onClose()
      return
    }
    const all = items()
    const at = all.indexOf(document.activeElement as HTMLElement)
    let next: number | null = null
    if (event.key === 'ArrowDown') next = at < 0 ? 0 : (at + 1) % all.length
    else if (event.key === 'ArrowUp') next = at <= 0 ? all.length - 1 : at - 1
    else if (event.key === 'Home') next = 0
    else if (event.key === 'End') next = all.length - 1
    if (next !== null) {
      event.preventDefault()
      all[next]?.focus()
    }
  }

  const choose = (account: Account): void => {
    if (select.isPending) return
    if (account.active) {
      onClose()
      return
    }
    setPendingId(account.id)
    select.mutate(account.id, { onSuccess: onClose, onSettled: () => setPendingId(null) })
  }

  return (
    <div
      ref={ref}
      role="menu"
      aria-label="Accounts"
      onKeyDown={onKeyDown}
      className="absolute top-full left-0 z-50 mt-1 w-max min-w-[18rem] max-w-[28rem] rounded border border-line bg-surface-3 py-1 text-[12px] font-normal text-fg shadow-lg"
      style={{ boxShadow: 'var(--ws-shadow)' }}
    >
      {accounts.isPending ? (
        <div className="px-3 py-1.5 text-muted">Loading accounts…</div>
      ) : accounts.isError ? (
        <div role="alert" className="px-3 py-1.5 text-neg">
          Could not list the accounts: {errorDetail(accounts.error)}
        </div>
      ) : accounts.data.accounts.length === 0 ? (
        <div className="px-3 py-1.5 text-muted">No accounts yet — create one or import a sheet.</div>
      ) : (
        accounts.data.accounts.map((account) => (
          <div key={account.id} className="flex items-center gap-1 px-1">
            <button
              type="button"
              role="menuitemradio"
              aria-checked={account.active}
              disabled={select.isPending}
              title={account.label}
              onClick={() => choose(account)}
              className="flex min-w-0 flex-1 items-center gap-2 rounded px-2 py-1 text-left hover:bg-surface-2 focus:bg-surface-2 focus:outline-none disabled:opacity-60"
            >
              <span aria-hidden className="w-3 shrink-0 text-pos">
                {account.active ? '✓' : ''}
              </span>
              <span className="num min-w-0 flex-1 truncate text-fg-strong">{account.name}</span>
              <Tag kind={account.kind} />
              {pendingId === account.id ? <span className="text-muted">switching…</span> : null}
            </button>
            {account.kind === 'model' ? (
              <button
                type="button"
                role="menuitem"
                aria-label={`Edit fees for ${account.name}`}
                title="Edit this account's default option fees"
                className="rounded px-1.5 py-1 text-[11px] text-muted hover:bg-surface-2 hover:text-fg focus:bg-surface-2 focus:outline-none"
                onClick={() => onEditFees(account)}
              >
                Edit fees
              </button>
            ) : null}
            {account.kind === 'model' ? (
              <button
                type="button"
                role="menuitem"
                aria-label={`Delete ${account.name}`}
                title="Delete this model account and its trades — asks first"
                disabled={select.isPending}
                className="rounded px-1.5 py-1 text-[11px] text-muted hover:bg-surface-2 hover:text-neg focus:bg-surface-2 focus:text-neg focus:outline-none disabled:opacity-60"
                onClick={() => onDelete(account)}
              >
                Delete
              </button>
            ) : null}
          </div>
        ))
      )}
      {select.error !== null ? (
        <div role="alert" className="px-3 py-1 text-neg">
          Could not switch: {errorDetail(select.error)}
        </div>
      ) : null}
      <div role="separator" className="my-1 border-t border-line" />
      <button
        type="button"
        role="menuitem"
        className="block w-full px-3 py-1 text-left hover:bg-surface-2 focus:bg-surface-2 focus:outline-none"
        onClick={onNew}
      >
        New account…
      </button>
      <button
        type="button"
        role="menuitem"
        className="block w-full px-3 py-1 text-left hover:bg-surface-2 focus:bg-surface-2 focus:outline-none"
        onClick={onImport}
      >
        Import sheet or CSV…
      </button>
    </div>
  )
}

export function AccountControl() {
  const source = useTradeSource()
  const [open, setOpen] = useState(false)
  const [menu, setMenu] = useState(false)
  const [newAccount, setNewAccount] = useState(false)
  const [editing, setEditing] = useState<Account | null>(null)
  const [deleting, setDeleting] = useState<Account | null>(null)
  const [tip, setTip] = useState(false)
  const buttonRef = useRef<HTMLButtonElement>(null)
  const tipId = useId()

  const data = source.data

  // First run only: a brand-new install with nothing imported and nothing
  // configured is shown the import dialog itself, once per process.
  // `claimFirstRunPrompt` is what stops a later refetch — a Clear that empties
  // the book — reopening it behind the user's back.
  useEffect(() => {
    if (!source.isSuccess || !claimFirstRunPrompt()) return
    if (source.data.kind === 'empty') setOpen(true)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [source.isSuccess])

  // The native menu's "Import trades…" and Settings' "Import trades…" have no
  // component of their own to open this dialog on, so they emit a signal
  // instead of a prop.
  useEffect(() => useUiSignals.subscribe((state) => {
    if (state.last?.signal === 'open-source-dialog') {
      setMenu(false)
      setOpen(true)
    }
  }), [])

  // A CSV file picked in the OS chooser is acted on even if the dialog that
  // asked for it is gone by the time it comes back — the chooser is a window
  // of its own and nothing stops the user closing ours behind it. This
  // control outlives the dialog, so it is the one that can reopen it; the
  // dialog then claims the pick and probes it. See `lib/pickedFile`.
  useEffect(() => usePickedFile.subscribe((state) => {
    if (state.pending !== null) {
      setMenu(false)
      setOpen(true)
    }
  }), [])

  const account = data?.account ?? null
  const label = data
    ? data.kind === 'empty'
      ? 'none'
      : data.kind === 'demo'
        ? 'demo book'
        : account?.kind === 'model'
          ? account.name
          : isFile(data)
          ? basename(data.path ?? data.label ?? '') || 'none'
            : (data.label ?? 'sheet')
    : source.isError
      ? 'unknown'
      : '…'

  let ageSeconds: number | null = null
  if (data?.fetched_at) {
    const parsed = Date.parse(data.fetched_at)
    if (!Number.isNaN(parsed)) ageSeconds = (Date.now() - parsed) / 1000
  }
  const chip =
    data?.stale === true ? (ageSeconds !== null ? `cached · ${fmtAge(ageSeconds)}` : 'cached') : null

  const where = data ? (data.label ?? 'nothing imported') : ''
  const demoNote =
    data?.kind === 'demo' ? ' The demo book is loaded; the imported source is untouched.' : ''
  const tabNote = data?.tab ? ` Tab ${data.tab}.` : ''
  const legsNote = data
    ? ` ${data.legs} legs${data.rows_skipped > 0 ? `, ${data.rows_skipped} skipped` : ''}.`
    : ''
  const detailNote = data?.detail ? ` ${data.detail}` : ''
  const accountNote =
    account?.kind === 'live'
      ? ' Live trades: tracks the brokerage account; read only.'
      : account?.kind === 'model'
        ? ' Model account: Commit writes modeled trades here.'
        : ''
  const summary = data
    ? `${where} — ${kindLabel(data)}.${accountNote}${tabNote} ${data.open_trades} open / ${
        data.closed_trades
      } closed trades.${legsNote}${demoNote}${detailNote} Click to choose an account or import a Legs sheet or CSV file.`
    : source.isError
      ? `Could not read the trade source: ${
          source.error instanceof ApiError
            ? (source.error.problem?.detail ?? source.error.message)
            : String(source.error)
        }`
      : 'Checking which trades are imported…'

  return (
    <span className="relative inline-flex items-center gap-1">
      <button
        type="button"
        className="ws-btn"
        ref={buttonRef}
        aria-label={`Account: ${label}`}
        aria-describedby={tip && !menu ? tipId : undefined}
        aria-haspopup="menu"
        aria-expanded={menu}
        title={summary}
        onClick={() => {
          setTip(false)
          setMenu((m) => !m)
        }}
        onMouseEnter={() => setTip(true)}
        onMouseLeave={() => setTip(false)}
        onFocus={() => setTip(true)}
        onBlur={() => setTip(false)}
      >
        <span className="ws-label">account</span>
        <span className="num max-w-[12rem] truncate text-fg-strong">
          {data?.kind === 'empty' ? 'import trades…' : label}
        </span>
        {account !== null && data?.kind !== 'demo' ? <Tag kind={account.kind} /> : null}
        {chip !== null ? <span className="num text-faint">{chip}</span> : null}
      </button>
      {tip && !menu ? (
        <span
          id={tipId}
          role="tooltip"
          className="pointer-events-none absolute top-full left-0 z-50 mt-1 w-max max-w-[26rem] rounded border border-line bg-surface-3 px-2 py-1.5 text-[11px] leading-snug font-normal text-fg shadow-lg"
          style={{ boxShadow: 'var(--ws-shadow)' }}
        >
          {data ? (
            <span className="block space-y-0.5">
              <span className="num block break-all text-fg-strong">{where}</span>
              <span className="block text-muted">
                {kindLabel(data)}
                {data.tab ? ` · tab ${data.tab}` : ''} · {data.open_trades} open /{' '}
                {data.closed_trades} closed
              </span>
              {data.kind === 'demo' ? (
                <span className="block text-muted">
                  The demo book is loaded; the imported source is untouched.
                </span>
              ) : null}
              {data.detail ? <span className="block text-warn">{data.detail}</span> : null}
              <span className="block text-muted">Click to choose an account or import a Legs sheet or CSV file.</span>
            </span>
          ) : (
            summary
          )}
        </span>
      ) : null}
      {menu ? (
        <AccountMenu
          trigger={buttonRef}
          onClose={() => {
            setMenu(false)
            buttonRef.current?.focus()
          }}
          onNew={() => {
            setMenu(false)
            setNewAccount(true)
          }}
          onImport={() => {
            setMenu(false)
            setOpen(true)
          }}
          onEditFees={(a) => {
            setMenu(false)
            setEditing(a)
          }}
          onDelete={(a) => {
            setMenu(false)
            setDeleting(a)
          }}
        />
      ) : null}
      {open ? <TradeSourceDialog onClose={() => setOpen(false)} /> : null}
      {newAccount ? <NewAccountDialog onClose={() => setNewAccount(false)} /> : null}
      {editing !== null ? <EditFeesDialog account={editing} onClose={() => setEditing(null)} /> : null}
      {deleting !== null ? (
        <DeleteAccountDialog
          account={deleting}
          onClose={() => {
            setDeleting(null)
            // The menu row that opened the dialog is gone (and on a confirm,
            // so is its account): the button the menu hangs off is where
            // the keyboard picks up again.
            buttonRef.current?.focus()
          }}
        />
      ) : null}
    </span>
  )
}
