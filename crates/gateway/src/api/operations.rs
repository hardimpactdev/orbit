//! Operation routes.

use axum::{
    Router,
    extract::{Path, State},
    routing::get,
};
use uuid::Uuid;

use super::{ApiError, ApiResult, data};
use crate::{AppState, db};

pub fn routes() -> Router<AppState> {
    Router::new().route("/operations/{id}", get(show))
}

async fn show(State(state): State<AppState>, Path(id): Path<Uuid>) -> ApiResult {
    match db::get_operation(&state.db.lock().unwrap(), id)? {
        Some(op) => Ok(data(op)),
        None => Err(ApiError::not_found(format!("operation {id} not found"))),
    }
}
