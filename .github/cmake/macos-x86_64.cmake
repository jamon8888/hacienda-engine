# Tesseract otherwise detects the ARM64 host when CMake cross-compiles the Intel slice.
set(CMAKE_SYSTEM_PROCESSOR x86_64 CACHE STRING "" FORCE)
set(CMAKE_OSX_ARCHITECTURES x86_64 CACHE STRING "" FORCE)
