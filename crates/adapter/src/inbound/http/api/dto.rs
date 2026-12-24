//! The API's JSON shapes. They live in the adapter, so the domain knows nothing of utoipa,
//! and none of them has a seller.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use poe_trade_tracker_application::port::league_repo::LeagueRecord;
use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_application::port::snapshot_repo::LatestSnapshot;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::item;
use poe_trade_tracker_domain::snapshot::{Outcome, Resolution};
use poe_trade_tracker_domain::state::SearchState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RealmName {
    Poe1,
    Poe2,
}

impl From<Realm> for RealmName {
    fn from(realm: Realm) -> Self {
        match realm {
            Realm::Poe1 => Self::Poe1,
            Realm::Poe2 => Self::Poe2,
        }
    }
}

impl From<RealmName> for Realm {
    fn from(realm: RealmName) -> Self {
        match realm {
            RealmName::Poe1 => Self::Poe1,
            RealmName::Poe2 => Self::Poe2,
        }
    }
}

/// The unit prices are returned in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    /// Exalted on `PoE2`, chaos on `PoE1`.
    #[default]
    Base,
    /// The base price divided by the divine rate frozen on the snapshot.
    Divine,
}

impl Unit {
    /// A price in this unit, from one in the base currency.
    #[must_use]
    pub fn convert(self, base: Option<f64>, base_per_divine: Option<f64>) -> Option<f64> {
        match self {
            Self::Base => base,
            Self::Divine => base
                .zip(base_per_divine)
                .filter(|(_, d)| *d > 0.0)
                .map(|(b, d)| b / d),
        }
    }

    /// The currency a price in this unit is in.
    #[must_use]
    pub fn currency(self, realm: Realm) -> String {
        match self {
            Self::Base => realm.base_currency().as_str().to_string(),
            Self::Divine => "divine".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum StateName {
    Pending,
    Active,
    Dormant,
    Expired,
    Ended,
}

impl From<SearchState> for StateName {
    fn from(state: SearchState) -> Self {
        match state {
            SearchState::Pending => Self::Pending,
            SearchState::Active => Self::Active,
            SearchState::Dormant => Self::Dormant,
            SearchState::Expired => Self::Expired,
            SearchState::Ended => Self::Ended,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeName {
    Priced,
    NoListings,
    Expired,
    NoRates,
}

impl From<Outcome> for OutcomeName {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Priced => Self::Priced,
            Outcome::NoListings => Self::NoListings,
            Outcome::Expired => Self::Expired,
            Outcome::NoRates => Self::NoRates,
        }
    }
}

/// How often a search is refreshed: by how long ago it was last viewed (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum Tier {
    #[serde(rename = "3h")]
    Hours3,
    #[serde(rename = "6h")]
    Hours6,
    #[serde(rename = "12h")]
    Hours12,
    #[serde(rename = "24h")]
    Hours24,
}

impl Tier {
    #[must_use]
    pub fn of_interval(seconds: u32) -> Option<Self> {
        match seconds {
            // Intervals stored before the 3 h floor read as the fastest tier now.
            1..=10_800 => Some(Self::Hours3),
            21_600 => Some(Self::Hours6),
            43_200 => Some(Self::Hours12),
            86_400 => Some(Self::Hours24),
            _ => None,
        }
    }
}

/// The bucket size of a history read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum ResolutionName {
    #[serde(rename = "15m")]
    Minutes15,
    #[serde(rename = "1h")]
    Hour1,
    #[serde(rename = "6h")]
    Hours6,
    #[serde(rename = "1d")]
    Day1,
}

impl From<ResolutionName> for Resolution {
    fn from(r: ResolutionName) -> Self {
        match r {
            ResolutionName::Minutes15 => Self::Minutes15,
            ResolutionName::Hour1 => Self::Hour1,
            ResolutionName::Hours6 => Self::Hours6,
            ResolutionName::Day1 => Self::Day1,
        }
    }
}

/// The newest snapshot of a search, in the requested unit.
#[derive(Debug, Serialize, ToSchema)]
pub struct Latest {
    /// Unix seconds.
    pub taken_at: i64,
    pub outcome: OutcomeName,
    /// Median of the 5 cheapest instant buyout listings. Null when there is none to give.
    #[schema(required = true)]
    pub median: Option<f64>,
    #[schema(required = true)]
    pub cheapest: Option<f64>,
    /// Listings the trade site found.
    pub total: u32,
    /// The currency of `median` and `cheapest`: `exalted` or `chaos`, or `divine` for `unit=divine`.
    pub currency: String,
    /// The cheapest listing's item, with its properties. Null when there is no listing, or the
    /// snapshot was taken before items were kept.
    #[schema(required = true)]
    pub cheapest_item: Option<Item>,
}

impl Latest {
    #[must_use]
    pub fn new(snapshot: &LatestSnapshot, realm: Realm, unit: Unit) -> Self {
        Self {
            cheapest_item: snapshot.cheapest_item.as_ref().map(Item::from),
            taken_at: snapshot.taken_at,
            outcome: snapshot.outcome.into(),
            median: unit.convert(snapshot.median, snapshot.base_per_divine),
            cheapest: unit.convert(snapshot.cheapest, snapshot.base_per_divine),
            total: snapshot.total,
            currency: unit.currency(realm),
        }
    }
}

/// What an item is, as far as the tracker keeps it: a fixed set of fields, nothing else from the
/// trade site. Properties are on the search detail and the listings only.
#[derive(Debug, Serialize, ToSchema)]
pub struct Item {
    #[schema(required = true)]
    pub name: Option<String>,
    pub type_line: String,
    #[schema(required = true)]
    pub base_type: Option<String>,
    /// The site's frame type as a lowercase word: `normal`, `magic`, `rare`, `unique`, `gem`,
    /// `currency`, `divination`, `quest`, `prophecy` or `relic` today. The set is open: tolerate
    /// values you don't know.
    #[schema(required = true)]
    pub rarity: Option<String>,
    /// An https URL on `web.poecdn.com` of at most 512 bytes (other text is cut at 128); null for any other.
    #[schema(required = true)]
    pub icon: Option<String>,
    /// At most 16, in the site's order; `[]` when there are none.
    pub properties: Vec<ItemProperty>,
}

/// [`Item`] without `properties`, where they are not served: the batch `latest` and browse.
#[derive(Debug, Serialize, ToSchema)]
pub struct ItemSummary {
    #[schema(required = true)]
    pub name: Option<String>,
    pub type_line: String,
    #[schema(required = true)]
    pub base_type: Option<String>,
    /// As in [`Item`]: an open set.
    #[schema(required = true)]
    pub rarity: Option<String>,
    /// As in [`Item`]: an https URL on `web.poecdn.com` of at most 512 bytes, else null.
    #[schema(required = true)]
    pub icon: Option<String>,
}

/// An item property as the site shows it, e.g. `Reservation` with `["35 Spirit"]` on a gem.
#[derive(Debug, Serialize, ToSchema)]
pub struct ItemProperty {
    pub name: String,
    /// Display strings with the site's `{0}` placeholders filled in; at most 8.
    pub values: Vec<String>,
}

impl From<&item::Item> for Item {
    fn from(item: &item::Item) -> Self {
        Self {
            name: item.name.clone(),
            type_line: item.type_line.clone(),
            base_type: item.base_type.clone(),
            rarity: item.rarity.clone(),
            icon: item.icon.clone(),
            properties: item
                .properties
                .iter()
                .map(|p| ItemProperty {
                    name: p.name.clone(),
                    values: p.values.clone(),
                })
                .collect(),
        }
    }
}

impl From<Item> for ItemSummary {
    fn from(item: Item) -> Self {
        Self {
            name: item.name,
            type_line: item.type_line,
            base_type: item.base_type,
            rarity: item.rarity,
            icon: item.icon,
        }
    }
}

/// [`Latest`] for the batch `latest` and browse: its `cheapest_item` has no properties.
#[derive(Debug, Serialize, ToSchema)]
pub struct LatestSummary {
    /// Unix seconds.
    pub taken_at: i64,
    pub outcome: OutcomeName,
    /// Median of the 5 cheapest instant buyout listings. Null when there is none to give.
    #[schema(required = true)]
    pub median: Option<f64>,
    #[schema(required = true)]
    pub cheapest: Option<f64>,
    /// Listings the trade site found.
    pub total: u32,
    /// The currency of `median` and `cheapest`: `exalted` or `chaos`, or `divine` for `unit=divine`.
    pub currency: String,
    /// The cheapest listing's item, without properties (read them from the search or its
    /// listings). Null when there is no listing, or the snapshot predates items.
    #[schema(required = true)]
    pub cheapest_item: Option<ItemSummary>,
}

impl From<Latest> for LatestSummary {
    fn from(latest: Latest) -> Self {
        Self {
            taken_at: latest.taken_at,
            outcome: latest.outcome,
            median: latest.median,
            cheapest: latest.cheapest,
            total: latest.total,
            currency: latest.currency,
            cheapest_item: latest.cheapest_item.map(Into::into),
        }
    }
}

/// A tracked search. Its `id` is the first 16 bytes of its hash, in lowercase hex.
#[derive(Debug, Serialize, ToSchema)]
pub struct Search {
    #[schema(example = "0123456789abcdef0123456789abcdef")]
    pub id: String,
    pub realm: RealmName,
    pub league: String,
    /// Made from the query, never typed by a caller.
    pub label: String,
    pub state: StateName,
    /// Null unless the search is refreshed (pending or active) at one of the tiers.
    #[schema(required = true)]
    pub tier: Option<Tier>,
    pub refresh_interval_s: u32,
    /// Unix seconds; null unless pending or active.
    #[schema(required = true)]
    pub next_refresh_at: Option<i64>,
    /// Null until the first snapshot.
    #[schema(required = true)]
    pub latest: Option<Latest>,
    /// The canonical query, with `include=query`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub query: Option<serde_json::Value>,
}

impl Search {
    #[must_use]
    pub fn new(
        record: &SearchRecord,
        latest: Option<&LatestSnapshot>,
        unit: Unit,
        with_query: bool,
    ) -> Self {
        let refreshed = matches!(record.state, SearchState::Pending | SearchState::Active);
        Self {
            id: hex(&record.public_id),
            realm: record.realm.into(),
            league: record.league.as_str().to_string(),
            label: record.label.clone(),
            state: record.state.into(),
            tier: refreshed
                .then(|| Tier::of_interval(record.interval_s))
                .flatten(),
            refresh_interval_s: record.interval_s,
            next_refresh_at: refreshed.then_some(record.next_due),
            latest: latest.map(|l| Latest::new(l, record.realm, unit)),
            query: with_query
                .then(|| serde_json::from_str(&record.query).ok())
                .flatten(),
        }
    }
}

/// A [`Search`] in a list (browse): its `latest` is a [`LatestSummary`], and it has no query.
#[derive(Debug, Serialize, ToSchema)]
pub struct SearchSummary {
    #[schema(example = "0123456789abcdef0123456789abcdef")]
    pub id: String,
    pub realm: RealmName,
    pub league: String,
    /// Made from the query, never typed by a caller.
    pub label: String,
    pub state: StateName,
    /// Null unless the search is refreshed (pending or active) at one of the tiers.
    #[schema(required = true)]
    pub tier: Option<Tier>,
    pub refresh_interval_s: u32,
    /// Unix seconds; null unless pending or active.
    #[schema(required = true)]
    pub next_refresh_at: Option<i64>,
    /// Null until the first snapshot.
    #[schema(required = true)]
    pub latest: Option<LatestSummary>,
}

impl SearchSummary {
    #[must_use]
    pub fn new(record: &SearchRecord, latest: Option<&LatestSnapshot>, unit: Unit) -> Self {
        let search = Search::new(record, latest, unit, false);
        Self {
            id: search.id,
            realm: search.realm,
            league: search.league,
            label: search.label,
            state: search.state,
            tier: search.tier,
            refresh_interval_s: search.refresh_interval_s,
            next_refresh_at: search.next_refresh_at,
            latest: search.latest.map(Into::into),
        }
    }
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// One bucket of a history read.
#[derive(Debug, Serialize, ToSchema)]
pub struct HistoryPoint {
    /// Bucket start, unix seconds.
    pub t: i64,
    /// Median of the snapshots' medians; null in a gap or when nothing was listed.
    #[schema(required = true)]
    pub median: Option<f64>,
    #[schema(required = true)]
    pub low: Option<f64>,
    #[schema(required = true)]
    pub high: Option<f64>,
    /// Mean listings found; 0 when none were listed.
    pub total: u32,
    /// `no_rates` is a gap on our side; `expired` is the end of the series.
    pub outcome: OutcomeName,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct History {
    pub id: String,
    /// The currency of every price here.
    pub currency: String,
    pub unit: UnitName,
    /// The bucket size served: the one asked for (archived leagues will answer `15m` at `1h`).
    pub resolution: ResolutionName,
    /// Start of the range, unix seconds, inclusive.
    pub from: i64,
    /// End of the range, unix seconds, exclusive.
    pub to: i64,
    pub points: Vec<HistoryPoint>,
}

/// [`Unit`] as it is returned.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UnitName {
    Base,
    Divine,
}

impl From<Unit> for UnitName {
    fn from(unit: Unit) -> Self {
        match unit {
            Unit::Base => Self::Base,
            Unit::Divine => Self::Divine,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SparkPoint {
    pub t: i64,
    #[schema(required = true)]
    pub median: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LatestItem {
    pub id: String,
    pub state: StateName,
    pub currency: String,
    #[schema(required = true)]
    pub latest: Option<LatestSummary>,
    /// Hourly buckets, oldest first, when `spark` was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spark: Option<Vec<SparkPoint>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LatestMany {
    /// In the order asked, without repeats.
    pub items: Vec<LatestItem>,
    /// Ids that are not tracked.
    pub not_found: Vec<String>,
}

/// A listing of a snapshot. The seller is never part of it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ListingEntry {
    /// 1 is the cheapest, by converted price.
    pub rank: u32,
    pub listed_amount: f64,
    /// As the seller listed it, e.g. `divine`.
    pub listed_currency: String,
    /// The price in the requested unit, converted with the rate frozen at capture.
    #[schema(required = true)]
    pub amount: Option<f64>,
    /// When the site indexed the listing, unix seconds.
    #[schema(required = true)]
    pub listed_at: Option<i64>,
    pub listing_id: String,
    /// The listed item, with properties. Null for a listing stored before items were kept.
    #[schema(required = true)]
    pub item: Option<Item>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ListingList {
    pub id: String,
    /// The currency of `amount`.
    pub currency: String,
    /// When the snapshot was taken; null before the first one.
    #[schema(required = true)]
    pub taken_at: Option<i64>,
    pub listings: Vec<ListingEntry>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SearchPage {
    pub items: Vec<SearchSummary>,
    /// Pass back as `cursor` for the next page; null on the last.
    #[schema(required = true)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LeagueState {
    Running,
    Ended,
    Archived,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct League {
    pub realm: RealmName,
    pub name: String,
    pub state: LeagueState,
    pub first_seen: i64,
    #[schema(required = true)]
    pub ended_at: Option<i64>,
    #[schema(required = true)]
    pub archived_at: Option<i64>,
}

impl From<&LeagueRecord> for League {
    fn from(record: &LeagueRecord) -> Self {
        Self {
            realm: record.realm.into(),
            name: record.league.as_str().to_string(),
            state: if record.archived_at.is_some() {
                LeagueState::Archived
            } else if record.ended_at.is_some() {
                LeagueState::Ended
            } else {
                LeagueState::Running
            },
            first_seen: record.first_seen,
            ended_at: record.ended_at,
            archived_at: record.archived_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LeagueList {
    pub leagues: Vec<League>,
}

/// Operational status: how the trade budget is spent and whether the trade client is held back.
#[derive(Debug, Serialize, ToSchema)]
pub struct Status {
    pub scheduler: SchedulerStatus,
    pub budget: BudgetStatus,
    /// Requests waiting for the trade site (or running), per lane.
    pub queue: QueueStatus,
    /// The trade client is holding off searches: a rate limit, a restriction or a block on the
    /// search policy, or its circuit breaker is open. Holds on other trade endpoints (listings,
    /// league list) don't count.
    pub paused: bool,
    /// Unix seconds the hold ends. Always present: null when not `paused`.
    #[schema(required = true, nullable = true)]
    pub paused_until: Option<i64>,
    pub breaker: BreakerStatus,
}

/// The circuit breaker in front of the trade site: after repeated failures or refusals it stops
/// sending for a cool-down that grows while the site keeps failing, then lets one request through.
#[derive(Debug, Serialize, ToSchema)]
pub struct BreakerStatus {
    pub state: BreakerPhase,
    /// Failures in a row counted since the last success.
    pub consecutive_failures: u32,
    /// Unix seconds an open breaker lets a request through again. Always present: null unless `open`.
    #[schema(required = true, nullable = true)]
    pub open_until: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BreakerPhase {
    /// Requests go out.
    Closed,
    /// Nothing is sent until `open_until`. While it is open, `paused` is true.
    Open,
    /// The cool-down is over; the next request is the one that tests the site.
    HalfOpen,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulerStatus {
    /// False when no scheduler is configured in this deployment: nothing refreshes by itself.
    /// True does not prove its loop is alive; check `observed_at`.
    pub running: bool,
    /// Unix seconds of the slot the figures under `budget.scheduled` come from; absent until one has run.
    #[schema(required = true)]
    pub observed_at: Option<i64>,
}

/// Searches an hour. The trade queue's limiter sets the pace; the scheduled refreshes use what the interactive lane leaves (ADR 0003).
#[derive(Debug, Serialize, ToSchema)]
pub struct BudgetStatus {
    /// What the trade site's limits sustain with the safety margin kept free; absent until a response has shown them.
    #[schema(required = true)]
    pub sustained_per_hour: Option<f64>,
    pub interactive: InteractiveBudget,
    pub scheduled: ScheduledBudget,
}

/// First snapshots of new searches, taken at once.
#[derive(Debug, Serialize, ToSchema)]
pub struct InteractiveBudget {
    /// The fixed cap an hour, which holds while the schedule is behind, or its state or the budget is unknown.
    pub limit_per_hour: u32,
    /// What the lane may send an hour right now: the cap, or more while the schedule has slack
    /// (85 percent of `sustained_per_hour`, less what the background lane sent in the last hour).
    /// Compare with `used_last_hour`.
    pub allowance_per_hour: u32,
    /// Whether the allowance is above the cap: the schedule has slack and the budget leaves room.
    pub adaptive: bool,
    /// Taken in the last hour.
    pub used_last_hour: u32,
}

/// How the scheduled refreshes are keeping up. The queue's limiter sets their pace, so a
/// growing `due_now` and `oldest_overdue_s` mean the data is getting staler for everyone.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduledBudget {
    /// Searches due at the last slot; absent until one has run.
    #[schema(required = true)]
    pub due_now: Option<u64>,
    /// How long the longest overdue search had waited at that slot, in seconds; absent until one has run.
    #[schema(required = true)]
    pub oldest_overdue_s: Option<i64>,
    /// Searches the background lane sent to the trade site in the last hour. A count since
    /// the process started, so low for the first hour after a start.
    pub sent_last_hour: u32,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QueueStatus {
    pub interactive: usize,
    pub background: usize,
}

/// Register by a trade site link.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterByLink {
    /// A `pathofexile.com/trade` or `/trade2` search link.
    #[schema(example = "https://www.pathofexile.com/trade2/search/poe2/Standard/abc123")]
    pub link: String,
    /// With a service token: the user this registration is a view for.
    #[schema(example = "00112233445566778899aabbccddeeff")]
    pub client: Option<String>,
}

/// Register by the query itself.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterByQuery {
    pub realm: RealmName,
    pub league: String,
    /// The trade site's query object, or the request body that wraps it as `{"query": …}`.
    #[schema(value_type = Object)]
    pub query: serde_json::Value,
    /// With a service token: the user this registration is a view for.
    #[schema(example = "00112233445566778899aabbccddeeff")]
    pub client: Option<String>,
}

/// Exactly one of the two forms; a body with both a link and a query is refused.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RegisterRequest {
    Link(RegisterByLink),
    Query(RegisterByQuery),
}

impl RegisterRequest {
    /// The user the caller reports this registration as a view for, if it named one.
    #[must_use]
    pub fn client(&self) -> Option<&str> {
        match self {
            Self::Link(by) => by.client.as_deref(),
            Self::Query(by) => by.client.as_deref(),
        }
    }
}

/// What a view in a batch is.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ViewKind {
    /// A user looked at the search.
    #[default]
    View,
    /// The service keeps the search alive. Same effect as a `view`.
    Keepalive,
}

/// One view or keepalive of a search.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewItem {
    /// The search: 32 lowercase hex characters.
    #[schema(example = "00112233445566778899aabbccddeeff")]
    pub id: String,
    /// The user, as the service names them: 32 lowercase hex characters if present. Accepted
    /// and ignored: views are not counted per user.
    #[schema(example = "ffeeddccbbaa99887766554433221100")]
    pub client: Option<String>,
    /// Both kinds have the same effect: the search counts as viewed now. The service names which
    /// it means; nothing reads it.
    #[serde(default, rename = "kind")]
    pub _kind: ViewKind,
}

/// A batch of views and keepalives.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewsRequest {
    /// At most 500 items.
    pub views: Vec<ViewItem>,
}

/// How a batch was taken.
#[derive(Debug, Serialize, ToSchema)]
pub struct ViewsAccepted {
    /// Items for searches that are tracked.
    pub accepted: u32,
    /// Items whose search id is not tracked.
    pub unknown: u32,
    /// The ids that are not tracked, once each, sorted; `[]` when there are none.
    pub not_found: Vec<String>,
}

/// A realm's item types as the trade site lists them. `Last-Modified` says when the service fetched them.
#[derive(Debug, Serialize, ToSchema)]
pub struct ItemTypeList {
    pub realm: RealmName,
    pub categories: Vec<ItemTypeCategory>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ItemTypeCategory {
    #[schema(example = "gem")]
    pub id: String,
    #[schema(example = "Gems")]
    pub label: String,
    pub entries: Vec<ItemTypeEntry>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ItemTypeEntry {
    /// The base type, or the gem's name.
    #[schema(example = "Leather Belt")]
    pub base_type: String,
    /// The unique's name; null when the entry has none.
    #[schema(example = "Headhunter", required = true)]
    pub name: Option<String>,
}

impl ItemTypeList {
    /// A realm's list, or only the category `only` names.
    #[must_use]
    pub fn new(
        realm: poe_trade_tracker_domain::Realm,
        list: &poe_trade_tracker_domain::items::ItemList,
        only: Option<&str>,
    ) -> Self {
        Self {
            realm: realm.into(),
            categories: list
                .categories
                .iter()
                .filter(|c| only.is_none_or(|id| c.id == id))
                .map(|c| ItemTypeCategory {
                    id: c.id.clone(),
                    label: c.label.clone(),
                    entries: c
                        .entries
                        .iter()
                        .map(|e| ItemTypeEntry {
                            base_type: e.base_type.clone(),
                            name: e.name.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}
