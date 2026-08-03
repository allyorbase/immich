use super::{WhiteBalanceError, Xy};

const TINT_SCALE: f64 = -3000.0;

// Reciprocal megakelvin, 1960 UCS u/v, and isotherm slope. This is the
// Robertson table used by Adobe's public DNG SDK dng_temperature class.
const TEMPERATURE_TABLE: [[f64; 4]; 31] = [
    [0.0, 0.18006, 0.26352, -0.24341],
    [10.0, 0.18066, 0.26589, -0.25479],
    [20.0, 0.18133, 0.26846, -0.26876],
    [30.0, 0.18208, 0.27119, -0.28539],
    [40.0, 0.18293, 0.27407, -0.30470],
    [50.0, 0.18388, 0.27709, -0.32675],
    [60.0, 0.18494, 0.28021, -0.35156],
    [70.0, 0.18611, 0.28342, -0.37915],
    [80.0, 0.18740, 0.28668, -0.40955],
    [90.0, 0.18880, 0.28997, -0.44278],
    [100.0, 0.19032, 0.29326, -0.47888],
    [125.0, 0.19462, 0.30141, -0.58204],
    [150.0, 0.19962, 0.30921, -0.70471],
    [175.0, 0.20525, 0.31647, -0.84901],
    [200.0, 0.21142, 0.32312, -1.0182],
    [225.0, 0.21807, 0.32909, -1.2168],
    [250.0, 0.22511, 0.33439, -1.4512],
    [275.0, 0.23247, 0.33904, -1.7298],
    [300.0, 0.24010, 0.34308, -2.0637],
    [325.0, 0.24702, 0.34655, -2.4681],
    [350.0, 0.25591, 0.34951, -2.9641],
    [375.0, 0.26400, 0.35200, -3.5814],
    [400.0, 0.27218, 0.35407, -4.3633],
    [425.0, 0.28039, 0.35577, -5.3762],
    [450.0, 0.28863, 0.35714, -6.7262],
    [475.0, 0.29685, 0.35823, -8.5955],
    [500.0, 0.30505, 0.35907, -11.324],
    [525.0, 0.31320, 0.35968, -15.628],
    [550.0, 0.32129, 0.36011, -23.325],
    [575.0, 0.32931, 0.36038, -40.770],
    [600.0, 0.33724, 0.36051, -116.45],
];

pub fn lightroom_temperature_from_position(position: f64) -> Result<f64, WhiteBalanceError> {
    if !position.is_finite() || !(0.0..=100.0).contains(&position) {
        return Err(WhiteBalanceError::InvalidTemperaturePosition(position));
    }
    Ok(if position <= 59.0 {
        2000.0 + 100.0 * position
    } else if position <= 69.5 {
        7900.0 + 200.0 * (position - 59.0)
    } else if position <= 83.5 {
        10_000.0 + 500.0 * (position - 69.5)
    } else {
        17_000.0 + 2000.0 * (position - 83.5)
    })
}

pub fn lightroom_temperature_to_position(temperature: f64) -> Result<f64, WhiteBalanceError> {
    if !temperature.is_finite() || !(2000.0..=50_000.0).contains(&temperature) {
        return Err(WhiteBalanceError::InvalidTemperature(temperature));
    }
    Ok(if temperature <= 7900.0 {
        (temperature - 2000.0) / 100.0
    } else if temperature <= 10_000.0 {
        59.0 + (temperature - 7900.0) / 200.0
    } else if temperature <= 17_000.0 {
        69.5 + (temperature - 10_000.0) / 500.0
    } else {
        83.5 + (temperature - 17_000.0) / 2000.0
    })
}

pub fn lightroom_tint_from_position(position: f64) -> Result<f64, WhiteBalanceError> {
    if !position.is_finite() || !(0.0..=100.0).contains(&position) {
        return Err(WhiteBalanceError::InvalidTintPosition(position));
    }
    Ok(3.0 * position - 150.0)
}

pub fn lightroom_tint_to_position(tint: f64) -> Result<f64, WhiteBalanceError> {
    if !tint.is_finite() || !(-150.0..=150.0).contains(&tint) {
        return Err(WhiteBalanceError::InvalidTint(tint));
    }
    Ok((tint + 150.0) / 3.0)
}

pub fn temperature_tint_to_xy(temperature: f64, tint: f64) -> Result<Xy, WhiteBalanceError> {
    if !temperature.is_finite() || temperature <= 0.0 {
        return Err(WhiteBalanceError::InvalidTemperature(temperature));
    }
    if !tint.is_finite() {
        return Err(WhiteBalanceError::InvalidTint(tint));
    }

    let reciprocal = 1.0e6 / temperature;
    let offset = tint / TINT_SCALE;
    for index in 0..TEMPERATURE_TABLE.len() - 1 {
        let first = TEMPERATURE_TABLE[index];
        let second = TEMPERATURE_TABLE[index + 1];
        if reciprocal < second[0] || index == TEMPERATURE_TABLE.len() - 2 {
            let fraction = (second[0] - reciprocal) / (second[0] - first[0]);
            let mut u = first[1] * fraction + second[1] * (1.0 - fraction);
            let mut v = first[2] * fraction + second[2] * (1.0 - fraction);

            let first_length = first[3].hypot(1.0);
            let second_length = second[3].hypot(1.0);
            let mut direction_u = fraction / first_length + (1.0 - fraction) / second_length;
            let mut direction_v =
                first[3] * fraction / first_length + second[3] * (1.0 - fraction) / second_length;
            let direction_length = direction_u.hypot(direction_v);
            direction_u /= direction_length;
            direction_v /= direction_length;
            u += direction_u * offset;
            v += direction_v * offset;

            let denominator = u - 4.0 * v + 2.0;
            return Xy::new(1.5 * u / denominator, v / denominator);
        }
    }
    Err(WhiteBalanceError::TemperatureProjectionFailed)
}

pub fn xy_to_temperature_tint(xy: Xy) -> Result<(f64, f64), WhiteBalanceError> {
    let denominator = 1.5 - xy.x + 6.0 * xy.y;
    let u = 2.0 * xy.x / denominator;
    let v = 3.0 * xy.y / denominator;
    let mut last_distance = 0.0;
    let mut last_dv = 0.0;
    let mut last_du = 0.0;

    for index in 1..TEMPERATURE_TABLE.len() {
        let row = TEMPERATURE_TABLE[index];
        let length = row[3].hypot(1.0);
        let mut du = 1.0 / length;
        let mut dv = row[3] / length;
        let uu = u - row[1];
        let vv = v - row[2];
        let mut distance = -uu * dv + vv * du;
        if distance <= 0.0 || index == TEMPERATURE_TABLE.len() - 1 {
            distance = (-distance).max(0.0);
            let fraction = if index == 1 {
                0.0
            } else {
                distance / (last_distance + distance)
            };
            let previous = TEMPERATURE_TABLE[index - 1];
            let reciprocal = previous[0] * fraction + row[0] * (1.0 - fraction);
            let temperature = 1.0e6 / reciprocal;

            let locus_u = previous[1] * fraction + row[1] * (1.0 - fraction);
            let locus_v = previous[2] * fraction + row[2] * (1.0 - fraction);
            let residual_u = u - locus_u;
            let residual_v = v - locus_v;
            du = du * (1.0 - fraction) + last_du * fraction;
            dv = dv * (1.0 - fraction) + last_dv * fraction;
            let direction_length = du.hypot(dv);
            du /= direction_length;
            dv /= direction_length;
            let tint = (residual_u * du + residual_v * dv) * TINT_SCALE;
            if temperature.is_finite() && tint.is_finite() {
                return Ok((temperature, tint));
            }
            return Err(WhiteBalanceError::TemperatureProjectionFailed);
        }

        last_distance = distance;
        last_du = du;
        last_dv = dv;
    }
    Err(WhiteBalanceError::TemperatureProjectionFailed)
}
