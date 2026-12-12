import { beforeEach, describe, expect, it } from 'vitest'
import { MockProblem, mockRequest, resetMockTradeSource } from './mock'
import type {
  AccountsResponse,
  CommitModelRequest,
  CommitModelResponse,
  CreateAccountResponse,
  ModelContract,
  TradeSourceResponse,
} from './types'

const json = (method: string, body?: unknown): RequestInit => ({ method, body: JSON.stringify(body ?? {}) })

const put = (kind: 'sheet' | 'csv'): TradeSourceResponse =>
  mockRequest('/trades/source', {
    method: 'PUT',
    body: JSON.stringify({
      source: kind === 'sheet'
        ? { kind, url: 'docs.google.com/spreadsheets/d/x' }
        : { kind, path: '/home/t/legs.csv' },
    }),
  }) as TradeSourceResponse

const create = (name: string, extra: object = {}): CreateAccountResponse =>
  mockRequest('/accounts', json('POST', { name, ...extra })) as CreateAccountResponse

const accounts = (): AccountsResponse => mockRequest('/accounts') as AccountsResponse

const contract = (strike: number): ModelContract => ({
  underlying: 'SPX',
  root: 'SPXW',
  expiry: '2026-10-16',
  settlement: 'pm',
  strike,
  right: 'put',
  multiplier: 100,
})

const commit = (req: Partial<CommitModelRequest>): CommitModelResponse =>
  mockRequest('/model/commit', json('POST', {
    legs: [{ contract: contract(7500), qty: 2, price: 10 }],
    trade_ids: [],
    new_trade_name: 'Fly',
    dry_run: false,
    ...req,
  })) as CommitModelResponse

function slugOf(fn: () => unknown): string | undefined {
  try {
    fn()
  } catch (e) {
    return (e as MockProblem).problem?.type?.split('/').pop()
  }
  return undefined
}

beforeEach(() => resetMockTradeSource())

describe('mock accounts', () => {
  it('lists nothing active under the demo book', () => {
    const r = accounts()
    expect(r.active_id).toBeNull()
    expect(r.default_fees).toEqual({ fee_per_contract: 1.26, fee_per_contract_xsp: 0.7 })
  })

  it('creates and selects a model account; trade_source names it', () => {
    const r = create('Iron Fly Lab', { fee_per_contract: 0.5 })
    expect(r.account.id).toBe('iron-fly-lab')
    expect(r.account.fees).toEqual({ fee_per_contract: 0.5, fee_per_contract_xsp: 0.7 })
    expect(r.trade_source?.account).toEqual({
      id: 'iron-fly-lab',
      name: 'Iron Fly Lab',
      kind: 'model',
      writable: true,
    })
    expect(r.trade_source?.kind).toBe('csv')
    expect(accounts().active_id).toBe('iron-fly-lab')
  })

  it('keeps the live sheet listed while a model account is active', () => {
    put('sheet')
    create('Lab')
    const kinds = accounts().accounts.map((a) => a.kind)
    expect(kinds).toEqual(['live', 'model'])
    const back = mockRequest('/accounts/active', json('PUT', { id: accounts().accounts[0]?.id })) as TradeSourceResponse
    expect(back.account?.kind).toBe('live')
    expect(back.account?.writable).toBe(false)
  })

  it('refuses duplicate, unusable names and out-of-range fees', () => {
    create('Lab')
    expect(slugOf(() => create('lab'))).toBe('invalid-account-name')
    expect(slugOf(() => create('***'))).toBe('invalid-account-name')
    expect(slugOf(() => create('Other', { fee_per_contract: 101 }))).toBe('out-of-range')
    expect(slugOf(() => create('Other', { fee_per_contract: 1.234 }))).toBe('out-of-range')
  })

  it('updates fees and refuses non-model or unknown ids', () => {
    create('Lab')
    const row = mockRequest('/accounts', json('PATCH', { id: 'lab', fee_per_contract_xsp: 0.5 })) as { fees: { fee_per_contract_xsp: number } }
    expect(row.fees.fee_per_contract_xsp).toBe(0.5)
    expect(slugOf(() => mockRequest('/accounts', json('PATCH', { id: 'nope' })))).toBe('not-found')
    put('sheet')
    const live = accounts().accounts.find((a) => a.kind === 'live')
    expect(slugOf(() => mockRequest('/accounts', json('PATCH', { id: live?.id })))).toBe('account-read-only')
  })
})

describe('mock commit_model', () => {
  it('is refused on the live sheet, dry run included', () => {
    put('sheet')
    expect(slugOf(() => commit({ dry_run: true }))).toBe('account-read-only')
    expect(slugOf(() => commit({}))).toBe('account-read-only')
  })

  it('is refused on an imported CSV and the demo book', () => {
    expect(slugOf(() => commit({}))).toBe('account-read-only')
    put('csv')
    expect(slugOf(() => commit({}))).toBe('account-read-only')
  })

  it('a dry run plans and writes nothing', () => {
    create('Lab')
    const plan = commit({ dry_run: true })
    expect(plan.committed).toBe(false)
    expect(plan.rows_added).toBe(1)
    expect(plan.fees).toBe(2.52)
    expect(plan.net_cash).toBe(-(2 * 10 * 100) - 2.52)
    expect(plan.trade).toMatchObject({ name: 'Fly', new: true })
    expect((mockRequest('/trades/source') as TradeSourceResponse).open_trades).toBe(0)
  })

  it('opens a trade, then closes it against trade_ids, FIFO with a split', () => {
    create('Lab')
    const opened = commit({})
    expect(opened.committed).toBe(true)
    expect(opened.trades_open).toBe(1)
    const id = opened.trade?.id ?? ''
    expect((mockRequest('/trades/source') as TradeSourceResponse).open_trades).toBe(1)

    // Sell 1 of the 2 long: a partial close, a split row, no new trade.
    const partial = commit({
      legs: [{ contract: contract(7500), qty: -1, price: 12 }],
      trade_ids: [id],
      new_trade_name: null,
    })
    expect(partial).toMatchObject({ rows_closed: 1, rows_split: 1, rows_added: 0, trade: null })
    expect(partial.lines[0]).toMatchObject({ action: 'close', side: 'sell', qty: 1 })
    expect(partial.net_cash).toBe(1 * 12 * 100 - 1.26)
    expect(partial.trades_open).toBe(1)

    const rest = commit({
      legs: [{ contract: contract(7500), qty: -1, price: 12 }],
      trade_ids: [id],
      new_trade_name: null,
    })
    expect(rest.trades_open).toBe(0)
    expect(rest.trades_closed).toBe(1)
  })

  it('requires a name when quantity opens and no single trade is named', () => {
    create('Lab')
    expect(slugOf(() => commit({ new_trade_name: null }))).toBe('invalid-commit')
    expect(slugOf(() => commit({ new_trade_name: 'a|b' }))).toBe('invalid-commit')
    expect(slugOf(() => commit({ new_trade_name: '=cmd' }))).toBe('invalid-commit')
    expect(slugOf(() => commit({ trade_ids: ['ghost'], new_trade_name: null }))).toBe('not-found')
  })

  it('prices at the mark when no price is given', () => {
    create('Lab')
    const plan = commit({ legs: [{ contract: contract(7500), qty: 1 }], dry_run: true })
    expect(plan.legs[0]?.price_source).toBe('mark')
    expect(plan.legs[0]?.price).toBeGreaterThan(0)
  })

  it('refuses legs that net to nothing and out-of-range prices', () => {
    create('Lab')
    expect(
      slugOf(() =>
        commit({
          legs: [
            { contract: contract(7500), qty: 1, price: 1 },
            { contract: contract(7500), qty: -1, price: 1 },
          ],
        }),
      ),
    ).toBe('invalid-commit')
    expect(slugOf(() => commit({ legs: [{ contract: contract(7500), qty: 1, price: -1 }] }))).toBe('out-of-range')
  })

  it('treats a price beside an absent one on the same contract as a conflict, as Rust does', () => {
    create('Lab')
    for (const legs of [
      [
        { contract: contract(7500), qty: -1, price: 12.35 },
        { contract: contract(7500), qty: -1 },
      ],
      [
        { contract: contract(7500), qty: -1 },
        { contract: contract(7500), qty: -1, price: 12.35 },
      ],
      [
        { contract: contract(7500), qty: -1, price: 12.35 },
        { contract: contract(7500), qty: -1, price: 12 },
      ],
    ]) {
      expect(slugOf(() => commit({ legs, dry_run: true }))).toBe('invalid-commit')
    }
    // The same price twice, or none twice, merges.
    expect(
      commit({
        legs: [
          { contract: contract(7500), qty: -1, price: 12.35 },
          { contract: contract(7500), qty: -1, price: 12.35 },
        ],
        dry_run: true,
      }).legs[0]?.qty,
    ).toBe(-2)
    expect(
      commit({
        legs: [
          { contract: contract(7500), qty: -1 },
          { contract: contract(7500), qty: -1 },
        ],
        dry_run: true,
      }).legs[0]?.price_source,
    ).toBe('mark')
  })
})
