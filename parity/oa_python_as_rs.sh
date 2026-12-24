#!/usr/bin/env bash
# Stands in for the onion-accelerator binary with the reference CLI, so that oa_parity.sh's
# cases can be checked against themselves before the port's binary exists:
#
#   OA_RS=parity/oa_python_as_rs.sh parity/oa_parity.sh crawl
#
# Every case must then pass with both sides being the reference. Run from the caller's
# directory: the reference is found from this script's place in the tree.
exec python3 "$(cd "$(dirname "$0")/../.." && pwd)/OnionAccelerator.py" "$@"
