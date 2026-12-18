#!/bin/sh
if [ "$1" = "-b" ]; then
  exit 70
fi
if [ "$1" = "-c" ] && [ "$2" = "utility" ]; then
  shift 2
  exec "$@"
fi
exit 70
