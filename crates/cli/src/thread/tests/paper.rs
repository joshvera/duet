//! A server that does what the test says: it can hide entries, keep back
//! receipts, and refuse what is good.

use std::path::Path;

use duet_protocol::thread::{
    Hash, MemberId,
    entry::Envelope,
    state::State,
    wire::{Blob, Delivered, InviteRecord, Outcome, Problem, ProblemCode, Receipt},
};

use super::*;
use crate::thread::replica::{Applied, Outgoing};

#[derive(Clone)]
pub(super) struct Paper {
    pub(super) state: State,
    pub(super) log: Vec<Vec<u8>>,
    pub(super) records: Vec<InviteRecord>,
}

impl Paper {
    /// Alice's new thread, with `created` in the log and nobody told.
    pub(super) fn with_alice(dir: &Path) -> (Self, Replica) {
        let thread = crate::thread::replica::new_thread().unwrap();
        let body = CreatedBody {
            label: "parser".into(),
            name: "Alice".into(),
        };
        let mut alice = Replica::create(
            &dir.join(thread.to_string()),
            &"threads.example".parse().unwrap(),
            &body,
            START + 30 * DAY,
            START,
        )
        .unwrap();
        let mut paper = Self {
            state: State::new(thread),
            log: Vec::new(),
            records: Vec::new(),
        };
        paper.sync(&mut alice);
        (paper, alice)
    }

    /// Take one entry as an honest server would.
    pub(super) fn take(&mut self, sent: &Outgoing) -> Receipt {
        let entry = Envelope::parse(&sent.entry.0).unwrap();
        let known = self.log.iter().position(|e| *e == sent.entry.0);
        let outcome = match known {
            Some(at) => Outcome::Duplicate { seq: at as u64 + 1 },
            None => match self.state.apply(&entry) {
                Ok(seq) => {
                    self.log.push(sent.entry.0.clone());
                    let record = sent.record.as_ref();
                    self.records
                        .extend(record.map(|r| InviteRecord::parse(&r.0).unwrap()));
                    Outcome::Stored { seq }
                },
                Err(refusal) => refuse(&refusal.to_string()),
            },
        };
        Receipt {
            entry: entry.hash(),
            outcome,
        }
    }

    /// Take everything that `replica` can send now, and give receipts.
    pub(super) fn collect(&mut self, replica: &mut Replica) -> Vec<Receipt> {
        let sent = replica.outgoing(START).unwrap();
        let receipts: Vec<Receipt> = sent.iter().map(|entry| self.take(entry)).collect();
        replica.receipts(&receipts).unwrap();
        receipts
    }

    /// The log after `after`, as the server gives it out.
    pub(super) fn after(&self, after: u64) -> Vec<Delivered> {
        (1..)
            .zip(&self.log)
            .filter(|(seq, _)| *seq > after)
            .map(|(seq, entry)| Delivered {
                seq,
                entry: Blob(entry.clone()),
                at: START,
                late: false,
            })
            .collect()
    }

    pub(super) fn show(&self, replica: &mut Replica) -> Applied {
        replica.apply(&self.after(replica.state().seq())).unwrap()
    }

    /// Everything a connection does, until nothing is left to do.
    pub(super) fn sync(&mut self, replica: &mut Replica) {
        for _ in 0..200 {
            self.show(replica);
            replica.owner_duties(START).unwrap();
            replica.seal(&|| START).unwrap();
            if self.collect(replica).is_empty() {
                return;
            }
        }
        panic!("the client goes on sending what is refused");
    }

    pub(super) fn join(&self, dir: &Path, link: &Link) -> Replica {
        let headers: Vec<Blob> = self
            .log
            .iter()
            .map(|entry| Blob(Envelope::parse(entry).unwrap().bytes_without_body()))
            .collect();
        let dir = dir.join(link.thread.to_string());
        Replica::join(&dir, link, &headers, START).unwrap()
    }

    /// Give a member who has joined their key.
    pub(super) fn hand_over(&mut self, replica: &mut Replica) {
        self.sync(replica);
        let me = replica.meta().unwrap().me;
        let record = self.records.iter().find(|r| r.member == me).unwrap();
        replica.open_record(record).unwrap();
    }

    /// Bob, joined with an invite from Alice, and everyone up to date.
    pub(super) fn with_bob(&mut self, alice: &mut Replica, dir: &Path) -> Replica {
        let (_, link, _) = alice.invite_member("Bob", START).unwrap();
        self.sync(alice);
        let mut bob = self.join(dir, &link);
        self.hand_over(&mut bob);
        self.sync(alice);
        self.sync(&mut bob);
        bob
    }

    pub(super) fn has(&self, id: MemberId) -> bool {
        self.state.signing_key(id).is_some()
    }
}

pub(super) fn refuse(why: &str) -> Outcome {
    Outcome::Refused {
        problem: Problem {
            code: ProblemCode::Invalid,
            message: why.into(),
            retry_after: None,
        },
    }
}

pub(super) fn hash_of(sent: &Outgoing) -> Hash {
    Envelope::parse(&sent.entry.0).unwrap().hash()
}
