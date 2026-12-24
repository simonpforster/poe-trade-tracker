//! A circuit breaker: a state machine that stops a client from sending to a dependency that keeps
//! failing. It holds no lock and no clock; the caller passes `now` (a [`tokio::time::Instant`], so
//! tests can use paused time) and wraps the breaker in whatever synchronisation it needs.
//!
//! # States
//!
//! - **Closed**: requests go out. Consecutive failures are counted and any success resets the
//!   count. At [`BreakerConfig::failures`] in a row the breaker opens.
//! - **Open**: every request is refused without touching the dependency. The cool-down starts at
//!   [`BreakerConfig::cooldown`] and doubles on each open in a row, up to
//!   [`BreakerConfig::max_cooldown`]. A `hint` passed to [`Breaker::failure`] (a `Retry-After`
//!   from the dependency) wins when it is longer, even past the cap.
//! - **Half-open**: once the cool-down is over, exactly one logical call (a "probe") is admitted;
//!   the others are refused. The probe ends in one of two ways:
//!   [`Breaker::success`] closes the breaker and resets the growth, while [`Breaker::failure`]
//!   opens it again with the next, longer cool-down. [`Breaker::release_probe`] ends it without a
//!   verdict (its answer isn't complete yet, or told nothing about the dependency), so the next
//!   caller may probe. A probe that never reports at all is replaced after a minute.
//!
//! A late answer for a request sent before the breaker opened changes nothing: only the probe
//! closes or reopens it.

use std::time::Duration;

use tokio::time::Instant;

/// How long a refused caller is told to wait while the probe is in flight.
const PROBE_WAIT: Duration = Duration::from_secs(5);
/// A probe that never reported (its caller was dropped) is replaced after this long.
const STALE_PROBE: Duration = Duration::from_secs(60);

/// Settings for a [`Breaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerConfig {
    /// Consecutive failures that open the breaker.
    pub failures: u32,
    /// The first cool-down; it doubles on every open in a row.
    pub cooldown: Duration,
    /// The cap on the doubling cool-down (a longer `hint` still wins).
    pub max_cooldown: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failures: 5,
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_mins(15),
        }
    }
}

/// Where the breaker is, as a caller sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    /// Requests go out.
    #[default]
    Closed,
    /// Nothing is sent until the cool-down ends.
    Open,
    /// The cool-down is over: one request tests the dependency.
    HalfOpen,
}

/// A snapshot for status reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    pub phase: Phase,
    /// Failures in a row that the breaker has counted.
    pub consecutive_failures: u32,
    /// How much longer it stays open; only when `Open`.
    pub retry_in: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Closed,
    Open { until: Instant },
    HalfOpen { probe_since: Option<Instant> },
}

/// What a request may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// The breaker is closed: send it.
    Go,
    /// The one request that tests whether the dependency is back.
    Probe,
    /// Don't send it; try again after `retry_after`.
    Refused { retry_after: Duration },
}

/// A change of state worth a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// It opened for `cooldown`, after `failures` failures in a row.
    Opened { cooldown: Duration, failures: u32 },
    /// A probe succeeded.
    Closed,
}

/// The state machine; see the crate docs.
#[derive(Debug)]
pub struct Breaker {
    config: BreakerConfig,
    stage: Stage,
    consecutive: u32,
    /// Opens since the last close, for the cool-down's growth.
    opens: u32,
}

impl Breaker {
    #[must_use]
    pub fn new(config: BreakerConfig) -> Self {
        Self {
            config: BreakerConfig {
                failures: config.failures.max(1),
                ..config
            },
            stage: Stage::Closed,
            consecutive: 0,
            opens: 0,
        }
    }

    /// How long a request is refused for right now, without claiming anything.
    #[must_use]
    pub fn refusing_for(&self, now: Instant) -> Option<Duration> {
        match self.stage {
            Stage::Closed => None,
            Stage::Open { until } => {
                let left = until.saturating_duration_since(now);
                (!left.is_zero()).then_some(left)
            }
            Stage::HalfOpen { probe_since } => {
                probe_since.filter(|at| now.duration_since(*at) < STALE_PROBE)?;
                Some(PROBE_WAIT)
            }
        }
    }

    /// Ask to send a request. A `Probe` must be followed by `success` or `failure`.
    pub fn admit(&mut self, now: Instant) -> Admit {
        if let Stage::Open { until } = self.stage {
            if now < until {
                return Admit::Refused {
                    retry_after: until.duration_since(now),
                };
            }
            self.stage = Stage::HalfOpen { probe_since: None };
        }
        match self.stage {
            Stage::Closed => Admit::Go,
            Stage::HalfOpen { .. } => {
                if let Some(retry_after) = self.refusing_for(now) {
                    return Admit::Refused { retry_after };
                }
                self.stage = Stage::HalfOpen {
                    probe_since: Some(now),
                };
                Admit::Probe
            }
            Stage::Open { .. } => unreachable!("an open breaker was half-opened above"),
        }
    }

    /// A response arrived but its request isn't done (the body is still to come), or the
    /// request told us nothing about the dependency: a half-open breaker may take another probe.
    pub fn release_probe(&mut self) {
        if let Stage::HalfOpen { probe_since } = &mut self.stage {
            *probe_since = None;
        }
    }

    /// A whole request was answered, whatever the answer said about our query. Only this
    /// resets the count: a first step that succeeds and a second that fails, over and over, is a
    /// dependency that fails.
    pub fn success(&mut self) -> Option<Transition> {
        match self.stage {
            Stage::Closed => {
                self.consecutive = 0;
                None
            }
            Stage::HalfOpen { .. } => {
                self.stage = Stage::Closed;
                self.consecutive = 0;
                self.opens = 0;
                Some(Transition::Closed)
            }
            // A request sent before the breaker opened: only the probe closes it.
            Stage::Open { .. } => None,
        }
    }

    /// The dependency failed or refused a request. `hint` is how long it asked us to wait.
    pub fn failure(&mut self, now: Instant, hint: Option<Duration>) -> Option<Transition> {
        match self.stage {
            Stage::Closed => {
                self.consecutive = self.consecutive.saturating_add(1);
                (self.consecutive >= self.config.failures).then(|| self.open(now, hint))
            }
            Stage::HalfOpen { .. } => {
                self.consecutive = self.consecutive.saturating_add(1);
                Some(self.open(now, hint))
            }
            Stage::Open { .. } => None,
        }
    }

    fn open(&mut self, now: Instant, hint: Option<Duration>) -> Transition {
        self.opens = self.opens.saturating_add(1);
        let grown = self
            .config
            .cooldown
            .saturating_mul(1_u32 << (self.opens - 1).min(16))
            .min(self.config.max_cooldown);
        // The dependency's own word is honoured even past the cap.
        let cooldown = grown.max(hint.unwrap_or_default());
        self.stage = Stage::Open {
            until: now.checked_add(cooldown).unwrap_or(now),
        };
        Transition::Opened {
            cooldown,
            failures: self.consecutive,
        }
    }

    #[must_use]
    pub fn state(&self, now: Instant) -> State {
        let (phase, retry_in) = match self.stage {
            Stage::Closed => (Phase::Closed, None),
            Stage::Open { until } => {
                let left = until.saturating_duration_since(now);
                if left.is_zero() {
                    (Phase::HalfOpen, None)
                } else {
                    (Phase::Open, Some(left))
                }
            }
            Stage::HalfOpen { .. } => (Phase::HalfOpen, None),
        };
        State {
            phase,
            consecutive_failures: self.consecutive,
            retry_in,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOLDOWN: Duration = Duration::from_secs(10);

    fn breaker() -> Breaker {
        Breaker::new(BreakerConfig {
            failures: 3,
            cooldown: COOLDOWN,
            max_cooldown: Duration::from_secs(60),
        })
    }

    fn fail(b: &mut Breaker, now: Instant, times: u32) -> Option<Transition> {
        (0..times).filter_map(|_| b.failure(now, None)).last()
    }

    #[test]
    fn failures_under_the_threshold_keep_it_closed_and_a_success_resets_the_count() {
        let (mut b, now) = (breaker(), Instant::now());
        assert_eq!(fail(&mut b, now, 2), None);
        assert_eq!(b.success(), None);
        assert_eq!(fail(&mut b, now, 2), None);
        assert_eq!(b.admit(now), Admit::Go);
    }

    #[test]
    fn the_threshold_opens_it_and_it_refuses_until_the_cooldown_is_over() {
        let (mut b, now) = (breaker(), Instant::now());
        assert_eq!(
            fail(&mut b, now, 3),
            Some(Transition::Opened {
                cooldown: COOLDOWN,
                failures: 3
            })
        );
        assert_eq!(
            b.admit(now + Duration::from_secs(4)),
            Admit::Refused {
                retry_after: Duration::from_secs(6)
            }
        );
        assert_eq!(b.state(now).phase, Phase::Open);
        assert_eq!(b.admit(now + COOLDOWN), Admit::Probe);
    }

    #[test]
    fn only_one_probe_goes_through_and_a_success_closes_it() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        let later = now + COOLDOWN;
        assert_eq!(b.admit(later), Admit::Probe);
        assert_eq!(
            b.admit(later),
            Admit::Refused {
                retry_after: PROBE_WAIT
            }
        );
        assert_eq!(b.state(later).phase, Phase::HalfOpen);
        assert_eq!(b.success(), Some(Transition::Closed));
        assert_eq!(b.admit(later), Admit::Go);
        assert_eq!(b.state(later).consecutive_failures, 0);
    }

    #[test]
    fn a_failed_probe_reopens_with_a_longer_cooldown_up_to_the_cap() {
        let (mut b, mut now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        for expected in [20, 40, 60, 60] {
            now += Duration::from_secs(1000);
            assert_eq!(b.admit(now), Admit::Probe);
            let Some(Transition::Opened { cooldown, .. }) = b.failure(now, None) else {
                panic!("a failed probe reopens");
            };
            assert_eq!(cooldown, Duration::from_secs(expected));
        }
    }

    #[test]
    fn closing_resets_the_growth() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        let later = now + Duration::from_secs(100);
        b.admit(later);
        b.failure(later, None);
        let again = later + Duration::from_secs(100);
        b.admit(again);
        b.success();
        assert_eq!(
            fail(&mut b, again, 3),
            Some(Transition::Opened {
                cooldown: COOLDOWN,
                failures: 3
            })
        );
    }

    #[test]
    fn a_longer_retry_after_wins_even_past_the_cap() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 2);
        let hint = Duration::from_secs(3600);
        assert!(matches!(
            b.failure(now, Some(hint)),
            Some(Transition::Opened { cooldown, .. }) if cooldown == hint
        ));
        assert_eq!(b.refusing_for(now), Some(hint));
    }

    #[test]
    fn a_late_answer_while_open_changes_nothing() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        assert_eq!(b.success(), None);
        assert_eq!(b.failure(now, None), None);
        assert_eq!(b.state(now).phase, Phase::Open);
    }

    #[test]
    fn a_released_probe_lets_the_next_request_probe_and_closes_nothing() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        let probe = now + COOLDOWN;
        assert_eq!(b.admit(probe), Admit::Probe);
        b.release_probe();
        assert_eq!(b.state(probe).phase, Phase::HalfOpen);
        assert_eq!(b.admit(probe), Admit::Probe);
    }

    #[test]
    fn a_probe_that_never_reported_is_replaced() {
        let (mut b, now) = (breaker(), Instant::now());
        fail(&mut b, now, 3);
        let probe = now + COOLDOWN;
        assert_eq!(b.admit(probe), Admit::Probe);
        assert_eq!(b.admit(probe + STALE_PROBE), Admit::Probe);
    }
}
