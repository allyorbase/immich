use super::{LensError, LensResult};

pub(super) const FIT_SAMPLE_COUNT: usize = 33;

/// Degree-seven odd radial mapping `r -> c0*r + c1*r^3 + ...`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OddRadialPolynomial {
    coefficients: [f64; 4],
}

impl OddRadialPolynomial {
    pub fn new(coefficients: [f64; 4]) -> LensResult<Self> {
        if !coefficients.iter().all(|value| value.is_finite()) {
            return Err(LensError::InvalidModel(
                "radial polynomial coefficients must be finite".to_owned(),
            ));
        }
        Ok(Self { coefficients })
    }

    pub const fn identity() -> Self {
        Self {
            coefficients: [1.0, 0.0, 0.0, 0.0],
        }
    }

    pub const fn coefficients(self) -> [f64; 4] {
        self.coefficients
    }

    pub fn is_identity(self) -> bool {
        self.coefficients[0] == 1.0
            && self.coefficients[1] == 0.0
            && self.coefficients[2] == 0.0
            && self.coefficients[3] == 0.0
    }

    pub fn evaluate(self, radius: f64) -> f64 {
        let squared = radius * radius;
        radius
            * (self.coefficients[0]
                + squared
                    * (self.coefficients[1]
                        + squared * (self.coefficients[2] + squared * self.coefficients[3])))
    }

    pub fn radial_scale(self, radius: f64) -> f64 {
        let squared = radius * radius;
        self.coefficients[0]
            + squared
                * (self.coefficients[1]
                    + squared * (self.coefficients[2] + squared * self.coefficients[3]))
    }

    pub fn bake_coordinate_scale(self, scale: f64) -> LensResult<Self> {
        if !scale.is_finite() || scale <= 0.0 {
            return Err(LensError::InvalidModel(
                "geometry coordinate scale must be finite and positive".to_owned(),
            ));
        }
        let scale2 = scale * scale;
        Self::new([
            self.coefficients[0] * scale,
            self.coefficients[1] * scale * scale2,
            self.coefficients[2] * scale * scale2 * scale2,
            self.coefficients[3] * scale * scale2 * scale2 * scale2,
        ])
    }

    /// Least-squares fit in the `[r, r^3, r^5, r^7]` basis.
    ///
    /// A four-column Householder QR is used instead of forming the normal
    /// equations. It has constant auxiliary storage and remains stable for the
    /// mildly ill-conditioned Fuji radius tables.
    pub fn fit(input_radii: &[f64], output_radii: &[f64]) -> LensResult<Self> {
        if input_radii.len() != output_radii.len() || input_radii.len() < 4 {
            return Err(LensError::InvalidModel(
                "radial fit requires equal vectors with at least four samples".to_owned(),
            ));
        }
        if !input_radii.iter().all(|value| value.is_finite())
            || !output_radii.iter().all(|value| value.is_finite())
        {
            return Err(LensError::InvalidModel(
                "radial fit samples must be finite".to_owned(),
            ));
        }
        if input_radii == output_radii {
            return Ok(Self::identity());
        }

        let rows = input_radii.len();
        let mut matrix = Vec::with_capacity(rows * 4);
        for &radius in input_radii {
            let squared = radius * radius;
            matrix.extend_from_slice(&[
                radius,
                radius * squared,
                radius * squared * squared,
                radius * squared * squared * squared,
            ]);
        }
        let mut right_hand_side = output_radii.to_vec();
        for column in 0..4 {
            let norm = (column..rows)
                .map(|row| matrix[row * 4 + column])
                .fold(0.0_f64, f64::hypot);
            if !norm.is_finite() || norm <= f64::EPSILON {
                return Err(LensError::InvalidModel(
                    "radial samples do not determine an odd degree-seven polynomial".to_owned(),
                ));
            }
            let first = matrix[column * 4 + column];
            let reflected = if first >= 0.0 { -norm } else { norm };
            let mut vector = Vec::with_capacity(rows - column);
            vector.push(first - reflected);
            vector.extend((column + 1..rows).map(|row| matrix[row * 4 + column]));
            let denominator = vector.iter().map(|value| value * value).sum::<f64>();
            if denominator == 0.0 || !denominator.is_finite() {
                return Err(LensError::InvalidModel(
                    "radial fit Householder vector is degenerate".to_owned(),
                ));
            }
            let factor = 2.0 / denominator;
            for target_column in column..4 {
                let dot = vector
                    .iter()
                    .enumerate()
                    .map(|(offset, value)| value * matrix[(column + offset) * 4 + target_column])
                    .sum::<f64>();
                for (offset, value) in vector.iter().enumerate() {
                    matrix[(column + offset) * 4 + target_column] -= factor * value * dot;
                }
            }
            let dot = vector
                .iter()
                .enumerate()
                .map(|(offset, value)| value * right_hand_side[column + offset])
                .sum::<f64>();
            for (offset, value) in vector.iter().enumerate() {
                right_hand_side[column + offset] -= factor * value * dot;
            }
        }

        let mut coefficients = [0.0_f64; 4];
        for row in (0..4).rev() {
            let known = (row + 1..4)
                .map(|column| matrix[row * 4 + column] * coefficients[column])
                .sum::<f64>();
            let diagonal = matrix[row * 4 + row];
            if diagonal.abs() <= f64::EPSILON || !diagonal.is_finite() {
                return Err(LensError::InvalidModel(
                    "radial fit matrix is rank deficient".to_owned(),
                ));
            }
            coefficients[row] = (right_hand_side[row] - known) / diagonal;
        }
        for coefficient in &mut coefficients {
            if coefficient.abs() < 1.0e-15 {
                *coefficient = 0.0;
            }
        }
        Self::new(coefficients)
    }
}

pub fn compose_odd_radial_polynomials(
    first: OddRadialPolynomial,
    second: OddRadialPolynomial,
) -> LensResult<OddRadialPolynomial> {
    if first.is_identity() {
        return Ok(second);
    }
    if second.is_identity() {
        return Ok(first);
    }
    let mut inputs = [0.0_f64; FIT_SAMPLE_COUNT];
    let mut outputs = [0.0_f64; FIT_SAMPLE_COUNT];
    for index in 0..FIT_SAMPLE_COUNT {
        let radius = index as f64 / 32.0;
        inputs[index] = radius;
        outputs[index] = second.evaluate(first.evaluate(radius));
    }
    OddRadialPolynomial::fit(&inputs, &outputs)
}
