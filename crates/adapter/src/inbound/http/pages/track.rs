//! `GET /track` and `POST /track`: register a search from a trade link or pasted query
//! JSON, then go to its page (the script there watches it, if the form was submitted
//! in this browser). The rules are the API's (`register_search`): idempotent,
//! per-client limits, the first snapshot through the interactive lane.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::extract::rejection::FormRejection;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::{Search, SearchError};

use super::common::{Client, PageError, PagesState, hex};
use crate::inbound::http::api::{RegisterError, register_search};

/// The form as the pages show it, kept as typed when it comes back with an error.
#[derive(Default)]
pub struct FormView {
    pub input: String,
    pub realm: String,
    pub league: String,
    pub error: Option<String>,
}

impl FormView {
    /// Pasted JSON is the only input that uses the game and league fields, so they stay in sight.
    pub fn json_pasted(&self) -> bool {
        self.input.trim_start().starts_with('{')
    }
}

#[derive(Template)]
#[template(path = "pages/track.html")]
struct TrackPage {
    form: FormView,
}

#[derive(serde::Deserialize)]
pub struct TrackForm {
    input: String,
    realm: Option<String>,
    league: Option<String>,
}

pub async fn form() -> Result<Response, PageError> {
    render(StatusCode::OK, FormView::default(), None)
}

fn render(
    status: StatusCode,
    form: FormView,
    retry_after: Option<u64>,
) -> Result<Response, PageError> {
    let mut response = (status, axum::response::Html(TrackPage { form }.render()?)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(wait) = retry_after
        && let Ok(value) = HeaderValue::from_str(&wait.to_string())
    {
        headers.insert(header::RETRY_AFTER, value);
    }
    Ok(response)
}

pub async fn submit(
    State(state): State<PagesState>,
    Client(client): Client,
    headers: HeaderMap,
    posted: Result<Form<TrackForm>, FormRejection>,
) -> Result<Response, PageError> {
    if !same_origin(&headers) {
        return Err(PageError::Forbidden(
            "This form must be sent from this site.",
        ));
    }
    let Ok(Form(posted)) = posted else {
        let error = "That form couldn't be read, or it is too large (the query is at most 64 KiB).";
        return render(
            StatusCode::BAD_REQUEST,
            FormView {
                error: Some(error.into()),
                ..FormView::default()
            },
            None,
        );
    };
    let realm = posted.realm.as_deref().and_then(Realm::parse);
    let league = posted.league.as_deref().and_then(|l| League::new(l).ok());
    let view = |error: String| FormView {
        input: posted.input.clone(),
        realm: posted.realm.clone().unwrap_or_default(),
        league: posted.league.clone().unwrap_or_default(),
        error: Some(error),
    };
    let search = match Search::from_input(&posted.input, realm.zip(league)) {
        Ok(search) => search,
        Err(SearchError::MissingRealmOrLeague) => {
            let error = "A pasted query needs a game and a valid league: choose them under \"Pasting query JSON?\" below.";
            return render(StatusCode::BAD_REQUEST, view(error.into()), None);
        }
        Err(error) => return render(StatusCode::BAD_REQUEST, view(error.to_string()), None),
    };
    match register_search(&state, client, &search, false).await {
        Ok((record, _)) => {
            Ok(Redirect::to(&format!("/s/{}", hex(&record.public_id))).into_response())
        }
        Err(RegisterError::RateLimited(wait)) => render(
            StatusCode::TOO_MANY_REQUESTS,
            view(format!(
                "You have registered too many new searches. Try again in {}.",
                wait_text(wait)
            )),
            Some(wait),
        ),
        Err(RegisterError::Repo(error)) => Err(error.into()),
    }
}

fn wait_text(seconds: u64) -> String {
    match seconds {
        s if s < 90 => format!("{s} seconds"),
        s if s < 5_400 => format!("{} minutes", s.div_ceil(60)),
        s => format!("{} hours", s.div_ceil(3_600)),
    }
}

/// Whether a POST came from this site's own page. `Sec-Fetch-Site`, when the browser sends it,
/// decides alone (`Origin` is `null` on a same-origin form under some referrer policies);
/// without it, `Origin` must match `Host`. A request with neither (a script, curl) is allowed.
fn same_origin(headers: &HeaderMap) -> bool {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = text("sec-fetch-site") {
        return matches!(site, "same-origin" | "none");
    }
    match (text("origin"), text("host")) {
        (Some(origin), Some(host)) => origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)),
        (Some(_), None) => false,
        (None, _) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_is_in_seconds_minutes_or_hours_by_size() {
        assert_eq!(wait_text(2), "2 seconds");
        assert_eq!(wait_text(89), "89 seconds");
        assert_eq!(wait_text(90), "2 minutes");
        assert_eq!(wait_text(5_399), "90 minutes");
        assert_eq!(wait_text(5_400), "2 hours");
        assert_eq!(wait_text(7_201), "3 hours");
    }
}
