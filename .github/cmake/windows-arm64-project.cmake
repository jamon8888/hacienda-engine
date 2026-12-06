# Tesseract 5.5.5's NEON implementation does not compile with MSVC ARM64 intrinsics;
# its case-sensitive architecture check keeps the generic OCR backend when this is uppercase.
set(CMAKE_SYSTEM_PROCESSOR ARM64 CACHE STRING "" FORCE)
