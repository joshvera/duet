//! Recorded runs of the real server and client, checked against the model of
//! the turns in `docs/specs/thread_turn_rules.spock`.
//!
//! The server tells each step of a turn as a `tracing` event, with what it
//! remembers after it. Each becomes the step of the model it has to be, with
//! the turn, the holder and every claim's fate. A repeated or refused message
//! is no step, and becomes one that the model rejects if it changes anything.
//! What an adapter does, which is not written yet,
//! is played by a [`Seat`] on the real client connection, and recorded too:
//! the model then says whether an adapter may do that, and sends the same.

mod runs;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock, Mutex},
};

use duet_protocol::thread::turn::{
    Claim, ClaimAnswer, ClaimId, ClaimKind, Holder, SessionId, Turn,
};
use serde::Deserialize;
use serde_json::{Value, json};
use spock_trace::{Matched, Rejected, Trace};
use tokio::sync::watch;
use tracing::field::{Field, Visit};
use tracing_subscriber::{Layer, filter::filter_fn, layer::Context, prelude::*};

use super::*;

const MODEL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/thread_turn_traces.spock"
);

/// The one thing the tests of a process share, since it can have only one
/// subscriber for the server's threads: which run a thread's events go to.
static RUNS: LazyLock<Mutex<HashMap<String, Arc<Mutex<Recorder>>>>> = LazyLock::new(|| {
    let steps = filter_fn(|about| about.target() == "duet::thread::turn");
    tracing_subscriber::registry()
        .with(Steps.with_filter(steps))
        .init();
    Mutex::default()
});

struct Steps;

impl<S: tracing::Subscriber> Layer<S> for Steps {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let run = RUNS.lock().unwrap().get(&fields.0["thread"]).cloned();
        if let Some(run) = run {
            run.lock().unwrap().server_did(&fields);
        }
    }
}

#[derive(Default)]
struct Fields(HashMap<&'static str, String>);

impl Fields {
    fn parsed<T: serde::de::DeserializeOwned>(&self, name: &str) -> T {
        serde_json::from_str(&self.0[name]).unwrap()
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }
}

/// What the server keeps of a turn, as it writes it to its disk.
#[derive(Deserialize)]
struct Kept {
    latest: Option<(MemberId, ClaimId)>,
    ended: bool,
    claims: Vec<Remembered>,
}

#[derive(Deserialize)]
struct Remembered {
    member: MemberId,
    claim: ClaimId,
    fate: Fate,
}

#[derive(Clone, Copy, Deserialize)]
enum Fate {
    Granted { turn: u64 },
    Over,
}

/// How the model calls what made a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Typed,
    Auto,
    Queued,
}

struct Recorder {
    trace: Trace,
    sessions: HashMap<SessionId, &'static str>,
    /// Numbered in the order they were given, as in the model.
    prompts: HashMap<(MemberId, ClaimId), (usize, Kind)>,
    /// What the model's server knows, by the last event.
    state: BTreeMap<&'static str, Value>,
    /// The turn each prompt was granted, also after it was over.
    granted: BTreeMap<usize, u64>,
    closed: BTreeSet<usize>,
    withdrawn: BTreeSet<usize>,
    turn: Turn,
    /// How many messages of each member the server took.
    taken: watch::Sender<HashMap<MemberId, usize>>,
}

impl Recorder {
    fn holder(&self, turn: &Turn) -> Value {
        json!(turn.holder.map(|holder| self.sessions[&holder.session]))
    }

    fn step(&self, action: &str, args: Value, state: Value) {
        self.trace.step(action, args, state);
    }

    /// The model's view of what the server keeps after `message`.
    fn view(
        &mut self,
        kept: &Kept,
        turn: &Turn,
        message: Option<&ClientMessage>,
    ) -> BTreeMap<&'static str, Value> {
        let known: HashMap<usize, Fate> = kept
            .claims
            .iter()
            .map(|one| (self.prompts[&(one.member, one.claim)].0, one.fate))
            .collect();
        for (prompt, fate) in &known {
            match (fate, message) {
                (Fate::Granted { turn }, _) => {
                    self.granted.insert(*prompt, *turn);
                },
                (Fate::Over, Some(ClientMessage::Release { claim, .. }))
                    if self.is(*prompt, claim) =>
                {
                    self.closed.insert(*prompt);
                },
                (Fate::Over, Some(ClientMessage::Withdraw { claim }))
                    if self.is(*prompt, claim) && !self.closed.contains(prompt) =>
                {
                    self.withdrawn.insert(*prompt);
                },
                (Fate::Over, _) => {},
            }
        }
        // Only what the server itself still knows counts.
        let still = |prompt: &&usize| known.contains_key(*prompt);
        let over = |prompt: &&usize| matches!(known.get(*prompt), Some(Fate::Over));
        let granted: Vec<(usize, u64)> = self
            .granted
            .iter()
            .filter(|(prompt, _)| still(prompt))
            .map(|(prompt, turn)| (*prompt, *turn))
            .collect();
        let withdrawn: Vec<&usize> = self.withdrawn.iter().filter(over).collect();
        // Whatever is over and was not withdrawn is finished, by the server's
        // word. If nobody finished it, the model does not agree.
        let closed: BTreeSet<&usize> = known
            .keys()
            .filter(over)
            .filter(|prompt| self.closed.contains(prompt) || !self.withdrawn.contains(prompt))
            .collect();
        let latest = kept.latest.map(|latest| self.prompts[&latest].0);
        BTreeMap::from([
            ("turn", json!(turn.number)),
            ("holder", self.holder(turn)),
            ("latest", json!(latest)),
            // Before the first turn there is none that could go on.
            ("ended", json!(kept.ended || turn.number == 0)),
            ("granted", json!(granted)),
            ("closed", json!(closed)),
            ("withdrawn", json!(withdrawn)),
        ])
    }

    fn is(&self, prompt: usize, claim: &ClaimId) -> bool {
        self.prompts
            .iter()
            .any(|((_, id), (number, _))| id == claim && *number == prompt)
    }

    fn server_did(&mut self, event: &Fields) {
        let turn: Turn = event.parsed("turn");
        match event.0["step"].as_str() {
            "lapsed" => self.lapse(&turn),
            "read" => {
                // No step of the model: a server that starts again, or reads
                // a thread again, has to be where it was.
                let now = self.view(&event.parsed("turns"), &turn, None);
                if now != self.state {
                    self.trace.saw(&now);
                    self.state = now;
                }
            },
            _ => {
                self.lapse(&event.parsed("before"));
                let message: ClientMessage = event.parsed("message");
                let member = MemberId(event.0["member"].parse().unwrap());
                let is_due = self.is_due(member, &message);
                let now = self.view(&event.parsed("turns"), &turn, Some(&message));
                if is_due || now != self.state {
                    let (action, args) = self.name(member, &message);
                    self.step(action, args, json!(now));
                }
                self.state = now;
                self.taken
                    .send_modify(|taken| *taken.entry(member).or_default() += 1);
            },
        }
        self.turn = turn;
    }

    /// Whether the model has a step for `message` even if the server says
    /// that nothing changed: it may not pass over one that is new to it. For
    /// a claim or a stop only its answer tells, which the runs look at.
    fn is_due(&self, member: MemberId, message: &ClientMessage) -> bool {
        let is_over = |claim: &ClaimId| {
            let prompt = &self.prompts[&(member, *claim)].0;
            (self.closed.contains(prompt), prompt)
        };
        match message {
            ClientMessage::Renew { .. } => true,
            ClientMessage::Release { claim, .. } => !is_over(claim).0,
            ClientMessage::Withdraw { claim } => {
                let (closed, prompt) = is_over(claim);
                !closed && !self.withdrawn.contains(prompt) && !self.granted.contains_key(prompt)
            },
            _ => false,
        }
    }

    /// The lease ran out since the last event.
    fn lapse(&mut self, now: &Turn) {
        if now.number == self.turn.number && self.turn.holder.is_some() && now.holder.is_none() {
            self.state.insert("holder", Value::Null);
            self.step("expire", json!([]), json!(self.state));
            self.turn = *now;
        }
    }

    /// The step of the model that takes `message`.
    fn name(&self, member: MemberId, message: &ClientMessage) -> (&'static str, Value) {
        let prompt = |claim: &ClaimId| self.prompts[&(member, *claim)].0;
        match message {
            ClientMessage::Claim(claim) => ("take_claim", json!([self.message(member, claim)])),
            ClientMessage::Withdraw { claim } => {
                ("take_withdraw", json!([{"Withdraw": {"p": prompt(claim)}}]))
            },
            ClientMessage::Release { claim, turn } => (
                "take_release",
                json!([{"Release": {"p": prompt(claim), "t": turn}}]),
            ),
            ClientMessage::Renew { session, turn } => (
                "take_renew",
                json!([{"Renew": {"s": self.sessions[session], "t": turn}}]),
            ),
            ClientMessage::Stop { turn } => ("take_stop", json!([{"Stop": {"t": turn}}])),
            _ => panic!("not about the turn"),
        }
    }

    /// A claim as the model has it, with what went over the wire.
    fn message(&self, member: MemberId, claim: &Claim) -> Value {
        let (prompt, kind) = self.prompts[&(member, claim.claim)];
        json!({"Claim": {
            "p": prompt,
            "s": self.sessions[&claim.session],
            "seen": claim.seen,
            "cont": claim.continues,
            "kind": format!("{kind:?}"),
            "soon": claim.soon,
        }})
    }
}

/// One recorded run.
struct Run {
    recorder: Arc<Mutex<Recorder>>,
    thread: String,
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Ok(mut runs) = RUNS.lock() {
            runs.remove(&self.thread);
        }
    }
}

impl Run {
    fn new(name: &str, thread: ThreadId) -> Self {
        let trace = Trace::for_test(name).unwrap();
        let mut recorder = Recorder {
            trace,
            sessions: HashMap::new(),
            prompts: HashMap::new(),
            state: BTreeMap::new(),
            granted: BTreeMap::new(),
            closed: BTreeSet::new(),
            withdrawn: BTreeSet::new(),
            turn: Turn::default(),
            taken: watch::Sender::default(),
        };
        let nothing = Kept {
            latest: None,
            ended: true,
            claims: Vec::new(),
        };
        recorder.state = recorder.view(&nothing, &Turn::default(), None);
        recorder.trace.init(&recorder.state);
        let recorder = Arc::new(Mutex::new(recorder));
        let thread = thread.to_string();
        RUNS.lock()
            .unwrap()
            .insert(thread.clone(), recorder.clone());
        Self { recorder, thread }
    }

    async fn seat<'a>(
        &self,
        world: &World,
        name: &'static str,
        replica: &'a mut Replica,
    ) -> Seat<'a> {
        let me = Holder {
            member: replica.meta().unwrap().me,
            session: SessionId(super::super::secret::random_id().unwrap()),
        };
        let recorder = self.recorder.clone();
        recorder.lock().unwrap().sessions.insert(me.session, name);
        let session = Session::open(replica, &world.remote(), &world.clock())
            .await
            .unwrap();
        Seat {
            name,
            me,
            session,
            recorder,
            sent: 0,
            unheard: 0,
            prompt: None,
            running: false,
            turn: 0,
            since: 0,
        }
    }

    fn check(&self) -> Result<Matched, Rejected> {
        let trace = self.recorder.lock().unwrap().trace.clone();
        trace.check(MODEL, Some("recorded"))
    }

    /// The run is one of the model's, and `actions` were part of it.
    #[track_caller]
    fn conforms(&self, actions: &[&str]) {
        let matched = self.check().unwrap_or_else(|why| panic!("{why}"));
        for action in actions {
            let name = format!("rules::State::{action}");
            assert!(matched.actions.contains(&name), "no {action} in this run");
        }
    }
}

/// A person and their agent on a real connection, with the least that an
/// adapter has to know. Names the model's steps as it takes them.
struct Seat<'a> {
    name: &'static str,
    me: Holder,
    session: Session<'a>,
    recorder: Arc<Mutex<Recorder>>,
    /// Messages about the turn that it sent.
    sent: usize,
    /// Answers about claims that are still to come.
    unheard: usize,
    /// The prompt its agent was given last, until that is over.
    prompt: Option<Claim>,
    running: bool,
    /// The turn it has, or 0.
    turn: u64,
    /// The newest turn it may work beside.
    since: u64,
}

impl Seat<'_> {
    fn did(&self, action: &str, args: Value, state: Value) {
        self.recorder.lock().unwrap().step(action, args, state);
    }

    async fn step(&mut self) -> Step {
        let step = self.session.step().await.unwrap();
        if matches!(step, Step::Claimed(..)) {
            self.unheard -= 1;
        }
        step
    }

    /// Wait until this client has heard what the server last said.
    async fn hear(&mut self) {
        let now = self.recorder.lock().unwrap().turn;
        while self.session.turn != now {
            self.step().await;
        }
    }

    /// Claim, and wait for the answer to this very message. One to an earlier
    /// message about the same claim can still be unread, and would come first.
    async fn claim(&mut self, claim: Claim) -> ClaimAnswer {
        self.hear_all().await;
        self.sent += 1;
        self.session.claim(claim).await.unwrap()
    }

    async fn hear_all(&mut self) {
        while self.unheard > 0 {
            self.step().await;
        }
    }

    /// The person or the harness gives a prompt, and its hook makes a claim.
    fn submit(&mut self, kind: Kind) -> Claim {
        let soon = kind == Kind::Queued;
        let claim = Claim {
            claim: ClaimId(super::super::secret::random_id().unwrap()),
            session: self.me.session,
            seen: if soon {
                self.since
            } else {
                self.session.turn.number
            },
            continues: self.turn,
            kind: match kind {
                Kind::Typed | Kind::Queued => ClaimKind::Typed,
                Kind::Auto => ClaimKind::Automatic,
            },
            soon,
        };
        let mut recorder = self.recorder.lock().unwrap();
        let number = recorder.prompts.len();
        recorder
            .prompts
            .insert((self.me.member, claim.claim), (number, kind));
        let args = json!([self.name, format!("{kind:?}"), soon]);
        recorder.step("submit", args, json!({}));
        drop(recorder);
        self.prompt = Some(claim);
        claim
    }

    /// Hear that the prompt has the turn, and begin with it if that is not
    /// done yet.
    fn begin(&mut self, turn: u64) {
        let claim = self.prompt.unwrap().claim;
        let prompt = self.recorder.lock().unwrap().prompts[&(self.me.member, claim)].0;
        // The answer the client got is the one the model gives.
        let state = json!({ format!("granted[{prompt}]"): turn });
        self.did("hear_grant", json!([self.name]), state);
        (self.turn, self.since) = (turn, turn);
        if !self.running {
            self.start();
        }
    }

    fn start(&mut self) {
        self.did("start", json!([self.name]), json!({}));
        self.running = true;
    }

    /// A typed prompt that gets the turn at once.
    async fn prompt(&mut self) -> Claim {
        let claim = self.submit(Kind::Typed);
        match self.claim(claim).await {
            ClaimAnswer::Granted { turn } => self.begin(turn),
            other => panic!("{other:?}"),
        }
        claim
    }

    /// The turn moved on before the claim arrived: claim again, having seen
    /// the newer one.
    async fn ask_again(&mut self) -> ClaimAnswer {
        self.hear().await;
        let mut claim = self.prompt.unwrap();
        let args = json!([self
            .recorder
            .lock()
            .unwrap()
            .message(self.me.member, &claim)]);
        self.did("ask_again", args, json!({}));
        claim.seen = self.session.turn.number;
        self.prompt = Some(claim);
        self.claim(claim).await
    }

    /// The hook waits no longer. What it sends may arrive at any time.
    fn go_without(&mut self) -> ClientMessage {
        self.did("go_without", json!([self.name]), json!({}));
        if !self.running {
            self.since = self.session.turn.number;
        }
        self.turn = 0;
        let claim = self.prompt.unwrap().claim;
        ClientMessage::Withdraw { claim }
    }

    /// The agent is done. The release may arrive at any time.
    fn finish(&mut self) -> ClientMessage {
        self.did("finish", json!([self.name]), json!({}));
        self.rest()
    }

    fn rest(&mut self) -> ClientMessage {
        self.running = false;
        ClientMessage::Release {
            claim: self.prompt.take().unwrap().claim,
            turn: std::mem::take(&mut self.turn),
        }
    }

    /// Hear the newest turn, and end this agent's work if that is what the
    /// client makes of it. The model says whether that is right.
    async fn heed(&mut self) -> Option<ClientMessage> {
        self.hear().await;
        if !self.running || !self.session.turn.ends_work_of(self.me, self.since) {
            return None;
        }
        self.did("obey", json!([self.name, false]), json!({}));
        Some(self.rest())
    }

    fn renewal(&mut self) -> ClientMessage {
        self.did("send_renew", json!([self.name]), json!({}));
        ClientMessage::Renew {
            session: self.me.session,
            turn: self.turn,
        }
    }

    /// Send, and wait until the server has taken it.
    async fn send(&mut self, message: ClientMessage) {
        let mut taken = self.recorder.lock().unwrap().taken.subscribe();
        self.session.send(&message).await.unwrap();
        self.sent += 1;
        if let ClientMessage::Claim(_) | ClientMessage::Withdraw { .. } = message {
            self.unheard += 1;
        }
        let (me, sent) = (self.me.member, self.sent);
        let all = taken.wait_for(|taken| taken.get(&me) == Some(&sent));
        let patience = std::time::Duration::from_secs(20);
        tokio::time::timeout(patience, all).await.unwrap().unwrap();
    }

    async fn renew(&mut self, message: ClientMessage) -> bool {
        self.send(message).await;
        loop {
            if let Step::Renewed(_, held) = self.step().await {
                return held;
            }
        }
    }

    /// `duet thread stop`.
    async fn stop(&mut self) -> bool {
        self.did("ask_stop", json!([]), json!({}));
        let turn = self.session.turn.number;
        self.hear_all().await;
        self.sent += 1;
        self.session.stop(turn).await.unwrap()
    }
}
