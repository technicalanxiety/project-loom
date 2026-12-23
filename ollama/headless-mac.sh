#!/bin/bash
# Run Ollama on a Mac as a system service, so it starts at boot with nobody
# logged in. See "Headless Mac" in ollama/README.md.
#
#   ollama/headless-mac.sh check                        read-only report
#   ollama/headless-mac.sh install --models DIR --dry-run
#   sudo ollama/headless-mac.sh install --models DIR [--kv-cache DIR]
#   sudo ollama/headless-mac.sh uninstall [--dry-run]
#
# install changes three things, and uninstall reverses them:
#   - adds a LaunchDaemon that runs `ollama serve` as the invoking user
#   - lets external drives mount before login (models may be on one)
#   - no system or disk sleep, restart after a power failure (AC power)
#
# Ollama keeps listening on 127.0.0.1 only: it has no authentication. Other
# hosts reach it through an SSH tunnel. FileVault, the firewall, login items
# and SSH settings are never changed.

set -euo pipefail

LABEL=local.loom.ollama
PLIST=/Library/LaunchDaemons/$LABEL.plist
STATE_DIR="/Library/Application Support/loom-headless"
STATE=$STATE_DIR/previous-settings
AUTOMOUNT=/Library/Preferences/SystemConfiguration/autodiskmount
OLLAMA=/Applications/Ollama.app/Contents/Resources/ollama
API=http://127.0.0.1:11434
POWER_KEYS="sleep disksleep autorestart"

DRY_RUN=false MODELS='' KV_CACHE=''

die() { echo "error: $*" >&2; exit 1; }
note() { printf '  %-5s %s\n' "$1" "$2"; }

# Run a command, or only print it with --dry-run.
run() {
  if $DRY_RUN; then printf '  would run:'; printf ' %q' "$@"; echo; else "$@"; fi
}

usage() { sed -n '5,8p' "$0" | sed 's/^# *//'; exit 2; }

api_up() { curl -fsS -m 3 "$API/api/version" >/dev/null 2>&1; }
daemon_loaded() { launchctl print "system/$LABEL" >/dev/null 2>&1; }
automount_value() { defaults read "$AUTOMOUNT" AutomountDisksWithoutUserLogin 2>/dev/null || echo unset; }

# One setting from the AC section of pmset, which differs from battery's.
power_value() {
  pmset -g custom | awk -v k="$1" '/^[A-Z]/ {ac = /^AC/} ac && $1 == k {print $2}'
}

plist() {
  local kv='' home
  home=$(dscl . -read "/Users/$RUN_AS" NFSHomeDirectory | awk '{print $2}')
  [ -z "$KV_CACHE" ] || kv="
    <key>OLLAMA_KV_CACHE_DIR</key><string>$KV_CACHE</string>"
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
    <key>OLLAMA_KEEP_ALIVE</key><string>-1</string>$kv
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$home/.ollama/logs/headless.log</string>
  <key>StandardErrorPath</key><string>$home/.ollama/logs/headless.log</string>
</dict>
</plist>
PLIST_END
}

check() {
  echo "Service"
  if daemon_loaded; then note ok "LaunchDaemon $LABEL is loaded"
  else note no "LaunchDaemon $LABEL is not installed"; fi
  if api_up; then note ok "Ollama answers on $API"; else note no "Ollama does not answer on $API"; fi
  if pgrep -x Ollama >/dev/null; then
    note warn "the Ollama desktop app is running; it and the service want the same port"
  fi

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
  case "$MODELS$KV_CACHE$RUN_AS" in *[\<\>\&\"]*) die "paths can't contain < > & or quotes" ;; esac
  # Going headless without SSH would mean losing access to the machine.
  nc -z -w 2 127.0.0.1 22 2>/dev/null ||
    die "SSH is off. Turn on System Settings > General > Sharing > Remote Login first"
  if ! daemon_loaded && { api_up || pgrep -x Ollama >/dev/null; }; then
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
  local tmp; tmp=$(mktemp)
  plist >"$tmp"
  plutil -lint -s "$tmp" || die "generated plist is invalid (kept at $tmp)"
  if $DRY_RUN; then
    echo "  would install $PLIST:"; sed 's/^/    /' "$tmp"; rm -f "$tmp"
    return
  fi
  ! daemon_loaded || launchctl bootout "system/$LABEL"
  install -o root -g wheel -m 644 "$tmp" "$PLIST"; rm -f "$tmp"
  # bootout returns before the old job is fully gone, so bootstrap may need a retry.
  local i
  for i in 1 2 3 4 5; do
    launchctl bootstrap system "$PLIST" 2>/dev/null && break
    [ "$i" != 5 ] || die "launchd refused $PLIST; see 'launchctl print system/$LABEL'"
    sleep 2
  done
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

uninstall_service() {
  echo "Removing the service"
  if daemon_loaded; then run launchctl bootout "system/$LABEL"; fi
  [ ! -e "$PLIST" ] || run rm "$PLIST"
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
    *) usage ;;
  esac
  shift
done

# The service runs as the person who called sudo, who owns ~/.ollama.
RUN_AS=${SUDO_USER:-$(id -un)}
case $command in
  check) check; exit ;;
  install | uninstall) ;;
  *) usage ;;
esac
$DRY_RUN || [ "$(id -u)" = 0 ] || die "$command changes system settings: run it with sudo, or add --dry-run"
[ "$RUN_AS" != root ] || die "run this with sudo from your own account, not from a root shell"
if [ "$command" = install ]; then install_service; else uninstall_service; fi
