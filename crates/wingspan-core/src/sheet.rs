//! The Legs table parser: a Google-Sheet tab or CSV file, read into
//! source-agnostic [`crate::legs::LegRow`]s.
//!
//! This module is pure: no I/O, no clock, no filesystem. It reads whatever
//! bytes were already fetched (by the app layer) or loaded from disk (by a
//! CSV file import) and turns them into rows plus warnings. The parsing
//! rules are specified in `docs/DATA-FORMATS.md`'s "The Legs table" section;
//! that document is the authority for every rule below, and it is not
//! edited by this change.

use std::collections::BTreeMap;

use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::contract::{
    normalize_symbol, share_class, unit_noun, Instrument, OptionContract, SymbolError,
};
use crate::legs::{LegOrigin, LegRow};
use crate::statement::clean_decimal;
use crate::warning::Warning;

/// Which [`LegOrigin`] the parser stamps on each row it produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowOrigin {
    /// Rows fetched from a Google Sheet.
    Sheet,
    /// Rows read from a local CSV file.
    Csv,
}

/// How many columns [`Column::is_required`] answers `true` for — the count
/// a candidate header row has to resolve to be the header.
pub const REQUIRED_COLUMNS: usize = 4;

/// One logical column of the Legs table. `Trade`, `Side`, `Qty` and `Occ`
/// are required; `Opened` and `OpenPrice` are expected; the rest are
/// optional cross-checks or human labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Column {
    Trade,
    Side,
    Qty,
    Occ,
    Opened,
    OpenPrice,
    Closed,
    ClosePrice,
    Status,
    Fees,
    Mark,
    Expiry,
    InstanceNo,
    Key,
    Structure,
    Leg,
    Pnl,
}

impl Column {
    /// Canonical order, matching `docs/IPC.md`'s `columns_found` example
    /// for its first fourteen entries.
    pub const ALL: [Column; 17] = [
        Column::Trade,
        Column::Side,
        Column::Qty,
        Column::Occ,
        Column::Opened,
        Column::OpenPrice,
        Column::Closed,
        Column::ClosePrice,
        Column::Status,
        Column::Fees,
        Column::Mark,
        Column::Expiry,
        Column::InstanceNo,
        Column::Key,
        Column::Structure,
        Column::Leg,
        Column::Pnl,
    ];

    /// The header name this column is displayed/written as (e.g. in
    /// `columns_found`/`columns_missing`/`columns_absent`, and by
    /// `wingspan-cli export-legs`).
    #[must_use]
    pub fn display(self) -> &'static str {
        match self {
            Column::Trade => "Trade",
            Column::Side => "Side",
            Column::Qty => "Qty",
            Column::Occ => "OCC Symbol",
            Column::Opened => "Opened",
            Column::OpenPrice => "Open Price",
            Column::Closed => "Closed",
            Column::ClosePrice => "Close Price",
            Column::Status => "Status",
            Column::Fees => "Fees",
            Column::Mark => "Mark",
            Column::Expiry => "Expiry",
            Column::InstanceNo => "#",
            Column::Key => "Key",
            Column::Structure => "Structure",
            Column::Leg => "Leg",
            Column::Pnl => "P/L",
        }
    }

    /// Header names this column is recognised under, already run through
    /// [`normalise`].
    #[must_use]
    pub fn aliases(self) -> &'static [&'static str] {
        match self {
            Column::Trade => &["trade", "trade name", "name", "trade id"],
            Column::Side => &["side", "b s", "buy sell", "action"],
            Column::Qty => &["qty", "quantity", "contracts", "size"],
            Column::Occ => &[
                "occ symbol",
                "occ",
                "symbol",
                "tos code",
                "tos symbol",
                "option symbol",
            ],
            Column::Opened => &["opened", "open date", "entry date", "date opened"],
            Column::OpenPrice => &["open price", "entry price", "avg open"],
            Column::Closed => &["closed", "close date", "exit date"],
            Column::ClosePrice => &["close price", "exit price"],
            Column::Status => &["status", "state"],
            Column::Fees => &["fees", "commissions", "commissions fees", "fees comm"],
            Column::Mark => &["mark", "last", "current price"],
            Column::Expiry => &[
                "expiry",
                "expiration",
                "exp",
                "exp date",
                "expiry date",
                "expiration date",
                "expires",
            ],
            Column::InstanceNo => &["#", "no", "trade no", "trade #"],
            Column::Key => &["key", "lot key", "row key"],
            Column::Structure => &["structure", "strategy"],
            Column::Leg => &["leg", "description", "leg description"],
            Column::Pnl => &["p l", "pnl"],
        }
    }

    /// `Trade`, `Side`, `Qty`, `OCC Symbol` — a header missing one of these
    /// refuses the whole import. Keep [`REQUIRED_COLUMNS`] in step.
    #[must_use]
    pub fn is_required(self) -> bool {
        matches!(
            self,
            Column::Trade | Column::Side | Column::Qty | Column::Occ
        )
    }

    /// `Opened`, `Open Price` — absent (or entirely blank) is accepted with
    /// one `sheet_column_absent` each.
    #[must_use]
    pub fn is_expected(self) -> bool {
        matches!(self, Column::Opened | Column::OpenPrice)
    }
}

/// What a Legs table holds, as `probe_trade_source` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct SheetSummary {
    pub columns_found: Vec<String>,
    pub columns_missing: Vec<String>,
    pub columns_absent: Vec<String>,
    pub columns_ignored: Vec<String>,
    pub rows: usize,
    pub legs: usize,
    pub rows_skipped: usize,
    /// 1-based record index of the header; 0 when no header was found.
    pub header_row: usize,
}

/// Lowercase; keep ASCII alphanumerics and `#`; collapse every run of other
/// characters into a single space; trim.
///
/// `docs/DATA-FORMATS.md` describes this as "every run of non-alphanumerics
/// collapsed to one space", but under that literal rule the documented
/// alias `#` normalises to the empty string and `trade #` collides with
/// `trade`. Keeping `#` alongside alphanumerics is the only rule that makes
/// the documented aliases (`#`, `trade #`) actually resolve — the doc's
/// phrasing is imprecise here, not a mismatch to fix by changing this code.
fn normalise(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '#' {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(lower);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Strip a single leading UTF-8 BOM, if present.
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

/// What one header record resolved to.
#[derive(Debug, Clone, Default)]
struct HeaderResolution {
    /// First occurrence of each logical column, by field index.
    found: BTreeMap<Column, usize>,
    /// Extra occurrences of an already-found column, in header order.
    duplicates: Vec<Column>,
    /// Raw trimmed text of header cells that resolved to nothing, in
    /// header order.
    ignored: Vec<String>,
}

/// Resolve one candidate header record. `is_first_record` gates the BOM
/// strip, which applies only to the very first field of the very first
/// record of the whole file (not necessarily this header, when a title
/// block sits above it).
fn resolve_header(record: &csv::StringRecord, is_first_record: bool) -> HeaderResolution {
    let mut resolution = HeaderResolution::default();
    for (i, raw_cell) in record.iter().enumerate() {
        let base = if is_first_record && i == 0 {
            strip_bom(raw_cell)
        } else {
            raw_cell
        };
        let norm = normalise(base);
        if norm.is_empty() {
            // Trailing empty header cells are normal; neither found nor
            // ignored.
            continue;
        }
        match Column::ALL
            .into_iter()
            .find(|c| c.aliases().iter().any(|a| *a == norm))
        {
            Some(col) => match resolution.found.entry(col) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(i);
                }
                std::collections::btree_map::Entry::Occupied(_) => {
                    resolution.duplicates.push(col);
                }
            },
            None => resolution.ignored.push(raw_cell.trim().to_string()),
        }
    }
    resolution
}

/// The trimmed cell text at `idx` in `rec`, or `""` when the column was not
/// found in the header or the row is short of it (the `csv` crate's
/// `flexible(true)` mode allows ragged rows).
fn cell<'a>(rec: &'a csv::StringRecord, idx: Option<&usize>) -> &'a str {
    idx.and_then(|&i| rec.get(i)).unwrap_or("").trim()
}

/// `true` when `col` is either absent from the header or present but blank
/// in every considered row.
fn column_all_blank(
    col: Column,
    considered: &[(u64, &csv::StringRecord)],
    found: &BTreeMap<Column, usize>,
) -> bool {
    match found.get(&col) {
        None => true,
        Some(&idx) => considered
            .iter()
            .all(|(_, rec)| rec.get(idx).unwrap_or("").trim().is_empty()),
    }
}

/// Try each of the Legs table's accepted date formats in order. Sheets
/// exports a column in its *display* format, so `7/14/2026` with no
/// leading zeros is the common case.
fn parse_date(cell: &str) -> Option<NaiveDate> {
    if cell.is_empty() {
        return None;
    }
    if let Ok(d) = NaiveDate::parse_from_str(cell, "%Y-%m-%d") {
        return Some(d);
    }
    // `%m/%d/%Y` and `%m/%d/%y` both cover `m/d/y`-shaped cells, but
    // chrono's `%Y` accepts any digit width when parsing — it would happily
    // read `7/14/26` as the literal year 26 before `%y` is ever tried. Every
    // date this table carries is in the 2000s, so the century is decided by
    // hand from how many digits the trailing token actually has, rather
    // than trusting chrono's format-string fallthrough to pick the right
    // one.
    let mut parts = cell.splitn(3, '/');
    if let (Some(m), Some(d), Some(y)) = (parts.next(), parts.next(), parts.next()) {
        if y.len() >= 4 {
            if let Ok(date) = NaiveDate::parse_from_str(cell, "%m/%d/%Y") {
                return Some(date);
            }
        } else if !y.is_empty() && y.chars().all(|c| c.is_ascii_digit()) {
            if let (Ok(month), Ok(day), Ok(year)) =
                (m.parse::<u32>(), d.parse::<u32>(), y.parse::<i32>())
            {
                if let Some(date) = NaiveDate::from_ymd_opt(year + 2000, month, day) {
                    return Some(date);
                }
            }
        }
    }
    NaiveDate::parse_from_str(cell, "%b %d %Y").ok()
}

/// Pick the header among the first five records: the first that resolves
/// every required column, else the best candidate (the most required columns
/// resolved, ties to the earliest) so the report can still say *which*
/// column is missing. `records` must be non-empty. The bool is whether every
/// required column resolved.
fn scan_header(records: &[csv::StringRecord]) -> (usize, HeaderResolution, bool) {
    let mut best: Option<(usize, HeaderResolution, usize)> = None;
    for (idx, record) in records.iter().enumerate().take(5) {
        let res = resolve_header(record, idx == 0);
        let resolved = Column::ALL
            .into_iter()
            .filter(|c| c.is_required())
            .filter(|c| res.found.contains_key(c))
            .count();
        if resolved == REQUIRED_COLUMNS {
            return (idx, res, true);
        }
        if best.as_ref().is_none_or(|(_, _, most)| resolved > *most) {
            best = Some((idx, res, resolved));
        }
    }
    best.map_or_else(
        || (0, HeaderResolution::default(), false),
        |(idx, res, _)| (idx, res, false),
    )
}

/// Where the header sits and which field each logical column is in — what
/// the commit writer needs to put a cell where [`parse_csv`] will read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderLayout {
    /// 0-based index into the record list ([`read_records`]).
    pub index: usize,
    /// The header record's field count: appended rows are this wide.
    pub width: usize,
    /// First occurrence of each logical column, by field index — the one
    /// the parser reads.
    pub columns: BTreeMap<Column, usize>,
}

/// The records [`parse_csv`] sees, read with exactly its reader
/// configuration (`has_headers(false)`, `flexible(true)`). A `LegRow`'s
/// `origin.row()` is the 1-based index into this list.
#[must_use]
pub fn read_records(text: &str) -> Vec<csv::StringRecord> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes())
        .records()
        .filter_map(Result::ok)
        .collect()
}

/// The header [`parse_csv`] would use, when it resolves every required
/// column; `None` otherwise.
#[must_use]
pub fn locate_header(records: &[csv::StringRecord]) -> Option<HeaderLayout> {
    if records.is_empty() {
        return None;
    }
    let (index, resolution, ok) = scan_header(records);
    ok.then(|| HeaderLayout {
        index,
        width: records[index].len(),
        columns: resolution.found,
    })
}

/// Parse a Legs table (a Google-Sheet tab exported to CSV, or a CSV file
/// with the same columns) into source-agnostic leg rows. See
/// `docs/DATA-FORMATS.md`'s "The Legs table" for the full rule set; this
/// function implements it directly, in the same order the doc lists it.
#[must_use]
pub fn parse_csv(text: &str, origin: RowOrigin) -> (Vec<LegRow>, SheetSummary, Vec<Warning>) {
    let mut warnings: Vec<Warning> = Vec::new();
    let mut summary = SheetSummary::default();

    let records = read_records(text);

    if records.is_empty() {
        for col in Column::ALL.into_iter().filter(|c| c.is_required()) {
            warnings.push(Warning::SheetColumnMissing {
                column: col.display().into(),
            });
            summary.columns_missing.push(col.display().into());
        }
        return (Vec::new(), summary, warnings);
    }

    // Scan the first five records for the one that resolves every required
    // column. When none does, the import is refused — but the report still
    // has to say *which* column is missing, so the fallback is the best
    // candidate of the five (the most required columns resolved, ties to the
    // earliest) rather than record 0.
    //
    // Record 0 is very often not the header at all: a sheet with a title
    // block above its header (`fixtures/sheets/legs-sample.csv` has one)
    // would otherwise report the title row's cells as `columns_ignored`, no
    // `columns_found`, and all four required columns missing — naming three
    // columns the sheet plainly carries. The probe panel is the one place a
    // user learns what is wrong with a paste; it must not describe the wrong
    // row.
    let (header_idx, resolution, header_ok) = scan_header(&records);

    summary.header_row = header_idx + 1;

    if header_idx > 0 {
        warnings.push(Warning::SheetHeaderOffset {
            row: header_idx as u64 + 1,
        });
    }
    for col in &resolution.duplicates {
        warnings.push(Warning::SheetDuplicateColumn {
            column: col.display().into(),
        });
    }

    for col in Column::ALL {
        if resolution.found.contains_key(&col) {
            summary.columns_found.push(col.display().into());
        }
    }
    summary.columns_ignored.clone_from(&resolution.ignored);

    if !header_ok {
        for col in Column::ALL.into_iter().filter(|c| c.is_required()) {
            if !resolution.found.contains_key(&col) {
                warnings.push(Warning::SheetColumnMissing {
                    column: col.display().into(),
                });
                summary.columns_missing.push(col.display().into());
            }
        }
        return (Vec::new(), summary, warnings);
    }

    let found = resolution.found;

    // Two passes are needed: an entirely-blank expected column must become
    // one `sheet_column_absent`, not one per row, so the "is this column
    // blank everywhere" question is answered before the row loop uses it.
    let considered: Vec<(u64, &csv::StringRecord)> = records
        .iter()
        .enumerate()
        .skip(header_idx + 1)
        .filter(|(_, rec)| rec.iter().any(|f| !f.trim().is_empty()))
        .map(|(i, rec)| (i as u64 + 1, rec))
        .collect();
    summary.rows = considered.len();

    let opened_all_blank = column_all_blank(Column::Opened, &considered, &found);
    let open_price_all_blank = column_all_blank(Column::OpenPrice, &considered, &found);
    let open_price_in_header = found.contains_key(&Column::OpenPrice);

    let unread = unread_option_fields(&records[header_idx], &found);

    let mut leg_rows: Vec<LegRow> = Vec::with_capacity(considered.len());

    for (row, rec) in considered.iter().copied() {
        let trade_cell = cell(rec, found.get(&Column::Trade));
        if trade_cell.is_empty() {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: format!("{} is blank", Column::Trade.display()),
            });
            continue;
        }
        let side_cell = cell(rec, found.get(&Column::Side));
        if side_cell.is_empty() {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: format!("{} is blank", Column::Side.display()),
            });
            continue;
        }
        let qty_cell = cell(rec, found.get(&Column::Qty));
        if qty_cell.is_empty() {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: format!("{} is blank", Column::Qty.display()),
            });
            continue;
        }
        let occ_cell = cell(rec, found.get(&Column::Occ));
        if occ_cell.is_empty() {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: format!("{} is blank", Column::Occ.display()),
            });
            continue;
        }

        let side_sign: i32 = match side_cell.to_ascii_lowercase().as_str() {
            "buy" | "b" | "bot" | "bought" | "bto" | "btc" => 1,
            "sell" | "s" | "sld" | "sold" | "sto" | "stc" => -1,
            _ => {
                warnings.push(Warning::SheetRowSkipped {
                    row,
                    reason: format!("unreadable side {side_cell:?}"),
                });
                continue;
            }
        };

        let Some(qty_raw) = clean_decimal(qty_cell) else {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: "unreadable quantity".to_string(),
            });
            continue;
        };
        let instrument = read_instrument(occ_cell);
        // An option row's fraction is dropped, as it always was; dropping a
        // share's would change what is held.
        if let Ok(Instrument::Units(symbol)) = &instrument {
            if !qty_raw.fract().is_zero() {
                warnings.push(Warning::SheetRowSkipped {
                    row,
                    reason: format!(
                        "a {} quantity must be a whole number, not {qty_cell}",
                        unit_noun(symbol, 1)
                    ),
                });
                continue;
            }
        }
        let qty_trunc = qty_raw.trunc();
        let Some(magnitude) = qty_trunc.abs().to_i32().filter(|m| *m != 0) else {
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: "quantity is zero".to_string(),
            });
            continue;
        };
        let qty = side_sign * magnitude;
        // Only an EXPLICITLY signed cell makes a claim about direction. The
        // tracker writes `Qty` unsigned and lets `Side` carry the sign, so a
        // bare `2` on a SELL row is the ordinary case, not a disagreement —
        // warning on it would put one `sheet_value_disagrees` on every short
        // leg in the book and drown the real cross-checks.
        if let Some(cell_sign) = explicit_sign(qty_cell) {
            if cell_sign != side_sign {
                warnings.push(Warning::SheetValueDisagrees {
                    row,
                    column: "Qty".into(),
                    sheet: qty_cell.to_string(),
                    derived: qty.to_string(),
                });
            }
        }

        // The root names the underlying (`SPX`/`SPXW` -> SPX, `XSP` -> XSP,
        // `AAPL` -> AAPL).
        let contract = match instrument {
            Ok(instrument) => instrument,
            Err(reason) => {
                warnings.push(Warning::SheetRowSkipped { row, reason });
                continue;
            }
        };
        let contract_str = contract.code();
        let expiry_cell = cell(rec, found.get(&Column::Expiry));
        if contract.as_units().is_some() && !expiry_cell.is_empty() {
            // More likely an option code cut short than shares.
            warnings.push(Warning::SheetRowSkipped {
                row,
                reason: format!("{contract_str} names no option but the row has an Expiry"),
            });
            continue;
        }
        if contract.as_units().is_some() {
            // The same, in columns the parser does not otherwise read.
            if let Some((_, header, _)) = unread
                .iter()
                .find(|(i, _, field)| field.is_filled(cell(rec, Some(i))))
            {
                warnings.push(Warning::SheetRowSkipped {
                    row,
                    reason: format!(
                        "{contract_str} names no option but the row has a value under {header:?}"
                    ),
                });
                continue;
            }
        }

        let closed_date = parse_date(cell(rec, found.get(&Column::Closed)));
        let open_price = clean_decimal(cell(rec, found.get(&Column::OpenPrice)));
        let close_price = clean_decimal(cell(rec, found.get(&Column::ClosePrice)));
        let status_cell = cell(rec, found.get(&Column::Status));
        let status = (!status_cell.is_empty()).then(|| status_cell.to_string());
        let fees = clean_decimal(cell(rec, found.get(&Column::Fees)))
            .unwrap_or(Decimal::ZERO)
            .abs();
        let mark = clean_decimal(cell(rec, found.get(&Column::Mark)));
        let structure_cell = cell(rec, found.get(&Column::Structure));
        let structure = (!structure_cell.is_empty()).then(|| structure_cell.to_string());
        let leg_cell = cell(rec, found.get(&Column::Leg));
        let label = (!leg_cell.is_empty()).then(|| leg_cell.to_string());
        let sheet_pnl = clean_decimal(cell(rec, found.get(&Column::Pnl)));

        let instance_no = clean_decimal(cell(rec, found.get(&Column::InstanceNo))).and_then(|d| {
            let t = d.trunc();
            if t > Decimal::ZERO {
                t.to_u32()
            } else {
                None
            }
        });

        let key_cell = cell(rec, found.get(&Column::Key));
        let mut instance: Option<NaiveDate> = None;
        let mut instant: Option<NaiveDateTime> = None;
        let mut closed_instant: Option<NaiveDateTime> = None;
        if !key_cell.is_empty() {
            if let Some(field0) = key_cell.split('|').next() {
                if let Some((_, date_part)) = field0.trim().rsplit_once(char::is_whitespace) {
                    instance = NaiveDate::parse_from_str(date_part.trim(), "%Y-%m-%d").ok();
                }
            }
            if let Some(field2) = key_cell.split('|').nth(2) {
                instant = NaiveDateTime::parse_from_str(field2.trim(), "%Y-%m-%d %H:%M:%S").ok();
            }
            // Field 4: the close's own instant, written by a commit that
            // closed the row (`docs/DATA-FORMATS.md`, "Writing rows"). Absent
            // or unreadable, the close stays date-only — never a warning: a
            // short or odd Key is a human's, and says nothing wrong.
            if let Some(field4) = key_cell.split('|').nth(4) {
                closed_instant =
                    NaiveDateTime::parse_from_str(field4.trim(), "%Y-%m-%d %H:%M:%S").ok();
            }
        }

        let opened_on = parse_date(cell(rec, found.get(&Column::Opened)))
            .or(instance)
            .or(closed_date);

        if open_price_in_header && !open_price_all_blank && open_price.is_none() {
            warnings.push(Warning::SheetLegUnpriced {
                row,
                trade: trade_cell.to_string(),
                contract: contract_str.clone(),
            });
        }

        if closed_date.is_some() && close_price.is_none() {
            warnings.push(Warning::SheetClosePriceMissing {
                row,
                trade: trade_cell.to_string(),
                contract: contract_str.clone(),
            });
        }

        if let (Some(expiry_date), Some(expiry)) = (parse_date(expiry_cell), contract.expiry()) {
            if expiry_date != expiry {
                warnings.push(Warning::SheetValueDisagrees {
                    row,
                    column: "Expiry".into(),
                    sheet: expiry_cell.to_string(),
                    derived: expiry.to_string(),
                });
            }
        }

        let derived_status = if closed_date.is_some() && close_price.is_some() {
            "Closed"
        } else {
            "Open"
        };
        if !status_cell.is_empty() && !status_cell.eq_ignore_ascii_case(derived_status) {
            warnings.push(Warning::SheetValueDisagrees {
                row,
                column: "Status".into(),
                sheet: status_cell.to_string(),
                derived: derived_status.to_string(),
            });
        }

        if let (Some(sheet_pnl_val), Some(open)) = (sheet_pnl, open_price) {
            let sign = Decimal::from(qty.signum());
            let mult = Decimal::from(contract.multiplier());
            let n = Decimal::from(magnitude);
            let computed = if let Some(close) = close_price {
                Some((close - open) * n * mult * sign - fees)
            } else {
                mark.map(|m| (m - open) * n * mult * sign - fees)
            };
            if let Some(computed) = computed {
                if (sheet_pnl_val - computed).abs() > Decimal::new(1, 2) {
                    warnings.push(Warning::SheetPnlDisagreement {
                        row,
                        sheet: sheet_pnl_val,
                        computed,
                    });
                }
            }
        }

        let origin_tag = match origin {
            RowOrigin::Sheet => LegOrigin::Sheet { row },
            RowOrigin::Csv => LegOrigin::Csv { row },
        };

        leg_rows.push(LegRow {
            trade: trade_cell.to_string(),
            instance_no,
            instance,
            contract,
            qty,
            opened_on,
            open_price,
            closed_on: closed_date,
            close_price,
            status,
            fees,
            mark,
            structure,
            label,
            origin: origin_tag,
            sheet_pnl,
            instant,
            closed_instant,
        });
    }

    // A header with no data row is an empty book, not a book of blank
    // columns: there is nothing for "all blank" to describe yet.
    let opened_all_blank = opened_all_blank && summary.rows > 0;
    let open_price_all_blank = open_price_all_blank && summary.rows > 0;
    if opened_all_blank {
        warnings.push(Warning::SheetColumnAbsent {
            column: Column::Opened.display().into(),
        });
        summary.columns_absent.push(Column::Opened.display().into());
    }
    if open_price_all_blank {
        warnings.push(Warning::SheetColumnAbsent {
            column: Column::OpenPrice.display().into(),
        });
        summary
            .columns_absent
            .push(Column::OpenPrice.display().into());
    }

    summary.legs = leg_rows.len();
    summary.rows_skipped = summary.rows - summary.legs;

    (leg_rows, summary, warnings)
}

/// What an unread column says about a row, when it describes an option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionField {
    /// An expiry or a strike: any value at all.
    Term,
    /// `Type`, `Put/Call`: only a value naming a right (`Stock` does not).
    Right,
}

impl OptionField {
    fn is_filled(self, cell: &str) -> bool {
        match self {
            Self::Term => !is_placeholder(cell) && clean_decimal(cell).is_none_or(|d| !d.is_zero()),
            Self::Right => matches!(
                cell.to_ascii_lowercase().as_str(),
                "call" | "calls" | "c" | "put" | "puts" | "p"
            ),
        }
    }
}

/// The header's columns that hold an option's own terms but are not read:
/// field index, header text and what a value there means. An option written
/// as `SPX` beside a strike and a right must never load as units of SPX.
fn unread_option_fields<'a>(
    header: &'a csv::StringRecord,
    found: &BTreeMap<Column, usize>,
) -> Vec<(usize, &'a str, OptionField)> {
    header
        .iter()
        .enumerate()
        .filter(|(i, _)| !found.values().any(|used| used == i))
        .filter_map(|(i, raw)| {
            let name = normalise(raw);
            let has = |test: fn(&str) -> bool| name.split(' ').any(test);
            let field = if has(|w| w.starts_with("expir") || w.starts_with("strike") || w == "exp")
            {
                OptionField::Term
            } else if name == "c p"
                || name == "p c"
                || has(|w| matches!(w, "type" | "right" | "put" | "call"))
            {
                OptionField::Right
            } else {
                return None;
            };
            Some((i, raw.trim(), field))
        })
        .collect()
}

/// Whether a cell is empty or says it is.
fn is_placeholder(cell: &str) -> bool {
    matches!(
        cell.to_ascii_uppercase().as_str(),
        "" | "-" | "--" | "N/A" | "NA" | "NONE"
    )
}

/// Whether a digit-free symbol cell may name an underlying. Words a table
/// uses for something else do not (a few are also tickers: their options
/// still load, their shares do not), and a separator only counts in a share
/// class the app knows (`BRK.B`), which `N/A` is not.
fn may_name_units(cell: &str) -> bool {
    let word = cell.to_ascii_uppercase();
    if is_placeholder(cell)
        || matches!(
            word.as_str(),
            "TOTAL" | "CASH" | "CALL" | "CALLS" | "PUT" | "PUTS"
        )
    {
        return false;
    }
    // A leading `/` is a future, which has a sentence of its own.
    !word.trim_start_matches('/').contains(['.', '/', '-'])
        || normalize_symbol(cell).is_ok_and(|symbol| share_class(&symbol).is_some())
}

/// What an `OCC Symbol` cell names, or why the row is skipped.
///
/// Tried in order: a TOS code, a 21-character OSI symbol, then a bare symbol
/// (`AAPL`, `SPX`) meaning units of the underlying itself. A cell holding a
/// digit is never read as a bare symbol, so a damaged option code cannot
/// become shares.
fn read_instrument(cell: &str) -> Result<Instrument, String> {
    let tos_err = match OptionContract::from_tos_code_any(cell, 100) {
        Ok(contract) => return Ok(contract.into()),
        Err(err) => err,
    };
    if cell.chars().count() == 21 {
        if let Ok(contract) = OptionContract::from_osi_any(cell, 100) {
            return Ok(contract.into());
        }
    }
    if !cell.chars().any(|c| c.is_ascii_digit()) && may_name_units(cell) {
        match Instrument::units(cell) {
            Ok(units) => return Ok(units),
            Err(SymbolError::Unsupported(why)) => return Err(why),
            Err(SymbolError::Malformed(_)) => {}
        }
    }
    Err(format!("not a supported option symbol: {tos_err}"))
}

/// The sign a `Qty` cell states *out loud*, or `None` when it states none.
///
/// `-2` and `(2)` claim short, `+2` claims long, and a bare `2` claims
/// nothing at all — `Side` is what signs it. Used only for the
/// `sheet_value_disagrees` cross-check; the magnitude is read the same way
/// either way.
fn explicit_sign(cell: &str) -> Option<i32> {
    let cell = cell.trim();
    if cell.starts_with('-') {
        Some(-1)
    } else if cell.starts_with('+') {
        Some(1)
    } else if cell.starts_with('(') && cell.ends_with(')') {
        Some(-1)
    } else {
        None
    }
}
