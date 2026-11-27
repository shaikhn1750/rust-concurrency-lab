//! Routing (replaces axum's Router): a `match` on method + path, done while parsing the request.

use crate::{
    SharedState,
    error::AppError,
    extract::parse_positive_int,
    health,
    http::{Method, Request, Response},
    posts,
};

/// The five endpoints. For `/posts/{id}` routes the id is parsed up front: `None` means it isn't a
/// positive integer (400 `invalid post id`, raised by the handler after auth where auth applies).
#[derive(Clone, Copy)]
pub enum Route {
    Health,
    Feed,
    CreatePost,
    GetPost(Option<i64>),
    LikePost(Option<i64>),
    NotFound,
}

impl Route {
    pub fn needs_auth(self) -> bool {
        matches!(self, Route::CreatePost | Route::LikePost(_))
    }

    pub fn reads_body(self) -> bool {
        matches!(self, Route::CreatePost)
    }
}

/// `path` has its query string already removed.
pub fn route(method: Method, path: &str) -> Route {
    match (method, path) {
        (Method::Get, "/health") => Route::Health,
        (Method::Get, "/feed") => Route::Feed,
        (Method::Post, "/posts") => Route::CreatePost,
        _ => {
            let Some(rest) = path.strip_prefix("/posts/") else { return Route::NotFound };
            match (method, rest.split_once('/')) {
                (Method::Get, None) if !rest.is_empty() => Route::GetPost(parse_positive_int(rest)),
                (Method::Post, Some((id, "like"))) if !id.is_empty() => Route::LikePost(parse_positive_int(id)),
                _ => Route::NotFound,
            }
        }
    }
}

pub async fn handle(state: &SharedState, req: Request) -> Response {
    let result = match req.route {
        Route::Health => return health::health(state).await,
        Route::Feed => posts::feed(state).await,
        Route::CreatePost => posts::create_post(state, &req).await,
        Route::GetPost(id) => posts::get_post(state, id).await,
        Route::LikePost(id) => posts::like_post(state, &req, id).await,
        Route::NotFound => Err(AppError::NotFound),
    };
    result.unwrap_or_else(AppError::into_response)
}
