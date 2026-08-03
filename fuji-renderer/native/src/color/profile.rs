//! Composition of the creative stages shared by tests and the render core.

use super::{ColorError, DcpProfile, RgbTable};

/// A parsed DCP profile with an optional enhanced RGB table.
#[derive(Debug, Clone)]
pub struct CreativeProfile {
    dcp: DcpProfile,
    rgb_table: Option<RgbTable>,
}

impl CreativeProfile {
    pub fn from_bytes(
        dcp_bytes: &[u8],
        rgb_table_bytes: Option<&[u8]>,
    ) -> Result<Self, ColorError> {
        let dcp = DcpProfile::from_bytes(dcp_bytes)?;
        let rgb_table = rgb_table_bytes.map(RgbTable::from_bytes).transpose()?;
        Self::new(dcp, rgb_table)
    }

    pub fn new(dcp: DcpProfile, rgb_table: Option<RgbTable>) -> Result<Self, ColorError> {
        if dcp.look_table().is_none() {
            return Err(ColorError::MissingData("ProfileLookTable"));
        }
        if dcp.tone_curve().is_none() {
            return Err(ColorError::MissingData("ProfileToneCurve"));
        }
        if let Some(table) = &rgb_table {
            let [minimum, maximum] = table.amount_range();
            if table.dimensions() != 3
                || table.primaries() != 1
                || table.gamma() != 3
                || !(minimum..=maximum).contains(&1.0)
            {
                return Err(ColorError::Unsupported(
                    "enhanced profile requires a 3D Adobe RGB/DNG-gamma-2.2 table supporting amount 1.0"
                        .to_owned(),
                ));
            }
        }
        Ok(Self { dcp, rgb_table })
    }

    pub const fn dcp(&self) -> &DcpProfile {
        &self.dcp
    }

    pub const fn rgb_table(&self) -> Option<&RgbTable> {
        self.rgb_table.as_ref()
    }

    /// Apply DCP look, DCP tone, then the optional enhanced RGB table.
    pub fn apply_in_place(&self, rgb: &mut [f32]) -> Result<(), ColorError> {
        self.dcp.apply_look_and_tone_in_place(rgb)?;
        if let Some(table) = &self.rgb_table {
            table.apply_linear_prophoto_in_place(rgb, 1.0)?;
        }
        Ok(())
    }
}
