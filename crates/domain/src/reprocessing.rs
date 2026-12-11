//! ReviewedCrucibleReprocessingV1. The period formula is source-backed; nearest
//! gross/tax with half-up ties is an explicitly reviewed reconstruction.
//! Prepare fractions once per actor/skill combination, never once per unit.
use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};

pub const POLICY_VERSION: u32 = 1;
#[derive(Debug, thiserror::Error)]
pub enum ReprocessingError {
    #[error("invalid reprocessing rule input")]
    Invalid,
    #[error("reprocessing quantity exceeds supported integer range")]
    Overflow,
}
type Result<T> = std::result::Result<T, ReprocessingError>;

#[derive(Clone, Debug)]
struct Fraction {
    numerator: BigInt,
    denominator: BigInt,
    fast: Option<(u128, u128)>,
}
impl Fraction {
    fn new(mut numerator: BigInt, mut denominator: BigInt) -> Self {
        debug_assert!(denominator > BigInt::zero());
        let mut a = numerator.abs();
        let mut b = denominator.clone();
        while !b.is_zero() {
            let remainder = a % &b;
            a = b;
            b = remainder;
        }
        if !a.is_zero() {
            numerator /= &a;
            denominator /= a;
        }
        let fast = numerator.to_u128().zip(denominator.to_u128());
        Self {
            numerator,
            denominator,
            fast,
        }
    }
    fn ratio(n: i64, d: i64) -> Self {
        Self::new(n.into(), d.into())
    }
    fn from_f64(value: f64) -> Result<Self> {
        if !value.is_finite() || !(-10.0..=10.0).contains(&value) {
            return Err(ReprocessingError::Invalid);
        }
        let bits = value.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as i32;
        let mantissa = bits & ((1_u64 << 52) - 1);
        let (mantissa, shift) = if exponent == 0 {
            (mantissa, -1074)
        } else {
            (mantissa | (1_u64 << 52), exponent - 1023 - 52)
        };
        let mut numerator = BigInt::from(mantissa);
        let mut denominator = BigInt::from(1);
        if shift >= 0 {
            numerator <<= shift as usize;
        } else {
            denominator <<= (-shift) as usize;
        }
        if bits >> 63 != 0 {
            numerator = -numerator;
        }
        Ok(Self::new(numerator, denominator))
    }
    fn add(&self, other: &Self) -> Self {
        Self::new(
            &self.numerator * &other.denominator + &other.numerator * &self.denominator,
            &self.denominator * &other.denominator,
        )
    }
    fn subtract(&self, other: &Self) -> Self {
        Self::new(
            &self.numerator * &other.denominator - &other.numerator * &self.denominator,
            &self.denominator * &other.denominator,
        )
    }
    fn multiply(&self, other: &Self) -> Self {
        Self::new(
            &self.numerator * &other.numerator,
            &self.denominator * &other.denominator,
        )
    }
    fn clamp_rate(self) -> Self {
        if self.numerator < BigInt::zero() {
            Self::ratio(0, 1)
        } else if self.numerator > self.denominator {
            Self::ratio(1, 1)
        } else {
            self
        }
    }
    fn round_product(&self, amount: u64) -> Result<u64> {
        if let Some((n, d)) = self.fast {
            if let Some(rounded) = u128::from(amount)
                .checked_mul(n)
                .and_then(|v| v.checked_add(d / 2))
            {
                return u64::try_from(rounded / d).map_err(|_| ReprocessingError::Overflow);
            }
        }
        // At most ~1,200 bits from one finite standing; neither quantity nor
        // portion count controls allocation size. No loop per material unit.
        ((BigInt::from(amount) * &self.numerator + &self.denominator / 2_u8) / &self.denominator)
            .to_u64()
            .ok_or(ReprocessingError::Overflow)
    }
    fn display(&self) -> f64 {
        if self.numerator.is_zero() {
            return 0.0;
        }
        let n = self.numerator.abs();
        let d = &self.denominator;
        let ns = n.bits().saturating_sub(53);
        let ds = d.bits().saturating_sub(53);
        let nm = (n >> ns as usize)
            .to_f64()
            .expect("bounded fraction mantissa");
        let dm = (d >> ds as usize)
            .to_f64()
            .expect("bounded fraction mantissa");
        let sign = if self.numerator.is_negative() {
            -1.0
        } else {
            1.0
        };
        sign * nm / dm * 2.0_f64.powi(ns as i32 - ds as i32)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GeneralSkills {
    pub refining: u8,
    pub efficiency: u8,
    pub diplomacy: u8,
    pub connections: u8,
    pub criminal_connections: u8,
}
#[derive(Clone, Copy, Debug)]
pub struct ReprocessingInfo {
    pub equipment_yield: f64,
    pub combined_yield: f64,
    pub station_take: f64,
    pub effective_standing: f64,
}
#[derive(Clone, Debug)]
pub struct ReprocessingContext {
    equipment: Fraction,
    personal: Fraction,
    tax: Fraction,
    specialization_bonus_basis_points: u32,
    pub info: ReprocessingInfo,
}
impl ReprocessingContext {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        equipment_basis_points: u32,
        take_basis_points: u32,
        refining_bonus_basis_points: u32,
        efficiency_bonus_basis_points: u32,
        specialization_bonus_basis_points: u32,
        skills: GeneralSkills,
        raw_personal_standing: f64,
        owner_faction: Option<u32>,
    ) -> Result<Self> {
        if equipment_basis_points > 10_000
            || take_basis_points > 10_000
            || refining_bonus_basis_points > 10_000
            || efficiency_bonus_basis_points > 10_000
            || specialization_bonus_basis_points > 10_000
            || [
                skills.refining,
                skills.efficiency,
                skills.diplomacy,
                skills.connections,
                skills.criminal_connections,
            ]
            .iter()
            .any(|v| *v > 5)
        {
            return Err(ReprocessingError::Invalid);
        }
        let equipment = Fraction::ratio(i64::from(equipment_basis_points), 10_000);
        let factor = |level: u8, bonus: u32| {
            Fraction::ratio(10_000 + i64::from(level) * i64::from(bonus), 10_000)
        };
        let personal = Fraction::ratio(3, 8)
            .multiply(&factor(skills.refining, refining_bonus_basis_points))
            .multiply(&factor(skills.efficiency, efficiency_bonus_basis_points));
        let raw = Fraction::from_f64(raw_personal_standing)?;
        let social = if raw_personal_standing < 0.0 {
            skills.diplomacy
        } else if raw_personal_standing > 0.0 {
            if owner_faction
                .is_some_and(|id| [500010, 500011, 500012, 500019, 500020].contains(&id))
            {
                skills.criminal_connections
            } else {
                skills.connections
            }
        } else {
            0
        };
        let effective = raw.add(
            &Fraction::ratio(10, 1)
                .subtract(&raw)
                .multiply(&Fraction::ratio(i64::from(social), 25)),
        );
        let tax = Fraction::ratio(i64::from(take_basis_points), 10_000)
            .subtract(&effective.multiply(&Fraction::ratio(3, 400)))
            .clamp_rate();
        let combined = equipment.add(&personal).clamp_rate();
        let info = ReprocessingInfo {
            equipment_yield: equipment.display(),
            combined_yield: combined.display(),
            station_take: tax.display(),
            effective_standing: effective.display(),
        };
        Ok(Self {
            equipment,
            personal,
            tax,
            specialization_bonus_basis_points,
            info,
        })
    }
    pub fn with_specialization(&self, level: u8) -> Result<PreparedMaterialRate> {
        if level > 5 {
            return Err(ReprocessingError::Invalid);
        }
        let specialized = self.personal.multiply(&Fraction::ratio(
            10_000 + i64::from(level) * i64::from(self.specialization_bonus_basis_points),
            10_000,
        ));
        Ok(PreparedMaterialRate {
            yield_rate: self.equipment.add(&specialized).clamp_rate(),
            tax: self.tax.clone(),
        })
    }
}
#[derive(Clone, Debug)]
pub struct PreparedMaterialRate {
    yield_rate: Fraction,
    tax: Fraction,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialAmounts {
    pub base: u64,
    pub client: u64,
    pub station: u64,
    pub unrecoverable: u64,
}
impl PreparedMaterialRate {
    pub fn material(&self, quantity_per_portion: u64, portions: u64) -> Result<MaterialAmounts> {
        let base = u128::from(quantity_per_portion)
            .checked_mul(u128::from(portions))
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or(ReprocessingError::Overflow)?;
        let gross = self.yield_rate.round_product(base)?;
        let station = self.tax.round_product(gross)?;
        Ok(MaterialAmounts {
            base,
            client: gross
                .checked_sub(station)
                .ok_or(ReprocessingError::Overflow)?,
            station,
            unrecoverable: base.checked_sub(gross).ok_or(ReprocessingError::Overflow)?,
        })
    }
}
