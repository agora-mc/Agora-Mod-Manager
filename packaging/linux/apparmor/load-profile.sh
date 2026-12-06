#!/bin/sh
# Load Agora's AppArmor profile after its Linux package is installed.
#
# Ubuntu 24.04 and later set kernel.apparmor_restrict_unprivileged_userns=1: a program without a
# profile of its own gets no mount rights in a user namespace, which is what the Linux view needs.
# The package installs the profile as /etc/apparmor.d/agora and this script loads it. Loading it is
# best effort, so a package that unpacked cleanly never fails because AppArmor is off, absent or
# refuses. This file is the deb postinst and the rpm %post; neither passes an argument it needs.
#
# See docs/CLI.md, "Ubuntu 24.04 and later: the AppArmor profile".

PROFILE=/etc/apparmor.d/agora

# Nothing to do where AppArmor does not govern the kernel, or where its tool is not installed.
if [ ! -e /sys/kernel/security/apparmor ] || ! command -v apparmor_parser >/dev/null 2>&1; then
  exit 0
fi

if [ ! -r "$PROFILE" ]; then
  echo "Agora: $PROFILE is missing, so its AppArmor profile was not loaded; the Linux view will not mount." >&2
  exit 0
fi

# `-r` loads the profile, or replaces a loaded older copy of it. A refusal leaves the game runnable
# without the view (and the wrap log says so), so it is reported, never fatal.
apparmor_parser -r "$PROFILE" || echo "Agora: could not load its AppArmor profile from $PROFILE. Reinstall Agora, or load it by hand: sudo apparmor_parser -r $PROFILE" >&2

exit 0
