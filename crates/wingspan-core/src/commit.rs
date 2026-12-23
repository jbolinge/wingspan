//! The commit planner and writer: model legs booked into a Legs table "as if
//! they had been traded right now" — the inverse of [`crate::sheet`]'s
//! parser, for the one file Wingspan ever writes (a model account's own CSV).
//!
//! The module is pure and synchronous: it takes the file's current text and
//! hands back the new text plus a plan of what changed. Nothing here touches
//! a disk, a clock or a quote — the caller supplies today's date, the
//! instant, the fees and a price for every leg. `docs/DATA-FORMATS.md`
//! §"Writing rows (commit)" is the spec; the rules below follow it.
//!
//! **Round-trip safety is the point.** [`plan`] never returns text it has not
//! parsed back through the same [`sheet::parse_csv`] and
//! [`crate::legs::assemble`] the book loads through: no new error-severity
//! warning, no new skipped row, the row count the plan promised, and every
//! trade's open quantity per contract equal to the old one plus exactly what
//! was committed. Anything else is [`CommitError::Verify`] and the caller
//! writes nothing.
//!
//! **An expired contract is only ever closed.** A leg whose contract expired
//! before `today` (the book's own test: expiry date < valuation date) is the
//! trader recording a settlement — Close, then Commit — never a trade: its
//! whole quantity must close open rows of the chosen trades (anything left to
//! open is [`CommitError::Invalid`]), the closed rows are dated the contract's
//! **expiry**, not today, and the close carries **no fee** (an expiration is
//! not a fill). A leg settling today is not expired and commits like any
//! live leg. Nothing is ever committed for an expired leg unasked: left in
//! the file it is simply valued at its settlement by the book.
//!
//! **Units of the underlying** (shares, or index units) are booked by the
//! same rules under their bare symbol: multiplier 1, a blank `Expiry`, and
//! never expired.
//!
//! **A close carries its instant.** Closing (or splitting and closing) a row
//! of a live contract writes the commit's instant into the `Key`'s field 4 of
//! the closed record, so time travel can place the close inside its day; the
//! still-open remainder of a split, a row with no `Key`, and the close of an
//! expired contract stay date-only.
//!
//! **Looking at the past.** With [`CommitInput::refuse_later_activity`] (time
//! travel) a commit is refused when the file already records anything after
//! its `(today, instant)`.
//!
//! **Untouched bytes stay untouched.** Each record is located by its byte
//! offset and copied verbatim unless the commit closes or splits it; the
//! text before the header (a title block, a BOM), blank lines, columns
//! Wingspan does not know and the file's own quoting and line endings all
//! survive.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::{Decimal, RoundingStrategy};

use crate::contract::{group_of, is_index, Instrument, OptionContract};
use crate::legs::{self, LegRow, LegSourceInfo};
use crate::sheet::{self, Column, HeaderLayout, RowOrigin};
use crate::warning::Severity;

/// The header `create_account` writes: the example header of
/// `docs/DATA-FORMATS.md`, in its order.
pub const CANONICAL_HEADER: &str =
    "#,Trade,Leg,Side,Qty,Opened,Open Price,Closed,Close Price,Mark,Status,Fees,Expiry,OCC Symbol,Structure,Key";

/// The longest trade name a commit will write.
pub const MAX_TRADE_NAME_CHARS: usize = 64;

/// Columns a commit writes into; a header missing one refuses the commit
/// (the writer never adds a column). `Status` and `Expiry` are written only
/// when present.
const REQUIRED: [Column; 11] = [
    Column::InstanceNo,
    Column::Trade,
    Column::Side,
    Column::Qty,
    Column::Opened,
    Column::OpenPrice,
    Column::Closed,
    Column::ClosePrice,
    Column::Fees,
    Column::Occ,
    Column::Key,
];

/// Per-contract, per-side fees in dollars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitFees {
    /// SPX / SPXW.
    pub per_contract: Decimal,
    /// XSP.
    pub per_contract_xsp: Decimal,
    /// Everything else: stocks, ETFs, NDX and RUT.
    pub per_contract_other: Decimal,
    /// One share of a stock or ETF. An index unit costs nothing.
    pub per_share: Decimal,
}

impl CommitFees {
    /// The fee for one contract of `contract`'s underlying.
    #[must_use]
    pub fn for_contract(&self, contract: &OptionContract) -> Decimal {
        match contract.underlying.as_str() {
            "SPX" => self.per_contract,
            "XSP" => self.per_contract_xsp,
            _ => self.per_contract_other,
        }
    }

    /// The fee for one of `instrument`: [`for_contract`](Self::for_contract)
    /// for an option, `per_share` for a stock, nothing for an index unit.
    #[must_use]
    pub fn for_instrument(&self, instrument: &Instrument) -> Decimal {
        match instrument {
            Instrument::Option(contract) => self.for_contract(contract),
            Instrument::Units(symbol) if is_index(symbol) => Decimal::ZERO,
            Instrument::Units(_) => self.per_share,
        }
    }
}

/// `SPX` -> `an SPX`, `AAPL` -> `an AAPL`, `TSLA` -> `a TSLA`. The two index
/// tickers read letter by letter take `an`; the rest go by their first letter.
fn with_article(symbol: &str) -> String {
    let an = matches!(symbol, "SPX" | "NDX") || symbol.starts_with(['A', 'E', 'I', 'O', 'U']);
    format!("{} {symbol}", if an { "an" } else { "a" })
}

/// One netted leg with the price it is booked at.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitLeg {
    pub contract: Instrument,
    /// Signed: `+` buys, `-` sells.
    pub qty: i32,
    /// Per contract or unit, in its own points; never negative.
    pub price: Decimal,
}

/// Everything [`plan`] reads.
#[derive(Debug, Clone)]
pub struct CommitInput<'a> {
    /// The account file's current text.
    pub text: &'a str,
    /// Netted: at most one leg per instrument.
    pub legs: Vec<CommitLeg>,
    /// Trades the legs may close against and, when there is exactly one and
    /// no new name, open into.
    pub trade_ids: Vec<String>,
    /// Open rows go to a new trade of this name; blank means none.
    pub new_trade_name: Option<String>,
    /// The valuation date: `Opened` / `Closed` — except that a close of an
    /// expired contract (expiry before this date) is dated its expiry.
    pub today: NaiveDate,
    /// The commit's instant on the configured clock (naive wall time), for
    /// the `Key` event timestamp.
    pub instant: NaiveDateTime,
    pub fees: CommitFees,
    /// Refuse ([`CommitError::LaterActivity`]) when the file already records
    /// anything after `(today, instant)`. Time travel sets it: a commit made
    /// while looking at the past must not be slipped in underneath trades
    /// that happened after it, which the as-of book could not show
    /// consistently. Live commits pass `false` — the present has no later.
    pub refuse_later_activity: bool,
}

/// Why a commit was refused. The mapping to the wire is the caller's:
/// `NotFound` is 404, `Invalid` and `LaterActivity` 422 `invalid-commit`,
/// `Header` 422 `invalid-trade-source`, `Verify` 500.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommitError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Header(String),
    #[error("{0}")]
    Verify(String),
    /// [`CommitInput::refuse_later_activity`] and the file holds an event
    /// after the commit's time; `latest` is the latest one: `YYYY-MM-DD` (a
    /// date-only open), `YYYY-MM-DD HH:MM:SS` (the `[trades]` clock) or
    /// `the end of YYYY-MM-DD, a close with no time of day`.
    #[error("the account has activity after the commit time (latest: {latest})")]
    LaterActivity { latest: String },
}

/// A fill's side — a close of a short row is a `Buy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillSide {
    Buy,
    Sell,
}

/// Whether a line closes an existing row or opens a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction {
    Open,
    Close,
}

/// One row closed (fully or partly) or added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLine {
    pub action: LineAction,
    pub trade_id: String,
    pub side: FillSide,
    /// Unsigned.
    pub qty: u32,
    pub tos_code: String,
    pub price: Decimal,
    /// This line's fees: `qty ×` the per-contract or per-share fee, to the
    /// cent as the file holds it; zero for the close of an expired contract.
    pub fees: Decimal,
    /// The date the line is written with: `today`, or the contract's expiry
    /// for the close of an expired one.
    pub date: NaiveDate,
}

/// Where the opening rows went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTrade {
    pub id: String,
    pub name: String,
    pub is_new: bool,
}

/// What a commit would do, and the file it would leave.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitPlan {
    /// The complete new file text — already parsed back and verified.
    pub text: String,
    /// Closes in file order, then opens in leg order.
    pub lines: Vec<CommitLine>,
    /// Existing rows marked closed (a split row counts once).
    pub rows_closed: usize,
    /// Of those, partly closed: each adds one still-open remainder row.
    pub rows_split: usize,
    /// New opening rows appended.
    pub rows_added: usize,
    /// Σ line fees.
    pub fees: Decimal,
    /// Credit `+`, debit `-`, after fees: Σ(-signed fill qty × price ×
    /// multiplier) - fees.
    pub net_cash: Decimal,
    /// `None` when nothing opens.
    pub trade: Option<PlannedTrade>,
    /// The account's trade counts after the commit.
    pub trades_open: usize,
    pub trades_closed: usize,
}

/// A trade name a commit may write: trimmed, 1–[`MAX_TRADE_NAME_CHARS`]
/// characters, no `|` (it would split the `Key`), no control character, and
/// not starting `=`, `+`, `-` or `@` (a spreadsheet would read a formula).
pub fn validate_trade_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let chars = name.chars().count();
    if chars == 0 {
        return Err("the new trade needs a name".to_string());
    }
    if chars > MAX_TRADE_NAME_CHARS {
        return Err(format!(
            "a trade name is at most {MAX_TRADE_NAME_CHARS} characters, not {chars}"
        ));
    }
    if name.contains('|') {
        return Err("a trade name cannot contain `|`".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("a trade name cannot contain a control character".to_string());
    }
    if name.starts_with(['=', '+', '-', '@']) {
        return Err("a trade name cannot start with `=`, `+`, `-` or `@`".to_string());
    }
    Ok(name.to_string())
}

fn cents(d: Decimal) -> Decimal {
    d.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

/// One line's fee to the cent, rounded once so that the preview, the total
/// and the file agree on a fraction-of-a-cent share fee.
fn line_fee(qty: u32, each: Decimal) -> Decimal {
    cents(Decimal::from(qty) * each)
}

/// A fee or money cell: always to the cent.
fn fmt_cents(d: Decimal) -> String {
    let mut c = cents(d);
    c.rescale(2);
    c.to_string()
}

/// A price cell: at least two decimals, no trailing zeros beyond them.
fn fmt_price(d: Decimal) -> String {
    let mut n = d.normalize();
    if n.scale() < 2 {
        n.rescale(2);
    }
    n.to_string()
}

/// Write `value` into field `idx`, padding a short record with empties.
fn set(cells: &mut Vec<String>, idx: usize, value: String) {
    if cells.len() <= idx {
        cells.resize(idx + 1, String::new());
    }
    cells[idx] = value;
}

/// Empty field `idx` when it is there and non-empty — never widens a row.
fn clear(cells: &mut [String], idx: usize) {
    if let Some(cell) = cells.get_mut(idx) {
        cell.clear();
    }
}

/// One record as CSV text, no terminator, minimal quoting.
fn serialize(cells: &[String]) -> String {
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .flexible(true)
        .quote_style(csv::QuoteStyle::Necessary)
        .from_writer(Vec::new());
    // Writing to a Vec cannot fail; a failure would only lose a row the
    // read-back verification then refuses.
    let _ = writer.write_record(cells);
    let bytes = writer.into_inner().unwrap_or_default();
    let mut text = String::from_utf8(bytes).unwrap_or_default();
    while text.ends_with(['\n', '\r']) {
        text.pop();
    }
    text
}

/// Where `slice`'s own record ends and its line break (plus any blank lines
/// after it) begins.
fn split_suffix(slice: &str) -> (&str, &str) {
    let body = slice.trim_end_matches(['\n', '\r']);
    slice.split_at(body.len())
}

/// A planned closing: `k` contracts or units of the parsed row `row`.
struct Closing {
    row: usize,
    k: i32,
}

/// An opening: signed quantity of an instrument.
struct Opening {
    contract: Instrument,
    qty: i32,
    price: Decimal,
}

/// Where opening rows go.
enum Target {
    New {
        name: String,
        id: String,
        number: u64,
    },
    Existing {
        id: String,
        /// Index (into the parsed rows) of the trade's first row.
        first: usize,
    },
}

/// The open signed quantity per `(trade id, TOS code)`.
fn open_positions(rows: &[LegRow], ids: &[String]) -> BTreeMap<(String, String), i64> {
    let mut map: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (row, id) in rows.iter().zip(ids) {
        if row.closed_on.is_none() {
            *map.entry((id.clone(), row.contract.code())).or_default() += i64::from(row.qty);
        }
    }
    map.retain(|_, q| *q != 0);
    map
}

/// Whether `contract` expired before `today` — the book's own rule (a leg
/// settling today is still live).
#[must_use]
pub fn is_expired(contract: &OptionContract, today: NaiveDate) -> bool {
    contract.expiry < today
}

/// The expiry of an instrument that [has expired](is_expired); `None` for a
/// live contract and for units, which never expire.
fn past_expiry(instrument: &Instrument, today: NaiveDate) -> Option<NaiveDate> {
    instrument
        .as_option()
        .filter(|contract| is_expired(contract, today))
        .map(|contract| contract.expiry)
}

fn info_for(today: NaiveDate) -> LegSourceInfo {
    LegSourceInfo {
        label: String::new(),
        as_of: today,
        timezone: chrono_tz::UTC,
    }
}

/// The read-back: parse `text` the way the book does and check it against
/// what the plan promised. Returns the trade counts on success.
fn verify(
    old_rows: &[LegRow],
    old_summary: &sheet::SheetSummary,
    old_errors: usize,
    expected: &BTreeMap<(String, String), i64>,
    promised_rows: usize,
    text: &str,
    today: NaiveDate,
) -> Result<(usize, usize), CommitError> {
    let refuse = |why: String| {
        CommitError::Verify(format!(
            "the commit would not read back as intended ({why}); nothing was written"
        ))
    };
    let (rows, summary, parse_warnings) = sheet::parse_csv(text, RowOrigin::Csv);
    if rows.len() != promised_rows {
        return Err(refuse(format!(
            "{} rows instead of {promised_rows}",
            rows.len()
        )));
    }
    if summary.rows_skipped > old_summary.rows_skipped {
        return Err(refuse("a row would be skipped".to_string()));
    }
    let (assembled, assembly_warnings) = legs::assemble(rows.clone(), &info_for(today), today);
    let errors = parse_warnings
        .iter()
        .chain(&assembly_warnings)
        .filter(|w| w.severity() == Severity::Error)
        .count();
    if errors > old_errors {
        return Err(refuse("a new error-level warning would appear".to_string()));
    }
    let new_ids = legs::trade_ids(&rows, today);
    if &open_positions(&rows, &new_ids) != expected {
        return Err(refuse("the open positions differ".to_string()));
    }
    let _ = old_rows;
    let open = assembled.iter().filter(|t| t.is_open()).count();
    Ok((open, assembled.len() - open))
}

/// The fee a close adds per contract or unit: the account's, or nothing for an
/// expired contract — an expiration is not a trade.
fn close_fee_each(fees: &CommitFees, instrument: &Instrument, today: NaiveDate) -> Decimal {
    if past_expiry(instrument, today).is_some() {
        Decimal::ZERO
    } else {
        fees.for_instrument(instrument)
    }
}

/// The `Closed` date a close writes: today, or the expiry of an expired
/// contract — the day it settled, which is when its P&L was realised.
fn close_date(instrument: &Instrument, today: NaiveDate) -> NaiveDate {
    past_expiry(instrument, today).unwrap_or(today)
}

/// A record's `Key` with the close's instant as field 4: padded to four
/// fields with empty ones, then the instant appended (`Oct Strangle
/// 2026-08-24||2026-08-24 10:12:35||2026-08-27 14:30:00`). An empty Key stays
/// empty — the row keeps date-only semantics. A Key that already has a field
/// 4 (hand-edited) has just that field replaced; anything after it is kept.
fn key_with_close(key: &str, instant: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let mut fields: Vec<&str> = key.split('|').collect();
    while fields.len() < 5 {
        fields.push("");
    }
    fields[4] = instant;
    Some(fields.join("|"))
}

/// Where an event sits inside its date, for [`later_activity`]. The order of
/// the variants is the order within a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Within {
    /// A date-only open: the as-of book shows it from the start of its day.
    StartOfDay,
    /// An event with a clock time on its own date.
    At(NaiveDateTime),
    /// A date-only close: the as-of book applies it only from the next day
    /// (`legs::assemble_as_of`), so it happened at the end of its day.
    EndOfDay,
}

/// The latest event in `rows` after the commit's `(today, instant)`, for
/// [`CommitInput::refuse_later_activity`].
///
/// It reads every row exactly the way the as-of book (`legs::assemble_as_of`)
/// does, because the commit then works from the **whole** file: whatever the
/// book at `(today, instant)` would not show yet is "later", and a commit is
/// only safe when the file and that book agree row for row.
///
/// * An open is later when it is on a later date, or on `today` with a clock
///   time (on its own date) after `instant`. A date-only open on `today`
///   counts from the start of the day — the book shows it — so it is not.
/// * A close is later when it is on a later date, or on `today` and **not**
///   recorded at or before `instant`: a date-only close on `today` (every
///   pre-0.7 close, and every expired close, which is dated its expiry with
///   no clock time) is not applied by the book until the next day, so the
///   leg is shown open; letting the commit through would have it work from
///   a row the file already closed (a phantom new position, or "trade is
///   closed" for a trade the trader sees open).
fn later_activity(rows: &[LegRow], today: NaiveDate, instant: NaiveDateTime) -> Option<String> {
    let now = (today, Within::At(instant));
    let mut latest: Option<(NaiveDate, Within)> = None;
    let mut consider = |event: (NaiveDate, Within)| {
        if event > now && latest.is_none_or(|l| event > l) {
            latest = Some(event);
        }
    };
    for row in rows {
        // A clock time only speaks for its own date.
        if let Some(opened) = row.opened_on {
            let within = row
                .instant
                .filter(|t| t.date() == opened)
                .map_or(Within::StartOfDay, Within::At);
            consider((opened, within));
        }
        if let Some(closed) = row.closed_on {
            let within = row
                .closed_instant
                .filter(|t| t.date() == closed)
                .map_or(Within::EndOfDay, Within::At);
            consider((closed, within));
        }
    }
    latest.map(|(date, within)| match within {
        Within::StartOfDay => date.format("%Y-%m-%d").to_string(),
        Within::At(t) => t.format("%Y-%m-%d %H:%M:%S").to_string(),
        Within::EndOfDay => format!(
            "the end of {}, a close with no time of day",
            date.format("%Y-%m-%d")
        ),
    })
}

/// Plan a commit and produce the new file text.
///
/// See the module docs for the rules; `docs/DATA-FORMATS.md` is the spec.
#[allow(clippy::too_many_lines)]
pub fn plan(input: &CommitInput<'_>) -> Result<CommitPlan, CommitError> {
    let text = input.text;
    let today = input.today;

    // ---- the file as the parser reads it
    let records = sheet::read_records(text);
    let layout: HeaderLayout = sheet::locate_header(&records).ok_or_else(|| {
        CommitError::Header("the account file has no readable Legs header".to_string())
    })?;
    for column in REQUIRED {
        if !layout.columns.contains_key(&column) {
            return Err(CommitError::Header(format!(
                "the account file's header has no {} column; a commit never adds one",
                column.display()
            )));
        }
    }
    let col = |c: Column| layout.columns.get(&c).copied();
    let need = |c: Column| layout.columns[&c];

    let mut starts: Vec<usize> = Vec::with_capacity(records.len());
    for record in &records {
        let byte = record
            .position()
            .and_then(|p| usize::try_from(p.byte()).ok())
            .ok_or_else(|| {
                CommitError::Verify("a record has no byte position; nothing was written".into())
            })?;
        // The csv crate can report the start of a record after a CRLF as the
        // `\n` of that CRLF. A record never begins with a line break (blank
        // lines are skipped), so step past any: they belong to the record
        // before.
        let skip = text.get(byte..).map_or(0, |rest| {
            rest.len() - rest.trim_start_matches(['\r', '\n']).len()
        });
        starts.push(byte + skip);
    }
    let slice_of = |r: usize| -> Result<&str, CommitError> {
        let end = starts.get(r + 1).copied().unwrap_or(text.len());
        text.get(starts[r]..end).ok_or_else(|| {
            CommitError::Verify("a record boundary is not valid text; nothing was written".into())
        })
    };
    let prefix = text.get(..starts[0]).ok_or_else(|| {
        CommitError::Verify("the file's start is not valid text; nothing was written".into())
    })?;
    let eol = if split_suffix(slice_of(layout.index)?).1.starts_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let (rows, old_summary, old_parse_warnings) = sheet::parse_csv(text, RowOrigin::Csv);
    if input.refuse_later_activity {
        if let Some(latest) = later_activity(&rows, today, input.instant) {
            return Err(CommitError::LaterActivity { latest });
        }
    }
    let (ids, names): (Vec<String>, Vec<String>) =
        legs::trade_names(&rows, today).into_iter().unzip();
    let (_, old_assembly_warnings) = legs::assemble(rows.clone(), &info_for(today), today);
    let old_errors = old_parse_warnings
        .iter()
        .chain(&old_assembly_warnings)
        .filter(|w| w.severity() == Severity::Error)
        .count();

    // ---- the legs
    if input.legs.is_empty() {
        return Err(CommitError::Invalid("nothing to commit".to_string()));
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for leg in &input.legs {
        if leg.qty == 0 {
            return Err(CommitError::Invalid("a leg has no quantity".to_string()));
        }
        if leg.contract.as_option().is_some() && leg.contract.multiplier() != 100 {
            return Err(CommitError::Invalid(format!(
                "{} has multiplier {}; a Legs row cannot carry one other than 100",
                leg.contract.code(),
                leg.contract.multiplier()
            )));
        }
        if leg.price < Decimal::ZERO {
            return Err(CommitError::Invalid(format!(
                "{} has a negative price",
                leg.contract.code()
            )));
        }
        if !seen.insert(leg.contract.code()) {
            return Err(CommitError::Invalid(format!(
                "{} appears twice; net the legs first",
                leg.contract.code()
            )));
        }
    }

    // ---- the trades the legs may touch
    let mut selected: Vec<String> = Vec::new();
    for id in &input.trade_ids {
        if !selected.contains(id) {
            selected.push(id.clone());
        }
    }
    let mut selected_rows: BTreeSet<usize> = BTreeSet::new();
    for id in &selected {
        let members: Vec<usize> = ids
            .iter()
            .enumerate()
            .filter(|(_, rid)| *rid == id)
            .map(|(i, _)| i)
            .collect();
        if members.is_empty() {
            return Err(CommitError::NotFound(format!(
                "no trade `{id}` in the account file"
            )));
        }
        if members.iter().all(|&i| rows[i].closed_on.is_some()) {
            return Err(CommitError::Invalid(format!(
                "trade `{id}` is closed; there is nothing in it to close or add to"
            )));
        }
        selected_rows.extend(members);
    }

    let new_name = match input.new_trade_name.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(name) => Some(validate_trade_name(name).map_err(CommitError::Invalid)?),
    };

    // ---- closing first, FIFO
    let mut closings: Vec<Closing> = Vec::new();
    let mut openings: Vec<Opening> = Vec::new();
    for leg in &input.legs {
        let code = leg.contract.code();
        let mut candidates: Vec<usize> = selected_rows
            .iter()
            .copied()
            .filter(|&i| {
                let row = &rows[i];
                row.closed_on.is_none()
                    && row.contract.code() == code
                    && row.qty.signum() == -leg.qty.signum()
            })
            .collect();
        candidates.sort_by_key(|&i| (rows[i].opened_on, rows[i].instant, i));
        let expired = past_expiry(&leg.contract, today);
        let mut remaining = leg.qty.unsigned_abs();
        for i in candidates {
            if remaining == 0 {
                break;
            }
            if let Some((expiry, opened)) = expired
                .zip(rows[i].opened_on)
                .filter(|(expiry, opened)| opened > expiry)
            {
                // Its Closed date (the expiry) would come before its Opened
                // date: a hand-edited row the book cannot make sense of.
                return Err(CommitError::Invalid(format!(
                    "{code} expired on {expiry}, before the row opened on {opened} that it would \
                     close; fix that row's Opened date first"
                )));
            }
            let held = rows[i].qty.unsigned_abs();
            let k = remaining.min(held);
            closings.push(Closing {
                row: i,
                k: i32::try_from(k).unwrap_or(i32::MAX),
            });
            remaining -= k;
        }
        if let Some(expiry) = expired.filter(|_| remaining > 0) {
            return Err(CommitError::Invalid(format!(
                "{code} expired on {expiry}: an expired contract can only close what the chosen \
                 trades hold open, and {remaining} of its {} would open a new position",
                leg.qty.unsigned_abs()
            )));
        }
        if remaining > 0 {
            let signed = i32::try_from(remaining).unwrap_or(i32::MAX) * leg.qty.signum();
            openings.push(Opening {
                contract: leg.contract.clone(),
                qty: signed,
                price: leg.price,
            });
        }
    }

    // ---- where the opening rows go: one trade is one underlying group (the
    // book splits a trade that spans two, so the read-back would disagree).
    let opening_groups: BTreeSet<&str> = openings
        .iter()
        .map(|o| group_of(o.contract.underlying()))
        .collect();
    if opening_groups.len() > 1 {
        let groups = opening_groups
            .iter()
            .copied()
            .collect::<Vec<_>>()
            .join(" and ");
        let what = if openings.iter().any(|o| o.contract.as_units().is_some()) {
            groups
        } else {
            format!("options on {groups}")
        };
        return Err(CommitError::Invalid(format!(
            "one trade cannot hold {what}; commit them one symbol at a time"
        )));
    }
    let opening_group = opening_groups.first().copied().unwrap_or_default();
    let target: Option<Target> = if openings.is_empty() {
        None
    } else if let Some(name) = &new_name {
        let id = crate::trade::Trade::slug(name, today);
        if let Some(at) = ids.iter().position(|existing| *existing == id) {
            let group = group_of(rows[at].contract.underlying());
            if group != opening_group {
                return Err(CommitError::Invalid(format!(
                    "a trade `{id}` already exists on {group}; give the {opening_group} legs \
                     another name"
                )));
            }
            return Err(CommitError::Invalid(format!(
                "a trade `{id}` already exists; add to it instead of naming a new one"
            )));
        }
        let number = rows
            .iter()
            .filter_map(|r| r.instance_no)
            .max()
            .map_or(1, |m| u64::from(m) + 1);
        Some(Target::New {
            name: name.clone(),
            id,
            number,
        })
    } else if selected.len() == 1 {
        let first = ids
            .iter()
            .position(|id| *id == selected[0])
            .unwrap_or_default();
        let group = group_of(rows[first].contract.underlying());
        if group != opening_group {
            return Err(CommitError::Invalid(format!(
                "{:?} is {} trade; give the {opening_group} legs a new trade name",
                names[first],
                with_article(group)
            )));
        }
        Some(Target::Existing {
            id: selected[0].clone(),
            first,
        })
    } else {
        return Err(CommitError::Invalid(
            "name the new trade: these legs open a position and no single trade was chosen to \
             add it to"
                .to_string(),
        ));
    };

    // ---- the lines (closes in file order, then opens)
    let mut close_by_record: BTreeMap<usize, i32> = BTreeMap::new();
    let mut closes: Vec<(usize, CommitLine)> = Vec::new();
    let price_of: BTreeMap<String, Decimal> = input
        .legs
        .iter()
        .map(|l| (l.contract.code(), l.price))
        .collect();
    let mut rows_split = 0;
    for closing in &closings {
        let row = &rows[closing.row];
        let record = row.origin.row().and_then(|n| usize::try_from(n).ok());
        let Some(record) = record
            .and_then(|n| n.checked_sub(1))
            .filter(|&r| r < records.len())
        else {
            return Err(CommitError::Verify(
                "a row has no record position; nothing was written".to_string(),
            ));
        };
        close_by_record.insert(record, closing.k);
        if closing.k < row.qty.abs() {
            rows_split += 1;
        }
        let code = row.contract.code();
        let k = u32::try_from(closing.k).unwrap_or_default();
        closes.push((
            record,
            CommitLine {
                action: LineAction::Close,
                trade_id: ids[closing.row].clone(),
                // Closing a long row sells; closing a short row buys.
                side: if row.qty > 0 {
                    FillSide::Sell
                } else {
                    FillSide::Buy
                },
                qty: k,
                price: price_of.get(&code).copied().unwrap_or_default(),
                fees: line_fee(k, close_fee_each(&input.fees, &row.contract, today)),
                date: close_date(&row.contract, today),
                tos_code: code,
            },
        ));
    }
    closes.sort_by_key(|(record, _)| *record);

    let (target_id, target_name, target_new) = match &target {
        Some(Target::New { name, id, .. }) => (id.clone(), name.clone(), true),
        Some(Target::Existing { id, first }) => (id.clone(), names[*first].clone(), false),
        None => (String::new(), String::new(), false),
    };
    let mut lines: Vec<CommitLine> = closes.into_iter().map(|(_, line)| line).collect();
    for opening in &openings {
        let qty = opening.qty.unsigned_abs();
        lines.push(CommitLine {
            action: LineAction::Open,
            trade_id: target_id.clone(),
            side: if opening.qty > 0 {
                FillSide::Buy
            } else {
                FillSide::Sell
            },
            qty,
            tos_code: opening.contract.code(),
            price: opening.price,
            fees: line_fee(qty, input.fees.for_instrument(&opening.contract)),
            date: today,
        });
    }

    // ---- the new text
    let mut out = String::with_capacity(text.len() + 256 * (openings.len() + 1));
    out.push_str(prefix);
    let status_col = col(Column::Status);
    let pnl_col = col(Column::Pnl);
    let expiry_col = col(Column::Expiry);
    let today_iso = today.format("%Y-%m-%d").to_string();
    let close_stamp = input.instant.format("%Y-%m-%d %H:%M:%S").to_string();
    for (r, _) in records.iter().enumerate() {
        let slice = slice_of(r)?;
        let Some(&k) = close_by_record.get(&r) else {
            out.push_str(slice);
            continue;
        };
        let row = rows
            .iter()
            .find(|row| row.origin.row() == Some(r as u64 + 1))
            .ok_or_else(|| {
                CommitError::Verify("a closed row is missing from the parse".to_string())
            })?;
        let (_, suffix) = split_suffix(slice);
        let held = row.qty.abs();
        let close_fee = line_fee(
            k.unsigned_abs(),
            close_fee_each(&input.fees, &row.contract, today),
        );
        let price = price_of
            .get(&row.contract.code())
            .copied()
            .unwrap_or_default();
        let original: Vec<String> = records[r].iter().map(str::to_string).collect();

        let mut closed = original.clone();
        // A trade's close gets its own instant (Key field 4), so a time-travel
        // view can tell a 10:00 close from a 15:00 one on the same day. An
        // expiration is not a fill at a time: it stays date-only. The
        // still-open remainder of a split (`rest` below) keeps the original
        // Key.
        if past_expiry(&row.contract, today).is_none() {
            let key_idx = need(Column::Key);
            let key = original.get(key_idx).map_or("", String::as_str);
            if let Some(stamped) = key_with_close(key, &close_stamp) {
                set(&mut closed, key_idx, stamped);
            }
        }
        set(
            &mut closed,
            need(Column::Closed),
            close_date(&row.contract, today)
                .format("%Y-%m-%d")
                .to_string(),
        );
        set(&mut closed, need(Column::ClosePrice), fmt_price(price));
        if let Some(i) = status_col {
            set(&mut closed, i, "Closed".to_string());
        }
        if let Some(i) = pnl_col {
            clear(&mut closed, i);
        }
        if k == held {
            set(
                &mut closed,
                need(Column::Fees),
                fmt_cents(row.fees + close_fee),
            );
            out.push_str(&serialize(&closed));
            out.push_str(if suffix.is_empty() { "" } else { suffix });
        } else {
            let share = cents(row.fees * Decimal::from(k) / Decimal::from(held));
            set(&mut closed, need(Column::Qty), k.to_string());
            set(
                &mut closed,
                need(Column::Fees),
                fmt_cents(share + close_fee),
            );
            let mut rest = original;
            set(&mut rest, need(Column::Qty), (held - k).to_string());
            set(&mut rest, need(Column::Fees), fmt_cents(row.fees - share));
            if let Some(i) = pnl_col {
                clear(&mut rest, i);
            }
            out.push_str(&serialize(&closed));
            out.push_str(eol);
            out.push_str(&serialize(&rest));
            out.push_str(suffix);
        }
    }

    // ---- appended opening rows
    let key_stamp = input.instant.format("%Y-%m-%d %H:%M:%S").to_string();
    let (number_cell, trade_cell, key_prefix): (String, String, Option<String>) = match &target {
        None => (String::new(), String::new(), None),
        Some(Target::New { name, number, .. }) => (
            number.to_string(),
            name.clone(),
            Some(format!("{name} {today_iso}")),
        ),
        Some(Target::Existing { first, .. }) => {
            let record = rows[*first]
                .origin
                .row()
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| records.get(n));
            let cell = |c: Column| {
                record
                    .and_then(|rec| rec.get(need(c)))
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string()
            };
            let key0 = cell(Column::Key)
                .split('|')
                .next()
                .map(|f| f.trim().to_string())
                .filter(|f| !f.is_empty());
            (cell(Column::InstanceNo), rows[*first].trade.clone(), key0)
        }
    };
    for opening in &openings {
        let mut cells = vec![String::new(); layout.width];
        let qty = opening.qty.unsigned_abs();
        let fee = line_fee(qty, input.fees.for_instrument(&opening.contract));
        set(&mut cells, need(Column::InstanceNo), number_cell.clone());
        set(&mut cells, need(Column::Trade), trade_cell.clone());
        set(
            &mut cells,
            need(Column::Side),
            if opening.qty > 0 { "BUY" } else { "SELL" }.to_string(),
        );
        set(&mut cells, need(Column::Qty), qty.to_string());
        set(&mut cells, need(Column::Opened), today_iso.clone());
        set(
            &mut cells,
            need(Column::OpenPrice),
            fmt_price(opening.price),
        );
        set(&mut cells, need(Column::Fees), fmt_cents(fee));
        set(&mut cells, need(Column::Occ), opening.contract.code());
        if let Some(i) = status_col {
            set(&mut cells, i, "Open".to_string());
        }
        if let Some(i) = expiry_col {
            set(
                &mut cells,
                i,
                opening
                    .contract
                    .expiry()
                    .map(|expiry| expiry.format("%Y-%m-%d").to_string())
                    .unwrap_or_default(),
            );
        }
        if let Some(key) = &key_prefix {
            set(&mut cells, need(Column::Key), format!("{key}||{key_stamp}"));
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&serialize(&cells));
        out.push_str(eol);
    }

    // ---- verify
    let rows_added = openings.len();
    let mut expected = open_positions(&rows, &ids);
    for closing in &closings {
        let row = &rows[closing.row];
        *expected
            .entry((ids[closing.row].clone(), row.contract.code()))
            .or_default() -= i64::from(closing.k) * i64::from(row.qty.signum());
    }
    for opening in &openings {
        *expected
            .entry((target_id.clone(), opening.contract.code()))
            .or_default() += i64::from(opening.qty);
    }
    expected.retain(|_, q| *q != 0);
    let (trades_open, trades_closed) = verify(
        &rows,
        &old_summary,
        old_errors,
        &expected,
        rows.len() + rows_added + rows_split,
        &out,
        today,
    )?;

    let fees: Decimal = lines.iter().map(|l| l.fees).sum();
    // Every line closes or opens one of the input's legs.
    let multiplier_of: BTreeMap<String, u32> = input
        .legs
        .iter()
        .map(|l| (l.contract.code(), l.contract.multiplier()))
        .collect();
    let gross: Decimal = lines
        .iter()
        .map(|l| {
            let sign = match l.side {
                FillSide::Sell => Decimal::ONE,
                FillSide::Buy => -Decimal::ONE,
            };
            let multiplier = multiplier_of.get(&l.tos_code).copied().unwrap_or(100);
            sign * Decimal::from(l.qty) * l.price * Decimal::from(multiplier)
        })
        .sum();

    Ok(CommitPlan {
        text: out,
        lines,
        rows_closed: closings.len(),
        rows_split,
        rows_added,
        fees,
        net_cash: gross - fees,
        trade: target.map(|_| PlannedTrade {
            id: target_id,
            name: target_name,
            is_new: target_new,
        }),
        trades_open,
        trades_closed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn contract(code: &str) -> OptionContract {
        OptionContract::from_tos_code_any(code, 100).unwrap()
    }

    fn fees() -> CommitFees {
        CommitFees {
            per_contract: dec!(1.26),
            per_contract_xsp: dec!(0.70),
            per_contract_other: dec!(0.65),
            per_share: Decimal::ZERO,
        }
    }

    fn leg(code: &str, qty: i32, price: Decimal) -> CommitLeg {
        CommitLeg {
            contract: contract(code).into(),
            qty,
            price,
        }
    }

    fn input(text: &str, legs: Vec<CommitLeg>) -> CommitInput<'_> {
        CommitInput {
            text,
            legs,
            trade_ids: Vec::new(),
            new_trade_name: None,
            today: date(2026, 12, 11),
            instant: date(2026, 12, 11).and_hms_opt(9, 30, 5).unwrap(),
            fees: fees(),
            refuse_later_activity: false,
        }
    }

    fn header_only() -> String {
        format!("{CANONICAL_HEADER}\n")
    }

    const IC: &str = "SPXW261218P6500";
    const IC2: &str = "SPXW261218P6400";

    fn opened(name: &str, legs: Vec<CommitLeg>) -> String {
        let text = header_only();
        let mut i = input(&text, legs);
        i.new_trade_name = Some(name.to_string());
        plan(&i).unwrap().text
    }

    #[test]
    fn a_header_only_file_opens_a_new_trade_in_the_documented_spelling() {
        let text = header_only();
        let mut i = input(
            &text,
            vec![leg(IC, -1, dec!(12.35)), leg(IC2, 1, dec!(3.1))],
        );
        i.new_trade_name = Some("Iron fly".to_string());
        let p = plan(&i).unwrap();
        let mut lines = p.text.lines();
        assert_eq!(lines.next(), Some(CANONICAL_HEADER));
        let a = lines.next().unwrap();
        assert_eq!(
            a,
            "1,Iron fly,,SELL,1,2026-12-11,12.35,,,,Open,1.26,2026-12-18,SPXW261218P6500,,Iron fly 2026-12-11||2026-12-11 09:30:05"
        );
        assert!(lines.next().unwrap().contains(",BUY,1,2026-12-11,3.10,"));
        assert_eq!(p.rows_added, 2);
        assert_eq!(p.rows_closed, 0);
        assert_eq!(p.fees, dec!(2.52));
        // sold 12.35, bought 3.10, two 1.26 fees.
        assert_eq!(p.net_cash, dec!(1235) - dec!(310) - dec!(2.52));
        let trade = p.trade.unwrap();
        assert!(trade.is_new);
        assert_eq!(trade.id, "iron-fly-2026-12-11");
        assert_eq!((p.trades_open, p.trades_closed), (1, 0));
    }

    #[test]
    fn xsp_legs_carry_the_xsp_fee() {
        let text = header_only();
        let mut i = input(&text, vec![leg("XSP261218P650", 2, dec!(1.5))]);
        i.new_trade_name = Some("X".to_string());
        let p = plan(&i).unwrap();
        assert_eq!(p.fees, dec!(1.40));
        assert!(p.text.contains(",XSP261218P650,"));
    }

    #[test]
    fn every_other_symbol_carries_the_other_fee() {
        for (code, want) in [
            ("SPXW261218P6500", dec!(1.26)),
            ("SPX261218P6500", dec!(1.26)),
            ("XSP261218P650", dec!(0.70)),
            ("AAPL261218C200", dec!(0.65)),
            ("NDXP261218P20000", dec!(0.65)),
            ("RUT261218P2000", dec!(0.65)),
        ] {
            assert_eq!(fees().for_contract(&contract(code)), want, "{code}");
        }
    }

    /// An equity trade commits and reads back; its legs cannot be opened into
    /// another symbol's trade, by id, by name or in one new trade.
    #[test]
    fn a_trade_is_one_underlying_group() {
        const STOCK: &str = "AAPL261218P192.5";
        let base = opened(
            "Hedge",
            vec![leg(IC, -1, dec!(10)), leg("XSP261218P640", 2, dec!(1))],
        );

        let mut i = input(&base, vec![leg(STOCK, 1, dec!(2.5))]);
        i.trade_ids = vec!["hedge-2026-12-11".into()];
        assert_eq!(
            plan(&i),
            Err(CommitError::Invalid(
                "\"Hedge\" is an SPX trade; give the AAPL legs a new trade name".into()
            ))
        );
        // The same name on the same day is taken by the SPX trade.
        i.trade_ids.clear();
        i.new_trade_name = Some("Hedge".into());
        assert!(
            matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains("already exists on SPX"))
        );
        // One new trade cannot hold both.
        let mut both = input(&base, vec![leg(STOCK, 1, dec!(2.5)), leg(IC2, 1, dec!(1))]);
        both.new_trade_name = Some("Both".into());
        assert!(matches!(plan(&both), Err(CommitError::Invalid(m)) if m.contains("AAPL and SPX")));

        i.new_trade_name = Some("Stock".into());
        let p = plan(&i).unwrap();
        assert_eq!(p.fees, dec!(0.65));
        assert_eq!(p.net_cash, dec!(-250.65));
        assert_eq!(p.trades_open, 2);
        assert!(p.text.contains(",AAPL261218P192.5,"));

        // Selecting both trades still closes across them.
        let mut close = input(&p.text, vec![leg(STOCK, -1, dec!(3)), leg(IC, 1, dec!(9))]);
        close.trade_ids = vec!["hedge-2026-12-11".into(), "stock-2026-12-11".into()];
        let closed = plan(&close).unwrap();
        assert_eq!((closed.rows_closed, closed.rows_added), (2, 0));
        assert_eq!(closed.trades_closed, 1, "Hedge still holds its XSP leg");
    }

    /// A trade the source mixed is two trades in the book; a commit into the
    /// split-off one writes the source's own `#`, name and `Key` and still
    /// reads back into it.
    #[test]
    fn a_commit_into_a_split_off_trade_reads_back_into_it() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,Hedge,,SELL,1,2026-12-01,10,,,,Open,1.26,2026-12-18,SPXW261218P6500,,Hedge 2026-12-01\n\
             1,Hedge,,BUY,1,2026-12-01,2,,,,Open,0.65,2026-12-18,AAPL261218C200,,Hedge 2026-12-01\n"
        );
        let mut i = input(&text, vec![leg("AAPL261218C210", -1, dec!(1))]);
        i.trade_ids = vec!["hedge-aapl-2026-12-01".into()];
        let p = plan(&i).unwrap();
        assert_eq!(
            p.trade,
            Some(PlannedTrade {
                id: "hedge-aapl-2026-12-01".into(),
                name: "Hedge (AAPL)".into(),
                is_new: false,
            })
        );
        assert_eq!(p.trades_open, 2);
        i.trade_ids = vec!["hedge-2026-12-01".into()];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains("is an SPX trade")));
    }

    fn units(symbol: &str, qty: i32, price: Decimal) -> CommitLeg {
        CommitLeg {
            contract: Instrument::units(symbol).unwrap(),
            qty,
            price,
        }
    }

    /// The still-open unit rows of a file, as `(symbol, signed qty)`.
    fn open_units(text: &str) -> Vec<(String, i32)> {
        let (rows, summary, _) = sheet::parse_csv(text, RowOrigin::Csv);
        assert_eq!(summary.rows_skipped, 0);
        rows.iter()
            .filter(|r| r.closed_on.is_none())
            .filter_map(|r| Some((r.contract.as_units()?.to_string(), r.qty)))
            .collect()
    }

    #[test]
    fn shares_and_a_call_commit_in_one_plan() {
        let text = header_only();
        let mut i = input(
            &text,
            vec![
                units("AAPL", 100, dec!(343.5)),
                leg("AAPL270115C360", -1, dec!(4.2)),
            ],
        );
        i.new_trade_name = Some("AAPL covered call".into());
        let p = plan(&i).unwrap();
        let row = p.text.lines().nth(1).unwrap();
        assert_eq!(
            row,
            "1,AAPL covered call,,BUY,100,2026-12-11,343.50,,,,Open,0.00,,AAPL,,AAPL covered call 2026-12-11||2026-12-11 09:30:05"
        );
        assert_eq!(p.lines[0].tos_code, "AAPL");
        assert_eq!(p.fees, dec!(0.65));
        // 100 shares ×1 out, one call ×100 in.
        assert_eq!(p.net_cash, dec!(-34350) + dec!(420) - dec!(0.65));
        assert_eq!(p.trades_open, 1);
    }

    #[test]
    fn shares_add_to_partly_close_and_flip_a_trade() {
        let long = opened("S", vec![units("AAPL", 100, dec!(340))]);
        let commit = |text: &str, qty: i32| {
            let mut i = input(text, vec![units("AAPL", qty, dec!(350))]);
            i.trade_ids = vec!["s-2026-12-11".into()];
            plan(&i).unwrap()
        };
        let added = commit(&long, 20);
        assert_eq!((added.rows_closed, added.rows_added), (0, 1));
        assert_eq!(
            open_units(&added.text),
            [("AAPL".into(), 100), ("AAPL".into(), 20)]
        );

        let part = commit(&long, -30);
        assert_eq!(
            (part.rows_closed, part.rows_split, part.rows_added),
            (1, 1, 0)
        );
        assert_eq!(open_units(&part.text), [("AAPL".into(), 70)]);
        assert_eq!(part.net_cash, dec!(10500));

        // Through zero: the long row closes, one SELL 50 row opens.
        let flip = commit(&long, -150);
        assert_eq!(
            (flip.rows_closed, flip.rows_split, flip.rows_added),
            (1, 0, 1)
        );
        assert_eq!(open_units(&flip.text), [("AAPL".into(), -50)]);
        let last = flip.text.lines().last().unwrap();
        assert!(
            last.starts_with("1,S,,SELL,50,2026-12-11,350.00,,,,Open,0.00,,AAPL,"),
            "{last}"
        );
        assert_eq!(flip.net_cash, dec!(52500));

        let closed = commit(&long, -100);
        assert_eq!((closed.trades_open, closed.trades_closed), (0, 1));
    }

    #[test]
    fn shares_close_oldest_first_across_rows() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,S,,BUY,60,2026-12-02,11,,,,Open,0.00,,AAPL,,S 2026-12-01\n\
             1,S,,BUY,60,2026-12-01,10,,,,Open,0.00,,AAPL,,S 2026-12-01\n"
        );
        let mut i = input(&text, vec![units("AAPL", -100, dec!(12))]);
        i.trade_ids = vec!["s-2026-12-01".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_split, p.rows_added), (2, 1, 0));
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert!(
            rows[0].contains(",BUY,40,2026-12-02,11,2026-12-11,12.00,,Closed,"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].contains(",BUY,20,2026-12-02,11,,,,Open,"),
            "{}",
            rows[1]
        );
        assert!(
            rows[2].contains(",BUY,60,2026-12-01,10,2026-12-11,12.00,,Closed,"),
            "{}",
            rows[2]
        );
    }

    #[test]
    fn xsp_units_join_an_spx_trade_and_never_net_against_spx() {
        let base = opened(
            "H",
            vec![leg(IC, -1, dec!(10)), units("SPX", 5, dec!(6500))],
        );
        let mut i = input(&base, vec![units("XSP", -5, dec!(650))]);
        i.trade_ids = vec!["h-2026-12-11".into()];
        i.fees.per_share = dec!(0.01);
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_added), (0, 1));
        assert_eq!(p.fees, Decimal::ZERO, "an index unit costs nothing");
        assert_eq!(open_units(&p.text), [("SPX".into(), 5), ("XSP".into(), -5)]);
        assert_eq!(p.trades_open, 1);
    }

    #[test]
    fn a_share_fee_is_rounded_to_the_cent_per_line_and_adds_up() {
        let text = header_only();
        let mut i = input(&text, vec![units("AAPL", 101, dec!(10))]);
        i.new_trade_name = Some("S".into());
        i.fees.per_share = dec!(0.005);
        let bought = plan(&i).unwrap();
        assert_eq!(bought.fees, dec!(0.51), "0.505, half away from zero");
        assert_eq!(bought.net_cash, dec!(-1010.51));

        let mut j = input(&bought.text, vec![units("AAPL", -33, dec!(11))]);
        j.trade_ids = vec!["s-2026-12-11".into()];
        j.fees.per_share = dec!(0.005);
        let sold = plan(&j).unwrap();
        assert_eq!(sold.fees, dec!(0.17));
        let (rows, _, _) = sheet::parse_csv(&sold.text, RowOrigin::Csv);
        let held: Decimal = rows.iter().map(|r| r.fees).sum();
        assert_eq!(held, bought.fees + sold.fees);
    }

    #[test]
    fn shares_cannot_join_another_symbols_trade() {
        let base = opened("Hedge", vec![leg(IC, -1, dec!(10))]);
        let mut i = input(&base, vec![units("AAPL", 100, dec!(340))]);
        i.trade_ids = vec!["hedge-2026-12-11".into()];
        assert_eq!(
            plan(&i),
            Err(CommitError::Invalid(
                "\"Hedge\" is an SPX trade; give the AAPL legs a new trade name".into()
            ))
        );
        let mut both = input(
            &base,
            vec![units("AAPL", 100, dec!(340)), leg(IC2, 1, dec!(1))],
        );
        both.new_trade_name = Some("Both".into());
        assert_eq!(
            plan(&both),
            Err(CommitError::Invalid(
                "one trade cannot hold AAPL and SPX; commit them one symbol at a time".into()
            ))
        );
    }

    #[test]
    fn opening_with_no_name_and_no_single_trade_is_refused() {
        let text = header_only();
        let err = plan(&input(&text, vec![leg(IC, 1, dec!(1))])).unwrap_err();
        assert!(matches!(err, CommitError::Invalid(m) if m.contains("name the new trade")));
    }

    #[test]
    fn bad_names_are_refused() {
        for bad in ["a|b", "=SUM(A1)", "+1", "-x", "@h", "a\nb", &"x".repeat(65)] {
            assert!(validate_trade_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(validate_trade_name("  M200 CD  ").unwrap(), "M200 CD");
        assert!(validate_trade_name("   ").is_err());
    }

    #[test]
    fn a_full_close_keeps_every_cell_and_adds_the_closing_fee() {
        let base = opened("T", vec![leg(IC, -2, dec!(10))]);
        let mut i = input(&base, vec![leg(IC, 2, dec!(4.5))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_split, p.rows_added), (1, 0, 0));
        let row = p.text.lines().nth(1).unwrap();
        assert_eq!(
            row,
            "1,T,,SELL,2,2026-12-11,10.00,2026-12-11,4.50,,Closed,5.04,2026-12-18,SPXW261218P6500,,T 2026-12-11||2026-12-11 09:30:05||2026-12-11 09:30:05"
        );
        assert_eq!(p.lines[0].side, FillSide::Buy);
        assert_eq!(p.lines[0].fees, dec!(2.52));
        assert!(p.trade.is_none());
        assert_eq!((p.trades_open, p.trades_closed), (0, 1));
        // short 2 at 10, bought back at 4.5: +1100 - 2.52 closing fee.
        assert_eq!(p.net_cash, dec!(-900) - dec!(2.52));
    }

    #[test]
    fn a_partial_close_splits_the_row_and_preserves_the_fee_total() {
        let base = opened("T", vec![leg(IC, 3, dec!(10))]); // fees 3.78
        let mut i = input(&base, vec![leg(IC, -1, dec!(12))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_split), (1, 1));
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert_eq!(rows.len(), 2);
        // closed first: share round(3.78/3)=1.26 + 1.26 closing
        assert!(
            rows[0].contains(",BUY,1,2026-12-11,10.00,2026-12-11,12.00,,Closed,2.52,"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].contains(",BUY,2,2026-12-11,10.00,,,,Open,2.52,"),
            "{}",
            rows[1]
        );
        let (parsed, _, _) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        let total: Decimal = parsed.iter().map(|r| r.fees).sum();
        assert_eq!(total, dec!(3.78) + dec!(1.26));
    }

    #[test]
    fn closes_go_oldest_first_across_trades() {
        let a = format!(
            "{CANONICAL_HEADER}\n\
             1,A,,BUY,1,2026-12-01,5.00,,,,Open,1.26,2026-12-18,{IC},,A 2026-12-01||2026-12-01 09:00:00\n\
             2,B,,BUY,1,2026-11-20,5.00,,,,Open,1.26,2026-12-18,{IC},,B 2026-11-20||2026-11-20 09:00:00\n"
        );
        let mut i = input(&a, vec![leg(IC, -1, dec!(6))]);
        i.trade_ids = vec!["a-2026-12-01".into(), "b-2026-11-20".into()];
        let p = plan(&i).unwrap();
        assert_eq!(p.lines[0].trade_id, "b-2026-11-20");
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert!(rows[0].contains("Open"), "A untouched: {}", rows[0]);
        assert!(rows[1].contains("Closed"), "B closed: {}", rows[1]);
    }

    #[test]
    fn what_is_left_after_closing_opens_in_the_single_chosen_trade() {
        let base = opened("T", vec![leg(IC, 1, dec!(10))]);
        let mut i = input(&base, vec![leg(IC, -3, dec!(12))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_added), (1, 1));
        let last = p.text.lines().last().unwrap();
        // copies `#`, Trade and Key field 0 from the trade's first row
        assert!(
            last.starts_with("1,T,,SELL,2,2026-12-11,12.00,,,,Open,2.52,2026-12-18,"),
            "{last}"
        );
        assert!(
            last.ends_with("T 2026-12-11||2026-12-11 09:30:05"),
            "{last}"
        );
        assert!(!p.trade.unwrap().is_new);
    }

    #[test]
    fn untouched_bytes_survive_quoting_crlf_bom_title_and_unknown_columns() {
        let text = "\u{feff}My account,,,\r\n\
            Trade,Side,Qty,OCC Symbol,Opened,Open Price,Closed,Close Price,Fees,Key,#,Notes\r\n\
            \"Odd, name\",BUY,2,SPXW261218P6500,2026-12-01,5,,,2.52,\"Odd, name 2026-12-01||2026-12-01 09:00:00\",7,\"a \"\"note\"\"\"\r\n\
            \r\n\
            Other,SELL,1,SPXW261218P6400,2026-12-02,6,,,1.26,,8,keep";
        let mut i = input(text, vec![leg(IC, -1, dec!(7))]);
        i.trade_ids = vec!["odd-name-2026-12-01".into()];
        let p = plan(&i).unwrap();
        assert!(p.text.starts_with("\u{feff}My account,,,\r\nTrade,Side"));
        assert!(p
            .text
            .contains("\r\n\r\nOther,SELL,1,SPXW261218P6400,2026-12-02,6,,,1.26,,8,keep"));
        // the split pair keeps the quoted name and the Notes cell
        assert!(p
            .text
            .contains("\"Odd, name\",BUY,1,SPXW261218P6500,2026-12-01,5,2026-12-11,7.00,"));
        assert!(p.text.contains("\"a \"\"note\"\"\""));
        assert!(p.text.contains("\r\n"));
        assert!(!p.text.replace("\r\n", "").contains('\n'), "{:?}", p.text);
    }

    #[test]
    fn a_missing_required_column_is_a_header_error() {
        let text = "Trade,Side,Qty,OCC Symbol\nM,BUY,1,SPXW261218P6500\n";
        let mut i = input(text, vec![leg(IC, 1, dec!(1))]);
        i.new_trade_name = Some("N".into());
        let err = plan(&i).unwrap_err();
        assert!(
            matches!(&err, CommitError::Header(m) if m.contains('#')),
            "{err:?}"
        );
    }

    #[test]
    fn unknown_and_closed_trades_are_refused() {
        let base = opened("T", vec![leg(IC, 1, dec!(10))]);
        let mut i = input(&base, vec![leg(IC, -1, dec!(10))]);
        i.trade_ids = vec!["nope".into()];
        assert!(matches!(plan(&i), Err(CommitError::NotFound(_))));
        i.trade_ids = vec!["t-2026-12-11".into()];
        let closed = plan(&i).unwrap().text;
        let mut j = input(&closed, vec![leg(IC, 1, dec!(1))]);
        j.trade_ids = vec!["t-2026-12-11".into()];
        assert!(matches!(plan(&j), Err(CommitError::Invalid(m)) if m.contains("closed")));
    }

    #[test]
    fn a_new_trade_whose_id_exists_is_refused() {
        let base = opened("T", vec![leg(IC, 1, dec!(10))]);
        let mut i = input(&base, vec![leg(IC2, 1, dec!(1))]);
        i.new_trade_name = Some("t".into());
        assert!(matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains("already exists")));
    }

    #[test]
    fn bad_legs_are_refused() {
        let text = header_only();
        let mut i = input(&text, vec![]);
        i.new_trade_name = Some("N".into());
        assert!(matches!(plan(&i), Err(CommitError::Invalid(_))));
        i.legs = vec![leg(IC, 0, dec!(1))];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(_))));
        i.legs = vec![leg(IC, 1, dec!(1)), leg(IC, 1, dec!(1))];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(_))));
        let mut odd = leg(IC, 1, dec!(1));
        odd.contract = OptionContract {
            multiplier: 10,
            ..contract(IC)
        }
        .into();
        i.legs = vec![odd];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(_))));
    }

    #[test]
    fn a_header_only_file_is_an_empty_book_with_no_warnings() {
        let (rows, summary, warnings) = sheet::parse_csv(&header_only(), RowOrigin::Csv);
        assert!(rows.is_empty());
        assert_eq!(summary.rows, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_last_record_without_a_newline_gets_one_before_the_append() {
        let text = format!("{CANONICAL_HEADER}\n1,T,,BUY,1,2026-12-11,1.00,,,,Open,1.26,2026-12-18,{IC},,T 2026-12-11||2026-12-11 09:00:00");
        let mut i = input(&text, vec![leg(IC2, 1, dec!(1))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        let p = plan(&i).unwrap();
        assert_eq!(p.text.lines().count(), 3);
        assert!(p.text.ends_with('\n'));
    }

    /// The ids a commit names trades by are the ids the book gives them —
    /// including a repeated one, which `disambiguate_trade_ids` suffixes.
    #[test]
    fn trade_ids_are_the_ids_assemble_gives() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,A,,BUY,1,2026-12-01,5.00,,,,Open,1.26,2026-12-18,{IC},,A 2026-12-01||\n\
             2,A,,BUY,1,2026-12-01,5.00,,,,Open,1.26,2026-12-18,{IC2},,A 2026-12-01||\n\
             3,B,,SELL,1,2026-12-02,5.00,,,,Open,1.26,2026-12-18,{IC},,\n"
        );
        let (rows, _, _) = sheet::parse_csv(&text, RowOrigin::Csv);
        let as_of = date(2026, 12, 11);
        let ids = legs::trade_ids(&rows, as_of);
        let (assembled, _) = legs::assemble(rows, &info_for(as_of), as_of);
        let mut from_assemble: Vec<String> = assembled.iter().map(|t| t.trade.id.clone()).collect();
        let mut from_ids = ids.clone();
        from_assemble.sort();
        from_ids.sort();
        from_ids.dedup();
        assert_eq!(from_ids, from_assemble);
        assert_eq!(ids[0], "a-2026-12-01");
        assert_eq!(ids[1], "a-2026-12-01-2");
    }

    /// Expired 2026-12-04; "today" in these tests is 2026-12-11.
    const GONE: &str = "SPXW261204P6500";
    const GONE2: &str = "SPXW261204P6400";

    /// A trade `E` opened 2026-11-20: short 2 `GONE`, long 1 `GONE2`, long 1
    /// live `IC2`.
    fn expired_book() -> String {
        format!(
            "{CANONICAL_HEADER}\n\
             1,E,,SELL,2,2026-11-20,8.00,,,,Open,2.52,2026-12-04,{GONE},,E 2026-11-20||2026-11-20 10:00:00\n\
             1,E,,BUY,1,2026-11-20,3.00,,,,Open,1.26,2026-12-04,{GONE2},,E 2026-11-20||2026-11-20 10:00:00\n\
             1,E,,BUY,1,2026-11-20,6.00,,,,Open,1.26,2026-12-18,{IC2},,E 2026-11-20||2026-11-20 10:00:00\n"
        )
    }

    #[test]
    fn an_expired_close_is_dated_its_expiry_and_carries_no_fee() {
        let base = expired_book();
        let mut i = input(&base, vec![leg(GONE, 2, dec!(0)), leg(GONE2, -1, dec!(0))]);
        i.trade_ids = vec!["e-2026-11-20".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_split, p.rows_added), (2, 0, 0));
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert_eq!(
            rows[0],
            format!("1,E,,SELL,2,2026-11-20,8.00,2026-12-04,0.00,,Closed,2.52,2026-12-04,{GONE},,E 2026-11-20||2026-11-20 10:00:00")
        );
        assert!(
            rows[1].contains(",2026-12-04,0.00,,Closed,1.26,"),
            "{}",
            rows[1]
        );
        assert!(
            rows[2].contains(",Open,1.26,2026-12-18,"),
            "live row untouched: {}",
            rows[2]
        );
        assert_eq!(p.fees, Decimal::ZERO);
        assert!(p
            .lines
            .iter()
            .all(|l| l.fees.is_zero() && l.date == date(2026, 12, 4)));
        assert!(p.trade.is_none());
        // the trade still holds the live leg
        assert_eq!((p.trades_open, p.trades_closed), (1, 0));
    }

    #[test]
    fn an_expired_leg_that_would_open_is_refused_naming_contract_and_expiry() {
        let base = expired_book();
        // only 2 short to close; 3 would leave 1 to open
        let mut i = input(&base, vec![leg(GONE, 3, dec!(1))]);
        i.trade_ids = vec!["e-2026-11-20".into()];
        let err = plan(&i).unwrap_err();
        assert!(
            matches!(&err, CommitError::Invalid(m)
                if m.contains(GONE) && m.contains("2026-12-04") && m.contains("only close")),
            "{err:?}"
        );
        // same direction as held: nothing opposes, all of it would open
        i.legs = vec![leg(GONE, -1, dec!(1))];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains(GONE)));
        // and with a new trade name, nothing changes: still only a close
        i.trade_ids = Vec::new();
        i.new_trade_name = Some("New".into());
        i.legs = vec![leg(GONE, 1, dec!(1))];
        assert!(
            matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains("expired on 2026-12-04"))
        );
    }

    #[test]
    fn a_leg_settling_today_is_not_expired() {
        let text = header_only();
        // expires 2026-12-11 == today: opens like any live leg, today's fee
        let mut i = input(&text, vec![leg("SPXW261211P6500", -1, dec!(2))]);
        i.new_trade_name = Some("Zero".into());
        let p = plan(&i).unwrap();
        assert_eq!(p.fees, dec!(1.26));
        assert!(p.text.contains(",SELL,1,2026-12-11,2.00,"));
        assert!(!is_expired(
            &contract("SPXW261211P6500"),
            date(2026, 12, 11)
        ));
        assert!(is_expired(&contract(GONE), date(2026, 12, 11)));
    }

    #[test]
    fn a_mixed_request_closes_the_expired_leg_at_expiry_and_the_live_one_today() {
        let base = expired_book();
        let mut i = input(
            &base,
            vec![
                leg(GONE, 2, dec!(1.5)),
                leg(IC2, -1, dec!(7)),
                leg(IC, -1, dec!(12)),
            ],
        );
        i.trade_ids = vec!["e-2026-11-20".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_added), (2, 1));
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert!(
            rows[0].contains(",2026-12-04,1.50,,Closed,2.52,"),
            "{}",
            rows[0]
        );
        assert!(
            rows[2].contains(",2026-12-11,7.00,,Closed,2.52,"),
            "{}",
            rows[2]
        );
        assert!(
            rows[3].starts_with("1,E,,SELL,1,2026-12-11,12.00,,,,Open,1.26,"),
            "{}",
            rows[3]
        );
        // fees: nothing for the expiration, 1.26 to close IC2, 1.26 to open IC
        assert_eq!(p.fees, dec!(2.52));
        let gone = p.lines.iter().find(|l| l.tos_code == GONE).unwrap();
        assert_eq!(
            (gone.date, gone.fees, gone.side),
            (date(2026, 12, 4), Decimal::ZERO, FillSide::Buy)
        );
        let live = p.lines.iter().find(|l| l.tos_code == IC2).unwrap();
        assert_eq!((live.date, live.fees), (date(2026, 12, 11), dec!(1.26)));
    }

    #[test]
    fn a_partial_expired_close_splits_with_the_expiry_date_and_no_new_fee() {
        let base = expired_book();
        let mut i = input(&base, vec![leg(GONE, 1, dec!(0))]);
        i.trade_ids = vec!["e-2026-11-20".into()];
        let p = plan(&i).unwrap();
        assert_eq!((p.rows_closed, p.rows_split), (1, 1));
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert!(
            rows[0].contains(",SELL,1,2026-11-20,8.00,2026-12-04,0.00,,Closed,1.26,"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].contains(",SELL,1,2026-11-20,8.00,,,,Open,1.26,"),
            "{}",
            rows[1]
        );
        let (parsed, _, _) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        let total: Decimal = parsed.iter().map(|r| r.fees).sum();
        assert_eq!(
            total,
            dec!(2.52) + dec!(1.26) + dec!(1.26),
            "the fee total is unchanged"
        );
    }

    #[test]
    fn an_expired_close_reads_back_as_a_closed_leg_with_its_realized_pnl() {
        // Short 2 at 8.00, long 1 at 3.00, both expired; close them at the
        // settlement the trader records (the short at 1.50, the long at 0).
        let base = expired_book();
        let mut i = input(
            &base,
            vec![leg(GONE, 2, dec!(1.5)), leg(GONE2, -1, dec!(0))],
        );
        i.trade_ids = vec!["e-2026-11-20".into()];
        let p = plan(&i).unwrap();
        let (rows, _, _) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        let today = date(2026, 12, 11);
        let (assembled, warnings) = legs::assemble(rows, &info_for(today), today);
        assert!(
            warnings.iter().all(|w| w.severity() != Severity::Error),
            "{warnings:?}"
        );
        let trade = &assembled[0];
        // short: (8.00 − 1.50) × 2 × 100; long: (0 − 3.00) × 1 × 100
        let expected = (dec!(8.00) - dec!(1.50)) * dec!(2) * dec!(100)
            + (dec!(0) - dec!(3.00)) * dec!(1) * dec!(100);
        assert_eq!(trade.position.realized, expected);
        // only the live December 18 leg is still held; nothing is left
        // expired and unsettled
        assert!(trade.is_open());
        let held: Vec<String> = trade
            .position
            .legs
            .iter()
            .map(|l| l.contract.to_tos_code())
            .collect();
        assert_eq!(held, vec![IC2.to_string()]);
        assert!(trade.position.expired_legs.is_empty());
    }

    #[test]
    fn an_expired_close_of_a_row_opened_after_the_expiry_is_refused() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,X,,SELL,1,2026-12-08,1.00,,,,Open,1.26,2026-12-04,{GONE},,X 2026-12-08||\n"
        );
        let mut i = input(&text, vec![leg(GONE, 1, dec!(0))]);
        i.trade_ids = vec!["x-2026-12-08".into()];
        assert!(matches!(plan(&i), Err(CommitError::Invalid(m)) if m.contains("Opened")));
    }

    // ---------------------------------------------------- close instants

    #[test]
    fn a_key_gets_the_close_instant_as_field_four() {
        let at = "2026-08-27 14:30:00";
        assert_eq!(
            key_with_close("Oct Strangle 2026-08-24||2026-08-24 10:12:35", at).as_deref(),
            Some("Oct Strangle 2026-08-24||2026-08-24 10:12:35||2026-08-27 14:30:00")
        );
        // A four-field Key (the tracker's `name date|contract|instant|side`).
        assert_eq!(
            key_with_close("D 2026-08-25|SPX270219P6800|2026-08-25 14:01:19|SELL", at).as_deref(),
            Some("D 2026-08-25|SPX270219P6800|2026-08-25 14:01:19|SELL|2026-08-27 14:30:00")
        );
        // Short: padded.
        assert_eq!(
            key_with_close("D 2026-08-25", at).as_deref(),
            Some("D 2026-08-25||||2026-08-27 14:30:00")
        );
        // A field 4 already there is replaced, what follows it kept.
        assert_eq!(
            key_with_close("a|b|c|d|old|f", at).as_deref(),
            Some("a|b|c|d|2026-08-27 14:30:00|f")
        );
        assert_eq!(key_with_close("  ", at), None);
    }

    #[test]
    fn a_close_records_its_instant_and_reads_back_with_it() {
        let base = opened("T", vec![leg(IC, -2, dec!(10))]);
        let mut i = input(&base, vec![leg(IC, 2, dec!(4.5))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        i.instant = date(2026, 12, 11).and_hms_opt(14, 30, 0).unwrap();
        let p = plan(&i).unwrap();
        assert!(
            p.text
                .lines()
                .nth(1)
                .unwrap()
                .ends_with(",T 2026-12-11||2026-12-11 09:30:05||2026-12-11 14:30:00"),
            "{}",
            p.text
        );
        let (rows, _, warnings) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            rows[0].closed_instant,
            Some(date(2026, 12, 11).and_hms_opt(14, 30, 0).unwrap())
        );
        assert_eq!(
            rows[0].instant,
            Some(date(2026, 12, 11).and_hms_opt(9, 30, 5).unwrap())
        );
    }

    #[test]
    fn a_split_close_stamps_the_closed_record_and_not_the_remainder() {
        let base = opened("T", vec![leg(IC, 3, dec!(10))]);
        let mut i = input(&base, vec![leg(IC, -1, dec!(12))]);
        i.trade_ids = vec!["t-2026-12-11".into()];
        i.instant = date(2026, 12, 11).and_hms_opt(11, 0, 0).unwrap();
        let p = plan(&i).unwrap();
        let rows: Vec<&str> = p.text.lines().skip(1).collect();
        assert!(
            rows[0].ends_with("T 2026-12-11||2026-12-11 09:30:05||2026-12-11 11:00:00"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].ends_with("T 2026-12-11||2026-12-11 09:30:05"),
            "{}",
            rows[1]
        );
        let (parsed, _, _) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        assert!(parsed[0].closed_instant.is_some());
        assert_eq!(parsed[1].closed_instant, None);
    }

    #[test]
    fn a_row_with_no_key_and_an_expired_close_stay_date_only() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,N,,BUY,1,2026-12-01,5.00,,,,Open,1.26,2026-12-18,{IC},,\n"
        );
        let mut i = input(&text, vec![leg(IC, -1, dec!(6))]);
        i.trade_ids = vec!["n-2026-12-01".into()];
        let p = plan(&i).unwrap();
        let row = p.text.lines().nth(1).unwrap();
        assert!(row.ends_with(&format!(",{IC},,")), "{row}");

        // The expired close's exact row is asserted in
        // `an_expired_close_is_dated_its_expiry_and_carries_no_fee`; here,
        // that it parses back with no close instant.
        let base = expired_book();
        let mut i = input(&base, vec![leg(GONE, 2, dec!(0))]);
        i.trade_ids = vec!["e-2026-11-20".into()];
        let p = plan(&i).unwrap();
        let (rows, _, _) = sheet::parse_csv(&p.text, RowOrigin::Csv);
        assert!(rows[0].closed_on.is_some());
        assert_eq!(rows[0].closed_instant, None);
    }

    // ------------------------------------------------- later activity

    /// A trade `L` opened 2026-12-08 10:00, one row closed 2026-12-10 at
    /// 15:00, one still open.
    fn later_book() -> String {
        format!(
            "{CANONICAL_HEADER}\n\
             1,L,,BUY,1,2026-12-08,5.00,2026-12-10,6.00,,Closed,2.52,2026-12-18,{IC},,L 2026-12-08||2026-12-08 10:00:00||2026-12-10 15:00:00\n\
             1,L,,BUY,1,2026-12-08,5.00,,,,Open,1.26,2026-12-18,{IC2},,L 2026-12-08||2026-12-08 10:00:00\n"
        )
    }

    fn at(day: u32, h: u32, m: u32) -> (NaiveDate, NaiveDateTime) {
        let d = date(2026, 12, day);
        (d, d.and_hms_opt(h, m, 0).unwrap())
    }

    fn refusal(text: &str, (today, instant): (NaiveDate, NaiveDateTime)) -> Option<String> {
        let mut i = input(text, vec![leg(IC2, -1, dec!(7))]);
        i.trade_ids = vec!["l-2026-12-08".into()];
        i.today = today;
        i.instant = instant;
        i.refuse_later_activity = true;
        match plan(&i) {
            Err(CommitError::LaterActivity { latest }) => Some(latest),
            Ok(_) => None,
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_commit_before_later_activity_is_refused_naming_the_latest_event() {
        let text = later_book();
        // Before the open's day: the latest event is the timed close.
        assert_eq!(
            refusal(&text, at(5, 12, 0)).as_deref(),
            Some("2026-12-10 15:00:00")
        );
        // The open's day, before its instant.
        assert_eq!(
            refusal(&text, at(8, 9, 45)).as_deref(),
            Some("2026-12-10 15:00:00")
        );
        // The close's day, before its instant.
        assert_eq!(
            refusal(&text, at(10, 14, 45)).as_deref(),
            Some("2026-12-10 15:00:00")
        );
        // At or after the close's instant: nothing is later.
        assert_eq!(refusal(&text, at(10, 15, 0)), None);
        assert_eq!(refusal(&text, at(11, 9, 30)), None);
    }

    #[test]
    fn a_date_only_event_on_the_commit_day_is_not_later_but_a_later_date_is() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,L,,BUY,1,2026-12-08,5.00,,,,Open,1.26,2026-12-18,{IC2},,L 2026-12-08\n\
             1,L,,BUY,1,2026-12-09,5.00,,,,Open,1.26,2026-12-18,{IC},,\n"
        );
        assert_eq!(refusal(&text, at(9, 10, 0)), None, "date-only on the day");
        assert_eq!(refusal(&text, at(8, 15, 0)).as_deref(), Some("2026-12-09"));
    }

    /// The as-of book applies a date-only close only from the next day, so on
    /// its own day the leg is shown open. A commit there must not go ahead
    /// against the whole file, where the row is already closed: it would
    /// work from a row the trader cannot see as closed (a pre-0.7 close here,
    /// which wrote no close instant).
    #[test]
    fn a_date_only_close_on_the_commit_day_is_later_activity() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,L,,BUY,1,2026-12-08,5.00,2026-12-10,6.00,,Closed,2.52,2026-12-18,{IC},,L 2026-12-08||2026-12-08 10:00:00\n\
             1,L,,BUY,1,2026-12-08,5.00,,,,Open,1.26,2026-12-18,{IC2},,L 2026-12-08||2026-12-08 10:00:00\n"
        );
        let end_of_day = Some("the end of 2026-12-10, a close with no time of day");
        assert_eq!(refusal(&text, at(10, 9, 30)).as_deref(), end_of_day);
        assert_eq!(refusal(&text, at(10, 16, 0)).as_deref(), end_of_day);
        assert_eq!(refusal(&text, at(9, 12, 0)).as_deref(), end_of_day);
        // From the next day the close is applied, in the book and the guard.
        assert_eq!(refusal(&text, at(11, 9, 30)), None);

        // A close instant on another date speaks for nothing: date-only.
        let odd = text.replace(
            "2.52,2026-12-18,SPXW261218P6500,,L 2026-12-08||2026-12-08 10:00:00",
            "2.52,2026-12-18,SPXW261218P6500,,L 2026-12-08||2026-12-08 10:00:00||2026-12-09 10:00:00",
        );
        assert_ne!(odd, text);
        assert_eq!(refusal(&odd, at(10, 15, 0)).as_deref(), end_of_day);
    }

    /// The reviewer's reproduction: a short closed date-only on 2026-08-26,
    /// looked at on 08-26 10:00 where the book shows it open, and bought back.
    /// Before the fix the plan appended a phantom long row instead.
    #[test]
    fn closing_a_leg_shown_open_by_a_date_only_close_is_refused_not_a_phantom() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,G,,SELL,1,2026-08-20,3.00,2026-08-26,1.50,,Closed,2.52,2026-09-18,SPXW260918P6300,,G 2026-08-20||2026-08-20 10:00:00\n\
             1,G,,BUY,1,2026-08-20,2.00,,,,Open,1.26,2026-09-18,SPXW260918P6200,,G 2026-08-20||2026-08-20 10:00:00\n"
        );
        let mut i = input(&text, vec![leg("SPXW260918P6300", 1, dec!(2))]);
        i.trade_ids = vec!["g-2026-08-20".into()];
        i.today = date(2026, 8, 26);
        i.instant = date(2026, 8, 26).and_hms_opt(9, 0, 0).unwrap();
        i.refuse_later_activity = true;
        assert!(matches!(
            plan(&i),
            Err(CommitError::LaterActivity { latest })
                if latest == "the end of 2026-08-26, a close with no time of day"
        ));
    }

    /// An expired close is dated its expiry with no clock time. On the expiry
    /// day the leg is not expired yet and the book shows it open — so a
    /// commit there is refused rather than adding a row against it (or, when
    /// it is the trade's only row, answering "trade is closed").
    #[test]
    fn an_expired_close_on_the_commit_day_is_later_activity() {
        for extra in [
            "",
            "1,F,,BUY,1,2026-08-20,2.00,,,,Open,1.26,2026-09-18,SPXW260918P6200,,F 2026-08-20||2026-08-20 10:00:00\n",
        ] {
            let text = format!(
                "{CANONICAL_HEADER}\n\
                 1,F,,BUY,1,2026-08-20,3.00,2026-08-28,0.00,,Closed,1.26,2026-08-28,SPXW260828P6400,,F 2026-08-20||2026-08-20 10:00:00\n{extra}"
            );
            let mut i = input(&text, vec![leg("SPXW260828P6400", -1, dec!(1))]);
            i.trade_ids = vec!["f-2026-08-20".into()];
            i.today = date(2026, 8, 28);
            i.instant = date(2026, 8, 28).and_hms_opt(9, 0, 0).unwrap();
            i.refuse_later_activity = true;
            assert!(
                matches!(&plan(&i), Err(CommitError::LaterActivity { latest })
                    if latest == "the end of 2026-08-28, a close with no time of day"),
                "{:?}",
                plan(&i)
            );
        }
    }

    /// The guard's contract: whenever it lets a commit through, the whole file
    /// (which the commit works from) and the as-of book at the commit's time
    /// (which the trader is looking at) agree trade for trade.
    #[test]
    fn when_the_guard_passes_the_file_and_the_as_of_book_agree() {
        let text = format!(
            "{CANONICAL_HEADER}\n\
             1,L,,BUY,1,2026-12-08,5.00,2026-12-10,6.00,,Closed,2.52,2026-12-18,{IC},,L 2026-12-08||2026-12-08 10:00:00||2026-12-10 15:00:00\n\
             1,L,,BUY,1,2026-12-08,5.00,2026-12-09,6.00,,Closed,2.52,2026-12-18,{IC2},,L 2026-12-08||2026-12-08 10:00:00\n\
             1,M,,SELL,1,2026-12-09,5.00,,,,Open,1.26,2026-12-18,{IC},,M 2026-12-09\n\
             1,N,,SELL,1,2026-12-10,5.00,,,,Open,1.26,2026-12-18,{IC2},,N 2026-12-10||2026-12-10 11:00:00\n"
        );
        let (rows, _, _) = sheet::parse_csv(&text, RowOrigin::Csv);
        let mut passed = 0;
        for day in 7..=12 {
            for (h, m) in [(9, 30), (10, 45), (11, 0), (14, 59), (15, 0), (16, 0)] {
                let (today, instant) = at(day, h, m);
                if later_activity(&rows, today, instant).is_some() {
                    continue;
                }
                passed += 1;
                let cut = legs::AsOf {
                    date: today,
                    local: instant,
                };
                let info = info_for(today);
                let (live, _) = legs::assemble(rows.clone(), &info, today);
                let (as_of, _) = legs::assemble_as_of(rows.clone(), &info, today, Some(&cut));
                assert_eq!(live, as_of, "at {instant}");
            }
        }
        // 12-10 15:00 onwards (the timed close) and every later day pass.
        assert!(passed >= 8, "{passed}");
    }

    #[test]
    fn without_the_flag_later_activity_is_not_checked() {
        let text = later_book();
        let mut i = input(&text, vec![leg(IC2, -1, dec!(7))]);
        i.trade_ids = vec!["l-2026-12-08".into()];
        let (today, instant) = at(5, 12, 0);
        i.today = today;
        i.instant = instant;
        assert!(plan(&i).is_ok());
        let err = CommitError::LaterActivity {
            latest: "2026-12-10 15:00:00".into(),
        };
        assert!(err.to_string().contains("2026-12-10 15:00:00"));
    }

    #[test]
    fn prices_keep_their_precision_and_two_decimal_floor() {
        assert_eq!(fmt_price(dec!(12.375)), "12.375");
        assert_eq!(fmt_price(dec!(4.9)), "4.90");
        assert_eq!(fmt_price(dec!(0)), "0.00");
        assert_eq!(fmt_price(dec!(5)), "5.00");
        assert_eq!(fmt_cents(dec!(1.255)), "1.26");
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use proptest::prelude::*;
    use rust_decimal_macros::dec;

    /// Three contracts, then units of the two products of the same group.
    const CODES: [&str; 5] = [
        "SPXW261218P6500",
        "SPXW261218P6400",
        "XSP261218P650",
        "SPX",
        "XSP",
    ];

    fn instrument(code: &str) -> Instrument {
        OptionContract::from_tos_code_any(code, 100)
            .map_or_else(|_| Instrument::units(code).unwrap(), Instrument::from)
    }

    #[derive(Debug, Clone)]
    struct Step {
        legs: Vec<(usize, i32, u32)>,
        mode: u8,
        name: u8,
    }

    fn step() -> impl Strategy<Value = Step> {
        (
            proptest::collection::vec((0usize..CODES.len(), -4i32..=4, 1u32..2000), 1..4),
            0u8..3,
            0u8..4,
        )
            .prop_map(|(legs, mode, name)| Step { legs, mode, name })
    }

    fn total_by_contract(rows: &[LegRow]) -> BTreeMap<String, i64> {
        let mut m = BTreeMap::new();
        for r in rows.iter().filter(|r| r.closed_on.is_none()) {
            *m.entry(r.contract.code()).or_insert(0i64) += i64::from(r.qty);
        }
        m.retain(|_, q| *q != 0);
        m
    }

    /// Expired (2026-12-04) SPXW and XSP contracts beside a live one; today
    /// is 2026-12-11. Every row of a contract opens at one price, so the
    /// realized P&L a close adds is known whatever lots it matches.
    const MIXED: [(&str, &str); 3] = [
        ("SPXW261204P6500", "5.00"),
        ("XSP261204P650", "0.50"),
        ("SPXW261218P6400", "3.00"),
    ];

    fn mixed_today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 11).unwrap()
    }

    /// `(trade 0|1, contract, |qty|)` rows; each (trade, contract) has one
    /// direction, `long[trade][contract]`, so a trade never nets a contract
    /// against itself.
    fn mixed_file(rows: &[(usize, usize, u32)], long: [[bool; 3]; 2]) -> String {
        use std::fmt::Write as _;
        let mut text = format!("{CANONICAL_HEADER}\n");
        for (t, c, q) in rows {
            let name = ["A", "B"][*t];
            let side = if long[*t][*c] { "BUY" } else { "SELL" };
            let (code, price) = MIXED[*c];
            let fees = Decimal::from(*q) * dec!(1.26);
            let expiry = OptionContract::from_tos_code_any(code, 100).unwrap().expiry;
            let _ = writeln!(
                text,
                "{},{name},,{side},{q},2026-11-20,{price},,,,Open,{fees},{expiry},{code},,{name} 2026-11-20||2026-11-20 10:00:00",
                t + 1
            );
        }
        text
    }

    fn realized(text: &str) -> Decimal {
        let (rows, _, _) = sheet::parse_csv(text, RowOrigin::Csv);
        let today = mixed_today();
        let (assembled, _) = legs::assemble(rows, &info_for(today), today);
        assembled.iter().map(|t| t.position.realized).sum()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Closing expired contracts, alone or beside live legs: an expired
        /// leg either closes completely (dated its expiry, no fee) or the
        /// whole commit is refused; the result reads back as the old
        /// positions plus the legs, the fee total grows by the plan's fees
        /// only, and realized P&L grows by exactly Σ (close − open) × qty ×
        /// 100 × the closed row's sign.
        #[test]
        fn expired_legs_only_close_dated_their_expiry_without_a_fee(
            rows in proptest::collection::vec((0usize..2, 0usize..3, 1u32..4), 1..8),
            long in proptest::array::uniform2(proptest::array::uniform3(any::<bool>())),
            legs in proptest::collection::vec((0usize..3, -6i32..=6, 0u32..1500), 1..4),
            name_it in any::<bool>(),
        ) {
            let text = mixed_file(&rows, long);
            let today = mixed_today();
            let mut netted: BTreeMap<usize, (i32, Decimal)> = BTreeMap::new();
            for (c, q, cents) in &legs {
                let e = netted.entry(*c).or_insert((0, Decimal::new(i64::from(*cents), 2)));
                e.0 += q;
            }
            let legs: Vec<CommitLeg> = netted
                .iter()
                .filter(|(_, (q, _))| *q != 0)
                .map(|(c, (q, p))| CommitLeg {
                    contract: OptionContract::from_tos_code_any(MIXED[*c].0, 100).unwrap().into(),
                    qty: *q,
                    price: *p,
                })
                .collect();
            prop_assume!(!legs.is_empty());
            let mut trade_ids: Vec<String> = rows
                .iter()
                .map(|(t, _, _)| format!("{}-2026-11-20", ["a", "b"][*t]))
                .collect();
            trade_ids.sort();
            trade_ids.dedup();

            // What the held rows can absorb, per contract, in the leg's
            // opposing direction.
            let opposing = |c: usize, qty: i32| -> u32 {
                rows.iter()
                    .filter(|(t, rc, _)| *rc == c && long[*t][c] == (qty < 0))
                    .map(|(_, _, q)| *q)
                    .sum()
            };
            let expired_overflow = netted.iter().any(|(c, (q, _))| {
                *q != 0 && *c < 2 && q.unsigned_abs() > opposing(*c, *q)
            });

            let input = CommitInput {
                text: &text,
                legs: legs.clone(),
                trade_ids,
                new_trade_name: name_it.then(|| "Fresh".to_string()),
                today,
                instant: today.and_hms_opt(9, 0, 0).unwrap(),
                fees: CommitFees { per_contract: dec!(1.26), per_contract_xsp: dec!(0.70), per_contract_other: dec!(0.65), per_share: Decimal::ZERO },
                refuse_later_activity: false,
            };
            let plan = match plan(&input) {
                Ok(plan) => plan,
                Err(CommitError::Invalid(why)) => {
                    // Refused: either an expired leg would open, or a live
                    // one has nowhere to open into.
                    if expired_overflow {
                        prop_assert!(why.contains("expired on 2026-12-04"), "{why}");
                    }
                    return Ok(());
                }
                Err(other) => return Err(TestCaseError::fail(other.to_string())),
            };
            prop_assert!(!expired_overflow, "an expired leg opened: {:?}", plan.lines);

            let expiry = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
            for line in &plan.lines {
                let gone = line.tos_code != MIXED[2].0;
                if gone {
                    prop_assert_eq!(line.action, LineAction::Close);
                    prop_assert_eq!(line.date, expiry);
                    prop_assert_eq!(line.fees, Decimal::ZERO);
                } else {
                    prop_assert_eq!(line.date, today);
                    prop_assert!(line.fees > Decimal::ZERO);
                }
            }

            let (old_rows, _, _) = sheet::parse_csv(&text, RowOrigin::Csv);
            let (new_rows, summary, _) = sheet::parse_csv(&plan.text, RowOrigin::Csv);
            prop_assert_eq!(summary.rows_skipped, 0);
            let mut expected = total_by_contract(&old_rows);
            for l in &legs {
                *expected.entry(l.contract.code()).or_insert(0) += i64::from(l.qty);
            }
            expected.retain(|_, q| *q != 0);
            prop_assert_eq!(total_by_contract(&new_rows), expected);
            for row in &new_rows {
                if let Some(closed) = row.closed_on {
                    let want = row.contract.expiry().filter(|e| *e < today).unwrap_or(today);
                    prop_assert_eq!(closed, want);
                }
            }
            let old_fees: Decimal = old_rows.iter().map(|r| r.fees).sum();
            let new_fees: Decimal = new_rows.iter().map(|r| r.fees).sum();
            prop_assert_eq!(new_fees, old_fees + plan.fees);

            let open_price = |code: &str| -> Decimal {
                MIXED.iter().find(|(c, _)| *c == code).unwrap().1.parse().unwrap()
            };
            let gained: Decimal = plan
                .lines
                .iter()
                .filter(|l| l.action == LineAction::Close)
                .map(|l| {
                    // A sell closes a long row: + (exit − entry).
                    let sign = if l.side == FillSide::Sell { Decimal::ONE } else { -Decimal::ONE };
                    sign * (l.price - open_price(&l.tos_code)) * Decimal::from(l.qty) * dec!(100)
                })
                .sum();
            prop_assert_eq!(realized(&plan.text), realized(&text) + gained);
        }

        /// Commit after commit, every result reads back as the old positions
        /// plus the legs; rows the commit did not touch are byte-identical;
        /// fee totals grow by exactly the plan's fees.
        #[test]
        fn commits_read_back_as_old_positions_plus_legs(
            steps in proptest::collection::vec(step(), 1..8),
            odd_file in any::<bool>(),
        ) {
            // Either the canonical LF file, or a CRLF one with a title row
            // above a reordered header that carries a column Wingspan does
            // not know and lacks Expiry and Structure.
            let mut text = if odd_file {
                "Title,,\r\nNotes,Key,#,Trade,Side,Qty,Opened,Open Price,Closed,Close Price,Fees,OCC Symbol,Status\r\n".to_string()
            } else {
                format!("{CANONICAL_HEADER}\n")
            };
            for (n, step) in steps.iter().enumerate() {
                let mut netted: BTreeMap<usize, (i32, Decimal)> = BTreeMap::new();
                for (c, q, cents) in &step.legs {
                    let e = netted.entry(*c).or_insert((0, Decimal::new(i64::from(*cents), 2)));
                    e.0 += q;
                }
                let legs: Vec<CommitLeg> = netted
                    .iter()
                    .filter(|(_, (q, _))| *q != 0)
                    .map(|(c, (q, p))| CommitLeg {
                        contract: instrument(CODES[*c]),
                        qty: *q,
                        price: *p,
                    })
                    .collect();
                if legs.is_empty() {
                    continue;
                }
                let (old_rows, _, _) = sheet::parse_csv(&text, RowOrigin::Csv);
                let old_ids = legs::trade_ids(&old_rows, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
                let mut distinct: Vec<String> = old_ids.clone();
                distinct.sort();
                distinct.dedup();
                let open_ids: Vec<String> = distinct
                    .iter()
                    .filter(|id| old_rows.iter().zip(&old_ids).any(|(r, i)| i == *id && r.closed_on.is_none()))
                    .cloned()
                    .collect();
                let mut input = CommitInput {
                    text: &text,
                    legs: legs.clone(),
                    trade_ids: Vec::new(),
                    new_trade_name: None,
                    today: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap(),
                    instant: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap().and_hms_opt(9, 0, 0).unwrap(),
                    fees: CommitFees { per_contract: dec!(1.26), per_contract_xsp: dec!(0.70), per_contract_other: dec!(0.65), per_share: Decimal::ZERO },
                    refuse_later_activity: false,
                };
                match step.mode {
                    0 => input.new_trade_name = Some(format!("N{n}x{}", step.name)),
                    1 => input.trade_ids = open_ids.clone(),
                    _ => {
                        input.trade_ids = open_ids.clone();
                        input.new_trade_name = Some(format!("M{n}x{}", step.name));
                    }
                }
                let plan = match plan(&input) {
                    Ok(plan) => plan,
                    // A refused request (nothing to open into, a clashing
                    // name) is fine; a header or read-back failure is not.
                    Err(CommitError::Invalid(_)) => continue,
                    Err(other) => return Err(TestCaseError::fail(other.to_string())),
                };

                let (new_rows, new_summary, _) = sheet::parse_csv(&plan.text, RowOrigin::Csv);
                prop_assert_eq!(new_summary.rows_skipped, 0);
                let mut expected = total_by_contract(&old_rows);
                for l in &legs {
                    *expected.entry(l.contract.code()).or_insert(0) += i64::from(l.qty);
                }
                expected.retain(|_, q| *q != 0);
                prop_assert_eq!(total_by_contract(&new_rows), expected);

                let old_fees: Decimal = old_rows.iter().map(|r| r.fees).sum();
                let new_fees: Decimal = new_rows.iter().map(|r| r.fees).sum();
                prop_assert_eq!(new_fees, old_fees + plan.fees);

                // Untouched records are verbatim: at most `rows_closed` old
                // records are missing from the new text.
                let old_lines: Vec<&str> = text.lines().collect();
                let missing = old_lines.iter().filter(|l| !plan.text.lines().any(|n| n == **l)).count();
                prop_assert!(missing <= plan.rows_closed, "missing {missing} > closed {}", plan.rows_closed);
                text = plan.text;
            }
        }
    }
}
