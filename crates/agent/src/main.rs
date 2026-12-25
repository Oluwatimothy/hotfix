//! The guest service: virtax runs it in each machine as `hotfix-agent PLACE SOCKET`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hotfix_agent::keeper::Keeper;
use hotfix_agent::proto::agent_server::{Agent, AgentServer};
use hotfix_agent::proto::init::guest_server::{Guest, GuestServer};
use hotfix_agent::proto::init::{ConfigureAnswer, ConfigureRequest, Hook, HookAnswer, HookRequest};
use hotfix_agent::proto::{LookRequest, Order, Report};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, watch};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};

/// Virtax waits five seconds for a guest service at a wake or a capture. This leaves it some.
const AT_A_HOOK: Duration = Duration::from_secs(3);
/// Init hands over a changed configuration at the same time as it tells of a wake. It is waited for only by an order that
/// is not signed by anybody trusted so far.
const CONFIGURED_WITHIN: Duration = Duration::from_secs(1);
/// An order can come right after the agent started, ahead of its configuration, which says whom to trust.
const TRUSTED_WITHIN: Duration = Duration::from_secs(5);
const AGAIN_FIRST: Duration = Duration::from_secs(1);
const AGAIN_LAST: Duration = Duration::from_secs(30);
const MOST: usize = 64 << 20;

/// How often a change on trial is looked at.
const WATCHED: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct Service {
    keeper: Arc<Mutex<Keeper>>,
    configured: watch::Sender<bool>,
    busy: Arc<Notify>,
}

impl Service {
    /// Does something with the keeper, away from what answers calls: the kernel may take its time.
    async fn with<T: Send + 'static>(&self, what: impl FnOnce(&mut Keeper) -> T + Send + 'static) -> Result<T, Status> {
        let keeper = Arc::clone(&self.keeper);
        let done = tokio::task::spawn_blocking(move || what(&mut keeper.lock().unwrap_or_else(PoisonError::into_inner)));
        let done = done.await.map_err(|error| Status::internal(error.to_string()));
        self.busy.notify_one();
        done
    }

    /// Watches a change for as long as it is on trial, and tries again what could not be done, such as while a task slept
    /// inside a function that is to change. Where there is neither, it leaves the machine alone. An order that was carried
    /// out in a hurry is put on the disk first.
    async fn keep_at_it(self) {
        let (mut pause, mut waited) = (AGAIN_FIRST, Duration::ZERO);
        loop {
            let keeper = Arc::clone(&self.keeper);
            let is_busy = tokio::task::spawn_blocking(move || {
                let mut keeper = keeper.lock().unwrap_or_else(PoisonError::into_inner);
                keeper.save();
                keeper.is_busy()
            });
            if !is_busy.await.unwrap_or(false) {
                (pause, waited) = (AGAIN_FIRST, Duration::ZERO);
                self.busy.notified().await;
                continue;
            }
            tokio::time::sleep(WATCHED).await;
            waited += WATCHED;
            let again = waited >= pause;
            let _ = self
                .with(move |keeper| {
                    keeper.watch();
                    if again && keeper.is_unsettled() {
                        keeper.settle(AT_A_HOOK);
                        keeper.probe();
                    }
                })
                .await;
            if again {
                (pause, waited) = ((pause * 2).min(AGAIN_LAST), Duration::ZERO);
            }
        }
    }
}

#[tonic::async_trait]
impl Guest for Service {
    async fn configure(&self, request: Request<ConfigureRequest>) -> Result<Response<ConfigureAnswer>, Status> {
        let config = request.into_inner().config;
        let done = self.with(move |keeper| {
            let done = keeper.configure(&config);
            keeper.settle(AT_A_HOOK);
            done
        });
        let done = done.await?;
        self.configured.send_replace(true);
        done.map_err(|error| Status::invalid_argument(format!("{error:#}")))?;
        Ok(Response::new(ConfigureAnswer { configured: true }))
    }

    /// Virtax shows a machine as running, or captures it, only once this has answered.
    async fn hook(&self, request: Request<HookRequest>) -> Result<Response<HookAnswer>, Status> {
        let moment = request.into_inner().moment();
        let mut configured = self.configured.subscribe();
        configured.mark_unchanged();
        let taken = self.with(|keeper| keeper.take_ordered().map(|()| keeper.settle(AT_A_HOOK))).await?;
        if let Err(error) = taken {
            println!("the order that lies ready cannot be taken yet: {error:#}");
            let _ = tokio::time::timeout(CONFIGURED_WITHIN, configured.changed()).await;
            self.with(|keeper| {
                if let Err(error) = keeper.take_ordered() {
                    println!("the order that lies ready is not taken: {error:#}");
                }
                keeper.settle(AT_A_HOOK);
            })
            .await?;
        }
        /* What is made from the machine is to have the order as well. When it wakes, nobody waits for that. */
        if moment == Hook::BeforeCapture {
            self.with(Keeper::save).await?;
        }
        println!("{} is settled", moment.as_str_name());
        Ok(Response::new(HookAnswer { done: true }))
    }
}

#[tonic::async_trait]
impl Agent for Service {
    async fn settle(&self, request: Request<Order>) -> Result<Response<Report>, Status> {
        let order = request.into_inner();
        let mut configured = self.configured.subscribe();
        if tokio::time::timeout(TRUSTED_WITHIN, configured.wait_for(|configured| *configured)).await.is_err() {
            return Err(Status::unavailable("the agent has not been configured yet"));
        }
        let report = self.with(move |keeper| {
            keeper.take(order)?;
            keeper.settle(Duration::from_secs(60));
            keeper.probe();
            anyhow::Ok(keeper.report())
        });
        report.await?.map(Response::new).map_err(|error| Status::invalid_argument(format!("{error:#}")))
    }

    async fn look(&self, _: Request<LookRequest>) -> Result<Response<Report>, Status> {
        let report = self.with(|keeper| {
            keeper.probe();
            keeper.report()
        });
        report.await.map(Response::new)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).map(PathBuf::from).collect::<Vec<_>>();
    let [place, socket] = &args[..] else { bail!("virtax runs this as hotfix-agent PLACE SOCKET") };
    let service = Service {
        keeper: Arc::new(Mutex::new(Keeper::new(place)?)),
        configured: watch::Sender::new(false),
        busy: Arc::default(),
    };
    match std::fs::remove_file(socket) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("{} cannot be listened on", socket.display()))?;
    let mut stops = signal(SignalKind::terminate())?;
    tokio::spawn(service.clone().keep_at_it());
    let server = tonic::transport::Server::builder()
        .add_service(GuestServer::new(service.clone()))
        .add_service(AgentServer::new(service.clone()).max_decoding_message_size(MOST))
        .serve_with_incoming(UnixListenerStream::new(listener));
    tokio::select! {
        ended = server => ended?,
        _ = stops.recv() => service.with(Keeper::leave).await?,
    }
    Ok(())
}
