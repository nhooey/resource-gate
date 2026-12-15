#!/bin/sh
printf 'argv0=%s active=%s args=%s' "$0" "${RESOURCE_GATE_ACTIVE:-unset}" "$*"
