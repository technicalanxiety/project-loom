#!/bin/bash
# Run Ollama on a Mac as a system service, so it starts at boot with nobody
# logged in. See "Headless Mac" in ollama/README.md.
#
#   ollama/headless-mac.sh check                        read-only report
#   ollama/headless-mac.sh install --models DIR --dry-run
#   sudo ollama/headless-mac.sh install --models DIR [--kv-cache DIR] [--env OLLAMA_X=Y]...
#   sudo ollama/headless-mac.sh install-metrics [--dry-run]
#   sudo ollama/headless-mac.sh uninstall [--dry-run]
#
# install changes three things, and uninstall reverses them:
#   - adds a LaunchDaemon that runs `ollama serve` as the invoking user
#   - lets external drives mount before login (models may be on one)
#   - no system or disk sleep, restart after a power failure (AC power)
#
# install-metrics adds a second LaunchDaemon, host-metrics.py, which reports CPU,
# memory and GPU load to Loom's Runtime page. It works with or without install,
# and uninstall removes it too.
#
# Ollama keeps listening on 127.0.0.1 only: it has no authentication. Other
# hosts reach it through an SSH tunnel. FileVault, the firewall, login items
# and SSH settings are never changed.

set -euo pipefail

LABEL=local.loom.ollama
METRICS_LABEL=local.loom.host-metrics
METRICS_API=http://127.0.0.1:11435/metrics
STATE_DIR="/Library/Application Support/loom-headless"
STATE=$STATE_DIR/previous-settings
METRICS_SCRIPT=$STATE_DIR/host-metrics.py
AUTOMOUNT=/Library/Preferences/SystemConfiguration/autodiskmount
OLLAMA=/Applications/Ollama.app/Contents/Resources/ollama
API=http://127.0.0.1:11434
POWER_KEYS="sleep disksleep autorestart"

DRY_RUN=false MODELS='' KV_CACHE='' EXTRA_ENV=''

die() { echo "error: $*" >&2; exit 1; }
note() { printf '  %-5s %s\n' "$1" "$2"; }

# Run a command, or only print it with --dry-run.
run() {
  if $DRY_RUN; then printf '  would run:'; printf ' %q' "$@"; echo; else "$@"; fi
}

usage() { sed -n '5,9p' "$0" | sed 's/^# *//'; exit 2; }

api_up() { curl -fsS -m 3 "$API/api/version" >/dev/null 2>&1; }
metrics_up() { curl -fsS -m 5 "$METRICS_API" >/dev/null 2>&1; }
plist_path() { echo "/Library/LaunchDaemons/$1.plist"; }
daemon_loaded() { launchctl print "system/$1" >/dev/null 2>&1; }
automount_value() { defaults read "$AUTOMOUNT" AutomountDisksWithoutUserLogin 2>/dev/null || echo unset; }

# One setting from the AC section of pmset, which differs from battery's.
power_value() {
  pmset -g custom | awk -v k="$1" '/^[A-Z]/ {ac = /^AC/} ac && $1 == k {print $2}'
}

plist() {
  local kv='' home
  home=$(run_as_home)
  [ -z "$KV_CACHE" ] || kv="
    <key>OLLAMA_KV_CACHE_DIR</key><string>$KV_CACHE</string>"
  local extra='' line
  while IFS= read -r line; do
    [ -z "$line" ] || extra="$extra
    <key>${line%%=*}</key><string>${line#*=}</string>"
  done <<<"$EXTRA_ENV"
  # No wait for an external drive: until it mounts, Ollama exits because it
  # can't create a folder in /Volumes, and KeepAlive starts it again (every 10 s).
  cat <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>UserName</key><string>$RUN_AS</string>
  <key>ProgramArguments</key>
  <array>
    <string>$OLLAMA</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>$home</string>
    <key>OLLAMA_HOST</key><string>127.0.0.1:11434</string>
    <key>OLLAMA_MODELS</key><string>$MODELS</string>
    <key>OLLAMA_KEEP_ALIVE</key><string>-1</string>$kv$extra
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$home/.ollama/logs/headless.log</string>
  <key>StandardErrorPath</key><string>$home/.ollama/logs/headless.log</string>
</dict>
</plist>
PLIST_END
}

run_as_home() { dscl . -read "/Users/$RUN_AS" NFSHomeDirectory | awk '{print $2}'; }

metrics_plist() {
  cat <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$METRICS_LABEL</string>
  <key>UserName</key><string>$RUN_AS</string>
  <key>ProgramArguments</key>
  <array>
    <string>$1</string>
    <string>-I</string>
    <string>$METRICS_SCRIPT</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$(run_as_home)/Library/Logs/loom-host-metrics.log</string>
</dict>
</plist>
PLIST_END
}

# Install the plist read from stdin as LaunchDaemon $1 and start it.
install_daemon() {
  local label=$1 path tmp i
  path=$(plist_path "$label")
  tmp=$(mktemp)
  cat >"$tmp"
  plutil -lint -s "$tmp" || die "generated plist is invalid (kept at $tmp)"
  if $DRY_RUN; then
    echo "  would install $path:"; sed 's/^/    /' "$tmp"; rm -f "$tmp"
    return
  fi
  ! daemon_loaded "$label" || launchctl bootout "system/$label"
  install -o root -g wheel -m 644 "$tmp" "$path"; rm -f "$tmp"
  # bootout returns before the old job is fully gone, so bootstrap may need a retry.
  for i in 1 2 3 4 5; do
    launchctl bootstrap system "$path" 2>/dev/null && break
    [ "$i" != 5 ] || die "launchd refused $path; see 'launchctl print system/$label'"
    sleep 2
  done
}

check() {
  echo "Service"
  if daemon_loaded "$LABEL"; then note ok "LaunchDaemon $LABEL is loaded"
  else note no "LaunchDaemon $LABEL is not installed"; fi
  if api_up; then note ok "Ollama answers on $API"; else note no "Ollama does not answer on $API"; fi
  if pgrep -x Ollama >/dev/null; then
    note warn "the Ollama desktop app is running; it and the service want the same port"
  fi
  if metrics_up; then note ok "load reporter answers on $METRICS_API"
  else note no "load reporter does not answer on $METRICS_API (install-metrics)"; fi

  echo "Unattended restart"
  if nc -z -w 2 127.0.0.1 22 2>/dev/null; then note ok "SSH is on"
  else note no "SSH is off: System Settings > General > Sharing > Remote Login"; fi
  if fdesetup isactive >/dev/null; then
    note warn "FileVault is on: after a reboot, unlock with 'ssh <user>@<mac>' and the account password"
    note '' "(planned reboots: 'sudo fdesetup authrestart' skips that once)"
  else note ok "FileVault is off: services start without an unlock"; fi
  if [ "$(automount_value)" = 1 ]; then note ok "external drives mount before login"
  else note no "external drives wait for a login"; fi

  echo "Power (AC)"
  local k want
  for k in $POWER_KEYS; do
    want=0; [ "$k" != autorestart ] || want=1
    if [ "$(power_value "$k")" = "$want" ]; then note ok "$k = $want"
    else note no "$k = $(power_value "$k"), want $want"; fi
  done
}

install_service() {
  [ -n "$MODELS" ] || die "install needs --models DIR (Ollama's current model folder)"
  [ -x "$OLLAMA" ] || die "$OLLAMA not found; install the Ollama app first"
  [ -d "$MODELS/blobs" ] || die "$MODELS has no blobs folder, so it isn't an Ollama model store"
  [ -z "$KV_CACHE" ] || [ -d "$KV_CACHE" ] || die "$KV_CACHE does not exist"
  case "$MODELS$KV_CACHE$RUN_AS$EXTRA_ENV" in *[\<\>\&\"]*) die "paths and settings can't contain < > & or quotes" ;; esac
  # Going headless without SSH would mean losing access to the machine.
  nc -z -w 2 127.0.0.1 22 2>/dev/null ||
    die "SSH is off. Turn on System Settings > General > Sharing > Remote Login first"
  if ! daemon_loaded "$LABEL" && { api_up || pgrep -x Ollama >/dev/null; }; then
    local msg="Ollama is already running. Turn off its launch at login, quit the app, then rerun"
    if $DRY_RUN; then note warn "$msg"; else die "$msg"; fi
  fi

  echo "Saving current settings for uninstall"
  if [ -e "$STATE" ]; then note ok "already saved in $STATE"
  elif $DRY_RUN; then note '' "would write $STATE"
  else
    mkdir -p "$STATE_DIR"
    { echo "automount=$(automount_value)"
      for k in $POWER_KEYS; do echo "$k=$(power_value "$k")"; done; } >"$STATE"
  fi

  echo "Changing settings"
  run defaults write "$AUTOMOUNT" AutomountDisksWithoutUserLogin -bool true
  run pmset -c sleep 0 disksleep 0 autorestart 1

  echo "Installing the service as $RUN_AS"
  plist | install_daemon "$LABEL"
  ! $DRY_RUN || return 0
  local i
  for i in $(seq 1 30); do api_up && break; sleep 1; done
  api_up || die "Ollama did not start within 30 s. Read ~$RUN_AS/.ollama/logs/headless.log.
If it says 'operation not permitted', macOS is blocking the service from an external
drive: add $OLLAMA to
System Settings > Privacy & Security > Full Disk Access, then rerun."
  local count
  count=$(curl -fsS "$API/api/tags" | grep -o '"digest"' | wc -l | tr -d ' ')
  [ "$count" -gt 0 ] || die "Ollama started but lists no models from $MODELS"
  echo "Done: Ollama is running as a service with $count models."
  echo "Now reboot without logging in, unlock over SSH, and run: $0 check"
}

install_metrics() {
  local source python i
  source=$(dirname "$0")/host-metrics.py
  [ -f "$source" ] || die "$source not found; it belongs next to this script"
  # /usr/bin/python3 is only a launcher that looks this path up on every start.
  python=$(xcode-select -p 2>/dev/null || true)/usr/bin/python3
  [ -x "$python" ] || die "Python not found. Install Apple's tools with: xcode-select --install"

  echo "Installing the load reporter as $RUN_AS"
  run mkdir -p "$STATE_DIR"
  run install -o root -g wheel -m 644 "$source" "$METRICS_SCRIPT"
  metrics_plist "$python" | install_daemon "$METRICS_LABEL"
  ! $DRY_RUN || return 0
  for i in 1 2 3 4 5 6 7 8 9 10; do metrics_up && break; sleep 1; done
  metrics_up || die "the reporter did not answer; read ~$RUN_AS/Library/Logs/loom-host-metrics.log"
  echo "Done. Current reading:"
  curl -fsS "$METRICS_API"; echo
}

uninstall_service() {
  echo "Removing the services"
  local label path
  for label in "$LABEL" "$METRICS_LABEL"; do
    path=$(plist_path "$label")
    if daemon_loaded "$label"; then run launchctl bootout "system/$label"; fi
    [ ! -e "$path" ] || run rm "$path"
  done
  [ ! -e "$METRICS_SCRIPT" ] || run rm "$METRICS_SCRIPT"
  if [ ! -e "$STATE" ]; then echo "No saved settings; leaving power and drive settings alone."; return; fi
  echo "Restoring settings"
  local key value
  while IFS='=' read -r key value; do
    case $key in
      automount)
        # `defaults` reads booleans as 1/0 but only writes them as true/false.
        case $value in
          unset) run defaults delete "$AUTOMOUNT" AutomountDisksWithoutUserLogin ;;
          1) run defaults write "$AUTOMOUNT" AutomountDisksWithoutUserLogin -bool true ;;
          0) run defaults write "$AUTOMOUNT" AutomountDisksWithoutUserLogin -bool false ;;
        esac ;;
      *) [ -z "$value" ] || run pmset -c "$key" "$value" ;;
    esac
  done <"$STATE"
  run rm "$STATE"
  echo "Done. Open the Ollama app to go back to running it at login."
}

[ "$(uname -s)" = Darwin ] || die "this script is for macOS"
[ $# -gt 0 ] || usage
command=$1; shift
while [ $# -gt 0 ]; do
  case $1 in
    --dry-run) DRY_RUN=true ;;
    --models) MODELS=${2:?--models needs a folder}; shift ;;
    --kv-cache) KV_CACHE=${2:?--kv-cache needs a folder}; shift ;;
    --env)
      [[ ${2:-} =~ ^OLLAMA_[A-Z_]+=.+$ ]] || die "--env needs OLLAMA_NAME=value"
      case ${2%%=*} in
        OLLAMA_HOST | OLLAMA_MODELS | OLLAMA_KEEP_ALIVE | OLLAMA_KV_CACHE_DIR)
          die "${2%%=*} is already set by this script" ;;
      esac
      EXTRA_ENV="$EXTRA_ENV$2"$'\n'; shift ;;
    *) usage ;;
  esac
  shift
done

# The service runs as the person who called sudo, who owns ~/.ollama.
RUN_AS=${SUDO_USER:-$(id -un)}
case $command in
  check) check; exit ;;
  install | install-metrics | uninstall) ;;
  *) usage ;;
esac
$DRY_RUN || [ "$(id -u)" = 0 ] || die "$command changes system settings: run it with sudo, or add --dry-run"
[ "$RUN_AS" != root ] || die "run this with sudo from your own account, not from a root shell"
case $command in
  install) install_service ;;
  install-metrics) install_metrics ;;
  uninstall) uninstall_service ;;
esac
