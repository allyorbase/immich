from __future__ import annotations

import asyncio
import math
from pathlib import Path
from typing import Any

import pytest
from fastapi import HTTPException
from pydantic import ValidationError

from fuji_renderer import app as renderer_app
from fuji_renderer import engine
from fuji_renderer.config import RendererConfig
from fuji_renderer.models import PreviewRequest
from fuji_renderer.paths import RAF_SIGNATURE

REQUEST_ID = "11234567-89ab-4cde-8fab-0123456789ab"
SOURCE_ID = "01234567-89ab-4cde-8fab-0123456789ab"
REVISION = "b" * 64


def _payload(input_path: Path, request_id: str = REQUEST_ID) -> dict[str, Any]:
    return {
        "requestId": request_id,
        "sourceId": SOURCE_ID,
        "inputPath": str(input_path),
        "sourceChecksum": "a" * 40,
        "recipeRevision": REVISION,
        "profileSlug": "nostalgic-neg",
        "settings": {},
        "spatialEdits": [],
        "image": {"format": "jpeg", "quality": 85, "size": 2048},
    }


def _fixture(tmp_path: Path) -> tuple[Path, RendererConfig]:
    input_root = tmp_path / "input"
    output_root = tmp_path / "output"
    profile_root = tmp_path / "profiles"
    cache_root = tmp_path / "cache"
    for directory in (input_root, output_root, profile_root, cache_root):
        directory.mkdir()
    raw_path = input_root / "image.RAF"
    raw_path.write_bytes(RAF_SIGNATURE + b"fixture")
    return raw_path, RendererConfig(
        input_roots=(input_root,),
        output_root=output_root,
        profile_root=profile_root,
        cache_root=cache_root,
    )


def _staged(options: dict[str, object], body: bytes = b"preview-jpeg") -> engine.StagedRender:
    paths: dict[str, tuple[Path, Path]] = {}
    for name, option in (
        ("fullSize", "full_size_path"),
        ("preview", "preview_path"),
        ("thumbnail", "thumbnail_path"),
    ):
        final = options[option]
        assert isinstance(final, Path)
        temporary = final.with_name(f".{final.name}.test-stage")
        temporary.write_bytes(body if name == "preview" else b"discard")
        paths[name] = (temporary, final)
    return engine.StagedRender(
        paths=paths,
        sizes={"fullSize": (1200, 800), "preview": (1200, 800), "thumbnail": (1, 1)},
        manifest={},
    )


def _preview_route(config: RendererConfig) -> Any:
    application = renderer_app.create_app(config)
    return next(route for route in application.routes if getattr(route, "path", None) == "/preview")


def test_preview_request_defaults_to_fast_bounded_scale(tmp_path: Path) -> None:
    request = PreviewRequest.model_validate(_payload(tmp_path / "image.RAF"))
    assert request.render_scale == 0.1875
    assert request.model_dump(by_alias=True)["renderScale"] == 0.1875

    for value in (0.125, 0.25, 0.5):
        request = PreviewRequest.model_validate({**_payload(tmp_path / "image.RAF"), "renderScale": value})
        assert request.render_scale == value


def test_python_fallback_uses_native_cache_root_default(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    output_root = tmp_path / "output"
    monkeypatch.setenv("FUJI_RENDERER_OUTPUT_ROOT", str(output_root))
    monkeypatch.delenv("FUJI_RENDERER_CACHE_ROOT", raising=False)

    config = RendererConfig.from_env()

    assert config.cache_root == output_root / ".fuji-native-cache-v1"


@pytest.mark.parametrize(
    "value",
    (0.0, -0.25, 0.500_001, math.nan, math.inf, -math.inf, True, "0.25", None),
)
def test_preview_request_rejects_unsafe_scale(tmp_path: Path, value: object) -> None:
    with pytest.raises(ValidationError):
        PreviewRequest.model_validate({**_payload(tmp_path / "image.RAF"), "renderScale": value})


def test_preview_is_transient_scales_canonical_crop_and_returns_no_store_jpeg(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    raw_path, config = _fixture(tmp_path)
    observed: dict[str, object] = {}

    def fake_stage_render(**options: object) -> engine.StagedRender:
        observed.update(options)
        return _staged(options)

    monkeypatch.setattr(renderer_app, "stage_render", fake_stage_render)
    route = _preview_route(config)
    request = PreviewRequest.model_validate(
        {
            **_payload(raw_path),
            "spatialEdits": [
                {
                    "action": "crop",
                    "parameters": {"x": 10, "y": 20, "width": 101, "height": 51},
                },
                {"action": "rotate", "parameters": {"angle": 90}},
            ],
        }
    )

    response = asyncio.run(route.endpoint(request))

    assert response.body == b"preview-jpeg"
    assert response.media_type == "image/jpeg"
    assert response.headers["cache-control"] == "private, no-store, no-transform"
    assert response.headers["x-fuji-request-id"] == REQUEST_ID
    assert response.headers["x-fuji-recipe-revision"] == REVISION
    assert response.headers["x-fuji-image-width"] == "1200"
    assert response.headers["x-fuji-image-height"] == "800"
    assert observed["input_path"] == raw_path
    assert observed["render_scale"] == 0.1875
    edits = observed["spatial_edits"]
    assert isinstance(edits, list)
    crop = edits[0].parameters
    assert (crop.x, crop.y, crop.width, crop.height) == (2, 4, 19, 9)
    assert edits[1].parameters.angle == 90
    for name in ("full_size_path", "preview_path", "thumbnail_path"):
        path = observed[name]
        assert isinstance(path, Path)
        assert path.parent.parent == config.cache_root
        assert not path.exists()
        assert not path.parent.exists()
    assert list(config.output_root.iterdir()) == []
    assert config.cache_root is not None
    assert list(config.cache_root.iterdir()) == []


def test_preview_crop_scaling_uses_ties_to_even_and_preserves_far_edge_pixel(
    tmp_path: Path,
) -> None:
    payload = _payload(tmp_path / "image.RAF")
    payload["renderScale"] = 0.5
    payload["spatialEdits"] = [
        {
            "action": "crop",
            "parameters": {"x": 1, "y": 1, "width": 4, "height": 4},
        }
    ]
    request = PreviewRequest.model_validate(payload)
    crop = renderer_app._scale_spatial_edits(
        request.spatial_edits,
        request.render_scale,
    )[0].parameters
    assert (crop.x, crop.y, crop.width, crop.height) == (0, 0, 2, 2)

    payload["renderScale"] = 0.1875
    payload["spatialEdits"] = [
        {
            "action": "crop",
            "parameters": {"x": 5151, "y": 7727, "width": 1, "height": 1},
        }
    ]
    request = PreviewRequest.model_validate(payload)
    crop = renderer_app._scale_spatial_edits(
        request.spatial_edits,
        request.render_scale,
    )[0].parameters
    assert (crop.x, crop.y, crop.width, crop.height) == (965, 1448, 1, 1)


def test_preview_failure_removes_private_workspace(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    raw_path, config = _fixture(tmp_path)
    workspaces: list[Path] = []

    def failing_stage_render(**options: object) -> engine.StagedRender:
        preview_path = options["preview_path"]
        assert isinstance(preview_path, Path)
        workspaces.append(preview_path.parent)
        (preview_path.parent / "partial").write_bytes(b"partial")
        raise RuntimeError("fixture failure")

    monkeypatch.setattr(renderer_app, "stage_render", failing_stage_render)
    route = _preview_route(config)
    request = PreviewRequest.model_validate(_payload(raw_path))

    with pytest.raises(HTTPException) as raised:
        asyncio.run(route.endpoint(request))

    assert raised.value.status_code == 500
    assert workspaces and all(not workspace.exists() for workspace in workspaces)
    assert list(config.output_root.iterdir()) == []
    assert config.cache_root is not None
    assert list(config.cache_root.iterdir()) == []


def test_latest_preview_per_source_wins_without_parallel_core_execution(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    raw_path, config = _fixture(tmp_path)
    entered: asyncio.Event | None = None
    release: asyncio.Event | None = None
    active = 0
    maximum_active = 0
    calls = 0

    def fake_stage_render(**options: object) -> engine.StagedRender:
        return _staged(options)

    async def controlled_to_thread(
        function: Any,
        *args: object,
        **kwargs: object,
    ) -> object:
        nonlocal active, maximum_active, calls
        assert entered is not None and release is not None
        calls += 1
        call = calls
        active += 1
        maximum_active = max(maximum_active, active)
        try:
            if call == 1:
                entered.set()
                await release.wait()
            return function(*args, **kwargs)
        finally:
            active -= 1

    monkeypatch.setattr(renderer_app, "stage_render", fake_stage_render)
    monkeypatch.setattr(renderer_app.asyncio, "to_thread", controlled_to_thread)
    first = PreviewRequest.model_validate(_payload(raw_path))
    second = PreviewRequest.model_validate(_payload(raw_path, "21234567-89ab-4cde-8fab-0123456789ab"))

    async def exercise() -> tuple[object, object]:
        nonlocal entered, release
        entered = asyncio.Event()
        release = asyncio.Event()
        route = _preview_route(config)
        first_task = asyncio.create_task(route.endpoint(first))
        await entered.wait()
        second_task = asyncio.create_task(route.endpoint(second))
        await asyncio.sleep(0)
        release.set()
        return tuple(await asyncio.gather(first_task, second_task, return_exceptions=True))

    first_result, second_result = asyncio.run(exercise())

    assert isinstance(first_result, HTTPException)
    assert first_result.status_code == 409
    assert not isinstance(second_result, BaseException)
    assert second_result.headers["x-fuji-request-id"] == str(second.request_id)
    assert maximum_active == 1
    assert list(config.output_root.iterdir()) == []
    assert config.cache_root is not None
    assert list(config.cache_root.iterdir()) == []


def test_preview_cancellation_waits_for_core_and_cleans_workspace(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    raw_path, config = _fixture(tmp_path)
    entered: asyncio.Event | None = None
    release: asyncio.Event | None = None
    workspaces: list[Path] = []

    def fake_stage_render(**options: object) -> engine.StagedRender:
        preview_path = options["preview_path"]
        assert isinstance(preview_path, Path)
        workspaces.append(preview_path.parent)
        return _staged(options)

    async def controlled_to_thread(
        function: Any,
        *args: object,
        **kwargs: object,
    ) -> object:
        assert entered is not None and release is not None
        entered.set()
        await release.wait()
        return function(*args, **kwargs)

    monkeypatch.setattr(renderer_app, "stage_render", fake_stage_render)
    monkeypatch.setattr(renderer_app.asyncio, "to_thread", controlled_to_thread)
    request = PreviewRequest.model_validate(_payload(raw_path))

    async def exercise() -> None:
        nonlocal entered, release
        entered = asyncio.Event()
        release = asyncio.Event()
        route = _preview_route(config)
        task = asyncio.create_task(route.endpoint(request))
        await entered.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        release.set()
        for _ in range(10_000):
            if workspaces and not workspaces[0].exists():
                break
            await asyncio.sleep(0)
        assert workspaces and not workspaces[0].exists()

    asyncio.run(exercise())

    assert workspaces and all(not workspace.exists() for workspace in workspaces)
    assert list(config.output_root.iterdir()) == []
    assert config.cache_root is not None
    assert list(config.cache_root.iterdir()) == []
