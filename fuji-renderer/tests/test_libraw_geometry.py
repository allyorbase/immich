from fuji_renderer.libraw_full_sensor import (
    LIBRAW_CAMERA_COLOR,
    LIBRAW_PROPHOTO,
    LIBRAW_XTRANS_FILTERS,
    LibRawDataPrefix,
    _table_tuple,
    apply_full_sensor_geometry,
    libraw_output_color_for_camera,
    shift_xtrans_for_origin,
)


XTRANS = (
    (1, 1, 0, 1, 1, 2),
    (1, 1, 2, 1, 1, 0),
    (2, 0, 1, 0, 2, 1),
    (1, 1, 2, 1, 1, 0),
    (1, 1, 0, 1, 1, 2),
    (0, 2, 1, 2, 0, 1),
)


def test_active_geometry_shifts_only_origin_relative_xtrans() -> None:
    data = LibRawDataPrefix()
    data.sizes.raw_width = 7872
    data.sizes.raw_height = 5196
    data.sizes.left_margin = 60
    data.sizes.top_margin = 6
    data.sizes.width = 7752
    data.sizes.height = 5184
    data.idata.filters = LIBRAW_XTRANS_FILTERS
    data.idata.colors = 3
    for row in range(6):
        for column in range(6):
            data.idata.xtrans[row][column] = XTRANS[row][column]
            data.idata.xtrans_abs[row][column] = XTRANS[row][column]

    report = apply_full_sensor_geometry(
        data,
        target_origin=(12, 21),
        target_size=(7728, 5152),
    )

    assert report["xtrans_phase_shift"] == [0, 3]
    assert _table_tuple(data.idata.xtrans) == shift_xtrans_for_origin(
        XTRANS,
        (60, 6),
        (12, 21),
    )
    assert _table_tuple(data.idata.xtrans_abs) == XTRANS


def test_output_color_contract_is_camera_specific() -> None:
    assert libraw_output_color_for_camera("X100VI") == LIBRAW_CAMERA_COLOR
    assert libraw_output_color_for_camera("X-T5") == LIBRAW_PROPHOTO
