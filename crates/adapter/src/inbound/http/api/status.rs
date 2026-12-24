//! Operational status: the trade budget, the queue and the scheduler's stretch.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use poe_trade_tracker_application::port::status::BreakerPhase as BreakerPort;
use poe_trade_tracker_application::usecase::status::Status as Figures;

use super::ApiState;
use super::cache::{self, Cache};
use super::dto::{
    BreakerPhase, BreakerStatus, BudgetStatus, InteractiveBudget, QueueStatus, ScheduledBudget,
    SchedulerStatus, Status,
};
use super::error::{ApiError, Problem};
use super::limits::InteractiveUse;

/// Budget use, trade queue depth, the tier stretch factor, whether the trade client is held back
/// and the state of its circuit breaker.
///
/// Not a view of anything: it never feeds demand.
#[utoipa::path(
    get,
    path = "/api/v1/status",
    operation_id = "get_status",
    tag = "status",
    responses(
        (status = 200, description = "The current status.", body = Status, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "Fifteen seconds, never served stale."))),
        (status = 304),
        (status = 429),
        (status = 500, description = "The response could not be written.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn get(State(state): State<ApiState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let now = state.clock.now();
    let figures = state.status.status();
    let body = view(&figures, state.limits.interactive_use(now), now);
    cache::json(&headers, StatusCode::OK, &body, Cache::Brief)
}

fn view(figures: &Figures, interactive: InteractiveUse, now: i64) -> Status {
    let room = figures.interactive_room(now);
    let observed = figures.scheduler.observed;
    Status {
        scheduler: SchedulerStatus {
            running: figures.scheduler.running,
            stretch_factor: figures.scheduler.stretch_factor,
            observed_at: observed.map(|o| o.at),
        },
        budget: BudgetStatus {
            sustained_per_hour: figures.trade.sustained_per_hour,
            interactive: InteractiveBudget {
                limit_per_hour: interactive.cap,
                allowance_per_hour: interactive.cap.max(room.unwrap_or(0)),
                adaptive: room.is_some_and(|r| r > interactive.cap),
                used_last_hour: interactive.used,
            },
            scheduled: ScheduledBudget {
                // Until the limits are known the scheduler paces at a fallback, not a measure.
                share_per_hour: figures
                    .trade
                    .sustained_per_hour
                    .and(observed.map(|o| o.share_per_hour)),
                demand_per_hour: observed.map(|o| o.demand_per_hour),
            },
        },
        queue: QueueStatus {
            interactive: figures.trade.queued_interactive,
            background: figures.trade.queued_background,
        },
        paused: figures.paused_until.is_some(),
        paused_until: figures.paused_until,
        breaker: BreakerStatus {
            state: match figures.trade.breaker.phase {
                BreakerPort::Closed => BreakerPhase::Closed,
                BreakerPort::Open => BreakerPhase::Open,
                BreakerPort::HalfOpen => BreakerPhase::HalfOpen,
            },
            consecutive_failures: figures.trade.breaker.consecutive_failures,
            open_until: figures.breaker_open_until,
        },
    }
}
