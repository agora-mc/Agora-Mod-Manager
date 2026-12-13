# Adding a game to Agora

You can add a game to Agora without forking it or asking anyone. A game is a plugin: a JSON description of the game, plus a script for whatever JSON can't say. Agora's official game plugins use the same fields and the same script API, and they get no special access.

> **This format is still changing.** It's free to break until its first public release. Set `apiRange` so your plugin stops loading rather than misbehaving when it does.

**A worked example:** [`packages/tracers/cyberpunk-2077`](../../packages/tracers/cyberpunk-2077), about 240 lines of JSON and 150 of script. It places three kinds of mod, runs REDmod before a modded launch, keeps a load order in a format Agora has never heard of, and warns about a broken framework. Read it alongside this page.

## The shape of a plugin

```text
my-game/
  agora-plugin.json      the manifest
  games/package.json     the game
  main.js                optional: your script
```

The manifest declares the package and what it needs. The [author guide](README.md#the-manifest) covers manifests in general:

```json
{
  "manifest": 1,
  "id": "example.my-game",
  "name": "My Game",
  "version": "0.1.0",
  "license": "MIT",
  "apiRange": ">=0.1, <0.2",
  "entrypoint": "main.js",
  "capabilities": { "required": ["game:define", "game:read"] },
  "contributions": { "gamePackages": [{ "path": "games/package.json" }] }
}
```

Check the whole plugin at any time, with no game installed:

```bash
agora plugin validate path/to/my-game
```

It checks the manifest, the crash packs and the game packages. Every contributed package is parsed, its `parents` and `extends` are resolved as far as this folder allows, and the same registration checks the app runs are applied. A parent that lives in another plugin is reported as a note rather than an error, because it cannot be read here. Every script function the package names is checked against the entrypoint when its exports can be read without running it; when they cannot, the command says so. It exits non-zero on a problem and names the file and, when it can, the field. It runs no code and writes nothing.

## Start with the game

A package holds `games`, `frameworks` and `tools`. Only the parts you use need to be written; an empty list can be left out. The minimum for a game is who it is, how to find it, and how to run it:

```json
{
  "id": "example.my-game",
  "version": "0.1.0",
  "api_range": ">=0.1, <0.2",
  "games": [{
    "id": "my-game",
    "name": "My Game",
    "stores": [{ "store": "gog", "product": "1234567890" }],
    "version_sources": [{ "kind": "executable", "path": "bin/game.exe" }],
    "deployment": "virtual_file_system",
    "launch": {
      "executable": { "root": "runtime", "path": "bin/game.exe" },
      "working_directory": { "root": "runtime", "path": "" }
    }
  }]
}
```

Now Agora finds the game, builds instances of it and launches them. The rest of this page is what you add next, in the order you'll probably want it.

## Paths and patterns

Everywhere a path appears, it's relative, with forward slashes. Anything that climbs out with `..`, or is absolute, is refused when your plugin loads.

In patterns, `*` stays inside one folder and `**` crosses folders. So `mods/*` matches `mods/a` but not `mods/a/b.txt`, and also matches a stray `mods/.stub`. If you mean "a mod is installed", say what makes it a mod: `mods/*/info.json`.

## Conditions

Anywhere you see `when`, you can write one of these:

```json
{ "present": "mods/*/info.json" }
{ "framework": "red4ext", "version": { "min": "1.20" } }
{ "version": { "below": "2.0" } }
{ "version": { "exact": ["1.6.1170.0"] } }
{ "all": [{ "present": "mods/*/info.json" }] }
{ "any": [{ "framework": "red4ext" }, { "framework": "cyber-engine-tweaks" }] }
{ "not": { "present": "mods/*/info.json" } }
```

- `present` looks at the instance as the game will see it, with all its mods merged.
- `framework` looks at the frameworks installed in the instance.
- A bare `version` looks at the game.
- A `version` gate takes `exact`, a list of versions, or `min` (inclusive) and `below` (exclusive), which compare dotted numbers.
- `all`, `any` and `not` combine other conditions. `all` of nothing is true; `any` of nothing is false.

**Agora can answer "I don't know".** If it couldn't detect the game's version, a `version` condition is unknown, neither true nor false. A `when` applies only when it's true, and on unknown the launch log says Agora couldn't tell. A misspelled key stops your package loading, rather than quietly reading as true.

## Where mods go

`content_rules` decide where an item goes when it's added. They're tried in order, and the first match wins. It decides the whole item:

```json
"content_rules": [
  { "kind": "REDmod", "match": { "marker": "info.json" }, "mount": "mods/{folder}" },
  { "kind": "Archive mod", "match": { "all_files": "*.archive" }, "mount": "archive/pc/mod" }
]
```

- `marker` looks for a file, and the folder holding it is what gets placed.
- `all_files` matches only when every file does.
- `{folder}` is that folder's name, or the item's name when the marker is at the top.
- `kind` is what the player sees.

If no rule matches, Agora tries `content_layout`, which says where data-folder content goes and which top-level names mean the item already has the game's shape:

```json
"content_layout": { "data_path": "", "data_markers": [], "root_markers": ["archive", "bin", "r6"] }
```

Then it tries your script's `classify` hook, and finally asks the player. Agora never guesses a placement silently.

## Load orders

A game can have any number of ordered lists, or none:

```json
"load_orders": [{
  "id": "redmod-mods",
  "name": "REDmod mods",
  "file": "mods/modlist.txt",
  "destination": "view",
  "items": { "folder": "mods", "patterns": ["*"], "folders": true },
  "format": { "type": "script", "parse": "parseModlist", "render": "renderModlist" },
  "rules": { "kind": "script", "entry": "redmodRules" }
}]
```

**`format`** is how the list is stored. Use `{ "type": "lines", "active_prefix": "*", "header": [] }` for a plain text list. A script format handles anything else, because your script reads and writes the bytes.

**`destination`** is where the file goes. `instance`, the default, keeps it with the instance. `view` puts it in the game's view through a layer of its own, so the game and tools can see it, and your real game folder stays untouched.

**`rules`** are what must be true of an order:

| `kind` | Meaning |
|---|---|
| `none` | Any order works, and the player sees no Sort button |
| `script` | Your script returns rules, and Agora checks them and reports cycles |

A script's rule is `before`, `requires` or `conflicts`, written as JSON from your `load_order_rules` hook:

```json
{ "kind": "before", "first": "a", "second": "b" }
{ "kind": "requires", "item": "a", "master": "b" }
{ "kind": "conflicts", "first": "a", "second": "b", "optional": true }
```

With `optional: true`, a rule applies only when both items are present, or both active for `conflicts`. Without it, a missing item is reported to the player.

`load_order_rules` may also return an object, so it can add badges and list-level findings:

```json
{
  "rules": [{ "kind": "requires", "item": "Patch.esp", "master": "Skyrim.esm" }],
  "badges": { "Skyrim.esm": ["Master"], "Light.esl": ["Master", "Light"] },
  "findings": [
    { "message": "300 full plugins are active; the game loads at most 254", "refuses": true }
  ]
}
```

- **`badges`** are short flags shown beside an item, keyed by its name. Matching ignores case.
- **`findings`** are problems about the list as a whole. `items` names the items it is about, and `refuses` stops a launch when true.

A plain list of rules is still accepted.

**`intro`** is the sentence shown above the list. **`item_heading`** is the column heading for an item's name; it defaults to `Name`.

### Providing a sorter

`rules.sorter` lets your plugin put the list in its own order instead of Agora's masters-first fallback. `hook` returns the whole order, `update` runs the tab's update button, and `options` is passed to both; `update_label` names the button. A sorter can keep its data in the plugin's own blob store and fetch it only when the player asks, so nothing is downloaded on a launch.

The Creation Engine package does this for Skyrim. Its sorter hook keeps the verified LOOT masterlist in the plugin's blob store and runs libloot as a WebAssembly module, `wasm/loot-sort.wasm`, through `agora.wasm.run` ([`packages/official/creation-engine`](../../packages/official/creation-engine)). Nothing LOOT-related is compiled into Agora or into core, so a community game plugin can provide the same kind of sorter without shipping native code. [WebAssembly modules](README.md#webassembly-modules) covers the sandbox, mounts and limits.

### Providing an overlaps reader

The optional `overlaps` rule lets your plugin report the records that two or more active plugins change, so Agora can classify them without knowing the game's file format. A list without one cannot check overlaps. It gets the sorter's request and answers only the keys the plugins share:

```json
{
  "keys": [
    {
      "key": "Game:0ABEF6",
      "label": "GMST fJumpHeightMin",
      "items": [
        { "name": "Heavy Boots.esp", "digest": "..." },
        { "name": "Moon Jump.esp", "digest": "..." }
      ]
    }
  ],
  "notes": [{ "level": "warn", "text": "could not read Corrupt.esp" }]
}
```

`key` is opaque and stable across plugins (for Creation Engine, the FormID resolved to the plugin that first defines it), `label` is how a person reads it, and `digest` is a hash of the record's data. A plugin whose digest equals the previous holder's is not a changer. A file the reader cannot open is a note naming it, never an empty result. Core refuses a reply that names a plugin the list does not load, repeats an item, or gives a key fewer than two items: that is "could not check overlaps", never "no conflicts".

Core decides the winner (the last plugin in load order), whether the plugins agree, whether the winner patches the key by listing every other changer as a master, whether a load-after rule decides it, or whether it is a conflict. Conflicts are grouped by winner and loser with a count and up to ten labels. Agora caches the report beside a sorter's notes, under the same key, so a plain list read never runs the hook. Read records once and keep the index in your own blob store, keyed by name, size, modification time and your index version, so a warm run over a large list is quick.

## Tools

A tool is a program that works on the instance's mods. By default whatever it writes is kept in a generated layer of its own, so the player can compare or undo it. `output` can instead be `mod`, which imports a folder the tool wrote as a content item.

```json
"tools": [{
  "id": "redmod-deploy",
  "game": "cyberpunk-2077",
  "name": "REDmod deploy",
  "launch": {
    "executable": { "root": "runtime", "path": "tools/redmod/bin/redMod.exe" },
    "arguments": ["deploy"],
    "environment": {},
    "working_directory": { "root": "runtime", "path": "" }
  },
  "output": { "kind": "generated_layer" },
  "input_files": ["mods/**"],
  "before_launch": { "mode": "run", "when": { "present": "mods/*/info.json" } }
}]
```

**`inputs`** ask the player for values, which Agora saves per instance and passes as arguments:

```json
"inputs": [{ "id": "profile", "label": "Profile", "kind": "choice", "required": true, "choices": ["a", "b"], "arg": "--profile" }]
```

`kind` is `file`, `folder`, `choice`, `text` or `flag`.

**`scope`** is `instance`, or `item` for a tool that runs on one mod at a time, with `{item}` in its arguments.

**`input_files`** says what makes the tool's output stale. Leave it out and any change to the instance's content or load orders does.

**`before_launch`** turns on when the tool has never run or is stale, and `when` is true. `run` runs it visibly first, and `ask` offers it. **The player can always launch anyway.**

## Launch arguments

An argument is a string, or a string with a condition:

```json
"arguments": ["-skipintro", { "value": "-modded", "when": { "present": "mods/*/info.json" } }]
```

## Scripts

Name your script's functions under `behaviours` in the package:

```json
"behaviours": { "classify": "classifyItem", "load_order_rules": "redmodRules", "diagnostics": "diagnose" }
```

| Hook | Called when | Returns |
|---|---|---|
| `detect_runtime` | Finding the game's version, for a `package_behaviour` version source | The runtime, or null |
| `classify` | Placing an item nothing else matched | A placement, or null |
| `recognize_download` | Agora sees a download | What it is, or null |
| `load_order_rules` | Checking a `script` rule set | A list of rules |
| `diagnostics` | Launch checks | A list of problems |
| `prepare_launch` | Launching a game with no `launch` | A launch recipe |

Formats name their own functions: `parse` and `render`. Those are not in `behaviours`; the load order's `format` names them. A list's `rules.entry` names its rule function, and wins over `behaviours.load_order_rules`. A list's `rules.sorter.hook` names its sort function, and `rules.sorter.update` names the function behind the tab's update button; both are owned by the plugin that declared them, like every other behaviour. `rules.overlaps.hook` names its record reader and is owned the same way.

Every hook is called with one object, and its reply is JSON:

| Hook | Arguments | Reply |
|---|---|---|
| `detect_runtime` | `{ "install": GameInstall }` | `RuntimeIdentity`, or `null` |
| `classify` | `{ "context": GameContext, "itemName": string, "files": [path] }` | `Suggestion`, or `null` |
| `recognize_download` | `{ "fileName": string, "entries": [path] }` | `DownloadRecognition`, or `null` |
| `load_order_rules` | `{ "context": GameContext, "listId": string }` | `[LoadOrderRule]`, or `null` |
| `diagnostics` | `{ "context": GameContext }` | `[Diagnostic]`, or `null` |
| `prepare_launch` | `{ "context": GameContext }` | `LaunchRecipe`, or `null` |
| `parse` | `{ "context": GameContext, "listId": string, "bytes": [number] }` | `[LoadOrderLine]`, or `null` |
| `render` | `{ "context": GameContext, "listId": string, "lines": [LoadOrderLine] }` | a string, or `[number]` byte values |
| `rules.sorter.hook` | `{ "context": GameContext, "listId": string, "options": any, "entries": [SorterEntry], "active": [string], "locked": [string], "implicit": [string], "rules": [{ "item": string, "after": string }] }` | `SorterReply`, or `null` |
| `rules.sorter.update` | the same, plus `"update": boolean` | `SorterStatus`, or `null` |
| `rules.overlaps.hook` | the same as `rules.sorter.hook`, with `options` from `rules.overlaps` | `OverlapReply`, or `null` |

- `GameInstall` has `id`, `runtime`, `kind` (`base_game`, `add_on` or `tool`), `location`, `volume` and `capabilities`.
- `RuntimeIdentity` has `game`, `store`, `version` and optional `build`.
- `GameContext` has `instance`, `runtime`, `base`, `frameworks`, `layers`, `load_order` and `settings`.
- `Suggestion` is `{ "type": "place", "source_path", "mount_path", "reason" }`, `{ "type": "installer", "reason" }` or `{ "type": "unknown", "top_level", "note" }`; `note` is optional.
- `DownloadRecognition` has `kind`, `reason` and `add`, where `add` is `{ "mode": "archive" }` or `{ "mode": "file", "folder": "..." }`.
- `Diagnostic` has `code`, `message`, `severity` (`info`, `warning` or `error`) and `repairs`.
- `LoadOrderRule` is the `before`, `requires` or `conflicts` object shown above.
- `LoadOrderLine` has `name` and `active`.
- `SorterEntry` has `name`, `active`, `locked`, `implicit` and `present`.
- `SorterReply` has `order` (every present item's name, once, case-insensitively), `notes`, `general` and `checks`. `notes` and `general` are the sorter's own messages; an `info` one stays in the plugin view. `checks` are the sorter's pre-launch checks at their own level (cleaning counts, incompatibilities, missing required files) and are always shown by the check and the launch.
- A `SorterNote` has `item` (empty for the whole list), `level` (`error`, `warn` or `info`) and `text`.
- `SorterStatus` has `fetchedAt`, `source` and `dataVersion`; `dataVersion` changes whenever the sorter's own data changes, and cached notes from another version are stale.

**Null means "I have no opinion".** A throw is reported, never read as "nothing to say". Some hooks stop the action; a failed `diagnostics` becomes a warning finding, so the check is not shown as clean. A malformed reply counts as an error too. Hooks have time and memory limits. Names the script sees, like an item's, come from archives: treat them as untrusted.

## What a script can reach

| Capability | Gives you | Limit |
|---|---|---|
| `game:read` | `game.readBytes`, `game.readLines`, `game.list` by game path, on the instance as the game will see it. `@saves/` is a read-only alias for the instance's in-use save folder | A budget per call, and you never see a real path |
| `game:write` | `game.writeBytes`, `game.writeText`, adding files to your plugin's own layer for that instance | Size and file limits. You can't write to the game, a save or another layer |
| `instance:read`, `instance:write`, `content:read`, `content:write` | The same calls Minecraft plugins use, for every game | As in the [service API](README.md#service-api) |

Inside a hook, reads and writes are bound to the hook's instance.

**`game:write` is a real trust decision, and the player is told so.** A file you add can be a program or a mod the game runs, so a plugin with this capability can run code on the player's PC. Ask for it only if you need it.

**Launch recipes stay inside the instance.** The executable and working folder must be in the instance's view, and a declared argument can't name a path outside it. A recipe can't set an environment variable that loads or redirects code, like `LD_PRELOAD`, `DOTNET_STARTUP_HOOKS` or `PATH`. Values the player chose aren't checked, because they're the player's call. If your game truly needs to run something outside this, that's the helper-program tier, which doesn't exist yet: [open an issue](https://github.com/agora-mc/Agora-Mod-Manager/issues) and tell us what you need.

## Sharing a base

Games that share an engine can share what they have in common. Put it in a parent package, under `game_templates`:

```json
{ "id": "example.engine", "game_templates": { "engine": { "content_layout": { "data_path": "Data" } } } }
```

Then build on it:

```json
{ "id": "example.my-game", "parents": ["example.engine"], "games": [{ "id": "my-game", "extends": "engine" }] }
```

Merging works on the JSON, before the game is read, so a template can be partial:

- **Objects** merge deeply, and a child's plain value wins.
- **Lists of objects with an `id`** merge by `id`; a replaced item keeps the parent's position, and a new one is added at the end.
- **Other lists** join up, parent first.
- **`null`** removes a field.

A package's `frameworks` and `tools` come along from its parents the same way. A missing parent or template, or a cycle, stops that package registering, with a warning naming the chain. Other packages carry on.

### How the Creation Engine plugin is built

[`packages/official/creation-engine`](../../packages/official/creation-engine) is the worked example of a parent plugin. It defines no game. Its `game_templates` entry, `creation-engine`, holds the load-order shape every Creation Engine game shares. Its `main.js` holds `creationEngineRules`, the hook that reads plugin headers and returns masters, badges and the plugin limits.

[`packages/official/skyrim-se`](../../packages/official/skyrim-se) names that package in `parents` and the template in the game's `extends`. It adds only what is Skyrim's: where `Plugins.txt` lives, the implicit plugins, `Skyrim.ccc`, LOOT and the tools. Its plugin depends on `agora.creation-engine`, so turning Skyrim on turns the base on too.

Each behaviour runs in the plugin that wrote it. A hook inherited from the base runs with the base plugin's entrypoint and grants; a hook the child overrides runs with the child's.

## Crash evidence

The Crash Doctor searches the folders a **crash pack's `sources`** name, the same sources the live
diagnosis uses, so `crash investigate` needs no file name for any game whose plugin brings a pack.
A pack is a JSON file contributed under `contributions.crashPacks` (the `crash:contribute`
capability), with sources, parsers, inspectors, ref maps, roles, save risk and rules. A game plugin
can ship one for its own game the same way any plugin does; the format is in
[Community plugins](README.md#crash-packs). A game also declares which exits are a normal quit with
`session.normal_exit_codes`.

## Known gaps

Tell us about others: finding them is the point of this stage.

- **Per-instance saves** work only for games whose save folder is set in an INI file. For other games, instances share saves.
- **A framework left in the real game folder** by another mod manager isn't detected. A framework counts when it's content in the instance.

## Every field

Every field the format accepts is listed here. A check in this repository fails if a key in an
official package, or a field on a package type, isn't documented below.

### Package

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | The package's id, in `publisher.name` form |
| `version` | string | required | The package's semver version |
| `api_range` | string | required | The plugin API range it was written for, as a semver range |
| `parents` | list of strings | optional | Package ids it inherits from |
| `games` | list of games | optional | The games it defines; may be empty when a parent supplies them |
| `frameworks` | list of frameworks | optional | The frameworks it defines; may be empty |
| `tools` | list of tools | optional | The tools it defines; may be empty |
| `game_templates` | map of id to partial game | optional | Partial games a game can start from with `extends` |
| `behaviours` | object | optional | The script function names below |

### Behaviours

Each value is a function name in your script. Every field is optional.

| Field | Meaning |
|---|---|
| `detect_runtime` | Finds the runtime for a `package_behaviour` version source |
| `classify` | Places an item nothing else placed |
| `recognize_download` | Recognises a download |
| `load_order_rules` | Returns rules for a `script` order without its own `entry` |
| `diagnostics` | Adds findings to an instance's launch checks |
| `prepare_launch` | Builds a launch recipe for a game with no declarative `launch` |

### Game

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | The game id, unique across installed packages |
| `name` | string | required | What the player sees |
| `extends` | string | optional | A `game_templates` entry to merge before parsing |
| `stores` | list of store entries | required | Where the game is sold. May be empty |
| `version_sources` | list of version sources | required | How Agora finds the game's version |
| `deployment` | string | required | `redirect` or `virtual_file_system` |
| `content_rules` | list of content rules | optional | Placement rules, tried in order |
| `content_layout` | content layout | optional | The fallback shape of the game's content |
| `framework_ids` | list of strings | optional | Framework ids the game may use; may be empty |
| `tool_ids` | list of strings | optional | Tool ids the game may use; may be empty |
| `launch` | launch recipe | optional | How to launch it; leave it out when `prepare_launch` supplies one |
| `user_files` | list of user file mappings | optional | Per-user files kept in the instance; may be empty |
| `save_paths` | list of save folders | optional | Save folders for games without a matching INI rule. Agora can operate on a single declared folder |
| `linked_archive_patterns` | list of globs | optional | Archives linked rather than copied; may be empty |
| `declared_writes` | list of globs | optional | Paths the game may write outside its folder |
| `copy_patterns` | list of globs | optional | Extra small text files copied in Links mode |
| `excluded_paths` | list of globs | optional | Paths never taken from the game folder |
| `load_orders` | list of load orders | optional | Ordered lists the game keeps |
| `launch_alternatives` | list of launch alternatives | optional | Another executable when a condition holds |
| `runtime_files` | list of runtime file rules | optional | Files a framework must have for this runtime |
| `save_location` | list of save location rules | optional | How per-instance saves are chosen |
| `ini_checks` | list of INI checks | optional | Settings the instance and launch checks warn about |
| `mo2_game_name` | string | optional | The game's name in Mod Organizer 2, for imports |
| `import_ids` | map of strings | optional | How another manager names this game, for imports; the key is the manager (`vortex` today), the value its game id (e.g. `skyrimse`) |
| `session` | session rules | optional | Which process ends a session and which exits are normal |
| `long_path_aware` | boolean | optional | Whether the game opens a file whose full path is longer than Windows' 260 characters. Leave it out for a game that cannot: each launch then measures the deployed files, names the longest one and stops the launch unless the player chooses to launch anyway |
| `snapshot` | snapshot scope | optional | The folders a snapshot of this game's instance owns (see below). Leave it out to snapshot only the state files this definition names |

A store is `{ "store": "gog", "product": "1234567890" }`. `store` names the store and `product`
names the game there. Optional `install_markers` lists strict relative paths, such as
`["Galaxy64.dll"]`. Omit it or use an empty list to leave that store out of marker matching.
For a folder-added install, Agora checks Steam's library records first. It then uses the store
whose nonempty marker list is fully present under the install folder, when exactly one store
matches and every declared marker can be checked. A missing path makes that entry ineligible.
Multiple matches or a filesystem error leave the recorded `direct` store in effect.

A snapshot scope is `{ "tracked": ["characters", "config"], "prelaunch": ["config"] }`. `tracked`
lists the folders a snapshot of this game's instance captures and a restore replaces; `prelaunch`,
when given, is the smaller set the mandatory pre-launch snapshot takes (it defaults to `tracked`).
A folder naming the instance root, `..`, an absolute path, a malformed spelling or one the launcher
owns (`.agora*`) is refused when the package loads, and so is a nested name (`state/config`): a
snapshot records its scope as top-level roots, so nested snapshot folders are not supported yet. A
game that declares no scope snapshots only the state files its definition names (the instance
manifest, the load orders, the user-file copies and the loadout store), as before.

A version source is `{ "kind": "executable", "path": "bin/game.exe" }`, `{ "kind": "store_record" }`
or `{ "kind": "package_behaviour" }`. Only `executable` needs `path`.

### INI check

An INI check warns about one setting in one of the game's per-user files. It never refuses a
launch: the player decides. Every check needs a `source` URL so the player can see where the rule
came from.

| Field | Type | Required | Meaning |
|---|---|---|---|
| `file` | path | required | The per-user file, as `user_files` names it, such as `user/Skyrim.ini` |
| `section` | string | required | The section the key is in |
| `key` | string | required | The key to check |
| `default` | string | optional for text, required for numeric | The value the game uses when the file does not set it |
| `expect` | string | optional | The only accepted value |
| `one_of` | list of strings | optional | The accepted values, when there is more than one |
| `odd` | boolean | optional | The value must be an odd whole number |
| `at_least` | integer | optional | The value must be at least this |
| `at_least_from` | INI minimum | optional | The value must be at least a minimum computed from another key |
| `message` | string | required | One sentence for the player; `{value}` and `{minimum}` are substituted |
| `source` | string | required | A URL where the rule comes from |
| `add` | integer | optional for `at_least_from` | Added to the other key's value |
| `square` | boolean | optional for `at_least_from` | Square the sum, so the minimum is `(other + add)^2` |

An `at_least_from` object names its own `section`, `key` and optional `default`, plus `add` and
`square`. A numeric rule needs `default` so an absent key is still judged by the game's value.

### Content rule and layout

| Field | Type | Required | Meaning |
|---|---|---|---|
| `kind` | string | required | The kind shown to the player, such as `REDmod` |
| `match` | content match | required | What the rule looks for |
| `mount` | path | required | Where the item goes; `{folder}` is the marker's folder |
| `when` | condition | optional | The rule applies only when this is true |
| `marker` | string | optional | A file at any depth; write it or `all_files` |
| `all_files` | glob | optional | Matches only when every file in the item does |
| `data_path` | path | required | Where data-folder content mounts; empty means the game root |
| `data_markers` | list of globs | optional | Top-level names that mean data-folder content |
| `root_markers` | list of globs | optional | Top-level names that mean game-root content |
| `thunderstore_bepinex` | boolean | optional | Lay out Thunderstore BepInEx packages |

### Launch recipe and values

| Field | Type | Required | Meaning |
|---|---|---|---|
| `executable` | game path | required | The program to run |
| `arguments` | list of launch values | optional | Its arguments |
| `environment` | map of string to launch value | optional | Environment variables it gets |
| `working_directory` | game path | required | Where it runs |
| `value` | string or launch value | required | A literal, or the value inside a conditional |
| `kind` | string | optional | `literal`, `path` or `path_list` for the old-shaped form |
| `path` | game path | required for `path` | The path to pass |
| `paths` | list of game paths | required for `path_list` | The paths to join with the platform separator |
| `prefix` | string | required for `path` and `path_list` | Text before the path |
| `suffix` | string | required for `path` | Text after the path |
| `when` | condition | required for a conditional | The argument applies only when this is true |

A launch argument is a plain string, `{ "value": "-x", "when": { ... } }`, or one of the old-shaped
objects `{ "kind": "literal", "value": "-x" }`, `{ "kind": "path", "path": { ... }, "prefix": "",
"suffix": "" }` and `{ "kind": "path_list", "paths": [ ... ], "prefix": "" }`.

### Game path

| Field | Type | Required | Meaning |
|---|---|---|---|
| `root` | string | required | `runtime`, `install`, `base`, `instance`, `layer`, `runtime_component`, `artifact` or `user_data` |
| `path` | path | required | The path under the root; empty is allowed for `runtime` |
| `install` | string | required for `install` | The install id |
| `base` | string | required for `base` | The base id |
| `layer` | string | required for `layer` | The layer id |
| `component` | string | required for `runtime_component` | The runtime component name |
| `artifact` | string | required for `artifact` | The artifact id |
| `location` | string | required for `user_data` | `documents`, `roaming_app_data`, `local_app_data` or `home` |

A game path is `{ "root": "runtime", "path": "bin/game.exe" }`. `runtime` means the instance's
selected runtime; `user_data` means a known user folder, resolved by Agora.

### Load order

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | Local to the game; refused when two lists share it |
| `name` | string | required | What the list is called to a player |
| `file` | path | required | The file the list is written to |
| `destination` | string | optional | `instance` (the default) or `view` |
| `items` | load order items | required | What the list contains |
| `format` | load order format | required | How the file is read and written |
| `rules` | load order rules | required | How the order is judged |
| `folder` | path | required | The game folder the items are in |
| `patterns` | list of globs | optional | Case-insensitive names to list |
| `folders` | boolean | optional | List folders too, as REDmod's `mods/<name>` are |
| `type` | string | required | `lines` or `script` |
| `active_prefix` | string | optional | The prefix that marks an active line in a `lines` file |
| `header` | list of strings | optional | Lines written at the top of a `lines` file |
| `parse` | string | required for `script` | The function that reads the file |
| `render` | string | required for `script` | The function that writes the file |
| `kind` | string | required | `none` or `script` |
| `entry` | string | optional | The function that returns rules for a `script` kind; absent uses `behaviours.load_order_rules` |
| `implicit` | list of strings | optional | Plugins the game always loads first |
| `implicit_list_file` | path | optional | A file naming more always-loaded plugins |
| `sorter` | object | optional | A plugin-provided sorter for this list |
| `hook` | string | required for `sorter` | The function that returns a whole order |
| `update` | string | optional for `sorter` | The function behind the tab's update button |
| `update_label` | string | optional for `sorter` | The update button's label |
| `options` | any | optional for `sorter` | Free data handed to both sorter hooks |
| `masterlist_repo` | string | used by the Creation Engine sorter | The masterlist repository, as `owner/repo` |
| `prelude_repo` | string | used by the Creation Engine sorter | The shared prelude repository, as `owner/repo` |
| `branch` | string | used by the Creation Engine sorter | The masterlist branch to fetch |
| `game_type` | string | used by the Creation Engine sorter | The game name the module knows, such as `SkyrimSE` |
| `intro` | string | optional | A sentence shown above the list |
| `item_heading` | string | optional | The column heading for an item's name; default `Name` |
| `badges` | map of string to list of strings | optional | Short flags shown beside an item, in a rules reply |
| `findings` | list of list findings | optional | Problems about the whole list, in a rules reply |
| `message` | string | required for a list finding | The finding in one sentence |
| `items` | list of strings | optional for a list finding | The items it is about |
| `refuses` | boolean | optional for a list finding | Whether a launch refuses to start |

### Script load-order rule and line

| Field | Type | Required | Meaning |
|---|---|---|---|
| `kind` | string | required | `before`, `requires` or `conflicts` |
| `first` | string | required for `before` and `conflicts` | The item that comes first, or one side of the conflict |
| `second` | string | required for `before` and `conflicts` | The item that comes second, or the other side |
| `item` | string | required for `requires` | The item that needs the master |
| `master` | string | required for `requires` | The item it needs |
| `optional` | boolean | optional | Say nothing when the other item is absent; for `conflicts`, both must be active |
| `name` | string | required | The item's name as the file writes it |
| `active` | boolean | required | Whether the game loads it |

### Tool

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | Local to the package |
| `game` | string | required | The game it belongs to |
| `name` | string | required | What the player sees |
| `launch` | launch recipe | required | How the tool runs |
| `output` | tool output | optional | What a successful run produces; default `generated_layer` |
| `output_arg` | string | optional | An argument such as `-o:"{output}"` that names Agora's output folder |
| `linux_build` | object | optional | Dedicated Proton output recipe. See [Linux tool builds](#linux-tool-builds) |
| `relevant_settings` | list of strings | optional | `file:section:key` settings its output depends on |
| `after_tools` | list of strings | optional | Tools whose output this one sits above |
| `conflicts_with` | list of strings | optional | Tools whose output would contend with this one |
| `uses_install_path` | boolean | optional | It needs the real install path, so it runs by swap |
| `scales_with_screen` | boolean | optional, default `true` | Apply automatic Windows tool scaling under Proton. Set to `false` for tools that draw incorrectly when scaled. An explicit CLI `--scale` takes precedence |
| `output_patterns` | list of globs | optional | Files it writes, for an MO2 import |
| `required_outputs` | list of globs | optional | Files a successful run must produce |
| `failure_markers` | list of failure markers | optional | Text that marks a failed run |
| `required_magic` | list of required magic | optional | First bytes a written file must have |
| `run_only` | boolean | optional | The player runs it; there is no build |
| `executable_names` | list of strings | optional | Other names its executable goes by |
| `inputs` | list of tool inputs | optional | Values the player fills in |
| `scope` | string | optional | `instance` (default) or `item` |
| `input_files` | list of globs | optional | Narrows the staleness fingerprint |
| `before_launch` | before launch | optional | Run or offer it before a launch |
| `kind` | string | required | For `output`: `generated_layer` or `mod` |
| `folder` | string | required for `mod` | The folder it wrote; an empty or relative one is beside its executable |
| `user_configured` | boolean | optional for `mod` | The folder comes from the tool's own settings |
| `file` | path | required | The file a failure marker or required magic names |
| `contains` | string | required for a failure marker | The text that means the run failed |
| `magic` | string | required for required magic | The first bytes as hex pairs, with no separators |

### Linux tool builds

Agora supplies a dedicated output directory. For `json`, Agora updates an overlay copy of the
settings with the game and output directories as Windows paths.

| Kind | Field | Type | Meaning |
|---|---|---|---|
| `argument` or `json` | `kind` | string | How the tool receives its output directory |
| `argument` | `flag` | string | Non-empty option already present in the launch recipe. Agora replaces the following argument with the output path |
| `argument` | `mount` | relative path | Game-relative destination for the generated files. An empty path means the game root |
| `json` | `path` | strict relative path | Settings file relative to the executable |
| `json` | `game` | array of strings | Non-empty list of non-empty JSON keys leading to the game directory setting |
| `json` | `output` | array of strings | Non-empty list of non-empty JSON keys leading to the output directory setting |

### Tool input and before-launch

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | Local to the tool |
| `label` | string | required | What the player sees |
| `kind` | string | required | `file`, `folder`, `choice`, `text` or `flag` |
| `required` | boolean | optional | Refuse a run without a value |
| `default` | string | optional | The starting value |
| `choices` | list of strings | optional | The values for a `choice` input |
| `arg` | string | optional | The argument the value is passed as, such as `--profile` |
| `mode` | string | required | `run` runs it first; `ask` offers it |
| `when` | condition | optional | `before_launch` applies only when this is true |

### Framework

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | The framework id games and tools name |
| `game` | string | required | The game it belongs to |
| `name` | string | required | What the player sees |
| `version` | string | required | The version this definition describes |
| `supported_runtimes` | list of runtime constraints | optional | Alternatives it supports; may be empty |
| `required_frameworks` | list of strings | optional | Frameworks it needs; may be empty |
| `content` | list of strings | optional | Content it ships; may be empty |
| `launch` | launch recipe | optional | Its own launcher, or `null` |
| `detection` | framework detection | optional | How Agora finds it and reads its version |
| `marker` | path | required for detection | A file whose presence means it is installed |
| `required` | list of paths | optional for detection | Exact game files the framework needs; when the marker is present but one is missing, the instance and launch checks name the missing files as a warning |
| `version` | string | optional for detection | `pe_file_version`, or absent when presence is all Agora knows |

A runtime constraint is `{ "game": "...", "stores": [...], "versions": { ... }, "builds": [...] }`.
`stores` and `builds` are lists and may be empty, and `versions` is `{ "kind": "any" }`,
`{ "kind": "exact", "value": ["1.0"] }` or `{ "kind": "semver", "value": ">=1.0, <2" }`.

### User files, saves and sessions

| Field | Type | Required | Meaning |
|---|---|---|---|
| `source` | game path | required | The per-user file |
| `instance_path` | path | required | Its copy in the instance |
| `strategy` | string | required | `redirect`, `virtual_file_system` or `journaled_swap` |
| `stores` | list of strings | optional | Stores this applies to; empty means all |
| `ini` | path | required | The per-user file holding the setting |
| `section` | string | required | The section in that file |
| `key` | string | required | The setting's key |
| `own_value` | string | required | Relative path to private saves. One complete component must be `{instance}`. If private saves sit under the shared folder, give them a dedicated parent directory, such as `Agora/{instance}` |
| `shared_dir` | game path | required | Where saves live when the setting is absent |
| `relative_to` | game path | required | The folder `own_value` is relative to |
| `recognition` | object | optional | `{ "kind": "files", "patterns": ["*.ess"] }` counts files by case-insensitive name patterns using `*`. `{ "kind": "folders" }` counts one save per immediate subfolder |
| `processes` | list of strings | optional | Image names whose exit ends the session |
| `normal_exit_codes` | list of numbers | optional | Exit codes that mean a normal quit; empty means `[0]` |

A `save_paths` entry can be a bare `user_data` game path or an object with `path` and optional `recognition`. To let Agora manage an instance's own folder directly, add `own_value` and optionally `relative_to`, which defaults to `path`. For example, `Agora/{instance}/characters` keeps private folders within a dedicated directory under the shared folder. A game without an INI setting controls where it writes at launch. The declaration tells Agora where to survey, copy and restore files. With no `recognition`, the save count is unknown.

### Launch alternative and runtime files

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | Local to the game |
| `when` | condition | required | When this executable is used |
| `executable` | game path | required | The alternative program |
| `reason` | string | required | Why it was chosen, shown to the player |
| `name` | string | required | The file family's name, such as `SKSE` |
| `family` | glob | required | The files that mean the framework is installed |
| `expected` | string | required | The file this runtime needs; `{1}`..`{9}` and `{version}` are filled |
| `applies_to` | list of globs | optional | Versions the rule applies to; empty means all |
| `repair` | string | required | What to do, shown with the finding |
| `when_present` | glob | optional | A deployed path that means this file is needed even when its family is absent, such as `Data/SKSE/Plugins/*.dll` needing Address Library |

### Objects in hook calls

| Field | Type | Required | Meaning |
|---|---|---|---|
| `id` | string | required | An install's id, or an install capability's opaque key |
| `runtime` | runtime identity | required | Its game, store, version and build |
| `game` | string | required | The game id |
| `store` | string | required | The store id |
| `version` | string | required | An exact version; never treat it as semver unless the game does |
| `build` | string | optional | An opaque build number |
| `kind` | string | required | For an install: `base_game`, `add_on` or `tool` |
| `location` | string | required | An install's display path, or a `user_data` location |
| `volume` | volume info | optional | The install's volume, or `null` when unknown |
| `capabilities` | install capabilities | required | What the install can do |
| `filesystem` | string | required | The volume's filesystem |
| `supports_hardlinks` | boolean | required | The volume supports hardlinks |
| `supports_file_clones` | boolean | required | The volume supports file clones |
| `executables_readable` | boolean | required | Agora may read the install's executables |
| `accepts_new_files` | boolean | required | The install accepts new files |
| `relocatable` | boolean | required | The install may move |
| `instance` | string | required | The instance id |
| `base` | base reference | optional | The instance's base, or `null` |
| `frameworks` | list of installed frameworks | required | The frameworks in the instance |
| `layers` | layer stack | required | The instance's layers |
| `load_order` | load order | required | The entries and rules |
| `settings` | map of string to string | required | The instance's settings |
| `entries` | list of load order entries | required | The listed items |
| `rules` | list of script load-order rules | required | The rules in force |
| `enabled` | boolean | required | Whether the entry is on |
| `locked` | boolean | required | Whether the player locked it |
| `type` | string | required | For a suggestion: `place`, `installer` or `unknown` |
| `source_path` | path | required for `place` | The folder inside the item to place |
| `mount_path` | path | required for `place` | Where it goes |
| `reason` | string | required | A sentence explaining the reply |
| `top_level` | list of strings | required for `unknown` | The names Agora could not place |
| `note` | string | optional | Why Agora could not tell |
| `add` | object | required | For a recognition: `{ "mode": "archive" }` or `{ "mode": "file", "folder": "..." }` |
| `mode` | string | required | For `add`: `archive` or `file` |
| `code` | string | required | A stable diagnostic code |
| `message` | string | required | The diagnostic in words |
| `severity` | string | required | `info`, `warning` or `error` |
| `repairs` | list of strings | required | Suggested repairs, may be empty |
