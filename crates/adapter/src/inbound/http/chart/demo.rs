//! `/charts/demo`: every chart variant on fixture data, to check the look in a browser.

use std::fmt::Write;

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

use super::fixtures::{self, range};
use super::num::esc;
use super::{Spec, compare, describe, line, sparkline};

struct Card {
    title: &'static str,
    note: &'static str,
    body: String,
}

#[derive(Template)]
#[template(path = "pages/charts_demo.html")]
struct Demo {
    cards: Vec<Card>,
}

fn full(days: i64, supply: bool) -> Spec<'static> {
    Spec {
        unit: "ex",
        range: range(days),
        width: 720,
        height: 280,
        supply,
        max_points: 120,
    }
}

fn tiles() -> String {
    let spec = Spec {
        unit: "ex",
        range: range(7),
        width: 96,
        height: 28,
        supply: false,
        max_points: 36,
    };
    let mut html = String::from(r#"<div class="c-tiles">"#);
    for series in fixtures::sparks() {
        let _ = write!(
            html,
            r#"<div class="c-tile"><strong>{}</strong>{}<span class="dim">{}</span></div>"#,
            esc(&series.label),
            sparkline(&series, &spec),
            esc(&describe(&series.points, spec.unit, spec.range)),
        );
    }
    html.push_str("</div>");
    html
}

fn caption(text: &str) -> String {
    format!(r#"<p class="dim">{}</p>"#, esc(text))
}

pub async fn page() -> Response {
    let week = fixtures::week();
    let day = fixtures::day();
    let expired = fixtures::expired();
    let compared = fixtures::compared();
    let week_spec = full(7, true);
    let cards = vec![
        Card {
            title: "Seven days",
            note: "Median line, low–high band and listing count. The gap is a stretch with no currency rates; the shaded band is a stretch with nothing listed.",
            body: line(&week, &week_spec)
                + &caption(&describe(&week.points, "ex", week_spec.range)),
        },
        Card {
            title: "24 hours",
            note: "Hour ticks, 15-minute points.",
            body: line(&day, &full(1, true)),
        },
        Card {
            title: "Expired search",
            note: "The line stops at the end marker.",
            body: line(&expired, &full(3, false)),
        },
        Card {
            title: "Comparison",
            note: "Four searches on one price axis; colour and dash pattern both tell them apart.",
            body: compare(&compared, &full(7, false)),
        },
        Card {
            title: "Compact",
            note: "The preset for narrow layouts: 360 wide, fewer points and ticks, larger text.",
            body: line(&week, &Spec::compact("ex", range(7))),
        },
        Card {
            title: "Sparklines",
            note: "For watch-list tiles.",
            body: tiles(),
        },
    ];
    match (Demo { cards }).render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "template render failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
