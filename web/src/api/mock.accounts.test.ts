import { beforeEach, describe, expect, it } from 'vitest'
import { MockProblem, mockRequest, resetMockTradeSource, seedMockAccountTrade } from './mock'
import type {
  AccountsResponse,
  CommitModelRequest,
  CommitModelResponse,
  CreateAccountResponse,
  DeleteAccountResponse,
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
    // XSP defaults to the SPX fee since 0.6.1.
    expect(r.default_fees).toEqual({
      fee_per_contract: 1.26,
      fee_per_contract_xsp: 1.26,
      fee_per_contract_other: 0.65,
      fee_per_share: 0,
    })
  })

  it('creates and selects a model account; trade_source names it', () => {
    const r = create('Iron Fly Lab', { fee_per_contract: 0.5 })
    expect(r.account.id).toBe('iron-fly-lab')
    // An omitted XSP fee is the built-in default — it does not follow the
    // SPX fee given beside it.
    expect(r.account.fees).toEqual({ fee_per_contract: 0.5, fee_per_contract_xsp: 1.26, fee_per_contract_other: 0.65, fee_per_share: 0 })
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

describe('mock delete_account', () => {
  const del = (id: string): DeleteAccountResponse =>
    mockRequest(`/accounts/${encodeURIComponent(id)}`, { method: 'DELETE' }) as DeleteAccountResponse

  it('refuses a live, an imported or an unknown id exactly as update_account does', () => {
    put('csv')
    put('sheet')
    create('Lab')
    for (const row of accounts().accounts.filter((a) => a.kind !== 'model')) {
      const patch = slugOf(() => mockRequest('/accounts', json('PATCH', { id: row.id })))
      expect(patch).toBe('account-read-only')
      expect(slugOf(() => del(row.id))).toBe(patch)
    }
    expect(slugOf(() => del('nope'))).toBe('not-found')
    expect(accounts().accounts.map((a) => a.kind)).toEqual(['live', 'model', 'import'])
  })

  it('removes an inactive account and leaves the book alone', () => {
    put('sheet')
    create('Lab')
    create('Other')
    const before = mockRequest('/trades/source') as TradeSourceResponse
    const r = del('lab')
    expect(r.deleted).toEqual({ id: 'lab', name: 'Lab' })
    expect(r.trade_source.account?.id).toBe(before.account?.id)
    expect(accounts().accounts.map((a) => a.id)).not.toContain('lab')
  })

  it('deleting the active account is a Clear: no other account is switched to', () => {
    put('sheet')
    create('Other', { select: false })
    create('Lab')
    const r = del('lab')
    expect(r.trade_source.account).toBeNull()
    expect(r.trade_source.kind).toBe('demo')
    expect(accounts().active_id).toBeNull()
    expect(r.trade_source.recent.map((x) => x.label)).not.toContain('/home/trader/.local/share/com.jbolinge.wingspan/state/accounts/lab.csv')
    expect(accounts().accounts.map((a) => a.id)).toContain('other')
  })

  it('prunes the account from the recent list', () => {
    create('Lab')
    mockRequest('/trades/source', { method: 'DELETE' })
    expect((mockRequest('/trades/source') as TradeSourceResponse).recent.some((r) => r.label.endsWith('/accounts/lab.csv'))).toBe(true)
    expect(del('lab').trade_source.recent.some((r) => r.label.endsWith('/accounts/lab.csv'))).toBe(false)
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

describe('mock commit_model: expired contracts', () => {
  // MOCK_TODAY is 2026-08-31 and spot 7750: an August put at 7800 settled 50
  // in the money, one at 7000 worthless.
  const expired = (strike: number): ModelContract => ({ ...contract(strike), expiry: '2026-08-21' })

  const seed = () => {
    create('Lab')
    seedMockAccountTrade('lab', {
      id: 'aug-2026-08-01',
      name: 'Aug',
      legs: [
        { contract: expired(7800), qty: -1 },
        { contract: expired(7000), qty: 2 },
      ],
    })
  }

  it('closes at the settlement value with no fee when no price is given', () => {
    seed()
    const plan = commit({
      legs: [
        { contract: expired(7800), qty: 1 },
        { contract: expired(7000), qty: -2 },
      ],
      trade_ids: ['aug-2026-08-01'],
      new_trade_name: null,
      dry_run: true,
    })
    expect(plan.legs.map((l) => [l.contract.strike, l.price, l.price_source])).toEqual([
      [7800, 50, 'settlement'],
      [7000, 0, 'settlement'],
    ])
    expect(plan.fees).toBe(0)
    expect(plan.lines.every((l) => l.action === 'close' && l.fees === 0)).toBe(true)
    expect(plan.rows_added).toBe(0)
    expect(plan.trade).toBeNull()
  })

  it('takes a given price, still with no fee', () => {
    seed()
    const plan = commit({
      legs: [{ contract: expired(7800), qty: 1, price: 49.5 }],
      trade_ids: ['aug-2026-08-01'],
      new_trade_name: null,
      dry_run: true,
    })
    expect(plan.legs[0]).toMatchObject({ price: 49.5, price_source: 'given' })
    expect(plan.fees).toBe(0)
  })

  it('refuses any quantity that would open, naming the contract and its expiry', () => {
    seed()
    let detail = ''
    try {
      commit({
        legs: [{ contract: expired(7800), qty: 2 }],
        trade_ids: ['aug-2026-08-01'],
        new_trade_name: 'More',
        dry_run: true,
      })
    } catch (e) {
      detail = (e as MockProblem).problem.detail ?? ''
      expect((e as MockProblem).problem.type).toMatch(/invalid-commit$/)
    }
    expect(detail).toMatch(/SPXW260821P7800/)
    expect(detail).toMatch(/2026-08-21/)
  })

  it('leaves a contract settling today, and live legs beside an expired one, as before', () => {
    seed()
    const plan = commit({
      legs: [
        { contract: { ...contract(7500), expiry: '2026-08-31' }, qty: 1 },
        { contract: expired(7800), qty: 1 },
      ],
      trade_ids: ['aug-2026-08-01'],
      new_trade_name: 'Today',
      dry_run: true,
    })
    const today = plan.legs.find((l) => l.contract.expiry === '2026-08-31')
    expect(today?.price_source).toBe('mark')
    expect(plan.lines.find((l) => l.action === 'open')?.fees).toBe(1.26)
    expect(plan.lines.find((l) => l.action === 'close')?.fees).toBe(0)
  })
})
