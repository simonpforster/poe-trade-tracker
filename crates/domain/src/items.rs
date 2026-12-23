//! The trade site's item names: what a realm's searches can name as a type or a unique.

/// One name the site knows. `text` (the site's display string) is left out: it is `name`
/// and `base_type` joined, or the type alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEntry {
    pub base_type: String,
    /// A unique's name; only some entries have one.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemCategory {
    pub id: String,
    pub label: String,
    pub entries: Vec<ItemEntry>,
}

/// A realm's names by category, in the site's order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemList {
    pub categories: Vec<ItemCategory>,
}
