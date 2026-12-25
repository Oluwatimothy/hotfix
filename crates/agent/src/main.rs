//! The guest service: virtax runs it in each machine as `hotfix-agent PLACE SOCKET`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hotfix_agent::keeper::Keeper;
use hotfix_agent::proto::agent_server::{Agent, AgentServer};
use hotfix_agent::proto::init::guest_server::{Guest, GuestServer};
use hotfix_agent::proto::init::{ConfigureAnswer, ConfigureRequest, HookAnswer, HookRequest};
use hotfix_agent::proto::{LookRequest, Order, Report};
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};

/// Virtax waits five seconds for a guest service at a wake or a capture. This leaves it some.
const AT_A_HOOK: Duration = Duration::from_secs(3);
/// What a sleeping machine was ordered comes with its configuration as it wakes, which init hands over at the same time
/// as it tells of the wake. This is how long the one is waited for once the other is there.
const CONFIGURED_WITHIN: Duration = Duration::from_millis(25);
/// An order can come right after the agent started, ahead of its configuration, which says whom to trust.
const TRUSTED_WITHIN: Duration = Duration::from_secs(5);
const AGAIN_FIRST: Duration = Duration::from_secs(1);
const AGAIN_LAST: Duration = Duration::from_secs(30);
const MOST: usize = 64 << 20;

#[derive(Clone)]
struct Service {
    keeper: Arc<Mutex<Keeper>>,
    configured: watch::Sender<Option<tokio::time::Instant>>,
}

impl Service {
    /// Does something with the keeper, away from what answers calls: the kernel may take its time.
    async fn with<T: Send + 'static>(&self, what: impl FnOnce(&mut Keeper) -> T + Send + 'static) -> Result<T, Status> {
        let keeper = Arc::clone(&self.keeper);
        let done = tokio::task::spawn_blocking(move || what(&mut keeper.lock().unwrap_or_else(PoisonError::into_inner)));
        done.await.map_err(|error| Status::internal(error.to_string()))
    }

    /// Tries again what could not be done, such as while a task slept inside a function that is to change.
    async fn keep_at_it(self) {
        let mut pause = AGAIN_FIRST;
        loop {
            tokio::time::sleep(pause).await;
            let unsettled = self.with(|keeper| {
                if keeper.unsettled() {
                    keeper.settle(AT_A_HOOK);
                }
                keeper.unsettled()
            });
            pause = if unsettled.await.unwrap_or(true) { (pause * 2).min(AGAIN_LAST) } else { AGAIN_FIRST };
        }
    }
}

#[tonic::async_trait]
impl Guest for Service {
    async fn configure(&self, request: Request<ConfigureRequest>) -> Result<Response<ConfigureAnswer>, Status> {
        let config = request.into_inner().config;
        let done = self.with(move |keeper| {
            keeper.configure(&config)?;
            keeper.settle(AT_A_HOOK);
            anyhow::Ok(())
        });
        let done = done.await?;
        self.configured.send_replace(Some(tokio::time::Instant::now()));
        done.map_err(|error| Status::invalid_argument(format!("{error:#}")))?;
        Ok(Response::new(ConfigureAnswer { configured: true }))
    }

    /// Virtax shows a machine as running, or captures it, only once this has answered.
    async fn hook(&self, request: Request<HookRequest>) -> Result<Response<HookAnswer>, Status> {
        let moment = request.into_inner().moment();
        let mut configured = self.configured.subscribe();
        let just_now = configured.borrow_and_update().is_some_and(|at| at.elapsed() < AT_A_HOOK);
        if !just_now {
            let _ = tokio::time::timeout(CONFIGURED_WITHIN, configured.changed()).await;
        }
        self.with(|keeper| keeper.settle(AT_A_HOOK)).await?;
        println!("{} is settled", moment.as_str_name());
        Ok(Response::new(HookAnswer { done: true }))
    }
}

#[tonic::async_trait]
impl Agent for Service {
    async fn settle(&self, request: Request<Order>) -> Result<Response<Report>, Status> {
        let order = request.into_inner();
        let mut configured = self.configured.subscribe();
        if tokio::time::timeout(TRUSTED_WITHIN, configured.wait_for(Option::is_some)).await.is_err() {
            return Err(Status::unavailable("the agent has not been configured yet"));
        }
        let report = self.with(move |keeper| {
            keeper.take(order)?;
            keeper.settle(Duration::from_secs(60));
            anyhow::Ok(keeper.report())
        });
        report.await?.map(Response::new).map_err(|error| Status::invalid_argument(format!("{error:#}")))
    }

    async fn look(&self, _: Request<LookRequest>) -> Result<Response<Report>, Status> {
        self.with(|keeper| keeper.report()).await.map(Response::new)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).map(PathBuf::from).collect::<Vec<_>>();
    let [place, socket] = &args[..] else { bail!("virtax runs this as hotfix-agent PLACE SOCKET") };
    let service = Service { keeper: Arc::new(Mutex::new(Keeper::new(place)?)), configured: watch::Sender::new(None) };
    match std::fs::remove_file(socket) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("{} cannot be listened on", socket.display()))?;
    tokio::spawn(service.clone().keep_at_it());
    tonic::transport::Server::builder()
        .add_service(GuestServer::new(service.clone()))
        .add_service(AgentServer::new(service).max_decoding_message_size(MOST))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await?;
    Ok(())
}
