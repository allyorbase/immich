from __future__ import annotations

import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

import numpy as np
import pytest
from PIL import Image

from .equivalence import (
    CAMERA_MODELS,
    CONTROL_NAMES,
    PROFILE_SLUGS,
    Gates,
    RenderCase,
    SuiteOptions,
    _expected_render_dimensions,
    _output_gate_failures,
    _performance_comparison,
    _performance_summary,
    build_matrix,
    compare_encoded_images,
    compare_exact_arrays,
    default_settings,
    delta_e_00,
    make_render_request,
    run_command,
    run_suite,
)


def test_performance_report_quantifies_factors_and_orders_only_after_accuracy() -> None:
    improvement = _performance_comparison(100.0, 1.0, 10_000, 100)
    assert improvement == {
        "wallTimeRatioNativeToPython": 0.01,
        "wallTimeRatioRustToPython": 0.01,
        "pythonToNativeSpeedupFactor": 100.0,
        "pythonToRustSpeedupFactor": 100.0,
        "wallSecondsSavedPythonMinusRust": 99.0,
        "timeImprovementOrdersOfMagnitude": 2.0,
        "peakRssRatioNativeToPython": 0.01,
        "peakRssRatioRustToPython": 0.01,
        "pythonToNativeMemoryReductionFactor": 100.0,
        "pythonToRustMemoryReductionFactor": 100.0,
        "peakRssBytesSavedPythonMinusRust": 9_900,
        "memoryImprovementOrdersOfMagnitude": 2.0,
    }
    passing = {
        "status": "executed",
        "passed": True,
        "accuracyPassed": True,
        "family": "profiles",
        "cameraModel": "X-T5",
        "profileSlug": "provia-standard",
        "python": {"wallSeconds": 100.0, "peakRssMiB": 1000.0},
        "native": {"wallSeconds": 1.0, "peakRssMiB": 10.0},
        "performance": improvement,
    }
    failing = {
        **passing,
        "passed": False,
        "accuracyPassed": False,
        "profileSlug": "velvia-vivid",
        "performance": _performance_comparison(1000.0, 0.1, 100_000, 10),
    }
    over_budget_but_accurate = {
        **passing,
        "passed": False,
        "accuracyPassed": True,
        "profileSlug": "classic-chrome",
    }
    summary = _performance_summary([passing, failing, over_budget_but_accurate])
    assert summary["all"]["accuracyEligibleCaseCount"] == 2
    assert summary["all"]["accuracyFailedCaseCount"] == 1
    assert summary["all"]["performanceEligibleCaseCount"] == 2
    assert summary["all"]["pythonToNativeSpeedupFactor"]["median"] == 100.0
    assert summary["all"]["pythonToRustSpeedupFactor"]["median"] == 100.0
    assert summary["all"]["timeImprovementOrdersOfMagnitude"]["median"] == 2.0
    assert summary["byCamera"]["X-T5"]["accuracyEligibleCaseCount"] == 2
    assert summary["byProfile"]["velvia-vivid"]["accuracyEligibleCaseCount"] == 0


def test_full_matrix_covers_every_profile_control_and_camera(tmp_path: Path) -> None:
    raws = {camera: tmp_path / f"{camera}.RAF" for camera in CAMERA_MODELS}
    cases = build_matrix(raws)

    for camera in CAMERA_MODELS:
        camera_cases = [case for case in cases if case.camera_model == camera]
        default_profiles = {case.profile_slug for case in camera_cases if case.family == "profiles"}
        assert default_profiles == set(PROFILE_SLUGS)
        control_cases = [case for case in camera_cases if case.family == "controls"]
        for control in CONTROL_NAMES:
            values = [case.settings[control] for case in control_cases if case.settings[control] is not None]
            if control == "temperature":
                assert min(values) < 5000 < max(values)
            else:
                assert min(values) < 0 < max(values)
        assert min(case.settings["exposure"] for case in control_cases) == -5.0
        assert max(case.settings["exposure"] for case in control_cases) == 5.0
        extrema = {
            "contrast": (-100.0, 100.0),
            "highlights": (-100.0, 100.0),
            "shadows": (-100.0, 100.0),
            "whites": (-100.0, 100.0),
            "blacks": (-100.0, 100.0),
            "tint": (-150.0, 150.0),
            "vibrance": (-100.0, 100.0),
            "saturation": (-100.0, 100.0),
        }
        for control, (minimum, maximum) in extrema.items():
            non_null_values = [case.settings[control] for case in control_cases if case.settings[control] is not None]
            assert min(non_null_values) == minimum
            assert max(non_null_values) == maximum
        temperatures = [
            case.settings["temperature"] for case in control_cases if case.settings["temperature"] is not None
        ]
        assert min(temperatures) == 2000.0
        assert max(temperatures) == 50_000.0
        spatial_cases = [case for case in camera_cases if case.family == "spatial"]
        actions = {edit["action"] for case in spatial_cases for edit in case.spatial_edits}
        assert actions == {"crop", "rotate", "mirror"}
        scale_cases = [case for case in camera_cases if case.family == "scale"]
        assert {case.render_scale for case in scale_cases} == {1.0, 0.5, 0.25}

    missing_evidence = [case for case in cases if case.evidence_status == "missing-evidence"]
    assert {case.case_id for case in missing_evidence} == {
        "x100vi--mraw--fusion-pass",
        "x100vi--mraw--fusion-gate-fail",
    }


def test_render_scale_request_preserves_legacy_shape_and_propagates_explicit_values(
    tmp_path: Path,
) -> None:
    raw_path = tmp_path / "image.RAF"
    legacy = RenderCase(
        case_id="legacy",
        camera_model="X-T5",
        raw_path=raw_path,
        profile_slug="nostalgic-neg",
        settings=default_settings(),
        family="profiles",
    )
    scaled = RenderCase(
        case_id="quarter",
        camera_model="X-T5",
        raw_path=raw_path,
        profile_slug="nostalgic-neg",
        settings=default_settings(),
        family="scale",
        render_scale=0.25,
    )

    legacy_request = make_render_request(legacy, tmp_path / "legacy")
    scaled_request = make_render_request(scaled, tmp_path / "scaled")

    assert "renderScale" not in legacy_request
    assert scaled_request["renderScale"] == 0.25
    assert legacy_request["renderRevision"] != scaled_request["renderRevision"]


def test_supported_sensor_scale_dimensions_cover_half_and_quarter_outputs() -> None:
    for camera in CAMERA_MODELS:
        assert _expected_render_dimensions(camera, 1.0) == {
            (7_728, 5_152),
            (5_152, 7_728),
        }
        assert _expected_render_dimensions(camera, 0.5) == {
            (3_864, 2_576),
            (2_576, 3_864),
        }
        assert _expected_render_dimensions(camera, 0.25) == {
            (1_932, 1_288),
            (1_288, 1_932),
        }


def test_exact_array_comparison_has_zero_tolerance(tmp_path: Path) -> None:
    reference = tmp_path / "reference.npy"
    same = tmp_path / "same.npy"
    changed = tmp_path / "changed.npy"
    values = np.linspace(0.0, 1.0, 72, dtype=np.float32).reshape(4, 6, 3)
    np.save(reference, values, allow_pickle=False)
    np.save(same, values.copy(), allow_pickle=False)
    modified = values.copy()
    modified[2, 3, 1] = np.nextafter(modified[2, 3, 1], np.float32(2.0))
    np.save(changed, modified, allow_pickle=False)

    assert compare_exact_arrays(reference, same)["exact"] is True
    result = compare_exact_arrays(reference, changed)
    assert result["exact"] is False
    assert result["mismatchCount"] == 1
    assert result["maximumAbsoluteError"] > 0


@pytest.mark.parametrize(
    ("first", "second", "expected"),
    [
        ((50.0000, 2.6772, -79.7751), (50.0000, 0.0000, -82.7485), 2.0425),
        ((50.0000, 3.1571, -77.2803), (50.0000, 0.0000, -82.7485), 2.8615),
        ((50.0000, 2.8361, -74.0200), (50.0000, 0.0000, -82.7485), 3.4412),
        ((50.0000, -1.3802, -84.2814), (50.0000, 0.0000, -82.7485), 1.0000),
        ((50.0000, -1.1848, -84.8006), (50.0000, 0.0000, -82.7485), 1.0000),
        ((50.0000, -0.9009, -85.5211), (50.0000, 0.0000, -82.7485), 1.0000),
        ((50.0000, 0.0000, 0.0000), (50.0000, -1.0000, 2.0000), 2.3669),
        ((50.0000, 2.4900, -0.0010), (50.0000, -2.4900, 0.0011), 7.2195),
    ],
)
def test_ciede2000_matches_published_reference_pairs(first, second, expected) -> None:
    actual = float(delta_e_00(np.array(first), np.array(second)))
    assert actual == pytest.approx(expected, abs=5e-5)


def test_encoded_comparison_uses_decoded_pixels_and_metadata(tmp_path: Path) -> None:
    reference = tmp_path / "reference.png"
    same = tmp_path / "same.png"
    changed = tmp_path / "changed.png"
    pixels = np.arange(12 * 16 * 3, dtype=np.uint8).reshape(12, 16, 3)
    Image.fromarray(pixels, mode="RGB").save(reference)
    Image.fromarray(pixels, mode="RGB").save(same)
    pixels[4, 5] = (255, 0, 127)
    Image.fromarray(pixels, mode="RGB").save(changed)

    identity = compare_encoded_images(reference, same, tile_rows=3)
    assert identity["decodedPixelsExact"] is True
    assert identity["metadataEqual"] is True
    assert identity["rmseRgbNormalized"] == 0
    assert identity["deltaE00Mean"] == 0

    difference = compare_encoded_images(reference, changed, tile_rows=3)
    assert difference["decodedPixelsExact"] is False
    assert difference["rmseRgbNormalized"] > 0
    assert difference["deltaE00Max"] > 0
    assert difference["newWhiteClippedChannelCount"] > 0
    assert difference["newBlackClippedChannelCount"] > 0
    failures = _output_gate_failures("fixture", difference, Gates())
    assert any("99.999000%" in failure for failure in failures)
    assert any("new white clipping" in failure for failure in failures)
    assert any("new black clipping" in failure for failure in failures)


@pytest.mark.skipif(not Path("/proc/self/status").is_file(), reason="RSS sampling requires Linux procfs")
def test_command_runner_records_wall_time_and_peak_process_tree_rss(tmp_path: Path) -> None:
    code = "import json,time; payload=bytearray(16*1024*1024); time.sleep(.12); print(json.dumps({'ok':len(payload)}))"
    result = run_command(
        [sys.executable, "-c", code],
        environment=os.environ.copy(),
        cwd=tmp_path,
        timeout_seconds=5.0,
    )

    assert result.error is None
    assert result.response == {"ok": 16 * 1024 * 1024}
    assert result.wall_seconds >= 0.1
    assert result.peak_rss_bytes is not None
    assert result.peak_rss_bytes >= 16 * 1024 * 1024


def test_missing_mraw_fixtures_are_explicit_release_evidence(tmp_path: Path) -> None:
    cases = build_matrix(
        {camera: tmp_path / f"{camera}.RAF" for camera in CAMERA_MODELS},
        profiles=(),
        include_controls=False,
        include_spatial=False,
        include_scales=False,
    )
    report_path = tmp_path / "report.json"
    report = run_suite(
        cases,
        SuiteOptions(
            profile_root=tmp_path / "profiles-not-needed",
            work_root=tmp_path / "work",
            report_path=report_path,
            native_command=[sys.executable],
        ),
    )

    assert report["summary"] == {
        "passed": True,
        "evidenceComplete": False,
        "releaseGatePassed": False,
        "passedCases": 0,
        "failedCases": 0,
        "missingEvidenceCases": 2,
        "caseCount": 2,
    }
    assert {case["status"] for case in report["cases"]} == {"missing-evidence"}
    assert json.loads(report_path.read_text())["summary"]["releaseGatePassed"] is False


def test_cli_exact_case_filter_rejects_unknown_case(tmp_path: Path) -> None:
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "tests.native.equivalence",
            "--profile-root",
            str(tmp_path / "profiles"),
            "--xt5-raw",
            str(tmp_path / "xt5.RAF"),
            "--x100vi-raw",
            str(tmp_path / "x100vi.RAF"),
            "--profiles",
            "nostalgic-neg",
            "--skip-controls",
            "--skip-spatial",
            "--case",
            "not-a-real-case",
            "--report",
            str(tmp_path / "report.json"),
        ],
        cwd=Path(__file__).resolve().parents[2],
        check=False,
        capture_output=True,
        text=True,
    )

    assert result.returncode == 2
    assert "unknown --case id(s): not-a-real-case" in result.stderr


def _integration_environment() -> tuple[Path, Path, Path, Path, Path, list[str], Path] | None:
    names = (
        "FUJI_PROFILE_ROOT",
        "FUJI_XT5_RAW",
        "FUJI_X100VI_RAW",
        "FUJI_MRAW_PASS_RAW",
        "FUJI_MRAW_FAIL_RAW",
        "FUJI_NATIVE_COMMAND",
    )
    if any(not os.environ.get(name) for name in names):
        return None
    report = Path(os.environ.get("FUJI_NATIVE_EQ_REPORT", "/tmp/fuji-native-equivalence-report.json"))
    return (
        Path(os.environ["FUJI_PROFILE_ROOT"]),
        Path(os.environ["FUJI_XT5_RAW"]),
        Path(os.environ["FUJI_X100VI_RAW"]),
        Path(os.environ["FUJI_MRAW_PASS_RAW"]),
        Path(os.environ["FUJI_MRAW_FAIL_RAW"]),
        shlex.split(os.environ["FUJI_NATIVE_COMMAND"]),
        report,
    )


def test_native_renderer_matches_python_oracle(tmp_path: Path) -> None:
    configured = _integration_environment()
    if configured is None:
        pytest.skip("set profile, X-T5, X100VI, M-RAW pass/fail, and native-command fixtures to run native equivalence")
    profile_root, xt5_raw, x100vi_raw, mraw_pass, mraw_fail, native_command, report_path = configured
    for path in (profile_root, xt5_raw, x100vi_raw, mraw_pass, mraw_fail):
        assert path.exists(), f"configured fixture does not exist: {path}"
    selected = os.environ.get("FUJI_NATIVE_EQ_PROFILES")
    profiles = tuple(selected.split(",")) if selected else PROFILE_SLUGS
    cases = build_matrix(
        {"X-T5": xt5_raw, "X100VI": x100vi_raw},
        profiles=profiles,
        include_controls=os.environ.get("FUJI_NATIVE_EQ_SKIP_CONTROLS") != "1",
        mraw_pass_raw=mraw_pass,
        mraw_fail_raw=mraw_fail,
    )
    report = run_suite(
        cases,
        SuiteOptions(
            profile_root=profile_root,
            work_root=tmp_path,
            report_path=report_path,
            native_command=native_command,
            gates=Gates(
                max_native_peak_rss_mib=float(os.environ.get("FUJI_NATIVE_MAX_RSS_MIB", "1536")),
                max_native_wall_seconds=(
                    float(os.environ["FUJI_NATIVE_MAX_WALL_SECONDS"])
                    if os.environ.get("FUJI_NATIVE_MAX_WALL_SECONDS")
                    else None
                ),
            ),
        ),
    )
    assert report["summary"]["releaseGatePassed"], json.dumps(report["summary"], sort_keys=True)
