//! Pointwise, bounded-memory color transforms used by the native renderer.
//!
//! Every transform operates directly on an interleaved RGB `f32` tile.  The
//! profile/table data is immutable and shared between requests; applying it
//! allocates no image-sized scratch buffers.

mod dcp;
mod profile;
mod rgb_table;

pub use dcp::{DcpProfile, HsvMap, ToneCurve, ValueEncoding};
pub use profile::CreativeProfile;
pub use rgb_table::RgbTable;

use std::fmt;

/// Errors produced while parsing a profile or applying a color transform.
#[derive(Debug, Clone, PartialEq)]
pub enum ColorError {
    InvalidBufferLength(usize),
    InvalidData(String),
    MissingData(&'static str),
    NonFiniteInput {
        pixel: usize,
        channel: usize,
    },
    OutOfRangeInput {
        pixel: usize,
        channel: usize,
        value: f32,
    },
    AmountOutOfRange {
        amount: f64,
        minimum: f64,
        maximum: f64,
    },
    Unsupported(String),
}

impl ColorError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidData(message.into())
    }
}

impl fmt::Display for ColorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBufferLength(length) => write!(
                formatter,
                "interleaved RGB buffer length {length} is not divisible by three"
            ),
            Self::InvalidData(message) => formatter.write_str(message),
            Self::MissingData(name) => write!(formatter, "profile does not contain {name}"),
            Self::NonFiniteInput { pixel, channel } => {
                write!(formatter, "pixel {pixel}, channel {channel} is not finite")
            }
            Self::OutOfRangeInput {
                pixel,
                channel,
                value,
            } => write!(
                formatter,
                "pixel {pixel}, channel {channel} value {value} is outside [0, 1]"
            ),
            Self::AmountOutOfRange {
                amount,
                minimum,
                maximum,
            } => write!(
                formatter,
                "amount {amount} is outside [{minimum}, {maximum}]"
            ),
            Self::Unsupported(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ColorError {}

pub(crate) fn validate_rgb_buffer(rgb: &[f32]) -> Result<(), ColorError> {
    if rgb.len() % 3 != 0 {
        return Err(ColorError::InvalidBufferLength(rgb.len()));
    }
    Ok(())
}

#[cfg(test)]
mod integration_tests {
    use std::env;
    use std::fs;
    use std::path::PathBuf;

    use sha2::{Digest, Sha256};

    use super::{CreativeProfile, ValueEncoding};

    const ALL_PROFILE_ORACLE: [(&str, &str, Option<&str>, &str); 20] = [
        (
            "provia-standard",
            "provia-standard.dcp",
            None,
            "02965a30a4fea019087d35e8638f35961789990900de9beae86e64b6cc797be1",
        ),
        (
            "velvia-vivid",
            "velvia-vivid.dcp",
            None,
            "684a5e596bdd1e2be86b423aa265ee11484f0ee4acb287a9eee24ac7411ced55",
        ),
        (
            "astia-soft",
            "astia-soft.dcp",
            None,
            "2d8c14a185fdc45348e2052094f8f9ca2d85274a598b14f9d796f00cb0810e68",
        ),
        (
            "classic-chrome",
            "classic-chrome.dcp",
            None,
            "72d9c05fd5deb8bd9e7ec7042942b94165ba2c5568b343a496ef9a6af3e32ef8",
        ),
        (
            "reala-ace-v2",
            "reala-ace-v2.dcp",
            None,
            "e7036621fa7cb9977b971db3fe966f3a2e50d16868471d3cc11ea2d90d2f2841",
        ),
        (
            "pro-neg-hi",
            "pro-neg-hi.dcp",
            None,
            "95f80141044ec05edda21ce5ce3dc889b48a6ea8443d9f65929e02c018b0de85",
        ),
        (
            "pro-neg-std",
            "pro-neg-std.dcp",
            None,
            "e7d9ab92e77ec5b46842c9d411c06ee0c20a94e0ce037594c9ca772f2c554aa3",
        ),
        (
            "classic-neg",
            "provia-standard.dcp",
            Some("classic-neg.rgbtable"),
            "4f55bdefbdba94da77e239bec5245c099a8b3bf63e7b3fb0a7dfcb9126b01939",
        ),
        (
            "nostalgic-neg",
            "provia-standard.dcp",
            Some("nostalgic-neg.rgbtable"),
            "7d430dea32ceb4f1d9849571c7865c81abed33365a2c9989fa6f50bf691b9db9",
        ),
        (
            "eterna-cinema",
            "eterna-cinema.dcp",
            None,
            "4787129d049dd3c7a95937042e7c1e891b1581c99669823fafa019bf30ef9507",
        ),
        (
            "bleach-bypass",
            "provia-standard.dcp",
            Some("bleach-bypass.rgbtable"),
            "1ea7e2e1308797873784ae2138853645d0182b6cf561135222782407fd0bfe79",
        ),
        (
            "acros",
            "acros.dcp",
            None,
            "9cb57a93546bd6b4101ae9d6b222c0b6ea3c2b98322b4bf629356ea4519786b4",
        ),
        (
            "acros-g-filter",
            "acros-g-filter.dcp",
            None,
            "2dc1131f4711eb4a4f5e5c5df89cf787a27132bc174f2bdec645203c853ea07c",
        ),
        (
            "acros-r-filter",
            "acros-r-filter.dcp",
            None,
            "e28c0f7015fc50dc776fea17d984930e9b443cb499910b963b746ce123182298",
        ),
        (
            "acros-ye-filter",
            "acros-ye-filter.dcp",
            None,
            "9053d13bd3d15b962f5d4be55196628d0ee4b63e0689c071911f7b156bb3eff5",
        ),
        (
            "monochrome",
            "monochrome.dcp",
            None,
            "dd5f627a6dfe68d573b9977d9b8fd158d9671ef4b1bb6e1aa9222dedee48f2f3",
        ),
        (
            "monochrome-g-filter",
            "monochrome-g-filter.dcp",
            None,
            "6544287607308e7340b4fd2879f068a589867f93198d816d04b39a17f09a24bf",
        ),
        (
            "monochrome-r-filter",
            "monochrome-r-filter.dcp",
            None,
            "abdc52e651ec731d1f2f7a856ae99a51c05e4bf09e4a4d02559bee116b8ed458",
        ),
        (
            "monochrome-ye-filter",
            "monochrome-ye-filter.dcp",
            None,
            "5eeb0acaa649d7b808125889d72e46ab5ada3651f611b3b6b19401c790b9bb19",
        ),
        (
            "sepia",
            "provia-standard.dcp",
            Some("sepia.rgbtable"),
            "5bc8798e9cef722a90ef730c053a0cfaa1eb9041bafb4b384067609feb255407",
        ),
    ];

    fn oracle_samples() -> Vec<f32> {
        let mut samples = Vec::with_capacity((17usize.pow(3) + 8) * 3);
        for red in 0..=16 {
            for green in 0..=16 {
                for blue in 0..=16 {
                    samples.extend_from_slice(&[
                        red as f32 / 16.0,
                        green as f32 / 16.0,
                        blue as f32 / 16.0,
                    ]);
                }
            }
        }
        samples.extend_from_slice(&[
            0.0,
            0.0,
            0.0,
            1.0,
            1.0,
            1.0,
            0.18,
            0.18,
            0.18,
            1.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
            0.0,
            0.0,
            1.0,
            1.0e-8,
            0.5,
            1.0 - 1.0e-8,
            0.003_130_8,
            0.040_45,
            0.076_302_744,
        ]);
        samples
    }

    #[test]
    fn all_twenty_profiles_match_python_float32_oracle_exactly() {
        let Some(root) = env::var_os("FUJI_PROFILE_ROOT").map(PathBuf::from) else {
            return;
        };
        for (slug, dcp_name, table_name, expected_hash) in ALL_PROFILE_ORACLE {
            let dcp = fs::read(root.join("dcp").join(dcp_name)).expect("read DCP profile");
            let table = table_name
                .map(|name| fs::read(root.join("rgb-tables").join(name)))
                .transpose()
                .expect("read enhanced RGB table");
            let profile = CreativeProfile::from_bytes(&dcp, table.as_deref())
                .expect("parse creative profile");
            let mut output = oracle_samples();
            profile.apply_in_place(&mut output).expect("apply profile");
            let mut digest = Sha256::new();
            for value in output {
                digest.update(value.to_le_bytes());
            }
            assert_eq!(format!("{:x}", digest.finalize()), expected_hash, "{slug}");
        }
    }

    /// Opt-in check against the real, locally extracted profile assets.
    ///
    /// Expected values were produced by the Python implementation from the
    /// same deterministic 7^3 float32 grid. CI without the private profile
    /// mount skips this test; set `FUJI_PROFILE_ROOT` to enable it.
    #[test]
    fn actual_provia_and_nostalgic_grid_matches_python() {
        let Some(root) = env::var_os("FUJI_PROFILE_ROOT").map(PathBuf::from) else {
            return;
        };
        let profile_bytes =
            fs::read(root.join("dcp/provia-standard.dcp")).expect("read actual Provia profile");
        let table_bytes = fs::read(root.join("rgb-tables/nostalgic-neg.rgbtable"))
            .expect("read actual Nostalgic Negative RGB table");
        let profile = CreativeProfile::from_bytes(&profile_bytes, Some(&table_bytes))
            .expect("parse actual Provia and Nostalgic profile");
        assert!(profile.dcp().is_protected());
        assert_eq!(profile.dcp().baseline_exposure_offset(), Some(0.15));
        assert_eq!(
            profile
                .dcp()
                .look_table()
                .expect("Provia look table")
                .dimensions(),
            [90, 16, 16]
        );
        assert_eq!(
            profile
                .dcp()
                .look_table()
                .expect("Provia look table")
                .encoding(),
            ValueEncoding::Srgb
        );
        assert_eq!(
            profile
                .dcp()
                .tone_curve()
                .expect("Provia tone curve")
                .points()
                .count(),
            128
        );
        let table = profile.rgb_table().expect("Nostalgic table");
        assert_eq!(table.divisions(), 16);
        assert_eq!((table.primaries(), table.gamma(), table.gamut()), (1, 3, 0));

        let levels = [0.0, 0.003_130_8, 0.018, 0.18, 0.5, 0.95, 1.0];
        let mut grid = Vec::with_capacity(levels.len().pow(3) * 3);
        for red in levels {
            for green in levels {
                for blue in levels {
                    grid.extend_from_slice(&[red, green, blue]);
                }
            }
        }
        profile
            .apply_in_place(&mut grid)
            .expect("apply actual creative profile");

        let expected_pixels = [
            (0, [0.001_244_263_8, 0.001_235_884_6, 0.001_190_574_5]),
            (1, [0.001_396_996_6, 0.000_843_887_5, 0.004_141_617_6]),
            (7, [0.000_984_137_5, 0.003_249_658, 0.000_920_726_45]),
            (57, [0.002_639_841, 0.002_518_951_2, 0.002_558_558_2]),
            (171, [0.375_361_5, 0.363_008_86, 0.333_977_94]),
            (222, [0.639_559_27, 0.392_492_1, 0.673_780_26]),
            (300, [0.607_647_36, 0.226_878_39, 0.484_761_98]),
            (342, [0.970_240_5, 0.962_755_5, 0.950_055_4]),
        ];
        for (pixel_index, expected) in expected_pixels {
            let actual = &grid[pixel_index * 3..pixel_index * 3 + 3];
            for channel in 0..3 {
                assert!(
                    (actual[channel] - expected[channel]).abs() <= 4.0e-6,
                    "pixel {pixel_index}, channel {channel}: expected {}, got {}",
                    expected[channel],
                    actual[channel]
                );
            }
        }
        let sums = grid.chunks_exact(3).fold([0.0f64; 3], |mut sums, pixel| {
            for channel in 0..3 {
                sums[channel] += f64::from(pixel[channel]);
            }
            sums
        });
        for (actual, expected) in sums.into_iter().zip([
            147.500_974_166_090_6,
            140.421_221_747_354_14,
            136.725_162_194_634_32,
        ]) {
            assert!((actual - expected).abs() <= 5.0e-4);
        }
    }
}
