import unittest

import numpy as np

from fuji_luts.dcp import _hsv_to_rgb


class HSVConversionTests(unittest.TestCase):
    def test_negative_epsilon_hue_wraps_to_red_sector(self):
        # np.mod rounds this tiny negative input to exactly 6.0. It must wrap
        # to sector zero rather than leaving an np.empty output pixel unwritten.
        hue = np.array([-np.finfo(np.float64).eps] * 4096)
        saturation = np.full_like(hue, 0.5)
        value = np.ones_like(hue)

        result = _hsv_to_rgb(hue, saturation, value, np)

        expected = np.tile([1.0, 0.5, 0.5], (len(hue), 1))
        np.testing.assert_array_equal(result, expected)


if __name__ == "__main__":
    unittest.main()
