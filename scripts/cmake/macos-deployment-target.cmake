# Must match the Rust/Tauri macOS link minimum. The x86_64 slice links with
# -mmacosx-version-min=10.13.0, and the arm64 slice with the Rust default.
# A CMake target higher than that builds native objects the linker then drops
# from the archive, which surfaces as "Undefined symbols for architecture".
set(CMAKE_OSX_DEPLOYMENT_TARGET "10.13" CACHE STRING "Minimum macOS version" FORCE)
