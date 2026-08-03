pub(crate) type Matrix3 = [[f64; 3]; 3];

pub(crate) const IDENTITY: Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

pub(crate) fn multiply(left: Matrix3, right: Matrix3) -> Matrix3 {
    let mut output = [[0.0; 3]; 3];
    for row in 0..3 {
        for column in 0..3 {
            output[row][column] = left[row][0] * right[0][column]
                + left[row][1] * right[1][column]
                + left[row][2] * right[2][column];
        }
    }
    output
}

pub(crate) fn transform(matrix: Matrix3, vector: [f64; 3]) -> [f64; 3] {
    [
        matrix[0][0] * vector[0] + matrix[0][1] * vector[1] + matrix[0][2] * vector[2],
        matrix[1][0] * vector[0] + matrix[1][1] * vector[1] + matrix[1][2] * vector[2],
        matrix[2][0] * vector[0] + matrix[2][1] * vector[1] + matrix[2][2] * vector[2],
    ]
}

pub(crate) fn left_diagonal(diagonal: [f64; 3], matrix: Matrix3) -> Matrix3 {
    let mut output = matrix;
    for row in 0..3 {
        for column in 0..3 {
            output[row][column] *= diagonal[row];
        }
    }
    output
}

pub(crate) fn interpolate(first: Matrix3, second: Matrix3, first_weight: f64) -> Matrix3 {
    let mut output = [[0.0; 3]; 3];
    for row in 0..3 {
        for column in 0..3 {
            output[row][column] =
                first_weight * first[row][column] + (1.0 - first_weight) * second[row][column];
        }
    }
    output
}

pub(crate) fn inverse(matrix: Matrix3) -> Option<Matrix3> {
    let a = matrix[0][0];
    let b = matrix[0][1];
    let c = matrix[0][2];
    let d = matrix[1][0];
    let e = matrix[1][1];
    let f = matrix[1][2];
    let g = matrix[2][0];
    let h = matrix[2][1];
    let i = matrix[2][2];

    let cofactor_00 = e * i - f * h;
    let cofactor_01 = c * h - b * i;
    let cofactor_02 = b * f - c * e;
    let cofactor_10 = f * g - d * i;
    let cofactor_11 = a * i - c * g;
    let cofactor_12 = c * d - a * f;
    let cofactor_20 = d * h - e * g;
    let cofactor_21 = b * g - a * h;
    let cofactor_22 = a * e - b * d;
    let determinant = a * cofactor_00 + b * cofactor_10 + c * cofactor_20;
    if !determinant.is_finite() || determinant.abs() <= f64::MIN_POSITIVE {
        return None;
    }
    let reciprocal = 1.0 / determinant;
    let result = [
        [
            cofactor_00 * reciprocal,
            cofactor_01 * reciprocal,
            cofactor_02 * reciprocal,
        ],
        [
            cofactor_10 * reciprocal,
            cofactor_11 * reciprocal,
            cofactor_12 * reciprocal,
        ],
        [
            cofactor_20 * reciprocal,
            cofactor_21 * reciprocal,
            cofactor_22 * reciprocal,
        ],
    ];
    result
        .iter()
        .flatten()
        .all(|value| value.is_finite())
        .then_some(result)
}
