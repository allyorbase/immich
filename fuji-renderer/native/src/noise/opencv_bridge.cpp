// Authored C ABI bridge for the exact OpenCV operation used by the Python
// production renderer. Build this source against the trusted distro OpenCV
// core/imgproc/photo development packages; no Python runtime is involved.

#include <opencv2/core.hpp>
#include <opencv2/core/ocl.hpp>
#include <opencv2/photo.hpp>

#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <exception>
#include <mutex>
#include <stdexcept>
#include <string>

namespace {
std::mutex &opencv_execution_state_mutex() {
  static std::mutex mutex;
  return mutex;
}

// OpenCV's thread-count and OpenCL settings are process-global. Serialize the
// narrow section that changes them and restore both settings on every exit,
// including C++ exceptions raised by the filter. Configuration happens only
// after this object is fully constructed so its destructor can always undo a
// partial configuration.
class ScopedOpenCvExecutionState final {
public:
  ScopedOpenCvExecutionState() : lock_(opencv_execution_state_mutex()) {}

  ScopedOpenCvExecutionState(const ScopedOpenCvExecutionState &) = delete;
  ScopedOpenCvExecutionState &operator=(const ScopedOpenCvExecutionState &) = delete;

  ~ScopedOpenCvExecutionState() noexcept {
    if (has_previous_thread_count_) {
      try {
        cv::setNumThreads(previous_thread_count_);
      } catch (...) {
      }
    }
    if (has_previous_opencl_state_) {
      try {
        cv::ocl::setUseOpenCL(previous_opencl_state_);
      } catch (...) {
      }
    }
  }

  void configure(std::int32_t requested_thread_count) {
    previous_thread_count_ = cv::getNumThreads();
    has_previous_thread_count_ = true;
    previous_opencl_state_ = cv::ocl::useOpenCL();
    has_previous_opencl_state_ = true;

    cv::ocl::setUseOpenCL(false);
    cv::setNumThreads(requested_thread_count);
    const int active_thread_count = cv::getNumThreads();
    if (active_thread_count != requested_thread_count) {
      throw std::runtime_error("OpenCV accepted " + std::to_string(active_thread_count) +
                               " threads, requested " +
                               std::to_string(requested_thread_count));
    }
    if (cv::ocl::useOpenCL()) {
      throw std::runtime_error("OpenCV OpenCL could not be disabled");
    }
  }

private:
  std::unique_lock<std::mutex> lock_;
  int previous_thread_count_ = 1;
  bool previous_opencl_state_ = false;
  bool has_previous_thread_count_ = false;
  bool has_previous_opencl_state_ = false;
};

void copy_error(char *destination, std::size_t capacity, const char *message) noexcept {
  if (destination == nullptr || capacity == 0) {
    return;
  }
  std::snprintf(destination, capacity, "%s", message == nullptr ? "unknown OpenCV error" : message);
}
} // namespace

extern "C" std::uint32_t fuji_opencv_bridge_abi_version() noexcept { return 2; }

extern "C" const char *fuji_opencv_bridge_opencv_version() noexcept { return CV_VERSION; }

extern "C" int fuji_opencv_fast_nl_means_colored_bgr8(
    const std::uint8_t *source, std::int32_t width, std::int32_t height,
    std::ptrdiff_t source_stride, std::uint8_t *destination,
    std::ptrdiff_t destination_stride, float luminance_strength,
    float chroma_strength, std::int32_t template_window,
    std::int32_t search_window, std::int32_t requested_thread_count,
    char *error, std::size_t error_capacity) noexcept {
  try {
    if (source == nullptr || destination == nullptr || width <= 0 || height <= 0 ||
        source_stride < static_cast<std::ptrdiff_t>(width) * 3 ||
        destination_stride < static_cast<std::ptrdiff_t>(width) * 3 ||
        luminance_strength < 0.0F || chroma_strength < 0.0F ||
        template_window <= 0 || search_window <= 0 || requested_thread_count <= 0 ||
        template_window % 2 == 0 || search_window % 2 == 0) {
      copy_error(error, error_capacity, "invalid Fuji OpenCV bridge arguments");
      return 1;
    }
    ScopedOpenCvExecutionState execution_state;
    execution_state.configure(requested_thread_count);
    cv::Mat source_mat(height, width, CV_8UC3, const_cast<std::uint8_t *>(source),
                       static_cast<std::size_t>(source_stride));
    cv::Mat destination_mat(height, width, CV_8UC3, destination,
                            static_cast<std::size_t>(destination_stride));
    cv::fastNlMeansDenoisingColored(source_mat, destination_mat, luminance_strength,
                                    chroma_strength, template_window, search_window);
    return 0;
  } catch (const cv::Exception &exception) {
    copy_error(error, error_capacity, exception.what());
    return 2;
  } catch (const std::exception &exception) {
    copy_error(error, error_capacity, exception.what());
    return 3;
  } catch (...) {
    copy_error(error, error_capacity, "unknown C++ exception");
    return 4;
  }
}
