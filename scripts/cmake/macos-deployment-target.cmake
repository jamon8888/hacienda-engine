set(CMAKE_OSX_DEPLOYMENT_TARGET "10.15" CACHE STRING "Minimum macOS version" FORCE)

# Rust cross-compiles must use the requested macOS slice, not the build host.
if("$ENV{HACIENDA_CMAKE_TARGET_ARCH}" STREQUAL "arm64" OR "$ENV{HACIENDA_CMAKE_TARGET_ARCH}" STREQUAL "aarch64")
  set(CMAKE_SYSTEM_PROCESSOR "arm64" CACHE STRING "Target processor" FORCE)
elseif("$ENV{HACIENDA_CMAKE_TARGET_ARCH}" STREQUAL "x86_64")
  set(CMAKE_SYSTEM_PROCESSOR "x86_64" CACHE STRING "Target processor" FORCE)
elseif(CMAKE_OSX_ARCHITECTURES STREQUAL "arm64")
  set(CMAKE_SYSTEM_PROCESSOR "arm64" CACHE STRING "Target processor" FORCE)
elseif(CMAKE_OSX_ARCHITECTURES STREQUAL "x86_64")
  set(CMAKE_SYSTEM_PROCESSOR "x86_64" CACHE STRING "Target processor" FORCE)
elseif("$ENV{CARGO_CFG_TARGET_ARCH}" STREQUAL "aarch64")
  set(CMAKE_SYSTEM_PROCESSOR "arm64" CACHE STRING "Target processor" FORCE)
elseif("$ENV{CARGO_CFG_TARGET_ARCH}" STREQUAL "x86_64")
  set(CMAKE_SYSTEM_PROCESSOR "x86_64" CACHE STRING "Target processor" FORCE)
endif()

# The Intel runner cross-compiles the universal ARM64 slice. Tesseract's SIMD
# probe mixes target compiler macros with host architecture detection there.
if(
  "$ENV{HACIENDA_CMAKE_TARGET_ARCH}" STREQUAL "arm64"
  AND CMAKE_HOST_SYSTEM_PROCESSOR MATCHES "x86_64|AMD64|amd64"
)
  set(
    FAST_FLOAT OFF CACHE BOOL
    "Avoid unresolved ARM64 SIMD dispatch in cross-builds" FORCE
  )
endif()
