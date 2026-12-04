from __future__ import annotations

import asyncio
import math
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import numpy as np
import pytest
from PIL import Image
from pydantic import ValidationError

from fuji_renderer import engine, pipeline
from fuji_renderer.config import RendererConfig
from fuji_renderer.models import RenderRequest
from fuji_renderer.paths import RAF_SIGNATURE

REVISION = "a" * 64
ASSET_ID = "01234567-89ab-4cde-8fab-0123456789ab"


def _request_payload(input_path: Path, output_root: Path) -> dict[str, Any]:
    prefix = output_root / ASSET_ID
    return {
        "inputPath": str(input_path),
        "profileSlug": "nostalgic-neg",
        "renderRevision": REVISION,
        "settings": {},
        "spatialEdits": [],
        "outputs": {
            "fullSizePath": f"{prefix}_fullsize_fuji_{REVISION}_edited.jpeg",
            "previewPath": f"{prefix}_preview_fuji_{REVISION}_edited.jpeg",
            "thumbnailPath": f"{prefix}_thumbnail_fuji_{REVISION}_edited.webp",
        },
        "image": {
            "preview": {"format": "jpeg", "quality": 80, "size": 1440},
            "thumbnail": {"format": "webp", "quality": 80, "size": 250},
        },
    }


def test_render_scale_defaults_to_full_size_and_accepts_supported_fractions(
    tmp_path: Path,
) -> None:
    payload = _request_payload(tmp_path / "image.RAF", tmp_path / "output")
    assert RenderRequest.model_validate(payload).render_scale == 1.0

    for value in (1.0, 0.5, 0.25):
        payload["renderScale"] = value
        request = RenderRequest.model_validate(payload)
        assert request.render_scale == value
        assert request.model_dump(by_alias=True)["renderScale"] == value


@pytest.mark.parametrize(
    "value",
    (0.0, -0.25, 1.000_001, math.nan, math.inf, -math.inf, True, False, "0.5", None),
)
def test_render_scale_rejects_invalid_or_coerced_values(
    tmp_path: Path,
    value: object,
) -> None:
    payload = _request_payload(tmp_path / "image.RAF", tmp_path / "output")
    payload["renderScale"] = value
    with pytest.raises(ValidationError):
        RenderRequest.model_validate(payload)


@pytest.mark.parametrize(
    ("render_scale", "full_resolution", "expected_shape", "expected_half_size"),
    (
        (1.0, True, (8, 12, 3), False),
        (0.5, False, (4, 6, 3), True),
        (0.25, False, (2, 3, 3), True),
    ),
)
def test_pipeline_scale_selects_decode_resolution_and_exact_dimensions(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    render_scale: float,
    full_resolution: bool,
    expected_shape: tuple[int, int, int],
    expected_half_size: bool,
) -> None:
    observed_half_size: list[bool] = []

    def fake_decode(_: Path, **options: object) -> tuple[np.ndarray, dict[str, object]]:
        half_size = bool(options["half_size"])
        observed_half_size.append(half_size)
        width, height = (6, 4) if half_size else (12, 8)
        decoded = np.arange(height * width * 3, dtype=np.uint16).reshape(height, width, 3)
        return decoded, {
            "geometry": {
                "source_origin": [0, 0],
                "source_size": [12, 8],
                "target_origin": [0, 0],
                "target_size": [12, 8],
                "full_mosaic_size": [12, 8],
                "xtrans_phase_shift": [0, 0],
                "decode_scale": 2 if half_size else 1,
            },
            "output": {
                "size": [width, height],
                "orientation": "native",
                "libraw_flip": 0,
                "highlight_headroom": {"enabled": False},
            },
            "rawpy_version": "test",
            "libraw_version": [0, 21, 0],
        }

    monkeypatch.setattr(pipeline, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setattr(pipeline, "_require_deterministic_libraw", lambda: None)
    monkeypatch.setattr(
        pipeline,
        "parse_raf_metadata",
        lambda _: SimpleNamespace(camera_model="X-T5"),
    )
    monkeypatch.setattr(pipeline, "decode_fuji_full_active", fake_decode)

    linear, *_ = pipeline._decode_raf_linear_prophoto(
        tmp_path / "image.RAF",
        max_width=1_000_000,
        full_resolution_demosaic=full_resolution,
        render_scale=render_scale,
        preserve_raw_highlight_headroom=False,
    )

    assert linear.shape == expected_shape
    assert observed_half_size == [expected_half_size]


def test_pipeline_rejects_scale_with_an_exact_target_size(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    monkeypatch.setattr(pipeline, "_require_deterministic_libraw", lambda: None)
    with pytest.raises(ValueError, match="mutually exclusive"):
        pipeline._decode_raf_linear_prophoto(
            tmp_path / "image.RAF",
            max_width=100,
            target_size=(50, 50),
            render_scale=0.5,
        )


@pytest.mark.parametrize(
    ("render_scale", "expected_full_resolution"),
    ((1.0, True), (0.5, False), (0.25, False)),
)
def test_engine_propagates_scale_and_selects_half_size_decode(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    render_scale: float,
    expected_full_resolution: bool,
) -> None:
    profile_root = tmp_path / "profiles"
    spec = engine.PROFILE_SPECS["nostalgic-neg"]
    for relative in (spec.dcp, spec.rgb_table):
        assert relative is not None
        path = profile_root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"fixture")
    observed: dict[str, object] = {}

    def fake_render(**options: object) -> dict[str, object]:
        observed.update(options)
        size = (max(1, round(12 * render_scale)), max(1, round(8 * render_scale)))
        Image.new("RGB", size, "gray").save(options["output_path"], format="JPEG")
        return {"render_scale": render_scale}

    monkeypatch.setattr(engine, "verify_profile_bundle", lambda _: None)
    monkeypatch.setattr(
        engine,
        "parse_raf_metadata",
        lambda _: SimpleNamespace(camera_model="X-T5"),
    )
    monkeypatch.setattr(engine.pipeline, "render", fake_render)
    payload = _request_payload(tmp_path / "image.RAF", tmp_path)
    request = RenderRequest.model_validate({**payload, "renderScale": render_scale})

    staged = engine.stage_render(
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
        assert observed["render_scale"] == render_scale
        assert observed["full_resolution_demosaic"] is expected_full_resolution
        assert staged.sizes["fullSize"] == (
            max(1, round(12 * render_scale)),
            max(1, round(8 * render_scale)),
        )
    finally:
        staged.cleanup()


def test_http_render_route_forwards_server_scale(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    try:
        from fuji_renderer import app as renderer_app
    except ImportError as error:
        pytest.skip(f"installed FastAPI/Pydantic pair is incompatible: {error}")

    input_root = tmp_path / "input"
    output_root = tmp_path / "output"
    profile_root = tmp_path / "profiles"
    for directory in (input_root, output_root, profile_root):
        directory.mkdir()
    raw_path = input_root / "image.RAF"
    raw_path.write_bytes(RAF_SIGNATURE + b"fixture")
    observed: dict[str, object] = {}

    def fake_stage_render(**options: object) -> engine.StagedRender:
        observed.update(options)
        paths: dict[str, tuple[Path, Path]] = {}
        for name, option in (
            ("fullSize", "full_size_path"),
            ("preview", "preview_path"),
            ("thumbnail", "thumbnail_path"),
        ):
            final = options[option]
            assert isinstance(final, Path)
            temporary = final.with_name(f".{final.name}.test-stage")
            temporary.write_bytes(b"staged")
            paths[name] = (temporary, final)
        return engine.StagedRender(
            paths=paths,
            sizes={name: (3, 2) for name in paths},
            manifest={"raw_metadata": {"camera_model": "X-T5"}},
        )

    monkeypatch.setattr(renderer_app, "stage_render", fake_stage_render)
    application = renderer_app.create_app(
        RendererConfig(
            input_roots=(input_root,),
            output_root=output_root,
            profile_root=profile_root,
        )
    )
    route = next(route for route in application.routes if getattr(route, "path", None) == "/render")
    request = RenderRequest.model_validate(
        {**_request_payload(raw_path, output_root), "renderScale": 0.25}
    )

    response = asyncio.run(route.endpoint(request))

    assert observed["render_scale"] == 0.25
    assert response.width == 3
    assert response.height == 2
    assert response.render_summary.full_resolution_demosaic is False
