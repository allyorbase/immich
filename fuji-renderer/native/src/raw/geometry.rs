use super::RawDecodeError;

pub type XtransTable = [[u8; 6]; 6];

pub const LIBRAW_XTRANS_FILTERS: u32 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometrySource {
    pub full_mosaic_size: [u32; 2],
    pub visible_origin: [u32; 2],
    pub visible_size: [u32; 2],
    pub filters: u32,
    pub colors: i32,
    pub xtrans: XtransTable,
    pub xtrans_absolute: XtransTable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryPlan {
    pub source_origin: [u32; 2],
    pub source_size: [u32; 2],
    pub target_origin: [u32; 2],
    pub target_size: [u32; 2],
    pub full_mosaic_size: [u32; 2],
    pub xtrans_phase_shift: [u8; 2],
    pub shifted_xtrans: XtransTable,
    pub xtrans_absolute: XtransTable,
}

impl GeometryPlan {
    pub fn new(
        source: GeometrySource,
        target_origin: [u32; 2],
        target_size: [u32; 2],
    ) -> Result<Self, RawDecodeError> {
        if source.filters != LIBRAW_XTRANS_FILTERS || source.colors != 3 {
            return Err(RawDecodeError::Unsupported(format!(
                "full-sensor decode requires three-color X-Trans data, got filters={}, colors={}",
                source.filters, source.colors
            )));
        }
        validate_xtrans(&source.xtrans)?;
        validate_xtrans(&source.xtrans_absolute)?;
        if target_size.contains(&0) {
            return Err(RawDecodeError::Raf(
                "active geometry dimensions must be positive".to_owned(),
            ));
        }
        for axis in 0..2 {
            let end = target_origin[axis]
                .checked_add(target_size[axis])
                .ok_or_else(|| RawDecodeError::Raf("active geometry overflows".to_owned()))?;
            if end > source.full_mosaic_size[axis] {
                return Err(RawDecodeError::Raf(
                    "active geometry extends beyond LibRaw's full mosaic".to_owned(),
                ));
            }
        }
        let shifted_xtrans =
            shift_xtrans_for_origin(&source.xtrans, source.visible_origin, target_origin)?;
        let phase = [
            phase_delta(source.visible_origin[0], target_origin[0]),
            phase_delta(source.visible_origin[1], target_origin[1]),
        ];
        Ok(Self {
            source_origin: source.visible_origin,
            source_size: source.visible_size,
            target_origin,
            target_size,
            full_mosaic_size: source.full_mosaic_size,
            xtrans_phase_shift: phase,
            shifted_xtrans,
            // LibRaw's xtrans table is relative to the active origin, while
            // xtrans_abs is fixed in absolute sensor coordinates and is also
            // consumed directly by Fujifilm's compressed-RAW decoder.
            xtrans_absolute: source.xtrans_absolute,
        })
    }
}

pub fn shift_xtrans_for_origin(
    table: &XtransTable,
    source_origin: [u32; 2],
    target_origin: [u32; 2],
) -> Result<XtransTable, RawDecodeError> {
    validate_xtrans(table)?;
    let column_delta = usize::from(phase_delta(source_origin[0], target_origin[0]));
    let row_delta = usize::from(phase_delta(source_origin[1], target_origin[1]));
    let mut shifted = [[0; 6]; 6];
    for (row, target_row) in shifted.iter_mut().enumerate() {
        for (column, target) in target_row.iter_mut().enumerate() {
            *target = table[(row + row_delta) % 6][(column + column_delta) % 6];
        }
    }
    Ok(shifted)
}

fn phase_delta(source: u32, target: u32) -> u8 {
    (i64::from(target) - i64::from(source)).rem_euclid(6) as u8
}

fn validate_xtrans(table: &XtransTable) -> Result<(), RawDecodeError> {
    if table.iter().flatten().any(|value| *value > 2) {
        return Err(RawDecodeError::Unsupported(
            "X-Trans table contains a value outside RGB indices 0..2".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const XTRANS: XtransTable = [
        [1, 1, 0, 1, 1, 2],
        [1, 1, 2, 1, 1, 0],
        [2, 0, 1, 0, 2, 1],
        [1, 1, 2, 1, 1, 0],
        [1, 1, 0, 1, 1, 2],
        [0, 2, 1, 2, 0, 1],
    ];

    fn source() -> GeometrySource {
        GeometrySource {
            full_mosaic_size: [7872, 5196],
            visible_origin: [60, 6],
            visible_size: [7752, 5184],
            filters: LIBRAW_XTRANS_FILTERS,
            colors: 3,
            xtrans: XTRANS,
            xtrans_absolute: XTRANS,
        }
    }

    #[test]
    fn origin_shift_preserves_absolute_sensor_colors() {
        let shifted =
            shift_xtrans_for_origin(&XTRANS, [60, 6], [12, 21]).expect("valid X-Trans table");
        for raw_row in 21..80 {
            for raw_column in 60..120 {
                let old_color = XTRANS[(raw_row - 6) % 6][(raw_column - 60) % 6];
                let new_color = shifted[(raw_row - 21) % 6][(raw_column - 12) % 6];
                assert_eq!(new_color, old_color);
            }
        }
    }

    #[test]
    fn adobe_geometry_has_expected_phase() {
        let plan =
            GeometryPlan::new(source(), [12, 21], [7728, 5152]).expect("valid X-T5 geometry");
        assert_eq!(plan.xtrans_phase_shift, [0, 3]);
        assert_eq!(plan.source_origin, [60, 6]);
        assert_eq!(plan.target_size, [7728, 5152]);
        assert_eq!(plan.xtrans_absolute, XTRANS);
        assert_eq!(plan.shifted_xtrans[0], XTRANS[3]);
    }

    #[test]
    fn rejects_geometry_beyond_mosaic() {
        assert!(matches!(
            GeometryPlan::new(source(), [200, 100], [7800, 5152]),
            Err(RawDecodeError::Raf(message)) if message.contains("beyond")
        ));
    }

    #[test]
    fn rejects_non_xtrans_source() {
        let mut source = source();
        source.filters = 0x9494_9494;
        assert!(matches!(
            GeometryPlan::new(source, [12, 21], [7728, 5152]),
            Err(RawDecodeError::Unsupported(message)) if message.contains("X-Trans")
        ));
    }
}
