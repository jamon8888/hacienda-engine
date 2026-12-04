# Tesseract 5.5.5's case-sensitive matcher doesn't recognize MSVC's ARM64.
# That leaves HAVE_NEON off because MSVC ARM64 lacks the NEON macros Tesseract requires.
set(CMAKE_SYSTEM_PROCESSOR ARM64)
message(STATUS "Tesseract ARM64 uses scalar SIMD fallback: ${CMAKE_SYSTEM_PROCESSOR}")
set(FAST_FLOAT OFF CACHE BOOL "Avoid unresolved ARM64 SIMD dispatch under MSVC" FORCE)
