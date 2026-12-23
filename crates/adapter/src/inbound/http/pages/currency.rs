//! Showing a price: which currency an amount is in, and its icon.
//!
//! Divine when an amount is worth a divine or more, else the realm's base currency;
//! a chart picks one for the whole series. Icons are the trade site's own, from the
//! same CDN as poe-queue's (the CSP allows the host).

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, median};

use super::common::{PageError, Unit};
use crate::inbound::http::chart::price;

const POE1_ART: &str = "https://web.poecdn.com/image/Art/2DItems/Currency/";
const POE2_DIVINE: &str = "https://web.poecdn.com/gen/image/WzI1LDE0LHsiZiI6IjJESXRlbXMvQ3VycmVuY3kvQ3VycmVuY3lNb2RWYWx1ZXMiLCJzY2FsZSI6MSwicmVhbG0iOiJwb2UyIn1d/2986e220b3/CurrencyModValues.png";
const POE2_EXALTED: &str = "https://web.poecdn.com/gen/image/WzI1LDE0LHsiZiI6IjJESXRlbXMvQ3VycmVuY3kvQ3VycmVuY3lBZGRNb2RUb1JhcmUiLCJzY2FsZSI6MSwicmVhbG0iOiJwb2UyIn1d/ad7c366789/CurrencyAddModToRare.png";

/// The icon of a currency as the trade site spells it. Only chaos, exalted and divine have icons (the
/// second game's art lives at hashed URLs that can't be derived); others show a name.
pub fn icon(realm: Realm, currency: &str) -> Option<String> {
    let poe1 = |file: &str| Some(format!("{POE1_ART}{file}.png"));
    match (realm, currency) {
        (Realm::Poe1, "chaos") => poe1("CurrencyRerollRare"),
        (Realm::Poe1, "exalted") => poe1("CurrencyAddModToRare"),
        (Realm::Poe1, "divine") => poe1("CurrencyModValues"),
        (Realm::Poe2, "divine") => Some(POE2_DIVINE.to_owned()),
        (Realm::Poe2, "exalted") => Some(POE2_EXALTED.to_owned()),
        _ => None,
    }
}

/// An amount with its currency: an icon (the name as its `alt`), else the name.
/// Nothing but a dash when `name` is empty.
pub struct Money {
    pub amount: String,
    pub name: String,
    pub icon: Option<String>,
}

impl Money {
    pub fn none() -> Self {
        Self {
            amount: "–".to_owned(),
            name: String::new(),
            icon: None,
        }
    }

    /// `amount` of `currency` as listed.
    pub fn listed(realm: Realm, amount: f64, currency: &str) -> Self {
        Self {
            amount: price(amount),
            name: currency.to_owned(),
            icon: icon(realm, currency),
        }
    }

    /// A price in the base currency, shown in `unit`.
    pub fn in_unit(unit: Unit, realm: Realm, base: Option<f64>, per_divine: Option<f64>) -> Self {
        match unit.convert(base, per_divine) {
            Some(v) => Self::listed(realm, v, unit.label(realm)),
            None => Self::none(),
        }
    }
}

/// What the unit switcher asks for. `Auto` is the default and has no URL spelling, so
/// the default page has one URL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UnitChoice {
    Auto,
    Base,
    Divine,
}

impl UnitChoice {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Base, Self::Divine];

    pub fn parse(text: Option<&str>) -> Result<Self, PageError> {
        match text {
            None => Ok(Self::Auto),
            Some("base") => Ok(Self::Base),
            Some("divine") => Ok(Self::Divine),
            Some(_) => Err(PageError::BadRequest("unit is base or divine".into())),
        }
    }

    /// The query parameter, absent for the default.
    pub fn param(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Base => Some("base"),
            Self::Divine => Some("divine"),
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Base => "Base",
            Self::Divine => "Divine",
        }
    }

    /// One amount: divine when it is worth one or more, else base. An amount with no
    /// rate to convert it stays in base.
    pub fn for_amount(self, base: Option<f64>, per_divine: Option<f64>) -> Unit {
        match self {
            Self::Base => Unit::Base,
            Self::Divine => Unit::Divine,
            Self::Auto => match Unit::Divine.convert(base, per_divine) {
                Some(d) if d >= 1.0 => Unit::Divine,
                _ => Unit::Base,
            },
        }
    }

    /// A chart's single axis: divine when the typical median is worth one or more
    /// and every priced point can be converted.
    pub fn for_series<'a>(self, series: impl IntoIterator<Item = &'a [HistoryPoint]>) -> Unit {
        match self {
            Self::Base => Unit::Base,
            Self::Divine => Unit::Divine,
            Self::Auto => {
                let points: Vec<&HistoryPoint> = series.into_iter().flatten().collect();
                // A point with no rate would be a gap in divine, so keep the base.
                if points
                    .iter()
                    .any(|h| h.median.is_some() && h.base_per_divine.is_none())
                {
                    return Unit::Base;
                }
                let medians: Vec<f64> = points
                    .into_iter()
                    .filter_map(|h| Unit::Divine.convert(h.median, h.base_per_divine))
                    .collect();
                match median(&medians) {
                    Some(m) if m >= 1.0 => Unit::Divine,
                    _ => Unit::Base,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poe_trade_tracker_domain::snapshot::Outcome;

    fn point(median: Option<f64>, per_divine: Option<f64>) -> HistoryPoint {
        HistoryPoint {
            t: 0,
            median,
            low: median,
            high: median,
            total: 1,
            outcome: Outcome::Priced,
            base_per_divine: per_divine,
        }
    }

    #[test]
    fn an_amount_is_in_divine_from_one_divine_up() {
        let auto = UnitChoice::Auto;
        assert_eq!(auto.for_amount(Some(300.0), Some(300.0)), Unit::Divine);
        assert_eq!(auto.for_amount(Some(299.0), Some(300.0)), Unit::Base);
        assert_eq!(auto.for_amount(Some(900.0), None), Unit::Base, "no rate");
        assert_eq!(auto.for_amount(None, Some(300.0)), Unit::Base);
    }

    #[test]
    fn an_override_wins_over_the_amount() {
        assert_eq!(
            UnitChoice::Base.for_amount(Some(900.0), Some(300.0)),
            Unit::Base
        );
        assert_eq!(
            UnitChoice::Divine.for_amount(Some(1.0), Some(300.0)),
            Unit::Divine
        );
    }

    #[test]
    fn a_series_is_in_divine_when_its_typical_value_is() {
        let cheap = [
            point(Some(10.0), Some(300.0)),
            point(Some(20.0), Some(300.0)),
        ];
        let dear = [
            point(Some(10.0), Some(300.0)),
            point(Some(600.0), Some(300.0)),
            point(Some(900.0), Some(300.0)),
        ];
        let unrated = [point(Some(900.0), None), point(None, Some(300.0))];
        assert_eq!(UnitChoice::Auto.for_series([&cheap[..]]), Unit::Base);
        assert_eq!(UnitChoice::Auto.for_series([&dear[..]]), Unit::Divine);
        assert_eq!(UnitChoice::Auto.for_series([&unrated[..]]), Unit::Base);
        let gap = [point(Some(900.0), Some(300.0)), point(Some(900.0), None)];
        assert_eq!(
            UnitChoice::Auto.for_series([&gap[..]]),
            Unit::Base,
            "no gaps"
        );
        assert_eq!(
            UnitChoice::Auto.for_series([&cheap[..], &dear[..]]),
            Unit::Base
        );
    }

    #[test]
    fn money_without_a_rate_is_a_dash() {
        let m = Money::in_unit(Unit::Divine, Realm::Poe2, Some(5.0), None);
        assert_eq!((m.amount.as_str(), m.name.as_str()), ("–", ""));
    }

    #[test]
    fn only_known_currencies_have_icons() {
        assert!(icon(Realm::Poe1, "chaos").is_some());
        assert!(icon(Realm::Poe2, "exalted").is_some());
        assert!(icon(Realm::Poe2, "mirror").is_none());
    }
}
