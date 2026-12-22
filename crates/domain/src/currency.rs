/// A currency as the trade site and the rate sources spell it (`divine`, `chaos`, `gcp`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CurrencyId(String);

impl CurrencyId {
    /// `None` for a blank id.
    #[must_use]
    pub fn new(id: &str) -> Option<Self> {
        let id = id.trim();
        (!id.is_empty()).then(|| Self(id.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn exalted() -> Self {
        Self("exalted".into())
    }

    #[must_use]
    pub fn chaos() -> Self {
        Self("chaos".into())
    }

    #[must_use]
    pub fn divine() -> Self {
        Self("divine".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_blank_ids_and_trims() {
        assert_eq!(CurrencyId::new("  "), None);
        assert_eq!(CurrencyId::new(" gcp "), CurrencyId::new("gcp"));
    }
}
