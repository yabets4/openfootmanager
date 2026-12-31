use crate::end_of_season::{is_league_complete, is_season_complete};
use crate::game::Game;
use chrono::{Datelike, Duration, NaiveDate};
use domain::league::League;
use domain::season::{SeasonContext, SeasonPhase, TransferWindowContext, TransferWindowStatus};

const TRANSFER_WINDOW_PRESEASON_DAYS: i64 = 30;
const TRANSFER_WINDOW_POST_START_DAYS: i64 = 30;

/// One open period: both ends are inclusive, so `closes_on` is deadline day.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct TransferWindow {
    opens_on: NaiveDate,
    closes_on: NaiveDate,
}

pub fn refresh_game_context(game: &mut Game) {
    game.season_context = derive_season_context(game);
}

pub fn derive_season_context(game: &Game) -> SeasonContext {
    let Some(league) = crate::end_of_season::user_division(game) else {
        return SeasonContext::default();
    };

    let season_start = league_boundary_date(league, Boundary::Start);
    let season_end = league_boundary_date(league, Boundary::End);
    let current_date = game.clock.current_date.date_naive();

    let phase = if is_league_complete(league) {
        SeasonPhase::PostSeason
    } else if league_has_started(league) {
        SeasonPhase::InSeason
    } else {
        SeasonPhase::Preseason
    };

    let days_until_season_start = season_start.and_then(|start| {
        let days = (start - current_date).num_days();
        (days >= 0).then_some(days)
    });

    let transfer_window = derive_transfer_window_context(current_date, season_start);

    SeasonContext {
        phase,
        season_start: season_start.map(format_date),
        season_end: season_end.map(format_date),
        days_until_season_start,
        transfer_window,
        season_complete: is_season_complete(game),
    }
}

#[derive(Copy, Clone)]
enum Boundary {
    Start,
    End,
}

fn league_boundary_date(league: &League, boundary: Boundary) -> Option<NaiveDate> {
    league
        .fixtures
        .iter()
        .filter(|fixture| fixture.counts_for_league_standings())
        .filter_map(|fixture| NaiveDate::parse_from_str(&fixture.date, "%Y-%m-%d").ok())
        .reduce(|left, right| match boundary {
            Boundary::Start => left.min(right),
            Boundary::End => left.max(right),
        })
}

fn league_has_started(league: &League) -> bool {
    league.standings.iter().any(|entry| entry.played > 0)
        || league.fixtures.iter().any(|fixture| {
            fixture.counts_for_league_standings()
                && fixture.status == domain::league::FixtureStatus::Completed
        })
}

fn derive_transfer_window_context(
    current_date: NaiveDate,
    season_start: Option<NaiveDate>,
) -> TransferWindowContext {
    let Some(mut cycle_start) = season_start else {
        return TransferWindowContext::default();
    };

    let next_window = loop {
        let windows = transfer_windows_for_cycle(cycle_start);
        if let Some(window) = windows.into_iter().find(|w| current_date <= w.closes_on) {
            break window;
        }
        cycle_start = add_year_clamped(cycle_start);
    };

    let (status, days_until_opens, days_remaining) = if current_date < next_window.opens_on {
        (
            TransferWindowStatus::Closed,
            Some((next_window.opens_on - current_date).num_days()),
            None,
        )
    } else {
        let remaining = (next_window.closes_on - current_date).num_days();
        let status = if remaining == 0 {
            TransferWindowStatus::DeadlineDay
        } else {
            TransferWindowStatus::Open
        };
        (status, None, Some(remaining))
    };

    TransferWindowContext {
        status,
        opens_on: Some(format_date(next_window.opens_on)),
        closes_on: Some(format_date(next_window.closes_on)),
        days_until_opens,
        days_remaining,
    }
}

/// The windows of the season cycle beginning at `season_start`, in date order: the opening
/// window around the first fixture, then the mid-season January window when one fits between
/// this cycle's opening window and the next cycle's.
///
/// A calendar whose season starts in or just before January already has that January inside its
/// opening window, so it gets no separate mid-season window.
fn transfer_windows_for_cycle(season_start: NaiveDate) -> Vec<TransferWindow> {
    let opening = TransferWindow {
        opens_on: season_start - Duration::days(TRANSFER_WINDOW_PRESEASON_DAYS),
        closes_on: season_start + Duration::days(TRANSFER_WINDOW_POST_START_DAYS),
    };
    let next_cycle_start = add_year_clamped(season_start);
    let next_opening = TransferWindow {
        opens_on: next_cycle_start - Duration::days(TRANSFER_WINDOW_PRESEASON_DAYS),
        closes_on: next_cycle_start + Duration::days(TRANSFER_WINDOW_POST_START_DAYS),
    };
    let mut windows = vec![opening];
    let january_year = season_start.year() + 1;
    if let (Some(january_opens), Some(january_closes)) = (
        NaiveDate::from_ymd_opt(january_year, 1, 1),
        NaiveDate::from_ymd_opt(january_year, 1, 31),
    ) {
        let january = TransferWindow {
            opens_on: january_opens,
            closes_on: january_closes,
        };
        if january.opens_on > opening.closes_on && january.closes_on < next_opening.opens_on {
            windows.push(january);
        }
    }
    windows
}

fn format_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn add_year_clamped(date: NaiveDate) -> NaiveDate {
    let target_year = date.year() + 1;
    date.with_year(target_year).unwrap_or_else(|| {
        NaiveDate::from_ymd_opt(target_year, date.month(), 1)
            .and_then(|first_of_month| {
                first_of_month
                    .checked_add_months(chrono::Months::new(1))
                    .and_then(|next_month| next_month.checked_sub_signed(Duration::days(1)))
            })
            .expect("target year and month should produce a valid date")
    })
}

#[cfg(test)]
mod tests {
    use super::derive_season_context;
    use crate::clock::GameClock;
    use crate::game::Game;
    use chrono::{TimeZone, Utc};
    use domain::league::{
        Fixture, FixtureCompetition, FixtureStatus, League, MatchResult, StandingEntry,
    };
    use domain::manager::Manager;
    use domain::season::{SeasonPhase, TransferWindowStatus};
    use domain::team::Team;

    /// The dashboard decides whether to show the end-of-season screen, and it
    /// must agree with `advance_to_next_season`, which refuses to roll over
    /// unless `is_season_complete`. The screen used to be driven from the
    /// *first* competition in the list — in a generated world that is a foreign
    /// league on another calendar, so an English career whose season ended in
    /// April was told to wait for an Argentine Apertura that runs to October.
    /// The screen never appeared and the player could not continue.
    #[test]
    fn season_complete_reports_the_users_own_season_not_the_first_competition() {
        let mut ours = make_league(vec![
            make_fixture("f1", "2035-08-10", FixtureStatus::Completed, 1),
            make_fixture("f2", "2036-04-10", FixtureStatus::Completed, 2),
        ]);
        ours.id = "eng-d1".to_string();
        ours.participant_ids = vec!["team1".to_string(), "team2".to_string()];

        // A foreign league that sorts first and is still mid-season.
        let mut foreign = make_league(vec![
            make_fixture("g1", "2036-02-10", FixtureStatus::Completed, 1),
            make_fixture("g2", "2036-10-10", FixtureStatus::Scheduled, 2),
        ]);
        foreign.id = "ar-d1-apertura".to_string();
        foreign.country_id = Some("AR".to_string());
        foreign.participant_ids = vec!["team3".to_string(), "team4".to_string()];

        let mut game = make_game((2036, 4, 20), Some(ours.clone()));
        game.manager.hire("team1".to_string());
        ours.country_id = Some("ENG".to_string());
        game.competitions = vec![foreign, ours];

        let context = derive_season_context(&game);

        assert!(
            context.season_complete,
            "the user's own season is over, whatever the first competition is doing"
        );
        assert_eq!(context.phase, SeasonPhase::PostSeason);
    }

    /// Given the user's domestic league in competitions, first fixture 1 August, and a cup
    ///       swapped into the legacy mirror whose only match was completed in January
    /// When season context is derived on 10 July
    /// Then it is preseason from the domestic league, not in-season from the cup the turn loop left
    #[test]
    fn season_context_follows_the_users_league_not_a_cup_left_in_the_mirror() {
        let mut ours = make_league(vec![make_fixture(
            "f1",
            "2026-08-01",
            FixtureStatus::Scheduled,
            1,
        )]);
        ours.id = "eng-d1".to_string();
        ours.participant_ids = vec!["team1".to_string(), "team2".to_string()];

        let mut cup = make_league(vec![make_fixture(
            "cup1",
            "2026-01-15",
            FixtureStatus::Completed,
            1,
        )]);
        cup.id = "cup".to_string();
        cup.kind = domain::league::CompetitionType::Cup;
        cup.participant_ids = vec!["team1".to_string(), "team2".to_string()];

        let mut game = make_game((2026, 7, 10), Some(cup));
        game.manager.hire("team1".to_string());
        game.competitions = vec![ours];

        let context = derive_season_context(&game);

        assert_eq!(context.phase, SeasonPhase::Preseason);
        assert_eq!(context.season_start.as_deref(), Some("2026-08-01"));
    }

    /// Given a manager who has never had a club, and a league sitting in the legacy mirror
    /// When season context is derived
    /// Then it is the default: a never-employed manager follows no division
    #[test]
    fn a_never_employed_manager_has_the_default_season_context() {
        let league = make_league(vec![make_fixture(
            "fx1",
            "2026-08-01",
            FixtureStatus::Scheduled,
            1,
        )]);
        let mut game = make_game((2026, 7, 10), Some(league));
        game.manager = Manager::new(
            "mgr1".to_string(),
            "Alex".to_string(),
            "Manager".to_string(),
            "1980-01-01".to_string(),
            "England".to_string(),
        );

        let context = derive_season_context(&game);

        assert_eq!(context, domain::season::SeasonContext::default());
    }

    fn make_team(id: &str, name: &str) -> Team {
        Team::new(
            id.to_string(),
            name.to_string(),
            name.to_string(),
            "England".to_string(),
            "Test City".to_string(),
            format!("{} Ground", name),
            20_000,
        )
    }

    fn make_fixture(id: &str, date: &str, status: FixtureStatus, matchday: u32) -> Fixture {
        Fixture {
            id: id.to_string(),
            matchday,
            date: date.to_string(),
            home_team_id: "team1".to_string(),
            away_team_id: "team2".to_string(),
            competition: FixtureCompetition::League,
            status: status.clone(),
            result: (status == FixtureStatus::Completed).then_some(MatchResult {
                home_goals: 1,
                away_goals: 0,
                home_scorers: vec![],
                away_scorers: vec![],
                report: None,
                home_penalties: None,
                away_penalties: None,
                expected_points: None,
            }),
            ..Default::default()
        }
    }

    fn make_league(fixtures: Vec<Fixture>) -> League {
        League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2036,
            fixtures,
            standings: vec![
                StandingEntry::new("team1".to_string()),
                StandingEntry::new("team2".to_string()),
            ],
            ..Default::default()
        }
    }

    fn make_game(current_date: (i32, u32, u32), league: Option<League>) -> Game {
        let clock = GameClock::new(
            Utc.with_ymd_and_hms(current_date.0, current_date.1, current_date.2, 12, 0, 0)
                .unwrap(),
        );
        let mut manager = Manager::new(
            "mgr1".to_string(),
            "Alex".to_string(),
            "Manager".to_string(),
            "1980-01-01".to_string(),
            "England".to_string(),
        );
        manager.hire("team1".to_string());
        let mut game = Game::new(
            clock,
            manager,
            vec![
                make_team("team1", "Alpha FC"),
                make_team("team2", "Beta FC"),
            ],
            vec![],
            vec![],
            vec![],
        );
        game.league = league;
        game
    }

    #[test]
    fn derives_preseason_context_before_first_fixture() {
        let league = League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![make_fixture(
                "fx1",
                "2026-08-01",
                FixtureStatus::Scheduled,
                1,
            )],
            standings: vec![
                StandingEntry::new("team1".to_string()),
                StandingEntry::new("team2".to_string()),
            ],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        };
        let game = make_game((2026, 7, 10), Some(league));

        let context = derive_season_context(&game);

        assert_eq!(context.phase, SeasonPhase::Preseason);
        assert_eq!(context.season_start.as_deref(), Some("2026-08-01"));
        assert_eq!(context.days_until_season_start, Some(22));
        assert_eq!(context.transfer_window.status, TransferWindowStatus::Open);
        assert_eq!(context.transfer_window.days_remaining, Some(52));
    }

    #[test]
    fn derives_deadline_day_window_status() {
        let league = League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![make_fixture(
                "fx1",
                "2026-08-01",
                FixtureStatus::Scheduled,
                1,
            )],
            standings: vec![
                StandingEntry::new("team1".to_string()),
                StandingEntry::new("team2".to_string()),
            ],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        };
        let game = make_game((2026, 8, 31), Some(league));

        let context = derive_season_context(&game);

        assert_eq!(
            context.transfer_window.status,
            TransferWindowStatus::DeadlineDay
        );
        assert_eq!(context.transfer_window.days_remaining, Some(0));
    }

    #[test]
    fn derives_the_january_window_after_the_opening_window_has_closed() {
        let league = League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![make_fixture(
                "fx1",
                "2026-08-01",
                FixtureStatus::Completed,
                1,
            )],
            standings: vec![
                StandingEntry::new("team1".to_string()),
                StandingEntry::new("team2".to_string()),
            ],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        };
        let game = make_game((2026, 9, 15), Some(league));

        let context = derive_season_context(&game);

        assert_eq!(context.transfer_window.status, TransferWindowStatus::Closed);
        assert_eq!(
            context.transfer_window.opens_on.as_deref(),
            Some("2027-01-01")
        );
        assert_eq!(
            context.transfer_window.closes_on.as_deref(),
            Some("2027-01-31")
        );
        assert_eq!(context.transfer_window.days_until_opens, Some(108));
        assert_eq!(context.transfer_window.days_remaining, None);
    }

    fn league_starting(season_start: &str) -> League {
        League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![make_fixture(
                "fx1",
                season_start,
                FixtureStatus::Completed,
                1,
            )],
            standings: vec![
                StandingEntry::new("team1".to_string()),
                StandingEntry::new("team2".to_string()),
            ],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn the_january_window_is_open_and_has_a_deadline_day() {
        let league = league_starting("2026-08-01");

        let mid_january = derive_season_context(&make_game((2027, 1, 10), Some(league.clone())));
        assert_eq!(
            mid_january.transfer_window.status,
            TransferWindowStatus::Open
        );
        assert_eq!(
            mid_january.transfer_window.opens_on.as_deref(),
            Some("2027-01-01")
        );
        assert_eq!(
            mid_january.transfer_window.closes_on.as_deref(),
            Some("2027-01-31")
        );
        assert_eq!(mid_january.transfer_window.days_remaining, Some(21));
        assert_eq!(mid_january.transfer_window.days_until_opens, None);

        let deadline = derive_season_context(&make_game((2027, 1, 31), Some(league.clone())));
        assert_eq!(
            deadline.transfer_window.status,
            TransferWindowStatus::DeadlineDay
        );
        assert_eq!(deadline.transfer_window.days_remaining, Some(0));

        let after = derive_season_context(&make_game((2027, 2, 1), Some(league)));
        assert_eq!(after.transfer_window.status, TransferWindowStatus::Closed);
        assert_eq!(
            after.transfer_window.opens_on.as_deref(),
            Some("2027-07-02"),
            "after January the next window is the 2027 opening window"
        );
        assert_eq!(after.transfer_window.days_until_opens, Some(151));
        assert_eq!(after.transfer_window.days_remaining, None);
    }

    #[test]
    fn a_january_starting_season_keeps_its_single_opening_window() {
        let league = league_starting("2026-01-10");

        let during_opening = derive_season_context(&make_game((2026, 1, 15), Some(league.clone())));
        assert_eq!(
            during_opening.transfer_window.status,
            TransferWindowStatus::Open
        );

        let mid_year = derive_season_context(&make_game((2026, 6, 1), Some(league)));
        assert_eq!(
            mid_year.transfer_window.status,
            TransferWindowStatus::Closed
        );
        assert_eq!(
            mid_year.transfer_window.opens_on.as_deref(),
            Some("2026-12-11"),
            "January 2027 is inside next season's opening window, not a separate window"
        );
        assert_eq!(
            mid_year.transfer_window.closes_on.as_deref(),
            Some("2027-02-09")
        );
    }

    #[test]
    fn derives_in_season_context_after_matches_begin() {
        let mut alpha = StandingEntry::new("team1".to_string());
        alpha.record_result(2, 1);
        let mut beta = StandingEntry::new("team2".to_string());
        beta.record_result(1, 2);
        let league = League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![make_fixture(
                "fx1",
                "2026-08-01",
                FixtureStatus::Completed,
                1,
            )],
            standings: vec![alpha, beta],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        };
        let game = make_game((2026, 8, 5), Some(league));

        let context = derive_season_context(&game);

        assert_eq!(context.phase, SeasonPhase::InSeason);
        assert_eq!(context.days_until_season_start, None);
        assert_eq!(context.transfer_window.status, TransferWindowStatus::Open);
    }

    #[test]
    fn derives_postseason_context_once_league_is_complete() {
        let mut alpha = StandingEntry::new("team1".to_string());
        alpha.record_result(2, 1);
        let mut beta = StandingEntry::new("team2".to_string());
        beta.record_result(1, 2);
        let league = League {
            id: "league1".to_string(),
            name: "Premier Division".to_string(),
            season: 2026,
            fixtures: vec![
                make_fixture("fx1", "2026-08-01", FixtureStatus::Completed, 1),
                make_fixture("fx2", "2026-08-08", FixtureStatus::Completed, 2),
            ],
            standings: vec![alpha, beta],
            transfer_log: vec![],
            transfer_rumours: vec![],
            ..Default::default()
        };
        let game = make_game((2026, 8, 9), Some(league));

        let context = derive_season_context(&game);

        assert_eq!(context.phase, SeasonPhase::PostSeason);
        assert_eq!(context.season_end.as_deref(), Some("2026-08-08"));
    }
}
