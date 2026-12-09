#!/bin/bash

# Required parameters:
# @raycast.schemaVersion 1
# @raycast.title Voxl Full
# @raycast.mode silent

# Optional parameters:
# @raycast.icon 🖥️
# @raycast.packageName Voxl
# @raycast.description Start Voxl as the full remote desktop (screen, input, audio and files).

exec "$(dirname "$0")/../voxl-launch.sh" full
