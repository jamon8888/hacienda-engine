# Intel slice of the macOS universal build, which runs on an Apple Silicon runner.
#
# CMAKE_SYSTEM_NAME must be set here: without it CMakeDetermineSystem takes the
# "not crosscompiling" branch and overwrites CMAKE_SYSTEM_PROCESSOR with the
# HOST's arm64, so Tesseract's arch check would select its NEON branch for an
# x86_64 compile (HAVE_NEON TRUE, clang does not define __ARM_NEON, bodies
# compile empty) -> "Undefined symbols for architecture x86_64:
# tesseract::DotProductNEON / IntSimdMatrix::intSimdMatrixNEON".
#
# With CMAKE_SYSTEM_NAME set, CMake leaves CMAKE_SYSTEM_PROCESSOR alone and the
# declared x86_64 takes Tesseract's x86 branch instead: HAVE_NEON is FALSE, the
# NEON sources are not added, and no NEON symbol is referenced. An x86 build was
# verified to produce zero NEON references from simddetect.cpp.
set(CMAKE_SYSTEM_NAME Darwin)
set(CMAKE_SYSTEM_PROCESSOR x86_64 CACHE STRING "" FORCE)

# Kept: baseapi.cpp uses std::filesystem::recursive_directory_iterator, whose
# members are marked introduced-in macOS 10.15, so Tesseract does not compile
# below that.
set(CMAKE_OSX_DEPLOYMENT_TARGET "10.15" CACHE STRING "Minimum macOS version" FORCE)
