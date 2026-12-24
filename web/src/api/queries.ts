/** TanStack Query bindings for the app's commands (see `client.ts`). */

import {
  useMutation,
  useMutationState,
  useQueries,
  useQuery,
  useQueryClient,
  type QueryClient,
  type UseMutationResult,
  type UseQueryResult,
} from '@tanstack/react-query'
import { useEffect, useMemo, useRef } from 'react'
import { newYorkDateOf } from '../lib/dates'
import { expiryKey, isLiveModelLeg, modelContracts, modelContractsKey, valuationDateOf } from '../lib/model'
import { usePickedFile } from '../lib/pickedFile'
import { productsOf } from '../lib/symbols'
import { isTauri } from '../lib/tauri'
import { timeRefetchInterval } from '../lib/timeTravel'
import { useNow } from '../lib/useNow'
import { useAppStore, type ModelLeg as ModelLegState } from '../store/appStore'
import { ApiError, call, errorDetail, isMockActive } from './client'
import { useBookEpoch } from './epoch'
import type {
  ChainExpirationsResponse,
  ChainScope,
  ClosedTradesResponse,
  ConfigResponse,
  DiagnosticsResponse,
  Instant,
  MarketSnapshot,
  ModelContract,
  ModelLeg,
  ModelOrdersResponse,
  ModelUnit,
  UnderlyingStats,
  ChainUnderlying,
  OptionChainResponse,
  PickedCsv,
  PickedPath,
  PortfolioStats,
  PythonProbe,
  ReconciliationResponse,
  ReloadResponse,
  RiskGraphRequest,
  RiskGraphResponse,
  SettingsPatch,
  SettingsRead,
  SettingsUpdateResponse,
  SetModelContractsResponse,
  TradeSourceProbe,
  TradeSourceRequest,
  TradeSourceResponse,
  TradesResponse,
  WarningsResponse,
  WhatIfRequest,
  WhatIfResponse,
  Account,
  AccountsResponse,
  CommitModelRequest,
  CommitModelResponse,
  CreateAccountRequest,
  CreateAccountResponse,
  DeleteAccountRequest,
  DeleteAccountResponse,
  SelectAccountRequest,
  TradeSourceAccount,
  UpdateAccountRequest,
  UnderlyingsResponse,
  SetUnderlyingRequest,
  TimeTravel,
  TimeTravelRequest,
} from './types'

/**
 * Every query that answers for one underlying group carries that group as the
 * **last** element of its key (0.9.0), so prefix invalidation keeps working
 * and one group's answer is never read as another's.
 */
export const queryKeys = {
  underlyings: ['underlyings'] as const,
  snapshot: (group: string) => ['market', 'snapshot', group] as const,
  trades: (group: string) => ['trades', group] as const,
  closed: (group: string) => ['trades', 'closed', group] as const,
  /** The model legs are part of the key — `toModelLegs` already sorts them, so
   *  the same model typed in another order is the same entry. */
  portfolio: (
    ids: readonly string[],
    modelLegs: readonly ModelLeg[],
    group: string,
    modelUnits: readonly ModelUnit[] = [],
  ) =>
    modelUnits.length === 0
      ? (['portfolio', [...ids].sort().join(','), modelLegs, group] as const)
      : (['portfolio', [...ids].sort().join(','), modelLegs, modelUnits, group] as const),
  /** Keyed like `portfolio`: on the sorted `toModelLegs` output. */
  modelOrders: (modelLegs: readonly ModelLeg[], group: string, modelUnits: readonly ModelUnit[] = []) =>
    modelUnits.length === 0
      ? (['model-orders', modelLegs, group] as const)
      : (['model-orders', modelLegs, modelUnits, group] as const),
  /** `at` is the instant on screen while travelling, null while live. */
  underlyingStats: (product: string, at: Instant | null, group: string) =>
    ['underlying-stats', product, at, group] as const,
  riskGraph: (request: RiskGraphRequest, group: string) => ['risk-graph', request, group] as const,
  whatIf: (request: WhatIfRequest, group: string) => ['what-if', request, group] as const,
  reconciliation: ['reconciliation'] as const,
  tradeSource: ['trades', 'source'] as const,
  warnings: ['warnings'] as const,
  config: ['config'] as const,
  accounts: ['accounts'] as const,
  time: ['time'] as const,
  settings: ['settings'] as const,
  /** One listing per product. */
  chainExpirations: (product: string, group: string) => ['chain-expirations', product, group] as const,
  /** The product is part of the key: the same `(expiry, root)` is a different
   *  chain — other strikes, other prices — on another underlying. */
  optionChain: (
    expiry: string,
    root: string,
    scope: ChainScope,
    underlying: ChainUnderlying,
    group: string,
  ) => ['option-chain', expiry, root, scope, underlying, group] as const,
}

/** Whether a key's answer is one underlying group's (its last element). */
export function isGroupScopedKey(key: readonly unknown[]): boolean {
  const [head, second] = key
  if (head === 'trades') return second !== 'source'
  return (
    head === 'market' ||
    head === 'portfolio' ||
    head === 'model-orders' ||
    head === 'risk-graph' ||
    head === 'what-if' ||
    head === 'chain-expirations' ||
    head === 'option-chain' ||
    head === 'underlying-stats'
  )
}

/** The Model tab's market reads: the chain's two key prefixes and the
 *  underlying row's day range and IV — what a `snapshot` event and the tab's
 *  Refresh invalidate. All are cheap: the server caches them for a refresh
 *  cadence (the listing for 15 minutes). */
export const CHAIN_KEYS = [['chain-expirations'], ['option-chain'], ['underlying-stats']] as const

/** Every query a modeled leg changes the answer of — the orders included:
 *  a contract newly registered is quoted, no longer modeled off a neighbour. */
export const MODEL_DEPENDENT_KEYS = [['risk-graph'], ['what-if'], ['portfolio'], ['model-orders']] as const

/** What a new market snapshot reprices without changing the book: the chain
 *  (see `CHAIN_KEYS`) and the order lines' limits, which are today's marks. */
export const SNAPSHOT_DEPENDENT_KEYS = [...CHAIN_KEYS, ['model-orders']] as const

/** Everything invalidated when the trade files change on disk (`['trades']`
 *  covers the open and closed lists of every group, and the trade source). */
export const TRADE_DEPENDENT_KEYS = [
  ['trades'],
  queryKeys.underlyings,
  queryKeys.reconciliation,
  queryKeys.warnings,
  ['risk-graph'],
  ['what-if'],
  ['portfolio'],
  ['model-orders'],
] as const

/** The group on screen — the store's, which follows the server's. */
function useGroup(): string {
  return useAppStore((s) => s.group)
}

/** `underlyings` — the active group, its products and every group in the
 *  book. Never needs a price, so it answers when `trades` cannot. */
export function useUnderlyings(): UseQueryResult<UnderlyingsResponse> {
  return useQuery({
    queryKey: queryKeys.underlyings,
    queryFn: () => call<UnderlyingsResponse>('underlyings'),
    refetchInterval: 30_000,
  })
}

/**
 * Do the store and the server agree on the active group? False until
 * `underlyings` has answered, and between a switch and the hand-over: nothing
 * keyed or modeled for one symbol may be sent while the server is on another.
 * A server with no `underlyings` at all is SPX's.
 */
export function useGroupReady(): boolean {
  const { data, isError } = useUnderlyings()
  const group = useGroup()
  if (data !== undefined) return data.active === group
  return isError && group === 'SPX'
}

/**
 * The softer gate of the listing and chain reads: false only once the server
 * is *known* to be on another group. Before `underlyings` answers they run —
 * a wrong guess is refused by the server and dropped at the hand-over.
 */
function useGroupNotDisputed(): boolean {
  const { data } = useUnderlyings()
  const group = useGroup()
  return data === undefined || data.active === group
}

/**
 * The one owner of the hand-over, mounted by `App` (after its own queries):
 * the server is the truth, so a different active group is adopted by the
 * store; once it has changed, every other group's cached answers are dropped
 * — a refetch that ran between the server's switch and ours holds the new
 * group's data under the old group's key.
 */
export function useGroupHandover(): void {
  const client = useQueryClient()
  const active = useUnderlyings().data?.active
  const group = useGroup()
  const adoptGroup = useAppStore((s) => s.adoptGroup)
  useEffect(() => {
    if (active !== undefined && active !== useAppStore.getState().group) adoptGroup(active)
  }, [active, group, adoptGroup])
  const previous = useRef(group)
  useEffect(() => {
    if (previous.current === group) return
    previous.current = group
    client.removeQueries({
      predicate: (query) =>
        isGroupScopedKey(query.queryKey) && query.queryKey[query.queryKey.length - 1] !== group,
    })
  }, [client, group])
}

export const SET_UNDERLYING = ['set-underlying'] as const

/** The app's one switch of underlying, as every control sees it. */
export interface SetUnderlying {
  /** Ask for a symbol; rejects with the server's refusal. */
  mutateAsync: (symbol: string) => Promise<UnderlyingsResponse>
  isPending: boolean
  /** The symbol being switched to, while pending. */
  symbol: string | undefined
  /** Why the last switch was refused; null once another starts. */
  error: Error | null
  /** Withdraw the refusal. */
  reset: () => void
}

/**
 * `set_underlying` — switch the active group (a symbol, or a product such as
 * XSP, which is group SPX). A refusal rejects with the server's sentence and
 * changes nothing. On success the new group's trades are fetched first (so the
 * screen does not blank), then the answer goes into the cache and the store
 * adopts it — before `mutateAsync` resolves, whose caller may therefore pick a
 * product with `setModelUnderlying`.
 *
 * The pending state and the refusal are **shared**: they are the app's one
 * switch, whichever control asked for it, so a control mounted since (the tab
 * was changed meanwhile) shows them too, and none starts a second one.
 */
export function useSetUnderlying(): SetUnderlying {
  const client = useQueryClient()
  const switches = useMutationState({
    filters: { mutationKey: SET_UNDERLYING },
    select: ({ state }) => ({
      status: state.status,
      error: state.error,
      symbol: state.variables as string | undefined,
    }),
  })
  const pending = switches.find((s) => s.status === 'pending')
  const latest = switches.at(-1)
  const { mutateAsync } = useMutation({
    mutationKey: SET_UNDERLYING,
    mutationFn: (symbol: string) =>
      call<UnderlyingsResponse>('set_underlying', { request: { symbol } satisfies SetUnderlyingRequest }),
    onSuccess: async (data) => {
      await client.cancelQueries({ queryKey: queryKeys.underlyings })
      if (data.active !== useAppStore.getState().group) {
        const queryKey = queryKeys.trades(data.active)
        client.removeQueries({ queryKey })
        await client.prefetchQuery({ queryKey, queryFn: fetchTrades })
      }
      client.setQueryData(queryKeys.underlyings, data)
      useAppStore.getState().adoptGroup(data.active)
      // Whole-book answers only: every group's own keys are fetched fresh.
      void client.invalidateQueries({
        predicate: (query) =>
          !isGroupScopedKey(query.queryKey) &&
          query.queryKey[0] !== queryKeys.underlyings[0] &&
          query.queryKey[0] !== queryKeys.time[0],
      })
    },
  })
  return {
    mutateAsync,
    isPending: pending !== undefined,
    symbol: pending?.symbol,
    error: pending === undefined && latest?.status === 'error' ? latest.error : null,
    reset: () => forgetRefusedSwitches(client),
  }
}

/** Withdraw the refusal on screen: a pending switch is not touched. */
export function forgetRefusedSwitches(client: QueryClient): void {
  const cache = client.getMutationCache()
  for (const mutation of cache.findAll({ mutationKey: SET_UNDERLYING, status: 'error' })) {
    cache.remove(mutation)
  }
}

/**
 * `time_travel` — the app's clock: live or at a past instant, what each step
 * button would do, and whether any of it is available. Live, re-read just
 * after every wall-clock minute boundary so the clock label (and the step
 * targets) turn over with the minute; travelling, every 30 s
 * (`timeRefetchInterval`). `trades_changed` refetches it at once.
 */
export function useTimeTravel(): UseQueryResult<TimeTravel> {
  return useQuery({
    queryKey: queryKeys.time,
    queryFn: () => call<TimeTravel>('time_travel'),
    refetchInterval: (query) => timeRefetchInterval(query.state.data, Date.now()),
  })
}

/**
 * `set_time_travel` — move the app's clock. The answer is the new state and
 * goes straight into the cache; every other query (book, graph, chain,
 * snapshot…) is invalidated, since all of it is now as of another instant.
 * A refusal (no history for that time, the future…) rejects with the
 * server's sentence and changes nothing.
 */
export function useSetTimeTravel(): UseMutationResult<TimeTravel, Error, TimeTravelRequest> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (request: TimeTravelRequest) => call<TimeTravel>('set_time_travel', { request }),
    onSuccess: async (data) => {
      client.setQueryData(queryKeys.time, data)
      await Promise.all([
        client.invalidateQueries({
          predicate: ({ queryKey: [head] }) => head !== queryKeys.time[0] && head !== 'underlying-stats',
        }),
        // Dropped, not merely stale: an IV of another instant must not stay
        // on screen while its replacement loads.
        client.resetQueries({ queryKey: ['underlying-stats'] }),
      ])
    },
  })
}

/**
 * Is the app looking at a past instant? Either the `time_travel` answer or
 * the snapshot's own flag says so. Never true on a server that predates
 * 0.7.0 (no flag, no command).
 */
export function useTravelling(): boolean {
  const time = useTimeTravel().data
  const snapshot = useSnapshot().data
  return (time !== undefined && !time.live) || snapshot?.historical === true
}

/**
 * The app's "now": the browser clock while live (ticking), the selected
 * instant — fixed — while travelling. Everything that ages or dates itself
 * against "now" reads this, so the screen agrees with the book.
 */
export function useAppNow(intervalMs = 1000): Date {
  const live = useNow(intervalMs)
  const time = useTimeTravel().data
  const at = time !== undefined && !time.live ? time.at : null
  return useMemo(() => {
    if (at === null) return live
    const fixed = new Date(at)
    return Number.isNaN(fixed.getTime()) ? live : fixed
  }, [at, live])
}

export function useSnapshot(): UseQueryResult<MarketSnapshot> {
  const group = useGroup()
  return useQuery({
    queryKey: queryKeys.snapshot(group),
    queryFn: () => call<MarketSnapshot>('market_snapshot'),
    // SSE is the primary channel; this is the belt to its braces.
    refetchInterval: 30_000,
  })
}

const fetchTrades = (): Promise<TradesResponse> => call<TradesResponse>('trades')

export function useTrades(): UseQueryResult<TradesResponse> {
  const group = useGroup()
  return useQuery({
    queryKey: queryKeys.trades(group),
    queryFn: fetchTrades,
    refetchInterval: 30_000,
  })
}

export function useClosedTrades(enabled = true): UseQueryResult<ClosedTradesResponse> {
  const group = useGroup()
  return useQuery({
    queryKey: queryKeys.closed(group),
    queryFn: () => call<ClosedTradesResponse>('trades_closed'),
    enabled,
  })
}

/**
 * `portfolio` for `ids` plus, when given, the model position. Empty `ids`
 * with no model is the empty set (the graph's whole book); with model legs,
 * `usePortfolio([], legs)` is the model alone — the ticket's greeks, the
 * same rule the graph and what-if follow.
 */
export function usePortfolio(
  ids: readonly string[],
  modelLegs: readonly ModelLeg[] = [],
  modelUnits: readonly ModelUnit[] = [],
): UseQueryResult<PortfolioStats> {
  const group = useGroup()
  const ready = useGroupReady()
  return useQuery({
    queryKey: queryKeys.portfolio(ids, modelLegs, group, modelUnits),
    queryFn: () =>
      call<PortfolioStats>('portfolio', {
        request: { ids: [...ids], model_legs: [...modelLegs], ...unitFields(modelUnits) },
      }),
    enabled: ready && (ids.length > 0 || modelLegs.length > 0 || modelUnits.length > 0),
  })
}

/**
 * `model_orders` — the modeled legs as thinkorswim order lines, grouped into
 * the spreads TOS names and priced at the current marks. `modelLegs` is the
 * live, sorted `toModelLegs` output, as for `usePortfolio`; nothing is asked
 * with none. The lines carry today's marks, so a new snapshot refetches them
 * (`SNAPSHOT_DEPENDENT_KEYS`) behind the ones on screen.
 */
export function useModelOrders(
  modelLegs: readonly ModelLeg[],
  modelUnits: readonly ModelUnit[] = [],
): UseQueryResult<ModelOrdersResponse> {
  const group = useGroup()
  const ready = useGroupReady()
  return useQuery({
    queryKey: queryKeys.modelOrders(modelLegs, group, modelUnits),
    queryFn: () =>
      call<ModelOrdersResponse>('model_orders', {
        request: { model_legs: [...modelLegs], ...unitFields(modelUnits) },
      }),
    enabled: ready && (modelLegs.length > 0 || modelUnits.length > 0),
  })
}

/**
 * `underlying_stats` — a product's day range and 30-day ATM IV. Ask only
 * while the Model tab is shown (`enabled`); refetched with the chain
 * (`CHAIN_KEYS`).
 *
 * The answer belongs to the snapshot on screen: while travelling the instant
 * is part of the key, and an answer of any other instant (the server had
 * moved on) is blank — today's high beside a past price would be hindsight.
 */
export function useUnderlyingStats(product: string, enabled = true): UseQueryResult<UnderlyingStats> {
  const group = useGroup()
  const ready = useGroupNotDisputed()
  const snapshot = useSnapshot().data
  const at = snapshot?.historical === true ? snapshot.as_of : null
  return useQuery({
    queryKey: queryKeys.underlyingStats(product, at, group),
    queryFn: () => call<UnderlyingStats>('underlying_stats', { request: { underlying: product } }),
    select: (stats) =>
      at === null || Date.parse(stats.as_of) === Date.parse(at)
        ? stats
        : { ...stats, open: null, high: null, low: null, session: null, iv: null, iv_expiries: [], iv_source: null },
    enabled: ready && enabled,
    staleTime: 60_000,
  })
}

/** `model_units` for a request body: omitted when empty, so a request
 *  without shares is exactly what it was before 0.10.0. */
function unitFields(units: readonly ModelUnit[]): { model_units?: ModelUnit[] } {
  return units.length === 0 ? {} : { model_units: [...units] }
}

function hasModel(request: Pick<RiskGraphRequest, 'model_legs' | 'model_units'>): boolean {
  return request.model_legs.length > 0 || (request.model_units?.length ?? 0) > 0
}

/** Everything about a risk-graph request except which window it covers. */
function graphIdentity(request: RiskGraphRequest): string {
  return JSON.stringify({ ...request, price_range: null, points: 0 })
}

/**
 * One `/risk-graph` query. `null` is a request there is nothing to make yet —
 * the panel's *view* query while the trader is looking at the plain computed
 * range — and parks the hook on a key of its own without fetching.
 *
 * `windowOnlyPlaceholder` narrows the "keep the last response on screen while
 * the next one loads" rule to responses for the *same graph*, differing only
 * in the window they cover. The view query needs that: its data is drawn
 * under the base query's header numbers, and TanStack resolves a placeholder
 * from the last response this observer saw with data — including while the
 * query is disabled — so without it a coverage response for one selection
 * could be drawn beneath another selection's readouts.
 */
export function useRiskGraph(
  request: RiskGraphRequest | null,
  enabled: boolean,
  windowOnlyPlaceholder = false,
): UseQueryResult<RiskGraphResponse> {
  const group = useGroup()
  const ready = useGroupReady()
  return useQuery({
    queryKey: queryKeys.riskGraph(request ?? ({} as RiskGraphRequest), group),
    // Forwarding TanStack's own AbortSignal means a request superseded by
    // the next slider tick (a new query key) is actually cancelled, not just
    // ignored once it resolves.
    queryFn: ({ signal }) => call<RiskGraphResponse>('risk_graph', { request }, signal),
    // A model alone is something to draw: `trade_ids: []` plus model legs or
    // units is the model by itself on the server.
    enabled:
      ready &&
      enabled &&
      request !== null &&
      (request.trade_ids.length > 0 || hasModel(request)),
    // Another group's curves never stand in: its price axis is another symbol's.
    placeholderData: windowOnlyPlaceholder
      ? (previous, previousQuery) => {
          if (previous === undefined || request === null) return undefined
          const key = previousQuery?.queryKey as [string, RiskGraphRequest, string] | undefined
          if (key?.[2] !== group) return undefined
          const previousRequest = key?.[1]
          if (!previousRequest?.trade_ids) return undefined
          return graphIdentity(previousRequest) === graphIdentity(request) ? previous : undefined
        }
      : (previous, previousQuery) => (previousQuery?.queryKey[2] === group ? previous : undefined),
  })
}

export function useWhatIf(
  request: WhatIfRequest | null,
  enabled: boolean,
): UseQueryResult<WhatIfResponse> {
  const group = useGroup()
  const ready = useGroupReady()
  return useQuery({
    queryKey: queryKeys.whatIf(request ?? ({} as WhatIfRequest), group),
    queryFn: () => call<WhatIfResponse>('what_if', { request }),
    enabled:
      ready &&
      enabled &&
      request !== null &&
      (request.trade_ids.length > 0 || hasModel(request)),
    placeholderData: (previous, previousQuery) =>
      previousQuery?.queryKey[2] === group ? previous : undefined,
  })
}

export function useReconciliation(enabled = true): UseQueryResult<ReconciliationResponse> {
  return useQuery({
    queryKey: queryKeys.reconciliation,
    queryFn: () => call<ReconciliationResponse>('reconciliation'),
    enabled,
  })
}

export function useWarnings(enabled = true): UseQueryResult<WarningsResponse> {
  return useQuery({
    queryKey: queryKeys.warnings,
    queryFn: () => call<WarningsResponse>('warnings'),
    enabled,
  })
}

export function useConfig(enabled = true): UseQueryResult<ConfigResponse> {
  return useQuery({
    queryKey: queryKeys.config,
    queryFn: () => call<ConfigResponse>('app_config'),
    enabled,
    staleTime: 5 * 60_000,
  })
}

/* ---------- the option chain and the model ---------- */

/** One product's listing. `SPX` sends no argument, as it always has. */
export function chainExpirationsQuery(product: string, group: string) {
  return {
    queryKey: queryKeys.chainExpirations(product, group),
    queryFn: () =>
      call<ChainExpirationsResponse>(
        'chain_expirations',
        product === 'SPX' ? undefined : { request: { underlying: product } },
      ),
    // The server caches the listing for 15 minutes; a `snapshot` event
    // invalidates it anyway, so there is no point polling on top.
    staleTime: 60_000,
  }
}

/** `chain_expirations` — every listed `(expiry, root)` of `product`; absent =
 *  the group's base. */
export function useChainExpirations(
  product?: string,
  enabled = true,
): UseQueryResult<ChainExpirationsResponse> {
  const group = useGroup()
  const ready = useGroupNotDisputed()
  return useQuery({ ...chainExpirationsQuery(product ?? group, group), enabled: ready && enabled })
}

/** Several products' listings at once — the one on screen, plus those the
 *  modeled legs of another product need. */
export function useChainListings(
  products: readonly string[],
): UseQueryResult<ChainExpirationsResponse>[] {
  const group = useGroup()
  const ready = useGroupNotDisputed()
  return useQueries({
    queries: products.map((product) => ({ ...chainExpirationsQuery(product, group), enabled: ready })),
  })
}

/** One chain request. `scope` is part of the key: the whole chain and the
 *  windowed one are different answers, and flipping the All button must
 *  fetch, not re-read the 32-strike band it was looking at. While that fetch
 *  is in flight the rows already on screen stay (the same expiration's
 *  previous answer stands in as placeholder data); another expiration's
 *  chain never does, so a section is never shown under the wrong title. */
export function optionChainQuery(
  expiry: string,
  root: string,
  scope: ChainScope,
  underlying: ChainUnderlying,
  group: string,
) {
  return {
    queryKey: queryKeys.optionChain(expiry, root, scope, underlying, group),
    // `underlying` goes on the wire except for SPX: absent means the active
    // group's base, so an SPX request is byte-for-byte what it always was.
    queryFn: () =>
      call<OptionChainResponse>('option_chain', {
        request: underlying === 'SPX' ? { expiry, root, scope } : { expiry, root, scope, underlying },
      }),
    // Only the same expiration of the same product stands in while the fetch
    // is in flight: never SPX rows under an XSP header.
    placeholderData: (previous: OptionChainResponse | undefined) =>
      previous?.expiry === expiry &&
      expiryKey(previous) === expiryKey({ expiry, root }) &&
      previous.underlying === underlying
        ? previous
        : undefined,
  }
}

/** `option_chain` for one `(expiry, root)`. */
export function useOptionChain(
  expiry: string,
  root: string,
  enabled = true,
  scope: ChainScope = 'near',
  underlying?: ChainUnderlying,
): UseQueryResult<OptionChainResponse> {
  const group = useGroup()
  const ready = useGroupNotDisputed()
  return useQuery({
    ...optionChainQuery(expiry, root, scope, underlying ?? group, group),
    enabled: ready && enabled,
  })
}

/** One chain the Model tab wants, and how much of it. */
export interface ChainRequestSection {
  expiry: string
  root: string
  /** `all` only for the chain on screen while All strikes is pressed; a
   *  chain fetched for the ticket's marks keeps to the window (which the
   *  server stretches to hold every modeled strike anyway). */
  scope?: ChainScope
  /** Which product the chain is for; absent = the group's base. */
  underlying?: ChainUnderlying
}

/**
 * Several chains at once — the Model tab's open chain plus the expiries its
 * modeled legs sit in (the ticket's marks). Observers of the same key share
 * one fetch, so the chain on screen and the ticket never ask twice.
 */
export function useOptionChains(sections: readonly ChainRequestSection[]): UseQueryResult<OptionChainResponse>[] {
  const group = useGroup()
  const ready = useGroupNotDisputed()
  return useQueries({
    queries: sections.map(({ expiry, root, scope, underlying }) => ({
      ...optionChainQuery(expiry, root, scope ?? 'near', underlying ?? group, group),
      enabled: ready,
    })),
  })
}

const SET_MODEL_CONTRACTS = ['set-model-contracts'] as const

/**
 * `set_model_contracts` — registers the modeled contracts in the quote
 * universe and waits for one refresh, so the next graph prices them off real
 * quotes. Whatever happened, every model-dependent query is refetched: on
 * success to pick up those quotes, on failure because the graph is still
 * right (priced from neighbouring strikes) and must not wait on a retry.
 */
export function useSetModelContracts(): UseMutationResult<
  SetModelContractsResponse,
  Error,
  ModelContract[]
> {
  const client = useQueryClient()
  return useMutation({
    mutationKey: SET_MODEL_CONTRACTS,
    mutationFn: (contracts) =>
      call<SetModelContractsResponse>('set_model_contracts', { request: { contracts } }),
    onSettled: () => {
      for (const queryKey of MODEL_DEPENDENT_KEYS) void client.invalidateQueries({ queryKey })
    },
  })
}

/**
 * How the server took the last registration, for the ticket's note.
 *
 * - `ok` — nothing to say.
 * - `refused` — the server turned the set down (a 4xx): nothing was
 *   registered, and the same legs would be refused on the graph too, so
 *   "priced from neighbouring strikes" would be untrue.
 * - `unquoted` — the set is (or may be) registered but some modeled contract
 *   has no quote of its own, so it is priced from a neighbouring strike's IV:
 *   a contract the provider did not quote, a refresh that failed or timed
 *   out, or a registration that never reached the server.
 */
export interface ModelSyncStatus {
  state: 'ok' | 'refused' | 'unquoted'
  /** One short sentence for the ticket; null when `ok`. */
  message: string | null
  /** The whole story (the server's own sentence), for the tooltip. */
  detail: string | null
}

const SYNC_OK: ModelSyncStatus = { state: 'ok', message: null, detail: null }
const NEIGHBOURS = 'priced from neighbouring strikes'

/** The latest `set_model_contracts` outcome for the group on screen, for the
 *  ticket's note. */
export function useModelSyncStatus(): ModelSyncStatus {
  const group = useGroup()
  const latest = useMutationState({
    filters: { mutationKey: SET_MODEL_CONTRACTS },
    select: (mutation) => ({
      status: mutation.state.status,
      data: mutation.state.data as SetModelContractsResponse | undefined,
      error: mutation.state.error,
      contracts: mutation.state.variables as ModelContract[] | undefined,
    }),
  }).at(-1)
  if (!latest) return SYNC_OK
  // What was said about another group's legs says nothing about these.
  const products = productsOf(group)
  if (latest.contracts?.some((contract) => !products.includes(contract.underlying))) return SYNC_OK
  if (latest.status === 'error') {
    const detail = errorDetail(latest.error)
    const status = latest.error instanceof ApiError ? latest.error.status : null
    if (status !== null && status >= 400 && status < 500) {
      return { state: 'refused', message: `Model refused: ${detail}`, detail }
    }
    return { state: 'unquoted', message: `Model quotes unavailable — ${NEIGHBOURS}`, detail }
  }
  const data = latest.data
  if (latest.status === 'success' && data) {
    if (data.detail !== null) {
      return { state: 'unquoted', message: `Model quotes not refreshed — ${NEIGHBOURS}`, detail: data.detail }
    }
    if (data.missing.length > 0) {
      const n = data.missing.length
      return {
        state: 'unquoted',
        message: `No quote for ${n} modeled contract${n === 1 ? '' : 's'} — ${NEIGHBOURS}`,
        detail: `no quote for ${data.missing.join(', ')} — priced from the neighbouring strikes' IV`,
      }
    }
  }
  return SYNC_OK
}

const NO_LEGS: readonly ModelLegState[] = []

/** The server's valuation date, off the current snapshot; null before the
 *  first one (see `valuationDateOf`). */
export function useValuationDate(): string | null {
  return valuationDateOf(useSnapshot().data?.as_of)
}

/**
 * The modeled legs a request may carry: the ones still live on the server's
 * date. `null` while there are legs but no snapshot has said what that date
 * is yet — a caller holds its model request back until then, rather than
 * send a leg that expired overnight, which the server would refuse (422)
 * together with everything else in the request. An empty model is `[]` at
 * once: there is nothing to wait for.
 *
 * Expired legs are also pruned from the store (`useModelUniverseSync`); this
 * is what keeps the requests clean in the moment before that lands — and
 * for good for an `expiredClose` leg, which the prune keeps for Commit.
 */
export function useLiveModelLegs(): readonly ModelLegState[] | null {
  const legs = useAppStore((s) => s.model.legs)
  const snapshot = useSnapshot()
  const valuationDate = valuationDateOf(snapshot.data?.as_of)
  // No market at all (the snapshot itself fails): there is no date to wait
  // for, and holding the model back would hide the server's own "no market
  // snapshot" answer behind a graph that never loads. Send it as it is.
  const noMarket = snapshot.isError && snapshot.data === undefined
  return useMemo(() => {
    if (legs.length === 0) return legs
    if (valuationDate === null) {
      if (!noMarket) return null
      // Without a date only the flag tells an expired close apart — and it
      // is for `commit_model` alone, market or not.
      const unflagged = legs.filter((leg) => leg.expiredClose !== true)
      return unflagged.length === legs.length ? legs : unflagged
    }
    const live = legs.filter((leg) => isLiveModelLeg(leg, valuationDate))
    return live.length === legs.length ? legs : live
  }, [legs, valuationDate, noMarket])
}

/** How long the modeled-contract set must hold still before it is sent:
 *  typing `-10` into a cell is three keystrokes, not three refreshes. */
export const MODEL_SYNC_DEBOUNCE_MS = 300

/**
 * Retires persisted risk-graph dates the server can no longer draw: an
 * `expiry:<date>` spec (or a what-if date) before the server's New York date
 * — an expiration that has settled since the list was saved, which the
 * engine drops with a warning. Runs as soon as the first snapshot states
 * that date, i.e. at launch, and again whenever a session left open rolls
 * over. Mounted once, by `App`.
 */
export function useGraphDatePrune(): void {
  const pruneExpiredGraphDates = useAppStore((s) => s.pruneExpiredGraphDates)
  const today = newYorkDateOf(useSnapshot().data?.as_of)
  const travelling = useTravelling()
  // Live only: a date that is "in the past" of a travelled-to day is not
  // expired, and persisted choices are never dropped for a date being viewed.
  useEffect(() => {
    if (today !== null && !travelling) pruneExpiredGraphDates(today)
  }, [today, travelling, pruneExpiredGraphDates])
}

/**
 * Keeps the server's extra quote universe equal to the modeled contracts:
 * sends the distinct set whenever it changes (debounced), and again after
 * every `app_ready`/`trades_changed` — a rebuilt runtime starts with no
 * extras. Mounted once, by `App`. A no-op in mock mode, where every contract
 * is priced anyway. Only the *set* matters: changing a quantity re-sends
 * nothing. It is also what retires expired legs from the store (see below),
 * since it is the one model hook that is always mounted.
 */
export function useModelUniverseSync(): void {
  const client = useQueryClient()
  const pruneExpiredModel = useAppStore((s) => s.pruneExpiredModel)
  const travelling = useTravelling()
  const epoch = useBookEpoch((s) => s.epoch)
  const group = useGroup()
  const ready = useGroupReady()
  const { mutate } = useSetModelContracts()
  const valuationDate = useValuationDate()

  // A modeled leg that has expired since it was typed — yesterday's 0DTE,
  // persisted in `wingspan.ui` — would make the server refuse every graph,
  // what-if and portfolio request that carries it. Drop it from the store as
  // soon as the server's own date says it has expired: at launch, and again
  // when a session left open overnight rolls over (or the demo is left).
  useEffect(() => {
    // Only live: at a past date every leg "expired" later than that date is
    // still real, and nothing the trader typed is deleted for a date they
    // are merely looking at.
    if (valuationDate !== null && !travelling) pruneExpiredModel(valuationDate)
  }, [valuationDate, travelling, pruneExpiredModel])

  // Until that prune has landed, never send an expired contract: the server
  // would refuse the whole set, leaving the live ones unregistered too.
  const live = useLiveModelLegs()
  const legs = live ?? NO_LEGS
  const key = modelContractsKey(legs)
  // What the server holds as far as this session knows: '' (nothing) to
  // start, so an empty model at launch sends nothing at all.
  const sent = useRef<{ key: string; epoch: number; group: string }>({ key: '', epoch, group })
  const latestLegs = useRef(legs)
  useEffect(() => {
    latestLegs.current = legs
  })

  useEffect(() => {
    if (isMockActive()) return undefined
    // Nothing is sent before the first snapshot: without the server's date
    // an expired leg cannot be told from a live one — and with no snapshot
    // there is no graph for the quotes to improve yet anyway.
    if (live === null || !ready) return undefined
    const previous = sent.current
    // A switch of group clears the server's extras, like a rebuild.
    const rebuilt = previous.epoch !== epoch || previous.group !== group
    // A rebuilt runtime has no extras: an empty model needs nothing sent.
    if (key === previous.key && !rebuilt) return undefined
    if (key === '' && rebuilt) {
      sent.current = { key, epoch, group }
      return undefined
    }
    const send = (): void => {
      // A switch in flight decides whose contracts these are: wait for it. A
      // finished one re-runs this effect; a refused one falls through here.
      if (client.isMutating({ mutationKey: SET_UNDERLYING }) > 0) {
        timer = setTimeout(send, MODEL_SYNC_DEBOUNCE_MS)
        return
      }
      sent.current = { key, epoch, group }
      mutate(modelContracts(latestLegs.current))
    }
    let timer = setTimeout(send, MODEL_SYNC_DEBOUNCE_MS)
    return () => clearTimeout(timer)
  }, [key, epoch, group, ready, mutate, live, client])
}

/* ---------- the trade source (sheet / CSV) ---------- */

/**
 * Everything the book feeds, refetched after the source changed, then any
 * selection or expansion pointing at a trade the new book does not have is
 * dropped. Called by `adoptNewSource` after it sets its own query data.
 */
export async function adoptBook(client: QueryClient): Promise<void> {
  await Promise.all([
    ...TRADE_DEPENDENT_KEYS.map((queryKey) => client.invalidateQueries({ queryKey })),
    client.invalidateQueries({ queryKey: queryKeys.config }),
    // The account menu's active row follows the book.
    client.invalidateQueries({ queryKey: queryKeys.accounts }),
  ])
  // Fetched, not read from cache: the import dialog can be the only thing
  // mounted, and an inactive query is invalidated without being refetched.
  //
  // **A book that cannot be priced is still adopted.** `trades` answers 503
  // until some market source works, which is the ordinary state of a fresh
  // install — and letting that throw here would reject this promise, flip the
  // caller's mutation to `error`, and leave "Load & analyze" reporting a
  // market-data failure for a source it had already loaded. The new trade
  // list is only needed to prune stale selections and expansions, so without
  // it nothing is pruned and everything else stands.
  const group = useAppStore.getState().group
  const open = await client
    .fetchQuery({ queryKey: queryKeys.trades(group), queryFn: fetchTrades })
    .catch(() => null)
  // Another group's list (a switch in between) says nothing about this one's
  // selection.
  if (open === null || (open.underlying ?? group) !== useAppStore.getState().group) return
  const openIds = open.trades.map((trade) => trade.id)
  useAppStore.getState().pruneSelection(openIds)
  // Closed trades are only cached once that tab has been opened; without them
  // an expanded closed row cannot be told from a stale one, so leave it be.
  const closed = client.getQueryData<ClosedTradesResponse>(queryKeys.closed(group))
  if (closed) {
    useAppStore.getState().pruneExpanded([...openIds, ...closed.trades.map((t) => t.id)])
  }
}

/**
 * Everything the book feeds, refetched after the source changed, then any
 * selection or expansion pointing at a trade the new book does not have is
 * dropped.
 */
export async function adoptNewSource(client: QueryClient, source: TradeSourceResponse): Promise<void> {
  client.setQueryData(queryKeys.tradeSource, source)
  await adoptBook(client)
}

/** `trade_source` — what is loaded and how it got here. */
export function useTradeSource(): UseQueryResult<TradeSourceResponse> {
  return useQuery({
    queryKey: queryKeys.tradeSource,
    queryFn: () => call<TradeSourceResponse>('trade_source'),
  })
}

/** `probe_trade_source` — the dialog's summary. Persists nothing. */
export function useProbeTradeSource(): UseMutationResult<TradeSourceProbe, Error, TradeSourceRequest> {
  return useMutation({
    mutationFn: (source: TradeSourceRequest) =>
      call<TradeSourceProbe>('probe_trade_source', { request: { source } }),
    // A probe changes nothing, so nothing is invalidated.
  })
}

/** `set_trade_source` — commit to a sheet or a CSV: fetched (or read),
 *  cached and remembered, and applied like a restart. */
export function useSetTradeSource(): UseMutationResult<TradeSourceResponse, Error, TradeSourceRequest> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (source: TradeSourceRequest) =>
      call<TradeSourceResponse>('set_trade_source', { request: { source } }),
    onSuccess: (data) => adoptNewSource(client, data),
  })
}

/* ---------- accounts and commit (0.6.0) ---------- */

/** `accounts` — the account menu's rows. Never fails server-side; a failed
 *  transport simply leaves the menu on whatever `trade_source` says. */
export function useAccounts(): UseQueryResult<AccountsResponse> {
  return useQuery({
    queryKey: queryKeys.accounts,
    queryFn: () => call<AccountsResponse>('accounts'),
  })
}

/**
 * Is the active account one Commit may write to? True exactly for a model
 * account, read from `trade_source.account` (so it is right before the
 * `accounts` list has loaded). False for live, import, demo and empty — and
 * while `trade_source` has not answered, which `known` tells apart.
 */
export function useActiveAccount(): {
  account: TradeSourceAccount | null
  writable: boolean
  isLoading: boolean
  /** `trade_source` has answered, so `writable: false` is a fact. */
  known: boolean
} {
  const source = useTradeSource()
  const account = source.data?.account ?? null
  return {
    account,
    writable: account?.writable === true,
    isLoading: source.isLoading,
    known: source.data !== undefined,
  }
}

/** `select_account` — switch to an account by id; adopted like `set_trade_source`. */
export function useSelectAccount(): UseMutationResult<TradeSourceResponse, Error, string> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      call<TradeSourceResponse>('select_account', { request: { id } satisfies SelectAccountRequest }),
    onSuccess: (data) => adoptNewSource(client, data),
  })
}

/** `create_account` — a new model account; selected at once unless `select: false`. */
export function useCreateAccount(): UseMutationResult<
  CreateAccountResponse,
  Error,
  CreateAccountRequest
> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (request: CreateAccountRequest) =>
      call<CreateAccountResponse>('create_account', { request }),
    onSuccess: async (data) => {
      if (data.trade_source !== null) await adoptNewSource(client, data.trade_source)
      else await client.invalidateQueries({ queryKey: queryKeys.accounts })
    },
  })
}

/** `update_account` — rename or change fees. Registry only: no book reload. */
export function useUpdateAccount(): UseMutationResult<Account, Error, UpdateAccountRequest> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (request: UpdateAccountRequest) => call<Account>('update_account', { request }),
    onSuccess: () => client.invalidateQueries({ queryKey: queryKeys.accounts }),
  })
}

/**
 * `delete_account` — removes a model account: its CSV, its `.bak` and its
 * registry entry. Adopted exactly like Clear (`adoptNewSource`, which also
 * refreshes the account menu): deleting the active account leaves the book
 * on whatever Clear would — config, the demo book or nothing — and the
 * selection and expansions pointing into it are pruned. Deleting another
 * account changes no book, but its `recent` entry goes, so the answer is
 * adopted all the same.
 */
export function useDeleteAccount(): UseMutationResult<DeleteAccountResponse, Error, string> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      call<DeleteAccountResponse>('delete_account', { request: { id } satisfies DeleteAccountRequest }),
    onSuccess: (data) => adoptNewSource(client, data.trade_source),
  })
}

/**
 * `commit_model` — plan and, unless `dry_run`, write the legs to the active
 * model account. A real commit reloads the book, so everything the book
 * feeds is invalidated exactly like a source change; a dry run changes
 * nothing and invalidates nothing. For the dialog's live preview prefer
 * `useCommitPreview`; use this one's `mutate` for the real commit.
 *
 * The committed legs are cleared from the model **here**, not in the caller's
 * `mutate` callback: React Query drops a `mutate`-level callback once the
 * component that called it has unmounted, and legs left behind after a write
 * that did happen would be one click away from being committed twice.
 */
export function useCommitModel(): UseMutationResult<CommitModelResponse, Error, CommitModelRequest> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (request: CommitModelRequest) =>
      call<CommitModelResponse>('commit_model', { request }),
    onSuccess: (data, request) => {
      if (request.dry_run || !data.committed) return undefined
      useAppStore.getState().clearModel()
      return adoptBook(client)
    },
  })
}

/**
 * The Commit dialog's live preview: `commit_model` with `dry_run: true`,
 * re-run whenever the request changes. Pass `null` to hold it (nothing to
 * preview yet). `dry_run` is forced on here — this hook can never write.
 */
export function useCommitPreview(
  request: Omit<CommitModelRequest, 'dry_run'> | null,
): UseQueryResult<CommitModelResponse> {
  return useQuery({
    queryKey: ['commit-preview', request] as const,
    queryFn: () =>
      call<CommitModelResponse>('commit_model', { request: { ...request, dry_run: true } }),
    enabled: request !== null,
    retry: false,
    gcTime: 0,
    staleTime: 0,
  })
}

/**
 * `clear_trade_source` — Clear. It stops displaying the trades: the chosen
 * sheet or CSV is forgotten and the book falls back to config, the demo
 * book, or nothing. **No file of the user's is read, moved or deleted.**
 */
export function useClearTradeSource(): UseMutationResult<TradeSourceResponse, Error, void> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () => call<TradeSourceResponse>('clear_trade_source'),
    onSuccess: (data) => adoptNewSource(client, data),
  })
}

/**
 * The OS CSV file chooser (Tauri only). `null` = the user cancelled.
 *
 * The outcome is parked in `usePickedFile` from *mutation-level* callbacks,
 * never handed back through `mutate(vars, { onSuccess })`: the chooser can
 * outlive the dialog that opened it. See `lib/pickedFile.ts`.
 */
export function usePickCsvFile(): UseMutationResult<PickedCsv | null, Error, void> {
  return useMutation({
    mutationFn: () => call<PickedCsv | null>('pick_csv_file'),
    onSuccess: (picked) => {
      if (picked !== null) usePickedFile.getState().receive({ kind: 'file', path: picked.path })
    },
    onError: (error) => {
      usePickedFile.getState().receive({ kind: 'error', detail: errorDetail(error) })
    },
  })
}

/** `open_sheet` (desktop only) — opens the real sheet URL in the browser. */
export function useOpenSheet(): UseMutationResult<null, Error, void> {
  return useMutation({
    mutationFn: () => call<null>('open_sheet'),
  })
}

export function useReload(): UseMutationResult<ReloadResponse, Error, void> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () => call<ReloadResponse>('reload'),
    onSuccess: () => {
      void client.invalidateQueries()
    },
  })
}

/* ---------- Settings & diagnostics (desktop only) ---------- */

/**
 * `settings_read` — the current `wingspan.toml` values plus the read-only
 * paths and the Schwab token permission check. Desktop only: there is no
 * HTTP route, so the query is disabled outside Tauri and `SettingsCard`
 * renders a read-only note there instead.
 */
export function useSettings(): UseQueryResult<SettingsRead> {
  return useQuery({
    queryKey: queryKeys.settings,
    queryFn: () => call<SettingsRead>('settings_read'),
    enabled: isTauri(),
  })
}

/**
 * `settings_update` — a typed, partial patch; only the changed groups/fields
 * are sent so a comment or a field this form doesn't know about survives.
 * Writing settings rebuilds the whole runtime on the Rust side (root, market
 * data, pricing can all change), so every trade-dependent key is invalidated
 * alongside `settings` and `config`.
 */
export function useUpdateSettings(): UseMutationResult<SettingsUpdateResponse, Error, SettingsPatch> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (request: SettingsPatch) =>
      call<SettingsUpdateResponse>('settings_update', { request }),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: queryKeys.settings })
      void client.invalidateQueries({ queryKey: queryKeys.config })
      for (const queryKey of TRADE_DEPENDENT_KEYS) void client.invalidateQueries({ queryKey })
    },
  })
}

/**
 * `diagnostics` — the checklist `wingspan-cli doctor` also renders. `probe`
 * re-runs the live checks (Schwab reachability, yfinance) rather than only
 * the cheap static ones; `staleTime: 0` so "Run checks" always re-queries
 * instead of reusing a stale probe.
 */
export function useDiagnostics(probe: boolean, enabled: boolean): UseQueryResult<DiagnosticsResponse> {
  return useQuery({
    queryKey: ['diagnostics', probe] as const,
    queryFn: () => call<DiagnosticsResponse>('diagnostics', { request: { probe } }),
    enabled: enabled && isTauri(),
    staleTime: 0,
  })
}

/** `probe_python` — never blocks Save; the card renders `{ok, detail}` as a
 *  pass/warn line next to the interpreter path. */
export function useProbePython(): UseMutationResult<PythonProbe, Error, void> {
  return useMutation({
    mutationFn: () => call<PythonProbe>('probe_python'),
  })
}

/**
 * The four path pickers: each opens a Rust-side dialog, and — unlike
 * `pick_csv_file` — the chosen path is already confirmed, persisted **and
 * applied** by the time the command returns, so a non-null result invalidates
 * `settings` and `config` rather than being probed first. `applied: false`
 * means the file was written but this session was not rebuilt on it; the card
 * shows `detail` beside the control rather than pretending it took.
 */
function usePathPicker(
  command: 'pick_python' | 'pick_env_file' | 'pick_token_file' | 'pick_tastytrade_env_file',
) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () => call<PickedPath | null>(command),
    onSuccess: (picked) => {
      if (picked === null) return
      void client.invalidateQueries({ queryKey: queryKeys.settings })
      void client.invalidateQueries({ queryKey: queryKeys.config })
    },
  })
}

export function usePickPython(): UseMutationResult<PickedPath | null, Error, void> {
  return usePathPicker('pick_python')
}

export function usePickEnvFile(): UseMutationResult<PickedPath | null, Error, void> {
  return usePathPicker('pick_env_file')
}

export function usePickTokenFile(): UseMutationResult<PickedPath | null, Error, void> {
  return usePathPicker('pick_token_file')
}

export function usePickTastytradeEnvFile(): UseMutationResult<PickedPath | null, Error, void> {
  return usePathPicker('pick_tastytrade_env_file')
}

/** `load_demo` / `leave_demo` rebuild the runtime with the demo book (or back
 *  out of it), so they adopt the new source exactly like committing a sheet
 *  or CSV does — see docs/IPC.md §load_demo. */
export function useLoadDemo(): UseMutationResult<TradeSourceResponse, Error, void> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () => call<TradeSourceResponse>('load_demo'),
    onSuccess: (data) => adoptNewSource(client, data),
  })
}

export function useLeaveDemo(): UseMutationResult<TradeSourceResponse, Error, void> {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () => call<TradeSourceResponse>('leave_demo'),
    onSuccess: (data) => adoptNewSource(client, data),
  })
}

export function useRevealFolder(): UseMutationResult<null, Error, string> {
  return useMutation({
    mutationFn: (path: string) => call<null>('reveal_folder', { request: { path } }),
  })
}

export function useOpenLogFolder(): UseMutationResult<null, Error, void> {
  return useMutation({ mutationFn: () => call<null>('open_log_folder') })
}

export function useOpenConfigFile(): UseMutationResult<null, Error, void> {
  return useMutation({ mutationFn: () => call<null>('open_config_file') })
}
