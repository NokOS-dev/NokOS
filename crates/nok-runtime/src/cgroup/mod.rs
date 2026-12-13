//! cgroup v2 limits and statistics (WBS 2.9, #68).

/// `cpu.shares` (cgroup v1, 2 to 262144) → `cpu.weight` (1 to 10000).
///
/// The quadratic formula crun introduced in 1.23 (#68 decision 3): 2 → 1,
/// 1024 → 100 (the cgroup default), 262144 → 10000. The older linear formula
/// mapped 1024 to 39, below a sibling with the default weight.
pub fn cpu_weight(shares: u64) -> u64 {
    let shares = shares.clamp(2, 262_144);
    // Below 2^53, so exact as f64.
    #[allow(clippy::cast_precision_loss)]
    let l = (shares as f64).log2();
    // (l² + 125 l) / 612 − 7/34, with 7/34 = 126/612 so that powers of two
    // land on whole exponents.
    let exponent = (l * l + 125.0 * l - 126.0) / 612.0;
    let weight = 10f64.powf(exponent);
    // Snap values a rounding error away from a whole number, then round up.
    let nearest = weight.round();
    let weight = if (weight - nearest).abs() < 1e-9 {
        nearest
    } else {
        weight.ceil()
    };
    // Within 1..=10000 by the clamp above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let weight = weight as u64;
    weight.clamp(1, 10_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_become_weights() {
        for (shares, weight) in [
            (0, 1),
            (1, 1),
            (2, 1),
            (512, 59),
            (1024, 100),
            (2048, 174),
            (262_144, 10_000),
            (u64::MAX, 10_000),
        ] {
            assert_eq!(cpu_weight(shares), weight, "shares {shares}");
        }
        let mut last = 0;
        for shares in 2..=262_144 {
            let w = cpu_weight(shares);
            assert!((1..=10_000).contains(&w) && w >= last, "shares {shares}");
            last = w;
        }
    }
}
