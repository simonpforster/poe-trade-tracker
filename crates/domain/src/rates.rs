use std::collections::HashMap;

use crate::currency::CurrencyId;

/// What one unit of each currency is worth in the realm's base currency.
#[derive(Debug, Clone, PartialEq)]
pub struct RateTable {
    rates: HashMap<CurrencyId, f64>,
    base_per_divine: f64,
}

impl RateTable {
    /// Rates that aren't finite and positive are dropped, and the base currency is
    /// always 1. `None` when there is no divine rate, since every snapshot freezes it.
    #[must_use]
    pub fn new(
        base: &CurrencyId,
        rates: impl IntoIterator<Item = (CurrencyId, f64)>,
    ) -> Option<Self> {
        let mut rates: HashMap<_, _> = rates
            .into_iter()
            .filter(|(_, rate)| rate.is_finite() && *rate > 0.0)
            .collect();
        rates.insert(base.clone(), 1.0);
        let base_per_divine = *rates.get(&CurrencyId::divine())?;
        Some(Self {
            rates,
            base_per_divine,
        })
    }

    #[must_use]
    pub fn rate(&self, currency: &CurrencyId) -> Option<f64> {
        self.rates.get(currency).copied()
    }

    /// Base currency per divine, frozen on each snapshot.
    #[must_use]
    pub fn base_per_divine(&self) -> f64 {
        self.base_per_divine
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.rates.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rates.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> CurrencyId {
        CurrencyId::new(s).unwrap()
    }

    #[test]
    fn keeps_valid_rates_and_pins_the_base_to_one() {
        let table = RateTable::new(
            &CurrencyId::exalted(),
            [
                (id("divine"), 300.0),
                (id("exalted"), 7.0),
                (id("bad"), f64::NAN),
                (id("zero"), 0.0),
                (id("chaos"), 11.5),
            ],
        )
        .unwrap();
        assert_eq!(table.base_per_divine(), 300.0);
        assert_eq!(table.rate(&id("exalted")), Some(1.0));
        assert_eq!(table.rate(&id("chaos")), Some(11.5));
        assert_eq!(table.rate(&id("bad")), None);
        assert_eq!(table.rate(&id("zero")), None);
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn needs_a_divine_rate() {
        assert_eq!(
            RateTable::new(&CurrencyId::chaos(), [(id("alch"), 0.02)]),
            None
        );
    }

    #[test]
    fn a_table_is_never_empty() {
        let table = RateTable::new(&CurrencyId::exalted(), [(id("divine"), 300.0)]).unwrap();
        assert!(!table.is_empty());
    }
}
