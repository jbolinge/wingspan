# Wingspan

**Options position dashboard & risk analyzer** — built for SPX and XSP, and
works on any optionable symbol. Wingspan imports the
legs of your trades from a Google Sheet or a CSV, prices them with live
(Theta Data, Schwab or tastytrade) or delayed (yfinance) market data, and draws an
OptionNetExplorer-style risk graph. It is a Tauri desktop app for Linux:
a Rust core with a React front end in a WebKitGTK window. Nothing leaves
your machine except the market-data and sheet requests you configure.

> Butterflies have wings; the risk graph spans price.

![Portfolio cards, the open-positions blotter and the risk graph](docs/screenshots/dashboard.png)

## What it does

- **Positions** — every open trade's DIT/DTE, open and realized P&L,
  greeks and weighted vega, with a selected-subset view and live totals.
  Butterflies, verticals, calendars, diagonals and ratio spreads are
  assembled from the sheet's legs; four columns (`Trade`, `Side`, `Qty`,
  `OCC Symbol`) are all it needs. An XSP (Mini-SPX) hedge is priced from
  XSP's own quotes and counts as a tenth of an SPX contract, so it sits on
  the same risk graph as your SPX trades.
- **Any symbol** — type `AAPL`, `SPY`, `NDX`… on the Model tab, or pick a
  symbol you hold on Positions, and the whole app moves to it: trades, chain,
  model, risk graph. One symbol at a time; each keeps its own model and graph
  window. Stock options are American-style and are priced as European: early
  exercise, discrete dividends and assignment are not modeled (an expired
  covered call settles in cash and leaves the shares). VIX, futures
  options and adjusted contracts are not supported.
- **Risk graph** — the expiration line plus a T+x ladder (one click adds
  T+60, on the nearest trading day), breakevens,
  ±1σ/2σ bands, probability of profit and a what-if panel, driven by the
  app's own solved IVs so the graph and the table always agree. Zoom
  25–500%, drag to pan, and a T+0 strip of P&L, Δ, Γ, Θ, vega and weighted
  vega under the plot.
- **Model** — the option chain (calls left, puts right, ITM shaded) one
  expiration at a time, with a `Pos` column for what you already hold, and
  an **SPX | XSP** switch between the index and Mini-SPX's own chain. Type
  a quantity into any contract to add it to the risk graph at today's mark —
  or click its ask to buy one and its bid to sell one — drag it to another
  strike, and see the position as it stands ghosted
  behind the model. A row for the **underlying** above the chain shows its
  price, change, open/high/low and 30-day implied vol, and takes a quantity
  too: shares of a stock, for a covered call or a stock hedge, or units of the
  index, one delta each. The ticket shows Model / Position / Total greeks and
  writes the model out as thinkorswim order lines you can copy — an XSP
  leg's line says `XSP`, shares get a line of their own. **Setup** buttons (M200 CD, M200 CDS, STT; SPX and XSP only) build a
  named trade from the chain in one click: each leg fitted to its target
  delta, a balanced butterfly's wings kept equal, the expirations nearest
  the plan's DTE and of the kind it allows — ready for the risk graph and
  for thinkorswim. **Close** models the trade that closes the selected
  trades (every held contract at minus its quantity), so the exit is on
  the graph and in thinkorswim's order form in one click too.
- **Accounts** — the status bar's **account** button switches between
  books in one click, as OptionNet Explorer does. Your Google Sheet is the
  **live** account (tagged *live trades*): it tracks the real brokerage
  account and Wingspan never writes to it. **New account…** creates a
  **model** account — a CSV Wingspan keeps in its own state folder, with
  its own per-contract and per-share fees — where you can trade ideas and track them
  over time. On the Model tab, **Commit** books the modeled legs into the
  active model account as if they had been filled now (at the mark, or a
  price you type), closing against the selected trades first; it is
  greyed out on the live account. A CSV you import is read in place and
  never written either.
- **Time travel** — a calendar and step buttons (±1 day, ±1 hour, ±15
  minutes) in the tab row pick a past trading day and time, and the whole
  app — positions, P&L, greeks, the risk graph, the chain, Commit — treats
  it as "now", as OptionNet Explorer's date picker does: a trade opened
  later is not there yet, and a position whose contracts have all expired
  is under Closed. **Live** comes back to the present. The past comes from
  **Theta Data** (whatever history your subscription covers); without it the
  control is shown disabled with a sentence saying why (the demo book's
  synthetic prices have a history to try it on).
- **Market data** — Theta Data (through the Theta Terminal on your machine),
  Schwab or tastytrade live quotes, falling back to a yfinance bridge, a
  cached snapshot or statement marks, each labelled honestly with a status
  pill and per-cell staleness. The default order is Theta Data → Schwab →
  tastytrade → Yahoo Finance → cache.
- **Greeks** — Wingspan solves its own IVs and greeks; with Theta Data you
  may instead show Theta Data's delta, theta and vega (and gamma on Options
  Pro) in the positions, totals, chain and Model ticket, each marked with
  where it came from. The risk graph is always Wingspan's model.
- **Data health** and **Closed trades** — every warning with its fix, and
  the history with realized P&L, fees, win rate and average days held.

![The Model tab: the option chain, a modeled spread and the ticket](docs/screenshots/model.png)

## Install

The shipped product is a `.deb` for **Ubuntu 26.04 LTS**. Download it and
`SHA256SUMS` from the [Releases page](https://github.com/jbolinge/wingspan/releases),
then follow [`docs/DESKTOP.md`](docs/DESKTOP.md) to install, verify and
configure it.

On first run choose **Load demo book** (a wholly synthetic book, valued on
its own day) or **Import trades…** and paste the link of your tracker's
**Legs** tab, shared as anyone-with-link → Viewer, or pick a CSV export of
it (both live behind the status bar's **account** button, which also offers
**New account…** for a model account). Wingspan shows which columns it
found before loading anything, caches the last fetch so an offline launch
still shows the book (marked stale),
and **Clear trades** deletes nothing of yours. Market data is configured in
**Settings**; see [`docs/THETADATA.md`](docs/THETADATA.md),
[`docs/SCHWAB.md`](docs/SCHWAB.md),
[`docs/TASTYTRADE.md`](docs/TASTYTRADE.md) and
[`docs/CONFIG.md`](docs/CONFIG.md).

## Building from source

Prerequisites: the Rust toolchain in `rust-toolchain.toml`, Node 24,
[`just`](https://github.com/casey/just), Python 3 and the WebKitGTK 4.1 /
GTK 3 dev packages (`docs/DESKTOP.md` §13 lists them).

```bash
just dev      # the desktop window in dev mode against Vite
just ci       # every check CI runs: fmt, clippy, tests, web lint/types/tests, contract, e2e
just bundle   # the shipped .deb, a release build with the SPA embedded
just smoke    # drive the built .deb through tauri-driver + WebKitWebDriver
```

Web recipes run `npm ci` themselves when `web/node_modules` is missing or
stale. The dev-only `wingspan-devserver` exposes the same service layer over
HTTP on `127.0.0.1` for Vite and Playwright; it is never shipped.

## Layout

| Path | What it is |
| --- | --- |
| `crates/wingspan-core` | Domain model, Legs table parser, leg assembly, P&L, reconciliation |
| `crates/wingspan-pricing` | Black-Scholes, IV solver, forwards, greeks, weighted vega, risk-graph engine |
| `crates/wingspan-marketdata` | Theta Data, Schwab, tastytrade, yfinance, cache and statement sources, the history source, and the fallback chain |
| `crates/wingspan-app` | Transport-free application layer: config, state, services, trade sources, diagnostics |
| `crates/wingspan-cli` | `wingspan-cli` — `validate`, `risk`, `doctor`, `thetadata-check`, fixture tooling; ships as a sidecar |
| `crates/wingspan-devserver` | Dev-only HTTP/SSE server with the embedded SPA, and a fake Theta Terminal |
| `web/src-tauri` | `wingspan-desktop` — the shipped Tauri app |
| `web/` | React 19 + TypeScript + Vite + Tailwind + ECharts SPA |
| `fixtures/` | Anonymised test fixtures and the synthetic demo book |

## Documentation

- [`docs/DESKTOP.md`](docs/DESKTOP.md) — install, configure, run, build
- [`docs/CONFIG.md`](docs/CONFIG.md) — every config key
- [`docs/THETADATA.md`](docs/THETADATA.md) / [`docs/SCHWAB.md`](docs/SCHWAB.md) / [`docs/TASTYTRADE.md`](docs/TASTYTRADE.md) — the market-data providers
- [`docs/DATA-FORMATS.md`](docs/DATA-FORMATS.md) — the Legs table spec
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — crate map and extension points
- [`docs/IPC.md`](docs/IPC.md) — the frozen IPC contract
- [`docs/DOMAIN.md`](docs/DOMAIN.md) — domain rules, provider specs, golden numbers

## License

Copyright © 2026 Jason Olinger. Wingspan is free software, released under
the [GNU General Public License v3.0 or later](LICENSE).
