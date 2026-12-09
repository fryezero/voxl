#!/usr/bin/env bash
# Starts, restarts or stops the voxl LaunchAgent (com.tembo.voxl) in one of its modes:
#
#   voxl-launch.sh files    file transfer only (--mode=files): the URL is a file browser
#   voxl-launch.sh full     the full remote desktop
#   voxl-launch.sh stop     stop voxl and keep it stopped
#   voxl-launch.sh status   print whether voxl is running, and in which mode
#
# voxl only runs when launched: its job plist lives in ~/Library/Application Support/Voxl
# rather than ~/Library/LaunchAgents, so launchd does not load it at login, and this
# script loads it on demand (a plist found in LaunchAgents is moved there). The mode is
# written into the plist's ProgramArguments, so `status` can tell the next start's mode.
# voxl still runs under launchd rather than as a child of this script (or Raycast), so
# macOS attributes Screen Recording and Accessibility to Voxl.app and the logs keep
# going to ~/Library/Logs/voxl*.log.
#
# The job uses KeepAlive { SuccessfulExit = false }: launchd restarts voxl after a crash
# but not after it quits on purpose (menu bar Quit, `stop`).
#
# Environment: VOXL_LABEL (default com.tembo.voxl), VOXL_PLIST (the job's plist),
# VOXL_TUNNEL_LABEL (the Cloudflare tunnel's LaunchAgent, default
# com.cloudflare.cloudflared.mac-voxl; started if it is installed but not loaded).
set -euo pipefail

LABEL="${VOXL_LABEL:-com.tembo.voxl}"
TUNNEL_LABEL="${VOXL_TUNNEL_LABEL:-com.cloudflare.cloudflared.mac-voxl}"
PLIST="${VOXL_PLIST:-$HOME/Library/Application Support/Voxl/$LABEL.plist}"
LOGIN_PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
TUNNEL_PLIST="$HOME/Library/LaunchAgents/$TUNNEL_LABEL.plist"
DOMAIN="gui/$(id -u)"
PB=/usr/libexec/PlistBuddy

die() {
	echo "$*" >&2
	exit 1
}

# A plist in LaunchAgents would start voxl at every login: move it out.
if [[ -f "$LOGIN_PLIST" ]]; then
	mkdir -p "$(dirname "$PLIST")"
	mv -f "$LOGIN_PLIST" "$PLIST"
	chmod 600 "$PLIST"
fi

[[ -f "$PLIST" ]] || die "No voxl job plist at $PLIST"

loaded() { launchctl print "$DOMAIN/$1" >/dev/null 2>&1; }

pid_of() {
	launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3; exit }'
}

# The agent's ProgramArguments, one per line.
read_args() {
	local i=0 v
	while v=$("$PB" -c "Print :ProgramArguments:$i" "$PLIST" 2>/dev/null); do
		printf '%s\n' "$v"
		i=$((i + 1))
	done
}

# Read the whole list first: a reader that stops early (grep -q, awk exit) would make
# read_args die of SIGPIPE, which pipefail turns into a failure.
arg_value() { # arg_value --port → its value from ProgramArguments, if any
	local all
	all=$(read_args)
	awk -v k="$1" -F= '$1 == k && !found { sub(/^[^=]*=/, ""); print; found = 1 }' <<<"$all"
}

current_mode() {
	local all
	all=$(read_args)
	if grep -qE '^--mode=(files|file|file-transfer|files-only)$|^--files-only(=true)?$' <<<"$all"; then
		echo files
	else
		echo full
	fi
}

# Rewrites ProgramArguments without any --mode / --files-only flag, then adds
# --mode=files for file transfer mode.
set_mode() {
	local mode=$1 args=() kept=() i=0 a
	while IFS= read -r a; do args+=("$a"); done < <(read_args)
	((${#args[@]})) || die "$PLIST has no ProgramArguments"
	while ((i < ${#args[@]})); do
		a=${args[$i]}
		case "$a" in
		--mode | --files-only | --files_only)
			# `--mode files`: the value is the next argument.
			if ((i + 1 < ${#args[@]})) && [[ ${args[$((i + 1))]} != --* ]]; then
				i=$((i + 1))
			fi
			;;
		--mode=* | --files-only=* | --files_only=*) ;;
		*) kept+=("$a") ;;
		esac
		i=$((i + 1))
	done
	[[ $mode == files ]] && kept+=("--mode=files")
	"$PB" -c "Delete :ProgramArguments" -c "Add :ProgramArguments array" "$PLIST"
	for i in "${!kept[@]}"; do
		"$PB" -c "Add :ProgramArguments:$i string ${kept[$i]}" "$PLIST"
	done
}

# Restart after a crash, not after a deliberate quit.
fix_keepalive() {
	local ka
	ka=$("$PB" -c "Print :KeepAlive" "$PLIST" 2>/dev/null || true)
	if [[ $ka != *"SuccessfulExit = false"* ]]; then
		"$PB" -c "Delete :KeepAlive" "$PLIST" 2>/dev/null || true
		"$PB" -c "Add :KeepAlive dict" -c "Add :KeepAlive:SuccessfulExit bool false" "$PLIST"
	fi
}

stop_voxl() {
	if loaded "$LABEL"; then
		launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
		for _ in $(seq 50); do
			loaded "$LABEL" || break
			sleep 0.1
		done
	fi
	# A voxl started by hand (not by launchd) would hold the port too.
	pkill -f '^/Applications/Voxl.app/Contents/MacOS/voxl' 2>/dev/null || true
}

start_voxl() {
	local mode=$1 port host
	stop_voxl
	fix_keepalive
	set_mode "$mode"
	plutil -lint -s "$PLIST" || die "$PLIST is not a valid plist after editing"
	# Right after a bootout launchd can still be tearing the job down; retry briefly.
	for _ in $(seq 20); do
		launchctl bootstrap "$DOMAIN" "$PLIST" 2>/dev/null && break
		sleep 0.25
	done
	loaded "$LABEL" || die "launchd would not load $PLIST"
	if [[ -f "$TUNNEL_PLIST" ]] && ! loaded "$TUNNEL_LABEL"; then
		launchctl bootstrap "$DOMAIN" "$TUNNEL_PLIST" 2>/dev/null || true
	fi
	port=$(arg_value --port)
	port=${port:-6901}
	for _ in $(seq 100); do
		curl -s -o /dev/null --max-time 1 "http://127.0.0.1:$port/healthz" && break
		sleep 0.1
	done
	curl -s -o /dev/null --max-time 1 "http://127.0.0.1:$port/healthz" ||
		die "voxl did not come up on port $port: see ~/Library/Logs/voxl.err.log"
	host=$(arg_value --allowed-hosts | cut -d, -f1)
	local where="http://127.0.0.1:$port"
	[[ -n $host && $host != "*" && $host != .* ]] && where="https://$host"
	if [[ $mode == files ]]; then
		echo "Voxl Files is running · $where"
	else
		echo "Voxl Full is running · $where"
	fi
}

case "${1:-}" in
files | file) start_voxl files ;;
full | desktop) start_voxl full ;;
stop | quit)
	stop_voxl
	echo "Voxl stopped"
	;;
status)
	if [[ -n "$(pid_of)" ]]; then
		echo "Voxl is running ($(current_mode) mode, pid $(pid_of))"
	else
		echo "Voxl is not running (next start: $(current_mode) mode)"
	fi
	;;
*) die "usage: $(basename "$0") files|full|stop|status" ;;
esac
