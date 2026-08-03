"""One-shot adapter that runs the current Python renderer as the oracle."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
from typing import Any

from fuji_renderer.engine import (
    PROCESS_MODEL,
    RENDERER_RELEASE,
    RENDERER_VERSION,
    stage_render,
)
from fuji_renderer.models import RenderRequest


def _response(request: RenderRequest, staged: Any) -> dict[str, Any]:
    manifest = staged.manifest
    active_crop = manifest.get("active_crop", {})
    multi_raw = active_crop.get("multi_raw", {}) if isinstance(active_crop, dict) else {}
    headroom = manifest.get("raw_highlight_headroom", {})
    raw_metadata = manifest.get("raw_metadata", {})
    if not isinstance(multi_raw, dict):
        multi_raw = {}
    if not isinstance(headroom, dict):
        headroom = {}
    if not isinstance(raw_metadata, dict):
        raw_metadata = {}
    full_width, full_height = staged.sizes["fullSize"]
    paths = {
        "fullSize": request.outputs.full_size_path,
        "preview": request.outputs.preview_path,
        "thumbnail": request.outputs.thumbnail_path,
    }
    return {
        "outputPath": paths["fullSize"],
        "profileSlug": request.profile_slug,
        "width": full_width,
        "height": full_height,
        "rendererVersion": RENDERER_VERSION,
        "rendererRelease": RENDERER_RELEASE,
        "renderRevision": request.render_revision,
        "outputs": {
            name: {
                "path": paths[name],
                "width": staged.sizes[name][0],
                "height": staged.sizes[name][1],
            }
            for name in ("fullSize", "preview", "thumbnail")
        },
        "renderSummary": {
            "processModel": PROCESS_MODEL,
            "cameraModel": str(raw_metadata.get("camera_model", "")),
            "fullResolutionDemosaic": bool(
                manifest.get("full_resolution_demosaic")
            ),
            "rawHighlightHeadroomEffective": bool(headroom.get("effective")),
            "multiRawFusionEnabled": bool(multi_raw.get("fusion_enabled")),
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--request-json", type=Path, required=True)
    arguments = parser.parse_args()
    request = RenderRequest.model_validate_json(arguments.request_json.read_text())
    profile_root = Path(os.environ["FUJI_RENDERER_PROFILE_ROOT"]).resolve()
    staged = stage_render(
        input_path=Path(request.input_path),
        profile_root=profile_root,
        profile_slug=request.profile_slug,
        settings=request.settings,
        render_scale=request.render_scale,
        spatial_edits=request.spatial_edits,
        full_size_path=Path(request.outputs.full_size_path),
        preview_path=Path(request.outputs.preview_path),
        thumbnail_path=Path(request.outputs.thumbnail_path),
        preview_settings=request.image.preview,
        thumbnail_settings=request.image.thumbnail,
    )
    try:
        response = _response(request, staged)
        for name in ("thumbnail", "preview", "fullSize"):
            temporary, final = staged.paths[name]
            os.replace(temporary, final)
        print(json.dumps(response, sort_keys=True))
    finally:
        staged.cleanup()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
