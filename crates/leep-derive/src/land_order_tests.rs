//! The batch order of ADR 0157: which waiting lands a batch takes first.

use crate::land_order::{choose, pinned, Facts, PASS_BOUND};

fn f(clear: bool, passed: u32) -> Facts {
    Facts {
        arrival: 0,
        clear,
        passed,
        losses: 0,
    }
}

/// `lands`, numbered in arrival order as they are listed.
fn arrived<const N: usize>(mut lands: [Facts; N]) -> [Facts; N] {
    for (i, l) in lands.iter_mut().enumerate() {
        l.arrival = i as u64;
    }
    lands
}

/// Lands needing no merge go first, each group in arrival order, and the
/// lands needing a merge that arrived before a taken one are passed over.
#[test]
fn lands_needing_no_merge_go_first() {
    let lands = arrived([
        f(false, 0),
        f(true, 0),
        f(false, 0),
        f(true, 0),
        f(false, 0),
    ]);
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
    let lands = arrived([f(false, 0), f(false, 1), f(false, 0)]);
    assert_eq!(choose(&lands, 2), (vec![0, 1], vec![]));
    let lands = arrived([f(true, 0), f(true, 0)]);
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
    let mut next = 1;
    let mut batches = 0;
    loop {
        waiting.extend((0..cap).map(|_| {
            next += 1;
            Facts {
                arrival: next,
                ..f(true, 0)
            }
        }));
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

/// A land needing no merge that lost less often than the others is passed
/// over at most `PASS_BOUND` times too, however many that lost more keep
/// arriving: nothing waits without end.
#[test]
fn a_land_needing_no_merge_is_passed_over_at_most_the_bound() {
    let cap = 4;
    let lost = |arrival: u64, losses: u32| Facts {
        arrival,
        clear: true,
        passed: 0,
        losses,
    };
    let mut waiting = vec![lost(0, 0)];
    let mut next = 1;
    let mut batches = 0;
    loop {
        waiting.extend((0..cap).map(|_| {
            next += 1;
            lost(next, 5)
        }));
        let (taken, passed) = choose(&waiting, cap);
        batches += 1;
        if taken.contains(&0) {
            assert_eq!(taken[0], 0, "it replays first");
            break;
        }
        assert_eq!(passed, vec![0]);
        waiting[0].passed += 1;
        waiting = std::iter::once(waiting[0])
            .chain(
                waiting
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != 0 && !taken.contains(i))
                    .map(|(_, l)| *l),
            )
            .collect();
    }
    assert_eq!(batches, PASS_BOUND as usize + 1);
}

/// Who came first is the arrival number, not the place in the list: a land
/// listed after one that arrived later is still passed over by it, and
/// ties among clear lands keep arrival order.
#[test]
fn arrival_numbers_decide_not_places() {
    let at = |arrival: u64, clear: bool| Facts {
        arrival,
        ..f(clear, 0)
    };
    // Listed out of order: 7 (clear), 3 (needs a merge), 5 (clear).
    let lands = [at(7, true), at(3, false), at(5, true)];
    let (taken, passed) = choose(&lands, 2);
    assert_eq!(taken, vec![2, 0], "clear lands by arrival");
    assert_eq!(passed, vec![1], "3 arrived before 5 and 7");
    let (taken, passed) = choose(&[at(9, false), at(4, false)], 1);
    assert_eq!(taken, vec![1]);
    assert!(passed.is_empty(), "9 arrived after 4");
}

/// Lands passed over to the bound go in arrival order, before the rest.
#[test]
fn due_lands_go_first_in_arrival_order() {
    let b = PASS_BOUND;
    let lands = arrived([f(false, 0), f(false, b), f(true, 0), f(false, b + 1)]);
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

/// Among the lands needing no merge, those whose change lost more often go
/// first; ties keep arrival order. Lands passed over to the bound still go
/// before them.
#[test]
fn changes_that_lost_more_often_go_first_among_clear_lands() {
    let l = |clear: bool, passed: u32, losses: u32| Facts {
        arrival: 0,
        clear,
        passed,
        losses,
    };
    let lands = arrived([
        l(true, 0, 0),
        l(true, 0, 3),
        l(false, PASS_BOUND, 0),
        l(true, 0, 1),
        l(true, 0, 3),
        l(false, 0, 9),
    ]);
    let (taken, _) = choose(&lands, 64);
    assert_eq!(
        taken,
        vec![2, 1, 4, 3, 0, 5],
        "losses order only clear lands"
    );
}

/// The memory of losses counts per change, forgets a change once it lands
/// or `LOSS_KEEP` after its last loss, and holds at most `LOSS_ENTRIES`
/// changes, dropping the oldest.
#[test]
fn losses_are_counted_and_bounded_in_entries_and_time() {
    use crate::land_order::{Losses, LOSS_ENTRIES, LOSS_KEEP};
    use leep_core::Hash;
    use std::time::{Duration, Instant};
    let key = |i: usize| Hash::of_blob(&i.to_le_bytes());
    let t0 = Instant::now();
    let mut m = Losses::default();
    m.lost(key(1), t0);
    m.lost(key(1), t0 + Duration::from_secs(1));
    m.lost(key(2), t0 + Duration::from_secs(2));
    let now = t0 + Duration::from_secs(3);
    assert_eq!((m.count(&key(1), now), m.count(&key(2), now)), (2, 1));
    m.landed(key(1));
    assert_eq!(m.count(&key(1), now), 0);
    assert_eq!(m.len(), 1);
    // Time: the count lapses at LOSS_KEEP, and the entry goes with it.
    let late = t0 + Duration::from_secs(2) + LOSS_KEEP;
    assert_eq!(m.count(&key(2), late), 0);
    m.forget_old(late);
    assert_eq!(m.len(), 0, "empty at rest");
    // Entries: the oldest go first.
    for i in 0..LOSS_ENTRIES + 3 {
        m.lost(key(100 + i), t0 + Duration::from_millis(i as u64));
    }
    assert_eq!(m.len(), LOSS_ENTRIES);
    let now = t0 + Duration::from_secs(1);
    assert_eq!(m.count(&key(100), now), 0, "the oldest went");
    assert_eq!(m.count(&key(100 + LOSS_ENTRIES + 2), now), 1);
}

/// A changeset on `parent` that changes `paths`.
fn changing(parent: leep_core::ChangesetId, paths: &[String]) -> leep_core::Changeset {
    use leep_core::{FileChange, FileKind, Hash, RepoPath};
    leep_core::Changeset {
        parents: vec![parent],
        author: "client".into(),
        timestamp: 0,
        message: String::new(),
        changes: paths
            .iter()
            .map(|p| {
                let change = FileChange::Modify {
                    content: Hash::of_blob(b""),
                    kind: FileKind::Regular,
                    size: 0,
                };
                (RepoPath::new(p.clone()).unwrap(), change)
            })
            .collect(),
        extra: Default::default(),
    }
}

/// The bytes the write map hashes for a path: the path twice, then each of
/// its '/'-prefixes.
#[test]
fn a_path_costs_itself_and_its_prefixes() {
    use crate::land_order::path_cost;
    assert_eq!(path_cost("f"), 2);
    assert_eq!(path_cost("a/b/c"), 2 * 5 + 1 + 3);
    let deep = vec!["a"; 2000].join("/");
    assert_eq!(
        path_cost(&deep),
        2 * deep.len() + (0..1999).map(|k| 2 * k + 1).sum::<usize>()
    );
}

/// Ordinary lands get a hint: 32 paths of 100 bytes and 10 levels, the
/// directories as deep in the path as they can be. A land with one very deep
/// path, within the bytes a hint may hold, gets none; nor does one over the
/// path count, whose lengths are not summed.
#[test]
fn ordinary_lands_get_a_hint_and_very_deep_ones_none() {
    use crate::land_order::{Hint, HINT_BYTES, HINT_COST, HINT_PATHS};
    use leep_core::{ChangesetId, Hash};
    let parent = ChangesetId(Hash::of_blob(b"parent"));
    let ordinary: Vec<String> = (0..HINT_PATHS)
        .map(|k| {
            let path = format!("{}{k:02}/b/c/d/e/f/g/h/i/j", "a".repeat(80));
            assert_eq!((path.len(), path.matches('/').count()), (100, 9));
            path
        })
        .collect();
    let hint = Hint::of(&changing(parent, &ordinary)).expect("an ordinary land has a hint");
    assert!(hint.cost() <= HINT_COST, "{}", hint.cost());
    let deep = vec!["a"; 2000].join("/");
    assert!(deep.len() <= HINT_BYTES);
    assert!(Hint::of(&changing(parent, &[deep])).is_none(), "too deep");
    let many: Vec<String> = (0..=HINT_PATHS).map(|k| format!("f{k}")).collect();
    assert!(
        Hint::of(&changing(parent, &many)).is_none(),
        "too many paths"
    );
}

/// The order stops checking lands once the next would take it past the
/// batch's budget: the lands it did not check count as needing a merge.
#[test]
fn judge_clear_stops_at_the_cost_budget() {
    use crate::land_order::{judge_clear, ORDER_COST};
    let mut lands = arrived([f(false, 0); 4]);
    let pins = [false; 4];
    let mut checked = Vec::new();
    // Each costs a third of the budget, plus one: two fit, the third not.
    judge_clear(
        &mut lands,
        &pins,
        64,
        |_| Some(ORDER_COST / 3 + 1),
        |i| {
            checked.push(i);
            true
        },
    );
    assert_eq!(checked, vec![0, 1]);
    let clear: Vec<bool> = lands.iter().map(|l| l.clear).collect();
    assert_eq!(clear, vec![true, true, false, false]);
    // A land without a hint costs nothing; the budget runs on.
    let mut lands = arrived([f(false, 0); 4]);
    let mut checked = Vec::new();
    judge_clear(
        &mut lands,
        &pins,
        64,
        |i| (i % 2 == 1).then_some(ORDER_COST / 2),
        |i| {
            checked.push(i);
            false
        },
    );
    assert_eq!(checked, vec![1, 3]);
}
