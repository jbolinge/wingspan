/**
 * UI state: which trades are selected, how the table is sorted, every
 * risk-graph control, and the modeled legs. Persisted to `localStorage` under
 * `wingspan.ui` (the key `index.html` reads before first paint to avoid a
 * theme flash).
 *
 * Server data never lives here — that is TanStack Query's job. This store only
 * holds what the trader chose. Modeled legs count as a choice: they are UI
 * scratch state, never part of the book, and travel to the server only as the
 * additive `model_legs` and `model_units` fields of the read requests.
 */

import { create } from 'zustand'
import { persist } from 'zustand/middleware'
import type { ChainUnderlying, ModelUnit, OptionContract } from '../api/types'
import type { SortDir, SortKey } from '../lib/aggregate'
import { liveDateSpecs, liveHiddenLines } from '../lib/lines'
import { isLiveModelLeg } from '../lib/model'
import { DEFAULT_GROUP, groupOf, productsOf } from '../lib/symbols'

export type Theme = 'dark' | 'light'
export type Tab = 'positions' | 'model' | 'closed' | 'health'
export type RangeMode = 'auto' | 'pct' | 'abs'

export interface WhatIfSettings {
  enabled: boolean
  /** null = follow spot. */
  price: number | null
  /** null = today. */
  date: string | null
  volShift: number
}

export interface GraphSettings {
  rangeMode: RangeMode
  /** Used when `rangeMode === 'pct'`; 0.12 = +/-12% around spot. */
  rangePct: number
  rangeMin: number | null
  rangeMax: number | null
  points: number
  /** Horizontal zoom over the computed price range; 1 = the whole range. */
  xZoom: number
  /** Price the zoom window is centred on; null = centre on spot. */
  xCenter: number | null
  /** Freeze the y-axis so curves stop rescaling as the tape moves. */
  yLock: boolean
  yMin: number | null
  yMax: number | null
  /** Global vol shift in decimal vol (0.01 = 1 vol point). */
  volShift: number
  volShiftByExpiry: Record<string, number>
  /** null = server preset; otherwise `today` | `+45d` | `expiry:YYYY-MM-DD`. */
  dates: string[] | null
  includeRealized: boolean
  /** The lines the trader has switched off, by `hideKey` (`t0`,
   *  `t+N@<date>`, `expiry:<date>`). */
  hiddenLines: string[]
  perTradeOverlay: boolean
  showSigmaBands: boolean
  showBreakevens: boolean
  showSliceTable: boolean
  spotOverride: number | null
  whatIf: WhatIfSettings
}

export const DEFAULT_GRAPH: GraphSettings = {
  rangeMode: 'auto',
  rangePct: 0.12,
  rangeMin: null,
  rangeMax: null,
  points: 241,
  xZoom: 1,
  xCenter: null,
  yLock: false,
  yMin: null,
  yMax: null,
  volShift: 0,
  volShiftByExpiry: {},
  dates: null,
  includeRealized: true,
  hiddenLines: [],
  perTradeOverlay: false,
  showSigmaBands: true,
  showBreakevens: true,
  showSliceTable: false,
  spotOverride: null,
  whatIf: { enabled: false, price: null, date: null, volShift: 0 },
}

/** One modeled leg: the frozen leg contract and a non-zero integer quantity. */
export interface ModelLeg {
  contract: OptionContract
  qty: number
  /** Set by Close on a model account for a held contract that expired before
   *  the valuation date: a leg modeled only to be committed — `commit_model`
   *  books it at its settlement, dated its expiry, with no fee. It is never
   *  priced and never sent in `model_legs` (no read command takes an expired
   *  contract), and `pruneExpiredModel` keeps it, so it waits in the ticket
   *  until it is committed or removed. Absent on every other leg. */
  expiredClose?: true
}

/** Strikes shown around ATM per chain section; `null` = every listed strike. */
export type StrikeCount = 16 | 32 | 64 | null

/** What the Model tab shows beside its ticket: the chain, or the risk graph. */
export type ModelView = 'chain' | 'graph'

export interface ModelSettings {
  /** Keyed by `contract.tos_code` (one entry per contract); qty never 0. */
  legs: ModelLeg[]
  /** Modeled shares / index units: one entry per product of the group, qty
   *  never 0, kept in `productsOf` order. New in 0.10.0. */
  units: ModelUnit[]
  /** Draw the model in the risk graph. */
  include: boolean
  /** With a model drawn over selected trades, also draw the position
   *  without it — every visible line again, dashed and grey — so the change
   *  the model brings is on the one graph. On by default; the key is new in
   *  0.4.4 because the old `compare` (off by default) is what every
   *  persisted blob before it holds. */
  comparePosition: boolean
  /** The one chain section on screen, as `${expiry}|${root}`: `null` = none
   *  open (a legal, explicit choice), `AUTO_EXPIRY` = the trader has not
   *  chosen, so the automatic pick opens. */
  expiry: string | null
  strikeCount: StrikeCount
  /** The chain to build the model in, or the risk graph to see what it
   *  does — the same panel Positions mounts, so the trader need not leave
   *  the tab to look. */
  view: ModelView
  /** The product the chain is built on — one of the active group's
   *  (`productsOf`): SPX or XSP (Mini-SPX) in group SPX, else the group's own
   *  symbol. It picks the chain only; modeled legs keep their own underlying,
   *  so an XSP hedge and SPX legs can sit in one model. New in 0.5.0. */
  underlying: ChainUnderlying
}

/**
 * "Not chosen yet — open the automatic pick". A real section key always
 * contains `|`, so this cannot collide with one.
 */
export const AUTO_EXPIRY = 'auto'

export const DEFAULT_MODEL: ModelSettings = {
  legs: [],
  units: [],
  include: true,
  comparePosition: true,
  expiry: AUTO_EXPIRY,
  strikeCount: 32,
  view: 'chain',
  underlying: 'SPX',
}

/** The server refuses a modeled |qty| above this (422 `out-of-range`). */
export const MAX_MODEL_QTY = 999
/** … and more legs than this. The store never builds a request it would refuse. */
export const MAX_MODEL_LEGS = 64
/** The server refuses a modeled share / unit |qty| above this. */
export const MAX_MODEL_UNITS = 100_000

/** The graph settings that mean nothing on another symbol: prices, dates and
 *  lines of one group. The rest (points, toggles, vol shift…) is shared. */
export const GROUP_GRAPH_KEYS = [
  'rangeMode',
  'rangeMin',
  'rangeMax',
  'xZoom',
  'xCenter',
  'yLock',
  'yMin',
  'yMax',
  'spotOverride',
  'dates',
  'hiddenLines',
  'volShiftByExpiry',
  'whatIf',
] as const satisfies readonly (keyof GraphSettings)[]

export type GroupGraph = Pick<GraphSettings, (typeof GROUP_GRAPH_KEYS)[number]>

/** What is parked while another underlying group is on screen. */
export interface GroupUi {
  legs: ModelLeg[]
  units: ModelUnit[]
  expiry: string | null
  /** The product (`model.underlying`). */
  underlying: ChainUnderlying
  selected: string[]
  expanded: string[]
  graph: GroupGraph
}

function groupGraphOf(graph: GraphSettings): GroupGraph {
  return Object.fromEntries(GROUP_GRAPH_KEYS.map((key) => [key, graph[key]])) as GroupGraph
}

/** A group not visited yet. */
export function defaultGroupUi(group: string): GroupUi {
  return {
    legs: [],
    units: [],
    expiry: AUTO_EXPIRY,
    underlying: group,
    selected: [],
    expanded: [],
    graph: groupGraphOf(DEFAULT_GRAPH),
  }
}

/** The groups, other than the active one, that hold modeled legs or units. */
export function parkedModelGroups(parked: Readonly<Record<string, GroupUi>>): string[] {
  return Object.keys(parked)
    .filter((group) => (parked[group]?.legs.length ?? 0) > 0 || (parked[group]?.units.length ?? 0) > 0)
    .sort()
}

const STRIKE_COUNTS: readonly StrikeCount[] = [16, 32, 64, null]

/** Round to an integer and clamp to ±`MAX_MODEL_QTY`; anything unreadable is 0. */
export function normalizeModelQty(qty: number): number {
  if (!Number.isFinite(qty)) return 0
  const rounded = Math.round(qty)
  // `Math.round(-0.4)` is `-0`, which would print as "-0" and compare unequal
  // to 0 under Object.is — collapse it.
  if (rounded === 0) return 0
  return Math.max(-MAX_MODEL_QTY, Math.min(MAX_MODEL_QTY, rounded))
}

/** Round to an integer and clamp to ±`MAX_MODEL_UNITS`; unreadable is 0. */
function normalizeUnitQty(qty: number): number {
  if (!Number.isFinite(qty)) return 0
  const rounded = Math.round(qty)
  if (rounded === 0) return 0
  return Math.max(-MAX_MODEL_UNITS, Math.min(MAX_MODEL_UNITS, rounded))
}

/** One entry per product of `group` (duplicates summed, as the server does),
 *  zero totals dropped, in `productsOf` order. */
function netUnits(units: readonly ModelUnit[], group: string): ModelUnit[] {
  return productsOf(group).flatMap((underlying) => {
    const qty = normalizeUnitQty(
      units.reduce((sum, unit) => (unit.underlying === underlying ? sum + normalizeUnitQty(unit.qty) : sum), 0),
    )
    return qty === 0 ? [] : [{ underlying, qty }]
  })
}

function sanitizeUnits(saved: unknown, group: string): ModelUnit[] {
  if (!Array.isArray(saved)) return []
  return netUnits(
    (saved as ModelUnit[]).map((unit) => ({ underlying: unit?.underlying, qty: Number(unit?.qty) })),
    group,
  )
}

/** Legs netted per contract, with `setModelQty`'s rounding, clamp and limit. */
function netLegs(next: readonly ModelLeg[]): ModelLeg[] {
  const legs: ModelLeg[] = []
  for (const leg of next) {
    const qty = normalizeModelQty(leg.qty)
    const index = legs.findIndex((l) => l.contract.tos_code === leg.contract.tos_code)
    // An expired close keeps its flag (Close sets it; nothing else can model
    // an expired contract).
    const flag = leg.expiredClose === true ? { expiredClose: true as const } : {}
    if (index === -1) {
      if (qty !== 0 && legs.length < MAX_MODEL_LEGS) legs.push({ contract: leg.contract, qty, ...flag })
    } else {
      const netted = normalizeModelQty((legs[index]?.qty ?? 0) + qty)
      if (netted === 0) legs.splice(index, 1)
      else legs[index] = { contract: leg.contract, qty: netted, ...flag }
    }
  }
  return legs
}

/**
 * Re-validates a persisted model slice: an old or hand-edited blob must not
 * put a zero, fractional or duplicated leg into a request the server would
 * refuse with a 422 on every graph redraw.
 */
function sanitizeModel(saved: Partial<ModelSettings> | undefined, group: string): ModelSettings {
  const merged = { ...DEFAULT_MODEL, ...(saved ?? {}) }
  return {
    legs: sanitizeLegs(merged.legs),
    units: sanitizeUnits(merged.units, group),
    include: merged.include !== false,
    comparePosition: merged.comparePosition !== false,
    expiry: typeof merged.expiry === 'string' || merged.expiry === null ? merged.expiry : AUTO_EXPIRY,
    strikeCount: STRIKE_COUNTS.includes(merged.strikeCount) ? merged.strikeCount : DEFAULT_MODEL.strikeCount,
    view: merged.view === 'graph' ? 'graph' : 'chain',
    underlying: productsOf(group).includes(merged.underlying) ? merged.underlying : group,
  }
}

function sanitizeLegs(saved: unknown): ModelLeg[] {
  const seen = new Set<string>()
  const legs: ModelLeg[] = []
  for (const leg of Array.isArray(saved) ? (saved as ModelLeg[]) : []) {
    const code = leg?.contract?.tos_code
    if (typeof code !== 'string' || seen.has(code)) continue
    const qty = normalizeModelQty(Number(leg.qty))
    if (qty === 0) continue
    seen.add(code)
    legs.push(leg.expiredClose === true ? { contract: leg.contract, qty, expiredClose: true } : { contract: leg.contract, qty })
    if (legs.length === MAX_MODEL_LEGS) break
  }
  return legs
}

function sanitizeGroup(saved: unknown): string {
  return typeof saved === 'string' && /^[A-Z]{1,6}$/.test(saved) ? groupOf(saved) : DEFAULT_GROUP
}

function sanitizeStrings(saved: unknown): string[] {
  return Array.isArray(saved) ? saved.filter((x): x is string => typeof x === 'string') : []
}

/** Re-validates the parked groups of a persisted blob; the active group is
 *  never also parked. */
function sanitizeParked(saved: unknown, active: string): Record<string, GroupUi> {
  if (typeof saved !== 'object' || saved === null) return {}
  const out: Record<string, GroupUi> = {}
  for (const [name, value] of Object.entries(saved as Record<string, Partial<GroupUi> | null>)) {
    const group = sanitizeGroup(name)
    if (group !== name || group === active || typeof value !== 'object' || value === null) continue
    const base = defaultGroupUi(group)
    const { underlying, expiry } = value
    out[group] = {
      legs: sanitizeLegs(value.legs),
      units: sanitizeUnits(value.units, group),
      expiry: typeof expiry === 'string' || expiry === null ? expiry : base.expiry,
      underlying:
        typeof underlying === 'string' && productsOf(group).includes(underlying) ? underlying : group,
      selected: sanitizeStrings(value.selected),
      expanded: sanitizeStrings(value.expanded),
      graph: groupGraphOf({ ...DEFAULT_GRAPH, ...(value.graph ?? {}) }),
    }
  }
  return out
}

/** The open-positions table can never be dragged shorter than this (px):
 *  its header row plus one trade stay readable. */
export const POSITIONS_MIN_HEIGHT = 96

export interface AppState {
  theme: Theme
  tab: Tab
  selected: string[]
  sortKey: SortKey
  sortDir: SortDir
  expanded: string[]
  graph: GraphSettings
  /** The open-positions card folded down to its header. */
  positionsCollapsed: boolean
  /** Max height (px) the trader dragged the open-positions card to; null =
   *  the default cap. */
  positionsHeight: number | null
  /** The risk graph alone on the positions tab. Deliberately not persisted:
   *  a relaunch should show the whole dashboard again. */
  graphMaximized: boolean
  /** The warnings card on Data health folded down to its header. */
  warningsCollapsed: boolean
  /** Fingerprints (`warningKey`) of warnings the trader cleared. Kept until
   *  restored, so a reload of the same files does not bring them back. */
  dismissedWarnings: string[]
  /** Groups whose note (American-style options) the trader dismissed. */
  dismissedNotes: string[]
  /** The Model tab: modeled legs and how the chain is laid out. */
  model: ModelSettings
  /** The underlying group `selected`, `expanded`, `model` and the graph's
   *  price settings belong to. It follows the server's (`useGroupHandover`). */
  group: string
  /** The same, for every other group visited. */
  parked: Record<string, GroupUi>

  /** Parks the current group's values and restores `next`'s (or the
   *  defaults). A no-op for the group already adopted. */
  adoptGroup: (next: string) => void

  setTheme: (theme: Theme) => void
  toggleTheme: () => void
  setTab: (tab: Tab) => void

  setSelected: (ids: string[]) => void
  toggleSelected: (id: string) => void
  clearSelection: () => void
  /** Drop selected ids the server no longer knows about (root changed). */
  pruneSelection: (liveIds: readonly string[]) => void
  /** Same, for the expanded rows — pass open *and* closed ids. */
  pruneExpanded: (liveIds: readonly string[]) => void

  setSort: (key: SortKey) => void
  toggleExpanded: (id: string) => void

  patchGraph: (patch: Partial<GraphSettings>) => void
  setExpiryVolShift: (expiry: string, shift: number) => void
  clearExpiryVolShifts: () => void
  /** `key` is the line's `hideKey` — an expiration line's date, not the
   *  bare `expiry` key, which moves with the selection. */
  toggleLine: (key: string) => void
  /** Drops every `expiry:<date>` spec before `today` (the server's New York
   *  date) from the persisted date list — that expiration has settled and the
   *  engine drops it with a `stale_graph_date` warning — and a what-if date
   *  before `today`. A list left empty falls back to the preset (`null`).
   *  Also retires the hidden-line keys that can never match again
   *  (`liveHiddenLines`: the legacy bare `expiry`/`t+N`, a past
   *  `expiry:<date>`, a `t+N@<date>` from another day), but never one only
   *  the current selection lacks. A no-op when nothing is
   *  stale. */
  pruneExpiredGraphDates: (today: string) => void
  patchWhatIf: (patch: Partial<WhatIfSettings>) => void
  resetGraph: () => void

  setPositionsCollapsed: (collapsed: boolean) => void
  setPositionsHeight: (height: number | null) => void
  setGraphMaximized: (maximized: boolean) => void
  setWarningsCollapsed: (collapsed: boolean) => void
  dismissWarnings: (keys: readonly string[]) => void
  restoreWarnings: () => void
  dismissNote: (symbol: string) => void

  /** 0 removes the leg; non-integers are rounded and |qty| clamped to 999. A
   *  new contract past the 64-leg limit is ignored. */
  setModelQty: (contract: OptionContract, qty: number) => void
  /** A click on the chain's Ask (+1, a buy) or Bid (−1, a sell): the leg's
   *  quantity moves by `delta` from whatever the store holds *now* — not
   *  from what the cell last rendered — so a draft the click's own blur just
   *  committed is counted, and a double-click is two. Reaching zero removes
   *  the leg; the same rounding, clamp and 64-leg limit as `setModelQty`. */
  stepModelQty: (contract: OptionContract, delta: number) => void
  /** A trade setup fitted from the chain: these legs become the whole model
   *  (what was modeled goes, shares too), netted per contract, with the same
   *  rounding, clamp and 64-leg limit as `setModelQty`. The chain layout and
   *  the toggles stay. */
  setModelLegs: (legs: readonly ModelLeg[]) => void
  /** Shares / units of one product: 0 removes; rounded and clamped to
   *  `MAX_MODEL_UNITS`. A product outside the group on screen is ignored. */
  setModelUnits: (underlying: string, qty: number) => void
  /** Replaces legs and units together (Close), each netted. */
  setModel: (legs: readonly ModelLeg[], units: readonly ModelUnit[]) => void
  removeModelLeg: (tosCode: string) => void
  /** Drag-and-drop between Model cells: the leg at `fromTosCode` moves to
   *  `to`, taking its quantity with it and replacing whatever `to` held. It
   *  stays in its place in the ticket. A drop on itself, or from a contract
   *  that is not modeled, changes nothing. */
  moveModelLeg: (fromTosCode: string, to: OptionContract) => void
  /** Drops every leg that expired before `valuationDate` (the server's date,
   *  `valuationDateOf(snapshot.as_of)`): a persisted 0DTE leg must not make
   *  every graph request a 422 the next day. An `expiredClose` leg is kept —
   *  it is there to be committed, and is never in a request. A no-op when
   *  nothing expired. */
  pruneExpiredModel: (valuationDate: string) => void
  /** Drops every `expiredClose` leg: they are there only for Commit, so
   *  once the active account is known not to be a model account (the
   *  trader switched to the live sheet, or the account was deleted) nothing
   *  could ever book them. A no-op when there are none. */
  dropExpiredCloses: () => void
  /** Empties the legs and units — the chain layout and the toggles stay. */
  clearModel: () => void
  /** Opens one chain section, replacing the one on screen; `null` closes it. */
  setModelExpiry: (key: string | null) => void
  setModelStrikeCount: (count: StrikeCount) => void
  setModelView: (view: ModelView) => void
  setModelUnderlying: (underlying: ChainUnderlying) => void
  setModelInclude: (include: boolean) => void
  setModelComparePosition: (comparePosition: boolean) => void
}

/** Numeric columns read better descending on first click. */
const DESC_FIRST: ReadonlySet<SortKey> = new Set<SortKey>([
  'dit',
  'dte',
  'cost',
  'value',
  'pnl_open',
  'pnl_total',
  'pnl_pct',
  'delta',
  'gamma',
  'theta',
  'vega',
  'weighted_vega',
  'staleness_secs',
  'warnings',
])

export const STORE_KEY = 'wingspan.ui'

export const useAppStore = create<AppState>()(
  persist(
    (set, get) => ({
      theme: 'dark',
      tab: 'positions',
      selected: [],
      sortKey: 'opened_on',
      sortDir: 'asc',
      expanded: [],
      graph: DEFAULT_GRAPH,
      positionsCollapsed: false,
      positionsHeight: null,
      graphMaximized: false,
      warningsCollapsed: false,
      dismissedWarnings: [],
      dismissedNotes: [],
      model: DEFAULT_MODEL,
      group: DEFAULT_GROUP,
      parked: {},

      adoptGroup: (next) =>
        set((s) => {
          if (next === s.group) return {}
          const { [next]: restored = defaultGroupUi(next), ...others } = s.parked
          return {
            group: next,
            parked: {
              ...others,
              [s.group]: {
                legs: s.model.legs,
                units: s.model.units,
                expiry: s.model.expiry,
                underlying: s.model.underlying,
                selected: s.selected,
                expanded: s.expanded,
                graph: groupGraphOf(s.graph),
              },
            },
            selected: restored.selected,
            expanded: restored.expanded,
            graph: { ...s.graph, ...restored.graph },
            model: {
              ...s.model,
              legs: restored.legs,
              units: restored.units,
              expiry: restored.expiry,
              underlying: restored.underlying,
            },
          }
        }),

      setTheme: (theme) => set({ theme }),
      toggleTheme: () => set((s) => ({ theme: s.theme === 'dark' ? 'light' : 'dark' })),
      setTab: (tab) => set({ tab }),

      setSelected: (ids) => set({ selected: [...new Set(ids)] }),
      toggleSelected: (id) =>
        set((s) => ({
          selected: s.selected.includes(id)
            ? s.selected.filter((x) => x !== id)
            : [...s.selected, id],
        })),
      clearSelection: () => set({ selected: [] }),
      pruneSelection: (liveIds) =>
        set((s) => {
          const live = new Set(liveIds)
          const next = s.selected.filter((id) => live.has(id))
          return next.length === s.selected.length ? {} : { selected: next }
        }),
      pruneExpanded: (liveIds) =>
        set((s) => {
          const live = new Set(liveIds)
          const next = s.expanded.filter((id) => live.has(id))
          return next.length === s.expanded.length ? {} : { expanded: next }
        }),

      setSort: (key) =>
        set((s) =>
          s.sortKey === key
            ? { sortDir: s.sortDir === 'asc' ? 'desc' : 'asc' }
            : { sortKey: key, sortDir: DESC_FIRST.has(key) ? 'desc' : 'asc' },
        ),
      toggleExpanded: (id) =>
        set((s) => ({
          expanded: s.expanded.includes(id)
            ? s.expanded.filter((x) => x !== id)
            : [...s.expanded, id],
        })),
      patchGraph: (patch) => set((s) => ({ graph: { ...s.graph, ...patch } })),
      setExpiryVolShift: (expiry, shift) =>
        set((s) => {
          const next = { ...s.graph.volShiftByExpiry }
          if (shift === 0) delete next[expiry]
          else next[expiry] = shift
          return { graph: { ...s.graph, volShiftByExpiry: next } }
        }),
      clearExpiryVolShifts: () => set((s) => ({ graph: { ...s.graph, volShiftByExpiry: {} } })),
      toggleLine: (key) =>
        set((s) => ({
          graph: {
            ...s.graph,
            hiddenLines: s.graph.hiddenLines.includes(key)
              ? s.graph.hiddenLines.filter((x) => x !== key)
              : [...s.graph.hiddenLines, key],
          },
        })),
      pruneExpiredGraphDates: (today) =>
        set((s) => {
          const dates = s.graph.dates === null ? null : liveDateSpecs(s.graph.dates, today)
          const datesChanged = dates !== s.graph.dates
          const staleWhatIf = s.graph.whatIf.date !== null && s.graph.whatIf.date < today
          const hiddenLines = liveHiddenLines(s.graph.hiddenLines, today)
          const hiddenChanged = hiddenLines !== s.graph.hiddenLines
          if (!datesChanged && !staleWhatIf && !hiddenChanged) return {}
          return {
            graph: {
              ...s.graph,
              dates: dates === null || dates.length === 0 ? null : [...dates],
              whatIf: staleWhatIf ? { ...s.graph.whatIf, date: null } : s.graph.whatIf,
              hiddenLines: hiddenChanged ? [...hiddenLines] : s.graph.hiddenLines,
            },
          }
        }),
      patchWhatIf: (patch) =>
        set((s) => ({ graph: { ...s.graph, whatIf: { ...s.graph.whatIf, ...patch } } })),
      resetGraph: () => set({ graph: DEFAULT_GRAPH }),

      setPositionsCollapsed: (positionsCollapsed) => set({ positionsCollapsed }),
      setPositionsHeight: (height) =>
        set({
          positionsHeight:
            height === null || !Number.isFinite(height)
              ? null
              : Math.max(POSITIONS_MIN_HEIGHT, Math.round(height)),
        }),
      setGraphMaximized: (graphMaximized) => set({ graphMaximized }),
      setWarningsCollapsed: (warningsCollapsed) => set({ warningsCollapsed }),
      dismissWarnings: (keys) =>
        set((s) => ({ dismissedWarnings: [...new Set([...s.dismissedWarnings, ...keys])] })),
      restoreWarnings: () => set({ dismissedWarnings: [] }),
      dismissNote: (symbol) => set((s) => ({ dismissedNotes: [...new Set([...s.dismissedNotes, symbol])] })),

      setModelQty: (contract, qty) =>
        set((s) => {
          const next = normalizeModelQty(qty)
          const code = contract.tos_code
          const index = s.model.legs.findIndex((leg) => leg.contract.tos_code === code)
          if (index === -1) {
            if (next === 0 || s.model.legs.length >= MAX_MODEL_LEGS) return {}
            return { model: { ...s.model, legs: [...s.model.legs, { contract, qty: next }] } }
          }
          if (s.model.legs[index]?.qty === next) return {}
          const legs =
            next === 0
              ? s.model.legs.filter((_, i) => i !== index)
              : // Edited in place, so the ticket keeps the order legs were added in.
                s.model.legs.map((leg, i) => (i === index ? { ...leg, contract, qty: next } : leg))
          return { model: { ...s.model, legs } }
        }),
      stepModelQty: (contract, delta) => {
        const current = get().model.legs.find((leg) => leg.contract.tos_code === contract.tos_code)
        get().setModelQty(contract, (current?.qty ?? 0) + delta)
      },
      setModelLegs: (next) => set((s) => ({ model: { ...s.model, legs: netLegs(next), units: [] } })),
      setModelUnits: (underlying, qty) =>
        set((s) => {
          if (!productsOf(s.group).includes(underlying)) return {}
          const next = normalizeUnitQty(qty)
          const current = s.model.units.find((unit) => unit.underlying === underlying)?.qty ?? 0
          if (current === next) return {}
          const units = netUnits(
            [...s.model.units.filter((unit) => unit.underlying !== underlying), { underlying, qty: next }],
            s.group,
          )
          return { model: { ...s.model, units } }
        }),
      setModel: (legs, units) =>
        set((s) => ({ model: { ...s.model, legs: netLegs(legs), units: netUnits(units, s.group) } })),
      removeModelLeg: (tosCode) =>
        set((s) => {
          const legs = s.model.legs.filter((leg) => leg.contract.tos_code !== tosCode)
          return legs.length === s.model.legs.length ? {} : { model: { ...s.model, legs } }
        }),
      moveModelLeg: (fromTosCode, to) =>
        set((s) => {
          if (fromTosCode === to.tos_code) return {}
          const source = s.model.legs.find((leg) => leg.contract.tos_code === fromTosCode)
          if (!source) return {}
          // One pass, so the moved leg keeps the source's slot in the ticket
          // and a leg already on the target contract is replaced, not doubled.
          const legs = s.model.legs
            .filter((leg) => leg.contract.tos_code !== to.tos_code)
            .map((leg) => (leg === source ? { contract: to, qty: source.qty } : leg))
          return { model: { ...s.model, legs } }
        }),
      pruneExpiredModel: (valuationDate) =>
        set((s) => {
          const keep = (leg: ModelLeg): boolean =>
            leg.expiredClose === true || isLiveModelLeg(leg, valuationDate)
          const legs = s.model.legs.filter(keep)
          let parkedChanged = false
          const parked = Object.fromEntries(
            Object.entries(s.parked).map(([group, ui]) => {
              const live = ui.legs.filter(keep)
              if (live.length === ui.legs.length) return [group, ui]
              parkedChanged = true
              return [group, { ...ui, legs: live }]
            }),
          )
          return {
            ...(legs.length === s.model.legs.length ? {} : { model: { ...s.model, legs } }),
            ...(parkedChanged ? { parked } : {}),
          }
        }),
      dropExpiredCloses: () =>
        set((s) => {
          const legs = s.model.legs.filter((leg) => leg.expiredClose !== true)
          return legs.length === s.model.legs.length ? {} : { model: { ...s.model, legs } }
        }),
      clearModel: () =>
        set((s) =>
          s.model.legs.length === 0 && s.model.units.length === 0
            ? {}
            : { model: { ...s.model, legs: [], units: [] } },
        ),
      setModelExpiry: (expiry) =>
        set((s) => (s.model.expiry === expiry ? {} : { model: { ...s.model, expiry } })),
      setModelStrikeCount: (strikeCount) => set((s) => ({ model: { ...s.model, strikeCount } })),
      setModelView: (view) => set((s) => (s.model.view === view ? {} : { model: { ...s.model, view } })),
      // Only a product of the group on screen: another is a switch of group,
      // which is the server's to make (`useSetUnderlying`).
      setModelUnderlying: (underlying) =>
        set((s) =>
          s.model.underlying === underlying || !productsOf(s.group).includes(underlying)
            ? {}
            : { model: { ...s.model, underlying } },
        ),
      setModelInclude: (include) => set((s) => ({ model: { ...s.model, include } })),
      setModelComparePosition: (comparePosition) =>
        set((s) => ({ model: { ...s.model, comparePosition } })),
    }),
    {
      name: STORE_KEY,
      // 3 added `model`; 4 turned its `expiries` list into the single
      // `expiry`; 5 (0.9.0) added `group` and `parked` — an older blob is
      // group SPX — and gave XSP its own sections (`…|XSP`, where 4 kept an
      // XSP chain under `…|SPXW`). 0.5.0's `model.underlying` needed no bump
      // — `sanitizeModel` backfills it. Every earlier blob
      // is a strict subset of this shape, so
      // `migrate` passes it through and `merge` backfills the defaults —
      // without a `migrate`, zustand would discard an old blob outright, and
      // with it the trader's selection, theme and graph settings.
      version: 5,
      migrate: (persisted, version) => {
        const saved = persisted as {
          model?: { expiries?: unknown; expiry?: unknown; underlying?: unknown }
        } | null
        const expiries = saved?.model?.expiries
        // A v3 stack of sections keeps its last-opened one.
        if (saved?.model && Array.isArray(expiries)) {
          const { expiries: _dropped, ...rest } = saved.model
          const last = expiries.filter((key): key is string => typeof key === 'string').at(-1)
          saved.model = { ...rest, expiry: last ?? AUTO_EXPIRY }
        }
        const model = saved?.model
        if (version < 5 && model?.underlying === 'XSP' && typeof model.expiry === 'string') {
          model.expiry = model.expiry.replace(/\|SPXW?$/, '|XSP')
        }
        return persisted as AppState
      },
      partialize: (state) => ({
        theme: state.theme,
        tab: state.tab,
        selected: state.selected,
        sortKey: state.sortKey,
        sortDir: state.sortDir,
        expanded: state.expanded,
        graph: state.graph,
        positionsCollapsed: state.positionsCollapsed,
        positionsHeight: state.positionsHeight,
        warningsCollapsed: state.warningsCollapsed,
        dismissedWarnings: state.dismissedWarnings,
        dismissedNotes: state.dismissedNotes,
        model: state.model,
        group: state.group,
        parked: state.parked,
      }),
      merge: (persisted, current) => {
        const saved = (persisted ?? {}) as Partial<AppState>
        const group = sanitizeGroup(saved.group)
        return {
          ...current,
          ...saved,
          group,
          parked: sanitizeParked(saved.parked, group),
          dismissedNotes: sanitizeStrings(saved.dismissedNotes),
          // A settings shape added after the user's last visit must not be
          // missing when an old blob is rehydrated.
          graph: { ...DEFAULT_GRAPH, ...(saved.graph ?? {}) },
          model: sanitizeModel(saved.model, group),
        }
      },
    },
  ),
)

/** Applies the theme to `<html data-theme>`; called once from `App`. */
export function applyTheme(theme: Theme): void {
  if (typeof document !== 'undefined') document.documentElement.dataset.theme = theme
}
