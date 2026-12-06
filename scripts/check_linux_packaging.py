#!/usr/bin/env python3
"""The Linux packaging check: the AppArmor profile, the message about it, and the Tauri bundles agree.

Ubuntu 24.04 and later set ``kernel.apparmor_restrict_unprivileged_userns=1``: a program without an
AppArmor profile of its own gets no mount rights in a user namespace, which is what Agora's Linux
view makes for itself (``crates/agora-core/src/linux_view.rs``). Three places have to agree about
that profile, and nothing in an ordinary build notices when they stop:

* ``packaging/linux/apparmor/agora`` — the profile. Its ``@{exec_path}`` must name both programs a
  Linux package installs: ``agora`` (the CLI beside the desktop app) and ``agora-desktop`` (the app,
  which makes the namespace in its own process when a build starts from the app), under
  ``/usr/bin`` and ``/usr/local/bin``.
* ``desktop/src-tauri/tauri.conf.json`` — the ``.deb`` and ``.rpm`` settings that install the
  profile at ``/etc/apparmor.d/agora``, load it after install and unload it when the package is
  removed. Every path there is read the way Tauri reads it: the source of a ``files`` entry and a
  maintainer script are relative to the ``tauri.conf.json`` file beside them
  (<https://v2.tauri.app/distribute/debian/#custom-files>).
* ``APPARMOR_BLOCKED`` in ``crates/agora-core/src/linux_view.rs`` — what a player is told when the
  namespace is refused. A package install has to be able to act on it, so it names the profile a
  package installs rather than a path in a source checkout.

The install and remove scripts are checked for the properties that keep an install from failing:
POSIX ``sh``, no ``set -e``, no ``exit 1``, and an AppArmor guard (the kernel's file and the tool
on ``PATH``) around ``apparmor_parser``.

Usage:
    python scripts/check_linux_packaging.py
    python scripts/check_linux_packaging.py --verbose
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

PROFILE_REL = Path("packaging/linux/apparmor/agora")
TAURI_CONF_REL = Path("desktop/src-tauri/tauri.conf.json")
LINUX_VIEW_REL = Path("crates/agora-core/src/linux_view.rs")
SCRIPTS_DIR_REL = Path("packaging/linux")

# Where the packages put the profile, and the paths it must name: the two programs a package
# installs, in both the system and the `/usr/local` location the test setup script uses.
PROFILE_INSTALLED = "/etc/apparmor.d/agora"
EXPECTED_EXEC_PATHS = frozenset(
    {
        "/usr/bin/agora",
        "/usr/bin/agora-desktop",
        "/usr/local/bin/agora",
        "/usr/local/bin/agora-desktop",
    }
)

# The AppArmor interfaces both scripts must consult before touching the kernel.
APPARMOR_KERNEL_FILE = "/sys/kernel/security/apparmor"
APPARMOR_TOOL_GUARD = "command -v apparmor_parser"

EXEC_PATH_DEF = re.compile(r"^[^\S\n]*@\{exec_path\}[^\S\n]*=[^\S\n]*(.+?)[^\S\n]*$", re.MULTILINE)
APPARMOR_BLOCKED = re.compile(r'APPARMOR_BLOCKED:\s*&str\s*=\s*"(.*?)";', re.DOTALL)


def split_alternatives(body: str) -> list[str]:
    """Split the inside of an AppArmor ``{...}`` on the commas outside any nested braces."""
    parts: list[str] = []
    depth = 0
    current = ""
    for char in body:
        if char == "," and depth == 0:
            parts.append(current)
            current = ""
            continue
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
        current += char
    parts.append(current)
    return parts


def expand_braces(pattern: str) -> list[str]:
    """Expand AppArmor brace alternation: ``/usr/{,local/}bin/agora{,-desktop}`` is four paths."""
    start = pattern.find("{")
    if start == -1:
        return [pattern]
    depth = 0
    end = -1
    for index in range(start, len(pattern)):
        if pattern[index] == "{":
            depth += 1
        elif pattern[index] == "}":
            depth -= 1
            if depth == 0:
                end = index
                break
    if end == -1:
        raise ValueError(f"unbalanced '{{' in {pattern!r}")
    head, body, tail = pattern[:start], pattern[start + 1 : end], pattern[end + 1 :]
    expanded: list[str] = []
    for alternative in split_alternatives(body):
        expanded.extend(expand_braces(head + alternative + tail))
    return expanded


def exec_paths(text: str) -> list[str]:
    """Every path the profile's ``@{exec_path}`` definitions name, brace alternation expanded."""
    paths: list[str] = []
    for value in EXEC_PATH_DEF.findall(text):
        for token in value.split():
            paths.extend(expand_braces(token.rstrip(",")))
    return paths


def profile_problems(root: Path) -> list[str]:
    path = root / PROFILE_REL
    where = PROFILE_REL.as_posix()
    if not path.is_file():
        return [f"{where}: the AppArmor profile is missing"]
    text = path.read_text(encoding="utf-8")
    problems: list[str] = []

    paths = exec_paths(text)
    if not paths:
        problems.append(f"{where}: no @{{exec_path}}= line, so the profile attaches to nothing")
    else:
        named = set(paths)
        for missing in sorted(EXPECTED_EXEC_PATHS - named):
            problems.append(
                f"{where}: @{{exec_path}} does not name {missing}; "
                "a package install of that program would be refused the namespace"
            )
        for unexpected in sorted(named - EXPECTED_EXEC_PATHS):
            problems.append(
                f"{where}: @{{exec_path}} names {unexpected}, which no package installs; "
                "either it is a leftover or the check must learn the new path"
            )

    if not re.search(r"^\s*profile\s+\S+\s+@\{exec_path\}", text, re.MULTILINE):
        problems.append(f"{where}: no `profile <name> @{{exec_path}}` declares the attachment")
    if not re.search(r"^\s*userns\s*,", text, re.MULTILINE):
        problems.append(f"{where}: the profile grants no `userns,`, so the Linux view stays refused")
    if not re.search(r"flags\s*=\s*\(\s*unconfined\s*\)", text):
        problems.append(f"{where}: the profile is not `flags=(unconfined)`, unlike Ubuntu's own")
    return problems


def script_problems(root: Path, key: str, value: str, unload: bool) -> list[str]:
    """The properties a maintainer script needs to load or unload the profile without failing."""
    if not isinstance(value, str) or not value:
        return [f"{TAURI_CONF_REL.as_posix()}: {key} is not a path"]
    path = (root / TAURI_CONF_REL).parent / value
    if not path.is_file():
        return [f"{TAURI_CONF_REL.as_posix()}: {key} points at {value}, which does not exist"]
    try:
        relative = path.resolve().relative_to((root / SCRIPTS_DIR_REL).resolve())
    except ValueError:
        return [
            f"{TAURI_CONF_REL.as_posix()}: {key} points outside "
            f"{SCRIPTS_DIR_REL.as_posix()}/, where the packaging scripts live"
        ]
    where = relative.as_posix()
    where = f"{SCRIPTS_DIR_REL.as_posix()}/{where}"
    with path.open(encoding="utf-8", newline="") as handle:
        text = handle.read()
    lines = text.splitlines()
    problems: list[str] = []

    if not lines or lines[0].strip() != "#!/bin/sh":
        problems.append(f"{where}: must start with `#!/bin/sh`; the package's sh must run it")
    if "\r\n" in text:
        problems.append(f"{where}: has CRLF line endings, which the package's sh cannot run")
    if re.search(r"^\s*set\s+-e", text, re.MULTILINE):
        problems.append(f"{where}: `set -e` would fail the install when AppArmor refuses")
    if re.search(r"^\s*exit\s+[1-9]", text, re.MULTILINE):
        problems.append(f"{where}: exits nonzero, which fails the package install or removal")
    if APPARMOR_KERNEL_FILE not in text:
        problems.append(f"{where}: does not check for {APPARMOR_KERNEL_FILE}, so it fails where AppArmor is off")
    if APPARMOR_TOOL_GUARD not in text:
        problems.append(f"{where}: does not check `command -v apparmor_parser` before running it")
    if PROFILE_INSTALLED not in text:
        problems.append(f"{where}: does not name {PROFILE_INSTALLED}")

    # The script's own calls, in command position: what it says in an error message does not count.
    parser_flag = "-R" if unload else "-r"
    calls = [line.strip() for line in lines if line.lstrip().startswith("apparmor_parser ")]
    if not any(re.match(rf"apparmor_parser\s+{parser_flag}\b", call) for call in calls):
        problems.append(f"{where}: runs no `apparmor_parser {parser_flag}`, so it does nothing")
    for call in calls:
        if "||" not in call:
            problems.append(
                f"{where}: `{call}` has no `||` fallback, "
                "so a refused profile could fail the package"
            )
    return problems


def tauri_problems(root: Path) -> list[str]:
    path = root / TAURI_CONF_REL
    where = TAURI_CONF_REL.as_posix()
    if not path.is_file():
        return [f"{where}: the Tauri configuration is missing"]
    try:
        config = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        return [f"{where}: not valid JSON: {error}"]
    linux = config.get("bundle", {}).get("linux", {})
    problems: list[str] = []

    for bundle in ("deb", "rpm"):
        settings = linux.get(bundle)
        if not isinstance(settings, dict):
            problems.append(
                f"{where}: bundle.linux.{bundle} is missing, so the {bundle} installs no AppArmor profile"
            )
            continue

        files = settings.get("files")
        source = files.get(PROFILE_INSTALLED) if isinstance(files, dict) else None
        if not source:
            problems.append(
                f"{where}: bundle.linux.{bundle}.files does not install the profile "
                f"at {PROFILE_INSTALLED}"
            )
        else:
            resolved = (path.parent / source).resolve()
            if not resolved.is_file():
                problems.append(
                    f"{where}: bundle.linux.{bundle}.files installs {source}, which does not exist"
                )
            elif resolved != (root / PROFILE_REL).resolve():
                problems.append(
                    f"{where}: bundle.linux.{bundle}.files installs {source}, "
                    f"not {PROFILE_REL.as_posix()}"
                )

        install = settings.get("postInstallScript")
        if not install:
            problems.append(f"{where}: bundle.linux.{bundle}.postInstallScript is missing")
        else:
            problems.extend(script_problems(root, f"bundle.linux.{bundle}.postInstallScript", install, unload=False))

        remove = [key for key in ("preRemoveScript", "postRemoveScript") if settings.get(key)]
        if not remove:
            problems.append(
                f"{where}: bundle.linux.{bundle} has no remove script, "
                "so a removed package leaves its profile loaded"
            )
        for key in remove:
            problems.extend(script_problems(root, f"bundle.linux.{bundle}.{key}", settings[key], unload=True))
    return problems


def message_problems(root: Path) -> list[str]:
    path = root / LINUX_VIEW_REL
    where = LINUX_VIEW_REL.as_posix()
    if not path.is_file():
        return [f"{where}: the Linux view module is missing"]
    match = APPARMOR_BLOCKED.search(path.read_text(encoding="utf-8"))
    if not match:
        return [f"{where}: no APPARMOR_BLOCKED constant to check"]
    message = match.group(1)
    problems: list[str] = []
    if PROFILE_INSTALLED not in message:
        problems.append(
            f"{where}: APPARMOR_BLOCKED does not name {PROFILE_INSTALLED}, "
            "so it gives steps a package install cannot follow"
        )
    if "apparmor_parser -r" not in message:
        problems.append(f"{where}: APPARMOR_BLOCKED does not say how to load the profile")
    return problems


def check(root: Path = REPO_ROOT) -> list[str]:
    """Every way the profile, the Tauri bundles and the runtime message disagree, as file: why."""
    return profile_problems(root) + tauri_problems(root) + message_problems(root)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--verbose", action="store_true", help="name what was checked")
    args = parser.parse_args()

    if args.verbose:
        print("Linux packaging: the AppArmor profile, its message, and the deb/rpm bundles")
        for path in (PROFILE_REL, TAURI_CONF_REL, LINUX_VIEW_REL):
            print(f"  {(REPO_ROOT / path).relative_to(REPO_ROOT).as_posix()}")
        print()

    problems = check()
    if problems:
        for problem in problems:
            print(problem)
        print(
            f"\nFAIL: {len(problems)} disagreement(s) between the AppArmor profile, the message "
            "about it and the Linux packages. No network requests were made; no files were modified.",
            file=sys.stderr,
        )
        return 1

    print(
        "OK: the AppArmor profile names both programs the packages install, the .deb and .rpm "
        "install and load it, and the message about it names the installed profile. "
        "No network requests were made; no files were modified."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
