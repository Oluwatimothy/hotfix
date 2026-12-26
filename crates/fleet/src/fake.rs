//! A cluster for tests. It answers at the wire as virtax's control API does, as far as Hotfix asks anything of it, and its
//! machines have kernels to which a fix does what a test says.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::extract::{Request, State as Of};
use axum::response::Response;
use hotfix_agent::proto::{self, Order, Report};
use hotfix_agent::{ORDERED, SPEAKS};
use prost::Message;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};
use tonic::codec::{EncodeBody, EncodeBuf, Encoder, SingleMessageCompressionOverride};
use tonic::{Code, Status};
use virtax_client::api::cluster::{changed, event::What};
use virtax_client::api::{cluster as c, disk as d, inside as i, machine as m, network as n, point as p, secret as s};
use virtax_cluster_proto as cluster;
use virtax_machine::proto as model;

use crate::orders::Orders;
use crate::{Fleet, Phase, Turns};

pub const SERVICE: &str = "hotfix";
const PORT: u16 = 7400;

/// What becomes of a kernel that gets a fix.
#[derive(Clone, Copy, Debug)]
pub enum Does {
    /// It goes down, and the machine is up again without.
    Crash,
    /// It goes down before the agent has written down what it was told.
    CrashUnnoted,
    /// It goes down as the fix is taken back, and the agent has written that down or not.
    CrashAsItGoes(bool),
    /// It warns after this long.
    WarnAfter(Duration),
    /// It answers nothing any more after this long.
    HangAfter(Duration),
    /// It cannot have it, for a task is just where that would go.
    Nothing,
    /// What the machine runs ends with this code.
    End(i32),
}

/// A kernel with the agent on it. A copy of the machine has it as it is.
#[derive(Clone, Debug, Default)]
struct Kernel {
    build_id: String,
    boot: u64,
    /// The last order, which outlives the kernel, and the fixes of it that are in force, and since when.
    order: Order,
    on: BTreeSet<String>,
    since: Option<Instant>,
    trouble: String,
    harm: String,
}

impl Kernel {
    fn wanted(&self) -> BTreeSet<String> {
        self.order.fixes.iter().filter(|fix| fix.build_id == self.build_id).map(|fix| fix.id.clone()).collect()
    }

    fn report(&self) -> Report {
        let wanted = self.wanted();
        let fix = |id: &String| proto::Fix {
            id: id.clone(),
            name: id.clone(),
            wanted: wanted.contains(id),
            in_force: self.on.contains(id),
            ..proto::Fix::default()
        };
        Report {
            build_id: self.build_id.clone(),
            order: self.order.number,
            fixes: wanted.union(&self.on).map(fix).collect(),
            trouble: self.trouble.clone(),
            boot: self.boot.to_string(),
            harm: self.harm.clone(),
            speaks: SPEAKS,
            ..Report::default()
        }
    }
}

#[derive(Clone, Debug)]
struct One {
    placed: cluster::Placed,
    kernel: Kernel,
}

/// A machine that was told something, or found it as it woke or started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub name: String,
    pub fixes: Vec<String>,
    pub at: Instant,
}

type Act = Box<dyn FnOnce(&Fake) + Send>;

#[derive(Default)]
struct State {
    made: usize,
    machines: BTreeMap<String, One>,
    disks: BTreeMap<String, model::Disk>,
    points: BTreeMap<String, (model::Point, Kernel)>,
    networks: BTreeMap<String, model::Network>,
    stores: BTreeMap<String, (model::SecretStore, BTreeMap<String, Vec<u8>>)>,
    does: BTreeMap<(String, String), Does>,
    /// Kernels that no copy can be made of a machine with.
    not_copied: BTreeSet<String>,
    /// The kernel that every machine starts with, if it is not the one that it had.
    starts_with: Option<String>,
    told: Vec<Told>,
    /// Machines whose agent does not answer.
    silent: BTreeSet<String>,
    /// Machines whose agent takes this long to answer.
    slow: BTreeMap<String, Duration>,
    /// Machines that cannot go to sleep.
    sleepless: BTreeSet<String>,
    /// How often each method was called.
    calls: BTreeMap<String, usize>,
    before: Vec<(String, String, Act)>,
}

#[derive(Clone)]
pub struct Fake {
    state: Arc<Mutex<State>>,
    events: broadcast::Sender<c::Event>,
    at: Ipv4Addr,
}

struct Raw;

impl Encoder for Raw {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Vec<u8>, into: &mut EncodeBuf<'_>) -> Result<(), Status> {
        bytes::BufMut::put_slice(into, &item);
        Ok(())
    }
}

type Answers = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Status>> + Send>>;

/// A failure as the control API sends one, for a client to know it by its name.
fn failure(code: Code, name: &str, detail: &impl Message) -> Status {
    #[derive(Clone, PartialEq, Message)]
    struct Any {
        #[prost(string, tag = "1")]
        type_url: String,
        #[prost(bytes = "vec", tag = "2")]
        value: Vec<u8>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct Details {
        #[prost(int32, tag = "1")]
        code: i32,
        #[prost(message, repeated, tag = "3")]
        details: Vec<Any>,
    }
    let any = Any { type_url: format!("type.googleapis.com/virtax.machine.{name}"), value: detail.encode_to_vec() };
    Status::with_details(code, name, Details { code: code as i32, details: vec![any] }.encode_to_vec().into())
}

fn missing(id: &str) -> Status {
    let (name, id) = (["NoSuchMachine", "NoSuchDisk", "NoSuchPoint", "NoSuchNetwork", "NoSuchStore"], id.to_owned());
    match id.split('_').next() {
        Some("mch") => failure(Code::NotFound, name[0], &model::NoSuchMachine { machine: id }),
        Some("dsk") => failure(Code::NotFound, name[1], &model::NoSuchDisk { disk: id }),
        Some("pnt") => failure(Code::NotFound, name[2], &model::NoSuchPoint { point: id }),
        Some("net") => failure(Code::NotFound, name[3], &model::NoSuchNetwork { network: id }),
        _ => failure(Code::NotFound, name[4], &model::NoSuchStore { store: id }),
    }
}

fn read<Asked: Message + Default>(bytes: &[u8]) -> Result<Asked, Status> {
    Asked::decode(bytes).map_err(|error| Status::invalid_argument(error.to_string()))
}

fn labels_of(described: Option<&model::Described>) -> BTreeMap<String, String> {
    described.and_then(|described| described.labels.clone()).map(|labels| labels.labels.into_iter().collect()).unwrap_or_default()
}

fn name_of(described: Option<&model::Described>) -> String {
    described.and_then(|described| described.name.clone()).unwrap_or_default()
}

fn matches(matching: Option<&model::Matching>, name: &str) -> bool {
    matching.and_then(|matching| matching.name.as_deref()).is_none_or(|asked| asked == name)
}

impl State {
    fn id(&mut self, kind: &str) -> String {
        self.made += 1;
        format!("{kind}_{:04}", self.made)
    }

    fn one(&mut self, id: &str) -> Result<&mut One, Status> {
        self.machines.get_mut(id).ok_or_else(|| missing(id))
    }

    fn what_it_does(&self, fix: &str, name: &str) -> Option<Does> {
        let on = |name: &str| self.does.get(&(fix.to_owned(), name.to_owned())).copied();
        on(name).or_else(|| on(""))
    }

    /// The agent of the machine is given an order, by whoever: whether the machine is still up after that.
    fn take(&mut self, id: &str, order: Order) -> bool {
        let Some(One { mut placed, mut kernel }) = self.machines.get(id).cloned() else { return false };
        if order.number < kernel.order.number {
            return true;
        }
        let (had, before) = (kernel.wanted(), kernel.order.clone());
        kernel.order = Order { files: Vec::new(), ..order };
        let wanted = kernel.wanted();
        if wanted != had {
            kernel.harm.clear();
        }
        self.told.push(Told { name: placed.name.clone(), fixes: wanted.iter().cloned().collect(), at: Instant::now() });
        let does = |which: fn(&Does) -> bool| {
            wanted.difference(&kernel.on).any(|fix| self.what_it_does(fix, &placed.name).as_ref().is_some_and(which))
        };
        let goes = kernel.on.difference(&wanted).find_map(|fix| match self.what_it_does(fix, &placed.name)? {
            Does::CrashAsItGoes(is_noted) => Some(is_noted),
            _ => None,
        });
        let mut is_up = true;
        if let Some(is_noted) = goes {
            let harm = if is_noted { "the machine went down on it".into() } else { String::new() };
            let order = if is_noted { kernel.order } else { before };
            kernel = Kernel { build_id: kernel.build_id, boot: kernel.boot + 1, order, harm, ..Kernel::default() };
            is_up = false;
        } else if !kernel.harm.is_empty() {
            kernel.trouble = kernel.harm.clone();
        } else if does(|does| matches!(does, Does::Nothing)) {
            kernel.trouble = "a task is inside a function that changes".into();
        } else if does(|does| matches!(does, Does::Crash)) {
            kernel.boot += 1;
            (kernel.on, kernel.harm) = (BTreeSet::new(), "the machine went down on it".into());
            is_up = false;
        } else if does(|does| matches!(does, Does::CrashUnnoted)) {
            kernel = Kernel { build_id: kernel.build_id, boot: kernel.boot + 1, order: before, ..Kernel::default() };
            is_up = false;
        } else {
            (kernel.on, kernel.since, kernel.trouble) = (wanted.clone(), Some(Instant::now()), String::new());
        }
        let ends = wanted.iter().find_map(|fix| match self.what_it_does(fix, &placed.name)? {
            Does::End(code) => Some(code),
            _ => None,
        });
        if let Some(code) = ends {
            is_up = false;
            placed.ended = Some(cluster::placed::Ended::Code(code));
            (placed.phase, placed.wanted) = (model::Phase::Stopped.into(), model::Phase::Stopped.into());
        }
        self.machines.insert(id.to_owned(), One { placed, kernel });
        is_up
    }

    /// The order that lies ready for a machine as it wakes or starts, which it takes before it is shown to run.
    fn take_ordered(&mut self, id: &str) {
        let files = self.machines.get(id).and_then(|one| one.placed.inside.as_ref()?.environment.clone());
        let laid = files.and_then(|environment| environment.files.into_iter().find(|file| file.path == ORDERED)?.secret);
        let laid = laid.and_then(|secret| self.stores.get(&secret.store)?.1.get(&secret.name).cloned());
        if let Some(order) = laid.and_then(|bytes| Order::decode(&*bytes).ok()) {
            self.take(id, order);
        }
    }

    /// What has become of a machine's kernel by now. None if it answers nothing.
    fn look(&mut self, id: &str) -> Option<Report> {
        let One { placed, mut kernel } = self.machines.get(id).cloned()?;
        let ran = kernel.since.map(|since| since.elapsed()).unwrap_or_default();
        for does in kernel.on.iter().filter_map(|fix| self.what_it_does(fix, &placed.name)) {
            match does {
                Does::HangAfter(after) if ran >= after => return None,
                Does::WarnAfter(after) if ran >= after && kernel.harm.is_empty() => kernel.harm = "its kernel warned".into(),
                _ => {}
            }
        }
        let report = kernel.report();
        self.machines.insert(id.to_owned(), One { placed, kernel });
        Some(report)
    }
}

impl Fake {
    pub async fn start() -> (Self, Fleet) {
        static NEXT: AtomicU8 = AtomicU8::new(1);
        /* A test may run in a process of its own, beside others. */
        let [.., process] = std::process::id().to_be_bytes();
        let at = Ipv4Addr::new(127, 83, process, NEXT.fetch_add(1, Ordering::Relaxed));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from((at, PORT))).await.expect("the address is free");
        let fake = Self { state: Arc::default(), events: broadcast::channel(4096).0, at };
        let router = axum::Router::new().fallback(answered).with_state(fake.clone());
        tokio::spawn(async { axum::serve(listener, router).await });
        let (api, key) = (at.to_string().parse().expect("an address"), "secret".parse::<virtax::ApiKey>().expect("a key"));
        let client = virtax::Client::connect(&api, key).await.expect("it answers");
        let fleet = Fleet {
            client,
            service: SERVICE.into(),
            trust: vec!["a key".into()],
            run: "run".into(),
            orders: Arc::new(tokio::sync::Mutex::new(Orders::default())),
            turns: Turns::default(),
        };
        (fake, fleet)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has a machine of this name run with this kernel. Its id.
    pub fn machine(&self, name: &str, build_id: &str) -> String {
        let mut state = self.state();
        let (id, disk) = (state.id("mch"), state.id("dsk"));
        state.disks.insert(disk.clone(), model::Disk { id: disk.clone(), ready: true, ..Default::default() });
        let block = model::BlockDevice { name: "boot".into(), disk, mount_at: None };
        let shape = model::Shape {
            cpus: 1,
            memory: 1 << 28,
            kind: model::Kind::Oci.into(),
            devices: vec![model::Device { kind: Some(model::device::Kind::Block(block)) }],
            ..Default::default()
        };
        let placed = cluster::Placed {
            id: id.clone(),
            name: name.into(),
            shape: Some(shape),
            inside: Some(model::Inside { environment: Some(model::Environment::default()), ..Default::default() }),
            phase: model::Phase::Running.into(),
            wanted: model::Phase::Running.into(),
            on: Some("worker".into()),
            ..Default::default()
        };
        state.machines.insert(id.clone(), One { placed, kernel: Kernel { build_id: build_id.into(), ..Kernel::default() } });
        drop(state);
        self.says(What::MachineCreated(c::MachineCreated { machine: id.clone() }));
        id
    }

    /// Has a fix do this to every machine, or only to the one of this name. A copy of it has another name.
    pub fn fix(&self, id: &str, name: &str, does: Does) {
        self.state().does.insert((id.into(), name.into()), does);
    }

    /// Whether the agent of a machine answers.
    pub fn answers(&self, id: &str, does: bool) {
        let silent = &mut self.state().silent;
        let _ = if does { silent.remove(id) } else { silent.insert(id.into()) };
    }

    /// Whatever the agent of a machine does, it says so only after this long.
    pub fn answers_after(&self, id: &str, long: Duration) {
        self.state().slow.insert(id.into(), long);
    }

    pub fn does_not_sleep(&self, id: &str) {
        self.state().sleepless.insert(id.into());
    }

    /// Somebody asks a machine to stop, and it takes its time.
    pub fn is_to_stop(&self, id: &str) {
        if let Ok(one) = self.state().one(id) {
            one.placed.wanted = model::Phase::Stopped.into();
        }
    }

    /// Somebody asks a machine that sleeps to wake, and it takes its time.
    pub fn is_to_wake(&self, id: &str) {
        if let Ok(one) = self.state().one(id) {
            one.placed.wanted = model::Phase::Running.into();
        }
    }

    pub fn is_not_copied(&self, build_id: &str) {
        self.state().not_copied.insert(build_id.into());
    }

    pub fn starts_with(&self, build_id: &str) {
        self.state().starts_with = Some(build_id.into());
    }

    /// Does something once, right before a call of this method about this machine is answered.
    pub fn before(&self, method: &str, id: &str, act: impl FnOnce(&Self) + Send + 'static) {
        self.state().before.push((method.into(), id.into(), Box::new(act)));
    }

    /// The machine as virtax shows it, with the fixes that are in force in its kernel.
    pub fn has(&self, id: &str) -> Vec<String> {
        self.state().machines.get(id).map(|one| one.kernel.on.iter().cloned().collect()).unwrap_or_default()
    }

    pub fn labels(&self, id: &str) -> BTreeMap<String, String> {
        let state = self.state();
        state.machines.get(id).map(|one| one.placed.labels.clone().into_iter().collect()).unwrap_or_default()
    }

    /// The names of the machines that were told something, in turn, without the copies.
    pub fn told(&self) -> Vec<Told> {
        self.state().told.iter().filter(|told| told.name != "hotfix copy").cloned().collect()
    }

    pub fn forget(&self) {
        self.state().told.clear();
    }

    pub fn calls(&self, method: &str) -> usize {
        self.state().calls.get(method).copied().unwrap_or(0)
    }

    /// How many machines, disks, points and networks there are.
    pub fn count(&self) -> [usize; 4] {
        let state = self.state();
        [state.machines.len(), state.disks.len(), state.points.len(), state.networks.len()]
    }

    /// Has a machine go to another phase, as somebody else may ask for at any time.
    pub fn goes(&self, id: &str, to: Phase) {
        let to = match to {
            Phase::Running => model::Phase::Running,
            Phase::Hibernated => model::Phase::Hibernated,
            _ => model::Phase::Stopped,
        };
        let mut state = self.state();
        let starts_with = state.starts_with.clone();
        let Ok(One { placed, kernel }) = state.one(id) else { return };
        let from = placed.phase();
        (placed.phase, placed.wanted) = (to.into(), to.into());
        placed.on = (to == model::Phase::Running).then(|| "worker".into());
        if (from, to) == (model::Phase::Stopped, model::Phase::Running) {
            *kernel = Kernel {
                build_id: starts_with.unwrap_or(kernel.build_id.clone()),
                boot: kernel.boot + 1,
                order: kernel.order.clone(),
                harm: kernel.harm.clone(),
                ..Kernel::default()
            };
            /* The agent has the last order on the machine's disk, and what came of it. */
            let order = kernel.order.clone();
            state.take(id, order);
        }
        if to == model::Phase::Running && from != to {
            state.take_ordered(id);
        }
        drop(state);
        self.says(What::MachinePhase(c::MachinePhase { machine: id.into(), from: from.into(), to: to.into() }));
    }

    fn says(&self, what: What) {
        let _ = self.events.send(c::Event { at: 1, time: None, what: Some(what) });
    }

    fn has_changed(&self, id: &str) {
        self.says(What::Changed(c::Changed { of: changed::Of::Machine.into(), id: id.into(), gone: false }));
    }

    fn acts_before(&self, method: &str, id: &str) {
        loop {
            let mut state = self.state();
            let Some(at) = state.before.iter().position(|(of, machine, _)| of == method && machine == id) else { return };
            let (.., act) = state.before.remove(at);
            drop(state);
            act(self);
        }
    }

    fn events_from_now(&self, about: Option<String>) -> Answers {
        let events = BroadcastStream::new(self.events.subscribe()).filter_map(move |event| {
            let event = event.ok()?;
            let machine = match event.what.as_ref()? {
                What::MachineCreated(one) => &one.machine,
                What::MachineRemoved(one) => &one.machine,
                What::MachinePhase(one) => &one.machine,
                What::Changed(one) => &one.id,
                _ => return None,
            };
            about.as_ref().is_none_or(|about| about == machine).then(|| Ok(event.encode_to_vec()))
        });
        Box::pin(events)
    }

    async fn called(&self, start: i::CallStart, said: Vec<u8>) -> Result<Vec<u8>, Status> {
        let id = start.machine;
        self.acts_before("Agent/Look", &id);
        let answer = {
            let mut state = self.state();
            if state.silent.contains(&id) {
                return Err(Status::unavailable("nothing listens there"));
            }
            let one = state.one(&id)?;
            let services = one.placed.inside.as_ref().map(|inside| inside.services.clone()).unwrap_or_default();
            if one.placed.phase() != model::Phase::Running || !services.iter().any(|uses| uses.service == SERVICE) {
                return Err(Status::unavailable("nothing listens there"));
            }
            if start.method.ends_with("/Settle") && !state.take(&id, read(&said)?) {
                return Err(Status::unavailable("the connection broke"));
            }
            state.look(&id)
        };
        let slow = self.state().slow.get(&id).copied().unwrap_or_default();
        tokio::time::sleep(slow).await;
        match answer {
            Some(report) => Ok(i::Chunk { bytes: report.encode_to_vec() }.encode_to_vec()),
            None => std::future::pending().await,
        }
    }

    fn asked(&self, method: &str, body: &[u8]) -> Result<Vec<u8>, Status> {
        Ok(match method {
            "Machine/Get" => {
                let id = read::<m::GetRequest>(body)?.machine;
                self.acts_before(method, &id);
                self.state().one(&id)?.placed.encode_to_vec()
            }
            "Machine/List" => {
                let matching = read::<m::ListRequest>(body)?.matching;
                let machines = self.state().machines.values().map(|one| one.placed.clone()).collect::<Vec<_>>();
                let machines = machines.into_iter().filter(|placed| matches(matching.as_ref(), &placed.name)).collect();
                m::ListAnswer { machines }.encode_to_vec()
            }
            "Machine/Update" => {
                let asked = read::<m::UpdateRequest>(body)?;
                let labels = asked.described.and_then(|described| described.labels);
                let mut state = self.state();
                let placed = &mut state.one(&asked.machine)?.placed;
                if let Some(labels) = labels {
                    placed.labels = labels.labels;
                }
                let placed = placed.encode_to_vec();
                drop(state);
                self.has_changed(&asked.machine);
                placed
            }
            "Machine/Capture" => self.captured(&read(body)?)?.encode_to_vec(),
            "Machine/Create" => self.created(read(body)?)?.encode_to_vec(),
            "Machine/Hibernate" => self.sent(&read::<m::HibernateRequest>(body)?.machine, Phase::Hibernated)?,
            "Machine/Wake" => self.sent(&read::<m::WakeRequest>(body)?.machine, Phase::Running)?,
            "Machine/Stop" => self.sent(&read::<m::StopRequest>(body)?.machine, Phase::Stopped)?,
            "Machine/Remove" => {
                let id = read::<m::RemoveRequest>(body)?.machine;
                self.state().machines.remove(&id).ok_or_else(|| missing(&id))?;
                self.says(What::MachineRemoved(c::MachineRemoved { machine: id.clone() }));
                m::RemoveAnswer { removed: id, left: Vec::new() }.encode_to_vec()
            }
            "Inside/Environment" => {
                let asked = read::<i::EnvironmentRequest>(body)?;
                self.acts_before(method, &asked.machine);
                let mut state = self.state();
                for secret in asked.environment.iter().flat_map(|all| &all.files).filter_map(|file| file.secret.as_ref()) {
                    if !state.stores.get(&secret.store).is_some_and(|(_, secrets)| secrets.contains_key(&secret.name)) {
                        return Err(failure(
                            Code::NotFound,
                            "NoSuchSecret",
                            &model::NoSuchSecret { secret: Some(secret.clone()) },
                        ));
                    }
                }
                let placed = &mut state.one(&asked.machine)?.placed;
                placed.inside.get_or_insert_default().environment = asked.environment;
                let placed = placed.encode_to_vec();
                drop(state);
                self.has_changed(&asked.machine);
                placed
            }
            "Inside/Services" => {
                let asked = read::<i::ServicesRequest>(body)?;
                let mut state = self.state();
                let placed = &mut state.one(&asked.machine)?.placed;
                placed.inside.get_or_insert_default().services = asked.services;
                let placed = placed.encode_to_vec();
                drop(state);
                self.has_changed(&asked.machine);
                placed
            }
            _ => self.asked_of_things(method, body)?,
        })
    }

    fn sent(&self, id: &str, to: Phase) -> Result<Vec<u8>, Status> {
        self.state().one(id)?;
        if to == Phase::Hibernated && self.state().sleepless.contains(id) {
            return Err(Status::internal("it does not hold still"));
        }
        self.goes(id, to);
        let wanted = self.state().one(id)?.placed.wanted;
        Ok(cluster::Wanted { machine: id.into(), wanted, gently: None }.encode_to_vec())
    }

    fn captured(&self, asked: &m::CaptureRequest) -> Result<model::Point, Status> {
        let mut state = self.state();
        let One { placed, kernel } = state.one(&asked.machine)?.clone();
        if state.not_copied.contains(&kernel.build_id) {
            return Err(Status::resource_exhausted("the pool has no room for its memory"));
        }
        let (id, disk) = (state.id("pnt"), state.id("dsk"));
        state.disks.insert(disk.clone(), model::Disk { id: disk.clone(), frozen: true, ready: true, ..Default::default() });
        let point = model::Point {
            id: id.clone(),
            of: asked.machine.clone(),
            shape: placed.shape,
            disks: vec![model::PointDisk { name: "boot".into(), disk }],
            ready: true,
            name: name_of(asked.described.as_ref()),
            labels: labels_of(asked.described.as_ref()).into_iter().collect(),
            inside: placed.inside,
            ..Default::default()
        };
        state.points.insert(id, (point.clone(), kernel));
        Ok(point)
    }

    fn created(&self, asked: m::CreateRequest) -> Result<cluster::Placed, Status> {
        let Some(model::start::From::Point(from)) = asked.start.and_then(|start| start.from) else {
            return Err(Status::invalid_argument("only from a point"));
        };
        let mut state = self.state();
        let (point, kernel) = state.points.get(&from.point).cloned().ok_or_else(|| missing(&from.point))?;
        let id = state.id("mch");
        let placed = cluster::Placed {
            id: id.clone(),
            shape: point.shape,
            inside: point.inside,
            name: name_of(asked.described.as_ref()),
            labels: labels_of(asked.described.as_ref()).into_iter().collect(),
            phase: model::Phase::Running.into(),
            wanted: model::Phase::Running.into(),
            on: Some("worker".into()),
            ..Default::default()
        };
        state.machines.insert(id.clone(), One { placed: placed.clone(), kernel });
        state.take_ordered(&id);
        drop(state);
        self.says(What::MachineCreated(c::MachineCreated { machine: id }));
        Ok(placed)
    }

    /// What is asked of all that is no machine.
    fn asked_of_things(&self, method: &str, body: &[u8]) -> Result<Vec<u8>, Status> {
        let mut state = self.state();
        Ok(match method {
            "Point/Ready" | "Point/Get" => {
                let id = read::<p::GetRequest>(body)?.point;
                state.points.get(&id).ok_or_else(|| missing(&id))?.0.encode_to_vec()
            }
            "Point/List" => {
                let matching = read::<p::ListRequest>(body)?.matching;
                let points = state.points.values().map(|(point, _)| point.clone());
                let points = points.filter(|point| matches(matching.as_ref(), &point.name)).collect();
                p::ListAnswer { points }.encode_to_vec()
            }
            "Point/Remove" => {
                let id = read::<p::RemoveRequest>(body)?.point;
                let (point, _) = state.points.remove(&id).ok_or_else(|| missing(&id))?;
                point.disks.iter().for_each(|disk| drop(state.disks.remove(&disk.disk)));
                p::RemoveAnswer { removed: id }.encode_to_vec()
            }
            "Disk/Copy" => {
                let asked = read::<d::CopyRequest>(body)?;
                let id = state.id("dsk");
                let labels = labels_of(asked.described.as_ref()).into_iter().collect();
                let name = name_of(asked.described.as_ref());
                let disk = model::Disk { id: id.clone(), name, labels, ready: true, ..Default::default() };
                state.disks.insert(id, disk.clone());
                disk.encode_to_vec()
            }
            "Disk/Ready" => {
                let id = read::<d::ReadyRequest>(body)?.disk;
                state.disks.get(&id).ok_or_else(|| missing(&id))?.encode_to_vec()
            }
            "Disk/List" => {
                let matching = read::<d::ListRequest>(body)?.matching;
                let disks = state.disks.values().filter(|disk| matches(matching.as_ref(), &disk.name)).cloned().collect();
                d::ListAnswer { disks }.encode_to_vec()
            }
            "Disk/Remove" => {
                let id = read::<d::RemoveRequest>(body)?.disk;
                state.disks.remove(&id).ok_or_else(|| missing(&id))?;
                d::RemoveAnswer { removed: id }.encode_to_vec()
            }
            "Network/List" => {
                let matching = read::<n::ListRequest>(body)?.matching;
                let networks = state.networks.values().filter(|one| matches(matching.as_ref(), &one.name)).cloned().collect();
                n::ListAnswer { networks }.encode_to_vec()
            }
            "Secret/CreateStore" => {
                let described = read::<s::CreateStoreRequest>(body)?.described;
                let id = state.id("sto");
                let labels = labels_of(described.as_ref()).into_iter().collect();
                let store =
                    model::SecretStore { id: id.clone(), name: name_of(described.as_ref()), labels, ..Default::default() };
                state.stores.insert(id, (store.clone(), BTreeMap::new()));
                store.encode_to_vec()
            }
            "Secret/ListStores" => {
                let stores = state.stores.values().map(|(store, _)| store.clone()).collect();
                s::ListStoresAnswer { stores }.encode_to_vec()
            }
            "Secret/GetStore" => {
                let id = read::<s::GetStoreRequest>(body)?.store;
                state.stores.get(&id).ok_or_else(|| missing(&id))?.0.encode_to_vec()
            }
            "Secret/Set" => {
                let asked = read::<s::SetRequest>(body)?;
                let secret = asked.secret.unwrap_or_default();
                let (store, secrets) = state.stores.get_mut(&secret.store).ok_or_else(|| missing(&secret.store))?;
                secrets.insert(secret.name, asked.value);
                store.secrets = secrets.keys().cloned().collect();
                store.encode_to_vec()
            }
            "Secret/List" => {
                let id = read::<s::ListRequest>(body)?.store;
                let (_, secrets) = state.stores.get(&id).ok_or_else(|| missing(&id))?;
                let set = Some(SystemTime::now().into());
                let seen = |name: &String| s::SecretSeen { store: id.clone(), name: name.clone(), set, used_by: Vec::new() };
                s::ListAnswer { secrets: secrets.keys().map(seen).collect() }.encode_to_vec()
            }
            _ => return Err(Status::unimplemented(method)),
        })
    }

    async fn answer(&self, method: &str, frames: Vec<Vec<u8>>) -> Result<Answers, Status> {
        *self.state().calls.entry(method.into()).or_default() += 1;
        let first = frames.first().map(Vec::as_slice).unwrap_or_default();
        let one = match method {
            "Cluster/Leadership" => {
                let leader = cluster::Control { name: "one".into(), at: self.at.to_string(), ..Default::default() };
                let answer = c::LeadershipAnswer { leader: Some(leader) }.encode_to_vec();
                return Ok(Box::pin(tokio_stream::once(Ok(answer)).chain(tokio_stream::pending())));
            }
            "Cluster/Events" => return Ok(self.events_from_now(read::<c::EventsRequest>(first)?.machine)),
            "Inside/Call" => {
                let mut said = Vec::new();
                let mut start = i::CallStart::default();
                for frame in &frames {
                    match read::<i::CallRequest>(frame)?.request {
                        Some(i::call_request::Request::Start(one)) => start = one,
                        Some(i::call_request::Request::Chunk(chunk)) => said.extend(chunk.bytes),
                        None => {}
                    }
                }
                self.called(start, said).await?
            }
            _ => self.asked(method, first)?,
        };
        Ok(Box::pin(tokio_stream::once(Ok(one))))
    }
}

async fn answered(Of(fake): Of<Fake>, request: Request) -> Response {
    /* As in /virtax.control.machine.Machine/Get. */
    let method = request.uri().path().rsplit('.').next().unwrap_or_default().to_owned();
    let body = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap_or_default();
    let (mut left, mut frames) = (&body[..], Vec::new());
    while let Some((head, rest)) = left.split_at_checked(5) {
        let size = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let (frame, rest) = rest.split_at_checked(size).unwrap_or((rest, &[]));
        frames.push(frame.to_vec());
        left = rest;
    }
    let answers = fake.answer(&method, frames).await.unwrap_or_else(|status| Box::pin(tokio_stream::once(Err(status))));
    let body = EncodeBody::new_server(Raw, answers, None, SingleMessageCompressionOverride::default(), None);
    let mut response = Response::new(Body::new(body));
    response.headers_mut().insert("content-type", "application/grpc".parse().expect("it is one"));
    response
}
