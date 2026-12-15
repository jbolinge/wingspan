# Theta Data integration

Wingspan can price your book against **Theta Data** — SPX spot, SPX/SPXW
option quotes, volume, open interest and, if you choose, Theta Data's own
option greeks — and it is the source that turns on **time travel**: the
date/time bar can move to any past minute your subscription covers.

Theta Data is reached through the **Theta Terminal**, a Java program the
vendor ships that you run on this machine. It logs in to Theta Data with
your account and serves a plain HTTP API on `127.0.0.1`. Wingspan never sees
your Theta Data login: the terminal holds it. Wingspan has no credentials,
no token and no environment variable for this provider, and sends no auth
header — the only setting that points anywhere is the terminal's address.

Only the fourteen read endpoints listed under **Endpoints** are ever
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
   2016) plus **Indices Standard** (real-time SPX, history from 2022). The
   matrix under **Subscriptions** says what each tier gives you.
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
| SPX now | `/index/snapshot/price` | `symbol=SPX` | Indices Standard (Value has no price snapshot: 471, so spot comes from the next rung) |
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

How the answers map onto Wingspan:

- **Spot**: `price` → last; the row's `timestamp` → `as_of`; change = last −
  the previous trading day's EOD `close` (no change shown if that is
  missing). A price of 0 is "no value".
- **Quotes**: one whole-expiry request per `(root, expiry)` your book holds,
  never one per contract. SPX (AM monthly) and SPXW (PM) are separate roots.
  `bid`/`ask` → bid/ask; `0 × 0` → no quote; mark = mid (Wingspan's usual
  rule). The row's `timestamp` is the quote's `as_of`, so a weekend snapshot
  honestly shows Friday's last quote.
- **XSP** is never requested: XSP is priced off SPXW (`XSP(K) ≡ SPXW(10K) ×
  0.1`), as with every provider.
- **Expirations**: SPX → monthly (AM); SPXW on a Friday → weekly; SPXW
  Monday–Thursday → daily. Expired ones are dropped.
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
| delta | per $1 of SPX | per index point | none |
| gamma (Pro) | per $1 | per index point | none |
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
- **XSP**: the SPXW contract's Theta Data greeks × 0.1 (the same
  proxy-and-scale Wingspan applies to its own greeks).

Greeks are unsupported by the vendor outside regular trading hours; outside
them, expect the chip to say `computed` for rows Theta Data could not solve.

## Subscriptions

| tier | what Wingspan gets |
|---|---|
| **Options Value** | quotes, volume, OI, time travel from 2020-01-01 (1-minute). No greeks: every greek is computed, Settings says why. 2 requests at once account-wide. |
| **Options Standard** *(designed for)* | + delta, theta, vega from Theta Data (gamma computed); tick history from 2016-01-01. 4 at once. |
| **Options Pro** | + gamma from Theta Data; history from 2012-06-01. 8 at once (Wingspan still uses 4). |
| **Indices Value** | **no live SPX from Theta Data**: Value has the at-time/history price but not the price snapshot (the vendor's access table; `/index/snapshot/price` needs Standard), so every refresh's spot is a 471 and comes from the next rung (Schwab, …), as with no Indices at all. Time travel still has SPX: 1-minute history from 2023-01-01. |
| **Indices Standard** *(designed for)* | real-time SPX; history from 2022-01-01. |
| **Indices Pro** | history from 2017-01-01. |
| **no Indices** | spot comes from the next rung (Schwab, …); options still come from Theta Data. Each refresh spends one request finding that out. |

Greeks are discovered, not configured: Wingspan asks `greeks/all` first;
on a 471 (not in your subscription) it remembers Options Standard and asks
`greeks/first_order` from then on; a 471 there too and it stops asking for
greeks entirely until restart. A greeks failure never fails the quotes.

## Time travel

Theta Data is Wingspan's history source, so with it enabled the date/time
bar is live. Moving to a past instant T:

- the instant is floored to the minute (the vendor warns sub-minute
  `time_of_day` requests are slow); the request asks "the last quote at or
  before T" for each whole expiry the book held then;
- every answer is stamped `as_of = T` — a quote from 11:59:58 asked for
  12:00 is shown as 12:00;
- what was listed is asked per day (`list/contracts/quote`), so the chain at
  T shows that day's expirations;
- at exactly **09:30:00** the index has not printed and OPRA quotes are
  often `0 × 0`; Wingspan re-asks at 09:31 rather than show zeros;
- a leg that expired before T settles at that day's EOD `close` (PM) — note
  this is Theta Data's "closing traded price", not necessarily the official
  Cboe settlement;
- a date before your subscription's first date (table above), a weekend or
  a holiday says `thetadata: no historical data: …` with the New York time
  it asked for, and the bar stays where it was;
- answers are cached (at most 512 entries and 60,000 rows in all — an
  entry is a whole expiry, so the row bound is the one that usually bites,
  keeping the cache to a few tens of MB; least recently used out), so moving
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
| `your Theta Data subscription does not include …` (471) | tier | see **Subscriptions** |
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
| degraded | an endpoint failed (the sentence above), or — in `thetadata` greeks mode — greeks could not be had (`greeks are computed by Wingspan: …`) |
| unavailable | the terminal does not answer at all |

On Options Standard the expected 471 from `greeks/all` is **not** a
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
(`SPXW`, and `SPX` for the AM monthlies), the 09:30 open, today's session and
a date before the subscription's first one — and prints, per request, the
outcome (`PASS`/`FAIL`/`SKIP`), HTTP status, time, row count, the exact path
and query sent, what the rows look like (contracts and data rows per
contract, how many quotes were `0 × 0`, the index print and its stamp), the
terminal's own words on any non-2xx answer (`terminal said: HTTP 471,
text/plain: …` — status, content type and up to 200 characters of body),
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
| 22 | `SPX at 09:30:00 on P (the open)` *(optional)* | `/index/at_time/price` |
| 23 | `option quotes at 09:30:00 on P (the open), SPXW E'` *(optional)* | `/option/at_time/quote` |
| 24 | `SPX at HH:MM on today (today's session)` *(optional; skipped with no session today or before 09:31)* — the last whole minute before now, at most the close | `/index/at_time/price` |
| 25 | `option quotes at HH:MM on today (today's session), SPXW E` *(optional; as 24)* | `/option/at_time/quote` |
| 26 | `SPX at 12:00 on 2016-12-30, before Indices Pro's first date (recorded)` *(optional)* | `/index/at_time/price` |
| 27 | `option quotes at 12:00 on 2015-12-31, before Options Standard's first date, SPXW 2016-01-08 (recorded)` *(optional)* | `/option/at_time/quote` |

A 2xx with at least one row passes; a 472 or an empty answer fails with `no
data for this request`. The two *recorded* checks (26, 27) pass on any HTTP
answer — what the terminal says about a date before your subscription is the
point, and it is printed. A check whose input is missing (no SPXW expiration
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
Theta Data self-check against http://127.0.0.1:40213/v3 at 2026-12-14 18:43 New York time
No secrets below; safe to paste.

PASS  200      5 ms       1 row   terminal status — CONNECTED
      GET /terminal/mdds/status
PASS  200      3 ms       1 row   SPX live price
      GET /index/snapshot/price?symbol=SPX&format=json
      the row says price 7712.35 stamped 2026-12-14 16:00:00
      sample: {"ext":0,"price":7712.35,"symbol":"SPX","timestamp":"2026-12-14T16:00:00.000"}
…
FAIL  471      2 ms       0 rows  greeks all (Options Pro), SPXW 2026-12-21
      GET /option/snapshot/greeks/all?symbol=SPXW&expiration=20261221&format=json
      thetadata returned HTTP 471: your Theta Data subscription does not include gamma and the other second-order greeks (Options Pro)
      terminal said: HTTP 471, text/plain: PERMISSION
…
PASS  200      1 ms       1 row   SPX at 09:30:00 on 2026-12-11 (the open)
      GET /index/at_time/price?symbol=SPX&start_date=20261211&end_date=20261211&time_of_day=09:30:00.000&format=json
      the row says price 0 stamped 2026-12-11 09:30:00
      sample: {"condition":0,"exchange":5,"ext":0,"price":0.0,"sequence":0,"size":0,"timestamp":"2026-12-11T09:30:00.000"}
PASS  200     55 ms     374 rows  option quotes at 09:30:00 on 2026-12-11 (the open), SPXW 2026-12-18
      GET /option/at_time/quote?symbol=SPXW&expiration=20261218&start_date=20261211&end_date=20261211&time_of_day=09:30:00.000&format=json
      374 contracts, 1 data row each; 374 quoted 0 x 0
      sample: {"contract":{"expiration":"2026-12-18","right":"CALL","strike":5875.0,"symbol":"SPXW"},"data":[{"ask":0.0,…}]}
…
PASS  472      1 ms       0 rows  SPX at 12:00 on 2016-12-30, before Indices Pro's first date (recorded)
      GET /index/at_time/price?symbol=SPX&start_date=20161230&end_date=20161230&time_of_day=12:00:00.000&format=json
      recorded: thetadata answered HTTP 472 with no rows: no data for this request
      terminal said: HTTP 472, text/plain: NO_DATA
…

Greeks unit cross-check (Wingspan units: per index point, per calendar day, per vol point)
  contract              greek   Theta Data raw   Theta Data   Wingspan    ratio
  SPXW261221C7710       delta           0.5181       0.5181     0.5180    1.000
  SPXW261221C7710       gamma                —            —     0.0020        —
  SPXW261221C7710       theta          -5.8958      -5.8958    -6.1099    0.965
  SPXW261221C7710       vega          425.5281       4.2553     4.2555    1.000
  SPXW261221P7710       delta          -0.4816      -0.4816    -0.4817    1.000
  …
A ratio near 100 or 0.01 on vega, or near 365 on theta, means a unit is wrong.

Result: PASS — 15 of 15 required checks passed; 2 of 12 optional checks failed
```

(Theta is a few percent apart even on the fake: Theta Data's is the
instantaneous rate per day, Wingspan's is one calendar day's actual decay.)

`wingspan-cli doctor` also has a **Theta Data** section (base URL, greeks,
terminal, index data, greeks data, the ladders, time travel); only `doctor
--probe` contacts the terminal, and a terminal that is not running is a
`[warn]`, never a `[fail]`.

## Developing without a terminal

Nothing in the test suite or CI talks to a real terminal or the network.
The crate `wingspan-marketdata` (feature `testing`) has a fake Theta
Terminal that answers every endpoint above from the same synthetic market
the demo book uses. Run it by hand with:

```sh
wingspan-devserver fake-thetadata --port 25599 [--options-tier value|standard|pro] \
    [--indices-tier none|value|standard|pro] [--mdds connected|unverified|disconnected|error] \
    [--latency-ms 200]
```

and set `base_url = "http://127.0.0.1:25599/v3"` (`--port 0` picks a free
port and prints it). It prices from the fixture surface at the real clock, so
the app, `thetadata-check` and time travel all work against it. Like the
real terminal, outside the session (evenings, weekends, holidays) its
snapshots are the last session's, stamped at that session's close, and a
contract whose expiry session has ended — today's 0DTE after the close, an
AM monthly on its own expiry date — is not served. The fake is a
dev tool; it is never in the shipped app or CLI (`scripts/check_no_transport.sh`
proves neither links `wiremock`).

## Known unknowns

Researched from the vendor's documentation and OpenAPI spec only; these
cannot be settled without a live terminal. `thetadata-check` settles most of
them from one pasted run — each item says what in its output to read — but
not all: what it cannot settle is said so.

1. Response timestamps are New York time — implied by the vendor's samples,
   never stated. Wingspan assumes it. *Check:* the `SPX live price` stamp
   (and check 24's) against the header's New York time.
2. "No data" may be 472 or a 200 with an empty `response`; both are treated
   alike. *Check:* any `answered HTTP … with no rows` line says which.
3. The exact wording and content type of error bodies (Wingspan quotes at
   most 200 characters of them). *Check:* every `terminal said:` line (at
   least `greeks all` on Options Standard, and the recorded checks).
4. Whether Options Standard may ask for a whole expiry (no `strike`) on
   every endpoint used. Assumed yes ("Option Chain Snapshots" is listed
   under Standard). *Check:* checks 6–10 and 15–23 are all whole-expiry.
5. Which underlying price SPX/SPXW greeks use, and whether they need the
   Indices subscription. *Check:* the greeks samples' `underlying_price`
   against `SPX live price`. Whether they *need* Indices is settled only on
   an account without it — not by a run on the user's own.
6. Theta per calendar day (inferred by recomputing vendor samples), and the
   put delta sign on the Black–Scholes endpoints (seen only in a binomial
   sample). This is why `greeks` defaults to `"computed"`. *Check:* the
   cross-check table.
7. `at_time`: literally "at or before T"; how far back it looks when a
   contract has not quoted yet that day; whether an unquoted contract is
   omitted, a zero row, or turns the whole request into 472. Wingspan treats
   a missing contract as "no quote". *Check, in part:* the at-time samples'
   `timestamp` (≤ the asked minute?), and checks 15–17/23 contract and
   `0 × 0` counts against the live listing; the look-back distance is not
   measured.
8. `index/at_time/price` at exactly 09:30:00.000 (the vendor sample asks
   09:30:01 — Wingspan re-asks 09:31), and whether the EOD `close` is the
   official Cboe close. *Check:* checks 22–23 (`the row says price …`, `… quoted
   0 × 0`). The EOD close against Cboe's official close is a comparison you
   make by hand (`SPX close on P`).
9. Whether `history/greeks/*` with `start_time == end_time` yields exactly
   one row (Wingspan takes the row at T, or the last before it). *Check:*
   `… data row(s) each` on checks 18–19.
10. Whether `history`/`at_time` endpoints serve today's session. *Check:*
    checks 24–25 (run it during or after a session, not on a weekend).
11. What a request before the subscription's first date returns. Wingspan
    treats 471 and 472 there both as "no historical data". *Check:* the two
    recorded checks (26–27) and their `terminal said:` lines.
12. Whether `/option/list/contracts` accepts `symbol=SPX,SPXW` in v3 (the spec
    allows it). On a 473/475 Wingspan asks the two roots separately.
    *Check:* check 14 (it says when it fell back).
13. Whether times without milliseconds are accepted — Wingspan always sends
    `.000`, so this never matters to it; **not settled by the check**.
14. gzip/compression, and whether a 429 carries `Retry-After` (honoured if
    present, capped at 60 s). **Not settled by the check**: it does not
    record response headers, and a 429 cannot be provoked on purpose.
15. Whether the terminal grades permission before data: a 472 on
    `greeks/all` for a contract with no data could hide a 471. Diagnostics'
    probe therefore treats 472/empty as "could not be told", never as
    Options Pro, and asks the first SPXW expiration *after* today (today's
    0DTE leaves the snapshots after its session). **Not settled by the
    check.**
16. Whether `/index/history/eod` answers for the current session before
    its 17:15 report, and with what. Wingspan never asks for today's close
    before 17:15 New York (it would be kept for good); **not settled by the
    check**.
