from types import SimpleNamespace

from fuji_luts.raf import _mraw_frame_compatibility_fingerprint


def _metadata(**overrides):
    values = {
        "format_version": "0201",
        "camera_id": "FA179503",
        "camera_model": "X100VI",
        "directory_version": "0132",
        "metadata_length": 22260,
        "raw_image_full_size": (7872, 5196),
        "raw_image_crop_top_left": (12, 21),
        "raw_image_size_tag_0x0111": (7728, 5152),
        "raw_image_size_tag_0x0112": (7728, 5152),
        "raw_image_size_tag_0x0113": (7728, 5152),
        "raw_bit_depth": 14,
        "_entry_data": lambda tag: b"same-white-balance" if tag == 0x0131 else None,
    }
    values.update(overrides)
    return SimpleNamespace(**values)


def test_mraw_compatibility_uses_geometry_not_compressed_payload_length() -> None:
    first = _metadata(raw_length=42_550_080)
    second = _metadata(raw_length=32_602_496)

    assert _mraw_frame_compatibility_fingerprint(first) == _mraw_frame_compatibility_fingerprint(second)


def test_mraw_compatibility_still_rejects_geometry_changes() -> None:
    first = _metadata()
    shifted = _metadata(raw_image_crop_top_left=(13, 21))

    assert _mraw_frame_compatibility_fingerprint(first) != _mraw_frame_compatibility_fingerprint(shifted)
