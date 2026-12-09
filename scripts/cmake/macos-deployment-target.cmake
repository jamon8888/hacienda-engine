# Tesseract's baseapi.cpp uses std::filesystem::recursive_directory_iterator,
# whose members are marked introduced-in macOS 10.15. Lower than 10.15 the
# vendored Tesseract sources no longer compile, so this must stay at 10.15.
set(CMAKE_OSX_DEPLOYMENT_TARGET "10.15" CACHE STRING "Minimum macOS version" FORCE)
