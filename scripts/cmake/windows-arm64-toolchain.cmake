# Keep Tesseract's case-sensitive matcher off NEON: MSVC ARM64 does not define
# the ARM_NEON macros its bundled NEON translation units require.
set(CMAKE_SYSTEM_NAME Windows CACHE STRING "Target operating system" FORCE)
set(CMAKE_SYSTEM_PROCESSOR ARM64 CACHE STRING "Target processor" FORCE)
set(CMAKE_SYSTEM_PROCESSOR ARM64)
set(CMAKE_PROJECT_tesseract_INCLUDE "${CMAKE_CURRENT_LIST_DIR}/windows-arm64-tesseract.cmake" CACHE FILEPATH "Tesseract ARM64 processor override" FORCE)
