#include "opencv_bridge.h"

#include <opencv2/core.hpp>
#include <opencv2/core/ocl.hpp>
#include <opencv2/imgproc.hpp>
#include <opencv2/video/tracking.hpp>

#include <algorithm>
#include <cerrno>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fcntl.h>
#include <limits>
#include <mutex>
#include <stdexcept>
#include <string>
#include <string_view>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

std::mutex &runtime_mutex() {
  static std::mutex mutex;
  return mutex;
}

// OpenCV's thread and OpenCL controls are process-global. Keep deterministic
// HDR operations serial, but restore the prior runtime immediately so the
// later color-NLM stage can retain OpenCV's configured parallelism.
class ScopedSerialRuntime {
public:
  ScopedSerialRuntime()
      : lock_(runtime_mutex()), previous_threads_(cv::getNumThreads()),
        previous_opencl_(cv::ocl::useOpenCL()) {
    try {
      cv::setNumThreads(1);
      cv::ocl::setUseOpenCL(false);
    } catch (...) {
      restore();
      throw;
    }
  }

  ScopedSerialRuntime(const ScopedSerialRuntime &) = delete;
  ScopedSerialRuntime &operator=(const ScopedSerialRuntime &) = delete;

  ~ScopedSerialRuntime() { restore(); }

private:
  void restore() noexcept {
    if (restored_) {
      return;
    }
    try {
      cv::ocl::setUseOpenCL(previous_opencl_);
      cv::setNumThreads(previous_threads_);
    } catch (...) {
      // C ABI calls must never throw from cleanup. A failed OpenCV runtime
      // restore is not recoverable here, but the operation result remains
      // valid and the caller will re-assert the scope on its next call.
    }
    restored_ = true;
  }

  std::unique_lock<std::mutex> lock_;
  int previous_threads_;
  bool previous_opencl_;
  bool restored_{false};
};

void write_message(char *destination, size_t bytes,
                   const std::string &message) noexcept {
  if (destination == nullptr || bytes == 0) {
    return;
  }
  std::snprintf(destination, bytes, "%s", message.c_str());
  destination[bytes - 1] = '\0';
}

int fail(char *error, size_t error_bytes, const std::string &message) noexcept {
  write_message(error, error_bytes, message);
  return -1;
}

size_t checked_samples(uint32_t width, uint32_t height, uint32_t channels) {
  if (width == 0 || height == 0 || (channels != 1 && channels != 3)) {
    throw std::invalid_argument("invalid cache dimensions or channel count");
  }
  const uint64_t samples = static_cast<uint64_t>(width) * height * channels;
  if (samples > std::numeric_limits<size_t>::max()) {
    throw std::overflow_error("cache sample count exceeds size_t");
  }
  return static_cast<size_t>(samples);
}

class MappedFrame {
public:
  MappedFrame(const char *path, uint64_t payload_offset, uint32_t width,
              uint32_t height, uint32_t channels)
      : width_(width), height_(height), channels_(channels) {
    const size_t samples = checked_samples(width, height, channels);
    if (payload_offset >
        std::numeric_limits<uint64_t>::max() - samples * sizeof(float)) {
      throw std::overflow_error("cache byte length overflows");
    }
    const uint64_t expected = payload_offset + samples * sizeof(float);
    fd_ = ::open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd_ < 0) {
      throw std::runtime_error(std::string("cannot open cache: ") +
                               std::strerror(errno));
    }
    struct stat metadata {};
    if (::fstat(fd_, &metadata) != 0 || !S_ISREG(metadata.st_mode) ||
        metadata.st_size < 0 ||
        static_cast<uint64_t>(metadata.st_size) != expected) {
      close_fd();
      throw std::runtime_error("cache is not a regular file of exact length");
    }
    mapping_bytes_ = static_cast<size_t>(expected);
    mapping_ = ::mmap(nullptr, mapping_bytes_, PROT_READ, MAP_PRIVATE, fd_, 0);
    if (mapping_ == MAP_FAILED) {
      mapping_ = nullptr;
      close_fd();
      throw std::runtime_error(std::string("cannot map cache: ") +
                               std::strerror(errno));
    }
    const auto *bytes = static_cast<const unsigned char *>(mapping_);
    values_ = reinterpret_cast<const float *>(bytes + payload_offset);
  }

  MappedFrame(const MappedFrame &) = delete;
  MappedFrame &operator=(const MappedFrame &) = delete;

  ~MappedFrame() {
    if (mapping_ != nullptr) {
      ::munmap(mapping_, mapping_bytes_);
    }
    close_fd();
  }

  cv::Mat matrix() const {
    const int type = channels_ == 1 ? CV_32FC1 : CV_32FC3;
    return cv::Mat(static_cast<int>(height_), static_cast<int>(width_), type,
                   const_cast<float *>(values_));
  }

private:
  void close_fd() noexcept {
    if (fd_ >= 0) {
      ::close(fd_);
      fd_ = -1;
    }
  }

  int fd_{-1};
  void *mapping_{nullptr};
  size_t mapping_bytes_{0};
  const float *values_{nullptr};
  uint32_t width_;
  uint32_t height_;
  uint32_t channels_;
};

cv::Mat gradient_signal(const cv::Mat &values) {
  cv::Mat horizontal;
  cv::Mat vertical;
  cv::Mat magnitude;
  cv::Mat result;
  cv::Sobel(values, horizontal, CV_32F, 1, 0, 3);
  cv::Sobel(values, vertical, CV_32F, 0, 1, 3);
  cv::magnitude(horizontal, vertical, magnitude);
  cv::GaussianBlur(magnitude, result, cv::Size(), 1.0);
  return result;
}

double registration_error(const cv::Mat &reference,
                          const cv::Mat &candidate) {
  const cv::Mat first = gradient_signal(reference);
  const cv::Mat second = gradient_signal(candidate);
  return cv::norm(first, second, cv::NORM_L2) /
         std::sqrt(static_cast<double>(reference.total()));
}

std::string parallel_framework() {
  const std::string information = cv::getBuildInformation();
  constexpr std::string_view marker = "Parallel framework:";
  const size_t marker_position = information.find(marker);
  if (marker_position == std::string::npos) {
    return "unknown";
  }
  const size_t value_start = information.find_first_not_of(
      " \t", marker_position + marker.size());
  const size_t value_end = information.find_first_of("\r\n", value_start);
  return information.substr(value_start, value_end - value_start);
}

void copy_affine(const cv::Mat &source, float destination[6]) {
  if (source.type() != CV_32F || source.rows != 2 || source.cols != 3) {
    throw std::runtime_error("OpenCV returned an invalid affine matrix");
  }
  for (int row = 0; row < 2; ++row) {
    for (int column = 0; column < 3; ++column) {
      destination[row * 3 + column] = source.at<float>(row, column);
    }
  }
}

} // namespace

extern "C" uint32_t fuji_cv_abi_version(void) { return 1; }

extern "C" int fuji_cv_runtime(
    char *version, size_t version_bytes, char *framework,
    size_t framework_bytes, uint32_t *reported_threads,
    uint32_t *opencl_enabled, char *error, size_t error_bytes) {
  try {
    if (version == nullptr || version_bytes == 0 || framework == nullptr ||
        framework_bytes == 0 || reported_threads == nullptr ||
        opencl_enabled == nullptr) {
      throw std::invalid_argument("runtime output pointer is null");
    }
    ScopedSerialRuntime runtime_scope;
    write_message(version, version_bytes, CV_VERSION);
    write_message(framework, framework_bytes, parallel_framework());
    *reported_threads = static_cast<uint32_t>(cv::getNumThreads());
    *opencl_enabled = cv::ocl::useOpenCL() ? 1U : 0U;
    write_message(error, error_bytes, "");
    return 0;
  } catch (const std::exception &exception) {
    return fail(error, error_bytes, exception.what());
  }
}

extern "C" int fuji_cv_resize_area(
    const char *path, uint64_t payload_offset, uint32_t width,
    uint32_t height, uint32_t channels, uint32_t destination_width,
    uint32_t destination_height, float *destination,
    size_t destination_samples, char *error, size_t error_bytes) {
  try {
    if (path == nullptr || destination == nullptr) {
      throw std::invalid_argument("resize input or output pointer is null");
    }
    ScopedSerialRuntime runtime_scope;
    const size_t expected =
        checked_samples(destination_width, destination_height, channels);
    if (destination_samples != expected) {
      throw std::invalid_argument("resize destination length is incorrect");
    }
    MappedFrame frame(path, payload_offset, width, height, channels);
    const int type = channels == 1 ? CV_32FC1 : CV_32FC3;
    cv::Mat output(static_cast<int>(destination_height),
                   static_cast<int>(destination_width), type, destination);
    cv::resize(frame.matrix(), output,
               cv::Size(static_cast<int>(destination_width),
                        static_cast<int>(destination_height)),
               0.0, 0.0, cv::INTER_AREA);
    write_message(error, error_bytes, "");
    return 0;
  } catch (const cv::Exception &exception) {
    return fail(error, error_bytes, exception.what());
  } catch (const std::exception &exception) {
    return fail(error, error_bytes, exception.what());
  }
}

extern "C" int fuji_cv_register_small(
    const float *template_values, const float *moving_values, uint32_t width,
    uint32_t height, FujiCvSmallRegistration *output, char *error,
    size_t error_bytes) {
  try {
    if (template_values == nullptr || moving_values == nullptr ||
        output == nullptr || width == 0 || height == 0) {
      throw std::invalid_argument("registration input or output is invalid");
    }
    ScopedSerialRuntime runtime_scope;
    cv::Mat template_image(static_cast<int>(height), static_cast<int>(width),
                           CV_32F, const_cast<float *>(template_values));
    cv::Mat moving_image(static_cast<int>(height), static_cast<int>(width),
                         CV_32F, const_cast<float *>(moving_values));
    cv::Mat window;
    cv::createHanningWindow(window,
                            cv::Size(static_cast<int>(width),
                                     static_cast<int>(height)),
                            CV_32F);
    double phase_response = 0.0;
    const cv::Point2d phase_shift =
        cv::phaseCorrelate(template_image, moving_image, window,
                           &phase_response);
    const double before = registration_error(template_image, moving_image);
    double selected_error = before;
    cv::Mat selected = (cv::Mat_<float>(2, 3) << 1.0F, 0.0F, 0.0F, 0.0F,
                        1.0F, 0.0F);
    for (const float sign : {1.0F, -1.0F}) {
      cv::Mat affine = (cv::Mat_<float>(2, 3)
                            << 1.0F, 0.0F,
                        sign * static_cast<float>(phase_shift.x), 0.0F, 1.0F,
                        sign * static_cast<float>(phase_shift.y));
      cv::Mat moved;
      cv::warpAffine(moving_image, moved, affine, template_image.size(),
                     cv::INTER_LINEAR, cv::BORDER_REFLECT);
      const double candidate_error = registration_error(template_image, moved);
      if (candidate_error < selected_error) {
        selected_error = candidate_error;
        selected = affine;
      }
    }

    uint32_t method = 0;
    bool inverse_map = false;
    bool ecc_present = false;
    double ecc_correlation = 0.0;
    try {
      cv::Mat ecc_inverse;
      cv::invertAffineTransform(selected, ecc_inverse);
      ecc_correlation = cv::findTransformECC(
          gradient_signal(template_image), gradient_signal(moving_image),
          ecc_inverse, cv::MOTION_AFFINE,
          cv::TermCriteria(cv::TermCriteria::EPS | cv::TermCriteria::COUNT,
                           150, 1.0e-6),
          cv::noArray(), 3);
      ecc_present = true;
      cv::Mat ecc_aligned;
      cv::warpAffine(moving_image, ecc_aligned, ecc_inverse,
                     template_image.size(),
                     cv::INTER_LINEAR | cv::WARP_INVERSE_MAP,
                     cv::BORDER_REFLECT);
      const double ecc_error = registration_error(template_image, ecc_aligned);
      if (ecc_error < selected_error) {
        selected_error = ecc_error;
        selected = ecc_inverse;
        inverse_map = true;
        method = 1;
      }
    } catch (const cv::Exception &) {
      method = 2;
    }

    cv::Mat aligned;
    cv::warpAffine(moving_image, aligned, selected, template_image.size(),
                   cv::INTER_LINEAR |
                       (inverse_map ? cv::WARP_INVERSE_MAP : 0),
                   cv::BORDER_REFLECT);
    std::memset(output, 0, sizeof(*output));
    output->method = method;
    output->inverse_map = inverse_map ? 1U : 0U;
    output->ecc_present = ecc_present ? 1U : 0U;
    output->phase_shift_x = phase_shift.x;
    output->phase_shift_y = phase_shift.y;
    output->phase_response = phase_response;
    copy_affine(selected, output->selected_warp);
    output->ecc_correlation = ecc_correlation;
    output->gradient_rmse_before = before;
    output->gradient_rmse_after =
        registration_error(template_image, aligned);
    write_message(error, error_bytes, "");
    return 0;
  } catch (const cv::Exception &exception) {
    return fail(error, error_bytes, exception.what());
  } catch (const std::exception &exception) {
    return fail(error, error_bytes, exception.what());
  }
}

extern "C" int fuji_cv_warp_rows(
    const char *path, uint64_t payload_offset, uint32_t width,
    uint32_t height, uint32_t channels, const float affine[6],
    uint32_t inverse_map, uint32_t border, uint32_t first_row,
    uint32_t row_count, float *destination, size_t destination_samples,
    char *error, size_t error_bytes) {
  try {
    if (path == nullptr || affine == nullptr || destination == nullptr ||
        row_count == 0 || first_row >= height || row_count > height - first_row ||
        inverse_map > 1 || border > 1) {
      throw std::invalid_argument("warp input, mode, or row range is invalid");
    }
    ScopedSerialRuntime runtime_scope;
    const size_t expected = checked_samples(width, row_count, channels);
    if (destination_samples != expected) {
      throw std::invalid_argument("warp destination length is incorrect");
    }
    MappedFrame frame(path, payload_offset, width, height, channels);
    cv::Mat local_affine =
        (cv::Mat_<float>(2, 3) << affine[0], affine[1], affine[2], affine[3],
         affine[4], affine[5]);
    if (inverse_map != 0) {
      local_affine.at<float>(0, 2) +=
          local_affine.at<float>(0, 1) * static_cast<float>(first_row);
      local_affine.at<float>(1, 2) +=
          local_affine.at<float>(1, 1) * static_cast<float>(first_row);
    } else {
      local_affine.at<float>(1, 2) -= static_cast<float>(first_row);
    }
    const int type = channels == 1 ? CV_32FC1 : CV_32FC3;
    cv::Mat output(static_cast<int>(row_count), static_cast<int>(width), type,
                   destination);
    cv::warpAffine(
        frame.matrix(), output, local_affine,
        cv::Size(static_cast<int>(width), static_cast<int>(row_count)),
        cv::INTER_LINEAR | (inverse_map != 0 ? cv::WARP_INVERSE_MAP : 0),
        border == 0 ? cv::BORDER_REFLECT : cv::BORDER_CONSTANT, cv::Scalar());
    write_message(error, error_bytes, "");
    return 0;
  } catch (const cv::Exception &exception) {
    return fail(error, error_bytes, exception.what());
  } catch (const std::exception &exception) {
    return fail(error, error_bytes, exception.what());
  }
}
