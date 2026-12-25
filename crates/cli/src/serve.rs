//! `hotfix serve`: keeps the fleet, and shows how it stands to whoever opens the page.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use hotfix_fix::Trust;
use hotfix_fleet::Manner;
use hotfix_fleet::keep::{Board, Keep};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;
use tokio_stream::{Stream, StreamExt};

use crate::WantedArgs;
use crate::fleet::cleanly;

const PAGE: &str = include_str!("page.html");
/// The page brings all it needs, and may load nothing from anywhere else.
const ALLOWED: &str =
    "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src data:";
/// A rollout changes a lot at once. The page hears of it no more often than this.
const TELLS_EVERY: Duration = Duration::from_millis(50);

/// Answers only who asks for this machine by its address or as localhost. A page of somebody else's whose name was made to
/// lead here would otherwise read, through the browser of whoever has it open, which machines are not fixed yet.
async fn is_for_us(headers: HeaderMap, request: Request, next: Next) -> Response {
    let host = headers.get(header::HOST).and_then(|host| host.to_str().ok()).unwrap_or_default();
    let name = host.rsplit_once(':').filter(|(_, port)| port.parse::<u16>().is_ok()).map_or(host, |(name, _)| name);
    let is_address = name.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().is_ok();
    if is_address || name == "localhost" {
        next.run(request).await
    } else {
        (StatusCode::MISDIRECTED_REQUEST, "ask for this page by its address\n").into_response()
    }
}

async fn page() -> impl IntoResponse {
    ([(header::CONTENT_SECURITY_POLICY, ALLOWED), (header::CACHE_CONTROL, "no-cache")], Html(PAGE))
}

async fn state(State(board): State<watch::Receiver<Board>>) -> Json<Board> {
    Json(board.borrow().clone())
}

async fn changes(State(board): State<watch::Receiver<Board>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let changes =
        WatchStream::new(board).throttle(TELLS_EVERY).filter_map(|board| Event::default().json_data(board).ok()).map(Ok);
    Sse::new(changes).keep_alive(KeepAlive::default())
}

#[tokio::main]
pub async fn serve(args: &WantedArgs, listen: SocketAddr, manner: Manner) -> Result<ExitCode> {
    let fleet = args.fleet().await?;
    let trust = Trust::read(args.trust()?.iter().map(String::as_str))?;
    let (board, seen) = watch::channel(Board::default());
    let listener = TcpListener::bind(listen).await.with_context(|| format!("{listen} cannot be listened on"))?;
    println!("keeping the fleet as {} says, and showing it on http://{}", args.fixes.display(), listener.local_addr()?);
    if !listen.ip().is_loopback() {
        eprintln!("whoever reaches {listen} can read there which machines are not fixed yet");
    }
    let router = Router::new().route("/", get(page)).route("/state", get(state)).route("/changes", get(changes));
    let router = router.layer(from_fn(is_for_us)).with_state(seen);
    let keep = Keep { fleet: fleet.clone(), directory: args.fixes.clone(), trust, manner, board };
    cleanly(&fleet, async {
        tokio::select! {
            kept = keep.run() => kept?,
            served = axum::serve(listener, router) => served?,
        }
        Ok(ExitCode::SUCCESS)
    })
    .await
}
