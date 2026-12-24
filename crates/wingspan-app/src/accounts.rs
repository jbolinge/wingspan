//! Accounts: the books the status-bar menu switches between.
//!
//! `docs/IPC.md` §Accounts is the contract. An account is a trade source
//! seen as OptionNet Explorer sees an account: **live** (a Google Sheet,
//! never written), **model** (a Legs CSV Wingspan created and owns, the one
//! kind a commit writes) or **import** (a CSV the user picked, read in place
//! and never written).
//!
//! This module owns the model accounts' disk layout —
//!
//! ```text
//! <state_dir>/accounts.json            0600  the registry (atomic writes)
//! <state_dir>/accounts/                0700
//! <state_dir>/accounts/<slug>.csv      0600  one account's Legs table
//! <state_dir>/accounts/<slug>.csv.bak  0600  its content before the last commit
//! ```
//!
//! — and the list the menu shows. **No path ever comes from JS**: every path
//! here is built from a slug Rust derived itself, and a slug read back from a
//! hand-edited registry is validated before it is ever joined onto a path.
//! Deleting (since 0.6.1, `delete_account`) is for model accounts only, and
//! only ever two `remove_file`s on paths built from the registry's own entry
//! ([`unregister`], then [`remove_files`]) — never a directory, never a path
//! from a request.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, SubsecRound, Utc};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{ApiError, ApiResult, ErrorKind};
use crate::source::{SourceKind, SourceRef, SourceRequest};
use crate::state::AppState;

/// The accounts' directory name inside `[market] state_dir`.
pub const DIR_NAME: &str = "accounts";
/// The registry's file name inside `[market] state_dir`.
pub const REGISTRY: &str = "accounts.json";
/// Per-contract, per-side fee for SPX/SPXW when none is given: $1.26.
pub const DEFAULT_FEE_PER_CONTRACT: Decimal = Decimal::from_parts(126, 0, 0, false, 2);
/// The same for XSP: $1.26, the SPX fee (since 0.6.1; 0.6.0 defaulted to
/// $0.70). Its own constant all the same: a create that gives only an SPX
/// fee still gets this, not the fee it gave.
pub const DEFAULT_FEE_PER_CONTRACT_XSP: Decimal = Decimal::from_parts(126, 0, 0, false, 2);
/// The most model accounts the registry holds.
pub const MAX_ACCOUNTS: usize = 64;
/// The longest slug.
pub const MAX_SLUG_CHARS: usize = 48;
/// The longest display name.
pub const MAX_NAME_CHARS: usize = 64;
/// The same for everything else — a stock, an ETF, NDX and RUT: $0.65 (since
/// 0.9.0). Also what an account registered before then gets.
pub const DEFAULT_FEE_PER_CONTRACT_OTHER: Decimal = Decimal::from_parts(65, 0, 0, false, 2);

fn default_fee_other() -> Decimal {
    DEFAULT_FEE_PER_CONTRACT_OTHER
}

/// The largest fee, in dollars.
pub const MAX_FEE: Decimal = Decimal::from_parts(100, 0, 0, false, 0);
/// The largest fee per share, in dollars.
pub const MAX_FEE_PER_SHARE: Decimal = Decimal::ONE;

/// Serialises the registry's read-modify-write cycles.
static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

/// The three kinds of account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Live,
    Model,
    Import,
}

/// A model account's fees: dollars per contract (or share) per side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    pub fee_per_contract: Decimal,
    pub fee_per_contract_xsp: Decimal,
    /// Every underlying but SPX and XSP.
    pub fee_per_contract_other: Decimal,
    /// One share of a stock or ETF; an index unit costs nothing.
    pub fee_per_share: Decimal,
}

impl Default for Fees {
    fn default() -> Self {
        Self {
            fee_per_contract: DEFAULT_FEE_PER_CONTRACT,
            fee_per_contract_xsp: DEFAULT_FEE_PER_CONTRACT_XSP,
            fee_per_contract_other: DEFAULT_FEE_PER_CONTRACT_OTHER,
            fee_per_share: Decimal::ZERO,
        }
    }
}

/// One entry of `accounts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAccount {
    /// The slug; the file is `accounts/<id>.csv`.
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub fee_per_contract: Decimal,
    pub fee_per_contract_xsp: Decimal,
    /// Absent in a registry written before 0.9.0.
    #[serde(default = "default_fee_other")]
    pub fee_per_contract_other: Decimal,
    /// Absent in a registry written before 0.10.0, which reads as free.
    #[serde(default)]
    pub fee_per_share: Decimal,
}

impl ModelAccount {
    #[must_use]
    pub fn fees(&self) -> Fees {
        Fees {
            fee_per_contract: self.fee_per_contract,
            fee_per_contract_xsp: self.fee_per_contract_xsp,
            fee_per_contract_other: self.fee_per_contract_other,
            fee_per_share: self.fee_per_share,
        }
    }
}

/// The whole `accounts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub version: u32,
    pub accounts: Vec<ModelAccount>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: 1,
            accounts: Vec::new(),
        }
    }
}

impl Registry {
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&ModelAccount> {
        self.accounts.iter().find(|a| a.id == id)
    }
}

// ------------------------------------------------------------------ paths

/// `<state_dir>/accounts`.
#[must_use]
pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DIR_NAME)
}

/// `<state_dir>/accounts.json`.
#[must_use]
pub fn registry_path(state_dir: &Path) -> PathBuf {
    state_dir.join(REGISTRY)
}

/// `<state_dir>/accounts/<id>.csv`. `id` must already be a valid slug.
#[must_use]
pub fn file_path(state_dir: &Path, id: &str) -> PathBuf {
    dir(state_dir).join(format!("{id}.csv"))
}

/// `<state_dir>/accounts/<id>.csv.bak`.
#[must_use]
pub fn backup_path(state_dir: &Path, id: &str) -> PathBuf {
    dir(state_dir).join(format!("{id}.csv.bak"))
}

/// A slug: `[a-z0-9-]`, 1..=48 characters — the only strings ever joined
/// onto a path.
#[must_use]
pub fn valid_slug(id: &str) -> bool {
    (1..=MAX_SLUG_CHARS).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `path` sits directly inside `<state_dir>/accounts` — compared
/// lexically, then through the canonical parent (a symlinked state dir).
/// Cheap and registry-free: anything in that directory is app-owned.
#[must_use]
pub fn is_in_accounts_dir(state_dir: &Path, path: &Path) -> bool {
    let accounts = dir(state_dir);
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent == accounts {
        return true;
    }
    match (
        std::fs::canonicalize(parent),
        std::fs::canonicalize(&accounts),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The registered model account whose file is `path`, if any.
#[must_use]
pub fn model_for_path(state_dir: &Path, path: &Path) -> Option<ModelAccount> {
    if !is_in_accounts_dir(state_dir, path) {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let id = name.strip_suffix(".csv")?;
    read(state_dir).ok()?.find(id).cloned()
}

/// `sheet:` + the first 12 hex digits of SHA-256 over `"<id>\n<tab>"`.
#[must_use]
pub fn sheet_account_id(id: &str, tab: &str) -> String {
    let digest = Sha256::digest(format!("{id}\n{tab}").as_bytes());
    format!("sheet:{}", &hex(&digest)[..12])
}

/// `csv:` + the first 12 hex digits of SHA-256 over the canonical path.
#[must_use]
pub fn csv_account_id(path: &Path) -> String {
    let canonical = crate::paths::canonical_or_keep(path);
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    format!("csv:{}", &hex(&digest)[..12])
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

// --------------------------------------------------------------- registry

/// The registry. A missing file is empty; one that cannot be read or parsed,
/// or that names an id that is not a slug (it would be joined onto a path),
/// is an error — and is never overwritten by [`create`].
pub fn read(state_dir: &Path) -> Result<Registry, String> {
    let file = registry_path(state_dir);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Registry::default()),
        Err(err) => return Err(format!("cannot read {}: {err}", file.display())),
    };
    let registry: Registry = serde_json::from_str(&text)
        .map_err(|err| format!("{} is not a valid registry: {err}", file.display()))?;
    let mut seen = BTreeSet::new();
    for account in &registry.accounts {
        if !valid_slug(&account.id) || !seen.insert(account.id.as_str()) {
            return Err(format!(
                "{} lists an unusable or repeated account id",
                file.display()
            ));
        }
    }
    Ok(registry)
}

/// Write the registry atomically at `0600`.
pub fn write(state_dir: &Path, registry: &Registry) -> io::Result<()> {
    crate::paths::create_dir_private(state_dir)?;
    let mut bytes = serde_json::to_vec_pretty(registry).map_err(io::Error::other)?;
    bytes.push(b'\n');
    wingspan_marketdata::atomic::write(&registry_path(state_dir), &bytes)
}

// ------------------------------------------------------------------ rules

fn refuse(slug: &'static str, detail: impl Into<String>) -> ApiError {
    ApiError::new(ErrorKind::Unprocessable, slug, detail)
}

/// `invalid-account-name`.
fn bad_name(detail: impl Into<String>) -> ApiError {
    refuse("invalid-account-name", detail)
}

/// `out-of-range`.
fn out_of_range(detail: impl Into<String>) -> ApiError {
    refuse("out-of-range", detail)
}

/// 422 `account-read-only`.
#[must_use]
pub fn read_only(detail: impl Into<String>) -> ApiError {
    refuse("account-read-only", detail)
}

/// A display name: trimmed, 1..=64 characters, no control character.
pub fn validate_name(raw: &str) -> ApiResult<String> {
    let name = raw.trim();
    let chars = name.chars().count();
    if chars == 0 {
        return Err(bad_name("an account needs a name"));
    }
    if chars > MAX_NAME_CHARS {
        return Err(bad_name(format!(
            "an account name is at most {MAX_NAME_CHARS} characters, not {chars}"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(bad_name(
            "an account name cannot contain a control character",
        ));
    }
    Ok(name.to_string())
}

/// The slug a name makes: lowercase ASCII letters and digits, every other
/// run one `-`, trimmed, at most [`MAX_SLUG_CHARS`] (cut at a `-` when
/// possible). `None` when nothing is left.
#[must_use]
pub fn slug_for(name: &str) -> Option<String> {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut slug = out.trim_matches('-').to_string();
    if slug.len() > MAX_SLUG_CHARS {
        let cut = if slug.as_bytes()[MAX_SLUG_CHARS] == b'-' {
            MAX_SLUG_CHARS
        } else {
            slug[..MAX_SLUG_CHARS].rfind('-').unwrap_or(MAX_SLUG_CHARS)
        };
        slug.truncate(cut);
        slug = slug.trim_matches('-').to_string();
    }
    (!slug.is_empty()).then_some(slug)
}

/// A request's fee as a `Decimal`: `0..=100` with at most two decimals.
pub fn fee_from_f64(value: f64, what: &str) -> ApiResult<Decimal> {
    let fee = Decimal::from_f64(value)
        .filter(|_| value.is_finite())
        .map(|d| d.normalize());
    match fee {
        Some(fee) if fee >= Decimal::ZERO && fee <= MAX_FEE && fee.scale() <= 2 => Ok(fee),
        _ => Err(out_of_range(format!(
            "{what} {value} is not between 0 and {MAX_FEE} dollars to the cent"
        ))),
    }
}

/// A request's fee per share: `0..=1` with at most four decimals (real ones
/// are fractions of a cent).
pub fn share_fee_from_f64(value: f64) -> ApiResult<Decimal> {
    Decimal::from_f64(value)
        .filter(|_| value.is_finite())
        .map(|d| d.normalize())
        .filter(|fee| *fee >= Decimal::ZERO && *fee <= MAX_FEE_PER_SHARE && fee.scale() <= 4)
        .ok_or_else(|| {
            out_of_range(format!(
                "fee_per_share {value} is not between 0 and {MAX_FEE_PER_SHARE} dollars with at \
                 most 4 decimals"
            ))
        })
}

fn internal(detail: impl Into<String>) -> ApiError {
    ApiError::internal(detail)
}

// ------------------------------------------------------------ operations

/// Create a model account: validate, then (in this order) make the
/// directory, create the header-only CSV exclusively, write the registry,
/// and — when that last step fails — remove only the file just created.
pub fn create(
    state_dir: &Path,
    name: &str,
    fees: Fees,
    now: DateTime<Utc>,
) -> ApiResult<ModelAccount> {
    let name = validate_name(name)?;
    let slug = slug_for(&name).ok_or_else(|| {
        bad_name("that name has no letter or digit to make an account file name from")
    })?;
    let _guard = REGISTRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry = read(state_dir).map_err(|err| {
        internal(format!(
            "{err}; fix or move it aside before creating an account"
        ))
    })?;
    if registry.accounts.len() >= MAX_ACCOUNTS {
        return Err(out_of_range(format!(
            "at most {MAX_ACCOUNTS} model accounts"
        )));
    }
    if registry.find(&slug).is_some() {
        return Err(bad_name(format!(
            "an account named like `{slug}` already exists"
        )));
    }

    let accounts_dir = dir(state_dir);
    crate::paths::create_dir_private(&accounts_dir)
        .map_err(|err| internal(format!("cannot create {}: {err}", accounts_dir.display())))?;
    let file = file_path(state_dir, &slug);
    create_header_file(&file).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            bad_name(format!(
                "{slug}.csv already exists in the accounts folder; choose another name"
            ))
        } else {
            internal(format!("cannot create {}: {err}", file.display()))
        }
    })?;

    let account = ModelAccount {
        id: slug,
        name,
        created_at: now.trunc_subsecs(0),
        fee_per_contract: fees.fee_per_contract,
        fee_per_contract_xsp: fees.fee_per_contract_xsp,
        fee_per_contract_other: fees.fee_per_contract_other,
        fee_per_share: fees.fee_per_share,
    };
    registry.accounts.push(account.clone());
    if let Err(err) = write(state_dir, &registry) {
        // The only file Wingspan ever deletes here, and only one this very
        // call created and has not yet listed anywhere.
        let _ = std::fs::remove_file(&file);
        return Err(internal(format!(
            "cannot write {}: {err}",
            registry_path(state_dir).display()
        )));
    }
    Ok(account)
}

/// `create_new` at `0600`, holding the canonical header and a newline.
fn create_header_file(file: &Path) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(file)?;
    let written = handle
        .write_all(wingspan_core::commit::CANONICAL_HEADER.as_bytes())
        .and_then(|()| handle.write_all(b"\n"))
        .and_then(|()| handle.sync_all());
    drop(handle);
    if written.is_err() {
        let _ = std::fs::remove_file(file);
    }
    written
}

/// Change a model account's display name and/or fees. Registry only.
pub fn update(
    state_dir: &Path,
    id: &str,
    name: Option<&str>,
    fees: Option<Fees>,
) -> ApiResult<ModelAccount> {
    let _guard = REGISTRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry =
        read(state_dir).map_err(|err| internal(format!("{err}; nothing was changed")))?;
    let Some(at) = registry.accounts.iter().position(|a| a.id == id) else {
        return Err(ApiError::not_found(format!("no account `{id}`")));
    };
    if let Some(name) = name {
        let name = validate_name(name)?;
        let taken = registry
            .accounts
            .iter()
            .enumerate()
            .any(|(i, a)| i != at && a.name.trim().to_lowercase() == name.to_lowercase());
        if taken {
            return Err(bad_name(format!(
                "another account is already named `{name}`"
            )));
        }
        registry.accounts[at].name = name;
    }
    if let Some(fees) = fees {
        let account = &mut registry.accounts[at];
        account.fee_per_contract = fees.fee_per_contract;
        account.fee_per_contract_xsp = fees.fee_per_contract_xsp;
        account.fee_per_contract_other = fees.fee_per_contract_other;
        account.fee_per_share = fees.fee_per_share;
    }
    write(state_dir, &registry).map_err(|err| {
        internal(format!(
            "cannot write {}: {err}",
            registry_path(state_dir).display()
        ))
    })?;
    Ok(registry.accounts[at].clone())
}

/// Take a model account out of the registry (atomically) and hand back the
/// entry it had. The first step of a delete: once it returns, nothing lists
/// the account, so a crash before its files are gone leaves an orphan file,
/// never a registry entry pointing at nothing. 404 `not-found` for an id the
/// registry does not hold; 500 for a registry that cannot be read (it is
/// never overwritten) or written.
pub fn unregister(state_dir: &Path, id: &str) -> ApiResult<ModelAccount> {
    let _guard = REGISTRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut registry =
        read(state_dir).map_err(|err| internal(format!("{err}; nothing was deleted")))?;
    let Some(at) = registry.accounts.iter().position(|a| a.id == id) else {
        return Err(ApiError::not_found(format!("no account `{id}`")));
    };
    let account = registry.accounts.remove(at);
    write(state_dir, &registry).map_err(|err| {
        internal(format!(
            "cannot write {}: {err}; nothing was deleted",
            registry_path(state_dir).display()
        ))
    })?;
    Ok(account)
}

/// Remove a model account's `<id>.csv` and `<id>.csv.bak` — one
/// `remove_file` each, on paths built from the registry entry's slug, which
/// [`read`] validated before it ever reached here (re-checked anyway: this is
/// the one place Wingspan deletes a trade file). A file already gone is not
/// an error.
pub fn remove_files(state_dir: &Path, account: &ModelAccount) -> io::Result<()> {
    if !valid_slug(&account.id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not an account slug", account.id),
        ));
    }
    for file in [
        file_path(state_dir, &account.id),
        backup_path(state_dir, &account.id),
    ] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("{}: {err}", file.display()),
                ))
            }
        }
    }
    Ok(())
}

/// Whether `path` is the account file `file` (both directly inside
/// `<state_dir>/accounts`, same file name) — lexically, or through the
/// canonical parent like [`is_in_accounts_dir`], so a `~`-expanded or
/// symlinked state dir still matches.
#[must_use]
pub fn same_account_file(state_dir: &Path, path: &Path, file: &Path) -> bool {
    path == file
        || (path.file_name() == file.file_name()
            && is_in_accounts_dir(state_dir, path)
            && is_in_accounts_dir(state_dir, file))
}

// ------------------------------------------------------------------- list

/// One row of the menu, with the request Rust holds to select it.
///
/// `Debug` is derived: [`SourceRequest`]'s own `Debug` masks a sheet link,
/// and every other field is a masked label or a local name.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub kind: AccountKind,
    pub name: String,
    pub label: String,
    pub tab: Option<String>,
    pub active: bool,
    /// Set for model accounts.
    pub model: Option<ModelAccount>,
    /// How to select it; `None` only for the active account's own row when
    /// it was built from the running source (selecting it is a no-op).
    pub request: Option<SourceRequest>,
}

fn basename(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// What the active source is, as an account. `None` for the demo book and
/// for nothing loaded.
#[must_use]
pub fn active_entry(state: &AppState) -> Option<Entry> {
    let active = state.source();
    if !matches!(
        active.kind,
        SourceKind::Sheet | SourceKind::Csv | SourceKind::Config
    ) {
        return None;
    }
    let reference = active.reference()?;
    let label = active.label().unwrap_or_default();
    // Only a source *chosen* as a CSV (`kind: csv`) is a model account — that
    // is the very test `commit_model`'s gate (`AppState::active_model_account`)
    // applies. A `[trades] csv_path` that happens to name a model account's
    // file is shown for what it is, a read-only import, so the DTO never says
    // `writable` where Commit would refuse; the registry's own row for that
    // account stays a separate, selectable entry, and selecting it makes the
    // file the chosen source.
    if active.kind != SourceKind::Csv {
        if let SourceRef::Csv { path } = &reference {
            return Some(import_entry(path, None, true));
        }
    }
    Some(entry_for_reference(
        &state.state_dir(),
        &reference,
        label,
        None,
        true,
    ))
}

fn entry_for_reference(
    state_dir: &Path,
    reference: &SourceRef,
    label: String,
    request: Option<SourceRequest>,
    active: bool,
) -> Entry {
    match reference {
        SourceRef::Sheet { id, tab, .. } => Entry {
            id: sheet_account_id(id, tab),
            kind: AccountKind::Live,
            name: label.clone(),
            label,
            tab: Some(tab.clone()),
            active,
            model: None,
            request,
        },
        SourceRef::Csv { path } => {
            if let Some(model) = model_for_path(state_dir, path) {
                return model_entry(state_dir, model, active);
            }
            import_entry(path, request, active)
        }
        SourceRef::Manual => Entry {
            id: "manual".to_string(),
            kind: AccountKind::Import,
            name: label.clone(),
            label,
            tab: None,
            active,
            model: None,
            request,
        },
    }
}

/// A CSV read in place: never written, so never `writable`.
fn import_entry(path: &Path, request: Option<SourceRequest>, active: bool) -> Entry {
    Entry {
        id: csv_account_id(path),
        kind: AccountKind::Import,
        name: basename(path),
        label: path.display().to_string(),
        tab: None,
        active,
        model: None,
        request: request.or_else(|| {
            Some(SourceRequest::Csv {
                path: path.to_path_buf(),
            })
        }),
    }
}

fn model_entry(state_dir: &Path, model: ModelAccount, active: bool) -> Entry {
    Entry {
        id: model.id.clone(),
        kind: AccountKind::Model,
        name: model.name.clone(),
        label: format!("{DIR_NAME}/{}.csv", model.id),
        tab: None,
        active,
        request: Some(SourceRequest::Csv {
            path: file_path(state_dir, &model.id),
        }),
        model: Some(model),
    }
}

/// Every account the menu offers: the active source, `[trades]`'s default,
/// `trade_source.json`'s recent list and the registry, de-duplicated by id,
/// in the order `docs/IPC.md` §accounts gives. Never fails.
#[must_use]
pub fn entries(state: &AppState) -> Vec<Entry> {
    let state_dir = state.state_dir();
    let trades = &state.config.trades;
    let active = active_entry(state);
    let active_id = active.as_ref().map(|e| e.id.clone());

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut live: Vec<Entry> = Vec::new();
    let mut imports: Vec<Entry> = Vec::new();
    let mut models: Vec<Entry> = Vec::new();

    let mut add = |entry: Entry| {
        if !seen.insert(entry.id.clone()) {
            return;
        }
        match entry.kind {
            AccountKind::Live => live.push(entry),
            AccountKind::Import => imports.push(entry),
            AccountKind::Model => models.push(entry),
        }
    };

    if let Some(entry) = active {
        add(entry);
    }

    // `[trades]`'s configured default.
    let configured = if trades.sheet_url.is_empty() {
        trades
            .resolved_csv_path()
            .map(|path| SourceRequest::Csv { path })
    } else {
        Some(SourceRequest::Sheet {
            url: trades.sheet_url.clone(),
            tab: Some(trades.tab.clone()),
        })
    };
    if let Some(request) = configured {
        if let Ok(reference) = request.resolve(&trades.tab) {
            let label = match &reference {
                SourceRef::Csv { path } => path.display().to_string(),
                other => crate::source::build(other, trades)
                    .map(|s| s.label())
                    .unwrap_or_default(),
            };
            let entry = entry_for_reference(&state_dir, &reference, label, Some(request), false);
            add(entry);
        }
    }

    // Recent sources; a model account's own file is never one of them.
    for recent in crate::saved_source::recent(&state_dir) {
        let Some(request) = recent.request() else {
            continue;
        };
        let Ok(reference) = request.resolve(&trades.tab) else {
            continue;
        };
        add(entry_for_reference(
            &state_dir,
            &reference,
            recent.label.clone(),
            Some(request),
            false,
        ));
    }

    // The registry.
    if let Ok(registry) = read(&state_dir) {
        for model in registry.accounts {
            add(model_entry(&state_dir, model, false));
        }
    }

    models.sort_by_key(|e| e.name.to_lowercase());
    let mut all = live;
    all.extend(models);
    all.extend(imports);
    for entry in &mut all {
        entry.active = active_id.as_deref() == Some(entry.id.as_str());
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_follow_the_documented_rule() {
        assert_eq!(slug_for("Iron fly lab").as_deref(), Some("iron-fly-lab"));
        assert_eq!(slug_for("  --M200 / CD!!  ").as_deref(), Some("m200-cd"));
        assert_eq!(slug_for("日本語"), None);
        assert_eq!(slug_for("   "), None);
        let long = "word ".repeat(30);
        let slug = slug_for(&long).unwrap();
        assert!(
            slug.len() <= MAX_SLUG_CHARS && !slug.ends_with('-'),
            "{slug}"
        );
        assert!(valid_slug(&slug));
        assert!(!valid_slug("../x") && !valid_slug("a:b") && !valid_slug(""));
    }

    #[test]
    fn names_and_fees_are_checked() {
        assert!(validate_name("  ").is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert_eq!(validate_name(" Lab ").unwrap(), "Lab");
        assert_eq!(fee_from_f64(1.26, "fee").unwrap().to_string(), "1.26");
        assert_eq!(fee_from_f64(0.7, "fee").unwrap().to_string(), "0.7");
        assert_eq!(fee_from_f64(0.0, "fee").unwrap(), Decimal::ZERO);
        for bad in [-0.01, 100.01, 1.005, f64::NAN, f64::INFINITY] {
            assert!(fee_from_f64(bad, "fee").is_err(), "{bad}");
        }
    }

    #[test]
    fn ids_are_stable_and_never_the_spreadsheet_id() {
        let a = sheet_account_id("1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd", "Legs");
        assert_eq!(
            a,
            sheet_account_id("1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd", "Legs")
        );
        assert_ne!(
            a,
            sheet_account_id("1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcd", "Other")
        );
        assert!(a.starts_with("sheet:") && a.len() == 18);
        assert!(!a.contains("1AbCdE"));
    }

    #[test]
    fn create_then_update_then_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let account = create(dir.path(), "Iron fly lab", Fees::default(), now).unwrap();
        assert_eq!(account.id, "iron-fly-lab");
        let file = file_path(dir.path(), &account.id);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{}\n", wingspan_core::commit::CANONICAL_HEADER)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(&self::dir(dir.path())), 0o700);
            assert_eq!(mode(&registry_path(dir.path())), 0o600);
        }
        // a duplicate and an unusable name are refused
        assert_eq!(
            create(dir.path(), "IRON  fly lab", Fees::default(), now)
                .unwrap_err()
                .slug,
            "invalid-account-name"
        );
        assert_eq!(
            create(dir.path(), "!!!", Fees::default(), now)
                .unwrap_err()
                .slug,
            "invalid-account-name"
        );
        let updated = update(
            dir.path(),
            "iron-fly-lab",
            Some("Iron fly II"),
            Some(Fees {
                fee_per_contract: Decimal::new(110, 2),
                ..Fees::default()
            }),
        )
        .unwrap();
        assert_eq!(updated.name, "Iron fly II");
        assert_eq!(updated.fee_per_contract.to_string(), "1.10");
        assert_eq!(updated.fee_per_contract_xsp, DEFAULT_FEE_PER_CONTRACT_XSP);
        assert_eq!(read(dir.path()).unwrap().accounts.len(), 1);
        assert_eq!(
            update(dir.path(), "nope", None, None).unwrap_err().slug,
            "not-found"
        );
        assert!(model_for_path(dir.path(), &file).is_some());
        assert!(model_for_path(dir.path(), &dir.path().join("accounts/other.csv")).is_none());
        assert!(model_for_path(dir.path(), &dir.path().join("x.csv")).is_none());
    }

    #[test]
    fn a_registry_that_cannot_be_read_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(registry_path(dir.path()), "{ not json").unwrap();
        let err = create(dir.path(), "Lab", Fees::default(), Utc::now()).unwrap_err();
        assert_eq!(err.slug, "internal");
        assert_eq!(
            std::fs::read_to_string(registry_path(dir.path())).unwrap(),
            "{ not json"
        );
        assert!(!file_path(dir.path(), "lab").exists());
    }

    #[test]
    fn a_registry_naming_a_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            registry_path(dir.path()),
            r#"{"version":1,"accounts":[{"id":"../evil","name":"x","created_at":"2026-12-11T15:04:00Z","fee_per_contract":"1.26","fee_per_contract_xsp":"0.70"}]}"#,
        )
        .unwrap();
        assert!(read(dir.path()).is_err());
    }

    #[test]
    fn an_existing_file_is_never_overwritten_by_a_create() {
        let dir = tempfile::tempdir().unwrap();
        crate::paths::create_dir_private(&self::dir(dir.path())).unwrap();
        std::fs::write(file_path(dir.path(), "lab"), "mine").unwrap();
        let err = create(dir.path(), "Lab", Fees::default(), Utc::now()).unwrap_err();
        assert_eq!(err.slug, "invalid-account-name");
        assert_eq!(
            std::fs::read_to_string(file_path(dir.path(), "lab")).unwrap(),
            "mine"
        );
        assert!(read(dir.path()).unwrap().accounts.is_empty());
    }
}
