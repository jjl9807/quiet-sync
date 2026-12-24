//! A Quiet link starts a browser flow. Only the owner's confirmed POST consumes it.

use std::time::{Duration, Instant};

use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{HeaderMap, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use chrono::{DateTime, NaiveDate};
use futures_util::StreamExt;

use super::*;
use crate::auth::{self, Principal};

const COOKIE: &str = "quiet_export";

pub(in crate::sync) fn download_routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/exports/{id}/{token}", get(open))
        .route("/exports/download", get(confirm).post(download))
}

#[derive(Deserialize)]
struct QueryDay {
    day: Option<String>,
}

#[derive(Clone)]
pub(super) struct Ticket {
    pub(super) user: String,
    id: String,
    hash: String,
    day: NaiveDate,
    expires: Instant,
    confirmation: Option<(String, String)>,
}

fn valid(row: &Export, hash: &str) -> bool {
    ready(row) && row.consumed_at.is_none() && row.download_digest.as_deref() == Some(hash)
}

async fn owner(s: &SyncService, headers: &HeaderMap, user: &str) -> Result<Option<Principal>> {
    match s.auth.web_session(headers).await {
        Ok(p) if p.user_id == user => Ok(Some(p)),
        Ok(_) => Err(Error::NotFound),
        Err(auth::Error::Unauthorized) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn open(
    State(s): State<SyncService>,
    Path((id, raw)): Path<(String, String)>,
    Query(query): Query<QueryDay>,
    headers: HeaderMap,
) -> Result<Response> {
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    let hash = digest("export", &raw);
    let row =
        s.db.read(async |conn| Export::filter_by_export_id(&id).first().exec(conn).await)
            .await?
            .filter(|r| valid(r, &hash))
            .ok_or(Error::NotFound)?;
    owner(&s, &headers, &row.user_id).await?;
    let day = query
        .day
        .and_then(|day| NaiveDate::parse_from_str(&day, "%Y-%m-%d").ok())
        .or_else(|| DateTime::from_timestamp_millis(row.created_at).map(|v| v.date_naive()))
        .ok_or(Error::Internal)?;
    let cookie = token("");
    let mut tickets = s.exports.tickets.lock().map_err(|_| Error::Internal)?;
    let time = Instant::now();
    tickets.retain(|_, t| t.expires > time);
    if tickets.len() >= 4096 {
        return Err(Error::Unavailable);
    }
    tickets.insert(
        cookie.clone(),
        Ticket {
            user: row.user_id,
            id,
            hash,
            day,
            expires: time + Duration::from_secs(600),
            confirmation: None,
        },
    );
    let mut res = Redirect::to("/exports/download").into_response();
    s.auth.set_cookie(&mut res, COOKIE, &cookie)?;
    res.headers_mut()
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    Ok(res)
}

async fn resolve<'a>(s: &SyncService, headers: &'a HeaderMap) -> Result<(&'a str, Ticket, Export)> {
    let cookie = s
        .auth
        .cookie(headers, COOKIE)
        .map_err(|_| Error::NotFound)?;
    let ticket = s
        .exports
        .tickets
        .lock()
        .map_err(|_| Error::Internal)?
        .get(cookie)
        .filter(|t| t.expires > Instant::now())
        .cloned()
        .ok_or(Error::NotFound)?;
    let row =
        s.db.read(async |conn| {
            Export::filter_by_user_id_and_export_id(&ticket.user, &ticket.id)
                .first()
                .exec(conn)
                .await
        })
        .await?
        .filter(|r| valid(r, &ticket.hash))
        .ok_or(Error::NotFound)?;
    Ok((cookie, ticket, row))
}

fn chinese(headers: &HeaderMap) -> bool {
    let language = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix("quiet_language="));
    match language {
        Some("zh") => true,
        Some("en") => false,
        _ => headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(['-', ';', ',']).next())
            .is_some_and(|language| language.trim().eq_ignore_ascii_case("zh")),
    }
}

async fn confirm(State(s): State<SyncService>, headers: HeaderMap) -> Result<Response> {
    let (cookie, ticket, _) = resolve(&s, &headers).await?;
    let Some(p) = owner(&s, &headers, &ticket.user).await? else {
        return Ok(Redirect::to("/?download=1").into_response());
    };
    let csrf = token("");
    let mut tickets = s.exports.tickets.lock().map_err(|_| Error::Internal)?;
    tickets.get_mut(cookie).ok_or(Error::NotFound)?.confirmation =
        Some((p.session_id, csrf.clone()));
    drop(tickets);
    let (lang, title, download, back) = if chinese(&headers) {
        ("zh-CN", "导出文件已就绪", "下载 ZIP", "返回账户")
    } else {
        (
            "en",
            "Your export is ready",
            "Download ZIP",
            "Back to account",
        )
    };
    let day = ticket.day;
    let html = format!(
        r#"<!doctype html>
<html lang="{lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · Quiet Sync</title>
<link rel="icon" href="/favicon.svg">
<style>
:root {{ color-scheme: light dark; --page: #eff0f1; --card: #fff; --text: #0a0a0a; --muted: #737373; --primary: #171717; --label: #fafafa; --edge: #0002; }}
@media (prefers-color-scheme: dark) {{
  :root {{ --page: #1c1c1c; --card: #262626; --text: #fafafa; --muted: #a1a1a1; --primary: #e5e5e5; --label: #171717; --edge: #fff2; }}
  img {{ filter: invert(1); }}
}}
body {{ display: grid; place-items: center; min-height: 100svh; margin: 0; background: var(--page); color: var(--text); font: 14px/20px -apple-system, BlinkMacSystemFont, "PingFang SC", "Segoe UI", "Microsoft YaHei", system-ui, sans-serif; }}
main {{ box-sizing: border-box; width: min(390px, 100% - 32px); padding: 32px 24px 24px; text-align: center; background: var(--card); border-radius: 16px; box-shadow: 0 0 0 .5px var(--edge), 0 1px 3px #0001; }}
h1 {{ margin: 14px 0 4px; font-size: 22px; line-height: 28px; font-weight: 600; letter-spacing: -.02em; }}
p {{ margin: 0 0 24px; color: var(--muted); }}
button {{ border: 0; border-radius: 10px; background: var(--primary); width: 100%; min-height: 40px; margin-bottom: 16px; color: var(--label); font: inherit; font-weight: 500; cursor: pointer; }}
button:hover {{ opacity: .9; }}
a {{ color: inherit; text-decoration-color: var(--muted); text-underline-offset: 4px; }}
a:hover {{ text-decoration-color: currentColor; }}
</style>
</head>
<body><main>
<img width="44" height="44" src="/favicon.svg" alt="Quiet Sync">
<h1>{title}</h1>
<p>Quiet export {day}.zip</p>
<form action="/exports/download" method="post">
<input type="hidden" name="csrf" value="{csrf}">
<button type="submit">{download}</button>
</form>
<a href="/#data">{back}</a>
</main></body>
</html>"#
    );
    // A no-referrer policy can turn the Origin of a form POST into "null". This page's URL no longer carries the download token.
    Ok(([
        (header::REFERRER_POLICY, "same-origin"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"),
    ], Html(html)).into_response())
}

async fn download(
    State(s): State<SyncService>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    let (cookie, ticket, row) = resolve(&s, &headers).await?;
    let p = owner(&s, &headers, &ticket.user)
        .await?
        .ok_or(Error::NotFound)?;
    let (session, expected) = ticket.confirmation.ok_or(Error::NotFound)?;
    let mut fields = url::form_urlencoded::parse(&body);
    if p.session_id != session
        || !matches!(fields.next(),Some((k,v)) if k=="csrf" && v==expected)
        || fields.next().is_some()
    {
        return Err(auth::Error::Forbidden.into());
    }
    let user = &ticket.user;
    let guard = s.exports.lease(user)?.read_owned().await;
    let size = row.bytes.ok_or(Error::Unavailable)? as u64;
    let stream = s.store.archive_stream(&archive_key(&row)?, size).await?;
    s.db.write_checked(Some(user), async |tx| {
        require_session(tx, &p).await?;
        let used = sql::statement(
            "UPDATE exports SET consumed_at=$1,download_digest=NULL
             WHERE user_id=$2 AND export_id=$3 AND download_digest=$4
             AND state='ready' AND expires_at>$1 AND consumed_at IS NULL",
        )
        .bind(now())
        .bind(user)
        .bind(&ticket.id)
        .bind(&ticket.hash)
        .exec(tx)
        .await?;
        if used != 1 {
            return Err(Error::NotFound);
        }
        Ok(())
    })
    .await?;
    s.exports
        .tickets
        .lock()
        .map_err(|_| Error::Internal)?
        .remove(cookie);
    // Dropping the response body, including on disconnect, releases the archive lease.
    let mut response = Response::new(Body::from_stream(stream.map(move |item| {
        let _keep_alive = &guard;
        item
    })));
    let name = format!("attachment; filename=\"Quiet export {}.zip\"", ticket.day);
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, "application/zip".parse().unwrap());
    h.insert(
        header::CONTENT_DISPOSITION,
        name.parse().map_err(|_| Error::Internal)?,
    );
    h.insert(header::CONTENT_LENGTH, size.into());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    s.auth.set_cookie(&mut response, COOKIE, "")?;
    Ok(response)
}
