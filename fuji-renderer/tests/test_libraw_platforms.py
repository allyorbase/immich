import pytest

from fuji_renderer.libraw_full_sensor import _supported_libraw_library_sha256


def test_selects_validated_x86_64_and_arm64_libraw_wheels() -> None:
    assert _supported_libraw_library_sha256("x86_64") == (
        "d332fd8868ce6accf6822f680257def580be8ca9d5b149750c2e808a7ceb577a"
    )
    assert _supported_libraw_library_sha256("amd64") == _supported_libraw_library_sha256("x86_64")
    assert _supported_libraw_library_sha256("aarch64") == (
        "ca7a0c73812072ff398cea215b721963a49fa34d184e078975a40f2fd27ee534"
    )
    assert _supported_libraw_library_sha256("arm64") == _supported_libraw_library_sha256("aarch64")


def test_rejects_unvalidated_machine_architecture() -> None:
    with pytest.raises(RuntimeError, match="not been validated.*riscv64"):
        _supported_libraw_library_sha256("riscv64")
