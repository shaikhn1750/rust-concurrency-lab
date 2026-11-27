use serde::Serialize;

use crate::{Db, SharedState, http::Response, pg::Query};

// Response structs (not `json!`) so the JSON key order is the field order.
#[derive(Serialize)]
struct Healthy {
    status: &'static str,
    db: &'static str,
    uptime_s: u64,
}

#[derive(Serialize)]
struct Degraded {
    status: &'static str,
    db: &'static str,
    error: String,
}

/// Liveness + a cheap DB round-trip.
pub async fn health(state: &SharedState) -> Response {
    let result = match &state.db {
        Db::Own(pool) => pool.query(Query::Health).await.map(|_| ()).map_err(|e| e.to_string()),
        Db::Sqlx(pool) => sqlx::query("SELECT 1").execute(pool).await.map(|_| ()).map_err(|e| e.to_string()),
    };
    match result {
        Ok(()) => Response::json(
            200,
            &Healthy { status: "ok", db: "ok", uptime_s: state.started.elapsed().as_secs_f64().round() as u64 },
        ),
        Err(error) => Response::json(503, &Degraded { status: "degraded", db: "unreachable", error }),
    }
}
