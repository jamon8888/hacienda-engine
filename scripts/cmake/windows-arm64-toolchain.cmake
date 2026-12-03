# Tesseract 5.5.5 matches lowercase arm64/aarch64 processor names.
set(CMAKE_SYSTEM_NAME Windows CACHE STRING "Target operating system" FORCE)
set(CMAKE_SYSTEM_PROCESSOR aarch64 CACHE STRING "Target processor" FORCE)
set(CMAKE_SYSTEM_PROCESSOR aarch64)
set(CMAKE_PROJECT_tesseract_INCLUDE "${CMAKE_CURRENT_LIST_DIR}/windows-arm64-tesseract.cmake" CACHE FILEPATH "Tesseract ARM64 processor override" FORCE)
