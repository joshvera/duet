//! Members' machines and a real thread server on loopback, with one clock
//! that the test moves.

mod body;
mod conform;
mod duties;
mod end;
mod entries;
mod erase;
mod forge;
mod fork;
mod joining;
mod late;
mod life;
mod log;
mod members;
mod paper;
mod retry;
mod script;
mod server;
mod stall;
pub(super) mod tls;
mod turns;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use duet_protocol::thread::{
    MemberId, ThreadId,
    address::ServerName,
    body::CreatedBody,
    entry::Envelope,
    public::Public,
    state::State,
    wire::{Blob, ClientMessage, InviteRecord, Outcome, Receipt, ServerMessage},
};
use duet_relay::thread::{Clock, Config, Limits, Server};
use secrecy::SecretString;

use self::forge::Forge;
use super::{
    crypto::Invite,
    flows,
    home::Home,
    link::Link,
    remote::{Remote, Socket},
    replica::{Event, Recorded, Replica, Shown, Unlogged},
    secret::Secret,
    secrets::CleanBody,
    sync::{Session, Step},
};

pub(super) const START: u64 = 1_800_000_000;
pub(super) const DAY: u64 = 86_400;

/// A directory that goes away with the test.
pub(super) struct Dir(pub(super) PathBuf);

impl Dir {
    pub(super) fn new() -> Self {
        let id = hex::encode(super::secret::random_id().unwrap());
        let dir = std::env::temp_dir().join(format!("duet-thread-test-{id}"));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct World {
    pub(super) dir: Dir,
    pub(super) now: Arc<AtomicU64>,
    pub(super) name: ServerName,
    /// Where it listens, whatever it is called.
    address: std::net::SocketAddr,
    pub(super) token: SecretString,
    config: Config,
    serving: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl World {
    pub(super) async fn new() -> Self {
        Self::with(Limits {
            requests_per_minute: 100_000,
            ..Limits::default()
        })
        .await
    }

    pub(super) async fn with(limits: Limits) -> Self {
        Self::called(None, limits).await
    }

    /// A server that people dial by `name`, or by its address if by none.
    async fn called(name: Option<ServerName>, limits: Limits) -> Self {
        let dir = Dir::new();
        let now = Arc::new(AtomicU64::new(START));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let name = name.unwrap_or_else(|| address.to_string().parse().unwrap());
        let config = Config {
            names: vec![name.clone()],
            client_ip_header: None,
            limits,
            clock: clock(&now),
        };
        let (server, token) = Server::open(&dir.0.join("server"), config.clone()).unwrap();
        let token = std::fs::read_to_string(token.unwrap()).unwrap();
        Self {
            dir,
            now,
            name,
            address,
            token: token.trim().to_owned().into(),
            config,
            serving: tokio::spawn(server.serve(listener)),
        }
    }

    /// Stop the server, and start it again on the same disk and address.
    async fn restart(&mut self) {
        self.serve("server").await;
    }

    /// Stop the server, and go on at the same address with the disk that is
    /// called `disk`: a copy of an earlier one is a second history.
    async fn serve(&mut self, disk: &str) {
        self.serving.abort();
        let _ = (&mut self.serving).await;
        let (server, _) = Server::open(&self.dir.0.join(disk), self.config.clone()).unwrap();
        let listener = tokio::net::TcpListener::bind(self.address).await.unwrap();
        self.serving = tokio::spawn(server.serve(listener));
    }

    /// Copy the server's disk as it is now, while the server does not run.
    async fn copy_disk(&mut self, to: &str) {
        self.serving.abort();
        let _ = (&mut self.serving).await;
        let to = self.dir.0.join(to);
        std::fs::create_dir(&to).unwrap();
        for file in std::fs::read_dir(self.dir.0.join("server")).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
        }
        self.serving = tokio::spawn(async { Ok(()) });
        self.serve("server").await;
    }

    pub(super) fn clock(&self) -> Clock {
        clock(&self.now)
    }

    pub(super) fn time(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }

    pub(super) fn wait(&self, secs: u64) {
        self.now.fetch_add(secs, Ordering::Relaxed);
    }

    pub(super) fn home(&self, who: &str) -> Home {
        Home::at(self.dir.0.join(who))
    }

    pub(super) fn remote(&self) -> Remote {
        Remote::new(self.name.clone())
    }

    /// Alice's new thread.
    pub(super) async fn create(&self) -> Replica {
        let body = CreatedBody {
            label: "parser".into(),
            name: "Alice".into(),
        };
        flows::create(
            &self.home("alice"),
            &self.name,
            &self.token,
            &body,
            30 * DAY,
            &self.clock(),
        )
        .await
        .unwrap()
    }

    pub(super) async fn invite(&self, owner: &mut Replica, name: &str) -> Link {
        let remote = self.remote();
        let mut session = Session::open(owner, &remote, &self.clock()).await.unwrap();
        let (_, link) = session.invite(name, self.time()).await.unwrap();
        session.close().await;
        link
    }

    pub(super) async fn join(&self, who: &str, link: &Link) -> anyhow::Result<Replica> {
        flows::join(&self.home(who), link, &self.clock()).await
    }

    /// Alice's thread with Bob in it, both up to date.
    pub(super) async fn pair(&self) -> (Replica, Replica) {
        let mut alice = self.create().await;
        let link = self.invite(&mut alice, "Bob").await;
        let mut bob = self.join("bob", &link).await.unwrap();
        self.sync(&mut alice).await.unwrap();
        self.sync(&mut bob).await.unwrap();
        (alice, bob)
    }

    /// A record that fits the invite of `member`, as far as a server can see.
    fn record(&self, forge: &Forge, member: MemberId) -> InviteRecord {
        Invite::new(forge.thread(), Secret::random().unwrap())
            .record(member, self.time() + DAY, forge.key())
            .unwrap()
    }

    /// Give the server a whole log, each entry from its own author, and
    /// leave everyone who is keyed connected, in the order of their ids.
    async fn upload(&self, forge: &Forge) -> Vec<Socket> {
        let remote = self.remote();
        let thread = forge.thread();
        let mut state = State::new(thread);
        let mut sockets: Vec<Socket> = Vec::new();
        for bytes in &forge.log {
            let entry = Envelope::parse(bytes).unwrap();
            let blob = Blob(bytes.clone());
            let receipt = match &entry.header.public {
                Public::Created { .. } => remote.create(&self.token, blob).await.unwrap(),
                Public::MemberKey { .. } => {
                    let id = entry.header.id.member;
                    let (_, secret) = forge.invites.iter().find(|i| i.0 == id).unwrap();
                    let token = Invite::new(thread, secret.clone()).admission_token();
                    let token = hex::encode(token.unwrap().expose()).into();
                    remote.join(thread, &token, blob).await.unwrap()
                },
                public => {
                    let message = match public {
                        Public::MemberAdded { member, .. } => {
                            let (_, secret) =
                                forge.invites.iter().find(|i| i.0 == *member).unwrap();
                            let key = &forge.keys[entry.header.key as usize - 1];
                            let record = Invite::new(thread, secret.clone())
                                .record(*member, self.time() + DAY, key)
                                .unwrap();
                            ClientMessage::Invite {
                                entry: blob,
                                record: Blob(record.encode()),
                            }
                        },
                        _ => ClientMessage::Append {
                            entries: vec![blob],
                        },
                    };
                    let author = usize::from(entry.header.id.member.0) - 1;
                    append(&mut sockets[author], &message).await.remove(0)
                },
            };
            assert!(
                matches!(receipt.outcome, Outcome::Stored { .. }),
                "{receipt:?}"
            );
            state.apply(&entry).unwrap();
            if let Public::Created { .. } | Public::MemberKey { .. } = &entry.header.public {
                let id = entry.header.id.member;
                let signing = forge.signing(id);
                let token = remote.access(thread, id, signing).await.unwrap();
                let (seq, log) = (state.seq(), state.head());
                let socket = remote.connect(thread, &token, seq, log).await.unwrap();
                sockets.push(socket);
            }
        }
        sockets
    }

    /// Connect as `member`, who has the log of `forge` up to `seq`.
    async fn connect_at(&self, forge: &Forge, member: MemberId, seq: u64) -> Socket {
        let (remote, thread) = (self.remote(), forge.thread());
        let signing = forge.signing(member);
        let token = remote.access(thread, member, signing).await.unwrap();
        let log = forge.state.log_hash(seq).unwrap();
        remote.connect(thread, &token, seq, log).await.unwrap()
    }

    pub(super) async fn sync(&self, replica: &mut Replica) -> anyhow::Result<()> {
        let mut session = Session::open(replica, &self.remote(), &self.clock()).await?;
        session.settle().await?;
        session.catch_up().await?;
        session.close().await;
        Ok(())
    }
}

/// Give up what waits, as the person who is told what that is.
fn give_up(owner: &mut Replica) -> Unlogged {
    let waiting = owner.unlogged().unwrap().unwrap();
    owner.give_up(&waiting).unwrap();
    waiting
}

/// Send, and wait for the receipts.
pub(super) async fn append(socket: &mut Socket, message: &ClientMessage) -> Vec<Receipt> {
    socket.send(message).await.unwrap();
    loop {
        if let ServerMessage::Receipts { receipts, .. } = socket.receive().await.unwrap() {
            return receipts;
        }
    }
}

fn clock(now: &Arc<AtomicU64>) -> Clock {
    let now = now.clone();
    Clock::from_fn(move || now.load(Ordering::Relaxed))
}

pub(super) fn note(replica: &mut Replica, text: &str, now: u64) -> anyhow::Result<Recorded> {
    let body = serde_json::json!({"kind": "note", "text": text}).to_string();
    replica.record(
        &Event {
            source: "script".into(),
            n: None,
            turn: 0,
            body: CleanBody::unchecked(&body),
        },
        now,
    )
}

/// The notes in a copy, in order.
pub(super) fn notes(replica: &Replica) -> Vec<String> {
    use duet_protocol::thread::body::Content;
    let text = |shown: &Shown| match shown.content()? {
        Content::Note { text, .. } => Some(text),
        _ => None,
    };
    let entries = replica.entries(0, 100_000).unwrap();
    entries.iter().filter_map(text).collect()
}
