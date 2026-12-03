# CMake's MSVC platform setup restores the target name as ARM64 during project().
set(CMAKE_SYSTEM_PROCESSOR aarch64)
message(STATUS "Tesseract ARM64 processor override: ${CMAKE_SYSTEM_PROCESSOR}")
