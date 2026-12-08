set(CMAKE_SYSTEM_PROCESSOR arm64 CACHE STRING "" FORCE)

# Do NOT define __ARM_NEON here: MSVC ARM64 does not compile or link Tesseract's
# NEON sources, so enabling it leaves simddetect.cpp referencing symbols no
# library provides (LNK2019). OCR stays correct through the generic backend.
# This belongs in Xberg's xberg-tesseract build script upstream.
