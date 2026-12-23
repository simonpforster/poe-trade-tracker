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
    /// How much longer the client holds off the site (a 429 or a restriction).
    pub paused_for: Option<Duration>,
}
