use super::polynomial;
use super::{LensError, LensResult, SignedRational};

pub use polynomial::{compose_odd_radial_polynomials, OddRadialPolynomial};

const MIN_GEOMETRY_NODES: usize = 4;
const MAX_GEOMETRY_NODES: usize = 256;
const MAX_GEOMETRY_PERIMETER_PIXELS: u64 = 1_000_000;
const GEOMETRY_TARGET: f64 = 0.99997;
const GEOMETRY_SCALE_TOLERANCE: f64 = 1.0e-5;
const GEOMETRY_SCALE_MAX_ITERATIONS: usize = 30;

fn validate_geometry_nodes(
    header: SignedRational,
    radii: &[SignedRational],
    arrays: &[&[SignedRational]],
    name: &str,
) -> LensResult<()> {
    let count = radii.len();
    if !(MIN_GEOMETRY_NODES..=MAX_GEOMETRY_NODES).contains(&count) {
        return Err(LensError::InvalidModel(format!(
            "Fuji {name} node count is outside supported bounds"
        )));
    }
    if header.numerator() <= 0 || header.denominator() != count as i32 {
        return Err(LensError::InvalidModel(format!(
            "Fuji {name} header denominator must equal its positive node count"
        )));
    }
    if arrays.iter().any(|values| values.len() != count) {
        return Err(LensError::InvalidModel(format!(
            "Fuji {name} value-array counts differ"
        )));
    }
    let mut previous = f64::NEG_INFINITY;
    for rational in radii {
        let radius = rational.value();
        if !radius.is_finite() || radius < 0.0 || radius <= previous {
            return Err(LensError::InvalidModel(format!(
                "Fuji {name} radii must be finite, nonnegative, and strictly increasing"
            )));
        }
        previous = radius;
    }
    if radii.last().map_or(0.0, |value| value.value()) <= 0.0 {
        return Err(LensError::InvalidModel(format!(
            "Fuji {name} needs a positive radius"
        )));
    }
    if arrays
        .iter()
        .flat_map(|values| values.iter())
        .any(|value| !value.value().is_finite())
    {
        return Err(LensError::InvalidModel(format!(
            "Fuji {name} values must be finite"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FujiDistortionTable {
    header: SignedRational,
    radii: Vec<SignedRational>,
    distortion_percent: Vec<SignedRational>,
}

impl FujiDistortionTable {
    pub fn new(
        header: SignedRational,
        radii: Vec<SignedRational>,
        distortion_percent: Vec<SignedRational>,
    ) -> LensResult<Self> {
        validate_geometry_nodes(
            header,
            &radii,
            &[&distortion_percent],
            "GeometricDistortionParams",
        )?;
        if distortion_percent
            .iter()
            .any(|value| 1.0 + value.value() / 100.0 <= 0.0)
        {
            return Err(LensError::InvalidModel(
                "Fuji distortion percentage produces a nonpositive radius".to_owned(),
            ));
        }
        Ok(Self {
            header,
            radii,
            distortion_percent,
        })
    }

    pub const fn header(&self) -> SignedRational {
        self.header
    }

    pub fn radii(&self) -> &[SignedRational] {
        &self.radii
    }

    pub fn distortion_percent(&self) -> &[SignedRational] {
        &self.distortion_percent
    }

    pub fn polynomial(&self) -> LensResult<OddRadialPolynomial> {
        let output = self
            .radii
            .iter()
            .map(|value| value.value())
            .collect::<Vec<_>>();
        let input = output
            .iter()
            .zip(&self.distortion_percent)
            .map(|(radius, distortion)| radius / (1.0 + distortion.value() / 100.0))
            .collect::<Vec<_>>();
        OddRadialPolynomial::fit(&input, &output)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FujiChromaticAberrationTable {
    header: SignedRational,
    radii: Vec<SignedRational>,
    red_delta: Vec<SignedRational>,
    blue_delta: Vec<SignedRational>,
    trailing_header: SignedRational,
}

impl FujiChromaticAberrationTable {
    pub fn new(
        header: SignedRational,
        radii: Vec<SignedRational>,
        red_delta: Vec<SignedRational>,
        blue_delta: Vec<SignedRational>,
        trailing_header: SignedRational,
    ) -> LensResult<Self> {
        validate_geometry_nodes(
            header,
            &radii,
            &[&red_delta, &blue_delta],
            "ChromaticAberrationParams",
        )?;
        if trailing_header != header {
            return Err(LensError::InvalidModel(
                "Fuji ChromaticAberrationParams trailing header does not repeat its leading header"
                    .to_owned(),
            ));
        }
        for (channel, values) in [("red", &red_delta), ("blue", &blue_delta)] {
            if values.iter().any(|value| 1.0 + value.value() <= 0.0) {
                return Err(LensError::InvalidModel(format!(
                    "Fuji {channel} chromatic-aberration delta produces a nonpositive radius"
                )));
            }
        }
        Ok(Self {
            header,
            radii,
            red_delta,
            blue_delta,
            trailing_header,
        })
    }

    pub const fn header(&self) -> SignedRational {
        self.header
    }

    pub const fn trailing_header(&self) -> SignedRational {
        self.trailing_header
    }

    pub fn radii(&self) -> &[SignedRational] {
        &self.radii
    }

    pub fn red_delta(&self) -> &[SignedRational] {
        &self.red_delta
    }

    pub fn blue_delta(&self) -> &[SignedRational] {
        &self.blue_delta
    }

    pub fn channel_polynomial(&self, channel: LensChannel) -> LensResult<OddRadialPolynomial> {
        let deltas = match channel {
            LensChannel::Red => &self.red_delta,
            LensChannel::Green => return Ok(OddRadialPolynomial::identity()),
            LensChannel::Blue => &self.blue_delta,
        };
        let input = self
            .radii
            .iter()
            .map(|value| value.value())
            .collect::<Vec<_>>();
        let output = input
            .iter()
            .zip(deltas)
            .map(|(radius, delta)| radius * (1.0 + delta.value()))
            .collect::<Vec<_>>();
        OddRadialPolynomial::fit(&input, &output)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensChannel {
    Red,
    Green,
    Blue,
}

impl LensChannel {
    pub(super) const fn index(self) -> usize {
        match self {
            Self::Red => 0,
            Self::Green => 1,
            Self::Blue => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FujiLensGeometryModel {
    distortion: Option<FujiDistortionTable>,
    chromatic_aberration: Option<FujiChromaticAberrationTable>,
    center_tenths: [i32; 2],
    active_size: [u32; 2],
}

impl FujiLensGeometryModel {
    pub fn new(
        distortion: Option<FujiDistortionTable>,
        chromatic_aberration: Option<FujiChromaticAberrationTable>,
        center_tenths: [i32; 2],
        active_size: [u32; 2],
    ) -> LensResult<Self> {
        if distortion.is_none() && chromatic_aberration.is_none() {
            return Err(LensError::InvalidModel(
                "Fuji lens geometry model contains no warp tables".to_owned(),
            ));
        }
        if active_size[0] == 0 || active_size[1] == 0 {
            return Err(LensError::InvalidModel(
                "Fuji lens geometry active image size must be positive".to_owned(),
            ));
        }
        Ok(Self {
            distortion,
            chromatic_aberration,
            center_tenths,
            active_size,
        })
    }

    pub fn distortion(&self) -> Option<&FujiDistortionTable> {
        self.distortion.as_ref()
    }

    pub fn chromatic_aberration(&self) -> Option<&FujiChromaticAberrationTable> {
        self.chromatic_aberration.as_ref()
    }

    pub const fn center_tenths(&self) -> [i32; 2] {
        self.center_tenths
    }

    pub const fn active_size(&self) -> [u32; 2] {
        self.active_size
    }

    pub fn build_warp(&self) -> LensResult<FujiLensWarp> {
        let crop = [0, 0, self.active_size[1], self.active_size[0]];
        let width = self.active_size[0];
        let height = self.active_size[1];
        let center = [
            (f64::from(width) - 1.0) / 2.0 + f64::from(self.center_tenths[0]) / 10.0,
            (f64::from(height) - 1.0) / 2.0 + f64::from(self.center_tenths[1]) / 10.0,
        ];
        let radius_normalization = 2.0 / f64::hypot(f64::from(width), f64::from(height));

        let raw_distortion = self
            .distortion
            .as_ref()
            .map_or(Ok(OddRadialPolynomial::identity()), |table| {
                table.polynomial()
            })?;
        let (geometry_scale, maximum, worst_radius, scaled_distortion) =
            if self.distortion.is_some() {
                let (scale, maximum, worst_radius) = geometry_scale_details(raw_distortion, crop)?;
                (
                    scale,
                    maximum,
                    worst_radius,
                    raw_distortion.bake_coordinate_scale(scale)?,
                )
            } else {
                (1.0, 1.0, 0.0, raw_distortion)
            };
        let (raw_red, raw_blue) = if let Some(table) = &self.chromatic_aberration {
            (
                table.channel_polynomial(LensChannel::Red)?,
                table.channel_polynomial(LensChannel::Blue)?,
            )
        } else {
            (
                OddRadialPolynomial::identity(),
                OddRadialPolynomial::identity(),
            )
        };
        let red = compose_odd_radial_polynomials(scaled_distortion, raw_red)?;
        let blue = compose_odd_radial_polynomials(scaled_distortion, raw_blue)?;
        Ok(FujiLensWarp {
            active_size: self.active_size,
            center,
            radius_normalization,
            geometry_scale,
            unscaled_boundary_max: maximum,
            boundary_worst_radius: worst_radius,
            distortion_polynomial: scaled_distortion,
            channel_polynomials: [red, scaled_distortion, blue],
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FujiLensWarp {
    active_size: [u32; 2],
    center: [f64; 2],
    radius_normalization: f64,
    geometry_scale: f64,
    unscaled_boundary_max: f64,
    boundary_worst_radius: f64,
    distortion_polynomial: OddRadialPolynomial,
    channel_polynomials: [OddRadialPolynomial; 3],
}

impl FujiLensWarp {
    #[allow(clippy::too_many_arguments)]
    pub fn new_resolved(
        active_size: [u32; 2],
        center: [f64; 2],
        radius_normalization: f64,
        geometry_scale: f64,
        unscaled_boundary_max: f64,
        boundary_worst_radius: f64,
        distortion_polynomial: OddRadialPolynomial,
        red_polynomial: OddRadialPolynomial,
        green_polynomial: OddRadialPolynomial,
        blue_polynomial: OddRadialPolynomial,
    ) -> LensResult<Self> {
        if active_size[0] == 0
            || active_size[1] == 0
            || !center.iter().all(|value| value.is_finite())
            || !radius_normalization.is_finite()
            || radius_normalization <= 0.0
            || !geometry_scale.is_finite()
            || geometry_scale <= 0.0
            || !unscaled_boundary_max.is_finite()
            || !boundary_worst_radius.is_finite()
        {
            return Err(LensError::InvalidModel(
                "resolved Fuji lens warp geometry is invalid".to_owned(),
            ));
        }
        Ok(Self {
            active_size,
            center,
            radius_normalization,
            geometry_scale,
            unscaled_boundary_max,
            boundary_worst_radius,
            distortion_polynomial,
            channel_polynomials: [red_polynomial, green_polynomial, blue_polynomial],
        })
    }

    pub const fn active_size(self) -> [u32; 2] {
        self.active_size
    }

    pub const fn center(self) -> [f64; 2] {
        self.center
    }

    pub const fn radius_normalization(self) -> f64 {
        self.radius_normalization
    }

    pub const fn geometry_scale(self) -> f64 {
        self.geometry_scale
    }

    pub const fn unscaled_boundary_max(self) -> f64 {
        self.unscaled_boundary_max
    }

    pub const fn boundary_worst_radius(self) -> f64 {
        self.boundary_worst_radius
    }

    pub const fn distortion_polynomial(self) -> OddRadialPolynomial {
        self.distortion_polynomial
    }

    pub const fn channel_polynomial(self, channel: LensChannel) -> OddRadialPolynomial {
        self.channel_polynomials[channel.index()]
    }

    pub fn is_identity(self) -> bool {
        self.channel_polynomials
            .iter()
            .all(|polynomial| polynomial.is_identity())
    }

    pub fn has_chromatic_aberration(self) -> bool {
        self.channel_polynomials[0] != self.channel_polynomials[1]
            || self.channel_polynomials[2] != self.channel_polynomials[1]
    }

    pub fn remap_coordinates(self, x: f64, y: f64, channel: LensChannel) -> (f64, f64) {
        let polynomial = self.channel_polynomial(channel);
        if polynomial.is_identity() {
            return (x, y);
        }
        let normalized_x = (x - self.center[0]) * self.radius_normalization;
        let normalized_y = (y - self.center[1]) * self.radius_normalization;
        let radius = f64::hypot(normalized_x, normalized_y);
        let scale = polynomial.radial_scale(radius);
        (
            self.center[0] + normalized_x * scale / self.radius_normalization,
            self.center[1] + normalized_y * scale / self.radius_normalization,
        )
    }
}

fn geometry_scale_details(
    polynomial: OddRadialPolynomial,
    crop: [u32; 4],
) -> LensResult<(f64, f64, f64)> {
    let [top, left, bottom, right] = crop;
    if right <= left || bottom <= top {
        return Err(LensError::InvalidModel(
            "DefaultCropArea must have positive width and height".to_owned(),
        ));
    }
    let width = right - left;
    let height = bottom - top;
    let perimeter = 2_u64 * (u64::from(width) + u64::from(height));
    if perimeter > MAX_GEOMETRY_PERIMETER_PIXELS {
        return Err(LensError::InvalidModel(
            "DefaultCropArea perimeter exceeds the safety limit".to_owned(),
        ));
    }
    let center_x = (f64::from(left) + f64::from(right) - 1.0) / 2.0;
    let center_y = (f64::from(top) + f64::from(bottom) - 1.0) / 2.0;
    let normalization = 2.0 / f64::hypot(f64::from(width), f64::from(height));
    let mut maximum = f64::NEG_INFINITY;
    let mut worst_radius = 0.0;
    let mut consider = |x: u32, y: u32| {
        let radius = f64::hypot(f64::from(x) - center_x, f64::from(y) - center_y) * normalization;
        let factor = polynomial.radial_scale(radius);
        if factor > maximum {
            maximum = factor;
            worst_radius = radius;
        }
    };
    for x in left..right {
        consider(x, top);
    }
    if bottom - 1 != top {
        for x in left..right {
            consider(x, bottom - 1);
        }
    }
    for y in top..bottom {
        consider(left, y);
    }
    if right - 1 != left {
        for y in top..bottom {
            consider(right - 1, y);
        }
    }
    if !maximum.is_finite() {
        return Err(LensError::InvalidModel(
            "Fuji geometry scale scan produced a non-finite value".to_owned(),
        ));
    }
    if (maximum - GEOMETRY_TARGET).abs() < GEOMETRY_SCALE_TOLERANCE {
        return Ok((1.0, maximum, worst_radius));
    }
    let (mut low, mut high) = if maximum >= GEOMETRY_TARGET {
        (0.5, 1.0)
    } else {
        (1.0, 2.0)
    };
    let mut scale = 1.0;
    for _ in 0..GEOMETRY_SCALE_MAX_ITERATIONS {
        scale = (low + high) / 2.0;
        let query = scale * worst_radius;
        let evaluated = scale * polynomial.radial_scale(query);
        if (evaluated - GEOMETRY_TARGET).abs() < GEOMETRY_SCALE_TOLERANCE {
            break;
        }
        if evaluated >= GEOMETRY_TARGET {
            high = scale;
        } else {
            low = scale;
        }
    }
    Ok((scale, maximum, worst_radius))
}

#[cfg(test)]
pub(super) fn explicit_geometry_scale(
    polynomial: OddRadialPolynomial,
    crop: [u32; 4],
) -> LensResult<f64> {
    geometry_scale_details(polynomial, crop).map(|details| details.0)
}
