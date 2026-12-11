//! Deterministic numeric projection of already-resolved modifier inputs.
//! Resolution, completeness, effect activation and persistence are separate.
use anyhow::{Result, bail, ensure};

#[derive(Clone, Copy, Debug)]
pub struct AttributePolicy {
    pub stackable: bool,
    pub high_is_good: bool,
    pub category: Option<i16>,
    /// Already evaluated max-attribute value, when the source specifies one.
    pub maximum: Option<f64>,
}
#[derive(Clone, Copy, Debug)]
pub struct ResolvedModifier {
    pub association: i8,
    pub source_item: u64,
    pub source_attribute: u32,
    pub source_category: u32,
    pub value: f64,
}
fn apply(base: f64, op: i8, value: f64) -> Result<f64> {
    let result = match op {
        -1 | 7 => value,
        0 | 4 => base * value,
        1 | 5 => {
            ensure!(value != 0.0, "dogma division by zero");
            base / value
        }
        2 => base + value,
        3 => base - value,
        6 => base * (100.0 + value) / 100.0,
        _ => bail!("unsupported dogma association"),
    };
    ensure!(result.is_finite(), "non-finite dogma attribute");
    Ok(result)
}
fn penalized(values: &mut [f64], descending: bool) -> Result<f64> {
    values.sort_by(|a, b| {
        if descending {
            b.total_cmp(a)
        } else {
            a.total_cmp(b)
        }
    });
    let mut factor = 1.0;
    for (i, value) in values.iter().take(11).enumerate() {
        let penalty = (-((i as f64) / 2.67).powi(2)).exp();
        factor *= (value - 1.0) * penalty + 1.0;
        ensure!(factor.is_finite(), "non-finite stacking penalty");
    }
    Ok(factor)
}
/// Round the exact binary64 value to hundredths, with Python 2's halfway-away
/// rule, then convert the decimal result back to binary64. The target's CPU
/// and power attributes use round(value, 2). This integer formulation follows
/// the semantics in CPython 2.7.1 Objects/floatobject.c, not its implementation.
fn python27_round_hundredths(value: f64) -> Result<f64> {
    ensure!(value.is_finite(), "non-finite rounding input");
    if value == 0.0 || value.abs() >= 4_503_599_627_370_496.0 {
        return Ok(value);
    }
    let bits = value.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let mantissa = if exponent == 0 {
        fraction
    } else {
        fraction | (1_u64 << 52)
    };
    let binary_exponent = if exponent == 0 {
        -1074
    } else {
        exponent - 1023 - 52
    };
    ensure!(binary_exponent < 0, "unexpected rounding exponent");
    let scaled = u128::from(mantissa) * 100;
    let shift = (-binary_exponent) as u32;
    let rounded = if shift >= 128 {
        0
    } else {
        let quotient = scaled >> shift;
        let remainder = scaled & ((1_u128 << shift) - 1);
        quotient + u128::from(remainder >= (1_u128 << (shift - 1)))
    };
    let text = format!("{}.{:02}", rounded / 100, rounded % 100);
    let output = text.parse::<f64>()?;
    Ok(if value.is_sign_negative() {
        -output
    } else {
        output
    })
}
/// Applies target modifier ordering and stacking rules to explicit resolved
/// inputs. Unknown association and non-finite or zero-divisor input is an error.
pub fn evaluate_resolved_attribute(
    attribute_id: u32,
    base: f64,
    policy: AttributePolicy,
    modifiers: &[ResolvedModifier],
) -> Result<f64> {
    ensure!(attribute_id > 0, "invalid dogma attribute identity");
    ensure!(
        base.is_finite() && policy.maximum.is_none_or(f64::is_finite),
        "non-finite dogma input"
    );
    ensure!(modifiers.len() <= 4096, "dogma modifier budget");
    let mut mods = modifiers.to_vec();
    mods.sort_by_key(|m| (m.association, m.source_item, m.source_attribute));
    ensure!(
        mods.windows(2).all(
            |w| (w[0].association, w[0].source_item, w[0].source_attribute)
                != (w[1].association, w[1].source_item, w[1].source_attribute)
        ),
        "duplicate dogma modifier"
    );
    ensure!(
        mods.iter().all(|m| m.source_item > 0
            && m.source_attribute > 0
            && m.source_category > 0
            && m.value.is_finite()
            && (-1..=7).contains(&m.association)),
        "invalid dogma modifier"
    );
    let mut value = base;
    if !policy.stackable {
        let mut nerfed = Vec::new();
        let mut unnerfed = Vec::new();
        for modifier in mods {
            if [6, 8, 16, 20, 32].contains(&modifier.source_category) {
                unnerfed.push(modifier)
            } else {
                nerfed.push(modifier)
            }
        }
        let mut first_remaining = 0;
        for m in &unnerfed {
            if !(-1..=3).contains(&m.association) {
                break;
            }
            value = apply(value, m.association, m.value)?;
            first_remaining += 1;
        }
        let mut at = 0;
        while at < nerfed.len() {
            let op = nerfed[at].association;
            let end = at
                + nerfed[at..]
                    .iter()
                    .take_while(|m| m.association == op)
                    .count();
            let group = &nerfed[at..end];
            match op {
                0 | 1 | 4 | 5 | 6 => {
                    let mut positive = Vec::new();
                    let mut negative = Vec::new();
                    let division = op == 1 || op == 5;
                    for m in group {
                        let v = if op == 6 {
                            (100.0 + m.value) / 100.0
                        } else {
                            m.value
                        };
                        if (op == 6 && m.value == 0.0) || (op != 6 && m.value == 1.0) {
                            continue;
                        }
                        let good = if division { v < 1.0 } else { v > 1.0 };
                        if good == policy.high_is_good {
                            positive.push(v)
                        } else {
                            negative.push(v)
                        };
                    }
                    let positive_high = if division {
                        !policy.high_is_good
                    } else {
                        policy.high_is_good
                    };
                    let factor = penalized(&mut positive, positive_high)?
                        * penalized(&mut negative, !positive_high)?;
                    ensure!(
                        factor.is_finite() && (!division || factor != 0.0),
                        "invalid dogma stacking factor"
                    );
                    value = if division {
                        value / factor
                    } else {
                        value * factor
                    };
                }
                -1 | 7 => {
                    let selected = group
                        .iter()
                        .map(|m| m.value)
                        .reduce(|a, b| {
                            if policy.high_is_good {
                                a.max(b)
                            } else {
                                a.min(b)
                            }
                        })
                        .expect("nonempty group");
                    value = selected;
                }
                2 | 3 => {
                    for m in group {
                        value = apply(value, op, m.value)?
                    }
                }
                _ => bail!("unsupported dogma association"),
            }
            ensure!(value.is_finite(), "non-finite dogma attribute");
            at = end;
        }
        for m in &unnerfed[first_remaining..] {
            value = apply(value, m.association, m.value)?;
        }
    } else {
        for m in mods {
            value = apply(value, m.association, m.value)?;
        }
    }
    if let Some(maximum) = policy.maximum {
        value = value.min(maximum);
    }
    if matches!(policy.category, Some(10..=12)) {
        value = value.trunc();
    }
    if [11, 15, 48, 49].contains(&attribute_id) {
        value = python27_round_hundredths(value)?;
    }
    ensure!(value.is_finite(), "non-finite dogma result");
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn modifier(association: i8, item: u64, category: u32, value: f64) -> ResolvedModifier {
        ResolvedModifier {
            association,
            source_item: item,
            source_attribute: 1,
            source_category: category,
            value,
        }
    }
    #[test]
    fn ordered_arithmetic_stacking_and_unnnerfed_skills() -> Result<()> {
        let policy = AttributePolicy {
            stackable: false,
            high_is_good: true,
            category: None,
            maximum: None,
        };
        let one = evaluate_resolved_attribute(1, 100.0, policy, &[modifier(6, 1, 7, 10.0)])?;
        assert!((one - 110.0).abs() < 1e-10);
        let two = evaluate_resolved_attribute(
            1,
            100.0,
            policy,
            &[modifier(6, 1, 7, 10.0), modifier(6, 2, 7, 10.0)],
        )?;
        assert!(two > one && two < 121.0);
        let skill = evaluate_resolved_attribute(
            1,
            100.0,
            policy,
            &[modifier(6, 1, 16, 10.0), modifier(6, 2, 16, 10.0)],
        )?;
        assert!((skill - 121.0).abs() < 1e-10);
        assert!(evaluate_resolved_attribute(1, 1.0, policy, &[modifier(5, 1, 16, 0.0)]).is_err());
        assert_eq!(evaluate_resolved_attribute(49, 2.675, policy, &[])?, 2.67);
        assert_eq!(python27_round_hundredths(0.125)?, 0.13);
        assert_eq!(python27_round_hundredths(-0.125)?, -0.13);
        assert_eq!(python27_round_hundredths(1.005)?, 1.0);
        Ok(())
    }
}
