#!/bin/sh
printf 'role=%s active=%s threads=%s jobs=%s makeflags=%s args=%s' \
  "$RESOURCE_GATE_ROLE" \
  "$RESOURCE_GATE_ACTIVE" \
  "${RUST_TEST_THREADS:-unset}" \
  "${CARGO_BUILD_JOBS:-unset}" \
  "${MAKEFLAGS:-unset}" \
  "$*"
