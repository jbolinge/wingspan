# Wingspan domain rules

What the data means, how a trade is assembled and priced, which provider
answers, and the hand-checked numbers a change must still reproduce. This is
the layer underneath the shipped app: Wingspan is a Tauri desktop application
for Ubuntu 26.04 — see `docs/ARCHITECTURE.md` (crates and the IPC boundary),
`docs/IPC.md` (the frozen contract) and `docs/DESKTOP.md` (install, run,
build). The full parsing grammar lives in `docs/DATA-FORMATS.md`; this
document is the *why* behind it.

## The inputs

The user trades SPX option structures (butterflies, calendars, diagonals,
hedges) in a Schwab account and tracks every leg of every trade on the
**Legs** tab of a Google Sheet (rebuilt from broker statements by separate
tooling). Wingspan reads that tab — over HTTPS from a link-shared sheet, or
from a CSV export of it. One row is one leg of one trade: the trade's name,
an instance ordinal, side, quantity, the OCC symbol, open/close dates and
prices, fees, and optional cross-check columns (`docs/DATA-FORMATS.md` has
the full contract).

- The same book also exists as thinkorswim (TOS) exports — `Open Trades/`,
  `Closed Trades/`, `Daily Trade Statement/` — but **those are now test
  fixtures only**, reachable through `wingspan-cli export-legs`, which
  turns such a folder into a `legs.csv` for the golden tests.

What the app is for:

1. Treat each trade in the Legs table as one trade; show every open trade with
   DIT, P&L, delta, gamma, theta, vega and weighted vega; let the user toggle
   trades in and out of the analysis set.
2. Show overall portfolio stats (all trades, and the selected subset).
3. Use **Schwab's API** for live data (the token path is configurable and the
   file belongs to other tooling), falling back to **yfinance** with a clear
   in-app notification.
4. Draw an **OptionNetExplorer (ONE)-style risk graph** for the selected
   trades only: the expiration line plus five T+x lines starting at T+0.
5. Ignore everything that is not an option trade (equity/ETF rebalances,
   futures/forex/crypto sections).

## Facts learned from the example data

These facts are about the thinkorswim exports, which are now test-only
inputs (`docs/DATA-FORMATS.md`); they still pin the parsers that
`export-legs` and the golden tests depend on.

These drive the design; every one of them is a case some test pins.

- TOS order grammar: `BUY +2 BUTTERFLY SPX 100 19 FEB 27 [AM] 7325/6975/6625
  PUT @22.10 LMT FIXED`. Seen: single (no strategy word), `VERTICAL`,
  `CALENDAR` (`16 APR 27 [AM]/19 FEB 27 [AM] 8200 CALL`), `DIAGONAL`
  (`19 MAR 27 [AM]/19 FEB 27 [AM] 8200/8250 CALL`), `(Weeklys)` root flag,
  `[AM]` settlement flag, signed qty (`SELL -1 VERTICAL …`), a trailing
  `CANCEL AT 8/19/26 14:01:19` clause before `FIXED`. Statement dialect uses
  `BOT`/`SOLD` and ends with the exchange (`CBOE`); order-history rows use
  `WLKLMT`, `MOC`.
- First expiry ↔ first strike ↔ the bought leg in every calendar/diagonal
  (`16 OCT 26/18 SEP 26 5450/5050 PUT` = buy OCT 5450P, sell SEP 5050P).
  Butterfly `A/B/C` = `+n/−2n/+n`.
- Trade files list orders **out of chronological order** and carry no dates;
  the file name carries the trade's open date, which can be a non-trading day
  (`M5 Aug 15 2026` is a Saturday; its fills are 8/14). Closed-trade
  `closed_on` must come from the last matched execution (`Delta 1 Aug 25 2026
  Closed` closed 8/28).
- Statement CSV: UTF-8 BOM, CRLF, sections identified by header names (not
  reliably by blank lines — there is a line with a single space and a stray
  `"Total Cash …"` row that moves between sections), Excel refs
  `="9000000000001"`, quoted thousands, parenthesised negatives, `$` prefixes,
  leading-dot decimals (`.725`), `--`/`N/A` sentinels, multi-row spreads with
  empty continuation `Exec Time`, a `RE #…` replace-order ref shifting columns
  in an *Order History* continuation row, `CANCELED` orders with identical
  legs, `TO OPEN`/`TO CLOSE` effects. Header line dates lie (`since 8/27/26
  through 8/27/26` in a file whose rows are all 8/28) — `as_of` comes from
  row/file dates. Times are **Central** (`business day 19.08 CST`, `15:00:00`
  MOC fills).
- Trade files carry **fill** prices that match *Account Trade History* `Net
  Price`; *Order History* `PRICE` is the limit and differs in 4 of 14 cases.
- The account nets across trades: `Delta 1` sold the FEB 6800 put that `M4`
  holds long (`TO CLOSE`, blended `Trade Price` 104.855 on 8/28). Per-trade
  lots are mandatory; reconciliation must sum all trades and compare
  **quantities only**.
- `BSH` opened a leg 7/14 (4.90) and closed it 8/19 (0.57) within the trade →
  realised −$433, plus unrealised on the surviving leg, fees $3.78 → total
  −$613.78. Trades carry realised + unrealised.
- `LPTA … Closed` contains six lines byte-identical to `M1`/`M2`/`M3` orders;
  the statements prove the account never held those extra contracts (7325P is
  +4, not +6). Duplicate claims must be **quarantined**, never netted. LPTA's
  truth is one weekly put round-trip (−$160 − $2.35 fees).
- `SPXW260821P5875` expires on a **third Friday** yet is PM/weekly —
  settlement and root must come from the OPRA code (or the `(Weeklys)`/`[AM]`
  tokens), never from the calendar.
- Statement `Options` rows include positions absent from any trade file (a JUL
  26 box) → *unassigned* warning, not an error. `Trades/` contains a
  `.DS_Store` → skip dotfiles.
- Verified externally: Yahoo serves the `^SPX` options chain (so yfinance can
  supply spot *and* chain, ~15-min delayed, no greeks); Schwab option quotes
  return bid/ask/mark/`volatility`/greeks/`theoreticalOptionValue`/
  `underlyingPrice`. tastytrade's REST `by-type` quotes return bid/ask/mid/
  mark/last as JSON *strings* and carry neither greeks nor an implied
  volatility — those live on the DXLink websocket, which wingspan does not
  speak.

## Domain model and assembly (`wingspan-core`)

Money and strikes are `rust_decimal::Decimal`; dates and zones are `chrono` +
`chrono-tz`.

- `OptionContract { underlying, root (SPX|SPXW|…), expiry, settlement: Am|Pm,
  strike, right, multiplier }` with `to_osi()` (`SPX   270219P07325000`, root
  space-padded to 6), `to_tos_code()`/`from_tos_code()` (`SPXW260821P5875`),
  `expiry_instant()` (Am → 09:30 ET, Pm → the close: 16:00 ET, or 13:00 ET
  on an early-close day — the day after Thanksgiving (the Friday after the
  fourth Thursday of November), Dec 24 when it falls Monday–Thursday (a
  Friday Dec 24 is the observed Christmas holiday), Jul 3 when it and Jul 4
  are both weekdays). The early-close rule lives in `wingspan_core::calendar`,
  rule-based (no year list), and is the one source the settlement instants,
  the risk graph's `expiry:<date>` lines and the market-data session clock
  all read. It moves only the *instant*; settlement type still comes from
  OPRA codes/order tokens.
  Settlement rules per underlying live in a small table — the extension point
  for other underlyings.
- `Instrument = Option(OptionContract) | Units(symbol)` (since 0.10.0) — what a
  Legs row, a fill or a commit line is about. A unit is one share of a stock or
  one index unit; multiplier 1, no expiry (§Units of the underlying).
- `Strategy` registry — table-driven `LegTemplate`s: `Single [+1]`, `Vertical
  [+1,−1]`, `Calendar [+1 far, −1 near]`, `Diagonal [+1 far/k1, −1 near/k2]`,
  `Butterfly [+1,−2,+1]`, `Straddle`, `Strangle`, `Condor`, `IronCondor`,
  unbalanced `~BUTTERFLY` ratios and `BACKRATIO`. `SELL` flips signs once (qty
  is already signed in the string — no double negation); order qty multiplies.
  An unknown strategy is a `ParseError { file, line, token }`.
- `Order { raw, side, qty, strategy, legs: Vec<(OptionContract, i32)>,
  net_price, hint: Option<DateHint>, execution: Option<Execution>, status:
  Matched|Unmatched|Quarantined(reason) }`, `Execution { at: DateTime<Tz>,
  ref_no, fills: Vec<Fill{contract, qty, price}>, fees: Fees{commission,
  misc} }`.
- `Trade { id (slug), name, opened_on (file name), closed_on: Option (last
  execution), status: Open|Closed, source_path, orders }`.
- `TradePosition` (derived): netted `legs: Vec<PositionLeg { contract, qty,
  avg_cost: Option }>`, held `units: Vec<UnitHolding>` (a list of its own, so
  option-only code never meets one), `net_cash_flow`, `fees`, `realized`,
  `closed_contracts`, `expired_legs`, `quarantined_orders`.
- `Warning` — `UnmatchedOrder`, `DateOutsideWindow`, `DuplicateExecutionClaim`,
  `ClosedTradeHasOpenLegs`, `ExpiredLegUnknownSettlement`,
  `UnassignedAccountPosition`, `ReconciliationMismatch`,
  `StatementSectionSkipped`, `StatementDateDisagreement`, `SettlementInferred`,
  and more. **Every warning is data** with a severity and a trade/contract
  anchor, shown in the UI; malformed input never panics.

Assembly, in order:

1. Index executions from all statements by `(strategy, canonical signed legs,
   net price)`; attach fees from the `Cash Balance` TRD row with the same
   ref/time; attach `TO OPEN`/`TO CLOSE` from order status; drop `CANCELED`.
2. For each trade (open first, then closed; ordered by `opened_on`), for each
   order: candidates are unclaimed executions with the same key; choose by
   explicit hint (a `#` comment, or the `CANCEL AT` timestamp), else the
   nearest `|exec_date − opened_on|` within ±7 days (`DateOutsideWindow`
   beyond). No candidate → if the execution exists but is claimed by another
   trade, **`Quarantined(DuplicateExecutionClaim)`: excluded from legs, cash
   flow and reconciliation**; otherwise `Unmatched` — the order is dated
   `opened_on`, fees 0, legs included, with a warning.
3. Root and settlement come from the matched OPRA code, falling back to the
   `(Weeklys)`/`[AM]` tokens; never from the calendar.
4. Net legs per contract → `TradePosition`. **P&L(total) = Σ open-leg mark
   value + Σ expired-leg settlement value + Σ order cash flows − fees**;
   **P&L(open)** = Σ (mark − avg cost) × qty × mult over **open** legs;
   realised = total − open + fees (closed lots plus every expired leg's
   `(settlement − avg cost) × qty × mult`, pre-fee). `P&L %` = total ÷ |net
   premium paid| for debit trades, ÷ credit received for credit trades (label
   "% of cost"; `—` when zero). **DIT** = calendar days from `opened_on` (the
   user's own designation) to today or `closed_on`; **DTE** = days to the front
   expiry of open legs.

   **"Today" is the New York calendar date** of the app's injected clock
   (`wingspan_core::book::market_date`), never the UTC date: from 00:00 UTC
   (19:00 CDT / 18:00 CST) a UTC "today" would count every leg expiring that
   day as expired and read every DTE one day short. A leg is expired when its
   expiry date is before today, so on its expiry day it stays an open leg —
   worth intrinsic once past its settlement instant, `DTE 0` — until New
   York's midnight. The book is assembled against that date when it is read
   and **re-read when New York's date rolls past it** (checked on every
   published market snapshot, so on the first refresh after midnight; a
   re-read that fails keeps the previous book and is retried on the first
   refresh at least five minutes later, not on every tick). A pinned
   `--as-of`/demo date never rolls.

   **An expired leg still in the book is worth its settlement**, on the best
   evidence there is: a quote's mark for it, when the snapshot carries one
   stamped at or after its settlement instant (the quote universe holds open
   legs only, so in practice it does not; a quote stamped earlier is a
   pre-settlement mark with time value in it, and the recorded close is
   preferred to it); else
   intrinsic against the SPX level recorded for its expiry date in the close
   ledger (`closes.json`, the last level seen for that session), through the
   pricing proxy for XSP (`intrinsic(close, 10 K) ÷ 10`). Each ledger entry
   says whether it is **final**: seen (fetched live, or stamped by the
   provider) at or after that session's close instant — 16:00 ET, 13:00 ET on
   an early close — which an off-hours replay of the prior close always is. A
   spot served by the cache rung counts at its own print time, never the
   fetch time: it is an old level replayed, not new evidence. So does a
   print made more than five minutes before the close: a provider 15 minutes
   behind still serves the 15:50 level at 16:05. A **stock** also trades
   before the open and after the close, so its prints are judged by their own
   time alone: a pre-market one is not filed, one is final only within ten
   seconds of the close, the one nearest the close is kept, and the history
   provider's official close outranks them all. The app records only the
   active symbol, so on a load, a switch or the return to Live it asks the
   history provider for the closes the active group's expired legs still
   miss, SPX's included. For a
   PM-settled contract a final entry *is* the settlement print, so nothing is
   warned; an entry recorded before the close (the app was quit
   mid-session and not run again until the next session) is only the last
   level seen, an estimate; for an AM-settled one the official SET is not
   available and even the close is an estimate. A ledger written before
   entries carried the flag (a bare level per date) reads as non-final, and
   its warning says it *may* not be the close; a build before 0.5.1 cannot
   read the new entries, so a downgrade starts an empty ledger. Else
   intrinsic against the current SPX level. The estimates
   raise `expired_leg_unknown_settlement` naming what the leg was valued
   against and asking for the settlement to be recorded as a Closed row in
   the Legs sheet (on a model account: Close, then Commit); with no level at all the leg is worth 0 and the warning
   says that. **Once settled, the leg's result is banked**: it is in
   `realized` and `pnl_total`, never in `pnl_open`, and the risk graph and
   what-if carry it the same way — as cash on every include-realized line,
   flat across the price axis, and on no open-only line — so the T+0-at-spot
   invariant holds whatever the leg settled at.

   This holds for **every source, a model account included**, and nothing
   is ever written for an expired leg on its own: the file stays as the
   trader left it (a backtest replayed past an expiry needs exactly that).
   On a model account the settlement can be recorded explicitly with
   **Close + Commit** (since 0.6.1): `commit_model` accepts the expired
   contract only to close open rows (never to open), writes `Closed` = its
   **expiry date** and `Close Price` = the price given or, by default, the
   settlement value above, and adds **no fee** — an expiration is not a
   trade. The money does not move: the banked settlement becomes a recorded
   close at the same price (`docs/IPC.md` §commit_model).

   **A trade whose every leg has expired is closed** (since 0.7.0, live and
   as of any instant): when it holds no open leg and at least one expired
   one, its status is Closed, `closed_on` is the latest of those expiries
   (and of any applied row close) and DIT is measured to it — so a position
   whose last contract expired Jan 3 is no longer under Open positions on
   Jan 4. Nothing is written; its expired legs settle exactly as above
   (listed under Closed with their settlement). A trade that still holds an
   unexpired leg stays open with its expired legs banked, which is where
   Close + Commit records their settlement. `ClosedTradeHasOpenLegs` is not
   raised for such a trade (it has no open leg).

   **A leg that settled earlier today** (an SPX AM monthly after 09:30 ET on
   its expiry day, an SPXW/XSP leg after the close) is still an open leg, but
   its payoff is a fact: it is valued by **the same settlement ladder** (a
   quote stamped at or after the settlement instant; else the level recorded
   for today in the close ledger — a final PM entry is the print, anything
   else an estimate; else intrinsic at the snapshot's own spot) — one fixed
   amount on every line and date of the risk graph, independent of the price
   axis, with **zero greeks** (row, header, T+0 strip, what-if). Its mark,
   the risk graph and the what-if go through one valuation, so they agree;
   an estimate raises the same `expired_leg_unknown_settlement` (warn) on the
   row and in Data health. The PM exposure of an XSP/SPXW leg on the same date
   stays fully visible until its own close.
5. Reconciliation: the latest statement's `Options` **quantities** (the blended
   `Trade Price` is ignored — it is a cross-trade average) against Σ legs
   across all trades → per-contract `Match | QtyMismatch | Unassigned |
   Missing`. Per-trade attribution knowingly differs from broker/tax lots, and
   the UI says so.

### Time travel (since 0.7.0)

The app can look at a past instant **T** as if it were the present
(`docs/IPC.md` §Time travel, `docs/ARCHITECTURE.md` §Time travel). "Today"
is then the New York date of T, and the book is **assembled as of T**
(`legs::assemble_as_of`, `LoadOptions.as_of`):

- **Ids first, cut-off second.** Rows are grouped and trade ids minted over
  *all* rows, whatever T is, so an id (and its `-2` suffix) is the same at
  every instant — the SPA keys selection on it. Then each group's rows are
  cut off at T. A `duplicate_trade_id` warning names two trades, so it is
  kept only while both exist at T.
- **An open is visible** iff it is dated before T's date, or on T's date
  with no `Key` instant (field 2), or with one at or before T on the
  `[trades] timezone` clock. A row whose open is not visible is dropped
  whole — no leg, no cash, no fee; a trade with no visible row does not
  exist at T (no trade, no warnings). Placed Feb 6, viewed Feb 5: not there.
- **A close is applied** iff it is dated before T's date, or on T's date
  with a close instant (`Key` field 4, `docs/DATA-FORMATS.md`) at or before
  T. **A date-only close on T's date is not applied until the next day**:
  a leg is shown on every day it was held for any part of. A close not yet
  applied reads as if the row had no `Closed`/`Close Price` (the leg is
  open). The row's fees are kept whole — a documented approximation: a
  closing fee already in the cell is counted from the open.
- Status and `closed_on` are recomputed from what is visible (closed only
  when every visible row's close is applied); then the fully-expired-trade
  rule above closes a trade whose remaining legs all expired before T.
- **No future settlement.** The close ledger never serves an entry seen
  after T, and an old entry with no `seen` only for a date before T's date.
  The closes an as-of book needs for its expired legs (and for legs expiring
  on T's date) are asked of the history provider (`close_on`) when the
  ledger has no final print for them, held in memory and never written.
- **The grid.** Every instant the app can look at is a grid instant of a
  New York regular session: 15 minutes counted from the 09:30 open, the
  close included (16:00, 13:00 on an early close), on NYSE trading days only
  (`wingspan_core::calendar` — the rule-based holidays of
  `web/src/lib/tradingDays.ts`, tested with the same vectors). `anchor(t)`
  is the latest grid instant at or before t (outside a session: the
  previous session's close). `±15m`/`±1h` cross a session edge once — past
  the close lands on the close, from the close on the next session's open,
  and backwards alike; `±1d` keeps the New York time of day on the
  previous/next trading day, clamped into its session. All of it is computed
  in New York wall-clock time, so DST weeks need nothing special
  (`wingspan_core::timeline`).

## Pricing and the risk engine (`wingspan-pricing`)

- `bsm` — European price and greeks (SPX is European; exact under BSM).
  `iv::solve(mark, …)` is Newton plus bracketed bisection, with an intrinsic
  floor, bounds `[0.1%, 500%]` and guards for crossed or zero marks; a
  provider's own IV is used only as the seed and as a diagnostic. The price
  solved from is the provider's mark when positive, else the mid of a
  two-sided market, else the last trade: a zero mark and the zero mid of a
  `0 x 0` market carry no information and fall through to a positive last
  rather than dropping the quote. A quote solved from its last trade (no
  usable mark, no two-sided market) is warned `mark_from_last` (info), since
  the last may be hours old (not on an option chain's response, whose far
  wings are routinely one-sided). **All greeks
  and all curves use our solved IVs so the table and the graph always agree**
  (invariant: the T+0 curve at spot equals dashboard P&L) — with one opt-in
  exception, the displayed-greeks rule below.
- **Displayed greeks (since 0.8.0, `[thetadata] greeks = "thetadata"`).** The
  *current* greeks the user reads — each leg's, each trade's and the
  portfolio's Δ Γ Θ V, weighted vega, the chain's greek columns and the Model
  ticket's greeks rows — may be Theta Data's. A provider greek is
  authoritative for a contract **iff** the setting is `thetadata`, the quote
  behind the number came from the `thetadata` provider (the snapshot's
  `option_source` or the chain's `source`, live or history), and that quote
  carries the greek as a finite number. It is decided **per greek, never
  mixed within one**: on Options Standard delta, theta and vega are Theta
  Data's and gamma is computed. Everything else is computed: a greek the
  provider did not send, a contract with no usable Theta Data row
  (`implied_vol ≤ 0` or missing, a non-finite value, `|iv_error| ≥ 0.1`), a
  settled leg or one at its settlement instant, every other rung (Schwab,
  tastytrade, yfinance, the cache, statement marks). Units are Wingspan's,
  per contract: delta and gamma per index point, theta per calendar day,
  vega per vol point (Theta Data's vega ÷ 100); a position's greeks are
  per-contract × qty × multiplier exactly as the model path scales. An XSP
  leg priced off its own quote takes its own provider greeks, converted from
  XSP to SPX points (delta × 0.1, gamma × 0.01, theta and vega unchanged),
  and computes any the provider did not send; one priced through its proxy
  takes the SPXW proxy's provider greeks × 0.1 (the same homogeneity the
  model applies); the XSP chain's own-terms columns scale as `as_product`
  scales model greeks (delta ×1, gamma ×10, theta and vega ÷10). Weighted
  vega is the displayed vega under the unchanged weights. A chain row whose
  IV Wingspan could not solve keeps blank greeks even when Theta Data has a
  row. **Never displayed-greek territory:** the risk graph, T+n lines, the
  T+0 greek strip, what-ifs and the overlays — they reprice hypothetical
  spots, dates and vols, so they stay modeled and are byte-identical in both
  settings; in `thetadata` mode the Model ticket's Total can therefore differ
  slightly from the T+0 strip at today's spot. Where a number came from is on
  the wire (`greeks_source`: `computed | thetadata | mixed` — `mixed` only on
  totals over legs that disagree) and on screen (the "Greeks: Theta Data
  (gamma computed)" chip).
- `surface` — one solved IV per quoted contract. A quote whose contract has
  already settled at the snapshot instant (`t = 0`: past its settlement
  instant — 09:30 ET for AM; the close, 16:00 ET or 13:00 ET on an
  early-close day, for PM) is **not solved and not warned about** — its
  value is intrinsic, which needs no vol, and its quote stays in the snapshot
  for P&L. A contract with no solved point of its own (an unquoted strike,
  or an XSP leg whose SPXW proxy at 10K is not quoted or did not solve) takes,
  in order: (1) its own point; (2) its **own smile** — same expiry, root,
  settlement and right — with the IV **interpolated linearly in strike**
  between the two quoted strikes that bracket it (`IvSource::Interpolated`,
  warned `vol_interpolated`, info — unless a bracket end is a clamped solve
  pinned to a solver bound, which is not a measured vol, so the result is a
  neighbour, `vol_fallback`), or past the last quoted strike of a wing
  the nearest one flat; (3) the same on the opposite right; (4) the same date
  on another root/settlement (an SPX AM monthly for an SPXW PM contract on a
  third Friday), same right first; (5) the nearest expiry's ATM vol; else
  `fallback_iv`. Everything after step 2's interpolation is a neighbour or a
  fallback (`vol_fallback`, info). Linear-in-strike is deliberate: strikes
  that bracket a proxy are one grid step (5–25 points) apart, where it and
  total variance in log-strike differ by far less than a quote's spread.
  Each held, unsettled leg with no quote of its own (or of its proxy) is
  flagged `missing_quote` (warn) on its trade row and in Data health, beside
  its `vol_fallback`/`vol_interpolated`, and the row's `staleness_partial`
  says its staleness dates only the quoted legs.
  **The ATM vol** of an expiry (`VolSurface::atm_iv`: the call and put
  nearest spot, blended when within 1 % of spot of each other) is only an ATM
  vol when the strike is near the money: `|ln(K/spot)| ≤ max(3 %, 0.5·σ·√t)`
  (σ, t the point's own). Past that cap — the expiry's ATM pair missing or
  failed to solve, so the nearest survivor is a hedge wing — it is `None`,
  and the risk graph's front ATM vol (behind `front_atm_iv`, the sigma bands
  and the PoP) falls back, each rung warned `atm_vol_fallback` (info) naming
  its source: (2) the expiry's smile interpolated at spot (linear in strike,
  only when a right brackets spot with two measured — not clamped — vols;
  failing that, across the rights: the nearest strike at or below spot of
  either right and the nearest at or above, the usual OTM puts-below /
  calls-above universe, still never extrapolated). Either interpolation
  takes a bracket only when both its ends sit near enough the money:
  `|ln(K/spot)| ≤ max(10 %, 2·σ·√t)` per end (σ, t the point's own), so two
  far hedge wings either side of spot never pass for an ATM vol and the
  ladder moves on; (3) ATM total variance `σ²t` of the nearest expiries
  before and after with a real ATM point, interpolated linearly in `t` (one
  side only: its ATM vol, flat); (4) the mean solved vol of the legs on that
  expiry. **A spot override** is not a quote problem:
  while the cap is met at the *live* spot, an override the cap fails at reads
  the same expiry's sticky-strike vol at the override (the smile there, flat
  past the last quoted strike; a read leaning on a clamped point is left
  out, and with nothing measured left the warned rungs run), unwarned, so
  dragging the override never borrows another tenor's vol. **A settled
  terminal** (the front fallen back to an expiry whose legs have all
  settled) has no time left: `front_atm_iv` is `null` and no fallback runs.
- `forward` — a per-expiry forward calibrated by put-call parity from an ATM
  call/put pair (the market-data layer requests these "calibration contracts"
  alongside the book), falling back to the configured
  `risk_free_rate`/`dividend_yield`. This removes the r/q guesswork that would
  otherwise skew every IV. The pair is the one nearest spot among those
  still live (a pair past its settlement instant is skipped before choosing,
  so a settled SPX AM pair never displaces the SPXW PM pair on the same
  date), and on an exact tie the later (PM) settlement wins. Each side is
  priced from the provider's mark or a two-sided mid only: a quote with
  nothing but a last trade (a `0 x 0` market falls through to its last,
  `iv::mark_and_basis`) still prices its own contract (`mark_from_last`) but never calibrates a forward — two lasts
  traded hours and spot levels apart misstate `C − P` — so such an expiry
  falls back with `forward_fallback`. A parity carry past ±50 % a year is
  refused as a data problem, with one exception: a **stock or ETF** also
  accepts a forward within 3 % of its spot (`|ln(F/S)| ≤ 0.03`). Its spot may
  be 15 minutes older than its live options, and on a one-day expiry a 0.5 %
  gap annualises far past any carry — the forward is right, the spot is
  stale. Indexes get no such slack.
- `chain_curve` — the curve any non-SPX chain is solved on: the book's
  calibrated point for the expiry, else parity from the chain's own quotes,
  else the configured carry.
- `greeks` — bump-and-reprice: delta and gamma per 1 index point, vega per 1.00
  vol point, **theta = reprice at T−1 calendar day** (ONE-style). Position
  greeks are Σ qty × mult × greek. Two cases are closed-form: a contract
  already settled at `now` has zero greeks; one still live but at or past its
  settlement instant at the date asked about (a what-if on its expiry) has
  intrinsic's slope for delta — 0 or ±1 (× 0.1 for XSP), ±0.5 exactly at the
  strike — and zero gamma, theta and vega (a central difference across the
  kink would report a gamma of 1/h). The units are published to the UI as
  tooltips.
- `weighted_vega` — Σ leg vega × (REF_DTE / DTE_leg)^k, `k` = 0.5 by default;
  `REF_DTE` is a **fixed 30 days by default** (`reference = "30d"`, or any
  `<n>d`), with the front expiry of the book or selected set (`front_expiry`)
  as the configurable alternative. Every per-trade row is measured against the
  whole book's reference, so the column sums to the All total; the Selected
  total resolves its own reference (in `front_expiry` mode, the selected set's
  front). The reference in use is always shown next to the column.
- `time` — ACT/365 year fraction to `expiry_instant()` with an intraday
  fraction; a `DayCount` trait so trading-day time can be added.
- `risk_graph::compute(legs, snapshot, spec) → RiskGraph`, with `spec = {
  price_range (default [min strike−5%, max strike+5%] ∪ spot±10%; absolute or
  %), points (241), dates: Vec<GraphDate = Today | Offset(days) |
  Expiry(date)>, vol_shift_global, vol_shift_by_expiry, spot_override,
  include_realized: bool (default true, ONE-style) }`. For each date and price:
  a leg already settled at `now` is its fixed settled value (see the
  valuation date above), legs expired at that date take intrinsic value at
  that price, the rest are BSM at their own
  IV (plus shifts), sticky-strike (a `VolDynamics` trait, `StickyStrike` today,
  `StickyDelta` a later impl). `pnl = Σ qty·mult·V + net_cash_flow − fees` (or
  open-only when `include_realized = false`). The default date preset is `[T+0,
  T+¼, T+½, T+¾, T+(DTE−1)]` of the DTE to the front expiry, plus
  `Expiry(front)`; any date is editable and later expiries are selectable,
  and a **+ T+60** button adds the line the STT's profit-taking rule reads,
  moved to the nearest trading day (T+59 or T+61 for a weekend or an NYSE
  holiday, a tie to the earlier day; `web/src/lib/tradingDays.ts`, rule-based
  like the Rust early-close calendar). That is only where the line is put:
  a `+Nd` line prices at `as_of` + N days whatever weekday it is.
  The front is the **live** front — the earliest expiry with a leg whose
  settlement instant is still after `now` (falling back to the earliest
  expiry when every leg has settled) — and DTE is counted in New York
  calendar days, so `T+(DTE−1)` is the day before expiry. The sigma bands,
  `front_atm_iv` and the `front_expiry` weighted-vega reference use the same
  live front, measured to the *latest* settlement among the legs on that
  date (an SPX AM and an SPXW/XSP PM leg on one date give one answer in
  either order). `Expiry(D)` is priced at D's PM close whatever legs the
  request holds; an `Expiry(D)` whose close is already behind `now` (a stale
  entry in a persisted date list) is dropped with a `stale_graph_date`
  warning (info), never refused, and a list left empty draws T+0. The
  **terminal line** is always the live front expiry's expiration line: it is
  the canonical `expiry` line when drawn, and when the dates do not draw it
  (an even T+x ladder, a removed expiry chip) it is priced internally, not
  drawn; max profit/loss on the range, PoP and `breakevens["expiry"]` are
  always read from it, and the response names it (`terminal`, with `drawn`).
  **PoP is range-independent**: it integrates the lognormal (front forward,
  front ATM vol, `t` to the latest settlement on the front date) over the
  terminal line evaluated on an internal analysis axis — 801 uniform samples
  over the union of the drawn range, every proxy strike ×[0.95, 1.05],
  spot ±10 % and the `z = ±6` quantiles, plus the exact spot and strike nodes
  — beyond which the payoff is linear, so the endpoint-sign tail rule is
  safe; the terminal's breakevens on that axis are published too. PoP is
  `None` with no vol or once the terminal has settled. A what-if dated on any
  priced leg's expiry is priced at that date's PM close — the instant its
  `expiry:<date>` line is drawn at (`time::what_if_instant`, shared with
  the graph through `time::expiry_line_instant`); today is `now`; any other
  date `now` + N days, like a `T+N` line. The price axis is `points`
  uniform samples plus spot and every proxy strike in range as exact nodes
  (strictly ascending, deduplicated within 1e-9), so a narrow fly's peak,
  its breakevens and the T+0 value at spot are exact rather than
  interpolated.
  Output per date: the curve, breakevens, max profit/loss on the range, and the
  per-trade component curves — plus what-if greeks at `(price, date, vol)` for
  the what-if panel, ±1σ/2σ price bands from the front ATM IV, and
  probability-of-profit at expiry (lognormal).
- **Model legs** (the Model tab) are hypothetical adjustments, never part of
  the book. The app layer (`wingspan-app`'s `service::model_position`) nets
  them per contract and hands the engine one more `Position` with the id
  `model`, so `risk_graph`, `what_if` and `portfolio` price them exactly like
  a trade. **A modeled leg's entry price is the current mark**: its
  `avg_cost` is the model's value of the contract now (`Valuation::value_now`
  — the quote's own mark when the snapshot quotes it, since the solved IV
  reproduces it; else the BSM value at a neighbouring strike's vol, flagged
  `missing_quote`), its `net_cash_flow` is `−Σ qty·mark·mult`, and it has no
  fees. Its P&L today at spot is therefore zero by construction, so the T+0
  invariant above survives any model; it changes the curve's shape only —
  away from spot, at later dates, under a vol shift. A contract is priced off
  its own quote once the SPA has registered it with `set_model_contracts`,
  which adds it to the snapshot's quote universe (book ∪ extras).
- `chain::chain_analytics` prices an option chain for the Model tab the same
  way: our IVs solved from the chain's quotes against the **book's** spot and
  calibrated forwards (never a forward of the chain's own), and per-contract
  greeks from the same `greeks::contract_greeks` as a `Leg` row — so a
  contract reads the same on the chain as in the positions table.

### Trade setups (the M200 plan and the STT)

The Model tab's **Setups** buttons build a named trade from the chain. The
first two are the M200 income tranches (source: Werner, Trading Dominion,
2025-03-26), both on the same put butterfly; the third is the STT's entry,
a broken-wing put butterfly:

| Setup | Legs | Expirations |
|---|---|---|
| **M200 CDS** — butterfly + call debit spread | put fly **+2 Δ35 / −4 Δ24 / +2 Δ16**, balanced; calls **+1 Δ25 / −1 Δ18** | every leg ~200 DTE, one expiration |
| **M200 CD** — butterfly + call diagonal | the same put fly; calls **−1 Δ27.5** in the fly's expiration, **+1 Δ32.5** at ~250 DTE | long call DTE ÷ short call DTE = 1.05–1.4 |
| **STT** — broken-wing put butterfly | puts **+1 Δ25 / −2 Δ15 / +1 Δ5**, each strike on its own delta (the widths are whatever the deltas make them) | the **regular monthly** expiration **160–200 DTE nearest 160**, never under 160 and never a weekly or quarterly |

Fitting rules (`web/src/lib/setups.ts`):

- A slot takes the listed expiration **nearest its target DTE** (a tie — an
  AM monthly and its PM twin — goes to the AM one), among the expiration
  kinds it allows and inside its DTE window; with none there the pick
  **fails**, naming what it wanted (`No monthly expiration 160–200 DTE is
  listed`) — it never substitutes a weekly or an earlier date. A ratio slot
  keeps to the expirations inside its ratio band, nearest the target among
  them, and falls back to the nearest *later* expiration with a warning (a
  long leg dated before the short one is a different trade). Under XSP only
  PM expirations are offered, as on the chain.
- A leg takes the strike whose **|Δ| (our solved per-contract delta) is
  nearest its target**, among strikes with a mark and greeks. A broken-wing
  butterfly is three such legs, fitted independently.
- A **balanced butterfly** is searched, not built body-first: every body
  within the delta tolerance of its target is tried with every width both
  sides list, and the fly with the least total delta error wins — so a body
  on the fine grid near the money, whose matching wings are not listed on
  the coarse grid further out, does not collapse the fly.
- The fit reports the **net Δ = Σ qty × Δ × 100**, in the plan's own delta
  points (Δ35 = 35; the ticket's Model Δ) against the plan's "combo total Δ
  between −1 and +1" where the plan has one (the STT has no bound); a leg
  more than 0.05 off its delta, an expiration
  more than 45 days off its target, or a net Δ outside the bound is a
  warning on the fit, never a refusal — the trader nudges a strike in the
  chain. A missing chain, a side with no mark or delta, no symmetric wings,
  or two legs fitted to one contract (the chain ran out of strikes before
  the deltas did) fails the fit. A leg on the first or last strike of a
  windowed chain has that expiration fetched whole and fitted again first.
- The fit **replaces** the model and opens the fly's expiration; the ticket,
  the risk graph and the thinkorswim orders then show it as any model.

**Close**, beside the setups, models the trade that **closes the selected
trades** — the ones the risk graph draws under the model; with nothing
selected it is disabled, so the whole book is never closed by surprise
(the Pos column still counts the book then): one leg per held
contract at **minus the net held quantity**, so a short strangle's −1/−1 is
modeled +1/+1 and two trades long and short the same contract net first (a
flat contract has no closing leg). A contract that expired before the
valuation date (listed in the trade's `expired_legs`, not its `legs`) is
left out — except on a **model account**, where it is modeled too, flagged as an expired close: it is never priced, drawn or
ordered (no read command takes an expired contract) and the ticket marks it
"expired", but Commit books it at its settlement, dated its expiry, with no
fee (the expired-leg rule above; `docs/IPC.md` §commit_model). It replaces the
model like a setup does and opens the first live leg's expiration. Over the selected trades the risk graph then draws a flat
line (the position plus its close), the ticket's Total greeks read zero,
and the Orders block writes the closing order — `BUY +1 STRANGLE …` for
that strangle.

## XSP (Mini-SPX)

**An XSP contract is one tenth of an SPX contract.** XSP (Cboe Mini-SPX) is
always **PM-settled**, its OPRA root is `XSP` (there is no `XSPW`) and its
multiplier is 100, so `XSP261218P650` is `XSP` / PM / 650 put / 18 DEC 26 —
settlement from the root, as everywhere, never from the calendar. A Legs row
whose `OCC Symbol` is an XSP code is read like any other
(`docs/DATA-FORMATS.md`).

**An XSP leg is priced off its own quote when it has one** (since 0.9.0).
When the snapshot carries XSP quotes, `Market::products["XSP"]` holds XSP's
own market: a forward curve calibrated on XSP's ATM pairs (SPX's carry, a
rate, for an expiry with no usable pair) and a surface solved from XSP quotes
alone. The SPX curve and surface never see them, so SPX numbers are the same
with or without. Its **spot is SPX ÷ 10**, never XSP's own print: that is
XSP's definition, the two prints carry different timestamps, and the gap would
become false basis and move the strike kinks off `10 K`. The leg is valued at
its own vol, strike and forward with the price axis ÷ 10, so T+0 at spot
equals its own mark, its kink sits at `10 K`, and its greeks are SPX-point
exposure like every other leg's.

The choice is **per leg**, and only an exact solved quote counts
(`Valuation::own_product`): a contract XSP does not quote, or whose IV did not
solve, uses the proxy below rather than a neighbour on XSP's sparser surface,
and so does a settled one, where both forms are the same intrinsic. One book
can hold both kinds. The XSP chain solved on its own quotes
(`chain_analytics_with` at SPX ÷ 10) returns greeks per SPX point, the leg's
units.

Otherwise an XSP contract is **priced as its SPXW proxy**: the SPXW contract on the
same expiry and right at **ten times the strike** (`XSP 650 P` → `SPXW 6500
P`; a fractional `652.5` → `6525`), with every *price* — bid, ask, mark,
last, model value — **× 0.1** and the *vol* unchanged.
`OptionContract::pricing_proxy()` returns that pair (`(contract, 1.0)` for
SPX), and `wingspan_core::contract::index_proxy` is the one-row table it
reads (the extension point for another fractional index). BSM homogeneity
makes this exact: `price(S/10, K) = price(S, 10K)/10`. For a leg priced this
way a pricing warning on the proxy quote (an IV that would not solve, or was clamped) is a warning on
the XSP leg too: its trade row and Data health list it under the XSP code,
`… (via SPXW261218P6500)`. When a statement-derived surface holds both an
SPXW contract's own mark and an XSP mark × 10 for it, the SPXW mark wins.

Greeks follow from bumping the SPX spot through the proxied value, so in the
engine's SPX-point units a proxied XSP leg's greeks are exactly 0.1 × the proxy's —
right for net exposure: ten XSP puts hedge like one SPX put, in the
positions table, the portfolio cards, the risk graph (whose axis stays in
SPX points; an XSP strike never drags it to 650) and the model ticket. The
Model tab's chain can be switched to **XSP**, which shows the SPXW chain ÷ 10
with greeks in the XSP option's own points (delta as the proxy's, gamma × 10,
theta and vega ÷ 10 — so against those own-terms greeks an XSP leg's
SPX-point exposure is delta × 0.1, gamma × 0.01, theta × 1, vega × 1), on
whole-dollar strikes only (XSP lists no `.5` strikes; `docs/IPC.md` §The XSP
chain);
an XSP leg modeled there writes `XSP 100 …` order lines (`(Weeklys)` off a
third Friday, never `[AM]`; the spelling is still unverified against a real
TOS paste). A single-leg XSP limit price is rounded to the cent — Cboe lists
Mini-SPX options at a $0.01 minimum increment for every premium — where an
SPX/SPXW single keeps the $0.05 (below $3) / $0.10 tick; multi-leg orders
round to the cent on either. A structure label Wingspan writes itself names
the product before any non-SPX group's strikes (`10x XSP 650P DEC26`), so a
tenth-sized strike never reads as an SPX one. Not built: an XSP config
section, and an XSP-point axis on the risk graph.

## Other symbols (since 0.9.0)

Wingspan takes any optionable symbol: SPX/SPXW, XSP, NDX/NDXP, RUT/RUTW,
stocks and ETFs. `wingspan_core::contract` holds the rules; the root table is
in `docs/DATA-FORMATS.md`.

- **Groups.** Legs are analysed together only when they share a price axis.
  SPX and XSP are one group, named SPX (`group_of`, `products_of`); every
  other underlying is its own. The engine always works on one group at a
  time: its snapshot's spot is the group's.
- **A trade belongs to one group.** Rows spanning groups are split on read
  into `Hedge` and `Hedge (AAPL)` (`trade_split_by_underlying`, info), and a
  commit that would mix groups is refused.
- **Refused by name.** Index and futures roots whose settlement or
  multiplier Wingspan does not model, and adjusted contracts, are refused with
  a reason; an unknown root is never guessed to be SPX-like.
- **American exercise is not modeled.** Stock and ETF options are American;
  Wingspan prices them as European on the parity forward, with dividends
  entering as carry. Since each IV is solved from the option's own mark, the
  value at spot is still the mark; the early-exercise premium shows up as
  extra vol. That is small for most options, larger for a **deep
  in-the-money put** (or a call just before a dividend): one trading at
  intrinsic is worth more than its European bound, so its IV solves
  high, and its greeks and T+n lines away from spot are least reliable.
- **Dividends are not discrete.** An ex-date between two expiries is smeared
  over the carry of each.

## Units of the underlying (since 0.10.0)

A trade or a model may hold the underlying itself: **shares** of a stock or
ETF, or **index units** of SPX, XSP, NDX or RUT. An index unit is one delta of
the index — a stand-in for a hedge, not something that trades, so it has no
order line.

- **Price.** `L0` is the group's spot. XSP's is its own level when the snapshot
  has one, else SPX ÷ 10 — the same number the Model tab's row shows as Last.
  The book marks units at `L0`, and a modeled unit is entered there, so it is
  worth nothing today at spot like any other model leg.
- **Value.** `L0 + (S − S0) / r` dollars per unit at a price `S` on the group's
  axis, `r` = 10 for XSP and 1 otherwise. A straight line, the same at every
  date and vol shift; a spot override does not move the anchor.
- **Greeks.** Delta `1/r` (an XSP unit is 0.1 SPX points), nothing else, and no
  ×100: 100 shares are Δ 100, one call at 0.50 is Δ 50. Units take no part in
  weighted vega, its reference, or the computed / Theta Data label.
- **P&L.** The same weighted-average cost and identity as options, at a
  multiplier of 1.
- **A unit never expires.** DTE and the risk graph's front expiry come from the
  options alone. A covered call whose call has expired stays open on its
  shares, with the call's settlement banked.
- **Units alone on the risk graph** draw T+0 only: there is no expiration line,
  PoP or ATM IV, and max profit / max loss are the T+0 line's over the range.
- **Netting.** Per product: SPX and XSP units never cancel each other, and
  units never cancel options.
- **Not modeled:** assignment and exercise. An in-the-money covered call
  settles in cash and the shares stay until they are closed: the same total
  P&L, not the same holding. Nor dividends, borrow cost, margin or interest.
- **IV 30d**, on the Model tab's underlying row, is an at-the-money implied vol
  at 30 calendar days: solved by Wingspan from the strikes nearest the money of
  the last expiration at or before day 30 and the first after it (none under 7
  days out), interpolated in total variance. With one side only, that
  expiration's. It is not VIX, and can differ by a few tenths of a point from a
  broker's figure.

## Providers (`wingspan-marketdata`)

A provider answers only for the symbol it was asked about — never SPX's price
for a stock. Each spells symbols its own way: an index is `$X` at Schwab, `^X`
at Yahoo and an `index=` query at tastytrade; a share class is `BRK.B` at Theta
Data, `BRK/B` at Schwab and tastytrade, `BRK-B` at Yahoo. The stock and XSP
spellings follow the vendors' documentation and have not been tried live.

Two capabilities, so partial providers compose:

```rust
#[async_trait] pub trait SpotSource        { async fn spot(&self, underlying) -> Result<UnderlyingQuote>; fn health(&self) -> Health; }
// + day_range(underlying) -> open/high/low of the session, default Unsupported (Theta Data and the demo only)
// + HistorySource (spot_at, quotes_at, expirations_at, chain_at, close_on, earliest) for time travel
#[async_trait] pub trait OptionQuoteSource { async fn quotes(&self, contracts: &[OptionContract]) -> Result<Vec<OptionQuote>>; fn health(&self) -> Health; }
// OptionQuote { contract, bid, ask, last, mark, iv_hint, greeks_hint, as_of }; Health = Ready | Degraded(reason) | Unavailable(reason)
```

- **Theta Data** (`SpotSource + OptionQuoteSource + HistorySource`, since
  0.8.0) — plain `GET`s to the user's own **Theta Terminal v3**
  (`[thetadata] base_url`, default `http://127.0.0.1:25503/v3`), which holds
  the Theta Data login, so Wingspan has **no credential of any kind** for
  it. Every URL is built from a closed set of nineteen read paths
  (`Endpoint`) — there is no function that takes a path, and `base_url` may
  carry no path but `/v3`, so `/v3/terminal/shutdown` cannot be asked.
  Always `format=json` (the terminal defaults to CSV); dates `YYYYMMDD`,
  times `HH:MM:SS.SSS` New York; response timestamps are New York wall time
  with 0–3 fractional digits and no zone (→ UTC with `chrono-tz`); numbers
  are read leniently (number or numeric string), unknown keys ignored. Index spot
  = `/index/snapshot/price?symbol=SPX` (`as_of` = the row's timestamp, a
  price ≤ 0 is no data), change = last − the prior session's
  `/index/history/eod` close (cached per symbol and date). An index's day range
  is `/index/snapshot/ohlc`, asked only for the Model tab's row; a stock's comes
  with its price. A **stock's** spot comes from
  `/stock/snapshot/quote` and `/stock/snapshot/ohlc`, `venue=nqb` first and
  `venue=utp_cta` (15 minutes late, reported as `Degraded`) when the plan
  refuses it: the quote's mid when it is a sane market inside the session,
  else the day's last trade. The book's quotes are **one
  whole-expiry `/option/snapshot/quote` per `(root, expiry)`** (SPX = AM
  monthly, SPXW = PM — two roots), filtered to the requested contracts; `0 x
  0` is no market, `0 x ask` a real zero bid, mark = mid, `as_of` = each
  row's timestamp (a weekend snapshot is Friday's last quote, honestly
  aged). An XSP leg is asked for under its own root **and** as its SPXW proxy;
  a failed XSP group costs only the XSP quotes, any other
  group's hard error fails the whole call, and zero quotes is `NoData`, so
  the ladder falls through rather than publishing a half-priced book.
  Expirations: `/option/list/expirations` for both roots, kept from today
  on, settlement from the root and kind from the root and weekday (SPX →
  monthly, SPXW Friday → weekly, Mon–Thu → daily; a single-root symbol — XSP, a stock —
  has only the date to go by: third Friday, or the Thursday before a holiday
  one, is monthly). The chain adds
  best-effort `/option/snapshot/ohlc` (volume; `last` = the day's last trade
  when it traded) and `/option/snapshot/open_interest` (cached per root,
  expiry and market day); their failure never fails the chain. **Greeks are
  asked only in `greeks = "thetadata"` mode** (in `computed` mode no greeks
  request is ever made): one whole-expiry `/option/snapshot/greeks/all` per
  group — on a tier refusal (HTTP 403 from a real terminal; the vendor
  documents 471, and both are taken) the client remembers "no Pro" for its
  life and asks `/greeks/first_order` from then on (a refusal there too
  stops greeks entirely) — turned into `greeks_hint` (vega ÷ 100, gamma only from `all`).
  `iv_hint` is **never** set: a seeded IV solve differs in the tenth
  decimal, and the risk graph must be byte-identical in both greeks modes. A
  greeks failure never fails the quotes; it degrades health with `greeks
  are computed by Wingspan: …`. History (time travel): `/index/at_time/price` (a stock: `/stock/at_time/quote`)
  and `/option/at_time/quote` at T floored to the minute — **one request
  per contract** of the as-of book (`strike`, `right`: at a past minute a
  real terminal takes 4–9 s for a whole expiry and ~50 ms for one contract),
  one whole-expiry request for a group of more than 40 contracts or one
  already cached, and always the whole expiry for a chain (a request for 09:30 is read at 09:31, spot and options alike: at
  the bell the index has not printed and the quotes are the overnight
  session's last), `/option/list/contracts/quote`
  for what was listed on T's date (`SPX,SPXW`, falling back to one root at a
  time on 473/475), `/option/history/greeks/*` in `thetadata` mode (per
  contract up to 6 a group, else whole; history never changes the live
  greeks tier),
  `close_on` from the EOD `close` (the "closing traded price" — not
  necessarily the official settlement); every answer stamped `as_of = T`; a
  bounded LRU (4,096 entries, 60,000 rows) of ended minutes, never errors; a refusal (403/471), a 472 or nothing
  is `NoHistory` with the instant in New York time. At most 4 requests in
  flight (Options Standard's limit), 429/571 retried 3× with deterministic
  backoff, 10 s snapshot / 60 s history / 2 s connect timeouts. Each
  terminal status is one actionable sentence (`Theta Terminal is not running
  at …`, `your Theta Data subscription does not include …`, `that is a v2
  Theta Terminal; Wingspan needs v3`, …). On by default and first in both
  default ladders (`docs/THETADATA.md`).
- **Schwab** (`SpotSource + OptionQuoteSource`) — `GET
  https://api.schwabapi.com/marketdata/v1/quotes?symbols=$SPX,SPX%20%20%20270219P07325000,…`
  (OSI symbols, chunked ≤ 50, 429 backoff, a request budget). The token file
  sits at `[schwab] token_path` (or behind the `token_config`/
  `token_config_key` indirection): JSON with `access_token`, `refresh_token`,
  `token_type`, `access_expires_at`, `refresh_created_at`, `account_number`,
  loaded through a small `TokenStore` adapter. **The token file is read-only to
  Wingspan**: it is produced, refreshed and owned by other applications, so the
  app receives only a path, opens it read-only, and never writes, creates,
  renames, truncates, chmods, locks, copies or backs up anything in that
  directory — there is no `TokenStore` write method. An access-token refresh
  (`POST /v1/oauth/token`, refresh grant, basic auth) is preceded by a re-read
  of the file, because a sibling application may already have refreshed it, and
  its result — access token, expiry, any rotated refresh token — is held
  **only in process memory**. The in-memory token is therefore ahead of the
  file from the first refresh onward, and a re-read is adopted only on real
  evidence the file moved forward (a later `refresh_created_at`, or a refresh
  token the file did not previously carry). `[schwab] refresh = true|false`
  decides only whether Wingspan may run the grant itself. Health reports the
  refresh token's age from `refresh_created_at`, with a hard warning from day 6
  of its 7-day life; a token file that is not `0600` is a warning naming the
  other owners, never an error and never a `chmod`. `account_number` is a
  secret — redacted from logs and from the resolved config. Interactive login
  is out of scope (`docs/SCHWAB.md`). Extension points: `/chains`, and Accounts
  & Trading `positions` for live reconciliation.
- **Tastytrade** (`SpotSource + OptionQuoteSource`) — `GET
  https://api.tastyworks.com/market-data/by-type?index=SPX&equity-option=SPXW%20%20260918P05900000&…`
  (repeated query keys, never comma-joined; the same 21-character OCC symbols
  `OptionContract::to_osi()` already builds, chunked ≤ 100 — tastytrade's own
  cap — with jittered 429 backoff and its own request budget). Both SPX and
  SPXW go under `equity-option`; only the cash index goes under `index`, bare.
  The dxfeed *streamer* spelling is DXLink's and is never constructed here.
  Auth is an **OAuth2 personal grant**: a `read`-scope client secret and a
  refresh token that tastytrade neither rotates nor expires, both read by
  *variable name* from the environment or `[tastytrade] env_file`, so **there
  is no token file** — nothing on disk to read and nothing to write. The
  15-minute access JWT lives only in process memory; the exchange draws from
  the same request budget as the quotes. A failed exchange arms a **cooldown**
  (60 s, doubling to 15 min, cleared by any success) because repeated failed
  logins earn an ~8-hour IP block during which requests time out rather than
  answering 401. An auth-shaped rejection jumps straight to the cap and marks
  the provider `Unavailable`; a token-endpoint *timeout* is treated as a
  possible block too, but takes the ordinary doubling ladder and leaves
  `auth_failed` clear, because silence is not proof of a bad credential.
  **REST carries no greeks and no implied volatility** — they
  live on the DXLink `Greeks` event — so `iv_hint`/`greeks_hint` are always
  `None` and `wingspan-pricing` solves both. `[tastytrade] sandbox` points at
  the certification host, which answers 502 for every `/market-data` call and
  is therefore permanently `Degraded`; `[tastytrade] delayed` is the user's own
  statement that the account is not entitled to real-time data, because nothing
  on the wire says so. **Off by default, but a rung of the default chain**
  since 0.8.0 (third, after Theta Data and Schwab): until `[tastytrade]
  enabled = true` the rung answers `disabled by [tastytrade] enabled = false`
  and the chain moves on (`docs/TASTYTRADE.md`).
- **YFinance** (`SpotSource + OptionQuoteSource`) — `bridge/yfinance_bridge.py`
  (a pinned `yfinance` in a venv; `[yfinance] python` configurable) run as a
  subprocess with a JSON request on stdin; it returns `^SPX` spot and the
  requested contracts from the `^SPX` chain (bid/ask/last/IV; Yahoo has no
  mark, so a quote's mark is the mid of a two-sided market or none — a last
  trade is never published as a mark, and pricing treats it as a last).
  Timeouts and clear reasons (`python not found`, `yfinance missing`, `Yahoo error`); the
  ~15-minute delay is reported as `Degraded`. It also lists and quotes the
  option chain (the Model tab) through two more additive request fields on the
  same one-request-one-response bridge, `list_expirations` and `chain`; Yahoo
  sends a whole expiry per call, so the strike window is ignored, and the
  volume and open interest Yahoo reports ride along on those quotes. **Root
  inference caveat:** Yahoo's expiration list is bare dates — no root, no
  settlement — so the *listing* is the one place a root is inferred from the
  calendar: every Yahoo date is listed as `SPXW`/PM `weekly` (`monthly` when it
  is a third Friday) **plus** an `SPX`/AM `monthly` entry on third Fridays. A
  monthly that the exchange moved to the Thursday for a Friday holiday is
  therefore listed as an `SPXW` weekly and gets no `SPX` section. The inference
  stops at the listing: every contract that is *quoted* takes its root,
  settlement, expiry, strike and right from its own `contractSymbol` (Yahoo
  omits the OSI padding — `SPXW261016C06500000` — and both forms are read) and
  is kept only when that root is the one the section asked for, so a guessed
  `SPX` section on a date where Yahoo carries only `SPXW` symbols comes back
  empty with a sentence saying so, never weeklies under the monthly's name. A
  `[yfinance] script` override older than these fields is named in the error
  rather than silently listing nothing.
- **CachedSnapshot** (both) — the last good snapshot, persisted to
  `<state_dir>/snapshot.json` (`snapshot-<SYMBOL>.json` for a group other than
  SPX) and served with its age when everything live
  fails. It also seeds the service at boot so a cold start has a market before
  the first fetch returns; the seed is relabelled on the way in (both sources
  become `cache`, the same `cache: cached snapshot from … (N old)` reason the
  ladder would add is appended) so a stale seed can never show as `LIVE`
  should that first refresh fail. The seed keeps its stored `as_of` — the one
  snapshot whose `as_of` is not *now* — which is what makes its age honest,
  and the `cache` labels also stop it being written back to disk as fresh.
  As an *option* rung it does not replay its marks: a cached mark is only
  meaningful at the spot and instant it was taken, and re-solved at a live
  spot and today's clock its vol would absorb the index move and the elapsed
  time (distorting every greek, the sigma bands and every T+x line). So, like
  StatementIv, it solves each cached quote's IV **once per cache load**
  against the cached snapshot's own `as_of`, spot and forwards (with the
  app's `[pricing]`), holds those vols sticky-strike, and serves marks
  repriced at the spot the chain observed and the clock's now (at the full
  precision a `Decimal` holds, never rounded or floored: the engine re-solves
  the vol from the mark, so a far wing worth almost nothing must recover its
  own vol; one too small to hold is served markless) — bid/ask
  dropped, the vol as `iv_hint`, each quote's **original `as_of` kept** for
  the staleness chips. Its reason reads `cached snapshot from … (N old);
  vols held sticky-strike, repriced at the current spot`. Only contracts in
  the cache are served; one that has expired since the snapshot is not (its
  stale mark is not its settlement — the close ledger values it), and one
  already settled when cached, or whose vol never solved (a crossed or
  markless quote), is served unchanged.
- **StatementIv** (`OptionQuoteSource`) — IVs calibrated from the latest
  statement's `Mark` column (with that day's spot from the cache or Yahoo
  history), held sticky-strike; combined with any `SpotSource` it yields an
  honest offline risk graph. *That day's* spot is load-bearing: the chain hands
  the live level to `observe_spot` before asking for quotes, so calibrating at
  today's level would make the sticky-strike reprice an identity and the index
  move would vanish. The app keeps a `date -> close` ledger
  (`<state_dir>/closes.json`, one entry per session, filed by the print's own
  session date) and refuses to solve the surface when it has no level for the
  statement's date — the rung goes dark with that sentence rather than
  guessing. It quotes **only contracts with a mark of their own** on the
  statement (an exact point on its surface): the ATM call/put pair the chain
  requests for parity, or a leg opened since, is left unquoted rather than
  priced off a neighbouring (wing) vol — a synthetic ATM pair priced at a
  wing vol would bias the parity forward by tens of points on a skewed
  expiry and pass the wing vol off as the ATM IV for PoP and the sigma
  bands. An expiry without a real pair on the statement therefore runs on
  the configured carry with the honest `ForwardFallback` warning (`no ATM
  call/put pair for N expiry(ies)`); one where the statement holds a real
  pair still calibrates by parity from it. The engine borrows a vol for an
  unquoted leg under its own interpolation/neighbour rules and says so.
- **Fixture** (both) — a deterministic synthetic surface for tests, the demo
  book and Playwright.
- **FallbackChain** — a configured order per capability (defaults since
  0.8.0: `spot = ["thetadata", "schwab", "tastytrade", "yfinance", "cache"]`,
  `options = ["thetadata", "schwab", "tastytrade", "yfinance", "cache",
  "statement"]` — Theta Data → Schwab → tastytrade → Yahoo Finance; a
  `wingspan.toml` that spells out its own lists keeps them, with a note when
  `thetadata` is enabled but missing); `MarketSnapshot { as_of, spot_source, option_source,
  degraded: Vec<reason>, spot, quotes, forwards }` in an `arc_swap`, refreshed
  in the background (15 s in RTH, 5 min otherwise, configurable) and broadcast
  on change. Off hours, spot is the prior close and the banner says so. The
  source and the reasons ride on every snapshot so the banner is always
  truthful, and each quote's `as_of` drives a staleness chip on the P&L cell.
  The snapshot's own `as_of` is always *now*, even when every rung fell
  through to the cache, so it is a refresh time and never a data age: the
  wire adds `data_as_of` (the oldest of the spot and the quotes) and the
  status pill ages `STALE · cached …` and `OFFLINE · statement marks …` off
  that, so a three-day-old book cannot read as "cached 3s".

## Fixtures and privacy

The real statements contain the account number and the net-liq.
`fixtures/trades/` is an **anonymised** copy generated by
`scripts/anonymize_statements.py`: the account id becomes `00000000TEST`,
balances are rescaled, the equities and P&L sections are replaced by a single
dummy row, the options sections are kept verbatim, and broker execution refs
are renumbered into a synthetic `9000000000001…` sequence. The example folder
itself is never committed. `fixtures/demo/` is a second, wholly synthetic book
in the same dialect.

`fixtures/trades/legs.csv` and `fixtures/demo/legs.csv` are the Legs-table
forms of those two books, generated by `wingspan-cli export-legs` from the
matched **execution tape** (oldest fill first, FIFO-paired per contract),
and `fixtures/sheets/legs-sample.csv` is a small anonymised Legs fixture
covering the parser's edge cases. None of them carries a real spreadsheet
id, a real gid or a real account number — the redaction guard scans them.

## Acceptance numbers

The hand-checked oracle. `wingspan-cli validate [SOURCE] [--tab NAME]
[--as-of YYYY-MM-DD] [--legs] [--all-warnings]` prints these, and the core
tests pin them. `SOURCE` is a Legs CSV path, a Google Sheet link or bare id,
a TOS trades folder (fixture tooling only, the same way `export-legs` is —
it is what keeps the numbers below reproducible on the folder path), or
omitted — in which case `validate` reads the source the app itself is
using (`<state_dir>/trade_source.json`, else `[trades] sheet_url`, else
`[trades] csv_path`) and refuses with one sentence when there is none.
There is deliberately no `--csv` flag: `risk --csv` already means
machine-readable output, and a bare positional argument does the job for
either shape of source. On a Legs book, `validate`'s marks come from the
sheet's own `Mark` column (a cross-check input, never pricing); on a
folder book, from the newest statement:

- **6 open / 2 closed** trades in `fixtures/trades`.
- **BSH** — a Sep put bought 7/14 and closed 8/19 inside the trade, leaving
  the Oct leg: total **−$613.78**, of which **−$433** is realised, fees $3.78.
- **M4** = a `+2/−4/+2` FEB butterfly plus an APR/FEB diagonal.
- **Delta 1** = **+$135.20**.
- **LPTA** — one weekly put round trip, **−$160** plus **−$2.35** fees
  (**−$162.35** total), with its six byte-identical duplicate orders
  quarantined rather than netted.
- An **unassigned** JUL 26 box warning from the statement's `Options` section.
- Quantity reconciliation matches the 2026-08-28 statement exactly.

Every number above is reproduced **twice**, once through the TOS folder
path in the core golden tests and once through `fixtures/trades/legs.csv`
on the Legs path, and a test asserts the two agree.

Pricing has its own oracles: textbook BSM values, `proptest` parity and
monotonicity, IV round-trip, bumped against analytic greeks, forward
calibration, weighted vega under both references, the curve invariants (T+0 at
spot equals P&L; the expiry curve is piecewise-linear only when all legs expire
that date; long-vega curves rise with a vol shift), and a golden CSV of the six
curves for the fixture snapshot.

## Decisions still cited in code

Five labelled decisions are referenced by name from source, tests, the
justfile and the release checklist. This is what they mean.

- **D23 — Clear stops showing the trades; it deletes nothing of yours.**
  Clearing forgets the pointer in `<state_dir>/trade_source.json` (mode
  `0600`, putting that source at the front of `recent`), deletes Wingspan's own cached copy
  of the rows it last read (`trade_source_cache.csv` and
  `trade_source_cache.json`, both mode `0600`) and drops the cached market
  snapshot, whose quote universe was that book's own contracts. **No byte
  of your sheet, and no byte of any CSV file you imported, is read, moved,
  renamed or removed.** Cited by `web/src/components/ClearTradesControl.tsx`,
  its test, and `web/e2e/clear-trades.spec.ts`.
- **R2 — never recursively delete a user path.** `remove_dir_all` is banned
  outright across the application code by `clippy.toml`'s `disallowed-methods`,
  so a future refactor cannot reintroduce one by accident. Cited by
  `clippy.toml`, `crates/wingspan-cli/src/dump_contract.rs` (whose `--out`
  deletes only the `*.json` a previous dump left behind),
  `crates/wingspan-cli/tests/cli.rs` and `crates/wingspan-app/tests/trade_source.rs`.
- **R6 — the risk graph must stay responsive under a drag.** Dragging the
  price-range or vol slider re-solves and redraws the whole curve set, and that
  has to feel immediate. It is benchmarked by hand on a real display; the
  release checklist in `docs/DESKTOP.md` carries it as an owed item, because a
  headless box cannot measure it.
- **R8 — no build of Wingspan opens a remote-inspector socket.**
  `WEBKIT_INSPECTOR_SERVER` and `WEBKIT_INSPECTOR_HTTP_SERVER` are cleared
  before WebKitGTK reads them, with the single exception of
  `TAURI_WEBVIEW_AUTOMATION=true`, without which the WebDriver smoke cannot
  drive the shipped binary. Cited by `web/src-tauri/src/main.rs`; the rule and
  its exception are spelled out in `docs/DESKTOP.md` §13.
- **R11 — nothing from `fixtures/trades` reaches the installer.** The
  anonymised book is for tests only; the `.deb` carries the synthetic
  `fixtures/demo` and nothing else. Enforced as a content grep over the
  unpacked package, byte for byte the same in `just deb-gates` and CI's
  `desktop` job. Cited by the `justfile`.

## Extension points

`docs/ARCHITECTURE.md` has the table: a strategy is one row in the leg-template
table, a market-data provider is one trait impl plus a config entry in the
fallback chain, a statistic is one function plus a column definition, vol
dynamics is one `VolDynamics` impl, an index with its own AM/PM roots is one
row in the settlement-rules table (a stock needs none), a graph line type is one `GraphDate` variant plus a
legend entry, and a trade source (e.g. a broker API) is one impl of
`TradeSource` plus one `SourceRef`/`SourceKind` variant.
