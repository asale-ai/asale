#!/bin/sh
set -e
# Installing a package grants no consent to future unattended updates.
unit=/etc/systemd/system/asale-update.service
if [ "$1" = configure ] && [ -f "$unit" ] && ! grep -q -- '--signed-updates' "$unit"; then
    systemctl disable --now asale-update.timer 2>/dev/null || true
fi
exit 0
