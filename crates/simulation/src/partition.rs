//! Destiny's space partition: the boxes every ball sits in, which decide the balls a
//! collision weighs and the bubble a ball belongs to.
//!
//! Source: the official Carbon Destiny repository at `0b19680` (2014-02-06, the
//! target's era): `Partition::Partition`, `GetBox`, `GetNearbyBalls`
//! (`destiny/Partition.cpp`), `Box::Box` and `Box::SetParent` (`destiny/Box.cpp`) and
//! `Ballpark::InsertBallInBoxes` (`destiny/Ballpark.cpp:1635-1872`). Checked against
//! the target destiny.dll: the constructor (0x10032540: 8 levels, a 15 m unit, 0.25),
//! `GetBox(radius, position)` (0x10032980: 3.0), `InsertBallInBoxes` (0x1001f0b0) and
//! `GetNearbyBalls` (0x10032f90).
//!
//! Space is cut into 8 levels of cubic boxes, each a quarter the width of the level
//! above (245,760 m at the top, 15 m at the bottom); a box's parent is the box of
//! the level above holding it (`ix >> 2`). A ball sits at the finest level whose
//! width is at least three times its radius inflated by one tick's travel, in the
//! box holding its centre and the neighbours its plain radius reaches (per axis and
//! their diagonal combinations); a top-level ball wider than a top box sits in all
//! 26 neighbours. Another ball is near it when one of their boxes holds, or is held
//! by, one of the other's: `GetNearbyBalls` gathers every ancestor of the ball's
//! boxes, the boxes themselves and everything beneath them.
//!
//! The order it gathers them in matters: `Potential` can keep a different push when
//! two contacts come in the other order. It follows Destiny's containers, MSVC 2010
//! `stdext::hash_set`s (`Ordered`): a ball's boxes (hashed by key, 0x1002c2c0) and a
//! box's balls (hashed by id, 0x1002d9e0). One order cannot be followed: a box keeps
//! its child boxes hashed by their addresses in that process's memory (0x1002c760),
//! so it differs between two clients too, as CCP recorded when sorting it in 2019
//! (`62c0f0b`). Here a box's children keep the order they came in, which is that
//! set's own order whenever no two of them share a bucket.
use crate::GridMap;

pub type Vector = [f64; 3];
/// A box's grid coordinates within its level.
pub type Key = (i64, i64, i64);

/// The partition's levels (`mNumberOfLevels`).
pub const LEVELS: usize = 8;
/// The finest box's width (`mGridUnit`).
const GRID_UNIT: f64 = 15.0;
/// `bigbox`: the top level's box width, `(1 << 2*LEVELS) * GRID_UNIT * 0.25`.
const TOP_WIDTH: f64 = (1u64 << (2 * LEVELS)) as f64 * GRID_UNIT * 0.25;
/// A ball sits at the finest level at least this many of its radii wide (0x10063fe0).
const RADII_PER_BOX: f64 = 3.0;

/// The width of a box at `level` (`mLevelWidth`).
pub const fn width(level: usize) -> f64 {
    TOP_WIDTH / (1u64 << (2 * level)) as f64
}
/// The boxes along each axis at `level` (`mLevelGrid`, `1 << (2*i - 2*LEVELS + 44)`).
pub const fn grid(level: usize) -> i64 {
    1 << (2 * level + 44 - 2 * LEVELS)
}
/// The box at `level` holding `position` (`GetBox`), clamped to the grid (`Key`).
pub fn key(level: usize, position: Vector) -> Key {
    let w = width(level);
    let fac = 1.0 / w;
    let n = grid(level);
    let half = 0.5 * w * n as f64;
    let k = |v: f64| (((v + half) * fac) as i64).clamp(0, n - 1);
    (k(position[0]), k(position[1]), k(position[2]))
}
/// The lower face of box `index` at `level` along one axis (`Box::lo`).
pub fn low(level: usize, index: i64) -> f64 {
    let w = width(level);
    index as f64 * w - w * grid(level) as f64 * 0.5
}
/// The level a ball of this (inflated) radius sits at (`GetBox`, 0x100329a3-0x100329fe).
fn level_for(radius: f64) -> usize {
    let mut level = 0;
    for i in 0..LEVELS {
        if radius * RADII_PER_BOX > width(i) {
            break;
        }
        level = i;
    }
    level
}
/// The neighbouring box along each axis, clamped to the grid (`Key::Clamp`).
fn offset(level: usize, k: Key, by: [i64; 3]) -> Key {
    let n = grid(level);
    ((k.0 + by[0]).clamp(0, n - 1), (k.1 + by[1]).clamp(0, n - 1), (k.2 + by[2]).clamp(0, n - 1))
}
/// Where a ball sits (`InsertBallInBoxes`, 0x1001f2e7-0x1001f34f): its level, the box
/// holding its centre and the neighbours its radius reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Spot {
    level: u8,
    centre: Key,
    reach: Reach,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Reach {
    /// -1, 0 or 1 along each axis: the neighbour across a face the radius crosses.
    Faces([i8; 3]),
    /// A top-level ball wider than a top box sits in all 26 neighbours.
    Every,
}

impl Spot {
    /// A ball of `radius` centred at `position`, sitting at `level`.
    pub fn at(level: usize, position: Vector, radius: f64) -> Self {
        let centre = key(level, position);
        if level == 0 && radius * 2.0 > width(0) {
            return Self { level: 0, centre, reach: Reach::Every };
        }
        let c = [centre.0, centre.1, centre.2];
        let reach = [0, 1, 2].map(|q| {
            if low(level, c[q]) + radius - position[q] > 0.0 {
                -1
            } else if low(level, c[q] + 1) - radius - position[q] < 0.0 {
                1
            } else {
                0
            }
        });
        Self { level: level as u8, centre, reach: Reach::Faces(reach) }
    }
    pub fn level(&self) -> usize {
        usize::from(self.level)
    }
    /// The boxes in the order `InsertBallInBoxes` enters them: the centre's first, then
    /// the neighbours along each axis reached (x, y, z) and their diagonal combinations
    /// where every named axis is reached (xy, xz, yz, xyz).
    pub fn keys(&self) -> Vec<Key> {
        let level = self.level();
        let mut keys = vec![self.centre];
        match self.reach {
            Reach::Every => {
                for x in -1..=1 {
                    for y in -1..=1 {
                        for z in -1..=1 {
                            if (x, y, z) != (0, 0, 0) {
                                keys.push(offset(level, self.centre, [x, y, z]));
                            }
                        }
                    }
                }
            }
            Reach::Faces(reach) => {
                for mask in [0b001u8, 0b010, 0b100, 0b011, 0b101, 0b110, 0b111] {
                    let axes = [0, 1, 2].map(|q| mask & (1 << q) != 0);
                    if (0..3).all(|q| !axes[q] || reach[q] != 0) {
                        let by = [0, 1, 2].map(|q| if axes[q] { i64::from(reach[q]) } else { 0 });
                        keys.push(offset(level, self.centre, by));
                    }
                }
            }
        }
        keys
    }
}
/// The box a level up that holds box `k` (`Box::SetParent`).
fn parent(k: Key) -> Key {
    (k.0 >> 2, k.1 >> 2, k.2 >> 2)
}

/// `stdext::hash_compare::operator()` of MSVC 2010 (0x1002c2db-0x1002c302).
fn scramble(value: u32) -> u32 {
    let value = (value ^ 0xdead_beef) & 0x7fff_ffff;
    let mixed = 16_807 * (value % 127_773) as i32 - 2_836 * (value / 127_773) as i32;
    (if mixed < 0 { mixed + i32::MAX } else { mixed }) as u32
}
/// `BallPtrHasher`: a ball hashes by the low half of its id.
fn ball_hash(id: i64) -> u32 {
    scramble(id as u32)
}
/// `BoxPtrHasher`: a box hashes by its key, scrambled twice (`Key::operator size_t`).
fn box_hash(level: usize, k: Key) -> u32 {
    let mixed = (k.0 << 3).wrapping_add(k.1 << 2).wrapping_add(k.2 << 1).wrapping_add(grid(level));
    scramble(scramble(mixed as u32))
}

/// The buckets an MSVC 2010 hash set starts with (`min_buckets`, 0x1002c407).
const MIN_BUCKETS: usize = 8;
/// How many times its buckets multiply once it holds more than one element each
/// (0x10029560).
const BUCKET_GROWTH: usize = 8;

/// The order of an MSVC 2010 `stdext::hash_set` (insert 0x10029210): the buckets in
/// the order they were first filled, each bucket's elements ascending.
struct Ordered<T> {
    entries: Vec<Entry<T>>,
    buckets: Vec<Bucket>,
    /// How many buckets have been filled, the turn the next one takes.
    filled: u64,
}
struct Entry<T> {
    /// The turn its bucket was filled.
    turn: u64,
    hash: u32,
    value: T,
}
#[derive(Clone, Copy, Default)]
struct Bucket {
    turn: u64,
    held: u32,
}

impl<T: Ord + Copy> Ordered<T> {
    fn new() -> Self {
        Self { entries: Vec::new(), buckets: vec![Bucket::default(); MIN_BUCKETS], filled: 0 }
    }
    fn bucket(&self, hash: u32) -> usize {
        hash as usize & (self.buckets.len() - 1)
    }
    fn find(&self, turn: u64, value: T) -> Result<usize, usize> {
        self.entries.binary_search_by(|e| (e.turn, e.value).cmp(&(turn, value)))
    }
    fn enter(&mut self, hash: u32) -> u64 {
        let bucket = self.bucket(hash);
        let bucket = &mut self.buckets[bucket];
        if bucket.held == 0 {
            bucket.turn = self.filled;
            self.filled += 1;
        }
        bucket.held += 1;
        bucket.turn
    }
    /// Add an element, unless it is already there.
    fn insert(&mut self, hash: u32, value: T) {
        let bucket = self.buckets[self.bucket(hash)];
        if bucket.held > 0 && self.find(bucket.turn, value).is_ok() {
            return;
        }
        let turn = self.enter(hash);
        let at = self.find(turn, value).unwrap_or_else(|at| at);
        self.entries.insert(at, Entry { turn, hash, value });
        if self.entries.len() > self.buckets.len() {
            // Every element goes in again, in the order they stood.
            self.buckets = vec![Bucket::default(); self.buckets.len() * BUCKET_GROWTH];
            self.filled = 0;
            for i in 0..self.entries.len() {
                self.entries[i].turn = self.enter(self.entries[i].hash);
            }
            self.entries.sort_unstable_by_key(|e| (e.turn, e.value));
        }
    }
    fn remove(&mut self, hash: u32, value: T) {
        let bucket = self.bucket(hash);
        if self.buckets[bucket].held > 0
            && let Ok(at) = self.find(self.buckets[bucket].turn, value)
        {
            self.entries.remove(at);
            self.buckets[bucket].held -= 1;
        }
    }
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    fn iter(&self) -> impl Iterator<Item = T> + '_ {
        self.entries.iter().map(|e| e.value)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Cell {
    level: u8,
    key: Key,
}

/// A box with a ball in it or beneath it (`Box`).
struct Node {
    cell: Cell,
    parent: Option<usize>,
    children: Vec<usize>,
    balls: Ordered<(i64, usize)>,
}

/// A ball's place: where it sits, and its boxes in the order `GetNearbyBalls` visits
/// them (`mBoxes`).
struct Placed {
    spot: Spot,
    boxes: Vec<usize>,
}

/// Values in numbered slots, the number of a removed one reused.
struct Slots<T> {
    slots: Vec<Option<T>>,
    free: Vec<usize>,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self { slots: Vec::new(), free: Vec::new() }
    }
}
impl<T> Slots<T> {
    fn add(&mut self, value: T) -> usize {
        if let Some(slot) = self.free.pop() {
            self.slots[slot] = Some(value);
            return slot;
        }
        self.slots.push(Some(value));
        self.slots.len() - 1
    }
    fn take(&mut self, slot: usize) -> Option<T> {
        let value = self.slots[slot].take()?;
        self.free.push(slot);
        Some(value)
    }
    fn get(&self, slot: usize) -> &T {
        self.slots[slot].as_ref().expect("a filled slot")
    }
    fn get_mut(&mut self, slot: usize) -> &mut T {
        self.slots[slot].as_mut().expect("a filled slot")
    }
}

/// What a walk through the partition has already visited (`mHandled`), kept between
/// walks.
#[derive(Default)]
pub struct Walk {
    turn: u32,
    balls: Vec<u32>,
    boxes: Vec<u32>,
}

impl Walk {
    fn begin(&mut self, partition: &Partition) {
        self.turn = self.turn.wrapping_add(1);
        if self.turn == 0 {
            self.balls.fill(0);
            self.boxes.fill(0);
            self.turn = 1;
        }
        let grow = |marks: &mut Vec<u32>, to: usize| marks.resize(marks.len().max(to), 0);
        grow(&mut self.balls, partition.balls.slots.len());
        grow(&mut self.boxes, partition.boxes.slots.len());
    }
    /// Whether this walk visits a ball or box for the first time.
    fn first(turn: u32, mark: &mut u32) -> bool {
        std::mem::replace(mark, turn) != turn
    }
}

/// The boxes every ball sits in, and the balls and boxes in every box.
#[derive(Default)]
pub struct Partition {
    /// Each ball's slot in `balls`.
    placed: GridMap<i64, usize>,
    balls: Slots<Placed>,
    /// Each box's slot in `boxes`.
    cells: GridMap<Cell, usize>,
    boxes: Slots<Node>,
}

impl Partition {
    pub fn new() -> Self {
        Self::default()
    }
    /// `InsertBallInBoxes`: the level fits `radius` inflated by `dt * speed`, the
    /// distance the ball moves in one tick; the neighbours follow its plain radius.
    pub fn insert(&mut self, ball: i64, position: Vector, speed: f64, radius: f32, dt: f64) {
        let level = level_for(dt * speed + f64::from(radius));
        let spot = Spot::at(level, position, f64::from(radius));
        let slot = self.placed.get(&ball).copied();
        if slot.is_some_and(|slot| self.balls.get(slot).spot == spot) {
            return; // the same configuration (InsertBallInBoxes' early return)
        }
        // Its new box is made before it leaves the old ones, so their parents last.
        self.box_at(Cell { level: spot.level, key: spot.centre });
        let slot = match slot {
            Some(slot) => {
                self.leave(ball, slot);
                slot
            }
            None => {
                let slot = self.balls.add(Placed { spot, boxes: Vec::new() });
                self.placed.insert(ball, slot);
                slot
            }
        };
        let mut boxes = std::mem::take(&mut self.balls.get_mut(slot).boxes);
        if spot.reach == Reach::Faces([0; 3]) {
            // Only one box, so no temporary neighbour list or hash
            // ordering is needed. Leaving can have pruned the old box.
            let at = self.box_at(Cell { level: spot.level, key: spot.centre });
            self.boxes.get_mut(at).balls.insert(ball_hash(ball), (ball, slot));
            boxes.push(at);
        } else {
            let mut order = Ordered::new();
            for key in spot.keys() {
                let at = self.box_at(Cell { level: spot.level, key });
                self.boxes.get_mut(at).balls.insert(ball_hash(ball), (ball, slot));
                order.insert(box_hash(level, key), (key, at));
            }
            boxes.extend(order.iter().map(|(_, at)| at));
        }
        *self.balls.get_mut(slot) = Placed { spot, boxes };
    }
    pub fn remove(&mut self, ball: i64) {
        if let Some(slot) = self.placed.remove(&ball) {
            self.leave(ball, slot);
            self.balls.take(slot);
        }
    }
    /// Where a ball sits.
    pub fn spot(&self, ball: i64) -> Option<Spot> {
        self.placed.get(&ball).map(|&slot| self.balls.get(slot).spot)
    }
    /// The box at `cell`, made along with its ancestors if it is not there (`GetBox`).
    fn box_at(&mut self, cell: Cell) -> usize {
        if let Some(&at) = self.cells.get(&cell) {
            return at;
        }
        let above = (cell.level > 0).then(|| self.box_at(Cell { level: cell.level - 1, key: parent(cell.key) }));
        let at = self.boxes.add(Node { cell, parent: above, children: Vec::new(), balls: Ordered::new() });
        if let Some(above) = above {
            self.boxes.get_mut(above).children.push(at);
        }
        self.cells.insert(cell, at);
        at
    }
    /// Take a ball out of its boxes (`Ball::DeleteBallFromBoxes`).
    fn leave(&mut self, ball: i64, slot: usize) {
        let mut boxes = std::mem::take(&mut self.balls.get_mut(slot).boxes);
        for at in boxes.drain(..) {
            self.boxes.get_mut(at).balls.remove(ball_hash(ball), (ball, slot));
            self.prune(at);
        }
        self.balls.get_mut(slot).boxes = boxes;
    }
    /// Drop a box holding nothing, and then its parent if that now holds nothing.
    fn prune(&mut self, mut at: usize) {
        loop {
            let node = self.boxes.get(at);
            if !node.children.is_empty() || !node.balls.is_empty() {
                return;
            }
            let node = self.boxes.take(at).expect("a filled slot");
            self.cells.remove(&node.cell);
            let Some(above) = node.parent else { return };
            self.boxes.get_mut(above).children.retain(|&child| child != at);
            at = above;
        }
    }
    /// The balls near `ball` (`GetNearbyBalls`' box walk, before its filters), itself
    /// among them, in the order the walk meets them: for each box it sits in, those in
    /// the box's ancestors, nearest first; those in the boxes beneath it, the deepest
    /// first; and those in the box itself. The same for every ball at one `Spot`.
    pub fn near(&self, ball: i64, walk: &mut Walk, out: &mut Vec<i64>) {
        out.clear();
        let Some(&slot) = self.placed.get(&ball) else { return };
        walk.begin(self);
        for &at in &self.balls.get(slot).boxes {
            let node = self.boxes.get(at);
            let mut above = node.parent;
            // An ancestor already visited had its own ancestors visited after it.
            while let Some(at) = above
                && Walk::first(walk.turn, &mut walk.boxes[at])
            {
                let node = self.boxes.get(at);
                Self::gather(node, walk, out);
                above = node.parent;
            }
            self.gather_beneath(node, walk, out);
            Self::gather(node, walk, out);
        }
    }
    /// `ExplodeChildren`.
    fn gather_beneath(&self, node: &Node, walk: &mut Walk, out: &mut Vec<i64>) {
        for &child in &node.children {
            let child = self.boxes.get(child);
            self.gather_beneath(child, walk, out);
            Self::gather(child, walk, out);
        }
    }
    fn gather(node: &Node, walk: &mut Walk, out: &mut Vec<i64>) {
        out.extend(
            node.balls.iter().filter(|&(_, slot)| Walk::first(walk.turn, &mut walk.balls[slot])).map(|(ball, _)| ball),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn centre_of(level: usize, k: Key) -> Vector {
        let c = |i| low(level, i) + width(level) * 0.5;
        [c(k.0), c(k.1), c(k.2)]
    }
    /// The balls near `ball`, in the order the walk meets them.
    fn walked(p: &Partition, ball: i64) -> Vec<i64> {
        let mut out = Vec::new();
        p.near(ball, &mut Walk::default(), &mut out);
        out.retain(|&b| b != ball);
        out
    }
    /// The balls near `ball`, in id order.
    fn near(p: &Partition, ball: i64) -> Vec<i64> {
        let mut out = walked(p, ball);
        out.sort_unstable();
        out
    }
    fn boxes(level: usize, position: Vector, radius: f64) -> Vec<Key> {
        Spot::at(level, position, radius).keys()
    }

    #[test]
    fn the_grid_matches_the_target() {
        let widths: Vec<f64> = (0..LEVELS).map(width).collect();
        assert_eq!(widths, [245_760.0, 61_440.0, 15_360.0, 3_840.0, 960.0, 240.0, 60.0, 15.0]);
        assert_eq!(grid(0), 1 << 28);
        assert_eq!(grid(7), 1 << 42);
        // Every level's grid spans the same space, so a box's parent is `ix >> 2`.
        for level in 1..LEVELS {
            for p in [[0.0, 0.0, 0.0], [-0.01, 12_345.6, -98_765.4], [1.5e11, -2.0e10, 7.0e9]] {
                assert_eq!(parent(key(level, p)), key(level - 1, p));
            }
        }
        // A ball sits where three radii fit a box.
        assert_eq!(level_for(5.0), 7);
        assert_eq!(level_for(5.01), 6);
        assert_eq!(level_for(250.0), 4);
        assert_eq!(level_for(3_532.0), 2);
        assert_eq!(level_for(6.0e6), 0);
    }

    #[test]
    fn leaving_a_shared_face_for_a_single_cell_clears_the_old_boxes() {
        let mut partition = Partition::new();
        let level = level_for(100.);
        let cell = key(level, [0.; 3]);
        let a = centre_of(level, cell);
        let b = centre_of(level, offset(level, cell, [1, 0, 0]));
        let crossing = [low(level, cell.0 + 1) - 1., a[1], a[2]];
        partition.insert(1, a, 0., 100., 1.);
        partition.insert(2, b, 0., 100., 1.);
        for _ in 0..16 {
            for (position, neighbours) in [
                (a, vec![1]), (crossing, vec![1, 2]), (b, vec![2]), (crossing, vec![1, 2]),
            ] {
                partition.insert(3, position, 0., 100., 1.);
                assert_eq!(near(&partition, 3), neighbours);
                for fixed in [1, 2] {
                    assert_eq!(near(&partition, fixed).contains(&3), neighbours.contains(&fixed));
                }
            }
            partition.remove(3);
            assert!(near(&partition, 1).is_empty());
            assert!(near(&partition, 2).is_empty());
        }
        partition.remove(1);
        partition.remove(2);
        assert!(partition.cells.is_empty());
    }

    #[test]
    fn a_ball_sits_in_the_neighbours_its_radius_reaches() {
        let level = 4;
        let here = centre_of(level, key(level, [0.0; 3]));
        let k = key(level, here);
        assert_eq!(boxes(level, here, 100.0), [k]);
        // Near the upper x face and the lower y face: x, y and their corner.
        let edge = [low(level, k.0 + 1) - 50.0, low(level, k.1) + 50.0, here[2]];
        assert_eq!(
            boxes(level, edge, 100.0),
            [k, (k.0 + 1, k.1, k.2), (k.0, k.1 - 1, k.2), (k.0 + 1, k.1 - 1, k.2)]
        );
        // A top-level ball wider than a top box sits in all 27.
        assert_eq!(boxes(0, [0.0; 3], 200_000.0).len(), 27);
    }

    #[test]
    fn balls_are_near_only_through_shared_boxes_or_their_ancestors() {
        let mut p = Partition::new();
        let level = 4;
        let here = centre_of(level, key(level, [0.0; 3]));
        // Two ships in one 960 m box, a third one box along x.
        p.insert(1, here, 0.0, 100.0, 1.0);
        p.insert(2, [here[0] + 300.0, here[1], here[2]], 0.0, 100.0, 1.0);
        p.insert(3, [here[0] + 960.0, here[1], here[2]], 0.0, 100.0, 1.0);
        assert_eq!(near(&p, 1), [2]);
        assert_eq!(near(&p, 3), Vec::<i64>::new());
        // A gate (level 2) over them all is near each, and each is near it.
        p.insert(4, here, 0.0, 3_532.0, 1.0);
        assert_eq!(near(&p, 1), [2, 4]);
        assert_eq!(near(&p, 3), [4]);
        assert_eq!(near(&p, 4), [1, 2, 3]);
        // Speed inflates the level: ship 3 at 1 km/s sits a level up, over ship 1's box.
        p.insert(3, [here[0] + 960.0, here[1], here[2]], 1_000.0, 100.0, 1.0);
        assert_eq!(near(&p, 1), [2, 3, 4]);
        // A planet far bigger than a top box is near only what its 27 top boxes hold.
        p.insert(5, [here[0] + 2.0e6, here[1], here[2]], 0.0, 6.0e6, 1.0);
        assert!(!near(&p, 1).contains(&5), "8 top boxes away");
        p.insert(5, [here[0] + 300_000.0, here[1], here[2]], 0.0, 6.0e6, 1.0);
        assert!(near(&p, 1).contains(&5));
        p.remove(2);
        assert_eq!(near(&p, 1), [3, 4, 5]);
    }

    #[test]
    fn a_hash_set_keeps_the_targets_order() {
        for (value, hash) in [(0, 1_624_403_320), (1, 1_624_386_513), (u32::MAX, 523_080_327), (90_000_001, 675_254_506)] {
            assert_eq!(scramble(value), hash);
        }
        let order = |ids: &[i64]| {
            let mut set = Ordered::new();
            for &id in ids {
                set.insert(ball_hash(id), id);
            }
            set.iter().collect::<Vec<_>>()
        };
        // Eight buckets to start with: elements stand in the order they came...
        assert_eq!(order(&[3, 2, 1]), [3, 2, 1]);
        // ...beside any that share their bucket, as 1, 9, 17 and 25 do and 2 and 10 do.
        assert_eq!(order(&[9, 2, 1, 25, 10, 17]), [1, 9, 17, 25, 2, 10]);
        // The ninth shares a bucket, then all nine go into 64 in the order they stood.
        let ninth = order(&[90_000_001, 90_000_002, 90_000_003, 90_000_004, 90_000_005, 90_000_006, 90_000_007, 90_000_008, 90_000_009]);
        assert_eq!(ninth[..3], [90_000_001, 90_000_009, 90_000_002]);
        // A bucket emptied and filled again stands last; adding twice adds once.
        let mut set = Ordered::new();
        for id in [1, 2, 9, 2] {
            set.insert(ball_hash(id), id);
        }
        for id in [1, 9, 9] {
            set.remove(ball_hash(id), id);
        }
        set.insert(ball_hash(1), 1);
        assert_eq!(set.iter().collect::<Vec<_>>(), [2, 1]);
    }

    #[test]
    fn a_walk_meets_the_bigger_balls_first_then_the_smaller_then_its_own_box() {
        let here = centre_of(4, key(4, [0.0; 3]));
        // Ball 5 and its box mate 1 at level 4; 7 (level 2) and 9 (level 3) over them;
        // 2 and 3 (levels 6 and 5) beneath.
        let place = [(5, 100.0), (1, 100.0), (7, 3_532.0), (9, 600.0), (2, 20.0), (3, 50.0)];
        let mut p = Partition::new();
        for (ball, radius) in place {
            p.insert(ball, here, 0.0, radius, 1.0);
        }
        assert_eq!(p.spot(7).unwrap().level(), 2);
        assert_eq!(p.spot(9).unwrap().level(), 3);
        assert_eq!(p.spot(3).unwrap().level(), 5);
        assert_eq!(p.spot(2).unwrap().level(), 6);
        assert_eq!(walked(&p, 5), [9, 7, 2, 3, 1]);
        // Every ball gone, no box is left.
        for (ball, _) in place {
            p.remove(ball);
        }
        assert!(p.cells.is_empty() && p.placed.is_empty());
        assert!(p.boxes.slots.iter().all(Option::is_none) && p.balls.slots.iter().all(Option::is_none));
    }
}
