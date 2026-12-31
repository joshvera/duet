//! The runs. Each is checked against the model as a whole.

use duet_protocol::thread::limits::BATCH_ENTRIES;

use super::*;

#[test]
fn a_removal_that_everyone_sees() {
    let mut run = Run::new("members_removal", "removal");
    assert_eq!(run.write(Bob, 1), [Note(Bob, 0)]);
    assert_eq!(run.remove(), [Remove(0)]);
    assert!(run.write(Owner, 1).is_empty(), "held");
    assert!(run.show(Owner, Remove(0)));
    assert!(run.show(Bob, Remove(0)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    assert_eq!(run.write(Bob, 1), [Note(Bob, 1)]);
    assert!(run.compare(Bob));
    // The one that Bob wrote before he knew, and what he wrote since.
    assert!(run.show(Owner, Note(Bob, 0)) && run.show(Owner, Note(Bob, 1)));
    run.refuses(Bob, Note(Mallory, 0));
    run.conforms(&["sign_removal", "seal", "show", "compare"]);
}

/// The server says that it refused each try, and logs the first for Bob and
/// the last for the owner.
#[test]
fn a_removal_that_is_refused_and_shown_in_two_versions() {
    let mut run = Run::new("members_refused", "removal");
    assert_eq!(run.remove(), [Remove(0)]);
    run.write(Owner, 1);
    for n in 0..2 {
        assert!(run.duties().is_empty(), "it is on its way");
        run.refuse(Remove(n));
        run.restart(Owner);
        assert!(run.seal(Owner).is_empty(), "a refusal ends no hold");
        assert_eq!(run.duties(), [Remove(n + 1)]);
        assert!(run.seal(Owner).is_empty(), "nor does another try");
    }
    assert!(run.show(Bob, Remove(0)));
    assert!(run.show(Owner, Remove(2)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    assert_eq!(run.write(Bob, 1), [Note(Bob, 0)]);
    assert!(!run.compare(Bob), "both are safe, and not together");
    run.refuses(Bob, Remove(2));
    run.refuses(Owner, Note(Bob, 0));
    run.conforms(&["sign_removal", "seal", "show"]);
}

/// The server keeps Bob on a history without the removal.
#[test]
fn a_hidden_removal() {
    let mut run = Run::new("members_hidden", "removal");
    run.remove();
    assert!(run.show(Owner, Remove(0)));
    for n in 0..3 {
        assert_eq!(run.write(Bob, 1), [Note(Bob, n)]);
        assert!(run.show(Bob, Note(Bob, n)));
    }
    assert!(run.show(Bob, Note(Mallory, 0)), "and Bob believes it");
    assert!(!run.compare(Bob));
    // The first of Bob's had not seen where the two part. The next one had.
    assert!(run.show(Owner, Note(Bob, 0)));
    run.refuses(Owner, Note(Bob, 1));
    // Shown late, it still ends what Mallory can read. The two histories
    // stay apart, and comparing still tells.
    assert!(run.show(Bob, Remove(0)));
    assert_eq!(run.write(Bob, 1), [Note(Bob, 3)]);
    assert!(!run.compare(Bob));
    run.conforms(&["seal", "show"]);
}

/// Carol uses her invite just as a removal cancels it. Nobody can tell that
/// it is her, so she is out as well, also if the client forgot everything
/// that is not on its disk.
#[test]
fn a_join_during_a_removal() {
    let mut run = Run::new("members_join", "removal");
    run.join();
    assert_eq!(run.remove(), [Remove(0)]);
    run.restart(Owner);
    assert!(run.show(Owner, Join(Carol)));
    run.refuses(Owner, Remove(0));
    run.refuse(Remove(0));
    assert!(run.write(Owner, 1).is_empty());
    run.restart(Owner);
    assert_eq!(run.duties(), [Remove(1)], "at once, and without asking");
    assert!(run.owner().dropped().unwrap().is_empty(), "not out yet");
    assert!(run.show(Owner, Remove(1)));
    assert_eq!(run.owner().dropped().unwrap(), [GUEST]);
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);

    assert!(run.show(Carol, Join(Carol)) && run.show(Carol, Remove(1)));
    assert!(run.show(Carol, Note(Owner, 0)));
    assert!(notes(run.of(Carol)).is_empty());
    assert!(note(run.of(Carol), "text", START).is_err());
    // Bob is shown the first try, which leaves her out too.
    assert!(run.show(Bob, Remove(0)));
    run.refuses(Bob, Join(Carol));
    run.conforms(&["join", "sign_removal", "seal", "show"]);
}

/// Carol was in before the removal was queued. She stays, however often it is
/// tried and whatever the client forgot.
#[test]
fn a_guest_who_was_there_before_the_removal() {
    let mut run = Run::new("members_early", "removal");
    run.join();
    assert!(run.show(Owner, Join(Carol)));
    assert_eq!(run.duties(), [Change(0)], "for her");
    assert!(run.show(Owner, Change(0)));
    assert_eq!(run.remove(), [Remove(0)]);
    for n in 0..2 {
        run.refuse(Remove(n));
        run.restart(Owner);
        assert_eq!(run.duties(), [Remove(n + 1)]);
    }
    assert!(run.show(Owner, Remove(2)));
    assert!(run.owner().dropped().unwrap().is_empty());
    assert_eq!(run.write(Owner, 1), [Note(Owner, 0)]);
    for id in [Join(Carol), Change(0), Remove(2), Note(Owner, 0)] {
        assert!(run.show(Carol, id));
    }
    assert_eq!(notes(run.of(Carol)), ["text"]);
    assert_eq!(run.write(Carol, 1), [Note(Carol, 0)]);
    assert!(run.compare(Carol));
    run.conforms(&["join", "sign_removal", "seal", "show", "compare"]);
}

/// Mallory is still a member when the owner changes the key, and is given the
/// new one though the server says that it refused the change. The removal
/// brings another. No link has leaked.
#[test]
fn a_removal_after_a_refused_key_change() {
    let mut run = Run::new("members_refused_key", "removal");
    assert_eq!(run.duties(), [Change(0)]);
    run.refuse(Change(0));
    assert_eq!(run.remove(), [Remove(0)]);
    assert!(run.show(Bob, Remove(0)));
    assert_eq!(run.write(Bob, 1), [Note(Bob, 0)]);
    run.conforms(&["sign_change", "sign_removal", "seal", "show"]);
}

/// Mallory comes back as the guest while the removal is held back, and is out
/// again with the next try.
#[test]
fn a_removed_member_with_a_leaked_link() {
    let mut run = Run::new("members_leaked", "leaked_link");
    assert_eq!(run.duties(), [Change(0)], "for the join of Mallory");
    run.remove();
    run.refuse(Change(0));
    assert_eq!(run.duties(), [Remove(0)]);
    assert!(run.show(Bob, Remove(0)));
    assert_eq!(run.write(Bob, 1), [Note(Bob, 0)]);
    run.refuses(Bob, Join(Mallory));
    assert!(run.show(Owner, Join(Mallory)));
    run.refuse(Remove(0));
    assert_eq!(run.duties(), [Remove(1)]);
    assert!(run.show(Owner, Remove(1)));
    assert_eq!(run.owner().dropped().unwrap(), [GUEST]);
    assert_eq!(run.write(Owner, 1), [Note(Owner, 0)]);
    run.conforms(&["sign_change", "sign_removal", "seal", "show"]);
}

/// What dropping does not help against: the link was used before the removal
/// was queued. That guest counts as Carol, and stays. The new key is for them
/// too, and only the fingerprint tells who it is.
#[test]
fn a_leaked_link_that_was_used_before_the_removal() {
    let mut run = Run::new("members_too_late", "leaked_link");
    assert!(run.show(Owner, Join(Mallory)));
    assert_eq!(run.duties(), [Change(0)]);
    assert!(run.show(Owner, Change(0)));
    assert_eq!(run.remove(), [Remove(0)]);
    assert!(run.show(Owner, Remove(0)));
    assert!(run.owner().dropped().unwrap().is_empty());
    assert!(run.owner().new_members().unwrap().contains(&GUEST));
    assert_eq!(run.write(Owner, 1), [Note(Owner, 0)]);
    run.conforms(&["sign_change", "sign_removal", "seal", "show"]);
}

/// Another key change does not end the hold for a cancelled invite: the link
/// could still open what is written then.
#[test]
fn a_cancelled_invite_behind_a_key_change() {
    let mut run = Run::new("members_cancel", "leaked_link");
    assert_eq!(run.duties(), [Change(0)]);
    assert!(run.cancel().is_empty(), "one at a time");
    assert!(run.write(Owner, 1).is_empty());
    assert!(run.show(Owner, Change(0)));
    run.restart(Owner);
    assert!(run.seal(Owner).is_empty(), "a new key, and an open invite");
    assert_eq!(run.duties(), [Cancel(0)]);
    assert!(run.seal(Owner).is_empty());
    assert!(run.show(Owner, Cancel(0)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    run.refuses(Owner, Join(Mallory));
    run.conforms(&["sign_cancel", "sign_change", "seal"]);
}

/// An earlier key change, refused and then logged after all, takes the place
/// of the cancellation. The log then has a newer key and an open invite: what
/// the owner wrote now would be there for whoever joins with the link.
#[test]
fn an_earlier_key_change_does_not_end_the_hold_of_a_cancellation() {
    let mut run = Run::new("members_early_key", "leaked_link");
    assert_eq!(run.duties(), [Change(0)]);
    run.refuse(Change(0));
    assert_eq!(run.cancel(), [Cancel(0)]);
    assert!(run.show(Owner, Change(0)));
    let sealed = run.write(Owner, 1);
    assert!(sealed.is_empty(), "sealed with the invite open: {sealed:?}");
    run.restart(Owner);
    assert!(run.seal(Owner).is_empty(), "the hold is on disk");
    assert!(run.show(Owner, Join(Mallory)));
    assert_eq!(run.duties(), [Cancel(1)], "which removes the guest");
    assert!(run.seal(Owner).is_empty());
    assert!(run.show(Owner, Cancel(1)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    assert_eq!(run.owner().dropped().unwrap(), [GUEST]);
    run.conforms(&["sign_cancel", "sign_change", "seal"]);
}

/// The same, and nobody uses the link: the cancellation is signed again, with
/// another key.
#[test]
fn a_cancellation_that_is_tried_again() {
    let mut run = Run::new("members_cancel_again", "leaked_link");
    assert_eq!(run.duties(), [Change(0)]);
    run.refuse(Change(0));
    assert_eq!(run.cancel(), [Cancel(0)]);
    assert!(run.write(Owner, 1).is_empty());
    assert!(run.show(Owner, Change(0)));
    assert_eq!(run.duties(), [Cancel(1)]);
    assert!(run.seal(Owner).is_empty());
    run.refuses(Owner, Cancel(0));
    assert!(run.show(Owner, Cancel(1)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    run.refuses(Owner, Join(Mallory));
    run.conforms(&["sign_cancel", "sign_change", "seal"]);
}

/// The invite is used before the cancellation is in the log. The next try
/// removes whoever did that.
#[test]
fn a_cancelled_invite_that_was_used_first() {
    let mut run = Run::new("members_moot", "leaked_link");
    assert_eq!(run.cancel(), [Cancel(0)]);
    assert!(run.show(Owner, Join(Mallory)));
    assert!(run.write(Owner, 1).is_empty());
    run.refuses(Owner, Cancel(0));
    run.refuse(Cancel(0));
    run.restart(Owner);
    assert_eq!(run.duties(), [Cancel(1)]);
    assert!(run.seal(Owner).is_empty());
    assert!(run.show(Owner, Cancel(1)));
    assert_eq!(run.seal(Owner), [Note(Owner, 0)]);
    assert_eq!(run.owner().dropped().unwrap(), [GUEST]);
    run.conforms(&["sign_cancel", "seal"]);
}

/// A key change is owed the whole time, first to Bob and then to whoever used
/// the cancelled invite. Only the cancellation may bring it.
#[test]
fn a_cancellation_that_waits_keeps_back_a_plain_key_change() {
    let mut run = Run::new("members_no_plain_change", "leaked_link");
    assert_eq!(run.duties(), [Change(0)]);
    run.refuse(Change(0));
    assert_eq!(run.cancel(), [Cancel(0)]);
    assert!(run.show(Owner, Join(Mallory)));
    run.refuse(Cancel(0));
    for n in 1..4 {
        run.restart(Owner);
        assert_eq!(run.duties(), [Cancel(n)]);
        run.refuse(Cancel(n));
    }
    assert_eq!(run.duties(), [Cancel(4)]);
    assert!(run.show(Owner, Cancel(4)));
    assert_eq!(run.write(Owner, 1), [Note(Owner, 0)]);
    run.conforms(&["sign_change", "sign_cancel", "seal"]);
}

/// With one history, a server that withholds the removal gets a batch from
/// Bob and no more.
#[test]
fn a_removal_that_is_only_withheld() {
    let mut run = Run::new("members_withheld", "one_history");
    run.remove();
    assert!(run.show(Owner, Remove(0)));
    let waits = BATCH_ENTRIES + 20;
    assert_eq!(run.write(Bob, waits).len(), BATCH_ENTRIES);
    run.restart(Bob);
    assert!(run.seal(Bob).is_empty());
    // Without the removal, his own entry would make a second history. That
    // is the only thing that keeps this server from asking for more.
    run.model_refuses(Bob, Note(Bob, 0));
    assert!(run.show(Bob, Remove(0)));
    assert!(run.seal(Bob).is_empty(), "none of his is in the log yet");
    for who in [Owner, Bob] {
        assert!(run.show(who, Note(Bob, 0)));
    }
    assert_eq!(run.seal(Bob), [Note(Bob, BATCH_ENTRIES)], "one for one");
    run.conforms(&["seal", "show"]);
}
