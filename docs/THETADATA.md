# Theta Data integration

Wingspan can price your book against **Theta Data** — index and
stock prices, option quotes for SPX/SPXW, XSP and any optionable stock,
volume, open interest and, if you choose, Theta Data's own option greeks — and it is the source that turns on **time travel**: the
date/time bar can move to any past minute your subscription covers.

Theta Data is reached through the **Theta Terminal**, a Java program the
vendor ships that you run on this machine. It logs in to Theta Data with
your account and serves a plain HTTP API on `127.0.0.1`. Wingspan never sees
your Theta Data login: the terminal holds it. Wingspan has no credentials,
no token and no environment variable for this provider, and sends no auth
header — the only setting that points anywhere is the terminal's address.

Only the nineteen read endpoints listed under **Endpoints** are ever
requested. The client builds every URL from a closed list of paths; there is
no code that could ask the terminal for anything else — in particular never
`/v3/terminal/shutdown`, which would stop the terminal. A redirect is never
followed (its target would be the answering host's choice, not the list's),
and the requests never go through a system proxy (`http_proxy` and friends
are ignored for this provider — the terminal is on this machine).

It is **on by default and first in the default fallback chain**: spot is
`thetadata → schwab → tastytrade → yfinance → cache`, options are
`thetadata → schwab → tastytrade → yfinance → cache → statement`. If the
terminal is not running, Wingspan asks the next rung, and the status pill
says why (`thetadata is unreachable: Theta Terminal is not running at
http://127.0.0.1:25503/v3`).

## What you need

1. **A Theta Data subscription.** Wingspan is built for **Options Standard**
   (quotes, volume, open interest, first-order greeks, tick history from
   2016) plus **Indices Standard** (real-time SPX, history from 2022). For a
   stock's own price it also takes **Stocks Value** (15 minutes late) or
   **Stocks Standard** (real time); without one the stock's price comes from
   the next rung and its options still come from Theta Data. The matrix under **Subscriptions** says what each tier gives you.
2. **The Theta Terminal v3**, running, logged in. Wingspan needs v3: a v2
   terminal (port 25510, `/v2/...` paths) answers v3 requests with HTTP 410
   and Wingspan says `that is a v2 Theta Terminal; Wingspan needs v3`.
3. **Java**, for the terminal (the vendor's requirement, not Wingspan's).

Start the terminal and leave it running while you use Wingspan. Check it
with:

```sh
curl http://127.0.0.1:25503/v3/terminal/mdds/status
# CONNECTED
```

then run `wingspan-cli thetadata-check` (below) once, to see every endpoint
Wingspan uses answer.

## Configuration

Three settings, in Settings → Market data → Theta Data, or in
`wingspan.toml`:

```toml
[thetadata]
enabled = true                               # default
base_url = "http://127.0.0.1:25503/v3"       # default
greeks = "computed"                          # default; or "thetadata"
```

| key | default | meaning |
|---|---|---|
| `enabled` | `true` | `false` removes Theta Data from both ladders and from time travel; the status pill says `disabled by [thetadata] enabled = false` if a ladder still names it. |
| `base_url` | `http://127.0.0.1:25503/v3` | The terminal's address. `/v3` is optional (`http://127.0.0.1:25503` means the same). Any other path, a query string, a fragment or a user name/password is refused when you save. `https://` and a non-local host are allowed (e.g. a terminal on another machine on your LAN). |
| `greeks` | `"computed"` | `"computed"`: every greek is Wingspan's own, as before. `"thetadata"`: displayed greeks come from Theta Data where it provides them (see **Displayed greeks**). |

Environment overrides work as for every section:
`WINGSPAN_THETADATA__ENABLED=false`, `WINGSPAN_THETADATA__BASE_URL=…`,
`WINGSPAN_THETADATA__GREEKS=thetadata`.

The base URL is not a secret; it appears in Settings, in Diagnostics, in
`config.json` and in log lines.

**One spelling of the host.** The terminal remembers whether it was first
asked at `127.0.0.1` or at `localhost` and refuses the other spelling (its
error 476) until it restarts. Pick one, put it in `base_url`, and use the
same spelling in any `curl` you run. Wingspan never rewrites the host.

**Your own ladder.** If your `wingspan.toml` already lists
`spot_sources`/`option_sources` (an older install, or one you edited), it
keeps them — live prices then never come from Theta Data (it is still the
time-travel source whenever it is enabled). Diagnostics (its `ladder` row),
`wingspan-cli doctor` and the resolved config's `provider_notes` (Data
health) say so with the exact lines to paste — your own list with
`"thetadata"` put first:

```
[thetadata] is enabled, but [market] spot_sources and option_sources in wingspan.toml do not name it, so live prices never come from Theta Data (it is still the time-travel source). To use it first, set: spot_sources = ["thetadata", "schwab", "yfinance", "cache"]; option_sources = ["thetadata", "schwab", "yfinance", "cache", "statement"]
```

## Endpoints

Every request is a `GET` under the base URL with `format=json` added (the
terminal defaults to CSV). Times are **America/New_York**, dates `YYYYMMDD`.

| purpose | endpoint | query | min tier |
|---|---|---|---|
| terminal health | `/terminal/mdds/status` | — | free |
| SPX now | `/index/snapshot/price` | `symbol=SPX` | Indices Standard (Value has no price snapshot: refused, so spot comes from the next rung) |
| SPX's open, high and low today (the Model tab's row) | `/index/snapshot/ohlc` | `symbol=SPX` | Indices Standard |
| SPX close of a day (day change, PM settlement) | `/index/history/eod` | `symbol=SPX&start_date=D&end_date=D` | free |
| SPX at a past minute | `/index/at_time/price` | `symbol=SPX&start_date=D&end_date=D&time_of_day=HH:MM:SS.000` | Indices Value |
| expirations | `/option/list/expirations` | `symbol=SPX`, `symbol=SPXW` | free |
| what was listed on a past day | `/option/list/contracts/quote` | `symbol=SPX,SPXW&date=D` | Options Value |
| bid/ask, whole expiry | `/option/snapshot/quote` | `symbol=SPXW&expiration=E` | Options Value |
| volume (chain) | `/option/snapshot/ohlc` | `symbol=SPXW&expiration=E` | Options Value |
| open interest (chain) | `/option/snapshot/open_interest` | `symbol=SPXW&expiration=E` | Options Value |
| delta, theta, vega | `/option/snapshot/greeks/first_order` | `symbol=SPXW&expiration=E` | Options Standard |
| + gamma | `/option/snapshot/greeks/all` | `symbol=SPXW&expiration=E` | Options Pro |
| bid/ask at a past minute | `/option/at_time/quote` | `symbol=SPXW&expiration=E&start_date=D&end_date=D&time_of_day=HH:MM:00.000` | Options Value |
| greeks at a past minute | `/option/history/greeks/first_order` | `symbol=SPXW&expiration=E&date=D&interval=1m&start_time=HH:MM:00.000&end_time=HH:MM:00.000` | Options Standard |
| + gamma at a past minute | `/option/history/greeks/all` | as above | Options Pro |
| a stock now: bid/ask | `/stock/snapshot/quote` | `symbol=AAPL&venue=nqb`, or `venue=utp_cta` | Stocks Standard (`nqb`, real time); Stocks Value (`utp_cta`, 15 minutes late) |
| a stock now: last trade | `/stock/snapshot/ohlc` | as above | as above |
| a stock at a past minute | `/stock/at_time/quote` | `symbol=AAPL&venue=utp_cta&start_date=D&end_date=D&time_of_day=HH:MM:00.000` | Stocks Value |
| a stock's close of a day | `/stock/history/eod` | `symbol=AAPL&start_date=D&end_date=D` | free |

The rows above the stock ones show SPX; the same requests are made with
`symbol=XSP` for XSP, with another index's symbol, or, on the option
endpoints, with a stock's symbol as the root. Wingspan asks only about the
symbols it was asked about: a stock's screen puts no SPX request on the wire.

How the answers map onto Wingspan:

- **Spot**: `price` → last; the row's `timestamp` → `as_of`; change = last −
  the previous trading day's EOD `close` (no change shown if that is
  missing). A price of 0 is "no value".
- **Day range** (open, high, low; since 0.10.0): the index row above, asked at
  most once per refresh interval and only while the Model tab is shown. A
  stock's comes with the `ohlc` row its price already needed, so it costs no
  request. A refusal, no data, or a row that is still yesterday's while the
  market is open shows dashes: it is never a warning and never changes the
  provider's status. Not shown under time travel.
- **IV 30d** (since 0.10.0) is Wingspan's own solve, from `/option/snapshot/quote`
  of the one or two expirations around 30 days (under time travel,
  `/option/at_time/quote`), at most once per refresh interval. No greeks are
  requested for it. No answer is a dash; a live request that fails outright
  shows in the options status until the next one succeeds, as a chain's does.
- **Quotes**: one whole-expiry request per `(root, expiry)` your book holds,
  never one per contract (live, a whole expiry answers in a tenth of a
  second; **Time travel** does the opposite, for the reason given there).
  SPX (AM monthly) and SPXW (PM) are separate roots.
  `bid`/`ask` → bid/ask; `0 × 0` → no quote; mark = mid (Wingspan's usual
  rule). The row's `timestamp` is the quote's `as_of`, so a weekend snapshot
  honestly shows Friday's last quote.
- **A stock's price** is the mid of its quote when that quote was made inside
  the regular session and is at most 1 % wide; else the day's last trade;
  else the mid of whatever quote there is. (Outside the session a stock's
  quote can be absurdly wide.) A share class goes out as `BRK.B`; its option
  root is `BRKB`.
- **Real time or delayed.** `venue=nqb` is asked first. If the subscription
  refuses it, `venue=utp_cta` is asked, and once that has answered it is
  asked first until restart. A real Stocks Value terminal refuses `nqb` with
  HTTP 400 and `Real time data unavailable with current stock subscription`
  (seen 2026-12-22), not the 403 of other tier refusals; both count. The price is then marked `AAPL price is 15
  minutes delayed (your Theta Data stock plan)`. The same sentence appears
  when the newest row is 14 or more minutes old while the market is open,
  whichever venue it came from.
- **XSP** is asked for on its own: root `XSP` for quotes, expirations, chain
  and greeks. When the XSP request fails or lacks a contract, that contract
  is priced off SPXW (`XSP(K) ≡ SPXW(10K) × 0.1`) and the app says so; a
  failed XSP request never costs the SPX ones beside it.
- **Expirations**: SPX → monthly (AM); SPXW on a Friday → weekly; SPXW
  Monday–Thursday → daily. XSP and stocks have one PM root, so each date is
  listed once: the third Friday → monthly, any other Friday (or the Thursday
  before a Friday holiday) → weekly, the rest → daily. Expired ones are dropped.
- **Chain (Model tab)**: the whole expiry in one request, so the Near / All
  switch costs nothing extra; volume from `ohlc` (and `last` = the last trade
  when there was one), open interest from `open_interest` (yesterday's,
  reported ~06:30 ET, fetched once a day). Either failing leaves those
  columns blank; it never fails the chain.
- **IV**: Wingspan still solves its own implied vol from the bid/ask. Theta
  Data's `implied_vol` is only used to judge whether a greeks row is usable
  and is printed by `thetadata-check`; it is not fed to the solver, so the
  risk graph is identical whichever greeks setting you choose.

At most **4 requests** are in flight at once (Options Standard's
account-wide limit); the terminal queues more and answers 429 if its queue
overflows. Snapshots time out after 10 s, history requests after 60 s,
connecting after 2 s. 429 and 571 (terminal starting) are retried up to 3
times with 0.5 s → 4 s backoff (or the `Retry-After` the terminal sends);
nothing else is retried.

## Units

Theta Data's greeks are Black–Scholes on its own SOFR rate, no dividend,
solved from the option's own mid. Converted to Wingspan's units, per
contract:

| greek | Theta Data | Wingspan | conversion |
|---|---|---|---|
| delta | per $1 of the underlying | per point of the underlying | none |
| gamma (Pro) | per $1 | per point of the underlying | none |
| theta | per calendar day *(inferred, not stated)* | one calendar day's decay | none |
| vega | per 1.00 of vol ("divide by 100") | per vol point | ÷ 100 |

A greeks row is **ignored** (and that contract's greeks are Wingspan's) when
its `implied_vol` is missing or ≤ 0, any value is not a finite number, or
`|iv_error| ≥ 0.1` (a failed solve reports `iv_error` 100).

`thetadata-check` prints Theta Data's and Wingspan's greeks side by side for
an at-the-money call and put, so you can see the units agree: ratios near 1
are right; a vega ratio near 100 or 0.01, or a theta ratio near 365, means a
unit is wrong (please report it).

## Displayed greeks

With `greeks = "thetadata"`, these numbers use Theta Data's greeks where it
has them:

- each leg's greeks and each trade's Δ Γ Θ V (Positions table);
- the portfolio totals and **weighted vega** (each leg's Theta Data vega
  times the same term-structure weight as before);
- the Model tab's chain columns;
- the Model ticket's Model / Position / Total greeks rows.

The rule is **per greek, per contract**: a greek Theta Data provides is
Theta Data's; one it does not — gamma on Options Standard, anything on a
contract it has no usable row for — is Wingspan's. A small chip says which:
`Greeks: Theta Data`, `Greeks: Theta Data (gamma computed)`, `Greeks: partly
Theta Data`, or `Greeks: computed`, with a tooltip per greek.

Always Wingspan's own, whatever the setting:

- the **risk graph**, its T+n lines, the T+0 greek strip under it, and
  what-ifs — these reprice a model at other spots, dates and vols, which no
  provider can do. (So in `thetadata` mode the ticket's Total can differ a
  little from the T+0 strip at today's spot. That is expected.)
- greeks when the quotes came from another rung (Schwab, tastytrade, …):
  Theta Data greeks are only used when Theta Data also supplied the quotes.
- expired and settled legs, and legs at expiry.

**XSP** legs with quotes of their own use the XSP contract's Theta Data greeks,
converted to SPX points (delta × 0.1, gamma × 0.01, theta and vega as they
are); one priced off SPXW uses the SPXW contract's × 0.1.

**Outside the regular session, prefer `computed`.** After the close Theta
Data keeps serving greeks, but it solves them from the options' last quotes
(SPX options quote until 17:00 New York) against the index's last print
(about 16:04), so they drift from the market by however far the futures
moved in between: on 2026-12-14 at 19:56 an at-the-money call read 0.515
from Theta Data and 0.561 from Wingspan, which takes the forward from the
option prices themselves. During the session the index print is current and
the two agree: on 2026-12-15 at 09:41 an at-the-money call and put read
within 0.3 % of each other on delta, 1 % on theta and 2 % on vega. Rows
Theta Data could not solve are computed, and the chip says so.

## Subscriptions

| tier | what Wingspan gets |
|---|---|
| **Options Value** | quotes, volume, OI, time travel from 2020-01-01 (1-minute). No greeks: every greek is computed, Settings says why. 2 requests at once account-wide. |
| **Options Standard** *(designed for)* | + delta, theta, vega from Theta Data (gamma computed); tick history from 2016-01-01. 4 at once. |
| **Options Pro** | + gamma from Theta Data; history from 2012-06-01. 8 at once (Wingspan still uses 4). |
| **Indices Value** | **no live SPX from Theta Data** and no day range: Value has the at-time/history price but not the price snapshot (the vendor's access table; `/index/snapshot/price` needs Standard), so every refresh's spot is refused and comes from the next rung (Schwab, …), as with no Indices at all. Time travel still has SPX: 1-minute history from 2023-01-01. |
| **Indices Standard** *(designed for)* | real-time SPX and its day range; history from 2022-01-01. |
| **Indices Pro** | history from 2017-01-01. |
| **no Indices** | spot comes from the next rung (Schwab, …); options still come from Theta Data. Each refresh spends one request finding that out. |
| **Stocks Value** | a stock's price, 15 minutes late and marked so; its history from 2021-01-01. |
| **Stocks Standard**, **Pro** | a stock's price in real time; longer history. |
| **no Stocks** | a stock's price comes from the next rung; its options still come from Theta Data. |

Greeks are discovered, not configured: Wingspan asks `greeks/all` first;
when the terminal refuses it (not in your subscription) it remembers Options
Standard and asks `greeks/first_order` from then on; refused there too and
it stops asking for greeks entirely until restart. A greeks failure never
fails the quotes.

**A refusal is HTTP 403.** The vendor's documentation gives 471 for "not in
your subscription"; a real v3 terminal answers 403 with a sentence
(`Requesting an option endpoint requiring a professional subscription, but
you only have a STANDARD subscription. …`), for an endpoint above your tier
and for an option date before your tier's first one alike. Wingspan takes
both statuses to mean the same thing. (0.8.0 only knew 471, so on a real
terminal its `greeks = "thetadata"` never got any greeks; fixed in 0.8.1.)

**The terminal logs every refusal** (`WARN: Got PERMISSION_DENIED error:
Requesting an option endpoint requiring a professional subscription, …`).
On Options Standard, expect these lines and nothing more:

- one each time Wingspan starts, or its Theta Data settings change, with
  `greeks = "thetadata"` — the single `greeks/all` request that finds out
  whether gamma is yours (the API has no "what is my subscription"
  endpoint; asking is the only way to know). Every later request goes to
  `greeks/first_order`;
- one per **Run checks** in Diagnostics (the same question, asked fresh);
- three per `wingspan-cli thetadata-check` run: checks 10, 19 and 27 ask
  for something Standard does not have on purpose, to record the answer. The
  stock checks (33 to 36) add one for each your Stocks plan does not cover;
- when a stock is on screen: one pair of `/stock/snapshot` requests per start
  on Stocks Value (the `nqb` venue), or, with no Stocks plan, both venues'
  pairs on every refresh.

They are the question being answered, not a fault, and a refused request
costs nothing. Time travel does not add to them: once the tier is known it
asks `first_order` only, and if you travel before any live greeks were
fetched, one refused request settles it for every step after.

## Time travel

Theta Data is Wingspan's history source, so with it enabled the date/time
bar is live. Moving to a past instant T:

- the instant is floored to the minute (the vendor warns sub-minute
  `time_of_day` requests are slow); the request asks "the last quote at or
  before T" for each contract the book held then;
- every answer is stamped `as_of = T` — a quote from 11:59:58 asked for
  12:00 is shown as 12:00;
- what was listed is asked per day (`list/contracts/quote`), so the chain at
  T shows that day's expirations;
- a request for exactly **09:30** is read at **09:31**, spot and options
  alike. At the bell itself the index has not printed (the terminal answers
  "no data") and an option's last quote is the overnight session's, stamped
  09:25 — so 09:30 would pair a later index with quotes from before the
  open. The answer is still shown as 09:30;
- **the book's legs are asked for one contract at a time** (`strike`,
  `right`), the opposite of live. At a past minute a real terminal takes
  4–9 s for a whole expiry however few of its contracts are wanted (today's
  session: a tenth of a second), but ~50 ms for one contract's quote and
  ~0.7 s for its greeks. Until 0.8.2 Wingspan asked for whole expiries, and
  a two-trade book in five expiries took 12 s a step; it is now a few dozen
  quick requests, four at a time. A group of more than 40 contracts in one
  expiry is still one whole-expiry request (more than 6 for the greeks,
  whose single-contract request is slower), and so is one whose whole
  expiry is already cached. The at-the-money strikes a stock or XSP expiry is
  asked for on top of its legs, for the forward, are quoted without greeks
  and do not count towards those 6;
- **a chain (Model tab) at a past instant is the whole expiry**, so opening
  one waits those 4–9 s the first time; coming back to it is instant (the
  cache below), and so are the book's legs in that expiry;
- **a stock** at a past minute is the mid of its last quote at or before T
  (`utp_cta`); at or after the close it is that day's EOD `close`. It needs
  Stocks Value or better, and says so when refused;
- **XSP** legs are asked for as XSP, with the SPXW contract standing in for
  one that has no quote then;
- a leg that expired before T settles at that day's EOD `close` (PM) — note
  this is Theta Data's "closing traded price", not necessarily the official
  Cboe settlement;
- a date before your subscription's first date (table above), a weekend or
  a holiday says `thetadata: no historical data: …` with the New York time
  it asked for, and the bar stays where it was;
- answers are cached (at most 4,096 entries and 60,000 rows in all — an
  entry is one contract's answer or a whole expiry, and for whole expiries
  the row bound is the one that bites, keeping the cache to a few tens of
  MB; least recently used out), so moving
  back and forth over recent steps is cheap; only a minute that has ended is cached, and errors and
  empty answers never are (nor today's contract list);
- "Data from the previous day isn't available from 00:00 ET to 01:45 ET"
  (vendor), so very early in the morning yesterday may say no data.

## Errors, and what each one means

The terminal answers errors with an HTTP status and a short text body.
Wingspan turns each into one sentence (`thetadata returned HTTP {status}:
…`) on the status pill, in Settings and in Diagnostics:

| what you see | cause | what to do |
|---|---|---|
| `Theta Terminal is not running at {url}` | nothing listening | start the terminal, or fix `base_url` |
| `the Theta Terminal does not know {path} — update the Theta Terminal` (404) | an old terminal | update it |
| `that is a v2 Theta Terminal; Wingspan needs v3` (410) | v2 terminal | install v3 |
| `your Theta Data subscription does not include …` (403; 471 in the vendor's documentation) | tier | see **Subscriptions** |
| *(no message)* (472) | no data for that request | normal: Wingspan treats it as "nothing there" |
| `the Theta Terminal refused the request's parameters: …` (473), `could not parse the request` (475) | a bug in Wingspan | please report it with `thetadata-check` output |
| `Theta Terminal has lost its connection to Theta Data` (474) | the terminal's upstream link | wait, or restart the terminal |
| `… switch between 127.0.0.1 and localhost …` (476) | two host spellings | one spelling everywhere, restart the terminal |
| `more than one Theta Terminal is running with your login — close the others` (478) | two terminals | close one |
| `the Theta Terminal is still starting up — try again in a minute` (571) | starting | wait |
| `the Theta Terminal hit an internal error: …` (572), `general error` (470) | vendor side | retry later |
| `thetadata rate-limited us; gave up after 4 attempt(s)` (429) | queue overflow | transient |
| `expected JSON from …` | something else answered at that address | fix `base_url` |
| `… answered with a redirect, which Wingspan does not follow …` (3xx) | something else answered at that address | fix `base_url` |

Diagnostics' **terminal** row (Run checks) reads the MDDS status:
`CONNECTED` is fine; `UNVERIFIED` means the terminal's login was refused or
another terminal took the session — restart it; `DISCONNECTED`/`ERROR` mean
it has lost Theta Data. These are warnings, not failures: running without
the terminal is a valid setup.

## Health

| state | when |
|---|---|
| ready | the last spot and option requests answered |
| degraded | an endpoint failed (the sentence above), a stock's price is the 15-minute delayed one, or — in `thetadata` greeks mode — greeks could not be had (`greeks are computed by Wingspan: …`) |
| unavailable | the terminal does not answer at all |

On Options Standard the expected refusal of `greeks/all` is **not** a
degradation; Settings just says `delta, theta and vega from Theta Data; gamma
computed by Wingspan (Options Standard)`.

The Settings card's status line is what the running client last learnt — it
does no I/O of its own, so it is as fresh as the last refresh:

| line | when |
|---|---|
| `not asked yet — the next refresh asks it` | nothing asked since the app started |
| `answering — last answer at HH:MM:SS New York time` | the last request answered |
| the error sentence (table above) | the last spot or option request failed; shown in the warning colour when the terminal could not be reached |

In `thetadata` greeks mode a second line says where greeks come from:
`delta, gamma, theta and vega from Theta Data (Options Pro)`, `delta, theta
and vega from Theta Data; gamma computed by Wingspan (Options Standard)`,
`not asked yet`, or the greeks error followed by `— every greek is computed
by Wingspan`.

## `wingspan-cli thetadata-check`

A self-test against your real terminal, for the first run and for bug
reports. It asks every endpoint above at least once — with both option roots
(`SPXW`, and `SPX` for the AM monthlies), the 09:30 open, today's session, a
date before the subscription's first one, one contract alone at a past
minute (for its timing), XSP on its own and a stock (AAPL) — and prints, per request, the
outcome (`PASS`/`FAIL`/`SKIP`), HTTP status, time, row count, the exact path
and query sent, what the rows look like (contracts and data rows per
contract, how many quotes were `0 × 0`, the index print and its stamp), the
terminal's own words on any non-2xx answer (`terminal said: HTTP 403,
application/json: …` — status, content type and up to 200 characters of body),
and one parsed sample row (cut at 1,500 characters, enough for a whole
`greeks/all` row); then the units cross-check table; then a result line. It
prints no secrets (there are none to print), so the output is safe to paste.

```sh
wingspan-cli thetadata-check                       # uses [thetadata] base_url
wingspan-cli thetadata-check --base-url http://127.0.0.1:25503
wingspan-cli thetadata-check --json > check.json
```

| exit | meaning |
|---|---|
| 0 | every required check passed (optional ones — volume, open interest, `greeks/all` — may fail) |
| 1 | a required check failed or was skipped |
| 2 | the base URL is not usable (nothing was asked), or a usage error |

It runs even with `[thetadata] enabled = false` (it says so under the
header). It never changes what the running app knows — it is a separate
process with its own client — and it asks for greeks whatever `greeks` is set
to.

**Which day it asks about.** The session is the date of the terminal's latest
SPX print (the live index snapshot) — on a weekend or before the open that is
the last session the terminal has — or today's New York date when the index
cannot be read. From it: `P` = the trading day before; `E` = the first SPXW
expiration at least 7 days after the session (from the live list); `E'` = the
first SPXW expiration at least 7 days after `P` among the contracts listed on
`P`. The header's time is when the check ran.

The checks, in order (required unless marked optional):

| # | name | endpoint |
|---|---|---|
| 1 | `terminal status` (passes only on `CONNECTED`) | `/terminal/mdds/status` |
| 2 | `SPX live price` | `/index/snapshot/price` |
| 3 | `SPX close on P` | `/index/history/eod` |
| 4–5 | `SPX expirations`, `SPXW expirations` | `/option/list/expirations` |
| 6 | `option quotes, SPXW E` | `/option/snapshot/quote` |
| 7 | `option volume, SPXW E` *(optional)* | `/option/snapshot/ohlc` |
| 8 | `open interest, SPXW E` *(optional)* | `/option/snapshot/open_interest` |
| 9 | `greeks first order, SPXW E` | `/option/snapshot/greeks/first_order` |
| 10 | `greeks all (Options Pro), SPXW E` *(optional)* | `/option/snapshot/greeks/all` |
| 11–13 | `SPX at 10:00 / 12:00 / 16:00 on P` | `/index/at_time/price` |
| 14 | `contracts listed on P` | `/option/list/contracts/quote` (`symbol=SPX,SPXW`; on a 473/475 it asks `SPXW` alone and says so) |
| 15–17 | `option quotes at 10:00 / 12:00 / 16:00 on P, SPXW E'` | `/option/at_time/quote` |
| 18 | `historical greeks at 12:00 on P, SPXW E'` | `/option/history/greeks/first_order` |
| 19 | `historical greeks all (Options Pro) at 12:00 on P, SPXW E'` *(optional)* | `/option/history/greeks/all` |
| 20 | `option quotes, SPX M (AM monthly)` *(optional)* — `M` the first SPX expiration a week out | `/option/snapshot/quote` |
| 21 | `option quotes at 12:00 on P, SPX M' (AM monthly)` *(optional)* | `/option/at_time/quote` |
| 22 | `SPX at 09:30:00 on P (the open, recorded)` *(optional)* | `/index/at_time/price` |
| 23 | `option quotes at 09:30:00 on P (the open), SPXW E'` *(optional)* | `/option/at_time/quote` |
| 24 | `SPX at HH:MM on today (today's session)` *(optional; skipped with no session today or before 09:31)* — the last whole minute before now, at most the close | `/index/at_time/price` |
| 25 | `option quotes at HH:MM on today (today's session), SPXW E` *(optional; as 24)* | `/option/at_time/quote` |
| 26 | `SPX at 12:00 on 2016-12-30, before Indices Pro's first date (recorded)` *(optional)* | `/index/at_time/price` |
| 27 | `option quotes at 12:00 on 2015-12-31, before Options Standard's first date, SPXW 2016-01-08 (recorded)` *(optional)* | `/option/at_time/quote` |
| 28 | `one contract's quote at 12:00 on P (timing), SPXW E' K call` *(optional)* — `K` the 25-point strike nearest SPX | `/option/at_time/quote` with `strike`, `right` |
| 29 | `one contract's historical greeks at 12:00 on P (timing), SPXW E' K call` *(optional)* | `/option/history/greeks/first_order` with `strike`, `right` |
| 30 | `XSP live price` *(optional)* | `/index/snapshot/price` |
| 31 | `XSP expirations` *(optional)* | `/option/list/expirations` |
| 32 | `option quotes, XSP X` *(optional)* — `X` the first XSP expiration a week out | `/option/snapshot/quote` |
| 33 | `AAPL quote, venue nqb, real time (recorded)` *(optional)* | `/stock/snapshot/quote` |
| 34 | `AAPL quote, venue utp_cta, delayed (recorded)` *(optional)* | `/stock/snapshot/quote` |
| 35 | `AAPL close on P` *(optional)* | `/stock/history/eod` |
| 36 | `AAPL quote at 12:00 on P` *(optional)* | `/stock/at_time/quote` |
| 37 | `option quotes, AAPL M` *(optional)* — `M` as in check 20 | `/option/snapshot/quote` |
| 38 | `AAPL last trade, venue utp_cta` *(optional)* — the price Wingspan uses when the quote is unusable | `/stock/snapshot/ohlc` |
| 39 | `SPX day range` *(optional)* | `/index/snapshot/ohlc` |
| 40 | `XSP day range` *(optional)* | `/index/snapshot/ohlc` |

A 2xx with at least one row passes; a 472 or an empty answer fails with `no
data for this request`. The five *recorded* checks (22, 26, 27, 33, 34) pass on any
HTTP answer — what the terminal says at the bell, about a date before
your subscription, and about each stock venue (with the age of the row) is the point, and it is printed. Checks 28 and 29 are
about their elapsed time: set against the whole expiry of checks 16 and 18,
they are the measurement behind time travel asking for a book's contracts
one at a time (49 ms and 665 ms against 3.8 s and 3.9 s on the run that
decided it); if your terminal's ratio is very different, say so. A check whose input is missing (no SPXW expiration
listed, no contract list for `P`) is `SKIP` with the reason; if the status
endpoint gets no HTTP answer at all, every other check is skipped with `the
terminal did not answer`.

The cross-check takes the call and the put at the strike nearest SPX on `E`
that both have a two-sided quote and a greeks row (from check 10 if it
passed, else check 9), prices them with Wingspan's own model from those two
quotes alone (spot = check 2, else the greeks rows' `underlying_price`), and
prints both. What it printed against the fake terminal (Options Standard,
abridged):

```
Theta Data self-check against http://127.0.0.1:33341/v3 at 2026-12-14 20:08 New York time
No secrets below; safe to paste.

PASS  200      5 ms       1 row   terminal status — CONNECTED
      GET /terminal/mdds/status
PASS  200      3 ms       1 row   SPX live price
      GET /index/snapshot/price?symbol=SPX&format=json
      the row says price 7698.08 stamped 2026-12-14 16:00:00
      sample: {"ext":0,"price":7698.08,"symbol":"SPX","timestamp":"2026-12-14T16:00:00.000"}
…
FAIL  403      2 ms       0 rows  greeks all (Options Pro), SPXW 2026-12-21
      GET /option/snapshot/greeks/all?symbol=SPXW&expiration=20261221&format=json
      thetadata returned HTTP 403: your Theta Data subscription does not include gamma and the other second-order greeks (Options Pro)
      terminal said: HTTP 403, application/json: Requesting an option endpoint requiring a professional subscription, but you only have a STANDARD subscription. Please consider upgrading! ( https://www.thetadata.net/subscribe )
…
PASS  472      2 ms       0 rows  SPX at 09:30:00 on 2026-12-11 (the open, recorded)
      GET /index/at_time/price?symbol=SPX&start_date=20261211&end_date=20261211&time_of_day=09:30:00.000&format=json
      recorded: thetadata answered HTTP 472 with no rows: no data for this request
      terminal said: HTTP 472, text/plain: NO_DATA
PASS  200     57 ms     372 rows  option quotes at 09:30:00 on 2026-12-11 (the open), SPXW 2026-12-18
      GET /option/at_time/quote?symbol=SPXW&expiration=20261218&start_date=20261211&end_date=20261211&time_of_day=09:30:00.000&format=json
      372 contracts, 1 data row each; 0 quoted 0 x 0
      sample: {"contract":{"expiration":"2026-12-18","right":"CALL","strike":5850.0,"symbol":"SPXW"},"data":[{"ask":1942.65,"ask_condition":50,"ask_exchange":5,"ask_size":10,"bid":1927.15,"bid_condition":50,"bid_exchange":5,"bid_s…
…
PASS  403      1 ms       0 rows  option quotes at 12:00 on 2015-12-31, before Options Standard's first date, SPXW 2016-01-08 (recorded)
      GET /option/at_time/quote?symbol=SPXW&expiration=20160108&start_date=20151231&end_date=20151231&time_of_day=12:00:00.000&format=json
      recorded: thetadata returned HTTP 403: your Theta Data subscription does not include historical option quotes (Options Value or better)
      terminal said: HTTP 403, application/json: Requesting options history requiring a PROFESSIONAL subscription, but you only have a STANDARD subscription ( https://thetadata.net/docs/Articles/Getting-Started/Subscriptions.html#options-data ). Ple…
PASS  200      3 ms       1 row   one contract's quote at 12:00 on 2026-12-11 (timing), SPXW 2026-12-18 7700 call
      GET /option/at_time/quote?symbol=SPXW&expiration=20261218&start_date=20261211&end_date=20261211&time_of_day=12:00:00.000&strike=7700.000&right=call&format=json
PASS  200      3 ms       1 row   one contract's historical greeks at 12:00 on 2026-12-11 (timing), SPXW 2026-12-18 7700 call
      GET /option/history/greeks/first_order?symbol=SPXW&expiration=20261218&strike=7700.000&right=call&date=20261211&interval=1m&start_time=12:00:00.000&end_time=12:00:00.000&format=json

Greeks unit cross-check (Wingspan units: per index point, per calendar day, per vol point)
  contract              greek   Theta Data raw   Theta Data   Wingspan    ratio
  SPXW261221C7700       delta           0.5094       0.5094     0.5094    1.000
  SPXW261221C7700       gamma                —            —     0.0020        —
  SPXW261221C7700       theta          -5.8656      -5.8656    -6.0802    0.965
  SPXW261221C7700       vega          425.0628       4.2506     4.2508    1.000
  …
A ratio near 100 or 0.01 on vega, or near 365 on theta, means a unit is wrong.

Result: PASS — 15 of 15 required checks passed; 2 of 23 optional checks failed
```

(Theta is a few percent apart even on the fake: Theta Data's is the
instantaneous rate per day, Wingspan's is one calendar day's actual decay.
Run after the close, a real terminal shows delta and theta ratios of 0.85 to
1.10 instead — see **Displayed greeks** for why; vega stays at 1.01. A unit
mistake would be a ratio of 100, 0.01 or 365, not ten percent.)

`wingspan-cli doctor` also has a **Theta Data** section (base URL, greeks,
terminal, index data, greeks data, the ladders, time travel); only `doctor
--probe` contacts the terminal, and a terminal that is not running is a
`[warn]`, never a `[fail]`.

## Developing without a terminal

Nothing in the test suite or CI talks to a real terminal or the network.
The crate `wingspan-marketdata` (feature `testing`) has a fake Theta
Terminal that answers every endpoint above from the same synthetic market
the demo book uses: SPX, XSP and ACME (AAPL answers as ACME does). Run it by hand with:

```sh
wingspan-devserver fake-thetadata --port 25599 [--options-tier value|standard|pro] \
    [--indices-tier none|value|standard|pro] [--mdds connected|unverified|disconnected|error] \
    [--stocks-tier free|value|standard|pro] [--delayed-nqb] \
    [--refuse-symbol XSP] [--latency-ms 200]
```

and set `base_url = "http://127.0.0.1:25599/v3"` (`--port 0` picks a free
port and prints it). `--delayed-nqb` makes a Stocks Value terminal answer the
real-time venue 15 minutes late instead of refusing it, and `--refuse-symbol`
(repeatable) makes every endpoint refuse that symbol. It prices from the fixture surface at the real clock, so
the app, `thetadata-check` and time travel all work against it. Like the
real terminal, outside the session (evenings, weekends, holidays) its
snapshots are the last session's, stamped at that session's close, and a
contract whose expiry session has ended — today's 0DTE after the close, an
AM monthly on its own expiry date — is not served. The fake is a
dev tool; it is never in the shipped app or CLI (`scripts/check_no_transport.sh`
proves neither links `wiremock`).

## What a real terminal settled, and what is still unknown

Wingspan's Theta Data client was written from the vendor's documentation and
OpenAPI spec. Two `thetadata-check` runs against a real v3 terminal (Options
Standard with Indices Pro: after the close on 2026-12-14, and at 09:41 the
next morning) settled most of what those left open; 0.8.1 and 0.8.2 are the
releases that follow them.

**Settled:**

1. **Timestamps are New York time.** The index's last print was stamped
   16:04:47, the options' 16:59 (their session ends at 17:00), the EOD
   report 17:15, open interest 06:30.
2. **"No data" is HTTP 472** (`No data found for your request`, content type
   `application/json` although the body is a sentence). A 200 with an empty
   `response` is still read the same way.
3. **A subscription refusal is HTTP 403, not the documented 471**, with a
   sentence of its own; see **Subscriptions**. This one was a bug in 0.8.0.
4. **Options Standard may ask for a whole expiry** (no `strike`) on every
   endpoint Wingspan uses, live and historical.
5. **Greeks use the SPX index print** (`underlying_price` is the snapshot's
   price, with its own `underlying_timestamp`) — stale after 16:04, which is
   what the after-hours note under **Displayed greeks** is about.
6. **Units: vega is per 1.00 of vol (÷ 100), theta per calendar day, a put's
   delta is negative.** After the close the cross-check ratios were 1.01 on
   vega and 0.85 to 1.10 on delta and theta, the spread being the
   after-hours effect above; during the session they were 0.997 to 1.003 on
   delta, 0.997 to 1.009 on theta and 0.982 on vega.
7. **`at_time` is "at or before"**: a 10:00 request returned a quote stamped
   09:59:56, and a 09:30:00 one the overnight session's last quote, stamped
   09:25:02. No contract came back `0 × 0`.
8. **The index has no print at exactly 09:30:00** (472). Wingspan reads
   09:30 at 09:31.
9. **`history/greeks/*` with `start_time == end_time` gives one row per
   contract.**
10. **The history endpoints serve today's session**, and fast (0.1 s for a
    whole expiry, against 4–9 s for a past day).
11. **Before the subscription's first date:** an option request is the 403
    refusal (`Requesting options history requiring a PROFESSIONAL
    subscription, …`); an index request is a plain 472. Both are "no
    historical data" to Wingspan.
12. **`/option/list/contracts/quote` accepts `symbol=SPX,SPXW`** (30,818
    contracts in a quarter of a second; a second on the other run).
13. **One contract at a past minute is far quicker than its whole expiry**:
    49 ms for the quote and 665 ms for the greeks, against 3.8 s and 3.9 s
    (5.6 s for the 1,092-contract SPX monthly). Time travel asks a book's
    legs one by one since 0.8.2.
14. **The terminal's log says how many requests the account may run at
    once** (`Max concurrent requests: 8` with Options Standard and Indices
    Pro — the higher tier counts). Wingspan keeps to 4 whatever it says:
    other programs may be using the same terminal.
15. **A refusal is logged by the terminal as `PERMISSION_DENIED`**; which
    requests of Wingspan's cause one is listed under **Subscriptions**.

**Still unknown:**

Checks 30 to 38 were run against a real terminal on 2026-12-22 (Options
Standard, Indices Pro, Stocks Value) and all answered: the index endpoints
know `symbol=XSP`, XSP has its own expirations and quotes, and a Stocks Value
terminal refuses `venue=nqb` with HTTP 400 and serves `venue=utp_cta` 15
minutes late. What is left:

- Whether the stock endpoints spell a share class `BRK.B`.
- What `/index/snapshot/ohlc` says before the open (the worst case is
  dashes). During the session it answers for SPX and for XSP (checks 39 and
  40, run against a real terminal on 2026-12-24).

And from before:

- Whether one contract's historical greeks stay near 0.7 s when several are
  asked at once, and on a second asking (the figure is one request). It
  decides how many contracts of one expiry are worth asking singly.
- Whether the EOD `close` is the official Cboe close — a comparison you make
  by hand (`SPX close on P`).
- How far back `at_time` looks for a contract that has not quoted yet that
  day, and whether such a contract is omitted or comes back `0 × 0`.
- gzip/compression, and whether a 429 carries `Retry-After` (honoured if
  present, capped at 60 s): the check does not record response headers, and
  a 429 cannot be provoked on purpose.
- Whether the terminal grades permission before data: a 472 on `greeks/all`
  for a contract with no data could hide a refusal. Diagnostics' probe
  therefore treats 472/empty as "could not be told", never as Options Pro,
  and asks the first SPXW expiration *after* today.
- Whether `/index/history/eod` answers for the current session before its
  17:15 report, and with what. Wingspan never asks for today's close before
  17:15 New York (it would be kept for good).
- Whether times without milliseconds are accepted — Wingspan always sends
  `.000`, so this never matters to it.
