//! Recorded runs of real clients, checked against the model of joining and
//! removal in `docs/specs/thread_members.spock`.
//!
//! There the server is the attacker, so it is no code of ours that could be
//! recorded. Here a [`Run`] plays it: it keeps everything that anyone signed,
//! and shows each person any of it, in any order, or never. Everyone else is a
//! real copy on disk. What each step did is read from that copy and from the
//! signed bytes: which key a note opens with, whom a new key was wrapped for
//! and what it leads back to. So a client that says one thing and does another
//! does not conform.

mod random;
mod runs;

use std::collections::{BTreeMap, BTreeSet};

use duet_protocol::thread::{
    MemberId,
    entry::Envelope,
    public::{KeyChange, Public},
    state::{Member, State},
    wire::{Blob, Delivered},
};
use serde_json::{Value, json};
use spock_trace::{Matched, Trace};

use self::{Id::*, Who::*};
use super::{
    paper::{Paper, refuse},
    *,
};
use crate::thread::{
    crypto::{MemberKeys, ThreadKey},
    show,
};

const MODEL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/specs/thread_member_traces.spock"
);

const MALLORY: MemberId = MemberId(3);
/// Whoever uses the open invite.
const GUEST: MemberId = MemberId(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Who {
    Owner,
    Bob,
    Carol,
    Mallory,
}

/// An entry, as the model calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Id {
    /// Only as the key that everyone starts with.
    Created,
    Change(usize),
    Remove(usize),
    Cancel(usize),
    Join(Who),
    Note(Who, usize),
}

impl Who {
    fn json(self) -> Value {
        json!(format!("{self:?}"))
    }
}

impl Id {
    fn json(self) -> Value {
        match self {
            Created => json!("Created"),
            Change(n) => json!({ "Change": n }),
            Remove(n) => json!({ "Remove": n }),
            Cancel(n) => json!({ "Cancel": n }),
            Join(who) => json!({ "Join": who.json() }),
            Note(by, n) => json!({"Note": {"by": by.json(), "n": n}}),
        }
    }

    /// Where the model keeps it.
    fn place(self) -> String {
        match self {
            Note(by, n) => format!("signed[Note {{ by: {by:?}, n: {n} }}]"),
            other => format!("signed[{other:?}]"),
        }
    }
}

fn list(ids: impl IntoIterator<Item = Id>) -> Value {
    ids.into_iter().map(Id::json).collect()
}

/// One run, from the moment that Mallory has joined and an invite is open.
struct Run {
    dir: Dir,
    trace: Trace,
    model: &'static str,
    /// The log up to there, which everyone has.
    base: Paper,
    /// The open invite.
    link: Link,
    people: BTreeMap<Who, Replica>,
    /// Mallory's keys as the member who is removed.
    mallory: MemberKeys,
    /// The keys of those who use the invite.
    guests: Vec<(Who, MemberKeys)>,
    /// Everything that was signed since, which is all the server has.
    signed: Vec<(Id, Vec<u8>)>,
    /// Every thread key since, by the entry that brought it first, and every
    /// key that it leads to.
    keys: Vec<(Id, ThreadKey, BTreeSet<Id>)>,
}

impl Run {
    fn new(name: &str, model: &'static str) -> Self {
        let dir = Dir::new();
        let (mut base, mut alice) = Paper::with_alice(&dir.0.join("alice"));
        let mut bob = base.with_bob(&mut alice, &dir.0.join("bob"));
        let mut invite = |name| {
            let (_, link, _) = alice.invite_member(name, START).unwrap();
            base.sync(&mut alice);
            link
        };
        let (mallorys, link) = (invite("Mallory"), invite("Carol"));
        let mut mallory = base.join(&dir.0.join("mallory"), &mallorys);
        base.hand_over(&mut mallory);
        base.show(&mut alice);
        base.show(&mut bob);
        let first = alice.state().current_key().unwrap().number;
        let mut run = Self {
            trace: Trace::for_test(name).unwrap(),
            model,
            link,
            mallory: mallory.my_keys().unwrap(),
            guests: Vec::new(),
            signed: Vec::new(),
            keys: vec![(Created, alice.key(first).unwrap(), [Created].into())],
            people: [(Owner, alice), (Bob, bob)].into(),
            base,
            dir,
        };
        let views = [Owner, Bob].map(|who| (format!("views[{who:?}]"), run.view(who)));
        run.trace.init(BTreeMap::from(views));
        // What Mallory signs before anything else happens: it fits every
        // history. The model has it from the start.
        note(&mut mallory, "from Mallory", START).unwrap();
        mallory.seal(&|| START).unwrap();
        let sent = mallory.outgoing(START).unwrap().remove(0);
        run.signed.push((Note(Mallory, 0), sent.entry.0));
        if model == "leaked_link" {
            let mut guest = run.base.join(&run.dir.0.join("guest"), &run.link);
            let sent = guest.outgoing(START).unwrap().remove(0);
            run.signed.push((Join(Mallory), sent.entry.0));
            run.guests.push((Mallory, guest.my_keys().unwrap()));
        }
        run
    }

    fn owner(&mut self) -> &mut Replica {
        self.of(Owner)
    }

    fn of(&mut self, who: Who) -> &mut Replica {
        self.people.get_mut(&who).unwrap()
    }

    fn step(&self, action: &str, args: Value, place: String, state: Value) {
        self.trace
            .step(action, args, BTreeMap::from([(place, state)]));
    }

    fn bytes(&self, id: Id) -> &[u8] {
        let found = self.signed.iter().find(|(known, _)| *known == id);
        &found.unwrap_or_else(|| panic!("nobody signed {id:?}")).1
    }

    /// The first entry that brought this key.
    fn id_of(&self, key: &ThreadKey) -> Option<Id> {
        let same = |known: &ThreadKey| known.secret.expose() == key.secret.expose();
        let found = self.keys.iter().find(|(_, known, _)| same(known));
        found.map(|(id, ..)| *id)
    }

    // --- What a copy shows

    /// The entries that `who` has on disk since the start.
    fn log(&self, who: Who) -> Vec<Id> {
        let entries = self.people[&who].entries(self.base.state.seq(), 1_000);
        let signed = |hash| {
            let is_it =
                |(_, bytes): &&(Id, Vec<u8>)| Envelope::parse(bytes).unwrap().hash() == hash;
            self.signed.iter().find(is_it).unwrap().0
        };
        let entries = entries.unwrap();
        entries.iter().map(|one| signed(one.entry.hash())).collect()
    }

    fn guest(&self, state: &State) -> Value {
        match state.member(GUEST) {
            Some(Member::Invited { .. }) => json!("Open"),
            Some(Member::Keyed { ecdh, .. }) => {
                let theirs = |(_, keys): &&(Who, MemberKeys)| keys.ecdh_point().unwrap() == *ecdh;
                let (who, _) = self.guests.iter().find(theirs).unwrap();
                json!({"In": who.json()})
            },
            Some(Member::Removed) | None => json!("Gone"),
        }
    }

    /// What `who` has on disk, as the model's view of the log.
    fn view(&self, who: Who) -> Value {
        let replica = &self.people[&who];
        let state = replica.state();
        let first = self.base.state.current_key().unwrap().number;
        let number = state.current_key().unwrap().number;
        let mut view = json!({
            "log": list(self.log(who)),
            "mallory": state.signing_key(MALLORY).is_some(),
            "guest": self.guest(state),
            "num": number - first + 1,
            "owed": state.key_is_older_than_a_join(),
        });
        // Someone who joins may have to wait for the current key.
        if let Some(key) = replica.key(number) {
            let here = (first..=number).map(|number| self.id_of(&replica.key(number).unwrap()));
            view["opens"] = list(here.map(Option::unwrap).collect::<BTreeSet<Id>>());
            view["key"] = self.id_of(&key).unwrap().json();
        }
        view
    }

    // --- What a client signs

    /// Everything that `who` signed and the server does not have yet, each as
    /// the step that signed it.
    fn collect(&mut self, who: Who) -> Vec<Id> {
        let sent = self.of(who).outgoing(START).unwrap();
        let mut new = Vec::new();
        for bytes in sent.into_iter().map(|sent| sent.entry.0) {
            if self.signed.iter().any(|(_, known)| *known == bytes) {
                continue;
            }
            let entry = Envelope::parse(&bytes).unwrap();
            let id = self.name(who, &entry.header.public);
            let state = self.signed_as(who, &entry, id);
            let (action, args) = match id {
                Change(n) => ("sign_change", json!([n])),
                Remove(n) => ("sign_removal", json!([n])),
                Cancel(n) => ("sign_cancel", json!([n])),
                Join(_) => ("join", json!([])),
                Note(by, n) => ("seal", json!([by.json(), n])),
                Created => panic!("a second thread"),
            };
            self.step(action, args, id.place(), state);
            self.signed.push((id, bytes));
            new.push(id);
        }
        new
    }

    fn name(&self, who: Who, public: &Public) -> Id {
        let next =
            |same: &dyn Fn(Id) -> bool| self.signed.iter().filter(|(id, _)| same(*id)).count();
        match public {
            Public::Content => Note(who, next(&|id| matches!(id, Note(by, _) if by == who))),
            Public::KeyChanged(_) => Change(next(&|id| matches!(id, Change(_)))),
            // A cancellation that is tried again removes whoever used the invite.
            Public::MemberRemoved { removed, .. } if !removed.contains(&MALLORY) => {
                Cancel(next(&|id| matches!(id, Cancel(_))))
            },
            Public::MemberRemoved { .. } => Remove(next(&|id| matches!(id, Remove(_)))),
            Public::MemberKey { .. } => Join(who),
            other => panic!("the model has no {other:?}"),
        }
    }

    /// What `entry` really says and does, as the model keeps it.
    fn signed_as(&mut self, who: Who, entry: &Envelope, id: Id) -> Value {
        let header = &entry.header;
        let state = self.people[&who].state();
        // One that joins has only what the server gave out for that.
        let mut log = match id {
            Join(_) => Vec::new(),
            _ => self.log(who),
        };
        let base = self.base.state.seq();
        if !matches!(id, Join(_)) {
            assert_eq!(state.log_hash(header.seen_seq), Some(header.seen_log));
        }
        log.truncate(usize::try_from(header.seen_seq - base).unwrap());
        let mut signed = json!({"by": who.json(), "seen": list(log)});
        if let Join(_) = id {
            return signed;
        }
        let first = self.base.state.current_key().unwrap().number;
        signed["num"] = json!(header.key - first + 1);
        match &header.public {
            Public::KeyChanged(change) => self.change(id, header.key, change, &mut signed),
            Public::MemberRemoved {
                cancelled,
                removed,
                change,
            } => {
                signed["drops_mallory"] = json!(removed.contains(&MALLORY));
                signed["drops_guest"] = json!(removed.contains(&GUEST));
                signed["cancels"] = json!(cancelled.contains(&GUEST));
                self.change(id, header.key, change, &mut signed);
            },
            _ => {
                let opens = |(_, key, _): &&(Id, ThreadKey, _)| key.open_body(entry).is_some();
                let (key, ..) = self.keys.iter().find(opens).unwrap();
                signed["key"] = key.json();
            },
        }
        signed
    }

    /// Who can open a new key, and what it leads back to.
    fn change(&mut self, id: Id, old: u32, change: &KeyChange, signed: &mut Value) {
        let thread = self.base.state.thread();
        let opened = |keys: &MemberKeys, as_member| {
            let key = keys.unwrap_key(thread, as_member, old + 1, change).ok()?;
            (key.commitment(thread).unwrap() == change.commitment).then_some(key)
        };
        let owners = self.people[&Owner].my_keys().unwrap();
        let key = opened(&owners, MemberId::OWNER).unwrap();
        let bobs = self.people[&Bob].my_keys().unwrap();
        assert!(opened(&bobs, MemberId(2)).is_some(), "Bob stays");
        signed["to_mallory"] = json!(opened(&self.mallory, MALLORY).is_some());
        let guest = self.guests.iter();
        let guest = guest.filter(|(_, keys)| opened(keys, GUEST).is_some());
        let guest_is_in = matches!(
            self.people[&Owner].state().member(GUEST),
            Some(Member::Keyed { .. })
        );
        signed["found_guest"] = json!(guest_is_in);
        signed["to_guest"] = json!(guest.map(|(who, _)| who.json()).next());
        let mut leads: BTreeSet<Id> = key
            .previous(thread, change)
            .ok()
            .and_then(|previous| self.id_of(&previous))
            .and_then(|previous| self.keys.iter().find(|(id, ..)| *id == previous))
            .map(|(.., leads)| leads.clone())
            .unwrap_or_default();
        let known = self.id_of(&key).unwrap_or(id);
        leads.insert(known);
        signed["key"] = known.json();
        signed["opens"] = list(leads.iter().copied());
        if known == id {
            self.keys.push((id, key, leads));
        }
    }

    // --- What people do. The model has no step for a wish that waits for an
    // earlier key change: there a removal is queued when it is signed.

    /// The owner's person removes Mallory, and the machine signs what it can.
    fn remove(&mut self) -> Vec<Id> {
        self.owner().remove(MALLORY, START).unwrap();
        self.collect(Owner)
    }

    /// ... or cancels the open invite.
    fn cancel(&mut self) -> Vec<Id> {
        self.owner().remove(GUEST, START).unwrap();
        self.collect(Owner)
    }

    /// What the owner's machine does by itself at each sync.
    fn duties(&mut self) -> Vec<Id> {
        self.owner().owner_duties(START).unwrap();
        self.collect(Owner)
    }

    /// `who` writes this many notes. Returns the ones that were sealed.
    fn write(&mut self, who: Who, count: usize) -> Vec<Id> {
        for _ in 0..count {
            note(self.of(who), "text", START).unwrap();
        }
        self.seal(who)
    }

    /// Seal what waits, as far as the client does that now.
    fn seal(&mut self, who: Who) -> Vec<Id> {
        self.of(who).seal(&|| START).unwrap();
        self.collect(who)
    }

    /// Carol uses her invite, and is given the log up to its start.
    fn join(&mut self) {
        let mut carol = self.base.join(&self.dir.0.join("carol"), &self.link);
        self.guests.push((Carol, carol.my_keys().unwrap()));
        self.base.show(&mut carol);
        self.people.insert(Carol, carol);
        assert_eq!(self.collect(Carol), [Join(Carol)]);
    }

    /// The person reads the owner's notice of the removal, and compares.
    fn compare(&mut self, who: Who) -> bool {
        let owner = &mut self.people.get_mut(&Owner).unwrap();
        let removal = owner.new_removals().unwrap()[0];
        let told = show::removal(owner, removal).unwrap();
        let (_, rest) = told.split_once("--at ").unwrap();
        let (seq, _) = rest.split_once('\n').unwrap();
        let is_hash = |line: &&str| line.trim().len() == 64;
        let hash = told.lines().find(is_hash).unwrap().trim();
        let theirs = self.of(who).state().log_hash(seq.parse().unwrap());
        let same = theirs.is_some_and(|theirs| theirs.to_string() == hash);
        if same {
            self.trace.step("compare", json!([who.json()]), json!({}));
        }
        same
    }

    // --- What the server does

    /// Show `who` an entry as the next one of their log. Returns whether
    /// their client took it in.
    fn show(&mut self, who: Who, id: Id) -> bool {
        let entry = Blob(self.bytes(id).to_vec());
        let replica = self.of(who);
        let seq = replica.state().seq() + 1;
        let applied = replica
            .apply(&[Delivered {
                seq,
                entry,
                at: START,
                late: false,
            }])
            .unwrap();
        if applied.halted.is_some() {
            // It stops there for good. What comes next is for the same person
            // in another run, that was the same up to here.
            replica.unhalt().unwrap();
            assert_eq!(replica.state().seq(), seq - 1);
            return false;
        }
        if (who, id) == (Carol, Join(Carol)) {
            let record = self.base.records.iter().find(|r| r.member == GUEST);
            let record = record.unwrap().clone();
            self.of(who).open_record(&record).unwrap();
        }
        let args = json!([who.json(), id.json()]);
        self.step("show", args, format!("views[{who:?}]"), self.view(who));
        true
    }

    /// `who` does not take this in, and the model says the same: a client may
    /// be no stricter than the format either.
    #[track_caller]
    fn refuses(&mut self, who: Who, id: Id) {
        assert!(!self.show(who, id), "{who:?} took in {id:?}");
        self.model_refuses(who, id);
    }

    #[track_caller]
    fn model_refuses(&self, who: Who, id: Id) {
        self.model_refuses_after(&self.trace.text(), who, id);
    }

    #[track_caller]
    fn model_refuses_after(&self, before: &str, who: Who, id: Id) {
        let shown = json!({"action": "show", "args": [who.json(), id.json()]});
        let text = format!("{}\n{shown}\n", before.trim_end());
        let refused = spock_trace::check_str(MODEL, Some(self.model), &text);
        let why = refused.err().unwrap().to_string();
        // For that step, and not for one before it.
        let line = format!("matches line {} of", text.lines().count());
        assert!(why.contains(&line), "{why}");
    }

    /// Stop the client, and start it again on the same disk.
    fn restart(&mut self, who: Who) {
        let replica = self.people.remove(&who).unwrap();
        let (dir, thread) = (replica.dir(), replica.thread());
        drop(replica);
        let replica = Replica::open(&dir, thread).unwrap();
        self.people.insert(who, replica);
    }

    /// Say that an entry of the owner's was refused, and keep it.
    fn refuse(&mut self, id: Id) {
        let entry = Envelope::parse(self.bytes(id)).unwrap().hash();
        let outcome = refuse("no");
        self.owner()
            .receipts(&[Receipt { entry, outcome }])
            .unwrap();
    }

    /// The run is one of the model's, and `actions` were part of it.
    #[track_caller]
    fn conforms(&self, actions: &[&str]) -> Matched {
        let matched = self.trace.check(MODEL, Some(self.model));
        let matched = matched.unwrap_or_else(|why| panic!("{why}"));
        for action in actions {
            let name = format!("rules::State::{action}");
            assert!(matched.actions.contains(&name), "no {action} in this run");
        }
        assert_eq!(matched.most, 1, "every line says exactly where it is");
        matched
    }
}
