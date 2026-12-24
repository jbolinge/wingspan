# Architecture

```
Legs sheet / CSV ─parse→ LegRows ─replay→ Positions ─price(snapshot)→ Stats & Curves ─invoke/events→ SPA
```

(The dev-only `wingspan-devserver` serves the same DTOs over JSON and SSE
instead, for the Vite loop and Playwright.)

The source is a Google Sheet shared read-only, or a CSV file on this
machine. The sheet is fetched over HTTPS by **Rust**, never by the webview,
and only `docs.google.com` is reachable. A deployer may still set `[trades]
sheet_url` / `[trades] csv_path`, and `--demo` has its bundled book, but
neither is changeable at runtime and neither is required — with no source
at all the pipeline above simply runs on nothing.

This is a departure from "copy nothing": the bytes of the last successful
read — a sheet fetched over HTTPS **or a CSV file read off this disk** —
are cached at `<state_dir>/trade_source_cache.csv` (plus a `.json` sidecar
carrying `{ source, fetched_at, bytes, sha256 }`), both mode `0600` beside
the `0600` `trade_source.json` pointer, because a book that vanishes when
the network does — or when a removable disk is unplugged — is worse than
one kept on disk. So importing a local CSV does put a copy of its rows
inside the state directory; the file itself is never moved, renamed or
changed. `[trades] cache = false` opts out, and Clear deletes it.

The one exception to "Wingspan never writes a trade file" is a **model
account** (0.6.0, see [Accounts](#accounts-and-commit)): a Legs CSV that
Wingspan itself created under `<state_dir>/accounts/`. A Google Sheet, an
imported CSV and `[trades] csv_path` are still only ever read.

Everything below the service layer is pure, synchronous, unit-testable Rust;
I/O (files, HTTP, the Python bridge) sits at the edges behind traits. Every
response body is produced by `service.rs`, which takes an `&AppState` and
plain DTOs and knows nothing about any transport; `web/e2e/fixtures/contract/`
is a checked-in dump of all of them for the demo book, and CI fails if the
code stops producing it.

## Crates

| crate | contents | depends on |
|---|---|---|
| `wingspan-core` | domain model, a source-agnostic `LegRow` intermediate and the Legs CSV parser, trade assembly, P&L, reconciliation, warnings; shared market value types (`market.rs`); the TOS order *formatter* (`tos_format.rs`, the Model ticket's order lines); the commit planner/writer (`commit.rs`, pure: Legs text in, new Legs text out) (TOS order and statement parsers, now reached only from the core tests and `wingspan-cli export-legs`) | — |
| `wingspan-pricing` | BSM, IV solver, forward calibration (put-call parity), bump-and-reprice greeks, weighted vega, risk-graph engine, what-if | core |
| `wingspan-marketdata` | `SpotSource`/`OptionQuoteSource`/`HistorySource` traits; Theta Data (`thetadata/`: live, history, the `thetadata-check` self-check), Schwab, tastytrade, yfinance bridge, cached snapshot, statement-IV, fixture providers; fallback chain + refresh loop; behind the `testing` feature, test doubles and the fake Theta Terminal (a `wiremock` server — the shipped binaries never enable the feature) | core, pricing |
| `wingspan-app` | transport-free library: figment config, state, the service layer (`service.rs`), events, trade sources (sheet fetch, CSV, demo) + the on-disk source cache, the account registry (`accounts.rs`), diagnostics, demo book | all |
| `wingspan-cli` | `wingspan-cli` binary: `validate`, `risk`, `doctor`, `thetadata-check`, `dump-contract`, `export-legs` | wingspan-app |
| `wingspan-devserver` | **dev-only** `wingspan-devserver` binary: axum API + SSE over `wingspan-app`'s service layer, embedded SPA (`embed-ui`) — for Playwright and the Vite dev loop, never shipped, always bound to `127.0.0.1`; `fake-thetadata` serves the fake Theta Terminal on a real socket | wingspan-app |
| `web/src-tauri` (crate `wingspan-desktop`) | the shipped product: Tauri desktop app, shipped executable `wingspan` | wingspan-app |

The shared market value types live in **core**, not marketdata, to keep the
dependency graph acyclic (pricing consumes snapshots; marketdata's
statement-IV and cached-snapshot rungs consume the pricing solver — forward
calibration, the IV surface and BSM — for their sticky-strike reprice).

`web/` is a React 19 SPA speaking the frozen contract in `docs/IPC.md`; it is
bundled by Tauri from `web/dist` into the desktop app's webview (and, for the
dev-only harness, into `wingspan-devserver` via `rust-embed`).

## The IPC boundary

The SPA never speaks HTTP inside the shipped app. Every request it makes is a
Tauri `invoke` command in `web/src-tauri/src/commands.rs`,
`settings_commands.rs` or `picker.rs` — one `#[tauri::command]` per entry in
`docs/IPC.md`, each a thin wrapper over a `wingspan_app::service::*` function.
Three rules hold for all of them: every payload travels as one `request`
argument (Tauri snake_cases camelCase JS keys, but `types.ts` is already
snake_case); every command that answers from the service layer is `async`
and does its work behind a `JoinHandle`, so a panic becomes a 500-shaped
error the SPA can render instead of a spinner that never resolves (a
*synchronous* command that panics runs inside WebKit's own callback and
takes the whole process down) — the five native pickers (`pick_csv_file`,
`pick_python`, `pick_env_file`, `pick_token_file`,
`pick_tastytrade_env_file`) are `async` for a second reason on top of that:
a plain `#[tauri::command]` on a sync fn is dispatched *inline on the thread
that delivered the IPC request*, which on Linux is the GTK main thread, so a
picker that waits there for a chooser is waiting for the very thread that
has to build it, and the whole application wedges (see `picker.rs`'s header
— this is the 0.2.0 folder-picker hang); and no command
that changes what the app executes, or where it reads a secret from, takes
a path from JS — the five path-shaped settings are written only by those
pickers, each behind its own confirmation dialog: `[yfinance] python`,
`[schwab] token_path`, `[schwab] env_file`, `[tastytrade] env_file`, and
`[trades] csv_path`.
`docs/IPC.md` is the frozen shape; this is the mechanism that serves it.

## The pending-boot `AppSlot`

`AppState::build` can take up to ~40 seconds on a cold Schwab launch — the
window is shown before it finishes, because a window that shows nothing for
40 seconds looks like one that failed to start. Every command reads the
application through `AppSlot`, a `tokio::sync::watch` cell: before boot
publishes, a command **pends** rather than answering an error, so the window
shows a spinner rather than an error it would have to retract. `health` is
the one exception — it reads the slot without awaiting it, so a caller can
ask whether the app is up yet without joining the queue. The SPA does not
call it: it learns readiness from the `app_ready`/`app_error` events, with
the pending `trades` query covering the wait. `wingspan-devserver`'s
`/api/v1/health` is what `web/playwright.config.ts` polls.

## A source change is a restart

Importing a different sheet or CSV, clearing the source, entering or
leaving the demo book, and writing a settings patch that touches the
provider chain all go through the same path: the whole `Runtime` —
`AppState`, its background refresh loop, its
event pump — is swapped for a freshly built one, never mutated in place.
The slot is emptied first, so a command that arrives mid-swap pends on the
next value instead of reading a half-changed application; the old runtime
is dropped only after the new one is published, which is what aborts its
refresh loop and event pump cleanly. This is what makes "Load demo book"
and a Settings save safe operations rather than half-applied ones: there is
no state to leave inconsistent, because there is only ever one `Runtime` in
force.

## Time travel

Since 0.7.0 the app can look at a past instant T as if it were the present
(`docs/IPC.md` §Time travel; the domain rules are `docs/DOMAIN.md` §Time
travel). Unlike a source change it is **not** a restart: it is switched
**in place** inside the one `AppState`, like the daily valuation-date roll,
under the same `source_change` then `reload_lock` locks a source change
takes — so moves apply one at a time, and a relative step starts from where
the previous one landed.

- **Two clocks.** `AppState::build` wraps the caller's clock (the system
  clock, or the pinned demo/`--as-of` instant — "the present") in a
  `TravelClock`: `now()` is T while travelling, the present otherwise;
  `wall()` is always the present. Valuation reads the travel clock (the
  fallback chain, `MarketService`, the cache/statement/fixture rungs,
  `AppState::now()`, valuation dates, the commit instant); the network
  clients (Theta Data, Schwab, tastytrade, yfinance: tokens, budgets,
  cooldowns, the Theta Data caches) get
  the base clock, whose idea of now never moves. `AppState::wall_now()` is
  the present, and bounds every move: never the future.
- **The history capability.** A provider that can serve the past implements
  `HistorySource` (`wingspan-marketdata/src/history.rs`: `spot_at`,
  `quotes_at`, `expirations_at`, `chain_at`, `close_on`, `earliest`) and is
  registered with `ProviderRegistry::history`. `history_chain_at(T)` builds
  an ordinary `FallbackChain` of `HistoryAt` adapters at T on a fixed clock,
  so every rule of the live ladder (dedup, calibration pairs, missing-quote
  counts) applies unchanged — minus the live "market is closed" sentence.
  Two implement it: the demo's `FixtureSource`, and `ThetaData`, which
  `providers.rs` registers whenever `[thetadata] enabled` (independent of
  the ladders). With none registered the feature reports itself unavailable
  and the app is live-only. A `HistorySource` stamps every answer
  `as_of = T`, and refuses an instant it cannot serve with
  `MarketDataError::NoHistory` — a sentence naming the instant in New York
  time, which the move relays as its 422.
- **Fetch, then commit.** A move fetches everything first — the as-of book
  re-assembled from the source text kept in memory (never a network read,
  never the trade source), the expiry closes the as-of book needs
  (`close_on`, held in memory), and `MarketService::preview` of the market
  at T, which publishes nothing. Any failure refuses the move (422
  `no-history`) with **nothing changed**. Only then, with no `.await` in
  between: pin the clock, `MarketService::enter_history(chain, snapshot,
  book contracts)` (the as-of universe is installed under the same switch
  lock as the chain and the epoch, so a refresh starting right after the
  switch can never quote the previous mode's book), publish the as-of book,
  emit `trades_changed {reload}`. Live is the
  reverse (`leave_history` republishes the stashed live snapshot so the
  screen is never empty, and wakes the refresh loop) and never fails.
- **One atomic mode.** `MarketService` holds the history chain in one
  `ArcSwapOption`; `ladder()` is it when set, else the live chain, and every
  fetch goes through `ladder()`. An epoch counter bumped on every enter and
  leave makes a fetch that straddles a switch publish, persist and cache
  nothing. `MarketService::current_as_of` reads the snapshot and the
  instant it answers for as one value under that lock; the settlement
  ladder's close-ledger cut-off comes from there, never from the travel
  clock (which a switch moves a moment before or after the snapshot).
- **Gated while travelling:** the snapshot disk cache and the close ledger
  are never written (`observe_snapshot` does nothing; a historical intraday
  level is not a close); the valuation date never rolls; the refresh loop
  does not fetch on its timer (an explicit request still quotes a new book
  or model at T); the statement rung is left alone; the close ledger serves
  no entry seen after T; `commit_model` refuses when the account holds
  activity after T. The SPA prunes nothing persisted (expired model legs,
  graph dates) and parks — rather than drops — a selected trade the as-of
  book does not hold.
- **Nothing persisted.** A rebuild (settings save, demo toggle) or a restart
  always comes back Live.

## The active underlying

Since 0.9.0 Wingspan takes any optionable symbol, **one group at a time**. A
group is a base underlying plus the products quoted as a fraction of it:
`SPX` = {SPX, XSP}, `AAPL` = {AAPL} (`group_of`/`products_of` in
`wingspan_core::contract`; `normalize_symbol` is the only way a typed symbol
gets in). Pricing stays single-underlying: one spot, one x-axis, one total.

- **The book is whole, the view is not.** `BookState` holds every trade and
  the active group; `positions` and `contracts` are that group's only. Being
  one published value, book and symbol can never disagree. A trade whose rows
  span groups is split at assembly, so nothing downstream has a special case.
- **A switch is a move like time travel's**, not a restart:
  `AppState::set_underlying` takes `source_change`, `reload_lock`, the model
  registration lock and `travel_gate` in that order, fetches a market for the
  new group first (the live snapshot this session last had of it, else
  `MarketService::preview_underlying`; while travelling, the history ladder at
  the same instant), and only then, with no `.await`, commits
  (`MarketService::switch_underlying`, model contracts cleared, book
  published, `trades_changed {underlying}`). A symbol nobody can price is a
  422 and changes nothing. The epoch bump discards a fetch for the old group.
- **What is remembered.** `<state_dir>/underlying.json` (`active_underlying.rs`),
  written only by a finished switch and read only at a boot that honours the
  saved trade source — never by the demo, `wingspan-cli` or tests, which start
  on SPX. The snapshot cache and close ledger have one file per symbol
  (`snapshot-AAPL.json`, `closes-AAPL.json`; SPX keeps the old names).
- **XSP is priced off XSP.** `Market.products` holds XSP's own forward curve
  and surface, solved with SPX ÷ 10 as the spot; `Valuation::own_product` uses
  them for a contract that has a solved quote of its own, and everything else
  goes through `pricing_proxy` (SPXW ÷ 10), reported as `priced_from`. The
  SPX curve and surface never see an XSP quote. The axis stays in SPX points.
- **The SPA** learns the group from `underlyings` (which never needs prices),
  keys every group-scoped query by it, and parks what means nothing on another
  symbol — model legs, selection, graph window — per group in its store.

## Displayed greeks (Theta Data's or Wingspan's)

Every greek Wingspan shows is computed from its own solved IVs — unless
`[thetadata] greeks = "thetadata"`, where the *displayed* now-greeks may be
Theta Data's. The seam is explicit and opt-in, so the default path is
bit-for-bit what it was:

- `wingspan_pricing::displayed` takes an optional `ProviderGreeks` (per
  quoted contract, already in Wingspan units). `Market::leg_analytics_with`,
  `position_greeks_with`, `displayed_weighted_vega*` and
  `chain_analytics_with` consult it **per greek**: a finite provider value
  wins, anything else (gamma on Options Standard, no usable row, a settled
  or expiring leg) is the computed value. An XSP leg priced on its own quote
  takes XSP's own provider greeks, converted to SPX points (delta × 0.1,
  gamma × 0.01); one priced from SPXW looks its proxy up and
  scales by 0.1 (`pricing_proxy`), the same homogeneity the model uses. With `None` — or an empty map — every function
  returns exactly (`==`) what the old one does; the golden numbers do not
  move.
- `wingspan-app` decides whether to pass it: `provider_greeks_for(mode,
  source, quotes)` is `Some` only when the mode is `thetadata` **and** the
  snapshot's (or chain's) option source is `thetadata`. Any other rung —
  Schwab, the cache, statement marks — is always computed.
- The risk graph, T+n lines, the T+0 greek strip, what-ifs, the
  compare/position overlays and model orders never take a `ProviderGreeks`:
  they reprice hypotheticals no provider can quote. The risk-graph response
  is byte-identical in both modes (a test proves it). `iv_hint` is never set
  by Theta Data, so the IV solve cannot differ between modes either.
- The wire says where each number came from, additively: `greeks_source`
  (`delta`/`gamma`/`theta`/`vega`, each `"computed" | "thetadata" |
  "mixed"`) on legs, trades, the portfolio, chain rows and the chain
  response, plus `greeks_mode` on the snapshot (`docs/IPC.md`). The SPA's
  `GreeksSourceBadge` is driven by those fields, never by the setting alone.

## The Model tab: chain reads and model legs

The option chain is a provider capability, not a snapshot field. Two
`OptionQuoteSource` methods — `expirations` and `chain`, both
default-unsupported — are walked down the configured option ladder by
`FallbackChain::resolve_expirations`/`resolve_chain`; `MarketService` keeps
the answers in memory (the listing for 15 minutes, up to eight expirations'
chains for one refresh interval each, a failed refetch serving the previous
answer marked `stale`) and **never** writes them to disk or into the
published snapshot. `wingspan-app` solves a chain against the book's own
priced market (`wingspan_pricing::chain_analytics`), so the chain, the
positions table and the risk graph share one spot, one forward curve and
one IV solver.

Model legs are **UI scratch state**. The SPA owns them (persisted in its own
`wingspan.ui` storage); Rust never stores one. They arrive as the
`model_legs` field of each `risk_graph`/`what_if`/`portfolio` request and
live for that one call: `service::model_position` validates and nets them
into a synthetic `Position` with the id `model`, entered at the current mark
(so the T+0-at-spot invariant below holds with any model), and the engine
prices it beside the selected trades — or alone, when the id list is empty:
`service::positions_with_model` gives all three commands that one rule,
because an empty list is the only way a request can say "no trades".
Nothing about the book, the warnings list or the trade rows ever sees it.

On the SPA side the tab is two views behind one switch (`model.view`,
persisted): **Chain**, one expiration's chain at a time (`model.expiry`, a
section key, `null` for none open, or `'auto'` for the first listed
expiration the model has a leg in, else the first the position holds, else
the nearest), and **Risk graph**, which mounts the very `RiskGraphPanel`
Positions does — same props, same TanStack Query keys, so the switch costs
no request. The model ticket stays beside either view; its greeks table is
three `portfolio` calls (the model alone, the selected trades alone, and the
two together — the last one the graph header's own key), so its numbers are
the ones behind the curves.

**Trade setups** (`web/src/lib/setups.ts`, the `SetupsPanel` above the
ticket) are data, not code: a setup lists its legs (right, signed quantity,
target |Δ|, expiry slot), its slots (target DTE, and for a diagonal's long
leg the DTE ratio it keeps to another slot) and which legs form a balanced
butterfly. A click runs `pickSetupExpiries` over the listing the chain on
screen offers, `fetchQuery`s each slot's chain under the very keys and
strike scope the open chain uses (so an open chain is not fetched twice;
a leg on the window's edge has its expiration fetched whole and refitted),
fits the legs with `fitSetup` —
Wingspan's own solved deltas, never a provider hint — and makes the fit the
model with `setModelLegs` (replacing it), then opens the first leg's
expiration. Rust sees nothing new: the fit is ordinary model legs. The rules
and the M200 and STT parameters are in `docs/DOMAIN.md`; adding a setup is
adding an entry to `SETUPS`. The panel's **Close** button fits nothing:
`closingLegs` (`lib/model.ts`) nets the selected trades' legs per contract —
the trades the graph draws under the model, never the whole book — and
negates them, and the panel makes those the model and opens the first
live leg's expiration; with nothing selected the button is disabled. On a
model account an expired held contract is included too — read from the
trade's `expired_legs` (the server's New York-date split; it is no longer
in `legs`) — flagged `expiredClose`: `isLiveModelLeg` never passes it, so
it reaches no read request, the daily prune keeps it, and only
`commit_model` receives it. The Model tab drops such legs once the active
account is known not to be a model account (nothing could book them).

With a model drawn over selected trades the panel sends a third `risk_graph`
request — the drawn one with `model_legs: []` — and draws its lines as a
dashed, warm-grey ghost family under the combined curves
(`model.comparePosition`, persisted, on by default; `chartOption.ts`,
"compare"). Its `dates` are pinned to the combined response's own lines
(`effectiveDateSpecs`): with `dates: null` the server lays each request its
own ladder off *its* front expiry, and a model that adds a nearer expiration
would put the ghosts at other offsets than the lines they shadow. With nothing
selected the request is never sent — `trade_ids: []` without a model is the
whole book.

The one piece of server-side state the model has is the **extra quote
universe**. `set_model_contracts` hands the complete set of modeled
contracts to `MarketService::set_extra_universe`, then awaits one bounded
`refresh_once`, so the next graph prices each modeled leg off its own quote
rather than a neighbour's vol. The set lives on the running
`MarketService` — so, like everything else in a `Runtime`, it is gone after
a source change, a settings save or a demo toggle, and the SPA registers it
again on `app_ready` and `trades_changed`. The extras' quotes are part of
the snapshot (and so of the on-disk cached snapshot) like the book's.

**Units of the underlying** (0.10.0) — shares, or index units — travel beside
the legs and never among them. In core, `Instrument` is what a row, a fill and
a commit line are about; a netted position keeps `legs` and a separate `units`,
so quote universe, surface, expiries and settlement cannot meet a unit by
accident. The pricing `Position` has the same second list, valued by
`Valuation::unit_value`, a straight line. On the wire they are the optional
`model_units` / `units` arrays, omitted when empty; in the SPA `model.units`,
one entry per product, parked with the legs on a symbol switch. They need no
quotes, so `set_model_contracts` is not told about them.

The tab's **underlying row** reads price and change from the snapshot, and the
rest — the day's open/high/low and the 30-day ATM vol — from
`underlying_stats`, asked only while the tab is shown.
`MarketService::day_range` asks the provider the snapshot's spot came from and
no other; `atm_quotes` asks the option ladder for a few strikes of one or two
expirations. Both are cached for one refresh interval, dropped on a symbol
switch or a time-travel move, and never touch the snapshot, its cache or a
provider's health (`atm_quotes` runs in `unrecorded::scope`, which every
provider's outcome recording checks): a missing one is a dash. The SPA keys the
answer on the travelled-to instant and drops it when the clock is set.

### The ticket as thinkorswim orders

The ticket's **Orders** block lists the model as order lines a trader pastes
into thinkorswim. `service::model_orders` validates and nets the legs by the
very helper `model_position` uses, groups them with
`wingspan_core::tos_format::group` (named spreads first — an iron condor
stays one `IRON CONDOR`, an unbalanced position is decomposed into smaller
named 1:1 spreads, a one-expiry order keeps to one root while a calendar
or diagonal may cross `SPX`/AM and `SPXW`), values each contract with the same
`value_now` a model leg is entered at, and writes each order with
`tos_format::render`. The formatter lives in Rust, beside the order parser,
for one reason: **every line it writes is round-trip tested through
`tos_order::parse`** — the line must parse back to the same signed legs,
side, strategy, quantity and price with no warnings, and the orders' legs
must sum back to the netted input (unit tests per strategy, plus a proptest
over random bags). Shares are a line of their own (`render_stock`, read back by
`parse_stock`); index units get a note instead. The parser's hard-won grammar is the oracle; there is no
second implementation of it in TypeScript. The SPA renders the lines and
copies them: in the desktop app through the `copy_text` command (`arboard`
on a worker thread — the webview's `navigator.clipboard` cannot be relied
on under WebKitGTK, and no clipboard plugin permission is granted), in the
browser through `navigator.clipboard` (`web/src/lib/clipboard.ts`).

## Accounts and commit

An **account** (0.6.0; `docs/IPC.md` §Accounts) is a trade source the
status bar's account menu switches to by id: `live` (a Google Sheet — the
real brokerage account), `model` (a Legs CSV Wingspan created) or `import`
(a picked or configured CSV). `wingspan-app/src/accounts.rs` owns the
registry, `<state_dir>/accounts.json` (`0600`, atomic), and builds the menu
from the active source, the `[trades]` default, `trade_source.json`'s
`recent` list and the registry. Selecting an account is `set_source` with a
request Rust already holds — no path and no share link comes from JS — so it
behaves exactly as an import of that source does. A model account's
own file is kept out of `recent`, so switching between model accounts can
never push the live sheet off the menu.

**`commit_model` is the only code that writes a trade file**, and it writes
only a registered model account's own `<state_dir>/accounts/<slug>.csv`
(created header-only, `0600`, by `create_account`). The layering:

- `wingspan_core::commit` is pure and synchronous: Legs text + netted,
  priced legs + target trades → the new Legs text and the lines it changed.
  Untouched records are copied byte-for-byte (record byte offsets from the
  same `csv` reader config the parser uses); a closed row gets `Closed` /
  `Close Price`, a partly closed row is split, new rows follow the header's
  own column order. Before it returns, the new text is **parsed back through
  `sheet::parse_csv` + `legs::assemble`** and must yield exactly the old
  positions plus the committed quantities, with no new error and no new
  skipped row; anything else is refused and nothing is written. Unit tests
  per rule plus a proptest over random commits hold that to account.
  `legs::trade_ids` shares `assemble`'s grouping, so a commit names trades
  by the very ids the book shows.
- `AppState::commit_model_legs` holds the `source_change` lock for the whole
  commit, re-reads the file from disk (a regular file inside the accounts
  directory, no symlink, under the 8 MiB limit), plans, keeps one
  `<slug>.csv.bak`, writes atomically, and reloads the book exactly as
  `reload` does (`trades_changed { reload }`, the quote universe and the
  cache following).
- `service::commit_model` validates and nets the legs with the same helper
  as Model legs, prices an unpriced leg at its `value_now` only when the
  snapshot quotes it with a mark (never an interpolated value), and refuses
  with `account-read-only` unless the active source is a registered model
  account — dry runs included.
- **Expired legs** (0.6.1): the one place a contract that expired before
  the valuation date is accepted. The helper's expired check is a parameter
  (`service::Expired`), `Allow` only here; `wingspan_core::commit` lets such
  a leg only close (dated its expiry, no fee) and refuses any remainder that
  would open; an unpriced one is booked at `PricedMarket::settlement`, the
  value the book already holds it at. Nothing writes an expired leg unasked.

**`delete_account`** (0.6.1) is the only code that deletes a trade file:
`AppState::delete_account`, under the same two locks as Clear, takes the
entry out of the registry first (`accounts::unregister`, atomic), then does
Clear's body (`clear_locked`) when the account was active — or prunes
`trade_source.json` when it was not — and only then removes `<slug>.csv` and
`<slug>.csv.bak` (`accounts::remove_files`: two `remove_file`s on paths built
from the validated slug). A crash between steps leaves an orphan file at
worst, never a registry entry that breaks boot.

## Invariants

- All displayed greeks and all risk-graph curves use **our solved IVs** — the
  table and the graph always agree; the T+0 curve at spot equals the
  dashboard P&L — with or without model legs, which are entered at the
  current mark.
- Every order line `tos_format` writes parses back, through `tos_order`, to
  exactly the legs it was written from.
- Every file `commit_model` writes parses back, through the Legs parser and
  assembler, to exactly the old positions plus what was committed — and it
  is never a sheet, an imported CSV or `[trades] csv_path`. The only files
  ever deleted are a registered model account's own CSV and `.bak`
  (`delete_account`).
- Warnings are data with severity + anchors, surfaced in the UI; malformed
  input never panics.
- Per-trade attribution knowingly differs from broker/tax lots (the account
  nets across trades); reconciliation is quantity-only and says so.

## Extension points

| to add | touch |
|---|---|
| a strategy (e.g. `BACKRATIO`) | one row in the `Strategy` leg-template table in core |
| a market-data provider | one impl of `SpotSource`/`OptionQuoteSource` + a config entry in the fallback chain |
| an option-chain source (the Model tab) | override `expirations` + `chain` on that provider's `OptionQuoteSource` impl — both default to `Unsupported`, which the chain ladder skips with one sentence rather than counting as a failure |
| a statistic/column | one function in core/pricing + one column def in the SPA table |
| vol dynamics (e.g. sticky-delta) | one impl of the `VolDynamics` trait in pricing |
| an underlying | nothing for a stock or ETF; an index with its own roots is one row in the settlement-rules table (`contract.rs`), which also lists the reserved roots; an index priced as a fraction of another (XSP = SPX ÷ 10) is one more row in `INDEX_PROXIES` there |
| a graph line type | one `GraphDate` variant + SPA legend entry |
| a history provider (past dates, like `ThetaData`) | one impl of `HistorySource` in `wingspan-marketdata` + `ProviderRegistry::history` in `providers.rs`; the time bar enables itself |
| a provider whose greeks can be displayed | fill `OptionQuote::greeks_hint` (Wingspan units) and widen `provider_greeks_for` in `state.rs` to that provider's name; `greeks_source` then reports it |
| a trade source (e.g. a broker API) | one impl of `TradeSource` in `wingspan-app` + one `SourceRef`/`SourceKind` variant |

Manual leg entry is the seam this leaves open — `Vec<LegRow>` →
`book::from_legs` plus one `impl TradeSource`; `SourceRef::Manual`,
`SourceKind::Manual` and `LegOrigin::Manual` are reserved and a
`set_trade_source` request of `{ "kind": "manual" }` answers 422 today.
What is **not** designed: a persisted leg store with add/update/delete. The
Model tab's legs are deliberately not one (see above); the quote universe
for contracts not yet in the book is `MarketService`'s **extra** universe,
which every refresh quotes beside the book's own contracts.

See `docs/DATA-FORMATS.md` for the full parsing spec and `docs/DOMAIN.md`
for the domain rules, the provider specs and the acceptance numbers.
