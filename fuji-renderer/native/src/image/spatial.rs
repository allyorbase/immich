use crate::models::{MirrorAxis, SpatialEdit};

use super::{ImageError, Rgb8Frame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightAngle {
    Zero,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorDirection {
    /// Swap top and bottom rows (`ImageOps.flip`).
    TopBottom,
    /// Swap left and right columns (`ImageOps.mirror`).
    LeftRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialOperation {
    Crop(CropRect),
    Rotate(RightAngle),
    Mirror(MirrorDirection),
}

/// Apply validated operations in request order.
///
/// Crop is required to be first, matching the request contract. Rotation is
/// clockwise. The public mirror directions describe the actual pixel motion;
/// the request adapter below preserves Python's historical inverted axis names.
pub fn apply_spatial_operations(
    mut frame: Rgb8Frame,
    operations: &[SpatialOperation],
) -> Result<Rgb8Frame, ImageError> {
    validate_operation_order(operations)?;
    for operation in operations {
        frame = match *operation {
            SpatialOperation::Crop(rect) => crop(frame, rect)?,
            SpatialOperation::Rotate(angle) => rotate(frame, angle)?,
            SpatialOperation::Mirror(direction) => mirror(frame, direction),
        };
    }
    Ok(frame)
}

pub(crate) fn apply_request_spatial_edits(
    frame: Rgb8Frame,
    edits: &[SpatialEdit],
) -> Result<Rgb8Frame, ImageError> {
    let operations = edits
        .iter()
        .map(|edit| match edit {
            SpatialEdit::Crop(parameters) => Ok(SpatialOperation::Crop(CropRect {
                x: parameters.x,
                y: parameters.y,
                width: parameters.width,
                height: parameters.height,
            })),
            SpatialEdit::Rotate(parameters) => {
                let angle = match parameters.angle {
                    0 => RightAngle::Zero,
                    90 => RightAngle::Clockwise90,
                    180 => RightAngle::Clockwise180,
                    270 => RightAngle::Clockwise270,
                    value => {
                        return Err(ImageError::InvalidSpatialEdit(format!(
                            "rotation angle {value} is not 0, 90, 180, or 270"
                        )))
                    }
                };
                Ok(SpatialOperation::Rotate(angle))
            }
            SpatialEdit::Mirror(parameters) => {
                // This intentionally looks inverted: it is the Python engine's
                // current API contract and therefore the native oracle target.
                let direction = match parameters.axis {
                    MirrorAxis::Horizontal => MirrorDirection::TopBottom,
                    MirrorAxis::Vertical => MirrorDirection::LeftRight,
                };
                Ok(SpatialOperation::Mirror(direction))
            }
        })
        .collect::<Result<Vec<_>, ImageError>>()?;
    apply_spatial_operations(frame, &operations)
}

fn validate_operation_order(operations: &[SpatialOperation]) -> Result<(), ImageError> {
    for (index, operation) in operations.iter().enumerate() {
        if matches!(operation, SpatialOperation::Crop(_)) && index != 0 {
            return Err(ImageError::InvalidSpatialEdit(
                "crop must be the first spatial edit".to_owned(),
            ));
        }
    }
    Ok(())
}

fn crop(source: Rgb8Frame, rect: CropRect) -> Result<Rgb8Frame, ImageError> {
    if rect.width == 0 || rect.height == 0 {
        return Err(ImageError::InvalidSpatialEdit(
            "crop width and height must be at least 1".to_owned(),
        ));
    }
    let end_x = rect
        .x
        .checked_add(rect.width)
        .ok_or_else(|| ImageError::InvalidSpatialEdit("crop x range overflows".to_owned()))?;
    let end_y = rect
        .y
        .checked_add(rect.height)
        .ok_or_else(|| ImageError::InvalidSpatialEdit("crop y range overflows".to_owned()))?;
    if end_x > source.width() || end_y > source.height() {
        return Err(ImageError::InvalidSpatialEdit(format!(
            "crop is outside the full-resolution rendered image ({}x{})",
            source.width(),
            source.height()
        )));
    }

    let mut destination = Rgb8Frame::new(rect.width, rect.height)?;
    let source_row_bytes = (source.width() as usize)
        .checked_mul(3)
        .ok_or(ImageError::SizeOverflow)?;
    let destination_row_bytes = (rect.width as usize)
        .checked_mul(3)
        .ok_or(ImageError::SizeOverflow)?;
    let source_x = (rect.x as usize)
        .checked_mul(3)
        .ok_or(ImageError::SizeOverflow)?;
    for destination_y in 0..rect.height as usize {
        let source_y = (rect.y as usize)
            .checked_add(destination_y)
            .ok_or(ImageError::SizeOverflow)?;
        let source_start = source_y
            .checked_mul(source_row_bytes)
            .and_then(|offset| offset.checked_add(source_x))
            .ok_or(ImageError::SizeOverflow)?;
        let source_end = source_start
            .checked_add(destination_row_bytes)
            .ok_or(ImageError::SizeOverflow)?;
        let destination_start = destination_y
            .checked_mul(destination_row_bytes)
            .ok_or(ImageError::SizeOverflow)?;
        let destination_end = destination_start
            .checked_add(destination_row_bytes)
            .ok_or(ImageError::SizeOverflow)?;
        destination.pixels_mut()[destination_start..destination_end]
            .copy_from_slice(&source.pixels()[source_start..source_end]);
    }
    Ok(destination)
}

fn rotate(source: Rgb8Frame, angle: RightAngle) -> Result<Rgb8Frame, ImageError> {
    match angle {
        RightAngle::Zero => Ok(source),
        RightAngle::Clockwise90 => rotate_quarter(source, true),
        RightAngle::Clockwise180 => Ok(rotate_180_in_place(source)),
        RightAngle::Clockwise270 => rotate_quarter(source, false),
    }
}

fn rotate_quarter(source: Rgb8Frame, clockwise: bool) -> Result<Rgb8Frame, ImageError> {
    let source_width = source.width() as usize;
    let source_height = source.height() as usize;
    let destination_width = source.height();
    let destination_height = source.width();
    let mut destination = Rgb8Frame::new(destination_width, destination_height)?;

    for destination_y in 0..destination_height as usize {
        for destination_x in 0..destination_width as usize {
            let (source_x, source_y) = if clockwise {
                (destination_y, source_height - 1 - destination_x)
            } else {
                (source_width - 1 - destination_y, destination_x)
            };
            copy_pixel(
                source.pixels(),
                source_width,
                source_x,
                source_y,
                destination.pixels_mut(),
                destination_width as usize,
                destination_x,
                destination_y,
            );
        }
    }
    Ok(destination)
}

fn rotate_180_in_place(mut frame: Rgb8Frame) -> Rgb8Frame {
    let pixel_count = frame.pixels().len() / 3;
    for first in 0..pixel_count / 2 {
        let last = pixel_count - 1 - first;
        for channel in 0..3 {
            frame
                .pixels_mut()
                .swap(first * 3 + channel, last * 3 + channel);
        }
    }
    frame
}

fn mirror(mut frame: Rgb8Frame, direction: MirrorDirection) -> Rgb8Frame {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    match direction {
        MirrorDirection::TopBottom => {
            let row_bytes = width * 3;
            for top in 0..height / 2 {
                let bottom = height - 1 - top;
                for offset in 0..row_bytes {
                    frame
                        .pixels_mut()
                        .swap(top * row_bytes + offset, bottom * row_bytes + offset);
                }
            }
        }
        MirrorDirection::LeftRight => {
            for y in 0..height {
                for left in 0..width / 2 {
                    let right = width - 1 - left;
                    for channel in 0..3 {
                        frame.pixels_mut().swap(
                            (y * width + left) * 3 + channel,
                            (y * width + right) * 3 + channel,
                        );
                    }
                }
            }
        }
    }
    frame
}

#[allow(clippy::too_many_arguments)]
fn copy_pixel(
    source: &[u8],
    source_width: usize,
    source_x: usize,
    source_y: usize,
    destination: &mut [u8],
    destination_width: usize,
    destination_x: usize,
    destination_y: usize,
) {
    let source_index = (source_y * source_width + source_x) * 3;
    let destination_index = (destination_y * destination_width + destination_x) * 3;
    destination[destination_index..destination_index + 3]
        .copy_from_slice(&source[source_index..source_index + 3]);
}

#[cfg(test)]
mod tests {
    use super::{
        apply_request_spatial_edits, apply_spatial_operations, CropRect, MirrorDirection,
        RightAngle, SpatialOperation,
    };
    use crate::image::{ImageError, Rgb8Frame};
    use crate::models::{
        CropParameters, MirrorAxis, MirrorParameters, RotateParameters, SpatialEdit,
    };

    fn labelled(width: u32, height: u32) -> Rgb8Frame {
        let pixels = (0..width * height)
            .flat_map(|value| [value as u8, value as u8, value as u8])
            .collect();
        Rgb8Frame::from_pixels(width, height, pixels).expect("labelled frame")
    }

    fn labels(frame: &Rgb8Frame) -> Vec<u8> {
        frame
            .pixels()
            .chunks_exact(3)
            .map(|pixel| pixel[0])
            .collect()
    }

    fn rgb_fixture(width: u32, height: u32) -> Rgb8Frame {
        let pixels = (0..height)
            .flat_map(|y| {
                (0..width).flat_map(move |x| {
                    (0..3).map(move |channel| {
                        ((x * 17 + y * 29 + channel * 71 + x * y * 3) % 256) as u8
                    })
                })
            })
            .collect();
        Rgb8Frame::from_pixels(width, height, pixels).expect("RGB fixture")
    }

    #[test]
    fn rotation_matches_pillow_clockwise_transposes() {
        let source = labelled(3, 2);
        let clockwise = apply_spatial_operations(
            source.clone(),
            &[SpatialOperation::Rotate(RightAngle::Clockwise90)],
        )
        .expect("clockwise");
        assert_eq!(clockwise.dimensions(), [2, 3]);
        assert_eq!(labels(&clockwise), [3, 0, 4, 1, 5, 2]);

        let half = apply_spatial_operations(
            source.clone(),
            &[SpatialOperation::Rotate(RightAngle::Clockwise180)],
        )
        .expect("half turn");
        assert_eq!(labels(&half), [5, 4, 3, 2, 1, 0]);

        let counterclockwise = apply_spatial_operations(
            source,
            &[SpatialOperation::Rotate(RightAngle::Clockwise270)],
        )
        .expect("counterclockwise");
        assert_eq!(counterclockwise.dimensions(), [2, 3]);
        assert_eq!(labels(&counterclockwise), [2, 5, 1, 4, 0, 3]);
    }

    #[test]
    fn request_mirror_axis_preserves_python_semantics() {
        let horizontal = apply_request_spatial_edits(
            labelled(3, 2),
            &[SpatialEdit::Mirror(MirrorParameters {
                axis: MirrorAxis::Horizontal,
            })],
        )
        .expect("horizontal");
        assert_eq!(labels(&horizontal), [3, 4, 5, 0, 1, 2]);

        let vertical = apply_request_spatial_edits(
            labelled(3, 2),
            &[SpatialEdit::Mirror(MirrorParameters {
                axis: MirrorAxis::Vertical,
            })],
        )
        .expect("vertical");
        assert_eq!(labels(&vertical), [2, 1, 0, 5, 4, 3]);
    }

    #[test]
    fn crop_and_sequential_edits_match_pillow_fixture() {
        let transformed = apply_request_spatial_edits(
            labelled(4, 3),
            &[
                SpatialEdit::Crop(CropParameters {
                    x: 1,
                    y: 0,
                    width: 3,
                    height: 2,
                }),
                SpatialEdit::Rotate(RotateParameters { angle: 90 }),
                SpatialEdit::Mirror(MirrorParameters {
                    axis: MirrorAxis::Vertical,
                }),
            ],
        )
        .expect("combined transform");
        assert_eq!(transformed.dimensions(), [2, 3]);
        assert_eq!(labels(&transformed), [1, 5, 2, 6, 3, 7]);
    }

    #[test]
    fn combined_rgb_bytes_match_python_engine_oracle() {
        // Generated through `fuji_renderer.engine._spatial_transform` using
        // Pillow 10.2.0 and this deterministic 4x3 RGB fixture.
        const PILLOW_OUTPUT: &[u8] = &[
            17, 88, 159, 49, 120, 191, 34, 105, 176, 69, 140, 211, 51, 122, 193, 89, 160, 231,
        ];
        let transformed = apply_request_spatial_edits(
            rgb_fixture(4, 3),
            &[
                SpatialEdit::Crop(CropParameters {
                    x: 1,
                    y: 0,
                    width: 3,
                    height: 2,
                }),
                SpatialEdit::Rotate(RotateParameters { angle: 90 }),
                SpatialEdit::Mirror(MirrorParameters {
                    axis: MirrorAxis::Vertical,
                }),
            ],
        )
        .expect("combined transform");
        assert_eq!(transformed.dimensions(), [2, 3]);
        assert_eq!(transformed.pixels(), PILLOW_OUTPUT);
    }

    #[test]
    fn crop_rejects_out_of_bounds_instead_of_padding() {
        let error = apply_spatial_operations(
            labelled(4, 3),
            &[SpatialOperation::Crop(CropRect {
                x: 3,
                y: 1,
                width: 2,
                height: 2,
            })],
        )
        .expect_err("out of bounds");
        assert!(matches!(error, ImageError::InvalidSpatialEdit(_)));
    }

    #[test]
    fn public_mirror_directions_describe_pixel_motion() {
        let top_bottom = apply_spatial_operations(
            labelled(2, 2),
            &[SpatialOperation::Mirror(MirrorDirection::TopBottom)],
        )
        .expect("top bottom");
        assert_eq!(labels(&top_bottom), [2, 3, 0, 1]);
    }
}
