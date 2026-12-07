//! Audio gain conversions and OBS Studio fader deflection curves.
//!
//! Provides linear-amplitude ↔ decibel conversions ([`mul_to_db`], [`db_to_mul`])
//! and exact clean-room implementations of OBS Studio's three fader curves
//! ([`FaderCurve::Cubic`], [`FaderCurve::Iec`], and [`FaderCurve::Logarithmic`]).

use serde::{Deserialize, Serialize};

/// Logarithmic curve offset in decibels (`LOG_OFFSET_DB`).
const LOG_OFFSET_DB: f32 = 6.0;

/// Logarithmic curve dynamic range in decibels (`LOG_RANGE_DB`).
const LOG_RANGE_DB: f32 = 96.0;

/// `-log10(LOG_OFFSET_DB)` used in the logarithmic inverse curve.
const LOG_OFFSET_VAL: f32 = -0.778_151_25;

/// `-log10(LOG_RANGE_DB + LOG_OFFSET_DB)` used in the logarithmic inverse curve.
const LOG_RANGE_VAL: f32 = -2.008_600_2;

/// Converts a linear amplitude multiplier to decibels (`20 * log10(mul)`).
///
/// Returns [`f32::NEG_INFINITY`] when `mul <= 0.0` or `mul` is `NaN`.
#[must_use]
pub fn mul_to_db(mul: f32) -> f32 {
    if mul <= 0.0 || mul.is_nan() {
        f32::NEG_INFINITY
    } else {
        20.0 * mul.log10()
    }
}

/// Converts a gain value in decibels to a linear amplitude multiplier (`10^(db / 20)`).
///
/// Returns `0.0` when `db` is non-finite (such as `-inf`, `+inf`, or `NaN`).
#[must_use]
pub fn db_to_mul(db: f32) -> f32 {
    if !db.is_finite() {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Fader taper curve mapping normalized slider deflection in `[0.0, 1.0]`
/// to gain in decibels (`(-inf, 0.0]`) and linear amplitude multipliers.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FaderCurve {
    /// Cubic power taper (`mul = def^3`).
    Cubic,
    /// Seven-segment IEC 60-268-18 piecewise-linear broadcast fader taper.
    Iec,
    /// OBS logarithmic taper with `LOG_OFFSET_DB = 6.0` and `LOG_RANGE_DB = 96.0`.
    #[default]
    Logarithmic,
}

impl FaderCurve {
    /// Converts a normalized fader deflection (`0.0` = muted, `1.0` = `0 dB`)
    /// into a gain level in decibels.
    #[must_use]
    pub fn deflection_to_db(self, def: f32) -> f32 {
        match self {
            Self::Cubic => cubic_def_to_db(def),
            Self::Iec => iec_def_to_db(def),
            Self::Logarithmic => log_def_to_db(def),
        }
    }

    /// Converts a gain level in decibels into a normalized fader deflection in `[0.0, 1.0]`.
    #[must_use]
    pub fn db_to_deflection(self, db: f32) -> f32 {
        match self {
            Self::Cubic => cubic_db_to_def(db),
            Self::Iec => iec_db_to_def(db),
            Self::Logarithmic => log_db_to_def(db),
        }
    }

    /// Converts a normalized fader deflection directly into a linear amplitude multiplier.
    #[must_use]
    pub fn deflection_to_mul(self, def: f32) -> f32 {
        db_to_mul(self.deflection_to_db(def))
    }

    /// Converts a linear amplitude multiplier directly into a normalized fader deflection.
    #[must_use]
    pub fn mul_to_deflection(self, mul: f32) -> f32 {
        self.db_to_deflection(mul_to_db(mul))
    }
}

fn cubic_def_to_db(def: f32) -> f32 {
    if def == 1.0 {
        0.0
    } else if def <= 0.0 || def.is_nan() {
        f32::NEG_INFINITY
    } else {
        mul_to_db(def * def * def)
    }
}

fn cubic_db_to_def(db: f32) -> f32 {
    if db == 0.0 {
        1.0
    } else if !db.is_finite() {
        0.0
    } else {
        db_to_mul(db).cbrt()
    }
}

fn iec_def_to_db(def: f32) -> f32 {
    if def == 1.0 {
        0.0
    } else if def <= 0.0 || def.is_nan() {
        f32::NEG_INFINITY
    } else if def >= 0.75 {
        (def - 1.0) / 0.25 * 9.0
    } else if def >= 0.50 {
        (def - 0.75) / 0.25 * 11.0 - 9.0
    } else if def >= 0.30 {
        (def - 0.50) / 0.20 * 10.0 - 20.0
    } else if def >= 0.15 {
        (def - 0.30) / 0.15 * 10.0 - 30.0
    } else if def >= 0.075 {
        (def - 0.15) / 0.075 * 10.0 - 40.0
    } else if def >= 0.025 {
        (def - 0.075) / 0.05 * 10.0 - 50.0
    } else if def >= 0.001 {
        (def - 0.025) / 0.025 * 90.0 - 60.0
    } else {
        f32::NEG_INFINITY
    }
}

fn iec_db_to_def(db: f32) -> f32 {
    if db == 0.0 {
        1.0
    } else if !db.is_finite() {
        0.0
    } else if db >= -9.0 {
        (db + 9.0) / 9.0 * 0.25 + 0.75
    } else if db >= -20.0 {
        (db + 20.0) / 11.0 * 0.25 + 0.50
    } else if db >= -30.0 {
        (db + 30.0) / 10.0 * 0.20 + 0.30
    } else if db >= -40.0 {
        (db + 40.0) / 10.0 * 0.15 + 0.15
    } else if db >= -50.0 {
        (db + 50.0) / 10.0 * 0.075 + 0.075
    } else if db >= -60.0 {
        (db + 60.0) / 10.0 * 0.05 + 0.025
    } else if db >= -114.0 {
        (db + 150.0) / 90.0 * 0.025
    } else {
        0.0
    }
}

fn log_def_to_db(def: f32) -> f32 {
    if def >= 1.0 {
        0.0
    } else if def <= 0.0 || def.is_nan() {
        f32::NEG_INFINITY
    } else {
        let total_span = LOG_RANGE_DB + LOG_OFFSET_DB;
        -total_span * (total_span / LOG_OFFSET_DB).powf(-def) + LOG_OFFSET_DB
    }
}

fn log_db_to_def(db: f32) -> f32 {
    if db >= 0.0 {
        1.0
    } else if db <= -LOG_RANGE_DB || !db.is_finite() {
        0.0
    } else {
        (-(-db + LOG_OFFSET_DB).log10() - LOG_RANGE_VAL) / (LOG_OFFSET_VAL - LOG_RANGE_VAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul_db_conversions_and_edge_cases() {
        assert_eq!(mul_to_db(0.0), f32::NEG_INFINITY);
        assert_eq!(mul_to_db(-0.5), f32::NEG_INFINITY);
        assert_eq!(mul_to_db(f32::NAN), f32::NEG_INFINITY);
        assert!((mul_to_db(1.0) - 0.0).abs() < 1e-6);
        assert!((mul_to_db(0.1) - (-20.0)).abs() < 1e-5);
        assert!((mul_to_db(0.5) - (-6.0206)).abs() < 1e-4);
        assert!((mul_to_db(2.0) - 6.0206).abs() < 1e-4);

        assert_eq!(db_to_mul(f32::NEG_INFINITY), 0.0);
        assert_eq!(db_to_mul(f32::INFINITY), 0.0);
        assert_eq!(db_to_mul(f32::NAN), 0.0);
        assert!((db_to_mul(0.0) - 1.0).abs() < 1e-6);
        assert!((db_to_mul(-20.0) - 0.1).abs() < 1e-6);
        assert!((db_to_mul(-60.0) - 0.001).abs() < 1e-6);

        for db in [-96.0_f32, -60.0, -24.0, -6.0, 0.0, 6.0, 12.0] {
            let round = mul_to_db(db_to_mul(db));
            assert!((round - db).abs() < 1e-4, "round-trip failed at {db} dB");
        }
    }

    #[test]
    fn default_curve_is_logarithmic() {
        assert_eq!(FaderCurve::default(), FaderCurve::Logarithmic);
    }

    #[test]
    fn cubic_curve_values_and_round_trips() {
        let curve = FaderCurve::Cubic;
        assert_eq!(curve.deflection_to_db(0.0), f32::NEG_INFINITY);
        assert_eq!(curve.deflection_to_db(-0.1), f32::NEG_INFINITY);
        assert_eq!(curve.deflection_to_db(1.0), 0.0);
        assert_eq!(curve.db_to_deflection(f32::NEG_INFINITY), 0.0);
        assert_eq!(curve.db_to_deflection(0.0), 1.0);
        assert!((curve.deflection_to_mul(0.5) - 0.125).abs() < 1e-6);

        for i in 1..=100 {
            let def = i as f32 / 100.0;
            let db = curve.deflection_to_db(def);
            let def_back = curve.db_to_deflection(db);
            assert!(
                (def_back - def).abs() < 1e-5,
                "cubic db round-trip mismatch at def={def}: got {def_back}"
            );

            let mul = curve.deflection_to_mul(def);
            let def_from_mul = curve.mul_to_deflection(mul);
            assert!(
                (def_from_mul - def).abs() < 1e-5,
                "cubic mul round-trip mismatch at def={def}: got {def_from_mul}"
            );
        }
    }

    #[test]
    fn iec_curve_breakpoints_and_round_trips() {
        let curve = FaderCurve::Iec;

        let breakpoints = [
            (1.0_f32, 0.0_f32),
            (0.75, -9.0),
            (0.50, -20.0),
            (0.30, -30.0),
            (0.15, -40.0),
            (0.075, -50.0),
            (0.025, -60.0),
            (0.010, -114.0),
        ];

        for (def, expected_db) in breakpoints {
            let db = curve.deflection_to_db(def);
            assert!(
                (db - expected_db).abs() < 1e-4,
                "IEC def={def} expected {expected_db} dB, got {db}"
            );
            let back = curve.db_to_deflection(expected_db);
            assert!(
                (back - def).abs() < 1e-5,
                "IEC db={expected_db} expected def={def}, got {back}"
            );
        }

        assert_eq!(curve.deflection_to_db(0.0), f32::NEG_INFINITY);
        assert_eq!(curve.deflection_to_db(0.0005), f32::NEG_INFINITY);
        assert_eq!(curve.db_to_deflection(-120.0), 0.0);
        assert_eq!(curve.db_to_deflection(f32::NEG_INFINITY), 0.0);

        // Dense round-trip across the full invertible IEC range [0.01, 1.0].
        for i in 10..=1000 {
            let def = i as f32 / 1000.0;
            let db = curve.deflection_to_db(def);
            let def_back = curve.db_to_deflection(db);
            assert!(
                (def_back - def).abs() < 1e-5,
                "IEC round-trip mismatch at def={def}: db={db}, back={def_back}"
            );
        }
    }

    #[test]
    fn logarithmic_curve_formula_and_round_trips() {
        let curve = FaderCurve::Logarithmic;

        assert_eq!(curve.deflection_to_db(0.0), f32::NEG_INFINITY);
        assert_eq!(curve.deflection_to_db(-0.2), f32::NEG_INFINITY);
        assert_eq!(curve.deflection_to_db(1.0), 0.0);
        assert_eq!(curve.deflection_to_db(1.2), 0.0);
        assert_eq!(curve.db_to_deflection(0.0), 1.0);
        assert_eq!(curve.db_to_deflection(6.0), 1.0);
        assert_eq!(curve.db_to_deflection(-96.0), 0.0);
        assert_eq!(curve.db_to_deflection(-120.0), 0.0);
        assert_eq!(curve.db_to_deflection(f32::NEG_INFINITY), 0.0);

        // Verify exact formula at def = 0.5: -102 * (102/6)^(-0.5) + 6.
        let expected_mid = -102.0_f32 * (102.0_f32 / 6.0_f32).powf(-0.5) + 6.0;
        assert!((curve.deflection_to_db(0.5) - expected_mid).abs() < 1e-5);

        for i in 1..=100 {
            let def = i as f32 / 100.0;
            let db = curve.deflection_to_db(def);
            let def_back = curve.db_to_deflection(db);
            assert!(
                (def_back - def).abs() < 1e-5,
                "log db round-trip mismatch at def={def}: db={db}, back={def_back}"
            );

            let mul = curve.deflection_to_mul(def);
            let def_from_mul = curve.mul_to_deflection(mul);
            assert!(
                (def_from_mul - def).abs() < 1e-5,
                "log mul round-trip mismatch at def={def}: mul={mul}, back={def_from_mul}"
            );
        }
    }

    #[test]
    fn all_curves_are_strictly_monotonic() {
        for curve in [FaderCurve::Cubic, FaderCurve::Iec, FaderCurve::Logarithmic] {
            let mut prev_db = f32::NEG_INFINITY;
            for i in 1..=200 {
                let def = i as f32 / 200.0;
                let db = curve.deflection_to_db(def);
                assert!(
                    db > prev_db,
                    "curve {curve:?} not strictly monotonic at def={def}: {db} <= {prev_db}"
                );
                prev_db = db;
            }
        }
    }
}
