//! Destiny bubbles: which balls share a causal domain, and so see each other.
//!
//! Source: the official Carbon Destiny repository at its first mainline import
//! `0b19680` (2014-02-06, the target's era). Its partition (`crate::partition`) has a
//! 245,760 m top box; later builds moved to a 480 m unit. Every box's parents exist
//! up to level 0 (`Box::SetParent`), so a ball's bubble is its top box's, and the top
//! boxes it holds are those its radius reaches at the top level. `InsertBallInBoxes` (`destiny/Ballpark.cpp:1635-1872`): a top box
//! keeps its bubble while it has occupants; a top box without one takes the bubble of
//! any existing neighbour (`Box::NearbyBubbles`), searched after the ball has left its
//! old boxes, else a new bubble; the ball also occupies the neighbouring boxes its
//! radius overlaps (per axis and their diagonal combinations), and a ball wider than
//! a top box all 26 neighbours. A box is released when nothing occupies it
//! (`Box::RemoveBall`). Membership is kept only for non-global balls: global balls
//! (celestials) hold boxes but are never in a bubble's lists (`Thunkers.cpp:2012,
//! 2251, 2318`). Bubble ids are internal and never sent.
use crate::partition::{self, Key};
use crate::GridMap;
use std::collections::BTreeSet;

/// The width of a top-level partition box.
pub const TOP_BOX_WIDTH: f64 = partition::width(0);

fn neighbours(k: Key) -> impl Iterator<Item = Key> {
    (-1..=1).flat_map(move |x| {
        (-1..=1).flat_map(move |y| (-1..=1).map(move |z| (k.0 + x, k.1 + y, k.2 + z)))
    })
    .filter(move |n| *n != k)
}

#[derive(Default)]
struct TopBox {
    bubble: Option<u64>,
    occupants: u32,
}
struct Placement {
    spot: partition::Spot,
    boxes: Vec<Key>,
    bubble: u64,
    global: bool,
}
/// A ball changed bubble: `from` None on entry, `to` None on removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub ball: i64,
    pub from: Option<u64>,
    pub to: Option<u64>,
}

#[derive(Default)]
pub struct Bubbles {
    boxes: GridMap<Key, TopBox>,
    placed: GridMap<i64, Placement>,
    members: GridMap<u64, BTreeSet<i64>>,
    next: u64,
    transitions: Vec<Transition>,
}

impl Bubbles {
    pub fn new() -> Self {
        Self::default()
    }
    fn release(&mut self, ball: i64) {
        let Some(placement) = self.placed.get_mut(&ball) else { return };
        for key in std::mem::take(&mut placement.boxes) {
            if let Some(b) = self.boxes.get_mut(&key) {
                b.occupants = b.occupants.saturating_sub(1);
                if b.occupants == 0 {
                    self.boxes.remove(&key);
                }
            }
        }
    }
    /// Place (or re-place) a ball after it was added or moved.
    pub fn insert(&mut self, ball: i64, position: [f64; 3], radius: f64, global: bool) {
        let spot = partition::Spot::at(0, position, radius);
        if let Some(p) = self.placed.get(&ball)
            && p.spot == spot
        {
            return; // the same configuration (InsertBallInBoxes' early return)
        }
        let keys = spot.keys();
        let centre = keys[0];
        let mut bubble = self.boxes.get(&centre).and_then(|b| b.bubble);
        if bubble.is_none() {
            // The ball leaves its old boxes before the neighbour search.
            self.release(ball);
            bubble = neighbours(centre).find_map(|n| self.boxes.get(&n).and_then(|b| b.bubble));
        }
        let bubble = bubble.unwrap_or_else(|| {
            let id = self.next;
            self.next += 1;
            id
        });
        self.release(ball);
        for key in &keys {
            self.boxes.entry(*key).or_default().occupants += 1;
        }
        self.boxes.entry(centre).or_default().bubble = Some(bubble);
        let old = self.placed.get(&ball).map(|p| p.bubble);
        self.placed.insert(ball, Placement { spot, boxes: keys, bubble, global });
        if old != Some(bubble) && !global {
            if let Some(old) = old {
                self.leave_members(old, ball);
            }
            self.members.entry(bubble).or_default().insert(ball);
            self.transitions.push(Transition { ball, from: old, to: Some(bubble) });
        }
    }
    fn leave_members(&mut self, bubble: u64, ball: i64) {
        if let Some(set) = self.members.get_mut(&bubble) {
            set.remove(&ball);
            if set.is_empty() {
                self.members.remove(&bubble);
            }
        }
    }
    pub fn remove(&mut self, ball: i64) {
        self.release(ball);
        if let Some(p) = self.placed.remove(&ball)
            && !p.global
        {
            self.leave_members(p.bubble, ball);
            self.transitions.push(Transition { ball, from: Some(p.bubble), to: None });
        }
    }
    pub fn bubble_of(&self, ball: i64) -> Option<u64> {
        self.placed.get(&ball).map(|p| p.bubble)
    }
    /// The non-global balls in a bubble, in id order.
    pub fn members(&self, bubble: u64) -> impl Iterator<Item = i64> + '_ {
        self.members.get(&bubble).into_iter().flatten().copied()
    }
    pub fn contains(&self, bubble: u64, ball: i64) -> bool {
        self.members.get(&bubble).is_some_and(|m| m.contains(&ball))
    }
    /// The bubble changes since the last call, in the order they happened.
    pub fn take_transitions(&mut self) -> Vec<Transition> {
        std::mem::take(&mut self.transitions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn top_key(p: [f64; 3]) -> Key {
        partition::key(0, p)
    }
    fn centre_of(k: Key) -> [f64; 3] {
        let c = |i| partition::low(0, i) + TOP_BOX_WIDTH * 0.5;
        [c(k.0), c(k.1), c(k.2)]
    }

    #[test]
    fn the_top_box_key_is_the_2014_formula() {
        assert_eq!(top_key([0.0; 3]), (partition::grid(0) / 2, partition::grid(0) / 2, partition::grid(0) / 2));
        assert_eq!(top_key([TOP_BOX_WIDTH - 0.01, 0.0, -0.01]).0, partition::grid(0) / 2);
        assert_eq!(top_key([TOP_BOX_WIDTH, 0.0, 0.0]).0, partition::grid(0) / 2 + 1);
        assert_eq!(top_key([0.0, 0.0, -0.01]).2, partition::grid(0) / 2 - 1);
    }

    #[test]
    fn balls_in_one_box_share_a_bubble_and_far_ones_do_not() {
        let mut b = Bubbles::new();
        let origin = centre_of(top_key([0.0; 3]));
        b.insert(1, origin, 40.0, false);
        b.insert(2, [origin[0] + 50_000.0, origin[1], origin[2]], 40.0, false);
        b.insert(3, [origin[0] + 1.0e9, origin[1], origin[2]], 40.0, false);
        assert_eq!(b.bubble_of(1), b.bubble_of(2));
        assert_ne!(b.bubble_of(1), b.bubble_of(3));
        assert_eq!(b.members(b.bubble_of(1).unwrap()).collect::<Vec<_>>(), vec![1, 2]);
        let t = b.take_transitions();
        assert_eq!(t.len(), 3);
        assert!(t.iter().all(|t| t.from.is_none()));
        assert!(b.take_transitions().is_empty());
    }

    #[test]
    fn an_adjacent_box_joins_a_held_neighbour_and_a_lone_crossing_starts_anew() {
        let mut b = Bubbles::new();
        let here = centre_of(top_key([0.0; 3]));
        let next = [here[0] + TOP_BOX_WIDTH, here[1], here[2]];
        b.insert(1, here, 40.0, false);
        b.insert(2, here, 40.0, false);
        let first = b.bubble_of(1).unwrap();
        // Ball 2 crosses into the next box while ball 1 still holds the old one.
        b.insert(2, next, 40.0, false);
        assert_eq!(b.bubble_of(2), Some(first));
        // Ball 1 alone: once 2 has moved far away, 1's crossing finds no neighbour.
        b.insert(2, [here[0] + 1.0e10, here[1], here[2]], 40.0, false);
        b.take_transitions();
        b.insert(1, next, 40.0, false);
        // The old box was released before the search, so this is a new bubble.
        assert_ne!(b.bubble_of(1), Some(first));
        let t = b.take_transitions();
        assert_eq!(t, vec![Transition { ball: 1, from: Some(first), to: b.bubble_of(1) }]);
    }

    #[test]
    fn a_ball_near_a_face_holds_the_neighbour_box_and_removal_releases_boxes() {
        let mut b = Bubbles::new();
        let here = centre_of(top_key([0.0; 3]));
        let edge = [partition::low(0, top_key(here).0 + 1) - 10.0, here[1], here[2]];
        b.insert(1, edge, 40.0, false);
        assert_eq!(b.boxes.len(), 2, "centre and the box across the near face");
        // A second ball in that neighbour box takes the bubble the first one placed.
        b.insert(2, [edge[0] + 1_000.0, edge[1], edge[2]], 40.0, false);
        assert_eq!(b.bubble_of(2), b.bubble_of(1));
        b.remove(1);
        b.remove(2);
        assert!(b.boxes.is_empty() && b.placed.is_empty() && b.members.is_empty());
    }

    #[test]
    fn a_ball_wider_than_a_box_holds_all_its_neighbours_and_globals_are_not_members() {
        let mut b = Bubbles::new();
        let here = centre_of(top_key([0.0; 3]));
        b.insert(10, here, 5.0e8, true);
        assert_eq!(b.boxes.len(), 27);
        // A ship next door joins the planet's bubble but the planet is never listed.
        b.insert(1, [here[0] + TOP_BOX_WIDTH, here[1], here[2]], 40.0, false);
        let bubble = b.bubble_of(1).unwrap();
        assert_eq!(b.bubble_of(10), Some(bubble));
        assert_eq!(b.members(bubble).collect::<Vec<_>>(), vec![1]);
        assert_eq!(b.take_transitions().len(), 1, "only the ship changed membership");
    }
}
