from fuji_renderer.engine import (
    CAMERA_ADOBE_STANDARD_PROFILES,
    EXPECTED_PROFILE_SHA256,
    PROFILE_SPECS,
    SUPPORTED_CAMERA_MODELS,
)


def test_profile_slug_set_is_exact() -> None:
    assert set(PROFILE_SPECS) == {
        "acros",
        "acros-g-filter",
        "acros-r-filter",
        "acros-ye-filter",
        "astia-soft",
        "bleach-bypass",
        "classic-chrome",
        "classic-neg",
        "eterna-cinema",
        "monochrome",
        "monochrome-g-filter",
        "monochrome-r-filter",
        "monochrome-ye-filter",
        "nostalgic-neg",
        "pro-neg-hi",
        "pro-neg-std",
        "provia-standard",
        "reala-ace-v2",
        "sepia",
        "velvia-vivid",
    }


def test_enhanced_profiles_use_provia_base() -> None:
    for slug in ("bleach-bypass", "classic-neg", "nostalgic-neg", "sepia"):
        assert PROFILE_SPECS[slug].dcp == "dcp/provia-standard.dcp"
        assert PROFILE_SPECS[slug].rgb_table == f"rgb-tables/{slug}.rgbtable"


def test_every_runtime_profile_file_has_a_pinned_hash() -> None:
    required = set(CAMERA_ADOBE_STANDARD_PROFILES.values())
    for profile in PROFILE_SPECS.values():
        required.add(profile.dcp)
        if profile.rgb_table:
            required.add(profile.rgb_table)
    assert set(EXPECTED_PROFILE_SHA256) == required
    assert all(len(digest) == 64 for digest in EXPECTED_PROFILE_SHA256.values())


def test_supported_cameras_have_distinct_pinned_adobe_standard_profiles() -> None:
    assert SUPPORTED_CAMERA_MODELS == {"X-T5", "X100VI"}
    assert set(CAMERA_ADOBE_STANDARD_PROFILES) == SUPPORTED_CAMERA_MODELS
    assert len(set(CAMERA_ADOBE_STANDARD_PROFILES.values())) == 2
