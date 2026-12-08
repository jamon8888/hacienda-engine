# Leave CMAKE_SYSTEM_PROCESSOR at the toolchain's `ARM64` spelling. Tesseract's
# CMakeLists matches "arm64" case-sensitively, and only that lowercase spelling
# takes its `set(HAVE_NEON TRUE)` branch: simddetect.cpp is then compiled from
# HAVE_NEON while dotproductneon.cpp stays out (it needs __ARM_NEON), which is
# the LNK2019 for DotProductNEON seen on MSVC ARM64. Keeping `ARM64` falls
# through to Tesseract's else() branch (HAVE_NEON FALSE), giving the generic
# dot product and a consistent pair of guards.
