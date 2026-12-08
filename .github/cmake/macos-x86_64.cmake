# Tesseract otherwise detects the ARM64 host when CMake cross-compiles the Intel slice.
# CMake only preserves a toolchain's processor when the target system is set; without
# CMAKE_SYSTEM_NAME it resets CMAKE_SYSTEM_PROCESSOR to the host processor (arm64 here).
set(CMAKE_SYSTEM_NAME Darwin)
set(CMAKE_SYSTEM_PROCESSOR x86_64 CACHE STRING "" FORCE)
set(CMAKE_OSX_ARCHITECTURES x86_64 CACHE STRING "" FORCE)
