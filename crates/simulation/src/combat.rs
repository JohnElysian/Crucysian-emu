//! Pure combat arithmetic for one solar system: lock time, turret accuracy and quality,
//! missile application, layered damage and the two random sources. No I/O, no clock and
//! no hidden state: the system task owns ordering and supplies every input.
//!
//! Evidence. Lock time is the target client's own `GetScanSpeed` (00028:1268-1294).
//! Turret accuracy is Destiny's `GetAccuracy` (2014 Carbon `Ballpark.cpp:3427-3488`,
//! the same arithmetic as the Crucible `destiny.dll` 0x100224d0-0x100226f5).
//! `WichmannHill` is the client's stdlib generator (01604:326-352), which godma replays
//! for electronic-warfare cycles (00109:1286-1477). The hit-quality roll, missile
//! application and damage layering are period rules taken from Continuum
//! (`server/crates/axiom/src/combat.rs` at `e49d8e00`, labelled where used): they are
//! not in the client.
use crate::destiny::Vector;

/// The client's lock-time numerator in milliseconds (00028:1290).
const LOCK_TIME_NUMERATOR_MS: f64 = 40_000_000.0;

/// Milliseconds to lock a target: `40,000,000 / scanResolution / asinh(sig)^2`, with the
/// client's own `asinh` spelling (00028:1290). The client caps only its display at
/// 180 s (00028:1294); the server holds the real time. `None` for a zero or invalid
/// scan resolution or signature (the client then falls back to a logged default).
pub fn lock_time_ms(scan_resolution: f64, signature_radius: f64) -> Option<f64> {
    if !(scan_resolution > 0.0 && signature_radius > 0.0) {
        return None;
    }
    let asinh = (signature_radius + (signature_radius * signature_radius + 1.0).sqrt()).ln();
    let ms = LOCK_TIME_NUMERATOR_MS / scan_resolution / (asinh * asinh);
    ms.is_finite().then_some(ms)
}

/// One end of a shot: a ball's position, velocity and radius after the Evolve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotEnd {
    pub position: Vector,
    pub velocity: Vector,
    pub radius: f64,
}

/// The shooter's evaluated turret numbers and the target's signature.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TurretNumbers {
    pub optimal: f64,
    pub falloff: f64,
    pub tracking: f64,
    pub optimal_signature_radius: f64,
    pub target_signature_radius: f64,
}

/// Chance to hit, exactly as Destiny's `GetAccuracy` (Ballpark.cpp:3427-3488): zero
/// tracking, signature or falloff, or coincident centres, give 0; otherwise
/// `2^-((optSig / (tracking x sig))^2 x w^2 + ((shortDist - optimal) / falloff)^2)`, the
/// range term only beyond optimal, `w^2` the squared angular speed of the relative velocity.
pub fn turret_chance(src: ShotEnd, dst: ShotEnd, turret: TurretNumbers) -> f64 {
    if turret.optimal < 0.0
        || turret.tracking == 0.0
        || turret.target_signature_radius == 0.0
        || turret.falloff == 0.0
    {
        return 0.0;
    }
    let radial = sub(dst.position, src.position);
    let dist = dot(radial, radial).sqrt();
    let short_dist = (dist - dst.radius - src.radius).max(0.0);
    if dist == 0.0 {
        return 0.0;
    }
    let combined = sub(dst.velocity, src.velocity);
    let radial_speed = dot(combined, radial) / dist;
    let speed2 = (dot(combined, combined) - radial_speed * radial_speed) / (dist * dist);
    let mut exponent =
        turret.optimal_signature_radius / (turret.tracking * turret.target_signature_radius);
    exponent *= -exponent * speed2;
    if short_dist > turret.optimal {
        let beyond = short_dist - turret.optimal;
        exponent -= beyond * beyond / (turret.falloff * turret.falloff);
    }
    2f64.powf(exponent)
}

/// A roll below this is a wrecking shot (period rule, Continuum `combat.rs:108-114`).
const WRECKING_ROLL: f64 = 0.01;
/// A wrecking shot's damage multiplier (period rule, same source).
pub const WRECKING_MULTIPLIER: f64 = 3.0;
/// A normal hit's multiplier is the roll plus this (period rule, same source).
const QUALITY_OFFSET: f64 = 0.49;

/// The damage multiplier of one turret shot from one uniform `roll` in `[0, 1)`: a miss
/// (0) when `roll >= chance`, a wrecking shot below 1 %, otherwise `roll + 0.49`. Period
/// rule (Continuum `server/crates/axiom/src/combat.rs:108-114`, labelled).
pub fn turret_multiplier(chance: f64, roll: f64) -> f64 {
    if roll >= chance {
        0.0
    } else if roll < WRECKING_ROLL {
        WRECKING_MULTIPLIER
    } else {
        roll + QUALITY_OFFSET
    }
}

/// The `AttackHitN` grade (1..=6) the client's combat log and turret visuals read
/// (00109:274-291); `None` for a miss (`AttackMiss1`). The bucket edges are not in the
/// client: a reconstruction from Continuum's labelled table.
pub fn hit_grade(multiplier: f64) -> Option<u8> {
    const EDGES: [(f64, u8); 5] = [(3.0, 6), (1.2, 5), (1.0, 4), (0.85, 3), (0.65, 2)];
    if multiplier <= 0.0 {
        return None;
    }
    Some(EDGES.iter().find(|(edge, _)| multiplier >= *edge).map_or(1, |(_, grade)| *grade))
}

/// The missile's charge numbers and the target's signature and speed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MissileNumbers {
    /// `aoeCloudSize` (654).
    pub explosion_radius: f64,
    /// `aoeVelocity` (653).
    pub explosion_velocity: f64,
    /// `aoeDamageReductionFactor` (1353).
    pub reduction_factor: f64,
    /// `aoeDamageReductionSensitivity` (1354).
    pub reduction_sensitivity: f64,
    pub target_signature_radius: f64,
    pub target_speed: f64,
}

/// Fraction of a missile's damage applied:
/// `min(1, S/E, (S x Ve / (E x Vt))^(ln drf / ln drs))`. Period rule (Continuum
/// `server/crates/axiom/src/combat.rs:126-141, 160-166`, labelled); the two-attribute
/// exponent is the Crucible data shape. Invalid data (non-positive radius, a reduction
/// pair that gives no positive exponent) applies nothing.
pub fn missile_factor(m: MissileNumbers) -> f64 {
    if !(m.explosion_radius > 0.0 && m.target_signature_radius >= 0.0) {
        return 0.0;
    }
    let exponent = m.reduction_factor.ln() / m.reduction_sensitivity.ln();
    if !(exponent.is_finite() && exponent > 0.0) {
        return 0.0;
    }
    let mut factor = (m.target_signature_radius / m.explosion_radius).min(1.0);
    if m.target_speed > 0.0 {
        let velocity = m.explosion_velocity * m.target_signature_radius
            / (m.explosion_radius * m.target_speed);
        factor = factor.min(velocity.powf(exponent));
    }
    if factor.is_finite() { factor.max(0.0) } else { 0.0 }
}

/// Raw damage by type, in the client's order: EM, explosive, kinetic, thermal.
pub type Damage = [f64; 4];

/// One ship's damage layers: what each can still absorb and its resonances.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layers {
    pub shield: f64,
    pub armor: f64,
    pub hull: f64,
    pub shield_resonance: Damage,
    pub armor_resonance: Damage,
    pub hull_resonance: Damage,
}

/// What one hit took from each layer, in hit points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Applied {
    pub shield: f64,
    pub armor: f64,
    pub hull: f64,
}
impl Applied {
    pub fn total(&self) -> f64 {
        self.shield + self.armor + self.hull
    }
}

/// One layer: it absorbs the resonated damage if it can, else empties and passes on
/// `raw x (1 - remaining/effective)` to the next. Period rule (Continuum
/// `server/crates/axiom/src/combat.rs:48-63`, labelled); no shield or armor leak.
fn layer(remaining: f64, raw: Damage, resonance: Damage) -> (f64, Damage) {
    let effective: f64 = (0..4).map(|i| raw[i] * resonance[i]).sum();
    if remaining <= 0.0 || effective <= 0.0 {
        return (0.0, if remaining <= 0.0 { raw } else { [0.0; 4] });
    }
    if effective < remaining && remaining - effective > 8.0 * f64::EPSILON * remaining {
        return (effective, [0.0; 4]);
    }
    // Subtract in hit points before scaling each damage type. Rounding a
    // fraction close to one before the subtraction can leave a lethal hit short.
    let overflow = (effective - remaining).max(0.0);
    (remaining, raw.map(|d| d / effective * overflow))
}

/// Shield, then armor, then hull. Negative or non-finite inputs count as zero.
pub fn apply_layers(layers: &Layers, raw: Damage) -> Applied {
    let raw = raw.map(|d| if d.is_finite() { d.max(0.0) } else { 0.0 });
    let (shield, raw) = layer(layers.shield, raw, layers.shield_resonance);
    let (armor, raw) = layer(layers.armor, raw, layers.armor_resonance);
    let (hull, _) = layer(layers.hull, raw, layers.hull_resonance);
    Applied { shield, armor, hull }
}

/// The client's `random.WichmannHill` (01604:326-352), seeded by setting `_seed`
/// directly, as godma does for electronic-warfare repeaters (00109:1286-1477).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WichmannHill {
    pub seed: (i64, i64, i64),
}
/// The three moduli (01604:348-350).
pub const WICHMANN_HILL_MODULI: (i64, i64, i64) = (30_269, 30_307, 30_323);
impl WichmannHill {
    pub fn new(seed: (i64, i64, i64)) -> Self {
        Self { seed }
    }
    /// `random()`: one step of the three generators (01604:346-352).
    pub fn random(&mut self) -> f64 {
        let (m1, m2, m3) = WICHMANN_HILL_MODULI;
        let (x, y, z) = self.seed;
        let (x, y, z) = ((171 * x).rem_euclid(m1), (172 * y).rem_euclid(m2), (170 * z).rem_euclid(m3));
        self.seed = (x, y, z);
        (x as f64 / m1 as f64 + y as f64 / m2 as f64 + z as f64 / m3 as f64) % 1.0
    }
}

/// One cycle of an electronic-warfare effect as godma's `EffectRepeater` judges it
/// (`CheckApplyModifiers`, 00109:1398-1420). `range_chance`, `electronic_chance` and
/// `propulsion_chance` are the effect's own columns; `range` the source's surface
/// distance to the target (`DistanceBetween`, never below 0, 00318:832-838) with
/// the module's range and falloff, None when the effect has no range or falloff
/// attribute; `electronic` and `propulsion` the module's attack values paired with
/// the target's matching defences (00109:998-1005).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EwCycle<'a> {
    pub range_chance: bool,
    pub electronic_chance: bool,
    pub propulsion_chance: bool,
    pub range: Option<EwRange>,
    pub electronic: &'a [(f64, f64)],
    pub propulsion: &'a [(f64, f64)],
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EwRange {
    pub distance: f64,
    pub max_range: f64,
    pub falloff: f64,
}
/// Whether the cycle lands: three draws every cycle whatever is used (v1 range, v2
/// electronic, v3 propulsion), each test run only while none has failed, and an
/// effect with none of the three chances never lands (the client's `None` is
/// false, 00109:1360-1362).
pub fn ew_cycle_lands(rng: &mut WichmannHill, cycle: &EwCycle) -> bool {
    let (v1, v2, v3) = (rng.random(), rng.random(), rng.random());
    let mut success = None;
    if cycle.range_chance {
        success = Some(true);
        if let Some(r) = cycle.range
            && r.distance > r.max_range
        {
            let over = r.distance - r.max_range;
            let chance = 2.0_f64.powf(-(over * over) / (r.falloff * r.falloff));
            success = Some(v1 <= chance);
        }
    }
    if cycle.electronic_chance && success != Some(false) {
        success = Some(attack_beats_defence(cycle.electronic, v2));
    }
    if cycle.propulsion_chance && success != Some(false) {
        success = Some(attack_beats_defence(cycle.propulsion, v3));
    }
    success == Some(true)
}
/// `CheckAttackDefenseStrengths` (00109:1449-1470): among attacks of at least 1,
/// the highest matching defence (on a tie the higher attack) decides; a defence of
/// 0 always loses, else the attack wins with chance `attack / defence`. No attack of
/// at least 1 wins.
pub fn attack_beats_defence(pairs: &[(f64, f64)], roll: f64) -> bool {
    let mut best: Option<(f64, f64)> = None;
    for &(attack, defence) in pairs {
        if attack < 1.0 {
            continue;
        }
        match best {
            None => best = Some((attack, defence)),
            Some((a, d)) if defence > d || (defence == d && attack > a) => best = Some((attack, defence)),
            Some(_) => {}
        }
    }
    match best {
        None => true,
        Some((_, defence)) if defence == 0.0 => true,
        Some((attack, defence)) => roll <= attack / defence,
    }
}

/// The server's own combat dice (turret rolls, drops, seeds): SplitMix64, seeded once
/// per system from the OS. Not the client's generator and never sent to it.
#[derive(Clone, Debug)]
pub struct CombatRng {
    state: u64,
}
impl CombatRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `[0, 1)` from the top 53 bits.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }
    /// Uniform in `[low, high)`; `low` when the range is empty.
    pub fn next_below(&mut self, low: i64, high: i64) -> i64 {
        if high <= low {
            return low;
        }
        let span = (high - low) as u64;
        low + (self.next_u64() % span) as i64
    }
    /// A WichmannHill seed for an electronic-warfare cycle: three uniform ints in
    /// `1..30269/30307/30323` (approved; TQ's choice is unknown).
    pub fn wichmann_seed(&mut self) -> (i64, i64, i64) {
        let (m1, m2, m3) = WICHMANN_HILL_MODULI;
        (self.next_below(1, m1), self.next_below(1, m2), self.next_below(1, m3))
    }
}

fn sub(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_time_matches_the_client_samples() {
        // Raven (scanResolution 85) locking a Rifter (sig 35); Rifter (660) a Raven (460).
        assert_eq!(lock_time_ms(85.0, 35.0).unwrap().round(), 26_069.0);
        assert_eq!(lock_time_ms(660.0, 460.0).unwrap().round(), 1_301.0);
        // asinh stays accurate at small radii, where ln(x + sqrt(x^2+1)) ~ x.
        let tiny = lock_time_ms(100.0, 1e-3).unwrap();
        assert!((tiny - 40_000_000.0 / 100.0 / 1e-6).abs() / tiny < 1e-6);
        assert_eq!(lock_time_ms(0.0, 35.0), None);
        assert_eq!(lock_time_ms(85.0, 0.0), None);
    }

    fn ends(surface: f64, transverse: f64) -> (ShotEnd, ShotEnd) {
        let src = ShotEnd { position: [0.0; 3], velocity: [0.0; 3], radius: 0.0 };
        let dst = ShotEnd { position: [surface, 0.0, 0.0], velocity: [0.0, transverse, 0.0], radius: 0.0 };
        (src, dst)
    }
    const HEAVY_PULSE: TurretNumbers = TurretNumbers {
        optimal: 10_000.0,
        falloff: 4_000.0,
        tracking: 0.08125,
        optimal_signature_radius: 125.0,
        target_signature_radius: 35.0,
    };

    #[test]
    fn turret_chance_follows_get_accuracy() {
        // Hand sample: 12 km surface, 0.05 rad/s -> 2^-(4.830 + 0.25).
        let (src, dst) = ends(12_000.0, 0.05 * 12_000.0);
        let chance = turret_chance(src, dst, HEAVY_PULSE);
        assert!((chance - 0.0296).abs() < 5e-4, "{chance}");
        // At optimal with no angular speed: certain; one falloff beyond: one half.
        let (src, dst) = ends(10_000.0, 0.0);
        assert_eq!(turret_chance(src, dst, HEAVY_PULSE), 1.0);
        let (src, dst) = ends(14_000.0, 0.0);
        assert!((turret_chance(src, dst, HEAVY_PULSE) - 0.5).abs() < 1e-12);
        // Radii come off the distance; zero tracking, signature or falloff give 0.
        let (mut src, mut dst) = ends(14_000.0, 0.0);
        src.radius = 2_000.0;
        dst.radius = 2_000.0;
        assert_eq!(turret_chance(src, dst, HEAVY_PULSE), 1.0);
        for broken in [
            TurretNumbers { tracking: 0.0, ..HEAVY_PULSE },
            TurretNumbers { target_signature_radius: 0.0, ..HEAVY_PULSE },
            TurretNumbers { falloff: 0.0, ..HEAVY_PULSE },
        ] {
            assert_eq!(turret_chance(src, dst, broken), 0.0);
        }
    }

    #[test]
    fn roll_boundaries() {
        assert_eq!(turret_multiplier(0.5, 0.0099), WRECKING_MULTIPLIER);
        assert_eq!(turret_multiplier(0.0, 0.0), 0.0);
        assert_eq!(turret_multiplier(0.5, 0.5), 0.0);
        assert!((turret_multiplier(0.5, 0.2) - 0.69).abs() < 1e-12);
        assert_eq!(hit_grade(0.0), None);
        assert_eq!(hit_grade(3.0), Some(6));
        assert_eq!(hit_grade(1.2), Some(5));
        assert_eq!(hit_grade(1.0), Some(4));
        assert_eq!(hit_grade(0.85), Some(3));
        assert_eq!(hit_grade(0.65), Some(2));
        assert_eq!(hit_grade(0.5), Some(1));
    }

    #[test]
    fn missile_factor_samples() {
        let scourge = |sig, speed| MissileNumbers {
            explosion_radius: 300.0,
            explosion_velocity: 69.0,
            reduction_factor: 4.5,
            reduction_sensitivity: 5.5,
            target_signature_radius: sig,
            target_speed: speed,
        };
        let rifter = missile_factor(scourge(35.0, 353.0));
        assert!((rifter - 0.0356).abs() < 5e-4, "{rifter}");
        assert_eq!(missile_factor(scourge(460.0, 0.0)), 1.0);
        assert_eq!(missile_factor(MissileNumbers { reduction_sensitivity: 1.0, ..scourge(35.0, 1.0) }), 0.0);
    }

    #[test]
    fn layers_overflow_through_resonances() {
        let layers = Layers {
            shield: 100.0,
            armor: 50.0,
            hull: 1_000.0,
            shield_resonance: [1.0, 0.5, 1.0, 1.0],
            armor_resonance: [0.5; 4],
            hull_resonance: [1.0; 4],
        };
        // 200 EM: shield takes 100 of 200 effective, passes 100 raw; armor takes 50 of
        // 50 effective; nothing reaches the hull.
        let a = apply_layers(&layers, [200.0, 0.0, 0.0, 0.0]);
        assert_eq!(a, Applied { shield: 100.0, armor: 50.0, hull: 0.0 });
        // 400 EM: 300 raw passes the shield, armor 50 of 150 effective -> 200 raw to hull.
        let a = apply_layers(&layers, [400.0, 0.0, 0.0, 0.0]);
        assert_eq!((a.shield, a.armor), (100.0, 50.0));
        assert!((a.hull - 200.0).abs() < 1e-9);
        // Explosive at half shield resonance: 100 raw is only 50 effective.
        let a = apply_layers(&layers, [0.0, 100.0, 0.0, 0.0]);
        assert_eq!(a.total(), 50.0);
        // An empty shield passes everything on.
        let a = apply_layers(&Layers { shield: 0.0, ..layers }, [20.0, 0.0, 0.0, 0.0]);
        assert_eq!(a, Applied { shield: 0.0, armor: 10.0, hull: 0.0 });
    }

    #[test]
    fn exact_layer_totals_exhaust_the_hull_without_rounding_up_real_shortfalls() {
        let layers = Layers {
            shield: 300.0, armor: 300.0, hull: 400.0,
            shield_resonance: [1.0; 4], armor_resonance: [0.5; 4], hull_resonance: [1.0; 4],
        };
        let hit = |l: &Layers, em| apply_layers(l, [em, 0.0, 0.0, 0.0]);
        assert_eq!(hit(&layers, 1_300.0), Applied { shield: 300.0, armor: 300.0, hull: 400.0 });
        assert!(hit(&layers, 1_300.0 - 1e-8).hull < 400.0);
        assert_eq!(hit(&layers, 1_301.0).hull, 400.0);
        for s in 1..=40 {
            for a in 1..=40 {
                for h in 1..=40 {
                    let l = Layers {
                        shield: f64::from(s * 25), armor: f64::from(a * 25), hull: f64::from(h * 25), ..layers
                    };
                    assert_eq!(hit(&l, l.shield + 2.0 * l.armor + l.hull).hull, l.hull);
                }
            }
        }
    }

    #[test]
    fn wichmann_hill_is_the_client_algorithm() {
        let mut rng = WichmannHill::new((1, 2, 3));
        // By hand: x=171, y=344, z=510.
        let expected = (171.0 / 30269.0 + 344.0 / 30307.0 + 510.0 / 30323.0) % 1.0;
        assert_eq!(rng.random(), expected);
        assert_eq!(rng.seed, (171, 344, 510));
        let mut dice = CombatRng::new(7);
        for _ in 0..1000 {
            let (x, y, z) = dice.wichmann_seed();
            assert!((1..30_269).contains(&x) && (1..30_307).contains(&y) && (1..30_323).contains(&z));
            let f = dice.next_f64();
            assert!((0.0..1.0).contains(&f));
        }
    }

    #[test]
    fn an_ew_cycle_is_judged_as_godma_judges_it() {
        // Highest defence decides; a tie takes the higher attack; attacks under 1
        // do not count; a zero defence always loses.
        let pairs = [(3.0, 10.0), (0.5, 40.0), (4.0, 10.0)];
        assert!(attack_beats_defence(&pairs, 0.4));
        assert!(!attack_beats_defence(&pairs, 0.41));
        assert!(attack_beats_defence(&[(3.0, 0.0)], 0.99));
        assert!(attack_beats_defence(&[(0.9, 5.0)], 0.99));
        // A jammer within range: v2 against 4/10, the other draws unused but drawn.
        let seed = (1, 2, 3);
        let mut probe = WichmannHill::new(seed);
        let (_, v2, _) = (probe.random(), probe.random(), probe.random());
        let ecm = EwCycle {
            range_chance: true,
            electronic_chance: true,
            propulsion_chance: false,
            range: Some(EwRange { distance: 10_000.0, max_range: 20_000.0, falloff: 5_000.0 }),
            electronic: &pairs,
            propulsion: &[],
        };
        let mut rng = WichmannHill::new(seed);
        assert_eq!(ew_cycle_lands(&mut rng, &ecm), v2 <= 0.4);
        assert_eq!(rng.seed, probe.seed);
        // Far past falloff the range test fails, and the electronic one is skipped.
        let far = EwCycle { range: Some(EwRange { distance: 100_000.0, max_range: 20_000.0, falloff: 5_000.0 }), ..ecm };
        assert!(!ew_cycle_lands(&mut WichmannHill::new(seed), &far));
        // No chance column: never lands.
        let none = EwCycle { range_chance: false, electronic_chance: false, ..ecm };
        assert!(!ew_cycle_lands(&mut WichmannHill::new(seed), &none));
    }
}
