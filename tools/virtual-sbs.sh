#!/usr/bin/env bash
# Zero-root virtual Full-SBS display and FLAT3D_DRM_DIR helper (#568).
# Usage:
#   tools/virtual-sbs.sh start [--res 3840x1080] [--hz 60] [--backend kwin|gamescope] [--primary]
#   eval "$(tools/virtual-sbs.sh env)"
#   tools/virtual-sbs.sh status [--json]
#   tools/virtual-sbs.sh capture /tmp/frame.png
#   tools/virtual-sbs.sh run [--backend gamescope|kwin] [--res 3840x1080] [--hz 60] -- <cmd...>
#   tools/virtual-sbs.sh stop
set -euo pipefail
dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$dir/virtual_sbs.py" "$@"
