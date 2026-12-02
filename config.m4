dnl Configuration for Rust-based PHP extension via ext-php-rs.
dnl Allows phpize to recognize this extension during source compilation (PIE fallback).

PHP_ARG_ENABLE([hacienda],
  [whether to enable the hacienda extension],
  [AS_HELP_STRING([--enable-hacienda],
    [Enable hacienda extension support])],
  [yes])

if test "$PHP_HACIENDA_ENABLED" = "yes"; then
  dnl Register the extension directory so phpize creates modules/ and sets up build rules.
  PHP_NEW_EXTENSION(hacienda, [], $ext_shared)

  dnl Invoke cargo build to compile the Rust FFI library and copy it to modules/.
  AC_CONFIG_COMMANDS([cargo-build], [
    if test -f "crates/hacienda-php/Cargo.toml"; then
      (cd crates/hacienda-php && cargo build --release) || exit 1

      dnl Detect output filename based on platform
      if test -f "crates/hacienda-php/target/release/libhacienda_php.dylib"; then
        cargo_lib="crates/hacienda-php/target/release/libhacienda_php.dylib"
      elif test -f "crates/hacienda-php/target/release/libhacienda_php.so"; then
        cargo_lib="crates/hacienda-php/target/release/libhacienda_php.so"
      else
        echo "ERROR: cargo build succeeded but .so/.dylib not found in crates/hacienda-php/target/release" >&2
        exit 1
      fi

      mkdir -p modules
      cp "$cargo_lib" "modules/hacienda.so" || exit 1
    else
      echo "ERROR: crates/hacienda-php/Cargo.toml not found" >&2
      exit 1
    fi
  ], [])
fi
