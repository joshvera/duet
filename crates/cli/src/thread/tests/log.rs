//! A server that shows a wrong log: forged, missing, reordered or older.

use duet_protocol::thread::{MemberId, wire::Delivered};

use super::{paper::Paper, *};
use crate::thread::replica::Halt;

fn thread(dir: &Dir) -> (Paper, Replica, Replica) {
    let (mut paper, mut alice) = Paper::with_alice(&dir.0.join("alice"));
    let bob = paper.with_bob(&mut alice, &dir.0.join("bob"));
    for text in ["one", "two", "three"] {
        note(&mut alice, text, START).unwrap();
    }
    paper.sync(&mut alice);
    (paper, alice, bob)
}

/// The next three entries for Bob.
fn next(paper: &Paper, bob: &Replica) -> Vec<Delivered> {
    let entries = paper.after(bob.state().seq());
    assert_eq!(entries.len(), 3);
    entries
}

#[test]
fn a_missing_entry_is_noticed_and_not_skipped() {
    let dir = Dir::new();
    let (paper, _, mut bob) = thread(&dir);
    let entries = next(&paper, &bob);
    let before = bob.state().seq();
    let gap = [entries[0].clone(), entries[2].clone()];
    assert!(bob.apply(&gap).is_err());
    assert_eq!(bob.state().seq(), before, "read again from the disk");
    // Renumbered, so that there is no gap to see.
    let mut hidden = gap.to_vec();
    hidden[1].seq -= 1;
    let applied = bob.apply(&hidden).unwrap();
    assert!(matches!(applied.halted, Some(Halt::Invalid { .. })));
}

#[test]
fn entries_in_another_order_stop_the_log() {
    let dir = Dir::new();
    let (paper, _, mut bob) = thread(&dir);
    let mut entries = next(&paper, &bob);
    entries.swap(0, 1);
    (entries[0].seq, entries[1].seq) = (entries[1].seq, entries[0].seq);
    let applied = bob.apply(&entries).unwrap();
    let Some(halt @ Halt::Invalid { .. }) = applied.halted else {
        panic!("{applied:?}");
    };
    assert!(halt.to_string().contains("dishonest or damaged"));
    // For good: it survives a restart, and nothing more is taken or sent.
    let (path, id) = (bob.dir(), bob.thread());
    drop(bob);
    let mut bob = Replica::open(&path, id).unwrap();
    assert!(bob.apply(&next(&paper, &bob)).unwrap().halted.is_some());
    assert!(note(&mut bob, "x", START).is_err());
    assert!(bob.outgoing(START).unwrap().is_empty());
}

#[test]
fn a_changed_header_or_signature_stops_the_log() {
    let dir = Dir::new();
    let (paper, _, bob) = thread(&dir);
    let (path, id) = (bob.dir(), bob.thread());
    let entries = next(&paper, &bob);
    drop(bob);
    // In `prev`, and in the signature of an entry without a public part.
    for at in [50, 170] {
        let mut bob = Replica::open(&path, id).unwrap();
        let mut forged = entries[0].clone();
        forged.entry.0[at] ^= 1;
        let applied = bob.apply(&[forged]).unwrap();
        assert!(matches!(applied.halted, Some(Halt::Invalid { .. })), "{at}");
        bob.unhalt().unwrap();
    }
}

#[test]
fn another_history_and_a_server_that_is_behind_are_told_apart() {
    let dir = Dir::new();
    let (paper, _, mut bob) = thread(&dir);
    paper.show(&mut bob);
    let (seq, head) = (bob.state().seq(), bob.state().head());
    let earlier = bob.state().log_hash(seq - 1).unwrap();
    assert_eq!(bob.compare(seq, head, seq).unwrap(), None);
    assert_eq!(bob.compare(seq + 5, head, seq).unwrap(), None);
    let behind = bob.compare(seq - 1, earlier, seq).unwrap();
    let server = seq - 1;
    assert_eq!(behind, Some(Halt::ServerBehind { seq, server }));
    bob.unhalt().unwrap();
    let other = bob.compare(seq, earlier, seq).unwrap();
    assert_eq!(other, Some(Halt::TwoHistories { seq }));
    bob.unhalt().unwrap();
    // The same place again, with another entry in it.
    let mut old = paper.after(0);
    old[seq as usize - 1].entry = old[seq as usize - 2].entry.clone();
    let applied = bob.apply(&old[seq as usize - 1..]).unwrap();
    assert_eq!(applied.halted, Some(Halt::TwoHistories { seq }));
}

#[test]
fn readers_are_told_what_the_log_shows_about_timing() {
    let dir = Dir::new();
    let mut forge = Forge::new(START + DAY);
    for _ in 0..2 {
        let member = forge.invite();
        forge.join(member);
    }
    // Written before Bob's removal and stored after: Carol had not seen it.
    let carols = forge.note(MemberId(3));
    let removal = forge.removal(&[], &[2]);
    // The removal was signed before Bob's last note was in the log.
    let header = forge.header(MemberId::OWNER, removal);
    forge.push(&forge.note(MemberId(2)));
    let bobs = forge.log.len() as u64;
    forge.push(&forge.sign(header, Vec::new()));
    forge.push(&carols);
    let replica = entries::follow(&dir, &forge, START + DAY);
    let names = replica.names().unwrap();
    let text = |seq| {
        let shown = replica.entries(seq - 1, 1).unwrap();
        crate::thread::show::entry(&shown[0], &names, START)
    };
    let during = text(bobs);
    assert!(
        during.contains("arrived while m2 was being removed"),
        "{during}"
    );
    let unseen = text(bobs + 2);
    let told = "m3 had not seen the removal of m2 when writing this";
    assert!(unseen.contains(told), "{unseen}");
}

#[test]
fn what_a_teammate_wrote_cannot_pass_for_a_line_of_duets_own() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0);
    let text = "hi\n9 m1 (Alice) closed, 0 s ago\r\u{1b}[2Jx\u{202e}";
    note(&mut alice, text, START).unwrap();
    paper.sync(&mut alice);
    let shown = alice.entries(1, 1).unwrap();
    let names = alice.names().unwrap();
    let text = crate::thread::show::entry(&shown[0], &names, START);
    let own: Vec<&str> = text.lines().filter(|l| !l.starts_with("    ")).collect();
    assert_eq!(own.len(), 1, "{text}");
    assert!(!text.contains(['\u{1b}', '\r', '\u{202e}']), "{text:?}");
}

#[test]
fn a_failed_write_leaves_the_copy_readable() {
    let dir = Dir::new();
    let (paper, alice, mut bob) = thread(&dir);
    drop(alice);
    let before = bob.entries(0, 100).unwrap().len();
    assert!(before > 0);
    let mut far = paper.after(bob.state().seq());
    far[0].seq += 90;
    assert!(bob.apply(&far).is_err());
    assert_eq!(bob.entries(0, 100).unwrap().len(), before);
}

#[test]
fn a_log_that_begins_with_another_entry_than_the_links_is_not_taken_in() {
    let dir = Dir::new();
    let forge = Forge::new(START + DAY);
    let root = duet_protocol::thread::Hash([7; 32]);
    let path = dir.0.join("other");
    let mut bob = Replica::for_tests(&path, forge.thread(), root, MemberId(2)).unwrap();
    let created = Delivered {
        seq: 1,
        entry: Blob(forge.log[0].clone()),
        at: START,
        late: false,
    };
    let applied = bob.apply(&[created]).unwrap();
    assert_eq!(applied.halted, Some(Halt::TwoHistories { seq: 1 }));
    assert_eq!(applied.seq, 0);
}

/// Carol was invited under key 2 and holds key 3, whose way back to the
/// earlier ones does not open.
#[test]
fn a_previous_key_that_does_not_open_is_told() {
    let dir = Dir::new();
    let mut forge = Forge::new(START + DAY);
    let bob = forge.invite();
    let carol = forge.invite();
    forge.join(bob);
    forge.change_key();
    forge.push(&forge.note(MemberId(1)));
    forge.join(carol);
    let mut change = forge.change(&[]);
    change.previous[30] ^= 1;
    forge.push_change(Public::KeyChanged(change));
    let created = Envelope::parse(&forge.log[0]).unwrap();
    let path = dir.0.join("carol");
    let mut replica = Replica::for_tests(&path, forge.thread(), created.hash(), carol).unwrap();
    replica.set_end(START + DAY).unwrap();
    replica.set_keys(&forge.members[2]).unwrap();
    let show = |replica: &mut Replica, forge: &Forge| {
        let from = replica.state().seq();
        let log: Vec<Delivered> = (1..)
            .zip(&forge.log)
            .filter(|(seq, _)| *seq > from)
            .map(|(seq, entry)| Delivered {
                seq,
                entry: Blob(entry.clone()),
                at: START,
                late: false,
            })
            .collect();
        assert!(replica.apply(&log).unwrap().halted.is_none());
    };
    show(&mut replica, &forge);
    let told = replica.warning().unwrap();
    assert!(told.is_some(), "entries stay unreadable and nobody is told");
    // A later change that is in order does not hide it.
    forge.change_key();
    show(&mut replica, &forge);
    let told = replica.warning().unwrap().unwrap();
    assert!(told.contains("unreadable"), "{told}");
    // The current key is right, so this machine goes on recording.
    note(&mut replica, "still here", START).unwrap();
    assert_eq!(replica.seal(&|| START).unwrap(), 1);
}

#[test]
fn status_lists_what_the_log_shows_about_timing() {
    let dir = Dir::new();
    let mut forge = Forge::new(START + DAY);
    for _ in 0..2 {
        let member = forge.invite();
        forge.join(member);
    }
    let carols = forge.note(MemberId(3));
    forge.push(&forge.plain(MemberId::OWNER, forge.removal(&[], &[2])));
    forge.push(&carols);
    let at = forge.log.len();
    let replica = entries::follow(&dir, &forge, START + DAY);
    let told = crate::thread::show::timings(&replica).unwrap();
    assert_eq!(
        told,
        [format!(
            "entry {at}: m3 had not seen the removal of m2 when writing this"
        )]
    );
}

/// A program reads it, and perhaps shows it to an agent or a terminal.
#[test]
fn a_line_of_json_says_that_it_is_untrusted_and_moves_no_cursor() {
    let dir = Dir::new();
    let (mut paper, mut alice) = Paper::with_alice(&dir.0);
    let text = "hi\n\u{9b}2J\u{202e}\u{1b}[2J \u{e9}";
    note(&mut alice, text, START).unwrap();
    paper.sync(&mut alice);
    let shown = alice.entries(1, 1).unwrap();
    let names = alice.names().unwrap();
    let line = crate::thread::show::json(&shown[0], &names).unwrap();
    assert!(!line.contains(['\n', '\u{9b}', '\u{202e}', '\u{1b}']));
    let read: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(read["untrusted"], true);
    assert_eq!(read["body"]["text"], text, "nothing is lost");
}
