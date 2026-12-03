set(CMAKE_OSX_DEPLOYMENT_TARGET "10.15" CACHE STRING "Minimum macOS version" FORCE)

# Rust cross-compiles must not let CMake infer the processor from its host.
if("$ENV{CARGO_CFG_TARGET_ARCH}" STREQUAL "aarch64")
  set(CMAKE_SYSTEM_PROCESSOR "arm64" CACHE STRING "Target processor" FORCE)
elseif("$ENV{CARGO_CFG_TARGET_ARCH}" STREQUAL "x86_64")
  set(CMAKE_SYSTEM_PROCESSOR "x86_64" CACHE STRING "Target processor" FORCE)
endif()
