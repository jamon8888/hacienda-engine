# Intel slice of the macOS universal build. This runs on an Apple Silicon runner,
# so CMake's default CMAKE_SYSTEM_PROCESSOR is the host's "arm64". Tesseract's
# CMakeLists matches "arm64" case-sensitively and then sets HAVE_NEON TRUE, which
# adds its NEON sources — but they are being compiled for x86_64, where clang
# never defines __ARM_NEON, so each NEON file becomes an empty translation unit.
# simddetect.cpp still references those symbols (HAVE_NEON comes from
# config_auto.h), giving "Undefined symbols for architecture x86_64:
# tesseract::DotProductNEON / IntSimdMatrix::intSimdMatrixNEON".
#
# Declaring the real target processor takes Tesseract's x86 branch instead:
# HAVE_NEON is FALSE, the NEON sources are not added, and no NEON symbol is
# referenced. An x86 build was verified to produce zero NEON references.
set(CMAKE_SYSTEM_PROCESSOR x86_64 CACHE STRING "" FORCE)

# Kept: baseapi.cpp uses std::filesystem::recursive_directory_iterator, whose
# members are marked introduced-in macOS 10.15, so Tesseract does not compile
# below that.
set(CMAKE_OSX_DEPLOYMENT_TARGET "10.15" CACHE STRING "Minimum macOS version" FORCE)
