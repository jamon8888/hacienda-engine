# Lowercase is required: tesseract's CMakeLists matches "arm64"
# case-sensitively, and only that branch sets HAVE_NEON TRUE, which adds the NEON
# definition sources (dotproductneon.cpp, functionsneon.cpp,
# intsimdmatrixneon.cpp). Uppercase "ARM64" falls through to the else() branch,
# HAVE_NEON is FALSE, those files are never compiled, yet simddetect.cpp still
# references NEON (it gates on __aarch64__, which MSVC defines regardless of
# CMake) -> unresolved DotProductNEON / intSimdMatrixNEON.
#
# CMAKE_SYSTEM_NAME is set in the toolchain file, so CMake's
# CMakeDetermineSystem takes its cross-compiling branch and leaves
# CMAKE_SYSTEM_PROCESSOR alone; this project include therefore wins.
set(CMAKE_SYSTEM_PROCESSOR arm64 CACHE STRING "" FORCE)

# Tesseract's own hook: when HAVE_NEON is true it applies NEON_COMPILE_FLAGS to
# those three files via set_source_files_properties. It is a cache value here, so
# tesseract's per-file COMPILE_FLAGS carry /D__ARM_NEON and the real NEON bodies
# compile. A plain `add_compile_options` cannot be used from this file: it is
# included at the start of project(), before the compiler is determined, so a
# guard like `if(MSVC)` was empty there.
set(NEON_COMPILE_FLAGS "/D__ARM_NEON" CACHE STRING "Flags for tesseract NEON sources" FORCE)
