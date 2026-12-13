//! Time travel's wire half: what `time_travel` reports, and how a
//! `set_time_travel` request becomes the instant [`AppState::set_time_by`]
//! moves the app to.
//!
//! The app half — the in-place switch, fetch-then-commit, the as-of book —
//! is [`AppState::set_time`]. This module only reads the state and does
//! arithmetic on the session grid ([`wingspan_core::timeline`]): every
//! instant the app can be looking at is a grid instant of a New York regular
//! session, and every button says in advance where it would land
//! ([`TimeSteps`]), so the SPA disables exactly the buttons the server would
//! refuse.
//!
//! Two clocks are involved and never confused: the **present**
//! ([`AppState::wall_now`]) bounds every move (never the future), and the
//! **app time** ([`AppState::now`]: the selected instant while travelling,
//! the present when live) is where a relative step starts.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use chrono_tz::America::New_York;
use wingspan_core::calendar::{close_time, is_trading_day, market_date};
use wingspan_core::timeline;

use crate::dto::{TimeSession, TimeSteps, TimeTravel, TimeTravelRequest};
use crate::error::{ApiError, ErrorKind};
use crate::state::AppState;

/// `reason` when no history provider is configured — the one sentence the
/// disabled control shows.
pub const UNAVAILABLE_REASON: &str =
    "Option data is not available for past times: no configured market-data provider has \
     historical option prices.";

/// The zone every grid instant, `date` and `time` is read in.
pub const TIMEZONE: &str = "America/New_York";

/// `2026-08-24 10:00 New York time` — how a refusal names an instant. New
/// York, not the machine's zone: the grid, the sessions and the `time` a
/// request carries are all New York wall-clock.
#[must_use]
pub fn new_york_label(at: DateTime<Utc>) -> String {
    format!(
        "{} New York time",
        at.with_timezone(&New_York).format("%Y-%m-%d %H:%M")
    )
}

/// 422 `history-unavailable`: no provider can serve the past.
#[must_use]
pub fn history_unavailable() -> ApiError {
    ApiError::new(
        ErrorKind::Unprocessable,
        "history-unavailable",
        UNAVAILABLE_REASON,
    )
}

fn out_of_range(detail: impl Into<String>) -> ApiError {
    ApiError::new(ErrorKind::Unprocessable, "out-of-range", detail)
}

/// One of the six step buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    MinusDay,
    MinusHour,
    MinusQuarter,
    PlusQuarter,
    PlusHour,
    PlusDay,
}

impl Step {
    /// Every step, in the order the bar lays them out.
    pub const ALL: [Step; 6] = [
        Step::MinusDay,
        Step::MinusHour,
        Step::MinusQuarter,
        Step::PlusQuarter,
        Step::PlusHour,
        Step::PlusDay,
    ];

    /// The wire spelling (`"-1d"` … `"+1d"`), or `None`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim() {
            "-1d" => Step::MinusDay,
            "-1h" => Step::MinusHour,
            "-15m" => Step::MinusQuarter,
            "+15m" => Step::PlusQuarter,
            "+1h" => Step::PlusHour,
            "+1d" => Step::PlusDay,
            _ => return None,
        })
    }

    fn forward(self) -> bool {
        matches!(self, Step::PlusQuarter | Step::PlusHour | Step::PlusDay)
    }

    /// Where this step lands from `from` along the session grid.
    #[must_use]
    pub fn apply(self, from: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Step::MinusDay => timeline::step_days(from, -1),
            Step::MinusHour => timeline::step_minutes(from, -60),
            Step::MinusQuarter => timeline::step_minutes(from, -15),
            Step::PlusQuarter => timeline::step_minutes(from, 15),
            Step::PlusHour => timeline::step_minutes(from, 60),
            Step::PlusDay => timeline::step_days(from, 1),
        }
    }
}

/// Where a step starts: the selected instant while travelling, else the
/// present's grid anchor (so `-15m` at 10:07 lands on 09:45, the quarter
/// before the one the present is in).
fn step_base(state: &AppState) -> DateTime<Utc> {
    state
        .travelling_at()
        .unwrap_or_else(|| timeline::anchor(state.wall_now()))
}

/// Where `step` would land, or `None` when the server would refuse it: a
/// forward step at Live (there is nothing after the present), a target after
/// the present, or one before the history's first instant.
fn landing(state: &AppState, step: Step, earliest: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    let travelling = state.travelling_at();
    if step.forward() && travelling.is_none() {
        return None;
    }
    let target = step.apply(step_base(state));
    if target > state.wall_now() {
        return None;
    }
    if earliest.is_some_and(|earliest| target < earliest) {
        return None;
    }
    Some(target)
}

/// `time_travel`: the app's clock and what each control may do.
#[must_use]
pub fn describe(state: &AppState) -> TimeTravel {
    let names = state.history_names();
    let available = !names.is_empty();
    let present = state.wall_now();
    let travelling = state.travelling_at();
    let at = travelling.unwrap_or(present);
    let date = market_date(at);
    let earliest = if available {
        state.history_earliest()
    } else {
        None
    };
    let steps = if available {
        let land = |step| landing(state, step, earliest);
        TimeSteps {
            minus_1d: land(Step::MinusDay),
            minus_1h: land(Step::MinusHour),
            minus_15m: land(Step::MinusQuarter),
            plus_15m: land(Step::PlusQuarter),
            plus_1h: land(Step::PlusHour),
            plus_1d: land(Step::PlusDay),
        }
    } else {
        TimeSteps::default()
    };
    TimeTravel {
        available,
        reason: (!available).then(|| UNAVAILABLE_REASON.to_owned()),
        provider: available.then(|| names.join(", ")),
        live: travelling.is_none(),
        at,
        present,
        date,
        earliest: earliest.map(market_date),
        session: timeline::session(date).map(|s| TimeSession {
            open: s.open,
            close: s.close,
        }),
        steps,
        timezone: TIMEZONE,
    }
}

/// The instant a request asks for — `Ok(None)` is Live — read against the
/// state as it is **now**. [`AppState::set_time_by`] calls this under its
/// locks, so two step clicks racing each other apply one after the other
/// rather than both stepping from the same instant.
///
/// Exactly one of `live`, `at`, `step`, `date` (400 `bad-request`
/// otherwise). Any move away from Live with no history provider is 422
/// `history-unavailable` before the request is looked at further. A target
/// after the present is left for [`AppState::set_time`] to refuse (422
/// `out-of-range`), as is one before the history's first instant (422
/// `no-history`) — except where this function can say something more
/// precise first (a `date` that did not trade, or one in the future).
pub fn target_of(
    state: &AppState,
    request: &TimeTravelRequest,
) -> Result<Option<DateTime<Utc>>, ApiError> {
    let given = [
        request.live.is_some(),
        request.at.is_some(),
        request.step.is_some(),
        request.date.is_some(),
    ]
    .into_iter()
    .filter(|given| *given)
    .count();
    if given != 1 {
        return Err(ApiError::bad_request(
            "give exactly one of `live`, `at`, `step` or `date`",
        ));
    }
    if request.time.is_some() && request.date.is_none() {
        return Err(ApiError::bad_request("`time` goes with `date`"));
    }
    if let Some(live) = request.live {
        return if live {
            Ok(None)
        } else {
            Err(ApiError::bad_request(
                "`live` can only be `true`; to leave Live, give `at`, `step` or `date`",
            ))
        };
    }
    if state.history_names().is_empty() {
        return Err(history_unavailable());
    }
    if let Some(at) = &request.at {
        let at = DateTime::parse_from_rfc3339(at.trim()).map_err(|_| {
            ApiError::bad_request(format!(
                "`at` must be an RFC 3339 instant like 2026-08-31T14:00:00Z, not `{at}`"
            ))
        })?;
        return Ok(Some(timeline::anchor(at.with_timezone(&Utc))));
    }
    if let Some(step) = &request.step {
        let step = Step::parse(step).ok_or_else(|| {
            ApiError::bad_request(format!(
                "`step` must be one of -1d, -1h, -15m, +15m, +1h, +1d, not `{step}`"
            ))
        })?;
        if step.forward() && state.travelling_at().is_none() {
            return Err(out_of_range(
                "the app is live; there is nothing after the present to step forward to",
            ));
        }
        return Ok(Some(step.apply(step_base(state))));
    }
    let Some(date) = &request.date else {
        return Err(ApiError::bad_request(
            "give exactly one of `live`, `at`, `step` or `date`",
        ));
    };
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
        .map_err(|_| ApiError::bad_request(format!("`date` must be YYYY-MM-DD, not `{date}`")))?;
    at_date(state, date, request.time.as_deref()).map(Some)
}

/// A `{ date, time? }` request's instant: see `docs/IPC.md`.
fn at_date(
    state: &AppState,
    date: NaiveDate,
    time: Option<&str>,
) -> Result<DateTime<Utc>, ApiError> {
    let present = state.wall_now();
    if date > market_date(present) {
        return Err(out_of_range(format!(
            "{date} is in the future; the latest day to look at is {}",
            market_date(present)
        )));
    }
    if !is_trading_day(date) {
        return Err(out_of_range(format!(
            "the market was closed on {date}; pick a trading day"
        )));
    }
    let time_of_day = match time {
        Some(text) => NaiveTime::parse_from_str(text.trim(), "%H:%M")
            .or_else(|_| NaiveTime::parse_from_str(text.trim(), "%H:%M:%S"))
            .map_err(|_| {
                ApiError::bad_request(format!(
                    "`time` must be HH:MM, New York wall-clock time, not `{text}`"
                ))
            })?,
        None => match state.travelling_at() {
            // Travelling: keep the time of day the trader is looking at.
            Some(at) => at.with_timezone(&New_York).time(),
            // Live: the present's time of day when it is inside a session
            // (the same moment on the picked day), else that day's close.
            None => match timeline::session(market_date(present)) {
                Some(s) if s.open <= present && present <= s.close => {
                    present.with_timezone(&New_York).time()
                }
                _ => close_time(date),
            },
        },
    };
    let target = timeline::at_date(date, time_of_day)
        .ok_or_else(|| out_of_range(format!("the market was closed on {date}")))?;
    // Today at a time still to come: the latest moment there is.
    Ok(if target > present {
        timeline::anchor(present)
    } else {
        target
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_round_trips_its_wire_spelling() {
        for (text, step) in [
            ("-1d", Step::MinusDay),
            ("-1h", Step::MinusHour),
            ("-15m", Step::MinusQuarter),
            ("+15m", Step::PlusQuarter),
            ("+1h", Step::PlusHour),
            ("+1d", Step::PlusDay),
        ] {
            assert_eq!(Step::parse(text), Some(step));
        }
        assert_eq!(Step::parse("+2d"), None);
        assert_eq!(Step::parse("15m"), None);
        assert_eq!(Step::ALL.iter().filter(|s| s.forward()).count(), 3);
    }

    #[test]
    fn an_instant_is_named_on_the_new_york_clock() {
        let at = DateTime::parse_from_rfc3339("2026-08-24T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(new_york_label(at), "2026-08-24 10:00 New York time");
    }
}
