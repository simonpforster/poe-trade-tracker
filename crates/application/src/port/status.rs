use std::time::Duration;

/// What the trade client knows about itself, for the status endpoint.
pub trait TradeStatus: Send + Sync {
    fn trade_status(&self) -> TradeState;
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TradeState {
    /// Searches an hour the limits sustain with the margin kept free; `None` until a
    /// response has shown them.
    pub sustained_per_hour: Option<f64>,
    /// Requests waiting or running, per lane.
    pub queued_interactive: usize,
    pub queued_background: usize,
    /// How much longer the client holds off the site (a 429, a restriction or an open breaker).
    pub paused_for: Option<Duration>,
    pub breaker: BreakerState,
    /// Searches the background lane sent to the site in the last hour.
    pub background_sent_last_hour: u32,
    /// The queue has been running a whole hour, so the count above is whole.
    pub sent_history_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BreakerPhase {
    /// Requests go out.
    #[default]
    Closed,
    /// The site kept failing: nothing is sent until the cool-down ends.
    Open,
    /// The cool-down is over: one request tests the site.
    HalfOpen,
}

/// The circuit breaker in front of the trade site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BreakerState {
    pub phase: BreakerPhase,
    /// Failures in a row that the breaker has counted.
    pub consecutive_failures: u32,
    /// How much longer it stays open; only when `Open`.
    pub retry_in: Option<Duration>,
}
