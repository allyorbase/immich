use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use thiserror::Error;

use crate::models::{ImageFormat, RenderRequest};

const RAF_SIGNATURE: &[u8] = b"FUJIFILMCCD-RAW ";

#[derive(Debug, Error)]
#[error("{0}")]
pub struct PathPolicyError(String);

impl PathPolicyError {
    fn rejected(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OutputKey(pub(crate) [PathBuf; 3]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalRenderOutputs {
    pub full_size: PathBuf,
    pub preview: PathBuf,
    pub thumbnail: PathBuf,
}

impl CanonicalRenderOutputs {
    pub fn key(&self) -> OutputKey {
        OutputKey([
            self.full_size.clone(),
            self.preview.clone(),
            self.thumbnail.clone(),
        ])
    }
}

fn fuji_derivative_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"^(?P<asset>[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})_(?P<kind>fullsize|preview|thumbnail)_fuji_(?P<revision>[0-9a-f]{64})_edited\.(?P<format>jpeg|webp)$",
        )
        .expect("static Fuji derivative regex")
    })
}

fn cleanup_derivative_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}_(?:fullsize|preview|thumbnail)_(?:fuji_(?:[0-9a-f]{64}_)?edited|edited)\.(?:jpeg|webp)$",
        )
        .expect("static cleanup derivative regex")
    })
}

fn ensure_lexically_canonical(value: &str, label: &str) -> Result<PathBuf, PathPolicyError> {
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(PathPolicyError::rejected(format!(
            "{label} must be absolute"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(PathPolicyError::rejected(format!(
            "{label} must already be canonical"
        )));
    }
    if path.to_str() != Some(value) {
        return Err(PathPolicyError::rejected(format!(
            "{label} must already be canonical"
        )));
    }
    Ok(path)
}

fn within(path: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| path == root || path.starts_with(root))
}

pub fn canonical_input(value: &str, input_roots: &[PathBuf]) -> Result<PathBuf, PathPolicyError> {
    let source = ensure_lexically_canonical(value, "inputPath")?;
    let metadata = source
        .symlink_metadata()
        .map_err(|error| PathPolicyError::rejected(format!("inputPath is unavailable: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(PathPolicyError::rejected(
            "inputPath must be a regular, non-symlink file",
        ));
    }
    let resolved = source
        .canonicalize()
        .map_err(|error| PathPolicyError::rejected(format!("inputPath is unavailable: {error}")))?;
    if source != resolved {
        return Err(PathPolicyError::rejected(
            "inputPath must already be canonical",
        ));
    }
    if !within(&resolved, input_roots) {
        return Err(PathPolicyError::rejected(
            "inputPath is outside configured input roots",
        ));
    }
    let extension_is_raf = resolved
        .extension()
        .and_then(|extension| extension.to_str())
        .map_or(false, |extension| extension.eq_ignore_ascii_case("raf"));
    if !extension_is_raf {
        return Err(PathPolicyError::rejected(
            "inputPath must use the .RAF extension",
        ));
    }
    let mut signature = [0_u8; RAF_SIGNATURE.len()];
    File::open(&resolved)
        .and_then(|mut file| file.read_exact(&mut signature))
        .map_err(|error| PathPolicyError::rejected(format!("inputPath is unavailable: {error}")))?;
    if signature != RAF_SIGNATURE {
        return Err(PathPolicyError::rejected("inputPath is not a Fujifilm RAF"));
    }
    Ok(resolved)
}

pub fn canonical_render_outputs(
    request: &RenderRequest,
    output_root: &Path,
) -> Result<CanonicalRenderOutputs, PathPolicyError> {
    let definitions = [
        (
            "fullSize",
            "fullsize",
            request.outputs.full_size_path.as_str(),
            ImageFormat::Jpeg,
        ),
        (
            "preview",
            "preview",
            request.outputs.preview_path.as_str(),
            request.image.preview.format,
        ),
        (
            "thumbnail",
            "thumbnail",
            request.outputs.thumbnail_path.as_str(),
            request.image.thumbnail.format,
        ),
    ];
    let mut paths = Vec::with_capacity(definitions.len());
    let mut asset_id: Option<String> = None;

    for (name, expected_kind, value, expected_format) in definitions {
        let path = ensure_lexically_canonical(value, &format!("{name} output path"))?;
        let file_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                PathPolicyError::rejected(format!(
                    "{name} output path has an invalid edited-derivative name"
                ))
            })?;
        let captures = fuji_derivative_pattern()
            .captures(file_name)
            .ok_or_else(|| {
                PathPolicyError::rejected(format!(
                    "{name} output path has an invalid edited-derivative name"
                ))
            })?;
        if &captures["kind"] != expected_kind {
            return Err(PathPolicyError::rejected(format!(
                "{name} output path has an invalid edited-derivative name"
            )));
        }
        if captures["revision"] != request.render_revision {
            return Err(PathPolicyError::rejected(format!(
                "{name} output path does not match renderRevision"
            )));
        }
        if &captures["format"] != expected_format.extension() {
            return Err(PathPolicyError::rejected(format!(
                "{name} output extension must match requested {} format",
                expected_format.extension()
            )));
        }
        match &asset_id {
            Some(existing) if existing != &captures["asset"] => {
                return Err(PathPolicyError::rejected(
                    "all output paths must belong to the same asset UUID",
                ));
            }
            None => asset_id = Some(captures["asset"].to_owned()),
            _ => {}
        }
        paths.push(prepare_parent(&path, output_root)?);
    }

    let distinct = paths.iter().collect::<HashSet<_>>();
    if distinct.len() != paths.len() {
        return Err(PathPolicyError::rejected("output paths must be distinct"));
    }
    Ok(CanonicalRenderOutputs {
        full_size: paths.remove(0),
        preview: paths.remove(0),
        thumbnail: paths.remove(0),
    })
}

fn prepare_parent(path: &Path, output_root: &Path) -> Result<PathBuf, PathPolicyError> {
    let relative = path.strip_prefix(output_root).map_err(|_| {
        PathPolicyError::rejected("output path is outside the configured output root")
    })?;
    let relative_parent = relative.parent().ok_or_else(|| {
        PathPolicyError::rejected("output path is outside the configured output root")
    })?;
    let mut cursor = output_root.to_owned();
    for component in relative_parent.components() {
        let Component::Normal(component) = component else {
            return Err(PathPolicyError::rejected(
                "output path must already be canonical",
            ));
        };
        cursor.push(component);
        match cursor.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(PathPolicyError::rejected(
                    "output parent contains a symlink or non-directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cursor).map_err(|error| {
                    PathPolicyError::rejected(format!(
                        "cannot create output parent {}: {error}",
                        cursor.display()
                    ))
                })?;
                let metadata = cursor.symlink_metadata().map_err(|error| {
                    PathPolicyError::rejected(format!(
                        "cannot inspect output parent {}: {error}",
                        cursor.display()
                    ))
                })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(PathPolicyError::rejected(
                        "output parent contains a symlink or non-directory",
                    ));
                }
            }
            Err(error) => {
                return Err(PathPolicyError::rejected(format!(
                    "cannot inspect output parent {}: {error}",
                    cursor.display()
                )));
            }
        }
    }
    let parent = path.parent().ok_or_else(|| {
        PathPolicyError::rejected("output path is outside the configured output root")
    })?;
    let resolved_parent = parent.canonicalize().map_err(|error| {
        PathPolicyError::rejected(format!("cannot canonicalize output parent: {error}"))
    })?;
    if resolved_parent != parent || !resolved_parent.starts_with(output_root) {
        return Err(PathPolicyError::rejected(
            "output parent resolves outside the configured output root",
        ));
    }
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(
            PathPolicyError::rejected("output target must be a regular file or absent"),
        ),
        Ok(_) => Ok(path.to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(PathPolicyError::rejected(format!(
            "cannot inspect output target: {error}"
        ))),
    }
}

pub fn canonical_cleanup_path(value: &str, output_root: &Path) -> Result<PathBuf, PathPolicyError> {
    let path = ensure_lexically_canonical(value, "cleanup path")?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            PathPolicyError::rejected("cleanup path has an invalid edited-derivative name")
        })?;
    if !cleanup_derivative_pattern().is_match(file_name) {
        return Err(PathPolicyError::rejected(
            "cleanup path has an invalid edited-derivative name",
        ));
    }
    let relative = path.strip_prefix(output_root).map_err(|_| {
        PathPolicyError::rejected("cleanup path is outside the configured output root")
    })?;
    if relative.as_os_str().is_empty() {
        return Err(PathPolicyError::rejected(
            "cleanup path is outside the configured output root",
        ));
    }
    let mut cursor = output_root.to_owned();
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            let Component::Normal(component) = component else {
                return Err(PathPolicyError::rejected(
                    "cleanup path must already be canonical",
                ));
            };
            cursor.push(component);
            match cursor.symlink_metadata() {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(PathPolicyError::rejected(
                        "cleanup path resolves outside the configured output root",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(PathPolicyError::rejected(format!(
                        "cannot inspect cleanup parent: {error}"
                    )));
                }
            }
        }
    }
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(PathPolicyError::rejected("cleanup refuses symlinks"))
        }
        Ok(metadata) if !metadata.is_file() => Err(PathPolicyError::rejected(
            "cleanup refuses non-regular files",
        )),
        Ok(_) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(PathPolicyError::rejected(format!(
            "cannot inspect cleanup target: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;
    use tempfile::TempDir;

    use super::{canonical_cleanup_path, canonical_input, canonical_render_outputs};
    use crate::models::RenderRequest;

    const ASSET: &str = "01234567-89ab-4cde-8fab-0123456789ab";

    fn request(input: &Path, output: &Path) -> RenderRequest {
        let revision = "a".repeat(64);
        serde_json::from_value(json!({
            "inputPath": input,
            "profileSlug": "nostalgic-neg",
            "renderRevision": revision,
            "settings": {},
            "outputs": {
                "fullSizePath": output.join(format!("{ASSET}_fullsize_fuji_{}_edited.jpeg", "a".repeat(64))),
                "previewPath": output.join(format!("{ASSET}_preview_fuji_{}_edited.jpeg", "a".repeat(64))),
                "thumbnailPath": output.join(format!("{ASSET}_thumbnail_fuji_{}_edited.webp", "a".repeat(64)))
            },
            "image": {
                "preview": {"format": "jpeg", "quality": 80, "size": 1440},
                "thumbnail": {"format": "webp", "quality": 80, "size": 250}
            }
        }))
        .expect("request")
    }

    #[test]
    fn input_requires_a_real_raf_below_an_allowed_root() {
        let temporary = TempDir::new().expect("temporary directory");
        let allowed = temporary.path().join("allowed");
        fs::create_dir(&allowed).expect("allowed root");
        let source = allowed.join("image.RAF");
        fs::write(&source, b"FUJIFILMCCD-RAW test").expect("RAF fixture");
        assert_eq!(
            canonical_input(source.to_str().expect("utf8"), &[allowed.clone()]).expect("valid RAF"),
            source
        );

        let outside = temporary.path().join("outside.RAF");
        fs::write(&outside, b"FUJIFILMCCD-RAW test").expect("outside fixture");
        assert!(canonical_input(outside.to_str().expect("utf8"), &[allowed]).is_err());
    }

    #[test]
    fn render_outputs_create_safe_parents_and_match_revision() {
        let temporary = TempDir::new().expect("temporary directory");
        let input = temporary.path().join("image.RAF");
        let root = temporary.path().join("thumbs");
        let nested = root.join("owner/01/23");
        fs::create_dir(&root).expect("output root");
        let request = request(&input, &nested);
        let outputs = canonical_render_outputs(&request, &root).expect("valid outputs");
        assert_eq!(outputs.full_size.parent(), Some(nested.as_path()));
        assert!(nested.is_dir());
    }

    #[test]
    fn cleanup_is_bounded_to_edited_derivatives() {
        let temporary = TempDir::new().expect("temporary directory");
        let root = temporary.path().join("thumbs");
        fs::create_dir(&root).expect("output root");
        let current = root.join(format!(
            "{ASSET}_preview_fuji_{}_edited.jpeg",
            "a".repeat(64)
        ));
        let legacy = root.join(format!("{ASSET}_preview_edited.jpeg"));
        assert_eq!(
            canonical_cleanup_path(current.to_str().expect("utf8"), &root)
                .expect("current cleanup"),
            current
        );
        assert_eq!(
            canonical_cleanup_path(legacy.to_str().expect("utf8"), &root).expect("legacy cleanup"),
            legacy
        );
        assert!(canonical_cleanup_path("/tmp/arbitrary.jpeg", &root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let temporary = TempDir::new().expect("temporary directory");
        let root = temporary.path().join("thumbs");
        fs::create_dir(&root).expect("output root");
        let target = root.join(format!(
            "{ASSET}_thumbnail_fuji_{}_edited.webp",
            "a".repeat(64)
        ));
        symlink(temporary.path().join("outside"), &target).expect("symlink");
        assert!(canonical_cleanup_path(target.to_str().expect("utf8"), &root).is_err());
    }
}
