/** Minimal builders for API shapes, so tests state only what they care about. */

import type { TimeTravel, ExpiredLeg, Greeks, Leg, OptionContract, Trade } from '../api/types'

export function makeGreeks(partial: Partial<Greeks> = {}): Greeks {
  return { delta: 0, gamma: 0, theta: 0, vega: 0, ...partial }
}

function makeContract(partial: Partial<OptionContract> = {}): OptionContract {
  const base: OptionContract = {
    underlying: 'SPX',
    root: 'SPX',
    expiry: '2027-02-19',
    settlement: 'am',
    strike: 7325,
    right: 'put',
    multiplier: 100,
    osi: 'SPX   270219P07325000',
    tos_code: 'SPX270219P7325',
  }
  return { ...base, ...partial }
}

export function makeLeg(partial: Partial<Leg> = {}): Leg {
  return {
    contract: makeContract(partial.contract),
    qty: 1,
    avg_cost: 22.1,
    mark: 23.5,
    bid: 23.2,
    ask: 23.8,
    iv: 0.17,
    greeks: makeGreeks({ delta: -0.4, gamma: 0.0003, theta: -0.5, vega: 0.9 }),
    dte: 172,
    quote_as_of: '2026-08-31T14:30:00Z',
    quote_source: 'yfinance',
    ...partial,
  }
}

/** A held contract past its expiry, as `Trade.expired_legs` lists it. */
export function makeExpiredLeg(partial: Partial<ExpiredLeg> = {}): ExpiredLeg {
  return {
    contract: makeContract(partial.contract),
    qty: 1,
    avg_cost: 22.1,
    settlement: 0,
    ...partial,
  }
}

export function makeTrade(partial: Partial<Trade> = {}): Trade {
  return {
    // A made-up position, unrelated to the mock book or any real one.
    id: 'fixture-fly-2026-07-14',
    name: 'Fixture Fly',
    status: 'open',
    opened_on: '2026-07-14',
    closed_on: null,
    dit: 48,
    dte: 172,
    structure: '2x BF 7325/7075/6825 PUT FEB27',
    cost: 4420,
    value: 5100,
    pnl_open: 680,
    pnl_total: 247,
    pnl_pct: 5.6,
    realized: -190,
    fees: 4.62,
    greeks: makeGreeks({ delta: -1.2, gamma: 0.003, theta: 55, vega: -320 }),
    weighted_vega: -812.4,
    staleness_secs: 12,
    staleness_partial: false,
    warnings: [],
    legs: [makeLeg()],
    expired_legs: [],
    quarantined: [],
    ...partial,
  }
}

/** A live, available `TimeTravel` at 2026-08-31 12:00 New York (the demo's clock). */
export function makeTimeTravel(partial: Partial<TimeTravel> = {}): TimeTravel {
  return {
    available: true,
    reason: null,
    provider: 'fixture',
    live: true,
    at: '2026-08-31T16:00:00Z',
    present: '2026-08-31T16:00:00Z',
    date: '2026-08-31',
    earliest: '2025-08-30',
    session: { open: '2026-08-31T13:30:00Z', close: '2026-08-31T20:00:00Z' },
    steps: {
      minus_1d: '2026-08-28T16:00:00Z',
      minus_1h: '2026-08-31T15:00:00Z',
      minus_15m: '2026-08-31T15:45:00Z',
      plus_15m: null,
      plus_1h: null,
      plus_1d: null,
    },
    timezone: 'America/New_York',
    ...partial,
  }
}
