#!/bin/bash

# Required parameters:
# @raycast.schemaVersion 1
# @raycast.title Voxl Files
# @raycast.mode silent

# Optional parameters:
# @raycast.icon 📁
# @raycast.packageName Voxl
# @raycast.description Start Voxl in file transfer mode: the URL opens only the file browser.

exec "$(dirname "$0")/../voxl-launch.sh" files
