//! `crate::settings` exercised for real: comments and unrelated keys survive
//! a patch, the file lands at `0600`, a patch that would not validate writes
//! nothing, a JS payload naming a path field is rejected before any code
//! runs, and a round trip through `write_patch` + `config::load`-shaped
//! parsing reaches the same `Config` [`settings::apply`] computed in memory.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;
use wingspan_app::config;
use wingspan_app::settings::{
    self, MarketPatch, PricingPatch, RiskGraphPatch, SchwabPatch, SettingsPatch, TastytradePatch,
    ThetaDataPatch, TradesPatch, YFinancePatch,
};
use wingspan_marketdata::GreeksMode;

const SEED: &str = r#"# wingspan settings file, hand-edited on purpose
# do not remove me

[trades]
open_dir = "Open Trades"
watch_debounce_ms = 750 # tune only for slow disks

[pricing]
risk_free_rate = 0.042
dividend_yield = 0.013
"#;

fn seed(dir: &Path) -> std::path::PathBuf {
    let path = settings::settings_path_in(dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, SEED).unwrap();
    path
}

#[test]
fn a_patch_preserves_comments_and_unrelated_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());

    let patch = SettingsPatch {
        market: Some(MarketPatch {
            refresh_secs_open: Some(42),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# wingspan settings file, hand-edited on purpose"),
        "{text}"
    );
    assert!(text.contains("# do not remove me"), "{text}");
    assert!(text.contains("# tune only for slow disks"), "{text}");
    // `watch_debounce_ms` is not a `TradesConfig` field at all any more —
    // this now proves the stronger claim decision 17 makes: neither `Config`
    // nor `TradesConfig` is `deny_unknown_fields`, so a key a hand-edited
    // `wingspan.toml` still carries from a removed release survives an
    // unrelated patch, comment and all, rather than being dropped by
    // `toml_edit`.
    assert!(text.contains("watch_debounce_ms = 750"), "{text}");
    assert!(text.contains("risk_free_rate = 0.042"), "{text}");
    assert!(text.contains("dividend_yield = 0.013"), "{text}");
    assert!(text.contains("refresh_secs_open = 42"), "{text}");
}

#[test]
fn writing_the_timezone_retires_the_old_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let path = settings::settings_path_in(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "[trades]\n\
         statement_timezone = \"America/New_York\"\n\
         tab = \"Legs\" # do not touch this comment\n",
    )
    .unwrap();

    let patch = SettingsPatch {
        trades: Some(TradesPatch {
            timezone: Some("America/Chicago".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("timezone = \"America/Chicago\""), "{text}");
    assert!(!text.contains("statement_timezone"), "{text}");
    assert!(text.contains("# do not touch this comment"), "{text}");
}

#[test]
fn a_written_file_is_private() {
    // Did not exist.
    let dir = tempfile::tempdir().unwrap();
    let patch = SettingsPatch {
        yfinance: Some(YFinancePatch {
            enabled: Some(false),
        }),
        ..Default::default()
    };
    let path = settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Existed at 0644 — the rename replaces it, so the new mode is what
    // counts.
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn a_patch_that_would_not_validate_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = std::fs::read(&path).unwrap();

    let patch = SettingsPatch {
        pricing: Some(PricingPatch {
            weighted_vega_reference: Some("-5d".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
        .expect_err("a non-positive weighted-vega reference must not validate");
    assert!(!err.is_empty());

    let after = std::fs::read(&path).unwrap();
    assert_eq!(before, after);
}

#[test]
fn settings_update_never_writes_a_path_field() {
    for bad in [
        json!({"yfinance": {"python": "/tmp/evil"}}),
        json!({"schwab": {"token_path": "/tmp/evil"}}),
        json!({"schwab": {"env_file": "/tmp/evil"}}),
        json!({"tastytrade": {"env_file": "/tmp/evil"}}),
        json!({"market": {"state_dir": "/tmp/evil"}}),
        json!({"trades": {"root": "/tmp/evil"}}),
        json!({"yfinance": {"script": "/tmp/evil"}}),
    ] {
        assert!(
            serde_json::from_value::<SettingsPatch>(bad.clone()).is_err(),
            "{bad} should have been rejected by deny_unknown_fields"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let patch = SettingsPatch {
        trades: Some(TradesPatch {
            timezone: Some("America/Chicago".into()),
            tab: Some("Legs".into()),
            poll_secs: Some(0),
            cache: Some(true),
        }),
        schwab: Some(SchwabPatch {
            token_config_key: Some("paths.token_file".into()),
            app_key_env: Some("SCHWAB_APP_KEY".into()),
            app_secret_env: Some("SCHWAB_APP_SECRET".into()),
            refresh: Some(true),
        }),
        tastytrade: Some(TastytradePatch {
            enabled: Some(true),
            client_id_env: Some("TASTYTRADE_CLIENT_ID".into()),
            client_secret_env: Some("TASTYTRADE_CLIENT_SECRET".into()),
            refresh_token_env: Some("TASTYTRADE_REFRESH_TOKEN".into()),
            sandbox: Some(false),
            delayed: Some(false),
            api_version: Some("20250904".into()),
        }),
        thetadata: Some(ThetaDataPatch {
            enabled: Some(true),
            base_url: Some("http://127.0.0.1:25503".into()),
            greeks: Some(GreeksMode::ThetaData),
        }),
        yfinance: Some(YFinancePatch {
            enabled: Some(true),
        }),
        market: Some(MarketPatch {
            spot_sources: Some(vec!["schwab".into(), "yfinance".into()]),
            option_sources: Some(vec!["schwab".into(), "yfinance".into()]),
            refresh_secs_open: Some(15),
            refresh_secs_closed: Some(300),
            pause_when_hidden: Some(false),
        }),
        pricing: Some(PricingPatch {
            risk_free_rate: Some(0.04),
            dividend_yield: Some(0.01),
            weighted_vega_reference: Some("30d".into()),
            weighted_vega_exponent: Some(0.5),
        }),
        risk_graph: Some(RiskGraphPatch {
            points: Some(241),
            range_pct: Some(0.1),
            tplus_preset: Some("quarters".into()),
        }),
    };
    let path = settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    for banned in ["python", "token_path", "env_file", "state_dir", "script"] {
        assert!(!text.contains(banned), "{banned:?} found in:\n{text}");
    }
}

#[test]
fn a_round_trip_reloads_to_the_same_config() {
    let dir = tempfile::tempdir().unwrap();
    let base = config::Config::default();
    let patch = SettingsPatch {
        market: Some(MarketPatch {
            refresh_secs_open: Some(7),
            spot_sources: Some(vec!["yfinance".into(), "cache".into()]),
            ..Default::default()
        }),
        pricing: Some(PricingPatch {
            risk_free_rate: Some(0.05),
            weighted_vega_reference: Some("45d".into()),
            ..Default::default()
        }),
        risk_graph: Some(RiskGraphPatch {
            points: Some(101),
            ..Default::default()
        }),
        tastytrade: Some(TastytradePatch {
            enabled: Some(true),
            client_id_env: Some("TT_ID".into()),
            client_secret_env: Some("TT_SECRET".into()),
            refresh_token_env: Some("TT_REFRESH".into()),
            sandbox: Some(true),
            delayed: Some(true),
            api_version: Some("20260101".into()),
        }),
        ..Default::default()
    };
    let path = settings::write_patch_in(dir.path(), &base, &patch).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let loaded: config::Config = toml::from_str(&text).unwrap();
    assert_eq!(loaded, settings::apply(&base, &patch));
}

#[test]
fn the_pickers_write_the_four_path_keys() {
    let dir = tempfile::tempdir().unwrap();
    settings::write_python_in(dir.path(), Path::new("/opt/venv/bin/python3")).unwrap();
    settings::write_env_file_in(dir.path(), Path::new("/srv/schwab/secrets.env")).unwrap();
    settings::write_token_path_in(dir.path(), Path::new("/srv/schwab/token.json")).unwrap();
    settings::write_tastytrade_env_file_in(dir.path(), Path::new("/srv/tastytrade/secrets.env"))
        .unwrap();

    let path = settings::settings_path_in(dir.path());
    let text = std::fs::read_to_string(&path).unwrap();
    let doc: toml_edit::DocumentMut = text.parse().unwrap();
    assert_eq!(
        doc["yfinance"]["python"].as_str(),
        Some("/opt/venv/bin/python3")
    );
    assert_eq!(
        doc["schwab"]["env_file"].as_str(),
        Some("/srv/schwab/secrets.env")
    );
    assert_eq!(
        doc["schwab"]["token_path"].as_str(),
        Some("/srv/schwab/token.json")
    );
    assert_eq!(
        doc["tastytrade"]["env_file"].as_str(),
        Some("/srv/tastytrade/secrets.env")
    );

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn writing_the_token_path_does_not_touch_the_token_file() {
    let dir = tempfile::tempdir().unwrap();
    let token_dir = dir.path().join("token_dir");
    std::fs::create_dir_all(&token_dir).unwrap();
    let token_path = token_dir.join("schwab_token.json");
    std::fs::write(&token_path, b"{\"access_token\":\"do-not-touch\"}").unwrap();
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o400)).unwrap();

    let before_bytes = std::fs::read(&token_path).unwrap();
    let before_mtime = std::fs::metadata(&token_path).unwrap().modified().unwrap();

    let config_dir = dir.path().join("config_dir");
    settings::write_token_path_in(&config_dir, &token_path).unwrap();

    let after_bytes = std::fs::read(&token_path).unwrap();
    let after_mtime = std::fs::metadata(&token_path).unwrap().modified().unwrap();
    let after_mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;

    assert_eq!(before_bytes, after_bytes);
    assert_eq!(before_mtime, after_mtime);
    assert_eq!(after_mode, 0o400);
}

/// A hand-edited `wingspan.toml` must not be able to kill the app.
///
/// `yfinance = "python3"` is valid TOML and a plausible slip — a scalar bound
/// to a name the file uses as a section. `toml_edit` panics rather than
/// answers when asked to index it, and the four path pickers are synchronous
/// commands with no `spawn_blocking` catching a panic between them and the
/// webview, so this is the click that would end the process. Every writer in
/// the module has to come back with a sentence instead.
#[test]
fn a_scalar_where_a_table_belongs_is_a_sentence_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = settings::settings_path_in(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "# hand-edited, badly\nyfinance = \"python3\"\nmarket = 3\npricing = false\n",
    )
    .unwrap();

    // The picker's writer.
    let err = settings::write_python_in(dir.path(), Path::new("/opt/venv/bin/python3"))
        .expect_err("indexing a scalar must not be a panic");
    assert!(err.contains("yfinance"), "{err}");
    assert!(err.contains("not a [yfinance] table"), "{err}");

    // The typed patch's writer, top-level table and nested table alike.
    let patch = SettingsPatch {
        market: Some(MarketPatch {
            refresh_secs_open: Some(30),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
        .expect_err("indexing a scalar must not be a panic");
    assert!(err.contains("market"), "{err}");

    let patch = SettingsPatch {
        pricing: Some(PricingPatch {
            weighted_vega_exponent: Some(0.5),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
        .expect_err("indexing a scalar must not be a panic");
    assert!(err.contains("pricing"), "{err}");

    // And the refusal left the file exactly as the user wrote it.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# hand-edited, badly"), "{text}");
    assert!(text.contains("yfinance = \"python3\""), "{text}");
}

/// The tastytrade picker writes the path *string* and nothing else. The
/// credentials file belongs to whoever created it; wingspan only reads it,
/// and must not so much as touch its mtime while recording where it is.
#[test]
fn writing_the_tastytrade_env_file_does_not_touch_the_credentials_file() {
    let dir = tempfile::tempdir().unwrap();
    let secrets_dir = dir.path().join("secrets_dir");
    std::fs::create_dir_all(&secrets_dir).unwrap();
    let secrets = secrets_dir.join("tastytrade.env");
    std::fs::write(&secrets, b"TASTYTRADE_REFRESH_TOKEN=do-not-touch\n").unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o400)).unwrap();

    let before_bytes = std::fs::read(&secrets).unwrap();
    let before_mtime = std::fs::metadata(&secrets).unwrap().modified().unwrap();
    let before_listing = listing(&secrets_dir);

    let config_dir = dir.path().join("config_dir");
    settings::write_tastytrade_env_file_in(&config_dir, &secrets).unwrap();

    assert_eq!(before_bytes, std::fs::read(&secrets).unwrap());
    assert_eq!(
        before_mtime,
        std::fs::metadata(&secrets).unwrap().modified().unwrap()
    );
    assert_eq!(
        std::fs::metadata(&secrets).unwrap().permissions().mode() & 0o777,
        0o400
    );
    // No backup, no temp file, no lock left beside it.
    assert_eq!(before_listing, listing(&secrets_dir));
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A `[market]` list is a ladder of provider names, and the settings card is
/// where a typo in one is cheap to refuse: the user is actively typing, the
/// file has not been written, and the cost of the refusal is one sentence.
/// (`Config::validate` deliberately does *not* check this — a bad name in a
/// hand-edited file must still boot, or a typo would cost the user every
/// other setting they have.)
#[test]
fn a_market_source_that_is_not_a_provider_is_refused_with_the_list_of_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = std::fs::read(&path).unwrap();

    let patch = SettingsPatch {
        market: Some(MarketPatch {
            spot_sources: Some(vec!["schwab".into(), "tastyworks".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
        .expect_err("a name that is not a provider must not be written");
    assert!(err.contains("spot_sources"), "{err}");
    assert!(err.contains("\"tastyworks\""), "{err}");
    assert!(
        err.contains("tastytrade"),
        "the sentence lists the real names: {err}"
    );
    assert_eq!(before, std::fs::read(&path).unwrap());

    // And the real name goes through.
    let patch = SettingsPatch {
        market: Some(MarketPatch {
            spot_sources: Some(vec!["tastytrade".into(), "schwab".into()]),
            option_sources: Some(vec!["tastytrade".into(), "statement".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("tastytrade"), "{text}");
}

/// The refusal is about what the card just sent, never about what was already
/// in the file.
///
/// Nothing in the SPA edits the two source lists, so a bad name can only get
/// there by hand — and if that vetoed every save, the user would be locked out
/// of the whole form by a key no control on it can reach. Booting on a
/// hand-edited typo is deliberate (`Config::validate` leaves these lists
/// alone); saving has to be too.
#[test]
fn a_hand_edited_source_list_does_not_veto_an_unrelated_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());

    let mut current = config::Config::default();
    current.market.spot_sources = vec!["schwab".into(), "tastyworks".into()];
    current.market.option_sources = Vec::new();

    let patch = SettingsPatch {
        market: Some(MarketPatch {
            refresh_secs_open: Some(42),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &current, &patch)
        .expect("a typo the card cannot reach must not block an unrelated save");
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("refresh_secs_open = 42"));
}

/// Statement marks are registered option-only, so a spot ladder naming them
/// would be accepted here and then reported as unconfigured by the chain.
#[test]
fn statement_marks_are_a_legal_option_source_but_not_a_legal_spot_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = std::fs::read(&path).unwrap();

    let patch = SettingsPatch {
        market: Some(MarketPatch {
            spot_sources: Some(vec!["schwab".into(), "statement".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
        .expect_err("statement marks cannot lead a spot ladder");
    assert!(err.contains("spot_sources"), "{err}");
    assert!(err.contains("\"statement\""), "{err}");
    assert!(
        !err.contains(", statement"),
        "the legal-names list must not offer the name it just refused: {err}"
    );
    assert_eq!(before, std::fs::read(&path).unwrap());

    // The same name in the option ladder is fine.
    let patch = SettingsPatch {
        market: Some(MarketPatch {
            option_sources: Some(vec!["schwab".into(), "statement".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();
}

/// An empty ladder has nothing to fall back to — every quote would fail with
/// "no source", which reads like a broken app rather than a cleared field.
#[test]
fn an_empty_market_source_list_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let before = std::fs::read(&path).unwrap();

    for patch in [
        MarketPatch {
            spot_sources: Some(Vec::new()),
            ..Default::default()
        },
        MarketPatch {
            option_sources: Some(Vec::new()),
            ..Default::default()
        },
    ] {
        let patch = SettingsPatch {
            market: Some(patch),
            ..Default::default()
        };
        let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
            .expect_err("an empty ladder must not be written");
        assert!(err.contains("is empty"), "{err}");
    }
    assert_eq!(before, std::fs::read(&path).unwrap());
}

// ---------------------------------------------------------------- thetadata

/// The base URL is the one provider setting that arrives from JS as free
/// text: a valid one is written in its canonical form (with `/v3`, without a
/// trailing `/`, `localhost` kept as typed), and reloads to what `apply`
/// computed in memory.
#[test]
fn a_thetadata_patch_writes_the_canonical_base_url_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = seed(dir.path());
    let base = config::Config::default();
    let patch: SettingsPatch = serde_json::from_value(json!({
        "thetadata": {
            "enabled": false,
            "base_url": " http://localhost:25503/ ",
            "greeks": "thetadata"
        }
    }))
    .unwrap();
    settings::write_patch_in(dir.path(), &base, &patch).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# do not remove me"), "{text}");
    let doc: toml_edit::DocumentMut = text.parse().unwrap();
    assert_eq!(
        doc["thetadata"]["base_url"].as_str(),
        Some("http://localhost:25503/v3")
    );
    assert_eq!(doc["thetadata"]["greeks"].as_str(), Some("thetadata"));
    assert_eq!(doc["thetadata"]["enabled"].as_bool(), Some(false));

    let loaded: config::Config = toml::from_str(&text).unwrap();
    let applied = settings::apply(&base, &patch);
    assert_eq!(loaded.thetadata, applied.thetadata);
    assert_eq!(applied.thetadata.base_url, "http://localhost:25503/v3");
    assert!(loaded.validate().is_ok());
}

/// A bad URL is refused with `BadBaseUrl`'s sentence naming what was typed,
/// and the file is not touched.
#[test]
fn a_bad_thetadata_base_url_is_refused_and_writes_nothing() {
    for (bad, reason) in [
        (
            "ftp://127.0.0.1:25503",
            "it must start with http:// or https://",
        ),
        (
            "http://127.0.0.1:25503/v3/terminal/shutdown",
            "no path other than /v3",
        ),
        ("http://me:pw@127.0.0.1:25503", "user name or password"),
        ("http://127.0.0.1:25503/v3?format=csv", "query string"),
        ("   ", "it is empty"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = seed(dir.path());
        let patch = SettingsPatch {
            thetadata: Some(ThetaDataPatch {
                base_url: Some(bad.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = settings::write_patch_in(dir.path(), &config::Config::default(), &patch)
            .expect_err(bad);
        assert!(err.starts_with("[thetadata] base_url = "), "{err}");
        assert!(err.contains(bad.trim()), "{err}");
        assert!(err.contains(reason), "{bad}: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SEED, "{bad}");
    }
}

/// `greeks` is a closed vocabulary, and the patch type is closed too: serde
/// refuses anything else before any code runs.
#[test]
fn a_thetadata_patch_is_a_closed_shape() {
    for bad in [
        json!({"thetadata": {"greeks": "theta"}}),
        json!({"thetadata": {"greeks": "THETADATA "}}),
        json!({"thetadata": {"max_in_flight": 8}}),
        json!({"thetadata": {"path": "/terminal/shutdown"}}),
    ] {
        assert!(
            serde_json::from_value::<SettingsPatch>(bad.clone()).is_err(),
            "{bad} should have been rejected"
        );
    }
    let ok: SettingsPatch =
        serde_json::from_value(json!({"thetadata": {"greeks": "computed"}})).unwrap();
    assert_eq!(
        ok.thetadata.and_then(|t| t.greeks),
        Some(GreeksMode::Computed)
    );
}

/// The widened rosters: `thetadata` is a provider a `[market]` list may name.
#[test]
fn a_market_patch_may_name_thetadata() {
    let dir = tempfile::tempdir().unwrap();
    let patch = SettingsPatch {
        market: Some(MarketPatch {
            spot_sources: Some(vec!["thetadata".into(), "schwab".into()]),
            option_sources: Some(vec!["thetadata".into(), "statement".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    settings::write_patch_in(dir.path(), &config::Config::default(), &patch).unwrap();

    let bad = SettingsPatch {
        market: Some(MarketPatch {
            spot_sources: Some(vec!["theta".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = settings::write_patch_in(dir.path(), &config::Config::default(), &bad).unwrap_err();
    assert!(err.contains("thetadata"), "the roster names it: {err}");
}
