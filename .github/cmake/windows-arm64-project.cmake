# Tesseract 5.5.5's NEON implementation does not compile with MSVC ARM64 intrinsics;
# its case-sensitive architecture check keeps the generic OCR backend when this is uppercase.
set(CMAKE_SYSTEM_PROCESSOR ARM64 CACHE STRING "" FORCE)

# Tesseract's project-scoped CMake include keeps these flags out of Leptonica
# and other dependencies while avoiding NEON references in simddetect.cpp.
set(CMAKE_CXX_FLAGS "${CMAKE_CXX_FLAGS} /U__aarch64__ /U__ARM_NEON")
