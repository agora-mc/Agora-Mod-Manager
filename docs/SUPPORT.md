# Data, logs, and support evidence

This page is for CLI users. It shows how to find Agora's data, identify a build, and collect the smallest useful evidence for a bug report without copying a whole profile. Using the desktop app? See [Troubleshooting Agora](./DESKTOP_TROUBLESHOOTING.md).

## Find the data root

Ask the CLI where everything is, rather than relying on a platform path copied from documentation:

```bash
agora paths
agora --output json paths
```

The output lists the root, instances, catalog database and signature, Java runtimes, loader cache, snapshots, staging area, locks, and local state database.

The CLI resolves the root the same way the desktop app does, so by default they share it. `AGORA_DATA_DIR` and a `portable.txt` marker beside the executable apply to both. If you used `--data-dir` or `AGORA_DATA_DIR` when the problem happened, run `agora paths` with the same override.

### Other games and plugins

`agora paths` prints the shared root; the rest of this section is relative to it:

- A game instance is a folder under `instances/<ID>`, like a Minecraft instance, with its own `instance_manifest.json`.
- The content store is under `content/`, with one manifest per item under `content/items/` and the file bytes under `content/objects/`.
- Pinned bases are listed by `agora games base list`, with their state. A base record lives under `bases/manifests/`; `bases/roots.json` names base folders Agora keeps outside the data root.
- Plugin packages are under `plugins/installed/`, and each plugin's log is `plugins/logs/<PLUGIN-ID>.log` (`agora plugin log <ID>` reads it). A plugin's saved data lives in `local_state.db`, not in its package folder.

`agora games list` and `agora games discover` show which games and installs were found. `agora plugin list` shows each plugin's status, and `agora plugin official list` shows the official ones and whether an installed copy still verifies. `agora games instance check <INSTANCE>` is the cheapest summary of a game instance's framework and load-order findings.

## Identify the build

```bash
agora --version
```

Also record which `v*` release the binary came from, or the Git commit for a source build. A CLI bundled with the desktop app has the same version as the app.

## Know which log is which

| Evidence | Where to find it | What it covers |
| --- | --- | --- |
| CLI diagnostics | Standard error, or a file you choose with `--log-file <PATH>` | Command parsing, catalog, planning, launch, and host errors |
| Command result | Standard output, preferably with `--output json` | The result itself. In JSON mode an error envelope goes to standard error instead |
| Game log | The instance's `logs/latest.log` and, if present, `logs/debug.log` | Minecraft, loader, and mod startup or runtime errors |
| Crash report | The instance's `crash-reports/`, or a JVM `hs_err_pid*.log` at the instance root | Game crashes and fatal JVM failures |
| Plugin log | `<root>/plugins/logs/<PLUGIN-ID>.log`, or `agora plugin log <ID>` | What one plugin did, and its errors |

The game-log and crash-report rows describe Minecraft. `agora log` shares Minecraft logs and crash reports. `agora crash` works for any game whose plugin brings a crash pack: `agora --json crash last <INSTANCE>` reads the stored answer, and `agora crash analyze <FILE> --instance <INSTANCE>` diagnoses a crash file you have. `crash investigate` collects an instance's recent evidence automatically for any game whose plugin brings a crash pack; name a file with `--file` when the log came from elsewhere, and include the output of `agora games instance check <INSTANCE>`.

List an instance's logs and crash reports:

```bash
agora log list <INSTANCE>
agora crash list <INSTANCE>
```

`crash investigate` reads a bounded set of recent crash reports, game logs, and JVM fatal-error logs. That doesn't make every file in the instance safe to share.

## Collect a minimal support bundle

Agora doesn't generate a support archive. Build a small folder by hand and review every file before compressing it:

1. Write a short note with the Agora version and release, operating system, the exact commands you ran, the exit code, the instance's Minecraft version, loader, and loader version, and how often the problem happens.
2. Capture context with commands that don't change anything:

   ```bash
   agora --output json registry status
   agora --output json health <INSTANCE>
   agora crash list <INSTANCE>
   agora --output json crash last <INSTANCE>
   ```

3. Add only the relevant `latest.log`, `debug.log`, crash report, or JVM fatal-error log, with personal data removed.
4. Say whether the problem also happens in a disposable clean instance, for example one created under `--data-dir ./tmp/agora-clean`.

To share a single log as a link instead, `agora log share <INSTANCE> --preview` prints exactly what would be uploaded to mclo.gs. Drop `--preview` to upload it.

Never include the whole data root, `local_state.db`, `mcp_token`, credential-store exports, saves, server lists, private configuration, or unrelated instances. `agora paths` prints local paths, so remove anything that identifies you before sharing it.

## Personal-data review

Logs and diagnostic output can contain:

- local account names and filesystem paths
- Minecraft or GitHub names
- server addresses and chat text
- instance and private pack names
- access tokens, authorization codes, or request headers
- JVM arguments and environment-derived values
- mod configuration or crash context that reveals private data

Remove secrets completely rather than masking part of them. If a token may have been exposed, revoke or regenerate it before sharing anything.

## Reset application data

Agora has no factory-reset command. Resetting is destructive, so rename rather than delete:

1. Close Agora and Minecraft, and stop any running `agora` processes.
2. Run `agora paths` with the same overrides and note the root.
3. Back up worlds and anything else in the profile you want to keep, for example with `agora world export`.
4. Rename the root folder.
5. Run `agora paths` and `agora registry sync` to confirm a clean profile is created, then remove the renamed copy once you no longer need it.

Where Microsoft credentials live depends on the platform and the root:

- **Windows, normal data root:** a DPAPI-protected file inside the data root. Only this Windows account on this machine can decrypt it. Renaming the root, or using `--data-dir`, gives you a root with its own sign-in.
- **Windows, relocated or portable root:** a file encrypted with a device key stored beside it in the same folder. That is obfuscation, not OS protection: anyone who can read the folder can read the sign-in. The Settings notice says so. This is deliberate, because a DPAPI file would stop working if the profile moved to another machine or Windows account.
- **macOS and Linux:** the operating-system credential store. Neither `--data-dir` nor `AGORA_DATA_DIR` isolates it, and `agora auth logout` removes the shared entry the desktop app also uses.
- **Portable copy (`portable.txt`):** both sign-ins stay in the copy's own folder, encrypted with a device key that travels with them.

All signed-in Microsoft accounts are kept together in one encrypted record that is replaced in a single write. A killed process leaves either the previous complete record or the new one, and an unreadable record is reported as an error rather than shown as an empty account list.

### Remove Agora's data completely

Renaming is the safest way to start over, but deleting is fine when you want the space back.
Where the data is depends on which copy of Agora wrote it:

- **Installed app and normal data root:** uninstall Agora from Windows Settings › Apps, then delete
  the data root `agora paths` printed. That folder holds instances, the catalog, Java runtimes,
  snapshots and the local state database, and the uninstaller leaves it alone so an update or a
  reinstall keeps your profiles.
- **Portable copy (`portable.txt` beside the executable):** the data root is the folder beside the
  executable. Quit Agora, then delete that folder.

Either way, close Agora, the game, and any running `agora` process first.

On Windows, deleting a data root that stored content can stop with "Access is denied". Agora marks
each stored file as read-only to protect it from modification, and that mark also refuses deletion to
this Windows account. Clear it on the whole folder, then delete:

```powershell
icacls "<data root>" /remove:d "$env:USERDOMAIN\$env:USERNAME" /T
```

`/T` applies to every file and subfolder, and `/remove:d` removes only the deny entry, so nothing is
granted wider access than the folder already had. If Windows still refuses a file, the game or Agora
is holding it open: close them, or sign out and back in, then delete again.

## Filesystems without atomic no-replace renames

Recovery, snapshot restore, and content-store conversion refuse to move a file when the filesystem cannot perform an atomic no-replace rename (`RENAME_NOREPLACE` on Linux, for example on `ntfs-3g` FUSE mounts, NFS, or CIFS; `RENAME_EXCL` on macOS). Without atomic support, checking first and renaming afterward leaves a brief window in which a file another program creates at the destination could be replaced.

If your data root or instances live on such a filesystem and you accept that window while no other program is writing there, set `AGORA_ALLOW_NON_ATOMIC_RENAME=1` and retry the command. Leave it unset otherwise, or move the data root onto a native filesystem that supports atomic no-replace renames.
