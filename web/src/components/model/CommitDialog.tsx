/**
 * "Commit": books the modeled legs into the active model account's CSV as if
 * they had been traded now. Every leg carries an editable fill price (the
 * chain mark the ticket already shows, until the trader types another), the
 * target is a new trade or any open trade of the account, picked from a list
 * that opens on the trade ticked on Positions (closing first, then opening
 * into the one trade named; several ticked trades are offered together, for
 * a Close across them), and a debounced `commit_model`
 * dry run says exactly what would be written — or why it would be refused,
 * in the server's own words. Nothing is written until Commit is pressed —
 * and then exactly the fills that preview showed: a leg left at the mark is
 * sent with the price the preview booked it at, so a mark that moves between
 * reading the preview and pressing Commit cannot change what is written.
 *
 * A leg whose contract has expired (Close on a model account models one; it
 * is never priced anywhere else) may only close. With no price typed the
 * server books it at its settlement — the value the book already gives it —
 * dated its expiry and with no fee; the preview says which price that is,
 * the field shows it labelled as the settlement, and Commit pins it exactly
 * as it pins a mark.
 *
 * Modeled shares / index units are rows of their own, priced the same way:
 * an untouched price is the underlying's, and is pinned to what was previewed.
 */

import { useEffect, useId, useMemo, useState } from 'react'
import { errorDetail } from '../../api/client'
import {
  useCommitModel,
  useCommitPreview,
  useSnapshot,
  useTimeTravel,
  useTrades,
  useValuationDate,
} from '../../api/queries'
import type { CommitModelRequest, CommitModelResponse, ModelUnit } from '../../api/types'
import { fmtMoney, fmtQuote } from '../../lib/format'
import {
  contractKey,
  fmtContract,
  fmtSignedQty,
  isLiveModelLeg,
  toModelLegs,
  toModelUnits,
  unitNoun,
} from '../../lib/model'
import type { ModelLeg } from '../../store/appStore'
import { formatAppTime } from '../../lib/timeTravel'
import { Modal } from '../ui'
import { unitMarksOf } from './unitMarks'

/** How long typing pauses before the dry run is re-asked. */
const DEBOUNCE_MS = 300

type Target = 'new' | 'existing'

/** The picker's value for "every trade ticked on Positions" (never a trade
 *  id: an id always ends in its open date). */
const ALL_SELECTED = '*selected*'

/** A price the field holds as text: empty = "at the mark" (no price sent);
 *  otherwise a non-negative number. `null` = unparsable. */
function parsePrice(text: string): number | null | undefined {
  const t = text.trim()
  if (t === '') return undefined
  if (!/^\d*\.?\d+$|^\d+\.$/.test(t)) return null
  const n = Number(t)
  return Number.isFinite(n) ? n : null
}

function markText(mark: number | null | undefined, tenth: boolean): string {
  return mark === undefined || mark === null ? '' : fmtQuote(mark, { tenth }).replace(/,/g, '')
}

const NO_UNITS: readonly ModelUnit[] = []

/** A unit row's key in `typed`: no TOS code has a colon. */
function unitKey(underlying: string): string {
  return `units:${underlying}`
}

export function CommitDialog({
  legs,
  units = NO_UNITS,
  marks,
  selectedIds,
  accountName,
  onClose,
}: {
  legs: readonly ModelLeg[]
  /** Modeled shares / index units. */
  units?: readonly ModelUnit[]
  /** Marks by TOS code from the loaded chains (the ticket's own). */
  marks: ReadonlyMap<string, number | null>
  /** Trades ticked on Positions (stale ids already pruned). */
  selectedIds: readonly string[]
  accountName: string
  onClose: () => void
}) {
  const titleId = useId()
  const descId = useId()
  const commit = useCommitModel()
  const time = useTimeTravel().data
  const travelledTo = time !== undefined && !time.live ? time.at : null
  const hasSelection = selectedIds.length > 0
  const openTrades = useTrades().data?.trades
  const [target, setTarget] = useState<Target>(hasSelection ? 'existing' : 'new')
  // The existing trade the legs go to. `null` until the trader picks one:
  // the picker then follows the Positions selection, else the first trade.
  const [picked, setPicked] = useState<string | null>(null)
  const [name, setName] = useState('')
  // Only what the trader typed; an untouched field shows the mark and the
  // preview asks with no price, so the server quotes its own mark — which
  // Commit then sends back as the price (see `submit`).
  const [typed, setTyped] = useState<Readonly<Record<string, string>>>({})
  const [done, setDone] = useState<CommitModelResponse | null>(null)

  const rows = useMemo(
    () => [...legs].filter((l) => l.qty !== 0).sort((x, y) => (contractKey(x.contract) < contractKey(y.contract) ? -1 : 1)),
    [legs],
  )
  const unitRows = useMemo(() => toModelUnits(units), [units])
  const unitMarks = unitMarksOf(useSnapshot().data, unitRows)
  const bad =
    rows.some((l) => parsePrice(typed[contractKey(l.contract)] ?? '') === null) ||
    unitRows.some((u) => parsePrice(typed[unitKey(u.underlying)] ?? '') === null)
  const pricedUnits = useMemo(
    () =>
      unitRows.map((unit) => {
        const text = typed[unitKey(unit.underlying)]
        const price = text === undefined ? undefined : parsePrice(text)
        return typeof price === 'number' ? { ...unit, price } : unit
      }),
    [unitRows, typed],
  )
  const pricedLegs = useMemo(() => {
    const dtos = toModelLegs(rows)
    return dtos.map((dto, i) => {
      const text = typed[contractKey(rows[i].contract)]
      const price = text === undefined ? undefined : parsePrice(text)
      return typeof price === 'number' ? { ...dto, price } : dto
    })
  }, [rows, typed])

  // The parent rebuilds `selectedIds` on every render (a fresh array from
  // the same ids); keyed by value, a poll or quote tick re-rendering the
  // Model tab does not make a new draft — which would throw away a settled
  // preview and grey Commit out for another debounce.
  const selectedKey = selectedIds.join('\n')
  // Every open trade of the account, plus a ticked trade the list does not
  // (yet) carry, so the selection can always be the target.
  const choices = useMemo(() => {
    const list = (openTrades ?? []).map((t) => ({ id: t.id, name: t.name }))
    const known = new Set(list.map((t) => t.id))
    const ticked = selectedKey === '' ? [] : selectedKey.split('\n')
    return [...ticked.filter((id) => !known.has(id)).map((id) => ({ id, name: id })), ...list]
  }, [openTrades, selectedKey])
  const multi = selectedIds.length > 1
  const fallback = multi ? ALL_SELECTED : (selectedIds[0] ?? choices[0]?.id ?? '')
  const pick =
    picked !== null && (picked === ALL_SELECTED ? multi : choices.some((t) => t.id === picked))
      ? picked
      : fallback
  const hasExisting = pick !== ''
  const existingIds = pick === ALL_SELECTED ? selectedKey : pick
  const draft: Omit<CommitModelRequest, 'dry_run'> | null = useMemo(() => {
    if (bad || done !== null) return null
    if (target === 'new' && name.trim() === '') return null
    if (target === 'existing' && existingIds === '') return null
    return {
      legs: pricedLegs,
      ...(pricedUnits.length === 0 ? {} : { units: pricedUnits }),
      trade_ids: target === 'existing' ? existingIds.split('\n') : [],
      new_trade_name: target === 'new' ? name.trim() : null,
    }
  }, [bad, pricedLegs, pricedUnits, target, name, existingIds, done])

  // Debounce what the preview is asked, so typing a price is one request.
  const [asked, setAsked] = useState(draft)
  useEffect(() => {
    const timer = setTimeout(() => setAsked(draft), draft === null ? 0 : DEBOUNCE_MS)
    return () => clearTimeout(timer)
  }, [draft])
  const preview = useCommitPreview(asked)
  const settled = asked !== null && asked === draft
  const plan = settled ? preview.data : undefined

  // The price an untouched field will actually be booked at is the server's
  // mark (`value_now` to the cent), which can differ from the chain's mark the
  // field opens on — or, for an expired contract, its settlement, which no
  // chain quotes at all; once a preview answers, show that one.
  const booked = useMemo(() => {
    const byKey = new Map<string, { price: number; settlement: boolean }>()
    for (const leg of preview.data?.legs ?? []) {
      if (leg.price_source !== 'given') {
        byKey.set(contractKey(leg.contract), { price: leg.price, settlement: leg.price_source === 'settlement' })
      }
    }
    return byKey
  }, [preview.data])
  const bookedUnits = useMemo(() => {
    const byProduct = new Map<string, number>()
    for (const unit of preview.data?.units ?? []) {
      if (unit.price_source !== 'given') byProduct.set(unit.underlying, unit.price)
    }
    return byProduct
  }, [preview.data])
  // Which rows settle: the server's word once a preview has priced the row
  // at its default; until then the same rule the ticket marks them by.
  const valuationDate = useValuationDate()
  const settles = (leg: ModelLeg): boolean =>
    booked.get(contractKey(leg.contract))?.settlement ??
    (leg.expiredClose === true || (valuationDate !== null && !isLiveModelLeg(leg, valuationDate)))
  const anySettles = rows.some(settles)

  const busy = commit.isPending
  const canCommit = draft !== null && settled && plan !== undefined && !preview.isFetching && !busy
  const submit = (): void => {
    if (!canCommit || draft === null || plan === undefined) return
    // Pin every leg the preview priced at the mark (or at its settlement) to
    // that very price: the trader approved these fills, not whatever the
    // mark — or a settlement still being estimated — is a moment later.
    const previewed = new Map<string, number>()
    for (const leg of plan.legs) {
      if (leg.price_source !== 'given') previewed.set(contractKey(leg.contract), leg.price)
    }
    const legs = draft.legs.map((dto, i) => {
      if (dto.price !== undefined && dto.price !== null) return dto
      const price = previewed.get(contractKey(rows[i].contract))
      return price === undefined ? dto : { ...dto, price }
    })
    const previewedUnits = new Map<string, number>()
    for (const unit of plan.units ?? []) {
      if (unit.price_source !== 'given') previewedUnits.set(unit.underlying, unit.price)
    }
    const units = draft.units?.map((unit) => {
      if (unit.price !== undefined && unit.price !== null) return unit
      const price = previewedUnits.get(unit.underlying)
      return price === undefined ? unit : { ...unit, price }
    })
    // The model is cleared by `useCommitModel` itself, mounted or not.
    commit.mutate(
      { ...draft, legs, ...(units === undefined ? {} : { units }), dry_run: false },
      { onSuccess: (data) => (data.committed ? setDone(data) : undefined) },
    )
  }

  if (done !== null) {
    return (
      <Modal labelledBy={titleId} onClose={onClose} className="max-w-[34rem]">
        <div className="px-3 py-2.5">
          <h2 id={titleId} className="m-0 text-[13px] font-semibold text-fg-strong">
            Committed
          </h2>
          <p role="status" className="m-0 mt-1 text-[12px] text-fg">
            Committed to {done.account.name}: {done.rows_added} row{done.rows_added === 1 ? '' : 's'} added,{' '}
            {done.rows_closed} closed
            {done.trade !== null ? ` in ${done.trade.name}` : ''}.
          </p>
          <div className="mt-2.5 flex justify-end">
            <button type="button" className="ws-btn" data-autofocus onClick={onClose}>
              Done
            </button>
          </div>
        </div>
      </Modal>
    )
  }

  return (
    // Not dismissable while the commit is in flight: Escape or a backdrop
    // click would unmount the dialog before it could say what was written.
    <Modal
      labelledBy={titleId}
      describedBy={descId}
      onClose={onClose}
      dismissable={!busy}
      className="max-w-[36rem]"
    >
      <div className="px-3 py-2.5">
        <h2 id={titleId} className="m-0 text-[13px] font-semibold text-fg-strong">
          Commit to {accountName}
        </h2>
        <p id={descId} className="m-0 mt-1 text-[11px] text-muted">
          Writes the modeled legs to this account as if they were filled now. Opposing quantity closes
          the chosen trade first; the rest opens.
          {anySettles
            ? ' An expired leg can only close: it is booked at its settlement value, dated its expiry, with no fee.'
            : ''}
        </p>
        {travelledTo !== null ? (
          <p className="m-0 mt-1 text-[11px] text-warn">
            You are looking at the past: the trade will be committed as of {formatAppTime(travelledTo)}.
          </p>
        ) : null}

        <ul aria-label="Commit legs" className="m-0 mt-2 flex list-none flex-col gap-1 p-0">
          {unitRows.map((unit) => {
            const key = unitKey(unit.underlying)
            const label = `${unit.underlying} ${unitNoun(unit.underlying, unit.qty)}`
            const text =
              typed[key] ?? markText(bookedUnits.get(unit.underlying) ?? unitMarks.get(unit.underlying), false)
            const invalid = typed[key] !== undefined && parsePrice(typed[key]) === null
            return (
              <li key={key} className="flex items-center gap-2">
                <span
                  className={`num min-w-8 text-right text-[11px] font-semibold ${unit.qty > 0 ? 'text-pos' : 'text-neg'}`}
                >
                  {fmtSignedQty(unit.qty)}
                </span>
                <span className="num min-w-0 flex-1 truncate text-[11px] text-fg-strong" title={label}>
                  {label}
                </span>
                <input
                  aria-label={`Price for ${label}`}
                  aria-invalid={invalid}
                  inputMode="decimal"
                  className="ws-input num w-24 text-right"
                  placeholder="mark"
                  disabled={busy}
                  value={text}
                  onChange={(event) => setTyped((t) => ({ ...t, [key]: event.target.value }))}
                />
              </li>
            )
          })}
          {rows.map((leg) => {
            const key = contractKey(leg.contract)
            const label = fmtContract(leg.contract)
            const tenth = leg.contract.underlying === 'XSP'
            const settlement = settles(leg)
            const text =
              typed[key] ?? markText(booked.get(key)?.price ?? (settlement ? undefined : marks.get(key)), tenth)
            const invalid = typed[key] !== undefined && parsePrice(typed[key]) === null
            return (
              <li key={key} className="flex items-center gap-2">
                <span className={`num w-8 text-right text-[11px] font-semibold ${leg.qty > 0 ? 'text-pos' : 'text-neg'}`}>
                  {fmtSignedQty(leg.qty)}
                </span>
                <span className="num min-w-0 flex-1 truncate text-[11px] text-fg-strong" title={label}>
                  {label}
                </span>
                {settlement ? (
                  <span
                    className="text-[10px] whitespace-nowrap text-warn"
                    title="Expired: booked at the value it settled at unless you type another price"
                  >
                    expired · settlement
                  </span>
                ) : null}
                <input
                  aria-label={settlement ? `Price for ${label} (settlement value)` : `Price for ${label}`}
                  aria-invalid={invalid}
                  inputMode="decimal"
                  className="ws-input num w-24 text-right"
                  placeholder={settlement ? 'settlement' : 'mark'}
                  disabled={busy}
                  value={text}
                  onChange={(event) => setTyped((t) => ({ ...t, [key]: event.target.value }))}
                />
              </li>
            )
          })}
        </ul>

        <fieldset className="m-0 mt-2 border-0 p-0" disabled={busy}>
          <legend className="ws-label p-0">Target</legend>
          <label className="mt-1 flex items-center gap-2 text-[12px]">
            <input type="radio" name="commit-target" checked={target === 'new'} onChange={() => setTarget('new')} />
            New trade
          </label>
          {target === 'new' ? (
            <input
              aria-label="New trade name"
              type="text"
              className="ws-input mt-1 ml-5 w-64"
              maxLength={64}
              placeholder="Trade name"
              value={name}
              onChange={(event) => setName(event.target.value)}
            />
          ) : null}
          <label className={`mt-1 flex items-center gap-2 text-[12px] ${hasExisting ? '' : 'text-muted'}`}>
            <input
              type="radio"
              name="commit-target"
              checked={target === 'existing'}
              disabled={!hasExisting}
              onChange={() => setTarget('existing')}
            />
            Existing trade{hasExisting ? null : ' (this account has no open trades)'}
          </label>
          {target === 'existing' && hasExisting ? (
            <select
              aria-label="Existing trade"
              className="ws-input mt-1 ml-5 w-64"
              value={pick}
              onChange={(event) => setPicked(event.target.value)}
            >
              {multi ? <option value={ALL_SELECTED}>The {selectedIds.length} selected trades</option> : null}
              {choices.map((t) => (
                <option key={t.id} value={t.id}>
                  {t.name}
                </option>
              ))}
            </select>
          ) : null}
        </fieldset>

        <div aria-label="Commit preview" aria-live="polite" className="mt-2 min-h-10 text-[11px]">
          {bad ? (
            <p role="alert" className="m-0 text-neg">Enter prices as non-negative numbers.</p>
          ) : draft === null ? (
            <p className="m-0 text-muted">
              {target === 'new' ? 'Name the new trade to preview the commit.' : 'Choose a trade to preview the commit.'}
            </p>
          ) : settled && preview.error !== null && preview.error !== undefined ? (
            <p role="alert" className="m-0 text-neg">{errorDetail(preview.error)}</p>
          ) : plan === undefined ? (
            <p className="m-0 text-muted">Previewing…</p>
          ) : (
            <>
              <p className="m-0 text-fg">
                {plan.rows_closed} row{plan.rows_closed === 1 ? '' : 's'} closed ({plan.rows_split} split),{' '}
                {plan.rows_added} added
                {plan.trade !== null ? ` in ${plan.trade.new ? 'new trade ' : ''}${plan.trade.name}` : ''}
              </p>
              <p className="m-0 text-fg">
                Fees {fmtMoney(plan.fees)} · Net {fmtMoney(Math.abs(plan.net_cash))}{' '}
                {plan.net_cash >= 0 ? 'credit' : 'debit'}
              </p>
            </>
          )}
        </div>

        {commit.error !== null ? (
          <p role="alert" className="m-0 mt-1 text-[12px] text-neg">
            Commit failed: {errorDetail(commit.error)}
          </p>
        ) : null}
        <div className="mt-2.5 flex justify-end gap-2">
          <button type="button" className="ws-btn" onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button type="button" className="ws-btn" disabled={!canCommit} onClick={submit}>
            {busy ? 'Committing…' : 'Commit'}
          </button>
        </div>
      </div>
    </Modal>
  )
}
