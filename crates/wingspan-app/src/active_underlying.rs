//! Which underlying the app is on, remembered across restarts.
//!
//! One file, `<state_dir>/underlying.json`, atomic and `0600`:
//! `{"symbol":"AAPL","recent":["AAPL","MSFT"]}`. `symbol` is the active
//! **group** (`SPX`, never `XSP`), `recent` the non-SPX groups switched to,
//! newest first, at most [`RECENT_CAP`].
//!
//! It is written only when a switch succeeds, and read only at a boot that
//! honours the saved trade source ([`crate::state::SavedSourcePolicy`]) and is
//! not the demo — so CLI runs, tests and the demo always start on SPX, and
//! none of them ever rewrites what the user's own app remembers. A file that
//! cannot be read, or that names a symbol Wingspan no longer accepts, is one
//! boot note and SPX, never a failure to start.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wingspan_core::contract::{group_of, normalize_symbol, DEFAULT_UNDERLYING};

/// The file name inside `[market] state_dir`.
pub const FILE_NAME: &str = "underlying.json";

/// How many recently used groups are remembered.
pub const RECENT_CAP: usize = 10;

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub symbol: String,
    #[serde(default)]
    pub recent: Vec<String>,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            symbol: DEFAULT_UNDERLYING.to_string(),
            recent: Vec::new(),
        }
    }
}

impl Record {
    /// This record after a switch to `group`: active, and (unless it is SPX,
    /// which is always one click away) at the front of `recent`.
    #[must_use]
    pub fn switched_to(&self, group: &str) -> Self {
        let mut recent = self.recent.clone();
        if group != DEFAULT_UNDERLYING {
            recent.retain(|symbol| symbol != group);
            recent.insert(0, group.to_string());
            recent.truncate(RECENT_CAP);
        }
        Self {
            symbol: group.to_string(),
            recent,
        }
    }
}

/// Where the record lives for a given state directory.
#[must_use]
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// The group `raw` names, when it is exactly a group Wingspan still accepts.
fn valid_group(raw: &str) -> Result<String, String> {
    let symbol = normalize_symbol(raw).map_err(|err| err.to_string())?;
    Ok(group_of(&symbol).to_string())
}

/// The record, or the sentence for the boot notes. `Ok(None)`: no switch was
/// ever made. A `recent` entry that is no longer valid is dropped silently —
/// a menu is not worth a note.
pub fn read(state_dir: &Path) -> Result<Option<Record>, String> {
    let file = path(state_dir);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {}: {err}", file.display())),
    };
    let stored: Record = serde_json::from_str(&text)
        .map_err(|err| format!("{} is not valid JSON: {err}", file.display()))?;
    let symbol = valid_group(&stored.symbol)?;
    let mut recent: Vec<String> = Vec::new();
    for entry in &stored.recent {
        if let Ok(group) = valid_group(entry) {
            if group != DEFAULT_UNDERLYING && !recent.contains(&group) {
                recent.push(group);
            }
        }
    }
    recent.truncate(RECENT_CAP);
    Ok(Some(Record { symbol, recent }))
}

/// Replace the file atomically, at `0600`.
pub fn write(state_dir: &Path, record: &Record) -> io::Result<()> {
    crate::paths::create_dir_private(state_dir)?;
    let json = serde_json::to_vec_pretty(record).map_err(io::Error::other)?;
    wingspan_marketdata::atomic::write(&path(state_dir), &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_recent_is_newest_first_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), Ok(None));
        let mut record = Record::default();
        for symbol in ["AAPL", "MSFT", "AAPL", "SPX"] {
            record = record.switched_to(symbol);
        }
        assert_eq!(record.symbol, "SPX");
        assert_eq!(record.recent, ["AAPL", "MSFT"]);
        write(dir.path(), &record).unwrap();
        assert_eq!(read(dir.path()), Ok(Some(record.clone())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path(dir.path())).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
        for i in 0..15u8 {
            record = record.switched_to(&format!("A{}", char::from(b'A' + i)));
        }
        assert_eq!(record.recent.len(), RECENT_CAP);
        assert_eq!(record.recent[0], "AO");
    }

    #[test]
    fn a_file_that_is_not_a_record_or_names_a_refused_symbol_is_a_sentence() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["{not json", r#"{"symbol":"VIX"}"#, r#"{"symbol":"../x"}"#] {
            std::fs::write(path(dir.path()), bad).unwrap();
            assert!(!read(dir.path()).unwrap_err().is_empty(), "{bad}");
        }
        // XSP is a product of SPX, and a bad `recent` entry is dropped.
        std::fs::write(
            path(dir.path()),
            r#"{"symbol":"xsp","recent":["VIX","aapl","AAPL","SPX"]}"#,
        )
        .unwrap();
        let record = read(dir.path()).unwrap().unwrap();
        assert_eq!((record.symbol.as_str(), record.recent.len()), ("SPX", 1));
        assert_eq!(record.recent, ["AAPL"]);
    }
}
