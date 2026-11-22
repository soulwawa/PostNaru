#!/bin/sh
exec python3 "$(dirname "$0")/prepare-imap-test.py" "$@"
