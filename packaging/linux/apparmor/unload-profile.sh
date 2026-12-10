#!/bin/sh
# Unload Agora's AppArmor profile when its Linux package is removed.
#
# The profile is read from /etc/apparmor.d/agora, which is why the packages name this script as both
# their pre-remove and their post-remove hook: dpkg and rpm delete the file between the two, so the
# post-remove run is a quiet no-op and the pre-remove run is the one that unloads. Unloading is best
# effort and never fails a removal; a profile that stays loaded until the next reboot is harmless.
#
# See docs/CLI.md, "Ubuntu 24.04 and later: the AppArmor profile".

PROFILE=/etc/apparmor.d/agora

# deb passes `remove` or `purge`; rpm passes the number of copies of the package left, and runs its
# post-remove hook on an upgrade too (with `1`), where the new package's post-install hook loads the
# profile straight afterwards. Only a real removal unloads.
case "${1:-remove}" in
  remove|purge|0) ;;
  *) exit 0 ;;
esac

# Nothing to do where AppArmor does not govern the kernel, or where its tool is not installed.
if [ ! -e /sys/kernel/security/apparmor ] || ! command -v apparmor_parser >/dev/null 2>&1; then
  exit 0
fi

# dpkg and rpm remove the file before the post-remove hook runs, so there is nothing to read there.
if [ ! -r "$PROFILE" ]; then
  exit 0
fi

apparmor_parser -R "$PROFILE" || echo "Agora: could not unload the AppArmor profile $PROFILE; it stays loaded until the next reboot, which is harmless." >&2

exit 0
