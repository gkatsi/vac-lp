use vac_lp::model::{ConstraintId, VarId};
use vac_lp::trail::{PropQueue, PropagationKind, Reason, Trail};

// ── Trail: literal encoding ───────────────────────────────────────────────────

#[test]
fn literal_encode_true() {
    // (var, true) → (var + 1)
    assert_eq!(Trail::encode(VarId(0), true), 1);
    assert_eq!(Trail::encode(VarId(3), true), 4);
}

#[test]
fn literal_encode_false() {
    // (var, false) → -(var + 1)
    assert_eq!(Trail::encode(VarId(0), false), -1);
    assert_eq!(Trail::encode(VarId(3), false), -4);
}

#[test]
fn literal_decode_roundtrip() {
    for id in 0u32..8 {
        for &val in &[true, false] {
            let lit = Trail::encode(VarId(id), val);
            let (var, v) = Trail::decode(lit);
            assert_eq!(var, VarId(id));
            assert_eq!(v, val);
        }
    }
}

// ── Trail: basic push and query ───────────────────────────────────────────────

#[test]
fn empty_trail_no_fixed() {
    let trail = Trail::new(4);
    for i in 0..4u32 {
        assert!(!trail.is_fixed(VarId(i)));
    }
}

#[test]
fn push_virtual_fixes_variable() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(2), true);
    assert!(trail.is_fixed(VarId(2)));
    assert!(!trail.is_fixed(VarId(0)));
}

#[test]
fn push_virtual_value() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(1), false);
    assert_eq!(trail.value(VarId(1)), Some(false));
}

#[test]
fn push_propagated_fixes_variable() {
    let mut trail = Trail::new(4);
    trail.push_propagated(VarId(0), true, ConstraintId(1), PropagationKind::Bound, 0);
    assert!(trail.is_fixed(VarId(0)));
    assert_eq!(trail.value(VarId(0)), Some(true));
}

#[test]
fn reason_virtual() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(0), true);
    assert!(matches!(trail.reason(VarId(0)), Reason::Virtual));
}

#[test]
fn reason_propagated() {
    let mut trail = Trail::new(4);
    trail.push_propagated(VarId(0), true, ConstraintId(5), PropagationKind::Bound, 0);
    assert!(matches!(
        trail.reason(VarId(0)),
        Reason::Propagated {
            constraint: ConstraintId(5),
            kind: PropagationKind::Bound,
            antecedent_end: 0
        }
    ));
}

// ── Trail: latest_in_trail ────────────────────────────────────────────────────

#[test]
fn latest_in_trail_single() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(2), true);
    assert_eq!(trail.latest_in_trail(&[VarId(2)]), Some(VarId(2)));
}

#[test]
fn latest_in_trail_picks_last_pushed() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(0), true);
    trail.push_virtual(VarId(1), false);
    trail.push_virtual(VarId(2), true);
    // Latest among {0,2} is VarId(2) (pushed last).
    assert_eq!(trail.latest_in_trail(&[VarId(0), VarId(2)]), Some(VarId(2)));
}

#[test]
fn latest_in_trail_none_fixed() {
    let trail = Trail::new(4);
    assert_eq!(trail.latest_in_trail(&[VarId(0), VarId(1)]), None);
}

#[test]
fn latest_in_trail_filters_unfixed() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(1), true);
    // VarId(0) not on trail; only VarId(1) qualifies.
    assert_eq!(trail.latest_in_trail(&[VarId(0), VarId(1)]), Some(VarId(1)));
}

// ── Trail: clear ──────────────────────────────────────────────────────────────

#[test]
fn clear_unfixes_all() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(0), true);
    trail.push_virtual(VarId(1), false);
    trail.clear();
    assert!(!trail.is_fixed(VarId(0)));
    assert!(!trail.is_fixed(VarId(1)));
}

#[test]
fn clear_then_reuse() {
    let mut trail = Trail::new(4);
    trail.push_virtual(VarId(0), true);
    trail.clear();
    trail.push_virtual(VarId(0), false);
    assert_eq!(trail.value(VarId(0)), Some(false));
}

// ── PropQueue: basic FIFO ─────────────────────────────────────────────────────

#[test]
fn enqueue_dequeue_order() {
    let mut q = PropQueue::new(4);
    q.enqueue(ConstraintId(2));
    q.enqueue(ConstraintId(0));
    assert_eq!(q.dequeue(), Some(ConstraintId(2)));
    assert_eq!(q.dequeue(), Some(ConstraintId(0)));
}

#[test]
fn dequeue_empty() {
    let mut q = PropQueue::new(4);
    assert_eq!(q.dequeue(), None);
}

#[test]
fn enqueue_dedup() {
    let mut q = PropQueue::new(4);
    q.enqueue(ConstraintId(1));
    q.enqueue(ConstraintId(1)); // duplicate — ignored
    q.enqueue(ConstraintId(2));
    assert_eq!(q.dequeue(), Some(ConstraintId(1)));
    assert_eq!(q.dequeue(), Some(ConstraintId(2)));
    assert_eq!(q.dequeue(), None);
}

#[test]
fn enqueue_after_dequeue_allows_reenqueue() {
    // Once dequeued, the constraint can be re-enqueued.
    let mut q = PropQueue::new(4);
    q.enqueue(ConstraintId(0));
    q.dequeue();
    q.enqueue(ConstraintId(0)); // should be accepted again
    assert_eq!(q.dequeue(), Some(ConstraintId(0)));
}

#[test]
fn cancel_skips_scheduled_constraint() {
    let mut q = PropQueue::new(3);
    q.enqueue(ConstraintId(0));
    q.enqueue(ConstraintId(1));
    q.cancel(ConstraintId(0));

    assert_eq!(q.dequeue(), Some(ConstraintId(1)));
    assert_eq!(q.dequeue(), None);
}

#[test]
fn reenqueue_after_cancel_survives_stale_entry() {
    let mut q = PropQueue::new(2);
    q.enqueue(ConstraintId(0));
    q.cancel(ConstraintId(0));
    q.enqueue(ConstraintId(0));

    assert_eq!(q.dequeue(), Some(ConstraintId(0)));
    assert_eq!(q.dequeue(), None);
}

#[test]
fn repeated_cancel_and_reenqueue_skips_every_stale_occurrence() {
    let mut q = PropQueue::new(1);
    q.enqueue(ConstraintId(0));
    q.cancel(ConstraintId(0));
    q.enqueue(ConstraintId(0));
    q.cancel(ConstraintId(0));
    q.enqueue(ConstraintId(0));

    assert_eq!(q.dequeue(), Some(ConstraintId(0)));
    assert_eq!(q.dequeue(), None);
}

#[test]
fn is_empty_initially() {
    let q = PropQueue::new(4);
    assert!(q.is_empty());
}

#[test]
fn not_empty_after_enqueue() {
    let mut q = PropQueue::new(4);
    q.enqueue(ConstraintId(0));
    assert!(!q.is_empty());
}

// ── Trail: iter_rev ──────────────────────────────────────────────────────────

#[test]
fn iter_rev_yields_vars_in_reverse_push_order() {
    let mut t = Trail::new(4);
    let c0 = ConstraintId(0);
    t.push_virtual(VarId(0), true);
    t.push_propagated(VarId(1), false, c0, PropagationKind::Bound, 1);
    t.push_virtual(VarId(2), true);
    t.push_propagated(VarId(3), false, c0, PropagationKind::Bound, 3);

    let result: Vec<VarId> = t.iter_rev().collect();
    assert_eq!(result, vec![VarId(3), VarId(2), VarId(1), VarId(0)]);
}

#[test]
fn iter_rev_empty_trail_yields_nothing() {
    let t = Trail::new(4);
    assert_eq!(t.iter_rev().count(), 0);
}

#[test]
fn clear_empties_queue() {
    let mut q = PropQueue::new(4);
    q.enqueue(ConstraintId(0));
    q.enqueue(ConstraintId(1));
    q.clear();
    assert!(q.is_empty());
    // After clear, same constraints can be re-enqueued.
    q.enqueue(ConstraintId(0));
    assert_eq!(q.dequeue(), Some(ConstraintId(0)));
}
