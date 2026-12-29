//! The batch order of ADR 0157: which waiting lands a batch takes first.

use crate::land_order::{choose, pinned, Facts, PASS_BOUND};

fn f(clear: bool, passed: u32) -> Facts {
    Facts { clear, passed }
}

/// Lands needing no merge go first, each group in arrival order, and the
/// lands needing a merge that arrived before a taken one are passed over.
#[test]
fn lands_needing_no_merge_go_first() {
    let lands = [
        f(false, 0),
        f(true, 0),
        f(false, 0),
        f(true, 0),
        f(false, 0),
    ];
    let (taken, passed) = choose(&lands, 3);
    assert_eq!(taken, vec![1, 3, 0]);
    assert_eq!(
        passed,
        vec![2],
        "0 is taken; 4 arrived after every taken land"
    );
    let (taken, passed) = choose(&lands, 64);
    assert_eq!(taken, vec![1, 3, 0, 2, 4]);
    assert!(passed.is_empty(), "nothing is left out");
}

/// Without lands needing no merge, the order is the order of arrival.
#[test]
fn arrival_order_without_clear_lands() {
    let lands = [f(false, 0), f(false, 1), f(false, 0)];
    assert_eq!(choose(&lands, 2), (vec![0, 1], vec![]));
    let lands = [f(true, 0), f(true, 0)];
    assert_eq!(choose(&lands, 1), (vec![0], vec![]));
}

/// A land needing a merge is passed over at most `PASS_BOUND` times, then
/// goes before lands needing none, however many keep arriving.
#[test]
fn a_land_needing_a_merge_is_passed_over_at_most_the_bound() {
    // One land needing a merge, behind a stream of lands needing none that
    // fills every batch.
    let cap = 4;
    let mut waiting = vec![f(false, 0)];
    let mut batches = 0;
    loop {
        waiting.extend((0..cap).map(|_| f(true, 0)));
        let (taken, passed) = choose(&waiting, cap);
        batches += 1;
        if taken.contains(&0) {
            assert_eq!(taken[0], 0, "it replays first");
            break;
        }
        assert_eq!(passed, vec![0]);
        waiting[0].passed += 1;
        let mut keep = vec![waiting[0]];
        keep.extend(
            waiting
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != 0 && !taken.contains(i))
                .map(|(_, l)| *l),
        );
        waiting = keep;
    }
    assert_eq!(batches, PASS_BOUND as usize + 1);
}

/// Lands passed over to the bound go in arrival order, before the rest.
#[test]
fn due_lands_go_first_in_arrival_order() {
    let b = PASS_BOUND;
    let lands = [f(false, 0), f(false, b), f(true, 0), f(false, b + 1)];
    let (taken, passed) = choose(&lands, 3);
    assert_eq!(taken, vec![1, 3, 2]);
    assert_eq!(passed, vec![0]);
}

/// A land repeating an earlier one's changeset or land id, or one another
/// waiting land builds on, is pinned, so it never passes or leaves the
/// other.
#[test]
fn repeats_and_parents_of_waiting_lands_are_pinned() {
    use leep_core::{ChangesetId, Hash, LandId};
    let cs = |i: u8| ChangesetId(Hash::of_blob(&[i]));
    let id = |i: u8| LandId::from_bytes(&[i; 16]).unwrap();
    let (a, b) = (id(1), id(2));
    let lands = [
        (cs(1), Some(&a), Some(cs(0))),
        (cs(2), None, Some(cs(0))),
        (cs(1), None, Some(cs(0))),
        (cs(3), Some(&a), Some(cs(0))),
        (cs(4), Some(&b), Some(cs(0))),
        (cs(5), None, Some(cs(4))),
        (cs(6), None, None),
    ];
    assert_eq!(
        pinned(lands.into_iter()),
        vec![false, false, true, true, true, false, false]
    );
}
