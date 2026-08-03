use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const PROFILE_SLUGS: [&str; 20] = [
    "provia-standard",
    "velvia-vivid",
    "astia-soft",
    "classic-chrome",
    "reala-ace-v2",
    "pro-neg-hi",
    "pro-neg-std",
    "classic-neg",
    "nostalgic-neg",
    "eterna-cinema",
    "bleach-bypass",
    "acros",
    "acros-g-filter",
    "acros-r-filter",
    "acros-ye-filter",
    "monochrome",
    "monochrome-g-filter",
    "monochrome-r-filter",
    "monochrome-ye-filter",
    "sepia",
];

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct ModelValidationError(pub String);

fn check_number(
    name: &str,
    value: f32,
    minimum: f32,
    maximum: f32,
) -> Result<(), ModelValidationError> {
    if !value.is_finite() || !(minimum..=maximum).contains(&value) {
        return Err(ModelValidationError(format!(
            "{name} must be between {minimum} and {maximum}"
        )));
    }
    Ok(())
}

fn check_string(name: &str, value: &str, maximum: usize) -> Result<(), ModelValidationError> {
    let length = value.chars().count();
    if length == 0 || length > maximum {
        return Err(ModelValidationError(format!(
            "{name} must contain 1 to {maximum} characters"
        )));
    }
    Ok(())
}

fn check_lower_hex(name: &str, value: &str, lengths: &[usize]) -> Result<(), ModelValidationError> {
    if !lengths.contains(&value.len())
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ModelValidationError(format!(
            "{name} must contain {} lowercase hexadecimal characters",
            lengths
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(" or ")
        )));
    }
    Ok(())
}

fn check_profile_slug(value: &str) -> Result<(), ModelValidationError> {
    check_string("profileSlug", value, 64)?;
    if !PROFILE_SLUGS.contains(&value) {
        return Err(ModelValidationError(format!(
            "profileSlug must be one of: {}",
            PROFILE_SLUGS.join(", ")
        )));
    }
    Ok(())
}

const fn default_render_scale() -> f32 {
    1.0
}

fn is_default_render_scale(value: &f32) -> bool {
    *value == default_render_scale()
}

const fn default_preview_render_scale() -> f32 {
    0.1875
}

fn is_default_preview_render_scale(value: &f32) -> bool {
    *value == default_preview_render_scale()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevelopSettingsRequest {
    #[serde(default)]
    pub exposure: f32,
    #[serde(default)]
    pub contrast: f32,
    #[serde(default)]
    pub highlights: f32,
    #[serde(default)]
    pub shadows: f32,
    #[serde(default)]
    pub whites: f32,
    #[serde(default)]
    pub blacks: f32,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub tint: Option<f32>,
    #[serde(default)]
    pub vibrance: f32,
    #[serde(default)]
    pub saturation: f32,
}

impl DevelopSettingsRequest {
    pub fn validate(&self) -> Result<(), ModelValidationError> {
        check_number("exposure", self.exposure, -5.0, 5.0)?;
        for (name, value) in [
            ("contrast", self.contrast),
            ("highlights", self.highlights),
            ("shadows", self.shadows),
            ("whites", self.whites),
            ("blacks", self.blacks),
            ("vibrance", self.vibrance),
            ("saturation", self.saturation),
        ] {
            check_number(name, value, -100.0, 100.0)?;
        }
        if let Some(temperature) = self.temperature {
            check_number("temperature", temperature, 2_000.0, 50_000.0)?;
        }
        if let Some(tint) = self.tint {
            check_number("tint", tint, -150.0, 150.0)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CropParameters {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RotateParameters {
    pub angle: u16,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MirrorParameters {
    pub axis: MirrorAxis,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MirrorAxis {
    Horizontal,
    Vertical,
}

impl MirrorAxis {
    fn name(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "action",
    content = "parameters",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum SpatialEdit {
    Crop(CropParameters),
    Rotate(RotateParameters),
    Mirror(MirrorParameters),
}

impl SpatialEdit {
    fn duplicate_key(&self) -> String {
        match self {
            Self::Crop(_) => "crop".to_owned(),
            Self::Rotate(_) => "rotate".to_owned(),
            Self::Mirror(parameters) => format!("mirror:{}", parameters.axis.name()),
        }
    }

    fn validate(&self) -> Result<(), ModelValidationError> {
        match self {
            Self::Crop(parameters) if parameters.width == 0 || parameters.height == 0 => Err(
                ModelValidationError("crop width and height must be at least 1".to_owned()),
            ),
            Self::Rotate(parameters) if !matches!(parameters.angle, 0 | 90 | 180 | 270) => Err(
                ModelValidationError("rotate angle must be one of: 0, 90, 180, 270".to_owned()),
            ),
            _ => Ok(()),
        }
    }
}

fn validate_spatial_edits(edits: &[SpatialEdit]) -> Result<(), ModelValidationError> {
    if edits.len() > 4 {
        return Err(ModelValidationError(
            "spatialEdits must contain at most 4 edits".to_owned(),
        ));
    }
    let mut keys = HashSet::new();
    for (index, edit) in edits.iter().enumerate() {
        edit.validate()?;
        if matches!(edit, SpatialEdit::Crop(_)) && index != 0 {
            return Err(ModelValidationError(
                "crop must be the first spatial edit".to_owned(),
            ));
        }
        let key = edit.duplicate_key();
        if !keys.insert(key.clone()) {
            return Err(ModelValidationError(format!(
                "duplicate spatial edits are not allowed: {key}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderOutputs {
    pub full_size_path: String,
    pub preview_path: String,
    pub thumbnail_path: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Jpeg,
    Webp,
}

impl ImageFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DerivativeSettings {
    pub format: ImageFormat,
    pub quality: u8,
    #[serde(default)]
    pub progressive: bool,
    pub size: u32,
}

impl DerivativeSettings {
    fn validate(&self, name: &str) -> Result<(), ModelValidationError> {
        if !(1..=100).contains(&self.quality) {
            return Err(ModelValidationError(format!(
                "{name}.quality must be between 1 and 100"
            )));
        }
        if self.size == 0 {
            return Err(ModelValidationError(format!(
                "{name}.size must be at least 1"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderImageSettings {
    pub preview: DerivativeSettings,
    pub thumbnail: DerivativeSettings,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderRequest {
    pub input_path: String,
    pub profile_slug: String,
    pub render_revision: String,
    #[serde(
        default = "default_render_scale",
        skip_serializing_if = "is_default_render_scale"
    )]
    render_scale: f32,
    pub settings: DevelopSettingsRequest,
    #[serde(default)]
    pub spatial_edits: Vec<SpatialEdit>,
    pub outputs: RenderOutputs,
    pub image: RenderImageSettings,
}

impl RenderRequest {
    /// Server-selected fraction of the decoded dimensions to render.
    ///
    /// The field is optional on the wire and defaults to full size. This
    /// accessor deliberately exposes the resolved value rather than whether
    /// the request explicitly supplied it.
    #[allow(dead_code)] // Consumed when the server-side scale stage is connected.
    pub const fn render_scale(&self) -> f32 {
        self.render_scale
    }

    pub fn validate(&self) -> Result<(), ModelValidationError> {
        check_string("inputPath", &self.input_path, 4_096)?;
        check_profile_slug(&self.profile_slug)?;
        check_lower_hex("renderRevision", &self.render_revision, &[64])?;
        if !self.render_scale.is_finite() || self.render_scale <= 0.0 || self.render_scale > 1.0 {
            return Err(ModelValidationError(
                "renderScale must be finite, greater than 0, and at most 1".to_owned(),
            ));
        }
        self.settings.validate()?;
        validate_spatial_edits(&self.spatial_edits)?;
        for (name, value) in [
            ("outputs.fullSizePath", self.outputs.full_size_path.as_str()),
            ("outputs.previewPath", self.outputs.preview_path.as_str()),
            (
                "outputs.thumbnailPath",
                self.outputs.thumbnail_path.as_str(),
            ),
        ] {
            check_string(name, value, 4_096)?;
        }
        self.image.preview.validate("image.preview")?;
        self.image.thumbnail.validate("image.thumbnail")?;
        Ok(())
    }
}

const fn default_max_long_edge() -> u32 {
    2_048
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrepareRequest {
    pub source_id: Uuid,
    pub input_path: String,
    pub source_checksum: String,
    #[serde(default = "default_max_long_edge")]
    pub max_long_edge: u32,
}

impl PrepareRequest {
    pub fn validate(&self) -> Result<(), ModelValidationError> {
        check_string("inputPath", &self.input_path, 4_096)?;
        check_lower_hex("sourceChecksum", &self.source_checksum, &[40, 64])?;
        if self.max_long_edge == 0 || self.max_long_edge > 16_384 {
            return Err(ModelValidationError(
                "maxLongEdge must be between 1 and 16384".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // Constructed by the prepare core once it is connected.
pub enum PrepareState {
    Ready,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrepareResponse {
    pub cache_key: String,
    pub state: PrepareState,
    pub camera_model: String,
    pub width: u32,
    pub height: u32,
    pub cache_hit: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewImageSettings {
    pub format: ImageFormat,
    pub quality: u8,
    pub size: u32,
}

impl PreviewImageSettings {
    fn validate(&self) -> Result<(), ModelValidationError> {
        if self.format != ImageFormat::Jpeg {
            return Err(ModelValidationError("image.format must be jpeg".to_owned()));
        }
        if !(1..=100).contains(&self.quality) {
            return Err(ModelValidationError(
                "image.quality must be between 1 and 100".to_owned(),
            ));
        }
        if self.size == 0 || self.size > 16_384 {
            return Err(ModelValidationError(
                "image.size must be between 1 and 16384".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewRequest {
    pub request_id: Uuid,
    pub source_id: Uuid,
    pub input_path: String,
    pub source_checksum: String,
    pub recipe_revision: String,
    pub profile_slug: String,
    #[serde(
        default = "default_preview_render_scale",
        skip_serializing_if = "is_default_preview_render_scale"
    )]
    render_scale: f32,
    pub settings: DevelopSettingsRequest,
    #[serde(default)]
    pub spatial_edits: Vec<SpatialEdit>,
    pub image: PreviewImageSettings,
}

impl PreviewRequest {
    pub const fn render_scale(&self) -> f32 {
        self.render_scale
    }

    pub fn validate(&self) -> Result<(), ModelValidationError> {
        check_string("inputPath", &self.input_path, 4_096)?;
        check_lower_hex("sourceChecksum", &self.source_checksum, &[40, 64])?;
        check_lower_hex("recipeRevision", &self.recipe_revision, &[64])?;
        check_profile_slug(&self.profile_slug)?;
        if !self.render_scale.is_finite() || self.render_scale <= 0.0 || self.render_scale > 0.5 {
            return Err(ModelValidationError(
                "renderScale must be finite, greater than 0, and at most 0.5".to_owned(),
            ));
        }
        self.settings.validate()?;
        validate_spatial_edits(&self.spatial_edits)?;
        self.image.validate()
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // Constructed by the request registry once it is connected.
pub enum RequestKind {
    Prepare,
    Preview,
    Commit,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // Constructed by the request registry once it is connected.
pub enum RequestState {
    Queued,
    Running,
    Ready,
    Failed,
    Superseded,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RequestStatus {
    pub request_id: Uuid,
    pub source_id: Uuid,
    pub recipe_revision: String,
    pub kind: RequestKind,
    pub state: RequestState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OutputResult {
    pub path: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RenderSummary {
    pub process_model: String,
    pub camera_model: String,
    pub full_resolution_demosaic: bool,
    pub raw_highlight_headroom_effective: bool,
    pub multi_raw_fusion_enabled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RenderResponse {
    pub output_path: String,
    pub profile_slug: String,
    pub width: u32,
    pub height: u32,
    pub renderer_version: String,
    pub renderer_release: String,
    pub render_revision: String,
    pub outputs: BTreeMap<String, OutputResult>,
    pub render_summary: RenderSummary,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CleanupRequest {
    pub paths: Vec<String>,
}

impl CleanupRequest {
    pub fn validate(&self) -> Result<(), ModelValidationError> {
        if self.paths.is_empty() || self.paths.len() > 64 {
            return Err(ModelValidationError(
                "paths must contain between 1 and 64 entries".to_owned(),
            ));
        }
        let mut paths = HashSet::new();
        for path in &self.paths {
            check_string("cleanup path", path, 4_096)?;
            if !paths.insert(path) {
                return Err(ModelValidationError(
                    "cleanup paths must be unique".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupResponse {
    pub removed_paths: Vec<String>,
    pub missing_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PingResponse {
    pub status: &'static str,
    pub renderer_version: &'static str,
    pub renderer_release: &'static str,
    pub profile_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ErrorResponse {
    pub detail: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{PrepareRequest, PreviewRequest, RenderRequest, SpatialEdit};

    fn request_json() -> serde_json::Value {
        let revision = "a".repeat(64);
        let asset = "01234567-89ab-4cde-8fab-0123456789ab";
        json!({
            "inputPath": "/data/image.RAF",
            "profileSlug": "nostalgic-neg",
            "renderRevision": revision,
            "settings": {},
            "spatialEdits": [],
            "outputs": {
                "fullSizePath": format!("/data/thumbs/{asset}_fullsize_fuji_{}_edited.jpeg", "a".repeat(64)),
                "previewPath": format!("/data/thumbs/{asset}_preview_fuji_{}_edited.jpeg", "a".repeat(64)),
                "thumbnailPath": format!("/data/thumbs/{asset}_thumbnail_fuji_{}_edited.webp", "a".repeat(64))
            },
            "image": {
                "preview": {"format": "jpeg", "quality": 80, "size": 1440},
                "thumbnail": {"format": "webp", "quality": 80, "size": 250}
            }
        })
    }

    #[test]
    fn accepts_the_existing_camel_case_contract_and_defaults() {
        let request: RenderRequest = serde_json::from_value(request_json()).expect("valid request");
        request.validate().expect("valid model");
        assert_eq!(request.render_scale(), 1.0);
        assert_eq!(request.settings.exposure, 0.0);
        assert!(!request.image.preview.progressive);
        let serialized = serde_json::to_value(&request).expect("serialize request");
        assert!(serialized.get("renderScale").is_none());
    }

    #[test]
    fn render_scale_is_server_optional_validated_and_round_trips_when_nondefault() {
        let mut value = request_json();
        value["renderScale"] = json!(0.25);
        let request: RenderRequest = serde_json::from_value(value).expect("scaled request");
        request.validate().expect("valid render scale");
        assert_eq!(request.render_scale(), 0.25);
        assert_eq!(
            serde_json::to_value(&request).expect("serialize scaled request")["renderScale"],
            json!(0.25)
        );

        for invalid in [0.0, -0.25, 1.000_001, f32::NAN, f32::INFINITY] {
            let mut request = request.clone();
            request.render_scale = invalid;
            assert_eq!(
                request
                    .validate()
                    .expect_err("invalid render scale")
                    .to_string(),
                "renderScale must be finite, greater than 0, and at most 1"
            );
        }

        let mut null = request_json();
        null["renderScale"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<RenderRequest>(null).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_out_of_range_settings() {
        let mut unknown = request_json();
        unknown["unexpected"] = json!(true);
        assert!(serde_json::from_value::<RenderRequest>(unknown).is_err());

        let mut invalid = request_json();
        invalid["settings"]["exposure"] = json!(5.1);
        let request: RenderRequest = serde_json::from_value(invalid).expect("syntactically valid");
        assert!(request.validate().is_err());
    }

    #[test]
    fn enforces_spatial_edit_order_and_uniqueness() {
        let mut invalid = request_json();
        invalid["spatialEdits"] = json!([
            {"action": "rotate", "parameters": {"angle": 90}},
            {"action": "crop", "parameters": {"x": 0, "y": 0, "width": 1, "height": 1}}
        ]);
        let request: RenderRequest = serde_json::from_value(invalid).expect("syntactically valid");
        assert_eq!(request.spatial_edits.len(), 2);
        assert!(matches!(request.spatial_edits[0], SpatialEdit::Rotate(_)));
        assert_eq!(
            request
                .validate()
                .expect_err("crop order must fail")
                .to_string(),
            "crop must be the first spatial edit"
        );
    }

    #[test]
    fn prepare_contract_defaults_to_a_2048_pixel_cache() {
        let request: PrepareRequest = serde_json::from_value(json!({
            "sourceId": "01234567-89ab-4cde-8fab-0123456789ab",
            "inputPath": "/data/image.RAF",
            "sourceChecksum": "a".repeat(40)
        }))
        .expect("prepare request");
        request.validate().expect("valid prepare request");
        assert_eq!(request.max_long_edge, 2_048);
    }

    #[test]
    fn preview_contract_requires_jpeg_and_lowercase_checksums() {
        let value = json!({
            "requestId": "11234567-89ab-4cde-8fab-0123456789ab",
            "sourceId": "01234567-89ab-4cde-8fab-0123456789ab",
            "inputPath": "/data/image.RAF",
            "sourceChecksum": "a".repeat(64),
            "recipeRevision": "b".repeat(64),
            "profileSlug": "classic-chrome",
            "settings": {},
            "spatialEdits": [],
            "image": {"format": "jpeg", "quality": 85, "size": 2048}
        });
        let request: PreviewRequest = serde_json::from_value(value.clone()).expect("preview");
        request.validate().expect("valid preview request");
        assert_eq!(request.render_scale(), 0.1875);
        assert!(serde_json::to_value(&request)
            .expect("serialize preview")
            .get("renderScale")
            .is_none());

        let mut scaled = value.clone();
        scaled["renderScale"] = json!(0.25);
        let request: PreviewRequest = serde_json::from_value(scaled).expect("scaled preview");
        request.validate().expect("valid scaled preview");
        assert_eq!(request.render_scale(), 0.25);
        assert_eq!(
            serde_json::to_value(&request).expect("serialize scaled preview")["renderScale"],
            json!(0.25)
        );

        for invalid_scale in [0.0, -0.1, 0.500_001, f32::NAN, f32::INFINITY] {
            let mut invalid = request.clone();
            invalid.render_scale = invalid_scale;
            assert_eq!(
                invalid
                    .validate()
                    .expect_err("invalid preview render scale")
                    .to_string(),
                "renderScale must be finite, greater than 0, and at most 0.5"
            );
        }

        let mut invalid = value;
        invalid["image"]["format"] = json!("webp");
        let request: PreviewRequest = serde_json::from_value(invalid).expect("typed preview");
        assert!(request.validate().is_err());
    }
}
