#!/bin/bash

# Required parameters:
# @raycast.schemaVersion 1
# @raycast.title Voxl Stop
# @raycast.mode silent

# Optional parameters:
# @raycast.icon ⏹️
# @raycast.packageName Voxl
# @raycast.description Stop Voxl completely (it stays stopped until you launch it again).

exec "$(dirname "$0")/../voxl-launch.sh" stop
