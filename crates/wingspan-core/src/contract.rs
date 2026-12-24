//! Option contract identity: root, expiry, settlement, strike, right.
//!
//! Settlement rules: SPX AM-settled contracts stop trading the prior day and
//! settle at the open (09:30 ET); PM/weekly contracts settle at the close
//! (16:00 ET). Settlement/root must come from the OPRA code or the
//! `(Weeklys)`/`[AM]` order tokens — never inferred from the calendar
//! (SPXW260821P5875 expires on a third Friday yet is PM/weekly).
//!
//! # XSP, and pricing proxies
//!
//! XSP (Cboe Mini-SPX) is one tenth of SPX: root `XSP` (there is no `XSPW`),
//! always PM-settled, multiplier 100. An XSP contract with a quote of its own
//! is priced off that quote (`wingspan-pricing`'s product market). One without
//! is *priced as* the SPXW contract at ten times the strike with every price
//! scaled by 0.1 and the same vol — exact by BSM homogeneity,
//! `price(S/10, K) = price(S, 10K)/10`. That pair is the contract's
//! [`pricing_proxy`](OptionContract::pricing_proxy); the [`index_proxy`]
//! table is the extension point. Either way XSP belongs to the `SPX`
//! *group* ([`group_of`]): one price axis, one spot.
//!
//! # Any optionable symbol
//!
//! The `ROOTS` table lists the index roots. Every other well-formed symbol that is
//! not reserved is an **equity root**: underlying = root, PM-settled,
//! multiplier 100. Symbols whose contracts settle by rules Wingspan does not
//! model (VIX, OEX, futures, …) are reserved and refused by name rather than
//! mispriced; adjusted roots (`AAPL1`) carry a digit and are refused by
//! shape. [`normalize_symbol`] is the only entry rule for typed symbols.

use std::borrow::Cow;

use chrono::{DateTime, NaiveDate, TimeZone};
use chrono_tz::America::New_York;
use chrono_tz::Tz;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Call or put.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Right {
    Call,
    Put,
}

impl Right {
    #[must_use]
    pub fn code(self) -> char {
        match self {
            Right::Call => 'C',
            Right::Put => 'P',
        }
    }
}

/// AM (open) or PM (close) settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Settlement {
    Am,
    Pm,
}

/// A single listed option contract.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OptionContract {
    /// Underlying index/equity symbol as quoted (e.g. `SPX`).
    pub underlying: String,
    /// OPRA root (e.g. `SPX`, `SPXW`).
    pub root: String,
    pub expiry: NaiveDate,
    pub settlement: Settlement,
    pub strike: Decimal,
    pub right: Right,
    /// Contract multiplier (100 for SPX).
    pub multiplier: u32,
}

impl OptionContract {
    /// OSI symbol: root space-padded to 6, `yymmdd`, right, strike x 1000
    /// zero-padded to 8 — e.g. `SPX   270219P07325000`.
    #[must_use]
    pub fn to_osi(&self) -> String {
        let strike_milli = (self.strike * Decimal::from(1000)).normalize();
        format!(
            "{:<6}{}{}{:08}",
            self.root,
            self.expiry.format("%y%m%d"),
            self.right.code(),
            strike_milli.mantissa() / 10i128.pow(strike_milli.scale())
        )
    }

    /// TOS statement code, e.g. `SPXW260821P5875` (strike without trailing
    /// zeros; fractional strikes keep their decimals).
    #[must_use]
    pub fn to_tos_code(&self) -> String {
        format!(
            "{}{}{}{}",
            self.root,
            self.expiry.format("%y%m%d"),
            self.right.code(),
            self.strike.normalize()
        )
    }

    /// Parse a TOS statement code such as `SPXW260821P5875` or
    /// `SPX270219C7325.5`. Settlement is derived from the root via
    /// [`settlement_for_root`].
    pub fn from_tos_code(code: &str, underlying: &str, multiplier: u32) -> Result<Self, String> {
        let code = code.trim();
        // Statement cells reach us through `String::from_utf8_lossy`, so a
        // corrupted byte arrives as a 3-byte U+FFFD. Codes are ASCII, and
        // insisting on that up front keeps every index below on a char
        // boundary.
        if !code.is_ascii() {
            return Err(format!("non-ASCII characters in TOS code {code:?}"));
        }
        let root_len = code
            .find(|c: char| c.is_ascii_digit())
            .ok_or_else(|| format!("no digits in TOS code {code:?}"))?;
        let (root, rest) = code.split_at(root_len);
        if rest.len() < 8 {
            return Err(format!("TOS code too short: {code:?}"));
        }
        let (date_s, rest) = rest.split_at(6);
        let expiry = NaiveDate::parse_from_str(date_s, "%y%m%d")
            .map_err(|e| format!("bad expiry in {code:?}: {e}"))?;
        let right = match rest.as_bytes()[0] {
            b'C' => Right::Call,
            b'P' => Right::Put,
            other => return Err(format!("bad right {:?} in {code:?}", other as char)),
        };
        let strike: Decimal = rest[1..]
            .parse()
            .map_err(|e| format!("bad strike in {code:?}: {e}"))?;
        if strike <= Decimal::ZERO {
            return Err(format!("strike must be positive in {code:?}"));
        }
        let settlement = settlement_for_root(underlying, root)
            .ok_or_else(|| format!("unknown settlement for root {root:?}"))?;
        Ok(Self {
            underlying: underlying.to_string(),
            root: root.to_string(),
            expiry,
            settlement,
            strike,
            right,
            multiplier,
        })
    }

    /// [`from_tos_code`](Self::from_tos_code) with the underlying taken from
    /// the root via [`underlying_of_root`] (`SPX`/`SPXW` -> SPX, `XSP` ->
    /// XSP, `AAPL` -> AAPL). A root no rule accepts is
    /// `Err("unknown option root …")`.
    pub fn from_tos_code_any(code: &str, multiplier: u32) -> Result<Self, String> {
        let trimmed = code.trim();
        let root = trimmed
            .split(|c: char| c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        match underlying_of_root(root) {
            Some(underlying) => Self::from_tos_code(code, &underlying, multiplier),
            None => Err(format!(
                "unknown option root {root:?} in {trimmed:?}{}",
                refusal_suffix(root)
            )),
        }
    }

    /// [`from_osi`](Self::from_osi) with the underlying taken from the root
    /// via [`underlying_of_root`]. A root no rule knows is
    /// `Err("unknown option root …")`.
    pub fn from_osi_any(code: &str, multiplier: u32) -> Result<Self, String> {
        if !code.is_ascii() {
            return Err(format!("non-ASCII characters in OSI code {code:?}"));
        }
        let root = code.get(..6).unwrap_or(code).trim();
        match underlying_of_root(root) {
            Some(underlying) => Self::from_osi(code, &underlying, multiplier),
            None => Err(format!(
                "unknown option root {root:?} in OSI code {code:?}{}",
                refusal_suffix(root)
            )),
        }
    }

    /// Parse a fixed-width 21-character OSI symbol (`SPX   270219P07325000`):
    /// root space-padded to 6, `yymmdd`, right, strike x 1000 zero-padded to 8.
    /// The exact inverse of [`to_osi`](Self::to_osi).
    pub fn from_osi(code: &str, underlying: &str, multiplier: u32) -> Result<Self, String> {
        // OSI codes are ASCII; a corrupted byte arrives as a 3-byte U+FFFD via
        // `String::from_utf8_lossy`, and insisting on ASCII up front keeps
        // every index below on a char boundary.
        if !code.is_ascii() {
            return Err(format!("non-ASCII characters in OSI code {code:?}"));
        }
        // The root is left-aligned and its padding is on the right, so only
        // the trailing whitespace is trimmed.
        let code = code.trim_end();
        if code.len() != 21 {
            return Err(format!(
                "OSI code must be 21 characters wide, got {}: {code:?}",
                code.len()
            ));
        }
        let root = code[0..6].trim_end();
        if root.is_empty() || !root.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(format!("bad root in OSI code {code:?}"));
        }
        let expiry = NaiveDate::parse_from_str(&code[6..12], "%y%m%d")
            .map_err(|e| format!("bad expiry in OSI code {code:?}: {e}"))?;
        let right = match code.as_bytes()[12] {
            b'C' => Right::Call,
            b'P' => Right::Put,
            other => {
                return Err(format!(
                    "bad right {:?} in OSI code {code:?}",
                    other as char
                ))
            }
        };
        let strike_field = &code[13..21];
        if !strike_field.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("bad strike in OSI code {code:?}"));
        }
        let milli: u64 = strike_field
            .parse()
            .map_err(|e| format!("bad strike in OSI code {code:?}: {e}"))?;
        let strike = (Decimal::from(milli) / Decimal::from(1000)).normalize();
        if strike <= Decimal::ZERO {
            return Err(format!("strike must be positive in OSI code {code:?}"));
        }
        let settlement = settlement_for_root(underlying, root)
            .ok_or_else(|| format!("unknown settlement for root {root:?}"))?;
        Ok(Self {
            underlying: underlying.to_string(),
            root: root.to_string(),
            expiry,
            settlement,
            strike,
            right,
            multiplier,
        })
    }

    /// The contract this one is priced as, and the factor every *price*
    /// (bid/ask/mark/last/model value) of the proxy is multiplied by.
    ///
    /// An SPX contract is its own proxy: `(Borrowed(self), 1.0)`. An XSP
    /// contract is the SPX contract with underlying `SPX`, root `SPXW`,
    /// settlement PM, strike × 10 (exact in `Decimal`) and the same expiry,
    /// right and multiplier, at scale `0.1`. The vol is the proxy's,
    /// unscaled. Greeks bumped through the scaled value come out as 0.1 ×
    /// the proxy's in SPX points — ten XSP puts hedge like one SPX put.
    #[must_use]
    pub fn pricing_proxy(&self) -> (Cow<'_, OptionContract>, f64) {
        match index_proxy(&self.underlying) {
            None => (Cow::Borrowed(self), 1.0),
            Some((base, ratio)) => (
                Cow::Owned(OptionContract {
                    underlying: base.to_string(),
                    root: weekly_root(base),
                    expiry: self.expiry,
                    settlement: Settlement::Pm,
                    strike: (self.strike * Decimal::from(ratio)).normalize(),
                    right: self.right,
                    multiplier: self.multiplier,
                }),
                1.0 / f64::from(ratio),
            ),
        }
    }

    /// `pricing_proxy().0.into_owned()` — the contract a quote universe
    /// asks a provider for.
    #[must_use]
    pub fn proxy_contract(&self) -> OptionContract {
        self.pricing_proxy().0.into_owned()
    }

    /// Whether the underlying is priced through an [`index_proxy`] row
    /// (XSP), rather than quoted for itself.
    #[must_use]
    pub fn is_proxied(&self) -> bool {
        index_proxy(&self.underlying).is_some()
    }

    /// The instant the contract stops being exposed to the market:
    /// AM-settled -> 09:30 ET on the expiry date, PM-settled -> the close,
    /// 16:00 ET (13:00 ET on an early-close day; see [`crate::calendar`]).
    /// Only the instant follows the calendar — the settlement type is the
    /// contract's own.
    #[must_use]
    pub fn expiry_instant(&self) -> DateTime<Tz> {
        match self.settlement {
            Settlement::Am => New_York
                .from_local_datetime(&self.expiry.and_time(crate::calendar::am_settlement()))
                .single()
                .expect("09:30 ET is never ambiguous in America/New_York"),
            Settlement::Pm => crate::calendar::close_instant(self.expiry),
        }
    }
}

/// What a trade row or a fill is in: an option contract, or units of an
/// underlying itself — one share of a stock or ETF, one index unit (1 delta)
/// of SPX, XSP, NDX or RUT.
///
/// Untagged, so an option serialises exactly as its [`OptionContract`] does.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Instrument {
    Option(OptionContract),
    /// The product symbol: `AAPL`, `SPX`, `XSP`.
    Units(String),
}

impl Instrument {
    /// Units of `symbol`: whatever [`normalize_symbol`] accepts (`BRK.B` ->
    /// `BRKB`), except a weekly option root, which names no underlying.
    pub fn units(symbol: &str) -> Result<Self, SymbolError> {
        let product = normalize_symbol(symbol)?;
        let upper = symbol.trim().to_ascii_uppercase();
        let typed = upper.strip_prefix(['$', '^']).unwrap_or(&upper);
        if ROOTS
            .iter()
            .any(|(underlying, root, _)| *root == typed && *underlying != typed)
        {
            return Err(SymbolError::Unsupported(format!(
                "{typed} is an option root; write {product}"
            )));
        }
        Ok(Self::Units(product))
    }

    #[must_use]
    pub fn underlying(&self) -> &str {
        match self {
            Self::Option(contract) => &contract.underlying,
            Self::Units(symbol) => symbol,
        }
    }

    /// Dollars per point of price: the contract's own multiplier, 1 for units.
    #[must_use]
    pub fn multiplier(&self) -> u32 {
        match self {
            Self::Option(contract) => contract.multiplier,
            Self::Units(_) => 1,
        }
    }

    /// The `OCC Symbol` cell: the TOS option code, or the bare symbol.
    #[must_use]
    pub fn code(&self) -> String {
        match self {
            Self::Option(contract) => contract.to_tos_code(),
            Self::Units(symbol) => symbol.clone(),
        }
    }

    /// `None` for units, which never expire.
    #[must_use]
    pub fn expiry(&self) -> Option<NaiveDate> {
        self.as_option().map(|contract| contract.expiry)
    }

    #[must_use]
    pub fn as_option(&self) -> Option<&OptionContract> {
        match self {
            Self::Option(contract) => Some(contract),
            Self::Units(_) => None,
        }
    }

    #[must_use]
    pub fn as_units(&self) -> Option<&str> {
        match self {
            Self::Option(_) => None,
            Self::Units(symbol) => Some(symbol),
        }
    }
}

impl From<OptionContract> for Instrument {
    fn from(contract: OptionContract) -> Self {
        Self::Option(contract)
    }
}

/// `share`/`shares` for a stock or ETF, `unit`/`units` for an index.
#[must_use]
pub fn unit_noun(underlying: &str, qty: i64) -> &'static str {
    match (is_index(underlying), qty.unsigned_abs() == 1) {
        (true, true) => "unit",
        (true, false) => "units",
        (false, true) => "share",
        (false, false) => "shares",
    }
}

/// The underlying a fresh install opens on.
pub const DEFAULT_UNDERLYING: &str = "SPX";

/// Why a typed symbol was refused. Both variants carry the whole sentence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SymbolError {
    /// Not shaped like a symbol.
    #[error("{0}")]
    Malformed(String),
    /// A real symbol whose options Wingspan does not model.
    #[error("{0}")]
    Unsupported(String),
}

/// `(underlying, OPRA root, settlement)` — every index root the app knows,
/// each underlying's AM root (if any) before its PM one. Any other valid
/// symbol is an equity root (see [`settlement_for_root`]).
const ROOTS: &[(&str, &str, Settlement)] = &[
    ("SPX", "SPX", Settlement::Am),
    ("SPX", "SPXW", Settlement::Pm),
    ("XSP", "XSP", Settlement::Pm),
    ("NDX", "NDX", Settlement::Am),
    ("NDX", "NDXP", Settlement::Pm),
    ("RUT", "RUT", Settlement::Am),
    ("RUT", "RUTW", Settlement::Pm),
];

/// `(product, base, ratio)`: `product` is priced as `base` at `ratio` ×
/// the strike with prices ÷ `ratio`.
const INDEX_PROXIES: &[(&str, &str, u32)] = &[("XSP", "SPX", 10)];

/// Cash-settled index roots whose settlement rules differ from the ones
/// modeled here, and index-root look-alikes that are not listed products.
const RESERVED_INDEX: &[&str] = &[
    "VIX", "VIXW", "OEX", "XEO", "DJX", "MRUT", "XND", "XSPW", "XSPA", "XSPAM", "SPXPM", "SPXQ",
    "NDXA", "RUTQ",
];

/// Micro futures. `ES` and `NQ` are not here: without the slash they are
/// ordinary stock-shaped symbols (ES is a listed stock).
const RESERVED_FUTURES: &[&str] = &["MES", "MNQ", "MYM", "M2K"];

/// Share classes: `(OPRA root and underlying, base, class)`.
const SHARE_CLASSES: &[(&str, &str, &str)] = &[("BRKB", "BRK", "B"), ("BFB", "BF", "B")];

fn not_modeled(symbol: &str) -> String {
    format!(
        "{symbol} options are not supported: their settlement rules differ from what Wingspan models"
    )
}

fn is_future(symbol: &str) -> String {
    format!("{symbol} is a futures symbol; Wingspan models stock and index options")
}

/// The reason a root is refused by name, as a parenthesised suffix; empty for
/// one refused only by its shape.
fn refusal_suffix(root: &str) -> String {
    if RESERVED_INDEX.contains(&root) {
        format!(" ({})", not_modeled(root))
    } else if RESERVED_FUTURES.contains(&root) {
        format!(" ({})", is_future(root))
    } else {
        String::new()
    }
}

fn is_symbol_shaped(symbol: &str) -> bool {
    (1..=6).contains(&symbol.len()) && symbol.bytes().all(|b| b.is_ascii_uppercase())
}

/// A valid symbol that is neither an index root nor reserved: an equity.
fn is_equity(symbol: &str) -> bool {
    is_symbol_shaped(symbol)
        && !RESERVED_INDEX.contains(&symbol)
        && !RESERVED_FUTURES.contains(&symbol)
        && !ROOTS.iter().any(|(_, root, _)| *root == symbol)
}

/// The underlying a typed symbol names: trimmed, uppercased, one leading `$`
/// or `^` dropped, a share-class separator removed (`BRK.B`, `BRK/B`,
/// `BRK-B` -> `BRKB`), and a weekly index root mapped to its index (`SPXW`
/// -> `SPX`). `XSP` stays `XSP`; [`group_of`] gives its group.
///
/// The result always matches `^[A-Z]{1,6}$`, so it is safe in a URL and in a
/// file name.
pub fn normalize_symbol(raw: &str) -> Result<String, SymbolError> {
    let typed = raw.trim();
    let upper = typed.to_ascii_uppercase();
    let mut symbol = upper.strip_prefix(['$', '^']).unwrap_or(&upper).to_string();
    let malformed = || {
        // Echo only the head of a pasted novel.
        let head: String = typed.chars().take(24).collect();
        SymbolError::Malformed(format!(
            "{head:?} is not a symbol: use 1 to 6 letters, like AAPL"
        ))
    };
    if let Some(future) = symbol.strip_prefix('/') {
        let shaped = !future.is_empty()
            && future.len() <= 8
            && future.bytes().all(|b| b.is_ascii_alphanumeric());
        return Err(if shaped {
            SymbolError::Unsupported(is_future(future))
        } else {
            malformed()
        });
    }
    // `BRK.B`: one separator before a final single letter.
    let bytes = symbol.as_bytes();
    if bytes.len() >= 3
        && matches!(bytes[bytes.len() - 2], b'.' | b'/' | b'-')
        && bytes[bytes.len() - 1].is_ascii_uppercase()
    {
        symbol.remove(symbol.len() - 2);
    }
    // `M2K` carries a digit; refuse it by name before the shape check.
    if RESERVED_FUTURES.contains(&symbol.as_str()) {
        return Err(SymbolError::Unsupported(is_future(&symbol)));
    }
    if !is_symbol_shaped(&symbol) {
        return Err(malformed());
    }
    underlying_of_root(&symbol).ok_or_else(|| SymbolError::Unsupported(not_modeled(&symbol)))
}

/// The group an underlying belongs to: the index a proxied product is a
/// fraction of (`XSP` -> `SPX`), else itself. One group is one price axis.
#[must_use]
pub fn group_of(underlying: &str) -> &str {
    match index_proxy(underlying) {
        Some((base, _)) => base,
        None => underlying,
    }
}

/// Every underlying of `group`, the base first: `SPX` -> `[SPX, XSP]`,
/// `AAPL` -> `[AAPL]`.
#[must_use]
pub fn products_of(group: &str) -> Vec<String> {
    let base = group_of(group);
    std::iter::once(base)
        .chain(
            INDEX_PROXIES
                .iter()
                .filter(|(_, b, _)| *b == base)
                .map(|(product, _, _)| *product),
        )
        .map(str::to_string)
        .collect()
}

/// Whether the underlying is a cash index (`SPX`, `XSP`, `NDX`, `RUT`) rather
/// than a stock or ETF.
#[must_use]
pub fn is_index(underlying: &str) -> bool {
    ROOTS.iter().any(|(u, _, _)| *u == underlying)
}

/// The base and class of a share-class symbol: `BRKB` -> `Some(("BRK",
/// "B"))`, `AAPL` -> `None`. Providers spell the class differently (`BRK.B`,
/// `BRK/B`, `BRK-B`), the OPRA root is the joined form.
#[must_use]
pub fn share_class(underlying: &str) -> Option<(&'static str, &'static str)> {
    SHARE_CLASSES
        .iter()
        .find(|(symbol, _, _)| *symbol == underlying)
        .map(|(_, base, class)| (*base, *class))
}

/// The settlement of `root` as a root of `underlying`: the index table's row,
/// else PM when the two are the same equity symbol, else `None` (a root that
/// is not this underlying's, or a reserved or malformed one).
#[must_use]
pub fn settlement_for_root(underlying: &str, root: &str) -> Option<Settlement> {
    ROOTS
        .iter()
        .find(|(u, r, _)| *u == underlying && *r == root)
        .map(|(_, _, s)| *s)
        .or_else(|| (underlying == root && is_equity(root)).then_some(Settlement::Pm))
}

/// The underlying an OPRA root belongs to: `SPX`|`SPXW` -> `SPX`, `XSP` ->
/// `XSP`, `NDXP` -> `NDX`, `AAPL` -> `AAPL`; `None` for a reserved root
/// (`VIX`, `MES`) or one that is not a plain symbol (`AAPL1`).
#[must_use]
pub fn underlying_of_root(root: &str) -> Option<String> {
    ROOTS
        .iter()
        .find(|(_, r, _)| *r == root)
        .map(|(u, _, _)| (*u).to_string())
        .or_else(|| is_equity(root).then(|| root.to_string()))
}

/// Index products quoted as a fixed fraction of another index: `XSP` ->
/// `Some(("SPX", 10))` (one XSP is a tenth of an SPX), else `None`. The
/// table is the extension point; today it holds one row.
#[must_use]
pub fn index_proxy(underlying: &str) -> Option<(&'static str, u32)> {
    INDEX_PROXIES
        .iter()
        .find(|(product, _, _)| *product == underlying)
        .map(|(_, base, ratio)| (*base, *ratio))
}

impl Right {
    /// Parse `PUT`/`P`/`CALL`/`C` (case-insensitive) — statements and order
    /// strings both use the long form, OPRA codes the short one.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_uppercase().as_str() {
            "PUT" | "P" | "PUTS" => Some(Right::Put),
            "CALL" | "C" | "CALLS" => Some(Right::Call),
            _ => None,
        }
    }
}

/// The weekly/PM-settled OPRA root for an underlying: `SPX` -> `SPXW`, `NDX`
/// -> `NDXP`, `RUT` -> `RUTW`. `XSP` and every equity list everything on one
/// PM-settled root, so each is its own (see [`has_single_pm_root`]).
///
/// Used when an order string carries `(Weeklys)`; never inferred from the
/// expiry date.
#[must_use]
pub fn weekly_root(underlying: &str) -> String {
    ROOTS
        .iter()
        .find(|(u, _, s)| *u == underlying && *s == Settlement::Pm)
        .map_or(underlying, |(_, root, _)| root)
        .to_string()
}

/// Whether the underlying lists everything on one PM-settled root named
/// after itself (`XSP` and every equity): no AM root, no separate weekly
/// root.
#[must_use]
pub fn has_single_pm_root(underlying: &str) -> bool {
    settlement_for_root(underlying, underlying) == Some(Settlement::Pm)
}

/// Settlement to assume when an order string carries neither `(Weeklys)` nor
/// `[AM]`: the underlying's own root, if we know it, else PM. Callers must
/// raise a `SettlementInferred` warning when they use this.
#[must_use]
pub fn inferred_settlement(underlying: &str) -> Settlement {
    settlement_for_root(underlying, underlying).unwrap_or(Settlement::Pm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn an_option_instrument_serialises_as_its_contract() {
        let contract = c("SPX", Settlement::Am);
        let instrument = Instrument::from(contract.clone());
        let json = serde_json::to_string(&instrument).unwrap();
        assert_eq!(json, serde_json::to_string(&contract).unwrap());
        assert_eq!(
            serde_json::from_str::<Instrument>(&json).unwrap(),
            instrument
        );
        assert_eq!(instrument.multiplier(), 100);
        assert_eq!(instrument.code(), contract.to_tos_code());
        assert_eq!(instrument.expiry(), Some(contract.expiry));
    }

    #[test]
    fn units_take_a_product_symbol_and_never_a_weekly_root() {
        for (typed, symbol) in [("aapl", "AAPL"), ("$SPX", "SPX"), ("BRK.B", "BRKB")] {
            let units = Instrument::units(typed).unwrap();
            assert_eq!(units.as_units(), Some(symbol));
            assert_eq!(units.code(), symbol);
            assert_eq!((units.multiplier(), units.expiry()), (1, None));
            let json = serde_json::to_string(&units).unwrap();
            assert_eq!(serde_json::from_str::<Instrument>(&json).unwrap(), units);
        }
        assert_eq!(
            Instrument::units("spxw").unwrap_err().to_string(),
            "SPXW is an option root; write SPX"
        );
        assert!(Instrument::units("VIX").is_err());
        assert_eq!(unit_noun("AAPL", -1), "share");
        assert_eq!(unit_noun("XSP", 5), "units");
    }

    fn c(root: &str, s: Settlement) -> OptionContract {
        OptionContract {
            underlying: "SPX".into(),
            root: root.into(),
            expiry: NaiveDate::from_ymd_opt(2027, 2, 19).unwrap(),
            settlement: s,
            strike: dec!(7325),
            right: Right::Put,
            multiplier: 100,
        }
    }

    #[test]
    fn osi_pads_root_and_strike() {
        assert_eq!(c("SPX", Settlement::Am).to_osi(), "SPX   270219P07325000");
    }

    #[test]
    fn tos_code_round_trip() {
        let orig = c("SPXW", Settlement::Pm);
        let code = orig.to_tos_code();
        assert_eq!(code, "SPXW270219P7325");
        let parsed = OptionContract::from_tos_code(&code, "SPX", 100).unwrap();
        assert_eq!(parsed, orig);
    }

    #[test]
    fn third_friday_weekly_is_pm() {
        // SPXW260821P5875 expires on a third Friday yet is PM-settled.
        let p = OptionContract::from_tos_code("SPXW260821P5875", "SPX", 100).unwrap();
        assert_eq!(p.settlement, Settlement::Pm);
        let i = p.expiry_instant();
        assert_eq!(i.format("%H:%M").to_string(), "16:00");
    }

    #[test]
    fn am_settles_at_open() {
        let i = c("SPX", Settlement::Am).expiry_instant();
        assert_eq!(i.format("%Y-%m-%d %H:%M").to_string(), "2027-02-19 09:30");
    }

    /// A garbled download turns one byte into U+FFFD; that must be an `Err`
    /// the caller can warn about, never a panic on a char boundary.
    #[test]
    fn malformed_codes_are_errors_not_panics() {
        for bad in [
            "SPX27021\u{fffd}9P6800",
            "SPX\u{fffd}",
            "SPX270219P-7325",
            "SPX270219P0",
            "SPX27021",
            "SPX",
        ] {
            assert!(
                OptionContract::from_tos_code(bad, "SPX", 100).is_err(),
                "{bad:?} should not parse"
            );
        }
    }

    #[test]
    fn rights_parse_both_spellings() {
        assert_eq!(Right::from_token("PUT"), Some(Right::Put));
        assert_eq!(Right::from_token("c"), Some(Right::Call));
        assert_eq!(Right::from_token("DEBIT"), None);
    }

    #[test]
    fn weekly_root_and_inferred_settlement() {
        assert_eq!(weekly_root("SPX"), "SPXW");
        assert_eq!(inferred_settlement("SPX"), Settlement::Am);
        assert_eq!(inferred_settlement("XYZ"), Settlement::Pm);
    }

    #[test]
    fn osi_round_trips_through_from_osi() {
        for x in [c("SPX", Settlement::Am), c("SPXW", Settlement::Pm)] {
            assert_eq!(
                OptionContract::from_osi(&x.to_osi(), "SPX", 100).unwrap(),
                x
            );
        }
    }

    #[test]
    fn from_osi_reads_a_fractional_strike() {
        let mut x = c("SPX", Settlement::Am);
        x.strike = dec!(7325.5);
        let osi = x.to_osi();
        let parsed = OptionContract::from_osi(&osi, "SPX", 100).unwrap();
        assert_eq!(parsed.strike, dec!(7325.5));
    }

    fn xsp(strike: Decimal) -> OptionContract {
        OptionContract {
            underlying: "XSP".into(),
            root: "XSP".into(),
            expiry: NaiveDate::from_ymd_opt(2026, 12, 18).unwrap(),
            settlement: Settlement::Pm,
            strike,
            right: Right::Put,
            multiplier: 100,
        }
    }

    #[test]
    fn root_and_proxy_tables() {
        assert_eq!(underlying_of_root("SPX").as_deref(), Some("SPX"));
        assert_eq!(underlying_of_root("SPXW").as_deref(), Some("SPX"));
        assert_eq!(underlying_of_root("XSP").as_deref(), Some("XSP"));
        assert_eq!(underlying_of_root("XSPW"), None);
        assert_eq!(underlying_of_root("MES"), None);
        assert_eq!(index_proxy("XSP"), Some(("SPX", 10)));
        assert_eq!(index_proxy("SPX"), None);
        assert_eq!(settlement_for_root("XSP", "XSP"), Some(Settlement::Pm));
        assert_eq!(settlement_for_root("SPX", "XSP"), None);
        assert_eq!(settlement_for_root("XSP", "XSPW"), None);
        assert_eq!(weekly_root("XSP"), "XSP");
        assert_eq!(inferred_settlement("XSP"), Settlement::Pm);
        assert!(has_single_pm_root("XSP"));
        assert!(!has_single_pm_root("SPX"));
        // Any other plain symbol is an equity root, so it has one PM root too.
        assert!(has_single_pm_root("XYZ"));
    }

    #[test]
    fn symbols_normalize_to_their_underlying() {
        for (raw, want) in [
            ("spx", "SPX"),
            ("SPXW", "SPX"),
            ("^SPX", "SPX"),
            ("$xsp", "XSP"),
            ("NDXP", "NDX"),
            ("RUTW", "RUT"),
            (" aapl ", "AAPL"),
            ("BRK.B", "BRKB"),
            ("brk/b", "BRKB"),
            ("BRK-B", "BRKB"),
            ("BRKB", "BRKB"),
            ("ES", "ES"),
            ("NQ", "NQ"),
            ("F", "F"),
            ("GOOGL", "GOOGL"),
        ] {
            assert_eq!(normalize_symbol(raw).as_deref(), Ok(want), "{raw:?}");
        }
        for raw in RESERVED_INDEX {
            assert_eq!(
                normalize_symbol(raw),
                Err(SymbolError::Unsupported(format!(
                    "{raw} options are not supported: their settlement rules differ from what \
                     Wingspan models"
                )))
            );
        }
        for (raw, name) in [
            ("MES", "MES"),
            ("m2k", "M2K"),
            ("/MES", "MES"),
            ("/ES", "ES"),
        ] {
            assert_eq!(
                normalize_symbol(raw),
                Err(SymbolError::Unsupported(format!(
                    "{name} is a futures symbol; Wingspan models stock and index options"
                ))),
                "{raw:?}"
            );
        }
        for raw in [
            "", "  ", "$", "/", "AAPL1", "TOOLONG", "A B", "../x", ".B", "A.BC", "AA..B", "é",
            "$$SPX", "ﬁ",
        ] {
            assert!(
                matches!(normalize_symbol(raw), Err(SymbolError::Malformed(_))),
                "{raw:?}: {:?}",
                normalize_symbol(raw)
            );
        }
        assert_eq!(
            normalize_symbol("AAPL1").unwrap_err().to_string(),
            "\"AAPL1\" is not a symbol: use 1 to 6 letters, like AAPL"
        );
    }

    #[test]
    fn groups_products_and_share_classes() {
        assert_eq!(group_of("SPX"), "SPX");
        assert_eq!(group_of("XSP"), "SPX");
        assert_eq!(group_of("AAPL"), "AAPL");
        assert_eq!(products_of("SPX"), ["SPX", "XSP"]);
        assert_eq!(products_of("NDX"), ["NDX"]);
        assert_eq!(products_of("AAPL"), ["AAPL"]);
        for index in ["SPX", "XSP", "NDX", "RUT"] {
            assert!(is_index(index), "{index}");
        }
        for not in ["SPXW", "AAPL", "VIX", ""] {
            assert!(!is_index(not), "{not}");
        }
        assert_eq!(share_class("BRKB"), Some(("BRK", "B")));
        assert_eq!(share_class("BFB"), Some(("BF", "B")));
        assert_eq!(share_class("AAPL"), None);
    }

    /// Settlement comes from the root: AM on the index's own root, PM on its
    /// weekly one, PM on every equity's; reserved and adjusted roots have none.
    #[test]
    fn index_and_equity_roots() {
        for (underlying, root, settlement) in [
            ("NDX", "NDX", Settlement::Am),
            ("NDX", "NDXP", Settlement::Pm),
            ("RUT", "RUT", Settlement::Am),
            ("RUT", "RUTW", Settlement::Pm),
            ("AAPL", "AAPL", Settlement::Pm),
            ("BRKB", "BRKB", Settlement::Pm),
        ] {
            assert_eq!(
                settlement_for_root(underlying, root),
                Some(settlement),
                "{root}"
            );
            assert_eq!(
                underlying_of_root(root).as_deref(),
                Some(underlying),
                "{root}"
            );
        }
        assert_eq!(weekly_root("NDX"), "NDXP");
        assert_eq!(weekly_root("RUT"), "RUTW");
        assert_eq!(weekly_root("AAPL"), "AAPL");
        assert!(!has_single_pm_root("NDX") && !has_single_pm_root("RUT"));
        assert!(has_single_pm_root("AAPL"));
        for root in ["VIX", "MES", "AAPL1", "aapl", "", "TOOLONG", "XSPA", "OEX"] {
            assert_eq!(underlying_of_root(root), None, "{root}");
            assert_eq!(settlement_for_root(root, root), None, "{root}");
        }
        assert_eq!(settlement_for_root("AAPL", "MSFT"), None);
        assert_eq!(
            settlement_for_root("SPXW", "SPXW"),
            None,
            "a root, not an underlying"
        );
        assert!(index_proxy("NDX").is_none() && index_proxy("AAPL").is_none());
    }

    #[test]
    fn equity_codes_round_trip_and_adjusted_ones_are_refused() {
        for code in [
            "AAPL270115C200",
            "AAPL270115P192.5",
            "BRKB270115P480",
            "F270115C12.5",
        ] {
            let c = OptionContract::from_tos_code_any(code, 100).unwrap();
            assert_eq!(c.underlying, c.root);
            assert_eq!(c.settlement, Settlement::Pm);
            assert_eq!(c.to_tos_code(), code);
            assert_eq!(OptionContract::from_osi_any(&c.to_osi(), 100).unwrap(), c);
            assert_eq!(c.proxy_contract(), c, "an equity is its own proxy");
        }
        for bad in [
            "AAPL1270115C200",
            "VIX270120C20",
            "VIXW270120C20",
            "MESZ26",
            "aapl270115C200",
        ] {
            assert!(
                OptionContract::from_tos_code_any(bad, 100).is_err(),
                "{bad}"
            );
        }
        for bad in ["AAPL1 270115C00200000", "VIX   270120C00020000"] {
            assert!(OptionContract::from_osi_any(bad, 100).is_err(), "{bad}");
        }
        let err = OptionContract::from_tos_code_any("VIX270120C20", 100).unwrap_err();
        assert!(err.contains("VIX options are not supported"), "{err}");
    }

    #[test]
    fn xsp_codes_round_trip() {
        let x = xsp(dec!(650));
        assert_eq!(x.to_tos_code(), "XSP261218P650");
        assert_eq!(x.to_osi(), "XSP   261218P00650000");
        assert_eq!(
            OptionContract::from_tos_code_any("XSP261218P650", 100).unwrap(),
            x
        );
        assert_eq!(
            OptionContract::from_osi_any("XSP   261218P00650000", 100).unwrap(),
            x
        );
        let half = xsp(dec!(652.5));
        assert_eq!(half.to_tos_code(), "XSP261218P652.5");
        assert_eq!(
            OptionContract::from_tos_code_any(&half.to_tos_code(), 100).unwrap(),
            half
        );
        assert_eq!(
            OptionContract::from_osi_any(&half.to_osi(), 100).unwrap(),
            half
        );
    }

    #[test]
    fn any_parsers_take_the_underlying_from_the_root() {
        let spx = OptionContract::from_tos_code_any("SPX270219P7325", 100).unwrap();
        assert_eq!(
            (spx.underlying.as_str(), spx.settlement),
            ("SPX", Settlement::Am)
        );
        let spxw = OptionContract::from_tos_code_any(" SPXW260821P5875 ", 100).unwrap();
        assert_eq!(
            (spxw.underlying.as_str(), spxw.settlement),
            ("SPX", Settlement::Pm)
        );
        let osi = OptionContract::from_osi_any("SPXW  260821P05875000", 100).unwrap();
        assert_eq!(osi, spxw);
        for bad in ["MES261218P650", "XSPW261218P650", "/MESZ26", "", "XSP"] {
            assert!(
                OptionContract::from_tos_code_any(bad, 100).is_err(),
                "{bad:?} should not parse"
            );
        }
        let err = OptionContract::from_tos_code_any("MES261218P650", 100).unwrap_err();
        assert!(err.contains("unknown option root"), "{err}");
        for bad in [
            "MES   261218P00650000",
            "XSP   261218P0065000",
            "XSP\u{fffd}  261218P0065000",
            "",
        ] {
            assert!(
                OptionContract::from_osi_any(bad, 100).is_err(),
                "{bad:?} should not parse"
            );
        }
    }

    #[test]
    fn xsp_is_priced_as_spxw_at_ten_times_the_strike() {
        let x = xsp(dec!(652.5));
        let (proxy, scale) = x.pricing_proxy();
        assert!(matches!(proxy, Cow::Owned(_)));
        assert_eq!(scale, 0.1);
        assert_eq!(
            *proxy,
            OptionContract {
                underlying: "SPX".into(),
                root: "SPXW".into(),
                expiry: x.expiry,
                settlement: Settlement::Pm,
                strike: dec!(6525),
                right: Right::Put,
                multiplier: 100,
            }
        );
        assert_eq!(proxy.to_tos_code(), "SPXW261218P6525");
        assert_eq!(x.proxy_contract(), *proxy);
        assert_eq!(proxy.expiry_instant(), x.expiry_instant());
        assert!(x.is_proxied());

        let s = c("SPX", Settlement::Am);
        let (own, one) = s.pricing_proxy();
        assert!(matches!(own, Cow::Borrowed(_)));
        assert_eq!(one, 1.0);
        assert_eq!(s.proxy_contract(), s);
        assert!(!s.is_proxied());
    }

    #[test]
    fn malformed_osi_codes_are_errors_not_panics() {
        for bad in [
            "SPX   270219P0732500",         // 20 chars
            "SPX   270219P073250000",       // 22 chars
            "SPX   270219X07325000",        // bad right
            "SPX   270219P0732500X",        // non-digit strike
            "SPX   270219P00000000",        // zero strike
            "XYZ   270219P07325000",        // not a root of the underlying
            "SPX   27021\u{fffd}9P0732500", // non-ASCII
            "",
        ] {
            assert!(
                OptionContract::from_osi(bad, "SPX", 100).is_err(),
                "{bad:?} should not parse"
            );
        }
    }
}
