#!/bin/sh
printf 'role=%s nixcfg=%s makeflags=%s args=%s' \
  "$RESOURCE_GATE_ROLE" \
  "${NIX_CONFIG:-unset}" \
  "${MAKEFLAGS:-unset}" \
  "$*"
