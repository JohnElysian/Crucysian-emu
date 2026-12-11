//! A solar system's security as the client shows it. The client's map service
//! displays `util.FmtSystemSecStatus(pseudoSecurity)` (01026:115-130): the raw
//! security, with (0, 0.05) raised to 0.05 (`GetPseudoeSecFromRawSec`, 00724:289-294),
//! rounded to one decimal by Python 2's `round` (00920:437-442), which rounds halves
//! away from zero; -0.0 shows as 0.0.

/// The security the client displays for a system's raw security.
pub fn displayed(raw: f64) -> f64 {
    let pseudo = if raw > 0.0 && raw < 0.05 { 0.05 } else { raw };
    // Python 2.7 round(x, 1): halves away from zero on the decimal value.
    let rounded = (pseudo * 10.0).round() / 10.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// The displayed security in tenths (0 to 10 for empire space, 0 or below otherwise).
pub fn displayed_tenths(raw: f64) -> i32 {
    (displayed(raw) * 10.0).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn displayed_security_follows_the_client() {
        for (raw, shown) in [
            (0.0, 0.0),
            (0.02, 0.1),
            (0.049, 0.1),
            (0.05, 0.1),
            (0.449, 0.4),
            (0.45, 0.5),
            (0.9459131166648389, 0.9),
            (1.0, 1.0),
            (-0.04, 0.0),
            (-0.26, -0.3),
        ] {
            assert_eq!(displayed(raw), shown, "{raw}");
        }
        assert_eq!(displayed_tenths(0.7080867245401007), 7);
        assert_eq!(displayed_tenths(0.02), 1);
        assert_eq!(displayed_tenths(-0.5), -5);
    }
}
