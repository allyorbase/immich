use super::{DecodedOrientation, LensError, LensResult, SignedRational};

const MIN_TRANSMISSION: f64 = 0.0625;
const MAX_TRANSMISSION: f64 = 16.0;
const NODE_TRANSMISSION_CAP: f64 = 1.2;
const MAX_VIGNETTE_NODES: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub struct FujiVignetteModel {
    radius_reference_pixels: i32,
    radius_fractions: Vec<SignedRational>,
    transmission_percent: Vec<SignedRational>,
    center_tenths: [i32; 2],
    active_size: [u32; 2],
    tiff_orientation: u16,
    piecewise_points: Vec<[f64; 2]>,
}

impl FujiVignetteModel {
    pub fn new(
        radius_reference_pixels: i32,
        radius_fractions: Vec<SignedRational>,
        transmission_percent: Vec<SignedRational>,
        center_tenths: [i32; 2],
        active_size: [u32; 2],
        tiff_orientation: u16,
    ) -> LensResult<Self> {
        if radius_reference_pixels <= 0 {
            return Err(LensError::InvalidModel(
                "Fuji vignette radius reference must be positive".to_owned(),
            ));
        }
        if !(2..=MAX_VIGNETTE_NODES).contains(&radius_fractions.len()) {
            return Err(LensError::InvalidModel(
                "Fuji vignette node count is outside supported bounds".to_owned(),
            ));
        }
        if transmission_percent.len() != radius_fractions.len() {
            return Err(LensError::InvalidModel(
                "Fuji vignette radius and transmission node counts differ".to_owned(),
            ));
        }
        if active_size[0] == 0 || active_size[1] == 0 {
            return Err(LensError::InvalidModel(
                "Fuji vignette active image size must be positive".to_owned(),
            ));
        }
        if !(1..=8).contains(&tiff_orientation) {
            return Err(LensError::InvalidModel(
                "TIFF Orientation must be an integer from 1 through 8".to_owned(),
            ));
        }
        let mut previous = f64::NEG_INFINITY;
        let mut has_positive = false;
        for radius in &radius_fractions {
            let value = radius.value();
            if !value.is_finite() || value < 0.0 || value < previous {
                return Err(LensError::InvalidModel(
                    "Fuji vignette radius fractions must be finite, nonnegative, and nondecreasing"
                        .to_owned(),
                ));
            }
            previous = value;
            has_positive |= value > 0.0;
        }
        if !has_positive {
            return Err(LensError::InvalidModel(
                "Fuji vignette profile has no positive radius node".to_owned(),
            ));
        }
        if transmission_percent
            .iter()
            .any(|value| !value.value().is_finite())
        {
            return Err(LensError::InvalidModel(
                "Fuji vignette transmissions must be finite".to_owned(),
            ));
        }
        let piecewise_points = build_piecewise_points(
            radius_reference_pixels,
            &radius_fractions,
            &transmission_percent,
        );
        Ok(Self {
            radius_reference_pixels,
            radius_fractions,
            transmission_percent,
            center_tenths,
            active_size,
            tiff_orientation,
            piecewise_points,
        })
    }

    pub const fn radius_reference_pixels(&self) -> i32 {
        self.radius_reference_pixels
    }

    pub fn radius_fractions(&self) -> &[SignedRational] {
        &self.radius_fractions
    }

    pub fn transmission_percent(&self) -> &[SignedRational] {
        &self.transmission_percent
    }

    pub const fn center_tenths(&self) -> [i32; 2] {
        self.center_tenths
    }

    pub const fn active_size(&self) -> [u32; 2] {
        self.active_size
    }

    pub const fn tiff_orientation(&self) -> u16 {
        self.tiff_orientation
    }

    pub fn default_orientation(&self) -> LensResult<DecodedOrientation> {
        DecodedOrientation::from_tiff(self.tiff_orientation)
    }

    pub fn center_offset_pixels(&self) -> [f64; 2] {
        [
            f64::from(self.center_tenths[0]) / 10.0,
            f64::from(self.center_tenths[1]) / 10.0,
        ]
    }

    pub fn active_center_pixels(&self) -> [f64; 2] {
        let offset = self.center_offset_pixels();
        [
            f64::from(self.active_size[0]) / 2.0 + offset[0],
            f64::from(self.active_size[1]) / 2.0 + offset[1],
        ]
    }

    pub fn transmission_at_radius_pixels(&self, radius: f64) -> f64 {
        let query = radius.max(0.0);
        let first = self.piecewise_points[0];
        if query <= first[0] {
            return first[1];
        }
        for pair in self.piecewise_points.windows(2) {
            let left = pair[0];
            let right = pair[1];
            if query <= right[0] {
                let fraction = (query - left[0]) / (right[0] - left[0]);
                return left[1] + fraction * (right[1] - left[1]);
            }
        }
        self.piecewise_points
            .last()
            .expect("vignette has a leading point")[1]
    }

    pub fn gain_at_squared_radius_pixels(&self, squared_radius: f64) -> f64 {
        let radius = squared_radius.max(0.0).sqrt();
        self.transmission_at_radius_pixels(radius)
            .clamp(MIN_TRANSMISSION, MAX_TRANSMISSION)
            .recip()
    }

    pub fn gain_at_radius_pixels(&self, radius: f64) -> f64 {
        let query = radius.max(0.0);
        self.gain_at_squared_radius_pixels(query * query)
    }

    pub(super) fn gain_for_native_preview_pixel(
        &self,
        native_x: f64,
        native_y: f64,
        preview_native_size: [u32; 2],
    ) -> f32 {
        let center = self.active_center_pixels();
        let step_x = f64::from(self.active_size[0]) / f64::from(preview_native_size[0]);
        let step_y = f64::from(self.active_size[1]) / f64::from(preview_native_size[1]);
        let full_x = (native_x + 0.5) * step_x;
        let full_y = (native_y + 0.5) * step_y;
        let delta_x = full_x - center[0];
        let delta_y = full_y - center[1];
        self.gain_at_squared_radius_pixels(delta_x * delta_x + delta_y * delta_y) as f32
    }
}

fn build_piecewise_points(
    radius_reference_pixels: i32,
    radius_fractions: &[SignedRational],
    transmission_percent: &[SignedRational],
) -> Vec<[f64; 2]> {
    let mut raw_points = vec![[0.0, 1.0]];
    let mut previous_transmission = 1.0;
    for (radius, transmission) in radius_fractions.iter().zip(transmission_percent) {
        let radius = f64::from(radius_reference_pixels) * radius.value();
        if radius <= 0.0 {
            continue;
        }
        let transmission = (transmission.value() / 100.0)
            .min(NODE_TRANSMISSION_CAP)
            .min(previous_transmission);
        raw_points.push([radius, transmission]);
        previous_transmission = transmission;
    }

    let mut result = Vec::with_capacity(raw_points.len());
    let mut index = 0;
    while index < raw_points.len() {
        let mut end = index + 1;
        let mut value_sum = raw_points[index][1];
        while end < raw_points.len() && raw_points[end][0] == raw_points[index][0] {
            value_sum += raw_points[end][1];
            end += 1;
        }
        result.push([raw_points[index][0], value_sum / (end - index) as f64]);
        index = end;
    }
    result
}
