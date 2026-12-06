# Tesseract 5.5.5's NEON implementation does not compile with MSVC ARM64 intrinsics;
# its case-sensitive architecture check keeps the generic OCR backend when this is uppercase.
set(CMAKE_SYSTEM_PROCESSOR ARM64 CACHE STRING "" FORCE)

# MSVC defines __aarch64__, which makes Tesseract reference NEON functions even
# though its CMake architecture check intentionally selects the generic backend.
if(MSVC)
  add_compile_options(/U__aarch64__ /U__ARM_NEON)
endif()
