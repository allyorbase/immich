use serde::Serialize;

use super::types::{AuxiliaryAnalysis, GateChecks, GateObserved, RadiometricFeatures};

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct StaticGateThresholds {
    pub minimum_phase_response: f64,
    pub minimum_ecc_correlation: f64,
    pub maximum_gradient_rmse_after: f64,
    pub maximum_central_80_percent_span_ev: f64,
    pub minimum_fraction_within_0_35_ev: f64,
    pub maximum_absolute_median_ev_error: f64,
    pub minimum_tile_fraction_within_0_35_ev: f64,
    pub maximum_tile_central_80_percent_span_ev: f64,
    pub maximum_registration_translation_fraction: f64,
    pub maximum_affine_linear_deviation: f64,
}

impl Default for StaticGateThresholds {
    fn default() -> Self {
        Self {
            minimum_phase_response: 0.93,
            minimum_ecc_correlation: 0.965,
            maximum_gradient_rmse_after: 0.05,
            maximum_central_80_percent_span_ev: 0.17,
            minimum_fraction_within_0_35_ev: 0.98,
            maximum_absolute_median_ev_error: 0.06,
            minimum_tile_fraction_within_0_35_ev: 0.85,
            maximum_tile_central_80_percent_span_ev: 0.65,
            maximum_registration_translation_fraction: 0.01,
            maximum_affine_linear_deviation: 0.02,
        }
    }
}

/// Apply the Python renderer's conjunctive conservative static-scene gate.
pub fn static_gate_decision(
    auxiliaries: &[AuxiliaryAnalysis; 2],
    thresholds: StaticGateThresholds,
) -> (GateChecks, GateObserved) {
    let radiometric_valid = auxiliaries
        .iter()
        .all(|auxiliary| auxiliary.radiometric.is_valid());
    let minimum_ecc_correlation = auxiliaries
        .iter()
        .map(|auxiliary| auxiliary.registration.ecc_correlation)
        .collect::<Option<Vec<_>>>()
        .map(|values| values.into_iter().fold(f64::INFINITY, f64::min));
    let valid_radiometry = || {
        auxiliaries.iter().filter_map(|auxiliary| {
            let RadiometricFeatures::Valid {
                median_ev_error_after_tag_normalization,
                central_80_percent_span_ev,
                fraction_within_0_35_ev,
                minimum_tile_fraction_within_0_35_ev,
                maximum_tile_central_80_percent_span_ev,
                ..
            } = &auxiliary.radiometric
            else {
                return None;
            };
            Some([
                *median_ev_error_after_tag_normalization,
                *central_80_percent_span_ev,
                *fraction_within_0_35_ev,
                *minimum_tile_fraction_within_0_35_ev,
                *maximum_tile_central_80_percent_span_ev,
            ])
        })
    };
    let observed = GateObserved {
        minimum_phase_response: auxiliaries
            .iter()
            .map(|item| item.registration.phase_response)
            .fold(f64::INFINITY, f64::min),
        minimum_ecc_correlation,
        maximum_gradient_rmse_after: auxiliaries
            .iter()
            .map(|item| item.registration.gradient_rmse_after)
            .fold(f64::NEG_INFINITY, f64::max),
        maximum_central_80_percent_span_ev: radiometric_valid.then(|| {
            valid_radiometry()
                .map(|values| values[1])
                .fold(f64::NEG_INFINITY, f64::max)
        }),
        minimum_fraction_within_0_35_ev: radiometric_valid.then(|| {
            valid_radiometry()
                .map(|values| values[2])
                .fold(f64::INFINITY, f64::min)
        }),
        maximum_absolute_median_ev_error: radiometric_valid.then(|| {
            valid_radiometry()
                .map(|values| values[0].abs())
                .fold(f64::NEG_INFINITY, f64::max)
        }),
        minimum_tile_fraction_within_0_35_ev: radiometric_valid.then(|| {
            valid_radiometry()
                .map(|values| values[3])
                .fold(f64::INFINITY, f64::min)
        }),
        maximum_tile_central_80_percent_span_ev: radiometric_valid.then(|| {
            valid_radiometry()
                .map(|values| values[4])
                .fold(f64::NEG_INFINITY, f64::max)
        }),
        maximum_registration_translation_fraction: auxiliaries
            .iter()
            .map(|item| item.registration.translation_fraction_of_long_edge)
            .fold(f64::NEG_INFINITY, f64::max),
        maximum_affine_linear_deviation: auxiliaries
            .iter()
            .map(|item| item.registration.affine_linear_deviation_from_identity)
            .fold(f64::NEG_INFINITY, f64::max),
    };
    let checks = GateChecks {
        radiometric_samples: radiometric_valid,
        phase_response: observed.minimum_phase_response >= thresholds.minimum_phase_response,
        ecc_correlation: observed
            .minimum_ecc_correlation
            .is_some_and(|value| value >= thresholds.minimum_ecc_correlation),
        gradient_rmse: observed.maximum_gradient_rmse_after
            <= thresholds.maximum_gradient_rmse_after,
        radiometric_span: observed
            .maximum_central_80_percent_span_ev
            .is_some_and(|value| value <= thresholds.maximum_central_80_percent_span_ev),
        radiometric_consistent_fraction: observed
            .minimum_fraction_within_0_35_ev
            .is_some_and(|value| value >= thresholds.minimum_fraction_within_0_35_ev),
        radiometric_median: observed
            .maximum_absolute_median_ev_error
            .is_some_and(|value| value <= thresholds.maximum_absolute_median_ev_error),
        tile_radiometric_consistent_fraction: observed
            .minimum_tile_fraction_within_0_35_ev
            .is_some_and(|value| value >= thresholds.minimum_tile_fraction_within_0_35_ev),
        tile_radiometric_span: observed
            .maximum_tile_central_80_percent_span_ev
            .is_some_and(|value| value <= thresholds.maximum_tile_central_80_percent_span_ev),
        registration_translation: observed.maximum_registration_translation_fraction
            <= thresholds.maximum_registration_translation_fraction,
        affine_linear_part: observed.maximum_affine_linear_deviation
            <= thresholds.maximum_affine_linear_deviation,
    };
    (checks, observed)
}
