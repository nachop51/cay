#!/bin/bash
set -e
cargo build --release 2>&1 | grep -E "^error|warning: unused|Finished|Compiling notch"
pkill -x cay || true
sleep 0.3
/home/nachop/dev/cay/target/release/cay &
disown
