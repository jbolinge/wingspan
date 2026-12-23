# Wingspan IPC contract (frozen)

The desktop app talks to its backend over Tauri's `invoke` — commands, not
routes. What follows is the frozen contract: every command and the DTO it
answers with. Money fields are JSON numbers serialized from `Decimal`;
vols/greeks are floats. Timestamps are RFC 3339 UTC unless noted. Change a
shape only by editing this file first.

Three things about the transport itself, before the commands:

- **Every payload travels as one `request` argument.** Tauri turns
  camelCase JS keys into snake_case Rust parameters, but `web/src/api/
  types.ts` is *already* snake_case (`trade_ids`, `vol_shift_by_expiry`), so
  spreading a body's fields across separate command parameters fails at
  runtime rather than at compile time. `invoke('portfolio', { request: {
  ids } })`, never `invoke('portfolio', { ids })`.
- **`risk_graph` takes a second top-level argument, `seq`.** It is
  deliberately *not* a field of the request DTO: `queryKeys.riskGraph
  (request)` is `['risk-graph', request]`, and a per-call sequence number
  folded into the request would make every drag of the risk-graph slider a
  fresh TanStack Query cache key. `seq` never appears in a contract dump
  (`wingspan-cli dump-contract`) because it is not part of any DTO.
- This contract is shared by `wingspan-devserver` (the dev-only HTTP front
  end Playwright drives) and the desktop app — the appendix at the bottom
  maps each command to the route it corresponds to there. The devserver is
  never shipped.

## Read commands

### `health`
No request body.
`{ "status": "ok", "version": "0.2.4", "ready": true }`

`ready` is `false` until boot has published an `AppState`. This is the one
command that answers *while* the app is still starting up — every other one
pends until boot publishes (see "The pending-boot `AppSlot`" in
`docs/ARCHITECTURE.md`). The SPA does not poll it: readiness reaches the
window as the `app_ready`/`app_error` events, with the pending `trades` query
covering the wait.

### `market_snapshot`
No request body.
```jsonc
{
  "as_of": "2026-08-31T14:30:02Z",    // when the ladder ran — a refresh time, not a data age
  "data_as_of": "2026-08-31T14:29:58Z", // oldest timestamp behind it (spot + every quote)
  "spot_source": "schwab",            // "thetadata" | "schwab" | "tastytrade" | "yfinance" | "cache" | "statement" | "fixture" ("thetadata" since 0.8.0)
  "option_source": "yfinance",
  "degraded": ["Schwab: token file missing", "yfinance quotes are ~15 min delayed"],
  "spot": { "symbol": "SPX", "last": 6501.25, "change": -12.5, "as_of": "..." },
  "product_spots": [ { "symbol": "XSP", "last": 650.14, "change": -1.25, "as_of": "..." } ], // additive since 0.9.0
  "quote_count": 14,
  "market_open": true,
  "historical": false,                // additive since 0.7.0
  "greeks_mode": "computed"           // additive since 0.8.0: "computed" | "thetadata"
}
```
`quote_count` counts every quote in the snapshot: the book's contracts and
any the Model tab registered with `set_model_contracts`.

`spot` is the active underlying's ([`underlyings`](#underlyings)).
`product_spots` (additive since 0.9.0) is always present: the own levels of
the active index's proxied products — XSP under SPX — when a provider gave
one, else `[]`.

While SPX is active, `degraded` says when XSP is not on its own quotes:

| when | sentence |
|---|---|
| no XSP contract has a quote of its own | `XSP priced from SPX (no XSP quotes from <provider>)` |
| some have none | `<n> of <m> XSP contracts priced from SPXW ÷ 10 (no XSP quote from <provider>)` |
| the XSP level is missing | `XSP level taken as SPX ÷ 10 (no XSP level from <provider>)` |

and for a stock on a Theta Data plan without real-time prices, `AAPL price is
15 minutes delayed (your Theta Data stock plan)`.

`historical` (additive since 0.7.0) is `true` while the app is looking at a
past instant (`set_time_travel`): the snapshot is the history provider's
market at that instant, `as_of` **is** that instant, and its age against the
wall clock means nothing — the SPA's provider pill reads `HISTORY · <source>`
and never STALE/DELAYED/OFFLINE on that account. An older server sends no
field; read it as `false`.

`greeks_mode` (additive since 0.8.0) echoes `[thetadata] greeks` as the app is
running it: `"thetadata"` only when `[thetadata]` is enabled **and** the
setting says so, else `"computed"` — always `"computed"` in the demo, which
has no Theta Data client. It is what the SPA's greeks indicator reads for its
"Greeks: Theta Data" wording; whether a *particular* number is Theta Data's
is `greeks_source` on the object that carries it (below), never this field.
An older server sends none; read it as `"computed"`.

### `underlyings`
Additive since 0.9.0. No request body. The app shows **one underlying at a
time**; this says which, and what else the book holds. →
```jsonc
{
  "active": "SPX",                      // the active group
  "products": ["SPX", "XSP"],           // what it lists, base first; ["AAPL"] for a stock
  "note": null,                         // one sentence for a stock (below); null for an index
  "underlyings": [                      // every group of the WHOLE book: SPX first, then alphabetical
    { "symbol": "SPX",  "open_trades": 3, "closed_trades": 1 },
    { "symbol": "ACME", "open_trades": 1, "closed_trades": 0 }
  ],
  "recent": ["AAPL", "MSFT"]            // groups other than SPX switched to, newest first, at most ten
}
```
A **group** is an underlying and what is priced with it: SPX and XSP are one
group, `SPX`; every other symbol is its own. SPX and the active group are
always in `underlyings`, with zero counts when the book holds nothing on
them. `note` is, with the symbol in place: "ACME options are American-style.
Wingspan prices them as European, so early exercise and dividends are only
approximated; an expired leg is settled in cash at its intrinsic value, and
assignment into stock is not modeled."

Reads the book alone, so it answers with no market at all — never 503.

What is about the active group, and what about the whole book:

| the active group only | the whole book |
|---|---|
| `market_snapshot`, `trades`, `trades_closed` and their totals, `portfolio`, `risk_graph`, `what_if`, `chain_expirations`, `option_chain`, `set_model_contracts`, `model_orders`, `underlying_stats`, the legs and units a `commit_model` takes | `trade_source`, `reload` and `probe_trade_source` counts, `reconciliation`, `warnings` and `warning_count`, `accounts`, the file `commit_model` writes |

A trade id of another group in `portfolio`, `risk_graph` or `what_if` is 404
`not-found`: `trade "x" is on AAPL; switch to AAPL to see it`.

### `set_underlying`
Additive since 0.9.0. `{ "request": { "symbol": "aapl" } }` → the
[`underlyings`](#underlyings) answer after the switch. The symbol is trimmed
and upper-cased; a product or a root names its group (`XSP` and `SPXW` are
SPX). The group already active is a success that changes nothing.

The new market is fetched **before** anything changes: live, the snapshot this
session last had of that group, else a fetch through the `spot_sources` /
`option_sources` ladders, else — when no provider answers — that group's
last snapshot on disk, labelled `cache` with its age; while travelling, a fetch from the history provider
at the same instant, which does not move. Then the book, the market and the
symbol change together, the registered model contracts are cleared, and
`trades_changed { "reason": "underlying" }` is emitted, followed by
`snapshot`. Live, a refresh is requested as well.

The symbol is remembered in `<state_dir>/underlying.json` for the next start
(not by the demo book, nor by `wingspan-cli`).

A refusal leaves the book, the market and the remembered symbol as they were:

| status | slug | when |
|---|---|---|
| 400 | `bad-request` | not a symbol, or one whose options Wingspan does not support ("VIX options are not supported: …") |
| 422 | `underlying-unavailable` | live, no provider priced it, and there is no snapshot of it on disk — which is what a mistyped symbol looks like: `No price for ZZZZ: <every provider's sentence, joined with "; ">` |
| 422 | `no-history` | travelling, and the history provider could not serve it: `Option data is not available for ZZZZ at <instant>: <reasons>` |

### `underlying_stats`
Additive since 0.10.0. What the Model tab's underlying row shows beside the
price: the day's range, and a 30-day at-the-money implied vol.
`{ "request": { "underlying": "XSP" } }`, both optional as for
`chain_expirations`: the active underlying or a product of it. →
```jsonc
{
  "underlying": "AAPL",
  "as_of": "2026-12-23T15:04:00Z",      // the market snapshot's
  "open": 344.1, "high": 346.0, "low": 342.8,
  "session": "2026-12-23",              // the New York date of the range; these four are null together
  "iv": 0.274,                          // OUR ATM vol at iv_days; null when there is none
  "iv_days": 30,                        // always 30
  "iv_expiries": ["2027-01-15", "2027-01-29"],   // the one or two expirations it was read from; [] when iv is null
  "iv_source": "thetadata"              // the provider that quoted them; null when iv is null
}
```
The range comes from the provider the snapshot's spot came from and no other
(Theta Data, or the demo's), so it never sits beside another feed's price. It
is `null` when that provider has none or refuses it, under time travel (the
day's high would be hindsight), and while the market is open until the day's
first print; when the market is closed it is the last session's, with its
date.

`iv` is interpolated in total variance between the last listed expiration at
or before 30 calendar days and the first after it, at least 7 days out; one
exactly 30 days out is used alone, and with one side only its vol is taken
flat. The quotes are asked for on demand and are not the snapshot's. It is
not VIX. Under time travel it is that instant's.

Both are kept for one market refresh interval. A missing one is `null`, never
an error or a `degraded` sentence. A failed range changes no provider's health;
a failed live quote request for the IV is recorded in the option provider's, as
an `option_chain` one is. Errors: 400
`bad-request` for an `underlying` that is not the active one or its product
("a quote must be on SPX or XSP, not AAPL"), then 503 `no-market-data` with no
snapshot.

### `trades`
No request body. The active underlying's open trades + portfolio stats.
```jsonc
{
  "as_of": "...",
  "underlying": "SPX",                  // the active group — additive since 0.9.0
  "trades": [ Trade, ... ],
  "portfolio_all": PortfolioStats,      // every one of them
  "warning_count": 3
}
```

#### Trade
```jsonc
{
  "id": "m1-2026-07-14",               // slug: name + open date
  "name": "M1",
  "status": "open",                    // "open" | "closed"
  "opened_on": "2026-07-14",           // naive date (user's designation)
  "closed_on": null,                   // date, for closed trades
  "dit": 48,                           // calendar days (to the valuation date: New York's "today")
  "dte": 172,                          // to front expiry of open legs; null if none; 0 on expiry day until New York's midnight
  "structure": "2x BF 7325/6975/6625 FEB27 · 1x DIAG 8200/8250 MAR/FEB27",
  "cost": 4420.0,                      // |premium committed to open| (label: debit +, credit -)
  "value": 5100.0,                     // sum of open-leg mark value (+ expired legs' settlement value)
  "pnl_open": 680.0,                   // open legs only: Σ (mark − avg cost) × qty × mult
  "pnl_total": 247.0,                  // includes realized - fees
  "pnl_pct": 5.6,                      // % of cost basis; null when basis is 0
  "realized": -433.0,                  // pre-fee: closed lots + expired legs' (settlement − cost)
  "fees": 3.78,
  "greeks": Greeks,                    // position greeks from OUR solved IVs
  "weighted_vega": -812.4,             // against portfolio_all.weighted_vega_reference; rows sum to portfolio_all (its origin is greeks_source.vega)
  "greeks_source": GreeksSource,       // additive since 0.8.0; "mixed" where the legs disagree
  "staleness_secs": 12,                // age of the worst quote backing pnl
  "staleness_partial": false,          // additive since 0.5.1: some unexpired leg has no quote at all
  "warnings": [ Warning, ... ],
  "legs": [ Leg, ... ],
  // "units": [ UnitHolding, ... ],    // additive since 0.10.0: units of the underlying held; ABSENT when there are none
  "expired_legs": [ ExpiredLeg, ... ], // additive since 0.6.1: held contracts that expired before the valuation date
  "quarantined": [ QuarantinedOrder, ... ]
}
```

#### Leg
```jsonc
{
  "contract": {
    "underlying": "SPX", "root": "SPXW", "expiry": "2026-08-21",
    "settlement": "pm", "strike": 5875.0, "right": "put",
    "multiplier": 100, "osi": "SPXW  260821P05875000", "tos_code": "SPXW260821P5875"
  },
  "qty": -4,
  "avg_cost": 22.10,                   // null for unmatched-order legs
  "mark": 18.55, "bid": 18.4, "ask": 18.7,
  "iv": 0.1712,                        // OUR solved IV
  "greeks": Greeks,                    // per-contract, NOT x qty; points of the active underlying: SPX points for an XSP leg too (below)
  "greeks_source": GreeksSource,       // additive since 0.8.0: where each of those four came from
  "priced_from": "SPXW",               // additive since 0.9.0; ABSENT unless an XSP leg was priced from its proxy
  "dte": 21,
  "quote_as_of": "...", "quote_source": "yfinance"   // the QuoteSource roster: "thetadata" (since 0.8.0) | "schwab" | "tastytrade" | "yfinance" | "cache" | "statement" | "fixture"
}
```
An **XSP** (Mini-SPX) leg carries its own contract (`"underlying": "XSP",
"root": "XSP", "settlement": "pm"`, `tos_code` `XSP261218P650`). Since 0.9.0
it is priced on **its own quote** whenever the snapshot has a usable one: its
own `mark`, `bid`, `ask`, `iv`, forward and vol surface, and no `priced_from`.

When there is none it is priced as its **SPXW proxy** — the SPXW contract at
ten times the strike, same expiry and right — with every price × 0.1
(`docs/DOMAIN.md` §XSP), and says so: `priced_from: "SPXW"`. Its `mark`, `bid`
and `ask` are then the proxy's ÷ 10, its `iv` is the proxy's, and
`quote_as_of`/`quote_source` are the proxy quote's. A pricing warning on the
proxy quote (`iv_solve_failed`, `iv_clamped`, …) is that XSP trade's too: its
`warnings` carry it with `contract` the XSP code and the message ending `(via
SPXW261218P6500)`, and the `warnings` list (Data health) names the XSP
contract the same way (the SPXW entry stays only when the book holds that
SPXW contract itself). A leg on its own quote hears nothing of the proxy's.

Either way its `greeks`, like every position, ticket and risk-graph greek
under SPX, are **SPX-point exposure**: per contract, 0.1 × the delta of a
Mini-SPX option (−0.03 where the option's own is −0.30), so ten XSP puts add
up to one SPX put in `Trade.greeks`, `portfolio` and `t0_greeks`. The risk
graph's price axis stays in SPX points.

**How each held leg is priced** is on the row too (additive). For every
leg not yet settled at the snapshot instant, `warnings` carries a
`missing_quote` (warn) when the snapshot has no quote for it — for an XSP
leg, none for its SPXW proxy either — so its `mark` is the model's value alone;
and a `vol_fallback` (info) when its vol is a neighbouring contract's or
the configured fallback, or a `vol_interpolated` (info) when it is
interpolated on the contract's own smile (`docs/DOMAIN.md` §Pricing). They
are keyed by the leg's own code, the message of an XSP leg priced through
its proxy ending `(via SPXW…)`, and the `warnings` list (Data health) carries each one once, with
no `trade_id`, however many trades hold the contract. `staleness_partial`
is `true` when any such leg has no quote: `staleness_secs` then dates only
the legs that do (and is `null` when none does). Always `false` on a
closed trade, like `staleness_secs: null`.

A held leg that has **already settled** at the snapshot instant (an SPX AM
monthly after 09:30 ET on its expiry day, an SPXW/XSP leg after the close)
raises none of those: it is valued by the expired-leg settlement ladder
below — a fixed `mark`, flat on every risk-graph line and date, with zero
`greeks` (per leg, per trade, in `portfolio`, `t0_greeks` and `what_if`).
When that value is an estimate (no quote stamped after the settlement
instant, no final close print) the row and the `warnings` list carry an
`expired_leg_unknown_settlement` (warn, additive here) naming what it was
valued against.

**Valuation date and expired legs.** "Today" — what `dit`, `dte` and "is
this leg expired" are measured against, `resolved.valuation_date` in
`app_config` — is the **New York** calendar date of the app's clock, never
the UTC one: a leg expiring today is still an open leg (valued at its
settlement, below, once past its settlement instant, `dte: 0`) until New
York's midnight. The
book is re-read when that date rolls (on the next market refresh after
midnight), so the open/expired split follows the calendar. A leg whose expiry
has passed is no longer in `legs`; it is valued at its **settlement** — a
quote's mark when the snapshot carries one stamped at or after the
settlement instant (the quote universe holds open legs only, so in practice
it does not; an earlier-stamped quote is passed over for the recorded
close); else intrinsic against the underlying's own level
recorded for its expiry date (for XSP its own final close, else through the
proxy: `intrinsic(SPX close, 10 K) ÷ 10`), which for a PM-settled contract *is* the settlement
print when it was seen at or after that day's close, an estimate when it was
recorded earlier in the session (the app was not running at the close), and
for an AM one always an estimate of the official SET; else intrinsic against
the current level. A symbol's close is recorded only while it is active, SPX's
included, so the app asks the history provider, when there is one, for the
closes its expired legs miss — on a switch, on every load and on going back to
Live, for at most 10 s, held in memory. An index with a final print on file is
not asked about; a stock's official close is always asked for, and preferred
to a price the app recorded itself. The estimates carry an
`expired_leg_unknown_settlement` warning naming what the leg was valued
against and asking for the settlement to be recorded as a Closed row in the
Legs sheet; with no level at all the leg is worth 0 and the warning says so.
**Once settled, a leg's `(settlement − cost)` is banked:** it counts in
`realized` (and `pnl_total`), never in `pnl_open`. The risk graph and
`what_if` agree: an expired leg reaches them as banked cash — flat across the
price axis on every `include_realized: true` line, absent from every
`include_realized: false` one.

#### UnitHolding
Additive since 0.10.0. Net units of an underlying itself: shares of a stock,
or index units (1 delta) of SPX, XSP, NDX or RUT.
```jsonc
{
  "underlying": "AAPL",                // the product
  "qty": 100,                          // signed
  "avg_cost": 343.5,                   // per unit; nullable
  "mark": 345.1,                       // per unit: the active spot; XSP's own level when the snapshot has one, else SPX ÷ 10
  "greeks": { "delta": 1.0, "gamma": 0.0, "theta": 0.0, "vega": 0.0 }   // per unit, in the group's points (XSP: delta 0.1)
}
```
Units count in every total of the trade at a multiplier of 1 (`value`, P&L,
`greeks`), and in `portfolio`; they never expire and have no vol, so
`greeks_source`, `weighted_vega` and `staleness_*` are the option legs' alone.
A trade holding units alone has `dte: null`, `legs: []` and `staleness_secs:
null`. One whose options have all expired stays open while it holds units.

#### ExpiredLeg
Additive since 0.6.1.
```jsonc
{
  "contract": { ... },                 // as in Leg
  "qty": -1,                           // the net quantity still held (no Closed row records it)
  "avg_cost": 4.0,                     // null for unmatched-order legs
  "settlement": 0.0                    // per contract: what the book values it at (the ladder above); null = no evidence, counted as 0
}
```
Every contract the trade still holds whose expiry is **before** the
valuation date — exactly the legs that left `legs` above, already counted in
`value` and banked in `realized`. Listing them changes no number: it is what
lets the SPA's Close model their close on a model account, so that Commit
records the settlement (`commit_model`, expired contracts). `settlement` is
an estimate when the row carries an `expired_leg_unknown_settlement` warning
for the contract. A contract expiring *today* is still in `legs`, never
here. Empty for most trades.

**A trade whose every leg has expired is closed** (since 0.7.0, live too): when
nothing is left in `legs` and `expired_legs` is not empty, the trade is
listed by `trades_closed`, not `trades`, with `status: "closed"`,
`closed_on` = the latest of those expiries (and of any applied row close),
and DIT measured to it. Nothing is written anywhere; its expired legs keep
their settlements exactly as above. A trade that still holds a live leg stays
open with its expired legs banked here, so Close + Commit can still record
their settlement.

#### Greeks (units published as tooltips)
`{ "delta": -1.2, "gamma": 0.003, "theta": 55.0, "vega": -320.0 }`
delta/gamma per 1 index pt; vega per 1.00 vol pt; theta = reprice at T-1 day.

#### GreeksSource
Additive since 0.8.0.
`{ "delta": "computed", "gamma": "computed", "theta": "thetadata", "vega": "thetadata" }`
— where each of the four numbers in the `Greeks` beside it came from, one
word per greek:

| value | meaning |
|---|---|
| `"computed"` | Wingspan's own greeks, from its solved IV (the default; always the case in the demo and for every quote that did not come from Theta Data) |
| `"thetadata"` | Theta Data's own greek for that contract, converted into the units above (vega ÷ 100) |
| `"mixed"` | **aggregates only** (`Trade`, `PortfolioStats`, the chain's top level): some of the summed legs carry Theta Data's number and some Wingspan's, so the total is neither |

It is per greek, never per contract: on Options Standard Theta Data supplies
delta, theta and vega and **not gamma**, so a leg reads `{ delta: "thetadata",
gamma: "computed", … }`. A greek is Theta Data's only when
`[thetadata] greeks = "thetadata"`, **and** the quote behind the number came
from the `thetadata` provider, **and** that quote carries the greek; the
cache, the statement and every other provider's quotes are always computed.
The units, the field names and the shape of `Greeks` do not change — only the
origin of the value. Everything hypothetical (`risk_graph`, `what_if`, the
T+n lines, the T+0 greek strip, the compare and position overlays) is
modeled by Wingspan in either setting and carries no `greeks_source`.
Absent on an older server: read it as all `"computed"`.

#### PortfolioStats
`{ "count": 6, "pnl_open": ..., "pnl_total": ..., "greeks": Greeks, "weighted_vega": ..., "weighted_vega_reference": "30d", "greeks_source": GreeksSource }`

`greeks_source` (additive since 0.8.0) is [GreeksSource](#greekssource) for
`greeks` and `weighted_vega` (weighted vega uses the displayed vega, so its
origin is `greeks_source.vega`). A banked trade (closed, no open legs) is
all `"computed"`.

`weighted_vega_reference` is `"<n>d"` (the `"30d"` default) or
`"front_expiry (YYYY-MM-DD)"`. It is resolved for the set the stats cover; in
`trades`, every row's `weighted_vega` is measured against
`portfolio_all.weighted_vega_reference`, so the rows add up to
`portfolio_all.weighted_vega`.

### `trades_closed`
No request body. The active underlying's closed trades (`underlying` additive
since 0.9.0).
`{ "underlying": "SPX", "trades": [Trade, ...], "totals": { "realized": ..., "fees": ..., "pnl_total": ..., "count": 8, "win_rate": 0.62, "avg_days_held": 21.5 } }`

`totals.realized` is the sum of each trade's `realized` — **pre-fee**, like
the per-row column and the sibling `fees` — and `totals.pnl_total` is the
sum of each trade's `pnl_total`, i.e. the net after fees. All three are
rounded to cents so they add up as shown.

A closed trade's P&L is banked, so this command answers on a first run with
**no market snapshot at all**: `legs: []`, zero greeks, `staleness_secs:
null`. The `no-market-data` error is for the commands a valuation is genuinely
required by — and for the rare closed trade that still holds an open leg or units
(`closed_trade_has_open_legs`).

### `portfolio`
`{ "request": { "ids": ["m1-2026-07-14", "m4-2026-08-04"], "model_legs": [] } }` →
`PortfolioStats` for the selected subset (empty `ids` = empty stats — unlike
`risk_graph`/`what_if`, where empty with no model means the whole book). The
weighted-vega reference is resolved for the requested set — in
`front_expiry` mode, the set's own front expiry.

`model_legs` is optional (default `[]`) — see [Model legs](#model-legs). With
model legs the stats are the selected trades **plus** the model: its greeks
and weighted vega are added (and the weighted-vega reference is resolved over
the trades and the model legs together, exactly as `risk_graph`'s `t0_greeks`
resolves it, so the header and the strip agree), but `pnl_open`/`pnl_total`
are unchanged — a modeled leg is entered at today's mark, so its P&L today is
zero — and `count` is still the number of trades: the model is not one.
`ids: []` with model legs is therefore the model alone (`count: 0`, zero P&L,
the model's own greeks) — the same rule all three model-aware commands
follow (see [Model legs](#model-legs)).

### `risk_graph`
Two top-level arguments: `request` and `seq` (see above). Unlike
`portfolio`, empty `trade_ids` with no `model_legs` means the **whole open
book**, not an empty graph. Empty `trade_ids` **with** a model is the model
alone (see [Model legs](#model-legs) — legs that all net to zero are no
model, so empty `trade_ids` then means the whole book again).
```jsonc
// request
{
  "trade_ids": ["m1-2026-07-14"],
  "price_range": null,                  // or {"min": 5800, "max": 7000} or {"pct": 0.12}
  "points": 241,                        // uniform samples; `prices` adds exact nodes (see below)
  "dates": null,                        // default preset; or ["today","+12d","+45d","expiry:2027-02-19"]
  "vol_shift": 0.0,                     // global, vol pts (0.01 = 1 vol pt)
  "vol_shift_by_expiry": {},            // {"2027-02-19": 0.02}
  "spot_override": null,
  "include_realized": true,
  "model_legs": []                      // optional; see "Model legs" below
  // "model_units": []                  // optional, additive since 0.10.0; see "Model units" below
}
// response
{
  "as_of": "...", "spot": 6501.25,
  "prices": [5800.0, ...],              // shared x-axis: strictly ascending, NOT uniform (see below)
  "lines": [
    // "key" is stable/unique per line ("t0", "t+12", "expiry",
    // "expiry:2027-02-19" for a later expiry) and doubles as the
    // "breakevens" key below; "label" is what the legend shows. The bare
    // "expiry" key is the LIVE FRONT expiry's expiration line, whatever order
    // `dates` listed them in (absent when `dates` do not draw it).
    { "date": "2026-08-31", "kind": "t0",     "key": "t0",     "label": "T+0",              "pnl": [ ... ] },
    { "date": "2026-10-12", "kind": "tplus",  "key": "t+12",   "label": "T+12",              "pnl": [ ... ] },
    { "date": "2027-02-19", "kind": "expiry", "key": "expiry", "label": "Exp 2027-02-19",    "pnl": [ ... ] }
  ],
  "t0_greeks": {                       // null when the date list has no T+0 line
    "key": "t0",                       // the line these belong to
    "delta": [ ... ],                  // $ per 1 index point, one per prices[i]
    "gamma": [ ... ],                  // $ of delta change per 1 index point
    "theta": [ ... ],                  // $ per calendar day (reprice at T+1d, ONE-style)
    "vega": [ ... ],                   // $ per 1.00 vol point
    "weighted_vega": [ ... ],          // $ per 1.00 vol point of the reference expiry
    "weighted_vega_reference": "30d"   // the label portfolio publishes for this set
  },
  "per_trade": [ { "trade_id": "...", "date": "2026-08-31", "key": "t0", "pnl": [ ... ] } ],
  "breakevens": { "t0": [7180.2], "t+12": [6881.3], "expiry": [6120.5, 6893.0] },
  "max_profit_on_range": 8120.0, "max_loss_on_range": -4420.0,   // on the terminal line, drawn range
  "pop": 0.61,                          // P(profit) on the terminal line, lognormal, range-independent; NULLABLE
  "sigma_bands": { "one": [6380.0, 6625.0], "two": [6260.0, 6750.0] },
  "front_atm_iv": 0.1585,               // NULLABLE: null with no vol at all, or a settled terminal
  "front_expiry": "2027-02-19",          // additive since 0.5.1: the engine's live front (see "Dates"); null only with no option legs
  "terminal": {                          // additive since 0.5.1: the line the readouts above describe; null only with no option legs
    "key": "expiry", "date": "2027-02-19", "kind": "expiry",
    "drawn": true,                       // false: not in `lines`, priced for the readouts only
    "analysis_breakevens": [6120.5, 6893.0]  // its breakevens on the PoP's analysis axis, any range
  },
  "warnings": [ Warning, ... ]           // e.g. iv_solve_failed, missing_quote — model-side, keyed to a contract
}
```
Invariant: the `t0` line evaluated at spot equals dashboard `pnl_total`
(or `pnl_open` when `include_realized=false`) — **with or without
`model_legs`**, and with or without expired legs still in the book (their
settlement is banked cash: in `pnl_total` and on the include-realized lines,
never in `pnl_open` or on the open-only ones), because a modeled leg is entered at today's mark and so
contributes exactly nothing at spot today. When `model_legs` is non-empty,
`per_trade` carries one more curve per date with `"trade_id": "model"`, and
`warnings` carries a `missing_quote` for every modeled contract the snapshot
does not quote with a mark — no quote at all, or one with no bid, ask or mark,
the same rule `set_model_contracts` reports `missing` by (it is priced off a
neighbouring strike's vol until `set_model_contracts` has had it quoted). `breakevens` has one entry
per line, keyed by that line's `key` — not just `"expiry"`. `t0_greeks` is
the T+0 line's greeks per price, in the same units and under the same
per-leg vol shift as the curve above it; at spot they equal the dashboard's
position greeks and weighted vega.

**Units alone** (since 0.10.0): a book of nothing but units of the underlying
has no front expiry. `dates: null` draws T+0 only (a `+Nd` line coincides with
it), `front_expiry`, `terminal`, `pop` and `front_atm_iv` are `null`, the sigma
bands collapse to spot, and `max_profit_on_range`/`max_loss_on_range` are the
last drawn line's.

**The price grid.** `prices` is sorted strictly ascending but is **not**
uniformly spaced: it is `points` uniform samples over the range plus, as
exact nodes inserted in order, the `spot` the graph was drawn at and every
leg's proxy strike (an XSP 650 is 6500; modeled legs included) that lies
inside `[min, max]` — bit-for-bit, so `prices.indexOf(spot)` finds the T+0
value the dashboard prints and the expiration line's kinks are sampled, not
cut. A node within 1e-9 of a uniform sample replaces it, so no price appears
twice. This holds in every range mode (`null`, `pct`, `{min, max}`), so a
zoom/pan tile gets the nodes inside it too. Every `lines[].pnl`, every
`t0_greeks` array and every `per_trade[].pnl` has `prices.length` entries;
`points` stays the uniform base count (and is what the 2001 ceiling bounds).

**The canonical expiration line and the terminal.** The bare key `expiry`
belongs to the **live front expiry's** expiration line (`front_expiry`),
regardless of request order; every other expiration line keeps
`expiry:<date>`. The response-level `max_profit_on_range`,
`max_loss_on_range`, `pop` and `breakevens["expiry"]` are always read from
that line — the **terminal** — and `terminal` (additive since 0.5.1) says which it is:
`{ key: "expiry", date: front_expiry, kind: "expiry", drawn }`. When `dates`
do not draw it (an even T+x ladder, a removed expiry chip, a back-only
list), it is priced internally for the readouts: `drawn: false`, no line in
`lines` carries the `expiry` key, but `breakevens["expiry"]` is still its
display-range breakevens — so the readouts are never the last T+x line's
numbers dressed up as expiration figures. `max_profit_on_range` and
`max_loss_on_range` are its extremes on the drawn range.

**`pop` is range-independent.** It integrates the lognormal (the front
forward, the front ATM vol behind `front_atm_iv`, measured to the same
instant the bands are: the latest settlement among the legs on that date —
09:30 ET for an AM-only date, the PM close otherwise) over the terminal line
evaluated on an internal analysis axis: 801 uniform samples over the union
of the drawn range, every proxy strike ×[0.95, 1.05], spot ±10 % and the
lognormal's `z = ±6` quantiles, plus spot and every strike as exact nodes.
A ±2 % `pct` window or a zoomed `{min, max}` therefore reports the same PoP
as the default range. `terminal.analysis_breakevens` are the terminal's zero
crossings on that axis, so a breakeven outside the window can still be
shown. **`pop` and `front_atm_iv` are nullable** (a change the SPA ships
with; they were `0` before): `pop` is `null` when there is no front expiry,
once the terminal has already settled, or with no vol; `front_atm_iv` is
`null` with no vol at all, and once the terminal has already settled (no
time left to measure one over; no `atm_vol_fallback` then either). A front
ATM vol that is not a quoted near-the-money point (see `docs/DOMAIN.md`
§Pricing, the moneyness cap) comes with an `atm_vol_fallback` (info) warning
naming its source — except under a `spot_override` while the live market's
ATM pair is healthy: then the same expiry's sticky-strike vol at the override
is used, unwarned (`docs/DOMAIN.md` §Pricing).

**Dates.** `expiry:<date>` is priced at that date's **PM close** — 16:00 ET,
or 13:00 ET on an early-close day (the day after Thanksgiving; Dec 24 when it
falls Monday–Thursday; Jul 3 when it and Jul 4 are weekdays) — whichever legs
the request holds, so a graph and its position-without-model ghost price the
same `expiry:<date>` at the same instant. Every leg settling that date (AM at
09:30 ET, PM at the close) is intrinsic there. An `expiry:<date>` whose close
is already behind `as_of` — a stale entry in a persisted custom list — is
**dropped** with a `stale_graph_date` (info) warning, never refused (however
far back; `T+n` dates stay bounded); a list left with no date draws `today`.
A leg settled before `as_of` is its fixed settled value on every line. The
default preset (`dates:
null`) is built from the **live** front expiry — the earliest expiry with a
leg whose settlement instant is still ahead of `as_of` (a leg settled this
morning stays in the book until its date has passed, but does not pin the
ladder), falling back to the earliest expiry when nothing is live — with DTE
counted in New York calendar days, so the `T+(DTE−1)` line is the day before
expiry: `[today, +DTE/4, +DTE/2, +3·DTE/4, +(DTE−1), expiry:<front>]`
(rounded down, duplicates and non-positive offsets dropped). The sigma bands,
`front_atm_iv` and the `front_expiry` weighted-vega reference follow the same
live front, and the response states it as `front_expiry` (additive since
0.5.1, whatever `dates` held) so the SPA counts its presets, its "all
expiries" list and its per-expiry vol sliders from the engine's front rather
than from the dates alone: between a front leg's settlement and New York's midnight the legs still
hold that expiry, but it is no longer live.

### `what_if`
`{ "request": { "trade_ids": [...], "price": 6400, "date": "2026-09-15", "vol_shift": 0.01, "vol_shift_by_expiry": { "2026-12-18": 0.05 }, "include_realized": true } }`
→ `{ "pnl": ..., "greeks": Greeks }` — recomputed at that point, same
engine. `vol_shift` and `include_realized` are both optional (default `0.0`
and `true`), and so is `model_legs` (default `[]`; see
[Model legs](#model-legs)). `vol_shift_by_expiry` (additive since 0.5.1;
absent or `null` = none) is exactly `risk_graph`'s: an ISO date → a decimal
vol shift added on top of `vol_shift` for the legs on that expiry. The SPA
sends `vol_shift` = the graph's global shift + the what-if panel's own slider
and `vol_shift_by_expiry` = the graph's per-expiry map, so a what-if at a
point on a drawn line lands on that line. As with `risk_graph`, empty `trade_ids` means the
whole open book (not empty, unlike `portfolio`) when there is no model, and
the model alone when there is one.

**Which instant `date` prices at** — the same rule the graph's lines are
drawn by, so a what-if on a line's date lands on that line: today (the
valuation date) is `as_of`, the T+0 line, even when a leg expires today; the
expiry of any priced leg is that date's **PM close** (16:00 ET, 13:00 ET on
an early close), exactly as `expiry:<date>` is drawn — no wall-clock hours of
time value left in it, and stable through the session; any other date is
`as_of` + N calendar days, like a `T+N` line. A `date` before the valuation
date is refused: 422 `out-of-range`. At or past a leg's settlement its
`greeks` are intrinsic's (delta 0 or ±1 per contract, ±0.5 exactly at the
strike; gamma, theta and vega 0).

### `reconciliation`
No request body.
```jsonc
{
  "statement_as_of": "2026-08-28",
  "rows": [ { "tos_code": "SPXW260918P5050", "statement_qty": -1, "trades_qty": -1,
              "status": "match" } ],     // "match" | "qty_mismatch" | "unassigned" | "missing"
  "note": "Per-trade attribution intentionally differs from broker/tax lots.",
  "source_note": null   // additive, nullable; see below
}
```
`note` is the frozen sentence above, unchanged. A sheet or CSV book has no
account statement behind it, so `rows` is empty and `source_note` carries
the honest sentence instead: "this book was imported from a Legs sheet;
there is no account statement to reconcile against" (or the CSV
equivalent).

### `warnings`
No request body.
`{ "warnings": [Warning, ...] }`

#### Warning
`{ "severity": "warn", "code": "duplicate_execution_claim", "message": "...", "trade_id": "lpta-2026-07-24", "contract": "SPXW260731P6325" }`
(severity: `"info" | "warn" | "error"`; trade_id/contract nullable)

`code` is an open set — a client must render an unknown one, never drop it.
The codes emitted today, by severity:

| severity | codes |
|---|---|
| `error` | `reconciliation_mismatch`, `order_parse_failed`, `statement_parse_failed`, `statement_column_missing`, `sheet_column_missing` |
| `info` | `statement_section_skipped`, `settlement_inferred`, `vol_fallback`, `vol_interpolated`, `forward_fallback`, `mark_from_last`, `atm_vol_fallback`, `stale_graph_date`, `sheet_value_disagrees`, `sheet_pnl_disagreement`, `sheet_duplicate_column`, `sheet_header_offset` |
| `warn` | everything else: `unmatched_order`, `date_outside_window`, `duplicate_execution_claim`, `duplicate_order_in_trade`, `duplicate_trade_id`, `hint_not_satisfied`, `closed_trade_has_open_legs`, `expired_leg_unknown_settlement`, `unassigned_account_position`, `trade_file_skipped`, `statement_row_skipped`, `execution_fees_unlinked`, `cash_trade_unlinked`, `duplicate_statement`, `non_utf8_file`, `iv_solve_failed`, `iv_clamped`, `missing_quote`, `sheet_column_absent`, `sheet_row_skipped`, `sheet_leg_unpriced`, `sheet_close_price_missing`, `sheet_trade_instance_unverified` |

`iv_solve_failed`, `iv_clamped`, `missing_quote`, `vol_fallback`,
`vol_interpolated` (additive since 0.5.1), `mark_from_last` (additive since 0.5.1) and
`forward_fallback` are model-side (a valuation, not a file) and carry no
`trade_id` in this list (a trade row's copies carry the row's); every one
but `forward_fallback` names a `contract`. `mark_from_last` says a snapshot
quote with no usable mark and no two-sided market (one-sided, or `0 x 0`) had
its vol solved from its last trade (a zero mark or `0 x 0` mid falls through
to it rather than dropping the quote); it is not listed on an
`option_chain`'s response. `atm_vol_fallback` and `stale_graph_date`
(additive since 0.5.1, no `contract`) appear only on the `risk_graph` response that
raised them. The rest come from the book. A held leg's `missing_quote`,
`vol_fallback` and `vol_interpolated` appear here once per contract and on
every trade row holding it (see `Trade`). A contract that settled before the
snapshot (past its settlement instant: 09:30 ET for AM; the close, 16:00 ET
or 13:00 ET on an early-close day, for PM) is valued at intrinsic
and raises none of these, nor an `iv_solve_failed` for its quote. A modeled
leg's warnings (`missing_quote`, `vol_fallback`, `vol_interpolated`) appear
only on the `risk_graph` response that drew it —
never in `warnings` or on a trade row, because the model is not part of the
book — and an `option_chain`'s own `iv_solve_failed`/`iv_clamped` only on
that chain's response.

The ten `sheet_*` codes are canonical here and in `docs/DATA-FORMATS.md` —
byte-identical in both files:

| severity | code | when |
|---|---|---|
| `error` | `sheet_column_missing` | a required column (`Trade`, `Side`, `Qty`, `OCC Symbol`) is not in the header — the import is refused and no rows are read |
| `warn` | `sheet_column_absent` | an expected column (`Opened`, `Open Price`) is missing or entirely blank — the import is accepted, without cost basis or DIT |
| `warn` | `sheet_row_skipped` | one row could not be used: a blank required cell, `Qty: 0`, an unreadable side, or an `OCC Symbol` that is not an SPX or XSP option |
| `warn` | `sheet_leg_unpriced` | a leg with no `Open Price` — quantity only, zero cost basis |
| `warn` | `sheet_close_price_missing` | a row with `Closed` but no `Close Price` — the leg leaves the position and banks nothing |
| `warn` | `sheet_trade_instance_unverified` | a trade name repeated with neither `#` nor `Key` to separate the instances — every row sharing the name becomes one trade |
| `info` | `sheet_value_disagrees` | a cross-check column (`Expiry`, `Status`, a signed `Qty`) disagrees with what Wingspan derived; the derived value wins |
| `info` | `sheet_pnl_disagreement` | the sheet's own P&L differs from the identity by more than $0.01 |
| `info` | `sheet_duplicate_column` | the header names the same logical column twice; the first wins |
| `info` | `sheet_header_offset` | the header row was found below row 1 (a title block above it) |

Marks from the sheet are never used for pricing — live providers only; the
`Mark` column is a cross-check.

Some codes are now **folder-sourced only** — emitted by `wingspan-cli
export-legs` and the core tests, never by a sheet or CSV book:
`reconciliation_mismatch`, `order_parse_failed`, `statement_parse_failed`,
`statement_column_missing`, `statement_section_skipped`,
`statement_row_skipped`, `unmatched_order`, `date_outside_window`,
`duplicate_execution_claim`, `duplicate_order_in_trade`,
`hint_not_satisfied`, `unassigned_account_position`, `trade_file_skipped`,
`execution_fees_unlinked`, `cash_trade_unlinked`, `duplicate_statement`,
`non_utf8_file`. The thinkorswim parsers stay in `wingspan-core` as
test-only code, reached from the core tests and from `wingspan-cli
export-legs`; there is no migration path from TOS folders and none is
needed.

Still emitted on a sheet or CSV book: `duplicate_trade_id`,
`closed_trade_has_open_legs`, `expired_leg_unknown_settlement`,
`settlement_inferred`, and the model-side `iv_solve_failed`, `iv_clamped`,
`missing_quote`, `vol_fallback`, `vol_interpolated`, `forward_fallback`.

### `app_config`
No request body. The whole `wingspan.toml` shape (`docs/CONFIG.md`); no
secret is present in it — the account number lives only in the Schwab token
file and the credentials only in the files `[schwab] env_file` and
`[tastytrade] env_file` name, none of which is part of the config body. The
config gained a `tastytrade` block (additively, between `schwab` and
`yfinance`); it holds variable *names*, a path, three booleans and a version
string. Since 0.8.0 it also carries a `thetadata` block,
`{ "enabled": true, "base_url": "http://127.0.0.1:25503/v3", "greeks": "computed" }`
— the terminal's address in its canonical form (always ending in `/v3`) and
`"computed" | "thetadata"`; no credential exists for Theta Data (the terminal
holds the login). The default `market.spot_sources` / `option_sources` became
`thetadata, schwab, tastytrade, yfinance, cache[, statement]` in 0.8.0;
a `wingspan.toml` that spells its own ladders keeps them. Plus a `resolved` object:
`source: { kind, label, tab, fetched_at, stale }`, `state_dir`,
`valuation_date`, `demo`, `version`, `provider_notes`. The full sheet id is
never present in `resolved.source` — only the masked `label`, exactly as it
is masked everywhere else.

## The Model tab

The Model tab shows the option chain of the underlying, one expiration per
section, and lets the trader enter a quantity next to any contract. Those
quantities — **model legs** — are scratch state the SPA owns (persisted in
its own `wingspan.ui` storage), never part of the book. They reach Rust as
the `model_legs` field of `risk_graph`, `what_if` and `portfolio`, so the
Positions tab can draw the selected trades *as they would be* after the
adjustment — or, with nothing selected, the model on its own. Nothing here
writes a trade, a leg or a file — with one exception, `commit_model`
(additive since 0.6.0), which writes the model legs into the active **model
account**'s own CSV file and never into anything else (see
[Accounts](#accounts)).

Five commands serve it: two reads of the chain, one that tells the
market service which contracts the model holds so they are quoted like the
book's own, `model_orders`, which writes the model legs out as
thinkorswim order lines for the ticket's Orders block, and `commit_model`,
which books them into a model account as if they had just been traded. All
five are additive; nothing about the commands above changes when no model
legs are sent.

### `chain_expirations`
`{ "request": { "underlying": "XSP" } }`, both optional (additive since
0.9.0): the active underlying, or a product of it — `XSP` under SPX; absent ⇒
the active one. Every unexpired expiration the option ladder lists for it. →
```jsonc
{
  "as_of": "2026-08-31T16:00:00Z",      // when this list was fetched
  "source": "schwab",                   // provider that answered; "fixture" for the demo
  "underlying": "SPX",
  "stale": false,                       // true when served from the in-memory cache after a failed refetch
  "degraded": ["cache: cannot list option chains"],   // every provider skipped/failed, one sentence each
  "expirations": [
    { "expiry": "2026-09-01", "dte": 1, "root": "SPXW", "settlement": "pm", "kind": "weekly" },
    { "expiry": "2026-09-18", "dte": 18, "root": "SPX",  "settlement": "am", "kind": "monthly" },
    { "expiry": "2026-09-18", "dte": 18, "root": "SPXW", "settlement": "pm", "kind": "weekly" }
  ]
}
```
An expiration is identified by the pair **`(expiry, root)`**: the same date
can appear twice — a third Friday lists both `SPX`/AM and `SPXW`/PM. Sorted
by `expiry`, then root (`SPX` before `SPXW`). `dte` is calendar days from the
market date (the valuation clock's date in New York; `0` on expiry day), and
only unexpired expirations are listed, so it is never negative. `kind` is an
**open set** — `"daily" | "weekly" | "monthly" | "quarterly" | "eom" |
"unknown"` today; a client renders a value it does not know rather than
dropping the expiration. `settlement` is `"am"` or `"pm"`, as on a
`Contract`.

The ladder is the configured `option_sources`, walked in order. A provider
that cannot list a chain at all — the cached snapshot and statement marks
never can — is skipped with one sentence in `degraded` ("cache: cannot list
option chains"); one that fails ("schwab did not answer within 10s") is
recorded the same way and the next is tried. The first provider that
answers wins and its name is `source`. The answer is kept in memory for 15
minutes (`as_of` stays the fetch time); a refetch that fails after that
serves the previous list with `"stale": true` and the failure appended to
`degraded`, dropping any expiration that has passed since. Nothing about the
chain is ever written to disk.

XSP's listing is its own, every entry root `XSP` and `pm`. When no provider
lists one it is made from the SPX listing's `pm` entries, renamed to root
`XSP` (a third Friday reads `monthly`), and `degraded` says `XSP chain built
from SPXW ÷ 10 (<provider>: <reason>)`. A stock lists one entry per date, root
the symbol, always `pm`.

Needs no market snapshot. Errors: 400 `bad-request` for an `underlying` that
is not the active one or its product ("a chain must be on AAPL, not XSP");
503 `chain-unavailable` when no provider
could list a chain and there is no earlier answer to fall back on — `detail`
is the `degraded` sentences joined with "; " (e.g. "cache: cannot list option
chains; statement: cannot list option chains").

### `option_chain`
Every strike of one listed expiration, with **our** IVs and greeks.
```jsonc
// request
{ "request": { "expiry": "2026-10-16", "root": "SPX",
               "scope": "near",          // optional, "near" (default) | "all" — additive since 0.4.7
               "underlying": "XSP" } }   // optional, the active underlying (default) or a product of it ("XSP" under SPX) — additive since 0.5.0
// response
{
  "as_of": "...", "source": "fixture", "stale": false, "degraded": [],
  "underlying": "SPX", "spot": 7750.0,
  "expiry": "2026-10-16", "root": "SPX", "settlement": "am", "dte": 46,
  "forward": 7792.1,                    // the forward the IVs were solved against
  "rows": [
    { "strike": 7700.0,
      "call": ChainQuote | null,
      "put":  ChainQuote | null }
  ],
  "warnings": [ Warning, ... ],         // model-side only: iv_solve_failed / iv_clamped, keyed to a contract
  "greeks_source": GreeksSource         // additive since 0.8.0: each greek's origin merged over every side with greeks — "mixed" when rows differ; all "computed" with none
  // "priced_from": "SPXW"              // additive since 0.9.0; ABSENT unless an XSP chain was built from the SPXW one
}
```
#### ChainQuote
```jsonc
{ "contract": Contract,                 // exactly Leg.contract's shape (underlying, root, expiry, settlement, strike, right, multiplier, osi, tos_code)
  "bid": 42.1, "ask": 42.9, "mark": 42.5, "last": 42.3,   // nullable; mark null => unpriceable, show "—" and do not let it be modeled
  "iv": 0.1712,                         // OUR solved IV; null when the solve failed
  "iv_hint": 0.1705,                    // the provider's own IV — diagnostics only, nullable, never used for pricing (Theta Data never sets it)
  "greeks": Greeks | null,              // per-contract greeks in the chain underlying's own points (see below); null exactly when iv is null. Ours, except where greeks_source says Theta Data's (since 0.8.0)
  "greeks_source": GreeksSource | null, // additive since 0.8.0: null exactly when greeks is null
  "volume": 1203, "open_interest": 8812, // nullable; always null on an XSP chain built from SPXW
  "quote_as_of": "..." }
```
`rows` is sorted by strike ascending, one row per strike, and every strike
the provider listed for that `(expiry, root)` is present even when only one
side was quoted (the other side is `null`). `scope` says how much of the
expiration is wanted. With `"near"` (the default, and the only behaviour
before 0.4.7) a provider that pays per symbol (tastytrade) quotes only
strikes between 70 % and 120 % of spot, the window stretched to take in
every strike the book or the model holds in that expiry; one that returns a
whole expiration in one call returns all of it either way. With `"all"`
every strike the provider lists is quoted — what the Model tab sends for the
chain on screen while its **All** strikes button is pressed, so a far tail
put shows its row; the `16 · 32 · 64` bands, and the chains fetched only for
the ticket's marks, send `"near"`.

**The IVs and prices are ours; the greeks are ours unless `greeks_source` says
otherwise.** (Since 0.8.0, with `[thetadata] greeks = "thetadata"` and a chain
that came from Theta Data, a row's delta, theta and vega — and gamma on
Options Pro — are Theta Data's, converted into these units, exactly where the
IV solve succeeded; a row whose IV did not solve stays blank. On an XSP chain
built from SPXW they are scaled to XSP's own terms the way the model's are.) The chain's quotes are solved
against the **book's** priced market — the current snapshot's `spot` (the
chain never has a spot of its own; XSP's is its own level when a provider
gave one, else SPX ÷ 10), the book's calibrated forward curve
(`forward` is its value for this expiration), the book's pricing
parameters — with the same IV solver and the same per-contract greeks the
positions table uses. So a contract the book holds reads the same mark, IV
and greeks here as on its `Leg` row, and the chain, the table and the risk
graph agree by construction. A quote whose IV cannot be solved (crossed, no
mark) keeps its `bid`/`ask`/`mark` with `iv` and `greeks` `null` and an
`iv_solve_failed` warning; a mark below intrinsic is clamped to the minimum
vol (`iv_clamped`) and keeps its greeks.

`as_of`/`source`/`stale`/`degraded` describe the chain fetch, with the same
ladder, skip and stale rules as `chain_expirations`. One expiration's chain
is kept in memory for one market refresh interval (so a re-render, or the
refetch a `snapshot` event triggers, inside one cadence costs nothing), at
most eight expirations at once, the oldest fetched dropped first. A cached
`"all"` chain answers a `"near"` request for the rest of its cadence (it
holds everything the window would); a cached `"near"` chain never answers
an `"all"` one, which fetches. The stale fallback after a failed fetch is
whatever chain is cached for the expiration, whichever scope it was.

Errors, checked in this order: 503 `no-market-data` when there is no
snapshot at all (nothing to solve against — checked before any provider is
asked); 503 `chain-unavailable` when no provider could list or quote the
chain (`detail` = the sentences joined with "; "); 404 `not-found` when the
`(expiry, root)` is not a listed expiration; and, on the dev server only,
`invalid-request-body` for a body that does not parse (a missing `root`, a
date that is not `YYYY-MM-DD`). Before all of them, 400 `bad-request` for an
`underlying` that is not the active one or its product ("a chain must be on
SPX or XSP, not NDX", "a chain must be on AAPL, not XSP"), or for
`"underlying": "XSP"` on an AM root (`SPX`): XSP has no AM options.

#### The XSP chain
`"underlying": "XSP"` asks for the Mini-SPX chain on root `XSP` (`SPXW` is
accepted as an alias of it). Since 0.9.0 it is **XSP's own**: its own strikes,
fractional ones included, prices, volume and open interest, solved on its own
forward, with no `priced_from`.

When no provider can quote XSP the answer is the **SPXW chain of the same
expiry seen as Mini-SPX** (what every XSP chain was before 0.9.0), marked
`priced_from: "SPXW"`, with `XSP chain built from SPXW ÷ 10 (<provider>:
<reason>)` in `degraded`. It is transformed exactly:

- `underlying: "XSP"`, `root: "XSP"`, `settlement: "pm"`; `spot` and
  `forward` ÷ 10; every row's `strike` ÷ 10 (SPXW 6550 is XSP 655);
- every `contract` the XSP one (`osi`/`tos_code` recomputed:
  `XSP261016P655`, `XSP   261016P00655000`), whose SPXW proxy is the row it
  came from;
- `bid`/`ask`/`mark`/`last` ÷ 10; `iv` and `iv_hint` unchanged;
  `volume`/`open_interest` `null` (they are SPX's numbers);
- `greeks` **in the XSP option's own points**, what a trader reads on an
  XSP chain: `delta` unchanged, `gamma` × 10, `theta` ÷ 10, `vega` ÷ 10;
- `warnings` re-keyed to the XSP codes, each message ending `(via
  SPXW…)` like the trade path's — the prices in a reason are the proxy's
  (`XSP261218P655: implied vol not solved (crossed market: bid 18.7 > ask
  18.4) (via SPXW261218P6550)`); `as_of`/`source`/`stale`
  and `dte` as the SPXW chain's;
- **whole-dollar strikes only.** Most XSP expirations list whole
  dollars only, so the rows an
  SPXW 5-point (or 25-point) strike would make — 652.5, 776.5 — are dropped,
  and with them their warnings. A fractional row stays when the book holds
  that exact XSP contract (a sheet leg at 652.5 still shows its Pos) or the
  model registered that exact XSP contract through `set_model_contracts` —
  never because of an SPXW contract (a modeled SPXW P7725 does not pin an
  unlisted XSP P772.5). An SPX chain is never filtered.

**Greek units, the one rule:** chain greeks are per contract in the chain
underlying's own points; position, `Leg`, ticket and risk-graph greeks are in
points of the **active** underlying. The two differ for XSP alone, whose
position greeks are SPX-point exposure. Against the XSP option's **own** (chain) greeks that is delta × 0.1, gamma
× 0.01, theta × 1 and vega × 1. So an XSP put showing delta −0.30 on the XSP
chain shows −0.03 on its `Leg` row, and one showing gamma 0.0040 there shows
0.00004.

### `set_model_contracts`
Register the contracts the model holds legs in, so the market service quotes
them along with the book.
```jsonc
// request — the COMPLETE set; an empty list clears it
{ "request": { "contracts": [ ModelContract, ... ] } }
// response
{ "contracts": 3, "quoted": 3, "missing": ["SPXW261016C7700"], "refreshed": true,
  "detail": null }    // one sentence when the refresh failed or timed out (the contracts are still registered)
```
#### ModelContract
A `Contract` minus its derived fields:
```jsonc
{ "underlying": "SPX", "root": "SPXW", "expiry": "2026-10-16", "settlement": "pm",
  "strike": 7700.0, "right": "call", "multiplier": 100 }
```
`underlying` defaults to the active underlying and `multiplier` to 100
when absent. Under SPX it may also be `XSP`: an XSP contract takes root `XSP`
and `settlement` `pm` (XSP is always PM-settled; there is no `XSPW`) and may
have a fractional strike (`652.5`). The provider is asked for it and, in case
it has none, for its SPXW proxy, so `quoted` counts it when either has a
mark; `missing` and `missing_quote` name the XSP code. A stock's contract
takes the symbol as its root, and `pm`. Any other key — `osi`, `tos_code` — is **ignored, not refused**,
so the SPA can send a chain row's whole `contract` object as is.
`settlement` and `right` are lowercase, as `Contract` writes them.

The set replaces the market service's **extra quote universe**: every
refresh quotes the book's contracts ∪ these. The command then runs one
refresh **and waits for it** (bounded by the refresh loop's own deadline —
four refresh intervals, between 30 s and 300 s), so the very next
`risk_graph` prices the modeled legs off their own quotes instead of a
neighbouring strike's vol. That refresh publishes a snapshot like any other,
so a `snapshot` event follows. `contracts` is the number of distinct
contracts registered; `quoted` and `missing` (TOS codes) are read off the
snapshot current afterwards — "quoted" means a quote with a mark. A refresh
that fails or overruns is **not** an error: `refreshed` is `false`, `detail`
says why, the contracts stay registered, and the next scheduled refresh
quotes them.

The extras live on the running market service only. They do **not** survive
a change of underlying (`set_underlying` clears them) or a runtime swap — a
source change, a settings save, entering or leaving the
demo book — so the SPA registers its set again on `app_ready` and
`trades_changed`. Not part of the contract dump: it is stateful.

Validation happens before anything is registered, so a refused request
leaves the previous set exactly as it was: 422 `out-of-range` for more than
64 contracts, or any contract out of range; 400 `bad-request` for any
contract that is malformed — both as for a model leg, below.

### `model_orders`
The model legs as thinkorswim (TOS) order strings, grouped into the spreads
TOS names — what the ticket's **Orders** block lists and its Copy buttons put
on the clipboard.
```jsonc
// request — Model legs exactly as `portfolio` carries them (default [])
{ "request": { "model_legs": [ { "contract": ModelContract, "qty": -1 }, ... ] } }
// response
{
  "orders": [
    {
      "strategy": "iron_condor",   // single | vertical | calendar | diagonal | butterfly | straddle | strangle | condor | iron_condor
      "side": "sell",              // "buy" | "sell"
      "qty": 1,                    // order quantity, > 0; the line writes it +n / -n
      "line": "SELL -1 IRON CONDOR SPX 100 16 OCT 26 [AM] 7600/7700/6900/6800 CALL/PUT @70.85 LMT",
      "net_price": 70.85,          // the number after `@`; null (and no `@… LMT`) when a leg has no finite value
      "legs": [ { "contract": Contract, "qty": -1 }, ... ],  // the WHOLE order's signed legs, in the line's order
      "unquoted": []               // TOS codes priced off a neighbour's vol, not a quote; usually empty
    },
    { "strategy": "single", "side": "buy", "qty": 2,
      "line": "BUY +2 SPX 100 20 NOV 26 [AM] 7000 PUT @58.80 LMT", ... }
  ],
  "text": "SELL -1 IRON CONDOR …\nBUY +2 SPX 100 …\n"   // every line, each newline-terminated; "" with no orders
}
```
The legs are validated and netted exactly as **Model legs** below (the same
refusals, the same slugs). The netted bag is then split by
`wingspan_core::tos_format::group`: legs of one underlying form one bag, in
which a one-expiry order keeps to one root (`(Weeklys)` is per order, so one
date token means one root) while a `CALENDAR` or `DIAGONAL` may cross
`SPX`/AM and `SPXW` (`[AM]` is per expiry); the named spreads are peeled
off greedily, highest priority first — `IRON CONDOR` (an iron butterfly is
one too), `BUTTERFLY` (broken wings included), `CONDOR`, `VERTICAL`,
`CALENDAR`, `DIAGONAL`, `STRADDLE`, `STRANGLE` — each taking as many whole
units as every leg allows, and whatever is left is written as singles. The
split is also tried with `BUTTERFLY` and `CONDOR` ahead of `IRON CONDOR`
(whose verticals can otherwise be cut out of the middle of a fly — a put
broken-wing fly beside a call spread is also an iron condor beside a put
spread), and whichever gives fewer orders wins, the flies on a tie. So an
unbalanced position becomes smaller named orders (`+1/−3/+2` is a
`BUTTERFLY` and a `VERTICAL`), never a `~BUTTERFLY` ratio or `BACKRATIO`
line. The same legs in any order give the same orders, sorted by that
priority, then by expiry.

Each line is written the way TOS prints it — the nearer-the-money strike
first (calls ascending, puts descending), the far expiry first on a
calendar or diagonal, `[AM]` on every AM expiry, `(Weeklys)` for `SPXW`, no
`GTC`/exchange tail. An XSP order names `XSP` (`BUY +10 XSP 100 18 DEC 26 650
PUT @3.80 LMT`), never `[AM]`, and `(Weeklys)` exactly when one of its
expiries is not the third Friday of its month (`SELL -1 VERTICAL XSP 100
(Weeklys) 23 OCT 26 655/650 PUT @0.42 LMT`); SPX and XSP legs never
share an order (the groups split by underlying first) — so `BUY` is the debit form of a spread and `SELL` the
credit form. `net_price` is the per-unit net **mark**: each contract valued
with the same `value_now` a model leg is entered at, summed with the order's
own per-unit quantities, and written side-relative (positive for a debit
bought or a credit sold; a diagonal bought for a credit reads `@-1.20`).
Multi-leg orders round to the cent; a single SPX/SPXW leg to the SPX tick
($0.05 below $3.00, $0.10 at or above), and a single XSP leg to the cent on
its own price — Cboe lists Mini-SPX options at a $0.01 minimum
increment for every premium (`@1.23`, `@4.37`; a positive value never
rounds to `0.00`, it becomes `0.01`), and a single leg on a stock to $0.01
below $3.00, $0.05 at or above. Halves round away from zero. (The XSP
order spelling itself is still unverified against a real TOS paste.) It is
a starting limit, not advice: the trader
sets their own in TOS.

No model (an empty list, or legs and units that net to zero) is `{ "orders": [],
"text": "" }` and needs no market. Any leg or unit needs a snapshot: 503
`no-market-data` when there is none, as `portfolio` answers. Every line
round-trips through the test-only order parser
(`docs/DATA-FORMATS.md` §"Writing orders").

### Model legs
`risk_graph`, `what_if`, `portfolio` and `model_orders` each accept an optional
```jsonc
"model_legs": [ { "contract": ModelContract, "qty": -2 }, ... ]     // default []
```
`qty` is a signed whole number of contracts (+ long, − short). Every leg is
validated, then legs on the same contract are **summed** and a zero total is
**dropped**; what remains becomes the legs of one synthetic position with
the id `"model"` (a trade id always ends in its open date, so it cannot
collide with one), priced by the same engine as every trade:

- **Each leg is entered at the current mark.** Its average cost is the
  model's value of the contract right now — exactly the quote's own mark
  when the snapshot quotes it (the IV solve reproduces it), else the model
  value at a neighbouring strike's vol, in which case the `risk_graph`
  response carries a `missing_quote` warning for that contract (call
  `set_model_contracts` to have it quoted). The position's net cash flow is
  `−Σ qty · mark · multiplier` and its fees are zero.
- **So the model is worth exactly nothing today at spot**, and the
  invariant "the `t0` line at spot equals `pnl_total`" holds with or without
  it. What the model changes is the *shape*: away from spot, at a later
  date, under a vol shift.
- **Explicit ids are those trades plus the model; empty ids are the model
  alone** — in all three commands. An empty list is the only way a request
  can say "no trades", so once there is a model it cannot also mean "the
  whole book": a trader who has selected nothing on the Positions tab sees
  what the modeled legs do on their own. With no model legs, empty keeps
  each command's old meaning (the whole open book for `risk_graph` and
  `what_if`, the empty set for `portfolio`), so nothing changes for a caller
  that sends none. "A model" means legs that survive the netting above:
  legs that all net to zero are no model, and empty ids then keep the old
  meaning too. (`service::positions_with_model` is the one rule.)
- `risk_graph`: `per_trade` gains a curve per date with `trade_id:
  "model"` — with empty `trade_ids`, the only curve, and every line equals
  it. With the model alone the `t0` line at spot is `0`, which is the
  invariant above with no trades in the sum.
- `what_if`: as `risk_graph` — the selected trades plus the model, or the
  model alone.
- `portfolio`: the model adds greeks and weighted vega, never P&L or
  `count` (see `portfolio`).

Refused before anything is priced:

| status | slug | when |
|---|---|---|
| 422 | `out-of-range` | more than 64 legs; a `qty` of 0, or past ±999; a strike ≤ 0 or > 100000; an expiry before the valuation date (only `commit_model` accepts one, and only to close it — see there), or more than 20000 days after it |
| 400 | `bad-request` | an `underlying` other than the active one or its product ("a modeled contract must be on SPX or XSP, not FOO", "… on AAPL, not SPX"); a root that is not 1–6 capital letters or digits; a root of another underlying (`SPXW` on XSP, `XSP` on SPX) or one that is none of this one's ("XSPW is not an XSP root"); a `settlement` the root's own rule contradicts (`SPX` is AM, `SPXW`, `XSP` and every stock PM); a strike with more than 3 decimals (no option symbol can carry it); a `multiplier` of 0 |

A fractional `qty`, an unknown `right` or `settlement`, or a missing required
field never reaches the engine at all: Tauri rejects the call with its own
bare string, and the dev server with `invalid-request-body` (see Errors).

### Model units
Additive since 0.10.0. The same four commands accept an optional
```jsonc
"model_units": [ { "underlying": "AAPL", "qty": 100 }, ... ]     // default []
```
units of the underlying itself: `underlying` (required) is a product of the
active group, `qty` a signed whole number of shares or index units.
`set_model_contracts` is not told about them; they need no quote.

They follow the rules of model legs: entries on one product are summed, a zero
total is dropped, and what remains joins the `"model"` position beside the
legs. "A model" is legs **or** units that survive netting. A unit is entered at
its level now (the active spot; XSP's own level when the snapshot has one, else
SPX ÷ 10), so it too is worth nothing today at spot. Its value is a straight
line, the same at every date and vol shift: one dollar per point, a tenth of an
SPX point for an XSP unit; its delta is 1 (XSP 0.1) and it has no other greek.

| status | slug | when |
|---|---|---|
| 422 | `out-of-range` | a `qty` of 0 or past ±100000 ("a modeled quantity of 0 is not a whole number of shares between 1 and 100000 either way"; "units" for an index); more than 64 entries ("65 modeled units is more than the 64 a model holds") |
| 400 | `bad-request` | an `underlying` that is not a product of the active group ("a modeled unit must be on SPX or XSP, not AAPL") |

In `model_orders`, shares are orders of their own and index units, which
cannot be traded, are notes. Both fields are absent when empty:
```jsonc
"stock_orders": [ { "side": "buy", "qty": 100, "symbol": "AAPL",
                    "price": 343.5,                      // the level to the cent; null = no `@… LMT`
                    "line": "BUY +100 AAPL @343.50 LMT" } ],
"notes": [ "SPX units are not tradable: no order line for +5 SPX." ]
```
`text` is the option lines, then the stock lines; never the notes. The stock
line is unverified against a real TOS paste.

### `commit_model`
Additive since 0.6.0. Book the model legs into the **active model account**
as if they had been traded right now: closing rows are marked closed, new
rows are appended, and the account's CSV file is rewritten. The only file
this command ever writes is the active model account's own
`<state_dir>/accounts/<slug>.csv` (and its `.bak`) — never a Google Sheet,
an imported CSV, `[trades] csv_path`, or the demo book.
```jsonc
// request
{ "request": {
    "legs": [ { "contract": ModelContract, "qty": -1, "price": 12.35 },   // price optional / null = the current mark (an expired contract: its settlement)
              { "contract": ModelContract, "qty": 1 } ],
    "trade_ids": ["m1-2026-07-14"],   // trades the legs may close against, and/or add to; [] = none
    "new_trade_name": null,           // string | null; non-empty (after trimming) = open rows go to a NEW trade of that name
    "dry_run": true } }               // true = plan and answer, write nothing
// response (both modes)
{
  "committed": false,                 // true only when the file was written
  "account": { "id": "iron-fly-lab", "name": "Iron fly lab" },
  "date": "2026-12-11",               // the valuation date written as Opened / Closed (an expired contract's close: its expiry — see lines[].date)
  "trade": { "id": "m1-2026-07-14", "name": "M1", "new": false },   // where opening rows go; null when nothing opens
  "legs": [                           // the netted legs, with the price each is booked at
    { "contract": Contract, "qty": -1, "price": 12.35, "price_source": "given" },   // "given" | "mark" | "settlement"
    { "contract": Contract, "qty": 1,  "price": 3.10,  "price_source": "mark" }
  ],
  "lines": [                          // one per row closed (fully or partly) or added, in file order
    { "action": "close", "trade_id": "m1-2026-07-14", "side": "sell", "qty": 1, "tos_code": "SPXW261218P6500", "price": 12.35, "fees": 1.26, "date": "2026-12-11" },
    { "action": "open",  "trade_id": "m1-2026-07-14", "side": "buy",  "qty": 1, "tos_code": "SPXW261218P6400", "price": 3.10,  "fees": 1.26, "date": "2026-12-11" }
  ],
  "rows_closed": 1,                   // existing rows marked closed (a split row counts once)
  "rows_split": 0,                    // of those, partly closed: each adds one still-open remainder row
  "rows_added": 1,                    // new opening rows appended
  "fees": 2.52,                       // Σ lines[].fees
  "net_cash": 922.48,                 // credit +, debit −, after fees: Σ (−signed fill qty × price × 100) − fees
  "trades_open": 5, "trades_closed": 3  // the account's counts after the commit (a dry run: as they would be)
}
```
`legs` and `dry_run` are required; `trade_ids` defaults to `[]` and
`new_trade_name` to `null`. The checks run in this order, so the first
refusal is predictable: `account-read-only`; the legs (`out-of-range` /
`bad-request` exactly as Model legs, then `invalid-commit` for a
multiplier, conflicting prices or nothing to commit, then `out-of-range`
for a price); `trade_ids` (`out-of-range` past 64, `not-found`,
`invalid-commit` for a closed trade); `new_trade_name` (`invalid-commit`);
prices (`no-market-data`, then `commit-unpriced`); the plan (`invalid-commit`
for "name the new trade", a clashing new trade id or an expired contract
that would open, `out-of-range` for size); then the read-back (`internal`).

`trade_id` on a line is the trade the row belongs to — a new trade's id is
the one it will have (`Trade.id` rule: name slug + the valuation date).
`side` is the side of the **fill**: a close of a short row is a `buy`.
`qty` is unsigned. `price` and `fees` are per line, `price` per contract in
the contract's own dollars (an XSP leg's are XSP's). Every money field is
rounded to the cent except `price`, which is exactly what is written.

**Units of the underlying** (additive since 0.10.0) go in an optional `units`
beside `legs`, which may then be `[]`:
```jsonc
"units": [ { "underlying": "AAPL", "qty": 100, "price": 343.5 } ]    // price optional / null = the level now, to the cent
```
and come back, when there are any, as `"units": [ { "underlying", "qty",
"price", "price_source" } ]` (`"given"` or `"mark"`). They are checked as
[Model units](#model-units) and then exactly as legs are: the same `price`
limits, conflicting prices refused, "nothing to commit" judged over legs and
units together, the same closing-first rule per product. Their `lines` have the
bare symbol as `tos_code`; their money is `qty × price`, with no ×100; they
never expire; and their fee is the account's `fee_per_share` for a stock and
nothing for an index. SPX and XSP units are different products and never close
each other, but may share a trade with each other and with SPX and XSP options.

`date` on a line (additive since 0.6.1) is the date the row is written
with: the response's `date` (the valuation date), or the contract's expiry
for the close of an expired contract (below).

**Which account.** The active source must be a registered model account
(`trade_source.account.writable: true`); anything else — a live sheet, an
imported CSV, a `[trades]` config source, the demo book, nothing loaded — is
422 `account-read-only`, **dry run included**, so the SPA can never preview
a commit it could not make. The file is planned against its **current bytes
on disk**, not the published book, so `trade_ids` resolve against what is
actually there.

**The legs** are validated and netted exactly as [Model legs](#model-legs)
(the same limits, slugs and order), plus: a `multiplier` other than 100 is
422 `invalid-commit` (a Legs row cannot carry one); two legs on one contract
with different `price`s are 422 `invalid-commit` — and a leg with no
`price` (or `null`) beside one that gives a price is a conflict too, since
"at the mark" and a typed fill disagree; legs that net to nothing
are 422 `invalid-commit` ("nothing to commit"). `price`, when given, is ≥ 0,
≤ 100000 and has at most 4 decimals (422 `out-of-range` otherwise), and is
written exactly as given. When it is absent or `null` the leg is booked at
its **current mark** — the number [Model legs](#model-legs) enters it at
(`value_now`), rounded to the cent (halves away from zero) — but only when
the snapshot **quotes** the contract with a mark (an XSP leg: itself or
its SPXW proxy), the rule `set_model_contracts` reports `missing` by. A leg with no
price and no such quote is 422 `commit-unpriced`, naming every such
contract: an interpolated model value is never written as a fill. With no
snapshot at all and a leg needing a mark: 503 `no-market-data`.

**Expired contracts** (since 0.6.1). Nothing is ever committed for an
expired leg on its own: left in the account it is valued at its settlement
like in every book (`docs/DOMAIN.md`). Recording that settlement is the
trader's explicit Close + Commit, so `commit_model` — and nothing else that
takes model legs — accepts a contract whose expiry is **before the valuation
date** (the book's own test; a contract expiring *today* is not expired and
commits like any live leg: today's date, the fee, the mark or a given
price). Such a leg:

- may **only close**: its whole quantity must be absorbed by open rows of
  that contract in the trades `trade_ids` names. Any quantity left to open —
  more than is held, the same direction as held, or no trade named — is 422
  `invalid-commit` naming the contract and its expiry: "SPXW261204P6500
  expired on 2026-12-04: an expired contract can only close what the chosen
  trades hold open, and 1 of its 3 would open a new position". A row it
  would close that was `Opened` after the expiry is 422 `invalid-commit`
  too (the Closed date would precede it);
- is booked at the given `price`, else at its **settlement** — exactly the
  value the book holds the leg at (a post-settlement quote, else intrinsic
  against the close recorded for its expiry, else against the current
  level; `docs/DOMAIN.md`), to at most 4 decimals, with `price_source:
  "settlement"`. No level known at all is 422 `commit-unpriced` ("no
  settlement value is known for …"); no snapshot is 503 `no-market-data`;
- carries **no fee** (an expiration is not a trade): its lines have `fees:
  0` and the rows it closes keep their own fees;
- is written with `Closed` = the contract's **expiry date**, not the
  valuation date, and `Close Price` = that price (its lines' `date` says so).

Unexpired legs in the same request are committed exactly as above. The
SPA's Close finds these contracts in each selected trade's `expired_legs`
([ExpiredLeg](#expiredleg)), since they are no longer in its `legs`.

**Closing first, then opening.** For each netted contract, quantity that
**opposes** open quantity of that contract in the trades named by
`trade_ids` closes those open rows, oldest first (by `Opened`, then the
`Key` instant, then file order) across all of them. An open row is a parsed
row with no `Closed` date. A row closed completely gets `Closed` = the
valuation date, `Close Price` = the price and `Status` = `Closed`; a row
closed partly is **split** into a closed row and a still-open remainder
(`docs/DATA-FORMATS.md` §"Writing rows"). Whatever quantity is left — all
of it when nothing opposes — **opens** new rows, one per contract:

- in a **new trade** named `new_trade_name` when that is non-empty;
- else in the one trade `trade_ids` names, when it names exactly one;
- else 422 `invalid-commit` ("name the new trade") — which is also the
  answer to `trade_ids: []` with no name and anything to open.

A commit that only closes needs no name and answers `"trade": null`.

Closing several trades at once that hold the same contract in **opposite
directions** cannot close both: the legs are netted per contract (on the
ticket and again here), so the two closing quantities cancel and nothing is
committed for that contract — commit such trades one at a time.

`trade_ids`: at most 64, duplicates collapsed; an id that is not a trade in
the account file is 404 `not-found`; a closed trade is 422 `invalid-commit`.
`new_trade_name` is trimmed; it must then be 1–64 characters with no `|`,
no control character (newline, tab, …) and not start with `=`, `+`, `-` or
`@` (a spreadsheet would read it as a formula) — 422 `invalid-commit`
otherwise. A new trade whose id would equal an existing trade's (same name
slug, opened the same day) is 422 `invalid-commit`: add to that trade
instead.

**Fees** are the account's own (`accounts`): every row a commit opens
carries `|qty| ×` the per-contract fee for its underlying
(`fee_per_contract` for SPX/SPXW, `fee_per_contract_xsp` for XSP,
`fee_per_contract_other` for everything else), and a
close **adds** `|qty closed| ×` that fee to the row it closes — except the
close of an expired contract, which adds nothing.

**Round-trip safety.** The new file content is built in memory and **parsed
back with the same parser and assembler the book loads through** before
anything is written: every untouched row must be byte-for-byte what it was,
no new error-severity warning and no new skipped row may appear, and every
trade's open position per contract must equal the old one plus exactly what
was committed. Anything else is 500 `internal` ("the commit would not read
back as intended; nothing was written") and the file is untouched. A
result past the 8 MiB Legs-file limit is 422 `out-of-range`. An account
file someone edited by hand so that its header no longer carries a column
a commit writes (`#`, `Trade`, `Side`, `Qty`, `Opened`, `Open Price`,
`Closed`, `Close Price`, `Fees`, `OCC Symbol`, `Key`) is 422
`invalid-trade-source` naming the column — a commit never adds a column.

**Writing** (not on a dry run): the previous content is kept as
`<slug>.csv.bak` (one generation, `0600`, atomically), the new content
replaces `<slug>.csv` atomically (temp file in the same directory +
rename, `0600`), the book is re-read from the file exactly as `reload` does
(the cache refreshed), the quote universe follows the new book, a refresh
is requested, and `trades_changed { "reason": "reload" }` is emitted. Rust
checks before writing that the target is the registered account's own
regular file inside `<state_dir>/accounts/` — not a symlink, not anything
else. Commits are serialised against each other and against source changes.
A failed write is 500 `internal` with the file as it was.

On success the SPA clears its model legs, invalidates what depends on the
book (the set `set_trade_source` invalidates, plus `accounts`) and says
what was committed. Not part of the contract dump: it is stateful.

## The book

Boot **publishes the cached book first and refetches in the background**,
emitting `trades_changed { "reason": "fetch" }` only when the digest
changed; an offline boot answers from the cache with `"stale": true`.

### `reload`
No request body. Re-fetch the sheet (or re-read the CSV file) and
re-assemble the book now. →
`{ "reloaded": true, "trades": 6 }` — `trades` is the open-trade count after
the reload (closed trades are not counted).

A reload fails for the same reasons `set_trade_source` does: `sheet-
unreachable` (a network error, a timeout, a 5xx, or a response past the
size limit), `sheet-not-shared` (redirected to `accounts.google.com`, or a
401/403), `sheet-tab-not-found` (a 200 carrying gviz's own error payload),
or `invalid-trade-source` (a CSV Wingspan can no longer parse, or a
required column no longer in the header). In every one of those cases the
previous book **stays on screen** — a reload never blanks the dashboard on
a bad fetch. Nothing loaded at all is not a failure — it reloads to an
empty book. `invalid-trades-root` is retired.

### `trade_source`
No request body. Which book is loaded and how that was decided. A sheet is
fetched over the network on each reload; a CSV file is read **in place** —
never moved, renamed or changed. (The rows either one yields are cached
inside the `0700` state directory, as `docs/CONFIG.md` describes, unless
`[trades] cache = false`.)
```jsonc
{ "kind": "sheet",            // "sheet" | "csv" | "config" | "demo" | "empty"  ("manual" reserved)
  "label": "docs.google.com/…/1AbCdE…abcd · Legs",  // masked; the full id is never here
  "tab": "Legs",              // null for a CSV source
  "path": null,               // the CSV's full path when kind is "csv"; null otherwise
  "open_trades": 6, "closed_trades": 2, "legs": 39, "rows_skipped": 2,
  "chosen_at": "2026-09-16T15:04:00Z",   // when this source was imported
  "fetched_at": "2026-09-16T15:04:02Z",  // when its bytes were last read
  "stale": false,             // true when the book on screen came from the cache
  "detail": null,             // one sentence when the last fetch failed
  "auto_refresh_secs": null,  // [trades] poll_secs when polling is on
  "recent": [ { "kind": "sheet", "label": "docs.google.com/…/1AbCdE…abcd · Legs", "tab": "Legs" } ],
  "account": { "id": "sheet:3f9a0c1b2d4e", "name": "docs.google.com/…/1AbCdE…abcd · Legs",
               "kind": "live", "writable": false } }   // additive since 0.6.0; null for demo / empty
```
`"kind": "empty"` with `"label": null` is not an error: a fresh install has
no source until one is imported.

`recent` is the sources loaded before, most recent first, de-duplicated and
capped at five; a CSV entry whose file no longer exists is pruned before
the list is sent. A model account's own file is never a `recent` entry —
model accounts are listed by `accounts` from their registry — so switching
between model accounts can never push the live sheet off this list.

`account` (additive since 0.6.0) is the active source **as an account**
(see [Accounts](#accounts)) — `{ id, name, kind, writable }`, the same
values that account's row in `accounts` carries — or `null` when the book
is the demo book or nothing is loaded. A model account is still `"kind":
"csv"` here, with `path` its file under `<state_dir>/accounts/`; `account`
is what tells it apart from an imported CSV. A `[trades]` config source
(`"kind": "config"`) is the `live` account of its sheet or the `import`
account of its CSV — an `import` (`writable: false`) even when `csv_path`
names a model account's file: only a file *chosen* as the source (`"kind":
"csv"`) is that model account, so selecting the model account's own row in
`accounts` is what makes it writable.

**The share link is bearer-equivalent.** The full sheet id is never in this
DTO, never in `app_config`, never in `settings_read` and never in the log —
only the masked `label` is, exactly as `[schwab] token_path`'s secret is
handled.

### `probe_trade_source`
```jsonc
{ "request": { "source": { "kind": "sheet", "url": "https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd/edit#gid=123456789", "tab": "Legs" } } }
{ "request": { "source": { "kind": "csv",   "path": "/home/trader/Downloads/legs.csv" } } }   // path only ever from pick_csv_file
{ "request": { "source": { "kind": "manual" } } }                                             // reserved — 422 today
```
→
```jsonc
{ "label": "docs.google.com/…/1AbCdE…abcd · Legs", "tab": "Legs",
  "columns_found":   ["Trade","Side","Qty","OCC Symbol","Opened","Open Price","Closed","Close Price","Status","Fees","Mark","Expiry","#","Key"],
  "columns_missing": [],            // required columns not in the header — non-empty means the import would be refused
  "columns_absent":  [],            // expected columns missing or entirely blank
  "columns_ignored": ["Days","Band"],
  "rows": 41, "legs": 39, "rows_skipped": 2,
  "trades": { "open": 6, "closed": 2 },
  "warnings": [ /* Warning */ ] }   // no "note" key at all unless there is one to read
```
What the source holds if it were imported. **Persists nothing, loads
nothing, publishes nothing** — it is the "is this the sheet you meant?"
half of a two-step choice, so a wrong paste costs a glance instead of the
book already swapped. `columns_found` names every logical column the
header carries; `columns_missing` are required columns (`Trade`, `Side`,
`Qty`, `OCC Symbol`) not found at all — non-empty here means the import
would be refused; `columns_absent` are expected columns (`Opened`, `Open
Price`) missing or entirely blank — the import is still accepted, without
cost basis or DIT; `columns_ignored` are header columns Wingspan does not
read at all. `note` is **absent** unless there is something worth reading
first — the key is omitted, not `null` (the one field of this DTO that is
not always present). A published `/d/e/<id>/pub` link is the case that
produces one today: such a link cannot select a tab by name, so the note
says which tab was actually read.

### `set_trade_source`
Takes the same request `probe_trade_source` takes (see above). Persists to
`<state_dir>/trade_source.json` (mode `0600`) **before** anything moves,
then applies like a restart: new book, new quote universe, a
`trades_changed { "reason": "reload" }` event, the cached market snapshot
dropped and a refresh requested at once. → the same shape `trade_source`
answers.

The previous source is left exactly as it was on failure. Errors:

| status | slug | when |
|---|---|---|
| 422 | `sheet-not-shared` | the fetch was redirected to `accounts.google.com`, or answered 401/403 — the sheet is not shared with anyone-with-the-link |
| 422 | `sheet-tab-not-found` | the fetch answered 200 with gviz's own error payload — no tab of that name in that spreadsheet |
| 422 | `sheet-unreachable` | a network error, a timeout, a 5xx, or a response past the size limit; the previous book stays on screen |
| 422 | `invalid-trade-source` | a URL or path Wingspan will not use (bad shape, a host that is not `docs.google.com`, a CSV path that did not come from the picker), a spreadsheet id `docs.google.com` answers `404` for, a CSV it cannot parse, or a required column the header does not carry |
| 500 | `internal` | a state directory that cannot be written |

`{ "kind": "manual" }` is reserved for a future manual leg-entry seam and
also answers `invalid-trade-source` today.

**No user-typed string is ever fetched verbatim:** Rust extracts the
spreadsheet id and builds the request URL itself, and only
`docs.google.com` is reachable — redirects are followed only back to the
host the request started on, or to `accounts.google.com` (the signal a
sheet is not shared). **The webview never talks to Google** —
`tauri.conf.json`'s CSP `connect-src` forbids it.

**And no JS-supplied path is ever read.** In the desktop app both commands
refuse a `"kind": "csv"` path that Rust does not already know, with 422
`invalid-trade-source`. A path is known when it came from this process's
own `pick_csv_file` (the user chose it in the OS chooser and confirmed it),
or it is `[trades] csv_path`, or it is the active source or one of
`trade_source.json`'s `recent` entries, or it is a registered model
account's own file under `<state_dir>/accounts/` (Rust created it; since
0.6.0). So an XSS in the webview cannot use
the probe — whose `columns_ignored` echoes header text back — to read a
file the user never named. The dev server is a localhost development tool
with no picker and no such gate; its CSV path comes from `--legs`, a typed
path or a recent entry.

### `clear_trade_source`
No request body. **Clear** — Wingspan stops showing the trades; nothing of
the user's is touched. → the same shape `trade_source` answers, with
`"kind": "empty"`.

**No byte of your sheet or your CSV file is read, moved, renamed or
removed** — the whole command touches only `<state_dir>`: the pointer in
`trade_source.json` is forgotten (the cleared source going to the front of
`recent`, so loading it again is one click), the cached copy
(`trade_source_cache.csv` + `trade_source_cache.json`, both `0600`) is
deleted, and the cached market snapshot is dropped, because its quote
universe was that book's own contracts. The book then falls back to
`[trades]` config, to the demo book (if `load_demo` is in effect), or to
nothing (`"kind": "empty"`). A `trades_changed` event follows.

With nothing to fall back to, Clear still succeeds — stopping the display
is the point. Idempotent: clearing with nothing loaded changes nothing.

Clearing a **model account** is the same: the pointer and the cache go,
but `<state_dir>/accounts/` — every account's CSV, its `.bak` and
`accounts.json` — is never touched, and the account stays in `accounts`,
one click from being selected again. Removing a model account for good is
`delete_account`.

### `pick_csv_file`
No request body. `async` — opens the native file chooser and returns
`{ "path": "…" }`, or `null` on cancel. `null` means a cancel and nothing
else: a file the user really chose that this computer has no path for is a
422 (`unprocessable`) naming the reason — the slug the retired directory
picker answered for the same case — never a silent `null` the SPA would
read as a cancel. Beyond that it fails only when the chooser itself never
answers (500). Every outcome — the chooser opening, the path chosen, a
cancel, a refusal — is one `info`/`warn` line in the log, so a pick that
goes wrong on a machine nobody can attach to still says where it went.
Desktop-only; opened from Rust so an XSS in the webview cannot summon a
file chooser on its own (there is no `dialog:allow-open` permission in
`capabilities/main.json`). `pick_csv_file` is the sole native picker for the
trade source, and the only writer of `[trades] csv_path`.

Before returning, it shows a second, Rust-side confirmation naming the file
and what will happen to it — that it is read where it sits and never moved,
renamed or changed, and that a copy of the rows it reads is kept in the app's
own state directory (`[trades] cache = false` opts out). Confirming is also
what **admits** that path to `probe_trade_source`/`set_trade_source` (above):
a `csv` path Rust does not already know is refused.

### `open_sheet`
No request body. Desktop-only; opens the active sheet's real URL in the
system browser. The URL is rebuilt Rust-side from the stored source — it
is never handed to JS. Answers whenever the active source is a sheet —
including the `"kind": "config"` rung, since a deployer's `[trades]
sheet_url` is one; a file source or the demo book is refused with
`unprocessable`.

### `load_demo`
No request body. Show the bundled synthetic book. Ignores and never
touches `trade_source.json` — pricing the user's real positions off
synthetic fixtures because of a stray menu click would be a lie the app
told them — so `leave_demo` restores the real source exactly as it was. →
the same shape `trade_source` answers.

### `leave_demo`
No request body. Put the real book back: the saved source is honoured
again, the clock is the system clock, and the credentials are the ones the
process booted with. → the same shape `trade_source` answers.

## Accounts

Additive since 0.6.0. An **account** is a book the trader can switch to in
one click — what OptionNet Explorer calls an account. There are three kinds:

| kind | what it is | written by Wingspan? |
|---|---|---|
| `live` | a Google Sheet source — an imported sheet, or a `[trades] sheet_url` default. It tracks the real brokerage account. | never |
| `model` | a Legs CSV Wingspan **created and owns**, `<state_dir>/accounts/<slug>.csv`, listed in `<state_dir>/accounts.json`. Trades are modeled into it with `commit_model` and tracked over time with no brokerage behind them. | only by `commit_model` (created by `create_account`, deleted by `delete_account`) |
| `import` | a CSV the user picked (`pick_csv_file`) or `[trades] csv_path` — read in place, exactly as before 0.6.0 | never |

Selecting an account is selecting a trade source: it goes through
`set_trade_source`'s whole path (persisted to `trade_source.json` first,
new book, new quote universe, `trades_changed { "reason": "reload" }`, the
cached snapshot dropped and a refresh requested). **No path and no share
link ever comes from JS**: an account is named by its `id`, and Rust looks
up the request it already holds — a model account's path it built itself,
a sheet's stored share link (which never leaves Rust; only the masked label
does), an import's known path.

**Ids** are stable across launches and opaque to the SPA:

- a model account: its slug, `[a-z0-9-]`, 1–48 characters (`iron-fly-lab`);
- a live account: `sheet:` + the first 12 hex digits of SHA-256 over
  `"<spreadsheet id>\n<tab>"` (`sheet:3f9a0c1b2d4e`) — never the id itself;
- an import: `csv:` + the first 12 hex digits of SHA-256 over the
  canonicalised path (`csv:7b21e04c9a10`).

A slug never contains `:`, so the three can never collide.

### `accounts`
No request body. Every account the menu offers. →
```jsonc
{
  "accounts": [
    { "id": "sheet:3f9a0c1b2d4e", "kind": "live",
      "name": "docs.google.com/…/1AbCdE…abcd · Legs",   // masked; the full id is never here
      "label": "docs.google.com/…/1AbCdE…abcd · Legs",  // the menu's second line
      "tab": "Legs",
      "active": true, "writable": false,
      "fees": null, "created_at": null },
    { "id": "iron-fly-lab", "kind": "model",
      "name": "Iron fly lab",
      "label": "accounts/iron-fly-lab.csv",
      "tab": null,
      "active": false, "writable": true,
      "fees": { "fee_per_contract": 1.26, "fee_per_contract_xsp": 1.26, "fee_per_contract_other": 0.65, "fee_per_share": 0 },
      "created_at": "2026-12-11T15:04:00Z" },
    { "id": "csv:7b21e04c9a10", "kind": "import",
      "name": "legs.csv",                               // the file's basename
      "label": "/home/trader/Downloads/legs.csv",        // the full path
      "tab": null,
      "active": false, "writable": false,
      "fees": null, "created_at": null }
  ],
  "active_id": "sheet:3f9a0c1b2d4e",   // null under the demo book or with nothing loaded
  "default_fees": { "fee_per_contract": 1.26, "fee_per_contract_xsp": 1.26, "fee_per_contract_other": 0.65, "fee_per_share": 0 }   // what New account prefills
}
```
The list is built from four places, de-duplicated by `id`: the active
source, `[trades]`'s configured default, `trade_source.json`'s `recent`
entries, and the `accounts.json` registry — so the live sheet stays listed
while a model account is active, and every model account stays listed
whichever source is active. Order: `live` accounts first (the active one,
then the configured default, then `recent` order), then `model` accounts
by name (case-insensitive), then `import` accounts in `recent` order.
Exactly one row has `active: true`, or none (`active_id: null`). `writable`
is `true` exactly for `model`, and the menu offers Delete (`delete_account`)
exactly on the `model` rows — which the command deletes, with one rare
exception it refuses with a sentence saying what to change (a model
account whose file `[trades] csv_path` names; see below). `fees` and `created_at` are non-null
exactly for `model`. Reading it costs no network and never fails: a registry that
cannot be read lists no model accounts (and `create_account` then refuses
rather than overwrite it — see below).

### `select_account`
`{ "request": { "id": "iron-fly-lab" } }` → the same shape `trade_source`
answers. Selecting the account that is already active answers
`trade_source` without re-reading anything. Otherwise it applies exactly
as `set_trade_source` with the request Rust holds for that id, and fails
the same ways, leaving the previous source as it was: `sheet-not-shared`,
`sheet-tab-not-found`, `sheet-unreachable`, `invalid-trade-source` (an
import whose file has gone, or a model account whose file has gone), 500
`internal`. An id `accounts` does not list is 404 `not-found`.

### `create_account`
```jsonc
// request — only `name` is required
{ "request": { "name": "Iron fly lab",
               "fee_per_contract": 1.26,       // optional; default 1.26 — SPX/SPXW, $ per contract per side
               "fee_per_contract_xsp": 1.26,   // optional; default 1.26 — XSP (since 0.6.1; was 0.70)
               "fee_per_contract_other": 0.65, // optional; default 0.65 — every other underlying (since 0.9.0)
               "fee_per_share": 0.005,         // optional; default 0 — a share of a stock or ETF, $ per side (since 0.10.0)
               "select": true } }              // optional; default true — switch to it at once
// response
{ "account": Account,             // its `accounts` row (`active` as it now is)
  "trade_source": TradeSource }   // what `select_account` answered; null when `select` was false
```
An omitted fee is the built-in default above — an omitted
`fee_per_contract_xsp` is 1.26 even when `fee_per_contract` is given
(it never follows the SPX fee). Accounts created before 0.6.1 keep the
fees `accounts.json` stores, and one created before 0.9.0 charges 0.65 for
the underlyings it has no fee for; one created before 0.10.0 charges nothing
per share.

Creates a **model account**: Rust derives the slug from `name` (lowercase;
every run of characters that are not ASCII letters or digits becomes one
`-`; leading/trailing `-` trimmed; at most 48 characters, cut at a `-` when
possible), creates `<state_dir>/accounts/` (`0700`) if needed, writes
`<slug>.csv` holding just the canonical Legs header (`docs/DATA-FORMATS.md`,
"Example header") at `0600` — created exclusively, never over an existing
file — then adds the account to `accounts.json` (`0600`, atomic). With
`select` it then selects it. A header-only Legs CSV is a valid **empty**
book: 0 trades, no error, no warning.

Refusals, before anything is written:

| status | slug | when |
|---|---|---|
| 422 | `invalid-account-name` | `name`, trimmed, is empty, longer than 64 characters, or holds a control character; it has no ASCII letter or digit to make a slug from; its slug is already a registered account's; a `<slug>.csv` is already in the accounts folder though the registry does not list it (it is never overwritten) |
| 422 | `out-of-range` | a fee below 0, above 100, or with more than 2 decimals; a `fee_per_share` below 0, above 1, or with more than 4; a 65th model account (at most 64) |
| 500 | `internal` | `accounts.json` exists but cannot be read or parsed (it is never overwritten by a create), or the directory or a file cannot be written |

A registry write that fails after the CSV was created removes that new,
header-only CSV again — the only file Wingspan ever deletes there, and only
one it created in the same call.

### `update_account`
```jsonc
{ "request": { "id": "iron-fly-lab",
               "name": "Iron fly lab II",       // optional: the display name only
               "fee_per_contract": 1.10,         // optional
               "fee_per_contract_xsp": 0.65,     // optional
               "fee_per_contract_other": 0.50,   // optional
               "fee_per_share": 0.005 } }        // optional
```
→ the account's `accounts` row. Changes the registry only: the slug, the
id and the file stay as they are, and fees apply to **future** commits —
rows already written keep theirs. Nothing is re-read and no event is
emitted. Refusals: 404 `not-found` for an id `accounts` does not list; 422
`account-read-only` for a `live` or `import` id (they have no fees or name
of Wingspan's to edit); 422 `invalid-account-name` for a name that fails
`create_account`'s rules or (case-insensitively, trimmed) equals another
model account's name; 422 `out-of-range` for a fee as above; 500
`internal` for a registry that cannot be read or written.

### `delete_account`
Additive since 0.6.1. `{ "request": { "id": "iron-fly-lab" } }` →
```jsonc
{ "deleted": { "id": "iron-fly-lab", "name": "Iron fly lab" },
  "trade_source": TradeSource }   // what `trade_source` answers after the delete
```
Deletes a **model account** for good: its entry in `accounts.json`, its
`<slug>.csv` and its `<slug>.csv.bak`. The SPA asks for confirmation first;
this command is the act. Only a model account can be deleted — the refusals
are the status and slug `update_account` answers for the same id, plus one
`update_account` does not have (the last case of the 422 row):

| status | slug | when |
|---|---|---|
| 404 | `not-found` | an id `accounts` does not list (the demo book has none) |
| 422 | `account-read-only` | a `live` or `import` id — a Google Sheet, an imported CSV or a `[trades]` config source is never deleted; also a model account whose file is the one `[trades] csv_path` names (deleting it would pull the configured book away) |
| 500 | `internal` | `accounts.json` cannot be read (it is never overwritten) or written; a file that exists but cannot be removed |

**What is removed, in this order** — chosen so a crash at any step leaves
a state boot reads without trouble: (1) the registry entry, atomically, so
nothing lists the account any more (a file left behind by a crash is an
orphan no account points at); (2) when it was the **active** account,
exactly what Clear does — the pointer in `trade_source.json` forgotten, the
trade-source cache deleted, the cached snapshot dropped, the book falling
back to `[trades]` config, the demo book or nothing, and `trades_changed {
"reason": "reload" }` — it never switches to another account on its own;
otherwise the active source is untouched (no reload, no event) and only
`trade_source.json` is pruned of any mention of the file (a `recent` entry,
or a pointer saved while the demo book is shown); (3) the two files, one
`remove_file` each on paths Rust builds from the registry's validated slug —
never a path from the request, never a directory — a missing one being no
error. A registered account whose file has gone still boots, lists and
deletes. Nothing outside `<state_dir>` is touched.

On success the SPA refreshes the account list and invalidates what depends
on the book, as after Clear.

## Time travel

Additive since 0.7.0. The app can look at a past instant as if it were the
present — like OptionNet Explorer's date picker: the book is re-assembled as
of that instant, every quote, mark, greek, settlement and chain comes from a
**history provider** at that instant, and `trades`, `trades_closed`,
`portfolio`, `risk_graph`, `what_if`, the chain and `commit_model` all treat
it as "now". Nothing about it is persisted: a restart, a settings save or
entering/leaving the demo always comes back Live.

A history provider is a market-data source that can serve option prices for
a past instant (`HistorySource` in `wingspan-marketdata`). Today the only one
is the synthetic fixture of the demo wiring (`--demo`, "Load demo book",
tests). With none configured the feature is **unavailable**: `time_travel`
says so (`available: false` and a `reason` sentence), every move is refused
with 422 `history-unavailable`, and the app is live-only exactly as before.

Every instant the app can look at is a **grid instant** of a New York regular
session: 15-minute steps counted from the 09:30 open, the close (16:00, or
13:00 on an early-close day) included. See `docs/DOMAIN.md`, "Time travel".

### `time_travel`
No request body. Never fails.
```jsonc
{
  "available": true,             // a history provider is configured
  "reason": null,                // one sentence when available is false:
                                 // "Option data is not available for past times: no configured
                                 //  market-data provider has historical option prices."
                                 // (the bar shows it as text beside the disabled control)
  "provider": "fixture",         // the history provider's name(s), ", "-joined; null when none
  "live": true,
  "at": "2026-08-31T16:00:00Z",  // the app's now: the selected instant, or the present when live
  "present": "2026-08-31T16:00:00Z", // the real present (never moves while travelling)
  "date": "2026-08-31",          // New York date of `at`
  "earliest": "2025-08-30",      // first New York date the provider can serve; null = unknown/none
  "session": { "open": "2026-08-31T13:30:00Z", "close": "2026-08-31T20:00:00Z" }, // null on a non-trading day
  "steps": {                     // where each button would land; null = that button is disabled
    "minus_1d": "2026-08-28T16:00:00Z", "minus_1h": "2026-08-31T15:00:00Z",
    "minus_15m": "2026-08-31T15:45:00Z",
    "plus_15m": null, "plus_1h": null, "plus_1d": null
  },
  "timezone": "America/New_York"
}
```
`steps`: Live, every `plus_*` is `null` (there is no future to step to) and
each `minus_*` is the step from the present snapped to the grid (at 10:07,
`minus_15m` is 09:45). Travelling, every step is from `at`; a `plus_*` past
the present and a `minus_*` before `earliest` are `null`. All six are `null`
when `available` is false. The SPA disables exactly the buttons whose target
is `null`, so it never offers a move the server would refuse.

### `set_time_travel`
`{ "request": <one of the shapes below> }` → the `time_travel` answer after
the move. Exactly one of `live`, `at`, `step`, `date` (else 400
`bad-request`):

| request | target |
|---|---|
| `{ "live": true }` | back to the present. Already Live is a no-op that succeeds. Never fails for want of a network. |
| `{ "at": "<RFC 3339 instant>" }` | that instant snapped back to the grid (the latest grid instant at or before it; outside a session, the previous session's close) |
| `{ "step": "-1d" \| "-1h" \| "-15m" \| "+15m" \| "+1h" \| "+1d" }` | relative to the app's current time. Minutes cross a session edge once: past today's close lands on the close, from the close on the next session's open (and backwards alike). `±1d` keeps the New York time of day on the previous/next trading day, clamped into its session. `+…` while Live is 422 `out-of-range`. |
| `{ "date": "YYYY-MM-DD", "time": "HH:MM" }` | that New York date (`time`, optional, is New York wall-clock). Without `time`: travelling keeps the current time of day; from Live it is the present's time of day when the market is open now, else that date's close. Clamped into the session and floored to the grid; today at a time still to come becomes the latest grid instant of the present. |

Refusals — every one leaves the app exactly where it was (clock, book,
snapshot):

| status | slug | when |
|---|---|---|
| 400 | `bad-request` | not exactly one of the four fields; `time` without `date`; `live: false`; an unparseable `at`, `step`, `date` or `time` |
| 422 | `history-unavailable` | no history provider is configured (`detail` is the `reason` sentence) |
| 422 | `out-of-range` | a target after the present (a `date` after today, a `+` step at Live); a `date` that is not a NYSE trading day ("the market was closed on …") |
| 422 | `no-history` | the target is before the provider's `earliest`, or the provider could not serve the market at that instant; `detail` names the instant in New York time and carries every provider's sentence |

**How a move happens** (both transports): the server fetches the historical
snapshot for the target **first**, publishing nothing; only if that worked
does it pin the app's clock, switch the market service to the history
provider and publish the book as of the instant, then emit `trades_changed
{ "reason": "reload" }` (and `snapshot` with `historical: true`). The trade
source is never re-read for a time change — the book is re-assembled from the
text last loaded — and no network or file is touched. While travelling:

- the book is the **as-of book** (`docs/DOMAIN.md`): a trade opened after the
  instant does not exist; a close after it is not applied yet; `trades.as_of`,
  DTE and DIT are measured from the instant;
- the market data does not refresh on its timer (the past does not change),
  but a book or model change at the instant is quoted at the instant;
- the close ledger and the snapshot cache on disk are never written, the
  valuation date never rolls, and no settlement is read from a close seen
  after the instant;
- `commit_model` dates its rows at the instant (Opened/Closed and the `Key`
  instants) and is refused with 422 `invalid-commit` when the account
  already holds activity after it — "this account has activity after
  `<YYYY-MM-DD HH:MM>` New York time (latest: …); go to that time or later,
  or to Live, to commit".

The SPA's time bar (`TimeTravelBar.tsx`) reads `time_travel` just after
every wall-clock minute boundary while live (so the clock label turns over
with the minute), every 30 s while travelling, and on
`trades_changed`/`app_ready`; a successful `set_time_travel` writes its
answer into the cache and invalidates every other query.

## Settings & diagnostics

*(Desktop-only — none of these have a `wingspan-devserver` route.)*

### `settings_read`
No request body. Returns the file `wingspan.toml` was read from (`null` if
none exists yet — the app is on built-in defaults and Save will create
one), the resolved settings as a fully-populated patch (every field
`Some`, so the form always shows what the app is actually using), the
read-only paths the settings card displays (`source_label`, `token_path`,
`env_file`, `python`, `tastytrade_env_file`), and four provider status
blocks. `settings.thetadata` (since 0.8.0) is `{ enabled, base_url, greeks }`
with `base_url` in its canonical `/v3` form — validated free text, **not** a
path: there is no picker for it and no Theta Data file anywhere.

`token_status` **is Schwab's, and stays Schwab's** — the name is frozen. It is
`null` when no Schwab provider is configured; otherwise
`{ present, world_readable, detail }` — read-only, never a token.

`tastytrade_status` is its sibling, not a generalisation of it. `null` when
tastytrade is disabled or unconfigured; otherwise
`{ configured, sandbox, delayed, authorized, detail }` — read-only and **never
a credential**, not even a masked one. `detail` is one sentence: the cooldown
deadline while the failed-login guard is holding, else the last error, else
whether an access token is in hand. Reading it costs no I/O and never runs a
token exchange.

`thetadata_status` (since 0.8.0) is `null` when `[thetadata]` is disabled (or
in the demo, which has no Theta Data client); otherwise
```jsonc
{ "enabled": true,                       // always true when present
  "base_url": "http://127.0.0.1:25503/v3",
  "reachable": true,                     // false: the last request could not connect; null: nothing asked yet
  "greeks_tier": "first_order",          // "all" (Options Pro) | "first_order" (Standard) | "unavailable" | null (not asked yet)
  "detail": "answering — last answer at 10:31:07 New York time",
  "greeks_detail": "delta, theta and vega from Theta Data; gamma computed by Wingspan (Options Standard)" } // null in computed mode
```
`detail` is one sentence: the last options (else spot) failure, e.g. "thetadata
is unreachable: Theta Terminal is not running at http://127.0.0.1:25503/v3",
else when it last answered, else "not asked yet — the next refresh asks it".
Like `tastytrade_status` it is read-only, costs **no I/O** and never contacts
the terminal, so it is as fresh as the last refresh; **Run checks** in
Diagnostics is what probes it.

`source_status` is the trade source's sibling status block: `{ kind,
configured, host, tab } | null` — `host` is `"docs.google.com"` or `null`,
**never the id**. Reading it costs no I/O and performs no fetch. The share
link is bearer-equivalent and is handled like `[schwab] token_path`: never
on a settings patch, never returned by `settings_read`, masked in every DTO
and in the log.

### `settings_update`
`{ "request": <SettingsPatch> }` — every field optional; `None` leaves that
key exactly as it is, comment and all. Validated *before* the file is
touched (a patch that would not load is refused with the config's own
sentence and `wingspan.toml` is never written), then written with
`toml_edit` so comments, key order and unrelated keys survive, then the
whole application is rebuilt on the file that was just written. →
`{ "file": "/home/trader/.config/wingspan/wingspan.toml" }`.

`SettingsPatch` carries **only non-path keys** — `trades`, `schwab` (minus
`token_path`/`env_file`/`token_config`), `tastytrade` (minus `env_file`),
`thetadata` (`{ enabled, base_url, greeks }`, since 0.8.0), `yfinance`
(minus `python`/`script`), `market` (minus `state_dir`),
`pricing`, `risk_graph` — and is `deny_unknown_fields`, so a payload naming
a path key is rejected by serde before any code runs. `SettingsPatch.trades`
is **exactly** `{ tab, poll_secs, timezone, cache }` — nothing else;
`[trades] sheet_url` and `[trades] fetch_timeout_secs` are config-file-only
and never on the patch, `sheet_url` because a share link is
bearer-equivalent (masked and handled like `[schwab] token_path`), and
`fetch_timeout_secs` for the same reason `[schwab] token_config` is. The path
fields are written only by the five pickers below, each behind its own
confirmation dialog. The fifth is `pick_csv_file` (documented with the book
above), the only writer of `[trades] csv_path`.

`thetadata.base_url` is the one provider setting that arrives from JS as free
text, so it is validated before the file is touched and written in its
canonical form: `http`/`https` only, a host, no user name or password, no
query, no fragment, and no path other than `/v3` (a trailing `/` is trimmed and
`/v3` is appended when absent — `http://localhost:25503` is written as
`http://localhost:25503/v3`; the host spelling is kept as typed, because the
terminal refuses a switch between `127.0.0.1` and `localhost`). A bad URL is a
422 `settings` problem whose `detail` is `[thetadata] base_url = "…" is not
usable: <reason>` and `wingspan.toml` is not written. Wingspan builds every
request URL from a closed set of read paths, so no value here can reach the
terminal's `/terminal/shutdown`; `thetadata.greeks` is `"computed"` or
`"thetadata"` and anything else is refused by serde.

A `[market]` source list **carried by the patch** that is **empty**, or that
names something which is not a provider in this build, is also refused — the
patch is rejected with a sentence naming the key and listing the legal names
and `wingspan.toml` is not written. The legal names are `thetadata`, `schwab`,
`tastytrade`, `yfinance` and `cache` for `spot_sources`, and those plus
`statement` for `option_sources` (statement marks are registered option-only;
`fixture` is registered only by `--demo`, which writes its own ladders, so it
is legal in neither). A list the patch does not carry is not examined, so a file
hand-edited to the same mistake still loads, still boots and still saves; the
`diagnostics` checklist warns about the unknown name there instead.

### `pick_python` / `pick_env_file` / `pick_token_file` / `pick_tastytrade_env_file`
No request body. Each opens a native file chooser, shows a confirmation
dialog naming the chosen path and stating what Wingspan will do with it,
and — only on confirmation — writes that path string into `wingspan.toml`
and rebuilds the app on it. → `{ "path": "/usr/bin/python3", "applied":
true, "detail": null }`, or `null` on cancel at either step — and, as with
`pick_csv_file`, only on a cancel: a chosen file with no path on this computer
is a 422, not a `null`. `applied` is
`false` when the file was written but this session could not be rebuilt on
it (the previous settings are still in force and `detail` says why); the
file is what the next launch reads either way. None of the four ever opens,
copies, chmods or creates the file itself; `pick_token_file` and
`pick_tastytrade_env_file` in particular write only the path string —
`[schwab] token_path` and `[tastytrade] env_file` respectively.

### `probe_python`
No request body. Runs the diagnostics checklist's own yfinance row (with
`probe`, so the interpreter really is spawned) and returns just that row:
`{ "ok": true, "detail": "… → yfinance 1.7.0" }`. **Warns, never fails** — a
machine with no `yfinance` is a supported configuration, so a missing
interpreter answers `{ "ok": false, "detail": "…" }`, never a rejected
promise.

### `diagnostics`
`{ "request": { "probe": false } }` — `probe` runs the checks that cost
something: the configured Python interpreter and the live providers (the
same thing `wingspan-cli doctor --probe` does). Without it those rows come
back as `"note"` rows saying they were not checked. →
```jsonc
{
  "rows": [ { "grade": "ok", "section": "Trades", "name": "source", "detail": "..." }, ... ]
}
```
`grade` is one of `"ok" | "warn" | "fail" | "note"`.

Since 0.8.0 there is a **"Theta Data"** section between "State" and "yfinance
bridge": base URL, the greeks setting, the terminal (`reachable; MDDS
CONNECTED to Theta Data`), index data, greeks data, where `thetadata` sits in
the spot and option ladders, a warning row when it is missing from a ladder
the file spells out, and a note that Theta Data is the history source. The
terminal is contacted **only** with `probe` (without it those rows say "not
checked; press Run checks"), and a terminal that is not running or not logged
in grades `warn`, never `fail`. A provider row in "Providers" whose reason
starts with `disabled by [` (tastytrade, now a default rung but off by
default) is graded `note`. `wingspan-cli doctor` prints the same rows.

## Shell

### `reveal_folder`
`{ "request": { "path": "..." } }` — opens a folder in the desktop's file
manager. Answers only for one of three paths the running application
already knows: the folder holding the active CSV file (whether it was
imported in the app or set as `[trades] csv_path`, but never the demo
book's bundled folder), the log directory, and the directory holding
`wingspan.toml` — anything else is refused with `unprocessable`, so an XSS
cannot turn this into a general "open anything" primitive. A sheet source
has no revealable folder.

### `open_log_folder`
No request body. Opens the log directory.

### `open_config_file`
No request body. Opens `wingspan.toml` itself, or (when none exists yet)
the folder it would be created in.

### `check_for_updates`
No request body, no response body. Opens the GitHub Releases page in the
system browser. There is no updater plugin and nothing is downloaded or
installed by this command.

### `copy_text`
`{ "request": { "text": "SELL -1 IRON CONDOR …\n" } }` → `null`. Puts one
string on the system clipboard — the Model ticket's Copy and Copy all. The
webview's `navigator.clipboard` cannot be relied on under WebKitGTK, so the
desktop app writes it from Rust (the `arboard` crate, on a worker thread;
X11, or XWayland under a Wayland session — no clipboard plugin, no plugin
permission). It takes no path and executes nothing. Refused with 400
`bad-request` past 64 KiB; a clipboard the OS will not open is a 500
`internal` whose `detail` says why. Awaits boot like every other command.
When it fails (a Wayland session with no XWayland), `web/src/lib/clipboard.ts`
gives the webview's own `navigator.clipboard` one try before reporting the
command's problem. The browser build has no route for it: `clipboard.ts`
uses `navigator.clipboard.writeText` there alone.

## Errors

A **failed** command rejects with the serialised `problem+json` struct — an
**object** — `{ "type": "https://wingspan.invalid/problems/<slug>", "title": ..., "status": <n>, "detail": "..." }`.
`type` is a deliberately unresolvable URN; nothing has to fetch it to
understand the error. The slugs, beyond the per-command notes above:

| status | slug | when |
|---|---|---|
| 400 | `bad-request` | a value the engine cannot use (e.g. risk-graph `points < 2`, a non-positive what-if `price`); a `set_underlying` symbol that is not one, or is not supported; a modeled contract on an underlying other than the active one or its product, with a malformed root or another underlying's root, a settlement its root's rule contradicts, a strike finer than 0.001, or a zero multiplier; an `option_chain` or `chain_expirations` `underlying` other than the active one or its product, or XSP on an AM root |
| 404 | `not-found` | no such trade id, or one on another underlying ("trade "x" is on AAPL; switch to AAPL to see it"; in `commit_model`: no such trade in the account file); an `option_chain` `(expiry, root)` the provider does not list; an account id `accounts` does not list (`select_account`, `update_account`, `delete_account`) |
| 422 | `account-read-only` | `commit_model` (dry run included) when the active source is not a registered model account — a live sheet, an imported or configured CSV, the demo book, nothing; `update_account` or `delete_account` on a `live` or `import` account; `delete_account` on a model account whose file `[trades] csv_path` names |
| 422 | `invalid-account-name` | `create_account`/`update_account`: a name that is empty, too long, holds a control character, makes no slug, or is already taken; a `<slug>.csv` already in the accounts folder |
| 422 | `invalid-commit` | `commit_model`: while travelling, an account that already holds activity after the selected instant (since 0.7.0); nothing to commit, a multiplier other than 100, two prices for one contract, a closed trade in `trade_ids`, an unusable `new_trade_name` or one whose trade id already exists, quantity left to open with no trade to open it in ("name the new trade"), or an expired contract with quantity left to open (it may only close) |
| 422 | `commit-unpriced` | `commit_model`: a leg with no `price` whose contract the snapshot does not quote with a mark, or an expired one with no settlement value known — `detail` names every such contract |
| 422 | `sheet-not-shared` | the fetch was redirected to `accounts.google.com`, or answered 401/403 — the sheet is not shared with anyone-with-the-link |
| 422 | `sheet-tab-not-found` | the fetch answered 200 with gviz's own error payload — no tab of that name in that spreadsheet |
| 422 | `sheet-unreachable` | a network error, a timeout, a 5xx, or a response past the size limit; the previous book stays on screen |
| 422 | `invalid-trade-source` | a URL or path Wingspan will not use (bad shape, a host that is not `docs.google.com`, a CSV path that did not come from the picker), a spreadsheet id `docs.google.com` answers `404` for, a CSV it cannot parse, or a required column the header does not carry |
| 422 | `out-of-range` | `risk_graph` with `points` > 2001 or more than 32 `dates`; `what_if` with a `date` before the valuation date; `risk_graph`/`what_if` with a date more than 20000 days from today (a graph nothing could draw, and an offset chrono would overflow on) — a past `expiry:<date>` is not refused but dropped, with `stale_graph_date`; more than 64 `model_legs` or model contracts, a modeled `qty` of 0 or past ±999, a modeled strike ≤ 0 or > 100000, a modeled expiry before the valuation date or more than 20000 days out; a `commit_model` `price` below 0, above 100000 or with more than 4 decimals, more than 64 `trade_ids`, or a result past the 8 MiB Legs-file limit; an account fee below 0, above 100 or with more than 2 decimals, or a `fee_per_share` below 0, above 1 or with more than 4; a `model_units` `qty` of 0 or past ±100000, or more than 64 of them; a 65th model account; a `set_time_travel` target after the present or on a day the market was closed |
| 422 | `underlying-unavailable` | `set_underlying` to a symbol no provider could price and with no snapshot on disk, a mistyped one included (since 0.9.0) |
| 422 | `history-unavailable` | `set_time_travel` with no history provider configured (since 0.7.0) |
| 422 | `no-history` | `set_time_travel` to an instant the history provider cannot serve, or `set_underlying` to a symbol it cannot serve at the current one (since 0.9.0): before its `earliest`, or its fetch failed (since 0.7.0). With Theta Data (since 0.8.0) `earliest` is unknown, so the provider's own sentence says what was asked in New York time — "no SPX index level at 2021-06-01 10:00 New York time", or that the subscription does not include that history |
| 422 | `unprocessable` | a file the native chooser returned that this computer has no path for, or more than one file; a `reveal_folder` path outside its allow-list |
| 422 | `settings` | a settings patch that fails validation (since 0.8.0 including `[thetadata] base_url`: not http/https, no host, a user name, a query, a fragment, or a path other than `/v3`); a picked file outside what a picker allows, with no path on this computer, or more than one file |
| 500 | `internal` | a command's own task panicked, or a filesystem operation Wingspan cannot recover from; an `accounts.json` that cannot be read (or, for `delete_account`, an account file that cannot be removed); a `commit_model` whose new content would not read back as intended (nothing is written) |
| 503 | `no-market-data` | no snapshot to value against — see `trades_closed` for the exception |
| 503 | `chain-unavailable` | no option source could list or quote the chain (statement marks and the cache cannot; a live provider failed). `detail` is every provider's sentence, joined with "; " |

Two more shapes exist only on the dev harness, whose HTTP body extractor the
desktop `invoke` transport has no counterpart for: `invalid-request-body` at
400 (malformed JSON), 415 (a missing or wrong `Content-Type`) or 422 (valid
JSON of the wrong shape), and a bare 413 for a body past axum's default size
limit.

A **refused, misspelled, or wrongly-typed** command rejects with a **bare
string**, not an object — the Tauri ACL layer's own error, before any Rust
command body ever runs:

```
"pick_csv_file not allowed. Command not found"
"invalid args `request` for command `what_if`: missing field `date`"
```

**The client must accept both shapes.** `web/src/api/client.ts`'s
`toApiError` is the one place that does: an object carrying `status`+
`detail` (or `type`+`title`) becomes an `ApiError` from the parsed problem;
anything else becomes an `ApiError` from `String(raw)`.

## Events

Tauri events, not a stream — the SPA calls `listen()` for each.

| event | payload | when |
|---|---|---|
| `snapshot` | the `market_snapshot` body | every successful refresh, and every `set_time_travel` move (`historical` says which side of it) |
| `provider` | `{ "spot_source": ..., "option_source": ..., "degraded": [...] }` | only when the *source* or degradation reasons change (so the status pill does not flicker) |
| `trades_changed` | `{ "reason": "fetch" \| "reload" \| "underlying" }` | `"fetch"`: a background refetch (boot's background refetch, or `[trades] poll_secs`) found a **changed digest**; `"reload"`: `reload` ran, the source changed (`select_account` and `create_account` included, and `delete_account` of the active account), `commit_model` wrote the account file, or `set_time_travel` moved the app's clock (the book is now as of another instant); `"underlying"` (since 0.9.0): `set_underlying` changed the active symbol — always sent ahead of the `snapshot` it brings |
| `heartbeat` | `{}` | every 15 s while the application is running; 45 s of silence puts the status dot out |
| `app_ready` | none | boot, or a rebuild (a settings write, entering/leaving the demo), finished successfully |
| `app_error` | `{ "detail": "..." }` | boot, or a rebuild, failed |

An unchanged digest emits nothing — a background refetch or a poll tick
that reads the same bytes back is silent. Nothing inspects the filesystem
for changes any more, so `"fs"` is gone: the book refreshes on Reload, on a
source change, and on `[trades] poll_secs` if you set one.

`health.ready` is `false` until the first `app_ready` — before that, every
other command pends rather than erroring (see "The pending-boot `AppSlot`"
in `docs/ARCHITECTURE.md`).

## Appendix: command → `wingspan-devserver` route

`wingspan-devserver` is the **dev-only** HTTP front end Playwright drives —
it is never bundled or shipped. Where a command has an HTTP equivalent
there, this is it; the desktop-only commands (settings, diagnostics, demo,
pickers, shell) have none.

| command | `wingspan-devserver` route |
|---|---|
| `health` | `GET /api/v1/health` |
| `market_snapshot` | `GET /api/v1/market/snapshot` |
| `underlyings` | `GET /api/v1/underlyings` |
| `set_underlying` | `PUT /api/v1/underlyings/active` (the body is the command's `request`) |
| `underlying_stats` | `GET /api/v1/underlying/stats` (`?underlying=XSP` for the request's one field) |
| `trades` | `GET /api/v1/trades` |
| `trades_closed` | `GET /api/v1/trades/closed` |
| `portfolio` | `GET /api/v1/portfolio?ids=...` **or** `POST /api/v1/portfolio` (the body is the command's `request`; the only way to send `model_legs` and `model_units`) |
| `risk_graph` | `POST /api/v1/risk-graph` |
| `what_if` | `POST /api/v1/what-if` |
| `reconciliation` | `GET /api/v1/reconciliation` |
| `warnings` | `GET /api/v1/warnings` |
| `app_config` | `GET /api/v1/config` |
| `reload` | `POST /api/v1/reload` |
| `trade_source` | `GET /api/v1/trades/source` |
| `probe_trade_source` | `POST /api/v1/trades/source/probe` |
| `set_trade_source` | `PUT /api/v1/trades/source` |
| `clear_trade_source` | `DELETE /api/v1/trades/source` |
| `chain_expirations` | `GET /api/v1/chain/expirations` (`?underlying=XSP` for the request's one field) |
| `option_chain` | `POST /api/v1/chain` |
| `set_model_contracts` | `PUT /api/v1/model/contracts` |
| `model_orders` | `POST /api/v1/model/orders` |
| `commit_model` | `POST /api/v1/model/commit` |
| `accounts` | `GET /api/v1/accounts` |
| `create_account` | `POST /api/v1/accounts` |
| `update_account` | `PATCH /api/v1/accounts` (the body is the command's `request`, `id` included) |
| `select_account` | `PUT /api/v1/accounts/active` |
| `time_travel` | `GET /api/v1/time` |
| `set_time_travel` | `PUT /api/v1/time` (the body is the command's `request`) |
| `delete_account` | `DELETE /api/v1/accounts/{id}` (no body; the id is the one path segment — `DELETE /api/v1/accounts/active` deletes the account whose slug is `active`) |
| `pick_csv_file`, `open_sheet`, `load_demo`, `leave_demo`, `settings_read`, `settings_update`, `pick_python`, `pick_env_file`, `pick_token_file`, `pick_tastytrade_env_file`, `probe_python`, `diagnostics`, `reveal_folder`, `open_log_folder`, `open_config_file`, `check_for_updates`, `copy_text` | *(none — desktop-only; the browser copies with `navigator.clipboard`)* |

`wingspan-devserver serve --demo [--legs <csv>]` is the new invocation; the
flag that used to point at a directory of TOS exports is gone.

`wingspan-devserver fake-thetadata [--port 25599] [--options-tier value|standard|pro]
[--indices-tier none|value|standard|pro] [--mdds connected|unverified|disconnected|error]
[--latency-ms N]` (since 0.8.0, dev only) is not a route: it serves a fake Theta
Terminal on a real 127.0.0.1 socket and prints its `/v3` URL, so the whole app
can be driven against it by hand (`[thetadata] base_url` = that URL).

Events map the same way: `GET /api/v1/events` (SSE) carries `snapshot`,
`trades_changed` and `provider` with identical payloads; `heartbeat`,
`app_ready` and `app_error` exist only on the desktop transport.
