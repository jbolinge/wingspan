# Data formats

Wingspan's input is the **Legs table** — a Google-Sheet tab or a CSV with
the same columns — and this document is the parsing spec for it, and (for
a model account's own CSV, since 0.6.0) the writing spec too
(§[Writing rows](#writing-rows-commit)).

The three thinkorswim (TOS) formats documented below are **no longer read
by the application**. Their parsers stay in `wingspan-core` as test-only
code, exercised by `fixtures/trades/` (anonymised) with two named
exceptions: ratio-prefixed butterflies (`1/3/2 ~BUTTERFLY`) and
`BACKRATIO` are covered only by unit tests in `strategy.rs`/`tos_order.rs`,
not by any fixture or assembly/API integration test — and reached from
`wingspan-cli export-legs`, which turns a TOS folder into a `legs.csv` so
the hand-checked numbers in `docs/DOMAIN.md` keep an independent witness
of the Legs path.

The order grammar (§[Order grammar](#order-grammar)) now also runs the
other way: the Model tab's **Orders** block *writes* it. `wingspan_core::
tos_format` groups the modeled legs into the spreads TOS names and renders
each as an order string the trader pastes into thinkorswim
(§[Writing orders](#writing-orders-tos_format)). The parser is still
test-only, but it is now also the formatter's oracle: every line the
formatter writes is parsed back and must return the same legs.

`fixtures/demo/` is a second, wholly synthetic book in the same shape — the
one **Load demo book** shows (and `wingspan-devserver serve --demo` in the
dev harness) — now `fixtures/demo/legs.csv`, emitted by both
`scripts/make_demo_book.py` and `export-legs` (a test asserts they agree)
and loaded through the real CSV path. It is the only fixture with an `IRON
CONDOR` or a `STRANGLE`. The TOS tree that generates it stays on disk and
in the `.deb` for the test-only parsers below.

The fixtures are a **dated** snapshot: `fixtures/trades`' statements end
2026-08-28, `fixtures/demo`'s 2026-08-26, and their expiries follow. The demo
book is therefore valued on 2026-08-31 rather than on the host's today
(`docs/CONFIG.md`), so the dates in the examples below stay the dates the app
shows.

## The Legs table

**Where it comes from.** A Google Sheet shared anyone-with-link → Viewer,
fetched by Rust as
`https://docs.google.com/spreadsheets/d/<id>/gviz/tq?tqx=out:csv&sheet=<tab>`.
When the pasted link carried a gid (`…#gid=123456789`), that gid is kept
with the source and tried once as a fallback — `…/gviz/tq?tqx=out:csv&gid=123456789`
— if the tab name misses, so a tab renamed after the import still resolves.
A link pasted without one has no fallback: nothing infers a gid later,
because a gviz CSV response does not carry one. A published link uses
`/d/e/<pubid>/pub?output=csv&gid=123456789` instead, and **cannot select a
tab by name at all** — with no gid in the link it serves the first tab,
whatever `[trades] tab` says, and the probe's `note` says so.
Accepted user input: an `/edit` link, an export/gviz URL, a published
link, or a bare id — Rust extracts the id and builds the URL itself, so no
user-typed string is ever fetched verbatim. Only `docs.google.com` is ever
requested, and a redirect is followed only back to that same host or to
`accounts.google.com` (the signal a sheet is not shared). Or the same table
as a local CSV file (Google Sheets' own File → Download → CSV of that one
tab); in the desktop app that path has to come from the **Pick a CSV file…**
chooser (`docs/IPC.md`).

**Header matching.** Strip a UTF-8 BOM from the first field; scan the
first five records for the one that resolves every required column
(`sheet_header_offset`, info, when the header is below row 1); column
order is irrelevant; header names are normalised by lowercasing, keeping
ASCII letters, digits and `#`, collapsing every other run of characters to
a single space, and trimming — which is why `#` normalises to `#` rather
than the empty string, and `trade #` does not collide with `trade`. A
duplicated logical column is `sheet_duplicate_column` (info) and the first
wins.

**Required columns** — a missing one **refuses the whole import** with
`sheet_column_missing` and reads zero rows; a blank required cell skips
that one row with `sheet_row_skipped`:

| logical | aliases | why |
|---|---|---|
| `trade` | trade, trade name, name, trade id | groups rows and becomes the trade's slug |
| `side` | side, b s, buy sell, action | Qty is unsigned |
| `qty` | qty, quantity, contracts, size | leg magnitude |
| `occ` | occ symbol, occ, symbol, tos code, tos symbol, option symbol | the contract |

**Expected columns** — absent (or entirely blank) costs one
`sheet_column_absent` and the import is still accepted:

| logical | aliases | absent means |
|---|---|---|
| `opened` | opened, open date, entry date, date opened | falls back to the `Key` column's date, else the row's `closed`, else the load's as-of date |
| `open_price` | open price, entry price, avg open | every leg gets `avg_cost: null` and a cost basis of 0 |

**Optional columns**: `instance_no` (#, no, trade no, trade #); `key`;
`closed` (closed, close date, exit date); `close_price` (close price, exit
price) — a `Closed` date with no close price removes the leg from the
position, banks nothing, and warns `sheet_close_price_missing`; `status`
(cross-check only — a leg is closed iff it has both `closed` and
`close_price`); `fees` (fees, commissions); `mark` (**cross-check and
tests only — marks are never used for pricing**, live providers only);
`structure`/`strategy` (first non-empty value per trade wins; absent means
Wingspan summarises the legs itself, strikes and expiries, with no
strategy name — a group on anything but SPX is named before its strikes,
`10x XSP 650P DEC26`, `10x AAPL 200C JAN27`, and never shares a group with
another underlying's legs); `expiry` (expiry, expiration, exp, exp date, expiry date, expiration date,
expires — cross-check; the OCC code wins); `leg`/
`description` (a human label); `pnl`/`p l` (cross-check). `Days`, `Band`
and every unrecognised column are ignored silently, except that an expiry,
strike or right under one keeps a bare symbol from reading as shares (below).

**Value parsing.** Money goes through the same cleaner the statement
parser uses, so `(12,196.99)`, `$`, thousands separators and the
`--`/`N/A` sentinels all work. Dates accept `%m/%d/%Y`, `%Y-%m-%d`,
`%m/%d/%y` and `%b %d %Y` (Sheets exports a column in its *display*
format, so `7/14/2026` with no leading zeros is the common case). Side:
`buy|b|bot|bought|bto|btc` is a buy, `sell|s|sld|sold|sto|stc` a sell;
anything else skips the row. Qty is unsigned and `0` skips the row; a
signed cell that disagrees with Side warns (`sheet_value_disagrees`) and
**Side wins**. `Key` is split on `|`: field 0 is `rsplit_once(whitespace)`
into (name, ISO date) — names contain spaces, e.g. `Delta 1` — field 2
parses as `%Y-%m-%d %H:%M:%S` for the event instant, and field 4 (since
0.7.0), when present and parseable the same way, is the instant the row was
**closed** (written by `commit_model`, below; a short or odd `Key` never
warns). Both instants are on the `[trades] timezone` clock; only time travel
reads them against a cut-off (`docs/DOMAIN.md` §Time travel). `OCC Symbol` is the
compact TOS code (`SPX270219P6625`, `SPXW260821P5875`, `XSP261218P650`),
with a fixed-width 21-character OSI string (`XSP   261218P00650000`)
accepted as a fallback; the **root names the underlying** (since 0.9.0 any
optionable symbol — the table is in "Contract identity" below), the root and
settlement come from the code, never from the calendar, and a symbol whose
root is not supported (a VIX option, an MES futures row, an `XSPW` that does
not exist) skips with "not a supported option symbol: …" and the reason. A
cell that is a bare symbol is a row of the underlying itself — see "Shares and
index units" below. An
XSP row is an XSP leg in its own prices (`Open Price`, `Close Price` are XSP
premiums); the pricing layer values it through its SPX proxy (see
`docs/DOMAIN.md`), so nothing converts it on import.

**Shares and index units** (since 0.10.0). A row whose `OCC Symbol` is a bare
product symbol — `AAPL`, `BRK.B`, `SPX`, `XSP` — holds **units of the
underlying**: shares of a stock or ETF, or index units (one delta each, not a
tradable thing) of SPX, XSP, NDX or RUT. Nothing else about the table changes:

```csv
#,Trade,Leg,Side,Qty,Opened,Open Price,Closed,Close Price,Mark,Status,Fees,Expiry,OCC Symbol,Structure,Key
3,AAPL covered call,,BUY,100,2026-12-23,343.50,,,,Open,0.00,,AAPL,,AAPL covered call 2026-12-23||2026-12-23 10:04:00
3,AAPL covered call,,SELL,1,2026-12-23,4.20,,,,Open,0.65,2027-01-15,AAPL270115C360,,AAPL covered call 2026-12-23||2026-12-23 10:04:00
```

- `Open Price` and `Close Price` are per share or per index point, and the
  row's money is `Qty × price` — there is no ×100.
- The cell is tried as a TOS code, then as an OSI string, and only then as a
  bare symbol, which may hold **no digit**: a mistyped option code can never
  become shares, and every option row reads as it always did. A weekly root
  (`SPXW`), VIX and futures are refused with their own sentence.
- **`Expiry` must be blank.** A bare symbol beside an expiry looks like an
  option whose code was cut short, so the row is skipped: "AAPL names no
  option but the row has an Expiry". The same goes for a value in a column
  Wingspan does not otherwise read whose header names an expiry or a strike,
  and for `CALL`, `PUT`, `C` or `P` under `Type`, `Right`, `Put/Call` or
  `C/P`: "SPX names no option but the row has a value under "Strike"".
- Placeholders and labels are not tickers: `N/A`, `NA`, `NONE`, `--`,
  `TOTAL`, `CASH`, `CALL(S)` and `PUT(S)` skip the row (so shares of the few
  tickers spelled that way cannot be entered; their options can). A separator
  is read only in a share class Wingspan knows, `BRK.B` and `BF.B`.
- **`Qty` must be a whole number**; `10.5` skips the row (an option row keeps
  truncating).
- Before 0.10.0 such a row was skipped with a warning. A sheet that has one
  now loads it as shares.

**One trade, one underlying** (since 0.9.0). A trade's money, greeks and
risk graph need one price axis, so a trade whose rows span underlying groups
(SPX and XSP are one group; every other underlying is its own) is split into
one trade per group. The group of the trade's first row keeps the name and
id; each other becomes `<name> (<group>)` — `Hedge (AAPL)` — with an id made
from that name, and warns `trade_split_by_underlying`. The parts' cash flow,
fees and P&L sum to the whole.

**Trade identity.** `#` — the Trades-tab ordinal, repeated on every leg
row of that trade — groups rows when present; otherwise the ISO date
inside `Key`; with neither, every row sharing a name is one trade plus
`sheet_trade_instance_unverified`. There are **no gap heuristics**: a
trade that rolls weeks later is still one trade. A trade's open date is
the `Key` date if there is one, else the earliest `Opened`; it is closed
only when every one of its legs is.

**How rows become a position.** One row becomes one opening leg event
and, when it carries both a close date and a close price, one closing
event. Events replay through the same cost book the folder path used,
sorted by date. Within a date, events that carry a clock time (an open's
`Key` field 2, a close's `Key` field 4) replay **by the clock**, so a position
closed at 10:00 and re-opened the other way at 12:00 is held at the 12:00
price. A date-only event keeps **opens before closes**, and a row's own open
always comes before its own close — otherwise a same-day open-and-close
replays close-first and halves the cost basis. A row with a blank `Open
Price` contributes quantity and zero basis.

**The P&L cross-check.** The sheet's own P&L is post-fee; Wingspan's
`realized` stays pre-fee. A closed leg should satisfy `(close − open) ×
|qty| × 100 × sign − fees`, an open leg `(mark − open) × |qty| × 100 ×
sign − fees` (× 1, not × 100, for shares and index units); more than $0.01
apart is `sheet_pnl_disagreement` (info), never a refusal.

**Example header** — the column order `wingspan-cli export-legs` writes,
which is also what `fixtures/trades/legs.csv` and `fixtures/demo/legs.csv`
carry:

```
#,Trade,Leg,Side,Qty,Opened,Open Price,Closed,Close Price,Mark,Status,Fees,Expiry,OCC Symbol,Structure,Key
```

A tracker's own Legs tab typically carries more than this (`P/L`, `Days`,
`Band`); the extra columns are cross-checks or silently ignored, and the
table above is the contract.

**A header with no rows is an empty book.** A Legs table whose header
resolves and which has no data row (what `create_account` writes for a new
model account: the example header and nothing else) loads as a valid book
of 0 trades with **no warning at all** — in particular no
`sheet_column_absent`, which describes data that is blank, and there is no
data yet. Once the table has a row, an entirely blank `Opened`/`Open Price`
column warns as usual.

### Writing rows (commit)

Since 0.6.0 Wingspan *writes* the Legs table in exactly one place: the
Model tab's **Commit** (`commit_model`, `docs/IPC.md`) into a **model
account**'s own file, `<state_dir>/accounts/<slug>.csv`, which Wingspan
created. It never writes a Google Sheet, an imported CSV or `[trades]
csv_path`. The writer is the parser's inverse — the rows it writes read
back, through the rules above, as exactly the position committed — and
`wingspan_core::commit` proves it by parsing its own output before the app
writes a byte.

**The file is rewritten whole, preserving everything it does not change.**
Each record the parser reads is located by its byte offset; every record
the commit does not touch — the header, a title block above it, rows of
other trades, skipped rows, blank lines, columns Wingspan does not know,
the UTF-8 BOM, the quoting and the line endings — is copied byte for byte.
A modified record is re-serialised with standard CSV quoting (a field is
quoted only when it holds a `,`, `"`, CR or LF). New records are appended at
the end, with as many fields as the header record, in its column order, and
terminated with the file's own line ending (CRLF when the header line ends
in CRLF, else LF); a file whose last record has no line ending gets one
before the first appended record. Cells are written into the column the
parser reads — the first occurrence of a duplicated logical column. Cells
for columns the writer does not fill (`Leg`, `Mark`, `Structure`, `P/L`,
unknown ones) are empty on a new row.

A commit needs the header to carry `#`, `Trade`, `Side`, `Qty`, `Opened`,
`Open Price`, `Closed`, `Close Price`, `Fees`, `OCC Symbol` and `Key` (the
file `create_account` writes does); `Status` and `Expiry` are written when
present. A missing one refuses the commit — the writer never adds a column.

**An opening row** (one per contract left to open after the closes):

| column | written |
|---|---|
| `#` | the target trade's `#` (copied from its first row); for a new trade, the largest `#` in the file + 1 (1 in an empty file) |
| `Trade` | the trade's name — the existing trade's `Trade` cell as the parser read it, or the new trade's name |
| `Side` | `BUY` for a long (+) quantity, `SELL` for a short (−) one |
| `Qty` | the unsigned quantity |
| `Opened` | the valuation date, `YYYY-MM-DD` |
| `Open Price` | the fill price per contract, in the contract's own dollars (an XSP row's are XSP's) |
| `Closed`, `Close Price` | empty |
| `Status` | `Open` |
| `Fees` | the quantity × the account's per-contract fee for the row's underlying, to the cent |
| `Expiry` | the contract's expiry, `YYYY-MM-DD`; empty for shares and index units |
| `OCC Symbol` | the compact TOS code (`SPXW261218P6500`, `SPX270219P6625`, `XSP261218P650`, `AAPL270115C200`), or the bare symbol for units (`AAPL`, `SPX`, `XSP`) |
| `Key` | `<name> <open date>`, two pipes, then `YYYY-MM-DD HH:MM:SS` (below) |

The per-contract fee is the account's SPX fee for SPX/SPXW, its XSP fee for
XSP and its fee for other symbols for everything else. Shares pay the
account's **fee per share** instead (default $0, up to 4 decimals; each row's
total is rounded to the cent); index units pay nothing. Units close, split and
flip through zero by the same rules as contracts: oldest row first, and what is
left over opens a row on the other side.

**One underlying group per commit** (since 0.9.0). A commit whose legs span
groups is refused, as is one that would add a leg to a trade of another group
(`"Hedge" is an SPX trade; give the AAPL legs a new trade name`) — the file
would read back as two trades. SPX and XSP legs may share a trade. A split
trade (`Hedge (AAPL)`) is committed to under that name; its rows keep the
`Trade` cell the file already has.

**Closing a row.** An open row (a row the parser read with no `Closed`
date) closed completely keeps every cell except: `Closed` = the valuation
date, `Close Price` = the fill price, `Status` = `Closed` (when the column
exists), `Fees` = its old fees + `|qty| ×` the per-contract fee (nothing
for an expired contract, below), and `P/L`
emptied (when the column exists — the old figure no longer describes the
row; `Mark` is kept). Rows close oldest first: by `Opened`, then `Key`'s
instant, then position in the file.

**Splitting a row.** An open row of quantity *n* closed by *k* < *n*
becomes two records, in place, the closed one first:

- the **closed** part — every cell copied, then `Qty` = *k*, `Closed`,
  `Close Price`, `Status` as above, `P/L` emptied, and `Fees` = round(old
  fees × *k*/*n*, cents, halves away from zero) + *k* × the per-contract fee;
- the still-**open** remainder — every cell copied, then `Qty` = *n* − *k*,
  `P/L` emptied, and `Fees` = old fees − round(old fees × *k*/*n*).

Same `#`, `Trade`, `Side`, `Opened`, `Open Price` and `Key`, so both stay
in the trade, the cost basis is unchanged, and the trade's fee total is the
old one plus the closing fee exactly.

**Closing an expired contract** (since 0.6.1). A contract whose expiry is
before the valuation date is written only when the trader closes it
explicitly (Close + Commit) — never on its own, and never as an opening
row: a commit leaving any of its quantity to open is refused. Its rows are
closed (or split) exactly as above except that `Closed` = the contract's
**expiry date** (the day it settled, not the valuation date), `Close Price`
= the price given or the settlement value the book holds the leg at
(`docs/DOMAIN.md`), and **no closing fee** is added — `Fees` keeps the
row's own (a split's closed part takes its round(old fees × *k*/*n*) share
plus nothing). A contract expiring on the valuation date itself is not
expired and closes like any other. A row the expired close would hit whose
`Opened` is after the expiry is refused rather than written with `Closed`
before `Opened`.

**`Key`.** `<name> <open date>||<YYYY-MM-DD HH:MM:SS>`: field 0 names the
trade instance and field 2 dates the row's own event; field 1 is empty —
`Oct Strangle 2026-08-24||2026-08-24 10:12:35`, as `export-legs` writes it. A new trade's rows carry `<name>
<valuation date>`; a row added to an existing trade copies field 0 from the
trade's first row (no `Key` at all when that row has none, so the instance
grouping cannot change). Field 2 is the commit's instant on the `[trades]
timezone` clock (America/Chicago by default, like statement times),
`%Y-%m-%d %H:%M:%S`. Its date can differ from `Opened` around midnight —
`Opened` is the **valuation date** (New York's calendar, `docs/IPC.md`
"Valuation date") — which is harmless: the instant only orders events
within one date.

**The close instant, `Key` field 4** (since 0.7.0). When a commit closes a
row — whole, or the closed part of a split — for a contract that has **not**
expired, it writes the commit's instant into `Key` field 4: the `Key` is
padded to four fields with empty ones and the instant appended,
`Oct Strangle 2026-08-24||2026-08-24 10:12:35||2026-08-27 14:30:00`. A row
with no `Key` gets none (it keeps date-only semantics), the still-open
remainder of a split keeps its `Key` without field 4, and an expired close
writes no close instant (it is dated its expiry). A hand-edited `Key` that
already has five or more fields has field 4 replaced and the rest kept.
The instant is what lets time travel apply a close made *during* the day it
is looking at: a close with no instant is applied only from the next day.

**Committing while looking at the past** (since 0.7.0). While time
travelling, a commit is dated at the selected instant — `Opened`, `Closed`
and both `Key` instants come from it — and is **refused** (422
`invalid-commit`) when the file already holds any event after it: a row
`Opened` or `Closed` after that date, an open instant (field 2) or close
instant (field 4) on that date later than that time, or a `Closed` on that
date with no close instant — every pre-0.7 close and every expired close.
The guard reads the file exactly as the as-of book does, and the book
applies a date-only close only from the next day (the leg is shown open
all of its closing day), so such a close is "later" than any time that day
(named as `the end of YYYY-MM-DD, a close with no time of day`); a commit
that went ahead would work from a row the file has already closed. Writing an earlier
event behind a later one would rewrite history the file already records;
go to that time or later, or to Live, to commit. Live commits are never
refused for this.

**Numbers.** Prices are written as plain decimals with at least two
decimals and no trailing zeros past them (`12.35`, `4.90`, `0.05`,
`12.375`), never `$`, thousands separators or parentheses; fees always to
the cent; quantities as integers.

**Warnings.** Warnings are data with a severity and an anchor; malformed
input never panics.

| severity | code | when |
|---|---|---|
| `error` | `sheet_column_missing` | a required column (`Trade`, `Side`, `Qty`, `OCC Symbol`) is not in the header — the import is refused and no rows are read |
| `warn` | `sheet_column_absent` | an expected column (`Opened`, `Open Price`) is missing or entirely blank — the import is accepted, without cost basis or DIT |
| `warn` | `sheet_row_skipped` | one row could not be used: a blank required cell, `Qty: 0`, an unreadable side, an `OCC Symbol` that is neither a supported option symbol nor a bare product symbol, or a bare symbol with an `Expiry` or a fractional `Qty` |
| `info` | `trade_split_by_underlying` | one trade's rows span underlying groups; the legs outside the first row's group are shown as a trade of their own |
| `warn` | `sheet_leg_unpriced` | a leg with no `Open Price` — quantity only, zero cost basis |
| `warn` | `sheet_close_price_missing` | a row with `Closed` but no `Close Price` — the leg leaves the position and banks nothing |
| `warn` | `sheet_trade_instance_unverified` | a trade name repeated with neither `#` nor `Key` to separate the instances — every row sharing the name becomes one trade |
| `info` | `sheet_value_disagrees` | a cross-check column (`Expiry`, `Status`, a signed `Qty`) disagrees with what Wingspan derived; the derived value wins |
| `info` | `sheet_pnl_disagreement` | the sheet's own P&L differs from the identity by more than $0.01 |
| `info` | `sheet_duplicate_column` | the header names the same logical column twice; the first wins |
| `info` | `sheet_header_offset` | the header row was found below row 1 (a title block above it) |

## Folder layout (test-only)

Everything from here to the end of this document describes the
thinkorswim formats the shipped application **no longer reads**. The
parsers stay in `wingspan-core` as test-only code: they back the golden
tests in `crates/wingspan-core/tests/` and the `wingspan-cli export-legs`
fixture tool, which converts a TOS folder into a `legs.csv` the Legs path
can load, so the acceptance numbers in `docs/DOMAIN.md` are reproduced
twice by two independent routes. No user ever points the app at one of
these folders; there is no migration path and none is needed.

```
<root>/
├── Open Trades/<Name> <Month> <Day> <Year>
├── Closed Trades/<Name> <Month> <Day> <Year> Closed
└── Daily Trade Statement/YYYY-MM-DD-AccountStatement.csv
```

Discovery is case-insensitive, descends one directory level if the three
folders are not at the root (so pointing at the parent works), and the three
names are overridable in `[trades]` config. Dotfiles (`.DS_Store`) are skipped.

## Trade files (test-only)

One file per trade; one TOS order string per line; blank lines and lines
starting with `#` are ignored. Orders may appear **out of chronological
order** and carry **no dates** — the file name carries the trade's *open*
date (the user's designation; it may be a non-trading day, e.g. a Saturday
whose fills are the prior Friday). `Closed` files keep the *open* date in the
name; `closed_on` is derived from the last matched execution.

File-name grammar (parsed right-to-left): `<name…> <Month(full|abbrev)>
<d{1,2}> <yyyy> [Closed]` — everything before the date is the name, spaces
allowed (`Delta 1`).

### Order grammar

```
BUY +2 BUTTERFLY SPX 100 19 FEB 27 [AM] 7325/6975/6625 PUT @22.10 LMT FIXED
SELL -1 VERTICAL SPX 100 (Weeklys) 21 AUG 26 5875/5825 PUT @1.55 LMT
BUY +1 CALENDAR SPX 100 16 APR 27 [AM]/19 FEB 27 [AM] 8200 CALL @15.00 LMT
BUY +1 DIAGONAL SPX 100 19 MAR 27 [AM]/19 FEB 27 [AM] 8200/8250 CALL @-1.20 LMT
BUY +1 SPX 100 18 SEP 26 5050 PUT @4.90 LMT CANCEL AT 8/19/26 14:01:19 FIXED
SELL -1 STRANGLE SPX 100 16 OCT 26 [AM] 8200/7200 CALL/PUT @114.20 LMT
SELL -2 IRON CONDOR SPX 100 20 NOV 26 [AM] 8400/8500/7000/6900 CALL/PUT @22.20 LMT
```

- Side: `BUY|SELL` (order dialect) or `BOT|SOLD` (statement dialect).
- Quantity is **signed in the string**; `SELL` flips template signs **once**
  (no double negation), and the order quantity multiplies the template.
- Strategy word optional (single-leg orders have none). Known templates:
  `Single [+1]`, `VERTICAL [+1,−1]`, `CALENDAR [+1 far, −1 near]`,
  `DIAGONAL [+1 far/k1, −1 near/k2]`, `BUTTERFLY [+1,−2,+1]` (A/B/C strikes =
  +n/−2n/+n), `STRANGLE [+1 call, +1 put]` (`k_call/k_put CALL/PUT`),
  `IRON CONDOR [+1,−1,+1,−1]` over `k1/k2/k3/k4 CALL/PUT` — two verticals, each
  written long-strike-first like `VERTICAL`, so `SELL -1 IRON CONDOR …
  8400/8500/7000/6900 CALL/PUT` is short the 8400 call and 7000 put, long the
  8500 call and 6900 put. Ratio prefixes (`1/3/2 ~BUTTERFLY`) and `BACKRATIO`
  are documented extension rows. Unknown strategy →
  `ParseError{file,line,token}`.
- **First expiry ↔ first strike ↔ the bought leg** in every
  calendar/diagonal: `16 OCT 26/18 SEP 26 5450/5050 PUT` = buy OCT 5450P,
  sell SEP 5050P.
- `(Weeklys)` → root `SPXW`; `[AM]` after an expiry → AM settlement. The
  flag is per expiry and wins over the order's `(Weeklys)`, so a calendar or
  diagonal can cross the roots: `BUY +1 DIAGONAL SPX 100 (Weeklys) 30 JUN
  27/21 MAY 27 [AM] 8275/8350 CALL @67.80 LMT` is long the SPXW 30 JUN
  8275 call and short the SPX/AM 21 MAY 8350 call (the way TOS writes a
  diagonal between a weekly and a monthly; unverified against a real TOS
  paste).
- `XSP` (Mini-SPX) has one root, `XSP`, always PM: `XSP 100 (Weeklys) 18
  DEC 26 650 PUT` and `XSP 100 18 DEC 26 650 PUT` both read as root `XSP`,
  PM, with **no** `SettlementInferred` warning (there is nothing to infer),
  and `[AM]` on an XSP expiry is a parse error.
- Any other symbol (since 0.9.0): `BUY +1 AAPL 100 15 JAN 27 200 CALL`. A
  stock or ETF has one root, itself, always PM; `(Weeklys)` changes nothing
  and `[AM]` is a parse error. NDX and RUT read like SPX: `(Weeklys)` →
  `NDXP`/`RUTW` (PM), `[AM]` → `NDX`/`RUT`.
- `@price` may be negative (net-credit diagonals written as negative debit).
- Tolerant tail: order type (`LMT|MKT|WLKLMT|MOC`), an optional
  `CANCEL AT m/d/yy hh:mm:ss` clause (used as an execution **date hint**),
  `GTC|DAY`, `FIXED`, or a trailing exchange name (`CBOE`).
- Optional trailing `# …` comment: `# 2026-07-14` or `# ref=9000000000001` —
  an explicit matching hint, the user's escape hatch when two orders are
  otherwise indistinguishable.

### Writing orders (`tos_format`)

The Model tab's Orders block writes the same grammar, and is the one part of
it the shipped app uses. `tos_format::group` nets the modeled legs per
contract, then peels off named spreads in priority order — `IRON CONDOR`,
`BUTTERFLY`, `CONDOR`, `VERTICAL`, `CALENDAR`, `DIAGONAL`, `STRADDLE`,
`STRANGLE` — as many whole units at a time as every leg allows; whatever is
left is written as singles. It also tries `BUTTERFLY` and `CONDOR` before
`IRON CONDOR` (an iron condor can be cut out of the middle of a fly: a call
fly beside a put fly is also two iron condors) and keeps whichever way gives
fewer orders, the flies on a tie. An unbalanced shape is decomposed rather than
written as a ratio order (`+1/−3/+2` is a `BUTTERFLY` plus a `VERTICAL`;
`~BUTTERFLY` and `BACKRATIO` are never written). `tos_format::render`
writes each order:

```
SELL -2 IRON CONDOR SPX 100 20 NOV 26 [AM] 8400/8500/7000/6900 CALL/PUT @22.20 LMT
BUY +1 VERTICAL SPX 100 (Weeklys) 21 AUG 26 5875/5825 PUT @1.55 LMT
BUY +1 SPX 100 18 SEP 26 [AM] 5050 PUT @4.90 LMT
```

- The first strike is the nearer-the-money one — calls ascending, puts
  descending — and calendars/diagonals put the far expiry first, which is
  what TOS prints and makes `BUY` the debit form of every spread (long the
  nearer strike, the wings, the far expiry, the straddle).
- `SPX` and `SPXW` legs share an order only across expiry slots: a
  `CALENDAR` or `DIAGONAL` between a weekly and a monthly is one order,
  `(Weeklys)` written once and `[AM]` on the monthly's date alone (`BUY +1
  DIAGONAL SPX 100 (Weeklys) 30 JUN 27/21 MAY 27 [AM] 8275/8350 CALL`), but a
  one-expiry order has one date token and so one root — an `SPX` put beside
  an `SPXW` put of the same date stays two singles. `SPX` and `XSP` legs
  never share an order (legs are partitioned by underlying first). A root
  the grammar cannot spell (not the underlying's own AM root nor its weekly
  PM root) is written as singles and would not parse back to the same root.
- An order on a single-root product — XSP, a stock, an ETF — is written
  `XSP 100 (Weeklys) …` when any of its expiries
  is **not** a standard monthly (the third Friday of its month, or the
  Thursday before when that Friday is a market holiday, as on 18 JUN 26) and
  `XSP 100 …` when every one is (`BUY +10 XSP 100 18 DEC 26 650 PUT @4.10 LMT`) — how TOS labels
  Mini-SPX expirations. That is a display convention for the order string
  only: the parser reads both spellings as root `XSP`, PM, and settlement
  still never comes from the calendar. `[AM]` is never written for one;
  strikes keep their half points (`652.5`); a spread's price rounds to the
  cent as SPX's does, and a single leg's to the cent too (XSP's $0.01
  minimum increment), not to SPX's $0.05/$0.10 tick.
- `[AM]` is always written for an AM-settled expiry, so the parser never
  has to infer it (the hand-written example above it omits the flag); the
  day is not zero-padded (`5 MAR 27`); the tail is just `LMT`, with no TIF,
  `FIXED` or exchange.
- `@price` is the per-unit net mark as TOS writes it (side-relative, so a
  sold credit spread is positive and a diagonal bought for a credit
  negative), to the cent for spreads and on the SPX simple-order tick
  ($0.05 below $3.00, $0.10 above) for a single SPX, NDX or RUT leg — to the
  cent for a single XSP leg, and for a stock or ETF to the cent below $3.00
  and $0.05 above (some names trade in finer ticks; this one is always valid).

**Shares** (since 0.10.0) are an order of their own, `tos_format::render_stock`:

```
BUY +100 AAPL @343.50 LMT
SELL -100 AAPL @343.50 LMT
```

The price is the current level to the cent, and the `@… LMT` clause is left out
when there is none. The option legs beside them keep their own lines: Wingspan
writes no combined `COVERED` order. `tos_order::parse_stock` reads the line
back for the round-trip test; `parse` does not, so a stock line in a trade file
is still an error. **Index units have no order line** — nothing trades — and
the ticket says so instead. The stock line pastes into a real thinkorswim on
both sides (`BUY +100 AAPL …`, `SELL -100 AAPL …`; tried 2026-12-24). A share
class is written with a slash, `BRK/B`, in stock and option lines alike
(`tos_format::tos_symbol`): thinkorswim refuses the joined `BRKB`. Both
parsers read `BRK/B` back as `BRKB`.

`STRADDLE`, `STRANGLE`, `CONDOR` and `IRON CONDOR` — the **Documented**
rows of the strategy registry — are now exercised by the formatter's
round-trip tests (a property test over random leg bags included), which
prove the formatter and the parser agree with each other. They remain
unverified against a real TOS export: if thinkorswim ever prints one of
these spreads differently, the registry row and the formatter change
together. The XSP spellings are unverified against a real TOS paste in the
same way: the `XSP 100 (Weeklys)` / `XSP 100` choice by the third-Friday
rule, the `XSP` symbol token itself, the `.5` strikes (`652.5`) in an
order string (the Model tab's XSP chain lists whole-dollar strikes only, so
one comes only from a sheet leg that holds it). The price tick is Cboe's
listed one: an XSP single is written to the cent ($0.01 minimum increment
for every premium); a positive price never rounds to `0.00`, it becomes
`0.01`. The NDX and RUT spellings paste into a real thinkorswim (tried
2026-12-24). A share class is written `BRK/B`; that spelling is what
thinkorswim asks for, but the paste of a `BRK/B` line is itself untried.

## Account statements (test-only)

`Daily Trade Statement/YYYY-MM-DD-AccountStatement.csv`, exported per day an
option order filled. They are the **only** source of per-leg fill prices,
execution times, commissions/fees and end-of-day marks.

Parsing hazards (all real, all tested):

- UTF-8 BOM; CRLF line endings.
- Sections are identified by their **header names** (`Cash Balance`,
  `Account Order History`, `Account Trade History`, `Options`,
  `Account Summary`) — *not* by blank lines: there is a line containing a
  single space, and a stray `"Total Cash …"` row that moves between sections.
  Unrecognised sections are skipped with a `StatementSectionSkipped` warning.
- Numeric forms: Excel refs `="9000000000001"`, quoted thousands (`"1,234.56"`),
  parenthesised negatives `(123.45)`, `$` prefixes, leading-dot decimals
  (`.725`), `--` and `N/A` sentinels.
- Multi-row spreads: continuation rows have an empty `Exec Time`; a `RE #…`
  replace-order reference **shifts columns** in Order History continuation
  rows — parse defensively.
- `CANCELED` orders may have legs identical to filled ones — dropped.
- `TO OPEN`/`TO CLOSE` position effects come from Order History.
- The header line's date range **lies** (`since 8/27/26 through 8/27/26` in a
  file whose rows are all 8/28): `as_of` comes from row dates cross-checked
  with the file name; disagreement → `StatementDateDisagreement` warning.
- All statement times are **Central** (`America/Chicago`, configurable):
  `business day 19.08 CST`, `15:00:00` MOC fills.
- Trade files carry **fill** prices matching *Account Trade History*
  `Net Price`; *Order History* `PRICE` is the limit price and may differ.
- The `Options` position section is **account-level** (netted across trades):
  one trade can sell a contract another holds long (`TO CLOSE`, blended
  `Trade Price`). Reconciliation therefore compares **quantities only** and
  the blended price is ignored. Positions absent from every trade file (e.g.
  a box spread) are an *unassigned* warning, not an error.
- Everything that is not an option row (equities/ETF rebalances,
  futures/forex/crypto sections) is ignored.

## Contract identity

- OSI: root space-padded to 6 + `yymmdd` + `C|P` + strike×1000 zero-padded to
  8: `SPX   270219P07325000`.
- TOS statement code: `SPXW260821P5875`, `XSP261218P650`.
- **Settlement/root come from the OPRA code or the `(Weeklys)`/`[AM]`
  tokens — never from the calendar**: `SPXW260821P5875` expires on a third
  Friday yet is PM-settled/weekly. The root also names the underlying:
  `SPX` (AM) and `SPXW` (PM) are SPX, `XSP` (always PM, no `XSPW`) is XSP.
- Roots (since 0.9.0), `wingspan_core::contract`:

  | root | underlying | settlement |
  |---|---|---|
  | `SPX`, `NDX`, `RUT` | the same | AM |
  | `SPXW`, `NDXP`, `RUTW` | SPX, NDX, RUT | PM |
  | `XSP` | XSP | PM |
  | any other 1–6 letter root | the root itself | PM |
  | index and futures roots Wingspan cannot value (VIX, MES …) | — | refused, with the reason |

  A share class is its OCC root, without the dot: `BRK.B`, `BRK/B` and `BRKB`
  are all `BRKB`. A root ending in a digit (an adjusted contract, whose
  deliverable is not 100 shares) is refused.
- Expiry instants: AM → 09:30 ET, PM → 16:00 ET on the expiry date
  (`America/New_York`).
- This is shared by both paths: the Legs table's `OCC Symbol` column
  parses into the same `OptionContract`.

## Execution matching & quarantine (test-only)

Executions from all statements are indexed by `(strategy, canonical signed
legs, net price)` and claimed by trades (open first, then closed, ordered by
open date): explicit hint first, else nearest `|exec_date − opened_on|`
within ±7 days (`DateOutsideWindow` beyond). An order whose execution is
already claimed by another trade is **quarantined**
(`DuplicateExecutionClaim`) — excluded from legs, cash flow and
reconciliation, and surfaced in the UI with a fix hint (`# date` / `# ref=`
comments). An order with no execution at all is *unmatched*: dated
`opened_on`, zero fees, legs included, warning shown.
