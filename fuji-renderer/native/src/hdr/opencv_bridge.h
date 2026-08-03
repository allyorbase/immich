#ifndef FUJI_OPENCV_BRIDGE_H
#define FUJI_OPENCV_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct FujiCvSmallRegistration {
  uint32_t method;
  uint32_t inverse_map;
  uint32_t ecc_present;
  uint32_t reserved;
  double phase_shift_x;
  double phase_shift_y;
  double phase_response;
  float selected_warp[6];
  double ecc_correlation;
  double gradient_rmse_before;
  double gradient_rmse_after;
} FujiCvSmallRegistration;

uint32_t fuji_cv_abi_version(void);

int fuji_cv_runtime(char *version, size_t version_bytes,
                    char *parallel_framework, size_t framework_bytes,
                    uint32_t *reported_threads, uint32_t *opencl_enabled,
                    char *error, size_t error_bytes);

int fuji_cv_resize_area(const char *path, uint64_t payload_offset,
                        uint32_t width, uint32_t height, uint32_t channels,
                        uint32_t destination_width,
                        uint32_t destination_height, float *destination,
                        size_t destination_samples, char *error,
                        size_t error_bytes);

int fuji_cv_register_small(const float *template_values,
                           const float *moving_values, uint32_t width,
                           uint32_t height, FujiCvSmallRegistration *output,
                           char *error, size_t error_bytes);

// border: 0 = BORDER_REFLECT, 1 = BORDER_CONSTANT zero.
int fuji_cv_warp_rows(const char *path, uint64_t payload_offset,
                      uint32_t width, uint32_t height, uint32_t channels,
                      const float affine[6], uint32_t inverse_map,
                      uint32_t border, uint32_t first_row,
                      uint32_t row_count, float *destination,
                      size_t destination_samples, char *error,
                      size_t error_bytes);

#ifdef __cplusplus
}
#endif

#endif
