/// What the trade site's limits allow, for the scheduler to pace at.
pub trait TradeBudget: Send + Sync {
    /// Searches an hour the limits sustain with the margin kept free; `None`
    /// until a response has shown them.
    fn sustained_searches_per_hour(&self) -> Option<f64>;
}
