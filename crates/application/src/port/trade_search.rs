use async_trait::async_trait;
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::search::Search;

/// One listing as the trade site returned it: the price in the currency the
/// seller chose, and what storage keeps about the listing (ADR 0002).
#[derive(Clone, PartialEq)]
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
    /// The item, as far as the allowlist keeps it (`None` when the site's item was unreadable).
    pub item: Option<Item>,
}

// Written by hand so that `{:?}` never prints a seller's account name.
impl std::fmt::Debug for TradeListing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TradeListing")
            .field("listing_id", &self.listing_id)
            .field("amount", &self.amount)
            .field("currency", &self.currency)
            .field("indexed_at", &self.indexed_at)
            .field("item", &self.item)
            .field("seller", &self.seller.as_ref().map(|_| "<redacted>"))
            .finish()
    }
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
    /// The breaker is open: the site kept failing, so nothing is sent for a while. The
    /// request never reached the network.
    #[error("trade site circuit open for {retry_after_secs}s")]
    CircuitOpen { retry_after_secs: u64 },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_has_the_seller() {
        let listing = TradeListing {
            listing_id: "abc".into(),
            amount: 1.5,
            currency: "divine".into(),
            indexed_at: Some(1),
            seller: Some("SomeAccount#1234".into()),
            item: None,
        };
        let found = SearchListings {
            total: 1,
            listings: vec![listing.clone()],
        };
        let shown = format!("{listing:?} {found:?}");
        assert!(!shown.contains("SomeAccount"), "{shown}");
        assert!(shown.contains("abc"));
    }
}
