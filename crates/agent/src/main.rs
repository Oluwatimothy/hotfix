//! The guest service: virtax runs it in each machine as `hotfix-agent PLACE SOCKET`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hotfix_agent::keeper::Keeper;
use hotfix_agent::log::say;
use hotfix_agent::proto::agent_server::{Agent, AgentServer};
use hotfix_agent::proto::init::guest_server::{Guest, GuestServer};
use hotfix_agent::proto::init::{ConfigureAnswer, ConfigureRequest, Hook, HookAnswer, HookRequest};
use hotfix_agent::proto::{LookRequest, Order, Report};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use rustix::thread::gettid;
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

/// How often a call that waits for the keeper sees whether whoever has it is still there.
const MISSED_WITHIN: Duration = Duration::from_millis(50);
/// How long the agent answers that the kernel has ended a part of it, before it starts anew.
const SAYS_SO_FOR: Duration = Duration::from_secs(1);

/// The thread that has the keeper, or 0. A kernel that runs into a bug ends the thread it was working for and goes on. The
/// thread does not get to say so, and whatever it had locked stays locked.
#[derive(Clone, Default)]
struct AtWork(Arc<AtomicI32>);

impl AtWork {
    fn begin(&self) -> impl Drop + use<> {
        struct Done(AtWork);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.0.store(0, Ordering::Release);
            }
        }
        self.0.store(gettid().as_raw_nonzero().get(), Ordering::Release);
        Done(self.clone())
    }

    /// Comes back only once the thread that has the keeper is no more.
    async fn ended(&self) {
        loop {
            tokio::time::sleep(MISSED_WITHIN).await;
            let thread = self.0.load(Ordering::Acquire);
            let is_gone = Pid::from_raw(thread).is_some_and(|thread| test_kill_process(thread) == Err(Errno::SRCH));
            /* A thread that ended by itself was done, and has said so by now. */
            if is_gone && self.0.load(Ordering::Acquire) == thread {
                return;
            }
        }
    }
}

#[derive(Clone)]
struct Service {
    keeper: Arc<Mutex<Keeper>>,
    at_work: AtWork,
    configured: watch::Sender<bool>,
    busy: Arc<Notify>,
}

impl Service {
    /// Comes back once the agent has read what is on the disk, and knows whom to trust. Before that it has nothing to say
    /// of how things are.
    async fn is_configured(&self) -> Result<(), Status> {
        let mut configured = self.configured.subscribe();
        let is_so = tokio::time::timeout(TRUSTED_WITHIN, configured.wait_for(|configured| *configured)).await;
        is_so.map(drop).map_err(|_| Status::unavailable("the agent has not been configured yet"))
    }

    /// Does something with the keeper, away from what answers calls: the kernel may take its time.
    async fn with<T: Send + 'static>(&self, what: impl FnOnce(&mut Keeper) -> T + Send + 'static) -> Result<T, Status> {
        let done = self.quietly(what).await;
        self.busy.notify_one();
        done
    }

    async fn quietly<T: Send + 'static>(&self, what: impl FnOnce(&mut Keeper) -> T + Send + 'static) -> Result<T, Status> {
        let (keeper, at_work) = (Arc::clone(&self.keeper), self.at_work.clone());
        let done = tokio::task::spawn_blocking(move || {
            let mut keeper = keeper.lock().unwrap_or_else(PoisonError::into_inner);
            let _working = at_work.begin();
            what(&mut keeper)
        });
        tokio::select! {
            done = done => done.map_err(|error| Status::internal(error.to_string())),
            () = self.at_work.ended() => {
                /* Nobody gets at the keeper any more. A new agent finds on the disk what this one was doing. */
                tokio::spawn(async {
                    tokio::time::sleep(SAYS_SO_FOR).await;
                    say(format_args!("the kernel has ended a thread of the agent in the middle of its work"));
                    std::process::abort()
                });
                Err(Status::aborted("the kernel ran into a bug, and ended the agent in the middle of its work"))
            }
        }
    }

    /// Watches a change for as long as it is on trial, and tries again what could not be done, such as while a task slept
    /// inside a function that is to change. Where there is neither, it leaves the machine alone. An order that was carried
    /// out in a hurry is put on the disk first.
    async fn keep_at_it(self) {
        let (mut pause, mut waited) = (AGAIN_FIRST, Duration::ZERO);
        loop {
            let is_busy = self.quietly(|keeper| {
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
            keeper.is_urgent = true;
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
        let taken = self.with(|keeper| {
            keeper.is_urgent = true;
            keeper.take_ordered().map(|()| keeper.settle(AT_A_HOOK))
        });
        let taken = taken.await?;
        if let Err(error) = taken {
            say(format_args!("the order that lies ready cannot be taken yet: {error:#}"));
            let _ = tokio::time::timeout(CONFIGURED_WITHIN, configured.changed()).await;
            self.with(|keeper| {
                if let Err(error) = keeper.take_ordered() {
                    say(format_args!("the order that lies ready is not taken: {error:#}"));
                }
                keeper.settle(AT_A_HOOK);
            })
            .await?;
        }
        /* What is made from the machine is to have the order as well. When it wakes, nobody waits for that. */
        self.with(if moment == Hook::BeforeCapture { Keeper::is_captured } else { Keeper::goes_on }).await?;
        say(format_args!("{} is settled", moment.as_str_name()));
        Ok(Response::new(HookAnswer { done: true }))
    }
}

#[tonic::async_trait]
impl Agent for Service {
    async fn settle(&self, request: Request<Order>) -> Result<Response<Report>, Status> {
        let order = request.into_inner();
        self.is_configured().await?;
        let report = self.with(move |keeper| {
            keeper.is_urgent = false;
            keeper.take(order)?;
            keeper.settle(Duration::from_secs(60));
            keeper.probe();
            anyhow::Ok(keeper.report())
        });
        report.await?.map(Response::new).map_err(|error| Status::invalid_argument(format!("{error:#}")))
    }

    async fn look(&self, _: Request<LookRequest>) -> Result<Response<Report>, Status> {
        self.is_configured().await?;
        let report = self.with(|keeper| {
            keeper.probe();
            keeper.report()
        });
        report.await.map(Response::new)
    }
}

/* Nothing is written to the output that virtax gives a service, for the reason that is given with `say`. */
fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|panic| say(panic)));
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(format_args!("the agent ends: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn serve() -> Result<()> {
    let args = std::env::args().skip(1).map(PathBuf::from).collect::<Vec<_>>();
    let [place, socket] = &args[..] else { bail!("virtax runs this as hotfix-agent PLACE SOCKET") };
    let service = Service {
        keeper: Arc::new(Mutex::new(Keeper::new(place)?)),
        at_work: AtWork::default(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_thread_that_ends_in_the_middle_is_missed() {
        let at_work = AtWork::default();
        let (whole, cut) = (at_work.clone(), at_work.clone());
        std::thread::spawn(move || drop(whole.begin())).join().expect("it only ends");
        assert!(tokio::time::timeout(MISSED_WITHIN * 4, at_work.ended()).await.is_err(), "it was done");
        std::thread::spawn(move || std::mem::forget(cut.begin())).join().expect("it only ends");
        assert!(tokio::time::timeout(MISSED_WITHIN * 40, at_work.ended()).await.is_ok(), "it never said that it was done");
    }
}
