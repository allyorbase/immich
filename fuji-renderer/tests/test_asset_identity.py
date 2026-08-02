import hashlib
from pathlib import Path

from PIL import Image

from fuji_renderer.engine import _bind_full_size_jpeg_to_asset


REVISION = "a" * 64
FIRST_ASSET = "01234567-89ab-4cde-8fab-0123456789ab"
SECOND_ASSET = "11234567-89ab-4cde-8fab-0123456789ab"


def _make_jpeg(path: Path) -> None:
    Image.new("RGB", (4, 3), (255, 128, 0)).save(path, format="JPEG")


def test_full_size_identity_changes_bytes_without_changing_pixels(tmp_path: Path) -> None:
    first = tmp_path / "first.jpeg"
    second = tmp_path / "second.jpeg"
    _make_jpeg(first)
    _make_jpeg(second)

    first_final = tmp_path / f"{FIRST_ASSET}_fullsize_fuji_{REVISION}_edited.jpeg"
    second_final = tmp_path / f"{SECOND_ASSET}_fullsize_fuji_{REVISION}_edited.jpeg"
    _bind_full_size_jpeg_to_asset(first, first_final)
    _bind_full_size_jpeg_to_asset(second, second_final)

    assert f"Immich-Fuji-Edit-ID={FIRST_ASSET}".encode() in first.read_bytes()
    assert f"Immich-Fuji-Edit-ID={SECOND_ASSET}".encode() in second.read_bytes()
    assert hashlib.sha1(first.read_bytes()).digest() != hashlib.sha1(second.read_bytes()).digest()

    with Image.open(first) as first_image, Image.open(second) as second_image:
        assert first_image.convert("RGB").tobytes() == second_image.convert("RGB").tobytes()
