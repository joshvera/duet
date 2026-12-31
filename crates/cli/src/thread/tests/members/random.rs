//! Runs that nobody thought of: the server, the owner's person and everyone
//! who writes do anything they can, in an order made from a number.

use super::*;

/// Runs for each kind of invite, and steps in one of them.
const RUNS: u64 = 4;
const STEPS: usize = 45;

/// Marsaglia's xorshift. The same number always gives the same run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).unwrap() % sides
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> Option<T> {
        (!from.is_empty()).then(|| from[self.roll(from.len())])
    }
}

impl Run {
    /// What the server can try to show `who` next. A producer's entries come
    /// in order: rule 5 refuses others, and the model leaves that rule out.
    fn offers(&mut self, who: Who) -> Vec<Id> {
        let log = self.log(who);
        // For the client a removal is queued when it is wanted, and for the
        // model when it is signed. Someone who joins in between is late for
        // the one and early for the other: `duties.rs` has that case.
        let wanted = self.owner().held().unwrap();
        let wanted = wanted.is_some_and(|held| !held.remove.is_empty() || !held.cancel.is_empty());
        let is_signed = |(id, _): &(Id, _)| matches!(id, Remove(_) | Cancel(_));
        let waits = who == Owner && wanted && !self.signed.iter().any(is_signed);
        let is_next = |id: Id| match id {
            Join(_) if waits => false,
            Note(by, n) => n == 0 || log.contains(&Note(by, n - 1)),
            // Carol's client also refuses other keys under her own id, which
            // is stricter than the model.
            Join(Mallory) => who != Carol,
            _ => true,
        };
        let signed = self.signed.iter().map(|(id, _)| *id);
        signed
            .filter(|id| !log.contains(id) && is_next(*id))
            .collect()
    }
}

/// One run. What a client refused last, the model has to refuse too.
fn play(seed: u64, model: &'static str) {
    let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut run = Run::new(&format!("members_{model}_{seed}"), model);
    let (mut removed, mut cancelled) = (false, false);
    let mut checked = Vec::new();
    let mut refused = None;
    for _ in 0..STEPS {
        let people: Vec<Who> = run.people.keys().copied().collect();
        let who = dice.pick(&people).unwrap();
        let guest = run.guest(run.people[&Owner].state());
        match dice.roll(20) {
            0 if !removed => {
                removed = true;
                run.remove();
            },
            1 if !removed && !cancelled && guest == "Open" => {
                cancelled = true;
                run.cancel();
            },
            2 if !people.contains(&Carol) => run.join(),
            3 => run.restart(who),
            4 | 5 => {
                run.duties();
            },
            6 | 7 => {
                let log = run.log(Owner);
                let changes = |id: &Id| matches!(id, Change(_) | Remove(_) | Cancel(_));
                let signed = run.signed.iter().map(|(id, _)| *id);
                let waits: Vec<Id> = signed
                    .filter(|id| changes(id) && !log.contains(id))
                    .collect();
                if let Some(id) = waits.last() {
                    run.refuse(*id);
                }
            },
            8..=11 => {
                let theirs = run.guest(run.people[&who].state());
                if who == Carol && theirs == "Gone" {
                    // In her log the invite was cancelled before she joined.
                    assert!(note(run.of(Carol), "text", START).is_err());
                } else {
                    run.write(who, 1);
                }
            },
            12 if who != Owner && !checked.contains(&who) => {
                let is_told = !run.owner().new_removals().unwrap().is_empty();
                if is_told && run.compare(who) {
                    checked.push(who);
                }
            },
            _ => {
                if let Some(id) = dice.pick(&run.offers(who))
                    && !run.show(who, id)
                {
                    refused = Some((run.trace.text(), who, id));
                }
            },
        }
    }
    let matched = run.trace.check(MODEL, Some(model));
    let matched = matched.unwrap_or_else(|why| panic!("run {seed}: {why}"));
    assert_eq!(matched.most, 1);
    if let Some((before, who, id)) = refused {
        run.model_refuses_after(&before, who, id);
    }
}

#[test]
fn any_run_with_carols_invite() {
    (0..RUNS).for_each(|seed| play(seed, "removal"));
}

#[test]
fn any_run_with_a_leaked_link() {
    (0..RUNS).for_each(|seed| play(seed, "leaked_link"));
}
