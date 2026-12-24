/**
 * The symbol combobox: type a symbol and press Enter, or pick one of those the
 * book, the parked models or this session already know. Choosing one switches
 * the active underlying group (`set_underlying`); the server is the judge of
 * what it can price, and its refusal is shown under the box.
 *
 * In group SPX the box is empty (the SPX | XSP pills name the product); on any
 * other group it shows the symbol.
 */

import { useEffect, useId, useRef, useState, type KeyboardEvent } from 'react'
import { errorDetail } from '../api/client'
import { useUnderlyings, type SetUnderlying } from '../api/queries'
import type { UnderlyingsResponse } from '../api/types'
import { DEFAULT_GROUP, normalizeSymbol } from '../lib/symbols'
import { parkedModelGroups, useAppStore } from '../store/appStore'
import { Spinner } from './ui'

interface Option {
  symbol: string
  /** What is known about it: `3 open`, `model`, `recent`. */
  meta: string
}

function symbolOptions(
  data: UnderlyingsResponse | undefined,
  modeled: readonly string[],
): Option[] {
  const out = new Map<string, string>()
  const has = new Set(modeled)
  for (const { symbol, open_trades: open, closed_trades: closed } of data?.underlyings ?? []) {
    out.set(symbol, open === 0 && closed === 0 && has.has(symbol) ? 'model' : `${open} open`)
  }
  for (const symbol of modeled) if (!out.has(symbol)) out.set(symbol, 'model')
  for (const symbol of data?.recent ?? []) if (!out.has(symbol)) out.set(symbol, 'recent')
  return [...out].map(([symbol, meta]) => ({ symbol, meta }))
}

export function SymbolBox({
  set,
}: {
  /** `useSetUnderlying()`, held by the toolbar so its pills share the spinner
   *  and the refusal. */
  set: SetUnderlying
}) {
  const data = useUnderlyings().data
  const group = useAppStore((s) => s.group)
  const parked = useAppStore((s) => s.parked)
  const activeLegs = useAppStore((s) => s.model.legs.length + s.model.units.length)
  const setModelUnderlying = useAppStore((s) => s.setModelUnderlying)
  const current = group === DEFAULT_GROUP ? '' : group
  /** What the trader is typing; `null` = show the active symbol. */
  const [draft, setDraft] = useState<string | null>(null)
  const [open, setOpen] = useState(false)
  const [active, setActive] = useState(-1)
  const input = useRef<HTMLInputElement>(null)
  /** Counts the times the box went back to the active symbol by itself. */
  const [reverted, setReverted] = useState(0)
  const listId = useId()
  const errorId = useId()

  // A switch from anywhere (a pill, the Positions selector, another window)
  // drops a half-typed symbol.
  const [shownFor, setShownFor] = useState(group)
  if (shownFor !== group) {
    setShownFor(group)
    setDraft(null)
    setOpen(false)
  }

  // The box keeps the focus then, so select its text as focusing it would:
  // the next symbol typed replaces this one instead of being appended to it.
  useEffect(() => {
    if (reverted > 0 && document.activeElement === input.current) input.current?.select()
  }, [reverted])
  const revert = (): void => {
    setDraft(null)
    setReverted((count) => count + 1)
  }

  const modeled = [...parkedModelGroups(parked), ...(activeLegs > 0 ? [group] : [])]
  const refused = set.error !== null
  const typed = draft?.trim() ?? ''
  const options = symbolOptions(data, modeled).filter((o) => o.symbol.startsWith(typed))
  const expanded = open && !set.isPending && options.length > 0
  const highlighted = expanded && active < options.length ? active : -1
  const optionId = (index: number): string => `${listId}-${index}`

  const close = (): void => {
    setOpen(false)
    setActive(-1)
  }
  const submit = (symbol: string): void => {
    close()
    if (symbol === '' || set.isPending) return
    setDraft(symbol)
    set.mutateAsync(symbol).then(
      () => {
        // `XSP` names a product of its group, not just the group.
        const named = normalizeSymbol(symbol)
        if (named.ok) setModelUnderlying(named.symbol)
        revert()
      },
      // The refusal is shown under the box.
      () => {},
    )
  }
  const move = (step: 1 | -1): void => {
    if (!expanded) {
      setOpen(true)
      setActive(step === 1 ? 0 : options.length - 1)
      return
    }
    setActive((highlighted + step + options.length + (highlighted === -1 && step === -1 ? 1 : 0)) % options.length)
  }
  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>): void => {
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault()
      move(event.key === 'ArrowDown' ? 1 : -1)
    } else if (event.key === 'Enter') {
      event.preventDefault()
      submit(options[highlighted]?.symbol ?? typed)
    } else if (event.key === 'Escape') {
      // Ours alone: the tab's Esc (restoring a maximized graph) is not meant.
      if (expanded || draft !== null || refused) event.stopPropagation()
      event.preventDefault()
      if (expanded) close()
      else {
        revert()
        set.reset()
      }
    }
  }

  return (
    <div className="relative flex items-center gap-1">
      <input
        ref={input}
        className="ws-input uppercase placeholder:normal-case"
        style={{ width: '6.5rem' }}
        role="combobox"
        aria-label="Symbol"
        aria-expanded={expanded}
        aria-controls={listId}
        aria-autocomplete="list"
        aria-activedescendant={highlighted >= 0 ? optionId(highlighted) : undefined}
        aria-describedby={refused ? errorId : undefined}
        aria-busy={set.isPending}
        placeholder="Symbol…"
        autoComplete="off"
        spellCheck={false}
        maxLength={8}
        readOnly={set.isPending}
        value={draft ?? current}
        onChange={(event) => {
          setDraft(event.target.value.toUpperCase())
          setOpen(true)
          setActive(-1)
          if (refused) set.reset()
        }}
        onClick={() => setOpen(true)}
        onFocus={(event) => event.target.select()}
        onBlur={() => {
          close()
          if (!set.isPending) setDraft(null)
        }}
        onKeyDown={onKeyDown}
      />
      {set.isPending ? <Spinner label="" /> : null}
      <ul
        id={listId}
        role="listbox"
        aria-label="Symbols"
        hidden={!expanded}
        className="absolute top-full left-0 z-50 m-0 mt-1 max-h-60 min-w-[10rem] list-none overflow-auto rounded border border-line bg-surface-3 p-0.5"
        style={{ boxShadow: 'var(--ws-shadow)' }}
      >
        {expanded
          ? options.map((option, index) => (
              <li
                key={option.symbol}
                id={optionId(index)}
                role="option"
                aria-selected={index === highlighted}
                className={`flex cursor-pointer justify-between gap-3 rounded px-2 py-0.5 text-[12px] ${
                  index === highlighted ? 'bg-accent-soft' : 'hover:bg-surface-2'
                }`}
                // The input keeps the focus, so its blur does not close the
                // list from under the click.
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => submit(option.symbol)}
              >
                <span className="font-semibold text-fg-strong">{option.symbol}</span>
                <span className="text-[11px] text-muted">{option.meta}</span>
              </li>
            ))
          : null}
      </ul>
      {refused ? (
        <p
          id={errorId}
          role="alert"
          className="absolute top-full left-0 z-40 m-0 mt-1 w-max max-w-[22rem] rounded border border-neg/50 bg-surface-3 px-2 py-1 text-[11px] text-neg"
          style={{ boxShadow: 'var(--ws-shadow)' }}
        >
          {errorDetail(set.error)}
        </p>
      ) : null}
    </div>
  )
}
