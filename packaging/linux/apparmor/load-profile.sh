#!/bin/sh
# Load Agora's AppArmor profile after its Linux package is installed.
#
# Ubuntu 24.04 and later set kernel.apparmor_restrict_unprivileged_userns=1: a program without a
# profile of its own gets no mount rights in a user namespace, which is what the Linux view needs.
# The package installs the profile as /etc/apparmor.d/agora and this script loads it. Loading it is
# best effort, so a package that unpacked cleanly never fails because AppArmor is off, absent or
# refuses; it is also loaded where nothing is restricted, because that is where an older AppArmor
# cannot parse the profile's `abi <abi/4.0>` line, and skipping it on a guess is how a profile
# quietly stops being loaded. This file is the deb postinst and the rpm %post; neither passes an
# argument it needs.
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
# without the view there, and the wrap log says so, so it is reported, never fatal.
apparmor_parser -r "$PROFILE" || echo "Agora: could not load its AppArmor profile from $PROFILE. Where the kernel restricts unprivileged user namespaces (Ubuntu 24.04 and later) the Linux view will not mount, so reinstall Agora or run: sudo apparmor_parser -r $PROFILE" >&2

exit 0
