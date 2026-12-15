#!/bin/sh
set -eu

test -L "$SHIM_DIR/bin/example-build"
test -L "$SHIM_DIR/bin/example-check"
test "$(readlink "$SHIM_DIR/bin/example-build")" = "$RESOURCE_GATE_BIN"
test "$(readlink "$SHIM_DIR/bin/example-check")" = "$RESOURCE_GATE_BIN"

real_bin="$TMPDIR/real-bin"
mkdir -p "$real_bin"
cp "$EXAMPLE_BUILD_FIXTURE" "$real_bin/example-build"
chmod +x "$real_bin/example-build"

result="$(RESOURCE_GATE_ACTIVE=1 PATH="$SHIM_DIR/bin:$real_bin:$PATH" example-build --version)"
test "$result" = "argv0=$real_bin/example-build args=--version"
touch "$out"
