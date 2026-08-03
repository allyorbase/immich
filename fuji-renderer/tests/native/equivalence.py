"""Bounded-memory differential and performance oracle for native rendering.

The Python renderer is intentionally treated as the compatibility oracle.  The
harness runs it and a native candidate with identical API requests, compares
decoded output pixels and metadata, and records wall time plus peak resident
memory.  No RAW files or profile payloads are bundled here; callers must supply
their own licensed profile directory and camera files.
"""

from __future__ import annotations

import hashlib
import json
import math
import os
import platform
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Mapping, Sequence

import numpy as np
from PIL import Image

SCHEMA_VERSION = 2
CAMERA_MODELS = ("X-T5", "X100VI")
FULL_SENSOR_DIMENSIONS = {
    "X-T5": (7_728, 5_152),
    "X100VI": (7_728, 5_152),
}
PROFILE_SLUGS = (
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
)
CONTROL_NAMES = (
    "exposure",
    "contrast",
    "highlights",
    "shadows",
    "whites",
    "blacks",
    "temperature",
    "tint",
    "vibrance",
    "saturation",
)


def default_settings() -> dict[str, float | None]:
    return {
        "exposure": 0.0,
        "contrast": 0.0,
        "highlights": 0.0,
        "shadows": 0.0,
        "whites": 0.0,
        "blacks": 0.0,
        "temperature": None,
        "tint": None,
        "vibrance": 0.0,
        "saturation": 0.0,
    }


# Each control is exercised in both directions.  White balance uses real Kelvin
# endpoints; tint is evaluated relative to the as-shot temperature.
CONTROL_SWEEPS: tuple[tuple[str, Mapping[str, float | None]], ...] = (
    ("exposure-min", {"exposure": -5.0}),
    ("exposure-max", {"exposure": 5.0}),
    ("exposure-representative-neg", {"exposure": -1.25}),
    ("exposure-representative-pos", {"exposure": 1.25}),
    ("contrast-min", {"contrast": -100.0}),
    ("contrast-max", {"contrast": 100.0}),
    ("contrast-representative-neg", {"contrast": -35.0}),
    ("contrast-representative-pos", {"contrast": 35.0}),
    ("highlights-min", {"highlights": -100.0}),
    ("highlights-max", {"highlights": 100.0}),
    ("highlights-representative-neg", {"highlights": -35.0}),
    ("highlights-representative-pos", {"highlights": 35.0}),
    ("shadows-min", {"shadows": -100.0}),
    ("shadows-max", {"shadows": 100.0}),
    ("shadows-representative-neg", {"shadows": -35.0}),
    ("shadows-representative-pos", {"shadows": 35.0}),
    ("whites-min", {"whites": -100.0}),
    ("whites-max", {"whites": 100.0}),
    ("whites-representative-neg", {"whites": -35.0}),
    ("whites-representative-pos", {"whites": 35.0}),
    ("blacks-min", {"blacks": -100.0}),
    ("blacks-max", {"blacks": 100.0}),
    ("blacks-representative-neg", {"blacks": -35.0}),
    ("blacks-representative-pos", {"blacks": 35.0}),
    ("temperature-min", {"temperature": 2000.0}),
    ("temperature-max", {"temperature": 50_000.0}),
    ("temperature-representative-low", {"temperature": 3200.0}),
    ("temperature-representative-high", {"temperature": 8500.0}),
    ("tint-min", {"tint": -150.0}),
    ("tint-max", {"tint": 150.0}),
    ("tint-representative-neg", {"tint": -35.0}),
    ("tint-representative-pos", {"tint": 35.0}),
    ("vibrance-min", {"vibrance": -100.0}),
    ("vibrance-max", {"vibrance": 100.0}),
    ("vibrance-representative-neg", {"vibrance": -35.0}),
    ("vibrance-representative-pos", {"vibrance": 35.0}),
    ("saturation-min", {"saturation": -100.0}),
    ("saturation-max", {"saturation": 100.0}),
    ("saturation-representative-neg", {"saturation": -35.0}),
    ("saturation-representative-pos", {"saturation": 35.0}),
    (
        "combined-stress",
        {
            "exposure": 1.25,
            "contrast": 35.0,
            "highlights": -65.0,
            "shadows": 45.0,
            "whites": 25.0,
            "blacks": -30.0,
            "temperature": 6800.0,
            "tint": 24.0,
            "vibrance": 38.0,
            "saturation": -12.0,
        },
    ),
)


@dataclass(frozen=True)
class RenderCase:
    case_id: str
    camera_model: str
    raw_path: Path | None
    profile_slug: str
    settings: Mapping[str, float | None]
    family: str
    # None preserves the legacy request shape by omitting renderScale.  An
    # explicit 1.0 case proves the new optional field remains equivalent to
    # the old full-resolution contract.
    render_scale: float | None = None
    spatial_edits: tuple[Mapping[str, Any], ...] = ()
    expected_outcome: str = "success"
    evidence_status: str = "configured"


@dataclass(frozen=True)
class Gates:
    """Acceptance gates in normalized encoded RGB and Lab D50.

    The defaults allow tiny encoder-version differences while remaining much
    tighter than a visible color mismatch.  Exact intermediate buffers have no
    tolerance: shape, dtype, and every value must match.
    """

    encoded_rmse_max: float = 1.0 / 255.0
    encoded_p99_abs_max: float = 1.0 / 255.0
    minimum_fraction_abs_code_le_one: float = 0.99999
    maximum_abs_code: int = 2
    delta_e_00_mean_max: float = 0.05
    delta_e_00_p99_max: float = 0.25
    max_native_peak_rss_mib: float | None = 1536.0
    max_native_wall_seconds: float | None = None
    require_encoded_exact: bool = False
    required_exact_stages: tuple[str, ...] = ()


@dataclass(frozen=True)
class ExecutionResult:
    return_code: int
    wall_seconds: float
    peak_rss_bytes: int | None
    stdout: str
    stderr: str
    response: Mapping[str, Any] | None
    error: str | None = None


def build_matrix(
    raw_by_camera: Mapping[str, Path],
    *,
    profiles: Sequence[str] = PROFILE_SLUGS,
    control_profile: str = "nostalgic-neg",
    include_controls: bool = True,
    include_spatial: bool = True,
    include_scales: bool = True,
    mraw_pass_raw: Path | None = None,
    mraw_fail_raw: Path | None = None,
) -> list[RenderCase]:
    """Build profile coverage plus orthogonal control sweeps for each camera."""

    missing_cameras = sorted(set(CAMERA_MODELS) - set(raw_by_camera))
    if missing_cameras:
        raise ValueError(f"missing RAW path for: {', '.join(missing_cameras)}")
    unknown_profiles = sorted(set(profiles) - set(PROFILE_SLUGS))
    if unknown_profiles:
        raise ValueError(f"unknown profile slug(s): {', '.join(unknown_profiles)}")
    if control_profile not in PROFILE_SLUGS:
        raise ValueError(f"unknown control profile: {control_profile}")

    cases: list[RenderCase] = []
    for camera_model in CAMERA_MODELS:
        raw_path = Path(raw_by_camera[camera_model]).resolve()
        for profile_slug in profiles:
            cases.append(
                RenderCase(
                    case_id=f"{camera_model.lower()}--profile--{profile_slug}",
                    camera_model=camera_model,
                    raw_path=raw_path,
                    profile_slug=profile_slug,
                    settings=default_settings(),
                    family="profiles",
                )
            )
        if include_controls:
            for sweep_name, overrides in CONTROL_SWEEPS:
                settings = default_settings()
                settings.update(overrides)
                cases.append(
                    RenderCase(
                        case_id=f"{camera_model.lower()}--control--{sweep_name}",
                        camera_model=camera_model,
                        raw_path=raw_path,
                        profile_slug=control_profile,
                        settings=settings,
                        family="controls",
                    )
                )
        if include_spatial:
            spatial_cases: tuple[tuple[str, tuple[Mapping[str, Any], ...]], ...] = (
                (
                    "crop",
                    ({"action": "crop", "parameters": {"x": 64, "y": 96, "width": 2048, "height": 1365}},),
                ),
                ("rotate-90", ({"action": "rotate", "parameters": {"angle": 90}},)),
                ("mirror-horizontal", ({"action": "mirror", "parameters": {"axis": "horizontal"}},)),
                (
                    "combined",
                    (
                        {"action": "crop", "parameters": {"x": 64, "y": 96, "width": 2048, "height": 1365}},
                        {"action": "rotate", "parameters": {"angle": 270}},
                        {"action": "mirror", "parameters": {"axis": "vertical"}},
                    ),
                ),
            )
            for spatial_name, edits in spatial_cases:
                cases.append(
                    RenderCase(
                        case_id=f"{camera_model.lower()}--spatial--{spatial_name}",
                        camera_model=camera_model,
                        raw_path=raw_path,
                        profile_slug=control_profile,
                        settings=default_settings(),
                        family="spatial",
                        spatial_edits=edits,
                    )
                )
        if include_scales:
            for scale_name, render_scale in (
                ("explicit-full", 1.0),
                ("half", 0.5),
                ("quarter", 0.25),
            ):
                cases.append(
                    RenderCase(
                        case_id=f"{camera_model.lower()}--scale--{scale_name}",
                        camera_model=camera_model,
                        raw_path=raw_path,
                        profile_slug=control_profile,
                        settings=default_settings(),
                        family="scale",
                        render_scale=render_scale,
                    )
                )

    for fixture_name, fixture_path, expected_outcome in (
        ("fusion-pass", mraw_pass_raw, "success"),
        ("fusion-gate-fail", mraw_fail_raw, "failure"),
    ):
        cases.append(
            RenderCase(
                case_id=f"x100vi--mraw--{fixture_name}",
                camera_model="X100VI",
                raw_path=Path(fixture_path).resolve() if fixture_path is not None else None,
                profile_slug=control_profile,
                settings=default_settings(),
                family="mraw",
                expected_outcome=expected_outcome,
                evidence_status="configured" if fixture_path is not None else "missing-evidence",
            )
        )
    return cases


def _case_digest(case: RenderCase) -> str:
    canonical = json.dumps(
        {
            "cameraModel": case.camera_model,
            "profileSlug": case.profile_slug,
            "settings": case.settings,
            "family": case.family,
            "renderScale": case.render_scale,
            "spatialEdits": case.spatial_edits,
            "expectedOutcome": case.expected_outcome,
        },
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    return hashlib.sha256(canonical).hexdigest()


def make_render_request(case: RenderCase, output_root: Path) -> dict[str, Any]:
    """Create the production `/render` request and valid derivative names."""

    if case.raw_path is None:
        raise ValueError(f"case {case.case_id} has no configured RAW fixture")
    output_root = output_root.resolve()
    output_root.mkdir(parents=True, exist_ok=True)
    revision = _case_digest(case)
    asset_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"fuji-equivalence:{case.case_id}"))
    prefix = output_root / asset_id
    request = {
        "inputPath": str(case.raw_path),
        "profileSlug": case.profile_slug,
        "renderRevision": revision,
        "settings": dict(case.settings),
        "spatialEdits": list(case.spatial_edits),
        "outputs": {
            "fullSizePath": f"{prefix}_fullsize_fuji_{revision}_edited.jpeg",
            "previewPath": f"{prefix}_preview_fuji_{revision}_edited.jpeg",
            "thumbnailPath": f"{prefix}_thumbnail_fuji_{revision}_edited.webp",
        },
        "image": {
            "preview": {
                "format": "jpeg",
                "quality": 80,
                "progressive": False,
                "size": 1440,
            },
            "thumbnail": {
                "format": "webp",
                "quality": 80,
                "progressive": False,
                "size": 250,
            },
        },
    }
    if case.render_scale is not None:
        request["renderScale"] = case.render_scale
    return request


def _expected_render_dimensions(camera_model: str, render_scale: float) -> set[tuple[int, int]]:
    """Return landscape and portrait dimensions for one supported sensor."""

    full_width, full_height = FULL_SENSOR_DIMENSIONS[camera_model]
    scaled = (
        max(1, round(full_width * render_scale)),
        max(1, round(full_height * render_scale)),
    )
    return {scaled, tuple(reversed(scaled))}


class _ProcfsSampler:
    """Sample the aggregate RSS of a process tree without a psutil dependency."""

    def __init__(self, pid: int, interval_seconds: float = 0.02) -> None:
        self.pid = pid
        self.interval_seconds = interval_seconds
        self.peak_rss_bytes = 0
        self.samples = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._sample_loop, daemon=True)

    def start(self) -> None:
        self._sample_once()
        self._thread.start()

    def stop(self) -> int | None:
        self._stop.set()
        self._thread.join(timeout=max(1.0, self.interval_seconds * 4.0))
        self._sample_once()
        return self.peak_rss_bytes if self.samples else None

    @staticmethod
    def _children(pid: int) -> list[int]:
        path = Path(f"/proc/{pid}/task/{pid}/children")
        try:
            return [int(value) for value in path.read_text().split()]
        except (FileNotFoundError, PermissionError, ProcessLookupError, ValueError):
            return []

    @staticmethod
    def _rss(pid: int) -> int | None:
        try:
            for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) * 1024
        except (FileNotFoundError, PermissionError, ProcessLookupError, ValueError):
            return None
        return None

    def _sample_once(self) -> None:
        pending = [self.pid]
        seen: set[int] = set()
        total = 0
        observed = False
        while pending:
            pid = pending.pop()
            if pid in seen:
                continue
            seen.add(pid)
            rss = self._rss(pid)
            if rss is not None:
                total += rss
                observed = True
            pending.extend(self._children(pid))
        if observed:
            self.samples += 1
            self.peak_rss_bytes = max(self.peak_rss_bytes, total)

    def _sample_loop(self) -> None:
        while not self._stop.wait(self.interval_seconds):
            self._sample_once()


def _parse_json_stdout(stdout: str) -> Mapping[str, Any]:
    stripped = stdout.strip()
    if not stripped:
        raise ValueError("runner produced no JSON response on stdout")
    try:
        value = json.loads(stripped)
    except json.JSONDecodeError:
        # Permit human-readable startup lines, but require the final nonempty
        # line to be the complete machine response.
        value = json.loads(next(line for line in reversed(stripped.splitlines()) if line.strip()))
    if not isinstance(value, dict):
        raise ValueError("runner response must be a JSON object")
    return value


def run_command(
    command: Sequence[str],
    *,
    environment: Mapping[str, str],
    cwd: Path,
    timeout_seconds: float,
) -> ExecutionResult:
    """Run an authored command without a shell and measure its process tree."""

    started = time.monotonic()
    process = subprocess.Popen(
        list(command),
        cwd=str(cwd),
        env=dict(environment),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    sampler = _ProcfsSampler(process.pid)
    sampler.start()
    timed_out = False
    try:
        stdout, stderr = process.communicate(timeout=timeout_seconds)
    except subprocess.TimeoutExpired:
        timed_out = True
        os.killpg(process.pid, signal.SIGTERM)
        try:
            stdout, stderr = process.communicate(timeout=2.0)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            stdout, stderr = process.communicate()
    peak = sampler.stop()
    wall = time.monotonic() - started
    response: Mapping[str, Any] | None = None
    error: str | None = f"timed out after {timeout_seconds:.3f}s" if timed_out else None
    if not timed_out and process.returncode == 0:
        try:
            response = _parse_json_stdout(stdout)
        except (ValueError, StopIteration, json.JSONDecodeError) as exc:
            error = str(exc)
    elif error is None:
        error = f"runner exited with status {process.returncode}"
    return ExecutionResult(
        return_code=process.returncode,
        wall_seconds=wall,
        peak_rss_bytes=peak,
        stdout=stdout,
        stderr=stderr,
        response=response,
        error=error,
    )


def run_http(
    url: str,
    request_body: Mapping[str, Any],
    *,
    timeout_seconds: float,
    process_pid: int | None = None,
) -> ExecutionResult:
    """Measure a render against an already-running native HTTP service."""

    payload = json.dumps(request_body, separators=(",", ":")).encode("utf-8")
    http_request = urllib.request.Request(
        f"{url.rstrip('/')}/render",
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    sampler = _ProcfsSampler(process_pid) if process_pid is not None else None
    if sampler is not None:
        sampler.start()
    started = time.monotonic()
    status = 0
    body = ""
    error: str | None = None
    try:
        with urllib.request.urlopen(http_request, timeout=timeout_seconds) as response:
            status = response.status
            body = response.read().decode("utf-8")
    except urllib.error.HTTPError as exc:
        status = exc.code
        body = exc.read().decode("utf-8", errors="replace")
        error = f"HTTP {status}"
    except (urllib.error.URLError, TimeoutError) as exc:
        status = -1
        error = str(exc)
    wall = time.monotonic() - started
    peak = sampler.stop() if sampler is not None else None
    parsed: Mapping[str, Any] | None = None
    if error is None:
        try:
            parsed = _parse_json_stdout(body)
        except (ValueError, StopIteration, json.JSONDecodeError) as exc:
            error = str(exc)
    return ExecutionResult(
        return_code=0 if status == 200 else status,
        wall_seconds=wall,
        peak_rss_bytes=peak,
        stdout=body,
        stderr="",
        response=parsed,
        error=error,
    )


def _image_metadata(path: Path) -> dict[str, Any]:
    with Image.open(path) as image:
        icc = image.info.get("icc_profile")
        exif = image.getexif()
        progressive = bool(image.info.get("progressive") or image.info.get("progression"))
        return {
            "format": image.format,
            "mode": image.mode,
            "width": image.width,
            "height": image.height,
            "progressive": progressive,
            "exifOrientation": exif.get(274),
            "hasIccProfile": icc is not None,
            "iccProfileSha256": hashlib.sha256(icc).hexdigest() if icc else None,
        }


def _srgb_to_lab_d50(encoded: np.ndarray) -> np.ndarray:
    """Convert normalized encoded sRGB to Lab under a D50 reference white."""

    encoded = np.asarray(encoded, dtype=np.float64)
    linear = np.where(
        encoded <= 0.04045,
        encoded / 12.92,
        np.power((encoded + 0.055) / 1.055, 2.4),
    )
    srgb_to_xyz_d65 = np.array(
        [
            [0.4124564, 0.3575761, 0.1804375],
            [0.2126729, 0.7151522, 0.0721750],
            [0.0193339, 0.1191920, 0.9503041],
        ],
        dtype=np.float64,
    )
    d65_to_d50 = np.array(
        [
            [1.0479298, 0.0229468, -0.0501922],
            [0.0296278, 0.9904345, -0.0170738],
            [-0.0092430, 0.0150552, 0.7518743],
        ],
        dtype=np.float64,
    )
    xyz_d65 = linear @ srgb_to_xyz_d65.T
    xyz = xyz_d65 @ d65_to_d50.T
    scaled = xyz / np.array([0.96422, 1.0, 0.82521], dtype=np.float64)
    delta = 6.0 / 29.0
    transformed = np.where(
        scaled > delta**3,
        np.cbrt(scaled),
        scaled / (3.0 * delta**2) + 4.0 / 29.0,
    )
    return np.stack(
        (
            116.0 * transformed[..., 1] - 16.0,
            500.0 * (transformed[..., 0] - transformed[..., 1]),
            200.0 * (transformed[..., 1] - transformed[..., 2]),
        ),
        axis=-1,
    )


def delta_e_00(lab1: np.ndarray, lab2: np.ndarray) -> np.ndarray:
    """Vectorized CIEDE2000, validated by the published Sharma test pairs."""

    first = np.asarray(lab1, dtype=np.float64)
    second = np.asarray(lab2, dtype=np.float64)
    l1, a1, b1 = np.moveaxis(first, -1, 0)
    l2, a2, b2 = np.moveaxis(second, -1, 0)
    c1 = np.hypot(a1, b1)
    c2 = np.hypot(a2, b2)
    c_bar = (c1 + c2) / 2.0
    c_bar_7 = np.power(c_bar, 7)
    g = 0.5 * (1.0 - np.sqrt(c_bar_7 / (c_bar_7 + 25.0**7)))
    a1_prime = (1.0 + g) * a1
    a2_prime = (1.0 + g) * a2
    c1_prime = np.hypot(a1_prime, b1)
    c2_prime = np.hypot(a2_prime, b2)
    h1_prime = np.mod(np.degrees(np.arctan2(b1, a1_prime)), 360.0)
    h2_prime = np.mod(np.degrees(np.arctan2(b2, a2_prime)), 360.0)
    h1_prime = np.where((a1_prime == 0.0) & (b1 == 0.0), 0.0, h1_prime)
    h2_prime = np.where((a2_prime == 0.0) & (b2 == 0.0), 0.0, h2_prime)

    delta_l_prime = l2 - l1
    delta_c_prime = c2_prime - c1_prime
    hue_difference = h2_prime - h1_prime
    delta_h_degrees = np.where(
        c1_prime * c2_prime == 0.0,
        0.0,
        np.where(
            np.abs(hue_difference) <= 180.0,
            hue_difference,
            np.where(hue_difference > 180.0, hue_difference - 360.0, hue_difference + 360.0),
        ),
    )
    delta_h_prime = 2.0 * np.sqrt(c1_prime * c2_prime) * np.sin(np.radians(delta_h_degrees / 2.0))

    l_bar_prime = (l1 + l2) / 2.0
    c_bar_prime = (c1_prime + c2_prime) / 2.0
    hue_sum = h1_prime + h2_prime
    h_bar_prime = np.where(
        c1_prime * c2_prime == 0.0,
        hue_sum,
        np.where(
            np.abs(h1_prime - h2_prime) <= 180.0,
            hue_sum / 2.0,
            np.where(hue_sum < 360.0, (hue_sum + 360.0) / 2.0, (hue_sum - 360.0) / 2.0),
        ),
    )
    t = (
        1.0
        - 0.17 * np.cos(np.radians(h_bar_prime - 30.0))
        + 0.24 * np.cos(np.radians(2.0 * h_bar_prime))
        + 0.32 * np.cos(np.radians(3.0 * h_bar_prime + 6.0))
        - 0.20 * np.cos(np.radians(4.0 * h_bar_prime - 63.0))
    )
    delta_theta = 30.0 * np.exp(-np.square((h_bar_prime - 275.0) / 25.0))
    c_bar_prime_7 = np.power(c_bar_prime, 7)
    r_c = 2.0 * np.sqrt(c_bar_prime_7 / (c_bar_prime_7 + 25.0**7))
    s_l = 1.0 + 0.015 * np.square(l_bar_prime - 50.0) / np.sqrt(20.0 + np.square(l_bar_prime - 50.0))
    s_c = 1.0 + 0.045 * c_bar_prime
    s_h = 1.0 + 0.015 * c_bar_prime * t
    r_t = -np.sin(np.radians(2.0 * delta_theta)) * r_c
    l_term = delta_l_prime / s_l
    c_term = delta_c_prime / s_c
    h_term = delta_h_prime / s_h
    return np.sqrt(
        np.maximum(
            0.0,
            np.square(l_term) + np.square(c_term) + np.square(h_term) + r_t * c_term * h_term,
        )
    )


def _histogram_percentile(histogram: np.ndarray, percentile: float, bin_width: float) -> float:
    target = int(math.ceil(float(histogram.sum()) * percentile / 100.0))
    if target <= 0:
        return 0.0
    index = int(np.searchsorted(np.cumsum(histogram), target, side="left"))
    # Return the upper edge so gate decisions remain conservative.
    return (index + 1) * bin_width


class _RegionAccumulator:
    def __init__(self, delta_e_bin_width: float) -> None:
        self.delta_e_bin_width = delta_e_bin_width
        self.pixel_count = 0
        self.squared_error_sum = 0.0
        self.delta_sum = 0.0
        self.delta_max = 0.0
        self.error_histogram = np.zeros(256, dtype=np.int64)
        self.delta_histogram = np.zeros(
            int(math.ceil(200.0 / delta_e_bin_width)) + 1,
            dtype=np.int64,
        )

    def update(self, signed: np.ndarray, delta: np.ndarray, mask: np.ndarray) -> None:
        selected_signed = signed[mask]
        selected_delta = delta[mask]
        count = int(selected_delta.size)
        if count == 0:
            return
        self.pixel_count += count
        self.squared_error_sum += float(np.square(selected_signed.astype(np.float64)).sum())
        absolute = np.abs(selected_signed)
        self.error_histogram += np.bincount(absolute.ravel(), minlength=256)
        self.delta_sum += float(selected_delta.sum())
        self.delta_max = max(self.delta_max, float(selected_delta.max(initial=0.0)))
        indices = np.minimum(
            np.floor(selected_delta / self.delta_e_bin_width).astype(np.int64),
            self.delta_histogram.size - 1,
        )
        self.delta_histogram += np.bincount(indices, minlength=self.delta_histogram.size)

    def result(self) -> dict[str, Any]:
        if self.pixel_count == 0:
            return {"pixelCount": 0, "evidence": "empty-mask"}
        channel_count = self.pixel_count * 3
        populated = np.flatnonzero(self.error_histogram)
        maximum = int(populated[-1]) if populated.size else 0
        return {
            "pixelCount": self.pixel_count,
            "evidence": "measured",
            "rmseRgbNormalized": math.sqrt(self.squared_error_sum / channel_count) / 255.0,
            "p99AbsRgbNormalized": (_histogram_percentile(self.error_histogram, 99.0, 1.0) - 1.0) / 255.0,
            "fractionAbsRgbCodeLeOne": float(self.error_histogram[:2].sum()) / channel_count,
            "maximumAbsRgbCode": maximum,
            "deltaE00Mean": self.delta_sum / self.pixel_count,
            "deltaE00P95": _histogram_percentile(
                self.delta_histogram,
                95.0,
                self.delta_e_bin_width,
            ),
            "deltaE00P99": _histogram_percentile(
                self.delta_histogram,
                99.0,
                self.delta_e_bin_width,
            ),
            "deltaE00Max": self.delta_max,
        }


def compare_encoded_images(
    reference_path: Path,
    candidate_path: Path,
    *,
    tile_rows: int = 32,
    delta_e_bin_width: float = 0.001,
) -> dict[str, Any]:
    """Compare decoded pixels in row tiles with a bounded working set."""

    reference_metadata = _image_metadata(reference_path)
    candidate_metadata = _image_metadata(candidate_path)
    metadata_equal = reference_metadata == candidate_metadata
    result: dict[str, Any] = {
        "referenceMetadata": reference_metadata,
        "candidateMetadata": candidate_metadata,
        "metadataEqual": metadata_equal,
    }
    dimensions = (reference_metadata["width"], reference_metadata["height"])
    if dimensions != (candidate_metadata["width"], candidate_metadata["height"]):
        result.update({"comparable": False, "reason": "dimension mismatch"})
        return result

    region_names = ["global", "highlight", "neutral", "saturated"] + [
        f"hue-{start:03d}-{start + 30:03d}" for start in range(0, 360, 30)
    ]
    regions = {name: _RegionAccumulator(delta_e_bin_width) for name in region_names}
    signed_error_sum = np.zeros(3, dtype=np.float64)
    exact_pixels = 0
    new_white_clipping = 0
    new_black_clipping = 0
    pixel_count = dimensions[0] * dimensions[1]

    with Image.open(reference_path) as reference, Image.open(candidate_path) as candidate:
        for top in range(0, dimensions[1], tile_rows):
            bottom = min(dimensions[1], top + tile_rows)
            box = (0, top, dimensions[0], bottom)
            reference_tile = np.asarray(reference.crop(box).convert("RGB"), dtype=np.uint8)
            candidate_tile = np.asarray(candidate.crop(box).convert("RGB"), dtype=np.uint8)
            signed = candidate_tile.astype(np.int16) - reference_tile.astype(np.int16)
            signed_error_sum += signed.sum(axis=(0, 1), dtype=np.int64)
            exact_pixels += int(np.all(signed == 0, axis=-1).sum())
            new_white_clipping += int(((candidate_tile == 255) & (reference_tile < 255)).sum())
            new_black_clipping += int(((candidate_tile == 0) & (reference_tile > 0)).sum())

            reference_lab = _srgb_to_lab_d50(reference_tile.astype(np.float64) / 255.0)
            candidate_lab = _srgb_to_lab_d50(candidate_tile.astype(np.float64) / 255.0)
            delta = delta_e_00(reference_lab, candidate_lab)
            chroma = np.hypot(reference_lab[..., 1], reference_lab[..., 2])
            hue = np.mod(
                np.degrees(np.arctan2(reference_lab[..., 2], reference_lab[..., 1])),
                360.0,
            )
            regions["global"].update(signed, delta, np.ones(delta.shape, dtype=bool))
            regions["highlight"].update(signed, delta, reference_lab[..., 0] >= 80.0)
            regions["neutral"].update(signed, delta, chroma <= 5.0)
            regions["saturated"].update(signed, delta, chroma >= 40.0)
            colorful = chroma >= 10.0
            for start in range(0, 360, 30):
                regions[f"hue-{start:03d}-{start + 30:03d}"].update(
                    signed,
                    delta,
                    colorful & (hue >= start) & (hue < start + 30),
                )

    region_results = {name: accumulator.result() for name, accumulator in regions.items()}
    global_metrics = region_results.pop("global")
    result.update(
        {
            "comparable": True,
            "decodedPixelsExact": exact_pixels == pixel_count,
            "exactPixelFraction": exact_pixels / pixel_count,
            "signedMeanRgbCode": (signed_error_sum / pixel_count).tolist(),
            **global_metrics,
            "newWhiteClippedChannelCount": new_white_clipping,
            "newBlackClippedChannelCount": new_black_clipping,
            "strata": region_results,
            "deltaEHistogramBinWidth": delta_e_bin_width,
        }
    )
    return result


def compare_exact_arrays(reference_path: Path, candidate_path: Path) -> dict[str, Any]:
    """Require bit-exact equality for deterministic, pre-encoding stages."""

    reference = np.load(reference_path, mmap_mode="r", allow_pickle=False)
    candidate = np.load(candidate_path, mmap_mode="r", allow_pickle=False)
    metadata_equal = reference.shape == candidate.shape and reference.dtype == candidate.dtype
    if not metadata_equal:
        return {
            "exact": False,
            "referenceShape": list(reference.shape),
            "candidateShape": list(candidate.shape),
            "referenceDtype": str(reference.dtype),
            "candidateDtype": str(candidate.dtype),
            "reason": "shape or dtype mismatch",
        }
    exact = True
    mismatch_count = 0
    maximum_absolute_error = 0.0
    # Slice along the leading dimension to avoid materializing full-frame
    # floating point intermediates in the harness.
    for index in range(reference.shape[0] if reference.ndim else 1):
        first = np.asarray(reference[index] if reference.ndim else reference)
        second = np.asarray(candidate[index] if candidate.ndim else candidate)
        equal = np.array_equal(first, second, equal_nan=True)
        if not equal:
            exact = False
            unequal = ~(first == second)
            if np.issubdtype(first.dtype, np.floating):
                unequal &= ~(np.isnan(first) & np.isnan(second))
            mismatch_count += int(unequal.sum())
            difference = np.abs(first.astype(np.float64) - second.astype(np.float64))
            finite = difference[np.isfinite(difference)]
            if finite.size:
                maximum_absolute_error = max(maximum_absolute_error, float(finite.max()))
    return {
        "exact": exact,
        "shape": list(reference.shape),
        "dtype": str(reference.dtype),
        "mismatchCount": mismatch_count,
        "maximumAbsoluteError": maximum_absolute_error,
    }


def _exact_stage_paths(response: Mapping[str, Any] | None) -> Mapping[str, str]:
    if response is None:
        return {}
    stages = response.get("exactStages", {})
    if not isinstance(stages, dict):
        return {}
    return {str(name): str(path) for name, path in stages.items() if isinstance(path, str)}


def _execution_json(result: ExecutionResult) -> dict[str, Any]:
    return {
        "returnCode": result.return_code,
        "wallSeconds": result.wall_seconds,
        "peakRssBytes": result.peak_rss_bytes,
        "peakRssMiB": result.peak_rss_bytes / (1024.0**2) if result.peak_rss_bytes is not None else None,
        "error": result.error,
        "stderrTail": result.stderr[-4000:],
    }


def _response_metadata_checks(
    response: Mapping[str, Any] | None,
    request: Mapping[str, Any],
    camera_model: str,
) -> list[dict[str, Any]]:
    checks: list[dict[str, Any]] = []

    def check(name: str, actual: Any, expected: Any) -> None:
        checks.append({"name": name, "actual": actual, "expected": expected, "passed": actual == expected})

    if response is None:
        return [{"name": "response-present", "actual": False, "expected": True, "passed": False}]
    check("profileSlug", response.get("profileSlug"), request["profileSlug"])
    check("renderRevision", response.get("renderRevision"), request["renderRevision"])
    check("outputPath", response.get("outputPath"), request["outputs"]["fullSizePath"])
    summary = response.get("renderSummary")
    check(
        "renderSummary.cameraModel",
        summary.get("cameraModel") if isinstance(summary, dict) else None,
        camera_model,
    )
    check(
        "renderSummary.processModel",
        summary.get("processModel") if isinstance(summary, dict) else None,
        "lightroom-pv2012-independent-v6",
    )
    check(
        "renderSummary.fullResolutionDemosaic",
        summary.get("fullResolutionDemosaic") if isinstance(summary, dict) else None,
        float(request.get("renderScale", 1.0)) > 0.5,
    )
    outputs = response.get("outputs")
    for name, request_key in (
        ("fullSize", "fullSizePath"),
        ("preview", "previewPath"),
        ("thumbnail", "thumbnailPath"),
    ):
        output = outputs.get(name) if isinstance(outputs, dict) else None
        output_path = Path(request["outputs"][request_key])
        check(
            f"outputs.{name}.path",
            output.get("path") if isinstance(output, dict) else None,
            str(output_path),
        )
        if output_path.is_file():
            metadata = _image_metadata(output_path)
            check(
                f"outputs.{name}.width",
                output.get("width") if isinstance(output, dict) else None,
                metadata["width"],
            )
            check(
                f"outputs.{name}.height",
                output.get("height") if isinstance(output, dict) else None,
                metadata["height"],
            )
            if name == "fullSize":
                check("width", response.get("width"), metadata["width"])
                check("height", response.get("height"), metadata["height"])
                if "renderScale" in request and not request.get("spatialEdits"):
                    render_scale = float(request["renderScale"])
                    dimensions = (metadata["width"], metadata["height"])
                    expected_dimensions = _expected_render_dimensions(
                        camera_model,
                        render_scale,
                    )
                    checks.append(
                        {
                            "name": "outputs.fullSize.renderScaleDimensions",
                            "actual": dimensions,
                            "expected": sorted(expected_dimensions),
                            "passed": dimensions in expected_dimensions,
                        }
                    )
    return checks


def _expected_output_metadata_failures(
    name: str,
    metadata: Mapping[str, Any],
    request: Mapping[str, Any],
) -> list[str]:
    derivative = request["image"].get("preview" if name == "preview" else "thumbnail", {})
    expected_format = "JPEG" if name in ("fullSize", "preview") else "WEBP"
    expected_progressive = False if name == "fullSize" else bool(derivative.get("progressive"))
    failures: list[str] = []
    if metadata.get("format") != expected_format:
        failures.append(f"{name}: expected {expected_format} encoding")
    if metadata.get("mode") != "RGB":
        failures.append(f"{name}: expected RGB pixels")
    if metadata.get("progressive") != expected_progressive:
        failures.append(f"{name}: progressive metadata differs from request")
    if metadata.get("exifOrientation") not in (None, 1):
        failures.append(f"{name}: output retains a non-normal EXIF orientation")
    if name != "fullSize":
        maximum_edge = int(derivative["size"])
        if max(int(metadata["width"]), int(metadata["height"])) > maximum_edge:
            failures.append(f"{name}: dimensions exceed requested long-edge cap")
    return failures


def _region_gate_failures(name: str, metrics: Mapping[str, Any], gates: Gates) -> list[str]:
    if metrics.get("evidence") == "empty-mask":
        return []
    failures: list[str] = []
    if float(metrics["fractionAbsRgbCodeLeOne"]) < gates.minimum_fraction_abs_code_le_one:
        failures.append(
            f"{name}: fewer than {gates.minimum_fraction_abs_code_le_one:.6%} of channel codes are within one"
        )
    if int(metrics["maximumAbsRgbCode"]) > gates.maximum_abs_code:
        failures.append(f"{name}: maximum channel-code error exceeds {gates.maximum_abs_code}")
    if float(metrics["rmseRgbNormalized"]) > gates.encoded_rmse_max:
        failures.append(f"{name}: normalized RGB RMSE exceeds {gates.encoded_rmse_max}")
    if float(metrics["p99AbsRgbNormalized"]) > gates.encoded_p99_abs_max:
        failures.append(f"{name}: normalized RGB p99 exceeds {gates.encoded_p99_abs_max}")
    if float(metrics["deltaE00Mean"]) > gates.delta_e_00_mean_max:
        failures.append(f"{name}: mean DeltaE00 exceeds {gates.delta_e_00_mean_max}")
    if float(metrics["deltaE00P99"]) > gates.delta_e_00_p99_max:
        failures.append(f"{name}: DeltaE00 p99 exceeds {gates.delta_e_00_p99_max}")
    return failures


def _output_gate_failures(name: str, metrics: Mapping[str, Any], gates: Gates) -> list[str]:
    failures: list[str] = []
    if not metrics.get("comparable"):
        return [f"{name}: encoded images are not geometrically comparable"]
    if not metrics.get("metadataEqual"):
        failures.append(f"{name}: output metadata differs")
    if gates.require_encoded_exact and not metrics.get("decodedPixelsExact"):
        failures.append(f"{name}: decoded pixels are not exact")
    failures.extend(_region_gate_failures(name, metrics, gates))
    for stratum, stratum_metrics in metrics.get("strata", {}).items():
        failures.extend(_region_gate_failures(f"{name}/{stratum}", stratum_metrics, gates))
    if int(metrics["newWhiteClippedChannelCount"]) != 0:
        failures.append(f"{name}: candidate introduces new white clipping")
    if int(metrics["newBlackClippedChannelCount"]) != 0:
        failures.append(f"{name}: candidate introduces new black clipping")
    return failures


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _warm_filesystem_cache(paths: Sequence[Path]) -> int:
    """Read immutable inputs before a measured pair so neither runner is first-I/O biased."""

    total = 0
    scratch_size = 4 * 1024 * 1024
    for path in paths:
        with path.open("rb") as source:
            for block in iter(lambda: source.read(scratch_size), b""):
                total += len(block)
    return total


def _failure_is_mraw_gate(result: ExecutionResult) -> bool:
    evidence = f"{result.error or ''}\n{result.stdout}\n{result.stderr}".casefold()
    mentions_mraw = "m-raw" in evidence or "mraw" in evidence
    mentions_gate = any(word in evidence for word in ("compatib", "fusion", "geometry", "metadata", "frame"))
    return mentions_mraw and mentions_gate


def _performance_comparison(
    python_wall_seconds: float,
    native_wall_seconds: float,
    python_peak_rss_bytes: int | None,
    native_peak_rss_bytes: int | None,
) -> dict[str, float | None]:
    """Return directional ratios plus human-readable improvement factors.

    Positive order values mean Rust improved on Python; negative values mean
    it regressed. RSS factors remain unavailable when either process could not
    be sampled rather than silently treating a missing measurement as zero.
    """

    wall_native_to_python = native_wall_seconds / python_wall_seconds if python_wall_seconds > 0.0 else None
    speedup = python_wall_seconds / native_wall_seconds if native_wall_seconds > 0.0 else None
    rss_native_to_python = (
        native_peak_rss_bytes / python_peak_rss_bytes
        if native_peak_rss_bytes is not None
        and native_peak_rss_bytes > 0
        and python_peak_rss_bytes is not None
        and python_peak_rss_bytes > 0
        else None
    )
    memory_reduction = (
        python_peak_rss_bytes / native_peak_rss_bytes
        if native_peak_rss_bytes is not None
        and native_peak_rss_bytes > 0
        and python_peak_rss_bytes is not None
        and python_peak_rss_bytes > 0
        else None
    )
    return {
        "wallTimeRatioNativeToPython": wall_native_to_python,
        "wallTimeRatioRustToPython": wall_native_to_python,
        "pythonToNativeSpeedupFactor": speedup,
        "pythonToRustSpeedupFactor": speedup,
        "wallSecondsSavedPythonMinusRust": python_wall_seconds - native_wall_seconds,
        "timeImprovementOrdersOfMagnitude": (math.log10(speedup) if speedup is not None and speedup > 0.0 else None),
        "peakRssRatioNativeToPython": rss_native_to_python,
        "peakRssRatioRustToPython": rss_native_to_python,
        "pythonToNativeMemoryReductionFactor": memory_reduction,
        "pythonToRustMemoryReductionFactor": memory_reduction,
        "peakRssBytesSavedPythonMinusRust": (
            python_peak_rss_bytes - native_peak_rss_bytes
            if python_peak_rss_bytes is not None and native_peak_rss_bytes is not None
            else None
        ),
        "memoryImprovementOrdersOfMagnitude": (
            math.log10(memory_reduction) if memory_reduction is not None and memory_reduction > 0.0 else None
        ),
    }


def _performance_summary(case_reports: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    def stats(values: Sequence[float]) -> dict[str, float | None]:
        if not values:
            return {"count": 0, "median": None, "p95": None, "maximum": None}
        array = np.asarray(values, dtype=np.float64)
        return {
            "count": int(array.size),
            "median": float(np.percentile(array, 50)),
            "p95": float(np.percentile(array, 95)),
            "maximum": float(array.max()),
        }

    def summarize(selected: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
        accurate = [case for case in selected if case.get("accuracyPassed") is True]
        eligible = [
            case
            for case in accurate
            if case.get("performanceComparable", True) is True
        ]
        return {
            "accuracyEligibleCaseCount": len(accurate),
            "accuracyFailedCaseCount": len(selected) - len(accurate),
            "performanceEligibleCaseCount": len(eligible),
            "performanceIncomparableCaseCount": len(accurate) - len(eligible),
            "nativeWallSeconds": stats([float(case["native"]["wallSeconds"]) for case in selected]),
            "rustWallSeconds": stats([float(case.get("rust", case["native"])["wallSeconds"]) for case in selected]),
            "pythonWallSeconds": stats([float(case["python"]["wallSeconds"]) for case in selected]),
            "pythonToNativeSpeedupFactor": stats(
                [
                    float(case["performance"]["pythonToNativeSpeedupFactor"])
                    for case in eligible
                    if case["performance"]["pythonToNativeSpeedupFactor"] is not None
                ]
            ),
            "pythonToRustSpeedupFactor": stats(
                [
                    float(case["performance"]["pythonToRustSpeedupFactor"])
                    for case in eligible
                    if case["performance"]["pythonToRustSpeedupFactor"] is not None
                ]
            ),
            "timeImprovementOrdersOfMagnitude": stats(
                [
                    float(case["performance"]["timeImprovementOrdersOfMagnitude"])
                    for case in eligible
                    if case["performance"]["timeImprovementOrdersOfMagnitude"] is not None
                ]
            ),
            "nativePeakRssMiB": stats(
                [float(case["native"]["peakRssMiB"]) for case in selected if case["native"]["peakRssMiB"] is not None]
            ),
            "rustPeakRssMiB": stats(
                [
                    float(case.get("rust", case["native"])["peakRssMiB"])
                    for case in selected
                    if case.get("rust", case["native"])["peakRssMiB"] is not None
                ]
            ),
            "pythonPeakRssMiB": stats(
                [float(case["python"]["peakRssMiB"]) for case in selected if case["python"]["peakRssMiB"] is not None]
            ),
            "pythonToNativeMemoryReductionFactor": stats(
                [
                    float(case["performance"]["pythonToNativeMemoryReductionFactor"])
                    for case in eligible
                    if case["performance"]["pythonToNativeMemoryReductionFactor"] is not None
                ]
            ),
            "pythonToRustMemoryReductionFactor": stats(
                [
                    float(case["performance"]["pythonToRustMemoryReductionFactor"])
                    for case in eligible
                    if case["performance"]["pythonToRustMemoryReductionFactor"] is not None
                ]
            ),
            "memoryImprovementOrdersOfMagnitude": stats(
                [
                    float(case["performance"]["memoryImprovementOrdersOfMagnitude"])
                    for case in eligible
                    if case["performance"]["memoryImprovementOrdersOfMagnitude"] is not None
                ]
            ),
        }

    executed = [case for case in case_reports if case.get("status") == "executed"]

    def grouped(field: str) -> dict[str, Any]:
        values = sorted({str(case.get(field, "unspecified")) for case in executed})
        return {
            value: summarize(
                [case for case in executed if str(case.get(field, "unspecified")) == value]
            )
            for value in values
        }

    return {
        "all": summarize(executed),
        "byFamily": grouped("family"),
        "byCamera": grouped("cameraModel"),
        "byProfile": grouped("profileSlug"),
        "byRenderScale": grouped("renderScale"),
        "byOperation": grouped("operation"),
        "byCacheState": grouped("cacheState"),
    }


@dataclass
class SuiteOptions:
    profile_root: Path
    work_root: Path
    report_path: Path
    native_command: Sequence[str] | None = None
    native_url: str | None = None
    native_pid: int | None = None
    timeout_seconds: float = 1800.0
    gates: Gates = field(default_factory=Gates)
    cwd: Path = field(default_factory=lambda: Path(__file__).resolve().parents[2])


def run_suite(cases: Sequence[RenderCase], options: SuiteOptions) -> dict[str, Any]:
    """Run the complete oracle/candidate matrix and atomically save a report."""

    if (options.native_command is None) == (options.native_url is None):
        raise ValueError("choose exactly one native runner: command or URL")
    options.work_root.mkdir(parents=True, exist_ok=True)
    options.report_path.parent.mkdir(parents=True, exist_ok=True)
    oracle_script = Path(__file__).with_name("oracle_runner.py")
    environment = os.environ.copy()
    environment.update(
        {
            "FUJI_RENDERER_PROFILE_ROOT": str(options.profile_root.resolve()),
            "FUJI_RENDERER_INPUT_ROOTS": os.pathsep.join(
                sorted({str(case.raw_path.parent.resolve()) for case in cases if case.raw_path is not None})
            ),
        }
    )
    unique_raw_paths = {case.raw_path for case in cases if case.raw_path is not None}
    raw_hashes = {str(raw_path): _sha256(raw_path) for raw_path in unique_raw_paths}
    profile_files = sorted(
        path
        for path in options.profile_root.resolve().rglob("*")
        if path.is_file() and not path.is_symlink()
    )
    case_reports: list[dict[str, Any]] = []

    for index, case in enumerate(cases):
        if case.evidence_status != "configured" or case.raw_path is None:
            case_reports.append(
                {
                    "id": case.case_id,
                    "family": case.family,
                    "cameraModel": case.camera_model,
                    "profileSlug": case.profile_slug,
                    "settings": dict(case.settings),
                    "renderScale": 1.0 if case.render_scale is None else case.render_scale,
                    "renderScaleExplicit": case.render_scale is not None,
                    "expectedOutcome": case.expected_outcome,
                    "status": "missing-evidence",
                    "reason": "no configurable M-RAW fixture path was supplied",
                    "failures": [],
                    "passed": None,
                }
            )
            continue
        case_root = options.work_root / f"{index:03d}-{case.case_id}"
        oracle_root = case_root / "python"
        native_root = case_root / "native"
        oracle_request = make_render_request(case, oracle_root)
        native_request = make_render_request(case, native_root)
        oracle_request_path = case_root / "python-request.json"
        native_request_path = case_root / "native-request.json"
        case_root.mkdir(parents=True, exist_ok=True)
        oracle_request_path.write_text(json.dumps(oracle_request, indent=2) + "\n")
        native_request_path.write_text(json.dumps(native_request, indent=2) + "\n")
        for request in (oracle_request, native_request):
            for output_path in request["outputs"].values():
                path = Path(output_path)
                if path.is_symlink():
                    raise ValueError(f"refusing stale symlink in harness output: {path}")
                path.unlink(missing_ok=True)

        warm_read_bytes = _warm_filesystem_cache([case.raw_path, *profile_files])
        oracle_env = dict(environment)
        oracle_env["FUJI_RENDERER_OUTPUT_ROOT"] = str(oracle_root.resolve())
        native_env = dict(environment)
        native_env["FUJI_RENDERER_OUTPUT_ROOT"] = str(native_root.resolve())

        def run_oracle() -> ExecutionResult:
            return run_command(
                [sys.executable, str(oracle_script), "--request-json", str(oracle_request_path)],
                environment=oracle_env,
                cwd=options.cwd,
                timeout_seconds=options.timeout_seconds,
            )

        def run_native() -> ExecutionResult:
            if options.native_command is not None:
                command = [
                    str(native_request_path) if token == "{request}" else token for token in options.native_command
                ]
                if "{request}" not in options.native_command:
                    command.extend(("render", "--request-json", str(native_request_path)))
                return run_command(
                    command,
                    environment=native_env,
                    cwd=options.cwd,
                    timeout_seconds=options.timeout_seconds,
                )
            assert options.native_url is not None
            return run_http(
                options.native_url,
                native_request,
                timeout_seconds=options.timeout_seconds,
                process_pid=options.native_pid,
            )

        execution_order = "python-then-rust" if index % 2 == 0 else "rust-then-python"
        if index % 2 == 0:
            oracle = run_oracle()
            native = run_native()
        else:
            native = run_native()
            oracle = run_oracle()

        failures: list[str] = []
        if case.expected_outcome == "failure":
            if oracle.error is None:
                failures.append("Python oracle unexpectedly accepted fusion-gate-fail fixture")
            elif not _failure_is_mraw_gate(oracle):
                failures.append("Python failure did not identify the M-RAW compatibility/fusion gate")
            if native.error is None:
                failures.append("native renderer unexpectedly accepted fusion-gate-fail fixture")
            elif not _failure_is_mraw_gate(native):
                failures.append("native failure did not identify the M-RAW compatibility/fusion gate")
            published = [
                value
                for request in (oracle_request, native_request)
                for value in request["outputs"].values()
                if Path(value).exists()
            ]
            if published:
                failures.append("failure fixture published derivative output")
            oracle_checks: list[dict[str, Any]] = []
            native_checks: list[dict[str, Any]] = []
            output_comparisons: dict[str, Any] = {}
            exact_comparisons: dict[str, Any] = {}
        else:
            if oracle.error:
                failures.append(f"Python oracle failed: {oracle.error}")
            if native.error:
                failures.append(f"native renderer failed: {native.error}")
            oracle_checks = _response_metadata_checks(
                oracle.response,
                oracle_request,
                case.camera_model,
            )
            native_checks = _response_metadata_checks(
                native.response,
                native_request,
                case.camera_model,
            )
            failures.extend(f"Python metadata: {item['name']}" for item in oracle_checks if not item["passed"])
            failures.extend(f"native metadata: {item['name']}" for item in native_checks if not item["passed"])
            oracle_summary = oracle.response.get("renderSummary") if oracle.response else None
            native_summary = native.response.get("renderSummary") if native.response else None
            if isinstance(oracle_summary, dict) and isinstance(native_summary, dict):
                for key in ("rawHighlightHeadroomEffective", "multiRawFusionEnabled"):
                    if native_summary.get(key) != oracle_summary.get(key):
                        failures.append(f"renderSummary.{key}: native differs from Python oracle")
            if case.family == "mraw":
                for runner_name, summary in (("Python", oracle_summary), ("native", native_summary)):
                    if not isinstance(summary, dict) or summary.get("multiRawFusionEnabled") is not True:
                        failures.append(f"{runner_name} M-RAW pass fixture did not report fusion enabled")

            output_comparisons = {}
            for output_name, output_key in (
                ("fullSize", "fullSizePath"),
                ("preview", "previewPath"),
                ("thumbnail", "thumbnailPath"),
            ):
                reference_path = Path(oracle_request["outputs"][output_key])
                candidate_path = Path(native_request["outputs"][output_key])
                if not reference_path.is_file() or not candidate_path.is_file():
                    missing = [str(path) for path in (reference_path, candidate_path) if not path.is_file()]
                    output_comparisons[output_name] = {
                        "comparable": False,
                        "missing": missing,
                    }
                    failures.append(f"{output_name}: missing output file(s)")
                    continue
                metrics = compare_encoded_images(reference_path, candidate_path)
                output_comparisons[output_name] = metrics
                failures.extend(
                    _expected_output_metadata_failures(
                        output_name,
                        metrics["referenceMetadata"],
                        oracle_request,
                    )
                )
                failures.extend(
                    _expected_output_metadata_failures(
                        output_name,
                        metrics["candidateMetadata"],
                        native_request,
                    )
                )
                failures.extend(_output_gate_failures(output_name, metrics, options.gates))

            exact_comparisons = {}
            oracle_stages = _exact_stage_paths(oracle.response)
            native_stages = _exact_stage_paths(native.response)
            exact_stage_names = sorted(set(oracle_stages) & set(native_stages))
            for stage_name in exact_stage_names:
                comparison = compare_exact_arrays(
                    Path(oracle_stages[stage_name]),
                    Path(native_stages[stage_name]),
                )
                exact_comparisons[stage_name] = comparison
                if not comparison["exact"]:
                    failures.append(f"exact stage {stage_name}: values differ")
            for stage_name in options.gates.required_exact_stages:
                if stage_name not in exact_comparisons:
                    failures.append(f"required exact stage {stage_name}: artifact missing")

        # Freeze color/geometry/metadata accuracy before resource budgets add
        # their own release-gate failures. Accurate-but-slow candidates still
        # belong in performance comparisons; fast-but-inaccurate ones cannot
        # support improvement claims.
        accuracy_passed = not failures
        native_rss_mib = native.peak_rss_bytes / (1024.0**2) if native.peak_rss_bytes is not None else None
        if options.gates.max_native_peak_rss_mib is not None:
            if native_rss_mib is None:
                failures.append("native peak RSS was not measured")
            elif native_rss_mib > options.gates.max_native_peak_rss_mib:
                failures.append(
                    f"native peak RSS {native_rss_mib:.1f} MiB exceeds {options.gates.max_native_peak_rss_mib:.1f} MiB"
                )
        if (
            options.gates.max_native_wall_seconds is not None
            and native.wall_seconds > options.gates.max_native_wall_seconds
        ):
            failures.append(
                f"native wall time {native.wall_seconds:.3f}s exceeds {options.gates.max_native_wall_seconds:.3f}s"
            )

        case_reports.append(
            {
                "id": case.case_id,
                "family": case.family,
                "operation": "commit",
                "cacheState": "cold-process-warm-filesystem",
                "executionOrder": execution_order,
                "warmReadBytes": warm_read_bytes,
                "status": "executed",
                "cameraModel": case.camera_model,
                "inputSha256": raw_hashes[str(case.raw_path)],
                "profileSlug": case.profile_slug,
                "settings": dict(case.settings),
                "renderScale": 1.0 if case.render_scale is None else case.render_scale,
                "renderScaleExplicit": case.render_scale is not None,
                "spatialEdits": list(case.spatial_edits),
                "expectedOutcome": case.expected_outcome,
                "python": _execution_json(oracle),
                "native": _execution_json(native),
                "rust": _execution_json(native),
                "performanceComparable": options.native_command is not None,
                "performance": _performance_comparison(
                    oracle.wall_seconds,
                    native.wall_seconds,
                    oracle.peak_rss_bytes,
                    native.peak_rss_bytes,
                ),
                "responseChecks": {"python": oracle_checks, "native": native_checks},
                "encodedOutputs": output_comparisons,
                "exactStages": exact_comparisons,
                "failures": failures,
                "accuracyPassed": accuracy_passed,
                "passed": not failures,
            }
        )

    executed = [case for case in case_reports if case["status"] == "executed"]
    missing_evidence = [case for case in case_reports if case["status"] == "missing-evidence"]
    all_executed_passed = all(case["passed"] for case in executed)
    evidence_complete = not missing_evidence
    report = {
        "schemaVersion": SCHEMA_VERSION,
        "generatedAt": datetime.now(timezone.utc).isoformat(),
        "environment": {
            "platform": platform.platform(),
            "python": sys.version,
            "processor": platform.processor(),
        },
        "configuration": {
            "profileRoot": str(options.profile_root.resolve()),
            "nativeRunner": "http" if options.native_url else "command",
            "nativeUrl": options.native_url,
            "gates": asdict(options.gates),
            "caseCount": len(cases),
        },
        "cases": case_reports,
        "performance": _performance_summary(case_reports),
        "summary": {
            "passed": all_executed_passed,
            "evidenceComplete": evidence_complete,
            "releaseGatePassed": all_executed_passed and evidence_complete,
            "passedCases": sum(bool(case["passed"]) for case in executed),
            "failedCases": sum(not bool(case["passed"]) for case in executed),
            "missingEvidenceCases": len(missing_evidence),
            "caseCount": len(case_reports),
        },
    }
    temporary = options.report_path.with_suffix(options.report_path.suffix + ".tmp")
    temporary.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
    os.replace(temporary, options.report_path)
    return report


def _native_command(value: str) -> list[str]:
    command = shlex.split(value)
    if not command:
        raise ValueError("native command must not be empty")
    return command


def main(argv: Sequence[str] | None = None) -> int:
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile-root", type=Path, default=os.environ.get("FUJI_PROFILE_ROOT"))
    parser.add_argument("--xt5-raw", type=Path, default=os.environ.get("FUJI_XT5_RAW"))
    parser.add_argument("--x100vi-raw", type=Path, default=os.environ.get("FUJI_X100VI_RAW"))
    parser.add_argument("--mraw-pass-raw", type=Path, default=os.environ.get("FUJI_MRAW_PASS_RAW"))
    parser.add_argument("--mraw-fail-raw", type=Path, default=os.environ.get("FUJI_MRAW_FAIL_RAW"))
    runner = parser.add_mutually_exclusive_group()
    runner.add_argument(
        "--native-command",
        default=os.environ.get("FUJI_NATIVE_COMMAND", "fuji-renderer-native"),
        help=(
            "shell-like words only; no shell is used. {request} is replaced, "
            "or `render --request-json PATH` is appended"
        ),
    )
    runner.add_argument("--native-url", default=os.environ.get("FUJI_NATIVE_URL"))
    parser.add_argument("--native-pid", type=int, default=os.environ.get("FUJI_NATIVE_PID"))
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--work-root", type=Path)
    parser.add_argument("--profiles", default=",".join(PROFILE_SLUGS))
    parser.add_argument(
        "--case",
        action="append",
        default=[],
        help=(
            "run only this exact generated case id; repeat for multiple cases. "
            "This is a targeted development/benchmark mode, not the full release gate"
        ),
    )
    parser.add_argument("--skip-controls", action="store_true")
    parser.add_argument("--skip-spatial", action="store_true")
    parser.add_argument("--skip-scales", action="store_true")
    parser.add_argument("--timeout", type=float, default=1800.0)
    parser.add_argument("--encoded-rmse-max", type=float, default=1.0 / 255.0)
    parser.add_argument("--encoded-p99-max", type=float, default=1.0 / 255.0)
    parser.add_argument("--minimum-fraction-code-within-one", type=float, default=0.99999)
    parser.add_argument("--maximum-code-error", type=int, default=2)
    parser.add_argument("--delta-e-mean-max", type=float, default=0.05)
    parser.add_argument("--delta-e-p99-max", type=float, default=0.25)
    parser.add_argument("--max-native-rss-mib", type=float, default=1536.0)
    parser.add_argument("--max-native-wall-seconds", type=float)
    parser.add_argument("--require-encoded-exact", action="store_true")
    parser.add_argument("--required-exact-stage", action="append", default=[])
    arguments = parser.parse_args(argv)
    for name in ("profile_root", "xt5_raw", "x100vi_raw"):
        if getattr(arguments, name) is None:
            parser.error(f"--{name.replace('_', '-')} is required (or set its FUJI_* environment variable)")
    profiles = tuple(value.strip() for value in arguments.profiles.split(",") if value.strip())
    cases = build_matrix(
        {"X-T5": arguments.xt5_raw, "X100VI": arguments.x100vi_raw},
        profiles=profiles,
        include_controls=not arguments.skip_controls,
        include_spatial=not arguments.skip_spatial,
        include_scales=not arguments.skip_scales,
        mraw_pass_raw=arguments.mraw_pass_raw,
        mraw_fail_raw=arguments.mraw_fail_raw,
    )
    if arguments.case:
        requested_cases = set(arguments.case)
        available_cases = {case.case_id for case in cases}
        unknown_cases = sorted(requested_cases - available_cases)
        if unknown_cases:
            parser.error("unknown --case id(s): " + ", ".join(unknown_cases))
        cases = [case for case in cases if case.case_id in requested_cases]
    temporary_context = None
    work_root = arguments.work_root
    if work_root is None:
        temporary_context = tempfile.TemporaryDirectory(prefix="fuji-native-equivalence-")
        work_root = Path(temporary_context.name)
    try:
        report = run_suite(
            cases,
            SuiteOptions(
                profile_root=arguments.profile_root,
                work_root=work_root,
                report_path=arguments.report,
                native_command=None if arguments.native_url else _native_command(arguments.native_command),
                native_url=arguments.native_url,
                native_pid=arguments.native_pid,
                timeout_seconds=arguments.timeout,
                gates=Gates(
                    encoded_rmse_max=arguments.encoded_rmse_max,
                    encoded_p99_abs_max=arguments.encoded_p99_max,
                    minimum_fraction_abs_code_le_one=arguments.minimum_fraction_code_within_one,
                    maximum_abs_code=arguments.maximum_code_error,
                    delta_e_00_mean_max=arguments.delta_e_mean_max,
                    delta_e_00_p99_max=arguments.delta_e_p99_max,
                    max_native_peak_rss_mib=arguments.max_native_rss_mib,
                    max_native_wall_seconds=arguments.max_native_wall_seconds,
                    require_encoded_exact=arguments.require_encoded_exact,
                    required_exact_stages=tuple(arguments.required_exact_stage),
                ),
            ),
        )
    finally:
        if temporary_context is not None:
            temporary_context.cleanup()
    print(json.dumps(report["summary"], sort_keys=True))
    return 0 if report["summary"]["releaseGatePassed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
