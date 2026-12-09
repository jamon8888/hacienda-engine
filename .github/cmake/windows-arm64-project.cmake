# Force the lowercase spelling: tesseract's CMakeLists matches "arm64"
# case-sensitively, and only that branch sets HAVE_NEON TRUE, which is what adds
# the NEON definition sources (dotproductneon.cpp, functionsneon.cpp,
# intsimdmatrixneon.cpp) to the build. Uppercase "ARM64" falls through to the
# else() branch, HAVE_NEON is FALSE, those files are never compiled, yet
# simddetect.cpp still references NEON (it gates on __aarch64__, which MSVC
# defines regardless of CMake) -> unresolved DotProductNEON/intSimdMatrixNEON.
set(CMAKE_SYSTEM_PROCESSOR arm64 CACHE STRING "" FORCE)

# Those sources gate their bodies on __ARM_NEON, which MSVC never defines. MSVC
# ARM64 does ship <arm_neon.h>, so supplying the macro lets the real NEON
# implementation compile instead of leaking an empty translation unit.
if(MSVC)
  add_compile_options(/D__ARM_NEON)
endif()
