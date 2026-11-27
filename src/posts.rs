//! The four post endpoints. Each runs on our own Postgres client (`DB_DRIVER=own`, default), writing
//! the JSON straight from the binary row bytes, or on sqlx (`DB_DRIVER=sqlx`, kept for A/B runs).
//! Both run exactly the same SQL (SPEC.md).

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::{
    Db, SharedState,
    auth::{AuthUser, authenticate},
    error::AppError,
    extract::json_body,
    http::{Request, Response},
    json,
    pg::{Query, Rows},
};

pub const FEED_SIZE: i64 = 20;
const MAX_POST_BODY_LENGTH: usize = 500;

/// Shared SELECT (a macro so the full queries stay `&'static str`).
macro_rules! post_select {
    () => {
        "
  SELECT p.id, p.body, p.created_at, u.username,
         (SELECT count(*) FROM likes l WHERE l.post_id = p.id)::int AS like_count
    FROM posts p
    JOIN users u ON u.id = p.user_id"
    };
}
pub const FEED_SQL: &str = concat!(post_select!(), "\n     ORDER BY p.created_at DESC, p.id DESC\n     LIMIT $1");
pub const POST_BY_ID_SQL: &str = concat!(post_select!(), " WHERE p.id = $1");
pub const CREATE_SQL: &str = "INSERT INTO posts (user_id, body) VALUES ($1, $2) RETURNING id, created_at";
pub const LIKE_SQL: &str = "INSERT INTO likes (user_id, post_id) VALUES ($1, $2)
     ON CONFLICT (user_id, post_id) DO NOTHING";

// ---------------------------------------------------------------------------------------------
// Endpoints

/// GET /feed: the 20 most recent posts with author + like count.
pub async fn feed(state: &SharedState) -> Result<Response, AppError> {
    match &state.db {
        Db::Own(pool) => {
            let reply = pool.query(Query::Feed).await?;
            let mut out = Vec::with_capacity(reply.rows.len() + 64 * reply.nrows + 16);
            out.extend_from_slice(b"{\"posts\":[");
            let mut rows = Rows::new(&reply);
            let mut first = true;
            while rows.next_row().is_some() {
                if !first {
                    out.push(b',');
                }
                first = false;
                post_from_row(&mut out, &mut rows);
            }
            out.extend_from_slice(b"]}");
            Ok(Response { status: 200, body: out })
        }
        Db::Sqlx(pool) => {
            let rows: Vec<PostRow> = sqlx::query_as(FEED_SQL).bind(FEED_SIZE).fetch_all(pool).await?;
            Ok(Response::json(200, &FeedResponse { posts: rows.into_iter().map(Post::from).collect() }))
        }
    }
}

/// GET /posts/{id}: one post with author + like count.
pub async fn get_post(state: &SharedState, id: Option<i64>) -> Result<Response, AppError> {
    let id = id.ok_or(AppError::InvalidPostId)?;
    match &state.db {
        Db::Own(pool) => {
            let reply = pool.query(Query::Post(id)).await?;
            let mut rows = Rows::new(&reply);
            if rows.next_row().is_none() {
                return Err(AppError::PostNotFound);
            }
            let mut out = Vec::with_capacity(reply.rows.len() + 80);
            out.extend_from_slice(b"{\"post\":");
            post_from_row(&mut out, &mut rows);
            out.push(b'}');
            Ok(Response { status: 200, body: out })
        }
        Db::Sqlx(pool) => {
            let row: PostRow =
                sqlx::query_as(POST_BY_ID_SQL).bind(id).fetch_optional(pool).await?.ok_or(AppError::PostNotFound)?;
            Ok(Response::json(200, &PostResponse { post: Post::from(row) }))
        }
    }
}

/// POST /posts: create a post as the authenticated user. Body: `{"body":"..."}`.
pub async fn create_post(state: &SharedState, req: &Request) -> Result<Response, AppError> {
    let user = authenticate(state, req.auth.as_deref())?;
    let payload = json_body(req.json, &req.body)?;
    let body = payload.as_ref().and_then(|v| v.get("body")).and_then(Value::as_str).map(str::trim).unwrap_or("");
    if body.is_empty() {
        return Err(AppError::BodyRequired);
    }
    // JavaScript's String#length counts UTF-16 code units.
    if body.encode_utf16().count() > MAX_POST_BODY_LENGTH {
        return Err(AppError::BodyTooLong);
    }
    match &state.db {
        Db::Own(pool) => {
            let reply = pool.query(Query::Create { user: user.id, body: body.to_string() }).await?;
            let mut rows = Rows::new(&reply);
            rows.next_row().ok_or_else(|| AppError::Internal("INSERT ... RETURNING gave no row".into()))?;
            let (id, created_us) = (rows.int(), rows.int());
            let mut out = Vec::with_capacity(body.len() + user.username.len() + 128);
            out.extend_from_slice(b"{\"post\":");
            json::post(&mut out, id, body.as_bytes(), created_us, user.username.as_bytes(), 0);
            out.push(b'}');
            Ok(Response { status: 201, body: out })
        }
        Db::Sqlx(pool) => {
            let (id, created_at): (i64, DateTime<Utc>) =
                sqlx::query_as(CREATE_SQL).bind(user.id).bind(body).fetch_one(pool).await?;
            let AuthUser { username, .. } = user;
            let post =
                Post { id, body: body.to_string(), created_at: format_timestamp(created_at), author: username, like_count: 0 };
            Ok(Response::json(201, &PostResponse { post }))
        }
    }
}

/// POST /posts/{id}/like: idempotent like; a repeat is 200 with `already_liked: true`.
/// Auth is checked before the id (SPEC.md). 23503 = foreign_key_violation: the post doesn't exist.
pub async fn like_post(state: &SharedState, req: &Request, post_id: Option<i64>) -> Result<Response, AppError> {
    let user = authenticate(state, req.auth.as_deref())?;
    let post_id = post_id.ok_or(AppError::InvalidPostId)?;
    let inserted = match &state.db {
        Db::Own(pool) => match pool.query(Query::Like { user: user.id, post: post_id }).await {
            Ok(reply) => reply.affected > 0,
            Err(e) if e.code == "23503" => return Err(AppError::PostNotFound),
            Err(e) => return Err(e.into()),
        },
        Db::Sqlx(pool) => {
            let result = sqlx::query(LIKE_SQL).bind(user.id).bind(post_id).execute(pool).await.map_err(|err| match &err {
                sqlx::Error::Database(db) if db.code().as_deref() == Some("23503") => AppError::PostNotFound,
                _ => AppError::from(err),
            })?;
            result.rows_affected() > 0
        }
    };
    // {"liked":true,"already_liked":<bool>,"post_id":<id>}
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(if inserted { b"{\"liked\":true,\"already_liked\":false,\"post_id\":" } else { b"{\"liked\":true,\"already_liked\":true,\"post_id\":" });
    json::int(&mut out, post_id);
    out.push(b'}');
    Ok(Response { status: if inserted { 201 } else { 200 }, body: out })
}

/// One post row (id, body, created_at, username, like_count) as a JSON object.
fn post_from_row(out: &mut Vec<u8>, rows: &mut Rows<'_>) {
    let id = rows.int();
    let body = rows.bytes();
    let created_us = rows.int();
    let author = rows.bytes();
    let like_count = rows.int();
    json::post(out, id, body, created_us, author, like_count);
}

// ---------------------------------------------------------------------------------------------
// sqlx path: rows into structs, serde for the JSON

#[derive(sqlx::FromRow)]
struct PostRow {
    id: i64,
    body: String,
    created_at: DateTime<Utc>,
    username: String,
    like_count: i32,
}

/// Wire format; field order is the JSON key order.
#[derive(Serialize)]
struct Post {
    id: i64,
    body: String,
    created_at: String,
    author: String,
    like_count: i32,
}

#[derive(Serialize)]
struct FeedResponse {
    posts: Vec<Post>,
}

#[derive(Serialize)]
struct PostResponse {
    post: Post,
}

/// `2025-12-31T23:59:19.409Z`: UTC, milliseconds truncated (like JavaScript's `Date`).
fn format_timestamp(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

impl From<PostRow> for Post {
    fn from(row: PostRow) -> Self {
        Post { id: row.id, body: row.body, created_at: format_timestamp(row.created_at), author: row.username, like_count: row.like_count }
    }
}
