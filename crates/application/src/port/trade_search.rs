use async_trait::async_trait;
use poe_trade_tracker_domain::search::Search;

/// One listing as the trade site returned it: the price in the currency the
/// seller chose, and what storage keeps about the listing (ADR 0002).
#[derive(Debug, Clone, PartialEq)]
pub struct TradeListing {
    /// The site's listing id (a hash), the listing's identity. The item's id
    /// is the same hash, so it isn't kept apart.
    pub listing_id: String,
    pub amount: f64,
    /// The trade site's currency id, e.g. `divine`, `exalted` or `chaos`.
    pub currency: String,
    /// When the site indexed the listing, in unix seconds.
    pub indexed_at: Option<i64>,
    /// The seller's account name. Personal data: never public (ADR 0001).
    pub seller: Option<String>,
}

/// What a search found: the site's count, and its cheapest instant buyout
/// listings, cheapest first.
///
/// Whether that is priced, empty, expired or unconvertible is for the pricing
/// use case to decide.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchListings {
    /// Listings matching the search, of which `listings` are the cheapest.
    pub total: u32,
    pub listings: Vec<TradeListing>,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum TradeError {
    /// The trade site can't run the search: it rejects the query it holds
    /// (e.g. a stat that no longer exists).
    #[error("the trade search has expired or can't be read")]
    SearchExpired,
    /// We are at the trade site's rate limit; searching now would be refused.
    #[error("trade search is rate limited for {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },
    /// Too many requests are already waiting for the trade site.
    #[error("too many trade requests are waiting")]
    QueueFull,
    #[error("trade site unavailable: {0}")]
    Unavailable(String),
    #[error("unexpected response from trade site: {0}")]
    InvalidResponse(String),
}

/// Which lane a request takes in front of the site (poe-queue ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradePriority {
    /// Someone just asked (a new search's first snapshot): first in line, and
    /// kept until the site answers.
    Interactive,
    /// The scheduled refresh: after everyone else.
    Background,
}

/// Searches the official trade site. Its rate limits are strict, so callers
/// search only when they need a new snapshot.
#[async_trait]
pub trait TradeSearch: Send + Sync {
    /// Run the search again: instant buyout listings only, cheapest first,
    /// in the realm and league it names.
    async fn listings(
        &self,
        search: &Search,
        priority: TradePriority,
    ) -> Result<SearchListings, TradeError>;
}
